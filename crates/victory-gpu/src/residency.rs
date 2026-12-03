//! Host-memory admission for speculative texture work and reusable upload storage.
//!
//! From codec-d/cool_fox (641835a4, fabb872a, c64fc9b4, 08e4574d, e94d277a; the
//! values of the last). Only with `VICTORY_RESIDENCY=1` ([`on`]): the memory
//! of the system is then asked once a second; below 3 GiB of free RAM or 4 GiB
//! of commit (out again above 5 / 6) texture prefetch is limited to 64 MiB a
//! frame and idle scratch and staging blocks are let go; below 1.5 GiB of
//! commit to 16 MiB; the texture pass stops below 512 MiB of commit, new
//! staging blocks for textures picked by index below 1 GiB. With 32 GiB of RAM
//! or less (or `VICTORY_RESIDENCY_LIMITED=1`) the budgets of a smaller PC.
//! Off, nothing here changes anything, except that for 500 ms after the card
//! refused memory (E_OUTOFMEMORY) the texture pass stops ([`upload_refused`]).
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

const MIB: u64 = 1 << 20;

/// `VICTORY_RESIDENCY=1`: the memory budgets of this module (off by default).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_RESIDENCY").is_some_and(|v| v == "1"))
}
const GIB: u64 = 1 << 30;
/// Default explicit local-VRAM hard cap (~13.5 GiB = 13,824 MiB) to complement
/// the 85 % `pool::room` trigger and avoid DXGI device-lost under `-Fsr4K`.
const DEFAULT_VRAM_CAP_MB: u64 = 13_824;

static PRESSURED: AtomicBool = AtomicBool::new(false);
static VRAM_CAPPED: AtomicBool = AtomicBool::new(false);
static HEADROOM: AtomicU64 = AtomicU64::new(u64::MAX);

fn memory_status() -> Option<MEMORYSTATUSEX> {
    // SAFETY: the API initializes the fields of a correctly sized structure.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then_some(status)
}

// The texture sweep may run for seconds inside a single submitted frame.
static NEXT_COMMIT_SAMPLE: AtomicU64 = AtomicU64::new(0);
static AVAILABLE_COMMIT: AtomicU64 = AtomicU64::new(u64::MAX);
static RETRY_UPLOAD_AT: AtomicU64 = AtomicU64::new(0);

pub(crate) fn allocation_error(error: &windows::core::Error) {
    if error.code() == windows::Win32::Foundation::E_OUTOFMEMORY {
        RETRY_UPLOAD_AT.fetch_max(crate::host::coarse_ms().saturating_add(500), Ordering::Relaxed);
    }
}

thread_local! {
    static STAGING_DEFERRED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn note_staging_deferred() {
    STAGING_DEFERRED.set(true);
}

pub(crate) fn take_staging_deferred() -> bool {
    STAGING_DEFERRED.replace(false)
}

pub(crate) fn upload_refused() -> bool {
    crate::host::coarse_ms() < RETRY_UPLOAD_AT.load(Ordering::Relaxed)
}

fn sample_commit(now: u64) -> u64 {
    let next = NEXT_COMMIT_SAMPLE.load(Ordering::Relaxed);
    if now >= next
        && NEXT_COMMIT_SAMPLE
            .compare_exchange(next, now.saturating_add(32), Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        && let Some(status) = memory_status()
    {
        AVAILABLE_COMMIT.store(status.ullAvailPageFile, Ordering::Relaxed);
    }
    AVAILABLE_COMMIT.load(Ordering::Relaxed)
}

fn has_upload_reserve(commit: u64, bake: bool) -> bool {
    // Keep a protective floor against Rust/game OOM aborts without starving
    // bindless world textures or one-shot ped decoration bakes when steady-state
    // commit headroom sits in the 1-4 GiB range on 32 GiB hosts.
    commit >= if bake { 256 * MIB } else { 512 * MIB }
}

fn has_growth_reserve(commit: u64, bake: bool) -> bool {
    // Growing a fresh 64 MiB upload block for speculative bindless prefetch
    // requires more headroom than reusing slices already committed inside the
    // staging pool.
    commit >= if bake { 256 * MIB } else { 1024 * MIB }
}

/// Leave commit for game allocations and submissions already in flight while
/// still letting bindless textures and one-shot material bakes upload.
pub(crate) fn admit_texture_pass(bake: bool) -> bool {
    let now = crate::host::coarse_ms();
    if now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) {
        return false;
    }
    if !on() {
        return true;
    }
    has_upload_reserve(sample_commit(now), bake)
}

/// Whether the staging allocator may commit a brand-new OS upload buffer
/// (reusing existing free ranges in already-committed pool blocks stays open
/// whenever `admit_texture_pass` is true).
pub(crate) fn allow_staging_growth(bake: bool) -> bool {
    if !on() {
        return true;
    }
    let now = crate::host::coarse_ms();
    if now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) {
        return false;
    }
    has_growth_reserve(sample_commit(now), bake)
}

