//! Deterministic end-to-end QUIC v3 streaming protocol benchmark harness.
//!
//! Run fast unit + smoke verification (default `cargo test --locked`):
//!   `cargo test --locked -p loopcast-cli --test proto_bench`
//!
//! Run the full S1-S5 release benchmark suite:
//!   `cargo test --locked --release -p loopcast-cli --test proto_bench bench_suite -- --ignored --nocapture`
//!
//! Optional environment overrides:
//!   `BENCH_SCENARIO=S3` (substring filter)
//!   `BENCH_SECS=10`     (steady-state measurement duration in seconds)
//!   `BENCH_WARMUP=2`    (warmup duration in seconds)

mod netem;
mod workload;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use loopcast_relay::server::{RelayConfig, RelayServer};

use crate::netem::{HighResTimerGuard, LinkConfig, NetemLink};
use crate::workload::{
    BenchStreamer, BenchViewer, MeasureWindow, StreamerReport, ViewerReport, WorkloadConfig, process_cpu_time,
};

#[derive(Clone)]
struct ViewerSpec {
    name: &'static str,
    is_slow: bool,
    /// `None` = direct loopback connection to `RelayServer`.
    link: Option<LinkConfig>,
}

#[derive(Clone)]
struct ScenarioSpec {
    id: &'static str,
    label: &'static str,
    path_desc: &'static str,
    link_cap_mbps: Option<u64>,
    /// `None` = direct loopback connection to `RelayServer`.
    streamer_link: Option<LinkConfig>,
    viewers: Vec<ViewerSpec>,
    seed: u64,
}

struct ScenarioResult {
    spec: ScenarioSpec,
    streamer: StreamerReport,
    viewers: Vec<ViewerReport>,
    cpu_ms_per_sec: f64,
    uplink_loss_pct: f64,
    uplink_qdrops: u64,
    downlink_loss_pct: f64,
    downlink_qdrops: u64,
    max_pacer_lag_ms: f64,
}

fn scenarios() -> Vec<ScenarioSpec> {
    vec![
        ScenarioSpec {
            id: "S1",
            label: "Clean LAN/Loopback",
            path_desc: "Direct loopback (0ms, 0% loss, uncapped)",
            link_cap_mbps: None,
            streamer_link: None,
            viewers: vec![ViewerSpec {
                name: "v1",
                is_slow: false,
                link: None,
            }],
            seed: 1001,
        },
        ScenarioSpec {
            id: "S2",
            label: "EasyTier Typical WAN",
            path_desc: "Per-leg 25ms RTT ±2ms, 0.5% loss, 80 Mbps",
            link_cap_mbps: Some(80),
            streamer_link: Some(LinkConfig::wan(25, 2, 0.005, 80)),
            viewers: vec![ViewerSpec {
                name: "v1",
                is_slow: false,
                link: Some(LinkConfig::wan(25, 2, 0.005, 80)),
            }],
            seed: 2002,
        },
        ScenarioSpec {
            id: "S3",
            label: "Lossy WAN",
            path_desc: "Per-leg 35ms RTT ±3ms, 3% loss, 80 Mbps",
            link_cap_mbps: Some(80),
            streamer_link: Some(LinkConfig::wan(35, 3, 0.03, 80)),
            viewers: vec![ViewerSpec {
                name: "v1",
                is_slow: false,
                link: Some(LinkConfig::wan(35, 3, 0.03, 80)),
            }],
            seed: 3003,
        },
        ScenarioSpec {
            id: "S4",
            label: "Heavy Loss/Burst + Slow Outlier",
            path_desc: "Per-leg 40ms ±4ms, 5% GE burst (2.5p), 80M; slow=80ms/5%/3M",
            link_cap_mbps: Some(80),
            streamer_link: Some(LinkConfig::wan(40, 4, 0.05, 80).with_burst(2.5)),
            viewers: vec![
                ViewerSpec {
                    name: "h1",
                    is_slow: false,
                    link: Some(LinkConfig::wan(40, 4, 0.05, 80).with_burst(2.5)),
                },
                ViewerSpec {
                    name: "h2",
                    is_slow: false,
                    link: Some(LinkConfig::wan(40, 4, 0.05, 80).with_burst(2.5)),
                },
                ViewerSpec {
                    name: "slow",
                    is_slow: true,
                    link: Some(LinkConfig::wan(80, 5, 0.05, 3).with_burst(2.5)),
                },
            ],
            seed: 4004,
        },
        ScenarioSpec {
            id: "S5",
            label: "Multi-viewer Fanout (3x)",
            path_desc: "Per-leg 25ms RTT ±2ms, 1% loss, 80 Mbps, 3 viewers",
            link_cap_mbps: Some(80),
            streamer_link: Some(LinkConfig::wan(25, 2, 0.01, 80)),
            viewers: vec![
                ViewerSpec {
                    name: "v1",
                    is_slow: false,
                    link: Some(LinkConfig::wan(25, 2, 0.01, 80)),
                },
                ViewerSpec {
                    name: "v2",
                    is_slow: false,
                    link: Some(LinkConfig::wan(25, 2, 0.01, 80)),
                },
                ViewerSpec {
                    name: "v3",
                    is_slow: false,
                    link: Some(LinkConfig::wan(25, 2, 0.01, 80)),
                },
            ],
            seed: 5005,
        },
        ScenarioSpec {
            id: "S6",
            label: "Shallow-Buffer 10M Bottleneck",
            path_desc: "Per-leg 25ms RTT ±2ms, 0% rand loss, 10 Mbps cap, 25ms tail-drop queue",
            link_cap_mbps: Some(10),
            streamer_link: Some(LinkConfig::wan(25, 2, 0.0, 10).with_max_queue_delay(Duration::from_millis(25))),
            viewers: vec![ViewerSpec {
                name: "v1",
                is_slow: false,
                link: Some(LinkConfig::wan(25, 2, 0.0, 10).with_max_queue_delay(Duration::from_millis(25))),
            }],
            seed: 6006,
        },
    ]
}

