// Carries napi's WebAssembly objects in a QuickJS message: see
// napi_webassembly_message.h.

#include "internal/napi_webassembly_message.h"

#include "internal/napi_env.h"
#include "internal/napi_util.h"
#include "internal/napi_value.h"
#include "napi_webassembly_engine.h"

#include <cstdint>
#include <unordered_map>
#include <unordered_set>
#include <utility>
#include <vector>

namespace quickjs::detail
{
    namespace
    {
        // A JSValue that this frees.
        class owned_value final
        {
        public:
            owned_value(JSContext *ctx, JSValue value = JS_UNDEFINED) : ctx_(ctx), value_(value) {}
            ~owned_value() { JS_FreeValue(ctx_, value_); }
            owned_value(const owned_value &) = delete;
            owned_value &operator=(const owned_value &) = delete;

            JSValue get() const { return value_; }
            JSValue release()
            {
                JSValue value = value_;
                value_ = JS_UNDEFINED;
                return value;
            }
            void reset(JSValue value)
            {
                JS_FreeValue(ctx_, value_);
                value_ = value;
            }

        private:
            JSContext *ctx_;
            JSValue value_;
        };

        void *identity(JSValueConst object) { return JS_VALUE_GET_PTR(object); }

        enum class shape
        {
            leaf,
            webassembly,
            array,
            object,
            map,
            set,
        };

        // A container of the message, and what it held when wrap() read it.
        struct container
        {
            shape kind = shape::leaf;
            JSValue original = JS_UNDEFINED;
            // Plain objects: the keys of `children`.
            std::vector<JSAtom> keys;
            // Arrays: the elements; plain objects: the values; Maps: each
            // key, then its value; Sets: the elements.
            std::vector<JSValue> children;
        };

        class message_walk final
        {
        public:
            message_walk(napi_env env, const napi_webassembly_engine::message_hooks *hooks)
                : env_(env), ctx_(napi_util__::context(env)), hooks_(hooks) {}
            ~message_walk();
            message_walk(const message_walk &) = delete;
            message_walk &operator=(const message_walk &) = delete;

            // Each returns false with an exception pending.
            bool init();
            bool read(JSValueConst root);
            bool build(JSValueConst root, JSValue *envelope);
            bool restore(JSValue envelope, JSValue *value);

        private:
            bool classify(JSValueConst value, shape *kind);
            bool entries(JSValueConst collection, bool pairs, std::vector<JSValue> *out);
            bool read_children(container *node);
            bool new_copy(shape kind, JSValue *copy);
            bool fill_copy(const container &node, JSValueConst copy);
            bool call_method(JSValueConst object, const char *name, int argc, JSValue *argv);
            JSValue replacement(JSValueConst value) const;
            bool serialize(JSValueConst object, JSValue *carrier);
            bool deserialize(JSValueConst carrier, JSValue *object);

            napi_env env_;
            JSContext *ctx_;
            const napi_webassembly_engine::message_hooks *hooks_;
            JSClassID object_class_ = 0;
            JSValue array_ = JS_UNDEFINED;
            JSValue array_from_ = JS_UNDEFINED;
            JSValue map_ = JS_UNDEFINED;
            JSValue set_ = JS_UNDEFINED;

            std::vector<container> containers_;
            std::unordered_map<void *, size_t> container_index_;
            std::vector<JSValue> webassembly_;
            std::unordered_map<void *, size_t> webassembly_index_;
            // What replaces each object: its copy, or a placeholder (wrap),
            // or the rebuilt object (unwrap). The values are owned here.
            std::unordered_map<void *, JSValue> replacements_;
        };

        message_walk::~message_walk()
        {
            for (container &node : containers_)
            {
                JS_FreeValue(ctx_, node.original);
                for (JSAtom key : node.keys)
                    JS_FreeAtom(ctx_, key);
                for (JSValue child : node.children)
                    JS_FreeValue(ctx_, child);
            }
            for (JSValue object : webassembly_)
                JS_FreeValue(ctx_, object);
            for (auto &entry : replacements_)
                JS_FreeValue(ctx_, entry.second);
            JS_FreeValue(ctx_, array_);
            JS_FreeValue(ctx_, array_from_);
            JS_FreeValue(ctx_, map_);
            JS_FreeValue(ctx_, set_);
        }

