#![no_std]
#![allow(missing_docs)]

extern crate alloc;

pub mod config;
pub mod memory;
pub mod threads;
pub mod xstate;

use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering};

use backend_aarch64::HostFeatures;

const CURRENT_PROCESS: *mut c_void = usize::MAX as *mut c_void;
const PROCESS_INFO_CLASS_ARM64_HOST_FEATURES: u32 = 2001;
const ARM64_HOST_FEATURES_VERSION: u32 = 1;
const ARM64_HOST_FEATURES_SIZE: u32 = 64;

const ACCEL_FLAG_HARDWARE_TSO_ACTIVE: u64 = 1 << 0;
const ACCEL_FLAG_APPLE_APFLG_ACTIVE: u64 = 1 << 1;
const ACCEL_FLAG_APPLE_AFPCR_ACTIVE: u64 = 1 << 2;
const ACCEL_FLAG_RPRES_AVAILABLE: u64 = 1 << 4;
const ACCEL_FLAG_CSSC_AVAILABLE: u64 = 1 << 5;
const ACCEL_FLAG_ECV_AVAILABLE: u64 = 1 << 6;
const ACCEL_FLAG_LSE2_AVAILABLE: u64 = 1 << 7;

const KEY_READ: u32 = 0x0002_0019;
const OBJ_CASE_INSENSITIVE: u32 = 0x40;
const KEY_VALUE_PARTIAL_INFORMATION: u32 = 2;
const REG_QWORD: u32 = 11;
const PROCESSOR_KEY: &[u8] =
    b"\\Registry\\Machine\\Hardware\\Description\\System\\CentralProcessor\\0";

#[cfg(all(
    target_os = "windows",
    any(target_arch = "aarch64", target_arch = "arm64ec")
))]
const SYSTEM_BASIC_INFORMATION_CLASS: u32 = 0;
#[cfg(any(
    test,
    all(
        target_os = "windows",
        any(target_arch = "aarch64", target_arch = "arm64ec")
    )
))]
const TEB_PEB_OFFSET: usize = 0x60;
#[cfg(any(
    test,
    all(
        target_os = "windows",
        any(target_arch = "aarch64", target_arch = "arm64ec")
    )
))]
const PEB_NUMBER_OF_PROCESSORS_OFFSET: usize = 0xB8;

#[cfg(any(
    test,
    all(
        target_os = "windows",
        any(target_arch = "aarch64", target_arch = "arm64ec")
    )
))]
#[repr(C)]
#[derive(Default)]
struct SystemBasicInformation {
    reserved: u32,
    maximum_increment: u32,
    physical_page_size: u32,
    number_of_physical_pages: u32,
    lowest_physical_page: u32,
    highest_physical_page: u32,
    allocation_granularity: u32,
    lowest_user_address: usize,
    highest_user_address: usize,
    active_processors_affinity_mask: usize,
    number_of_processors: u8,
}

#[cfg(all(
    target_pointer_width = "64",
    any(
        test,
        all(
            target_os = "windows",
            any(target_arch = "aarch64", target_arch = "arm64ec")
        )
    )
))]
const _: () = {
    assert!(core::mem::size_of::<SystemBasicInformation>() == 64);
    assert!(core::mem::offset_of!(SystemBasicInformation, number_of_processors) == 56);
};

/// Returns the host logical processor count visible to the current process,
/// falling back to `1` when unavailable.
#[must_use]
pub fn logical_processor_count() -> u32 {
    #[cfg(all(
        target_os = "windows",
        any(target_arch = "aarch64", target_arch = "arm64ec")
    ))]
    {
        let peb_count = unsafe { peb_number_of_processors_from_teb(current_teb()) };
        let sys_basic_count = if peb_count.is_some() {
            None
        } else {
            query_system_basic_processor_count()
        };
        resolve_logical_processor_count(peb_count, sys_basic_count)
    }
    #[cfg(not(all(
        target_os = "windows",
        any(target_arch = "aarch64", target_arch = "arm64ec")
    )))]
    {
        1
    }
}

