//! Exercises actual WebRTC over the EasyTier adapter without reading the user's
//! screen or microphone. Synthetic audio terminates in a test sink, not speakers.
use super::*;
use crate::{
    p2p::{Event, Mesh, Presence},
    view::RemoteVideo,
};
use futures_util::StreamExt;
use livekit::webrtc::audio_stream::native::NativeAudioStream;
use std::collections::HashSet;
use tokio::time::{sleep, timeout};

async fn next(m: &mut Mesh) -> Result<Event> {
    let e = timeout(Duration::from_secs(12), m.events.recv())
        .await?
        .context("mesh closed")?;
    match &e {
        Event::Error(e) => bail!("{e}"),
        Event::Joined(_, name) => println!("joined {name}"),
        Event::Left(id) => println!("left {id}"),
        Event::WatchFailed(_) => bail!("watch failed"),
        _ => {}
    }
    Ok(e)
}
async fn ready(m: &mut Mesh) -> Result<String> {
    match next(m).await? {
        Event::Ready(id, room) if room == "test" => Ok(id),
        _ => bail!("unexpected room"),
    }
}
async fn fully_connected(m: &mut Mesh, peers: usize, source: &str) -> Result<Option<NativeAudioStream>> {
    let mut connected = HashSet::new();
    let mut voice = None;
    while connected.len() < peers || (!source.is_empty() && voice.is_none()) {
        match next(m).await? {
            Event::Joined(id, _) => {
                ensure!(connected.insert(id), "duplicate participant");
            }
            Event::Left(_) => bail!("participant left during setup"),
            Event::Audio(id, false, a) if id == source => voice = Some(NativeAudioStream::new(a, 48000, 1)),
            _ => {}
        }
    }
    Ok(voice)
}

async fn watch(m: &mut Mesh, publisher: &str) -> Result<(RemoteVideo, NativeAudioStream)> {
    loop {
        if matches!(next(m).await?,Event::Status(ref id,ref s) if id==publisher && s.sharing && s.audio) {
            break;
        }
    }
    ensure!(m.watch(publisher, true));
    let mut video = None;
    let mut audio = None;
    while video.is_none() || audio.is_none() {
        match next(m).await? {
            Event::Video(id, t) if id == publisher => video = Some(RemoteVideo::start_rtc(t)),
            Event::Audio(id, true, t) if id == publisher => audio = Some(NativeAudioStream::new(t, 48000, 2)),
            _ => {}
        }
    }
    Ok((video.unwrap(), audio.unwrap()))
}
async fn signal(s: &mut NativeAudioStream) -> Result<()> {
    while let Some(f) = s.next().await {
        if f.data.iter().any(|v| v.unsigned_abs() > 200) {
            return Ok(());
        }
    }
    bail!("audio stopped")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 5)]
