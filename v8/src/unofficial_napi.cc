#include "unofficial_napi.h"

#include <algorithm>
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <ctime>
#include <thread>
#include <cstdio>
#include <cstdlib>
#include <cstdint>
#include <cstring>
#include <memory>
#include <limits>
#include <mutex>
#include <new>
#include <optional>
#include <random>
#include <sstream>
#include <unordered_map>
#include <vector>

#if defined(_WIN32)
// windows.h would otherwise define min and max macros, which break the
// std::min and std::numeric_limits<...>::max() calls below.
#ifndef NOMINMAX
#define NOMINMAX
#endif
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <windows.h>
#else
#include <sys/mman.h>
#endif

#include <libplatform/libplatform.h>
#include <v8.h>
#include <v8-profiler.h>

#include "internal/napi_env_cpu_profile.h"
#include "internal/napi_v8_env.h"
#include "internal/napi_serdes_context.h"
#include "internal/napi_wasm_policy.h"
#include "internal/unofficial_napi_bridge.h"
#include "napi_testing.h"
#include "unofficial_napi_error_utils.h"
#include "edge_v8_platform.h"

struct unofficial_napi_profile__ {
  unofficial_napi_profile_kind kind = unofficial_napi_profile_cpu;
  uint32_t provider_id = 0;
};

namespace {

// The brand and reusable template belong to the engine's agent. A private
// key made by New cannot be forged through create_private_symbol/ForApi.
v8::Local<v8::Private> TrustedScriptKey(v8::Isolate* isolate) {
  auto* agent = napi_agent__::From(isolate);
  return agent != nullptr ? agent->trusted_script_key.Get(isolate) : v8::Local<v8::Private>();
}

v8::MaybeLocal<v8::String> TrustedScriptSource(v8::Local<v8::Context> context,
                                             v8::Local<v8::Value> value) {
  auto* isolate = v8::Isolate::GetCurrent();
  if (!value->IsObject() || value->IsProxy()) return {};
  auto object = value.As<v8::Object>();
  auto key = TrustedScriptKey(isolate);
  v8::Local<v8::Value> source;
  if (key.IsEmpty() || !object->IsCodeLike(isolate) ||
      !object->GetPrivate(context, key).ToLocal(&source) || !source->IsString()) return {};
  return source.As<v8::String>();
}

v8::ModifyCodeGenerationFromStringsResult TrustedCodeGeneration(
    v8::Local<v8::Context> context, v8::Local<v8::Value> source, bool) {
  v8::ModifyCodeGenerationFromStringsResult result;
  v8::Local<v8::String> trusted;
  if (TrustedScriptSource(context, source).ToLocal(&trusted)) {
    result.codegen_allowed = context->IsCodeGenerationFromStringsAllowed();
    if (result.codegen_allowed) result.modified_source = trusted;
  } else {
    // eval(non-string) must return its argument unchanged, including when
    // string codegen is disabled. Never stringify an unbranded object here.
    result.codegen_allowed = !source->IsString() ||
                             context->IsCodeGenerationFromStringsAllowed();
  }
  return result;
}

void TrustedScriptToString(const v8::FunctionCallbackInfo<v8::Value>& info) {
  v8::Local<v8::String> source;
  if (TrustedScriptSource(info.GetIsolate()->GetCurrentContext(), info.This()).ToLocal(&source)) {
    info.GetReturnValue().Set(source);
  } else {
    info.GetIsolate()->ThrowException(v8::Exception::TypeError(
        v8::String::NewFromUtf8Literal(info.GetIsolate(), "Illegal TrustedScript invocation")));
  }
}

struct SharedRuntime {
  std::unique_ptr<EdgeV8Platform> platform;
  std::string engine_flags;
  uint32_t refcount = 0;
  // V8 started with kManagedV8Flags, so instance lanes can be used.
  bool managed = false;
  // Host WebAssembly limits (snapi_v8_configure_wasm_engine), applied when
  // the runtime is configured.
  bool has_wasm_engine = false;
  snapi_v8_wasm_engine_config wasm_engine{};
};

// Set by an embedder that builds managed imports, before or after the runtime
// starts (snapi_v8_use_managed_runtime).
std::atomic<bool> g_managed_runtime_requested{false};

// V8 flags of a process that runs instances on their own lanes. A lane only
// keeps an instance's background work apart if no V8 state shared between
// isolates posts work. Every isolate of this build shares one isolate group
// (it can't create private ones), and V8 shares:
// - TurboFan's concurrent compiles: one queue and one job per group, so a
//   worker posted by one instance would run another's compiles on its lane,
//   and a stopped lane would strand the job for all. --no-concurrent-
//   recompilation also turns off concurrent Maglev, which is per isolate:
//   both compile on the isolate's own thread, during its JS. The stress and
//   builtin-generation flags would start the shared job again.
// - The page pool: pages one isolate frees are kept for any other, and a
//   group-wide release task reposts itself on whichever lane ran it. This
//   build creates the pool whatever --memory-pool says (pointer compression
//   without the sandbox), so: no release task (a zero timeout; V8 then frees
//   an isolate's pooled pages at each of its full GCs, on its own thread), no
//   pages handed to another isolate at teardown, and no pooled zone memory
//   (--no-memory-pool turns off --managed-zone-memory).
// - Compiled wasm modules (the process-wide native module cache): instances
//   compiling the same bytes share one module and its compile jobs, whose
//   workers would run on whichever instance's lane tiered it up last, and
//   one compile can block another instance's.
// It also applies EdgeJS's fixed defaults (kGuestDefaultV8Flags): guests of a
// managed process cannot set flags (snapi_private_configure_guest_runtime),
// and EdgeJS relies on these. They are applied after the embedder's flags. V8
// applies flag implications at initialization, so the embedder must not pass
// flags that imply any of these back on.
constexpr char kManagedV8Flags[] =
    "--js-source-phase-imports --harmony-import-attributes "
    "--no-concurrent-recompilation --no-stress-concurrent-inlining "
    "--no-concurrent-builtin-generation --no-memory-pool --memory-pool-timeout=0 "
    "--no-memory-pool-share-memory-on-teardown --no-wasm-native-module-cache";

// The flags EdgeJS passes by default before it creates an env, in the forms
// it builds them. A guest of a managed process may request these, and only
// these: managed V8 starts with them.
bool IsGuestDefaultV8Flags(const char* flags, size_t length) {
  static constexpr const char* kAccepted[] = {
      "",
      "--js-source-phase-imports",
      "--harmony-import-attributes",
      "--js-source-phase-imports --harmony-import-attributes",
  };
  if (length > 0 && flags == nullptr) return false;
  for (const char* accepted : kAccepted) {
    if (std::strlen(accepted) == length &&
        (length == 0 || std::memcmp(accepted, flags, length) == 0)) {
      return true;
    }
  }
  return false;
}

class TrackingArrayBufferAllocator;

// See NapiV8SetIsolateEntryHook.
std::atomic<NapiV8IsolateEntryHook> g_isolate_entry_hook{nullptr};

// The owner handle (unofficial_napi_env_owner): the isolate, its agent and
// the scopes that keep the principal context entered.
struct UnofficialEnvScope {
  v8::Isolate* isolate = nullptr;
  std::shared_ptr<TrackingArrayBufferAllocator> allocator;
  std::optional<v8::Isolate::Scope> isolate_scope;
  std::optional<v8::HandleScope> handle_scope;
  std::unique_ptr<napi_agent__> agent;
  std::optional<v8::Global<v8::Context>> context;
  std::optional<v8::Context::Scope> context_scope;
  napi_env env = nullptr;
  // Set while unofficial_napi_release_env runs for this owner.
  bool releasing = false;
  // Set when NAPI_V8_CPU_PROFILE_DIR asks for this env's CPU profile.
  std::unique_ptr<v8impl::detail::env_cpu_profile::State> cpu_profile;

  explicit UnofficialEnvScope(
      v8::Isolate* isolate_in,
      std::shared_ptr<TrackingArrayBufferAllocator> allocator_in)
      : isolate(isolate_in), allocator(std::move(allocator_in)) {
    if (NapiV8IsolateEntryHook hook = g_isolate_entry_hook.load(std::memory_order_acquire)) {
      hook();
    }
    isolate_scope.emplace(isolate_in);
    handle_scope.emplace(isolate_in);
  }

  ~UnofficialEnvScope() {
    agent.reset();
    if (context.has_value()) {
      context->Reset();
    }
    context_scope.reset();
    handle_scope.reset();
    isolate_scope.reset();
  }
};

struct PrepareStackTraceContextCallback {
  v8::Global<v8::Context> context;
  v8::Global<v8::Function> callback;
};

struct PrepareStackTraceState {
  v8::Global<v8::Function> principal_callback;
  std::vector<PrepareStackTraceContextCallback> context_callbacks;
};

std::mutex g_runtime_mu;
// Deliberately heap-allocated and never freed: process exit (std::process::exit
// in the wasmer CLI, or exit() in any embedder) runs static destructors on the
// main thread while env teardown may still be running on another thread.
// Destroying the platform / these registries in that window is a use-after-free
// for the teardown thread (Isolate::Delete touches the platform's page
// allocator and tracing controller). The OS reclaims everything at _exit.
SharedRuntime& g_runtime = *new SharedRuntime();
std::unordered_map<napi_env, PrepareStackTraceState>& g_prepare_stack_trace_callbacks =
    *new std::unordered_map<napi_env, PrepareStackTraceState>();

struct InterruptRequest {
  napi_env env = nullptr;
  unofficial_napi_interrupt_callback callback = nullptr;
  void* data = nullptr;
};

class StringOutputStream final : public v8::OutputStream {
 public:
  WriteResult WriteAsciiChunk(char* data, int size) override {
    if (data != nullptr && size > 0) output_.append(data, size);
    return kContinue;
  }

  void EndOfStream() override {}

  std::string TakeOutput() { return std::move(output_); }

 private:
  std::string output_;
};

// An ArrayBuffer over memory the provider owns. V8's deleter frees it as V8
// collects the buffer: it needs no env, so it does not wait for the env's
// thread like a user finalizer, nor run at the env's release while the
// buffer may still be in use. Frees `data` itself on failure.
napi_status CreateOwnedArrayBuffer(napi_env env,
                                   void* data,
                                   size_t length,
                                   v8::BackingStore::DeleterCallback deleter,
                                   void* deleter_data,
                                   napi_value* result) {
  std::unique_ptr<v8::BackingStore> backing =
      v8::ArrayBuffer::NewBackingStore(data, length, deleter, deleter_data);
  if (!backing) {
    deleter(data, length, deleter_data);
    return napi_generic_failure;
  }
  *result = napi_v8_wrap_value(env, v8::ArrayBuffer::New(env->isolate, std::move(backing)));
  return *result == nullptr ? napi_generic_failure : napi_ok;
}

napi_status CreateExternalUtf8Bytes(napi_env env,
                                    std::string&& bytes,
                                    napi_value* result) {
  if (env == nullptr || result == nullptr) return napi_invalid_arg;
  auto* owner = new (std::nothrow) std::string(std::move(bytes));
  if (owner == nullptr) return napi_generic_failure;
  if (owner->empty()) {
    delete owner;
    napi_value arraybuffer = nullptr;
    napi_status status = napi_create_arraybuffer(env, 0, nullptr, &arraybuffer);
    if (status != napi_ok) return status;
    return napi_create_typedarray(
        env, napi_uint8_array, 0, arraybuffer, 0, result);
  }
  const size_t size = owner->size();
  napi_value arraybuffer = nullptr;
  napi_status status = CreateOwnedArrayBuffer(
      env,
      owner->data(),
      size,
      [](void*, size_t, void* deleter_data) {
        delete static_cast<std::string*>(deleter_data);
      },
      owner,
      &arraybuffer);
  if (status != napi_ok) return status;
  return napi_create_typedarray(
      env, napi_uint8_array, size, arraybuffer, 0, result);
}

void DisposeProfilers(napi_agent__* agent) {
  if (agent == nullptr || agent->isolate == nullptr) return;
  bool heap_profile_started = false;
  for (unofficial_napi_profile profile_session : agent->active_profiles) {
    if (profile_session == nullptr) continue;
    if (profile_session->kind == unofficial_napi_profile_cpu &&
        agent->cpu_profiler != nullptr) {
      if (v8::CpuProfile* profile =
              agent->cpu_profiler->Stop(profile_session->provider_id)) {
        profile->Delete();
      }
    } else if (profile_session->kind == unofficial_napi_profile_heap) {
      heap_profile_started = true;
    }
    delete profile_session;
  }
  agent->active_profiles.clear();
  if (heap_profile_started) {
    agent->isolate->GetHeapProfiler()->StopSamplingHeapProfiler();
  }
  if (agent->cpu_profiler != nullptr) {
    agent->cpu_profiler->Dispose();
    agent->cpu_profiler = nullptr;
  }
}

uint64_t GenerateHashSeed() {
  try {
    std::random_device random_device;
    const uint64_t high = static_cast<uint64_t>(random_device());
    const uint64_t low = static_cast<uint64_t>(random_device());
    const auto now = std::chrono::steady_clock::now().time_since_epoch();
    const uint64_t monotonic_ticks = static_cast<uint64_t>(
        std::chrono::duration_cast<std::chrono::nanoseconds>(now).count());
    const uint64_t mixed = (high << 32) ^ low ^ monotonic_ticks;
    if (mixed != 0) return mixed;
  } catch (...) {
    // Fall back below if entropy is unavailable in this runtime.
  }
  return 1;
}

void AppendEscapedJsonString(std::string* out, std::string_view input) {
  if (out == nullptr) return;
  out->push_back('"');
  for (unsigned char ch : input) {
    switch (ch) {
      case '"':
        out->append("\\\"");
        break;
      case '\\':
        out->append("\\\\");
        break;
      case '\b':
        out->append("\\b");
        break;
      case '\f':
        out->append("\\f");
        break;
      case '\n':
        out->append("\\n");
        break;
      case '\r':
        out->append("\\r");
        break;
      case '\t':
        out->append("\\t");
        break;
      default:
        if (ch < 0x20) {
          char buffer[7];
          std::snprintf(buffer, sizeof(buffer), "\\u%04x", ch);
          out->append(buffer);
        } else {
          out->push_back(static_cast<char>(ch));
        }
    }
  }
  out->push_back('"');
}

template <typename T>
void AppendJsonNumber(std::string* out, T value) {
  if (out == nullptr) return;
  std::ostringstream stream;
  stream << value;
  out->append(stream.str());
}

void BuildHeapProfileNode(v8::Isolate* isolate,
                          const v8::AllocationProfile::Node* profile_node,
                          std::string* out) {
  if (out == nullptr) return;
  size_t self_size = 0;
  for (const auto& allocation : profile_node->allocations) {
    self_size += allocation.size * allocation.count;
  }

  out->push_back('{');
  out->append("\"selfSize\":");
  AppendJsonNumber(out, self_size);
  out->append(",\"id\":");
  AppendJsonNumber(out, profile_node->node_id);
  out->append(",\"callFrame\":{");
  out->append("\"scriptId\":");
  AppendJsonNumber(out, profile_node->script_id);
  out->append(",\"lineNumber\":");
  AppendJsonNumber(out, profile_node->line_number - 1);
  out->append(",\"columnNumber\":");
  AppendJsonNumber(out, profile_node->column_number - 1);
  v8::String::Utf8Value fn_name(isolate, profile_node->name);
  v8::String::Utf8Value script_name(isolate, profile_node->script_name);
  out->append(",\"functionName\":");
  AppendEscapedJsonString(out, *fn_name ? *fn_name : "");
  out->append(",\"url\":");
  AppendEscapedJsonString(out, *script_name ? *script_name : "");
  out->append("},\"children\":[");
  bool first = true;
  for (const auto* child : profile_node->children) {
    if (!first) out->push_back(',');
    BuildHeapProfileNode(isolate, child, out);
    first = false;
  }
  out->append("]}");
}

bool SerializeHeapProfile(v8::Isolate* isolate, std::string* out) {
  if (isolate == nullptr || out == nullptr) return false;
  v8::HeapProfiler* profiler = isolate->GetHeapProfiler();
  std::unique_ptr<v8::AllocationProfile> profile(profiler->GetAllocationProfile());
  if (!profile) return false;

  out->clear();
  out->append("{\"samples\":[");
  bool first = true;
  for (const auto& sample : profile->GetSamples()) {
    if (!first) out->push_back(',');
    out->append("{\"size\":");
    AppendJsonNumber(out, sample.size * sample.count);
    out->append(",\"nodeId\":");
    AppendJsonNumber(out, sample.node_id);
    out->append(",\"ordinal\":");
    AppendJsonNumber(out, static_cast<double>(sample.sample_id));
    out->push_back('}');
    first = false;
  }
  out->append("],\"head\":");
  BuildHeapProfileNode(isolate, profile->GetRootNode(), out);
  out->push_back('}');
  return true;
}

void ResetPrepareStackTraceState(PrepareStackTraceState* state) {
  if (state == nullptr) return;
  state->principal_callback.Reset();
  for (auto& entry : state->context_callbacks) {
    entry.context.Reset();
    entry.callback.Reset();
  }
  state->context_callbacks.clear();
}

v8::Local<v8::Function> LookupPrepareStackTraceCallback(napi_env env,
                                                        v8::Local<v8::Context> context) {
  if (env == nullptr || env->isolate == nullptr || context.IsEmpty()) {
    return v8::Local<v8::Function>();
  }

  auto state_it = g_prepare_stack_trace_callbacks.find(env);
  if (state_it == g_prepare_stack_trace_callbacks.end()) {
    return v8::Local<v8::Function>();
  }

  PrepareStackTraceState& state = state_it->second;
  v8::Local<v8::Context> principal_context = env->main_context();
  const bool use_principal_callback =
      !principal_context.IsEmpty() &&
      (context == principal_context || NapiV8IsContextifyContext(env, context));

  if (use_principal_callback) {
    return state.principal_callback.Get(env->isolate);
  }

  for (const auto& entry : state.context_callbacks) {
    v8::Local<v8::Context> candidate = entry.context.Get(env->isolate);
    if (!candidate.IsEmpty() && candidate == context) {
      return entry.callback.Get(env->isolate);
    }
  }

  return state.principal_callback.Get(env->isolate);
}

v8::MaybeLocal<v8::Value> NapiPrepareStackTraceCallback(v8::Local<v8::Context> context,
                                                        v8::Local<v8::Value> exception,
                                                        v8::Local<v8::Array> trace) {
  napi_agent__* agent = napi_agent__::From(v8::Isolate::GetCurrent());
  napi_env env = agent != nullptr ? agent->principal_env : nullptr;
  if (env == nullptr) {
    return exception->ToString(context);
  }

  v8::Local<v8::Function> callback;
  {
    std::lock_guard<std::mutex> lock(g_runtime_mu);
    callback = LookupPrepareStackTraceCallback(env, context);
  }

  if (callback.IsEmpty()) {
    return exception->ToString(context);
  }

  v8::TryCatch try_catch(v8::Isolate::GetCurrent());
  v8::Local<v8::Value> argv[3] = {
      context->Global(),
      exception,
      trace,
  };
  v8::MaybeLocal<v8::Value> result =
      callback->Call(context, v8::Undefined(v8::Isolate::GetCurrent()), 3, argv);
  if (try_catch.HasCaught() && !try_catch.HasTerminated()) {
    try_catch.ReThrow();
  }
  return result;
}

bool IsEnvThreadEntered(napi_env env) {
  return env != nullptr && env->isolate != nullptr && v8::Isolate::GetCurrent() == env->isolate;
}

// NAPI_V8_CPU_PROFILE_DIR (internal/napi_env_cpu_profile.h). Returns the
// session when one started. A session that can't start is recorded here and
// nothing is returned, as when the variable is unset or empty.
std::unique_ptr<v8impl::detail::env_cpu_profile::State> StartEnvCPUProfile(napi_env env) {
  using namespace v8impl::detail::env_cpu_profile;
  // A managed process runs applications of many tenants: an operator's
  // variable must not profile whichever env comes first, write its function
  // names and URLs to a shared directory, or start a sampling thread. Nor
  // may it profile a budgeted application in any process: explicit
  // profiling is refused for it too.
  if (g_managed_runtime_requested.load(std::memory_order_acquire)) return nullptr;
  if (env->agent != nullptr && env->agent->resource_limits) return nullptr;
  const char* directory = std::getenv(kDirectoryVariable);
  if (directory == nullptr || directory[0] == '\0') return nullptr;
  static std::atomic<uint64_t> attempted{0};
  const uint64_t ordinal = attempted.fetch_add(1, std::memory_order_relaxed) + 1;
  // Only the first env past the limit says so.
  if (ordinal > kMaxSessions + 1) return nullptr;
  auto state = std::make_unique<State>();
  state->ordinal = static_cast<unsigned>(ordinal);
  auto refuse = [&state](const char* status) -> std::unique_ptr<State> {
    state->status = status;
    Record(*state);
    return nullptr;
  };
  if (ordinal > kMaxSessions) return refuse("session_limit_reached");
#if NAPI_V8_ENV_CPU_PROFILE_POSIX
  if (!Open(*state, directory)) return refuse(state->status);
  if (!IsEnvThreadEntered(env)) return refuse("start_wrong_thread");
  napi_agent__* agent = env->agent;
  if (agent->cpu_profiler == nullptr) {
    agent->cpu_profiler = v8::CpuProfiler::New(env->isolate);
  }
  v8::CpuProfiler* profiler = agent->cpu_profiler;
  if (profiler == nullptr) return refuse("profiler_allocation_failed");
  auto session = std::make_unique<unofficial_napi_profile__>();
  state->start_begin_ns = NowNs();
  const v8::CpuProfilingResult started = profiler->Start(
      v8::CpuProfilingOptions{v8::CpuProfilingMode::kLeafNodeLineNumbers, kMaxSamples});
  state->start_end_ns = NowNs();
  if (started.status != v8::CpuProfilingStatus::kStarted) {
    return refuse("profiler_start_failed");
  }
  session->kind = unofficial_napi_profile_cpu;
  session->provider_id = static_cast<uint32_t>(started.id);
  state->session = session.get();
  // Listed with the env's other sessions, so env teardown stops it if
  // FinishEnvCPUProfile can't.
  agent->active_profiles.push_back(session.release());
  state->status = "recording";
  state->cleanup = "pending";
  return state;
#else
  (void)env;
  (void)directory;
  return refuse("unsupported_host_platform");
#endif
}

// Stops the env's session, writes its profile, and records how it went. Runs
// before the env is torn down, on the thread that releases it.
void FinishEnvCPUProfile(napi_env env,
                         std::unique_ptr<v8impl::detail::env_cpu_profile::State> state) {
  using namespace v8impl::detail::env_cpu_profile;
  if (state == nullptr) return;
  // Like unofficial_napi_profile_stop, this needs the env's isolate to be the
  // thread's current one. It may not be when envs on one thread are released
  // out of reverse creation order: releasing an env restores the isolate that
  // was current when it was created. (That order isn't supported anyway: V8's
  // Isolate::Exit then reads an isolate that was already disposed.) The
  // session then stays listed with the env's, and env teardown stops and
  // frees it like any session left running.
  if (state->owner != std::this_thread::get_id() || !IsEnvThreadEntered(env)) {
    state->status = state->owner != std::this_thread::get_id() ? "stop_wrong_thread"
                                                               : "stop_isolate_not_current";
    state->cleanup = "left_to_env_teardown";
    Record(*state);
    return;
  }
  v8::CpuProfiler* profiler = nullptr;
  {
    napi_agent__* agent = env->agent;
    auto& sessions = agent->active_profiles;
    auto session = std::find(sessions.begin(), sessions.end(), state->session);
    if (session != sessions.end() && agent->cpu_profiler != nullptr) {
      sessions.erase(session);
      profiler = agent->cpu_profiler;
    }
  }
  if (profiler == nullptr) {
    // Not listed any more: whoever removed it owns it, so it is neither
    // stopped nor freed here.
    state->session = nullptr;
    state->status = "session_missing";
    state->cleanup = "not_owned";
    Record(*state);
    return;
  }
  state->stop_begin_ns = NowNs();
  v8::CpuProfile* profile = profiler->Stop(state->session->provider_id);
  state->stop_end_ns = NowNs();
  delete state->session;
  state->session = nullptr;
  state->cleanup = "stopped";
  if (profile == nullptr) {
    state->status = "profile_stop_failed";
    Record(*state);
    return;
  }
  state->samples = profile->GetSamplesCount();
  state->profile_start_us = profile->GetStartTime();
  state->profile_end_us = profile->GetEndTime();
  // A profile that reached the cap may have dropped samples, even if none
  // arrived after it: it is written, but not marked valid.
  state->sample_limit =
      state->samples < 0 || static_cast<unsigned>(state->samples) >= kMaxSamples;
  Stream stream;
  const char* export_error = ExportProfile(profile, env->isolate, stream, &state->nodes);
  profile->Delete();
  state->byte_limit = stream.truncated;
  if (stream.truncated) {
    state->status = "byte_limit_reached";
  } else if (export_error != nullptr) {
    state->status = export_error;
  } else if (!stream.complete) {
    state->status = "export_incomplete";
  } else {
    state->status = state->sample_limit ? "sample_limit_reached" : "complete";
#if NAPI_V8_ENV_CPU_PROFILE_POSIX
    if (WriteAll(state->profile_fd, stream.bytes, &state->io_errno)) {
      state->output_bytes = stream.bytes.size();
      state->valid = !state->sample_limit;
    } else {
      state->status = "profile_write_failed";
    }
#endif
  }
  Record(*state);
}

size_t NearHeapLimitCallback(void* raw_agent,
                             size_t current_heap_limit,
                             size_t initial_heap_limit) {
  auto* agent = static_cast<napi_agent__*>(raw_agent);
  if (agent == nullptr || agent->near_heap_limit_callback == nullptr) {
    return current_heap_limit;
  }
  return agent->near_heap_limit_callback(agent->principal_env,
                                         agent->near_heap_limit_data,
                                         current_heap_limit,
                                         initial_heap_limit);
}

// Rust-exported guest-heap hooks (see guest_heap.rs). When a guest-heap
// context is installed, every V8 backing store is allocated inside the guest's
// linear memory so guest and host share buffer bytes directly. `free` returns
// nonzero when it owned (and handled) the pointer; zero means the allocation
// predates the context (mixed provenance) and must go to the legacy backing
// allocator. Weak fallbacks keep embedders without the Rust host (e.g. the
// native edgejs build) linking; no context is ever installed there.
extern "C" __attribute__((weak)) void* napi_host_guest_heap_alloc(
    const void* /*ctx*/, size_t /*length*/, int /*zero*/) {
  return nullptr;
}
extern "C" __attribute__((weak)) int napi_host_guest_heap_free(
    const void* /*ctx*/, void* /*data*/, size_t /*length*/) {
  return 0;
}
extern "C" __attribute__((weak)) void napi_host_guest_heap_release(
    void* /*ctx*/) {}

class TrackingArrayBufferAllocator final : public v8::ArrayBuffer::Allocator {
 public:
  TrackingArrayBufferAllocator()
      : backing_(v8::ArrayBuffer::Allocator::NewDefaultAllocator()) {}

