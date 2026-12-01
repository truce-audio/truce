//! Halfband lowpass FIR, cutoff Fs/4: every even offset from the center
//! tap is exactly 0, and the center is 0.5. One design serves both
//! directions. Windowed-sinc (Kaiser), built once at construction.
//!
//! The filter runs polyphase. Upsampling by 2 zero-stuffs its input, so
//! half the products are with zeros, and decimating by 2 discards every
//! other output, so half the outputs needn't be computed. What's left per
//! low-rate sample is one dot product over the nonzero taps plus the
//! center tap's delayed sample: about a quarter of a dense convolution.
//!
//! <https://ccrma.stanford.edu/~jos/sasp/Window_Method_FIR_Filter.html>

// Tap counts and delays never approach 2^32, so the casts are deliberate
// and bounded.
#![allow(clippy::cast_precision_loss, clippy::cast_possible_wrap)]

/// Kaiser window beta for about 80 dB of stopband attenuation
/// (`beta = 0.1102 * (A - 8.7)` for `A > 50`). How much of that a stage
/// reaches, and from which frequency, depends on its length.
///
/// See <https://en.wikipedia.org/wiki/Kaiser_window>.
const KAISER_BETA: f64 = 7.857;

/// Zeroth-order modified Bessel function of the first kind, via its
/// power series. Used by the Kaiser window formula; converges fast for
/// the `x` range Kaiser windows need (`x <= beta <~ 12`), and the
/// loop's early-exit bounds it regardless.
///
/// See <https://en.wikipedia.org/wiki/Bessel_function>.
fn bessel_i0(x: f64) -> f64 {
    let y = x / 2.0;
    let mut term = 1.0_f64;
    let mut sum = 1.0_f64;
    for k in 1..64 {
        term *= (y / f64::from(k)).powi(2);
        sum += term;
        if term < sum * 1e-17 {
            break;
        }
    }
    sum
}

/// The dense taps of a `num_taps` halfband design, as a plain FIR would
/// use them. The polyphase filter keeps only the nonzero ones.
fn design_taps(num_taps: usize) -> Vec<f64> {
    let center = (num_taps - 1) / 2;
    let alpha = center as f64;
    // Constant across the taps; hoisted out of the loop.
    let window_norm = bessel_i0(KAISER_BETA);
    (0..num_taps)
        .map(|n| {
            let k = n as isize - center as isize;
            // h[n] = 0.5 * sinc(k/2). sin(pi*k/2) is 0 for even k,
            // +-1 for odd k mod 4 - integer case analysis avoids
            // f64::sin rounding breaking the exact-zero taps.
            let ideal = if k == 0 {
                0.5
            } else if k % 2 == 0 {
                0.0
            } else {
                let sign = if k.rem_euclid(4) == 1 { 1.0 } else { -1.0 };
                sign / (std::f64::consts::PI * k as f64)
            };
            let ratio = (n as f64 - alpha) / alpha;
            let inside = (1.0 - ratio * ratio).max(0.0);
            ideal * bessel_i0(KAISER_BETA * inside.sqrt()) / window_norm
        })
        .collect()
}

/// `a . b` over equal-length slices, in eight independent lanes so the
/// compiler can vectorize it (a single running sum is a dependency chain
/// it may not reorder).
#[inline]
fn dot(a: &[f32], b: &[f32]) -> f32 {
    let mut lanes = [0.0_f32; 8];
    let (a8, a_rest) = a.as_chunks::<8>();
    let (b8, b_rest) = b.as_chunks::<8>();
    for (x, y) in a8.iter().zip(b8) {
        for l in 0..8 {
            lanes[l] += x[l] * y[l];
        }
    }
    let tail: f32 = a_rest.iter().zip(b_rest).map(|(x, y)| x * y).sum();
    lanes.iter().sum::<f32>() + tail
}

/// The last `len` samples of a stream, readable as one contiguous slice,
/// oldest first. Each sample is written twice, `len` apart, so the window
/// never wraps and reading it needs no modulo.
struct History {
    buf: Vec<f32>,
    /// Where the next sample goes, in `0..len`.
    pos: usize,
}

impl History {
    fn new(len: usize) -> Self {
        Self {
            buf: vec![0.0; 2 * len],
            pos: 0,
        }
    }

    fn len(&self) -> usize {
        self.buf.len() / 2
    }

