//! The datagrams of the link: a 20-byte header (LE) and a payload.
//!
//! | bytes  | field                                                     |
//! |--------|-----------------------------------------------------------|
//! | 0..4   | magic `BCPL`                                              |
//! | 4      | version, [`VERSION`]                                      |
//! | 5      | kind: 1 audio, 2 hello, 3 report                          |
//! | 6..8   | reserved, 0                                               |
//! | 8..12  | session: random, non-zero, chosen when a sender starts    |
//! | 12..16 | seq: audio packets from 0, wrapping (hello, report: 0)    |
//! | 16..20 | sample rate (audio, hello: 44100 or 48000; report: 0)     |
//!
//! Payloads: audio = interleaved s16 stereo, 1..=[`MAX_FRAMES`] frames;
//! hello = the sender's display name, UTF-8, at most [`MAX_NAME`] bytes;
//! report = received u64, lost u64 (audio packets of that session).
//! [`parse`] rejects anything else and never panics.

/// "BCPL"
pub const MAGIC: [u8; 4] = *b"BCPL";
pub const VERSION: u8 = 1;
pub const HEADER: usize = 20;
/// Most frames in one audio packet (10 ms at 48 kHz)
pub const MAX_FRAMES: usize = 480;
/// Bytes of one s16 stereo frame
pub const FRAME_BYTES: usize = 4;
/// Longest display name in a hello, in bytes
pub const MAX_NAME: usize = 64;
/// Bytes of a report payload
pub const REPORT_PAYLOAD: usize = 16;
/// Longest valid datagram (a full audio packet)
pub const MAX_DATAGRAM: usize = HEADER + MAX_FRAMES * FRAME_BYTES;

const KIND_AUDIO: u8 = 1;
const KIND_HELLO: u8 = 2;
const KIND_REPORT: u8 = 3;

/// The sample rates the link carries
pub fn is_supported_rate(rate: u32) -> bool {
    rate == 44_100 || rate == 48_000
}

/// A valid datagram, borrowing its payload
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Packet<'a> {
    /// `pcm`: interleaved s16 stereo (LE), a whole number of frames
    Audio {
        session: u32,
        seq: u32,
        rate: u32,
        pcm: &'a [u8],
    },
    Hello {
        session: u32,
        rate: u32,
        name: &'a str,
    },
    Report {
        session: u32,
        received: u64,
        lost: u64,
    },
}

/// Why a datagram was dropped
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ParseError {
    #[error("shorter than the header")]
    Short,
    #[error("bad magic")]
    Magic,
    #[error("unknown version")]
    Version,
    #[error("unknown kind")]
    Kind,
    #[error("session 0")]
    Session,
    #[error("unsupported sample rate")]
    Rate,
    #[error("bad payload length")]
    Length,
    #[error("name is not UTF-8")]
    Name,
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn u64_at(b: &[u8], o: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[o..o + 8]);
    u64::from_le_bytes(a)
}

/// Checks a received datagram. The reserved bytes, and the seq of hello and
/// report, are not checked: room for later senders of the same version.
pub fn parse(b: &[u8]) -> Result<Packet<'_>, ParseError> {
    if b.len() < HEADER {
        return Err(ParseError::Short);
    }
    if b[0..4] != MAGIC {
        return Err(ParseError::Magic);
    }
    if b[4] != VERSION {
        return Err(ParseError::Version);
    }
    let session = u32_at(b, 8);
    let seq = u32_at(b, 12);
    let rate = u32_at(b, 16);
    let payload = &b[HEADER..];
    let packet = match b[5] {
        KIND_AUDIO => {
            if payload.is_empty()
                || payload.len() > MAX_FRAMES * FRAME_BYTES
                || !payload.len().is_multiple_of(FRAME_BYTES)
            {
                return Err(ParseError::Length);
            }
            Packet::Audio { session, seq, rate, pcm: payload }
        }
        KIND_HELLO => {
            if payload.len() > MAX_NAME {
                return Err(ParseError::Length);
            }
            let name = std::str::from_utf8(payload).map_err(|_| ParseError::Name)?;
            Packet::Hello { session, rate, name }
        }
        KIND_REPORT => {
            if payload.len() != REPORT_PAYLOAD {
                return Err(ParseError::Length);
            }
            Packet::Report { session, received: u64_at(payload, 0), lost: u64_at(payload, 8) }
        }
        _ => return Err(ParseError::Kind),
    };
    if session == 0 {
        return Err(ParseError::Session);
    }
    if !matches!(packet, Packet::Report { .. }) && !is_supported_rate(rate) {
        return Err(ParseError::Rate);
    }
    Ok(packet)
}

