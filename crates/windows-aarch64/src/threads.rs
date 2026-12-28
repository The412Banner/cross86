use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use spin::Mutex;

use crate::{CURRENT_PROCESS, NtClose};

const RUNNING: u8 = 0;
const STOPPING: u8 = 1;
const STOPPED: u8 = 2;
const FINISHED: u8 = 3;

fn matches_process(handle: *mut c_void, compare: impl FnOnce(*mut c_void) -> bool) -> bool {
    handle.is_null() || handle == CURRENT_PROCESS || compare(handle)
}

pub fn is_local_termination(handle: *mut c_void) -> bool {
    matches_process(handle, |handle| unsafe { RtlIsCurrentProcess(handle) != 0 })
}

pub fn confirm_suspended(mut query: impl FnMut() -> i32, exited: impl Fn() -> bool) -> bool {
    (0..4).any(|_| query() == 0 || exited())
}

#[derive(Debug, PartialEq, Eq)]
pub enum ThreadRemoval {
    Missing,
    Removed,
    StateMismatch,
}

struct ThreadRecord<T> {
    id: usize,
    state: usize,
    control: Arc<T>,
}

pub struct ThreadRegistry<T> {
    phase: AtomicU8,
    threads: Mutex<Vec<ThreadRecord<T>>>,
}

impl<T> ThreadRegistry<T> {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            phase: AtomicU8::new(RUNNING),
            threads: Mutex::new(Vec::with_capacity(capacity)),
        }
    }

    pub fn accepting_threads(&self) -> bool {
        self.phase.load(Ordering::Acquire) == RUNNING
    }

    pub fn register(&self, id: usize, state: usize, control: Arc<T>) -> bool {
        if !self.accepting_threads() {
            return false;
        }
        let mut threads = self.threads.lock();
        if !self.accepting_threads() || threads.iter().any(|thread| thread.id == id) {
            return false;
        }
        threads.push(ThreadRecord { id, state, control });
        true
    }

    pub fn control(&self, id: usize) -> Option<Arc<T>> {
        self.threads
            .lock()
            .iter()
            .find(|thread| thread.id == id)
            .map(|thread| Arc::clone(&thread.control))
    }

    pub fn remove(&self, id: usize, state: usize) -> ThreadRemoval {
        let mut threads = self.threads.lock();
        let Some(index) = threads.iter().position(|thread| thread.id == id) else {
            return ThreadRemoval::Missing;
        };
        if threads[index].state != state {
            return ThreadRemoval::StateMismatch;
        }
        let _removed = threads.swap_remove(index);
        drop(threads);
        ThreadRemoval::Removed
    }

    pub fn reap(&self, exited: impl Fn(&T) -> bool, release: impl Fn(usize)) {
        let mut removed = Vec::new();
        {
            let mut threads = if self.accepting_threads() {
                self.threads.lock()
            } else if let Some(threads) = self.threads.try_lock() {
                threads
            } else {
                return;
            };
            let mut index = 0;
            while index < threads.len() {
                if exited(&threads[index].control) {
                    removed.push(threads.swap_remove(index));
                } else {
                    index += 1;
                }
            }
        }
        for record in removed {
            release(record.state);
        }
    }

    fn begin_with(
        &self,
        current: usize,
        yield_thread: impl Fn(),
        stop: impl FnOnce(Vec<Arc<T>>) -> bool,
    ) {
        if self
            .phase
            .compare_exchange(RUNNING, STOPPING, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
            || current == 0
        {
            return;
        }
        for _ in 0..64 {
            let Some(threads) = self.threads.try_lock() else {
                yield_thread();
                continue;
            };
            let targets: Vec<_> = threads
                .iter()
                .filter(|thread| thread.id != current)
                .map(|thread| Arc::clone(&thread.control))
                .collect();
            drop(threads);
            if targets.is_empty() || stop(targets) {
                let _ = self.phase.compare_exchange(
                    STOPPING,
                    STOPPED,
                    Ordering::Release,
                    Ordering::Relaxed,
                );
            }
            return;
        }
    }

    pub fn begin_termination(&self, current: usize, exited: fn(&T) -> bool, suspend: fn(&T) -> bool)
    where
        T: Send + Sync + 'static,
    {
        self.begin_with(
            current,
            || unsafe {
                NtDelayExecution(0, &-10_000);
            },
            |targets| suspend_threads(Suspension::new(targets, exited, suspend)),
        );
    }

    pub fn finish_termination(&self) -> bool {
        self.phase.swap(FINISHED, Ordering::AcqRel) == STOPPED
    }
}

