use core::hint::spin_loop;

use backend_aarch64::{FaultAction, FaultKind, HostFaultKind, MachineState};
use runtime::context::GuestContext;
use runtime::execution::{ExitRecord, ExitTag};
use runtime::fault::{ExceptionCause, SynchronousFault, TrapVector};

use crate::abi::{ExceptionRecord, NativeContext, SimulationFrame};
use crate::{process, thread};

const EXCEPTION_ACCESS_VIOLATION: u32 = 0xc000_0005;
const EXCEPTION_IN_PAGE_ERROR: u32 = 0xc000_0006;
const EXCEPTION_ARRAY_BOUNDS_EXCEEDED: u32 = 0xc000_008c;
const EXCEPTION_BREAKPOINT: u32 = 0x8000_0003;
const EXCEPTION_DATATYPE_MISALIGNMENT: u32 = 0x8000_0002;
const STATUS_GUARD_PAGE_VIOLATION: u32 = 0x8000_0001;
const EXCEPTION_FLT_DENORMAL_OPERAND: u32 = 0xc000_008d;
const EXCEPTION_FLT_DIVIDE_BY_ZERO: u32 = 0xc000_008e;
const EXCEPTION_FLT_INEXACT_RESULT: u32 = 0xc000_008f;
const EXCEPTION_FLT_INVALID_OPERATION: u32 = 0xc000_0090;
const EXCEPTION_FLT_OVERFLOW: u32 = 0xc000_0091;
const EXCEPTION_FLT_STACK_CHECK: u32 = 0xc000_0092;
const EXCEPTION_FLT_UNDERFLOW: u32 = 0xc000_0093;
const EXCEPTION_ILLEGAL_INSTRUCTION: u32 = 0xc000_001d;
const EXCEPTION_INT_DIVIDE_BY_ZERO: u32 = 0xc000_0094;
const EXCEPTION_INT_OVERFLOW: u32 = 0xc000_0095;
const EXCEPTION_PRIV_INSTRUCTION: u32 = 0xc000_0096;
const STATUS_ASSERTION_FAILURE: u32 = 0xc000_0420;
const EXCEPTION_STACK_OVERFLOW: u32 = 0xc000_00fd;
const EXCEPTION_SINGLE_STEP: u32 = 0x8000_0004;
const EXCEPTION_READ_FAULT: usize = 0;
const EXCEPTION_WRITE_FAULT: usize = 1;
const EXCEPTION_EXECUTE_FAULT: usize = 8;
const INTERRUPT_POLL: u32 = 0xd420_0000 | (0xcafe << 5);

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct HostException {
    pub code: u32,
    pub number_parameters: u32,
    pub information: [usize; 15],
}

impl HostException {
    pub fn from_memory_fault(exception: &ExceptionRecord, write: bool) -> Self {
        let mut information = exception.exception_information;
        let mut number_parameters = exception.number_parameters.min(15);
        if matches!(
            exception.exception_code,
            EXCEPTION_ACCESS_VIOLATION
                | STATUS_GUARD_PAGE_VIOLATION
                | EXCEPTION_STACK_OVERFLOW
                | EXCEPTION_IN_PAGE_ERROR
        ) {
            number_parameters = number_parameters.max(2);
            information[0] = if write {
                EXCEPTION_WRITE_FAULT
            } else {
                EXCEPTION_READ_FAULT
            };
        }
        Self {
            code: exception.exception_code,
            number_parameters,
            information,
        }
    }
}

struct NativeMachine<'a> {
    context: &'a NativeContext,
}

impl MachineState for NativeMachine<'_> {
    fn gpr(&self, index: u8) -> Option<u64> {
        self.context.x.get(index as usize).copied()
    }

    fn pstate(&self) -> Option<u64> {
        Some(u64::from(self.context.cpsr))
    }

    fn fpsr(&self) -> Option<u32> {
        Some(self.context.fpsr)
    }

    fn stack_pointer(&self) -> Option<u64> {
        Some(self.context.sp)
    }

    fn vector(&self, index: u8) -> Option<[u8; 16]> {
        self.context.v.get(index as usize).copied()
    }

    fn memory_u64(&self, address: u64) -> Option<u64> {
        (address != 0).then(|| unsafe { (address as *const u64).read_unaligned() })
    }
}

