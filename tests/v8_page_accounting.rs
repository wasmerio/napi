#![cfg(not(target_arch = "wasm32"))]

//! Page-allocator accounting for buffers V8 commits outside the
//! `ArrayBuffer::Allocator`: resizable `ArrayBuffer`s and growable
//! `SharedArrayBuffer`s reserve address space and commit it page by page.
//!
//! Every test binds an embedder lane with its own accountant, as a managed
//! embedder does, in a managed process. No test may create an environment
//! without a lane: that would start the standalone pool and switch the
//! process to the lenient mixed-mode rule.

use std::{
    ffi::c_void,
    ptr,
    sync::{Arc, Barrier, atomic::Ordering},
    thread,
    time::Instant,
};

mod v8_lane;
use v8_lane::{Caps, Env, Lane, MIB, outcome};

const NO_ACCESS: i32 = 0;
const READ_WRITE: i32 = 2;

unsafe extern "C" {
    fn snapi_v8_page_charge_denials() -> u64;
    fn snapi_v8_test_code_detach_regions_visited() -> usize;
    fn snapi_v8_unattributed_page_reservations() -> u64;
    fn snapi_v8_standalone_pool_created() -> bool;
    fn snapi_v8_test_allocate_page_size() -> usize;
    fn snapi_v8_test_commit_page_size() -> usize;
    fn snapi_v8_test_page_reserve(
        hint: *mut c_void,
        length: usize,
        alignment: usize,
    ) -> *mut c_void;
    fn snapi_v8_test_page_set_permissions(
        address: *mut c_void,
        length: usize,
        access: i32,
        metered: bool,
    ) -> bool;
    fn snapi_v8_test_page_free(address: *mut c_void, length: usize) -> bool;
}

// Reservations must honor the allocator's alignment. Permissions and
// charges use its commit granularity, which can differ from the alignment.
// Query after creating an environment, when V8 has installed the allocator.
fn page_sizes() -> (usize, usize) {
    let alignment = unsafe { snapi_v8_test_allocate_page_size() };
    let page = unsafe { snapi_v8_test_commit_page_size() };
    assert!(alignment.is_power_of_two() && page.is_power_of_two());
    assert_eq!(alignment % page, 0);
    (alignment, page)
}

/// V8 reserves far more for its cages and code ranges than it uses: a core
/// dump leaves the unused parts out.
#[cfg(target_os = "linux")]
#[test]
fn unused_reservations_are_not_dumped() {
    let lane = Lane::new(64 * MIB);
    let env = lane.env();
    let maps = std::fs::read_to_string("/proc/self/smaps").unwrap();
    let (mut size, mut cages, mut ranges) = (0, 0, 0);
    for line in maps.lines() {
        if let Some(kib) = line.strip_prefix("Size:") {
            size = kib.trim().trim_end_matches(" kB").parse::<u64>().unwrap() * 1024;
        } else if let Some(flags) = line.strip_prefix("VmFlags:") {
            let has = |flag| flags.split_whitespace().any(|f| f == flag);
            let range = has("ex") && has("wr") && size >= 64 * MIB;
            let cage = size >= 1024 * MIB;
            if range || cage {
                assert!(has("dd"), "{size} unused bytes would be dumped");
            }
            ranges += u32::from(range);
            cages += u32::from(cage);
        }
    }
    assert!(ranges > 0 && cages > 0);
    env.release();
    lane.finish();
}