#[cfg(all(
    target_os = "windows",
    any(target_arch = "aarch64", target_arch = "arm64ec")
))]
fn current_teb() -> *const u8 {
    let teb: *const u8;
    unsafe {
        core::arch::asm!(
            "mov {teb}, x18",
            teb = out(reg) teb,
            options(nomem, nostack, preserves_flags)
        );
    }
    teb
}

#[cfg(any(
    test,
    all(
        target_os = "windows",
        any(target_arch = "aarch64", target_arch = "arm64ec")
    )
))]
unsafe fn peb_number_of_processors_from_teb(teb: *const u8) -> Option<u32> {
    if teb.is_null() {
        return None;
    }
    let peb = unsafe { teb.add(TEB_PEB_OFFSET).cast::<*const u8>().read() };
    if peb.is_null() {
        return None;
    }
    let count = unsafe {
        peb.add(PEB_NUMBER_OF_PROCESSORS_OFFSET)
            .cast::<u32>()
            .read()
    };
    (count != 0).then_some(count)
}

#[cfg(all(
    target_os = "windows",
    any(target_arch = "aarch64", target_arch = "arm64ec")
))]
fn query_system_basic_processor_count() -> Option<u32> {
    let mut info = SystemBasicInformation::default();
    let mut returned = 0_u32;
    let status = unsafe {
        NtQuerySystemInformation(
            SYSTEM_BASIC_INFORMATION_CLASS,
            ptr::from_mut(&mut info).cast(),
            core::mem::size_of::<SystemBasicInformation>() as u32,
            &mut returned,
        )
    };
    parse_system_basic_processor_count(status, returned, &info)
}

#[cfg(any(
    test,
    all(
        target_os = "windows",
        any(target_arch = "aarch64", target_arch = "arm64ec")
    )
))]
const fn parse_system_basic_processor_count(
    status: i32,
    returned: u32,
    info: &SystemBasicInformation,
) -> Option<u32> {
    let min_len = core::mem::offset_of!(SystemBasicInformation, number_of_processors) + 1;
    if status < 0 || (returned != 0 && (returned as usize) < min_len) {
        return None;
    }
    if info.number_of_processors == 0 {
        return None;
    }
    Some(info.number_of_processors as u32)
}