  ~TrackingArrayBufferAllocator() override {
    unofficial_napi_guest_heap guest_heap =
        guest_heap_.load(std::memory_order_acquire);
    if (guest_heap != nullptr) {
      napi_host_guest_heap_release(guest_heap);
    }
    delete backing_;
  }

  void* Allocate(size_t length) override { return AllocateImpl(length, true); }

  void* AllocateUninitialized(size_t length) override {
    return AllocateImpl(length, false);
  }

  void Free(void* data, size_t length) override {
    unofficial_napi_guest_heap guest_heap =
        guest_heap_.load(std::memory_order_acquire);
    if (guest_heap != nullptr && data != nullptr &&
        napi_host_guest_heap_free(guest_heap, data, length) != 0) {
      // Guest-heap provenance: no external-budget uncharge (those bytes were
      // never charged; they are wasm linear memory).
      total_mem_usage_.fetch_sub(length, std::memory_order_relaxed);
      return;
    }
    if (data != nullptr) {
      total_mem_usage_.fetch_sub(length, std::memory_order_relaxed);
    }
    if (data != nullptr && IsLargeBackingStore(length)) {
      FreeLargeBackingStore(data, length);
      return;
    }
    if (backing_ != nullptr) {
      backing_->Free(data, length);
    }
  }

  size_t MaxAllocationSize() const override {
    size_t backing_max = backing_ != nullptr
                             ? backing_->MaxAllocationSize()
                             : v8::ArrayBuffer::Allocator::MaxAllocationSize();
    if (guest_heap_.load(std::memory_order_acquire) != nullptr) {
      // Guest-heap backing stores live in a 32-bit address space.
      constexpr size_t kGuestHeapMax = 0x7fff0000u;
      return backing_max < kGuestHeapMax ? backing_max : kGuestHeapMax;
    }
    return backing_max;
  }

  v8::PageAllocator* GetPageAllocator() override {
    return backing_ != nullptr ? backing_->GetPageAllocator() : nullptr;
  }

  uint64_t total_mem_usage() const {
    return total_mem_usage_.load(std::memory_order_relaxed);
  }

  // Install the guest-heap context: from now on every backing store is
  // allocated inside the guest's linear memory. Ownership transfers to the
  // allocator, which releases it in its destructor.
  void set_guest_heap(unofficial_napi_guest_heap guest_heap) {
    guest_heap_.store(guest_heap, std::memory_order_release);
  }

 private:
  void* AllocateImpl(size_t length, bool zeroed) {
    unofficial_napi_guest_heap guest_heap =
        guest_heap_.load(std::memory_order_acquire);
    if (guest_heap != nullptr) {
      // Guest-heap path. The claimed pages are already charged as wasm linear
      // memory, so the external budget is deliberately not consulted. On
      // failure return null (V8 throws RangeError); never fall back to host
      // memory, which the guest could not address.
      void* data = napi_host_guest_heap_alloc(
          guest_heap, length, zeroed ? 1 : 0);
      if (data != nullptr) {
        total_mem_usage_.fetch_add(length, std::memory_order_relaxed);
      }
      return data;
    }
    // No guest-heap context: this is the native (non-guest) embedder, which
    // has no budget concept for this allocator. Plain host allocation.
    void* data = nullptr;
    if (IsLargeBackingStore(length)) {
      data = AllocateLargeBackingStore(length);
    } else if (backing_ != nullptr) {
      data = zeroed ? backing_->Allocate(length)
                    : backing_->AllocateUninitialized(length);
    }
    if (data != nullptr) {
      total_mem_usage_.fetch_add(length, std::memory_order_relaxed);
    }
    return data;
  }

  // Large backing stores come straight from the OS, zeroed, and fail with
  // null: V8 then throws a RangeError. The prebuilt V8 replaces the process's
  // malloc with PartitionAlloc, whose calloc (behind the default allocator)
  // aborts the process on a request it cannot serve instead of returning
  // null, so new ArrayBuffer(2 ** 32) would crash. Free gets the length the
  // store was allocated with, which picks the same path.
  //
  // Not with the V8 sandbox: backing stores must then lie inside the
  // sandbox's reserved address space (V8 checks), which only the default
  // allocator allocates from, and it does not go through malloc.
#if defined(V8_ENABLE_SANDBOX)
  static bool IsLargeBackingStore(size_t /*length*/) { return false; }
#else
  static constexpr size_t kLargeBackingStore = size_t{1} << 20;

  static bool IsLargeBackingStore(size_t length) { return length >= kLargeBackingStore; }
#endif

