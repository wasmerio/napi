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
use wat_guest::{Fill, Guest, NAPI_INVALID_ARG, NAPI_PENDING_EXCEPTION, in_child};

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
                // The most V8 allocates up front, past that, and past its largest store.
                32 << 20,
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

/// Guests with a budget that keep `count` values of a size, and go on after the
/// heap limit stopped their env. The calls then fail, small values after a while.
fn values_past_the_heap_limit(test: &str, fills: &[(Fill, u32, u32)]) {
    in_child(test, || {
        let (engine, module) = wat_guest::compile();
        let (signal, _signals) = mpsc::channel();
        let mut neighbour = Guest::new(&NapiCtx::default(), &engine, &module, signal.clone());
        neighbour.create();
        for &(kind, size, count) in fills {
            let ctx = NapiCtx::builder().total_memory_bytes(160 << 20).build();
            let mut guest = Guest::new(&ctx, &engine, &module, signal.clone());
            guest.create();
            assert_eq!(guest.eval("new Set(Array(100_000).keys())"), 0);
            let status = guest.fill(kind, size, count);
            assert_eq!(status, NAPI_PENDING_EXCEPTION, "{kind:?} of {size}");
            assert_eq!(guest.release(), 0, "{kind:?} of {size}");
            assert_eq!(neighbour.number("6 * 7"), 42, "{kind:?} of {size}");
        }
    });
}

#[test]
fn arrays_past_the_heap_limit_are_refused() {
    let fills = [(Fill::Array, 32 << 20, 12), (Fill::Array, 1 << 20, 600)];
    values_past_the_heap_limit("arrays_past_the_heap_limit_are_refused", &fills);
}

#[test]
fn strings_past_the_heap_limit_are_refused() {
    let fills = [
        (Fill::Utf8, 1 << 20, 3500),
        (Fill::Latin1, 1 << 20, 3500),
        (Fill::Utf16, 1 << 20, 2000),
        // Small ones too, once there are many of them.
        (Fill::Latin1, 10_000, 200_000),
    ];
    values_past_the_heap_limit("strings_past_the_heap_limit_are_refused", &fills);
}

#[test]
fn other_values_past_the_heap_limit_are_refused() {
    let fills = [
        (Fill::BigIntWords, 1 << 18, 2000),
        (Fill::PreviewEntries, 0, 5000),
        (Fill::Object, 0, 60_000_000),
        (Fill::Shared, 0, 24_000_000),
    ];
    values_past_the_heap_limit("other_values_past_the_heap_limit_are_refused", &fills);
}

#[test]
fn strings_made_before_the_heap_limit_are_not_read_after_it() {
    let test = "strings_made_before_the_heap_limit_are_not_read_after_it";
    in_child(test, || {
        let (engine, module) = wat_guest::compile();
        let (signal, _signals) = mpsc::channel();
        let mut neighbour = Guest::new(&NapiCtx::default(), &engine, &module, signal.clone());
        neighbour.create();
        let ctx = NapiCtx::builder().total_memory_bytes(160 << 20).build();
        let mut guest = Guest::new(&ctx, &engine, &module, signal);
        guest.create();
        // V8 only allocates their 512 MiB when it reads them.
        let strings = [(); 6].map(|()| {
            let script = "('x' + 'abcdefghijklmno').repeat((1 << 25) - 2)";
            assert_eq!(guest.eval(script), 0);
            guest.last_value()
        });
        let status = guest.fill(Fill::Array, 1 << 20, 600);
        assert_eq!(status, NAPI_PENDING_EXCEPTION);
        for string in strings {
            assert_eq!(guest.string_length(string), NAPI_PENDING_EXCEPTION);
        }
        assert_eq!(guest.release(), 0);
        assert_eq!(neighbour.number("6 * 7"), 42);
    });
}

#[test]
fn an_exception_is_taken_unformatted_past_the_heap_limit() {
    let test = "an_exception_is_taken_unformatted_past_the_heap_limit";
    in_child(test, || {
        let (engine, module) = wat_guest::compile();
        let (signal, _signals) = mpsc::channel();
        let mut neighbour = Guest::new(&NapiCtx::default(), &engine, &module, signal.clone());
        neighbour.create();
        let ctx = NapiCtx::builder().total_memory_bytes(400 << 20).build();
        let mut guest = Guest::new(&ctx, &engine, &module, signal);
        guest.create();
        // Of 1 GiB, which V8 allocates when it reads it.
        let script = "(String.fromCharCode(0x100) + 'abcdefghijklmno').repeat((1 << 25) - 2)";
        assert_eq!(guest.eval(script), 0);
        let string = guest.last_value();
        // V8 has not looked at the lines of this script yet.
        let script = "(0, eval)('\\n'.repeat(60_000_000) + 'throw null')";
        assert_eq!(guest.eval(script), NAPI_PENDING_EXCEPTION);
        assert_eq!(guest.string_length(string), 0);
        guest.collect();
        assert_eq!(guest.string_length(string), NAPI_PENDING_EXCEPTION);
        assert_eq!(guest.clear_exception(), 0);
        assert_eq!(guest.release(), 0);
        assert_eq!(neighbour.number("6 * 7"), 42);
    });
}
