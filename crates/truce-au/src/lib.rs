//! Audio Unit v3 format wrapper for truce.
//!
//! Uses an Objective-C shim compiled via `cc` that implements the
//! `AUAudioUnit` subclass. The shim calls back into Rust for all
//! plugin logic via C FFI.

pub mod ffi;

use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::slice;

use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
// The AU v2 param-notify pump is macOS-only (v2 doesn't exist on iOS).
#[cfg(target_os = "macos")]
use std::thread::{self, JoinHandle, Thread};

// `Float::from_f64` is only invoked from the macOS-only `set_param`
// closure in `cb_gui_open` (the AU v2 host notifier path). Gate the
// import so iOS builds, which take a `_id`-no-op branch instead,
// don't flag it as unused.
#[cfg(target_os = "macos")]
use truce_core::Float;
use truce_core::SYSEX_POOL_PREALLOC;
use truce_core::cast::{len_u32, sample_pos_i64};
use truce_core::editor::{Editor, IdleClock};
// `ClosureBridge`, `PluginContext`, `SendPtr`, `RawWindowHandle` are
// consumed only inside the apple-gated body of `cb_gui_open` - the
// AppKit/UiKit variants don't exist on Linux/Windows. Importing them
// from a non-apple module would also trigger the unused-import lint
// there.
use truce_core::chunked_process::{ChunkedProcess, process_chunked};
use truce_core::config::{AudioConfig, ProcessMode};
#[cfg(any(target_os = "macos", target_os = "ios"))]
use truce_core::editor::{ClosureBridge, PluginContext, RawWindowHandle, SendPtr};
// Used by `cb_gui_set_size`, which the platform-agnostic `AuCallbacks` FFI
// struct references on every target, so this import can't be apple-gated.
use truce_core::TransportSlot;
use truce_core::buffer::RawBufferScratch;
use truce_core::bus::BusLayout;
use truce_core::editor::fit_logical_size;
use truce_core::events::{
    Event, EventBody, EventList, TransportInfo, block_event_capacity, initial_event_capacity,
};
use truce_core::export::PluginExport;
use truce_core::info::{MidiDialect, PluginInfo, resolve_name_override};
// The AU editor (and its meter reads) exist on macOS / iOS only,
// matching the `meter_store` field's gate.
use truce_core::editor::EditorBuilder;
#[cfg(any(target_os = "macos", target_os = "ios"))]
use truce_core::meters::MeterStore;
use truce_core::midi::{
    decode_short_message, downconvert_to_midi1, pitch_bend_to_bytes, route_midi_port,
    upconvert_to_midi2,
};
use truce_core::plugin::PluginRuntime;
use truce_core::presets::{PresetScope, enumerate_scope, load_preset_file};
use truce_core::rt::{RtSection, audit};
use truce_core::snapshot::SnapshotSlot;
use truce_core::state;
// Only the Apple-only editor path reads the spawner (see `AuInstance`).
#[cfg(any(target_os = "macos", target_os = "ios"))]
use truce_core::tasks::AnyTaskSpawner;
use truce_core::ump::{
    SysExAssembler, SysExFeed, decode_ump_channel_voice_2, encode_sysex7_packet,
    encode_ump_channel_voice_1, encode_ump_channel_voice_2, sysex7_packet_count,
};
use truce_core::wrapper::{
    ParamCStrings, PluginCell, PluginGuard, SharedPlugin, copy_c_str, default_io_channels,
    enter_plugin, log_midi_ports_clamped, log_missing_bus_layout, max_io_channels,
    queue_host_state, run_audio_block, run_extern_callback_with, run_register, save_extra,
    shared_plugin,
};
// Only the Apple editor path publishes an editor's `set_state` directly.
#[cfg(any(target_os = "macos", target_os = "ios"))]
use truce_core::wrapper::publish_loaded_extra;
use truce_params::{MidiSource, ParamFlags, ParamInfo, Params};

use ffi::{
    AuCallbacks, AuMidi2Event, AuMidiEvent, AuParamDescriptor, AuParamEvent, AuPluginDescriptor,
    AuTransportSnapshot, AuUmpEvent,
};

// ---------------------------------------------------------------------------
// Instance wrapper - one per plugin instance, stored as the opaque ctx
// ---------------------------------------------------------------------------

/// Bounded handoff slot for state loads. Capacity 1: presets don't
/// arrive faster than the audio thread completes a block, and on
/// overflow we want most-recent-wins (`force_push`) so a rapid
/// double-recall doesn't get the audio thread to apply a stale state
/// after the host already moved on.
type StateLoadQueue = crossbeam_queue::ArrayQueue<state::DeserializedState>;

/// One `SysEx` message handed from the host thread to the audio thread.
/// Recycled through a free-list (see [`SysExQueue`]) so the audio thread
/// never allocates or frees: it copies the bytes into the event pool and
/// returns the buffer.
#[derive(Default)]
struct SysExInput {
    sample_offset: u32,
    bytes: Vec<u8>,
}

/// Lock-free `SysEx` input handoff. `SYSEX_INPUT_SLOTS` buffers cycle
/// between the *free* queue (empty, ready to fill) and the *ready* queue
/// (filled, awaiting render). The host thread's `MusicDeviceSysEx`
/// callback - which AU v2 lets the host call off the render thread - pops
/// a free buffer, copies the message in, and pushes it ready; the audio
/// thread drains ready into the event list and returns each buffer to
/// free. No lock, allocation, or free on the audio thread. Since every
/// buffer is one of `SYSEX_INPUT_SLOTS` total, the ready/free pushes
/// always have room; only the host-thread pop can come up empty (queue
/// saturated), in which case the incoming message is dropped rather than
/// backlogged.
type SysExQueue = crossbeam_queue::ArrayQueue<SysExInput>;

/// `SysEx` input buffers cycling through [`SysExQueue`]. Generous for the
/// small control messages (MMC, device inquiry, MPE config) that are the
/// realistic input to an effect / instrument between two render blocks.
const SYSEX_INPUT_SLOTS: usize = 64;

/// Host-thread side of the `SysEx` input handoff: copy one message into a
/// recycled buffer and queue it. Drops the message if no buffer is free
/// (the audio thread hasn't drained - queue saturated) rather than
/// building an unbounded backlog. Never touches the audio-thread scratch,
/// so it is safe to call from whatever thread the host runs
/// `MusicDeviceSysEx` on.
fn queue_sysex_input(free: &SysExQueue, ready: &SysExQueue, sample_offset: u32, bytes: &[u8]) {
    let Some(mut slot) = free.pop() else {
        return;
    };
    slot.sample_offset = sample_offset;
    slot.bytes.clear();
    slot.bytes.extend_from_slice(bytes);
    // We hold one of the fixed set of buffers, so `ready` has room; the
    // recycle-on-error keeps the invariant sound regardless.
    if let Err(slot) = ready.push(slot) {
        let _ = free.push(slot);
    }
}

/// Audio-thread side: drain every queued `SysEx` into `event_list`,
/// returning each buffer to `free`. Lock-free, and it only copies into
/// the pre-allocated event pool and moves buffer handles between queues -
/// no allocation or free on the audio thread.
fn drain_sysex_input(ready: &SysExQueue, free: &SysExQueue, event_list: &mut EventList) {
    while let Some(slot) = ready.pop() {
        let _ = event_list.push_sysex(slot.sample_offset, &slot.bytes);
        let _ = free.push(slot);
    }
}

/// Wait-free queue for AU v2 process-emitted `ParamChange` feedback:
/// the audio thread pushes `(param_id, plain_value)`, the notifier
/// thread drains and forwards them to the host. Sized to a full
/// block's worth of emissions so a normal block never drops.
#[cfg(target_os = "macos")]
type ParamNotifyQueue = crossbeam_queue::ArrayQueue<(u32, f32)>;

/// Off-audio-thread host-notify pump for AU v2 (macOS only). When a
/// plugin changes its own parameters during `process()`, the host UI /
/// automation must be told - but `AudioUnitSetParameter` +
/// `AUEventListenerNotify` take locks and dispatch host callbacks,
/// forbidden on the audio path. So `cb_process` pushes the changes to a
/// wait-free queue and unparks this thread, which flushes them off the
/// render thread. `Drop` stops and joins the thread before the
/// `AuInstance` (and the AU-shim component the notify targets) is torn
/// down.
#[cfg(target_os = "macos")]
struct ParamNotifier {
    queue: Arc<ParamNotifyQueue>,
    stop: Arc<AtomicBool>,
    /// Set by the audio thread when `latency()` changes; drained on the
    /// same wakeup as the param queue. The notifier thread broadcasts a
    /// `kAudioUnitProperty_Latency` change, off the audio thread.
    latency_dirty: Arc<AtomicBool>,
    /// Cached for a cheap `unpark` from the audio thread.
    thread: Thread,
    handle: Option<JoinHandle<()>>,
}

#[cfg(target_os = "macos")]
impl ParamNotifier {
    /// Spawn the notifier for the instance the AU shim maps to `ctx`.
    /// Returns `None` if the thread can't be spawned (feedback is then
    /// silently skipped rather than run on the audio thread).
    ///
    /// # Safety
    /// `ctx` must stay a valid AU-shim instance handle until this
    /// notifier is dropped - guaranteed because it lives in the
    /// `AuInstance` and `cb_destroy` drops it (joining the thread)
    /// before the shim frees the component.
    unsafe fn spawn(ctx: SendPtr<std::ffi::c_void>) -> Option<Self> {
        let queue = Arc::new(ParamNotifyQueue::new(
            truce_core::events::EVENT_LIST_PREALLOC,
        ));
        let stop = Arc::new(AtomicBool::new(false));
        let latency_dirty = Arc::new(AtomicBool::new(false));
        let (q, s, ld) = (
            Arc::clone(&queue),
            Arc::clone(&stop),
            Arc::clone(&latency_dirty),
        );
        let drain = move || {
            // SAFETY (both calls): `ctx` is an opaque key the C side maps
            // to its component; the Rust instance is never dereferenced
            // through it, and this thread is joined before the component
            // is freed.
            if ld.swap(false, Ordering::AcqRel) {
                unsafe { truce_au_v2_host_latency_changed(ctx.as_ptr().cast_mut()) };
            }
            while let Some((id, value)) = q.pop() {
                unsafe { truce_au_v2_host_set_param(ctx.as_ptr().cast_mut(), id, value) };
            }
        };
        let handle = thread::Builder::new()
            .name("truce-au-param-notify".to_string())
            .spawn(move || {
                while !s.load(Ordering::Acquire) {
                    drain();
                    thread::park();
                }
                // Flush anything queued between the last drain and stop.
                drain();
            })
            .ok()?;
        let thread = handle.thread().clone();
        Some(Self {
            queue,
            stop,
            latency_dirty,
            thread,
            handle: Some(handle),
        })
    }

    /// Flag a latency change and wake the notifier. Audio-thread cheap:
    /// one atomic swap, `unpark` only on the edge so a burst coalesces
    /// into one host notification.
    fn notify_latency(&self) {
        if !self.latency_dirty.swap(true, Ordering::Release) {
            self.thread.unpark();
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for ParamNotifier {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.thread.unpark();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct AuInstance<P: PluginExport> {
    /// The plugin in the wrapper-standard ownership cell: the audio
    /// thread owns it per block, host lifecycle callbacks own it while
    /// processing is stopped, and the two never overlap. `cb_state_save`
    /// and the editor's `get_state` read the lock-free snapshot instead,
    /// so they never touch it. See `truce_core::wrapper::SharedPlugin`.
    plugin: SharedPlugin<P>,
    /// Stable handle to the params Arc, set once at instance creation.
    /// Host-thread callbacks (`cb_param_*`) read params through this
    /// handle so a param query never touches the plugin.
    /// Params are atomic-backed and `Sync`.
    params_arc: Arc<P::Params>,
    /// Shared meter storage, set once at instance creation. The
    /// editor's `get_meter` closure reads these atomic slots instead
    /// of the plugin instance. Editor wiring is macOS/iOS-only (the
    /// AU GUI section), so the field follows it.
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    meter_store: Arc<MeterStore>,
    /// Lock-free custom-state slot the audio thread publishes
    /// into, read by `save_state` so a snapshot-capable plugin's
    /// save never touches the plugin. Cached on the instance.
    snapshot: Arc<SnapshotSlot>,
    /// Background-task spawner (`None` unless the plugin wired `tasks:`),
    /// cached at creation so the editor schedules without touching the plugin. Only
    /// the editor path reads it, and that path is Apple-only (`AppKit` /
    /// `UIKit`); off-Apple the field would be dead.
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    task_spawner: Option<AnyTaskSpawner>,
    /// Lock-free editor factory, cached at creation - building
    /// the editor never touches the plugin (`--shell` rebuilds
    /// from the reloaded dylib, so GUI edits hot-reload).
    editor_builder: EditorBuilder<P::Params>,
    /// Atomic snapshots of the plugin's most recent `latency()` /
    /// `tail()`. Updated by the audio thread (or `cb_reset`).
    latency_cache: AtomicU32,
    tail_cache: AtomicU32,
    /// Current render mode as a [`ProcessMode`] discriminant. The host
    /// toggles AU offline rendering on the main thread (`cb_set_render_
    /// mode`); `cb_reset` and every `cb_process` block read it so a
    /// bounce can relax realtime discipline. Defaults to `Realtime` (0).
    render_mode: AtomicU8,
    /// AU v2 (macOS) process-emitted `ParamChange` feedback pump. Set
    /// once in `cb_create` (after the instance has its final address);
    /// `None` only if the notifier thread failed to spawn.
    #[cfg(target_os = "macos")]
    param_notify: Option<ParamNotifier>,
    /// Cached param-info table for the chunker's split predicate.
    param_infos: Vec<ParamInfo>,
    /// `min_subblock_samples` from `truce.toml`'s `[automation]`.
    min_subblock_samples: u32,
    plugin_id_hash: u64,
    /// Audio + lifecycle-owned per-block scratch. Behind a `PluginCell` so
    /// every callback reaches it through a shared `&AuInstance` - never a
    /// whole-struct `&mut *ctx`, which would alias a concurrent host-thread
    /// `&*ctx` (param reads, GUI) and is UB under the aliasing model.
    /// `cb_process` on the audio thread and the lifecycle callbacks never
    /// overlap, so the cell is never held twice at once.
    audio: PluginCell<AuAudio<P>>,
    /// Main/UI-thread-owned editor state, behind a `PluginCell` for the same
    /// reason. Its owners - the GUI callbacks and the state loads'
    /// editor-notify - all run on the host main thread; `cb_process` never
    /// touches it. A state load the host runs on a background thread hands
    /// its notify to the main queue ([`notify_state_changed`]) instead of
    /// taking the cell, so a `gui_close` it overlaps can't run off main.
    gui: PluginCell<AuGui>,
    /// Deferred editor resize requested through `PluginContext::request_resize`
    /// while the `gui` cell was already held (author code re-entering from
    /// inside `set_size` / `state_changed`). Packed `(w << 32) | h`, both
    /// non-zero, `0` = none. The closure stashes here rather than re-entering
    /// the cell; `cb_gui_get_size` applies it before reporting the size. GUI
    /// thread only; atomic for interior mutability through the shared `&inst`.
    pending_resize: AtomicU64,
    /// A `gui_close` that arrived while the `gui` cell was held (a host
    /// driving close from inside another editor callback's layout pass).
    /// `try_enter` can't run the close then, and the AU v3 template drops
    /// the container and never re-drives close, so the skipped close would
    /// be lost. Whichever callback holds the cell runs it from this flag
    /// when it releases the cell ([`GuiHold`]'s `Drop`), and `gui_open`
    /// clears it so a close left over from a previous view can never close
    /// the reopened editor. GUI thread only.
    pending_close: AtomicBool,
    /// A background state load's editor notify is queued on the main queue
    /// and not yet run; later loads ride the same one.
    state_notify_queued: AtomicBool,
    /// Cached `gui_has_editor` answer (`HAS_EDITOR_*`), so an off-main
    /// query doesn't take the `gui` cell.
    has_editor: AtomicU8,
    /// Cleared by `cb_destroy` before it frees the instance. A queued main
    /// thread job holds the lock across its check and its use of the
    /// instance, so destroy - on whatever thread - waits for it to finish.
    alive: Arc<Mutex<bool>>,
    /// Shared transport slot: audio thread writes each block, editor reads.
    transport_slot: Arc<TransportSlot>,
    /// Bounded SPSC handoff for state loads. Host (`cb_state_load`)
    /// and editor (`set_state` callback) deserialize on their thread
    /// and push the result; the audio thread pops at the top of
    /// `cb_process` and calls [`state::apply_state`]
    /// under its exclusive `&mut plugin`.
    pending_state: Arc<StateLoadQueue>,
    /// `SysEx` input queued from the host thread (`MusicDeviceSysEx`, which
    /// AU v2 may call off the render thread) plus the free-list it recycles
    /// through. Kept off the `audio` cell so the host thread never aliases
    /// the audio-thread-owned scratch; `cb_process` drains `sysex_ready`
    /// at the block top. See [`SysExQueue`].
    sysex_ready: SysExQueue,
    sysex_free: SysExQueue,
    /// `legacy_au_keys` from `PluginInfo`, NUL-terminated for the
    /// shim's `ClassInfo` foreign-key probe. Built once at create;
    /// pointers handed out via `cb_legacy_state_key_at` stay valid
    /// for the instance lifetime.
    legacy_key_cstrings: Vec<CString>,
}

/// Audio + lifecycle-owned per-block scratch (see [`AuInstance::audio`]).
struct AuAudio<P: PluginExport> {
    event_list: EventList,
    output_events: EventList,
    /// Resume point for the appex's sequential `output_ump_at` drain;
    /// reset alongside `output_events` each block.
    ump_drain_cursor: UmpDrainCursor,
    /// Per-sub-block scratch for `chunked_process::process_chunked`.
    sub_event_scratch: EventList,
    /// Per-instance UMP `SysEx` reassembler. AU v3 hosts deliver
    /// long `SysEx` payloads as a chain of `SysEx`-7 (6-byte) or
    /// `SysEx`-8 (13-byte) UMPs; the assembler concatenates them
    /// into one logical [`EventBody::SysEx`] before pushing to the
    /// plugin's `event_list`. Holds
    /// [`truce_core::ump::SYSEX_ASSEMBLER_SLOTS`] ×
    /// [`SYSEX_POOL_PREALLOC`] (4 × 128 KiB = 512 KiB) of buffer
    /// space so concurrent streams across UMP groups don't bleed
    /// into each other. Cleared at the top of `cb_process` so a
    /// partial message can't bleed across blocks.
    sysex_assembler: SysExAssembler,
    sample_rate: f64,
    /// Max block size declared by the host via
    /// `kAudioUnitProperty_MaximumFramesPerSlice` (delivered through
    /// `cb_reset`'s `max_frames`). A generous default keeps the
    /// contract assert in `cb_process` from tripping for hosts that
    /// send process before declaring a max.
    max_block_size: usize,
    /// `true` once `cb_reset` has run. `cb_process` early-returns and
    /// zeros outputs while false so DSP doesn't run with un-snapped
    /// smoothers / unset sample rate.
    prepared: bool,
    /// Reused per-block scratch for `RawBufferScratch::build`. Lives
    /// on the instance so the audio thread doesn't heap-allocate.
    ///
    /// Parameterised by `P::Sample`; widens/narrows host-`f32`
    /// buffers around `plugin.process()` for plugins on `prelude64`.
    scratch: RawBufferScratch<<P as PluginRuntime>::Sample>,
}

/// Main/UI-thread-owned editor state (see [`AuInstance::gui`]).
struct AuGui {
    editor: Option<Box<dyn Editor>>,
    idle_clock: IdleClock,
}

/// A held `gui` cell. Every GUI-thread entry goes through
/// [`gui_enter`] / [`gui_try_enter`] rather than the raw cell, so that a
/// `gui_close` that re-entered while this callback held the cell (and so
/// only set [`AuInstance::pending_close`]) runs before the cell is
/// released - whichever callback the host happened to re-enter from. A
/// holder that skipped draining would leave the flag set to close a later,
/// reopened editor.
struct GuiHold<'a> {
    gui: PluginGuard<'a, AuGui>,
    pending_close: &'a AtomicBool,
}

impl Deref for GuiHold<'_> {
    type Target = AuGui;
    fn deref(&self) -> &AuGui {
        &self.gui
    }
}

impl DerefMut for GuiHold<'_> {
    fn deref_mut(&mut self) -> &mut AuGui {
        &mut self.gui
    }
}

impl Drop for GuiHold<'_> {
    fn drop(&mut self) {
        if self.pending_close.swap(false, Ordering::Relaxed) {
            // SAFETY: GUI thread, and this guard owns the cell.
            unsafe { au_close_editor(&mut self.gui) };
            // This close covers any that re-entered during it (as in
            // `cb_gui_close`); don't leave the flag for the next holder.
            self.pending_close.store(false, Ordering::Relaxed);
        }
    }
}

