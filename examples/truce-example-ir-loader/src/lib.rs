//! Off-audio-thread IR loading.
//!
//! The IR's path is a `#[persist]` field: the editor writes it (Browse,
//! or the path box on Linux) and a session restore fills it. `process()`
//! notices it change, claims a new generation and asks the plugin's own
//! loader thread for it. That thread decodes the latest request only,
//! drops a result a newer request has superseded, and hands the rest to
//! `process()` through a lock-free queue, tagged with its generation, so
//! a stale IR never swaps in.
//!
//! Decoding blocks on disk, so it runs on a dedicated thread rather than
//! truce's shared `BackgroundTask` pool, where a blocked handler would
//! stall every truce instance's background work. Only the audio thread
//! (and `reset`, while it isn't running) claims generations, and it
//! never allocates: it hashes the path to notice a change instead of
//! copying it, and posts a `Copy` request.
//!
//! `process()` is pass-through only; convolution is a future example.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::mem;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_queue::ArrayQueue;
use truce::core::custom_state::{PersistField, StateCursor};
use truce::prelude::*;
use truce_core::editor::PluginContext;
use truce_egui::theme::{HEADER_BG, HEADER_TEXT};
use truce_egui::{EditorUi, EguiEditor};
use truce_font::JETBRAINS_MONO;

use IrLoaderParamsParamId as P;

const WINDOW_W: u32 = 360;
const WINDOW_H: u32 = 160;

/// How long the loader thread sleeps when nothing wakes it, so a missed
/// wake-up costs at most this much latency.
const LOADER_IDLE: Duration = Duration::from_millis(100);

// --- Parameters ---

#[derive(Params)]
pub struct IrLoaderParams {
    /// While set, a changed `ir_file_path` is not picked up. Audio
    /// still passes through; there is no DSP to bypass.
    #[param(name = "Bypass", default = 0)]
    pub bypass: BoolParam,

    /// Loaded IR's sample count, so the editor and tests can see a
    /// swap without reaching into `DspState`.
    #[meter]
    pub meter_loaded_samples: MeterSlot,

    #[persist = "ir_file_path"]
    pub ir_file_path: IrPath,

    /// `#[skip]`, not a parameter: the loader thread's side of the
    /// handoff, shared with it by `Arc`.
    #[skip]
    pub loader: Arc<LoaderShared>,
}

/// The IR file's path. Shared, so the loader thread reads it itself and
/// the audio thread never has to copy it.
#[derive(Default)]
pub struct IrPath(Arc<RwLock<String>>);

impl IrPath {
    #[must_use]
    pub fn get(&self) -> String {
        self.0.read().map(|p| p.clone()).unwrap_or_default()
    }

    pub fn set(&self, path: &str) {
        if let Ok(mut p) = self.0.write() {
            p.clear();
            p.push_str(path);
        }
    }
}

impl PersistField for IrPath {
    fn persist_write(&self, buf: &mut Vec<u8>) {
        (*self.0).persist_write(buf);
    }

    fn persist_read(&self, cursor: &mut StateCursor) {
        (*self.0).persist_read(cursor);
    }
}

// --- Shared state ---

pub struct LoaderShared {
    /// Loader -> audio: the latest decoded IR.
    ready: ArrayQueue<DecodedIr>,
    /// Audio -> loader: IRs swapped out or arrived stale, freed on the
    /// loader thread.
    discard: ArrayQueue<Vec<Arc<[f32]>>>,
    /// The generation last requested (by `process` or `reset`); 0 is
    /// none.
    wanted: AtomicU64,
    /// The host rate the latest request decodes for.
    wanted_rate: AtomicCell<f64>,
    /// The generation last handled, by the loader or by `reset`'s
    /// synchronous load; the loader works while it trails `wanted`.
    done: AtomicU64,
    /// How the latest handled request ended, for the editor.
    status: AtomicCell<Status>,
}

impl Default for LoaderShared {
    fn default() -> Self {
        Self {
            ready: ArrayQueue::new(1),
            discard: ArrayQueue::new(4),
            wanted: AtomicU64::new(0),
            wanted_rate: AtomicCell::new(44_100.0),
            done: AtomicU64::new(0),
            status: AtomicCell::new(Status::default()),
        }
    }
}

