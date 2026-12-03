//! Host memory for the textures the title fills, and for their staging
//! buffers, cut from blocks made once.
//!
//! Each such texture had an allocation of its own and its staging buffer
//! another. On an RX 7900 XTX an allocation takes about 310 microseconds
//! whatever its size, on one thread (`texture::allocation_costs`), and a
//! texture cut from a block 6: the pass that makes the textures shaders
//! pick by index (`draw.rs` `heap_textures`) got through 350-500 of the
//! 24,000 queued when the world loads in each of its 250 ms turns, some
//! forty seconds of a world without its textures.
//! `VICTORY_TEXTURE_POOL=0` makes every one an allocation of its own again.
//!
//! A piece given back is used again only two seconds later (nothing the card
//! was told before that is still running: Windows resets a card that takes
//! that long over one submission), and by then no list names it (the owners' rule, as for allocations of their own): a
//! texture's piece comes back when the last reference to the host texture
//! goes (an object of ours the texture holds says so), a staging buffer's
//! when the last list that recorded its copy is reset.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// Default bytes of a block (32 MiB); configurable via `VICTORY_POOL_BLOCK_MB`
/// (clamped to `16..=64`). Pieces of more than half of one are not pooled (with
/// blocks made ahead, [`ahead`]: of more than one) and fall back to a
/// committed allocation of their own.
const DEFAULT_BLOCK_MB: u64 = 32;

/// Maximum texture size (256 KiB) routed to the segregated small-texture pool.
const SMALL_TEX_MAX: u64 = 256 << 10;
/// Block size (4 MiB) for the segregated small-texture pool.
const SMALL_BLOCK_BYTES: u64 = 4 << 20;

/// `VICTORY_POOL_SEGREG`: segregate textures `<= 256 KiB` into 4 MiB blocks
/// (enabled by default; `0` disables).
fn segreg_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_SEGREG").is_none_or(|v| v != "0"))
}

fn block_bytes() -> u64 {
    static BYTES: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *BYTES.get_or_init(|| {
        let mb = std::env::var("VICTORY_POOL_BLOCK_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_BLOCK_MB)
            .clamp(16, 64);
        mb << 20
    })
}
/// Blocks with nothing in them that are kept.
const SPARE: usize = 2;
/// The same while the card has room ([`room`]): 4 GiB of them.
const SPARE_KEPT: usize = 64;
/// The same of blocks of staging buffers, which are the PC's memory: run
/// crash-1 held 5.2 GB of them.
const STAGING_KEPT: usize = 8;
/// How many are kept now.
static SPARES: AtomicUsize = AtomicUsize::new(SPARE);
/// Cached VRAM pressure state (above ~85 % of effective budget or capped).
static VRAM_PRESSURE: AtomicBool = AtomicBool::new(false);

/// Hysteresis slack for `VICTORY_POOL_TRIM`: keep up to 256 MiB of aggregate
/// free space in normal operation, tightened to 64 MiB under VRAM pressure.
const POOL_TRIM_SLACK_NORMAL: u64 = 256 << 20;
const POOL_TRIM_SLACK_PRESSURE: u64 = 64 << 20;

/// `VICTORY_POOL_TRIM`: release 100% empty pool blocks whenever aggregate free
/// space exceeds the hysteresis slack (256 MiB normal, 64 MiB under VRAM
/// pressure; enabled by default, `0` disables).
pub(crate) fn trim_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_TRIM").is_none_or(|v| v != "0"))
}

fn trim_slack_bytes(vram_pressure: bool) -> u64 {
    if vram_pressure { POOL_TRIM_SLACK_PRESSURE } else { POOL_TRIM_SLACK_NORMAL }
}

fn is_vram_pressure(memory: Option<[u64; 4]>) -> bool {
    match memory {
        Some([budget, used, ..]) => {
            let effective = crate::residency::vram_effective_budget(budget);
            effective > 0 && u128::from(used) * 100 >= u128::from(effective) * 85
        }
        None => false,
    }
}

/// `VICTORY_POOL_RECLAIM`: sweep empty 64 MiB texture blocks as soon as VRAM
/// reaches 85 % of budget (even without `VICTORY_RESIDENCY=1`; `0`: as before;
/// on by default).
pub(crate) fn reclaim_on() -> bool {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_POOL_RECLAIM") {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_RECLAIM").is_none_or(|v| v != "0"))
}

/// Sets how many empty blocks stay, by the card's memory (budget and use):
/// [`SPARE_KEPT`] below 85 % ([`crate::host::keep_freed`]), else [`SPARE`].
/// Asked once a second.
pub(crate) fn room(memory: Option<[u64; 4]>) {
    let vram_capped = crate::residency::vram_capped(memory);
    let vram_pressure = vram_capped || is_vram_pressure(memory);
    VRAM_PRESSURE.store(vram_pressure, Ordering::Relaxed);
    if !crate::residency::on() {
        let limit = if vram_capped {
            0
        } else {
            spares(memory, crate::host::keep_freed())
        };
        SPARES.store(limit, Ordering::Relaxed);
        if vram_capped || trim_on() || (reclaim_on() && limit < SPARE_KEPT) {
            let tick = now();
            if let Ok(mut pool) = TEXTURES.try_lock() {
                pool.reclaim(tick, limit, true);
            }
            if let Ok(mut pool) = TEXTURES_SMALL.try_lock() {
                pool.reclaim(tick, limit, true);
            }
        }
        if crate::residency::trim_idle_on()
            && let Ok(mut pool) = STAGING.try_lock()
        {
            pool.reclaim(now(), limit.min(1), true);
        }
        return;
    }
    // (`VICTORY_RESIDENCY=1`, codec-d/cool_fox c64fc9b4/e94d277a: fewer
    // spares while the system is short of memory, and idle blocks let go now,
    // not at the pool's next allocation.)
    let pressure = crate::residency::pressured();
    let limit = if vram_capped {
        0
    } else {
        spares(memory, crate::host::keep_freed() && !pressure)
    };
    SPARES.store(limit, Ordering::Relaxed);
    let tick = now();
    if let Ok(mut pool) = TEXTURES.try_lock() {
        pool.reclaim(tick, limit, true);
    }
    if let Ok(mut pool) = TEXTURES_SMALL.try_lock() {
        pool.reclaim(tick, limit, true);
    }
    if let Ok(mut pool) = STAGING.try_lock() {
        let staging_limit = if crate::residency::critical_commit() {
            0
        } else if pressure || vram_capped {
            1
        } else {
            limit
        };
        pool.reclaim(tick, staging_limit, true);
    }
}

/// Reclaims idle texture staging pool blocks (`STAGING`), keeping `0` spares
/// when `aggressive` (commit valve) or `1` spare otherwise.
pub(crate) fn trim_idle_staging(aggressive: bool) {
    if let Ok(mut pool) = STAGING.try_lock() {
        pool.reclaim(now(), usize::from(!aggressive), true);
    }
}

fn spares(memory: Option<[u64; 4]>, keep: bool) -> usize {
    match memory {
        Some([budget, used, ..]) => {
            let effective = crate::residency::vram_effective_budget(budget);
            if keep && u128::from(used) * 100 < u128::from(effective) * 85 {
                SPARE_KEPT
            } else {
                SPARE
            }
        }
        _ => SPARE,
    }
}

/// Milliseconds until a piece given back is used again. (It was three
/// frames, a tenth of a second while the title shows a loading screen at 30
/// a second, with up to 18 submissions in the air.)
const REST: u64 = 2500;

fn now() -> u64 {
    crate::host::now_ms()
}

pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_POOL").is_none_or(|v| v != "0"))
}

/// `VICTORY_POOL_REUSE_CAPPED`: allow reusing free ranges in already-allocated
/// `TEXTURES` / `TEXTURES_SMALL` blocks while `vram_capped` is active, without
/// allocating new D3D12 heaps (enabled by default; `0` disables).
pub(crate) fn reuse_capped_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_REUSE_CAPPED").is_none_or(|v| v != "0"))
}

fn best_fit_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_BEST_FIT").is_some_and(|v| v == "1"))
}

