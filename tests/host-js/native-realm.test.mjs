import assert from 'node:assert/strict';
import test from 'node:test';
import { readFile } from 'node:fs/promises';
import vm from 'node:vm';

// Test the native Worker realm adapter embedded in the wasm-bindgen module:
// guest code runs in the Worker's own global when the embedder opts in through
// globalThis.__wasmerNapiNativeRealm, and in isolated scopes otherwise.
const rust = await readFile(new URL('../../src/snapi_js.rs', import.meta.url), 'utf8');
const inline = rust.match(/#\[wasm_bindgen\(inline_js = r#"([\s\S]*?)"#\)\]/)?.[1];
assert.ok(inline, 'host JavaScript implementation not found');
// These paths never parse or lower code with Acorn; fail loudly if they try.
const script = inline
  .replace("import { parse as wasmerNapiParse } from 'acorn';",
    'const wasmerNapiParse = () => { throw new Error("Unexpected Acorn source preparation"); };')
  .replaceAll('export function ', 'function ');
assert.ok(!/^import /m.test(script), 'unexpected import in the host JavaScript');
const apiNames = [...inline.matchAll(/export function (wasmer_napi_\w+)\(/g)].map(match => match[1]);

// Loads the host JavaScript into a fresh realm, with or without a native realm
// bridge, and records what the bridge is asked to do.
function load(native, overrides = {}) {
  const context = vm.createContext({ setTimeout, queueMicrotask, console });
  const calls = { scripts: [], depth: 0, enters: 0, leaves: 0, released: 0, checkpoints: [] };
  if (native) {
    context.__wasmerNapiNativeRealm = {
      evaluate(source, filename, lineOffset, columnOffset) {
        calls.scripts.push({ source, filename, lineOffset, columnOffset });
        return vm.runInContext(source, context, { filename });
      },
      binding(source) { return vm.runInContext(source, context); },
      enterCallback() { ++calls.depth; ++calls.enters; },
      leaveCallback() { --calls.depth; ++calls.leaves; },
      release() { ++calls.released; },
      checkpoint(...args) { calls.checkpoints.push(args); return Promise.resolve(); },
      ...overrides,
    };
  }
  vm.runInContext(`${script}\nthis.providerAPI = {${apiNames.join(',')}};`, context);
  return { context, api: context.providerAPI, calls };
}

test('a native realm runs scripts in the Worker global with their source positions', () => {
  const { api, calls, context } = load(true);
  assert.equal(api.wasmer_napi_has_native_realm(), true);
  assert.equal(api.wasmer_napi_can_create_global_context(), true);
  const root = api.wasmer_napi_create_global_context();
  const scope = api.wasmer_napi_global_context_scope(root);
  assert.equal(scope, vm.runInContext('globalThis', context));

  const source = "'use strict'; let lexical = 19; const base = 23; var globalValue = 11;";
  api.wasmer_napi_context_run_script(root, source, 'https://fixture.test/original.js', 4, 2);
  assert.deepEqual(calls.scripts, [
    { source, filename: 'https://fixture.test/original.js', lineOffset: 4, columnOffset: 2 },
  ]);
  // Global lexical declarations persist across scripts, as in a real Worker.
  assert.equal(api.wasmer_napi_context_run_script(root, 'lexical + base + globalValue', 'second.js', 0, 0), 53);
  assert.equal(api.wasmer_napi_context_eval(root, '(() => lexical + base)()'), 42);
  assert.equal(Object.hasOwn(scope, 'lexical'), false);
  assert.equal(scope.globalValue, 11);
  assert.equal(api.wasmer_napi_compile_function(scope, [], ['value'], 'return value + lexical;', '')(4), 23);
});

test('a native realm serves one environment and no secondary contexts', () => {
  const { api } = load(true);
  const root = api.wasmer_napi_create_global_context();
  const scope = api.wasmer_napi_global_context_scope(root);
  assert.equal(api.wasmer_napi_can_create_global_context(), false);
  assert.throws(() => api.wasmer_napi_create_global_context(), /lease already consumed/);
  const registry = api.wasmer_napi_create_realm_registry();
  assert.throws(() => api.wasmer_napi_create_realm_context(registry, null), /Secondary contexts/);
  assert.throws(() => api.wasmer_napi_create_realm_context(registry, {}), /Secondary contexts/);
  assert.throws(() => api.wasmer_napi_compile_module(scope, 'export default 42;', ''), /module/);
});

test('a native realm compiles functions inside context extensions, as V8 does', () => {
  const { api, context } = load(true);
  const root = api.wasmer_napi_create_global_context();
  const scope = api.wasmer_napi_global_context_scope(root);
  api.wasmer_napi_context_run_script(root, 'let lexical = "global lexical"; var shadowed = "global";', 'setup.js', 0, 0);
  // An HTML event handler's scopes: document, form, element (innermost).
  const documentScope = { title: 'document', shadowed: 'document', which: 'document' };
  const formScope = { action: 'form', shadowed: 'form' };
  const elementScope = { id: 'element', shadowed: 'element', [Symbol.unscopables]: { which: true } };
  elementScope.which = 'element (unscopable)';
  const handler = api.wasmer_napi_compile_function(scope, [documentScope, formScope, elementScope], ['event'],
    'return [event, shadowed, title, action, id, which, lexical, typeof __wasmerNapiContextExtensions];', 'handler');
  assert.deepEqual(Array.from(handler('click')),
    ['click', 'element', 'document', 'form', 'element', 'document', 'global lexical', 'undefined']);
  // Assignments to a scope's property write that object, others the global.
  api.wasmer_napi_compile_function(scope, [elementScope], [], 'id = "changed"; fresh = 1;', '')();
  assert.equal(elementScope.id, 'changed');
  assert.equal(vm.runInContext('fresh', context), 1);
  // A strict body is still allowed, and its function is the Worker realm's.
  const strict = api.wasmer_napi_compile_function(scope, [elementScope], [], "'use strict'; return this;", '');
  assert.equal(strict(), undefined);
  assert.equal(Object.getPrototypeOf(strict), vm.runInContext('Function.prototype', context));
  // The body is parsed alone: one that would close the wrapper and run code
  // outside it is a SyntaxError of the Worker realm, and nothing runs.
  const WorkerSyntaxError = vm.runInContext('SyntaxError', context);
  assert.throws(() => api.wasmer_napi_compile_function(scope, [elementScope], [],
    'return 1 }, globalThis.ran = 1, function () { return 2', ''), WorkerSyntaxError);
  assert.equal(vm.runInContext('typeof ran', context), 'undefined');
  assert.throws(() => api.wasmer_napi_compile_function(scope, [elementScope], [], 'return (', ''),
    WorkerSyntaxError);
  // Nothing an extension defines changes which objects are the scopes, and
  // the body reaches no array of them.
  vm.runInContext(`Object.defineProperty(Object.prototype, '__wasmerNapiContextExtensions', {
    configurable: true, get() { return [{ id: 'swapped' }, { id: 'swapped' }]; }, set() {} });`, context);
  const probe = api.wasmer_napi_compile_function(scope, [{ arguments: 'shadow' }, { id: 'inner' }], ['event'],
    'return [id, arguments.length, arguments[0]];', '');
  assert.deepEqual(Array.from(probe('click')), ['inner', 1, 'click']);
  vm.runInContext("delete Object.prototype.__wasmerNapiContextExtensions", context);
});

test('context extensions reject primitives and respect unscopables', () => {
  const { api } = load(true);
  const scope = api.wasmer_napi_global_context_scope(api.wasmer_napi_create_global_context());
  const compile = extensions => api.wasmer_napi_compile_function(scope, extensions, [], 'return id;', '');
  for (const value of [null, undefined, 0, false, 'text']) {
    assert.throws(() => compile([value]), /context extension/);
  }
  const outer = { id: 5 };
  const inner = { id: 7, [Symbol.unscopables]: { id: true } };
  const handler = compile([outer, inner]);
  assert.equal(handler(), 5);
  inner[Symbol.unscopables].id = false;
  assert.equal(handler(), 7);
});

test('a createRealm hook makes frame realms, which run their own scripts', () => {
  const frames = [];
  const { api, context } = load(true, {
    createRealm() {
      const global = vm.createContext({ frame: frames.length });
      const frame = {
        global,
        scripts: [],
        evaluate(source, filename, lineOffset, columnOffset) {
          frame.scripts.push({ source, filename, lineOffset, columnOffset });
          return vm.runInContext(source, global, { filename });
        },
        binding(source) { return vm.runInContext(source, global); },
        compileFunction(params, source, extensions) {
          frame.compiled = { params, source, extensions };
          return vm.compileFunction(source, params, { parsingContext: global, contextExtensions: extensions });
        },
      };
      frames.push(frame);
      return frame;
    },
  });
  const root = api.wasmer_napi_create_global_context();
  const registry = api.wasmer_napi_create_realm_registry();
  // Never over a sandbox: the embedder makes the global.
  assert.throws(() => api.wasmer_napi_create_realm_context(registry, {}), /Secondary contexts/);
  const key = api.wasmer_napi_create_realm_context(registry, null);
  assert.equal(frames.length, 1);
  assert.equal(key, frames[0].global);
  const realm = api.wasmer_napi_realm_context(registry, key);
  assert.equal(api.wasmer_napi_realm_global(realm), key);

  assert.equal(api.wasmer_napi_context_run_script(realm, 'var inFrame = frame + 1; inFrame', 'frame.js', 3, 1), 1);
  assert.deepEqual(frames[0].scripts, [{ source: 'var inFrame = frame + 1; inFrame', filename: 'frame.js', lineOffset: 3, columnOffset: 1 }]);
  assert.equal(api.wasmer_napi_context_eval(realm, 'inFrame * 2'), 2);
  assert.equal(vm.runInContext('typeof inFrame', context), 'undefined');

  const handler = api.wasmer_napi_compile_function(key, [{ extra: 5 }], ['event'], '#!x\nreturn event + extra + inFrame', 'handler.js');
  assert.deepEqual([...frames[0].compiled.params], ['event']);
  assert.equal(frames[0].compiled.source, '//x\nreturn event + extra + inFrame');
  assert.equal(handler(10), 16);

  // A function made in the frame realm is called with that realm, also
  // through the bridge's three-argument invokeCallback.
  const seen = [];
  const fn = api.wasmer_napi_make_callback(root, (self, args, newTarget, inRealm) => {
    seen.push(inRealm);
    return args[0];
  }, realm);
  assert.equal(fn(7), 7);
  assert.equal(seen[0], realm);

  // A second realm is another frame; a malformed frame, or one over the
  // Worker's own global, is refused.
  assert.notEqual(api.wasmer_napi_create_realm_context(registry, null), key);
  const refused = (createRealm, pattern) => {
    const loaded = load(true, { createRealm: () => createRealm(loaded.context) });
    loaded.api.wasmer_napi_create_global_context();
    assert.throws(() => loaded.api.wasmer_napi_create_realm_context(loaded.api.wasmer_napi_create_realm_registry(), null),
      pattern);
  };
  refused(() => ({ global: {}, evaluate() {} }), /Invalid native Worker realm frame: binding/);
  refused(context => ({ global: vm.runInContext('globalThis', context), evaluate() {}, binding() {}, compileFunction() {} }),
    /its own global/);
});

test('a frame realm\'s callbacks keep their realm through invokeCallback', () => {
  const calls = [];
  const { api } = load(true, {
    createRealm() {
      const global = vm.createContext({});
      return { global, evaluate() {}, binding() {}, compileFunction() {} };
    },
    invokeCallback(dispatch, self, args, newTarget) {
      calls.push(args.length);
      return dispatch(self, args, newTarget);
    },
  });
  const root = api.wasmer_napi_create_global_context();
  const registry = api.wasmer_napi_create_realm_registry();
  const realm = api.wasmer_napi_realm_context(registry, api.wasmer_napi_create_realm_context(registry, null));
  const seen = [];
  const inFrame = api.wasmer_napi_make_callback(root, (...dispatched) => { seen.push(dispatched[3]); }, realm);
  const inRoot = api.wasmer_napi_make_callback(root, (...dispatched) => { seen.push(dispatched.length); }, undefined);
  inFrame(1, 2);
  inRoot();
  assert.deepEqual(calls, [2, 0]);
  assert.equal(seen[0], realm);
  // The env's own functions keep the bridge's three-argument contract.
  assert.equal(seen[1], 3);
});

test('a native realm brackets callbacks, routes checkpoints and is never recycled', async () => {
  const { api, calls } = load(true);
  const root = api.wasmer_napi_create_global_context();
  const callback = api.wasmer_napi_make_callback(root, (receiver, args) => {
    assert.equal(calls.depth, 1);
    assert.equal(receiver.marker, 41);
    return args[0] + 1;
  });
  assert.equal(callback.call({ marker: 41 }, 5), 6);
  const throwing = api.wasmer_napi_make_callback(root, () => { throw Error('callback test'); });
  assert.throws(throwing, /callback test/);
  assert.deepEqual([calls.depth, calls.enters, calls.leaves], [0, 2, 2]);

  await api.wasmer_napi_event_loop_checkpoint(false, true);
  assert.deepEqual(calls.checkpoints, [[false, true]]);

  api.wasmer_napi_release_global_context(root);
  assert.equal(calls.released, 1);
  assert.equal(callback.call({ marker: 41 }, 5), undefined, 'released callbacks cannot dispatch into Rust');
  assert.equal(api.wasmer_napi_can_create_global_context(), false, 'a released realm is not recycled');
});

test('an invokeCallback hook makes calls into the guest, inside the bracket', () => {
  const standIn = { name: 'stand-in' };
  const real = { name: 'real' };
  const hooked = [];
  const { api, calls } = load(true, {
    // As an embedder virtualizing globals would: map the receiver to the real
    // one, and change the result on the way back.
    invokeCallback(dispatch, receiver, args, newTarget) {
      hooked.push([calls.depth, newTarget]);
      return dispatch(receiver === standIn ? real : receiver, args, newTarget) * 10;
    },
  });
  const root = api.wasmer_napi_create_global_context();
  const callback = api.wasmer_napi_make_callback(root, (receiver, args) => {
    assert.equal(receiver, real);
    return args[0] + 1;
  });
  assert.equal(callback.call(standIn, 4), 50);
  assert.deepEqual(hooked, [[1, undefined]]);
  assert.deepEqual([calls.depth, calls.enters, calls.leaves], [0, 1, 1]);
  // A throwing hook still leaves the bracket.
  const throwing = load(true, { invokeCallback() { throw new Error('invoke test'); } });
  const throwingRoot = throwing.api.wasmer_napi_create_global_context();
  assert.throws(() => throwing.api.wasmer_napi_make_callback(throwingRoot, () => 1)(), /invoke test/);
  assert.deepEqual([throwing.calls.depth, throwing.calls.enters, throwing.calls.leaves], [0, 1, 1]);
});

test('without the bridge, contexts stay isolated from the global and each other', () => {
  const { api, context } = load(false);
  assert.equal(api.wasmer_napi_has_native_realm(), false);
  const first = api.wasmer_napi_create_global_context();
  const second = api.wasmer_napi_create_global_context();
  api.wasmer_napi_context_eval(first, 'globalThis.fixtureValue = 17');
  assert.equal(first.scope.fixtureValue, 17);
  assert.equal(second.scope.fixtureValue, undefined);
  assert.equal(vm.runInContext('globalThis.fixtureValue', context), undefined);
  assert.equal(api.wasmer_napi_can_create_global_context(), true);
});

test('the module captures the bridge and removes it from the global', () => {
  const { context, api } = load(true);
  assert.equal(api.wasmer_napi_has_native_realm(), true);
  assert.equal(vm.runInContext('typeof __wasmerNapiNativeRealm', context), 'undefined');
});

test('the module refuses a bridge it cannot remove from the global', () => {
  const context = vm.createContext({ setTimeout, queueMicrotask, console });
  vm.runInContext(`Object.defineProperty(globalThis, '__wasmerNapiNativeRealm', {
    value: { evaluate() {}, binding() {}, enterCallback() {}, leaveCallback() {} },
  });`, context);
  assert.throws(() => vm.runInContext(script, context), /must be a configurable global property/);
});

test('checkpoint, release and drain hook failures stay inside the bridge', async () => {
  const errors = [];
  const { api, context } = load(true, {
    checkpoint() { throw new Error('checkpoint test'); },
    release() { throw new Error('release test'); },
    enterCallback() { throw new Error('enter test'); },
    leaveCallback() { throw new Error('leave test'); },
  });
  context.console = { error: (...args) => errors.push(args[1].message) };
  const root = api.wasmer_napi_create_global_context();
  // A throwing checkpoint becomes a rejected Promise, not a synchronous throw,
  // and is logged, since the guest only sees a status.
  const checkpoint = api.wasmer_napi_event_loop_checkpoint(false, true);
  await assert.rejects(checkpoint, /checkpoint test/);
  // The drain has already taken its record: the hooks must not skip it.
  api.wasmer_napi_native_realm_enter();
  api.wasmer_napi_native_realm_leave();
  api.wasmer_napi_release_global_context(root);
  assert.deepEqual(errors, ['checkpoint test', 'enter test', 'leave test', 'release test']);
});

test('a checkpoint that rejects later is logged too', async () => {
  const errors = [];
  const { api, context } = load(true, {
    checkpoint() { return Promise.reject(new Error('async checkpoint test')); },
  });
  context.console = { error: (...args) => errors.push(args[1].message) };
  await assert.rejects(api.wasmer_napi_event_loop_checkpoint(true, false), /async checkpoint test/);
  assert.deepEqual(errors, ['async checkpoint test']);
});

test('without a checkpoint hook the default checkpoint runs', async () => {
  const { api } = load(true, { checkpoint: undefined });
  await api.wasmer_napi_event_loop_checkpoint(false, true);
});

test('callbacks see new.target, compiled functions accept a hashbang', () => {
  const { api } = load(true);
  const root = api.wasmer_napi_create_global_context();
  const scope = api.wasmer_napi_global_context_scope(root);
  const seen = [];
  const ctor = api.wasmer_napi_make_callback(root, (receiver, args, newTarget) => {
    seen.push(newTarget);
  });
  ctor();
  new ctor();
  assert.deepEqual(seen, [undefined, ctor]);
  const entry = api.wasmer_napi_compile_function(scope, [], ['x'], '#!/usr/bin/env node\nreturn x * 2;', 'main.js');
  assert.equal(entry(21), 42);
});

test('guest code run from a drain is bracketed in a native realm only', () => {
  const native = load(true);
  native.api.wasmer_napi_native_realm_enter();
  assert.equal(native.calls.depth, 1);
  native.api.wasmer_napi_native_realm_leave();
  assert.deepEqual([native.calls.depth, native.calls.enters, native.calls.leaves], [0, 1, 1]);
  const ordinary = load(false);
  ordinary.api.wasmer_napi_native_realm_enter();
  ordinary.api.wasmer_napi_native_realm_leave();
});

test('retiring a native frame unlinks it before cleanup, only once', () => {
  let releases = 0;
  let duringCleanup;
  const { api } = load(true, {
    createRealm: () => ({
      global: {}, evaluate() {}, binding() {}, compileFunction() {},
      dispose() {
        releases++;
        duringCleanup = api.wasmer_napi_realm_context(registry, first);
        api.wasmer_napi_discard_realm(registry, first, context);
      },
    }),
  });
  api.wasmer_napi_create_global_context();
  const registry = api.wasmer_napi_create_realm_registry();
  const first = api.wasmer_napi_create_realm_context(registry, null);
  const second = api.wasmer_napi_create_realm_context(registry, null);
  const context = api.wasmer_napi_realm_context(registry, first);
  api.wasmer_napi_discard_realm(registry, first, context);
  assert.equal(releases, 1);
  assert.equal(duringCleanup, undefined);
  assert.equal(api.wasmer_napi_realm_context(registry, first), undefined);
  assert.equal(api.wasmer_napi_is_native_frame(api.wasmer_napi_realm_context(registry, second)), true);
});