fn header(buf: &mut [u8], kind: u8, session: u32, seq: u32, rate: u32) {
    buf[0..4].copy_from_slice(&MAGIC);
    buf[4] = VERSION;
    buf[5] = kind;
    buf[6] = 0;
    buf[7] = 0;
    buf[8..12].copy_from_slice(&session.to_le_bytes());
    buf[12..16].copy_from_slice(&seq.to_le_bytes());
    buf[16..20].copy_from_slice(&rate.to_le_bytes());
}

/// Writes the header of an audio packet whose `frames` frames are already in
/// `buf[HEADER..]`; returns the datagram's length
pub fn encode_audio(buf: &mut [u8], session: u32, seq: u32, rate: u32, frames: usize) -> usize {
    header(buf, KIND_AUDIO, session, seq, rate);
    HEADER + frames * FRAME_BYTES
}

/// Writes a hello; `name` is cut to [`MAX_NAME`] bytes on a character
/// boundary. Returns the datagram's length.
pub fn encode_hello(buf: &mut [u8; HEADER + MAX_NAME], session: u32, rate: u32, name: &str) -> usize {
    let name = truncate_name(name);
    header(buf, KIND_HELLO, session, 0, rate);
    buf[HEADER..HEADER + name.len()].copy_from_slice(name.as_bytes());
    HEADER + name.len()
}

/// Writes a report; returns the datagram's length
pub fn encode_report(buf: &mut [u8; HEADER + REPORT_PAYLOAD], session: u32, received: u64, lost: u64) -> usize {
    header(buf, KIND_REPORT, session, 0, 0);
    buf[HEADER..HEADER + 8].copy_from_slice(&received.to_le_bytes());
    buf[HEADER + 8..].copy_from_slice(&lost.to_le_bytes());
    HEADER + REPORT_PAYLOAD
}

