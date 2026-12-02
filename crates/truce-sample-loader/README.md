# truce-sample-loader

`decode_file` and `resample_linear` decode and resample audio files for
truce plugins, off the audio thread.

`decode_file` reads a file into a `DecodedAudio`: per-channel `f32`
samples, deinterleaved, plus the file's native sample rate. The file's
contents pick the decoder, not its extension. `hound` reads WAV by
default; enable the `symphonia` feature for AIFF, FLAC, MP3, and AAC in
MP4. MP3's encoder delay and padding are trimmed when the file has a
Xing/LAME header, which most encoders write; without one they stay.
AAC's aren't trimmed: decoded AAC starts with the encoder's priming
silence (1,024 to 2,112 frames). For an impulse response that's added
latency, so prefer WAV, FLAC, or a tagged MP3.

`resample_linear` is a separate step, so the caller controls when
resampling happens, and whether it happens at all. It interpolates
linearly with no anti-aliasing filter: fine for upsampling, but
downsampling folds content above the new Nyquist back into the band.
Use a proper resampler where that matters. It refuses a zero or
non-finite rate (a WAV header can declare 0 Hz) rather than divide by it.

Neither function is real-time safe: both allocate, and decoding blocks
on disk I/O. Call them from a thread of your plugin's own, not from
`process()` and not from truce's shared `BackgroundTask` pool - a pool
handler blocked on a disk read stalls background work for every truce
instance in the host. `examples/truce-example-ir-loader` shows the
pattern: a loader thread decodes the latest requested file, and the
audio thread swaps the result in lock-free.

```rust,ignore
let decoded = truce_sample_loader::decode_file(path)?;
let resampled = truce_sample_loader::resample_linear(decoded, host_sample_rate)?;
```
