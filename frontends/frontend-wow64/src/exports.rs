use alloc::vec::Vec;
use core::ffi::c_void;
use core::mem::MaybeUninit;
use core::ptr;

use spin::Mutex;
use windows_aarch64::memory::allocation_affects_committed_pages;

use crate::abi::{
    ExceptionPointers, Handle, NativeContext, NtStatus, STATUS_INVALID_PARAMETER, STATUS_SUCCESS,
    STATUS_UNSUCCESSFUL, SystemCpuInformation, WOW64_CONTEXT_XSTATE_BIT, WOW64_XSTATE_SIZE,
    Wow64Context, Wow64ExtendedContext, XState, YmmHigh,
};
use crate::{exception, ntdll, process, thread};

const WOW64_TLS_WOW64INFO: usize = 10;
const WOW64_CPUFLAGS_SOFTWARE: u32 = 0x02;
const MEM_DECOMMIT: u32 = 0x4000;
const MEM_RELEASE: u32 = 0x8000;
const PAGE_EXECUTE_MASK: u32 = 0xf0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum MemoryEvent {
    Protect,
    Free,
    Unmap,
}

struct PendingMemoryEvent {
    thread: usize,
    kind: MemoryEvent,
    range: Option<(u64, u64)>,
}

static MEMORY_EVENTS: Mutex<Vec<PendingMemoryEvent>> = Mutex::new(Vec::new());

fn begin_memory_event(kind: MemoryEvent, range: Option<(u64, u64)>) {
    MEMORY_EVENTS.lock().push(PendingMemoryEvent {
        thread: ntdll::current_teb() as usize,
        kind,
        range,
    });
}

fn finish_memory_event(kind: MemoryEvent) -> Option<(u64, u64)> {
    let thread = ntdll::current_teb() as usize;
    let mut events = MEMORY_EVENTS.lock();
    let index = events
        .iter()
        .rposition(|event| event.thread == thread && event.kind == kind)?;
    events.remove(index).range
}

fn memory_range(address: *const c_void, size: usize) -> Option<(u64, u64)> {
    let start = address as u64;
    let end = start.checked_add(size as u64)?;
    (start != 0 && start < end).then_some((start, end))
}

