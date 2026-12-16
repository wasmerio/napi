#include "internal/napi_env.h"

#include "internal/napi_external.h"
#include "internal/napi_lifetime_macros.h"
#ifdef NAPI_INSTALL_TEMPORAL
#include "napi_temporal.h"
#endif
#ifdef NAPI_INSTALL_WEBASSEMBLY
#include "napi_webassembly.h"
#endif

#include <algorithm>
#include <cstdint>
#include <limits>
#include <new>
#include <cassert>

// The interrupt handler installed on a runtime. It reports an interrupt while
// any env on the runtime has termination requested, and otherwise defers to
// the handler that was installed before it. Only the runtime's own thread
// touches this record.
struct napi_runtime_interrupts__
{
  JSInterruptHandler *previous_handler = nullptr;
  void *previous_opaque = nullptr;
  std::vector<napi_env> envs;
};

namespace
{
// quickjs-ng exposes a runtime's current interrupt handler only through
// js_std_cmd.
constexpr int kStdCmdGetInterruptHandler = 5;
constexpr int kStdCmdGetInterruptOpaque = 6;

int runtime_interrupt_handler(JSRuntime *rt, void *opaque)
{
  auto *interrupts = static_cast<napi_runtime_interrupts__ *>(opaque);
  for (napi_env env : interrupts->envs)
  {
    if (env->termination_requested())
      return 1;
  }
  if (interrupts->previous_handler != nullptr)
    return interrupts->previous_handler(rt, interrupts->previous_opaque);
  return 0;
}

// Read an intrinsic data property without invoking getters on an attached
// context. A missing intrinsic stays undefined.
JSValue own_value(JSContext *ctx, JSValueConst holder, const char *name)
{
  if (!JS_IsObject(holder)) return JS_UNDEFINED;
  JSAtom key = JS_NewAtom(ctx, name);
  if (key == JS_ATOM_NULL) return JS_UNDEFINED;
  JSPropertyDescriptor desc;
  int found = JS_GetOwnProperty(ctx, &desc, holder, key);
  JS_FreeAtom(ctx, key);
  if (found <= 0) return JS_UNDEFINED;
  JS_FreeValue(ctx, desc.getter);
  JS_FreeValue(ctx, desc.setter);
  return desc.value;
}

// Consume a native sample to get its intrinsic prototype without resolving
// a constructor on the realm's global.
JSValue prototype_member(JSContext *ctx, JSValue sample, const char *name)
{
  JSValue proto = JS_GetPrototype(ctx, sample);
  JSValue result = own_value(ctx, proto, name);
  JS_FreeValue(ctx, proto);
  JS_FreeValue(ctx, sample);
  if (JS_HasException(ctx)) JS_FreeValue(ctx, JS_GetException(ctx));
  return result;
}

// The getter of `object`'s own property `name`; undefined if there is none.
JSValue own_getter(JSContext *ctx, JSValueConst object, const char *name)
{
  if (!JS_IsObject(object))
    return JS_UNDEFINED;
  JSAtom atom = JS_NewAtom(ctx, name);
  if (atom == JS_ATOM_NULL)
  {
    JS_FreeValue(ctx, JS_GetException(ctx));
    return JS_UNDEFINED;
  }
  JSPropertyDescriptor desc;
  const int has = JS_GetOwnProperty(ctx, &desc, object, atom);
  JS_FreeAtom(ctx, atom);
  if (has < 0)
    JS_FreeValue(ctx, JS_GetException(ctx));
  if (has <= 0)
    return JS_UNDEFINED;
  JS_FreeValue(ctx, desc.value);
  JS_FreeValue(ctx, desc.setter);
  if (JS_IsFunction(ctx, desc.getter))
    return desc.getter;
  JS_FreeValue(ctx, desc.getter);
  return JS_UNDEFINED;
}

// The getters of `buffer`, `byteOffset` and `byteLength` on the prototype of
// `constructor_name` in the global (or on that prototype's own prototype, with
// `inherited`).
void view_getters(JSContext *ctx, JSValueConst global, const char *constructor_name,
                  bool inherited, JSValue *buffer, JSValue *byte_offset, JSValue *byte_length)
{
  JSValue constructor = JS_GetPropertyStr(ctx, global, constructor_name);
  JSValue prototype = JS_IsObject(constructor)
                          ? JS_GetPropertyStr(ctx, constructor, "prototype")
                          : JS_UNDEFINED;
  if (inherited && JS_IsObject(prototype))
  {
    JSValue parent = JS_GetPrototype(ctx, prototype);
    JS_FreeValue(ctx, prototype);
    prototype = parent;
  }
  if (!JS_IsException(prototype))
  {
    *buffer = own_getter(ctx, prototype, "buffer");
    *byte_offset = own_getter(ctx, prototype, "byteOffset");
    *byte_length = own_getter(ctx, prototype, "byteLength");
  }
  JS_FreeValue(ctx, prototype);
  JS_FreeValue(ctx, constructor);
  if (JS_HasException(ctx))
    JS_FreeValue(ctx, JS_GetException(ctx));
}

// Calls an intrinsic getter of a view. Such a getter runs no script, but
// QuickJS may poll its interrupt handler on the call and throw for a
// termination request (which the env keeps and raises again itself); the
// getter is then called again, as the poll restarted its countdown. Sets
// `*threw` (if given) when the call threw: making the error may have run
// script.
JSValue call_view_getter(JSContext *ctx, JSValueConst getter, JSValueConst view,
                         bool *threw = nullptr)
{
  JSValue value = JS_Call(ctx, getter, view, 0, nullptr);
  if (!JS_IsException(value))
    return value;
  if (threw != nullptr)
    *threw = true;
  JSValue exception = JS_GetException(ctx);
  const bool interrupted = JS_IsUncatchableError(exception);
  JS_FreeValue(ctx, exception);
  if (!interrupted)
    return JS_EXCEPTION;
  value = JS_Call(ctx, getter, view, 0, nullptr);
  if (JS_IsException(value))
    JS_FreeValue(ctx, JS_GetException(ctx));
  return value;
}

napi_runtime_interrupts__ *installed_runtime_interrupts(JSRuntime *rt)
{
  auto *handler = reinterpret_cast<JSInterruptHandler *>(
      js_std_cmd(kStdCmdGetInterruptHandler, rt));
  if (handler != runtime_interrupt_handler)
    return nullptr;
  return reinterpret_cast<napi_runtime_interrupts__ *>(
      js_std_cmd(kStdCmdGetInterruptOpaque, rt));
}

napi_runtime_interrupts__ *attach_runtime_interrupts(JSRuntime *rt, napi_env env)
{
  napi_runtime_interrupts__ *interrupts = installed_runtime_interrupts(rt);
  if (interrupts == nullptr)
  {
    interrupts = new (std::nothrow) napi_runtime_interrupts__{};
    if (interrupts == nullptr)
      return nullptr;
    // Chain to an embedder's handler instead of replacing it.
    interrupts->previous_handler = reinterpret_cast<JSInterruptHandler *>(
        js_std_cmd(kStdCmdGetInterruptHandler, rt));
    interrupts->previous_opaque = reinterpret_cast<void *>(
        js_std_cmd(kStdCmdGetInterruptOpaque, rt));
    JS_SetInterruptHandler(rt, runtime_interrupt_handler, interrupts);
  }
  interrupts->envs.push_back(env);
  return interrupts;
}

void detach_runtime_interrupts(JSRuntime *rt,
                               napi_runtime_interrupts__ *interrupts,
                               napi_env env)
{
  if (interrupts == nullptr)
    return;
  auto &envs = interrupts->envs;
  envs.erase(std::remove(envs.begin(), envs.end(), env), envs.end());
  if (!envs.empty())
    return;
  // If another handler was installed on top of ours it may still call into
  // this record, so keep it (now a plain forwarder) instead of freeing it.
  if (installed_runtime_interrupts(rt) != interrupts)
    return;
  JS_SetInterruptHandler(rt, interrupts->previous_handler, interrupts->previous_opaque);
  delete interrupts;
}
} // namespace

