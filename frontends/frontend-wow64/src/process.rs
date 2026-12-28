use alloc::sync::Arc;

use backend_aarch64::Aarch64Backend;
use backend_aarch64::cpuid::CpuidTable;
use runtime::Engine;
use runtime::code::CodeHeap;
use runtime::frontend::{CacheDomain, EnvironmentId, GuestMode};
use spin::Once;
use windows_aarch64::threads::ThreadRegistry;

use crate::bnet::BnetForceX86;
use crate::cpu::{ProcessorInfo, host_features};
use crate::memory::Wow64Frontend;
use crate::ntdll;
use crate::thread::{ThreadControl, ThreadState};

pub type Backend = Arc<Aarch64Backend>;
pub type ProcessEngine = Engine<Backend, Wow64Frontend>;

pub struct Process {
    pub backend: Backend,
    pub engine: ProcessEngine,
    pub cpuid: CpuidTable,
    pub processor_info: ProcessorInfo,
    pub syscall_bop: u64,
    pub unix_bop: u64,
    pub query_virtual_memory_id: Option<u32>,
    pub unix_dispatcher: Option<unsafe extern "C" fn(u64, u32, *mut core::ffi::c_void) -> u64>,
    pub bnet_force_x86: BnetForceX86,
    pub hardware_tso: bool,
    threads: ThreadRegistry<ThreadControl>,
}

static PROCESS: Once<Process> = Once::new();

pub fn initialize() -> &'static Process {
    PROCESS.call_once(|| {
        let mut features = host_features();
        let platform = ntdll::code_heap_platform();
        let resolved = crate::config::resolve().unwrap_or_else(|error| {
            ntdll::debug_print(&alloc::format!("WOW64 configuration error: {error}"));
            ntdll::terminate_process(0xe086_0001)
        });
        let config = resolved.config;
        let options = config.translation;
        if options.use_hardware_tso {
            features |= backend_aarch64::HostFeatures::HARDWARE_TSO;
        } else {
            features.remove(backend_aarch64::HostFeatures::HARDWARE_TSO);
        }
        if ntdll::unix_call_dispatcher().is_some() && !options.use_hardware_tso {
            ntdll::set_unix_env_if_unset(c"tu_override_uncached_as_cache_coherent", c"true");
        }
        let backend = Arc::new(Aarch64Backend::new(features, options, platform));
        let code_heap = CodeHeap::new(config.code_heap, platform);
        let domain = CacheDomain::new(EnvironmentId::from_tag(*b"WOW4"), GuestMode::X86, 0, 0);
        let engine = Engine::new(
            Arc::clone(&backend),
            Wow64Frontend,
            config.engine.with_domain(domain),
            code_heap,
        );

        let bop = ntdll::allocate_bop()
            .unwrap_or_else(|| panic!("WoW64 could not allocate its low-address syscall bridge"));
        unsafe {
            (bop as *mut u32).write_unaligned(0x2ecd_2ecd);
        }
        ntdll::flush_instruction_cache(bop, 4);

        let cores = windows_aarch64::logical_processor_count();
        let cpuid =
            CpuidTable::new_with_overrides(features, config.guest_features, cores, options.tsc);
        let processor_info = ProcessorInfo::from_cpuid(&cpuid);
        let bnet_force_x86 = BnetForceX86::initialize();
        Process {
            backend,
            engine,
            cpuid,
            processor_info,
            syscall_bop: bop as u64,
            unix_bop: bop as u64 + 2,
            query_virtual_memory_id: crate::bnet::resolve_x86_syscall_id(
                ntdll::ntdll_x86_module(),
                c"NtQueryVirtualMemory",
            ),
            unix_dispatcher: ntdll::unix_call_dispatcher(),
            bnet_force_x86,
            hardware_tso: options.use_hardware_tso,
            threads: ThreadRegistry::with_capacity(0),
        }
    })
}

pub fn get() -> Option<&'static Process> {
    PROCESS.get()
}

impl Process {
    pub fn register_thread(
        &self,
        id: usize,
        control: Arc<ThreadControl>,
        state: *mut ThreadState,
    ) -> bool {
        self.reap_threads();
        self.threads.register(id, state as usize, control)
    }

    pub fn reap_threads(&self) {
        self.threads.reap(
            |control| control.has_exited(0),
            |state| unsafe { drop(alloc::boxed::Box::from_raw(state as *mut ThreadState)) },
        );
    }

    pub fn thread_control(&self, id: usize) -> Option<Arc<ThreadControl>> {
        self.threads.control(id)
    }

    pub fn begin_termination(&self) {
        self.threads.begin_termination(
            ntdll::current_thread_id(),
            |control| control.has_exited(0),
            ThreadControl::suspend_for_termination,
        );
    }

    pub fn finish_termination(&self) {
        if self.threads.finish_termination() {
            self.reap_threads();
            self.engine.invalidate_all();
        }
    }

    #[must_use]
    pub fn accepting_threads(&self) -> bool {
        self.threads.accepting_threads()
    }
}
