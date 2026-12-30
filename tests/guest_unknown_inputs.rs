//! A value the provider does not know is refused, never read as another one, so
//! that a later release can give it a meaning. One table for V8 and the
//! host-JS backend. A new enum, flag or versioned struct needs a row.

#![cfg(any(not(target_arch = "wasm32"), feature = "js"))]

use std::fmt::Write;

use wasmer_engine::{AsStoreMut, Instance, Module, Store, TypedFunction};
use wasmer_napi::NapiCtx;

const OK: i32 = 0;
const INVALID_ARG: i32 = 1;
const GENERIC_FAILURE: i32 = 9;

/// Where the guest keeps the handles that `SETUP` makes, and `INPUT`, the words
/// under test.
const ENV: u32 = 0x100;
const OBJECT: u32 = 0x108;
const BUFFER: u32 = 0x10c;
const ERROR: u32 = 0x110;
const TEXT: u32 = 0x114;
const FUNCTION: u32 = 0x11c;
const KEYS: u32 = 0x118;
const JS_SOURCE: u32 = 0x130;
const INPUT: u32 = 0x200;
const OUT: u32 = 0x300;

/// A word of the input.
#[derive(Clone, Copy)]
enum Word {
    Value(u32),
    /// The handle stored at this address.
    Handle(u32),
    /// The value under test.
    Tested,
}
use Word::{Handle as H, Tested as T, Value as V};

/// An argument of the call.
#[derive(Clone, Copy)]
enum Arg {
    Value(u32),
    /// The word at this address.
    Load(u32),
}
use Arg::{Load as L, Value as A};

struct Row {
    import: &'static str,
    input: &'static str,
    args: &'static [Arg],
    words: &'static [Word],
    /// Values that succeed. None where a success could not be repeated.
    known: &'static [u32],
    unknown: &'static [u32],
    host_js: HostJs,
}

#[derive(Clone, Copy, PartialEq)]
enum HostJs {
    Same,
    /// The backend does not implement the call: it fails with
    /// `napi_generic_failure`, whatever the value.
    Unsupported,
    /// The call suspends the guest, which this test cannot do.
    NotCalled,
}

const E: Arg = L(ENV);
const I: Arg = L(INPUT);
const S: Arg = A(INPUT);
const R: Arg = A(OUT);
const NEGATIVE: u32 = u32::MAX;

const fn row(
    import: &'static str,
    input: &'static str,
    args: &'static [Arg],
    words: &'static [Word],
    known: &'static [u32],
    unknown: &'static [u32],
) -> Row {
    Row {
        import,
        input,
        args,
        words,
        known,
        unknown,
        host_js: HostJs::Same,
    }
}

const fn v8_only(row: Row) -> Row {
    let host_js = HostJs::Unsupported;
    Row { host_js, ..row }
}

const fn suspends(row: Row) -> Row {
    let host_js = HostJs::NotCalled;
    Row { host_js, ..row }
}

