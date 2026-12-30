//! Exercise live document policies through Wasm memory.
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
    let mut guest = Guest::new(&ctx, &engine, &module, tx);
    assert_ne!(guest.create(), 0);

    // Install before the first script, then try invalid replacements.
    guest.write_words(POLICY, &[24, 1, 0, 0, 0, 0]);
    assert_eq!(guest.set_policy(POLICY as i32), 0);
    assert_eq!(guest.number(EVAL), -1);
    assert_eq!(guest.set_policy(-1), NAPI_INVALID_ARG);
    for words in [
        [24, 1, 2, 0, 0, 0],
        [24, 1, 0x200, 0, 0, 0],
        [24, 1, 0, u32::MAX, 0, 0],
        [23, 1, 0, 0, 0, 0],
        [24, 0, 0, 0, 0, 0],
        [24, 2, 0, 0, 0, 0],
    ] {
        guest.write_words(POLICY, &words);
        assert_eq!(guest.set_policy(POLICY as i32), NAPI_INVALID_ARG);
        assert_eq!(guest.number(EVAL), -1);
    }
    assert_eq!(guest.set_policy(0), 0);
    assert_eq!(guest.number(EVAL), 42);

    // Only a child whose creator allowed eval can regain it on reset.
    for (flags, expected) in [(0x100, -1), (0x101, 42)] {
        guest.write_words(OPTIONS, &[28, 1, 0, 0, 0, 0, flags]);
        assert_eq!(guest.create_realm(OPTIONS as i32), 0);
        guest.write_words(POLICY, &[24, 1, 0, 0, 0, 0]);
        assert_eq!(guest.set_policy(POLICY as i32), 0);
        assert_eq!(guest.run_script_in_realm(EVAL), 0);
        assert_eq!(guest.integer(), -1);
        assert_eq!(guest.set_policy(0), 0);
        assert_eq!(guest.run_script_in_realm(EVAL), 0);
        assert_eq!(guest.integer(), expected);
        assert_eq!(guest.number(EVAL), 42);
    }
    assert_eq!(guest.release(), 0);
}