    /// Append `x` and return the window, oldest first: `window[len - 1]`
    /// is `x`, `window[len - 1 - d]` the sample `d` before it.
    fn push(&mut self, x: f32) -> &[f32] {
        let len = self.len();
        self.buf[self.pos] = x;
        self.buf[self.pos + len] = x;
        self.pos += 1;
        if self.pos == len {
            self.pos = 0;
        }
        &self.buf[self.pos..self.pos + len]
    }

    fn clear(&mut self) {
        self.buf.fill(0.0);
        self.pos = 0;
    }
}

/// One halfband stage, run as an upsampler or a downsampler by 2.
///
/// Its dense taps `c[0..N]` are nonzero only at the center `c[M]`
/// (`M = (N - 1) / 2`, `c[M] = 0.5`) and at offsets an odd distance from
/// it. `N = 4k + 3` makes `M` odd, so those are the even indices
/// `c[0], c[2], ..., c[N - 1]`, which the filter keeps. The design is
/// symmetric, so they read the same in either order.
///
/// An instance keeps one direction's history; use one per direction per
/// stage.
pub struct HalfbandFilter {
    /// The nonzero taps at even indices, `(N + 1) / 2` of them, in `f32`
    /// to match the audio.
    taps: Vec<f32>,
    /// `M`: the dense filter's group delay, in samples at its rate.
    group_delay: u32,
    /// Upsampling: the input. Downsampling: the input's even samples.
    long: History,
    /// Downsampling only: the input's odd samples, which meet just the
    /// center tap.
    odd: History,
}

impl HalfbandFilter {
    /// Designs a halfband lowpass with `num_taps` taps. Allocates; call it
    /// off the audio thread.
    ///
    /// # Panics
    /// Panics unless `num_taps` is 3, 7, 11, ... (`4k + 3`). Any other odd
    /// length only adds two zero taps at the ends.
    #[must_use]
    pub fn design(num_taps: usize) -> Self {
        assert!(
            num_taps % 4 == 3,
            "halfband filter needs 4k + 3 taps (3, 7, 11, ...), got {num_taps}"
        );
        let dense = design_taps(num_taps);
        #[allow(clippy::cast_possible_truncation)] // taps are well inside f32's range
        let taps: Vec<f32> = dense.iter().step_by(2).map(|&c| c as f32).collect();
        let group_delay = (num_taps - 1) / 2;
        Self {
            long: History::new(taps.len()),
            // `odd` is read at delay `(M + 1) / 2`.
            odd: History::new(group_delay.div_ceil(2) + 1),
            taps,
            group_delay: u32::try_from(group_delay).unwrap_or(u32::MAX),
        }
    }

    /// Group delay in samples at the filter's (higher) rate: exact for a
    /// symmetric linear-phase FIR, the center tap's index.
    ///
    /// See <https://en.wikipedia.org/wiki/Group_delay_and_phase_delay>.
    #[must_use]
    pub fn group_delay(&self) -> u32 {
        self.group_delay
    }

    /// Upsample `src` by 2 into `dst` (`2 * src.len()` long): zero-stuff,
    /// lowpass, and scale by 2 for the amplitude zero-stuffing halves.
    ///
    /// Output `2n` is the dot product over the nonzero taps; output
    /// `2n + 1` meets only the center tap, so it is the input delayed.
    ///
    /// <https://www.earlevel.com/main/2010/12/11/a-closer-look-at-upsampling-filters/>
    pub fn upsample(&mut self, src: &[f32], dst: &mut [f32]) {
        debug_assert_eq!(dst.len(), src.len() * 2);
        let center_delay = (self.group_delay as usize - 1) / 2;
        for (&x, out) in src.iter().zip(dst.as_chunks_mut::<2>().0) {
            let window = self.long.push(x);
            out[0] = 2.0 * dot(window, &self.taps);
            out[1] = window[window.len() - 1 - center_delay];
        }
    }

    /// Lowpass `src` and keep every other sample into `dst`
    /// (`src.len() / 2` long), removing what would alias below the new
    /// Nyquist.
    ///
    /// Of each pair, the even sample meets the nonzero taps and the odd
    /// one only the center tap.
    pub fn downsample(&mut self, src: &[f32], dst: &mut [f32]) {
        debug_assert_eq!(src.len(), dst.len() * 2);
        let center_delay = (self.group_delay as usize).div_ceil(2);
        for (pair, out) in src.as_chunks::<2>().0.iter().zip(dst.iter_mut()) {
            let odd = self.odd.push(pair[1]);
            let delayed = odd[odd.len() - 1 - center_delay];
            *out = dot(self.long.push(pair[0]), &self.taps) + 0.5 * delayed;
        }
    }

