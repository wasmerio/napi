#ifndef NAPI_LIB_SRC_NAPI_WEBASSEMBLY_ENGINE_H_
#define NAPI_LIB_SRC_NAPI_WEBASSEMBLY_ENGINE_H_

// What the WebAssembly extension (extensions/webassembly) needs from a
// provider beyond N-API, and what the provider's message serializer needs
// from the extension. Internal: neither side is public API.
//
// A provider whose engine has no WebAssembly (QuickJS) implements these. One
// whose engine has its own (V8) defines them to fail, so the extension links
// with it and napi_webassembly_install leaves the engine's WebAssembly alone.
// The provider never calls the extension directly: the extension hands it
// message_hooks with its state, so a host that does not link the extension
// links the provider alone.

#include <cstddef>
#include <cstdint>

#include "js_native_api.h"

namespace napi_webassembly_engine
{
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

    // For the provider's message serializer, which carries a
    // WebAssembly.Module or a shared WebAssembly.Memory as a `carrier` (a
    // SharedArrayBuffer that the message holds by reference) and turns it
    // back into a new object in the receiving env.
    struct message_hooks
    {
        // Whether the env has made a value serialize_object would carry, so
        // the serializer can skip asking about every object.
        bool (*has_serializable_objects)(napi_env env);
        // Whether serialize_object would carry `value`. No side effects.
        bool (*is_serializable_object)(napi_env env, napi_value value);
        // 1 with `carrier` set, 0 for any other object, -1 with an exception
        // pending.
        int (*serialize_object)(napi_env env, napi_value value, napi_value *carrier);
        napi_status (*deserialize_object)(napi_env env, napi_value carrier,
                                          napi_value *result);
    };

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
        const remote_memory_ops *ops,
        napi_finalize finalize_cb, void *hint, napi_value *result);
    // The data of a buffer create_shared_buffer made, else null.
    void *shared_buffer_data(napi_env env, napi_value buffer, size_t *length);

    // The extension's state in `env`, and the hooks the env's messages use.
    // The env destroys the state with `destroy` as it is released, before it
    // finalizes the values still alive. False if the engine has its own
    // WebAssembly or the env already has a state.
    bool set_state(napi_env env, void *state, void (*destroy)(void *state),
                   const message_hooks *hooks);
    void *get_state(napi_env env);
}

#endif // NAPI_LIB_SRC_NAPI_WEBASSEMBLY_ENGINE_H_