pub(crate) fn limited_host_ram() -> bool {
    static LIMITED: OnceLock<bool> = OnceLock::new();
    *LIMITED.get_or_init(|| {
        on() && (std::env::var_os("VICTORY_RESIDENCY_LIMITED").is_some_and(|v| v == "1")
            || memory_status().is_some_and(|s| s.ullTotalPhys <= 32 * GIB))
    })
}

fn next_pressure(was: bool, physical: u64, commit: u64) -> bool {
    if was {
        physical < 5 * GIB || commit < 6 * GIB
    } else {
        physical <= 3 * GIB || commit <= 4 * GIB
    }
}

/// Called by the once-per-second submission sweep. A failed sample keeps the last good state.
pub(crate) fn refresh() {
    if !on() {
        return;
    }
    let Some(status) = memory_status() else { return };
    let (physical, commit) = (status.ullAvailPhys, status.ullAvailPageFile);
    HEADROOM.store(physical.min(commit), Ordering::Relaxed);
    let was = pressured();
    let pressure = next_pressure(was, physical, commit);
    if pressure != was {
        PRESSURED.store(pressure, Ordering::Relaxed);
        if pressure {
            tracing::warn!(
                pid = std::process::id(),
                frame = crate::frame::current(),
                physical_free_mib = physical >> 20,
                available_commit_mib = commit >> 20,
                buffer_mirror_span_mib = crate::shadow::live_span_bytes() >> 20,
                texture_staging_mib = crate::texture::live_staging_bytes() >> 20,
                spare_scratch_mib = crate::host::ALIVE[4].load(Ordering::Relaxed) >> 20,
                game_filled_gpu_texture_mib = crate::resource::KINDS[1].load(Ordering::Relaxed) >> 20,
                "host memory pressure: limiting texture prefetch and idle upload storage"
            );
        } else {
            tracing::info!(physical_free_mib = physical >> 20, available_commit_mib = commit >> 20, "host memory pressure cleared");
        }
    }
}

pub(crate) fn headroom() -> Option<u64> {
    let bytes = HEADROOM.load(Ordering::Relaxed);
    (bytes != u64::MAX).then_some(bytes)
}

pub(crate) fn pressured() -> bool {
    PRESSURED.load(Ordering::Relaxed)
}

/// True when OS commit headroom is critically low (< 1.5 GiB) or an allocation
/// just failed with `E_OUTOFMEMORY`, requiring emergency throttling.
pub(crate) fn critical_commit() -> bool {
    if !on() {
        return false;
    }
    let now = crate::host::coarse_ms();
    now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) || sample_commit(now) < 1536 * MIB
}

/// Whether idle CPU mirrors of title buffers (`shadow::BUFFERS`) are evicted
/// during `shadow::let_go_idle` to lower `private` RAM retention (on by
/// default; `VICTORY_MIRROR_EVICT=0` disables).
pub(crate) fn mirror_evict_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_MIRROR_EVICT").is_none_or(|v| v != "0"))
}

/// Whether idle staging/scratch pools are trimmed cadenced during `host::sweep`
/// (`VICTORY_TRIM_IDLE`, enabled by default; `0` disables).
pub(crate) fn trim_idle_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TRIM_IDLE").is_none_or(|v| v != "0"))
}

