//! PC audio link (developer mode): one PC sends what it plays to another PC
//! over the local network (crate lan-audio), and that PC plays it through
//! its headphones.
//!
//! One thread, "pc-link", per run (a role with its address and port; the
//! settings' changes start a new run):
//!
//! - send: resolves the receiving PC's address, starts the
//!   [`lan_audio::Sender`] and feeds it the capture of this PC's default
//!   output (System Loopback; the test tone from the command line). The
//!   capture is opened again when it ends or the default output changes,
//!   and tried again every 2 s while it cannot be opened. No Bluetooth: it
//!   runs without an adapter and without a stream.
//! - receive: listens with a [`lan_audio::Receiver`]. Each sender's audio
//!   plays on Windows' default output through a render channel of its own
//!   (session-host: in the session agent when the core runs as a service,
//!   with the renderer's prefill as the playout buffer and its drift
//!   control following the sender's clock), so it mixes with this PC's own
//!   sound and any stream's capture takes it. While a stream's source is
//!   the PC audio link (`audio_capture::received`, [`Origin::PcLink`]), the
//!   first sender's audio goes to that stream instead, and its render
//!   channel is closed meanwhile (as the A2DP sink tool does).
//!
//! The state goes out about once a second, and on changes, as
//! [`ServiceEvent::PcLink`].

use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use audio_capture::received::Origin;
use audio_capture::{Capture, CaptureOptions, Format, Running, SampleFormat, Sink, Source};
use lan_audio::wire::{FRAME_BYTES, MAX_FRAMES};
use lan_audio::{MAX_PEERS, PeerHandler, PeerInfo, Receiver, SenderConfig, SenderStats};
use session_host::host::render::{RenderChannel, RenderTarget};

use crate::service::ServiceEvent;
use crate::settings::Settings;

/// The playout buffer of each sender's render channel: packets of 5 ms
/// arrive evenly on a local network, so less than the A2DP sink tool's
/// 150 ms
pub const PREFILL_MS: u32 = 60;
/// The capture's rate on the sending PC (Windows converts)
const CAPTURE_RATE: u32 = 48_000;
const REPORT_EVERY: Duration = Duration::from_secs(1);
/// Binding, resolving, the socket and the capture: tried again this often
const RETRY_EVERY: Duration = Duration::from_secs(2);
/// A render channel that did not open, or was lost: tried again after this
const REOPEN_EVERY: Duration = Duration::from_secs(1);
/// The run's thread wakes at least this often
const TICK: Duration = Duration::from_millis(50);
/// A render channel's close: not waited on long
const CLOSE_WAIT: Duration = Duration::from_millis(200);

/// What a run does
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Config {
    /// This PC (`me`) sends its audio to `host` (an address or a name) at
    /// `port`: to the receiving PC of `pairing` (None: not paired, nothing
    /// is sent)
    Send {
        host: String,
        port: u16,
        source: SendSource,
        me: lan_audio::Identity,
        pairing: Option<lan_audio::Pairing>,
        want_mic: bool,
    },
    /// Other PCs' audio, on UDP `port` (0: any free port, for tests): of
    /// the PCs in `pairings` only
    Receive { port: u16, me: lan_audio::Identity, pairings: Vec<lan_audio::Pairing> },
}

/// The command line's test pairing (--pc-link-key): both cores take these
/// install ids and the key given on both command lines, so that two cores
/// link without pairing (the tests, the emulator)
pub const TEST_SENDER_ID: lan_audio::PeerId = *b"bc-test-sender\0\0";
pub const TEST_RECEIVER_ID: lan_audio::PeerId = *b"bc-test-receiver";

/// The sending side of the test pairing: this PC and its receiving PC
pub fn test_send(key: [u8; 32]) -> (lan_audio::Identity, lan_audio::Pairing) {
    let me = lan_audio::Identity { id: TEST_SENDER_ID, name: computer_name() };
    (me, lan_audio::Pairing { peer_id: TEST_RECEIVER_ID, name: String::new(), key })
}

/// The receiving side of the test pairing: this PC and its sending PC
pub fn test_receive(key: [u8; 32]) -> (lan_audio::Identity, Vec<lan_audio::Pairing>) {
    let me = lan_audio::Identity { id: TEST_RECEIVER_ID, name: computer_name() };
    (me, vec![lan_audio::Pairing { peer_id: TEST_SENDER_ID, name: String::new(), key }])
}

/// What the sending PC sends
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendSource {
    /// Its default output (System Loopback)
    Loopback,
    /// The test tone (the command line, the tests)
    TestTone,
}

impl Config {
    /// The run the settings ask for; None while the link is off
    pub fn from_settings(s: &Settings) -> Option<Config> {
        // PC link v2: core agent: this install's id (made once, kept), and
        // the pairings of PcLinkSettings::paired with their keys (DPAPI,
        // win_sys::dpapi); `send_to` picks the send role's pairing
        let me = lan_audio::Identity { id: [0; 16], name: computer_name() };
        match s.pc_link()? {
            "send" => Some(Config::Send {
                host: s.pc_link.host.trim().to_string(),
                port: s.pc_link.port,
                source: SendSource::Loopback,
                me,
                pairing: None,
                want_mic: s.pc_link.mic,
            }),
            "receive" => Some(Config::Receive { port: s.pc_link.port, me, pairings: Vec::new() }),
            _ => None,
        }
    }

    fn role(&self) -> &'static str {
        match self {
            Config::Send { .. } => "send",
            Config::Receive { .. } => "receive",
        }
    }
}

/// The link's run while it is in force
struct Run {
    config: Config,
    stop: Arc<AtomicBool>,
    report: Arc<Mutex<ipc::PcLinkState>>,
    /// receive: the port bound (0 until then)
    port: Arc<AtomicU16>,
    thread: Option<JoinHandle<()>>,
}