async fn run_scenario(spec: ScenarioSpec, cfg: WorkloadConfig) -> Result<ScenarioResult> {
    let dir = tempfile::tempdir()?;
    let relay = RelayServer::start(RelayConfig {
        listen: "127.0.0.1:0".parse()?,
        health_listen: None,
        state_dir: dir.path().to_path_buf(),
        cert: None,
        key: None,
    })
    .await?;
    let relay_addr = relay.local_addr();
    let cert_sha256 = relay.cert_sha256().to_owned();
    let room = format!("bench-{}", spec.id);

    let streamer_netem = match spec.streamer_link {
        Some(link_cfg) => Some(NetemLink::spawn(relay_addr, link_cfg, spec.seed)?),
        None => None,
    };
    let streamer_target = streamer_netem.as_ref().map_or(relay_addr, NetemLink::local_addr);

    let mut streamer = BenchStreamer::connect(streamer_target, &cert_sha256, &room).await?;
    let streamer_id = streamer.peer_id;

    let mut viewer_netems = Vec::new();
    let mut viewers = Vec::new();
    for (idx, vspec) in spec.viewers.iter().enumerate() {
        let link = match vspec.link {
            Some(link_cfg) => {
                let n = NetemLink::spawn(relay_addr, link_cfg, spec.seed + 100 + idx as u64)?;
                let addr = n.local_addr();
                viewer_netems.push((vspec.is_slow, n));
                addr
            }
            None => relay_addr,
        };
        let viewer = BenchViewer::connect_and_watch(
            vspec.name.to_owned(),
            vspec.is_slow,
            link,
            &cert_sha256,
            &room,
            streamer_id,
        )
        .await?;
        viewers.push(viewer);
    }

    streamer.wait_watchers(spec.viewers.len() as u32).await?;

    let epoch = Instant::now();
    let window = MeasureWindow {
        epoch,
        start: epoch + cfg.warmup,
        end: epoch + cfg.warmup + cfg.measure,
    };
    let stop_viewers = Arc::new(AtomicBool::new(false));
    let mut viewer_handles = Vec::with_capacity(viewers.len());
    for viewer in viewers {
        viewer_handles.push(viewer.spawn_run(window, stop_viewers.clone()));
    }

    // Measure process CPU strictly across the steady-state window.
    let cpu_handle = tokio::spawn(async move {
        let now = Instant::now();
        if window.start > now {
            tokio::time::sleep(window.start - now).await;
        }
        let cpu_start = process_cpu_time();
        let now = Instant::now();
        if window.end > now {
            tokio::time::sleep(window.end - now).await;
        }
        let cpu_end = process_cpu_time();
        cpu_end.saturating_sub(cpu_start).as_secs_f64() * 1000.0 / window.secs()
    });

    let streamer_report = streamer.run(cfg, window).await?;
    stop_viewers.store(true, Ordering::Release);

    let mut viewer_reports = Vec::with_capacity(viewer_handles.len());
    for handle in viewer_handles {
        let raw = handle.await??;
        viewer_reports.push(raw.into_report(window, &streamer_report));
    }
    let cpu_ms_per_sec = cpu_handle.await?;

    let (uplink_loss_pct, uplink_qdrops, mut max_lag_us) = if let Some(net) = &streamer_netem {
        let (c2r, r2c) = net.stats();
        let total = c2r.in_packets.max(1);
        (
            (c2r.dropped_loss as f64) * 100.0 / (total as f64),
            c2r.dropped_queue,
            c2r.max_pacer_lag_us.max(r2c.max_pacer_lag_us),
        )
    } else {
        (0.0, 0, 0)
    };
    let (mut dl_in, mut dl_loss, mut dl_qdrops) = (0u64, 0u64, 0u64);
    for (is_slow, net) in &viewer_netems {
        let (c2r, r2c) = net.stats();
        max_lag_us = max_lag_us.max(c2r.max_pacer_lag_us).max(r2c.max_pacer_lag_us);
        if !*is_slow {
            dl_in += r2c.in_packets;
            dl_loss += r2c.dropped_loss;
            dl_qdrops += r2c.dropped_queue;
        }
    }
    let downlink_loss_pct = if dl_in > 0 {
        (dl_loss as f64) * 100.0 / (dl_in as f64)
    } else {
        0.0
    };

    drop(viewer_netems);
    drop(streamer_netem);
    relay.close();

    Ok(ScenarioResult {
        spec,
        streamer: streamer_report,
        viewers: viewer_reports,
        cpu_ms_per_sec,
        uplink_loss_pct,
        uplink_qdrops,
        downlink_loss_pct,
        downlink_qdrops: dl_qdrops,
        max_pacer_lag_ms: max_lag_us as f64 / 1000.0,
    })
}

