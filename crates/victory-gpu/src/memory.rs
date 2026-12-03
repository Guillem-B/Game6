//! Title memory by address, for translated shaders that read and write
//! through raw 40-bit addresses (`victory_shader::emit::SLOT_MEMORY`: the
//! console's ray-tracing structure builder and the programs that walk its
//! structures; the structures themselves lie in plain title memory, in no
//! buffer object).
//!
//! A 64 KiB page in a title buffer that holds all of it is in that buffer's
//! copy ([`crate::shadow`]), which every other access uses. A page outside
//! buffers has a page of its own in an **arena**: memory of ours with a copy
//! on the card ([`crate::shadow::by_address`]). The streamed structures lie
//! anywhere between other data (6.6 GB of title memory in 4 MiB windows, run
//! light-1; 8 GB in windows of 256 KiB, light-2), so a page is what is kept.
//!
//! This module keeps what a shader needs to find the pages:
//!
//! - the **directory**: per 64 KiB page of title address space the number
//!   of the copy that holds the page (0: none) and the page's byte offset
//!   in it; one for all lists, entries only ever go from empty to filled.
//!   The CPU writes it in memory of its own and shaders read a copy of that
//!   on the card, brought up to date as title memory is (over the bus, every
//!   step of every ray waited for it);
//! - per view heap a run of slots with a raw unordered access view of each
//!   numbered copy (slot 0 of the run: a null view, for pages without a
//!   copy);
//! - the **faults**: the page numbers shaders found empty, read back here
//!   once a frame, so the pages are there from the next frame on. A pointer a
//!   shader takes out of memory cannot be known before it runs.
//!
//! **A page that is not there when a shader touches it is a lost access**:
//! the read gives 0, the store is dropped, and the fault note only helps
//! the next frame. For the structure builder that is the same as a dropped
//! stage, so before one of its dispatches the host makes ready what it can
//! see the dispatch name:
//!
//! - 256 KiB from each root view outside buffers, and where title memory has a
//!   packed ("dehydrated") structure there, all of it: the title ships its
//!   structures packed, and the builder's rehydration stages unpack each in
//!   place once it is streamed in;
//! - 4 MiB from each unordered access view outside buffers (structures built);
//! - the page of each pair of root constants that is a title address and of
//!   each root constant that is one in 256-byte units;
//! - the first page of every structure a list's upload memory names
//!   (a top-level build's instances).
//!
//! **What comes back to title memory**: what the builder stores in title
//! buffers of at most [`BACK`] bytes it names (the sizes the title reads to
//! make a structure smaller). Structures and scratch memory stay on the card
//! (the first whole run of the builder wrote garbage over the title's
//! objects). So an arena's page is the only place a structure is whole, and
//! title memory must not go over it: of a page the title wrote only the
//! dwords that changed since they were last taken go up. A packed structure
//! goes up whole when the builder comes to it, whatever is known of it: the
//! same bytes streamed in again do not differ from those last taken, and the
//! card holds them unpacked (run light-3: a quarter of the structures
//! unpacked a second time, into garbage all over their neighbours).
//!
//! **Stores are bounded**: a structure the builder misreads makes it store
//! anywhere. Pages of title buffers take its stores only once one of its
//! dispatches was given that buffer as an unordered access view (its scratch
//! memory, its results); what else a store reaches is an arena's.
//!
//! A packed structure is gone when title memory has no header of it any more
//! (looked at over [`SWEEP`] frames); the pages it alone has are given back.
//!
//! shortcut: a page held for anything else is kept for the rest of the run.
//! shortcut: pages a list does not name are looked at again in turn, over
//! [`SWEEP`] frames.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use victory_shader::emit::{MEMORY_FAULTS, MEMORY_PAGES, MEMORY_READ_ONLY};
use windows::Win32::Graphics::Direct3D12::*;

use crate::descriptor::host::HostHeap;
use crate::host::{HostList, host};
use crate::shadow::Shadow;

/// Copies that can be numbered (the run of heap slots is one longer).
const COPIES: u32 = (1 << 12) - 1;
/// A directory page.
const PAGE: u64 = 1 << 16;
/// An arena's bytes.
const ARENA: u64 = 64 << 20;
/// Chunks of 64 MiB in one reserved arena (31 * 64 MiB = 1984 MiB < 2 GiB,
/// strictly within signed/unsigned 32-bit raw UAV byte offsets).
const ONE_ARENA_CHUNKS: usize = 31;
const ONE_ARENA_BYTES: u64 = ONE_ARENA_CHUNKS as u64 * ARENA;
const PAGES_PER_CHUNK: usize = (ARENA / PAGE) as usize;
const TILES_PER_CHUNK: u32 = PAGES_PER_CHUNK as u32;
/// Maximum power-of-two shift for cold static arena sweep backoff (1 << 4 = 16x).
const COLD_MAX_SHIFT: u8 = 4;
/// What is compared at a time.
const PIECE: usize = 4096;
/// Pages held, at most (3 GiB).
const MOST: usize = 3 << 14;
/// Pages of title memory with small title buffers in them, at most.
const WINDOWS: usize = 512;
/// The biggest packed structure taken for one.
const PACKED: u64 = 64 << 20;
/// For so many frames what a page holds may still be on its way.
const YOUNG: u64 = 4;
/// Free pages there are, at least, when a list is recorded.
const SPARE: usize = 1024;
/// A packed structure not named for so many frames is another one.
const AGAIN: u64 = 8;
/// From a root view; from one that is written (a structure being built).
const VIEW: u64 = 256 << 10;
const BUILT: u64 = 4 << 20;
/// The biggest title buffer whose builder results come back.
const BACK: u64 = 256 << 10;
/// Pages taken from the faults, of one frame and in all, at most: a ray in a
/// structure that is not right goes anywhere, and 2,048 a frame took all the
/// pages there are in the first seconds (run light-4).
const FAULTS: usize = 128;
const FAULTS_ALL: usize = 2048;
/// Frames over which every page is looked at once.
const SWEEP: usize = 128;

/// What a draw or dispatch does with title memory by address.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Use {
    Reads,
    /// Stores by address, as the structure builder; `back`: its results in
    /// small title buffers come back.
    Builds { back: bool },
}

/// A copy slot in [`Memory::copies`]: either a title/legacy [`Shadow`] buffer
/// or a single reserved virtual arena backed by on-demand 64 MiB default heaps.
enum CopySlot {
    Shadow(Arc<Shadow>),
    Reserved { buffer: ID3D12Resource, len: u64 },
}

impl CopySlot {
    fn buffer(&self) -> &ID3D12Resource {
        match self {
            CopySlot::Shadow(s) => &s.buffer,
            CopySlot::Reserved { buffer, .. } => buffer,
        }
    }

    fn len(&self) -> u64 {
        match self {
            CopySlot::Shadow(s) => s.span().1,
            CopySlot::Reserved { len, .. } => *len,
        }
    }

    fn as_shadow(&self) -> Option<&Arc<Shadow>> {
        match self {
            CopySlot::Shadow(s) => Some(s),
            CopySlot::Reserved { .. } => None,
        }
    }
}

/// A single reserved virtual buffer (`ONE_ARENA_BYTES = 1984 MiB`) mapped in
/// 64 MiB physical default-heap chunks on demand via `UpdateTileMappings`.
struct ReservedArena {
    copy: usize,
    buffer: ID3D12Resource,
    heaps: Vec<ID3D12Heap>,
    mapped_chunks: usize,
}

struct PendingTileMap {
    buffer: ID3D12Resource,
    chunk_index: u32,
    heap: ID3D12Heap,
}

struct PendingUpload {
    buffer: ID3D12Resource,
    dst_offset: u64,
    data: Vec<u8>,
}

struct UploadRingChunk {
    buffer: ID3D12Resource,
    data: *mut u8,
    capacity: usize,
    fence: u64,
}

// SAFETY: D3D12 upload buffer and its persistent mapping are accessed only
// under `RESERVED_QUEUE` after the GPU fence retires them.
unsafe impl Send for UploadRingChunk {}

#[derive(Default)]
struct ReservedQueue {
    tile_maps: Vec<PendingTileMap>,
    uploads: Vec<PendingUpload>,
    ring: Vec<UploadRingChunk>,
}

static RESERVED_PENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static RESERVED_VRAM_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static RESERVED_QUEUE: Mutex<ReservedQueue> = Mutex::new(ReservedQueue {
    tile_maps: Vec::new(),
    uploads: Vec::new(),
    ring: Vec::new(),
});

/// Total VRAM bytes currently backed by reserved BVH arena 64 MiB chunks.
pub(crate) fn reserved_vram_bytes() -> u64 {
    RESERVED_VRAM_BYTES.load(std::sync::atomic::Ordering::Relaxed)
}

/// Pure layout calculation for a chunk & page inside a single reserved arena.
/// Returns `Some((chunk_byte_offset, page_byte_offset))` if within the
/// `31 * 64 MiB = 1984 MiB` (`< 2 GiB`) arena bounds, or `None` when the arena
/// is full (triggering fallback to a second reserved arena or legacy `another`).
fn one_arena_slot(chunk_index: usize, page_in_chunk: usize) -> Option<(u64, u32)> {
    if chunk_index >= ONE_ARENA_CHUNKS || page_in_chunk >= PAGES_PER_CHUNK {
        return None;
    }
    let chunk_offset = chunk_index as u64 * ARENA;
    let page_offset = chunk_offset + page_in_chunk as u64 * PAGE;
    debug_assert!(page_offset + PAGE <= ONE_ARENA_BYTES);
    debug_assert!(ONE_ARENA_BYTES < (1u64 << 31));
    debug_assert!(page_offset % PAGE == 0);
    Some((chunk_offset, page_offset as u32))
}

fn one_arena_enabled_from(val: Option<&std::ffi::OsStr>) -> bool {
    val.is_none_or(|v| v != "0")
}

/// Whether BVH arenas use a single 1984 MiB reserved resource mapped in 64 MiB
/// chunks (`VICTORY_BVH_ONE_ARENA=0` opts out to legacy per-arena shadows).
fn one_arena_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| one_arena_enabled_from(std::env::var_os("VICTORY_BVH_ONE_ARENA").as_deref()))
}

fn cold_skip_enabled_from(val: Option<&std::ffi::OsStr>) -> bool {
    val.is_none_or(|v| v != "0")
}

/// Whether stable static packed arena pages apply progressive sweep backoff
/// (`VICTORY_BVH_COLD_SKIP=0` opts out).
fn cold_skip_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| cold_skip_enabled_from(std::env::var_os("VICTORY_BVH_COLD_SKIP").as_deref()))
}

fn memory_ready_fast_enabled_from(val: Option<&std::ffi::OsStr>) -> bool {
    val.is_none_or(|v| v != "0")
}

/// Whether `memory::ready` uses the lock-free / shared-read fast path and
/// per-`State` cache (`VICTORY_MEMORY_READY_FAST=0` opts out).
pub(crate) fn memory_ready_fast_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        memory_ready_fast_enabled_from(std::env::var_os("VICTORY_MEMORY_READY_FAST").as_deref())
    })
}

pub(crate) fn sizes_wait_enabled() -> bool {
    sizes_wait()
}

fn is_cold_candidate(frame: u64, born: u64, theirs: bool, taken: u64) -> bool {
    theirs && taken != 0 && frame.saturating_sub(born) > YOUNG
}