impl Run {
    fn ended(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The link's place in the service
#[derive(Default)]
pub struct PcLink {
    run: Mutex<Option<Run>>,
    /// The command line's run, in place of the settings'
    forced: Mutex<Option<Config>>,
}

impl PcLink {
    /// Runs `config` (the settings'; the command line's instead when it set
    /// one), or stops the run for None. The same config keeps the run.
    pub fn apply(&self, config: Option<Config>, events: &mpsc::Sender<ServiceEvent>) {
        let config = self.forced.lock().unwrap_or_else(|e| e.into_inner()).clone().or(config);
        let mut slot = self.run.lock().unwrap_or_else(|e| e.into_inner());
        if slot.as_ref().map(|r| &r.config) == config.as_ref() && slot.as_ref().is_none_or(|r| !r.ended()) {
            return;
        }
        let was_on = slot.take().is_some();
        if let Some(config) = config {
            tracing::info!("PC audio link: {} on", config.role());
            match start(config, events.clone()) {
                Ok(run) => *slot = Some(run),
                Err(e) => tracing::warn!("PC audio link: cannot start its thread: {e}"),
            }
        } else if was_on {
            tracing::info!("PC audio link: off");
        }
        drop(slot);
        let _ = events.send(ServiceEvent::PcLink);
    }

    /// The command line's run in place of the settings' from now on
    pub fn force(&self, config: Config, events: &mpsc::Sender<ServiceEvent>) {
        *self.forced.lock().unwrap_or_else(|e| e.into_inner()) = Some(config.clone());
        self.apply(Some(config), events);
    }

    /// Stops the run (the core ends)
    pub fn stop(&self) {
        let run = self.run.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(run);
    }

    /// The state; None while the link is off
    pub fn status(&self) -> Option<ipc::PcLinkState> {
        let slot = self.run.lock().unwrap_or_else(|e| e.into_inner());
        let run = slot.as_ref()?;
        Some(run.report.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }

    /// receive: the UDP port it listens on, once bound
    pub fn local_port(&self) -> Option<u16> {
        let slot = self.run.lock().unwrap_or_else(|e| e.into_inner());
        slot.as_ref().map(|r| r.port.load(Ordering::Acquire)).filter(|&p| p != 0)
    }
}

fn start(config: Config, events: mpsc::Sender<ServiceEvent>) -> std::io::Result<Run> {
    let stop = Arc::new(AtomicBool::new(false));
    let report =
        Arc::new(Mutex::new(ipc::PcLinkState { role: config.role().to_string(), ..ipc::PcLinkState::default() }));
    let port = Arc::new(AtomicU16::new(0));
    let ctx = Ctx { stop: stop.clone(), report: report.clone(), events, last: None };
    let thread = {
        let config = config.clone();
        let port = port.clone();
        std::thread::Builder::new().name("pc-link".into()).spawn(move || match config {
            Config::Send { host, port, source, me, pairing, want_mic } => {
                send_loop(&host, port, source, Link { me, pairing, want_mic }, ctx)
            }
            Config::Receive { port: wanted, me, pairings } => receive_loop(wanted, me, pairings, &port, ctx),
        })?
    };
    Ok(Run { config, stop, report, port, thread: Some(thread) })
}

/// What a run's thread reports through
struct Ctx {
    stop: Arc<AtomicBool>,
    report: Arc<Mutex<ipc::PcLinkState>>,
    events: mpsc::Sender<ServiceEvent>,
    /// When the state went out last
    last: Option<Instant>,
}

impl Ctx {
    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// The state goes out when it changed, else once a second
    fn publish(&mut self, state: ipc::PcLinkState) {
        let now = Instant::now();
        let changed = {
            let mut r = self.report.lock().unwrap_or_else(|e| e.into_inner());
            // The counters move all the time: they go out once a second
            let changed = without_counters(&r) != without_counters(&state);
            *r = state;
            changed
        };
        if changed || self.last.is_none_or(|t| now.duration_since(t) >= REPORT_EVERY) {
            self.last = Some(now);
            let _ = self.events.send(ServiceEvent::PcLink);
        }
    }

    /// Waits up to `d`, or until the run stops
    fn wait(&self, d: Duration) {
        let until = Instant::now() + d;
        while !self.stopping() {
            let now = Instant::now();
            if now >= until {
                break;
            }
            std::thread::sleep((until - now).min(TICK));
        }
    }
}

/// The state as it changes in its own right (not its counters)
fn without_counters(s: &ipc::PcLinkState) -> ipc::PcLinkState {
    ipc::PcLinkState {
        packets: 0,
        lost: 0,
        peers: s.peers.iter().map(|p| ipc::PcLinkPeer { packets: 0, lost: 0, ..p.clone() }).collect(),
        ..s.clone()
    }
}

fn error(key: &str) -> Option<ipc::Msg> {
    Some(ipc::Msg::new(key))
}

// ---------------------------------------------------------------------------
// send
// ---------------------------------------------------------------------------

/// The send role's state: the sender's counters, or why it does not run
pub(crate) fn send_state(stats: Option<SenderStats>, error: Option<ipc::Msg>) -> ipc::PcLinkState {
    let stats = stats.unwrap_or_default();
    // A capture whose rate the link cannot carry sends nothing
    let error = error.or_else(|| stats.unsupported_format.then(|| ipc::Msg::new("error.pc_link_no_capture")));
    ipc::PcLinkState {
        role: "send".into(),
        error,
        answered: stats.answered,
        packets: stats.packets,
        lost: stats.lost,
        connected: stats.connected,
        mic_arriving: stats.mic_arriving,
        mic_packets: stats.mic_packets,
        mic_lost: stats.mic_lost,
        ..ipc::PcLinkState::default()
    }
}

/// Reports `key` until the run stops (nothing else to do)
fn idle(ctx: &mut Ctx, key: &str) {
    ctx.publish(send_state(None, error(key)));
    while !ctx.stopping() {
        ctx.wait(REPORT_EVERY);
        ctx.publish(send_state(None, error(key)));
    }
}

/// The receiving PC's address: an IP address (also with a port, or an IPv6
/// one in brackets) or a name; an IPv4 address first. None: not found.
pub(crate) fn resolve(host: &str, port: u16) -> Option<SocketAddr> {
    let host = host.trim();
    if let Ok(addr) = host.parse::<SocketAddr>() {
        return Some(addr);
    }
    if port == 0 {
        return None;
    }
    let bare = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    let found: Vec<SocketAddr> = (bare, port).to_socket_addrs().ok()?.collect();
    found.iter().find(|a| a.is_ipv4()).or(found.first()).copied()
}

/// Resolves on a thread of its own (a name lookup may take seconds): a stop
/// meanwhile does not wait for it
fn resolve_unless_stopped(ctx: &Ctx, host: &str, port: u16) -> Option<Option<SocketAddr>> {
    let (tx, rx) = mpsc::channel();
    let host = host.to_string();
    let spawned = std::thread::Builder::new().name("pc-link-resolve".into()).spawn(move || {
        let _ = tx.send(resolve(&host, port));
    });
    if spawned.is_err() {
        return Some(None);
    }
    loop {
        match rx.recv_timeout(TICK) {
            Ok(found) => return Some(found),
            Err(RecvTimeoutError::Timeout) if !ctx.stopping() => {}
            Err(RecvTimeoutError::Timeout) => return None,
            Err(RecvTimeoutError::Disconnected) => return Some(None),
        }
    }
}

/// The name the receiving PC shows: this PC's
fn computer_name() -> String {
    win_sys::computer::computer_name().or_else(|| std::env::var("COMPUTERNAME").ok()).unwrap_or_default()
}

/// Hands the sender's sink to a capture and back when that capture ends
/// (dropped with its thread), so that the next capture feeds the same
/// sender: the receiving PC keeps it in its slot
struct Lent {
    sink: Option<lan_audio::CaptureSink>,
    back: mpsc::Sender<lan_audio::CaptureSink>,
}

impl Sink for Lent {
    fn audio(&mut self, data: &[u8], frames: usize, format: Format) {
        if let Some(s) = &mut self.sink {
            s.audio(data, frames, format);
        }
    }

    fn silence(&mut self, frames: usize, format: Format) {
        if let Some(s) = &mut self.sink {
            s.silence(frames, format);
        }
    }
}

impl Drop for Lent {
    fn drop(&mut self) {
        if let Some(s) = self.sink.take() {
            let _ = self.back.send(s);
        }
    }
}

/// A capture of this PC's audio for the link
struct Captured {
    running: Running,
    /// The default output it was opened on (System Loopback)
    default: Option<String>,
}

fn open_capture(
    source: SendSource,
    mut sink: lan_audio::CaptureSink,
    back: &mpsc::Sender<lan_audio::CaptureSink>,
) -> Option<Captured> {
    let (what, default) = match source {
        SendSource::Loopback => (Source::SystemLoopback, session_host::devices::default_render_device()),
        SendSource::TestTone => (crate::measure::tone_source(), None),
    };
    let options = CaptureOptions {
        preferred_rate: Some(CAPTURE_RATE),
        // Silence goes out as zeros: the receiving PC keeps following this
        // PC's clock
        fill_silence: true,
        raw: false,
        silence_behind: false,
    };
    // Through the session agent when the core runs as a service
    let capture = match Capture::open(&what, &options) {
        Ok(c) => c,
        Err(e) => {
            tracing::debug!("PC audio link: the capture did not open ({e})");
            let _ = back.send(sink);
            return None;
        }
    };
    // More than two channels are mixed down by their speakers
    sink.set_channel_mask(capture.channel_mask());
    let lent = Box::new(Lent { sink: Some(sink), back: back.clone() });
    let f = capture.format();
    match capture.start(lent) {
        Ok(running) => {
            tracing::info!("PC audio link: capturing at {} Hz, {} channels", f.sample_rate, f.channels);
            Some(Captured { running, default })
        }
        Err(e) => {
            tracing::debug!("PC audio link: the capture did not start ({e})");
            None
        }
    }
}

/// The send role's identity and pairing
struct Link {
    me: lan_audio::Identity,
    pairing: Option<lan_audio::Pairing>,
    want_mic: bool,
}

fn send_loop(host: &str, port: u16, source: SendSource, link: Link, mut ctx: Ctx) {
    // PC link v2: core agent: an empty host finds the paired PC by
    // lan_audio::find (and again when it stops answering, Sender::set_target);
    // the microphone into PcLinkSettings::mic_output through a MicHandler
    let Some(pairing) = link.pairing else {
        idle(&mut ctx, "error.pc_link_not_paired");
        return;
    };
    if host.is_empty() {
        idle(&mut ctx, "error.pc_link_no_host");
        return;
    }
    let target = loop {
        let Some(found) = resolve_unless_stopped(&ctx, host, port) else { return };
        if let Some(addr) = found {
            break addr;
        }
        tracing::info!("PC audio link: the receiving PC's address was not found");
        ctx.publish(send_state(None, error("error.pc_link_unresolved")));
        ctx.wait(RETRY_EVERY);
        if ctx.stopping() {
            return;
        }
    };
    tracing::info!("PC audio link: sending ({})", if target.is_ipv4() { "IPv4" } else { "IPv6" });
    let (back_tx, back_rx) = mpsc::channel();
    let mut sender: Option<lan_audio::Sender> = None;
    let mut sink: Option<lan_audio::CaptureSink> = None;
    let mut capture: Option<Captured> = None;
    let mut next_sender = Instant::now();
    let mut next_capture = Instant::now();
    let mut next_check = Instant::now() + RETRY_EVERY;
    let mut socket_failed = false;
    while !ctx.stopping() {
        let now = Instant::now();
        if sender.is_none() && now >= next_sender {
            let config =
                SenderConfig { target, me: link.me.clone(), pairing: pairing.clone(), want_mic: link.want_mic };
            match lan_audio::Sender::start(config, None) {
                Ok((s, k)) => {
                    sender = Some(s);
                    sink = Some(k);
                    socket_failed = false;
                }
                Err(e) => {
                    tracing::warn!(kind = ?e.kind(), "PC audio link: the socket did not open");
                    socket_failed = true;
                    next_sender = now + RETRY_EVERY;
                }
            }
        }
        // Ended (the device went, the agent was lost), or the default output
        // changed: opened again
        if let Some(c) = &capture {
            let mut reopen = c.running.ended();
            if reopen {
                tracing::info!("PC audio link: the capture ended ({:?}), opening it again", c.running.end_reason());
            } else if source == SendSource::Loopback && now >= next_check {
                next_check = now + RETRY_EVERY;
                if session_host::devices::default_render_device() != c.default {
                    tracing::info!("PC audio link: another default output, capturing it");
                    reopen = true;
                }
            }
            if reopen {
                capture = None;
                next_capture = now;
            }
        }
        if capture.is_none() && sender.is_some() {
            while let Ok(k) = back_rx.try_recv() {
                sink = Some(k);
            }
            match sink.take() {
                Some(k) if now >= next_capture => {
                    capture = open_capture(source, k, &back_tx);
                    if capture.is_none() {
                        // The sink came back with the failed capture
                        sink = back_rx.try_recv().ok();
                        next_capture = now + RETRY_EVERY;
                    }
                    next_check = now + RETRY_EVERY;
                }
                Some(k) => sink = Some(k),
                // Not back (a capture thread that did not end): a new sender
                None => {
                    tracing::debug!("PC audio link: the sender's sink did not come back, a new sender");
                    sender = None;
                    next_sender = now;
                    continue;
                }
            }
        }
        let error = if socket_failed {
            error("error.pc_link_socket")
        } else if sender.is_some() && capture.is_none() {
            error("error.pc_link_no_capture")
        } else {
            None
        };
        ctx.publish(send_state(sender.as_ref().map(lan_audio::Sender::stats), error));
        ctx.wait(TICK);
    }
    // The capture first: its thread holds the sender's sink
    drop(capture);
    if let Some(s) = &sender {
        let st = s.stats();
        tracing::info!(packets = st.packets, lost = st.lost, errors = st.send_errors, "PC audio link: send stopped");
    }
}

// ---------------------------------------------------------------------------
// receive
// ---------------------------------------------------------------------------

/// Where a sender's audio plays (a render channel; a fake in the tests)
pub(crate) trait Output: Send {
    /// Queues interleaved 16-bit stereo bytes; never blocks or allocates
    fn push(&mut self, bytes: &[u8]) -> bool;
    /// It went (its renderer ended, or the agent was lost)
    fn gone(&self) -> bool;
    /// Closed on the run's thread (it may wait)
    fn close(self: Box<Self>);
}

impl Output for RenderChannel {
    fn push(&mut self, bytes: &[u8]) -> bool {
        RenderChannel::push(self, bytes)
    }

    fn gone(&self) -> bool {
        self.lost() || self.ended()
    }

    fn close(self: Box<Self>) {
        RenderChannel::close(*self, CLOSE_WAIT);
    }
}

/// The stream's feed (`audio_capture::received`; a fake in the tests)
pub(crate) trait Direct: Send {
    /// Puts the audio in the feed; false (nothing kept) while no stream
    /// reads it
    fn offer(&mut self, rate: u32, pcm: &[i16]) -> bool;
    /// The sender of the feed changed or left: the stream starts over
    fn clear(&mut self);
}

/// The PC audio link's feed of `audio_capture::received`
struct LinkFeed;

impl Direct for LinkFeed {
    fn offer(&mut self, rate: u32, pcm: &[i16]) -> bool {
        Origin::PcLink.offer(rate, pcm)
    }

    fn clear(&mut self) {
        Origin::PcLink.clear();
    }
}

/// The handler's asks of the run's thread
pub(crate) enum ToRun {
    /// A render channel for `slot` at `rate`, answered with [`Opened`]
    Open { slot: usize, rate: u32 },
    /// Closes it (closing may wait)
    Close(Box<dyn Output>),
}

/// The run's answer to [`ToRun::Open`] (None: it did not open)
pub(crate) struct Opened {
    slot: usize,
    rate: u32,
    output: Option<Box<dyn Output>>,
}

/// What the handler tells the state
#[derive(Default)]
pub(crate) struct Playing {
    slots: [AtomicBool; MAX_PEERS],
}

impl Playing {
    fn get(&self) -> [bool; MAX_PEERS] {
        std::array::from_fn(|i| self.slots[i].load(Ordering::Relaxed))
    }
}

#[derive(Default)]
struct Slot {
    active: bool,
    rate: u32,
    output: Option<Box<dyn Output>>,
    /// An open was asked for and not answered yet: one at a time per slot,
    /// whatever the sender does meanwhile (leaves, comes back, another rate)
    in_flight: bool,
    /// Not opened again before this (a failed or lost channel)
    next_open: Option<Instant>,
    /// The last open asked for: the next one no sooner than a second later
    /// (kept across a sender's restart)
    last_open: Option<Instant>,
}

/// Each sender's audio, on the receive thread: never waits, allocates only
/// when a channel is asked for or handed back (not per packet)
pub(crate) struct Handler {
    slots: [Slot; MAX_PEERS],
    /// The slot whose audio goes to the stream
    direct_slot: Option<usize>,
    direct: Box<dyn Direct>,
    to_run: mpsc::Sender<ToRun>,
    opened: mpsc::Receiver<Opened>,
    playing: Arc<Playing>,
    /// The stream's feed holds audio of a sender no longer direct: cleared
    /// at most once a second (a sender restarting on every packet does not
    /// clear it on every packet)
    feed_stale: bool,
    last_clear: Option<Instant>,
    /// [`REOPEN_EVERY`] (shorter in the tests)
    reopen: Duration,
    bytes: [u8; MAX_FRAMES * FRAME_BYTES],
}

impl Handler {
    pub(crate) fn new(
        direct: Box<dyn Direct>,
        to_run: mpsc::Sender<ToRun>,
        opened: mpsc::Receiver<Opened>,
        playing: Arc<Playing>,
        reopen: Duration,
    ) -> Handler {
        Handler {
            slots: Default::default(),
            direct_slot: None,
            direct,
            to_run,
            opened,
            playing,
            feed_stale: false,
            last_clear: None,
            reopen,
            bytes: [0; MAX_FRAMES * FRAME_BYTES],
        }
    }

    fn close(&self, output: Box<dyn Output>) {
        let _ = self.to_run.send(ToRun::Close(output));
    }

    /// Takes the channels the run opened: kept where still wanted (the
    /// sender there, at that rate, not sent to the stream), else closed
    fn take_opened(&mut self, now: Instant) {
        while let Ok(o) = self.opened.try_recv() {
            let direct = self.direct_slot == Some(o.slot);
            let slot = &mut self.slots[o.slot];
            slot.in_flight = false;
            let wanted = slot.active && slot.rate == o.rate && slot.output.is_none() && !direct;
            match o.output {
                Some(out) if wanted => slot.output = Some(out),
                Some(out) => self.close(out),
                None => slot.next_open = Some(now + self.reopen),
            }
        }
    }

    /// The feed of a sender no longer direct is cleared, unless it was
    /// cleared within the last second (then at a later tick)
    fn clear_feed_if_due(&mut self, now: Instant) {
        if self.feed_stale && self.last_clear.is_none_or(|t| now >= t + self.reopen) {
            self.direct.clear();
            self.feed_stale = false;
            self.last_clear = Some(now);
        }
    }

    fn lowest_active(&self) -> Option<usize> {
        self.slots.iter().position(|s| s.active)
    }

    fn stop_direct(&mut self, now: Instant) {
        if self.direct_slot.take().is_some() {
            tracing::debug!("PC audio link: no stream takes the first sender's audio, playing it here");
            self.feed_stale = true;
            self.clear_feed_if_due(now);
        }
    }
}

impl PeerHandler for Handler {
    fn joined(&mut self, slot: usize, rate: u32) {
        let s = &mut self.slots[slot];
        s.active = true;
        s.rate = rate;
    }

    fn audio(&mut self, slot: usize, rate: u32, pcm: &[i16]) {
        let now = Instant::now();
        self.take_opened(now);
        // Another rate: a channel of that rate (opened no sooner than the
        // last open allows)
        if self.slots[slot].rate != rate {
            self.slots[slot].rate = rate;
            if let Some(out) = self.slots[slot].output.take() {
                self.close(out);
            }
        }
        // The first sender's audio to the stream while one reads it
        if self.lowest_active() == Some(slot) {
            if self.direct_slot.is_some_and(|d| d != slot) {
                self.stop_direct(now);
            }
            if self.direct.offer(rate, pcm) {
                if self.direct_slot.is_none() {
                    tracing::debug!(slot, "PC audio link: a stream sends this sender's audio on, its output closed");
                    self.direct_slot = Some(slot);
                    // What another sender left in it: cleared if due, else
                    // it plays out (the feed keeps a second at most)
                    self.clear_feed_if_due(now);
                    self.feed_stale = false;
                }
                let s = &mut self.slots[slot];
                s.next_open = None;
                if let Some(out) = s.output.take() {
                    self.close(out);
                }
                self.playing.slots[slot].store(true, Ordering::Relaxed);
                return;
            }
        }
        if self.direct_slot == Some(slot) {
            self.stop_direct(now);
        }
        let s = &mut self.slots[slot];
        if s.output.as_ref().is_some_and(|o| o.gone()) {
            if let Some(out) = s.output.take() {
                let _ = self.to_run.send(ToRun::Close(out));
            }
            s.next_open = Some(now + self.reopen);
        }
        let due = s.next_open.is_none_or(|t| now >= t) && s.last_open.is_none_or(|t| now >= t + self.reopen);
        if s.output.is_none() && !s.in_flight && due {
            s.in_flight = true;
            s.last_open = Some(now);
            let _ = self.to_run.send(ToRun::Open { slot, rate });
        }
        let playing = match s.output.as_mut() {
            Some(out) => {
                let n = (pcm.len() * 2).min(self.bytes.len());
                for (b, v) in self.bytes[..n].as_chunks_mut::<2>().0.iter_mut().zip(pcm) {
                    *b = v.to_le_bytes();
                }
                out.push(&self.bytes[..n]);
                true
            }
            None => false,
        };
        self.playing.slots[slot].store(playing, Ordering::Relaxed);
    }

    fn left(&mut self, slot: usize) {
        let s = &mut self.slots[slot];
        s.active = false;
        s.next_open = None;
        let out = s.output.take();
        if let Some(out) = out {
            self.close(out);
        }
        if self.direct_slot == Some(slot) {
            self.stop_direct(Instant::now());
        }
        self.playing.slots[slot].store(false, Ordering::Relaxed);
    }

    /// A channel opened for a sender that left meanwhile is closed now, not
    /// at the next packet; a stale feed is cleared once due
    fn tick(&mut self) {
        let now = Instant::now();
        self.take_opened(now);
        if self.direct_slot.is_none() {
            self.clear_feed_if_due(now);
        }
    }
}

impl Drop for Handler {
    fn drop(&mut self) {
        for i in 0..MAX_PEERS {
            if let Some(out) = self.slots[i].output.take() {
                self.close(out);
            }
        }
        if self.direct_slot.take().is_some() || self.feed_stale {
            self.direct.clear();
        }
    }
}

/// The receive role's state
pub(crate) fn receive_state(
    peers: &[PeerInfo],
    playing: [bool; MAX_PEERS],
    direct: bool,
    error: Option<ipc::Msg>,
) -> ipc::PcLinkState {
    let mut peers: Vec<&PeerInfo> = peers.iter().filter(|p| p.slot < MAX_PEERS).collect();
    peers.sort_by_key(|p| p.slot);
    ipc::PcLinkState {
        role: "receive".into(),
        error,
        direct,
        peers: peers
            .into_iter()
            .map(|p| ipc::PcLinkPeer {
                id: lan_audio::id_to_hex(&p.id),
                name: p.name.clone(),
                packets: p.packets,
                lost: p.lost,
                playing: playing[p.slot],
                mic: p.wants_mic && p.mic_packets > 0,
            })
            .collect(),
        ..ipc::PcLinkState::default()
    }
}

/// A render channel on Windows' default output for a sender at `rate`
fn open_output(rate: u32) -> Option<Box<dyn Output>> {
    let format = Format { sample_rate: rate, channels: 2, sample_format: SampleFormat::I16 };
    let target = RenderTarget::Endpoint { device_id: String::new(), prefill_ms: PREFILL_MS };
    match session_host::host::render::open_render(format, target) {
        Ok(ch) => Some(Box::new(ch)),
        Err(e) => {
            tracing::warn!("PC audio link: the output did not open ({e})");
            None
        }
    }
}

/// Serves the handler's asks until `until` (checked before each one, so a
/// backlog never keeps the run from seeing a stop)
fn serve(
    asks: &mpsc::Receiver<ToRun>,
    answers: Option<&mpsc::Sender<Opened>>,
    until: Instant,
    stop: &AtomicBool,
    open: &dyn Fn(u32) -> Option<Box<dyn Output>>,
) {
    loop {
        let now = Instant::now();
        if now >= until || stop.load(Ordering::Acquire) {
            break;
        }
        match asks.recv_timeout(until - now) {
            Ok(ToRun::Open { slot, rate }) => {
                let output = open(rate);
                if let Some(tx) = answers {
                    if let Err(mpsc::SendError(o)) = tx.send(Opened { slot, rate, output })
                        && let Some(out) = o.output
                    {
                        out.close();
                    }
                } else if let Some(out) = output {
                    out.close();
                }
            }
            Ok(ToRun::Close(out)) => out.close(),
            Err(_) => break,
        }
    }
}

fn receive_loop(
    wanted: u16,
    me: lan_audio::Identity,
    pairings: Vec<lan_audio::Pairing>,
    bound: &AtomicU16,
    mut ctx: Ctx,
) {
    // PC link v2: core agent: pairing (Receiver::open_pairing, its events
    // stored), the headset microphone into Receiver::mic_feed while
    // MicFeed::wanted
    let playing = Arc::new(Playing::default());
    let (to_run_tx, to_run_rx) = mpsc::channel::<ToRun>();
    let mut receiver: Option<Receiver> = None;
    let mut opened_tx: Option<mpsc::Sender<Opened>> = None;
    let mut next_bind = Instant::now();
    let mut error: Option<ipc::Msg> = None;
    while !ctx.stopping() {
        let now = Instant::now();
        if receiver.is_none() && now >= next_bind {
            let (tx, rx) = mpsc::channel();
            let handler = Handler::new(Box::new(LinkFeed), to_run_tx.clone(), rx, playing.clone(), REOPEN_EVERY);
            let config = lan_audio::ReceiverConfig { port: wanted, me: me.clone(), pairings: pairings.clone() };
            match Receiver::start(config, Box::new(handler)) {
                Ok(r) => {
                    bound.store(r.local_port(), Ordering::Release);
                    receiver = Some(r);
                    opened_tx = Some(tx);
                    error = None;
                }
                Err(e) => {
                    let key = if e.kind() == std::io::ErrorKind::AddrInUse {
                        "error.pc_link_port_in_use"
                    } else {
                        "error.pc_link_socket"
                    };
                    if error.as_ref().is_none_or(|m| m.key != key) {
                        tracing::warn!(kind = ?e.kind(), "PC audio link: cannot listen");
                    }
                    error = Some(ipc::Msg::new(key));
                    next_bind = now + RETRY_EVERY;
                }
            }
        }
        serve(&to_run_rx, opened_tx.as_ref(), Instant::now() + TICK, &ctx.stop, &open_output);
        let peers = receiver.as_ref().map(Receiver::peers).unwrap_or_default();
        ctx.publish(receive_state(&peers, playing.get(), Origin::PcLink.in_use(), error.clone()));
    }
    // The handler hands its channels back as it goes
    drop(opened_tx);
    drop(receiver);
    while let Ok(m) = to_run_rx.try_recv() {
        if let ToRun::Close(out) = m {
            out.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn the_settings_give_the_run() {
        let mut s = Settings { debug_mode: true, ..Settings::default() };
        s.dev_features.pc_link = true;
        assert_eq!(Config::from_settings(&s), None);
        s.pc_link.role = "send".into();
        s.pc_link.host = " pc2 ".into();
        let Some(Config::Send { host, port, source, .. }) = Config::from_settings(&s) else { panic!("not send") };
        assert_eq!((host.as_str(), port, source), ("pc2", ipc::PC_LINK_PORT, SendSource::Loopback));
        s.pc_link.role = "receive".into();
        s.pc_link.port = 50_000;
        assert!(matches!(Config::from_settings(&s), Some(Config::Receive { port: 50_000, .. })));
        s.debug_mode = false;
        assert_eq!(Config::from_settings(&s), None);
    }

    #[test]
    fn addresses_resolve() {
        assert_eq!(resolve("127.0.0.1", 51_210), Some("127.0.0.1:51210".parse().unwrap()));
        assert_eq!(resolve(" 10.0.0.2:4000 ", 51_210), Some("10.0.0.2:4000".parse().unwrap()));
        assert_eq!(resolve("[::1]", 51_210), Some("[::1]:51210".parse().unwrap()));
        assert_eq!(resolve("::1", 51_210), Some("[::1]:51210".parse().unwrap()));
        assert_eq!(resolve("127.0.0.1", 0), None);
        assert_eq!(resolve("no such host.invalid", 51_210), None);
    }

    #[test]
    fn the_send_state_maps_the_counters() {
        let stats = SenderStats { answered: true, packets: 900, lost: 3, ..SenderStats::default() };
        let s = send_state(Some(stats), None);
        assert_eq!((s.role.as_str(), s.answered, s.packets, s.lost, s.error), ("send", true, 900, 3, None));
        assert!(s.peers.is_empty() && !s.direct);
        let s = send_state(Some(SenderStats { unsupported_format: true, ..stats }), None);
        assert_eq!(s.error.map(|m| m.key), Some("error.pc_link_no_capture".to_string()));
        let s = send_state(None, error("error.pc_link_unresolved"));
        assert_eq!((s.packets, s.error.map(|m| m.key)), (0, Some("error.pc_link_unresolved".to_string())));
    }

    #[test]
    fn the_receive_state_lists_the_senders_in_slot_order() {
        let peer = |slot, name: &str, packets| PeerInfo {
            slot,
            name: name.into(),
            rate: 48_000,
            packets,
            lost: 1,
            ..PeerInfo::default()
        };
        let peers = [peer(2, "C", 30), peer(0, "A", 10), peer(1, "", 20)];
        let s = receive_state(&peers, [true, false, true, false], true, None);
        assert_eq!(s.role, "receive");
        assert!(s.direct);
        let got: Vec<(&str, u64, u64, bool)> =
            s.peers.iter().map(|p| (p.name.as_str(), p.packets, p.lost, p.playing)).collect();
        assert_eq!(got, [("A", 10, 1, true), ("", 20, 1, false), ("C", 30, 1, true)]);
        let s = receive_state(&[], [false; MAX_PEERS], false, error("error.pc_link_port_in_use"));
        assert_eq!(s.error.map(|m| m.key), Some("error.pc_link_port_in_use".to_string()));
    }

    /// Counts what it was given
    struct FakeOutput {
        pushed: Arc<AtomicUsize>,
        gone: Arc<AtomicBool>,
        closed: Arc<AtomicUsize>,
    }

    impl Output for FakeOutput {
        fn push(&mut self, bytes: &[u8]) -> bool {
            self.pushed.fetch_add(bytes.len() / 4, Ordering::Relaxed);
            true
        }
        fn gone(&self) -> bool {
            self.gone.load(Ordering::Relaxed)
        }
        fn close(self: Box<Self>) {
            self.closed.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// A stream reading it or not
    struct FakeFeed {
        reading: Arc<AtomicBool>,
        frames: Arc<AtomicUsize>,
        clears: Arc<AtomicUsize>,
    }

    impl Direct for FakeFeed {
        fn offer(&mut self, _rate: u32, pcm: &[i16]) -> bool {
            let reading = self.reading.load(Ordering::Relaxed);
            if reading {
                self.frames.fetch_add(pcm.len() / 2, Ordering::Relaxed);
            }
            reading
        }
        fn clear(&mut self) {
            self.clears.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// The handler with the run's side played by the test
    struct Fixture {
        handler: Handler,
        to_run: mpsc::Receiver<ToRun>,
        opened: mpsc::Sender<Opened>,
        reading: Arc<AtomicBool>,
        direct_frames: Arc<AtomicUsize>,
        clears: Arc<AtomicUsize>,
        pushed: [Arc<AtomicUsize>; MAX_PEERS],
        gone: [Arc<AtomicBool>; MAX_PEERS],
        closed: Arc<AtomicUsize>,
        playing: Arc<Playing>,
        pcm: Vec<i16>,
        /// Opens asked for so far
        opens: usize,
    }

    impl Fixture {
        /// Opens again at once (the switching itself under test)
        fn new() -> Fixture {
            Fixture::with_reopen(Duration::ZERO)
        }

        fn with_reopen(reopen: Duration) -> Fixture {
            let (to_run_tx, to_run) = mpsc::channel();
            let (opened, opened_rx) = mpsc::channel();
            let reading = Arc::new(AtomicBool::new(false));
            let direct_frames = Arc::new(AtomicUsize::new(0));
            let clears = Arc::new(AtomicUsize::new(0));
            let feed = FakeFeed { reading: reading.clone(), frames: direct_frames.clone(), clears: clears.clone() };
            let playing = Arc::new(Playing::default());
            Fixture {
                handler: Handler::new(Box::new(feed), to_run_tx, opened_rx, playing.clone(), reopen),
                to_run,
                opened,
                reading,
                direct_frames,
                clears,
                pushed: Default::default(),
                gone: Default::default(),
                closed: Arc::new(AtomicUsize::new(0)),
                playing,
                pcm: vec![100; 480],
                opens: 0,
            }
        }

        /// Takes the handler's asks without answering them; the opens asked
        fn unanswered(&mut self) -> usize {
            let mut n = 0;
            while let Ok(m) = self.to_run.try_recv() {
                match m {
                    ToRun::Open { .. } => n += 1,
                    ToRun::Close(out) => out.close(),
                }
            }
            self.opens += n;
            n
        }

        /// What the run would do with the handler's asks: every channel opens
        fn serve(&mut self) {
            while let Ok(m) = self.to_run.try_recv() {
                match m {
                    ToRun::Open { slot, rate } => {
                        self.opens += 1;
                        let out = FakeOutput {
                            pushed: self.pushed[slot].clone(),
                            gone: self.gone[slot].clone(),
                            closed: self.closed.clone(),
                        };
                        self.opened.send(Opened { slot, rate, output: Some(Box::new(out)) }).unwrap();
                    }
                    ToRun::Close(out) => out.close(),
                }
            }
        }

        /// A packet of each sender, then the run's turn
        fn packet(&mut self, slots: &[usize]) {
            for &slot in slots {
                self.handler.audio(slot, 48_000, &self.pcm);
            }
            self.serve();
        }

        fn pushed(&self, slot: usize) -> usize {
            self.pushed[slot].load(Ordering::Relaxed)
        }
    }

    #[test]
    fn each_sender_plays_on_its_own_output() {
        let mut f = Fixture::new();
        f.handler.joined(0, 48_000);
        f.handler.joined(1, 48_000);
        // The first packet asks for the channel, the next ones play
        f.packet(&[0, 1]);
        f.packet(&[0, 1]);
        f.packet(&[0, 1]);
        assert_eq!((f.pushed(0), f.pushed(1)), (480, 480));
        assert_eq!(f.playing.get(), [true, true, false, false]);
        assert_eq!(f.direct_frames.load(Ordering::Relaxed), 0);
        f.handler.left(1);
        f.serve();
        assert_eq!(f.closed.load(Ordering::Relaxed), 1);
        assert_eq!(f.playing.get(), [true, false, false, false]);
    }

    #[test]
    fn a_stream_takes_the_first_sender_and_gives_it_back() {
        let mut f = Fixture::new();
        f.handler.joined(0, 48_000);
        f.handler.joined(1, 48_000);
        f.packet(&[0, 1]);
        f.packet(&[0, 1]);
        // A stream's source is the link: the first sender goes to it, its
        // output closes; the second keeps playing here
        f.reading.store(true, Ordering::Relaxed);
        f.packet(&[0, 1]);
        f.packet(&[0, 1]);
        assert_eq!(f.direct_frames.load(Ordering::Relaxed), 480);
        assert_eq!(f.closed.load(Ordering::Relaxed), 1);
        assert_eq!((f.pushed(0), f.pushed(1)), (240, 720));
        assert_eq!(f.playing.get(), [true, true, false, false]);
        // The stream ends: the first sender plays here again, the feed is
        // left clean
        f.reading.store(false, Ordering::Relaxed);
        f.packet(&[0]);
        f.packet(&[0]);
        assert_eq!(f.clears.load(Ordering::Relaxed), 1);
        assert_eq!(f.pushed(0), 480);
        assert_eq!(f.direct_frames.load(Ordering::Relaxed), 480);
    }

    #[test]
    fn the_direct_sender_leaving_hands_the_stream_to_the_next() {
        let mut f = Fixture::new();
        f.reading.store(true, Ordering::Relaxed);
        f.handler.joined(0, 48_000);
        f.handler.joined(1, 48_000);
        f.packet(&[0, 1]);
        f.packet(&[0, 1]);
        assert_eq!(f.direct_frames.load(Ordering::Relaxed), 480);
        assert_eq!(f.pushed(1), 240);
        f.handler.left(0);
        assert_eq!(f.clears.load(Ordering::Relaxed), 1);
        // Slot 1 is the first now: to the stream, its output closed
        f.packet(&[1]);
        assert_eq!(f.direct_frames.load(Ordering::Relaxed), 720);
        assert_eq!(f.closed.load(Ordering::Relaxed), 1);
        assert_eq!(f.playing.get(), [false, true, false, false]);
        // A sender in a lower slot again: it takes the stream, the feed
        // starts over and slot 1 asks for its output again
        f.handler.joined(0, 48_000);
        f.packet(&[0, 1]);
        f.packet(&[0, 1]);
        assert_eq!(f.clears.load(Ordering::Relaxed), 2);
        assert_eq!(f.pushed(1), 480);
    }

    #[test]
    fn a_lost_output_opens_again_after_a_second() {
        let mut f = Fixture::with_reopen(REOPEN_EVERY);
        f.handler.joined(0, 48_000);
        f.packet(&[0]);
        f.packet(&[0]);
        assert_eq!(f.pushed(0), 240);
        f.gone[0].store(true, Ordering::Relaxed);
        f.packet(&[0]);
        assert_eq!(f.closed.load(Ordering::Relaxed), 1);
        assert!(!f.playing.get()[0]);
        // Not before a second has passed
        f.gone[0].store(false, Ordering::Relaxed);
        f.packet(&[0]);
        assert_eq!((f.opens, f.pushed(0)), (1, 240));
    }

    #[test]
    fn a_channel_for_a_sender_that_left_is_closed_at_the_next_tick() {
        let mut f = Fixture::new();
        f.handler.joined(0, 48_000);
        f.handler.audio(0, 48_000, &f.pcm.clone());
        f.handler.left(0);
        // The run answers after the sender left; no packet follows
        f.serve();
        assert_eq!(f.closed.load(Ordering::Relaxed), 0);
        f.handler.tick();
        f.serve();
        assert_eq!(f.closed.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn another_rate_opens_no_sooner_than_a_second_after_the_last_open() {
        let mut f = Fixture::with_reopen(REOPEN_EVERY);
        f.handler.joined(0, 48_000);
        f.packet(&[0]);
        f.packet(&[0]);
        f.handler.audio(0, 44_100, &f.pcm.clone());
        f.serve();
        assert_eq!((f.opens, f.closed.load(Ordering::Relaxed)), (1, 1));
        assert!(!f.playing.get()[0]);
    }

    #[test]
    fn a_sender_restarting_on_every_packet_opens_little() {
        // A hostile sender: a new session (left, joined) and the other rate
        // on every packet, while a stream reads the feed and while not
        for reading in [false, true] {
            let mut f = Fixture::with_reopen(REOPEN_EVERY);
            f.reading.store(reading, Ordering::Relaxed);
            let started = Instant::now();
            // Nothing answered: never more than one open per slot asked
            for i in 0..10_000 {
                let rate = if i % 2 == 0 { 48_000 } else { 44_100 };
                f.handler.left(0);
                f.handler.joined(0, rate);
                f.handler.audio(0, rate, &f.pcm.clone());
                f.handler.audio(1, rate, &f.pcm.clone());
                assert!(f.unanswered() <= MAX_PEERS);
            }
            assert!(f.opens <= 2, "{} opens unanswered", f.opens);
            // Answered at once: one open per slot and second at most
            f.serve();
            for i in 0..10_000 {
                let rate = if i % 2 == 0 { 48_000 } else { 44_100 };
                f.handler.left(0);
                f.handler.joined(0, rate);
                f.handler.audio(0, rate, &f.pcm.clone());
                f.serve();
            }
            let secs = started.elapsed().as_secs() as usize;
            assert!(f.opens <= 2 * (secs + 2), "{} opens in {secs} s", f.opens);
            // The stream's feed: cleared once a second at most
            let clears = f.clears.load(Ordering::Relaxed);
            assert!(clears <= secs + 2, "{clears} clears in {secs} s");
        }
    }

    #[test]
    fn serving_sees_a_stop_and_its_deadline_whatever_is_queued() {
        let (tx, rx) = mpsc::channel();
        for _ in 0..1000 {
            tx.send(ToRun::Open { slot: 0, rate: 48_000 }).unwrap();
        }
        let opened = std::cell::Cell::new(0);
        let slow = |_: u32| -> Option<Box<dyn Output>> {
            opened.set(opened.get() + 1);
            std::thread::sleep(Duration::from_millis(2));
            None
        };
        let stop = AtomicBool::new(false);
        let started = Instant::now();
        serve(&rx, None, started + Duration::from_millis(20), &stop, &slow);
        assert!(started.elapsed() < Duration::from_millis(200));
        assert!(opened.get() < 100, "{}", opened.get());
        stop.store(true, Ordering::Release);
        let before = opened.get();
        serve(&rx, None, Instant::now() + Duration::from_secs(10), &stop, &slow);
        assert_eq!(opened.get(), before);
    }

    #[test]
    fn the_state_goes_out_on_changes_and_the_counters_once_a_second() {
        let (tx, rx) = mpsc::channel();
        let mut ctx = Ctx {
            stop: Arc::new(AtomicBool::new(false)),
            report: Arc::new(Mutex::new(ipc::PcLinkState::default())),
            events: tx,
            last: None,
        };
        let peer = |packets| ipc::PcLinkPeer { name: "A".into(), packets, playing: true, ..Default::default() };
        let state = |packets, error| ipc::PcLinkState {
            role: "receive".into(),
            error,
            peers: vec![peer(packets)],
            ..ipc::PcLinkState::default()
        };
        ctx.publish(state(1, None));
        assert_eq!(rx.try_iter().count(), 1);
        // Counters only: not before a second has passed, but kept
        for n in 2..20 {
            ctx.publish(state(n, None));
        }
        assert_eq!(rx.try_iter().count(), 0);
        assert_eq!(ctx.report.lock().unwrap().peers[0].packets, 19);
        // A change of its own: at once
        ctx.publish(state(20, error("error.pc_link_socket")));
        assert_eq!(rx.try_iter().count(), 1);
        ctx.last = Some(Instant::now() - REPORT_EVERY);
        ctx.publish(state(21, error("error.pc_link_socket")));
        assert_eq!(rx.try_iter().count(), 1);
    }

    #[test]
    fn another_rate_gets_another_output() {
        let mut f = Fixture::new();
        f.handler.joined(0, 48_000);
        f.packet(&[0]);
        f.packet(&[0]);
        f.handler.audio(0, 44_100, &f.pcm.clone());
        f.serve();
        assert_eq!(f.closed.load(Ordering::Relaxed), 1);
        f.handler.audio(0, 44_100, &f.pcm.clone());
        assert_eq!(f.pushed(0), 480);
    }

    #[test]
    fn dropping_the_handler_hands_its_outputs_back() {
        let mut f = Fixture::new();
        f.reading.store(true, Ordering::Relaxed);
        f.handler.joined(0, 48_000);
        f.handler.joined(1, 48_000);
        f.packet(&[0, 1]);
        f.packet(&[0, 1]);
        let Fixture { handler, to_run, clears, .. } = f;
        drop(handler);
        assert!(matches!(to_run.try_recv(), Ok(ToRun::Close(_))));
        assert_eq!(clears.load(Ordering::Relaxed), 1);
    }
}