impl LoaderShared {
    /// Whether a request is still being decoded.
    pub fn loading(&self) -> bool {
        self.wanted.load(Ordering::Acquire) != self.done.load(Ordering::Acquire)
    }

    /// Why the latest request failed, if it did. A failure a newer
    /// request has superseded isn't reported.
    pub fn error(&self) -> Option<LoadError> {
        let status = self.status.load();
        (status.generation == self.wanted.load(Ordering::Acquire))
            .then_some(status.error)
            .flatten()
    }
}

struct DecodedIr {
    channels: Vec<Arc<[f32]>>,
    generation: u64,
}

/// How a request ended.
#[derive(Copy, Clone, Debug, Default)]
struct Status {
    generation: u64,
    error: Option<LoadError>,
}

/// `Copy` version of the load failures, for the `AtomicCell` status cell.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum LoadError {
    Io,
    UnsupportedFormat,
    Corrupt,
    SampleRate,
    /// A failure `truce-sample-loader` added after this example was
    /// written (`DecodeError` is `#[non_exhaustive]`).
    Other,
}

impl LoadError {
    fn label(self) -> &'static str {
        match self {
            LoadError::Io => "File not found or unreadable",
            LoadError::UnsupportedFormat => "Unsupported audio format",
            LoadError::Corrupt => "Corrupt or malformed audio file",
            LoadError::SampleRate => "Sample rate can't be converted",
            LoadError::Other => "The file couldn't be loaded",
        }
    }
}

impl From<&truce_sample_loader::DecodeError> for LoadError {
    fn from(e: &truce_sample_loader::DecodeError) -> Self {
        match e {
            truce_sample_loader::DecodeError::Io(_) => LoadError::Io,
            truce_sample_loader::DecodeError::UnsupportedFormat(_) => LoadError::UnsupportedFormat,
            truce_sample_loader::DecodeError::Corrupt(_) => LoadError::Corrupt,
            _ => LoadError::Other,
        }
    }
}

/// Decode `path` and resample it to `sample_rate`. Blocks on disk and
/// allocates: loader thread and `reset` only. An empty path is no IR:
/// loading it unloads the current one.
fn load(path: &str, sample_rate: f64) -> Result<Vec<Arc<[f32]>>, LoadError> {
    if path.is_empty() {
        return Ok(Vec::new());
    }
    let decoded =
        truce_sample_loader::decode_file(Path::new(path)).map_err(|e| LoadError::from(&e))?;
    truce_sample_loader::resample_linear(decoded, sample_rate)
        .map(|d| d.channels)
        .map_err(|_| LoadError::SampleRate)
}

/// The extensions Browse offers: WAV under its usual names, and the
/// formats the `symphonia` feature adds. Decoding goes by the file's
/// contents, so this only filters the dialog.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn ir_extensions() -> Vec<&'static str> {
    let mut extensions = vec!["wav", "wave", "bwf"];
    if cfg!(feature = "symphonia") {
        extensions.extend(["aif", "aiff", "flac", "mp3", "m4a", "mp4"]);
    }
    extensions
}

/// A hash of `path`, so `process` can notice it change without copying
/// it. Hashing a `str` doesn't allocate.
fn path_hash(path: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    path.hash(&mut hasher);
    hasher.finish()
}

// --- Loader thread ---

