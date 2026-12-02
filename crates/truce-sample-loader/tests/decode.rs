// Rates are exact literals here, not computed values. Counts stay
// small enough that usize -> f64 loses no precision.
#![allow(clippy::float_cmp, clippy::cast_precision_loss)]

use truce_sample_loader::{DecodeError, decode_file, resample_linear};

fn write_test_wav(path: &std::path::Path, sample_rate: u32, channels: u16, samples: &[f32]) {
    let spec = hound::WavSpec {
        channels,
        sample_rate,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer = hound::WavWriter::create(path, spec).unwrap();
    for &s in samples {
        writer.write_sample(s).unwrap();
    }
    writer.finalize().unwrap();
}

#[test]
fn round_trips_mono_wav() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mono.wav");
    let samples = [0.0f32, 0.25, -0.5, 0.75, -1.0];
    write_test_wav(&path, 48_000, 1, &samples);

    let decoded = decode_file(&path).unwrap();
    assert_eq!(decoded.sample_rate, 48_000.0);
    assert_eq!(decoded.channels.len(), 1);
    assert_eq!(decoded.channels[0].len(), samples.len());
    for (a, b) in decoded.channels[0].iter().zip(samples.iter()) {
        assert!((a - b).abs() < 1e-5, "{a} vs {b}");
    }
}

#[test]
fn round_trips_stereo_wav() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stereo.wav");
    // The left and right channels are interleaved.
    let interleaved = [0.1f32, -0.1, 0.2, -0.2, 0.3, -0.3];
    write_test_wav(&path, 44_100, 2, &interleaved);

    let decoded = decode_file(&path).unwrap();
    assert_eq!(decoded.channels.len(), 2);
    assert_eq!(decoded.channels[0].len(), 3);
    assert_eq!(decoded.channels[1].len(), 3);
    assert!((decoded.channels[0][0] - 0.1).abs() < 1e-5);
    assert!((decoded.channels[1][0] - -0.1).abs() < 1e-5);
}

#[test]
fn resample_identity_when_rate_matches() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("id.wav");
    write_test_wav(&path, 48_000, 1, &[0.0, 0.5, -0.5]);

    let decoded = decode_file(&path).unwrap();
    let same_len = decoded.channels[0].len();
    let resampled = resample_linear(decoded, 48_000.0).unwrap();
    assert_eq!(resampled.sample_rate, 48_000.0);
    assert_eq!(resampled.channels[0].len(), same_len);
}

#[test]
fn resample_scales_output_length() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("scale.wav");
    let samples: Vec<f32> = (0..480).map(|i| (i as f32 / 480.0).sin()).collect();
    write_test_wav(&path, 48_000, 1, &samples);

    let decoded = decode_file(&path).unwrap();
    let resampled = resample_linear(decoded, 24_000.0).unwrap();
    assert_eq!(resampled.sample_rate, 24_000.0);
    // Halving the rate halves the sample count, within a small tolerance.
    let ratio = resampled.channels[0].len() as f64 / 480.0;
    assert!((ratio - 0.5).abs() < 0.01, "ratio={ratio}");
    assert!(resampled.channels[0].iter().all(|s| s.is_finite()));
}

/// A zero, negative or non-finite rate - say, from a WAV header that
/// declares 0 Hz - is an error, not an infinite ratio and a
/// capacity-overflow panic on whatever thread resampled.
#[test]
fn resample_rejects_unusable_rates() {
    let audio = |sample_rate| {
        truce_sample_loader::DecodedAudio::new(
            vec![std::sync::Arc::from(vec![0.0_f32; 16])],
            sample_rate,
        )
    };
    for (from, to) in [
        (0.0, 48_000.0),
        (48_000.0, 0.0),
        (-44_100.0, 48_000.0),
        (f64::NAN, 48_000.0),
        (48_000.0, f64::INFINITY),
        (100.0, 48_000.0), // 480x
    ] {
        assert!(resample_linear(audio(from), to).is_err(), "{from} -> {to}");
    }
}

#[test]
fn a_wav_declaring_0_hz_is_corrupt() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("zero-rate.wav");
    write_test_wav(&path, 48_000, 1, &[0.0, 0.5]);
    // The rate is the little-endian u32 at byte 24 of the canonical header.
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[24..28].copy_from_slice(&0u32.to_le_bytes());
    std::fs::write(&path, bytes).unwrap();
    assert!(matches!(decode_file(&path), Err(DecodeError::Corrupt(_))));
}

/// The contents pick the decoder, not the extension: a WAV named
/// `.wave` or `.bwf`, or with no extension, decodes.
#[test]
fn a_wav_decodes_whatever_its_name() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["take.wave", "take.bwf", "take", "take.WAV"] {
        let path = dir.path().join(name);
        write_test_wav(&path, 48_000, 1, &[0.25, -0.5]);
        let decoded = decode_file(&path).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(decoded.channels[0].len(), 2, "{name}");
    }
}

/// A file named `.wav` that isn't one is an unsupported format, not a
/// corrupt WAV.
#[test]
fn a_non_wav_named_wav_is_unsupported() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("not-a-wav.wav");
    std::fs::write(&path, b"fLaC\0\0\0\x22 not really flac either").unwrap();
    assert!(matches!(
        decode_file(&path),
        Err(DecodeError::UnsupportedFormat(_))
    ));
}