#[unsafe(no_mangle)]
pub extern "C" fn BTCpuProcessInit() {
    let _ = process::initialize();
    let teb = ntdll::current_teb();
    if !teb.is_null() {
        let info = unsafe {
            teb.add(0x1480 + WOW64_TLS_WOW64INFO * core::mem::size_of::<usize>())
                .cast::<*mut u8>()
                .read()
        };
        if !info.is_null() {
            unsafe {
                let flags = info.add(4).cast::<u32>();
                flags.write(flags.read() | WOW64_CPUFLAGS_SOFTWARE);
            }
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn BTCpuProcessTerm(handle: Handle, after: i32, _status: u32) {
    if !windows_aarch64::threads::is_local_termination(handle) {
        return;
    }
    let _defer = thread::defer_suspend();
    let Some(process) = process::get() else {
        return;
    };
    if after == 0 {
        process.begin_termination();
    } else {
        process.finish_termination();
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn BTCpuThreadInit() {
    if let Some(process) = process::get()
        && process.hardware_tso
    {
        let _ = ntdll::enable_hardware_tso();
    }
    if thread::current().is_none() {
        let _ = thread::initialize_current();
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn BTCpuThreadTerm(_thread: Handle, _exit_code: i32) {
    let _defer = thread::defer_suspend();
    if let Some(process) = process::get() {
        process.reap_threads();
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn BTCpuGetBopCode() -> *mut c_void {
    process::initialize().syscall_bop as usize as *mut c_void
}

#[unsafe(no_mangle)]
pub extern "C" fn __wine_get_unix_opcode() -> *mut c_void {
    process::initialize().unix_bop as usize as *mut c_void
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cross86_wow64_simulate(entry_context: *mut NativeContext) {
    let _entry_context = thread::enter_context(entry_context);
    let Some(state) = thread::current() else {
        return;
    };
    state.simulate(entry_context);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn BTCpuGetContext(
    target: Handle,
    _process: Handle,
    _unknown: *mut c_void,
    context: *mut Wow64Context,
) -> NtStatus {
    if context.is_null() {
        return STATUS_UNSUCCESSFUL;
    }
    if ntdll::is_current_thread(target)
        && let Some(state) = thread::current()
    {
        unsafe { state.store(context) };
        return STATUS_SUCCESS;
    }
    unsafe { get_context(context, |output| ntdll::get_thread_context(target, output)) }
}

unsafe fn get_context(
    context: *mut Wow64Context,
    get: impl FnOnce(*mut Wow64Context) -> NtStatus,
) -> NtStatus {
    let flags = unsafe { (*context).context_flags };
    if flags & WOW64_CONTEXT_XSTATE_BIT == 0 {
        return get(context);
    }
    let Some((header, length)) = (unsafe { Wow64Context::xstate(context) }) else {
        return STATUS_INVALID_PARAMETER;
    };
    if length >= size_of::<XState>() {
        return get(context);
    }
    let mut buffer = MaybeUninit::new(Wow64ExtendedContext::new(Wow64Context {
        context_flags: flags,
        ..Wow64Context::default()
    }));
    let native = buffer.as_mut_ptr();
    let xstate = unsafe { ptr::addr_of_mut!((*native).xstate).cast::<u8>() };
    unsafe {
        ptr::copy_nonoverlapping(context, native.cast(), 1);
        ptr::copy_nonoverlapping(header.cast(), xstate, WOW64_XSTATE_SIZE);
    }
    let status = get(native.cast());
    if status >= 0 {
        unsafe {
            ptr::copy_nonoverlapping(native.cast(), context, 1);
            ptr::copy_nonoverlapping(xstate, header.cast_mut().cast(), WOW64_XSTATE_SIZE);
        }
    }
    status
}

unsafe fn set_context(
    context: *const Wow64Context,
    set: impl FnOnce(*const Wow64Context) -> NtStatus,
    apply: impl FnOnce(&Wow64Context, Option<YmmHigh>),
) -> NtStatus {
    let input = unsafe { context.read() };
    let (status, ymm) = if input.context_flags & WOW64_CONTEXT_XSTATE_BIT != 0 {
        let Some((header, length)) = (unsafe { Wow64Context::xstate(context) }) else {
            return STATUS_INVALID_PARAMETER;
        };
        let ymm = unsafe { thread::read_ymm(header) };
        let status = if length <= size_of::<XState>() {
            let mut buffer = Wow64ExtendedContext::new(input);
            unsafe {
                ptr::copy_nonoverlapping(
                    header.cast::<u8>(),
                    ptr::addr_of_mut!(buffer.xstate).cast::<u8>(),
                    length,
                );
            }
            set(buffer.as_ptr())
        } else {
            set(context)
        };
        (status, Some(ymm))
    } else {
        (set(&input), None)
    };
    if status >= 0 {
        apply(&input, ymm);
    }
    status
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn BTCpuSetContext(
    target: Handle,
    _process: Handle,
    _unknown: *mut c_void,
    context: *const Wow64Context,
) -> NtStatus {
    if context.is_null() {
        return STATUS_UNSUCCESSFUL;
    }
    unsafe {
        set_context(
            context,
            |input| ntdll::set_thread_context(target, input),
            |input, ymm| {
                if ntdll::is_current_thread(target)
                    && let Some(state) = thread::current()
                {
                    state.restore_callret();
                    state.load(input, ymm);
                }
            },
        )
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn BTCpuSuspendLocalThread(thread: Handle, count: *mut u32) -> NtStatus {
    thread::suspend(thread, count)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn BTCpuResetToConsistentState(pointers: *mut ExceptionPointers) -> NtStatus {
    let Some(pointers) = (unsafe { pointers.as_ref() }) else {
        return STATUS_SUCCESS;
    };
    let Some(exception_record) = (unsafe { pointers.exception_record.as_mut() }) else {
        return STATUS_SUCCESS;
    };
    let Some(native_context) = (unsafe { pointers.context_record.as_mut() }) else {
        return STATUS_SUCCESS;
    };
    let handled = {
        let _defer = thread::defer_suspend();
        exception::reset(exception_record, native_context)
    };
    if handled {
        unsafe {
            ntdll::continue_execution(native_context);
        }
    }
    STATUS_SUCCESS
}

#[unsafe(no_mangle)]
pub extern "C" fn BTCpuFlushInstructionCache2(address: *const c_void, size: usize) {
    flush_instruction_cache(address, size);
}

#[unsafe(no_mangle)]
pub extern "C" fn BTCpuFlushInstructionCacheHeavy(address: *const c_void, size: usize) {
    flush_instruction_cache(address, size);
}

#[unsafe(no_mangle)]
pub extern "C" fn BTCpuNotifyMemoryDirty(address: *mut c_void, size: usize) {
    let _defer = thread::defer_suspend();
    invalidate(address, size);
}

#[unsafe(no_mangle)]
pub extern "C" fn BTCpuNotifyMemoryAlloc(
    address: *mut c_void,
    size: usize,
    allocation_type: u32,
    _protection: u32,
    after: i32,
    status: u32,
) {
    if after != 0 && status == 0 && allocation_affects_committed_pages(allocation_type) {
        let _defer = thread::defer_suspend();
        let start = address as u64;
        let end = start.saturating_add(size as u64);
        if start < end {
            crate::memory::invalidate_code_range_cache(Some((start, end)));
        }
        invalidate(address, size);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn BTCpuNotifyMemoryProtect(
    address: *mut c_void,
    size: usize,
    protection: u32,
    after: i32,
    status: u32,
) {
    let requested = memory_range(address, size);
    let Some(process) = process::get() else {
        return;
    };
    let _defer = thread::defer_suspend();
    let cross_process =
        thread::current_control().is_some_and(|control| control.is_cross_process_work());
    if after == 0 {
        if !cross_process {
            let pending = requested
                .filter(|&(start, end)| process.engine.begin_memory_protect(start, end).pinned);
            begin_memory_event(MemoryEvent::Protect, pending);
        }
        return;
    }
    let pending = if cross_process {
        if status == 0
            && let Some((start, end)) = requested
        {
            process.engine.memory_protection_changed(start, end);
        }
        None
    } else {
        let pending = finish_memory_event(MemoryEvent::Protect);
        if let Some((start, end)) = pending {
            process.engine.end_memory_protect(start, end, status == 0);
        }
        pending
    };
    if status == 0
        && let Some((start, end)) = requested.or(pending)
    {
        crate::memory::invalidate_code_range_cache(Some((start, end)));
        for (mapping_start, mapping_end) in crate::memory::poison_read_only(start, end) {
            process
                .engine
                .invalidate_guest_range(mapping_start, mapping_end);
        }
        if !cross_process
            && protection & PAGE_EXECUTE_MASK != 0
            && protection & ntdll::PAGE_GUARD == 0
        {
            process.engine.invalidate_guest_range_reusable(start, end);
        } else {
            process.engine.invalidate_guest_range(start, end);
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn BTCpuNotifyMemoryFree(
    address: *mut c_void,
    size: usize,
    free_type: u32,
    after: i32,
    status: u32,
) {
    let _defer = thread::defer_suspend();
    if after == 0 {
        let whole_allocation = size == 0 && free_type & (MEM_DECOMMIT | MEM_RELEASE) != 0;
        let range = if whole_allocation {
            crate::memory::allocation_range(address as u64)
        } else {
            None
        };
        begin_memory_event(MemoryEvent::Free, range);
        return;
    }
    let pending = finish_memory_event(MemoryEvent::Free);
    if status == 0
        && let Some((start, end)) = memory_range(address, size).or(pending).or_else(|| {
            (size == 0 && free_type & MEM_DECOMMIT != 0)
                .then(|| crate::memory::allocation_range(address as u64))
                .flatten()
        })
    {
        retire_mapping(start, end);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn BTCpuNotifyMapViewOfSection(
    _unknown0: *mut c_void,
    address: *mut c_void,
    _unknown1: *mut c_void,
    size: usize,
    _allocation_type: u32,
    _protection: u32,
) -> NtStatus {
    let _defer = thread::defer_suspend();
    let start = address as u64;
    let end = start.saturating_add(size as u64);
    if start < end {
        crate::memory::invalidate_code_range_cache(Some((start, end)));
        crate::memory::remove_read_only(start, end);
    }
    invalidate(address, size);
    STATUS_SUCCESS
}

#[unsafe(no_mangle)]
pub extern "C" fn BTCpuNotifyUnmapViewOfSection(address: *mut c_void, after: i32, status: u32) {
    let _defer = thread::defer_suspend();
    if after == 0 {
        let range = crate::memory::allocation_range(address as u64);
        begin_memory_event(MemoryEvent::Unmap, range);
        if let Some((start, end)) = range {
            crate::memory::invalidate_code_range_cache(Some((start, end)));
            if let Some(process) = process::get() {
                process.engine.invalidate_guest_range(start, end);
            }
        }
        return;
    }
    let pending = finish_memory_event(MemoryEvent::Unmap);
    if status == 0
        && let Some((start, end)) = pending
    {
        retire_mapping(start, end);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn BTCpuNotifyReadFile(
    _handle: Handle,
    _address: *mut c_void,
    _size: usize,
    _after: i32,
    _status: NtStatus,
) {
    // Wine emits this around ordinary file reads; memory-dirty and instruction-
    // cache notifications are the code-invalidation authority.
}

#[unsafe(no_mangle)]
pub extern "system" fn BTCpuIsProcessorFeaturePresent(feature: u32) -> u8 {
    u8::from(process::initialize().processor_info.is_present(feature))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn BTCpuUpdateProcessorInformation(info: *mut SystemCpuInformation) {
    let Some(info) = (unsafe { info.as_mut() }) else {
        return;
    };
    process::initialize().processor_info.update(info);
}

fn invalidate(address: *const c_void, size: usize) {
    let Some(process) = process::get() else {
        return;
    };
    let start = address as u64;
    let end = start.saturating_add(size as u64);
    if start < end {
        process.engine.invalidate_guest_range(start, end);
    }
}

fn retire_mapping(start: u64, end: u64) {
    crate::memory::invalidate_code_range_cache(Some((start, end)));
    crate::memory::remove_read_only(start, end);
    if let Some(process) = process::get() {
        process.engine.memory_protection_changed(start, end);
        process.engine.invalidate_guest_range(start, end);
    }
}

fn flush_instruction_cache(address: *const c_void, size: usize) {
    let _defer = thread::defer_suspend();
    if !address.is_null() {
        invalidate(address, size);
        return;
    }
    crate::memory::invalidate_code_range_cache(None);
    crate::memory::clear_module_metadata();
    if let Some(process) = process::get() {
        process.engine.invalidate_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::{
        ContextEx, WOW64_CONTEXT_INTEGER, WOW64_CONTEXT_XSTATE, XSTATE_MASK_AVX, XStateHeader,
    };

    #[test]
    fn set_context_snapshots_aliased_input_and_forwards_the_full_xstate() {
        for mask in [0, XSTATE_MASK_AVX] {
            let mut area = Wow64ExtendedContext::new(Wow64Context {
                context_flags: WOW64_CONTEXT_INTEGER | WOW64_CONTEXT_XSTATE,
                eax: 0x1234,
                ..Wow64Context::default()
            });
            area.xstate.header.mask = mask;
            area.xstate.ymm.fill([0x77; 16]);
            let original = area.as_mut_ptr();
            let mut applied = false;
            let status = unsafe {
                set_context(
                    original,
                    |native| {
                        assert_ne!(native, original.cast_const());
                        (*original).eax = 0;
                        (*original.cast::<Wow64ExtendedContext>())
                            .xstate
                            .ymm
                            .fill([0; 16]);
                        let Some((header, length)) = Wow64Context::xstate(native) else {
                            panic!("missing native xstate")
                        };
                        assert_eq!(header.addr() % 64, 0);
                        assert_eq!(length, size_of::<XState>());
                        assert_eq!((*header).mask, mask);
                        assert_eq!((*header.cast::<XState>()).ymm[15], [0x77; 16]);
                        assert_eq!((*native).eax, 0x1234);
                        STATUS_SUCCESS
                    },
                    |input, ymm| {
                        applied = true;
                        assert_eq!(input.eax, 0x1234);
                        let byte = if mask == 0 { 0 } else { 0x77 };
                        assert_eq!(ymm, Some([[byte; 16]; 8]));
                    },
                )
            };
            assert_eq!(status, STATUS_SUCCESS);
            assert!(applied);
        }
    }

    #[test]
    fn eight_slot_context_bounds_native_get_and_set() {
        #[repr(C)]
        struct ShortContext {
            context: Wow64Context,
            ex: ContextEx,
            header: XStateHeader,
            ymm: YmmHigh,
            guard: [u8; 16],
        }
        let mut area = ShortContext {
            context: Wow64Context {
                context_flags: WOW64_CONTEXT_XSTATE,
                ..Wow64Context::default()
            },
            ex: ContextEx::default(),
            header: XStateHeader {
                mask: XSTATE_MASK_AVX,
                ..XStateHeader::default()
            },
            ymm: [[0x11; 16]; 8],
            guard: [0xcc; 16],
        };
        area.ex.all.offset = -(size_of::<Wow64Context>() as i32);
        area.ex.all.length = core::mem::offset_of!(ShortContext, guard) as u32;
        area.ex.xstate.offset =
            core::mem::offset_of!(ShortContext, header) as i32 - size_of::<Wow64Context>() as i32;
        area.ex.xstate.length = 0xc0;
        let context = ptr::from_mut(&mut area).cast::<Wow64Context>();
        let status = unsafe {
            set_context(
                context,
                |native| {
                    let state = &(*native.cast::<Wow64ExtendedContext>()).xstate;
                    assert_eq!(state.ymm[..8], [[0x11; 16]; 8]);
                    assert_eq!(state.ymm[8..], [[0; 16]; 8]);
                    STATUS_SUCCESS
                },
                |_, ymm| assert_eq!(ymm, Some([[0x11; 16]; 8])),
            )
        };
        assert_eq!(status, STATUS_SUCCESS);
        let status = unsafe {
            get_context(context, |native| {
                let state = &mut (*native.cast::<Wow64ExtendedContext>()).xstate;
                assert_eq!(state.header.mask, XSTATE_MASK_AVX);
                state.ymm.fill([0x22; 16]);
                STATUS_SUCCESS
            })
        };
        assert_eq!(status, STATUS_SUCCESS);
        assert_eq!(area.ymm, [[0x22; 16]; 8]);
        assert_eq!(area.guard, [0xcc; 16]);
    }

    #[test]
    fn larger_native_xstate_keeps_features_beyond_avx() {
        #[repr(C)]
        struct Extended {
            base: Wow64ExtendedContext,
            feature: [u8; 64],
        }
        let mut area = Extended {
            base: Wow64ExtendedContext::new(Wow64Context {
                context_flags: WOW64_CONTEXT_XSTATE,
                ..Wow64Context::default()
            }),
            feature: [0xab; 64],
        };
        area.base.ex.all.length += 64;
        area.base.ex.xstate.length += 64;
        area.base.xstate.header.mask = XSTATE_MASK_AVX | 0x20;
        area.base.xstate.ymm[7] = [0x33; 16];
        let context = ptr::from_mut(&mut area).cast::<Wow64Context>();
        let status = unsafe {
            set_context(
                context,
                |native| {
                    assert_eq!(native, context.cast_const());
                    assert_eq!((*native.cast::<Extended>()).feature, [0xab; 64]);
                    (*context.cast::<Extended>()).base.xstate.ymm[7] = [0; 16];
                    STATUS_SUCCESS
                },
                |_, ymm| assert_eq!(ymm.map(|values| values[7]), Some([0x33; 16])),
            )
        };
        assert_eq!(status, STATUS_SUCCESS);
        let status = unsafe {
            get_context(context, |native| {
                assert_eq!(native, context);
                STATUS_SUCCESS
            })
        };
        assert_eq!(status, STATUS_SUCCESS);
    }

    #[test]
    fn native_failure_and_invalid_extensions_do_not_apply_partial_input() {
        let plain = Wow64Context {
            context_flags: WOW64_CONTEXT_INTEGER,
            ..Wow64Context::default()
        };
        let status = unsafe {
            set_context(
                &plain,
                |_| STATUS_UNSUCCESSFUL,
                |_, _| panic!("applied failed set"),
            )
        };
        assert_eq!(status, STATUS_UNSUCCESSFUL);
        let mut area = Wow64ExtendedContext::new(Wow64Context {
            context_flags: WOW64_CONTEXT_XSTATE,
            ..Wow64Context::default()
        });
        area.ex.xstate.length = 0xbf;
        let mut missing_arch = Wow64Context {
            context_flags: WOW64_CONTEXT_XSTATE_BIT,
            ..Wow64Context::default()
        };
        for context in [area.as_mut_ptr(), ptr::from_mut(&mut missing_arch)] {
            let status = unsafe {
                set_context(
                    context,
                    |_| panic!("invalid native set"),
                    |_, _| panic!("invalid load"),
                )
            };
            assert_eq!(status, STATUS_INVALID_PARAMETER);
            let status = unsafe { get_context(context, |_| panic!("invalid native get")) };
            assert_eq!(status, STATUS_INVALID_PARAMETER);
        }
    }
}
