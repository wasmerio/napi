#include "unofficial_napi.h"

#include "napi_engine_buffer.h"

#include <cstdint>
#include <cstring>
#include <memory>
#include <new>

struct unofficial_napi_buffer_lease__ {
  napi_ref value_ref = nullptr;
  // A remote buffer's range is copied: `copy` holds it, and release writes it
  // back to `buffer_ref` at `remote_offset` when the lease may write.
  napi_ref buffer_ref = nullptr;
  std::unique_ptr<uint8_t[]> copy;
  size_t remote_offset = 0;
  size_t length = 0;
  bool writable = false;
};

namespace {

size_t TypedArrayElementSize(napi_typedarray_type type) {
  switch (type) {
  case napi_float16_array:
  case napi_int16_array:
  case napi_uint16_array:
    return 2;
  case napi_int32_array:
  case napi_uint32_array:
  case napi_float32_array:
    return 4;
  case napi_float64_array:
  case napi_bigint64_array:
  case napi_biguint64_array:
    return 8;
  default:
    return 1;
  }
}

// The bytes of `value`, and the ArrayBuffer they are in, at `buffer_offset`.
napi_status GetLeaseByteView(napi_env env, napi_value value, size_t *length,
                             napi_value *buffer, size_t *buffer_offset) {
  *buffer = value;
  *buffer_offset = 0;
  bool matches = false;
  napi_status status = napi_is_typedarray(env, value, &matches);
  if (status != napi_ok)
    return status;
  if (matches) {
    napi_typedarray_type type;
    size_t element_length = 0;
    napi_value arraybuffer;
    size_t byte_offset = 0;
    status = napi_get_typedarray_info(env, value, &type, &element_length,
                                      nullptr, &arraybuffer, &byte_offset);
    if (status != napi_ok)
      return status;
    *buffer = arraybuffer;
    *buffer_offset = byte_offset;
    const size_t element_size = TypedArrayElementSize(type);
    if (element_length > SIZE_MAX / element_size)
      return napi_invalid_arg;
    *length = element_length * element_size;
    return napi_ok;
  }

  status = napi_is_dataview(env, value, &matches);
  if (status != napi_ok)
    return status;
  if (matches) {
    napi_value arraybuffer;
    size_t byte_offset = 0;
    status = napi_get_dataview_info(env, value, length, nullptr, &arraybuffer,
                                    &byte_offset);
    if (status == napi_ok) {
      *buffer = arraybuffer;
      *buffer_offset = byte_offset;
    }
    return status;
  }

  status = napi_is_arraybuffer(env, value, &matches);
  if (status != napi_ok)
    return status;
  // napi_get_arraybuffer_info also accepts SharedArrayBuffer. Standard N-API
  // has no non-experimental SharedArrayBuffer predicate, so let the byte-view
  // operation perform the final validation.
  return napi_get_arraybuffer_info(env, value, nullptr, length);
}

} // namespace

extern "C" {

napi_status NAPI_CDECL unofficial_napi_acquire_buffer_lease(
    napi_env env, napi_value value, size_t byte_offset, size_t byte_length,
    unofficial_napi_buffer_access_mode mode,
    unofficial_napi_buffer_lease *lease_out, void **data_out) {
  if (env == nullptr || value == nullptr || lease_out == nullptr ||
      data_out == nullptr || mode < unofficial_napi_buffer_access_read ||
      mode > unofficial_napi_buffer_access_readwrite) {
    return napi_invalid_arg;
  }

  void *base = nullptr;
  size_t length = 0;
  napi_value buffer = nullptr;
  size_t buffer_offset = 0;
  napi_status status =
      GetLeaseByteView(env, value, &length, &buffer, &buffer_offset);
  if (status != napi_ok)
    return status;
  if (byte_offset > length || byte_length > length - byte_offset) {
    return napi_invalid_arg;
  }

  auto *lease = new (std::nothrow) unofficial_napi_buffer_lease__;
  if (lease == nullptr)
    return napi_generic_failure;
  // Never ask for a pointer to remote storage, even for a zero-byte
  // lease. Public raw-data APIs deliberately reject that request.
  if (!napi_engine_buffer_is_remote(env, buffer)) {
    status = napi_get_arraybuffer_info(env, buffer, &base, nullptr);
    if (status != napi_ok) {
      delete lease;
      return status;
    }
  } else if (byte_length != 0) {
    lease->copy.reset(new (std::nothrow) uint8_t[byte_length]);
    lease->remote_offset = buffer_offset + byte_offset;
    lease->length = byte_length;
    lease->writable = mode != unofficial_napi_buffer_access_read;
    if (lease->copy == nullptr) {
      delete lease;
      return napi_generic_failure;
    }
    if (mode == unofficial_napi_buffer_access_write) {
      std::memset(lease->copy.get(), 0, byte_length);
    } else if (!napi_engine_buffer_read(env, buffer, lease->remote_offset,
                                        lease->copy.get(), byte_length)) {
      delete lease;
      return napi_generic_failure;
    }
    if (lease->writable) {
      status = napi_create_reference(env, buffer, 1, &lease->buffer_ref);
      if (status != napi_ok) {
        delete lease;
        return status;
      }
    }
  }
  status = napi_create_reference(env, value, 1, &lease->value_ref);
  if (status != napi_ok) {
    if (lease->buffer_ref != nullptr)
      napi_delete_reference(env, lease->buffer_ref);
    delete lease;
    return status;
  }

  *lease_out = lease;
  if (lease->copy != nullptr)
    *data_out = lease->copy.get();
  else
    *data_out = base == nullptr ? nullptr
                                : static_cast<uint8_t *>(base) + buffer_offset +
                                      byte_offset;
  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_release_buffer_lease(
    napi_env env, unofficial_napi_buffer_lease lease, bool modified) {
  if (env == nullptr || lease == nullptr)
    return napi_invalid_arg;
  napi_status status = napi_ok;
  if (lease->buffer_ref != nullptr) {
    napi_value buffer = nullptr;
    if (modified && lease->writable &&
        (napi_get_reference_value(env, lease->buffer_ref, &buffer) != napi_ok ||
         buffer == nullptr ||
         !napi_engine_buffer_write(env, buffer, lease->remote_offset,
                                   lease->copy.get(), lease->length)))
      status = napi_generic_failure;
    napi_delete_reference(env, lease->buffer_ref);
  }
  napi_status release_status = napi_delete_reference(env, lease->value_ref);
  delete lease;
  return status != napi_ok ? status : release_status;
}

} // extern "C"