napi_env__::napi_env__(napi_agent__ *agent, JSContext *context, int32_t module_api_version)
    : agent_{agent},
      context_{context},
      module_api_version_{module_api_version},
      refs_{this},
      cleanup_hooks_{this},
      deferreds_{this},
      external_backing_stores_{this},
      buffers_{this, context},
      promises_{this, context},
      contextify_{this, context},
      module_wrap_{this, context}
{
  if (agent_->principal_env() == nullptr)
    agent_->set_principal_env(this);
  if (context_ != nullptr)
  {
    agent_->open_root_scope(this);
    JSValue global = JS_GetGlobalObject(context_);
    date_get_time_ = prototype_member(context_, JS_NewDate(context_, 0), "getTime");
    bigint_constructor_ = capture_bigint(context_);
    JSValue symbol = prototype_member(context_, JS_NewSymbol(context_, "", false), "constructor");
    to_primitive_symbol_ = own_value(context_, symbol, "toPrimitive");
    to_string_tag_symbol_ = own_value(context_, symbol, "toStringTag");
    JS_FreeValue(context_, symbol);
    if (JS_HasException(context_)) JS_FreeValue(context_, JS_GetException(context_));
    JSValue data_view = JS_GetPropertyStr(context_, global, "DataView");
    // Views of any realm share these getters' behaviour: they read the view's
    // internal slots, whatever realm made it.
    view_getters(context_, global, "Uint8Array", true, &typed_array_getters_.buffer,
                 &typed_array_getters_.byte_offset, &typed_array_getters_.byte_length);
    view_getters(context_, global, "DataView", false, &data_view_getters_.buffer,
                 &data_view_getters_.byte_offset, &data_view_getters_.byte_length);
    JS_FreeValue(context_, global);
    if (JS_IsConstructor(context_, data_view))
      data_view_constructor_ = data_view;
    else if (JS_IsException(data_view))
      JS_FreeValue(context_, JS_GetException(context_));
    else
      JS_FreeValue(context_, data_view);
  }
  clear_last_error();
  runtime_interrupts_ = attach_runtime_interrupts(JS_GetRuntime(context), this);
}

