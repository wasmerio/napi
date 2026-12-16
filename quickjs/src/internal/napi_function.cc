#include "internal/napi_function.h"
#include "napi_extension.h"

#include "internal/napi_callback_info.h"
#include "internal/napi_env.h"
#include "internal/napi_external.h"
#include "internal/napi_util.h"
#include "internal/napi_value.h"

#include <cstring>
#include <new>

namespace
{
class quickjs_callback_handle_scope__
{
public:
  explicit quickjs_callback_handle_scope__(napi_env env)
      : env_{env},
        parent_{env != nullptr ? env->current_scope() : nullptr},
        scope_{env != nullptr ? env->create_scope(parent_) : nullptr}
  {
    if (scope_ != nullptr)
      env_->set_current_scope(scope_);
  }

  ~quickjs_callback_handle_scope__()
  {
    if (scope_ == nullptr || env_ == nullptr)
      return;

    if (env_->is_current_scope(scope_))
      env_->set_current_scope(parent_);
    env_->destroy_scope(scope_);
  }

  bool is_open() const
  {
    return scope_ != nullptr;
  }

private:
  napi_env env_ = nullptr;
  napi_handle_scope parent_ = nullptr;
  napi_handle_scope scope_ = nullptr;
};

// Native code up the stack can have an exception pending when JS calls a
// native callback: an N-API call that makes an error (one over a detached
// buffer, say) formats it through Error.prepareStackTrace, which a page can
// define as a getter that calls native code. That exception is not the
// callback's to see or to throw. It is set aside while the callback runs, and
// is the one pending again once the callback's own has been thrown.
class quickjs_outer_exception_scope__
{
public:
  explicit quickjs_outer_exception_scope__(napi_env env) : env_{env}
  {
    if (env_->has_last_exception())
    {
      held_ = true;
      exception_ = env_->take_last_exception();
    }
  }

  ~quickjs_outer_exception_scope__()
  {
    if (held_)
      env_->set_last_exception(exception_);
  }

private:
  napi_env env_ = nullptr;
  bool held_ = false;
  JSValue exception_ = JS_UNDEFINED;
};
} // namespace

JSValue napi_function__::create_internal(napi_env env,
                                         const char *utf8name,
                                         napi_callback cb,
                                         void *data)
{
  napi_value fn_val;
  napi_status status = napi_create_function(env, utf8name, NAPI_AUTO_LENGTH, cb, data, &fn_val);
  if (status != napi_ok)
    return JS_EXCEPTION;

  return JS_DupValue(env->context(), napi_quickjs_value_inner(env, fn_val));
}

namespace
{
// QuickJS passes the caller's realm as `ctx` for C function data: it does not
// switch realms as it does for its own built-in functions. The callback runs
// in the function's realm instead (`realm_ctx`, or the env's own when null),
// as in V8, and N-API acts in that realm while it runs.
JSValue invoke_callback(JSContext *caller_ctx,
                        napi_env env, napi_callback cb, void *user_data,
                        JSContext *realm_ctx,
                        JSValueConst realm_anchor,
                        JSValueConst this_val,
                        int argc,
                        JSValueConst *argv,
                        bool called_as_constructor,
                        const JSValue *captured)
{
  // The release's hooks and finalizers can use N-API, native functions too
  // (unofficial_napi_release_env); once they are done no user code runs.
  if (!napi_util__::check_env(env) || env->finalizers_done())
    return JS_ThrowReferenceError(caller_ctx, "Null NAPI env");
  // Closes the scopes the callback leaves open once everything below is done.
  napi_realm_frame_scope__ realm_frame{env, realm_ctx, realm_anchor};
  JSContext *ctx = env->context();

  if (cb == nullptr)
    return JS_ThrowReferenceError(ctx, "Null NAPI callback data");

  // A terminating env runs no more native callbacks; JS that is still
  // running between interrupt polls stops here.
  if (env->termination_requested())
    return napi_util__::throw_termination(ctx);
  quickjs_callback_handle_scope__ callback_scope{env};
  if (!callback_scope.is_open())
    return JS_ThrowOutOfMemory(ctx);

  napi_extension::callback_capture capture{};
  if (captured)
  {
    capture.data = user_data;
    capture.value = env->wrap_value_in_current_scope(JS_DupValue(ctx, *captured), true);
    if (!capture.value) return JS_ThrowOutOfMemory(ctx);
    user_data = &capture;
  }

  JSValue effective_this = this_val;
  JSValue new_target = JS_UNDEFINED;
  if (called_as_constructor)
  {
    JSValue proto = JS_GetPropertyStr(ctx, this_val, "prototype");
    if (JS_IsException(proto)) return proto;
    effective_this = JS_NewObjectProto(ctx, proto);
    JS_FreeValue(ctx, proto);

    if (JS_IsException(effective_this))
      return effective_this;

    new_target = this_val;
  }

  quickjs_outer_exception_scope__ outer_exception{env};
  auto info = napi_callback_info__{env, effective_this, new_target, argc, argv, user_data};
  auto result = cb(env, reinterpret_cast<napi_callback_info>(&info));

  // The callback may have requested termination itself (process.exit()), or
  // swallowed the termination of JS it called. Either way the calling JS must
  // not resume, matching V8, where termination keeps unwinding until every JS
  // frame has exited or the embedder cancels it.
  if (env->termination_requested())
  {
    napi_util__::clear_last_exception(env);
    if (called_as_constructor)
      JS_FreeValue(ctx, effective_this);
    return napi_util__::throw_termination(ctx);
  }

  if (napi_util__::rethrow_last_exception(env, ctx))
  {
    if (called_as_constructor)
      JS_FreeValue(ctx, effective_this);
    return JS_EXCEPTION;
  }

  JSValue returned = JS_UNDEFINED;
  if (called_as_constructor)
  {
    if (result != nullptr)
    {
      JS_FreeValue(ctx, effective_this);
      returned = JS_DupValue(ctx, napi_quickjs_value_inner(env, result));
      env->delete_value_from_current_scope(result);
    }
    else
    {
      returned = effective_this;
    }
  }
  else if (result != nullptr)
  {
    returned = JS_DupValue(ctx, napi_quickjs_value_inner(env, result));
    env->delete_value_from_current_scope(result);
  }

  return returned;
}

JSValue invoke_function_data(JSContext *caller_ctx, JSContext *realm_ctx,
                             JSValueConst anchor, JSValueConst receiver,
                             int argc, JSValueConst *argv, int magic, JSValue *data)
{
  auto cb = reinterpret_cast<napi_callback>(napi_external__::get_value(data[0]));
  const bool construct = magic == JS_CFUNC_constructor_magic ||
                         (magic == 0 && JS_IsConstructor(caller_ctx, receiver));
  return invoke_callback(caller_ctx, napi_external__::get_env(data[0]), cb,
                         napi_external__::get_value(data[1]), realm_ctx, anchor,
                         receiver, argc, argv, construct, nullptr);
}

// JS_NewCFunctionData passes both a receiver and a new.target in the same
// argument. A callable class also receives the construct flag, distinguishing
// new C() from C.call(Function) without exposing the closure to JavaScript.
struct captured_function
{
  napi_env env;
  napi_callback cb;
  void *data;
  JSContext *realm;
  JSValue anchor;
  JSValue value;

