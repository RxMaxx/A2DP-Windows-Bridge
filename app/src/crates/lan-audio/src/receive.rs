//! The receiving side: audio of up to [`MAX_PEERS`] paired senders, each in
//! its own slot, handed to a [`PeerHandler`] on the receive thread; the
//! answers to discovery, pairing and session handshakes; the microphone
//! back to the senders that ask for it.
//!
//! A sender (a peer) is a paired PC and its session: a new session of the
//! same PC is a restarted sender and replaces the old one. A session gets a
//! slot only with its first authentic sealed packet. The tracking is
//! [`Engine`], free of sockets so tests drive it directly.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Socket, Type};
use zeroize::Zeroizing;

use crate::crypto::{self, Bucket, OpenError, Opener, Sealer};
use crate::mic::{MicFeed, MicShared, MicSource, SeqTrack, mic_ring};
use crate::pairing::{self, Desk};
use crate::wire::{
    self, AUDIO_PREFIX, DIR_TO_RECEIVER, DIR_TO_SENDER, HEADER, HELLO_WANTS_MIC, Header, ID_LEN, KEY_LEN, MAC_LEN,
    MAX_DATAGRAM, MAX_FRAMES, MAX_NAME, MIC_PREFIX, NONCE_LEN, PAIR_START_LEN, REPORT_PLAIN, SESSION_ACCEPT_LEN, id_at,
    kind,
};
use crate::{Identity, PAIRING_OPEN_FOR, Pairing, PeerId};

/// Most senders received at once; more are ignored
pub const MAX_PEERS: usize = 4;
/// Receive port, unless the user picks another
pub const DEFAULT_PORT: u16 = 51210;

/// No authentic packet from a sender for this long: it left
const TIMEOUT: Duration = Duration::from_secs(2);
/// A report to each sender this often while it sends
const REPORT_EVERY: Duration = Duration::from_secs(1);
/// Longest wait in recv: how soon the thread sees a stop
const RECV_TIMEOUT: Duration = Duration::from_millis(100);
/// Longest wait in recv while the microphone goes out (5 ms packets)
const MIC_RECV_TIMEOUT: Duration = Duration::from_millis(2);
/// Timeouts, reports and the status for [`Receiver::peers`] this often
const TICK: Duration = Duration::from_millis(200);
/// Dropped-datagram counts are logged at most this often
const LOG_EVERY: Duration = Duration::from_secs(10);
/// Joins and restarts are logged at most this often (a sender restarting on
/// every packet does not fill the log)
const JOIN_LOG_EVERY: Duration = Duration::from_secs(5);
/// Handshakes answered and waiting for their first sealed packet
pub(crate) const MAX_PENDING: usize = 8;
/// A handshake without a sealed packet within this is dropped
const PENDING_TTL: Duration = Duration::from_secs(5);
/// Handshake nonces remembered: an init seen again is a replay
const RECENT_NONCES: usize = 32;
/// Most paired PCs taken into account
pub const MAX_PAIRINGS: usize = 64;

/// What the receiver does with the senders' audio. Called on the receive
/// thread: never block or allocate per packet.
pub trait PeerHandler: Send + 'static {
    /// A sender took slot `slot` (0..MAX_PEERS); the slot is stable until
    /// `left`. `rate`: its audio's rate, 0 before its first audio.
    fn joined(&mut self, slot: usize, rate: u32);
    /// One audio packet of that sender, in order
    fn audio(&mut self, slot: usize, rate: u32, pcm: &[i16]);
    fn left(&mut self, slot: usize);
    /// A few times a second, after senders without packets left: for work
    /// that must not wait for the next packet
    fn tick(&mut self) {}
}

/// A sender, for the status display
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerInfo {
    pub slot: usize,
    /// Its install id (as paired)
    pub id: PeerId,
    /// From the sender's hello (empty until the first one)
    pub name: String,
    pub rate: u32,
    /// Audio packets received in this session
    pub packets: u64,
    /// Audio packets missed in this session
    pub lost: u64,
    /// It asks for the microphone
    pub wants_mic: bool,
    /// Microphone packets sent to it in this session
    pub mic_packets: u64,
}

/// Datagrams the receiver dropped, and its answers
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReceiverStats {
    /// Not a datagram of this version of the link
    pub malformed: u64,
    /// Failed its MAC or its AEAD tag
    pub unauthenticated: u64,
    /// A counter or handshake nonce seen before
    pub replayed: u64,
    /// From a PC not paired with this one, for another PC, or of a session
    /// this receiver does not have
    pub unknown: u64,
    /// Of senders beyond [`MAX_PEERS`]
    pub ignored: u64,
    /// Audio packets older than one already played
    pub late: u64,
    /// Session handshakes answered
    pub handshakes: u64,
    /// Answers not sent because of their rate limit (probes, handshakes,
    /// pairing)
    pub refused: u64,
}

/// Why pairing closed
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairingClosed {
    /// A PC paired
    Paired,
    /// Open for [`PAIRING_OPEN_FOR`]
    Expired,
    /// [`crate::MAX_PAIR_FAILURES`] wrong codes
    TooManyAttempts,
    /// [`Receiver::close_pairing`], or a new code
    Cancelled,
}

/// What happened to pairing on the receiving PC
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairingEvent {
    /// A PC paired: store it. It is taken into account at once.
    Paired(Pairing),
    /// A wrong code was tried (`failures` so far with this code)
    WrongCode {
        failures: u32,
    },
    Closed(PairingClosed),
}

/// Pairing is open with this code until `until`
#[derive(Clone, PartialEq, Eq)]
pub struct PairingCode {
    /// Six digits, to be typed on the sending PC
    pub code: String,
    pub until: Instant,
}

impl PairingCode {
    pub fn remaining(&self) -> Duration {
        self.until.saturating_duration_since(Instant::now())
    }
}

impl std::fmt::Debug for PairingCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairingCode").field("code", &"<hidden>").field("until", &self.until).finish()
    }
}

/// What a receiver starts with
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiverConfig {
    /// UDP port (0 = any free port, for tests)
    pub port: u16,
    /// This PC: its install id and name, as discovery and pairing show it
    pub me: Identity,
    /// The PCs paired with this one: only they may send
    pub pairings: Vec<Pairing>,
}

/// A paired PC, with its handshake key
struct Known {
    id: PeerId,
    long_term: Zeroizing<[u8; KEY_LEN]>,
    handshake: Zeroizing<[u8; KEY_LEN]>,
}

/// A handshake answered, waiting for its first sealed packet
struct Pending {
    session: u32,
    peer: PeerId,
    opener: Opener,
    sealer: Sealer,
    created: Instant,
}

struct Slot {
    active: bool,
    peer: PeerId,
    session: u32,
    /// Where its last authentic packet came from (answers go there)
    addr: SocketAddr,
    opener: Option<Opener>,
    sealer: Option<Sealer>,
    rate: u32,
    /// Capacity [`MAX_NAME`] from the start: a hello does not allocate
    name: String,
    /// The audio packets' seq (loss count)
    seq: SeqTrack,
    packets: u64,
    lost: u64,
    last_seen: Instant,
    last_report: Option<Instant>,
    wants_mic: bool,
    mic_seq: u32,
    mic_packets: u64,
}

