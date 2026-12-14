//! Exercise both creation descriptors and the live update through Wasm memory.
#![cfg(not(target_arch = "wasm32"))]

mod wat_guest;
use wasmer_napi::NapiCtx;
use wat_guest::{Guest, NAPI_INVALID_ARG, compile};

const OPTIONS: u32 = 512;
const POLICY: u32 = 640;
const EVAL: &str =
    "(() => { try { return eval('42') } catch (e) { return e instanceof EvalError ? -1 : 0 } })()";

#[test]
fn document_policy_crosses_the_bridge_without_weakening_creation_flags() {
    let (engine, module) = compile();
    let ctx = NapiCtx::default();
    let (tx, _rx) = std::sync::mpsc::channel();
    for version in [1, 2] {
        let mut guest = Guest::new(&ctx, &engine, &module, tx.clone());
        // Env v1 has tail padding where v2 stores the policy pointer.
        guest.write_words(OPTIONS, &[48, version, 0, 0, 0, 0, 0, 0, 0, 0, 0, POLICY]);
        guest.write_words(POLICY, &[0, 0, 0, 0]);
        assert_ne!(guest.create_with_options(OPTIONS as i32), 0);
        assert_eq!(guest.number(EVAL), if version == 1 { 42 } else { -1 });
        assert_eq!(guest.set_policy(0), 0);
        assert_eq!(guest.number(EVAL), 42);
        assert_eq!(guest.set_policy(POLICY as i32), 0);
        assert_eq!(guest.number(EVAL), -1);
        assert_eq!(guest.set_policy(-1), NAPI_INVALID_ARG);
        guest.write_words(POLICY, &[2, 0, 0, 0]);
        assert_eq!(guest.set_policy(POLICY as i32), NAPI_INVALID_ARG);
        assert_eq!(guest.number(EVAL), -1);
        assert_eq!(guest.set_policy(0), 0);

        // Child v1 forbids eval permanently. Child v2 starts with only
        // the document policy blocking it. A reset distinguishes the two.
        let (size, flags) = if version == 1 {
            (28, 0x100)
        } else {
            (32, 0x101)
        };
        guest.write_words(POLICY, &[0, 0, 0, 0]);
        guest.write_words(OPTIONS, &[size, version, 0, 0, 0, 0, flags, POLICY]);
        if version == 2 {
            guest.write_words(OPTIONS, &[28]);
            assert_eq!(guest.create_realm(OPTIONS as i32), NAPI_INVALID_ARG);
            guest.write_words(OPTIONS, &[size]);
            guest.write_words(POLICY + 4, &[u32::MAX]);
            assert_eq!(guest.create_realm(OPTIONS as i32), NAPI_INVALID_ARG);
            guest.write_words(POLICY + 4, &[0]);
        }
        assert_eq!(guest.create_realm(OPTIONS as i32), 0);
        assert_eq!(guest.run_script_in_realm(EVAL), 0);
        assert_eq!(guest.integer(), -1);
        assert_eq!(guest.set_policy(0), 0);
        assert_eq!(guest.run_script_in_realm(EVAL), 0);
        assert_eq!(guest.integer(), if version == 1 { -1 } else { 42 });
        assert_eq!(guest.number(EVAL), 42);
        assert_eq!(guest.release(), 0);
    }
}
