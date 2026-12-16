# WebAssembly in napi

V8 has its own `WebAssembly`, and every env has it. QuickJS has none, so napi
provides one: `lib/src/webassembly/` implements the WebAssembly JS API
(`Module`, `Instance`, `Memory`, `Table`, `Global`, `compile`,
`instantiate`, `validate` and the streaming calls) over a Wasm C API
(`wasm.h`, with Wasmer's shared-memory extensions). It is written against
N-API, so it is not tied to QuickJS: any engine without WebAssembly can build
it. Embedders see the same thing as with V8, a global `WebAssembly` in every
env. They call nothing to get it, and `unofficial_napi.h` has nothing for it.

## Building it

The QuickJS provider builds it when CMake's `NAPI_WEBASSEMBLY_C_API_TARGET`
names a target that provides the C API: its `wasm.h` and, natively, the
library (`libwasmer.a`). A WASIX build imports the C API from its host, from
the `wasm_c_api_v0` module that napi's runner serves, so there the target
only needs to provide `wasm.h`. With the option empty (the default), envs
have no `WebAssembly`, as V8 does with `--no-expose-wasm`.

Edge.js passes its `edge_quickjs_wasmer_c_api` target (`cmake/EdgeWasmer.cmake`).

## What the engine provides

The module needs a few things N-API cannot express. The engine defines them,
in the `napi_webassembly_engine` namespace of
`lib/src/webassembly/napi_webassembly.h` (QuickJS:
`quickjs/src/internal/napi_webassembly_engine.cc`):

- `create_shared_buffer`: a SharedArrayBuffer over a shared memory's
  storage, which the Wasm engine owns. It also carries a Module or a shared
  Memory in a message (below).
- `create_remote_shared_buffer`: a SharedArrayBuffer whose bytes the process
  cannot address. In a WASIX guest a shared memory lives in the host, so
  every typed array, DataView and `Atomics` access goes through read, write,
  atomic, wait and notify callbacks. The QuickJS fork has the hooks for this
  (`JSSharedArrayBufferFunctions.sab_read` and the rest).
- `set_state` / `get_state`: the module's state in an env. The env destroys
  it as it is released, with its cleanup hooks, before it finalizes the
  values still alive.

The engine also calls the module:

- `napi_webassembly::install(env)` as it makes each env;
- `is_serializable_object`, `serialize_object` and `deserialize_object`
  from its message serializer.
  A `WebAssembly.Module` or a shared `WebAssembly.Memory` is carried as a
  SharedArrayBuffer that holds the Wasm engine's shared handle
  (`wasm_module_share`, `wasm_memory_share`). The receiving env makes a new
  object from it (`wasm_module_obtain`, `wasm_memory_obtain`). This is what
  V8's ValueSerializer does for its own WebAssembly objects.

  QuickJS's serializer has no such delegate, so the provider does the work
  around it (`quickjs/src/internal/napi_webassembly_message.cc`), and only
  for an env that has made such an object. If the message reaches one, the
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
is released modified. The engine answers `napi_engine_buffer_is_remote`,
`napi_engine_buffer_read` and `napi_engine_buffer_write`
(`lib/src/napi_engine_buffer.h`); V8 answers that no buffer is remote. An
embedder that reads or writes a WebAssembly memory (Edge.js's `node:wasi`)
leases each range, and the same code works natively and in a WASIX guest.