napi_env__::~napi_env__()
{
  prepare_teardown();
}

void napi_env__::prepare_teardown()
{
  if (torn_down_)
    return;

  closing_ = true;
  NAPI_QUICKJS_LIFETIME_DUMP(this, "napi_env__ teardown begin");
  // Every scope closes. Cleanup hooks and finalizers each run in the env's
  // realm, and a scope one leaves open closes when it returns.
  pop_realm_frames(0);
  // The release contract (unofficial_napi_release_env): the cleanup hooks
  // run, then the finalizers of the values still pending, until neither is
  // left; then the instance data's finalizer; and all of it again for what
  // that finalizer leaves pending, until nothing is. They run while the
  // context and runtime are alive and the root scope is open, so they can use
  // N-API; what they make is freed below.
  for (;;)
  {
    run_cleanup_hooks();
    while (napi_external_backing_store_hint__::first_pending(pending_finalizers_) != nullptr)
    {
      finalize_pending_values();
      run_cleanup_hooks();
    }
    if (instance_data_ == nullptr && instance_data_finalize_cb_ == nullptr)
      break;
    finalize_instance_data();
    drop_finalizer_exception();
  }
  // From here on nothing is finalized: the runtime frees what is still alive
  // after the context is gone.
  finalizers_done_ = true;
  while (auto *hint = napi_external_backing_store_hint__::first_pending(pending_finalizers_))
    hint->abandon_finalizer();
  cleanup_hooks_.close();
  deferreds_.close();

  clear_last_exception();
  clear_refs_for_teardown();

  const bool principal = is_principal();
  if (principal)
  {
    if (agent_->root_scope() != nullptr)
    {
      agent_->close_root_scope();
      JS_RunGC(agent_->runtime());
    }
    agent_->close_scopes();
    agent_->clear_module_hooks();
  }
  // Backstop: nothing above should leave a scope open, and a scope's anchor
  // must be freed while the runtime lives.
  pop_realm_frames(0);
  module_wrap_.teardown();
  contextify_.teardown();
  buffers_.teardown();
  if (context_ != nullptr)
  {
    extension_messages_.teardown(context_);
    JS_FreeValue(context_, date_get_time_);
    JS_FreeValue(context_, bigint_constructor_);
    JS_FreeValue(context_, to_primitive_symbol_);
    JS_FreeValue(context_, to_string_tag_symbol_);
    JS_FreeValue(context_, data_view_constructor_);
    for (view_getters__ *getters : {&typed_array_getters_, &data_view_getters_})
    {
      JS_FreeValue(context_, getters->buffer);
      JS_FreeValue(context_, getters->byte_offset);
      JS_FreeValue(context_, getters->byte_length);
    }
  }
  data_view_constructor_ = JS_UNDEFINED;
  typed_array_getters_ = {};
  data_view_getters_ = {};
  if (principal)
    agent_->clear_promise_hooks();
  promises_.teardown();
  if (principal)
    agent_->clear_values();
  // Detach before the runtime can be freed. The termination flag itself stays
  // valid for the env's whole lifetime, since other threads may still set it.
  if (context_ != nullptr)
    detach_runtime_interrupts(JS_GetRuntime(context_), runtime_interrupts_, this);
  runtime_interrupts_ = nullptr;
  NAPI_QUICKJS_LIFETIME_DUMP(this, "napi_env__ teardown end");
  // The context is freed after this. Without it every N-API call on the env
  // fails with napi_invalid_arg instead of touching freed memory.
  context_ = nullptr;
  torn_down_ = true;
}

