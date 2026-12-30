#ifdef NAPI_MODULE
#undef NAPI_MODULE
#endif
#include "node_api.h"

#include "test_env.h"
#include "upstream_js_test.h"

#include <array>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <string>
#include <thread>
#include <vector>

extern "C" napi_value Init(napi_env env, napi_value exports);

namespace {
int g_guest_heap_release_calls = 0;
void* g_last_released_guest_heap_ctx = nullptr;
}  // namespace

extern "C" void napi_host_guest_heap_release(void* ctx) {
  ++g_guest_heap_release_calls;
  g_last_released_guest_heap_ctx = ctx;
}

#if defined(NAPI_TEST_ENGINE_V8)
#include <v8.h>

// Provider-private env creation with the embedder's WebAssembly policy
// (NapiWebAssemblyPolicy: 0 restricted, 1 unmetered, 2 metered) and resource limits
// (nonzero: a budgeted or managed application).
extern "C" napi_status snapi_private_create_env(
    int32_t module_api_version,
    const unofficial_napi_env_create_options* options,
    uint32_t webassembly_policy,
    uint32_t resource_limits,
    napi_env* env_out,
    unofficial_napi_env_owner* owner_out);
#endif

class Test21General : public FixtureTestBase {};

namespace {

size_t NearHeapLimitProbe(napi_env env,
                          void* data,
                          size_t current_heap_limit,
                          size_t initial_heap_limit) {
  EXPECT_NE(env, nullptr);
  EXPECT_NE(data, nullptr);
  EXPECT_GE(current_heap_limit, initial_heap_limit);
  return current_heap_limit;
}

}  // namespace

TEST_F(Test21General, EnvironmentCreationOptionsAreVersioned) {
  napi_env env = nullptr;
  unofficial_napi_env_owner owner = nullptr;

  unofficial_napi_env_create_options options{};
  options.size = sizeof(options) - 1;
  options.version = UNOFFICIAL_NAPI_ENV_CREATE_OPTIONS_VERSION;
  EXPECT_EQ(unofficial_napi_create_env(
                NAPI_TEST_MODULE_API_VERSION, &options, &env, &owner),
            napi_invalid_arg);
  EXPECT_EQ(env, nullptr);
  EXPECT_EQ(owner, nullptr);

  options.size = sizeof(options);
  options.version += 1;
  EXPECT_EQ(unofficial_napi_create_env(
                NAPI_TEST_MODULE_API_VERSION, &options, &env, &owner),
            napi_invalid_arg);

}

TEST_F(Test21General, RuntimeConfigurationIsVersionedAndImmutable) {
  unofficial_napi_runtime_options malformed{};
  malformed.size = sizeof(malformed) - 1;
  malformed.version = UNOFFICIAL_NAPI_RUNTIME_OPTIONS_VERSION;
  EXPECT_EQ(unofficial_napi_configure_runtime(&malformed), napi_invalid_arg);

  malformed.size = sizeof(malformed);
  malformed.version += 1;
  EXPECT_EQ(unofficial_napi_configure_runtime(&malformed), napi_invalid_arg);

  static constexpr char kConflictingFlags[] = "--no-js-float16array";
  unofficial_napi_runtime_options conflicting{};
  conflicting.size = sizeof(conflicting);
  conflicting.version = UNOFFICIAL_NAPI_RUNTIME_OPTIONS_VERSION;
  conflicting.engine_flags = kConflictingFlags;
  conflicting.engine_flags_length = sizeof(kConflictingFlags) - 1;
  EXPECT_EQ(unofficial_napi_configure_runtime(&conflicting), napi_invalid_arg);
}

TEST_F(Test21General, TruncatedEnvironmentOptionsDoNotTransferGuestHeapOwnership) {
  alignas(unofficial_napi_env_create_options)
      std::array<std::byte, sizeof(unofficial_napi_env_create_options)> bytes{};
  const uint32_t size = 2 * sizeof(uint32_t);
  const uint32_t version = UNOFFICIAL_NAPI_ENV_CREATE_OPTIONS_VERSION;
  int guest_heap_marker = 0;
  unofficial_napi_guest_heap guest_heap =
      reinterpret_cast<unofficial_napi_guest_heap>(&guest_heap_marker);
  std::memcpy(bytes.data(), &size, sizeof(size));
  std::memcpy(bytes.data() + sizeof(size), &version, sizeof(version));
  std::memcpy(bytes.data() + offsetof(unofficial_napi_env_create_options,
                                     guest_heap),
              &guest_heap,
              sizeof(guest_heap));

  g_guest_heap_release_calls = 0;
  g_last_released_guest_heap_ctx = nullptr;
  napi_env env = nullptr;
  unofficial_napi_env_owner owner = nullptr;
  EXPECT_EQ(unofficial_napi_create_env(
                NAPI_TEST_MODULE_API_VERSION,
                reinterpret_cast<const unofficial_napi_env_create_options*>(
                    bytes.data()),
                &env,
                &owner),
            napi_invalid_arg);
  EXPECT_EQ(env, nullptr);
  EXPECT_EQ(owner, nullptr);
  EXPECT_EQ(g_guest_heap_release_calls, 0);
  EXPECT_EQ(g_last_released_guest_heap_ctx, nullptr);
}

TEST_F(Test21General, FullEnvironmentOptionsTransferGuestHeapOwnershipBeforeOutputValidation) {
  unofficial_napi_env_create_options options{};
  InitializeTestEnvCreateOptions(&options);
  int first_guest_heap_marker = 0;
  options.guest_heap =
      reinterpret_cast<unofficial_napi_guest_heap>(&first_guest_heap_marker);

  g_guest_heap_release_calls = 0;
  g_last_released_guest_heap_ctx = nullptr;
  unofficial_napi_env_owner owner = nullptr;
  EXPECT_EQ(unofficial_napi_create_env(
                NAPI_TEST_MODULE_API_VERSION, &options, nullptr, &owner),
            napi_invalid_arg);
  EXPECT_EQ(owner, nullptr);
  EXPECT_EQ(g_guest_heap_release_calls, 1);
  EXPECT_EQ(g_last_released_guest_heap_ctx, options.guest_heap);

  int second_guest_heap_marker = 0;
  options.guest_heap =
      reinterpret_cast<unofficial_napi_guest_heap>(&second_guest_heap_marker);
  napi_env env = nullptr;
  EXPECT_EQ(unofficial_napi_create_env(
                NAPI_TEST_MODULE_API_VERSION, &options, &env, nullptr),
            napi_invalid_arg);
  EXPECT_EQ(env, nullptr);
  EXPECT_EQ(g_guest_heap_release_calls, 2);
  EXPECT_EQ(g_last_released_guest_heap_ctx, options.guest_heap);
}

