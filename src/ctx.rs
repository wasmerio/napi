use anyhow::{Context, Result, bail};
#[cfg(not(all(target_arch = "wasm32", feature = "js")))]
use std::sync::Weak;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use wasmer_engine::{
    Extern, ExternType, Function, FunctionEnv, Imports, Instance, Module, StoreMut, Table, Value,
};

use crate::{
    NAPI_EXTENSION_WASMER_MODULE_NAME, NAPI_EXTENSION_WASMER_MODULE_PREFIX, NAPI_MODULE_NAME,
    NapiEnv, NapiVersion, NapiWasmerExtensionVersion,
    budget::{NapiMemoryAccountant, ResourceBudget},
    guest::guest_napi_fatal_error,
    guest::imports::{is_known_env_import, is_known_extension_import},
    guest::napi::{is_known_napi_import, register_env_imports, register_napi_imports},
};

#[derive(Debug, Clone, Default)]
pub struct NapiLimits {
    pub max_sessions: Option<usize>,
    pub max_envs: Option<usize>,
    /// Unified cross-VM memory budget (bytes): guest wasm linear memory plus,
    /// in later phases, V8 heap ceilings, external memory, and host transients.
    /// `None` means unlimited.
    pub total_memory_bytes: Option<u64>,
    pub max_total_external_memory: Option<u64>,
    pub max_total_heap_bytes: Option<u64>,
    /// V8 heap headroom exposed outside the budget to an isolate whose growth
    /// was refused, so V8 can finish the failed allocation while the isolate
    /// is terminated instead of aborting the process. `None` uses
    /// [`crate::budget::DEFAULT_HEAP_EMERGENCY_HEADROOM`].
    pub heap_emergency_headroom_bytes: Option<u64>,
    /// V8 heap (old generation) one environment can have, also without a
    /// budget. JavaScript in an environment that needs more is stopped for
    /// good; the context's other environments and the process go on.
    ///
    /// `None` leaves the size to the guest, which can ask for one, and
    /// otherwise to V8: 1400 MiB, or half of the memory the guest reports
    /// to it. No environment gets more than
    /// [`crate::budget::MAX_ISOLATE_HEAP`]. The host-JavaScript backend has no
    /// such limit to set.
    pub isolate_heap_bytes: Option<u64>,
}

impl NapiLimits {
    /// The effective total memory budget, folding in the deprecated
    /// `max_total_heap_bytes` alias when the unified field is unset.
    fn memory_budget_bytes(&self) -> Option<u64> {
        self.total_memory_bytes.or(self.max_total_heap_bytes)
    }
}

/// Whether JavaScript in guest environments can use V8's `WebAssembly`.
///
/// Guest environments allocate V8 array buffers in the guest's linear memory,
/// where they count against the context's memory budget. V8 does not allocate
/// WebAssembly memories and compiled wasm code that way: they come from V8's
/// page allocator, outside the guest heap. [`WasmPolicy::EnabledMetered`]
/// exposes `WebAssembly` with those allocations bounded and charged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum WasmPolicy {
    /// No `WebAssembly` in guest environments. The global is absent from an
    /// environment's own realm and from every realm made in it (`vm`
    /// contexts), and V8 refuses to compile wasm in all of them, also in
    /// realms V8 makes on its own, such as `ShadowRealm`s. asm.js still runs,
    /// as ordinary JavaScript: V8 no longer translates it to wasm.
    ///
    /// The host-JavaScript backend runs guest JavaScript with the host's own
    /// `WebAssembly` and cannot remove it, so environment creation fails
    /// there under this policy.
    Restricted,
    /// V8's `WebAssembly` as the engine ships it, **without resource
    /// accounting**: the default of a standalone context (see
    /// [`NapiCtxBuilder::webassembly`]), and `WasmPolicy::default()`.
    ///
    /// Guest JavaScript can make V8 reserve address space for wasm memories
    /// (by default 4 GiB for each 32-bit memory without a declared maximum)
    /// and commit memory as they grow, compile and commit executable wasm
    /// code, also on V8 background threads, and use compiler working memory
    /// that grows with the module size. Nothing caps these, and compiled code
    /// is not charged to [`NapiLimits::total_memory_bytes`], to a
    /// [`NapiMemoryAccountant`] or to any other limit of the context (in a
    /// managed context, committed wasm memory pages are charged like other
    /// page-backed buffers); only process-wide V8 flags bound it. It also
    /// exposes V8's wasm compilers to guest code. Prefer
    /// [`WasmPolicy::EnabledMetered`] for untrusted code.
    ///
    /// Realms follow their own `allow_code_gen_wasm` option (`vm`'s
    /// `codeGeneration.wasm`).
    #[default]
    EnabledUnmetered,
    /// V8's `WebAssembly` with wasm memory and code bounded and charged to the
    /// context's budget.
    ///
    /// Requires a managed context ([`NapiCtxBuilder::build_managed_imports`]):
    /// accounting is attributed through the instance's V8 lane. It also
    /// requires the process-wide engine limits ([`configure_wasm_engine`])
    /// before the first environment of the process is created. Without
    /// either, creating an environment fails.
    ///
    /// * Wasm memories: committed pages are charged softly to
    ///   [`Pool::V8WasmMemory`](crate::Pool::V8WasmMemory): a refused commit
    ///   makes `memory.grow` return `-1` and `new WebAssembly.Memory` throw a
    ///   `RangeError`; the application keeps running. Reserved address space
    ///   is not charged but bounded per memory
    ///   ([`WasmEngineLimits::max_memory_pages`]) and per context
    ///   ([`WasmLimits::max_memories`], [`WasmLimits::max_reserved_bytes`]);
    ///   a reservation over a cap is a `RangeError`.
    /// * Wasm code: committed code is charged (softly) to
    ///   [`Pool::V8WasmCode`](crate::Pool::V8WasmCode) after V8 committed it
    ///   (V8 cannot fail a code commit). If that charge is refused, or the
    ///   context's committed code exceeds [`WasmLimits::code_budget_bytes`],
    ///   the context is stopped like one whose heap growth was refused and
    ///   the embedder is told through
    ///   [`NapiMemoryAccountant::limit_exceeded`]. New compilations are
    ///   refused with a `CompileError` while the context or the process
    ///   ([`WasmEngineLimits::process_code_budget_bytes`]) is at its code
    ///   budget; a context whose commit takes the process past twice that
    ///   budget is stopped. A context can overshoot its code budget by the
    ///   function being compiled when it is crossed: up to about 38 MiB of
    ///   baseline code for a function at V8's size limit. Module size,
    ///   function count and table size are capped by the engine limits.
    ///
    /// Not charged: compiler working memory (bounded by the module size cap),
    /// V8's wasm metadata, and code pointer table entries (bounded by the
    /// function cap). Import wrapper code is shared by all contexts of the
    /// process; each wrapper page is charged to the context that first
    /// committed it while that context lives. Realms follow their own
    /// `allow_code_gen_wasm` option, as with [`WasmPolicy::EnabledUnmetered`],
    /// and are metered with their environment.
    EnabledMetered(WasmLimits),
}