#[cfg(any(
    test,
    all(
        target_os = "windows",
        any(target_arch = "aarch64", target_arch = "arm64ec")
    )
))]
const fn resolve_logical_processor_count(
    peb_count: Option<u32>,
    sys_basic_count: Option<u32>,
) -> u32 {
    match peb_count {
        Some(count) if count != 0 => count,
        _ => match sys_basic_count {
            Some(count) if count != 0 => count,
            _ => 1,
        },
    }
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct El1Arm64HostFeatures {
    pub version: u32,
    pub size: u32,
    pub id_aa64isar0_el1: u64,
    pub id_aa64isar1_el1: u64,
    pub id_aa64pfr0_el1: u64,
    pub id_aa64pfr1_el1: u64,
    pub id_aa64mmfr1_el1: u64,
    pub id_aa64mmfr2_el1: u64,
    pub accel_flags: u64,
}

const _: () = assert!(core::mem::size_of::<El1Arm64HostFeatures>() == 64);

/// Queries the 64-byte EL1 ARM64 host feature record via
/// `NtQueryInformationProcess(CurrentProcess, 2001, ...)`.
/// Returns `None` on stock Windows or Wine where class 2001 is unsupported.
#[must_use]
pub fn query_el1_host_features() -> Option<El1Arm64HostFeatures> {
    let mut info = El1Arm64HostFeatures::default();
    let mut returned = 0_u32;
    let status = unsafe {
        NtQueryInformationProcess(
            CURRENT_PROCESS,
            PROCESS_INFO_CLASS_ARM64_HOST_FEATURES,
            ptr::from_mut(&mut info).cast(),
            core::mem::size_of::<El1Arm64HostFeatures>() as u32,
            &mut returned,
        )
    };
    if status < 0
        || info.version != ARM64_HOST_FEATURES_VERSION
        || info.size < ARM64_HOST_FEATURES_SIZE
    {
        return None;
    }
    Some(info)
}

/// Decodes the EL1 ID register snapshot and acceleration flags into
/// `HostFeatures`.
#[must_use]
pub const fn decode_el1_host_features(info: &El1Arm64HostFeatures) -> HostFeatures {
    let mut bits = 0_u64;
    if field(info.id_aa64isar0_el1, 1) >= 1 {
        bits |= HostFeatures::AES.bits() | HostFeatures::AES256.bits();
    }
    if field(info.id_aa64isar0_el1, 1) >= 2 {
        bits |= HostFeatures::PCLMULQDQ.bits();
    }
    if field(info.id_aa64isar0_el1, 2) >= 1 && field(info.id_aa64isar0_el1, 3) >= 1 {
        bits |= HostFeatures::SHA.bits();
    }
    if field(info.id_aa64isar0_el1, 4) >= 1 {
        bits |= HostFeatures::CRC32.bits();
    }
    if field(info.id_aa64isar0_el1, 5) >= 2 {
        bits |= HostFeatures::LSE.bits();
    }
    if field(info.id_aa64isar0_el1, 13) >= 1 {
        bits |= HostFeatures::FLAGM.bits();
    }
    if field(info.id_aa64isar0_el1, 13) >= 2 {
        bits |= HostFeatures::FLAGM2.bits();
    }
    if field(info.id_aa64isar0_el1, 15) >= 1 {
        bits |= HostFeatures::NATIVE_RNG.bits();
    }
    if field(info.id_aa64pfr0_el1, 4) >= 1 {
        bits |= HostFeatures::FP16.bits();
    }
    if field(info.id_aa64pfr1_el1, 6) >= 1 {
        bits |= HostFeatures::SME.bits();
    }
    if field(info.id_aa64isar1_el1, 3) >= 1 {
        bits |= HostFeatures::JSCVT.bits();
    }
    if field(info.id_aa64isar1_el1, 4) >= 1 {
        bits |= HostFeatures::FCMA.bits();
    }
    if field(info.id_aa64isar1_el1, 5) >= 1 {
        bits |= HostFeatures::RCPC.bits();
    }
    if field(info.id_aa64isar1_el1, 5) >= 2 {
        bits |= HostFeatures::RCPC2.bits();
    }
    if field(info.id_aa64isar1_el1, 5) >= 3 {
        bits |= HostFeatures::RCPC3.bits();
    }
    if field(info.id_aa64isar1_el1, 8) >= 1 {
        bits |= HostFeatures::FRINTTS.bits();
    }
    if field(info.id_aa64mmfr1_el1, 11) >= 1 {
        bits |= HostFeatures::AFP.bits();
    }
    if field(info.id_aa64mmfr2_el1, 8) >= 1
        || (info.accel_flags & ACCEL_FLAG_LSE2_AVAILABLE) != 0
    {
        bits |= HostFeatures::LSE2.bits();
    }
    if (info.accel_flags & ACCEL_FLAG_HARDWARE_TSO_ACTIVE) != 0 {
        bits |= HostFeatures::HARDWARE_TSO.bits();
    }
    if (info.accel_flags & ACCEL_FLAG_APPLE_APFLG_ACTIVE) != 0 {
        bits |= HostFeatures::APPLE_APFLG.bits();
    }
    if (info.accel_flags & ACCEL_FLAG_APPLE_AFPCR_ACTIVE) != 0 {
        bits |= HostFeatures::APPLE_AFPCR.bits();
    }
    if (info.accel_flags & ACCEL_FLAG_RPRES_AVAILABLE) != 0 {
        bits |= HostFeatures::RPRES.bits();
    }
    if (info.accel_flags & ACCEL_FLAG_CSSC_AVAILABLE) != 0 {
        bits |= HostFeatures::CSSC.bits();
    }
    if (info.accel_flags & ACCEL_FLAG_ECV_AVAILABLE) != 0 {
        bits |= HostFeatures::ECV.bits();
    }
    HostFeatures::from_bits_truncate(bits)
}

/// Returns true when the extended EL1 feature query ABI is active.
#[must_use]
pub fn has_el1_host_features() -> bool {
    query_el1_host_features().is_some()
}

/// Reads the AArch64 ISA capabilities published by the host EL1 ABI, Windows, or Wine.
#[must_use]
pub fn host_features() -> HostFeatures {
    host_features_with_wine_tuning(false)
}

#[must_use]
pub fn host_features_with_wine_tuning(probe_cpuinfo: bool) -> HostFeatures {
    if let Some(info) = query_el1_host_features() {
        return decode_el1_host_features(&info);
    }
    let Some(registers) = HostRegisters::read() else {
        return HostFeatures::empty();
    };
    let features = decode_host_registers(&registers);
    if probe_cpuinfo {
        features.with_cpu_tuning(wine_cpu_tuning)
    } else {
        features
    }
}

fn wine_cpu_tuning() -> Option<HostFeatures> {
    let path: alloc::vec::Vec<u16> = r"\??\unix\proc\cpuinfo".encode_utf16().collect();
    let bytes = config::read_file(&path, 1024 * 1024).ok()??;
    HostFeatures::cpu_tuning(core::str::from_utf8(&bytes).ok()?)
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CacheLineInfo {
    pub dcache_line: usize,
    pub icache_line: usize,
    pub idc: bool,
    pub dic: bool,
}

impl CacheLineInfo {
    #[must_use]
    pub const fn from_ctr_el0(ctr: u64) -> Option<Self> {
        if ctr == 0 {
            return None;
        }
        Some(Self {
            dcache_line: 4 << ((ctr >> 16) & 0xf),
            icache_line: 4 << (ctr & 0xf),
            idc: ctr & (1 << 28) != 0,
            dic: ctr & (1 << 29) != 0,
        })
    }
}

const CTR_UNREAD: u64 = u64::MAX;

fn cached_ctr_el0(cache: &AtomicU64, read: impl FnOnce() -> u64) -> u64 {
    let value = cache.load(Ordering::Relaxed);
    if value != CTR_UNREAD {
        return value;
    }
    static INIT: spin::Mutex<()> = spin::Mutex::new(());
    let _guard = INIT.lock();
    let value = cache.load(Ordering::Relaxed);
    if value != CTR_UNREAD {
        return value;
    }
    let value = read();
    cache.store(value, Ordering::Relaxed);
    value
}

#[must_use]
#[inline]
pub fn ctr_el0() -> u64 {
    static CTR: AtomicU64 = AtomicU64::new(CTR_UNREAD);
    cached_ctr_el0(&CTR, || {
        #[cfg(target_os = "windows")]
        {
            RegistryKey::open(PROCESSOR_KEY).map_or(0, |key| key.qword(b"CP 5801"))
        }
        #[cfg(not(target_os = "windows"))]
        {
            0
        }
    })
}

#[must_use]
pub fn cache_line_info() -> Option<CacheLineInfo> {
    CacheLineInfo::from_ctr_el0(ctr_el0())
}

fn decode_host_registers(registers: &HostRegisters) -> HostFeatures {
    let midr = registers.midr as u32;
    let mut features = HostFeatures::for_cpu(midr >> 24, (midr >> 4) & 0xfff);

    if field(registers.isar0, 1) >= 1 {
        features |= HostFeatures::AES;
    }
    if field(registers.isar0, 1) >= 2 {
        features |= HostFeatures::PCLMULQDQ;
    }
    if field(registers.isar0, 2) >= 1 && field(registers.isar0, 3) >= 1 {
        features |= HostFeatures::SHA;
    }
    if field(registers.isar0, 4) >= 1 {
        features |= HostFeatures::CRC32;
    }
    if field(registers.isar0, 5) >= 2 {
        features |= HostFeatures::LSE;
    }
    if field(registers.isar0, 13) >= 1 {
        features |= HostFeatures::FLAGM;
    }
    if field(registers.isar0, 13) >= 2 {
        features |= HostFeatures::FLAGM2;
    }
    if field(registers.isar0, 15) >= 1 {
        features |= HostFeatures::NATIVE_RNG;
    }
    if field(registers.pfr0, 4) >= 1 {
        features |= HostFeatures::FP16;
    }
    if field(registers.isar1, 3) >= 1 {
        features |= HostFeatures::JSCVT;
    }
    if field(registers.isar1, 4) >= 1 {
        features |= HostFeatures::FCMA;
    }
    if field(registers.isar1, 5) >= 1 {
        features |= HostFeatures::RCPC;
    }
    if field(registers.isar1, 5) >= 2 {
        features |= HostFeatures::RCPC2;
    }
    if field(registers.isar1, 5) >= 3 {
        features |= HostFeatures::RCPC3;
    }
    if field(registers.isar1, 8) >= 1 {
        features |= HostFeatures::FRINTTS;
    }
    if field(registers.mmfr0, 15) >= 2 {
        features |= HostFeatures::ECV;
    }
    if field(registers.mmfr2, 8) >= 1 {
        features |= HostFeatures::LSE2;
    }
    if field(registers.mmfr1, 11) >= 1 {
        features |= HostFeatures::AFP;
    }
    if field(registers.isar2, 0) >= 2 {
        features |= HostFeatures::WFXT;
    }
    if field(registers.isar2, 1) >= 1 {
        features |= HostFeatures::RPRES;
    }
    if field(registers.isar2, 13) >= 1 {
        features |= HostFeatures::CSSC;
    }
    if features.contains(HostFeatures::AES) {
        features |= HostFeatures::AES256;
    }
    features
}

#[derive(Default)]
struct HostRegisters {
    midr: u64,
    isar0: u64,
    pfr0: u64,
    isar1: u64,
    mmfr0: u64,
    mmfr1: u64,
    mmfr2: u64,
    isar2: u64,
}

impl HostRegisters {
    fn read() -> Option<Self> {
        let key = RegistryKey::open(PROCESSOR_KEY)?;
        Some(Self {
            midr: key.qword(b"CP 4000"),
            isar0: key.qword(b"CP 4030"),
            pfr0: key.qword(b"CP 4020"),
            isar1: key.qword(b"CP 4031"),
            mmfr0: key.qword(b"CP 4038"),
            mmfr1: key.qword(b"CP 4039"),
            mmfr2: key.qword(b"CP 403A"),
            isar2: key.qword(b"CP 4032"),
        })
    }
}

struct RegistryKey(*mut c_void);

impl RegistryKey {
    fn open(path: &[u8]) -> Option<Self> {
        let (mut path, path_len) = wide(path)?;
        let name = UnicodeString::new(&mut path, path_len)?;
        let attributes = ObjectAttributes::new(&name);
        let mut key = ptr::null_mut();
        let status = unsafe { NtOpenKey(&mut key, KEY_READ, &attributes) };
        (status >= 0 && !key.is_null()).then(|| Self(key))
    }

    fn qword(&self, name: &[u8]) -> u64 {
        let Some((mut name, name_len)) = wide(name) else {
            return 0;
        };
        let Some(name) = UnicodeString::new(&mut name, name_len) else {
            return 0;
        };
        let mut information = [0_u8; 24];
        let mut returned = 0_u32;
        let status = unsafe {
            NtQueryValueKey(
                self.0,
                &name,
                KEY_VALUE_PARTIAL_INFORMATION,
                information.as_mut_ptr().cast(),
                information.len() as u32,
                &mut returned,
            )
        };
        let kind = read_u32(&information, 4);
        let size = read_u32(&information, 8);
        if status < 0 || kind != REG_QWORD || size != 8 || returned < 20 {
            return 0;
        }
        read_u64(&information, 12)
    }
}

impl Drop for RegistryKey {
    fn drop(&mut self) {
        unsafe {
            NtClose(self.0);
        }
    }
}

#[repr(C)]
struct UnicodeString {
    length: u16,
    capacity: u16,
    buffer: *mut u16,
}

impl UnicodeString {
    fn new(buffer: &mut [u16], length: usize) -> Option<Self> {
        let length_bytes = length.checked_mul(core::mem::size_of::<u16>())?;
        Some(Self {
            length: u16::try_from(length_bytes).ok()?,
            capacity: u16::try_from(core::mem::size_of_val(buffer)).ok()?,
            buffer: buffer.as_mut_ptr(),
        })
    }
}

#[repr(C)]
struct ObjectAttributes {
    length: u32,
    _padding: u32,
    root: *mut c_void,
    name: *const UnicodeString,
    attributes: u32,
    _padding2: u32,
    security_descriptor: *mut c_void,
    security_qos: *mut c_void,
}

impl ObjectAttributes {
    fn new(name: &UnicodeString) -> Self {
        Self {
            length: core::mem::size_of::<Self>() as u32,
            _padding: 0,
            root: ptr::null_mut(),
            name,
            attributes: OBJ_CASE_INSENSITIVE,
            _padding2: 0,
            security_descriptor: ptr::null_mut(),
            security_qos: ptr::null_mut(),
        }
    }
}

fn wide(value: &[u8]) -> Option<([u16; 80], usize)> {
    if value.len() >= 80 || !value.is_ascii() {
        return None;
    }
    let mut wide = [0_u16; 80];
    for (dst, src) in wide.iter_mut().zip(value.iter().copied()) {
        *dst = u16::from(src);
    }
    Some((wide, value.len()))
}

const fn field(register: u64, index: u32) -> u64 {
    (register >> (index * 4)) & 0xf
}

fn read_u32(bytes: &[u8; 24], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn read_u64(bytes: &[u8; 24], offset: usize) -> u64 {
    u64::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
        bytes[offset + 4],
        bytes[offset + 5],
        bytes[offset + 6],
        bytes[offset + 7],
    ])
}

unsafe extern "system" {
    fn NtOpenKey(key: *mut *mut c_void, access: u32, attributes: *const ObjectAttributes) -> i32;
    fn NtQueryValueKey(
        key: *mut c_void,
        name: *const UnicodeString,
        information_class: u32,
        information: *mut c_void,
        information_size: u32,
        returned: *mut u32,
    ) -> i32;
    fn NtQueryInformationProcess(
        process: *mut c_void,
        information_class: u32,
        information: *mut c_void,
        information_size: u32,
        returned: *mut u32,
    ) -> i32;
    #[cfg(all(
        target_os = "windows",
        any(target_arch = "aarch64", target_arch = "arm64ec")
    ))]
    fn NtQuerySystemInformation(
        information_class: u32,
        information: *mut c_void,
        information_size: u32,
        returned: *mut u32,
    ) -> i32;
    fn NtClose(key: *mut c_void) -> i32;
}