/// Enter the `gui` cell. See [`GuiHold`]. Only `cb_gui_open` (Apple-only)
/// takes it unconditionally; everything else uses [`gui_try_enter`].
#[cfg(any(target_os = "macos", target_os = "ios"))]
fn gui_enter<P: PluginExport>(inst: &AuInstance<P>) -> GuiHold<'_> {
    GuiHold {
        gui: inst.gui.enter(),
        pending_close: &inst.pending_close,
    }
}

/// Enter the `gui` cell unless a callback further up this thread's stack
/// already holds it. See [`GuiHold`].
fn gui_try_enter<P: PluginExport>(inst: &AuInstance<P>) -> Option<GuiHold<'_>> {
    Some(GuiHold {
        gui: inst.gui.try_enter()?,
        pending_close: &inst.pending_close,
    })
}

/// Tell the editor a state load landed. Hosts may load state or a preset on
/// a background thread; the `gui` cell and the editor belong to the main
/// thread (taking the cell there would race `gui_open` / `gui_close` and
/// could run a pending close - view and GPU teardown - off main), so a
/// background load queues the notify on the main queue instead. One queued
/// notify covers any loads that land before it runs.
fn notify_state_changed<P: PluginExport>(inst: &AuInstance<P>) {
    if is_main_thread() {
        // `try_enter`: a load reached from a nested run loop while the cell
        // is held up this stack falls through to the queued path below.
        if let Some(mut gui) = gui_try_enter(inst) {
            if let Some(ref mut editor) = gui.editor {
                editor.state_changed();
            }
            return;
        }
    }
    if !inst.state_notify_queued.swap(true, Ordering::AcqRel) {
        on_main_queue(
            Arc::clone(&inst.alive),
            std::ptr::from_ref(inst).cast(),
            0,
            notify_job::<P>,
        );
    }
}

/// The queued half of [`notify_state_changed`], on the main queue.
fn notify_job<P: PluginExport>(ctx: *const std::ffi::c_void) {
    // SAFETY: `on_main_queue` runs this only while the instance is alive,
    // holding `alive`'s lock so destroy can't free it.
    let inst = unsafe { &*ctx.cast::<AuInstance<P>>() };
    // Main-queue blocks also run inside nested run loops (a modal dialog
    // opened from an editor callback), where the cell can already be held
    // further up this stack: retry shortly rather than alias it.
    let Some(mut gui) = gui_try_enter(inst) else {
        on_main_queue(
            Arc::clone(&inst.alive),
            ctx,
            NOTIFY_RETRY_NS,
            notify_job::<P>,
        );
        return;
    };
    // A read-modify-write, not a store: it synchronizes with a background
    // load's `swap(true)`, so that load either sees `false` and queues its
    // own notify or lands before this one reads its params.
    inst.state_notify_queued.swap(false, Ordering::AcqRel);
    if let Some(ref mut editor) = gui.editor {
        editor.state_changed();
    }
}

/// Build the editor into the `gui` cell if it isn't yet (main thread),
/// recording the answer for off-main `gui_has_editor` queries. Built from
/// the lock-free param store the wrapper already holds outside the plugin,
/// so opening the GUI never stalls the audio thread.
fn ensure_editor<P: PluginExport>(inst: &AuInstance<P>, gui: &mut AuGui) {
    if gui.editor.is_none() {
        gui.editor = (inst.editor_builder)(inst.params_arc.clone());
    }
    inst.has_editor.store(
        if gui.editor.is_some() {
            HAS_EDITOR_YES
        } else {
            HAS_EDITOR_NO
        },
        Ordering::Release,
    );
}

const HAS_EDITOR_UNKNOWN: u8 = 0;
const HAS_EDITOR_NO: u8 = 1;
const HAS_EDITOR_YES: u8 = 2;

/// Retry delay for a queued notify that found the `gui` cell held.
const NOTIFY_RETRY_NS: u64 = 10_000_000;

#[cfg(any(target_os = "macos", target_os = "ios"))]
unsafe extern "C" {
    fn pthread_main_np() -> i32;
    static _dispatch_main_q: u8;
    fn dispatch_async_f(
        queue: *const u8,
        context: *mut std::ffi::c_void,
        work: unsafe extern "C" fn(*mut std::ffi::c_void),
    );
    fn dispatch_time(when: u64, delta: i64) -> u64;
    fn dispatch_after_f(
        when: u64,
        queue: *const u8,
        context: *mut std::ffi::c_void,
        work: unsafe extern "C" fn(*mut std::ffi::c_void),
    );
}

fn is_main_thread() -> bool {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        // SAFETY: no preconditions.
        unsafe { pthread_main_np() != 0 }
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        true
    }
}

/// Run `job(ctx)` on the main queue (after `delay_ns`, 0 for asap) if the
/// instance is still alive then. `alive`'s lock is held across the check
/// and the job, so a `cb_destroy` on another thread waits for the job
/// instead of freeing under it. (A job that synchronously destroyed its
/// own instance on main would deadlock here; nothing in the notify path
/// can.)
fn on_main_queue(
    alive: Arc<Mutex<bool>>,
    ctx: *const std::ffi::c_void,
    delay_ns: u64,
    job: fn(*const std::ffi::c_void),
) {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        struct Req {
            alive: Arc<Mutex<bool>>,
            ctx: *const std::ffi::c_void,
            job: fn(*const std::ffi::c_void),
        }
        unsafe extern "C" fn run(req: *mut std::ffi::c_void) {
            // SAFETY: `req` is the box leaked below, handed over once.
            let req = unsafe { Box::from_raw(req.cast::<Req>()) };
            let alive = req.alive.lock().unwrap_or_else(PoisonError::into_inner);
            if *alive {
                let job = req.job;
                let ctx = req.ctx;
                if std::panic::catch_unwind(move || job(ctx)).is_err() {
                    eprintln!("[truce-au] main-queue editor notify panicked");
                }
            }
            drop(alive);
        }
        let req = Box::into_raw(Box::new(Req { alive, ctx, job }));
        let queue = std::ptr::addr_of!(_dispatch_main_q);
        // SAFETY: the main queue lives for the process; `run` frees `req`.
        unsafe {
            if delay_ns == 0 {
                dispatch_async_f(queue, req.cast(), run);
            } else {
                // DISPATCH_TIME_NOW is 0.
                let when = dispatch_time(0, i64::try_from(delay_ns).unwrap_or(i64::MAX));
                dispatch_after_f(when, queue, req.cast(), run);
            }
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        // No AU off Apple; nothing reaches here (`is_main_thread` is true).
        let _ = (alive, ctx, delay_ns, job);
    }
}

// ---------------------------------------------------------------------------
// Intentional leaks
//
// Every `CString::into_raw()` and `Vec::leak()` / `param_descs.leak()`
// in this file feeds a `*const c_char` (or `*const SomeDesc`) into a
// descriptor that the AU host caches for the process lifetime. Hosts
// re-read these pointers on demand (display, parameter sweeps,
// validation) - there's no signal back to Rust saying "you may free
// this now". Freeing is therefore unsound.
//
// The leak is bounded: O(plugin_count × (param_count + a few strings))
// per process, allocated once at registration time. No leak per audio
// callback, per render, per editor open. AU bundles get unloaded with
// the host process, which reclaims the allocation.
//
// `Box::into_raw(boxed_instance)` in `cb_create` follows the same
// pattern but is *paired* with `cb_destroy` reconstituting the Box -
// so it isn't a leak, just a C-lifetime handoff.
//
// ---------------------------------------------------------------------------
// C callback implementations (generic over P)
//
// SAFETY for all unsafe extern "C" fn below:
// - `ctx` is a *mut c_void created by Box::into_raw in cb_create().
//   Valid until cb_destroy() (called exactly once by the AU shim).
// - The AU v2 shim (au_v2_shim.c) and v3 shim (au_shim.m) own the
//   Rust context. The AU host guarantees: render callback on the
//   audio thread with exclusive access; all other callbacks on the
//   main thread, serialized.
// - Audio buffer pointers come from the host's AudioBufferList and
//   are valid for the declared channel count × frame count.
// - MIDI events come from MusicDeviceMIDIEvent (v2) or
//   AURenderEvent linked list (v3).
// ---------------------------------------------------------------------------

unsafe extern "C" fn cb_create<P: PluginExport>() -> *mut std::ffi::c_void {
    // `P::create` + author `init` run here; firewall them so a panic can't
    // unwind across the C ABI (null = "instantiation failed").
    run_extern_callback_with::<P, *mut std::ffi::c_void>(
        "au",
        "create",
        std::ptr::null_mut(),
        || {
            let mut plugin = P::create();
            plugin.init();
            let info = P::info();
            let param_infos = plugin.params().param_infos();
            let initial_event_cap = initial_event_capacity(param_infos.len());
            let params_arc = plugin.params_arc();
            let latency_cache = AtomicU32::new(plugin.latency());
            let tail_cache = AtomicU32::new(plugin.tail());
            let instance = Box::new(AuInstance::<P> {
                params_arc,
                #[cfg(any(target_os = "macos", target_os = "ios"))]
                meter_store: plugin.meter_store(),
                snapshot: plugin.snapshot_slot(),
                #[cfg(any(target_os = "macos", target_os = "ios"))]
                task_spawner: plugin.task_spawner(),
                editor_builder: plugin.editor_builder(),
                plugin: shared_plugin(plugin),
                latency_cache,
                tail_cache,
                render_mode: AtomicU8::new(ProcessMode::Realtime.as_u8()),
                #[cfg(target_os = "macos")]
                param_notify: None,
                param_infos,
                min_subblock_samples: info.automation.min_subblock_samples,
                plugin_id_hash: state::shared_plugin_state_hash(&info),
                audio: PluginCell::new(AuAudio {
                    event_list: EventList::with_capacity(initial_event_cap),
                    output_events: EventList::with_capacity(initial_event_cap),
                    ump_drain_cursor: UmpDrainCursor::HEAD,
                    sub_event_scratch: EventList::with_capacity(initial_event_cap),
                    sysex_assembler: SysExAssembler::with_capacity(SYSEX_POOL_PREALLOC),
                    sample_rate: 44100.0,
                    max_block_size: 8192,
                    prepared: false,
                    scratch: RawBufferScratch::default(),
                }),
                gui: PluginCell::new(AuGui {
                    editor: None,
                    idle_clock: IdleClock::new(),
                }),
                pending_resize: AtomicU64::new(0),
                pending_close: AtomicBool::new(false),
                state_notify_queued: AtomicBool::new(false),
                has_editor: AtomicU8::new(HAS_EDITOR_UNKNOWN),
                alive: Arc::new(Mutex::new(true)),
                transport_slot: TransportSlot::new(),
                pending_state: Arc::new(StateLoadQueue::new(1)),
                sysex_ready: SysExQueue::new(SYSEX_INPUT_SLOTS),
                sysex_free: {
                    // Prefill the free-list so the host thread has a buffer to
                    // pop; each grows its Vec on first use (host thread) and
                    // is reused thereafter.
                    let free = SysExQueue::new(SYSEX_INPUT_SLOTS);
                    for _ in 0..SYSEX_INPUT_SLOTS {
                        let _ = free.push(SysExInput::default());
                    }
                    free
                },
                legacy_key_cstrings: info
                    .legacy_au_keys
                    .iter()
                    .filter_map(|k| CString::new(*k).ok())
                    .collect(),
            });
            let raw = Box::into_raw(instance);
            // Spawn the param-notify thread now that the instance has its final
            // address: the AU shim will map exactly this pointer to its
            // component, and the notifier hands it back to the host-set FFI.
            #[cfg(target_os = "macos")]
            unsafe {
                // SAFETY: `raw` is live until `cb_destroy`, which drops
                // `param_notify` (joining the thread) before the shim frees the
                // component; the notifier only uses the pointer as an opaque key.
                let ctx = SendPtr::new(raw.cast::<std::ffi::c_void>().cast_const());
                (*raw).param_notify = ParamNotifier::spawn(ctx);
            }
            raw.cast::<std::ffi::c_void>()
        },
    )
}

