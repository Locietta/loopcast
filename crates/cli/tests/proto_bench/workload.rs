//! Realistic Loopcast QUIC v3 streaming workload and telemetry collectors.
//!
//! Faithfully mirrors `crates/core/src/quic/mod.rs`, `crates/core/src/video.rs`,
//! and `crates/core/src/decoder.rs` without requiring GPU/WGC capture hardware,
//! while exercising the REAL `RelayServer`, `LinkSample`, `tls::build_client_config`,
//! and `loopcast-proto` wire format end-to-end.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use loopcast_core::quic::tls;
use loopcast_proto::link::{Counters, LinkSample};
use loopcast_proto::{
    AudioCodec, AudioDatagram, AudioDatagramHeader, AudioKind, COLOR_BT709, ClientMsg, FRAME_FLAG_KEYFRAME,
    GOP_HEADER_LEN, GOP_RESET_CODE, GopHeader, MAX_CONTROL_FRAME, PRIORITY_CONTROL, PRIORITY_VIDEO_ACTIVE,
    PRIORITY_VIDEO_DRAINING, PROTOCOL_VERSION, ServerMsg, VIDEO_FRAME_HEADER_LEN, VideoCodec, VideoFrameHeader,
    decode_control, encode_control,
};
use quinn::{Connection, Endpoint, RecvStream, SendStream, VarInt};
use tokio::sync::{Notify, mpsc};

use crate::netem::SplitMix64;

const SHARE_ID: u64 = 1;
const VIDEO_FPS: u32 = 60;
const GOP_INTERVAL: Duration = Duration::from_secs(4);
const STREAMER_PLI_COOLDOWN: Duration = Duration::from_millis(750);
const OUTBOUND_VIDEO_QUEUE_CAP: usize = 12;
const UPLOAD_WRITE_DEADLINE: Duration = Duration::from_millis(500);
const MIN_UPLOAD_BACKLOG_BYTES: u64 = 128 * 1024;
const UPLOAD_IDR_BURST_GRACE: Duration = Duration::from_millis(400);
const DECODER_MAX_QUEUE: usize = 12;
const DECODER_MAX_AGE: Duration = Duration::from_millis(140);
const DECODER_OVERFLOW_PLI_COOLDOWN: Duration = Duration::from_millis(750);
const DECODER_FRAME_TIME: Duration = Duration::from_millis(2);
const TIMELY_E2E_LIMIT_US: u64 = 500_000;
const FRAME_PAYLOAD_MAGIC: u32 = 0x4C43_5633; // "LCV3"

/// Returns total CPU time (kernel + user) consumed by the current process.
pub fn process_cpu_time() -> Duration {
    #[cfg(windows)]
    {
        #[repr(C)]
        struct FileTime {
            low: u32,
            high: u32,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> isize;
            fn GetProcessTimes(
                h_process: isize,
                creation: *mut FileTime,
                exit: *mut FileTime,
                kernel: *mut FileTime,
                user: *mut FileTime,
            ) -> i32;
        }
        let mut c = FileTime { low: 0, high: 0 };
        let mut e = FileTime { low: 0, high: 0 };
        let mut k = FileTime { low: 0, high: 0 };
        let mut u = FileTime { low: 0, high: 0 };
        let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
        if ok != 0 {
            let k100 = (u64::from(k.high) << 32) | u64::from(k.low);
            let u100 = (u64::from(u.high) << 32) | u64::from(u.low);
            return Duration::from_micros((k100 + u100) / 10);
        }
        Duration::ZERO
    }
    #[cfg(not(windows))]
    {
        Duration::ZERO
    }
}

pub fn percentile_f64(sorted: &[u64], pct: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (((sorted.len() - 1) as f64) * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)] as f64
}

#[derive(Clone, Debug, Default)]
pub struct LatencySummary {
    pub count: u64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
}

