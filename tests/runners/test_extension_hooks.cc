#ifdef NAPI_MODULE
#undef NAPI_MODULE
#endif
#include <cstring>
#include <vector>

#include "napi_extension.h"
#include "node_api.h"
#include "test_env.h"

// Declared by node_api.h from NAPI_VERSION 10. Fixtures build at 8.
extern "C" napi_status NAPI_CDECL node_api_create_buffer_from_arraybuffer(
    napi_env env, napi_value arraybuffer, size_t byte_offset,
    size_t byte_length, napi_value* result);

namespace {

class ExtensionTest : public FixtureTestBase {};

struct Hook {
  int id;
  std::vector<int>* calls;
  static void Destroy(void* data) {
    auto* hook = static_cast<Hook*>(data);
    hook->calls->push_back(-10 * hook->id);
  }
  static napi_status Encode(napi_env env, void* data, napi_value input,
                            napi_value* output) {
    auto* hook = static_cast<Hook*>(data);
    void* native = nullptr;
    if (napi_unwrap(env, input, &native) != napi_ok || native != hook)
      return napi_ok;
    hook->calls->push_back(hook->id);
    return napi_create_int32(env, hook->id, output);
  }
  static napi_status Decode(napi_env env, void* data, napi_value input,
                            napi_value* output) {
    auto* hook = static_cast<Hook*>(data);
    int32_t id = 0;
    if (napi_get_value_int32(env, input, &id) != napi_ok || id != hook->id)
      return napi_generic_failure;
    hook->calls->push_back(-hook->id);
    return napi_create_object(env, output);
  }
};

TEST_F(ExtensionTest, DecodeByDescriptorAcrossDifferentRegistrationOrders) {
  static const napi_extension::descriptor first{Hook::Destroy, Hook::Encode,
                                                Hook::Decode};
  static const napi_extension::descriptor second{Hook::Destroy, Hook::Encode,
                                                 Hook::Decode};
  std::vector<int> calls;
  Hook one{1, &calls}, two{2, &calls};
  unofficial_napi_message message = nullptr;
  {
    EnvScope s(runtime_.get());
    ASSERT_TRUE(napi_extension::set_state(s.env, &first, &one));
    ASSERT_TRUE(napi_extension::set_state(s.env, &second, &two));
    EXPECT_FALSE(napi_extension::set_state(s.env, &first, &two));
    EXPECT_EQ(napi_extension::get_state(s.env, &first), &one);
    napi_value input = nullptr, a = nullptr, b = nullptr;
    ASSERT_EQ(napi_create_array(s.env, &input), napi_ok);
    ASSERT_EQ(napi_create_object(s.env, &a), napi_ok);
    ASSERT_EQ(napi_create_object(s.env, &b), napi_ok);
    ASSERT_EQ(napi_wrap(s.env, a, &one, nullptr, nullptr, nullptr), napi_ok);
    ASSERT_EQ(napi_wrap(s.env, b, &two, nullptr, nullptr, nullptr), napi_ok);
    ASSERT_EQ(napi_set_element(s.env, input, 0, a), napi_ok);
    ASSERT_EQ(napi_set_element(s.env, input, 1, b), napi_ok);
    ASSERT_EQ(napi_set_element(s.env, input, 2, a), napi_ok);
    ASSERT_EQ(unofficial_napi_message_create(s.env, input, &message), napi_ok);
    EXPECT_EQ(calls, (std::vector<int>{1, 2}));
  }
  EXPECT_EQ(calls, (std::vector<int>{1, 2, -20, -10}));

  calls.clear();
  Hook other_one{1, &calls}, other_two{2, &calls};
  {
    EnvScope s(runtime_.get());
    ASSERT_TRUE(napi_extension::set_state(s.env, &second, &other_two));
    ASSERT_TRUE(napi_extension::set_state(s.env, &first, &other_one));
    napi_value copy = nullptr, a = nullptr, again = nullptr;
    ASSERT_EQ(unofficial_napi_message_take(s.env, message, &copy), napi_ok);
    ASSERT_EQ(napi_get_element(s.env, copy, 0, &a), napi_ok);
    ASSERT_EQ(napi_get_element(s.env, copy, 2, &again), napi_ok);
    bool same = false;
    ASSERT_EQ(napi_strict_equals(s.env, a, again, &same), napi_ok);
    EXPECT_TRUE(same);
    EXPECT_EQ(calls, (std::vector<int>{-1, -2}));
  }
  EXPECT_EQ(calls, (std::vector<int>{-1, -2, -10, -20}));
}

TEST_F(ExtensionTest, RemoteStorageNeedsLeasesButMetadataStillWorks) {
  uint8_t bytes[16] = {0, 1, 2, 3, 4, 5, 6, 7};
  uint8_t identity = 0;
  static const napi_extension::remote_memory_ops ops = {
      [](void* hint, size_t offset, void* dest, size_t n) {
        std::memcpy(dest, static_cast<uint8_t*>(hint) + offset, n);
        return 0;
      },
      [](void* hint, size_t offset, const void* src, size_t n) {
        std::memcpy(static_cast<uint8_t*>(hint) + offset, src, n);
        return 0;
      },
      nullptr, nullptr, nullptr};
  EnvScope s(runtime_.get());
  napi_env env = s.env;
  napi_value buffer = nullptr, typed = nullptr, view = nullptr;
  ASSERT_EQ(napi_extension::create_remote_shared_buffer(
                env, &identity, sizeof(bytes), &ops, nullptr, bytes, &buffer),
            napi_ok);
  ASSERT_EQ(
      napi_create_typedarray(env, napi_uint16_array, 3, buffer, 2, &typed),
      napi_ok);
  ASSERT_EQ(napi_create_dataview(env, 6, buffer, 2, &view), napi_ok);

  size_t length = 0, offset = 0;
  void* raw = nullptr;
  ASSERT_NE(napi_get_arraybuffer_info(env, buffer, &raw, &length), napi_ok);
  EXPECT_EQ(raw, nullptr);
  ASSERT_EQ(napi_get_arraybuffer_info(env, buffer, nullptr, &length), napi_ok);
  EXPECT_EQ(length, sizeof(bytes));
  ASSERT_NE(napi_get_typedarray_info(env, typed, nullptr, nullptr, &raw,
                                     nullptr, nullptr),
            napi_ok);
  EXPECT_EQ(raw, nullptr);
  ASSERT_EQ(napi_get_typedarray_info(env, typed, nullptr, &length, nullptr,
                                     nullptr, &offset),
            napi_ok);
  EXPECT_EQ(length, 3u);
  EXPECT_EQ(offset, 2u);
  ASSERT_NE(napi_get_dataview_info(env, view, nullptr, &raw, nullptr, nullptr),
            napi_ok);
  EXPECT_EQ(raw, nullptr);
  ASSERT_EQ(
      napi_get_dataview_info(env, view, &length, nullptr, nullptr, &offset),
      napi_ok);
  EXPECT_EQ(length, 6u);
  EXPECT_EQ(offset, 2u);

  napi_value node_buffer = nullptr;
  ASSERT_EQ(
      node_api_create_buffer_from_arraybuffer(env, buffer, 2, 6, &node_buffer),
      napi_ok);
  ASSERT_NE(napi_get_buffer_info(env, node_buffer, &raw, nullptr), napi_ok);
  EXPECT_EQ(raw, nullptr);
  ASSERT_EQ(napi_get_buffer_info(env, node_buffer, nullptr, &length), napi_ok);
  EXPECT_EQ(length, 6u);
  for (auto value : {buffer, typed, view, node_buffer}) {
    const size_t start = value == buffer ? 3 : 1;
    unofficial_napi_buffer_lease lease = nullptr;
    ASSERT_EQ(unofficial_napi_acquire_buffer_lease(
                  env, value, start, 2, unofficial_napi_buffer_access_readwrite,
                  &lease, &raw),
              napi_ok);
    auto* copy = static_cast<uint8_t*>(raw);
    ASSERT_NE(copy, nullptr);
    EXPECT_EQ(copy[0], bytes[3]);
    EXPECT_EQ(copy[1], bytes[4]);
    ++copy[0];
    ASSERT_EQ(unofficial_napi_release_buffer_lease(env, lease, true), napi_ok);
  }
  EXPECT_EQ(bytes[3], 7);
  EXPECT_EQ(bytes[4], 4);
}

}  // namespace
