//! A guest built for an older V8 still passes the flags that enabled features
//! V8 15.9 ships (JSPI and exnref). V8 removed those flags, and it stops at
//! the first flag it does not know: it ignores every flag after it. The
//! provider drops them, so that the guest's other flags still apply. This
//! test runs in a process of its own: V8's flags are set once per process.

#![cfg(not(target_arch = "wasm32"))]

use std::ffi::{c_char, c_void};

// Links the crate, and the V8 bridge with it.
use wasmer_napi as _;

unsafe extern "C" {
    fn snapi_bridge_unofficial_configure_runtime(flags: *const c_char, length: u32) -> i32;
    /// `webassembly_policy` 1 is `WasmPolicy::EnabledUnmetered`;
    /// `resource_limits` 0 is a standalone application.
    fn snapi_bridge_unofficial_create_env(
        module_api_version: i32,
        guest_heap_ctx: *const c_void,
        webassembly_policy: u32,
        resource_limits: u32,
        env_out: *mut *mut c_void,
    ) -> i32;
    fn snapi_bridge_unofficial_release_env(env: *mut c_void) -> i32;
    fn snapi_bridge_create_string_utf8(
        env: *mut c_void,
        str_ptr: *const c_char,
        wasm_length: u32,
        out_id: *mut u32,
    ) -> i32;
    fn snapi_bridge_run_script(env: *mut c_void, script_id: u32, out_value_id: *mut u32) -> i32;
    fn snapi_bridge_get_value_bool(env: *mut c_void, id: u32, result: *mut i32) -> i32;
}

#[test]
fn flags_after_removed_feature_flags_still_apply() {
    // --expose-gc, after the removed flags in the spellings V8 reads them
    // in, defines the global gc: it shows whether V8 saw the flags after them.
    let flags = " --experimental-wasm-jspi\t--experimental_wasm_exnref\r\
                 --no-experimental-wasm-jspi -experimental-wasm-exnref=true\x0b\
                 --noexperimental_wasm_jspi\x0c--expose-gc\n";
    let script = "typeof gc === 'function'";
    unsafe {
        assert_eq!(
            snapi_bridge_unofficial_configure_runtime(flags.as_ptr().cast(), flags.len() as u32),
            0
        );
        let mut env: *mut c_void = std::ptr::null_mut();
        assert_eq!(
            snapi_bridge_unofficial_create_env(8, std::ptr::null(), 1, 0, &mut env),
            0
        );
        let mut source = 0;
        assert_eq!(
            snapi_bridge_create_string_utf8(env, script.as_ptr().cast(), script.len() as u32, &mut source),
            0
        );
        let mut result = 0;
        assert_eq!(snapi_bridge_run_script(env, source, &mut result), 0);
        let mut exposed = 0;
        assert_eq!(snapi_bridge_get_value_bool(env, result, &mut exposed), 0);
        assert_eq!(exposed, 1, "V8 ignored the flags after --experimental-wasm-jspi");
        assert_eq!(snapi_bridge_unofficial_release_env(env), 0);
    }
}