unsafe extern "C" fn cb_destroy<P: PluginExport>(ctx: *mut std::ffi::c_void) {
    unsafe {
        if !ctx.is_null() {
            // Wrap the drop in `catch_unwind`: dropping the
            // `AuInstance` cascades into the editor's `Drop`,
            // which tears down wgpu surfaces / `NSView` /
            // baseview / runloop timers. A panic anywhere in
            // that chain propagates across this `extern "C"`
            // boundary as UB - in practice the host catches it
            // as an Objective-C exception, `objc_exception_rethrow`
            // can't recover, and `std::terminate` aborts the host
            // (the REAPER / Cubase SIGABRT pattern). Hosts destroy
            // instances routinely mid-session - removing a plugin
            // from a track, closing a project - not just at quit,
            // so catching here keeps a live host alive; the
            // instance is being torn down anyway.
            let raw = ctx.cast::<AuInstance<P>>();
            // Wait out a main-queue notify running on another thread and
            // stop queued ones from touching the instance once it's freed.
            *(*raw).alive.lock().unwrap_or_else(PoisonError::into_inner) = false;
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                drop(Box::from_raw(raw));
            }));
        }
    }
}

unsafe extern "C" fn cb_reset<P: PluginExport>(
    ctx: *mut std::ffi::c_void,
    sample_rate: f64,
    max_frames: u32,
) {
    // Author `reset` runs here; firewall it so a panic can't unwind across
    // the C ABI.
    run_extern_callback_with::<P, ()>("au", "reset", (), || unsafe {
        let inst = &*ctx.cast::<AuInstance<P>>();
        let mut audio = inst.audio.enter();
        // Clamp host-supplied max_frames to a sane minimum.
        let max_frames = (max_frames as usize).max(1024);
        audio.sample_rate = sample_rate;
        audio.max_block_size = max_frames;
        // Grow the event rings to the block's worst case here, off the
        // audio thread, so a dense input block (host automation + MIDI)
        // never overflows a fail-closed `push` during processing.
        let event_cap = block_event_capacity(max_frames, inst.param_infos.len());
        audio.event_list.reserve_events(event_cap);
        audio.output_events.reserve_events(event_cap);
        audio.sub_event_scratch.reserve_events(event_cap);
        // Size scratch to the widest declared layout: the host can switch
        // a multi-layout plugin to any of them via the stream format, and
        // the process buffers must not outgrow this allocation.
        let (num_in, num_out) = max_io_channels::<P>().unwrap_or((2, 2));
        audio
            .scratch
            .ensure_capacity(num_in as usize, num_out as usize, max_frames);
        // Host-set offline flag (`kAudioUnitProperty_OfflineRender` /
        // `isRenderingOffline`), forwarded by the shim before the host
        // (re)initializes. Prepares the plugin for the render mode the
        // host is about to drive.
        let mode = ProcessMode::from_u8(inst.render_mode.load(Ordering::Relaxed));
        {
            let mut plugin = enter_plugin(&inst.plugin);
            plugin.reset(&AudioConfig::new(sample_rate, max_frames).with_process_mode(mode));
            inst.latency_cache
                .store(plugin.latency(), Ordering::Relaxed);
            inst.tail_cache.store(plugin.tail(), Ordering::Relaxed);
        }
        audio.prepared = true;
    });
}

/// Host toggled AU offline rendering. `mode` is a [`ProcessMode`]
/// discriminant; stash it so `cb_reset` (buffer / quality prep) and
/// every `cb_process` block pick it up. Unknown values fold to
/// `Realtime` via [`ProcessMode::from_u8`].
unsafe extern "C" fn cb_set_render_mode<P: PluginExport>(ctx: *mut std::ffi::c_void, mode: u32) {
    unsafe {
        let inst = &*ctx.cast::<AuInstance<P>>();
        // Normalize through `from_u8` so an out-of-range discriminant
        // folds to `Realtime` before it reaches the audio thread.
        let disc = u8::try_from(mode).unwrap_or(0);
        inst.render_mode
            .store(ProcessMode::from_u8(disc).as_u8(), Ordering::Relaxed);
    }
}

#[allow(clippy::too_many_lines)] // step-by-step block processing reads top-to-bottom
unsafe extern "C" fn cb_process<P: PluginExport>(
    ctx: *mut std::ffi::c_void,
    inputs: *const *const f32,
    outputs: *mut *mut f32,
    num_input_channels: u32,
    num_output_channels: u32,
    num_frames: u32,
    events: *const AuMidiEvent,
    num_events: u32,
    events2: *const AuMidi2Event,
    num_events2: u32,
    param_events: *const AuParamEvent,
    num_param_events: u32,
    transport_ptr: *const AuTransportSnapshot,
) {
    let nf = num_frames as usize;
    let ok = run_audio_block::<P>("AU", || unsafe {
        // Shared `&AuInstance` (never a whole-struct `&mut`) - the audio
        // scratch is reached through its ownership cell, so a concurrent
        // host-thread `&*ctx` (param reads, GUI) can't alias us.
        let inst = &*ctx.cast::<AuInstance<P>>();
        let mut audio = inst.audio.enter();
        let num_frames = nf;

        // Host called render before AU initialized us - sample rate
        // and smoothers haven't been primed. Zero outputs and bail.
        if !audio.prepared {
            for ch in 0..num_output_channels as usize {
                let ptr = *outputs.add(ch);
                if !ptr.is_null() {
                    std::ptr::write_bytes(ptr, 0, num_frames);
                }
            }
            audio.event_list.clear();
            // Clear last block's output too: the shim drains
            // `output_*_count` unconditionally after every render, so
            // leaving these would re-deliver the previous block's
            // MIDI/SysEx (duplicated note-ons, stuck notes).
            audio.output_events.clear();
            audio.ump_drain_cursor = UmpDrainCursor::HEAD;
            // Not prepared: discard any host-queued `SysEx`, recycling the
            // buffers so the queue can't accumulate stale messages.
            while let Some(slot) = inst.sysex_ready.pop() {
                let _ = inst.sysex_free.push(slot);
            }
            return;
        }

        // Take ownership of the plugin for the whole block: an
        // uncontended `Acquire`, never a wait, since the host contract
        // keeps `process` from overlapping a lifecycle callback and host
        // saves read the snapshot instead of the plugin. Enter through a
        // local Arc clone so the guard doesn't pin a borrow of `inst`.
        let plugin_arc = Arc::clone(&inst.plugin);
        let mut plugin = enter_plugin(&plugin_arc);

        // Apply any pending state-load before per-block work so the
        // plugin sees consistent params and extra state for the
        // entire block. See `pending_state` field comment for the
        // queue-overflow policy.
        if let Some(state) = inst.pending_state.pop() {
            state::load_custom_state(&mut *plugin, &state);
        }

        // Paranoid allocation check (the `rt-paranoid` feature): guard the
        // wrapper's per-block glue - event conversion, transport, process,
        // output encode, snapshot publish - as well as the plugin. Placed
        // after the state-load apply above, since `load_state` legitimately
        // allocates. No-op and zero-sized when the feature is off.
        let _rt = RtSection::enter();

        // One reborrow of the scratch so the disjoint fields below (event
        // list, assembler, sub-block scratch, output events, build scratch)
        // can be borrowed simultaneously - the guard's `Deref` can't
        // split-borrow.
        let scr = &mut *audio;

        // Start the block's event list fresh, then drain any `SysEx` the
        // host queued through `MusicDeviceSysEx` (the shim's `au_v2_sysex`
        // → `cb_au_push_sysex_input`). That callback may run on any host
        // thread, so it queues rather than touching this scratch: pop each
        // recycled buffer, copy its bytes into the pre-allocated event
        // pool, return the buffer to the free list. Lock-free, no alloc or
        // free on the audio thread. AU v3 `SysEx` arrives in-line via
        // `events2` below instead.
        scr.event_list.clear();
        drain_sysex_input(&inst.sysex_ready, &inst.sysex_free, &mut scr.event_list);
        if !events.is_null() && num_events > 0 {
            let event_slice = slice::from_raw_parts(events, num_events as usize);
            for ev in event_slice {
                if let Some(body) = decode_short_message(ev.status, ev.data1, ev.data2) {
                    scr.event_list.push(Event {
                        sample_offset: ev.sample_offset,
                        port: 0,
                        body,
                    });
                }
            }
        }
        // MIDI 2.0 UMP decode. AU v3 hosts on iOS 17+ / macOS 14+
        // deliver per-note expression + 32-bit-resolution channel
        // voice messages through `AURenderEvent.MIDIEventList`; the
        // Swift shim hands them here as 64-bit UMPs (MIDI 2.0 CV
        // message type 0x4) plus the SysEx-7 (mt 0x3) / SysEx-8
        // (mt 0x5) variable-length streams that the assembler
        // reconstitutes into one `EventBody::SysEx` per logical
        // message. Utility / system / data UMPs are still skipped.
        scr.sysex_assembler.reset();
        if !events2.is_null() && num_events2 > 0 {
            let slice2 = slice::from_raw_parts(events2, num_events2 as usize);
            for ev in slice2 {
                let mt = ((ev.words[0] >> 28) & 0xF) as u8;
                match mt {
                    0x4 => {
                        if let Some(body) = decode_ump_channel_voice_2(ev.words) {
                            scr.event_list.push(Event {
                                sample_offset: ev.sample_offset,
                                port: 0,
                                body,
                            });
                        }
                    }
                    0x3 => {
                        let feed = scr
                            .sysex_assembler
                            .push_sysex7_packet([ev.words[0], ev.words[1]]);
                        if let SysExFeed::Complete(p) = feed {
                            // `push_sysex` failure here would mean the
                            // pool is full mid-block; drop the
                            // message rather than corrupt-splitting it.
                            let _ = scr.event_list.push_sysex(ev.sample_offset, p.bytes);
                        }
                    }
                    0x5 => {
                        let feed = scr.sysex_assembler.push_sysex8_packet(ev.words);
                        if let SysExFeed::Complete(p) = feed {
                            let _ = scr.event_list.push_sysex(ev.sample_offset, p.bytes);
                        }
                    }
                    _ => {
                        // mt 0x0 (utility), 0x1 (system real-time),
                        // 0x2 (MIDI 1 CV, already arrived via the
                        // legacy `events` slice above), 0xD / 0xF
                        // (flex / stream): not decoded.
                    }
                }
            }
        }

        // Host-side parameter automation. The AU v3 Swift shim
        // decodes `AURenderEvent.parameter` / `.parameterRamp`
        // entries into `AuParamEvent` rows with within-block
        // sample offsets; convert each into an
        // `EventBody::ParamChange` so the chunker
        // (`process_chunked` below) splits the audio block at the
        // automation point. Ramps are treated as a step at the
        // ramp's start - the plugin's own smoother handles the
        // actual interpolation, matching truce-vst3's treatment of
        // VST3 parameter queues. The v2 path passes
        // `param_events = NULL, num_param_events = 0` because AU v2
        // has no per-sample automation API at the format boundary.
        if !param_events.is_null() && num_param_events > 0 {
            let pe_slice = slice::from_raw_parts(param_events, num_param_events as usize);
            for pe in pe_slice {
                scr.event_list.push(Event {
                    sample_offset: pe.sample_offset,
                    port: 0,
                    body: EventBody::ParamChange {
                        id: pe.param_id,
                        value: f64::from(pe.value),
                    },
                });
            }
        }

        scr.event_list.ensure_sorted_by_offset();

        // Build AudioBuffer from raw pointers, reusing the per-instance scratch.
        debug_assert!(
            num_frames <= scr.max_block_size,
            "host violated AU contract: render() got {num_frames} frames \
             but kAudioUnitProperty_MaximumFramesPerSlice declared max {}",
            scr.max_block_size
        );
        // Fail safe in release: `scratch` is only pre-grown to
        // `max_block_size` (in `cb_reset`), so a host rendering more frames
        // than it declared - or after changing the max without
        // reinitializing - would make `scratch.build` grow on demand (heap
        // alloc + memcpy) on the audio thread, exactly the RT violation the
        // wrapper otherwise avoids. Zero the outputs and skip the block
        // instead of allocating.
        if num_frames > scr.max_block_size {
            for ch in 0..num_output_channels as usize {
                let ptr = *outputs.add(ch);
                if !ptr.is_null() {
                    std::ptr::write_bytes(ptr, 0, num_frames);
                }
            }
            scr.event_list.clear();
            // Clear last block's output too: the shim drains
            // `output_*_count` unconditionally after every render, so
            // leaving these would re-deliver the previous block's
            // MIDI/SysEx (duplicated note-ons, stuck notes).
            scr.output_events.clear();
            scr.ump_drain_cursor = UmpDrainCursor::HEAD;
            return;
        }
        let mut audio_buffer = scr.scratch.build(
            inputs,
            outputs,
            num_input_channels,
            num_output_channels,
            len_u32(num_frames),
            P::supports_in_place(),
        );

        let transport = if !transport_ptr.is_null() && (*transport_ptr).valid != 0 {
            let t = &*transport_ptr;
            TransportInfo {
                playing: t.playing != 0,
                recording: t.recording != 0,
                tempo: t.tempo,
                // The two `as u8` casts are post-clamped to `0..=255`.
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                time_sig_num: t.time_sig_num.clamp(0, i32::from(u8::MAX)) as u8,
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                time_sig_den: t.time_sig_den.clamp(0, i32::from(u8::MAX)) as u8,
                position_samples: sample_pos_i64(t.position_samples),
                // Derived from samples for a consistent cross-format value
                // (CLAP fills it directly). Guard the pre-reset zero SR.
                position_seconds: if scr.sample_rate > 0.0 {
                    t.position_samples / scr.sample_rate
                } else {
                    0.0
                },
                position_beats: t.position_beats,
                bar_start_beats: t.bar_start_beats,
                loop_active: t.loop_active != 0,
                loop_start_beats: t.loop_start_beats,
                loop_end_beats: t.loop_end_beats,
            }
        } else {
            TransportInfo::default()
        };
        scr.output_events.clear();
        scr.ump_drain_cursor = UmpDrainCursor::HEAD;
        inst.transport_slot.write(&transport);

        let mut transport_snap = transport;
        let chunk_args = ChunkedProcess {
            events: &scr.event_list,
            sub_event_scratch: &mut scr.sub_event_scratch,
            transport: &mut transport_snap,
            sample_rate: scr.sample_rate,
            // Host offline flag, forwarded by the shim (`cb_set_render_
            // mode`); read per block so a mid-session toggle applies to
            // the next block without waiting on a re-prep.
            process_mode: ProcessMode::from_u8(inst.render_mode.load(Ordering::Relaxed)),
            output_events: &mut scr.output_events,
            params_fn: None,
            meters_fn: None,
            param_infos: &inst.param_infos,
            min_subblock_samples: inst.min_subblock_samples,
        };
        process_chunked(
            &mut *plugin,
            inst.params_arc.as_ref() as &dyn Params,
            &mut audio_buffer,
            chunk_args,
        );
        let _ = audio_buffer;
        // Narrow rendered f64 output back to host f32 when needed.
        // No-op for `f32` plugins.
        scr.scratch
            .finish_widening(outputs, num_output_channels, len_u32(num_frames));

        // AU v2 (macOS): hand process-emitted parameter changes to the
        // notifier thread so the host's UI / automation reflect values
        // the plugin changed during processing. The host set + listener
        // broadcast takes locks and dispatches host callbacks, so it
        // can't run here on the audio thread - we only push (wait-free)
        // and unpark. A full queue drops the change rather than block.
        // AU v3 (iOS) has no host-notify: the Swift shim polls the
        // parameter tree, matching the editor-side `set_param` split.
        #[cfg(target_os = "macos")]
        if let Some(notifier) = &inst.param_notify {
            let mut pushed = false;
            for event in scr.output_events.iter() {
                if let EventBody::ParamChange { id, value } = event.body {
                    // `value` is plain, as AU wants.
                    if notifier.queue.push((id, f32::from_f64(value))).is_ok() {
                        pushed = true;
                    }
                }
            }
            if pushed {
                notifier.thread.unpark();
            }
        }

        // Refresh latency / tail caches so the host's main-thread
        // queries don't have to touch the plugin. On an actual
        // change, wake the notifier thread to broadcast a
        // `kAudioUnitProperty_Latency` change (AU v2 / macOS). AU v3
        // (iOS) has no Rust->appex notify path; its host re-reads the
        // cached value on its own, unchanged.
        let prev_latency = inst.latency_cache.swap(plugin.latency(), Ordering::Relaxed);
        #[cfg(target_os = "macos")]
        if prev_latency != inst.latency_cache.load(Ordering::Relaxed)
            && let Some(notifier) = &inst.param_notify
        {
            notifier.notify_latency();
        }
        #[cfg(not(target_os = "macos"))]
        let _ = prev_latency;
        inst.tail_cache.store(plugin.tail(), Ordering::Relaxed);
    });
    if !ok {
        unsafe {
            for ch in 0..num_output_channels as usize {
                let ptr = *outputs.add(ch);
                if !ptr.is_null() {
                    std::ptr::write_bytes(ptr, 0, nf);
                }
            }
        }
    }
}