struct Suspension<T> {
    targets: Vec<Arc<T>>,
    exited: fn(&T) -> bool,
    suspend: fn(&T) -> bool,
    next: AtomicUsize,
    stopped: AtomicUsize,
}

impl<T> Suspension<T> {
    fn new(targets: Vec<Arc<T>>, exited: fn(&T) -> bool, suspend: fn(&T) -> bool) -> Self {
        Self {
            targets,
            exited,
            suspend,
            next: AtomicUsize::new(0),
            stopped: AtomicUsize::new(0),
        }
    }

    fn run(&self) {
        while let Some(control) = self.targets.get(self.next.fetch_add(1, Ordering::Relaxed)) {
            if (self.exited)(control) || (self.suspend)(control) || (self.exited)(control) {
                self.stopped.fetch_add(1, Ordering::Release);
            }
        }
    }
}

unsafe extern "system" fn suspend_worker<T>(context: *mut c_void) -> u32 {
    let work = unsafe { Arc::from_raw(context.cast::<Suspension<T>>()) };
    work.run();
    0
}

fn suspend_threads<T: Send + Sync + 'static>(work: Suspension<T>) -> bool {
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const SKIP_THREAD_ATTACH: u32 = 0x02;
    const SKIP_LOADER_INIT: u32 = 0x20;
    const WAIT_INTERVAL: i64 = -2_500_000;
    const STATUS_TIMEOUT: i32 = 0x102;
    const WAIT_ALL: u32 = 0;

    let work = Arc::new(work);
    let mut workers = [ptr::null_mut(); 4];
    let mut count = 0;
    for _ in 0..workers.len() {
        if work.next.load(Ordering::Relaxed) < work.targets.len() {
            let context = Arc::into_raw(Arc::clone(&work));
            let status = unsafe {
                NtCreateThreadEx(
                    &mut workers[count],
                    SYNCHRONIZE,
                    ptr::null(),
                    CURRENT_PROCESS,
                    suspend_worker::<T> as *const c_void,
                    context.cast_mut().cast(),
                    SKIP_THREAD_ATTACH | SKIP_LOADER_INIT,
                    0,
                    0,
                    0,
                    ptr::null_mut(),
                )
            };
            if status < 0 {
                unsafe { drop(Arc::from_raw(context)) };
                if count == 0 {
                    return false;
                }
            } else {
                count += 1;
            }
        }
        let status = unsafe {
            NtWaitForMultipleObjects(count as u32, workers.as_ptr(), WAIT_ALL, 0, &WAIT_INTERVAL)
        };
        if status != STATUS_TIMEOUT {
            break;
        }
    }
    for &worker in &workers[..count] {
        unsafe { NtClose(worker) };
    }
    work.next.store(work.targets.len(), Ordering::Relaxed);
    work.stopped.load(Ordering::Acquire) == work.targets.len()
}

