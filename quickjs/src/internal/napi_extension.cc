// QuickJS implementation of the internal extension and buffer services.

#include "internal/napi_env.h"
#include "internal/napi_shared_array_buffer.h"
#include "internal/napi_util.h"
#include "internal/napi_value.h"
#include "napi_engine_buffer.h"
#include "napi_extension.h"

#include <quickjs.h>

bool napi_engine_buffer_is_remote(napi_env env, napi_value buffer)
{
    return napi_util__::check_env(env) && buffer != nullptr &&
           JS_IsHostArrayBuffer(napi_util__::context(env),
                                napi_quickjs_value_inner(env, buffer));
}

bool napi_engine_buffer_read(napi_env env, napi_value buffer, size_t offset,
                             void *destination, size_t length)
{
    return napi_engine_buffer_is_remote(env, buffer) &&
           JS_HostReadArrayBuffer(napi_util__::context(env),
                                  napi_quickjs_value_inner(env, buffer), offset,
                                  destination, length) == 0;
}

bool napi_engine_buffer_write(napi_env env, napi_value buffer, size_t offset,
                              const void *source, size_t length)
{
    return napi_engine_buffer_is_remote(env, buffer) &&
           JS_HostWriteArrayBuffer(napi_util__::context(env),
                                   napi_quickjs_value_inner(env, buffer), offset,
                                   source, length) == 0;
}

namespace napi_extension
{
    using quickjs::detail::napi_shared_array_buffer__;

    namespace
    {
        // A SharedArrayBuffer over registered storage. Registration keeps
        // the finalizer; when making the buffer fails, the finalizer runs.
        napi_status new_registered_buffer(napi_env env, void *data, size_t length,
                                          napi_finalize finalize_cb, void *hint,
                                          napi_value *result)
        {
            JSValue sab = JS_NewArrayBuffer(napi_util__::context(env),
                                            static_cast<uint8_t *>(data), length,
                                            0, nullptr, nullptr, true);
            if (JS_IsException(sab))
            {
                napi_shared_array_buffer__::unregister_external(env, data,
                                                               finalize_cb, hint);
                return napi_util__::return_pending_if_caught(
                    env, "Failed to create SharedArrayBuffer");
            }
            return napi_util__::wrap_owned(env, sab, result);
        }
    }

    napi_status create_shared_buffer(napi_env env, void *data, size_t length,
                                     napi_finalize finalize_cb, void *hint,
                                     napi_value *result)
    {
        if (!napi_util__::check_env(env) || data == nullptr || result == nullptr ||
            !napi_shared_array_buffer__::register_external(env, data, finalize_cb,
                                                           hint))
        {
            if (finalize_cb != nullptr)
                finalize_cb(env, data, hint);
            return napi_invalid_arg;
        }
        return new_registered_buffer(env, data, length, finalize_cb, hint, result);
    }

    napi_status create_remote_shared_buffer(
        napi_env env, void *identity, size_t length,
        const remote_memory_ops *ops,
        napi_finalize finalize_cb, void *hint, napi_value *result)
    {
        if (!napi_util__::check_env(env) || identity == nullptr ||
            result == nullptr ||
            !napi_shared_array_buffer__::register_remote(env, identity, ops,
                                                         finalize_cb, hint))
        {
            if (finalize_cb != nullptr)
                finalize_cb(env, identity, hint);
            return napi_invalid_arg;
        }
        return new_registered_buffer(env, identity, length, finalize_cb, hint,
                                     result);
    }

    void *shared_buffer_data(napi_env env, napi_value buffer, size_t *length)
    {
        if (!napi_util__::check_env(env) || buffer == nullptr || length == nullptr)
            return nullptr;
        JSValueConst value = napi_quickjs_value_inner(env, buffer);
        size_t size = 0;
        void *data = JS_GetArrayBuffer(napi_util__::context(env), &size, value);
        if (data == nullptr)
        {
            JS_FreeValue(napi_util__::context(env),
                         JS_GetException(napi_util__::context(env)));
            return nullptr;
        }
        if (!napi_shared_array_buffer__::is_external(data) ||
            napi_shared_array_buffer__::is_host(nullptr, data))
            return nullptr;
        *length = size;
        return data;
    }

    bool set_state(napi_env env, const descriptor *key, void *state)
    {
        return napi_util__::check_env(env) && env->register_extension(key, state);
    }

    void *get_state(napi_env env, const descriptor *key)
    {
        return napi_util__::check_env(env) ? env->extension_state(key) : nullptr;
    }

    container classify(napi_env env, napi_value value)
    {
        JSValueConst v = napi_quickjs_value_inner(env, value);
        if (JS_IsArray(v)) return container::array;
        if (JS_IsMap(v)) return container::map;
        if (JS_IsSet(v)) return container::set;
        if (JS_IsObject(v) && JS_GetClassID(v) == env->plain_object_class())
            return container::object;
        return container::leaf;
    }
}
