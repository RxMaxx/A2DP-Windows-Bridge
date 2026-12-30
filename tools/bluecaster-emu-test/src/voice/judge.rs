//! What must be true after a voice case: the logs, both captures, the
//! microphone's file, and A2DP after the voice link.

use bluecaster_emu_headset::description::VoiceCodec;

use super::{Agent, Mode, VoiceCase};
use crate::pklg::{self, ACL_RECEIVED, Record, VOICE_RECEIVED, VOICE_SENT};
use crate::process::Command;
use crate::stage::{Outcome, Stage};
use crate::tone::{self, TEST_TONE, Tone};
use crate::{read_text, regex, wav};

/// The headphones' tone in BlueCaster's file: 8000 of 32768
pub const MICROPHONE: Tone = (1500.0, 8000.0 / 32768.0);

pub const AGENT_LINES: [&str; 2] =
    ["voice render: the microphone output runs in the session agent (", "[agent] render: channel opened (1 open)"];
pub const AGENT_KILLED_LINES: [&str; 3] = [
    "voice render: the session agent was lost, opening the microphone output again",
    "voice render: the microphone output runs again in the session agent (1 reopen(s)",
    "voice: the uplink capture was lost with the session agent, capturing again",
];
pub const SENDER_AGENT_LINES: [&str; 2] =
    ["[agent] capture agent: channel opened (1 open)", "[agent] render: channel opened (1 open)"];

/// How BlueCaster's log calls a codec, and its packets of 60 bytes a second:
/// CVSD has 16-bit samples
pub fn of(codec: VoiceCodec) -> (&'static str, f64) {
    match codec {
        VoiceCodec::Cvsd => ("CVSD", 16000.0 / 60.0),
        VoiceCodec::Msbc => ("mSBC", 8000.0 / 60.0),
        VoiceCodec::Lc3Swb => ("LC3-SWB", 8000.0 / 60.0),
    }
}

pub fn run(stage: &Stage, case: &VoiceCase, outcome: &mut Outcome) {
    let (log, sink) = (read_text(&stage.out.join("bluecaster.log")), read_text(&stage.out.join("sink.log")));
    core_log(case, &log, &mut outcome.failures);
    let mut notes = Vec::new();
    for side in ["bluecaster", "sink"] {
        let counts = pklg::counts(&stage.out.join(format!("{side}.pklg")));
        let count = |kind: u8| counts.get(&kind).copied().unwrap_or_default();
        captured(case, side, count(VOICE_SENT), count(VOICE_RECEIVED), &mut notes, &mut outcome.failures);
    }
    let mut microphone = |file: &str, gain_db: u32| {
        let (ok, said) = wav::read(&stage.out.join(file)).map_or_else(|e| (false, e), |s| recorded(&s, gain_db));
        notes.push(format!("{file} {said}"));
        if !ok {
            outcome.failures.push(format!("{file}: the headphones' tone of 1500 Hz not found ({said})"));
        }
    };
    microphone("mic.wav", case.gain_db);
    if case.pc_link {
        microphone("mic-sender.wav", 0);
        sender_log(case, &read_text(&stage.out.join("sender.log")), &mut outcome.failures);
    }
    headphones_log(case, &sink, &mut notes, &mut outcome.failures);
    if let Mode::Toggled(_) = case.mode {
        let capture = std::fs::read(stage.out.join("sink.pklg")).unwrap_or_default();
        music_again(&pklg::records(&capture), &mut notes, &mut outcome.failures);
        match last_second(stage) {
            Ok((ok, said)) => {
                notes.push(format!("last second of A2DP {said}"));
                if !ok {
                    outcome.failures.push(format!("the test tone is not in the last second of A2DP: {said}"));
                }
            }
            Err(e) => outcome.failures.push(format!("received: {e}")),
        }
    }
    outcome.detail = notes.join(" | ");
}

