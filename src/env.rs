use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(not(all(target_arch = "wasm32", feature = "js")))]
use std::sync::{
    OnceLock,
    atomic::{AtomicU32, AtomicUsize},
};

#[cfg(all(target_arch = "wasm32", feature = "js"))]
use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};

#[cfg(not(all(target_arch = "wasm32", feature = "js")))]
use crate::guest::callback_cache::GuestCallbacks;
#[cfg(all(target_arch = "wasm32", feature = "js"))]
use wasmer_engine::Function;
#[cfg(all(target_arch = "wasm32", feature = "js"))]
use wasmer_engine::TypedFunction;
use wasmer_engine::{Memory, Table};

use crate::budget::{
    EnvHeapCharge, EnvRejected, HeapReservation, Pool, RequestedHeap, ResourceBudget,
};
use crate::id_hash::IdHashMap;
#[cfg(not(all(target_arch = "wasm32", feature = "js")))]
use crate::snapi::snapi_bridge_unofficial_set_host_budget;
use crate::snapi::{
    SnapiEnv, snapi_bridge_unofficial_release_env,
    snapi_bridge_unofficial_set_host_near_heap_limit_callback,
};

/// The status the bridge returns when it refuses to release an env. Natively:
/// a call from a thread other than the env's owner, a release already under
/// way, or a call from guest code the env called into. In host-JS, whose envs
/// share one JavaScript realm: a call while any guest code runs. Any other
/// status means the env was torn down.
pub(crate) const RELEASE_REFUSED: i32 = 1;

use crate::guest::callback::CallbackInvocationCtx;

#[cfg(all(target_arch = "wasm32", feature = "js"))]
pub(crate) struct HostBufferCopy {
    pub(crate) owner_id: u64,
    pub(crate) guest_env: u32,
    pub(crate) handle_id: u32,
    pub(crate) host_reference_id: u32,
    pub(crate) backing_store_token: u64,
    pub(crate) guest_ptr: u32,
    pub(crate) byte_len: usize,
    pub(crate) guest_allocation_recyclable: bool,
    pub(crate) persistent: bool,
    pub(crate) reference_holds: u32,
    pub(crate) needs_flush: bool,
}

#[cfg(all(target_arch = "wasm32", feature = "js"))]
pub(crate) struct HostBufferLease {
    pub(crate) guest_ptr: u32,
    pub(crate) byte_offset: u32,
    pub(crate) byte_len: u32,
    pub(crate) writable: bool,
    pub(crate) host_reference_id: u32,
}

#[cfg(all(target_arch = "wasm32", feature = "js"))]
pub(crate) struct GuestBackingStoreMapping {
    pub(crate) host_addr: u64,
    pub(crate) guest_ptr: u32,
    pub(crate) byte_len: usize,
    pub(crate) covers_full_backing_store: bool,
}

#[cfg(not(all(target_arch = "wasm32", feature = "js")))]
pub(crate) struct NativeBufferLease {
    pub(crate) guest_ptr: u32,
    pub(crate) host_ptr: u64,
    pub(crate) byte_len: usize,
    pub(crate) writable: bool,
    pub(crate) copied: bool,
}

// FunctionEnv is cloned for WASIX workers, while Edge's guest-side native
// globals are shared. Keep JS-backend env IDs unique across those clones.
#[cfg(all(target_arch = "wasm32", feature = "js"))]
static NEXT_NAPI_ENV_ID: AtomicU32 = AtomicU32::new(1);

#[cfg(all(target_arch = "wasm32", feature = "js"))]
fn next_js_napi_env_id() -> u32 {
    loop {
        let id = NEXT_NAPI_ENV_ID.fetch_add(1, AtomicOrdering::Relaxed);
        if id != 0 {
            return id;
        }
    }
}

/// Bookkeeping for one live V8 env's heap charge: the initial ceiling plus a
/// pointer (as `usize`, so [`NapiEnv`] stays `Send`) to the boxed
/// [`EnvHeapCharge`] of the near-heap-limit callback, or 0 on the host-JS
/// backend, which has none.
struct EnvHeapChargeHandle {
    ceiling: u64,
    tracker: usize,
    /// Whether the heap grows at a budget's expense, and so has something to
    /// settle after JavaScript ran.
    budgeted: bool,
}

impl EnvHeapChargeHandle {
    /// The tracker of a budgeted heap, or 0.
    fn budget_tracker(&self) -> usize {
        if self.budgeted { self.tracker } else { 0 }
    }
}

/// The live envs of one application, shared by all of its stores. Ordinary
/// operations still resolve through the caller's own store; only host
/// `terminate_all` and the guest terminate import use this map.
#[derive(Debug, Default)]
pub(crate) struct EnvRegistry {
    #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
    next_native_id: u32,
    /// Guest env id to bridge env, for native envs.
    pub(crate) envs: HashMap<u32, usize>,
}

/// What the handlers of a guest reach without its store.
///
/// A handler that can run JavaScript holds no store (see `guest::import`),
/// and most of what it needs of its guest is not the store's to give: which
/// bridge env a guest env id stands for, and where the guest's memory is.
/// The memory is mapped at a fixed base and only grows, so a range inside
/// the length already seen is read and written through the guest heap alone
/// ([`GuestHeap::seen_range`]). [`NapiEnv`] keeps this value current, and
/// such a handler takes a slice of the store only for the rest: a range the
/// heap has not seen, a store with several envs.
///
/// Only the thread that has the store reads or writes it, so the order of
/// its atomic accesses is the order of the program.
///
/// [`GuestHeap::seen_range`]: crate::guest_heap::GuestHeap::seen_range
#[cfg(not(all(target_arch = "wasm32", feature = "js")))]
pub(crate) struct GuestShared {
    /// [`NapiEnv::single_env`]: the guest id, the bridge env and the heap
    /// tracker of a store's only env. All zero otherwise.
    env_id: AtomicU32,
    env: AtomicUsize,
    tracker: AtomicUsize,
    /// [`NapiEnv::guest_heap`], once the instance has one.
    heap: OnceLock<Arc<crate::guest_heap::GuestHeap>>,
}

#[cfg(not(all(target_arch = "wasm32", feature = "js")))]
impl GuestShared {
    fn new() -> Self {
        Self {
            env_id: AtomicU32::new(0),
            env: AtomicUsize::new(0),
            tracker: AtomicUsize::new(0),
            heap: OnceLock::new(),
        }
    }

