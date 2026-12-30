//! A minimal WAT guest that drives the N-API imports through real Wasmer
//! dispatch, for tests that need several guests (one Wasmer store each) on
//! several OS threads at once. No WASIX C toolchain is needed.
//!
//! Each [`Guest`] owns one store, one instance and at most one N-API
//! environment, created on the thread that calls [`Guest::create`]. Scripts
//! can call `signal()`, which reaches the host through the `test.signal`
//! import, so a test knows that a guest is executing JavaScript right now.

#![allow(dead_code)]

use std::{process::Command, sync::mpsc::Sender};

use wasmer_engine::{
    AsStoreMut, Engine, Function, Imports, Instance, Memory, MemoryType, Module, RuntimeError,
    SharedMemory, Store, TypedFunction, WasmTypeList,
};
use wasmer_napi::NapiCtx;

/// The exit of a guest's process, as its runtime raises it from an import: an
/// error of the runtime's own type, which carries no trap code.
#[derive(Debug)]
pub struct GuestExit(pub i32);

impl std::fmt::Display for GuestExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the guest exited with status {}", self.0)
    }
}

impl std::error::Error for GuestExit {}

impl GuestExit {
    /// The error an import returns to unwind its guest with this exit.
    pub fn raise(status: i32) -> RuntimeError {
        RuntimeError::user(Box::new(Self(status)))
    }

    /// The status `error` exited with, if it is one of these.
    pub fn status(error: &RuntimeError) -> Option<i32> {
        error.downcast_ref::<Self>().map(|exit| exit.0)
    }
}

/// `napi_invalid_arg`.
pub const NAPI_INVALID_ARG: i32 = 1;
/// `napi_pending_exception`, which is what a terminated script reports.
pub const NAPI_PENDING_EXCEPTION: i32 = 10;
/// The `data` argument passed by the guest's `interrupt` export.
pub const INTERRUPT_DATA: i32 = 777;

/// What [`Guest::fill`] creates.
#[derive(Clone, Copy, Debug)]
pub enum Fill {
    Array,
    Utf8,
    Latin1,
    Utf16,
    BigIntWords,
    /// `unofficial_napi_preview_entries` of the last script result.
    PreviewEntries,
    /// `napi_create_object`; the size does not matter.
    Object,
    /// `node_api_create_sharedarraybuffer`.
    Shared,
}

/// Runs `guests` in a child process, as the test `test` of this binary, and
/// returns what it wrote to its standard error. `None` in the child. For tests
/// whose failure ends the process.
pub fn in_child(test: &str, guests: impl FnOnce()) -> Option<String> {
    const CHILD: &str = "NAPI_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        guests();
        return None;
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env(CHILD, "1")
        .output()
        .expect("the child process starts");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "the host process ended with {}: {stderr}",
        output.status
    );
    Some(stderr)
}

/// Where [`Guest::eval`] and friends place script text in guest memory.
const SOURCE_PTR: u32 = 4096;