fn cold_backoff_skips(streak: u8) -> u8 {
    let shift = streak.min(COLD_MAX_SHIFT);
    (1u8 << shift).saturating_sub(1)
}

/// A page of title memory in an arena.
struct Held {
    /// Where in the arena's memory (CPU pointer for legacy arenas, byte offset
    /// for reserved arenas), and the arena's place in `copies`.
    at: usize,
    copy: usize,
    /// CPU-side 64 KiB mirror for reserved-arena dword diffing (`None` for
    /// legacy arenas whose mirror lives at `at`).
    mirror: Option<Box<[u8]>>,
    /// The write-watch asking after which it was last taken (0: never).
    taken: u64,
    /// The frame it was last looked at in, and the one it came in.
    looked: u64,
    born: u64,
    /// Packed structures that have bytes in it, and whether it is held for
    /// them alone.
    owners: u32,
    theirs: bool,
    /// Cold static arena sweep backoff (`VICTORY_BVH_COLD_SKIP`).
    cold_streak: u8,
    cold_skip: u8,
}

/// A packed structure the builder came to.
struct Packed {
    /// The frame it last did.
    frame: u64,
    len: u64,
    /// Its first two dwords in title memory.
    header: u64,
}

struct Memory {
    /// The CPU's entries (number, offset), and the copy shaders read.
    directory: (*mut u32, Arc<Shadow>),
    faults: (ID3D12Resource, *mut u32, u64),
    /// Copy `n` is `copies[n - 1]`.
    copies: Vec<CopySlot>,
    /// Places of title buffers' copies among `copies`.
    numbers: HashMap<usize, usize>,
    /// Legacy arenas: place in `copies`, address.
    arenas: Vec<(usize, usize)>,
    /// Reserved virtual arenas (`VICTORY_BVH_ONE_ARENA`).
    reserved: Vec<ReservedArena>,
    /// Set if `CreateReservedResource` failed so we stay on legacy fallback.
    reserved_failed: bool,
    /// By title page.
    pages: HashMap<u64, Held>,
    /// Their numbers in the order they came, and where the sweep is.
    order: Vec<u64>,
    sweep: usize,
    /// Windows of title memory itself ([`Memory::map`]).
    windows: usize,
    /// Packed structures the builder came to: the frame it last did.
    packed: HashMap<u64, Packed>,
    /// Their addresses in the order they came, and where the sweep is.
    packed_order: Vec<u64>,
    packed_sweep: usize,
    /// Places of pages that are free: the copy, the address/offset in the arena.
    free: Vec<(usize, usize)>,
    /// Copies of title buffers the builder may store in.
    open: std::collections::HashSet<usize>,
    /// Pages taken from faults.
    faulted: usize,
    /// Per host view heap (by address): the first slot of its run, and how
    /// many copies have their view there.
    heaps: HashMap<usize, (u32, u32)>,
    /// The frame the faults were last read in.
    frame: u64,
    /// Pages asked for this frame that are not the title's memory.
    refused: std::collections::HashSet<u64>,
    stats: Stats,
    #[cfg(feature = "diagnostics")]
    dump: dump::Dump,
    #[cfg(feature = "diagnostics")]
    trace: trace::Trace,
}

/// Since the last report.
#[derive(Default)]
struct Stats {
    from: Option<(std::time::Instant, u64)>,
    uses: [u64; 2],
    faults: u64,
    unknown: u64,
    back: u64,
    /// Pages looked at, bytes that changed, packed structures sent.
    looked: u64,
    changed: u64,
    cold_skipped: u64,
    packed: u64,
    packed_bytes: u64,
    gone: u64,
    /// Pages that came for an address in constants, a written view, another
    /// view, a structure named in upload memory.
    came: [u64; 4],
    micros: u64,
}

// SAFETY: the mappings are of memory the struct owns; all mutation is under
// the write lock, and shared-read access only reads `directory.0` (while no
// writer can mutate it) and clones/keeps `faults.0` (`ID3D12Resource`, COM
// thread-safe).
unsafe impl Send for Memory {}
unsafe impl Sync for Memory {}

static MEMORY: RwLock<Option<Memory>> = RwLock::new(None);

/// Lock-free fast-path state published under `MEMORY`'s write lock.
static FAST_DIR_GPU: AtomicU64 = AtomicU64::new(0);
static FAST_FAULTS_GPU: AtomicU64 = AtomicU64::new(0);
static FAST_FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
static FAST_COPIES_LEN: AtomicU32 = AtomicU32::new(0);
static FAST_SPARE_OK: AtomicBool = AtomicBool::new(false);
static FAST_GONE_EPOCH: AtomicU64 = AtomicU64::new(0);
static FAST_USES: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

const HEAP_CACHE_SLOTS: usize = 16;

struct HeapCacheSlot {
    key: AtomicUsize,
    /// Packed `(base as u64) << 32 | (made as u64)`.
    val: AtomicU64,
}

impl HeapCacheSlot {
    const fn empty() -> Self {
        Self {
            key: AtomicUsize::new(0),
            val: AtomicU64::new(0),
        }
    }
}

static HEAP_CACHE: [HeapCacheSlot; HEAP_CACHE_SLOTS] =
    [const { HeapCacheSlot::empty() }; HEAP_CACHE_SLOTS];

fn heap_cache_put_in(slots: &[HeapCacheSlot], key: usize, base: u32, made: u32) {
    if key == 0 {
        return;
    }
    let packed = (u64::from(base) << 32) | u64::from(made);
    for slot in slots {
        let k = slot.key.load(Ordering::Relaxed);
        if k == key {
            slot.val.store(packed, Ordering::Release);
            return;
        }
        if k == 0 {
            slot.val.store(packed, Ordering::Relaxed);
            slot.key.store(key, Ordering::Release);
            return;
        }
    }
}

fn heap_cache_get_in(slots: &[HeapCacheSlot], key: usize) -> Option<(u32, u32)> {
    if key == 0 {
        return None;
    }
    for slot in slots {
        let k = slot.key.load(Ordering::Acquire);
        if k == key {
            let v = slot.val.load(Ordering::Acquire);
            return Some(((v >> 32) as u32, v as u32));
        }
        if k == 0 {
            return None;
        }
    }
    None
}

fn heap_cache_put(key: usize, base: u32, made: u32) {
    heap_cache_put_in(&HEAP_CACHE, key, base, made);
}

fn heap_cache_get(key: usize) -> Option<(u32, u32)> {
    heap_cache_get_in(&HEAP_CACHE, key)
}

#[inline]
fn diagnostics_active(builds: bool) -> bool {
    #[cfg(feature = "diagnostics")]
    {
        if (builds && trace::on()) || dump::folder().is_some() {
            return true;
        }
    }
    let _ = builds;
    false
}

/// Snapshot of fast-path invariants for per-`State` caching in `draw.rs`:
/// `(frame, copies_len, gone_epoch, spare_ok)`.
pub(crate) fn fast_snapshot(builds: bool) -> Option<(u64, u32, u64, bool)> {
    if !memory_ready_fast_enabled() || diagnostics_active(builds) {
        return None;
    }
    if FAST_DIR_GPU.load(Ordering::Acquire) == 0 {
        return None;
    }
    let frame = crate::frame::current();
    if FAST_FRAME.load(Ordering::Acquire) != frame {
        return None;
    }
    let copies_len = FAST_COPIES_LEN.load(Ordering::Acquire);
    let gone_epoch = FAST_GONE_EPOCH.load(Ordering::Acquire);
    let spare_ok = FAST_SPARE_OK.load(Ordering::Acquire);
    Some((frame, copies_len, gone_epoch, spare_ok))
}

/// Records a fast-path hit in `memory::ready` statistics.
pub(crate) fn record_fast_use(builds: bool) {
    FAST_USES[usize::from(builds)].fetch_add(1, Ordering::Relaxed);
}

/// What a draw binds.
#[derive(Clone, Copy)]
pub(crate) struct Ready {
    pub(crate) directory: u64,
    pub(crate) faults: u64,
    /// The view heap slot of the null view; copy `n`'s view is `n` further.
    pub(crate) base: u32,
}

impl Memory {
    fn new() -> Option<Memory> {
        let host = host()?;
        let bytes = u64::from(MEMORY_PAGES) * 8;
        // Zeroed, and watched for writes as the title's memory is.
        let entries = crate::upload::reserve(bytes as usize)?;
        let directory = crate::shadow::by_address(entries as u64, bytes)?;
        crate::host::name(&directory.buffer, || "title memory by address: directory".into());
        let (faults, data) = host.shared_buffer(u64::from(MEMORY_FAULTS) * 4)?;
        crate::host::name(&faults, || "title memory by address: faults".into());
        // SAFETY: a fresh mapping of at least that many bytes.
        unsafe { std::ptr::write_bytes(data, 0, MEMORY_FAULTS as usize * 4) };
        // SAFETY: a live buffer.
        let gpu = unsafe { faults.GetGPUVirtualAddress() };
        tracing::info!("title memory by address: a shader reads or writes through raw addresses");
        Some(Memory {
            directory: (entries as *mut u32, directory),
            faults: (faults, data.cast::<u32>(), gpu),
            copies: Vec::new(),
            numbers: HashMap::new(),
            arenas: Vec::new(),
            reserved: Vec::new(),
            reserved_failed: false,
            pages: HashMap::new(),
            order: Vec::new(),
            sweep: 0,
            windows: 0,
            packed: HashMap::new(),
            packed_order: Vec::new(),
            packed_sweep: 0,
            free: Vec::new(),
            open: Default::default(),
            faulted: 0,
            heaps: HashMap::new(),
            frame: u64::MAX,
            refused: Default::default(),
            stats: Stats::default(),
            #[cfg(feature = "diagnostics")]
            dump: Default::default(),
            #[cfg(feature = "diagnostics")]
            trace: Default::default(),
        })
    }

    /// The directory's entry of `page`.
    fn entry(&self, page: u64) -> *mut u32 {
        debug_assert!(page < u64::from(MEMORY_PAGES));
        // SAFETY: inside the directory.
        unsafe { self.directory.0.add(page as usize * 2) }
    }

    /// The place in `copies` of the copy that holds `page`, if one does.
    fn copy_of(&self, page: u64) -> Option<usize> {
        if page >= u64::from(MEMORY_PAGES) {
            return None;
        }
        // SAFETY: an entry of the directory.
        ((unsafe { self.entry(page).read() } & !MEMORY_READ_ONLY) as usize).checked_sub(1)
    }

    /// Whether `page` can be given a place: in the directory, not turned down
    /// this frame, and the title's GPU memory. (A shader's pointer, or a
    /// constant taken for an address, may be anything.)
    fn possible(&mut self, page: u64) -> bool {
        // Not the last entry: addresses past the directory read it, and it
        // stays empty.
        if page < 0x1_0000 || page >= u64::from(MEMORY_PAGES) - 1 || self.refused.contains(&page) {
            return false;
        }
        let at = (page * PAGE) as usize;
        if wc_subrange_no_back()
            && at <= u32::MAX as usize
            && crate::shadow::is_write_combined(at as u64, PAGE)
        {
            self.refused.insert(page);
            self.stats.unknown += 1;
            return false;
        }
        let ours = crate::texture::committed(at as *const u8, PAGE as usize)
            && crate::watch::writes(at, at + PAGE as usize, true).is_some();
        if !ours {
            self.refused.insert(page);
            self.stats.unknown += 1;
        }
        ours
    }