    /// The bridge env `guest_env` stands for, and whether its heap is
    /// tracked against a budget, if it is the store's only env. `None` for
    /// any other id: the store then has the answer.
    #[inline]
    pub(crate) fn single_env(&self, guest_env: u32) -> Option<(SnapiEnv, bool)> {
        if guest_env == 0 || self.env_id.load(Ordering::Relaxed) != guest_env {
            return None;
        }
        Some((
            self.env.load(Ordering::Relaxed) as SnapiEnv,
            self.tracker.load(Ordering::Relaxed) != 0,
        ))
    }

    fn set_single_env(&self, (env_id, env, tracker): (u32, usize, usize)) {
        self.env_id.store(env_id, Ordering::Relaxed);
        self.env.store(env, Ordering::Relaxed);
        self.tracker.store(tracker, Ordering::Relaxed);
    }

    /// The host address of a non-empty guest range the heap has seen
    /// already. `None` for any other: the store then has the answer.
    #[inline]
    pub(crate) fn seen_range(&self, guest_ptr: u32, len: usize) -> Option<*mut u8> {
        self.heap
            .get()?
            .seen_range(u64::from(guest_ptr), len as u64)
    }

    /// An instance has one memory, and so one heap for its life.
    pub(crate) fn set_heap(&self, heap: &Arc<crate::guest_heap::GuestHeap>) {
        let held = self.heap.get_or_init(|| Arc::clone(heap));
        assert!(Arc::ptr_eq(held, heap), "an instance has one guest heap");
    }
}

pub(crate) struct NapiEnv {
    /// The app's shared accountant. V8 env (isolate) heap ceilings and the
    /// `max_envs` isolate count are charged against it; workers share the same
    /// `Arc` so the app-wide budget stays honest across stores.
    pub(crate) budget: Arc<ResourceBudget>,
    /// Per-app cap on live V8 isolates (`None` = unlimited).
    pub(crate) max_envs: Option<usize>,
    /// The embedder's policy for V8 `WebAssembly` in the envs this store
    /// creates.
    pub(crate) webassembly: crate::WasmPolicy,
    /// A managed context's way to get the instance's V8 lane, called when
    /// this store first creates an env (see [`Self::enter_background_lane`]).
    #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
    pub(crate) managed_lane_activator: Option<crate::ManagedV8LaneActivator>,
    /// The lane the activator returned. The native envs this store created
    /// keep a raw pointer to it, so it lives as long as they may.
    #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
    managed_lane: Option<Arc<crate::ManagedV8Lane>>,
    env_registry: Arc<std::sync::Mutex<EnvRegistry>>,
    host_stopped: Arc<AtomicBool>,
    /// The context's messages not received yet; ids a guest passes are
    /// checked against it.
    pub(crate) messages: Arc<crate::message::PendingMessages>,
    /// Heap charge per live V8 env, keyed by guest env id, so teardown releases
    /// exactly what creation charged plus what the callback later granted.
    env_heap_charges: IdHashMap<u32, EnvHeapChargeHandle>,
    /// External memory the guest has declared via `napi_adjust_external_memory`,
    /// charged to [`Pool::V8External`]. Tracked so a negative adjustment can
    /// only release what this env actually declared, never more, and so
    /// teardown releases the remainder.
    external_declared: u64,
    /// Depth of nested guest↔host callback crossings on this thread, bounded to
    /// keep guest→host→guest recursion from overflowing the host native stack
    /// (an uncatchable SIGSEGV). See [`NapiEnv::enter_callback`]. Natively
    /// the driver of guest calls counts them (see `guest::drive`).
    #[cfg(all(target_arch = "wasm32", feature = "js"))]
    callback_depth: u32,
    pub(crate) memory: Option<Memory>,
    /// Host-side allocator over the guest's linear memory. `None` until the
    /// guest creates its first env: building the heap claims guest memory
    /// (see `GuestHeap::new`), which a guest that only imports N-API must not
    /// pay for. Env creation fails if a `GuestHeap` can't be built, so any env
    /// reachable from guest code is guaranteed to have one — it is the only
    /// allocation path for guest-visible V8 memory, never a best-effort
    /// fallback.
    #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
    pub(crate) guest_heap: Option<Arc<crate::guest_heap::GuestHeap>>,
    /// How far, in bytes, [`Self::guest_heap`] may grow the memory once it is
    /// built; set by `NapiSession::configure_instance_within`.
    #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
    pub(crate) guest_heap_limit: Option<u64>,
    #[cfg(all(target_arch = "wasm32", feature = "js"))]
    pub(crate) malloc_fn: Option<TypedFunction<i32, i32>>,
    pub(crate) table: Option<Table>,
    /// Cache of resolved guest callback functions, keyed by their
    /// `__indirect_function_table` index. `Function::from_vm_funcref` (invoked
    /// by `Table::get`) unconditionally appends a new entry to the store's
    /// function arena on every call with no dedup, so re-resolving the same
    /// `wasm_fn_ptr` on every guest→host→guest callback invocation leaks
    /// memory unboundedly. `Function` clones are cheap (a store handle), so
    /// caching by table index and cloning on repeat hits avoids the
    /// unconditional store growth. See `guest::callback::call_guest_callback`.
    #[cfg(all(target_arch = "wasm32", feature = "js"))]
    pub(crate) func_cache: HashMap<u32, Function>,
    #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
    pub(crate) func_cache: GuestCallbacks,
    pub(crate) default_napi_env_id: Option<u32>,
    #[cfg(all(target_arch = "wasm32", feature = "js"))]
    pub(crate) next_napi_scope_id: u32,
    pub(crate) napi_envs: IdHashMap<u32, usize>,
    /// The env of a store that has exactly one, as `(guest id, bridge env,
    /// heap tracker)`, so that [`resolve_napi_env`] and [`heap_tracker_for`],
    /// which every import calls, compare an id instead of hashing one. All
    /// zero otherwise; no env has id 0.
    ///
    /// [`resolve_napi_env`]: NapiEnv::resolve_napi_env
    /// [`heap_tracker_for`]: NapiEnv::heap_tracker_for
    single_env: (u32, usize, usize),
    /// What handlers reach without the store: [`Self::single_env`] and
    /// [`Self::guest_heap`], kept in step with them.
    #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
    pub(crate) shared: Arc<GuestShared>,
    pub(crate) napi_state_to_guest_env: IdHashMap<usize, u32>,
    pub(crate) napi_scopes: IdHashMap<u32, u32>,
    #[cfg(all(target_arch = "wasm32", feature = "js"))]
    pub(crate) guest_buffer_pool: Vec<(u32, usize)>,
    #[cfg(all(target_arch = "wasm32", feature = "js"))]
    pub(crate) guest_buffer_capacities: HashMap<u32, usize>,
    #[cfg(all(target_arch = "wasm32", feature = "js"))]
    pub(crate) guest_buffer_allocated_bytes: usize,
    #[cfg(all(target_arch = "wasm32", feature = "js"))]
    pub(crate) guest_data_ptrs: HashMap<(u32, u32), u32>,
    #[cfg(all(target_arch = "wasm32", feature = "js"))]
    pub(crate) guest_data_backing_stores: HashMap<(u32, u64), GuestBackingStoreMapping>,
    #[cfg(all(target_arch = "wasm32", feature = "js"))]
    pub(crate) host_buffer_copies: Vec<HostBufferCopy>,
    #[cfg(all(target_arch = "wasm32", feature = "js"))]
    pub(crate) host_buffer_copy_frames: Vec<u64>,
    #[cfg(all(target_arch = "wasm32", feature = "js"))]
    pub(crate) next_host_buffer_owner_id: u64,
    #[cfg(all(target_arch = "wasm32", feature = "js"))]
    pub(crate) host_buffer_handle_scopes: Vec<(u32, u32, u64)>,
    #[cfg(all(target_arch = "wasm32", feature = "js"))]
    pub(crate) host_buffer_reference_holds: HashMap<(u32, u32), u32>,
    #[cfg(all(target_arch = "wasm32", feature = "js"))]
    pub(crate) next_buffer_lease_id: u32,
    #[cfg(all(target_arch = "wasm32", feature = "js"))]
    pub(crate) host_buffer_leases: HashMap<(u32, u32), HostBufferLease>,
    #[cfg(all(target_arch = "wasm32", feature = "js"))]
    pub(crate) persistent_callback_contexts: HashMap<u32, Box<CallbackInvocationCtx>>,
    /// Envs created from a synchronous store, which had no JSPI owner for a
    /// persistent callback context yet. Usually empty; checked before every
    /// callback state is installed.
    #[cfg(all(target_arch = "wasm32", feature = "js"))]
    pub(crate) envs_awaiting_async_owner: Vec<u32>,
    #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
    pub(crate) native_buffer_leases: HashMap<(u32, u32), NativeBufferLease>,
    /// Each env's callback context, which its agent points to from creation
    /// (see `install_callback_ctx`) until its release. Freed after a release;
    /// for an env whose release was refused, kept for good when this goes.
    #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
    pub(crate) native_callback_contexts: IdHashMap<u32, Arc<CallbackInvocationCtx>>,
}

