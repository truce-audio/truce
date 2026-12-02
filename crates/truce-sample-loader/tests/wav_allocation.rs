//! A WAV header declaring more audio than the file holds mustn't make the
//! decoder allocate what it declares. A test binary of its own, because it
//! installs a global allocator that records the largest single request.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use truce_sample_loader::decode_file;

struct LargestRequest;

static LARGEST: AtomicUsize = AtomicUsize::new(0);

// SAFETY: forwards to the system allocator unchanged; it only records the
// size of each request.
unsafe impl GlobalAlloc for LargestRequest {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LARGEST.fetch_max(layout.size(), Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        LARGEST.fetch_max(new_size, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: LargestRequest = LargestRequest;

/// A stereo 32-bit float WAV of a few dozen bytes whose `data` chunk
/// claims about 4 GB: decoding fails reading past the end, having asked
/// for no buffer larger than the file could fill.
#[test]
fn a_lying_header_allocates_no_more_than_the_file_holds() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("liar.wav");
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: 48_000,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer = hound::WavWriter::create(&path, spec).unwrap();
    writer.write_sample(0.25_f32).unwrap();
    writer.write_sample(-0.25_f32).unwrap();
    writer.finalize().unwrap();
    let mut bytes = std::fs::read(&path).unwrap();
    let data = bytes.windows(4).position(|w| w == b"data").unwrap() + 4;
    bytes[data..data + 4].copy_from_slice(&0xFFFF_FFF0_u32.to_le_bytes());
    std::fs::write(&path, &bytes).unwrap();

    LARGEST.store(0, Ordering::Relaxed);
    assert!(decode_file(&path).is_err());
    let largest = LARGEST.load(Ordering::Relaxed);
    // Each channel's buffer holds at most the file's frames as f32s; the
    // rest is small bookkeeping (paths, the header read, hound's buffer).
    assert!(
        largest < 64 * 1024,
        "the decoder asked for {largest} bytes for a {}-byte file",
        bytes.len()
    );
}
