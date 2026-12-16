#ifndef NAPI_LIB_SRC_WEBASSEMBLY_NAPI_WEBASSEMBLY_H_
#define NAPI_LIB_SRC_WEBASSEMBLY_NAPI_WEBASSEMBLY_H_

// WebAssembly for an engine that has none (QuickJS): the WebAssembly JS API
// over a Wasm C API (wasm.h, with Wasmer's shared memory extensions). It is
// written against N-API, so any engine can build it, with NAPI_WEBASSEMBLY;
// an engine with its own WebAssembly (V8) does not. Nothing here is public:
// embedders see a global WebAssembly as they do with V8.
//
// The module needs a few things N-API cannot express. The engine that builds
// it defines the functions of napi_webassembly_engine below.

#include <cstddef>
#include <cstdint>

#include "js_native_api.h"

namespace napi_webassembly
{
    // Defines globalThis.WebAssembly in `env`, which the engine calls as it
    // makes the env. False, with nothing pending, if the env cannot have it.
    bool install(napi_env env);

    // Whether `env` has made a value serialize_object would carry, so an
    // engine's serializer can skip asking about every object.
    bool has_serializable_objects(napi_env env);

    // Whether serialize_object would carry `value`: a WebAssembly.Module or
    // a shared WebAssembly.Memory. Has no side effects.
    bool is_serializable_object(napi_env env, napi_value value);

    // For an engine's message serializer, which carries a WebAssembly.Module
    // or a shared WebAssembly.Memory as the engine-specific `carrier`
    // (a SharedArrayBuffer that the message holds by reference) and turns
    // it back into a new object in the receiving env. serialize_object returns
    // 1 and sets `carrier`, 0 for any other object, -1 with an exception
    // pending.
    int serialize_object(napi_env env, napi_value value, napi_value *carrier);
    napi_status deserialize_object(napi_env env, napi_value carrier,
                                   napi_value *result);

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
}

// Defined by the engine.
namespace napi_webassembly_engine
{
    // A SharedArrayBuffer over `data`, which outlives it: `finalize_cb(env,
    // data, hint)` runs once no SharedArrayBuffer over `data`, in any env or
    // message, is left. It also runs if this fails.
    napi_status create_shared_buffer(napi_env env, void *data, size_t length,
                                     napi_finalize finalize_cb, void *hint,
                                     napi_value *result);
    // A SharedArrayBuffer of `length` bytes the process cannot address,
    // named by `identity`: every access goes through `ops` with `hint`.
    // `finalize_cb(env, identity, hint)` runs as for create_shared_buffer.
    napi_status create_remote_shared_buffer(
        napi_env env, void *identity, size_t length,
        const napi_webassembly::remote_memory_ops *ops,
        napi_finalize finalize_cb, void *hint, napi_value *result);
    // The data of a buffer create_shared_buffer made, else null.
    void *shared_buffer_data(napi_env env, napi_value buffer, size_t *length);

    // The module's state in `env`. The env destroys it with `destroy` as it
    // is released, before it finalizes the values still alive.
    bool set_state(napi_env env, void *state, void (*destroy)(void *state));
    void *get_state(napi_env env);
}

#endif // NAPI_LIB_SRC_WEBASSEMBLY_NAPI_WEBASSEMBLY_H_
