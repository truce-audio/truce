//! Series saturator: drive → tanh soft-clip → make-up gain.
//!
//! Exercises `truce_simd::math::tanh_block` in series with two
//! gain stages. Demonstrates how to compose `ops::*` and `math::*`
//! through scratch buffers when the chain has more than one stage.
//!
//! Fast path (smoothers converged): scalar drive / output linear
//! constants, two `gain_block` calls around a single `tanh_block`.
//!
//! Slow path (smoothing in progress): vectorize the dB → linear
//! envelope via `math::db_to_linear_block`, then apply the chain
//! per channel via `mul_block` (per-sample envelope) instead of
//! `gain_block` (scalar).
//!
//! `Oversample` runs the tanh stage through [`truce_oversample`] to
//! curb aliasing from the nonlinearity. Every factor's chain is built in
//! `reset`, so a change - from the dropdown, automation or a restored
//! state - switches chains on the next block. The latency follows, and
//! the host picks it up (CLAP re-reads it after every block and asks for
//! a restart when it changes).

use truce::prelude::*;
use truce_gui::IntoLayoutEditor;
use truce_gui_types::layout::{GridLayout, dropdown, knob, meter, widgets};
use truce_oversample::{Factor, Oversampler};
use truce_simd::{math, ops};

use SaturateParamsParamId as P;
use std::sync::Arc;

/// Oversampling factor for the tanh stage. `ParamEnum` derives
/// `Clone` / `Copy` / `PartialEq`.
#[derive(ParamEnum)]
pub enum OversampleFactor {
    #[name = "Off"]
    Off,
    #[name = "2x"]
    X2,
    #[name = "4x"]
    X4,
    #[name = "8x"]
    X8,
}

impl OversampleFactor {
    /// The oversampler factor, or `None` for `Off`.
    fn factor(self) -> Option<Factor> {
        match self {
            Self::Off => None,
            Self::X2 => Some(Factor::X2),
            Self::X4 => Some(Factor::X4),
            Self::X8 => Some(Factor::X8),
        }
    }
}

/// One channel's oversamplers, one per factor, so switching needs no
/// allocation.
pub struct Chains([Oversampler; 3]);

impl Chains {
    fn new(max_block_size: usize) -> Self {
        Self([Factor::X2, Factor::X4, Factor::X8].map(|factor| {
            let mut os = Oversampler::new(factor);
            os.prepare(max_block_size);
            os
        }))
    }

    fn get_mut(&mut self, factor: Factor) -> &mut Oversampler {
        &mut self.0[factor as usize]
    }

    fn get(&self, factor: Factor) -> &Oversampler {
        &self.0[factor as usize]
    }
}

#[derive(Params)]
pub struct SaturateParams {
    #[param(
        name = "Drive",
        range = "linear(0, 36)",
        default = 6.0,
        unit = "dB",
        smooth = "exp(10)"
    )]
    pub drive: FloatParam,

    #[param(
        name = "Output",
        range = "linear(-24, 6)",
        unit = "dB",
        smooth = "exp(10)"
    )]
    pub output: FloatParam,

    #[param(name = "Oversample", short_name = "OS", default = 0)]
    pub oversample: EnumParam<OversampleFactor>,

    #[meter]
    pub meter_left: MeterSlot,

    #[meter]
    pub meter_right: MeterSlot,
}

/// Descriptor; the SIMD scratch lives in [`SaturateDsp`], sized in `reset`.
pub struct Saturate;

/// Per-instance SIMD scratch, sized to the host's max block in `reset`.
/// `sx` holds the driven input, `sy` holds `tanh(sx)`; the three-stage
/// chain (drive -> tanh -> output) can't alias the audio output with the
/// tanh input, so a distinct scratch pair is the cleanest shape.
#[derive(Default)]
pub struct SaturateDsp {
    sx: Vec<f32>,
    sy: Vec<f32>,
    drive_db: Vec<f32>,
    output_db: Vec<f32>,
    drive_lin_buf: Vec<f32>,
    output_lin_buf: Vec<f32>,
    /// Each channel's oversamplers (independent filter state), built in
    /// `reset`.
    chains: Vec<Chains>,
    /// The factor `process` last ran at, which `latency` reports.
    active: Option<Factor>,
    /// `tanh_block` reads one slice and writes another, so the
    /// oversampled block is copied here first. `max_block_size * 8` long.
    os_scratch: Vec<f32>,
}

/// Stereo cap (default bus layout).
const MAX_CHANNELS: usize = 2;

