//! PC audio link end to end in one process, without audio devices or
//! Bluetooth: the test tone through a lan-audio sender over 127.0.0.1 to the
//! receive side, which hands the first sender's audio to a stream's source
//! (`Source::PcLink`) since one reads it.

use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use audio_capture::{Capture, CaptureOptions, Format, SampleFormat, Sink, Source};
use bluecaster_core::pc_link::{Config, PcLink};

/// Left channel samples of what the stream's source delivers, and whether
/// each 10 ms block was audio
#[derive(Default)]
struct Got {
    left: Vec<f32>,
    blocks: Vec<bool>,
}

struct TestSink(Arc<Mutex<Got>>);

impl Sink for TestSink {
    fn audio(&mut self, data: &[u8], frames: usize, format: Format) {
        assert_eq!(format.sample_format, SampleFormat::F32);
        let mut g = self.0.lock().unwrap();
        let ch = usize::from(format.channels);
        for f in data.as_chunks::<4>().0.chunks(ch).take(frames) {
            g.left.push(f32::from_le_bytes(f[0]));
        }
        g.blocks.push(true);
    }

    fn silence(&mut self, frames: usize, _format: Format) {
        let mut g = self.0.lock().unwrap();
        g.left.extend(std::iter::repeat_n(0.0, frames));
        g.blocks.push(false);
    }
}

/// Goertzel power of `hz` in `xs`, relative to the signal's power
fn tone_share(xs: &[f32], rate: f64, hz: f64) -> f64 {
    let w = std::f64::consts::TAU * hz / rate;
    let (mut s1, mut s2) = (0.0f64, 0.0f64);
    for &x in xs {
        let s = f64::from(x) + 2.0 * w.cos() * s1 - s2;
        s2 = s1;
        s1 = s;
    }
    let bin = s1 * s1 + s2 * s2 - 2.0 * w.cos() * s1 * s2;
    let total: f64 = xs.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
    // A pure tone's bin is N²/4 · A², its power N · A²/2
    bin * 2.0 / (xs.len() as f64 * total.max(1e-12))
}

#[test]
fn the_test_tone_arrives_in_the_stream() {
    let (tx, _rx) = mpsc::channel();
    let link = PcLink::default();
    // Paired by the command line's test pairing
    let key = [0x5A; 32];
    let (me, pairings) = bluecaster_core::pc_link::test_receive(key);
    link.force(Config::Receive { port: 0, me, pairings }, &tx);
    let until = Instant::now() + Duration::from_secs(5);
    let port = loop {
        if let Some(p) = link.local_port() {
            break p;
        }
        assert!(Instant::now() < until, "the receive side did not bind");
        std::thread::sleep(Duration::from_millis(10));
    };

    // The stream's source first: the link's audio goes to it, not to an output
    let got = Arc::new(Mutex::new(Got::default()));
    let options = CaptureOptions { preferred_rate: Some(48_000), ..CaptureOptions::default() };
    let stream = Capture::open(&Source::PcLink, &options).unwrap().start(Box::new(TestSink(got.clone()))).unwrap();

    // The sending PC: the test tone into a lan-audio sender
    let target = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (mut me, pairing) = bluecaster_core::pc_link::test_send(key);
    me.name = "Test PC".into();
    let config = lan_audio::SenderConfig { target, me, pairing, want_mic: false };
    let (sender, sink) = lan_audio::Sender::start(config, None).unwrap();
    let tone = Capture::open(&Source::TestTone, &options).unwrap().start(Box::new(sink)).unwrap();

    // Primed within a second, then 2 s of audio
    let until = Instant::now() + Duration::from_secs(3);
    let start = loop {
        if let Some(i) = got.lock().unwrap().blocks.iter().position(|&b| b) {
            break i;
        }
        assert!(Instant::now() < until, "no audio arrived");
        std::thread::sleep(Duration::from_millis(20));
    };
    std::thread::sleep(Duration::from_millis(2300));
    let state = link.status().expect("the link runs");
    drop(tone);
    drop(stream);
    let stats = sender.stats();
    drop(sender);

    let g = got.lock().unwrap();
    // 2 s after priming (10 ms blocks of 480 frames): every block audio
    let blocks = &g.blocks[start..start + 200];
    let gaps = blocks.iter().filter(|&&b| !b).count();
    assert_eq!(gaps, 0, "silent blocks after the start");
    let left = &g.left[start * 480..(start + 200) * 480];
    let share = tone_share(left, 48_000.0, audio_capture::TEST_TONE_LEFT_HZ);
    assert!(share > 0.9, "1 kHz holds {share} of the power");
    let peak = left.iter().fold(0f32, |m, x| m.max(x.abs()));
    assert!((f64::from(peak) - audio_capture::TEST_TONE_AMPLITUDE).abs() < 0.05, "peak {peak}");

    assert!(state.direct, "{state:?}");
    assert_eq!(state.peers.len(), 1, "{state:?}");
    assert!(state.peers[0].playing);
    assert_eq!(state.peers[0].name, "Test PC");
    assert!(stats.packets > 400 && stats.send_errors == 0, "{stats:?}");
    link.stop();
    assert!(link.status().is_none());
}
