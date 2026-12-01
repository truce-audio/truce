//! Multi-out drums - the reference for declaring auxiliary output buses.
//!
//! `bus_layouts()` declares a stereo **Main** output followed by three
//! mono outputs, **Kick**, **Snare** and **Hat**. Hosts surface each as
//! its own routable output (a separate output bus on CLAP and VST3, an
//! extra output element on AU v2), so every drum can go to its own track
//! while the main output carries the mix. Inside `process`, channels are
//! flat-indexed across buses: `output(0)`/`(1)` is the main L/R, and
//! `output(2)`, `(3)` and `(4)` are the kick, snare and hat outputs.
//!
//! Three small synthesised drums play on MIDI notes 36, 38 and 42. The
//! level knobs set each drum in the main mix only. The auxiliary outputs
//! are pre-fader, like the direct outputs of a drum machine, so routing
//! is easy to verify: turn a knob down and the drum leaves the mix but
//! keeps sounding on its own output.

use std::sync::Arc;

use truce::prelude::*;
use truce_core::bus::{BusLayout, ChannelConfig};
use truce_gui::IntoLayoutEditor;
use truce_gui_types::layout::{GridLayout, knob, widgets};

use MultiOutParamsParamId as P;

#[derive(Params)]
pub struct MultiOutParams {
    #[param(
        name = "Kick",
        range = "linear(0, 1)",
        default = 0.8,
        smooth = "exp(10)"
    )]
    pub kick: FloatParam,
    #[param(
        name = "Snare",
        range = "linear(0, 1)",
        default = 0.8,
        smooth = "exp(10)"
    )]
    pub snare: FloatParam,
    #[param(
        name = "Hat",
        range = "linear(0, 1)",
        default = 0.8,
        smooth = "exp(10)"
    )]
    pub hat: FloatParam,
}

/// Names of the auxiliary outputs, in bus order after Main.
pub const DRUMS: [&str; 3] = ["Kick", "Snare", "Hat"];
/// Where each drum sits in the main mix (0 = left, 1 = right).
const PAN: [f32; 3] = [0.5, 0.4, 0.65];

/// One percussive voice: an exponential envelope over a sine (with a
/// falling pitch) and/or noise.
#[derive(Clone, Copy, Default)]
struct Drum {
    env: f32,
    decay: f32,
    phase: f32,
    freq: f32,
    freq_end: f32,
    glide: f32,
    tone: f32,
    noise: f32,
    last_noise: f32,
    highpass: bool,
}

impl Drum {
    fn trigger(&mut self, which: usize, sr: f32) {
        let k = |secs: f32| (-1.0 / (secs * sr)).exp();
        *self = match which {
            0 => Drum {
                freq: 150.0,
                freq_end: 48.0,
                glide: k(0.03),
                decay: k(0.25),
                tone: 1.0,
                ..Drum::default()
            },
            1 => Drum {
                freq: 190.0,
                freq_end: 180.0,
                glide: k(0.05),
                decay: k(0.12),
                tone: 0.3,
                noise: 0.5,
                ..Drum::default()
            },
            _ => Drum {
                decay: k(0.04),
                noise: 0.6,
                highpass: true,
                ..Drum::default()
            },
        };
        self.env = 1.0;
    }

    fn next(&mut self, sr: f32, rng: &mut u32) -> f32 {
        if self.env < 1e-5 {
            self.env = 0.0;
            return 0.0;
        }
        self.freq = self.freq_end + (self.freq - self.freq_end) * self.glide;
        self.phase = (self.phase + self.freq / sr).fract();
        *rng ^= *rng << 13;
        *rng ^= *rng >> 17;
        *rng ^= *rng << 5;
        // Top 16 bits as a bipolar sample (exact in f32).
        let white = f32::from((*rng >> 16) as u16) / 32_768.0 - 1.0;
        let noise = if self.highpass {
            let d = white - self.last_noise;
            self.last_noise = white;
            0.5 * d
        } else {
            white
        };
        let s = self.tone * (self.phase * std::f32::consts::TAU).sin() + self.noise * noise;
        let out = s * self.env;
        self.env *= self.decay;
        out
    }
}

#[derive(Default)]
pub struct MultiOutState {
    drums: [Drum; 3],
    sample_rate: f32,
    rng: u32,
}

pub struct MultiOut;

impl PluginLogic for MultiOut {
    type Params = MultiOutParams;
    type DspState = MultiOutState;

    fn bus_layouts() -> Vec<BusLayout> {
        // Main first: hosts treat the first output bus as the main one.
        let mut layout = BusLayout::new().with_output("Main", ChannelConfig::Stereo);
        for name in DRUMS {
            layout = layout.with_output(name, ChannelConfig::Mono);
        }
        vec![layout]
    }

    fn reset(state: &mut MultiOutState, _params: &MultiOutParams, config: &AudioConfig) {
        #[allow(clippy::cast_possible_truncation)]
        let sr = config.sample_rate as f32;
        state.sample_rate = sr;
        state.drums = [Drum::default(); 3];
        state.rng = 0x1234_5678;
    }