/// Whether the RAM/commit pressure relief valve is enabled
/// (`VICTORY_COMMIT_VALVE`, enabled by default; `0` disables).
pub(crate) fn commit_valve_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_COMMIT_VALVE").is_none_or(|v| v != "0"))
}

const COMMIT_VALVE_CADENCE_MS: u64 = 5_000;
static LAST_COMMIT_VALVE_MS: AtomicU64 = AtomicU64::new(0);

fn commit_valve_triggered(free_phys: u64, avail_commit: u64) -> bool {
    free_phys < 2 * GIB || avail_commit < 2 * GIB
}

fn commit_valve_due(now_ms: u64, last_ms: u64, cadence_ms: u64) -> bool {
    last_ms == 0 || now_ms >= last_ms.saturating_add(cadence_ms)
}

/// Under `VICTORY_COMMIT_VALVE`, when physical RAM (`< 2 GiB`) or available
/// commit (`< 2 GiB`) is low, compacts the process heap at most once every 5 s
/// and returns `true` so `host::sweep` can prioritize trimming idle pools.
pub(crate) fn commit_valve_check_and_compact(now_ms: u64) -> bool {
    if !commit_valve_on() {
        return false;
    }
    let last = LAST_COMMIT_VALVE_MS.load(Ordering::Relaxed);
    if !commit_valve_due(now_ms, last, COMMIT_VALVE_CADENCE_MS) {
        return false;
    }
    let under_pressure = pressured()
        || critical_commit()
        || memory_status()
            .is_some_and(|s| commit_valve_triggered(s.ullAvailPhys, s.ullAvailPageFile));
    if !under_pressure {
        return false;
    }
    if LAST_COMMIT_VALVE_MS
        .compare_exchange(last, now_ms, Ordering::Relaxed, Ordering::Relaxed)
        .is_err()
    {
        return false;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Memory::{GetProcessHeap, HeapCompact};
        // SAFETY: `GetProcessHeap()` returns the process default heap handle;
        // `HeapCompact` is a safe Win32 call that coalesces adjacent free blocks
        // and decommits large unused regions.
        unsafe {
            let heap = GetProcessHeap();
            if !heap.is_null() {
                HeapCompact(heap, 0);
            }
        }
    }
    true
}

/// Pure helper computing the idle eviction threshold (in milliseconds) for
/// CPU buffer mirrors given current residency/RAM state and an optional user
/// override (`VICTORY_MIRROR_IDLE_MS`).
fn resolve_mirror_idle_ms(
    override_ms: Option<u64>,
    critical: bool,
    pressure: bool,
    limited: bool,
    vram_capped: bool,
) -> u64 {
    let base = override_ms.unwrap_or(if limited { 10_000 } else { 20_000 });
    if critical {
        base.min(500)
    } else if pressure || vram_capped {
        base.min(2_000)
    } else {
        base
    }
}

/// Idle threshold (in ms) after which an unreferenced CPU mirror in
/// `shadow::BUFFERS` may be evicted. Configurable via `VICTORY_MIRROR_IDLE_MS`.
pub(crate) fn mirror_idle_ms() -> u64 {
    static OVERRIDE: OnceLock<Option<u64>> = OnceLock::new();
    let override_ms = *OVERRIDE.get_or_init(|| {
        std::env::var("VICTORY_MIRROR_IDLE_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&v| v > 0)
    });
    resolve_mirror_idle_ms(
        override_ms,
        critical_commit(),
        pressured(),
        limited_host_ram(),
        vram_capped_lately(),
    )
}

/// Explicit VRAM headroom (1024 MiB) reserved when the BVH builder or
/// reserved BVH arena is active.
const BVH_VRAM_HEADROOM_BYTES: u64 = 1024 * MIB;

fn bvh_builder_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BVH_BUILDER").is_some_and(|v| v == "1"))
}

