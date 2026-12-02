//! Fence-safe pool of prelude `(ID3D12CommandAllocator, ID3D12GraphicsCommandList)`
//! pairs (`VICTORY_PRELUDE_POOL`).
//!
//! Instead of retaining one `ID3D12CommandAllocator` (~1 MiB) per live
//! [`super::HostList`], submissions borrow prelude allocators from this pool,
//! record them, and return them tagged with the submission's fence value.
//! An allocator is only reclaimed for `Reset()` once
//! `completed_fence >= alloc_fence`.

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

/// Maximum number of idle preludes kept ready in the pool.
const POOL_CAP: usize = 128;

/// Whether prelude command allocators are shared in the fence-safe pool
/// instead of retained per live `HostList`.
/// Enabled by default; set `VICTORY_PRELUDE_POOL=0` to opt out.
pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PRELUDE_POOL").is_none_or(|v| v != "0"))
}

/// Generic fence-gated pool for GPU objects that cannot be reset or dropped
/// while a submission referencing them is still in flight.
pub(super) struct FencePool<T> {
    ready: Vec<T>,
    in_flight: VecDeque<(u64, T)>,
    cap: usize,
}

impl<T> FencePool<T> {
    pub(super) fn new(cap: usize) -> Self {
        Self {
            ready: Vec::new(),
            in_flight: VecDeque::new(),
            cap,
        }
    }

    /// Moves all in-flight entries with `alloc_fence <= completed_fence` into
    /// `ready` (or drops them if `ready` is already at `cap`).
    pub(super) fn reclaim(&mut self, completed_fence: u64) {
        // D3D12 returns u64::MAX on device removal; never treat it as completed.
        if completed_fence == u64::MAX {
            return;
        }
        while self
            .in_flight
            .front()
            .is_some_and(|(fence, _)| *fence <= completed_fence)
        {
            if let Some((_, item)) = self.in_flight.pop_front() {
                if self.ready.len() < self.cap {
                    self.ready.push(item);
                }
            }
        }
    }

    /// Acquires a ready item, reclaiming completed in-flight items only when
    /// `ready` is empty.
    pub(super) fn acquire(&mut self, completed_fence: impl FnOnce() -> u64) -> Option<T> {
        if let Some(item) = self.ready.pop() {
            return Some(item);
        }
        if !self.in_flight.is_empty() {
            self.reclaim(completed_fence());
            return self.ready.pop();
        }
        None
    }

    /// Returns items used in a submission tagged with `fence`. They will not
    /// be reused or dropped until `completed_fence >= fence`.
    pub(super) fn release(&mut self, fence: u64, items: impl IntoIterator<Item = T>) {
        for item in items {
            self.in_flight.push_back((fence, item));
        }
    }

    pub(super) fn stats(&self) -> (usize, usize) {
        (self.ready.len(), self.in_flight.len())
    }
}

static POOL: Mutex<Option<FencePool<super::Prelude>>> = Mutex::new(None);

/// Acquires an idle prelude from the global pool, querying `completed_fence`
/// only if no already-ready prelude is available.
pub(super) fn acquire(completed_fence: impl FnOnce() -> u64) -> Option<super::Prelude> {
    let mut guard = POOL.lock().unwrap_or_else(|e| e.into_inner());
    let pool = guard.get_or_insert_with(|| FencePool::new(POOL_CAP));
    pool.acquire(completed_fence)
}

/// Releases preludes submitted under `fence` back to the global pool.
pub(super) fn release(fence: u64, items: Vec<super::Prelude>) {
    if items.is_empty() {
        return;
    }
    let mut guard = POOL.lock().unwrap_or_else(|e| e.into_inner());
    let pool = guard.get_or_insert_with(|| FencePool::new(POOL_CAP));
    pool.release(fence, items);
}

/// Non-blocking snapshot of `(ready, in_flight)` counts for telemetry.
pub(super) fn stats() -> (usize, usize) {
    POOL.try_lock()
        .ok()
        .and_then(|g| g.as_ref().map(FencePool::stats))
        .unwrap_or((0, 0))
}

#[cfg(test)]
mod tests {
    use super::FencePool;

    #[test]
    fn reuses_only_after_fence_completes() {
        let mut pool = FencePool::new(8);
        pool.release(5, [101u32, 102]);
        assert_eq!(pool.stats(), (0, 2));

        // Fence 4 has not reached 5 yet -> must not reuse.
        assert_eq!(pool.acquire(|| 4), None);
        assert_eq!(pool.stats(), (0, 2));

        // Fence 5 completed -> both items reclaimed, one returned.
        let first = pool.acquire(|| 5);
        assert!(first == Some(101) || first == Some(102));
        assert_eq!(pool.stats(), (1, 0));

        // Second acquire hits ready without even needing completed_fence.
        let second = pool.acquire(|| panic!("should not query fence when ready is non-empty"));
        assert!(second.is_some() && second != first);
        assert_eq!(pool.stats(), (0, 0));
    }

    #[test]
    fn fifo_ordering_multiple_submissions() {
        let mut pool = FencePool::new(8);
        pool.release(3, [1u32]);
        pool.release(7, [2u32, 3u32]);
        assert_eq!(pool.stats(), (0, 3));

        // Completed 3 -> only fence 3's item is reclaimed.
        assert_eq!(pool.acquire(|| 3), Some(1));
        assert_eq!(pool.stats(), (0, 2));

        // Completed 6 -> fence 7 still in flight.
        assert_eq!(pool.acquire(|| 6), None);
        assert_eq!(pool.stats(), (0, 2));

        // Completed 7 -> fence 7's items are reclaimed.
        assert!(pool.acquire(|| 7).is_some());
        assert_eq!(pool.stats(), (1, 0));
    }

    #[test]
    fn respects_ready_cap() {
        let mut pool = FencePool::new(2);
        pool.release(1, [1u32, 2, 3, 4]);
        pool.reclaim(1);
        assert_eq!(pool.stats(), (2, 0));
    }

    #[test]
    fn device_removed_sentinel_does_not_reclaim() {
        let mut pool = FencePool::new(8);
        pool.release(1, [42u32]);
        assert_eq!(pool.acquire(|| u64::MAX), None);
        assert_eq!(pool.stats(), (0, 1));
    }
}