/// How many blocks of textures are made ahead, so that one has been there
/// for a while when its first piece is taken (`VICTORY_RIPE_BLOCKS`, 12;
/// 0: none, and new blocks are used at once, as before).
///
/// A page fault of lists already on the card, in a texture made the same
/// tenth of a second as the first piece of a block made for it, lost the
/// device in runs n08 and n11 (2026-11-25): the title gives a slot that
/// those lists read by index a new texture. Why the card does not have the
/// new block's addresses yet is not known (n11 waited for `MakeResident`;
/// `indirect::tests::new_blocks_under_readers` never loses it). A block that
/// every submission begun before its making has left behind ([`Ripe`]) has
/// no such lists: pieces are cut from those first.
fn ahead() -> usize {
    static AHEAD: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *AHEAD.get_or_init(|| std::env::var("VICTORY_RIPE_BLOCKS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(12))
}

/// Submissions begun and finished ([`crate::host::submissions`]), and how
/// many blocks to make ahead (0: every block is ripe at once).
#[derive(Clone, Copy)]
struct Ripe {
    started: u64,
    finished: u64,
    ahead: usize,
}

impl Ripe {
    const ALL: Ripe = Ripe { started: 0, finished: 0, ahead: 0 };

    fn now() -> Ripe {
        let (started, finished) = crate::host::submissions();
        // Not more than are kept ([`room`]): they would go and be made again.
        Ripe { started, finished, ahead: ahead().min(SPARES.load(Ordering::Relaxed)) }
    }

    fn is<B>(self, block: &Block<B>) -> bool {
        self.ahead == 0 || block.made <= self.finished
    }
}

/// Pieces cut from blocks that were not ripe, for want of a ripe one.
static UNRIPE: AtomicU64 = AtomicU64::new(0);

/// The free ranges of a block: start and length, never two that touch.
struct Ranges(BTreeMap<u64, u64>);

impl Ranges {
    fn new(size: u64) -> Ranges {
        Ranges(BTreeMap::from([(0, size)]))
    }

    /// The first free hole that fits `len` bytes at a multiple of `align` (first-fit).
    fn first_fit(&self, len: u64, align: u64) -> Option<(u64, u64, u64)> {
        for (&start, &size) in &self.0 {
            let at = start.next_multiple_of(align);
            if at.checked_add(len).is_some_and(|end| end <= start + size) {
                return Some((start, size, at));
            }
        }
        None
    }

    /// The smallest free hole that fits `len` bytes at a multiple of `align`
    /// (best-fit, stopping immediately on an exact match).
    fn best_fit(&self, len: u64, align: u64) -> Option<(u64, u64, u64)> {
        let mut best: Option<(u64, u64, u64)> = None;
        for (&start, &size) in &self.0 {
            let at = start.next_multiple_of(align);
            if at.checked_add(len).is_some_and(|end| end <= start + size) {
                if size == len {
                    return Some((start, size, at));
                }
                if best.is_none_or(|(_, best_size, _)| size < best_size) {
                    best = Some((start, size, at));
                }
            }
        }
        best
    }

    fn take_at(&mut self, start: u64, size: u64, at: u64, len: u64) -> u64 {
        self.0.remove(&start);
        if at > start {
            self.0.insert(start, at - start);
        }
        if at + len < start + size {
            self.0.insert(at + len, start + size - at - len);
        }
        at
    }

    /// Place for `len` bytes at a multiple of `align` (first-fit by default,
    /// or best-fit when `VICTORY_POOL_BEST_FIT=1`).
    fn take(&mut self, len: u64, align: u64) -> Option<u64> {
        let (start, size, at) = if best_fit_on() {
            self.best_fit(len, align)?
        } else {
            self.first_fit(len, align)?
        };
        Some(self.take_at(start, size, at, len))
    }

    fn give(&mut self, mut start: u64, mut len: u64) {
        if let Some((&before, &size)) = self.0.range(..start).next_back()
            && before + size == start
        {
            self.0.remove(&before);
            (start, len) = (before, len + size);
        }
        if let Some(size) = self.0.remove(&(start + len)) {
            len += size;
        }
        self.0.insert(start, len);
    }

    fn whole(&self, size: u64) -> bool {
        self.0.get(&0) == Some(&size)
    }

    fn free_bytes(&self) -> u64 {
        self.0.values().copied().sum()
    }
}

/// A part of a block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Piece {
    block: usize,
    start: u64,
    len: u64,
}

struct Block<B> {
    memory: B,
    free: Ranges,
    /// The end of the highest piece ever taken: above it the memory is as
    /// it was made (zeros).
    used_to: u64,
    /// The newest submission begun when it was made ([`Ripe`]).
    made: u64,
    /// When that was (ms).
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    since: u64,
}

struct Pool<B> {
    /// `None`: a block let go, its place to be used again.
    blocks: Vec<Option<Block<B>>>,
    /// Pieces given back, and when each may be used again.
    resting: VecDeque<(u64, Piece)>,
    /// The empty blocks it was last told to keep, and the most it keeps.
    spare: usize,
    most: usize,
    /// No new block is asked for before this time after one was refused
    /// ([`Pool::grow`]).
    retry_growth_at: u64,
    /// Optional fixed block size overriding [`block_bytes`].
    block_size_override: Option<u64>,
}

impl<B: Clone> Pool<B> {
    const fn new(most: usize) -> Pool<B> {
        Pool {
            blocks: Vec::new(),
            resting: VecDeque::new(),
            spare: 0,
            most,
            retry_growth_at: 0,
            block_size_override: None,
        }
    }

    const fn new_with_block(most: usize, block_size: u64) -> Pool<B> {
        Pool {
            blocks: Vec::new(),
            resting: VecDeque::new(),
            spare: 0,
            most,
            retry_growth_at: 0,
            block_size_override: Some(block_size),
        }
    }

    fn block_size(&self) -> u64 {
        self.block_size_override.unwrap_or_else(block_bytes)
    }

    fn vram_bytes(&self) -> (u64, u64) {
        let block_sz = self.block_size();
        let mut total = 0u64;
        let mut free = 0u64;
        for block in self.blocks.iter().flatten() {
            total += block_sz;
            free += block.free.free_bytes();
        }
        (total, free)
    }

    fn best_fit_pick(&self, len: u64, align: u64, ripe: Ripe) -> Option<(usize, u64, u64, u64)> {
        // Best-fit across ripe blocks (never counting resting pieces, which
        // remain outside `block.free` until `REST` elapses), stopping on exact
        // match so existing VRAM holes are filled before growing or spilling.
        let mut best: Option<(usize, u64, u64, u64, u64)> = None;
        for (i, block) in self.blocks.iter().enumerate() {
            if let Some(block) = block
                && ripe.is(block)
                && let Some((start, size, at)) = block.free.best_fit(len, align)
            {
                let block_free = block.free.free_bytes();
                if size == len {
                    best = Some((i, start, size, at, block_free));
                    break;
                }
                if best.is_none_or(|(_, _, best_size, _, best_block_free)| {
                    size < best_size || (size == best_size && block_free < best_block_free)
                }) {
                    best = Some((i, start, size, at, block_free));
                }
            }
        }
        best.map(|(i, start, size, at, _)| (i, start, size, at))
    }

    /// A piece of `len` bytes and the memory it lies in, and whether that
    /// part was ever used before; `make` makes a block when none has room.
    fn take(&mut self, len: u64, align: u64, now: u64, make: impl FnMut() -> Option<B>) -> Option<(Piece, B, bool)> {
        self.take_ripe(len, align, now, Ripe::ALL, make)
    }

    /// The same from a block that is ripe, if one has room; `make` makes one
    /// ahead too, when few are empty.
    fn take_ripe(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        ripe: Ripe,
        make: impl FnMut() -> Option<B>,
    ) -> Option<(Piece, B, bool)> {
        self.take_ripe_with_grow(len, align, now, ripe, true, make)
    }

    /// [`Pool::take_ripe`], optionally forbidding new block creation and
    /// `RIPE_BLOCKS` pre-allocation when `allow_grow` is `false`.
    fn take_ripe_with_grow(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        ripe: Ripe,
        allow_grow: bool,
        mut make: impl FnMut() -> Option<B>,
    ) -> Option<(Piece, B, bool)> {
        // With blocks made ahead, what would be an allocation of its own (and
        // new when the card first reads it) lies in one of those too.
        let block_size = self.block_size();
        if len == 0 || len > if ripe.ahead > 0 { block_size } else { block_size / 2 } {
            return None;
        }
        self.rested(now);
        let mut found = if best_fit_on() {
            self.best_fit_pick(len, align, ripe).map(|(i, start, size, at)| {
                let at = self.blocks[i].as_mut().unwrap().free.take_at(start, size, at, len);
                (i, at)
            })
        } else {
            self.blocks.iter_mut().enumerate().find_map(|(i, block)| {
                let block = block.as_mut()?;
                if !ripe.is(block) {
                    return None;
                }
                Some((i, block.free.take(len, align)?))
            })
        };
        if found.is_none() && ripe.ahead > 0 {
            // The one that has been there the longest.
            let mut unripe: Vec<(u64, usize)> =
                self.blocks.iter().enumerate().filter_map(|(i, b)| Some((b.as_ref()?.made, i))).collect();
            unripe.sort_unstable();
            found = unripe.into_iter().find_map(|(_, i)| Some((i, self.blocks[i].as_mut()?.free.take(len, align)?)));
        }
        let (i, start) = match found {
            Some(found) => found,
            None => {
                if !allow_grow {
                    return None;
                }
                let memory = self.grow(now, &mut make)?;
                let i = self.add(memory, ripe.started);
                (i, self.blocks[i].as_mut()?.free.take(len, align)?)
            }
        };
        if ripe.ahead > 0 {
            if !ripe.is(self.blocks[i].as_ref()?) {
                let n = UNRIPE.fetch_add(1, Ordering::Relaxed) + 1;
                if n.is_power_of_two() {
                    tracing::info!("textures cut from blocks made while lists ran that still run: {n}");
                }
            }
            if allow_grow {
                let empty = self.blocks.iter().flatten().filter(|b| b.free.whole(block_size)).count();
                if empty < ripe.ahead
                    && let Some(memory) = self.grow(now, &mut make)
                {
                    self.add(memory, ripe.started);
                }
            }
        }
        let block = self.blocks[i].as_mut()?;
        let again = start < block.used_to;
        block.used_to = block.used_to.max(start + len);
        Some((Piece { block: i, start, len }, block.memory.clone(), again))
    }

    /// A new block from `make`, unless one was refused less than 500 ms ago
    /// (codec-d/cool_fox 08e4574d: a refused 64 MiB block is not asked for
    /// again for each small texture; the blocks there are still used).
    fn grow(&mut self, now: u64, make: &mut impl FnMut() -> Option<B>) -> Option<B> {
        if now < self.retry_growth_at {
            return None;
        }
        let block = make();
        if block.is_none() {
            self.retry_growth_at = now.saturating_add(500);
        }
        block
    }

    fn add(&mut self, memory: B, made: u64) -> usize {
        let i = match self.blocks.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                self.blocks.push(None);
                self.blocks.len() - 1
            }
        };
        self.blocks[i] = Some(Block { memory, free: Ranges::new(self.block_size()), used_to: 0, made, since: crate::host::now_ms() });
        i
    }

    fn give(&mut self, piece: Piece, now: u64) {
        self.resting.push_back((now + REST, piece));
    }

    /// Makes the pieces that rested long enough free, and lets go of empty
    /// blocks past [`SPARE`].
    fn rested(&mut self, now: u64) {
        self.reclaim(now, SPARES.load(Ordering::Relaxed), false);
    }

    /// [`Pool::rested`] with at most `limit` empty blocks kept; `sweep`: the
    /// empty blocks are looked at even if no piece came back.
    fn reclaim(&mut self, now: u64, limit: usize, sweep: bool) {
        let block_size = self.block_size();
        let mut any = false;
        while let Some(&(ready, piece)) = self.resting.front()
            && ready <= now
        {
            self.resting.pop_front();
            if let Some(block) = self.blocks[piece.block].as_mut() {
                block.free.give(piece.start, piece.len);
                any |= block.free.whole(block_size);
            }
        }
        // (Without a piece given back too, once there is less room.)
        let most = limit.min(self.most);
        if sweep || any || most < self.spare {
            self.spare = most;
            let mut spare = 0;
            for block in &mut self.blocks {
                if block.as_ref().is_some_and(|b| b.free.whole(block_size)) {
                    spare += 1;
                    if spare > most {
                        *block = None;
                    }
                }
            }
        }
        if trim_on() && (sweep || any) {
            self.trim_empty_blocks(block_size, trim_slack_bytes(VRAM_PRESSURE.load(Ordering::Relaxed)));
        }
    }

    /// Releases 100% empty (and already rested/fence-safe) blocks while the
    /// pool's aggregate free space exceeds `slack_bytes`. Never drops a block
    /// that still has live or resting allocations.
    fn trim_empty_blocks(&mut self, block_size: u64, slack_bytes: u64) -> usize {
        let mut total_free: u64 = self.blocks.iter().flatten().map(|b| b.free.free_bytes()).sum();
        let mut dropped = 0;
        for block in &mut self.blocks {
            if total_free <= slack_bytes {
                break;
            }
            if block.as_ref().is_some_and(|b| b.free.whole(block_size)) {
                *block = None;
                total_free = total_free.saturating_sub(block_size);
                dropped += 1;
            }
        }
        dropped
    }

    fn blocks(&self) -> usize {
        self.blocks.iter().flatten().count()
    }
}