const WAT: &str = r#"(module
  (import "napi_extension_wasmer_v0" "unofficial_napi_configure_runtime"
    (func $configure (param i32) (result i32)))
  (import "napi_extension_wasmer_v0" "unofficial_napi_create_env"
    (func $create_env (param i32 i32 i32 i32) (result i32)))
  (import "napi_extension_wasmer_v0" "unofficial_napi_create_realm"
    (func $create_realm (param i32 i32 i32 i32) (result i32)))
  (import "napi_extension_wasmer_v0" "unofficial_napi_set_realm_code_generation"
    (func $set_policy (param i32 i32 i32) (result i32)))
  (import "napi_extension_wasmer_v0" "unofficial_napi_release_env"
    (func $release_env (param i32 i32) (result i32)))
  (import "napi_extension_wasmer_v0" "unofficial_napi_run_script"
    (func $realm_run_script
      (param i32 i32 i32 i32 i32 i32 i64 i32 i32 i32 i32 i32) (result i32)))
  ;; Deprecated, kept for guests built against older headers.
  (import "napi_extension_wasmer_v0" "unofficial_napi_contextify_run_script"
    (func $contextify_run_script
      (param i32 i32 i32 i32 i32 i32 i64 i32 i32 i32 i32 i32) (result i32)))
  (import "napi_extension_wasmer_v0" "unofficial_napi_event_loop_checkpoint"
    (func $checkpoint (param i32 i32 i32 i32) (result i32)))
  (import "napi_extension_wasmer_v0" "unofficial_napi_collect_garbage"
    (func $collect_garbage (param i32) (result i32)))
  (import "napi_extension_wasmer_v0" "unofficial_napi_memory_pressure"
    (func $memory_pressure (param i32 i32) (result i32)))
  (import "napi_extension_wasmer_v0" "unofficial_napi_create_serdes_binding"
    (func $create_serdes (param i32 i32) (result i32)))
  (import "napi_extension_wasmer_v0" "unofficial_napi_structured_clone"
    (func $clone (param i32 i32 i32 i32) (result i32)))
  (import "napi" "napi_create_array_with_length"
    (func $array (param i32 i32 i32) (result i32)))
  (import "napi" "napi_create_string_latin1"
    (func $create_latin1 (param i32 i32 i32 i32) (result i32)))
  (import "napi" "napi_create_string_utf16"
    (func $create_utf16 (param i32 i32 i32 i32) (result i32)))
  (import "napi" "node_api_create_sharedarraybuffer"
    (func $create_shared (param i32 i32 i32 i32) (result i32)))
  (import "napi" "napi_get_value_string_utf8"
    (func $get_utf8 (param i32 i32 i32 i32 i32) (result i32)))
  (import "napi" "napi_get_and_clear_last_exception"
    (func $clear_exception (param i32 i32) (result i32)))
  (import "napi" "napi_create_bigint_words"
    (func $create_bigint_words (param i32 i32 i32 i32 i32) (result i32)))
  (import "napi_extension_wasmer_v0" "unofficial_napi_preview_entries"
    (func $preview_entries (param i32 i32 i32 i32) (result i32)))
  (import "napi" "napi_adjust_external_memory"
    (func $adjust_external_memory (param i32 i64 i32) (result i32)))
  (import "napi" "napi_set_element" (func $set_element (param i32 i32 i32 i32) (result i32)))
  (import "napi_extension_wasmer_v0" "unofficial_napi_message_create"
    (func $message_create (param i32 i32 i32) (result i32)))
  (import "napi_extension_wasmer_v0" "unofficial_napi_message_take"
    (func $message_take (param i32 i32 i32) (result i32)))
  (import "napi_extension_wasmer_v0" "unofficial_napi_message_drop"
    (func $message_drop (param i32)))
  (import "napi_extension_wasmer_v0" "unofficial_napi_terminate_execution"
    (func $terminate (param i32) (result i32)))
  (import "napi_extension_wasmer_v0" "unofficial_napi_cancel_terminate_execution"
    (func $cancel (param i32) (result i32)))
  (import "napi_extension_wasmer_v0" "unofficial_napi_request_interrupt"
    (func $request_interrupt (param i32 i32 i32) (result i32)))
  (import "napi" "napi_create_string_utf8"
    (func $create_string (param i32 i32 i32 i32) (result i32)))
  (import "napi" "napi_run_script" (func $run_script (param i32 i32 i32) (result i32)))
  (import "napi" "napi_get_value_int32" (func $get_int32 (param i32 i32 i32) (result i32)))
  (import "napi" "napi_get_undefined" (func $get_undefined (param i32 i32) (result i32)))
  (import "napi" "napi_get_global" (func $get_global (param i32 i32) (result i32)))
  (import "napi" "napi_set_named_property"
    (func $set_named_property (param i32 i32 i32 i32) (result i32)))
  (import "napi" "napi_create_function"
    (func $create_function (param i32 i32 i32 i32 i32 i32) (result i32)))
  (import "napi" "napi_create_object" (func $create_object (param i32 i32) (result i32)))
  (import "napi" "napi_add_finalizer"
    (func $add_finalizer (param i32 i32 i32 i32 i32 i32) (result i32)))
  (import "napi" "napi_get_cb_info"
    (func $get_cb_info (param i32 i32 i32 i32 i32 i32) (result i32)))
  (import "napi_extension_wasmer_v0" "unofficial_napi_module_wrap_create"
    (func $module_create (param i32 i32 i32) (result i32)))
  (import "napi_extension_wasmer_v0" "unofficial_napi_module_wrap_link"
    (func $module_link (param i32 i32 i32 i32) (result i32)))
  (import "napi_extension_wasmer_v0" "unofficial_napi_module_wrap_instantiate"
    (func $module_instantiate (param i32 i32) (result i32)))
  (import "napi_extension_wasmer_v0" "unofficial_napi_module_wrap_evaluate"
    (func $module_evaluate (param i32 i32 i64 i32 i32) (result i32)))
  (import "napi_extension_wasmer_v0" "unofficial_napi_module_wrap_destroy"
    (func $module_destroy (param i32 i32) (result i32)))
  (import "test" "signal" (func $host_signal))

  ;; Out-slots: 8 env id, 12 scope id, 16..28 js source, 28 string,
  ;; 32 script result, 36 message token, 40 taken value, 44 int32,
  ;; 48 global, 52 function, 56 filename, 60 checkpoint state,
  ;; 64..76 finalizer scratch, 128..168 module create options,
  ;; 168..177 module create result.
  (memory (export "memory") 2)
  (table (export "__indirect_function_table") 9 funcref)
  (global $env (mut i32) (i32.const 0))
  (global $scope (mut i32) (i32.const 0))
  (global $interrupted (mut i32) (i32.const 0))
  (global $release_status (mut i32) (i32.const -1))
  (data (i32.const 100) "shared\00")
  (data (i32.const 108) "signal\00")
  (data (i32.const 116) "test.js\00")
  (data (i32.const 180) "test.mjs\00")
  (data (i32.const 200) "const end = Date.now() + 30000; while (Date.now() < end) {}\00")
  (data (i32.const 280) "release_self\00")
  (data (i32.const 296) "attach\00")
  (data (i32.const 304) "serdes\00")
  (data (i32.const 312) "post\00")

  (func $string (param $ptr i32) (param $len i32) (result i32)
    (if (call $create_string (global.get $env) (local.get $ptr) (local.get $len) (i32.const 28))
      (then unreachable))
    (i32.load (i32.const 28)))

  ;; Test descriptors start at 512. The realm id at 352 is zero (main)
  ;; until the policy tests create an explicit realm.
  (func (export "create_realm") (param i32) (result i32)
    (call $create_realm (global.get $env) (local.get 0) (i32.const 352) (i32.const 356)))
  (func (export "set_policy") (param i32) (result i32)
    (call $set_policy (global.get $env) (i32.load (i32.const 352)) (local.get 0)))
  (func (export "create") (result i32)
    (if (call $configure (i32.const 0)) (then unreachable))
    (if (call $create_env (i32.const 8) (i32.const 0) (i32.const 8) (i32.const 12))
      (then unreachable))
    (global.set $env (i32.load (i32.const 8)))
    (global.set $scope (i32.load (i32.const 12)))
    ;; globalThis.signal = <guest function calling test.signal>
    (if (call $create_function (global.get $env) (i32.const 108) (i32.const 6)
          (i32.const 2) (i32.const 0) (i32.const 52))
      (then unreachable))
    (if (call $get_global (global.get $env) (i32.const 48)) (then unreachable))
    (if (call $set_named_property (global.get $env) (i32.load (i32.const 48))
          (i32.const 108) (i32.load (i32.const 52)))
      (then unreachable))
    ;; globalThis.release_self = <guest function releasing this env>
    (if (call $create_function (global.get $env) (i32.const 280) (i32.const 12)
          (i32.const 4) (i32.const 0) (i32.const 52))
      (then unreachable))
    (if (call $set_named_property (global.get $env) (i32.load (i32.const 48))
          (i32.const 280) (i32.load (i32.const 52)))
      (then unreachable))
    ;; globalThis.attach = <guest function giving an object a releasing finalizer>
    (if (call $create_function (global.get $env) (i32.const 296) (i32.const 6)
          (i32.const 7) (i32.const 0) (i32.const 52))
      (then unreachable))
    (if (call $set_named_property (global.get $env) (i32.load (i32.const 48))
          (i32.const 296) (i32.load (i32.const 52)))
      (then unreachable))
    (global.get $env))

  (func (export "scope") (result i32) (global.get $scope))
  (func (export "release") (result i32)
    (call $release_env (global.get $scope) (i32.const 0)))
  (func (export "release_scope") (param $scope i32) (result i32)
    (call $release_env (local.get $scope) (i32.const 0)))

  (func (export "eval") (param $ptr i32) (param $len i32) (result i32)
    (call $run_script (global.get $env) (call $string (local.get $ptr) (local.get $len))
      (i32.const 32)))
  (func (export "run_script_in_realm") (param $ptr i32) (param $len i32) (result i32)
    (i32.store (i32.const 16) (i32.const 0))
    (i32.store (i32.const 20) (call $string (local.get $ptr) (local.get $len)))
    (i32.store (i32.const 24) (i32.const 0))
    (i32.store (i32.const 56) (call $string (i32.const 116) (i32.const 7)))
    (call $realm_run_script (global.get $env) (i32.load (i32.const 352)) (i32.const 16)
      (i32.load (i32.const 56)) (i32.const 0) (i32.const 0) (i64.const -1)
      (i32.const 1) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 32)))
  ;; The deprecated import with no sandbox: the current realm.
  (func (export "eval_contextify") (param $ptr i32) (param $len i32) (result i32)
    (i32.store (i32.const 16) (i32.const 0))
    (i32.store (i32.const 20) (call $string (local.get $ptr) (local.get $len)))
    (i32.store (i32.const 24) (i32.const 0))
    (i32.store (i32.const 56) (call $string (i32.const 116) (i32.const 7)))
    (call $contextify_run_script (global.get $env) (i32.const 0) (i32.const 16)
      (i32.load (i32.const 56)) (i32.const 0) (i32.const 0) (i64.const -1)
      (i32.const 1) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 32)))
  ;; Creates, links, instantiates, evaluates and destroys a source text
  ;; module. Returns 0, or 1000 * step + status for the first failing step.
  ;; The options are version 1, as a guest built against older headers
  ;; sends them, with no context: the current realm.
  (func (export "eval_module") (param $ptr i32) (param $len i32) (result i32)
    (local $status i32) (local $module i32)
    (i32.store (i32.const 16) (i32.const 0))
    (i32.store (i32.const 20) (call $string (local.get $ptr) (local.get $len)))
    (i32.store (i32.const 24) (i32.const 0))
    (if (call $create_object (global.get $env) (i32.const 52)) (then unreachable))
    (i32.store (i32.const 128) (i32.const 40))
    (i32.store (i32.const 132) (i32.const 1))
    (i32.store (i32.const 136) (i32.const 1))
    (i32.store (i32.const 140) (i32.load (i32.const 52)))
    (i32.store (i32.const 144) (call $string (i32.const 180) (i32.const 8)))
    (i32.store (i32.const 148) (i32.const 0))
    (i32.store (i32.const 152) (i32.const 16))
    (i32.store (i32.const 156) (i32.const 0))
    (i32.store (i32.const 160) (i32.const 0))
    (i32.store (i32.const 164) (i32.const 0))
    (local.set $status (call $module_create (global.get $env) (i32.const 128) (i32.const 168)))
    (if (local.get $status) (then (return (i32.add (i32.const 1000) (local.get $status)))))
    (local.set $module (i32.load (i32.const 168)))
    (local.set $status
      (call $module_link (global.get $env) (local.get $module) (i32.const 0) (i32.const 0)))
    (if (local.get $status) (then (return (i32.add (i32.const 2000) (local.get $status)))))
    (local.set $status (call $module_instantiate (global.get $env) (local.get $module)))
    (if (local.get $status) (then (return (i32.add (i32.const 3000) (local.get $status)))))
    (local.set $status
      (call $module_evaluate (global.get $env) (local.get $module) (i64.const -1)
        (i32.const 0) (i32.const 32)))
    (if (local.get $status) (then (return (i32.add (i32.const 4000) (local.get $status)))))
    (local.set $status (call $module_destroy (global.get $env) (local.get $module)))
    (if (local.get $status) (then (return (i32.add (i32.const 5000) (local.get $status)))))
    (i32.const 0))
  (func (export "checkpoint") (result i32)
    (call $checkpoint (global.get $env) (i32.const 0) (i32.const 0) (i32.const 60)))
  (func (export "integer") (result i32)
    (if (call $get_int32 (global.get $env) (i32.load (i32.const 32)) (i32.const 44))
      (then unreachable))
    (i32.load (i32.const 44)))

  ;; Clone the last eval result; optionally transfer that buffer. install publishes the result.
  (func (export "clone_buffer") (param $transfer i32) (result i32)
    (local $list i32)
    (if (local.get $transfer) (then
      (if (call $array (global.get $env) (i32.const 1) (i32.const 324)) (then unreachable))
      (local.set $list (i32.load (i32.const 324)))
      (if (call $set_element (global.get $env) (local.get $list) (i32.const 0)
            (i32.load (i32.const 32))) (then unreachable))))
    (call $clone (global.get $env) (i32.load (i32.const 32)) (local.get $list) (i32.const 40)))
  ;; post(value) creates a second message while the outer message is being serialized.
  (func (export "install_post") (result i32)
    (if (call $create_function (global.get $env) (i32.const 312) (i32.const 4)
          (i32.const 8) (i32.const 0) (i32.const 52)) (then unreachable))
    (call $set_named_property (global.get $env) (i32.load (i32.const 48))
      (i32.const 312) (i32.load (i32.const 52))))
  (func $on_post (param $env i32) (param $info i32) (result i32)
    (i32.store (i32.const 328) (i32.const 1))
    (if (call $get_cb_info (local.get $env) (local.get $info) (i32.const 328)
          (i32.const 332) (i32.const 0) (i32.const 0)) (then unreachable))
    (if (call $message_create (local.get $env) (i32.load (i32.const 332)) (i32.const 336))
      (then unreachable))
    (i32.const 0))
  (func (export "nested_token") (result i32) (i32.load (i32.const 336)))
  (func (export "message") (result i32)
    (call $message_create (global.get $env) (i32.load (i32.const 32)) (i32.const 36)))
  (func (export "token") (result i32) (i32.load (i32.const 36)))
  (func (export "take") (param $token i32) (result i32)
    (call $message_take (global.get $env) (local.get $token) (i32.const 40)))
  (func (export "install") (result i32)
    (if (call $get_global (global.get $env) (i32.const 48)) (then unreachable))
    (call $set_named_property (global.get $env) (i32.load (i32.const 48))
      (i32.const 100) (i32.load (i32.const 40))))
  (func (export "install_serdes") (result i32)
    (local $status i32)
    (local.set $status (call $create_serdes (global.get $env) (i32.const 40)))
    (if (local.get $status) (then (return (local.get $status))))
    (if (call $get_global (global.get $env) (i32.const 48)) (then unreachable))
    (call $set_named_property (global.get $env) (i32.load (i32.const 48))
      (i32.const 304) (i32.load (i32.const 40))))
  ;; The array goes where a taken value does, for `install`.
  (func (export "array") (param $length i32) (result i32)
    (call $array (global.get $env) (local.get $length) (i32.const 40)))
  ;; Creates values and keeps their handles. Makes some more calls after one
  ;; that fails, and returns the first status that is not napi_ok. Text and
  ;; words come from the memory past the first two pages.
  (func (export "fill") (param $kind i32) (param $size i32) (param $count i32) (result i32)
    (local $status i32) (local $first i32)
    (loop $next
      (local.set $status (call $create_one (local.get $kind) (local.get $size)))
      (if (i32.and (i32.eqz (local.get $first)) (i32.ne (local.get $status) (i32.const 0)))
        (then
          (local.set $first (local.get $status))
          (local.set $count (i32.const 20))))
      (br_if $next (local.tee $count (i32.sub (local.get $count) (i32.const 1)))))
    (local.get $first))
  (func $create_one (param $kind i32) (param $size i32) (result i32)
    (block $shared (block $object (block $entries (block $bigint (block $utf16 (block $latin1 (block $utf8 (block $array
      (br_table $array $utf8 $latin1 $utf16 $bigint $entries $object $shared (local.get $kind)))
      (return (call $array (global.get $env) (local.get $size) (i32.const 344))))
      (return (call $create_string (global.get $env) (i32.const 0x20000) (local.get $size)
        (i32.const 344))))
      (return (call $create_latin1 (global.get $env) (i32.const 0x20000) (local.get $size)
        (i32.const 344))))
      (return (call $create_utf16 (global.get $env) (i32.const 0x20000) (local.get $size)
        (i32.const 344))))
      (return (call $create_bigint_words (global.get $env) (i32.const 0) (local.get $size)
        (i32.const 0x20000) (i32.const 344))))
      ;; Of the last script result.
      (return (call $preview_entries (global.get $env) (i32.load (i32.const 32)) (i32.const 344)
        (i32.const 348))))
    (return (call $create_object (global.get $env) (i32.const 344))))
    (call $create_shared (global.get $env) (local.get $size) (i32.const 0) (i32.const 344)))
  (func (export "clear_exception") (result i32)
    (call $clear_exception (global.get $env) (i32.const 344)))
  (func (export "last_value") (result i32) (i32.load (i32.const 32)))
  (func (export "string_length") (param $string i32) (result i32)
    (call $get_utf8 (global.get $env) (local.get $string) (i32.const 0) (i32.const 0)
      (i32.const 344)))
  ;; The total, or the negated status.
  (func (export "adjust_external_memory") (param $change i64) (result i64)
    (local $status i32)
    (local.set $status
      (call $adjust_external_memory (global.get $env) (local.get $change) (i32.const 320)))
    (if (local.get $status)
      (then (return (i64.sub (i64.const 0) (i64.extend_i32_u (local.get $status))))))
    (i64.load (i32.const 320)))
  (func (export "drop") (param $token i32) (call $message_drop (local.get $token)))

  (func (export "undefined_in") (param $env i32) (result i32)
    (call $get_undefined (local.get $env) (i32.const 40)))
  (func (export "terminate") (param $env i32) (result i32)
    (call $terminate (local.get $env)))
  (func (export "cancel") (param $env i32) (result i32) (call $cancel (local.get $env)))
  (func (export "interrupt") (param $env i32) (result i32)
    (call $request_interrupt (local.get $env) (i32.const 1) (i32.const 777)))
  (func (export "interrupted") (result i32) (global.get $interrupted))
  (func (export "interrupt_release") (param $env i32) (result i32)
    (call $request_interrupt (local.get $env) (i32.const 5) (i32.const 0)))
  (func (export "release_status") (result i32) (global.get $release_status))
  (func (export "collect") (result i32) (call $collect_garbage (global.get $env)))
  (func (export "memory_pressure") (param $level i32) (result i32)
    (call $memory_pressure (global.get $env) (local.get $level)))

  ;; Interrupt callback: record `data` if it runs for this guest's own env.
  (func $on_interrupt (param $env i32) (param $data i32) (result i32)
    (global.set $interrupted
      (select (local.get $data) (i32.const -1)
        (i32.eq (local.get $env) (global.get $env))))
    (i32.const 0))
  ;; globalThis.signal(): tell the host this guest is inside JavaScript.
  (func $on_signal (param $env i32) (param $info i32) (result i32)
    (call $host_signal)
    (i32.const 0))
  ;; Finalizer: tell the host, then run JavaScript that spins for 30 s.
  (func $on_finalize (param $env i32) (param $data i32) (param $hint i32)
    (call $host_signal)
    (if (call $create_string (local.get $env) (i32.const 200) (i32.const -1) (i32.const 68))
      (then (return)))
    (drop (call $run_script (local.get $env) (i32.load (i32.const 68)) (i32.const 72))))
  ;; globalThis.release_self() and the interrupt from `interrupt_release`:
  ;; release this guest's own env and record the status.
  (func $on_release_self (param $env i32) (param $info i32) (result i32)
    (global.set $release_status (call $release_env (global.get $scope) (i32.const 0)))
    (i32.const 0))
  (func $on_interrupt_release (param $env i32) (param $data i32) (result i32)
    (global.set $release_status (call $release_env (global.get $scope) (i32.const 0)))
    (i32.const 0))
  ;; attach(object): adds a finalizer to `object` that releases this env.
  (func $on_attach (param $env i32) (param $info i32) (result i32)
    (i32.store (i32.const 304) (i32.const 1))
    (if (call $get_cb_info (local.get $env) (local.get $info) (i32.const 304) (i32.const 308)
          (i32.const 0) (i32.const 0))
      (then unreachable))
    (if (call $add_finalizer (local.get $env) (i32.load (i32.const 308)) (i32.const 0)
          (i32.const 6) (i32.const 0) (i32.const 0))
      (then unreachable))
    (i32.const 0))
  (func $on_finalize_release (param $env i32) (param $data i32) (param $hint i32)
    (global.set $release_status (call $release_env (global.get $scope) (i32.const 0))))
  (elem (i32.const 1) $on_interrupt $on_signal $on_finalize $on_release_self $on_interrupt_release
    $on_finalize_release $on_attach $on_post)

  ;; Attaches the spinning finalizer to an object that lives until the env is
  ;; released, so the finalizer runs during release.
  (func (export "arm_spinning_finalizer") (result i32)
    (if (call $create_object (global.get $env) (i32.const 64)) (then unreachable))
    (call $add_finalizer (global.get $env) (i32.load (i32.const 64)) (i32.const 0)
      (i32.const 3) (i32.const 0) (i32.const 0)))
)"#;

