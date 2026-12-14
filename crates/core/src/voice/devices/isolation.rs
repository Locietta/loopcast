//! Opt-in Windows signal test. Two independent processes render voice and
//! viewed-stream markers while a third renders the shared application's tone.
//! Analyse only the five marker frequencies, without storing or sending audio.
use std::f32::consts::TAU;
use std::process::Command;
use std::sync::{Arc, Mutex};

use super::*;
use crate::audio::{AudioCapture, AudioTarget, SAMPLE_RATE};

const MARKERS: [f32; 5] = [700., 1100., 1700., 2300., 2900.];
const ROLE: &str = "LOOPCAST_TEST_AUDIO_ROLE";

fn play(indices: &[usize], seconds: u32) -> Result<()> {
    let _com = Apartment::enter()?;
    let device = Endpoint::open(Direction::Render, &VoiceConfig::default())?;
    let client = device.client.get_audiorenderclient()?;
    let capacity = device.client.get_buffer_size()?;
    let mut sample = 0;
    let mut bytes = Vec::new();
    device.client.start_stream()?;
    while sample < device.rate * seconds {
        device.event.wait_for_event(1000)?;
        let frames = capacity - device.client.get_current_padding()?;
        bytes.clear();
        for _ in 0..frames {
            let phase = TAU * (sample % device.rate) as f32 / device.rate as f32;
            let wave: f32 = indices.iter().map(|&i| (phase * MARKERS[i]).sin()).sum();
            for _ in 0..device.channels {
                bytes.extend_from_slice(&((wave * 256.) as i16).to_le_bytes());
            }
            sample += 1;
        }
        if frames > 0 {
            client.write_to_device(&bytes, None)?;
        }
    }
    device.client.stop_stream()?;
    Ok(())
}

type Levels = Arc<Mutex<Vec<[f32; 5]>>>;

fn measure(target: AudioTarget) -> Result<(AudioCapture, Levels)> {
    let levels = Levels::default();
    let out = levels.clone();
    let capture = AudioCapture::start(target, move |block| {
        let amps = MARKERS.map(|freq| {
            let (mut x, mut y) = (0., 0.);
            for (i, &sample) in block.iter().step_by(2).enumerate() {
                let (sin, cos) = (TAU * freq * i as f32 / SAMPLE_RATE as f32).sin_cos();
                x += sin * f32::from(sample);
                y += cos * f32::from(sample);
            }
            4. * x.hypot(y) / block.len() as f32
        });
        out.lock().unwrap().push(amps);
    })?;
    Ok((capture, levels))
}

fn median_levels(levels: &Levels) -> [f32; 5] {
    let blocks = levels.lock().unwrap();
    std::array::from_fn(|i| {
        let mut values: Vec<_> = blocks.iter().map(|v| v[i]).collect();
        values.sort_unstable_by(f32::total_cmp);
        values.get(values.len() / 2).copied().unwrap_or(0.)
    })
}

fn check(role: &str, route: &str, levels: &Levels, included: &[usize]) {
    assert!(
        levels.lock().unwrap().len() >= 80,
        "insufficient loopback data for {route}"
    );
    let median = median_levels(levels);
    let signal = included.iter().map(|&i| median[i]).fold(f32::INFINITY, f32::min);
    let leak = (0..5)
        .filter(|i| !included.contains(i))
        .map(|i| median[i])
        .fold(0.01, f32::max);
    let isolation = 20. * (signal / leak).log10();
    eprintln!("{role} {route}: median amplitudes {median:.2?}, isolation {isolation:.1} dB");
    assert!(signal > 8. && isolation > 30., "missing source or audible leakage");
}

#[test]
#[ignore = "plays quiet test tones and needs a working Windows output endpoint"]
fn simultaneous_loopback() -> Result<()> {
    let Ok(role) = std::env::var(ROLE) else {
        // Other applications can occupy the very frequencies used to detect
        // leakage. Report a reference before any of the test processes play.
        let (probe, background) = measure(AudioTarget::system())?;
        thread::sleep(Duration::from_millis(1200));
        drop(probe);
        eprintln!("Background before markers: {:.2?}", median_levels(&background));
        let spawn = |role: &str, pid: u32| {
            Command::new(std::env::current_exe()?)
                .args([
                    "--ignored",
                    "--nocapture",
                    "--exact",
                    "voice::devices::isolation::simultaneous_loopback",
                ])
                .env(ROLE, role)
                .env("LOOPCAST_TEST_GAME_PID", pid.to_string())
                .spawn()
        };
        let mut game = spawn("game", 0)?;
        let mut a = spawn("A", game.id())?;
        let mut b = spawn("B", game.id())?;
        let statuses = [a.wait()?, b.wait()?, game.wait()?];
        ensure!(statuses.iter().all(|s| s.success()), "audio probe failed");
        return Ok(());
    };
    if role == "game" {
        return play(&[4], 4);
    }
    let game = std::env::var("LOOPCAST_TEST_GAME_PID")?.parse()?;
    let (system, sys) = measure(AudioTarget::system())?;
    let (app, selected) = measure(AudioTarget::IncludeTree(game))?;
    let (ours, control) = measure(AudioTarget::IncludeTree(std::process::id()))?;
    let (local, other) = if role == "A" {
        ([0, 1], [2, 3, 4])
    } else {
        ([2, 3], [0, 1, 4])
    };
    play(&local, 3)?;
    drop((system, app, ours));
    check(&role, "control", &control, &local);
    check(&role, "system", &sys, &other);
    check(&role, "application", &selected, &[4]);
    Ok(())
}

/// Follow only a separate process' marker across the moment we start voice.
/// Neither the microphone nor unrelated audio is recorded or transmitted.
#[test]
#[ignore = "plays a quiet tone and requires Windows input and output devices"]
fn voice_preserves_other_app_volume() -> Result<()> {
    if std::env::var(ROLE).as_deref() == Ok("game") {
        return play(&[4], 4);
    }
    let rt = tokio::runtime::Runtime::new()?;
    let mut game = Command::new(std::env::current_exe()?)
        .args([
            "--ignored",
            "--exact",
            "voice::devices::isolation::voice_preserves_other_app_volume",
        ])
        .env(ROLE, "game")
        .spawn()?;
    let (_probe, levels) = measure(AudioTarget::IncludeTree(game.id()))?;
    let median = || -> Result<f32> {
        let blocks = levels.lock().unwrap();
        ensure!(blocks.len() >= 40, "missing reference audio");
        let mut values: Vec<_> = blocks.iter().rev().take(40).map(|v| v[4]).collect();
        values.sort_unstable_by(f32::total_cmp);
        Ok(values[20])
    };
    thread::sleep(Duration::from_millis(850));
    let before = median()?;
    let engine = crate::voice::VoiceEngine::start(VoiceConfig::default(), rt.handle().clone())?;
    engine.set_muted(true);
    thread::sleep(Duration::from_millis(1500));
    let during = median()?;
    let active = engine.captured_blocks() > 75 && engine.rendered_blocks() > 75;
    drop(engine);
    ensure!(game.wait()?.success(), "marker process failed");
    eprintln!("Game marker before voice: {before:.1}, during voice: {during:.1}");
    ensure!(active && before > 8., "missing voice devices or game signal");
    ensure!(during >= 0.90 * before, "game audio attenuated during voice chat");
    Ok(())
}
