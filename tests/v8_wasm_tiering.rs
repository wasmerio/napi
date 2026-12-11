#![cfg(not(target_arch = "wasm32"))]

//! Metered wasm code with V8's dynamic tiering (`liftoff_only: false`):
//! optimized code replaces baseline code, V8 frees the dead baseline code,
//! and the charge follows. Own binary: tiering is a process-wide setting.

use std::{
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

mod v8_lane;
use v8_lane::{Caps, Lane, MIB, configure_engine, process_stats};

#[test]
fn code_freed_after_tier_up_is_uncharged() {
    let mut limits = wasmer_napi::WasmEngineLimits::default();
    limits.liftoff_only = false;
    configure_engine(&limits);
    let lane = Lane::metered(512 * MIB, Caps::default());
    let acct = Arc::clone(&lane.accountant);
    let env = lane.env();
    env.load_wasmgen();
    let before = process_stats().code_decommitted_bytes;
    // Hot functions tier up on the context's lane; the baseline code they
    // leave behind is collected by V8's wasm code GC and decommitted.
    env.eval(
        "globalThis.inst = new WebAssembly.Instance(new WebAssembly.Module(wasmgen.loads(128, 400)));
         for (let round = 0; round < 200; round++)
           for (let n = 0; n < 128; n++) inst.exports['f' + n](0);
         ''",
    );
    // Let background tier-up finish and code GC run, until this context's
    // code charge drops below its peak while the module lives. The GC waits
    // for the isolate's report, which a foreground task posts at an
    // event-loop checkpoint.
    let deadline = Instant::now() + Duration::from_secs(30);
    while acct.code() >= acct.peak_code() && Instant::now() < deadline {
        env.eval(
            "for (let round = 0; round < 20; round++)
               for (let n = 0; n < 128; n++) inst.exports['f' + n](0);
             ''",
        );
        env.checkpoint();
        env.gc_until(|| true);
        thread::sleep(Duration::from_millis(20));
    }
    let (peak, after) = (acct.peak_code(), acct.code());
    let decommitted = process_stats().code_decommitted_bytes - before;
    println!("peak charge {peak}, charge after churn {after}, decommitted {decommitted}");
    assert!(
        after < peak,
        "the code charge never dropped below its peak of {peak} bytes"
    );
    assert!(after > 0, "the live module's code is no longer charged");
    assert!(decommitted > 0, "V8 never decommitted code after tier-up");
    env.release();
    assert_eq!(acct.code(), 0, "tier-up churn leaked code charge");
    lane.finish();
}