/// Compiles the guest once; every [`Guest`] instantiates it in its own store.
/// The same guest with a shared memory it imports (`env.memory`), as a WASIX
/// instance and its threads share one: guests that pass `SharedArrayBuffer`s,
/// whose bytes live in the sender's guest memory, must run on one memory
/// (see [`Guest::new_sharing`]).
pub fn compile_shared() -> (Engine, Module) {
    let wat = WAT.replace(
        "(memory (export \"memory\") 2)",
        "(import \"env\" \"memory\" (memory $memory 2 64 shared))\n  \
         (export \"memory\" (memory $memory))",
    );
    let store = Store::default();
    let module = Module::new(&store, wat::parse_str(&wat).expect("invalid test WAT"))
        .expect("failed to compile the shared-memory test guest");
    (store.engine().clone(), module)
}

pub fn compile() -> (Engine, Module) {
    let store = Store::default();
    let module = Module::new(&store, wat::parse_str(WAT).expect("invalid test WAT"))
        .expect("failed to compile the test guest");
    (store.engine().clone(), module)
}

pub struct Guest {
    store: Store,
    instance: Instance,
    memory: Memory,
}

impl Guest {
    /// Instantiates the guest in a new store. `signal` receives a message
    /// whenever a script running in this guest calls `signal()`.
    pub fn new(ctx: &NapiCtx, engine: &Engine, module: &Module, signal: Sender<()>) -> Self {
        Self::with_signal_hook(ctx, engine, module, move || {
            let _ = signal.send(());
            Ok(())
        })
    }