impl WasmPolicy {
    /// The value passed to the native bridge; `NapiWebAssemblyPolicy` in
    /// `v8/src/internal/napi_wasm_policy.h`.
    pub(crate) const fn bridge_code(self) -> u32 {
        match self {
            Self::Restricted => 0,
            Self::EnabledUnmetered => 1,
            Self::EnabledMetered(_) => 2,
        }
    }
}

/// Per-context limits of [`WasmPolicy::EnabledMetered`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct WasmLimits {
    /// Live wasm memories the context may have at once (default 64). Each
    /// memory is a few kernel memory mappings, so this bounds the context's
    /// share of the process's mappings.
    pub max_memories: u32,
    /// Address space all live wasm memories of the context may reserve
    /// (`None`, the default: 8 times the context's memory limit, unbounded
    /// for an unlimited budget). V8 retries a refused reservation with a
    /// smaller maximum, so memories still get created while it fits.
    pub max_reserved_bytes: Option<u64>,
    /// Committed wasm code past which the context is stopped (default
    /// 64 MiB).
    pub code_budget_bytes: u64,
}

impl Default for WasmLimits {
    fn default() -> Self {
        Self {
            max_memories: 64,
            max_reserved_bytes: None,
            code_budget_bytes: 64 * 1024 * 1024,
        }
    }
}

impl WasmLimits {
    /// The reserved-address-space cap for a context with `memory_limit`.
    #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
    pub(crate) fn reserved_bytes_cap(&self, memory_limit: u64) -> u64 {
        self.max_reserved_bytes
            .unwrap_or_else(|| memory_limit.saturating_mul(8))
    }
}

/// Process-wide V8 WebAssembly limits, see [`configure_wasm_engine`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct WasmEngineLimits {
    /// Maximum size of one wasm memory in 64 KiB pages, for 32- and 64-bit
    /// memories (default 16384, 1 GiB; at most 65536). V8 reserves address
    /// space for a memory's maximum up front, so this bounds every
    /// reservation, and `memory.grow` past it returns `-1`.
    pub max_memory_pages: u32,
    /// Maximum wasm module size in bytes (default 16 MiB, between 16 bytes
    /// and 1 GiB). Larger modules are refused with a `RangeError` before
    /// compilation. This also bounds compiler working memory.
    pub max_module_bytes: u64,
    /// Maximum functions per module (default 100,000, at most 1,000,000).
    pub max_functions: u32,
    /// Compile with the baseline compiler only (default `true`): no
    /// optimizing tier-up jobs on the context's background lane, whose
    /// compile time and memory are not bounded per function.
    pub liftoff_only: bool,
    /// Committed wasm code in the whole process past which new compilations
    /// in metered contexts are refused with a `CompileError` (default
    /// 1 GiB, between 1 MiB and 1.5 GiB). Lazy compilation of already
    /// admitted modules cannot be refused; a metered context whose code
    /// commit takes the process past twice this budget is stopped (see
    /// [`NapiLimitExceeded::WasmProcessCode`](crate::NapiLimitExceeded)).
    /// Both keep V8's own process-wide code limit (4095 MiB), whose breach
    /// aborts the process, out of reach.
    pub process_code_budget_bytes: u64,
    /// Maximum entries per wasm table (default 1,000,000, at most
    /// 10,000,000). Tables live on the V8 heap, where a single allocation
    /// larger than the heap's headroom is fatal for the process.
    pub max_table_size: u32,
}

impl Default for WasmEngineLimits {
    fn default() -> Self {
        Self {
            max_memory_pages: 16384,
            max_module_bytes: 16 * 1024 * 1024,
            max_functions: 100_000,
            liftoff_only: true,
            process_code_budget_bytes: 1024 * 1024 * 1024,
            max_table_size: 1_000_000,
        }
    }
}

/// Applies process-wide V8 WebAssembly limits; required for
/// [`WasmPolicy::EnabledMetered`].
///
/// V8 flags are process-wide and frozen when V8 initializes, which happens
/// when the first environment of the process is created, so call this
/// before that (for example at embedder startup). The limits apply to every
/// context of the process, whatever its policy, and they do not create the
/// V8 platform. Calling it again with the same limits succeeds; different
/// limits fail once V8 runs. Out-of-range values are rejected.
///
/// Metered contexts run in the managed runtime, whose flags disable V8's
/// process-wide cache of compiled wasm modules, which would share code
/// between contexts.
#[cfg(not(all(target_arch = "wasm32", feature = "js")))]
pub fn configure_wasm_engine(limits: &WasmEngineLimits) -> Result<()> {
    let config = crate::snapi::SnapiWasmEngineConfig {
        size: std::mem::size_of::<crate::snapi::SnapiWasmEngineConfig>() as u32,
        max_memory_pages: limits.max_memory_pages,
        max_module_bytes: limits.max_module_bytes,
        max_functions: limits.max_functions,
        liftoff_only: u32::from(limits.liftoff_only),
        process_code_budget_bytes: limits.process_code_budget_bytes,
        max_table_size: limits.max_table_size,
        reserved: 0,
    };
    match unsafe { crate::snapi::snapi_v8_configure_wasm_engine(&config) } {
        0 => Ok(()),
        1 => bail!("invalid WebAssembly engine limits: {limits:?}"),
        _ => bail!("the V8 runtime already started with different WebAssembly engine limits"),
    }
}

#[derive(Default)]
pub struct NapiCtxBuilder {
    limits: NapiLimits,
    accountant: Option<Arc<dyn NapiMemoryAccountant>>,
    /// `None`: [`WasmPolicy::Restricted`] for a budgeted or managed context,
    /// [`WasmPolicy::EnabledUnmetered`] otherwise.
    webassembly: Option<WasmPolicy>,
}