void napi_env__::clear_refs_for_teardown()
{
  clearing_refs_for_teardown_ = true;
  for (napi_ref__ &ref : refs_)
    ref.clear_for_teardown();
  clearing_refs_for_teardown_ = false;
}

bool napi_env__::set_embedder_cleanup(unofficial_napi_env_cleanup_callback callback, void *data)
{
  if (embedder_cleanup_callback_ != nullptr)
    return embedder_cleanup_callback_ == callback && embedder_cleanup_data_ == data;
  embedder_cleanup_callback_ = callback;
  embedder_cleanup_data_ = data;
  return true;
}

// The embedder's cleanup callback (unofficial_napi_set_env_cleanup_callback),
// as a cleanup hook runs. Returns whether it ran anything.
bool napi_env__::run_embedder_cleanup()
{
  if (embedder_cleanup_callback_ == nullptr)
    return false;
  bool ran = false;
  {
    napi_realm_frame_scope__ realm_frame{this, nullptr, JS_UNDEFINED};
    ran = embedder_cleanup_callback_(this, embedder_cleanup_data_);
  }
  drop_finalizer_exception();
  return ran;
}

// The embedder's cleanup, then the env's hooks, most recent first, until
// neither has anything left (either may give the other more).
void napi_env__::run_cleanup_hooks()
{
  bool more = true;
  while (more)
  {
    more = run_embedder_cleanup();
    while (!env_cleanup_hooks_.empty())
    {
      more = true;
      auto *entry = env_cleanup_hooks_.back();
      env_cleanup_hooks_.pop_back();
      if (entry != nullptr)
      {
        {
          napi_realm_frame_scope__ realm_frame{this, nullptr, JS_UNDEFINED};
          entry->run();
        }
        drop_finalizer_exception();
        napi_env_cleanup_hook__::destroy(entry);
      }
    }
  }
}

void napi_env__::finalize_pending_values()
{
  // Externals, wraps, napi_add_finalizer and external buffers each hold a
  // hint. The ones whose finalizers have yet to run are listed most recent
  // first, the order Node finalizes in. A value a finalizer makes joins the
  // list, and one it frees leaves it.
  while (auto *hint = napi_external_backing_store_hint__::first_pending(pending_finalizers_))
  {
    hint->finalize_at_teardown();
    drop_finalizer_exception();
  }
}

void napi_env__::drop_finalizer_exception()
{
  // Nothing can catch what a hook or finalizer threw at release. Node's
  // CallIntoModule also drops it once JS can no longer run.
  clear_last_exception();
  if (context_ != nullptr && JS_HasException(context_))
    JS_FreeValue(context_, JS_GetException(context_));
}

napi_env__::pending_exceptions napi_env__::take_pending_exceptions()
{
  pending_exceptions taken;
  if (context_ != nullptr)
    taken.thrown = JS_GetException(context_);
  if (has_last_exception())
    taken.last = take_last_exception();
  return taken;
}

void napi_env__::restore_pending_exceptions(pending_exceptions taken)
{
  drop_finalizer_exception();
  if (!JS_IsUninitialized(taken.last))
    set_last_exception(taken.last);
  if (!JS_IsUninitialized(taken.thrown))
    JS_Throw(context_, taken.thrown);
}

void napi_env__::finalize_instance_data()
{
  void *data = instance_data_;
  napi_finalize finalize_cb = instance_data_finalize_cb_;
  void *finalize_hint = instance_data_finalize_hint_;

  instance_data_ = nullptr;
  instance_data_finalize_cb_ = nullptr;
  instance_data_finalize_hint_ = nullptr;

  call_instance_data_finalizer(data, finalize_cb, finalize_hint);
}

void napi_env__::call_instance_data_finalizer(void *data,
                                              napi_finalize finalize_cb,
                                              void *finalize_hint)
{
  // As Node, whatever the data, NULL too.
  if (finalize_cb == nullptr)
    return;
  // In the env's realm, as any finalizer.
  napi_realm_frame_scope__ realm_frame{this, nullptr, JS_UNDEFINED};
  finalize_cb(this, data, finalize_hint);
}

bool napi_env__::is_closing() const
{
  return closing_;
}

bool napi_env__::finalizers_done() const
{
  return finalizers_done_;
}

napi_agent__ *napi_env__::agent() const
{
  return agent_;
}

void napi_env__::adopt_agent(std::unique_ptr<napi_agent__> agent)
{
  owned_agent_ = std::move(agent);
}