impl NapiEnv {
    pub(crate) fn new(
        budget: Arc<ResourceBudget>,
        max_envs: Option<usize>,
        env_registry: Arc<std::sync::Mutex<EnvRegistry>>,
        host_stopped: Arc<AtomicBool>,
    ) -> Self {
        Self {
            budget,
            max_envs,
            webassembly: crate::WasmPolicy::default(),
            #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
            managed_lane_activator: None,
            #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
            managed_lane: None,
            env_registry,
            host_stopped,
            messages: crate::message::PendingMessages::new(),
            env_heap_charges: IdHashMap::default(),
            external_declared: 0,
            #[cfg(all(target_arch = "wasm32", feature = "js"))]
            callback_depth: 0,
            memory: None,
            #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
            guest_heap: None,
            #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
            guest_heap_limit: None,
            #[cfg(all(target_arch = "wasm32", feature = "js"))]
            malloc_fn: None,
            table: None,
            func_cache: Default::default(),
            default_napi_env_id: None,
            #[cfg(all(target_arch = "wasm32", feature = "js"))]
            next_napi_scope_id: 0,
            napi_envs: IdHashMap::default(),
            single_env: (0, 0, 0),
            #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
            shared: Arc::new(GuestShared::new()),
            napi_state_to_guest_env: IdHashMap::default(),
            napi_scopes: IdHashMap::default(),
            #[cfg(all(target_arch = "wasm32", feature = "js"))]
            guest_buffer_pool: Vec::new(),
            #[cfg(all(target_arch = "wasm32", feature = "js"))]
            guest_buffer_capacities: HashMap::new(),
            #[cfg(all(target_arch = "wasm32", feature = "js"))]
            guest_buffer_allocated_bytes: 0,
            #[cfg(all(target_arch = "wasm32", feature = "js"))]
            guest_data_ptrs: HashMap::new(),
            #[cfg(all(target_arch = "wasm32", feature = "js"))]
            guest_data_backing_stores: HashMap::new(),
            #[cfg(all(target_arch = "wasm32", feature = "js"))]
            host_buffer_copies: Vec::new(),
            #[cfg(all(target_arch = "wasm32", feature = "js"))]
            host_buffer_copy_frames: Vec::new(),
            #[cfg(all(target_arch = "wasm32", feature = "js"))]
            next_host_buffer_owner_id: 1,
            #[cfg(all(target_arch = "wasm32", feature = "js"))]
            host_buffer_handle_scopes: Vec::new(),
            #[cfg(all(target_arch = "wasm32", feature = "js"))]
            host_buffer_reference_holds: HashMap::new(),
            #[cfg(all(target_arch = "wasm32", feature = "js"))]
            next_buffer_lease_id: 1,
            #[cfg(all(target_arch = "wasm32", feature = "js"))]
            host_buffer_leases: HashMap::new(),
            #[cfg(all(target_arch = "wasm32", feature = "js"))]
            persistent_callback_contexts: HashMap::new(),
            #[cfg(all(target_arch = "wasm32", feature = "js"))]
            envs_awaiting_async_owner: Vec::new(),
            #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
            native_buffer_leases: HashMap::new(),
            #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
            native_callback_contexts: IdHashMap::default(),
        }
    }

    #[cfg(all(target_arch = "wasm32", feature = "js"))]
    pub(crate) fn next_host_buffer_owner(&mut self) -> u64 {
        loop {
            let id = self.next_host_buffer_owner_id.max(1);
            self.next_host_buffer_owner_id = id.wrapping_add(1).max(1);
            if !self.host_buffer_copy_frames.contains(&id)
                && !self
                    .host_buffer_handle_scopes
                    .iter()
                    .any(|(_, _, owner_id)| *owner_id == id)
            {
                return id;
            }
        }
    }