#[derive(Clone, Debug)]
pub struct NapiCtx {
    inner: Arc<NapiCtxInner>,
}

#[derive(Clone)]
pub struct NapiSession {
    inner: Arc<NapiSessionInner>,
}

/// Opaque per-instantiation state returned by
/// [`NapiRuntimeHooks::additional_imports`] or [`NapiRuntimeHooks::add_imports`].
///
/// Pass it back, unmodified, to [`NapiRuntimeHooks::configure_instance`] for
/// the instance created with those imports.
#[derive(Clone)]
pub struct NapiInstantiationState {
    session: Option<NapiSession>,
}

impl NapiInstantiationState {
    /// Whether the module asked for N-API imports, so that its instance has
    /// to be configured.
    pub fn has_session(&self) -> bool {
        self.session.is_some()
    }

    /// Releases the N-API environments the instance still holds, on the
    /// thread that owns them, without calling into the guest.
    ///
    /// Dropping the instance's store does the same, so only a runtime that
    /// ends an instance before it drops the store needs this. `store` must be
    /// the store the imports were made in. Safe to call more than once.
    pub fn release_envs(&self, store: &mut StoreMut<'_>) {
        if let Some(session) = &self.session {
            session.release_envs(store);
        }
    }
}

/// Runtime hooks that provide N-API imports for WASIX guests.
///
/// An N-API environment belongs to the OS thread that created it. Guests on
/// different threads run concurrently, but other threads can only terminate
/// an environment or request an interrupt; any other call from them, including
/// release, is refused.
///
/// A store that created environments must therefore stay on one OS thread for
/// its whole life, and be dropped there. That rules out resuming it on another
/// thread, for example a WASIX thread woken from deep sleep on a different
/// worker. An environment whose store is dropped on another thread is not
/// released: its isolate leaks and stays charged to the budget.
///
/// Environment ids are allocated per [`NapiCtx`], so all stores created from
/// one context (one application, e.g. a guest and its WASIX threads) share
/// them. Any of those stores may terminate any of the application's
/// environments; every other call, including interrupts, which run a guest
/// function chosen by the caller, resolves only within the caller's own store.
/// Instantiate untrusted, unrelated guests from separate contexts.
// The import phase creates a per-instantiation session holding the function
// env backing the imported host functions, and hands it to the caller as
// opaque state. The hooks themselves are stateless, so concurrent
// instantiations — same module or not, same store or not — cannot receive
// each other's sessions.
#[derive(Clone, Debug)]
pub struct NapiRuntimeHooks {
    ctx: NapiCtx,
}

/// Opaque control surface for stopping every V8 isolate owned by a context.
#[derive(Clone, Debug)]
pub struct NapiRuntimeControl {
    envs: Arc<Mutex<crate::env::EnvRegistry>>,
    host_stopped: Arc<AtomicBool>,
    messages: Arc<crate::message::PendingMessages>,
}

impl NapiRuntimeControl {
    /// Permanently stop every currently-live V8 isolate owned by this context.
    ///
    /// Embedders call this both when the app exceeded its memory budget and
    /// when the instance was killed for an unrelated reason; N-API itself
    /// draws no distinction, since either way the app's JS must never run
    /// again. The stop is sticky: guest code cannot undo it with
    /// `napi_cancel_terminate_execution`, and isolates created afterwards
    /// stay terminated ([`NapiEnv::commit_isolate`] re-checks the flag under
    /// the same registry lock this holds).
    ///
    /// It also frees the messages the context's environments sent each other
    /// and that were not received yet, returning their memory to the budget.
    ///
    /// [`NapiEnv::commit_isolate`]: crate::env::NapiEnv::commit_isolate
    pub fn terminate_all(&self) {
        self.host_stopped.store(true, Ordering::Release);
        stop_registered_envs(&self.envs);
        self.messages.close();
    }
}

fn stop_registered_envs(registry: &Mutex<crate::env::EnvRegistry>) {
    let envs = registry.lock().expect("poisoned N-API env registry");
    for env in envs.envs.values().copied() {
        // Sticky: the env's release runs no guest code either.
        unsafe {
            crate::snapi::snapi_bridge_unofficial_stop_execution(env as crate::snapi::SnapiEnv);
        }
    }
}

/// A metered allocation can outlive its context, including in an undelivered
/// message. Its accountant must not keep the message queue alive.
#[cfg(not(all(target_arch = "wasm32", feature = "js")))]
#[derive(Clone)]
pub(crate) struct NapiRuntimeStop {
    pub(crate) envs: Weak<Mutex<crate::env::EnvRegistry>>,
    pub(crate) host_stopped: Arc<AtomicBool>,
    pub(crate) messages: Weak<crate::message::PendingMessages>,
}

#[cfg(not(all(target_arch = "wasm32", feature = "js")))]
impl NapiRuntimeStop {
    /// Marks the stop before another import can observe it.
    pub(crate) fn mark_stopped(&self) {
        self.host_stopped.store(true, Ordering::Release);
    }

    /// Stops the live isolates and drains the message queue after the limit
    /// has been reported, outside V8's allocator locks.
    pub(crate) fn finish_stop(&self) {
        if let Some(envs) = self.envs.upgrade() {
            stop_registered_envs(&envs);
        }
        if let Some(messages) = self.messages.upgrade() {
            messages.close();
        }
    }
}

struct NapiCtxInner {
    limits: NapiLimits,
    webassembly: WasmPolicy,
    active_sessions: AtomicUsize,
    /// One shared accountant per app, `Arc`-shared into the engine's budgeted
    /// tunables (guest wasm linear memory) and, in later phases, the V8 heap,
    /// external-memory, and CPU paths.
    budget: Arc<ResourceBudget>,
    envs: Arc<Mutex<crate::env::EnvRegistry>>,
    host_stopped: Arc<AtomicBool>,
    /// Messages between the context's environments not received yet.
    messages: Arc<crate::message::PendingMessages>,
    /// Set for a managed embedder ([`NapiCtxBuilder::build_managed_imports`]).
    #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
    managed_lane_activator: Option<crate::ManagedV8LaneActivator>,
}

