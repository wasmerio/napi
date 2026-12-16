# Temporal for native N-API hosts

The optional `napi_temporal` archive exposes ECMAScript Temporal to a JavaScript
realm through Node-API. The same archive works with `napi_v8` and
`napi_quickjs`. [Boa's temporal_rs](https://github.com/boa-dev/temporal)
handles the eight value types, calendar arithmetic, parsing, formatting,
rounding and time zones. It includes a time zone database. `Temporal.Now`
uses the host clock and local time zone, with UTC as the fallback.

## Enable the extension

Set `NAPI_BUILD_TEMPORAL=ON` when configuring the repository with CMake.
Link the extension before the provider. For example, a QuickJS host can use

```cmake
set(NAPI_BUILD_TEMPORAL ON CACHE BOOL "")
set(NAPI_BUILD_QUICKJS ON CACHE BOOL "")
set(NAPI_BUILD_V8 OFF CACHE BOOL "")
add_subdirectory(napi)
target_link_libraries(my_host PRIVATE napi_temporal napi_quickjs)
```

For V8, enable `NAPI_BUILD_V8` and link `napi_temporal napi_v8`. The build
uses Cargo with the separate [Temporal manifest](../extensions/temporal/Cargo.toml) and
lockfile. The default engine builds leave the extension disabled and require
no Rust toolchain for it. The archive has no Wasmer dependency.

Once the host has created the environment, call the installer on the owner
thread in an active handle scope. For a second [realm](realms.md), enter
that realm and repeat the call. Install before running application code so
the factory captures the realm's original intrinsics.

```c
#include "napi_temporal.h"

napi_status initialize_realm(napi_env env) {
  return napi_temporal_install(env);
}
```

The installer defines a non-enumerable `globalThis.Temporal` and adds
`Date.prototype.toTemporalInstant` if missing. It leaves a realm with a
defined `Temporal` untouched, including a V8 realm with native Temporal.
If installation throws, the exception remains pending on the environment.

To use Boa's implementation alongside an existing Temporal or export it from
a module without changing any globals, use the factory instead.

```c
napi_status export_temporal(napi_env env, napi_value exports) {
  napi_value temporal;
  napi_status status = napi_temporal_create(env, &temporal);
  if (status != napi_ok) return status;
  return napi_set_named_property(env, exports, "Temporal", temporal);
}
```

Each factory call creates a distinct namespace with its own constructors and
private fields. Keep one namespace per realm if objects need to share the
same brands. The returned handle follows ordinary N-API scope rules.

## Behavior and limits

```js
const start = Temporal.ZonedDateTime.from(
  "2024-03-10T01:30-05:00[America/New_York]"
);
start.add({ days: 1 }).hour;   // 1
start.add({ hours: 24 }).hour; // 2
start.toInstant().epochNanoseconds; // bigint
```

The [embedded factory](../extensions/temporal/src/temporal.js) supplies constructors,
prototype descriptors, type checks and JavaScript coercions. It passes
primitive records and private handles to a native callback. The provider
must support `napi_run_script`, BigInt, class private fields, and external
ArrayBuffers. The buffers act as private lifetime handles. The Rust values
are outside the visible byte range. Environment teardown detaches the
buffers before freeing the values.

The extension covers the core ECMAScript API. `toLocaleString()` uses the
standard fallback string representation. The extension does not patch
`Intl.DateTimeFormat`, add structured-clone support, or add WebAssembly guest
imports.

## Tests

With the repository's pinned QuickJS submodule and the usual V8 build
prerequisites, run the shared fixtures on both providers with

```sh
cmake -S . -B build-temporal -DNAPI_BUILD_TEMPORAL=ON \
  -DNAPI_BUILD_QUICKJS=ON -DNAPI_BUILD_V8=ON
cmake --build build-temporal --target napi_quickjs_test_temporal napi_v8_test_temporal -j 8
ctest --test-dir build-temporal -R '_test_temporal\.' --output-on-failure
```

To run conformance tests, add
`-DNAPI_TEMPORAL_TEST262_ROOT=/path/to/test262` to the configure command
and rebuild the fixtures. The path points to a [Test262 checkout](https://github.com/tc39/test262)
containing `harness` and `test`. The runner exercises the synchronous scripts in
`test/built-ins/Temporal` and `test/built-ins/Date/prototype/toTemporalInstant`
in both strict and non-strict mode, each in a fresh environment. It removes
any engine-provided Temporal before installing the extension.
