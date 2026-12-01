#![cfg(feature = "cli")]

//! Metered V8 WebAssembly for WASIX guests in a managed context: the guest
//! sees WebAssembly in its root and `vm` contexts, refused memory growth
//! stays a recoverable JS error, and a context past its code budget is
//! stopped through the provider's stop path and reported to the embedder
//! before the guest sees its script fail.
//!
//! These need the guest `.wasm` files, which `tests/build-test-wasix.sh`
//! builds with `wasixcc`.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use wasmer_napi::{
    ManagedV8Lane, NapiCtx, NapiLimitExceeded, NapiMemoryAccountant, NapiRuntimeHooks,
    WasmEngineLimits, WasmLimits, WasmPolicy,
};

mod common;
use common::{build_wasix_test, run_guest};

const MIB: u64 = 1024 * 1024;

/// An embedder accountant whose terminal charge has no side effects.
///
/// Soft charges (wasm memory and code here) are refused past a quota,
/// leaving the rest of the limit to the V8 heap: the heap grows in steps
/// charged terminally, so a wasm memory that took the whole limit would stop
/// the context at its next heap step. The first soft refusal (the guest's
/// memory bomb) adds `soft_room` to the quota, for the code bomb that
/// follows.
#[derive(Default)]
struct Accountant {
    limit: u64,
    soft_quota: AtomicU64,
    soft_room: u64,
    /// Soft grants never return to the quota: the guest only grows its
    /// memories and commits code.
    soft_granted: AtomicU64,
    soft_denials: AtomicU64,
    charged: AtomicU64,
    exceeded: Mutex<Vec<NapiLimitExceeded>>,
}

impl Accountant {
    fn new(limit: u64, soft_quota: u64, soft_room: u64) -> Arc<Self> {
        Arc::new(Self {
            limit,
            soft_quota: AtomicU64::new(soft_quota),
            soft_room,
            ..Default::default()
        })
    }
}

impl NapiMemoryAccountant for Accountant {
    fn memory_limit(&self) -> u64 {
        self.limit
    }
    fn memory_charged(&self) -> u64 {
        self.charged.load(Ordering::SeqCst)
    }
    fn try_charge(&self, bytes: u64) -> bool {
        self.charged
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                current
                    .checked_add(bytes)
                    .filter(|total| *total <= self.limit)
            })
            .is_ok()
    }
    fn try_charge_soft(&self, bytes: u64) -> bool {
        let quota = self.soft_quota.load(Ordering::SeqCst);
        let granted = self
            .soft_granted
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |granted| {
                granted.checked_add(bytes).filter(|total| *total <= quota)
            })
            .is_ok()
            && self.try_charge(bytes);
        if !granted && self.soft_denials.fetch_add(1, Ordering::SeqCst) == 0 {
            self.soft_quota.fetch_add(self.soft_room, Ordering::SeqCst);
        }
        granted
    }
    fn uncharge(&self, bytes: u64) {
        self.charged.fetch_sub(bytes, Ordering::SeqCst);
    }
    fn limit_exceeded(&self, limit: NapiLimitExceeded) {
        // Hold back the provider's stop helper: the report then only arrives
        // in time if the guest's failing N-API call delivers or awaits it.
        if thread::current().name() == Some("napi-wasm-stop") {
            thread::sleep(Duration::from_secs(1));
        }
        self.exceeded.lock().unwrap().push(limit);
    }
}