/// Explicit local-VRAM hard cap in bytes (`VICTORY_VRAM_CAP_MB`, default
/// `13824` MiB = 13.5 GiB; `0` disables).
pub(crate) fn vram_cap_bytes() -> Option<u64> {
    static CAP: OnceLock<Option<u64>> = OnceLock::new();
    *CAP.get_or_init(|| {
        let mb = std::env::var("VICTORY_VRAM_CAP_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_VRAM_CAP_MB);
        (mb > 0).then(|| mb.saturating_mul(MIB))
    })
}

/// Pure helper computing the effective local VRAM budget given DXGI's `budget`,
/// optional explicit `cap`, whether `VICTORY_BVH_BUILDER=1`, and the current
/// `reserved_vram` bytes mapped by the BVH arena.
///
/// When BVH is active (`bvh_builder || reserved_vram > 0`), reserves `1024 MiB`
/// of headroom below `budget`: `min(cap, budget - 1024 MiB)`.
fn effective_vram_budget(budget: u64, cap: Option<u64>, bvh_builder: bool, reserved_vram: u64) -> u64 {
    let headroom_budget = if bvh_builder || reserved_vram > 0 {
        budget.saturating_sub(BVH_VRAM_HEADROOM_BYTES)
    } else {
        budget
    };
    match cap {
        Some(c) => headroom_budget.min(c),
        None => headroom_budget,
    }
}

/// Effective local VRAM budget clamped by the explicit VRAM cap (if enabled)
/// and BVH headroom when `VICTORY_BVH_BUILDER=1` or `memory::reserved_vram_bytes() > 0`.
pub(crate) fn vram_effective_budget(budget: u64) -> u64 {
    effective_vram_budget(budget, vram_cap_bytes(), bvh_builder_on(), crate::memory::reserved_vram_bytes())
}

fn is_vram_capped_with_bvh(
    memory: Option<[u64; 4]>,
    cap: Option<u64>,
    bvh_builder: bool,
    reserved_vram: u64,
) -> bool {
    let Some([budget, used, ..]) = memory else {
        return false;
    };
    if cap.is_some_and(|c| used >= c) {
        return true;
    }
    if (bvh_builder || reserved_vram > 0) && budget > 0 {
        return u128::from(used) * 100 >= u128::from(budget) * 88;
    }
    false
}

#[cfg(test)]
fn is_vram_capped(memory: Option<[u64; 4]>, cap: Option<u64>) -> bool {
    is_vram_capped_with_bvh(memory, cap, false, 0)
}

/// True when local VRAM usage has reached or exceeded the explicit hard cap
/// (`VICTORY_VRAM_CAP_MB`, default ~13.5 GiB), or 88 % of DXGI budget while
/// BVH is active. Also refreshes the cached `VRAM_CAPPED` flag for fast-path callers.
pub(crate) fn vram_capped(memory: Option<[u64; 4]>) -> bool {
    let capped = is_vram_capped_with_bvh(
        memory,
        vram_cap_bytes(),
        bvh_builder_on(),
        crate::memory::reserved_vram_bytes(),
    );
    let was = VRAM_CAPPED.swap(capped, Ordering::Relaxed);
    if capped && !was {
        if let Some([budget, used, ..]) = memory {
            tracing::warn!(
                frame = crate::frame::current(),
                vram_used_mib = used >> 20,
                vram_budget_mib = budget >> 20,
                vram_cap_mib = vram_cap_bytes().unwrap_or(0) >> 20,
                "explicit VRAM cap reached: enforcing backpressure and pool reclaim"
            );
        }
    } else if !capped && was {
        if let Some([budget, used, ..]) = memory {
            tracing::info!(
                vram_used_mib = used >> 20,
                vram_budget_mib = budget >> 20,
                "explicit VRAM cap pressure cleared"
            );
        }
    }
    capped
}

/// Cached result of the most recent [`vram_capped`] check.
pub(crate) fn vram_capped_lately() -> bool {
    VRAM_CAPPED.load(Ordering::Relaxed)
}

/// Minimum delta (64 MiB) before re-issuing `SetVideoMemoryReservation` so we
/// avoid thrashing WDDM on tiny budget fluctuations.
const VRAM_RESERVE_HYSTERESIS_BYTES: u64 = 64 * MIB;

/// Whether preventive local-VRAM reservation via `SetVideoMemoryReservation`
/// is enabled (`VICTORY_VRAM_RESERVE`, enabled by default; `0`/`false`/`off`/`no`
/// disables).
pub(crate) fn vram_reserve_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var("VICTORY_VRAM_RESERVE") {
        Ok(v) => !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"),
        Err(_) => true,
    })
}

