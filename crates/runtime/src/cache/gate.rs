use core::hint::spin_loop;
use core::sync::atomic::{AtomicUsize, Ordering};

const INVALIDATING: usize = 1 << (usize::BITS - 1);

#[derive(Debug, Default)]
pub(super) struct CacheInvalidationLock {
    state: AtomicUsize,
    generation: AtomicUsize,
}

impl CacheInvalidationLock {
    #[must_use]
    #[inline]
    pub(super) fn read(&self) -> CacheReadGuard<'_> {
        loop {
            if self.state.fetch_add(1, Ordering::Acquire) & INVALIDATING == 0 {
                return CacheReadGuard {
                    invalidation_lock: self,
                };
            }
            self.state.fetch_sub(1, Ordering::Release);
            while self.state.load(Ordering::Relaxed) & INVALIDATING != 0 {
                spin_loop();
            }
        }
    }

    #[must_use]
    #[inline]
    pub(super) fn generation(&self) -> usize {
        self.generation.load(Ordering::Acquire)
    }

    #[inline]
    pub(super) fn advance_generation(&self) {
        self.generation.fetch_add(1, Ordering::Release);
    }

    pub(super) fn try_invalidation(&self) -> Option<CacheInvalidationGuard<'_>> {
        self.state
            .compare_exchange(0, INVALIDATING, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        Some(CacheInvalidationGuard {
            invalidation_lock: self,
            advance: false,
        })
    }

    #[must_use]
    pub(super) fn invalidation(&self) -> CacheInvalidationGuard<'_> {
        while self.state.fetch_or(INVALIDATING, Ordering::Acquire) & INVALIDATING != 0 {
            while self.state.load(Ordering::Relaxed) & INVALIDATING != 0 {
                spin_loop();
            }
        }
        while self.state.load(Ordering::Acquire) != INVALIDATING {
            spin_loop();
        }
        CacheInvalidationGuard {
            invalidation_lock: self,
            advance: true,
        }
    }
}

pub(crate) struct CacheReadGuard<'a> {
    invalidation_lock: &'a CacheInvalidationLock,
}

impl Drop for CacheReadGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.invalidation_lock.state.fetch_sub(1, Ordering::Release);
    }
}

pub(super) struct CacheInvalidationGuard<'a> {
    invalidation_lock: &'a CacheInvalidationLock,
    pub(super) advance: bool,
}

impl Drop for CacheInvalidationGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        if self.advance {
            self.invalidation_lock.advance_generation();
        }
        self.invalidation_lock
            .state
            .fetch_and(!INVALIDATING, Ordering::Release);
    }
}