/// Managed hooks with metered WebAssembly and one lazily started lane.
fn metered_hooks(accountant: Arc<Accountant>, limits: WasmLimits) -> NapiRuntimeHooks {
    wasmer_napi::configure_wasm_engine(&WasmEngineLimits::default()).unwrap();
    let lane_slot: Arc<Mutex<Option<Arc<ManagedV8Lane>>>> = Arc::new(Mutex::new(None));
    NapiCtx::builder()
        .memory_accountant(accountant)
        .webassembly(WasmPolicy::EnabledMetered(limits))
        .build_managed_imports(Arc::new(move || {
            let mut slot = lane_slot.lock().unwrap();
            if let Some(lane) = &*slot {
                return Ok(Arc::clone(lane));
            }
            let lane = ManagedV8Lane::new(256, Arc::new(|| Box::new(())), Arc::new(|| {}))?;
            let worker = Arc::clone(&lane);
            thread::Builder::new()
                .name("napi-test-lane".into())
                .spawn(move || worker.run())?;
            *slot = Some(Arc::clone(&lane));
            Ok(lane)
        }))
}

fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn metered_policy_exposes_webassembly_to_guests() {
    let wasm = build_wasix_test("test_js_wasm_enabled");
    let accountant = Accountant::new(1024 * MIB, u64::MAX, 0);
    let hooks = metered_hooks(Arc::clone(&accountant), WasmLimits::default());
    let (exit_code, stdout, stderr) = run_guest(hooks.context(), &wasm).unwrap();
    assert_eq!(exit_code, 0, "{stdout}\n{stderr}");
    // The env's own realm and realms that allow wasm code generation compile
    // and grow memory; a realm with wasm code generation disabled refuses.
    assert!(stdout.contains("JS_WASM_ENABLED_OK"), "{stdout}\n{stderr}");
}

/// Runs the metered guest, whose code bomb must be stopped, and returns the
/// limits reported by the time the guest has exited.
fn run_code_bomb(accountant: &Arc<Accountant>, limits: WasmLimits) -> Vec<NapiLimitExceeded> {
    let wasm = build_wasix_test("test_js_wasm_metered");
    let hooks = metered_hooks(Arc::clone(accountant), limits);
    let budget = hooks.budget();
    let (exit_code, stdout, stderr) = run_guest(hooks.context(), &wasm).unwrap();
    let exceeded = accountant.exceeded.lock().unwrap().clone();
    assert_eq!(exit_code, 0, "{stdout}\n{stderr}");
    assert!(
        stdout.contains("WASM_SOFT_DENIALS_OK"),
        "{stdout}\n{stderr}"
    );
    assert!(
        stdout.contains("CODE_BOMB_STATUS=10"),
        "the code bomb was not stopped: {stdout}\n{stderr}"
    );
    // The guest's script caught the refused growth and went on.
    assert!(accountant.soft_denials.load(Ordering::SeqCst) > 0);
    // The guest's environments are gone; so is every wasm charge.
    wait_for("isolate teardown", || budget.snapshot().live_isolates == 0);
    let usage = budget.snapshot();
    assert_eq!(
        (usage.v8_wasm_memory, usage.v8_wasm_code),
        (0, 0),
        "{usage:?}"
    );
    exceeded
}

#[test]
fn metered_guest_is_denied_softly_and_stopped_past_its_code_budget() {
    // The code budget stops the code bomb long before it fills the room.
    let accountant = Accountant::new(768 * MIB, 256 * MIB, 64 * MIB);
    let mut limits = WasmLimits::default();
    limits.code_budget_bytes = 512 * 1024;
    let exceeded = run_code_bomb(&accountant, limits);
    assert!(
        matches!(
            exceeded.as_slice(),
            [NapiLimitExceeded::WasmCodeBudget { budget: 524288, committed }] if *committed > 524288
        ),
        "{exceeded:?}"
    );
}

#[test]
fn metered_guest_is_stopped_when_its_code_does_not_fit_in_memory() {
    // Room for less than the code bomb's code once the memory bomb was
    // refused.
    let accountant = Accountant::new(768 * MIB, 256 * MIB, 512 * 1024);
    let exceeded = run_code_bomb(&accountant, WasmLimits::default());
    assert!(
        matches!(
            exceeded.as_slice(),
            [NapiLimitExceeded::WasmCodeMemory { limit, .. }] if *limit == 768 * MIB
        ),
        "{exceeded:?}"
    );
}