/// The plugin's own thread for decoding. Joined when the DSP state drops,
/// so it never outlives the plugin's code.
pub struct LoaderThread {
    /// This thread's own stop flag - not one in the params, which outlive
    /// the state: a hot reload drops the old state and builds a new one
    /// over the same params, and a flag the old one set there would stop
    /// the new thread too.
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl LoaderThread {
    fn spawn(shared: Arc<LoaderShared>, path: Arc<RwLock<String>>) -> Self {
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_shutdown = Arc::clone(&shutdown);
        let handle = thread::Builder::new()
            .name("truce-ir-loader".into())
            .spawn(move || run_loader(&shared, &path, &thread_shutdown))
            .expect("spawn the IR loader thread");
        Self {
            shutdown,
            handle: Some(handle),
        }
    }

    /// Wake the thread. Doesn't allocate or block; fine on the audio
    /// thread.
    fn wake(&self) {
        if let Some(handle) = &self.handle {
            handle.thread().unpark();
        }
    }
}

impl Drop for LoaderThread {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.wake();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// The loader thread: free what the audio thread hands back, then
/// decode the latest request, if one is outstanding.
fn run_loader(shared: &LoaderShared, path: &RwLock<String>, shutdown: &AtomicBool) {
    while !shutdown.load(Ordering::Acquire) {
        while shared.discard.pop().is_some() {}

        let generation = shared.wanted.load(Ordering::Acquire);
        // `>=`, not `==`: `reset` raises `done` just before `wanted`, and
        // in between there's nothing to do either.
        if shared.done.load(Ordering::Acquire) >= generation {
            thread::park_timeout(LOADER_IDLE);
            continue;
        }
        let sample_rate = shared.wanted_rate.load();
        let path = path.read().map(|p| p.clone()).unwrap_or_default();
        let result = load(&path, sample_rate);

        // Deliver before marking it done, so `loading()` stays true until
        // the result is in `ready` - never a moment with neither. A result
        // a newer request superseded while it decoded is dropped here,
        // off the audio thread.
        if shared.wanted.load(Ordering::Acquire) == generation {
            shared.status.store(Status {
                generation,
                error: result.as_ref().err().copied(),
            });
            if let Ok(channels) = result {
                // Displaces an older IR `process` hasn't taken yet, which
                // drops here.
                let _ = shared.ready.force_push(DecodedIr {
                    channels,
                    generation,
                });
            }
        }
        // `fetch_max`: `reset` may have marked a newer generation done
        // while this one decoded, and `done` mustn't move back to it.
        shared.done.fetch_max(generation, Ordering::AcqRel);
    }
}

// --- Plugin ---

/// Stateless; DSP state lives in [`IrLoaderDspState`].
pub struct IrLoader;

pub struct IrLoaderDspState {
    /// The live IR. Empty = nothing loaded; `process()` must not index
    /// into it then.
    ir: Vec<Arc<[f32]>>,
    /// The generation last claimed. Only this state's owner (the audio
    /// thread, or `reset` while it isn't running) claims one.
    generation: u64,
    /// Hash of the path last requested.
    path_hash: u64,
    /// The rate the live IR was resampled to.
    sample_rate: f64,
    /// Spawned by `init` (or `reset`, for a state built by `Default`).
    loader: Option<LoaderThread>,
}

impl Default for IrLoaderDspState {
    fn default() -> Self {
        Self {
            ir: Vec::new(),
            generation: 0,
            path_hash: path_hash(""),
            sample_rate: 0.0,
            loader: None,
        }
    }
}

impl IrLoaderDspState {
    /// Attach to `params`' loader state: start this state's loader thread,
    /// and continue the generations the params have seen. A hot reload
    /// builds a fresh state over params that already counted some; from 0,
    /// every new request would trail them and stay "loading" forever.
    fn ensure_loader(&mut self, params: &IrLoaderParams) {
        let shared = &params.loader;
        self.generation = self
            .generation
            .max(shared.wanted.load(Ordering::Acquire))
            .max(shared.done.load(Ordering::Acquire));
        if self.loader.is_none() {
            self.loader = Some(LoaderThread::spawn(
                Arc::clone(&params.loader),
                Arc::clone(&params.ir_file_path.0),
            ));
        }
    }

    fn wake_loader(&self) {
        if let Some(loader) = &self.loader {
            loader.wake();
        }
    }

    /// Claim a generation and post it to the loader. Wait-free and
    /// allocation-free.
    fn request(&mut self, shared: &LoaderShared, sample_rate: f64) -> u64 {
        self.generation += 1;
        shared.wanted_rate.store(sample_rate);
        shared.wanted.store(self.generation, Ordering::Release);
        self.generation
    }

    /// Claim a generation that the caller loads itself (`reset`). It's
    /// marked done before it's published, so the loader never sees it
    /// outstanding and decodes the same file a second time - and its
    /// claim still makes any result in flight stale.
    fn claim_for_sync_load(&mut self, shared: &LoaderShared, sample_rate: f64) -> u64 {
        self.generation += 1;
        shared.done.fetch_max(self.generation, Ordering::AcqRel);
        shared.wanted_rate.store(sample_rate);
        shared.wanted.store(self.generation, Ordering::Release);
        self.generation
    }
}

impl PluginLogic for IrLoader {
    type Params = IrLoaderParams;
    type DspState = IrLoaderDspState;

