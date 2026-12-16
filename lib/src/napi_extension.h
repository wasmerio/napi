#ifndef NAPI_LIB_SRC_NAPI_EXTENSION_H_
#define NAPI_LIB_SRC_NAPI_EXTENSION_H_

// Internal extension services. The provider owns each registration for
// the lifetime of the env. Providers may decline an extension.
// Only the extension supplies callbacks, so the provider links independently.

#include <cstddef>
#include <cstdint>

#include "js_native_api.h"

namespace napi_extension
{
    // Intrinsics never consult replaceable global bindings. In sandboxed
    // realms the actual global can differ from the object napi_get_global returns.
    enum class intrinsic { global, to_primitive, to_string_tag };
    napi_status get_intrinsic(napi_env env, intrinsic which, napi_value *result);
    napi_status primitive_to_bigint(napi_env env, napi_value primitive, napi_value *result);

    // Null handles mean absent. Accessors use JS undefined for a missing half.
    struct own_descriptor
    {
        napi_value value;
        napi_value getter;
        napi_value setter;
        napi_property_attributes attributes;
    };
    napi_status get_own_descriptor(napi_env env, napi_value object, napi_value key,
                                   own_descriptor *out);
    napi_status define_accessor(napi_env env, napi_value object, napi_value key,
                                napi_value getter, napi_value setter, napi_property_attributes attributes);

    // The engine traces the function's capture, including cycles. The callback
    // receives this pair as its data for the duration of the call.
    struct callback_capture
    {
        void *data;
        napi_value value;
    };
    napi_status create_function(napi_env env, const char *name, int arity, bool constructor,
                                napi_callback cb, void *data, napi_value capture, napi_value *result);

    // How an engine reaches memory the process cannot address (a WASIX
    // guest's shared WebAssembly.Memory lives in the host). Each returns 0,
    // or -1 on failure; wait returns 0 ("ok"), 1 ("not-equal"), 2
    // ("timed-out") or -1. `operation` and `width` are the engine's.
    struct remote_memory_ops
    {
        int (*read)(void *hint, size_t offset, void *destination, size_t length);
        int (*write)(void *hint, size_t offset, const void *source, size_t length);
        int (*atomic)(void *hint, size_t offset, int operation, int width,
                      uint64_t value, uint64_t replacement, uint64_t *result);
        int (*wait)(void *hint, size_t offset, int width, int64_t expected,
                    int64_t timeout_nanos);
        int (*notify)(void *hint, size_t offset, uint32_t count);
    };

    // Static descriptors are process-local keys shared by sender and receiver.
    // Payloads are in-process only. No pointers to per-env state travel with
    // them. Providers own graph traversal, aliases and the wire format.
    struct descriptor
    {
        void (*destroy)(void *state);
        // Called for individual wrapped objects. Leave carrier null to
        // decline. The first hook to supply a carrier owns its decoding.
        napi_status (*serialize)(napi_env env, void *state, napi_value input,
                                 napi_value *carrier);
        napi_status (*deserialize)(napi_env env, void *state, napi_value carrier,
                                   napi_value *result);
    };

    bool set_state(napi_env env, const descriptor *key, void *state);
    void *get_state(napi_env env, const descriptor *key);

    // A SharedArrayBuffer over `data`, which outlives it: `finalize_cb(nullptr,
    // data, hint)` runs once no SharedArrayBuffer over `data`, in any env or
    // message, is left. It also runs if this fails.
    napi_status create_shared_buffer(napi_env env, void *data, size_t length,
                                     napi_finalize finalize_cb, void *hint,
                                     napi_value *result);
    // A SharedArrayBuffer of `length` bytes the process cannot address,
    // named by `identity`: every access goes through `ops` with `hint`.
    // The finalizer runs as for create_shared_buffer.
    napi_status create_remote_shared_buffer(
        napi_env env, void *identity, size_t length,
        const remote_memory_ops *ops,
        napi_finalize finalize_cb, void *hint, napi_value *result);
    // The data of a buffer create_shared_buffer made, else null.
    void *shared_buffer_data(napi_env env, napi_value buffer, size_t *length);
}

#endif // NAPI_LIB_SRC_NAPI_EXTENSION_H_