        bool message_walk::init()
        {
            JSValue object = JS_NewObject(ctx_);
            if (JS_IsException(object))
                return false;
            object_class_ = JS_GetClassID(object);
            JS_FreeValue(ctx_, object);

            owned_value global(ctx_, JS_GetGlobalObject(ctx_));
            array_ = JS_GetPropertyStr(ctx_, global.get(), "Array");
            if (JS_IsException(array_))
                return false;
            array_from_ = JS_GetPropertyStr(ctx_, array_, "from");
            if (JS_IsException(array_from_))
                return false;
            map_ = JS_GetPropertyStr(ctx_, global.get(), "Map");
            if (JS_IsException(map_))
                return false;
            set_ = JS_GetPropertyStr(ctx_, global.get(), "Set");
            return !JS_IsException(set_);
        }

        bool message_walk::classify(JSValueConst value, shape *kind)
        {
            *kind = shape::leaf;
            if (!JS_IsObject(value))
                return true;
            if (JS_IsArray(value))
            {
                *kind = shape::array;
                return true;
            }
            if (JS_IsMap(value))
            {
                *kind = shape::map;
                return true;
            }
            if (JS_IsSet(value))
            {
                *kind = shape::set;
                return true;
            }
            napi_handle_scope scope = nullptr;
            if (napi_open_handle_scope(env_, &scope) != napi_ok)
            {
                JS_ThrowInternalError(ctx_, "Cannot serialize the message");
                return false;
            }
            napi_value wrapped = nullptr;
            bool webassembly =
                napi_util__::wrap_owned(env_, JS_DupValue(ctx_, value), &wrapped) == napi_ok &&
                hooks_->is_serializable_object(env_, wrapped);
            napi_close_handle_scope(env_, scope);
            if (webassembly)
                *kind = shape::webassembly;
            else if (JS_GetClassID(value) == object_class_)
                *kind = shape::object;
            return true;
        }

        bool message_walk::entries(JSValueConst collection, bool pairs,
                                   std::vector<JSValue> *out)
        {
            owned_value list(ctx_, JS_Call(ctx_, array_from_, array_, 1,
                                           const_cast<JSValue *>(&collection)));
            if (JS_IsException(list.get()))
                return false;
            int64_t length = 0;
            if (JS_GetLength(ctx_, list.get(), &length) < 0)
                return false;
            for (int64_t i = 0; i < length; i++)
            {
                owned_value item(ctx_, JS_GetPropertyUint32(ctx_, list.get(), static_cast<uint32_t>(i)));
                if (JS_IsException(item.get()))
                    return false;
                if (!pairs)
                {
                    out->push_back(item.release());
                    continue;
                }
                for (uint32_t part = 0; part < 2; part++)
                {
                    JSValue value = JS_GetPropertyUint32(ctx_, item.get(), part);
                    if (JS_IsException(value))
                        return false;
                    out->push_back(value);
                }
            }
            return true;
        }

        // Reads what the serializer would: array elements, a plain object's
        // enumerable own data properties (an accessor is an error, as it is
        // for the serializer), a Map's or a Set's entries.
        bool message_walk::read_children(container *node)
        {
            JSValueConst object = node->original;
            switch (node->kind)
            {
            case shape::array:
            {
                int64_t length = 0;
                if (JS_GetLength(ctx_, object, &length) < 0)
                    return false;
                for (int64_t i = 0; i < length; i++)
                {
                    JSValue element = JS_GetPropertyUint32(ctx_, object, static_cast<uint32_t>(i));
                    if (JS_IsException(element))
                        return false;
                    node->children.push_back(element);
                }
                return true;
            }
            case shape::object:
            {
                JSPropertyEnum *properties = nullptr;
                uint32_t count = 0;
                if (JS_GetOwnPropertyNames(ctx_, &properties, &count, object,
                                           JS_GPN_STRING_MASK | JS_GPN_SYMBOL_MASK |
                                               JS_GPN_ENUM_ONLY) < 0)
                    return false;
                bool ok = true;
                for (uint32_t i = 0; ok && i < count; i++)
                {
                    JSPropertyDescriptor descriptor{};
                    int found = JS_GetOwnProperty(ctx_, &descriptor, object, properties[i].atom);
                    if (found < 0)
                    {
                        ok = false;
                        break;
                    }
                    if (found == 0)
                        continue;
                    JS_FreeValue(ctx_, descriptor.getter);
                    JS_FreeValue(ctx_, descriptor.setter);
                    if ((descriptor.flags & JS_PROP_GETSET) != 0)
                    {
                        JS_FreeValue(ctx_, descriptor.value);
                        JS_ThrowTypeError(ctx_, "only value properties are supported");
                        ok = false;
                        break;
                    }
                    node->keys.push_back(JS_DupAtom(ctx_, properties[i].atom));
                    node->children.push_back(descriptor.value);
                }
                JS_FreePropertyEnum(ctx_, properties, count);
                return ok;
            }
            case shape::map:
                return entries(object, true, &node->children);
            case shape::set:
                return entries(object, false, &node->children);
            default:
                return true;
            }
        }