    fn init(params: &IrLoaderParams, _cx: &InitContext) -> IrLoaderDspState {
        let mut state = IrLoaderDspState::default();
        state.ensure_loader(params);
        state
    }

    /// Off the audio thread: load synchronously if the path or rate
    /// changed, so the first block after a restore isn't stale.
    fn reset(state: &mut IrLoaderDspState, params: &IrLoaderParams, config: &AudioConfig) {
        state.ensure_loader(params);
        let shared = &params.loader;
        let path = params.ir_file_path.get();
        let hash = path_hash(&path);
        let rate_changed = config.sample_rate.to_bits() != state.sample_rate.to_bits();
        if hash == state.path_hash && !rate_changed {
            return;
        }
        // The new generation makes any result in flight stale; drop one
        // already delivered here, where freeing it is fine.
        let generation = state.claim_for_sync_load(shared, config.sample_rate);
        while shared.ready.pop().is_some() {}
        state.path_hash = hash;
        state.sample_rate = config.sample_rate;

        // An empty path loads as no IR, unloading the current one.
        let error = match load(&path, config.sample_rate) {
            Ok(ir) => {
                state.ir = ir;
                None
            }
            Err(e) => {
                // The live IR was resampled for the old rate; keeping it
                // would play it at the wrong speed.
                if rate_changed {
                    state.ir = Vec::new();
                }
                Some(e)
            }
        };
        shared.status.store(Status { generation, error });
    }

    fn process(
        state: &mut IrLoaderDspState,
        params: &IrLoaderParams,
        buffer: &mut AudioBuffer,
        _events: &EventList,
        context: &mut ProcessContext,
    ) -> ProcessStatus {
        let shared = &params.loader;

        // Take a delivered IR, swapping the current one out to be freed
        // on the loader thread - or the delivered one itself, if a newer
        // request superseded it. Only when the discard queue has room:
        // this thread is its only producer, so the push below can't fail
        // and drop (free) a buffer here.
        if !shared.discard.is_full()
            && let Some(ready) = shared.ready.pop()
        {
            let outgoing = if ready.generation == state.generation {
                mem::replace(&mut state.ir, ready.channels)
            } else {
                ready.channels
            };
            let _ = shared.discard.push(outgoing);
            state.wake_loader();
        }

        // A new path - or none, which unloads the IR: request it.
        // `try_read` never blocks; a busy lock just retries next block.
        if !params.bypass.value()
            && let Ok(path) = params.ir_file_path.0.try_read()
        {
            let hash = path_hash(&path);
            drop(path);
            if hash != state.path_hash {
                state.path_hash = hash;
                state.request(shared, context.sample_rate);
                state.wake_loader();
            }
        }

        // Pass-through only; no DSP runs here.
        for ch in 0..buffer.channels() {
            let (inp, out) = buffer.io(ch);
            out.copy_from_slice(inp);
        }

        let loaded_samples = state.ir.first().map_or(0, |ch| ch.len());
        #[allow(clippy::cast_precision_loss)]
        context.set_meter(P::MeterLoadedSamples, loaded_samples as f32);

        ProcessStatus::Normal
    }

