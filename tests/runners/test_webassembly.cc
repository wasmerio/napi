#include "napi_webassembly.h"
#include "test_env.h"

namespace {

napi_value Clone(napi_env env, napi_callback_info info) {
  size_t argc = 1;
  napi_value value = nullptr, copy = nullptr;
  if (napi_get_cb_info(env, info, &argc, &value, nullptr, nullptr) != napi_ok)
    return nullptr;
  if (unofficial_napi_structured_clone(env, value, nullptr, &copy) != napi_ok) {
    bool pending = false;
    napi_is_exception_pending(env, &pending);
    if (!pending) napi_throw_error(env, nullptr, "Clone failed");
    return nullptr;
  }
  return copy;
}

void Eval(napi_env env, const char* source, napi_value* value = nullptr) {
  napi_value script = nullptr, result = nullptr;
  ASSERT_EQ(napi_create_string_utf8(env, source, NAPI_AUTO_LENGTH, &script),
            napi_ok);
  if (napi_run_script(env, script, &result) != napi_ok) {
    napi_value exception = nullptr, text = nullptr;
    char message[512]{};
    napi_get_and_clear_last_exception(env, &exception);
    napi_coerce_to_string(env, exception, &text);
    napi_get_value_string_utf8(env, text, message, sizeof(message), nullptr);
    FAIL() << message;
  }
  if (value) *value = result;
}

class WebAssemblyTest : public FixtureTestBase {
 protected:
  EnvScope scope{runtime_.get()};
  napi_env env = scope.env;