bool napi_env__::is_principal() const
{
  return agent_->principal_env() == this;
}

napi_status napi_env__::install_realm_extensions(JSContext *ctx, JSValueConst anchor)
{
#if defined(NAPI_INSTALL_TEMPORAL) || defined(NAPI_INSTALL_WEBASSEMBLY)
  napi_realm_frame_scope__ frame{this, ctx, anchor};
  napi_handle_scope handles = nullptr;
  napi_status status = napi_open_handle_scope(this, &handles);
  if (status != napi_ok)
    return status;
#ifdef NAPI_INSTALL_TEMPORAL
  status = napi_temporal_install(this);
#endif
#ifdef NAPI_INSTALL_WEBASSEMBLY
  if (status == napi_ok)
    status = napi_webassembly_install(this);
#endif
  napi_status closed = napi_close_handle_scope(this, handles);
  return status == napi_ok ? closed : status;
#else
  (void)ctx;
  (void)anchor;
  return napi_ok;
#endif
}

JSContext *napi_env__::context() const
{
  return realm_frames_.empty() ? context_ : realm_frames_.back().ctx;
}

JSContext *napi_env__::main_context() const
{
  return context_;
}

bool napi_env__::view_layout(JSValueConst view, napi_view_layout__ *layout) const
{
  const view_getters__ *getters = JS_IsDataView(view)                ? &data_view_getters_
                                  : JS_GetTypedArrayType(view) >= 0 ? &typed_array_getters_
                                                                    : nullptr;
  if (context_ == nullptr || layout == nullptr || getters == nullptr ||
      !JS_IsFunction(context_, getters->buffer) || !JS_IsFunction(context_, getters->byte_offset) ||
      !JS_IsFunction(context_, getters->byte_length))
    return false;
  JSValue earlier = JS_GetException(context_);
  *layout = {};
  layout->buffer = call_view_getter(context_, getters->buffer, view);
  const bool found = JS_IsObject(layout->buffer);
  if (found)
  {
    // The typed array getters report 0 for a view over a detached buffer or
    // out of bounds; the DataView ones throw. A thrown error (also an
    // interrupt's) gets its stack through Error.prepareStackTrace, which can
    // run script that resizes, transfers or detaches the buffer. So the
    // buffer's data and size are read last: JS_GetArrayBuffer runs no script
    // when it succeeds, and when it throws the buffer is detached for good.
    // And when a read of the offset or length threw, the two may come from
    // different states of the buffer, or the one that threw from a state
    // the script it ran has changed (it may have brought the view back in
    // bounds): both are read again, a few times at most, until no read
    // throws; failing that, the view is taken as out of bounds.
    int64_t offset = -1;
    int64_t length = -1;
    for (int reads = 0; reads < 3; ++reads)
    {
      bool threw = false;
      JSValue offset_value = call_view_getter(context_, getters->byte_offset, view, &threw);
      JSValue length_value = call_view_getter(context_, getters->byte_length, view, &threw);
      if (JS_IsException(offset_value) || JS_ToInt64(context_, &offset, offset_value) != 0)
        offset = -1;
      if (JS_IsException(length_value) || JS_ToInt64(context_, &length, length_value) != 0)
        length = -1;
      JS_FreeValue(context_, offset_value);
      JS_FreeValue(context_, length_value);
      if (!threw)
        break;
      offset = -1;
      length = -1;
    }
    if (JS_HasException(context_))
      JS_FreeValue(context_, JS_GetException(context_));
    size_t buffer_length = 0;
    // Throws for a detached buffer only.
    layout->data = JS_GetArrayBuffer(context_, &buffer_length, layout->buffer);
    if (layout->data == nullptr && JS_HasException(context_))
      JS_FreeValue(context_, JS_GetException(context_));
    if (layout->data != nullptr && offset >= 0 && length >= 0 &&
        static_cast<uint64_t>(offset) <= buffer_length &&
        static_cast<uint64_t>(length) <= buffer_length - static_cast<uint64_t>(offset))
    {
      layout->byte_offset = static_cast<size_t>(offset);
      layout->byte_length = static_cast<size_t>(length);
      layout->remote = JS_IsHostArrayBuffer(context_, layout->buffer);
      if (layout->remote)
        layout->data = nullptr;
      else
        layout->data += layout->byte_offset;
    }
  }
  else
  {
    JS_FreeValue(context_, layout->buffer);
    layout->buffer = JS_UNDEFINED;
  }
  if (!JS_IsUninitialized(earlier))
    JS_Throw(context_, earlier);
  return found;
}