#if defined(NAPI_TEST_ENGINE_V8)
namespace {

constexpr uint32_t kWebAssemblyRestricted = 0;
constexpr uint32_t kWebAssemblyAllowUnmetered = 1;
constexpr uint32_t kWebAssemblyAllowMetered = 2;

// Compiles (module (func (export "add") (param i32 i32) (result i32)
// local.get 0 local.get 1 i32.add)) with the JS API, which asks the isolate's
// AllowWasmCodeGenerationCallback. (V8's C++ WasmModuleObject::Compile does
// not: it serves ESM integration, and only native embedder code reaches it.)
constexpr char kCompileAddModule[] =
    "new WebAssembly.Module(new Uint8Array([0x00, 0x61, 0x73, 0x6d, 0x01, "
    "0x00, 0x00, 0x00, 0x01, 0x07, 0x01, 0x60, 0x02, 0x7f, 0x7f, 0x01, 0x7f, "
    "0x03, 0x02, 0x01, 0x00, 0x07, 0x07, 0x01, 0x03, 0x61, 0x64, 0x64, 0x00, "
    "0x00, 0x0a, 0x09, 0x01, 0x07, 0x00, 0x20, 0x00, 0x20, 0x01, 0x6a, "
    "0x0b])) instanceof WebAssembly.Module";

std::string RunToString(napi_env env, const char* script) {
  napi_value source = nullptr;
  napi_value result = nullptr;
  if (napi_create_string_utf8(env, script, NAPI_AUTO_LENGTH, &source) != napi_ok ||
      napi_run_script(env, source, &result) != napi_ok) {
    return "<script failed>";
  }
  char text[64] = {0};
  size_t length = 0;
  if (napi_get_value_string_utf8(env, result, text, sizeof(text), &length) != napi_ok) {
    return "<not a string>";
  }
  return std::string(text, length);
}

// Whether a wasm module compiles in the isolate's current context. False when
// the context has no WebAssembly global or refuses wasm code generation.
bool CompilesWasmInCurrentContext() {
  v8::Isolate* isolate = v8::Isolate::GetCurrent();
  v8::HandleScope scope(isolate);
  v8::Local<v8::Context> context = isolate->GetCurrentContext();
  v8::TryCatch try_catch(isolate);
  v8::Local<v8::Script> script;
  v8::Local<v8::Value> result;
  return v8::Script::Compile(context,
                             v8::String::NewFromUtf8Literal(isolate, kCompileAddModule))
             .ToLocal(&script) &&
         script->Run(context).ToLocal(&result) && result->IsTrue();
}

// The same in a context the provider did not make, as V8 makes for a
// ShadowRealm. It has V8's own WebAssembly global, so only the
// code-generation callback can refuse.
bool CompilesWasmInForeignContext() {
  v8::Isolate* isolate = v8::Isolate::GetCurrent();
  v8::HandleScope scope(isolate);
  v8::Local<v8::Context> foreign = v8::Context::New(isolate);
  v8::Context::Scope context_scope(foreign);
  return CompilesWasmInCurrentContext();
}

}  // namespace

TEST_F(Test21General, RefusedWebAssemblyPoliciesReleaseTheGuestHeap) {
  struct Case {
    uint32_t policy;
    napi_status status;
  };
  const Case cases[] = {
      {UINT32_MAX, napi_invalid_arg},
      // This native caller has no managed lane or engine limits.
      {kWebAssemblyAllowMetered, napi_generic_failure},
  };
  for (const Case& test_case : cases) {
    SCOPED_TRACE(test_case.policy);
    unofficial_napi_env_create_options options{};
    InitializeTestEnvCreateOptions(&options);
    int guest_heap_marker = 0;
    options.guest_heap = reinterpret_cast<unofficial_napi_guest_heap>(&guest_heap_marker);

    g_guest_heap_release_calls = 0;
    g_last_released_guest_heap_ctx = nullptr;
    napi_env env = nullptr;
    unofficial_napi_env_owner owner = nullptr;
    EXPECT_EQ(snapi_private_create_env(NAPI_TEST_MODULE_API_VERSION, &options,
                                       test_case.policy, 0, &env, &owner),
              test_case.status);
    EXPECT_EQ(env, nullptr);
    EXPECT_EQ(owner, nullptr);
    EXPECT_EQ(g_guest_heap_release_calls, 1);
    EXPECT_EQ(g_last_released_guest_heap_ctx, options.guest_heap);
  }
}

TEST_F(Test21General, WebAssemblyPolicyDecidesWebAssemblyInTheEnv) {
  struct Case {
    const char* name;
    bool use_public_entry;
    uint32_t policy;
    bool webassembly_available;
  };
  const Case cases[] = {
      {"public entry", true, kWebAssemblyAllowUnmetered, true},
      {"restricted", false, kWebAssemblyRestricted, false},
      {"unmetered", false, kWebAssemblyAllowUnmetered, true},
      // A restricted isolate does not leak into the next one.
      {"restricted again", false, kWebAssemblyRestricted, false},
      {"unmetered again", false, kWebAssemblyAllowUnmetered, true},
  };
  for (const Case& test_case : cases) {
    SCOPED_TRACE(test_case.name);
    unofficial_napi_env_create_options options{};
    InitializeTestEnvCreateOptions(&options);
    napi_env env = nullptr;
    unofficial_napi_env_owner owner = nullptr;
    const napi_status status =
        test_case.use_public_entry
            ? unofficial_napi_create_env(NAPI_TEST_MODULE_API_VERSION, &options, &env, &owner)
            : snapi_private_create_env(NAPI_TEST_MODULE_API_VERSION, &options,
                                       test_case.policy, 0, &env, &owner);
    ASSERT_EQ(status, napi_ok);
    ASSERT_NE(env, nullptr);

    EXPECT_EQ(RunToString(env, "typeof WebAssembly"),
              test_case.webassembly_available ? "object" : "undefined");
    EXPECT_EQ(CompilesWasmInCurrentContext(), test_case.webassembly_available);
    EXPECT_EQ(CompilesWasmInForeignContext(), test_case.webassembly_available);

    // A realm that allows wasm code generation gets no more than its env.
    unofficial_napi_realm realm = nullptr;
    napi_value global = nullptr;
    ASSERT_EQ(unofficial_napi_create_realm(env, nullptr, &realm, &global), napi_ok);
    unofficial_napi_realm_scope realm_scope = 0;
    ASSERT_EQ(unofficial_napi_enter_realm(env, realm, &realm_scope), napi_ok);
    EXPECT_EQ(CompilesWasmInCurrentContext(), test_case.webassembly_available);
    ASSERT_EQ(unofficial_napi_leave_realm(env, realm_scope), napi_ok);

    // A realm that refuses it compiles nothing, whatever the policy.
    unofficial_napi_realm_options realm_options;
    unofficial_napi_realm_options_init(&realm_options);
    realm_options.allow_code_gen_wasm = false;
    ASSERT_EQ(unofficial_napi_create_realm(env, &realm_options, &realm, &global), napi_ok);
    ASSERT_EQ(unofficial_napi_enter_realm(env, realm, &realm_scope), napi_ok);
    EXPECT_FALSE(CompilesWasmInCurrentContext());
    ASSERT_EQ(unofficial_napi_leave_realm(env, realm_scope), napi_ok);

    ASSERT_EQ(unofficial_napi_release_env(owner, nullptr), napi_ok);
  }
}