    fn process(
        state: &mut MultiOutState,
        params: &MultiOutParams,
        buffer: &mut AudioBuffer,
        events: &EventList,
        _context: &mut ProcessContext,
    ) -> ProcessStatus {
        let outs = buffer.num_output_channels();
        // A host that leaves the auxiliary buses out hands us only the
        // main channels; never write past what it gave.
        let with_aux = outs >= 2 + DRUMS.len();
        let sr = state.sample_rate;
        let mut next_event = 0;
        for i in 0..buffer.num_samples() {
            while let Some(event) = events.get(next_event) {
                if event.sample_offset as usize > i {
                    break;
                }
                if let EventBody::NoteOn { note, velocity, .. } = event.body
                    && velocity > 0
                    && let Some(d) = [36, 38, 42].iter().position(|&n| n == note)
                {
                    state.drums[d].trigger(d, sr);
                }
                next_event += 1;
            }
            let levels = [params.kick.read(), params.snare.read(), params.hat.read()];
            let (mut l, mut r) = (0.0f32, 0.0f32);
            for d in 0..DRUMS.len() {
                let s = state.drums[d].next(sr, &mut state.rng);
                if with_aux {
                    buffer.output(2 + d)[i] = s;
                }
                let m = s * levels[d];
                l += m * (1.0 - PAN[d]);
                r += m * PAN[d];
            }
            buffer.output(0)[i] = l;
            if outs > 1 {
                buffer.output(1)[i] = r;
            }
        }
        if state.drums.iter().all(|d| d.env == 0.0) {
            ProcessStatus::Tail(0)
        } else {
            ProcessStatus::Normal
        }
    }

    fn editor(params: Arc<MultiOutParams>) -> Box<dyn Editor> {
        GridLayout::build(vec![widgets(vec![
            knob(P::Kick, "Kick"),
            knob(P::Snare, "Snare"),
            knob(P::Hat, "Hat"),
        ])])
        .with_title("MULTI-OUT")
        .into_editor(&params)
    }
}

truce::plugin! {
    logic: MultiOut,
    params: MultiOutParams,
}

truce::enable_rt_paranoid!();

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use truce_test::driver;

    fn peak(x: &[f32]) -> f32 {
        x.iter().fold(0.0, |m, v| m.max(v.abs()))
    }

    #[test]
    fn info_is_valid() {
        truce_test::assert_valid_info::<Plugin>();
        truce_test::assert_bus_config_instrument::<Plugin>();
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
    fn declares_main_then_aux_outputs() {
        let layout = <MultiOut as PluginLogic>::bus_layouts()
            .into_iter()
            .next()
            .unwrap();
        assert_eq!(layout.outputs.len(), 4, "main + three auxiliary outputs");
        assert_eq!(layout.outputs[0].channels.channel_count(), 2);
        for (bus, name) in layout.outputs[1..].iter().zip(DRUMS) {
            assert_eq!(bus.name, name);
            assert_eq!(bus.channels.channel_count(), 1);
        }
        assert_eq!(layout.total_output_channels(), 5);
    }

    /// Each drum reaches its own output and nobody else's.
    #[test]
    fn each_drum_has_its_own_output() {
        for (d, note) in [36u8, 38, 42].into_iter().enumerate() {
            let r = driver!(Plugin)
                .duration(Duration::from_millis(100))
                .script(|s| s.note_on(note, 1.0))
                .run();
            assert_eq!(r.output.len(), 5, "driver should run all five channels");
            assert!(
                peak(&r.output[0]) > 0.01,
                "{} missing from the mix",
                DRUMS[d]
            );
            for (aux, name) in DRUMS.iter().enumerate() {
                let p = peak(&r.output[2 + aux]);
                if aux == d {
                    assert!(p > 0.05, "{name} output silent");
                } else {
                    assert!(p == 0.0, "{} leaked into the {name} output", DRUMS[d]);
                }
            }
        }
    }

    /// The level knobs act on the mix only; the auxiliary outputs are pre-fader.
    #[test]
    fn aux_outputs_are_pre_fader() {
        // Set before the run, so the level smoother starts at zero.
        let r = driver!(Plugin)
            .set_param(P::Snare, 0.0)
            .duration(Duration::from_millis(100))
            .script(|s| s.note_on(38, 1.0))
            .run();
        assert!(
            peak(&r.output[0]) < 1e-6 && peak(&r.output[1]) < 1e-6,
            "snare in the mix with its level at zero"
        );
        assert!(
            peak(&r.output[3]) > 0.05,
            "snare output should not follow the level knob"
        );
    }

    #[test]
    fn process_is_allocation_free() {
        assert!(
            truce_core::rt::is_active(),
            "run with --features rt-paranoid"
        );
        truce_test::assert_no_audio_alloc(|| {
            driver!(Plugin)
                .duration(Duration::from_millis(80))
                .script(|s| {
                    s.note_on(36, 1.0);
                    s.note_on(38, 0.8);
                    s.wait_ms(20);
                    s.set_param(P::Hat, 0.3);
                    s.note_on(42, 1.0);
                })
                .run()
        });
    }
}