    /// Runs the supplied host action when the guest-native signal callback fires.
    pub fn with_signal_hook(
        ctx: &NapiCtx,
        engine: &Engine,
        module: &Module,
        signal: impl Fn() -> Result<(), RuntimeError> + Send + Sync + 'static,
    ) -> Self {
        Self::instantiate(ctx, engine, module, signal, None)
    }

    /// Instantiates a [`compile_shared`] guest on `memory` (another guest's
    /// [`Guest::shared_memory`]), or on a new shared memory for `None`.
    pub fn new_sharing(
        ctx: &NapiCtx,
        engine: &Engine,
        module: &Module,
        signal: Sender<()>,
        memory: Option<SharedMemory>,
    ) -> Self {
        Self::instantiate(
            ctx,
            engine,
            module,
            move || {
                let _ = signal.send(());
                Ok(())
            },
            Some(memory),
        )
    }

    /// This guest's memory, to attach to another store
    /// ([`Guest::new_sharing`]). Only for a [`compile_shared`] guest.
    pub fn shared_memory(&self) -> SharedMemory {
        self.memory
            .as_shared(&self.store)
            .expect("the guest's memory is not shared")
    }

    fn instantiate(
        ctx: &NapiCtx,
        engine: &Engine,
        module: &Module,
        signal: impl Fn() -> Result<(), RuntimeError> + Send + Sync + 'static,
        shared: Option<Option<SharedMemory>>,
    ) -> Self {
        let mut store = Store::new(engine.clone());
        let hooks = ctx.runtime_hooks();
        let mut imports = Imports::new();
        if let Some(shared) = shared {
            let memory = match shared {
                Some(memory) => memory.attach(&mut store),
                None => Memory::new(&mut store, MemoryType::new(2, Some(64), true).unwrap())
                    .expect("failed to create the shared memory"),
            };
            imports.define("env", "memory", memory);
        }
        let state = hooks
            .add_imports(module, &mut store.as_store_mut(), &mut imports)
            .expect("failed to create N-API imports");
        let signal = Function::new_typed(&mut store, signal);
        imports.define("test", "signal", signal);
        let instance =
            Instance::new(&mut store, module, &imports).expect("failed to instantiate guest");
        let memory = instance
            .exports
            .get_memory("memory")
            .expect("guest exports no memory")
            .clone();
        hooks
            .configure_instance(
                module,
                &mut store.as_store_mut(),
                &instance,
                Some(&memory),
                state,
            )
            .expect("failed to configure the guest instance");
        Self {
            store,
            instance,
            memory,
        }
    }

