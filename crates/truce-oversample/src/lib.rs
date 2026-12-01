//! Halfband-cascade oversampling for waveshapers: upsample ->
//! nonlinearity -> downsample, at a fixed 2x, 4x or 8x. Each factor of
//! two is one halfband stage (see [`filter`]), run polyphase.
//!
//! The stages are sized for audio: flat to 0.42 of the sample rate
//! (20 kHz at 48 kHz) within 0.01 dB through the whole up-and-down chain,
//! and about 76 dB down from 0.58 of it, where an image or alias would
//! land back below 0.42.
//!
//! <https://en.wikipedia.org/wiki/Oversampling>,
//! <https://dspguru.com/dsp/faqs/multirate/resampling/>.

pub mod filter;

pub use filter::HalfbandFilter;

/// An oversampling factor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Factor {
    X2,
    X4,
    X8,
}

impl Factor {
    /// The rate multiple: 2, 4 or 8.
    #[must_use]
    pub const fn ratio(self) -> usize {
        1 << self.stages()
    }

    /// Halfband stages per direction: one per factor of two.
    const fn stages(self) -> usize {
        match self {
            Self::X2 => 1,
            Self::X4 => 2,
            Self::X8 => 3,
        }
    }
}

/// Taps per halfband stage, outermost (base rate <-> 2x) first. The
/// outer stage does the hard work: its transition band sits around the
/// base rate's Nyquist. Each inner stage only has to reject images
/// above the band the outer one already limited, so it can be shorter.
const STAGE_TAPS: [usize; 3] = [63, 19, 15];

/// A delay of a few samples at the oversampled rate, so the chain's
/// latency is a whole number of base-rate samples.
struct Pad {
    buf: Vec<f32>,
    pos: usize,
}

impl Pad {
    fn process(&mut self, block: &mut [f32]) {
        if self.buf.is_empty() {
            return;
        }
        for s in block {
            std::mem::swap(s, &mut self.buf[self.pos]);
            self.pos = (self.pos + 1) % self.buf.len();
        }
    }

    fn clear(&mut self) {
        self.buf.fill(0.0);
        self.pos = 0;
    }
}

/// Upsample -> nonlinearity -> downsample at a fixed factor.
///
/// Not `PluginLogic`-aware by design. A plugin builds it off the audio
/// thread, calls [`Self::prepare`] from its `reset` (where allocating is
/// allowed), [`Self::process_block`] from `process`, and reports
/// [`Self::latency_samples`] from its `latency` hook. To switch factors
/// without a reset, build one per factor and [`Self::reset`] the one
/// being switched to.
pub struct Oversampler {
    factor: Factor,
    /// Outermost stage first.
    up_stages: Vec<HalfbandFilter>,
    /// Innermost stage first, mirroring the upsampling order.
    down_stages: Vec<HalfbandFilter>,
    pad: Pad,
    /// The chain's latency at the base rate, padding included.
    latency: u32,
    /// Ping-pong scratch buffers for the cascade. Both sized to
    /// `max_block_size * ratio` in [`Self::prepare`], never resized in
    /// [`Self::process_block`].
    buf_a: Vec<f32>,
    buf_b: Vec<f32>,
}

impl Oversampler {
    /// Builds the stages for `factor`. Allocates; call it off the audio
    /// thread.
    #[must_use]
    pub fn new(factor: Factor) -> Self {
        let taps = &STAGE_TAPS[..factor.stages()];
        let up_stages: Vec<HalfbandFilter> =
            taps.iter().map(|&t| HalfbandFilter::design(t)).collect();
        let down_stages = taps
            .iter()
            .rev()
            .map(|&t| HalfbandFilter::design(t))
            .collect();

        // Each stage delays by its group delay at its own (higher) rate,
        // once up and once down. In samples at the top rate, the stage
        // `s` below it (1-based from the outside) counts `2^(stages - s)`
        // times over. Pad the total to a multiple of the ratio so the
        // latency is a whole number of base-rate samples.
        let ratio = 1u32 << factor.stages();
        let top_rate_delay: u32 = up_stages
            .iter()
            .zip(0..)
            .map(|(stage, s)| 2 * stage.group_delay() * (ratio >> (s + 1)))
            .sum();
        let pad = (ratio - top_rate_delay % ratio) % ratio;
        let latency = (top_rate_delay + pad) / ratio;

        Self {
            factor,
            up_stages,
            down_stages,
            pad: Pad {
                buf: vec![0.0; pad as usize],
                pos: 0,
            },
            latency,
            buf_a: Vec::new(),
            buf_b: Vec::new(),
        }
    }