JSValue napi_env__::capture_bigint(JSContext *ctx)
{
  return prototype_member(ctx, JS_NewBigInt64(ctx, 0), "constructor");
}

JSValue napi_env__::convert_bigint(JSValueConst primitive) const
{
  auto *ctx = context();
  if (ctx == context_)
    return JS_Call(ctx, bigint_constructor_, JS_UNDEFINED, 1, &primitive);
  // The anchor is private and this is an immutable own property, set before
  // the new realm runs any code.
  JSValue ctor = JS_GetPropertyStr(ctx, current_realm_anchor(), "BigInt");
  if (JS_IsException(ctor)) return ctor;
  JSValue result = JS_Call(ctx, ctor, JS_UNDEFINED, 1, &primitive);
  JS_FreeValue(ctx, ctor);
  return result;
}

JSValueConst napi_env__::data_view_constructor() const
{
  return data_view_constructor_;
}

JSValueConst napi_env__::current_realm_anchor() const
{
  return realm_frames_.empty() ? JS_UNDEFINED : realm_frames_.back().anchor;
}

JSValue napi_env__::current_global()
{
  JSContext *ctx = context();
  JSValue global = JS_GetGlobalObject(ctx);
  if (ctx == context_)
    return global;
  // A sandbox realm reports its sandbox as its global.
  JSValue key = contextify_.realm_key_for_global(global);
  if (JS_IsUndefined(key))
    return global;
  JS_FreeValue(ctx, global);
  return key;
}

size_t napi_env__::push_realm_frame(JSContext *ctx, JSValueConst anchor)
{
  const size_t depth = realm_frames_.size();
  realm_frames_.push_back({0, ctx != nullptr ? ctx : context_, anchor});
  return depth;
}

void napi_env__::pop_realm_frames(size_t depth)
{
  while (realm_frames_.size() > depth)
  {
    napi_realm_frame__ frame = realm_frames_.back();
    realm_frames_.pop_back();
    // A scope of the env's own realm holds no anchor.
    if (frame.scope != 0 && JS_VALUE_HAS_REF_COUNT(frame.anchor))
      JS_FreeValue(context_, frame.anchor);
  }
}

uint64_t napi_env__::enter_realm(JSContext *ctx, JSValue anchor)
{
  realm_frames_.push_back({++last_realm_scope_, ctx, anchor});
  return last_realm_scope_;
}

bool napi_env__::leave_realm(uint64_t scope)
{
  // A callback's frame has token 0, so a scope of an outer callback is never
  // the innermost one.
  if (scope == 0 || realm_frames_.empty() || realm_frames_.back().scope != scope)
    return false;
  pop_realm_frames(realm_frames_.size() - 1);
  return true;
}

int32_t napi_env__::module_api_version() const
{
  return module_api_version_;
}

napi_handle_scope napi_env__::root_scope() const
{
  return agent_->root_scope();
}

napi_handle_scope napi_env__::current_scope() const
{
  return agent_->current_scope();
}

napi_handle_scope napi_env__::create_scope(napi_handle_scope parent)
{
  if (context_ == nullptr)
    return nullptr;
  return agent_->create_scope(this, parent);
}

void napi_env__::destroy_scope(napi_handle_scope scope)
{
  agent_->destroy_scope(scope);
}

napi_scope__ *napi_env__::scope_from_handle(napi_handle_scope scope_handle) const
{
  return agent_->scope_from_handle(scope_handle);
}

JSValue napi_env__::wrap_external_data(void *data)
{
  return wrap_external_data(data, nullptr, nullptr);
}

JSValue napi_env__::wrap_external_data(void *data,
                                       node_api_basic_finalize finalize_cb,
                                       void *finalize_hint)
{
  JSContext *ctx = context_;
  if (ctx == nullptr)
    return JS_EXCEPTION;

  JSValue obj = JS_NewObjectClass(ctx, napi_external__::class_id());
  if (JS_IsException(obj))
    return obj;

  auto *hint = napi_external_backing_store_hint__::create(this, data, finalize_cb, finalize_hint);
  if (hint == nullptr)
  {
    JS_FreeValue(ctx, obj);
    JS_ThrowOutOfMemory(ctx);
    return JS_EXCEPTION;
  }

  JS_SetOpaque(obj, hint);
  return obj;
}

napi_value napi_env__::wrap_value_in_current_scope(JSValue value, bool owned)
{
  napi_scope__ *scope = agent_->scope_from_handle(agent_->current_scope());
  return scope == nullptr ? nullptr : scope->wrap_value(value, owned);
}