impl LatencySummary {
    pub fn from_us(mut samples_us: Vec<u64>) -> Self {
        if samples_us.is_empty() {
            return Self::default();
        }
        samples_us.sort_unstable();
        Self {
            count: samples_us.len() as u64,
            p50_ms: percentile_f64(&samples_us, 0.50) / 1000.0,
            p95_ms: percentile_f64(&samples_us, 0.95) / 1000.0,
            p99_ms: percentile_f64(&samples_us, 0.99) / 1000.0,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct BudgetSummary {
    pub samples: usize,
    pub min_mbps: f64,
    pub p50_mbps: f64,
    pub max_mbps: f64,
    pub final_mbps: f64,
}

impl BudgetSummary {
    pub fn from_bps(samples: &[u32]) -> Self {
        if samples.is_empty() {
            return Self::default();
        }
        let final_mbps = (*samples.last().unwrap() as f64) / 1_000_000.0;
        let mut sorted: Vec<u64> = samples.iter().map(|&v| u64::from(v)).collect();
        sorted.sort_unstable();
        Self {
            samples: sorted.len(),
            min_mbps: (sorted[0] as f64) / 1_000_000.0,
            p50_mbps: percentile_f64(&sorted, 0.50) / 1_000_000.0,
            max_mbps: (*sorted.last().unwrap() as f64) / 1_000_000.0,
            final_mbps,
        }
    }
}

#[derive(Clone, Debug)]
pub struct StreamerReport {
    pub frames_generated: u64,
    pub generated_mbps: f64,
    pub keyframes_generated: u64,
    pub upload_queue_overflows: u64,
    pub upload_write_resets: u64,
    pub app_queue_wait: LatencySummary,
    pub quinn_write_wait: LatencySummary,
    pub uplink_budget: BudgetSummary,
    pub downlink_budget: BudgetSummary,
    pub effective_target: BudgetSummary,
    pub voice_sent: u64,
    pub screen_audio_sent: u64,
    pub audio_send_failures: u64,
    pub quic_sent_packets: u64,
    pub quic_lost_packets: u64,
}

#[derive(Clone, Debug)]
pub struct ViewerReport {
    pub name: String,
    pub is_slow: bool,
    pub decodable_frames: u64,
    pub delivered_fps: f64,
    pub timely_goodput_mbps: f64,
    pub total_goodput_mbps: f64,
    pub late_frames_over_500ms: u64,
    pub within_100ms_pct: f64,
    pub within_150ms_pct: f64,
    pub within_250ms_pct: f64,
    pub frame_drop_pct: f64,
    pub frame_latency: LatencySummary,
    pub gop_resets: u64,
    pub decoder_overflows: u64,
    pub plis_sent: u64,
    pub idr_recovery: LatencySummary,
    pub voice_delivery_pct: f64,
    pub voice_latency: LatencySummary,
    pub screen_audio_delivery_pct: f64,
    pub screen_audio_latency: LatencySummary,
}

#[derive(Clone, Copy, Debug)]
pub struct WorkloadConfig {
    pub warmup: Duration,
    pub measure: Duration,
    pub initial_bitrate_bps: u32,
    pub max_bitrate_bps: u32,
    pub min_bitrate_bps: u32,
    pub fixed_bitrate_bps: Option<u32>,
    pub seed: u64,
}

impl Default for WorkloadConfig {
    fn default() -> Self {
        Self {
            warmup: Duration::from_secs(2),
            measure: Duration::from_secs(10),
            initial_bitrate_bps: 12_000_000,
            max_bitrate_bps: 100_000_000,
            min_bitrate_bps: 300_000,
            fixed_bitrate_bps: None,
            seed: 2026_0301,
        }
    }
}

/// Measurement window shared across streamer and all viewers.
#[derive(Clone, Copy)]
pub struct MeasureWindow {
    pub epoch: Instant,
    pub start: Instant,
    pub end: Instant,
}

impl MeasureWindow {
    pub fn contains(&self, t: Instant) -> bool {
        t >= self.start && t <= self.end
    }

    pub fn contains_us(&self, offset_us: u64) -> bool {
        let start_us = self.start.saturating_duration_since(self.epoch).as_micros() as u64;
        let end_us = self.end.saturating_duration_since(self.epoch).as_micros() as u64;
        offset_us >= start_us && offset_us <= end_us
    }

    pub fn secs(&self) -> f64 {
        self.end.duration_since(self.start).as_secs_f64().max(0.001)
    }
}

async fn write_ctrl(tx: &mut SendStream, msg: &ClientMsg) -> Result<()> {
    tx.write_all(&encode_control(msg)?).await?;
    Ok(())
}

async fn read_ctrl(rx: &mut RecvStream) -> Result<Option<ServerMsg>> {
    let mut len_buf = [0u8; 4];
    match rx.read_exact(&mut len_buf).await {
        Ok(()) => {}
        Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    ensure!(len <= MAX_CONTROL_FRAME, "control frame {len} exceeds limit");
    let mut payload = vec![0u8; len];
    rx.read_exact(&mut payload).await?;
    Ok(Some(decode_control(&payload)?))
}

fn connect_endpoint(cert_sha256: &str) -> Result<Endpoint> {
    let (client_cfg, _) = tls::build_client_config(Some(cert_sha256))?;
    tls::bind_client_endpoint("127.0.0.1:0".parse()?, client_cfg)
}

struct VideoBacklogTracker {
    prev_udp_tx: u64,
    prev_lost_bytes: u64,
    prev_audio_bytes: u64,
    estimated_buffered: u64,
    total_net_video_tx: u64,
}

impl VideoBacklogTracker {
    fn new(udp_tx: u64, lost_bytes: u64, audio_bytes: u64) -> Self {
        Self {
            prev_udp_tx: udp_tx,
            prev_lost_bytes: lost_bytes,
            prev_audio_bytes: audio_bytes,
            estimated_buffered: 0,
            total_net_video_tx: 0,
        }
    }

    fn record_write(&mut self, bytes: u64) {
        self.estimated_buffered = self.estimated_buffered.saturating_add(bytes);
    }

    fn sample(&mut self, udp_tx: u64, lost_bytes: u64, audio_bytes: u64) -> (u64, u64) {
        let step_udp = udp_tx.saturating_sub(self.prev_udp_tx);
        let step_lost = lost_bytes.saturating_sub(self.prev_lost_bytes);
        let step_audio = audio_bytes.saturating_sub(self.prev_audio_bytes);
        self.prev_udp_tx = udp_tx;
        self.prev_lost_bytes = lost_bytes;
        self.prev_audio_bytes = audio_bytes;
        let step_net = step_udp.saturating_sub(step_lost).saturating_sub(step_audio);
        self.total_net_video_tx = self.total_net_video_tx.saturating_add(step_net);
        self.estimated_buffered = self.estimated_buffered.saturating_sub(step_net);
        (self.estimated_buffered, self.total_net_video_tx)
    }
}

fn estimate_upload_backlog_delay(
    buffered_bytes: u64,
    cwnd: u64,
    pacing_bps: Option<u64>,
    observed_tx_bps: f64,
    rtt: Duration,
) -> Duration {
    if buffered_bytes <= cwnd.max(MIN_UPLOAD_BACKLOG_BYTES) {
        return Duration::ZERO;
    }
    let window_bps = cwnd as f64 * 8.0 / rtt.as_secs_f64().max(0.005);
    let rate_bps = pacing_bps
        .filter(|&p| p > 0)
        .map_or(window_bps, |p| (p as f64).max(window_bps))
        .max(observed_tx_bps)
        .max(100_000.0);
    Duration::from_secs_f64((buffered_bytes as f64 * 8.0) / rate_bps)
}

struct OutboundFrame {
    enqueued: Instant,
    timestamp_us: i64,
    keyframe: bool,
    gop_epoch: u64,
    data: Vec<u8>,
}

struct QueueState {
    frames: VecDeque<OutboundFrame>,
    waiting_for_keyframe: bool,
}

struct OutboundVideoQueue {
    created: Instant,
    state: Mutex<QueueState>,
    in_flight_since_us: AtomicU64,
    quinn_backlog_ms: AtomicU32,
    gop_epoch: AtomicU64,
    closed: AtomicBool,
    notify: Notify,
}

impl OutboundVideoQueue {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            created: Instant::now(),
            state: Mutex::new(QueueState {
                frames: VecDeque::with_capacity(OUTBOUND_VIDEO_QUEUE_CAP),
                waiting_for_keyframe: true,
            }),
            in_flight_since_us: AtomicU64::new(0),
            quinn_backlog_ms: AtomicU32::new(0),
            gop_epoch: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            notify: Notify::new(),
        })
    }

    fn push(&self, mut frame: OutboundFrame) -> bool {
        let mut q = self.state.lock().unwrap();
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        if frame.keyframe {
            q.frames.clear();
            q.waiting_for_keyframe = false;
            self.gop_epoch.fetch_add(1, Ordering::AcqRel);
        } else if q.waiting_for_keyframe {
            return false;
        } else if q.frames.len() >= OUTBOUND_VIDEO_QUEUE_CAP {
            q.frames.clear();
            q.waiting_for_keyframe = true;
            self.gop_epoch.fetch_add(1, Ordering::AcqRel);
            self.notify.notify_waiters();
            return true;
        }
        frame.gop_epoch = self.gop_epoch.load(Ordering::Acquire);
        q.frames.push_back(frame);
        drop(q);
        self.notify.notify_one();
        false
    }

    fn fail_gop(&self, epoch: u64, keyframe_requested: &AtomicBool) {
        let mut q = self.state.lock().unwrap();
        if self.gop_epoch.load(Ordering::Acquire) == epoch {
            q.frames.clear();
            q.waiting_for_keyframe = true;
            keyframe_requested.store(true, Ordering::Release);
        }
    }

    fn age(&self) -> Duration {
        let queued = self
            .state
            .lock()
            .unwrap()
            .frames
            .front()
            .map_or(Duration::ZERO, |f| f.enqueued.elapsed());
        let in_flight_raw = self.in_flight_since_us.load(Ordering::Acquire);
        let in_flight = if in_flight_raw == 0 {
            Duration::ZERO
        } else {
            let now_us = self.created.elapsed().as_micros().min(u64::MAX as u128) as u64;
            Duration::from_micros(now_us.saturating_sub(in_flight_raw - 1))
        };
        let quinn_backlog = Duration::from_millis(u64::from(self.quinn_backlog_ms.load(Ordering::Relaxed)));
        queued.max(in_flight).max(quinn_backlog)
    }

    fn set_in_flight(&self, since: Option<Instant>) {
        let raw = since.map_or(0, |t| {
            let us = t
                .saturating_duration_since(self.created)
                .as_micros()
                .min((u64::MAX - 1) as u128) as u64;
            us + 1
        });
        self.in_flight_since_us.store(raw, Ordering::Release);
    }

    fn set_quinn_backlog(&self, delay: Duration) {
        self.quinn_backlog_ms
            .store(delay.as_millis().min(u32::MAX as u128) as u32, Ordering::Relaxed);
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    async fn pop(&self) -> Option<OutboundFrame> {
        loop {
            let notified = self.notify.notified();
            if let Some(frame) = self.state.lock().unwrap().frames.pop_front() {
                return Some(frame);
            }
            if self.closed.load(Ordering::Acquire) {
                return None;
            }
            notified.await;
        }
    }

    async fn wait_newer_keyframe(&self, current_epoch: u64) {
        loop {
            let notified = self.notify.notified();
            if self.gop_epoch.load(Ordering::Acquire) > current_epoch || self.closed.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }
}

/// Connected peer ready to begin a benchmark run.
pub struct BenchStreamer {
    endpoint: Endpoint,
    conn: Connection,
    pub peer_id: u32,
    ctrl_tx: SendStream,
    ctrl_rx: RecvStream,
}

impl BenchStreamer {
    pub async fn connect(addr: SocketAddr, cert_sha256: &str, room: &str) -> Result<Self> {
        let endpoint = connect_endpoint(cert_sha256)?;
        let conn = tokio::time::timeout(Duration::from_secs(10), endpoint.connect(addr, "localhost")?)
            .await
            .context("streamer QUIC connect timeout")??;
        let (mut ctrl_tx, mut ctrl_rx) = conn.open_bi().await?;
        let _ = ctrl_tx.set_priority(PRIORITY_CONTROL);
        write_ctrl(
            &mut ctrl_tx,
            &ClientMsg::Hello {
                protocol_version: PROTOCOL_VERSION,
                room: room.into(),
                room_secret: String::new(),
                display_name: "bench-host".into(),
                encode_codecs: VideoCodec::PREFERRED_ORDER.to_vec(),
                decode_codecs: VideoCodec::PREFERRED_ORDER.to_vec(),
            },
        )
        .await?;
        let peer_id = match tokio::time::timeout(Duration::from_secs(5), read_ctrl(&mut ctrl_rx)).await?? {
            Some(ServerMsg::Welcome { peer_id, .. }) => peer_id,
            other => bail!("streamer expected Welcome, got {other:?}"),
        };
        write_ctrl(
            &mut ctrl_tx,
            &ClientMsg::Presence {
                share_id: SHARE_ID,
                mic: true,
                muted: false,
                deafened: false,
                sharing: true,
                stream_audio: true,
                active_codec: Some(VideoCodec::Av1),
                encode_codecs: None,
            },
        )
        .await?;
        Ok(Self {
            endpoint,
            conn,
            peer_id,
            ctrl_tx,
            ctrl_rx,
        })
    }

    pub async fn wait_watchers(&mut self, expected: u32) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            ensure!(!rem.is_zero(), "timed out waiting for {expected} watchers");
            match tokio::time::timeout(rem, read_ctrl(&mut self.ctrl_rx)).await?? {
                Some(ServerMsg::WatchersChanged { count, .. }) if count == expected => return Ok(()),
                Some(ServerMsg::Error { message }) => bail!("relay error: {message}"),
                Some(_) => continue,
                None => bail!("streamer control stream closed"),
            }
        }
    }

    pub async fn run(mut self, cfg: WorkloadConfig, window: MeasureWindow) -> Result<StreamerReport> {
        let queue = OutboundVideoQueue::new();
        let keyframe_requested = Arc::new(AtomicBool::new(true));
        let downlink_target_bps = Arc::new(AtomicU32::new(0));
        let uplink_target_bps = Arc::new(AtomicU32::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let downlink_samples = Arc::new(Mutex::new(Vec::<u32>::new()));
        let uplink_samples = Arc::new(Mutex::new(Vec::<u32>::new()));
        let effective_samples = Arc::new(Mutex::new(Vec::<u32>::new()));
        let app_queue_waits_us = Arc::new(Mutex::new(Vec::<u64>::with_capacity(1024)));
        let quinn_write_waits_us = Arc::new(Mutex::new(Vec::<u64>::with_capacity(1024)));
        let upload_write_resets = Arc::new(AtomicU64::new(0));
        let upload_queue_overflows = Arc::new(AtomicU64::new(0));
        let frames_generated = Arc::new(AtomicU64::new(0));
        let bytes_generated = Arc::new(AtomicU64::new(0));
        let keyframes_generated = Arc::new(AtomicU64::new(0));
        let voice_sent = Arc::new(AtomicU64::new(0));
        let screen_audio_sent = Arc::new(AtomicU64::new(0));
        let audio_send_failures = Arc::new(AtomicU64::new(0));
        let audio_tx_bytes = Arc::new(AtomicU64::new(0));

        let start_stats = self.conn.stats();

        // 1. Inbound control reader (RequestKeyframe + BitrateFeedback).
        let ctrl_task = {
            let mut ctrl_rx = self.ctrl_rx;
            let keyframe_requested = keyframe_requested.clone();
            let downlink_target_bps = downlink_target_bps.clone();
            let downlink_samples = downlink_samples.clone();
            let stop = stop.clone();
            tokio::spawn(async move {
                while !stop.load(Ordering::Relaxed) {
                    match read_ctrl(&mut ctrl_rx).await {
                        Ok(Some(ServerMsg::RequestKeyframe { share_id })) if share_id == SHARE_ID => {
                            keyframe_requested.store(true, Ordering::Release);
                        }
                        Ok(Some(ServerMsg::BitrateFeedback {
                            share_id,
                            min_target_bps,
                            ..
                        })) if share_id == SHARE_ID => {
                            downlink_target_bps.store(min_target_bps, Ordering::Relaxed);
                            if window.contains(Instant::now()) {
                                downlink_samples.lock().unwrap().push(min_target_bps);
                            }
                        }
                        Ok(Some(_)) => {}
                        Ok(None) | Err(_) => break,
                    }
                }
            })
        };

        // 2. Uplink 250 ms LinkSample task (exact mirror of core/quic/mod.rs:1028-1056).
        let uplink_task = {
            let conn = self.conn.clone();
            let queue = queue.clone();
            let uplink_target_bps = uplink_target_bps.clone();
            let uplink_samples = uplink_samples.clone();
            let stop = stop.clone();
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(Duration::from_millis(250));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut link = LinkSample::default();
                while !stop.load(Ordering::Relaxed) {
                    ticker.tick().await;
                    let now = Instant::now();
                    let st = conn.stats();
                    let metrics = conn.congestion_state().metrics();
                    let age = queue.age();
                    if let Some(sample) = link.update(
                        Counters {
                            at: now,
                            sent: st.path.sent_packets,
                            lost: st.path.lost_packets,
                            bytes: st.udp_tx.bytes,
                        },
                        metrics.congestion_window,
                        metrics.pacing_rate,
                        st.path.rtt,
                        age,
                    ) {
                        uplink_target_bps.store(sample.bps, Ordering::Relaxed);
                        if window.contains(now) {
                            uplink_samples.lock().unwrap().push(sample.bps);
                        }
                    }
                }
            })
        };

        // 3. GOP upload task (exact mirror of core/quic/mod.rs).
        let upload_task = {
            let conn = self.conn.clone();
            let queue = queue.clone();
            let keyframe_requested = keyframe_requested.clone();
            let upload_write_resets = upload_write_resets.clone();
            let audio_tx_bytes = audio_tx_bytes.clone();
            let app_queue_waits_us = app_queue_waits_us.clone();
            let quinn_write_waits_us = quinn_write_waits_us.clone();
            tokio::spawn(async move {
                let mut current: Option<SendStream> = None;
                let mut gop_started = Instant::now();
                let init_st = conn.stats();
                let mut backlog = VideoBacklogTracker::new(
                    init_st.udp_tx.bytes,
                    init_st.path.lost_bytes,
                    audio_tx_bytes.load(Ordering::Relaxed),
                );
                while let Some(frame) = queue.pop().await {
                    let t_dequeue = Instant::now();
                    let in_measure_window = window.contains(frame.enqueued);
                    if in_measure_window {
                        let q_us = t_dequeue.saturating_duration_since(frame.enqueued).as_micros() as u64;
                        app_queue_waits_us.lock().unwrap().push(q_us);
                    }
                    if conn.close_reason().is_some() || queue.closed.load(Ordering::Acquire) {
                        break;
                    }
                    if !frame.keyframe && current.is_none() {
                        continue;
                    }
                    let epoch = frame.gop_epoch;
                    queue.set_in_flight(Some(frame.enqueued));
                    if frame.keyframe {
                        if let Some(mut old) = current.take() {
                            let _ = old.set_priority(PRIORITY_VIDEO_DRAINING);
                            let _ = old.finish();
                        }
                        let open = tokio::select! {
                            biased;
                            _ = queue.wait_newer_keyframe(epoch) => {
                                queue.set_in_flight(None);
                                continue;
                            }
                            res = tokio::time::timeout(UPLOAD_WRITE_DEADLINE, conn.open_uni()) => res,
                        };
                        let Ok(Ok(stream)) = open else {
                            queue.set_in_flight(None);
                            queue.set_quinn_backlog(Duration::ZERO);
                            if window.contains(Instant::now()) {
                                upload_write_resets.fetch_add(1, Ordering::Relaxed);
                            }
                            queue.fail_gop(epoch, &keyframe_requested);
                            if conn.close_reason().is_some() {
                                break;
                            }
                            continue;
                        };
                        let _ = stream.set_priority(PRIORITY_VIDEO_ACTIVE);
                        gop_started = Instant::now();
                        let st = conn.stats();
                        backlog = VideoBacklogTracker::new(
                            st.udp_tx.bytes,
                            st.path.lost_bytes,
                            audio_tx_bytes.load(Ordering::Relaxed),
                        );
                        current = Some(stream);
                    }

                    {
                        let st = conn.stats();
                        let metrics = conn.congestion_state().metrics();
                        let (quinn_buffered, net_video_tx) = backlog.sample(
                            st.udp_tx.bytes,
                            st.path.lost_bytes,
                            audio_tx_bytes.load(Ordering::Relaxed),
                        );
                        let gop_elapsed = gop_started.elapsed();
                        let quinn_delay = if gop_elapsed < UPLOAD_IDR_BURST_GRACE {
                            Duration::ZERO
                        } else {
                            let observed_tx_bps = net_video_tx as f64 * 8.0 / gop_elapsed.as_secs_f64().max(0.01);
                            estimate_upload_backlog_delay(
                                quinn_buffered,
                                metrics.congestion_window,
                                metrics.pacing_rate,
                                observed_tx_bps,
                                st.path.rtt,
                            )
                        };
                        queue.set_quinn_backlog(quinn_delay);
                    }

                    let mut hdr = Vec::with_capacity(GOP_HEADER_LEN + VIDEO_FRAME_HEADER_LEN);
                    if frame.keyframe {
                        hdr.extend_from_slice(
                            &GopHeader {
                                streamer_id: 0,
                                share_id: SHARE_ID,
                                gop_id: epoch,
                                codec: VideoCodec::Av1,
                                width: 2560,
                                height: 1440,
                                fps: VIDEO_FPS as u16,
                                flags: 0,
                                color_flags: COLOR_BT709,
                            }
                            .encode(),
                        );
                    }
                    hdr.extend_from_slice(
                        &VideoFrameHeader {
                            timestamp_us: frame.timestamp_us,
                            flags: if frame.keyframe { FRAME_FLAG_KEYFRAME } else { 0 },
                            payload_len: frame.data.len() as u32,
                        }
                        .encode(),
                    );
                    let write_bytes = (hdr.len() + frame.data.len()) as u64;
                    let mut chunks = [hdr.into(), frame.data.into()];

                    let Some(stream) = current.as_mut() else {
                        queue.set_in_flight(None);
                        continue;
                    };
                    let remaining = UPLOAD_WRITE_DEADLINE.saturating_sub(frame.enqueued.elapsed());
                    let written = if remaining.is_zero() {
                        false
                    } else {
                        tokio::select! {
                            biased;
                            _ = queue.wait_newer_keyframe(epoch) => false,
                            res = tokio::time::timeout(remaining, async {
                                let mut slice = chunks.as_mut_slice();
                                while !slice.is_empty() {
                                    let w = stream.write_chunks(slice).await?;
                                    slice = &mut slice[w.chunks..];
                                }
                                Ok::<(), quinn::WriteError>(())
                            }) => matches!(res, Ok(Ok(()))),
                        }
                    };
                    queue.set_in_flight(None);
                    if written {
                        if in_measure_window {
                            let w_us = Instant::now().saturating_duration_since(t_dequeue).as_micros() as u64;
                            quinn_write_waits_us.lock().unwrap().push(w_us);
                        }
                        backlog.record_write(write_bytes);
                    } else {
                        let _ = stream.reset(GOP_RESET_CODE.into());
                        current = None;
                        queue.set_quinn_backlog(Duration::ZERO);
                        if window.contains(Instant::now()) {
                            upload_write_resets.fetch_add(1, Ordering::Relaxed);
                        }
                        queue.fail_gop(epoch, &keyframe_requested);
                        if conn.close_reason().is_some() {
                            break;
                        }
                    }
                }
                queue.set_quinn_backlog(Duration::ZERO);
                if let Some(mut old) = current {
                    let _ = old.reset(GOP_RESET_CODE.into());
                }
            })
        };

        // 4. 10 ms Opus voice + screen-audio datagram generator.
        let audio_task = {
            let conn = self.conn.clone();
            let stop = stop.clone();
            let voice_sent = voice_sent.clone();
            let screen_audio_sent = screen_audio_sent.clone();
            let audio_send_failures = audio_send_failures.clone();
            let audio_tx_bytes = audio_tx_bytes.clone();
            tokio::spawn(async move {
                let voice_seq = AtomicU16::new(0);
                let screen_seq = AtomicU16::new(0);
                let start = Instant::now();
                let mut tick_idx = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let target = start + Duration::from_millis(tick_idx * 10);
                    let now = Instant::now();
                    if target > now {
                        tokio::time::sleep(target - now).await;
                    }
                    let send_now = Instant::now();
                    if send_now > window.end {
                        break;
                    }
                    let send_us = send_now.saturating_duration_since(window.epoch).as_micros() as u64;
                    let ts_ms = (send_us / 1000) as u32;
                    let in_window = window.contains_us(send_us);

                    // 10 ms Opus voice (60 B payload).
                    let mut v_payload = vec![0x55u8; 60];
                    v_payload[..8].copy_from_slice(&send_us.to_le_bytes());
                    let v_pkt = AudioDatagram {
                        header: AudioDatagramHeader {
                            kind: AudioKind::Voice,
                            codec: AudioCodec::Opus,
                            channels: 1,
                            sender_id: 0,
                            share_id: 0,
                            seq: voice_seq.fetch_add(1, Ordering::Relaxed),
                            timestamp_ms: ts_ms,
                        },
                        payload: v_payload.into(),
                    };
                    if let Ok(wire) = v_pkt.encode() {
                        let wire_len = wire.len() as u64;
                        if conn.send_datagram(wire).is_ok() {
                            audio_tx_bytes.fetch_add(wire_len, Ordering::Relaxed);
                            if in_window {
                                voice_sent.fetch_add(1, Ordering::Relaxed);
                            }
                        } else if in_window {
                            audio_send_failures.fetch_add(1, Ordering::Relaxed);
                        }
                    }

                    // 10 ms stereo Opus screen-audio (160 B payload).
                    let mut s_payload = vec![0xAAu8; 160];
                    s_payload[..8].copy_from_slice(&send_us.to_le_bytes());
                    let s_pkt = AudioDatagram {
                        header: AudioDatagramHeader {
                            kind: AudioKind::ScreenAudio,
                            codec: AudioCodec::Opus,
                            channels: 2,
                            sender_id: 0,
                            share_id: SHARE_ID,
                            seq: screen_seq.fetch_add(1, Ordering::Relaxed),
                            timestamp_ms: ts_ms,
                        },
                        payload: s_payload.into(),
                    };
                    if let Ok(wire) = s_pkt.encode() {
                        let wire_len = wire.len() as u64;
                        if conn.send_datagram(wire).is_ok() {
                            audio_tx_bytes.fetch_add(wire_len, Ordering::Relaxed);
                            if in_window {
                                screen_audio_sent.fetch_add(1, Ordering::Relaxed);
                            }
                        } else if in_window {
                            audio_send_failures.fetch_add(1, Ordering::Relaxed);
                        }
                    }

                    tick_idx += 1;
                }
            })
        };