/// `sy = tanh(sx)`, oversampled when `oversampler` is set. Both paths
/// use the same SIMD `tanh_block`, so they differ only by the
/// oversampling.
fn apply_tanh(
    oversampler: Option<&mut Oversampler>,
    scratch: &mut [f32],
    sy: &mut [f32],
    sx: &[f32],
) {
    match oversampler {
        Some(os) => {
            sy.copy_from_slice(sx);
            os.process_block(sy, |hi| {
                let src = &mut scratch[..hi.len()];
                src.copy_from_slice(hi);
                math::tanh_block(hi, src);
            });
        }
        None => math::tanh_block(sy, sx),
    }
}

/// Channel `ch`'s oversampler at `active`, or `None` when it's off.
fn oversampler(
    chains: &mut [Chains],
    active: Option<Factor>,
    ch: usize,
) -> Option<&mut Oversampler> {
    active.and_then(|factor| chains.get_mut(ch).map(|c| c.get_mut(factor)))
}

/// Switch to the oversampling factor `params` selects, clearing the
/// history of the chains it switches to so they don't replay audio from
/// when they last ran.
fn select_factor(state: &mut SaturateDsp, params: &SaturateParams) {
    let wanted = params.oversample.value().factor();
    if wanted == state.active {
        return;
    }
    if let Some(factor) = wanted {
        for chains in &mut state.chains {
            chains.get_mut(factor).reset();
        }
    }
    state.active = wanted;
}

impl PluginLogic for Saturate {
    type Params = SaturateParams;
    type DspState = SaturateDsp;

    fn reset(state: &mut SaturateDsp, params: &SaturateParams, config: &AudioConfig) {
        for buf in [
            &mut state.sx,
            &mut state.sy,
            &mut state.drive_db,
            &mut state.output_db,
            &mut state.drive_lin_buf,
            &mut state.output_lin_buf,
        ] {
            buf.clear();
            buf.resize(config.max_block_size, 0.0);
        }

        state.os_scratch.clear();
        state
            .os_scratch
            .resize(config.max_block_size * Factor::X8.ratio(), 0.0);
        state.chains = (0..MAX_CHANNELS)
            .map(|_| Chains::new(config.max_block_size))
            .collect();
        state.active = params.oversample.value().factor();
    }

    fn process(
        state: &mut SaturateDsp,
        params: &SaturateParams,
        buffer: &mut AudioBuffer,
        _events: &EventList,
        context: &mut ProcessContext,
    ) -> ProcessStatus {
        select_factor(state, params);
        let SaturateDsp {
            chains,
            active,
            os_scratch,
            ..
        } = state;

        if !params.drive.is_smoothing() && !params.output.is_smoothing() {
            // Fast path: constant drive + output gains.
            let drive_lin = db_to_linear(params.drive.value());
            let output_lin = db_to_linear(params.output.value());

            for ch in 0..buffer.channels() {
                let (inp, out) = buffer.io(ch);
                let n = inp.len();
                let sx = &mut state.sx[..n];
                let sy = &mut state.sy[..n];
                ops::scale_block(sx, inp, drive_lin); // sx = inp * drive
                apply_tanh(oversampler(chains, *active, ch), os_scratch, sy, sx); // sy = tanh(sx)
                ops::scale_block(out, sy, output_lin); // out = sy * output
            }
        } else {
            // Slow path: per-sample drive + output envelopes.
            // `read_into` advances each smoother by exactly `n`, so the
            // value doesn't step at the next block edge.
            let n = buffer.num_samples();
            params.drive.read_into(&mut state.drive_db[..n]);
            params.output.read_into(&mut state.output_db[..n]);
            math::db_to_linear_block(&mut state.drive_lin_buf[..n], &state.drive_db[..n]);
            math::db_to_linear_block(&mut state.output_lin_buf[..n], &state.output_db[..n]);

            for ch in 0..buffer.channels() {
                let (inp, out) = buffer.io(ch);
                let nn = inp.len();
                let drive_lin = &state.drive_lin_buf[..nn];
                let output_lin = &state.output_lin_buf[..nn];
                let sx = &mut state.sx[..nn];
                let sy = &mut state.sy[..nn];
                ops::mul_block(sx, inp, drive_lin); // sx = inp * drive
                apply_tanh(oversampler(chains, *active, ch), os_scratch, sy, sx); // sy = tanh(sx)
                ops::mul_block(out, sy, output_lin); // out = sy * output
            }
        }

        if buffer.num_output_channels() >= 1 {
            context.set_meter(P::MeterLeft, buffer.output_peak(0));
        }
        if buffer.num_output_channels() >= 2 {
            context.set_meter(P::MeterRight, buffer.output_peak(1));
        }

        ProcessStatus::Normal
    }

