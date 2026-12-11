//! The receiving side: audio of up to [`MAX_PEERS`] senders, each in its own
//! slot, handed to a [`PeerHandler`] on the receive thread.
//!
//! A sender (a peer) is its source address and session: a new session from
//! the same address is a restarted sender and replaces the old one. The
//! tracking is [`Peers`], free of sockets so tests drive it directly.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Socket, Type};

use crate::wire::{self, HEADER, MAX_FRAMES, MAX_NAME, Packet, REPORT_PAYLOAD};

/// Most senders received at once; more are ignored
pub const MAX_PEERS: usize = 4;
/// Receive port, unless the user picks another
pub const DEFAULT_PORT: u16 = 51210;

/// No audio from a sender for this long: it left
const TIMEOUT: Duration = Duration::from_secs(2);
/// A report to each sender this often while its audio arrives
const REPORT_EVERY: Duration = Duration::from_secs(1);
/// A seq further ahead than this is a restart of the count, not a loss
const MAX_GAP: u32 = 1000;
/// Longest wait in recv: how soon the thread sees a stop
const RECV_TIMEOUT: Duration = Duration::from_millis(100);
/// Timeouts, reports and the status for [`Receiver::peers`] this often
const TICK: Duration = Duration::from_millis(200);
/// Dropped-datagram counts are logged at most this often
const LOG_EVERY: Duration = Duration::from_secs(10);
/// Joins and restarts are logged at most this often (a sender restarting on
/// every packet does not fill the log)
const JOIN_LOG_EVERY: Duration = Duration::from_secs(5);

/// What the receiver does with the senders' audio. Called on the receive
/// thread.
pub trait PeerHandler: Send + 'static {
    /// A sender took slot `slot` (0..MAX_PEERS); the slot is stable until `left`.
    fn joined(&mut self, slot: usize, rate: u32);
    /// One audio packet of that sender, in order; called on the receive thread.
    fn audio(&mut self, slot: usize, rate: u32, pcm: &[i16]);
    fn left(&mut self, slot: usize);
    /// A few times a second, after senders without audio left: for work
    /// that must not wait for the next packet
    fn tick(&mut self) {}
}

/// A sender, for the status display
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerInfo {
    pub slot: usize,
    /// From the sender's hello (empty until the first one)
    pub name: String,
    pub rate: u32,
    /// Audio packets received in this session
    pub packets: u64,
    /// Audio packets missed in this session
    pub lost: u64,
}

/// Datagrams the receiver dropped
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReceiverStats {
    /// Not a valid datagram of the link
    pub malformed: u64,
    /// Audio of senders beyond [`MAX_PEERS`]
    pub ignored: u64,
    /// Audio packets older than one already played, or duplicates
    pub late: u64,
}

#[derive(Debug)]
struct Slot {
    active: bool,
    addr: SocketAddr,
    session: u32,
    rate: u32,
    /// Capacity [`MAX_NAME`] from the start: a hello does not allocate
    name: String,
    next_seq: u32,
    packets: u64,
    lost: u64,
    last_audio: Instant,
    last_report: Option<Instant>,
}

/// The senders in their slots, and what was dropped
#[derive(Debug)]
pub(crate) struct Peers {
    slots: [Slot; MAX_PEERS],
    ignored: u64,
    late: u64,
    /// The last join or restart logged, and those not logged since
    join_logged: Option<Instant>,
    joins_quiet: u64,
}

impl Peers {
    pub(crate) fn new(now: Instant) -> Peers {
        Peers {
            slots: std::array::from_fn(|_| Slot {
                active: false,
                addr: SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
                session: 0,
                rate: 0,
                name: String::with_capacity(MAX_NAME),
                next_seq: 0,
                packets: 0,
                lost: 0,
                last_audio: now,
                last_report: None,
            }),
            ignored: 0,
            late: 0,
            join_logged: None,
            joins_quiet: 0,
        }
    }

    /// Whether a join or restart may be logged now; counts the others
    fn may_log_join(&mut self, now: Instant) -> bool {
        if self.join_logged.is_some_and(|t| now.saturating_duration_since(t) < JOIN_LOG_EVERY) {
            self.joins_quiet += 1;
            return false;
        }
        self.join_logged = Some(now);
        true
    }

    fn find(&self, addr: SocketAddr) -> Option<usize> {
        self.slots.iter().position(|s| s.active && s.addr == addr)
    }