    fn editor(params: Arc<IrLoaderParams>) -> Box<dyn Editor> {
        Box::new(
            EguiEditor::with_ui(params.clone(), (WINDOW_W, WINDOW_H), IrLoaderUi::default())
                .with_visuals(truce_egui::theme::dark())
                .with_font(JETBRAINS_MONO),
        )
    }
}

// --- Editor ---

/// The editor only writes the path; `process()` notices the change and
/// requests the load, so the audio thread stays the only one claiming
/// generations.
#[derive(Default)]
struct IrLoaderUi {
    /// Linux edit buffer (no native dialog there).
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    edit_buf: String,
    /// The open file dialog's thread, if one is open: one at a time.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    dialog: Option<JoinHandle<()>>,
}

impl IrLoaderUi {
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    fn sync_path(&mut self, ctx: &PluginContext<IrLoaderParams>) {
        self.edit_buf = ctx.params().ir_file_path.get();
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[allow(clippy::unused_self)]
    fn sync_path(&mut self, _ctx: &PluginContext<IrLoaderParams>) {}

    /// Browse: an off-thread file dialog (rfd's picker panics on this
    /// thread) that writes the chosen path. A click while one is open
    /// does nothing. Clear empties the path, which unloads the IR.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn path_picker(&mut self, ui: &mut egui::Ui, ctx: &PluginContext<IrLoaderParams>) {
        let open = self.dialog.as_ref().is_some_and(|d| !d.is_finished());
        let has_path = ctx
            .params()
            .ir_file_path
            .0
            .read()
            .is_ok_and(|p| !p.is_empty());
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!open, egui::Button::new("Browse..."))
                .clicked()
            {
                let params = ctx.params().clone();
                self.dialog = Some(thread::spawn(move || {
                    if let Some(path) = rfd::FileDialog::new()
                        .add_filter("Audio", &ir_extensions())
                        .pick_file()
                    {
                        params.ir_file_path.set(&path.display().to_string());
                    }
                }));
            }
            if ui
                .add_enabled(has_path, egui::Button::new("Clear"))
                .clicked()
            {
                ctx.params().ir_file_path.set("");
            }
        });
    }

    /// No native dialog on Linux: type the path and press Enter.
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    fn path_picker(&mut self, ui: &mut egui::Ui, ctx: &PluginContext<IrLoaderParams>) {
        ui.label("IR file path (no native dialog on this platform):");
        ui.add_space(4.0);
        let response = ui.add(
            egui::TextEdit::singleline(&mut self.edit_buf)
                .hint_text("/path/to/impulse.wav")
                .desired_width(f32::INFINITY),
        );
        if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            ctx.params().ir_file_path.set(&self.edit_buf);
        }
    }
}

impl EditorUi<IrLoaderParams> for IrLoaderUi {
    fn opened(&mut self, ctx: &PluginContext<IrLoaderParams>) {
        self.sync_path(ctx);
    }

    fn state_changed(&mut self, ctx: &PluginContext<IrLoaderParams>) {
        self.sync_path(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &PluginContext<IrLoaderParams>) {
        egui::Panel::top("header")
            .exact_size(30.0)
            .frame(egui::Frame::NONE.fill(HEADER_BG))
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.add_space(10.0);
                    ui.label(
                        egui::RichText::new("IR LOADER")
                            .size(14.0)
                            .color(HEADER_TEXT)
                            .strong(),
                    );
                });
            });

        egui::CentralPanel::default()
            .frame(egui::Frame::central_panel(ui.style()).inner_margin(12.0))
            .show(ui, |ui| {
                let mut bypassed = ctx.params().bypass.value();
                if ui.checkbox(&mut bypassed, "Bypass").changed() {
                    ctx.automate(P::Bypass, if bypassed { 1.0 } else { 0.0 });
                }
                ui.add_space(4.0);

                self.path_picker(ui, ctx);

                ui.add_space(8.0);
                let loader = &ctx.params().loader;
                if loader.loading() {
                    ui.label("Loading...");
                } else if let Some(err) = loader.error() {
                    ui.colored_label(egui::Color32::from_rgb(220, 90, 90), err.label());
                } else {
                    let loaded_samples = ctx.get_meter(P::MeterLoadedSamples);
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    if loaded_samples > 0.0 {
                        ui.label(format!("Loaded: {} samples", loaded_samples as u32));
                    } else {
                        ui.label("No IR loaded");
                    }
                }
            });
    }
}

truce::plugin! {
    logic: IrLoader,
    params: IrLoaderParams,
}

// No-op without `--features rt-paranoid`; gates the audio-alloc tests below.
truce::enable_rt_paranoid!();

#[cfg(test)]
// Fixture rates are exact literals, so exact comparison is fine.
#[allow(clippy::float_cmp)]
mod tests {
    use super::*;
    use std::time::Instant;

    const RATE: f64 = 48_000.0;

    fn fixture_path() -> String {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/test_ir.wav")
            .display()
            .to_string()
    }