/// Test-only smoke helper for the `rt-paranoid` CI gate: drives a few
/// real process blocks through this wrapper's per-block glue via the
/// shared `cb_process` body (null events / param events / transport,
/// small stereo buffers), returning the steady-state audio-thread
/// allocation count (0 = clean). Vacuously 0 unless the `rt-paranoid`
/// feature installs the checking allocator. Not public API.
#[doc(hidden)]
#[must_use]
pub fn rt_paranoid_smoke<P: PluginExport>() -> u32 {
    const FRAMES: u32 = 512;
    const CH: u32 = 2;
    let frames = FRAMES as usize;
    // SAFETY: constructs, drives, and destroys its own instance; all
    // pointers below outlive each `cb_process` call, buffers sized to
    // `FRAMES`, and the event / param / transport pointers are null
    // (which `cb_process` tolerates).
    unsafe {
        let ctx = cb_create::<P>();
        cb_reset::<P>(ctx, 48_000.0, FRAMES);

        let in_left = vec![0.5f32; frames];
        let in_right = vec![0.5f32; frames];
        let mut out_left = vec![0f32; frames];
        let mut out_right = vec![0f32; frames];
        let in_ptrs: [*const f32; 2] = [in_left.as_ptr(), in_right.as_ptr()];
        let mut out_ptrs: [*mut f32; 2] = [out_left.as_mut_ptr(), out_right.as_mut_ptr()];

        let mut count = 0;
        for _ in 0..3 {
            let ((), n) = audit(|| {
                cb_process::<P>(
                    ctx,
                    in_ptrs.as_ptr(),
                    out_ptrs.as_mut_ptr(),
                    CH,
                    CH,
                    FRAMES,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                );
            });
            count = n;
        }

        assert!(
            out_left.iter().any(|s| s.abs() > 0.0),
            "au smoke: process did not run (output stayed zero)"
        );
        cb_destroy::<P>(ctx);
        count
    }
}

unsafe extern "C" fn cb_param_count<P: PluginExport>(ctx: *mut std::ffi::c_void) -> u32 {
    unsafe {
        let inst = &*ctx.cast::<AuInstance<P>>();
        len_u32(inst.params_arc.count())
    }
}

unsafe extern "C" fn cb_param_get_value<P: PluginExport>(
    ctx: *mut std::ffi::c_void,
    id: u32,
) -> f64 {
    // `Params::get_plain` is hand-implementable author code; firewall a
    // panic so it can't unwind across the C ABI into the host (0.0 default).
    run_extern_callback_with::<P, f64>("au", "param_get_value", 0.0, || unsafe {
        let inst = &*ctx.cast::<AuInstance<P>>();
        inst.params_arc.get_plain(id).unwrap_or(0.0)
    })
}

unsafe extern "C" fn cb_param_set_value<P: PluginExport>(
    ctx: *mut std::ffi::c_void,
    id: u32,
    value: f64,
) {
    // `Params::set_plain` is hand-implementable author code reachable from
    // host automation (legally on the render thread in AU); firewall a
    // panic so it can't abort the host.
    run_extern_callback_with::<P, ()>("au", "param_set_value", (), || unsafe {
        let inst = &*ctx.cast::<AuInstance<P>>();
        inst.params_arc.set_plain(id, value);
    });
}

unsafe extern "C" fn cb_param_format_value<P: PluginExport>(
    ctx: *mut std::ffi::c_void,
    id: u32,
    value: f64,
    out: *mut c_char,
    out_len: u32,
) -> u32 {
    // Author `format_value` can panic; firewall it (0 = no display text).
    run_extern_callback_with::<P, u32>("au", "format_value", 0, || unsafe {
        // `out_len == 0` would underflow on `out_len as usize - 1`
        // and let `copy_nonoverlapping` write past the host-supplied
        // buffer. Treat zero capacity as "host wants nothing".
        if out_len == 0 || out.is_null() {
            return 0;
        }
        let inst = &*ctx.cast::<AuInstance<P>>();
        match inst.params_arc.format_value(id, value) {
            Some(text) => len_u32(copy_c_str(out, out_len as usize, &text)),
            None => 0,
        }
    })
}

unsafe extern "C" fn cb_param_parse_value<P: PluginExport>(
    ctx: *mut std::ffi::c_void,
    id: u32,
    text: *const c_char,
    out_plain: *mut f64,
) -> i32 {
    // Author `parse_value` can panic; firewall it (0 = "not parsed").
    run_extern_callback_with::<P, i32>("au", "parse_value", 0, || unsafe {
        if text.is_null() || out_plain.is_null() {
            return 0;
        }
        let Ok(text) = CStr::from_ptr(text).to_str() else {
            return 0;
        };
        let inst = &*ctx.cast::<AuInstance<P>>();
        // AU parameter values are plain (min..max), so `parse_value`'s
        // result goes straight through - no normalize step like VST3.
        match inst.params_arc.parse_value(id, text) {
            Some(v) => {
                *out_plain = v;
                1
            }
            None => 0,
        }
    })
}

unsafe extern "C" fn cb_state_save<P: PluginExport>(
    ctx: *mut std::ffi::c_void,
    out_data: *mut *mut u8,
    out_len: *mut u32,
) {
    // Pre-zero the out pointers so a panic anywhere in the body below
    // leaves the host seeing an empty blob rather than a stale buffer
    // pointer paired with whatever length was last written.
    unsafe {
        *out_data = std::ptr::null_mut();
        *out_len = 0;
    }
    run_extern_callback_with::<P, ()>("au", "save_state", (), || unsafe {
        let inst = &*ctx.cast::<AuInstance<P>>();
        let (ids, values) = inst.params_arc.collect_values();
        // Read the custom state from the lock-free snapshot the audio
        // thread publishes each block. Never touches the plugin, so it
        // neither stalls a block in flight nor races `process`.
        //
        // Allocator pin: this wrapper allocates with libc `malloc` and
        // the AU shim frees with libc `free`. The Rust global allocator
        // must not appear on either side; mixing allocators is UB.
        let extra = save_extra(&inst.snapshot);
        let persist = inst.params_arc.serialize_persist();
        let blob = state::serialize_state(inst.plugin_id_hash, &ids, &values, &extra, &persist);

        let len = blob.len();
        let ptr = malloc(len).cast::<u8>();
        if ptr.is_null() {
            // malloc failed - `*out_data` is already null and
            // `*out_len` already 0 from the pre-zero above.
            return;
        }
        std::ptr::copy_nonoverlapping(blob.as_ptr(), ptr, len);
        *out_data = ptr;
        *out_len = len_u32(len);
    });
}

unsafe extern "C" fn cb_state_load<P: PluginExport>(
    ctx: *mut std::ffi::c_void,
    data: *const u8,
    len: u32,
) {
    run_extern_callback_with::<P, ()>("au", "load_state", (), || unsafe {
        let inst = &*ctx.cast::<AuInstance<P>>();
        // `slice::from_raw_parts(null, n)` for `n > 0` is UB. Treat
        // `(null, *)` and `(_, 0)` the same as "host gave us nothing".
        if data.is_null() || len == 0 {
            return;
        }
        let blob = slice::from_raw_parts(data, len as usize);
        // Not this plugin's envelope? Offer the bytes to the plugin's
        // `migrate_state` hook (legacy sessions from a pre-truce
        // build that stored foreign bytes under truce's key, or a
        // renamed plugin's envelope).
        if let Some(deserialized) = state::parse_or_migrate::<P>(
            blob,
            inst.plugin_id_hash,
            state::PluginFormat::Au,
            Some("truce_state"),
        ) {
            // Apply params synchronously on the host thread (atomic-safe)
            // so host queries that read parameter values right after
            // `setFullState:` see the restored values without first
            // running a render block.
            state::apply_params(&*inst.params_arc, &deserialized);
            // The custom state goes to the audio thread, published into
            // the snapshot slot at once so a save before the render block
            // that applies it carries it (an idle AU may not render).
            queue_host_state(&inst.snapshot, &inst.pending_state, deserialized);
            notify_state_changed(inst);
        }
    });
}

unsafe extern "C" fn cb_legacy_state_key_count<P: PluginExport>(ctx: *mut std::ffi::c_void) -> u32 {
    unsafe {
        let inst = &*ctx.cast::<AuInstance<P>>();
        len_u32(inst.legacy_key_cstrings.len())
    }
}

unsafe extern "C" fn cb_legacy_state_key_at<P: PluginExport>(
    ctx: *mut std::ffi::c_void,
    index: u32,
) -> *const c_char {
    unsafe {
        let inst = &*ctx.cast::<AuInstance<P>>();
        inst.legacy_key_cstrings
            .get(index as usize)
            .map_or(std::ptr::null(), |k| k.as_ptr())
    }
}

/// Bytes found under a legacy `ClassInfo` key (truce's own entry was
/// absent): offer them to the plugin's `migrate_state` hook and ride
/// the normal restore pipeline on acceptance. Returns 1 when the
/// plugin translated the bytes, 0 when it didn't recognize them.
unsafe extern "C" fn cb_state_load_foreign<P: PluginExport>(
    ctx: *mut std::ffi::c_void,
    key: *const c_char,
    data: *const u8,
    len: u32,
) -> i32 {
    run_extern_callback_with::<P, i32>("au", "migrate_state", 0, || unsafe {
        let inst = &*ctx.cast::<AuInstance<P>>();
        if key.is_null() || data.is_null() || len == 0 {
            return 0;
        }
        let Ok(key) = std::ffi::CStr::from_ptr(key).to_str() else {
            return 0;
        };
        let bytes = slice::from_raw_parts(data, len as usize);
        let Some(migrated) = P::migrate_state(&state::ForeignState::Raw {
            format: state::PluginFormat::Au,
            source_key: Some(key),
            bytes,
        }) else {
            return 0;
        };
        let deserialized = state::with_default_extra::<P>(migrated.into());
        state::apply_params(&*inst.params_arc, &deserialized);
        queue_host_state(&inst.snapshot, &inst.pending_state, deserialized);
        notify_state_changed(inst);
        1
    })
}

unsafe extern "C" fn cb_state_free(data: *mut u8, _len: u32) {
    unsafe {
        if !data.is_null() {
            free(data.cast::<std::ffi::c_void>());
        }
    }
}

// ---------------------------------------------------------------------------
// Factory presets (kAudioUnitProperty_FactoryPresets backing)
// ---------------------------------------------------------------------------

/// One bundled factory preset: the display name handed to the shim
/// (C-string, lives for the process) plus the file to load.
struct FactoryPresetEntry {
    name: CString,
    path: std::path::PathBuf,
}

/// Lazily-enumerated factory presets from the component bundle's
/// `Contents/Resources/Presets/`. One static per shared library, like
/// the registration statics: an AU dylib ships exactly one plugin
/// type, so the single `OnceLock` never sees a second
/// monomorphization. Empty when the bundle ships no presets (or when
/// the dylib isn't inside a component bundle, e.g. the AU v3 appex
/// layout - the shim then reports the property as invalid).
static FACTORY_PRESETS: OnceLock<Vec<FactoryPresetEntry>> = OnceLock::new();

fn factory_presets<P: PluginExport>() -> &'static [FactoryPresetEntry] {
    FACTORY_PRESETS.get_or_init(|| {
        let Some(root) = component_presets_root::<P>() else {
            return Vec::new();
        };
        let info = P::info();
        let mut refs = enumerate_scope(
            &root,
            PresetScope::Factory,
            info.vendor,
            info.name,
            state::shared_plugin_state_hash(&info),
        );
        // The library's `default = true` preset leads the list: hosts
        // treat factory preset 0 as the de-facto initial sound. The
        // stable sort keeps the walk's alphabetical order behind it.
        refs.sort_by_key(|preset| !preset.default);
        refs.into_iter()
            .filter_map(|preset| {
                // Hosts show the factory list flat; keep the category
                // visible the way the LV2 labels do.
                let display = match &preset.category {
                    Some(category) => format!("{category}/{}", preset.name),
                    None => preset.name.clone(),
                };
                Some(FactoryPresetEntry {
                    name: CString::new(display).ok()?,
                    path: preset.path,
                })
            })
            .collect()
    })
}

/// Mirrors the layout `<libc/dlfcn.h>` defines; bound directly like
/// the `malloc` / `free` externs above to keep the crate free of a
/// libc dependency. Field names keep dlfcn's `dli_` prefix so they
/// line up with the C declaration they shadow.
#[repr(C)]
#[allow(clippy::struct_field_names)]
struct DlInfo {
    dli_fname: *const c_char,
    dli_fbase: *mut std::ffi::c_void,
    dli_sname: *const c_char,
    dli_saddr: *mut std::ffi::c_void,
}

unsafe extern "C" {
    fn dladdr(addr: *const std::ffi::c_void, info: *mut DlInfo) -> i32;
}

/// Resolve the factory-presets directory of the bundle this code lives
/// in, via `dladdr` on one of our own functions. Three layouts exist:
///
/// - AU v2 component (macOS): `<X>.component/Contents/MacOS/<X>` with
///   presets in `Contents/Resources/Presets/` (two levels up).
/// - AU v3 framework (macOS): `<F>.framework/Versions/A/<F>` with presets
///   in `Versions/A/Resources/Presets/` (one level up).
/// - AU v3 framework (iOS): `<F>.framework/<F>` - a shallow bundle, so
///   presets live in a flat `<F>.framework/Presets/` (one level up; a
///   `Resources/` subdir would make iOS installd reject the framework).
fn component_presets_root<P: PluginExport>() -> Option<std::path::PathBuf> {
    let mut info = DlInfo {
        dli_fname: std::ptr::null(),
        dli_fbase: std::ptr::null_mut(),
        dli_sname: std::ptr::null(),
        dli_saddr: std::ptr::null_mut(),
    };
    let probe = cb_factory_preset_count::<P> as *const std::ffi::c_void;
    // SAFETY: `probe` is a function in this image; `dladdr` only
    // writes into the out-struct on success.
    if unsafe { dladdr(probe, &raw mut info) } == 0 || info.dli_fname.is_null() {
        return None;
    }
    // SAFETY: `dli_fname` is a NUL-terminated path owned by dyld.
    let exe = unsafe { std::ffi::CStr::from_ptr(info.dli_fname) };
    let exe = std::path::Path::new(exe.to_str().ok()?);
    let parent = exe.parent()?;
    // Probe order: macOS `Resources/Presets` two levels up (AU v2
    // component) and one level up (AU v3 framework), then the iOS flat
    // `Presets/` one level up.
    [
        parent.parent().map(|d| d.join("Resources/Presets")),
        Some(parent.join("Resources/Presets")),
        Some(parent.join("Presets")),
    ]
    .into_iter()
    .flatten()
    .find(|root| root.is_dir())
}

unsafe extern "C" fn cb_factory_preset_count<P: PluginExport>(_ctx: *mut std::ffi::c_void) -> u32 {
    run_extern_callback_with::<P, u32>("au", "factory_preset_count", 0, || {
        len_u32(factory_presets::<P>().len())
    })
}

unsafe extern "C" fn cb_factory_preset_name<P: PluginExport>(
    _ctx: *mut std::ffi::c_void,
    index: u32,
) -> *const c_char {
    run_extern_callback_with::<P, *const c_char>(
        "au",
        "factory_preset_name",
        std::ptr::null(),
        || {
            factory_presets::<P>()
                .get(index as usize)
                .map_or(std::ptr::null(), |entry| entry.name.as_ptr())
        },
    )
}

unsafe extern "C" fn cb_factory_preset_load<P: PluginExport>(
    ctx: *mut std::ffi::c_void,
    index: u32,
) -> i32 {
    run_extern_callback_with::<P, i32>("au", "factory_preset_load", 0, || unsafe {
        let inst = &*ctx.cast::<AuInstance<P>>();
        let Some(entry) = factory_presets::<P>().get(index as usize) else {
            return 0;
        };
        let Some(deserialized) = load_preset_file(&entry.path, inst.plugin_id_hash) else {
            return 0;
        };
        let deserialized = state::with_default_extra::<P>(deserialized);
        // Same apply path as cb_state_load: params synchronously on
        // the host thread, the custom state published and handed to
        // the audio thread, editor notified.
        state::apply_params(&*inst.params_arc, &deserialized);
        queue_host_state(&inst.snapshot, &inst.pending_state, deserialized);
        notify_state_changed(inst);
        1
    })
}