    /// An audio packet; `pcm` is interleaved stereo
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn audio(
        &mut self,
        addr: SocketAddr,
        session: u32,
        seq: u32,
        rate: u32,
        pcm: &[i16],
        now: Instant,
        handler: &mut dyn PeerHandler,
    ) {
        let index = match self.find(addr) {
            Some(i) if self.slots[i].session == session => {
                let slot = &mut self.slots[i];
                let ahead = seq.wrapping_sub(slot.next_seq);
                if ahead == 0 {
                } else if ahead <= MAX_GAP {
                    slot.lost += u64::from(ahead);
                } else if ahead > u32::MAX - MAX_GAP {
                    // Behind (u32::MAX: a duplicate of the last one)
                    self.late += 1;
                    return;
                }
                // Further off either way: the count starts again here
                i
            }
            Some(i) => {
                handler.left(i);
                if self.may_log_join(now) {
                    tracing::info!(slot = i, not_logged = self.joins_quiet, "PC audio link: sender restarted");
                    self.joins_quiet = 0;
                }
                self.take(i, addr, session, rate, now, handler);
                i
            }
            None => match self.slots.iter().position(|s| !s.active) {
                Some(i) => {
                    self.take(i, addr, session, rate, now, handler);
                    i
                }
                None => {
                    self.ignored += 1;
                    return;
                }
            },
        };
        let slot = &mut self.slots[index];
        slot.next_seq = seq.wrapping_add(1);
        slot.rate = rate;
        slot.packets += 1;
        slot.last_audio = now;
        handler.audio(index, rate, pcm);
    }

    fn take(
        &mut self,
        index: usize,
        addr: SocketAddr,
        session: u32,
        rate: u32,
        now: Instant,
        handler: &mut dyn PeerHandler,
    ) {
        let slot = &mut self.slots[index];
        slot.active = true;
        slot.addr = addr;
        slot.session = session;
        slot.rate = rate;
        slot.name.clear();
        slot.packets = 0;
        slot.lost = 0;
        slot.last_audio = now;
        slot.last_report = None;
        handler.joined(index, rate);
        if self.may_log_join(now) {
            tracing::info!(slot = index, rate, not_logged = self.joins_quiet, "PC audio link: sender joined");
            self.joins_quiet = 0;
        }
    }

    /// A hello names a sender whose audio already arrived; others are ignored
    pub(crate) fn hello(&mut self, addr: SocketAddr, session: u32, name: &str) {
        if let Some(i) = self.find(addr)
            && self.slots[i].session == session
            && self.slots[i].name != name
        {
            let slot = &mut self.slots[i];
            slot.name.clear();
            slot.name.push_str(wire::truncate_name(name));
        }
    }

    /// Senders without audio for [`TIMEOUT`] leave
    pub(crate) fn expire(&mut self, now: Instant, handler: &mut dyn PeerHandler) {
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if slot.active && now.saturating_duration_since(slot.last_audio) >= TIMEOUT {
                slot.active = false;
                handler.left(i);
                tracing::info!(slot = i, packets = slot.packets, lost = slot.lost, "PC audio link: sender left");
            }
        }
    }

    /// All senders leave (the receiver stops)
    pub(crate) fn clear(&mut self, handler: &mut dyn PeerHandler) {
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if slot.active {
                slot.active = false;
                handler.left(i);
            }
        }
    }

    /// Calls `send(addr, session, received, lost)` for each sender due a
    /// report: its audio arrived within the last second and its last report
    /// is a second old
    pub(crate) fn due_reports(&mut self, now: Instant, mut send: impl FnMut(SocketAddr, u32, u64, u64)) {
        for slot in self.slots.iter_mut().filter(|s| s.active) {
            let recent = now.saturating_duration_since(slot.last_audio) < REPORT_EVERY;
            let due = slot.last_report.is_none_or(|t| now.saturating_duration_since(t) >= REPORT_EVERY);
            if recent && due {
                slot.last_report = Some(now);
                send(slot.addr, slot.session, slot.packets, slot.lost);
            }
        }
    }

    /// Copies the state into `status` without allocating once its names have
    /// grown to [`MAX_NAME`]
    fn publish(&self, status: &mut [Option<PeerInfo>; MAX_PEERS]) {
        for (i, (slot, out)) in self.slots.iter().zip(status.iter_mut()).enumerate() {
            if !slot.active {
                if let Some(info) = out {
                    info.slot = usize::MAX;
                }
                continue;
            }
            let info =
                out.get_or_insert_with(|| PeerInfo { name: String::with_capacity(MAX_NAME), ..PeerInfo::default() });
            info.slot = i;
            if info.name != slot.name {
                info.name.clear();
                info.name.push_str(&slot.name);
            }
            info.rate = slot.rate;
            info.packets = slot.packets;
            info.lost = slot.lost;
        }
    }
}

