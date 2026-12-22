//! Functions that V8 and the native bridge call through the C ABI. A panic
//! cannot unwind out of one: Rust aborts the process, and with it every guest
//! the host runs. Their bodies run in [`guarded`].

use std::{
    io::Write,
    panic::{AssertUnwindSafe, catch_unwind},
};

/// Runs `f`, the body of the `extern "C"` function `what`. A panic in it
/// returns `fallback`, which must be an answer the caller copes with.
pub(crate) fn guarded<T>(what: &str, fallback: T, f: impl FnOnce() -> T) -> T {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| {
        report_panic(what);
        fallback
    })
}

/// Reports a panic caught where `what` calls into the host. The panic hook
/// printed its message. Unlike `eprintln!`, this does not panic itself when
/// stderr is gone.
pub(crate) fn report_panic(what: &str) {
    let _ = writeln!(std::io::stderr(), "[{what}] the host panicked");
}