#[cfg(test)]
mod tests {
    use core::ptr;

    use super::{
        PEB_NUMBER_OF_PROCESSORS_OFFSET, SystemBasicInformation, TEB_PEB_OFFSET,
        parse_system_basic_processor_count, peb_number_of_processors_from_teb,
        resolve_logical_processor_count,
    };

    #[repr(C, align(8))]
    struct AlignedBytes<const N: usize>([u8; N]);

    #[test]
    fn ctr_el0_decodes_minimum_line_sizes_and_coherency_flags() {
        use super::CacheLineInfo;

        assert_eq!(CacheLineInfo::from_ctr_el0(0), None);
        for (ctr, dcache_line, icache_line, idc, dic) in [
            (0x8444_c004, 64, 64, false, false),
            (0x9444_c004, 64, 64, true, false),
            (0xa444_c004, 64, 64, false, true),
            (0xb444_c004, 64, 64, true, true),
            (0x0003_0004, 32, 64, false, false),
            (0x0004_0003, 64, 32, false, false),
            (0x000f_000f, 131_072, 131_072, false, false),
        ] {
            assert_eq!(
                CacheLineInfo::from_ctr_el0(ctr),
                Some(CacheLineInfo {
                    dcache_line,
                    icache_line,
                    idc,
                    dic,
                })
            );
        }
    }