// ---------------------------------------------------------------------------
// Output event callbacks (plugin → host MIDI)
// ---------------------------------------------------------------------------

// UMP MIDI 2.0 CV decoder lives in `truce-core::ump` so the same
// codec backs CLAP's `CLAP_EVENT_MIDI2` path and AU's MIDIEventList
// path.

/// Map a truce `Event` body to a 3-byte AU MIDI packet. Returns
/// `None` for event types that don't fit (MIDI 2.0, `ParamChange`,
/// Transport, etc.).
fn try_encode_au_midi(event: &Event) -> Option<AuMidiEvent> {
    // The MIDI 1.0 byte output path (AU v2, and AU v3 in 1.0-protocol
    // mode). AU v3 in 2.0 mode emits UMP via `try_encode_au_ump`, so a
    // 2.0 variant only reaches here on a 1.0 transport - down-convert it.
    let body = downconvert_to_midi1(&event.body).unwrap_or(event.body);
    let (status, data1, data2) = match &body {
        EventBody::NoteOn {
            channel,
            note,
            velocity,
            ..
        } => (0x90 | (channel & 0x0F), *note, *velocity),
        EventBody::NoteOff {
            channel,
            note,
            velocity,
            ..
        } => (0x80 | (channel & 0x0F), *note, *velocity),
        EventBody::ControlChange {
            channel, cc, value, ..
        } => (0xB0 | (channel & 0x0F), *cc, *value),
        EventBody::Aftertouch {
            channel,
            note,
            pressure,
            ..
        } => (0xA0 | (channel & 0x0F), *note, *pressure),
        EventBody::ChannelPressure {
            channel, pressure, ..
        } => (0xD0 | (channel & 0x0F), *pressure, 0),
        EventBody::PitchBend { channel, value, .. } => {
            let (lsb, msb) = pitch_bend_to_bytes(*value);
            (0xE0 | (channel & 0x0F), lsb, msb)
        }
        EventBody::ProgramChange {
            channel, program, ..
        } => (0xC0 | (channel & 0x0F), *program, 0),
        _ => return None,
    };
    Some(AuMidiEvent {
        sample_offset: event.sample_offset,
        status,
        data1,
        data2,
        port: event.port,
    })
}

/// Plugin latency in samples, for the host's delay compensation.
/// Reads the atomic cache the audio thread refreshes each block (and
/// `cb_reset` / `cb_create` seed) rather than touching the plugin,
/// so a host's main-thread property query never contends with render.
unsafe extern "C" fn cb_latency_samples<P: PluginExport>(ctx: *mut std::ffi::c_void) -> u32 {
    unsafe {
        if ctx.is_null() {
            return 0;
        }
        (*ctx.cast::<AuInstance<P>>())
            .latency_cache
            .load(Ordering::Relaxed)
    }
}

/// Plugin release-tail length in samples. Same cache/threading story
/// as [`cb_latency_samples`].
unsafe extern "C" fn cb_tail_samples<P: PluginExport>(ctx: *mut std::ffi::c_void) -> u32 {
    unsafe {
        if ctx.is_null() {
            return 0;
        }
        (*ctx.cast::<AuInstance<P>>())
            .tail_cache
            .load(Ordering::Relaxed)
    }
}

unsafe extern "C" fn cb_output_event_count<P: PluginExport>(ctx: *mut std::ffi::c_void) -> u32 {
    unsafe {
        let inst = &*ctx.cast::<AuInstance<P>>();
        let audio = inst.audio.enter();
        let n = audio
            .output_events
            .iter()
            .filter(|e| try_encode_au_midi(e).is_some())
            .count();
        len_u32(n)
    }
}

unsafe extern "C" fn cb_output_event_at<P: PluginExport>(
    ctx: *mut std::ffi::c_void,
    index: u32,
    out: *mut AuMidiEvent,
) {
    unsafe {
        let inst = &*ctx.cast::<AuInstance<P>>();
        let audio = inst.audio.enter();
        if let Some(mut packet) = audio
            .output_events
            .iter()
            .filter_map(try_encode_au_midi)
            .nth(index as usize)
        {
            // Route to the plugin's chosen MIDI output cable; an
            // out-of-range port lands on 0. The appex passes `port`
            // straight to `midiOutputEventBlock`.
            packet.port = route_midi_port(packet.port, P::info().midi_output_ports);
            *out = packet;
        }
    }
}

/// The UMP protocol a `MIDIEventList` stream is declared in. Crosses
/// the appex FFI as a `u32` (`1` / `2`); anything else defaults to
/// 2.0, the protocol `CoreMIDI` hosts translate natively.
#[derive(Clone, Copy, PartialEq, Eq)]
enum UmpProtocol {
    Midi1,
    Midi2,
}

impl UmpProtocol {
    fn from_wire(protocol: u32) -> Self {
        if protocol == 1 {
            Self::Midi1
        } else {
            Self::Midi2
        }
    }
}

/// Encode a channel-voice event into UMP for AU v3's `MIDIEventList`
/// output, in the stream's declared protocol. The UMP spec forbids
/// mixing MT 0x2 (1.0 CV) and MT 0x4 (2.0 CV) packets in one protocol
/// stream, so events convert across dialects instead: a 1.0 body
/// widens for a 2.0 stream, a 2.0 body narrows (lossy) for a 1.0
/// stream, and a 2.0-only body with no 1.0 form drops there. Returns
/// `None` for bodies that aren't channel voice (`SysEx` flattens to
/// its own packet chain in [`au_ump_packet_at`]; transport /
/// automation don't ride UMP).
fn try_encode_au_ump(event: &Event, protocol: UmpProtocol) -> Option<AuUmpEvent> {
    let (word_count, words) = match protocol {
        UmpProtocol::Midi2 => (
            2u8,
            encode_ump_channel_voice_2(&event.body).or_else(|| {
                upconvert_to_midi2(&event.body)
                    .as_ref()
                    .and_then(encode_ump_channel_voice_2)
            })?,
        ),
        UmpProtocol::Midi1 => (
            1u8,
            encode_ump_channel_voice_1(&event.body).or_else(|| {
                downconvert_to_midi1(&event.body)
                    .as_ref()
                    .and_then(encode_ump_channel_voice_1)
            })?,
        ),
    };
    Some(AuUmpEvent {
        sample_offset: event.sample_offset,
        cable: event.port,
        word_count,
        reserved: [0; 2],
        words,
    })
}

/// UMP packets `event` contributes to the output stream: channel voice
/// is one packet (or zero when it has no form in the stream's
/// protocol), `SysEx` is its whole `SysEx`-7 chain (one 64-bit packet
/// per 6 payload bytes, valid in either protocol).
fn au_ump_packet_count(list: &EventList, event: &Event, protocol: UmpProtocol) -> usize {
    if matches!(event.body, EventBody::SysEx { .. }) {
        sysex7_packet_count(list.sysex_bytes(&event.body).len())
    } else {
        usize::from(try_encode_au_ump(event, protocol).is_some())
    }
}

/// Resume point for the sequential UMP output drain. `output_ump_at`
/// addresses the flattened packet stream by index; without a cursor
/// every call rescans from the head, turning a SysEx-heavy drain
/// quadratic (one large `SysEx` is thousands of packets in a single
/// render).
struct UmpDrainCursor {
    /// Packets contributed by events before [`Self::event_pos`].
    packets_before: usize,
    /// Event position the next lookup resumes from.
    event_pos: usize,
    /// Protocol the positions were computed for.
    protocol: UmpProtocol,
}

impl UmpDrainCursor {
    /// Head of the stream; also the per-block reset value.
    const HEAD: Self = Self {
        packets_before: 0,
        event_pos: 0,
        protocol: UmpProtocol::Midi2,
    };
}

/// The `index`-th packet of the flattened UMP output stream. Resumes
/// from `cursor` when the query continues forward in the same
/// protocol (the appex drains indices in ascending order); a
/// backwards or cross-protocol query restarts at the head.
fn au_ump_packet_at(
    list: &EventList,
    index: usize,
    protocol: UmpProtocol,
    cursor: &mut UmpDrainCursor,
) -> Option<AuUmpEvent> {
    if protocol != cursor.protocol || index < cursor.packets_before {
        *cursor = UmpDrainCursor {
            protocol,
            ..UmpDrainCursor::HEAD
        };
    }
    let mut remaining = index - cursor.packets_before;
    for (pos, event) in list.iter().enumerate().skip(cursor.event_pos) {
        let n = au_ump_packet_count(list, event, protocol);
        if remaining < n {
            cursor.event_pos = pos;
            cursor.packets_before = index - remaining;
            if matches!(event.body, EventBody::SysEx { .. }) {
                // SysEx carries no group; packets go out on group 0. The
                // cable still routes by the event's port.
                let words = encode_sysex7_packet(0, list.sysex_bytes(&event.body), remaining)?;
                return Some(AuUmpEvent {
                    sample_offset: event.sample_offset,
                    cable: event.port,
                    word_count: 2,
                    reserved: [0; 2],
                    words: [words[0], words[1], 0, 0],
                });
            }
            return try_encode_au_ump(event, protocol);
        }
        remaining -= n;
    }
    None
}

unsafe extern "C" fn cb_output_ump_count<P: PluginExport>(
    ctx: *mut std::ffi::c_void,
    protocol: u32,
) -> u32 {
    unsafe {
        let inst = &*ctx.cast::<AuInstance<P>>();
        let audio = inst.audio.enter();
        let list = &audio.output_events;
        let protocol = UmpProtocol::from_wire(protocol);
        len_u32(
            list.iter()
                .map(|e| au_ump_packet_count(list, e, protocol))
                .sum(),
        )
    }
}

unsafe extern "C" fn cb_output_ump_at<P: PluginExport>(
    ctx: *mut std::ffi::c_void,
    protocol: u32,
    index: u32,
    out: *mut AuUmpEvent,
) {
    unsafe {
        let inst = &*ctx.cast::<AuInstance<P>>();
        let mut audio = inst.audio.enter();
        let scr = &mut *audio;
        if let Some(mut packet) = au_ump_packet_at(
            &scr.output_events,
            index as usize,
            UmpProtocol::from_wire(protocol),
            &mut scr.ump_drain_cursor,
        ) {
            // Route the cable like the byte path (out-of-range lands
            // on 0); the appex passes it to `midiOutputEventListBlock`.
            packet.cable = route_midi_port(packet.cable, P::info().midi_output_ports);
            *out = packet;
        }
    }
}

/// `SysEx` input for AU v2. The shim's `au_v2_sysex` strips the
/// `0xF0`/`0xF7` framing and calls this once per complete message. AU v2
/// does **not** serialize `MusicDeviceSysEx` against `AudioUnitRender`,
/// so the host may call this on any thread while `cb_process` is running
/// on the audio thread. It must therefore never touch the audio-thread-
/// owned scratch: it copies the bytes into a recycled buffer and queues
/// it lock-free ([`SysExQueue`]); `cb_process` drains the queue into the
/// event pool at the block top. AU v3 takes the in-line `events2`
/// `SysEx`-7/8 path instead and never calls this.
unsafe extern "C" fn cb_au_push_sysex_input<P: PluginExport>(
    ctx: *mut std::ffi::c_void,
    sample_offset: u32,
    bytes: *const u8,
    len: u32,
) {
    // Firewalled like the other extern boundaries: a panic here (unlike
    // before) must not unwind across the C ABI and abort the host.
    run_extern_callback_with::<P, ()>("au", "sysex_input", (), || unsafe {
        let inst = &*ctx.cast::<AuInstance<P>>();
        if bytes.is_null() || len == 0 {
            return;
        }
        let slice = std::slice::from_raw_parts(bytes, len as usize);
        queue_sysex_input(&inst.sysex_free, &inst.sysex_ready, sample_offset, slice);
    });
}

unsafe extern "C" fn cb_output_sysex_count<P: PluginExport>(ctx: *mut std::ffi::c_void) -> u32 {
    unsafe {
        let inst = &*ctx.cast::<AuInstance<P>>();
        let audio = inst.audio.enter();
        len_u32(
            audio
                .output_events
                .iter()
                .filter(|e| matches!(e.body, EventBody::SysEx { .. }))
                .count(),
        )
    }
}

unsafe extern "C" fn cb_output_sysex_at<P: PluginExport>(
    ctx: *mut std::ffi::c_void,
    index: u32,
    out_delta_frames: *mut u32,
    out_bytes: *mut *const u8,
    out_len: *mut u32,
) {
    unsafe {
        let inst = &*ctx.cast::<AuInstance<P>>();
        let audio = inst.audio.enter();
        if let Some(event) = audio
            .output_events
            .iter()
            .filter(|e| matches!(e.body, EventBody::SysEx { .. }))
            .nth(index as usize)
        {
            let bytes = audio.output_events.sysex_bytes(&event.body);
            *out_delta_frames = event.sample_offset;
            *out_bytes = bytes.as_ptr();
            *out_len = len_u32(bytes.len());
        }
    }
}

// ---------------------------------------------------------------------------
// GUI callbacks
// ---------------------------------------------------------------------------

unsafe extern "C" fn cb_gui_has_editor<P: PluginExport>(ctx: *mut std::ffi::c_void) -> i32 {
    // The editor builder is author code; firewall its lazy construction so
    // a panic there can't unwind across the C ABI (0 = "no editor").
    run_extern_callback_with::<P, i32>("au", "gui_has_editor", 0, || unsafe {
        if ctx.is_null() {
            return 0;
        }
        let inst = &*ctx.cast::<AuInstance<P>>();
        // AU v2 answers `GetPropertyInfo(CocoaUI)` through here on whatever
        // thread the host queries properties from. The `gui` cell belongs to
        // the main thread, and building an editor isn't main-safe either
        // (constructors read `NSScreen` for the backing scale), so off main
        // answer from the main thread's cached result - or "yes" until it
        // has one: `uiViewForAudioUnit` (main) builds the editor and returns
        // nil if there's none.
        if !is_main_thread() {
            return i32::from(inst.has_editor.load(Ordering::Acquire) != HAS_EDITOR_NO);
        }
        // `try_enter`, not `enter`: the host can query `hasEditor` synchronously
        // during a layout pass (from `viewDidLayoutSubviews`) while an outer
        // editor callback still holds the cell. `enter` would alias the live
        // `&mut` in release. The first (non-re-entrant) call builds the editor;
        // a re-entrant call defers - the outer holder already has one - and
        // reports `0` this frame rather than aliasing.
        let Some(mut gui) = gui_try_enter(inst) else {
            return 0;
        };
        ensure_editor(inst, &mut gui);
        i32::from(gui.editor.is_some())
    })
}

/// Used by the AU v3 Swift shim in `viewDidLayoutSubviews` to
/// decide whether to forward host bounds changes to the editor,
/// and by the AU v2 `uiViewForAudioUnit:withSize:` path to pick
/// between the host's `preferredSize` and the editor's natural
/// size. Returns 1 / 0 mapping to "yes / no resizable".
unsafe extern "C" fn cb_gui_can_resize<P: PluginExport>(ctx: *mut std::ffi::c_void) -> i32 {
    // `Editor::can_resize` is author code; firewall it (0 = "not resizable").
    run_extern_callback_with::<P, i32>("au", "gui_can_resize", 0, || unsafe {
        if ctx.is_null() {
            return 0;
        }
        let inst = &*ctx.cast::<AuInstance<P>>();
        // `try_enter`, not `enter`: the host can query `canResize` synchronously
        // from `viewDidLayoutSubviews` (driven by a plugin `request_resize`)
        // while an outer editor callback still holds the cell. `enter` would
        // hand out a second aliasing `&mut` in release. Report not-resizable
        // this frame - the firewall's `0` default - when busy.
        let Some(gui) = gui_try_enter(inst) else {
            return 0;
        };
        i32::from(gui.editor.as_ref().is_some_and(|e| e.can_resize()))
    })
}

unsafe extern "C" fn cb_gui_wants_idle<P: PluginExport>(ctx: *mut std::ffi::c_void) -> i32 {
    run_extern_callback_with::<P, i32>("au", "gui_wants_idle", 1, || unsafe {
        if ctx.is_null() {
            return 1;
        }
        let inst = &*ctx.cast::<AuInstance<P>>();
        // Busy cell or no editor yet: assume it wants idle (the safe side).
        gui_try_enter(inst).map_or(1, |gui| {
            i32::from(gui.editor.as_ref().is_none_or(|e| e.wants_idle()))
        })
    })
}

