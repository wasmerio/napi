#ifndef NAPI_TEMPORAL_H_
#define NAPI_TEMPORAL_H_

#include "js_native_api.h"

EXTERN_C_START

// Create a fresh Temporal namespace in the current realm without changing
// globals. The returned handle belongs to the caller's current handle scope.
NAPI_EXTERN napi_status NAPI_CDECL napi_temporal_create(napi_env env, napi_value* result);

// Install lazy Temporal and Date.prototype.toTemporalInstant properties in
// the current realm. Call before application code replaces its intrinsics.
// A realm with an existing, defined Temporal is left untouched.
NAPI_EXTERN napi_status NAPI_CDECL napi_temporal_install(napi_env env);

EXTERN_C_END

#endif  // NAPI_TEMPORAL_H_