    /// Gives a copy a number, if one is left.
    fn number(&mut self, shadow: Arc<Shadow>) -> Option<usize> {
        let key = Arc::as_ptr(&shadow) as usize;
        if let Some(&n) = self.numbers.get(&key) {
            return Some(n);
        }
        if self.copies.len() >= COPIES as usize {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!(COPIES, "title memory by address: no number left for another copy; its pages read zeros"));
            return None;
        }
        // SAFETY: a live buffer.
        let flags = unsafe { shadow.buffer.GetDesc() }.Flags;
        if flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0 == 0 {
            return None;
        }
        self.copies.push(CopySlot::Shadow(shadow));
        let n = self.copies.len() - 1;
        FAST_COPIES_LEN.store(self.copies.len() as u32, Ordering::Release);
        self.numbers.insert(key, n);
        Some(n)
    }

    /// Registers a reserved arena buffer as a single copy slot.
    fn number_reserved(&mut self, buffer: ID3D12Resource, len: u64) -> Option<usize> {
        if self.copies.len() >= COPIES as usize {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!(COPIES, "title memory by address: no number left for another copy; its pages read zeros"));
            return None;
        }
        self.copies.push(CopySlot::Reserved { buffer, len });
        FAST_COPIES_LEN.store(self.copies.len() as u32, Ordering::Release);
        Some(self.copies.len() - 1)
    }

    /// Gives `page` a place, if it has none and the memory is the title's;
    /// whether it has one then.
    fn map(&mut self, page: u64) -> bool {
        if self.copy_of(page).is_some() {
            return true;
        }
        if !self.possible(page) {
            return false;
        }
        let start = page * PAGE;
        if crate::shadow::in_buffer(start, PAGE).is_some() {
            let Some(shadow) = crate::shadow::find(start, PAGE) else {
                return false;
            };
            let fresh = !self.numbers.contains_key(&(Arc::as_ptr(&shadow) as usize));
            let Some(n) = self.number(shadow.clone()) else {
                return false;
            };
            // Every page the copy holds whole, not only the one asked for.
            // shortcut: a page of a title buffer inside this one that has a
            // copy of its own is given this copy too.
            if fresh {
                let (first, len) = shadow.span();
                let mut at = first.next_multiple_of(PAGE);
                while at + PAGE <= first + len && at / PAGE < u64::from(MEMORY_PAGES) - 1 {
                    let entry = self.entry(at / PAGE);
                    // SAFETY: an entry of the directory.
                    if unsafe { entry.read() } == 0 {
                        close(entry, n, at - first);
                    }
                    at += PAGE;
                }
            }
            // SAFETY: as above.
            if unsafe { self.entry(page).read() } == 0 {
                close(self.entry(page), n, start - shadow.span().0);
            }
            return true;
        }
        // Small title buffers in it: what the builder stores in them comes
        // back, so title memory itself.
        if self.windows < WINDOWS && crate::shadow::small_buffer_in(start, PAGE, BACK) {
            if let Some(shadow) = crate::shadow::by_address(start, PAGE)
                && let Some(n) = self.number(shadow)
            {
                self.windows += 1;
                fill(self.entry(page), n, 0);
                return true;
            }
            return false;
        }
        if self.pages.len() >= MOST {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!(MOST, "title memory by address: no more pages are taken; others read zeros"));
            return false;
        }
        if let Some((copy, at)) = self.free.pop() {
            self.hold(page, at, copy);
            return true;
        }
        if !self.another() {
            return false;
        }
        let Some((copy, at)) = self.free.pop() else {
            return false;
        };
        self.hold(page, at, copy);
        true
    }

    /// Another 64 MiB arena chunk: prefers a single 1984 MiB reserved buffer
    /// mapped in 64 MiB physical default-heap chunks (`VICTORY_BVH_ONE_ARENA`),
    /// falling back cleanly to a second reserved arena or legacy `another_legacy`.
    fn another(&mut self) -> bool {
        if one_arena_enabled() && !self.reserved_failed && self.another_reserved() {
            return true;
        }
        self.another_legacy()
    }

    /// Maps one 64 MiB default-heap chunk into the active reserved virtual arena
    /// (creating a new 1984 MiB reserved resource when empty or when 31 chunks fill).
    fn another_reserved(&mut self) -> bool {
        let Some(host) = host() else {
            return false;
        };
        let need_new = self
            .reserved
            .last()
            .is_none_or(|a| a.mapped_chunks >= ONE_ARENA_CHUNKS);
        if need_new {
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Alignment: 0,
                Width: ONE_ARENA_BYTES,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN,
                SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            };
            let mut buffer: Option<ID3D12Resource> = None;
            // SAFETY: valid reserved buffer descriptor on a live D3D12 device.
            let res = unsafe {
                host.device.CreateReservedResource(
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut buffer,
                )
            };
            let buffer = match res.ok().and(buffer) {
                Some(b) => b,
                None => {
                    self.reserved_failed = true;
                    tracing::warn!(
                        bytes = ONE_ARENA_BYTES,
                        "VICTORY_BVH_ONE_ARENA: CreateReservedResource failed; falling back to legacy per-arena shadows"
                    );
                    return false;
                }
            };
            let arena_id = self.reserved.len();
            crate::host::name(&buffer, || format!("title memory by address: reserved arena {arena_id} ({} MiB)", ONE_ARENA_BYTES >> 20));
            let Some(copy) = self.number_reserved(buffer.clone(), ONE_ARENA_BYTES) else {
                return false;
            };
            tracing::info!(
                arena = arena_id,
                copy_slot = copy,
                mb = ONE_ARENA_BYTES >> 20,
                "VICTORY_BVH_ONE_ARENA: created reserved virtual arena"
            );
            self.reserved.push(ReservedArena {
                copy,
                buffer,
                heaps: Vec::new(),
                mapped_chunks: 0,
            });
        }
        let Some(arena) = self.reserved.last_mut() else {
            return false;
        };
        let chunk_idx = arena.mapped_chunks;
        if one_arena_slot(chunk_idx, 0).is_none() {
            return false;
        }
        let heap_desc = D3D12_HEAP_DESC {
            SizeInBytes: ARENA,
            Properties: D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            },
            Alignment: D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT as u64,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: plain 64 MiB default heap for buffer tile mapping.
        let heap = match unsafe { host.device.CreateHeap(&heap_desc, &mut heap) }.ok().and(heap) {
            Some(h) => h,
            None => {
                tracing::warn!(
                    chunk = chunk_idx,
                    "VICTORY_BVH_ONE_ARENA: CreateHeap (64 MiB) failed; falling back to legacy arena"
                );
                return false;
            }
        };
        {
            let mut q = RESERVED_QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            q.tile_maps.push(PendingTileMap {
                buffer: arena.buffer.clone(),
                chunk_index: chunk_idx as u32,
                heap: heap.clone(),
            });
            RESERVED_PENDING.store(true, std::sync::atomic::Ordering::Release);
        }
        let copy = arena.copy;
        arena.heaps.push(heap);
        arena.mapped_chunks += 1;
        RESERVED_VRAM_BYTES.fetch_add(ARENA, std::sync::atomic::Ordering::Relaxed);
        // The lowest offset first.
        self.free.extend(
            (0..PAGES_PER_CHUNK)
                .rev()
                .filter_map(|i| one_arena_slot(chunk_idx, i).map(|(_, off)| (copy, off as usize))),
        );
        true
    }

    /// Legacy per-arena path (`VICTORY_BVH_ONE_ARENA=0` or fallback).
    fn another_legacy(&mut self) -> bool {
        let Some(at) = crate::upload::reserve(ARENA as usize) else {
            return false;
        };
        let Some(n) = crate::shadow::by_address(at as u64, ARENA).and_then(|s| self.number(s)) else {
            return false;
        };
        self.arenas.push((n, at));
        // The lowest first.
        self.free.extend((0..(ARENA / PAGE) as usize).rev().map(|i| (n, at + i * PAGE as usize)));
        true
    }

    /// `page` is held at `at` in the arena that is `copy`.
    fn hold(&mut self, page: u64, at: usize, copy: usize) {
        let (offset, mirror) = match &self.copies[copy] {
            CopySlot::Shadow(s) => (at as u64 - s.span().0, None),
            CopySlot::Reserved { .. } => (at as u64, Some(vec![0u8; PAGE as usize].into_boxed_slice())),
        };
        self.pages.insert(
            page,
            Held {
                at,
                copy,
                mirror,
                taken: 0,
                looked: u64::MAX,
                born: self.frame,
                owners: 0,
                theirs: false,
                cold_streak: 0,
                cold_skip: 0,
            },
        );
        self.order.push(page);
        fill(self.entry(page), copy, offset);
    }

    /// The packed structure at `address` is gone: the pages it alone had are
    /// given back.
    fn gone(&mut self, address: u64) {
        let Some(packed) = self.packed.remove(&address) else { return };
        let mut removed = false;
        for page in address / PAGE..=(address + packed.len - 1) / PAGE {
            let Some(held) = self.pages.get_mut(&page) else { continue };
            held.owners = held.owners.saturating_sub(1);
            if held.owners == 0 && held.theirs {
                self.free.push((held.copy, held.at));
                self.pages.remove(&page);
                // SAFETY: an entry of the directory, under the write lock.
                unsafe { self.entry(page).write_volatile(0) };
                removed = true;
            }
        }
        if removed {
            FAST_GONE_EPOCH.fetch_add(1, Ordering::Release);
        }
        self.stats.gone += 1;
    }

    /// Whether the packed structure at `address` is still in title memory.
    fn there(&self, address: u64) -> bool {
        let mut header = [0u8; 8];
        crate::texture::committed(address as *const u8, 8) && {
            crate::host::copy_mapped(header.as_mut_ptr(), address as *const u8, 8, false);
            self.packed.get(&address).is_some_and(|p| p.header == u64::from_le_bytes(header))
        }
    }

    /// Looks at some of the pages and packed structures again.
    fn look_again(&mut self) {
        let cold_on = cold_skip_enabled();
        for _ in 0..self.order.len().div_ceil(SWEEP) {
            self.sweep = (self.sweep + 1) % self.order.len();
            let page = self.order[self.sweep];
            if let Some(held) = self.pages.get_mut(&page) {
                if cold_on && is_cold_candidate(self.frame, held.born, held.theirs, held.taken) {
                    if held.cold_skip > 0 {
                        held.cold_skip -= 1;
                        self.stats.cold_skipped += 1;
                        continue;
                    }
                }
                self.bring(page, page + 1);
            } else {
                self.order.swap_remove(self.sweep);
                if self.order.is_empty() {
                    break;
                }
            }
        }
        for _ in 0..self.packed_order.len().div_ceil(SWEEP) {
            self.packed_sweep = (self.packed_sweep + 1) % self.packed_order.len();
            let address = self.packed_order[self.packed_sweep];
            if !self.packed.contains_key(&address) {
                self.packed_order.swap_remove(self.packed_sweep);
                if self.packed_order.is_empty() {
                    break;
                }
            } else if !self.there(address) {
                self.gone(address);
            }
        }
    }

    /// A dispatch of the builder was given `address` to write: if it is in a
    /// title buffer's copy, stores by address reach that from here on.
    fn opens(&mut self, address: u64) {
        let Some(n) = self.map(address / PAGE).then(|| self.copy_of(address / PAGE)).flatten() else {
            return;
        };
        if self.pages.contains_key(&(address / PAGE)) || !self.open.insert(n) {
            return;
        }
        // (Its pages hold what the CPU writes beside the builder's scratch.)
        let Some(shadow) = self.copies[n].as_shadow() else {
            return;
        };
        shadow.keep_stores();
        let (first, len) = shadow.span();
        tracing::info!(
            start = format_args!("{first:#x}"),
            len,
            "title memory by address: the structure builder may store in a title buffer"
        );
        for page in first.div_ceil(PAGE)..(first + len) / PAGE {
            if self.copy_of(page) == Some(n) {
                fill(self.entry(page), n, page * PAGE - first);
            }
        }
    }

    /// [`Memory::map`] of the pages of `[address, address + len)`, up to the
    /// first that is not the title's, and what the title wrote there since
    /// they were taken goes into the arenas.
    fn ready(&mut self, address: u64, len: u64) {
        let first = address / PAGE;
        let mut end = first;
        while end * PAGE < address + len && self.map(end) {
            end += 1;
        }
        self.bring(first, end);
    }

    /// Returns `true` iff `self.ready(address, len)` is guaranteed to be a
    /// read-only no-op in `frame` (every page up to the first refused/OOB page
    /// is already mapped and either not arena-backed or already checked in
    /// `frame`).
    fn is_ready_noop(&self, address: u64, len: u64, frame: u64) -> bool {
        let mut p = address / PAGE;
        let limit = address.saturating_add(len);
        while p * PAGE < limit {
            if self.copy_of(p).is_some() {
                if self.pages.get(&p).is_some_and(|h| h.looked != frame) {
                    return false;
                }
                p += 1;
            } else if p < 0x1_0000
                || p >= u64::from(MEMORY_PAGES) - 1
                || self.refused.contains(&p)
            {
                break;
            } else {
                return false;
            }
        }
        true
    }

    #[inline]
    fn publish_spare_ok(&self) {
        FAST_SPARE_OK.store(
            self.free.len() >= SPARE || self.pages.len() + self.free.len() >= MOST,
            Ordering::Release,
        );
    }

    /// Takes the pages `[first, end)` that are in arenas from title memory
    /// where it wrote them.
    fn bring(&mut self, first: u64, end: u64) {
        // Once a frame: the builder names the same pages list after list.
        let frame = self.frame;
        if !(first..end).any(|page| self.pages.get(&page).is_some_and(|h| h.looked != frame)) {
            return;
        }
        let started = std::time::Instant::now();
        let answer = crate::watch::writes((first * PAGE) as usize, (end * PAGE) as usize, true);
        for page in first..end {
            let Some(held) = self.pages.get_mut(&page) else {
                continue;
            };
            if held.looked == frame {
                continue;
            }
            held.looked = frame;
            self.stats.looked += 1;
            let wrote = answer
                .as_ref()
                .map(|(_, w)| w.binary_search_by_key(&(page as usize), |w| w.0).map_or(0, |i| w[i].1));
            let now = answer.as_ref().map_or(1, |a| a.0);
            let stale = held.taken == 0 || wrote.is_none_or(|w| w > held.taken);
            if !stale {
                if is_cold_candidate(frame, held.born, held.theirs, held.taken) {
                    held.cold_streak = held.cold_streak.saturating_add(1).min(COLD_MAX_SHIFT);
                    held.cold_skip = cold_backoff_skips(held.cold_streak);
                }
                continue;
            }
            held.cold_streak = 0;
            held.cold_skip = 0;
            let never = std::mem::replace(&mut held.taken, now.max(1)) == 0;
            let copy_slot = &self.copies[held.copy];
            if let Some(mirror) = held.mirror.as_mut() {
                let mut title = [0u8; PIECE];
                if never {
                    for piece in (0..PAGE as usize).step_by(PIECE) {
                        let from = (page * PAGE) as usize + piece;
                        crate::host::copy_mapped(title.as_mut_ptr(), from as *const u8, PIECE, false);
                        mirror[piece..piece + PIECE].copy_from_slice(&title);
                    }
                    self.stats.changed += PAGE;
                    queue_reserved_upload(copy_slot.buffer(), held.at as u64, mirror.to_vec());
                } else {
                    let mut runs = Vec::new();
                    for piece in (0..PAGE as usize).step_by(PIECE) {
                        let from = (page * PAGE) as usize + piece;
                        crate::host::copy_mapped(title.as_mut_ptr(), from as *const u8, PIECE, false);
                        let ours = &mut mirror[piece..piece + PIECE];
                        self.stats.changed += merge_runs(
                            &title,
                            ours,
                            false,
                            held.at as u64 + piece as u64,
                            &mut runs,
                        ) as u64
                            * 4;
                    }
                    if !runs.is_empty() {
                        queue_reserved_uploads(copy_slot.buffer(), runs);
                    }
                }
            } else if let Some(shadow) = copy_slot.as_shadow() {
                let base = held.at - shadow.span().0 as usize;
                let mut title = [0u8; PIECE];
                for piece in (0..PAGE as usize).step_by(PIECE) {
                    let from = (page * PAGE) as usize + piece;
                    // (Pages that are not there read as zeros.)
                    crate::host::copy_mapped(title.as_mut_ptr(), from as *const u8, PIECE, false);
                    // SAFETY: a page of an arena of ours, under the mutex.
                    let ours = unsafe { std::slice::from_raw_parts_mut((held.at + piece) as *mut u8, PIECE) };
                    self.stats.changed += merge(&title, ours, never) as u64 * 4;
                }
                if never {
                    shadow.resend(base, base + PAGE as usize);
                }
            }
        }
        self.stats.micros += started.elapsed().as_micros() as u64;
    }

    /// The bytes of a packed structure title memory has at `address` by now,
    /// and its first two dwords.
    fn packed_at(&self, address: u64) -> Option<(u64, u64)> {
        if address & 0xFF != 0 {
            return None;
        }
        let mut header = [0u8; 8];
        crate::host::copy_mapped(header.as_mut_ptr(), address as *const u8, 8, false);
        let header = u64::from_le_bytes(header);
        Some((packed_len(header)?, header))
    }

    /// At the submission of a list whose builder dispatch was given `address`
    /// outside buffers, in the order of its copies: what title memory has
    /// there now goes up. When the dispatch is recorded it may not be there
    /// yet: the title's queue waits for its streaming. (Nothing is asked of
    /// the write watch here: the submission's asking stands.)
    fn land(&mut self, address: u64) {
        let page = address / PAGE;
        if !crate::texture::committed((page * PAGE) as *const u8, PAGE as usize) {
            return;
        }
        let Some((len, header)) = self.packed_at(address) else {
            // Anything else: what came since its page was first taken.
            for page in page..=(address + VIEW - 1) / PAGE {
                if self.pages.get(&page).is_some_and(|h| h.born + YOUNG >= self.frame) {
                    self.take(page, 0, PAGE as usize, false);
                }
            }
            return;
        };
        if let Some(known) = self.packed.get_mut(&address) {
            let soon = known.frame + AGAIN >= self.frame;
            known.frame = self.frame;
            if known.header == header && soon {
                return;
            }
            if known.header != header {
                self.gone(address);
            }
        }
        let last = (address + len - 1) / PAGE;
        if !self.packed.contains_key(&address) {
            self.packed.insert(address, Packed { frame: self.frame, len, header });
            self.packed_order.push(address);
            for page in page..=last {
                let new = self.copy_of(page).is_none();
                if new && !self.place(page) {
                    continue;
                }
                if let Some(held) = self.pages.get_mut(&page) {
                    held.owners += 1;
                    held.theirs |= new;
                }
            }
            self.stats.packed_bytes += len;
        }
        for page in page..=last {
            if let Some(held) = self.pages.get_mut(&page) {
                held.cold_streak = 0;
                held.cold_skip = 0;
            }
            let from = address.max(page * PAGE) - page * PAGE;
            let to = (address + len).min((page + 1) * PAGE) - page * PAGE;
            self.take(page, from as usize, to as usize, true);
        }
        self.stats.packed += 1;
    }

    /// A place in an arena for a page of committed title memory, at a
    /// submission: only one there is already (the list brings up the arenas
    /// it knew when it was recorded).
    fn place(&mut self, page: u64) -> bool {
        if page < 0x1_0000
            || page >= u64::from(MEMORY_PAGES) - 1
            || !crate::texture::committed((page * PAGE) as *const u8, PAGE as usize)
            || crate::shadow::in_buffer(page * PAGE, PAGE).is_some()
        {
            return false;
        }
        let Some((copy, at)) = self.free.pop() else {
            return false;
        };
        self.hold(page, at, copy);
        crate::watch::wrote(self.entry(page) as usize, 8);
        self.take(page, 0, PAGE as usize, true);
        true
    }

    /// Bytes `from..to` of `page` from title memory into its arena's page, at
    /// a submission; `whole`: sent whether they differ from those last taken
    /// or not.
    fn take(&mut self, page: u64, from: usize, to: usize, whole: bool) {
        let Some(held) = self.pages.get_mut(&page) else { return };
        held.cold_streak = 0;
        held.cold_skip = 0;
        let copy_slot = &self.copies[held.copy];
        if let Some(mirror) = held.mirror.as_mut() {
            let mut title = [0u8; PIECE];
            if whole {
                let mut at = from;
                while at < to {
                    let n = (PIECE - at % PIECE).min(to - at);
                    crate::host::copy_mapped(
                        title.as_mut_ptr(),
                        (page as usize * PAGE as usize + at) as *const u8,
                        n,
                        false,
                    );
                    mirror[at..at + n].copy_from_slice(&title[..n]);
                    at += n;
                }
                if to > from {
                    queue_reserved_upload(
                        copy_slot.buffer(),
                        held.at as u64 + from as u64,
                        mirror[from..to].to_vec(),
                    );
                }
            } else {
                let mut runs = Vec::new();
                let mut at = from;
                while at < to {
                    let n = (PIECE - at % PIECE).min(to - at);
                    crate::host::copy_mapped(
                        title.as_mut_ptr(),
                        (page as usize * PAGE as usize + at) as *const u8,
                        n,
                        false,
                    );
                    let ours = &mut mirror[at..at + n];
                    if ours != &title[..n] {
                        if n % 4 == 0 && at % 4 == 0 {
                            merge_runs(&title[..n], ours, false, held.at as u64 + at as u64, &mut runs);
                        } else {
                            ours.copy_from_slice(&title[..n]);
                            runs.push((held.at as u64 + at as u64, ours.to_vec()));
                        }
                    }
                    at += n;
                }
                if !runs.is_empty() {
                    queue_reserved_uploads(copy_slot.buffer(), runs);
                }
            }
            return;
        }
        let Some(shadow) = copy_slot.as_shadow() else { return };
        let base = held.at - shadow.span().0 as usize;
        let mut title = [0u8; PIECE];
        let mut at = from;
        while at < to {
            let n = (PIECE - at % PIECE).min(to - at);
            crate::host::copy_mapped(title.as_mut_ptr(), (page as usize * PAGE as usize + at) as *const u8, n, false);
            // SAFETY: a page of an arena of ours, under the mutex.
            let ours = unsafe { std::slice::from_raw_parts_mut((held.at + at) as *mut u8, n) };
            if *ours != title[..n] {
                ours.copy_from_slice(&title[..n]);
                crate::watch::wrote(held.at + at, n);
            }
            at += n;
        }
        if whole {
            shadow.resend(base + from, base + to);
        }
    }

    /// The pages shaders found empty since the last frame.
    fn take_faults(&mut self) {
        let mut pages = Vec::new();
        for i in 1..MEMORY_FAULTS as usize {
            // SAFETY: inside the faults' mapping; the GPU may be writing,
            // a number missed now is written again next frame.
            let at = unsafe { self.faults.1.add(i) };
            // SAFETY: as above.
            let page = unsafe { at.read_volatile() };
            if page != 0 {
                pages.push(u64::from(page));
                // SAFETY: as above.
                unsafe { at.write_volatile(0) };
            }
        }
        if pages.is_empty() {
            return;
        }
        pages.sort_unstable();
        let mut made = 0;
        for &page in &pages {
            if made < FAULTS && self.faulted < FAULTS_ALL && self.copy_of(page).is_none() && self.map(page) {
                made += 1;
                self.faulted += 1;
                self.bring(page, page + 1);
            }
        }
        self.stats.faults += pages.len() as u64;
        // Each is an access that read 0 or was dropped.
        static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let said = SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if said < 40 || said.is_multiple_of(100) {
            let some: Vec<String> = pages
                .iter()
                .step_by(pages.len().div_ceil(12))
                .map(|&p| format!("{:#x}", p * PAGE))
                .collect();
            tracing::warn!(
                frame = self.frame,
                pages = pages.len(),
                made,
                held = self.pages.len(),
                ?some,
                "title memory by address: shaders touched pages that had no copy (those accesses read 0 or were dropped); those that are the title's are there now"
            );
        }
    }

    /// The structures named in a list's upload memory around `address`
    /// (instances of a top-level build: a structure's address is their last
    /// 8 bytes): the first page of each.
    fn named_in_upload(&mut self, address: u64) {
        let Some((from, len)) = crate::upload::block(address as usize) else {
            return;
        };
        // SAFETY: the block is handed out and stays mapped; the title wrote
        // it before it recorded the dispatch.
        let words = unsafe { std::slice::from_raw_parts(from as *const u64, len / 8) };
        let mut seen = std::collections::HashSet::new();
        for &word in words {
            if word & 0xFF == 0 && (1 << 32..1 << 37).contains(&word) && seen.insert(word / PAGE) && self.map(word / PAGE) {
                let page = word / PAGE;
                self.bring(page, page + 1);
            }
        }
    }

    /// A small title buffer whose results come back, if its pages are
    /// windows of title memory itself (or a copy of the buffer's own).
    fn small(&mut self, list: &HostList, start: u64, len: u64) {
        let mut at = start;
        while at < start + len {
            let page = at / PAGE;
            let n = ((page + 1) * PAGE).min(start + len) - at;
            self.map(page);
            if let Some(k) = self.copy_of(page)
                && !self.pages.contains_key(&page)
                && let Some(shadow) = self.copies[k].as_shadow()
            {
                shadow.refresh(list, at, n);
                shadow.gpu_writes(list, at, n);
                self.stats.back += 1;
            }
            at += n;
        }
    }

    /// Every copy is brought up to date when `list` is submitted, after what
    /// it deferred so far (once until a copy of the title's intervenes).
    fn bring_up(&self, list: &HostList) {
        let (start, len) = self.directory.1.span();
        self.directory.1.refresh(list, start, len);
        for copy in &self.copies {
            if let Some(shadow) = copy.as_shadow() {
                let (start, len) = shadow.span();
                shadow.refresh(list, start, len);
            }
        }
    }

    /// Every ten seconds or so, what was used.
    fn report(&mut self) {
        let now = std::time::Instant::now();
        let (since, frame) = *self.stats.from.get_or_insert((now, self.frame));
        if now.duration_since(since).as_secs_f64() < 10.0 {
            return;
        }
        let frames = self.frame.wrapping_sub(frame).max(1) as f64;
        let mut s = std::mem::take(&mut self.stats);
        s.uses[0] += FAST_USES[0].swap(0, Ordering::Relaxed);
        s.uses[1] += FAST_USES[1].swap(0, Ordering::Relaxed);
        let reserved_chunks: usize = self.reserved.iter().map(|r| r.mapped_chunks).sum();
        tracing::info!(
            "title memory by address: {} pages ({} MB) in {} arenas ({} reserved chunks in {} reserved), {} copies in all; per frame {:.0} dispatches that read, {:.0} that build, \
             {:.1} pages that had no copy, {:.1} pages turned down, {:.1} results brought back; {:.0} pages looked at, {:.0} cold skipped ({} total), {:.1} KB changed, \
             {:.1} packed structures ({} there), {:.2} ms; {} windows; since the last line {} KB of packed structures came and {} of them went, \
             and pages for constants {}, views written {}, others {}, upload memory {}, faults in all {}",
            self.pages.len(),
            (self.pages.len() as u64 * PAGE) >> 20,
            self.arenas.len(),
            reserved_chunks,
            self.reserved.len(),
            self.copies.len(),
            s.uses[0] as f64 / frames,
            s.uses[1] as f64 / frames,
            s.faults as f64 / frames,
            s.unknown as f64 / frames,
            s.back as f64 / frames,
            s.looked as f64 / frames,
            s.cold_skipped as f64 / frames,
            s.cold_skipped,
            s.changed as f64 / 1024.0 / frames,
            s.packed as f64 / frames,
            self.packed.len(),
            s.micros as f64 / 1000.0 / frames,
            self.windows,
            s.packed_bytes >> 10,
            s.gone,
            s.came[0],
            s.came[1],
            s.came[2],
            s.came[3],
            self.faulted
        );
        self.stats.from = Some((now, self.frame));
    }
}

