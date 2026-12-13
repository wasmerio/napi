# Host JavaScript regressions

Run the context tests directly, without compiling Wasmer or installing npm dependencies:

```sh
node --expose-gc --test tests/host-js/*.test.mjs
bun test tests/host-js/*.test.mjs
```

The tests extract the context implementation from the JavaScript embedded in
`src/snapi_js.rs`. They cover virtual global identity, lazy host accessor reads,
context-owned writes, Error constructor/prototype ownership, native error
compatibility, causes/subclasses, stack formatting and collection of released
contexts and their shared WebAssembly buffers. Retained callback wrappers must
become inert on release and allow collection of their contexts and dispatch
captures. A callback wrapper passes the realm it was made in to its dispatch,
and is all that keeps that realm alive. The shared-object registry and
module loader are outside this isolated test.

`finalizer-queue.test.mjs` extracts the finalizer queue the same way. It
checks that a drain takes only objects the host collected, oldest first, with
20,000 live ones registered; that queues are independent; that a retried id is
queued once; that removing an id cancels a queued or later collection; that
author code replacing `Map` or `FinalizationRegistry` methods afterwards
changes nothing; and, with the host's own GC, that a collected object is
reported and a live one is not.

`native-realm.test.mjs` loads the whole embedded JavaScript into a `vm`
realm, with and without a fake `__wasmerNapiNativeRealm` bridge. With it,
scripts run in the realm's global with their filename and offsets, global
lexical declarations persist, the realm serves one environment and refuses
secondary contexts (but those its embedder makes with a `createRealm` hook,
whose scripts, compiled functions and callbacks keep to their realm) and
modules. Compiled functions honor context extensions. Callbacks and drained guest
code are bracketed, an `invokeCallback` hook makes JavaScript calls into guest
functions, checkpoints, release and the bracketing hooks go to the
bridge without letting its errors escape, and the bridge global is removed once
captured; a bridge that can't be removed is refused. Without it, contexts stay
isolated.

`detached-arraybuffer.test.mjs` loads the whole embedded JavaScript into a
`vm` realm, with and without ES2024's `ArrayBuffer.prototype.detached`, and
checks the inspection behind `napi_is_detached_arraybuffer`: live, empty and
resizable buffers, from that realm or another, are not detached; transferred
ones are; a SharedArrayBuffer, a view, a proxy or a look-alike is not an
ArrayBuffer. Page code that afterwards replaces the ArrayBuffer getters,
`Function.prototype.call` or `Uint8Array`, with functions that throw or that
accept anything, changes none of these answers.

`rejections-and-values.test.mjs` loads the whole embedded JavaScript into a
`vm` realm. It checks that napi_detach_arraybuffer detaches buffers of any
realm with ES2024's `transfer`, and without it through `structuredClone`, and
refuses a WebAssembly memory's buffer and anything but an ArrayBuffer; that
napi_create_dataview takes ArrayBuffers and SharedArrayBuffers, refuses a range
that does not fit and uses the intrinsic `DataView`; that
unofficial_napi_get_constructor_name gives V8's names (a string
`Symbol.toStringTag`, then the `constructor` from the prototype on) without
running getters; and that BigInts convert with the intrinsic `asIntN` and
`asUintN`. For the promise reject callback, a stand-in browser global checks
that only trusted `unhandledrejection` and `rejectionhandled` events call it,
with V8's events and arguments, through capturing listeners and getters taken
at load, that a rejection it took is not reported by the browser too, and that
removing it removes the listeners; child processes (the test runner fails a
test that leaves a rejection unhandled) check Node's `unhandledRejection` and
`rejectionHandled` the same way. A host with neither refuses the callback.

Custom `Error.prepareStackTrace` tests detect whether the engine honors the
hook. Bun 1.3.14 does not honor it in the same way as V8, so those three tests skip
while the ownership and collection tests still run.

Stack support is cached by the host capture function, allowing an embedding
SDK to install a stack shim later. Modern V8 reuses its native lazy stack
accessor; Node 20 and target-bound shim accessors exercise the fallback.

The Wasm Rust test `snapi_js::tests` creates 64 real N-API callback trampolines,
releases their environment, checks that no unowned externref roots remain, and
verifies the Rust closure captures are freed immediately without GC. It invokes
a saved callback after release, which must return `undefined` through its empty
dispatch slot instead of entering the freed environment or throwing a
dropped-closure error. The finalizer tests check that finalizers and
buffer finalizers are taken only once their object is reported collected, that
`napi_remove_wrap` cancels its finalizer even after that report, and that the
bookkeeping stays consistent. With a matching `wasm-bindgen-test-runner`, `rust-src`
and Acorn available to the runner, execute it with:

```sh
RUSTFLAGS='-C target-feature=+atomics,+bulk-memory,+mutable-globals' \
CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER=wasm-bindgen-test-runner \
  ./cargo-standalone.sh +nightly test --locked \
  --target wasm32-unknown-unknown --features js --lib \
  --test host_js_lazy_properties -Z build-std=std,panic_abort
```

CI installs the runner version recorded in `Cargo.standalone.lock`. Its
temporary directory contains the Acorn dependency so wasm-bindgen's generated
host module can resolve the parser without adding npm dependencies to this
crate.

`lazy-properties.test.mjs` exercises the portable lazy-property helpers,
including every attribute combination, strings/symbols and key order,
pre-read writes/deletes, inherited reads/writes, retry/re-entry/mutation,
validation, proxies, realm ownership, filtered enumeration and initializer
collection. Configurable accessors become ordinary data properties after the
first successful value read; otherwise a retained accessor caches the result.
The Wasm Rust tests additionally check the actual bridge's value handles,
status codes, pending exceptions, filtered keys and guest callback realms.
`host_js_lazy_properties.rs` instantiates a real Wasm guest and verifies
callback entry from both a names getter and the lazy initializer, one-time
initialization, and valid/out-of-bounds one-byte boolean outputs.

Portable JavaScript cannot reproduce native lazy data properties exactly:

- Descriptor reads expose an accessor and do not initialize it. Redefinition
  through `Object.defineProperty` also does not initialize it.
- Non-configurable accessors, including properties sealed/frozen before their
  first read, remain accessors after initialization. Freezing cannot disable
  an accessor's existing setter, so writable ones remain writable.
- Proxies cannot be detected portably. Defining on one, reading it, or querying
  one previously passed to define can run traps; their exceptions propagate.
  Queries on untracked objects/proxies return false without traps.
- Failed inherited writes to primitive/non-extensible receivers throw even
  from sloppy callers. Recursion/mutation guard errors use the provider realm;
  the initializer itself runs in its own realm.

No global reflection or integrity-level builtins are patched. Callers requiring
native descriptor/freeze semantics should define their values eagerly instead.
