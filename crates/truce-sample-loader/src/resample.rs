//! A separate step from decode, so the caller controls when, and
//! whether, resampling runs.
//!
//! Linear interpolation, with no anti-aliasing filter. Upsampling is
//! fine for most uses; downsampling folds whatever lies above the new
//! Nyquist back into the band, so a file with high-frequency content
//! loaded at a lower host rate gains some aliasing. Swap in a proper
//! resampler where that matters.

use std::sync::Arc;

use crate::decode::DecodedAudio;

/// The furthest either way [`resample_linear`] converts: 64x covers
/// 8 kHz to 384 kHz and back, and bounds the output's size.
const MAX_RATIO: f64 = 64.0;

/// A rate [`resample_linear`] can't convert between.
#[derive(Debug, Clone, Copy, PartialEq, thiserror::Error)]
#[error(
    "can't resample from {from} Hz to {to} Hz: both rates must be positive, \
     and within {MAX_RATIO}x of each other"
)]
pub struct InvalidRate {
    pub from: f64,
    pub to: f64,
}

/// Resample every channel to `target_sample_rate` by linear
/// interpolation, without an anti-aliasing filter (see the module docs).
///
/// Returns `decoded` unchanged if its rate already matches.
///
/// # Errors
///
/// [`InvalidRate`] when either rate is zero, negative or not finite, or
/// they're more than 64x apart - a WAV header can declare 0 Hz, and a
/// ratio from it would be infinite.
// `target_sample_rate` is a fixed host value, not a computed float,
// so an exact match means no resampling is needed.
#[allow(clippy::float_cmp)]
pub fn resample_linear(
    decoded: DecodedAudio,
    target_sample_rate: f64,
) -> Result<DecodedAudio, InvalidRate> {
    let (from, to) = (decoded.sample_rate, target_sample_rate);
    let ratio = to / from;
    // With `from` positive, the range check also rules out a zero,
    // negative or non-finite `to`, and a NaN ratio.
    if !(from > 0.0 && (1.0 / MAX_RATIO..=MAX_RATIO).contains(&ratio)) {
        return Err(InvalidRate { from, to });
    }
    if from == to {
        return Ok(decoded);
    }
    let channels = decoded
        .channels
        .iter()
        .map(|ch| Arc::from(interpolate(ch, ratio)))
        .collect();
    Ok(DecodedAudio {
        channels,
        sample_rate: to,
    })
}

/// Resample `input` by `ratio`, interpolating linearly between samples.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn interpolate(input: &[f32], ratio: f64) -> Vec<f32> {
    if input.is_empty() {
        return Vec::new();
    }
    let out_len = ((input.len() as f64) * ratio).round().max(1.0) as usize;
    let last = input.len() - 1;
    (0..out_len)
        .map(|i| {
            let src_pos = i as f64 / ratio;
            let idx = (src_pos.floor() as usize).min(last);
            let frac = (src_pos - idx as f64) as f32;
            let a = input[idx];
            let b = input[(idx + 1).min(last)];
            a + (b - a) * frac
        })
        .collect()
}