/// A mapped upload buffer's memory.
#[derive(Clone)]
struct Upload(ID3D12Resource, *mut u8);
// SAFETY: the mapping is written by the owners of its pieces, each its own.
unsafe impl Send for Upload {}

static TEXTURES: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::new(SPARE_KEPT));
static TEXTURES_SMALL: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::new_with_block(SPARE_KEPT, SMALL_BLOCK_BYTES));
static STAGING: Mutex<Pool<Upload>> = Mutex::new(Pool::new(STAGING_KEPT));

fn lock<T>(m: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Bytes of the pieces textures hold now.
static HELD: AtomicU64 = AtomicU64::new(0);

/// Bytes of the texture blocks no texture holds: the card's memory in use
/// by us that new textures take first.
pub(crate) fn texture_room() -> u64 {
    let total = lock(&TEXTURES).blocks() as u64 * block_bytes()
        + lock(&TEXTURES_SMALL).blocks() as u64 * SMALL_BLOCK_BYTES;
    total.saturating_sub(HELD.load(Ordering::Relaxed))
}

/// For the memory line: blocks of textures and of staging buffers, in MiB.
pub(crate) fn memory() -> [u64; 2] {
    let mb = block_bytes() >> 20;
    let tex_mb = lock(&TEXTURES).blocks() as u64 * mb
        + lock(&TEXTURES_SMALL).blocks() as u64 * (SMALL_BLOCK_BYTES >> 20);
    [tex_mb, lock(&STAGING).blocks() as u64 * mb]
}

/// Part of a block of mapped upload memory, back in the pool when dropped.
pub(crate) struct StagingPiece(Piece);

impl Drop for StagingPiece {
    fn drop(&mut self) {
        lock(&STAGING).give(self.0, now());
    }
}

/// `bytes` of upload memory, all zeros: the buffer it lies in, where in
/// that buffer, and its mapping. `None`: not pooled.
pub(crate) fn staging(host: &crate::host::Host, bytes: u64) -> Option<(StagingPiece, ID3D12Resource, u64, *mut u8)> {
    if !on() {
        return None;
    }
    // Copies from a buffer begin at multiples of 512.
    let bytes = bytes.next_multiple_of(512);
    let (piece, memory, again) = lock(&STAGING).take(bytes, 512, now(), || {
        // (`VICTORY_RESIDENCY=1`: no new block for a texture picked by index
        // while commit is short; those a draw samples now still get one.)
        let speculative = crate::texture::PICKING.get().is_some() && !crate::texture::BAKING.get();
        if speculative && !crate::residency::allow_staging_growth(false) {
            return None;
        }
        let (buffer, data) = host.upload_buffer(block_bytes())?;
        crate::host::name(&buffer, || "staging of textures (a block)".into());
        Some(Upload(buffer, data))
    })?;
    let owned = StagingPiece(piece);
    // SAFETY: the piece lies in the block's mapping.
    let data = unsafe { memory.1.add(piece.start as usize) };
    if again {
        // What is not detiled into it (an unmapped texture) uploads zeros,
        // as from a buffer of its own.
        // SAFETY: the piece is ours alone.
        unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
    }
    Some((owned, memory.0, piece.start, data))
}

/// An object the host texture holds and releases when it goes: its piece
/// is free then.
#[repr(C)]
struct Reclaim {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    piece: Piece,
    small: bool,
}

struct Methods([*const (); 3]);
// SAFETY: function addresses only.
unsafe impl Sync for Methods {}

static RECLAIM: Methods = Methods([query as *const (), add_ref as *const (), release as *const ()]);

unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    const E_NOINTERFACE: HRESULT = HRESULT(0x8000_4002_u32 as i32);
    // SAFETY: COM's arguments.
    unsafe {
        if out.is_null() {
            return HRESULT(0x8000_4003_u32 as i32);
        }
        if iid.as_ref().is_some_and(|iid| *iid == IUnknown::IID) {
            add_ref(this);
            *out = this;
            return HRESULT(0);
        }
        *out = std::ptr::null_mut();
    }
    E_NOINTERFACE
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: one of ours, alive while a reference to it is.
    unsafe { (*this.cast::<Reclaim>()).references.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: as above; the last reference frees the box it was made as.
    unsafe {
        let left = (*this.cast::<Reclaim>()).references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            let gone = Box::from_raw(this.cast::<Reclaim>());
            HELD.fetch_sub(gone.piece.len, Ordering::Relaxed);
            if gone.small {
                lock(&TEXTURES_SMALL).give(gone.piece, now());
            } else {
                lock(&TEXTURES).give(gone.piece, now());
            }
        }
        left
    }
}