        // 5. Bursty 60 fps synthetic video encoder loop.
        let mut rng = SplitMix64::new(cfg.seed);
        let gen_start = Instant::now();
        let mut frame_seq = 0u64;
        let mut last_keyframe_at: Option<Instant> = None;
        let mut last_pli_honored: Option<Instant> = None;
        let mut active_bps = cfg.initial_bitrate_bps.clamp(cfg.min_bitrate_bps, cfg.max_bitrate_bps);
        let mut last_target_sample = Instant::now();

        while Instant::now() < window.end {
            let due = gen_start + Duration::from_micros(frame_seq * 1_000_000 / u64::from(VIDEO_FPS));
            let now = Instant::now();
            if due > now {
                tokio::time::sleep(due - now).await;
            }
            let t_gen = Instant::now();
            if t_gen >= window.end {
                break;
            }

            // Closed-loop bitrate update matching QuicVideoSink::target_bitrate().
            if let Some(fixed) = cfg.fixed_bitrate_bps {
                active_bps = fixed;
            } else {
                let dl = downlink_target_bps.load(Ordering::Relaxed);
                let ul = uplink_target_bps.load(Ordering::Relaxed);
                let combined = match (dl, ul) {
                    (0, 0) => None,
                    (d, 0) => Some(d),
                    (0, u) => Some(u),
                    (d, u) => Some(d.min(u)),
                };
                if let Some(target) = combined {
                    active_bps = target.clamp(cfg.min_bitrate_bps, cfg.max_bitrate_bps);
                }
            }
            if window.contains(t_gen) && t_gen.duration_since(last_target_sample) >= Duration::from_millis(250) {
                effective_samples.lock().unwrap().push(active_bps);
                last_target_sample = t_gen;
            }

            // Determine keyframe: initial frame, 4s periodic GOP, or PLI with 750ms cooldown.
            let periodic_idr = last_keyframe_at.is_none_or(|t| t_gen.duration_since(t) >= GOP_INTERVAL);
            let pli_ready = last_pli_honored.is_none_or(|t| t_gen.duration_since(t) >= STREAMER_PLI_COOLDOWN);
            let pli_idr = pli_ready && keyframe_requested.swap(false, Ordering::AcqRel);
            let is_keyframe = periodic_idr || pli_idr;
            if is_keyframe {
                last_keyframe_at = Some(t_gen);
                if pli_idr {
                    last_pli_honored = Some(t_gen);
                }
            }

            // Realistic bursty frame sizing preserving exact mean = active_bps.
            let avg_frame_bytes = (f64::from(active_bps) / 8.0) / f64::from(VIDEO_FPS);
            let bytes = if is_keyframe {
                (avg_frame_bytes * 6.5).clamp(4_000.0, 1_500_000.0) as usize
            } else {
                // Every 90 frames (1.5s), simulate a 12-frame high-motion burst (1.45x)
                // balanced by 0.92x calm frames so long-run average equals 1.0x target.
                let phase = frame_seq % 90;
                let burst_mult = if phase < 12 { 1.45 } else { 0.92 };
                let jitter_mult = 0.85 + rng.next_f64() * 0.30;
                (avg_frame_bytes * 0.97 * burst_mult * jitter_mult).clamp(512.0, 800_000.0) as usize
            };

            let mut data = vec![0x3Cu8; bytes.max(16)];
            let data_len = data.len() as u32;
            data[0..8].copy_from_slice(&frame_seq.to_le_bytes());
            data[8..12].copy_from_slice(&data_len.to_le_bytes());
            data[12..16].copy_from_slice(&FRAME_PAYLOAD_MAGIC.to_le_bytes());

            let ts_us_u64 = t_gen.saturating_duration_since(window.epoch).as_micros() as u64;
            let ts_us = ts_us_u64 as i64;
            let in_window = window.contains_us(ts_us_u64);
            if in_window {
                frames_generated.fetch_add(1, Ordering::Relaxed);
                bytes_generated.fetch_add(data.len() as u64, Ordering::Relaxed);
                if is_keyframe {
                    keyframes_generated.fetch_add(1, Ordering::Relaxed);
                }
            }

            let overflow = queue.push(OutboundFrame {
                enqueued: t_gen,
                timestamp_us: ts_us,
                keyframe: is_keyframe,
                gop_epoch: 0,
                data,
            });
            if overflow {
                keyframe_requested.store(true, Ordering::Release);
                if in_window {
                    upload_queue_overflows.fetch_add(1, Ordering::Relaxed);
                }
            }
            frame_seq += 1;
        }

