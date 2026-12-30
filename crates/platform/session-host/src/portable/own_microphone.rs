//! What plays to BlueCaster's own microphone, on which applications record
//! the headphones' ([`audio_devices::OwnMicrophone`]), and whether one does.
//!
//! The headphones' voice comes in bursts and by the headphones' clock, the
//! microphone asks for it in packets and by its own. So the voice waits in a
//! queue: silence until the prefill is there and after a gap, and a speed that
//! follows the queue's level.

use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use audio_devices::{OWN_MICROPHONE, OWN_MICROPHONE_RATE, OwnMicrophone, Played};
use audio_render::{PcmConsumer, PcmProducer, RenderStats, pcm_channel};
use resample::Varispeed;

/// How often a microphone that went away with PipeWire is asked for again
const AGAIN: Duration = Duration::from_secs(1);

/// `device_id` is BlueCaster's own microphone
pub(crate) fn is_own(device_id: &str) -> bool {
    device_id == OWN_MICROPHONE
}

/// The voice of a pair of headphones, playing to the own microphone
pub(crate) struct Voice {
    producer: Option<PcmProducer>,
    counters: Arc<Counters>,
    // Its drop waits for nothing: the microphone goes on without the voice
    played: Played,
}

impl Voice {
    /// For mono PCM at `rate` Hz, `prefill_ms` of which wait before it plays
    pub(crate) fn open(rate: u32, prefill_ms: u32) -> Result<Voice, String> {
        let microphone = OwnMicrophone::hold().map_err(|e| e.to_string())?;
        let rate = rate.max(1);
        let prefill = (rate as usize * prefill_ms as usize / 1000).max(1);
        // Room for the prefill and generous jitter on top
        let (producer, consumer) = pcm_channel((prefill * 4).max(rate as usize / 4));
        let counters = Arc::new(Counters::default());
        let mut feed = Feed::new(rate, prefill, consumer, counters.clone());
        let played = microphone.play(move |samples| feed.fill(samples));
        tracing::info!("voice link: playing to the own microphone, {rate} Hz, prefill {prefill_ms} ms");
        Ok(Voice { producer: Some(producer), counters, played })
    }

    /// The queue's end for the voice, once
    pub(crate) fn producer(&mut self) -> Option<PcmProducer> {
        self.producer.take()
    }

    pub(crate) fn ended(&self) -> Option<String> {
        self.played.microphone().ended().then(|| "PipeWire stopped".to_owned())
    }

    pub(crate) fn stats(&self) -> RenderStats {
        let c = &self.counters;
        let get = |n: &AtomicU64| n.load(Ordering::Relaxed);
        RenderStats {
            frames_written: get(&c.frames_written),
            silence_frames: get(&c.silence_frames),
            underruns: get(&c.underruns),
            overflow: get(&c.overflow),
            dropped: get(&c.dropped),
            duplicated: 0,
            queued: get(&c.queued),
            ratio_ppm: c.speed_ppm.load(Ordering::Relaxed),
        }
    }
}

/// [`RenderStats`], counted on the real-time thread
#[derive(Default)]
struct Counters {
    frames_written: AtomicU64,
    silence_frames: AtomicU64,
    underruns: AtomicU64,
    overflow: AtomicU64,
    dropped: AtomicU64,
    queued: AtomicU64,
    speed_ppm: AtomicI32,
}

/// The length of the blocks in which the voice is read
const BLOCK_MS: usize = 5;
/// The time over which the lowest level of the queue is taken
const WINDOW_MS: usize = 200;
/// Most that the speed changes: 9 cents, which nobody hears in a voice
const MAX_SPEED: f64 = 0.005;
/// An error of the level is taken up in about this many seconds
const TAKE_UP_S: f64 = 2.0;
/// How much of the way to a new speed one window goes: packets that come at
/// other times than they are read move the level by a few milliseconds
const SMOOTH: f64 = 0.3;
/// More than this above the prefill is too late to take up by speed: PipeWire
/// did not ask for a while
const TOO_MUCH_MS: usize = 60;

/// How much faster than it comes the voice plays, so that the queue keeps its
/// level: PipeWire asks by the clock of the device that the application
/// records with, the headphones send by their own.
struct Speed {
    rate: usize,
    target: usize,
    /// Samples read in this window, and the lowest level in it. Just before
    /// the next packet comes, the level is lowest: what is left then is what
    /// a late one may take.
    read: usize,
    lowest: usize,
    now: f64,
}