/// Whether textures of 64 KiB and less are placed at multiples of 4 KiB in
/// their block, where the host allows it (`VICTORY_POOL_SMALL=1`; otherwise
/// at multiples of 64 KiB, as every other texture).
///
/// The two device losses of the night of 2026-11-25 with the pool in the
/// report (runs steps-ab2 and start-3) faulted in the same kind of texture:
/// 256x256, block-compressed, 7 levels, placed at a 4 KiB multiple that is no
/// 64 KiB one (offsets 0x406000 and 0x3fe6000 of their blocks), never used
/// before, read by the card the moment its slot was made; the descriptor's
/// base of both lies 0xa000 into the piece, on a 64 KiB multiple, and its
/// first level of 32 KiB from there ends 0x2000 past the piece. Why the card
/// faulted there is not proven; textures at 64 KiB multiples have none of
/// that, for some memory (at most 60 KiB a small texture).
fn small_placement() -> bool {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_POOL_SMALL") {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_SMALL").is_some_and(|v| v != "0"))
}

/// Diagnostics: whether the card reads a pooled texture inside the piece it
/// was placed in. A block's address is taken as the lowest of its textures'
/// descriptor bases less their pieces' starts (a texture's first level may
/// lie past its piece's start, never before it); a texture whose first level
/// the card would read from past its piece's end is said loudly.
#[cfg(feature = "diagnostics")]
fn where_the_card_reads(heap: &ID3D12Heap, texture: &ID3D12Resource, piece: Piece) {
    static BLOCKS: Mutex<Vec<(usize, u64)>> = Mutex::new(Vec::new());
    static SAID: AtomicU64 = AtomicU64::new(0);
    let Some(base) = crate::book::address(texture) else { return };
    let Some(seen) = base.checked_sub(piece.start) else { return };
    let raw = heap.as_raw() as usize;
    let block = {
        let mut blocks = BLOCKS.lock().unwrap_or_else(|e| e.into_inner());
        match blocks.iter_mut().find(|b| b.0 == raw) {
            Some(b) => {
                b.1 = b.1.min(seen);
                b.1
            }
            None => {
                if blocks.len() >= 4096 {
                    blocks.remove(0);
                }
                blocks.push((raw, seen));
                seen
            }
        }
    };
    let into = base - block - piece.start;
    // SAFETY: a live texture.
    let desc = unsafe { texture.GetDesc() };
    // The first level's bytes, as a copy would have them.
    let mut level = 0u64;
    if let Some(host) = crate::host::made_host() {
        // SAFETY: plain query of a valid description.
        unsafe { host.device.GetCopyableFootprints(&desc, 0, 1, 0, None, None, None, Some(&raw mut level)) };
    }
    if into + level > piece.len {
        let n = SAID.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 50 || n.is_power_of_two() {
            // (Debug only: it assumes a texture's address is its block's
            // start and its piece's offset, which this driver does not
            // keep: 56 false alarms in run pool-1.)
            tracing::debug!(
                times = n,
                base = format_args!("{base:#x}"),
                piece_start = format_args!("{:#x}", piece.start),
                piece_len = format_args!("{:#x}", piece.len),
                into = format_args!("{into:#x}"),
                first_level_bytes = format_args!("{level:#x}"),
                width = desc.Width,
                height = desc.Height,
                levels = desc.MipLevels,
                format = desc.Format.0,
                "POOL: the card reads a pooled texture's first level past the end of the piece it was placed in"
            );
        }
    }
    // Every placement offset and where the first level lies, a few of them.
    static SHOWN: AtomicU64 = AtomicU64::new(0);
    if into > 0 && SHOWN.fetch_add(1, Ordering::Relaxed) < 40 {
        tracing::info!(
            into = format_args!("{into:#x}"),
            piece_start = format_args!("{:#x}", piece.start),
            piece_len = format_args!("{:#x}", piece.len),
            width = desc.Width,
            height = desc.Height,
            levels = desc.MipLevels,
            format = desc.Format.0,
            alignment = desc.Alignment,
            "pool: a texture's first level lies past its piece's start"
        );
    }
}

/// Textures made in the last second ([`fresh`]), and when.
static RECENT: Mutex<VecDeque<(usize, u64)>> = Mutex::new(VecDeque::new());

/// Whether `texture` was made in a block in the last second.
pub(crate) fn fresh(texture: &ID3D12Resource) -> bool {
    let raw = texture.as_raw() as usize;
    let since = now().saturating_sub(1000);
    RECENT.lock().unwrap_or_else(|e| e.into_inner()).iter().rev().take_while(|r| r.1 >= since).any(|r| r.0 == raw)
}

fn made_now(texture: &ID3D12Resource) {
    let now = now();
    let raw = texture.as_raw() as usize;
    {
        let mut recent = RECENT.lock().unwrap_or_else(|e| e.into_inner());
        while recent.front().is_some_and(|r| r.1 + 1000 < now) {
            recent.pop_front();
        }
        recent.push_back((raw, now));
    }
    let begun = crate::host::submissions().0;
    NEWEST_BEGUN.fetch_max(begun, Ordering::Relaxed);
    let mut unseen = UNSEEN.lock().unwrap_or_else(|e| e.into_inner());
    let finished = crate::host::submissions().1;
    // Those every submission begun before them has left behind are no
    // one's concern any more (and a raw pointer may come again).
    unseen.retain(|_, b| *b > finished);
    unseen.insert(raw, begun);
}

/// Pooled textures made while submissions begun before them may still run:
/// the submissions begun when each was made.
static UNSEEN: std::sync::LazyLock<Mutex<std::collections::HashMap<usize, u64>>> = std::sync::LazyLock::new(Default::default);
/// The newest of those numbers (nothing to look up once it has finished).
static NEWEST_BEGUN: AtomicU64 = AtomicU64::new(0);

/// Whether a texture was made in a block while a submission begun before
/// it may still run ([`begun_before`]).
pub(crate) fn any_unseen() -> bool {
    NEWEST_BEGUN.load(Ordering::Relaxed) > crate::host::submissions().1
}

/// The submissions begun when `texture` was made in a block, if one of
/// those may still be on the card: lists already sent then must not find it
/// in a slot they read by index ([`crate::descriptor::host::show_new_later`]).
/// Every device loss with the pool in the report (runs n08, n11, n15,
/// steps-ab2, start-3 and the user's play-1125-2107) was a page fault at the
/// first byte of a texture made that very millisecond, its title slot
/// changed "at once" while lists sent before it read that slot by index.
pub(crate) fn begun_before(texture: &ID3D12Resource) -> Option<u64> {
    if !any_unseen() {
        return None;
    }
    let finished = crate::host::submissions().1;
    let raw = texture.as_raw() as usize;
    let unseen = UNSEEN.lock().unwrap_or_else(|e| e.into_inner());
    unseen.get(&raw).copied().filter(|&begun| begun > finished)
}

/// Makes `texture` give `piece` back when the last reference to it goes.
fn give_back_with(texture: &ID3D12Resource, piece: Piece, small: bool) {
    const KEY: GUID = GUID::from_u128(0x6f0e2f0c_5a59_4b1e_9a3f_7f4d2c9be713);
    let made = Box::into_raw(Box::new(Reclaim { methods: &RECLAIM.0, references: AtomicU32::new(1), piece, small }));
    // SAFETY: a COM object of ours with one reference, which this takes and
    // drops at the end; the texture takes its own.
    unsafe {
        let object = IUnknown::from_raw(made.cast());
        if texture.SetPrivateDataInterface(&KEY, &object).is_err() {
            // Never given back: the piece stays taken, nothing is reused
            // under a texture that may be alive.
            std::mem::forget(object);
        }
    }
}