    fn function<Args: WasmTypeList, Rets: WasmTypeList>(
        &self,
        name: &str,
    ) -> TypedFunction<Args, Rets> {
        self.instance
            .exports
            .get_typed_function(&self.store, name)
            .unwrap_or_else(|err| panic!("guest export {name}: {err}"))
    }

    fn call0(&mut self, name: &str) -> i32 {
        self.function::<(), i32>(name)
            .call(&mut self.store)
            .unwrap_or_else(|err| panic!("guest call {name} trapped: {err}"))
    }

    fn call1(&mut self, name: &str, arg: i32) -> i32 {
        self.function::<i32, i32>(name)
            .call(&mut self.store, arg)
            .unwrap_or_else(|err| panic!("guest call {name} trapped: {err}"))
    }

    fn call_with_source(&mut self, name: &str, source: &str) -> i32 {
        self.memory
            .view(&self.store)
            .write(u64::from(SOURCE_PTR), source.as_bytes())
            .expect("script does not fit in guest memory");
        self.function::<(i32, i32), i32>(name)
            .call(&mut self.store, SOURCE_PTR as i32, source.len() as i32)
            .unwrap_or_else(|err| panic!("guest call {name} trapped: {err}"))
    }

    /// Creates this guest's environment on the calling thread and returns its
    /// guest-visible id.
    pub fn create(&mut self) -> i32 {
        self.call0("create")
    }