namespace {

// Makes a message of `script`'s value in a fresh env with `policy`, then
// releases that env: the message outlives its sender, as one a worker posts.
unofficial_napi_message MessageFrom(uint32_t policy, const char* script) {
  napi_env env = nullptr;
  unofficial_napi_env_owner owner = nullptr;
  unofficial_napi_env_create_options options{};
  InitializeTestEnvCreateOptions(&options);
  EXPECT_EQ(snapi_private_create_env(NAPI_TEST_MODULE_API_VERSION, &options, policy, 0, &env,
                                     &owner),
            napi_ok);
  if (env == nullptr) return nullptr;
  napi_value source = nullptr;
  napi_value value = nullptr;
  unofficial_napi_message message = nullptr;
  EXPECT_EQ(napi_create_string_utf8(env, script, NAPI_AUTO_LENGTH, &source), napi_ok);
  EXPECT_EQ(napi_run_script(env, source, &value), napi_ok);
  EXPECT_EQ(unofficial_napi_message_create(env, value, &message), napi_ok);
  EXPECT_EQ(unofficial_napi_release_env(owner, nullptr), napi_ok);
  return message;
}

// Takes `message` in a fresh env with `policy`: "refused" when the take
// throws, else each received property's [[Class]].
std::string TakeIn(uint32_t policy, unofficial_napi_message message) {
  if (message == nullptr) return "<no message>";
  napi_env env = nullptr;
  unofficial_napi_env_owner owner = nullptr;
  unofficial_napi_env_create_options options{};
  InitializeTestEnvCreateOptions(&options);
  EXPECT_EQ(snapi_private_create_env(NAPI_TEST_MODULE_API_VERSION, &options, policy, 0, &env,
                                     &owner),
            napi_ok);
  if (env == nullptr) return "<no env>";
  std::string described;
  napi_value value = nullptr;
  const napi_status status = unofficial_napi_message_take(env, message, &value);
  if (status == napi_pending_exception) {
    napi_value exception = nullptr;
    EXPECT_EQ(napi_get_and_clear_last_exception(env, &exception), napi_ok);
    described = "refused";
  } else if (status != napi_ok) {
    described = "status " + std::to_string(status);
  } else {
    napi_value global = nullptr;
    EXPECT_EQ(napi_get_global(env, &global), napi_ok);
    EXPECT_EQ(napi_set_named_property(env, global, "__received", value), napi_ok);
    described = RunToString(
        env,
        "Object.keys(__received).map(function (key) { return key + ':' + "
        "Object.prototype.toString.call(__received[key]); }).join()");
  }
  EXPECT_EQ(unofficial_napi_release_env(owner, nullptr), napi_ok);
  return described;
}

constexpr char kModuleMessage[] =
    "({ module: new WebAssembly.Module(new Uint8Array([0x00, 0x61, 0x73, "
    "0x6d, 0x01, 0x00, 0x00, 0x00])) })";
constexpr char kSharedMemoryMessage[] =
    "({ memory: new WebAssembly.Memory({ initial: 1, maximum: 2, shared: true }) })";
constexpr char kSharedBufferMessage[] = "({ buffer: new SharedArrayBuffer(8) })";

}  // namespace

// V8 restores modules and shared memories without asking the code-generation
// callback, so a restricted env checks a message before it is read.
TEST_F(Test21General, RestrictedEnvironmentsRefuseWebAssemblyMessages) {
  const uint32_t restricted = kWebAssemblyRestricted;
  const uint32_t unmetered = kWebAssemblyAllowUnmetered;

  EXPECT_EQ(TakeIn(restricted, MessageFrom(unmetered, kModuleMessage)), "refused");
  EXPECT_EQ(TakeIn(unmetered, MessageFrom(unmetered, kModuleMessage)),
            "module:[object WebAssembly.Module]");

  EXPECT_EQ(TakeIn(restricted, MessageFrom(unmetered, kSharedMemoryMessage)), "refused");
  EXPECT_EQ(TakeIn(unmetered, MessageFrom(unmetered, kSharedMemoryMessage)),
            "memory:[object WebAssembly.Memory]");

  // A shared buffer from an env with WebAssembly may back a memory.
  EXPECT_EQ(TakeIn(restricted, MessageFrom(unmetered, kSharedBufferMessage)), "refused");
  EXPECT_EQ(TakeIn(unmetered, MessageFrom(unmetered, kSharedBufferMessage)),
            "buffer:[object SharedArrayBuffer]");
  // Between restricted envs, as between all envs of one context, shared
  // memory still crosses.
  EXPECT_EQ(TakeIn(restricted, MessageFrom(restricted, kSharedBufferMessage)),
            "buffer:[object SharedArrayBuffer]");
}

// A refused message must not replace a pending termination with an ordinary
// error, which would stay pending once the termination is cancelled.
TEST_F(Test21General, RefusedMessageKeepsTheTermination) {
  unofficial_napi_message message =
      MessageFrom(kWebAssemblyAllowUnmetered, kModuleMessage);
  ASSERT_NE(message, nullptr);
  napi_env env = nullptr;
  unofficial_napi_env_owner owner = nullptr;
  unofficial_napi_env_create_options options{};
  InitializeTestEnvCreateOptions(&options);
  ASSERT_EQ(snapi_private_create_env(NAPI_TEST_MODULE_API_VERSION, &options,
                                     kWebAssemblyRestricted, 0, &env, &owner),
            napi_ok);

  ASSERT_EQ(unofficial_napi_terminate_execution(env), napi_ok);
  napi_value value = nullptr;
  EXPECT_EQ(unofficial_napi_message_take(env, message, &value), napi_pending_exception);
  EXPECT_EQ(value, nullptr);

  ASSERT_EQ(unofficial_napi_cancel_terminate_execution(env), napi_ok);
  bool pending = true;
  ASSERT_EQ(napi_is_exception_pending(env, &pending), napi_ok);
  EXPECT_FALSE(pending);
  EXPECT_EQ(RunToString(env, "'resumed'"), "resumed");
  ASSERT_EQ(unofficial_napi_release_env(owner, nullptr), napi_ok);
}
#endif

TEST_F(Test21General, EnvironmentHooksAttachAtomicallyOnce) {
  napi_env env = nullptr;
  unofficial_napi_env_owner owner = nullptr;
  unofficial_napi_env_create_options options{};
  InitializeTestEnvCreateOptions(&options);
  ASSERT_EQ(unofficial_napi_create_env(
                NAPI_TEST_MODULE_API_VERSION, &options, &env, &owner),
            napi_ok);
  ASSERT_NE(env, nullptr);
  ASSERT_NE(owner, nullptr);

  unofficial_napi_env_hooks hooks{};
  hooks.size = sizeof(hooks);
  hooks.version = UNOFFICIAL_NAPI_ENV_HOOKS_VERSION;

  unofficial_napi_env_hooks invalid = hooks;
  invalid.version += 1;
  uint64_t accepted_hooks = 0;
  EXPECT_EQ(unofficial_napi_attach_env(env, &invalid, &accepted_hooks), napi_invalid_arg);
  ASSERT_EQ(unofficial_napi_attach_env(env, &hooks, &accepted_hooks), napi_ok);
  EXPECT_EQ(accepted_hooks, 0);
  EXPECT_EQ(unofficial_napi_attach_env(env, &hooks, &accepted_hooks), napi_invalid_arg);

  ASSERT_EQ(unofficial_napi_release_env(owner, nullptr), napi_ok);
}

