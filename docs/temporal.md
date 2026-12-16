# Temporal for native N-API hosts

The optional `napi_temporal` archive exposes ECMAScript Temporal to a JavaScript
realm through Node-API. The same archive works with `napi_v8` and
`napi_quickjs`. C++20 bindings call the generated `temporal_capi` API for
[Boa's temporal_rs](https://github.com/boa-dev/temporal). The library handles
all eight value types, calendar arithmetic, parsing, formatting, rounding
and time zones. It includes a time zone database. `Temporal.Now`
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

For V8, enable `NAPI_BUILD_V8` and link `napi_temporal napi_v8`. The extension
requires Cargo and a C++20 compiler with exceptions enabled. Its
[build script](../extensions/temporal/build.rs) compiles the binding against
the headers shipped with the locked `temporal_capi` crate and bundles both
into a single static archive. A direct Cargo build using the
[Temporal manifest](../extensions/temporal/Cargo.toml) produces the same
archive. Hosts linking it directly should use the C++ linker. The default
engine builds leave the extension disabled. The archive has no Wasmer
dependency. Build the extension and its provider from the same checkout so
that the native callback and realm helpers are available.

Once the host has created the environment, call the installer on the owner
thread in an active handle scope. For a second [realm](realms.md), enter
that realm and repeat the call. Installation only uses the global object
to inspect and define `Temporal`. The provider gets the Date prototype from
a native Date instance. Neither entry point looks up `WeakMap`, `Object`,
`Date`, `Symbol` or `BigInt` on the realm's global.

```c
#include "napi_temporal.h"

napi_status initialize_realm(napi_env env) {
  return napi_temporal_install(env);
}
```

The installer defines a non-enumerable, lazy `globalThis.Temporal` and adds
a lazy `Date.prototype.toTemporalInstant` if missing. The first read of
`Temporal` or the first call to the Date method creates the namespace and its
constructors. Reading a property descriptor can also trigger initialization.
Repeated installation leaves pending lazy properties alone. A realm with
an existing, defined `Temporal`, including V8's own implementation, is left
untouched. If installation throws, the exception remains pending on the
environment.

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

Each `napi_temporal_create` call immediately builds a distinct namespace with
its own constructors and private fields. Keep one namespace per realm if
objects need to share the same brands. The returned handle follows ordinary
N-API scope rules.

## Behavior and limits

```js
const start = Temporal.ZonedDateTime.from(
  "2024-03-10T01:30-05:00[America/New_York]"
);
start.add({ days: 1 }).hour;   // 1
start.add({ hours: 24 }).hour; // 2
start.toInstant().epochNanoseconds; // bigint
```

The [binding tables](../extensions/temporal/src/bindings.cc) map each
JavaScript name to a typed C++ callback. The
[conversion helpers](../extensions/temporal/src/convert.hpp) read observable
properties in order and populate native fields directly. The
[methods](../extensions/temporal/src/methods.hpp) pass these fields to
`temporal_capi`. The small [Rust module](../extensions/temporal/src/lib.rs)
exposes the system time zone and declares the same two functions for Rust callers.
The extension loads no JavaScript source.

The provider traces each callback's capture, so a borrowed method keeps
its namespace alive and unreachable cycles can be collected. Each instance
owns a native Temporal value via `napi_wrap`. The
[callback helpers](../extensions/temporal/src/napi.hpp) check the type and
namespace tag before calling `napi_unwrap`. Finalizers release values when the
corresponding objects are collected or the environment is released. Copying
properties or wrapping an instance in a proxy does not transfer its brand.

V8 stores wraps and tags in private properties. QuickJS stores them by
object identity and removes them with native weak-reference callbacks.
QuickJS retains the original `Date.prototype.getTime` method and each realm's
native BigInt conversion function. Its public C API lacks a Date value reader
and an arbitrary-precision BigInt parser. BigInt creation from words does not
evaluate generated JavaScript.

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