#[test]
fn resizable_buffers_charge_commits_and_deny_softly() {
    let lane = Lane::new(64 * MIB);
    let env = lane.env();
    let acct = Arc::clone(&lane.accountant);
    let page = page_sizes().1 as u64;
    let denials = unsafe { snapi_v8_page_charge_denials() };

    // A reservation alone is not charged.
    env.eval("globalThis.ab = new ArrayBuffer(0, { maxByteLength: 1 << 30 }); ''");
    assert_eq!(acct.charged(), 0);

    env.eval("ab.resize(16 << 20); new Uint8Array(ab).fill(1); ''");
    assert_eq!(acct.charged(), 16 * MIB);

    // Shrinking decommits the suffix (ResizeInPlace at an offset).
    env.eval("ab.resize((4 << 20) + 1); ''");
    assert_eq!(acct.charged(), 4 * MIB + page);

    // Growth past the limit is a RangeError; the buffer and context survive.
    assert_eq!(env.eval(&outcome("ab.resize(128 << 20)")), "RangeError");
    assert_eq!(acct.charged(), 4 * MIB + page);
    assert_eq!(
        env.eval("String(ab.byteLength)"),
        ((4 << 20) + 1).to_string()
    );
    assert!(unsafe { snapi_v8_page_charge_denials() } > denials);
    assert!(acct.denied.load(Ordering::SeqCst) > 0);

    // Growable SharedArrayBuffers share the path.
    env.eval("globalThis.sab = new SharedArrayBuffer(0, { maxByteLength: 1 << 30 }); sab.grow(8 << 20); ''");
    assert_eq!(acct.charged(), 12 * MIB + page);
    assert_eq!(env.eval(&outcome("sab.grow(256 << 20)")), "RangeError");
    assert_eq!(env.eval("String(sab.byteLength)"), (8u64 << 20).to_string());

    // An initial commit past the limit fails construction gracefully.
    assert_eq!(
        env.eval(&outcome(
            "new ArrayBuffer(100 << 20, { maxByteLength: 200 << 20 })"
        )),
        "RangeError"
    );
    assert_eq!(acct.charged(), 12 * MIB + page);

    // Freed capacity can be used again.
    env.eval("ab.resize(0); ab.resize(48 << 20); ''");
    assert_eq!(acct.charged(), 56 * MIB);

    env.release();
    assert_eq!(acct.charged(), 0, "teardown left a charge behind");
    lane.finish();
}

#[test]
fn a_lane_keeps_its_first_page_accountant() {
    let lane = Lane::new(MIB);
    // A second attach is refused and leaves ownership with the first.
    assert!(!lane.attach_page_accountant());
    lane.env().release();
    lane.finish();
}

#[test]
fn many_buffers_are_charged_and_released_on_teardown() {
    let lane = Lane::new(256 * MIB);
    let env = lane.env();
    let acct = Arc::clone(&lane.accountant);
    env.eval(
        "globalThis.bufs = [];
         for (let i = 0; i < 512; i++) {
           const b = new ArrayBuffer(0, { maxByteLength: 16 << 20 });
           b.resize(64 << 10);
           bufs.push(b);
         } ''",
    );
    assert_eq!(acct.charged(), 512 * 64 * 1024);

    // Keep the regions live while deleting unrelated lanes in a process
    // without wasm code metering. Even attaching wasm accounting should
    // cause no region visits here.
    let visited = unsafe { snapi_v8_test_code_detach_regions_visited() };
    Lane::new(MIB).finish();
    assert_eq!(
        unsafe { snapi_v8_test_code_detach_regions_visited() },
        visited
    );
    Lane::metered(MIB, Caps::default()).finish();
    assert_eq!(
        unsafe { snapi_v8_test_code_detach_regions_visited() },
        visited
    );
    assert_eq!(acct.charged(), 512 * 64 * 1024);

    env.release();
    assert_eq!(acct.charged(), 0);
    lane.finish();
}

