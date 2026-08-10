#include "internal/napi_shared_array_buffer.h"

#include <cstdint>
#include <mutex>
#include <new>
#include <unordered_map>
#include <utility>
#include <vector>

namespace quickjs::detail
{
    namespace
    {
        struct ExternalOwner
        {
            napi_env env = nullptr;
            napi_finalize finalize_cb = nullptr;
            void *finalize_hint = nullptr;
        };

        struct ExternalBacking
        {
            size_t ref_count = 0;
            std::vector<ExternalOwner> owners;
            unofficial_napi_host_buffer_read_cb read_cb = nullptr;
            unofficial_napi_host_buffer_write_cb write_cb = nullptr;
            unofficial_napi_host_buffer_atomic_cb atomic_cb = nullptr;
            unofficial_napi_host_buffer_wait_cb wait_cb = nullptr;
            unofficial_napi_host_buffer_notify_cb notify_cb = nullptr;
            void *callback_hint = nullptr;
        };

        std::mutex g_external_backings_mutex;
        std::unordered_map<void *, ExternalBacking> g_external_backings;

        void FinalizeExternalOwners(void *ptr, std::vector<ExternalOwner> owners)
        {
            for (const ExternalOwner &owner : owners)
            {
                if (owner.finalize_cb != nullptr)
                    owner.finalize_cb(nullptr, ptr, owner.finalize_hint);
            }
        }
    }

    static_assert(alignof(napi_shared_array_buffer__) <= alignof(uint64_t));

    constexpr size_t napi_shared_array_buffer__::header_size()
    {
        return (sizeof(napi_shared_array_buffer__) + alignof(uint64_t) - 1) & ~(alignof(uint64_t) - 1);
    }

    napi_shared_array_buffer__ *napi_shared_array_buffer__::from_data(void *ptr)
    {
        return reinterpret_cast<napi_shared_array_buffer__ *>(
            static_cast<uint8_t *>(ptr) - header_size());
    }

    void napi_shared_array_buffer__::install(JSRuntime *rt)
    {
        if (rt == nullptr)
            return;

        JSSharedArrayBufferFunctions funcs{};
        funcs.sab_alloc = &napi_shared_array_buffer__::alloc;
        funcs.sab_free = &napi_shared_array_buffer__::free;
        funcs.sab_dup = &napi_shared_array_buffer__::dup;
        funcs.sab_is_host = &napi_shared_array_buffer__::is_host;
        funcs.sab_read = &napi_shared_array_buffer__::read_host;
        funcs.sab_write = &napi_shared_array_buffer__::write_host;
        funcs.sab_atomic = &napi_shared_array_buffer__::atomic_host;
        funcs.sab_wait = &napi_shared_array_buffer__::wait_host;
        funcs.sab_notify = &napi_shared_array_buffer__::notify_host;
        JS_SetSharedArrayBufferFunctions(rt, &funcs);
    }

    void *napi_shared_array_buffer__::alloc(void * /*opaque*/, size_t size)
    {
        auto *storage = new (std::nothrow) uint8_t[header_size() + size];
        if (storage == nullptr)
            return nullptr;

        auto *header = new (storage) napi_shared_array_buffer__();
        header->ref_count.store(1, std::memory_order_relaxed);
        return storage + header_size();
    }

    void napi_shared_array_buffer__::free(void * /*opaque*/, void *ptr)
    {
        free_data(ptr);
    }

    void napi_shared_array_buffer__::dup(void * /*opaque*/, void *ptr)
    {
        dup_data(ptr);
    }

    void napi_shared_array_buffer__::free_data(void *ptr)
    {
        if (ptr == nullptr)
            return;

        std::vector<ExternalOwner> owners;
        bool was_external = false;
        {
            std::lock_guard<std::mutex> lock(g_external_backings_mutex);
            auto it = g_external_backings.find(ptr);
            if (it != g_external_backings.end())
            {
                was_external = true;
                if (it->second.ref_count > 0)
                    --it->second.ref_count;
                if (it->second.ref_count == 0)
                {
                    owners = std::move(it->second.owners);
                    g_external_backings.erase(it);
                }
                else
                {
                    return;
                }
            }
        }
        if (was_external)
        {
            FinalizeExternalOwners(ptr, std::move(owners));
            return;
        }

        auto *header = from_data(ptr);
        if (header->ref_count.fetch_sub(1, std::memory_order_acq_rel) == 1)
        {
            header->~napi_shared_array_buffer__();
            delete[] reinterpret_cast<uint8_t *>(header);
        }
    }

    void napi_shared_array_buffer__::dup_data(void *ptr)
    {
        if (ptr == nullptr)
            return;

        {
            std::lock_guard<std::mutex> lock(g_external_backings_mutex);
            auto it = g_external_backings.find(ptr);
            if (it != g_external_backings.end())
            {
                ++it->second.ref_count;
                return;
            }
        }

        auto *header = from_data(ptr);
        header->ref_count.fetch_add(1, std::memory_order_relaxed);
    }

    bool napi_shared_array_buffer__::register_external(napi_env env,
                                                       void *ptr,
                                                       napi_finalize finalize_cb,
                                                       void *finalize_hint)
    {
        if (ptr == nullptr)
            return false;
        std::lock_guard<std::mutex> lock(g_external_backings_mutex);
        auto &backing = g_external_backings[ptr];
        backing.owners.push_back({env, finalize_cb, finalize_hint});
        return true;
    }

