//! What a guest asks of V8 past the engine's own limits, for which V8 ends the
//! process, is an error or has a defined result: the process and its other
//! guests go on.
//!
//! A host that ends would take the test binary with it, so each test runs its
//! guests in a child process.

#![cfg(not(target_arch = "wasm32"))]

use std::sync::mpsc;

use wasmer_napi::NapiCtx;

mod wat_guest;
use wat_guest::{Guest, NAPI_INVALID_ARG, in_child};

/// Runs `check` on a guest without a memory budget and on one with, each next
/// to a guest that must work afterwards.
fn with_guests(check: impl Fn(&mut Guest)) {
    let (engine, module) = wat_guest::compile();
    let budgeted = NapiCtx::builder().total_memory_bytes(256 << 20).build();
    for ctx in [NapiCtx::default(), budgeted] {
        let (signal, _signals) = mpsc::channel();
        let mut neighbour = Guest::new(&NapiCtx::default(), &engine, &module, signal.clone());
        neighbour.create();
        let mut guest = Guest::new(&ctx, &engine, &module, signal);
        guest.create();
        check(&mut guest);
        assert_eq!(guest.number("6 * 7"), 42);
        assert_eq!(guest.release(), 0);
        assert_eq!(neighbour.number("6 * 7"), 42);
        assert_eq!(neighbour.release(), 0);
    }
}

#[test]
fn an_array_can_have_any_length() {
    in_child("an_array_can_have_any_length", || {
        with_guests(|guest| {
            for length in [
                0,
                1,
                100_000,
                // Past what V8 allocates up front, and past its largest store.
                (32 << 20) + 1,
                (128 << 20) + 1,
                i32::MAX as u32,
            ] {
                assert_eq!(guest.array(length), 0, "length {length}");
                assert_eq!(guest.install(), 0);
                let script = format!("Number(Array.isArray(shared) && shared.length === {length})");
                assert_eq!(guest.number(&script), 1, "length {length}");
            }
            // The last one is an array like any other.
            let script = "shared[2147483646] = 7; shared[5] = 1; shared.at(-1) + shared.indexOf(1)";
            assert_eq!(guest.number(script), 12);
            // Node takes the length as an int, and gives an empty array for a negative one.
            for length in [i32::MAX as u32 + 1, u32::MAX] {
                assert_eq!(guest.array(length), 0, "length {length}");
                assert_eq!(guest.install(), 0);
                let script = "Number(Array.isArray(shared) && shared.length === 0)";
                assert_eq!(guest.number(script), 1, "length {length}");
            }
        });
    });
}

#[test]
fn an_external_memory_change_out_of_range_is_refused() {
    in_child("an_external_memory_change_out_of_range_is_refused", || {
        with_guests(|guest| {
            let before = guest.adjust_external_memory(0);
            for change in [i64::MIN, -(1 << 40), 1 << 35, 1 << 40, i64::MAX] {
                assert_eq!(
                    guest.adjust_external_memory(change),
                    Err(NAPI_INVALID_ARG),
                    "change {change}"
                );
            }
            assert_eq!(guest.adjust_external_memory(0), before);
        });
    });
}

#[test]
fn a_guest_takes_back_only_the_external_memory_it_declared() {
    in_child(
        "a_guest_takes_back_only_the_external_memory_it_declared",
        || {
            with_guests(|guest| {
                // V8 counts the bytes of this buffer in the same total.
                assert_eq!(guest.number("var buffer = new ArrayBuffer(1 << 20); 1"), 1);
                let own = guest.adjust_external_memory(0).unwrap();
                assert!(own >= 1 << 20, "V8 counts {own} bytes");

                assert_eq!(guest.adjust_external_memory(-1), Ok(own));
                assert_eq!(guest.adjust_external_memory(-(1 << 20)), Ok(own));
                assert_eq!(guest.adjust_external_memory(1000), Ok(own + 1000));
                assert_eq!(guest.adjust_external_memory(-400), Ok(own + 600));
                assert_eq!(guest.adjust_external_memory(-(1 << 30)), Ok(own));

                // V8 takes the buffer's bytes back itself.
                assert_eq!(guest.number("buffer = undefined; 1"), 1);
                assert_eq!(guest.collect(), 0);
                assert!(guest.adjust_external_memory(0).unwrap() < own);
            });
        },
    );
}