    #[cfg(all(target_arch = "wasm32", feature = "js"))]
    pub(crate) fn current_host_buffer_owner(&self) -> u64 {
        self.host_buffer_handle_scopes
            .last()
            .map(|(_, _, owner_id)| *owner_id)
            .or_else(|| self.host_buffer_copy_frames.last().copied())
            .unwrap_or(0)
    }

    /// Whether this store belongs to a managed context
    /// ([`crate::NapiCtxBuilder::build_managed_imports`]).
    #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
    pub(crate) fn is_managed(&self) -> bool {
        self.managed_lane_activator.is_some()
    }

    /// Whether this store's application shares the process under an
    /// embedder's limits: an embedder budgets it ([`ResourceBudget::is_budgeted`],
    /// the same test the WebAssembly default uses), or its context is
    /// managed. Its isolates are then created under resource limits; a
    /// standalone, unbudgeted application is not restricted.
    #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
    pub(crate) fn enforces_resource_limits(&self) -> bool {
        self.budget.is_budgeted() || self.is_managed()
    }

    /// The flag `snapi_bridge_unofficial_create_env*` takes: nonzero to
    /// create the isolate under resource limits.
    pub(crate) fn resource_limits_flag(&self) -> u32 {
        #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
        {
            u32::from(self.enforces_resource_limits())
        }
        #[cfg(all(target_arch = "wasm32", feature = "js"))]
        {
            0
        }
    }

    /// Binds the instance's V8 lane to this thread for an env creation, so
    /// the isolate's V8 work goes to it. A managed context gets the lane from
    /// its embedder the first time. A standalone context has none, and binds
    /// none: its envs use the process-wide worker pool, also when created
    /// from inside a call into a managed env, whose lane is bound then. Fails
    /// once the instance is stopped, and when the embedder refuses the lane.
    #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
    pub(crate) fn enter_background_lane(
        &mut self,
    ) -> anyhow::Result<crate::lane::ManagedV8LaneScope> {
        let Some(activate) = &self.managed_lane_activator else {
            return Ok(crate::lane::ManagedV8LaneScope::no_lane());
        };
        if self.stopped_for_guest() {
            anyhow::bail!("the N-API instance has stopped");
        }
        // Before the embedder starts a lane for an env that can't be made.
        if !crate::lane::managed_runtime_usable() {
            anyhow::bail!("V8 started without managed mode; managed environments are refused");
        }
        if self.managed_lane.is_none() {
            let lane = activate()?;
            // Activation can race a stop, which wins.
            if self.stopped_for_guest() {
                anyhow::bail!("the N-API instance stopped while its V8 lane started");
            }
            let wasm = match self.webassembly {
                crate::WasmPolicy::EnabledMetered(limits) => Some(crate::lane::LaneWasm {
                    limits,
                    stop: crate::ctx::NapiRuntimeStop {
                        envs: Arc::downgrade(&self.env_registry),
                        host_stopped: Arc::clone(&self.host_stopped),
                        messages: Arc::downgrade(&self.messages),
                    },
                }),
                _ => None,
            };
            lane.attach_page_accountant(&self.budget, wasm);
            self.managed_lane = Some(lane);
        }
        let lane = self.managed_lane.as_ref().expect("the lane was set above");
        Ok(lane.enter())
    }

    /// Reserve budget for a new V8 env before creating it: acquire an isolate
    /// slot against `max_envs` and charge its (clamped) heap ceiling. The
    /// returned constraints must be forwarded to V8. Follow with exactly one of
    /// [`commit_isolate`] (on success) or [`abort_isolate`] (on failure).
    ///
    /// [`commit_isolate`]: NapiEnv::commit_isolate
    /// [`abort_isolate`]: NapiEnv::abort_isolate
    pub(crate) fn reserve_isolate(
        &self,
        requested: RequestedHeap,
    ) -> Result<HeapReservation, EnvRejected> {
        self.budget.try_reserve_env(requested, self.max_envs)
    }

    /// Attach host accounting and register the env. If accounting fails,
    /// release the new env and its reservation without publishing the env.
    /// The isolate gets a near-heap-limit callback, which charges the growth of
    /// a clamped heap, and stops the isolate when its heap is at its limit.
    pub(crate) fn commit_isolate(
        &mut self,
        env: SnapiEnv,
        reservation: &HeapReservation,
    ) -> Result<(u32, u32), i32> {
        // An accountant can begin with an unlimited heap reservation and
        // reduce its limit later. Install host accounting for its full lifetime.
        #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
        if self.budget.is_budgeted() {
            let reference = ResourceBudget::bridge_reference(&self.budget);
            // SAFETY: This thread just created the env and owns it. The
            // bridge takes the budget reference on success.
            let status = unsafe { snapi_bridge_unofficial_set_host_budget(env, reference) };
            if status != 0 {
                ResourceBudget::drop_bridge_reference(reference);
                unsafe { snapi_bridge_unofficial_release_env(env) };
                self.abort_isolate(reservation);
                return Err(status);
            }
        }

        let (env_id, scope_id) = self.register_napi_env(env);
        {
            // If the host already stopped this app's JS, an isolate created
            // afterwards must not start running either. `register_napi_env`
            // has already published this env in the registry; checking under
            // the same lock closes the race against a concurrent
            // `NapiRuntimeControl::terminate_all`, which sets the flag before
            // taking this lock: either it sees this env in the registry, or
            // we see its flag here.
            let _registry = self
                .env_registry
                .lock()
                .expect("poisoned N-API env registry");
            if self.host_stopped.load(Ordering::Acquire) {
                // SAFETY: `env` is the isolate just created and is still live.
                unsafe {
                    crate::snapi::snapi_bridge_unofficial_stop_execution(env);
                }
            }
        }

        // The host-JS backend has no such callback.
        let tracker =
            if cfg!(not(all(target_arch = "wasm32", feature = "js"))) || reservation.clamped {
                let new = if reservation.clamped {
                    EnvHeapCharge::new
                } else {
                    EnvHeapCharge::fixed
                };
                let boxed = Box::into_raw(Box::new(new(
                    Arc::clone(&self.budget),
                    env as usize,
                    Arc::clone(&self.host_stopped),
                    // A fixed heap has V8's limit, which the first callback tells.
                    if reservation.clamped {
                        u64::from(reservation.max_old)
                    } else {
                        0
                    },
                )));
                // SAFETY: `env` is the isolate just created; `boxed` outlives the
                // callback (freed only at this env's teardown, below).
                unsafe {
                    snapi_bridge_unofficial_set_host_near_heap_limit_callback(
                        env,
                        boxed as *const c_void,
                        usize::try_from(self.budget.isolate_heap_limit()).unwrap_or(usize::MAX),
                    );
                }

                boxed as usize
            } else {
                0
            };

        self.env_heap_charges.insert(
            env_id,
            EnvHeapChargeHandle {
                ceiling: reservation.ceiling_bytes,
                tracker,
                budgeted: reservation.clamped,
            },
        );
        self.refresh_single_env();
        Ok((env_id, scope_id))
    }