/// Not here, because Node ignores what it does not know: the bits of `napi_key_filter`, also
/// in `unofficial_napi_get_own_non_index_properties`, and of `napi_property_attributes`.
#[rustfmt::skip]
const ROWS: &[Row] = &[
    row("unofficial_napi_configure_runtime", "size", &[S], &[T, V(1), V(0), V(0)], &[16, 20], &[0, 15]),
    row("unofficial_napi_configure_runtime", "version", &[S], &[V(16), T, V(0), V(0)], &[1], &[0, 2]),
    row("unofficial_napi_create_env", "size", &[A(8), S, R, A(OUT + 8)], &[T, V(1), V(0), V(0), V(0), V(0), V(0), V(0), V(0), V(0), V(0), V(0)], &[], &[0, 47]),
    row("unofficial_napi_create_env", "version", &[A(8), S, R, A(OUT + 8)], &[V(48), T, V(0), V(0), V(0), V(0), V(0), V(0), V(0), V(0), V(0), V(0)], &[], &[0, 2]),
    row("unofficial_napi_attach_env", "size", &[E, S, R], &[T, V(1), V(0), V(0), V(0), V(0), V(0), V(0)], &[], &[0, 31]),
    row("unofficial_napi_attach_env", "version", &[E, S, R], &[V(32), T, V(0), V(0), V(0), V(0), V(0), V(0)], &[1], &[0, 2]),

    row("napi_create_typedarray", "type", &[E, I, A(1), L(BUFFER), A(0), R], &[T], &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11], &[12, NEGATIVE]),
    row("unofficial_napi_create_guest_backed_typedarray", "type", &[E, I, A(1), A(OUT + 8), R], &[T], &[0, 11], &[12, NEGATIVE]),
    row("napi_get_all_property_names", "key_mode", &[E, L(OBJECT), I, A(0), A(0), R], &[T], &[0, 1], &[2, NEGATIVE]),
    row("napi_get_all_property_names", "key_conversion", &[E, L(OBJECT), A(1), A(0), I, R], &[T], &[0, 1], &[2, NEGATIVE]),
    row("unofficial_napi_define_lazy_data_properties", "attributes", &[E, L(OBJECT), L(KEYS), L(FUNCTION), I], &[T], &[7, 0], &[8, 1 << 10, NEGATIVE]),
    row("unofficial_napi_acquire_buffer_lease", "mode", &[E, L(BUFFER), A(0), A(8), I, R, A(OUT + 8)], &[T], &[1, 2, 3], &[0, 4, NEGATIVE]),
    v8_only(row("unofficial_napi_memory_pressure", "level", &[E, I], &[T], &[0, 1, 2], &[3, NEGATIVE])),
    suspends(row("unofficial_napi_event_loop_checkpoint", "mode", &[E, I, A(0), R], &[T], &[0, 1], &[2, NEGATIVE])),
    v8_only(row("unofficial_napi_get_error_metadata", "mode", &[E, L(ERROR), I, R], &[T], &[0, 1, 2, 3], &[4, NEGATIVE])),
    v8_only(row("unofficial_napi_profile_start", "kind", &[E, I, R, A(OUT + 8)], &[T], &[1, 2], &[0, 3, NEGATIVE])),

    row("unofficial_napi_create_realm", "size", &[E, S, R, A(0)], &[T, V(1), V(0), V(0), V(0), V(0), V(0x101)], &[28, 32], &[0, 27]),
    row("unofficial_napi_create_realm", "version", &[E, S, R, A(0)], &[V(28), T, V(0), V(0), V(0), V(0), V(0x101)], &[1], &[0, 2]),
    v8_only(row("unofficial_napi_set_realm_code_generation", "size", &[E, A(0), S], &[T, V(1), V(0x101), V(0), V(0), V(0)], &[24, 28], &[0, 23])),
    v8_only(row("unofficial_napi_set_realm_code_generation", "version", &[E, A(0), S], &[V(24), T, V(0x101), V(0), V(0), V(0)], &[1], &[0, 2])),
    v8_only(row("unofficial_napi_set_realm_code_generation", "allow", &[E, A(0), S], &[V(24), V(1), T, V(0), V(0), V(0)], &[0x101], &[0x102, 0x201])),

    row("unofficial_napi_run_script", "source.kind", &[E, A(0), S, L(TEXT), A(0), A(0), A(0), A(0), A(0), A(0), A(0), R], &[T, H(TEXT), V(0)], &[0], &[1, 2, NEGATIVE]),
    row("unofficial_napi_bytecode_open", "size", &[E, S, R], &[T, V(1), H(TEXT), H(TEXT), V(0), V(0), V(0), V(0), V(0), V(0), V(0), V(0), V(0)], &[48, 52], &[0, 47]),
    row("unofficial_napi_bytecode_open", "version", &[E, S, R], &[V(52), T, H(TEXT), H(TEXT), V(0), V(0), V(0), V(0), V(0), V(0), V(0), V(0), V(0)], &[1, 2], &[0, 3]),
    row("unofficial_napi_bytecode_open", "shape", &[E, S, R], &[V(52), V(2), H(TEXT), H(TEXT), T, V(0), V(0), V(0), V(0), V(0), V(0), V(0), V(0)], &[0, 1, 2], &[3, NEGATIVE]),
    row("unofficial_napi_bytecode_open", "cache_policy", &[E, S, R], &[V(52), V(2), H(TEXT), H(TEXT), V(0), V(0), V(0), V(0), V(0), V(0), V(0), T, V(0)], &[0, 0x100], &[0x200, 0xff00]),
    row("unofficial_napi_module_wrap_create", "size", &[E, S, R], &[T, V(1), V(1), H(OBJECT), H(TEXT), V(0), V(JS_SOURCE), V(0), V(0), V(0), V(0)], &[40, 44], &[0, 39]),
    row("unofficial_napi_module_wrap_create", "version", &[E, S, R], &[V(44), T, V(1), H(OBJECT), H(TEXT), V(0), V(JS_SOURCE), V(0), V(0), V(0), V(0)], &[1, 2], &[0, 3]),
    row("unofficial_napi_module_wrap_create", "kind", &[E, S, R], &[V(44), V(2), T, H(OBJECT), H(TEXT), V(0), V(JS_SOURCE), V(0), V(0), V(0), V(0)], &[1], &[0, 3, NEGATIVE]),
    row("unofficial_napi_module_wrap_set_hooks", "size", &[E, S], &[T, V(1), V(0), V(0)], &[16, 20], &[0, 15]),
    row("unofficial_napi_module_wrap_set_hooks", "version", &[E, S], &[V(16), T, V(0), V(0)], &[1], &[0, 2]),
    v8_only(row("unofficial_napi_get_heap_statistics", "size", &[E, S], &[T, V(1)], &[136, 144], &[0, 135])),
    v8_only(row("unofficial_napi_get_heap_statistics", "version", &[E, S], &[V(136), T], &[1], &[0, 2])),
];

