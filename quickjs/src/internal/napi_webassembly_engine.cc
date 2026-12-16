// What napi's WebAssembly module (lib/src/webassembly) needs from QuickJS,
// and the engine's answers about remote buffers (lib/src/napi_engine_buffer.h).

#include "internal/napi_env.h"
#include "internal/napi_shared_array_buffer.h"
#include "internal/napi_util.h"
#include "internal/napi_value.h"
#include "internal/napi_webassembly_engine.h"
#include "napi_engine_buffer.h"
#include "webassembly/napi_webassembly.h"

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

namespace quickjs::detail
{
    napi_webassembly_writer__::napi_webassembly_writer__(napi_env env) : env_(env) {}

    napi_webassembly_writer__::~napi_webassembly_writer__()
    {
        for (JSValue carrier : carriers_)
            JS_FreeValue(napi_util__::context(env_), carrier);
    }

#if !defined(NAPI_WEBASSEMBLY)
    int napi_webassembly_writer__::flags() { return 0; }
    int napi_webassembly_writer__::write(JSContext *, JSValueConst, JSValue *, void *) { return 0; }
    int napi_webassembly_read_flags(napi_env) { return 0; }
}
#else
    namespace
    {
        JSValue read_host_object(JSContext *ctx, JSValueConst carrier, void *opaque)
        {
            auto env = static_cast<napi_env>(opaque);
            napi_handle_scope scope = nullptr;
            if (napi_open_handle_scope(env, &scope) != napi_ok)
                return JS_ThrowInternalError(ctx, "Cannot read a host object");
            napi_value value = nullptr;
            napi_value object = nullptr;
            JSValue result = JS_EXCEPTION;
            if (napi_util__::wrap_owned(env, JS_DupValue(ctx, carrier), &value) == napi_ok &&
                napi_webassembly::deserialize_object(env, value, &object) == napi_ok)
                result = JS_DupValue(ctx, napi_quickjs_value_inner(env, object));
            napi_close_handle_scope(env, scope);
            if (JS_IsException(result) && !JS_HasException(ctx))
                JS_ThrowTypeError(ctx, "Cannot deserialize a WebAssembly object");
            return result;
        }
    }

    int napi_webassembly_writer__::write(JSContext *ctx, JSValueConst object,
                                         JSValue *carrier, void *opaque)
    {
        auto *writer = static_cast<napi_webassembly_writer__ *>(opaque);
        napi_env env = writer->env_;
        napi_handle_scope scope = nullptr;
        if (napi_open_handle_scope(env, &scope) != napi_ok)
            return 0;
        napi_value value = nullptr;
        napi_value out = nullptr;
        int result = 0;
        if (napi_util__::wrap_owned(env, JS_DupValue(ctx, object), &value) == napi_ok)
            result = napi_webassembly::serialize_object(env, value, &out);
        if (result > 0)
        {
            // One reference for the serializer, which frees it once written,
            // and one this keeps.
            JSValue held = JS_DupValue(ctx, napi_quickjs_value_inner(env, out));
            writer->carriers_.push_back(held);
            *carrier = JS_DupValue(ctx, held);
        }
        napi_close_handle_scope(env, scope);
        return result;
    }

    int napi_webassembly_writer__::flags()
    {
        if (!napi_webassembly::has_serializable_objects(env_))
            return 0;
        JSHostObjectFunctions functions{};
        functions.write = &napi_webassembly_writer__::write;
        functions.read = &read_host_object;
        functions.opaque = this;
        JS_SetHostObjectFunctions(JS_GetRuntime(napi_util__::context(env_)), &functions);
        return JS_WRITE_OBJ_HOST_OBJECT;
    }

    int napi_webassembly_read_flags(napi_env env)
    {
        JSHostObjectFunctions functions{};
        functions.read = &read_host_object;
        functions.opaque = env;
        JS_SetHostObjectFunctions(JS_GetRuntime(napi_util__::context(env)), &functions);
        return JS_READ_OBJ_HOST_OBJECT;
    }
}

namespace napi_webassembly_engine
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
        const napi_webassembly::remote_memory_ops *ops,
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

    bool set_state(napi_env env, void *state, void (*destroy)(void *state))
    {
        return napi_util__::check_env(env) &&
               env->set_webassembly_state(state, destroy);
    }

    void *get_state(napi_env env)
    {
        return napi_util__::check_env(env) ? env->webassembly_state() : nullptr;
    }
}

#endif // defined(NAPI_WEBASSEMBLY)
