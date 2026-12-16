#include "internal/napi_extension_message.h"

#include "internal/napi_env.h"
#include "internal/napi_util.h"
#include "internal/napi_value.h"

#include <new>
#include <unordered_map>

namespace quickjs::detail
{
    namespace
    {
        using messages = napi_extension_message__;
        using decoder_list = messages::decoder_list;

        // Capture the engine's collection operations once. JS_PreviewEntries
        // reads the underlying records without looking up an iterator.
        bool capture(JSContext *ctx, JSValueConst global, const char *name,
                     const char *method, messages::collection &ops)
        {
            ops.constructor = JS_GetPropertyStr(ctx, global, name);
            if (!JS_IsConstructor(ctx, ops.constructor))
                return false;
            JSValue proto = JS_GetPropertyStr(ctx, ops.constructor, "prototype");
            if (JS_IsException(proto))
                return false;
            ops.insert = JS_GetPropertyStr(ctx, proto, method);
            JS_FreeValue(ctx, proto);
            return JS_IsFunction(ctx, ops.insert);
        }

        struct properties
        {
            JSContext *ctx;
            JSPropertyEnum *keys = nullptr;
            uint32_t count = 0;
            ~properties() { JS_FreePropertyEnum(ctx, keys, count); }
        };

        // All handles live in the scope of one transform. In particular, a
        // getter can remove a source object without invalidating its identity.
        class graph
        {
            struct node
            {
                napi_value source;
                napi_value target;
            };

            napi_env env;
            JSContext *ctx;
            const messages &ops;
            decoder_list *writing;
            const size_t hook_count;
            napi_value envelope = nullptr;
            std::unordered_map<void *, napi_value> seen;
            std::vector<node> work;

            JSValueConst raw(napi_value value) const
            {
                return napi_quickjs_value_inner(env, value);
            }

            napi_status failure() const
            {
                return napi_util__::return_pending_if_caught(env, ctx, "Failed to clone message");
            }

            napi_status own(JSValue value, napi_value *result)
            {
                return JS_IsException(value) ? failure() : napi_util__::wrap_owned(env, value, result);
            }

            // Define own data properties even for "__proto__" and indices
            // with setters on Array.prototype.
            napi_status put(napi_value array, uint32_t index, napi_value value)
            {
                return JS_DefinePropertyValueUint32(ctx, raw(array), index,
                    JS_DupValue(ctx, raw(value)), JS_PROP_C_W_E) < 0 ? failure() : napi_ok;
            }

            // A tagged message is [root, placeholder, carrier, ...]. QuickJS
            // preserves references to each placeholder, and the decoder keys
            // stay outside the JS graph, in the in-process payload.
            napi_status share(napi_value source, napi_value *target)
            {
                // Getters and callbacks can register more hooks. Copy the
                // current entry and only consider the original registrations.
                for (size_t i = 0; i < hook_count; ++i)
                {
                    const auto entry = env->extensions()[i];
                    if (!entry.key->serialize)
                        continue;
                    napi_value carrier = nullptr;
                    napi_status status = entry.key->serialize(env, entry.state, source, &carrier);
                    if (status != napi_ok)
                        return status;
                    if (!carrier)
                        continue;
                    if (!envelope && (status = napi_create_array(env, &envelope)) != napi_ok)
                        return status;
                    if (writing->size() >= UINT32_MAX / 2)
                        return napi_generic_failure;
                    const auto index = static_cast<uint32_t>(1 + 2 * writing->size());
                    if ((status = napi_create_object(env, target)) != napi_ok ||
                        (status = put(envelope, index, *target)) != napi_ok ||
                        (status = put(envelope, index + 1, carrier)) != napi_ok)
                        return status;
                    writing->push_back(entry.key);
                    break;
                }
                return napi_ok;
            }

            napi_status first_visit(napi_value source, napi_value *target)
            {
                *target = source;
                const auto value = raw(source);
                void *id = JS_VALUE_GET_PTR(value);
                napi_status status;
                if (JS_IsArray(value))
                    status = own(JS_NewArray(ctx), target);
                else if (JS_IsMap(value) || JS_IsSet(value))
                {
                    const auto &collection = JS_IsMap(value) ? ops.map : ops.set;
                    status = own(JS_CallConstructor(ops.scratch, collection.constructor, 0, nullptr), target);
                    if (status == napi_ok && !writing)
                    {
                        // Expose the receiving realm's prototype on the result.
                        JSValue proto = JS_GetClassProto(ctx, JS_GetClassID(value));
                        int ok = JS_SetPrototype(ctx, raw(*target), proto);
                        JS_FreeValue(ctx, proto);
                        if (ok < 0)
                            return failure();
                    }
                }
                else if (JS_GetClassID(value) == ops.object_class)
                {
                    void *native = nullptr;
                    if (writing && napi_unwrap(env, source, &native) == napi_ok)
                    {
                        status = share(source, target);
                        if (status != napi_ok)
                            return status;
                        if (*target != source)
                        {
                            seen.emplace(id, *target);
                            return napi_ok;
                        }
                    }
                    status = own(JS_NewObject(ctx), target);
                }
                else
                    return napi_ok; // QuickJS handles buffers, dates and other leaves.
                if (status != napi_ok)
                    return status;
                seen.emplace(id, *target);
                work.push_back({source, *target});
                return napi_ok;
            }

