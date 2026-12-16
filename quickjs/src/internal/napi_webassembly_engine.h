#ifndef NAPI_QUICKJS_INTERNAL_NAPI_WEBASSEMBLY_ENGINE_H_
#define NAPI_QUICKJS_INTERNAL_NAPI_WEBASSEMBLY_ENGINE_H_

#include <quickjs.h>

#include <vector>

#include "js_native_api.h"

namespace quickjs::detail
{
    // Lets one JS_WriteObject2 of a message of `env` carry napi's
    // WebAssembly objects (a Module, a shared Memory). Each is written as a
    // SharedArrayBuffer carrier, which this holds until it goes: by then the
    // message must hold the carriers' buffers (sab_dup), or they are freed.
    class napi_webassembly_writer__ final
    {
    public:
        explicit napi_webassembly_writer__(napi_env env);
        ~napi_webassembly_writer__();
        napi_webassembly_writer__(const napi_webassembly_writer__ &) = delete;
        napi_webassembly_writer__ &operator=(const napi_webassembly_writer__ &) = delete;

        // The flags for the write, with the serializer's host object
        // functions set for it; 0 when the build has no WebAssembly or the
        // env made no such object.
        int flags();

    private:
        static int write(JSContext *ctx, JSValueConst object, JSValue *carrier, void *opaque);

        napi_env env_;
        std::vector<JSValue> carriers_;
    };

    // The flags that let JS_ReadObject2 turn the carriers back into objects
    // of `env`, with the host object functions set for it.
    int napi_webassembly_read_flags(napi_env env);
}

#endif // NAPI_QUICKJS_INTERNAL_NAPI_WEBASSEMBLY_ENGINE_H_
