#ifndef NAPI_WEBASSEMBLY_MEMORY_EXPORTS_H_
#define NAPI_WEBASSEMBLY_MEMORY_EXPORTS_H_

#include <cstddef>
#include <cstdint>
#include <vector>

namespace napi_webassembly {

// The Wasm C API's export descriptors omit the memory index. WASIX
// issues a fresh handle for each export and does not provide wasm_memory_same.
// Recover indices from the validated binary so imported memories and aliases
// can use the original JS object without comparing their data addresses.
class ModuleReader {
 public:
  ModuleReader(const uint8_t* bytes, size_t size)
      : bytes_(bytes), size_(size) {}

  std::vector<uint32_t> MemoryExports() {
    std::vector<uint32_t> result;
    if (!Skip(8)) return {};
    while (size_ != 0) {
      uint8_t id;
      uint32_t length;
      if (!Byte(&id) || !U32(&length) || length > size_) return {};
      if (id != 7) {
        Skip(length);
        continue;
      }
      size_ = length;
      uint32_t count;
      if (!U32(&count)) return {};
      for (uint32_t i = 0; i < count; ++i) {
        uint32_t name_size, index;
        uint8_t kind;
        if (!U32(&name_size) || !Skip(name_size) || !Byte(&kind) ||
            !U32(&index))
          return {};
        if (kind == 2) result.push_back(index);
      }
      break;
    }
    return result;
  }

 private:
  bool Skip(size_t n) {
    if (n > size_) return false;
    bytes_ += n;
    size_ -= n;
    return true;
  }

  bool Byte(uint8_t* value) {
    if (size_ == 0) return false;
    *value = *bytes_;
    return Skip(1);
  }

  bool U32(uint32_t* value) {
    *value = 0;
    for (unsigned shift = 0; shift < 32; shift += 7) {
      uint8_t byte;
      if (!Byte(&byte) || (shift == 28 && byte > 15)) return false;
      *value |= static_cast<uint32_t>(byte & 127) << shift;
      if (!(byte & 128)) return true;
    }
    return false;
  }

  const uint8_t* bytes_;
  size_t size_;
};

}  // namespace napi_webassembly

#endif  // NAPI_WEBASSEMBLY_MEMORY_EXPORTS_H_
