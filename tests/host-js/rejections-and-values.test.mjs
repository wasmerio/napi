import assert from 'node:assert/strict';
import test from 'node:test';
import { readFile } from 'node:fs/promises';
import vm from 'node:vm';
import { execFileSync } from 'node:child_process';

// Test the host JavaScript behind napi_detach_arraybuffer,
// napi_create_dataview, unofficial_napi_get_constructor_name and
// unofficial_napi_set_promise_reject_callback, embedded in the wasm-bindgen
// module, loaded into a `vm` realm.
const rust = await readFile(new URL('../../src/snapi_js.rs', import.meta.url), 'utf8');
const inline = rust.match(/#\[wasm_bindgen\(inline_js = r#"([\s\S]*?)"#\)\]/)?.[1];
assert.ok(inline, 'host JavaScript implementation not found');
const script = inline
  .replace("import { parse as wasmerNapiParse } from 'acorn';",
    'const wasmerNapiParse = () => { throw new Error("Unexpected Acorn source preparation"); };')
  .replaceAll('export function ', 'function ');

// `before` runs in the realm before the host JavaScript loads.
function load({ globals = {}, before = '' } = {}) {
  const context = vm.createContext({ setTimeout, queueMicrotask, console, ...globals });
  if (before) vm.runInContext(before, context);
  vm.runInContext(script, context);
  const local = source => vm.runInContext(source, context);
  return { context, local };
}

function isDetached(buffer) {
  try {
    new Uint8Array(buffer, 0, 0);
    return false;
  } catch {
    return true;
  }
}

for (const [variant, before, globals] of [
  ['with ArrayBuffer.prototype.transfer', '', {}],
  ['with structuredClone', 'delete ArrayBuffer.prototype.transfer', { structuredClone }],
]) {
  test(`buffers are detached ${variant}`, () => {
    const { local } = load({ before, globals });
    const detach = local('wasmer_napi_detach_arraybuffer');
    const live = local('new ArrayBuffer(16)');
    assert.equal(detach(live), 1);
    assert.ok(isDetached(live));
    assert.equal(detach(live), 1, 'detaching a detached buffer succeeds');
    const resizable = local('new ArrayBuffer(4, { maxByteLength: 16 })');
    assert.equal(detach(resizable), 1);
    assert.ok(isDetached(resizable));
    const other = new ArrayBuffer(8);
    assert.equal(detach(other), 1, 'a buffer of another realm');
    assert.ok(isDetached(other));
    const memory = new WebAssembly.Memory({ initial: 1 });
    assert.equal(detach(memory.buffer), 0, "a WebAssembly memory's buffer can't be detached");
    assert.equal(memory.buffer.byteLength, 65536);
    assert.equal(detach(local('new SharedArrayBuffer(8)')), -1);
    assert.equal(detach(local('new Uint8Array(8)')), -1);
    assert.equal(detach({ byteLength: 8 }), -1);
    assert.equal(detach(undefined), -1);
  });
}

test('DataViews are checked and made with the intrinsic constructor', () => {
  const { local } = load();
  const create = local('wasmer_napi_create_dataview');
  const buffer = local('new ArrayBuffer(16)');
  local(`globalThis.DataView = function () { throw new Error('global DataView'); };`);
  const view = create(buffer, 4, 8);
  assert.equal(local('Object.prototype.toString').call(view), '[object DataView]');
  assert.equal(view.byteOffset, 4);
  assert.equal(view.byteLength, 8);
  assert.equal(view.buffer, buffer);
  assert.equal(create(buffer, 16, 0).byteLength, 0, 'an empty view at the end');
  assert.equal(create(buffer, 8, 9), false);
  assert.equal(create(buffer, 17, 0), false);
  assert.equal(create(buffer, 0xffffffff, 1), false);
  const shared = local('new SharedArrayBuffer(8)');
  assert.equal(create(shared, 0, 8).buffer, shared);
  assert.equal(create(shared, 4, 5), false);
  assert.equal(create(local('new Uint8Array(8)'), 0, 0), null);
  assert.equal(create({ byteLength: 8 }, 0, 0), null);
  const detached = local('new ArrayBuffer(8)');
  structuredClone(detached, { transfer: [detached] });
  assert.equal(create(detached, 0, 1), false);
  // V8's provider makes an empty DataView here; JavaScript can't.
  assert.throws(() => create(detached, 0, 0), { name: 'TypeError' });
});

test('constructor names follow V8: toStringTag, then the prototype chain', () => {
  const { local } = load();
  const name = local('wasmer_napi_constructor_name');
  // What V8's GetConstructorName gives (Node's util.getConstructorName).
  for (const [source, expected] of [
    ['({})', 'Object'],
    ['[]', 'Array'],
    ['new Map()', 'Map'],
    ['Math', 'Math'],
    ['({ [Symbol.toStringTag]: "Tagged" })', 'Tagged'],
    ['({ [Symbol.toStringTag]: 42 })', 'Object'],
    ['(function () {})', 'Function'],
    ['class Point {}; new Point()', 'Point'],
    ['class Base {}; class Derived extends Base {}; new Derived()', 'Derived'],
    ['class Shape {}; Object.create(Object.create(Shape.prototype))', 'Shape'],
    ['class P {}; P.prototype', 'Object'],
    ['function Foo() {}; Foo.prototype', 'Object'],
    ['class Q {}; ({ constructor: Q })', 'Object'],
    ['Object.create(null)', 'Object'],
    ['Object.create(Object.create(null))', 'Object'],
    ['class MyMap extends Map {}; new MyMap()', 'MyMap'],
    ['class MyPromise extends Promise {}; new MyPromise(() => {})', 'MyPromise'],
    ['class A {}; Object.create(Object.create(A.prototype, { constructor: { value: Object } }))', 'A'],
    ['class D {}; Object.create(Object.create(D.prototype, { constructor: { value: 5 } }))', 'D'],
    ['class Tagged { get [Symbol.toStringTag]() { return "no"; } }; new Tagged()', 'Tagged'],
    ['Object.setPrototypeOf([], null)', 'Array'],
  ]) {
    assert.equal(name(local(source)), expected, source);
  }
  local('globalThis.ran = false');
  const accessor = local(`Object.create({ get constructor() { globalThis.ran = true; return Map; } })`);
  assert.equal(name(accessor), 'Object', 'an accessor constructor is not read');
  const shadowed = local(`class R {}; Object.create(Object.create(R.prototype, {
    constructor: { get() { globalThis.ran = true; return Map; } } }))`);
  assert.equal(name(shadowed), 'R', 'an accessor constructor is passed over');
  local(`Object.defineProperty(Object.prototype, 'value', { configurable: true,
    get() { globalThis.ran = true; return Map; } })`);
  assert.equal(name(accessor), 'Object');
  assert.equal(local('ran'), false, 'no getter ran');
  const trap = local(`new Proxy({}, { getPrototypeOf() { throw new Error('trap'); } })`);
  assert.equal(name(trap), 'Object');
});

test('BigInts convert to and from 64 bits with the intrinsics', () => {
  const { local } = load();
  const fits = local('wasmer_napi_bigint_fits');
  const bits = local('wasmer_napi_bigint_bits');
  const from = local('wasmer_napi_bigint_from_bits');
  local('BigInt.asIntN = BigInt.asUintN = () => 0n');
  assert.equal(fits(5n, true), 1);
  assert.equal(fits(-5n, true), 1);
  assert.equal(fits(-5n, false), 0);
  assert.equal(fits(2n ** 63n, true), 0);
  assert.equal(fits(2n ** 63n, false), 1);
  assert.equal(fits(2n ** 64n, false), 0);
  assert.equal(fits(5, true), -1);
  assert.equal(fits(local('Object(5n)'), true), -1);
  assert.equal(bits(2n ** 64n + 5n), 5n);
  assert.equal(bits(2n ** 64n - 1n), -1n);
  assert.equal(from(-1n, true), -1n);
  assert.equal(from(-1n, false), 2n ** 64n - 1n);
});

test('a host with no rejection events refuses a reject callback', () => {
  const { local } = load();
  assert.equal(local('wasmer_napi_listen_promise_rejections')(() => {}), null);
});

// node:test fails a test that leaves a rejection unhandled, so the process
// events are checked in a child process of their own.
function runRejections(body) {
  const child = `
    const vm = require('node:vm');
    const context = vm.createContext({ setTimeout, queueMicrotask, process,
      console: { error: message => errors.push(message) } });
    const errors = [];
    vm.runInContext(${JSON.stringify(script)}, context);
    const listen = vm.runInContext('wasmer_napi_listen_promise_rejections', context);
    const tick = () => new Promise(resolve => setTimeout(resolve, 10));
    const counts = () => [process.listenerCount('unhandledRejection'),
      process.listenerCount('rejectionHandled')];
    (async () => { ${body} })().then(result => console.log(JSON.stringify(result)));
  `;
  return JSON.parse(execFileSync(process.execPath, ['-e', child], { encoding: 'utf8' }));
}

test("Node's process events call the reject callback as V8 does", () => {
  const result = runRejections(`
    const before = counts();
    const calls = [];
    const remove = listen((...args) => calls.push(args));
    const reason = new Error('rejected');
    const promise = Promise.reject(reason);
    await tick();
    const unhandled = calls.map(([event, p, value]) => [event, p === promise, value === reason]);
    promise.catch(() => {});
    await tick();
    const handled = calls.slice(1).map(([event, p, value]) => [event, p === promise, value === undefined, calls[1].length]);
    remove();
    return { unhandled, handled, removed: typeof remove, before, after: counts(), errors };
  `);
  assert.equal(result.removed, 'function');
  assert.deepEqual(result.unhandled, [[0, true, true]]);
  assert.deepEqual(result.handled, [[1, true, true, 3]]);
  assert.deepEqual(result.after, result.before);
  assert.deepEqual(result.errors, []);
});

test('reject callback exceptions are reported, not thrown', () => {
  const result = runRejections(`
    const remove = listen(() => { throw new Error('callback'); });
    const promise = Promise.reject(new Error('rejected'));
    await tick();
    promise.catch(() => {});
    await tick();
    remove();
    return { errors };
  `);
  assert.deepEqual(result.errors, [
    'Exception in PromiseRejectCallback:\nError: callback',
    'Exception in PromiseRejectCallback:\nError: callback',
  ]);
});

// A stand-in for a browser Worker global, set up before the host JavaScript
// loads: EventTarget's listener methods record what is added on the global,
// and events say whether the host made them (isTrusted, own and read-only as
// in browsers).
const browserGlobal = `
  globalThis.onunhandledrejection = null;
  globalThis.listeners = [];
  globalThis.EventTarget = class EventTarget {
    addEventListener(type, listener, capture) { listeners.push({ target: this, type, listener, capture }); }
    removeEventListener(type, listener, capture) {
      const index = listeners.findIndex(entry => entry.target === this && entry.type === type &&
        entry.listener === listener && entry.capture === capture);
      if (index >= 0) listeners.splice(index, 1);
    }
  };
  globalThis.Event = class Event {
    #prevented = false;
    constructor(trusted) { Object.defineProperty(this, 'isTrusted', { value: trusted }); }
    preventDefault() { this.#prevented = true; }
    get prevented() { return this.#prevented; }
  };
  globalThis.PromiseRejectionEvent = class PromiseRejectionEvent extends Event {
    #promise; #reason;
    constructor(trusted, promise, reason) { super(trusted); this.#promise = promise; this.#reason = reason; }
    get promise() { return this.#promise; }
    get reason() { return this.#reason; }
  };
  globalThis.fire = (type, trusted, promise, reason) => {
    const event = new PromiseRejectionEvent(trusted, promise, reason);
    for (const { listener } of listeners.filter(entry => entry.type === type)) listener(event);
    return event;
  };
`;

test("a browser's rejection events call the reject callback as V8 does", () => {
  const { local } = load({ before: browserGlobal });
  const calls = [];
  let fail = false;
  const remove = local('wasmer_napi_listen_promise_rejections')((...args) => {
    calls.push(args);
    if (fail) throw new Error('callback');
  });
  assert.equal(typeof remove, 'function');
  assert.deepEqual(JSON.parse(local('JSON.stringify(listeners.map(({ target, type, capture }) => [target === globalThis, type, capture]))')),
    [[true, 'unhandledrejection', true], [true, 'rejectionhandled', true]]);
  // Page code replacing what the listeners read changes nothing.
  local(`Object.defineProperty(PromiseRejectionEvent.prototype, 'promise', { get() { return 'forged'; } });
    Event.prototype.preventDefault = () => { throw new Error('preventDefault'); };`);
  const promise = {}, reason = new Error('rejected');
  const fire = local('fire');
  const unhandled = fire('unhandledrejection', true, promise, reason);
  assert.equal(calls.length, 1);
  assert.equal(calls[0][0], 0);
  assert.equal(calls[0][1], promise);
  assert.equal(calls[0][2], reason);
  assert.equal(unhandled.prevented, true, "the guest reports it, not the browser");
  fire('rejectionhandled', true, promise, reason);
  assert.deepEqual(calls[1], [1, promise, undefined]);
  assert.equal(calls[1].length, 3);
  const synthetic = fire('unhandledrejection', false, promise, reason);
  fire('rejectionhandled', false, promise, reason);
  assert.equal(calls.length, 2, 'events a script dispatches are ignored');
  assert.equal(synthetic.prevented, false);
  fail = true;
  const errors = [];
  local('console').error = message => errors.push(message);
  const failed = fire('unhandledrejection', true, promise, reason);
  assert.equal(failed.prevented, false, 'a rejection the callback did not take is left to the browser');
  assert.deepEqual(errors, ['Exception in PromiseRejectCallback:\nError: callback']);
  remove();
  assert.equal(local('listeners.length'), 0);
});

test('a global without onunhandledrejection at load refuses a reject callback', () => {
  const { local } = load({ before: browserGlobal.replace('globalThis.onunhandledrejection = null;', '') });
  local('globalThis.onunhandledrejection = null');
  assert.equal(local('wasmer_napi_listen_promise_rejections')(() => {}), null);
});
