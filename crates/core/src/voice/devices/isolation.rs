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

fn check(role: &str, route: &str, levels: &Levels, included: &[usize]) {
    let blocks = levels.lock().unwrap();
    assert!(blocks.len() >= 80, "insufficient loopback data for {route}");
    let median = MARKERS.map(|freq| {
        let i = MARKERS.iter().position(|&f| f == freq).unwrap();
        let mut values: Vec<_> = blocks.iter().map(|v| v[i]).collect();
        values.sort_unstable_by(f32::total_cmp);
        values[values.len() / 2]
    });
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