unsafe extern "system" {
    fn RtlIsCurrentProcess(handle: *mut c_void) -> u8;
    fn NtDelayExecution(alertable: u8, interval: *const i64) -> i32;
    fn NtWaitForMultipleObjects(
        count: u32,
        handles: *const *mut c_void,
        wait_type: u32,
        alertable: u8,
        timeout: *const i64,
    ) -> i32;
    fn NtCreateThreadEx(
        thread: *mut *mut c_void,
        access: u32,
        attributes: *const c_void,
        process: *mut c_void,
        start: *const c_void,
        context: *mut c_void,
        flags: u32,
        zero_bits: usize,
        stack_size: usize,
        maximum_stack_size: usize,
        attribute_list: *mut c_void,
    ) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;
    use core::sync::atomic::AtomicBool;

    #[derive(Default)]
    struct Control {
        exited: AtomicBool,
        suspends: AtomicUsize,
    }

    impl Control {
        fn exited(&self) -> bool {
            self.exited.load(Ordering::Acquire)
        }

        fn suspend(&self) -> bool {
            self.suspends.fetch_add(1, Ordering::Relaxed);
            true
        }
    }

    #[test]
    fn process_term_accepts_null_pseudo_and_matching_full_width_handles() {
        let current = 0x1_0000_0040_u64 as *mut c_void;
        let child = 0x40_usize as *mut c_void;
        for handle in [ptr::null_mut(), CURRENT_PROCESS] {
            assert!(matches_process(handle, |_| panic!(
                "unexpected handle query"
            )));
        }
        assert!(matches_process(current, |handle| handle == current));
        assert!(!matches_process(child, |handle| handle == current));
        assert!(!matches_process(current, |_| false));
    }

    #[test]
    fn termination_snapshots_only_peers_and_preserves_handles_during_removal() {
        let registry = ThreadRegistry::with_capacity(4);
        let current = Arc::new(Control::default());
        let live = Arc::new(Control::default());
        let exited = Arc::new(Control::default());
        exited.exited.store(true, Ordering::Release);
        let removed = Arc::new(Control::default());
        let retained = Arc::downgrade(&removed);
        assert!(registry.register(1, 10, current.clone()));
        assert!(registry.register(2, 20, live.clone()));
        assert!(registry.register(3, 30, exited.clone()));
        assert!(registry.register(4, 40, removed));
        assert!(!registry.register(4, 41, live.clone()));
        assert_eq!(registry.remove(4, 41), ThreadRemoval::StateMismatch);
        assert!(registry.accepting_threads());
        registry.begin_with(
            1,
            || panic!(),
            |targets| {
                assert!(registry.threads.try_lock().is_some());
                assert!(!registry.accepting_threads());
                assert!(!registry.register(5, 50, live.clone()));
                assert_eq!(registry.remove(4, 40), ThreadRemoval::Removed);
                assert_eq!(registry.remove(4, 40), ThreadRemoval::Missing);
                assert!(retained.upgrade().is_some());
                let work = Suspension::new(targets, Control::exited, Control::suspend);
                work.run();
                work.run();
                assert_eq!(work.stopped.load(Ordering::Acquire), 3);
                true
            },
        );
        assert!(retained.upgrade().is_none());
        registry.begin_with(1, || panic!(), |_| panic!("duplicate suspension"));
        assert_eq!(current.suspends.load(Ordering::Relaxed), 0);
        assert_eq!(live.suspends.load(Ordering::Relaxed), 1);
        assert_eq!(exited.suspends.load(Ordering::Relaxed), 0);
        assert!(registry.finish_termination());
        assert!(!registry.finish_termination());
        assert!(!registry.accepting_threads());
    }

    #[test]
    fn exited_records_release_once_outside_the_registry_lock() {
        let registry = ThreadRegistry::with_capacity(0);
        let control = Arc::new(Control::default());
        let handle = Arc::downgrade(&control);
        assert!(registry.register(1, 123, control));
        registry.reap(Control::exited, |_| panic!("released live state"));
        let Some(control) = registry.control(1) else {
            panic!("missing thread");
        };
        control.exited.store(true, Ordering::Release);
        drop(control);
        registry.reap(Control::exited, |state| {
            assert!(registry.threads.try_lock().is_some());
            assert_eq!(state, 123);
        });
        assert!(handle.upgrade().is_none());
        registry.reap(Control::exited, |_| panic!("double release"));
        assert!(registry.register(1, 456, Arc::new(Control::default())));
    }

    #[test]
    fn exit_racing_a_failed_suspend_counts_as_stopped_and_other_peers_still_run() {
        let work = Suspension::new((0..3).map(Arc::new).collect(), |id| *id == 1, |id| *id == 2);
        work.run();
        assert_eq!(work.stopped.load(Ordering::Acquire), 2);
        let control = Arc::new(Control::default());
        let work = Suspension::new(alloc::vec![control], Control::exited, |target| {
            target.exited.store(true, Ordering::Release);
            false
        });
        work.run();
        assert_eq!(work.stopped.load(Ordering::Acquire), 1);
    }

    #[test]
    fn a_missing_caller_or_stuck_lock_cannot_hang_termination() {
        for id in [0, 1] {
            let registry = ThreadRegistry::<Control>::with_capacity(0);
            let _lock = registry.threads.lock();
            let yields = Cell::new(0);
            registry.begin_with(id, || yields.set(yields.get() + 1), |_| panic!());
            assert_eq!(yields.get(), if id == 0 { 0 } else { 64 });
            assert!(!registry.accepting_threads());
            assert!(!registry.finish_termination());
        }
    }

    #[test]
    fn context_confirmation_is_bounded_and_stops_on_success_or_exit() {
        let mut attempts = 0;
        assert!(!confirm_suspended(
            || {
                attempts += 1;
                0x103
            },
            || false
        ));
        assert_eq!(attempts, 4);
        assert!(confirm_suspended(|| -1, || true));
        assert!(confirm_suspended(|| 0, || panic!()));
        let mut results = [-1, 0].into_iter();
        assert!(confirm_suspended(|| results.next().unwrap_or(-1), || false));
    }
}
