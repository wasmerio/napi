#ifndef NAPI_QUICKJS_INTERNAL_NAPI_WEBASSEMBLY_MESSAGE_H_
#define NAPI_QUICKJS_INTERNAL_NAPI_WEBASSEMBLY_MESSAGE_H_

#include <quickjs.h>

#include "js_native_api.h"

namespace quickjs::detail
{
    // Carries napi's WebAssembly objects (a WebAssembly.Module, a shared
    // WebAssembly.Memory) in a message, which QuickJS's serializer cannot
    // do itself: V8's ValueSerializer asks its delegate about such objects,
    // and this does the same before and after the serializer runs.
    //
    // wrap() copies the arrays, plain objects, Maps and Sets of a message
    // that reaches such an object, with each one replaced by a placeholder,
    // and returns the envelope to write in the message's place:
    // [copy, placeholders, carriers]. The carriers are SharedArrayBuffers
    // that hold the Wasm engine's shared handles. With JS_WRITE_OBJ_REFERENCE
    // the placeholders keep their identity, so unwrap() finds each one in
    // the read copy and puts the rebuilt object in its place.
    class napi_webassembly_message__ final
    {
    public:
        // Sets `envelope` to the value to write, or to JS_UNDEFINED when
        // `value` reaches no such object (then the message is written as it
        // is). The envelope holds the carriers: free it once the message
        // holds their buffers.
        static napi_status wrap(napi_env env, JSValueConst value, JSValue *envelope);

        // Takes `envelope`, as read, and sets `value` to the message.
        static napi_status unwrap(napi_env env, JSValue envelope, JSValue *value);
    };
}

#endif // NAPI_QUICKJS_INTERNAL_NAPI_WEBASSEMBLY_MESSAGE_H_