impl std::fmt::Debug for NapiCtxInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NapiCtxInner")
            .field("limits", &self.limits)
            .field("webassembly", &self.webassembly)
            .finish_non_exhaustive()
    }
}

struct NapiSessionInner {
    ctx: Arc<NapiCtxInner>,
    imported_memory_type: Option<wasmer_engine::MemoryType>,
    imported_table_type: Option<wasmer_engine::TableType>,
    /// The module imports `napi_fatal_error` without the result that `register_napi_imports`
    /// gives it.
    void_fatal_error: bool,
    func_env: Mutex<Option<FunctionEnv<NapiEnv>>>,
}

impl std::fmt::Debug for NapiSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NapiSession").finish_non_exhaustive()
    }
}

impl Drop for NapiSessionInner {
    fn drop(&mut self) {
        self.ctx.active_sessions.fetch_sub(1, Ordering::AcqRel);
    }
}

impl NapiCtxBuilder {
    pub fn max_sessions(mut self, max_sessions: usize) -> Self {
        self.limits.max_sessions = Some(max_sessions);
        self
    }

    pub fn max_envs(mut self, max_envs: usize) -> Self {
        self.limits.max_envs = Some(max_envs);
        self
    }

    /// The unified cross-VM memory budget in bytes (see
    /// [`NapiLimits::total_memory_bytes`]).
    pub fn total_memory_bytes(mut self, bytes: u64) -> Self {
        self.limits.total_memory_bytes = Some(bytes);
        self
    }

    pub fn max_total_external_memory(mut self, bytes: u64) -> Self {
        self.limits.max_total_external_memory = Some(bytes);
        self
    }

    pub fn max_total_heap_bytes(mut self, bytes: u64) -> Self {
        self.limits.max_total_heap_bytes = Some(bytes);
        self
    }

    /// Overrides the V8 heap headroom exposed to an isolate whose growth was
    /// refused (see [`NapiLimits::heap_emergency_headroom_bytes`]). Less than
    /// [`crate::budget::DEFAULT_HEAP_EMERGENCY_HEADROOM`] lets single
    /// allocations larger than the override abort the process again.
    pub fn heap_emergency_headroom(mut self, bytes: u64) -> Self {
        self.limits.heap_emergency_headroom_bytes = Some(bytes);
        self
    }

    /// Sets the V8 heap limit of each environment (see
    /// [`NapiLimits::isolate_heap_bytes`]), at most
    /// [`crate::budget::MAX_ISOLATE_HEAP`].
    pub fn isolate_heap_bytes(mut self, bytes: u64) -> Self {
        self.limits.isolate_heap_bytes = Some(bytes);
        self
    }

    /// Delegate total-memory admission to the embedder.
    pub fn memory_accountant(mut self, accountant: Arc<dyn NapiMemoryAccountant>) -> Self {
        self.accountant = Some(accountant);
        self
    }

    /// Whether guest JavaScript can use V8's `WebAssembly`. Applies to every
    /// environment a guest creates through this context, including those of
    /// its WASIX worker threads.
    ///
    /// The default depends on the context. A standalone context (no memory
    /// limit, no accountant, not managed) gets
    /// [`WasmPolicy::EnabledUnmetered`]. A budgeted or managed context gets
    /// [`WasmPolicy::Restricted`], because no limit of the context covers
    /// unmetered WebAssembly; such an embedder enables it explicitly. (The
    /// host-JavaScript backend cannot restrict it and always defaults to
    /// [`WasmPolicy::EnabledUnmetered`].) Prefer [`WasmPolicy::EnabledMetered`]
    /// to enable it in a managed context.
    pub fn webassembly(mut self, policy: WasmPolicy) -> Self {
        self.webassembly = Some(policy);
        self
    }

    /// Builds the import hooks of a managed embedder, which runs each
    /// instance's V8 background work on a lane it owns ([`ManagedV8Lane`]).
    ///
    /// Building them, and linking a module with them, allocates no V8
    /// isolate, platform or lane. When a guest of the instance first creates
    /// an environment, from any of its stores, the provider calls `activator`
    /// for the instance's lane and binds it to every call into that
    /// environment, so its V8 worker tasks, delayed tasks and jobs run there
    /// and never on a process-wide pool. An error from `activator` fails that
    /// environment creation. Stopping the instance
    /// ([`NapiRuntimeControl::terminate_all`]) makes later activations fail.
    ///
    /// [`ManagedV8Lane`]: crate::ManagedV8Lane
    ///
    /// The first call puts the process in managed mode: V8 starts without the
    /// state its isolates share background work through (concurrent TurboFan
    /// and Maglev compiles, the page pool, the wasm module cache), which no
    /// lane could be charged for, and guests can no longer set V8 flags. Build
    /// managed imports before the process's first environment: if V8 already
    /// started without managed mode, managed environments are refused.
    #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
    pub fn build_managed_imports(
        self,
        activator: crate::ManagedV8LaneActivator,
    ) -> NapiRuntimeHooks {
        if !crate::lane::use_managed_runtime() {
            eprintln!(
                "[napi] V8 started without managed mode; this process refuses managed \
                 environments (build managed imports before the first environment)"
            );
        }
        self.build_with(Some(activator)).runtime_hooks()
    }

    pub fn build(self) -> NapiCtx {
        self.build_with(None)
    }

    fn build_with(
        self,
        #[cfg(not(all(target_arch = "wasm32", feature = "js")))] managed_lane_activator: Option<
            crate::ManagedV8LaneActivator,
        >,
        #[cfg(all(target_arch = "wasm32", feature = "js"))] _managed_lane_activator: Option<()>,
    ) -> NapiCtx {
        let budget = match self.accountant {
            Some(accountant) => ResourceBudget::with_accountant(accountant),
            None => match self.limits.memory_budget_bytes() {
                Some(bytes) => ResourceBudget::with_memory_limit(bytes),
                None => ResourceBudget::unlimited(),
            },
        };
        if let Some(bytes) = self.limits.heap_emergency_headroom_bytes {
            budget.set_heap_emergency_headroom(bytes);
        }
        if let Some(bytes) = self.limits.isolate_heap_bytes {
            budget.set_isolate_heap_limit(bytes);
        }
        #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
        let managed = managed_lane_activator.is_some();
        // The host-JavaScript backend cannot restrict WebAssembly (env
        // creation would fail), so its contexts keep the engine's default.
        #[cfg(all(target_arch = "wasm32", feature = "js"))]
        let managed = false;
        let restrictable = cfg!(not(all(target_arch = "wasm32", feature = "js")));
        let webassembly = self.webassembly.unwrap_or_else(|| {
            if !restrictable || (!budget.is_budgeted() && !managed) {
                WasmPolicy::EnabledUnmetered
            } else {
                WasmPolicy::Restricted
            }
        });
        NapiCtx {
            inner: Arc::new(NapiCtxInner {
                limits: self.limits,
                webassembly,
                active_sessions: AtomicUsize::new(0),
                budget,
                envs: Arc::new(Mutex::new(crate::env::EnvRegistry::default())),
                host_stopped: Arc::new(AtomicBool::new(false)),
                messages: crate::message::PendingMessages::new(),
                #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
                managed_lane_activator,
            }),
        }
    }
}

