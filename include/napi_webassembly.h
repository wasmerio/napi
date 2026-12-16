#ifndef NAPI_WEBASSEMBLY_H_
#define NAPI_WEBASSEMBLY_H_

#include "js_native_api.h"

EXTERN_C_START

// Create the current realm's WebAssembly namespace without exposing it, or
// return it if it exists. The returned handle belongs to the caller's current
// handle scope. Fails with napi_generic_failure on a provider whose engine has
// its own WebAssembly (V8).
NAPI_EXTERN napi_status NAPI_CDECL napi_webassembly_create(napi_env env, napi_value* result);

// Install WebAssembly in the current realm. A realm with an existing, defined
// WebAssembly is left untouched, including V8's own.
NAPI_EXTERN napi_status NAPI_CDECL napi_webassembly_install(napi_env env);

EXTERN_C_END

#endif  // NAPI_WEBASSEMBLY_H_
