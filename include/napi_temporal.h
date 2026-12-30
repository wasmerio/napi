#ifndef NAPI_TEMPORAL_H_
#define NAPI_TEMPORAL_H_

#include "js_native_api.h"

EXTERN_C_START

// Create a fresh Temporal namespace in the current realm without changing
// globals. The returned handle belongs to the caller's current handle scope.
NAPI_EXTERN napi_status NAPI_CDECL napi_temporal_create(napi_env env, napi_value* result);

// Install Temporal and Date.prototype.toTemporalInstant in the current realm.
// A realm with an existing, defined Temporal is left untouched.
NAPI_EXTENSION_WASMER_EXTERN napi_status NAPI_CDECL unofficial_napi_temporal_install(napi_env env);

EXTERN_C_END

#endif  // NAPI_TEMPORAL_H_