    fn write_wav(path: &Path, sample_rate: u32, samples: &[f32]) {
        let spec = hound::WavSpec {
            channels: 1,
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

    /// A runner and the params it processes, at 48 kHz.
    struct Rig {
        params: IrLoaderParams,
        runner: truce_test::BlockRunner<IrLoader>,
    }

    impl Rig {
        fn new() -> Self {
            Self::new_over(IrLoaderParams::new())
        }

        /// A runner with a fresh DSP state over existing `params`.
        fn new_over(params: IrLoaderParams) -> Self {
            let runner = truce_test::BlockRunner::<IrLoader>::new(&params).sample_rate(RATE);
            Self { params, runner }
        }

        fn block(&mut self) {
            let input = [0.0f32; 64];
            let inputs: [&[f32]; 2] = [&input, &input];
            self.runner
                .run(&self.params, &inputs, &EventList::with_capacity(0));
        }

        /// Process blocks until the loader has handled the latest request
        /// and its result, if any, has been taken. Panics after 5 s.
        fn settle(&mut self) {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                self.block();
                let loader = &self.params.loader;
                if !loader.loading() && loader.ready.is_empty() {
                    return;
                }
                assert!(Instant::now() < deadline, "the loader never settled");
                thread::sleep(Duration::from_millis(1));
            }
        }

        fn ir_len(&self) -> Option<usize> {
            self.runner.state().ir.first().map(|ch| ch.len())
        }
    }

    #[test]
    fn info_is_valid() {
        truce_test::assert_valid_info::<Plugin>();
    }

    #[test]
    fn has_editor() {
        truce_test::assert_has_editor::<Plugin>();
    }

    #[test]
    fn editor_lifecycle() {
        truce_test::assert_editor_lifecycle::<Plugin>();
    }

    #[test]
    fn state_round_trips() {
        truce_test::assert_state_round_trip::<Plugin>();
    }

    #[test]
    fn bus_config_effect() {
        truce_test::assert_bus_config_effect::<Plugin>();
    }

    #[test]
    fn param_count_matches() {
        truce_test::assert_param_count_matches::<Plugin>();
    }

    #[test]
    fn corrupt_state_no_crash() {
        truce_test::assert_corrupt_state_no_crash::<Plugin>();
    }

    #[test]
    fn renders_nonzero_output() {
        use truce_test::{InputSource, assertions, driver};

        let result = driver!(Plugin)
            .duration(Duration::from_millis(50))
            .input(InputSource::Constant(0.5))
            .run();
        assertions::assert_no_nans(&result);
        assertions::assert_nonzero(&result);
    }

    /// One 64-frame block through `process` inside an `RtSection`, as a
    /// host's audio thread runs it, so the rt-paranoid checker watches
    /// `process` alone - not the harness's own buffers around it.
    fn process_rt(state: &mut IrLoaderDspState, params: &IrLoaderParams) {
        let input = [0.0f32; 64];
        let inputs: [&[f32]; 2] = [&input, &input];
        let (mut left, mut right) = ([0.0f32; 64], [0.0f32; 64]);
        let mut outputs: [&mut [f32]; 2] = [&mut left, &mut right];
        let transport = TransportInfo::default();
        let events = EventList::with_capacity(0);
        let mut out_events = EventList::with_capacity(16);
        // SAFETY: the input and output buffers are disjoint locals that
        // outlive the `AudioBuffer`.
        let mut buffer = unsafe { AudioBuffer::from_slices(&inputs, &mut outputs, 64) };
        let mut context = ProcessContext::new(&transport, RATE, 64, &mut out_events);
        let _rt = truce::core::rt::RtSection::enter();
        IrLoader::process(state, params, &mut buffer, &events, &mut context);
    }

    /// Noticing a new path, requesting it, swapping the decoded IR in and
    /// discarding a stale one neither allocate, free nor lock on the
    /// audio thread. Checked with `--features rt-paranoid`.
    #[test]
    fn loading_an_ir_is_realtime_clean() {
        let params = IrLoaderParams::new();
        let mut state = IrLoader::init(&params, &InitContext::new(None));
        IrLoader::reset(&mut state, &params, &AudioConfig::new(RATE, 64));
        params.ir_file_path.set(&fixture_path());

        truce_test::assert_realtime_clean(|| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while state.ir.is_empty() {
                assert!(Instant::now() < deadline, "the IR never loaded");
                process_rt(&mut state, &params);
                thread::sleep(Duration::from_millis(1));
            }
            let _ = params.loader.ready.force_push(DecodedIr {
                channels: vec![Arc::from(vec![0.0_f32; 10])],
                generation: state.generation - 1,
            });
            process_rt(&mut state, &params);
        });
        assert_eq!(state.ir.first().map(|ch| ch.len()), Some(4_800));
    }

