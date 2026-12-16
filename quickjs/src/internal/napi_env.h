#ifndef NAPI_QUICKJS_ENV_H_
#define NAPI_QUICKJS_ENV_H_

#include "../../../include/js_native_api.h"
#include "../../../include/node_api_types.h"
#include "../../../include/unofficial_napi.h"
#include "napi_agent.h"
#include "napi_callback_info.h"
#include "napi_buffer.h"
#include "napi_contextify.h"
#include "napi_deferred.h"
#include "napi_env_cleanup_hook.h"
#include "napi_extension_message.h"
#include "napi_external_backing_store_hint.h"
#include "napi_module_wrap.h"
#include "napi_promises.h"
#include "napi_ref.h"
#include "napi_scope.h"
#include "napi_value.h"
#include "napi_error_state.h"
#include "napi_periodic_gate.h"

#include <atomic>
#include <cstdint>
#include <memory>
#include <string>
#include <utility>
#include <vector>
#include <quickjs.h>

struct napi_external_backing_store_hint__;
struct napi_runtime_interrupts__;

// Where a typed array or DataView keeps its bytes, as its internal slots say.
// The receiver owns `buffer`.
struct napi_view_layout__
{
  JSValue buffer = JS_UNDEFINED;
  // Null when detached or when only the host can address the bytes.
  uint8_t *data = nullptr;
  bool remote = false;
  size_t byte_offset = 0;
  size_t byte_length = 0;
};

// A realm N-API acts in: a scope opened with unofficial_napi_enter_realm, or
// a native callback that is running. The innermost frame is the current
// realm.
struct napi_realm_frame__
{
  // The scope's token; 0 for a callback.
  uint64_t scope = 0;
  JSContext *ctx = nullptr;
  // A function of the realm, which keeps its context alive; undefined for the
  // env's own realm. A scope owns it until it is left; a callback borrows its
  // function's.
  JSValue anchor = JS_UNDEFINED;
};

// One env of an agent. Its own realm (JSContext) never changes; the realm it
// acts in is the innermost realm frame's.
struct napi_env__
{
  napi_env__(napi_agent__ *agent, JSContext *context, int32_t module_api_version);
  ~napi_env__();

  // Runs the cleanup hooks and every pending finalizer, the instance data's
  // after the others, again for what they leave pending, while the context is
  // alive, and lets go of the context. N-API calls on the env fail from then
  // on.
  void prepare_teardown();
  // Native callbacks are refused once teardown has started.
  bool is_closing() const;
  // True once teardown has run the finalizers. A finalizer that would run
  // later, as the runtime frees what was still alive, is dropped.
  bool finalizers_done() const;

  napi_agent__ *agent() const;
  // Makes this env own its agent (an env made from an embedder's context).
  void adopt_agent(std::unique_ptr<napi_agent__> agent);
  bool is_principal() const;
  // The current realm's context: the innermost realm frame's, else the env's
  // own. N-API calls create what they make there.
  JSContext *context() const;
  // The env's own realm.
  JSContext *main_context() const;
  napi_status install_realm_extensions(JSContext *ctx, JSValueConst anchor);
  // The env realm's DataView constructor, read when the env was made, before
  // any script could replace it; undefined if there was none.
  JSValueConst data_view_constructor() const;
  // Pinned at environment creation. QuickJS lacks public C entry points
  // for Date's internal value and arbitrary-precision BigInt parsing.
  JSValueConst date_get_time() const { return date_get_time_; }
  // The active realm's native BigInt function creates errors in that realm.
  JSValue convert_bigint(JSValueConst primitive) const;
  static JSValue capture_bigint(JSContext *ctx);
  JSValueConst to_primitive_symbol() const { return to_primitive_symbol_; }
  JSValueConst to_string_tag_symbol() const { return to_string_tag_symbol_; }
  // The layout of a typed array or DataView: its ArrayBuffer, byte offset and
  // byte length, read through the intrinsic getters as the env was made,
  // never through the view's properties, which scripts can redefine on the
  // view or on its realm's prototypes. These getters read the view's internal
  // slots, whatever realm made it, and run no script themselves (an error one
  // throws can, through Error.prepareStackTrace; the data pointer is read
  // after them). A view over a detached ArrayBuffer, or out of bounds of a
  // resizable one that shrank, has no bytes (as in Node; QuickJS's accessors
  // throw for some of these), and an offset of 0. False for anything else.
  // Leaves any pending exception as it was.
  bool view_layout(JSValueConst view, napi_view_layout__ *layout) const;
  // A function of the current realm that keeps it alive; undefined for the
  // env's own realm.
  JSValueConst current_realm_anchor() const;
  // The current realm's global as unofficial_napi_create_realm reports it:
  // a sandbox realm's sandbox. A new reference.
  JSValue current_global();
  // Pushes the frame of a callback running in `ctx` (borrowing `anchor`) and
  // returns the depth pop_realm_frames restores.
  size_t push_realm_frame(JSContext *ctx, JSValueConst anchor);
  // Pops the frames above `depth`.
  void pop_realm_frames(size_t depth);
  // unofficial_napi_enter_realm and unofficial_napi_leave_realm. The scope
  // takes `anchor`.
  uint64_t enter_realm(JSContext *ctx, JSValue anchor);
  bool leave_realm(uint64_t scope);
  int32_t module_api_version() const;