        // Allow in-flight packets generated near window.end to drain (up to timely limit + margin).
        tokio::time::sleep(Duration::from_millis(550)).await;
        let end_stats = self.conn.stats();
        stop.store(true, Ordering::Release);
        queue.close();
        let _ = write_ctrl(
            &mut self.ctrl_tx,
            &ClientMsg::Presence {
                share_id: 0,
                mic: false,
                muted: true,
                deafened: false,
                sharing: false,
                stream_audio: false,
                active_codec: None,
                encode_codecs: None,
            },
        )
        .await;
        ctrl_task.abort();
        uplink_task.abort();
        upload_task.abort();
        audio_task.abort();
        self.conn.close(VarInt::from_u32(0), b"bench done");
        self.endpoint.close(VarInt::from_u32(0), b"bench done");

        let secs = window.secs();
        let dl_vec = downlink_samples.lock().unwrap().clone();
        let ul_vec = uplink_samples.lock().unwrap().clone();
        let eff_vec = effective_samples.lock().unwrap().clone();
        let app_q_vec = app_queue_waits_us.lock().unwrap().clone();
        let quinn_w_vec = quinn_write_waits_us.lock().unwrap().clone();

        Ok(StreamerReport {
            frames_generated: frames_generated.load(Ordering::Relaxed),
            generated_mbps: (bytes_generated.load(Ordering::Relaxed) as f64 * 8.0) / 1_000_000.0 / secs,
            keyframes_generated: keyframes_generated.load(Ordering::Relaxed),
            upload_queue_overflows: upload_queue_overflows.load(Ordering::Relaxed),
            upload_write_resets: upload_write_resets.load(Ordering::Relaxed),
            app_queue_wait: LatencySummary::from_us(app_q_vec),
            quinn_write_wait: LatencySummary::from_us(quinn_w_vec),
            uplink_budget: BudgetSummary::from_bps(&ul_vec),
            downlink_budget: BudgetSummary::from_bps(&dl_vec),
            effective_target: BudgetSummary::from_bps(&eff_vec),
            voice_sent: voice_sent.load(Ordering::Relaxed),
            screen_audio_sent: screen_audio_sent.load(Ordering::Relaxed),
            audio_send_failures: audio_send_failures.load(Ordering::Relaxed),
            quic_sent_packets: end_stats
                .path
                .sent_packets
                .saturating_sub(start_stats.path.sent_packets),
            quic_lost_packets: end_stats
                .path
                .lost_packets
                .saturating_sub(start_stats.path.lost_packets),
        })
    }
}

