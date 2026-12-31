# node_api.h in napi

`include/js_native_api.h` is the engine: values, objects, functions,
ArrayBuffers and typed arrays. napi implements it for V8 and QuickJS, and
`include/unofficial_napi.h` extends it.

`include/node_api.h` is Node's runtime on top of that: addon registration,
the event loop, async work, threadsafe functions, async context, Buffers and
env teardown. Most of it was never napi's. Edge.js defines async work,
threadsafe functions, `napi_get_uv_event_loop`, `napi_make_callback` and the
rest in its own `src/node_api.cc`. The calls napi still defines are
**deprecated**:

| Call | Why it is the embedder's |
|---|---|
| `napi_create_buffer`, `napi_create_buffer_copy`, `napi_create_external_buffer`, `node_api_create_buffer_from_arraybuffer`, `napi_is_buffer`, `napi_get_buffer_info` | A Buffer is a Uint8Array with `Buffer.prototype`, which Node's `lib/` makes. Only the embedder that runs `lib/` has it; napi could only look it up on the global, which a script controls. |
| `napi_add_env_cleanup_hook`, `napi_remove_env_cleanup_hook` | Node runs them when its Environment is cleaned up, which is the embedder's teardown. The embedder keeps them; what must run at the env's release, interleaved with its finalizers (a hook a finalizer adds then), it runs from the callback it sets with `unofficial_napi_set_env_cleanup_callback` (see [Env cleanup hooks](#env-cleanup-hooks)). |
| `napi_fatal_exception` | Node reports it as an uncaught exception (`process.on('uncaughtException')`), which is the embedder's. napi only throws it. |
| `napi_fatal_error` | Kept with the others so an embedder takes over all of `node_api.h`. A native build aborts the process; the WASIX host prints the text and ends only the guest, as `unreachable` does. On host JS, a call from inside a JavaScript callback ends only that callback, and the guest goes on. |

## Building without them

CMake option `NAPI_PROVIDE_NODE_API` (default `ON`) compiles these calls
(`v8/src/node_api_v8.cc`, `quickjs/src/node_api_quickjs.cc`). An embedder
that defines them turns it off; otherwise a native link has two definitions
of each. With it off, the same files build as `napi_v8_node_api` /
`napi_quickjs_node_api`, which only napi's own tests link. napi's own code
never calls the public names (it uses the
provider's internal `napi_v8_*` / `napi_quickjs_*` functions), so it does
not end up in the embedder's.

The WASIX host (`build.rs`) keeps them and keeps serving the `napi`
imports of the same names (except `napi_fatal_exception` and
`node_api_create_buffer_from_arraybuffer`, which it never served), so a guest
built before its embedder defined them still runs. A guest whose embedder
defines them no longer imports them.

## Making a Buffer without them

`unofficial_napi_create_uint8array(env, length, prototype_or_null, &data,
&result)` makes a zero-filled Uint8Array of the current realm over its own
ArrayBuffer and gives it a prototype. With the embedder's `Buffer.prototype`
that is a Node Buffer, made in one call (one import on WASIX) without running
JS. It allocates fallibly: at the memory's limit it fails with
`napi_generic_failure` instead of aborting. `unofficial_napi_create_uint8array_copy`
makes one holding a copy of given bytes, with no pointer back (on host JS a
JavaScript-owned copy; `napi_create_buffer_copy` without `result_data`).
The other Buffer calls compose from `js_native_api.h`:

- `napi_create_external_buffer`: `napi_create_external_arraybuffer`, then
  `napi_create_typedarray` and `node_api_set_prototype`.
- `node_api_create_buffer_from_arraybuffer`: `napi_create_typedarray` over
  the ArrayBuffer and `node_api_set_prototype`.
- `napi_is_buffer`: `napi_is_typedarray` or `napi_is_dataview` (Node's
  `Buffer::HasInstance` is any ArrayBufferView).
- `napi_get_buffer_info`: `napi_get_typedarray_info` or
  `napi_get_dataview_info`.

Two of napi's own APIs that return bytes return plain Uint8Arrays, never
Buffers: `unofficial_napi_bytecode_serialize` and
`unofficial_napi_module_wrap_create_cached_data`. The embedder gives them its
Buffer prototype where its API promises a Buffer. The serdes binding's
`Serializer#releaseBuffer` returns a Buffer, because released guests return it
from `v8.serialize()` as it is. It takes `Buffer.prototype` from the env's
global, like `napi_create_buffer`, and is a plain Uint8Array where there is no
Buffer. What happens if the guest replaces that `Buffer`, or if reading it
throws, is unspecified: engines differ, and one may keep the first prototype it
found.

## Env cleanup hooks

An embedder that defines `napi_add_env_cleanup_hook` keeps the hooks and runs
them at the env's release through `unofficial_napi_set_env_cleanup_callback`:
napi calls that callback in step 1 of `unofficial_napi_release_env`, before
its own hooks, and again until it runs nothing more. It is set apart from
`unofficial_napi_attach_env`, at any time and as often as wanted with the same
callback, so it does not take the env's one attachment: an addon can add a
hook before the embedder attaches its hooks. An env has one such callback;
another is refused with `napi_invalid_arg`, so `napi_ok` means the release
will call this one. The WASIX host runs no guest callback at a release and
refuses it (`napi_generic_failure`): there, a hook the embedder could not run
is refused rather than kept.

## The guest ABI

What follows is for WASIX and browser guests, which import N-API from the
modules `napi`, `napi_extension_wasmer_v0` and `env`. Every import a stable
release serves is permanent: its name, wasm signature, struct layouts,
constants and the contract below never change, and it is never removed. That
includes the `unofficial_*` calls and the deprecated ones. New imports can be
added. Implementations can change: a call can gain features, get faster or
stop failing as unsupported.

`abi/napi.txt` lists all imports, constants and layouts. After an addition,
update it with `python3 abi/facts.py` for the headers and with
`NAPI_ABI_BLESS=1 cargo test --lib guest::imports` for the imports. The Wasmer
repository compares it with its record of the stable ABI and refuses a change
or a removal.

### Values

- The ABI is wasm32. Pointers, `size_t`, enums and handles (`napi_env`,
  `napi_value`, `napi_ref`, ...) are `i32`, and handle 0 is NULL. The headers
  refuse wasm64.
- A `bool` parameter is an `i32`, true when it is not 0. In memory a `bool` is
  one byte.
- A callback is an index into the guest's `__indirect_function_table`.
- Memory that a call hands to the guest, such as a new Buffer's, comes from the
  guest's exported `unofficial_napi_guest_malloc` or `malloc`
  (`(i32) -> i32`) in a browser. Without either export these calls fail there.
  Other hosts do not call them.

### Structs

Structs that start with `size` and `version` grow only at the end, with a new
version. `size` is at least the size of that version. An unknown version is
`napi_invalid_arg`. Hosts ignore padding and reserved bytes, which never get a
meaning. `include/unofficial_napi_wasm32_abi.h` has their layouts.

All other structs are final. A larger form needs a new function.

A value that a call does not know, of an enum or a set of flags, is
`napi_invalid_arg`, so that a later version can give it a meaning. The exceptions
are unknown bits of `napi_key_filter`, and of `napi_property_attributes` in
Node-API's own calls: they are ignored, as in Node. `tests/guest_unknown_inputs.rs`
has a row for each other input.

| Struct | Bytes | Fields at |
|---|---|---|
| `napi_property_descriptor` | 32 | `utf8name` 0, `name` 4, `method` 8, `getter` 12, `setter` 16, `value` 20, `attributes` 24, `data` 28 |
| `napi_extended_error_info` | 16 | `error_message` 0, `engine_reserved` 4, `engine_error_code` 8, `error_code` 12 |
| `napi_node_version` | 16 | `major` 0, `minor` 4, `patch` 8, `release` 12 |
| `napi_type_tag` | 16 | `lower` 0, `upper` 8 |
| `unofficial_napi_js_source` | 12 | `kind` 0, `text` 4, `bytecode` 8 |
| `unofficial_napi_bytecode_open_result` | 8 | `bytecode` 0, `cache_rejected` 4, `can_parse_as_module` 5 |
| `unofficial_napi_error_metadata` | 28 | `source_line` 0, `script_resource_name` 4, `stderr_line` 8, `thrown_at` 12, `line_number` 16, `start_column` 20, `end_column` 24 |
| `unofficial_napi_heap_space_statistics` | 96 | `space_name` 0 (64 bytes), `space_size` 64, `space_used_size` 72, `space_available_size` 80, `physical_space_size` 88 |
| `unofficial_napi_heap_code_statistics` | 32 | four `uint64_t`, in the order of the header |
| `unofficial_napi_heap_snapshot_options` | 2 | `expose_internals` 0, `expose_numeric_values` 1 |

`unofficial_napi_module_create_result` (12 bytes: `module` 0,
`module_requests` 4, `has_top_level_await` 8) has the layout that the
`version` of the create options selects.

### Calls with more to their contract

- **`napi_get_last_error_info`**: the record and its `error_message` belong to
  the env. Do not free or change them. They are valid until the next N-API
  call on that env. Hosts return `napi_ok` today without setting `*result`, so
  set it to NULL first and expect it to stay NULL.
- **`napi_fatal_error`** never returns to the guest. A guest may import it
  without a result, as `node_api.h` declares it, or with an `i32` result.
- **`napi_create_array_with_length`** with a length of 2^31 or more: V8 gives
  an empty array, as in Node. QuickJS and browsers give one of that length.
  To get that everywhere, create an empty array and set its `length`.
- **Callbacks a host may not run.** These calls return `napi_ok` whether or
  not the host will ever run the callback. A host that does not run it today
  may do so later. Pass a function of the right type and do not rely on it
  being called.

  | Call | Callback | When it may run |
  |---|---|---|
  | `napi_add_env_cleanup_hook` | `(arg: i32) -> ()` | while the env is released, most recent first |
  | `napi_create_external`, `napi_add_finalizer`, `napi_wrap`, `napi_create_external_arraybuffer`, `napi_create_external_buffer` | `(env: i32, data: i32, hint: i32) -> ()` | at most once, after the value was collected or while the env is released |
  | `napi_set_instance_data` | `(env: i32, data: i32, hint: i32) -> ()` | at most once, while the env is released |
  | `unofficial_napi_configure_near_heap_limit_callback` | `(env: i32, data: i32, current: i32, initial: i32) -> i32` | when the heap is nearly full |

  A callback runs on the env's thread, inside an N-API call or once the guest
  has returned.
  `unofficial_napi_set_env_cleanup_callback` is different: `napi_ok` means that
  the callback will run, and hosts that cannot run it return
  `napi_generic_failure`.
- **`napi_get_version` and `napi_get_node_version`**: the values can rise. The
  version record belongs to the host and is valid as long as the env.
- **`node_api_set_prototype`, `node_api_is_sharedarraybuffer` and
  `node_api_create_sharedarraybuffer`** are experimental in Node. The
  signatures here are permanent, even if Node changes its own.
- **Diagnostics** (`unofficial_napi_get_heap_*`, `take_heap_snapshot`,
  `profile_*`, `get_promise_details`, `get_proxy_details`, `preview_entries`,
  `get_call_sites`, `get_error_metadata`, `get_hash_seed`): only signatures and
  layouts are permanent. The values depend on the engine and may be zero or
  empty.
- **Deprecated** means "use something else in new code", never "will be
  removed".

### `env` helpers

Stable as well, the C++-mangled name included:

| Import | Type |
|---|---|
| `uv_cpu_info`, `uv_interface_addresses` | `(i32, i32) -> i32` |
| `uv_free_interface_addresses` | `(i32, i32) -> ()` |
| `uv_resident_set_memory` | `(i32) -> i32` |
| `uv_get_free_memory`, `uv_get_total_memory` | `() -> i64` |
| `_Z20OSSL_set_max_threadsP15ossl_lib_ctx_sty` | `(i32, i64) -> i32` |

### Features an engine lacks

Hosts share one contract, not one set of features. A host performs a call or
returns a documented failure, which is `napi_generic_failure` for a feature
its engine lacks. The outputs then hold no result: they are zero or as the
guest left them. A host never reports success for a restriction that it does
not enforce.

QuickJS only serves native programs today; it keeps to the same rules.

| Not supported today | QuickJS | Browser |
|---|---|---|
| `unofficial_napi_set_realm_code_generation`, `unofficial_napi_create_trusted_script` | fails | fails |
| `unofficial_napi_dispose_realm` | fails | only for a realm that is the embedder's own document frame |
| `unofficial_napi_create_realm` with a code generation restriction | fails | fails |
| `unofficial_napi_is_executing_js`, `unofficial_napi_memory_pressure` | supported | fails |

Browsers also lack most diagnostics, termination and interrupts, which fail
the same way. Guests cannot use `unofficial_napi_set_env_cleanup_callback` on
any host.

### Not importable yet

The headers declare these, but no host serves them, and a guest that imports
one is refused. They may be added later. Until then the guest has to define
them, as Edge.js does for most.

- `js_native_api.h`: `node_api_create_external_string_latin1`,
  `node_api_create_external_string_utf16`,
  `node_api_create_object_with_properties`,
  `node_api_create_property_key_latin1`, `node_api_create_property_key_utf16`,
  `node_api_create_property_key_utf8`, `node_api_create_syntax_error`,
  `node_api_post_finalizer`, `node_api_symbol_for`,
  `node_api_throw_syntax_error`.
- `node_api.h`: `napi_acquire_threadsafe_function`,
  `napi_add_async_cleanup_hook`, `napi_async_destroy`, `napi_async_init`,
  `napi_call_threadsafe_function`, `napi_cancel_async_work`,
  `napi_close_callback_scope`, `napi_create_async_work`,
  `napi_create_threadsafe_function`, `napi_delete_async_work`,
  `napi_fatal_exception`, `napi_get_threadsafe_function_context`,
  `napi_get_uv_event_loop`, `napi_make_callback`, `napi_module_register`,
  `napi_open_callback_scope`, `napi_queue_async_work`,
  `napi_ref_threadsafe_function`, `napi_release_threadsafe_function`,
  `napi_remove_async_cleanup_hook`, `napi_unref_threadsafe_function`,
  `node_api_create_buffer_from_arraybuffer`, `node_api_get_module_file_name`.

`napi_webassembly.h` is a library that a guest links, not a set of imports.
