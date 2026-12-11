//! The sending side: the capture's audio, as s16 stereo in 5 ms packets, to
//! one receiver.
//!
//! The capture thread converts into a ring ([`CaptureSink`]) and wakes the
//! send thread, which cuts the ring into packets, sends a hello once a
//! second and takes the receiver's reports from the same socket. Neither
//! side allocates or blocks once running.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};

use audio_capture::{Format, Sink};

use crate::convert::{frame, whole_frames};
use crate::wire::{self, FRAME_BYTES, HEADER, MAX_DATAGRAM, MAX_NAME, Packet};

/// The ring between the capture and the send thread, in frames (500 ms at
/// 48 kHz)
const RING_FRAMES: usize = 24_000;
/// A hello this often
const HELLO_EVERY: Duration = Duration::from_secs(1);
/// The receiver counts as answering this long after its last report
const ANSWERED_FOR: Duration = Duration::from_secs(3);
/// Longest wait of the send thread without a wake-up from the capture
const IDLE_WAIT: Duration = Duration::from_millis(50);
/// Most datagrams read from the socket per wake-up
const MAX_READS: usize = 16;
/// Send errors are logged at most this often
const LOG_EVERY: Duration = Duration::from_secs(10);

/// Where to send, and the name the receiver shows
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SenderConfig {
    pub target: SocketAddr,
    /// Cut to 64 bytes on a character boundary
    pub name: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SenderStats {
    /// A report of the receiver arrived within the last 3 s
    pub answered: bool,
    /// Audio packets sent
    pub packets: u64,
    /// Audio packets the receiver missed, from its latest report
    pub lost: u64,
    pub send_errors: u64,
    /// Captured frames dropped because the ring was full
    pub dropped_frames: u64,
    /// The capture's rate is neither 44100 nor 48000: nothing is sent
    pub unsupported_format: bool,
}

/// What travels in the ring: frames, and the rate of the frames after it
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Item {
    Frame([i16; 2]),
    Rate(u32),
}

#[derive(Debug)]
struct Shared {
    stop: AtomicBool,
    started: Instant,
    /// Milliseconds since `started` of the latest report, plus one (0: none)
    report_at: AtomicU64,
    packets: AtomicU64,
    lost: AtomicU64,
    send_errors: AtomicU64,
    dropped_frames: AtomicU64,
    unsupported: AtomicBool,
}

/// The running sender. Dropping it stops the send thread and closes the
/// socket; the [`CaptureSink`] may outlive it (its audio then goes nowhere).
#[derive(Debug)]
pub struct Sender {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Sender {
    /// Binds an ephemeral UDP socket and starts the send thread. The returned
    /// sink is handed to `audio_capture::Capture::start`.
    pub fn start(config: SenderConfig) -> io::Result<(Sender, CaptureSink)> {
        let local: SocketAddr = match config.target {
            SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
            SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
        };
        let socket = UdpSocket::bind(local)?;
        socket.set_nonblocking(true)?;
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            started: Instant::now(),
            report_at: AtomicU64::new(0),
            packets: AtomicU64::new(0),
            lost: AtomicU64::new(0),
            send_errors: AtomicU64::new(0),
            dropped_frames: AtomicU64::new(0),
            unsupported: AtomicBool::new(false),
        });
        let (producer, consumer) = rtrb::RingBuffer::new(RING_FRAMES);
        let session = new_session();
        let mut send = SendLoop {
            socket,
            target: config.target,
            session,
            shared: shared.clone(),
            ring: consumer,
            packer: Packer { buf: [0; MAX_DATAGRAM], frames: 0, rate: 0, seq: 0 },
            hello: [0; HEADER + MAX_NAME],
            name: wire::truncate_name(&config.name).to_owned(),
            next_hello: None,
            error_log: None,
        };
        let thread = thread::Builder::new().name("lan-audio-send".into()).spawn(move || send.run())?;
        let sink = CaptureSink { ring: producer, shared: shared.clone(), wake: thread.thread().clone(), rate: 0 };
        tracing::info!(session = format_args!("{session:08x}"), "PC audio link: sending");
        Ok((Sender { shared, thread: Some(thread) }, sink))
    }

    pub fn stats(&self) -> SenderStats {
        let s = &self.shared;
        let report_at = s.report_at.load(Ordering::Relaxed);
        let now = s.started.elapsed().as_millis() as u64 + 1;
        SenderStats {
            answered: report_at != 0 && now.saturating_sub(report_at) < ANSWERED_FOR.as_millis() as u64,
            packets: s.packets.load(Ordering::Relaxed),
            lost: s.lost.load(Ordering::Relaxed),
            send_errors: s.send_errors.load(Ordering::Relaxed),
            dropped_frames: s.dropped_frames.load(Ordering::Relaxed),
            unsupported_format: s.unsupported.load(Ordering::Relaxed),
        }
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

/// The capture side of a [`Sender`]: converts to s16 stereo (mono on both
/// sides; of more channels the first two, front left and right) and queues
/// for the send thread. Never blocks or allocates; a full queue drops the
/// newest audio and counts it.
#[derive(Debug)]
pub struct CaptureSink {
    ring: rtrb::Producer<Item>,
    shared: Arc<Shared>,
    wake: Thread,
    /// The rate last put in the ring (0: none, or unsupported since)
    rate: u32,
}

impl CaptureSink {
    /// Whether frames of `format` can be queued; puts a rate change in the
    /// ring first
    fn accept(&mut self, format: Format) -> bool {
        if !wire::is_supported_rate(format.sample_rate) || format.channels == 0 {
            self.shared.unsupported.store(true, Ordering::Relaxed);
            self.rate = 0;
            return false;
        }
        self.shared.unsupported.store(false, Ordering::Relaxed);
        if self.rate != format.sample_rate {
            // Not queued: drop this block and try again with the next
            if self.ring.push(Item::Rate(format.sample_rate)).is_err() {
                return false;
            }
            self.rate = format.sample_rate;
        }
        true
    }

    fn queue(&mut self, frames: usize, item: impl Fn(usize) -> Item) {
        let fit = frames.min(self.ring.slots());
        if fit < frames {
            self.shared.dropped_frames.fetch_add((frames - fit) as u64, Ordering::Relaxed);
        }
        if fit > 0
            && let Ok(chunk) = self.ring.write_chunk_uninit(fit)
        {
            chunk.fill_from_iter((0..fit).map(item));
            self.wake.unpark();
        }
    }
}

impl Sink for CaptureSink {
    fn audio(&mut self, data: &[u8], frames: usize, format: Format) {
        let frames = frames.min(whole_frames(data, format));
        if !self.accept(format) {
            if wire::is_supported_rate(format.sample_rate) && format.channels != 0 {
                self.shared.dropped_frames.fetch_add(frames as u64, Ordering::Relaxed);
            }
            return;
        }
        self.queue(frames, |i| Item::Frame(frame(data, format, i)));
    }

    /// Sent as zero frames: the receiver keeps following this PC's clock
    fn silence(&mut self, frames: usize, format: Format) {
        if !self.accept(format) {
            return;
        }
        self.queue(frames, |_| Item::Frame([0, 0]));
    }
}

/// The audio packet being filled
struct Packer {
    buf: [u8; MAX_DATAGRAM],
    frames: usize,
    /// Rate of the frames in `buf` (0: none received yet)
    rate: u32,
    seq: u32,
}

struct SendLoop {
    socket: UdpSocket,
    target: SocketAddr,
    session: u32,
    shared: Arc<Shared>,
    ring: rtrb::Consumer<Item>,
    packer: Packer,
    hello: [u8; HEADER + MAX_NAME],
    name: String,
    next_hello: Option<Instant>,
    error_log: Option<Instant>,
}

impl SendLoop {
    fn run(&mut self) {
        while !self.shared.stop.load(Ordering::Acquire) {
            self.drain();
            self.read_reports();
            self.maybe_hello();
            thread::park_timeout(IDLE_WAIT);
        }
        tracing::info!(packets = self.shared.packets.load(Ordering::Relaxed), "PC audio link: sending stopped");
    }

    /// Cuts what the ring holds into 5 ms packets; a partial packet waits for
    /// the next frames, unless the rate changes
    fn drain(&mut self) {
        let available = self.ring.slots();
        let Ok(chunk) = self.ring.read_chunk(available) else { return };
        let Self { packer, socket, target, session, shared, error_log, next_hello, .. } = self;
        let mut send = |p: &mut Packer| {
            let len = wire::encode_audio(&mut p.buf, *session, p.seq, p.rate, p.frames);
            p.seq = p.seq.wrapping_add(1);
            p.frames = 0;
            match socket.send_to(&p.buf[..len], *target) {
                Ok(_) => {
                    shared.packets.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => count_send_error(shared, error_log, &e),
            }
        };
        for item in chunk {
            match item {
                Item::Rate(rate) => {
                    if packer.frames > 0 {
                        send(packer);
                    }
                    if packer.rate != rate {
                        packer.rate = rate;
                        // The receiver learns the new rate from the next hello at once
                        *next_hello = None;
                    }
                }
                Item::Frame(f) if packer.rate != 0 => {
                    let o = HEADER + packer.frames * FRAME_BYTES;
                    packer.buf[o..o + 2].copy_from_slice(&f[0].to_le_bytes());
                    packer.buf[o + 2..o + 4].copy_from_slice(&f[1].to_le_bytes());
                    packer.frames += 1;
                    // 5 ms: 240 frames at 48 kHz, 220 at 44.1 kHz
                    if packer.frames == packer.rate as usize / 200 {
                        send(packer);
                    }
                }
                Item::Frame(_) => {}
            }
        }
    }

    /// Takes the receiver's reports of this session; never waits
    fn read_reports(&mut self) {
        let mut buf = [0u8; HEADER + wire::REPORT_PAYLOAD + 1];
        for _ in 0..MAX_READS {
            match self.socket.recv_from(&mut buf) {
                Ok((len, _)) => {
                    if let Ok(Packet::Report { session, lost, .. }) = wire::parse(&buf[..len])
                        && session == self.session
                    {
                        self.shared.lost.store(lost, Ordering::Relaxed);
                        let at = self.shared.started.elapsed().as_millis() as u64 + 1;
                        self.shared.report_at.store(at, Ordering::Relaxed);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                // Windows reports an ICMP port unreachable of an earlier send
                // here (ConnectionReset), and a too long datagram as an error:
                // neither stops the loop
                Err(_) => {}
            }
        }
    }

    /// A hello once a second once the rate is known, the first right after
    /// the first audio
    fn maybe_hello(&mut self) {
        if self.packer.rate == 0 {
            return;
        }
        let now = Instant::now();
        if self.next_hello.is_some_and(|t| now < t) {
            return;
        }
        self.next_hello = Some(now + HELLO_EVERY);
        let len = wire::encode_hello(&mut self.hello, self.session, self.packer.rate, &self.name);
        if let Err(e) = self.socket.send_to(&self.hello[..len], self.target) {
            count_send_error(&self.shared, &mut self.error_log, &e);
        }
    }
}

fn count_send_error(shared: &Shared, last_log: &mut Option<Instant>, e: &io::Error) {
    let count = shared.send_errors.fetch_add(1, Ordering::Relaxed) + 1;
    let now = Instant::now();
    if last_log.is_none_or(|t| now.duration_since(t) >= LOG_EVERY) {
        *last_log = Some(now);
        tracing::warn!(errors = count, kind = ?e.kind(), "PC audio link: send failed");
    }
}

/// A random non-zero session number
fn new_session() -> u32 {
    use std::hash::{BuildHasher, Hasher};
    loop {
        // RandomState is seeded randomly per process and per instance
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos());
        h.write_u32(std::process::id());
        let v = h.finish();
        let session = (v ^ (v >> 32)) as u32;
        if session != 0 {
            return session;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audio_capture::SampleFormat;

    fn sink() -> (CaptureSink, rtrb::Consumer<Item>, Arc<Shared>) {
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            started: Instant::now(),
            report_at: AtomicU64::new(0),
            packets: AtomicU64::new(0),
            lost: AtomicU64::new(0),
            send_errors: AtomicU64::new(0),
            dropped_frames: AtomicU64::new(0),
            unsupported: AtomicBool::new(false),
        });
        let (p, c) = rtrb::RingBuffer::new(RING_FRAMES);
        (CaptureSink { ring: p, shared: shared.clone(), wake: thread::current(), rate: 0 }, c, shared)
    }

    fn drain(c: &mut rtrb::Consumer<Item>) -> Vec<Item> {
        std::iter::from_fn(|| c.pop().ok()).collect()
    }

    const S16: Format = Format { sample_rate: 48_000, channels: 2, sample_format: SampleFormat::I16 };

    #[test]
    fn rate_goes_first_and_on_change() {
        let (mut s, mut c, _) = sink();
        s.audio(&[1, 0, 2, 0], 1, S16);
        s.silence(1, S16);
        s.audio(&[3, 0, 4, 0], 1, Format { sample_rate: 44_100, ..S16 });
        assert_eq!(
            drain(&mut c),
            vec![Item::Rate(48_000), Item::Frame([1, 2]), Item::Frame([0, 0]), Item::Rate(44_100), Item::Frame([3, 4])]
        );
    }

    #[test]
    fn unsupported_rate_sends_nothing() {
        let (mut s, mut c, shared) = sink();
        s.audio(&[1, 0, 2, 0], 1, Format { sample_rate: 96_000, ..S16 });
        s.silence(10, Format { sample_rate: 96_000, ..S16 });
        assert!(shared.unsupported.load(Ordering::Relaxed));
        assert!(drain(&mut c).is_empty());
        s.audio(&[1, 0, 2, 0], 1, S16);
        assert!(!shared.unsupported.load(Ordering::Relaxed));
        assert_eq!(drain(&mut c), vec![Item::Rate(48_000), Item::Frame([1, 2])]);
    }

    #[test]
    fn full_ring_counts_drops() {
        let (mut s, mut c, shared) = sink();
        s.silence(RING_FRAMES + 100, S16);
        // One slot went to the rate
        assert_eq!(shared.dropped_frames.load(Ordering::Relaxed), 101);
        assert_eq!(drain(&mut c).len(), RING_FRAMES);
    }

    #[test]
    fn sessions_non_zero() {
        assert!((0..100).all(|_| new_session() != 0));
    }
}