        bool message_walk::read(JSValueConst root)
        {
            std::vector<JSValue> pending;
            pending.push_back(JS_DupValue(ctx_, root));
            bool ok = true;
            while (ok && !pending.empty())
            {
                owned_value value(ctx_, pending.back());
                pending.pop_back();
                if (!JS_IsObject(value.get()))
                    continue;
                void *key = identity(value.get());
                if (container_index_.count(key) != 0 || webassembly_index_.count(key) != 0)
                    continue;
                shape kind = shape::leaf;
                if (!classify(value.get(), &kind))
                {
                    ok = false;
                    break;
                }
                if (kind == shape::leaf)
                    continue;
                if (kind == shape::webassembly)
                {
                    webassembly_index_[key] = webassembly_.size();
                    webassembly_.push_back(value.release());
                    continue;
                }
                container_index_[key] = containers_.size();
                containers_.emplace_back();
                container &node = containers_.back();
                node.kind = kind;
                node.original = value.release();
                if (!read_children(&node))
                {
                    ok = false;
                    break;
                }
                for (JSValue child : node.children)
                    if (JS_IsObject(child))
                        pending.push_back(JS_DupValue(ctx_, child));
            }
            for (JSValue value : pending)
                JS_FreeValue(ctx_, value);
            return ok;
        }

        bool message_walk::serialize(JSValueConst object, JSValue *carrier)
        {
            napi_handle_scope scope = nullptr;
            if (napi_open_handle_scope(env_, &scope) != napi_ok)
            {
                JS_ThrowInternalError(ctx_, "Cannot serialize a WebAssembly object");
                return false;
            }
            napi_value wrapped = nullptr;
            napi_value out = nullptr;
            int result = 0;
            if (napi_util__::wrap_owned(env_, JS_DupValue(ctx_, object), &wrapped) == napi_ok)
                result = hooks_->serialize_object(env_, wrapped, &out);
            if (result > 0)
                *carrier = JS_DupValue(ctx_, napi_quickjs_value_inner(env_, out));
            napi_close_handle_scope(env_, scope);
            if (result <= 0 && !JS_HasException(ctx_))
                JS_ThrowTypeError(ctx_, "Cannot serialize a WebAssembly object");
            return result > 0;
        }

        bool message_walk::deserialize(JSValueConst carrier, JSValue *object)
        {
            napi_handle_scope scope = nullptr;
            if (napi_open_handle_scope(env_, &scope) != napi_ok)
            {
                JS_ThrowInternalError(ctx_, "Cannot deserialize a WebAssembly object");
                return false;
            }
            napi_value wrapped = nullptr;
            napi_value out = nullptr;
            bool ok = napi_util__::wrap_owned(env_, JS_DupValue(ctx_, carrier), &wrapped) == napi_ok &&
                      hooks_->deserialize_object(env_, wrapped, &out) == napi_ok;
            if (ok)
                *object = JS_DupValue(ctx_, napi_quickjs_value_inner(env_, out));
            napi_close_handle_scope(env_, scope);
            if (!ok && !JS_HasException(ctx_))
                JS_ThrowTypeError(ctx_, "Cannot deserialize a WebAssembly object");
            return ok;
        }

        JSValue message_walk::replacement(JSValueConst value) const
        {
            if (JS_IsObject(value))
            {
                auto found = replacements_.find(identity(value));
                if (found != replacements_.end())
                    return JS_DupValue(ctx_, found->second);
            }
            return JS_DupValue(ctx_, value);
        }

        bool message_walk::new_copy(shape kind, JSValue *copy)
        {
            switch (kind)
            {
            case shape::array:
                *copy = JS_NewArray(ctx_);
                break;
            case shape::map:
                *copy = JS_CallConstructor(ctx_, map_, 0, nullptr);
                break;
            case shape::set:
                *copy = JS_CallConstructor(ctx_, set_, 0, nullptr);
                break;
            default:
                *copy = JS_NewObject(ctx_);
                break;
            }
            return !JS_IsException(*copy);
        }

        // Calls object[name](...argv) and frees argv.
        bool message_walk::call_method(JSValueConst object, const char *name, int argc,
                                       JSValue *argv)
        {
            owned_value method(ctx_, JS_GetPropertyStr(ctx_, object, name));
            JSValue result = JS_IsException(method.get())
                                 ? JS_EXCEPTION
                                 : JS_Call(ctx_, method.get(), object, argc, argv);
            for (int i = 0; i < argc; i++)
                JS_FreeValue(ctx_, argv[i]);
            if (JS_IsException(result))
                return false;
            JS_FreeValue(ctx_, result);
            return true;
        }

