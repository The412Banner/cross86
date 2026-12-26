use super::SmcFaultResult;
use crate::backend::{Backend, CodeValidation, Frontend};
use crate::block::{CompiledUnit, GuestRange};
use crate::cache::{CacheKey, CachedUnit};
use crate::engine::Engine;
use crate::smc::{LockedSmcTracker, SmcTracker};
use crate::telemetry::Cross86Telemetry;
use alloc::{vec, vec::Vec};
use core::sync::atomic::Ordering;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WriteFault {
    Retry,
    Pending,
    Denied,
}

fn unregister_units(tracker: &mut SmcTracker, units: &[CachedUnit]) {
    for cached in units {
        tracker.unregister_block(cached.unit.primary_block().entry_addr());
    }
}

fn open_detached_page(
    tracker: &mut SmcTracker,
    address: u64,
    ranges: &[GuestRange],
    units: &[CachedUnit],
    writable: impl FnOnce() -> bool,
) -> bool {
    let guarded = tracker.is_write_guarded(address);
    let opened = tracker.open_write_page(address, ranges, writable);
    unregister_units(tracker, units);
    opened || (guarded && tracker.restored_write(address).is_some())
}

impl<B, F> Engine<B, F>
where
    B: Backend,
    F: Frontend,
{
    #[inline]
    fn detach_cached_unit(&self, unit: &CompiledUnit) {
        for &entry in unit.primary_entries() {
            self.invalidate_ret_cache_entry(entry.guest_start);
            self.backend.on_block_invalidated(entry);
        }
    }

    #[inline]
    pub(super) fn retire_cached_unit(&self, cached: &CachedUnit) {
        self.detach_cached_unit(&cached.unit);
        if let Some(tracker) = &self.smc_tracker {
            tracker
                .lock()
                .unregister_block(cached.unit.primary_block().entry_addr());
        }
    }

    fn retire_smc_range(&self, units: &[CachedUnit], range: GuestRange) {
        if let Some(tracker) = &self.smc_tracker {
            let mut tracker = tracker.lock();
            unregister_units(&mut tracker, units);
            tracker.forget_code_range(range.start, range.end);
        }
    }

    #[inline]
    pub fn invalidate_all(&self) -> usize {
        self.clear_ret_caches();
        let removed = self.cache.invalidate_all_and_then(
            |unit| self.retire_cached_unit(&unit),
            || {
                if self.reusable_code_non_empty.load(Ordering::Acquire) {
                    let mut reusable = self.reusable_code.lock();
                    reusable.clear();
                    self.reusable_code_non_empty.store(false, Ordering::Release);
                }
                if let Some(ref tracker) = self.smc_tracker {
                    tracker.lock().clear();
                }
            },
        );
        self.invalidate_callret_stacks();
        Cross86Telemetry.increment(&Cross86Telemetry.global_invalidate_requests);
        Cross86Telemetry.add(&Cross86Telemetry.global_invalidate_removed, removed);
        removed
    }

    #[inline]
    pub fn invalidate_guest_range(&self, start: u64, end: u64) -> usize {
        if start >= end {
            return 0;
        }
        let range = GuestRange { start, end };
        let (retired, (), _) = self.cache.detach_selected_guest_ranges(
            || vec![range],
            |unit| self.detach_cached_unit(unit),
            |_, units| {
                if self.reusable_code_non_empty.load(Ordering::Acquire) {
                    let mut reusable = self.reusable_code.lock();
                    reusable.discard(&[range]);
                    self.reusable_code_non_empty
                        .store(!reusable.is_empty(), Ordering::Release);
                }
                if !units.is_empty() {
                    self.invalidate_callret_stacks();
                }
                self.retire_smc_range(units, range);
            },
        );
        let removed = retired.len();
        Cross86Telemetry.increment(&Cross86Telemetry.range_invalidate_requests);
        Cross86Telemetry.add(&Cross86Telemetry.range_invalidate_removed, removed);
        removed
    }

    pub fn invalidate_guest_range_reusable(&self, start: u64, end: u64) -> usize {
        if start >= end {
            return 0;
        }
        let range = GuestRange { start, end };
        let (retired, (), generation) = self.cache.detach_selected_guest_ranges(
            || vec![range],
            |unit| self.detach_cached_unit(unit),
            |_, units| {
                if units.iter().any(|unit| unit.unit.pushes_callret()) {
                    self.invalidate_callret_stacks();
                }
                self.retire_smc_range(units, range);
            },
        );
        let removed = retired.len();
        self.remember_retired_versions(retired, generation);
        Cross86Telemetry.increment(&Cross86Telemetry.range_invalidate_requests);
        Cross86Telemetry.add(&Cross86Telemetry.range_invalidate_removed, removed);
        removed
    }

    /// Query guest permissions without exposing temporary SMC write guards.
    pub fn query_memory_perms(
        &self,
        guest_addr: u64,
    ) -> Result<crate::backend::MemoryPerms, crate::backend::FrontendMemoryError> {
        if let Some(tracker) = &self.smc_tracker {
            return tracker
                .lock()
                .guest_memory_perms(&self.frontend, guest_addr);
        }
        self.frontend.query_memory_perms(guest_addr)
    }

    #[must_use]
    pub fn has_smc_write_guard(&self, guest_addr: u64) -> bool {
        self.smc_tracker
            .as_ref()
            .is_some_and(|tracker| tracker.lock().is_write_guarded(guest_addr))
    }

    pub fn with_smc_tracker<R>(
        &self,
        inspect: impl FnOnce(&crate::smc::SmcTracker) -> R,
    ) -> Option<R> {
        let tracker = self.smc_tracker.as_ref()?.lock();
        Some(inspect(&tracker))
    }

    #[must_use]
    pub fn smc_protect_pending(&self, guest_addr: u64) -> bool {
        self.smc_tracker
            .as_ref()
            .is_some_and(|tracker| tracker.lock().memory_protect_pending(guest_addr))
    }

    pub fn begin_memory_protect(&self, start: u64, end: u64) -> crate::smc::MemoryProtectPrep {
        let Some(tracker) = self.smc_tracker.as_ref() else {
            return crate::smc::MemoryProtectPrep::default();
        };
        if start >= end {
            return crate::smc::MemoryProtectPrep::default();
        }
        let (retired, prep, generation) = self.cache.detach_selected_guest_ranges(
            || {
                tracker
                    .lock_for_guarded()
                    .begin_memory_protect_ranges(start, end)
            },
            |unit| self.detach_cached_unit(unit),
            |_, units| {
                if units.iter().any(|unit| unit.unit.pushes_callret()) {
                    self.invalidate_callret_stacks();
                }
                let mut tracker = tracker.lock_for_write_fault();
                let prep = tracker.restore_memory_protect(start, end);
                unregister_units(&mut tracker, units);
                prep
            },
        );
        self.remember_retired_versions(retired, generation);
        prep
    }

    fn remember_retired_versions(&self, retired: Vec<CachedUnit>, generation: usize) {
        if retired.is_empty() {
            return;
        }
        let _cache_read = self.cache.read_guard();
        let mut reusable = self.reusable_code.lock();
        if self.cache.generation() != generation {
            return;
        }
        for unit in retired {
            if unit.unit.code_version().is_some() {
                reusable.remember(unit);
            }
        }
        self.reusable_code_non_empty
            .store(!reusable.is_empty(), Ordering::Release);
    }

    pub fn end_memory_protect(&self, start: u64, end: u64, succeeded: bool) {
        let Some(tracker) = self.smc_tracker.as_ref() else {
            return;
        };
        if succeeded {
            tracker
                .lock_for_guarded()
                .end_memory_protect(start, end, true);
        } else {
            tracker.lock().end_memory_protect(start, end, false);
        }
    }

    pub fn memory_protection_changed(&self, start: u64, end: u64) {
        if let Some(tracker) = &self.smc_tracker {
            tracker
                .lock_for_guarded()
                .memory_protection_changed(start, end);
        }
    }

    pub fn handle_smc_fault(&self, fault_addr: u64) -> Option<SmcFaultResult> {
        let tracker = self.smc_tracker.as_ref()?;
        let (decision, result) = self.resolve_tracked_write(tracker, fault_addr, false);
        (decision == WriteFault::Retry).then_some(result)
    }

    fn classify_write(&self, state: &SmcTracker, fault_addr: u64) -> WriteFault {
        if self.frontend.is_writable_memory(fault_addr) {
            WriteFault::Retry
        } else if state.memory_protect_pending(fault_addr) {
            WriteFault::Pending
        } else {
            WriteFault::Denied
        }
    }

    pub(super) fn resolve_write_fault(&self, fault_addr: u64) -> WriteFault {
        let Some(tracker) = &self.smc_tracker else {
            return WriteFault::Denied;
        };
        {
            let state = tracker.lock();
            if !state.tracks_write(fault_addr) || state.memory_protect_pending(fault_addr) {
                return self.classify_write(&state, fault_addr);
            }
        }
        self.resolve_tracked_write(tracker, fault_addr, true).0
    }

    fn resolve_tracked_write(
        &self,
        tracker: &LockedSmcTracker,
        fault_addr: u64,
        allow_stale: bool,
    ) -> (WriteFault, SmcFaultResult) {
        self.invalidate_smc_fault_and_then(
            tracker,
            || tracker.lock().write_fault_ranges(fault_addr),
            |state, ranges, units| {
                if !state.tracks_write(fault_addr) || state.memory_protect_pending(fault_addr) {
                    unregister_units(state, units);
                    return if allow_stale {
                        self.classify_write(state, fault_addr)
                    } else {
                        WriteFault::Denied
                    };
                }
                if open_detached_page(state, fault_addr, ranges, units, || {
                    self.frontend.is_writable_memory(fault_addr)
                }) {
                    WriteFault::Retry
                } else {
                    WriteFault::Denied
                }
            },
        )
    }

    pub fn handle_host_write_fault(
        &self,
        fault_addr: u64,
        last_restore: &mut u64,
        mut wait: impl FnMut(),
    ) -> bool {
        let Some(tracker) = &self.smc_tracker else {
            return false;
        };
        for attempt in 0..=64 {
            if attempt != 0 {
                wait();
            }
            let Some(state) = tracker.try_lock() else {
                continue;
            };
            if !state.is_write_guarded(fault_addr) {
                let Some(sequence) = state.restored_write(fault_addr) else {
                    return false;
                };
                if sequence == *last_restore || !self.frontend.is_writable_memory(fault_addr) {
                    return false;
                }
                *last_restore = sequence;
                return true;
            }
            drop(state);
            let handled = self.cache.try_detach_guest_ranges(
                || {
                    let state = tracker.try_lock_for_write_fault()?;
                    if !state.is_write_guarded(fault_addr) {
                        return None;
                    }
                    let ranges = state.write_fault_ranges(fault_addr);
                    Some((state, ranges))
                },
                |mut state, ranges, units| {
                    for unit in units {
                        self.detach_cached_unit(&unit.unit);
                    }
                    if units.iter().any(|unit| unit.unit.pushes_callret()) {
                        self.invalidate_callret_stacks();
                    }
                    let opened =
                        open_detached_page(&mut state, fault_addr, ranges, units, || false);
                    if opened && let Some(sequence) = state.restored_write(fault_addr) {
                        *last_restore = sequence;
                    }
                    opened
                },
            );
            if let Some(handled) = handled {
                return handled;
            }
        }
        false
    }

    pub fn guard_code_write_fault(&self, fault_addr: u64) -> Option<SmcFaultResult> {
        let tracker = self.smc_tracker.as_ref()?;
        let (guarded, result) = self.invalidate_smc_fault_and_then(
            tracker,
            || tracker.lock().code_write_fault_ranges(fault_addr),
            |state, ranges, units| {
                let guarded = state.guard_code_page(fault_addr, ranges);
                unregister_units(state, units);
                guarded
            },
        );
        guarded.then_some(result)
    }

    fn invalidate_smc_fault_and_then<R>(
        &self,
        tracker: &LockedSmcTracker,
        select_ranges: impl FnOnce() -> Vec<GuestRange>,
        transition: impl FnOnce(&mut SmcTracker, &[GuestRange], &[CachedUnit]) -> R,
    ) -> (R, SmcFaultResult) {
        let (retired, decision, generation) = self.cache.detach_selected_guest_ranges(
            select_ranges,
            |unit| self.detach_cached_unit(unit),
            |ranges, units| {
                if units.iter().any(|unit| unit.unit.pushes_callret()) {
                    self.invalidate_callret_stacks();
                }
                transition(&mut tracker.lock_for_write_fault(), ranges, units)
            },
        );
        let removed = retired.len();
        Cross86Telemetry.increment(&Cross86Telemetry.smc_events);
        Cross86Telemetry.add(&Cross86Telemetry.smc_removed, removed);
        self.remember_retired_versions(retired, generation);
        (
            decision,
            SmcFaultResult {
                invalidated: removed,
            },
        )
    }

    pub(super) fn reuse_smc_code(
        &self,
        key: CacheKey,
        validation: CodeValidation,
        generation: usize,
    ) -> bool {
        if !self.reusable_code_non_empty.load(Ordering::Acquire) {
            return false;
        }
        let cached = {
            let _cache_read = self.cache.read_guard();
            if self.cache.generation() != generation {
                return false;
            }
            let mut reusable = self.reusable_code.lock();
            let cached = reusable.take_current(key, &self.frontend, validation);
            self.reusable_code_non_empty
                .store(!reusable.is_empty(), Ordering::Release);
            cached
        };
        let Some(cached) = cached else {
            return false;
        };
        Cross86Telemetry.increment(&Cross86Telemetry.smc_reused);
        let primary = cached.unit.primary_block();
        self.cache
            .publish_unit_with_generation(
                cached.domain,
                cached.unit,
                generation,
                |unit| self.retire_cached_unit(unit),
                |unit| {
                    self.backend.on_block_republished(primary);
                    if let Some(ref tracker) = self.smc_tracker {
                        tracker.register_block(
                            &self.frontend,
                            primary.entry_addr(),
                            &unit.covered_ranges(),
                        );
                    }
                },
            )
            .is_some()
    }

    pub(super) fn handle_code_mismatch(&self, guest_rip: u64) -> bool {
        let Some(tracker) = self.smc_tracker.as_ref() else {
            return false;
        };
        let (retired, matched, generation) = self.cache.detach_selected_guest_ranges(
            || tracker.lock().code_mismatch_ranges(guest_rip),
            |unit| self.detach_cached_unit(unit),
            |ranges, units| {
                if units.iter().any(|unit| unit.unit.pushes_callret()) {
                    self.invalidate_callret_stacks();
                }
                unregister_units(&mut tracker.lock(), units);
                !ranges.is_empty()
            },
        );
        if !matched {
            return false;
        }
        let removed = retired.len();
        Cross86Telemetry.increment(&Cross86Telemetry.code_mismatch_events);
        Cross86Telemetry.add(&Cross86Telemetry.code_mismatch_removed, removed);
        self.remember_retired_versions(retired, generation);
        true
    }
}