/// The receiver's state without its socket
pub(crate) struct Engine {
    me: Identity,
    known: Vec<Known>,
    pending: [Option<Pending>; MAX_PENDING],
    recent: [[u8; NONCE_LEN]; RECENT_NONCES],
    recent_next: usize,
    accepts: Bucket,
    announces: Bucket,
    pub(crate) desk: Desk,
    slots: [Slot; MAX_PEERS],
    pub(crate) stats: ReceiverStats,
    /// The last join or restart logged, and those not logged since
    join_logged: Option<Instant>,
    joins_quiet: u64,
    out: [u8; MAX_DATAGRAM],
    pcm: [i16; MAX_FRAMES * 2],
}

impl Engine {
    pub(crate) fn new(me: Identity, pairings: &[Pairing], now: Instant) -> Engine {
        let mut e = Engine {
            me,
            known: Vec::new(),
            pending: Default::default(),
            recent: [[0; NONCE_LEN]; RECENT_NONCES],
            recent_next: 0,
            accepts: Bucket::new(10, 10),
            announces: Bucket::new(10, 20),
            desk: Desk::default(),
            slots: std::array::from_fn(|_| Slot {
                active: false,
                peer: [0; ID_LEN],
                session: 0,
                addr: SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
                opener: None,
                sealer: None,
                rate: 0,
                name: String::with_capacity(MAX_NAME),
                seq: SeqTrack::default(),
                packets: 0,
                lost: 0,
                last_seen: now,
                last_report: None,
                wants_mic: false,
                mic_seq: 0,
                mic_packets: 0,
            }),
            stats: ReceiverStats::default(),
            join_logged: None,
            joins_quiet: 0,
            out: [0; MAX_DATAGRAM],
            pcm: [0; MAX_FRAMES * 2],
        };
        e.set_pairings(pairings, &mut NoHandler);
        e
    }