  static captured_function *get(JSValueConst fn)
  {
    return static_cast<captured_function *>(JS_GetOpaque(fn, JS_GetClassID(fn)));
  }

  static JSValue call(JSContext *ctx, JSValueConst fn, JSValueConst receiver,
                      int argc, JSValueConst *argv, int flags)
  {
    auto *f = get(fn);
    return invoke_callback(ctx, f->env, f->cb, f->data, f->realm, f->anchor, receiver,
                           argc, argv, (flags & JS_CALL_FLAG_CONSTRUCTOR) != 0, &f->value);
  }

  static void mark(JSRuntime *rt, JSValueConst fn, JS_MarkFunc *visit)
  {
    if (auto *f = get(fn))
    {
      JS_MarkValue(rt, f->anchor, visit);
      JS_MarkValue(rt, f->value, visit);
    }
  }

  static void finalize(JSRuntime *rt, JSValueConst fn)
  {
    if (auto *f = get(fn))
    {
      JS_FreeValueRT(rt, f->anchor);
      JS_FreeValueRT(rt, f->value);
      delete f;
    }
  }
};
} // namespace

JSValue napi_function__::trampoline(JSContext *caller_ctx,
                                    JSValueConst this_val,
                                    int argc,
                                    JSValueConst *argv,
                                    int magic,
                                    JSValue *func_data)
{
  return invoke_function_data(caller_ctx, nullptr, JS_UNDEFINED, this_val, argc, argv, magic, func_data);
}

JSValue napi_function__::realm_trampoline(JSContext *caller_ctx,
                                          JSValueConst this_val,
                                          int argc,
                                          JSValueConst *argv,
                                          int magic,
                                          JSValue *func_data)
{
  auto *realm_ctx = static_cast<JSContext *>(napi_external__::get_value(func_data[3]));
  return invoke_function_data(caller_ctx, realm_ctx, func_data[2], this_val, argc, argv, magic, func_data);
}

napi_status napi_function__::make_constructible(napi_env env, JSValue fn)
{
  JSValue proto = JS_NewObject(env->context());
  if (JS_IsException(proto))
    return napi_util__::return_pending_if_caught(env, "Failed to create function prototype");

  JS_SetConstructor(env->context(), fn, proto);
  JS_SetConstructorBit(env->context(), fn, true);
  JS_FreeValue(env->context(), proto);
  return napi_ok;
}

