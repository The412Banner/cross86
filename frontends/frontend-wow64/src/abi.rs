use core::ffi::c_void;
use core::mem::MaybeUninit;

pub type Handle = *mut c_void;
pub type NtStatus = i32;

pub const STATUS_SUCCESS: NtStatus = 0;
pub const STATUS_UNSUCCESSFUL: NtStatus = 0xC000_0001_u32 as i32;
pub const STATUS_INVALID_PARAMETER: NtStatus = 0xc000_000d_u32 as i32;

pub const WOW64_CONTEXT_CONTROL: u32 = 0x0001_0001;
pub const WOW64_CONTEXT_INTEGER: u32 = 0x0001_0002;
pub const WOW64_CONTEXT_SEGMENTS: u32 = 0x0001_0004;
pub const WOW64_CONTEXT_FLOATING_POINT: u32 = 0x0001_0008;
pub const WOW64_CONTEXT_DEBUG_REGISTERS: u32 = 0x0001_0010;
pub const WOW64_CONTEXT_EXTENDED_REGISTERS: u32 = 0x0001_0020;
pub const WOW64_CONTEXT_XSTATE: u32 = 0x0001_0040;
pub const WOW64_CONTEXT_XSTATE_BIT: u32 = WOW64_CONTEXT_XSTATE & 0xffff;
pub const XSTATE_MASK_AVX: u64 = 1 << 2;
pub const WOW64_CONTEXT_FULL: u32 =
    WOW64_CONTEXT_CONTROL | WOW64_CONTEXT_INTEGER | WOW64_CONTEXT_SEGMENTS;
pub const WOW64_CONTEXT_ALL: u32 = WOW64_CONTEXT_FULL
    | WOW64_CONTEXT_FLOATING_POINT
    | WOW64_CONTEXT_DEBUG_REGISTERS
    | WOW64_CONTEXT_EXTENDED_REGISTERS;

#[repr(C)]
#[derive(Copy, Clone)]
pub struct Wow64FloatingSaveArea {
    pub control_word: u32,
    pub status_word: u32,
    pub tag_word: u32,
    pub error_offset: u32,
    pub error_selector: u32,
    pub data_offset: u32,
    pub data_selector: u32,
    pub register_area: [u8; 80],
    pub cr0_npx_state: u32,
}

#[repr(C, packed(4))]
#[derive(Copy, Clone)]
pub struct Wow64Context {
    pub context_flags: u32,
    pub dr0: u32,
    pub dr1: u32,
    pub dr2: u32,
    pub dr3: u32,
    pub dr6: u32,
    pub dr7: u32,
    pub float_save: Wow64FloatingSaveArea,
    pub seg_gs: u32,
    pub seg_fs: u32,
    pub seg_es: u32,
    pub seg_ds: u32,
    pub edi: u32,
    pub esi: u32,
    pub ebx: u32,
    pub edx: u32,
    pub ecx: u32,
    pub eax: u32,
    pub ebp: u32,
    pub eip: u32,
    pub seg_cs: u32,
    pub eflags: u32,
    pub esp: u32,
    pub seg_ss: u32,
    pub extended_registers: [u8; 512],
}