/// A list with this key ([`HostList::used`]) asks the builder for sizes.
const SIZES: usize = usize::MAX - (9 << 33);

/// Whether a submission that asks for the sizes of structures is waited for,
/// and landed, before the title goes on (`VICTORY_BVH_SIZES_WAIT=1`; off).
///
/// Off: it does not help. In run light-15, with it, 33 of 154 copies had the
/// slot's old size still (all of them recorded one frame after the size was
/// asked for) against 53 of 230 in light-11, 48 of 275 dynamic structures
/// were good, and the title asks in every frame, so every frame waits (109 ms
/// against 90). The title reads the slot before our submission of the asking
/// list is through, or reads it for another purpose; not known.
///
/// The title asks for a new structure's compacted size (a program of one
/// thread stores it into a small buffer), reads it a frame or two later
/// without looking whether it is there, takes memory of that size and copies
/// the structure into it. With submissions that land up to two frames late it
/// read what the slot held before, some other structure's size, and the copy
/// wrote over its neighbours: of 230 such copies of run light-11, 99 were
/// asked for two frames earlier and landed in that frame, none of those with
/// the right size.
fn sizes_wait() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BVH_SIZES_WAIT").is_some_and(|v| v == "1"))
}

/// Whether a dispatch of the builder is its program of a structure's size:
/// one thread, the structure's address and what to store (1: the compacted
/// size) as constants, a small title buffer to store into.
fn asks_size(written: &[u64], constants: &[u32], threads: Option<[u32; 3]>) -> bool {
    threads == Some([1, 1, 1])
        && matches!(*constants, [_, hi, 1..=3, ..] if (1..0x20).contains(&hi))
        && written.first().is_some_and(|&at| crate::shadow::in_buffer(at, 1).is_some_and(|b| b.1 <= BACK))
}