impl Speed {
    fn new(rate: u32, target: usize) -> Speed {
        Speed { rate: rate as usize, target, read: 0, lowest: usize::MAX, now: 1.0 }
    }

    /// Before `n` of the `level` samples are read. Some: the lowest level is
    /// this much above the target, too much for the speed alone.
    fn observe(&mut self, level: usize, n: usize) -> Option<usize> {
        self.lowest = self.lowest.min(level);
        self.read += n;
        if self.read * 1000 < self.rate * WINDOW_MS {
            return None;
        }
        let above = (self.lowest as f64 - self.target as f64) / self.rate as f64;
        (self.read, self.lowest) = (0, usize::MAX);
        let speed = 1.0 + (above / TAKE_UP_S).clamp(-MAX_SPEED, MAX_SPEED);
        self.now += (speed - self.now) * SMOOTH;
        let above = (above * self.rate as f64) as usize;
        (above * 1000 > self.rate * TOO_MUCH_MS).then_some(above)
    }

    /// The queue starts again. The speed stays: the clocks are the same.
    fn restart(&mut self) {
        (self.read, self.lowest) = (0, usize::MAX);
    }
}

/// Reads the voice in blocks and gives it to the microphone at its rate, a
/// little faster or slower as the queue fills or empties. Nothing is dropped
/// or repeated for that: each time would be a click. Once made it neither
/// blocks nor allocates.
struct Feed {
    voice: PcmConsumer,
    prefill: usize,
    /// The voice plays; before, and after a gap, the prefill has to come
    playing: bool,
    speed: Speed,
    block: Vec<i16>,
    input: Vec<f32>,
    resampler: Varispeed,
    /// The block at the microphone's rate and the next sample of it to play
    ready: Vec<f32>,
    at: usize,
    counters: Arc<Counters>,
}

impl Feed {
    fn new(rate: u32, prefill: usize, voice: PcmConsumer, counters: Arc<Counters>) -> Feed {
        let block = (rate as usize * BLOCK_MS / 1000).max(1);
        let prefill = prefill.max(block);
        // Slower: longer, and the resampler rounds either way
        let most = OWN_MICROPHONE_RATE as usize * BLOCK_MS / 1000 * 11 / 10 + 2;
        Feed {
            voice,
            prefill,
            playing: false,
            speed: Speed::new(rate, prefill),
            block: vec![0; block],
            input: Vec::with_capacity(block),
            resampler: Varispeed::new(rate, OWN_MICROPHONE_RATE, block),
            ready: Vec::with_capacity(most),
            at: 0,
            counters,
        }
    }

    fn fill(&mut self, samples: &mut [f32]) {
        for sample in samples {
            // The first block can be shorter than the filter's reach and
            // give nothing yet
            while self.at == self.ready.len() {
                self.next_block();
            }
            *sample = self.ready[self.at];
            self.at += 1;
        }
    }