/// Whether the editor locks its aspect ratio. The AU v3 Swift shim
/// refuses an off-aspect host resize (Logic's 4:3 view configuration,
/// which would letterbox the layout) only for a locked editor, so a
/// free-aspect editor can still follow a non-uniform drag.
unsafe extern "C" fn cb_gui_has_aspect_lock<P: PluginExport>(ctx: *mut std::ffi::c_void) -> i32 {
    // `Editor::aspect_ratio` is author code; firewall it. The fallback (`1`)
    // keeps the shim's aspect guard, the pre-v7 behaviour.
    run_extern_callback_with::<P, i32>("au", "gui_has_aspect_lock", 1, || unsafe {
        if ctx.is_null() {
            return 1;
        }
        let inst = &*ctx.cast::<AuInstance<P>>();
        // `try_enter`: same layout-pass re-entry guard as `cb_gui_can_resize`;
        // report locked (the safe default) when busy.
        let Some(gui) = gui_try_enter(inst) else {
            return 1;
        };
        i32::from(
            gui.editor
                .as_ref()
                .is_none_or(|e| e.aspect_ratio().is_some()),
        )
    })
}

/// Host-driven `set_size`. The AU v2 Cocoa view's
/// `setFrameSize:` / superview-frame observer calls this when the
/// host resizes its outer container; the AU v3 Swift shim calls
/// it from `viewDidLayoutSubviews`. Clamps to the editor's
/// `min_size` / `max_size` / `aspect_ratio` so a host dragging
/// below the editor's floor doesn't clip widgets (mirrors the
/// CLAP and VST3 wrappers).
unsafe extern "C" fn cb_gui_set_size<P: PluginExport>(ctx: *mut std::ffi::c_void, w: u32, h: u32) {
    // `Editor::set_size` / `can_resize` are author code; firewall them.
    run_extern_callback_with::<P, ()>("au", "gui_set_size", (), || unsafe {
        if ctx.is_null() || w == 0 || h == 0 {
            return;
        }
        let inst = &*ctx.cast::<AuInstance<P>>();
        // `try_enter`, not `enter`: if `editor.set_size` (driven by a plugin
        // `request_resize`) ever makes the host re-drive layout synchronously
        // back into this callback on the same thread, `enter` would
        // double-enter the still-held cell. Skipping a re-entrant commit is
        // safe - the host re-asserts the size on its next layout pass.
        let Some(mut gui) = gui_try_enter(inst) else {
            return;
        };
        if let Some(editor) = gui.editor.as_mut()
            && editor.can_resize()
        {
            let (cw, ch) = fit_logical_size(w, h, editor.as_ref());
            editor.set_size(cw, ch);
        }
        // A `gui_close` that re-entered during the layout above (hitting a
        // held cell) runs when `gui` drops here, before we return into the
        // host's teardown that drops the container.
    });
}

unsafe extern "C" fn cb_gui_get_size<P: PluginExport>(
    ctx: *mut std::ffi::c_void,
    w: *mut u32,
    h: *mut u32,
) {
    // The editor builder + `Editor::size` are author code; firewall them so
    // a panic can't unwind across the C ABI.
    run_extern_callback_with::<P, ()>("au", "gui_get_size", (), || unsafe {
        if ctx.is_null() {
            return;
        }
        // Lazily install the editor here too. Some AU validators
        // (`auval`, Logic Pro's plugin validator) call `..._get_size`
        // before `..._has_editor`, which is the canonical install
        // site. Without the lazy install here those validators see
        // `inst.editor == None` and silently receive a 0x0 view,
        // which shows up as "plugin reports invalid size" in their
        // reports.
        let inst = &*ctx.cast::<AuInstance<P>>();
        // `try_enter`: same synchronous-relayout re-entry guard as
        // `cb_gui_set_size`. If busy, report the size the plugin last
        // requested (still pending), leaving the host's value when there is
        // none - never re-enter the cell.
        let Some(mut gui) = gui_try_enter(inst) else {
            let packed = inst.pending_resize.load(Ordering::Relaxed);
            if packed != 0 {
                #[allow(clippy::cast_possible_truncation)]
                {
                    *w = (packed >> 32) as u32;
                    *h = packed as u32;
                }
            }
            return;
        };
        ensure_editor(inst, &mut gui);
        // Apply a resize the plugin requested re-entrantly through
        // `request_resize` (deferred there because the `gui` cell was held)
        // before reporting the size, so the host sees the value the plugin
        // asked for. A re-request from this `set_size` re-stashes and lands on
        // the next query.
        let packed = inst.pending_resize.swap(0, Ordering::Relaxed);
        if packed != 0
            && let Some(editor) = gui.editor.as_mut()
        {
            #[allow(clippy::cast_possible_truncation)]
            let (rw, rh) = ((packed >> 32) as u32, packed as u32);
            editor.set_size(rw, rh);
        }
        if let Some(ref editor) = gui.editor {
            // AU is macOS-only; hosts embed our NSView inside a Cocoa
            // container at logical-point coordinates and AppKit handles
            // the Retina backing transparently. Report the editor size
            // as-is - no scaling.
            let (ew, eh) = editor.size();
            *w = ew;
            *h = eh;
        }
    });
}

unsafe extern "C" fn cb_gui_open<P: PluginExport>(
    ctx: *mut std::ffi::c_void,
    parent: *mut std::ffi::c_void,
) {
    // `editor.open` runs author GUI-construction code that can panic;
    // firewall it so the panic can't unwind across the C ABI.
    run_extern_callback_with::<P, ()>("au", "gui_open", (), || {
        // AU is macOS+iOS-only at runtime. Linux/Windows builds compile
        // the wrapper crate for completeness (it's part of the workspace
        // build matrix) but the body references AppKit / UIKit /
        // AUEventListener APIs that don't exist off-Apple. Stubbing the
        // body keeps the FFI table population in `register_au_inner`
        // type-checking on every platform.
        #[cfg(not(any(target_os = "macos", target_os = "ios")))]
        {
            let _ = ctx;
            let _ = parent;
            let _ = std::marker::PhantomData::<P>;
        }
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        unsafe {
            let inst = &*ctx.cast::<AuInstance<P>>();
            let mut gui = gui_enter(inst);
            // Shut the gate for the open itself: a re-open without a close
            // (AU v2 never reports one) would otherwise keep ticking an editor
            // whose new `open` panicked. Reopened below once `open` returns.
            gui.idle_clock.close();
            // A close left pending by a previous view belongs to that view;
            // drop it so it can't close the editor we're about to open.
            inst.pending_close.store(false, Ordering::Relaxed);
            if let Some(ref mut editor) = gui.editor {
                let params = Arc::clone(&inst.params_arc);
                let meter_store = Arc::clone(&inst.meter_store);
                let snapshot = Arc::clone(&inst.snapshot);
                let ctx_raw = SendPtr::new(ctx);
                let params_for_set = params.clone();
                let params_for_get = params.clone();
                let params_for_plain = params.clone();
                let params_for_fmt = params.clone();
                let params_for_ctx = params.clone();
                let task_spawner_for_ctx = inst.task_spawner.clone();
                let pending_state_for_set = inst.pending_state.clone();
                let snapshot_for_set = Arc::clone(&inst.snapshot);
                let transport_slot = inst.transport_slot.clone();
                let ctx_for_begin = ctx_raw;
                let ctx_for_end = ctx_raw;
                // iOS AU v3 hosts the editor inside an .appex; v2's
                // `AUEventListener` doesn't exist there. Parameter
                // changes from the editor flow to the host directly
                // through the AUParameterTree's setter (handled by the
                // Swift shim). The begin/set/end closures are no-ops on
                // iOS so the plugin's editor code stays platform-agnostic.
                let context = PluginContext::from_closures(
                    ClosureBridge {
                        #[cfg(target_os = "macos")]
                        begin_edit: Box::new(move |id| {
                            // Broadcasts kAudioUnitEvent_BeginParameterChangeGesture
                            // via AUEventListenerNotify so hosts (Logic, Live,
                            // Reaper) group subsequent set_param calls into one
                            // undo step and one automation gesture.
                            truce_au_v2_host_begin_param_gesture(
                                ctx_for_begin.as_ptr().cast_mut(),
                                id,
                            );
                        }),
                        #[cfg(target_os = "ios")]
                        begin_edit: Box::new(move |_id| {
                            let _ = ctx_for_begin;
                        }),
                        #[cfg(target_os = "macos")]
                        set_param: Box::new(move |id, value| {
                            // One combined trait dispatch (set_normalized
                            // + get_plain) instead of two - the
                            // `#[derive(Params)]` impl can compute both in
                            // a single match-arm walk.
                            let plain = f32::from_f64(
                                params_for_set.set_normalized_returning_plain(id, value),
                            );
                            truce_au_v2_host_set_param(ctx_raw.as_ptr().cast_mut(), id, plain);
                        }),
                        #[cfg(target_os = "ios")]
                        set_param: Box::new(move |id, value| {
                            // No host-notify on iOS; just write the
                            // normalised value through. The Swift shim
                            // polls the parameter tree.
                            let _ = ctx_raw;
                            let _ = params_for_set.set_normalized_returning_plain(id, value);
                        }),
                        #[cfg(target_os = "macos")]
                        end_edit: Box::new(move |id| {
                            // Closes the gesture started by begin_edit so the
                            // host commits the undo group / stops automation
                            // recording.
                            truce_au_v2_host_end_param_gesture(ctx_for_end.as_ptr().cast_mut(), id);
                        }),
                        #[cfg(target_os = "ios")]
                        end_edit: Box::new(move |_id| {
                            let _ = ctx_for_end;
                        }),
                        request_resize: Box::new(move |w, h| {
                            // AU v2 has no host-driven resize API: the
                            // host observes the plug-in's NSView frame
                            // via AppKit and updates its container in
                            // response. So `ctx.request_resize` here
                            // routes back into the editor's own
                            // `set_size`, which resizes the baseview
                            // NSView; AppKit propagates the frame
                            // change to the host as a notification.
                            //
                            // SAFETY: `ctx_raw` points at the live
                            // `AuInstance<P>`. The closure runs on the
                            // GUI thread, same as `cb_gui_open` which
                            // installed it.
                            if w == 0 || h == 0 {
                                return false;
                            }
                            let inst = &*ctx_raw.as_ptr().cast::<AuInstance<P>>();
                            // An author can call this from inside an `Editor`
                            // method (`set_size`, `state_changed`) that a GUI
                            // callback invoked while holding the `gui` cell -
                            // re-entering `enter()` there is same-thread
                            // aliasing UB. `try_enter` applies the resize when
                            // the cell is free (the common editor-loop path)
                            // and otherwise stashes it for `cb_gui_get_size` to
                            // apply on the next size query.
                            if let Some(mut gui) = gui_try_enter(inst) {
                                gui.editor.as_mut().is_some_and(|e| e.set_size(w, h))
                            } else {
                                inst.pending_resize
                                    .store((u64::from(w) << 32) | u64::from(h), Ordering::Relaxed);
                                true
                            }
                        }),
                        get_param: Box::new(move |id| {
                            params_for_get.get_normalized(id).unwrap_or(0.0)
                        }),
                        get_param_plain: Box::new(move |id| {
                            params_for_plain.get_plain(id).unwrap_or(0.0)
                        }),
                        format_param: Box::new(move |id| {
                            let plain = params_for_fmt.get_plain(id).unwrap_or(0.0);
                            params_for_fmt
                                .format_value(id, plain)
                                .unwrap_or_else(|| format!("{plain:.1}"))
                        }),
                        get_meter: Box::new(move |id| meter_store.read(id)),
                        get_state: Box::new(move || {
                            // Editor state read: lock-free, reads the snapshot
                            // the audio thread publishes each block. Never
                            // touches the plugin, so an editor read can't
                            // stall audio.
                            save_extra(&snapshot)
                        }),
                        set_state: Box::new(move |bytes| {
                            // The editor sends RAW custom-state bytes -
                            // exactly what `save_state()` emits and
                            // `get_state` above returns - NOT a full
                            // `serialize_state` envelope. Route them to the
                            // plugin's `load_state` on the audio thread via
                            // the same handoff queue the host load path uses
                            // (the queue is what avoids aliasing
                            // `process()`'s `&mut plugin`). No params ride
                            // along: the editor mutates params through
                            // `set_param`. Publish first, as the host load
                            // path does, so a save or `get_state` before the
                            // render block that applies it sees the new state.
                            publish_loaded_extra(&snapshot_for_set, Some(&bytes));
                            let _ = pending_state_for_set.force_push(state::DeserializedState {
                                params: Vec::new(),
                                extra: Some(bytes),
                                persist: Vec::new(),
                            });
                        }),
                        transport: Box::new(move || transport_slot.read()),
                    },
                    params_for_ctx,
                )
                .with_tasks(task_spawner_for_ctx);
                #[cfg(target_os = "macos")]
                let handle = RawWindowHandle::AppKit(parent);
                #[cfg(target_os = "ios")]
                let handle = RawWindowHandle::UiKit(parent);
                editor.open(handle, context);
            }
            // Open the idle gate only now that `editor.open` has returned: a
            // panic in it (caught by the firewall) or an early return above
            // leaves the editor windowless, and `idle` must not reach it. Also
            // clears the baseline so the first `dt` after a reopen reads zero.
            gui.idle_clock.open();
        }
    });
}

/// Run the editor's `close` if one is open, firewalling the author's
/// `close` (wgpu surface drop, baseview `NSView` removal) so a panic can't
/// cross the FFI line as an unhandled `ObjC` exception. The editor struct is
/// kept, not dropped - only its window / GPU resources are released, and the
/// next `gui_open` reopens it in place (see `cb_gui_close`).
unsafe fn au_close_editor(gui: &mut AuGui) {
    // Shut the idle gate first: the kept editor must not see the view's
    // `NSTimer` (or a re-entrant tick) after its window is gone.
    gui.idle_clock.close();
    if let Some(editor) = gui.editor.as_mut() {
        let editor_ptr: *mut dyn Editor = editor.as_mut();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            (*editor_ptr).close();
        }));
    }
}

unsafe extern "C" fn cb_gui_close<P: PluginExport>(ctx: *mut std::ffi::c_void) {
    unsafe {
        let inst = &*ctx.cast::<AuInstance<P>>();
        // `try_enter`, not `enter`: a host can drive `gui_close` synchronously
        // from inside another editor callback's layout pass (the AU
        // `viewDidLayoutSubviews` re-entry chain), so `enter` would alias the
        // live `&mut` in release. When busy, stash a `pending_close` that the
        // outer holder runs as it releases the cell (see `GuiHold`): the AU
        // v3 template drops the container right after `gui_close` and never
        // re-drives it, so the skipped close must not be lost.
        let Some(mut gui) = gui_try_enter(inst) else {
            inst.pending_close.store(true, Ordering::Relaxed);
            return;
        };
        au_close_editor(&mut gui);
        // This close covers any that re-entered during it; don't let the
        // guard run a second `close` on the already-closed editor.
        inst.pending_close.store(false, Ordering::Relaxed);
        // Keep the editor alive - just closed, not dropped.
        //
        // Dropping the editor here would synchronously deallocate its
        // baseview NSWindow + content NSView. Logic / Pro Tools tend
        // to call `gui_close` from inside their own NSTimer fire or
        // a `[CALayer display]` callback, both of which run inside an
        // implicit autorelease pool that's about to pop. If
        // `[NSTimer invalidate]` (which baseview's drop chain calls
        // via `WindowHandle::drop`) re-enters that pool's pop
        // sequence, the host crashes inside `objc_release` on a
        // freed `NSAutoreleasePool*`. The editor's `close()` has
        // already released the NSView contents and Metal resources;
        // the lightweight Rust struct that survives is reopened
        // in-place by the next `gui_open` call.
    }
}

/// Editor idle tick, driven ~60fps by the AU v2 view's `NSTimer` and the
/// AU v3 view controller's `Timer`.
/// `editor.idle` is author code reachable across the `ObjC` boundary, so
/// firewall it. `try_enter`, not `enter`: the timer can fire during an
/// outer editor callback (the `viewDidLayoutSubviews` re-entry chain) - skip
/// that frame rather than alias. No editor open -> no-op (`idle_clock`
/// gates it; the editor object survives close).
unsafe extern "C" fn cb_gui_idle<P: PluginExport>(ctx: *mut std::ffi::c_void) {
    run_extern_callback_with::<P, ()>("au", "gui_idle", (), || unsafe {
        let inst = &*ctx.cast::<AuInstance<P>>();
        let Some(mut gui) = gui_try_enter(inst) else {
            return;
        };
        let Some(dt) = gui.idle_clock.tick() else {
            return;
        };
        if let Some(editor) = gui.editor.as_mut() {
            editor.idle(dt);
        }
        // A `gui_close` that re-entered during `idle` (Logic / Pro Tools
        // drive close from inside their NSTimer fire) runs when `gui` drops.
    });
}