    /// The heap tracker of the live budgeted env `env_id`, or `None` for an
    /// env under an unlimited budget (which has no heap limit to settle).
    /// Every import that can run JavaScript asks, so it takes the guest's env
    /// id rather than the bridge pointer, which would need a second lookup.
    pub(crate) fn heap_tracker_for(&self, env_id: u32) -> Option<&EnvHeapCharge> {
        let tracker = if self.single_env.0 == env_id {
            self.single_env.2
        } else {
            self.env_heap_charges.get(&env_id)?.budget_tracker()
        };
        debug_assert_eq!(
            tracker,
            self.env_heap_charges
                .get(&env_id)
                .map_or(0, EnvHeapChargeHandle::budget_tracker)
        );
        if tracker == 0 {
            return None;
        }
        // SAFETY: the box lives until `finish_unregister_napi_env` removes
        // the handle, which happens only while no JavaScript runs on the env.
        Some(unsafe { &*(tracker as *const EnvHeapCharge) })
    }

    /// The guest heap, built over the guest's memory if the store has none
    /// yet. Env creation calls this, so that an instance that never creates
    /// an env claims none of its memory: building a heap funds the arena that
    /// allocations arriving without a store draw on (see `GuestHeap::new`).
    /// Envs on one shared memory get its one heap, whichever store builds it
    /// first. `None` if the memory cannot carry a heap.
    ///
    /// Env creation calls this before [`Self::reserve_isolate`]: admission
    /// plans the isolate's heap ceiling from what the budget has left, which
    /// can be all of it, so the arena is funded first and the ceiling clamped
    /// to the rest. A heap built for an isolate that is then refused stays,
    /// for the store's next env.
    #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
    pub(crate) fn guest_heap_for_env(
        env: &mut wasmer_engine::FunctionEnvMut<'_, Self>,
    ) -> Option<Arc<crate::guest_heap::GuestHeap>> {
        use wasmer_engine::AsStoreMut;

        if let Some(heap) = &env.data().guest_heap {
            return Some(Arc::clone(heap));
        }
        let state = env.data();
        let memory = state.memory.clone()?;
        let budget = Arc::clone(&state.budget);
        let limit = state.guest_heap_limit;
        let heap = crate::guest_heap::GuestHeap::get_or_create(
            &mut env.as_store_mut(),
            &memory,
            budget,
            limit,
        )?;
        let state = env.data_mut();
        state.shared.set_heap(&heap);
        state.guest_heap = Some(Arc::clone(&heap));
        Some(heap)
    }

    /// Release a reservation whose env creation failed after [`reserve_isolate`].
    ///
    /// [`reserve_isolate`]: NapiEnv::reserve_isolate
    pub(crate) fn abort_isolate(&self, reservation: &HeapReservation) {
        self.budget.release_env(reservation.ceiling_bytes);
    }

    /// Charge a positive `napi_adjust_external_memory` delta against the budget.
    /// Returns `false` (guest sees a failure) when it would exceed the budget.
    pub(crate) fn charge_declared_external(&mut self, bytes: u64) -> bool {
        if self.budget.try_charge(Pool::V8External, bytes).is_err() {
            return false;
        }
        self.external_declared = self.external_declared.saturating_add(bytes);
        true
    }

    /// Release a negative `napi_adjust_external_memory` delta, clamped to what
    /// this env actually declared so it can never underflow the pool or release
    /// the allocator's charges.
    pub(crate) fn uncharge_declared_external(&mut self, bytes: u64) {
        let release = bytes.min(self.external_declared);
        self.external_declared -= release;
        self.budget.uncharge(Pool::V8External, release);
    }

    pub(crate) fn host_stopped(&self) -> bool {
        self.host_stopped.load(Ordering::Acquire)
    }

    /// [`Self::host_stopped`] for a guest import about to refuse because of
    /// the stop: a provider limit behind it reaches the embedder first (see
    /// [`ResourceBudget::deliver_limits_exceeded`]). Not for use under the
    /// env registry lock.
    #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
    pub(crate) fn stopped_for_guest(&self) -> bool {
        let stopped = self.host_stopped();
        if stopped {
            self.budget.deliver_limits_exceeded();
        }
        stopped
    }

    /// Claim one level of guest↔host callback reentrancy. Returns `false` (the
    /// callback must be refused) once [`MAX_CALLBACK_DEPTH`] is reached, so a
    /// runaway recursion across the FFI boundary cannot overflow the host native
    /// stack. Pair every `true` with exactly one [`leave_callback`].
    ///
    /// [`MAX_CALLBACK_DEPTH`]: crate::guest::MAX_CALLBACK_DEPTH
    /// [`leave_callback`]: NapiEnv::leave_callback
    #[cfg(all(target_arch = "wasm32", feature = "js"))]
    pub(crate) fn enter_callback(&mut self) -> bool {
        if self.callback_depth >= crate::guest::MAX_CALLBACK_DEPTH {
            return false;
        }
        self.callback_depth += 1;
        true
    }

    /// Release one level claimed by a `true` [`enter_callback`].
    ///
    /// [`enter_callback`]: NapiEnv::enter_callback
    #[cfg(all(target_arch = "wasm32", feature = "js"))]
    pub(crate) fn leave_callback(&mut self) {
        self.callback_depth = self.callback_depth.saturating_sub(1);
    }