  static void* AllocateLargeBackingStore(size_t length) {
#if defined(_WIN32)
    return VirtualAlloc(nullptr, length, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
#else
    void* data = mmap(nullptr, length, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    return data == MAP_FAILED ? nullptr : data;
#endif
  }

  static void FreeLargeBackingStore(void* data, size_t length) {
#if defined(_WIN32)
    (void)length;
    VirtualFree(data, 0, MEM_RELEASE);
#else
    munmap(data, length);
#endif
  }

  v8::ArrayBuffer::Allocator* backing_ = nullptr;
  std::atomic<uint64_t> total_mem_usage_ {0};
  std::atomic<unofficial_napi_guest_heap> guest_heap_ {nullptr};
};

void ApplyNodeIsolateCreateParams(
    v8::Isolate::CreateParams* params,
    const unofficial_napi_env_create_options* options) {
  if (params == nullptr || options == nullptr) return;

  const uint64_t constrained_memory = options->constrained_memory;
  const uint64_t total_memory =
      constrained_memory > 0
          ? std::min<uint64_t>(options->total_memory, constrained_memory)
          : options->total_memory;
  if (total_memory > 0 &&
      params->constraints.max_old_generation_size_in_bytes() == 0) {
    params->constraints.ConfigureDefaults(total_memory, 0);
  }
}

v8::IsolateGroup GetOrCreateIsolateGroup() {
  if (v8::IsolateGroup::CanCreateNewGroups()) {
    return v8::IsolateGroup::Create();
  }
  return v8::IsolateGroup::GetDefault();
}

// EdgeV8Platform keys per-isolate state by address. Envs on different threads
// may create and release isolates at the same time, so a new isolate must not
// be allocated (possibly at a just-freed address) and registered while another
// isolate is between Dispose() and unregistration. Only construction and V8
// disposal take this lock: not execution, env teardown or the wait for the
// platform's pending tasks.
std::mutex g_isolate_lifecycle_mu;

// unofficial_napi_set_default_locale swaps ICU's process default locale
// under this, and a new isolate caches its default locale under it, so that
// it never caches another isolate's override. Taken after
// g_isolate_lifecycle_mu, never before it.
std::mutex g_locale_mu;

// The process time zone (unofficial_napi_set_process_time_zone). ICU's
// default zone is changed or re-detected under g_time_zone_mu.
std::mutex g_time_zone_mu;
// Bumped by each process time zone change; 0: never changed.
std::atomic<uint64_t> g_time_zone_generation{0};
// An override is in place: the environment's TZ is not re-detected.
bool g_time_zone_override = false;  // Guarded by g_time_zone_mu.

v8::Isolate* CreateIsolateForEnv(EdgeV8Platform* platform,
                                 const v8::Isolate::CreateParams& params) {
  std::lock_guard<std::mutex> lock(g_isolate_lifecycle_mu);
  v8::Isolate* isolate = v8::Isolate::Allocate(GetOrCreateIsolateGroup());
  if (isolate == nullptr) return nullptr;
  if (platform != nullptr && !platform->RegisterIsolate(isolate)) {
    isolate->Dispose();
    return nullptr;
  }
  {
    // Initialize caches ICU's default locale (V8's main-thread LocalIsolate
    // reads it): not while set_default_locale has it swapped. A V8 that
    // reads it lazily caches it here instead, under the same lock.
    std::lock_guard<std::mutex> locale_lock(g_locale_mu);
    v8::Isolate::Initialize(isolate, params);
    v8::Isolate::Scope scope(isolate);
    (void)isolate->GetDefaultLocale();
  }
  return isolate;
}

struct PlatformShutdownWaiter {
  std::mutex mutex;
  std::condition_variable cv;
  bool finished = false;
};

void OnPlatformShutdownFinished(void* data) {
  auto* waiter = static_cast<PlatformShutdownWaiter*>(data);
  if (waiter == nullptr) return;
  {
    std::lock_guard<std::mutex> lock(waiter->mutex);
    waiter->finished = true;
  }
  waiter->cv.notify_all();
}

void WaitForPlatformShutdown(PlatformShutdownWaiter* waiter,
                             void* /*shutdown_pump_handle*/) {
  if (waiter == nullptr) return;
  std::unique_lock<std::mutex> lock(waiter->mutex);
  while (!waiter->finished) {
    waiter->cv.wait_for(lock, std::chrono::milliseconds(1));
  }
}

void DisposeIsolateAndWait(EdgeV8Platform* platform,
                           v8::Isolate* isolate,
                           void* shutdown_pump_handle = nullptr) {
  if (isolate == nullptr) return;

  PlatformShutdownWaiter waiter;
  {
    std::lock_guard<std::mutex> lock(g_isolate_lifecycle_mu);
    if (platform != nullptr) {
      platform->AddIsolateFinishedCallback(
          isolate, OnPlatformShutdownFinished, &waiter);
      platform->DisposeIsolate(isolate);
    } else {
      waiter.finished = true;
      isolate->Dispose();
    }
  }
  WaitForPlatformShutdown(&waiter, shutdown_pump_handle);
}

void FatalErrorCallback(const char* location, const char* message) {
  napi_agent__* agent = napi_agent__::From(v8::Isolate::TryGetCurrent());
  if (agent == nullptr || agent->fatal_error_callback == nullptr) return;
  agent->fatal_error_callback(agent->principal_env, location, message);
}

void OOMErrorCallback(const char* location, const v8::OOMDetails& details) {
  napi_agent__* agent = napi_agent__::From(v8::Isolate::TryGetCurrent());
  if (agent == nullptr || agent->oom_error_callback == nullptr) return;
  agent->oom_error_callback(
      agent->principal_env, location, details.is_heap_oom, details.detail);
}

bool SameWasmEngineConfig(const snapi_v8_wasm_engine_config& a,
                          const snapi_v8_wasm_engine_config& b) {
  return a.max_memory_pages == b.max_memory_pages &&
         a.max_module_bytes == b.max_module_bytes &&
         a.max_functions == b.max_functions &&
         a.liftoff_only == b.liftoff_only &&
         a.max_table_size == b.max_table_size &&
         a.process_code_budget_bytes == b.process_code_budget_bytes;
}

// Built from validated numbers only: V8 ignores unknown or malformed flags
// silently, so embedders never pass flag strings here.
void ApplyWasmEngineFlags(const snapi_v8_wasm_engine_config& config) {
  char flags[256];
  const int length = std::snprintf(
      flags, sizeof(flags),
      "--wasm-max-mem-pages=%u --wasm-max-module-size=%llu "
      "--max-wasm-functions=%u --wasm-max-table-size=%u%s",
      config.max_memory_pages,
      static_cast<unsigned long long>(config.max_module_bytes),
      config.max_functions, config.max_table_size,
      config.liftoff_only != 0 ? " --liftoff-only" : "");
  if (length > 0 && static_cast<size_t>(length) < sizeof(flags)) {
    v8::V8::SetFlagsFromString(flags, length);
  }
}

// ConfigureRuntime with g_runtime_mu held.
napi_status ConfigureRuntimeLocked(const char* engine_flags,
                                   size_t engine_flags_length) {
  if ((engine_flags_length > 0 && engine_flags == nullptr) ||
      engine_flags_length > static_cast<size_t>(std::numeric_limits<int>::max())) {
    return napi_invalid_arg;
  }
  if (g_runtime.platform != nullptr) {
    return g_runtime.engine_flags.size() == engine_flags_length &&
                   (engine_flags_length == 0 ||
                    std::memcmp(g_runtime.engine_flags.data(), engine_flags,
                                engine_flags_length) == 0)
               ? napi_ok
               : napi_invalid_arg;
  }

  // Process-wide V8 and cppgc reservations made here belong to no context.
  EdgeV8PageAttributionPause page_attribution_pause;
  if (g_runtime.has_wasm_engine) {
    ApplyWasmEngineFlags(g_runtime.wasm_engine);
    EdgeV8EnableWasmCodeMetering(g_runtime.wasm_engine.process_code_budget_bytes);
  }
  if (engine_flags_length > 0) {
    v8::V8::SetFlagsFromString(engine_flags,
                               static_cast<int>(engine_flags_length));
  }
  // After the caller's flags (see kManagedV8Flags).
  if (g_managed_runtime_requested.load(std::memory_order_acquire)) {
    v8::V8::SetFlagsFromString(kManagedV8Flags,
                               static_cast<int>(sizeof(kManagedV8Flags) - 1));
    g_runtime.managed = true;
  }
  v8::V8::InitializeICUDefaultLocation("");
  v8::V8::InitializeExternalStartupData("");
  // The process-wide worker pool waits for the first env created with no
  // instance lane bound (AcquireRuntime): a process of managed envs never
  // builds it.
  g_runtime.platform = EdgeV8Platform::Create(/*standalone_workers=*/false);
  if (g_runtime.platform == nullptr) return napi_generic_failure;
  v8::V8::InitializePlatform(g_runtime.platform.get());
  v8::V8::Initialize();
  g_runtime.engine_flags.assign(engine_flags_length > 0 ? engine_flags : "",
                                engine_flags_length);
  return napi_ok;
}

napi_status ConfigureRuntime(const char* engine_flags,
                             size_t engine_flags_length) {
  std::lock_guard<std::mutex> lock(g_runtime_mu);
  return ConfigureRuntimeLocked(engine_flags, engine_flags_length);
}

napi_status ConfigureWasmEngine(const snapi_v8_wasm_engine_config* config) {
  constexpr uint64_t kMiB = uint64_t{1} << 20;
  if (config == nullptr || config->size < sizeof(snapi_v8_wasm_engine_config) ||
      config->max_memory_pages == 0 || config->max_memory_pages > 65536 ||
      config->max_module_bytes < 16 || config->max_module_bytes > 1024 * kMiB ||
      config->max_functions == 0 || config->max_functions > 1000000 ||
      config->liftoff_only > 1 || config->max_table_size == 0 ||
      // Tables live on the V8 heap; a single huge allocation there is fatal.
      config->max_table_size > 10000000 || config->reserved != 0 ||
      config->process_code_budget_bytes < kMiB ||
      // The hard limit (2x) stays at most 3 GiB, leaving 1 GiB below V8's
      // process-wide committed-code limit (4095 MiB, whose breach aborts the
      // process) for in-flight compilations and unmetered contexts.
      config->process_code_budget_bytes > 1536 * kMiB) {
    return napi_invalid_arg;
  }
  std::lock_guard<std::mutex> lock(g_runtime_mu);
  if (g_runtime.platform != nullptr) {
    return g_runtime.has_wasm_engine &&
                   SameWasmEngineConfig(g_runtime.wasm_engine, *config)
               ? napi_ok
               : napi_generic_failure;
  }
  g_runtime.wasm_engine = *config;
  g_runtime.wasm_engine.size = sizeof(snapi_v8_wasm_engine_config);
  g_runtime.has_wasm_engine = true;
  return napi_ok;
}

}  // namespace

// Provider-private, the guest path to unofficial_napi_configure_runtime (the
// bridge's snapi_bridge_unofficial_configure_runtime). V8 flags are
// process-wide: once the process runs managed instances, no guest of any
// store may set them. A guest's request for EdgeJS's defaults then starts V8,
// if it hasn't started, with the embedder's flags and kManagedV8Flags, and
// succeeds; any other request is refused. The decision is made under the
// runtime lock, so a guest cannot set flags while the process turns managed.
extern "C" napi_status snapi_private_configure_guest_runtime(const char* engine_flags,
                                                            size_t engine_flags_length) {
  std::lock_guard<std::mutex> lock(g_runtime_mu);
  if (!g_managed_runtime_requested.load(std::memory_order_acquire)) {
    return ConfigureRuntimeLocked(engine_flags, engine_flags_length);
  }
  if (!IsGuestDefaultV8Flags(engine_flags, engine_flags_length)) return napi_invalid_arg;
  if (g_runtime.platform != nullptr) return napi_ok;
  return ConfigureRuntimeLocked(nullptr, 0);
}

// Whether this process has declared managed instances
// (snapi_v8_use_managed_runtime).
extern "C" bool snapi_v8_managed_runtime_requested() {
  return g_managed_runtime_requested.load(std::memory_order_acquire);
}

// Whether a managed env can still be created: V8 has not started, or started
// in managed mode.
extern "C" bool snapi_v8_managed_runtime_usable() {
  std::lock_guard<std::mutex> lock(g_runtime_mu);
  return g_runtime.platform == nullptr || g_runtime.managed;
}

// Declares that this process runs instances on embedder lanes. V8 then starts
// with kManagedV8Flags. False if it already started without them: managed envs
// are refused then.
extern "C" bool snapi_v8_use_managed_runtime() {
  std::lock_guard<std::mutex> lock(g_runtime_mu);
  g_managed_runtime_requested.store(true, std::memory_order_release);
  return g_runtime.platform == nullptr || g_runtime.managed;
}

// Test hook: whether V8 started in managed mode.
extern "C" bool snapi_v8_runtime_is_managed() {
  std::lock_guard<std::mutex> lock(g_runtime_mu);
  return g_runtime.managed;
}

namespace {

napi_status AcquireRuntime(EdgeV8Platform** platform_out) {
  if (platform_out == nullptr) return napi_invalid_arg;
  std::lock_guard<std::mutex> lock(g_runtime_mu);
  if (g_runtime.platform == nullptr) return napi_invalid_arg;
  // The isolate is made, and later entered, on this thread, and the
  // standalone pool's threads inherit its key rights.
  EdgeV8AllowJitKeyReads();
  if (snapi_v8_lane_current() != nullptr) {
    // A lane can't hold an instance's V8 work apart from others' unless V8
    // runs without group-wide background work (kManagedV8Flags).
    if (!g_runtime.managed) {
      std::fprintf(stderr,
                   "[napi] refusing a managed env: the V8 runtime started without "
                   "managed-mode flags (build managed imports before the first env)\n");
      return napi_generic_failure;
    }
  } else if (!g_runtime.platform->EnableStandaloneWorkers()) {
    // An env created with no instance lane bound runs its worker tasks on the
    // standalone pool.
    return napi_generic_failure;
  }
  g_runtime.refcount++;
  *platform_out = g_runtime.platform.get();
  return *platform_out != nullptr ? napi_ok : napi_generic_failure;
}

void ReleaseRuntime() {
  std::lock_guard<std::mutex> lock(g_runtime_mu);
  if (g_runtime.refcount == 0) return;
  g_runtime.refcount--;
  // Keep shared V8 runtime alive for process lifetime in tests to avoid
  // repeated Dispose/Initialize instability in embedded setups.
}

void PromiseRejectCallback(v8::PromiseRejectMessage message) {
  v8::Local<v8::Promise> promise = message.GetPromise();
  if (promise.IsEmpty()) return;

  v8::Isolate* isolate = v8::Isolate::GetCurrent();
  napi_agent__* agent = napi_agent__::From(isolate);
  napi_env env = agent != nullptr ? agent->principal_env : nullptr;
  if (env == nullptr || env->promise_reject_callback.IsEmpty()) return;
  v8::Local<v8::Function> callback = env->promise_reject_callback.Get(isolate);

  v8::PromiseRejectEvent event = message.GetEvent();
  v8::Local<v8::Value> value;
  switch (event) {
    case v8::kPromiseRejectWithNoHandler:
    case v8::kDeprecatedPromiseResolveAfterResolved:
    case v8::kDeprecatedPromiseRejectAfterResolved:
      value = message.GetValue();
      if (value.IsEmpty()) value = v8::Undefined(isolate);
      break;
    case v8::kPromiseHandlerAddedAfterReject:
      value = v8::Undefined(isolate);
      break;
    default:
      return;
  }

  // Not in a managed process: tenants' rejection values would reach the
  // shared host stderr.
  const bool debug_promise_reject =
      !g_managed_runtime_requested.load(std::memory_order_acquire) &&
      std::getenv("EDGE_DEBUG_EXCEPTIONS") != nullptr &&
      std::getenv("EDGE_DEBUG_EXCEPTIONS")[0] != '\0' &&
      std::getenv("EDGE_DEBUG_EXCEPTIONS")[0] != '0';

  // Env hooks run in the env's own realm.
  v8::HandleScope handle_scope(isolate);
  v8::Local<v8::Context> context = env->main_context();
  v8::Context::Scope context_scope(context);
  v8::TryCatch tc(isolate);
  if (debug_promise_reject) {
    v8::String::Utf8Value text(isolate, value);
    std::fprintf(stderr,
                 "[edge-pr] event=%d value=%s\n",
                 static_cast<int>(event),
                 *text != nullptr ? *text : "<unprintable>");
  }
  v8::Local<v8::Value> args[] = {
      v8::Integer::New(isolate, static_cast<int>(event)),
      promise,
      value};
  (void)callback->Call(context, v8::Undefined(isolate), 3, args);
  if (tc.HasTerminated()) {
    // V8 goes on after this callback without looking for a termination, and
    // drops one still left once the call that rejected returns: the env
    // would run on as if it had never been asked to stop. Ask again, so V8
    // acts on it at its next check, as on one requested from plain JS.
    isolate->TerminateExecution();
  } else if (tc.HasCaught()) {
    // Match Node behavior: V8 expects this callback to return without a pending
    // exception. Print a best-effort diagnostic instead of scheduling it.
    std::fprintf(stderr, "Exception in PromiseRejectCallback:\n");
    v8::Local<v8::Value> caught = tc.Exception();
    v8::String::Utf8Value text(isolate, caught);
    if (*text != nullptr) {
      std::fprintf(stderr, "%s\n", *text);
    } else {
      std::fprintf(stderr, "<exception>\n");
    }
  }
}

bool IsNullishValue(v8::Local<v8::Value> value) {
  return value.IsEmpty() || value->IsUndefined() || value->IsNull();
}

bool GetPromiseHookFunction(napi_env env,
                            napi_value value,
                            v8::Local<v8::Function>* function_out) {
  if (env == nullptr || function_out == nullptr) return false;
  *function_out = v8::Local<v8::Function>();
  if (value == nullptr) return true;

  v8::Local<v8::Value> raw = napi_v8_unwrap_value(value);
  if (IsNullishValue(raw)) return true;
  if (!raw->IsFunction()) return false;

  *function_out = raw.As<v8::Function>();
  return true;
}

#ifndef V8_ENABLE_JAVASCRIPT_PROMISE_HOOKS
bool HasPromiseHooks(const std::array<v8::Global<v8::Function>, 4>& hooks) {
  for (const auto& hook : hooks) {
    if (!hook.IsEmpty()) return true;
  }
  return false;
}

size_t PromiseHookIndex(v8::PromiseHookType type) {
  switch (type) {
    case v8::PromiseHookType::kInit:
      return 0;
    case v8::PromiseHookType::kBefore:
      return 1;
    case v8::PromiseHookType::kAfter:
      return 2;
    case v8::PromiseHookType::kResolve:
      return 3;
    default:
      return 4;
  }
}

void PromiseHookCallback(v8::PromiseHookType type,
                         v8::Local<v8::Promise> promise,
                         v8::Local<v8::Value> parent) {
  v8::Isolate* isolate = v8::Isolate::GetCurrent();
  napi_agent__* agent = napi_agent__::From(isolate);
  napi_env env = agent != nullptr ? agent->principal_env : nullptr;
  if (env == nullptr) return;
  const size_t index = PromiseHookIndex(type);
  if (index >= env->promise_hooks.size() || env->promise_hooks[index].IsEmpty()) return;
  v8::Local<v8::Function> callback = env->promise_hooks[index].Get(isolate);

  v8::HandleScope handle_scope(isolate);
  v8::Local<v8::Context> context =
      isolate->InContext() ? isolate->GetCurrentContext() : env->context();
  if (context.IsEmpty()) return;
  std::optional<v8::Context::Scope> context_scope;
  if (!isolate->InContext()) {
    context_scope.emplace(context);
  }

  v8::TryCatch tc(isolate);
  tc.SetVerbose(false);
  v8::Local<v8::Value> args[] = {
      promise,
      parent.IsEmpty() ? v8::Undefined(isolate) : parent,
  };
  const int argc = type == v8::PromiseHookType::kInit ? 2 : 1;
  (void)callback->Call(context, v8::Undefined(isolate), argc, args);
  if (tc.HasCaught() && !tc.HasTerminated()) {
    tc.ReThrow();
  }
}
#endif

std::array<v8::Local<v8::Function>, 4> LookupPromiseHooksForContext(napi_env env,
                                                                    v8::Isolate* isolate) {
  std::array<v8::Local<v8::Function>, 4> hooks;
  if (env == nullptr || isolate == nullptr) return hooks;

  for (size_t i = 0; i < hooks.size(); ++i) {
    if (!env->promise_hooks[i].IsEmpty()) {
      hooks[i] = env->promise_hooks[i].Get(isolate);
    }
  }
  return hooks;
}

v8::Local<v8::String> OneByteString(v8::Isolate* isolate, const char* value) {
  return v8::String::NewFromUtf8(isolate, value, v8::NewStringType::kInternalized)
      .ToLocalChecked();
}

void ThrowTypeErrorWithCode(v8::Local<v8::Context> context,
                            v8::Isolate* isolate,
                            const char* code,
                            const char* message) {
  v8::Local<v8::Value> exception = v8::Exception::TypeError(OneByteString(isolate, message));
  if (exception->IsObject()) {
    (void)exception.As<v8::Object>()->Set(
        context, OneByteString(isolate, "code"), OneByteString(isolate, code));
  }
  // Setting the code runs an inherited `code` setter.
  napi_v8_throw_unless_terminating(isolate, exception);
}

bool ReadArrayBufferViewBytes(v8::Local<v8::Value> value,
                              const uint8_t** data_out,
                              size_t* size_out) {
  if (data_out == nullptr || size_out == nullptr || value.IsEmpty() || !value->IsArrayBufferView()) {
    return false;
  }
  v8::Local<v8::ArrayBufferView> view = value.As<v8::ArrayBufferView>();
  std::shared_ptr<v8::BackingStore> store = view->Buffer()->GetBackingStore();
  if (!store || store->Data() == nullptr) {
    *data_out = nullptr;
    *size_out = 0;
    return true;
  }
  *data_out = static_cast<const uint8_t*>(store->Data()) + view->ByteOffset();
  *size_out = view->ByteLength();
  return true;
}

}  // namespace

namespace v8impl::detail {

SerializerContext::SerializerContext(napi_env env, v8::Local<v8::Object> wrap)
    : env_(env),
      isolate_(env->isolate),
      charge_(env->agent != nullptr ? env->agent->host_memory : nullptr,
              NapiHostMemory::kTransient),
      serializer_(isolate_, this) {
  wrap_.Reset(isolate_, wrap);
  wrap_.SetWeak(this, WeakCallback, v8::WeakCallbackType::kParameter);
}

SerializerContext::~SerializerContext() {
  wrap_.Reset();
}

void* SerializerContext::ReallocateBufferMemory(void* old_buffer,
                                                size_t size,
                                                size_t* actual_size) {
  const size_t growth = size > buffer_bytes_ ? size - buffer_bytes_ : 0;
  if (!charge_.Grow(growth, /*soft=*/true)) {
    refused_ = true;
    return nullptr;
  }
  void* buffer = std::realloc(old_buffer, size);
  if (buffer == nullptr) {
    charge_.Shrink(growth);
    refused_ = true;
    return nullptr;
  }
  buffer_bytes_ = size;
  *actual_size = size;
  return buffer;
}

void SerializerContext::FreeBufferMemory(void* buffer) {
  std::free(buffer);
  charge_.Shrink(buffer_bytes_);
  buffer_bytes_ = 0;
}

bool SerializerContext::ThrowIfRefused() {
  if (!refused_) return false;
  isolate_->ThrowException(v8::Exception::Error(
      OneByteString(isolate_, "Data cannot be cloned, out of memory.")));
  return true;
}

void SerializerContext::ThrowDataCloneError(v8::Local<v8::String> message) {
  v8::Local<v8::Context> context = env_->context();
  v8::Local<v8::Object> wrap = wrap_.Get(isolate_);

  v8::Local<v8::Value> get_data_clone_error;
  if (!wrap->Get(context, OneByteString(isolate_, "_getDataCloneError"))
           .ToLocal(&get_data_clone_error) ||
      !get_data_clone_error->IsFunction()) {
    // A getter V8 terminated: the termination is what fails the write.
    napi_v8_throw_unless_terminating(isolate_, v8::Exception::Error(message));
    return;
  }

  v8::Local<v8::Value> argv[1] = {message};
  v8::Local<v8::Value> error;
  if (get_data_clone_error.As<v8::Function>()->Call(context, wrap, 1, argv).ToLocal(&error)) {
    isolate_->ThrowException(error);
  }
}

v8::Maybe<uint32_t> SerializerContext::GetSharedArrayBufferId(
    v8::Isolate* isolate,
    v8::Local<v8::SharedArrayBuffer> shared_array_buffer) {
  v8::Local<v8::Context> context = env_->context();
  v8::Local<v8::Object> wrap = wrap_.Get(isolate);

  v8::Local<v8::Value> hook;
  if (!wrap->Get(context, OneByteString(isolate, "_getSharedArrayBufferId")).ToLocal(&hook) ||
      !hook->IsFunction()) {
    // A getter V8 terminated: the termination is what fails the write, and
    // the default would throw a clone error over it.
    if (isolate->IsExecutionTerminating()) return v8::Nothing<uint32_t>();
    return v8::ValueSerializer::Delegate::GetSharedArrayBufferId(isolate, shared_array_buffer);
  }

  v8::Local<v8::Value> argv[1] = {shared_array_buffer};
  v8::Local<v8::Value> id;
  if (!hook.As<v8::Function>()->Call(context, wrap, 1, argv).ToLocal(&id)) {
    return v8::Nothing<uint32_t>();
  }
  return id->Uint32Value(context);
}

v8::Maybe<bool> SerializerContext::WriteHostObject(v8::Isolate* isolate,
                                                   v8::Local<v8::Object> input) {
  v8::Local<v8::Context> context = env_->context();
  v8::Local<v8::Object> wrap = wrap_.Get(isolate);

  v8::Local<v8::Value> hook;
  if (!wrap->Get(context, OneByteString(isolate, "_writeHostObject")).ToLocal(&hook)) {
    return v8::Nothing<bool>();
  }
  if (!hook->IsFunction()) {
    return v8::ValueSerializer::Delegate::WriteHostObject(isolate, input);
  }

  v8::Local<v8::Value> argv[1] = {input};
  v8::Local<v8::Value> ret;
  if (!hook.As<v8::Function>()->Call(context, wrap, 1, argv).ToLocal(&ret)) {
    return v8::Nothing<bool>();
  }
  return v8::Just(true);
}

void SerializerContext::New(const v8::FunctionCallbackInfo<v8::Value>& args) {
    v8::Isolate* isolate = args.GetIsolate();
    if (!args.IsConstructCall()) {
      ThrowTypeErrorWithCode(args.GetIsolate()->GetCurrentContext(),
                             isolate,
                             "ERR_CONSTRUCT_CALL_REQUIRED",
                             "Class constructor Serializer cannot be invoked without 'new'");
      return;
    }
    if (!args.DataV2()->IsValue() || !args.DataV2().As<v8::Value>()->IsExternal()) {
      isolate->ThrowException(v8::Exception::Error(
          OneByteString(isolate, "Internal serializer constructor state missing")));
      return;
    }

    auto* env = static_cast<napi_env>(args.DataV2().As<v8::External>()->Value(
        v8::kExternalPointerTypeTagDefault));
    if (env == nullptr) {
      isolate->ThrowException(v8::Exception::Error(
          OneByteString(isolate, "Internal serializer environment missing")));
      return;
    }

    auto* ctx = env->allocate<SerializerContext>(env, args.This());
    args.This()->SetAlignedPointerInInternalField(0, ctx, v8::kEmbedderDataTypeTagDefault);
}

void SerializerContext::WriteHeader(const v8::FunctionCallbackInfo<v8::Value>& args) {
    SerializerContext* ctx = Unwrap(args);
    if (ctx == nullptr) return;
    ctx->serializer_.WriteHeader();
}

void SerializerContext::WriteValue(const v8::FunctionCallbackInfo<v8::Value>& args) {
    SerializerContext* ctx = Unwrap(args);
    if (ctx == nullptr) return;
    v8::Local<v8::Value> value = args.Length() >= 1 ? args[0] : v8::Undefined(ctx->isolate_);
    bool ret = false;
    if (ctx->serializer_.WriteValue(ctx->env_->context(), value).To(&ret)) {
      args.GetReturnValue().Set(ret);
    }
}

void SerializerContext::SetTreatArrayBufferViewsAsHostObjects(
    const v8::FunctionCallbackInfo<v8::Value>& args) {
    SerializerContext* ctx = Unwrap(args);
    if (ctx == nullptr) return;
    const bool value = args.Length() >= 1 && args[0]->BooleanValue(ctx->isolate_);
    ctx->serializer_.SetTreatArrayBufferViewsAsHostObjects(value);
}

void SerializerContext::ReleaseBuffer(const v8::FunctionCallbackInfo<v8::Value>& args) {
    SerializerContext* ctx = Unwrap(args);
    if (ctx == nullptr) return;

    // A raw write the budget refused left a hole: no buffer at all.
    if (ctx->ThrowIfRefused()) return;
    std::pair<uint8_t*, size_t> serialized = ctx->serializer_.Release();
    v8::Isolate* isolate = ctx->isolate_;
    v8::HandleScope handle_scope(isolate);
    v8::Local<v8::Context> context = ctx->env_->context();
    v8::Context::Scope context_scope(context);

    std::shared_ptr<v8::BackingStore> backing_store;
    if (ctx->charge_.metered()) {
      // Budgeted: the buffer becomes an ordinary ArrayBuffer of the isolate
      // (its allocator charges it like any other), and the serializer's
      // malloc block and its charge go.
      std::unique_ptr<v8::BackingStore> copy =
          v8::ArrayBuffer::NewBackingStore(isolate, serialized.second,
                                           v8::BackingStoreInitializationMode::kUninitialized,
                                           v8::BackingStoreOnFailureMode::kReturnNull);
      if (copy != nullptr && serialized.second != 0) {
        std::memcpy(copy->Data(), serialized.first, serialized.second);
      }
      std::free(serialized.first);
      ctx->charge_.Shrink(ctx->buffer_bytes_);
      ctx->buffer_bytes_ = 0;
      if (copy == nullptr) {
        isolate->ThrowException(v8::Exception::RangeError(
            OneByteString(isolate, "Array buffer allocation failed")));
        return;
      }
      backing_store = std::move(copy);
    } else {
      backing_store = v8::ArrayBuffer::NewBackingStore(
          serialized.first,
          serialized.second,
          [](void* data, size_t, void*) { std::free(data); },
          nullptr);
      ctx->buffer_bytes_ = 0;
      if (!backing_store) {
        std::free(serialized.first);
        return;
      }
    }
    v8::Local<v8::ArrayBuffer> ab = v8::ArrayBuffer::New(isolate, std::move(backing_store));
    // A plain Uint8Array: Buffer is the embedder's, which gives it its
    // prototype where its API promises a Buffer (v8.serialize).
    args.GetReturnValue().Set(v8::Uint8Array::New(ab, 0, serialized.second));
}

void SerializerContext::TransferArrayBuffer(const v8::FunctionCallbackInfo<v8::Value>& args) {
    SerializerContext* ctx = Unwrap(args);
    if (ctx == nullptr) return;
    if (args.Length() < 2) return;

    uint32_t id = 0;
    if (!args[0]->Uint32Value(ctx->env_->context()).To(&id)) return;

    if (!args[1]->IsArrayBuffer()) {
      ThrowTypeErrorWithCode(ctx->env_->context(),
                             ctx->isolate_,
                             "ERR_INVALID_ARG_TYPE",
                             "arrayBuffer must be an ArrayBuffer");
      return;
    }
    ctx->serializer_.TransferArrayBuffer(id, args[1].As<v8::ArrayBuffer>());
}

void SerializerContext::WriteUint32(const v8::FunctionCallbackInfo<v8::Value>& args) {
    SerializerContext* ctx = Unwrap(args);
    if (ctx == nullptr || args.Length() < 1) return;
    uint32_t value = 0;
    if (args[0]->Uint32Value(ctx->env_->context()).To(&value)) {
      ctx->serializer_.WriteUint32(value);
    }
    ctx->ThrowIfRefused();
}

void SerializerContext::WriteUint64(const v8::FunctionCallbackInfo<v8::Value>& args) {
    SerializerContext* ctx = Unwrap(args);
    if (ctx == nullptr || args.Length() < 2) return;
    uint32_t hi = 0;
    uint32_t lo = 0;
    if (!args[0]->Uint32Value(ctx->env_->context()).To(&hi) ||
        !args[1]->Uint32Value(ctx->env_->context()).To(&lo)) {
      return;
    }
    ctx->serializer_.WriteUint64((static_cast<uint64_t>(hi) << 32) | static_cast<uint64_t>(lo));
    ctx->ThrowIfRefused();
}

void SerializerContext::WriteDouble(const v8::FunctionCallbackInfo<v8::Value>& args) {
    SerializerContext* ctx = Unwrap(args);
    if (ctx == nullptr || args.Length() < 1) return;
    double value = 0;
    if (args[0]->NumberValue(ctx->env_->context()).To(&value)) {
      ctx->serializer_.WriteDouble(value);
    }
    ctx->ThrowIfRefused();
}

void SerializerContext::WriteRawBytes(const v8::FunctionCallbackInfo<v8::Value>& args) {
    SerializerContext* ctx = Unwrap(args);
    if (ctx == nullptr || args.Length() < 1) return;
    const uint8_t* data = nullptr;
    size_t size = 0;
    if (!ReadArrayBufferViewBytes(args[0], &data, &size)) {
      ThrowTypeErrorWithCode(ctx->env_->context(),
                             ctx->isolate_,
                             "ERR_INVALID_ARG_TYPE",
                             "source must be a TypedArray or a DataView");
      return;
    }
    ctx->serializer_.WriteRawBytes(data, size);
    ctx->ThrowIfRefused();
}

SerializerContext* SerializerContext::Unwrap(
    const v8::FunctionCallbackInfo<v8::Value>& args) {
    if (args.This().IsEmpty() || args.This()->InternalFieldCount() < 1) return nullptr;
    return static_cast<SerializerContext*>(args.This()->GetAlignedPointerFromInternalField(
        0, v8::kEmbedderDataTypeTagDefault));
}

void SerializerContext::WeakCallback(const v8::WeakCallbackInfo<SerializerContext>& info) {
    SerializerContext* context = info.GetParameter();
    if (context != nullptr && context->env_ != nullptr) {
      context->env_->release(context);
    }
}

DeserializerContext::DeserializerContext(napi_env env,
                                         v8::Local<v8::Object> wrap,
                                         v8::Local<v8::Value> buffer)
    : env_(env),
      isolate_(env->isolate),
      charge_(env->agent != nullptr ? env->agent->host_memory : nullptr,
              NapiHostMemory::kTransient) {
    const uint8_t* data = nullptr;
    size_t size = 0;
    if (!ReadArrayBufferViewBytes(buffer, &data, &size)) return;
    if (data != nullptr && size > 0) {
      // The budget refusing the copy leaves an empty deserializer: New
      // throws.
      if (!charge_.Grow(size, /*soft=*/true)) return;
      data_.assign(data, data + size);
    }
    deserializer_ = std::make_unique<v8::ValueDeserializer>(
        isolate_, data_.empty() ? nullptr : data_.data(), data_.size(), this);

    wrap_.Reset(isolate_, wrap);
    wrap_.SetWeak(this, WeakCallback, v8::WeakCallbackType::kParameter);

    v8::Local<v8::Context> context = env_->context();
    v8::Context::Scope context_scope(context);
    (void)wrap->Set(context, OneByteString(isolate_, "buffer"), buffer);
}

DeserializerContext::~DeserializerContext() {
  wrap_.Reset();
  deserializer_.reset();
}

v8::MaybeLocal<v8::Object> DeserializerContext::ReadHostObject(v8::Isolate* isolate) {
    v8::Local<v8::Context> context = env_->context();
    v8::Local<v8::Object> wrap = wrap_.Get(isolate);

    v8::Local<v8::Value> hook;
    if (!wrap->Get(context, OneByteString(isolate, "_readHostObject")).ToLocal(&hook)) {
      return {};
    }
    if (!hook->IsFunction()) {
      return v8::ValueDeserializer::Delegate::ReadHostObject(isolate);
    }

    v8::Isolate::AllowJavascriptExecutionScope allow_js(isolate);
    v8::Local<v8::Value> ret;
    if (!hook.As<v8::Function>()->Call(context, wrap, 0, nullptr).ToLocal(&ret)) {
      return {};
    }
    if (!ret->IsObject()) {
      isolate->ThrowException(v8::Exception::TypeError(
          OneByteString(isolate, "readHostObject must return an object")));
      return {};
    }
    return ret.As<v8::Object>();
}

void DeserializerContext::New(const v8::FunctionCallbackInfo<v8::Value>& args) {
    v8::Isolate* isolate = args.GetIsolate();
    if (!args.IsConstructCall()) {
      ThrowTypeErrorWithCode(args.GetIsolate()->GetCurrentContext(),
                             isolate,
                             "ERR_CONSTRUCT_CALL_REQUIRED",
                             "Class constructor Deserializer cannot be invoked without 'new'");
      return;
    }
    if (!args.DataV2()->IsValue() || !args.DataV2().As<v8::Value>()->IsExternal()) {
      isolate->ThrowException(v8::Exception::Error(
          OneByteString(isolate, "Internal deserializer constructor state missing")));
      return;
    }
    if (args.Length() < 1 || !args[0]->IsArrayBufferView()) {
      ThrowTypeErrorWithCode(args.GetIsolate()->GetCurrentContext(),
                             isolate,
                             "ERR_INVALID_ARG_TYPE",
                             "buffer must be a TypedArray or a DataView");
      return;
    }

    auto* env = static_cast<napi_env>(args.DataV2().As<v8::External>()->Value(
        v8::kExternalPointerTypeTagDefault));
    if (env == nullptr) {
      isolate->ThrowException(v8::Exception::Error(
          OneByteString(isolate, "Internal deserializer environment missing")));
      return;
    }
    auto* ctx = env->allocate<DeserializerContext>(env, args.This(), args[0]);
    args.This()->SetAlignedPointerInInternalField(0, ctx, v8::kEmbedderDataTypeTagDefault);
    const uint8_t* input = nullptr;
    size_t input_size = 0;
    if (ReadArrayBufferViewBytes(args[0], &input, &input_size) && input_size != 0 &&
        ctx->data_size() == 0) {
      // The budget refused the copy: the context is not usable (and never
      // became weak), so it goes now and the object keeps no pointer to it.
      args.This()->SetAlignedPointerInInternalField(0, nullptr, v8::kEmbedderDataTypeTagDefault);
      env->release(ctx);
      isolate->ThrowException(v8::Exception::Error(
          OneByteString(isolate, "Data cannot be cloned, out of memory.")));
    }
}

void DeserializerContext::ReadHeader(const v8::FunctionCallbackInfo<v8::Value>& args) {
    DeserializerContext* ctx = Unwrap(args);
    if (ctx == nullptr || !ctx->deserializer_) return;
    bool ok = false;
    if (ctx->deserializer_->ReadHeader(ctx->env_->context()).To(&ok)) {
      args.GetReturnValue().Set(ok);
    }
}

void DeserializerContext::ReadValue(const v8::FunctionCallbackInfo<v8::Value>& args) {
    DeserializerContext* ctx = Unwrap(args);
    if (ctx == nullptr || !ctx->deserializer_) return;
    v8::Local<v8::Value> out;
    if (ctx->deserializer_->ReadValue(ctx->env_->context()).ToLocal(&out)) {
      args.GetReturnValue().Set(out);
    }
}

void DeserializerContext::TransferArrayBuffer(
    const v8::FunctionCallbackInfo<v8::Value>& args) {
    DeserializerContext* ctx = Unwrap(args);
    if (ctx == nullptr || !ctx->deserializer_ || args.Length() < 2) return;
    uint32_t id = 0;
    if (!args[0]->Uint32Value(ctx->env_->context()).To(&id)) return;
    if (args[1]->IsArrayBuffer()) {
      ctx->deserializer_->TransferArrayBuffer(id, args[1].As<v8::ArrayBuffer>());
      return;
    }
    if (args[1]->IsSharedArrayBuffer()) {
      ctx->deserializer_->TransferSharedArrayBuffer(id, args[1].As<v8::SharedArrayBuffer>());
      return;
    }
    ThrowTypeErrorWithCode(ctx->env_->context(),
                           ctx->isolate_,
                           "ERR_INVALID_ARG_TYPE",
                           "arrayBuffer must be an ArrayBuffer or SharedArrayBuffer");
}

void DeserializerContext::GetWireFormatVersion(
    const v8::FunctionCallbackInfo<v8::Value>& args) {
    DeserializerContext* ctx = Unwrap(args);
    if (ctx == nullptr || !ctx->deserializer_) return;
    args.GetReturnValue().Set(v8::Integer::NewFromUnsigned(
        ctx->isolate_, ctx->deserializer_->GetWireFormatVersion()));
}

void DeserializerContext::ReadUint32(const v8::FunctionCallbackInfo<v8::Value>& args) {
  DeserializerContext* ctx = Unwrap(args);
  if (ctx == nullptr || !ctx->deserializer_) return;
  uint32_t value = 0;
  if (!ctx->deserializer_->ReadUint32(&value)) {
    ctx->isolate_->ThrowException(v8::Exception::Error(
        OneByteString(ctx->isolate_, "ReadUint32() failed")));
    return;
  }
  args.GetReturnValue().Set(v8::Integer::NewFromUnsigned(ctx->isolate_, value));
}

void DeserializerContext::ReadUint64(const v8::FunctionCallbackInfo<v8::Value>& args) {
  DeserializerContext* ctx = Unwrap(args);
  if (ctx == nullptr || !ctx->deserializer_) return;
  uint64_t value = 0;
  if (!ctx->deserializer_->ReadUint64(&value)) {
    ctx->isolate_->ThrowException(v8::Exception::Error(
        OneByteString(ctx->isolate_, "ReadUint64() failed")));
    return;
  }
  const uint32_t hi = static_cast<uint32_t>(value >> 32);
  const uint32_t lo = static_cast<uint32_t>(value);
  v8::Local<v8::Value> vals[2] = {
      v8::Integer::NewFromUnsigned(ctx->isolate_, hi),
      v8::Integer::NewFromUnsigned(ctx->isolate_, lo),
  };
  args.GetReturnValue().Set(v8::Array::New(ctx->isolate_, vals, 2));
}

void DeserializerContext::ReadDouble(const v8::FunctionCallbackInfo<v8::Value>& args) {
  DeserializerContext* ctx = Unwrap(args);
  if (ctx == nullptr || !ctx->deserializer_) return;
  double value = 0;
  if (!ctx->deserializer_->ReadDouble(&value)) {
    ctx->isolate_->ThrowException(v8::Exception::Error(
        OneByteString(ctx->isolate_, "ReadDouble() failed")));
    return;
  }
  args.GetReturnValue().Set(value);
}

void DeserializerContext::ReadRawBytes(const v8::FunctionCallbackInfo<v8::Value>& args) {
  DeserializerContext* ctx = Unwrap(args);
  if (ctx == nullptr || !ctx->deserializer_ || args.Length() < 1) return;

  int64_t requested = 0;
  if (!args[0]->IntegerValue(ctx->env_->context()).To(&requested) || requested < 0) {
    return;
  }
  const size_t length = static_cast<size_t>(requested);

  const void* read_ptr = nullptr;
  if (!ctx->deserializer_->ReadRawBytes(length, &read_ptr)) {
    ctx->isolate_->ThrowException(v8::Exception::Error(
        OneByteString(ctx->isolate_, "ReadRawBytes() failed")));
    return;
  }
  const uint8_t* pos = static_cast<const uint8_t*>(read_ptr);
  const uint8_t* base = ctx->data_.empty() ? nullptr : ctx->data_.data();
  if (base == nullptr || pos < base || pos + length > base + ctx->data_.size()) {
    ctx->isolate_->ThrowException(v8::Exception::Error(
        OneByteString(ctx->isolate_, "ReadRawBytes() returned out-of-range data")));
    return;
  }
  const uint32_t offset = static_cast<uint32_t>(pos - base);
  args.GetReturnValue().Set(v8::Integer::NewFromUnsigned(ctx->isolate_, offset));
}

DeserializerContext* DeserializerContext::Unwrap(
    const v8::FunctionCallbackInfo<v8::Value>& args) {
  if (args.This().IsEmpty() || args.This()->InternalFieldCount() < 1) return nullptr;
  return static_cast<DeserializerContext*>(args.This()->GetAlignedPointerFromInternalField(
      0, v8::kEmbedderDataTypeTagDefault));
}

void DeserializerContext::WeakCallback(
    const v8::WeakCallbackInfo<DeserializerContext>& info) {
  DeserializerContext* context = info.GetParameter();
  if (context != nullptr && context->env_ != nullptr) {
    context->env_->release(context);
  }
}

template <>
struct napi_lifetime_type_name__<SerializerContext> {
  static constexpr const char* value = "serializer_context";
};

template <>
struct napi_lifetime_type_name__<DeserializerContext> {
  static constexpr const char* value = "deserializer_context";
};
}  // namespace v8impl::detail

namespace {

using v8impl::detail::DeserializerContext;
using v8impl::detail::SerializerContext;

void SetProtoMethod(v8::Isolate* isolate,
                    v8::Local<v8::FunctionTemplate> tmpl,
                    const char* name,
                    v8::FunctionCallback callback) {
  tmpl->PrototypeTemplate()->Set(
      isolate,
      name,
      v8::FunctionTemplate::New(isolate, callback));
}

bool SetConstructorFunction(v8::Local<v8::Context> context,
                            v8::Local<v8::Object> target,
                            const char* name,
                            v8::Local<v8::FunctionTemplate> tmpl) {
  v8::Local<v8::Function> ctor;
  if (!tmpl->GetFunction(context).ToLocal(&ctor)) return false;
  return target->Set(context, OneByteString(v8::Isolate::GetCurrent(), name), ctor).FromMaybe(false);
}

class StructuredCloneSerializerDelegate final : public v8::ValueSerializer::Delegate {
 public:
  // `charge` (may be null) pays for the buffer and side tables as they grow.
  explicit StructuredCloneSerializerDelegate(v8::Isolate* isolate,
                                             NapiHostCharge* charge = nullptr)
      : isolate_(isolate), charge_(charge) {}