fn native_write_address(exception: &ExceptionRecord) -> Option<u64> {
    let address = exception.exception_information[1] as u64;
    (exception.exception_code == EXCEPTION_ACCESS_VIOLATION
        && exception.exception_flags & 1 == 0
        && (2..=15).contains(&exception.number_parameters)
        && exception.exception_information[0] == EXCEPTION_WRITE_FAULT
        && address != 0
        && address <= u64::from(u32::MAX))
    .then_some(address)
}

fn recover_callret_guard(
    exception: &ExceptionRecord,
    native: &mut NativeContext,
    state: &mut thread::ThreadState,
) -> bool {
    exception.exception_code == EXCEPTION_ACCESS_VIOLATION
        && exception.number_parameters >= 2
        && exception.exception_information[0] == EXCEPTION_WRITE_FAULT
        && crate::callret::recover_guard_fault(
            &mut state.context,
            &mut native.x[usize::from(backend_aarch64::CALLRET_SP)],
            exception.exception_information[1] as u64,
        )
}

pub fn reset(exception: &ExceptionRecord, native: &mut NativeContext) -> bool {
    reset_with(
        exception,
        native,
        core::ptr::addr_of!(cross86_wow64_resume) as u64,
        reset_host_fault,
    )
}

fn reset_with(
    exception: &ExceptionRecord,
    native: &mut NativeContext,
    resume_pc: u64,
    host_fault: impl FnOnce(&ExceptionRecord, &mut NativeContext) -> bool,
) -> bool {
    native.pc != resume_pc && host_fault(exception, native)
}

fn reset_host_fault(exception: &ExceptionRecord, native: &mut NativeContext) -> bool {
    let Some(process) = process::get() else {
        return false;
    };
    let Some(state) = thread::current() else {
        return false;
    };
    if recover_callret_guard(exception, native, state) {
        return true;
    }
    let fault_kind = if exception.exception_code == EXCEPTION_DATATYPE_MISALIGNMENT {
        HostFaultKind::Alignment
    } else {
        HostFaultKind::Access
    };

    let state_pc = loop {
        let action = process.backend.resolve_fault(
            native.pc,
            fault_kind,
            &NativeMachine { context: native },
        );
        match action {
            FaultAction::Redirect { host_pc } => {
                native.pc = host_pc;
                return true;
            }
            FaultAction::Emulated {
                host_pc,
                register,
                value,
            } => {
                if let Some(target) = native.x.get_mut(usize::from(register)) {
                    *target = value;
                }
                native.pc = host_pc;
                return true;
            }
            FaultAction::Recover { state_pc } => break state_pc,
            FaultAction::Busy => spin_loop(),
            FaultAction::Unhandled => {
                if matches!(
                    exception.exception_code,
                    EXCEPTION_BREAKPOINT | EXCEPTION_ILLEGAL_INSTRUCTION
                ) && unsafe { (native.pc as *const u32).read() } == INTERRUPT_POLL
                {
                    let machine = NativeMachine { context: native };
                    let Ok(Some(site)) =
                        process
                            .backend
                            .recover_signal(native.pc, &machine, &mut state.context)
                    else {
                        return false;
                    };
                    state.context.runtime.exit =
                        ExitRecord::with_tag_rip(ExitTag::Debug, state.context.rip);
                    native.pc = site.host_return;
                    return true;
                }
                return native_write_address(exception).is_some_and(|address| {
                    process.engine.handle_host_write_fault(
                        address,
                        &mut state.last_smc_restore,
                        || crate::ntdll::delay(0),
                    )
                });
            }
        }
    };

    let machine = NativeMachine { context: native };
    let Ok(Some(site)) = process
        .backend
        .recover_fault(state_pc, &machine, &mut state.context)
    else {
        return false;
    };

    if exception.exception_code == EXCEPTION_ACCESS_VIOLATION
        && exception.number_parameters >= 2
        && matches!(site.kind, FaultKind::Memory { write: true, .. })
    {
        let fault_address = exception.exception_information[1] as u64;
        state.host_exception = None;
        state.context.runtime.exit = ExitRecord::with_tag_rip(ExitTag::WriteFault, site.guest_ip);
        state.context.runtime.exit.arg0 = fault_address;
        state.context.runtime.fault =
            SynchronousFault::with_cause(TrapVector::Pf, ExceptionCause::MemoryProtection, 0b111);
        native.pc = site.host_return;
        return true;
    }

    state.context.runtime.exit = ExitRecord::with_tag_rip(ExitTag::Trap, site.guest_ip);
    state.context.runtime.fault = match site.kind {
        FaultKind::Memory { write, .. } => {
            state.host_exception = Some(HostException::from_memory_fault(exception, write));
            state.context.runtime.exit.arg0 = exception.exception_information[1] as u64;
            SynchronousFault::with_cause(
                TrapVector::Pf,
                ExceptionCause::MemoryProtection,
                1 | (u16::from(write) << 1) | (1 << 2),
            )
        }
        FaultKind::Trap(fault) => {
            state.host_exception = None;
            fault
        }
    };
    native.pc = site.host_return;
    true
}