    pub(crate) fn register_napi_env(&mut self, env: SnapiEnv) -> (u32, u32) {
        // Native ids are allocated by the application, not by this store, and
        // the env is registered for foreign terminate in the same step. WASIX
        // threads are separate stores sharing one guest memory, so an id must
        // mean the same env in all of them. Each env has exactly one owner
        // scope; reusing the env id keeps scope tokens from one store from
        // aliasing another store's scopes.
        #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
        let (env_id, scope_id) = {
            let mut registry = self
                .env_registry
                .lock()
                .expect("poisoned N-API env registry");
            let Some(env_id) = registry.next_native_id.checked_add(1) else {
                // Release the lock first: panicking while holding it would
                // poison the registry for every store of the application.
                drop(registry);
                panic!("N-API application environment ID space exhausted");
            };
            registry.next_native_id = env_id;
            registry.envs.insert(env_id, env as usize);
            // The registry hands this pointer to other threads; keep it from
            // being reused for another env until it leaves the registry.
            // SAFETY: `env` is the env just created and is still live.
            unsafe { crate::snapi::snapi_bridge_unofficial_retain_env(env) };
            (env_id, env_id)
        };
        #[cfg(all(target_arch = "wasm32", feature = "js"))]
        let (env_id, scope_id) = {
            let scope_id = self.next_napi_scope_id.max(1);
            self.next_napi_scope_id = scope_id.saturating_add(1);
            (next_js_napi_env_id(), scope_id)
        };

        self.napi_envs.insert(env_id, env as usize);
        self.refresh_single_env();
        self.napi_state_to_guest_env.insert(env as usize, env_id);
        self.napi_scopes.insert(scope_id, env_id);
        (env_id, scope_id)
    }

    /// Terminates the JavaScript running in an env of this application, which
    /// may belong to another store and thread. Returns `napi_invalid_arg` (1)
    /// for an id this application does not know.
    ///
    /// Terminate is the only cross-store control: it runs no guest code. An
    /// interrupt runs a guest function chosen by the caller, so it stays within
    /// the caller's own store. The registry lock keeps the target from being
    /// released while the request is handed to the bridge.
    #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
    pub(crate) fn terminate_app_env(&self, guest_env: u32) -> i32 {
        let registry = self
            .env_registry
            .lock()
            .expect("poisoned N-API env registry");
        let Some(&raw) = registry.envs.get(&guest_env) else {
            return 1;
        };
        // SAFETY: registered envs are retained, and the bridge accepts
        // terminate from any thread.
        unsafe { crate::snapi::snapi_bridge_unofficial_terminate_execution(raw as SnapiEnv) }
    }

    fn discard_buffer_leases_for_env(&mut self, env_id: u32) {
        #[cfg(all(target_arch = "wasm32", feature = "js"))]
        {
            let lease_ids: Vec<(u32, u32)> = self
                .host_buffer_leases
                .keys()
                .filter(|(lease_env_id, _)| *lease_env_id == env_id)
                .copied()
                .collect();
            for lease_id in lease_ids {
                let Some(lease) = self.host_buffer_leases.remove(&lease_id) else {
                    continue;
                };
                if lease.guest_ptr != 0
                    && let Some(capacity) = self.guest_buffer_capacities.remove(&lease.guest_ptr)
                {
                    self.guest_buffer_pool.push((lease.guest_ptr, capacity));
                }
            }
        }

        #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
        {
            let lease_ids: Vec<(u32, u32)> = self
                .native_buffer_leases
                .keys()
                .filter(|(lease_env_id, _)| *lease_env_id == env_id)
                .copied()
                .collect();
            for lease_id in lease_ids {
                let Some(lease) = self.native_buffer_leases.remove(&lease_id) else {
                    continue;
                };
                if lease.copied
                    && let Some(heap) = self.guest_heap.as_ref()
                {
                    heap.free_offset(lease.guest_ptr);
                }
            }
        }
    }

    pub(crate) fn begin_unregister_napi_scope(&mut self, scope_id: u32) -> Option<(u32, SnapiEnv)> {
        let env_id = self.napi_scopes.remove(&scope_id)?;
        if self.default_napi_env_id == Some(env_id) {
            self.default_napi_env_id = None;
        }
        let env = *self.napi_envs.get(&env_id)?;
        // The env stays in the shared registry until its release returns, so
        // `NapiRuntimeControl::terminate_all` can still stop JavaScript that
        // its finalizers run during the release.

        // Leases are environment-owned resources. Explicit release publishes
        // writes; environment teardown only discards snapshots and returns any
        // guest allocations because the JavaScript value is being destroyed.
        self.discard_buffer_leases_for_env(env_id);
        Some((env_id, env as SnapiEnv))
    }

    /// Completes unregistration once the bridge release returned `status`.
    ///
    /// If the bridge refused the release ([`RELEASE_REFUSED`]: the caller is
    /// not the env's owner thread, a release is already under way, or guest
    /// code the env called into is running), the isolate still exists. Its
    /// heap charge, isolate slot and near-heap-limit tracker are then kept, so
    /// the budget stays honest and the callback never sees freed memory; an
    /// outer release in progress finishes the job. The guest release import
    /// asks the bridge first, so this only happens for other callers, such as
    /// a store dropped on another thread.
    pub(crate) fn finish_unregister_napi_env(&mut self, env_id: u32, env: SnapiEnv, status: i32) {
        if status == RELEASE_REFUSED {
            eprintln!(
                "[napi] N-API environment {env_id} was not released (wrong thread, \
                 already releasing or inside its own guest call); its isolate and \
                 budget charge are kept"
            );
            return;
        }
        let registered = self
            .env_registry
            .lock()
            .expect("poisoned N-API env registry")
            .envs
            .remove(&env_id)
            .is_some();
        #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
        if registered {
            // SAFETY: retained in `commit_isolate`; no longer reachable through
            // the registry.
            unsafe { crate::snapi::snapi_bridge_unofficial_unretain_env(env) };
        }
        #[cfg(all(target_arch = "wasm32", feature = "js"))]
        let _ = registered;
        // The tracker is freed below: forget it first.
        self.set_single_env((0, 0, 0));
        // Release the heap ceiling + any callback-granted growth + isolate slot
        // this env reserved.
        if let Some(handle) = self.env_heap_charges.remove(&env_id) {
            let granted = if handle.tracker != 0 {
                // SAFETY: reclaim the box created in `commit_isolate`. The env's
                // release has returned: its isolate, and with it the
                // near-heap-limit callback holding this pointer, are gone.
                let boxed = unsafe { Box::from_raw(handle.tracker as *mut EnvHeapCharge) };
                boxed.release_exposure();
                boxed.granted.load(Ordering::Acquire)
            } else {
                0
            };
            self.budget.uncharge(Pool::V8HeapReserved, granted);
            self.budget.release_env(handle.ceiling);
        }
        self.napi_envs.remove(&env_id);
        self.refresh_single_env();
        // The release cleared the agent's pointer to it.
        #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
        self.native_callback_contexts.remove(&env_id);
        #[cfg(all(target_arch = "wasm32", feature = "js"))]
        {
            // The host env has already been freed. Its address is only a
            // bookkeeping key here; clearing its callback pointer would write
            // into freed memory, possibly reused by another process.
            self.persistent_callback_contexts.remove(&env_id);
            self.envs_awaiting_async_owner.retain(|&id| id != env_id);
        }
        self.napi_state_to_guest_env.remove(&(env as usize));
    }