namespace {

// Stands for an embedder's own cleanup work (Edge.js's env cleanup hooks).
struct EmbedderCleanupProbe {
  napi_env env = nullptr;
  std::vector<int> pending;
  std::vector<int> ran;
  int calls = 0;
};

bool RunEmbedderCleanupProbe(napi_env env, void* data) {
  auto* probe = static_cast<EmbedderCleanupProbe*>(data);
  ++probe->calls;
  EXPECT_EQ(env, probe->env);
  bool ran = false;
  while (!probe->pending.empty()) {
    const int id = probe->pending.back();
    probe->pending.pop_back();
    probe->ran.push_back(id);
    ran = true;
    // The env is still usable here.
    napi_value value = nullptr;
    EXPECT_EQ(napi_create_object(env, &value), napi_ok);
  }
  return ran;
}

bool RunOtherEmbedderCleanup(napi_env /*env*/, void* /*data*/) {
  ADD_FAILURE() << "a refused cleanup callback ran";
  return false;
}

void GiveEmbedderCleanupFromHook(void* data) {
  static_cast<EmbedderCleanupProbe*>(data)->pending.push_back(3);
}

void GiveEmbedderCleanupFromFinalizer(node_api_basic_env /*env*/, void* data, void* /*hint*/) {
  static_cast<EmbedderCleanupProbe*>(data)->pending.push_back(2);
}

}  // namespace

// The release runs the embedder's cleanup callback with the env's own
// cleanup, while the env is valid, and goes on while it runs something: work
// a cleanup hook or a finalizer gives the embedder during the release runs
// too.
TEST_F(Test21General, EnvCleanupCallbackRunsWithTheReleaseUntilDone) {
  napi_env env = nullptr;
  unofficial_napi_env_owner owner = nullptr;
  unofficial_napi_env_create_options options{};
  InitializeTestEnvCreateOptions(&options);
  ASSERT_EQ(unofficial_napi_create_env(
                NAPI_TEST_MODULE_API_VERSION, &options, &env, &owner),
            napi_ok);

  EmbedderCleanupProbe probe;
  probe.env = env;
  EXPECT_EQ(unofficial_napi_set_env_cleanup_callback(nullptr, RunEmbedderCleanupProbe, &probe),
            napi_invalid_arg);
  EXPECT_EQ(unofficial_napi_set_env_cleanup_callback(env, nullptr, &probe), napi_invalid_arg);
  ASSERT_EQ(unofficial_napi_set_env_cleanup_callback(env, RunEmbedderCleanupProbe, &probe),
            napi_ok);
  // Setting it again changes nothing; another callback or data is refused,
  // so napi_ok means the release calls this one.
  EXPECT_EQ(unofficial_napi_set_env_cleanup_callback(env, RunEmbedderCleanupProbe, &probe),
            napi_ok);
  EXPECT_EQ(unofficial_napi_set_env_cleanup_callback(env, RunOtherEmbedderCleanup, &probe),
            napi_invalid_arg);
  EXPECT_EQ(unofficial_napi_set_env_cleanup_callback(env, RunEmbedderCleanupProbe, nullptr),
            napi_invalid_arg);
  // It does not take the env's one attachment, before or after it.
  unofficial_napi_env_hooks hooks{};
  hooks.size = sizeof(hooks);
  hooks.version = UNOFFICIAL_NAPI_ENV_HOOKS_VERSION;
  uint64_t accepted_hooks = 0;
  ASSERT_EQ(unofficial_napi_attach_env(env, &hooks, &accepted_hooks), napi_ok);
  EXPECT_EQ(unofficial_napi_set_env_cleanup_callback(env, RunEmbedderCleanupProbe, &probe),
            napi_ok);

  probe.pending.push_back(1);
  ASSERT_EQ(napi_add_env_cleanup_hook(env, GiveEmbedderCleanupFromHook, &probe), napi_ok);
  {
    // A value alive at the release, whose finalizer runs in it.
    napi_handle_scope scope = nullptr;
    ASSERT_EQ(napi_open_handle_scope(env, &scope), napi_ok);
    napi_value external = nullptr;
    napi_value global = nullptr;
    ASSERT_EQ(napi_create_external(env, &probe, GiveEmbedderCleanupFromFinalizer, nullptr,
                                   &external),
              napi_ok);
    ASSERT_EQ(napi_get_global(env, &global), napi_ok);
    ASSERT_EQ(napi_set_named_property(env, global, "kept", external), napi_ok);
    ASSERT_EQ(napi_close_handle_scope(env, scope), napi_ok);
  }
  EXPECT_EQ(probe.calls, 0) << "the callback runs only at the release";

  ASSERT_EQ(unofficial_napi_release_env(owner, nullptr), napi_ok);
  // First the embedder's own work, then what the cleanup hook gave it, then
  // what the finalizer gave it after the hooks were done.
  EXPECT_EQ(probe.ran, (std::vector<int>{1, 3, 2}));
  EXPECT_TRUE(probe.pending.empty());
}

TEST_F(Test21General, GarbageCollectionUsesProductionProviderPrimitive) {
  EnvScope s(runtime_.get());

  EXPECT_EQ(unofficial_napi_collect_garbage(nullptr), napi_invalid_arg);
  EXPECT_EQ(unofficial_napi_collect_garbage(s.env), napi_ok);
}

TEST_F(Test21General, NearHeapLimitCallbackUsesOneConfigurationSlot) {
  EnvScope s(runtime_.get());
  int callback_data = 1;

  EXPECT_EQ(unofficial_napi_configure_near_heap_limit_callback(
                s.env, NearHeapLimitProbe, &callback_data, 1),
            napi_invalid_arg);
  EXPECT_EQ(unofficial_napi_configure_near_heap_limit_callback(
                s.env, nullptr, &callback_data, 0),
            napi_invalid_arg);

  ASSERT_EQ(unofficial_napi_configure_near_heap_limit_callback(
                s.env, NearHeapLimitProbe, &callback_data, 0),
            napi_ok);
  // Reconfiguration replaces the one logical slot rather than registering a
  // second provider callback.
  ASSERT_EQ(unofficial_napi_configure_near_heap_limit_callback(
                s.env, NearHeapLimitProbe, &callback_data, 0),
            napi_ok);
  ASSERT_EQ(unofficial_napi_configure_near_heap_limit_callback(
                s.env, nullptr, nullptr, 0),
            napi_ok);
  // Removing an already-empty slot is idempotent.
  EXPECT_EQ(unofficial_napi_configure_near_heap_limit_callback(
                s.env, nullptr, nullptr, 0),
            napi_ok);
}