/// Whether one of `lists` asks for sizes.
pub(crate) fn asked_sizes<'a>(lists: impl Iterator<Item = &'a HostList>) -> bool {
    let mut lists = lists;
    let asked = sizes_wait() && lists.any(|l| l.used(SIZES));
    if asked {
        static TIMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = TIMES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if n.is_power_of_two() || n.is_multiple_of(100) {
            tracing::info!(n, frame = crate::frame::current(), "submissions that ask for structures' sizes, waited for");
        }
    }
    asked
}

/// [`fill`] of a page stores by address do not reach.
fn close(entry: *mut u32, n: usize, offset: u64) {
    fill(entry, n | MEMORY_READ_ONLY as usize, offset);
}

/// The offset first: a shader that sees the number sees it too.
fn fill(entry: *mut u32, n: usize, offset: u64) {
    // SAFETY: an entry of the directory, under the mutex.
    unsafe {
        entry.add(1).write_volatile(offset as u32);
        entry.write_volatile(n as u32 + 1);
    }
}

/// The bytes of a packed structure whose first two dwords these are: the
/// version (6) with the marks of a bottom level and of one that is packed,
/// and its size unpacked in 64-byte nodes.
fn packed_len(header: u64) -> Option<u64> {
    let (version, nodes) = (header as u32, header >> 32);
    let marks = version >> 16;
    // The header counts its nodes of 64 bytes without the last one: the
    // builder's own program of a structure's size stores one more.
    let len = (nodes + 1) * 64;
    (version & 0xFFFF == 6 && marks & 0x8100 == 0x8100 && nodes > 0 && len <= PACKED).then_some(len)
}

/// Puts what `title` holds into `ours` (what was last taken): the dwords that
/// differ. How many.
fn merge(title: &[u8; PIECE], ours: &mut [u8], never: bool) -> usize {
    if never {
        ours.copy_from_slice(title);
        return PIECE / 4;
    }
    if ours == title {
        return 0;
    }
    let mut changed = 0;
    for (t, o) in title.chunks_exact(4).zip(ours.chunks_exact_mut(4)) {
        if t != o {
            o.copy_from_slice(t);
            changed += 1;
        }
    }
    changed
}

/// Dword-level diffing for reserved-arena CPU mirrors: updates `ours` in place
/// and appends contiguous changed dword runs `(dst_offset, bytes)` to `out`.
fn merge_runs(
    title: &[u8],
    ours: &mut [u8],
    never: bool,
    base_offset: u64,
    out: &mut Vec<(u64, Vec<u8>)>,
) -> usize {
    if never {
        ours.copy_from_slice(title);
        out.push((base_offset, ours.to_vec()));
        return title.len() / 4;
    }
    if ours == title {
        return 0;
    }
    let mut changed = 0usize;
    let mut run_start: Option<usize> = None;
    for (idx, (t, o)) in title.chunks_exact(4).zip(ours.chunks_exact_mut(4)).enumerate() {
        if t != o {
            o.copy_from_slice(t);
            changed += 1;
            if run_start.is_none() {
                run_start = Some(idx * 4);
            }
        } else if let Some(start) = run_start.take() {
            let end = idx * 4;
            out.push((base_offset + start as u64, title[start..end].to_vec()));
        }
    }
    if let Some(start) = run_start {
        let end = (title.len() / 4) * 4;
        out.push((base_offset + start as u64, title[start..end].to_vec()));
    }
    changed
}