    /// The env an owner scope id stands for, if the scope is registered.
    pub(crate) fn napi_scope_env(&self, scope_id: u32) -> Option<SnapiEnv> {
        let env_id = self.napi_scopes.get(&scope_id)?;
        self.napi_envs.get(env_id).map(|env| *env as SnapiEnv)
    }

    pub(crate) fn resolve_napi_env(&self, guest_env: u32) -> SnapiEnv {
        if guest_env == 0 {
            return std::ptr::null_mut();
        }
        if self.single_env.0 == guest_env {
            debug_assert_eq!(self.napi_envs.get(&guest_env), Some(&self.single_env.1));
            return self.single_env.1 as SnapiEnv;
        }
        self.napi_envs
            .get(&guest_env)
            .map(|env| *env as SnapiEnv)
            .unwrap_or(std::ptr::null_mut())
    }

    /// Recomputes [`single_env`] after the store's envs or their heap
    /// charges changed.
    ///
    /// [`single_env`]: NapiEnv::single_env
    fn refresh_single_env(&mut self) {
        let single_env = match self.napi_envs.iter().next() {
            Some((&env_id, &env)) if self.napi_envs.len() == 1 => {
                let tracker = self
                    .env_heap_charges
                    .get(&env_id)
                    .map_or(0, EnvHeapChargeHandle::budget_tracker);
                (env_id, env, tracker)
            }
            _ => (0, 0, 0),
        };
        self.set_single_env(single_env);
    }

    /// The one place [`single_env`] changes, with its copy for handlers.
    ///
    /// [`single_env`]: NapiEnv::single_env
    fn set_single_env(&mut self, single_env: (u32, usize, usize)) {
        self.single_env = single_env;
        #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
        self.shared.set_single_env(single_env);
    }
}

impl NapiEnv {
    /// Releases every environment this store still holds, and what was
    /// charged for them. Runs no guest code: a finalizer that would call into
    /// the guest finds no import to enter it through and is refused.
    ///
    /// This is what dropping the store does. A runtime that ends an instance
    /// before its store calls it earlier; what is released is gone, so the
    /// drop then finds nothing left.
    pub(crate) fn release_envs(&mut self) {
        let scope_ids: Vec<u32> = self.napi_scopes.keys().copied().collect();
        #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
        let mut env_kept = false;
        for scope_id in scope_ids {
            let Some((env_id, env)) = self.begin_unregister_napi_scope(scope_id) else {
                continue;
            };
            // Release before returning the env's budget: finalizers can run
            // JavaScript, which may still reach its near-heap-limit tracker. A
            // store dropped on a thread other than the env's owner gets the
            // release refused, and the env stays charged.
            let status = unsafe { snapi_bridge_unofficial_release_env(env) };
            #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
            {
                env_kept |= status == RELEASE_REFUSED;
            }
            self.finish_unregister_napi_env(env_id, env, status);
        }
        // A kept env still posts V8 work to the lane through a raw pointer.
        #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
        if env_kept && let Some(lane) = self.managed_lane.take() {
            std::mem::forget(lane);
        }
        // A kept env's agent still points at its callback context, and its
        // owner may yet release it and run finalizers. Keep the context: it
        // names a guest that is gone, which the trampolines refuse.
        #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
        for (_, ctx) in self.native_callback_contexts.drain() {
            std::mem::forget(ctx);
        }
        // Release any external memory the guest declared but did not take back.
        if self.external_declared > 0 {
            self.budget
                .uncharge(Pool::V8External, self.external_declared);
            self.external_declared = 0;
        }
    }
}