    /// The paired PCs from now on; senders no longer paired leave at once
    pub(crate) fn set_pairings(&mut self, pairings: &[Pairing], handler: &mut dyn PeerHandler) {
        self.known = pairings
            .iter()
            .take(MAX_PAIRINGS)
            .map(|p| Known {
                id: p.peer_id,
                long_term: Zeroizing::new(p.key),
                handshake: crypto::handshake_key(&p.key),
            })
            .collect();
        let known = &self.known;
        let still = |id: &PeerId| known.iter().any(|k| k.id == *id);
        for e in self.pending.iter_mut() {
            if e.as_ref().is_some_and(|p| !still(&p.peer)) {
                *e = None;
            }
        }
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if slot.active && !still(&slot.peer) {
                slot.leave();
                handler.left(i);
                tracing::info!(slot = i, "PC audio link: a sender is no longer paired");
            }
        }
    }

    /// One PC paired from now on (replacing an older pairing with it)
    fn add_pairing(&mut self, p: &Pairing) {
        self.known.retain(|k| k.id != p.peer_id);
        if self.known.len() >= MAX_PAIRINGS {
            self.known.remove(0);
        }
        self.known.push(Known {
            id: p.peer_id,
            long_term: Zeroizing::new(p.key),
            handshake: crypto::handshake_key(&p.key),
        });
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

    /// Any sender in a slot asks for the microphone
    pub(crate) fn mic_wanted(&self) -> bool {
        self.slots.iter().any(|s| s.active && s.wants_mic)
    }

    /// One datagram: `buf` is opened in place. Answers go out through
    /// `send`; pairing news through `events`.
    pub(crate) fn datagram(
        &mut self,
        buf: &mut [u8],
        from: SocketAddr,
        now: Instant,
        handler: &mut dyn PeerHandler,
        send: &mut dyn FnMut(&[u8], SocketAddr),
        events: &mut dyn FnMut(PairingEvent),
    ) {
        let Ok(h) = wire::parse_header(buf) else {
            self.stats.malformed += 1;
            return;
        };
        match h.kind {
            kind::PROBE => {
                if self.announces.take(now) {
                    let len = wire::encode_announce(&mut self.out, &self.me.id, &self.me.name, self.desk.is_open());
                    send(&self.out[..len], from);
                }
            }
            kind::PAIR_START | kind::PAIR_CONFIRM => {
                let mut out = [0u8; PAIR_START_LEN];
                let mut paired: Option<Pairing> = None;
                let mut on = |e: PairingEvent| {
                    if let PairingEvent::Paired(p) = &e {
                        paired = Some(p.clone());
                    }
                    events(e);
                };
                let answer = self.desk.datagram(buf, &h, from, now, &self.me, &mut out, &mut on);
                // Paired: it may start a session at once, before the owner
                // has stored it
                if let Some(p) = paired {
                    self.add_pairing(&p);
                }
                if let Some(len) = answer {
                    send(&out[..len], from);
                }
            }
            kind::SESSION_INIT => self.session_init(buf, from, now, send),
            kind::AUDIO | kind::HELLO | kind::BYE => self.sealed(buf, &h, from, now, handler),
            // The other kinds are for sending PCs
            _ => self.stats.unknown += 1,
        }
    }

    fn session_init(&mut self, b: &[u8], from: SocketAddr, now: Instant, send: &mut dyn FnMut(&[u8], SocketAddr)) {
        let sender = id_at(b, HEADER);
        if id_at(b, HEADER + ID_LEN) != self.me.id {
            self.stats.unknown += 1;
            return;
        }
        let Some(known) = self.known.iter().position(|k| k.id == sender) else {
            self.stats.unknown += 1;
            return;
        };
        let body = b.len() - MAC_LEN;
        if !crypto::mac_ok(&self.known[known].handshake[..], &[&b[..body]], &b[body..]) {
            self.stats.unauthenticated += 1;
            return;
        }
        let mut nonce_s = [0u8; NONCE_LEN];
        nonce_s.copy_from_slice(&b[HEADER + 2 * ID_LEN..HEADER + 2 * ID_LEN + NONCE_LEN]);
        if self.recent.contains(&nonce_s) {
            self.stats.replayed += 1;
            return;
        }
        self.recent[self.recent_next] = nonce_s;
        self.recent_next = (self.recent_next + 1) % RECENT_NONCES;
        if !self.accepts.take(now) {
            self.stats.refused += 1;
            return;
        }
        let session = loop {
            let s = crypto::random_u32();
            let used = self.slots.iter().any(|x| x.active && x.session == s)
                || self.pending.iter().flatten().any(|p| p.session == s);
            if s != 0 && !used {
                break s;
            }
        };
        let mut nonce_r = [0u8; NONCE_LEN];
        crypto::random(&mut nonce_r);
        let k = &self.known[known];
        let (to_receiver, to_sender) =
            crypto::session_keys(&k.long_term, &sender, &self.me.id, &nonce_s, &nonce_r, session);
        // One handshake per PC; else a free place, else the oldest
        let place = self
            .pending
            .iter()
            .position(|p| p.as_ref().is_some_and(|p| p.peer == sender))
            .or_else(|| self.pending.iter().position(Option::is_none))
            .unwrap_or_else(|| {
                let oldest = self.pending.iter().flatten().map(|p| p.created).min();
                self.pending.iter().position(|p| p.as_ref().map(|p| p.created) == oldest).unwrap_or(0)
            });
        self.pending[place] = Some(Pending {
            session,
            peer: sender,
            opener: Opener::new(&to_receiver, DIR_TO_RECEIVER),
            sealer: Sealer::new(&to_sender, DIR_TO_SENDER, session),
            created: now,
        });
        let o = &mut self.out;
        wire::write_header(o, kind::SESSION_ACCEPT, 0, session, 0);
        o[HEADER..HEADER + ID_LEN].copy_from_slice(&sender);
        o[HEADER + ID_LEN..HEADER + 2 * ID_LEN].copy_from_slice(&self.me.id);
        o[HEADER + 2 * ID_LEN..HEADER + 2 * ID_LEN + NONCE_LEN].copy_from_slice(&nonce_s);
        o[HEADER + 2 * ID_LEN + NONCE_LEN..HEADER + 2 * ID_LEN + 2 * NONCE_LEN].copy_from_slice(&nonce_r);
        let body = SESSION_ACCEPT_LEN - MAC_LEN;
        let m = crypto::mac(&k.handshake[..], &[&o[..body]]);
        o[body..SESSION_ACCEPT_LEN].copy_from_slice(&m);
        self.stats.handshakes += 1;
        send(&self.out[..SESSION_ACCEPT_LEN], from);
    }

    /// A sealed packet of a sending PC
    fn sealed(&mut self, buf: &mut [u8], h: &Header, from: SocketAddr, now: Instant, handler: &mut dyn PeerHandler) {
        let index = if let Some(i) = self.slots.iter().position(|s| s.active && s.session == h.session) {
            let Some(opener) = self.slots[i].opener.as_mut() else { return };
            match opener.open(buf, h) {
                Ok(_) => i,
                Err(e) => return self.count(e),
            }
        } else if let Some(p) = self.pending.iter().position(|p| p.as_ref().is_some_and(|p| p.session == h.session)) {
            let Some(pending) = self.pending[p].as_mut() else { return };
            if let Err(e) = pending.opener.open(buf, h) {
                return self.count(e);
            }
            // Authentic: the session is real and fresh. It takes a slot
            // (a BYE ends it at once)
            if h.kind == kind::BYE {
                self.pending[p] = None;
                return;
            }
            let rate = match h.kind {
                kind::AUDIO => wire::u32_at(buf, HEADER + 4),
                _ => wire::u32_at(buf, HEADER),
            };
            match self.promote(p, from, rate, now, handler) {
                Some(i) => i,
                None => return,
            }
        } else {
            self.stats.unknown += 1;
            return;
        };
        let slot = &mut self.slots[index];
        slot.addr = from;
        slot.last_seen = now;
        let plain = buf.len() - HEADER - wire::TAG;
        match h.kind {
            kind::AUDIO => self.audio(index, &buf[HEADER..HEADER + plain], handler),
            kind::HELLO => self.hello(index, &buf[HEADER..HEADER + plain]),
            kind::BYE => {
                let slot = &mut self.slots[index];
                tracing::info!(slot = index, packets = slot.packets, lost = slot.lost, "PC audio link: sender stopped");
                slot.leave();
                handler.left(index);
            }
            _ => {}
        }
    }

    fn count(&mut self, e: OpenError) {
        match e {
            OpenError::Replay => self.stats.replayed += 1,
            OpenError::Auth => self.stats.unauthenticated += 1,
        }
    }

    /// The pending handshake `p` takes a slot: this PC's old one (a
    /// restart), or a free one; None (kept pending) when all are taken
    fn promote(
        &mut self,
        p: usize,
        from: SocketAddr,
        rate: u32,
        now: Instant,
        handler: &mut dyn PeerHandler,
    ) -> Option<usize> {
        let peer = self.pending[p].as_ref()?.peer;
        let index = match self.slots.iter().position(|s| s.active && s.peer == peer) {
            Some(i) => {
                self.slots[i].leave();
                handler.left(i);
                if self.may_log_join(now) {
                    tracing::info!(slot = i, not_logged = self.joins_quiet, "PC audio link: sender restarted");
                    self.joins_quiet = 0;
                }
                i
            }
            None => match self.slots.iter().position(|s| !s.active) {
                Some(i) => i,
                None => {
                    self.stats.ignored += 1;
                    return None;
                }
            },
        };
        let pending = self.pending[p].take()?;
        let rate = if wire::is_supported_rate(rate) { rate } else { 0 };
        let slot = &mut self.slots[index];
        slot.active = true;
        slot.peer = pending.peer;
        slot.session = pending.session;
        slot.addr = from;
        slot.opener = Some(pending.opener);
        slot.sealer = Some(pending.sealer);
        slot.rate = rate;
        slot.name.clear();
        slot.seq.reset();
        slot.packets = 0;
        slot.lost = 0;
        slot.last_seen = now;
        slot.last_report = None;
        slot.wants_mic = false;
        slot.mic_seq = 0;
        slot.mic_packets = 0;
        handler.joined(index, rate);
        if self.may_log_join(now) {
            tracing::info!(slot = index, rate, not_logged = self.joins_quiet, "PC audio link: sender joined");
            self.joins_quiet = 0;
        }
        Some(index)
    }

    /// An audio packet's plaintext: seq, rate, PCM
    fn audio(&mut self, index: usize, plain: &[u8], handler: &mut dyn PeerHandler) {
        let seq = wire::u32_at(plain, 0);
        let rate = wire::u32_at(plain, 4);
        if !wire::is_supported_rate(rate) {
            self.stats.malformed += 1;
            return;
        }
        let slot = &mut self.slots[index];
        let Some(lost) = slot.seq.take(seq) else {
            // Behind what played, or a duplicate
            self.stats.late += 1;
            return;
        };
        slot.lost += u64::from(lost);
        slot.rate = rate;
        slot.packets += 1;
        let data = &plain[AUDIO_PREFIX..];
        let samples = (data.len() / 2).min(self.pcm.len());
        for (out, b) in self.pcm.iter_mut().zip(data.as_chunks::<2>().0) {
            *out = i16::from_le_bytes(*b);
        }
        handler.audio(index, rate, &self.pcm[..samples]);
    }

    /// A hello's plaintext: rate, flags, name
    fn hello(&mut self, index: usize, plain: &[u8]) {
        let flags = plain[4];
        let Some(name) = wire::read_name(&plain[5..]) else {
            self.stats.malformed += 1;
            return;
        };
        let slot = &mut self.slots[index];
        let wants = flags & HELLO_WANTS_MIC != 0;
        if wants != slot.wants_mic {
            slot.wants_mic = wants;
            tracing::debug!(slot = index, wants, "PC audio link: a sender's microphone wish");
        }
        if slot.name != name {
            slot.name.clear();
            slot.name.push_str(name);
        }
    }

    /// Senders without an authentic packet for [`TIMEOUT`] leave; stale
    /// handshakes go
    pub(crate) fn expire(&mut self, now: Instant, handler: &mut dyn PeerHandler) {
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if slot.active && now.saturating_duration_since(slot.last_seen) >= TIMEOUT {
                tracing::info!(slot = i, packets = slot.packets, lost = slot.lost, "PC audio link: sender left");
                slot.leave();
                handler.left(i);
            }
        }
        for p in self.pending.iter_mut() {
            if p.as_ref().is_some_and(|p| now.saturating_duration_since(p.created) >= PENDING_TTL) {
                *p = None;
            }
        }
    }

    /// All senders leave (the receiver stops)
    pub(crate) fn clear(&mut self, handler: &mut dyn PeerHandler) {
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if slot.active {
                slot.leave();
                handler.left(i);
            }
        }
    }

    /// A report to each sender due one: a packet of it arrived within the
    /// last second and its last report is a second old
    pub(crate) fn reports(&mut self, now: Instant, send: &mut dyn FnMut(&[u8], SocketAddr)) {
        for slot in self.slots.iter_mut().filter(|s| s.active) {
            let recent = now.saturating_duration_since(slot.last_seen) < REPORT_EVERY;
            let due = slot.last_report.is_none_or(|t| now.saturating_duration_since(t) >= REPORT_EVERY);
            if !(recent && due) {
                continue;
            }
            slot.last_report = Some(now);
            let Some(sealer) = slot.sealer.as_mut() else { continue };
            self.out[HEADER..HEADER + 8].copy_from_slice(&slot.packets.to_le_bytes());
            self.out[HEADER + 8..HEADER + 16].copy_from_slice(&slot.lost.to_le_bytes());
            // A failed report is not retried: the next one follows in a second
            if let Some(len) = sealer.seal(&mut self.out, kind::REPORT, 0, REPORT_PLAIN) {
                send(&self.out[..len], slot.addr);
            }
        }
    }

    /// One microphone packet to every sender that asks for it
    pub(crate) fn mic(&mut self, rate: u32, channels: u16, pcm: &[i16], send: &mut dyn FnMut(&[u8], SocketAddr)) {
        let samples = pcm.len().min(MAX_FRAMES * usize::from(channels.clamp(1, 2)));
        if samples == 0 {
            return;
        }
        for slot in self.slots.iter_mut().filter(|s| s.active && s.wants_mic) {
            let Some(sealer) = slot.sealer.as_mut() else { continue };
            let o = &mut self.out;
            o[HEADER..HEADER + 4].copy_from_slice(&slot.mic_seq.to_le_bytes());
            o[HEADER + 4..HEADER + 8].copy_from_slice(&rate.to_le_bytes());
            o[HEADER + 8] = channels as u8;
            o[HEADER + 9..HEADER + MIC_PREFIX].fill(0);
            for (b, s) in o[HEADER + MIC_PREFIX..].as_chunks_mut::<2>().0.iter_mut().zip(&pcm[..samples]) {
                *b = s.to_le_bytes();
            }
            if let Some(len) = sealer.seal(o, kind::MIC, 0, MIC_PREFIX + samples * 2) {
                slot.mic_seq = slot.mic_seq.wrapping_add(1);
                slot.mic_packets += 1;
                send(&self.out[..len], slot.addr);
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
            info.id = slot.peer;
            if info.name != slot.name {
                info.name.clear();
                info.name.push_str(&slot.name);
            }
            info.rate = slot.rate;
            info.packets = slot.packets;
            info.lost = slot.lost;
            info.wants_mic = slot.wants_mic;
            info.mic_packets = slot.mic_packets;
        }
    }

    #[cfg(test)]
    fn pending_count(&self) -> usize {
        self.pending.iter().flatten().count()
    }
}