fn print_report(results: &[ScenarioResult], cfg: WorkloadConfig) {
    println!();
    println!(
        "=== Loopcast QUIC v4 Protocol Benchmark ({:.0}s warmup + {:.0}s steady-state, 60 fps bursty video + 10ms Opus voice & screen audio) ===",
        cfg.warmup.as_secs_f64(),
        cfg.measure.as_secs_f64(),
    );
    println!(
        "Note: S2-S5 RTT & loss are PER QUIC LEG (streamer<->relay and relay<->viewer each experience scenario RTT/loss; E2E one-way propagation = RTT)."
    );
    println!(
        "Timely Goodput excludes frames arriving >500 ms E2E; Latency is strict t_gen -> viewer complete receipt."
    );
    println!();
    println!(
        "| Scenario | Group | Timely Mbps (Gen) | FPS (Drop%) | Late>500ms | Lat p50/p95/p99 ms | Resets (DecOvf/PLI) | IDR Rec p50/p95 ms | LinkSample p50 (min..max->end) Mbps | Voice % / p99 | ScrAud % / p99 | CPU ms/s |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|---|---|");

    for r in results {
        let healthy: Vec<&ViewerReport> = r.viewers.iter().filter(|v| !v.is_slow).collect();
        let slow: Vec<&ViewerReport> = r.viewers.iter().filter(|v| v.is_slow).collect();

        print_group_row(r, "healthy", &healthy, false);
        if !slow.is_empty() {
            print_group_row(r, "slow(3M)", &slow, true);
        }
    }

    println!();
    println!("Detailed Diagnostics:");
    for r in results {
        let healthy_sum_mbps: f64 = r
            .viewers
            .iter()
            .filter(|v| !v.is_slow)
            .map(|v| v.timely_goodput_mbps)
            .sum();
        let cap_str = r
            .spec
            .link_cap_mbps
            .map_or_else(|| "uncapped".into(), |c| format!("{c} Mbps"));
        println!(
            "- {} ({}): {} | cap={} | relay_fanout={:.2} Mbps | ul_budget_p50={:.2} Mbps (n={}), dl_budget_p50={:.2} Mbps (n={}) | ul_fec={:.1}%, ul_nack_rep={} | app_q={:.1}/{:.1}ms, sched_w={:.1}/{:.1}ms, netem_lag={:.1}ms | ul_ovf={}, ul_drops={}, kfs={}, aud_fail={} | netem ul_loss={:.2}% (qdrop={}), dl_loss={:.2}% (qdrop={}) | quic_ul_loss={}/{}",
            r.spec.id,
            r.spec.label,
            r.spec.path_desc,
            cap_str,
            healthy_sum_mbps,
            r.streamer.uplink_budget.p50_mbps,
            r.streamer.uplink_budget.samples,
            r.streamer.downlink_budget.p50_mbps,
            r.streamer.downlink_budget.samples,
            r.streamer.uplink_fec_overhead_pct,
            r.streamer.uplink_nack_repairs,
            r.streamer.app_queue_wait.p50_ms,
            r.streamer.app_queue_wait.p99_ms,
            r.streamer.quinn_write_wait.p50_ms,
            r.streamer.quinn_write_wait.p99_ms,
            r.max_pacer_lag_ms,
            r.streamer.upload_queue_overflows,
            r.streamer.upload_write_resets,
            r.streamer.keyframes_generated,
            r.streamer.audio_send_failures,
            r.uplink_loss_pct,
            r.uplink_qdrops,
            r.downlink_loss_pct,
            r.downlink_qdrops,
            r.streamer.quic_lost_packets,
            r.streamer.quic_sent_packets,
        );
        for v in &r.viewers {
            println!(
                "    viewer {}: timely={:.2} Mbps (total={:.2} Mbps, late={}), <=100/150/250ms={:.1}/{:.1}/{:.1}%, fps={:.1}, lat={:.1}/{:.1}/{:.1}ms, exp={}, dec_ovf={}, pli={}, fec_rec={}, nacks={}",
                v.name,
                v.timely_goodput_mbps,
                v.total_goodput_mbps,
                v.late_frames_over_500ms,
                v.within_100ms_pct,
                v.within_150ms_pct,
                v.within_250ms_pct,
                v.delivered_fps,
                v.frame_latency.p50_ms,
                v.frame_latency.p95_ms,
                v.frame_latency.p99_ms,
                v.gop_resets,
                v.decoder_overflows,
                v.plis_sent,
                v.fec_recovered_blocks,
                v.nacks_sent,
            );
        }
    }
    println!();
}