#[derive(Debug)]
struct Shared {
    stop: AtomicBool,
    /// Per slot; `slot == usize::MAX` marks an empty one (keeps its name's
    /// allocation)
    status: Mutex<[Option<PeerInfo>; MAX_PEERS]>,
    malformed: AtomicU64,
    ignored: AtomicU64,
    late: AtomicU64,
}

/// The running receiver. Dropping it stops the receive thread; the senders
/// still in a slot get `left` first.
#[derive(Debug)]
pub struct Receiver {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    port: u16,
}

impl Receiver {
    /// Binds UDP `port` (0 = any free port, for tests) on every address,
    /// IPv6 too where the system has it, and starts the receive thread
    pub fn start(port: u16, handler: Box<dyn PeerHandler>) -> io::Result<Receiver> {
        let socket = bind(port)?;
        socket.set_read_timeout(Some(RECV_TIMEOUT))?;
        let port = socket.local_addr()?.port();
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            status: Mutex::new(Default::default()),
            malformed: AtomicU64::new(0),
            ignored: AtomicU64::new(0),
            late: AtomicU64::new(0),
        });
        let mut receive = ReceiveLoop { socket, shared: shared.clone(), handler, peers: Peers::new(Instant::now()) };
        let thread = thread::Builder::new().name("lan-audio-receive".into()).spawn(move || receive.run())?;
        tracing::info!(port, "PC audio link: receiving");
        Ok(Receiver { shared, thread: Some(thread), port })
    }

    pub fn local_port(&self) -> u16 {
        self.port
    }

    /// The senders in their slots, as of the last fraction of a second
    pub fn peers(&self) -> Vec<PeerInfo> {
        let status = self.shared.status.lock().unwrap_or_else(|e| e.into_inner());
        status.iter().flatten().filter(|p| p.slot != usize::MAX).cloned().collect()
    }

    pub fn stats(&self) -> ReceiverStats {
        ReceiverStats {
            malformed: self.shared.malformed.load(Ordering::Relaxed),
            ignored: self.shared.ignored.load(Ordering::Relaxed),
            late: self.shared.late.load(Ordering::Relaxed),
        }
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Dual-stack IPv6 where available (takes IPv4 too), else IPv4 only
fn bind(port: u16) -> io::Result<UdpSocket> {
    let dual = || -> io::Result<UdpSocket> {
        let s = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
        s.set_only_v6(false)?;
        s.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)).into())?;
        Ok(s.into())
    };
    match dual() {
        Ok(s) => Ok(s),
        Err(_) => UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)),
    }
}

struct ReceiveLoop {
    socket: UdpSocket,
    shared: Arc<Shared>,
    handler: Box<dyn PeerHandler>,
    peers: Peers,
}

impl ReceiveLoop {
    fn run(&mut self) {
        // One byte more than the longest datagram: a longer one shows as too long
        let mut buf = [0u8; wire::MAX_DATAGRAM + 1];
        let mut pcm = [0i16; MAX_FRAMES * 2];
        let mut report = [0u8; HEADER + REPORT_PAYLOAD];
        let mut next_tick = Instant::now() + TICK;
        let mut logged = (Instant::now(), 0u64);
        while !self.shared.stop.load(Ordering::Acquire) {
            match self.socket.recv_from(&mut buf) {
                Ok((len, from)) => self.datagram(&buf[..len], from, &mut pcm),
                Err(e) => match e.kind() {
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {}
                    // Windows: an ICMP port unreachable of a report sent to a
                    // sender that has gone
                    io::ErrorKind::ConnectionReset => {}
                    // A datagram longer than the buffer (WSAEMSGSIZE)
                    _ if e.raw_os_error() == Some(10040) => {
                        self.shared.malformed.fetch_add(1, Ordering::Relaxed);
                    }
                    _ => {
                        // Not expected; do not spin on it
                        self.shared.malformed.fetch_add(1, Ordering::Relaxed);
                        thread::sleep(Duration::from_millis(10));
                    }
                },
            }
            let now = Instant::now();
            if now < next_tick {
                continue;
            }
            next_tick = now + TICK;
            self.peers.expire(now, self.handler.as_mut());
            self.handler.tick();
            let socket = &self.socket;
            self.peers.due_reports(now, |addr, session, received, lost| {
                let len = wire::encode_report(&mut report, session, received, lost);
                // A failed report is not retried: the next one follows in a second
                let _ = socket.send_to(&report[..len], addr);
            });
            self.shared.ignored.store(self.peers.ignored, Ordering::Relaxed);
            self.shared.late.store(self.peers.late, Ordering::Relaxed);
            if let Ok(mut status) = self.shared.status.lock() {
                self.peers.publish(&mut status);
            }
            let dropped = self.shared.malformed.load(Ordering::Relaxed) + self.peers.ignored;
            if dropped != logged.1 && now.duration_since(logged.0) >= LOG_EVERY {
                tracing::debug!(
                    malformed = self.shared.malformed.load(Ordering::Relaxed),
                    ignored = self.peers.ignored,
                    late = self.peers.late,
                    "PC audio link: datagrams dropped"
                );
                logged = (now, dropped);
            }
        }
        self.peers.clear(self.handler.as_mut());
        tracing::info!("PC audio link: receiving stopped");
    }