impl Default for NapiCtx {
    fn default() -> Self {
        Self::builder().build()
    }
}

impl NapiCtx {
    pub fn builder() -> NapiCtxBuilder {
        NapiCtxBuilder::default()
    }

    pub fn limits(&self) -> &NapiLimits {
        &self.inner.limits
    }

    /// The WebAssembly policy of this context's guest environments.
    pub fn webassembly_policy(&self) -> WasmPolicy {
        self.inner.webassembly
    }

    pub fn active_sessions(&self) -> usize {
        self.inner.active_sessions.load(Ordering::Acquire)
    }

    /// The app's shared resource accountant. Install its budgeted tunables on
    /// the engine backing this app's guest store so guest wasm linear memory is
    /// charged against it (see [`crate::budget::budgeted_tunables`]).
    pub fn budget(&self) -> Arc<ResourceBudget> {
        Arc::clone(&self.inner.budget)
    }

    pub fn prepare_module(&self, module: &Module) -> Result<NapiSession> {
        self.new_session(module)
    }

    pub fn module_needs_napi(
        module: &Module,
    ) -> (Option<NapiVersion>, Option<NapiWasmerExtensionVersion>) {
        let mut napi_version = None;
        let mut napi_extension_version = None;

        for import in module.imports() {
            if import.module() == NAPI_MODULE_NAME {
                napi_version = Some(match napi_version {
                    Some(NapiVersion::Unknown) => NapiVersion::Unknown,
                    _ if is_known_napi_import(import.name()) => NapiVersion::V10,
                    _ => NapiVersion::Unknown,
                });
                continue;
            }

            let Some(detected_extension_version) =
                napi_wasmer_extension_version_from_namespace(import.module())
            else {
                continue;
            };

            napi_extension_version = Some(match napi_extension_version {
                None => detected_extension_version,
                Some(existing) if existing == detected_extension_version => existing,
                Some(_) => NapiWasmerExtensionVersion::Unknown,
            });
        }

        (napi_version, napi_extension_version)
    }

    /// Whether these hooks provide the import `name` of `namespace`: an N-API
    /// function, one of the Wasmer extension's, or one of the `env` functions
    /// registered with them.
    pub fn provides_import(namespace: &str, name: &str) -> bool {
        match namespace {
            NAPI_MODULE_NAME => is_known_napi_import(name),
            NAPI_EXTENSION_WASMER_MODULE_NAME => is_known_extension_import(name),
            "env" => is_known_env_import(name),
            _ => false,
        }
    }

    pub fn runtime_hooks(&self) -> NapiRuntimeHooks {
        NapiRuntimeHooks { ctx: self.clone() }
    }

    pub fn runtime_control(&self) -> NapiRuntimeControl {
        NapiRuntimeControl {
            envs: Arc::clone(&self.inner.envs),
            host_stopped: Arc::clone(&self.inner.host_stopped),
            messages: Arc::clone(&self.inner.messages),
        }
    }

    /// Whether the context was stopped for good ([`NapiRuntimeControl::terminate_all`]).
    #[cfg(test)]
    pub(crate) fn host_stopped(&self) -> bool {
        self.inner.host_stopped.load(Ordering::Acquire)
    }

    pub fn new_session(&self, module: &Module) -> Result<NapiSession> {
        let previous = self.inner.active_sessions.fetch_add(1, Ordering::AcqRel);
        if let Some(max_sessions) = self.inner.limits.max_sessions
            && previous >= max_sessions
        {
            self.inner.active_sessions.fetch_sub(1, Ordering::AcqRel);
            bail!("refusing to create more than {max_sessions} active N-API sessions");
        }

        let imported_memory_type = module.imports().find_map(|import| {
            if import.module() == "env"
                && import.name() == "memory"
                && let ExternType::Memory(ty) = import.ty()
            {
                return Some(*ty);
            }
            None
        });

        let imported_table_type = module.imports().find_map(|import| {
            if import.module() == "env"
                && import.name() == "__indirect_function_table"
                && let ExternType::Table(ty) = import.ty()
            {
                return Some(*ty);
            }
            None
        });

        let void_fatal_error = module.imports().any(|import| {
            import.module() == NAPI_MODULE_NAME
                && import.name() == "napi_fatal_error"
                && matches!(import.ty(), ExternType::Function(ty) if ty.results().is_empty())
        });

        Ok(NapiSession {
            inner: Arc::new(NapiSessionInner {
                ctx: Arc::clone(&self.inner),
                imported_memory_type,
                imported_table_type,
                void_fatal_error,
                func_env: Mutex::new(None),
            }),
        })
    }
}

impl NapiRuntimeHooks {
    /// The context these hooks make imports for.
    pub fn context(&self) -> &NapiCtx {
        &self.ctx
    }

    /// Stops the context's isolates; see [`NapiCtx::runtime_control`].
    pub fn runtime_control(&self) -> NapiRuntimeControl {
        self.ctx.runtime_control()
    }

    /// The context's resource budget; see [`NapiCtx::budget`].
    pub fn budget(&self) -> Arc<ResourceBudget> {
        self.ctx.budget()
    }

    /// Creates N-API imports when `module` requests them.
    pub fn additional_imports(
        &self,
        module: &Module,
        store: &mut StoreMut<'_>,
    ) -> Result<(Imports, NapiInstantiationState)> {
        let mut imports = Imports::new();
        let state = self.add_imports(module, store, &mut imports)?;
        Ok((imports, state))
    }

