//! The microphone straight into BlueCaster's own virtual cable: programs that
//! record the cable get it, and nothing is played to the cable's speaker
//! (docs/virtual-audio-driver-dev.md, "Writing to the microphone").
//!
//! The cable runs as fast as the headset's clock ([`Control`]), so no sample
//! is dropped or repeated, unlike on an output device. The driver keeps the
//! time; the thread here only hands over what has come.
//!
//! [`Cable`] is the device: audio-capture's on Windows, or an in-memory one
//! in the tests.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use audio_driver_proto::cable::offers;
use audio_driver_proto::rate::Control;
use audio_driver_proto::{MAX_WRITE, WriteHeader, Written};
use resample::Resampler;

use super::{LOG_TARGET, PcmConsumer, Shared};

/// How often the thread looks for audio: the packets of the voice codecs are
/// 7.5 and 10 ms long
#[cfg(windows)]
const EVERY: Duration = Duration::from_millis(3);
/// The cable's rate while nothing records
const DEFAULT_RATE: u32 = 48_000;
/// Frames of one write at most
const MOST: usize = (MAX_WRITE - WriteHeader::SIZE) / 4;

/// The microphone of a cable, taken by this program
pub(crate) trait Cable {
    type Error: std::fmt::Display;

    /// Records the frames, `target_us` from now at the earliest
    fn write(&mut self, sample_rate: u32, target_us: u32, frames: &[[i16; 2]]) -> Result<Written, Self::Error>;
    /// Makes the cable faster than the PC's clock, in parts per billion
    fn set_rate(&self, ppb: i32) -> Result<(), Self::Error>;
}

#[cfg(windows)]
impl Cable for audio_capture::CableMicrophone {
    type Error = audio_capture::CaptureError;

    fn write(&mut self, sample_rate: u32, target_us: u32, frames: &[[i16; 2]]) -> Result<Written, Self::Error> {
        audio_capture::CableMicrophone::write(self, sample_rate, target_us, frames)
    }

    fn set_rate(&self, ppb: i32) -> Result<(), Self::Error> {
        audio_capture::CableMicrophone::set_rate(self, ppb)
    }
}

/// From the queue to a [`Cable`]
pub(crate) struct CableFeeder {
    /// Of the queue
    rate: u32,
    target_us: u32,
    /// Of the cable: that of the program which records
    to: u32,
    /// None while the two are the same
    resampler: Option<Resampler>,
    control: Control,
    corrects: bool,
    start: Instant,
    /// The driver's restarts before the first audio: the time until then is
    /// none that anybody missed
    first: Option<u32>,
    mono: Vec<i16>,
    input: Vec<f32>,
    output: Vec<f32>,
    frames: Vec<[i16; 2]>,
}

impl CableFeeder {
    /// `rate`: of the queue; `target_us`: how much audio waits in the cable
    pub fn new(rate: u32, target_us: u32) -> CableFeeder {
        // 20 ms, and never more than one write takes at the highest rate
        let block = (rate as usize / 50).max(1);
        CableFeeder {
            rate,
            target_us,
            to: 0,
            resampler: None,
            control: Control::new(target_us),
            corrects: true,
            start: Instant::now(),
            first: None,
            mono: vec![0; block],
            input: Vec::with_capacity(block),
            output: Vec::with_capacity(MOST),
            frames: Vec::with_capacity(MOST),
        }
    }

    /// Takes the cable: nothing is recorded yet. Once, before the audio
    pub fn begin<C: Cable>(&mut self, cable: &mut C) -> Result<(), C::Error> {
        let told = cable.write(DEFAULT_RATE, self.target_us, &[])?;
        self.follow(told.recording);
        Ok(())
    }

    /// The program that records wants this rate (0: none does)
    fn follow(&mut self, recording: u32) {
        let to = match recording {
            rate if offers(rate) => rate,
            _ if self.to != 0 => return,
            _ => DEFAULT_RATE,
        };
        if to != self.to {
            self.to = to;
            self.resampler = (to != self.rate).then(|| Resampler::new(self.rate, to, 1, self.mono.len()));
            tracing::debug!(target: LOG_TARGET, "voice link: the cable's microphone runs at {to} Hz");
        }
    }

    /// Hands over everything that is queued. Does not wait for audio. The
    /// buffers here keep their size; the device allocates for each write.
    pub fn step<C: Cable>(&mut self, cable: &mut C, queue: &mut PcmConsumer) -> Result<(), C::Error> {
        loop {
            let n = queue.pop(&mut self.mono);
            if n == 0 {
                return Ok(());
            }
            self.write(cable, n, &queue.shared)?;
        }
    }