    fn datagram(&mut self, bytes: &[u8], from: SocketAddr, pcm: &mut [i16; MAX_FRAMES * 2]) {
        match wire::parse(bytes) {
            Ok(Packet::Audio { session, seq, rate, pcm: data }) => {
                let samples = data.len() / 2;
                for (out, b) in pcm.iter_mut().zip(data.as_chunks::<2>().0) {
                    *out = i16::from_le_bytes(*b);
                }
                let now = Instant::now();
                self.peers.audio(from, session, seq, rate, &pcm[..samples], now, self.handler.as_mut());
            }
            Ok(Packet::Hello { session, name, .. }) => self.peers.hello(from, session, name),
            // A report is for senders; another receiver's on this port is not ours
            Ok(Packet::Report { .. }) => {}
            Err(_) => {
                self.shared.malformed.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Default)]
    struct Log(Vec<String>);

    impl PeerHandler for Log {
        fn joined(&mut self, slot: usize, rate: u32) {
            self.0.push(format!("join {slot} {rate}"));
        }
        fn audio(&mut self, slot: usize, _rate: u32, pcm: &[i16]) {
            self.0.push(format!("audio {slot} {}", pcm[0]));
        }
        fn left(&mut self, slot: usize) {
            self.0.push(format!("left {slot}"));
        }
    }

    fn addr(n: u8) -> SocketAddr {
        SocketAddr::from(([192, 168, 0, n], 50_000))
    }

    struct Fixture {
        peers: Peers,
        log: Log,
        t0: Instant,
    }

    impl Fixture {
        fn new() -> Fixture {
            let t0 = Instant::now();
            Fixture { peers: Peers::new(t0), log: Log::default(), t0 }
        }
        /// Audio at `ms` after the start; the packet's first sample is `seq`
        fn audio(&mut self, from: u8, session: u32, seq: u32, ms: u64) {
            let now = self.t0 + Duration::from_millis(ms);
            self.peers.audio(addr(from), session, seq, 48_000, &[seq as i16, 0], now, &mut self.log);
        }
        fn take_log(&mut self) -> Vec<String> {
            std::mem::take(&mut self.log.0)
        }
        fn slot(&self, i: usize) -> &Slot {
            &self.peers.slots[i]
        }
    }

    #[test]
    fn join_then_audio() {
        let mut f = Fixture::new();
        f.audio(1, 7, 0, 0);
        f.audio(1, 7, 1, 5);
        assert_eq!(f.take_log(), ["join 0 48000", "audio 0 0", "audio 0 1"]);
        assert_eq!((f.slot(0).packets, f.slot(0).lost), (2, 0));
    }

    #[test]
    fn first_packet_sets_the_base() {
        let mut f = Fixture::new();
        f.audio(1, 7, 500, 0);
        f.audio(1, 7, 501, 5);
        assert_eq!((f.slot(0).packets, f.slot(0).lost), (2, 0));
    }

    #[test]
    fn gap_counts_lost() {
        let mut f = Fixture::new();
        f.audio(1, 7, 0, 0);
        f.audio(1, 7, 4, 5);
        assert_eq!((f.slot(0).packets, f.slot(0).lost), (2, 3));
        // An absurd jump restarts the count: no loss
        f.audio(1, 7, 100_000, 10);
        f.audio(1, 7, 100_001, 15);
        assert_eq!((f.slot(0).packets, f.slot(0).lost), (4, 3));
    }

    #[test]
    fn duplicate_and_older_dropped() {
        let mut f = Fixture::new();
        f.audio(1, 7, 10, 0);
        f.audio(1, 7, 11, 5);
        f.audio(1, 7, 11, 6);
        f.audio(1, 7, 9, 7);
        f.audio(1, 7, 12, 10);
        assert_eq!(f.take_log(), ["join 0 48000", "audio 0 10", "audio 0 11", "audio 0 12"]);
        assert_eq!((f.slot(0).packets, f.slot(0).lost), (3, 0));
        assert_eq!(f.peers.late, 2);
    }

    #[test]
    fn seq_wraps() {
        let mut f = Fixture::new();
        f.audio(1, 7, u32::MAX - 1, 0);
        f.audio(1, 7, u32::MAX, 5);
        f.audio(1, 7, 0, 10);
        f.audio(1, 7, 2, 15);
        assert_eq!((f.slot(0).packets, f.slot(0).lost), (4, 1));
        // Behind across the wrap
        f.audio(1, 7, u32::MAX, 20);
        assert_eq!(f.peers.late, 1);
    }

    #[test]
    fn timeout_leaves() {
        let mut f = Fixture::new();
        f.audio(1, 7, 0, 0);
        let t = f.t0;
        f.peers.expire(t + Duration::from_millis(1_900), &mut f.log);
        assert!(f.slot(0).active);
        f.peers.expire(t + Duration::from_millis(2_000), &mut f.log);
        assert!(!f.slot(0).active);
        assert_eq!(f.take_log(), ["join 0 48000", "audio 0 0", "left 0"]);
        // Back later: a new join
        f.audio(1, 7, 1, 3_000);
        assert_eq!(f.take_log(), ["join 0 48000", "audio 0 1"]);
    }

    #[test]
    fn new_session_replaces() {
        let mut f = Fixture::new();
        f.audio(1, 7, 0, 0);
        f.audio(2, 9, 0, 1);
        f.peers.hello(addr(1), 7, "A");
        f.audio(1, 8, 0, 5);
        assert_eq!(
            f.take_log(),
            ["join 0 48000", "audio 0 0", "join 1 48000", "audio 1 0", "left 0", "join 0 48000", "audio 0 0"]
        );
        assert_eq!(f.slot(0).session, 8);
        assert_eq!(f.slot(0).name, "");
        // The old session's packets are not audio of the new one
        f.audio(1, 7, 1, 6);
        assert_eq!(f.take_log(), ["left 0", "join 0 48000", "audio 0 1"]);
    }

    #[test]
    fn joins_are_logged_at_most_every_few_seconds() {
        let mut f = Fixture::new();
        // A sender restarting on every packet
        for n in 0..100u32 {
            f.audio(1, n + 1, 0, u64::from(n));
        }
        assert_eq!(f.peers.joins_quiet, 198);
        assert!(f.peers.may_log_join(f.t0 + JOIN_LOG_EVERY + Duration::from_millis(100)));
    }

    #[test]
    fn fifth_sender_ignored() {
        let mut f = Fixture::new();
        for n in 1..=5 {
            f.audio(n, 7, 0, 0);
        }
        assert_eq!(f.peers.ignored, 1);
        assert!(f.peers.slots.iter().all(|s| s.active && s.addr != addr(5)));
        // A slot frees up: the fifth gets it
        f.peers.expire(f.t0 + Duration::from_secs(3), &mut f.log);
        f.audio(5, 7, 1, 3_000);
        assert_eq!(f.slot(0).addr, addr(5));
    }

    #[test]
    fn hello_names_known_senders_only() {
        let mut f = Fixture::new();
        f.peers.hello(addr(1), 7, "Early");
        f.audio(1, 7, 0, 0);
        assert_eq!(f.slot(0).name, "");
        f.peers.hello(addr(1), 6, "Other session");
        f.peers.hello(addr(1), 7, "Desk PC");
        assert_eq!(f.slot(0).name, "Desk PC");
        let mut status: [Option<PeerInfo>; MAX_PEERS] = Default::default();
        f.peers.publish(&mut status);
        assert_eq!(status[0], Some(PeerInfo { slot: 0, name: "Desk PC".into(), rate: 48_000, packets: 1, lost: 0 }));
        assert!(status[1].is_none());
    }

    #[test]
    fn reports_once_a_second_while_audio_arrives() {
        let mut f = Fixture::new();
        f.audio(1, 7, 0, 0);
        let mut sent = Vec::new();
        let t0 = f.t0;
        let at = move |ms| t0 + Duration::from_millis(ms);
        f.peers.due_reports(at(0), |a, s, r, l| sent.push((a, s, r, l)));
        f.peers.due_reports(at(500), |a, s, r, l| sent.push((a, s, r, l)));
        assert_eq!(sent, [(addr(1), 7, 1, 0)]);
        f.audio(1, 7, 3, 900);
        f.peers.due_reports(at(1_000), |a, s, r, l| sent.push((a, s, r, l)));
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[1], (addr(1), 7, 2, 2));
        // No audio for a second: no report
        f.peers.due_reports(at(2_100), |a, s, r, l| sent.push((a, s, r, l)));
        assert_eq!(sent.len(), 2);
    }
}