/// The longest prefix of `name` of at most [`MAX_NAME`] bytes that ends on
/// a character boundary
pub fn truncate_name(name: &str) -> &str {
    if name.len() <= MAX_NAME {
        return name;
    }
    let mut end = MAX_NAME;
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    &name[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_round_trip() {
        let mut buf = [0u8; MAX_DATAGRAM];
        for (i, b) in buf[HEADER..HEADER + 8].iter_mut().enumerate() {
            *b = i as u8 + 1;
        }
        let len = encode_audio(&mut buf, 0xDEAD_BEEF, u32::MAX, 44_100, 2);
        assert_eq!(len, HEADER + 8);
        assert_eq!(&buf[0..8], b"BCPL\x01\x01\0\0");
        assert_eq!(
            parse(&buf[..len]),
            Ok(Packet::Audio { session: 0xDEAD_BEEF, seq: u32::MAX, rate: 44_100, pcm: &[1, 2, 3, 4, 5, 6, 7, 8] })
        );
        let len = encode_audio(&mut buf, 7, 0, 48_000, MAX_FRAMES);
        assert_eq!(len, MAX_DATAGRAM);
        assert!(matches!(parse(&buf[..len]), Ok(Packet::Audio { session: 7, seq: 0, rate: 48_000, .. })));
    }

    #[test]
    fn hello_round_trip() {
        let mut buf = [0u8; HEADER + MAX_NAME];
        let len = encode_hello(&mut buf, 5, 48_000, "Office PC");
        assert_eq!(parse(&buf[..len]), Ok(Packet::Hello { session: 5, rate: 48_000, name: "Office PC" }));
        let len = encode_hello(&mut buf, 5, 44_100, "");
        assert_eq!(parse(&buf[..len]), Ok(Packet::Hello { session: 5, rate: 44_100, name: "" }));
        // 63 ASCII bytes and a 3-byte character: cut before the character
        let long = format!("{}{}", "a".repeat(63), "\u{3042}");
        let len = encode_hello(&mut buf, 5, 48_000, &long);
        assert_eq!(parse(&buf[..len]), Ok(Packet::Hello { session: 5, rate: 48_000, name: &long[..63] }));
    }

    #[test]
    fn report_round_trip() {
        let mut buf = [0u8; HEADER + REPORT_PAYLOAD];
        let len = encode_report(&mut buf, 9, 1 << 40, 3);
        assert_eq!(&buf[16..20], &[0, 0, 0, 0]);
        assert_eq!(parse(&buf[..len]), Ok(Packet::Report { session: 9, received: 1 << 40, lost: 3 }));
    }

    #[test]
    fn truncation() {
        assert_eq!(truncate_name("PC"), "PC");
        let exact = "x".repeat(64);
        assert_eq!(truncate_name(&exact), exact);
        let multi = "\u{00e9}".repeat(40); // 80 bytes of 2-byte characters
        assert_eq!(truncate_name(&multi).len(), 64);
        let three = "\u{3042}".repeat(30); // 90 bytes of 3-byte characters
        assert_eq!(truncate_name(&three).len(), 63);
    }

    #[test]
    fn malformed_rejected() {
        let mut audio = [0u8; MAX_DATAGRAM];
        let audio_len = encode_audio(&mut audio, 1, 0, 48_000, 240);
        let good = audio[..audio_len].to_vec();
        let mut report = [0u8; HEADER + REPORT_PAYLOAD];
        encode_report(&mut report, 1, 0, 0);
        let mut hello = [0u8; HEADER + MAX_NAME];
        let hello_len = encode_hello(&mut hello, 1, 48_000, "PC");

        let with = |f: &dyn Fn(&mut Vec<u8>)| {
            let mut v = good.clone();
            f(&mut v);
            v
        };
        let mut oversized = vec![0u8; MAX_DATAGRAM + 4];
        encode_audio(&mut oversized, 1, 0, 48_000, 0);
        let mut long_hello = vec![0u8; HEADER + MAX_NAME + 1];
        long_hello[..HEADER].copy_from_slice(&hello[..HEADER]);
        long_hello[HEADER..].fill(b'a');
        let mut bad_utf8 = hello[..hello_len].to_vec();
        bad_utf8[HEADER] = 0xFF;
        let mut hello_rate0 = hello[..hello_len].to_vec();
        hello_rate0[16..20].fill(0);

        let cases: Vec<(&str, Vec<u8>, ParseError)> = vec![
            ("empty", vec![], ParseError::Short),
            ("short", good[..HEADER - 1].to_vec(), ParseError::Short),
            ("magic", with(&|v| v[0] = b'X'), ParseError::Magic),
            ("version", with(&|v| v[4] = 2), ParseError::Version),
            ("kind 0", with(&|v| v[5] = 0), ParseError::Kind),
            ("kind 4", with(&|v| v[5] = 4), ParseError::Kind),
            ("session 0", with(&|v| v[8..12].fill(0)), ParseError::Session),
            ("rate 0", with(&|v| v[16..20].fill(0)), ParseError::Rate),
            ("rate 96000", with(&|v| v[16..20].copy_from_slice(&96_000u32.to_le_bytes())), ParseError::Rate),
            ("audio empty", good[..HEADER].to_vec(), ParseError::Length),
            ("audio odd", good[..HEADER + 6].to_vec(), ParseError::Length),
            ("audio 481 frames", oversized[..MAX_DATAGRAM + 4].to_vec(), ParseError::Length),
            ("hello 65 bytes", long_hello, ParseError::Length),
            ("hello not UTF-8", bad_utf8, ParseError::Name),
            ("hello rate 0", hello_rate0, ParseError::Rate),
            ("report short", report[..HEADER + 15].to_vec(), ParseError::Length),
            ("report long", [&report[..], &[0]].concat(), ParseError::Length),
        ];
        for (what, bytes, err) in cases {
            assert_eq!(parse(&bytes), Err(err), "{what}");
        }
    }

    #[test]
    fn random_bytes_never_panic() {
        // A fixed xorshift sequence: reproducible, no dependency
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let mut buf = [0u8; MAX_DATAGRAM + 64];
        for i in 0..20_000 {
            let len = next() as usize % buf.len();
            for b in buf[..len].iter_mut() {
                *b = next() as u8;
            }
            // Half of them with a valid start, so the payload checks run too
            if i % 2 == 0 && len >= 6 {
                buf[0..4].copy_from_slice(&MAGIC);
                buf[4] = VERSION;
                buf[5] = (next() % 4) as u8;
            }
            let _ = parse(&buf[..len]);
        }
    }
}