#[test]
fn concurrent_contexts_charge_their_own_accountants() {
    const LIMIT: u64 = 32 * MIB;
    let workers: Vec<_> = (0..4)
        .map(|_| {
            thread::spawn(|| {
                let lane = Lane::new(LIMIT);
                let env = lane.env();
                let grown = env.eval(
                    "const b = new ArrayBuffer(0, { maxByteLength: 1 << 30 });
                     let n = 0;
                     try { for (;;) { b.resize((n + 1) << 20); n++; } } catch (e) {
                       if (!(e instanceof RangeError)) throw e;
                     }
                     globalThis.keep = b; String(n)",
                );
                assert_eq!(grown, (LIMIT / MIB).to_string());
                assert_eq!(lane.accountant.charged(), LIMIT);
                env.release();
                assert_eq!(lane.accountant.charged(), 0);
                lane.finish();
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
}

#[test]
fn shared_buffer_grown_by_two_contexts_is_charged_once() {
    let lane = Lane::new(64 * MIB);
    let acct = Arc::clone(&lane.accountant);
    let first = lane.env();
    first.eval("globalThis.sab = new SharedArrayBuffer(0, { maxByteLength: 1 << 30 }); sab.grow(8 << 20); ''");
    assert_eq!(acct.charged(), 8 * MIB);

    // Post the buffer to a second context (a worker sharing the lane). An
    // environment is released on the thread that created it.
    let message = first.message("sab");
    let (grown_tx, grown_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    thread::scope(|scope| {
        let lane = &lane;
        let worker = scope.spawn(move || {
            let second = lane.env();
            second.receive(message, c"shared");
            second.eval("shared.grow(16 << 20); new Uint8Array(shared)[0] = 7; ''");
            grown_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            second.release();
        });
        grown_rx.recv().unwrap();
        assert_eq!(
            acct.charged(),
            16 * MIB,
            "a shared commit was charged twice"
        );
        assert_eq!(
            first.eval("String(sab.byteLength + new Uint8Array(sab)[0])"),
            (16 * MIB + 7).to_string()
        );

        // The reserving context's teardown does not free a buffer still
        // shared.
        first.release();
        assert_eq!(acct.charged(), 16 * MIB);
        release_tx.send(()).unwrap();
        worker.join().unwrap();
    });
    assert_eq!(acct.charged(), 0);
    lane.finish();
}

#[test]
fn classification_and_fail_closed_rule() {
    let lane = Lane::new(MIB);
    // Initializes the runtime (and the metering allocator) on this lane.
    lane.env().release();
    assert!(!unsafe { snapi_v8_standalone_pool_created() });
    let acct = Arc::clone(&lane.accountant);
    let (alignment, page) = page_sizes();

    // A buffer-shaped reservation no context can be billed for is refused.
    let unattributed = unsafe { snapi_v8_unattributed_page_reservations() };
    assert!(
        unsafe { snapi_v8_test_page_reserve(ptr::null_mut(), MIB as usize, alignment) }.is_null()
    );
    assert!(unsafe { snapi_v8_unattributed_page_reservations() } > unattributed);

    // Large-alignment reservations are V8's own and pass unmetered.
    let cage = unsafe { snapi_v8_test_page_reserve(ptr::null_mut(), 1 << 30, 1 << 30) };
    assert!(!cage.is_null());
    assert!(unsafe { snapi_v8_test_page_set_permissions(cage, page, READ_WRITE, true) });
    assert_eq!(acct.charged(), 0);
    assert!(unsafe { snapi_v8_test_page_free(cage, 1 << 30) });

    let _bound = lane.bind();
    let region =
        unsafe { snapi_v8_test_page_reserve(ptr::null_mut(), 4 * MIB as usize, alignment) };
    assert!(!region.is_null());
    assert!(unsafe { snapi_v8_test_page_set_permissions(region, 512 << 10, READ_WRITE, true) });
    assert_eq!(acct.charged(), 512 << 10);
    // A decommit inside the committed prefix keeps the conservative charge.
    let middle = unsafe { region.cast::<u8>().add(page) }.cast();
    assert!(unsafe { snapi_v8_test_page_set_permissions(middle, page, NO_ACCESS, true) });
    assert_eq!(acct.charged(), 512 << 10);
    // A suffix decommit returns it.
    let tail = unsafe { region.cast::<u8>().add(256 << 10) }.cast();
    assert!(unsafe { snapi_v8_test_page_set_permissions(tail, 256 << 10, NO_ACCESS, true) });
    assert_eq!(acct.charged(), 256 << 10);
    // A commit over the limit is refused before the kernel call.
    assert!(!unsafe {
        snapi_v8_test_page_set_permissions(region, 2 * MIB as usize, READ_WRITE, true)
    });
    assert_eq!(acct.charged(), 256 << 10);
    assert!(unsafe { snapi_v8_test_page_free(region, 4 * MIB as usize) });
    assert_eq!(acct.charged(), 0);
    drop(_bound);
    lane.finish();
}

#[test]
fn shared_buffer_grown_concurrently_is_charged_for_its_final_size() {
    let lane = Lane::new(256 * MIB);
    let acct = Arc::clone(&lane.accountant);
    // A context is driven by the thread that created it, like a worker.
    let (message_tx, message_rx) = std::sync::mpsc::channel();
    let grown = Barrier::new(2);
    let released = Barrier::new(2);
    // Interleaved grows to different sizes; a smaller grow that loses the
    // race throws, the larger one wins.
    let grow = |env: &Env, offset: u32| {
        env.eval(&format!(
            "for (let l = 0; l < 64; l++) {{
               try {{ sab.grow((l << 20) + {offset}); }} catch (e) {{
                 if (!(e instanceof RangeError)) throw e;
               }}
             }} ''"
        ))
    };
    let (a, b) = thread::scope(|scope| {
        let (lane, grown, released, acct, grow) = (&lane, &grown, &released, &acct, &grow);
        let a = scope.spawn(move || {
            let env = lane.env();
            env.eval("globalThis.sab = new SharedArrayBuffer(0, { maxByteLength: 1 << 30 }); ''");
            message_tx.send(env.message("sab")).unwrap();
            grown.wait();
            grow(&env, 1 << 20);
            released.wait();
            let result = env.eval("String(sab.byteLength)");
            env.release();
            result
        });
        let b = scope.spawn(move || {
            let env = lane.env();
            env.receive(message_rx.recv().unwrap(), c"sab");
            grown.wait();
            grow(&env, 1 << 19);
            released.wait();
            let result = env.eval("String(sab.byteLength)");
            assert_eq!(acct.charged(), 64 * MIB);
            env.release();
            result
        });
        (a.join().unwrap(), b.join().unwrap())
    });
    assert_eq!(a, (64u64 << 20).to_string());
    assert_eq!(b, a);
    assert_eq!(acct.charged(), 0);
    lane.finish();
}

#[test]
fn garbage_collected_buffers_are_uncharged_while_the_context_lives() {
    let lane = Lane::new(256 * MIB);
    let acct = Arc::clone(&lane.accountant);
    let lane_thread = lane.worker.as_ref().unwrap().thread().id();
    let env = lane.env();
    env.eval(
        "globalThis.bufs = [];
         for (let i = 0; i < 64; i++) {
           const b = new ArrayBuffer(0, { maxByteLength: 16 << 20 });
           b.resize(1 << 20);
           bufs.push(b);
         } ''",
    );
    assert_eq!(acct.charged(), 64 * MIB);
    env.eval("bufs = null; ''");
    assert!(
        env.gc_until(|| acct.charged() == 0),
        "dead buffers stayed charged"
    );
    let threads = acct.uncharged_on.lock().unwrap().clone();
    let on_lane = threads.iter().filter(|id| **id == lane_thread).count();
    println!("{} uncharges, {on_lane} on the lane thread", threads.len());
    assert!(
        threads
            .iter()
            .all(|id| *id == lane_thread || *id == thread::current().id())
    );
    env.release();
    lane.finish();
}

#[test]
fn transferred_buffers_move_their_charge() {
    let lane = Lane::new(64 * MIB);
    let acct = Arc::clone(&lane.accountant);
    let env = lane.env();
    env.eval("globalThis.ab = new ArrayBuffer(0, { maxByteLength: 64 << 20 }); ab.resize(12 << 20); new Uint8Array(ab)[1] = 9; ''");
    assert_eq!(acct.charged(), 12 * MIB);

    // A resizable transfer keeps the buffer resizable; the old one detaches.
    assert_eq!(
        env.eval(
            "globalThis.t = ab.transfer(); String(ab.detached) + t.resizable + new Uint8Array(t)[1]"
        ),
        "truetrue9"
    );
    assert!(
        env.gc_until(|| acct.charged() == 12 * MIB),
        "charged {}",
        acct.charged()
    );
    assert_eq!(
        env.eval("globalThis.t2 = t.transfer(20 << 20); String(t2.byteLength)"),
        (20u64 << 20).to_string()
    );
    assert!(
        env.gc_until(|| acct.charged() == 20 * MIB),
        "charged {}",
        acct.charged()
    );
    // A transfer to a new length copies: old and new are charged together
    // until the old one is freed, so near the limit it is a RangeError.
    assert_eq!(acct.peak(), 32 * MIB);

    // A fixed-length transfer leaves the page allocator entirely.
    assert_eq!(
        env.eval(
            "globalThis.f = t2.transferToFixedLength(); String(f.resizable) + new Uint8Array(f)[1]"
        ),
        "false9"
    );
    assert!(
        env.gc_until(|| acct.charged() == 0),
        "charged {}",
        acct.charged()
    );
    env.release();
    lane.finish();
}

#[test]
fn excluded_ranges_are_trimmed_and_overflow_stays_correct() {
    const GIB: usize = 1 << 30;
    let lane = Lane::new(64 * MIB);
    lane.env().release();
    let (alignment, page) = page_sizes();
    let acct = Arc::clone(&lane.accountant);

    // A cage-shaped reservation is excluded from metering. Unmapping part of
    // it must end the exclusion there, or a buffer reserved in the freed
    // space would commit unmetered.
    let cage = unsafe { snapi_v8_test_page_reserve(ptr::null_mut(), GIB, GIB) };
    assert!(!cage.is_null());
    let upper = unsafe { cage.cast::<u8>().add(GIB / 2) }.cast::<c_void>();
    assert!(unsafe { snapi_v8_test_page_free(upper, GIB / 2) });
    {
        let _bound = lane.bind();
        let region = unsafe { snapi_v8_test_page_reserve(upper, 4 * MIB as usize, alignment) };
        assert!(!region.is_null());
        // Placement is only a hint: another test may have mapped the freed
        // space meanwhile. Then there is nothing to check here.
        if region == upper {
            assert!(unsafe {
                snapi_v8_test_page_set_permissions(region, MIB as usize, READ_WRITE, true)
            });
            assert_eq!(
                acct.charged(),
                MIB,
                "a buffer inside a freed exclusion went unmetered"
            );
        } else {
            println!("the placement hint was not honored; skipping the freed-exclusion check");
        }
        assert!(unsafe { snapi_v8_test_page_free(region, 4 * MIB as usize) });
        assert_eq!(acct.charged(), 0);
    }
    assert!(unsafe { snapi_v8_test_page_free(cage, GIB / 2) });

    // More cage-shaped reservations than the table holds: the rest take the
    // locked path, still pass through, and buffers are still charged.
    let cages: Vec<_> = (0..20)
        .map(|_| unsafe { snapi_v8_test_page_reserve(ptr::null_mut(), GIB, GIB) })
        .collect();
    for cage in &cages {
        assert!(!cage.is_null());
        assert!(unsafe { snapi_v8_test_page_set_permissions(*cage, page, READ_WRITE, true) });
        assert!(unsafe { snapi_v8_test_page_set_permissions(*cage, page, NO_ACCESS, true) });
    }
    assert_eq!(acct.charged(), 0);
    {
        let _bound = lane.bind();
        let region =
            unsafe { snapi_v8_test_page_reserve(ptr::null_mut(), 4 * MIB as usize, alignment) };
        assert!(unsafe {
            snapi_v8_test_page_set_permissions(region, MIB as usize, READ_WRITE, true)
        });
        assert_eq!(acct.charged(), MIB);
        assert!(unsafe { snapi_v8_test_page_free(region, 4 * MIB as usize) });
    }
    for cage in cages {
        assert!(unsafe { snapi_v8_test_page_free(cage, GIB) });
    }
    assert_eq!(acct.charged(), 0);
    lane.finish();
}

/// Hot-path cost of the wrapper for V8's own pages (heap pages live in
/// excluded process-wide reservations). Run with `--ignored --nocapture`.
#[test]
#[ignore]
fn set_permissions_hot_path_overhead() {
    const ITERATIONS: usize = 200_000;
    let lane = Lane::new(64 * MIB);
    let env = lane.env();
    let (_, page) = page_sizes();
    // Keep one tracked region alive so the filter cannot short-circuit on an
    // empty region map.
    env.eval("globalThis.ab = new ArrayBuffer(0, { maxByteLength: 1 << 20 }); ab.resize(1); ''");
    let cage = unsafe { snapi_v8_test_page_reserve(ptr::null_mut(), 1 << 30, 1 << 30) };
    assert!(!cage.is_null());
    let run = |metered: bool| {
        let start = Instant::now();
        for _ in 0..ITERATIONS {
            assert!(unsafe { snapi_v8_test_page_set_permissions(cage, page, READ_WRITE, metered) });
            assert!(unsafe { snapi_v8_test_page_set_permissions(cage, page, NO_ACCESS, metered) });
        }
        start.elapsed().as_nanos() as f64 / (2 * ITERATIONS) as f64
    };
    for round in 0..5 {
        let inner = run(false);
        let metered = run(true);
        println!(
            "round {round}: inner {inner:.1} ns/op, metered {metered:.1} ns/op, delta {:.1} ns",
            metered - inner
        );
    }
    assert!(unsafe { snapi_v8_test_page_free(cage, 1 << 30) });
    env.release();
    lane.finish();
}