/// A header declaring far more audio than the file holds - here about
/// 4 GB in a few dozen bytes - is a quick error, not an allocation of
/// what it declares (which can abort the process).
#[test]
fn a_wav_header_that_lies_about_its_length_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("liar.wav");
    write_test_wav(&path, 48_000, 2, &[0.25, -0.25]);
    let mut bytes = std::fs::read(&path).unwrap();
    // The `data` chunk's size is the u32 after its id.
    let data = bytes.windows(4).position(|w| w == b"data").unwrap() + 4;
    bytes[data..data + 4].copy_from_slice(&0xFFFF_FFF0_u32.to_le_bytes());
    std::fs::write(&path, bytes).unwrap();
    assert!(decode_file(&path).is_err());
}

#[test]
fn missing_file_is_err_not_panic() {
    let result = decode_file(std::path::Path::new("/nonexistent/path/does-not-exist.wav"));
    assert!(matches!(result, Err(DecodeError::Io(_))));
}

#[test]
fn corrupt_file_is_err_not_panic() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("corrupt.wav");
    std::fs::write(&path, b"not a real wav file, just garbage bytes").unwrap();

    let result = decode_file(&path);
    assert!(
        result.is_err(),
        "corrupt file should not decode successfully"
    );
}

#[cfg(feature = "symphonia")]
mod symphonia_tests {
    use super::*;

    /// A 16-bit big-endian AIFF of `frames`, interleaved `channels` wide.
    #[allow(clippy::cast_possible_truncation)] // test data in range
    fn write_test_aiff(path: &std::path::Path, sample_rate: u32, channels: u16, frames: &[i16]) {
        // The sample rate as an 80-bit IEEE extended float.
        let exponent = sample_rate.ilog2();
        let mut rate = Vec::with_capacity(10);
        rate.extend_from_slice(&((16_383 + exponent) as u16).to_be_bytes());
        rate.extend_from_slice(&(u64::from(sample_rate) << (63 - exponent)).to_be_bytes());

        let num_frames = (frames.len() / usize::from(channels)) as u32;
        let mut comm = Vec::new();
        comm.extend_from_slice(&channels.to_be_bytes());
        comm.extend_from_slice(&num_frames.to_be_bytes());
        comm.extend_from_slice(&16u16.to_be_bytes());
        comm.extend_from_slice(&rate);

        let mut ssnd = vec![0u8; 8]; // offset, block size
        for s in frames {
            ssnd.extend_from_slice(&s.to_be_bytes());
        }

        let mut body = b"AIFF".to_vec();
        for (id, chunk) in [(b"COMM", &comm), (b"SSND", &ssnd)] {
            body.extend_from_slice(id);
            body.extend_from_slice(&(chunk.len() as u32).to_be_bytes());
            body.extend_from_slice(chunk);
        }
        let mut file = b"FORM".to_vec();
        file.extend_from_slice(&(body.len() as u32).to_be_bytes());
        file.extend_from_slice(&body);
        std::fs::write(path, file).unwrap();
    }

    fn fixture(name: &str) -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }

    /// Where `samples`' largest-magnitude sample is.
    fn onset(samples: &[f32]) -> usize {
        samples
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
            .unwrap()
            .0
    }

    /// An MP3 with a Xing/LAME header (most encoders write one) decodes
    /// gapless: the 4,800-frame source with an impulse at frame 1,000
    /// comes back at its own length and timing, not shifted and padded
    /// by the encoder's delay.
    #[test]
    fn mp3_decodes_gapless() {
        let decoded = decode_file(&fixture("impulse_at_1000.mp3")).unwrap();
        assert_eq!(decoded.sample_rate, 48_000.0);
        assert_eq!(decoded.channels[0].len(), 4_800);
        assert!(onset(&decoded.channels[0]).abs_diff(1_000) <= 2);
    }

    /// Without that header there's nothing to trim by: the delay and
    /// padding stay (the documented caveat).
    #[test]
    fn mp3_without_a_lame_header_keeps_its_padding() {
        let decoded = decode_file(&fixture("impulse_at_1000_no_tag.mp3")).unwrap();
        assert!(decoded.channels[0].len() > 4_800);
        assert!(onset(&decoded.channels[0]) > 1_500);
    }

    /// An AIFF named `.wav` reaches symphonia by its contents, instead of
    /// failing as a corrupt WAV.
    #[test]
    fn an_aiff_named_wav_decodes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("really-aiff.wav");
        write_test_aiff(&path, 48_000, 1, &[0, 16_384, -16_384]);
        let decoded = decode_file(&path).unwrap();
        assert_eq!(decoded.channels[0].len(), 3);
        assert!((decoded.channels[0][1] - 0.5).abs() < 1e-4);
    }

    /// The symphonia path decodes a real file: channels split from the
    /// interleaved frames, levels normalized, rate from the header.
    #[test]
    fn decodes_a_stereo_aiff() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stereo.aiff");
        let frames: Vec<i16> = (0..256).flat_map(|i| [i * 64, -i * 64]).collect();
        write_test_aiff(&path, 44_100, 2, &frames);

        let decoded = decode_file(&path).unwrap();
        assert_eq!(decoded.sample_rate, 44_100.0);
        assert_eq!(decoded.channels.len(), 2);
        assert_eq!(decoded.channels[0].len(), 256);
        assert_eq!(decoded.channels[1].len(), 256);
        let expected = 100.0 * 64.0 / 32_768.0;
        assert!((decoded.channels[0][100] - expected).abs() < 1e-4);
        assert!((decoded.channels[1][100] + expected).abs() < 1e-4);
    }

    #[test]
    fn unsupported_extension_without_matching_track_errs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("garbage.mp3");
        std::fs::write(&path, b"not actually an mp3").unwrap();
        let result = decode_file(&path);
        assert!(result.is_err());
    }
}
