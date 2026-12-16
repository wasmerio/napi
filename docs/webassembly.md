# WebAssembly for native N-API hosts

V8 has its own `WebAssembly`. QuickJS has none, so the optional
`napi_webassembly` archive provides one through Node-API: `Module`,
`Instance`, `Memory`, `Table`, `Global`, `compile`, `instantiate`,
`validate` and the streaming calls. It runs over a Wasm C API (`wasm.h`,
with Wasmer's shared-memory extensions), so a WebAssembly engine such as
Wasmer compiles and runs the modules. Shared memories work across workers,
and a `Module` or a shared `Memory` can be sent in a message.

## Enable the extension

Set `NAPI_BUILD_WEBASSEMBLY=ON` when configuring the repository with CMake,
and set `NAPI_WEBASSEMBLY_C_API_TARGET` to a target that provides the C API:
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

Once the host has created the environment, call the installer on the owner
thread in an active handle scope, before running application code. Do it in
every environment that should have WebAssembly, workers included: a message
that carries a `Module` or a `Memory` can only be read in an environment
that has it.

```c
#include "napi_webassembly.h"

napi_status initialize_env(napi_env env) {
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

Unlike Temporal's factory, it returns the environment's one namespace: the
first call creates it, later calls return the same object. The objects the
extension makes itself, such as a `Module` read from a message or a
`Memory` an instance exports, take their constructors from it. With V8,
whose engine has its own WebAssembly, `napi_webassembly_create` fails with
`napi_generic_failure` and throws nothing.

## How it fits a provider

The extension needs a few things N-API cannot express. The provider
defines them in the `napi_webassembly_engine` namespace of
`lib/src/napi_webassembly_engine.h`, which is internal to napi. QuickJS
defines them in `quickjs/src/internal/napi_webassembly_engine.cc`; V8
defines them to fail.

- `create_shared_buffer`: a SharedArrayBuffer over a shared memory's
  storage, which the Wasm engine owns. It also carries a `Module` or a
  shared `Memory` in a message (below).
- `create_remote_shared_buffer`: a SharedArrayBuffer whose bytes the process
  cannot address. In a WASIX guest a shared memory lives in the host, so
  every typed array, DataView and `Atomics` access goes through read, write,
  atomic, wait and notify callbacks. The QuickJS fork has the hooks for this
  (`JSSharedArrayBufferFunctions.sab_read` and the rest).
- `set_state` / `get_state`: the extension's state in an environment. The
  environment destroys it as it is released, with its cleanup hooks, before
  it finalizes the values still alive. `set_state` also hands the provider
  the extension's `message_hooks`, so the provider never calls the extension
  directly and a host without the extension links the provider alone.

### Messages

A `WebAssembly.Module` or a shared `WebAssembly.Memory` is carried as a
SharedArrayBuffer that holds the Wasm engine's shared handle
(`wasm_module_share`, `wasm_memory_share`). The receiving environment makes
a new object from it (`wasm_module_obtain`, `wasm_memory_obtain`). This is
what V8's ValueSerializer does for its own WebAssembly objects.

QuickJS's serializer has no such delegate, so the provider does the work
around it (`quickjs/src/internal/napi_webassembly_message.cc`), only in an
environment that has made such an object. If the message reaches one, the
provider copies the message's arrays, plain objects, Maps and Sets, with
each WebAssembly object replaced by an empty placeholder object. It writes
`[copy, placeholders, carriers]` in the message's place and marks the
payload. `JS_WRITE_OBJ_REFERENCE` keeps the placeholders' identity. The
reader rebuilds each object from its carrier and puts it in its
placeholder's place. A message with no WebAssembly object is written as it
is.

## Buffers the process cannot address

`unofficial_napi_acquire_buffer_lease` works for such a buffer: it copies the
leased range in when it is acquired and writes it back when a writable lease
is released modified. The provider answers `napi_engine_buffer_is_remote`,
`napi_engine_buffer_read` and `napi_engine_buffer_write`
(`lib/src/napi_engine_buffer.h`); V8 answers that no buffer is remote. A host
that reads or writes a WebAssembly memory (Edge.js's `node:wasi`) leases each
range, and the same code works natively and in a WASIX guest.

## Tests

No native Wasmer release has the shared-memory C API yet
(`wasm_memory_share` and the rest), so the extension cannot link natively
today. Edge.js exercises it in its WASIX build under napi's runner.