/// A texture of `desc` (no target, depth or unordered access) in a block;
/// `None`: not pooled, or the host refused.
///
/// # Safety
/// `desc` is a valid description.
pub(crate) unsafe fn texture(
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> Option<ID3D12Resource> {
    // SAFETY: forwarded to [`texture_with_grow`].
    unsafe { texture_with_grow(device, desc, state, true) }
}

/// Like [`texture`], but when `allow_grow` is `false` only allocates from free
/// ranges of already-existing blocks (never creating a new D3D12 heap or
/// pre-allocating `RIPE_BLOCKS`).
///
/// # Safety
/// `desc` is a valid description.
pub(crate) unsafe fn texture_with_grow(
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
    allow_grow: bool,
) -> Option<ID3D12Resource> {
    if !on() {
        return None;
    }
    // Small textures lie at multiples of 4 KiB where the host allows it
    // (the top mip is 64 KiB at most) and [`small_placement`] says so: 64 KiB
    // each otherwise.
    // SAFETY: the caller's description.
    let mut d = unsafe { *desc };
    d.Alignment = if small_placement() { u64::from(D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT) } else { 0 };
    // SAFETY: plain queries.
    let mut info = unsafe { device.GetResourceAllocationInfo(0, &[d]) };
    if info.SizeInBytes == u64::MAX || info.Alignment != d.Alignment {
        d.Alignment = 0;
        info = unsafe { device.GetResourceAllocationInfo(0, &[d]) };
    }
    if info.SizeInBytes == u64::MAX {
        return None;
    }
    let small = segreg_on() && info.SizeInBytes <= SMALL_TEX_MAX;
    let pool = if small { &TEXTURES_SMALL } else { &TEXTURES };
    let blk_bytes = if small { SMALL_BLOCK_BYTES } else { block_bytes() };
    #[cfg_attr(not(feature = "diagnostics"), allow(unused_variables))]
    let (piece, heap, again) = lock(pool).take_ripe_with_grow(
        info.SizeInBytes,
        info.Alignment.max(1),
        now(),
        Ripe::now(),
        allow_grow,
        || {
            let desc = D3D12_HEAP_DESC {
                SizeInBytes: blk_bytes,
                Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                Alignment: 0,
                Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES | crate::host::not_resident(),
            };
            let mut heap: Option<ID3D12Heap> = None;
            // SAFETY: plain creation.
            if let Err(e) = unsafe { device.CreateHeap(&desc, &mut heap) } {
                crate::residency::allocation_error(&e);
                tracing::warn!(error = %e, "no block of texture memory");
            }
            if let Some(h) = &heap
                && let Err(e) = crate::host::resident(device, h).and_then(|()| crate::host::mapped(device))
            {
                tracing::warn!(error = %e, "a block of texture memory is not resident");
                return None;
            }
            heap
        },
    )?;
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: the piece is no one else's; the heap lives while a piece of
    // it is taken.
    let result = unsafe { device.CreatePlacedResource(&heap, piece.start, &d, state, None, &mut made) };
    match (result, made) {
        (Ok(()), Some(made)) => {
            HELD.fetch_add(piece.len, Ordering::Relaxed);
            give_back_with(&made, piece, small);
            made_now(&made);
            #[cfg(feature = "diagnostics")]
            {
                crate::book::made(&made, || "a texture in a block".into());
                where_the_card_reads(&heap, &made, piece);
                crate::book::block(&heap, &made, piece.start, blk_bytes);
                crate::book::note(made.as_raw() as usize, || {
                    let block = lock(pool).blocks.get(piece.block).and_then(Option::as_ref).map(|b| (b.made, b.since));
                    let (submission, since) = block.unwrap_or_default();
                    format!(
                        "; piece {:#x}+{:#x} of block {} {:#x} made {:.1} s before it at submission {submission}, used before: {again}, made at submissions {:?}",
                        piece.start,
                        piece.len,
                        piece.block,
                        heap.as_raw() as usize,
                        now().saturating_sub(since) as f64 / 1e3,
                        crate::host::submissions()
                    )
                });
            }
            Some(made)
        }
        _ => {
            lock(pool).give(piece, now());
            None
        }
    }
}

/// Default slab size for `VICTORY_CARD_POOL` (16 MiB `DEFAULT` buffer heaps).
const CARD_POOL_SLAB_BYTES: u64 = 16 << 20;
/// Alignment for placed buffers in `VICTORY_CARD_POOL` (64 KiB).
const CARD_POOL_ALIGN: u64 = 64 << 10;
/// Buffers strictly smaller than 256 KiB are suballocated via `CreatePlacedResource`
/// to avoid AMD's 256 KiB minimum committed allocation granularity.
pub(crate) const CARD_POOL_MAX_ALLOC: u64 = 256 << 10;

/// Whether small `DEFAULT` VRAM buffers (`< 256 KiB`) are suballocated from
/// 16 MiB `DEFAULT` heaps (`VICTORY_CARD_POOL`, enabled by default;
/// `0`/`false`/`off`/`no` disables).
pub(crate) fn card_pool_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var("VICTORY_CARD_POOL") {
        Ok(v) => !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"),
        Err(_) => true,
    })
}

/// Whether empty 16 MiB slabs in `CARD_POOL` are trimmed back to D3D12
/// (`VICTORY_CARD_POOL_TRIM`, enabled by default; `0`/`false`/`off`/`no` disables).
pub(crate) fn card_pool_trim_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var("VICTORY_CARD_POOL_TRIM") {
        Ok(v) => !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"),
        Err(_) => true,
    })
}

struct CardSlab<H> {
    heap: H,
    next_offset: u64,
    free: Vec<(u64, u64)>,
    live_allocs: usize,
    empty_since_ms: Option<u64>,
}

struct CardSlabAlloc<H> {
    slab_bytes: u64,
    slabs: Vec<Option<CardSlab<H>>>,
}

impl<H> CardSlabAlloc<H> {
    fn new(slab_bytes: u64) -> Self {
        Self {
            slab_bytes,
            slabs: Vec::new(),
        }
    }

    fn alloc(&mut self, size: u64, mut make_slab: impl FnMut() -> Option<H>) -> Option<(usize, u64, u64)> {
        let aligned = size.max(1).next_multiple_of(CARD_POOL_ALIGN);
        if aligned > self.slab_bytes {
            return None;
        }
        // First try to reuse a fence-safe retired slice from any slab.
        for (slab_idx, slot) in self.slabs.iter_mut().enumerate() {
            let Some(slab) = slot.as_mut() else {
                continue;
            };
            if let Some(pos) = slab.free.iter().position(|&(_, len)| len >= aligned) {
                let (offset, len) = slab.free.swap_remove(pos);
                if len > aligned {
                    slab.free.push((offset + aligned, len - aligned));
                }
                slab.live_allocs += 1;
                slab.empty_since_ms = None;
                return Some((slab_idx, offset, aligned));
            }
        }
        // Next try bump-allocating from an existing slab.
        for (slab_idx, slot) in self.slabs.iter_mut().enumerate() {
            let Some(slab) = slot.as_mut() else {
                continue;
            };
            if slab.next_offset + aligned <= self.slab_bytes {
                let offset = slab.next_offset;
                slab.next_offset += aligned;
                slab.live_allocs += 1;
                slab.empty_since_ms = None;
                return Some((slab_idx, offset, aligned));
            }
        }
        // Allocate a new slab, reusing any previously trimmed slot.
        let heap = make_slab()?;
        let new_slab = CardSlab {
            heap,
            next_offset: aligned,
            free: Vec::new(),
            live_allocs: 1,
            empty_since_ms: None,
        };
        if let Some(slab_idx) = self.slabs.iter().position(|s| s.is_none()) {
            self.slabs[slab_idx] = Some(new_slab);
            Some((slab_idx, 0, aligned))
        } else {
            let slab_idx = self.slabs.len();
            self.slabs.push(Some(new_slab));
            Some((slab_idx, 0, aligned))
        }
    }

    fn free(&mut self, slab_idx: usize, offset: u64, aligned: u64, now_ms: u64) {
        if let Some(Some(slab)) = self.slabs.get_mut(slab_idx) {
            slab.live_allocs = slab.live_allocs.saturating_sub(1);
            if slab.live_allocs == 0 {
                slab.next_offset = 0;
                slab.free.clear();
                slab.empty_since_ms = Some(now_ms);
            } else {
                slab.free.push((offset, aligned));
            }
        }
    }

    fn trim(&mut self, now_ms: u64, under_pressure: bool) -> Vec<H> {
        let min_age_ms = if under_pressure { 1_000 } else { 2_500 };
        let keep_spares = if under_pressure { 0 } else { 1 };
        let mut kept_empty = 0usize;
        // Count empty slabs that are not yet old enough to trim as spares.
        for slab in self.slabs.iter().flatten() {
            if slab.live_allocs == 0
                && let Some(since) = slab.empty_since_ms
                && now_ms.saturating_sub(since) < min_age_ms
            {
                kept_empty += 1;
            }
        }
        let mut dropped = Vec::new();
        for slot in &mut self.slabs {
            let should_drop = match slot.as_ref() {
                Some(slab) if slab.live_allocs == 0 => match slab.empty_since_ms {
                    Some(since) if now_ms.saturating_sub(since) >= min_age_ms => {
                        if kept_empty < keep_spares {
                            kept_empty += 1;
                            false
                        } else {
                            true
                        }
                    }
                    _ => false,
                },
                _ => false,
            };
            if should_drop && let Some(slab) = slot.take() {
                dropped.push(slab.heap);
            }
        }
        dropped
    }

    fn vram_bytes(&self) -> (u64, u64) {
        let mut total = 0u64;
        let mut free = 0u64;
        for slab in self.slabs.iter().flatten() {
            total += self.slab_bytes;
            let free_in_slab = self.slab_bytes.saturating_sub(slab.next_offset)
                + slab.free.iter().map(|&(_, len)| len).sum::<u64>();
            free += free_in_slab;
        }
        (total, free)
    }
}

