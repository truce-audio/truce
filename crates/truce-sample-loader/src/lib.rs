//! [`decode_file`] and [`resample_linear`] decode and resample audio
//! files for truce plugins, off the audio thread.
//!
//! `hound` decodes WAV by default; the `symphonia` feature adds
//! AIFF, FLAC, MP3, and AAC-in-MP4. [`resample_linear`] is a separate
//! step so callers control when, and whether, it runs.
//!
//! CAUTION: never call these from `process()`. Both allocate, and
//! decoding blocks on disk I/O, so neither is real-time safe. Call them
//! from a thread of the plugin's own, not truce's shared
//! `BackgroundTask` pool: a handler blocked on a disk read stalls every
//! truce instance's background work. See
//! `examples/truce-example-ir-loader` for the full pattern - a loader
//! thread decodes, and the audio thread swaps the result in lock-free.

pub mod decode;
pub mod resample;

pub use decode::{DecodeError, DecodedAudio, decode_file};
pub use resample::{InvalidRate, resample_linear};