    /// Clears the filter's history, so the next block starts from
    /// silence. Doesn't allocate.
    pub fn reset(&mut self) {
        self.long.clear();
        self.odd.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The dense convolution the polyphase filter must match.
    fn dense_fir(taps: &[f64], input: &[f64]) -> Vec<f64> {
        (0..input.len())
            .map(|n| {
                taps.iter()
                    .enumerate()
                    .take(n + 1)
                    .map(|(j, &c)| c * input[n - j])
                    .sum()
            })
            .collect()
    }

    fn signal(len: usize) -> Vec<f32> {
        // Deterministic and broadband: a few incommensurate sines.
        (0..len)
            .map(|i| {
                let t = i as f32;
                (0.31 * t).sin() + 0.5 * (1.7 * t).sin() + 0.25 * (2.9 * t).cos()
            })
            .collect()
    }

    #[test]
    #[allow(clippy::float_cmp)] // exact zero is the property under test
    fn odd_offset_taps_are_the_only_nonzero_ones() {
        let dense = design_taps(15);
        let center = 7;
        for (n, &tap) in dense.iter().enumerate() {
            let k = n as isize - center as isize;
            if k != 0 && k % 2 == 0 {
                assert_eq!(tap, 0.0, "tap at offset {k} should be exactly zero");
            } else {
                assert!(tap != 0.0, "tap at offset {k} should be nonzero");
            }
        }
        assert!((dense[center] - 0.5).abs() < 1e-12);
    }

    #[test]
    fn taps_are_symmetric() {
        let dense = design_taps(31);
        let n = dense.len();
        for i in 0..n {
            assert!((dense[i] - dense[n - 1 - i]).abs() < 1e-15);
        }
    }

    #[test]
    fn dc_gain_is_close_to_unity() {
        let sum: f64 = design_taps(31).iter().sum();
        assert!((sum - 1.0).abs() < 1e-3, "DC gain sum = {sum}");
    }

    #[test]
    fn group_delay_matches_center_index() {
        assert_eq!(HalfbandFilter::design(15).group_delay(), 7);
        assert_eq!(HalfbandFilter::design(63).group_delay(), 31);
    }

    #[test]
    #[should_panic(expected = "4k + 3 taps")]
    fn other_lengths_panic() {
        let _ = HalfbandFilter::design(17);
    }

    /// Polyphase upsampling equals zero-stuffing by 2 (scaled by 2) and
    /// running the dense filter.
    #[test]
    fn upsample_matches_the_dense_filter() {
        for taps in [3, 7, 19, 63] {
            let x = signal(200);
            let mut f = HalfbandFilter::design(taps);
            let mut got = vec![0.0; 400];
            f.upsample(&x[..120], &mut got[..240]);
            f.upsample(&x[120..], &mut got[240..]); // across a block edge
            let stuffed: Vec<f64> = x.iter().flat_map(|&s| [2.0 * f64::from(s), 0.0]).collect();
            let want = dense_fir(&design_taps(taps), &stuffed);
            for (i, (g, w)) in got.iter().zip(&want).enumerate() {
                assert!(
                    (f64::from(*g) - w).abs() < 1e-5,
                    "{taps} taps, sample {i}: {g} vs {w}"
                );
            }
        }
    }

    /// Polyphase downsampling equals the dense filter's even outputs.
    #[test]
    fn downsample_matches_the_dense_filter() {
        for taps in [3, 7, 19, 63] {
            let x = signal(400);
            let mut f = HalfbandFilter::design(taps);
            let mut got = vec![0.0; 200];
            f.downsample(&x[..240], &mut got[..120]);
            f.downsample(&x[240..], &mut got[120..]);
            let wide: Vec<f64> = x.iter().map(|&s| f64::from(s)).collect();
            let want: Vec<f64> = dense_fir(&design_taps(taps), &wide)
                .into_iter()
                .step_by(2)
                .collect();
            for (i, (g, w)) in got.iter().zip(&want).enumerate() {
                assert!(
                    (f64::from(*g) - w).abs() < 1e-5,
                    "{taps} taps, sample {i}: {g} vs {w}"
                );
            }
        }
    }

    #[test]
    #[allow(clippy::float_cmp)] // silence in, exact silence out
    fn reset_clears_the_history() {
        let mut f = HalfbandFilter::design(19);
        let mut out = vec![0.0; 64];
        f.upsample(&signal(32), &mut out);
        f.reset();
        f.upsample(&[0.0; 32], &mut out);
        assert!(out.iter().all(|&s| s == 0.0));
    }
}
