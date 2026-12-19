//! Deterministic in-process UDP network impairment (netem) proxy.
//!
//! Emulates EasyTier WAN paths (RTT, jitter, uniform or Gilbert-Elliott burst
//! loss, and FIFO serialization bandwidth caps with bounded BDP tail-drop
//! queues) completely in-process with zero external tools.

use std::cmp::Ordering as CmpOrdering;
use std::collections::BinaryHeap;
use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

/// Requests 1 ms multimedia timer granularity on Windows so 60 fps / 10 ms
/// pacing and netem delay queues are not quantized to 15.6 ms OS ticks.
pub struct HighResTimerGuard {
    #[cfg(windows)]
    active: bool,
}

#[cfg(windows)]
#[link(name = "winmm")]
unsafe extern "system" {
    fn timeBeginPeriod(u_period: u32) -> u32;
    fn timeEndPeriod(u_period: u32) -> u32;
}

impl HighResTimerGuard {
    pub fn acquire() -> Self {
        #[cfg(windows)]
        {
            // TIMERR_NOERROR == 0
            let ok = unsafe { timeBeginPeriod(1) } == 0;
            Self { active: ok }
        }
        #[cfg(not(windows))]
        {
            Self {}
        }
    }
}

impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.active {
            unsafe {
                timeEndPeriod(1);
            }
        }
    }
}

#[cfg(windows)]
#[link(name = "ws2_32")]
unsafe extern "system" {
    fn setsockopt(s: usize, level: i32, optname: i32, optval: *const i8, optlen: i32) -> i32;
}

/// Configures generous OS UDP buffers on the proxy's own sockets so the proxy
/// never introduces unintended OS kernel drops before our deterministic netem
/// model evaluates each packet. Client and relay endpoints remain untouched so
/// they reflect real production socket tuning.
fn enlarge_proxy_socket_buffers(sock: &UdpSocket, bytes: i32) {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        const SOL_SOCKET: i32 = 0xffff;
        const SO_SNDBUF: i32 = 0x1001;
        const SO_RCVBUF: i32 = 0x1002;
        let raw = sock.as_raw_socket() as usize;
        let opt_ptr = (&raw const bytes).cast::<i8>();
        let opt_len = std::mem::size_of::<i32>() as i32;
        unsafe {
            let _ = setsockopt(raw, SOL_SOCKET, SO_SNDBUF, opt_ptr, opt_len);
            let _ = setsockopt(raw, SOL_SOCKET, SO_RCVBUF, opt_ptr, opt_len);
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (sock, bytes);
    }
}