  napi_handle_scope root_scope() const;
  napi_handle_scope current_scope() const;
  napi_handle_scope create_scope(napi_handle_scope parent);
  void destroy_scope(napi_handle_scope scope);
  napi_scope__ *scope_from_handle(napi_handle_scope scope) const;
  napi_value wrap_value_in_current_scope(JSValue value, bool owned);
  JSValue wrap_external_data(void *data);
  JSValue wrap_external_data(void *data, node_api_basic_finalize finalize_cb, void *finalize_hint);
  napi_value__ *value_from_handle(napi_value value);
  void delete_value_from_current_scope(napi_value value);
  napi_ref wrap_ref_in_root_scope(JSValueConst value, uint32_t initial_ref_count);
  void delete_ref_from_root_scope(napi_ref ref);
  napi_ref__ *ref_from_handle(napi_ref ref);
  size_t ref_storage_slot_count() const;
  size_t active_ref_count() const;
  bool is_current_scope(napi_handle_scope scope) const;
  void set_current_scope(napi_handle_scope scope);
  size_t scope_storage_slot_count() const;
  size_t active_scope_count() const;

  template <typename Fn>
  void for_each_active_scope(Fn fn) const
  {
    agent_->for_each_active_scope(fn);
  }

  template <typename Fn>
  void for_each_active_ref(Fn fn) const
  {
    for (const auto &ref : refs_)
      fn(ref);
  }

#if defined(NAPI_ENABLE_LIFETIME_TRACKER) && defined(NAPI_ENABLE_LIFETIME_PERIODIC_STATS)
  bool should_dump_lifetime_stats(int64_t now_ms);
  bool should_dump_lifetime_string_symbol_values(int64_t now_ms);
#endif

  const napi_extended_error_info *last_error_info() const;
  napi_status set_last_error(napi_status status, const char *message);
  napi_status clear_last_error();

  bool has_last_exception() const;
  bool last_exception_is_uncatchable() const;
  void clear_last_exception();
  void set_last_exception(JSValue exception);
  JSValue take_last_exception();

  // unofficial_napi_terminate_execution state. Any thread may request
  // termination; everything else runs on the env's engine thread.
  void request_termination();
  void cancel_termination();
  bool termination_requested() const;

  void *instance_data() const;
  void set_instance_data(void *data, napi_finalize finalize_cb, void *finalize_hint);

  napi_status add_cleanup_hook(napi_cleanup_hook hook, void *arg);
  napi_status remove_cleanup_hook(napi_cleanup_hook hook, void *arg);
  napi_env_cleanup_hook__ *create_cleanup_hook(napi_cleanup_hook hook, void *arg);
  void destroy_cleanup_hook(napi_env_cleanup_hook__ *entry);
  napi_deferred__ *create_deferred(JSValue resolve, JSValue reject);
  void destroy_deferred(napi_deferred__ *deferred);
  napi_external_backing_store_hint__ *create_external_backing_store(
      void *external_data,
      node_api_basic_finalize finalize_cb,
      void *finalize_hint);
  void destroy_external_backing_store(napi_external_backing_store_hint__ *hint);
  int64_t adjust_external_memory(int64_t change_in_bytes);

  napi_promises__ &promises();
  const napi_promises__ &promises() const;
  napi_buffer__ &buffers();
  const napi_buffer__ &buffers() const;
  quickjs::detail::napi_contextify__ &contextify();
  const quickjs::detail::napi_contextify__ &contextify() const;
  quickjs::detail::napi_module_wrap__ &module_wrap();
  const quickjs::detail::napi_module_wrap__ &module_wrap() const;

  bool attach_embedder_hooks(const unofficial_napi_env_hooks &hooks);
  // unofficial_napi_set_env_cleanup_callback: false if another is set.
  bool set_embedder_cleanup(unofficial_napi_env_cleanup_callback callback, void *data);
  struct extension_entry {
    const napi_extension::descriptor *key;
    void *state;
  };
  bool register_extension(const napi_extension::descriptor *key, void *state);
  void *extension_state(const napi_extension::descriptor *key) const;
  const std::vector<extension_entry> &extensions() const { return extensions_; }
  const quickjs::detail::napi_extension_message__ &extension_messages() const { return extension_messages_; }

