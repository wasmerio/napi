#include "test_env.h"
#include "upstream_js_test.h"

extern "C" napi_value Init(napi_env env, napi_value exports);

class Test9Array : public FixtureTestBase {};

TEST_F(Test9Array, PortedCoreFlow) {
  EnvScope s(runtime_.get());
  napi_value exports = nullptr;
  ASSERT_EQ(napi_create_object(s.env, &exports), napi_ok);
  napi_value addon = Init(s.env, exports);
  ASSERT_NE(addon, nullptr);
  ASSERT_TRUE(InstallUpstreamJsShim(s, addon));
  ASSERT_TRUE(
      RunUpstreamJsFile(s, std::string(NAPI_TESTS_ROOT_PATH) + "/js-native-api/test_array/test.js"));
}

#if defined(NAPI_TEST_ENGINE_V8)
// The lengths that Node gives for these arguments.
TEST_F(Test9Array, LengthIsTakenAsAnInt) {
  if (sizeof(size_t) < sizeof(uint64_t)) GTEST_SKIP() << "size_t has 32 bits";
  EnvScope s(runtime_.get());
  const struct {
    uint64_t requested;
    uint32_t length;
  } cases[] = {
      {0x7fffffff, 0x7fffffff}, {0x80000000, 0},          {0xffffffff, 0},
      {0x100000005, 5},         {0x102000001, 0x2000001}, {0xffffffffffffffff, 0},
  };
  for (const auto& c : cases) {
    SCOPED_TRACE(c.requested);
    napi_value array = nullptr;
    ASSERT_EQ(napi_create_array_with_length(s.env, static_cast<size_t>(c.requested), &array),
              napi_ok);
    uint32_t length = 1;
    ASSERT_EQ(napi_get_array_length(s.env, array, &length), napi_ok);
    EXPECT_EQ(length, c.length);
  }
}
#endif