    /// The fixture, set as the path, reaches the live IR through the
    /// loader thread.
    #[test]
    fn fixture_loads_end_to_end() {
        let decoded = truce_sample_loader::decode_file(Path::new(&fixture_path())).unwrap();
        assert_eq!(decoded.sample_rate, RATE);
        assert_eq!(decoded.channels[0].len(), 4_800);

        let mut rig = Rig::new();
        rig.params.ir_file_path.set(&fixture_path());
        rig.settle();
        assert_eq!(rig.ir_len(), Some(4_800));
        assert_eq!(rig.params.loader.error(), None);
    }

    /// A missing file doesn't panic, swaps nothing in, and reports why.
    #[test]
    fn missing_file_surfaces_error_no_panic() {
        let mut rig = Rig::new();
        rig.params
            .ir_file_path
            .set("/nonexistent/path/does-not-exist.wav");
        rig.settle();
        assert_eq!(rig.ir_len(), None);
        assert_eq!(rig.params.loader.error(), Some(LoadError::Io));
    }

    /// Paths changed faster than the loader decodes: only the last one's
    /// IR lands, and a failure from a superseded one isn't reported.
    #[test]
    fn the_latest_path_wins() {
        let dir = tempfile::tempdir().unwrap();
        let short = dir.path().join("short.wav");
        let long = dir.path().join("long.wav");
        write_wav(&short, 48_000, &vec![0.0; 2_400]);
        write_wav(&long, 48_000, &vec![0.0; 4_800]);

        let mut rig = Rig::new();
        for path in [&short, &dir.path().join("missing.wav"), &long] {
            rig.params.ir_file_path.set(&path.display().to_string());
            rig.block();
        }
        rig.settle();
        assert_eq!(rig.ir_len(), Some(4_800));
        assert_eq!(rig.params.loader.error(), None);
    }

    /// An IR delivered for a superseded generation never swaps in; it goes
    /// back to the loader to be freed.
    #[test]
    fn a_stale_delivery_is_discarded() {
        let mut rig = Rig::new();
        rig.params.ir_file_path.set(&fixture_path());
        rig.settle();

        let stale: Arc<[f32]> = Arc::from(vec![0.0_f32; 10]);
        let _ = rig.params.loader.ready.force_push(DecodedIr {
            channels: vec![stale],
            generation: rig.runner.state().generation - 1,
        });
        rig.block();
        assert_eq!(rig.ir_len(), Some(4_800));
        assert!(rig.params.loader.ready.is_empty());
    }

    /// `reset` loads a restored path synchronously, so the first block
    /// already has it.
    #[test]
    fn reset_loads_synchronously() {
        let params = IrLoaderParams::new();
        params.ir_file_path.set(&fixture_path());
        let mut state = IrLoader::init(&params, &InitContext::new(None));
        IrLoader::reset(&mut state, &params, &AudioConfig::new(RATE, 64));
        assert_eq!(state.ir.first().map(|ch| ch.len()), Some(4_800));
        assert!(!params.loader.loading());
    }

    /// Clearing the path - from the editor or a restored session with no
    /// IR - unloads the IR, through `process` and through `reset`.
    #[test]
    fn clearing_the_path_unloads_the_ir() {
        let mut rig = Rig::new();
        rig.params.ir_file_path.set(&fixture_path());
        rig.settle();
        assert_eq!(rig.ir_len(), Some(4_800));
        rig.params.ir_file_path.set("");
        rig.settle();
        assert_eq!(rig.ir_len(), None);

        let params = IrLoaderParams::new();
        params.ir_file_path.set(&fixture_path());
        let mut state = IrLoader::init(&params, &InitContext::new(None));
        IrLoader::reset(&mut state, &params, &AudioConfig::new(RATE, 64));
        assert_eq!(state.ir.len(), 1);
        params.ir_file_path.set("");
        IrLoader::reset(&mut state, &params, &AudioConfig::new(RATE, 64));
        assert_eq!(state.ir.len(), 0);
    }