    bool napi_shared_array_buffer__::register_host(
        napi_env env,
        void *ptr,
        unofficial_napi_host_buffer_read_cb read_cb,
        unofficial_napi_host_buffer_write_cb write_cb,
        unofficial_napi_host_buffer_atomic_cb atomic_cb,
        unofficial_napi_host_buffer_wait_cb wait_cb,
        unofficial_napi_host_buffer_notify_cb notify_cb,
        napi_finalize finalize_cb,
        void *callback_hint)
    {
        if (ptr == nullptr || read_cb == nullptr || write_cb == nullptr)
            return false;
        std::lock_guard<std::mutex> lock(g_external_backings_mutex);
        auto &backing = g_external_backings[ptr];
        if (backing.read_cb != nullptr || backing.write_cb != nullptr)
            return false;
        backing.read_cb = read_cb;
        backing.write_cb = write_cb;
        backing.atomic_cb = atomic_cb;
        backing.wait_cb = wait_cb;
        backing.notify_cb = notify_cb;
        backing.callback_hint = callback_hint;
        backing.owners.push_back({env, finalize_cb, callback_hint});
        return true;
    }

    void napi_shared_array_buffer__::unregister_external(napi_env env,
                                                         void *ptr,
                                                         napi_finalize finalize_cb,
                                                         void *finalize_hint)
    {
        if (ptr == nullptr)
            return;
        ExternalOwner owner{env, finalize_cb, finalize_hint};
        bool found = false;
        {
            std::lock_guard<std::mutex> lock(g_external_backings_mutex);
            auto it = g_external_backings.find(ptr);
            if (it == g_external_backings.end())
                return;
            auto &owners = it->second.owners;
            for (auto owner_it = owners.begin(); owner_it != owners.end(); ++owner_it)
            {
                if (owner_it->env == env && owner_it->finalize_cb == finalize_cb &&
                    owner_it->finalize_hint == finalize_hint)
                {
                    owner = *owner_it;
                    owners.erase(owner_it);
                    found = true;
                    break;
                }
            }
            if (it->second.ref_count == 0 && owners.empty())
                g_external_backings.erase(it);
        }
        if (found && owner.finalize_cb != nullptr)
            owner.finalize_cb(nullptr, ptr, owner.finalize_hint);
    }

    bool napi_shared_array_buffer__::is_external(void *ptr)
    {
        if (ptr == nullptr)
            return false;
        std::lock_guard<std::mutex> lock(g_external_backings_mutex);
        return g_external_backings.find(ptr) != g_external_backings.end();
    }

    bool napi_shared_array_buffer__::is_host(void *, void *ptr)
    {
        if (ptr == nullptr)
            return false;
        std::lock_guard<std::mutex> lock(g_external_backings_mutex);
        const auto it = g_external_backings.find(ptr);
        return it != g_external_backings.end() && it->second.read_cb != nullptr &&
               it->second.write_cb != nullptr;
    }

    int napi_shared_array_buffer__::read_host(void *, void *ptr, size_t offset,
                                               void *destination, size_t length)
    {
        unofficial_napi_host_buffer_read_cb callback = nullptr;
        void *hint = nullptr;
        {
            std::lock_guard<std::mutex> lock(g_external_backings_mutex);
            const auto it = g_external_backings.find(ptr);
            if (it == g_external_backings.end())
                return -1;
            callback = it->second.read_cb;
            hint = it->second.callback_hint;
        }
        return callback ? callback(hint, offset, destination, length) : -1;
    }

    int napi_shared_array_buffer__::write_host(void *, void *ptr, size_t offset,
                                                const void *source, size_t length)
    {
        unofficial_napi_host_buffer_write_cb callback = nullptr;
        void *hint = nullptr;
        {
            std::lock_guard<std::mutex> lock(g_external_backings_mutex);
            const auto it = g_external_backings.find(ptr);
            if (it == g_external_backings.end())
                return -1;
            callback = it->second.write_cb;
            hint = it->second.callback_hint;
        }
        return callback ? callback(hint, offset, source, length) : -1;
    }

    int napi_shared_array_buffer__::atomic_host(
        void *, void *ptr, size_t offset, int operation, int width,
        uint64_t value, uint64_t replacement, uint64_t *result)
    {
        unofficial_napi_host_buffer_atomic_cb callback = nullptr;
        void *hint = nullptr;
        {
            std::lock_guard<std::mutex> lock(g_external_backings_mutex);
            const auto it = g_external_backings.find(ptr);
            if (it == g_external_backings.end())
                return -1;
            callback = it->second.atomic_cb;
            hint = it->second.callback_hint;
        }
        return callback ? callback(hint, offset, operation, width, value,
                                   replacement, result)
                        : -1;
    }

    int napi_shared_array_buffer__::wait_host(
        void *, void *ptr, size_t offset, int width, int64_t expected,
        int64_t timeout_nanos)
    {
        unofficial_napi_host_buffer_wait_cb callback = nullptr;
        void *hint = nullptr;
        {
            std::lock_guard<std::mutex> lock(g_external_backings_mutex);
            const auto it = g_external_backings.find(ptr);
            if (it == g_external_backings.end())
                return -1;
            callback = it->second.wait_cb;
            hint = it->second.callback_hint;
        }
        return callback ? callback(hint, offset, width, expected, timeout_nanos)
                        : -1;
    }

    int napi_shared_array_buffer__::notify_host(void *, void *ptr,
                                                 size_t offset, uint32_t count)
    {
        unofficial_napi_host_buffer_notify_cb callback = nullptr;
        void *hint = nullptr;
        {
            std::lock_guard<std::mutex> lock(g_external_backings_mutex);
            const auto it = g_external_backings.find(ptr);
            if (it == g_external_backings.end())
                return -1;
            callback = it->second.notify_cb;
            hint = it->second.callback_hint;
        }
        return callback ? callback(hint, offset, count) : -1;
    }
}