    /// The configured oversampling factor.
    #[must_use]
    pub fn factor(&self) -> Factor {
        self.factor
    }

    /// Sizes the scratch buffers for blocks up to `max_block_size` and
    /// clears every stage's history. Allocates, so call it from a plugin's
    /// `reset` (which receives the host's max block size for exactly this
    /// purpose), never from `process`.
    pub fn prepare(&mut self, max_block_size: usize) {
        let cap = max_block_size * self.factor.ratio();
        self.buf_a.clear();
        self.buf_a.resize(cap, 0.0);
        self.buf_b.clear();
        self.buf_b.resize(cap, 0.0);
        self.reset();
    }

    /// Clears every stage's history, so the next block starts from
    /// silence. Doesn't allocate, so it's safe in `process` - say, when
    /// switching to this oversampler from another factor's.
    pub fn reset(&mut self) {
        for stage in self.up_stages.iter_mut().chain(&mut self.down_stages) {
            stage.reset();
        }
        self.pad.clear();
    }

    /// The chain's delay in base-rate samples: the stages' group delays,
    /// padded up to a whole sample. Exact. Feed it to
    /// `PluginLogic::latency`.
    ///
    /// <https://en.wikipedia.org/wiki/Group_delay_and_phase_delay>
    #[must_use]
    pub fn latency_samples(&self) -> u32 {
        self.latency
    }

    /// Runs `block` through upsample -> `nonlinearity` -> downsample in
    /// place. `nonlinearity` receives the block at `ratio` times the rate
    /// and length, and can be a no-op (`|_| {}`) to exercise just the
    /// resampling, as this crate's transparency tests do.
    ///
    /// # Panics
    /// Panics if `block.len() * ratio` exceeds the capacity
    /// [`Self::prepare`] was last called with.
    pub fn process_block(&mut self, block: &mut [f32], mut nonlinearity: impl FnMut(&mut [f32])) {
        let ratio = self.factor.ratio();
        let n = block.len();
        let total = n * ratio;
        assert!(
            total <= self.buf_a.len(),
            "block of {n} samples * {ratio} exceeds the capacity prepare() was called with \
             ({} samples). Call prepare(max_block_size) with a large enough size first",
            self.buf_a.len() / ratio,
        );

        let Self {
            up_stages,
            down_stages,
            pad,
            buf_a,
            buf_b,
            ..
        } = self;

        // Upsample cascade, ping-ponging through buf_a/buf_b.
        let mut cur_len = n * 2;
        up_stages[0].upsample(block, &mut buf_a[..cur_len]);
        let mut in_a = true;
        for stage in up_stages.iter_mut().skip(1) {
            let next_len = cur_len * 2;
            if in_a {
                stage.upsample(&buf_a[..cur_len], &mut buf_b[..next_len]);
            } else {
                stage.upsample(&buf_b[..cur_len], &mut buf_a[..next_len]);
            }
            in_a = !in_a;
            cur_len = next_len;
        }
        debug_assert_eq!(cur_len, total);

        // The nonlinearity at the oversampled rate, then the padding delay.
        let hi = if in_a {
            &mut buf_a[..total]
        } else {
            &mut buf_b[..total]
        };
        nonlinearity(hi);
        pad.process(hi);

        // Downsample cascade, mirroring the upsampling order.
        for stage in down_stages.iter_mut() {
            let next_len = cur_len / 2;
            if in_a {
                stage.downsample(&buf_a[..cur_len], &mut buf_b[..next_len]);
            } else {
                stage.downsample(&buf_b[..cur_len], &mut buf_a[..next_len]);
            }
            in_a = !in_a;
            cur_len = next_len;
        }
        debug_assert_eq!(cur_len, n);

        block.copy_from_slice(if in_a { &buf_a[..n] } else { &buf_b[..n] });
    }
}

#[cfg(test)]
mod tests {
    // Sample indices and test signals: small, bounded casts.
    #![allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]

    use super::*;

    const FACTORS: [Factor; 3] = [Factor::X2, Factor::X4, Factor::X8];
    const SAMPLE_RATE: f64 = 48_000.0;

    fn sine(freq: f64, len: usize) -> Vec<f32> {
        (0..len)
            .map(|i| (std::f64::consts::TAU * freq * i as f64 / SAMPLE_RATE).sin() as f32)
            .collect()
    }