#if defined(NAPI_TEST_ENGINE_V8)
namespace {

struct NearHeapLimitRecord {
  napi_env env = nullptr;
  void* data = nullptr;
  int calls = 0;
};

size_t RecordNearHeapLimit(napi_env env,
                           void* data,
                           size_t current_heap_limit,
                           size_t /*initial_heap_limit*/) {
  auto* record = static_cast<NearHeapLimitRecord*>(data);
  record->env = env;
  record->data = data;
  record->calls++;
  return current_heap_limit * 2;
}

}  // namespace

// The trampoline hands the embedder the env and data it was configured with,
// and releasing the env with the slot still set is clean.
TEST_F(Test21General, NearHeapLimitCallbackReceivesItsEnvironment) {
  unofficial_napi_env_create_options options{};
  InitializeTestEnvCreateOptions(&options);
  options.max_old_generation_size_in_bytes = 16 * 1024 * 1024;
  napi_env env = nullptr;
  unofficial_napi_env_owner owner = nullptr;
  ASSERT_EQ(unofficial_napi_create_env(
                NAPI_TEST_MODULE_API_VERSION, &options, &env, &owner),
            napi_ok);

  NearHeapLimitRecord record;
  ASSERT_EQ(unofficial_napi_configure_near_heap_limit_callback(
                env, RecordNearHeapLimit, &record, 0),
            napi_ok);

  napi_value source = nullptr;
  ASSERT_EQ(napi_create_string_utf8(
                env,
                "const keep = []; for (let i = 0; i < 400; i++) "
                "keep.push(new Array(32 * 1024).fill(i)); keep.length",
                NAPI_AUTO_LENGTH,
                &source),
            napi_ok);
  napi_value result = nullptr;
  ASSERT_EQ(napi_run_script(env, source, &result), napi_ok);

  EXPECT_GT(record.calls, 0);
  EXPECT_EQ(record.env, env);
  EXPECT_EQ(record.data, &record);
  EXPECT_EQ(unofficial_napi_release_env(owner, nullptr), napi_ok);
}
#endif

TEST_F(Test21General, PortedCoreFlow) {
  EnvScope s(runtime_.get());
  napi_value exports = nullptr;
  ASSERT_EQ(napi_create_object(s.env, &exports), napi_ok);
  napi_value addon = Init(s.env, exports);
  ASSERT_NE(addon, nullptr);
  ASSERT_TRUE(InstallUpstreamJsShim(s, addon));
  ASSERT_TRUE(
      RunUpstreamJsFile(s, std::string(NAPI_TESTS_ROOT_PATH) + "/js-native-api/test_general/test.js"));
}

TEST_F(Test21General, ProviderOwnsUninitializedArrayBufferAllocation) {
  EnvScope s(runtime_.get());

  napi_value arraybuffer = nullptr;
  ASSERT_EQ(unofficial_napi_create_uninitialized_arraybuffer(
                s.env, 32, true, &arraybuffer),
            napi_ok);
  ASSERT_NE(arraybuffer, nullptr);

  bool is_arraybuffer = false;
  ASSERT_EQ(napi_is_arraybuffer(s.env, arraybuffer, &is_arraybuffer), napi_ok);
  ASSERT_TRUE(is_arraybuffer);

  void* data = nullptr;
  size_t length = 0;
  ASSERT_EQ(napi_get_arraybuffer_info(s.env, arraybuffer, &data, &length), napi_ok);
  ASSERT_EQ(length, 32u);
  ASSERT_NE(data, nullptr);
  const auto* bytes = static_cast<const uint8_t*>(data);
  for (size_t index = 0; index < length; ++index) {
    EXPECT_EQ(bytes[index], 0u) << "byte " << index;
  }

  napi_value empty = nullptr;
  ASSERT_EQ(unofficial_napi_create_uninitialized_arraybuffer(
                s.env, 0, false, &empty),
            napi_ok);
  ASSERT_NE(empty, nullptr);
  ASSERT_EQ(napi_get_arraybuffer_info(s.env, empty, &data, &length), napi_ok);
  EXPECT_EQ(length, 0u);
}

TEST_F(Test21General, StructuredCloneOptionalTransferListDetachesArrayBuffer) {
  EnvScope s(runtime_.get());

  void* source_data = nullptr;
  napi_value source_buffer = nullptr;
  ASSERT_EQ(napi_create_arraybuffer(s.env, 8, &source_data, &source_buffer), napi_ok);
  ASSERT_NE(source_buffer, nullptr);
  ASSERT_NE(source_data, nullptr);
  static_cast<uint8_t*>(source_data)[0] = 42;

  napi_value source = nullptr;
  ASSERT_EQ(napi_create_object(s.env, &source), napi_ok);
  ASSERT_EQ(napi_set_named_property(s.env, source, "buffer", source_buffer), napi_ok);

  napi_value transfer_list = nullptr;
  ASSERT_EQ(napi_create_array_with_length(s.env, 1, &transfer_list), napi_ok);
  ASSERT_EQ(napi_set_element(s.env, transfer_list, 0, source_buffer), napi_ok);

  napi_value clone = nullptr;
  ASSERT_EQ(unofficial_napi_structured_clone(s.env, source, transfer_list, &clone), napi_ok);
  ASSERT_NE(clone, nullptr);

  napi_value source_byte_length = nullptr;
  ASSERT_EQ(napi_get_named_property(s.env, source_buffer, "byteLength", &source_byte_length),
            napi_ok);
  uint32_t source_length = 8;
  ASSERT_EQ(napi_get_value_uint32(s.env, source_byte_length, &source_length), napi_ok);
  EXPECT_EQ(source_length, 0u);

  napi_value cloned_buffer = nullptr;
  ASSERT_EQ(napi_get_named_property(s.env, clone, "buffer", &cloned_buffer), napi_ok);
  void* cloned_data = nullptr;
  size_t cloned_length = 0;
  ASSERT_EQ(napi_get_arraybuffer_info(s.env, cloned_buffer, &cloned_data, &cloned_length), napi_ok);
  ASSERT_EQ(cloned_length, 8u);
  ASSERT_NE(cloned_data, nullptr);
  EXPECT_EQ(static_cast<uint8_t*>(cloned_data)[0], 42u);
}

TEST_F(Test21General, MessageTakeConsumesOpaqueMessage) {
  EnvScope s(runtime_.get());

  napi_value source = nullptr;
  ASSERT_EQ(napi_create_object(s.env, &source), napi_ok);
  napi_value expected = nullptr;
  ASSERT_EQ(napi_create_uint32(s.env, 42, &expected), napi_ok);
  ASSERT_EQ(napi_set_named_property(s.env, source, "answer", expected), napi_ok);

  unofficial_napi_message message = nullptr;
  ASSERT_EQ(unofficial_napi_message_create(s.env, source, &message), napi_ok);
  ASSERT_NE(message, nullptr);

  napi_value result = nullptr;
  ASSERT_EQ(unofficial_napi_message_take(s.env, message, &result), napi_ok);
  ASSERT_NE(result, nullptr);
  napi_value answer = nullptr;
  ASSERT_EQ(napi_get_named_property(s.env, result, "answer", &answer), napi_ok);
  uint32_t actual = 0;
  ASSERT_EQ(napi_get_value_uint32(s.env, answer, &actual), napi_ok);
  EXPECT_EQ(actual, 42u);

  unofficial_napi_message dropped = nullptr;
  ASSERT_EQ(unofficial_napi_message_create(s.env, source, &dropped), napi_ok);
  ASSERT_NE(dropped, nullptr);
  unofficial_napi_message_drop(dropped);
}