pub(crate) fn is_debug_service_trap(fault: SynchronousFault) -> bool {
    fault.trap_vector() == Some(TrapVector::Gp)
        && fault.error_code & 7 == 2
        && fault.error_code >> 3 == 0x2d
}

fn is_fast_fail(fault: SynchronousFault) -> bool {
    fault.trap_vector() == Some(TrapVector::Gp) && fault.error_code == (0x29 << 3) | 2
}

fn raise_fast_fail(entry: &mut SimulationFrame, context: &GuestContext) -> ! {
    const STATUS_STACK_BUFFER_OVERRUN: u32 = 0xc000_0409;
    let record = entry.record.write(ExceptionRecord::default());
    record.exception_code = STATUS_STACK_BUFFER_OVERRUN;
    record.exception_flags = 1;
    record.exception_address = context.rip as *mut core::ffi::c_void;
    record.number_parameters = 1;
    record.exception_information[0] = context.gpr[1] as u32 as usize;
    let wow64 = crate::ntdll::find_module(b"wow64.dll");
    let raise = if wow64.is_null() {
        core::ptr::null_mut()
    } else {
        crate::ntdll::find_export(wow64, c"Wow64RaiseException")
    };
    if !raise.is_null() {
        let raise: unsafe extern "system" fn(i32, *mut ExceptionRecord) -> i32 =
            unsafe { core::mem::transmute(raise) };
        unsafe { raise(0x29, record) };
    } else {
        let mut native = entry.native;
        unsafe { NtRaiseException(record, &mut native, 0) };
    }
    crate::ntdll::terminate_process(STATUS_STACK_BUFFER_OVERRUN)
}

unsafe extern "system" {
    static cross86_wow64_resume: u8;
    fn NtRaiseException(
        record: *mut ExceptionRecord,
        context: *mut NativeContext,
        first_chance: i32,
    ) -> i32;
}

pub(crate) fn raise_guest_fault(
    entry: &mut SimulationFrame,
    context: &mut GuestContext,
    host_exception: Option<HostException>,
) -> ! {
    if is_fast_fail(context.runtime.fault) {
        context.runtime.fault = Default::default();
        raise_fast_fail(entry, context);
    }
    let record = take_guest_exception(context, host_exception);
    let code = dispatch_guest_exception(entry, record, |record, native, first_chance| unsafe {
        NtRaiseException(record, native, first_chance)
    });
    crate::ntdll::terminate_process(code)
}

fn take_guest_exception(
    context: &mut GuestContext,
    host_exception: Option<HostException>,
) -> ExceptionRecord {
    let mut record = ExceptionRecord::default();
    publish_guest_exception(&mut record, context, host_exception);
    context.runtime.fault = Default::default();
    record
}

fn dispatch_guest_exception(
    entry: &mut SimulationFrame,
    record: ExceptionRecord,
    raise: impl FnOnce(&mut ExceptionRecord, &mut NativeContext, i32) -> i32,
) -> u32 {
    let record = entry.record.write(record);
    let mut native = entry.native;
    raise(record, &mut native, 1);
    record.exception_code
}