    /// Merges N-API imports into an existing import object when needed.
    ///
    /// Embedders that create shared imports such as `env.memory` before their
    /// extension hooks run should use this entry point. N-API reuses those
    /// objects so the host functions and guest instance always observe the
    /// same memory and table.
    pub fn add_imports(
        &self,
        module: &Module,
        store: &mut StoreMut<'_>,
        imports: &mut Imports,
    ) -> Result<NapiInstantiationState> {
        let (napi_version, napi_extension_version) = NapiCtx::module_needs_napi(module);
        if napi_version.is_none() && napi_extension_version.is_none() {
            return Ok(NapiInstantiationState { session: None });
        }

        // Another import of the extension's namespace fails to link, which names it.
        let unknown = module.imports().find(|import| match import.module() {
            NAPI_MODULE_NAME => !is_known_napi_import(import.name()),
            NAPI_EXTENSION_WASMER_MODULE_NAME => false,
            namespace => napi_wasmer_extension_version_from_namespace(namespace).is_some(),
        });
        if let Some(import) = unknown {
            bail!("unknown import `{}`.`{}`", import.module(), import.name());
        }

        let session = self.ctx.prepare_module(module)?;
        session.add_imports(store, imports)?;
        Ok(NapiInstantiationState {
            session: Some(session),
        })
    }

    /// Completes memory, table, and guest allocation wiring after
    /// instantiation.
    ///
    /// `state` must be the value returned by the
    /// [`Self::additional_imports`] call whose imports this instance was
    /// created with.
    pub fn configure_instance(
        &self,
        module: &Module,
        store: &mut StoreMut<'_>,
        instance: &Instance,
        imported_memory: Option<&wasmer_engine::Memory>,
        state: NapiInstantiationState,
    ) -> Result<()> {
        self.configure_instance_within(module, store, instance, imported_memory, state, None)
    }

    /// [`Self::configure_instance`] for a runtime that keeps part of the
    /// guest's address space for itself: the host never grows the guest's
    /// memory past `memory_limit` bytes for its own allocations (the backing
    /// stores of buffers and array buffers). `None` leaves it the whole
    /// memory.
    pub fn configure_instance_within(
        &self,
        module: &Module,
        store: &mut StoreMut<'_>,
        instance: &Instance,
        imported_memory: Option<&wasmer_engine::Memory>,
        state: NapiInstantiationState,
        memory_limit: Option<u64>,
    ) -> Result<()> {
        let (napi_version, napi_extension_version) = NapiCtx::module_needs_napi(module);
        if napi_version.is_none() && napi_extension_version.is_none() {
            return Ok(());
        }

        let session = state.session.context(
            "missing N-API session for module instance setup \
             (the state was not created for this module's imports)",
        )?;
        session.configure_instance_within(store, instance, imported_memory, memory_limit)
    }
}

impl NapiSession {
    pub fn create_imports(&self, store: &mut StoreMut<'_>) -> Result<Imports> {
        let mut import_object = Imports::new();
        self.add_imports(store, &mut import_object)?;
        Ok(import_object)
    }

    fn add_imports(&self, store: &mut StoreMut<'_>, import_object: &mut Imports) -> Result<()> {
        register_env_imports(store, import_object);

        let mut napi_env = NapiEnv::new(
            Arc::clone(&self.inner.ctx.budget),
            self.inner.ctx.limits.max_envs,
            Arc::clone(&self.inner.ctx.envs),
            Arc::clone(&self.inner.ctx.host_stopped),
        );
        napi_env.messages = Arc::clone(&self.inner.ctx.messages);
        napi_env.webassembly = self.inner.ctx.webassembly;
        #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
        {
            napi_env.managed_lane_activator = self.inner.ctx.managed_lane_activator.clone();
        }
        let func_env = FunctionEnv::new(store, napi_env);
        {
            let mut guard = self
                .inner
                .func_env
                .lock()
                .expect("poisoned NapiSession mutex");
            *guard = Some(func_env.clone());
        }
        register_napi_imports(store, &func_env, import_object);
        if self.inner.void_fatal_error {
            let function =
                Function::new_typed_with_env(store, &func_env, guest_napi_fatal_error::<()>);
            import_object.define(NAPI_MODULE_NAME, "napi_fatal_error", function);
        }

        if let Some(memory_type) = self.inner.imported_memory_type {
            let memory = if let Some(existing) = import_object.get_export("env", "memory") {
                let Extern::Memory(memory) = existing else {
                    bail!("env.memory import for N-API module is not a memory");
                };
                memory
            } else {
                let memory = wasmer_engine::Memory::new(&mut *store, memory_type)?;
                import_object.define("env", "memory", memory.clone());
                memory
            };
            func_env.as_mut(&mut *store).memory = Some(memory);
        }

        if let Some(table_type) = self.inner.imported_table_type {
            let table = if let Some(existing) =
                import_object.get_export("env", "__indirect_function_table")
            {
                let Extern::Table(table) = existing else {
                    bail!("env.__indirect_function_table import for N-API module is not a table");
                };
                table
            } else {
                let table = Table::new(&mut *store, table_type, Value::FuncRef(None))?;
                import_object.define("env", "__indirect_function_table", table.clone());
                table
            };
            func_env.as_mut(&mut *store).table = Some(table);
        }

        Ok(())
    }

    pub fn configure_instance(
        &self,
        store: &mut StoreMut<'_>,
        instance: &Instance,
        imported_memory: Option<&wasmer_engine::Memory>,
    ) -> Result<()> {
        self.configure_instance_within(store, instance, imported_memory, None)
    }

    /// Releases the session's N-API environments; see
    /// [`NapiInstantiationState::release_envs`].
    pub fn release_envs(&self, store: &mut StoreMut<'_>) {
        let func_env = self
            .inner
            .func_env
            .lock()
            .expect("poisoned NapiSession mutex")
            .clone();
        if let Some(func_env) = func_env {
            func_env.as_mut(store).release_envs();
        }
    }

