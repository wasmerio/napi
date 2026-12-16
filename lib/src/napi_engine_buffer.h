#ifndef NAPI_LIB_SRC_NAPI_ENGINE_BUFFER_H_
#define NAPI_LIB_SRC_NAPI_ENGINE_BUFFER_H_

#include <cstddef>

#include "js_native_api.h"

// Each engine answers these for the ArrayBuffer or SharedArrayBuffer
// `buffer`. A buffer is remote when the process cannot address its bytes:
// with QuickJS in a WASIX guest, the SharedArrayBuffer of a shared
// WebAssembly.Memory lives in the host. Its info pointer only names it, and
// its bytes are read and written through the engine. An engine whose
// buffers are always addressable answers false.
bool napi_engine_buffer_is_remote(napi_env env, napi_value buffer);
bool napi_engine_buffer_read(napi_env env, napi_value buffer, size_t offset,
                             void *destination, size_t length);
bool napi_engine_buffer_write(napi_env env, napi_value buffer, size_t offset,
                              const void *source, size_t length);

#endif // NAPI_LIB_SRC_NAPI_ENGINE_BUFFER_H_
