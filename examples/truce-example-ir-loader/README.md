# truce-example-ir-loader

Loads an impulse response off the audio thread with
`truce-sample-loader`.

The IR's path is saved with the session. The editor writes it - with
Browse on macOS and Windows, or a path box on Linux, where there's no
native dialog - and a session restore fills it in. An empty path is no
IR: Clear (or emptying the path box) unloads it. `process()` notices
the path change, claims a new generation, and posts a small request to
the plugin's own loader thread. That thread decodes and resamples the
latest request, drops any result a newer request has superseded, and
hands the rest back through a lock-free queue. `process()` swaps it in
only if its generation is still current, and returns the outgoing IR
to the loader thread to free. `reset()` loads a changed path
synchronously, so the first block after a restore already has it.

Decoding blocks on disk, so it runs on a dedicated thread rather than
truce's shared `BackgroundTask` pool, which a blocked handler would
stall for every truce instance in the host. The audio thread never
allocates, frees or locks: `loading_an_ir_is_realtime_clean` checks
that with `--features rt-paranoid`.

WAV loads by default. Build with `--features symphonia` for AIFF, FLAC,
MP3 and AAC as well; the decoder goes by the file's contents, and the
feature also widens Browse's file filter.

`process()` is a pass-through: no DSP is applied to the loaded buffer.
The example shows the load and swap plumbing only.