/// Target local-VRAM reservation in bytes, clamped by both DXGI's
/// `AvailableForReservation` and the effective safe cap (`VICTORY_VRAM_CAP_MB`).
pub(crate) fn vram_reserve_target(budget: u64, available_for_reservation: u64, cap: Option<u64>) -> u64 {
    let effective = cap.map_or(budget, |c| budget.min(c));
    available_for_reservation.min(effective)
}

/// Whether `SetVideoMemoryReservation` should be called for `target` given the
/// previously applied reservation `last_reserved`.
pub(crate) fn should_update_vram_reservation(last_reserved: u64, target: u64) -> bool {
    target > 0 && (last_reserved == 0 || last_reserved.abs_diff(target) >= VRAM_RESERVE_HYSTERESIS_BYTES)
}

/// A soft per-frame admission limit. A single texture can cross it. The
/// queue retains unserved slots so they can be retried on later frames.
pub(crate) fn prefetch_limit(bytes: u64, pressure: bool, critical: bool, limited: bool, staging: u64) -> u64 {
    if critical {
        bytes.min(16 << 20)
    } else if pressure || (limited && staging >= GIB) {
        bytes.min(64 << 20)
    } else {
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vram_cap_enforces_hard_ceiling_and_clamps_budget() {
        let cap = Some(DEFAULT_VRAM_CAP_MB * MIB);
        assert!(!is_vram_capped(Some([16 * GIB, 13 * GIB, 0, 0]), cap));
        assert!(is_vram_capped(Some([16 * GIB, DEFAULT_VRAM_CAP_MB * MIB, 0, 0]), cap));
        assert!(is_vram_capped(Some([16 * GIB, 14 * GIB, 0, 0]), cap));
        assert!(!is_vram_capped(Some([16 * GIB, 15 * GIB, 0, 0]), None));
        assert!(!is_vram_capped(None, cap));
    }

    #[test]
    fn effective_vram_budget_accounts_for_bvh_headroom() {
        let budget = 14 * GIB;
        let cap = Some(DEFAULT_VRAM_CAP_MB * MIB); // 13,824 MiB = 13.5 GiB
        // Without BVH builder and with 0 reserved VRAM: min(cap, budget).
        assert_eq!(effective_vram_budget(budget, cap, false, 0), DEFAULT_VRAM_CAP_MB * MIB);
        assert_eq!(effective_vram_budget(budget, None, false, 0), budget);

        // With reserved_vram_bytes > 0: min(cap, budget - 1024 MiB) = 13 GiB.
        assert_eq!(effective_vram_budget(budget, cap, false, 64 * MIB), 13 * GIB);
        // With VICTORY_BVH_BUILDER=1 even before chunks are mapped: 13 GiB.
        assert_eq!(effective_vram_budget(budget, cap, true, 0), 13 * GIB);
        // With explicit lower cap (11,200 MiB): cap wins over budget - 1024 MiB.
        assert_eq!(effective_vram_budget(budget, Some(11_200 * MIB), true, 1730 * MIB), 11_200 * MIB);

        // 88% eviction trigger under BVH: 14 GiB * 0.88 = 12.32 GiB.
        assert!(!is_vram_capped_with_bvh(Some([budget, 12 * GIB, 0, 0]), cap, false, 64 * MIB));
        assert!(is_vram_capped_with_bvh(Some([budget, 12_700 * MIB, 0, 0]), cap, false, 64 * MIB));
        // Without BVH, 12.7 GiB is below the 13.5 GiB cap.
        assert!(!is_vram_capped_with_bvh(Some([budget, 12_700 * MIB, 0, 0]), cap, false, 0));
    }

    #[test]
    fn vram_reserve_target_clamps_to_available_and_cap_with_hysteresis() {
        let cap = Some(DEFAULT_VRAM_CAP_MB * MIB);
        // AvailableForReservation is smaller than cap -> reserve available.
        assert_eq!(vram_reserve_target(16 * GIB, 8 * GIB, cap), 8 * GIB);
        // Cap is smaller than AvailableForReservation -> clamp to cap.
        assert_eq!(vram_reserve_target(16 * GIB, 15 * GIB, cap), DEFAULT_VRAM_CAP_MB * MIB);
        // No cap -> clamp to budget.
        assert_eq!(vram_reserve_target(12 * GIB, 14 * GIB, None), 12 * GIB);
        // Hysteresis avoids thrashing on small deltas.
        assert!(!should_update_vram_reservation(0, 0));
        assert!(should_update_vram_reservation(0, 8 * GIB));
        assert!(!should_update_vram_reservation(8 * GIB, 8 * GIB + 32 * MIB));
        assert!(should_update_vram_reservation(8 * GIB, 8 * GIB + 64 * MIB));
    }

    #[test]
    fn mirror_idle_threshold_tightens_under_pressure_and_vram_cap() {
        assert_eq!(resolve_mirror_idle_ms(None, false, false, false, false), 20_000);
        assert_eq!(resolve_mirror_idle_ms(None, false, false, true, false), 10_000);
        assert_eq!(resolve_mirror_idle_ms(None, false, true, false, false), 2_000);
        assert_eq!(resolve_mirror_idle_ms(None, false, false, false, true), 2_000);
        assert_eq!(resolve_mirror_idle_ms(None, true, true, true, true), 500);
        assert_eq!(resolve_mirror_idle_ms(Some(1_000), false, true, false, false), 1_000);
    }

    #[test]
    fn bake_and_lookahead_leave_room_for_live_game_allocations() {
        for (commit, bake, lookahead, growth) in [
            (128 * MIB, false, false, false),
            (256 * MIB, true, false, false),
            (512 * MIB, true, true, false),
            (768 * MIB, true, true, false),
            (1024 * MIB, true, true, true),
        ] {
            assert_eq!(has_upload_reserve(commit, true), bake);
            assert_eq!(has_upload_reserve(commit, false), lookahead);
            assert_eq!(has_growth_reserve(commit, false), growth);
        }
    }

    #[test]
    fn either_constraint_enters_pressure_and_both_must_recover() {
        assert!(next_pressure(false, 12 * GIB, 4 * GIB));
        assert!(next_pressure(false, 3 * GIB, 16 * GIB));
        assert!(next_pressure(true, 4 * GIB, 7 * GIB));
        assert!(next_pressure(true, 6 * GIB, 5 * GIB));
        assert!(!next_pressure(true, 5 * GIB, 6 * GIB));
        assert!(!next_pressure(false, 4 * GIB, 5 * GIB));
    }

    #[test]
    fn prefetch_respects_existing_budgets_and_resumes_after_recovery() {
        assert_eq!(prefetch_limit(512 << 20, false, false, true, GIB), 64 << 20);
        assert_eq!(prefetch_limit(512 << 20, false, false, true, GIB - 1), 512 << 20);
        assert_eq!(prefetch_limit(512 << 20, false, false, false, 2 * GIB), 512 << 20);
        assert_eq!(prefetch_limit(0, true, true, false, 0), 0);
        assert_eq!(prefetch_limit(8 << 20, true, true, false, 0), 8 << 20);
        assert_eq!(prefetch_limit(512 << 20, true, false, false, 0), 64 << 20);
        assert_eq!(prefetch_limit(512 << 20, true, true, false, 0), 16 << 20);
        assert_eq!(prefetch_limit(192 << 20, false, false, false, 0), 192 << 20);
    }

    #[test]
    fn commit_valve_triggers_on_low_ram_or_commit_and_respects_cadence() {
        assert!(commit_valve_triggered(GIB, 8 * GIB));
        assert!(commit_valve_triggered(8 * GIB, GIB));
        assert!(!commit_valve_triggered(2 * GIB, 2 * GIB));
        assert!(!commit_valve_triggered(3 * GIB, 8 * GIB));
        assert!(commit_valve_due(1_000, 0, COMMIT_VALVE_CADENCE_MS));
        assert!(!commit_valve_due(4_999, 1_000, COMMIT_VALVE_CADENCE_MS));
        assert!(commit_valve_due(6_000, 1_000, COMMIT_VALVE_CADENCE_MS));
    }
}