struct SimDecoderQueue {
    gop_id: Option<u64>,
    waiting_for_idr: bool,
    packets: VecDeque<Instant>,
}

impl SimDecoderQueue {
    fn new() -> Self {
        Self {
            gop_id: None,
            waiting_for_idr: true,
            packets: VecDeque::with_capacity(DECODER_MAX_QUEUE),
        }
    }

    fn push(&mut self, now: Instant, gop_id: u64, keyframe: bool) -> bool {
        if keyframe {
            if self.gop_id.is_some_and(|cur| gop_id < cur) {
                return false;
            }
            self.gop_id = Some(gop_id);
            self.packets.clear();
            self.waiting_for_idr = false;
        } else if self.waiting_for_idr || self.gop_id != Some(gop_id) {
            return false;
        } else if self.packets.len() >= DECODER_MAX_QUEUE
            || self
                .packets
                .front()
                .is_some_and(|t| now.saturating_duration_since(*t) >= DECODER_MAX_AGE)
        {
            self.packets.clear();
            self.waiting_for_idr = true;
            return false;
        }
        self.packets.push_back(now);
        true
    }
}

struct ViewerMetrics {
    decodable_frames: u64,
    timely_goodput_bytes: u64,
    total_goodput_bytes: u64,
    late_frames: u64,
    frame_latencies_us: Vec<u64>,
    gop_resets: u64,
    decoder_overflows: u64,
    plis_sent: u64,
    gap_started_at: Option<Instant>,
    idr_recoveries_us: Vec<u64>,
    voice_received: u64,
    voice_latencies_us: Vec<u64>,
    screen_audio_received: u64,
    screen_audio_latencies_us: Vec<u64>,
}