            // Consumes the property and returns an owned value. Only distinct
            // objects need a handle. Large arrays of scalars need none per item.
            napi_status property(JSValue value, JSValue *out)
            {
                if (JS_IsException(value))
                    return failure();
                if (!JS_IsObject(value))
                {
                    *out = value;
                    return napi_ok;
                }
                auto found = seen.find(JS_VALUE_GET_PTR(value));
                if (found != seen.end())
                {
                    JS_FreeValue(ctx, value);
                    *out = JS_DupValue(ctx, raw(found->second));
                    return napi_ok;
                }
                napi_value source = nullptr, target = nullptr;
                napi_status status = own(value, &source);
                if (status == napi_ok)
                    status = first_visit(source, &target);
                if (status == napi_ok)
                    *out = JS_DupValue(ctx, raw(target));
                return status;
            }

            napi_status array(node pair)
            {
                uint32_t length = 0;
                napi_status status = napi_get_array_length(env, pair.source, &length);
                if (status != napi_ok)
                    return status;
                const auto source = raw(pair.source), target = raw(pair.target);
                for (uint32_t i = 0; i < length; ++i)
                {
                    if (env->termination_requested())
                        return napi_util__::fail_if_terminating(env, ctx);
                    JSValue copy;
                    status = property(JS_GetPropertyUint32(ctx, source, i), &copy);
                    if (status != napi_ok)
                        return status;
                    if (JS_DefinePropertyValueUint32(ctx, target, i, copy, JS_PROP_C_W_E) < 0)
                        return failure();
                }
                return napi_ok;
            }

            napi_status collection(node pair)
            {
                bool map = false;
                napi_value entries = nullptr;
                // QuickJS populates the preview with ordinary assignments.
                // Keep those away from setters on the caller's Array.prototype.
                napi_status status = own(JS_PreviewEntries(ops.scratch, raw(pair.source), &map), &entries);
                if (status != napi_ok)
                    return status;
                uint32_t length = 0;
                status = napi_get_array_length(env, entries, &length);
                if (status != napi_ok)
                    return status;
                const auto &methods = map ? ops.map : ops.set;
                const auto source = raw(entries), target = raw(pair.target);
                for (uint32_t i = 0; i < length; ++i)
                {
                    JSValue args[] = {JS_UNDEFINED, JS_UNDEFINED};
                    status = property(JS_GetPropertyUint32(ctx, source, i), &args[0]);
                    if (status != napi_ok)
                        return status;
                    if (map)
                    {
                        status = property(JS_GetPropertyUint32(ctx, source, ++i), &args[1]);
                        if (status != napi_ok)
                        {
                            JS_FreeValue(ctx, args[0]);
                            return status;
                        }
                    }
                    JSValue result = JS_Call(ops.scratch, methods.insert, target, map ? 2 : 1, args);
                    JS_FreeValue(ctx, args[0]);
                    JS_FreeValue(ctx, args[1]);
                    if (JS_IsException(result))
                        return failure();
                    JS_FreeValue(ctx, result);
                }
                env->delete_value_from_current_scope(entries);
                return napi_ok;
            }

            napi_status object(node pair)
            {
                properties props{ctx};
                const auto source = raw(pair.source);
                if (JS_GetOwnPropertyNames(ctx, &props.keys, &props.count, source,
                                           JS_GPN_STRING_MASK | JS_GPN_ENUM_ONLY) < 0)
                    return failure();
                for (uint32_t i = 0; i < props.count; ++i)
                {
                    // A previous getter may have deleted or hidden this key.
                    JSAtom key = props.keys[i].atom;
                    int flags = 0;
                    int present = JS_GetOwnPropertyFlags(ctx, &flags, source, key);
                    if (present < 0)
                        return failure();
                    if (!present || !(flags & JS_PROP_ENUMERABLE))
                        continue;
                    if (env->termination_requested())
                        return napi_util__::fail_if_terminating(env, ctx);
                    JSValue copy;
                    napi_status status = property(JS_GetProperty(ctx, source, key), &copy);
                    if (status != napi_ok)
                        return status;
                    if (JS_DefinePropertyValue(ctx, raw(pair.target), key, copy, JS_PROP_C_W_E) < 0)
                        return failure();
                }
                return napi_ok;
            }