fn publish_guest_exception(
    record: &mut ExceptionRecord,
    context: &GuestContext,
    host_exception: Option<HostException>,
) {
    record.exception_flags = 0;
    if let Some(host) = host_exception {
        record.exception_code = host.code;
        record.exception_address = context.rip as usize as *mut core::ffi::c_void;
        record.number_parameters = host.number_parameters;
        record.exception_information = host.information;
        return;
    }
    let fault = context.runtime.fault;
    let vector = fault.trap_vector().unwrap_or(TrapVector::Ud);
    let address = match vector {
        TrapVector::Bp => context.rip.wrapping_sub(1),
        _ => context.rip,
    };
    record.exception_address = address as usize as *mut core::ffi::c_void;
    record.number_parameters = 0;
    record.exception_information = [0; 15];
    record.exception_code = match vector {
        TrapVector::De => EXCEPTION_INT_DIVIDE_BY_ZERO,
        TrapVector::Db => EXCEPTION_SINGLE_STEP,
        TrapVector::Bp => {
            record.number_parameters = 1;
            record.exception_information[0] = 0;
            EXCEPTION_BREAKPOINT
        }
        TrapVector::Of => EXCEPTION_INT_OVERFLOW,
        TrapVector::Br => EXCEPTION_ARRAY_BOUNDS_EXCEEDED,
        TrapVector::Ud => EXCEPTION_ILLEGAL_INSTRUCTION,
        TrapVector::Ss => EXCEPTION_STACK_OVERFLOW,
        TrapVector::Gp => {
            if fault.error_code & 7 == 2 && fault.error_code >> 3 == 0x2c {
                STATUS_ASSERTION_FAILURE
            } else if is_debug_service_trap(fault) {
                record.number_parameters = 1;
                record.exception_information[0] = context.gpr[0] as u32 as usize;
                EXCEPTION_BREAKPOINT
            } else {
                EXCEPTION_PRIV_INSTRUCTION
            }
        }
        TrapVector::Pf => {
            record.number_parameters = 2;
            let access = if fault.error_code & (1 << 1) != 0 {
                EXCEPTION_WRITE_FAULT
            } else if fault.error_code & (1 << 4) != 0 {
                EXCEPTION_EXECUTE_FAULT
            } else {
                EXCEPTION_READ_FAULT
            };
            record.exception_information[0] = access;
            record.exception_information[1] =
                if access == EXCEPTION_EXECUTE_FAULT && context.runtime.exit.arg0 == 0 {
                    context.rip as usize
                } else {
                    context.runtime.exit.arg0 as usize
                };
            EXCEPTION_ACCESS_VIOLATION
        }
        TrapVector::Mf => match fault.exception_cause() {
            Some(ExceptionCause::Unspecified) | None => EXCEPTION_FLT_STACK_CHECK,
            cause => floating_exception(cause),
        },
        TrapVector::Ac => EXCEPTION_DATATYPE_MISALIGNMENT,
        TrapVector::Xm => floating_exception(fault.exception_cause()),
    };
}