  // The serializer's buffer, released to the caller with
  // ValueSerializer::Release and freed with std::free like the default. Each
  // growth is charged before it is allocated; a refused one fails, which the
  // serializer reports as its out-of-memory clone error.
  void* ReallocateBufferMemory(void* old_buffer,
                               size_t size,
                               size_t* actual_size) override {
    const size_t growth = size > buffer_bytes_ ? size - buffer_bytes_ : 0;
    if (charge_ != nullptr && !charge_->Grow(growth, /*soft=*/true)) return nullptr;
    void* buffer = std::realloc(old_buffer, size);
    if (buffer == nullptr) {
      if (charge_ != nullptr) charge_->Shrink(growth);
      return nullptr;
    }
    buffer_bytes_ = size;
    *actual_size = size;
    return buffer;
  }

  void FreeBufferMemory(void* buffer) override { std::free(buffer); }

  void ThrowDataCloneError(v8::Local<v8::String> message) override {
    isolate_->ThrowException(v8::Exception::Error(message));
  }

  v8::Maybe<uint32_t> GetSharedArrayBufferId(
      v8::Isolate* /*isolate*/,
      v8::Local<v8::SharedArrayBuffer> shared_array_buffer) override {
    std::shared_ptr<v8::BackingStore> backing_store =
        shared_array_buffer->GetBackingStore();
    for (uint32_t i = 0; i < shared_array_buffers_.size(); ++i) {
      if (shared_array_buffers_[i] == backing_store) {
        return v8::Just(i);
      }
    }
    if (!ReserveSideTableSlot(shared_array_buffers_)) return v8::Nothing<uint32_t>();
    shared_array_buffers_.push_back(std::move(backing_store));
    return v8::Just(static_cast<uint32_t>(shared_array_buffers_.size() - 1));
  }

  v8::Maybe<uint32_t> GetWasmModuleTransferId(
      v8::Isolate* /*isolate*/,
      v8::Local<v8::WasmModuleObject> module) override {
    if (!ReserveSideTableSlot(wasm_modules_)) return v8::Nothing<uint32_t>();
    wasm_modules_.push_back(module->GetCompiledModule());
    return v8::Just(static_cast<uint32_t>(wasm_modules_.size() - 1));
  }

  const std::vector<std::shared_ptr<v8::BackingStore>>& shared_array_buffers() const {
    return shared_array_buffers_;
  }

  const std::vector<v8::CompiledWasmModule>& wasm_modules() const {
    return wasm_modules_;
  }

  std::vector<std::shared_ptr<v8::BackingStore>> TakeSharedArrayBuffers() {
    return std::move(shared_array_buffers_);
  }

  std::vector<v8::CompiledWasmModule> TakeWasmModules() {
    return std::move(wasm_modules_);
  }

 private:
  template <typename Entry>
  bool ReserveSideTableSlot(std::vector<Entry>& table) {
    const size_t old_capacity = table.capacity();
    if (table.size() < old_capacity) return true;
    const size_t max_capacity = std::min<size_t>(table.max_size(), UINT32_MAX);
    if (old_capacity < max_capacity) {
      const size_t new_capacity =
          old_capacity == 0 ? 1 : old_capacity + std::min(old_capacity, max_capacity - old_capacity);
      const size_t new_bytes = new_capacity * sizeof(Entry);
      // The old storage remains live until reserve finishes moving its entries.
      if (charge_ == nullptr || charge_->Grow(new_bytes, /*soft=*/true)) {
        try {
          table.reserve(new_capacity);
          if (charge_ != nullptr) charge_->Shrink(old_capacity * sizeof(Entry));
          return true;
        } catch (const std::bad_alloc&) {
          if (charge_ != nullptr) charge_->Shrink(new_bytes);
        }
      }
    }
    ThrowDataCloneError(v8::String::NewFromUtf8Literal(
        isolate_, "Data cannot be cloned, out of memory."));
    return false;
  }

  v8::Isolate* isolate_ = nullptr;
  NapiHostCharge* charge_ = nullptr;
  size_t buffer_bytes_ = 0;
  std::vector<std::shared_ptr<v8::BackingStore>> shared_array_buffers_;
  std::vector<v8::CompiledWasmModule> wasm_modules_;
};

class StructuredCloneDeserializerDelegate final : public v8::ValueDeserializer::Delegate {
 public:
  StructuredCloneDeserializerDelegate(
      v8::Isolate* isolate,
      const std::vector<std::shared_ptr<v8::BackingStore>>& shared_array_buffers,
      const std::vector<v8::CompiledWasmModule>& wasm_modules)
      : isolate_(isolate),
        shared_array_buffers_(shared_array_buffers),
        wasm_modules_(wasm_modules) {}

  v8::MaybeLocal<v8::SharedArrayBuffer> GetSharedArrayBufferFromId(
      v8::Isolate* isolate,
      uint32_t clone_id) override {
    if (clone_id >= shared_array_buffers_.size()) return {};
    return v8::SharedArrayBuffer::New(isolate, shared_array_buffers_[clone_id]);
  }

  v8::MaybeLocal<v8::WasmModuleObject> GetWasmModuleFromId(
      v8::Isolate* isolate,
      uint32_t transfer_id) override {
    if (transfer_id >= wasm_modules_.size()) return {};
    return v8::WasmModuleObject::FromCompiledModule(isolate, wasm_modules_[transfer_id]);
  }