TEST_F(Test21General, ProviderFiltersIndexedPropertyNamesInBulk) {
  EnvScope s(runtime_.get());

  napi_value source = nullptr;
  ASSERT_EQ(napi_create_object(s.env, &source), napi_ok);
  napi_value index_value = nullptr;
  ASSERT_EQ(napi_create_uint32(s.env, 1, &index_value), napi_ok);
  ASSERT_EQ(napi_set_element(s.env, source, 0, index_value), napi_ok);
  ASSERT_EQ(napi_set_element(s.env, source, 999999, index_value), napi_ok);

  napi_value visible = nullptr;
  ASSERT_EQ(napi_get_boolean(s.env, true, &visible), napi_ok);
  ASSERT_EQ(napi_set_named_property(s.env, source, "visible", visible), napi_ok);

  napi_value description = nullptr;
  napi_value symbol = nullptr;
  ASSERT_EQ(napi_create_string_utf8(s.env, "own-symbol", NAPI_AUTO_LENGTH, &description),
            napi_ok);
  ASSERT_EQ(napi_create_symbol(s.env, description, &symbol), napi_ok);
  ASSERT_EQ(napi_set_property(s.env, source, symbol, visible), napi_ok);

  napi_value keys = nullptr;
  ASSERT_EQ(unofficial_napi_get_own_non_index_properties(
                s.env, source, napi_key_all_properties, &keys),
            napi_ok);
  ASSERT_NE(keys, nullptr);
  uint32_t length = 0;
  ASSERT_EQ(napi_get_array_length(s.env, keys, &length), napi_ok);
  ASSERT_EQ(length, 2u);

  // Values the provider does not know: Node ignores a filter bit, and refuses a mode or a
  // conversion.
  napi_value same_keys = nullptr;
  EXPECT_EQ(unofficial_napi_get_own_non_index_properties(s.env, source, 1u << 5, &same_keys),
            napi_ok);
  EXPECT_EQ(napi_get_array_length(s.env, same_keys, &length), napi_ok);
  EXPECT_EQ(length, 2u);
  EXPECT_EQ(napi_get_all_property_names(s.env, source, static_cast<napi_key_collection_mode>(2),
                                        napi_key_all_properties, napi_key_keep_numbers, &keys),
            napi_invalid_arg);
  EXPECT_EQ(napi_get_all_property_names(s.env, source, napi_key_own_only, napi_key_all_properties,
                                        static_cast<napi_key_conversion>(2), &keys),
            napi_invalid_arg);

  bool saw_visible = false;
  bool saw_symbol = false;
  for (uint32_t index = 0; index < length; ++index) {
    napi_value key = nullptr;
    ASSERT_EQ(napi_get_element(s.env, keys, index, &key), napi_ok);
    napi_valuetype type = napi_undefined;
    ASSERT_EQ(napi_typeof(s.env, key, &type), napi_ok);
    if (type == napi_symbol) {
      saw_symbol = true;
    } else if (type == napi_string) {
      char text[16] = {};
      size_t copied = 0;
      ASSERT_EQ(napi_get_value_string_utf8(s.env, key, text, sizeof(text), &copied),
                napi_ok);
      saw_visible = std::string(text, copied) == "visible";
    } else {
      ADD_FAILURE() << "unexpected key type " << static_cast<int>(type);
    }
  }
  EXPECT_TRUE(saw_visible);
  EXPECT_TRUE(saw_symbol);
}

TEST_F(Test21General, PropertyEnumerationPreservesThrownProxyException) {
  EnvScope s(runtime_.get());

  napi_value source = nullptr;
  ASSERT_EQ(napi_create_string_utf8(
                s.env,
                "(() => { const sentinel = {}; return { sentinel, proxy: new Proxy({}, { ownKeys() { throw sentinel; } }) }; })()",
                NAPI_AUTO_LENGTH,
                &source),
            napi_ok);
  napi_value fixture = nullptr;
  ASSERT_EQ(napi_run_script(s.env, source, &fixture), napi_ok);
  ASSERT_NE(fixture, nullptr);
  napi_value sentinel = nullptr;
  napi_value proxy = nullptr;
  ASSERT_EQ(napi_get_named_property(s.env, fixture, "sentinel", &sentinel), napi_ok);
  ASSERT_EQ(napi_get_named_property(s.env, fixture, "proxy", &proxy), napi_ok);

  napi_value keys = nullptr;
  EXPECT_EQ(unofficial_napi_get_own_non_index_properties(
                s.env, proxy, napi_key_all_properties, &keys),
            napi_pending_exception);
  EXPECT_EQ(keys, nullptr);
  bool pending = false;
  ASSERT_EQ(napi_is_exception_pending(s.env, &pending), napi_ok);
  EXPECT_TRUE(pending);

  napi_value caught = nullptr;
  ASSERT_EQ(napi_get_and_clear_last_exception(s.env, &caught), napi_ok);
  bool same = false;
  ASSERT_EQ(napi_strict_equals(s.env, caught, sentinel, &same), napi_ok);
  EXPECT_TRUE(same);
}

TEST_F(Test21General, HeapSpaceStatisticsUseOneBulkSnapshot) {
  EnvScope s(runtime_.get());

  uint32_t required_count = 0;
  ASSERT_EQ(unofficial_napi_get_heap_space_statistics(
                s.env, nullptr, 0, &required_count),
            napi_ok);
  ASSERT_GT(required_count, 0u);

  std::array<unofficial_napi_heap_space_statistics, 64> statistics{};
  uint32_t snapshot_count = 0;
  ASSERT_EQ(unofficial_napi_get_heap_space_statistics(
                s.env,
                statistics.data(),
                static_cast<uint32_t>(statistics.size()),
                &snapshot_count),
            napi_ok);
  ASSERT_EQ(snapshot_count, required_count);
  ASSERT_LE(snapshot_count, statistics.size());

  for (uint32_t index = 0; index < snapshot_count; ++index) {
    EXPECT_NE(statistics[index].space_name[0], '\0') << "heap space " << index;
    EXPECT_EQ(statistics[index].space_name[
                  UNOFFICIAL_NAPI_HEAP_SPACE_NAME_MAX_LENGTH - 1],
              '\0')
        << "heap space " << index;
  }

  uint32_t partial_count = 0;
  unofficial_napi_heap_space_statistics first_space{};
  ASSERT_EQ(unofficial_napi_get_heap_space_statistics(
                s.env, &first_space, 1, &partial_count),
            napi_ok);
  EXPECT_EQ(partial_count, required_count);
  EXPECT_NE(first_space.space_name[0], '\0');

  EXPECT_EQ(unofficial_napi_get_heap_space_statistics(s.env, nullptr, 1, &partial_count),
            napi_invalid_arg);
  EXPECT_EQ(unofficial_napi_get_heap_space_statistics(
                s.env, statistics.data(), statistics.size(), nullptr),
            napi_invalid_arg);
}