/// Fast deterministic PRNG (SplitMix64) for reproducible loss and jitter.
#[derive(Clone, Debug)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform float in `[0.0, 1.0)`.
    pub fn next_f64(&mut self) -> f64 {
        // Use top 53 bits for full f64 mantissa precision.
        ((self.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
    }
}

/// Impairment profile applied per direction of a `NetemLink`.
#[derive(Clone, Copy, Debug)]
pub struct LinkConfig {
    /// Propagation delay per direction (total RTT = `2 * one_way_delay`).
    pub one_way_delay: Duration,
    /// Symmetric per-packet jitter bound (`±jitter`, clamped monotonic).
    pub jitter: Duration,
    /// Steady-state packet loss probability in `[0.0, 1.0)`.
    pub loss_rate: f64,
    /// Average consecutive dropped packets per loss event.
    /// `<= 1.0` uses independent Bernoulli loss; `> 1.0` uses a 2-state
    /// Gilbert-Elliott Markov burst model with steady-state drop `loss_rate`.
    pub burst_avg_len: f64,
    /// Bottleneck link capacity in bits/sec (`0` = unbounded).
    pub bandwidth_bps: u64,
    /// Maximum router queue delay before tail-drop (prevents unbounded proxy
    /// bufferbloat when `bandwidth_bps > 0`).
    pub max_queue_delay: Duration,
}

impl LinkConfig {
    pub fn wan(rtt_ms: u64, jitter_ms: u64, loss_rate: f64, bandwidth_mbps: u64) -> Self {
        Self {
            one_way_delay: Duration::from_micros(rtt_ms * 500),
            jitter: Duration::from_millis(jitter_ms),
            loss_rate,
            burst_avg_len: 1.0,
            bandwidth_bps: bandwidth_mbps * 1_000_000,
            // ~1.5-2x typical RTT, capped realistically like an EasyTier/router queue.
            max_queue_delay: Duration::from_millis((rtt_ms * 2).clamp(40, 120)),
        }
    }

    pub fn with_burst(mut self, avg_burst_len: f64) -> Self {
        self.burst_avg_len = avg_burst_len;
        self
    }

    pub fn with_max_queue_delay(mut self, max_queue_delay: Duration) -> Self {
        self.max_queue_delay = max_queue_delay;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropReason {
    Loss,
    QueueOverflow,
}

/// Pure deterministic impairment state machine for one direction of a link.
pub struct PipeModel {
    cfg: LinkConfig,
    rng: SplitMix64,
    in_bad_state: bool,
    p_good_to_bad: f64,
    p_bad_to_good: f64,
    jitter_state_us: f64,
    next_tx_free: Option<Instant>,
    last_deliver_at: Option<Instant>,
}

impl PipeModel {
    pub fn new(cfg: LinkConfig, seed: u64) -> Self {
        let loss = cfg.loss_rate.clamp(0.0, 0.999);
        let (p_g2b, p_b2g) = if cfg.burst_avg_len > 1.0 && loss > 0.0 {
            let r = (1.0 / cfg.burst_avg_len).clamp(0.001, 1.0);
            let p = (loss * r / (1.0 - loss)).clamp(0.0, 1.0);
            (p, r)
        } else {
            (loss, 1.0)
        };
        Self {
            cfg,
            rng: SplitMix64::new(seed),
            in_bad_state: false,
            p_good_to_bad: p_g2b,
            p_bad_to_good: p_b2g,
            jitter_state_us: 0.0,
            next_tx_free: None,
            last_deliver_at: None,
        }
    }

    /// Evaluates one packet arriving at `now` with UDP payload size `bytes`.
    /// Returns `Ok(deliver_at)` or `Err(DropReason)`.
    pub fn on_packet(&mut self, now: Instant, bytes: usize) -> std::result::Result<Instant, DropReason> {
        // 1. Deterministic random / bursty loss.
        if self.cfg.loss_rate > 0.0 {
            let u = self.rng.next_f64();
            if self.cfg.burst_avg_len > 1.0 {
                if self.in_bad_state {
                    if u < self.p_bad_to_good {
                        self.in_bad_state = false;
                    }
                } else if u < self.p_good_to_bad {
                    self.in_bad_state = true;
                }
                if self.in_bad_state {
                    return Err(DropReason::Loss);
                }
            } else if u < self.cfg.loss_rate {
                return Err(DropReason::Loss);
            }
        }

        // 2. Bottleneck serialization + bounded tail-drop queue.
        // Include IPv4 (20 B) + UDP (8 B) wire overhead.
        let wire_bytes = bytes.saturating_add(28) as f64;
        let depart = if self.cfg.bandwidth_bps > 0 {
            let tx_start = self.next_tx_free.map_or(now, |free| free.max(now));
            let queue_delay = tx_start.saturating_duration_since(now);
            if queue_delay > self.cfg.max_queue_delay {
                return Err(DropReason::QueueOverflow);
            }
            let serial_secs = (wire_bytes * 8.0) / (self.cfg.bandwidth_bps as f64);
            let done = tx_start + Duration::from_secs_f64(serial_secs);
            self.next_tx_free = Some(done);
            done
        } else {
            now
        };

        // 3. One-way propagation delay + smooth AR(1) correlated jitter (FIFO-preserving).
        // Using a bounded correlated jitter walk avoids independent per-packet
        // reordering bursts at 80 Mbps while keeping mean delay centered on `one_way_delay`.
        let jitter_us = self.cfg.jitter.as_micros() as f64;
        if jitter_us > 0.0 {
            let step = (self.rng.next_f64() * 2.0 - 1.0) * (jitter_us * 0.15);
            self.jitter_state_us = (self.jitter_state_us * 0.96 + step).clamp(-jitter_us, jitter_us);
        } else {
            self.jitter_state_us = 0.0;
        }
        let delay_us = (self.cfg.one_way_delay.as_micros() as f64 + self.jitter_state_us).max(0.0);
        let mut deliver_at = depart + Duration::from_micros(delay_us as u64);
        if let Some(prev) = self.last_deliver_at
            && deliver_at < prev
        {
            deliver_at = prev;
        }
        self.last_deliver_at = Some(deliver_at);
        Ok(deliver_at)
    }
}

#[derive(Default)]
pub struct DirectionCounters {
    pub in_packets: AtomicU64,
    pub in_bytes: AtomicU64,
    pub out_packets: AtomicU64,
    pub out_bytes: AtomicU64,
    pub dropped_loss: AtomicU64,
    pub dropped_queue: AtomicU64,
    pub max_pacer_lag_us: AtomicU64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DirectionSnapshot {
    pub in_packets: u64,
    pub out_packets: u64,
    pub dropped_loss: u64,
    pub dropped_queue: u64,
    pub max_pacer_lag_us: u64,
}

impl DirectionCounters {
    pub fn snapshot(&self) -> DirectionSnapshot {
        DirectionSnapshot {
            in_packets: self.in_packets.load(Ordering::Relaxed),
            out_packets: self.out_packets.load(Ordering::Relaxed),
            dropped_loss: self.dropped_loss.load(Ordering::Relaxed),
            dropped_queue: self.dropped_queue.load(Ordering::Relaxed),
            max_pacer_lag_us: self.max_pacer_lag_us.load(Ordering::Relaxed),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Direction {
    ClientToRelay,
    RelayToClient,
}

struct ScheduledPacket {
    deliver_at: Instant,
    seq: u64,
    dir: Direction,
    data: Vec<u8>,
}

impl PartialEq for ScheduledPacket {
    fn eq(&self, other: &Self) -> bool {
        self.deliver_at == other.deliver_at && self.seq == other.seq
    }
}

impl Eq for ScheduledPacket {}

impl PartialOrd for ScheduledPacket {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for ScheduledPacket {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        // Min-heap ordering for BinaryHeap (earliest deliver_at popped first).
        other
            .deliver_at
            .cmp(&self.deliver_at)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

/// Bidirectional in-process UDP netem tunnel for one QUIC peer <-> relay path.
pub struct NetemLink {
    local_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    queue: Arc<(Mutex<BinaryHeap<ScheduledPacket>>, Condvar)>,
    c2r_stats: Arc<DirectionCounters>,
    r2c_stats: Arc<DirectionCounters>,
    threads: Vec<JoinHandle<()>>,
}

impl NetemLink {
    pub fn spawn(relay_addr: SocketAddr, cfg: LinkConfig, seed: u64) -> Result<Self> {
        let client_sock = UdpSocket::bind("127.0.0.1:0").context("bind netem client-facing UDP socket")?;
        let relay_sock = UdpSocket::bind("127.0.0.1:0").context("bind netem relay-facing UDP socket")?;
        enlarge_proxy_socket_buffers(&client_sock, 8 * 1024 * 1024);
        enlarge_proxy_socket_buffers(&relay_sock, 8 * 1024 * 1024);
        client_sock.set_read_timeout(Some(Duration::from_millis(25)))?;
        relay_sock.set_read_timeout(Some(Duration::from_millis(25)))?;
        relay_sock.connect(relay_addr)?;

        let local_addr = client_sock.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let queue = Arc::new((
            Mutex::new(BinaryHeap::<ScheduledPacket>::with_capacity(4096)),
            Condvar::new(),
        ));
        let client_peer: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));
        let c2r_stats = Arc::new(DirectionCounters::default());
        let r2c_stats = Arc::new(DirectionCounters::default());
        let next_seq = Arc::new(AtomicU64::new(0));

        let mut threads = Vec::with_capacity(3);

        // Thread 1: Client -> Relay receiver.
        {
            let sock = client_sock.try_clone()?;
            let stop = stop.clone();
            let queue = queue.clone();
            let peer_slot = client_peer.clone();
            let stats = c2r_stats.clone();
            let next_seq = next_seq.clone();
            let mut pipe = PipeModel::new(cfg, seed ^ 0xA5A5_1111_2222_3333);
            threads.push(thread::Builder::new().name("netem-c2r".into()).spawn(move || {
                let mut buf = vec![0u8; 65_536];
                while !stop.load(Ordering::Relaxed) {
                    match sock.recv_from(&mut buf) {
                        Ok((n, from)) => {
                            let now = Instant::now();
                            {
                                let mut guard = peer_slot.lock().unwrap();
                                if *guard != Some(from) {
                                    *guard = Some(from);
                                }
                            }
                            stats.in_packets.fetch_add(1, Ordering::Relaxed);
                            stats.in_bytes.fetch_add(n as u64, Ordering::Relaxed);
                            match pipe.on_packet(now, n) {
                                Ok(deliver_at) => {
                                    let seq = next_seq.fetch_add(1, Ordering::Relaxed);
                                    let mut heap = queue.0.lock().unwrap();
                                    let wake = heap.peek().is_none_or(|top| deliver_at < top.deliver_at);
                                    heap.push(ScheduledPacket {
                                        deliver_at,
                                        seq,
                                        dir: Direction::ClientToRelay,
                                        data: buf[..n].to_vec(),
                                    });
                                    drop(heap);
                                    if wake {
                                        queue.1.notify_one();
                                    }
                                }
                                Err(DropReason::Loss) => {
                                    stats.dropped_loss.fetch_add(1, Ordering::Relaxed);
                                }
                                Err(DropReason::QueueOverflow) => {
                                    stats.dropped_queue.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                ErrorKind::WouldBlock
                                    | ErrorKind::TimedOut
                                    | ErrorKind::Interrupted
                                    | ErrorKind::ConnectionReset
                            ) => {}
                        Err(_) => break,
                    }
                }
            })?);
        }

        // Thread 2: Relay -> Client receiver.
        {
            let sock = relay_sock.try_clone()?;
            let stop = stop.clone();
            let queue = queue.clone();
            let stats = r2c_stats.clone();
            let next_seq = next_seq.clone();
            let mut pipe = PipeModel::new(cfg, seed ^ 0x5A5A_4444_5555_6666);
            threads.push(thread::Builder::new().name("netem-r2c".into()).spawn(move || {
                let mut buf = vec![0u8; 65_536];
                while !stop.load(Ordering::Relaxed) {
                    match sock.recv(&mut buf) {
                        Ok(n) => {
                            let now = Instant::now();
                            stats.in_packets.fetch_add(1, Ordering::Relaxed);
                            stats.in_bytes.fetch_add(n as u64, Ordering::Relaxed);
                            match pipe.on_packet(now, n) {
                                Ok(deliver_at) => {
                                    let seq = next_seq.fetch_add(1, Ordering::Relaxed);
                                    let mut heap = queue.0.lock().unwrap();
                                    let wake = heap.peek().is_none_or(|top| deliver_at < top.deliver_at);
                                    heap.push(ScheduledPacket {
                                        deliver_at,
                                        seq,
                                        dir: Direction::RelayToClient,
                                        data: buf[..n].to_vec(),
                                    });
                                    drop(heap);
                                    if wake {
                                        queue.1.notify_one();
                                    }
                                }
                                Err(DropReason::Loss) => {
                                    stats.dropped_loss.fetch_add(1, Ordering::Relaxed);
                                }
                                Err(DropReason::QueueOverflow) => {
                                    stats.dropped_queue.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                ErrorKind::WouldBlock
                                    | ErrorKind::TimedOut
                                    | ErrorKind::Interrupted
                                    | ErrorKind::ConnectionReset
                            ) => {}
                        Err(_) => break,
                    }
                }
            })?);
        }

        // Thread 3: Paced packet sender for both directions.
        {
            let stop = stop.clone();
            let queue = queue.clone();
            let peer_slot = client_peer.clone();
            let c2r = c2r_stats.clone();
            let r2c = r2c_stats.clone();
            threads.push(thread::Builder::new().name("netem-pacer".into()).spawn(move || {
                let mut ready = Vec::<ScheduledPacket>::with_capacity(64);
                loop {
                    let next_due = {
                        let mut heap = queue.0.lock().unwrap();
                        loop {
                            if stop.load(Ordering::Relaxed) {
                                return;
                            }
                            let now = Instant::now();
                            while let Some(top) = heap.peek() {
                                if top.deliver_at <= now {
                                    ready.push(heap.pop().unwrap());
                                } else {
                                    break;
                                }
                            }
                            if !ready.is_empty() {
                                break None;
                            }
                            if let Some(top) = heap.peek() {
                                let due = top.deliver_at;
                                let rem = due.saturating_duration_since(now);
                                if rem > Duration::from_millis(2) {
                                    let sleep_for = (rem - Duration::from_millis(1)).min(Duration::from_millis(25));
                                    let (g, _) = queue.1.wait_timeout(heap, sleep_for).unwrap();
                                    heap = g;
                                } else {
                                    break Some(due);
                                }
                            } else {
                                let (g, _) = queue.1.wait_timeout(heap, Duration::from_millis(25)).unwrap();
                                heap = g;
                            }
                        }
                    };

                    if let Some(due) = next_due {
                        while Instant::now() < due {
                            if stop.load(Ordering::Relaxed) {
                                return;
                            }
                            thread::yield_now();
                        }
                        continue;
                    }

                    let client_addr = *peer_slot.lock().unwrap();
                    let send_now = Instant::now();
                    for pkt in ready.drain(..) {
                        let lag_us = send_now.saturating_duration_since(pkt.deliver_at).as_micros() as u64;
                        match pkt.dir {
                            Direction::ClientToRelay => {
                                c2r.max_pacer_lag_us.fetch_max(lag_us, Ordering::Relaxed);
                                if relay_sock.send(&pkt.data).is_ok() {
                                    c2r.out_packets.fetch_add(1, Ordering::Relaxed);
                                    c2r.out_bytes.fetch_add(pkt.data.len() as u64, Ordering::Relaxed);
                                }
                            }
                            Direction::RelayToClient => {
                                r2c.max_pacer_lag_us.fetch_max(lag_us, Ordering::Relaxed);
                                if let Some(addr) = client_addr
                                    && client_sock.send_to(&pkt.data, addr).is_ok()
                                {
                                    r2c.out_packets.fetch_add(1, Ordering::Relaxed);
                                    r2c.out_bytes.fetch_add(pkt.data.len() as u64, Ordering::Relaxed);
                                }
                            }
                        }
                    }
                }
            })?);
        }

        Ok(Self {
            local_addr,
            stop,
            queue,
            c2r_stats,
            r2c_stats,
            threads,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn stats(&self) -> (DirectionSnapshot, DirectionSnapshot) {
        (self.c2r_stats.snapshot(), self.r2c_stats.snapshot())
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.queue.1.notify_all();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

impl Drop for NetemLink {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uniform_and_burst_loss_match_configured_rates() {
        let base = Instant::now();
        // 3% independent loss over 50k packets.
        let mut uniform = PipeModel::new(LinkConfig::wan(30, 0, 0.03, 0), 42);
        let mut dropped = 0u64;
        let total = 50_000u64;
        for i in 0..total {
            if uniform.on_packet(base + Duration::from_micros(i * 100), 1200).is_err() {
                dropped += 1;
            }
        }
        let rate = dropped as f64 / total as f64;
        assert!(
            (rate - 0.03).abs() < 0.004,
            "uniform loss rate {rate:.4} drifted from 0.03"
        );

        // 5% Gilbert-Elliott burst loss (avg burst 2.5 packets) over 100k packets.
        let mut bursty = PipeModel::new(LinkConfig::wan(40, 0, 0.05, 0).with_burst(2.5), 99);
        let mut b_dropped = 0u64;
        let mut bursts = 0u64;
        let mut in_burst = false;
        let b_total = 100_000u64;
        for i in 0..b_total {
            if bursty.on_packet(base + Duration::from_micros(i * 100), 1200).is_err() {
                b_dropped += 1;
                if !in_burst {
                    bursts += 1;
                    in_burst = true;
                }
            } else {
                in_burst = false;
            }
        }
        let b_rate = b_dropped as f64 / b_total as f64;
        let avg_burst = b_dropped as f64 / bursts.max(1) as f64;
        assert!(
            (b_rate - 0.05).abs() < 0.008,
            "burst loss rate {b_rate:.4} drifted from 0.05"
        );
        assert!(
            (avg_burst - 2.5).abs() < 0.4,
            "avg burst length {avg_burst:.2} drifted from 2.5"
        );
    }

    #[test]
    fn bandwidth_cap_serializes_and_tail_drops_overflow() {
        let base = Instant::now();
        // 10 Mbps cap, 20 ms max queue. Each 1222+28 = 1250 B = 10_000 bits -> 1 ms serialization.
        let mut pipe = PipeModel::new(
            LinkConfig {
                one_way_delay: Duration::from_millis(10),
                jitter: Duration::ZERO,
                loss_rate: 0.0,
                burst_avg_len: 1.0,
                bandwidth_bps: 10_000_000,
                max_queue_delay: Duration::from_millis(20),
            },
            7,
        );
        // Send 30 packets instantaneously at t=0: first 21 fit (queue_delay 0..=20ms), rest tail-drop.
        let mut accepted = 0;
        let mut overflowed = 0;
        let mut last = base;
        for _ in 0..30 {
            match pipe.on_packet(base, 1222) {
                Ok(t) => {
                    assert!(t >= last);
                    last = t;
                    accepted += 1;
                }
                Err(DropReason::QueueOverflow) => overflowed += 1,
                Err(DropReason::Loss) => panic!("unexpected random loss"),
            }
        }
        assert_eq!(accepted, 21);
        assert_eq!(overflowed, 9);
    }

    #[test]
    fn netem_udp_roundtrip_enforces_delay() -> Result<()> {
        let _timer = HighResTimerGuard::acquire();
        let echo = UdpSocket::bind("127.0.0.1:0")?;
        echo.set_read_timeout(Some(Duration::from_secs(2)))?;
        let echo_addr = echo.local_addr()?;
        let echo_thread = thread::spawn(move || {
            let mut buf = [0u8; 256];
            if let Ok((n, from)) = echo.recv_from(&mut buf) {
                let _ = echo.send_to(&buf[..n], from);
            }
        });

        let mut link = NetemLink::spawn(echo_addr, LinkConfig::wan(30, 0, 0.0, 0), 123)?;
        let client = UdpSocket::bind("127.0.0.1:0")?;
        client.set_read_timeout(Some(Duration::from_secs(2)))?;
        let t0 = Instant::now();
        client.send_to(b"ping", link.local_addr())?;
        let mut resp = [0u8; 64];
        let (n, _) = client.recv_from(&mut resp)?;
        let rtt = t0.elapsed();
        assert_eq!(&resp[..n], b"ping");
        assert!(
            rtt >= Duration::from_millis(25) && rtt < Duration::from_secs(1),
            "expected >=25ms RTT (30ms configured), got {rtt:?}"
        );
        // Join the pacer thread before reading stats so the post-send_to
        // atomic increment is guaranteed visible on loaded CI runners.
        link.shutdown();
        let (c2r, r2c) = link.stats();
        assert_eq!(c2r.out_packets, 1);
        assert_eq!(r2c.out_packets, 1);
        let _ = echo_thread.join();
        Ok(())
    }
}