fn print_group_row(r: &ScenarioResult, group: &str, group_viewers: &[&ViewerReport], is_slow_row: bool) {
    if group_viewers.is_empty() {
        return;
    }
    let n = group_viewers.len() as f64;
    let avg_mbps = group_viewers.iter().map(|v| v.timely_goodput_mbps).sum::<f64>() / n;
    let sum_mbps = group_viewers.iter().map(|v| v.timely_goodput_mbps).sum::<f64>();
    let avg_fps = group_viewers.iter().map(|v| v.delivered_fps).sum::<f64>() / n;
    let avg_drop = group_viewers.iter().map(|v| v.frame_drop_pct).sum::<f64>() / n;
    let sum_late: u64 = group_viewers.iter().map(|v| v.late_frames_over_500ms).sum();
    let p50 = group_viewers.iter().map(|v| v.frame_latency.p50_ms).sum::<f64>() / n;
    let p95 = group_viewers
        .iter()
        .map(|v| v.frame_latency.p95_ms)
        .fold(0.0f64, f64::max);
    let p99 = group_viewers
        .iter()
        .map(|v| v.frame_latency.p99_ms)
        .fold(0.0f64, f64::max);
    let resets: u64 = group_viewers.iter().map(|v| v.gop_resets).sum();
    let dec_ovf: u64 = group_viewers.iter().map(|v| v.decoder_overflows).sum();
    let plis: u64 = group_viewers.iter().map(|v| v.plis_sent).sum();
    let idr_p50 = group_viewers
        .iter()
        .filter(|v| v.idr_recovery.count > 0)
        .map(|v| v.idr_recovery.p50_ms)
        .fold(0.0f64, f64::max);
    let idr_p95 = group_viewers
        .iter()
        .filter(|v| v.idr_recovery.count > 0)
        .map(|v| v.idr_recovery.p95_ms)
        .fold(0.0f64, f64::max);
    let voice_pct = group_viewers.iter().map(|v| v.voice_delivery_pct).sum::<f64>() / n;
    let voice_p99 = group_viewers
        .iter()
        .map(|v| v.voice_latency.p99_ms)
        .fold(0.0f64, f64::max);
    let sa_pct = group_viewers.iter().map(|v| v.screen_audio_delivery_pct).sum::<f64>() / n;
    let sa_p99 = group_viewers
        .iter()
        .map(|v| v.screen_audio_latency.p99_ms)
        .fold(0.0f64, f64::max);

    let mbps_cell = if group_viewers.len() > 1 {
        format!(
            "{avg_mbps:.2} ({sum_mbps:.1} agg / {:.2} gen)",
            r.streamer.generated_mbps
        )
    } else {
        format!("{avg_mbps:.2} ({:.2})", r.streamer.generated_mbps)
    };
    let eff = &r.streamer.effective_target;
    let budget_cell = if is_slow_row {
        "-".to_owned()
    } else {
        format!(
            "{:.1} ({:.1}..{:.1}->{:.1})",
            eff.p50_mbps, eff.min_mbps, eff.max_mbps, eff.final_mbps
        )
    };
    let cpu_cell = if is_slow_row {
        "-".to_owned()
    } else {
        format!("{:.0}", r.cpu_ms_per_sec)
    };
    let idr_cell = if idr_p50 > 0.0 {
        format!("{idr_p50:.0}/{idr_p95:.0}")
    } else {
        "-".to_owned()
    };

    println!(
        "| {} {} | {} ({}) | {} | {:.1} ({:.1}%) | {} | {:.1}/{:.1}/{:.1} | {} ({}/{}) | {} | {} | {:.1}% / {:.1}ms | {:.1}% / {:.1}ms | {} |",
        r.spec.id,
        r.spec.label,
        group,
        group_viewers.len(),
        mbps_cell,
        avg_fps,
        avg_drop,
        sum_late,
        p50,
        p95,
        p99,
        resets,
        dec_ovf,
        plis,
        idr_cell,
        budget_cell,
        voice_pct,
        voice_p99,
        sa_pct,
        sa_p99,
        cpu_cell,
    );
}