 private:
  v8::Isolate* isolate_ = nullptr;
  const std::vector<std::shared_ptr<v8::BackingStore>>& shared_array_buffers_;
  const std::vector<v8::CompiledWasmModule>& wasm_modules_;
};

struct FreeDeleter {
  void operator()(uint8_t* data) const { std::free(data); }
};

struct SerializedClonePayload {
  // What the message holds, charged to the sender's budget (if it has one)
  // until the message is taken or dropped. Declared first, so it is returned
  // after everything below is freed.
  NapiHostCharge charge;
  // The serializer's buffer, adopted without a copy.
  std::unique_ptr<uint8_t, FreeDeleter> data;
  size_t size = 0;
  std::vector<std::shared_ptr<v8::BackingStore>> array_buffers;
  std::vector<std::shared_ptr<v8::BackingStore>> shared_array_buffers;
  std::vector<v8::CompiledWasmModule> wasm_modules;
  // Whether the env that made the message could hold WebAssembly objects.
  bool sender_allows_webassembly = true;
  // The instance lane of the env that made it (EnvLaneId).
  uint64_t sender_lane = 0;
};

// The instance lane of `env`'s isolate (napi_agent__::lane_id).
uint64_t EnvLaneId(napi_env env) {
  return env != nullptr && env->agent != nullptr ? env->agent->lane_id : 0;
}

// Whether `env` can hold WebAssembly objects: false under
// NapiWebAssemblyPolicy::kRestricted.
bool EnvAllowsWebAssembly(napi_env env) {
  return env == nullptr || env->agent == nullptr ||
         !env->agent->webassembly_restricted;
}

void ThrowCloneTransferError(v8::Isolate* isolate, const char* message) {
  v8::Local<v8::String> text =
      v8::String::NewFromUtf8(isolate, message, v8::NewStringType::kNormal)
          .ToLocalChecked();
  isolate->ThrowException(
      v8::Exception::Error(text));
}

napi_status CollectTransferArrayBuffers(
    napi_env env,
    v8::Local<v8::Context> context,
    v8::ValueSerializer* serializer,
    napi_value transfer_list,
    std::vector<v8::Local<v8::ArrayBuffer>>* out) {
  if (transfer_list == nullptr) return napi_ok;
  if (env == nullptr || serializer == nullptr || out == nullptr) return napi_invalid_arg;

  v8::Isolate* isolate = env->isolate;
  v8::Local<v8::Value> transfer_value = napi_v8_unwrap_value(transfer_list);
  if (!transfer_value->IsArray()) return napi_invalid_arg;

  v8::Local<v8::Array> array = transfer_value.As<v8::Array>();
  for (uint32_t i = 0; i < array->Length(); ++i) {
    v8::Local<v8::Value> entry;
    if (!array->Get(context, i).ToLocal(&entry)) {
      return napi_pending_exception;
    }
    if (!entry->IsArrayBuffer()) {
      ThrowCloneTransferError(isolate, "Only ArrayBuffer instances can be transferred");
      return napi_pending_exception;
    }
    v8::Local<v8::ArrayBuffer> array_buffer = entry.As<v8::ArrayBuffer>();
    if (!array_buffer->IsDetachable() || array_buffer->WasDetached()) {
      ThrowCloneTransferError(isolate, "An ArrayBuffer is detached and could not be cloned.");
      return napi_pending_exception;
    }
    if (std::find(out->begin(), out->end(), array_buffer) != out->end()) {
      ThrowCloneTransferError(isolate, "Transfer list contains duplicate ArrayBuffer");
      return napi_pending_exception;
    }
    serializer->TransferArrayBuffer(static_cast<uint32_t>(out->size()), array_buffer);
    out->push_back(array_buffer);
  }

  return napi_ok;
}

napi_status DetachTransferredArrayBuffers(
    const std::vector<v8::Local<v8::ArrayBuffer>>& array_buffers,
    std::vector<std::shared_ptr<v8::BackingStore>>* out) {
  if (out == nullptr) return napi_invalid_arg;
  out->clear();
  out->reserve(array_buffers.size());
  for (v8::Local<v8::ArrayBuffer> array_buffer : array_buffers) {
    std::shared_ptr<v8::BackingStore> backing_store = array_buffer->GetBackingStore();
    if (array_buffer->Detach(v8::Local<v8::Value>()).IsNothing()) {
      return napi_pending_exception;
    }
    out->push_back(std::move(backing_store));
  }
  return napi_ok;
}

napi_status DeserializeTransferredClone(
    napi_env env,
    const uint8_t* bytes,
    size_t byte_length,
    const std::vector<std::shared_ptr<v8::BackingStore>>& array_buffers,
    const std::vector<std::shared_ptr<v8::BackingStore>>& shared_array_buffers,
    const std::vector<v8::CompiledWasmModule>& wasm_modules,
    bool sender_allows_webassembly,
    uint64_t sender_lane,
    v8::Local<v8::Value>* result_out) {
  if (env == nullptr || env->isolate == nullptr || result_out == nullptr) {
    return napi_invalid_arg;
  }

  v8::Isolate* isolate = env->isolate;
  v8::Local<v8::Context> context = env->context();
  // V8 restores a compiled WebAssembly.Module, and a shared WebAssembly.Memory
  // over a shared buffer, without asking the code-generation callback, and no
  // V8 API tells which shared buffer backs a memory. A restricted env refuses
  // every module, and the shared memory of a sender that allows WebAssembly.
  // Envs of one context share their policy, so this never refuses a message
  // between them.
  if (!EnvAllowsWebAssembly(env) &&
      (!wasm_modules.empty() ||
       (sender_allows_webassembly && !shared_array_buffers.empty()))) {
    // Recorded as N-API's pending exception, without entering JS.
    napi_v8_set_last_exception(
        env,
        v8::Exception::Error(v8::String::NewFromUtf8Literal(
            isolate,
            "This environment cannot receive WebAssembly modules or the shared "
            "memory of an environment that has WebAssembly")));
    return napi_pending_exception;
  }
  // A transferred WebAssembly.Module shares its compiled module, and its
  // compile and tier-up jobs, with the sender's. Those jobs post workers on
  // whichever lane is bound where they are triggered, so a module may only
  // move within one instance's lane (or between standalone envs).
  if (!wasm_modules.empty() && sender_lane != EnvLaneId(env)) {
    napi_v8_set_last_exception(
        env,
        v8::Exception::Error(v8::String::NewFromUtf8Literal(
            isolate,
            "A WebAssembly.Module cannot be transferred to another instance")));
    return napi_pending_exception;
  }
  StructuredCloneDeserializerDelegate deserializer_delegate(
      isolate, shared_array_buffers, wasm_modules);
  v8::ValueDeserializer deserializer(
      isolate,
      bytes,
      byte_length,
      &deserializer_delegate);

  for (uint32_t i = 0; i < array_buffers.size(); ++i) {
    v8::Local<v8::ArrayBuffer> array_buffer =
        v8::ArrayBuffer::New(isolate, array_buffers[i]);
    deserializer.TransferArrayBuffer(i, array_buffer);
  }

  bool header_ok = false;
  if (!deserializer.ReadHeader(context).To(&header_ok) || !header_ok) {
    return isolate->IsExecutionTerminating() ? napi_pending_exception : napi_pending_exception;
  }

  v8::Local<v8::Value> output;
  if (!deserializer.ReadValue(context).ToLocal(&output)) {
    return isolate->IsExecutionTerminating() ? napi_pending_exception : napi_pending_exception;
  }

  *result_out = output;
  return result_out->IsEmpty() ? napi_generic_failure : napi_ok;
}

napi_status WriteCloneValue(napi_env env,
                            v8::Local<v8::Context> context,
                            v8::ValueSerializer& serializer,
                            v8::Local<v8::Value> input) {
  v8::TryCatch try_catch(env->isolate);
  serializer.WriteHeader();
  if (serializer.WriteValue(context, input).IsJust()) return napi_ok;
  // Ordinary clone errors are retrievable through N-API. Leave a
  // termination with V8 so it cannot become a catchable JavaScript error.
  if (try_catch.HasCaught() && !try_catch.HasTerminated()) {
    napi_v8_set_last_exception(env, try_catch.Exception(), try_catch.Message());
  }
  return napi_pending_exception;
}

napi_status StructuredCloneImpl(
    napi_env env,
    napi_value value,
    napi_value transfer_list,
    napi_value* result_out) {
  if (env == nullptr || env->isolate == nullptr || value == nullptr || result_out == nullptr) {
    return napi_invalid_arg;
  }
  NAPI_V8_RETURN_IF_TERMINATING(env);

  v8::Isolate* isolate = env->isolate;
  v8::EscapableHandleScope handle_scope(isolate);
  v8::Local<v8::Context> context = env->context();
  v8::Context::Scope context_scope(context);

  v8::Local<v8::Value> input = napi_v8_unwrap_value(value);
  // The serializer's buffer lives until the clone is read back; charged
  // (softly) to the budget, if any, before it grows.
  NapiHostCharge charge;
  if (env->agent != nullptr && env->agent->host_memory != nullptr) {
    charge = NapiHostCharge(env->agent->host_memory, NapiHostMemory::kTransient);
  }
  StructuredCloneSerializerDelegate serializer_delegate(isolate, &charge);
  v8::ValueSerializer serializer(isolate, &serializer_delegate);

  std::vector<v8::Local<v8::ArrayBuffer>> array_buffers;
  napi_status transfer_status =
      CollectTransferArrayBuffers(env, context, &serializer, transfer_list, &array_buffers);
  if (transfer_status != napi_ok) {
    return transfer_status;
  }

  const napi_status write_status = WriteCloneValue(env, context, serializer, input);
  if (write_status != napi_ok) return write_status;

  std::vector<std::shared_ptr<v8::BackingStore>> transferred_array_buffers;
  transfer_status = DetachTransferredArrayBuffers(array_buffers, &transferred_array_buffers);
  if (transfer_status != napi_ok) {
    return transfer_status;
  }

  std::pair<uint8_t*, size_t> released = serializer.Release();
  if (released.first == nullptr) return napi_generic_failure;
  std::unique_ptr<uint8_t, decltype(&std::free)> buffer(released.first, &std::free);

  v8::Local<v8::Value> output;
  napi_status deserialize_status = DeserializeTransferredClone(
      env,
      buffer.get(),
      released.second,
      transferred_array_buffers,
      serializer_delegate.shared_array_buffers(),
      serializer_delegate.wasm_modules(),
      EnvAllowsWebAssembly(env),
      EnvLaneId(env),
      &output);
  if (deserialize_status != napi_ok) return deserialize_status;

  *result_out = napi_v8_wrap_value(env, handle_scope.Escape(output));
  return *result_out == nullptr ? napi_generic_failure : napi_ok;
}

}  // namespace

void napi_agent__::RemoveNearHeapLimitCallback() {
  if (near_heap_limit_installed) {
    near_heap_limit_installed = false;
    isolate->RemoveNearHeapLimitCallback(NearHeapLimitCallback, 0);
  }
  near_heap_limit_callback = nullptr;
  near_heap_limit_data = nullptr;
}

void napi_agent__::Shutdown() {
  DisposeProfilers(this);
  // The near-heap-limit callback stays until the release has run the env's
  // hooks and finalizers (ReleaseEnvScope): their JavaScript can still
  // exhaust the heap, and without the callback V8 would abort the process.
  fatal_error_callback = nullptr;
  oom_error_callback = nullptr;
  // The release runs its hooks and finalizers with JS usable. As a cancel,
  // this drops what the termination left pending: a native function that
  // a hook's JS calls would otherwise throw it into that JS.
  termination_requested.store(false, std::memory_order_release);
  isolate->CancelTerminateExecution();
  if (principal_env != nullptr) napi_v8_drop_pending_termination(principal_env);
  termination_probe.Reset();
  isolate->SetPromiseHook(nullptr);
  isolate->SetPromiseRejectCallback(nullptr);
  isolate->SetFatalErrorHandler(nullptr);
  isolate->SetOOMErrorHandler(nullptr);
}

void NapiV8ApplyPromiseHooksToContext(napi_env env, v8::Local<v8::Context> context) {
  if (env == nullptr || env->isolate == nullptr || context.IsEmpty()) return;

#ifdef V8_ENABLE_JAVASCRIPT_PROMISE_HOOKS
  std::array<v8::Local<v8::Function>, 4> hooks =
      LookupPromiseHooksForContext(env, env->isolate);
  context->SetPromiseHooks(hooks[0], hooks[1], hooks[2], hooks[3]);
#else
  (void) env;
  (void) context;
#endif
}

namespace unofficial_napi_internal {

namespace {

// The env's error formatting and prepare-stack-trace state.
void ForgetErrorFormattingState(napi_env env) {
  std::lock_guard<std::mutex> lock(g_runtime_mu);
  auto prepare_it = g_prepare_stack_trace_callbacks.find(env);
  if (prepare_it != g_prepare_stack_trace_callbacks.end()) {
    ResetPrepareStackTraceState(&prepare_it->second);
    g_prepare_stack_trace_callbacks.erase(prepare_it);
  }
  ResetErrorFormattingState(env);
}

}  // namespace

void ForgetEnvState(napi_env env) {
  ForgetErrorFormattingState(env);
  ForgetModuleWrapState(env);
}

}  // namespace unofficial_napi_internal

void NapiV8DetachEnvOwner(unofficial_napi_env_owner owner) {
  reinterpret_cast<UnofficialEnvScope*>(owner)->isolate_scope.reset();
}

void NapiV8SetIsolateEntryHook(NapiV8IsolateEntryHook hook) {
  g_isolate_entry_hook.store(hook, std::memory_order_release);
}

napi_status NapiV8MessageSharesRange(unofficial_napi_message message,
                                     uintptr_t begin,
                                     uintptr_t end,
                                     bool* result) {
  if (message == nullptr || result == nullptr) return napi_invalid_arg;
  const auto* payload = reinterpret_cast<const SerializedClonePayload*>(message);
  *result = false;
  for (const std::shared_ptr<v8::BackingStore>& store : payload->shared_array_buffers) {
    if (store == nullptr || store->Data() == nullptr || store->ByteLength() == 0) continue;
    const uintptr_t first = reinterpret_cast<uintptr_t>(store->Data());
    const uintptr_t last = first + store->ByteLength();
    if (first < end && begin < last) {
      *result = true;
      break;
    }
  }
  return napi_ok;
}

extern "C" {

int snapi_v8_configure_wasm_engine(const snapi_v8_wasm_engine_config* config) {
  return ConfigureWasmEngine(config);
}

napi_status NAPI_CDECL unofficial_napi_configure_runtime(
    const unofficial_napi_runtime_options* options) {
  if (options != nullptr &&
      (options->size < sizeof(unofficial_napi_runtime_options) ||
       options->version != UNOFFICIAL_NAPI_RUNTIME_OPTIONS_VERSION)) {
    return napi_invalid_arg;
  }
  return ConfigureRuntime(options != nullptr ? options->engine_flags : nullptr,
                          options != nullptr ? options->engine_flags_length : 0);
}

napi_status NAPI_CDECL unofficial_napi_create_guest_backed_typedarray(
    napi_env env, napi_typedarray_type type, size_t length, void** data,
    napi_value* result) {
  if (env == nullptr || data == nullptr || result == nullptr) return napi_invalid_arg;
  size_t element_size = 1;
  switch (type) {
    case napi_float16_array:
    case napi_int16_array:
    case napi_uint16_array: element_size = 2; break;
    case napi_int32_array:
    case napi_uint32_array:
    case napi_float32_array: element_size = 4; break;
    case napi_float64_array:
    case napi_bigint64_array:
    case napi_biguint64_array: element_size = 8; break;
    default: break;
  }
  if (length > SIZE_MAX / element_size) return napi_invalid_arg;
  napi_value arraybuffer;
  napi_status status = napi_create_arraybuffer(env, length * element_size, data, &arraybuffer);
  if (status != napi_ok) return status;
  return napi_create_typedarray(env, type, length, arraybuffer, 0, result);
}

napi_status NAPI_CDECL unofficial_napi_create_uint8array(
    napi_env env, size_t length, napi_value prototype_or_null, void** data,
    napi_value* result) {
  if (env == nullptr || data == nullptr || result == nullptr) return napi_invalid_arg;
  NAPI_V8_RETURN_IF_TERMINATING(env);
  v8::Isolate* isolate = env->isolate;
  v8::Local<v8::Value> prototype;
  if (prototype_or_null != nullptr) {
    prototype = napi_v8_unwrap_value(prototype_or_null);
    if (!prototype->IsObject() && !prototype->IsNull()) return napi_invalid_arg;
  }
  // Beyond what V8 can make, NewBackingStore aborts instead of failing.
  if (length > v8::Uint8Array::kMaxLength) return napi_generic_failure;
  v8::Local<v8::Context> context = env->context();
  v8::Context::Scope context_scope(context);
  // Fallible: the allocator may decline (on WASIX, at the guest heap's
  // limit), and the infallible ArrayBuffer::New would abort the process.
  std::unique_ptr<v8::BackingStore> store = v8::ArrayBuffer::NewBackingStore(
      isolate, length, v8::BackingStoreInitializationMode::kZeroInitialized,
      v8::BackingStoreOnFailureMode::kReturnNull);
  if (!store) return napi_generic_failure;
  void* bytes = store->Data();
  v8::Local<v8::ArrayBuffer> arraybuffer = v8::ArrayBuffer::New(isolate, std::move(store));
  v8::Local<v8::Uint8Array> array = v8::Uint8Array::New(arraybuffer, 0, length);
  // A fresh typed array's [[SetPrototypeOf]] is ordinary: no JS runs.
  if (!prototype.IsEmpty() && array->SetPrototype(context, prototype).IsNothing()) {
    return napi_generic_failure;
  }
  *result = napi_v8_wrap_value(env, array);
  if (*result == nullptr) return napi_generic_failure;
  *data = bytes;
  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_create_uint8array_copy(
    napi_env env, const void* data, size_t length, napi_value prototype_or_null,
    napi_value* result) {
  if (env == nullptr || result == nullptr || (length > 0 && data == nullptr)) {
    return napi_invalid_arg;
  }
  void* bytes = nullptr;
  napi_status status =
      unofficial_napi_create_uint8array(env, length, prototype_or_null, &bytes, result);
  if (status != napi_ok) return status;
  if (length > 0) std::memcpy(bytes, data, length);
  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_attach_env(
    napi_env env,
    const unofficial_napi_env_hooks* hooks,
    uint64_t* accepted_hooks_out) {
  if (env == nullptr || env->isolate == nullptr || env->agent == nullptr ||
      hooks == nullptr || accepted_hooks_out == nullptr ||
      hooks->size < sizeof(unofficial_napi_env_hooks) ||
      hooks->version != UNOFFICIAL_NAPI_ENV_HOOKS_VERSION ||
      env->agent->embedder_hooks_attached) {
    return napi_invalid_arg;
  }
  {
    std::lock_guard<std::mutex> lock(g_runtime_mu);
    if (g_runtime.platform != nullptr &&
        !g_runtime.platform->BindForegroundTaskTarget(
            env->isolate,
            env,
            hooks->enqueue_foreground_task_callback,
            hooks->data)) {
      return napi_generic_failure;
    }
  }

  napi_agent__* agent = env->agent;
  UNOFFICIAL_NAPI_SUPPRESS_DEPRECATED_BEGIN
  agent->context_token_assign_callback = hooks->context_token_assign_callback;
  agent->context_token_unassign_callback = hooks->context_token_unassign_callback;
  UNOFFICIAL_NAPI_SUPPRESS_DEPRECATED_END
  agent->context_token_data = hooks->data;
  agent->fatal_error_callback = hooks->fatal_error_callback;
  agent->oom_error_callback = hooks->oom_error_callback;
  {
    // Backing-store deleters read the hook on other threads.
    std::lock_guard<std::mutex> lock(NapiV8ExternalHintsMutex());
    agent->enqueue_foreground_task_callback = hooks->enqueue_foreground_task_callback;
    agent->enqueue_foreground_task_target = hooks->data;
  }
  agent->embedder_hooks_attached = true;

  env->isolate->SetFatalErrorHandler(
      hooks->fatal_error_callback != nullptr ? FatalErrorCallback : nullptr);
  env->isolate->SetOOMErrorHandler(
      hooks->oom_error_callback != nullptr ? OOMErrorCallback : nullptr);
  *accepted_hooks_out = unofficial_napi_env_hooks_requested(hooks);
  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_set_env_cleanup_callback(
    napi_env env, unofficial_napi_env_cleanup_callback callback, void* data) {
  if (env == nullptr || env->isolate == nullptr || callback == nullptr) {
    return napi_invalid_arg;
  }
  if (env->embedder_cleanup_callback != nullptr) {
    return env->embedder_cleanup_callback == callback && env->embedder_cleanup_data == data
               ? napi_ok
               : napi_invalid_arg;
  }
  env->embedder_cleanup_callback = callback;
  env->embedder_cleanup_data = data;
  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_create_env_from_context(
    v8::Local<v8::Context> context, int32_t module_api_version, napi_env* result) {
  if (result == nullptr || context.IsEmpty()) return napi_invalid_arg;
  auto* env = new (std::nothrow) napi_env__(context, module_api_version);
  if (env == nullptr) return napi_generic_failure;
  *result = env;
  return napi_ok;
}

static napi_status DestroyEnvInstance(napi_env env) {
  if (env == nullptr) return napi_invalid_arg;
  {
    std::lock_guard<std::mutex> lock(g_runtime_mu);
    if (g_runtime.platform != nullptr) {
      g_runtime.platform->ClearForegroundTaskTarget(env->isolate, env);
    }
  }
  // The module loader's state stays for its cleanup hook, which the release
  // runs; the release's end drops whatever is left (ForgetEnvState).
  unofficial_napi_internal::ForgetErrorFormattingState(env);
  env->promise_reject_callback.Reset();
  for (auto& hook : env->promise_hooks) {
    hook.Reset();
  }
  // The principal env takes the agent's hooks down with it.
  if (env->agent != nullptr && env->agent->principal_env == env) {
    env->agent->Shutdown();
  }
  // Its release forgets the state again once its hooks and finalizers ran.
  delete env;
  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_configure_near_heap_limit_callback(
    napi_env env,
    unofficial_napi_near_heap_limit_callback callback_or_null,
    void* data,
    size_t restored_heap_limit) {
  if (env == nullptr || env->isolate == nullptr || env->agent == nullptr ||
      (callback_or_null != nullptr && restored_heap_limit != 0) ||
      (callback_or_null == nullptr && data != nullptr)) {
    return napi_invalid_arg;
  }

  napi_agent__* agent = env->agent;
  if (callback_or_null != nullptr) {
    agent->near_heap_limit_callback = callback_or_null;
    agent->near_heap_limit_data = data;
    if (!agent->near_heap_limit_installed) {
      agent->near_heap_limit_installed = true;
      env->isolate->AddNearHeapLimitCallback(NearHeapLimitCallback, agent);
    }
    return napi_ok;
  }

  agent->near_heap_limit_callback = nullptr;
  agent->near_heap_limit_data = nullptr;
  if (agent->near_heap_limit_installed) {
    agent->near_heap_limit_installed = false;
    env->isolate->RemoveNearHeapLimitCallback(
        NearHeapLimitCallback, restored_heap_limit);
  }
  return napi_ok;
}

}  // extern "C"

namespace {

struct HeapSpaces {
  int young_large_objects = -1;
  std::vector<size_t> old_generation;
};

// Which heap spaces are which, by name: Heap::OldGenerationCapacity() (what
// V8 compares with the hard limit) covers the paged old-generation spaces and
// the old large-object spaces, i.e. everything but the young generation and
// the read-only space.
HeapSpaces ResolveHeapSpaces(v8::Isolate* isolate) {
  HeapSpaces spaces;
  const size_t count = isolate->NumberOfHeapSpaces();
  for (size_t index = 0; index < count; ++index) {
    v8::HeapSpaceStatistics stats;
    if (!isolate->GetHeapSpaceStatistics(&stats, index)) continue;
    const char* name = stats.space_name();
    if (name == nullptr || std::strcmp(name, "read_only_space") == 0 ||
        std::strcmp(name, "new_space") == 0) {
      continue;
    }
    if (std::strcmp(name, "new_large_object_space") == 0) {
      spaces.young_large_objects = static_cast<int>(index);
      continue;
    }
    spaces.old_generation.push_back(index);
  }
  return spaces;
}

// The isolate's young large-object space (or -1) and old-generation spaces,
// cached on its agent when there is one (`scratch` otherwise): read on every
// return from JavaScript, so nothing is copied.
int YoungLargeObjectSpace(v8::Isolate* isolate, napi_agent__* agent, HeapSpaces* scratch) {
  if (agent == nullptr) {
    *scratch = ResolveHeapSpaces(isolate);
    return scratch->young_large_objects;
  }
  if (!agent->heap_spaces_resolved) {
    HeapSpaces resolved = ResolveHeapSpaces(isolate);
    agent->young_large_object_space = resolved.young_large_objects;
    agent->old_generation_spaces = std::move(resolved.old_generation);
    agent->heap_spaces_resolved = true;
  }
  return agent->young_large_object_space;
}

const std::vector<size_t>& OldGenerationSpaces(napi_agent__* agent, const HeapSpaces& scratch) {
  return agent != nullptr ? agent->old_generation_spaces : scratch.old_generation;
}

size_t SpaceSize(v8::Isolate* isolate, size_t index) {
  v8::HeapSpaceStatistics stats;
  return isolate->GetHeapSpaceStatistics(&stats, index) ? stats.space_size() : 0;
}

}  // namespace

// Reading space statistics neither allocates nor collects, so this is safe
// inside a near-heap-limit callback. The committed figure bounds V8's
// capacity from above, so a limit raised to cover it satisfies V8.
napi_status NapiV8GetHeapUsage(napi_env env, NapiV8HeapUsage* result) {
  if (result == nullptr) return napi_invalid_arg;
  *result = {};
  v8::Isolate* isolate =
      env != nullptr ? env->isolate : v8::Isolate::TryGetCurrent();
  if (isolate == nullptr) return napi_invalid_arg;
  HeapSpaces scratch;
  napi_agent__* agent = env != nullptr ? env->agent : nullptr;
  const int young_large = YoungLargeObjectSpace(isolate, agent, &scratch);
  for (size_t index : OldGenerationSpaces(agent, scratch)) {
    result->committed_old_generation += SpaceSize(isolate, index);
  }
  if (young_large >= 0) {
    result->young_large_objects = SpaceSize(isolate, static_cast<size_t>(young_large));
  }
  v8::HeapStatistics heap;
  isolate->GetHeapStatistics(&heap);
  result->used = heap.used_heap_size();
  return napi_ok;
}

napi_status NapiV8CollectGarbageIfOverHeapLimit(
    napi_env env, size_t old_generation_limit, bool* collected) {
  if (env == nullptr || env->isolate == nullptr || collected == nullptr) {
    return napi_invalid_arg;
  }
  *collected = false;
  v8::Isolate* isolate = env->isolate;
  // The old generation is limit-checked on every allocation, also on the
  // retry of a failed one. What V8 admits without a check is the first large
  // object of the young generation (NewLargeObjectSpace::AllocateRaw): only
  // then can the heap hold more than its limit with no callback having run.
  // Its counter is the one read on every return.
  HeapSpaces scratch;
  const int young_large_space = YoungLargeObjectSpace(isolate, env->agent, &scratch);
  if (young_large_space < 0) return napi_ok;
  const size_t young_large = SpaceSize(isolate, static_cast<size_t>(young_large_space));
  if (young_large == 0) return napi_ok;
  size_t committed_old = 0;
  for (size_t index : OldGenerationSpaces(env->agent, scratch)) {
    committed_old += SpaceSize(isolate, index);
  }
  size_t limit = old_generation_limit;
  if (limit == 0) {
    v8::HeapStatistics heap;
    isolate->GetHeapStatistics(&heap);
    limit = heap.heap_size_limit();
  }
  if (committed_old + young_large <= limit) return napi_ok;
  // A full collection promotes the young large objects (or frees them, if
  // they are garbage), then compares the live old generation with the limit
  // and calls the near-heap-limit callback if it is still exceeded, which
  // charges the growth or stops the env. So this stops only an env that
  // *retains* memory past its budget. The callback may create handles.
  v8::HandleScope handle_scope(isolate);
  isolate->LowMemoryNotification();
  *collected = true;
  return napi_ok;
}

// This part of cancellation neither enters JavaScript nor calls the waker.
napi_status NapiV8ClearTermination(napi_env env) {
  if (env == nullptr || env->isolate == nullptr) return napi_invalid_arg;
  if (env->agent != nullptr) {
    env->agent->termination_requested.store(false, std::memory_order_release);
  }
  env->isolate->CancelTerminateExecution();
  // Drop the termination sentinel so a later call cannot throw it as null.
  napi_v8_drop_pending_termination(env);
  return napi_ok;
}

void NapiV8WakeAfterTermination(napi_env env) {
  // Checkpoints refused during termination left work queued. Wake the host
  // again so it can take the checkpoint that runs it.
  EdgeV8Platform* platform = nullptr;
  {
    std::lock_guard<std::mutex> lock(g_runtime_mu);
    platform = g_runtime.platform.get();
  }
  if (platform != nullptr) platform->WakeForQueuedForegroundTasks(env->isolate);
}

extern "C" {

napi_status NAPI_CDECL unofficial_napi_wrap_existing_value(napi_env env,
                                                           v8::Local<v8::Value> value,
                                                           napi_value* result) {
  if (env == nullptr || value.IsEmpty() || result == nullptr) return napi_invalid_arg;
  *result = napi_v8_wrap_value(env, value);
  return (*result == nullptr) ? napi_generic_failure : napi_ok;
}

// Charges host memory the provider allocates for `env`'s isolate (messages
// today) to the embedder's budget through `charge`/`uncharge`, which take
// `context`. The isolate's charge holders share it; `release(context)` runs
// when the last one is gone. Set once, right after the env is created.
extern "C" napi_status NAPI_CDECL snapi_private_set_host_memory(
    napi_env env,
    void* context,
    int (*charge)(void*, uint32_t, uint64_t, int),
    void (*uncharge)(void*, uint32_t, uint64_t),
    void (*release)(void*)) {
  if (env == nullptr || env->agent == nullptr || charge == nullptr || uncharge == nullptr ||
      env->agent->host_memory != nullptr) {
    return napi_invalid_arg;
  }
  auto memory = std::make_shared<NapiHostMemory>();
  memory->context = context;
  memory->charge = charge;
  memory->uncharge = uncharge;
  memory->release = release;
  env->agent->host_memory = std::move(memory);
  return napi_ok;
}

// Provider-private, never imported by guests: unofficial_napi_create_env with
// the embedder's NapiWebAssemblyPolicy. The policy is an argument rather than
// an env-create option because that descriptor is also the guest's wire ABI.
// `resource_limits` nonzero: the embedder budgets or manages the isolate's
// application (napi_agent__::resource_limits), set before anything runs in it,
// including the automatic CPU profile.
extern "C" napi_status NAPI_CDECL snapi_private_create_env(
    int32_t module_api_version,
    const unofficial_napi_env_create_options* options,
    uint32_t webassembly_policy,
    uint32_t resource_limits,
    napi_env* env_out,
    unofficial_napi_env_owner* owner_out) {
  if (options != nullptr &&
      (options->size < sizeof(unofficial_napi_env_create_options) ||
       options->version != UNOFFICIAL_NAPI_ENV_CREATE_OPTIONS_VERSION)) {
    // The descriptor is not large enough to transfer guest_heap ownership.
    return napi_invalid_arg;
  }

  // Size/version validation above proves that guest_heap is present. This
  // function owns it from here on and must release it exactly once.
  unofficial_napi_guest_heap guest_heap =
      options != nullptr ? options->guest_heap : nullptr;
  NapiWebAssemblyPolicy policy = NapiWebAssemblyPolicy::kAllowUnmetered;
  if (env_out == nullptr || owner_out == nullptr ||
      !NapiWebAssemblyPolicyFromRaw(webassembly_policy, &policy)) {
    if (guest_heap != nullptr) napi_host_guest_heap_release(guest_heap);
    return napi_invalid_arg;
  }
  const bool restrict_webassembly =
      policy == NapiWebAssemblyPolicy::kRestricted;
  // Metered WebAssembly fails closed: without the lane's wasm accounting and
  // the process-wide engine limits, nothing would bound or charge it.
  if (policy == NapiWebAssemblyPolicy::kAllowMetered &&
      !EdgeV8WasmMeteringReady()) {
    if (guest_heap != nullptr) napi_host_guest_heap_release(guest_heap);
    return napi_generic_failure;
  }
  EdgeV8Platform* platform = nullptr;
  napi_status status = AcquireRuntime(&platform);
  if (status != napi_ok || platform == nullptr) {
    if (guest_heap != nullptr) napi_host_guest_heap_release(guest_heap);
    return status != napi_ok ? status : napi_generic_failure;
  }
  // Isolate and context setup runs no guest code; its reservations are
  // V8's own even though the context's lane is already bound.
  EdgeV8PageAttributionPause page_attribution_pause;

  auto allocator = std::make_shared<TrackingArrayBufferAllocator>();
  if (!allocator) {
    if (guest_heap != nullptr) napi_host_guest_heap_release(guest_heap);
    ReleaseRuntime();
    return napi_generic_failure;
  }
  if (guest_heap != nullptr) {
    // Armed before the isolate exists, so even bootstrap-time backing stores
    // are guest-memory-backed. The allocator's destructor releases the ctx on
    // every later failure path.
    allocator->set_guest_heap(guest_heap);
  }

  v8::Isolate::CreateParams params{};
  params.array_buffer_allocator_shared = allocator;
  if (options != nullptr) {
    if (options->max_young_generation_size_in_bytes > 0) {
      params.constraints.set_max_young_generation_size_in_bytes(
          options->max_young_generation_size_in_bytes);
    }
    if (options->max_old_generation_size_in_bytes > 0) {
      params.constraints.set_max_old_generation_size_in_bytes(
          options->max_old_generation_size_in_bytes);
    }
    if (options->code_range_size_in_bytes > 0) {
      params.constraints.set_code_range_size_in_bytes(
          options->code_range_size_in_bytes);
    }
    if (options->stack_limit != nullptr) {
      params.constraints.set_stack_limit(
          static_cast<uint32_t*>(options->stack_limit));
    }
  }
  ApplyNodeIsolateCreateParams(&params, options);
  v8::Isolate* isolate = CreateIsolateForEnv(platform, params);
  if (isolate == nullptr) {
    ReleaseRuntime();
    return napi_generic_failure;
  }
  if (options != nullptr && options->stack_limit != nullptr) {
    // V8 takes the limit from the constraints and then, still inside
    // Isolate::Initialize, gives the creating thread its default stack guard
    // again, which is --stack-size below where the thread's stack starts.
    // Setting it once the isolate exists is what keeps it.
    isolate->SetStackLimit(reinterpret_cast<uintptr_t>(options->stack_limit));
  }
  auto* scope = new (std::nothrow) UnofficialEnvScope(isolate, allocator);
  if (scope == nullptr) {
    DisposeIsolateAndWait(platform, isolate);
    ReleaseRuntime();
    return napi_generic_failure;
  }
  scope->agent = std::make_unique<napi_agent__>(isolate);
  scope->agent->allocator = allocator;
  scope->agent->hash_seed = GenerateHashSeed();
  scope->agent->webassembly_restricted = restrict_webassembly;
  scope->agent->resource_limits = resource_limits != 0;
  scope->agent->lane_id = snapi_v8_lane_current_id();
  // Installed under every policy: it refuses all wasm code of a restricted
  // isolate and otherwise honors each realm's allow_code_gen_wasm.
  isolate->SetAllowWasmCodeGenerationCallback(NapiV8AllowWasmCodeGeneration);

  v8::Local<v8::Context> context = v8::Context::New(isolate);
  if (context.IsEmpty() ||
      (restrict_webassembly && !RemoveWebAssemblyGlobal(context))) {
    delete scope;
    DisposeIsolateAndWait(platform, isolate);
    ReleaseRuntime();
    return napi_generic_failure;
  }
  scope->context.emplace(isolate, context);
  scope->context_scope.emplace(context);
  status = unofficial_napi_create_env_from_context(context, module_api_version, &scope->env);
  if (status != napi_ok || scope->env == nullptr) {
    delete scope;
    DisposeIsolateAndWait(platform, isolate);
    ReleaseRuntime();
    return (status == napi_ok) ? napi_generic_failure : status;
  }

  scope->cpu_profile = StartEnvCPUProfile(scope->env);
  *env_out = scope->env;
  *owner_out = reinterpret_cast<unofficial_napi_env_owner>(scope);
  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_create_env(
    int32_t module_api_version,
    const unofficial_napi_env_create_options* options,
    napi_env* env_out,
    unofficial_napi_env_owner* owner_out) {
  return snapi_private_create_env(
      module_api_version, options,
      static_cast<uint32_t>(NapiWebAssemblyPolicy::kAllowUnmetered), 0, env_out,
      owner_out);
}

napi_status ReleaseEnvScope(unofficial_napi_env_owner owner,
                            void* shutdown_pump_handle) {
  if (owner == nullptr) return napi_invalid_arg;
  auto* scope = reinterpret_cast<UnofficialEnvScope*>(owner);
  // A hook, a finalizer or a native function the release runs may call it
  // again: that call is refused, and the release under way goes on.
  if (scope->releasing) return napi_invalid_arg;
  scope->releasing = true;
  if (!scope->isolate_scope.has_value()) {
    scope->isolate_scope.emplace(scope->isolate);
  }

  napi_status status = napi_ok;
  if (scope->env != nullptr) {
    FinishEnvCPUProfile(scope->env, std::move(scope->cpu_profile));
    status = DestroyEnvInstance(scope->env);
    scope->env = nullptr;
  }
  // The env's hooks and finalizers ran; no more JavaScript.
  if (scope->agent != nullptr) scope->agent->RemoveNearHeapLimitCallback();

  v8::Isolate* isolate = scope->isolate;
  // Keeps the allocator alive until the isolate is disposed.
  std::shared_ptr<TrackingArrayBufferAllocator> allocator = scope->allocator;
  delete scope;

  if (isolate != nullptr) {
    EdgeV8Platform* platform = nullptr;
    {
      std::lock_guard<std::mutex> lock(g_runtime_mu);
      platform = g_runtime.platform.get();
    }
    DisposeIsolateAndWait(platform, isolate, shutdown_pump_handle);
  }
  allocator.reset();
  ReleaseRuntime();
  return status;
}

napi_status NAPI_CDECL unofficial_napi_release_env(unofficial_napi_env_owner owner,
                                                   struct uv_loop_s* loop) {
  return ReleaseEnvScope(owner, static_cast<void*>(loop));
}

napi_status NAPI_CDECL unofficial_napi_collect_garbage(napi_env env) {
  if (env == nullptr || env->isolate == nullptr) return napi_invalid_arg;
  // This is the production embedder API for asking V8 to reclaim as much
  // memory as possible. RequestGarbageCollectionForTesting is intentionally
  // not used: it aborts unless V8 was initialized with testing-only flags.
  env->isolate->LowMemoryNotification();
  // Realms collected now are released now, with their context tokens.
  NapiV8ReleaseCollectedRealms(env);
  return napi_ok;
}

static_assert(static_cast<int>(v8::MemoryPressureLevel::kNone) ==
                  unofficial_napi_memory_pressure_none,
              "memory pressure levels must match V8's");
static_assert(static_cast<int>(v8::MemoryPressureLevel::kModerate) ==
                  unofficial_napi_memory_pressure_moderate,
              "memory pressure levels must match V8's");
static_assert(static_cast<int>(v8::MemoryPressureLevel::kCritical) ==
                  unofficial_napi_memory_pressure_critical,
              "memory pressure levels must match V8's");

napi_status NAPI_CDECL unofficial_napi_memory_pressure(napi_env env, int32_t level) {
  if (env == nullptr || env->isolate == nullptr) return napi_invalid_arg;
  if (level < unofficial_napi_memory_pressure_none ||
      level > unofficial_napi_memory_pressure_critical) {
    return napi_invalid_arg;
  }
  // On the isolate's thread V8 handles it at once (Heap::CheckMemoryPressure)
  // and sets the level back to none: critical collects in full, with the
  // memory-reducing flags; moderate starts incremental marking with them.
  // Before V8 13.7 neither clears the compilation cache, which
  // LowMemoryNotification (CollectAllAvailableGarbage) does, so later realms
  // still find their scripts compiled. V8 13.7 and later clear it here too.
  env->isolate->MemoryPressureNotification(static_cast<v8::MemoryPressureLevel>(level));
  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_set_prepare_stack_trace_callback(
    napi_env env,
    napi_value callback) {
  if (env == nullptr || env->isolate == nullptr) return napi_invalid_arg;

  v8::Local<v8::Value> raw = callback != nullptr ? napi_v8_unwrap_value(callback) : v8::Local<v8::Value>();
  if (!raw.IsEmpty() && !raw->IsFunction()) return napi_invalid_arg;
  v8::Local<v8::Context> current_context = env->isolate->GetCurrentContext();
  if (current_context.IsEmpty()) {
    current_context = env->context();
  }

  bool has_prepare_stack_trace_callback = false;
  {
    std::lock_guard<std::mutex> lock(g_runtime_mu);
    PrepareStackTraceState& state = g_prepare_stack_trace_callbacks[env];
    v8::Local<v8::Context> principal_context = env->main_context();
    const bool use_principal_callback =
        current_context.IsEmpty() ||
        (!principal_context.IsEmpty() &&
         (current_context == principal_context ||
          NapiV8IsContextifyContext(env, current_context)));

    if (use_principal_callback) {
      state.principal_callback.Reset();
      if (!raw.IsEmpty()) {
        state.principal_callback.Reset(env->isolate, raw.As<v8::Function>());
      }
    } else {
      for (auto it = state.context_callbacks.begin(); it != state.context_callbacks.end(); ++it) {
        v8::Local<v8::Context> candidate = it->context.Get(env->isolate);
        if (!candidate.IsEmpty() && candidate == current_context) {
          it->context.Reset();
          it->callback.Reset();
          state.context_callbacks.erase(it);
          break;
        }
      }
      if (!raw.IsEmpty()) {
        PrepareStackTraceContextCallback entry;
        entry.context.Reset(env->isolate, current_context);
        entry.callback.Reset(env->isolate, raw.As<v8::Function>());
        state.context_callbacks.push_back(std::move(entry));
      }
    }

    if (state.principal_callback.IsEmpty() && state.context_callbacks.empty()) {
      g_prepare_stack_trace_callbacks.erase(env);
    } else {
      has_prepare_stack_trace_callback = true;
    }
  }

  env->isolate->SetPrepareStackTraceCallback(
      has_prepare_stack_trace_callback ? NapiPrepareStackTraceCallback : nullptr);
  return napi_ok;
}

// V8 posts some of its own deferred foreground work (most notably
// Heap::PostFinalizationRegistryCleanupTaskIfNeeded's cleanup task, run after
// GC finds a JSFinalizationRegistry with dead targets) via
// v8::TaskRunner::PostNonNestableTask on the runner EdgeV8Platform hands back
// for the isolate. That runner forwards to the guest's own enqueue callback
// when one is bound (see EdgeV8Platform::BindForegroundTaskTarget), but the
// guest is not required to bind one -- it may drive everything through
// the provider-owned event-loop checkpoint instead. Tasks posted with no guest
// target bound fall back to the stock default-platform runner, and nothing
// else ever pumps that runner's queue, so without this they are posted and
// then never run: V8 correctly collects the dead targets, but their
// FinalizationRegistry callbacks never fire. Pump it here, at the same point
// microtasks are already checkpointed, so this deferred work always gets a
// chance to run regardless of whether the guest wired up its own hook.
bool PumpPlatformForegroundTasks(napi_env env) {
  if (env == nullptr || env->isolate == nullptr) return false;
  EdgeV8Platform* platform = nullptr;
  {
    std::lock_guard<std::mutex> lock(g_runtime_mu);
    platform = g_runtime.platform.get();
  }
  if (platform != nullptr) {
    return platform->PumpPendingForegroundTasks(env->isolate);
  }
  return false;
}

// Returns false, having run no more JS, once the env terminates (a
// finalizer, a microtask or a task may terminate it).
bool DrainMicrotasksForEnv(napi_env env, bool* host_task_admitted) {
  *host_task_admitted = false;
  env->DrainFinalizerQueue();
  if (napi_v8_terminating(env)) return false;
  v8::Local<v8::Context> context = env->main_context();
  v8::MicrotaskQueue* queue = context.IsEmpty() ? nullptr : context->GetMicrotaskQueue();
  napi_microtask_checkpoint_scope__ checkpoint(env->agent);
  if (queue != nullptr) {
    queue->PerformCheckpoint(env->isolate);
  } else {
    env->isolate->PerformMicrotaskCheckpoint();
  }
  env->DrainFinalizerQueue();
  if (napi_v8_terminating(env)) return false;
  // The task may run JS too (a FinalizationRegistry's cleanup).
  *host_task_admitted = PumpPlatformForegroundTasks(env);
  return !napi_v8_terminating(env);
}

}  // extern "C"

// Process time zone and per-isolate locale overrides (DevTools'
// Emulation.setTimezoneOverride / setLocaleOverride).
//
// V8's Intl reads ICU's process default time zone on every call, and each
// isolate keeps a date cache built from it, so a time zone override is one
// per process: ICU's default is replaced, and each isolate drops its date
// cache at its next event-loop checkpoint (kSkip: no re-detection from TZ).
//
// A locale override is per isolate, as far as V8's API allows. V8 caches each
// isolate's default locale, computed from ICU's process default locale, and
// set_default_locale swaps ICU's default only while one isolate recomputes
// it. Isolate creation takes the same lock, so no other isolate caches the
// override. But other threads that read ICU's default locale during the swap
// still see it. One such read is the zone name in Date.prototype.toString,
// which an isolate keeps until its date cache is next dropped.
//
// ICU's C API is in libv8.a with V8's ICU major version as a suffix, and no
// ICU headers ship with it: the prototypes are declared here, with the
// suffix the build finds in the library (NAPI_ICU_SUFFIX). 0: the library
// exports no ICU C API, and these overrides fail with napi_generic_failure.
// The default, 74, is the ICU of the pinned prebuilt V8.
#ifndef NAPI_ICU_SUFFIX
#define NAPI_ICU_SUFFIX 74
#endif
#if NAPI_ICU_SUFFIX
#define NAPI_ICU_PASTE(name, suffix) name##_##suffix
#define NAPI_ICU_EXPAND(name, suffix) NAPI_ICU_PASTE(name, suffix)
#define NAPI_ICU(name) NAPI_ICU_EXPAND(name, NAPI_ICU_SUFFIX)
extern "C" {
void NAPI_ICU(ucal_setDefaultTimeZone)(const char16_t* zone_id, int* status);
int32_t NAPI_ICU(ucal_getCanonicalTimeZoneID)(const char16_t* id, int32_t length, char16_t* result,
                                              int32_t capacity, int8_t* is_system_id, int* status);
int32_t NAPI_ICU(uloc_forLanguageTag)(const char* tag, char* locale_id, int32_t capacity,
                                      int32_t* parsed_length, int* status);
int32_t NAPI_ICU(uloc_getName)(const char* locale_id, char* name, int32_t capacity, int* status);
void NAPI_ICU(uloc_setDefault)(const char* locale_id, int* status);
const char* NAPI_ICU(uloc_getDefault)(void);
}

// ICU's C++ TimeZone, for the two static members that V8 uses to re-detect
// the host's zone (kRedetect). The C API sets a zone only by id, and the zone
// ICU detects for a POSIX TZ such as "JST-9" has no id that recreates it.
// Nothing else of the class is declared or used.
namespace NAPI_ICU(icu) {
class TimeZone {
 public:
  TimeZone() = delete;
  static TimeZone* detectHostTimeZone();
  static void adoptDefault(TimeZone* zone);
};
}  // namespace NAPI_ICU(icu)
#endif  // NAPI_ICU_SUFFIX

namespace {

// Drops the isolate's date cache if the process zone changed since it last
// did (the isolate must be entered, or be the current one).
void RefreshTimeZoneFor(v8::Isolate* isolate, bool force) {
  const uint64_t generation = g_time_zone_generation.load(std::memory_order_acquire);
  if (generation == 0 || isolate == nullptr) return;
  if (auto* agent = napi_agent__::From(isolate)) {
    if (!force && agent->time_zone_generation == generation) return;
    agent->time_zone_generation = generation;
  }
  isolate->DateTimeConfigurationChangeNotification(v8::Isolate::TimeZoneDetection::kSkip);
}

#if NAPI_ICU_SUFFIX
// U_FAILURE: an error code above U_ZERO_ERROR (warnings are negative).
bool IcuFailed(int status) { return status > 0; }
// U_BUFFER_OVERFLOW_ERROR.
constexpr int kIcuBufferOverflow = 15;

std::u16string Utf16FromAscii(const char* text, size_t length) {
  std::u16string out;
  out.reserve(length);
  for (size_t i = 0; i < length; ++i) out.push_back(static_cast<unsigned char>(text[i]));
  return out;
}

// Runs fill(buffer, capacity, &status), an ICU call that writes a string, into
// out, and again into the size ICU asks for if the string does not fit (an
// ICU id can be longer than its tag: -u-ca- becomes @calendar=). False if ICU
// fails.
template <typename Fill>
bool FillIcuString(std::string* out, Fill fill) {
  out->resize(160);
  int status = 0;
  int32_t written = fill(out->data(), static_cast<int32_t>(out->size()), &status);
  if (status == kIcuBufferOverflow && written > 0) {
    out->resize(static_cast<size_t>(written));
    status = 0;
    written = fill(out->data(), static_cast<int32_t>(out->size()), &status);
  }
  if (IcuFailed(status) || written < 0 || static_cast<size_t>(written) > out->size()) return false;
  out->resize(static_cast<size_t>(written));
  return true;
}

// Makes ICU's default locale saved again if it is not. ICU keeps every
// default it was given, so this adds no entry (ICU can still allocate while
// it names the id, and drops a failure there).
void RestoreIcuDefaultLocale(const std::string& saved) {
  if (std::strcmp(NAPI_ICU(uloc_getDefault)(), saved.c_str()) == 0) return;
  int status = 0;
  NAPI_ICU(uloc_setDefault)(saved.c_str(), &status);
}

// ICU never frees a default locale it was given, since another thread may
// still use it: each distinct id set_default_locale swaps in stays allocated
// for the life of the process. So a process takes at most this many.
constexpr size_t kMaxDefaultLocaleIds = 1024;
// The ids swapped in so far. Under g_locale_mu. Never freed, like the
// registries at the top of the file.
std::vector<std::string>& g_default_locale_ids = *new std::vector<std::string>();
#endif  // NAPI_ICU_SUFFIX

}  // namespace

extern "C" {

napi_status NAPI_CDECL unofficial_napi_set_process_time_zone(
    const char* zone, size_t length) {
  if (zone == nullptr && length != 0) return napi_invalid_arg;
#if NAPI_ICU_SUFFIX
  std::u16string id;
  if (length > 0) {
    if (length > 128) return napi_invalid_arg;
    for (size_t i = 0; i < length; ++i) {
      const unsigned char c = static_cast<unsigned char>(zone[i]);
      if (c < 0x21 || c > 0x7e) return napi_invalid_arg;
    }
    id = Utf16FromAscii(zone, length);
    char16_t canonical[129] = {};
    int8_t system = 0;
    int status = 0;
    const int32_t written = NAPI_ICU(ucal_getCanonicalTimeZoneID)(
        id.c_str(), static_cast<int32_t>(id.size()), canonical, 128, &system, &status);
    // An unknown id canonicalizes to Etc/Unknown (or fails). A custom id
    // such as GMT+05:00 is not a system id.
    static const char16_t kUnknown[] = u"Etc/Unknown";
    if (IcuFailed(status) || written <= 0 || written > 128 || !system ||
        std::u16string(canonical, written) == kUnknown) {
      return napi_invalid_arg;
    }
  }
  // Under the lock that notify_datetime_configuration_change re-detects
  // under, so that a re-detection never lands after this and undoes it.
  std::lock_guard<std::mutex> lock(g_time_zone_mu);
  if (length > 0) {
    int status = 0;
    NAPI_ICU(ucal_setDefaultTimeZone)(id.c_str(), &status);
    if (IcuFailed(status)) return napi_generic_failure;
  } else {
    // The host's zone again, re-detected from TZ as kRedetect does. NULL:
    // ICU is out of memory, and its default zone is unchanged.
    auto* host = NAPI_ICU(icu)::TimeZone::detectHostTimeZone();
    if (host == nullptr) return napi_generic_failure;
    NAPI_ICU(icu)::TimeZone::adoptDefault(host);
  }
  g_time_zone_override = length > 0;
  g_time_zone_generation.fetch_add(1, std::memory_order_acq_rel);
  return napi_ok;
#else
  return napi_generic_failure;
#endif
}

napi_status NAPI_CDECL unofficial_napi_refresh_intl_defaults(napi_env env) {
  if (env == nullptr || env->isolate == nullptr) return napi_invalid_arg;
  RefreshTimeZoneFor(env->isolate, false);
  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_set_default_locale(napi_env env, const char* tag, size_t length) {
  if (env == nullptr || env->isolate == nullptr || (tag == nullptr && length != 0) || length > 256) {
    return napi_invalid_arg;
  }
#if NAPI_ICU_SUFFIX
  // Length 0: the process default again, with no swap.
  const bool restore = length == 0;
  // The tag's ICU id, named as ICU names a default locale it keeps
  // (uloc_getName: eng_US is en_US, und@calendar=buddhist is
  // @calendar=buddhist), so that it compares with ICU's default.
  std::string locale_id;
  if (!restore) {
    const std::string bcp47(tag, length);
    std::string from_tag;
    int32_t parsed = 0;
    const bool converted = FillIcuString(&from_tag, [&](char* out, int32_t capacity, int* status) {
      parsed = 0;
      return NAPI_ICU(uloc_forLanguageTag)(bcp47.c_str(), out, capacity, &parsed, status);
    });
    // The whole tag must parse. "und", the root locale, parses to an empty id.
    if (!converted || parsed != static_cast<int32_t>(length)) return napi_invalid_arg;
    // uloc_setDefault names the id the same way: if this fails (out of
    // memory), ICU would not take the id either.
    if (!FillIcuString(&locale_id, [&](char* out, int32_t capacity, int* status) {
          return NAPI_ICU(uloc_getName)(from_tag.c_str(), out, capacity, status);
        })) {
      return napi_generic_failure;
    }
  }
  std::lock_guard<std::mutex> lock(g_locale_mu);
  const std::string saved = NAPI_ICU(uloc_getDefault)();
  // ICU already keeps the process default (saved) and every id swapped in.
  const bool known = restore || locale_id == saved ||
                     std::find(g_default_locale_ids.begin(), g_default_locale_ids.end(),
                               locale_id) != g_default_locale_ids.end();
  if (!known && g_default_locale_ids.size() >= kMaxDefaultLocaleIds) return napi_generic_failure;
  // Drops the isolate's cached default locale (and the code that inlined
  // it) before the swap, which keeps the swap short.
  env->isolate->LocaleConfigurationChangeNotification();
  bool swapped = restore;
  bool changed = false;
  if (!restore) {
    int status = 0;
    NAPI_ICU(uloc_setDefault)(locale_id.c_str(), &status);
    // uloc_setDefault reports no failure: ICU drops its own status. ICU took
    // the id if its default now has the id's name. Out of memory, it keeps
    // its old default or installs an empty (bogus) one: the process default
    // is put back before the isolate recomputes. ICU drops some allocation
    // failures without a trace, so out of memory this check is best effort.
    const char* now = NAPI_ICU(uloc_getDefault)();
    swapped = std::strcmp(now, locale_id.c_str()) == 0;
    // Any new default is an entry ICU keeps, and counts against the bound.
    changed = std::strcmp(now, saved.c_str()) != 0;
    if (!swapped) RestoreIcuDefaultLocale(saved);
  }
  // Recomputed from ICU's default: the override, or the process default.
  (void)env->isolate->GetDefaultLocale();
  RestoreIcuDefaultLocale(saved);
  if ((swapped || changed) && !known) g_default_locale_ids.push_back(locale_id);
  return swapped ? napi_ok : napi_generic_failure;
#else
  return napi_generic_failure;
#endif
}

napi_status NAPI_CDECL unofficial_napi_event_loop_checkpoint(
    napi_env env,
    unofficial_napi_event_loop_checkpoint_mode mode,
    bool has_runnable_work,
    uint32_t* state_out) {
  (void)has_runnable_work;
  if (env == nullptr || env->isolate == nullptr) return napi_invalid_arg;
  // The checkpoint's own handles (the env's context for its microtask queue,
  // each pending dynamic import's promise) are freed here: an embedder that
  // runs checkpoints outside any handle scope of its own would otherwise
  // leave them in the env's root scope, which never closes.
  v8::HandleScope handle_scope(env->isolate);
  if (mode != unofficial_napi_event_loop_checkpoint_microtasks &&
      mode != unofficial_napi_event_loop_checkpoint_host_tasks) {
    return napi_invalid_arg;
  }
  // The process time zone changed since this isolate's last checkpoint.
  RefreshTimeZoneFor(env->isolate, false);
  // As the calls into JS: a terminating env runs none, and a termination a
  // finalizer, a microtask or a task runs into fails the checkpoint, as on
  // QuickJS, so the event loop stops instead of going on as if nothing
  // happened.
  bool host_task_admitted = false;
  if (napi_v8_terminating(env) || !DrainMicrotasksForEnv(env, &host_task_admitted)) {
    return napi_v8_fail_terminating(env);
  }
  if (state_out != nullptr) {
    *state_out = NapiV8HasPendingProviderWork(env)
                     ? unofficial_napi_event_loop_checkpoint_state_pending_provider_work
                     : unofficial_napi_event_loop_checkpoint_state_none;
    if (host_task_admitted) {
      // A task may have posted its successor. Conservatively request another
      // turn; an empty pump clears this signal without inspecting delayed work.
      *state_out |= unofficial_napi_event_loop_checkpoint_state_host_tasks_admitted |
                    unofficial_napi_event_loop_checkpoint_state_pending_provider_work;
    }
  }
  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_create_uninitialized_arraybuffer(
    napi_env env,
    size_t length,
    bool zero_fill,
    napi_value* result) {
  if (env == nullptr || env->isolate == nullptr || result == nullptr) {
    return napi_invalid_arg;
  }
  if (length == 0) {
    return napi_create_arraybuffer(env, 0, nullptr, result);
  }

  void* data = zero_fill ? std::calloc(length, 1) : std::malloc(length);
  if (data == nullptr) return napi_generic_failure;
  return CreateOwnedArrayBuffer(
      env, data, length, [](void* bytes, size_t, void*) { std::free(bytes); }, nullptr, result);
}

napi_status NAPI_CDECL unofficial_napi_terminate_execution(napi_env env) {
  if (env == nullptr || env->isolate == nullptr) return napi_invalid_arg;
  // Any thread may call this (worker.terminate() does): the agent is fixed
  // once the env exists, and its flag is atomic.
  if (env->agent != nullptr) {
    env->agent->termination_requested.store(true, std::memory_order_release);
  }
  env->isolate->TerminateExecution();
  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_cancel_terminate_execution(napi_env env) {
  const napi_status status = NapiV8ClearTermination(env);
  if (status == napi_ok) NapiV8WakeAfterTermination(env);
  return status;
}

napi_status NAPI_CDECL unofficial_napi_request_interrupt(
    napi_env env,
    unofficial_napi_interrupt_callback callback,
    void* data) {
  if (env == nullptr || env->isolate == nullptr || callback == nullptr) {
    return napi_invalid_arg;
  }

  auto* request = new (std::nothrow) InterruptRequest();
  if (request == nullptr) return napi_generic_failure;
  request->env = env;
  request->callback = callback;
  request->data = data;

  env->isolate->RequestInterrupt(
      [](v8::Isolate* isolate, void* raw) {
        std::unique_ptr<InterruptRequest> request(
            static_cast<InterruptRequest*>(raw));
        if (request == nullptr || request->env == nullptr ||
            request->callback == nullptr ||
            request->env->isolate != isolate) {
          return;
        }
        // Interrupt callbacks run in the env's own realm.
        v8::HandleScope handle_scope(isolate);
        v8::Local<v8::Context> context = request->env->main_context();
        if (context.IsEmpty()) return;
        v8::Context::Scope context_scope(context);
        napi_realm_frame_scope__ realm_frame(request->env, nullptr);
        // The N-API interrupt callback may call back into JavaScript.
        v8::Isolate::AllowJavascriptExecutionScope allow_js(isolate);
        request->callback(request->env, request->data);
        napi_v8_keep_terminating_after_interrupt(request->env);
      },
      request);
  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_structured_clone(
    napi_env env,
    napi_value value,
    napi_value transfer_list_or_null,
    napi_value* result_out) {
  return StructuredCloneImpl(env, value, transfer_list_or_null, result_out);
}

namespace {

napi_status ThrowCloneOutOfMemory(napi_env env) {
  v8::TryCatch try_catch(env->isolate);
  env->isolate->ThrowException(v8::Exception::Error(
      v8::String::NewFromUtf8Literal(env->isolate,
                                     "Data cannot be cloned, out of memory.")));
  napi_v8_set_last_exception(env, try_catch.Exception(), try_catch.Message());
  return napi_pending_exception;
}

}  // namespace

// When the isolate has host memory (a budgeted embedder), every byte the
// message holds is charged before it is allocated, softly: a message that
// does not fit is the engine's out-of-memory clone error, which the sender can
// catch. The message returns the bytes when it is taken or dropped.
napi_status NAPI_CDECL unofficial_napi_message_create(
    napi_env env,
    napi_value value,
    unofficial_napi_message* message_out) {
  if (env == nullptr || env->isolate == nullptr || value == nullptr || message_out == nullptr) {
    return napi_invalid_arg;
  }
  NAPI_V8_RETURN_IF_TERMINATING(env);
  *message_out = nullptr;

  v8::Isolate* isolate = env->isolate;
  v8::HandleScope handle_scope(isolate);
  v8::Local<v8::Context> context = env->context();
  v8::Context::Scope context_scope(context);

  NapiHostCharge charge;
  if (env->agent != nullptr && env->agent->host_memory != nullptr) {
    charge = NapiHostCharge(env->agent->host_memory, NapiHostMemory::kSerializedMessage);
  }
  v8::Local<v8::Value> input = napi_v8_unwrap_value(value);
  StructuredCloneSerializerDelegate serializer_delegate(isolate, &charge);
  v8::ValueSerializer serializer(isolate, &serializer_delegate);

  const napi_status write_status = WriteCloneValue(env, context, serializer, input);
  if (write_status != napi_ok) return write_status;

  std::pair<uint8_t*, size_t> released = serializer.Release();
  if (released.first == nullptr) return napi_generic_failure;
  std::unique_ptr<uint8_t, FreeDeleter> data(released.first);
  // The serializer already charged the buffer and side tables.
  if (!charge.Grow(sizeof(SerializedClonePayload), /*soft=*/true)) {
    return ThrowCloneOutOfMemory(env);
  }
  auto* payload = new (std::nothrow) SerializedClonePayload();
  if (payload == nullptr) return napi_generic_failure;
  payload->charge = std::move(charge);
  payload->data = std::move(data);
  payload->size = released.second;
  payload->shared_array_buffers = serializer_delegate.TakeSharedArrayBuffers();
  payload->wasm_modules = serializer_delegate.TakeWasmModules();
  payload->sender_allows_webassembly = EnvAllowsWebAssembly(env);
  payload->sender_lane = EnvLaneId(env);
  *message_out = reinterpret_cast<unofficial_napi_message>(payload);
  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_message_take(
    napi_env env,
    unofficial_napi_message message,
    napi_value* result_out) {
  if (message == nullptr) return napi_invalid_arg;
  std::unique_ptr<SerializedClonePayload> payload(
      reinterpret_cast<SerializedClonePayload*>(message));
  if (env == nullptr || env->isolate == nullptr || result_out == nullptr) {
    return napi_invalid_arg;
  }
  *result_out = nullptr;
  // The message is consumed either way. A terminating env keeps its
  // termination: a refused message or a deserializer error must not replace
  // it with an ordinary exception.
  NAPI_V8_RETURN_IF_TERMINATING(env);

  v8::Isolate* isolate = env->isolate;
  v8::EscapableHandleScope handle_scope(isolate);
  v8::Local<v8::Context> context = env->context();
  v8::Context::Scope context_scope(context);

  v8::Local<v8::Value> output;
  napi_status deserialize_status = DeserializeTransferredClone(
      env,
      payload->data.get(),
      payload->size,
      payload->array_buffers,
      payload->shared_array_buffers,
      payload->wasm_modules,
      payload->sender_allows_webassembly,
      payload->sender_lane,
      &output);
  if (deserialize_status != napi_ok) return deserialize_status;

  *result_out = napi_v8_wrap_value(env, handle_scope.Escape(output));
  return *result_out == nullptr ? napi_generic_failure : napi_ok;
}

void NAPI_CDECL unofficial_napi_message_drop(unofficial_napi_message message) {
  delete reinterpret_cast<SerializedClonePayload*>(message);
}

napi_status NAPI_CDECL unofficial_napi_create_trusted_script(
    napi_env env, napi_value source, napi_value* result) {
  if (env == nullptr || env->isolate == nullptr || source == nullptr || result == nullptr)
    return napi_invalid_arg;
  *result = nullptr;
  NAPI_V8_RETURN_IF_TERMINATING(env);
  auto raw_source = napi_v8_unwrap_value(source);
  if (raw_source.IsEmpty() || !raw_source->IsString()) return napi_string_expected;
  auto* isolate = env->isolate;
  v8::EscapableHandleScope handles(isolate);
  auto context = env->context();
  v8::Context::Scope context_scope(context);
  // One code-like template per agent. A fresh template per call would
  // leave each instantiation in the context's template cache.
  v8::Local<v8::ObjectTemplate> shape;
  if (env->agent->trusted_script_template.IsEmpty()) {
    shape = v8::FunctionTemplate::New(isolate)->InstanceTemplate();
    shape->SetCodeLike();
    env->agent->trusted_script_template.Reset(isolate, shape);
  } else {
    shape = env->agent->trusted_script_template.Get(isolate);
  }
  const bool first_on_isolate = env->agent->trusted_script_key.IsEmpty();
  if (first_on_isolate) {
    env->agent->trusted_script_key.Reset(isolate, v8::Private::New(isolate,
        v8::String::NewFromUtf8Literal(isolate, "TrustedScript source")));
  }
  auto key = env->agent->trusted_script_key.Get(isolate);
  // Install the hook once per isolate, with its brand. A hook the embedder
  // installs afterwards replaces it, and is not overwritten here again.
  if (first_on_isolate) {
    isolate->SetModifyCodeGenerationFromStringsCallback(TrustedCodeGeneration);
  }
  v8::Local<v8::Object> object;
  if (!shape->NewInstance(context).ToLocal(&object) ||
      !object->SetPrivate(context, key, raw_source).FromMaybe(false))
    return napi_generic_failure;
  // A native default stringifier makes Function(trustedSource) work before
  // an embedder replaces the prototype with its own TrustedScript WebIDL one.
  auto prototype = v8::Object::New(isolate);
  v8::Local<v8::Function> stringify;
  if (!v8::Function::New(context, TrustedScriptToString).ToLocal(&stringify) ||
      !prototype->DefineOwnProperty(context,
          v8::String::NewFromUtf8Literal(isolate, "toString"), stringify,
          v8::DontEnum).FromMaybe(false) ||
      !object->SetPrototype(context, prototype).FromMaybe(false)) return napi_generic_failure;
  *result = napi_v8_wrap_value(env, handles.Escape(object));
  return *result ? napi_ok : napi_generic_failure;
}

napi_status NAPI_CDECL unofficial_napi_is_executing_js(napi_env env, bool* result) {
  if (env == nullptr || env->isolate == nullptr || result == nullptr) return napi_invalid_arg;
  *result = false;
  auto* isolate = env->isolate;
  v8::HandleScope handles(isolate);
  auto stack = v8::StackTrace::CurrentStackTrace(isolate, 1,
      v8::StackTrace::kExposeFramesAcrossSecurityOrigins);
  auto* queue = env->context()->GetMicrotaskQueue();
  *result = stack->GetFrameCount() != 0 ||
            (queue != nullptr && queue->IsRunningMicrotasks()) ||
            v8::MicrotasksScope::IsRunningMicrotasks(isolate) ||
            env->agent->microtask_checkpoints != 0;
  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_enqueue_microtask(napi_env env, napi_value callback) {
  if (env == nullptr || env->isolate == nullptr || callback == nullptr) return napi_invalid_arg;
  v8::Local<v8::Value> raw = napi_v8_unwrap_value(callback);
  if (!raw->IsFunction()) return napi_function_expected;
  env->context()->GetMicrotaskQueue()->EnqueueMicrotask(env->isolate, raw.As<v8::Function>());
  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_set_promise_reject_callback(napi_env env,
                                                                   napi_value callback) {
  if (env == nullptr || env->isolate == nullptr || callback == nullptr) return napi_invalid_arg;
  v8::Local<v8::Value> raw = napi_v8_unwrap_value(callback);
  if (!raw->IsFunction()) return napi_function_expected;
  env->promise_reject_callback.Reset(env->isolate, raw.As<v8::Function>());
  env->isolate->SetPromiseRejectCallback(PromiseRejectCallback);
  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_set_promise_hooks(napi_env env,
                                                         napi_value init,
                                                         napi_value before,
                                                         napi_value after,
                                                         napi_value resolve) {
  if (env == nullptr || env->isolate == nullptr) return napi_invalid_arg;

  std::array<v8::Local<v8::Function>, 4> hooks;
  if (!GetPromiseHookFunction(env, init, &hooks[0]) ||
      !GetPromiseHookFunction(env, before, &hooks[1]) ||
      !GetPromiseHookFunction(env, after, &hooks[2]) ||
      !GetPromiseHookFunction(env, resolve, &hooks[3])) {
    return napi_function_expected;
  }

  for (size_t i = 0; i < hooks.size(); ++i) {
    env->promise_hooks[i].Reset();
    if (!hooks[i].IsEmpty()) {
      env->promise_hooks[i].Reset(env->isolate, hooks[i]);
    }
  }
#ifndef V8_ENABLE_JAVASCRIPT_PROMISE_HOOKS
  const bool has_hooks = HasPromiseHooks(env->promise_hooks);
#endif

#ifdef V8_ENABLE_JAVASCRIPT_PROMISE_HOOKS
  NapiV8ApplyPromiseHooksToContext(env, env->main_context());
  NapiV8ApplyPromiseHooksToContextifyContexts(env);
#else
  env->isolate->SetPromiseHook(has_hooks ? PromiseHookCallback : nullptr);
#endif
  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_get_promise_details(napi_env env,
                                                           napi_value promise,
                                                           int32_t* state_out,
                                                           napi_value* result_out,
                                                           bool* has_result_out) {
  if (env == nullptr || promise == nullptr || state_out == nullptr) return napi_invalid_arg;
  v8::Local<v8::Value> raw = napi_v8_unwrap_value(promise);
  if (raw.IsEmpty() || !raw->IsPromise()) return napi_invalid_arg;

  v8::Local<v8::Promise> p = raw.As<v8::Promise>();
  const v8::Promise::PromiseState state = p->State();
  *state_out = static_cast<int32_t>(state);

  const bool has_result = state != v8::Promise::PromiseState::kPending;
  if (has_result_out != nullptr) *has_result_out = has_result;

  if (result_out != nullptr) {
    *result_out = nullptr;
    if (has_result) {
      *result_out = napi_v8_wrap_value(env, p->Result());
      if (*result_out == nullptr) return napi_generic_failure;
    }
  }

  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_get_error_metadata(
    napi_env env,
    napi_value error,
    unofficial_napi_error_metadata_mode mode,
    unofficial_napi_error_metadata* out) {
  return unofficial_napi_internal::GetErrorMetadata(env, error, mode, out);
}

napi_status NAPI_CDECL unofficial_napi_configure_source_maps(
    napi_env env,
    bool enabled,
    napi_value callback) {
  return unofficial_napi_internal::ConfigureSourceMaps(env, enabled, callback);
}

napi_status NAPI_CDECL unofficial_napi_preserve_error_source_message(
    napi_env env,
    napi_value error) {
  return unofficial_napi_internal::PreserveErrorSourceMessage(env, error);
}

napi_status NAPI_CDECL unofficial_napi_mark_promise_as_handled(
    napi_env env,
    napi_value promise) {
  if (env == nullptr || promise == nullptr) return napi_invalid_arg;
  // A rejected promise calls the reject callback, JS.
  NAPI_V8_RETURN_IF_TERMINATING(env);

  v8::Local<v8::Value> raw = napi_v8_unwrap_value(promise);
  if (raw.IsEmpty() || !raw->IsPromise()) return napi_invalid_arg;

  v8::Isolate* isolate = env->isolate;
  v8::HandleScope handle_scope(isolate);
  v8::Local<v8::Context> context = env->context();
  v8::Context::Scope context_scope(context);
  v8::Local<v8::Promise> local_promise = raw.As<v8::Promise>();
  if (local_promise->State() != v8::Promise::PromiseState::kRejected) {
    return napi_ok;
  }

  // The reject callback is dispatched by the agent's principal env, as in
  // PromiseRejectCallback.
  napi_agent__* agent = env->agent;
  napi_env reject_env = agent != nullptr ? agent->principal_env : nullptr;
  if (reject_env == nullptr || reject_env->promise_reject_callback.IsEmpty()) {
    return napi_ok;
  }
  v8::Local<v8::Function> callback = reject_env->promise_reject_callback.Get(isolate);

  v8::Local<v8::Value> args[3] = {
      v8::Integer::New(
          isolate,
          static_cast<int32_t>(v8::PromiseRejectEvent::kPromiseHandlerAddedAfterReject)),
      local_promise,
      v8::Undefined(isolate),
  };
  v8::TryCatch try_catch(isolate);
  v8::MaybeLocal<v8::Value> maybe_result =
      callback->Call(context, v8::Undefined(isolate), 3, args);
  if (maybe_result.IsEmpty()) {
    if (try_catch.HasCaught() && !try_catch.HasTerminated()) {
      try_catch.ReThrow();
      return napi_pending_exception;
    }
    return napi_generic_failure;
  }
  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_get_proxy_details(napi_env env,
                                                         napi_value proxy,
                                                         napi_value* target_out,
                                                         napi_value* handler_out) {
  if (env == nullptr || proxy == nullptr || target_out == nullptr || handler_out == nullptr) {
    return napi_invalid_arg;
  }

  v8::Local<v8::Value> raw = napi_v8_unwrap_value(proxy);
  if (raw.IsEmpty() || !raw->IsProxy()) return napi_invalid_arg;

  v8::Local<v8::Proxy> p = raw.As<v8::Proxy>();
  *target_out = napi_v8_wrap_value(env, p->GetTarget());
  *handler_out = napi_v8_wrap_value(env, p->GetHandler());
  if (*target_out == nullptr || *handler_out == nullptr) return napi_generic_failure;
  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_preview_entries(napi_env env,
                                                       napi_value value,
                                                       napi_value* entries_out,
                                                       bool* is_key_value_out) {
  if (env == nullptr || value == nullptr || entries_out == nullptr || is_key_value_out == nullptr) {
    return napi_invalid_arg;
  }

  v8::Local<v8::Value> raw = napi_v8_unwrap_value(value);
  if (raw.IsEmpty() || !raw->IsObject()) return napi_invalid_arg;

  bool is_key_value = false;
  v8::Local<v8::Array> entries;
  if (!raw.As<v8::Object>()->PreviewEntries(&is_key_value).ToLocal(&entries)) {
    return napi_generic_failure;
  }
  *entries_out = napi_v8_wrap_value(env, entries);
  if (*entries_out == nullptr) return napi_generic_failure;
  *is_key_value_out = is_key_value;
  return napi_ok;
}

namespace {

napi_status GetCallSitesImpl(napi_env env,
                             uint32_t frames,
                             uint32_t skip_frames,
                             napi_value* callsites_out) {
  if (env == nullptr || env->isolate == nullptr || callsites_out == nullptr) return napi_invalid_arg;
  if (frames < 1 || frames > 200) return napi_invalid_arg;

  v8::Isolate* isolate = env->isolate;
  v8::EscapableHandleScope scope(isolate);
  v8::Local<v8::Context> context = env->context();

  v8::Local<v8::StackTrace> stack = v8::StackTrace::CurrentStackTrace(isolate, frames + skip_frames);
  const int frame_count = stack->GetFrameCount();
  const int start_index = frame_count > 0 ? static_cast<int>(skip_frames) : 0;
  const int available = frame_count - start_index;
  uint32_t count = available > 0 ? static_cast<uint32_t>(available) : 0;
  if (count > frames) count = frames;
  v8::Local<v8::Array> out = v8::Array::New(isolate, count);

  auto set_named = [&](v8::Local<v8::Object> obj, const char* key, v8::Local<v8::Value> value) -> bool {
    v8::Local<v8::String> k;
    if (!v8::String::NewFromUtf8(isolate, key, v8::NewStringType::kInternalized).ToLocal(&k)) return false;
    return obj->Set(context, k, value).FromMaybe(false);
  };

  for (uint32_t out_index = 0; out_index < count; ++out_index) {
    const int i = start_index + static_cast<int>(out_index);
    v8::Local<v8::StackFrame> frame = stack->GetFrame(isolate, i);
    v8::Local<v8::Object> callsite = v8::Object::New(isolate);
    if (callsite->SetPrototype(context, v8::Null(isolate)).IsNothing()) return napi_generic_failure;

    v8::Local<v8::Value> function_name = frame->GetFunctionName();
    if (function_name.IsEmpty()) function_name = v8::String::Empty(isolate);

    v8::Local<v8::Value> script_name = frame->GetScriptName();
    if (script_name.IsEmpty()) script_name = v8::String::Empty(isolate);
    const std::string script_id = std::to_string(frame->GetScriptId());
    v8::Local<v8::String> script_id_v8;
    if (!v8::String::NewFromUtf8(isolate,
                                 script_id.data(),
                                 v8::NewStringType::kNormal,
                                 static_cast<int>(script_id.size()))
             .ToLocal(&script_id_v8)) {
      return napi_generic_failure;
    }

    const uint32_t line = frame->GetLineNumber();
    const uint32_t col = frame->GetColumn();
    if (!set_named(callsite, "functionName", function_name) ||
        !set_named(callsite, "scriptId", script_id_v8) ||
        !set_named(callsite, "scriptName", script_name) ||
        !set_named(callsite, "lineNumber", v8::Integer::NewFromUnsigned(isolate, line)) ||
        !set_named(callsite, "columnNumber", v8::Integer::NewFromUnsigned(isolate, col)) ||
        !set_named(callsite, "column", v8::Integer::NewFromUnsigned(isolate, col)) ||
        out->Set(context, out_index, callsite).IsNothing()) {
      return napi_generic_failure;
    }
  }

  *callsites_out = napi_v8_wrap_value(env, scope.Escape(out));
  if (*callsites_out == nullptr) return napi_generic_failure;
  return napi_ok;
}

}  // namespace

napi_status NAPI_CDECL unofficial_napi_get_call_sites(napi_env env,
                                                      uint32_t frames,
                                                      napi_value* callsites_out) {
  return GetCallSitesImpl(env, frames, 1, callsites_out);
}

napi_status NAPI_CDECL unofficial_napi_arraybuffer_view_has_buffer(napi_env env,
                                                                   napi_value value,
                                                                   bool* result_out) {
  if (env == nullptr || value == nullptr || result_out == nullptr) return napi_invalid_arg;
  v8::Local<v8::Value> raw = napi_v8_unwrap_value(value);
  if (raw.IsEmpty() || !raw->IsArrayBufferView()) return napi_invalid_arg;
  *result_out = raw.As<v8::ArrayBufferView>()->HasBuffer();
  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_get_constructor_name(napi_env env,
                                                            napi_value value,
                                                            napi_value* name_out) {
  if (env == nullptr || value == nullptr || name_out == nullptr) return napi_invalid_arg;
  v8::Local<v8::Value> raw = napi_v8_unwrap_value(value);
  if (raw.IsEmpty() || !raw->IsObject()) return napi_invalid_arg;
  v8::Local<v8::String> name = raw.As<v8::Object>()->GetConstructorName();
  *name_out = napi_v8_wrap_value(env, name);
  return *name_out == nullptr ? napi_generic_failure : napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_create_private_symbol(napi_env env,
                                                             const char* utf8description,
                                                             size_t length,
                                                             napi_value* result_out) {
  if (env == nullptr || env->isolate == nullptr || result_out == nullptr) return napi_invalid_arg;
  NAPI_V8_RETURN_IF_TERMINATING(env);
  if (utf8description == nullptr && length > 0) return napi_invalid_arg;
  // V8 takes an int length: a larger one would turn negative and make V8
  // run strlen.
  if (length != NAPI_AUTO_LENGTH &&
      length > static_cast<size_t>(std::numeric_limits<int>::max())) {
    return napi_invalid_arg;
  }

  v8::Isolate* isolate = env->isolate;
  v8::EscapableHandleScope scope(isolate);
  v8::Local<v8::Context> context = env->context();

  const char* description = utf8description != nullptr ? utf8description : "";
  const int v8_length = (length == NAPI_AUTO_LENGTH) ? -1 : static_cast<int>(length);
  v8::Local<v8::String> desc;
  if (!v8::String::NewFromUtf8(isolate, description, v8::NewStringType::kInternalized, v8_length)
           .ToLocal(&desc)) {
    return napi_generic_failure;
  }

  v8::Local<v8::Private> priv = v8::Private::ForApi(isolate, desc);
  v8::Local<v8::ObjectTemplate> tmpl = v8::ObjectTemplate::New(isolate);
  tmpl->Set(v8::String::NewFromUtf8Literal(isolate, "value"), priv);

  v8::Local<v8::Object> holder;
  if (!tmpl->NewInstance(context).ToLocal(&holder)) {
    return napi_generic_failure;
  }

  v8::Local<v8::Value> symbol_value;
  if (!holder->Get(context, v8::String::NewFromUtf8Literal(isolate, "value")).ToLocal(&symbol_value)) {
    return napi_generic_failure;
  }

  *result_out = napi_v8_wrap_value(env, scope.Escape(symbol_value));
  return *result_out == nullptr ? napi_generic_failure : napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_get_own_non_index_properties(
    napi_env env,
    napi_value value,
    uint32_t filter_bits,
    napi_value* result_out) {
  if (env == nullptr || value == nullptr || result_out == nullptr) {
    return napi_invalid_arg;
  }
  NAPI_V8_RETURN_IF_TERMINATING(env);
  v8::Local<v8::Value> raw = napi_v8_unwrap_value(value);
  if (raw.IsEmpty() || !raw->IsObject()) return napi_object_expected;

  v8::TryCatch try_catch(env->isolate);
  v8::Local<v8::Array> properties;
  if (!raw.As<v8::Object>()
           ->GetPropertyNames(env->context(),
                              v8::KeyCollectionMode::kOwnOnly,
                              static_cast<v8::PropertyFilter>(filter_bits),
                              v8::IndexFilter::kSkipIndices)
           .ToLocal(&properties)) {
    if (try_catch.HasTerminated()) return napi_v8_fail_terminating(env);
    if (try_catch.HasCaught()) {
      napi_v8_set_last_exception(
          env, try_catch.Exception(), try_catch.Message());
      return napi_pending_exception;
    }
    return napi_generic_failure;
  }

  *result_out = napi_v8_wrap_value(env, properties);
  return *result_out == nullptr ? napi_generic_failure : napi_ok;
}

namespace {

// unofficial_napi_is_lazy_data_property, and the getter once an initializer
// returns, read one descriptor while a probe of their isolate is active.
// Every lazy getter of that isolate then throws without calling its
// initializer, which leaves its property lazy (V8 replaces it only after a
// getter that returns). The getter of the property looked for (that holder
// and name and, when `definition` is set, that definition) also notes the
// hit, so a native getter that reads another lazy property while the
// descriptor is read cannot make a false positive. The probes active on a
// thread form a stack, newest first. A getter uses the newest probe of its
// own isolate: a native getter can enter another isolate, probe there, and
// come back, and the outer probe still holds. A lazy getter of an isolate
// with no active probe runs as usual.
struct LazyDataProbe {
  v8::Isolate* isolate;
  v8::Local<v8::Object> holder;
  v8::Local<v8::Name> name;
  v8::Local<v8::Value> definition;
  LazyDataProbe* outer;
  bool hit;
};
thread_local LazyDataProbe* g_lazy_data_probes = nullptr;

// The lazy properties whose initializers are running on this thread.
struct LazyDataInitialization {
  v8::Local<v8::Object> holder;
  v8::Local<v8::Name> name;
};
thread_local std::vector<LazyDataInitialization> g_lazy_data_initializations;

enum class LazyDataCheck { kNotLazy, kLazy, kTerminated };

// Whether `holder`'s own `name` is still a lazy data property (its getter is
// LazyDataPropertyGetter), from the definition `definition` if that is set.
// Reading the descriptor throws in probe mode, which changes nothing. Another
// native accessor's getter, which that read calls, can terminate execution:
// kTerminated then. The TryCatch keeps the termination with V8 when JS is on
// the stack and drops it otherwise, as for any other call.
LazyDataCheck CheckLazyDataProperty(v8::Isolate* isolate,
                                    v8::Local<v8::Context> context,
                                    v8::Local<v8::Object> holder,
                                    v8::Local<v8::Name> name,
                                    v8::Local<v8::Value> definition) {
  bool accessor = false;
  {
    v8::TryCatch try_catch(isolate);
    try_catch.SetCaptureMessage(false);
    if (!holder->HasRealNamedCallbackProperty(context, name).To(&accessor)) {
      return try_catch.HasTerminated() ? LazyDataCheck::kTerminated : LazyDataCheck::kNotLazy;
    }
  }
  if (!accessor) return LazyDataCheck::kNotLazy;
  // A JS accessor pair's descriptor calls nothing, and a lazy property's
  // getter throws here. Another native accessor's getter runs: V8's own have
  // no side effects.
  LazyDataProbe probe{isolate, holder, name, definition, g_lazy_data_probes, false};
  g_lazy_data_probes = &probe;
  bool terminated = false;
  {
    v8::TryCatch try_catch(isolate);
    // The throw is only a signal: no message, no stack trace.
    try_catch.SetCaptureMessage(false);
    v8::MaybeLocal<v8::Value> descriptor = holder->GetOwnPropertyDescriptor(context, name);
    (void)descriptor;
    terminated = try_catch.HasTerminated();
  }
  g_lazy_data_probes = probe.outer;
  if (terminated) return LazyDataCheck::kTerminated;
  return probe.hit ? LazyDataCheck::kLazy : LazyDataCheck::kNotLazy;
}

// The getter of every unofficial_napi_define_lazy_data_properties property.
// Its data is the definition: an array, made by each define call, that holds
// the initializer. V8 replaces the property with the value the getter returns
// (Object::SetLazyDataProperty), in place, keeping its attributes. It CHECKs
// that the property is still an accessor then (a fatal error otherwise), so a
// read from the initializer itself, or an initializer that changed the
// property, throws here instead of returning.
void LazyDataPropertyGetter(v8::Local<v8::Name> name,
                            const v8::PropertyCallbackInfo<v8::Value>& info) {
  v8::Isolate* isolate = info.GetIsolate();
  v8::Local<v8::Value> definition = info.DataV2().As<v8::Value>();
  // The holder, not the receiver (a read through a prototype); the global
  // proxy for a property of a global object.
  v8::Local<v8::Object> holder = info.Holder();
  for (LazyDataProbe* probe = g_lazy_data_probes; probe != nullptr; probe = probe->outer) {
    if (probe->isolate != isolate) continue;
    if (holder == probe->holder && name->StrictEquals(probe->name) &&
        (probe->definition.IsEmpty() || definition == probe->definition)) {
      probe->hit = true;
    }
    isolate->ThrowException(v8::Undefined(isolate));
    return;
  }
  if (definition.IsEmpty() || !definition->IsArray()) return;
  v8::Local<v8::Value> raw_initializer;
  if (!definition.As<v8::Array>()->Get(isolate->GetCurrentContext(), 0).ToLocal(&raw_initializer) ||
      !raw_initializer->IsFunction()) {
    return;
  }
  v8::Local<v8::Function> initializer = raw_initializer.As<v8::Function>();
  // The initializer's realm, whatever context reads the property.
  v8::Local<v8::Context> context;
  if (!initializer->GetCreationContext(isolate).ToLocal(&context))
    context = isolate->GetCurrentContext();
  v8::Context::Scope context_scope(context);
  for (const auto& running : g_lazy_data_initializations) {
    if (running.holder == holder && running.name->StrictEquals(name)) {
      isolate->ThrowException(v8::Exception::RangeError(v8::String::NewFromUtf8Literal(
          isolate, "A lazy property was read by its own initializer")));
      return;
    }
  }
  g_lazy_data_initializations.push_back({holder, name});
  v8::Local<v8::Value> argv[] = {name};
  v8::Local<v8::Value> value;
  // A throw stays pending: the read throws it and the property stays lazy.
  const bool returned = initializer->Call(context, holder, 1, argv).ToLocal(&value);
  g_lazy_data_initializations.pop_back();
  if (!returned) return;
  switch (CheckLazyDataProperty(isolate, context, holder, name, definition)) {
    case LazyDataCheck::kLazy:
      info.GetReturnValue().Set(value);
      return;
    case LazyDataCheck::kNotLazy:
      // Assigned, deleted or replaced meanwhile (by another lazy definition
      // too): it keeps that.
      isolate->ThrowException(v8::Exception::TypeError(v8::String::NewFromUtf8Literal(
          isolate, "A lazy property changed while its initializer ran")));
      return;
    case LazyDataCheck::kTerminated:
      // The termination is pending: an exception thrown now would replace it.
      return;
  }
}

// Whether `name` is an array index ("0" to "4294967294"), which V8 would
// define as an element: an array's length would not cover it.
bool IsArrayIndexName(v8::Isolate* isolate, v8::Local<v8::Name> name) {
  if (!name->IsString()) return false;
  v8::Local<v8::String> string = name.As<v8::String>();
  const int length = string->Length();
  if (length < 1 || length > 10) return false;
  uint16_t chars[10];
  string->WriteV2(isolate, 0, static_cast<uint32_t>(length), chars);
  if (chars[0] == '0') return length == 1;
  uint64_t index = 0;
  for (int i = 0; i < length; ++i) {
    if (chars[i] < '0' || chars[i] > '9') return false;
    index = index * 10 + (chars[i] - '0');
  }
  return index <= 4294967294u;
}

// Whether `name` is a canonical numeric string: "-0", or a string that
// ToString(ToNumber(name)) gives back ("1.5", "-1", "Infinity", "NaN",
// "4294967295"). A typed array takes every such name for an integer index,
// so it can have no own property by that name, but V8 would define one.
bool IsCanonicalNumericString(v8::Isolate* isolate,
                              v8::Local<v8::Context> context,
                              v8::Local<v8::Name> name) {
  if (!name->IsString()) return false;
  v8::Local<v8::String> string = name.As<v8::String>();
  if (string->StringEquals(v8::String::NewFromUtf8Literal(isolate, "-0"))) return true;
  v8::Local<v8::Number> number;
  v8::Local<v8::String> canonical;
  // Neither conversion runs JS or can throw; a failure would refuse the name.
  if (!string->ToNumber(context).ToLocal(&number) ||
      !number->ToString(context).ToLocal(&canonical)) {
    return true;
  }
  return canonical->StringEquals(string);
}

}  // namespace

napi_status NAPI_CDECL unofficial_napi_define_lazy_data_properties(
    napi_env env,
    napi_value object,
    napi_value names,
    napi_value initializer,
    napi_property_attributes attributes) {
  if (env == nullptr || env->isolate == nullptr || object == nullptr || names == nullptr ||
      initializer == nullptr) {
    return napi_invalid_arg;
  }
  if ((attributes & ~(napi_writable | napi_enumerable | napi_configurable)) != 0) {
    return napi_invalid_arg;
  }
  v8::Isolate* isolate = env->isolate;
  // Reading `names` can run JS: entering V8 while terminating would cancel the
  // termination.
  NAPI_V8_RETURN_IF_TERMINATING(env);
  v8::HandleScope handles(isolate);
  v8::Local<v8::Value> raw_object = napi_v8_unwrap_value(object);
  v8::Local<v8::Value> raw_names = napi_v8_unwrap_value(names);
  v8::Local<v8::Value> raw_initializer = napi_v8_unwrap_value(initializer);
  if (raw_object.IsEmpty() || !raw_object->IsObject()) return napi_object_expected;
  if (raw_names.IsEmpty() || !raw_names->IsArray()) return napi_array_expected;
  if (raw_initializer.IsEmpty() || !raw_initializer->IsFunction()) return napi_function_expected;
  // V8 defines no accessor on a proxy; its traps are author code.
  if (raw_object->IsProxy()) return napi_generic_failure;
  // An embedder's named interceptor sees the descriptor reads that tell a
  // lazy property from a changed one (after an initializer returns), and
  // could fake or change what they find: a false TypeError on every read, or
  // V8's CHECK.
  if (raw_object.As<v8::Object>()->HasNamedLookupInterceptor()) return napi_generic_failure;
  const bool typed_array = raw_object->IsTypedArray();
  v8::Local<v8::Context> context = env->context();
  v8::Context::Scope context_scope(context);
  v8::TryCatch try_catch(isolate);
  auto caught = [&]() {
    if (!try_catch.HasCaught()) return napi_generic_failure;
    // A termination stays with V8; there is no exception to hand over.
    if (!try_catch.HasTerminated()) {
      napi_v8_set_last_exception(env, try_catch.Exception(), try_catch.Message());
    }
    return napi_pending_exception;
  };
  // Every name first, so a bad one defines nothing. The length can be up to
  // 2^32 - 1 with holes, so the reserve is bounded.
  v8::Local<v8::Array> list = raw_names.As<v8::Array>();
  const uint32_t count = list->Length();
  std::vector<v8::Local<v8::Name>> keys;
  keys.reserve(std::min<uint32_t>(count, 1024));
  for (uint32_t i = 0; i < count; ++i) {
    v8::Local<v8::Value> key;
    if (!list->Get(context, i).ToLocal(&key)) return caught();
    if (!key->IsName() || IsArrayIndexName(isolate, key.As<v8::Name>()) ||
        (typed_array && IsCanonicalNumericString(isolate, context, key.As<v8::Name>()))) {
      return napi_name_expected;
    }
    keys.push_back(key.As<v8::Name>());
  }
  int flags = v8::None;
  if ((attributes & napi_writable) == 0) flags |= v8::ReadOnly;
  if ((attributes & napi_enumerable) == 0) flags |= v8::DontEnum;
  if ((attributes & napi_configurable) == 0) flags |= v8::DontDelete;
  // One definition per call, so the getter can tell its property from one a
  // later call made on the same name.
  // This bookkeeping object must not retain a realm entered only for the
  // define call. The initializer already keeps its own creation realm alive.
  v8::Local<v8::Value> definition;
  {
    v8::Context::Scope principal_scope(env->main_context());
    definition = v8::Array::New(isolate, &raw_initializer, 1);
  }
  v8::Local<v8::Object> target = raw_object.As<v8::Object>();
  for (const auto& key : keys) {
    if (!target
             ->SetLazyDataProperty(context, key, LazyDataPropertyGetter, definition,
                                   static_cast<v8::PropertyAttribute>(flags))
             .FromMaybe(false)) {
      // V8 throws a TypeError here when the calling JS is strict code and
      // returns false otherwise: the same failure either way. It runs no JS.
      if (try_catch.HasTerminated()) return napi_pending_exception;
      try_catch.Reset();
      return napi_generic_failure;
    }
  }
  return napi_v8_clear_last_error(env);
}

napi_status NAPI_CDECL unofficial_napi_is_lazy_data_property(
    napi_env env,
    napi_value object,
    napi_value key,
    bool* result_out) {
  if (env == nullptr || env->isolate == nullptr || object == nullptr || key == nullptr ||
      result_out == nullptr) {
    return napi_invalid_arg;
  }
  *result_out = false;
  v8::Isolate* isolate = env->isolate;
  // The descriptor read enters V8, which would cancel a termination.
  NAPI_V8_RETURN_IF_TERMINATING(env);
  v8::HandleScope handles(isolate);
  v8::Local<v8::Value> raw_object = napi_v8_unwrap_value(object);
  v8::Local<v8::Value> raw_key = napi_v8_unwrap_value(key);
  if (raw_object.IsEmpty() || !raw_object->IsObject()) return napi_object_expected;
  if (raw_key.IsEmpty() || !raw_key->IsName()) return napi_name_expected;
  // A proxy's traps are author code. An object with a named interceptor has
  // no lazy property (the define refuses it), and its interceptor is embedder
  // code.
  if (raw_object->IsProxy() || raw_object.As<v8::Object>()->HasNamedLookupInterceptor()) {
    return napi_v8_clear_last_error(env);
  }
  v8::Local<v8::Context> context = env->context();
  v8::Context::Scope context_scope(context);
  const LazyDataCheck check = CheckLazyDataProperty(
      isolate, context, raw_object.As<v8::Object>(), raw_key.As<v8::Name>(),
      v8::Local<v8::Value>());
  if (check == LazyDataCheck::kTerminated) {
    // An embedder's native getter terminated execution while the descriptor
    // was read. There is no exception to hand over.
    return napi_v8_set_last_error(env, napi_pending_exception, "Execution is terminating");
  }
  *result_out = check == LazyDataCheck::kLazy;
  return napi_v8_clear_last_error(env);
}

napi_status NAPI_CDECL unofficial_napi_get_hash_seed(napi_env env,
                                                     uint64_t* hash_seed_out) {
  if (env == nullptr || env->isolate == nullptr || hash_seed_out == nullptr) {
    return napi_invalid_arg;
  }
  if (env->agent != nullptr && env->agent->hash_seed != 0) {
    *hash_seed_out = env->agent->hash_seed;
    return napi_ok;
  }
  *hash_seed_out = env->isolate->GetHashSeed();
  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_get_heap_statistics(
    napi_env env,
    unofficial_napi_heap_statistics* stats_out) {
  if (env == nullptr || env->isolate == nullptr || stats_out == nullptr ||
      stats_out->size < sizeof(*stats_out) ||
      stats_out->version != UNOFFICIAL_NAPI_HEAP_STATISTICS_VERSION) {
    return napi_invalid_arg;
  }

  v8::HeapStatistics stats;
  env->isolate->GetHeapStatistics(&stats);

  const uint32_t output_size = stats_out->size;
  std::memset(stats_out, 0, sizeof(*stats_out));
  stats_out->size = output_size;
  stats_out->version = UNOFFICIAL_NAPI_HEAP_STATISTICS_VERSION;
  stats_out->valid_fields = unofficial_napi_heap_stat_all;
  stats_out->total_heap_size = stats.total_heap_size();
  stats_out->total_heap_size_executable = stats.total_heap_size_executable();
  stats_out->total_physical_size = stats.total_physical_size();
  stats_out->total_available_size = stats.total_available_size();
  stats_out->used_heap_size = stats.used_heap_size();
  stats_out->heap_size_limit = stats.heap_size_limit();
  stats_out->does_zap_garbage = stats.does_zap_garbage();
  stats_out->malloced_memory = stats.malloced_memory();
  stats_out->peak_malloced_memory = stats.peak_malloced_memory();
  stats_out->number_of_native_contexts = stats.number_of_native_contexts();
  stats_out->number_of_detached_contexts = stats.number_of_detached_contexts();
  stats_out->total_global_handles_size = stats.total_global_handles_size();
  stats_out->used_global_handles_size = stats.used_global_handles_size();
  stats_out->external_memory = stats.external_memory();
  stats_out->array_buffer_memory = 0;
  if (env->agent != nullptr && env->agent->allocator != nullptr) {
    stats_out->array_buffer_memory =
        static_cast<TrackingArrayBufferAllocator*>(env->agent->allocator.get())
            ->total_mem_usage();
  }
  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_get_heap_space_statistics(
    napi_env env,
    unofficial_napi_heap_space_statistics* stats_out,
    uint32_t capacity,
    uint32_t* count_out) {
  if (env == nullptr || env->isolate == nullptr || count_out == nullptr ||
      (capacity > 0 && stats_out == nullptr)) {
    return napi_invalid_arg;
  }

  const uint32_t space_count =
      static_cast<uint32_t>(env->isolate->NumberOfHeapSpaces());
  *count_out = space_count;
  const uint32_t output_count = std::min(capacity, space_count);
  for (uint32_t space_index = 0; space_index < output_count; ++space_index) {
    v8::HeapSpaceStatistics stats;
    env->isolate->GetHeapSpaceStatistics(&stats, space_index);

    auto& output = stats_out[space_index];
    std::snprintf(output.space_name,
                  sizeof(output.space_name),
                  "%s",
                  stats.space_name() != nullptr ? stats.space_name() : "");
    output.space_size = stats.space_size();
    output.space_used_size = stats.space_used_size();
    output.space_available_size = stats.space_available_size();
    output.physical_space_size = stats.physical_space_size();
  }
  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_get_heap_code_statistics(
    napi_env env,
    unofficial_napi_heap_code_statistics* stats_out) {
  if (env == nullptr || env->isolate == nullptr || stats_out == nullptr) {
    return napi_invalid_arg;
  }

  v8::HeapCodeStatistics stats;
  env->isolate->GetHeapCodeAndMetadataStatistics(&stats);

  stats_out->code_and_metadata_size = stats.code_and_metadata_size();
  stats_out->bytecode_and_metadata_size = stats.bytecode_and_metadata_size();
  stats_out->external_script_source_size = stats.external_script_source_size();
  stats_out->cpu_profiler_metadata_size = stats.cpu_profiler_metadata_size();
  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_profile_start(
    napi_env env,
    unofficial_napi_profile_kind kind,
    unofficial_napi_profile_start_result* result_out,
    unofficial_napi_profile* profile_out) {
  if (env == nullptr || env->isolate == nullptr || result_out == nullptr ||
      profile_out == nullptr ||
      (kind != unofficial_napi_profile_cpu &&
       kind != unofficial_napi_profile_heap)) {
    return napi_invalid_arg;
  }
  *result_out = unofficial_napi_profile_start_ok;
  *profile_out = nullptr;
  if (!IsEnvThreadEntered(env)) return napi_cannot_run_js;
  napi_agent__* agent = env->agent;
  if (agent == nullptr) return napi_invalid_arg;
  // A profiler runs a sampling thread outside the instance's lane and keeps
  // unaccounted samples.
  if (agent->resource_limits) return napi_generic_failure;

  if (kind == unofficial_napi_profile_heap) {
    if (std::any_of(agent->active_profiles.begin(),
                    agent->active_profiles.end(),
                    [](unofficial_napi_profile profile) {
                      return profile != nullptr &&
                             profile->kind == unofficial_napi_profile_heap;
                    })) {
      *result_out = unofficial_napi_profile_start_busy;
      return napi_ok;
    }
    if (!env->isolate->GetHeapProfiler()->StartSamplingHeapProfiler()) {
      *result_out = unofficial_napi_profile_start_busy;
      return napi_ok;
    }
    auto* profile = new (std::nothrow) unofficial_napi_profile__;
    if (profile == nullptr) {
      env->isolate->GetHeapProfiler()->StopSamplingHeapProfiler();
      return napi_generic_failure;
    }
    profile->kind = kind;
    agent->active_profiles.push_back(profile);
    *profile_out = profile;
    return napi_ok;
  }

  if (agent->cpu_profiler == nullptr) {
    agent->cpu_profiler = v8::CpuProfiler::New(env->isolate);
    if (agent->cpu_profiler == nullptr) return napi_generic_failure;
  }
  v8::CpuProfiler* cpu_profiler = agent->cpu_profiler;

  v8::CpuProfilingResult result = cpu_profiler->Start(
      v8::CpuProfilingOptions{v8::CpuProfilingMode::kLeafNodeLineNumbers,
                              v8::CpuProfilingOptions::kNoSampleLimit});
  if (result.status == v8::CpuProfilingStatus::kErrorTooManyProfilers) {
    *result_out = unofficial_napi_profile_start_busy;
    return napi_ok;
  }
  if (result.status != v8::CpuProfilingStatus::kStarted) {
    return napi_generic_failure;
  }

  auto* profile = new (std::nothrow) unofficial_napi_profile__;
  if (profile == nullptr) {
    if (v8::CpuProfile* stopped = cpu_profiler->Stop(result.id)) {
      stopped->Delete();
    }
    return napi_generic_failure;
  }
  profile->kind = kind;
  profile->provider_id = static_cast<uint32_t>(result.id);
  agent->active_profiles.push_back(profile);
  *profile_out = profile;
  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_profile_stop(
    napi_env env,
    unofficial_napi_profile profile,
    napi_value* json_out) {
  if (env == nullptr || env->isolate == nullptr || profile == nullptr ||
      json_out == nullptr) {
    return napi_invalid_arg;
  }
  *json_out = nullptr;
  if (!IsEnvThreadEntered(env)) return napi_cannot_run_js;

  napi_agent__* agent = env->agent;
  if (agent == nullptr) return napi_invalid_arg;
  auto active_it = std::find(agent->active_profiles.begin(),
                             agent->active_profiles.end(), profile);
  if (active_it == agent->active_profiles.end()) return napi_invalid_arg;
  const unofficial_napi_profile_kind kind = profile->kind;
  const uint32_t provider_id = profile->provider_id;
  agent->active_profiles.erase(active_it);
  v8::CpuProfiler* cpu_profiler = agent->cpu_profiler;

  if (kind == unofficial_napi_profile_heap) {
    std::string json;
    const bool serialized = SerializeHeapProfile(env->isolate, &json);
    env->isolate->GetHeapProfiler()->StopSamplingHeapProfiler();
    delete profile;
    if (!serialized) return napi_generic_failure;
    return CreateExternalUtf8Bytes(env, std::move(json), json_out);
  }

  if (cpu_profiler == nullptr) {
    delete profile;
    return napi_generic_failure;
  }
  v8::CpuProfile* cpu_profile = cpu_profiler->Stop(provider_id);
  delete profile;
  if (cpu_profile == nullptr) return napi_generic_failure;
  StringOutputStream stream;
  cpu_profile->Serialize(&stream, v8::CpuProfile::SerializationFormat::kJSON);
  cpu_profile->Delete();
  return CreateExternalUtf8Bytes(env, stream.TakeOutput(), json_out);
}

napi_status NAPI_CDECL unofficial_napi_take_heap_snapshot(
    napi_env env,
    const unofficial_napi_heap_snapshot_options* options,
    napi_value* json_out) {
  if (env == nullptr || env->isolate == nullptr || json_out == nullptr) {
    return napi_invalid_arg;
  }
  *json_out = nullptr;
  if (!IsEnvThreadEntered(env)) return napi_cannot_run_js;
  // A snapshot builds a native copy of the whole heap, outside the budget.
  if (env->agent != nullptr && env->agent->resource_limits) return napi_generic_failure;

  v8::HeapProfiler::HeapSnapshotOptions snapshot_options;
  snapshot_options.snapshot_mode =
      (options != nullptr && options->expose_internals)
          ? v8::HeapProfiler::HeapSnapshotMode::kExposeInternals
          : v8::HeapProfiler::HeapSnapshotMode::kRegular;
  snapshot_options.numerics_mode =
      (options != nullptr && options->expose_numeric_values)
          ? v8::HeapProfiler::NumericsMode::kExposeNumericValues
          : v8::HeapProfiler::NumericsMode::kHideNumericValues;

  const v8::HeapSnapshot* snapshot =
      env->isolate->GetHeapProfiler()->TakeHeapSnapshot(snapshot_options);
  if (snapshot == nullptr) return napi_generic_failure;

  StringOutputStream stream;
  snapshot->Serialize(&stream, v8::HeapSnapshot::kJSON);
  const_cast<v8::HeapSnapshot*>(snapshot)->Delete();
  return CreateExternalUtf8Bytes(env, stream.TakeOutput(), json_out);
}

napi_status NAPI_CDECL unofficial_napi_get_continuation_preserved_embedder_data(
    napi_env env,
    napi_value* result_out) {
  if (env == nullptr || env->isolate == nullptr || result_out == nullptr) return napi_invalid_arg;
  v8::Local<v8::Value> value = env->isolate->GetContinuationPreservedEmbedderData().As<v8::Value>();
  if (value.IsEmpty()) value = v8::Undefined(env->isolate);
  *result_out = napi_v8_wrap_value(env, value);
  return *result_out == nullptr ? napi_generic_failure : napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_set_continuation_preserved_embedder_data(
    napi_env env,
    napi_value value) {
  if (env == nullptr || env->isolate == nullptr) return napi_invalid_arg;
  v8::Local<v8::Value> raw =
      value != nullptr ? napi_v8_unwrap_value(value) : v8::Local<v8::Value>();
  if (raw.IsEmpty()) raw = v8::Undefined(env->isolate);
  env->isolate->SetContinuationPreservedEmbedderData(raw);
  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_notify_datetime_configuration_change(napi_env env) {
  if (env == nullptr || env->isolate == nullptr) return napi_invalid_arg;
  // Under the time zone lock: a re-detection must not land after a
  // concurrent set_process_time_zone and undo it.
  std::lock_guard<std::mutex> lock(g_time_zone_mu);
  // A process time zone override stands: no re-detection from TZ, which
  // would replace ICU's default with the host's.
  if (g_time_zone_override) {
    RefreshTimeZoneFor(env->isolate, true);
    return napi_ok;
  }
#if defined(__POSIX__)
  tzset();
#elif defined(_WIN32)
  _tzset();
#endif
  env->isolate->DateTimeConfigurationChangeNotification(
      v8::Isolate::TimeZoneDetection::kRedetect);
  return napi_ok;
}

napi_status NAPI_CDECL unofficial_napi_create_serdes_binding(napi_env env,
                                                             napi_value* result_out) {
  if (env == nullptr || env->isolate == nullptr || result_out == nullptr) return napi_invalid_arg;

  v8::Isolate* isolate = env->isolate;
  // The binding is returned past this scope: escaped, it lives in the
  // caller's.
  v8::EscapableHandleScope handle_scope(isolate);
  v8::Local<v8::Context> context = env->context();
  v8::Context::Scope context_scope(context);

  v8::Local<v8::Object> target = v8::Object::New(isolate);
  v8::Local<v8::External> env_data = v8::External::New(isolate, env, v8::kExternalPointerTypeTagDefault);

  v8::Local<v8::FunctionTemplate> serializer_tmpl =
      v8::FunctionTemplate::New(isolate, SerializerContext::New, env_data);
  serializer_tmpl->InstanceTemplate()->SetInternalFieldCount(1);
  serializer_tmpl->SetClassName(OneByteString(isolate, "Serializer"));
  SetProtoMethod(isolate, serializer_tmpl, "writeHeader", SerializerContext::WriteHeader);
  SetProtoMethod(isolate, serializer_tmpl, "writeValue", SerializerContext::WriteValue);
  SetProtoMethod(isolate, serializer_tmpl, "releaseBuffer", SerializerContext::ReleaseBuffer);
  SetProtoMethod(isolate, serializer_tmpl, "transferArrayBuffer", SerializerContext::TransferArrayBuffer);
  SetProtoMethod(isolate, serializer_tmpl, "writeUint32", SerializerContext::WriteUint32);
  SetProtoMethod(isolate, serializer_tmpl, "writeUint64", SerializerContext::WriteUint64);
  SetProtoMethod(isolate, serializer_tmpl, "writeDouble", SerializerContext::WriteDouble);
  SetProtoMethod(isolate, serializer_tmpl, "writeRawBytes", SerializerContext::WriteRawBytes);
  SetProtoMethod(isolate,
                 serializer_tmpl,
                 "_setTreatArrayBufferViewsAsHostObjects",
                 SerializerContext::SetTreatArrayBufferViewsAsHostObjects);
  serializer_tmpl->ReadOnlyPrototype();
  if (!SetConstructorFunction(context, target, "Serializer", serializer_tmpl)) {
    return napi_generic_failure;
  }

  v8::Local<v8::FunctionTemplate> deserializer_tmpl =
      v8::FunctionTemplate::New(isolate, DeserializerContext::New, env_data);
  deserializer_tmpl->InstanceTemplate()->SetInternalFieldCount(1);
  deserializer_tmpl->SetClassName(OneByteString(isolate, "Deserializer"));
  SetProtoMethod(isolate, deserializer_tmpl, "readHeader", DeserializerContext::ReadHeader);
  SetProtoMethod(isolate, deserializer_tmpl, "readValue", DeserializerContext::ReadValue);
  SetProtoMethod(
      isolate, deserializer_tmpl, "getWireFormatVersion", DeserializerContext::GetWireFormatVersion);
  SetProtoMethod(
      isolate, deserializer_tmpl, "transferArrayBuffer", DeserializerContext::TransferArrayBuffer);
  SetProtoMethod(isolate, deserializer_tmpl, "readUint32", DeserializerContext::ReadUint32);
  SetProtoMethod(isolate, deserializer_tmpl, "readUint64", DeserializerContext::ReadUint64);
  SetProtoMethod(isolate, deserializer_tmpl, "readDouble", DeserializerContext::ReadDouble);
  SetProtoMethod(isolate, deserializer_tmpl, "_readRawBytes", DeserializerContext::ReadRawBytes);
  deserializer_tmpl->SetLength(1);
  deserializer_tmpl->ReadOnlyPrototype();
  if (!SetConstructorFunction(context, target, "Deserializer", deserializer_tmpl)) {
    return napi_generic_failure;
  }

  *result_out = napi_v8_wrap_value(env, handle_scope.Escape(target));
  return (*result_out == nullptr) ? napi_generic_failure : napi_ok;
}

}  // extern "C"

namespace napi::testing {

// napi_values are V8 handles, held by the handle scopes V8 has open.
size_t open_value_count(napi_env env) {
  if (env == nullptr || env->isolate == nullptr) return 0;
  return static_cast<size_t>(v8::HandleScope::NumberOfHandles(env->isolate));
}

}  // namespace napi::testing