    pub fn write_words(&self, offset: u32, words: &[u32]) {
        let bytes: Vec<_> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        self.memory
            .view(&self.store)
            .write(offset.into(), &bytes)
            .unwrap();
    }

    pub fn create_realm(&mut self, ptr: i32) -> i32 {
        self.call1("create_realm", ptr)
    }

    pub fn set_policy(&mut self, ptr: i32) -> i32 {
        self.call1("set_policy", ptr)
    }

    pub fn memory_size(&self) -> u64 {
        self.memory.view(&self.store).data_size()
    }

    /// The owner scope id that [`Self::release_scope`] takes.
    pub fn scope(&mut self) -> i32 {
        self.call0("scope")
    }

    pub fn release(&mut self) -> i32 {
        self.call0("release")
    }

    pub fn release_scope(&mut self, scope: i32) -> i32 {
        self.call1("release_scope", scope)
    }

    /// `napi_run_script`; returns its status.
    pub fn eval(&mut self, source: &str) -> i32 {
        self.call_with_source("eval", source)
    }

    /// `unofficial_napi_run_script` in the selected realm; returns its status.
    pub fn run_script_in_realm(&mut self, source: &str) -> i32 {
        self.call_with_source("run_script_in_realm", source)
    }

    /// The deprecated `unofficial_napi_contextify_run_script` with no
    /// sandbox, which is the current realm; returns its status.
    pub fn eval_contextify(&mut self, source: &str) -> i32 {
        self.call_with_source("eval_contextify", source)
    }