unsafe extern "C" {
    fn malloc(size: usize) -> *mut std::ffi::c_void;
    fn free(ptr: *mut std::ffi::c_void);
}

// AU v2 host-side automation notifiers: gated to macOS because v2 is
// macOS-only. iOS uses AU v3 exclusively, where host notification
// goes through the parameter tree directly.
#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn truce_au_v2_host_set_param(ctx: *mut std::ffi::c_void, param_id: u32, value: f32);
    fn truce_au_v2_host_begin_param_gesture(ctx: *mut std::ffi::c_void, param_id: u32);
    fn truce_au_v2_host_end_param_gesture(ctx: *mut std::ffi::c_void, param_id: u32);
    fn truce_au_v2_host_latency_changed(ctx: *mut std::ffi::c_void);
}

// ---------------------------------------------------------------------------
// Registration: called once from the export_au! macro
// ---------------------------------------------------------------------------

/// Register the plugin with the AU system. Must be called once at load time
/// (typically from a constructor function generated by `export_au!`).
/// Host-facing AU display name. Reads `truce.toml`'s `au_name`
/// (baked into `PluginInfo` by `truce::plugin_info!`), falling back
/// to `PluginInfo::name`. The v3 host gets its display name out of
/// the appex's `Info.plist` (`AUNAME`, populated by
/// `cargo truce install --au3` from `au3_name`), not from this
/// function - `g_descriptor->name` only feeds the v2 bridge's
/// internal scanning responses, so the same value works for both
/// build flavours.
fn resolved_plugin_name(info: &PluginInfo) -> &'static str {
    resolve_name_override(info.au_name, info.name)
}

pub fn register_au<P: PluginExport>() {
    // Called from the export macro's `extern "C" fn init()` static
    // initializer. Catch any panic so it doesn't cross the FFI
    // boundary and abort the host process.
    run_register::<P>("AU", || {
        let Some((num_inputs, num_outputs)) = default_io_channels::<P>() else {
            log_missing_bus_layout::<P>("AU");
            return;
        };
        if au_max_aux_input_buses(&P::bus_layouts()) > 1 {
            eprintln!(
                "[truce AU] {}: declares more than one auxiliary input bus. AU exposes a single \
                 sidechain input element, so multiple aux buses can't be routed independently. \
                 Declare at most one auxiliary (sidechain) input bus for AU. Plugin will not \
                 register.",
                std::any::type_name::<P>(),
            );
            return;
        }
        register_au_inner::<P>(num_inputs, num_outputs);
    });
}

/// MIDI status high-nibble for an `AudioUnitParameterMIDIMapping`'s
/// `mStatus`. The AU host ORs in the channel (or ignores it under the
/// any-channel flag).
fn midi_status_byte(source: MidiSource) -> u8 {
    match source {
        MidiSource::Cc(_) => 0xB0,
        MidiSource::PitchBend => 0xE0,
        MidiSource::ChannelPressure => 0xD0,
        MidiSource::ProgramChange => 0xC0,
    }
}

/// Per-layout `(main-in, main-out)` channel widths AU may negotiate, plus
/// the single sidechain width and how many layouts were dropped.
///
/// AU wires ONE sidechain width: element 1's stream format is fixed at
/// descriptor time and isn't renegotiated when the host picks a different
/// main layout. A layout whose sidechain width differs from the first
/// layout's therefore can't be advertised - the host could negotiate its
/// main width yet leave the first layout's (wrong) sidechain width wired,
/// feeding the process callback more flat input channels than that layout
/// declares. So only layouts matching the first layout's sidechain width
/// are offered; the rest are dropped (with a one-line warning at the call
/// site). The main input width is the first input bus; the sidechain width
/// is the sum of the remaining input buses.
fn au_negotiable_layouts(layouts: &[BusLayout]) -> (Vec<i16>, Vec<i16>, u32, usize) {
    fn main_in(l: &BusLayout) -> u32 {
        l.inputs.first().map_or(0, |b| b.channels.channel_count())
    }
    fn sidechain(l: &BusLayout) -> u32 {
        l.inputs
            .iter()
            .skip(1)
            .map(|b| b.channels.channel_count())
            .sum()
    }
    // AU channel counts are small (mono..7.1.4); saturating cast is safe.
    let ch = |c: u32| i16::try_from(c).unwrap_or(0);
    let sc0 = layouts.first().map_or(0, sidechain);
    let kept: Vec<&BusLayout> = layouts.iter().filter(|&l| sidechain(l) == sc0).collect();
    let dropped = layouts.len() - kept.len();
    let ins = kept.iter().map(|l| ch(main_in(l))).collect();
    let outs = kept.iter().map(|l| ch(l.total_output_channels())).collect();
    (ins, outs, sc0, dropped)
}

/// Largest number of auxiliary (non-main) input buses across all declared
/// layouts. AU exposes a single sidechain input element (element 1), so a
/// plugin declaring more than one aux input bus can't be represented: the
/// host would see them merged into one wider bus and couldn't feed them
/// independently. Registration rejects that rather than silently merge -
/// the plugin still ships VST3/CLAP, which do support multiple aux buses.
fn au_max_aux_input_buses(layouts: &[BusLayout]) -> usize {
    layouts
        .iter()
        .map(|l| l.inputs.len().saturating_sub(1))
        .max()
        .unwrap_or(0)
}