  // At release: drops the exception a hook or finalizer left pending.
  void drop_finalizer_exception();
  // The exceptions pending when the collector runs a finalizer in the middle
  // of other code: the one JS is throwing, and the provider's.
  struct pending_exceptions
  {
    JSValue thrown = JS_UNINITIALIZED;
    JSValue last = JS_UNINITIALIZED;
  };
  // At release, around such a finalizer: takes them, so the finalizer runs
  // with none pending, then drops what it threw and gives them back.
  pending_exceptions take_pending_exceptions();
  void restore_pending_exceptions(pending_exceptions taken);

private:
  void clear_refs_for_teardown();
  void run_cleanup_hooks();
  bool run_embedder_cleanup();
  void finalize_pending_values();
  void finalize_instance_data();
  void call_instance_data_finalizer(void *data, napi_finalize finalize_cb, void *finalize_hint);

  // Set only when this env owns its agent; destroyed last.
  std::unique_ptr<napi_agent__> owned_agent_;

  // Agent, realm and API version.
  napi_agent__ *agent_;
  JSContext *context_;
  int32_t module_api_version_ = 8;
  JSValue data_view_constructor_ = JS_UNDEFINED;
  JSValue date_get_time_ = JS_UNDEFINED;
  JSValue bigint_constructor_ = JS_UNDEFINED;
  JSValue to_primitive_symbol_ = JS_UNDEFINED;
  JSValue to_string_tag_symbol_ = JS_UNDEFINED;
  // The getters of the buffer, byteOffset and byteLength properties of
  // %TypedArray%.prototype and DataView.prototype, read when the env was made;
  // undefined if there were none.
  struct view_getters__
  {
    JSValue buffer = JS_UNDEFINED;
    JSValue byte_offset = JS_UNDEFINED;
    JSValue byte_length = JS_UNDEFINED;
  };
  view_getters__ typed_array_getters_;
  view_getters__ data_view_getters_;

  // The realms N-API acts in, innermost last. Empty means the env's own.
  std::vector<napi_realm_frame__> realm_frames_;
  // The last scope token enter_realm handed out.
  uint64_t last_realm_scope_ = 0;

  // Last native error state.
  napi::error_state__ error_state_;

  // Termination. QuickJS polls one interrupt handler per runtime, so the
  // handler lives in a record shared by every env on this env's runtime.
  std::atomic<bool> termination_requested_{false};
  napi_runtime_interrupts__ *runtime_interrupts_ = nullptr;

  // Instance data finalizer.
  void *instance_data_ = nullptr;
  napi_finalize instance_data_finalize_cb_ = nullptr;
  void *instance_data_finalize_hint_ = nullptr;

  // Cleanup hooks in registration order.
  std::vector<napi_env_cleanup_hook__ *> env_cleanup_hooks_;
  // The embedder's part of the release.
  unofficial_napi_env_cleanup_callback embedder_cleanup_callback_ = nullptr;
  void *embedder_cleanup_data_ = nullptr;
  std::vector<extension_entry> extensions_;
  quickjs::detail::napi_extension_message__ extension_messages_;

  // Hints whose finalizers have yet to run, the most recent first. Declared
  // before the hints' allocator, so it is destroyed after every hint.
  napi_intrinsic_link__ pending_finalizers_{};

  // Env-owned slot allocators.
  napi_allocator__<napi_ref__, napi_env__> refs_;
  napi_allocator__<napi_env_cleanup_hook__, napi_env__> cleanup_hooks_;
  napi_allocator__<napi_deferred__, napi_env__> deferreds_;
  napi_allocator__<napi_external_backing_store_hint__, napi_env__> external_backing_stores_;

#if defined(NAPI_ENABLE_LIFETIME_TRACKER) && defined(NAPI_ENABLE_LIFETIME_PERIODIC_STATS)
  // Periodic lifetime dump scheduling.
  napi::periodic_gate__ lifetime_stats_gate_{2000};
  napi::periodic_gate__ lifetime_string_symbol_values_gate_{10000};
#endif

  // Env-owned subsystems.
  napi_buffer__ buffers_;
  napi_promises__ promises_;
  quickjs::detail::napi_contextify__ contextify_;
  quickjs::detail::napi_module_wrap__ module_wrap_;

  // Env teardown state.
  bool closing_ = false;
  bool finalizers_done_ = false;
  bool torn_down_ = false;
  bool clearing_refs_for_teardown_ = false;
};

// Runs the enclosing code in a realm (null: the env's own) and closes any
// scope it leaves open.
class napi_realm_frame_scope__
{
public:
  napi_realm_frame_scope__(napi_env env, JSContext *ctx, JSValueConst anchor)
      : env_{env}, depth_{env->push_realm_frame(ctx, anchor)}
  {
  }
  ~napi_realm_frame_scope__() { env_->pop_realm_frames(depth_); }
  napi_realm_frame_scope__(const napi_realm_frame_scope__ &) = delete;
  napi_realm_frame_scope__ &operator=(const napi_realm_frame_scope__ &) = delete;

private:
  napi_env env_;
  size_t depth_;
};

napi_status napi_quickjs_set_last_error(napi_env env,
                                        napi_status status,
                                        const char *message);

napi_status napi_quickjs_clear_last_error(napi_env env);

#endif // NAPI_QUICKJS_ENV_H_
