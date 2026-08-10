#ifndef NAPI_QUICKJS_INTERNAL_NAPI_SHARED_ARRAY_BUFFER_H_
#define NAPI_QUICKJS_INTERNAL_NAPI_SHARED_ARRAY_BUFFER_H_

#include <quickjs.h>

#include <atomic>
#include <cstddef>

#include "js_native_api.h"
#include "unofficial_napi.h"

namespace quickjs::detail
{
    struct napi_shared_array_buffer__ final
    {
        std::atomic<int> ref_count;

        static void install(JSRuntime *rt);
        static void *alloc(void *opaque, size_t size);
        static void free(void *opaque, void *ptr);
        static void dup(void *opaque, void *ptr);
        static void free_data(void *ptr);
        static void dup_data(void *ptr);
        static bool register_external(napi_env env,
                                      void *ptr,
                                      napi_finalize finalize_cb,
                                      void *finalize_hint);
        static bool register_host(napi_env env,
                                  void *ptr,
                                  unofficial_napi_host_buffer_read_cb read_cb,
                                  unofficial_napi_host_buffer_write_cb write_cb,
                                  unofficial_napi_host_buffer_atomic_cb atomic_cb,
                                  unofficial_napi_host_buffer_wait_cb wait_cb,
                                  unofficial_napi_host_buffer_notify_cb notify_cb,
                                  napi_finalize finalize_cb,
                                  void *callback_hint);
        static void unregister_external(napi_env env,
                                        void *ptr,
                                        napi_finalize finalize_cb,
                                        void *finalize_hint);
        static bool is_external(void *ptr);
        static bool is_host(void *opaque, void *ptr);
        static int read_host(void *opaque, void *ptr, size_t offset,
                             void *destination, size_t length);
        static int write_host(void *opaque, void *ptr, size_t offset,
                              const void *source, size_t length);
        static int atomic_host(void *opaque, void *ptr, size_t offset,
                               int operation, int width, uint64_t value,
                               uint64_t replacement, uint64_t *result);
        static int wait_host(void *opaque, void *ptr, size_t offset, int width,
                             int64_t expected, int64_t timeout_nanos);
        static int notify_host(void *opaque, void *ptr, size_t offset,
                               uint32_t count);

    private:
        static constexpr size_t header_size();
        static napi_shared_array_buffer__ *from_data(void *ptr);
    };
}

#endif // NAPI_QUICKJS_INTERNAL_NAPI_SHARED_ARRAY_BUFFER_H_
