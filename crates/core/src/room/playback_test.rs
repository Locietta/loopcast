//! Verify that a LiveKit screen-audio sender does not monitor its own stream.
//! No desktop or system audio is sent. The viewer publishes a muted synthetic microphone.
use super::*;
use crate::audio::{AudioCapture, AudioTarget};
use anyhow::ensure;
use futures_util::StreamExt;
use livekit::webrtc::{
    audio_frame::AudioFrame,
    audio_source::{AudioSourceOptions, native::NativeAudioSource},
    audio_stream::native::NativeAudioStream,
};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires LOOPCAST_MEET_URL, EasyTier and Windows audio"]
async fn livekit_sender_stays_silent() -> Result<()> {
    let meet = std::env::var("LOOPCAST_MEET_URL")?;
    let room = format!(
        "loopcast-dev-audio-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis()
    );
    let request = |name: &str| JoinRequest {
        meet_url: meet.clone(),
        room: room.clone(),
        name: name.into(),
    };
    let sender = connect(request("sender"), None, true).await?;
    let (events, _rx) = mpsc::unbounded_channel();
    let mut actor = Actor::new(
        Handle::current(),
        ClientConfig {
            cues: false,
            ..Default::default()
        },
        events,
        Arc::default(),
        Arc::default(),
        watch::channel(false).0,
    );
    actor.on_command(Command::SetMuted(true));
    let engine = actor.ensure_voice().context("voice unavailable")?;
    actor.on_joined(sender);
    let lp = actor.session.as_ref().unwrap().room.local_participant();
    let source = NativeAudioSource::new(AudioSourceOptions::default(), 48000, 2, 0);
    let track = LocalAudioTrack::create_audio_track("screen-audio", RtcAudioSource::Native(source.clone()));
    lp.publish_track(
        LocalTrack::Audio(track),
        TrackPublishOptions {
            source: TrackSource::ScreenshareAudio,
            audio_encoding: Some(AudioEncoding { max_bitrate: 128000 }),
            dtx: false,
            red: false,
            ..Default::default()
        },
    )
    .await?;
    let details = token::fetch(&meet, &room, "silent-viewer").await?;
    let (viewer, mut received) =
        Room::connect(&details.server_url, &details.participant_token, RoomOptions::default()).await?;
    let mic = NativeAudioSource::new(AudioSourceOptions::default(), 48000, 1, 0);
    let _muted = publish_mic(&viewer.local_participant(), mic, true).await?;
    let mut stream = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = received.recv().await.context("viewer left")?;
            if let RoomEvent::TrackSubscribed {
                track: RemoteTrack::Audio(a),
                publication,
                ..
            } = event
                && publication.source() == TrackSource::ScreenshareAudio
            {
                return Ok::<_, anyhow::Error>(NativeAudioStream::new(a.rtc_track(), 48000, 2));
            }
        }
    })
    .await??;
    // Look only at this test process' Windows output. No audio is stored.
    let measured = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let (count, maximum) = (measured.clone(), peak.clone());
    let probe = AudioCapture::start(AudioTarget::IncludeTree(std::process::id()), move |samples| {
        count.fetch_add(1, Relaxed);
        maximum.fetch_max(
            samples.iter().map(|v| v.unsigned_abs() as usize).max().unwrap_or(0),
            Relaxed,
        );
    })?;
    let mut ticks = tokio::time::interval(Duration::from_millis(10));
    let data: Vec<i16> = (0..960).map(|i| if i / 2 % 48 < 24 { 1100 } else { -1100 }).collect();
    let mut decoded = 0;
    let mut sent = 0;
    while sent < 240 {
        tokio::select! {
            _ = ticks.tick() => {
                source.capture_frame(&AudioFrame { data: data.as_slice().into(), sample_rate: 48000,
                    num_channels: 2, samples_per_channel: 480 }).await?;
                sent += 1;
            },
            Some(e) = actor.session.as_mut().unwrap().events.recv() => actor.on_room_event(e),
            Some(frame) = stream.next() => {
                if frame.data.iter().any(|x| x.unsigned_abs() > 100) { decoded += 1; }
            }
        }
    }
    let blocks = measured.load(Relaxed);
    let observed = peak.load(Relaxed);
    let mixed = engine.mixer_peak();
    eprintln!(
        "Decoded {decoded} signal blocks. Publisher output: {blocks} blocks, peak {observed}, mixer peak {mixed}."
    );
    ensure!(mixed == 0, "unexpected signal in sender mixer");
    ensure!(engine.rendered_blocks() >= 100 && blocks >= 100, "no playout reference");
    ensure!(decoded >= 100, "viewer did not receive the marker");
    ensure!(observed < 10, "unexpected local playback");
    // A muted or uncapturable output can otherwise produce a false pass.
    engine.play_cue(Cue::Mute);
    tokio::time::timeout(Duration::from_secs(2), async {
        while peak.load(Relaxed) < 10 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("loopback did not detect the control cue")?;
    drop(probe);
    viewer.close().await?;
    actor.session.take().unwrap().room.close().await?;
    Ok(())
}