impl Default for Wow64Context {
    fn default() -> Self {
        unsafe { core::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub struct ContextChunk {
    pub offset: i32,
    pub length: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub struct ContextEx {
    pub all: ContextChunk,
    pub legacy: ContextChunk,
    pub xstate: ContextChunk,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub struct XStateHeader {
    pub mask: u64,
    pub compaction_mask: u64,
    pub reserved: [u64; 6],
}

#[repr(C, align(16))]
#[derive(Default)]
pub struct XState {
    pub header: XStateHeader,
    pub ymm: [[u8; 16]; 16],
}

pub type YmmHigh = [[u8; 16]; 8];
pub const WOW64_XSTATE_SIZE: usize = size_of::<XStateHeader>() + size_of::<YmmHigh>();

#[repr(C, align(64))]
pub struct Wow64ExtendedContext {
    pub context: Wow64Context,
    pub ex: ContextEx,
    padding: [u8; 28],
    pub xstate: XState,
}

impl Wow64ExtendedContext {
    pub fn new(context: Wow64Context) -> Self {
        let offset = -(size_of::<Wow64Context>() as i32);
        let legacy_size = if context.context_flags & WOW64_CONTEXT_EXTENDED_REGISTERS
            == WOW64_CONTEXT_EXTENDED_REGISTERS
        {
            size_of::<Wow64Context>()
        } else {
            core::mem::offset_of!(Wow64Context, extended_registers)
        };
        Self {
            context,
            ex: ContextEx {
                all: ContextChunk {
                    offset,
                    length: size_of::<Self>() as u32,
                },
                legacy: ContextChunk {
                    offset,
                    length: legacy_size as u32,
                },
                xstate: ContextChunk {
                    offset: (core::mem::offset_of!(Self, xstate) - size_of::<Wow64Context>())
                        as i32,
                    length: size_of::<XState>() as u32,
                },
            },
            padding: [0; 28],
            xstate: XState::default(),
        }
    }

    pub fn as_ptr(&self) -> *const Wow64Context {
        core::ptr::from_ref(self).cast()
    }

    #[cfg(test)]
    pub fn as_mut_ptr(&mut self) -> *mut Wow64Context {
        core::ptr::from_mut(self).cast()
    }
}

impl Wow64Context {
    pub fn has_xstate(&self) -> bool {
        self.context_flags & WOW64_CONTEXT_XSTATE == WOW64_CONTEXT_XSTATE
    }

    pub unsafe fn xstate(context: *const Self) -> Option<(*const XStateHeader, usize)> {
        if !unsafe { (*context).has_xstate() } {
            return None;
        }
        let ex = unsafe { context.add(1).cast::<ContextEx>() };
        let chunk = unsafe { (*ex).xstate };
        let offset = usize::try_from(chunk.offset).ok()?;
        let length = chunk.length as usize;
        if length < WOW64_XSTATE_SIZE || offset < size_of::<ContextEx>() {
            return None;
        }
        let all = unsafe { (*ex).all };
        let legacy_offset = -(size_of::<Self>() as i32);
        let all_end = i64::from(all.offset) + i64::from(all.length);
        let xstate_end = i64::from(chunk.offset) + i64::from(chunk.length);
        if all.offset > legacy_offset || xstate_end > all_end {
            return None;
        }
        Some((unsafe { ex.byte_add(offset).cast() }, length))
    }
}

const _: () = {
    use core::mem::{align_of, offset_of, size_of};

    assert!(size_of::<Wow64FloatingSaveArea>() == 112);
    assert!(align_of::<Wow64Context>() == 4);
    assert!(offset_of!(Wow64Context, context_flags) == 0);
    assert!(offset_of!(Wow64Context, extended_registers) == 204);
    assert!(size_of::<Wow64Context>() == 716);
    assert!(align_of::<ContextChunk>() == 4);
    assert!(size_of::<ContextChunk>() == 8);
    assert!(offset_of!(ContextChunk, offset) == 0);
    assert!(offset_of!(ContextChunk, length) == 4);
    assert!(align_of::<ContextEx>() == 4);
    assert!(size_of::<ContextEx>() == 0x18);
    assert!(offset_of!(ContextEx, all) == 0);
    assert!(offset_of!(ContextEx, legacy) == 8);
    assert!(offset_of!(ContextEx, xstate) == 16);
    assert!(align_of::<XStateHeader>() == 8);
    assert!(size_of::<XStateHeader>() == 0x40);
    assert!(offset_of!(XStateHeader, mask) == 0);
    assert!(offset_of!(XStateHeader, compaction_mask) == 8);
    assert!(offset_of!(XStateHeader, reserved) == 16);
    assert!(align_of::<XState>() == 16);
    assert!(size_of::<XState>() == 0x140);
    assert!(offset_of!(XState, header) == 0);
    assert!(offset_of!(XState, ymm) == 0x40);
    assert!(WOW64_XSTATE_SIZE == 0xc0);
    assert!(align_of::<Wow64ExtendedContext>() == 64);
    assert!(offset_of!(Wow64ExtendedContext, context) == 0);
    assert!(offset_of!(Wow64ExtendedContext, ex) == size_of::<Wow64Context>());
    assert!(offset_of!(Wow64ExtendedContext, xstate) == 0x300);
    assert!(size_of::<Wow64ExtendedContext>() == 0x440);
};

#[repr(C)]
#[derive(Copy, Clone)]
pub struct MemoryBasicInformation {
    pub base_address: *mut c_void,
    pub allocation_base: *mut c_void,
    pub allocation_protect: u32,
    pub partition_id: u16,
    pub _padding0: u16,
    pub region_size: usize,
    pub state: u32,
    pub protect: u32,
    pub memory_type: u32,
    pub _padding1: u32,
}

#[repr(C)]
pub struct SystemCpuInformation {
    pub processor_architecture: u16,
    pub processor_level: u16,
    pub processor_revision: u16,
    pub maximum_processors: u16,
    pub processor_feature_bits: u32,
}

#[repr(C)]
pub struct ExceptionPointers {
    pub exception_record: *mut ExceptionRecord,
    pub context_record: *mut NativeContext,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub struct ExceptionRecord {
    pub exception_code: u32,
    pub exception_flags: u32,
    pub exception_record: *mut ExceptionRecord,
    pub exception_address: *mut c_void,
    pub number_parameters: u32,
    pub exception_information: [usize; 15],
}

#[repr(C, align(16))]
#[derive(Copy, Clone)]
pub struct NativeContext {
    pub context_flags: u32,
    pub cpsr: u32,
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub v: [[u8; 16]; 32],
    pub fpcr: u32,
    pub fpsr: u32,
    pub debug: MaybeUninit<[u8; 0x78]>,
}

#[repr(C)]
pub struct SimulationFrame {
    pub native: NativeContext,
    pub record: MaybeUninit<ExceptionRecord>,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct UnixCallFrame {
    pub handle: u64,
    pub id: u32,
    pub args: u32,
}

const _: () = assert!(core::mem::size_of::<NativeContext>() == 0x390);
const _: () = assert!(core::mem::size_of::<SimulationFrame>() == 0x430);