    /// [`Self::configure_instance`] with a limit on how far the host grows
    /// the guest's memory; see [`NapiRuntimeHooks::configure_instance_within`].
    #[cfg_attr(all(target_arch = "wasm32", feature = "js"), allow(unused_variables))]
    pub fn configure_instance_within(
        &self,
        store: &mut StoreMut<'_>,
        instance: &Instance,
        imported_memory: Option<&wasmer_engine::Memory>,
        memory_limit: Option<u64>,
    ) -> Result<()> {
        let func_env = {
            let guard = self
                .inner
                .func_env
                .lock()
                .expect("poisoned NapiSession mutex");
            guard
                .clone()
                .context("missing runtime function env during instance setup")?
        };

        if let Some(memory) = imported_memory {
            func_env.as_mut(&mut *store).memory = Some(memory.clone());
        }

        #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
        {
            // All bridge allocations of guest memory go through the guest heap,
            // AND it is the only backing store for V8 ArrayBuffers/Buffers/
            // TypedArrays (see TrackingArrayBufferAllocator in
            // unofficial_napi.cc) — the guest's own malloc is never called from
            // the host, and host-heap allocation is never used for
            // guest-visible V8 memory. A module that requests N-API imports
            // without usable linear memory cannot run under this bridge: we
            // fail instantiation here rather than let allocation silently fall
            // back to unbudgeted, non-guest-shared host memory later.
            //
            // The heap itself is built by the guest's first env creation, not
            // here: building it claims guest memory up front, which a guest
            // that imports N-API without calling it must not pay for.
            func_env
                .as_ref(&*store)
                .memory
                .as_ref()
                .context("N-API imports require the guest to have linear memory")?;
            func_env.as_mut(&mut *store).guest_heap_limit = memory_limit;
        }

        // The browser backend cannot expose a native pointer into Wasmer's JS
        // Memory. Keep its established guest allocator: exported malloc owns
        // the bytes, and the JS bridge copies/aliases them through typed views.
        #[cfg(all(target_arch = "wasm32", feature = "js"))]
        {
            let malloc = crate::guest::imports::GUEST_MALLOC
                .into_iter()
                .find_map(|name| {
                    instance
                        .exports
                        .get_typed_function::<i32, i32>(&mut *store, name)
                        .ok()
                });
            func_env.as_mut(&mut *store).malloc_fn = malloc;
        }

        if let Ok(table) = instance.exports.get_table("__indirect_function_table") {
            func_env.as_mut(&mut *store).table = Some(table.clone());
        }
        Ok(())
    }
}

fn napi_wasmer_extension_version_from_namespace(
    namespace: &str,
) -> Option<NapiWasmerExtensionVersion> {
    if namespace == NAPI_EXTENSION_WASMER_MODULE_NAME {
        return Some(NapiWasmerExtensionVersion::V0);
    }

    let suffix = namespace.strip_prefix(NAPI_EXTENSION_WASMER_MODULE_PREFIX)?;
    Some(match suffix {
        "0" => NapiWasmerExtensionVersion::V0,
        _ => NapiWasmerExtensionVersion::Unknown,
    })
}

#[cfg(test)]
mod tests {
    use super::NapiCtx;
    use crate::{NapiVersion, NapiWasmerExtensionVersion};
    use wasmer_engine::{AsStoreMut, Instance, Module, Store};
    use wat::parse_str;

    const EMPTY_WASM_MODULE: &[u8] = b"\0asm\x01\0\0\0";

    #[test]
    fn runtime_stop_is_sticky_without_live_envs() {
        let ctx = NapiCtx::default();
        ctx.runtime_control().terminate_all();
        assert!(
            ctx.inner
                .host_stopped
                .load(std::sync::atomic::Ordering::Acquire)
        );
    }

    #[test]
    fn runtime_control_shares_stop_state_with_the_context() {
        // Edge holds a control surface for both the memory-budget callback and
        // the instance-kill path, so a stop requested through any clone must be
        // visible to every env the context later hands out.
        let ctx = NapiCtx::default();
        let control = ctx.runtime_control();
        let other_control = control.clone();

        assert!(
            !ctx.inner
                .host_stopped
                .load(std::sync::atomic::Ordering::Acquire)
        );

        other_control.terminate_all();

        assert!(
            ctx.inner
                .host_stopped
                .load(std::sync::atomic::Ordering::Acquire)
        );
    }

    #[test]
    fn max_sessions_limit_is_enforced() {
        let store = Store::default();
        let module = Module::new(&store, EMPTY_WASM_MODULE).expect("empty wasm module compiles");
        let ctx = NapiCtx::builder().max_sessions(1).build();

        let first = ctx
            .prepare_module(&module)
            .expect("first session should be created");
        assert_eq!(ctx.active_sessions(), 1);
        assert!(ctx.prepare_module(&module).is_err());

        drop(first);
        assert_eq!(ctx.active_sessions(), 0);

        let _second = ctx
            .prepare_module(&module)
            .expect("session slot should be released after drop");
        assert_eq!(ctx.active_sessions(), 1);
    }

    fn compile_wat(store: &Store, wat: &str) -> Module {
        let wasm = parse_str(wat).expect("wat module parses");
        Module::new(store, wasm).expect("wat module compiles")
    }

    #[test]
    fn configure_instance_pairs_sessions_by_state() {
        let mut store_a = Store::default();
        let mut store_b = Store::new(store_a.engine().clone());
        let module = compile_wat(
            &store_a,
            r#"(module
                (import "napi" "napi_get_undefined" (func (param i32 i32) (result i32)))
                (import "env" "memory" (memory 1))
                (func (export "malloc") (param i32) (result i32) i32.const 8)
            )"#,
        );

        let ctx = NapiCtx::default();
        let hooks = ctx.runtime_hooks();
        let (imports_a, state_a) = hooks
            .additional_imports(&module, &mut store_a.as_store_mut())
            .expect("imports register for store A");
        assert!(
            state_a.session.is_some(),
            "session state travels with the caller"
        );
        let (imports_b, state_b) = hooks
            .additional_imports(&module, &mut store_b.as_store_mut())
            .expect("imports register for store B");