impl ViewerMetrics {
    fn new() -> Self {
        Self {
            decodable_frames: 0,
            timely_goodput_bytes: 0,
            total_goodput_bytes: 0,
            late_frames: 0,
            frame_latencies_us: Vec::with_capacity(1024),
            gop_resets: 0,
            decoder_overflows: 0,
            plis_sent: 0,
            gap_started_at: None,
            idr_recoveries_us: Vec::new(),
            voice_received: 0,
            voice_latencies_us: Vec::with_capacity(2048),
            screen_audio_received: 0,
            screen_audio_latencies_us: Vec::with_capacity(2048),
        }
    }

    fn note_gap(&mut self, now: Instant, window: MeasureWindow) {
        if window.contains(now) && self.gap_started_at.is_none() {
            self.gap_started_at = Some(now);
        }
    }
}

pub struct BenchViewer {
    name: String,
    is_slow: bool,
    endpoint: Endpoint,
    conn: Connection,
    streamer_id: u32,
    ctrl_tx: SendStream,
    ctrl_rx: RecvStream,
}

impl BenchViewer {
    pub async fn connect_and_watch(
        name: String,
        is_slow: bool,
        addr: SocketAddr,
        cert_sha256: &str,
        room: &str,
        streamer_id: u32,
    ) -> Result<Self> {
        let endpoint = connect_endpoint(cert_sha256)?;
        let conn = tokio::time::timeout(Duration::from_secs(10), endpoint.connect(addr, "localhost")?)
            .await
            .context("viewer QUIC connect timeout")??;
        let (mut ctrl_tx, mut ctrl_rx) = conn.open_bi().await?;
        let _ = ctrl_tx.set_priority(PRIORITY_CONTROL);
        write_ctrl(
            &mut ctrl_tx,
            &ClientMsg::Hello {
                protocol_version: PROTOCOL_VERSION,
                room: room.into(),
                room_secret: String::new(),
                display_name: name.clone(),
                encode_codecs: VideoCodec::PREFERRED_ORDER.to_vec(),
                decode_codecs: VideoCodec::PREFERRED_ORDER.to_vec(),
            },
        )
        .await?;
        let mut host_sharing = false;
        match tokio::time::timeout(Duration::from_secs(5), read_ctrl(&mut ctrl_rx)).await?? {
            Some(ServerMsg::Welcome { peers, .. }) => {
                if peers
                    .iter()
                    .any(|p| p.peer_id == streamer_id && p.sharing && p.share_id == SHARE_ID)
                {
                    host_sharing = true;
                }
            }
            other => bail!("viewer expected Welcome, got {other:?}"),
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !host_sharing {
            let rem = deadline.saturating_duration_since(Instant::now());
            ensure!(!rem.is_zero(), "viewer timed out waiting for host sharing presence");
            match tokio::time::timeout(rem, read_ctrl(&mut ctrl_rx)).await?? {
                Some(ServerMsg::PeerUpdated(p)) | Some(ServerMsg::PeerJoined(p))
                    if p.peer_id == streamer_id && p.sharing && p.share_id == SHARE_ID =>
                {
                    host_sharing = true;
                }
                Some(_) => {}
                None => bail!("viewer control stream closed"),
            }
        }
        write_ctrl(
            &mut ctrl_tx,
            &ClientMsg::Watch {
                streamer_id,
                share_id: SHARE_ID,
                subscribe: true,
            },
        )
        .await?;
        Ok(Self {
            name,
            is_slow,
            endpoint,
            conn,
            streamer_id,
            ctrl_tx,
            ctrl_rx,
        })
    }

    pub fn spawn_run(
        self,
        window: MeasureWindow,
        stop_signal: Arc<AtomicBool>,
    ) -> tokio::task::JoinHandle<Result<ViewerRawResult>> {
        tokio::spawn(async move { self.run_inner(window, stop_signal).await })
    }

    async fn run_inner(mut self, window: MeasureWindow, stop: Arc<AtomicBool>) -> Result<ViewerRawResult> {
        let metrics = Arc::new(Mutex::new(ViewerMetrics::new()));
        let latest_gop = Arc::new(AtomicU64::new(0));
        let superseded = Arc::new(Notify::new());
        let decoder = Arc::new(Mutex::new(SimDecoderQueue::new()));
        let decoder_notify = Arc::new(Notify::new());
        let (pli_tx, mut pli_rx) = mpsc::unbounded_channel::<ClientMsg>();
        let last_pli = Arc::new(Mutex::new(None::<Instant>));

        let request_pli: Arc<dyn Fn() + Send + Sync> = {
            let pli_tx = pli_tx.clone();
            let last_pli = last_pli.clone();
            let metrics = metrics.clone();
            let streamer_id = self.streamer_id;
            Arc::new(move || {
                let now = Instant::now();
                let mut guard = last_pli.lock().unwrap();
                if guard.is_none_or(|prev| now.saturating_duration_since(prev) >= DECODER_OVERFLOW_PLI_COOLDOWN) {
                    *guard = Some(now);
                    if window.contains(now) {
                        metrics.lock().unwrap().plis_sent += 1;
                    }
                    let _ = pli_tx.send(ClientMsg::RequestKeyframe {
                        streamer_id,
                        share_id: SHARE_ID,
                    });
                }
            })
        };

        // Control writer task for PLI messages.
        let ctrl_writer = {
            let mut ctrl_tx = self.ctrl_tx;
            tokio::spawn(async move {
                while let Some(msg) = pli_rx.recv().await {
                    if write_ctrl(&mut ctrl_tx, &msg).await.is_err() {
                        break;
                    }
                }
            })
        };

        // Drain inbound control messages so stream flow control stays open.
        let ctrl_reader = {
            let stop = stop.clone();
            tokio::spawn(async move {
                while !stop.load(Ordering::Relaxed) {
                    if read_ctrl(&mut self.ctrl_rx).await.ok().flatten().is_none() {
                        break;
                    }
                }
            })
        };

        // Simulated hardware decoder consumer (~2 ms per frame).
        let decoder_task = {
            let decoder = decoder.clone();
            let decoder_notify = decoder_notify.clone();
            let stop = stop.clone();
            tokio::spawn(async move {
                while !stop.load(Ordering::Relaxed) {
                    let has_pkt = {
                        let mut q = decoder.lock().unwrap();
                        q.packets.pop_front().is_some()
                    };
                    if has_pkt {
                        tokio::time::sleep(DECODER_FRAME_TIME).await;
                    } else {
                        let notified = decoder_notify.notified();
                        if decoder.lock().unwrap().packets.is_empty() && !stop.load(Ordering::Relaxed) {
                            let _ = tokio::time::timeout(Duration::from_millis(20), notified).await;
                        }
                    }
                }
            })
        };

        // Audio datagram receiver.
        let audio_task = {
            let conn = self.conn.clone();
            let metrics = metrics.clone();
            let streamer_id = self.streamer_id;
            let stop = stop.clone();
            tokio::spawn(async move {
                while !stop.load(Ordering::Relaxed) {
                    let Ok(raw) = conn.read_datagram().await else {
                        break;
                    };
                    let now = Instant::now();
                    let Ok(pkt) = AudioDatagram::decode(raw) else {
                        continue;
                    };
                    if pkt.header.sender_id != streamer_id || pkt.payload.len() < 8 {
                        continue;
                    }
                    let send_us = u64::from_le_bytes(pkt.payload[..8].try_into().unwrap());
                    if !window.contains_us(send_us) {
                        continue;
                    }
                    let now_us = now.saturating_duration_since(window.epoch).as_micros() as u64;
                    let lat_us = now_us.saturating_sub(send_us);
                    let mut m = metrics.lock().unwrap();
                    match pkt.header.kind {
                        AudioKind::Voice => {
                            m.voice_received += 1;
                            m.voice_latencies_us.push(lat_us);
                        }
                        AudioKind::ScreenAudio => {
                            m.screen_audio_received += 1;
                            m.screen_audio_latencies_us.push(lat_us);
                        }
                    }
                }
            })
        };

        // Inbound video GOP uni-stream acceptor (exact mirror of core/quic/mod.rs:1466-1550).
        let video_task = {
            let conn = self.conn.clone();
            let metrics = metrics.clone();
            let latest_gop = latest_gop.clone();
            let superseded = superseded.clone();
            let decoder = decoder.clone();
            let decoder_notify = decoder_notify.clone();
            let request_pli = request_pli.clone();
            let streamer_id = self.streamer_id;
            let stop = stop.clone();
            tokio::spawn(async move {
                while !stop.load(Ordering::Relaxed) {
                    let Ok(mut recv) = conn.accept_uni().await else {
                        break;
                    };
                    let metrics = metrics.clone();
                    let latest_gop = latest_gop.clone();
                    let superseded = superseded.clone();
                    let decoder = decoder.clone();
                    let decoder_notify = decoder_notify.clone();
                    let request_pli = request_pli.clone();
                    let stop = stop.clone();
                    tokio::spawn(async move {
                        let mut hdr_buf = [0u8; GOP_HEADER_LEN];
                        if recv.read_exact(&mut hdr_buf).await.is_err() {
                            return;
                        }
                        let Ok(gop) = GopHeader::decode(&hdr_buf) else {
                            return;
                        };
                        if gop.streamer_id != streamer_id || gop.share_id != SHARE_ID {
                            let _ = recv.stop(GOP_RESET_CODE.into());
                            return;
                        }
                        if latest_gop.fetch_max(gop.gop_id, Ordering::AcqRel) >= gop.gop_id {
                            let _ = recv.stop(GOP_RESET_CODE.into());
                            return;
                        }
                        superseded.notify_waiters();

                        let mut first = true;
                        let mut last_frame_seq: Option<u64> = None;
                        let mut read_buf = Vec::<u8>::with_capacity(64 * 1024);
                        loop {
                            if stop.load(Ordering::Relaxed) {
                                break;
                            }
                            let sup = superseded.notified();
                            if latest_gop.load(Ordering::Acquire) != gop.gop_id {
                                let _ = recv.stop(GOP_RESET_CODE.into());
                                break;
                            }
                            let frame = tokio::select! {
                                biased;
                                _ = sup => {
                                    let _ = recv.stop(GOP_RESET_CODE.into());
                                    break;
                                }
                                res = read_video_frame(&mut recv, &mut read_buf) => res,
                            };
                            let (fhdr, data) = match frame {
                                Ok(Some(f)) => f,
                                Ok(None) => break,
                                Err(_) => {
                                    // Match core/quic/mod.rs:1696: do not send a viewer PLI on
                                    // stream Reset (relay already initiates PLI on overflow, and
                                    // normal 4s GOP handovers reset the outgoing stream).
                                    if latest_gop.load(Ordering::Acquire) == gop.gop_id {
                                        let now = Instant::now();
                                        let mut m = metrics.lock().unwrap();
                                        if window.contains(now) {
                                            m.gop_resets += 1;
                                        }
                                        m.note_gap(now, window);
                                    }
                                    break;
                                }
                            };
                            let now = Instant::now();
                            if first && !fhdr.is_keyframe() {
                                let _ = recv.stop(GOP_RESET_CODE.into());
                                let mut m = metrics.lock().unwrap();
                                if window.contains(now) {
                                    m.gop_resets += 1;
                                }
                                m.note_gap(now, window);
                                drop(m);
                                request_pli();
                                break;
                            }
                            first = false;

                            // Validate payload integrity & strictly increasing frame_seq within GOP.
                            if data.len() < 16 {
                                continue;
                            }
                            let seq = u64::from_le_bytes(data[0..8].try_into().unwrap());
                            let exp_len = u32::from_le_bytes(data[8..12].try_into().unwrap()) as usize;
                            let magic = u32::from_le_bytes(data[12..16].try_into().unwrap());
                            if exp_len != data.len() || magic != FRAME_PAYLOAD_MAGIC {
                                continue;
                            }
                            if last_frame_seq.is_some_and(|prev| seq <= prev) {
                                continue;
                            }
                            last_frame_seq = Some(seq);

                            if latest_gop.load(Ordering::Acquire) != gop.gop_id {
                                let _ = recv.stop(GOP_RESET_CODE.into());
                                break;
                            }

                            let accepted = decoder.lock().unwrap().push(now, gop.gop_id, fhdr.is_keyframe());
                            if !accepted {
                                let _ = recv.stop(GOP_RESET_CODE.into());
                                let mut m = metrics.lock().unwrap();
                                if window.contains(now) {
                                    m.decoder_overflows += 1;
                                    m.gop_resets += 1;
                                }
                                m.note_gap(now, window);
                                drop(m);
                                request_pli();
                                break;
                            }
                            decoder_notify.notify_one();

                            let gen_us = fhdr.timestamp_us.max(0) as u64;
                            if window.contains_us(gen_us) {
                                let now_us = now.saturating_duration_since(window.epoch).as_micros() as u64;
                                let lat_us = now_us.saturating_sub(gen_us);
                                let mut m = metrics.lock().unwrap();
                                m.decodable_frames += 1;
                                m.total_goodput_bytes += data.len() as u64;
                                m.frame_latencies_us.push(lat_us);
                                if lat_us > TIMELY_E2E_LIMIT_US {
                                    m.late_frames += 1;
                                } else {
                                    m.timely_goodput_bytes += data.len() as u64;
                                }
                                if fhdr.is_keyframe()
                                    && let Some(gap_start) = m.gap_started_at.take()
                                {
                                    let rec_us = now.saturating_duration_since(gap_start).as_micros() as u64;
                                    m.idr_recoveries_us.push(rec_us);
                                }
                            }
                        }
                    });
                }
            })
        };

        // Wait until stop signal after measurement window ends.
        while !stop.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        drop(pli_tx);
        ctrl_writer.abort();
        ctrl_reader.abort();
        decoder_task.abort();
        audio_task.abort();
        video_task.abort();
        self.conn.close(VarInt::from_u32(0), b"bench done");
        self.endpoint.close(VarInt::from_u32(0), b"bench done");

        let m = metrics.lock().unwrap();
        Ok(ViewerRawResult {
            name: self.name,
            is_slow: self.is_slow,
            decodable_frames: m.decodable_frames,
            timely_goodput_bytes: m.timely_goodput_bytes,
            total_goodput_bytes: m.total_goodput_bytes,
            late_frames: m.late_frames,
            frame_latencies_us: m.frame_latencies_us.clone(),
            gop_resets: m.gop_resets,
            decoder_overflows: m.decoder_overflows,
            plis_sent: m.plis_sent,
            idr_recoveries_us: m.idr_recoveries_us.clone(),
            voice_received: m.voice_received,
            voice_latencies_us: m.voice_latencies_us.clone(),
            screen_audio_received: m.screen_audio_received,
            screen_audio_latencies_us: m.screen_audio_latencies_us.clone(),
        })
    }
}

pub struct ViewerRawResult {
    pub name: String,
    pub is_slow: bool,
    pub decodable_frames: u64,
    pub timely_goodput_bytes: u64,
    pub total_goodput_bytes: u64,
    pub late_frames: u64,
    pub frame_latencies_us: Vec<u64>,
    pub gop_resets: u64,
    pub decoder_overflows: u64,
    pub plis_sent: u64,
    pub idr_recoveries_us: Vec<u64>,
    pub voice_received: u64,
    pub voice_latencies_us: Vec<u64>,
    pub screen_audio_received: u64,
    pub screen_audio_latencies_us: Vec<u64>,
}

impl ViewerRawResult {
    pub fn into_report(self, window: MeasureWindow, streamer: &StreamerReport) -> ViewerReport {
        let secs = window.secs();
        let gen_frames = streamer.frames_generated.max(1);
        let dropped = gen_frames.saturating_sub(self.decodable_frames);
        let voice_sent = streamer.voice_sent.max(1);
        let screen_sent = streamer.screen_audio_sent.max(1);
        let within_100 = self.frame_latencies_us.iter().filter(|&&u| u <= 100_000).count() as f64;
        let within_150 = self.frame_latencies_us.iter().filter(|&&u| u <= 150_000).count() as f64;
        let within_250 = self.frame_latencies_us.iter().filter(|&&u| u <= 250_000).count() as f64;
        ViewerReport {
            name: self.name,
            is_slow: self.is_slow,
            decodable_frames: self.decodable_frames,
            delivered_fps: self.decodable_frames as f64 / secs,
            timely_goodput_mbps: (self.timely_goodput_bytes as f64 * 8.0) / 1_000_000.0 / secs,
            total_goodput_mbps: (self.total_goodput_bytes as f64 * 8.0) / 1_000_000.0 / secs,
            late_frames_over_500ms: self.late_frames,
            within_100ms_pct: within_100 * 100.0 / (gen_frames as f64),
            within_150ms_pct: within_150 * 100.0 / (gen_frames as f64),
            within_250ms_pct: within_250 * 100.0 / (gen_frames as f64),
            frame_drop_pct: (dropped as f64) * 100.0 / (gen_frames as f64),
            frame_latency: LatencySummary::from_us(self.frame_latencies_us),
            gop_resets: self.gop_resets,
            decoder_overflows: self.decoder_overflows,
            plis_sent: self.plis_sent,
            idr_recovery: LatencySummary::from_us(self.idr_recoveries_us),
            voice_delivery_pct: (self.voice_received as f64) * 100.0 / (voice_sent as f64),
            voice_latency: LatencySummary::from_us(self.voice_latencies_us),
            screen_audio_delivery_pct: (self.screen_audio_received as f64) * 100.0 / (screen_sent as f64),
            screen_audio_latency: LatencySummary::from_us(self.screen_audio_latencies_us),
        }
    }
}

async fn read_video_frame(recv: &mut RecvStream, buf: &mut Vec<u8>) -> Result<Option<(VideoFrameHeader, Vec<u8>)>> {
    loop {
        if buf.len() >= VIDEO_FRAME_HEADER_LEN {
            let header = VideoFrameHeader::decode(&buf[..VIDEO_FRAME_HEADER_LEN])?;
            let total = VIDEO_FRAME_HEADER_LEN + header.payload_len as usize;
            if buf.len() >= total {
                let tail = buf.split_off(total);
                let mut packet = std::mem::replace(buf, tail);
                packet.drain(..VIDEO_FRAME_HEADER_LEN);
                return Ok(Some((header, packet)));
            }
            let need = (total - buf.len()).min(256 * 1024);
            buf.reserve(need);
        }
        match recv.read_chunk(usize::MAX, true).await? {
            Some(chunk) => buf.extend_from_slice(&chunk.bytes),
            None => {
                if buf.is_empty() {
                    return Ok(None);
                }
                bail!("truncated video frame ({} trailing bytes)", buf.len());
            }
        }
    }
}