    /// Creates, links, instantiates, evaluates and destroys a source text
    /// module. Returns 0, or `1000 * step + status` for the first failing
    /// step (1 create, 2 link, 3 instantiate, 4 evaluate, 5 destroy).
    pub fn eval_module(&mut self, source: &str) -> i32 {
        self.call_with_source("eval_module", source)
    }

    /// Attaches a finalizer that signals the host, then runs JavaScript that
    /// spins for 30 s. It runs when this guest's env is released.
    pub fn arm_spinning_finalizer(&mut self) -> i32 {
        self.call0("arm_spinning_finalizer")
    }

    /// Replaces the script the [`Self::arm_spinning_finalizer`] finalizer
    /// runs (at most 79 bytes; it spins for 30 s by default).
    pub fn set_finalizer_script(&mut self, script: &str) {
        assert!(script.len() < 80 && !script.contains('\0'));
        let mut bytes = script.as_bytes().to_vec();
        bytes.push(0);
        self.memory
            .view(&self.store)
            .write(200, &bytes)
            .expect("failed to write the finalizer script");
    }

    /// Drains microtasks; returns the checkpoint status.
    pub fn checkpoint(&mut self) -> i32 {
        self.call0("checkpoint")
    }

    /// Runs `source` with `napi_run_script` and returns its int32 result.
    pub fn number(&mut self, source: &str) -> i32 {
        assert_eq!(self.eval(source), 0, "script failed: {source}");
        self.integer()
    }

    /// The int32 value of the last script result.
    pub fn integer(&mut self) -> i32 {
        self.call0("integer")
    }

    pub fn clone_buffer(&mut self, transfer: bool) -> i32 {
        self.call1("clone_buffer", i32::from(transfer))
    }