/// Fast smoke test verified in default `cargo test --locked --workspace`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn proto_bench_smoke_s1() -> Result<()> {
    let _timer = HighResTimerGuard::acquire();
    let s1 = scenarios().into_iter().next().unwrap();
    let cfg = WorkloadConfig {
        warmup: Duration::from_millis(800),
        measure: Duration::from_millis(2000),
        initial_bitrate_bps: 4_000_000,
        max_bitrate_bps: 8_000_000,
        min_bitrate_bps: 300_000,
        fixed_bitrate_bps: None,
        seed: 777,
    };
    let res = run_scenario(s1, cfg).await?;
    let v = &res.viewers[0];
    assert!(
        v.decodable_frames >= 20,
        "expected >=20 decodable frames in smoke test, got {}",
        v.decodable_frames
    );
    assert!(
        v.timely_goodput_mbps > 0.5,
        "expected >0.5 Mbps goodput on loopback smoke, got {:.2}",
        v.timely_goodput_mbps
    );
    assert!(
        v.voice_delivery_pct > 50.0 && v.screen_audio_delivery_pct > 50.0,
        "expected audio delivery on loopback smoke, got voice={:.1}% sa={:.1}%",
        v.voice_delivery_pct,
        v.screen_audio_delivery_pct
    );
    Ok(())
}

/// Full S1-S5 QUIC v3 protocol benchmark suite.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "full protocol benchmark suite; run with --release -- --ignored --nocapture"]
async fn bench_suite() -> Result<()> {
    let _timer = HighResTimerGuard::acquire();
    let filter = std::env::var("BENCH_SCENARIO").ok();
    let measure_secs = std::env::var("BENCH_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(10);
    let warmup_secs = std::env::var("BENCH_WARMUP")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(2);

    let fixed_bitrate_bps = std::env::var("BENCH_FIXED_MBPS")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .map(|m| (m * 1_000_000.0).round() as u32);

    let cfg = WorkloadConfig {
        warmup: Duration::from_secs(warmup_secs),
        measure: Duration::from_secs(measure_secs),
        fixed_bitrate_bps,
        ..WorkloadConfig::default()
    };

    let selected: Vec<ScenarioSpec> = scenarios()
        .into_iter()
        .filter(|s| {
            filter.as_deref().is_none_or(|f| {
                s.id.eq_ignore_ascii_case(f) || s.label.to_ascii_lowercase().contains(&f.to_ascii_lowercase())
            })
        })
        .collect();

    let mut results = Vec::with_capacity(selected.len());
    for spec in selected {
        eprintln!(">>> Running {} ({}) ...", spec.id, spec.label);
        let res = run_scenario(spec, cfg).await?;
        results.push(res);
    }

    print_report(&results, cfg);
    Ok(())
}