struct CardPoolState {
    alloc: CardSlabAlloc<ID3D12Heap>,
    live: std::collections::HashMap<usize, (usize, u64, u64)>,
}

static CARD_POOL: std::sync::OnceLock<Mutex<CardPoolState>> = std::sync::OnceLock::new();
static CARD_POOL_LIVE_COUNT: AtomicUsize = AtomicUsize::new(0);
static CARD_POOL_TRIMMED_SLABS: AtomicU64 = AtomicU64::new(0);

fn card_pool() -> &'static Mutex<CardPoolState> {
    CARD_POOL.get_or_init(|| {
        Mutex::new(CardPoolState {
            alloc: CardSlabAlloc::new(CARD_POOL_SLAB_BYTES),
            live: std::collections::HashMap::new(),
        })
    })
}

/// Releases 100%-empty `CARD_POOL` slabs older than 2500 ms (or 1000 ms under
/// pressure), keeping at most 1 spare (0 under pressure). `ID3D12Heap`s are
/// dropped outside the `CARD_POOL` lock.
pub(crate) fn trim_card_pool(under_pressure: bool) -> usize {
    if !card_pool_on() || !card_pool_trim_on() {
        return 0;
    }
    let Some(pool) = CARD_POOL.get() else {
        return 0;
    };
    let dropped = {
        let Ok(mut state) = pool.try_lock() else {
            return 0;
        };
        state.alloc.trim(now(), under_pressure)
    };
    let count = dropped.len();
    if count > 0 {
        CARD_POOL_TRIMMED_SLABS.fetch_add(count as u64, Ordering::Relaxed);
    }
    drop(dropped);
    count
}

/// Snapshot of pool VRAM usage in MiB, locking one pool mutex at a time.
pub(crate) struct PoolVramStats {
    pub(crate) tex_total_mb: u64,
    pub(crate) tex_free_mb: u64,
    pub(crate) tex_small_total_mb: u64,
    pub(crate) tex_small_free_mb: u64,
    pub(crate) card_pool_total_mb: u64,
    pub(crate) card_pool_free_mb: u64,
    pub(crate) card_pool_trimmed_slabs: u64,
}

pub(crate) fn vram_stats() -> PoolVramStats {
    let (tex_total, tex_free) = {
        let pool = lock(&TEXTURES);
        pool.vram_bytes()
    };
    let (tex_small_total, tex_small_free) = {
        let pool = lock(&TEXTURES_SMALL);
        pool.vram_bytes()
    };
    let (card_total, card_free) = match CARD_POOL.get() {
        Some(pool) => {
            let state = pool.lock().unwrap_or_else(|e| e.into_inner());
            state.alloc.vram_bytes()
        }
        None => (0, 0),
    };
    PoolVramStats {
        tex_total_mb: tex_total >> 20,
        tex_free_mb: tex_free >> 20,
        tex_small_total_mb: tex_small_total >> 20,
        tex_small_free_mb: tex_small_free >> 20,
        card_pool_total_mb: card_total >> 20,
        card_pool_free_mb: card_free >> 20,
        card_pool_trimmed_slabs: CARD_POOL_TRIMMED_SLABS.load(Ordering::Relaxed),
    }
}

/// Suballocates a small `DEFAULT` buffer (`< 256 KiB`, aligned to 64 KiB) from
/// a 16 MiB `DEFAULT` heap via `CreatePlacedResource` when `VICTORY_CARD_POOL`
/// is enabled. Returns `None` to fall back to `CreateCommittedResource`.
pub(crate) fn card_buffer(device: &ID3D12Device, desc: &D3D12_RESOURCE_DESC) -> Option<ID3D12Resource> {
    if !card_pool_on() || desc.Width >= CARD_POOL_MAX_ALLOC {
        return None;
    }
    let mut state = card_pool().lock().unwrap_or_else(|e| e.into_inner());
    let (slab_idx, offset, aligned) = state.alloc.alloc(desc.Width, || {
        let heap_desc = D3D12_HEAP_DESC {
            SizeInBytes: CARD_POOL_SLAB_BYTES,
            Properties: D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            },
            Alignment: CARD_POOL_ALIGN,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: plain DEFAULT buffer-only heap creation.
        unsafe { device.CreateHeap(&heap_desc, &mut heap) }.ok()?;
        heap
    })?;
    let heap = state.alloc.slabs[slab_idx].as_ref()?.heap.clone();
    drop(state);

    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: `offset` is 64 KiB-aligned within `heap` of size `CARD_POOL_SLAB_BYTES`.
    let res = unsafe {
        device.CreatePlacedResource(
            &heap,
            offset,
            desc,
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut made,
        )
    };
    match (res, made) {
        (Ok(()), Some(buffer)) => {
            let key = buffer.as_raw() as usize;
            let mut state = card_pool().lock().unwrap_or_else(|e| e.into_inner());
            state.live.insert(key, (slab_idx, offset, aligned));
            CARD_POOL_LIVE_COUNT.fetch_add(1, Ordering::Relaxed);
            Some(buffer)
        }
        _ => {
            let mut state = card_pool().lock().unwrap_or_else(|e| e.into_inner());
            state.alloc.free(slab_idx, offset, aligned, now());
            None
        }
    }
}