    /// Hands over the first `n` samples of `mono`
    fn write<C: Cable>(&mut self, cable: &mut C, n: usize, shared: &Shared) -> Result<(), C::Error> {
        self.frames.clear();
        if let Some(resampler) = &mut self.resampler {
            self.input.clear();
            self.input.extend(self.mono[..n].iter().map(|&s| f32::from(s) / 32768.0));
            self.output.clear();
            resampler.process(&self.input, &mut self.output);
            self.frames.extend(self.output.iter().map(|&s| [(s * 32768.0).round() as i16; 2]));
        } else {
            self.frames.extend(self.mono[..n].iter().map(|&s| [s; 2]));
        }
        let mut told = Written::default();
        for (i, part) in self.frames.chunks(MOST).enumerate() {
            let answer = cable.write(self.to, self.target_us, part)?;
            // How much waited before all of this
            told = if i == 0 { answer } else { Written { fill: told.fill, ..answer } };
        }
        if self.frames.is_empty() {
            // The resampler kept it all back
            return Ok(());
        }
        shared.frames_written.fetch_add(n as u64, Ordering::Relaxed);
        let first = *self.first.get_or_insert(told.restarts);
        shared.underruns.store(u64::from(told.restarts.saturating_sub(first)), Ordering::Relaxed);
        shared.dropped.store(told.skipped * u64::from(self.rate) / u64::from(self.to), Ordering::Relaxed);
        // Counted just after a packet, and the control keeps the target there.
        // A start leaves one packet more
        self.correct(cable, told.fill.saturating_add_unsigned(self.frames.len() as u32), shared);
        self.follow(told.recording);
        Ok(())
    }

    /// `fill`: frames that wait in the cable
    fn correct<C: Cable>(&mut self, cable: &C, fill: i32, shared: &Shared) {
        let fill_us = u64::from(fill.max(0).cast_unsigned()) * 1_000_000 / u64::from(self.to);
        let now = self.start.elapsed().as_micros() as u64;
        let Some(ppb) = self.control.observe(now, u32::try_from(fill_us).unwrap_or(u32::MAX)) else { return };
        if !self.corrects {
            return;
        }
        // The control is made for a buffer that the cable fills; this one it
        // empties
        if let Err(e) = cable.set_rate(-ppb) {
            tracing::warn!(target: LOG_TARGET, "voice link: the cable's clock stays as it is: {e}");
            self.corrects = false;
            return;
        }
        shared.ratio_ppm.store(-ppb / 1000, Ordering::Relaxed);
    }
}