fn queue_reserved_upload(buffer: &ID3D12Resource, dst_offset: u64, data: Vec<u8>) {
    if data.is_empty() {
        return;
    }
    let mut q = RESERVED_QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    q.uploads.push(PendingUpload {
        buffer: buffer.clone(),
        dst_offset,
        data,
    });
    RESERVED_PENDING.store(true, std::sync::atomic::Ordering::Release);
}

fn queue_reserved_uploads(buffer: &ID3D12Resource, runs: Vec<(u64, Vec<u8>)>) {
    if runs.is_empty() {
        return;
    }
    let mut q = RESERVED_QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    for (dst_offset, data) in runs {
        if !data.is_empty() {
            q.uploads.push(PendingUpload {
                buffer: buffer.clone(),
                dst_offset,
                data,
            });
        }
    }
    RESERVED_PENDING.store(true, std::sync::atomic::Ordering::Release);
}

fn buffer_barrier(
    buffer: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: borrowed pointer valid while the barrier is submitted.
                pResource: unsafe { std::mem::transmute_copy(buffer) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

/// Flushes pending `UpdateTileMappings` and transient-ring `CopyBufferRegion`
/// uploads for `VICTORY_BVH_ONE_ARENA` on `host`'s direct queue before any
/// command list in the submission runs. Caller must hold the host submission lock.
pub(crate) fn flush_reserved(host: &crate::host::Host, fence_value: u64) {
    if !RESERVED_PENDING.swap(false, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    let (tile_maps, uploads) = {
        let mut q = RESERVED_QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        (std::mem::take(&mut q.tile_maps), std::mem::take(&mut q.uploads))
    };
    let queue = host.queue();
    for map in &tile_maps {
        let region_start = D3D12_TILED_RESOURCE_COORDINATE {
            X: map.chunk_index * TILES_PER_CHUNK,
            Y: 0,
            Z: 0,
            Subresource: 0,
        };
        let region_size = D3D12_TILE_REGION_SIZE {
            NumTiles: TILES_PER_CHUNK,
            UseBox: false.into(),
            Width: TILES_PER_CHUNK,
            Height: 1,
            Depth: 1,
        };
        let range_flag = D3D12_TILE_RANGE_FLAG_NONE;
        let heap_offset = 0u32;
        let range_count = TILES_PER_CHUNK;
        // SAFETY: valid reserved buffer, 64 MiB default heap, and serialized host queue.
        unsafe {
            queue.UpdateTileMappings(
                &map.buffer,
                1,
                Some(&region_start),
                Some(&region_size),
                &map.heap,
                1,
                Some(&range_flag),
                Some(&heap_offset),
                Some(&range_count),
                D3D12_TILE_MAPPING_FLAG_NONE,
            );
        }
    }
    if uploads.is_empty() {
        return;
    }
    let total_bytes: usize = uploads.iter().map(|u| u.data.len()).sum();
    if total_bytes == 0 {
        return;
    }
    let completed = host.completed_fence();
    let chunk = {
        let mut q = RESERVED_QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        // Reuse the smallest retired upload buffer that fits `total_bytes`.
        let best = q
            .ring
            .iter()
            .enumerate()
            .filter(|(_, c)| c.fence <= completed && c.capacity >= total_bytes)
            .min_by_key(|(_, c)| c.capacity)
            .map(|(i, _)| i);
        // Trim excess retired buffers if the pool grew large.
        let mut chosen = best.map(|i| q.ring.swap_remove(i));
        if q.ring.len() > 8 {
            q.ring.retain(|c| c.fence > completed);
        }
        if chosen.is_none() {
            let cap = total_bytes.next_power_of_two().max(4 << 20);
            if let Some((buffer, data)) = host.upload_buffer(cap as u64) {
                crate::host::name(&buffer, || format!("VICTORY_BVH_ONE_ARENA upload ring ({} KiB)", cap >> 10));
                chosen = Some(UploadRingChunk {
                    buffer,
                    data,
                    capacity: cap,
                    fence: 0,
                });
            }
        }
        chosen
    };
    let Some(mut chunk) = chunk else {
        tracing::warn!(total_bytes, "VICTORY_BVH_ONE_ARENA: failed to allocate transient upload buffer");
        return;
    };
    let Some((allocator, cmd_list)) = host.acquire_upload_prelude() else {
        let mut q = RESERVED_QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        q.ring.push(chunk);
        return;
    };
    let mut unique_dsts: Vec<ID3D12Resource> = Vec::new();
    let mut copies: Vec<(usize, u64, u64, u64)> = Vec::with_capacity(uploads.len());
    let mut cursor = 0usize;
    for u in &uploads {
        let dst_idx = if let Some(i) = unique_dsts.iter().position(|r| r == &u.buffer) {
            i
        } else {
            unique_dsts.push(u.buffer.clone());
            unique_dsts.len() - 1
        };
        let len = u.data.len();
        // SAFETY: `chunk.capacity >= total_bytes` and `chunk.data` is persistently mapped.
        unsafe {
            std::ptr::copy_nonoverlapping(u.data.as_ptr(), chunk.data.add(cursor), len);
        }
        copies.push((dst_idx, u.dst_offset, cursor as u64, len as u64));
        cursor += len;
    }
    let recorded: windows::core::Result<()> = unsafe {
        (|| {
            allocator.Reset()?;
            cmd_list.Reset(&allocator, None)?;
            let to_copy: Vec<D3D12_RESOURCE_BARRIER> = unique_dsts
                .iter()
                .map(|r| buffer_barrier(r, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST))
                .collect();
            if !to_copy.is_empty() {
                cmd_list.ResourceBarrier(&to_copy);
            }
            for &(dst_idx, dst_offset, src_offset, len) in &copies {
                cmd_list.CopyBufferRegion(&unique_dsts[dst_idx], dst_offset, &chunk.buffer, src_offset, len);
            }
            let to_uav: Vec<D3D12_RESOURCE_BARRIER> = unique_dsts
                .iter()
                .map(|r| buffer_barrier(r, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS))
                .collect();
            if !to_uav.is_empty() {
                cmd_list.ResourceBarrier(&to_uav);
            }
            cmd_list.Close()?;
            let list: ID3D12CommandList = windows::core::Interface::cast(&cmd_list)?;
            queue.ExecuteCommandLists(&[Some(list)]);
            Ok(())
        })()
    };
    if let Err(e) = recorded {
        tracing::warn!(error = %e, "VICTORY_BVH_ONE_ARENA: upload prelude failed");
    }
    chunk.fence = fence_value;
    {
        let mut q = RESERVED_QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        q.ring.push(chunk);
    }
    crate::host::release_upload_prelude(fence_value, (allocator, cmd_list));
}

/// Before a draw whose shader reads title memory by address: what its
/// root arguments name is made ready (`addresses`: its root views, of them
/// `written` those it writes; `constants`: its root constants, see the
/// module), every numbered copy
/// has its view in `heap`'s run and is brought up to date when `list` is
/// submitted. None if the host cannot hold it; the draw is then dropped.
pub(crate) fn ready(
    list: &HostList,
    heap: &HostHeap,
    addresses: &[u64],
    written: &[u64],
    constants: &[u32],
    use_: Use,
    threads: Option<[u32; 3]>,
) -> Option<Ready> {
    const READ: usize = usize::MAX - 0x6d;
    let named_key = |kind: usize, at: u64| usize::MAX - (kind << 26) - (at / PAGE) as usize;
    let bring_up_key = |copies_len: usize| usize::MAX - (6 << 33) - copies_len;
    let builds = use_ != Use::Reads;
    let frame = crate::frame::current();
    let key = std::ptr::from_ref(heap) as usize;

    if memory_ready_fast_enabled() && !diagnostics_active(builds) && (!builds || !sizes_wait()) {
        // Tier 1: fully lock-free fast path (no `MEMORY` lock at all).
        // Valid when frame maintenance already ran, the heap's UAV run covers
        // all current copies, `list` already did `keep` + `bring_up` for this
        // `copies_len`, and every candidate address/constant was already
        // processed on `list`.
        let dir_gpu = FAST_DIR_GPU.load(Ordering::Acquire);
        if dir_gpu != 0 && FAST_FRAME.load(Ordering::Acquire) == frame {
            let copies_len = FAST_COPIES_LEN.load(Ordering::Acquire);
            if (!builds || FAST_SPARE_OK.load(Ordering::Acquire))
                && let Some((base, made)) = heap_cache_get(key)
                && made == copies_len
                && list.used(READ)
                && list.used(bring_up_key(copies_len as usize))
            {
                let mut all_seen = true;
                for (i, &c) in constants.iter().enumerate() {
                    if let Some(&high) = constants.get(i + 1)
                        && (1..=0x1F).contains(&high)
                        && c >= 0x1_0000
                    {
                        let at = u64::from(c) | u64::from(high) << 32;
                        if !list.used(named_key(1, at)) {
                            all_seen = false;
                            break;
                        }
                    }
                    if builds && (0x0100_0000..0x2000_0000).contains(&c) {
                        let at = u64::from(c) << 8;
                        if !list.used(named_key(1, at)) {
                            all_seen = false;
                            break;
                        }
                    }
                }
                if all_seen {
                    for &at in addresses.iter().filter(|&&a| a >= 1 << 32) {
                        if builds {
                            if !list.used(usize::MAX - (3 << 33) - (at >> 8) as usize) {
                                all_seen = false;
                                break;
                            }
                            if written.contains(&at)
                                && !list.used(usize::MAX - (4 << 33) - (at >> 2 & 0x7FFF_FFFF) as usize)
                            {
                                all_seen = false;
                                break;
                            }
                        }
                        if !list.used(named_key(2, at)) {
                            all_seen = false;
                            break;
                        }
                    }
                }
                if all_seen {
                    FAST_USES[usize::from(builds)].fetch_add(1, Ordering::Relaxed);
                    return Some(Ready {
                        directory: dir_gpu,
                        faults: FAST_FAULTS_GPU.load(Ordering::Relaxed),
                        base,
                    });
                }
            }

            // Tier 2: shared-read fast path (`MEMORY.read()`) for `Use::Reads`.
            // Multiple `VICTORY_THIN` threads run concurrently when a new list
            // or new address on a list only references pages that are already
            // mapped and checked this frame (or refused), without taking the
            // exclusive write lock.
            if !builds {
                let guard = MEMORY.read().unwrap_or_else(|e| e.into_inner());
                if let Some(m) = guard.as_ref()
                    && m.frame == frame
                    && let Some(&(base, made)) = m.heaps.get(&key)
                    && made == m.copies.len() as u32
                {
                    let mut read_ok = true;
                    for (i, &c) in constants.iter().enumerate() {
                        if let Some(&high) = constants.get(i + 1)
                            && (1..=0x1F).contains(&high)
                            && c >= 0x1_0000
                        {
                            let at = u64::from(c) | u64::from(high) << 32;
                            if !list.used(named_key(1, at)) && !m.is_ready_noop(at, 1, frame) {
                                read_ok = false;
                                break;
                            }
                        }
                    }
                    if read_ok {
                        for &at in addresses.iter().filter(|&&a| a >= 1 << 32) {
                            if list.used(named_key(2, at)) {
                                continue;
                            }
                            let ok = match crate::shadow::in_buffer(at, 1) {
                                Some(_) => {
                                    crate::upload::block(at as usize).is_none()
                                        && m.is_ready_noop(at, 1, frame)
                                }
                                None => m.is_ready_noop(at, PAGE, frame),
                            };
                            if !ok {
                                read_ok = false;
                                break;
                            }
                        }
                    }
                    if read_ok {
                        for (i, &c) in constants.iter().enumerate() {
                            if let Some(&high) = constants.get(i + 1)
                                && (1..=0x1F).contains(&high)
                                && c >= 0x1_0000
                            {
                                let at = u64::from(c) | u64::from(high) << 32;
                                list.first_use(named_key(1, at));
                            }
                        }
                        for &at in addresses.iter().filter(|&&a| a >= 1 << 32) {
                            list.first_use(named_key(2, at));
                        }
                        let first_read = list.first_use(READ);
                        if list.first_use(bring_up_key(m.copies.len())) {
                            m.bring_up(list);
                        }
                        if first_read {
                            list.keep(&m.faults.0);
                        }
                        FAST_USES[0].fetch_add(1, Ordering::Relaxed);
                        let directory = &m.directory.1;
                        return Some(Ready {
                            directory: directory.gpu(directory.span().0),
                            faults: m.faults.2,
                            base,
                        });
                    }
                }
                drop(guard);
            }
        }
    }

    let mut guard = MEMORY.write().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        *guard = Memory::new();
        if let Some(m) = guard.as_ref() {
            FAST_FAULTS_GPU.store(m.faults.2, Ordering::Relaxed);
            FAST_DIR_GPU.store(m.directory.1.gpu(m.directory.1.span().0), Ordering::Release);
        }
    }
    let m = guard.as_mut()?;
    if m.frame != frame {
        m.frame = frame;
        m.refused.clear();
        m.take_faults();
        m.look_again();
        m.report();
        #[cfg(feature = "diagnostics")]
        m.trace.look(frame);
        FAST_FRAME.store(frame, Ordering::Release);
    }
    #[cfg(feature = "diagnostics")]
    if use_ != Use::Reads {
        m.trace.dispatch(frame, list, addresses, written, constants, threads);
    }
    if builds && sizes_wait() && asks_size(written, constants, threads) {
        list.first_use(SIZES);
    }
    while builds && m.free.len() < SPARE && m.pages.len() + m.free.len() < MOST && m.another() {}
    m.stats.uses[usize::from(builds)] += 1;
    // Once per list and page named: the builder dispatches hundreds of times
    // a frame with the same arguments.
    let named = |kind: usize, at: u64| list.first_use(named_key(kind, at));
    // A title address in two constants (low dword, then bits 32 to 39), or
    // in one in 256-byte units (the builder's alone). A constant that only
    // looks like one names memory nothing reads; one that is not the title's
    // memory is refused.
    let held = |m: &Memory| m.pages.len() as u64;
    let before = held(m);
    for (i, &c) in constants.iter().enumerate() {
        if let Some(&high) = constants.get(i + 1)
            && (1..=0x1F).contains(&high)
            && c >= 0x1_0000
        {
            let at = u64::from(c) | u64::from(high) << 32;
            if named(1, at) {
                m.ready(at, 1);
            }
        }
        if builds && (0x0100_0000..0x2000_0000).contains(&c) {
            let at = u64::from(c) << 8;
            if named(1, at) {
                m.ready(at, 1);
            }
        }
    }
    let mut came = [held(m) - before, 0, 0, 0];
    for &at in addresses.iter().filter(|&&a| a >= 1 << 32) {
        // (Several structures to a page.)
        let mut packed = false;
        if builds
            && list.first_use(usize::MAX - (3 << 33) - (at >> 8) as usize)
            && crate::shadow::in_buffer(at, 1).is_none()
            && m.possible(at / PAGE)
        {
            // What it needs, as far as it is known now; the rest when the
            // list is submitted ([`Memory::land`]).
            if let Some((len, _)) = m.packed_at(at) {
                packed = true;
                for page in at / PAGE..=(at + len - 1) / PAGE {
                    let new = m.copy_of(page).is_none();
                    if m.map(page)
                        && new
                        && let Some(held) = m.pages.get_mut(&page)
                    {
                        held.theirs = true;
                    }
                }
                m.bring(at / PAGE, (at + len - 1) / PAGE + 1);
            }
            list.defer_host(move || {
                if let Some(m) = MEMORY.write().unwrap_or_else(|e| e.into_inner()).as_mut() {
                    m.land(at);
                    m.publish_spare_ok();
                }
            });
            m.bring_up(list);
        }
        if builds && written.contains(&at) && list.first_use(usize::MAX - (4 << 33) - (at >> 2 & 0x7FFF_FFFF) as usize) {
            if let Some((start, len)) = crate::shadow::in_buffer(at, 1)
                && len <= BACK
                && use_ == (Use::Builds { back: true })
                && list.first_use(usize::MAX - (5 << 33) - (start >> 2 & 0x7FFF_FFFF) as usize)
            {
                m.small(list, start, len);
            }
            m.opens(at);
            if !packed && crate::shadow::in_buffer(at, 1).is_none() {
                #[cfg(feature = "diagnostics")]
                {
                    let built = m.dump.built.entry(at).or_insert((frame, frame, 0));
                    (built.1, built.2) = (frame, built.2 + 1);
                }
                let before = held(m);
                m.ready(at, BUILT);
                came[1] += held(m).saturating_sub(before);
            }
        }
        if packed || !named(2, at) {
            continue;
        }
        let before = held(m);
        match crate::shadow::in_buffer(at, 1) {
            Some(_) => {
                m.ready(at, 1);
                m.named_in_upload(at);
                came[3] += held(m).saturating_sub(before);
            }
            None => {
                m.ready(at, if builds { VIEW } else { PAGE });
                came[2] += held(m).saturating_sub(before);
            }
        }
    }
    for (sum, n) in m.stats.came.iter_mut().zip(came) {
        *sum += n;
    }
    m.publish_spare_ok();
    let (base, made) = match m.heaps.get(&key) {
        Some(&run) => run,
        None => {
            // Held for the heap's life: not given back with a list's slots.
            let base = heap.dynamic(COPIES + 1)?;
            // Every slot of the run: a number shows no view of another kind.
            for n in 0..=COPIES {
                heap.null_raw_uav_at(base + n);
            }
            (base, 0)
        }
    };
    let copies_len = m.copies.len() as u32;
    for (n, copy) in m.copies.iter().enumerate().skip(made as usize) {
        heap.raw_uav_at(base + 1 + n as u32, copy.buffer(), 0, copy.len());
    }
    m.heaps.insert(key, (base, copies_len));
    heap_cache_put(key, base, copies_len);
    // Every copy by every list that has come to by-address memory, whoever
    // numbered it: an arena another list made while this one was being
    // recorded was brought up to date by that list's submission alone, which
    // may run after this one's (structures unpacked from zeros, and then
    // written over by the arena's first upload: in frames that stream much in
    // half of them, run light-8).
    let first_read = list.first_use(READ);
    if list.first_use(bring_up_key(m.copies.len())) {
        m.bring_up(list);
    }
    if first_read {
        list.keep(&m.faults.0);
        #[cfg(feature = "diagnostics")]
        m.dump(list, addresses);
    }
    #[cfg(feature = "diagnostics")]
    if use_ == Use::Reads {
        m.dump.walked(addresses);
    }
    let directory = &m.directory.1;
    Some(Ready {
        directory: directory.gpu(directory.span().0),
        faults: m.faults.2,
        base,
    })
}

/// `VICTORY_BVH_TRACE=1`: the sizes the builder is asked for (its program of
/// one thread that stores a structure's compacted size) and when title memory
/// has them, and the copies to a place of that size.
#[cfg(feature = "diagnostics")]
mod trace {
    use super::*;

    #[derive(Default)]
    pub(super) struct Trace {
        /// Frame, where the size goes, the structure, what title memory had.
        asked: Vec<(u64, u64, u64, u64)>,
        /// By structure, what its size was when last seen to change.
        sizes: HashMap<u64, (u64, u64)>,
        said: u32,
    }

    pub(super) fn on() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("VICTORY_BVH_TRACE").is_some_and(|v| v == "1"))
    }

    fn value(at: u64) -> u64 {
        let mut b = [0u8; 8];
        crate::host::copy_mapped(b.as_mut_ptr(), at as *const u8, 8, false);
        u64::from_le_bytes(b)
    }

    impl Trace {
        fn say(&mut self, text: String) {
            self.said += 1;
            if self.said < 6000 {
                tracing::info!("bvh trace: {text}");
            }
        }

        pub(super) fn look(&mut self, frame: u64) {
            if !on() {
                return;
            }
            let mut gone = Vec::new();
            for i in 0..self.asked.len() {
                let (then, at, structure, was) = self.asked[i];
                let now = value(at);
                if now != was {
                    self.sizes.insert(structure, (now, frame));
                    gone.push(i);
                    self.say(format!("frame {frame}: size of {structure:#x} at {at:#x} asked in {then}: {was:#x} -> {now:#x}"));
                } else if frame > then + 60 {
                    gone.push(i);
                    self.say(format!("frame {frame}: size of {structure:#x} at {at:#x} asked in {then}: still {was:#x}"));
                }
            }
            for i in gone.into_iter().rev() {
                self.asked.swap_remove(i);
            }
        }

        pub(super) fn dispatch(
            &mut self,
            frame: u64,
            list: &HostList,
            addresses: &[u64],
            written: &[u64],
            constants: &[u32],
            threads: Option<[u32; 3]>,
        ) {
            if !on() {
                return;
            }
            let _ = addresses;
            let list = std::ptr::from_ref(list) as usize & 0xFFFF_FFFF;
            if threads == Some([1, 1, 1])
                && let [lo, hi, mode, ..] = *constants
                && (1..=3).contains(&mode)
                && hi < 0x20
                && let Some(&at) = written.first()
                && crate::shadow::in_buffer(at, 1).is_some_and(|b| b.1 <= BACK)
            {
                let structure = u64::from(lo) | u64::from(hi) << 32;
                let was = value(at);
                self.say(format!("frame {frame} list {list:x}: asks mode {mode} of {structure:#x} to {at:#x}, there {was:#x}"));
                if mode == 1 {
                    self.asked.push((frame, at, structure, was));
                }
            } else if threads == Some([32, 1, 1])
                && let [from, to] = *written
                && [from, to].iter().all(|&a| a >= 1 << 32 && crate::shadow::in_buffer(a, 1).is_none())
            {
                let known = self.sizes.get(&from).copied();
                self.say(format!("frame {frame} list {list:x}: copies {from:#x} to {to:#x} constants {:x?}, its size was {known:x?}", &constants[..constants.len().min(4)]));
            }
        }
    }
}