  void SetUp() override {
#ifndef NAPI_INSTALL_WEBASSEMBLY
    ASSERT_EQ(napi_webassembly_install(env), napi_ok);
#endif
    napi_value clone = nullptr, global = nullptr;
    ASSERT_EQ(napi_get_global(env, &global), napi_ok);
    ASSERT_EQ(napi_create_function(env, "clone", NAPI_AUTO_LENGTH, Clone,
                                   nullptr, &clone),
              napi_ok);
    ASSERT_EQ(napi_set_named_property(env, global, "clone", clone), napi_ok);
    Eval(env, R"JS(
      const W = WebAssembly;
      function check(ok, msg) { if (!ok) throw Error(msg); }
      function mod(...sections) {
        return new W.Module(new Uint8Array([0,97,115,109,1,0,0,0,...sections]));
      }
      function memory() { return new W.Memory({initial:1,maximum:3}); }
      // (import "i" "mem" (memory 1 3))
      const imported = [2,11,1,1,105,3,109,101,109,2,1,1,3];
      const reexport = () => mod(...imported,7,7,1,3,109,101,109,2,0);
    )JS");
  }
};

TEST_F(WebAssemblyTest, NamespaceAndConstructorsBelongToTheRealm) {
  unofficial_napi_realm realm = nullptr;
  napi_value child = nullptr, global = nullptr;
  ASSERT_EQ(unofficial_napi_create_realm(env, nullptr, &realm, &child), napi_ok);
  ASSERT_EQ(napi_get_global(env, &global), napi_ok);
  ASSERT_EQ(napi_set_named_property(env, global, "child", child), napi_ok);
  unofficial_napi_realm_scope entered = 0;
  ASSERT_EQ(unofficial_napi_enter_realm(env, realm, &entered), napi_ok);
#ifndef NAPI_INSTALL_WEBASSEMBLY
  ASSERT_EQ(napi_webassembly_install(env), napi_ok);
#endif
  Eval(env, "if (typeof WebAssembly !== 'object') throw Error('missing WebAssembly')");
  napi_value ns = nullptr;
  ASSERT_EQ(napi_webassembly_create(env, &ns), napi_ok);
  ASSERT_EQ(napi_set_named_property(env, child, "again", ns), napi_ok);
  ASSERT_EQ(unofficial_napi_leave_realm(env, entered), napi_ok);
  Eval(env, R"JS(
    const C = child.WebAssembly;
    check(C === child.again && C !== W, 'realm-local namespace');
    check(C.Module !== W.Module, 'realm-local constructor');
    const bytes = new Uint8Array([0,97,115,109,1,0,0,0,5,3,1,0,1,7,5,1,1,97,2,0]);
    const Memory = C.Memory;
    C.Memory = null;
    const childMemory = new C.Instance(new C.Module(bytes)).exports.a;
    check(childMemory instanceof Memory && !(childMemory instanceof W.Memory), 'child export');
    const parentMemory = new W.Instance(new W.Module(bytes)).exports.a;
    check(parentMemory instanceof W.Memory && !(parentMemory instanceof Memory), 'parent export');
  )JS");
}

TEST_F(WebAssemblyTest, DiscardedRealmReleasesItsNamespace) {
  napi_handle_scope handles = nullptr;
  ASSERT_EQ(napi_open_handle_scope(env, &handles), napi_ok);
  unofficial_napi_realm realm = nullptr;
  ASSERT_EQ(unofficial_napi_create_realm(env, nullptr, &realm, nullptr), napi_ok);
  unofficial_napi_realm_scope entered = 0;
  ASSERT_EQ(unofficial_napi_enter_realm(env, realm, &entered), napi_ok);
  napi_value ns = nullptr;
  ASSERT_EQ(napi_webassembly_create(env, &ns), napi_ok);
  napi_ref weak = nullptr;
  ASSERT_EQ(napi_create_reference(env, ns, 0, &weak), napi_ok);
  ASSERT_EQ(unofficial_napi_leave_realm(env, entered), napi_ok);
  ASSERT_EQ(napi_close_handle_scope(env, handles), napi_ok);
  ASSERT_EQ(unofficial_napi_collect_garbage(env), napi_ok);
  napi_value collected = nullptr;
  ASSERT_EQ(napi_get_reference_value(env, weak, &collected), napi_ok);
  EXPECT_EQ(collected, nullptr);
  EXPECT_EQ(napi_delete_reference(env, weak), napi_ok);
}

TEST_F(WebAssemblyTest, ExportUsesSignatureArity) {
  Eval(env, R"JS(
    // (func (export "f") (param i32 ... x40) (result i32) local.get 39)
    const m = mod(1,45,1,96,40,...Array(40).fill(127),1,127,
                  3,2,1,0,7,5,1,1,102,0,0,10,6,1,4,0,32,39,11);
    const f = new W.Instance(m).exports.f;
    check(f(...Array.from({length:48}, (_,i)=>i)) === 39, 'last argument');
    check(f() === 0, 'missing i32 converts from undefined');
  )JS");
}

TEST_F(WebAssemblyTest, AliasesAndGrowth) {
  Eval(env, R"JS(
    const mem = memory();
    const a = mem.buffer;
    check(mem.grow(0) === 1 && a.byteLength === 0 && mem.buffer !== a, 'grow(0)');
    const b = mem.buffer;
    const out = new W.Instance(reexport(), {i:{mem}}).exports.mem;
    check(out === mem, 're-export identity');
    out.grow(1);
    check(b.byteLength === 0 && mem.buffer.byteLength === 131072, 'alias grow');
    // (memory (export "a") (export "b") 1)
    const exports = new W.Instance(mod(5,3,1,0,1,7,9,2,1,97,2,0,1,98,2,0)).exports;
    check(exports.a === exports.b, 'duplicate local memory exports');
  )JS");
}

TEST_F(WebAssemblyTest, StartGrowthIncludingTrap) {
  Eval(env, R"JS(
    for (const trap of [false, true]) {
      const mem = memory(), old = mem.buffer;
      // (func (start) i32.const 1 memory.grow drop [unreachable])
      const m = mod(1,4,1,96,0,0,...imported,3,2,1,0,8,1,0,
                    10,9+trap,1,7+trap,0,65,1,64,0,26,...(trap?[0]:[]),11);
      let failed = false;
      try { new W.Instance(m, {i:{mem}}); } catch (e) { failed = true; }
      check(failed === trap && old.byteLength === 0, 'start grow');
    }
  )JS");
}

TEST_F(WebAssemblyTest, ViewsOutliveWrapperAndStillDetach) {
  napi_handle_scope handles = nullptr;
  ASSERT_EQ(napi_open_handle_scope(env, &handles), napi_ok);
  Eval(env, R"JS(
    (() => {
      globalThis.bytes = new Uint8Array(memory().buffer);
      bytes[17] = 85;
      const mem = memory();
      globalThis.view = new Uint8Array(mem.buffer);
      // (func (export "grow") i32.const 1 memory.grow drop)
      const m = mod(1,4,1,96,0,0,...imported,3,2,1,0,
                    7,8,1,4,103,114,111,119,0,0,10,9,1,7,0,65,1,64,0,26,11);
      globalThis.grow = new W.Instance(m, {i:{mem}}).exports.grow;
    })();
  )JS");
  ASSERT_EQ(napi_close_handle_scope(env, handles), napi_ok);
  ASSERT_EQ(unofficial_napi_collect_garbage(env), napi_ok);
  Eval(env, R"JS(
    check(bytes[17] === 85, 'standalone buffer');
    grow();
    check(view.byteLength === 0, 'view detached after wrapper collection');
  )JS");
}

TEST_F(WebAssemblyTest, GettersAndUncloneableMemory) {
  Eval(env, R"JS(
    const first = [];
    Object.defineProperty(first, 0, {get(){ return memory(); }});
    let firstError;
    try { clone(first); } catch (e) { firstError = e; }
    check(firstError?.name === 'DataCloneError', 'first memory created by getter');
    const m = memory();
    for (const value of [42, mod()]) {
      const a = [];
      let calls = 0;
      Object.defineProperty(a, 0, {get(){ ++calls; return value; }});
      const result = clone(a);
      check(calls === 1, 'getter count');
      check(value === 42 ? result[0] === 42 : result[0] instanceof W.Module, 'getter value');
    }
    for (const value of [m, {nested:[m]}, new Map([[m,1]])]) {
      let error;
      try { clone(value); } catch (e) { error = e; }
      check(error?.name === 'DataCloneError', 'non-shared memory');
    }
    const map = new Map([['key',1]]);
    map[Symbol.iterator] = () => { throw Error('iterator called'); };
    check(clone(map).get('key') === 1, 'intrinsic map entries');
  )JS");
}

TEST_F(WebAssemblyTest, NativeSnapshotPreservesCyclesAndIgnoresOverrides) {
  Eval(env, R"JS(
    const m = mod(), map = new Map(), set = new Set();
    const obj = {map, set, ['__proto__']: m};
    map.set(m, set).set(map, obj);
    set.add(m).add(set).add(map);
    function fail() { throw Error('overridden collection operation called'); }
    Map.prototype.set = Map.prototype.entries = Map.prototype.forEach = fail;
    Set.prototype.add = Set.prototype.values = Set.prototype.forEach = fail;
    map[Symbol.iterator] = set[Symbol.iterator] = fail;
    let writes = 0, copy;
    Object.defineProperty(Array.prototype, 0, {
      configurable: true, set() { ++writes; }
    });
    try { copy = clone(obj); } finally { delete Array.prototype[0]; }
    check(writes === 0 && copy.map instanceof Map && copy.set instanceof Set,
          'native collection operations');
    check(Object.hasOwn(copy, '__proto__') && copy.__proto__ instanceof W.Module,
          'own data property');
    check(copy.map.get(copy.__proto__) === copy.set &&
          copy.map.get(copy.map) === copy, 'map aliases');
    check(copy.set.has(copy.__proto__) && copy.set.has(copy.set) &&
          copy.set.has(copy.map), 'set aliases');
  )JS");
}

TEST_F(WebAssemblyTest, ReentrantGettersAndThrownExceptions) {
  Eval(env, R"JS(
    const m = mod(), sentinel = {};
    let calls = 0, caught;
    const obj = {
      get a() {
        ++calls;
        delete this.b;
        Object.defineProperty(this, 'c', {enumerable:false});
        return clone(m);
      },
      b: memory(), c: memory()
    };
    const copy = clone(obj);
    check(calls === 1 && copy.a instanceof W.Module &&
          !('b' in copy) && !('c' in copy), 'getter snapshot');
    try { clone({m, get fail() { throw sentinel; }}); }
    catch (e) { caught = e; }
    check(caught === sentinel && clone(m) instanceof W.Module, 'getter exception');
  )JS");
}

TEST_F(WebAssemblyTest, OnlyCarriersRequireTheExtensionAtTheReceiver) {
  EnvScope receiver(runtime_.get());
  napi_value plain = nullptr, module = nullptr, out = nullptr;
  ASSERT_NO_FATAL_FAILURE(Eval(env, "mod()", &module));
  ASSERT_NO_FATAL_FAILURE(Eval(env, "[1, 2, 3]", &plain));
  unofficial_napi_message message = nullptr;
  ASSERT_EQ(unofficial_napi_message_create(env, plain, &message), napi_ok);
  ASSERT_EQ(unofficial_napi_message_take(receiver.env, message, &out), napi_ok);
  uint32_t length = 0;
  ASSERT_EQ(napi_get_array_length(receiver.env, out, &length), napi_ok);
  EXPECT_EQ(length, 3u);
  ASSERT_EQ(unofficial_napi_message_create(env, module, &message), napi_ok);
#ifdef NAPI_INSTALL_WEBASSEMBLY
  EXPECT_EQ(unofficial_napi_message_take(receiver.env, message, &out), napi_ok);
#else
  EXPECT_EQ(unofficial_napi_message_take(receiver.env, message, &out),
            napi_pending_exception);
  napi_value error = nullptr;
  EXPECT_EQ(napi_get_and_clear_last_exception(receiver.env, &error), napi_ok);
#endif
  ASSERT_EQ(unofficial_napi_message_create(env, module, &message), napi_ok);
  unofficial_napi_message_drop(message);
}

TEST_F(WebAssemblyTest, MessageSurvivesSenderAndPreservesIdentity) {
  unofficial_napi_message message = nullptr;
  {
    EnvScope other(runtime_.get());
    ASSERT_EQ(napi_webassembly_install(other.env), napi_ok);
    napi_value value = nullptr;
    ASSERT_NO_FATAL_FAILURE(Eval(other.env, R"JS(
      const m = new WebAssembly.Module(new Uint8Array([
        0,97,115,109,1,0,0,0,2,11,1,1,105,3,109,101,109,2,1,1,3,7,7,1,3,109,101,109,2,0]));
      const mem = new WebAssembly.Memory({initial:1,maximum:2,shared:true});
      new Uint8Array(mem.buffer)[5] = 61;
      const obj = {m, mem, map:new Map([[m,mem]]), set:new Set([mem])};
      obj.self = obj;
      obj
    )JS",
                                 &value));
    ASSERT_EQ(unofficial_napi_message_create(other.env, value, &message),
              napi_ok);
  }
  napi_value result = nullptr, global = nullptr;
  ASSERT_EQ(unofficial_napi_message_take(env, message, &result), napi_ok);
  ASSERT_EQ(napi_get_global(env, &global), napi_ok);
  ASSERT_EQ(napi_set_named_property(env, global, "received", result), napi_ok);
  Eval(env, R"JS(
    const {m,mem,map,set,self} = received;
    check(self === received && map.get(m) === mem && set.has(mem), 'message graph');
    check(new Uint8Array(mem.buffer)[5] === 61, 'shared storage');
    const original = memory();
    check(new W.Instance(m,{i:{mem:original}}).exports.mem === original, 'cloned export');
  )JS");
}

}  // namespace