void napi_env__::delete_value_from_current_scope(napi_value value)
{
  napi_scope__ *scope = agent_->scope_from_handle(agent_->current_scope());
  if (scope != nullptr)
    scope->delete_value(value);
}

napi_value__ *napi_env__::value_from_handle(napi_value value_handle)
{
#ifndef NDEBUG
  auto owner = napi_scope__::ValuesAllocator::unsafe_owner(value_handle);
  assert(agent_->owns_scope(owner));
#endif

  return value_handle;
}

napi_ref napi_env__::wrap_ref_in_root_scope(JSValueConst value, uint32_t initial_ref_count)
{
  if (context_ == nullptr)
    return nullptr;

  napi_ref wrapped = refs_.allocate(this, value, initial_ref_count);
  return wrapped;
}

void napi_env__::delete_ref_from_root_scope(napi_ref ref)
{
  if (ref == nullptr || !ref->is_active())
    return;
  if (clearing_refs_for_teardown_)
  {
    ref->clear_for_teardown();
    return;
  }
  refs_.destroy(ref);
}

napi_ref__ *napi_env__::ref_from_handle(napi_ref ref_handle)
{
  using Alloc = decltype(refs_);
#ifdef NDEBUG
  auto ref = ref_handle;
#else
  auto ref = ref_handle;
  auto owner = Alloc::unsafe_owner(ref_handle);
  assert(owner == this);
  assert(refs_.owns(ref_handle));
#endif

  return ref;
}

size_t napi_env__::ref_storage_slot_count() const
{
  return refs_.storage_slot_count();
}

size_t napi_env__::active_ref_count() const
{
  return refs_.count_active();
}

bool napi_env__::is_current_scope(napi_handle_scope scope) const
{
  return agent_->is_current_scope(scope);
}

void napi_env__::set_current_scope(napi_handle_scope scope)
{
  agent_->set_current_scope(scope);
}

size_t napi_env__::scope_storage_slot_count() const
{
  return agent_->scope_storage_slot_count();
}

size_t napi_env__::active_scope_count() const
{
  return agent_->active_scope_count();
}

#if defined(NAPI_ENABLE_LIFETIME_TRACKER) && defined(NAPI_ENABLE_LIFETIME_PERIODIC_STATS)
bool napi_env__::should_dump_lifetime_stats(int64_t now_ms)
{
  return lifetime_stats_gate_.should_fire(now_ms);
}

bool napi_env__::should_dump_lifetime_string_symbol_values(int64_t now_ms)
{
  return lifetime_string_symbol_values_gate_.should_fire(now_ms);
}
#endif

const napi_extended_error_info *napi_env__::last_error_info() const
{
  return error_state_.info();
}

napi_status napi_env__::set_last_error(napi_status status, const char *message)
{
  return error_state_.set(status, message);
}

napi_status napi_env__::clear_last_error()
{
  return error_state_.clear();
}

bool napi_env__::has_last_exception() const
{
  return agent_->has_pending_exception();
}

bool napi_env__::last_exception_is_uncatchable() const
{
  return agent_->pending_exception_is_uncatchable();
}

void napi_env__::request_termination()
{
  termination_requested_.store(true, std::memory_order_release);
}

void napi_env__::cancel_termination()
{
  termination_requested_.store(false, std::memory_order_release);
}

bool napi_env__::termination_requested() const
{
  return termination_requested_.load(std::memory_order_acquire);
}

void napi_env__::clear_last_exception()
{
  agent_->clear_pending_exception();
}

void napi_env__::set_last_exception(JSValue exception)
{
  agent_->set_pending_exception(exception);
}

JSValue napi_env__::take_last_exception()
{
  return agent_->take_pending_exception();
}

void *napi_env__::instance_data() const
{
  return instance_data_;
}

void napi_env__::set_instance_data(void *data, napi_finalize finalize_cb, void *finalize_hint)
{
  void *old_data = instance_data_;
  napi_finalize old_finalize_cb = instance_data_finalize_cb_;
  void *old_finalize_hint = instance_data_finalize_hint_;

  instance_data_ = nullptr;
  instance_data_finalize_cb_ = nullptr;
  instance_data_finalize_hint_ = nullptr;

  // Unlike Node, which never finalizes replaced instance data, this
  // finalizes it, but only non-NULL data.
  if (old_data != nullptr)
    call_instance_data_finalizer(old_data, old_finalize_cb, old_finalize_hint);

  instance_data_ = data;
  instance_data_finalize_cb_ = finalize_cb;
  instance_data_finalize_hint_ = finalize_hint;
}