TEST_F(Test21General, HeapStatisticsDeclareMeasuredFields) {
  EnvScope s(runtime_.get());
  unofficial_napi_heap_statistics statistics{};
  unofficial_napi_heap_statistics_init(&statistics);
  ASSERT_EQ(unofficial_napi_get_heap_statistics(s.env, &statistics), napi_ok);
  EXPECT_NE(statistics.valid_fields & unofficial_napi_heap_stat_total_heap_size, 0u);
  EXPECT_NE(statistics.valid_fields & unofficial_napi_heap_stat_used_heap_size, 0u);
  EXPECT_NE(statistics.valid_fields & unofficial_napi_heap_stat_heap_size_limit, 0u);
#if defined(NAPI_TEST_ENGINE_V8)
  EXPECT_EQ(statistics.valid_fields, unofficial_napi_heap_stat_all);
#elif defined(NAPI_TEST_ENGINE_QUICKJS)
  EXPECT_NE(statistics.valid_fields & unofficial_napi_heap_stat_peak_malloced_memory, 0u);
  EXPECT_NE(statistics.valid_fields & unofficial_napi_heap_stat_array_buffer_memory, 0u);
  EXPECT_EQ(statistics.peak_malloced_memory, statistics.malloced_memory);
  EXPECT_EQ(statistics.array_buffer_memory, statistics.external_memory);
#endif
}

TEST_F(Test21General, HeapStatisticsNormalizationClearsUnsupportedFields) {
  unofficial_napi_heap_statistics statistics{};
  unofficial_napi_heap_statistics_init(&statistics);
  statistics.valid_fields = unofficial_napi_heap_stat_used_heap_size |
                            (uint64_t{1} << 63);
  statistics.used_heap_size = 42;
  statistics.heap_size_limit = 99;
  statistics.external_memory = 77;

  unofficial_napi_heap_statistics_normalize(&statistics);

  EXPECT_EQ(statistics.valid_fields, unofficial_napi_heap_stat_used_heap_size);
  EXPECT_EQ(statistics.used_heap_size, 42u);
  EXPECT_EQ(statistics.heap_size_limit, 0u);
  EXPECT_EQ(statistics.external_memory, 0u);
}

#if defined(NAPI_TEST_ENGINE_QUICKJS)
TEST_F(Test21General, UnsupportedProfileStartLeavesOutputsUntouched) {
  EnvScope s(runtime_.get());
  unofficial_napi_profile_start_result result =
      unofficial_napi_profile_start_busy;
  auto profile = reinterpret_cast<unofficial_napi_profile>(uintptr_t{1});

  EXPECT_EQ(unofficial_napi_profile_start(
                s.env, unofficial_napi_profile_cpu, &result, &profile),
            napi_generic_failure);
  EXPECT_EQ(result, unofficial_napi_profile_start_busy);
  EXPECT_EQ(profile,
            reinterpret_cast<unofficial_napi_profile>(uintptr_t{1}));
}
#endif

#if defined(NAPI_TEST_ENGINE_V8)
TEST_F(Test21General, CpuProfileResultUsesExternalUtf8Bytes) {
  EnvScope s(runtime_.get());

  unofficial_napi_profile_start_result start_result =
      unofficial_napi_profile_start_busy;
  unofficial_napi_profile profile = nullptr;
  ASSERT_EQ(unofficial_napi_profile_start(
                s.env, unofficial_napi_profile_cpu, &start_result, &profile),
            napi_ok);
  ASSERT_EQ(start_result, unofficial_napi_profile_start_ok);
  ASSERT_NE(profile, nullptr);

  ASSERT_TRUE(RunScript(s,
                        "let total = 0; for (let i = 0; i < 10000; ++i) total += i;",
                        "cpu-profile-work.js"));

  napi_value json = nullptr;
  ASSERT_EQ(unofficial_napi_profile_stop(s.env, profile, &json),
            napi_ok);
  ASSERT_NE(json, nullptr);

  bool is_typedarray = false;
  ASSERT_EQ(napi_is_typedarray(s.env, json, &is_typedarray), napi_ok);
  ASSERT_TRUE(is_typedarray);
  napi_typedarray_type type = napi_int8_array;
  size_t length = 0;
  void* data = nullptr;
  ASSERT_EQ(napi_get_typedarray_info(
                s.env, json, &type, &length, &data, nullptr, nullptr),
            napi_ok);
  EXPECT_EQ(type, napi_uint8_array);
  EXPECT_GT(length, 0u);
  ASSERT_NE(data, nullptr);
  EXPECT_EQ(static_cast<const char*>(data)[0], '{');

  napi_value second_json = nullptr;
  EXPECT_EQ(unofficial_napi_profile_stop(s.env, profile, &second_json),
            napi_invalid_arg);
}

TEST_F(Test21General, CpuProfileStopCanRetryFromTheEnvironmentThread) {
  EnvScope s(runtime_.get());

  unofficial_napi_profile_start_result start_result =
      unofficial_napi_profile_start_busy;
  unofficial_napi_profile profile = nullptr;
  ASSERT_EQ(unofficial_napi_profile_start(
                s.env, unofficial_napi_profile_cpu, &start_result, &profile),
            napi_ok);
  ASSERT_EQ(start_result, unofficial_napi_profile_start_ok);
  ASSERT_NE(profile, nullptr);

  napi_status off_thread_status = napi_ok;
  std::thread off_thread([&]() {
    napi_value json = nullptr;
    off_thread_status = unofficial_napi_profile_stop(s.env, profile, &json);
  });
  off_thread.join();
  EXPECT_EQ(off_thread_status, napi_cannot_run_js);

  napi_value json = nullptr;
  EXPECT_EQ(unofficial_napi_profile_stop(s.env, profile, &json), napi_ok);
  EXPECT_NE(json, nullptr);
}
#endif