napi_status napi_function__::create(napi_env env,
                                    const char *utf8name,
                                    size_t length,
                                    napi_callback cb,
                                    void *data,
                                    int magic,
                                    napi_value *result)
{
  if (!napi_util__::check_env(env) || cb == nullptr || result == nullptr)
    return napi_util__::invalid_arg(env);

  // The function belongs to the current realm. One of another realm also
  // holds that realm's anchor, which keeps the realm alive exactly as long as
  // the function and lets the collector see the edge.
  JSContext *ctx = env->context();
  JSValueConst realm_anchor = env->current_realm_anchor();
  const bool own_realm = JS_IsUndefined(realm_anchor);
  JSValue data_values[4] = {JS_UNDEFINED, JS_UNDEFINED, JS_UNDEFINED, JS_UNDEFINED};
  const int data_count = own_realm ? 2 : 4;
  auto free_data = [&]()
  {
    for (JSValue &value : data_values)
      JS_FreeValue(ctx, value);
  };
  data_values[0] = env->wrap_external_data(reinterpret_cast<void *>(cb));
  if (JS_IsException(data_values[0]))
  {
    return napi_util__::return_pending_if_caught(env, "Failed to create function data");
  }
  data_values[1] = env->wrap_external_data(data);
  if (JS_IsException(data_values[1]))
  {
    data_values[1] = JS_UNDEFINED;
    free_data();
    return napi_util__::return_pending_if_caught(env, "Failed to create function data");
  }
  if (!own_realm)
  {
    data_values[2] = JS_DupValue(ctx, realm_anchor);
    data_values[3] = env->wrap_external_data(ctx);
    if (JS_IsException(data_values[3]))
    {
      data_values[3] = JS_UNDEFINED;
      free_data();
      return napi_util__::return_pending_if_caught(env, "Failed to create function data");
    }
  }

  JSValue fn = JS_NewCFunctionData(ctx, own_realm ? trampoline : realm_trampoline, 0, magic,
                                   data_count, data_values);
  free_data();

  if (JS_IsException(fn))
    return napi_util__::return_pending_if_caught(env, "Failed to create function");

  if (utf8name != nullptr)
  {
    JS_DefinePropertyValueStr(env->context(), fn, "name",
                              JS_NewStringLen(env->context(), utf8name,
                                              (length == NAPI_AUTO_LENGTH) ? std::strlen(utf8name) : length),
                              JS_PROP_CONFIGURABLE);
  }

  *result = env->wrap_value_in_current_scope(fn, true);
  return (*result == nullptr) ? napi_generic_failure : napi_ok;
}

napi_status napi_extension::create_function(
    napi_env env, const char *name, int arity, bool constructor,
    napi_callback cb, void *data, napi_value capture, napi_value *result)
{
  if (!napi_util__::check_value(env, capture) || !name || !cb || !result || arity < 0 || arity > 255)
    return napi_invalid_arg;
  auto *ctx = env->context();
  auto &id = env->agent()->captured_function_class;
  if (id == JS_INVALID_CLASS_ID)
  {
    auto *rt = JS_GetRuntime(ctx);
    JSClassDef def{};
    def.class_name = "Function";
    def.call = captured_function::call;
    def.gc_mark = captured_function::mark;
    def.finalizer = captured_function::finalize;
    // A previously allocated external class ID can already be registered
    // on a fresh runtime without advancing that runtime's ID counter.
    JSClassID next;
    do
    {
      next = JS_INVALID_CLASS_ID;
      JS_NewClassID(rt, &next);
    } while (JS_IsRegisteredClass(rt, next));
    if (JS_NewClass(rt, next, &def) != 0) return napi_generic_failure;
    id = next;
  }
  JSValue proto = JS_GetFunctionProto(ctx);
  JSValue fn = JS_NewObjectProtoClass(ctx, proto, id);
  JS_FreeValue(ctx, proto);
  if (JS_IsException(fn) ||
      JS_DefinePropertyValueStr(ctx, fn, "length", JS_NewInt32(ctx, arity), JS_PROP_CONFIGURABLE) < 0 ||
      JS_DefinePropertyValueStr(ctx, fn, "name", JS_NewString(ctx, name), JS_PROP_CONFIGURABLE) < 0)
  {
    JS_FreeValue(ctx, fn);
    return napi_util__::return_pending_if_caught(env, "Failed to create captured function");
  }
  JSValueConst anchor = env->current_realm_anchor();
  auto *closure = new (std::nothrow) captured_function{
      env, cb, data, JS_IsUndefined(anchor) ? nullptr : ctx,
      JS_DupValue(ctx, anchor), JS_DupValue(ctx, napi_quickjs_value_inner(env, capture))};
  if (!closure)
  {
    JS_FreeValue(ctx, fn);
    return napi_generic_failure;
  }
  JS_SetOpaque(fn, closure);
  if (constructor)
  {
    auto status = napi_function__::make_constructible(env, fn);
    if (status != napi_ok)
    {
      JS_FreeValue(ctx, fn);
      return status;
    }
  }
  *result = env->wrap_value_in_current_scope(fn, true);
  return *result ? napi_ok : napi_generic_failure;
}
