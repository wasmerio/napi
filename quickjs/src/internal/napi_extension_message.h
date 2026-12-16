#ifndef NAPI_QUICKJS_INTERNAL_NAPI_EXTENSION_MESSAGE_H_
#define NAPI_QUICKJS_INTERNAL_NAPI_EXTENSION_MESSAGE_H_

#include "napi_extension.h"

#include <quickjs.h>
#include <vector>

namespace quickjs::detail
{
    // JS_WriteObject2 has no host-object callback. Keep its workaround
    // private to QuickJS and only enable it for registered serializers.
    struct napi_extension_message__
    {
        using decoder_list = std::vector<const napi_extension::descriptor *>;

        bool initialize(JSContext *ctx);
        void teardown(JSContext *ctx);
        bool enabled() const { return object_class != 0; }

        napi_status encode(napi_env env, napi_value input, decoder_list &decoders,
                           napi_value *output) const;
        napi_status decode(napi_env env, napi_value input, const decoder_list &decoders,
                           napi_value *output) const;

        // A private realm for QuickJS's temporary entry arrays and native
        // Map/Set operations. No application code runs in it.
        JSContext *scratch = nullptr;
        struct collection
        {
            JSValue constructor = JS_UNDEFINED;
            JSValue insert = JS_UNDEFINED;
        };
        collection map, set;
        JSClassID object_class = 0;
    };
}

#endif // NAPI_QUICKJS_INTERNAL_NAPI_EXTENSION_MESSAGE_H_