/// Makes the handles. The env options are a valid form of the rows' own.
const SETUP: &str = r#"
  (func $ok (param i32) (if (local.get 0) (then unreachable)))
  (func $text (param $ptr i32) (param $len i32) (param $out i32)
    (call $ok (call $napi_create_string_utf8
      (i32.load (i32.const 0x100)) (local.get $ptr) (local.get $len) (local.get $out))))
  (func $eval (param $ptr i32) (param $len i32) (param $out i32)
    (call $text (local.get $ptr) (local.get $len) (i32.const 0x104))
    (call $ok (call $napi_run_script
      (i32.load (i32.const 0x100)) (i32.load (i32.const 0x104)) (local.get $out))))
  (func $callback (param i32 i32) (result i32) (i32.const 0))
  (elem (i32.const 1) $callback)
  (data (i32.const 0x400) "({ answer: 42 })")
  (data (i32.const 0x420) "new ArrayBuffer(8)")
  (data (i32.const 0x440) "new Error('thrown')")
  (data (i32.const 0x460) "['lazy']")
  (data (i32.const 0x480) "0")
  (data (i32.const 0x500) "\30\00\00\00\01\00\00\00")
  (func (export "setup")
    (call $ok (call $unofficial_napi_configure_runtime (i32.const 0)))
    (call $ok (call $unofficial_napi_create_env
      (i32.const 8) (i32.const 0x500) (i32.const 0x100) (i32.const 0x128)))
    (call $eval (i32.const 0x400) (i32.const 16) (i32.const 0x108))
    (call $eval (i32.const 0x420) (i32.const 18) (i32.const 0x10c))
    (call $eval (i32.const 0x440) (i32.const 19) (i32.const 0x110))
    (call $text (i32.const 0x480) (i32.const 1) (i32.const 0x114))
    (call $eval (i32.const 0x460) (i32.const 8) (i32.const 0x118))
    (call $ok (call $napi_create_function (i32.load (i32.const 0x100)) (i32.const 0)
      (i32.const 0) (i32.const 1) (i32.const 0) (i32.const 0x11c)))
    ;; unofficial_napi_js_source: text, the string, no bytecode.
    (i32.store (i32.const 0x134) (i32.load (i32.const 0x114))))
  (func (export "release") (result i32)
    (call $unofficial_napi_release_env (i32.load (i32.const 0x128)) (i32.const 0)))
  (global $heap (mut i32) (i32.const 0x1000))
  (func (export "unofficial_napi_guest_malloc") (param i32) (result i32)
    (global.get $heap)
    (global.set $heap (i32.and (i32.add (i32.add (global.get $heap) (local.get 0)) (i32.const 15))
      (i32.const -16))))
"#;