/// `VICTORY_MEMORY_DUMP=<folder>`: when a file `go` appears there, the arenas
/// as the card holds them are copied out and written (`arena-<n>.bin`), with
/// `pages.txt` (title page, arena, offset) and the structures the walking
/// programs were given: to look at the structures offline.
#[cfg(feature = "diagnostics")]
mod dump {
    use super::*;

    #[derive(Default)]
    pub(super) struct Dump {
        walked: std::collections::BTreeSet<u64>,
        /// Views the builder was given to write outside buffers: the first
        /// and the last frame, how often.
        pub(super) built: std::collections::BTreeMap<u64, (u64, u64, u64)>,
        /// The frame it is written at, and the copies.
        due: Option<(u64, Vec<(ID3D12Resource, usize)>)>,
        done: bool,
    }

    impl Dump {
        pub(super) fn walked(&mut self, addresses: &[u64]) {
            if !self.done && self.walked.len() < 64 {
                self.walked.extend(addresses);
            }
        }
    }

    pub(super) fn folder() -> Option<&'static std::path::PathBuf> {
        static FOLDER: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
        FOLDER.get_or_init(|| std::env::var_os("VICTORY_MEMORY_DUMP").map(Into::into)).as_ref()
    }

    fn turn(buffer: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
        D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    // SAFETY: the same pointer, not counted; the barrier is
                    // used while the buffer lives.
                    pResource: unsafe { std::mem::transmute_copy(buffer) },
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: before,
                    StateAfter: after,
                }),
            },
        }
    }

    impl Memory {
        /// At a list's first use: the copies are recorded into it.
        pub(super) fn dump(&mut self, list: &HostList, _: &[u64]) {
            let Some(folder) = folder() else { return };
            if let Some((due, _)) = &self.dump.due {
                if self.frame < *due {
                    return;
                }
                let copies = self.dump.due.take().map(|d| d.1).unwrap_or_default();
                let mut text = String::new();
                for a in &self.dump.walked {
                    text += &format!("walked {a:#x}\n");
                }
                for (a, (first, last, n)) in &self.dump.built {
                    text += &format!("built {a:#x} {first} {last} {n}\n");
                }
                for (a, p) in &self.packed {
                    text += &format!("packed {a:#x} {} {}\n", p.len, p.frame);
                }
                text += &format!("frame {}\n", self.frame);
                for (page, held) in &self.pages {
                    if let Some(arena) = self.arenas.iter().position(|a| a.0 == held.copy) {
                        let at = held.at - self.arenas[arena].1;
                        text += &format!("{:#x} {arena} {at:#x}\n", page * PAGE);
                    } else {
                        text += &format!("{:#x} reserved:{} {:#x}\n", page * PAGE, held.copy, held.at);
                    }
                }
                let _ = std::fs::write(folder.join("pages.txt"), text);
                for (n, (_, data)) in copies.iter().enumerate() {
                    // SAFETY: a mapping of an arena's bytes; the copies ran
                    // frames ago.
                    let bytes = unsafe { std::slice::from_raw_parts(*data as *const u8, ARENA as usize) };
                    let _ = std::fs::write(folder.join(format!("arena-{n}.bin")), bytes);
                }
                tracing::info!(arenas = copies.len(), "title memory by address: the arenas are written out");
                return;
            }
            if self.dump.done || !folder.join("go").exists() {
                return;
            }
            self.dump.done = true;
            let Some(host) = host() else { return };
            let mut copies = Vec::new();
            for &(n, _) in &self.arenas {
                let buffer = self.copies[n].buffer();
                let Some((to, data)) = host.shared_buffer(ARENA) else { break };
                // SAFETY: an open list; live buffers of those sizes. The list
                // has not used the arena yet.
                unsafe {
                    list.list.ResourceBarrier(&[turn(buffer, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                    list.list.CopyBufferRegion(&to, 0, buffer, 0, ARENA);
                    list.list.ResourceBarrier(&[turn(buffer, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON)]);
                }
                list.keep(&to);
                copies.push((to, data as usize));
            }
            self.dump.due = Some((self.frame + 12, copies));
        }
    }
}

fn wc_subrange_no_back_enabled(
    wc_subrange: Option<&std::ffi::OsStr>,
    bvh_builder: Option<&std::ffi::OsStr>,
) -> bool {
    if bvh_builder.is_some_and(|v| v == "1") {
        return false;
    }
    wc_subrange.is_none_or(|v| v != "0")
}

/// Whether write-combined subranges in the 32-bit heap skip redundant arena
/// backing (`VICTORY_WC_SUBRANGE_NO_BACK=0` disables; automatically disabled
/// when `VICTORY_BVH_BUILDER=1`).
pub(crate) fn wc_subrange_no_back() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        wc_subrange_no_back_enabled(
            std::env::var_os("VICTORY_WC_SUBRANGE_NO_BACK").as_deref(),
            std::env::var_os("VICTORY_BVH_BUILDER").as_deref(),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wc_subrange_no_back_respects_opt_out_and_bvh_builder_invariant() {
        use std::ffi::OsStr;
        assert!(wc_subrange_no_back_enabled(None, None));
        assert!(wc_subrange_no_back_enabled(Some(OsStr::new("1")), None));
        assert!(!wc_subrange_no_back_enabled(Some(OsStr::new("0")), None));
        assert!(!wc_subrange_no_back_enabled(None, Some(OsStr::new("1"))));
        assert!(!wc_subrange_no_back_enabled(Some(OsStr::new("1")), Some(OsStr::new("1"))));
        assert!(wc_subrange_no_back_enabled(None, Some(OsStr::new("0"))));
    }

    #[test]
    fn a_piece_takes_what_changed() {
        let mut title = [7u8; PIECE];
        let mut ours = vec![0u8; PIECE];
        assert_eq!(merge(&title, &mut ours, true), PIECE / 4);
        assert_eq!(ours, title);
        assert_eq!(merge(&title, &mut ours, false), 0);
        // A dword of it.
        title[41] = 8;
        assert_eq!(merge(&title, &mut ours, false), 1);
        assert_eq!(ours, title);
    }

    #[test]
    fn a_packed_structure_is_known_by_its_header() {
        let header = |version: u32, nodes: u32| u64::from(version) | u64::from(nodes) << 32;
        assert_eq!(packed_len(header(0x8102_0006, 0x9a1a)), Some(0x9a1b * 64));
        // Unpacked, a top level, another version, no size, too big.
        assert_eq!(packed_len(header(0x8002_0006, 0x9a1a)), None);
        assert_eq!(packed_len(header(0x0000_0006, 5)), None);
        assert_eq!(packed_len(header(0x8102_0007, 5)), None);
        assert_eq!(packed_len(header(0x8102_0006, 0)), None);
        assert_eq!(packed_len(header(0x8102_0006, 1 << 21)), None);
    }

    #[test]
    fn one_arena_slot_bounds_alignment_and_chunk32_fallback() {
        use std::ffi::OsStr;
        assert!(one_arena_enabled_from(None));
        assert!(one_arena_enabled_from(Some(OsStr::new("1"))));
        assert!(!one_arena_enabled_from(Some(OsStr::new("0"))));

        // Strictly < 2 GiB (31 * 64 MiB = 1984 MiB).
        assert_eq!(ONE_ARENA_CHUNKS, 31);
        assert_eq!(ONE_ARENA_BYTES, 31 * (64 << 20));
        assert!(ONE_ARENA_BYTES < (1u64 << 31));

        // First chunk, first page.
        assert_eq!(one_arena_slot(0, 0), Some((0, 0)));
        // First chunk, second page: 64 KiB aligned.
        assert_eq!(one_arena_slot(0, 1), Some((0, PAGE as u32)));
        // Last valid chunk (index 30 = 31st chunk), last valid page (1023).
        let (chunk_off, page_off) = one_arena_slot(30, PAGES_PER_CHUNK - 1).expect("31st chunk fits");
        assert_eq!(chunk_off, 30 * ARENA);
        assert_eq!(u64::from(page_off), 30 * ARENA + (PAGES_PER_CHUNK as u64 - 1) * PAGE);
        assert_eq!(u64::from(page_off) % PAGE, 0);
        assert!(u64::from(page_off) + PAGE == ONE_ARENA_BYTES);
        assert!(u64::from(page_off) + PAGE < (1u64 << 31));

        // Chunk 32 (0-based index 31) transitions cleanly to fallback (None).
        assert_eq!(one_arena_slot(31, 0), None);
        // Out-of-bounds page within a chunk also returns None.
        assert_eq!(one_arena_slot(0, PAGES_PER_CHUNK), None);
    }

    #[test]
    fn cold_skip_backoff_and_opt_out() {
        use std::ffi::OsStr;
        assert!(cold_skip_enabled_from(None));
        assert!(cold_skip_enabled_from(Some(OsStr::new("1"))));
        assert!(!cold_skip_enabled_from(Some(OsStr::new("0"))));

        // Must be theirs, taken, and older than YOUNG.
        assert!(!is_cold_candidate(10, 10, true, 1));
        assert!(!is_cold_candidate(10 + YOUNG, 10, true, 1));
        assert!(!is_cold_candidate(10 + YOUNG + 1, 10, false, 1));
        assert!(!is_cold_candidate(10 + YOUNG + 1, 10, true, 0));
        assert!(is_cold_candidate(10 + YOUNG + 1, 10, true, 1));

        // Progressive backoff up to 16x (15 skipped visits between checks).
        assert_eq!(cold_backoff_skips(0), 0);
        assert_eq!(cold_backoff_skips(1), 1);
        assert_eq!(cold_backoff_skips(2), 3);
        assert_eq!(cold_backoff_skips(3), 7);
        assert_eq!(cold_backoff_skips(4), 15);
        assert_eq!(cold_backoff_skips(9), 15);
    }

    #[test]
    fn merge_runs_emits_only_changed_dword_ranges() {
        let mut title = vec![0u8; 32];
        let mut ours = vec![0u8; 32];
        title[4..8].copy_from_slice(&0x1122_3344u32.to_le_bytes());
        title[8..12].copy_from_slice(&0x5566_7788u32.to_le_bytes());
        title[24..28].copy_from_slice(&0x99AA_BBCCu32.to_le_bytes());

        let mut runs = Vec::new();
        let changed = merge_runs(&title, &mut ours, false, 0x10000, &mut runs);
        assert_eq!(changed, 3);
        assert_eq!(ours, title);
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].0, 0x10004);
        assert_eq!(runs[0].1.len(), 8);
        assert_eq!(runs[1].0, 0x10018);
        assert_eq!(runs[1].1.len(), 4);
    }

    #[test]
    fn memory_ready_fast_opt_out_and_heap_cache() {
        use std::ffi::OsStr;
        assert!(memory_ready_fast_enabled_from(None));
        assert!(memory_ready_fast_enabled_from(Some(OsStr::new("1"))));
        assert!(!memory_ready_fast_enabled_from(Some(OsStr::new("0"))));

        let slots: [HeapCacheSlot; 4] = [const { HeapCacheSlot::empty() }; 4];
        assert_eq!(heap_cache_get_in(&slots, 0), None);
        assert_eq!(heap_cache_get_in(&slots, 0x1000), None);

        heap_cache_put_in(&slots, 0x1000, 42, 7);
        assert_eq!(heap_cache_get_in(&slots, 0x1000), Some((42, 7)));
        assert_eq!(heap_cache_get_in(&slots, 0x2000), None);

        // Updating `made` in place preserves slot and base.
        heap_cache_put_in(&slots, 0x1000, 42, 12);
        assert_eq!(heap_cache_get_in(&slots, 0x1000), Some((42, 12)));

        // Second distinct heap occupies the next slot.
        heap_cache_put_in(&slots, 0x2000, 99, 12);
        assert_eq!(heap_cache_get_in(&slots, 0x2000), Some((99, 12)));
        assert_eq!(heap_cache_get_in(&slots, 0x1000), Some((42, 12)));
    }
}
