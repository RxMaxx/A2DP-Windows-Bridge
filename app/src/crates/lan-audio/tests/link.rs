//! Sender to receiver over 127.0.0.1: a known ramp arrives in order and
//! intact, the sender sees the reports, the receiver the name, and the peer
//! leaves after the sender stops.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use audio_capture::{Format, SampleFormat, Sink};
use lan_audio::{PeerHandler, Receiver, Sender, SenderConfig};

#[derive(Debug, Default)]
struct Collected {
    joined: Vec<(usize, u32)>,
    left: Vec<usize>,
    /// Each packet's frames, as they arrived
    packets: Vec<Vec<[i16; 2]>>,
}

struct Collector(Arc<Mutex<Collected>>);

impl PeerHandler for Collector {
    fn joined(&mut self, slot: usize, rate: u32) {
        self.0.lock().unwrap().joined.push((slot, rate));
    }
    fn audio(&mut self, slot: usize, rate: u32, pcm: &[i16]) {
        assert_eq!((slot, rate), (0, 48_000));
        self.0.lock().unwrap().packets.push(pcm.as_chunks::<2>().0.to_vec());
    }
    fn left(&mut self, slot: usize) {
        self.0.lock().unwrap().left.push(slot);
    }
}

fn wait_for(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        if done() {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    done()
}

#[test]
fn ramp_arrives_in_order() {
    let collected = Arc::new(Mutex::new(Collected::default()));
    let receiver = Receiver::start(0, Box::new(Collector(collected.clone()))).unwrap();
    let target = SocketAddr::from(([127, 0, 0, 1], receiver.local_port()));
    let (sender, mut sink) = Sender::start(SenderConfig { target, name: "Test PC".into() }).unwrap();

    // A ramp in 10 ms blocks at about real time until told to stop: left =
    // frame number, right = its complement (both wrapping)
    let stop = Arc::new(AtomicBool::new(false));
    let feeder = {
        let stop = stop.clone();
        thread::spawn(move || {
            let format = Format { sample_rate: 48_000, channels: 2, sample_format: SampleFormat::I16 };
            let mut n: u16 = 0;
            let mut block = Vec::with_capacity(480 * 4);
            while !stop.load(Ordering::Relaxed) {
                block.clear();
                for _ in 0..480 {
                    block.extend_from_slice(&(n as i16).to_le_bytes());
                    block.extend_from_slice(&(!n as i16).to_le_bytes());
                    n = n.wrapping_add(1);
                }
                sink.audio(&block, 480, format);
                thread::sleep(Duration::from_millis(10));
            }
        })
    };

    assert!(wait_for(Duration::from_secs(4), || sender.stats().answered), "no report: {:?}", sender.stats());
    assert!(
        wait_for(Duration::from_secs(3), || receiver.peers().iter().any(|p| p.name == "Test PC")),
        "no name: {:?}",
        receiver.peers()
    );
    let stats = sender.stats();
    assert!(stats.packets > 0, "{stats:?}");
    assert_eq!((stats.send_errors, stats.unsupported_format), (0, false));
    assert!(collected.lock().unwrap().left.is_empty());

    // The sender stops while the capture still delivers: the peer leaves
    let stopped = Instant::now();
    drop(sender);
    assert!(
        wait_for(Duration::from_secs(5), || collected.lock().unwrap().left == [0]),
        "peer did not leave: {:?}",
        collected.lock().unwrap().left
    );
    assert!(stopped.elapsed() < Duration::from_secs(5));
    stop.store(true, Ordering::Relaxed);
    feeder.join().unwrap();
    assert!(wait_for(Duration::from_secs(1), || receiver.peers().is_empty()));
    assert_eq!(receiver.stats().malformed, 0);

    {
        let c = collected.lock().unwrap();
        assert_eq!(c.joined, [(0, 48_000)]);
        assert!(c.packets.len() >= 10, "only {} packets", c.packets.len());
        // Each packet is 5 ms of the ramp; packets follow each other (a lost
        // one on a loaded machine shows as a forward jump, never a step back)
        let mut expected: u16 = 0;
        for (i, p) in c.packets.iter().enumerate() {
            assert_eq!(p.len(), 240, "packet {i}");
            let start = p[0][0] as u16;
            let jump = start.wrapping_sub(expected);
            assert!(jump.is_multiple_of(240) && jump < 240 * 50, "packet {i} starts at {start}, expected {expected}");
            for (k, f) in p.iter().enumerate() {
                let v = start.wrapping_add(k as u16);
                assert_eq!(*f, [v as i16, !v as i16], "packet {i} frame {k}");
            }
            expected = start.wrapping_add(240);
        }
    }
}