#ifdef NAPI_TEST_ENGINE_QUICKJS
TEST_F(Test21General, GlobalBufferPrototypeDetection) {
  EnvScope s(runtime_.get());
  ASSERT_TRUE(RunScript(s, R"JS(
class FastBuffer extends Uint8Array {}
globalThis.FastBuffer = FastBuffer;
globalThis.bufferFromString = new FastBuffer([97, 98, 99]);
const backing = new ArrayBuffer(8);
new Uint8Array(backing).set([1, 2, 3], 2);
globalThis.slicedBuffer = new FastBuffer(backing, 2, 3);
globalThis.emptyBuffer = new FastBuffer();
globalThis.plainUint8Array = new Uint8Array([4, 5, 6]);
globalThis.plainArrayBuffer = new ArrayBuffer(4);
)JS",
                        "buffer-branding-setup"));

  napi_value global = nullptr;
  ASSERT_EQ(napi_get_global(s.env, &global), napi_ok);

  napi_value fast_buffer = nullptr;
  ASSERT_EQ(napi_get_named_property(s.env, global, "FastBuffer", &fast_buffer), napi_ok);
  napi_value fast_buffer_prototype = nullptr;
  ASSERT_EQ(napi_get_named_property(s.env, fast_buffer, "prototype", &fast_buffer_prototype),
            napi_ok);

  napi_value initially_unbranded = nullptr;
  ASSERT_EQ(napi_get_named_property(s.env, global, "bufferFromString", &initially_unbranded),
            napi_ok);
  bool initially_is_buffer = true;
  ASSERT_EQ(napi_is_buffer(s.env, initially_unbranded, &initially_is_buffer), napi_ok);
  EXPECT_FALSE(initially_is_buffer);

  ASSERT_TRUE(RunScript(s, R"JS(
function Buffer() {}
Buffer.prototype = FastBuffer.prototype;
globalThis.Buffer = Buffer;
)JS",
                        "buffer-global-setup"));

  auto expect_buffer_bytes = [&](const char* name, const uint8_t* expected, size_t length) {
    napi_value value = nullptr;
    ASSERT_EQ(napi_get_named_property(s.env, global, name, &value), napi_ok) << name;
    bool is_buffer = false;
    ASSERT_EQ(napi_is_buffer(s.env, value, &is_buffer), napi_ok) << name;
    EXPECT_TRUE(is_buffer) << name;

    void* raw = nullptr;
    size_t raw_length = 0;
    ASSERT_EQ(napi_get_buffer_info(s.env, value, &raw, &raw_length), napi_ok) << name;
    ASSERT_EQ(raw_length, length) << name;
    if (length > 0) {
      ASSERT_NE(raw, nullptr) << name;
      EXPECT_EQ(std::memcmp(raw, expected, length), 0) << name;
    }
  };

  const uint8_t abc[] = {97, 98, 99};
  expect_buffer_bytes("bufferFromString", abc, sizeof(abc));
  const uint8_t sliced[] = {1, 2, 3};
  expect_buffer_bytes("slicedBuffer", sliced, sizeof(sliced));
  expect_buffer_bytes("emptyBuffer", nullptr, 0);

  bool prototype_is_buffer = true;
  ASSERT_EQ(napi_is_buffer(s.env, fast_buffer_prototype, &prototype_is_buffer), napi_ok);
  EXPECT_FALSE(prototype_is_buffer);

  napi_value plain_uint8 = nullptr;
  ASSERT_EQ(napi_get_named_property(s.env, global, "plainUint8Array", &plain_uint8), napi_ok);
  bool plain_uint8_is_buffer = true;
  ASSERT_EQ(napi_is_buffer(s.env, plain_uint8, &plain_uint8_is_buffer), napi_ok);
  EXPECT_FALSE(plain_uint8_is_buffer);
  void* raw = nullptr;
  size_t raw_length = 0;
  EXPECT_EQ(napi_get_buffer_info(s.env, plain_uint8, &raw, &raw_length), napi_invalid_arg);

  napi_value plain_arraybuffer = nullptr;
  ASSERT_EQ(napi_get_named_property(s.env, global, "plainArrayBuffer", &plain_arraybuffer),
            napi_ok);
  bool plain_arraybuffer_is_buffer = true;
  ASSERT_EQ(napi_is_buffer(s.env, plain_arraybuffer, &plain_arraybuffer_is_buffer), napi_ok);
  EXPECT_FALSE(plain_arraybuffer_is_buffer);

  ASSERT_TRUE(RunScript(s, R"JS(
function FakeBuffer() {}
FakeBuffer.prototype = Uint8Array.prototype;
globalThis.Buffer = FakeBuffer;
globalThis.fakePlainUint8Array = new Uint8Array([9, 10, 11]);
)JS",
                        "buffer-global-replacement"));
  expect_buffer_bytes("bufferFromString", abc, sizeof(abc));
  napi_value fake_plain_uint8 = nullptr;
  ASSERT_EQ(napi_get_named_property(s.env, global, "fakePlainUint8Array", &fake_plain_uint8),
            napi_ok);
  bool fake_plain_uint8_is_buffer = true;
  ASSERT_EQ(napi_is_buffer(s.env, fake_plain_uint8, &fake_plain_uint8_is_buffer), napi_ok);
  EXPECT_FALSE(fake_plain_uint8_is_buffer);
}

TEST_F(Test21General, NativeCreatedBuffersAdoptGlobalBufferPrototype) {
  EnvScope s(runtime_.get());
  ASSERT_TRUE(RunScript(s, R"JS(
class FastBuffer extends Uint8Array {}
globalThis.FastBuffer = FastBuffer;
)JS",
                        "native-buffer-setup"));

  napi_value global = nullptr;
  ASSERT_EQ(napi_get_global(s.env, &global), napi_ok);
  napi_value fast_buffer = nullptr;
  ASSERT_EQ(napi_get_named_property(s.env, global, "FastBuffer", &fast_buffer), napi_ok);

  auto expect_native_buffer_bytes = [&](napi_value value, const uint8_t* expected, size_t length) {
    bool is_buffer = false;
    ASSERT_EQ(napi_is_buffer(s.env, value, &is_buffer), napi_ok);
    EXPECT_TRUE(is_buffer);

    void* raw = nullptr;
    size_t raw_length = 0;
    ASSERT_EQ(napi_get_buffer_info(s.env, value, &raw, &raw_length), napi_ok);
    ASSERT_EQ(raw_length, length);
    if (length > 0) {
      ASSERT_NE(raw, nullptr);
      EXPECT_EQ(std::memcmp(raw, expected, length), 0);
    }
  };

  const uint8_t before_bytes[] = {7, 8, 9};
  napi_value native_before = nullptr;
  ASSERT_EQ(napi_create_buffer_copy(s.env,
                                    sizeof(before_bytes),
                                    before_bytes,
                                    nullptr,
                                    &native_before),
            napi_ok);
  expect_native_buffer_bytes(native_before, before_bytes, sizeof(before_bytes));

  ASSERT_TRUE(RunScript(s, R"JS(
function Buffer() {}
Buffer.prototype = FastBuffer.prototype;
globalThis.Buffer = Buffer;
)JS",
                        "native-buffer-global-setup"));
  expect_native_buffer_bytes(native_before, before_bytes, sizeof(before_bytes));
  bool native_before_instanceof = false;
  ASSERT_EQ(napi_instanceof(s.env, native_before, fast_buffer, &native_before_instanceof),
            napi_ok);
  EXPECT_TRUE(native_before_instanceof);

  const uint8_t after_bytes[] = {10, 11, 12};
  napi_value native_after = nullptr;
  ASSERT_EQ(napi_create_buffer_copy(s.env,
                                    sizeof(after_bytes),
                                    after_bytes,
                                    nullptr,
                                    &native_after),
            napi_ok);
  expect_native_buffer_bytes(native_after, after_bytes, sizeof(after_bytes));
  bool native_after_instanceof = false;
  ASSERT_EQ(napi_instanceof(s.env, native_after, fast_buffer, &native_after_instanceof),
            napi_ok);
  EXPECT_TRUE(native_after_instanceof);
}
#endif