impl Slot {
    /// Leaves the slot; its keys go
    fn leave(&mut self) {
        self.active = false;
        self.opener = None;
        self.sealer = None;
        self.wants_mic = false;
    }
}

/// For [`Engine::new`]: nobody is in a slot yet
struct NoHandler;

impl PeerHandler for NoHandler {
    fn joined(&mut self, _: usize, _: u32) {}
    fn audio(&mut self, _: usize, _: u32, _: &[i16]) {}
    fn left(&mut self, _: usize) {}
}

/// What the owner asks of the receive thread
enum Command {
    Pairings(Vec<Pairing>),
    OpenPairing(PairingCode),
    ClosePairing,
}

#[derive(Debug)]
struct Shared {
    stop: AtomicBool,
    /// Per slot; `slot == usize::MAX` marks an empty one (keeps its name's
    /// allocation)
    status: Mutex<[Option<PeerInfo>; MAX_PEERS]>,
    stats: Mutex<ReceiverStats>,
    /// Pairing open: its code (as the receive thread has it)
    pairing: Mutex<Option<PairingCode>>,
    /// Datagrams the socket could not take (too long)
    oversized: AtomicU64,
}

/// The running receiver. Dropping it stops the receive thread; the senders
/// still in a slot get `left` first.
#[derive(Debug)]
pub struct Receiver {
    shared: Arc<Shared>,
    commands: mpsc::Sender<Command>,
    events: Mutex<mpsc::Receiver<PairingEvent>>,
    mic: Mutex<Option<MicFeed>>,
    thread: Option<JoinHandle<()>>,
    port: u16,
}

impl std::fmt::Debug for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Command::Pairings(_) => "Pairings",
            Command::OpenPairing(_) => "OpenPairing",
            Command::ClosePairing => "ClosePairing",
        })
    }
}