/// What BlueCaster says
fn core_log(case: &VoiceCase, log: &str, failures: &mut Vec<String>) {
    let mut wrong = |what: String| failures.push(format!("bluecaster.log: {what}"));
    let established = regex(r"HFP: audio connection established, codec (\S+)");
    let codecs: Vec<String> = established.captures_iter(log).map(|c| c[1].to_string()).collect();
    let (expected, _) = of(case.codec());
    if codecs.is_empty() {
        wrong("no audio connection".into());
    }
    for other in codecs.iter().filter(|c| *c != expected) {
        wrong(format!("an audio connection with {other}, not {expected}"));
    }
    if let Mode::Toggled(seconds) = case.mode {
        let links = seconds.len() / 2;
        if codecs.len() < links {
            wrong(format!("{} audio connection(s), not {links}", codecs.len()));
        }
    }
    if !regex(r"(?m)^Voice: \S+ at \d+ Hz").is_match(log) {
        wrong("the voice link never carried audio (\"Voice: ...\" missing)".into());
    }
    let gain = format!("microphone processing: on, gain {} dB", case.gain_db);
    let mut needed = vec!["HFP: battery level 6 of 0-9 = 70%"];
    if case.gain_db > 0 {
        needed.push(&gain);
    }
    if case.mode == Mode::Auto {
        needed.push("voice: auto: an application records");
    }
    if matches!(case.mode, Mode::Toggled(_)) {
        needed.push("voice: A2DP resumed");
    }
    if case.pc_link {
        needed.push("pc link: listening on UDP port");
    }
    if case.agent.is_some() {
        needed.extend(AGENT_LINES);
    }
    if let Some(Agent::KilledAfter(_)) = case.agent {
        needed.extend(AGENT_KILLED_LINES);
    }
    needed.iter().filter(|line| !log.contains(**line)).for_each(|line| wrong(format!("\"{line}\" missing")));
    if log.contains("dropped an incoming HCI packet") {
        wrong("incoming HCI packets dropped".into());
    }
    if case.agent.is_none() && log.contains("voice render:") {
        wrong("the microphone went through a session agent without --session-agent".into());
    }
}

/// The headphones say what they agreed on and what they heard
fn headphones_log(case: &VoiceCase, log: &str, notes: &mut Vec<String>, failures: &mut Vec<String>) {
    let mut wrong = |what: String| failures.push(format!("sink.log: {what}"));
    let codec = case.codec().name();
    // CVSD alone needs no negotiation
    if case.offered != VoiceCodec::Cvsd && !log.contains(&format!("HFP: codec negotiated {codec}")) {
        wrong(format!("codec {codec} not negotiated"));
    }
    for line in log.lines().filter(|l| l.starts_with("problem: ") || *l == "HFP-HF protocol failed") {
        wrong(line.to_string());
    }
    let battery = regex(r"(?m)HFP: battery sent with AT\+XAPL: (.*)$").captures(log);
    let answers = battery.as_ref().map_or("never", |c| c.get(1).map_or("", |m| m.as_str().trim_end()));
    if answers != "OK OK" {
        wrong(format!("AT+XAPL and AT+IPHONEACCEV answered {answers}, not OK OK"));
    }
    let heard = regex(r"HFP rx: (\d+) packets \d+ bytes codec (\S+) status (.*?) tone (.*?) \| tx: (\d+)");
    let Some(heard) = heard.captures_iter(log).last() else { return wrong("no \"HFP rx\" line".into()) };
    let [packets, of, status, tone, sent] = [1, 2, 3, 4, 5].map(|i| &heard[i]);
    notes.push(format!("headphones: received {packets}, sent {sent}, status {status}, tone {tone}"));
    if packets == "0" {
        wrong("no voice packet arrived".into());
    }
    if of != codec {
        wrong(format!("codec {of}, not {codec}"));
    }
    if !tone.starts_with("ok") {
        wrong(format!("what BlueCaster sent is not right ({tone})"));
    }
}