/// A guest with one function per row that makes its call, and the setup.
fn guest() -> String {
    let abi = include_str!("../abi/napi.txt");
    let mut names = vec![
        "napi_create_string_utf8",
        "napi_run_script",
        "napi_create_function",
        "unofficial_napi_release_env",
    ];
    names.extend(ROWS.iter().map(|row| row.import));
    names.sort_unstable();
    names.dedup();

    let mut wat = String::from("(module\n");
    let mut calls = String::new();
    for name in names {
        let (module, params) = abi
            .lines()
            .find_map(|line| {
                let (module, rest) = line.strip_prefix("import ")?.split_once(' ')?;
                let params = rest.strip_prefix(name)?.strip_prefix(" (")?;
                Some((module, params.split_once(") -> (i32)")?.0))
            })
            .unwrap_or_else(|| panic!("abi/napi.txt lists no {name}"));
        writeln!(
            wat,
            "(import \"{module}\" \"{name}\" (func ${name} (param {params}) (result i32)))"
        )
        .unwrap();
        for (index, row) in ROWS
            .iter()
            .enumerate()
            .filter(|(_, row)| row.import == name)
        {
            write!(
                calls,
                "(func (export \"row{index}\") (result i32) (call ${name}"
            )
            .unwrap();
            for (arg, ty) in row.args.iter().zip(params.split(' ')) {
                match arg {
                    A(value) => write!(calls, " ({ty}.const {value})").unwrap(),
                    L(address) => write!(calls, " (i32.load (i32.const {address}))").unwrap(),
                }
            }
            calls.push_str("))\n");
        }
    }
    wat.push_str("(memory (export \"memory\") 2)\n");
    wat.push_str("(table (export \"__indirect_function_table\") 2 funcref)\n");
    wat + &calls + SETUP + ")"
}

fn call(store: &mut Store, instance: &Instance, name: &str) -> i32 {
    let function: TypedFunction<(), i32> = instance
        .exports
        .get_typed_function(store, name)
        .unwrap_or_else(|err| panic!("{name}: {err}"));
    function
        .call(store)
        .unwrap_or_else(|err| panic!("{name} trapped: {err}"))
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn unknown_values_are_refused() {
    let mut store = Store::default();
    let module = Module::new(&store, wat::parse_str(guest()).unwrap()).unwrap();
    let hooks = NapiCtx::default().runtime_hooks();
    let (imports, state) = hooks
        .additional_imports(&module, &mut store.as_store_mut())
        .unwrap();
    let instance = Instance::new(&mut store, &module, &imports).unwrap();
    let memory = instance.exports.get_memory("memory").unwrap().clone();
    hooks
        .configure_instance(
            &module,
            &mut store.as_store_mut(),
            &instance,
            Some(&memory),
            state,
        )
        .unwrap();
    let setup: TypedFunction<(), ()> = instance
        .exports
        .get_typed_function(&store, "setup")
        .unwrap();
    setup.call(&mut store).expect("the setup failed");

    let mut wrong = String::new();
    let host_js = cfg!(target_arch = "wasm32");
    for (index, row) in ROWS.iter().enumerate() {
        if host_js && row.host_js == HostJs::NotCalled {
            continue;
        }
        let known = row.known.iter().map(|value| (*value, OK));
        let unknown = row.unknown.iter().map(|value| (*value, INVALID_ARG));
        for (value, expected) in known.chain(unknown) {
            let mut bytes = [0; 4];
            for (address, word) in (INPUT..).step_by(4).zip(row.words) {
                let word = match word {
                    Word::Value(word) => *word,
                    Word::Handle(handle) => {
                        let view = memory.view(&store);
                        view.read(u64::from(*handle), &mut bytes).unwrap();
                        u32::from_le_bytes(bytes)
                    }
                    Word::Tested => value,
                };
                memory
                    .view(&store)
                    .write(u64::from(address), &word.to_le_bytes())
                    .unwrap();
            }
            let status = call(&mut store, &instance, &format!("row{index}"));
            let unsupported = host_js && row.host_js == HostJs::Unsupported;
            if status != expected && !(unsupported && status == GENERIC_FAILURE) {
                let Row { import, input, .. } = row;
                writeln!(
                    wrong,
                    "{import} {input} {value:#x}: {status}, not {expected}"
                )
                .unwrap();
            }
        }
    }
    assert!(wrong.is_empty(), "\n{wrong}");
    assert_eq!(call(&mut store, &instance, "release"), OK);
}