        bool message_walk::fill_copy(const container &node, JSValueConst copy)
        {
            const std::vector<JSValue> &children = node.children;
            switch (node.kind)
            {
            case shape::array:
                for (size_t i = 0; i < children.size(); i++)
                    if (JS_DefinePropertyValueUint32(ctx_, copy, static_cast<uint32_t>(i),
                                                     replacement(children[i]),
                                                     JS_PROP_C_W_E) < 0)
                        return false;
                return true;
            case shape::object:
                for (size_t i = 0; i < children.size(); i++)
                    if (JS_DefinePropertyValue(ctx_, copy, node.keys[i],
                                               replacement(children[i]),
                                               JS_PROP_C_W_E) < 0)
                        return false;
                return true;
            case shape::map:
                for (size_t i = 0; i + 1 < children.size(); i += 2)
                {
                    JSValue argv[2] = {replacement(children[i]), replacement(children[i + 1])};
                    if (!call_method(copy, "set", 2, argv))
                        return false;
                }
                return true;
            case shape::set:
                for (JSValue child : children)
                {
                    JSValue argv[1] = {replacement(child)};
                    if (!call_method(copy, "add", 1, argv))
                        return false;
                }
                return true;
            default:
                return true;
            }
        }

        bool message_walk::build(JSValueConst root, JSValue *envelope)
        {
            *envelope = JS_UNDEFINED;
            if (webassembly_.empty())
                return true;

            owned_value placeholders(ctx_, JS_NewArray(ctx_));
            owned_value carriers(ctx_, JS_NewArray(ctx_));
            if (JS_IsException(placeholders.get()) || JS_IsException(carriers.get()))
                return false;
            for (size_t i = 0; i < webassembly_.size(); i++)
            {
                JSValue placeholder = JS_NewObject(ctx_);
                if (JS_IsException(placeholder))
                    return false;
                replacements_[identity(webassembly_[i])] = placeholder;
                JSValue carrier = JS_UNDEFINED;
                if (JS_DefinePropertyValueUint32(ctx_, placeholders.get(), static_cast<uint32_t>(i),
                                                 JS_DupValue(ctx_, placeholder),
                                                 JS_PROP_C_W_E) < 0 ||
                    !serialize(webassembly_[i], &carrier) ||
                    JS_DefinePropertyValueUint32(ctx_, carriers.get(), static_cast<uint32_t>(i),
                                                 carrier, JS_PROP_C_W_E) < 0)
                    return false;
            }
            // Every copy first, so a cycle finds its copy when it is filled.
            for (const container &node : containers_)
            {
                JSValue copy = JS_UNDEFINED;
                if (!new_copy(node.kind, &copy))
                    return false;
                replacements_[identity(node.original)] = copy;
            }
            for (const container &node : containers_)
                if (!fill_copy(node, replacements_[identity(node.original)]))
                    return false;

            owned_value result(ctx_, JS_NewArray(ctx_));
            if (JS_IsException(result.get()) ||
                JS_DefinePropertyValueUint32(ctx_, result.get(), 0, replacement(root),
                                             JS_PROP_C_W_E) < 0 ||
                JS_DefinePropertyValueUint32(ctx_, result.get(), 1, placeholders.release(),
                                             JS_PROP_C_W_E) < 0 ||
                JS_DefinePropertyValueUint32(ctx_, result.get(), 2, carriers.release(),
                                             JS_PROP_C_W_E) < 0)
                return false;
            *envelope = result.release();
            return true;
        }