/// A side's capture has at least a second of voice each way
fn captured(
    case: &VoiceCase,
    side: &str,
    sent: usize,
    received: usize,
    notes: &mut Vec<String>,
    failures: &mut Vec<String>,
) {
    notes.push(format!("{side} SCO out {sent} in {received}"));
    let (_, rate) = of(case.codec());
    if (sent.min(received) as f64) < rate {
        failures.push(format!("{side}.pklg: {sent} voice packets sent, {received} received: less than a second"));
    }
}

/// The headphones' tone in the middle half second of a file, this much louder
fn recorded(sound: &wav::Sound, gain_db: u32) -> (bool, String) {
    let rate = sound.rate as usize;
    let seconds = sound.length() as f64 / f64::from(sound.rate.max(1));
    let samples = match &sound.channels[..] {
        [samples] if samples.len() >= rate => samples,
        channels => return (false, format!("{} channel(s), {seconds:.2} s: not a second of mono", channels.len())),
    };
    let (hz, amplitude) = MICROPHONE;
    let louder = 10f64.powf(f64::from(gain_db) / 20.0);
    let start = samples.len() / 2 - rate / 4;
    let (ok, said) = tone::block(&samples[start..start + rate / 2], sound.rate, &[(hz, amplitude * louder)]);
    (ok, format!("{rate} Hz {seconds:.1} s, {said}"))
}

/// The log of the core that sent the sound and got the microphone
fn sender_log(case: &VoiceCase, log: &str, failures: &mut Vec<String>) {
    let mut wrong = |what: String| failures.push(format!("sender.log: {what}"));
    if log.is_empty() {
        return wrong("the core was never started: the stream did not take its sound from the link".into());
    }
    if !log.contains("pc link: sending, answered true") {
        wrong("the receiving core never answered".into());
    }
    if !regex(r"(?m)^pc link: microphone: arriving true, [1-9]").is_match(log) {
        wrong("the microphone never arrived".into());
    }
    if case.agent.is_some() {
        let missing = SENDER_AGENT_LINES.iter().filter(|line| !log.contains(**line));
        missing.for_each(|line| wrong(format!("\"{line}\" missing")));
    }
}

/// The headphones got A2DP before the voice link, and for two seconds after
/// the last one
fn music_again(records: &[Record], notes: &mut Vec<String>, failures: &mut Vec<String>) {
    /// Longer than any signalling
    const MEDIA: usize = 300;
    const SETTLED_S: f64 = 0.2;
    let mut wrong = |what: String| failures.push(format!("sink.pklg: {what}"));
    let voice = |r: &&Record| matches!(r.kind, VOICE_SENT | VOICE_RECEIVED);
    let (Some(first), Some(last)) = (records.iter().find(voice), records.iter().rfind(voice)) else {
        return wrong("no voice".into());
    };
    let media = records.iter().filter(|r| r.kind == ACL_RECEIVED && r.packet.len() > MEDIA).map(|r| r.time);
    let media: Vec<f64> = media.collect();
    let before = media.iter().filter(|t| **t < first.time).count();
    let after: Vec<f64> = media.into_iter().filter(|t| *t > last.time + SETTLED_S).collect();
    let span = after.first().zip(after.last()).map_or(0.0, |(first, last)| last - first);
    notes.push(format!("A2DP {before} packets before the voice link, {} in {span:.1} s after", after.len()));
    if before == 0 {
        wrong("no A2DP before the voice link".into());
    }
    if span < 2.0 {
        wrong(format!("A2DP for only {span:.1} s after the voice link"));
    }
}