/// Output buses after the first become auxiliary AU output elements:
/// `(main element width, aux count, aux widths, aux names)`. The main
/// element then carries only the first bus's width, not the total. With a
/// single output bus this returns `num_outputs` and no auxiliary elements.
/// The arrays are leaked: they live for the process, like the descriptor.
fn au_aux_outputs(
    layouts: &[BusLayout],
    num_outputs: u32,
) -> (u32, u32, *const u32, *const *const c_char) {
    let outputs: Vec<(u32, &'static str)> = layouts
        .first()
        .map(|l| {
            l.outputs
                .iter()
                .map(|b| (b.channels.channel_count(), b.name))
                .collect()
        })
        .unwrap_or_default();
    if outputs.len() < 2 {
        return (num_outputs, 0, std::ptr::null(), std::ptr::null());
    }
    let chans: Vec<u32> = outputs[1..].iter().map(|b| b.0).collect();
    let names: Vec<*const c_char> = outputs[1..]
        .iter()
        .map(|b| {
            CString::new(b.1)
                .unwrap_or_default()
                .into_raw()
                .cast_const()
        })
        .collect();
    (
        outputs[0].0,
        len_u32(chans.len()),
        Box::leak(chans.into_boxed_slice()).as_ptr(),
        Box::leak(names.into_boxed_slice()).as_ptr(),
    )
}

fn register_au_inner<P: PluginExport>(num_inputs: u32, num_outputs: u32) {
    let info = P::info();

    // Static metadata path: derive emits a `LazyLock`-cached
    // `Vec<ParamInfo>` so registration doesn't construct a plugin
    // instance just to read parameter shape. Hand-written
    // `PluginExport` impls without a `Params::param_infos_static`
    // override fall back to the historical
    // `Self::create().params().param_infos()` walk inside the trait
    // default - see `PluginExport::param_infos_static`.
    let param_infos = P::param_infos_static();
    let mut param_descs: Vec<AuParamDescriptor> = Vec::with_capacity(param_infos.len());

    for pi in &param_infos {
        let cs = ParamCStrings::from_info(pi);
        param_descs.push(AuParamDescriptor {
            id: pi.id,
            name: cs.name.into_raw(),
            min: pi.range.min(),
            max: pi.range.max(),
            default_value: pi.default_plain,
            step_count: pi.range.step_count().map_or(0, std::num::NonZero::get),
            unit: cs.unit.into_raw(),
            group: cs.group.into_raw(),
            midi_status: pi.midi_map.map_or(0, midi_status_byte),
            midi_data1: match pi.midi_map {
                Some(MidiSource::Cc(n)) => n,
                _ => 0,
            },
            midi_channel: pi.midi_channel.map_or(-1, i16::from),
        });
    }

    let name = CString::new(resolved_plugin_name(&info)).unwrap_or_default();
    let vendor = CString::new(info.vendor).unwrap_or_default();

    let bypass_param_id = param_infos
        .iter()
        .find(|pi| pi.flags.contains(ParamFlags::IS_BYPASS))
        .map_or(u32::MAX, |pi| pi.id);

    // MIDI output is decided once on `PluginInfo` (note-effect default,
    // overridable via `midi_output` in truce.toml) so an instrument or
    // effect can opt into a host "MIDI Out" port instead of only note
    // effects advertising one.
    let has_midi_output = i32::from(info.emits_midi);
    // AU v3 carries multi-port MIDI *output* (`MIDIOutputNames` array,
    // cable-indexed); the appex sizes its output ports to
    // `midi_output_ports` and routes each event by `Event::port`. MIDI
    // *input* is still single-cable on both v2 and v3 (the appex's UMP
    // read doesn't capture the cable yet), so clamp + warn on input only.
    // AU v2 is single-stream in both directions and ignores the counts.
    log_midi_ports_clamped("AU", "input", info.midi_input_ports);

    // Supported (in, out) channel configs from `bus_layouts()`, exposed to
    // the host through AU v2 `SupportedNumChannels` / AU v3
    // `channelCapabilities`. Only when there's more than one layout; a
    // single-layout plugin keeps `num_layouts == 0`, which the shims read
    // as "the one `(num_inputs, num_outputs)` config" (also preserving the
    // audio-less `(2, 2)` synthesis in `default_io_channels`). The leaked
    // arrays live for the process, like the descriptor itself.
    let layouts = P::bus_layouts();
    // The channel capability describes the *main* bus; a sidechain is a
    // separate input element, not summed into the main width. The main
    // input bus is the first input bus of a layout.
    let main_in_of = |l: &BusLayout| l.inputs.first().map_or(0, |b| b.channels.channel_count());
    // Only layouts sharing the first layout's sidechain width are
    // negotiable on AU (element 1's width is fixed for the instance).
    let (ins, outs, sidechain_in, dropped) = au_negotiable_layouts(&layouts);
    if dropped > 0 {
        eprintln!(
            "[truce AU] {}: {dropped} layout(s) dropped - their sidechain width differs from the \
             default layout's ({sidechain_in}); AU wires a single fixed sidechain width",
            std::any::type_name::<P>(),
        );
    }
    let (layout_in_channels, layout_out_channels, num_layouts) = if ins.len() > 1 {
        let n = len_u32(ins.len());
        (
            Box::leak(ins.into_boxed_slice()).as_ptr(),
            Box::leak(outs.into_boxed_slice()).as_ptr(),
            n,
        )
    } else {
        (std::ptr::null(), std::ptr::null(), 0)
    };

    // Main input bus width (element 0); `num_inputs` is the main width of
    // the default layout. A plain effect (one input bus) leaves
    // `sidechain_in` at 0.
    let num_inputs = layouts.first().map_or(num_inputs, main_in_of);

    let (num_outputs, aux_out_count, aux_out_channels, aux_out_names) =
        au_aux_outputs(&layouts, num_outputs);

    let descriptor = Box::leak(Box::new(AuPluginDescriptor {
        component_type: info.au_type,
        component_subtype: info.fourcc,
        component_manufacturer: info.au_manufacturer,
        name: name.into_raw(),
        vendor: vendor.into_raw(),
        version: truce_core::version_word(info.version),
        num_inputs,
        num_outputs,
        bypass_param_id,
        has_midi_output,
        accepts_midi_in: i32::from(info.accepts_midi_in),
        midi_input_ports: u32::from(info.midi_input_ports),
        midi_output_ports: u32::from(info.midi_output_ports),
        midi2_input: i32::from(info.midi_input_dialect == MidiDialect::Midi2),
        midi2_output: i32::from(info.midi_output_dialect == MidiDialect::Midi2),
        layout_in_channels,
        layout_out_channels,
        num_layouts,
        sidechain_in_channels: sidechain_in,
        aux_out_count,
        aux_out_channels,
        aux_out_names,
    }));

    let callbacks = Box::leak(Box::new(AuCallbacks {
        abi_version: ffi::TRUCE_AU_ABI_VERSION,
        create: cb_create::<P>,
        destroy: cb_destroy::<P>,
        reset: cb_reset::<P>,
        process: cb_process::<P>,
        param_count: cb_param_count::<P>,
        param_get_value: cb_param_get_value::<P>,
        param_set_value: cb_param_set_value::<P>,
        param_format_value: cb_param_format_value::<P>,
        state_save: cb_state_save::<P>,
        state_load: cb_state_load::<P>,
        state_free: cb_state_free,
        output_event_count: cb_output_event_count::<P>,
        output_event_at: cb_output_event_at::<P>,
        output_sysex_count: cb_output_sysex_count::<P>,
        output_sysex_at: cb_output_sysex_at::<P>,
        output_ump_count: cb_output_ump_count::<P>,
        output_ump_at: cb_output_ump_at::<P>,
        gui_has_editor: cb_gui_has_editor::<P>,
        gui_get_size: cb_gui_get_size::<P>,
        gui_open: cb_gui_open::<P>,
        gui_close: cb_gui_close::<P>,
        gui_can_resize: cb_gui_can_resize::<P>,
        gui_set_size: cb_gui_set_size::<P>,
        factory_preset_count: cb_factory_preset_count::<P>,
        factory_preset_name: cb_factory_preset_name::<P>,
        factory_preset_load: cb_factory_preset_load::<P>,
        push_sysex_input: cb_au_push_sysex_input::<P>,
        legacy_state_key_count: cb_legacy_state_key_count::<P>,
        legacy_state_key_at: cb_legacy_state_key_at::<P>,
        state_load_foreign: cb_state_load_foreign::<P>,
        latency_samples: cb_latency_samples::<P>,
        tail_samples: cb_tail_samples::<P>,
        set_render_mode: cb_set_render_mode::<P>,
        param_parse_value: cb_param_parse_value::<P>,
        gui_idle: cb_gui_idle::<P>,
        gui_has_aspect_lock: cb_gui_has_aspect_lock::<P>,
        gui_wants_idle: cb_gui_wants_idle::<P>,
    }));

    let param_descs = param_descs.leak();

    unsafe {
        ffi::truce_au_register_v2(
            std::ptr::from_ref::<AuPluginDescriptor>(descriptor),
            std::ptr::from_ref::<AuCallbacks>(callbacks),
            param_descs.as_ptr(),
            len_u32(param_descs.len()),
        );
    }
}

// ---------------------------------------------------------------------------
// export_au! macro
// ---------------------------------------------------------------------------

/// Export an Audio Unit v3 plugin entry point.
///
/// Usage:
/// ```ignore
/// export_au!(MyPlugin);
/// ```
///
/// Where `MyPlugin` implements `PluginExport`.
#[macro_export]
macro_rules! export_au {
    ($plugin_type:ty) => {
        // macOS: register both AU v2 (`.component`) and AU v3 (`.appex`)
        // entry points. AU v2's factory delegates to the C shim.
        #[cfg(target_os = "macos")]
        mod _au_entry {
            use super::*;

            /// Called by the constructor to init the plugin.
            #[unsafe(no_mangle)]
            pub extern "C" fn truce_au_init() {
                ::truce_au::register_au::<$plugin_type>();
            }

            // AU v2 factory: delegates to au_v2_shim.c. The whole
            // `_au_entry` module is gated on `target_os = "macos"`
            // because v2 only exists on macOS, matching `build.rs`'s
            // `is_macos` gate on compiling au_v2_shim.c.
            unsafe extern "C" {
                fn truce_au_v2_factory_bridge(
                    desc: *const ::std::ffi::c_void,
                ) -> *mut ::std::ffi::c_void;
            }

            #[unsafe(no_mangle)]
            pub unsafe extern "C" fn TruceAUFactory(
                desc: *const ::std::ffi::c_void,
            ) -> *mut ::std::ffi::c_void {
                truce_au_v2_factory_bridge(desc)
            }
        }
        // iOS: AU v3 only. The Swift `AudioUnitFactory` /
        // `TruceAUAudioUnit` in the .appex bundle reads our exported
        // globals (g_callbacks / g_descriptor / ...) at runtime via
        // the dynamic symbol table; we just need `truce_au_init` to
        // run from the dylib constructor.
        #[cfg(target_os = "ios")]
        mod _au_entry {
            use super::*;

            #[unsafe(no_mangle)]
            pub extern "C" fn truce_au_init() {
                ::truce_au::register_au::<$plugin_type>();
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::{AuGui, GuiHold};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use truce_core::editor::{Editor, IdleClock, PluginContext, RawWindowHandle};
    use truce_core::wrapper::PluginCell;

    struct CountingEditor(Arc<AtomicUsize>);

    impl Editor for CountingEditor {
        fn size(&self) -> (u32, u32) {
            (100, 100)
        }
        fn open(&mut self, _parent: RawWindowHandle, _context: PluginContext) {}
        fn close(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn gui_cell(closes: &Arc<AtomicUsize>) -> PluginCell<AuGui> {
        PluginCell::new(AuGui {
            editor: Some(Box::new(CountingEditor(closes.clone()))),
            idle_clock: IdleClock::new(),
        })
    }

    /// A `gui_close` that re-entered while some callback held the cell
    /// (and only set the flag) runs when that holder releases it - for
    /// every holder, not just the two that used to drain it by hand - and
    /// the flag doesn't outlive the drain to close a reopened editor.
    #[test]
    fn pending_close_runs_when_any_holder_releases() {
        let closes = Arc::new(AtomicUsize::new(0));
        let cell = gui_cell(&closes);
        let pending = AtomicBool::new(false);
        {
            let _hold = GuiHold {
                gui: cell.enter(),
                pending_close: &pending,
            };
            assert!(
                cell.try_enter().is_none(),
                "re-entrant close sees a held cell"
            );
            pending.store(true, Ordering::Relaxed);
            assert_eq!(closes.load(Ordering::Relaxed), 0);
        }
        assert_eq!(closes.load(Ordering::Relaxed), 1);
        assert!(!pending.load(Ordering::Relaxed), "drained, not left stale");

        // The next holder (a reopened editor's callbacks) closes nothing.
        drop(GuiHold {
            gui: cell.enter(),
            pending_close: &pending,
        });
        assert_eq!(closes.load(Ordering::Relaxed), 1);
    }
    use truce_core::SYSEX_POOL_PREALLOC;
    use truce_core::events::{EVENT_LIST_PREALLOC, Event, EventBody, EventList};
    use truce_shim_types::AU_SHIM_TYPES_H;

    use super::{
        SYSEX_INPUT_SLOTS, SysExInput, SysExQueue, UmpDrainCursor, UmpProtocol,
        au_max_aux_input_buses, au_negotiable_layouts, au_ump_packet_at, au_ump_packet_count,
        drain_sysex_input, queue_sysex_input,
    };
    use truce_core::bus::{BusLayout, ChannelConfig};

    /// AU exposes one sidechain element, so registration counts aux buses
    /// to reject a plugin declaring more than one (rather than merging).
    #[test]
    fn au_counts_auxiliary_input_buses() {
        // No aux bus.
        assert_eq!(au_max_aux_input_buses(&[BusLayout::stereo()]), 0);
        // One aux bus - supported.
        assert_eq!(
            au_max_aux_input_buses(&[
                BusLayout::stereo().with_sidechain_input("SC", ChannelConfig::Stereo)
            ]),
            1
        );
        // Two aux buses - rejected at registration.
        assert_eq!(
            au_max_aux_input_buses(&[BusLayout::stereo()
                .with_sidechain_input("A", ChannelConfig::Stereo)
                .with_sidechain_input("B", ChannelConfig::Mono)]),
            2
        );
        // The max is taken across layouts.
        assert_eq!(
            au_max_aux_input_buses(&[
                BusLayout::mono(),
                BusLayout::stereo()
                    .with_sidechain_input("A", ChannelConfig::Stereo)
                    .with_sidechain_input("B", ChannelConfig::Mono),
            ]),
            2
        );
    }

    /// AU wires one fixed sidechain width, so only layouts sharing the
    /// first layout's sidechain width may be negotiated. A layout whose
    /// sidechain differs is dropped rather than advertised (which would let
    /// the host pick its main width but keep the wrong sidechain width).
    #[test]
    fn au_drops_layouts_with_a_differing_sidechain_width() {
        let layouts = [
            BusLayout::stereo().with_sidechain_input("Sidechain", ChannelConfig::Stereo),
            BusLayout::mono().with_sidechain_input("Sidechain", ChannelConfig::Mono),
        ];
        let (ins, outs, sidechain, dropped) = au_negotiable_layouts(&layouts);
        // Only the first layout survives (stereo main, stereo sidechain);
        // the mono/mono-sidechain layout is dropped.
        assert_eq!(sidechain, 2);
        assert_eq!(dropped, 1);
        assert_eq!(ins, vec![2]);
        assert_eq!(outs, vec![2]);
    }

    /// Layouts that share the sidechain width (a mono sidechain across a
    /// mono and a stereo main) are all kept.
    #[test]
    fn au_keeps_layouts_with_a_consistent_sidechain_width() {
        let layouts = [
            BusLayout::stereo().with_sidechain_input("Sidechain", ChannelConfig::Mono),
            BusLayout::mono().with_sidechain_input("Sidechain", ChannelConfig::Mono),
        ];
        let (ins, outs, sidechain, dropped) = au_negotiable_layouts(&layouts);
        assert_eq!(sidechain, 1);
        assert_eq!(dropped, 0);
        assert_eq!(ins, vec![2, 1]);
        assert_eq!(outs, vec![2, 1]);
    }

    /// No sidechain: every layout is kept, sidechain width 0.
    #[test]
    fn au_no_sidechain_keeps_all_layouts() {
        let layouts = [BusLayout::stereo(), BusLayout::mono()];
        let (ins, _outs, sidechain, dropped) = au_negotiable_layouts(&layouts);
        assert_eq!(sidechain, 0);
        assert_eq!(dropped, 0);
        assert_eq!(ins, vec![2, 1]);
    }

    #[test]
    fn ump_output_flattens_sysex_into_packet_chain() {
        // A note, a 7-byte SysEx (Start + End), and a trailing CC:
        // 1 + 2 + 1 packets, indexed in event order.
        let mut list = EventList::with_capacity(8);
        list.push(Event::on_port(
            10,
            1,
            EventBody::NoteOn {
                group: 0,
                channel: 0,
                note: 60,
                velocity: 100,
            },
        ));
        list.push_sysex_on_port(20, 1, &[1, 2, 3, 4, 5, 6, 7])
            .unwrap();
        list.push(Event::new(
            30,
            EventBody::ControlChange {
                group: 0,
                channel: 0,
                cc: 1,
                value: 64,
            },
        ));

        let proto = UmpProtocol::Midi1;
        let total: usize = list
            .iter()
            .map(|e| au_ump_packet_count(&list, e, proto))
            .sum();
        assert_eq!(total, 4);

        // One cursor across the drain, like the appex's ascending walk.
        let mut cur = UmpDrainCursor::HEAD;

        // Packet 0: the note (MT 0x2, one word, in a 1.0 stream).
        let note = au_ump_packet_at(&list, 0, proto, &mut cur).unwrap();
        assert_eq!(note.word_count, 1);
        assert_eq!(note.sample_offset, 10);
        assert_eq!(note.cable, 1);

        // Packets 1-2: the SysEx chain - MT 0x3, Start then End, both
        // stamped with the event's offset and port.
        let start = au_ump_packet_at(&list, 1, proto, &mut cur).unwrap();
        let end = au_ump_packet_at(&list, 2, proto, &mut cur).unwrap();
        for p in [&start, &end] {
            assert_eq!((p.words[0] >> 28) & 0xF, 0x3);
            assert_eq!(p.word_count, 2);
            assert_eq!(p.sample_offset, 20);
            assert_eq!(p.cable, 1);
        }
        assert_eq!((start.words[0] >> 20) & 0xF, 0x1, "Start status");
        assert_eq!((end.words[0] >> 20) & 0xF, 0x3, "End status");

        // Packet 3: the CC; then the stream ends.
        let cc = au_ump_packet_at(&list, 3, proto, &mut cur).unwrap();
        assert_eq!(cc.sample_offset, 30);
        assert!(au_ump_packet_at(&list, 4, proto, &mut cur).is_none());

        // A backwards query restarts at the head and still resolves;
        // a stale forward cursor must never skip real packets.
        let back = au_ump_packet_at(&list, 1, proto, &mut cur).unwrap();
        assert_eq!(back.sample_offset, 20);
        assert_eq!((back.words[0] >> 20) & 0xF, 0x1, "Start status");
    }

    #[test]
    fn ump_output_streams_are_protocol_pure() {
        // One 1.0 event and one 2.0 event in the same output list. The
        // UMP spec forbids mixing MT 0x2 and MT 0x4 channel voice in a
        // protocol stream, so each protocol converts the foreign
        // dialect instead of passing it through.
        let mut list = EventList::with_capacity(4);
        list.push(Event::new(
            0,
            EventBody::NoteOn {
                group: 0,
                channel: 0,
                note: 60,
                velocity: 100,
            },
        ));
        list.push(Event::new(
            1,
            EventBody::NoteOn2 {
                group: 0,
                channel: 1,
                note: 61,
                velocity: 0x8000,
                attribute_type: 0,
                attribute: 0,
            },
        ));

        // One cursor across both protocols: the switch must restart
        // the walk, not resume 1.0 positions into the 2.0 stream.
        let mut cur = UmpDrainCursor::HEAD;
        for (proto, mt, words) in [
            (UmpProtocol::Midi1, 0x2u32, 1u8),
            (UmpProtocol::Midi2, 0x4, 2),
        ] {
            for i in 0..2 {
                let p = au_ump_packet_at(&list, i, proto, &mut cur).unwrap();
                assert_eq!((p.words[0] >> 28) & 0xF, mt);
                assert_eq!(p.word_count, words);
            }
            assert!(au_ump_packet_at(&list, 2, proto, &mut cur).is_none());
        }

        // A 2.0-only body with no 1.0 form drops from a 1.0 stream but
        // rides the 2.0 stream.
        let mut pnm = EventList::with_capacity(2);
        pnm.push(Event::new(
            0,
            EventBody::PerNoteManagement {
                group: 0,
                channel: 0,
                note: 60,
                flags: 0,
            },
        ));
        let mut cur = UmpDrainCursor::HEAD;
        assert!(au_ump_packet_at(&pnm, 0, UmpProtocol::Midi1, &mut cur).is_none());
        assert!(au_ump_packet_at(&pnm, 0, UmpProtocol::Midi2, &mut cur).is_some());
    }

    #[test]
    fn sysex_pool_prealloc_matches_header() {
        // The Swift AU v3 template (`AudioUnitFactory.swift`)
        // reads `TRUCE_SYSEX_POOL_PREALLOC` from `au_shim_types.h`
        // to size its per-render `sysexOutScratch`. Confirm the C
        // macro still expands to the same value as the Rust const
        // - otherwise the scratch is either undersized (event
        // drops) or wasteful (memory bloat per AU instance).
        let needle = format!("#define TRUCE_SYSEX_POOL_PREALLOC ({SYSEX_POOL_PREALLOC})");
        let needle_paren = format!(
            "#define TRUCE_SYSEX_POOL_PREALLOC ({} * 1024)",
            SYSEX_POOL_PREALLOC / 1024,
        );
        assert!(
            AU_SHIM_TYPES_H.contains(&needle) || AU_SHIM_TYPES_H.contains(&needle_paren),
            "au_shim_types.h::TRUCE_SYSEX_POOL_PREALLOC must equal \
             truce_core::SYSEX_POOL_PREALLOC ({} bytes / {} KiB). \
             Looked for `{}` or `{}` in the header.",
            SYSEX_POOL_PREALLOC,
            SYSEX_POOL_PREALLOC / 1024,
            needle,
            needle_paren,
        );
    }

    #[test]
    fn abi_version_matches_header() {
        // The Rust `TRUCE_AU_ABI_VERSION` (stamped into
        // `AuCallbacks::abi_version` at registration) and the header
        // `#define` (compiled into the C shims + the Swift appex) must
        // agree, or the version handshake reports a value the appex
        // reads against a different scale.
        let parsed = AU_SHIM_TYPES_H
            .lines()
            .find_map(|l| l.trim().strip_prefix("#define TRUCE_AU_ABI_VERSION "))
            .map(|v| v.trim().trim_end_matches('u'))
            .and_then(|v| {
                v.strip_prefix("0x").map_or_else(
                    || v.parse::<u32>().ok(),
                    |h| u32::from_str_radix(h, 16).ok(),
                )
            })
            .expect("au_shim_types.h must #define TRUCE_AU_ABI_VERSION as an integer");
        assert_eq!(
            parsed,
            crate::ffi::TRUCE_AU_ABI_VERSION,
            "au_shim_types.h::TRUCE_AU_ABI_VERSION ({parsed}) differs from Rust \
             crate::ffi::TRUCE_AU_ABI_VERSION ({}); bump both together when appending a callback",
            crate::ffi::TRUCE_AU_ABI_VERSION,
        );
    }

    /// The AU v2 param-notify pump drains what the audio thread queues
    /// and joins cleanly on drop (no teardown hang). Uses a dummy,
    /// never-registered `ctx`: the C-side map lookup compares it by
    /// pointer identity and returns NULL, so the host-set FFI is a safe
    /// no-op - we exercise the queue/thread lifecycle, not `CoreAudio`.
    #[cfg(target_os = "macos")]
    #[test]
    fn param_notifier_drains_and_joins() {
        use std::time::{Duration, Instant};

        use truce_core::editor::SendPtr;

        use super::ParamNotifier;

        let dummy = core::ptr::dangling::<std::ffi::c_void>();
        // SAFETY: `dummy` is only ever compared (never dereferenced) by
        // the C map lookup, and the notifier is dropped (joined) below
        // while still in scope.
        let notifier =
            unsafe { ParamNotifier::spawn(SendPtr::new(dummy)) }.expect("spawn notifier");

        // Payload value is irrelevant (the host-set FFI no-ops here).
        for i in 0..100u32 {
            assert!(notifier.queue.push((i, 1.0)).is_ok());
        }
        notifier.thread.unpark();

        let start = Instant::now();
        while !notifier.queue.is_empty() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "notifier did not drain the queue"
            );
            std::thread::yield_now();
        }

        // Must stop + join without hanging.
        drop(notifier);
    }

    /// Build a prefilled free-list mirroring the constructor.
    fn sysex_queues() -> (SysExQueue, SysExQueue) {
        let free = SysExQueue::new(SYSEX_INPUT_SLOTS);
        for _ in 0..SYSEX_INPUT_SLOTS {
            let _ = free.push(SysExInput::default());
        }
        (free, SysExQueue::new(SYSEX_INPUT_SLOTS))
    }

    /// The host-thread queue and the audio-thread drain round-trip every
    /// message, in order, and recycle every buffer (no leak, no growth).
    /// This is the handoff that replaced the direct audio-scratch mutation
    /// that raced `cb_process`.
    #[test]
    fn sysex_input_handoff_delivers_and_recycles() {
        let (free, ready) = sysex_queues();
        let msgs: [(u32, &[u8]); 3] = [
            (0, &[0x7e, 0x00, 0x06, 0x01]), // universal device inquiry
            (10, &[0x43, 0x12, 0x40]),
            (0, &[0x11]),
        ];
        for (off, bytes) in msgs {
            queue_sysex_input(&free, &ready, off, bytes);
        }
        assert_eq!(ready.len(), 3);
        assert_eq!(free.len(), SYSEX_INPUT_SLOTS - 3);

        let mut events = EventList::with_capacity(EVENT_LIST_PREALLOC);
        drain_sysex_input(&ready, &free, &mut events);

        let sysex: Vec<&Event> = events
            .iter()
            .filter(|e| matches!(e.body, EventBody::SysEx { .. }))
            .collect();
        assert_eq!(sysex.len(), 3, "every queued message delivered");
        for (i, (off, bytes)) in msgs.iter().enumerate() {
            assert_eq!(sysex[i].sample_offset, *off);
            assert_eq!(events.sysex_bytes(&sysex[i].body), *bytes);
        }

        // Buffers all recycled: total stays constant, none leaked or freed.
        assert_eq!(ready.len(), 0);
        assert_eq!(
            free.len(),
            SYSEX_INPUT_SLOTS,
            "all buffers returned to free"
        );
    }

    /// When the audio thread hasn't drained, the queue saturates at
    /// `SYSEX_INPUT_SLOTS` and further messages drop rather than allocate
    /// an unbounded backlog.
    #[allow(clippy::cast_possible_truncation)]
    #[test]
    fn sysex_input_drops_when_saturated() {
        let (free, ready) = sysex_queues();
        for i in 0..SYSEX_INPUT_SLOTS as u32 + 5 {
            queue_sysex_input(&free, &ready, i, &[i as u8]);
        }
        assert_eq!(ready.len(), SYSEX_INPUT_SLOTS, "capped at the buffer count");
        assert_eq!(free.len(), 0, "no free buffer left, extras dropped");
    }
}