    #[test]
    fn ctr_el0_caches_present_and_missing_registry_values() {
        use super::{AtomicU64, CTR_UNREAD, cached_ctr_el0};

        for value in [0, 0xb444_c004] {
            let cache = AtomicU64::new(CTR_UNREAD);
            assert_eq!(cached_ctr_el0(&cache, || value), value);
            assert_eq!(cached_ctr_el0(&cache, || panic!("second query")), value);
        }
    }

    #[test]
    fn concurrent_ctr_el0_queries_read_the_registry_once() {
        extern crate std;

        use super::{AtomicU64, CTR_UNREAD, Ordering, cached_ctr_el0};

        let cache = AtomicU64::new(CTR_UNREAD);
        let queries = AtomicU64::new(0);
        let start = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    start.wait();
                    let ctr = cached_ctr_el0(&cache, || {
                        queries.fetch_add(1, Ordering::Relaxed);
                        0x9444_c004
                    });
                    assert_eq!(ctr, 0x9444_c004);
                });
            }
        });
        assert_eq!(queries.load(Ordering::Relaxed), 1);
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn ctr_el0_without_a_registry_is_unavailable() {
        assert_eq!(super::ctr_el0(), 0);
        assert_eq!(super::cache_line_info(), None);
    }

    #[test]
    fn registry_midr_selects_cpu_tuning_without_changing_rng_support() {
        use super::{HostFeatures, HostRegisters, decode_host_registers};

        for (midr, tuning) in [
            (0, HostFeatures::empty()),
            (0x511f_0012, HostFeatures::AVOID_RNDRRS),
            (
                0x510f_0020,
                HostFeatures::AVOID_RNDRRS | HostFeatures::AVOID_NEP_FALSE_DEP,
            ),
            (0x410f_d821, HostFeatures::AVOID_LDAPUR),
            (0x610f_0010, HostFeatures::empty()),
        ] {
            let registers = HostRegisters {
                midr,
                isar0: 1 << 60,
                ..HostRegisters::default()
            };
            assert_eq!(
                decode_host_registers(&registers),
                HostFeatures::NATIVE_RNG | tuning
            );
        }
    }

    #[test]
    fn peb_processor_count_reads_non_zero_values_and_ignores_missing_or_zero() {
        assert_eq!(
            unsafe { peb_number_of_processors_from_teb(ptr::null()) },
            None
        );

        let mut teb = AlignedBytes([0_u8; TEB_PEB_OFFSET + 8]);
        assert_eq!(
            unsafe { peb_number_of_processors_from_teb(teb.0.as_ptr()) },
            None
        );

        let mut peb = AlignedBytes([0_u8; PEB_NUMBER_OF_PROCESSORS_OFFSET + 4]);
        unsafe {
            teb.0
                .as_mut_ptr()
                .add(TEB_PEB_OFFSET)
                .cast::<*const u8>()
                .write(peb.0.as_ptr());
        }
        assert_eq!(
            unsafe { peb_number_of_processors_from_teb(teb.0.as_ptr()) },
            None
        );

        for count in [1_u32, 16, 256] {
            unsafe {
                peb.0
                    .as_mut_ptr()
                    .add(PEB_NUMBER_OF_PROCESSORS_OFFSET)
                    .cast::<u32>()
                    .write(count);
            }
            assert_eq!(
                unsafe { peb_number_of_processors_from_teb(teb.0.as_ptr()) },
                Some(count)
            );
        }
    }

    #[test]
    fn system_basic_processor_count_validates_status_length_and_non_zero_count() {
        let mut info = SystemBasicInformation {
            number_of_processors: 12,
            ..SystemBasicInformation::default()
        };
        let size = core::mem::size_of::<SystemBasicInformation>() as u32;
        assert_eq!(parse_system_basic_processor_count(0, size, &info), Some(12));
        assert_eq!(parse_system_basic_processor_count(0, 0, &info), Some(12));
        assert_eq!(
            parse_system_basic_processor_count(0xc000_0001_u32 as i32, size, &info),
            None
        );
        assert_eq!(parse_system_basic_processor_count(0, 56, &info), None);

        info.number_of_processors = 0;
        assert_eq!(parse_system_basic_processor_count(0, size, &info), None);
    }

    #[test]
    fn resolve_logical_processor_count_prefers_peb_then_sys_basic_then_one() {
        assert_eq!(resolve_logical_processor_count(Some(16), Some(8)), 16);
        assert_eq!(resolve_logical_processor_count(Some(512), Some(8)), 512);
        assert_eq!(resolve_logical_processor_count(None, Some(12)), 12);
        assert_eq!(resolve_logical_processor_count(Some(0), Some(12)), 12);
        assert_eq!(resolve_logical_processor_count(Some(0), Some(0)), 1);
        assert_eq!(resolve_logical_processor_count(None, None), 1);
    }
}