/// The thread that feeds the cable whose speaker is the output device
/// `device_id`, once it said over `ready` that it has the microphone
#[cfg(windows)]
pub(super) fn thread(
    mut cable: audio_capture::CableMicrophone,
    rate: u32,
    prefill: usize,
    mut queue: PcmConsumer,
    ready: &std::sync::mpsc::SyncSender<Result<(), super::RenderError>>,
    shared: &Shared,
) {
    let target_us = (prefill as u64 * 1_000_000 / u64::from(rate)) as u32;
    let mut feeder = CableFeeder::new(rate, target_us);
    if let Err(e) = feeder.begin(&mut cable) {
        let _ = ready.send(Err(super::RenderError::Cable(e.to_string())));
        return;
    }
    if ready.send(Ok(())).is_err() {
        return; // `open` gave up waiting
    }
    let _mmcss = win_sys::mmcss::MmcssGuard::register(win_sys::mmcss::MmcssTask::Audio).ok();
    tracing::info!(target: LOG_TARGET,
        "voice link: the microphone goes straight into BlueCaster's cable, {rate} Hz, {} ms ahead",
        target_us / 1000
    );
    let mut summary = super::Summary::default();
    let mut next_summary = Instant::now() + crate::SUMMARY_INTERVAL;
    let error = loop {
        if shared.stop.load(Ordering::Acquire) {
            break None;
        }
        if cable.wanted_back() {
            break Some("Windows stops or updates the cable".to_string());
        }
        if let Err(e) = feeder.step(&mut cable, &mut queue) {
            break Some(e.to_string());
        }
        if Instant::now() >= next_summary {
            next_summary += crate::SUMMARY_INTERVAL;
            summary.log(shared);
            tracing::debug!(target: LOG_TARGET,
                "voice link: the cable runs {:+} ppm against the PC's clock",
                shared.ratio_ppm.load(Ordering::Relaxed)
            );
        }
        std::thread::sleep(EVERY);
    };
    // Closed before anybody hears that it ended: Windows may be waiting
    drop(cable);
    match error {
        None => tracing::info!(target: LOG_TARGET, "voice link: the microphone left the cable"),
        Some(e) => {
            tracing::warn!(target: LOG_TARGET, "voice link: the microphone left the cable: {e}");
            let _ = shared.end_error.set(e);
            shared.ended.store(true, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;
    use crate::render::pcm_channel;

    /// Rate, target and frames
    type Write = (u32, u32, Vec<[i16; 2]>);

    /// A cable that takes everything and says what it is told to
    #[derive(Default)]
    struct Fake {
        writes: RefCell<Vec<Write>>,
        answer: Cell<Written>,
        rates: RefCell<Vec<i32>>,
        gone: Cell<bool>,
    }

    impl Cable for Fake {
        type Error = &'static str;

        fn write(&mut self, sample_rate: u32, target_us: u32, frames: &[[i16; 2]]) -> Result<Written, &'static str> {
            if self.gone.get() {
                return Err("gone");
            }
            self.writes.borrow_mut().push((sample_rate, target_us, frames.to_vec()));
            Ok(self.answer.get())
        }

        fn set_rate(&self, ppb: i32) -> Result<(), &'static str> {
            self.rates.borrow_mut().push(ppb);
            Ok(())
        }
    }

    impl Fake {
        fn frames(&self, rate: u32) -> Vec<[i16; 2]> {
            self.writes.borrow().iter().filter(|w| w.0 == rate).flat_map(|w| w.2.clone()).collect()
        }
    }

    #[test]
    fn the_microphone_follows_the_recording_programs_rate() {
        let (mut producer, mut queue) = pcm_channel(16_000);
        let mut cable = Fake::default();
        let mut feeder = CableFeeder::new(16_000, 40_000);
        feeder.begin(&mut cable).unwrap();
        assert_eq!(cable.writes.borrow()[..], [(48_000, 40_000, vec![])]);
        // A constant: the same in every rate, once the filter has filled
        producer.push(&[8_000; 1600]);
        feeder.step(&mut cable, &mut queue).unwrap();
        let frames = cable.frames(48_000);
        assert!((4_600..=4_800).contains(&frames.len()), "{}", frames.len());
        assert!(frames[1_000..].iter().all(|f| f[0] == f[1] && (7_990..=8_010).contains(&f[0])));

        cable.answer.set(Written { recording: 44_100, ..Written::default() });
        producer.push(&[8_000; 160]);
        feeder.step(&mut cable, &mut queue).unwrap();
        // From the next write on. When nobody records any more, it stays
        cable.answer.set(Written::default());
        producer.push(&[8_000; 1600]);
        feeder.step(&mut cable, &mut queue).unwrap();
        assert!((4_200..=4_600).contains(&cable.frames(44_100).len()));
        assert_eq!(queue.queued(), 0);
        // A rate the cable does not have is none to follow
        cable.answer.set(Written { recording: 8_000, ..Written::default() });
        producer.push(&[8_000; 160]);
        feeder.step(&mut cable, &mut queue).unwrap();
        assert_eq!(feeder.to, 44_100);
    }

    #[test]
    fn the_same_rate_passes_unchanged() {
        let (mut producer, mut queue) = pcm_channel(48_000);
        let mut cable = Fake::default();
        let mut feeder = CableFeeder::new(48_000, 40_000);
        feeder.begin(&mut cable).unwrap();
        let sound: Vec<i16> = (0..10_000).map(|n| (n * 37) as i16).collect();
        producer.push(&sound);
        feeder.step(&mut cable, &mut queue).unwrap();
        assert_eq!(cable.frames(48_000), sound.iter().map(|&s| [s; 2]).collect::<Vec<_>>());
        assert!(cable.writes.borrow().iter().all(|w| w.2.len() <= MOST));
        assert_eq!(queue.stats().frames_written, 10_000);
    }

    #[test]
    fn the_drivers_counters_become_the_renders() {
        let (mut producer, mut queue) = pcm_channel(16_000);
        let mut cable = Fake::default();
        let mut feeder = CableFeeder::new(16_000, 40_000);
        feeder.begin(&mut cable).unwrap();
        let mut told = |restarts, skipped| {
            cable.answer.set(Written { restarts, skipped, ..Written::default() });
            producer.push(&[1; 160]);
            feeder.step(&mut cable, &mut queue).unwrap();
            let s = queue.stats();
            (s.underruns, s.dropped)
        };
        // The headset took a while before its first packet
        assert_eq!(told(1, 0), (0, 0));
        assert_eq!(told(3, 480), (2, 160));
        cable.gone.set(true);
        producer.push(&[1; 160]);
        assert_eq!(feeder.step(&mut cable, &mut queue), Err("gone"));
    }

    #[test]
    fn a_cable_that_fills_up_runs_faster() {
        let rate = |fill| {
            let shared = Shared::default();
            let cable = Fake::default();
            let mut feeder = CableFeeder::new(16_000, 40_000);
            feeder.to = 48_000;
            // As if started 1.1 s ago
            feeder.correct(&cable, fill, &shared);
            feeder.start -= Duration::from_millis(1100);
            feeder.correct(&cable, fill, &shared);
            let rate = cable.rates.borrow()[0];
            assert_eq!(shared.ratio_ppm.load(Ordering::Relaxed), rate / 1000);
            rate
        };
        assert!(rate(2_880) > 500_000);
        assert!(rate(960) < -500_000);
        assert_eq!(rate(1_920), 0);
        // Too late is as good as empty
        assert_eq!(rate(-4_800), rate(0));
    }
}