    /// The active factor's latency; every channel's is the same.
    fn latency(state: &SaturateDsp) -> u32 {
        match (state.active, state.chains.first()) {
            (Some(factor), Some(chains)) => chains.get(factor).latency_samples(),
            _ => 0,
        }
    }

    fn editor(params: Arc<SaturateParams>) -> Box<dyn Editor> {
        GridLayout::build(vec![widgets(vec![
            knob(P::Drive, "Drive").at(0, 0),
            knob(P::Output, "Output").at(0, 1),
            dropdown(P::Oversample, "Oversample").at(0, 2),
            meter(&[P::MeterLeft, P::MeterRight], "Level")
                .at(1, 0)
                .rows(2),
        ])])
        .with_title("SATURATE")
        .into_editor(&params)
    }
}

truce::plugin! {
    logic: Saturate,
    params: SaturateParams,
}

truce::enable_rt_paranoid!();

#[cfg(test)]
mod tests {
    use super::*;
    use truce::core::plugin::PluginRuntime;

    #[test]
    fn process_is_allocation_free() {
        use std::time::Duration;
        use truce_test::{InputSource, assert_no_audio_alloc, driver};
        assert_no_audio_alloc(|| {
            driver!(Plugin)
                .duration(Duration::from_millis(40))
                .input(InputSource::Constant(0.25))
                .script(|s| {
                    s.set_param(P::Drive, 0.9);
                    s.wait_ms(15);
                    s.set_param(P::Drive, 0.1);
                    s.wait_ms(15);
                })
                .run()
        });
    }

    #[test]
    fn large_block_processes_full_buffer() {
        use std::time::Duration;
        use truce_test::{InputSource, assertions, driver};
        // A block larger than the former hard-coded 1024 scratch. The whole
        // block must be written, not truncated at 1024 samples.
        let result = driver!(Plugin)
            .block_size(2048)
            .duration(Duration::from_millis(100))
            .input(InputSource::Constant(0.5))
            .run();
        assertions::assert_no_nans(&result);
        let ch0 = &result.output[0];
        assert!(ch0.len() >= 2048);
        assert!(
            ch0[1024..2048].iter().all(|&s| s != 0.0),
            "output past 1024 samples was not processed"
        );
    }

    #[test]
    fn info_is_valid() {
        truce_test::assert_valid_info::<Plugin>();
    }

    #[test]
    fn renders_nonzero_output() {
        use std::time::Duration;
        use truce_test::{InputSource, assertions, driver};
        let result = driver!(Plugin)
            .duration(Duration::from_millis(12))
            .input(InputSource::Constant(0.3))
            .run();
        assertions::assert_nonzero(&result);
        assertions::assert_no_nans(&result);
    }

    #[test]
    fn has_editor() {
        truce_test::assert_has_editor::<Plugin>();
    }

    #[test]
    fn state_round_trips() {
        truce_test::assert_state_round_trip::<Plugin>();
    }

    #[test]
    fn param_defaults_match() {
        truce_test::assert_param_defaults_match::<Plugin>();
    }

    #[test]
    fn param_normalized_clamped() {
        truce_test::assert_param_normalized_clamped::<Plugin>();
    }

    #[test]
    fn param_normalized_roundtrip() {
        truce_test::assert_param_normalized_roundtrip::<Plugin>();
    }

    #[test]
    fn no_duplicate_param_ids() {
        truce_test::assert_no_duplicate_param_ids::<Plugin>();
    }

    /// Drive a 0.5 DC signal: with default drive (+6 dB) and
    /// output (0 dB), the tanh stage saturates well below ±1, so
    /// the output should land somewhere in (0.5, 1.0) and never
    /// clip. Smoke test for the chain order.
    #[test]
    fn output_stays_in_range() {
        use std::time::Duration;
        use truce_test::{InputSource, assertions, driver};
        let result = driver!(Plugin)
            .duration(Duration::from_millis(50))
            .input(InputSource::Constant(0.5))
            .run();
        assertions::assert_no_nans(&result);
        assertions::assert_peak_below(&result, 1.0);
        assertions::assert_nonzero(&result);
    }

    /// The `Oversample` param's normalized value for `factor`.
    #[allow(clippy::cast_precision_loss)] // a handful of variants
    fn oversample_normalized(factor: OversampleFactor) -> f64 {
        factor.to_index() as f64 / (OversampleFactor::variant_count() - 1) as f64
    }

    /// Selects `factor` the way a host does - by setting the param, with
    /// no `reset` after it - so the switch has to happen in `process`.
    fn set_oversample(plugin: &mut Plugin, factor: OversampleFactor) {
        plugin.params().oversample.set_value(factor);
    }