bool napi_env__::register_extension(const napi_extension::descriptor *key, void *state)
{
  if (!key || !state || extension_state(key) || !key->destroy ||
      (key->serialize && !key->deserialize))
    return false;
  if (key->serialize && !extension_messages_.initialize(context()))
    return false;
  // Each hook pops its own entry in LIFO cleanup order. Unregister before
  // destroying state, since destruction may run finalizers.
  const napi_cleanup_hook hook = [](void *arg) {
    auto &entries = static_cast<napi_env__ *>(arg)->extensions_;
    const auto entry = entries.back();
    entries.pop_back();
    entry.key->destroy(entry.state);
  };
  if (add_cleanup_hook(hook, this) != napi_ok)
    return false;
  extensions_.push_back({key, state});
  return true;
}

void *napi_env__::extension_state(const napi_extension::descriptor *key) const
{
  for (const auto &entry : extensions_)
    if (entry.key == key)
      return entry.state;
  return nullptr;
}

napi_status napi_env__::add_cleanup_hook(napi_cleanup_hook hook, void *arg)
{
  auto *entry = napi_env_cleanup_hook__::create(this, hook, arg);
  if (entry == nullptr)
    return napi_generic_failure;

  env_cleanup_hooks_.push_back(entry);
  return napi_ok;
}

napi_status napi_env__::remove_cleanup_hook(napi_cleanup_hook hook, void *arg)
{
  for (auto it = env_cleanup_hooks_.begin(); it != env_cleanup_hooks_.end(); ++it)
  {
    auto *entry = *it;
    if (entry != nullptr && entry->matches(hook, arg))
    {
      napi_env_cleanup_hook__::destroy(entry);
      env_cleanup_hooks_.erase(it);
      return napi_ok;
    }
  }
  return napi_invalid_arg;
}

napi_env_cleanup_hook__ *napi_env__::create_cleanup_hook(napi_cleanup_hook hook, void *arg)
{
  if (context_ == nullptr || hook == nullptr)
    return nullptr;
  return cleanup_hooks_.allocate(this, hook, arg);
}

void napi_env__::destroy_cleanup_hook(napi_env_cleanup_hook__ *entry)
{
  cleanup_hooks_.destroy(entry);
}

napi_deferred__ *napi_env__::create_deferred(JSValue resolve, JSValue reject)
{
  if (context_ == nullptr)
    return nullptr;
  return deferreds_.allocate(this, resolve, reject);
}

void napi_env__::destroy_deferred(napi_deferred__ *deferred)
{
  deferreds_.destroy(deferred);
}

napi_external_backing_store_hint__ *napi_env__::create_external_backing_store(
    void *external_data,
    node_api_basic_finalize finalize_cb,
    void *finalize_hint)
{
  if (context_ == nullptr)
    return nullptr;
  napi_external_backing_store_hint__ *hint =
      external_backing_stores_.allocate(this, external_data, finalize_cb, finalize_hint);
  if (hint != nullptr && finalize_cb != nullptr && !finalizers_done_)
    hint->link_pending(pending_finalizers_);
  return hint;
}

void napi_env__::destroy_external_backing_store(napi_external_backing_store_hint__ *hint)
{
  external_backing_stores_.destroy(hint);
}

int64_t napi_env__::adjust_external_memory(int64_t change_in_bytes)
{
  return agent_->adjust_external_memory(change_in_bytes);
}

bool napi_env__::attach_embedder_hooks(const unofficial_napi_env_hooks &hooks)
{
  return agent_->attach_embedder_hooks(hooks);
}

napi_promises__ &napi_env__::promises()
{
  return promises_;
}

const napi_promises__ &napi_env__::promises() const
{
  return promises_;
}

napi_buffer__ &napi_env__::buffers()
{
  return buffers_;
}

const napi_buffer__ &napi_env__::buffers() const
{
  return buffers_;
}

quickjs::detail::napi_contextify__ &napi_env__::contextify()
{
  return contextify_;
}

const quickjs::detail::napi_contextify__ &napi_env__::contextify() const
{
  return contextify_;
}

quickjs::detail::napi_module_wrap__ &napi_env__::module_wrap()
{
  return module_wrap_;
}

const quickjs::detail::napi_module_wrap__ &napi_env__::module_wrap() const
{
  return module_wrap_;
}

napi_status napi_quickjs_set_last_error(napi_env env,
                                        napi_status status,
                                        const char *message)
{
  if (env == nullptr)
    return status;
  return env->set_last_error(status, message);
}

napi_status napi_quickjs_clear_last_error(napi_env env)
{
  if (env == nullptr)
    return napi_ok;
  return env->clear_last_error();
}