        // Instance setup completes in the reverse of the additional_imports
        // order, like two threads racing to cold-start the same module in
        // separate stores. Since each caller hands back the state it was
        // given, configure_instance always receives the session whose
        // function env lives in its own store.
        let instance_b = Instance::new(&mut store_b, &module, &imports_b).expect("instance B");
        hooks
            .configure_instance(
                &module,
                &mut store_b.as_store_mut(),
                &instance_b,
                None,
                state_b,
            )
            .expect("configure instance B");
        let instance_a = Instance::new(&mut store_a, &module, &imports_a).expect("instance A");
        hooks
            .configure_instance(
                &module,
                &mut store_a.as_store_mut(),
                &instance_a,
                None,
                state_a,
            )
            .expect("configure instance A");
    }

    #[test]
    fn webassembly_policy_reaches_every_store_env() {
        assert_eq!(
            super::WasmPolicy::default(),
            super::WasmPolicy::EnabledUnmetered
        );
        // NapiWebAssemblyPolicy in v8/src/internal/napi_wasm_policy.h.
        assert_eq!(super::WasmPolicy::Restricted.bridge_code(), 0);
        assert_eq!(super::WasmPolicy::EnabledUnmetered.bridge_code(), 1);
        assert_eq!(
            super::WasmPolicy::EnabledMetered(super::WasmLimits::default()).bridge_code(),
            2
        );

        let mut store = Store::default();
        let module = compile_wat(
            &store,
            r#"(module
                (import "napi" "napi_get_undefined" (func (param i32 i32) (result i32)))
                (import "env" "memory" (memory 1 512))
            )"#,
        );
        for policy in [
            super::WasmPolicy::Restricted,
            super::WasmPolicy::EnabledUnmetered,
            super::WasmPolicy::EnabledMetered(super::WasmLimits::default()),
        ] {
            let ctx = NapiCtx::builder().webassembly(policy).build();
            assert_eq!(ctx.webassembly_policy(), policy);
            let hooks = ctx.runtime_hooks();
            // Each store (a guest's and each of its WASIX threads') gets the
            // context's policy.
            for _ in 0..2 {
                let (_imports, state) = hooks
                    .additional_imports(&module, &mut store.as_store_mut())
                    .expect("imports register");
                let session = state.session.expect("an N-API module has a session");
                let func_env = session
                    .inner
                    .func_env
                    .lock()
                    .unwrap()
                    .clone()
                    .expect("imports made the function env");
                assert_eq!(func_env.as_ref(&store).webassembly, policy);
            }
        }
    }

    #[test]
    fn configure_instance_rejects_missing_state() {
        let mut store = Store::default();
        let module = compile_wat(
            &store,
            r#"(module
                (import "napi" "napi_get_undefined" (func (param i32 i32) (result i32)))
                (memory (export "memory") 1)
            )"#,
        );

        let ctx = NapiCtx::default();
        let hooks = ctx.runtime_hooks();
        let (imports, _state) = hooks
            .additional_imports(&module, &mut store.as_store_mut())
            .expect("imports register");
        let instance = Instance::new(&mut store, &module, &imports).expect("instance");

        let empty_state = super::NapiInstantiationState { session: None };
        let err = hooks
            .configure_instance(
                &module,
                &mut store.as_store_mut(),
                &instance,
                None,
                empty_state,
            )
            .expect_err("configuring an N-API instance without its session must fail");
        assert!(err.to_string().contains("missing N-API session"));
    }

    #[test]
    fn module_needs_napi_detects_none() {
        let store = Store::default();
        let module = Module::new(&store, EMPTY_WASM_MODULE).expect("empty wasm module compiles");

        assert_eq!(NapiCtx::module_needs_napi(&module), (None, None));
    }

    #[test]
    fn module_needs_napi_detects_core_napi_v10() {
        let store = Store::default();
        let module = compile_wat(
            &store,
            r#"(module
                (import "napi" "napi_get_undefined" (func))
            )"#,
        );

        assert_eq!(
            NapiCtx::module_needs_napi(&module),
            (Some(NapiVersion::V10), None)
        );
    }

    #[test]
    fn module_needs_napi_detects_unknown_core_napi() {
        let store = Store::default();
        let module = compile_wat(
            &store,
            r#"(module
                (import "napi" "napi_future_function" (func))
            )"#,
        );

        assert_eq!(
            NapiCtx::module_needs_napi(&module),
            (Some(NapiVersion::Unknown), None)
        );
    }

    #[test]
    fn module_needs_napi_detects_extension_v0() {
        let store = Store::default();
        let module = compile_wat(
            &store,
            r#"(module
                (import "napi_extension_wasmer_v0" "unofficial_napi_get_hash_seed" (func))
            )"#,
        );

        assert_eq!(
            NapiCtx::module_needs_napi(&module),
            (None, Some(NapiWasmerExtensionVersion::V0))
        );
    }

    #[test]
    fn module_needs_napi_detects_unknown_extension_version() {
        let store = Store::default();
        let module = compile_wat(
            &store,
            r#"(module
                (import "napi_extension_wasmer_v1" "unofficial_napi_get_hash_seed" (func))
            )"#,
        );

        assert_eq!(
            NapiCtx::module_needs_napi(&module),
            (None, Some(NapiWasmerExtensionVersion::Unknown))
        );
    }

    #[test]
    fn module_needs_napi_detects_mixed_namespaces() {
        let store = Store::default();
        let module = compile_wat(
            &store,
            r#"(module
                (import "napi" "napi_get_undefined" (func))
                (import "napi_extension_wasmer_v0" "unofficial_napi_get_hash_seed" (func))
            )"#,
        );

        assert_eq!(
            NapiCtx::module_needs_napi(&module),
            (Some(NapiVersion::V10), Some(NapiWasmerExtensionVersion::V0))
        );
    }

    #[test]
    fn napi_version_compatibility_is_additive() {
        assert!(NapiVersion::V10.is_compatible_with(NapiVersion::V10));
        assert!(!NapiVersion::V10.is_compatible_with(NapiVersion::Unknown));
        assert!(NapiVersion::Unknown.is_compatible_with(NapiVersion::V10));
        assert!(!NapiVersion::Unknown.is_compatible_with(NapiVersion::Unknown));
    }

    #[test]
    fn napi_wasmer_extension_version_compatibility_is_strict() {
        assert!(NapiWasmerExtensionVersion::V0.is_compatible_with(NapiWasmerExtensionVersion::V0));
        assert!(
            !NapiWasmerExtensionVersion::V0.is_compatible_with(NapiWasmerExtensionVersion::Unknown)
        );
        assert!(
            !NapiWasmerExtensionVersion::Unknown.is_compatible_with(NapiWasmerExtensionVersion::V0)
        );
        assert!(
            !NapiWasmerExtensionVersion::Unknown
                .is_compatible_with(NapiWasmerExtensionVersion::Unknown)
        );
    }
}