    pub fn install_post(&mut self) -> i32 {
        self.call0("install_post")
    }

    pub fn nested_token(&mut self) -> i32 {
        self.call0("nested_token")
    }

    pub fn try_message(&mut self) -> Result<i32, wasmer_engine::RuntimeError> {
        self.function::<(), i32>("message").call(&mut self.store)
    }

    /// Serializes the last script result into a message; returns the status.
    pub fn message(&mut self) -> i32 {
        self.call0("message")
    }

    /// The token written by the last successful [`Self::message`].
    pub fn token(&mut self) -> i32 {
        self.call0("token")
    }

    /// Deserializes a message into this guest's environment.
    pub fn take(&mut self, token: i32) -> i32 {
        self.call1("take", token)
    }

    /// Stores the last taken or cloned value as `globalThis.shared`.
    pub fn install(&mut self) -> i32 {
        self.call0("install")
    }

    /// `napi_create_array_with_length`; returns its status. The array takes
    /// the place of a taken value.
    pub fn array(&mut self, length: u32) -> i32 {
        self.call1("array", length as i32)
    }

    /// Has the guest create and keep `count` values of `size`, and go on for
    /// 20 calls once one fails; returns the first status that is not `napi_ok`.
    pub fn fill(&mut self, kind: Fill, size: u32, count: u32) -> i32 {
        const DATA: u64 = 0x20000;
        let bytes = vec![b'x'; 8 << 20];
        let end = DATA + bytes.len() as u64;
        let missing = end.saturating_sub(self.memory_size()).div_ceil(65536);
        self.memory.grow(&mut self.store, missing as u32).unwrap();
        self.memory.view(&self.store).write(DATA, &bytes).unwrap();
        self.function::<(i32, i32, i32), i32>("fill")
            .call(&mut self.store, kind as i32, size as i32, count as i32)
            .unwrap_or_else(|err| panic!("guest call fill trapped: {err}"))
    }

    /// The handle of the last script's result, which stays open.
    pub fn last_value(&mut self) -> i32 {
        self.call0("last_value")
    }

    /// `napi_get_and_clear_last_exception`; returns its status.
    pub fn clear_exception(&mut self) -> i32 {
        self.call0("clear_exception")
    }

    /// `napi_get_value_string_utf8` without a buffer; returns its status.
    pub fn string_length(&mut self, string: i32) -> i32 {
        self.call1("string_length", string)
    }

    /// `napi_adjust_external_memory`; returns the new total, or the status.
    pub fn adjust_external_memory(&mut self, change: i64) -> Result<i64, i32> {
        let total = self
            .function::<i64, i64>("adjust_external_memory")
            .call(&mut self.store, change)
            .unwrap_or_else(|err| panic!("guest call adjust_external_memory trapped: {err}"));
        if total < 0 {
            Err(-total as i32)
        } else {
            Ok(total)
        }
    }

    pub fn install_serdes(&mut self) -> i32 {
        self.call0("install_serdes")
    }

    pub fn drop_message(&mut self, token: i32) {
        self.function::<i32, ()>("drop")
            .call(&mut self.store, token)
            .unwrap_or_else(|err| panic!("guest call drop trapped: {err}"))
    }

    /// `napi_get_undefined` on an arbitrary env id; returns the status.
    pub fn undefined_in(&mut self, env: i32) -> i32 {
        self.call1("undefined_in", env)
    }

    pub fn terminate(&mut self, env: i32) -> i32 {
        self.call1("terminate", env)
    }

    pub fn cancel(&mut self, env: i32) -> i32 {
        self.call1("cancel", env)
    }

    /// Requests an interrupt on `env` whose callback records
    /// [`INTERRUPT_DATA`] in the guest that owns `env`.
    pub fn interrupt(&mut self, env: i32) -> i32 {
        self.call1("interrupt", env)
    }

    /// [`INTERRUPT_DATA`] once this guest's interrupt callback ran for its own
    /// env, -1 if it ran for another env, 0 if it never ran.
    pub fn interrupted(&mut self) -> i32 {
        self.call0("interrupted")
    }

    /// Requests an interrupt on `env` whose callback releases this guest's
    /// own env; see [`Self::release_status`].
    pub fn interrupt_release(&mut self, env: i32) -> i32 {
        self.call1("interrupt_release", env)
    }

    /// The status of the last release attempted by `release_self()`, the
    /// interrupt from [`Self::interrupt_release`] or a finalizer added by
    /// `attach(object)`, or -1 if none ran.
    pub fn release_status(&mut self) -> i32 {
        self.call0("release_status")
    }

    /// `unofficial_napi_collect_garbage` on this guest's env; returns the
    /// status.
    pub fn collect(&mut self) -> i32 {
        self.call0("collect")
    }

    /// `unofficial_napi_memory_pressure` on this guest's env; returns the
    /// status.
    pub fn memory_pressure(&mut self, level: i32) -> i32 {
        self.call1("memory_pressure", level)
    }
}
