// Many envs alive at once, each on its own thread: every isolate has its own
// cage and code range, and runs code compiled into it while all others exist.
// Nothing here depends on how fast an env runs.
#include <atomic>
#include <cstdio>
#include <latch>
#include <string>
#include <thread>
#include <vector>

#include <v8.h>

#include "js_native_api.h"
#include "unofficial_napi.h"

namespace {

// Less than 64: kScript writes it as one byte of WebAssembly.
constexpr int kEnvs = 24;

// Allocates, and runs compiled JavaScript, a compiled regular expression and
// compiled WebAssembly. SEED differs between the envs, also in the WebAssembly:
// V8 compiles equal modules once.
constexpr char kScript[] = R"JS(
  const kept = Array.from({length: 50000}, (_, i) => ({value: i + SEED}));
  function sum(list) {
    let total = 0;
    for (const item of list) total += item.value;
    return total;
  }
  let total = 0;
  for (let i = 0; i < 20; ++i) total = sum(kept);
  let digits = '';
  for (let i = 0; i < 20; ++i) digits = /^(\d+)-([a-z]+)$/.exec(SEED + '-abc')[1];
  const add = new WebAssembly.Instance(new WebAssembly.Module(new Uint8Array([
    0, 97, 115, 109, 1, 0, 0, 0, 1, 6, 1, 96, 1, 127, 1, 127, 3, 2, 1, 0,
    7, 7, 1, 3, 97, 100, 100, 0, 0, 10, 9, 1, 7, 0, 32, 0, 65, SEED, 106, 11,
  ]))).exports.add;
  total === 50000 * 49999 / 2 + 50000 * SEED && digits === String(SEED) &&
      add(1) === SEED + 1;
)JS";

bool RunScript(napi_env env, int seed) {
  std::string source = "{ const SEED = " + std::to_string(seed) + ";" + kScript + "}";
  napi_value script = nullptr;
  napi_value result = nullptr;
  bool passed = false;
  return napi_create_string_utf8(env, source.c_str(), source.size(), &script) == napi_ok &&
         napi_run_script(env, script, &result) == napi_ok &&
         napi_get_value_bool(env, result, &passed) == napi_ok && passed;
}

}  // namespace

int main() {
  unofficial_napi_runtime_options runtime{};
  runtime.size = sizeof(runtime);
  runtime.version = UNOFFICIAL_NAPI_RUNTIME_OPTIONS_VERSION;
  if (unofficial_napi_configure_runtime(&runtime) != napi_ok) {
    std::fprintf(stderr, "could not configure the runtime\n");
    return 1;
  }

  if (!v8::IsolateGroup::CanCreateNewGroups()) {
    std::fprintf(stderr, "this V8 has one cage for all isolates\n");
    return 1;
  }

  std::atomic<int> created{0};
  std::atomic<int> ran{0};
  std::atomic<int> released{0};
  std::latch all_created(kEnvs);
  std::latch all_ran(kEnvs);
  std::vector<std::thread> threads;
  for (int i = 0; i < kEnvs; ++i) {
    threads.emplace_back([&, i] {
      unofficial_napi_env_create_options options{};
      options.size = sizeof(options);
      options.version = UNOFFICIAL_NAPI_ENV_CREATE_OPTIONS_VERSION;
      napi_env env = nullptr;
      unofficial_napi_env_owner owner = nullptr;
      const bool ok = unofficial_napi_create_env(8, &options, &env, &owner) == napi_ok;
      if (ok) ++created;
      all_created.arrive_and_wait();
      napi_handle_scope scope = nullptr;
      if (ok && napi_open_handle_scope(env, &scope) == napi_ok) {
        if (RunScript(env, i + 1)) ++ran;
        napi_close_handle_scope(env, scope);
      }
      all_ran.arrive_and_wait();
      if (ok && unofficial_napi_release_env(owner, nullptr) == napi_ok) ++released;
    });
  }
  for (std::thread& thread : threads) thread.join();
  if (created != kEnvs || ran != kEnvs || released != kEnvs) {
    std::fprintf(stderr, "of %d envs %d were created, %d ran and %d were released\n", kEnvs,
                 created.load(), ran.load(), released.load());
    return 1;
  }
  return 0;
}