        public:
            graph(napi_env env, const messages &ops, decoder_list *writing)
                : env(env), ctx(napi_util__::context(env)), ops(ops), writing(writing),
                  hook_count(env->extensions().size()) {}

            napi_status restore(napi_value input, const decoder_list &decoders, napi_value *root)
            {
                uint32_t index = 1;
                for (const auto *key : decoders)
                {
                    void *state = env->extension_state(key);
                    if (!state)
                    {
                        napi_status status = napi_throw_type_error(env, nullptr, "Missing message extension");
                        return status == napi_ok ? napi_pending_exception : status;
                    }
                    napi_value placeholder = nullptr, carrier = nullptr, result = nullptr;
                    napi_status status = napi_get_element(env, input, index++, &placeholder);
                    if (status != napi_ok ||
                        (status = napi_get_element(env, input, index++, &carrier)) != napi_ok ||
                        (status = key->deserialize(env, state, carrier, &result)) != napi_ok)
                        return status;
                    if (!result || !JS_IsObject(raw(placeholder)))
                        return napi_generic_failure;
                    seen.emplace(JS_VALUE_GET_PTR(raw(placeholder)), result);
                }
                return napi_get_element(env, input, 0, root);
            }

            napi_status transform(napi_value root, napi_value *output)
            {
                JSValue copy;
                napi_status status = property(JS_DupValue(ctx, raw(root)), &copy);
                if (status != napi_ok)
                    return status;
                status = own(copy, output);
                if (status != napi_ok)
                    return status;
                // Iterative so aliases, cycles and deep graphs need no recursion.
                for (size_t i = 0; i < work.size(); ++i)
                {
                    const node pair = work[i];
                    const auto source = raw(pair.source);
                    if (JS_IsArray(source))
                        status = array(pair);
                    else if (JS_GetClassID(source) == ops.object_class)
                        status = object(pair);
                    else
                        status = collection(pair);
                    if (status != napi_ok)
                        return status;
                }
                if (envelope)
                {
                    status = put(envelope, 0, *output);
                    *output = envelope;
                }
                return status;
            }
        };

        napi_status transform(napi_env env, const messages &ops, napi_value input,
                              decoder_list *writing, const decoder_list *reading,
                              napi_value *output)
        {
            napi_escapable_handle_scope scope = nullptr;
            napi_status status = napi_open_escapable_handle_scope(env, &scope);
            if (status != napi_ok)
                return status;
            try
            {
                graph copy(env, ops, writing);
                napi_value root = input, result = nullptr;
                if (reading)
                    status = copy.restore(input, *reading, &root);
                if (status == napi_ok)
                    status = copy.transform(root, &result);
                if (status == napi_ok)
                    status = napi_escape_handle(env, scope, result, output);
            }
            catch (const std::bad_alloc &)
            {
                status = napi_generic_failure;
            }
            napi_close_escapable_handle_scope(env, scope);
            return status;
        }
    }

    bool napi_extension_message__::initialize(JSContext *ctx)
    {
        if (enabled())
            return true;
        scratch = JS_NewContextRaw(JS_GetRuntime(ctx));
        if (!scratch)
            return false;
        JSValue global = JS_GetGlobalObject(scratch);
        object_class = JS_GetClassID(global);
        bool ok = JS_AddIntrinsicMapSet(scratch) == 0 &&
                  capture(scratch, global, "Map", "set", map) &&
                  capture(scratch, global, "Set", "add", set);
        JS_FreeValue(scratch, global);
        if (!ok)
            teardown(ctx);
        return ok;
    }

    void napi_extension_message__::teardown(JSContext *ctx)
    {
        for (collection *ops : {&map, &set})
        {
            JS_FreeValue(ctx, ops->constructor);
            JS_FreeValue(ctx, ops->insert);
        }
        if (scratch)
            JS_FreeContext(scratch);
        *this = {};
    }

    napi_status napi_extension_message__::encode(napi_env env, napi_value input,
                                                 decoder_list &decoders, napi_value *output) const
    {
        return transform(env, *this, input, &decoders, nullptr, output);
    }

    napi_status napi_extension_message__::decode(napi_env env, napi_value input,
                                                 const decoder_list &decoders, napi_value *output) const
    {
        return transform(env, *this, input, nullptr, &decoders, output);
    }
}