fn floating_exception(cause: Option<ExceptionCause>) -> u32 {
    match cause {
        Some(ExceptionCause::FloatingDivideByZero) => EXCEPTION_FLT_DIVIDE_BY_ZERO,
        Some(ExceptionCause::FloatingOverflow) => EXCEPTION_FLT_OVERFLOW,
        Some(ExceptionCause::FloatingUnderflow) => EXCEPTION_FLT_UNDERFLOW,
        Some(ExceptionCause::FloatingInexact) => EXCEPTION_FLT_INEXACT_RESULT,
        Some(ExceptionCause::FloatingDenormal) => EXCEPTION_FLT_DENORMAL_OPERAND,
        Some(ExceptionCause::FloatingInvalid | ExceptionCause::Unspecified) | None => {
            EXCEPTION_FLT_INVALID_OPERATION
        }
        Some(
            ExceptionCause::DebugBreakpoint
            | ExceptionCause::DebugSingleStep
            | ExceptionCause::MemoryUnmapped
            | ExceptionCause::MemoryProtection
            | ExceptionCause::MemoryAlignment
            | ExceptionCause::MemoryAddress
            | ExceptionCause::MemoryObject,
        ) => EXCEPTION_FLT_DENORMAL_OPERAND,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::MaybeUninit;

    const RESUME_PC: u64 = 0x1_8000_1010;

    fn simulation_frame(sp: u64) -> SimulationFrame {
        SimulationFrame {
            native: NativeContext {
                context_flags: 0x0040_0007,
                cpsr: 0x6000_0000,
                x: core::array::from_fn(|i| 0x100 + i as u64),
                sp,
                pc: RESUME_PC,
                v: core::array::from_fn(|i| [i as u8; 16]),
                fpcr: 0x100_0000,
                fpsr: 0x10,
                debug: MaybeUninit::uninit(),
            },
            record: MaybeUninit::uninit(),
        }
    }

    #[test]
    fn first_chance_dispatch_clears_the_fault_and_preserves_the_captured_context() {
        let mut entry = simulation_frame(0);
        entry.native.sp = core::ptr::from_ref(&entry) as u64 - 0x10;
        let saved = entry.native;
        let mut context = GuestContext::default();
        context.guest.rip = 0x401001;
        context.runtime.fault = SynchronousFault::exception(TrapVector::Bp);
        let record = take_guest_exception(&mut context, None);
        let code = dispatch_guest_exception(&mut entry, record, |record, native, first_chance| {
            assert_eq!(first_chance, 1);
            assert_eq!(context.runtime.fault, SynchronousFault::default());
            assert_eq!(record.exception_code, EXCEPTION_BREAKPOINT);
            assert_eq!(record.exception_address as usize, 0x401000);
            assert_eq!(record.number_parameters, 1);
            assert_eq!(record.exception_flags, 0);
            assert!(record.exception_record.is_null());
            assert_eq!(core::ptr::from_ref(record) as u64, saved.sp + 0x3a0);
            assert_eq!((native.pc, native.sp), (saved.pc, saved.sp));
            assert_eq!(native.context_flags, saved.context_flags);
            assert_eq!(native.cpsr, saved.cpsr);
            assert_eq!(native.x, saved.x);
            assert_eq!(native.v, saved.v);
            assert_eq!((native.fpcr, native.fpsr), (saved.fpcr, saved.fpsr));
            native.pc = 0;
            native.sp = 0;
            native.x[29] = 0;
            native.v[31] = [0; 16];
            crate::abi::STATUS_UNSUCCESSFUL
        });
        assert_eq!(code, EXCEPTION_BREAKPOINT);
        assert_eq!((entry.native.pc, entry.native.sp), (saved.pc, saved.sp));
        assert_eq!(entry.native.x, saved.x);
        assert_eq!(entry.native.v, saved.v);
    }

    #[test]
    fn guest_write_violations_bypass_host_recovery_only_at_the_resume_pc() {
        let mut entry = simulation_frame(0x8000);
        let mut context = GuestContext::default();
        context.guest.rip = 0x401000;
        context.runtime.exit.arg0 = 0x01ab_0808;
        context.runtime.fault = SynchronousFault::exception_with_code(TrapVector::Pf, 0b110);
        let record = take_guest_exception(&mut context, None);
        dispatch_guest_exception(&mut entry, record, |record, native, _| {
            assert_eq!(native_write_address(record), Some(0x01ab_0808));
            assert!(!reset_with(record, native, RESUME_PC, |_, _| {
                panic!("guest write reached host recovery")
            }));
            assert_eq!(native.pc, RESUME_PC);
            native.pc += 4;
            assert!(reset_with(record, native, RESUME_PC, |record, _| {
                native_write_address(record) == Some(0x01ab_0808)
            }));
            0
        });
    }

    #[test]
    fn nested_dispatch_keeps_records_and_stack_pointers_separate() {
        let mut outer = simulation_frame(0x8000);
        let mut inner = simulation_frame(0x6000);
        let mut context = GuestContext::default();
        context.guest.rip = 0x401000;
        context.runtime.fault = SynchronousFault::exception(TrapVector::De);
        let record = take_guest_exception(&mut context, None);
        dispatch_guest_exception(&mut outer, record, |outer_record, outer_native, _| {
            context.rip = 0x402000;
            context.runtime.fault = SynchronousFault::exception(TrapVector::Pf);
            let mut host = ExceptionRecord {
                exception_code: EXCEPTION_ACCESS_VIOLATION,
                number_parameters: 2,
                ..ExceptionRecord::default()
            };
            host.exception_information[1] = 0x10000;
            let host = HostException::from_memory_fault(&host, true);
            let record = take_guest_exception(&mut context, Some(host));
            dispatch_guest_exception(&mut inner, record, |record, native, first_chance| {
                assert_eq!(first_chance, 1);
                assert_eq!(native.sp, 0x6000);
                assert_eq!(record.exception_address as usize, 0x402000);
                assert_eq!(native_write_address(record), Some(0x10000));
                assert!(!reset_with(record, native, RESUME_PC, |_, _| {
                    panic!("nested guest write reached host recovery")
                }));
                0
            });
            assert_eq!(outer_record.exception_code, EXCEPTION_INT_DIVIDE_BY_ZERO);
            assert_eq!(outer_record.exception_address as usize, 0x401000);
            assert_eq!(outer_native.sp, 0x8000);
            assert!(!reset_with(
                outer_record,
                outer_native,
                RESUME_PC,
                |_, _| { panic!("outer exception reached host recovery") }
            ));
            0
        });
    }

    #[test]
    fn repeated_continuations_reuse_the_same_stack_and_fresh_record() {
        let mut entry = simulation_frame(0x8000);
        let mut context = GuestContext::default();
        for i in 0..2048 {
            context.rip = 0x401000 + i;
            context.runtime.fault = SynchronousFault::exception(TrapVector::Ud);
            let record = take_guest_exception(&mut context, None);
            dispatch_guest_exception(&mut entry, record, |record, native, first_chance| {
                assert_eq!(first_chance, 1);
                assert_eq!(context.runtime.fault, SynchronousFault::default());
                assert_eq!(record.exception_code, EXCEPTION_ILLEGAL_INSTRUCTION);
                assert_eq!(record.exception_address as u64, context.rip);
                assert_eq!(record.exception_flags, 0);
                assert_eq!((native.pc, native.sp), (RESUME_PC, 0x8000));
                assert!(!reset_with(record, native, RESUME_PC, |_, _| {
                    panic!("repeated exception reached host recovery")
                }));
                record.exception_flags = 1;
                native.sp -= 0x470;
                0
            });
        }
    }

    #[test]
    fn only_continuable_write_violations_can_reopen_native_pages() {
        let mut exception = ExceptionRecord {
            exception_code: EXCEPTION_ACCESS_VIOLATION,
            number_parameters: 2,
            ..ExceptionRecord::default()
        };
        exception.exception_information[1] = 0x01ab_0808;
        for access in [0, 8] {
            exception.exception_information[0] = access;
            assert_eq!(native_write_address(&exception), None);
        }
        exception.exception_information[0] = EXCEPTION_WRITE_FAULT;
        assert_eq!(native_write_address(&exception), Some(0x01ab_0808));
        exception.number_parameters = 1;
        assert_eq!(native_write_address(&exception), None);
        exception.number_parameters = 2;
        exception.exception_flags = 1;
        assert_eq!(native_write_address(&exception), None);
        exception.exception_flags = 0;
        exception.exception_code = STATUS_GUARD_PAGE_VIOLATION;
        assert_eq!(native_write_address(&exception), None);
    }

    #[test]
    fn denied_write_reports_the_store_address_and_guest_instruction() {
        let mut context = GuestContext::default();
        context.guest.rip = 0x0040_1786;
        context.runtime.exit = ExitRecord::with_tag_rip(ExitTag::WriteFault, context.rip);
        context.runtime.exit.arg0 = 0x01ab_0808;
        context.runtime.fault =
            SynchronousFault::with_cause(TrapVector::Pf, ExceptionCause::MemoryProtection, 0b111);
        let record = take_guest_exception(&mut context, None);
        assert_eq!(record.exception_code, EXCEPTION_ACCESS_VIOLATION);
        assert_eq!(record.exception_address as usize, 0x0040_1786);
        assert_eq!(record.number_parameters, 2);
        assert_eq!(&record.exception_information[..2], &[1, 0x01ab_0808]);
    }

    #[test]
    fn preserves_stack_overflow_and_guard_page_host_exceptions() {
        let mut context = GuestContext::default();
        context.guest.rip = 0x1000_4321;

        for (code, write, addr) in [
            (EXCEPTION_STACK_OVERFLOW, true, 0x0003_1e20_usize),
            (STATUS_GUARD_PAGE_VIOLATION, false, 0x0040_0000_usize),
            (EXCEPTION_IN_PAGE_ERROR, false, 0x0050_1000_usize),
        ] {
            let mut incoming = ExceptionRecord {
                exception_code: code,
                number_parameters: if code == EXCEPTION_IN_PAGE_ERROR {
                    3
                } else {
                    2
                },
                ..ExceptionRecord::default()
            };
            incoming.exception_information[0] = usize::from(!write);
            incoming.exception_information[1] = addr;
            incoming.exception_information[2] = 0xc000_009c;

            let host = HostException::from_memory_fault(&incoming, write);
            context.runtime.fault = SynchronousFault::exception(TrapVector::Pf);
            let out = take_guest_exception(&mut context, Some(host));

            assert_eq!(context.runtime.fault, SynchronousFault::default());
            assert_eq!(out.exception_code, code);
            assert_eq!(out.exception_address as usize, 0x1000_4321);
            assert_eq!(out.exception_information[0], usize::from(write));
            assert_eq!(out.exception_information[1], addr);
            if code == EXCEPTION_IN_PAGE_ERROR {
                assert_eq!(out.number_parameters, 3);
                assert_eq!(out.exception_information[2], 0xc000_009c);
            }
        }
    }

    #[test]
    fn generated_execute_page_fault_reports_execute_access_and_rip() {
        let mut context = GuestContext::default();
        context.guest.rip = 0x1234_5678;
        context.runtime.exit = ExitRecord::with_tag_rip(ExitTag::Trap, context.rip);
        context.runtime.fault =
            SynchronousFault::with_cause(TrapVector::Pf, ExceptionCause::MemoryProtection, 1 << 4);

        let out = take_guest_exception(&mut context, None);

        assert_eq!(out.exception_code, EXCEPTION_ACCESS_VIOLATION);
        assert_eq!(out.number_parameters, 2);
        assert_eq!(out.exception_information[0], EXCEPTION_EXECUTE_FAULT);
        assert_eq!(out.exception_information[1], 0x1234_5678);
    }

    #[test]
    fn generated_int2c_and_int2d_map_to_assertion_and_breakpoint() {
        let mut context = GuestContext::default();
        context.guest.rip = 0x2000;
        context.runtime.fault = SynchronousFault::with_cause(
            TrapVector::Gp,
            ExceptionCause::Unspecified,
            (0x2c << 3) | 2,
        );
        let out = take_guest_exception(&mut context, None);
        assert_eq!(out.exception_code, STATUS_ASSERTION_FAILURE);
        assert_eq!(out.exception_address as usize, 0x2000);
        assert_eq!(out.number_parameters, 0);

        context.rip = 0x2003;
        context.gpr[0] = 0x1122_3344_5566_7788;
        context.runtime.fault = SynchronousFault::with_cause(
            TrapVector::Gp,
            ExceptionCause::Unspecified,
            (0x2d << 3) | 2,
        );
        assert!(is_debug_service_trap(context.runtime.fault));
        let out = take_guest_exception(&mut context, None);
        assert_eq!(out.exception_code, EXCEPTION_BREAKPOINT);
        assert_eq!(out.exception_address as usize, 0x2003);
        assert_eq!(out.number_parameters, 1);
        assert_eq!(out.exception_information[0], 0x5566_7788);
    }
}