        bool message_walk::restore(JSValue envelope_value, JSValue *value)
        {
            owned_value envelope(ctx_, envelope_value);
            owned_value message(ctx_, JS_GetPropertyUint32(ctx_, envelope.get(), 0));
            owned_value placeholders(ctx_, JS_GetPropertyUint32(ctx_, envelope.get(), 1));
            owned_value carriers(ctx_, JS_GetPropertyUint32(ctx_, envelope.get(), 2));
            if (JS_IsException(message.get()) || JS_IsException(placeholders.get()) ||
                JS_IsException(carriers.get()))
                return false;
            int64_t count = 0;
            if (JS_GetLength(ctx_, placeholders.get(), &count) < 0)
                return false;
            for (int64_t i = 0; i < count; i++)
            {
                // The placeholders array keeps each placeholder, and so its
                // identity, alive.
                owned_value placeholder(ctx_, JS_GetPropertyUint32(ctx_, placeholders.get(), static_cast<uint32_t>(i)));
                owned_value carrier(ctx_, JS_GetPropertyUint32(ctx_, carriers.get(), static_cast<uint32_t>(i)));
                if (JS_IsException(placeholder.get()) || JS_IsException(carrier.get()))
                    return false;
                if (!JS_IsObject(placeholder.get()))
                {
                    JS_ThrowTypeError(ctx_, "Invalid WebAssembly message");
                    return false;
                }
                JSValue object = JS_UNDEFINED;
                if (!deserialize(carrier.get(), &object))
                    return false;
                JSValue &slot = replacements_[identity(placeholder.get())];
                JS_FreeValue(ctx_, slot);
                slot = object;
            }

            auto is_placeholder = [this](JSValueConst candidate) {
                return JS_IsObject(candidate) && replacements_.count(identity(candidate)) != 0;
            };
            if (is_placeholder(message.get()))
            {
                *value = replacement(message.get());
                return true;
            }

            // The read message is new, so it is changed in place.
            std::unordered_set<void *> visited;
            std::vector<JSValue> pending;
            pending.push_back(JS_DupValue(ctx_, message.get()));
            bool ok = true;
            while (ok && !pending.empty())
            {
                owned_value current(ctx_, pending.back());
                pending.pop_back();
                JSValueConst object = current.get();
                if (!JS_IsObject(object) || !visited.insert(identity(object)).second)
                    continue;
                container node;
                node.original = JS_DupValue(ctx_, object);
                if (JS_IsArray(object))
                    node.kind = shape::array;
                else if (JS_IsMap(object))
                    node.kind = shape::map;
                else if (JS_IsSet(object))
                    node.kind = shape::set;
                else if (JS_GetClassID(object) == object_class_)
                    node.kind = shape::object;
                containers_.push_back(node);
                container &read_node = containers_.back();
                if (read_node.kind == shape::leaf)
                    continue;
                if (!read_children(&read_node))
                {
                    ok = false;
                    break;
                }
                bool changed = false;
                for (size_t i = 0; ok && i < read_node.children.size(); i++)
                {
                    JSValueConst child = read_node.children[i];
                    if (!is_placeholder(child))
                    {
                        if (JS_IsObject(child))
                            pending.push_back(JS_DupValue(ctx_, child));
                        continue;
                    }
                    changed = true;
                    if (read_node.kind == shape::array)
                        ok = JS_DefinePropertyValueUint32(ctx_, object, static_cast<uint32_t>(i),
                                                          replacement(child), JS_PROP_C_W_E) >= 0;
                    else if (read_node.kind == shape::object)
                        ok = JS_DefinePropertyValue(ctx_, object, read_node.keys[i],
                                                    replacement(child), JS_PROP_C_W_E) >= 0;
                }
                // A Map's or a Set's order is its insertion order: refill it.
                if (ok && changed &&
                    (read_node.kind == shape::map || read_node.kind == shape::set))
                    ok = call_method(object, "clear", 0, nullptr) &&
                         fill_copy(read_node, object);
            }
            for (JSValue rest : pending)
                JS_FreeValue(ctx_, rest);
            if (!ok)
                return false;
            *value = message.release();
            return true;
        }
    }

    napi_status napi_webassembly_message__::wrap(napi_env env, JSValueConst value,
                                                 JSValue *envelope)
    {
        *envelope = JS_UNDEFINED;
        const napi_webassembly_engine::message_hooks *hooks = env->webassembly_message_hooks();
        if (!JS_IsObject(value) || hooks == nullptr || !hooks->has_serializable_objects(env))
            return napi_ok;
        message_walk walk(env, hooks);
        if (!walk.init() || !walk.read(value) || !walk.build(value, envelope))
            return napi_pending_exception;
        return napi_ok;
    }

    napi_status napi_webassembly_message__::unwrap(napi_env env, JSValue envelope,
                                                   JSValue *value)
    {
        *value = JS_UNDEFINED;
        const napi_webassembly_engine::message_hooks *hooks = env->webassembly_message_hooks();
        if (hooks == nullptr)
        {
            JS_FreeValue(napi_util__::context(env), envelope);
            JS_ThrowTypeError(napi_util__::context(env),
                              "The message holds a WebAssembly object, but this "
                              "environment has no WebAssembly");
            return napi_pending_exception;
        }
        message_walk walk(env, hooks);
        if (!walk.init())
        {
            JS_FreeValue(napi_util__::context(env), envelope);
            return napi_pending_exception;
        }
        return walk.restore(envelope, value) ? napi_ok : napi_pending_exception;
    }
}
