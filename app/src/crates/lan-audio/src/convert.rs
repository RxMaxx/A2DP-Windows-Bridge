//! Captured frames to the link's s16 stereo.
//!
//! Mono is sent on both sides; of more than two channels the first two
//! (front left and right in the Windows channel order) are sent and the
//! rest dropped, not mixed down. Float is saturated.

use audio_capture::{Format, SampleFormat};

fn sample(data: &[u8], format: SampleFormat, offset: usize) -> i16 {
    match format {
        SampleFormat::I16 => i16::from_le_bytes([data[offset], data[offset + 1]]),
        SampleFormat::I32 => {
            let v = i32::from_le_bytes([data[offset], data[offset + 1], data[offset + 2], data[offset + 3]]);
            (v >> 16) as i16
        }
        SampleFormat::F32 => {
            let v = f32::from_le_bytes([data[offset], data[offset + 1], data[offset + 2], data[offset + 3]]);
            // NaN converts to 0
            (v * 32_768.0).clamp(-32_768.0, 32_767.0) as i16
        }
    }
}

/// Frames of `format` that `data` holds whole
pub(crate) fn whole_frames(data: &[u8], format: Format) -> usize {
    match format.bytes_per_frame() {
        0 => 0,
        n => data.len() / n,
    }
}

/// Frame `index` of `data` as s16 stereo. `index` must be below
/// [`whole_frames`].
pub(crate) fn frame(data: &[u8], format: Format, index: usize) -> [i16; 2] {
    let bytes = format.sample_format.bytes_per_sample();
    let base = index * format.bytes_per_frame();
    let left = sample(data, format.sample_format, base);
    let right = if format.channels >= 2 { sample(data, format.sample_format, base + bytes) } else { left };
    [left, right]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt(channels: u16, sample_format: SampleFormat) -> Format {
        Format { sample_rate: 48_000, channels, sample_format }
    }

    fn all(data: &[u8], format: Format) -> Vec<[i16; 2]> {
        (0..whole_frames(data, format)).map(|i| frame(data, format, i)).collect()
    }

    fn f32_bytes(v: &[f32]) -> Vec<u8> {
        v.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    #[test]
    fn i16_stereo_as_is() {
        let data: Vec<u8> = [1i16, -2, i16::MAX, i16::MIN].iter().flat_map(|s| s.to_le_bytes()).collect();
        assert_eq!(all(&data, fmt(2, SampleFormat::I16)), vec![[1, -2], [i16::MAX, i16::MIN]]);
    }

    #[test]
    fn i32_takes_the_top_bits() {
        let data: Vec<u8> =
            [0x1234_5678i32, -65_536, i32::MAX, i32::MIN].iter().flat_map(|s| s.to_le_bytes()).collect();
        assert_eq!(all(&data, fmt(2, SampleFormat::I32)), vec![[0x1234, -1], [i16::MAX, i16::MIN]]);
    }

    #[test]
    fn f32_scaled_and_saturated() {
        let data = f32_bytes(&[0.5, -0.5, 1.0, -1.0, 2.0, -2.0, f32::NAN, f32::INFINITY]);
        assert_eq!(
            all(&data, fmt(2, SampleFormat::F32)),
            vec![[16_384, -16_384], [32_767, -32_768], [32_767, -32_768], [0, 32_767]]
        );
    }

    #[test]
    fn mono_duplicated() {
        let data = f32_bytes(&[0.25, -1.0]);
        assert_eq!(all(&data, fmt(1, SampleFormat::F32)), vec![[8_192, 8_192], [-32_768, -32_768]]);
    }

    #[test]
    fn six_channels_keep_front_left_right() {
        let data: Vec<u8> =
            [10i16, 20, 30, 40, 50, 60, 11, 21, 31, 41, 51, 61].iter().flat_map(|s| s.to_le_bytes()).collect();
        assert_eq!(all(&data, fmt(6, SampleFormat::I16)), vec![[10, 20], [11, 21]]);
    }

    #[test]
    fn partial_and_empty() {
        // A trailing partial frame is not read; no channels means no frames
        assert_eq!(whole_frames(&[0u8; 7], fmt(2, SampleFormat::I16)), 1);
        assert_eq!(whole_frames(&[0u8; 8], fmt(0, SampleFormat::I16)), 0);
    }
}