    /// Peak of `block` after the cascade's startup transient.
    fn settled_peak(block: &[f32], os: &Oversampler) -> f32 {
        let warmup = 4 * os.latency_samples() as usize;
        block[warmup..].iter().fold(0.0_f32, |m, s| m.max(s.abs()))
    }

    #[test]
    fn ratio_and_stages() {
        assert_eq!(Factor::X2.ratio(), 2);
        assert_eq!(Factor::X4.ratio(), 4);
        assert_eq!(Factor::X8.ratio(), 8);
        for factor in FACTORS {
            let os = Oversampler::new(factor);
            assert_eq!(os.factor(), factor);
            assert_eq!(os.up_stages.len(), factor.stages());
        }
    }

    /// An impulse comes out as a single peak exactly `latency_samples`
    /// later, at every factor - the padding makes the latency whole.
    #[test]
    fn impulse_peaks_at_the_reported_latency() {
        for factor in FACTORS {
            let mut os = Oversampler::new(factor);
            os.prepare(128);
            let mut block = vec![0.0_f32; 128];
            block[0] = 1.0;
            os.process_block(&mut block, |_| {});
            let (peak_idx, &peak) = block
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
                .expect("non-empty block");
            assert_eq!(peak_idx, os.latency_samples() as usize, "{factor:?}");
            assert!(peak > 0.9, "{factor:?}: peak {peak}");
        }
    }

    /// With a pass-through nonlinearity, sines across the audio band come
    /// back at full level and in phase, shifted by the latency: the
    /// stages are flat to 20 kHz at 48 kHz.
    #[test]
    fn round_trip_is_flat_to_20_khz() {
        let n = 4800;
        for factor in FACTORS {
            for freq in [100.0, 1_000.0, 10_000.0, 15_000.0, 18_000.0, 20_000.0] {
                let mut os = Oversampler::new(factor);
                os.prepare(n);
                let input = sine(freq, n);
                let mut block = input.clone();
                os.process_block(&mut block, |_| {});

                let gain_db = 20.0 * settled_peak(&block, &os).log10();
                assert!(
                    gain_db.abs() < 0.02,
                    "{factor:?} at {freq} Hz: {gain_db} dB"
                );

                let latency = os.latency_samples() as usize;
                let max_err = block[4 * latency..]
                    .iter()
                    .zip(&input[3 * latency..])
                    .fold(0.0_f32, |m, (out, inp)| m.max((out - inp).abs()));
                assert!(max_err < 0.005, "{factor:?} at {freq} Hz: error {max_err}");
            }
        }
    }

    /// What the nonlinearity puts above the base rate's band is removed
    /// on the way down rather than folded back: a tone at 0.6 of the base
    /// rate, generated at the oversampled rate, is about 76 dB down after
    /// downsampling.
    #[test]
    fn content_above_the_base_band_is_rejected() {
        let n = 4800;
        for factor in FACTORS {
            let ratio = factor.ratio() as f64;
            let mut os = Oversampler::new(factor);
            os.prepare(n);
            let mut block = vec![0.0_f32; n];
            os.process_block(&mut block, |hi| {
                for (i, s) in hi.iter_mut().enumerate() {
                    *s = (std::f64::consts::TAU * 0.6 * i as f64 / ratio).sin() as f32;
                }
            });
            let level_db = 20.0 * settled_peak(&block, &os).log10();
            assert!(level_db < -74.0, "{factor:?}: alias at {level_db} dB");
        }
    }

    /// `reset` returns the chain to silence without reallocating.
    #[test]
    #[allow(clippy::float_cmp)] // silence in, exact silence out
    fn reset_clears_every_stage() {
        for factor in FACTORS {
            let mut os = Oversampler::new(factor);
            os.prepare(256);
            let mut block = sine(1_000.0, 256);
            os.process_block(&mut block, |_| {});
            os.reset();
            let mut silence = vec![0.0_f32; 256];
            os.process_block(&mut silence, |_| {});
            assert!(silence.iter().all(|&s| s == 0.0), "{factor:?}");
        }
    }

    #[test]
    #[should_panic(expected = "exceeds the capacity")]
    fn a_block_past_the_prepared_size_panics() {
        let mut os = Oversampler::new(Factor::X2);
        os.prepare(16);
        os.process_block(&mut [0.0; 32], |_| {});
    }
}
