//! Temporary read-only instrumentation for DIAG 22.7 (`VICTORY_DIAG_22_7=1`).
//!
//! When `VICTORY_DIAG_22_7` is not `1`, every hook reduces to a single
//! `OnceLock<bool>` check.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

/// Returns `true` when `VICTORY_DIAG_22_7=1`.
#[inline]
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_DIAG_22_7").is_some_and(|v| v == "1"))
}

/// Indirect drop reasons.
#[derive(Copy, Clone)]
pub(crate) enum IndirectDrop {
    UnsupportedSig = 0,
    MissingArgs = 1,
    MissingCount = 2,
    SkippedPipeline = 3,
    BuilderOff = 4,
    MissingPipeline = 5,
    UnsupportedKind = 6,
    PipelineMismatch = 7,
    UnmappedArgs = 8,
    UnmappedCount = 9,
    NoHostSignature = 10,
    MeshSkipped = 11,
    NotBounded = 12,
    PrepareFailed = 13,
}

static INDIRECT_DROPS: [AtomicU64; 14] = [const { AtomicU64::new(0) }; 14];
static INDIRECT_TOP: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

#[inline]
pub(crate) fn note_indirect_drop(reason: IndirectDrop, tag: impl FnOnce() -> String) {
    if !enabled() {
        return;
    }
    INDIRECT_DROPS[reason as usize].fetch_add(1, Ordering::Relaxed);
    let key = tag();
    let mut map = INDIRECT_TOP.lock().unwrap_or_else(|e| e.into_inner());
    *map.get_or_insert_with(HashMap::new).entry(key).or_default() += 1;
}

/// Blacklisted pipelines actually requested by draws/dispatches in gameplay.
static BLACKLIST_USED: AtomicU64 = AtomicU64::new(0);
static BLACKLIST_KEYS: Mutex<Option<HashSet<String>>> = Mutex::new(None);

#[cfg(windows)]
#[inline]
pub(crate) fn note_missing_pipeline(this: crate::object::This) {
    if !enabled() {
        return;
    }
    if let Some(key) = crate::pipeline::diag_blacklisted_key(this) {
        BLACKLIST_USED.fetch_add(1, Ordering::Relaxed);
        let mut set = BLACKLIST_KEYS.lock().unwrap_or_else(|e| e.into_inner());
        set.get_or_insert_with(HashSet::new).insert(key);
    }
}

/// Texture skip reasons.
#[derive(Copy, Clone)]
pub(crate) enum TexSkip {
    VramCapBlocked = 0,
    BudgetLimit = 1,
    UnmappedPage = 2,
    InFlight = 3,
    HashBackoff = 4,
    AlreadyHostWritten = 5,
}

static TEX_SKIPS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
static HERO_LEAD_HITS: AtomicU64 = AtomicU64::new(0);

#[inline]
pub(crate) fn note_tex_skip(reason: TexSkip) {
    if !enabled() {
        return;
    }
    TEX_SKIPS[reason as usize].fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub(crate) fn note_hero_lead() {
    if !enabled() {
        return;
    }
    HERO_LEAD_HITS.fetch_add(1, Ordering::Relaxed);
}

/// Emits one `diag_22_7:` summary line (called from the ~5 s host log).
#[cfg(windows)]
pub(crate) fn log_five_seconds(frames: f64) {
    if !enabled() {
        return;
    }
    let frames = frames.max(1.0);

    // 1. Indirect drops (accumulated totals + top 3 tags)
    let id = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]
        .map(|i| INDIRECT_DROPS[i].load(Ordering::Relaxed));
    let top3 = {
        let map = INDIRECT_TOP.lock().unwrap_or_else(|e| e.into_inner());
        let mut entries: Vec<(String, u64)> = map
            .as_ref()
            .map(|m| m.iter().map(|(k, &v)| (k.clone(), v)).collect())
            .unwrap_or_default();
        entries.sort_unstable_by(|a, b| b.1.cmp(&a.1));
        entries
            .into_iter()
            .take(3)
            .map(|(k, v)| format!("{k}:{v}"))
            .collect::<Vec<_>>()
            .join(",")
    };

    // 2. Blacklisted pipelines actually used in gameplay (per-frame + unique keys)
    let bl_used = BLACKLIST_USED.swap(0, Ordering::Relaxed) as f64 / frames;
    let bl_keys = {
        let set = BLACKLIST_KEYS.lock().unwrap_or_else(|e| e.into_inner());
        let mut keys: Vec<String> = set
            .as_ref()
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default();
        keys.sort_unstable();
        keys.join(",")
    };

    // 3. Texture skip reasons + HERO LEAD hits (accumulated totals)
    let ts = [0, 1, 2, 3, 4, 5].map(|i| TEX_SKIPS[i].load(Ordering::Relaxed));
    let hero = HERO_LEAD_HITS.load(Ordering::Relaxed);

    tracing::info!(
        "diag_22_7: indirect_drops[unsupported_sig={} missing_args={} missing_count={} skipped_pipe={} builder_off={} missing_pipe={} unsupported_kind={} pipe_mismatch={} unmapped_args={} unmapped_count={} no_host_sig={} mesh_skipped={} not_bounded={} prepare_failed={} top3=[{}]] blacklist[used_per_frame={:.1} keys=[{}]] tex_skip[vram_cap_blocked={} budget_limit={} unmapped_page={} in_flight={} hash_backoff={} already_host_written={}] hero_lead_hits={}",
        id[0], id[1], id[2], id[3], id[4], id[5], id[6], id[7], id[8], id[9], id[10], id[11], id[12], id[13],
        top3,
        bl_used,
        bl_keys,
        ts[0], ts[1], ts[2], ts[3], ts[4], ts[5],
        hero,
    );
}