    /// `reset` loads its generation itself, so the loader must never see
    /// it outstanding - or it decodes the file a second time and hands
    /// over a duplicate IR.
    #[test]
    fn a_sync_load_is_never_outstanding() {
        let params = IrLoaderParams::new();
        let mut state = IrLoaderDspState::default();
        let shared = &params.loader;
        state.claim_for_sync_load(shared, RATE);
        assert!(!shared.loading());
        // A request still is, until the loader handles it.
        state.request(shared, RATE);
        assert!(shared.loading());
        state.claim_for_sync_load(shared, RATE);
        assert!(!shared.loading());
    }

    /// A reload at a new rate that fails - the file is gone - drops the
    /// IR resampled for the old rate rather than play it at the wrong
    /// speed.
    #[test]
    fn a_failed_reload_at_a_new_rate_drops_the_old_ir() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ir.wav");
        write_wav(&path, 48_000, &vec![0.0; 4_800]);
        let params = IrLoaderParams::new();
        params.ir_file_path.set(&path.display().to_string());
        let mut state = IrLoader::init(&params, &InitContext::new(None));
        IrLoader::reset(&mut state, &params, &AudioConfig::new(RATE, 64));
        assert_eq!(state.ir.first().map(|ch| ch.len()), Some(4_800));

        std::fs::remove_file(&path).unwrap();
        IrLoader::reset(&mut state, &params, &AudioConfig::new(96_000.0, 64));
        assert_eq!(state.ir.len(), 0);
        assert_eq!(params.loader.error(), Some(LoadError::Io));
    }

    /// A hot reload drops the DSP state and builds a new one over the same
    /// params. The new state's loader runs, and its requests are newer
    /// than the old state's, so a new path loads.
    #[test]
    fn a_state_rebuilt_over_the_same_params_still_loads() {
        let params = IrLoaderParams::new();
        params.ir_file_path.set(&fixture_path());
        let mut state = IrLoader::init(&params, &InitContext::new(None));
        IrLoader::reset(&mut state, &params, &AudioConfig::new(RATE, 64));
        assert_eq!(state.ir.len(), 1);
        drop(state);

        let mut rig = Rig::new_over(params);
        let dir = tempfile::tempdir().unwrap();
        let other = dir.path().join("other.wav");
        write_wav(&other, 48_000, &vec![0.0; 2_400]);
        rig.params.ir_file_path.set(&other.display().to_string());
        rig.settle();
        assert_eq!(rig.ir_len(), Some(2_400));
        assert!(!rig.params.loader.loading());
    }

    /// The IR is resampled to the host's rate: the 48 kHz fixture's
    /// 4 800 samples become 4 410 at 44.1 kHz.
    #[test]
    fn the_ir_is_resampled_to_the_host_rate() {
        let params = IrLoaderParams::new();
        params.ir_file_path.set(&fixture_path());
        let mut state = IrLoader::init(&params, &InitContext::new(None));
        IrLoader::reset(&mut state, &params, &AudioConfig::new(44_100.0, 64));
        assert_eq!(state.ir.first().map(|ch| ch.len()), Some(4_410));
        // A rate change reloads at the new rate.
        IrLoader::reset(&mut state, &params, &AudioConfig::new(96_000.0, 64));
        assert_eq!(state.ir.first().map(|ch| ch.len()), Some(9_600));
    }

    /// A rate the resampler refuses is reported, not a panic.
    #[test]
    fn an_unusable_rate_is_reported() {
        let params = IrLoaderParams::new();
        params.ir_file_path.set(&fixture_path());
        let mut state = IrLoader::init(&params, &InitContext::new(None));
        IrLoader::reset(&mut state, &params, &AudioConfig::new(0.0, 64));
        assert_eq!(state.ir.len(), 0);
        assert_eq!(params.loader.error(), Some(LoadError::SampleRate));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn gui_screenshot_macos() {
        truce_test::screenshot!(Plugin, "screenshots/ir_loader_default_macos.png").run();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn gui_screenshot_linux() {
        truce_test::screenshot!(Plugin, "screenshots/ir_loader_default_linux.png")
            .pixel_threshold(2)
            .run();
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn gui_screenshot_windows() {
        truce_test::screenshot!(Plugin, "screenshots/ir_loader_default_windows.png")
            .pixel_threshold(2)
            .run();
    }
}