impl Receiver {
    /// Binds UDP `config.port` on every address, IPv6 too where the system
    /// has it, and starts the receive thread
    pub fn start(config: ReceiverConfig, handler: Box<dyn PeerHandler>) -> io::Result<Receiver> {
        let socket = bind(config.port)?;
        socket.set_read_timeout(Some(RECV_TIMEOUT))?;
        let port = socket.local_addr()?.port();
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            status: Mutex::new(Default::default()),
            stats: Mutex::new(ReceiverStats::default()),
            pairing: Mutex::new(None),
            oversized: AtomicU64::new(0),
        });
        let (commands, command_rx) = mpsc::channel();
        let (event_tx, events) = mpsc::channel();
        let (feed, source, mic_shared) = mic_ring();
        let engine = Engine::new(config.me, &config.pairings, Instant::now());
        let mut receive = ReceiveLoop {
            socket,
            shared: shared.clone(),
            handler,
            engine: Box::new(engine),
            commands: command_rx,
            events: event_tx,
            mic: source,
            mic_shared,
        };
        let thread = thread::Builder::new().name("lan-audio-receive".into()).spawn(move || receive.run())?;
        tracing::info!(port, paired = config.pairings.len(), "PC audio link: receiving");
        Ok(Receiver {
            shared,
            commands,
            events: Mutex::new(events),
            mic: Mutex::new(Some(feed)),
            thread: Some(thread),
            port,
        })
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
        let mut s = *self.shared.stats.lock().unwrap_or_else(|e| e.into_inner());
        s.malformed += self.shared.oversized.load(Ordering::Relaxed);
        s
    }

    /// The PCs paired with this one from now on (after a pairing, or one
    /// forgotten: a sender no longer paired leaves at once)
    pub fn set_pairings(&self, pairings: Vec<Pairing>) {
        let _ = self.commands.send(Command::Pairings(pairings));
    }

    /// Opens pairing for [`PAIRING_OPEN_FOR`] with a new random code (an
    /// open one is replaced). The code is to be shown to the user.
    pub fn open_pairing(&self) -> PairingCode {
        let code = PairingCode { code: pairing::new_code(), until: Instant::now() + PAIRING_OPEN_FOR };
        *self.shared.pairing.lock().unwrap_or_else(|e| e.into_inner()) = Some(code.clone());
        let _ = self.commands.send(Command::OpenPairing(code.clone()));
        code
    }

    pub fn close_pairing(&self) {
        *self.shared.pairing.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let _ = self.commands.send(Command::ClosePairing);
    }

    /// Pairing is open: its code and deadline
    pub fn pairing(&self) -> Option<PairingCode> {
        self.shared.pairing.lock().unwrap_or_else(|e| e.into_inner()).clone().filter(|c| c.until > Instant::now())
    }

    /// What happened to pairing since the last call (a [`PairingEvent::Paired`]
    /// is to be stored)
    pub fn take_pairing_events(&self) -> Vec<PairingEvent> {
        let events = self.events.lock().unwrap_or_else(|e| e.into_inner());
        events.try_iter().collect()
    }

    /// The microphone's way in, once (None the second time)
    pub fn mic_feed(&self) -> Option<MicFeed> {
        self.mic.lock().unwrap_or_else(|e| e.into_inner()).take()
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
pub(crate) fn bind(port: u16) -> io::Result<UdpSocket> {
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

/// Applies the owner's commands (never waits for one)
fn apply_commands(
    commands: &mpsc::Receiver<Command>,
    engine: &mut Engine,
    handler: &mut dyn PeerHandler,
    push: &mut dyn FnMut(PairingEvent),
) {
    while let Ok(c) = commands.try_recv() {
        match c {
            Command::Pairings(p) => engine.set_pairings(&p, handler),
            Command::OpenPairing(code) => {
                engine.desk.close(PairingClosed::Cancelled, push);
                engine.desk.open(&code.code, code.until);
            }
            Command::ClosePairing => engine.desk.close(PairingClosed::Cancelled, push),
        }
    }
}

struct ReceiveLoop {
    socket: UdpSocket,
    shared: Arc<Shared>,
    handler: Box<dyn PeerHandler>,
    engine: Box<Engine>,
    commands: mpsc::Receiver<Command>,
    events: mpsc::Sender<PairingEvent>,
    mic: MicSource,
    mic_shared: Arc<MicShared>,
}

impl ReceiveLoop {
    fn run(&mut self) {
        // One byte more than the longest datagram: a longer one shows as too long
        let mut buf = [0u8; MAX_DATAGRAM + 1];
        let mut next_tick = Instant::now() + TICK;
        let mut logged = (Instant::now(), 0u64);
        let mut fast = false;
        while !self.shared.stop.load(Ordering::Acquire) {
            let Self { socket, engine, handler, events, mic, mic_shared, commands, .. } = self;
            let mut send = |b: &[u8], to: SocketAddr| {
                // A failed answer is not retried: the other side asks again
                let _ = socket.send_to(b, to);
            };
            let wanted = engine.mic_wanted();
            mic_shared.wanted.store(wanted, Ordering::Relaxed);
            mic.pump(!wanted, |rate, channels, pcm| engine.mic(rate, channels, pcm, &mut send));
            if wanted != fast {
                fast = wanted;
                let _ = socket.set_read_timeout(Some(if fast { MIC_RECV_TIMEOUT } else { RECV_TIMEOUT }));
            }
            match socket.recv_from(&mut buf) {
                Ok((len, from)) => {
                    let now = Instant::now();
                    let mut push = |e: PairingEvent| {
                        let _ = events.send(e);
                    };
                    // What the owner asked meanwhile first (pairing opened
                    // just before a sending PC asks)
                    apply_commands(commands, engine, handler.as_mut(), &mut push);
                    engine.datagram(&mut buf[..len], from, now, handler.as_mut(), &mut send, &mut push);
                }
                Err(e) => match e.kind() {
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {}
                    // Windows: an ICMP port unreachable of an answer sent to
                    // a sender that has gone
                    io::ErrorKind::ConnectionReset => {}
                    // A datagram longer than the buffer (WSAEMSGSIZE)
                    _ if e.raw_os_error() == Some(10040) => {
                        self.shared.oversized.fetch_add(1, Ordering::Relaxed);
                    }
                    _ => {
                        // Not expected; do not spin on it
                        self.shared.oversized.fetch_add(1, Ordering::Relaxed);
                        thread::sleep(Duration::from_millis(10));
                    }
                },
            }
            let now = Instant::now();
            if now < next_tick {
                continue;
            }
            next_tick = now + TICK;
            self.tick(now);
            let s = self.engine.stats;
            let dropped = s.malformed + s.unauthenticated + s.replayed + s.unknown + s.ignored;
            if dropped != logged.1 && now.duration_since(logged.0) >= LOG_EVERY {
                tracing::debug!(
                    malformed = s.malformed,
                    unauthenticated = s.unauthenticated,
                    replayed = s.replayed,
                    unknown = s.unknown,
                    ignored = s.ignored,
                    late = s.late,
                    refused = s.refused,
                    "PC audio link: datagrams dropped"
                );
                logged = (now, dropped);
            }
        }
        self.engine.clear(self.handler.as_mut());
        tracing::info!("PC audio link: receiving stopped");
    }

    /// Commands, timeouts, reports and the status
    fn tick(&mut self, now: Instant) {
        let Self { socket, engine, handler, events, commands, shared, .. } = self;
        let mut push = |e: PairingEvent| {
            let _ = events.send(e);
        };
        apply_commands(commands, engine, handler.as_mut(), &mut push);
        engine.desk.tick(now, &mut push);
        engine.expire(now, handler.as_mut());
        handler.tick();
        let mut send = |b: &[u8], to: SocketAddr| {
            let _ = socket.send_to(b, to);
        };
        engine.reports(now, &mut send);
        // The code as the desk has it (closed after a pairing, wrong codes,
        // or its time)
        {
            let current = engine.desk.current();
            let mut p = shared.pairing.lock().unwrap_or_else(|e| e.into_inner());
            let same = match (p.as_ref(), current) {
                (Some(a), Some((code, until))) => a.code == code && a.until == until,
                (None, None) => true,
                _ => false,
            };
            if !same {
                *p = current.map(|(code, until)| PairingCode { code: code.to_owned(), until });
            }
        }
        engine.stats.refused +=
            engine.accepts.take_refused() + engine.announces.take_refused() + engine.desk.take_refused();
        *shared.stats.lock().unwrap_or_else(|e| e.into_inner()) = engine.stats;
        if let Ok(mut status) = shared.status.lock() {
            engine.publish(&mut status);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{FRAME_BYTES, PROBE_LEN, SESSION_INIT_LEN, TAG};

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

    const RECEIVER: PeerId = [0xEE; ID_LEN];

    fn addr(n: u8) -> SocketAddr {
        SocketAddr::from(([192, 168, 0, n], 50_000))
    }

    fn pairing(n: u8) -> Pairing {
        Pairing { peer_id: [n; ID_LEN], name: format!("PC {n}"), key: [n.wrapping_mul(31); KEY_LEN] }
    }

    /// A sending PC without a socket: its handshake and sealed packets
    struct Client {
        id: PeerId,
        key: [u8; KEY_LEN],
        nonce: [u8; NONCE_LEN],
        session: Option<(u32, Sealer, Opener)>,
        audio_seq: u32,
    }

    impl Client {
        fn new(p: &Pairing) -> Client {
            Client { id: p.peer_id, key: p.key, nonce: [0; NONCE_LEN], session: None, audio_seq: 0 }
        }

        fn init(&mut self) -> Vec<u8> {
            crypto::random(&mut self.nonce);
            let mut o = vec![0u8; SESSION_INIT_LEN];
            wire::write_header(&mut o, kind::SESSION_INIT, 0, 0, 0);
            o[HEADER..HEADER + ID_LEN].copy_from_slice(&self.id);
            o[HEADER + ID_LEN..HEADER + 2 * ID_LEN].copy_from_slice(&RECEIVER);
            o[HEADER + 2 * ID_LEN..HEADER + 2 * ID_LEN + NONCE_LEN].copy_from_slice(&self.nonce);
            let body = SESSION_INIT_LEN - MAC_LEN;
            let m = crypto::mac(&crypto::handshake_key(&self.key)[..], &[&o[..body]]);
            o[body..].copy_from_slice(&m);
            o
        }

        /// Takes the receiver's accept; false if it does not check out
        fn accept(&mut self, b: &[u8]) -> bool {
            let h = wire::parse_header(b).unwrap();
            let body = b.len() - MAC_LEN;
            if !crypto::mac_ok(&crypto::handshake_key(&self.key)[..], &[&b[..body]], &b[body..]) {
                return false;
            }
            let o = HEADER + 2 * ID_LEN;
            let mut nonce_r = [0u8; NONCE_LEN];
            nonce_r.copy_from_slice(&b[o + NONCE_LEN..o + 2 * NONCE_LEN]);
            let (tr, ts) = crypto::session_keys(&self.key, &self.id, &RECEIVER, &self.nonce, &nonce_r, h.session);
            self.session =
                Some((h.session, Sealer::new(&tr, DIR_TO_RECEIVER, h.session), Opener::new(&ts, DIR_TO_SENDER)));
            self.audio_seq = 0;
            true
        }

        fn seal(&mut self, kind: u8, plain: &[u8]) -> Vec<u8> {
            let mut buf = vec![0u8; HEADER + plain.len() + TAG];
            buf[HEADER..HEADER + plain.len()].copy_from_slice(plain);
            let (_, sealer, _) = self.session.as_mut().unwrap();
            let len = sealer.seal(&mut buf, kind, 0, plain.len()).unwrap();
            buf.truncate(len);
            buf
        }

        fn hello(&mut self, wants_mic: bool) -> Vec<u8> {
            let mut plain = [0u8; wire::HELLO_PLAIN];
            plain[..4].copy_from_slice(&48_000u32.to_le_bytes());
            plain[4] = if wants_mic { HELLO_WANTS_MIC } else { 0 };
            wire::write_name(&mut plain[5..], "Desk PC");
            self.seal(kind::HELLO, &plain)
        }

        /// Audio whose first sample is `first`
        fn audio(&mut self, first: i16) -> Vec<u8> {
            let mut plain = vec![0u8; AUDIO_PREFIX + 240 * FRAME_BYTES];
            plain[..4].copy_from_slice(&self.audio_seq.to_le_bytes());
            plain[4..8].copy_from_slice(&48_000u32.to_le_bytes());
            plain[8..10].copy_from_slice(&first.to_le_bytes());
            self.audio_seq = self.audio_seq.wrapping_add(1);
            self.seal(kind::AUDIO, &plain)
        }

        /// Opens a packet of the receiver; its kind and plaintext
        fn open(&mut self, b: &[u8]) -> Option<(u8, Vec<u8>)> {
            let h = wire::parse_header(b).ok()?;
            let (session, _, opener) = self.session.as_mut()?;
            if h.session != *session {
                return None;
            }
            let mut copy = b.to_vec();
            let plain = opener.open(&mut copy, &h).ok()?;
            Some((h.kind, copy[HEADER..HEADER + plain].to_vec()))
        }
    }

    struct Fixture {
        engine: Engine,
        log: Log,
        t0: Instant,
        ms: u64,
        /// Answers: bytes and where to
        sent: Vec<(Vec<u8>, SocketAddr)>,
        events: Vec<PairingEvent>,
    }

    impl Fixture {
        fn new(pairings: &[Pairing]) -> Fixture {
            let t0 = Instant::now();
            let me = Identity { id: RECEIVER, name: "Living room".into() };
            Fixture {
                engine: Engine::new(me, pairings, t0),
                log: Log::default(),
                t0,
                ms: 0,
                sent: Vec::new(),
                events: Vec::new(),
            }
        }

        fn now(&self) -> Instant {
            self.t0 + Duration::from_millis(self.ms)
        }

        /// One datagram from `from`; the answers it caused
        fn send(&mut self, b: &[u8], from: SocketAddr) -> Vec<Vec<u8>> {
            let mut copy = b.to_vec();
            let now = self.now();
            let mut sent = Vec::new();
            let events = &mut self.events;
            self.engine.datagram(
                &mut copy,
                from,
                now,
                &mut self.log,
                &mut |b, a| sent.push((b.to_vec(), a)),
                &mut |e| events.push(e),
            );
            let out = sent.iter().map(|(b, _)| b.clone()).collect();
            self.sent.extend(sent);
            out
        }

        /// A client with a session set up (no slot yet)
        fn connect(&mut self, c: &mut Client, from: SocketAddr) {
            let init = c.init();
            let answers = self.send(&init, from);
            assert_eq!(answers.len(), 1, "an accept");
            assert!(c.accept(&answers[0]));
        }

        fn take_log(&mut self) -> Vec<String> {
            std::mem::take(&mut self.log.0)
        }

        fn active(&self) -> usize {
            self.engine.slots.iter().filter(|s| s.active).count()
        }
    }

    #[test]
    fn a_paired_sender_gets_a_slot_with_its_first_sealed_packet() {
        let p = pairing(1);
        let mut f = Fixture::new(std::slice::from_ref(&p));
        let mut c = Client::new(&p);
        f.connect(&mut c, addr(1));
        assert_eq!(f.active(), 0, "no slot for a handshake alone");
        assert_eq!(f.engine.pending_count(), 1);
        f.send(&c.hello(false), addr(1));
        f.send(&c.audio(7), addr(1));
        f.send(&c.audio(8), addr(1));
        assert_eq!(f.take_log(), ["join 0 48000", "audio 0 7", "audio 0 8"]);
        assert_eq!(f.engine.slots[0].name, "Desk PC");
        assert_eq!(f.engine.pending_count(), 0);
        // Reports go back sealed for this session
        f.ms = 100;
        let now = f.now();
        let mut out = Vec::new();
        f.engine.reports(now, &mut |b, a| out.push((b.to_vec(), a)));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].1, addr(1));
        let (k, plain) = c.open(&out[0].0).expect("a report the client opens");
        assert_eq!((k, wire::u64_at(&plain, 0), wire::u64_at(&plain, 8)), (kind::REPORT, 2, 0));
        assert_eq!(f.engine.stats.unauthenticated + f.engine.stats.unknown, 0);
    }

    #[test]
    fn unpaired_or_wrong_key_senders_get_nothing() {
        let p = pairing(1);
        let mut f = Fixture::new(std::slice::from_ref(&p));
        // Not paired at all
        let mut stranger = Client::new(&pairing(2));
        assert!(f.send(&stranger.init(), addr(2)).is_empty());
        // The paired PC's id with another key
        let mut forged = Client::new(&Pairing { peer_id: p.peer_id, name: String::new(), key: [0x55; KEY_LEN] });
        assert!(f.send(&forged.init(), addr(3)).is_empty());
        // Another receiver's id
        let mut other = Client::new(&p);
        let mut init = other.init();
        init[HEADER + ID_LEN] ^= 1;
        assert!(f.send(&init, addr(4)).is_empty());
        assert_eq!(f.engine.pending_count(), 0);
        assert_eq!((f.engine.stats.unknown, f.engine.stats.unauthenticated), (2, 1));
        // Sealed packets of a made-up session: nothing
        forged.session =
            Some((1234, Sealer::new(&[1; KEY_LEN], DIR_TO_RECEIVER, 1234), Opener::new(&[1; KEY_LEN], DIR_TO_SENDER)));
        assert!(f.send(&forged.audio(1), addr(3)).is_empty());
        assert_eq!(f.active(), 0);
        assert!(f.take_log().is_empty());
        assert!(f.sent.is_empty(), "no answer at all");
    }

    #[test]
    fn a_session_of_a_wrong_key_never_takes_a_slot() {
        let p = pairing(1);
        let mut f = Fixture::new(std::slice::from_ref(&p));
        let mut c = Client::new(&p);
        f.connect(&mut c, addr(1));
        // Sealed with other keys for the same session id
        let session = c.session.as_ref().unwrap().0;
        let mut wrong = Client::new(&p);
        wrong.session = Some((
            session,
            Sealer::new(&[9; KEY_LEN], DIR_TO_RECEIVER, session),
            Opener::new(&[9; KEY_LEN], DIR_TO_SENDER),
        ));
        f.send(&wrong.hello(false), addr(9));
        f.send(&wrong.audio(1), addr(9));
        assert_eq!((f.active(), f.engine.stats.unauthenticated), (0, 2));
        // The real client still gets its slot
        f.send(&c.audio(5), addr(1));
        assert_eq!(f.take_log(), ["join 0 48000", "audio 0 5"]);
    }

    #[test]
    fn replayed_handshakes_and_packets_are_rejected() {
        let p = pairing(1);
        let mut f = Fixture::new(std::slice::from_ref(&p));
        let mut c = Client::new(&p);
        let init = c.init();
        let accept = f.send(&init, addr(1));
        assert!(c.accept(&accept[0]));
        // The same init again, from anywhere: no answer
        assert!(f.send(&init, addr(1)).is_empty());
        assert!(f.send(&init, addr(77)).is_empty());
        assert_eq!(f.engine.stats.replayed, 2);
        let audio = c.audio(3);
        f.send(&audio, addr(1));
        f.send(&audio, addr(1));
        f.send(&audio, addr(66));
        assert_eq!(f.take_log(), ["join 0 48000", "audio 0 3"]);
        assert_eq!(f.engine.stats.replayed, 4);
        // An old init replayed once the nonce memory moved on: answered
        // (bounded), but the replayer cannot seal for that session
        for _ in 0..RECENT_NONCES {
            let mut other = Client::new(&p);
            f.ms += 200;
            f.send(&other.init(), addr(2));
        }
        f.ms += 1000;
        let answers = f.send(&init, addr(88));
        assert_eq!(answers.len(), 1);
        // The recorded audio of the first session does not fit it
        let session = wire::parse_header(&answers[0]).unwrap().session;
        let mut moved = audio.clone();
        moved[8..12].copy_from_slice(&session.to_le_bytes());
        f.send(&moved, addr(88));
        assert!(f.take_log().is_empty());
        assert!(f.engine.stats.unauthenticated >= 1);
    }

    #[test]
    fn tampered_packets_are_dropped() {
        let p = pairing(1);
        let mut f = Fixture::new(std::slice::from_ref(&p));
        let mut c = Client::new(&p);
        f.connect(&mut c, addr(1));
        f.send(&c.audio(1), addr(1));
        f.take_log();
        let good = c.audio(2);
        // Every byte after the session field, flipped: header (kind, flags,
        // counter), payload, tag
        for i in (5..8).chain(12..good.len()) {
            let mut bad = good.clone();
            bad[i] ^= 0x10;
            f.send(&bad, addr(1));
        }
        assert!(f.take_log().is_empty());
        f.send(&good, addr(1));
        assert_eq!(f.take_log(), ["audio 0 2"]);
        // A tampered init
        let mut init = c.init();
        init[HEADER + 2 * ID_LEN] ^= 1;
        assert!(f.send(&init, addr(1)).is_empty());
    }

    #[test]
    fn the_counter_window_takes_reordering_within_it() {
        let p = pairing(1);
        let mut f = Fixture::new(std::slice::from_ref(&p));
        let mut c = Client::new(&p);
        f.connect(&mut c, addr(1));
        let packets: Vec<Vec<u8>> = (0..100).map(|i| c.audio(i)).collect();
        f.send(&packets[0], addr(1));
        f.send(&packets[99], addr(1));
        // 98 ahead in seq: counted lost
        assert_eq!(f.engine.slots[0].lost, 98);
        // Within the window (64): authentic, but behind what played: late
        f.send(&packets[50], addr(1));
        assert_eq!(f.engine.stats.late, 1);
        // Older than the window: a replay as far as the receiver knows
        f.send(&packets[10], addr(1));
        assert_eq!(f.engine.stats.replayed, 1);
        assert_eq!(f.take_log(), ["join 0 48000", "audio 0 0", "audio 0 99"]);
    }

    #[test]
    fn version_1_and_random_bytes() {
        let p = pairing(1);
        let mut f = Fixture::new(std::slice::from_ref(&p));
        let mut v1 = vec![0u8; 20 + 960];
        v1[..6].copy_from_slice(b"BCPL\x01\x01");
        v1[8] = 1;
        v1[16..20].copy_from_slice(&48_000u32.to_le_bytes());
        assert!(f.send(&v1, addr(1)).is_empty());
        assert_eq!(f.engine.stats.malformed, 1);
        let mut x: u64 = 0x2545_F491_4F6C_DD1D;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let kinds = [kind::PROBE, kind::PAIR_START, kind::PAIR_CONFIRM, kind::SESSION_INIT, kind::AUDIO, kind::HELLO];
        for i in 0..20_000 {
            let len = next() as usize % (MAX_DATAGRAM + 8);
            let mut b: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            if i % 2 == 0 && len >= HEADER {
                b[..5].copy_from_slice(b"BCPL\x02");
                b[5] = kinds[(next() % kinds.len() as u64) as usize];
            }
            f.send(&b, addr((i % 250) as u8));
        }
        assert_eq!(f.active(), 0);
        assert!(f.take_log().is_empty());
    }

    #[test]
    fn a_new_session_of_the_same_pc_replaces_its_slot_and_bye_frees_it() {
        let (p1, p2) = (pairing(1), pairing(2));
        let mut f = Fixture::new(&[p1.clone(), p2.clone()]);
        let (mut a, mut b) = (Client::new(&p1), Client::new(&p2));
        f.connect(&mut a, addr(1));
        f.send(&a.audio(1), addr(1));
        f.connect(&mut b, addr(2));
        f.send(&b.audio(2), addr(2));
        // a restarts (from another address)
        let mut a2 = Client::new(&p1);
        f.connect(&mut a2, addr(11));
        f.send(&a2.audio(3), addr(11));
        assert_eq!(
            f.take_log(),
            ["join 0 48000", "audio 0 1", "join 1 48000", "audio 1 2", "left 0", "join 0 48000", "audio 0 3"]
        );
        // The old session's packets are no more
        f.send(&a.audio(4), addr(1));
        assert!(f.take_log().is_empty());
        let bye = b.seal(kind::BYE, &[]);
        f.send(&bye, addr(2));
        assert_eq!(f.take_log(), ["left 1"]);
        assert_eq!(f.active(), 1);
    }

    #[test]
    fn senders_beyond_the_slots_are_ignored_and_silent_ones_leave() {
        let pairings: Vec<Pairing> = (1..=5).map(pairing).collect();
        let mut f = Fixture::new(&pairings);
        let mut clients: Vec<Client> = pairings.iter().map(Client::new).collect();
        for (i, c) in clients.iter_mut().enumerate() {
            f.connect(c, addr(i as u8 + 1));
            f.send(&c.audio(i as i16), addr(i as u8 + 1));
        }
        assert_eq!((f.active(), f.engine.stats.ignored), (MAX_PEERS, 1));
        f.ms = 2_000;
        let now = f.now();
        f.engine.expire(now, &mut f.log);
        assert_eq!(f.active(), 0);
    }

    #[test]
    fn a_forgotten_pc_leaves_at_once() {
        let p = pairing(1);
        let mut f = Fixture::new(std::slice::from_ref(&p));
        let mut c = Client::new(&p);
        f.connect(&mut c, addr(1));
        f.send(&c.audio(1), addr(1));
        f.engine.set_pairings(&[], &mut f.log);
        assert_eq!(f.take_log(), ["join 0 48000", "audio 0 1", "left 0"]);
        assert!(f.send(&c.init(), addr(1)).is_empty());
    }

    #[test]
    fn the_microphone_goes_only_to_senders_that_ask() {
        let (p1, p2) = (pairing(1), pairing(2));
        let mut f = Fixture::new(&[p1.clone(), p2.clone()]);
        let (mut a, mut b) = (Client::new(&p1), Client::new(&p2));
        f.connect(&mut a, addr(1));
        f.connect(&mut b, addr(2));
        f.send(&a.hello(true), addr(1));
        f.send(&b.hello(false), addr(2));
        assert!(f.engine.mic_wanted());
        let mut out = Vec::new();
        let pcm: Vec<i16> = (0..80).collect();
        f.engine.mic(16_000, 1, &pcm, &mut |b, to| out.push((b.to_vec(), to)));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].1, addr(1));
        let (k, plain) = a.open(&out[0].0).unwrap();
        assert_eq!((k, wire::u32_at(&plain, 4), plain[8]), (kind::MIC, 16_000, 1));
        assert_eq!(i16::from_le_bytes([plain[MIC_PREFIX + 2], plain[MIC_PREFIX + 3]]), 1);
        assert!(b.open(&out[0].0).is_none());
        // a no longer asks: nobody does
        f.send(&a.hello(false), addr(1));
        assert!(!f.engine.mic_wanted());
    }

    /// Spoofed floods: memory stays fixed, answers stay below what came in
    /// and below a fixed rate
    #[test]
    fn floods_keep_memory_fixed_and_answers_bounded() {
        let p = pairing(1);
        let mut f = Fixture::new(std::slice::from_ref(&p));
        // A recorded set of 500 valid inits (a sender's handshakes over
        // time), replayed in a loop from 50,000 spoofed addresses for 10 s,
        // with random-MAC inits, probes and pairing starts mixed in
        let mut c = Client::new(&p);
        let recorded: Vec<Vec<u8>> = (0..500).map(|_| c.init()).collect();
        let mut probe = [0u8; PROBE_LEN];
        wire::encode_probe(&mut probe);
        let mut junk = Client::new(&Pairing { peer_id: p.peer_id, name: String::new(), key: [7; KEY_LEN] });
        let starts: Vec<Vec<u8>> = (0..10u8)
            .map(|n| {
                crate::pairing::tests::Client::new(crate::pairing::tests::me(n), RECEIVER, "000000").start.to_vec()
            })
            .collect();
        let (mut received, mut answered, mut answers) = (0usize, 0usize, 0usize);
        for i in 0..50_000u32 {
            f.ms = u64::from(i) / 5;
            let from = SocketAddr::from(([10, (i >> 16) as u8, (i >> 8) as u8, i as u8], 1 + (i % 60_000) as u16));
            let b = match i % 4 {
                0 => recorded[(i as usize / 4) % recorded.len()].clone(),
                1 => junk.init(),
                2 => probe.to_vec(),
                _ => starts[i as usize % starts.len()].clone(),
            };
            received += b.len();
            for a in f.send(&b, from) {
                answered += a.len();
                answers += 1;
            }
            assert!(f.engine.pending_count() <= MAX_PENDING);
            assert!(f.engine.desk.exchanges() <= crate::pairing::MAX_EXCHANGES);
        }
        assert_eq!(f.active(), 0, "no slot for anyone");
        // Byte ratio: at most what came in (here far less)
        assert!(answered * 10 <= received, "{answered} of {received} bytes answered");
        // Rate: 10 s of handshake answers (10 + 10/s) and announces (10 +
        // 20/s); pairing is closed: its refusals at 8 + 8/s
        let limit = (10 + 10 * 10) + (10 + 20 * 10) + (8 + 8 * 10);
        assert!(answers <= limit, "{answers} answers, at most {limit}");
        // The memory: fixed tables, whatever came
        assert!(f.engine.known.len() == 1 && f.engine.recent.len() == RECENT_NONCES);
    }

    #[test]
    fn probes_are_answered_with_the_id_name_and_pairing_state() {
        let mut f = Fixture::new(&[]);
        let mut probe = [0u8; PROBE_LEN];
        wire::encode_probe(&mut probe);
        let answers = f.send(&probe, addr(1));
        assert_eq!(wire::parse_announce(&answers[0]), Some((RECEIVER, "Living room", false)));
        f.engine.desk.open("123456", f.now() + PAIRING_OPEN_FOR);
        let answers = f.send(&probe, addr(1));
        assert_eq!(wire::parse_announce(&answers[0]), Some((RECEIVER, "Living room", true)));
        // A probe one byte short: no answer
        assert!(f.send(&probe[..PROBE_LEN - 1], addr(1)).is_empty());
    }
}