#[ignore = "requires EasyTier and ffmpeg with libx264"]
async fn four_peers() -> Result<()> {
    timeout(Duration::from_secs(42), exercise()).await?
}
async fn exercise() -> Result<()> {
    let mut a = Mesh::start("creator".into(), "test".into(), None, None)?;
    let creator = ready(&mut a).await?;
    let mic = NativeAudioSource::new(AudioSourceOptions::default(), 48000, 1, 0);
    let mut b = Mesh::start("publisher".into(), String::new(), Some(&a.invite), Some(mic.clone()))?;
    let publisher = ready(&mut b).await?;
    let mut c = Mesh::start("guest".into(), String::new(), Some(&a.invite), None)?;
    ready(&mut c).await?;
    let mut d = Mesh::start("fourth".into(), String::new(), Some(&a.invite), None)?;
    let fourth = ready(&mut d).await?;
    let (ax, _, cx, dx) = tokio::try_join!(
        fully_connected(&mut a, 3, &publisher),
        fully_connected(&mut b, 3, ""),
        fully_connected(&mut c, 3, &publisher),
        fully_connected(&mut d, 3, &publisher)
    )?;
    let (mut ax, mut cx, mut dx) = (ax.unwrap(), cx.unwrap(), dx.unwrap());
    let audio = NativeAudioSource::new(AudioSourceOptions::default(), 48000, 2, 0);
    let feed = Feed {
        audio: Some(audio.clone()),
        bitrate: 2_000_000,
        fps: 30,
        resolution: VideoResolution {
            width: 320,
            height: 180,
        },
        outputs: Outputs::default(),
    };
    let mut video = VideoOutputs(feed.outputs.clone(), None);
    b.publish(
        Presence {
            sharing: true,
            audio: true,
            mic: true,
            ..Default::default()
        },
        Some(feed),
    );
    sleep(Duration::from_millis(200)).await;
    assert!(video.active().is_empty());
    let ((av, mut aa), (cv, mut ca), (dv, mut da)) = tokio::try_join!(
        watch(&mut a, &publisher),
        watch(&mut c, &publisher),
        watch(&mut d, &publisher)
    )?;
    let output = std::process::Command::new("ffmpeg")
        .args([
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=blue:s=320x180",
            "-frames:v",
            "1",
            "-c:v",
            "libx264",
            "-profile:v",
            "baseline",
            "-f",
            "h264",
            "pipe:1",
        ])
        .output()?;
    ensure!(output.status.success(), "ffmpeg failed");
    let frame = EncodedFrame {
        data: output.stdout,
        keyframe: true,
        time_100ns: 0,
    };
    let outputs = video.0.clone();
    let sender = tokio::spawn(async move {
        let mut n = 0;
        let mut timer = tokio::time::interval(Duration::from_millis(10));
        loop {
            timer.tick().await;
            for (s, ch) in [(&mic, 1), (&audio, 2)] {
                let data = (0..480 * ch)
                    .map(|i| if i / ch % 48 < 24 { 3500 } else { -3500 })
                    .collect::<Vec<i16>>();
                s.capture_frame(&AudioFrame {
                    data: data.into(),
                    sample_rate: 48000,
                    num_channels: ch,
                    samples_per_channel: 480,
                })
                .await
                .unwrap();
            }
            if n % 3 == 0 {
                video.frame(&frame, 1_000_000 + n * 10000, 320, 180);
            }
            n += 1;
        }
    });
    timeout(Duration::from_secs(8), async {
        tokio::try_join!(
            signal(&mut ax),
            signal(&mut cx),
            signal(&mut aa),
            signal(&mut ca),
            signal(&mut dx),
            signal(&mut da)
        )?;
        while av.stats().width != 320 || cv.stats().width != 320 || dv.stats().width != 320 {
            sleep(Duration::from_millis(50)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    println!("Three watchers decoded H.264, mic and device audio");
    let mut viewers = HashSet::new();
    while viewers.len() < 3 {
        if let Event::Viewer(id, true) = next(&mut b).await? {
            viewers.insert(id);
        }
    }
    ensure!(d.watch(&publisher, false));
    while !matches!(next(&mut b).await?, Event::Viewer(ref id, false) if id == &fourth) {}
    assert_eq!(VideoOutputs(outputs.clone(), None).active().len(), 2);
    sleep(Duration::from_millis(250)).await;
    let stopped = dv.mailbox.latest().unwrap().0;
    sleep(Duration::from_millis(400)).await;
    assert_eq!(dv.mailbox.latest().unwrap().0, stopped);
    signal(&mut dx).await?;
    drop(d);
    drop(a);
    loop {
        if matches!(next(&mut c).await?,Event::Left(ref id) if id==&creator) {
            break;
        }
    }
    let before = cv.mailbox.latest().unwrap().0;
    ensure!(b.chat(7, "after leave".into()));
    loop {
        if matches!(next(&mut c).await?,Event::Chat(ref id,ref s) if id==&publisher && s=="after leave") {
            break;
        }
    }
    loop {
        if let Event::ChatResult(7, _, ok) = next(&mut b).await? {
            ensure!(ok, "missing chat ack");
            break;
        }
    }
    sleep(Duration::from_millis(500)).await;
    assert!(cv.mailbox.latest().unwrap().0 > before);
    ensure!(c.watch(&publisher, false));
    timeout(Duration::from_secs(4), async {
        while !VideoOutputs(outputs.clone(), None).active().is_empty() {
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await?;
    let mut d = Mesh::start("new".into(), String::new(), Some(&c.invite), None)?;
    ready(&mut d).await?;
    fully_connected(&mut d, 2, "").await?;
    sender.abort();
    println!("Media and chat survived creator departure, replacement invite worked");
    Ok(())
}