impl Drop for NapiEnv {
    fn drop(&mut self) {
        self.release_envs();
        // A guest stopped by a provider limit may exit without another
        // import that reports it (see `stopped_for_guest`); its teardown
        // does, after the isolates are gone and with no N-API lock held.
        #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
        self.budget.deliver_limits_exceeded();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;

    #[test]
    fn declared_external_charges_denies_and_clamps() {
        let budget = ResourceBudget::with_memory_limit(10 * MIB);
        let mut env = NapiEnv::new(
            Arc::clone(&budget),
            None,
            Arc::new(std::sync::Mutex::new(EnvRegistry::default())),
            Arc::new(AtomicBool::new(false)),
        );

        assert!(env.charge_declared_external(6 * MIB));
        assert_eq!(budget.snapshot().v8_external, 6 * MIB);

        // Over budget: denied, nothing charged.
        assert!(!env.charge_declared_external(6 * MIB));
        assert_eq!(budget.snapshot().v8_external, 6 * MIB);

        // A negative delta larger than declared is clamped to what was declared,
        // so it can never underflow the pool.
        env.uncharge_declared_external(100 * MIB);
        assert_eq!(budget.snapshot().v8_external, 0);
        assert_eq!(env.external_declared, 0);

        // Further release is a no-op.
        env.uncharge_declared_external(MIB);
        assert_eq!(budget.snapshot().v8_external, 0);
    }

    /// A guest stopped by a provider limit can exit without another import:
    /// dropping its N-API state still reports the limit.
    #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
    #[test]
    fn teardown_delivers_pending_limit_reports() {
        use crate::{NapiLimitExceeded, NapiMemoryAccountant, budget::LimitReport};

        #[derive(Default)]
        struct Reporter(std::sync::Mutex<Vec<NapiLimitExceeded>>);
        impl NapiMemoryAccountant for Reporter {
            fn memory_limit(&self) -> u64 {
                10 * MIB
            }
            fn memory_charged(&self) -> u64 {
                0
            }
            fn try_charge(&self, _bytes: u64) -> bool {
                true
            }
            fn uncharge(&self, _bytes: u64) {}
            fn limit_exceeded(&self, limit: NapiLimitExceeded) {
                self.0.lock().unwrap().push(limit);
            }
        }

        let reporter = Arc::new(Reporter::default());
        let budget = ResourceBudget::with_accountant(reporter.clone());
        let env = NapiEnv::new(
            Arc::clone(&budget),
            None,
            Arc::new(std::sync::Mutex::new(EnvRegistry::default())),
            Arc::new(AtomicBool::new(true)),
        );
        let limit = NapiLimitExceeded::WasmCodeBudget {
            committed: 2,
            budget: 1,
        };
        budget.queue_limit_exceeded(LimitReport::Exceeded(limit));
        assert!(reporter.0.lock().unwrap().is_empty());
        drop(env);
        assert_eq!(*reporter.0.lock().unwrap(), [limit]);
    }

    #[test]
    fn declared_external_released_on_drop() {
        let budget = ResourceBudget::with_memory_limit(10 * MIB);
        {
            let mut env = NapiEnv::new(
                Arc::clone(&budget),
                None,
                Arc::new(std::sync::Mutex::new(EnvRegistry::default())),
                Arc::new(AtomicBool::new(false)),
            );
            assert!(env.charge_declared_external(4 * MIB));
            assert_eq!(budget.snapshot().v8_external, 4 * MIB);
        }
        assert_eq!(
            budget.snapshot().v8_external,
            0,
            "drop releases declared external"
        );
    }

    // Natively the driver of guest calls keeps the bound (`guest::drive`).
    #[cfg(all(target_arch = "wasm32", feature = "js"))]
    #[test]
    fn callback_reentrancy_is_bounded() {
        let mut env = NapiEnv::new(
            ResourceBudget::unlimited(),
            None,
            Arc::new(std::sync::Mutex::new(EnvRegistry::default())),
            Arc::new(AtomicBool::new(false)),
        );
        let max = crate::guest::MAX_CALLBACK_DEPTH;

        // Reentrancy is allowed up to the limit, then refused.
        for _ in 0..max {
            assert!(env.enter_callback());
        }
        assert!(
            !env.enter_callback(),
            "past the limit the callback is refused"
        );

        // Unwinding one level frees exactly one slot.
        env.leave_callback();
        assert!(env.enter_callback());

        // Fully unwind; an extra leave saturates instead of underflowing.
        for _ in 0..max {
            env.leave_callback();
        }
        env.leave_callback();
        assert!(env.enter_callback());
    }

    /// What handlers have of a store's envs without the store follows the
    /// store: its only env, and nothing once it has none or several.
    #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
    #[test]
    fn handlers_have_the_only_env_of_a_store_without_the_store() {
        let mut env = NapiEnv::new(
            ResourceBudget::unlimited(),
            None,
            Arc::new(std::sync::Mutex::new(EnvRegistry::default())),
            Arc::new(AtomicBool::new(false)),
        );
        let shared = Arc::clone(&env.shared);
        let bridge_env = |address: usize| address as SnapiEnv;
        assert_eq!(shared.single_env(7), None);

        env.napi_envs.insert(7, 0x1000);
        env.refresh_single_env();
        assert_eq!(shared.single_env(7), Some((bridge_env(0x1000), false)));
        assert_eq!(shared.single_env(8), None);
        assert_eq!(shared.single_env(0), None);

        // With two envs the store has the answer.
        env.napi_envs.insert(8, 0x2000);
        env.refresh_single_env();
        assert_eq!(shared.single_env(7), None);
        assert_eq!(shared.single_env(8), None);
        assert_eq!(env.resolve_napi_env(8), bridge_env(0x2000));

        env.napi_envs.remove(&7);
        env.refresh_single_env();
        assert_eq!(shared.single_env(8), Some((bridge_env(0x2000), false)));

        env.napi_envs.clear();
        env.refresh_single_env();
        assert_eq!(shared.single_env(8), None);
        assert_eq!(shared.single_env(0), None);
    }

    /// No env, no heap: building one claims guest memory. The first env of
    /// a shared memory builds and funds its one heap; envs of other stores
    /// on that memory get the same heap and claim nothing more.
    #[cfg(not(all(target_arch = "wasm32", feature = "js")))]
    #[test]
    fn the_first_env_builds_the_one_heap_of_a_shared_memory() {
        use wasmer_engine::{FunctionEnv, MemoryType, Store};

        const PAGE: u64 = wasmer_engine::WASM_PAGE_SIZE as u64;
        let budget = ResourceBudget::unlimited();
        let env_on = |memory: Memory| {
            let mut env = NapiEnv::new(
                Arc::clone(&budget),
                None,
                Arc::new(std::sync::Mutex::new(EnvRegistry::default())),
                Arc::new(AtomicBool::new(false)),
            );
            env.memory = Some(memory);
            env
        };
        let mut store_a = Store::default();
        let mut store_b = Store::new(store_a.engine().clone());
        let memory_a =
            Memory::new(&mut store_a, MemoryType::new(2, Some(2048), true).unwrap()).unwrap();
        let memory_b = memory_a.share_in_store(&store_a, &mut store_b).unwrap();
        let env_a = FunctionEnv::new(&mut store_a, env_on(memory_a.clone()));
        let env_b = FunctionEnv::new(&mut store_b, env_on(memory_b));
        let heap_for = |env: &FunctionEnv<NapiEnv>, store: &mut Store| {
            NapiEnv::guest_heap_for_env(&mut env.clone().into_mut(store))
        };
        let size = |store: &Store| memory_a.view(store).data_size();
        assert!(env_a.as_ref(&store_a).guest_heap.is_none());
        assert!(env_b.as_ref(&store_b).guest_heap.is_none());
        assert_eq!(size(&store_a), 2 * PAGE);
        assert_eq!(budget.snapshot().wasm_linear, 0);

        let heap = heap_for(&env_a, &mut store_a).expect("the first env builds the heap");
        let funded = size(&store_a);
        assert!(funded >= 2 * PAGE + 16 * 1024 * 1024, "funded to {funded}");
        assert_eq!(budget.snapshot().wasm_linear, funded - 2 * PAGE);
        // Store-free allocations have an arena to draw on.
        let offset = heap.alloc(1024, false).expect("arena allocation");
        assert!(heap.free_offset(offset));

        let again = heap_for(&env_a, &mut store_a).unwrap();
        assert!(Arc::ptr_eq(&again, &heap));
        let other_store = heap_for(&env_b, &mut store_b).unwrap();
        assert!(Arc::ptr_eq(&other_store, &heap));
        assert_eq!(size(&store_a), funded);
        assert_eq!(budget.snapshot().wasm_linear, funded - 2 * PAGE);
    }
}