    fn next_block(&mut self) {
        self.input.clear();
        let level = self.voice.queued();
        let len = self.block.len();
        if !self.playing && level >= self.prefill {
            self.playing = true;
            self.speed.restart();
            // More than the prefill came at once: only the newest is played
            self.skip(level - self.prefill);
            self.read();
            fade(&mut self.input, false);
        } else if self.playing {
            let too_much = self.speed.observe(level, len);
            self.read();
            if let Some(n) = too_much {
                // From the old place in the voice to the new one
                let mut old = [0.0; 48_000 * BLOCK_MS / 1000];
                let old = &mut old[..self.input.len()];
                old.copy_from_slice(&self.input);
                self.skip(n);
                self.input.clear();
                self.read();
                fade(&mut self.input, false);
                fade(old, true);
                self.input.iter_mut().zip(old).for_each(|(new, old)| *new += *old);
            }
            if self.input.len() < len {
                self.playing = false;
                fade(&mut self.input, true);
                self.counters.underruns.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.counters.frames_written.fetch_add(self.input.len() as u64, Ordering::Relaxed);
        self.counters.silence_frames.fetch_add((len - self.input.len()) as u64, Ordering::Relaxed);
        self.input.resize(len, 0.0);
        self.counters.overflow.store(self.voice.stats().overflow, Ordering::Relaxed);
        self.counters.queued.store(self.voice.queued() as u64, Ordering::Relaxed);
        self.counters.speed_ppm.store(((self.speed.now - 1.0) * 1e6).round() as i32, Ordering::Relaxed);
        self.ready.clear();
        self.at = 0;
        self.resampler.process(&self.input, self.speed.now, &mut self.ready);
    }

    /// The next block of the voice, or what is there of it
    fn read(&mut self) {
        let n = self.voice.pop(&mut self.block);
        self.input.extend(self.block[..n].iter().map(|&s| f32::from(s) / 32_768.0));
    }

    fn skip(&mut self, mut n: usize) {
        while n > 0 {
            let most = n.min(self.block.len());
            let skipped = self.voice.pop(&mut self.block[..most]);
            if skipped == 0 {
                return;
            }
            n -= skipped;
            self.counters.dropped.fetch_add(skipped as u64, Ordering::Relaxed);
        }
    }
}

/// From silence to the full level, or the other way round
fn fade(samples: &mut [f32], out: bool) {
    let len = samples.len() as f32;
    for (n, s) in samples.iter_mut().enumerate() {
        let up = (n as f32 + 0.5) / len;
        *s *= if out { 1.0 - up } else { up };
    }
}

/// Whether an application records from the own microphone, which is there
/// for as long as this is: an application can only record from a device that
/// exists.
pub(crate) struct Recorded(Mutex<Held>);

struct Held {
    microphone: Option<OwnMicrophone>,
    tried: Instant,
}

impl Recorded {
    pub(crate) fn new() -> Recorded {
        Recorded(Mutex::new(Held { microphone: hold(), tried: Instant::now() }))
    }

    pub(crate) fn active(&self) -> bool {
        let mut held = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if held.microphone.as_ref().is_none_or(OwnMicrophone::ended) && held.tried.elapsed() >= AGAIN {
            held.microphone = hold();
            held.tried = Instant::now();
        }
        held.microphone.as_ref().is_some_and(OwnMicrophone::recorded)
    }
}

/// None without PipeWire, which may come back
fn hold() -> Option<OwnMicrophone> {
    let held = OwnMicrophone::hold();
    if let Err(e) = &held {
        tracing::debug!("voice link: the own microphone is not there: {e}");
    }
    held.ok()
}

// With PipeWire: tests/pipewire.rs
#[cfg(test)]
mod tests {
    use super::*;

    const PREFILL_MS: usize = 40;

    fn feed(rate: u32) -> (PcmProducer, Feed, Arc<Counters>) {
        let prefill = rate as usize * PREFILL_MS / 1000;
        let (producer, consumer) = pcm_channel(rate as usize / 4);
        let counters = Arc::new(Counters::default());
        (producer, Feed::new(rate, prefill, consumer, counters.clone()), counters)
    }

    const TONE_HZ: f64 = 500.0;

    /// The headphones' packets of 7.5 ms with a tone, by a clock that is
    /// `ppm` fast, and the microphone's of 512 frames. For `pause`, a time in
    /// seconds and a length, nobody asks. What the microphone took.
    fn run(rate: u32, seconds: usize, ppm: f64, pause: Option<(f64, f64)>) -> (Vec<f32>, Arc<Counters>, Feed) {
        let (mut producer, mut feed, counters) = feed(rate);
        let packet = rate as usize * 75 / 10_000;
        let (mut heard, mut sent, mut paused) = (Vec::new(), 0usize, 0.0);
        let mut samples = [9.0f32; 512];
        while heard.len() < seconds * OWN_MICROPHONE_RATE as usize {
            let taken = heard.len() as f64 / f64::from(OWN_MICROPHONE_RATE);
            if let Some((_, length)) = pause.filter(|(at, _)| paused == 0.0 && taken >= *at) {
                paused = length;
            }
            while sent as f64 / f64::from(rate) <= (taken + paused) * (1.0 + ppm * 1e-6) {
                let at = |n| (std::f64::consts::TAU * TONE_HZ * n as f64 / f64::from(rate)).sin();
                let tone: Vec<i16> = (sent..sent + packet).map(|n| (at(n) * 8192.0) as i16).collect();
                assert_eq!(producer.push(&tone), packet);
                sent += packet;
            }
            feed.fill(&mut samples);
            heard.extend_from_slice(&samples);
        }
        (heard, counters, feed)
    }

    /// The most a tone of this pitch and level bends from sample to sample; a
    /// click bends more. A sample repeated at 16 kHz: 50 times that.
    const BEND: f32 = 0.25 * 0.0043 * 1.1;

    #[track_caller]
    fn no_click(heard: &[f32]) {
        for (n, w) in heard.windows(3).enumerate() {
            let bend = (w[0] - 2.0 * w[1] + w[2]).abs();
            assert!(bend < BEND, "a click at {} ms: {bend}", n / 48);
        }
    }

    #[test]
    fn the_voice_plays_after_the_prefill_without_gaps() {
        for rate in [8_000, 16_000, 32_000, 48_000] {
            let (heard, counters, _) = run(rate, 2, 0.0, None);
            let first = heard.iter().position(|s| s.abs() > 0.1).unwrap();
            let ms = first * 1000 / OWN_MICROPHONE_RATE as usize;
            assert!((PREFILL_MS - 15..PREFILL_MS + 15).contains(&ms), "{rate} Hz: after {ms} ms");
            no_click(&heard[first + 480..]);
            assert_eq!(counters.underruns.load(Ordering::Relaxed), 0, "{rate} Hz");
            assert_eq!(counters.overflow.load(Ordering::Relaxed), 0, "{rate} Hz");
            assert!(counters.dropped.load(Ordering::Relaxed) <= u64::from(rate) / 100, "{rate} Hz");
        }
    }

    /// Two clocks 300 ppm apart are 18 ms apart after a minute
    #[test]
    fn another_clock_is_followed_without_a_click() {
        for ppm in [300.0, -300.0] {
            let (heard, counters, feed) = run(16_000, 60, ppm, None);
            no_click(&heard[4800..]);
            assert_eq!(counters.underruns.load(Ordering::Relaxed), 0, "{ppm}");
            let level = feed.voice.queued() / 16;
            assert!((PREFILL_MS - 12..PREFILL_MS + 20).contains(&level), "{ppm}: {level} ms");
        }
    }

    /// PipeWire leaves out a packet now and then when the computer is busy:
    /// the voice that came meanwhile is taken up in a few seconds
    #[test]
    fn a_packet_nobody_asked_for_is_taken_up_without_a_click() {
        let (heard, counters, feed) = run(16_000, 10, 0.0, Some((2.0, 0.011)));
        no_click(&heard[4800..]);
        assert!(counters.dropped.load(Ordering::Relaxed) <= 160);
        assert!(feed.voice.queued() / 16 < PREFILL_MS + 15, "{} ms", feed.voice.queued() / 16);
    }

    #[test]
    fn a_long_pause_is_cut_once_from_one_place_to_the_other() {
        let (heard, counters, feed) = run(16_000, 6, 0.0, Some((2.0, 0.1)));
        // What is left out is what came in the pause
        let dropped = counters.dropped.load(Ordering::Relaxed) / 16;
        assert!((85..125).contains(&dropped), "{dropped} ms");
        assert!(feed.voice.queued() / 16 < PREFILL_MS + 20);
        // Faded within a block: far from the jump of a hard cut
        let bend = heard[4800..].windows(3).map(|w| (w[0] - 2.0 * w[1] + w[2]).abs()).fold(0.0, f32::max);
        assert!(bend < 0.01, "{bend}");
        assert_eq!(counters.underruns.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_voice_that_stops_leaves_silence() {
        let (mut producer, mut feed, counters) = feed(16_000);
        producer.push(&[8192; 1600]);
        let mut samples = vec![9.0f32; OWN_MICROPHONE_RATE as usize];
        feed.fill(&mut samples);
        assert!(samples[samples.len() / 2..].iter().all(|&s| s == 0.0));
        assert_eq!(counters.underruns.load(Ordering::Relaxed), 1);
        assert_eq!(counters.queued.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn the_processing_changes_what_is_heard() {
        let (mut producer, mut feed, _) = feed(48_000);
        producer.set_processing(Box::new(|pcm| pcm.iter_mut().for_each(|s| *s /= 2)));
        producer.push(&[8192; 9600]);
        // Of what is older than the prefill, nothing is played
        let mut samples = vec![0.0f32; 1200];
        feed.fill(&mut samples);
        assert!(samples[480..].iter().all(|&s| (s - 0.125).abs() < 1e-4));
    }

    #[test]
    fn only_the_own_microphone_is_the_own_one() {
        assert!(is_own(OWN_MICROPHONE) && !is_own("") && !is_own("a-device"));
    }
}