/// The test tone in the last second that the headphones got over A2DP
fn last_second(stage: &Stage) -> Result<(bool, String), String> {
    /// A stream ends with silence
    const END_GAP_S: f64 = 0.3;
    let decoder = Command::new(&stage.options.decoder)
        .args([stage.out.join("sink.pklg")])
        .args(["-o"])
        .args([stage.out.join("received")])
        .args(["--received"]);
    let report = stage.programs.output(&decoder)?;
    std::fs::write(stage.out.join("received_report.txt"), &report).map_err(|e| e.to_string())?;
    // Each stream has a file
    let files = regex(r"(?m)WAV\s+: (.*)$");
    let file = files.captures_iter(&report).last().ok_or("no decoded WAV")?[1].trim().to_string();
    let sound = wav::read(file.as_ref())?;
    let rate = sound.rate as usize;
    let end = sound.length().saturating_sub((f64::from(sound.rate) * END_GAP_S) as usize);
    if sound.channels.len() != 2 || end < rate {
        return Err(format!("{} channel(s), {:.1} s", sound.channels.len(), end as f64 / rate.max(1) as f64));
    }
    let each = sound.channels.iter().zip(TEST_TONE);
    let results: Vec<_> = each.map(|(s, tone)| tone::block(&s[end - rate / 2..end], sound.rate, &[tone])).collect();
    let said: Vec<&str> = results.iter().map(|r| r.1.as_str()).collect();
    Ok((results.iter().all(|r| r.0), said.join(", ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::suites::voice::CASES;
    use crate::wav::Sound;

    fn case(name: &str) -> &'static VoiceCase {
        &CASES.iter().find(|(n, _)| *n == name).expect("a case").1
    }

    const CORE: &str = "\
HFP: battery level 6 of 0-9 = 70%
HFP: audio connection established, codec mSBC
Voice: mSBC at 16000 Hz
";
    const HEADPHONES: &str = "\
HFP: battery sent with AT+XAPL: OK OK
HFP: codec negotiated msbc
HFP rx: 5 packets 300 bytes codec msbc status 0:5 tone FAIL h2 5 in sequence, 0 not | tx: 5 packets, 0 waits
HFP rx: 669 packets 40140 bytes codec msbc status 0:669 tone ok h2 669 in sequence, 0 not | tx: 671 packets, 0 waits
";

    fn core(name: &str, log: &str) -> Vec<String> {
        let mut failures = Vec::new();
        core_log(case(name), log, &mut failures);
        failures
    }

    fn headphones(name: &str, log: &str) -> Vec<String> {
        let mut failures = Vec::new();
        headphones_log(case(name), log, &mut Vec::new(), &mut failures);
        failures
    }

    #[test]
    fn a_right_log_passes_and_a_wrong_one_does_not() {
        assert_eq!(core("msbc", CORE), [""; 0]);
        let other = CORE.replace("codec mSBC", "codec CVSD");
        assert_eq!(core("msbc", &other), ["bluecaster.log: an audio connection with CVSD, not mSBC"]);
        assert_eq!(core("cvsd-auto", &other), ["bluecaster.log: \"voice: auto: an application records\" missing"]);
        assert_eq!(core("msbc", "").len(), 3);
        for line in ["dropped an incoming HCI packet", "voice render: x"] {
            assert_eq!(core("msbc", &format!("{CORE}{line}")).len(), 1, "{line}");
        }
        // What a case is about never happened
        let missing = [("msbc-gain", 1), ("msbc-agent", 2), ("msbc-pc-link", 1), ("msbc-reopen", 2)];
        for (name, count) in missing {
            assert_eq!(core(name, CORE).len(), count, "{name}");
        }
        assert_eq!(core("cvsd-agent-killed", &other).len(), 5);
        let agent = format!("{CORE}{}\n{}\n", AGENT_LINES[0], AGENT_LINES[1]);
        assert_eq!(core("msbc-agent", &agent), [""; 0]);
    }

    #[test]
    fn headphones_that_hear_something_else_fail() {
        assert_eq!(headphones("msbc", HEADPHONES), [""; 0]);
        // Only the last line counts
        let early = HEADPHONES.lines().take(3).collect::<Vec<_>>().join("\n");
        assert_eq!(
            headphones("msbc", &early),
            ["sink.log: what BlueCaster sent is not right (FAIL h2 5 in sequence, 0 not)"]
        );
        let failed = [
            ("OK OK", "OK ERROR"),
            ("codec negotiated msbc", ""),
            ("rx: 669", "rx: 0"),
            ("669 packets 40140 bytes codec msbc", "669 packets 40140 bytes codec cvsd"),
            ("HFP: battery", "HFP-HF protocol failed\nHFP: battery"),
        ];
        for (good, bad) in failed {
            assert_eq!(headphones("msbc", &HEADPHONES.replace(good, bad)).len(), 1, "{bad}");
        }
        assert_eq!(headphones("lc3swb", HEADPHONES).len(), 2);
        assert_eq!(headphones("msbc", "").len(), 3);
    }

    #[test]
    fn less_than_a_second_of_voice_fails() {
        let judge = |name: &str, sent, received| {
            let mut failures = Vec::new();
            captured(case(name), "sink", sent, received, &mut Vec::new(), &mut failures);
            failures.is_empty()
        };
        assert!(judge("msbc", 134, 134) && judge("cvsd", 267, 267));
        assert!(!judge("msbc", 134, 133) && !judge("msbc", 0, 134) && !judge("cvsd", 200, 267));
    }

    #[test]
    fn the_microphone_must_be_as_loud_as_the_gain_says() {
        let sound = |hz: f64, amplitude: f64, seconds: usize| {
            let sample = |i: usize| amplitude * (std::f64::consts::TAU * hz * i as f64 / 16000.0).sin();
            Sound { rate: 16000, channels: vec![(0..16000 * seconds).map(sample).collect()] }
        };
        assert!(recorded(&sound(1500.0, 0.244, 3), 0).0);
        assert!(recorded(&sound(1500.0, 0.487, 3), 6).0);
        for (wrong, gain) in [
            (sound(1500.0, 0.244, 3), 6),
            (sound(1500.0, 0.487, 3), 0),
            (sound(1000.0, 0.244, 3), 0),
            (sound(1500.0, 0.0, 3), 0),
            (sound(1500.0, 0.244, 0), 0),
        ] {
            assert!(!recorded(&wrong, gain).0);
        }
        let mono = sound(1500.0, 0.244, 3);
        let stereo = Sound { channels: [mono.channels.clone(), mono.channels].concat(), ..mono };
        assert!(!recorded(&stereo, 0).0);
    }

    #[test]
    fn music_must_come_back() {
        let packet = [0; 600];
        let record = |time: f64, kind: u8| Record { time, kind, packet: &packet, raw: &[] };
        let judge = |music: &[(f64, f64)], voice: &[f64]| {
            let mut records: Vec<Record> = voice.iter().map(|t| record(*t, VOICE_SENT)).collect();
            for &(from, to) in music {
                records.extend((0..).map(|i| from + f64::from(i) * 0.1).take_while(|t| *t <= to).map(|t| record(t, 3)));
            }
            records.sort_by(|a, b| a.time.total_cmp(&b.time));
            let mut failures = Vec::new();
            music_again(&records, &mut Vec::new(), &mut failures);
            failures
        };
        let voice = [3.0, 4.0, 6.0];
        assert_eq!(judge(&[(0.0, 2.9), (6.5, 9.0)], &voice), [""; 0]);
        assert_eq!(judge(&[(6.5, 9.0)], &voice), ["sink.pklg: no A2DP before the voice link"]);
        assert_eq!(judge(&[(0.0, 2.9)], &voice), ["sink.pklg: A2DP for only 0.0 s after the voice link"]);
        assert_eq!(judge(&[(0.0, 2.9), (6.5, 7.5)], &voice).len(), 1);
        assert_eq!(judge(&[(0.0, 9.0)], &[]), ["sink.pklg: no voice"]);
    }

    #[test]
    fn a_sender_without_a_microphone_fails() {
        let judge = |name: &str, log: &str| {
            let mut failures = Vec::new();
            sender_log(case(name), log, &mut failures);
            failures.len()
        };
        let good = "pc link: sending, answered true\npc link: microphone: arriving true, 120 packets\n";
        assert_eq!(judge("msbc-pc-link", good), 0);
        assert_eq!(judge("msbc-pc-link", &good.replace("true, 120", "false, 0")), 1);
        assert_eq!(judge("msbc-pc-link-agent", good), 2);
        assert_eq!(judge("msbc-pc-link", ""), 1);
    }
}