/// Reclaims a placed buffer's slice in `VICTORY_CARD_POOL` once its GPU fence
/// has completed (called from `retire_resource` / `Retired::drop`).
pub(crate) fn card_buffer_freed(resource: &ID3D12Resource) {
    if CARD_POOL_LIVE_COUNT.load(Ordering::Relaxed) == 0 {
        return;
    }
    let key = resource.as_raw() as usize;
    let mut state = card_pool().lock().unwrap_or_else(|e| e.into_inner());
    if let Some((slab_idx, offset, aligned)) = state.live.remove(&key) {
        CARD_POOL_LIVE_COUNT.fetch_sub(1, Ordering::Relaxed);
        state.alloc.free(slab_idx, offset, aligned, now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_pool_suballocates_64k_aligned_and_reuses_freed_slices() {
        let mut alloc: CardSlabAlloc<u32> = CardSlabAlloc::new(256 << 10);
        let next_id = std::cell::Cell::new(0u32);
        let mut make = || {
            let id = next_id.get() + 1;
            next_id.set(id);
            Some(id)
        };
        // Small allocations align up to 64 KiB and share a single slab.
        let a = alloc.alloc(256, &mut make).unwrap();
        let b = alloc.alloc(65_537, &mut make).unwrap();
        let c = alloc.alloc(64 << 10, &mut make).unwrap();
        assert_eq!(a, (0, 0, 64 << 10));
        assert_eq!(b, (0, 64 << 10, 128 << 10));
        assert_eq!(c, (0, 192 << 10, 64 << 10));
        assert_eq!(next_id.get(), 1);

        // Next allocation spills to a second slab.
        let d = alloc.alloc(1024, &mut make).unwrap();
        assert_eq!(d, (1, 0, 64 << 10));
        assert_eq!(next_id.get(), 2);

        // Freeing a slice allows fence-safe reuse without allocating a new slab.
        alloc.free(b.0, b.1, b.2, 100);
        let e = alloc.alloc(4096, &mut make).unwrap();
        assert_eq!(e, (0, 64 << 10, 64 << 10));
        let f = alloc.alloc(4096, &mut make).unwrap();
        assert_eq!(f, (0, 128 << 10, 64 << 10));
        assert_eq!(next_id.get(), 2);
    }

    #[test]
    fn card_pool_trims_empty_slabs_respecting_age_and_pressure() {
        let mut alloc: CardSlabAlloc<u32> = CardSlabAlloc::new(128 << 10);
        let next_id = std::cell::Cell::new(0u32);
        let mut make = || {
            let id = next_id.get() + 1;
            next_id.set(id);
            Some(id)
        };
        // Fill two slabs.
        let s0 = alloc.alloc(128 << 10, &mut make).unwrap();
        let s1 = alloc.alloc(128 << 10, &mut make).unwrap();
        assert_eq!(alloc.vram_bytes(), (256 << 10, 0));

        // Free both slabs at t=1000 ms.
        alloc.free(s0.0, s0.1, s0.2, 1_000);
        alloc.free(s1.0, s1.1, s1.2, 1_000);
        assert_eq!(alloc.vram_bytes(), (256 << 10, 256 << 10));

        // Before 2500 ms (not under pressure): nothing trimmed.
        assert!(alloc.trim(3_499, false).is_empty());

        // At >= 2500 ms (not under pressure): trims 1 slab, keeps 1 spare.
        let trimmed = alloc.trim(3_500, false);
        assert_eq!(trimmed.len(), 1);
        assert_eq!(alloc.vram_bytes(), (128 << 10, 128 << 10));

        // Under pressure at >= 1000 ms: trims remaining spare (keeps 0).
        let trimmed_pressure = alloc.trim(3_500, true);
        assert_eq!(trimmed_pressure.len(), 1);
        assert_eq!(alloc.vram_bytes(), (0, 0));
    }

    #[test]
    fn card_pool_freed_slice_allows_trim_to_release_empty_slab() {
        let mut alloc: CardSlabAlloc<u32> = CardSlabAlloc::new(128 << 10);
        let mut live: std::collections::HashMap<usize, (usize, u64, u64)> =
            std::collections::HashMap::new();
        let next_id = std::cell::Cell::new(0u32);
        let mut make = || {
            let id = next_id.get() + 1;
            next_id.set(id);
            Some(id)
        };

        // Simulate allocating a small (< 256 KiB) buffer tracked in `live`.
        let key: usize = 0xDEAD_BEEF;
        let slice = alloc.alloc(64 << 10, &mut make).unwrap();
        live.insert(key, slice);
        assert_eq!(alloc.vram_bytes(), (128 << 10, 64 << 10));

        // While the buffer is still live (e.g. leaked outside retire_resource),
        // trim cannot release the slab even under pressure.
        assert!(alloc.trim(10_000, true).is_empty());

        // Freeing the buffer (mirroring `card_buffer_freed`) returns the slice
        // and marks the slab empty so `trim` releases it.
        let (slab_idx, offset, aligned) = live.remove(&key).unwrap();
        alloc.free(slab_idx, offset, aligned, 10_000);
        assert_eq!(alloc.vram_bytes(), (128 << 10, 128 << 10));

        let trimmed = alloc.trim(11_000, true);
        assert_eq!(trimmed, vec![1]);
        assert_eq!(alloc.vram_bytes(), (0, 0));
    }

    #[test]
    fn a_failed_block_is_not_retried_for_each_small_upload() {
        let mut pool: Pool<u32> = Pool::new(2);
        let calls = std::cell::Cell::new(0);
        let refuse = || {
            calls.set(calls.get() + 1);
            None
        };
        for size in [704008, 179720, 179720, 24080, 48648, 524288, 89616, 351760] {
            assert!(pool.take(size, 512, 12, refuse).is_none());
        }
        assert_eq!(calls.get(), 1);
        assert!(pool.take(24080, 512, 1012, || Some(1)).is_some());
    }

    #[test]
    fn budget_tick_reclaims_idle_blocks_without_reusing_live_or_resting_pieces() {
        let mut pool = Pool::new(STAGING_KEPT);
        let block = block_bytes();
        let (held, _, _) = pool.take(block / 2, 1, 0, || Some(1)).unwrap();
        let (resting, _, _) = pool.take(block / 2, 1, 0, || Some(2)).unwrap();
        pool.give(resting, 0);
        for i in 0..12 {
            pool.add(i, 0);
        }
        pool.reclaim(0, SPARE_KEPT, true);
        assert_eq!(pool.blocks(), STAGING_KEPT + 1);
        pool.reclaim(REST - 1, SPARE, true);
        assert_eq!(pool.blocks(), SPARE + 1);
        assert_eq!(pool.resting.len(), 1);
        pool.reclaim(REST, 0, true);
        assert_eq!(pool.blocks(), 1);
        assert!(pool.resting.is_empty());
        pool.give(held, REST);
        pool.reclaim(2 * REST, 0, true);
        assert_eq!(pool.blocks(), 0);
    }

    #[test]
    fn ranges_are_cut_aligned_and_join_again() {
        let mut r = Ranges::new(1024);
        assert_eq!(r.take(100, 64), Some(0));
        assert_eq!(r.take(100, 64), Some(128));
        assert_eq!(r.take(28, 4), Some(100));
        assert_eq!(r.take(2000, 4), None);
        r.give(128, 100);
        r.give(0, 100);
        assert!(!r.whole(1024));
        r.give(100, 28);
        assert!(r.whole(1024));
    }

    #[test]
    fn ranges_first_fit_and_best_fit() {
        let mut r = Ranges::new(1024);
        // Carve holes: [0..256] (256), [256..384] (used), [384..512] (128), [512..640] (used), [640..1024] (384).
        assert_eq!(r.take(256, 64), Some(0));
        assert_eq!(r.take(128, 64), Some(256));
        assert_eq!(r.take(128, 64), Some(384));
        assert_eq!(r.take(128, 64), Some(512));
        r.give(0, 256);
        r.give(384, 128);
        // First-fit for 128 bytes picks the first hole at 0.
        assert_eq!(r.first_fit(128, 64), Some((0, 256, 0)));
        // Best-fit for 128 bytes picks the exact 128-byte hole at 384, not the 256-byte hole at 0.
        let (start, size, at) = r.best_fit(128, 64).unwrap();
        assert_eq!((start, size, at), (384, 128, 384));
        assert_eq!(r.take_at(start, size, at, 128), 384);
        // Best-fit for 192 bytes picks the 256-byte hole at 0, not the 384-byte hole at 640.
        let (start, size, at) = r.best_fit(192, 64).unwrap();
        assert_eq!((start, size, at), (0, 256, 0));
        assert_eq!(r.take_at(start, size, at, 192), 0);
    }

    #[test]
    fn empty_blocks_stay_while_the_card_has_room() {
        assert_eq!(spares(Some([100, 84, 0, 0]), true), SPARE_KEPT);
        assert_eq!(spares(Some([100, 85, 0, 0]), true), SPARE);
        assert_eq!(spares(Some([100, 10, 0, 0]), false), SPARE);
        assert_eq!(spares(None, true), SPARE);
    }

    #[test]
    fn pieces_never_overlap_and_rest_before_they_are_used_again() {
        let mut pool: Pool<u32> = Pool::new(SPARE);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let mut taken: Vec<Piece> = Vec::new();
        for i in 0..500u64 {
            let (p, _, again) = pool.take(65536 * (1 + i % 7), 65536, 0, make).unwrap();
            assert!(!again);
            assert!(taken.iter().all(|q| q.block != p.block || p.start + p.len <= q.start || q.start + q.len <= p.start));
            taken.push(p);
        }
        let blocks = pool.blocks();
        assert!(blocks >= 2);
        // Given back at 10: not used again before 10 + REST.
        let first = taken[0];
        pool.give(first, 10);
        let (p, _, _) = pool.take(first.len, 65536, 10 + REST - 1, make).unwrap();
        assert_ne!((p.block, p.start), (first.block, first.start));
        let (q, _, again) = pool.take(first.len, 65536, 10 + REST, make).unwrap();
        assert_eq!((q.block, q.start, again), (first.block, first.start, true));
        // Everything back: the empty blocks past the spare ones go.
        for p in taken.drain(1..).chain([p, q]) {
            pool.give(p, 20);
        }
        pool.rested(20 + REST);
        assert_eq!(pool.blocks(), blocks.min(SPARE));
        // Too big for a block, and a block that cannot be made.
        assert!(pool.take(block_bytes(), 65536, 30, make).is_none());
        let mut none: Pool<u32> = Pool::new(SPARE);
        assert!(none.take(65536, 65536, 0, || None).is_none());
    }

    #[test]
    fn pieces_come_from_blocks_older_than_the_lists_that_run() {
        let mut pool: Pool<u64> = Pool::new(SPARE_KEPT);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let at = |started, finished| Ripe { started, finished, ahead: 2 };
        let block = block_bytes();
        let take = |pool: &mut Pool<u64>, ripe| pool.take_ripe(block / 2, 65536, 0, ripe, make).unwrap().1;
        // Nothing runs: at once, and two are made ahead, one a time.
        assert_eq!(take(&mut pool, at(0, 0)), 1);
        assert_eq!(made.get(), 2);
        assert_eq!(take(&mut pool, at(0, 0)), 1);
        assert_eq!(made.get(), 3);
        // 4 is made while submission 5 runs.
        assert_eq!(take(&mut pool, at(5, 4)), 2);
        assert_eq!(made.get(), 4);
        assert_eq!(take(&mut pool, at(5, 4)), 2);
        assert_eq!(take(&mut pool, at(6, 4)), 3);
        assert_eq!(take(&mut pool, at(6, 4)), 3);
        // None is ripe: the oldest; it is ripe once 5 has finished.
        assert_eq!(take(&mut pool, at(7, 4)), 4);
        assert_eq!(take(&mut pool, at(7, 5)), 4);
        // A whole block's worth too.
        assert_eq!(pool.take_ripe(block, 65536, 0, at(8, 7), make).unwrap().1, 5);
        // Off: the first with room, whatever its age, none ahead.
        let n = made.get();
        assert_eq!(pool.take(block / 2, 65536, 0, make).unwrap().1, 6);
        assert_eq!(made.get(), n);
        assert!(pool.take(block, 65536, 0, make).is_none());
    }

    /// A texture placed in a heap holds no reference to it that its count
    /// shows (this host, 2026-11-25: 1 before placing, 1 with the texture):
    /// the pool must not count on one, and does not (a block goes only with
    /// every piece back and rested, [`Pool::rested`]). Said here, and the
    /// count is the same again once the texture went.
    #[test]
    fn a_placed_texture_holds_its_heap() {
        let Some(host) = crate::host::host() else { return };
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: 1 << 20,
            Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
            Alignment: 0,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES,
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: plain creation.
        unsafe { host.device.CreateHeap(&desc, &mut heap) }.unwrap();
        let heap = heap.unwrap();
        let before = crate::host::references(&heap);
        let texture_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 256,
            Height: 256,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let mut made: Option<ID3D12Resource> = None;
        // SAFETY: a live heap, a valid description.
        unsafe { host.device.CreatePlacedResource(&heap, 0, &texture_desc, D3D12_RESOURCE_STATE_COMMON, None, &mut made) }.unwrap();
        let made = made.unwrap();
        let held = crate::host::references(&heap);
        println!("heap references: {before} before placing, {held} with a texture in it");
        assert!(held >= before);
        drop(made);
        assert_eq!(crate::host::references(&heap), before);
    }

    /// A pooled texture's piece comes back when its last reference goes, not
    /// before; its staging piece begins as zeros.
    #[test]
    fn a_texture_gives_its_piece_back_when_it_goes() {
        let Some(host) = crate::host::host() else { return };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 256,
            Height: 256,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        // SAFETY: a valid description.
        let Some(t) = (unsafe { texture(&host.device, &desc, D3D12_RESOURCE_STATE_COMMON) }) else { return };
        assert_eq!(crate::host::references(&t), 1, "what the texture holds is no reference to it");
        let resting = || lock(&TEXTURES).resting.len() + lock(&TEXTURES_SMALL).resting.len();
        let before = resting();
        let other = t.clone();
        drop(t);
        assert_eq!(resting(), before);
        drop(other);
        assert_eq!(resting(), before + 1);
        // SAFETY: the piece's mapping, 4096 bytes of it ours.
        unsafe {
            let (piece, _, at, data) = staging(host, 4096).unwrap();
            assert!(at.is_multiple_of(512));
            std::ptr::write_bytes(data, 0xAB, 4096);
            drop(piece);
            lock(&STAGING).rested(u64::MAX);
            let (_piece, _, _, data) = staging(host, 4096).unwrap();
            assert!((0..4096).all(|i| *data.add(i) == 0));
            // SAFETY: plain query.
            assert!(host.device.GetDeviceRemovedReason().is_ok());
        }
    }

    #[test]
    fn trim_empty_blocks_respects_hysteresis_and_keeps_live_blocks() {
        let block_size = 32 << 20; // 32 MiB
        let mut pool = Pool::<u64>::new(64);
        // Create 10 empty blocks (320 MiB total free) + 1 live block (half used).
        for id in 0..10u64 {
            pool.blocks.push(Some(Block {
                memory: id,
                free: Ranges::new(block_size),
                used_to: 0,
                made: 0,
                since: 0,
            }));
        }
        let mut live_free = Ranges::new(block_size);
        let taken = live_free.take(block_size / 2, 65536);
        assert!(taken.is_some());
        pool.blocks.push(Some(Block {
            memory: 99,
            free: live_free,
            used_to: block_size / 2,
            made: 0,
            since: 0,
        }));

        // Normal regime: 256 MiB hysteresis slack.
        // Total free = 320 + 16 = 336 MiB -> drops 3 empty blocks (96 MiB), leaving 240 MiB <= 256 MiB.
        assert_eq!(trim_slack_bytes(false), 256 << 20);
        let dropped = pool.trim_empty_blocks(block_size, trim_slack_bytes(false));
        assert_eq!(dropped, 3);
        assert_eq!(pool.blocks(), 8); // 7 empty + 1 live
        // Live block (id 99) is never dropped.
        assert!(pool.blocks.iter().flatten().any(|b| b.memory == 99));

        // Second call in normal regime drops nothing (hysteresis holds).
        assert_eq!(pool.trim_empty_blocks(block_size, trim_slack_bytes(false)), 0);

        // Under VRAM pressure: 64 MiB hysteresis slack.
        // Total free = 7 * 32 + 16 = 240 MiB -> drops 6 empty blocks (192 MiB), leaving 48 MiB <= 64 MiB.
        assert_eq!(trim_slack_bytes(true), 64 << 20);
        let dropped_pressure = pool.trim_empty_blocks(block_size, trim_slack_bytes(true));
        assert_eq!(dropped_pressure, 6);
        assert_eq!(pool.blocks(), 2); // 1 empty + 1 live
        assert!(pool.blocks.iter().flatten().any(|b| b.memory == 99));

        // Even with 0 slack, the live block is never removed.
        let dropped_zero = pool.trim_empty_blocks(block_size, 0);
        assert_eq!(dropped_zero, 1);
        assert_eq!(pool.blocks(), 1);
        assert_eq!(pool.blocks.iter().flatten().next().unwrap().memory, 99);
    }

    #[test]
    fn pool_with_override_uses_custom_block_size_for_reclaim_and_trim() {
        let mut pool = Pool::<u64>::new_with_block(64, 4 << 20);
        let (piece, _, _) = pool.take(256 << 10, 65536, 0, || Some(1)).unwrap();
        assert_eq!(pool.blocks(), 1);
        pool.give(piece, 0);
        pool.reclaim(REST, 0, true);
        assert_eq!(pool.blocks(), 0);
    }

    #[test]
    fn best_fit_tie_breaks_by_fuller_block() {
        let block_size = 4 << 20;
        let mut pool = Pool::<u64>::new_with_block(64, block_size);

        // Block 0: less full (1 MiB used, 3 MiB free), with a 512 KiB hole.
        let mut free0 = Ranges::new(block_size);
        let h0 = free0.take(512 << 10, 65536).unwrap();
        let _keep0 = free0.take(1 << 20, 65536).unwrap();
        free0.give(h0, 512 << 10);
        pool.blocks.push(Some(Block { memory: 0, free: free0, used_to: 1536 << 10, made: 0, since: 0 }));

        // Block 1: fuller (2 MiB used, 2 MiB free), with an identical 512 KiB hole.
        let mut free1 = Ranges::new(block_size);
        let h1 = free1.take(512 << 10, 65536).unwrap();
        let _keep1 = free1.take(2 << 20, 65536).unwrap();
        free1.give(h1, 512 << 10);
        pool.blocks.push(Some(Block { memory: 1, free: free1, used_to: 2560 << 10, made: 0, since: 0 }));

        // Requesting 256 KiB matches the 512 KiB hole in both blocks; tie-breaker must pick fuller block 1.
        let (chosen, _, hole_size, _) = pool.best_fit_pick(256 << 10, 65536, Ripe::ALL).unwrap();
        assert_eq!(hole_size, 512 << 10);
        assert_eq!(chosen, 1);
    }

    #[test]
    fn take_ripe_without_grow_reuses_existing_and_returns_none_when_full() {
        let block_size = 4 << 20;
        let mut pool = Pool::<u64>::new_with_block(64, block_size);
        let made = std::cell::Cell::new(0u64);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let ripe = Ripe { started: 0, finished: 0, ahead: 2 };

        // Empty pool with allow_grow = false returns None and does not call make.
        assert!(pool.take_ripe_with_grow(1 << 20, 65536, 0, ripe, false, make).is_none());
        assert_eq!(made.get(), 0);
        assert_eq!(pool.blocks(), 0);

        // Seed one block directly (2 MiB used, 2 MiB free).
        let mut free = Ranges::new(block_size);
        let _first = free.take(2 << 20, 65536).unwrap();
        pool.blocks.push(Some(Block { memory: 1, free, used_to: 2 << 20, made: 0, since: 0 }));

        // Fits in existing block: succeeds without growing or pre-allocating RIPE_BLOCKS.
        let (p, mem, _) = pool.take_ripe_with_grow(2 << 20, 65536, 0, ripe, false, make).unwrap();
        assert_eq!((p.block, mem), (0, 1));
        assert_eq!(made.get(), 0);
        assert_eq!(pool.blocks(), 1);

        // Existing block is now full: allow_grow = false returns None instead of allocating a new block.
        assert!(pool.take_ripe_with_grow(1 << 20, 65536, 0, ripe, false, make).is_none());
        assert_eq!(made.get(), 0);
        assert_eq!(pool.blocks(), 1);
    }
}