    #[test]
    fn oversample_process_is_allocation_free() {
        use std::time::Duration;
        use truce_test::{InputSource, assert_no_audio_alloc, driver};
        assert_no_audio_alloc(|| {
            driver!(Plugin)
                .duration(Duration::from_millis(40))
                .input(InputSource::Constant(0.25))
                .script(|s| {
                    // Switching factors mid-stream mustn't allocate either.
                    s.set_param(P::Oversample, oversample_normalized(OversampleFactor::X4));
                    s.wait_ms(15);
                    s.set_param(P::Oversample, oversample_normalized(OversampleFactor::X8));
                    s.wait_ms(15);
                })
                .run()
        });
    }

    /// A param change switches the oversampling on the next block, with
    /// no reset in between, and the latency follows it.
    #[test]
    fn oversample_switches_without_a_reset() {
        use std::time::Duration;
        use truce_test::driver;
        let result = driver!(Plugin)
            .duration(Duration::from_millis(20))
            .script(|s| {
                s.wait_ms(5);
                s.set_param(P::Oversample, oversample_normalized(OversampleFactor::X4));
            })
            .run();
        assert_eq!(
            result.plugin.latency(),
            Oversampler::new(Factor::X4).latency_samples()
        );
    }

    /// Oversampling doesn't change the level of what tanh passes in-band:
    /// a driven DC input settles to the same output as with it off.
    #[test]
    fn oversampled_dc_matches_off() {
        use std::time::Duration;
        use truce_test::{InputSource, driver};
        let settled = |factor| {
            let result = driver!(Plugin)
                .duration(Duration::from_millis(50))
                .input(InputSource::Constant(0.5))
                .setup(move |p, _| set_oversample(p, factor))
                .run();
            *result.output[0].last().expect("output")
        };
        let off = settled(OversampleFactor::Off);
        for factor in [
            OversampleFactor::X2,
            OversampleFactor::X4,
            OversampleFactor::X8,
        ] {
            let level = settled(factor);
            assert!(
                (level - off).abs() < 1e-3,
                "factor {}: {level} vs {off} off",
                factor.to_index()
            );
        }
    }

    /// tanh bounds the oversampled signal to +-1, but the downsampling
    /// lowpass doesn't keep that bound: removing a clipped wave's upper
    /// harmonics overshoots its flat top (Gibbs). A hard-driven sine comes
    /// out a little above 1 - so the bound tested here is loose.
    #[test]
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)] // test tone
    fn oversampled_driven_sine_overshoots_only_slightly() {
        use std::time::Duration;
        use truce_test::{InputSource, assertions, driver};
        for factor in [
            OversampleFactor::X2,
            OversampleFactor::X4,
            OversampleFactor::X8,
        ] {
            let result = driver!(Plugin)
                .duration(Duration::from_millis(50))
                .input(InputSource::Generator(Box::new(|i, sample_rate| {
                    (0.5 * (std::f64::consts::TAU * 5_000.0 * i as f64 / sample_rate).sin()) as f32
                })))
                .setup(move |p, _| {
                    set_oversample(p, factor);
                    p.params().drive.set_value(24.0);
                })
                .run();
            assertions::assert_no_nans(&result);
            assertions::assert_peak_below(&result, 1.25);
            assertions::assert_nonzero(&result);
        }
    }

    #[test]
    fn latency_matches_selected_factor() {
        use std::time::Duration;
        use truce_test::driver;
        for factor in [
            OversampleFactor::Off,
            OversampleFactor::X2,
            OversampleFactor::X4,
            OversampleFactor::X8,
        ] {
            let expected = factor
                .factor()
                .map_or(0, |f| Oversampler::new(f).latency_samples());
            // Post-run `plugin` is the driver's actual instance, so
            // `.latency()` reads the same path a host's PDC query would.
            let result = driver!(Plugin)
                .duration(Duration::from_millis(5))
                .setup(move |p, _| set_oversample(p, factor))
                .run();
            assert_eq!(
                result.plugin.latency(),
                expected,
                "factor index {}",
                factor.to_index()
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn gui_screenshot_macos() {
        truce_test::screenshot!(Plugin, "screenshots/block_saturate_default_macos.png").run();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn gui_screenshot_linux() {
        truce_test::screenshot!(Plugin, "screenshots/block_saturate_default_linux.png")
            .pixel_threshold(2)
            .run();
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn gui_screenshot_windows() {
        truce_test::screenshot!(Plugin, "screenshots/block_saturate_default_windows.png")
            .pixel_threshold(2)
            .run();
    }
}
