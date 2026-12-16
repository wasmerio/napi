# WebAssembly for native N-API hosts

V8 has its own `WebAssembly`. QuickJS has none, so the optional
`napi_webassembly` archive provides one through Node-API: `Module`,
`Instance`, `Memory`, `Table`, `Global`, `compile`, `instantiate`,
`validate` and the streaming calls. It runs over a Wasm C API (`wasm.h`,
with Wasmer's shared-memory extensions), so a WebAssembly engine such as
Wasmer compiles and runs the modules. Shared memories work across workers,
and a `Module` or a shared `Memory` can be sent in a message.

## Enable the extension

Set `NAPI_INSTALL_WEBASSEMBLY=ON` in CMake to build the extension and
install it in the initial realm and every new QuickJS realm before scripts
run. Link the QuickJS provider as usual. V8 keeps its native WebAssembly
and the embedder's existing policy.

For explicit installation, set only `NAPI_BUILD_WEBASSEMBLY=ON`.
Both modes require `NAPI_WEBASSEMBLY_C_API_TARGET` to supply the C API,
its `wasm.h` and, natively, its library (`libwasmer.a`). A WASIX build
imports the C API from its host, from the `wasm_c_api_v0` module that
napi's runner serves, so there the target only needs to provide `wasm.h`.
Link the extension before the provider. For example, a QuickJS host can use

```cmake
set(NAPI_BUILD_WEBASSEMBLY ON CACHE BOOL "")
set(NAPI_WEBASSEMBLY_C_API_TARGET my_wasmer_c_api CACHE STRING "")
set(NAPI_BUILD_QUICKJS ON CACHE BOOL "")
set(NAPI_BUILD_V8 OFF CACHE BOOL "")
add_subdirectory(napi)
target_link_libraries(my_host PRIVATE napi_webassembly napi_quickjs)
```

The default builds leave the extension disabled and need no Wasm C API.

For explicit installation, call the installer on the owner thread in an
active handle scope in each realm that needs WebAssembly. A message
carrying a `Module` or a `Memory` needs the extension in the receiving realm.

```c
#include "napi_webassembly.h"

napi_status initialize_realm(napi_env env) {
  return napi_webassembly_install(env);
}
```

The installer defines a non-enumerable `globalThis.WebAssembly`. It leaves a
realm with a defined `WebAssembly` untouched, including V8's own, so a host
can call it with either provider. If installation throws, the exception
remains pending on the environment.

To export WebAssembly from a module without changing any globals, use the
factory instead.

```c
napi_status export_webassembly(napi_env env, napi_value exports) {
  napi_value webassembly;
  napi_status status = napi_webassembly_create(env, &webassembly);
  if (status != napi_ok) return status;
  return napi_set_named_property(env, exports, "WebAssembly", webassembly);
}
```

Each realm owns its namespace and original constructors. Repeated calls in
the same realm reuse that namespace. A `Module` read from a message or
a `Memory` an instance exports uses the receiving realm's constructors.
The environment shares the underlying Wasm engine and store. With V8,
whose engine has its own WebAssembly, `napi_webassembly_create` fails with
`napi_generic_failure` and throws nothing.

## How it fits a provider

The extension uses the internal services in
[`lib/src/napi_extension.h`](../lib/src/napi_extension.h). QuickJS
implements them in [`napi_extension.cc`](../quickjs/src/internal/napi_extension.cc).
V8 declines registration and keeps its native WebAssembly.

- `create_shared_buffer` exposes externally owned storage. A message also
  uses this operation to retain a shared Wasm module or memory handle.
- `create_remote_shared_buffer` represents storage the process cannot
  address. For a WASIX guest, QuickJS forwards reads, writes, atomics,
  waits and notifications to the host.
- `set_state` registers a static extension descriptor with an environment.
  Each descriptor has independent state, optional message hooks and a
  cleanup function. `get_state` looks up the receiving environment's state.
  The provider releases registrations in reverse order during cleanup.

### Messages

QuickJS's native serializer has no callback for wrapped objects. When a
serializer is registered, the [QuickJS integration](../quickjs/src/internal/napi_extension_message.cc)
takes a native snapshot of arrays, objects, Maps and Sets before calling
`JS_WriteObject2`. This reads indexed getters once, even when a getter
creates the first Wasm object. The snapshot and message format are private
to QuickJS. No message script is installed.

For each distinct wrapped object, QuickJS asks extensions in registration
order until one supplies a carrier. The [WebAssembly extension](../extensions/webassembly/src/napi_webassembly.cc)
shares a Module or shared Memory through a SharedArrayBuffer holding the
Wasm handle. A non-shared Memory raises `DataCloneError`.

QuickJS pairs each carrier with a placeholder and records its static
descriptor key in the in-process message. The receiver uses its own
registration for that key to restore one object per placeholder, preserving
aliases and cycles. Registration order can differ between environments.
Only messages carrying an extension's objects require it at the receiver.

### Memory identity and growth

An external ArrayBuffer keeps the original Wasm memory handle alive even
when its Memory wrapper has been collected. Non-shared buffers detach on
successful `grow(0)` and on growth during a call or start function. Shared
buffers retain their original length. Re-exporting imported memory returns
the original JS object. The [export index reader](../extensions/webassembly/src/memory_exports.h)
retains memory indices from the validated module, including across messages.
WASIX can issue separate handles for the same underlying memory.

## Buffers the process cannot address

Native consumers can query lengths and offsets without requesting a data
pointer. For a remote backing store, requesting a pointer from the
ArrayBuffer, TypedArray, DataView or Buffer info APIs returns
`napi_generic_failure` and clears the pointer.

Use `unofficial_napi_acquire_buffer_lease` for an exact range. Read and
read-write leases copy bytes on acquisition. A modified writable lease
publishes the range on release. Offsets are relative to the supplied view.

## Tests

The QuickJS provider tests exercise extension registration, hook order and
remote storage even with WebAssembly disabled. To also run the WebAssembly
fixtures, configure a native QuickJS host as above using a Wasmer development
build that includes `wasm_memory_share`, `wasm_memory_obtain` and the shared
memory type APIs. With both targets enabled, run

```sh
cmake --build build --target napi_quickjs_test_extension_hooks napi_quickjs_test_webassembly
ctest --test-dir build -R '_test_(extension_hooks|webassembly)\.' --output-on-failure
```

The fixtures cover exported function signatures, memory lifetimes, growth,
re-exports, structured cloning and messages across environments.
