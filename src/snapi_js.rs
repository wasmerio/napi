//! wasm-bindgen backed implementation of the private `snapi_bridge_*` ABI.
//!
//! The guest marshalling layer intentionally remains shared with the native
//! V8 backend. This module owns JavaScript values in the embedding realm and
//! publishes the C symbols that layer already calls.

#![allow(clippy::missing_safety_doc)]

use std::{
    cell::{Cell, RefCell, UnsafeCell},
    collections::VecDeque,
    ffi::{CStr, CString, c_void},
    ptr,
    rc::Rc,
    slice,
    sync::{
        Mutex,
        atomic::{AtomicU32, Ordering},
    },
};

use js_sys::{
    Array, ArrayBuffer, Date, Error, Function, Object, Promise, Reflect, SharedArrayBuffer,
    TypeError, Uint8Array, WeakMap, WeakRef,
};
use wasm_bindgen::{JsCast, JsValue, closure::Closure, prelude::wasm_bindgen};
use wasm_bindgen_futures::JsFuture;

// Every map here is keyed by ids this provider allocates or by host addresses.
use crate::id_hash::IdHashMap;
use crate::snapi::{
    SnapiEnv, SnapiEnvState, SnapiUnofficialHeapCodeStatistics, SnapiUnofficialHeapSpaceStatistics,
    SnapiUnofficialHeapStatistics,
};

const NAPI_OK: i32 = 0;
const NAPI_INVALID_ARG: i32 = 1;
const NAPI_OBJECT_EXPECTED: i32 = 2;
const NAPI_STRING_EXPECTED: i32 = 3;
const NAPI_NAME_EXPECTED: i32 = 4;
const NAPI_FUNCTION_EXPECTED: i32 = 5;
const NAPI_NUMBER_EXPECTED: i32 = 6;
const NAPI_ARRAY_EXPECTED: i32 = 8;
const NAPI_GENERIC_FAILURE: i32 = 9;
const NAPI_PENDING_EXCEPTION: i32 = 10;
const NAPI_BIGINT_EXPECTED: i32 = 17;
const NAPI_ARRAYBUFFER_EXPECTED: i32 = 19;
const JS_BACKING_TOKEN_MARKER: u64 = 1 << 63;
const CALLBACK_DEFERRED: u32 = u32::MAX;

const SERIALIZED_MESSAGE_SEQUENCE_BITS: u32 = 20;
const SERIALIZED_MESSAGE_SEQUENCE_MASK: u32 = (1 << SERIALIZED_MESSAGE_SEQUENCE_BITS) - 1;
const SERIALIZED_MESSAGE_SCOPE_MAX: u32 = (1 << (32 - SERIALIZED_MESSAGE_SEQUENCE_BITS)) - 1;

static NEXT_SERIALIZED_MESSAGE_SEQUENCE: AtomicU32 = AtomicU32::new(1);

// Runtime flags configure the provider, not an individual N-API environment
// or calling thread. Worker environments are created on guest pthreads, so a
// thread-local configuration would incorrectly make the process-global setup
// performed by the main thread invisible there.
static RUNTIME_ENGINE_FLAGS: Mutex<Option<Vec<u8>>> = Mutex::new(None);

fn next_serialized_message(scope: u32) -> Option<u32> {
    if scope > SERIALIZED_MESSAGE_SCOPE_MAX {
        return None;
    }
    let sequence = NEXT_SERIALIZED_MESSAGE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    if sequence == 0 || sequence > SERIALIZED_MESSAGE_SEQUENCE_MASK {
        return None;
    }
    Some((scope << SERIALIZED_MESSAGE_SEQUENCE_BITS) | sequence)
}

#[wasm_bindgen(inline_js = r#"
import { parse as wasmerNapiParse } from 'acorn';

// Objects with a guest finalizer. The host's FinalizationRegistry reports each
// collection by queueing the object's id, so a drain takes only what is ready
// instead of checking every object. Guest finalizers still run on the ordinary
// N-API drain, never in a host GC callback. An agent's two lists (finalizers
// and buffer finalizers) share one registry, so the host reports an object's
// collection to both in the same task. Host intrinsics are captured before
// author code can replace globals or prototypes.
const wasmerNapiFinalizerRegistry = globalThis.FinalizationRegistry;
const wasmerNapiFinalizerMap = globalThis.Map;
const wasmerNapiFinalizerGet = Function.call.bind(Map.prototype.get);
const wasmerNapiFinalizerSet = Function.call.bind(Map.prototype.set);
const wasmerNapiFinalizerDelete = Function.call.bind(Map.prototype.delete);
const wasmerNapiFinalizerRegister = Function.call.bind(FinalizationRegistry.prototype.register);
const wasmerNapiFinalizerUnregister = Function.call.bind(FinalizationRegistry.prototype.unregister);
export function wasmer_napi_finalizer_registry_create() {
  // id -> {token, queue} for each object still watched.
  const watched = new wasmerNapiFinalizerMap();
  const registry = new wasmerNapiFinalizerRegistry(id => {
    const entry = wasmerNapiFinalizerGet(watched, id);
    if (entry === undefined) return;
    wasmerNapiFinalizerDelete(watched, id);
    entry.queue.enqueue(id);
  });
  return {watched, registry, next: 1};
}
export function wasmer_napi_finalizer_queue_create(shared) {
  const ready = new wasmerNapiFinalizerMap();
  let head = null, tail = null;
  const unqueue = id => {
    const node = wasmerNapiFinalizerGet(ready, id);
    if (node === undefined) return;
    if (node.previous) node.previous.next = node.next; else head = node.next;
    if (node.next) node.next.previous = node.previous; else tail = node.previous;
    wasmerNapiFinalizerDelete(ready, id);
  };
  const queue = {
    register(target) {
      // Ids are never reused, including after remove_wrap or a failed call.
      // They stay exact up to 2^53 - 1 (Number.MAX_SAFE_INTEGER).
      if (shared.next > 9007199254740991) return 0;
      const id = shared.next++, token = {};
      wasmerNapiFinalizerRegister(shared.registry, target, id, token);
      wasmerNapiFinalizerSet(shared.watched, id, {token, queue});
      return id;
    },
    enqueue(id) {
      if (wasmerNapiFinalizerGet(ready, id) !== undefined) return;
      const node = {id, previous: tail, next: null};
      wasmerNapiFinalizerSet(ready, id, node);
      if (tail) tail.next = node; else head = node;
      tail = node;
    },
    take() {
      if (!head) return 0;
      const id = head.id;
      unqueue(id);
      return id;
    },
    remove(id) {
      const entry = wasmerNapiFinalizerGet(shared.watched, id);
      if (entry !== undefined) {
        wasmerNapiFinalizerDelete(shared.watched, id);
        wasmerNapiFinalizerUnregister(shared.registry, entry.token);
      }
      unqueue(id);
    },
  };
  return queue;
}
export function wasmer_napi_finalizer_register(queue, target) { return queue.register(target); }
export function wasmer_napi_finalizer_take(queue) { return queue.take(); }
export function wasmer_napi_finalizer_remove(queue, id) { queue.remove(id); }
export function wasmer_napi_finalizer_retry(queue, id) { queue.enqueue(id); }

export function wasmer_napi_has_jspi() {
  return typeof WebAssembly.Suspending === 'function' &&
         typeof WebAssembly.promising === 'function';
}
export function wasmer_napi_instanceof(value, ctor) {
  return value instanceof ctor;
}
// Intrinsics captured at load, so page code replacing them changes nothing.
const wasmerNapiGetPrototypeOf = Object.getPrototypeOf;
const wasmerNapiSetPrototypeOf = Reflect.setPrototypeOf;
const wasmerNapiFreeze = Object.freeze;
const wasmerNapiSeal = Object.seal;
const wasmerNapiKeys = Object.keys;
const wasmerNapiIsArray = Array.isArray;
const wasmerNapiConstruct = Reflect.construct;
export function wasmer_napi_get_prototype(value) {
  return wasmerNapiGetPrototypeOf(value);
}
// As V8's Object::SetPrototype, which Node's node_api_set_prototype calls: a
// refused change (a non-extensible object, a prototype cycle) is a failure,
// not an exception, and so is a Proxy trap's exception, which V8 doesn't let
// propagate. A prototype that is neither an object nor null is ignored, and
// a primitive's object wrapper would be temporary. Returns false on failure.
// JavaScript can't tell a Proxy apart, so for one this approximates V8's
// Proxy branch: there a trap returning false succeeds and a primitive
// prototype fails.
function wasmerNapiIsObject(value) {
  return value !== null && (typeof value === 'object' || typeof value === 'function');
}
// Portable lazy properties are accessors until their first successful read.
// Locked accessors cannot become data properties: they memoize instead. No
// global reflection or integrity-level builtins are patched to hide this.
const wasmerNapiLazyGetters = new WeakMap();
const wasmerNapiLazyHolders = new WeakSet();
const wasmerNapiLazyGet = Function.call.bind(WeakMap.prototype.get);
const wasmerNapiLazySet = Function.call.bind(WeakMap.prototype.set);
const wasmerNapiLazyHasHolder = Function.call.bind(WeakSet.prototype.has);
const wasmerNapiLazyAddHolder = Function.call.bind(WeakSet.prototype.add);
const wasmerNapiLazyDescriptor = Object.getOwnPropertyDescriptor;
const wasmerNapiLazyDefine = Reflect.defineProperty;
const wasmerNapiLazyApply = Reflect.apply;
const wasmerNapiLazyNumber = Number;
const wasmerNapiLazyString = String;
const wasmerNapiLazyRangeError = RangeError;
const wasmerNapiLazyTypeError = TypeError;
const wasmerNapiLazyTypedArrayLength = Function.call.bind(
  Object.getOwnPropertyDescriptor(Object.getPrototypeOf(Uint8Array.prototype), 'length').get);
let wasmerNapiLazyInitializing;

function wasmerNapiLazyDefinition(holder, key, descriptor) {
  if (!descriptor) return undefined;
  const getter = wasmerNapiLazyDescriptor(descriptor, 'get')?.value;
  if (typeof getter !== 'function') return undefined;
  const definition = wasmerNapiLazyGet(wasmerNapiLazyGetters, getter);
  return definition?.holder === holder && definition.key === key &&
    definition.setter === wasmerNapiLazyDescriptor(descriptor, 'set')?.value ? definition : undefined;
}
function wasmerNapiLazyCommit(definition, descriptor, value) {
  if (descriptor.configurable && !wasmerNapiLazyDefine(definition.holder, definition.key, {
    __proto__: null, value, writable: definition.writable,
    enumerable: descriptor.enumerable, configurable: descriptor.configurable,
  })) throw new wasmerNapiLazyTypeError('Cannot materialize a lazy property');
  definition.value = value;
  definition.initialized = true;
  definition.initializer = undefined;
  return value;
}
// Capture only the record, so clearing its initializer releases the function
// and its realm even if somebody saved the accessor's descriptor.
function wasmerNapiLazyAccessors(definition) {
  definition.getter = function () {
    'use strict';
    if (definition.initialized) return definition.value;
    for (let running = wasmerNapiLazyInitializing; running; running = running.outer) {
      if (running.holder === definition.holder && running.key === definition.key) {
        throw new wasmerNapiLazyRangeError('A lazy property was read by its own initializer');
      }
    }
    const outer = wasmerNapiLazyInitializing;
    wasmerNapiLazyInitializing = {holder: definition.holder, key: definition.key, outer};
    let value;
    try {
      value = wasmerNapiLazyApply(definition.initializer, definition.holder, [definition.key]);
    } finally {
      wasmerNapiLazyInitializing = outer;
    }
    const descriptor = wasmerNapiLazyDescriptor(definition.holder, definition.key);
    if (definition.initialized ||
        wasmerNapiLazyDefinition(definition.holder, definition.key, descriptor) !== definition) {
      throw new wasmerNapiLazyTypeError('A lazy property changed while its initializer ran');
    }
    return wasmerNapiLazyCommit(definition, descriptor, value);
  };
  definition.setter = !definition.writable ? undefined : function (value) {
    'use strict';
    if (this !== definition.holder) {
      if (!wasmerNapiIsObject(this)) {
        throw new wasmerNapiLazyTypeError('Cannot assign an inherited lazy property');
      }
      const own = wasmerNapiLazyDescriptor(this, definition.key);
      if ((own && wasmerNapiLazyDescriptor(own, 'writable')?.value !== true) ||
          !wasmerNapiLazyDefine(this, definition.key, own ? {__proto__: null, value} : {
            __proto__: null, value, writable: true, enumerable: true, configurable: true,
          })) throw new wasmerNapiLazyTypeError('Cannot assign an inherited lazy property');
      return;
    }
    const descriptor = wasmerNapiLazyDescriptor(definition.holder, definition.key);
    if (wasmerNapiLazyDefinition(definition.holder, definition.key, descriptor) !== definition) {
      throw new wasmerNapiLazyTypeError('A lazy property changed before assignment');
    }
    wasmerNapiLazyCommit(definition, descriptor, value);
  };
  wasmerNapiLazySet(wasmerNapiLazyGetters, definition.getter, definition);
}
export function wasmer_napi_define_lazy_data_properties(object, names, initializer, attributes) {
  if ((attributes & ~7) !== 0) return 1;
  if (!wasmerNapiIsObject(object)) return 2;
  if (!wasmerNapiIsArray(names)) return 8;
  if (typeof initializer !== 'function') return 5;
  let typedArray = false;
  try { wasmerNapiLazyTypedArrayLength(object); typedArray = true; } catch {}
  // Snapshot and validate every name before installing the first accessor.
  const count = names.length >>> 0, keys = {__proto__: null};
  for (let i = 0; i < count; ++i) {
    const key = names[i];
    if (typeof key !== 'symbol') {
      if (typeof key !== 'string') return 4;
      const number = wasmerNapiLazyNumber(key);
      const canonical = wasmerNapiLazyString(number) === key;
      if ((canonical && number >= 0 && number < 4294967295 && number % 1 === 0) ||
          (typedArray && (key === '-0' || canonical))) return 4;
    }
    keys[i] = key;
  }
  for (let i = 0; i < count; ++i) {
    const definition = {
      __proto__: null, holder: object, key: keys[i], initializer,
      writable: (attributes & 1) !== 0, initialized: false, value: undefined,
    };
    wasmerNapiLazyAccessors(definition);
    if (!wasmerNapiLazyDefine(object, definition.key, {
      __proto__: null, get: definition.getter, set: definition.setter,
      enumerable: (attributes & 2) !== 0, configurable: (attributes & 4) !== 0,
    })) return 9;
    wasmerNapiLazyAddHolder(wasmerNapiLazyHolders, object);
  }
  return 0;
}
export function wasmer_napi_is_lazy_data_property(object, key) {
  // In particular, inspecting an untracked Proxy runs none of its traps.
  if (!wasmerNapiLazyHasHolder(wasmerNapiLazyHolders, object)) return false;
  const definition = wasmerNapiLazyDefinition(object, key, wasmerNapiLazyDescriptor(object, key));
  return definition !== undefined && !definition.initialized;
}
export function wasmer_napi_property_writable(object, key, descriptor) {
  return wasmerNapiLazyDefinition(object, key, descriptor)?.writable ??
    wasmerNapiLazyDescriptor(descriptor, 'writable')?.value;
}
export function wasmer_napi_set_prototype(value, prototype) {
  if (!wasmerNapiIsObject(value) || (prototype !== null && !wasmerNapiIsObject(prototype))) {
    return true;
  }
  try {
    return wasmerNapiSetPrototypeOf(value, prototype);
  } catch {
    return false;
  }
}
export function wasmer_napi_object_freeze(value) {
  wasmerNapiFreeze(value);
}
export function wasmer_napi_object_seal(value) {
  wasmerNapiSeal(value);
}
export function wasmer_napi_own_keys(value) {
  return wasmerNapiKeys(value);
}
// A type test that never throws: Array.isArray throws on a revoked Proxy.
// V8's IsArray, which Node uses, is false for every Proxy. JavaScript can't
// detect one, so here a live Proxy of an array still counts as an array.
export function wasmer_napi_is_array(value) {
  try {
    return wasmerNapiIsArray(value);
  } catch {
    return false;
  }
}
// An array's length, or -1 for anything else. For a Proxy of an array (no
// array in Node, see above) this runs its get trap, which can throw.
export function wasmer_napi_array_length(value) {
  return wasmer_napi_is_array(value) ? value.length >>> 0 : -1;
}
export function wasmer_napi_new(ctor, args) {
  return wasmerNapiConstruct(ctor, args);
}
export function wasmer_napi_symbol(description) {
  return Symbol(description);
}
export function wasmer_napi_string(value) {
  return String(value);
}
export function wasmer_napi_coerce_to_string(value) {
  // Node-API uses ToString, which rejects Symbols.
  return `${value}`;
}
export function wasmer_napi_number(value) {
  return Number(value);
}
export function wasmer_napi_console_error(message) {
  console.error(message);
}
// Native Worker realm: an embedder that dedicates a fresh classic Worker to one
// environment can run its guest code in the Worker's own global instead of the
// isolated compatibility scopes below, so author scripts see real globals and
// keep their original source and stack positions. The embedder opts in by
// defining globalThis.__wasmerNapiNativeRealm before this module loads; the
// module captures it and deletes the global, so author code can't reach it.
// No untrusted code may run in that global before then. The bridge has:
//   evaluate(source, filename, lineOffset, columnOffset): runs a classic script
//     (unofficial_napi_run_script); its return value is the result.
//   binding(source): runs source text in the global scope and returns its
//     completion value (napi_run_script).
//   enterCallback() / leaveCallback(): bracket all guest code the environment
//     runs: JavaScript calls into guest functions, deferred callbacks and
//     finalizers. They must not throw; around deferred callbacks and
//     finalizers, a throw is logged and the guest code still runs.
//   invokeCallback(dispatch, receiver, args, newTarget) (optional): makes a
//     JavaScript call into a guest function, inside that bracket, by calling
//     dispatch(receiver, args, newTarget) and returning its result. The
//     embedder may change the receiver, the arguments or the result, for
//     example to map a virtualized global to the real one. Without it,
//     dispatch is called directly.
//   release() (optional): the environment was released.
//   checkpoint(allowHostTasks, hasRunnableWork) (optional): runs an event loop
//     turn; returns a Promise. Without it, the default checkpoint runs. A
//     failure is logged, and the guest sees a failure status.
//   createRealm() (optional): makes another realm in this Worker for
//     unofficial_napi_create_realm (an embedder's document frame, say). It
//     returns {global, evaluate(source, filename, lineOffset, columnOffset),
//     binding(source), compileFunction(params, source, contextExtensions)}:
//     its global object, its classic script run (whose completion value is
//     the result), its napi_run_script and its compile-function. The realm
//     shares this Worker's intrinsics; keeping its globals apart, and
//     releasing it, are the embedder's. Without the hook no other realm is
//     made.
// It is never enabled implicitly, and the realm serves one environment only.
const wasmerNapiNativeRealm = (() => {
  const bridge = globalThis.__wasmerNapiNativeRealm;
  if (bridge == null) return undefined;
  try { delete globalThis.__wasmerNapiNativeRealm; } catch {}
  // Author code must not reach the bridge: refuse one that can't be removed.
  if ('__wasmerNapiNativeRealm' in globalThis) {
    throw new TypeError('The native Worker realm bridge must be a configurable global property');
  }
  for (const name of ['evaluate', 'binding', 'enterCallback', 'leaveCallback']) {
    if (typeof bridge[name] !== 'function') {
      throw new TypeError(`Invalid native Worker realm bridge: ${name}`);
    }
  }
  return {
    global: globalThis,
    Function,
    evaluate: bridge.evaluate.bind(bridge),
    binding: bridge.binding.bind(bridge),
    enterCallback: bridge.enterCallback.bind(bridge),
    leaveCallback: bridge.leaveCallback.bind(bridge),
    invokeCallback: typeof bridge.invokeCallback === 'function' ? bridge.invokeCallback.bind(bridge) : undefined,
    release: typeof bridge.release === 'function' ? bridge.release.bind(bridge) : undefined,
    checkpoint: typeof bridge.checkpoint === 'function' ? bridge.checkpoint.bind(bridge) : undefined,
    createRealm: typeof bridge.createRealm === 'function' ? bridge.createRealm.bind(bridge) : undefined,
  };
})();
// The embedder's realms (createRealm), by their global.
const wasmerNapiNativeFrames = new WeakMap();
const wasmerNapiForgetFrame = Function.call.bind(WeakMap.prototype.delete);
export function wasmer_napi_is_native_frame(context) {
  return context.nativeFrame !== undefined;
}
export function wasmer_napi_discard_realm(registry, key, context) {
  if (!wasmerNapiForgetFrame(registry, key)) return;
  wasmerNapiForgetFrame(wasmerNapiNativeFrames, context.scope);
  try {
    context.nativeFrame.dispose?.();
  } catch (error) {
    console.error('Native Worker realm frame release failed', error);
  }
}
export function wasmer_napi_native_realm_makes_realms() {
  return wasmerNapiNativeRealm?.createRealm !== undefined;
}
// Never recycle this realm after environment release: unmodified global
// lexical declarations and intrinsic mutations belong to its first document.
let wasmerNapiNativeRealmClaimed = false;
export function wasmer_napi_can_create_global_context() {
  return wasmerNapiNativeRealm === undefined || !wasmerNapiNativeRealmClaimed;
}
export function wasmer_napi_has_native_realm() {
  return wasmerNapiNativeRealm !== undefined;
}
const wasmerNapiBuffers = new WeakSet();
const wasmerNapiHostSetTimeout = globalThis.setTimeout.bind(globalThis);
const wasmerNapiHostQueueMicrotask = globalThis.queueMicrotask.bind(globalThis);
const wasmerNapiHostPromise = globalThis.Promise;
const wasmerNapiHostPromiseThen = globalThis.Promise.prototype.then;
let wasmerNapiPendingProviderWork = 0;
let wasmerNapiSettledProviderWork = false;
function wasmerNapiTrackHostPromise(value) {
  wasmerNapiPendingProviderWork += 1;
  const promise = wasmerNapiHostPromise.resolve(value);
  return wasmerNapiHostPromiseThen.call(
    promise,
    (result) => {
      wasmerNapiPendingProviderWork -= 1;
      wasmerNapiSettledProviderWork = true;
      return result;
    },
    (error) => {
      wasmerNapiPendingProviderWork -= 1;
      wasmerNapiSettledProviderWork = true;
      throw error;
    },
  );
}
export function wasmer_napi_has_pending_provider_work() {
  if (wasmerNapiPendingProviderWork !== 0) return true;
  if (!wasmerNapiSettledProviderWork) return false;
  wasmerNapiSettledProviderWork = false;
  return true;
}
const wasmerNapiYieldChannel = typeof globalThis.MessageChannel === 'function'
  ? new globalThis.MessageChannel()
  : undefined;
const wasmerNapiYieldResolvers = [];
const wasmerNapiMaxConsecutiveFastYields = 32;
let wasmerNapiConsecutiveFastYields = 0;
if (wasmerNapiYieldChannel !== undefined) {
  wasmerNapiYieldChannel.port1.onmessage = () => {
    const resolve = wasmerNapiYieldResolvers.shift();
    if (resolve !== undefined) resolve();
    if (wasmerNapiYieldResolvers.length === 0 &&
        typeof wasmerNapiYieldChannel.port1.unref === 'function') {
      wasmerNapiYieldChannel.port1.unref();
      wasmerNapiYieldChannel.port2.unref();
    }
  };
  if (typeof wasmerNapiYieldChannel.port1.start === 'function') {
    wasmerNapiYieldChannel.port1.start();
  }
  if (typeof wasmerNapiYieldChannel.port1.unref === 'function') {
    wasmerNapiYieldChannel.port1.unref();
    wasmerNapiYieldChannel.port2.unref();
  }
}
const wasmerNapiPromiseDetails = new WeakMap();
export function wasmer_napi_event_loop_checkpoint(allowHostTasks, hasRunnableWork) {
  if (wasmerNapiNativeRealm?.checkpoint !== undefined) {
    // Always settle as a Promise, so a throw reaches the guest as a status.
    // The guest sees only that status, so the error is logged.
    let checkpoint;
    try {
      checkpoint = wasmerNapiHostPromise.resolve(
        wasmerNapiNativeRealm.checkpoint(allowHostTasks, hasRunnableWork));
    } catch (error) {
      checkpoint = wasmerNapiHostPromise.reject(error);
    }
    return wasmerNapiHostPromiseThen.call(checkpoint, undefined, (error) => {
      console.error('Native Worker realm checkpoint failed', error);
      throw error;
    });
  }
  // A Node microtask checkpoint must not admit timers, I/O, or messages. JSPI
  // still needs one suspension so the host engine can drain its Promise queue.
  if (!allowHostTasks) {
    return new wasmerNapiHostPromise((resolve) => {
      wasmerNapiHostQueueMicrotask(resolve);
    });
  }
  // Runnable libuv work only needs a host task boundary; MessageChannel
  // provides one without imposing a timer delay on every turn. Bound each
  // burst so a continuously-ready or stale native handle cannot monopolize
  // the host task queue; the timer turn is the scheduler fairness boundary.
  // Idle loops always use the timer path. Both primitives are captured from
  // the host realm and cannot be replaced by Node's guest global.
  const canYieldFast = hasRunnableWork &&
    wasmerNapiYieldChannel !== undefined &&
    wasmerNapiConsecutiveFastYields < wasmerNapiMaxConsecutiveFastYields;
  if (canYieldFast) {
    wasmerNapiConsecutiveFastYields += 1;
    return new wasmerNapiHostPromise((resolve) => {
      if (wasmerNapiYieldResolvers.length === 0 &&
          typeof wasmerNapiYieldChannel.port1.ref === 'function') {
        wasmerNapiYieldChannel.port1.ref();
        wasmerNapiYieldChannel.port2.ref();
      }
      wasmerNapiYieldResolvers.push(resolve);
      wasmerNapiYieldChannel.port2.postMessage(0);
    });
  }
  wasmerNapiConsecutiveFastYields = 0;
  return new wasmerNapiHostPromise((resolve) => wasmerNapiHostSetTimeout(resolve, 1));
}
export function wasmer_napi_enqueue_microtask(callback) {
  wasmerNapiHostQueueMicrotask(callback);
}
// unofficial_napi_set_promise_reject_callback. V8 calls the callback itself;
// here the host tells its embedder: a browser fires unhandledrejection and
// rejectionhandled at the global, after the microtask checkpoint in which the
// promise was rejected, and Node emits process events. Either way the
// callback is called as V8 calls it, callback(event, promise, value): event 0
// with the reason when a rejected promise has no handler, 1 with undefined
// when a handler is added later. Its exceptions are reported, not thrown.
// In a browser, only events the host fires count, not ones a script
// dispatches; Node's process events can be emitted by any script. Event
// properties are read with getters captured here. Once the callback
// took a rejection, it is the guest's to report: the browser's own report is
// cancelled, as Node's is by the listener. Returns a function that removes
// the listeners, or null on a host that fires neither.
const wasmerNapiHostGlobal = globalThis;
const wasmerNapiHostProcess = globalThis.process;
const wasmerNapiHostProcessOn = wasmerNapiHostProcess?.on;
const wasmerNapiHostProcessOff = wasmerNapiHostProcess?.off;
const wasmerNapiAddEventListener = globalThis.EventTarget?.prototype.addEventListener;
const wasmerNapiRemoveEventListener = globalThis.EventTarget?.prototype.removeEventListener;
const wasmerNapiEventPreventDefault = globalThis.Event?.prototype.preventDefault;
const wasmerNapiRejectionEventGetter = key => {
  const get = globalThis.PromiseRejectionEvent &&
    Object.getOwnPropertyDescriptor(globalThis.PromiseRejectionEvent.prototype, key)?.get;
  return get && Function.call.bind(get);
};
const wasmerNapiRejectionEventPromise = wasmerNapiRejectionEventGetter('promise');
const wasmerNapiRejectionEventReason = wasmerNapiRejectionEventGetter('reason');
const wasmerNapiHostRejectionEvents = typeof wasmerNapiAddEventListener === 'function' &&
  typeof wasmerNapiRemoveEventListener === 'function' &&
  typeof wasmerNapiEventPreventDefault === 'function' && !!wasmerNapiRejectionEventPromise &&
  !!wasmerNapiRejectionEventReason && 'onunhandledrejection' in globalThis;
export function wasmer_napi_listen_promise_rejections(callback) {
  const call = (event, promise, value) => {
    try {
      wasmerNapiApply(callback, undefined, [event, promise, value]);
      return true;
    } catch (error) {
      let text = '<exception>';
      try { text = `${error}`; } catch {}
      wasmer_napi_console_error(`Exception in PromiseRejectCallback:\n${text}`);
      return false;
    }
  };
  if (wasmerNapiHostRejectionEvents) {
    const unhandled = event => {
      if (!event.isTrusted) return;
      const promise = wasmerNapiRejectionEventPromise(event);
      if (call(0, promise, wasmerNapiRejectionEventReason(event))) {
        wasmerNapiApply(wasmerNapiEventPreventDefault, event, []);
      }
    };
    const handled = event => {
      if (event.isTrusted) call(1, wasmerNapiRejectionEventPromise(event), undefined);
    };
    // Capturing, so they run before any listener a script adds.
    wasmerNapiApply(wasmerNapiAddEventListener, wasmerNapiHostGlobal,
      ['unhandledrejection', unhandled, true]);
    wasmerNapiApply(wasmerNapiAddEventListener, wasmerNapiHostGlobal,
      ['rejectionhandled', handled, true]);
    return () => {
      wasmerNapiApply(wasmerNapiRemoveEventListener, wasmerNapiHostGlobal,
        ['unhandledrejection', unhandled, true]);
      wasmerNapiApply(wasmerNapiRemoveEventListener, wasmerNapiHostGlobal,
        ['rejectionhandled', handled, true]);
    };
  }
  if (typeof wasmerNapiHostProcessOn === 'function' && typeof wasmerNapiHostProcessOff === 'function') {
    const unhandled = (reason, promise) => { call(0, promise, reason); };
    const handled = promise => { call(1, promise, undefined); };
    wasmerNapiApply(wasmerNapiHostProcessOn, wasmerNapiHostProcess, ['unhandledRejection', unhandled]);
    wasmerNapiApply(wasmerNapiHostProcessOn, wasmerNapiHostProcess, ['rejectionHandled', handled]);
    return () => {
      wasmerNapiApply(wasmerNapiHostProcessOff, wasmerNapiHostProcess, ['unhandledRejection', unhandled]);
      wasmerNapiApply(wasmerNapiHostProcessOff, wasmerNapiHostProcess, ['rejectionHandled', handled]);
    };
  }
  return null;
}
export function wasmer_napi_get_promise_details(promise) {
  let details = wasmerNapiPromiseDetails.get(promise);
  if (details === undefined) {
    details = { state: 0, result: undefined, hasResult: false };
    wasmerNapiPromiseDetails.set(promise, details);
    wasmerNapiHostPromiseThen.call(
      promise,
      (value) => {
        details.state = 1;
        details.result = value;
        details.hasResult = true;
      },
      (error) => {
        details.state = 2;
        details.result = error;
        details.hasResult = true;
      },
    );
  }
  return [details.state, details.result, details.hasResult];
}
const wasmerNapiHostStructuredClone =
  typeof globalThis.structuredClone === 'function'
    ? globalThis.structuredClone.bind(globalThis)
    : undefined;
const wasmerNapiHostCapiShare = globalThis.__wasmerCapiShare?.bind(globalThis);
const wasmerNapiHostCapiObtain = globalThis.__wasmerCapiObtain?.bind(globalThis);
const wasmerNapiHostCapiWait = globalThis.__wasmerCapiWait?.bind(globalThis);
const wasmerNapiHostCapiDelete = globalThis.__wasmerCapiDelete?.bind(globalThis);
const wasmerNapiHostCapiMessageScope = globalThis.__wasmerCapiMessageScope?.bind(globalThis);
const wasmerNapiMessageRegistryId = 0x4e415049;
// wasm-bindgen-futures and Wasmer's JSPI glue schedule the suspended guest
// through these host-realm primitives. Edge installs Node-compatible globals
// with the same names in its own scope; mirroring those values onto the worker
// global would make the host executor recursively enter the suspended guest.
const wasmerNapiHostSchedulingGlobals = new Set([
  'Atomics',
  'Promise',
  'SharedArrayBuffer',
  'WebAssembly',
  'queueMicrotask',
  'setTimeout',
]);
// Web global operations are specified with a realm receiver. Copying one onto
// Edge's virtual global and invoking it there would otherwise throw "Illegal
// invocation" in browsers. Constructors and ECMAScript intrinsics remain
// unbound so their prototypes and identity semantics stay intact.
const wasmerNapiHostGlobalBindings = new Map();
for (const key of [
  'addEventListener',
  'close',
  'dispatchEvent',
  'postMessage',
  'queueMicrotask',
  'removeEventListener',
  'setTimeout',
  'structuredClone',
]) {
  const value = globalThis[key];
  if (typeof value === 'function') {
    wasmerNapiHostGlobalBindings.set(key, {
      raw: value,
      bound: value.bind(globalThis),
    });
  }
}
// Cache by capture function: the embedding SDK may install a stack shim later.
// A reusable native accessor avoids capturing a second stack on modern V8.
const wasmerNapiStackSupportCache = new WeakMap();
function wasmerNapiGetStackSupport() {
  const rootError = globalThis.Error;
  const captureStackTrace = rootError.captureStackTrace;
  if (typeof captureStackTrace !== 'function') return undefined;
  if (wasmerNapiStackSupportCache.has(captureStackTrace)) {
    return wasmerNapiStackSupportCache.get(captureStackTrace);
  }
  const saved = Object.getOwnPropertyDescriptor(rootError,'prepareStackTrace');
  const marker = {};
  let support;
  try {
    Object.defineProperty(rootError,'prepareStackTrace',{
      value:()=>marker,writable:true,configurable:true,
    });
    const holder = {};
    captureStackTrace(holder);
    const {get} = Object.getOwnPropertyDescriptor(holder,'stack');
    if (holder.stack === marker) {
      // Shim accessors can close over their target instead of using `this`.
      rootError.prepareStackTrace = error => error;
      const error = new rootError();
      let nativeGet;
      try { if (get && Reflect.apply(get,error,[]) === error) nativeGet = get; } catch {}
      support = {get:nativeGet, captureStackTrace};
    }
  } finally {
    if (saved) Object.defineProperty(rootError,'prepareStackTrace',saved);
    else delete rootError.prepareStackTrace;
  }
  wasmerNapiStackSupportCache.set(captureStackTrace,support);
  return support;
}
// Give each N-API virtual context its own mutable Error constructors.
// Native instances/prototypes still come from the host; this is focused on
// bootstrap ownership and is not a replacement for a separate JS realm.
function wasmerNapiInstallErrorConstructors(context) {
  const rootError = globalThis.Error;
  const wasmerNapiStackSupport = wasmerNapiGetStackSupport();
  let localError;
  const stackKeys = ['prepareStackTrace', 'stackTraceLimit'];
  const withStackSettings = (callback, error, keys = stackKeys) => {
    const saved = keys.map(key => Object.getOwnPropertyDescriptor(rootError,key));
    try {
      for (const key of keys) {
        let value = localError[key];
        if (key === 'prepareStackTrace' && typeof value === 'function' && error) {
          const format = value;
          value = (_holder, frames) => Reflect.apply(format,localError,[error,frames]);
        }
        Object.defineProperty(rootError,key,{value,writable:true,configurable:true});
      }
      return callback();
    } finally {
      for (const [index,key] of keys.entries()) {
        if (saved[index]) Object.defineProperty(rootError,key,saved[index]);
        else delete rootError[key];
      }
    }
  };
  const installStack = (target, constructorOpt) => {
    const nativeGet = wasmerNapiStackSupport.get;
    const holder = nativeGet ? target : {name:target.name,message:target.message};
    if (!nativeGet || constructorOpt) {
      withStackSettings(() => wasmerNapiStackSupport.captureStackTrace(holder,constructorOpt));
    }
    Object.defineProperty(target,'stack',{
      configurable:true,
      get() {
        if (!nativeGet) {
          holder.name = target.name;
          holder.message = target.message;
        }
        const value = withStackSettings(
          () => nativeGet ? Reflect.apply(nativeGet,target,[]) : holder.stack,
          nativeGet ? undefined : target,
        );
        Object.defineProperty(target,'stack',{value,writable:true,configurable:true});
        return value;
      },
      set(value) {
        Object.defineProperty(target,'stack',{value,writable:true,configurable:true});
      },
    });
  };
  for (const name of [
    'Error', 'EvalError', 'RangeError', 'ReferenceError', 'SyntaxError',
    'TypeError', 'URIError', 'AggregateError',
  ]) {
    const NativeError = globalThis[name];
    if (typeof NativeError !== 'function') continue;
    const LocalError = function (...args) {
      const construct = () => Reflect.construct(NativeError, args, new.target ?? LocalError);
      const value = wasmerNapiStackSupport?.get
        ? withStackSettings(construct,undefined,['stackTraceLimit']) : construct();
      if (wasmerNapiStackSupport) {
        installStack(value,wasmerNapiStackSupport.get ? undefined : LocalError);
      }
      return value;
    };
    Object.defineProperty(LocalError, 'name', { value: name, configurable: true });
    Object.defineProperty(LocalError, 'length', {
      value: NativeError.length, configurable: true,
    });
    Object.setPrototypeOf(LocalError, localError ?? NativeError);
    const descriptors = Object.getOwnPropertyDescriptors(NativeError);
    for (const key of ['name', 'length', 'prototype', 'arguments', 'caller']) {
      delete descriptors[key];
    }
    Object.defineProperties(LocalError, descriptors);
    // Edge snapshots own prototype methods into its primordials. Inherited
    // methods alone would omit ErrorPrototypeToString from that snapshot.
    const prototypeDescriptors = Object.getOwnPropertyDescriptors(NativeError.prototype);
    prototypeDescriptors.constructor = {
      value:LocalError,writable:true,configurable:true,
    };
    Object.defineProperty(LocalError, 'prototype', {
      value: Object.create(localError?.prototype ?? NativeError.prototype,prototypeDescriptors),
    });
    Object.defineProperty(LocalError, Symbol.hasInstance, {
      value:function (value) {
        if (this === LocalError) {
          return value !== LocalError.prototype &&
            (Reflect.apply(Function.prototype[Symbol.hasInstance],this,[value]) || value instanceof NativeError);
        }
        return Reflect.apply(Function.prototype[Symbol.hasInstance],this,[value]);
      },configurable:true,
    });
    if (name === 'Error') {
      localError = LocalError;
      // Native N-API errors and local TypeErrors must still satisfy
      // `instanceof Error`, just as they did with the host constructor.
      if (wasmerNapiStackSupport) {
        Object.defineProperty(LocalError,'captureStackTrace',{
          value:function captureStackTrace(target,constructorOpt) {
            installStack(target,constructorOpt ?? captureStackTrace);
          },writable:true,configurable:true,
        });
      }
    }
    context.scopeTarget[name] = LocalError;
  }
}

function wasmerNapiSnapshotGlobal() {
  return Object.getOwnPropertyDescriptors(globalThis);
}
function wasmerNapiSyncGlobalScope(context, snapshot) {
  const target = context.scopeTarget;
  for (const key of Reflect.ownKeys(target)) {
    if (key === 'global' || key === 'globalThis') continue;
    // Host scheduling primitives intentionally stay local to each N-API
    // context. Edge replaces some of them (notably setTimeout and
    // queueMicrotask) with Node-compatible implementations, while the worker
    // global must retain the originals for JSPI and wasm-bindgen scheduling.
    if (wasmerNapiHostSchedulingGlobals.has(key)) continue;
    if (!Object.prototype.hasOwnProperty.call(snapshot, key)) {
      try { delete target[key]; } catch {}
    }
  }
  for (const key of Reflect.ownKeys(snapshot)) {
    if (key === 'global' || key === 'globalThis') continue;
    if (wasmerNapiHostSchedulingGlobals.has(key) &&
        Object.prototype.hasOwnProperty.call(target, key)) {
      continue;
    }
    try {
      const descriptor = snapshot[key];
      const targetDescriptor = {
        configurable: true,
        enumerable: descriptor.enumerable,
      };
      if ('value' in descriptor) {
        targetDescriptor.writable = true;
        const hostBinding = wasmerNapiHostGlobalBindings.get(key);
        targetDescriptor.value = hostBinding !== undefined && descriptor.value === hostBinding.raw
          ? hostBinding.bound
          : descriptor.value;
      } else {
        // Preserve lazy reads, but keep writes in a context-owned binding.
        // Copying Node's global.process setter shares its host-owned cell and
        // lets a guest replace the worker process with a guest-memory root.
        let initialized = false;
        let value;
        targetDescriptor.get = () => {
          if (!initialized) {
            value = Reflect.get(globalThis, key, globalThis);
            initialized = true;
          }
          return value;
        };
        targetDescriptor.set = next => {
          value = next;
          initialized = true;
        };
      }
      Object.defineProperty(target, key, targetDescriptor);
    } catch {}
  }
  Object.defineProperties(target, {
    global: { configurable: true, writable: true, value: context.scope },
    globalThis: { configurable: true, writable: true, value: context.scope },
  });
  return context.scope;
}
// Concise methods have no [[Construct]]. Let the engine supply the name,
// including for Symbol keys. Preserve the caller's arguments even for an
// accessor obtained via getOwnPropertyDescriptor and invoked explicitly.
const wasmerNapiApplyMethod = Reflect.apply;
export function wasmer_napi_property_callback(fn, key, prefix) {
  const method = { [key](...args) { return wasmerNapiApplyMethod(fn, this, args); } }[key];
  if (prefix) {
    wasmerNapiDefineProperty(method, 'name', {
      __proto__: null, value: prefix + method.name, configurable: true,
    });
    if (prefix === 'set ') {
      wasmerNapiDefineProperty(method, 'length', {
        __proto__: null, value: 1, configurable: true,
      });
    }
  }
  return method;
}
const wasmerNapiDefineProperty = Object.defineProperty;
// `realm` is the context of the realm the function belongs to, undefined for
// the env's own. Only the returned function holds it, so a realm whose only
// remaining reference is one of its functions is collected with that function.
export function wasmer_napi_make_callback(context, dispatch, realm, name = '') {
  const callbacks = context.callbacks;
  const index = callbacks.dispatches.push(dispatch) - 1;
  // Capture only the flag: a retained wrapper must not keep its context alive.
  const nativeRealm = context.nativeRealm === true;
  const fn = function (...args) {
    const dispatch = callbacks.dispatches?.[index];
    // new.target lets napi_get_new_target tell construction from a call.
    if (!nativeRealm || dispatch === undefined) return dispatch?.(this, args, new.target, realm);
    // The bridge's invokeCallback calls with three arguments; a function of
    // a realm its embedder made (createRealm) passes that realm on itself.
    const call = realm === undefined
      ? dispatch
      : (self, callArgs, newTarget) => dispatch(self, callArgs, newTarget, realm);
    const invoke = wasmerNapiNativeRealm.invokeCallback;
    wasmerNapiNativeRealm.enterCallback();
    try {
      return invoke === undefined
        ? call(this, args, new.target)
        : invoke(call, this, args, new.target);
    } finally {
      wasmerNapiNativeRealm.leaveCallback();
    }
  };
  wasmerNapiDefineProperty(fn, 'name', {
    __proto__: null, value: name, writable: false, enumerable: false, configurable: true,
  });
  return fn;
}
function wasmerNapiCreateGlobalScope(scopeTarget, fallback = globalThis) {
  const scope = new Proxy(scopeTarget, {
    has(target, key) {
      if (key === 'global' || key === 'globalThis') return true;
      return Reflect.has(target, key) || Reflect.has(fallback, key);
    },
    get(target, key, receiver) {
      if (key === 'global' || key === 'globalThis') return receiver;
      if (Reflect.has(target, key)) {
        const value = Reflect.get(target, key, receiver);
        const hostBinding = wasmerNapiHostGlobalBindings.get(key);
        return hostBinding !== undefined && value === hostBinding.raw
          ? hostBinding.bound
          : value;
      }
      const value = Reflect.get(fallback, key, fallback);
      const hostBinding = wasmerNapiHostGlobalBindings.get(key);
      return hostBinding !== undefined && value === hostBinding.raw
        ? hostBinding.bound
        : value;
    },
    set(target, key, value, receiver) {
      Reflect.set(target, key, value, receiver);
      return true;
    },
    defineProperty(target, key, descriptor) {
      Reflect.defineProperty(target, key, descriptor);
      return true;
    },
    deleteProperty(target, key) {
      Reflect.deleteProperty(target, key);
      return true;
    },
  });
  return scope;
}
export function wasmer_napi_create_global_context() {
  if (wasmerNapiNativeRealm !== undefined) {
    if (wasmerNapiNativeRealmClaimed) throw new Error('Native Worker realm lease already consumed');
    wasmerNapiNativeRealmClaimed = true;
    return {
      nativeRealm: true,
      scopeTarget: wasmerNapiNativeRealm.global,
      scope: wasmerNapiNativeRealm.global,
      callbacks: {dispatches: []},
    };
  }
  const context = {
    scopeTarget: Object.create(null),
    callbacks: {dispatches: []},
  };
  context.scope = wasmerNapiCreateGlobalScope(context.scopeTarget);
  wasmerNapiSyncGlobalScope(context, wasmerNapiSnapshotGlobal());
  wasmerNapiInstallErrorConstructors(context);
  return context;
}
export function wasmer_napi_global_context_scope(context) {
  return context.scope;
}
export function wasmer_napi_release_global_context(context) {
  // Retained JS wrappers must stop calling Rust before its closures are dropped.
  context.callbacks.dispatches = undefined;
  if (context.nativeRealm) {
    // The environment is gone either way; a failing notification must not
    // interrupt its release.
    try {
      wasmerNapiNativeRealm.release?.();
    } catch (error) {
      console.error('Native Worker realm release failed', error);
    }
  }
}
// Guest code that a drain runs (deferred callbacks, finalizers) is bracketed
// like a JavaScript call into a guest function. The drain has already taken
// the callback or finalizer off its queue, so a throwing hook is logged
// rather than allowed to skip it.
export function wasmer_napi_native_realm_enter() {
  try {
    wasmerNapiNativeRealm?.enterCallback();
  } catch (error) {
    console.error('Native Worker realm enterCallback failed', error);
  }
}
export function wasmer_napi_native_realm_leave() {
  try {
    wasmerNapiNativeRealm?.leaveCallback();
  } catch (error) {
    console.error('Native Worker realm leaveCallback failed', error);
  }
}
// A realm the embedder made (createRealm) in a native Worker realm.
function wasmerNapiNativeFrame(scope) {
  const isObject = (typeof scope === 'object' && scope !== null) || typeof scope === 'function';
  return isObject ? wasmerNapiLazyGet(wasmerNapiNativeFrames, scope) : undefined;
}
function wasmerNapiRequireNativeRoot(sandbox) {
  if (sandbox != null && sandbox !== wasmerNapiNativeRealm.global) {
    throw new TypeError('Secondary contexts are unsupported in a native Worker realm');
  }
}
// Runs a classic script in `context` (unofficial_napi_run_script). The native
// Worker realm keeps the script's filename and offsets.
export function wasmer_napi_context_run_script(context, source, filename, lineOffset, columnOffset) {
  if (context.nativeFrame !== undefined) {
    return context.nativeFrame.evaluate(source, filename, lineOffset, columnOffset);
  }
  if (context.nativeRealm) {
    return wasmerNapiNativeRealm.evaluate(source, filename, lineOffset, columnOffset);
  }
  return wasmer_napi_context_eval(context, source);
}
// Realms made with create_realm, by their global and, for a sandbox realm,
// by the sandbox. Each env has its own registry, so realms never cross envs.
// It is weak: a realm is collected with its global and everything made in it.
export function wasmer_napi_create_realm_registry() {
  return new WeakMap();
}
// Makes a realm with a fresh global, or one whose global property access goes
// to `sandbox` first, as with vm.createContext(sandbox), and returns its key:
// the sandbox, or the realm's global. A key keeps the first realm made for it.
export function wasmer_napi_create_realm_context(registry, sandbox) {
  // A native Worker realm makes other realms only through its embedder, and
  // never over a sandbox.
  if (wasmerNapiNativeRealm !== undefined) {
    if (wasmerNapiNativeRealm.createRealm === undefined || sandbox != null) {
      throw new TypeError(
        'Secondary contexts are unsupported in a native Worker realm; start a fresh Worker');
    }
    const frame = wasmerNapiNativeRealm.createRealm();
    const global = frame?.global;
    if ((typeof global !== 'object' || global === null) && typeof global !== 'function') {
      throw new TypeError('The native Worker realm made a realm without a global');
    }
    if (global === wasmerNapiNativeRealm.global) {
      throw new TypeError('The native Worker realm made a realm with its own global');
    }
    for (const name of ['evaluate', 'binding', 'compileFunction']) {
      if (typeof frame[name] !== 'function') {
        throw new TypeError(`Invalid native Worker realm frame: ${name}`);
      }
    }
    // A global already registered keeps its realm.
    if (registry.has(global)) return global;
    registry.set(global, {
      nativeFrame: frame,
      scopeTarget: global,
      scope: global,
      callbacks: {dispatches: []},
    });
    wasmerNapiLazySet(wasmerNapiNativeFrames, global, frame);
    return global;
  }
  const base = wasmer_napi_create_global_context();
  let context = base;
  let key = base.scope;
  if (sandbox != null) {
    context = {
      scopeTarget: base.scopeTarget,
      callbacks: base.callbacks,
      scope: wasmerNapiCreateGlobalScope(sandbox, base.scope),
      sandbox,
    };
    key = sandbox;
  }
  for (const value of [key, context.scope]) {
    if (!registry.has(value)) registry.set(value, context);
  }
  return key;
}
// The realm context whose global or sandbox is `value`, or undefined.
export function wasmer_napi_realm_context(registry, value) {
  const isObject = (typeof value === 'object' && value !== null) ||
    typeof value === 'function';
  return isObject ? registry.get(value) : undefined;
}
// The global napi_get_global returns in `context`'s realm: the realm's key
// (its sandbox, when it has one, else its global).
export function wasmer_napi_realm_global(context) {
  return context.sandbox ?? context.scope;
}
// Evaluates `source` in `context`. The context's scope exposes builtins as
// bare identifiers and keeps its own defaults, so writes to process and Error
// hooks cannot reach the worker global; a sandbox realm resolves identifiers
// on its sandbox first.
export function wasmer_napi_context_eval(context, source) {
  if (context.nativeFrame !== undefined) return context.nativeFrame.binding(source);
  if (context.nativeRealm) return wasmerNapiNativeRealm.binding(source);
  const scope = context.scope;
  return Function('scope', 'source',
    'with (scope) { return eval(source); }').call(scope, scope, source);
}
function wasmerNapiLowerDynamicImports(params, source, filename) {
  const names = Array.from(params, String);
  const prefix = `(function(${names.join(',')}) {\n`;
  const program = wasmerNapiParse(`${prefix}${source}\n})`, {
    ecmaVersion: 'latest',
    sourceType: 'script',
  });
  const imports = [];
  const pending = [program];
  while (pending.length !== 0) {
    const node = pending.pop();
    if (node == null || typeof node !== 'object') continue;
    if (node.type === 'ImportExpression') imports.push(node);
    for (const key of Object.keys(node)) {
      if (key === 'start' || key === 'end') continue;
      const child = node[key];
      if (Array.isArray(child)) pending.push(...child);
      else if (child != null && typeof child === 'object') pending.push(child);
    }
  }
  if (imports.length === 0) return source;

  const sourceSlice = (node) => {
    const start = node.start - prefix.length;
    const end = node.end - prefix.length;
    if (start < 0 || end < start || end > source.length) {
      throw new SyntaxError('dynamic import lies outside compiled function source');
    }
    return source.slice(start, end);
  };
  const referrer = JSON.stringify(String(filename ?? ''));
  const replacements = imports.map((node) => {
    const start = node.start - prefix.length;
    const end = node.end - prefix.length;
    const specifier = sourceSlice(node.source);
    const options = node.options == null ? '' : `, ${sourceSlice(node.options)}`;
    return {
      start,
      end,
      text: `__wasmerNapiTrackHostPromise(globalThis.process.__napi_dynamic_import(${specifier}, ${referrer}${options}))`,
    };
  }).sort((left, right) => right.start - left.start);

  for (const replacement of replacements) {
    source = source.slice(0, replacement.start) +
      replacement.text + source.slice(replacement.end);
  }
  return source;
}
export function wasmer_napi_compile_function(scope, contextExtensions, params, source, filename) {
  const frame = wasmerNapiNativeFrame(scope);
  if (frame !== undefined) {
    if (source.startsWith('#!')) source = '//' + source.slice(2);
    return frame.compileFunction(Array.from(params, String), source, Array.from(contextExtensions ?? []));
  }
  if (wasmerNapiNativeRealm !== undefined) {
    wasmerNapiRequireNativeRoot(scope);
    // As below, a CommonJS entry may start with a hashbang. Dynamic import()
    // is left to the Worker's own module loader.
    if (source.startsWith('#!')) source = '//' + source.slice(2);
    const names = Array.from(params, String);
    // Compiled on its own first, so a bad body or parameter list raises the
    // SyntaxError the plain Function constructor raises, and a body can't
    // close the wrapper below early.
    const plain = wasmerNapiNativeRealm.Function(...names, source);
    const extensions = Array.from(contextExtensions ?? []);
    for (const extension of extensions) {
      if (extension === null || (typeof extension !== 'object' && typeof extension !== 'function')) {
        throw new TypeError('Expected an object for a context extension');
      }
    }
    if (extensions.length === 0) return plain;
    // As V8's CompileFunction: each extension is an object environment around
    // the function, the last one innermost, inside the Worker's global (an
    // HTML event handler's document, form and element). One function per
    // extension takes it as its own `arguments[0]`, read before its `with`,
    // so the wrapper names nothing an extension or the body could reach. The
    // body starts two lines below where the plain constructor puts it.
    // For two extensions: with (arguments[0]) return function () {
    //   with (arguments[0]) return function(event\n) {\nbody\n}; };
    const nesting = extensions.length - 1;
    let compiled = wasmerNapiNativeRealm.Function(
      'with (arguments[0]) return function () { '.repeat(nesting) +
      `with (arguments[0]) return function(${names.join(',')}\n) {\n${source}\n};` +
      ' };'.repeat(nesting));
    for (const extension of extensions) compiled = compiled(extension);
    return compiled;
  }
  // V8's compile-function path accepts a hashbang for CommonJS entry files,
  // while the JavaScript Function constructor does not. Preserve byte and
  // line offsets by replacing only the hashbang marker with a line comment.
  if (source.startsWith('#!')) source = '//' + source.slice(2);
  source = wasmerNapiLowerDynamicImports(params, source, filename);
  const names = Array.from(params, String);
  const scopes = [scope, ...Array.from(contextExtensions ?? [])];
  const prefix = scopes.map((_, index) => `with (scopes[${index}]) {`).join('');
  const suffix = '}'.repeat(scopes.length);
  return Function('scopes', '__wasmerNapiTrackHostPromise',
    `${prefix} return function(${names.join(',')}) {\n${source}\n}; ${suffix}`)(
      scopes, wasmerNapiTrackHostPromise);
}
function wasmerNapiCollectBindingNames(pattern, names) {
  if (pattern == null) return;
  if (pattern.type === 'Identifier') {
    names.push(pattern.name);
  } else if (pattern.type === 'ObjectPattern') {
    for (const property of pattern.properties) {
      wasmerNapiCollectBindingNames(property.type === 'RestElement' ? property.argument : property.value, names);
    }
  } else if (pattern.type === 'ArrayPattern') {
    for (const element of pattern.elements) wasmerNapiCollectBindingNames(element, names);
  } else if (pattern.type === 'AssignmentPattern') {
    wasmerNapiCollectBindingNames(pattern.left, names);
  } else if (pattern.type === 'RestElement') {
    wasmerNapiCollectBindingNames(pattern.argument, names);
  }
}
export function wasmer_napi_validate_script(source, filename) {
  wasmerNapiParse(source, {
    ecmaVersion: 'latest',
    sourceType: 'script',
    allowHashBang: true,
    locations: true,
    sourceFile: filename,
  });
}
export function wasmer_napi_compile_module(scope, source, filename) {
  if (wasmerNapiNativeRealm !== undefined) {
    throw new TypeError('Source text modules are unsupported in a native Worker realm');
  }
  // Module bodies execute through Function below, which rejects hashbangs.
  // Keep offsets intact for Acorn's replacements and diagnostics.
  if (source.startsWith('#!')) source = '//' + source.slice(2);
  const program = wasmerNapiParse(source, {
    ecmaVersion: 'latest',
    sourceType: 'module',
  });
  const requests = [];
  const exportNames = [];
  const replacements = [];
  const syntaxReplacements = [];
  let hasTopLevelAwait = false;
  const addExport = (name) => {
    name = String(name);
    if (!exportNames.includes(name)) exportNames.push(name);
  };
  const requestIndex = (node) => {
    const specifier = String(node.source.value);
    const index = requests.length;
    // Acorn surfaces `with { ... }` import attributes on import/export
    // declarations; Node's ESM loader rejects JSON modules without them.
    const attributes = Object.create(null);
    for (const attribute of node.attributes ?? []) {
      const key = attribute.key.type === 'Identifier'
        ? attribute.key.name : String(attribute.key.value);
      attributes[key] = String(attribute.value.value);
    }
    requests.push({ specifier, phase: 2, attributes });
    return index;
  };
  const text = (node) => source.slice(node.start, node.end);
  const exportedName = (node) => node.type === 'Identifier' ? node.name : String(node.value);

  for (const node of program.body) {
    if (node.type === 'ImportDeclaration') {
      const index = requestIndex(node);
      const statements = [];
      for (const specifier of node.specifiers) {
        if (specifier.type === 'ImportDefaultSpecifier') {
          statements.push(`const ${specifier.local.name}=__imports[${index}].default;`);
        } else if (specifier.type === 'ImportNamespaceSpecifier') {
          statements.push(`const ${specifier.local.name}=__imports[${index}];`);
        } else {
          const imported = exportedName(specifier.imported);
          statements.push(`const ${specifier.local.name}=__imports[${index}][${JSON.stringify(imported)}];`);
        }
      }
      replacements.push({ start: node.start, end: node.end, text: statements.join('') });
      continue;
    }
    if (node.type === 'ExportDefaultDeclaration') {
      addExport('default');
      const declaration = node.declaration;
      if ((declaration.type === 'FunctionDeclaration' || declaration.type === 'ClassDeclaration') && declaration.id) {
        replacements.push({
          start: node.start,
          end: node.end,
          render: () => `${lower(declaration)}\n__exports.default=${declaration.id.name};`,
        });
      } else {
        replacements.push({
          start: node.start,
          end: node.end,
          render: () => `__exports.default=(${lower(declaration)});`,
        });
      }
      continue;
    }
    if (node.type === 'ExportNamedDeclaration') {
      if (node.source != null) {
        const index = requestIndex(node);
        const statements = [];
        for (const specifier of node.specifiers) {
          const imported = exportedName(specifier.local);
          const exported = exportedName(specifier.exported);
          addExport(exported);
          statements.push(`__exports[${JSON.stringify(exported)}]=__imports[${index}][${JSON.stringify(imported)}];`);
        }
        replacements.push({ start: node.start, end: node.end, text: statements.join('') });
      } else if (node.declaration != null) {
        const names = [];
        if (node.declaration.type === 'VariableDeclaration') {
          for (const declaration of node.declaration.declarations) {
            wasmerNapiCollectBindingNames(declaration.id, names);
          }
        } else if (node.declaration.id != null) {
          names.push(node.declaration.id.name);
        }
        for (const name of names) addExport(name);
        replacements.push({
          start: node.start,
          end: node.end,
          render: () => `${lower(node.declaration)}\n${names.map((name) => `__exports[${JSON.stringify(name)}]=${name};`).join('')}`,
        });
      } else {
        const statements = [];
        for (const specifier of node.specifiers) {
          const local = exportedName(specifier.local);
          const exported = exportedName(specifier.exported);
          addExport(exported);
          statements.push(`__exports[${JSON.stringify(exported)}]=${local};`);
        }
        replacements.push({ start: node.start, end: node.end, text: statements.join('') });
      }
      continue;
    }
    if (node.type === 'ExportAllDeclaration') {
      const index = requestIndex(node);
      if (node.exported != null) {
        const exported = exportedName(node.exported);
        addExport(exported);
        replacements.push({
          start: node.start,
          end: node.end,
          text: `__exports[${JSON.stringify(exported)}]=__imports[${index}];`,
        });
      } else {
        replacements.push({
          start: node.start,
          end: node.end,
          text: `for(const __key of Object.keys(__imports[${index}]))if(__key!=='default')__exports[__key]=__imports[${index}][__key];`,
        });
      }
    }
  }

  const pending = program.body.map((node) => ({ node, functionDepth: 0 }));
  while (pending.length !== 0) {
    const { node, functionDepth } = pending.pop();
    if (node == null || typeof node !== 'object') continue;
    const isFunction = /Function(?:Declaration|Expression)$/.test(node.type) || node.type === 'ArrowFunctionExpression';
    const childDepth = functionDepth + (isFunction ? 1 : 0);
    if (functionDepth === 0 && (node.type === 'AwaitExpression' ||
        (node.type === 'ForOfStatement' && node.await))) hasTopLevelAwait = true;
    if (node.type === 'ImportExpression') {
      const options = node.options == null ? '' : `, ${text(node.options)}`;
      syntaxReplacements.push({
        start: node.start,
        end: node.end,
        text: `__wasmerNapiTrackHostPromise(globalThis.process.__napi_dynamic_import(${text(node.source)},${JSON.stringify(String(filename ?? ''))}${options}))`,
      });
    } else if (node.type === 'MetaProperty' && node.meta?.name === 'import' && node.property?.name === 'meta') {
      syntaxReplacements.push({ start: node.start, end: node.end, text: '__importMeta' });
    }
    for (const key of Object.keys(node)) {
      if (key === 'start' || key === 'end') continue;
      const child = node[key];
      if (Array.isArray(child)) {
        for (const value of child) pending.push({ node: value, functionDepth: childDepth });
      } else if (child != null && typeof child === 'object') {
        pending.push({ node: child, functionDepth: childDepth });
      }
    }
  }

  function lower(node) {
    let result = text(node);
    const nested = syntaxReplacements
      .filter((replacement) => replacement.start >= node.start && replacement.end <= node.end)
      .sort((left, right) => right.start - left.start);
    for (const replacement of nested) {
      const start = replacement.start - node.start;
      const end = replacement.end - node.start;
      result = result.slice(0, start) + replacement.text + result.slice(end);
    }
    return result;
  }

  for (const replacement of replacements) {
    if (replacement.render !== undefined) replacement.text = replacement.render();
  }

  // Module-declaration replacements already include any syntax lowering in
  // their declaration/expression. Only apply standalone replacements here.
  for (const replacement of syntaxReplacements) {
    const enclosed = replacements.some((moduleReplacement) =>
      replacement.start >= moduleReplacement.start && replacement.end <= moduleReplacement.end);
    if (!enclosed) replacements.push(replacement);
  }
  replacements.sort((left, right) => right.start - left.start);
  let body = source;
  let replacedStart = source.length + 1;
  for (const replacement of replacements) {
    if (replacement.end > replacedStart) continue;
    body = body.slice(0, replacement.start) + replacement.text + body.slice(replacement.end);
    replacedStart = replacement.start;
  }
  const constructorBody = `${hasTopLevelAwait ? 'return async function' : 'return function'}(__imports,__exports,__importMeta){'use strict';\n${body}\n}`;
  const execute = Function('scope', '__wasmerNapiTrackHostPromise',
    `with(scope){${constructorBody}}`)(scope, wasmerNapiTrackHostPromise);
  return { requests, exportNames, hasTopLevelAwait, execute };
}
export function wasmer_napi_create_module_evaluation() {
  let resolvePromise;
  let rejectPromise;
  const promise = new wasmerNapiHostPromise((resolve, reject) => {
    resolvePromise = resolve;
    rejectPromise = reject;
  });
  // Unlike arbitrary host promises, this promise is owned by the provider.
  // Record settlement when it happens, not on the next observer microtask:
  // a require(ESM) during another module's body needs the current status.
  const details = { state: 0, result: undefined, hasResult: false };
  wasmerNapiPromiseDetails.set(promise, details);
  return {
    promise,
    resolve() {
      details.state = 1;
      details.result = undefined;
      details.hasResult = true;
      resolvePromise(undefined);
    },
    reject(error) {
      details.state = 2;
      details.result = error;
      details.hasResult = true;
      rejectPromise(error);
    },
  };
}
export function wasmer_napi_finish_module_evaluation(
  evaluation, dependencies, execute, imports, namespace, importMeta) {
  wasmerNapiHostPromise.all(dependencies)
    .then(() => execute(imports, namespace, importMeta))
    .then(() => evaluation.resolve(undefined), evaluation.reject);
}
export function wasmer_napi_create_module_facade(namespace) {
  const facade = Object.create(null);
  for (const name of Object.keys(namespace)) {
    if (name === '__esModule') continue;
    Object.defineProperty(facade, name, { enumerable: true, get: () => namespace[name] });
  }
  Object.defineProperty(facade, '__esModule', { enumerable: true, value: true });
  Object.defineProperty(facade, Symbol.toStringTag, { value: 'Module' });
  return Object.preventExtensions(facade);
}
export function wasmer_napi_resolve_module_evaluation(evaluation) {
  evaluation.resolve();
}
export function wasmer_napi_reject_module_evaluation(evaluation, error) {
  evaluation.reject(error);
}
// The intrinsic typed-array constructors, taken when this module loads, in
// napi_typedarray_type order. Looking them up on the global at each call
// would let a script that replaced one (or made it a getter) run inside
// napi_create_typedarray and hand back its own object.
const wasmerNapiTypedArrayConstructors = Object.freeze([
  Int8Array, Uint8Array, Uint8ClampedArray, Int16Array, Uint16Array,
  Int32Array, Uint32Array, Float32Array, Float64Array, BigInt64Array,
  BigUint64Array, typeof Float16Array === 'function' ? Float16Array : undefined,
]);
export function wasmer_napi_typed_array(kind, buffer, offset, length) {
  const Ctor = wasmerNapiTypedArrayConstructors[kind];
  if (typeof Ctor !== 'function') throw new TypeError('unsupported typed array kind');
  return new Ctor(buffer, offset, length);
}
// A Uint8Array that owns a copy of `length` bytes at `offset` in `buffer`
// (the guest's memory), made and filled with intrinsics only.
const wasmerNapiTypedArraySet = Object.getPrototypeOf(Uint8Array.prototype).set;
const wasmerNapiApply = Reflect.apply;
export function wasmer_napi_uint8array_copy(buffer, offset, length) {
  const IntrinsicUint8Array = wasmerNapiTypedArrayConstructors[1];
  const copy = new IntrinsicUint8Array(length);
  wasmerNapiApply(wasmerNapiTypedArraySet, copy,
    [new IntrinsicUint8Array(buffer, offset, length)]);
  return copy;
}
// The intrinsic getters that read a view's layout from its internal slots,
// captured at load. What a script can change does not reach them: a view's
// own `length` (a Buffer may have one), a replaced getter on a prototype, or
// a replaced Function.prototype.call. They work on the views of any realm
// (Edge's virtual global's included), where `instanceof` would not.
const wasmerNapiSlotGetter = (prototype, key) =>
  Function.call.bind(Object.getOwnPropertyDescriptor(prototype, key).get);
const wasmerNapiTypedArrayPrototype = Object.getPrototypeOf(Uint8Array.prototype);
const wasmerNapiTypedArrayName =
  wasmerNapiSlotGetter(wasmerNapiTypedArrayPrototype, Symbol.toStringTag);
const wasmerNapiTypedArrayBuffer = wasmerNapiSlotGetter(wasmerNapiTypedArrayPrototype, 'buffer');
const wasmerNapiTypedArrayLength = wasmerNapiSlotGetter(wasmerNapiTypedArrayPrototype, 'length');
const wasmerNapiTypedArrayByteOffset =
  wasmerNapiSlotGetter(wasmerNapiTypedArrayPrototype, 'byteOffset');
const wasmerNapiTypedArrayByteLength =
  wasmerNapiSlotGetter(wasmerNapiTypedArrayPrototype, 'byteLength');
const wasmerNapiDataViewBuffer = wasmerNapiSlotGetter(DataView.prototype, 'buffer');
const wasmerNapiDataViewByteOffset = wasmerNapiSlotGetter(DataView.prototype, 'byteOffset');
const wasmerNapiDataViewByteLength = wasmerNapiSlotGetter(DataView.prototype, 'byteLength');
const wasmerNapiSharedArrayBufferByteLength = typeof SharedArrayBuffer === 'function'
  ? wasmerNapiSlotGetter(SharedArrayBuffer.prototype, 'byteLength')
  : undefined;
// napi_typedarray_type by [[TypedArrayName]].
const wasmerNapiTypedArrayKinds = Object.freeze({
  __proto__: null,
  Int8Array: 0, Uint8Array: 1, Uint8ClampedArray: 2, Int16Array: 3, Uint16Array: 4,
  Int32Array: 5, Uint32Array: 6, Float32Array: 7, Float64Array: 8, BigInt64Array: 9,
  BigUint64Array: 10, Float16Array: 11,
});
export function wasmer_napi_typed_array_kind(value) {
  // %TypedArray%.prototype[@@toStringTag] is a typed array's
  // [[TypedArrayName]], and undefined for anything else (a DataView, a
  // Proxy), without throwing or running the value's code.
  const kind = wasmerNapiTypedArrayKinds[wasmerNapiTypedArrayName(value)];
  return kind === undefined ? -1 : kind;
}
// [kind, buffer, length, byteOffset, byteLength] of a typed array, from its
// internal slots (length and offsets are 0 once its buffer is detached or it
// is out of bounds), or null for anything else.
export function wasmer_napi_typed_array_info(value) {
  const kind = wasmer_napi_typed_array_kind(value);
  if (kind < 0) return null;
  return [kind, wasmerNapiTypedArrayBuffer(value), wasmerNapiTypedArrayLength(value),
    wasmerNapiTypedArrayByteOffset(value), wasmerNapiTypedArrayByteLength(value)];
}
// [buffer, byteOffset, byteLength] of a DataView, from its internal slots
// (offsets 0 once its buffer is detached or it is out of bounds, where those
// getters throw), or null for anything else.
export function wasmer_napi_dataview_info(value) {
  let buffer;
  try {
    buffer = wasmerNapiDataViewBuffer(value);
  } catch {
    return null;
  }
  try {
    return [buffer, wasmerNapiDataViewByteOffset(value), wasmerNapiDataViewByteLength(value)];
  } catch {
    return [buffer, 0, 0];
  }
}
// An intrinsic Uint8Array over the bytes an ArrayBuffer, SharedArrayBuffer,
// typed array or DataView covers (empty once detached), or null for anything
// else.
export function wasmer_napi_byte_view(value) {
  let range = null;
  const view = wasmer_napi_typed_array_info(value);
  if (view !== null) {
    range = [view[1], view[3], view[4]];
  } else {
    range = wasmer_napi_dataview_info(value);
  }
  if (range === null) {
    try {
      range = [value, 0, wasmerNapiArrayBufferByteLength(value)];
    } catch {
      try {
        if (wasmerNapiSharedArrayBufferByteLength === undefined) return null;
        range = [value, 0, wasmerNapiSharedArrayBufferByteLength(value)];
      } catch {
        return null;
      }
    }
  }
  try {
    return new wasmerNapiUint8Array(range[0], range[1], range[2]);
  } catch {
    return new wasmerNapiUint8Array(0);
  }
}
export function wasmer_napi_is_arraybuffer(value) {
  try {
    wasmerNapiArrayBufferByteLength(value);
    return true;
  } catch {
    return false;
  }
}
// The intrinsics behind napi_is_detached_arraybuffer, captured at load so page
// code replacing them, or Function.prototype.call, changes nothing. Like the
// byteLength getter, ES2024's detached getter throws for anything but an
// ArrayBuffer, a SharedArrayBuffer included, so it is the brand check too.
const wasmerNapiArrayBufferByteLength = Function.call.bind(
  Object.getOwnPropertyDescriptor(ArrayBuffer.prototype, 'byteLength').get);
const wasmerNapiDetachedGetter =
  Object.getOwnPropertyDescriptor(ArrayBuffer.prototype, 'detached')?.get;
const wasmerNapiArrayBufferDetached = wasmerNapiDetachedGetter &&
  Function.call.bind(wasmerNapiDetachedGetter);
const wasmerNapiUint8Array = Uint8Array;
// -1 for a value that is not an ArrayBuffer, 0 for a live one, 1 for a
// detached one. Never throws.
export function wasmer_napi_arraybuffer_detached_state(value) {
  try {
    if (wasmerNapiArrayBufferDetached) return wasmerNapiArrayBufferDetached(value) ? 1 : 0;
    wasmerNapiArrayBufferByteLength(value);
  } catch {
    return -1;
  }
  // Engines that predate the getter (Node 20): a view of no bytes at offset 0
  // fits any live buffer, empty or resizable, and only a detached one throws.
  try {
    new wasmerNapiUint8Array(value, 0, 0);
    return 0;
  } catch {
    return 1;
  }
}
// napi_get_value_bigint_{int64,uint64}: whether `value` is a BigInt that
// fits in 64 bits (-1 for a value that is not a BigInt). The low 64 bits come
// from wasmer_napi_bigint_bits, returned as a wasm i64 (the engine wraps it).
// BigInt.asIntN and asUintN are taken at load: page code may replace them.
const wasmerNapiBigIntAsIntN = BigInt.asIntN;
const wasmerNapiBigIntAsUintN = BigInt.asUintN;
export function wasmer_napi_bigint_fits(value, signed) {
  if (typeof value !== 'bigint') return -1;
  return (signed ? wasmerNapiBigIntAsIntN : wasmerNapiBigIntAsUintN)(64, value) === value ? 1 : 0;
}
export function wasmer_napi_bigint_bits(value) {
  return wasmerNapiBigIntAsIntN(64, value);
}
// napi_create_bigint_{int64,uint64}: `bits` (a wasm i64) read signed or not.
export function wasmer_napi_bigint_from_bits(bits, signed) {
  return signed ? bits : wasmerNapiBigIntAsUintN(64, bits);
}
// napi_detach_arraybuffer: the state wasmer_napi_arraybuffer_detached_state
// gives after detaching, so 0 for a buffer that can't be detached (a
// WebAssembly memory's). Detaches with ES2024's transfer, to an empty buffer,
// else by transferring the buffer to a structured clone.
const wasmerNapiArrayBufferTransfer = ArrayBuffer.prototype.transfer;
export function wasmer_napi_detach_arraybuffer(value) {
  const state = wasmer_napi_arraybuffer_detached_state(value);
  if (state !== 0) return state;
  try {
    if (typeof wasmerNapiArrayBufferTransfer === 'function') {
      wasmerNapiApply(wasmerNapiArrayBufferTransfer, value, [0]);
    } else if (wasmerNapiHostStructuredClone) {
      wasmerNapiHostStructuredClone(value, { transfer: [value] });
    }
  } catch {}
  return wasmer_napi_arraybuffer_detached_state(value);
}
// napi_create_dataview, with the intrinsic DataView: null for a value that is
// neither an ArrayBuffer nor a SharedArrayBuffer, false for a range that does
// not fit in it. Throws what the constructor throws for a detached buffer:
// V8's provider makes an empty DataView over one, which JavaScript can't.
const wasmerNapiDataView = DataView;
export function wasmer_napi_create_dataview(buffer, offset, length) {
  let size;
  try {
    size = wasmerNapiArrayBufferByteLength(buffer);
  } catch {
    try {
      size = wasmerNapiSharedArrayBufferByteLength?.(buffer);
    } catch {}
  }
  if (size === undefined) return null;
  if (offset > size || length > size - offset) return false;
  return new wasmerNapiDataView(buffer, offset, length);
}
// unofficial_napi_get_constructor_name, as V8's GetConstructorName walks the
// prototype chain from the value itself: at each object, a string own
// Symbol.toStringTag gives the name; from the value's prototype on, so does
// the name of an own `constructor` that is a function, unless it is empty or
// "Object". Only data properties count, so no getter runs; a Proxy's traps
// still do, where V8 runs none, and a trap that throws gives the fallback:
// "Function", "Array" or "Object", where V8 gives the object's class name.
// Unlike V8, a function's `name` property stands for its own name, and an
// object made by a constructor whose prototype was replaced is named from
// the chain: the constructor that made an object isn't visible from
// JavaScript.
const wasmerNapiDescriptor = Object.getOwnPropertyDescriptor;
const wasmerNapiHasOwn = Object.hasOwn ?? ((object, key) =>
  wasmerNapiApply(Object.prototype.hasOwnProperty, object, [key]));
const wasmerNapiToStringTag = Symbol.toStringTag;
// The value of `object`'s own `key`, when that is a data property, else
// undefined.
const wasmerNapiOwnData = (object, key) => {
  const descriptor = wasmerNapiDescriptor(object, key);
  return descriptor !== undefined && wasmerNapiHasOwn(descriptor, 'value')
    ? descriptor.value
    : undefined;
};
export function wasmer_napi_constructor_name(value) {
  try {
    let object = value;
    for (let depth = 0; object !== null && depth < 10000; depth++) {
      const tag = wasmerNapiOwnData(object, wasmerNapiToStringTag);
      if (typeof tag === 'string') return tag;
      if (object !== value) {
        const constructor = wasmerNapiOwnData(object, 'constructor');
        if (typeof constructor === 'function') {
          const name = wasmerNapiOwnData(constructor, 'name');
          if (typeof name === 'string' && name !== '' && name !== 'Object') return name;
        }
      }
      object = wasmerNapiGetPrototypeOf(object);
    }
  } catch {}
  if (typeof value === 'function') return 'Function';
  try {
    if (wasmerNapiIsArray(value)) return 'Array';
  } catch {}
  return 'Object';
}
export function wasmer_napi_is_dataview(value) {
  // The buffer getter: byteLength throws for a DataView whose buffer is
  // detached, which is still a DataView.
  try {
    wasmerNapiDataViewBuffer(value);
    return true;
  } catch {
    return false;
  }
}
// `context` is the calling environment's global context.
export function wasmer_napi_is_buffer(context, value) {
  if (wasmerNapiBuffers.has(value)) return true;
  const contextBuffer = context.scopeTarget.Buffer;
  if (typeof contextBuffer?.isBuffer === 'function' && contextBuffer.isBuffer(value)) {
    return true;
  }
  const hostBuffer = globalThis.Buffer;
  return hostBuffer !== contextBuffer &&
    typeof hostBuffer?.isBuffer === 'function' && hostBuffer.isBuffer(value);
}
export function wasmer_napi_buffer_view(context, buffer, offset, length) {
  const view = new Uint8Array(buffer, offset, length);
  wasmerNapiBuffers.add(view);
  const BufferCtor = context.scopeTarget.Buffer ?? globalThis.Buffer;
  if (typeof BufferCtor === 'function' && BufferCtor.prototype != null) {
    Object.setPrototypeOf(view, BufferCtor.prototype);
  }
  return view;
}
export function wasmer_napi_get_all_property_names(value, mode, filter, conversion) {
  const result = [];
  const seen = new Set();
  let object = Object(value);
  while (object !== null) {
    for (const key of Reflect.ownKeys(object)) {
      if (seen.has(key)) continue;
      seen.add(key);
      if (typeof key === 'string') {
        if ((filter & 8) !== 0) continue;
      } else if ((filter & 16) !== 0) {
        continue;
      }
      const descriptor = Object.getOwnPropertyDescriptor(object, key);
      if (descriptor === undefined) continue;
      if ((filter & 1) !== 0 && wasmer_napi_property_writable(object, key, descriptor) !== true) continue;
      if ((filter & 2) !== 0 && descriptor.enumerable !== true) continue;
      if ((filter & 4) !== 0 && descriptor.configurable !== true) continue;

      if (conversion === 0 && typeof key === 'string' &&
          /^(0|[1-9][0-9]*)$/.test(key)) {
        const index = Number(key);
        if (index <= 0xfffffffe) {
          result.push(index);
          continue;
        }
      }
      result.push(key);
    }
    if (mode === 1) break;
    object = Object.getPrototypeOf(object);
  }
  return result;
}
const wasmerNapiSerdesState = (() => {
  const key = Symbol.for('wasmer.napi.serdes.state');
  return globalThis[key] ||= { next: 1, values: new Map() };
})();
function wasmerNapiBytes(value) {
  if (value instanceof ArrayBuffer) return new Uint8Array(value);
  if (ArrayBuffer.isView(value)) {
    return new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
  }
  throw new TypeError('buffer must be an ArrayBuffer or an ArrayBuffer view');
}
function wasmerNapiU32(value) {
  const bytes = new Uint8Array(4);
  new DataView(bytes.buffer).setUint32(0, Number(value) >>> 0, true);
  return bytes;
}
export function wasmer_napi_structured_clone(value, transferList) {
  if (wasmerNapiHostStructuredClone === undefined) {
    throw new TypeError('structuredClone is not available in this JavaScript host');
  }
  return transferList === undefined
    ? wasmerNapiHostStructuredClone(value)
    : wasmerNapiHostStructuredClone(value, { transfer: Array.from(transferList) });
}
export function wasmer_napi_share_message(value, handle) {
  if (wasmerNapiHostCapiShare === undefined) {
    throw new TypeError('Wasmer host-value sharing is unavailable');
  }
  wasmerNapiHostCapiShare(wasmerNapiMessageRegistryId, handle, { value });
  return handle;
}
export function wasmer_napi_obtain_message(handle) {
  if (wasmerNapiHostCapiObtain === undefined) {
    throw new TypeError('Wasmer host-value sharing is unavailable');
  }
  const envelope = wasmerNapiHostCapiObtain(wasmerNapiMessageRegistryId, handle);
  if (envelope === undefined) {
    throw new TypeError(`Unknown N-API message payload ${handle}`);
  }
  return envelope.value;
}
export function wasmer_napi_wait_for_message(handle) {
  if (wasmerNapiHostCapiWait === undefined) {
    return Promise.reject(new TypeError('Wasmer host-value sharing is unavailable'));
  }
  return wasmerNapiHostCapiWait(wasmerNapiMessageRegistryId, handle);
}
export function wasmer_napi_release_message(handle) {
  wasmerNapiHostCapiDelete?.(wasmerNapiMessageRegistryId, handle);
}
export function wasmer_napi_message_scope() {
  return wasmerNapiHostCapiMessageScope?.() ?? 0;
}
export function wasmer_napi_create_serdes_binding(context) {
  class Serializer {
    constructor() {
      this.chunks = [];
      this.treatViewsAsHostObjects = false;
    }
    writeHeader() {
      this.chunks.push(Uint8Array.of(0x57, 0x53, 0x48, 0x31));
    }
    writeValue(value) {
      const id = wasmerNapiSerdesState.next++;
      const cloned = wasmerNapiHostStructuredClone !== undefined
        ? wasmerNapiHostStructuredClone(value)
        : value;
      wasmerNapiSerdesState.values.set(id, cloned);
      this.chunks.push(Uint8Array.of(0x57, 0x53, 0x56, 0x31), wasmerNapiU32(id));
      return true;
    }
    releaseBuffer() {
      const length = this.chunks.reduce((total, chunk) => total + chunk.byteLength, 0);
      const out = new Uint8Array(length);
      let offset = 0;
      for (const chunk of this.chunks) {
        out.set(chunk, offset);
        offset += chunk.byteLength;
      }
      this.chunks = [];
      return wasmer_napi_buffer_view(context, out.buffer, 0, length);
    }
    transferArrayBuffer() {}
    writeUint32(value) { this.chunks.push(wasmerNapiU32(value)); }
    writeUint64(low, high = 0) {
      this.writeUint32(low);
      this.writeUint32(high);
    }
    writeDouble(value) {
      const bytes = new Uint8Array(8);
      new DataView(bytes.buffer).setFloat64(0, Number(value), true);
      this.chunks.push(bytes);
    }
    writeRawBytes(value) { this.chunks.push(wasmerNapiBytes(value).slice()); }
    _setTreatArrayBufferViewsAsHostObjects(value) {
      this.treatViewsAsHostObjects = Boolean(value);
    }
  }
  class Deserializer {
    constructor(value) {
      this.buffer = value;
      this.bytes = wasmerNapiBytes(value);
      this.offset = 0;
    }
    readHeader() {
      if (this.bytes.length - this.offset < 4 ||
          this.bytes[this.offset] !== 0x57 || this.bytes[this.offset + 1] !== 0x53 ||
          this.bytes[this.offset + 2] !== 0x48 || this.bytes[this.offset + 3] !== 0x31) {
        return false;
      }
      this.offset += 4;
      return true;
    }
    readValue() {
      if (this.bytes.length - this.offset < 8 ||
          this.bytes[this.offset] !== 0x57 || this.bytes[this.offset + 1] !== 0x53 ||
          this.bytes[this.offset + 2] !== 0x56 || this.bytes[this.offset + 3] !== 0x31) {
        throw new Error('Invalid Wasmer serializer payload');
      }
      this.offset += 4;
      const id = this.readUint32();
      if (!wasmerNapiSerdesState.values.has(id)) {
        throw new Error('Wasmer serializer payload is no longer available');
      }
      const value = wasmerNapiSerdesState.values.get(id);
      wasmerNapiSerdesState.values.delete(id);
      return wasmerNapiHostStructuredClone !== undefined
        ? wasmerNapiHostStructuredClone(value)
        : value;
    }
    getWireFormatVersion() { return 15; }
    transferArrayBuffer() {}
    readUint32() {
      if (this.bytes.length - this.offset < 4) throw new RangeError('Unexpected end of buffer');
      const value = new DataView(this.bytes.buffer, this.bytes.byteOffset + this.offset, 4)
        .getUint32(0, true);
      this.offset += 4;
      return value;
    }
    readUint64() {
      const low = this.readUint32();
      const high = this.readUint32();
      return high * 0x100000000 + low;
    }
    readDouble() {
      if (this.bytes.length - this.offset < 8) throw new RangeError('Unexpected end of buffer');
      const value = new DataView(this.bytes.buffer, this.bytes.byteOffset + this.offset, 8)
        .getFloat64(0, true);
      this.offset += 8;
      return value;
    }
    _readRawBytes(length) {
      const size = Number(length) >>> 0;
      if (this.bytes.length - this.offset < size) throw new RangeError('Unexpected end of buffer');
      const offset = this.offset;
      this.offset += size;
      return offset;
    }
  }
  return { Serializer, Deserializer };
}
"#)]
extern "C" {
    fn wasmer_napi_property_callback(callback: &JsValue, key: &JsValue, prefix: &str) -> JsValue;
    fn wasmer_napi_make_callback(
        context: &JsValue,
        dispatch: &Function,
        realm: &JsValue,
        name: &str,
    ) -> Function;
    fn wasmer_napi_enqueue_microtask(callback: &Function);
    fn wasmer_napi_listen_promise_rejections(callback: &Function) -> Option<Function>;
    fn wasmer_napi_event_loop_checkpoint(
        allow_host_tasks: bool,
        has_runnable_work: bool,
    ) -> Promise;
    fn wasmer_napi_has_pending_provider_work() -> bool;
    fn wasmer_napi_get_promise_details(promise: &JsValue) -> Array;
    fn wasmer_napi_finalizer_registry_create() -> Object;
    fn wasmer_napi_finalizer_queue_create(shared: &Object) -> Object;
    fn wasmer_napi_finalizer_register(queue: &Object, target: &JsValue) -> f64;
    fn wasmer_napi_finalizer_take(queue: &Object) -> f64;
    fn wasmer_napi_finalizer_remove(queue: &Object, id: f64);
    fn wasmer_napi_finalizer_retry(queue: &Object, id: f64);
    fn wasmer_napi_has_jspi() -> bool;
    // These can run author JavaScript (Symbol.hasInstance, Proxy traps,
    // constructors) or throw on their own (freezing a typed array), so they
    // report exceptions.
    #[wasm_bindgen(catch)]
    fn wasmer_napi_instanceof(value: &JsValue, ctor: &JsValue) -> Result<bool, JsValue>;
    #[wasm_bindgen(catch)]
    fn wasmer_napi_get_prototype(value: &JsValue) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch)]
    fn wasmer_napi_set_prototype(value: &JsValue, prototype: &JsValue) -> Result<bool, JsValue>;
    #[wasm_bindgen(catch)]
    fn wasmer_napi_object_freeze(value: &JsValue) -> Result<(), JsValue>;
    #[wasm_bindgen(catch)]
    fn wasmer_napi_object_seal(value: &JsValue) -> Result<(), JsValue>;
    #[wasm_bindgen(catch)]
    fn wasmer_napi_own_keys(value: &JsValue) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch)]
    fn wasmer_napi_array_length(value: &JsValue) -> Result<f64, JsValue>;
    fn wasmer_napi_is_array(value: &JsValue) -> bool;
    #[wasm_bindgen(catch)]
    fn wasmer_napi_define_lazy_data_properties(
        object: &JsValue,
        names: &JsValue,
        initializer: &JsValue,
        attributes: i32,
    ) -> Result<i32, JsValue>;
    #[wasm_bindgen(catch)]
    fn wasmer_napi_is_lazy_data_property(object: &JsValue, key: &JsValue) -> Result<bool, JsValue>;
    fn wasmer_napi_property_writable(
        object: &JsValue,
        key: &JsValue,
        descriptor: &JsValue,
    ) -> JsValue;
    #[wasm_bindgen(catch)]
    fn wasmer_napi_new(ctor: &Function, args: &Array) -> Result<JsValue, JsValue>;
    fn wasmer_napi_symbol(description: &JsValue) -> JsValue;
    #[wasm_bindgen(catch)]
    fn wasmer_napi_string(value: &JsValue) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch)]
    fn wasmer_napi_coerce_to_string(value: &JsValue) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch)]
    fn wasmer_napi_number(value: &JsValue) -> Result<JsValue, JsValue>;
    fn wasmer_napi_console_error(message: &str);
    fn wasmer_napi_can_create_global_context() -> bool;
    fn wasmer_napi_has_native_realm() -> bool;
    fn wasmer_napi_native_realm_makes_realms() -> bool;
    fn wasmer_napi_native_realm_enter();
    fn wasmer_napi_native_realm_leave();
    fn wasmer_napi_create_global_context() -> JsValue;
    fn wasmer_napi_global_context_scope(context: &JsValue) -> JsValue;
    fn wasmer_napi_release_global_context(context: &JsValue);
    fn wasmer_napi_create_realm_registry() -> JsValue;
    #[wasm_bindgen(catch)]
    fn wasmer_napi_create_realm_context(
        registry: &JsValue,
        sandbox: &JsValue,
    ) -> Result<JsValue, JsValue>;
    fn wasmer_napi_realm_context(registry: &JsValue, value: &JsValue) -> JsValue;
    fn wasmer_napi_is_native_frame(context: &JsValue) -> bool;
    fn wasmer_napi_discard_realm(registry: &JsValue, key: &JsValue, context: &JsValue);
    fn wasmer_napi_realm_global(context: &JsValue) -> JsValue;
    #[wasm_bindgen(catch)]
    fn wasmer_napi_context_eval(context: &JsValue, source: &str) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch)]
    fn wasmer_napi_context_run_script(
        context: &JsValue,
        source: &str,
        filename: &str,
        line_offset: i32,
        column_offset: i32,
    ) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch)]
    fn wasmer_napi_compile_function(
        scope: &JsValue,
        context_extensions: &Array,
        params: &Array,
        source: &str,
        filename: &str,
    ) -> Result<Function, JsValue>;
    #[wasm_bindgen(catch)]
    fn wasmer_napi_compile_module(
        scope: &JsValue,
        source: &str,
        filename: &str,
    ) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch)]
    fn wasmer_napi_validate_script(source: &str, filename: &str) -> Result<(), JsValue>;
    fn wasmer_napi_create_module_evaluation() -> Object;
    fn wasmer_napi_finish_module_evaluation(
        evaluation: &Object,
        dependencies: &Array,
        execute: &Function,
        imports: &Array,
        namespace: &Object,
        import_meta: &Object,
    );
    #[wasm_bindgen(catch)]
    fn wasmer_napi_create_module_facade(namespace: &Object) -> Result<Object, JsValue>;
    fn wasmer_napi_resolve_module_evaluation(evaluation: &Object);
    fn wasmer_napi_reject_module_evaluation(evaluation: &Object, error: &JsValue);
    #[wasm_bindgen(catch)]
    fn wasmer_napi_typed_array(
        kind: i32,
        buffer: &JsValue,
        offset: u32,
        length: u32,
    ) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch)]
    fn wasmer_napi_uint8array_copy(
        buffer: &JsValue,
        offset: u32,
        length: u32,
    ) -> Result<JsValue, JsValue>;
    fn wasmer_napi_typed_array_kind(value: &JsValue) -> i32;
    fn wasmer_napi_typed_array_info(value: &JsValue) -> JsValue;
    fn wasmer_napi_dataview_info(value: &JsValue) -> JsValue;
    fn wasmer_napi_byte_view(value: &JsValue) -> JsValue;
    fn wasmer_napi_is_arraybuffer(value: &JsValue) -> bool;
    fn wasmer_napi_arraybuffer_detached_state(value: &JsValue) -> i32;
    fn wasmer_napi_detach_arraybuffer(value: &JsValue) -> i32;
    #[wasm_bindgen(catch)]
    fn wasmer_napi_create_dataview(
        buffer: &JsValue,
        offset: u32,
        length: u32,
    ) -> Result<JsValue, JsValue>;
    fn wasmer_napi_constructor_name(value: &JsValue) -> String;
    fn wasmer_napi_bigint_fits(value: &JsValue, signed: bool) -> i32;
    fn wasmer_napi_bigint_bits(value: &JsValue) -> i64;
    fn wasmer_napi_bigint_from_bits(bits: i64, signed: bool) -> JsValue;
    fn wasmer_napi_is_dataview(value: &JsValue) -> bool;
    fn wasmer_napi_is_buffer(context: &JsValue, value: &JsValue) -> bool;
    fn wasmer_napi_buffer_view(
        context: &JsValue,
        buffer: &JsValue,
        offset: u32,
        length: u32,
    ) -> JsValue;
    #[wasm_bindgen(catch)]
    fn wasmer_napi_get_all_property_names(
        value: &JsValue,
        mode: i32,
        filter: i32,
        conversion: i32,
    ) -> Result<Array, JsValue>;
    #[wasm_bindgen(catch)]
    fn wasmer_napi_structured_clone(
        value: &JsValue,
        transfer_list: &JsValue,
    ) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch)]
    fn wasmer_napi_share_message(value: &JsValue, handle: u32) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch)]
    fn wasmer_napi_obtain_message(handle: u32) -> Result<JsValue, JsValue>;
    fn wasmer_napi_wait_for_message(handle: u32) -> Promise;
    fn wasmer_napi_release_message(handle: u32);
    fn wasmer_napi_message_scope() -> u32;
    #[wasm_bindgen(catch)]
    fn wasmer_napi_create_serdes_binding(context: &JsValue) -> Result<JsValue, JsValue>;
}

#[wasm_bindgen(inline_js = r#"
// Object identity maps (handles, wraps). `ids` maps each object to the id
// recorded for it. Returns -1 for a primitive, the recorded id, or 0 for an
// object seen for the first time, after recording a non-zero `candidate`.
export function wasmer_napi_object_handle(ids, value, candidate) {
  if (value === null || (typeof value !== 'object' && typeof value !== 'function')) return -1;
  const id = ids.get(value);
  if (id !== undefined) return id;
  // A zero candidate only looks the object up.
  if (candidate !== 0) ids.set(value, candidate);
  return 0;
}
export function wasmer_napi_is_object_like(value) {
  return value !== null && (typeof value === 'object' || typeof value === 'function');
}
// napi_valuetype of a value that is not an external.
export function wasmer_napi_typeof(value) {
  if (value === undefined) return 0;
  if (value === null) return 1;
  switch (typeof value) {
    case 'boolean': return 2;
    case 'number': return 3;
    case 'string': return 4;
    case 'symbol': return 5;
    case 'function': return 7;
    case 'bigint': return 9;
    default: return 6;
  }
}
"#)]
extern "C" {
    fn wasmer_napi_object_handle(ids: &WeakMap, value: &JsValue, candidate: u32) -> f64;
    fn wasmer_napi_is_object_like(value: &JsValue) -> bool;
    fn wasmer_napi_typeof(value: &JsValue) -> i32;
}

pub(crate) fn has_jspi() -> bool {
    wasmer_napi_has_jspi()
}

pub(crate) async fn event_loop_checkpoint(
    allow_host_tasks: bool,
    has_runnable_work: bool,
) -> Result<JsValue, JsValue> {
    JsFuture::from(wasmer_napi_event_loop_checkpoint(
        allow_host_tasks,
        has_runnable_work,
    ))
    .await
}

pub(crate) async fn wait_for_message(handle: u32) -> Result<JsValue, JsValue> {
    JsFuture::from(wasmer_napi_wait_for_message(handle)).await
}

struct Deferred {
    resolve: Function,
    reject: Function,
}

struct Reference {
    strong: Option<JsValue>,
    weak: Option<WeakRef<Object>>,
    count: u32,
}

#[derive(Clone, Copy)]
struct CallbackReg {
    guest_env: u32,
    wasm_fn_ptr: u32,
    data: u64,
}

/// A guest callback trampoline: receives `this`, the arguments, `new.target`
/// and the context of the function's realm (undefined for the env's own), and
/// returns the result or the exception to throw.
type CallbackFn = dyn Fn(JsValue, Array, JsValue, JsValue) -> Result<JsValue, JsValue>;
type CallbackClosure = Closure<CallbackFn>;

struct CallbackInfo {
    args: Vec<u32>,
    this_value: u32,
    new_target: u32,
    data: u64,
}

struct PendingCallback {
    registration: CallbackReg,
    cbinfo: u32,
    value_frame: u32,
    /// The context of the function's realm, None for the env's own.
    realm: Option<JsValue>,
    resolve: Function,
    reject: Function,
}

/// An entry of an env's realm stack: a scope opened with enter_realm, or a
/// running native callback or finalizer.
struct RealmEntry {
    /// The scope's token; 0 for a callback, which leave_realm never closes.
    token: u64,
    /// The context of the realm current while this is the innermost entry,
    /// None for the env's own.
    realm: Option<JsValue>,
}

struct ValueFrame {
    id: u32,
    handles: Vec<u32>,
}

struct GuestFinalizer {
    id: u64,
    guest_env: u32,
    wasm_fn_ptr: u32,
    data: u32,
    hint: u32,
    wrap_id: Option<u32>,
}

struct GuestBufferFinalizer {
    id: u64,
    handle_id: u32,
    guest_ptr: u32,
    recyclable: bool,
}

/// The host side of a finalizer list: which of its objects were collected.
/// Ids are nonzero and never reused.
struct FinalizerQueue(Object);

impl FinalizerQueue {
    /// An agent's finalizer and buffer finalizer lists, watched by one
    /// registry so that the host reports an object's collection to both
    /// together.
    fn pair() -> (Self, Self) {
        let shared = wasmer_napi_finalizer_registry_create();
        (
            Self(wasmer_napi_finalizer_queue_create(&shared)),
            Self(wasmer_napi_finalizer_queue_create(&shared)),
        )
    }

    /// Watches `target`; None once 2^53 - 1 ids have been handed out.
    fn register(&self, target: &JsValue) -> Option<u64> {
        let id = wasmer_napi_finalizer_register(&self.0, target);
        (id > 0.0).then_some(id as u64)
    }

    /// The next collected object's id, oldest first.
    fn take(&self) -> Option<u64> {
        let id = wasmer_napi_finalizer_take(&self.0);
        (id > 0.0).then_some(id as u64)
    }

    /// Stops watching `id` and drops it from the ready queue.
    fn remove(&self, id: u64) {
        wasmer_napi_finalizer_remove(&self.0, id as f64);
    }

    /// Queues `id` again, for a finalizer that was taken but couldn't run yet.
    fn retry(&self, id: u64) {
        wasmer_napi_finalizer_retry(&self.0, id as f64);
    }
}

struct SyntheticModule {
    wrapper: JsValue,
    export_names: Vec<String>,
    evaluate: Function,
    namespace: Object,
    status: i32,
    error: Option<JsValue>,
    evaluation: Option<JsValue>,
}

struct SourceTextModule {
    url: String,
    requests: Array,
    linked_handles: Vec<u32>,
    execute: Function,
    namespace: Object,
    has_top_level_await: bool,
    status: i32,
    error: Option<JsValue>,
    evaluation: Option<JsValue>,
}

/// State shared by every environment of one host JavaScript agent (a worker
/// or page): the handle space that gives napi_value, napi_ref and the other
/// per-handle records their meaning, plus agent-wide callback and finalizer
/// bookkeeping. Today each environment owns its own agent.
struct HostJsAgent {
    values: Vec<UnsafeCell<JsValue>>,
    value_live: Vec<bool>,
    value_free_slots: Vec<u32>,
    value_handles: IdHashMap<u32, u32>,
    next_value_handle: u32,
    value_frames: Vec<ValueFrame>,
    next_value_frame: u32,
    object_ids: WeakMap,
    wrap_ids: WeakMap,
    next_wrap_id: u32,
    backing_store_ids: WeakMap,
    next_backing_store_id: u32,
    /// The Wasmer store a guest callback runs in; one per agent thread.
    active_callback_ctx: *mut c_void,
    next_deferred: u32,
    deferreds: IdHashMap<u32, Deferred>,
    next_reference: u32,
    references: IdHashMap<u32, Reference>,
    next_cbinfo: u32,
    callback_infos: IdHashMap<u32, CallbackInfo>,
    /// JS-to-guest calls deferred while JSPI is suspended.
    pending_callbacks: VecDeque<PendingCallback>,
    wraps: IdHashMap<u32, u64>,
    guest_finalizers: Vec<GuestFinalizer>,
    // Position of each finalizer in guest_finalizers, by id.
    guest_finalizer_indices: IdHashMap<u64, usize>,
    // The finalizer napi_wrap registered for each wrap id.
    wrap_finalizers: IdHashMap<u32, u64>,
    guest_finalizer_queue: FinalizerQueue,
    guest_buffer_finalizers: Vec<GuestBufferFinalizer>,
    guest_buffer_finalizer_indices: IdHashMap<u64, usize>,
    guest_buffer_finalizer_queue: FinalizerQueue,
    externals: IdHashMap<u32, u64>,
    backing_tokens: IdHashMap<u32, u64>,
    type_tags: IdHashMap<u32, (u64, u64)>,
    /// Embedder hooks are attached once per agent.
    embedder_hooks_attached: bool,
}

/// One N-API environment: its own realm (a virtual global context), the
/// realms it made and which of them is current, the callbacks and modules
/// created through it, and addon state.
struct HostJsEnv {
    agent: Box<HostJsAgent>,
    global_context: JsValue,
    /// The realms made with create_realm, by global and sandbox (a WeakMap).
    realms: JsValue,
    /// Open realm scopes and running callbacks, innermost last. The current
    /// realm is the innermost entry's, else the env's own.
    realm_stack: Vec<RealmEntry>,
    next_realm_scope: u64,
    live_env_addr: Rc<Cell<usize>>,
    /// Pending exception of calls made through this environment.
    last_exception: Option<JsValue>,
    next_callback: u32,
    callback_regs: IdHashMap<u32, CallbackReg>,
    closures: Vec<CallbackClosure>,
    instance_data: u64,
    next_module: u32,
    next_bytecode: u32,
    bytecodes: IdHashMap<u32, HostJsBytecode>,
    synthetic_modules: IdHashMap<u32, SyntheticModule>,
    source_text_modules: IdHashMap<u32, SourceTextModule>,
    /// Removes the host listeners that call the promise reject callback.
    promise_reject_listener: Option<Function>,
    /// What napi_adjust_external_memory was told this environment holds.
    external_memory: i64,
}

struct HostJsBytecode {
    source: JsValue,
    shape: i32,
}

fn host_js_source_for_shape(
    state: &HostJsEnv,
    source_text_id: u32,
    source_bytecode_id: u32,
    expected_shape: i32,
) -> Result<String, i32> {
    if source_text_id != 0 {
        return state
            .agent
            .get(source_text_id)
            .and_then(JsValue::as_string)
            .ok_or(NAPI_STRING_EXPECTED);
    }
    let bytecode = state
        .bytecodes
        .get(&source_bytecode_id)
        .ok_or(NAPI_INVALID_ARG)?;
    if bytecode.shape != expected_shape {
        return Err(NAPI_INVALID_ARG);
    }
    bytecode.source.as_string().ok_or(NAPI_STRING_EXPECTED)
}

impl HostJsEnv {
    fn new() -> Self {
        Self {
            agent: Box::new(HostJsAgent::new()),
            global_context: wasmer_napi_create_global_context(),
            realms: wasmer_napi_create_realm_registry(),
            realm_stack: Vec::new(),
            next_realm_scope: 1,
            live_env_addr: Rc::new(Cell::new(0)),
            last_exception: None,
            next_callback: 1,
            callback_regs: IdHashMap::default(),
            closures: Vec::new(),
            instance_data: 0,
            next_module: 1,
            next_bytecode: 1,
            bytecodes: IdHashMap::default(),
            synthetic_modules: IdHashMap::default(),
            source_text_modules: IdHashMap::default(),
            promise_reject_listener: None,
            external_memory: 0,
        }
    }

    /// Removes the listeners of the promise reject callback, if any.
    fn stop_promise_reject_listener(&mut self) {
        if let Some(remove) = self.promise_reject_listener.take() {
            let _ = remove.call0(&JsValue::UNDEFINED);
        }
    }

    /// The context of the current realm, None for the env's own.
    fn current_realm(&self) -> Option<&JsValue> {
        self.realm_stack.last()?.realm.as_ref()
    }

    /// Makes `realm` (None: the env's own) current for a native callback or
    /// finalizer about to run. Returns the depth to pass to `leave_callback`.
    fn enter_callback(&mut self, realm: Option<JsValue>) -> usize {
        self.realm_stack.push(RealmEntry { token: 0, realm });
        self.realm_stack.len() - 1
    }

    /// Ends the callback `enter_callback` started at `depth`, closing the
    /// scopes it left open, and returns the realm it ran in.
    fn leave_callback(&mut self, depth: usize) -> Option<JsValue> {
        if depth >= self.realm_stack.len() {
            return None;
        }
        self.realm_stack.truncate(depth + 1);
        self.realm_stack.pop()?.realm
    }
}

impl HostJsAgent {
    fn new() -> Self {
        // Handle zero is N-API's null pointer sentinel, never a JS value.
        let (guest_finalizer_queue, guest_buffer_finalizer_queue) = FinalizerQueue::pair();
        Self {
            values: Vec::new(),
            value_live: Vec::new(),
            value_free_slots: Vec::new(),
            value_handles: IdHashMap::default(),
            next_value_handle: 1,
            // The root frame owns values created outside an explicit handle
            // scope and receives values escaped from the outermost scope.
            value_frames: vec![ValueFrame {
                id: 1,
                handles: Vec::new(),
            }],
            next_value_frame: 2,
            object_ids: WeakMap::new(),
            wrap_ids: WeakMap::new(),
            next_wrap_id: 1,
            backing_store_ids: WeakMap::new(),
            next_backing_store_id: 1,
            active_callback_ctx: ptr::null_mut(),
            next_deferred: 1,
            deferreds: IdHashMap::default(),
            next_reference: 1,
            references: IdHashMap::default(),
            next_cbinfo: 1,
            callback_infos: IdHashMap::default(),
            pending_callbacks: VecDeque::new(),
            wraps: IdHashMap::default(),
            guest_finalizers: Vec::new(),
            guest_finalizer_indices: IdHashMap::default(),
            wrap_finalizers: IdHashMap::default(),
            guest_finalizer_queue,
            guest_buffer_finalizers: Vec::new(),
            guest_buffer_finalizer_indices: IdHashMap::default(),
            guest_buffer_finalizer_queue,
            externals: IdHashMap::default(),
            backing_tokens: IdHashMap::default(),
            type_tags: IdHashMap::default(),
            embedder_hooks_attached: false,
        }
    }

    fn next_handle(&mut self) -> u32 {
        // Handles are opaque guest tokens. Keep their identity independent of
        // reusable storage slots: packing both into u32 either caps live slots
        // (too many generation bits) or aliases stale handles under sustained
        // reuse (too few). A monotonically unique token plus an indirection map
        // gives us the full non-zero u32 namespace for both properties.
        loop {
            let candidate = self.next_value_handle.max(1);
            self.next_value_handle = candidate.wrapping_add(1).max(1);
            if !self.value_handles.contains_key(&candidate) {
                break candidate;
            }
        }
    }

    fn store(&mut self, id: u32, value: JsValue) {
        let index = if let Some(index) = self.value_free_slots.pop() {
            unsafe { *self.values[index as usize].get() = value };
            self.value_live[index as usize] = true;
            index
        } else {
            let index = self.values.len() as u32;
            self.values.push(UnsafeCell::new(value));
            self.value_live.push(true);
            index
        };
        self.value_handles.insert(id, index);
        if let Some(frame) = self.value_frames.last_mut() {
            frame.handles.push(id);
        }
    }

    /// Stores a value the caller knows is a string, number, boolean, null or
    /// undefined: these have no identity to look up.
    fn insert_primitive(&mut self, value: JsValue) -> u32 {
        let id = self.next_handle();
        self.store(id, value);
        id
    }

    fn insert(&mut self, value: JsValue) -> u32 {
        let id = self.next_handle();
        // An object keeps the handle it already has while that handle is live.
        // One host call classifies the value, looks its handle up and records
        // `id` for an object seen for the first time.
        let previous = wasmer_napi_object_handle(&self.object_ids, &value, id);
        if previous > 0.0 {
            let previous_id = previous as u32;
            if self
                .get(previous_id)
                .is_some_and(|existing| Object::is(existing, &value))
            {
                // `id` stays unused; hand it out next time.
                self.next_value_handle = id;
                return previous_id;
            }
            // A stale handle (its frame closed): the object moves to `id`, and
            // so does its per-handle data, unless that id now names another
            // value (possible only after the id space wrapped around).
            self.object_ids.set(
                value.unchecked_ref::<Object>(),
                &JsValue::from_f64(id as f64),
            );
            if !self.value_handles.contains_key(&previous_id) {
                if let Some(value) = self.externals.remove(&previous_id) {
                    self.externals.insert(id, value);
                }
                if let Some(value) = self.backing_tokens.remove(&previous_id) {
                    self.backing_tokens.insert(id, value);
                }
                if let Some(value) = self.type_tags.remove(&previous_id) {
                    self.type_tags.insert(id, value);
                }
            }
        }
        self.store(id, value);
        id
    }

    fn wrap_id(&mut self, value_id: u32, create: bool) -> Option<u32> {
        let value = self.get(value_id)?;
        let candidate = if create { self.next_wrap_id.max(1) } else { 0 };
        // One host call: object test, lookup and, when creating, the record.
        let id = wasmer_napi_object_handle(&self.wrap_ids, value, candidate);
        if id > 0.0 {
            return Some(id as u32);
        }
        if id < 0.0 || !create {
            return None;
        }
        self.next_wrap_id = candidate.saturating_add(1);
        Some(candidate)
    }

    fn register_guest_finalizer(
        &mut self,
        value_id: u32,
        guest_env: u32,
        wasm_fn_ptr: u32,
        data: u32,
        hint: u32,
        wrap_id: Option<u32>,
    ) -> bool {
        let Some(value) = self.get(value_id).cloned() else {
            return false;
        };
        if !value.is_object() && !value.is_function() {
            return false;
        }
        let Some(id) = self.guest_finalizer_queue.register(&value) else {
            return false;
        };
        self.push_guest_finalizer(GuestFinalizer {
            id,
            guest_env,
            wasm_fn_ptr,
            data,
            hint,
            wrap_id,
        });
        true
    }

    fn push_guest_finalizer(&mut self, record: GuestFinalizer) {
        self.guest_finalizer_indices
            .insert(record.id, self.guest_finalizers.len());
        if let Some(wrap_id) = record.wrap_id {
            self.wrap_finalizers.insert(wrap_id, record.id);
        }
        self.guest_finalizers.push(record);
    }

    fn remove_guest_finalizer(&mut self, id: u64) -> Option<GuestFinalizer> {
        let index = self.guest_finalizer_indices.remove(&id)?;
        let record = self.guest_finalizers.swap_remove(index);
        if let Some(moved) = self.guest_finalizers.get(index) {
            self.guest_finalizer_indices.insert(moved.id, index);
        }
        if let Some(wrap_id) = record.wrap_id
            && self.wrap_finalizers.get(&wrap_id) == Some(&id)
        {
            self.wrap_finalizers.remove(&wrap_id);
        }
        self.guest_finalizer_queue.remove(id);
        Some(record)
    }

    /// A finalizer whose object was collected (any finalizer when `force`).
    fn take_ready_guest_finalizer(&mut self, force: bool) -> Option<GuestFinalizer> {
        if force {
            let id = self.guest_finalizers.last()?.id;
            return self.remove_guest_finalizer(id);
        }
        loop {
            let id = self.guest_finalizer_queue.take()?;
            // An id removed after its collection was reported has no record.
            if let Some(record) = self.remove_guest_finalizer(id) {
                return Some(record);
            }
        }
    }

    fn remove_guest_buffer_finalizer(&mut self, id: u64) -> Option<GuestBufferFinalizer> {
        let index = self.guest_buffer_finalizer_indices.remove(&id)?;
        let record = self.guest_buffer_finalizers.swap_remove(index);
        if let Some(moved) = self.guest_buffer_finalizers.get(index) {
            self.guest_buffer_finalizer_indices.insert(moved.id, index);
        }
        self.guest_buffer_finalizer_queue.remove(id);
        Some(record)
    }

    /// A buffer finalizer whose object was collected (any one when `force`).
    fn take_ready_guest_buffer_finalizer(&mut self, force: bool) -> Option<GuestBufferFinalizer> {
        if force {
            let id = self.guest_buffer_finalizers.last()?.id;
            return self.remove_guest_buffer_finalizer(id);
        }
        loop {
            let id = self.guest_buffer_finalizer_queue.take()?;
            if let Some(record) = self.remove_guest_buffer_finalizer(id) {
                return Some(record);
            }
        }
    }

    fn backing_store_token(&mut self, id: u32) -> Option<u64> {
        let value = self.get(id)?.clone();
        let (buffer, byte_offset) = if value.is_instance_of::<ArrayBuffer>()
            || value.is_instance_of::<SharedArrayBuffer>()
        {
            (value, 0u32)
        } else if ArrayBuffer::is_view(&value) {
            let buffer = Reflect::get(&value, &JsValue::from_str("buffer")).ok()?;
            let byte_offset = Reflect::get(&value, &JsValue::from_str("byteOffset"))
                .ok()?
                .as_f64()? as u32;
            (buffer, byte_offset)
        } else {
            return None;
        };
        let object = buffer.unchecked_into::<Object>();
        let buffer_id = self
            .backing_store_ids
            .get_checked(&object)
            .and_then(|id| id.as_f64())
            .map(|id| id as u32)
            .unwrap_or_else(|| {
                let id = self.next_backing_store_id.max(1);
                self.next_backing_store_id = id.wrapping_add(1).max(1);
                self.backing_store_ids
                    .set(&object, &JsValue::from_f64(id as f64));
                id
            });
        Some(
            JS_BACKING_TOKEN_MARKER
                | ((u64::from(buffer_id) & 0x7fff_ffff) << 32)
                | u64::from(byte_offset),
        )
    }

    fn get(&self, id: u32) -> Option<&JsValue> {
        if id == 0 {
            return None;
        }
        let index = *self.value_handles.get(&id)? as usize;
        if !self.value_live.get(index).copied().unwrap_or(false) {
            return None;
        }
        let value = self.values.get(index)?;
        Some(unsafe { &*value.get() })
    }

    fn open_value_frame(&mut self) -> u32 {
        let id = self.next_value_frame.max(1);
        self.next_value_frame = id.saturating_add(1);
        self.value_frames.push(ValueFrame {
            id,
            handles: Vec::new(),
        });
        id
    }

    fn release_value_handles(&mut self, handles: Vec<u32>) {
        for id in handles {
            if id == 0 {
                continue;
            }
            let Some(index) = self.value_handles.remove(&id).map(|index| index as usize) else {
                continue;
            };
            if !self.value_live.get(index).copied().unwrap_or(false) {
                continue;
            }
            self.value_live[index] = false;
            unsafe { *self.values[index].get() = JsValue::UNDEFINED };
            self.value_free_slots.push(index as u32);
        }
    }

    fn close_value_frame(&mut self, id: u32) -> bool {
        if self.value_frames.last().map(|frame| frame.id) != Some(id) {
            return false;
        }
        let frame = self.value_frames.pop().expect("value frame disappeared");
        self.release_value_handles(frame.handles);
        true
    }

    fn escape_value(&mut self, frame_id: u32, value_id: u32) -> bool {
        let Some(index) = self
            .value_frames
            .iter()
            .rposition(|frame| frame.id == frame_id)
        else {
            return false;
        };
        let Some(position) = self.value_frames[index]
            .handles
            .iter()
            .position(|id| *id == value_id)
        else {
            return false;
        };
        self.value_frames[index].handles.swap_remove(position);
        if index == 0 {
            return false;
        }
        self.value_frames[index - 1].handles.push(value_id);
        true
    }
}

thread_local! {
    static BUFFER_ALLOCS: RefCell<IdHashMap<usize, Box<[u8]>>> = RefCell::new(IdHashMap::default());
    // Guest code running on this thread, called into by any env. All envs
    // share one JavaScript realm, so guest code reached through one env can
    // reach the others, whose bridge calls may be on the stack below it.
    static GUEST_CALL_DEPTH: Cell<u32> = const { Cell::new(0) };
    // The env whose promise reject callback hears this thread's rejections.
    // Envs that aren't native realms share the host's global, where every
    // listener would hear every env's rejections, so only one listens: the
    // first to set a callback, as V8 calls only its agent's principal env.
    static PROMISE_REJECT_OWNER: Cell<usize> = const { Cell::new(0) };
}

/// Runs guest code, counted in `GUEST_CALL_DEPTH` meanwhile.
pub(crate) fn call_guest<R>(call: impl FnOnce() -> R) -> R {
    GUEST_CALL_DEPTH.with(|depth| depth.set(depth.get() + 1));
    let result = call();
    GUEST_CALL_DEPTH.with(|depth| depth.set(depth.get() - 1));
    result
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_configure_runtime(
    engine_flags: *const i8,
    engine_flags_length: u32,
) -> i32 {
    if engine_flags_length > 0 && engine_flags.is_null() {
        return NAPI_INVALID_ARG;
    }
    let requested = if engine_flags_length == 0 {
        Vec::new()
    } else {
        unsafe {
            slice::from_raw_parts(engine_flags.cast::<u8>(), engine_flags_length as usize).to_vec()
        }
    };
    let Ok(mut configured) = RUNTIME_ENGINE_FLAGS.lock() else {
        return NAPI_GENERIC_FAILURE;
    };
    match configured.as_ref() {
        Some(existing) if existing != &requested => NAPI_INVALID_ARG,
        Some(_) => NAPI_OK,
        None => {
            *configured = Some(requested);
            NAPI_OK
        }
    }
}

unsafe fn env_mut<'a>(env: SnapiEnv) -> Result<&'a mut HostJsEnv, i32> {
    if env.is_null() {
        return Err(NAPI_INVALID_ARG);
    }
    Ok(unsafe { &mut *env.cast::<HostJsEnv>() })
}

/// The global context of the realm `realm_id` names: the env's own for 0,
/// else the realm whose global or sandbox has that value id.
fn realm_context(state: &HostJsEnv, realm_id: u32) -> Result<JsValue, i32> {
    if realm_id == 0 {
        return Ok(state.global_context.clone());
    }
    let key = state.agent.get(realm_id).ok_or(NAPI_INVALID_ARG)?;
    let context = wasmer_napi_realm_context(&state.realms, key);
    if context.is_undefined() {
        Err(NAPI_INVALID_ARG)
    } else {
        Ok(context)
    }
}

/// The scope code compiled for the realm `realm_id` resolves identifiers in.
fn realm_scope(state: &HostJsEnv, realm_id: u32) -> Result<JsValue, i32> {
    realm_context(state, realm_id).map(|context| wasmer_napi_global_context_scope(&context))
}

unsafe fn write<T>(out: *mut T, value: T) -> Result<(), i32> {
    if out.is_null() {
        return Err(NAPI_INVALID_ARG);
    }
    unsafe { out.write(value) };
    Ok(())
}

unsafe fn bytes<'a>(ptr: *const u8, len: usize) -> Result<&'a [u8], i32> {
    if ptr.is_null() && len != 0 {
        return Err(NAPI_INVALID_ARG);
    }
    Ok(if len == 0 {
        &[]
    } else {
        unsafe { slice::from_raw_parts(ptr, len) }
    })
}

unsafe fn bytes_with_auto_length<'a>(ptr: *const u8, len: u32) -> Result<&'a [u8], i32> {
    if len == u32::MAX {
        if ptr.is_null() {
            return Err(NAPI_INVALID_ARG);
        }
        return Ok(unsafe { CStr::from_ptr(ptr.cast()) }.to_bytes());
    }
    unsafe { bytes(ptr, len as usize) }
}

unsafe fn cstr(ptr: *const i8) -> Result<String, i32> {
    if ptr.is_null() {
        return Err(NAPI_INVALID_ARG);
    }
    Ok(unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned())
}

fn store_bytes(data: Vec<u8>) -> u64 {
    if data.is_empty() {
        return 0;
    }
    let mut data = data.into_boxed_slice();
    let ptr = data.as_mut_ptr() as usize;
    BUFFER_ALLOCS.with(|allocs| allocs.borrow_mut().insert(ptr, data));
    ptr as u64
}

// The bytes a buffer or view covers, located through its internal slots
// (wasmer_napi_byte_view), never its overridable properties.
fn value_byte_view(value: &JsValue) -> Option<Uint8Array> {
    let view = wasmer_napi_byte_view(value);
    if view.is_null() {
        None
    } else {
        Some(view.unchecked_into())
    }
}

fn info_u32(info: &Array, index: u32) -> u32 {
    info.get(index).as_f64().unwrap_or(0.0) as u32
}

fn value_bytes(value: &JsValue) -> Option<Vec<u8>> {
    Some(value_byte_view(value)?.to_vec())
}

pub(crate) fn get_value_byte_length_and_token(env: SnapiEnv, id: u32) -> Result<(u32, u64), i32> {
    let state = unsafe { env_mut(env) }?;
    let value = state.agent.get(id).ok_or(NAPI_INVALID_ARG)?;
    let byte_len = value_byte_view(value).ok_or(NAPI_INVALID_ARG)?.length();
    let token = state.agent.backing_store_token(id).unwrap_or(id as u64);
    Ok((byte_len, token))
}

pub(crate) fn copy_value_bytes_to_memory(
    env: SnapiEnv,
    id: u32,
    memory_buffer: &JsValue,
    guest_ptr: u32,
    byte_len: u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = state.agent.get(id) else {
        return NAPI_INVALID_ARG;
    };
    let Some(source) = value_byte_view(value) else {
        return NAPI_INVALID_ARG;
    };
    if byte_len > source.length() {
        return NAPI_INVALID_ARG;
    }
    let destination =
        Uint8Array::new_with_byte_offset_and_length(memory_buffer, guest_ptr, byte_len);
    destination.set(&source.subarray(0, byte_len), 0);
    NAPI_OK
}

pub(crate) fn copy_value_range_to_memory(
    env: SnapiEnv,
    id: u32,
    memory_buffer: &JsValue,
    guest_ptr: u32,
    byte_offset: u32,
    byte_len: u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = state.agent.get(id) else {
        return NAPI_INVALID_ARG;
    };
    let Some(source) = value_byte_view(value) else {
        return NAPI_INVALID_ARG;
    };
    let Some(end) = byte_offset.checked_add(byte_len) else {
        return NAPI_INVALID_ARG;
    };
    if end > source.length() {
        return NAPI_INVALID_ARG;
    }
    let destination =
        Uint8Array::new_with_byte_offset_and_length(memory_buffer, guest_ptr, byte_len);
    destination.set(&source.subarray(byte_offset, end), 0);
    NAPI_OK
}

pub(crate) fn copy_memory_bytes_to_reference(
    env: SnapiEnv,
    reference_id: u32,
    memory_buffer: &JsValue,
    guest_ptr: u32,
    byte_len: u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(reference) = state.agent.references.get(&reference_id) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = reference.strong.clone().or_else(|| {
        reference
            .weak
            .as_ref()
            .and_then(WeakRef::deref)
            .map(Into::into)
    }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(destination) = value_byte_view(&value) else {
        return NAPI_INVALID_ARG;
    };
    if byte_len > destination.length() {
        return NAPI_INVALID_ARG;
    }
    let source = Uint8Array::new_with_byte_offset_and_length(memory_buffer, guest_ptr, byte_len);
    destination.subarray(0, byte_len).set(&source, 0);
    NAPI_OK
}

pub(crate) fn copy_reference_bytes_to_memory(
    env: SnapiEnv,
    reference_id: u32,
    memory_buffer: &JsValue,
    guest_ptr: u32,
    byte_len: u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(reference) = state.agent.references.get(&reference_id) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = reference.strong.clone().or_else(|| {
        reference
            .weak
            .as_ref()
            .and_then(WeakRef::deref)
            .map(Into::into)
    }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(source) = value_byte_view(&value) else {
        return NAPI_INVALID_ARG;
    };
    if byte_len > source.length() {
        return NAPI_INVALID_ARG;
    }
    let destination =
        Uint8Array::new_with_byte_offset_and_length(memory_buffer, guest_ptr, byte_len);
    destination.set(&source.subarray(0, byte_len), 0);
    NAPI_OK
}

pub(crate) fn copy_memory_range_to_reference(
    env: SnapiEnv,
    reference_id: u32,
    memory_buffer: &JsValue,
    guest_ptr: u32,
    byte_offset: u32,
    byte_len: u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(reference) = state.agent.references.get(&reference_id) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = reference.strong.as_ref() else {
        return NAPI_INVALID_ARG;
    };
    let Some(destination) = value_byte_view(value) else {
        return NAPI_INVALID_ARG;
    };
    let Some(end) = byte_offset.checked_add(byte_len) else {
        return NAPI_INVALID_ARG;
    };
    if end > destination.length() {
        return NAPI_INVALID_ARG;
    }
    let source = Uint8Array::new_with_byte_offset_and_length(memory_buffer, guest_ptr, byte_len);
    destination.subarray(byte_offset, end).set(&source, 0);
    NAPI_OK
}

unsafe fn put_value(env: SnapiEnv, out: *mut u32, value: JsValue) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let id = state.agent.insert(value);
    unsafe { write(out, id) }.map_or_else(|e| e, |_| NAPI_OK)
}

/// `put_value` for a value known to be a primitive.
unsafe fn put_primitive(env: SnapiEnv, out: *mut u32, value: JsValue) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let id = state.agent.insert_primitive(value);
    unsafe { write(out, id) }.map_or_else(|e| e, |_| NAPI_OK)
}

// Entry points for the JS backend's guest layer, which reads names and
// strings straight from guest memory into JS values: they skip the C string
// and host buffer round trips of the shared `snapi_bridge_*` ABI.

pub(crate) unsafe fn host_js_value(env: SnapiEnv, id: u32) -> Result<JsValue, i32> {
    let state = unsafe { env_mut(env) }?;
    state.agent.get(id).cloned().ok_or(NAPI_INVALID_ARG)
}

pub(crate) unsafe fn host_js_put_primitive(env: SnapiEnv, value: JsValue, out: *mut u32) -> i32 {
    unsafe { put_primitive(env, out, value) }
}

pub(crate) unsafe fn host_js_set_named_property(
    env: SnapiEnv,
    obj: u32,
    key: &JsValue,
    value: u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let (Some(obj), Some(value)) = (state.agent.get(obj), state.agent.get(value)) else {
        return NAPI_INVALID_ARG;
    };
    match Reflect::set(obj, key, value) {
        Ok(_) => NAPI_OK,
        Err(e) => {
            state.last_exception = Some(e);
            NAPI_PENDING_EXCEPTION
        }
    }
}

pub(crate) unsafe fn host_js_get_named_property(
    env: SnapiEnv,
    obj: u32,
    key: &JsValue,
    out: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = state.agent.get(obj) else {
        return NAPI_INVALID_ARG;
    };
    if !wasmer_napi_is_object_like(value) {
        return NAPI_OBJECT_EXPECTED;
    }
    unsafe {
        reflect_op(env, out, |s| {
            Reflect::get(s.agent.get(obj).ok_or(JsValue::NULL)?, key)
        })
    }
}

pub(crate) unsafe fn host_js_has_named_property(
    env: SnapiEnv,
    obj_id: u32,
    key: &JsValue,
    result: *mut i32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(object) = state.agent.get(obj_id) else {
        return NAPI_INVALID_ARG;
    };
    match Reflect::has(object, key) {
        Ok(value) => {
            unsafe { write(result, i32::from(value)) }.map_or_else(|err| err, |()| NAPI_OK)
        }
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}

fn js_string(value: &JsValue) -> Result<String, JsValue> {
    if let Some(value) = value.as_string() {
        return Ok(value);
    }
    Ok(wasmer_napi_string(value)?.as_string().unwrap_or_default())
}

fn is_array_index_key(value: &str) -> bool {
    if value.is_empty() || (value.len() > 1 && value.starts_with('0')) {
        return false;
    }
    value
        .parse::<u32>()
        .is_ok_and(|index| index != u32::MAX && index.to_string() == value)
}

fn napi_typeof(value: &JsValue) -> i32 {
    // napi_valuetype: undefined, null, boolean, number, string, symbol,
    // object, function, external, bigint. One host call instead of a chain
    // of wasm-bindgen tests (whose string test copied the whole string).
    wasmer_napi_typeof(value)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_init() -> i32 {
    NAPI_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_create_env(
    _version: i32,
    _guest_heap_ctx: *const c_void,
    webassembly_policy: u32,
    _resource_limits: u32,
    out: *mut SnapiEnv,
) -> i32 {
    let runtime_configured = RUNTIME_ENGINE_FLAGS
        .lock()
        .is_ok_and(|flags| flags.is_some());
    if out.is_null() || !runtime_configured {
        return NAPI_INVALID_ARG;
    }
    // Guest JavaScript runs in a host realm here, with the host's own
    // WebAssembly, which this backend cannot take away: refuse a restricted
    // env rather than create one that is not restricted.
    if webassembly_policy == crate::WasmPolicy::Restricted.bridge_code() {
        wasmer_napi_console_error(
            "the host-JS N-API backend cannot restrict WebAssembly (WasmPolicy::Restricted)",
        );
        return NAPI_GENERIC_FAILURE;
    }
    if webassembly_policy != crate::WasmPolicy::EnabledUnmetered.bridge_code() {
        return NAPI_INVALID_ARG;
    }
    if !wasmer_napi_can_create_global_context() {
        wasmer_napi_console_error(
            "Native Worker realm lease already consumed; start a fresh Worker",
        );
        return NAPI_GENERIC_FAILURE;
    }
    let env = Box::new(HostJsEnv::new());
    env.live_env_addr.set((&*env as *const HostJsEnv) as usize);
    unsafe { out.write(Box::into_raw(env).cast::<SnapiEnvState>()) };
    NAPI_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_create_env_with_options(
    version: i32,
    _total_memory: u64,
    _constrained_memory: u64,
    _young: u32,
    _old: u32,
    _code: u32,
    _stack: u32,
    guest_heap_ctx: *const c_void,
    webassembly_policy: u32,
    resource_limits: u32,
    out: *mut SnapiEnv,
) -> i32 {
    unsafe {
        snapi_bridge_unofficial_create_env(
            version,
            guest_heap_ctx,
            webassembly_policy,
            resource_limits,
            out,
        )
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_release_env(env: SnapiEnv) -> i32 {
    if env.is_null() {
        return NAPI_INVALID_ARG;
    }
    // Guest code is running: bridge calls below it may still use this env.
    if unsafe { snapi_bridge_unofficial_env_release_refused(env) } != 0 {
        return NAPI_INVALID_ARG;
    }
    let mut state = unsafe { Box::from_raw(env.cast::<HostJsEnv>()) };
    state.live_env_addr.set(0);
    state.stop_promise_reject_listener();
    PROMISE_REJECT_OWNER.with(|owner| {
        if owner.get() == env as usize {
            owner.set(0);
        }
    });
    wasmer_napi_release_global_context(&state.global_context);
    // JS dispatch slots are now empty, so dropping the environment can free all
    // Rust closures immediately, even when JavaScript keeps their wrappers.
    drop(state);
    NAPI_OK
}

/// Nonzero while guest code runs on this thread, called into by any env:
/// releasing an env is refused meanwhile (see `GUEST_CALL_DEPTH`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_env_release_refused(_env: SnapiEnv) -> i32 {
    i32::from(GUEST_CALL_DEPTH.with(Cell::get) != 0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_release_env_with_loop(
    env: SnapiEnv,
    _loop_id: u32,
) -> i32 {
    unsafe { snapi_bridge_unofficial_release_env(env) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_free_buffer(data: *mut c_void) {
    if !data.is_null() {
        BUFFER_ALLOCS.with(|allocs| {
            allocs.borrow_mut().remove(&(data as usize));
        });
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_undefined(env: SnapiEnv, out: *mut u32) -> i32 {
    unsafe { put_primitive(env, out, JsValue::UNDEFINED) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_null(env: SnapiEnv, out: *mut u32) -> i32 {
    unsafe { put_primitive(env, out, JsValue::NULL) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_boolean(env: SnapiEnv, value: i32, out: *mut u32) -> i32 {
    unsafe { put_primitive(env, out, JsValue::from_bool(value != 0)) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_global(env: SnapiEnv, out: *mut u32) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    // The current realm's key, so get_realm finds that realm again.
    let global = match state.current_realm() {
        Some(realm) => wasmer_napi_realm_global(realm),
        None => wasmer_napi_global_context_scope(&state.global_context),
    };
    let id = state.agent.insert(global);
    unsafe { write(out, id) }.map_or_else(|error| error, |()| NAPI_OK)
}

unsafe fn create_string(
    env: SnapiEnv,
    ptr: *const u8,
    len: u32,
    out: *mut u32,
    latin1: bool,
) -> i32 {
    let Ok(raw) = (unsafe { bytes_with_auto_length(ptr, len) }) else {
        return NAPI_INVALID_ARG;
    };
    let value = if latin1 {
        raw.iter().map(|b| char::from(*b)).collect::<String>()
    } else {
        String::from_utf8_lossy(raw).into_owned()
    };
    unsafe { put_primitive(env, out, JsValue::from_str(&value)) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_create_string_utf8(
    env: SnapiEnv,
    ptr: *const i8,
    len: u32,
    out: *mut u32,
) -> i32 {
    unsafe { create_string(env, ptr.cast(), len, out, false) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_create_string_latin1(
    env: SnapiEnv,
    ptr: *const i8,
    len: u32,
    out: *mut u32,
) -> i32 {
    unsafe { create_string(env, ptr.cast(), len, out, true) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_create_string_utf16(
    env: SnapiEnv,
    ptr: *const u16,
    len: u32,
    out: *mut u32,
) -> i32 {
    let raw = if ptr.is_null() && len != 0 {
        return NAPI_INVALID_ARG;
    } else if len == 0 {
        &[]
    } else {
        unsafe { slice::from_raw_parts(ptr, len as usize) }
    };
    unsafe { put_primitive(env, out, JsValue::from_str(&String::from_utf16_lossy(raw))) }
}

unsafe fn read_string_bytes(
    env: SnapiEnv,
    id: u32,
    buf: *mut u8,
    size: usize,
    result: *mut usize,
    latin1: bool,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = state.agent.get(id) else {
        return NAPI_INVALID_ARG;
    };
    let Some(text) = value.as_string() else {
        return NAPI_STRING_EXPECTED;
    };
    let encoded = if latin1 {
        text.chars().map(|c| c as u32 as u8).collect()
    } else {
        text.into_bytes()
    };
    if unsafe { write(result, encoded.len()) }.is_err() {
        return NAPI_INVALID_ARG;
    }
    if !buf.is_null() && size != 0 {
        let count = encoded.len().min(size.saturating_sub(1));
        unsafe {
            ptr::copy_nonoverlapping(encoded.as_ptr(), buf, count);
            buf.add(count).write(0);
        }
        unsafe { result.write(count) };
    }
    NAPI_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_value_string_utf8(
    env: SnapiEnv,
    id: u32,
    buf: *mut i8,
    size: usize,
    result: *mut usize,
) -> i32 {
    unsafe { read_string_bytes(env, id, buf.cast(), size, result, false) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_value_string_latin1(
    env: SnapiEnv,
    id: u32,
    buf: *mut i8,
    size: usize,
    result: *mut usize,
) -> i32 {
    unsafe { read_string_bytes(env, id, buf.cast(), size, result, true) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_value_string_utf16(
    env: SnapiEnv,
    id: u32,
    buf: *mut u16,
    size: usize,
    result: *mut usize,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(text) = state.agent.get(id).and_then(JsValue::as_string) else {
        return NAPI_STRING_EXPECTED;
    };
    let encoded: Vec<u16> = text.encode_utf16().collect();
    if unsafe { write(result, encoded.len()) }.is_err() {
        return NAPI_INVALID_ARG;
    }
    if !buf.is_null() && size != 0 {
        let count = encoded.len().min(size.saturating_sub(1));
        unsafe {
            ptr::copy_nonoverlapping(encoded.as_ptr(), buf, count);
            buf.add(count).write(0);
            result.write(count);
        }
    }
    NAPI_OK
}

macro_rules! create_number {
    ($name:ident, $ty:ty) => {
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(env: SnapiEnv, value: $ty, out: *mut u32) -> i32 {
            unsafe { put_primitive(env, out, JsValue::from_f64(value as f64)) }
        }
    };
}
create_number!(snapi_bridge_create_int32, i32);
create_number!(snapi_bridge_create_uint32, u32);
create_number!(snapi_bridge_create_int64, i64);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_create_double(
    env: SnapiEnv,
    value: f64,
    out: *mut u32,
) -> i32 {
    unsafe { put_primitive(env, out, JsValue::from_f64(value)) }
}

// Node's conversions: `v8::Value::Uint32Value`/`Int32Value` wrap modulo 2^32,
// `IntegerValue` saturates, and Node maps non-finite values to zero for all.
fn number_to_uint32(value: f64) -> u32 {
    if value.is_finite() {
        value.trunc().rem_euclid(4_294_967_296.0) as u32
    } else {
        0
    }
}

fn number_to_int32(value: f64) -> i32 {
    number_to_uint32(value) as i32
}

fn number_to_int64(value: f64) -> i64 {
    if value.is_finite() { value as i64 } else { 0 }
}

macro_rules! read_number {
    ($name:ident, $ty:ty, $convert:expr) => {
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(env: SnapiEnv, id: u32, out: *mut $ty) -> i32 {
            let Ok(state) = (unsafe { env_mut(env) }) else {
                return NAPI_INVALID_ARG;
            };
            let Some(value) = state.agent.get(id) else {
                return NAPI_INVALID_ARG;
            };
            let Some(value) = value.as_f64() else {
                return NAPI_NUMBER_EXPECTED;
            };
            unsafe { write(out, $convert(value)) }.map_or_else(|e| e, |_| NAPI_OK)
        }
    };
}
read_number!(snapi_bridge_get_value_int32, i32, number_to_int32);
read_number!(snapi_bridge_get_value_uint32, u32, number_to_uint32);
read_number!(snapi_bridge_get_value_int64, i64, number_to_int64);
read_number!(snapi_bridge_get_value_double, f64, |value: f64| value);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_value_bool(env: SnapiEnv, id: u32, out: *mut i32) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = state.agent.get(id).and_then(JsValue::as_bool) else {
        return NAPI_INVALID_ARG;
    };
    unsafe { write(out, i32::from(value)) }.map_or_else(|e| e, |_| NAPI_OK)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_create_object(env: SnapiEnv, out: *mut u32) -> i32 {
    unsafe { put_value(env, out, Object::new().into()) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_create_array(env: SnapiEnv, out: *mut u32) -> i32 {
    unsafe { put_value(env, out, Array::new().into()) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_create_array_with_length(
    env: SnapiEnv,
    len: u32,
    out: *mut u32,
) -> i32 {
    unsafe { put_value(env, out, Array::new_with_length(len).into()) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_typeof(env: SnapiEnv, id: u32, out: *mut i32) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = state.agent.get(id) else {
        return NAPI_INVALID_ARG;
    };
    let typ = if state.agent.externals.contains_key(&id) {
        8 // napi_external
    } else {
        napi_typeof(value)
    };
    unsafe { write(out, typ) }.map_or_else(|e| e, |_| NAPI_OK)
}

macro_rules! type_test {
    ($name:ident, $test:expr) => {
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(env: SnapiEnv, id: u32, out: *mut i32) -> i32 {
            let Ok(state) = (unsafe { env_mut(env) }) else {
                return NAPI_INVALID_ARG;
            };
            let Some(value) = state.agent.get(id) else {
                return NAPI_INVALID_ARG;
            };
            unsafe { write(out, i32::from(($test)(value))) }.map_or_else(|e| e, |_| NAPI_OK)
        }
    };
}
type_test!(snapi_bridge_is_array, |v: &JsValue| wasmer_napi_is_array(v));
type_test!(snapi_bridge_is_error, |v: &JsValue| v
    .is_instance_of::<Error>());
type_test!(snapi_bridge_is_arraybuffer, |v: &JsValue| {
    wasmer_napi_is_arraybuffer(v)
});
type_test!(
    snapi_bridge_is_typedarray,
    |v: &JsValue| wasmer_napi_typed_array_kind(v) >= 0
);
type_test!(snapi_bridge_is_dataview, |v: &JsValue| {
    wasmer_napi_is_dataview(v)
});
type_test!(snapi_bridge_is_date, |v: &JsValue| v
    .is_instance_of::<Date>());
type_test!(snapi_bridge_is_promise, |v: &JsValue| v
    .is_instance_of::<Promise>());
// A Buffer is recognised through the calling environment's Buffer, so this
// test needs the environment's context and cannot use `type_test!`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_is_buffer(env: SnapiEnv, id: u32, out: *mut i32) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = state.agent.get(id) else {
        return NAPI_INVALID_ARG;
    };
    let is_buffer = wasmer_napi_is_buffer(&state.global_context, value);
    unsafe { write(out, i32::from(is_buffer)) }.map_or_else(|e| e, |_| NAPI_OK)
}

unsafe fn reflect_op(
    env: SnapiEnv,
    out: *mut u32,
    f: impl FnOnce(&mut HostJsEnv) -> Result<JsValue, JsValue>,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    match f(state) {
        Ok(value) => {
            let id = state.agent.insert(value);
            unsafe { write(out, id) }.map_or_else(|e| e, |_| NAPI_OK)
        }
        Err(err) => {
            state.last_exception = Some(err);
            NAPI_PENDING_EXCEPTION
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_set_property(
    env: SnapiEnv,
    obj: u32,
    key: u32,
    value: u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let (Some(obj), Some(key), Some(value)) = (
        state.agent.get(obj),
        state.agent.get(key),
        state.agent.get(value),
    ) else {
        return NAPI_INVALID_ARG;
    };
    match Reflect::set(obj, key, value) {
        Ok(_) => NAPI_OK,
        Err(e) => {
            state.last_exception = Some(e);
            NAPI_PENDING_EXCEPTION
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_property(
    env: SnapiEnv,
    obj: u32,
    key: u32,
    out: *mut u32,
) -> i32 {
    unsafe {
        reflect_op(env, out, |s| {
            Reflect::get(
                s.agent.get(obj).ok_or(JsValue::NULL)?,
                s.agent.get(key).ok_or(JsValue::NULL)?,
            )
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_set_named_property(
    env: SnapiEnv,
    obj: u32,
    name: *const i8,
    value: u32,
) -> i32 {
    let Ok(name) = (unsafe { cstr(name) }) else {
        return NAPI_INVALID_ARG;
    };
    unsafe { host_js_set_named_property(env, obj, &JsValue::from_str(&name), value) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_named_property(
    env: SnapiEnv,
    obj: u32,
    name: *const i8,
    out: *mut u32,
) -> i32 {
    let Ok(name) = (unsafe { cstr(name) }) else {
        return NAPI_INVALID_ARG;
    };
    unsafe { host_js_get_named_property(env, obj, &JsValue::from_str(&name), out) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_set_element(
    env: SnapiEnv,
    obj: u32,
    index: u32,
    value: u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let (Some(obj), Some(value)) = (state.agent.get(obj), state.agent.get(value)) else {
        return NAPI_INVALID_ARG;
    };
    match Reflect::set(obj, &JsValue::from_f64(index as f64), value) {
        Ok(_) => NAPI_OK,
        Err(e) => {
            state.last_exception = Some(e);
            NAPI_PENDING_EXCEPTION
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_element(
    env: SnapiEnv,
    obj: u32,
    index: u32,
    out: *mut u32,
) -> i32 {
    unsafe {
        reflect_op(env, out, |s| {
            Reflect::get(
                s.agent.get(obj).ok_or(JsValue::NULL)?,
                &JsValue::from_f64(index as f64),
            )
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_array_length(
    env: SnapiEnv,
    id: u32,
    out: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = state.agent.get(id) else {
        return NAPI_INVALID_ARG;
    };
    // A Proxy around an array runs its `get` trap here, which can throw.
    match wasmer_napi_array_length(value) {
        Ok(length) if length < 0.0 => NAPI_ARRAY_EXPECTED,
        Ok(length) => unsafe { write(out, length as u32) }.map_or_else(|e| e, |_| NAPI_OK),
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_property_names(
    env: SnapiEnv,
    id: u32,
    out: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = state.agent.get(id) else {
        return NAPI_INVALID_ARG;
    };
    // As in Node, null and undefined have no properties; a Proxy's ownKeys
    // trap can throw.
    if value.is_null() || value.is_undefined() {
        return NAPI_OBJECT_EXPECTED;
    }
    match wasmer_napi_own_keys(value) {
        Ok(keys) => {
            let id = state.agent.insert(keys);
            unsafe { write(out, id) }.map_or_else(|e| e, |_| NAPI_OK)
        }
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_strict_equals(
    env: SnapiEnv,
    a: u32,
    b: u32,
    out: *mut i32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let (Some(a), Some(b)) = (state.agent.get(a), state.agent.get(b)) else {
        return NAPI_INVALID_ARG;
    };
    unsafe { write(out, i32::from(a == b)) }.map_or_else(|e| e, |_| NAPI_OK)
}

unsafe fn create_error(env: SnapiEnv, code: u32, message: u32, out: *mut u32, kind: u8) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let message = state
        .agent
        .get(message)
        .and_then(|value| js_string(value).ok())
        .unwrap_or_default();
    let value: JsValue = match kind {
        1 => TypeError::new(&message).into(),
        2 => js_sys::RangeError::new(&message).into(),
        _ => Error::new(&message).into(),
    };
    if code != 0
        && let Some(code) = state.agent.get(code)
    {
        let _ = Reflect::set(&value, &JsValue::from_str("code"), code);
    }
    let id = state.agent.insert(value);
    unsafe { write(out, id) }.map_or_else(|e| e, |_| NAPI_OK)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_create_error(
    e: SnapiEnv,
    c: u32,
    m: u32,
    o: *mut u32,
) -> i32 {
    unsafe { create_error(e, c, m, o, 0) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_create_type_error(
    e: SnapiEnv,
    c: u32,
    m: u32,
    o: *mut u32,
) -> i32 {
    unsafe { create_error(e, c, m, o, 1) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_create_range_error(
    e: SnapiEnv,
    c: u32,
    m: u32,
    o: *mut u32,
) -> i32 {
    unsafe { create_error(e, c, m, o, 2) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_throw(env: SnapiEnv, id: u32) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = state.agent.get(id).cloned() else {
        return NAPI_INVALID_ARG;
    };
    state.last_exception = Some(value);
    NAPI_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_is_exception_pending(env: SnapiEnv, out: *mut i32) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    unsafe { write(out, i32::from(state.last_exception.is_some())) }.map_or_else(|e| e, |_| NAPI_OK)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_and_clear_last_exception(
    env: SnapiEnv,
    out: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let value = state.last_exception.take().unwrap_or(JsValue::UNDEFINED);
    let id = state.agent.insert(value);
    unsafe { write(out, id) }.map_or_else(|e| e, |_| NAPI_OK)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_call_function(
    env: SnapiEnv,
    recv: u32,
    func: u32,
    argc: u32,
    argv: *const u32,
    out: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(function) = state
        .agent
        .get(func)
        .and_then(|v| v.dyn_ref::<Function>())
        .cloned()
    else {
        return NAPI_FUNCTION_EXPECTED;
    };
    let this = state.agent.get(recv).cloned().unwrap_or(JsValue::UNDEFINED);
    let ids = if argv.is_null() && argc != 0 {
        return NAPI_INVALID_ARG;
    } else if argc == 0 {
        &[]
    } else {
        unsafe { slice::from_raw_parts(argv, argc as usize) }
    };
    let args = Array::new();
    for id in ids {
        let Some(value) = state.agent.get(*id) else {
            return NAPI_INVALID_ARG;
        };
        args.push(value);
    }
    match function.apply(&this, &args) {
        Ok(value) => {
            let id = state.agent.insert(value);
            unsafe { write(out, id) }.map_or_else(|e| e, |_| NAPI_OK)
        }
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_new_instance(
    env: SnapiEnv,
    ctor: u32,
    argc: u32,
    argv: *const u32,
    out: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(ctor) = state
        .agent
        .get(ctor)
        .and_then(|v| v.dyn_ref::<Function>())
        .cloned()
    else {
        return NAPI_FUNCTION_EXPECTED;
    };
    let ids = if argv.is_null() && argc != 0 {
        return NAPI_INVALID_ARG;
    } else if argc == 0 {
        &[]
    } else {
        unsafe { slice::from_raw_parts(argv, argc as usize) }
    };
    let args = Array::new();
    for id in ids {
        let Some(v) = state.agent.get(*id) else {
            return NAPI_INVALID_ARG;
        };
        args.push(v);
    }
    match wasmer_napi_new(&ctor, &args) {
        Ok(value) => {
            let id = state.agent.insert(value);
            unsafe { write(out, id) }.map_or_else(|e| e, |_| NAPI_OK)
        }
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_run_script(env: SnapiEnv, script: u32, out: *mut u32) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(source) = state.agent.get(script).and_then(JsValue::as_string) else {
        return NAPI_STRING_EXPECTED;
    };
    // napi_run_script executes in the current realm's context, the env's own
    // when none is entered. Evaluating with js_sys::eval here would instead
    // target the Wasmer worker's real global realm, allowing Node bootstrap
    // code from one N-API environment to mutate the SDK scheduler and leak
    // state into every other environment hosted by that worker.
    let context = state
        .current_realm()
        .cloned()
        .unwrap_or_else(|| state.global_context.clone());
    match wasmer_napi_context_eval(&context, &source) {
        Ok(value) => {
            let id = state.agent.insert(value);
            unsafe { write(out, id) }.map_or_else(|e| e, |_| NAPI_OK)
        }
        Err(e) => {
            state.last_exception = Some(e);
            NAPI_PENDING_EXCEPTION
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_create_promise(
    env: SnapiEnv,
    deferred_out: *mut u32,
    out: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let resolve_slot = std::rc::Rc::new(RefCell::new(None));
    let reject_slot = std::rc::Rc::new(RefCell::new(None));
    let rs = resolve_slot.clone();
    let rj = reject_slot.clone();
    let promise = Promise::new(&mut |resolve, reject| {
        *rs.borrow_mut() = Some(resolve);
        *rj.borrow_mut() = Some(reject);
    });
    let deferred = state.agent.next_deferred;
    state.agent.next_deferred = deferred.saturating_add(1);
    state.agent.deferreds.insert(
        deferred,
        Deferred {
            resolve: resolve_slot.borrow_mut().take().unwrap(),
            reject: reject_slot.borrow_mut().take().unwrap(),
        },
    );
    let id = state.agent.insert(promise.into());
    if unsafe { write(deferred_out, deferred) }.is_err() || unsafe { write(out, id) }.is_err() {
        NAPI_INVALID_ARG
    } else {
        NAPI_OK
    }
}

unsafe fn settle(env: SnapiEnv, deferred: u32, value: u32, reject: bool) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(d) = state.agent.deferreds.remove(&deferred) else {
        return NAPI_INVALID_ARG;
    };
    let Some(v) = state.agent.get(value) else {
        return NAPI_INVALID_ARG;
    };
    let result = if reject {
        d.reject.call1(&JsValue::UNDEFINED, v)
    } else {
        d.resolve.call1(&JsValue::UNDEFINED, v)
    };
    match result {
        Ok(_) => NAPI_OK,
        Err(e) => {
            state.last_exception = Some(e);
            NAPI_PENDING_EXCEPTION
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_resolve_deferred(e: SnapiEnv, d: u32, v: u32) -> i32 {
    unsafe { settle(e, d, v, false) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_reject_deferred(e: SnapiEnv, d: u32, v: u32) -> i32 {
    unsafe { settle(e, d, v, true) }
}

unsafe fn create_bytes_value(
    env: SnapiEnv,
    bytes: Vec<u8>,
    out: *mut u32,
    data_out: *mut u64,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let array = Uint8Array::from(bytes.as_slice());
    let value = wasmer_napi_buffer_view(&state.global_context, &array.buffer(), 0, array.length());
    if !data_out.is_null() {
        let host = store_bytes(bytes);
        unsafe { data_out.write(host) }
    }
    let id = state.agent.insert(value);
    unsafe { write(out, id) }.map_or_else(|e| e, |_| NAPI_OK)
}

pub(crate) fn create_guest_buffer_view(
    env: SnapiEnv,
    memory_buffer: &JsValue,
    byte_offset: u32,
    byte_length: u32,
    out: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let view = wasmer_napi_buffer_view(
        &state.global_context,
        memory_buffer,
        byte_offset,
        byte_length,
    );
    let id = state.agent.insert(view);
    unsafe { write(out, id) }.map_or_else(|e| e, |_| NAPI_OK)
}

/// A JS-owned Uint8Array holding a copy of guest bytes (no guest memory
/// backs or mirrors it): unofficial_napi_create_uint8array_copy.
pub(crate) fn create_uint8array_copy(
    env: SnapiEnv,
    memory_buffer: &JsValue,
    byte_offset: u32,
    length: u32,
    out: *mut u32,
) -> i32 {
    match wasmer_napi_uint8array_copy(memory_buffer, byte_offset, length) {
        Ok(value) => unsafe { put_value(env, out, value) },
        Err(error) => {
            let Ok(state) = (unsafe { env_mut(env) }) else {
                return NAPI_INVALID_ARG;
            };
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}

pub(crate) fn create_guest_typedarray_view(
    env: SnapiEnv,
    memory_buffer: &JsValue,
    typ: i32,
    byte_offset: u32,
    length: u32,
    out: *mut u32,
) -> i32 {
    match wasmer_napi_typed_array(typ, memory_buffer, byte_offset, length) {
        Ok(value) => unsafe { put_value(env, out, value) },
        Err(error) => {
            let Ok(state) = (unsafe { env_mut(env) }) else {
                return NAPI_INVALID_ARG;
            };
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_create_arraybuffer(e: SnapiEnv, n: u32, o: *mut u32) -> i32 {
    unsafe { put_value(e, o, ArrayBuffer::new(n).into()) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_create_buffer(
    e: SnapiEnv,
    n: u32,
    d: *mut u64,
    o: *mut u32,
) -> i32 {
    unsafe { create_bytes_value(e, vec![0; n as usize], o, d) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_create_buffer_copy(
    e: SnapiEnv,
    n: u32,
    s: *const u8,
    d: *mut u64,
    o: *mut u32,
) -> i32 {
    let Ok(b) = (unsafe { bytes(s, n as usize) }) else {
        return NAPI_INVALID_ARG;
    };
    unsafe { create_bytes_value(e, b.to_vec(), o, d) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_snapshot_value_bytes(
    env: SnapiEnv,
    id: u32,
    data: *mut u64,
    len: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = state.agent.get(id) else {
        return NAPI_INVALID_ARG;
    };
    let Some(bytes) = value_bytes(value) else {
        return NAPI_INVALID_ARG;
    };
    let n = bytes.len() as u32;
    let p = store_bytes(bytes);
    if unsafe { write(data, p) }.is_err() || unsafe { write(len, n) }.is_err() {
        NAPI_INVALID_ARG
    } else {
        NAPI_OK
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_overwrite_value_bytes(
    env: SnapiEnv,
    id: u32,
    data: *const c_void,
    len: u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = state.agent.get(id) else {
        return NAPI_INVALID_ARG;
    };
    let Ok(bytes) = (unsafe { bytes(data.cast(), len as usize) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(view) = value_byte_view(value) else {
        return NAPI_INVALID_ARG;
    };
    if len > view.length() {
        return NAPI_INVALID_ARG;
    }
    view.subarray(0, len).copy_from(bytes);
    NAPI_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_buffer_info(
    e: SnapiEnv,
    id: u32,
    d: *mut u64,
    l: *mut u32,
    t: *mut u64,
) -> i32 {
    let status = unsafe { snapi_bridge_snapshot_value_bytes(e, id, d, l) };
    if status == NAPI_OK && !t.is_null() {
        let token = unsafe { env_mut(e) }
            .ok()
            .and_then(|state| state.agent.backing_store_token(id))
            .unwrap_or(id as u64);
        unsafe { t.write(token) }
    }
    status
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_backing_store_token(
    env: SnapiEnv,
    id: u32,
    token_out: *mut u64,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(token) = state.agent.backing_store_token(id) else {
        return NAPI_INVALID_ARG;
    };
    unsafe { write(token_out, token) }.map_or_else(|err| err, |()| NAPI_OK)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_arraybuffer_info(
    e: SnapiEnv,
    id: u32,
    d: *mut u64,
    l: *mut u32,
    t: *mut u64,
) -> i32 {
    unsafe { snapi_bridge_get_buffer_info(e, id, d, l, t) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_create_reference(
    env: SnapiEnv,
    value: u32,
    count: u32,
    out: *mut u32,
) -> i32 {
    let Ok(s) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = s.agent.get(value).cloned() else {
        return NAPI_INVALID_ARG;
    };
    let (strong, weak) = if count == 0 && (value.is_object() || value.is_function()) {
        let object: Object = value.unchecked_into();
        (None, Some(WeakRef::new(&object)))
    } else {
        (Some(value), None)
    };
    let id = s.agent.next_reference;
    s.agent.next_reference = id.saturating_add(1);
    s.agent.references.insert(
        id,
        Reference {
            strong,
            weak,
            count,
        },
    );
    unsafe { write(out, id) }.map_or_else(|e| e, |_| NAPI_OK)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_delete_reference(e: SnapiEnv, id: u32) -> i32 {
    let Ok(s) = (unsafe { env_mut(e) }) else {
        return NAPI_INVALID_ARG;
    };
    if s.agent.references.remove(&id).is_some() {
        NAPI_OK
    } else {
        NAPI_INVALID_ARG
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_reference_ref(e: SnapiEnv, id: u32, o: *mut u32) -> i32 {
    let Ok(s) = (unsafe { env_mut(e) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(r) = s.agent.references.get_mut(&id) else {
        return NAPI_INVALID_ARG;
    };
    if r.count == 0 && r.strong.is_none() {
        r.strong = r.weak.as_ref().and_then(WeakRef::deref).map(Into::into);
        r.weak = None;
    }
    r.count = r.count.saturating_add(1);
    unsafe { write(o, r.count) }.map_or_else(|e| e, |_| NAPI_OK)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_reference_unref(e: SnapiEnv, id: u32, o: *mut u32) -> i32 {
    let Ok(s) = (unsafe { env_mut(e) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(r) = s.agent.references.get_mut(&id) else {
        return NAPI_INVALID_ARG;
    };
    r.count = r.count.saturating_sub(1);
    if r.count == 0
        && let Some(value) = r.strong.take()
    {
        if value.is_object() || value.is_function() {
            let object: Object = value.unchecked_into();
            r.weak = Some(WeakRef::new(&object));
        } else {
            // JavaScript cannot weak-reference primitives. Keeping the copied
            // scalar here does not retain an object graph.
            r.strong = Some(value);
        }
    }
    unsafe { write(o, r.count) }.map_or_else(|e| e, |_| NAPI_OK)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_reference_value(
    e: SnapiEnv,
    id: u32,
    o: *mut u32,
) -> i32 {
    let Ok(s) = (unsafe { env_mut(e) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(r) = s.agent.references.get(&id) else {
        return NAPI_INVALID_ARG;
    };
    let value = r
        .strong
        .clone()
        .or_else(|| r.weak.as_ref().and_then(WeakRef::deref).map(Into::into));
    let value_id = value.map(|value| s.agent.insert(value)).unwrap_or(0);
    unsafe { write(o, value_id) }.map_or_else(|e| e, |_| NAPI_OK)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_overwrite_reference_bytes(
    env: SnapiEnv,
    reference_id: u32,
    data: *const c_void,
    len: u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(reference) = state.agent.references.get(&reference_id) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = reference.strong.clone().or_else(|| {
        reference
            .weak
            .as_ref()
            .and_then(WeakRef::deref)
            .map(Into::into)
    }) else {
        return NAPI_INVALID_ARG;
    };
    let Ok(bytes) = (unsafe { bytes(data.cast(), len as usize) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(view) = value_byte_view(&value) else {
        return NAPI_INVALID_ARG;
    };
    if len > view.length() {
        return NAPI_INVALID_ARG;
    }
    view.subarray(0, len).copy_from(bytes);
    NAPI_OK
}

#[cfg(not(test))]
unsafe extern "C" {
    fn snapi_host_invoke_wasm_callback(
        ctx: *mut c_void,
        guest_env: u32,
        wasm_fn: u32,
        arg: u32,
    ) -> u32;
    fn snapi_host_invoke_wasm_finalizer(
        ctx: *mut c_void,
        guest_env: u32,
        wasm_fn: u32,
        data: u32,
        hint: u32,
    ) -> u32;
}
// Tests run Rust closures in place of guest callbacks and finalizers.
#[cfg(test)]
use tests::{snapi_host_invoke_wasm_callback, snapi_host_invoke_wasm_finalizer};

thread_local! {
    // The bridge is captured when this thread's module loads and never changes.
    static HAS_NATIVE_REALM: bool = wasmer_napi_has_native_realm();
}

fn has_native_realm() -> bool {
    HAS_NATIVE_REALM.with(|has| *has)
}

/// Runs guest code a drain enters (a deferred callback or a finalizer) rather
/// than a JavaScript call; a native Worker realm brackets it like one.
fn call_guest_from_drain<R>(call: impl FnOnce() -> R) -> R {
    if !has_native_realm() {
        return call_guest(call);
    }
    wasmer_napi_native_realm_enter();
    let result = call_guest(call);
    wasmer_napi_native_realm_leave();
    result
}

unsafe fn drain_guest_finalizers(env: SnapiEnv, force: bool) -> i32 {
    loop {
        let (record, callback_ctx, value_frame, realm_depth) = {
            let Ok(state) = (unsafe { env_mut(env) }) else {
                return NAPI_INVALID_ARG;
            };
            let Some(record) = state.agent.take_ready_guest_finalizer(force) else {
                return NAPI_OK;
            };
            let value_frame = state.agent.open_value_frame();
            // Finalizers run in the env's own realm.
            let realm_depth = state.enter_callback(None);
            (
                record,
                state.agent.active_callback_ctx,
                value_frame,
                realm_depth,
            )
        };
        let result = unsafe {
            call_guest_from_drain(|| {
                snapi_host_invoke_wasm_finalizer(
                    callback_ctx,
                    record.guest_env,
                    record.wasm_fn_ptr,
                    record.data,
                    record.hint,
                )
            })
        };
        let Ok(state) = (unsafe { env_mut(env) }) else {
            return NAPI_INVALID_ARG;
        };
        state.leave_callback(realm_depth);
        state.agent.close_value_frame(value_frame);
        if result == CALLBACK_DEFERRED {
            // Callback admission can defer after collection has been reported.
            // Keep that record ready without needing another GC notification.
            // A forced drain took it without a report, so it isn't ready.
            if !force {
                state.agent.guest_finalizer_queue.retry(record.id);
            }
            state.agent.push_guest_finalizer(record);
            return NAPI_OK;
        }
        if let Some(wrap_id) = record.wrap_id {
            state.agent.wraps.remove(&wrap_id);
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_alloc_cb_reg_id(e: SnapiEnv) -> u32 {
    let Ok(s) = (unsafe { env_mut(e) }) else {
        return 0;
    };
    let id = s.next_callback;
    s.next_callback = id.saturating_add(1);
    id
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_register_callback(
    e: SnapiEnv,
    id: u32,
    g: u32,
    f: u32,
    d: u64,
) {
    if let Ok(s) = unsafe { env_mut(e) } {
        s.callback_regs.insert(
            id,
            CallbackReg {
                guest_env: g,
                wasm_fn_ptr: f,
                data: d,
            },
        );
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_swap_active_callback_ctx(
    e: SnapiEnv,
    c: *mut c_void,
) -> *mut c_void {
    let Ok(s) = (unsafe { env_mut(e) }) else {
        return ptr::null_mut();
    };
    std::mem::replace(&mut s.agent.active_callback_ctx, c)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_create_function(
    env: SnapiEnv,
    name: *const i8,
    len: u32,
    reg: u32,
    out: *mut u32,
) -> i32 {
    let function_name = if name.is_null() {
        String::new()
    } else {
        let raw = unsafe { bytes_with_auto_length(name.cast(), len) }.unwrap_or_default();
        String::from_utf8_lossy(raw).into_owned()
    };
    let Ok(s) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(registration) = s.callback_regs.get(&reg).copied() else {
        return NAPI_INVALID_ARG;
    };
    let live_env_addr = s.live_env_addr.clone();
    let callback_name = function_name.clone();
    // The function belongs to the current realm. Its JS wrapper holds that
    // realm's context and passes it in on every call; the closure must not
    // capture it, since the env keeps every closure for its whole life.
    let closure = Closure::wrap(Box::new(
        move |this: JsValue,
              args: Array,
              new_target: JsValue,
              realm: JsValue|
              -> Result<JsValue, JsValue> {
            let env_addr = live_env_addr.get();
            if env_addr == 0 {
                wasmer_napi_console_error(&format!(
                    "[wasmer-napi-callback] released env callback={callback_name}"
                ));
                return Ok(JsValue::UNDEFINED);
            }
            let env = env_addr as SnapiEnv;
            // Do not keep a mutable environment borrow across the guest callback:
            // invoking JavaScript from that callback may recursively enter this
            // same trampoline.
            let (value_frame, cb, callback_ctx, realm_depth) = {
                let Ok(state) = (unsafe { env_mut(env) }) else {
                    wasmer_napi_console_error(&format!(
                        "[wasmer-napi-callback] invalid env callback={callback_name}"
                    ));
                    return Ok(JsValue::UNDEFINED);
                };
                let value_frame = state.agent.open_value_frame();
                let mut ids = Vec::with_capacity(args.length() as usize);
                for v in args.iter() {
                    ids.push(state.agent.insert(v));
                }
                let this_value = state.agent.insert(this);
                let new_target = if new_target.is_undefined() {
                    0
                } else {
                    state.agent.insert(new_target)
                };
                let cb = state.agent.next_cbinfo;
                state.agent.next_cbinfo = cb.saturating_add(1);
                state.agent.callback_infos.insert(
                    cb,
                    CallbackInfo {
                        args: ids,
                        this_value,
                        new_target,
                        data: registration.data,
                    },
                );
                let realm = (!realm.is_undefined()).then_some(realm);
                let realm_depth = state.enter_callback(realm);
                (
                    value_frame,
                    cb,
                    state.agent.active_callback_ctx,
                    realm_depth,
                )
            };
            if callback_ctx.is_null() {
                wasmer_napi_console_error(&format!(
                    "[wasmer-napi-callback] missing context callback={callback_name}"
                ));
            }
            let result = unsafe {
                call_guest(|| {
                    snapi_host_invoke_wasm_callback(
                        callback_ctx,
                        registration.guest_env,
                        registration.wasm_fn_ptr,
                        cb,
                    )
                })
            };
            let Ok(state) = (unsafe { env_mut(env) }) else {
                return Ok(JsValue::UNDEFINED);
            };
            if result == CALLBACK_DEFERRED {
                let realm = state.leave_callback(realm_depth);
                let resolve_slot = Rc::new(RefCell::new(None));
                let reject_slot = Rc::new(RefCell::new(None));
                let rs = resolve_slot.clone();
                let rj = reject_slot.clone();
                let promise = Promise::new(&mut |resolve, reject| {
                    *rs.borrow_mut() = Some(resolve);
                    *rj.borrow_mut() = Some(reject);
                });
                state.agent.pending_callbacks.push_back(PendingCallback {
                    registration,
                    cbinfo: cb,
                    value_frame,
                    realm,
                    resolve: resolve_slot.borrow_mut().take().unwrap(),
                    reject: reject_slot.borrow_mut().take().unwrap(),
                });
                return Ok(promise.into());
            }
            state.leave_callback(realm_depth);
            let error = state.last_exception.take();
            let result_value = state.agent.get(result).cloned();
            if result_value.is_none() && result != 0 {
                wasmer_napi_console_error(&format!(
                    "[wasmer-napi-callback] invalid result callback={callback_name} handle={result} guest_env={} wasm_fn={} value_slots={} free_slots={} scope_depth={}",
                    registration.guest_env,
                    registration.wasm_fn_ptr,
                    state.agent.values.len(),
                    state.agent.value_free_slots.len(),
                    state.agent.value_frames.len(),
                ));
            }
            let result = result_value.unwrap_or(JsValue::UNDEFINED);
            state.agent.callback_infos.remove(&cb);
            state.agent.close_value_frame(value_frame);
            // wasm-bindgen throws an Err once this closure has returned and
            // dropped what it owns. throw_val here would skip those
            // destructors and leak the arguments' externref slots.
            error.map_or(Ok(result), Err)
        },
    ) as Box<CallbackFn>);
    let undefined = JsValue::UNDEFINED;
    let realm = s.current_realm().unwrap_or(&undefined);
    let function = wasmer_napi_make_callback(
        &s.global_context,
        closure.as_ref().unchecked_ref(),
        realm,
        &function_name,
    );
    s.closures.push(closure);
    let id = s.agent.insert(function.into());
    unsafe { write(out, id) }.map_or_else(|e| e, |_| NAPI_OK)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_drain_pending_callbacks(env: SnapiEnv) -> i32 {
    loop {
        let (mut pending, callback_ctx, realm_depth) = {
            let Ok(state) = (unsafe { env_mut(env) }) else {
                return NAPI_INVALID_ARG;
            };
            let Some(mut pending) = state.agent.pending_callbacks.pop_front() else {
                return unsafe { drain_guest_finalizers(env, false) };
            };
            // A deferred callback still runs in its function's realm.
            let realm_depth = state.enter_callback(pending.realm.take());
            (pending, state.agent.active_callback_ctx, realm_depth)
        };

        let result = unsafe {
            call_guest_from_drain(|| {
                snapi_host_invoke_wasm_callback(
                    callback_ctx,
                    pending.registration.guest_env,
                    pending.registration.wasm_fn_ptr,
                    pending.cbinfo,
                )
            })
        };
        let (error, result) = {
            let Ok(state) = (unsafe { env_mut(env) }) else {
                return NAPI_INVALID_ARG;
            };
            if result == CALLBACK_DEFERRED {
                pending.realm = state.leave_callback(realm_depth);
                state.agent.pending_callbacks.push_front(pending);
                return NAPI_OK;
            }
            state.leave_callback(realm_depth);
            let error = state.last_exception.take();
            let result = state
                .agent
                .get(result)
                .cloned()
                .unwrap_or(JsValue::UNDEFINED);
            state.agent.callback_infos.remove(&pending.cbinfo);
            state.agent.close_value_frame(pending.value_frame);
            (error, result)
        };
        let settled = if let Some(error) = error {
            pending.reject.call1(&JsValue::UNDEFINED, &error)
        } else {
            pending.resolve.call1(&JsValue::UNDEFINED, &result)
        };
        if let Err(error) = settled {
            let Ok(state) = (unsafe { env_mut(env) }) else {
                return NAPI_INVALID_ARG;
            };
            state.last_exception = Some(error);
            return NAPI_PENDING_EXCEPTION;
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_drain_all_guest_finalizers(env: SnapiEnv) -> i32 {
    unsafe { drain_guest_finalizers(env, true) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_register_guest_buffer_finalizer(
    env: SnapiEnv,
    value_id: u32,
    guest_ptr: u32,
    recyclable: i32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = state.agent.get(value_id).cloned() else {
        return NAPI_INVALID_ARG;
    };
    if !value.is_object() && !value.is_function() {
        return NAPI_INVALID_ARG;
    }
    let agent = &mut state.agent;
    let Some(id) = agent.guest_buffer_finalizer_queue.register(&value) else {
        return NAPI_GENERIC_FAILURE;
    };
    agent
        .guest_buffer_finalizer_indices
        .insert(id, agent.guest_buffer_finalizers.len());
    agent.guest_buffer_finalizers.push(GuestBufferFinalizer {
        id,
        handle_id: value_id,
        guest_ptr,
        recyclable: recyclable != 0,
    });
    NAPI_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_take_ready_guest_buffer_finalizer(
    env: SnapiEnv,
    force: i32,
    handle_id_out: *mut u32,
    guest_ptr_out: *mut u32,
    recyclable_out: *mut i32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(record) = state.agent.take_ready_guest_buffer_finalizer(force != 0) else {
        return 1;
    };
    if unsafe { write(handle_id_out, record.handle_id) }.is_err()
        || unsafe { write(guest_ptr_out, record.guest_ptr) }.is_err()
        || unsafe { write(recyclable_out, i32::from(record.recyclable)) }.is_err()
    {
        return NAPI_INVALID_ARG;
    }
    NAPI_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_cb_info(
    e: SnapiEnv,
    id: u32,
    argc: *mut u32,
    argv: *mut u32,
    max: u32,
    this_out: *mut u32,
    data: *mut u64,
) -> i32 {
    let Ok(s) = (unsafe { env_mut(e) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(info) = s.agent.callback_infos.get(&id) else {
        return NAPI_INVALID_ARG;
    };
    let requested = if argc.is_null() {
        max
    } else {
        unsafe { argc.read() }.min(max)
    };
    let actual = info.args.len() as u32;
    let n = actual.min(requested);
    let (this_value, data_value) = (info.this_value, info.data);
    if !argv.is_null() {
        unsafe { ptr::copy_nonoverlapping(info.args.as_ptr(), argv, n as usize) }
        // Slots past the actual arguments hold undefined; one id serves them all.
        if n < requested {
            let undefined = s.agent.insert_primitive(JsValue::UNDEFINED);
            for i in n..requested {
                unsafe { argv.add(i as usize).write(undefined) }
            }
        }
    }
    if !argc.is_null() {
        unsafe { argc.write(actual) }
    }
    if !this_out.is_null() {
        unsafe { this_out.write(this_value) }
    }
    if !data.is_null() {
        unsafe { data.write(data_value) }
    }
    NAPI_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_set_instance_data(e: SnapiEnv, d: u64) -> i32 {
    let Ok(s) = (unsafe { env_mut(e) }) else {
        return NAPI_INVALID_ARG;
    };
    s.instance_data = d;
    NAPI_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_instance_data(e: SnapiEnv, d: *mut u64) -> i32 {
    let Ok(s) = (unsafe { env_mut(e) }) else {
        return NAPI_INVALID_ARG;
    };
    unsafe { write(d, s.instance_data) }.map_or_else(|e| e, |_| NAPI_OK)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_wrap(e: SnapiEnv, o: u32, d: u64, r: *mut u32) -> i32 {
    let Ok(s) = (unsafe { env_mut(e) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(wrap_id) = s.agent.wrap_id(o, true) else {
        return NAPI_INVALID_ARG;
    };
    s.agent.wraps.insert(wrap_id, d);
    if r.is_null() {
        NAPI_OK
    } else {
        unsafe { snapi_bridge_create_reference(e, o, 0, r) }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unwrap(e: SnapiEnv, o: u32, d: *mut u64) -> i32 {
    let Ok(s) = (unsafe { env_mut(e) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(wrap_id) = s.agent.wrap_id(o, false) else {
        return NAPI_INVALID_ARG;
    };
    let Some(v) = s.agent.wraps.get(&wrap_id).copied() else {
        return NAPI_INVALID_ARG;
    };
    unsafe { write(d, v) }.map_or_else(|e| e, |_| NAPI_OK)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_remove_wrap(e: SnapiEnv, o: u32, d: *mut u64) -> i32 {
    let Ok(s) = (unsafe { env_mut(e) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(wrap_id) = s.agent.wrap_id(o, false) else {
        return NAPI_INVALID_ARG;
    };
    let Some(v) = s.agent.wraps.remove(&wrap_id) else {
        return NAPI_INVALID_ARG;
    };
    if let Some(id) = s.agent.wrap_finalizers.get(&wrap_id).copied() {
        s.agent.remove_guest_finalizer(id);
    }
    unsafe { write(d, v) }.map_or_else(|e| e, |_| NAPI_OK)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_type_tag_object(e: SnapiEnv, o: u32, l: u64, u: u64) -> i32 {
    let Ok(s) = (unsafe { env_mut(e) }) else {
        return NAPI_INVALID_ARG;
    };
    s.agent.type_tags.insert(o, (l, u));
    NAPI_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_check_object_type_tag(
    e: SnapiEnv,
    o: u32,
    l: u64,
    u: u64,
    r: *mut i32,
) -> i32 {
    let Ok(s) = (unsafe { env_mut(e) }) else {
        return NAPI_INVALID_ARG;
    };
    unsafe { write(r, i32::from(s.agent.type_tags.get(&o) == Some(&(l, u)))) }
        .map_or_else(|e| e, |_| NAPI_OK)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_event_loop_checkpoint(
    _env: SnapiEnv,
    _mode: i32,
    _has_runnable_work: i32,
    checkpoint_state: *mut u32,
) -> i32 {
    if has_jspi() {
        let _ = unsafe {
            write(
                checkpoint_state,
                u32::from(wasmer_napi_has_pending_provider_work()),
            )
        };
        NAPI_OK
    } else {
        NAPI_GENERIC_FAILURE
    }
}
// ABI-complete placeholders. These deliberately return napi_generic_failure
// until their host-JS semantics are implemented; keeping the symbols local
// prevents wasm-bindgen output from acquiring raw C imports.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_collect_garbage(env: SnapiEnv) -> i32 {
    let _ = env;
    NAPI_GENERIC_FAILURE
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_memory_pressure(env: SnapiEnv, level: i32) -> i32 {
    let _ = env;
    // A level outside unofficial_napi_memory_pressure_level (0 to 2) is
    // napi_invalid_arg, as on the native providers.
    if !(0..=2).contains(&level) {
        return NAPI_INVALID_ARG;
    }
    NAPI_GENERIC_FAILURE
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_set_prepare_stack_trace_callback(
    env: SnapiEnv,
    callback_id: u32,
) -> i32 {
    let _ = (env, callback_id);
    NAPI_GENERIC_FAILURE
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_cancel_terminate_execution(env: SnapiEnv) -> i32 {
    let _ = env;
    NAPI_GENERIC_FAILURE
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_request_interrupt(
    env: SnapiEnv,
    guest_env: u32,
    wasm_fn_ptr: u32,
    data: u32,
) -> i32 {
    let _ = (env, guest_env, wasm_fn_ptr, data);
    NAPI_GENERIC_FAILURE
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_set_promise_hooks(
    env: SnapiEnv,
    init_callback_id: u32,
    before_callback_id: u32,
    after_callback_id: u32,
    resolve_callback_id: u32,
) -> i32 {
    let _ = (
        env,
        init_callback_id,
        before_callback_id,
        after_callback_id,
        resolve_callback_id,
    );
    NAPI_GENERIC_FAILURE
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_get_promise_details(
    env: SnapiEnv,
    promise_id: u32,
    state_out: *mut i32,
    result_out: *mut u32,
    has_result_out: *mut i32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(promise) = state.agent.get(promise_id).cloned() else {
        return NAPI_INVALID_ARG;
    };
    if !promise.is_instance_of::<Promise>() {
        return NAPI_INVALID_ARG;
    }
    let details = wasmer_napi_get_promise_details(&promise);
    let promise_state = details.get(0).as_f64().unwrap_or(0.0) as i32;
    let has_result = details.get(2).as_bool().unwrap_or(false);
    if !state_out.is_null() && unsafe { write(state_out, promise_state) }.is_err() {
        return NAPI_INVALID_ARG;
    }
    if !has_result_out.is_null() && unsafe { write(has_result_out, i32::from(has_result)) }.is_err()
    {
        return NAPI_INVALID_ARG;
    }
    if has_result && !result_out.is_null() {
        let result_id = state.agent.insert(details.get(1));
        if unsafe { write(result_out, result_id) }.is_err() {
            return NAPI_INVALID_ARG;
        }
    }
    NAPI_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_get_proxy_details(
    env: SnapiEnv,
    proxy_id: u32,
    target_out: *mut u32,
    handler_out: *mut u32,
) -> i32 {
    let _ = (env, proxy_id, target_out, handler_out);
    NAPI_GENERIC_FAILURE
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_preview_entries(
    env: SnapiEnv,
    value_id: u32,
    entries_out: *mut u32,
    is_key_value_out: *mut i32,
) -> i32 {
    let _ = (env, value_id, entries_out, is_key_value_out);
    NAPI_GENERIC_FAILURE
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_get_call_sites(
    env: SnapiEnv,
    frames: u32,
    callsites_out: *mut u32,
) -> i32 {
    let _ = (env, frames, callsites_out);
    NAPI_GENERIC_FAILURE
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_arraybuffer_view_has_buffer(
    env: SnapiEnv,
    value_id: u32,
    result_out: *mut i32,
) -> i32 {
    let _ = (env, value_id, result_out);
    NAPI_GENERIC_FAILURE
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_get_constructor_name(
    env: SnapiEnv,
    value_id: u32,
    name_out: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    // As V8: only an object, a function included, has a constructor name.
    let Some(value) = state.agent.get(value_id) else {
        return NAPI_INVALID_ARG;
    };
    if !value.is_object() && !value.is_function() {
        return NAPI_INVALID_ARG;
    }
    let name = wasmer_napi_constructor_name(value);
    unsafe { put_primitive(env, name_out, JsValue::from_str(&name)) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_create_private_symbol(
    env: SnapiEnv,
    str_ptr: *const i8,
    wasm_length: u32,
    out_id: *mut u32,
) -> i32 {
    let description = if str_ptr.is_null() {
        JsValue::UNDEFINED
    } else {
        let Ok(raw) = (unsafe { bytes_with_auto_length(str_ptr.cast(), wasm_length) }) else {
            return NAPI_INVALID_ARG;
        };
        JsValue::from_str(&String::from_utf8_lossy(raw))
    };
    unsafe { put_value(env, out_id, wasmer_napi_symbol(&description)) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_get_continuation_preserved_embedder_data(
    env: SnapiEnv,
    out_id: *mut u32,
) -> i32 {
    let _ = (env, out_id);
    NAPI_GENERIC_FAILURE
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_set_continuation_preserved_embedder_data(
    env: SnapiEnv,
    value_id: u32,
) -> i32 {
    let _ = (env, value_id);
    NAPI_GENERIC_FAILURE
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_attach_env(
    env: SnapiEnv,
    fatal_callback_id: u32,
    oom_callback_id: u32,
    accepted_hooks_out: *mut u64,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    if state.agent.embedder_hooks_attached || accepted_hooks_out.is_null() {
        return NAPI_INVALID_ARG;
    }
    let _ = (fatal_callback_id, oom_callback_id);
    // JavaScript-hosted execution already runs on the host event loop, and the
    // browser/Node host owns fatal JavaScript and OOM handling. Accept the same
    // single attachment transition while reporting that no guest callback can
    // be invoked as a native provider function pointer.
    state.agent.embedder_hooks_attached = true;
    unsafe { accepted_hooks_out.write(0) };
    NAPI_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_stop_execution(env: SnapiEnv) -> i32 {
    unsafe { snapi_bridge_unofficial_terminate_execution(env) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_terminate_execution(env: SnapiEnv) -> i32 {
    let _ = env;
    NAPI_GENERIC_FAILURE
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_enqueue_microtask(
    env: SnapiEnv,
    callback_id: u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(callback) = state
        .agent
        .get(callback_id)
        .and_then(|value| value.dyn_ref::<Function>())
        .cloned()
    else {
        return NAPI_FUNCTION_EXPECTED;
    };
    wasmer_napi_enqueue_microtask(&callback);
    NAPI_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_set_promise_reject_callback(
    env: SnapiEnv,
    callback_id: u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    // As V8: no callback is an invalid argument, not a way to remove one.
    let Some(callback) = state.agent.get(callback_id) else {
        return NAPI_INVALID_ARG;
    };
    let Some(callback) = callback.dyn_ref::<Function>().cloned() else {
        return NAPI_FUNCTION_EXPECTED;
    };
    // Another env hears this thread's rejections: as for V8's envs other than
    // the principal one, the callback is accepted and never called.
    let owner = PROMISE_REJECT_OWNER.with(Cell::get);
    if owner != 0 && owner != env as usize {
        return NAPI_OK;
    }
    // A host that tells of no rejections keeps the callback set before.
    let Some(remove) = wasmer_napi_listen_promise_rejections(&callback) else {
        return NAPI_GENERIC_FAILURE;
    };
    state.stop_promise_reject_listener();
    state.promise_reject_listener = Some(remove);
    PROMISE_REJECT_OWNER.with(|cell| cell.set(env as usize));
    NAPI_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_define_lazy_data_properties(
    env: SnapiEnv,
    object_id: u32,
    names_id: u32,
    initializer_id: u32,
    attributes: i32,
) -> i32 {
    let (object, names, initializer) = {
        let Ok(state) = (unsafe { env_mut(env) }) else {
            return NAPI_INVALID_ARG;
        };
        if attributes & !7 != 0 {
            return NAPI_INVALID_ARG;
        }
        let (Some(object), Some(names), Some(initializer)) = (
            state.agent.get(object_id).cloned(),
            state.agent.get(names_id).cloned(),
            state.agent.get(initializer_id).cloned(),
        ) else {
            return NAPI_INVALID_ARG;
        };
        (object, names, initializer)
    };
    // Names getters and Proxy traps can enter the guest. Keep no environment
    // borrow across the JavaScript call.
    match wasmer_napi_define_lazy_data_properties(&object, &names, &initializer, attributes) {
        Ok(status) => status,
        Err(error) => {
            if let Ok(state) = unsafe { env_mut(env) } {
                state.last_exception = Some(error);
            }
            NAPI_PENDING_EXCEPTION
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_is_lazy_data_property(
    env: SnapiEnv,
    object_id: u32,
    key_id: u32,
    result_out: *mut i32,
) -> i32 {
    if unsafe { write(result_out, 0) }.is_err() {
        return NAPI_INVALID_ARG;
    }
    let (object, key) = {
        let Ok(state) = (unsafe { env_mut(env) }) else {
            return NAPI_INVALID_ARG;
        };
        let (Some(object), Some(key)) = (
            state.agent.get(object_id).cloned(),
            state.agent.get(key_id).cloned(),
        ) else {
            return NAPI_INVALID_ARG;
        };
        if !object.is_object() && !object.is_function() {
            return NAPI_OBJECT_EXPECTED;
        }
        if !key.is_string() && !key.is_symbol() {
            return NAPI_NAME_EXPECTED;
        }
        (object, key)
    };
    match wasmer_napi_is_lazy_data_property(&object, &key) {
        Ok(lazy) => {
            unsafe { write(result_out, i32::from(lazy)) }.map_or_else(|status| status, |()| NAPI_OK)
        }
        Err(error) => {
            if let Ok(state) = unsafe { env_mut(env) } {
                state.last_exception = Some(error);
            }
            NAPI_PENDING_EXCEPTION
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_get_own_non_index_properties(
    env: SnapiEnv,
    value_id: u32,
    filter_bits: u32,
    out_id: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = state.agent.get(value_id).cloned() else {
        return NAPI_INVALID_ARG;
    };
    if !value.is_object() && !value.is_function() {
        return NAPI_OBJECT_EXPECTED;
    }

    let object = Object::from(value);
    let keys = match Reflect::own_keys(&object) {
        Ok(keys) => keys,
        Err(error) => {
            state.last_exception = Some(error);
            return NAPI_PENDING_EXCEPTION;
        }
    };
    let filtered = Array::new();
    for key in keys.iter() {
        if key.is_symbol() {
            if filter_bits & 16 != 0 {
                continue;
            }
        } else if let Some(text) = key.as_string() {
            if filter_bits & 8 != 0 || is_array_index_key(&text) {
                continue;
            }
        } else {
            continue;
        }

        if filter_bits & 7 != 0 {
            let descriptor = match Reflect::get_own_property_descriptor(&object, &key) {
                Ok(descriptor) => descriptor,
                Err(error) => {
                    state.last_exception = Some(error);
                    return NAPI_PENDING_EXCEPTION;
                }
            };
            if descriptor.is_undefined() {
                continue;
            }
            if filter_bits & 1 != 0
                && wasmer_napi_property_writable(&object, &key, &descriptor).as_bool()
                    == Some(false)
            {
                continue;
            }
            if filter_bits & 2 != 0
                && !Reflect::get(&descriptor, &JsValue::from_str("enumerable"))
                    .is_ok_and(|value| value.is_truthy())
            {
                continue;
            }
            if filter_bits & 4 != 0
                && !Reflect::get(&descriptor, &JsValue::from_str("configurable"))
                    .is_ok_and(|value| value.is_truthy())
            {
                continue;
            }
        }
        filtered.push(&key);
    }

    let id = state.agent.insert(filtered.into());
    unsafe { write(out_id, id) }.map_or_else(|error| error, |()| NAPI_OK)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_get_hash_seed(
    env: SnapiEnv,
    hash_seed_out: *mut u64,
) -> i32 {
    let _ = (env, hash_seed_out);
    NAPI_GENERIC_FAILURE
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_get_error_metadata(
    env: SnapiEnv,
    error_id: u32,
    mode: i32,
    source_line_out: *mut u32,
    script_resource_name_out: *mut u32,
    stderr_line_out: *mut u32,
    thrown_at_out: *mut u32,
    line_number_out: *mut i32,
    start_column_out: *mut i32,
    end_column_out: *mut i32,
) -> i32 {
    let _ = (
        env,
        error_id,
        mode,
        source_line_out,
        script_resource_name_out,
        stderr_line_out,
        thrown_at_out,
        line_number_out,
        start_column_out,
        end_column_out,
    );
    NAPI_GENERIC_FAILURE
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_configure_source_maps(
    env: SnapiEnv,
    enabled: i32,
    callback_id: u32,
) -> i32 {
    let _ = (env, enabled, callback_id);
    NAPI_GENERIC_FAILURE
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_preserve_error_source_message(
    env: SnapiEnv,
    error_id: u32,
) -> i32 {
    let _ = (env, error_id);
    NAPI_GENERIC_FAILURE
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_mark_promise_as_handled(
    env: SnapiEnv,
    promise_id: u32,
) -> i32 {
    let _ = (env, promise_id);
    NAPI_GENERIC_FAILURE
}

fn host_heap_sizes() -> (u64, u64, u64, bool) {
    fn metric(memory: &JsValue, name: &str) -> u64 {
        Reflect::get(memory, &JsValue::from_str(name))
            .ok()
            .and_then(|value| value.as_f64())
            .filter(|value| value.is_finite() && *value >= 0.0)
            .map(|value| value.min(u64::MAX as f64) as u64)
            .unwrap_or(0)
    }

    let global = js_sys::global();
    let memory = Reflect::get(&global, &JsValue::from_str("performance"))
        .ok()
        .and_then(|performance| Reflect::get(&performance, &JsValue::from_str("memory")).ok())
        .unwrap_or(JsValue::UNDEFINED);
    let used = metric(&memory, "usedJSHeapSize");
    let total = metric(&memory, "totalJSHeapSize").max(used);
    // `performance.memory` is Chromium-specific. When the host does not expose
    // it, report an unknown-but-nonzero ceiling instead of zero: Node consumers
    // interpret zero as an exhausted heap and may terminate healthy workers.
    let limit = metric(&memory, "jsHeapSizeLimit")
        .max(total)
        .max(u64::from(u32::MAX));
    (
        total,
        used,
        limit,
        !memory.is_undefined() && !memory.is_null(),
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_get_heap_statistics(
    env: SnapiEnv,
    stats_out: *mut SnapiUnofficialHeapStatistics,
) -> i32 {
    if stats_out.is_null() || (unsafe { env_mut(env) }).is_err() {
        return NAPI_INVALID_ARG;
    }
    let requested = unsafe { &*stats_out };
    if requested.size < std::mem::size_of::<SnapiUnofficialHeapStatistics>() as u32
        || requested.version != 1
    {
        return NAPI_INVALID_ARG;
    }
    let output_size = requested.size;
    let (total, used, limit, measured) = host_heap_sizes();
    unsafe {
        ptr::write(
            stats_out,
            SnapiUnofficialHeapStatistics {
                size: output_size,
                version: 1,
                // The conservative ceiling is intentionally available even
                // when Chromium withholds `performance.memory`. Only mark the
                // host measurements valid when the host actually supplied
                // them, but always expose the nonzero ceiling we computed.
                valid_fields: (1 << 5)
                    | if measured {
                        (1 << 0) | (1 << 3) | (1 << 4)
                    } else {
                        0
                    },
                total_heap_size: total,
                total_heap_size_executable: 0,
                total_physical_size: 0,
                total_available_size: limit.saturating_sub(used),
                used_heap_size: used,
                heap_size_limit: limit,
                does_zap_garbage: 0,
                malloced_memory: 0,
                peak_malloced_memory: 0,
                number_of_native_contexts: 0,
                number_of_detached_contexts: 0,
                total_global_handles_size: 0,
                used_global_handles_size: 0,
                external_memory: 0,
                array_buffer_memory: 0,
            },
        );
    }
    NAPI_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_get_heap_space_statistics(
    env: SnapiEnv,
    stats_out: *mut SnapiUnofficialHeapSpaceStatistics,
    capacity: u32,
    count_out: *mut u32,
) -> i32 {
    if count_out.is_null()
        || (capacity > 0 && stats_out.is_null())
        || (unsafe { env_mut(env) }).is_err()
    {
        return NAPI_INVALID_ARG;
    }
    unsafe { ptr::write(count_out, 1) };
    if capacity == 0 {
        return NAPI_OK;
    }

    let (total, used, limit, _) = host_heap_sizes();
    let mut space_name = [0; 64];
    space_name[.."host_js".len()].copy_from_slice(b"host_js");
    unsafe {
        ptr::write(
            stats_out,
            SnapiUnofficialHeapSpaceStatistics {
                space_name,
                space_size: total,
                space_used_size: used,
                space_available_size: limit.saturating_sub(used),
                physical_space_size: total,
            },
        );
    }
    NAPI_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_get_heap_code_statistics(
    env: SnapiEnv,
    stats_out: *mut SnapiUnofficialHeapCodeStatistics,
) -> i32 {
    if stats_out.is_null() || (unsafe { env_mut(env) }).is_err() {
        return NAPI_INVALID_ARG;
    }
    unsafe {
        ptr::write(
            stats_out,
            SnapiUnofficialHeapCodeStatistics {
                code_and_metadata_size: 0,
                bytecode_and_metadata_size: 0,
                external_script_source_size: 0,
                cpu_profiler_metadata_size: 0,
            },
        );
    }
    NAPI_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_profile_start(
    env: SnapiEnv,
    kind: i32,
    result_out: *mut i32,
    profile_out: *mut u32,
) -> i32 {
    let _ = (env, kind, result_out, profile_out);
    NAPI_GENERIC_FAILURE
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_profile_stop(
    env: SnapiEnv,
    profile: u32,
    json_out: *mut u32,
) -> i32 {
    let _ = (env, profile, json_out);
    NAPI_GENERIC_FAILURE
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_take_heap_snapshot(
    env: SnapiEnv,
    expose_internals: i32,
    expose_numeric_values: i32,
    json_out: *mut u32,
) -> i32 {
    let _ = (env, expose_internals, expose_numeric_values, json_out);
    NAPI_GENERIC_FAILURE
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_structured_clone(
    env: SnapiEnv,
    value_id: u32,
    transfer_list_id: u32,
    out_id: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = state.agent.get(value_id).cloned() else {
        return NAPI_INVALID_ARG;
    };
    let transfer_list = if transfer_list_id == 0 {
        JsValue::UNDEFINED
    } else if let Some(value) = state.agent.get(transfer_list_id).cloned() {
        value
    } else {
        return NAPI_INVALID_ARG;
    };
    match wasmer_napi_structured_clone(&value, &transfer_list) {
        Ok(cloned) => {
            let id = state.agent.insert(cloned);
            unsafe { write(out_id, id) }.map_or_else(|error| error, |()| NAPI_OK)
        }
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_message_create(
    env: SnapiEnv,
    value_id: u32,
    _range_begin: u64,
    _range_end: u64,
    payload_out: *mut u32,
    in_range_out: *mut i32,
) -> i32 {
    // The host shares the value itself: nothing is charged, and its shared
    // buffers are host JavaScript memory, never a guest heap.
    if !in_range_out.is_null() {
        unsafe { in_range_out.write(0) };
    }
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = state.agent.get(value_id).cloned() else {
        return NAPI_INVALID_ARG;
    };
    let Some(payload) = next_serialized_message(wasmer_napi_message_scope()) else {
        return NAPI_GENERIC_FAILURE;
    };
    match wasmer_napi_share_message(&value, payload) {
        Ok(_) => match unsafe { write(payload_out, payload) } {
            Ok(()) => NAPI_OK,
            Err(error) => {
                wasmer_napi_release_message(payload);
                error
            }
        },
        Err(error) => {
            wasmer_napi_release_message(payload);
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_message_take(
    env: SnapiEnv,
    payload: u32,
    value_out: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        wasmer_napi_release_message(payload);
        return NAPI_INVALID_ARG;
    };
    let obtained = wasmer_napi_obtain_message(payload);
    wasmer_napi_release_message(payload);
    match obtained {
        Ok(value) => {
            let id = state.agent.insert(value);
            unsafe { write(value_out, id) }.map_or_else(|error| error, |()| NAPI_OK)
        }
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}

/// unofficial_napi_dispose_realm for a realm the embedder of a native Worker
/// realm made (createRealm): releases it, unless a scope or a callback still
/// runs in it. Other realms are left to the collector: not supported (9).
pub(crate) unsafe fn host_js_dispose_realm(env: SnapiEnv, id: u32) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(key) = state.agent.get(id).cloned() else {
        return NAPI_INVALID_ARG;
    };
    let context = wasmer_napi_realm_context(&state.realms, &key);
    if context.is_undefined() {
        return NAPI_INVALID_ARG;
    }
    if !wasmer_napi_is_native_frame(&context) {
        return NAPI_GENERIC_FAILURE;
    }
    if state
        .realm_stack
        .iter()
        .any(|entry| entry.realm.as_ref() == Some(&context))
    {
        return NAPI_GENERIC_FAILURE;
    }
    // Do not hold a borrow of the env during an embedder callback.
    let registry = state.realms.clone();
    wasmer_napi_discard_realm(&registry, &key, &context);
    NAPI_OK
}

#[unsafe(no_mangle)]
pub extern "C" fn snapi_bridge_unofficial_message_drop(payload: u32) {
    wasmer_napi_release_message(payload);
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_notify_datetime_configuration_change(
    env: SnapiEnv,
) -> i32 {
    let _ = env;
    NAPI_GENERIC_FAILURE
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_create_serdes_binding(
    env: SnapiEnv,
    out_id: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    match wasmer_napi_create_serdes_binding(&state.global_context) {
        Ok(binding) => {
            let id = state.agent.insert(binding);
            unsafe { write(out_id, id) }.map_or_else(|error| error, |()| NAPI_OK)
        }
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_contextify_contains_module_syntax(
    env: SnapiEnv,
    code_id: u32,
    filename_id: u32,
    resource_name_id: u32,
    cjs_var_in_scope: i32,
    result_out: *mut i32,
) -> i32 {
    let _ = (filename_id, resource_name_id);
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(source) = state.agent.get(code_id).and_then(JsValue::as_string) else {
        return NAPI_STRING_EXPECTED;
    };
    let params = Array::new();
    if cjs_var_in_scope != 0 {
        for name in ["exports", "require", "module", "__filename", "__dirname"] {
            params.push(&JsValue::from_str(name));
        }
    }
    let scope = wasmer_napi_global_context_scope(&state.global_context);
    let context_extensions = Array::new();
    let is_module = wasmer_napi_compile_function(&scope, &context_extensions, &params, &source, "")
        .is_err()
        && source.lines().any(|line| {
            let line = line.trim_start();
            line.starts_with("import ")
                || line.starts_with("import{")
                || line.starts_with("export ")
                || line.starts_with("export{")
        });
    unsafe { write(result_out, i32::from(is_module)) }.map_or_else(|err| err, |()| NAPI_OK)
}
/// Makes a realm, with a fresh global or over the sandbox `sandbox_id`, and
/// writes its key's value id (the sandbox, or the realm's global) to both
/// outs: the key's value id is the realm id. The other options have no effect
/// on host-JS realms, which share their intrinsics; the guest's create_realm
/// import refuses code generation restrictions before this call.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn snapi_bridge_unofficial_create_realm(
    env: SnapiEnv,
    sandbox_id: u32,
    name_id: u32,
    origin_id: u32,
    host_defined_option_id: u32,
    allow_code_gen_strings: i32,
    allow_code_gen_wasm: i32,
    own_microtask_queue: i32,
    realm_out: *mut u32,
    global_out: *mut u32,
) -> i32 {
    let _ = (
        name_id,
        origin_id,
        host_defined_option_id,
        allow_code_gen_strings,
        allow_code_gen_wasm,
        own_microtask_queue,
    );
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    if realm_out.is_null() {
        return NAPI_INVALID_ARG;
    }
    // A native Worker realm makes other realms only through its embedder
    // (createRealm), and never over a sandbox.
    if has_native_realm() && (sandbox_id != 0 || !wasmer_napi_native_realm_makes_realms()) {
        state.last_exception = Some(
            TypeError::new(
                "Secondary contexts are unsupported in a native Worker realm; start a fresh Worker",
            )
            .into(),
        );
        return NAPI_PENDING_EXCEPTION;
    }
    let sandbox = if sandbox_id == 0 {
        JsValue::NULL
    } else {
        let Some(value) = state.agent.get(sandbox_id).cloned() else {
            return NAPI_INVALID_ARG;
        };
        if !(value.is_object() || value.is_function()) {
            return NAPI_OBJECT_EXPECTED;
        }
        // A sandbox belongs to one realm. The env's own global is not a
        // realm's, so it may still be one, as with vm.createContext(globalThis).
        if !wasmer_napi_realm_context(&state.realms, &value).is_undefined() {
            return NAPI_INVALID_ARG;
        }
        value
    };
    let key = match wasmer_napi_create_realm_context(&state.realms, &sandbox) {
        Ok(key) => key,
        Err(error) => {
            state.last_exception = Some(error);
            return NAPI_PENDING_EXCEPTION;
        }
    };
    let id = state.agent.insert(key);
    if !global_out.is_null() {
        // Only a null out pointer makes write fail.
        let _ = unsafe { write(global_out, id) };
    }
    unsafe { write(realm_out, id) }.map_or_else(|err| err, |()| NAPI_OK)
}
/// Writes `value_id` when that value is a realm's global or sandbox, else 0.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_get_realm(
    env: SnapiEnv,
    value_id: u32,
    realm_out: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    if realm_out.is_null() {
        return NAPI_INVALID_ARG;
    }
    let Some(value) = state.agent.get(value_id) else {
        return NAPI_INVALID_ARG;
    };
    if !(value.is_object() || value.is_function()) {
        return NAPI_OBJECT_EXPECTED;
    }
    let is_realm = !wasmer_napi_realm_context(&state.realms, value).is_undefined();
    unsafe { write(realm_out, if is_realm { value_id } else { 0 }) }
        .map_or_else(|err| err, |()| NAPI_OK)
}
/// Makes the realm `realm_id` (0: the env's own) current until
/// snapi_bridge_unofficial_leave_realm closes the scope written to
/// `scope_out`. The scope holds the realm's context, which keeps it alive.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_enter_realm(
    env: SnapiEnv,
    realm_id: u32,
    scope_out: *mut u64,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    if scope_out.is_null() {
        return NAPI_INVALID_ARG;
    }
    let realm = if realm_id == 0 {
        None
    } else {
        match realm_context(state, realm_id) {
            Ok(context) => Some(context),
            Err(status) => return status,
        }
    };
    let token = state.next_realm_scope;
    state.next_realm_scope += 1;
    state.realm_stack.push(RealmEntry { token, realm });
    unsafe { scope_out.write(token) };
    NAPI_OK
}
/// Closes `scope` when it is the innermost entry of the realm stack: a scope
/// opened in the running callback (or outside any callback) with none nested
/// in it still open. Anything else changes nothing.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_leave_realm(env: SnapiEnv, scope: u64) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    // Callback entries have token 0, which no scope gets.
    if scope == 0 || state.realm_stack.last().map(|entry| entry.token) != Some(scope) {
        return NAPI_INVALID_ARG;
    }
    state.realm_stack.pop();
    NAPI_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_run_script(
    env: SnapiEnv,
    realm_id: u32,
    source_text_id: u32,
    source_bytecode_id: u32,
    filename_id: u32,
    line_offset: i32,
    column_offset: i32,
    timeout: i64,
    display_errors: i32,
    break_on_sigint: i32,
    break_on_first_line: i32,
    host_defined_option_id: u32,
    result_out: *mut u32,
) -> i32 {
    let _ = (
        source_bytecode_id,
        timeout,
        display_errors,
        break_on_sigint,
        break_on_first_line,
        host_defined_option_id,
    );
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let source = match host_js_source_for_shape(state, source_text_id, source_bytecode_id, 0) {
        Ok(source) => source,
        Err(status) => return status,
    };
    let context = match realm_context(state, realm_id) {
        Ok(context) => context,
        Err(status) => return status,
    };
    let filename = state
        .agent
        .get(filename_id)
        .and_then(JsValue::as_string)
        .unwrap_or_default();
    match wasmer_napi_context_run_script(&context, &source, &filename, line_offset, column_offset) {
        Ok(value) => {
            let id = state.agent.insert(value);
            unsafe { write(result_out, id) }.map_or_else(|err| err, |()| NAPI_OK)
        }
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_compile_function(
    env: SnapiEnv,
    realm_id: u32,
    source_text_id: u32,
    source_bytecode_id: u32,
    filename_id: u32,
    line_offset: i32,
    column_offset: i32,
    context_extensions_id: u32,
    params_id: u32,
    host_defined_option_id: u32,
    result_out: *mut u32,
) -> i32 {
    let _ = (line_offset, column_offset, host_defined_option_id);
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let source = match host_js_source_for_shape(state, source_text_id, source_bytecode_id, 1) {
        Ok(source) => source,
        Err(status) => return status,
    };
    let params = Array::new();
    if let Some(values) = state
        .agent
        .get(params_id)
        .filter(|value| Array::is_array(value))
    {
        for value in Array::from(values).iter() {
            match js_string(&value) {
                Ok(value) => {
                    params.push(&JsValue::from_str(&value));
                }
                Err(error) => {
                    state.last_exception = Some(error);
                    return NAPI_PENDING_EXCEPTION;
                }
            }
        }
    }
    let filename = state
        .agent
        .get(filename_id)
        .and_then(JsValue::as_string)
        .unwrap_or_default();
    let scope = match realm_scope(state, realm_id) {
        Ok(scope) => scope,
        Err(status) => return status,
    };
    let context_extensions = if context_extensions_id == 0 {
        Array::new()
    } else if let Some(value) = state.agent.get(context_extensions_id) {
        if value.is_null() || value.is_undefined() {
            Array::new()
        } else if Array::is_array(value) {
            Array::from(value)
        } else {
            return NAPI_ARRAY_EXPECTED;
        }
    } else {
        return NAPI_INVALID_ARG;
    };
    match wasmer_napi_compile_function(&scope, &context_extensions, &params, &source, &filename) {
        Ok(function) => {
            let result = Object::new();
            let _ = Reflect::set(
                &result,
                &JsValue::from_str("cachedDataRejected"),
                &JsValue::FALSE,
            );
            let _ = Reflect::set(
                &result,
                &JsValue::from_str("canParseAsESM"),
                &JsValue::FALSE,
            );
            let _ = Reflect::set(
                &result,
                &JsValue::from_str("sourceMapURL"),
                &JsValue::UNDEFINED,
            );
            let source_url = state
                .agent
                .get(filename_id)
                .cloned()
                .unwrap_or(JsValue::UNDEFINED);
            let _ = Reflect::set(&result, &JsValue::from_str("sourceURL"), &source_url);
            let _ = Reflect::set(&result, &JsValue::from_str("function"), function.as_ref());
            let id = state.agent.insert(result.into());
            unsafe { write(result_out, id) }.map_or_else(|err| err, |()| NAPI_OK)
        }
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_bytecode_open(
    env: SnapiEnv,
    realm_id: u32,
    source_text_id: u32,
    filename_id: u32,
    shape: i32,
    params_id: u32,
    host_defined_option_id: u32,
    line_offset: i32,
    column_offset: i32,
    cache_bytes: *const u8,
    cache_byte_length: usize,
    has_cache: u8,
    cache_policy: u8,
    bytecode_out: *mut u32,
    cache_rejected_out: *mut u8,
    can_parse_as_module_out: *mut u8,
) -> i32 {
    let _ = (host_defined_option_id, line_offset, column_offset);
    let _ = (cache_bytes, cache_byte_length);
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(source_value) = state.agent.get(source_text_id).cloned() else {
        return NAPI_INVALID_ARG;
    };
    let Some(source) = source_value.as_string() else {
        return NAPI_STRING_EXPECTED;
    };
    if cache_policy > 1 {
        return NAPI_INVALID_ARG;
    }
    if has_cache != 0 && cache_policy == 1 {
        let _ = unsafe { write(bytecode_out, 0) };
        let _ = unsafe { write(cache_rejected_out, 1) };
        let _ = unsafe { write(can_parse_as_module_out, 0) };
        return NAPI_OK;
    }
    let filename = state
        .agent
        .get(filename_id)
        .and_then(JsValue::as_string)
        .unwrap_or_default();
    let params = Array::new();
    if params_id != 0 {
        let Some(values) = state
            .agent
            .get(params_id)
            .filter(|value| Array::is_array(value))
        else {
            return NAPI_ARRAY_EXPECTED;
        };
        for value in Array::from(values).iter() {
            match js_string(&value) {
                Ok(value) => {
                    params.push(&JsValue::from_str(&value));
                }
                Err(error) => {
                    state.last_exception = Some(error);
                    return NAPI_PENDING_EXCEPTION;
                }
            }
        }
    }
    let scope = match realm_scope(state, realm_id) {
        Ok(scope) => scope,
        Err(status) => return status,
    };
    let context_extensions = Array::new();
    let compile_result = match shape {
        0 => wasmer_napi_validate_script(&source, &filename),
        1 => wasmer_napi_compile_function(&scope, &context_extensions, &params, &source, &filename)
            .map(|_| ()),
        2 => wasmer_napi_compile_module(&scope, &source, &filename).map(|_| ()),
        _ => return NAPI_INVALID_ARG,
    };
    if let Err(error) = compile_result {
        let can_parse_as_module =
            shape != 2 && wasmer_napi_compile_module(&scope, &source, &filename).is_ok();
        let _ = unsafe { write(cache_rejected_out, has_cache) };
        let _ = unsafe { write(can_parse_as_module_out, u8::from(can_parse_as_module)) };
        state.last_exception = Some(error);
        return NAPI_PENDING_EXCEPTION;
    }

    let bytecode = state.next_bytecode.max(1);
    state.next_bytecode = bytecode.wrapping_add(1).max(1);
    state.bytecodes.insert(
        bytecode,
        HostJsBytecode {
            source: source_value,
            shape,
        },
    );
    if let Err(error) = unsafe { write(bytecode_out, bytecode) } {
        state.bytecodes.remove(&bytecode);
        return error;
    }
    if let Err(error) = unsafe { write(cache_rejected_out, has_cache) } {
        state.bytecodes.remove(&bytecode);
        return error;
    }
    if let Err(error) = unsafe { write(can_parse_as_module_out, 0) } {
        state.bytecodes.remove(&bytecode);
        return error;
    }
    NAPI_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_bytecode_serialize(
    env: SnapiEnv,
    bytecode_id: u32,
    buffer_out: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    if !state.bytecodes.contains_key(&bytecode_id) {
        return NAPI_INVALID_ARG;
    }
    let id = state.agent.insert(Uint8Array::new_with_length(0).into());
    unsafe { write(buffer_out, id) }.map_or_else(|error| error, |()| NAPI_OK)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_bytecode_release(
    env: SnapiEnv,
    bytecode_id: u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    if state.bytecodes.remove(&bytecode_id).is_some() {
        NAPI_OK
    } else {
        NAPI_INVALID_ARG
    }
}
unsafe fn host_js_create_source_text_module(
    env: SnapiEnv,
    wrapper_id: u32,
    url_id: u32,
    realm_id: u32,
    source_text_id: u32,
    source_bytecode_id: u32,
    line_offset: i32,
    column_offset: i32,
    host_defined_option_id: u32,
    handle_out: *mut u32,
    requests_out: *mut u32,
    has_top_level_await_out: *mut u8,
) -> i32 {
    let _ = (line_offset, column_offset, host_defined_option_id);
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    if state.agent.get(wrapper_id).is_none() {
        return NAPI_INVALID_ARG;
    }
    let Some(url) = state.agent.get(url_id).and_then(JsValue::as_string) else {
        return NAPI_STRING_EXPECTED;
    };
    let source = match host_js_source_for_shape(state, source_text_id, source_bytecode_id, 2) {
        Ok(source) => source,
        Err(status) => return status,
    };

    let scope = match realm_scope(state, realm_id) {
        Ok(scope) => scope,
        Err(status) => return status,
    };
    let compiled = match wasmer_napi_compile_module(&scope, &source, &url) {
        Ok(value) => value,
        Err(error) => {
            state.last_exception = Some(error);
            return NAPI_PENDING_EXCEPTION;
        }
    };
    let Ok(requests_value) = Reflect::get(&compiled, &JsValue::from_str("requests")) else {
        return NAPI_GENERIC_FAILURE;
    };
    if !Array::is_array(&requests_value) {
        return NAPI_GENERIC_FAILURE;
    }
    let requests = Array::from(&requests_value);
    let Ok(export_names_value) = Reflect::get(&compiled, &JsValue::from_str("exportNames")) else {
        return NAPI_GENERIC_FAILURE;
    };
    if !Array::is_array(&export_names_value) {
        return NAPI_GENERIC_FAILURE;
    }
    let Ok(execute_value) = Reflect::get(&compiled, &JsValue::from_str("execute")) else {
        return NAPI_GENERIC_FAILURE;
    };
    let Some(execute) = execute_value.dyn_ref::<Function>().cloned() else {
        return NAPI_FUNCTION_EXPECTED;
    };
    let has_top_level_await = Reflect::get(&compiled, &JsValue::from_str("hasTopLevelAwait"))
        .ok()
        .and_then(|value| value.as_bool())
        .unwrap_or(false);

    let namespace = Object::new();
    for name_value in Array::from(&export_names_value).iter() {
        let Some(name) = name_value.as_string() else {
            return NAPI_STRING_EXPECTED;
        };
        if Reflect::set(&namespace, &JsValue::from_str(&name), &JsValue::UNDEFINED).is_err() {
            return NAPI_GENERIC_FAILURE;
        }
    }

    let handle = state.next_module;
    state.next_module = state.next_module.wrapping_add(1).max(1);
    let requests_id = state.agent.insert(requests.clone().into());
    state.source_text_modules.insert(
        handle,
        SourceTextModule {
            url,
            requests,
            linked_handles: Vec::new(),
            execute,
            namespace,
            has_top_level_await,
            status: 0,
            error: None,
            evaluation: None,
        },
    );
    for result in [
        unsafe { write(handle_out, handle) },
        unsafe { write(requests_out, requests_id) },
        unsafe { write(has_top_level_await_out, u8::from(has_top_level_await)) },
    ] {
        if let Err(error) = result {
            return error;
        }
    }
    NAPI_OK
}
unsafe fn host_js_create_synthetic_module(
    env: SnapiEnv,
    wrapper_id: u32,
    url_id: u32,
    realm_id: u32,
    export_names_id: u32,
    synthetic_eval_steps_id: u32,
    handle_out: *mut u32,
    requests_out: *mut u32,
    has_top_level_await_out: *mut u8,
) -> i32 {
    let _ = (url_id, realm_id);
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(wrapper) = state.agent.get(wrapper_id).cloned() else {
        return NAPI_INVALID_ARG;
    };
    let Some(export_names_value) = state
        .agent
        .get(export_names_id)
        .filter(|value| Array::is_array(value))
        .cloned()
    else {
        return NAPI_INVALID_ARG;
    };
    let Some(evaluate) = state
        .agent
        .get(synthetic_eval_steps_id)
        .and_then(|value| value.dyn_ref::<Function>())
        .cloned()
    else {
        return NAPI_FUNCTION_EXPECTED;
    };

    let export_names_array = Array::from(&export_names_value);
    let mut export_names = Vec::with_capacity(export_names_array.length() as usize);
    let namespace = Object::new();
    for value in export_names_array.iter() {
        let Some(name) = value.as_string() else {
            return NAPI_STRING_EXPECTED;
        };
        if Reflect::set(&namespace, &JsValue::from_str(&name), &JsValue::UNDEFINED).is_err() {
            return NAPI_GENERIC_FAILURE;
        }
        export_names.push(name);
    }

    let handle = state.next_module;
    state.next_module = state.next_module.wrapping_add(1).max(1);
    state.synthetic_modules.insert(
        handle,
        SyntheticModule {
            wrapper,
            export_names,
            evaluate,
            namespace,
            status: 0,
            error: None,
            evaluation: None,
        },
    );
    let requests_id = state.agent.insert(Array::new().into());
    for result in [
        unsafe { write(handle_out, handle) },
        unsafe { write(requests_out, requests_id) },
        unsafe { write(has_top_level_await_out, 0) },
    ] {
        if let Err(error) = result {
            return error;
        }
    }
    NAPI_OK
}
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn snapi_bridge_unofficial_module_wrap_create(
    env: SnapiEnv,
    kind: i32,
    wrapper_id: u32,
    url_id: u32,
    realm_id: u32,
    source_text_id: u32,
    source_bytecode_id: u32,
    line_offset: i32,
    column_offset: i32,
    host_defined_option_id: u32,
    export_names_id: u32,
    synthetic_eval_steps_id: u32,
    handle_out: *mut u32,
    requests_out: *mut u32,
    has_top_level_await_out: *mut u8,
) -> i32 {
    match kind {
        1 => unsafe {
            host_js_create_source_text_module(
                env,
                wrapper_id,
                url_id,
                realm_id,
                source_text_id,
                source_bytecode_id,
                line_offset,
                column_offset,
                host_defined_option_id,
                handle_out,
                requests_out,
                has_top_level_await_out,
            )
        },
        2 => unsafe {
            host_js_create_synthetic_module(
                env,
                wrapper_id,
                url_id,
                realm_id,
                export_names_id,
                synthetic_eval_steps_id,
                handle_out,
                requests_out,
                has_top_level_await_out,
            )
        },
        _ => NAPI_INVALID_ARG,
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_module_wrap_destroy(
    env: SnapiEnv,
    handle_id: u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    state.synthetic_modules.remove(&handle_id);
    state.source_text_modules.remove(&handle_id);
    NAPI_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_module_wrap_link(
    env: SnapiEnv,
    handle_id: u32,
    count: u32,
    linked_handle_ids: *const u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    if state.synthetic_modules.contains_key(&handle_id) {
        return if count == 0 {
            NAPI_OK
        } else {
            NAPI_INVALID_ARG
        };
    }
    let Some(module) = state.source_text_modules.get(&handle_id) else {
        return NAPI_INVALID_ARG;
    };
    if count != module.requests.length() || (count != 0 && linked_handle_ids.is_null()) {
        return NAPI_INVALID_ARG;
    }
    let linked = if count == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(linked_handle_ids, count as usize) }.to_vec()
    };
    if linked.iter().any(|linked_handle| {
        !state.synthetic_modules.contains_key(linked_handle)
            && !state.source_text_modules.contains_key(linked_handle)
    }) {
        return NAPI_INVALID_ARG;
    }
    state
        .source_text_modules
        .get_mut(&handle_id)
        .expect("source module disappeared")
        .linked_handles = linked;
    NAPI_OK
}
fn collect_module_graph(
    state: &HostJsEnv,
    handle_id: u32,
    graph: &mut Vec<u32>,
) -> Result<(), i32> {
    if graph.contains(&handle_id) {
        return Ok(());
    }
    if state.synthetic_modules.contains_key(&handle_id) {
        graph.push(handle_id);
        return Ok(());
    }
    let module = state
        .source_text_modules
        .get(&handle_id)
        .ok_or(NAPI_INVALID_ARG)?;
    if module.linked_handles.len() != module.requests.length() as usize {
        return Err(NAPI_INVALID_ARG);
    }
    graph.push(handle_id);
    for linked_handle in &module.linked_handles {
        collect_module_graph(state, *linked_handle, graph)?;
    }
    Ok(())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_module_wrap_instantiate(
    env: SnapiEnv,
    handle_id: u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    // Node's loader instantiates only the root and expects the entire graph
    // to advance together, including dependencies later reused by require().
    let mut graph = Vec::new();
    if let Err(error) = collect_module_graph(state, handle_id, &mut graph) {
        return error;
    }
    for handle in graph {
        if let Some(module) = state.synthetic_modules.get_mut(&handle) {
            if module.status < 2 {
                module.status = 2;
            }
        } else if let Some(module) = state.source_text_modules.get_mut(&handle) {
            if module.status < 2 {
                module.status = 2;
            }
        }
    }
    NAPI_OK
}

fn module_namespace(state: &HostJsEnv, handle_id: u32) -> Option<Object> {
    state
        .synthetic_modules
        .get(&handle_id)
        .map(|module| module.namespace.clone())
        .or_else(|| {
            state
                .source_text_modules
                .get(&handle_id)
                .map(|module| module.namespace.clone())
        })
}

fn module_evaluation(state: &HostJsEnv, handle_id: u32) -> Option<JsValue> {
    state
        .synthetic_modules
        .get(&handle_id)
        .and_then(|module| module.evaluation.clone())
        .or_else(|| {
            state
                .source_text_modules
                .get(&handle_id)
                .and_then(|module| module.evaluation.clone())
        })
}

fn set_module_status(state: &mut HostJsEnv, handle_id: u32, status: i32, error: Option<JsValue>) {
    if let Some(module) = state.synthetic_modules.get_mut(&handle_id) {
        module.status = status;
        module.error = error;
    } else if let Some(module) = state.source_text_modules.get_mut(&handle_id) {
        module.status = status;
        module.error = error;
    }
}

fn start_module_evaluation(state: &mut HostJsEnv, handle_id: u32) -> Result<JsValue, JsValue> {
    if let Some(evaluation) = module_evaluation(state, handle_id) {
        return Ok(evaluation);
    }
    let has_async_graph = module_graph_has_top_level_await(state, handle_id, &mut Vec::new())
        .ok_or_else(|| JsValue::from(TypeError::new("Unknown module handle")))?;
    let evaluation = wasmer_napi_create_module_evaluation();
    let promise = Reflect::get(&evaluation, &JsValue::from_str("promise"))?;
    if let Some(module) = state.synthetic_modules.get_mut(&handle_id) {
        module.evaluation = Some(promise.clone());
    } else if let Some(module) = state.source_text_modules.get_mut(&handle_id) {
        module.evaluation = Some(promise.clone());
    }

    // Evaluate() returns a promise, but a synchronous graph must finish before
    // it returns. Deferring its execution makes an ordinary require(ESM) of
    // an already imported dependency look like a forbidden require cycle.
    if !has_async_graph {
        match evaluate_module_sync(state, handle_id, &mut Vec::new()) {
            Ok(_) => wasmer_napi_resolve_module_evaluation(&evaluation),
            Err(error) => wasmer_napi_reject_module_evaluation(&evaluation, &error),
        }
        return Ok(promise);
    }

    let (linked_handles, execute, namespace, url) = {
        let module = state.source_text_modules.get_mut(&handle_id).unwrap();
        if let Some(error) = module.error.clone() {
            wasmer_napi_reject_module_evaluation(&evaluation, &error);
            return Ok(promise);
        }
        if module.linked_handles.len() != module.requests.length() as usize {
            return Err(TypeError::new("Module must be linked before evaluation").into());
        }
        module.status = 3;
        (
            module.linked_handles.clone(),
            module.execute.clone(),
            module.namespace.clone(),
            module.url.clone(),
        )
    };

    let dependencies = Array::new();
    let imports = Array::new();
    for (index, linked_handle) in linked_handles.into_iter().enumerate() {
        let dependency = match start_module_evaluation(state, linked_handle) {
            Ok(value) => value,
            Err(error) => {
                wasmer_napi_reject_module_evaluation(&evaluation, &error);
                return Ok(promise);
            }
        };
        dependencies.set(index as u32, dependency);
        let Some(namespace) = module_namespace(state, linked_handle) else {
            let error: JsValue = TypeError::new("Linked module disappeared").into();
            wasmer_napi_reject_module_evaluation(&evaluation, &error);
            return Ok(promise);
        };
        imports.set(index as u32, namespace.into());
    }
    let import_meta = Object::new();
    Reflect::set(
        &import_meta,
        &JsValue::from_str("url"),
        &JsValue::from_str(&url),
    )?;
    wasmer_napi_finish_module_evaluation(
        &evaluation,
        &dependencies,
        &execute,
        &imports,
        &namespace,
        &import_meta,
    );
    Ok(promise)
}

fn refresh_module_status(state: &mut HostJsEnv, handle_id: u32) -> Result<i32, i32> {
    let current = state
        .synthetic_modules
        .get(&handle_id)
        .map(|module| module.status)
        .or_else(|| {
            state
                .source_text_modules
                .get(&handle_id)
                .map(|module| module.status)
        })
        .ok_or(NAPI_INVALID_ARG)?;
    // Synchronous execution owns these terminal states. Promise inspection
    // must not move a completed module backwards to "evaluating".
    if current != 3 {
        return Ok(current);
    }
    let Some(evaluation) = module_evaluation(state, handle_id) else {
        return Ok(current);
    };
    let details = wasmer_napi_get_promise_details(&evaluation);
    let promise_state = details.get(0).as_f64().unwrap_or(0.0) as i32;
    let result = details.get(1);
    let (status, error) = match promise_state {
        1 => (4, None),
        2 => (5, Some(result)),
        _ => (3, None),
    };
    if let Some(module) = state.synthetic_modules.get_mut(&handle_id) {
        module.status = status;
        if error.is_some() {
            module.error = error;
        }
    } else if let Some(module) = state.source_text_modules.get_mut(&handle_id) {
        module.status = status;
        if error.is_some() {
            module.error = error;
        }
    } else {
        return Err(NAPI_INVALID_ARG);
    }
    Ok(status)
}

fn evaluate_module_sync(
    state: &mut HostJsEnv,
    handle_id: u32,
    visiting: &mut Vec<u32>,
) -> Result<Object, JsValue> {
    if visiting.contains(&handle_id) {
        return module_namespace(state, handle_id)
            .ok_or_else(|| TypeError::new("Unknown module handle").into());
    }
    let status = refresh_module_status(state, handle_id)
        .map_err(|_| JsValue::from(TypeError::new("Unknown module handle")))?;
    if status == 5 {
        return Err(state
            .synthetic_modules
            .get(&handle_id)
            .and_then(|module| module.error.clone())
            .or_else(|| {
                state
                    .source_text_modules
                    .get(&handle_id)
                    .and_then(|module| module.error.clone())
            })
            .unwrap_or_else(|| TypeError::new("Module evaluation failed").into()));
    }
    if status == 3 {
        let error = TypeError::new("Cannot require() an ES module while it is evaluating");
        Reflect::set(
            &error,
            &JsValue::from_str("code"),
            &JsValue::from_str("ERR_REQUIRE_CYCLE_MODULE"),
        )?;
        return Err(error.into());
    }
    // Check the entire graph before executing any of it: a rejected require
    // must leave the graph available for a later asynchronous import.
    if module_graph_has_top_level_await(state, handle_id, &mut Vec::new()).unwrap_or(false) {
        let error =
            TypeError::new("Cannot synchronously evaluate a module graph with top-level await");
        Reflect::set(
            &error,
            &JsValue::from_str("code"),
            &JsValue::from_str("ERR_REQUIRE_ASYNC_MODULE"),
        )?;
        return Err(error.into());
    }
    if status == 4 {
        return Ok(module_namespace(state, handle_id).unwrap());
    }
    if let Some(module) = state.synthetic_modules.get(&handle_id) {
        let evaluate = module.evaluate.clone();
        let wrapper = module.wrapper.clone();
        let namespace = module.namespace.clone();
        set_module_status(state, handle_id, 3, None);
        return match evaluate.apply(&wrapper, &Array::new()) {
            Ok(_) => {
                set_module_status(state, handle_id, 4, None);
                Ok(namespace)
            }
            Err(error) => {
                set_module_status(state, handle_id, 5, Some(error.clone()));
                Err(error)
            }
        };
    }

    let (linked_handles, execute, namespace, url) = {
        let module = state.source_text_modules.get(&handle_id).unwrap();
        if module.linked_handles.len() != module.requests.length() as usize {
            return Err(TypeError::new("Module must be linked before evaluation").into());
        }
        (
            module.linked_handles.clone(),
            module.execute.clone(),
            module.namespace.clone(),
            module.url.clone(),
        )
    };
    set_module_status(state, handle_id, 3, None);
    visiting.push(handle_id);
    let result: Result<Object, JsValue> = (|| {
        let imports = Array::new();
        for (index, linked_handle) in linked_handles.into_iter().enumerate() {
            let dependency_namespace = evaluate_module_sync(state, linked_handle, visiting)?;
            imports.set(index as u32, dependency_namespace.into());
        }
        let import_meta = Object::new();
        Reflect::set(
            &import_meta,
            &JsValue::from_str("url"),
            &JsValue::from_str(&url),
        )?;
        let args = Array::new();
        args.push(&imports);
        args.push(&namespace);
        args.push(&import_meta);
        execute.apply(&JsValue::UNDEFINED, &args)?;
        Ok(namespace)
    })();
    visiting.pop();
    match &result {
        Ok(_) => set_module_status(state, handle_id, 4, None),
        Err(error) => set_module_status(state, handle_id, 5, Some(error.clone())),
    }
    result
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_module_wrap_evaluate(
    env: SnapiEnv,
    handle_id: u32,
    timeout: i64,
    break_on_sigint: i32,
    result_out: *mut u32,
) -> i32 {
    let _ = (timeout, break_on_sigint);
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    match start_module_evaluation(state, handle_id) {
        Ok(promise) => {
            let id = state.agent.insert(promise);
            unsafe { write(result_out, id) }.map_or_else(|error| error, |()| NAPI_OK)
        }
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_module_wrap_evaluate_sync(
    env: SnapiEnv,
    handle_id: u32,
    filename_id: u32,
    parent_filename_id: u32,
    result_out: *mut u32,
) -> i32 {
    let _ = (filename_id, parent_filename_id);
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    match evaluate_module_sync(state, handle_id, &mut Vec::new()) {
        Ok(namespace) => {
            let id = state.agent.insert(namespace.into());
            unsafe { write(result_out, id) }.map_or_else(|error| error, |()| NAPI_OK)
        }
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_module_wrap_get_namespace(
    env: SnapiEnv,
    handle_id: u32,
    result_out: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(namespace) = module_namespace(state, handle_id) else {
        return NAPI_INVALID_ARG;
    };
    let id = state.agent.insert(namespace.into());
    unsafe { write(result_out, id) }.map_or_else(|error| error, |()| NAPI_OK)
}

fn module_graph_has_top_level_await(
    state: &HostJsEnv,
    handle_id: u32,
    visited: &mut Vec<u32>,
) -> Option<bool> {
    if visited.contains(&handle_id) || state.synthetic_modules.contains_key(&handle_id) {
        return Some(false);
    }
    let module = state.source_text_modules.get(&handle_id)?;
    if module.has_top_level_await {
        return Some(true);
    }
    visited.push(handle_id);
    for linked_handle in &module.linked_handles {
        if module_graph_has_top_level_await(state, *linked_handle, visited)? {
            return Some(true);
        }
    }
    Some(false)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_module_wrap_get_state(
    env: SnapiEnv,
    handle_id: u32,
    status_out: *mut i32,
    error_out: *mut u32,
    has_async_graph_out: *mut i32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    if status_out.is_null() && error_out.is_null() && has_async_graph_out.is_null() {
        return NAPI_INVALID_ARG;
    }
    let status = match refresh_module_status(state, handle_id) {
        Ok(status) => status,
        Err(error) => return error,
    };
    let has_async_graph = if has_async_graph_out.is_null() {
        None
    } else {
        let Some(has_async_graph) =
            module_graph_has_top_level_await(state, handle_id, &mut Vec::new())
        else {
            return NAPI_INVALID_ARG;
        };
        Some(status >= 2 && has_async_graph)
    };
    if !status_out.is_null() {
        if let Err(error) = unsafe { write(status_out, status) } {
            return error;
        }
    }
    if !error_out.is_null() {
        let error = state
            .synthetic_modules
            .get(&handle_id)
            .and_then(|module| module.error.clone())
            .or_else(|| {
                state
                    .source_text_modules
                    .get(&handle_id)
                    .and_then(|module| module.error.clone())
            })
            .unwrap_or(JsValue::UNDEFINED);
        let error_id = state.agent.insert(error);
        if let Err(error) = unsafe { write(error_out, error_id) } {
            return error;
        }
    }
    if let Some(has_async_graph) = has_async_graph {
        if let Err(error) = unsafe { write(has_async_graph_out, i32::from(has_async_graph)) } {
            return error;
        }
    }
    NAPI_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_module_wrap_check_unsettled_top_level_await(
    env: SnapiEnv,
    handle_id: u32,
    warnings: i32,
    settled_out: *mut i32,
) -> i32 {
    let _ = warnings;
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let settled = if state.source_text_modules.contains_key(&handle_id) {
        let is_async =
            module_graph_has_top_level_await(state, handle_id, &mut Vec::new()).unwrap_or(false);
        !is_async || refresh_module_status(state, handle_id).unwrap_or(4) != 3
    } else if state.synthetic_modules.contains_key(&handle_id) {
        true
    } else {
        return NAPI_INVALID_ARG;
    };
    unsafe { write(settled_out, i32::from(settled)) }.map_or_else(|error| error, |()| NAPI_OK)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_module_wrap_set_export(
    env: SnapiEnv,
    handle_id: u32,
    export_name_id: u32,
    export_value_id: u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(name) = state.agent.get(export_name_id).and_then(JsValue::as_string) else {
        return NAPI_STRING_EXPECTED;
    };
    let Some(value) = state.agent.get(export_value_id).cloned() else {
        return NAPI_INVALID_ARG;
    };
    let Some(module) = state.synthetic_modules.get_mut(&handle_id) else {
        return NAPI_INVALID_ARG;
    };
    if !module
        .export_names
        .iter()
        .any(|candidate| candidate == &name)
    {
        state.last_exception =
            Some(TypeError::new("Synthetic module export is not defined").into());
        return NAPI_PENDING_EXCEPTION;
    }
    match Reflect::set(&module.namespace, &JsValue::from_str(&name), &value) {
        Ok(true) => NAPI_OK,
        Ok(false) => NAPI_GENERIC_FAILURE,
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_module_wrap_set_module_source_object(
    env: SnapiEnv,
    handle_id: u32,
    source_object_id: u32,
) -> i32 {
    let _ = (env, handle_id, source_object_id);
    NAPI_GENERIC_FAILURE
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_module_wrap_get_module_source_object(
    env: SnapiEnv,
    handle_id: u32,
    result_out: *mut u32,
) -> i32 {
    let _ = (env, handle_id, result_out);
    NAPI_GENERIC_FAILURE
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_module_wrap_create_cached_data(
    env: SnapiEnv,
    handle_id: u32,
    result_out: *mut u32,
) -> i32 {
    let _ = (env, handle_id, result_out);
    NAPI_GENERIC_FAILURE
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_module_wrap_set_hooks(
    env: SnapiEnv,
    import_callback_id: u32,
    import_meta_callback_id: u32,
) -> i32 {
    let _ = (env, import_callback_id, import_meta_callback_id);
    NAPI_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_unofficial_module_wrap_create_required_module_facade(
    env: SnapiEnv,
    handle_id: u32,
    result_out: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    match evaluate_module_sync(state, handle_id, &mut Vec::new())
        .and_then(|namespace| wasmer_napi_create_module_facade(&namespace))
    {
        Ok(facade) => {
            let id = state.agent.insert(facade.into());
            unsafe { write(result_out, id) }.map_or_else(|error| error, |()| NAPI_OK)
        }
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_instanceof(
    env: SnapiEnv,
    obj_id: u32,
    ctor_id: u32,
    result: *mut i32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let (Some(object), Some(ctor)) = (state.agent.get(obj_id), state.agent.get(ctor_id)) else {
        return NAPI_INVALID_ARG;
    };
    if !ctor.is_function() {
        return NAPI_FUNCTION_EXPECTED;
    }
    match wasmer_napi_instanceof(object, ctor) {
        Ok(is_instance) => {
            unsafe { write(result, i32::from(is_instance)) }.map_or_else(|err| err, |()| NAPI_OK)
        }
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_coerce_to_bool(
    env: SnapiEnv,
    id: u32,
    out_id: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = state.agent.get(id) else {
        return NAPI_INVALID_ARG;
    };
    let coerced = JsValue::from_bool(value.is_truthy());
    let id = state.agent.insert(coerced);
    unsafe { write(out_id, id) }.map_or_else(|err| err, |()| NAPI_OK)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_coerce_to_number(
    env: SnapiEnv,
    id: u32,
    out_id: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = state.agent.get(id).cloned() else {
        return NAPI_INVALID_ARG;
    };
    match wasmer_napi_number(&value) {
        Ok(number) => {
            let id = state.agent.insert(number);
            unsafe { write(out_id, id) }.map_or_else(|err| err, |()| NAPI_OK)
        }
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_coerce_to_string(
    env: SnapiEnv,
    id: u32,
    out_id: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = state.agent.get(id).cloned() else {
        return NAPI_INVALID_ARG;
    };
    // Convert in JS: a round trip through a Rust String would cost two
    // transcodes and replace lone surrogates with U+FFFD.
    match wasmer_napi_coerce_to_string(&value) {
        Ok(text) => {
            let id = state.agent.insert_primitive(text);
            unsafe { write(out_id, id) }.map_or_else(|err| err, |()| NAPI_OK)
        }
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_coerce_to_object(
    env: SnapiEnv,
    id: u32,
    out_id: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = state.agent.get(id).cloned() else {
        return NAPI_INVALID_ARG;
    };
    if value.is_null() || value.is_undefined() {
        return NAPI_OBJECT_EXPECTED;
    }
    let id = state.agent.insert(Object::from(value).into());
    unsafe { write(out_id, id) }.map_or_else(|err| err, |()| NAPI_OK)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_has_property(
    env: SnapiEnv,
    obj_id: u32,
    key_id: u32,
    result: *mut i32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let (Some(object), Some(key)) = (state.agent.get(obj_id), state.agent.get(key_id)) else {
        return NAPI_INVALID_ARG;
    };
    match Reflect::has(object, key) {
        Ok(value) => {
            unsafe { write(result, i32::from(value)) }.map_or_else(|err| err, |()| NAPI_OK)
        }
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_has_own_property(
    env: SnapiEnv,
    obj_id: u32,
    key_id: u32,
    result: *mut i32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let (Some(object), Some(key)) = (state.agent.get(obj_id), state.agent.get(key_id)) else {
        return NAPI_INVALID_ARG;
    };
    let object = Object::from(object.clone());
    match Reflect::get_own_property_descriptor(&object, key) {
        Ok(descriptor) => unsafe { write(result, i32::from(!descriptor.is_undefined())) }
            .map_or_else(|err| err, |()| NAPI_OK),
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_delete_property(
    env: SnapiEnv,
    obj_id: u32,
    key_id: u32,
    result: *mut i32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let (Some(object), Some(key)) = (state.agent.get(obj_id), state.agent.get(key_id)) else {
        return NAPI_INVALID_ARG;
    };
    let object = Object::from(object.clone());
    match Reflect::delete_property(&object, key) {
        Ok(value) => {
            unsafe { write(result, i32::from(value)) }.map_or_else(|err| err, |()| NAPI_OK)
        }
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_has_named_property(
    env: SnapiEnv,
    obj_id: u32,
    name: *const i8,
    result: *mut i32,
) -> i32 {
    let Ok(name) = (unsafe { cstr(name) }) else {
        return NAPI_INVALID_ARG;
    };
    unsafe { host_js_has_named_property(env, obj_id, &JsValue::from_str(&name), result) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_has_element(
    env: SnapiEnv,
    obj_id: u32,
    index: u32,
    result: *mut i32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(object) = state.agent.get(obj_id) else {
        return NAPI_INVALID_ARG;
    };
    match Reflect::has(object, &JsValue::from_f64(index as f64)) {
        Ok(value) => {
            unsafe { write(result, i32::from(value)) }.map_or_else(|err| err, |()| NAPI_OK)
        }
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_delete_element(
    env: SnapiEnv,
    obj_id: u32,
    index: u32,
    result: *mut i32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(object) = state.agent.get(obj_id) else {
        return NAPI_INVALID_ARG;
    };
    let object = Object::from(object.clone());
    match Reflect::delete_property(&object, &JsValue::from_f64(index as f64)) {
        Ok(value) => {
            unsafe { write(result, i32::from(value)) }.map_or_else(|err| err, |()| NAPI_OK)
        }
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_all_property_names(
    env: SnapiEnv,
    obj_id: u32,
    mode: i32,
    filter: i32,
    conversion: i32,
    out_id: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(object) = state.agent.get(obj_id) else {
        return NAPI_INVALID_ARG;
    };
    if !matches!(mode, 0 | 1) || !matches!(conversion, 0 | 1) {
        return NAPI_INVALID_ARG;
    }
    match wasmer_napi_get_all_property_names(object, mode, filter, conversion) {
        Ok(keys) => {
            let id = state.agent.insert(keys.into());
            unsafe { write(out_id, id) }.map_or_else(|err| err, |()| NAPI_OK)
        }
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_prototype(
    env: SnapiEnv,
    obj_id: u32,
    out_id: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(object) = state.agent.get(obj_id) else {
        return NAPI_INVALID_ARG;
    };
    // As in Node, null and undefined have no prototype; a Proxy's
    // getPrototypeOf trap can throw.
    if object.is_null() || object.is_undefined() {
        return NAPI_OBJECT_EXPECTED;
    }
    match wasmer_napi_get_prototype(object) {
        Ok(proto) => {
            let id = state.agent.insert(proto);
            unsafe { write(out_id, id) }.map_or_else(|err| err, |()| NAPI_OK)
        }
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_object_freeze(env: SnapiEnv, obj_id: u32) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(object) = state.agent.get(obj_id) else {
        return NAPI_INVALID_ARG;
    };
    // As in Node, null and undefined can't be frozen (Object.freeze would
    // return them unchanged).
    if object.is_null() || object.is_undefined() {
        return NAPI_OBJECT_EXPECTED;
    }
    match wasmer_napi_object_freeze(object) {
        Ok(()) => NAPI_OK,
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_object_seal(env: SnapiEnv, obj_id: u32) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(object) = state.agent.get(obj_id) else {
        return NAPI_INVALID_ARG;
    };
    if object.is_null() || object.is_undefined() {
        return NAPI_OBJECT_EXPECTED;
    }
    match wasmer_napi_object_seal(object) {
        Ok(()) => NAPI_OK,
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}

unsafe fn throw_c_error(env: SnapiEnv, code: *const i8, message: *const i8, kind: u8) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let message = unsafe { cstr(message) }.unwrap_or_default();
    let error: JsValue = match kind {
        1 => TypeError::new(&message).into(),
        2 => js_sys::RangeError::new(&message).into(),
        _ => Error::new(&message).into(),
    };
    if !code.is_null() {
        let code = unsafe { cstr(code) }.unwrap_or_default();
        let _ = Reflect::set(
            &error,
            &JsValue::from_str("code"),
            &JsValue::from_str(&code),
        );
    }
    state.last_exception = Some(error);
    NAPI_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_throw_error(
    env: SnapiEnv,
    code: *const i8,
    msg: *const i8,
) -> i32 {
    unsafe { throw_c_error(env, code, msg, 0) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_throw_type_error(
    env: SnapiEnv,
    code: *const i8,
    msg: *const i8,
) -> i32 {
    unsafe { throw_c_error(env, code, msg, 1) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_throw_range_error(
    env: SnapiEnv,
    code: *const i8,
    msg: *const i8,
) -> i32 {
    unsafe { throw_c_error(env, code, msg, 2) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_create_symbol(
    env: SnapiEnv,
    description_id: u32,
    out_id: *mut u32,
) -> i32 {
    let description = {
        let Ok(state) = (unsafe { env_mut(env) }) else {
            return NAPI_INVALID_ARG;
        };
        if description_id == 0 {
            JsValue::UNDEFINED
        } else {
            let Some(value) = state.agent.get(description_id).cloned() else {
                return NAPI_INVALID_ARG;
            };
            if !value.is_string() {
                return NAPI_STRING_EXPECTED;
            }
            value
        }
    };
    unsafe { put_value(env, out_id, wasmer_napi_symbol(&description)) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_create_bigint_int64(
    env: SnapiEnv,
    value: i64,
    out_id: *mut u32,
) -> i32 {
    unsafe { put_primitive(env, out_id, wasmer_napi_bigint_from_bits(value, true)) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_create_bigint_uint64(
    env: SnapiEnv,
    value: u64,
    out_id: *mut u32,
) -> i32 {
    let bigint = wasmer_napi_bigint_from_bits(value as i64, false);
    unsafe { put_primitive(env, out_id, bigint) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_value_bigint_int64(
    env: SnapiEnv,
    id: u32,
    value: *mut i64,
    lossless: *mut i32,
) -> i32 {
    unsafe { get_bigint64(env, id, true, value, lossless) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_value_bigint_uint64(
    env: SnapiEnv,
    id: u32,
    value: *mut u64,
    lossless: *mut i32,
) -> i32 {
    unsafe { get_bigint64(env, id, false, value.cast(), lossless) }
}

/// napi_get_value_bigint_{int64,uint64}: the BigInt's low 64 bits (the same
/// bits signed or not), and whether it fits in a signed or unsigned 64 bits.
unsafe fn get_bigint64(
    env: SnapiEnv,
    id: u32,
    signed: bool,
    value: *mut i64,
    lossless: *mut i32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(bigint) = state.agent.get(id) else {
        return NAPI_INVALID_ARG;
    };
    let fits = wasmer_napi_bigint_fits(bigint, signed);
    if fits < 0 {
        return NAPI_BIGINT_EXPECTED;
    }
    if value.is_null() || lossless.is_null() {
        return NAPI_INVALID_ARG;
    }
    let bits = wasmer_napi_bigint_bits(bigint);
    unsafe {
        value.write(bits);
        lossless.write(fits);
    }
    NAPI_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_create_date(
    env: SnapiEnv,
    time: f64,
    out_id: *mut u32,
) -> i32 {
    unsafe { put_value(env, out_id, Date::new(&JsValue::from_f64(time)).into()) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_date_value(
    env: SnapiEnv,
    id: u32,
    result: *mut f64,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(date) = state
        .agent
        .get(id)
        .and_then(|value| value.dyn_ref::<Date>())
    else {
        return NAPI_INVALID_ARG;
    };
    unsafe { write(result, date.get_time()) }.map_or_else(|err| err, |()| NAPI_OK)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_create_external_arraybuffer(
    env: SnapiEnv,
    data_addr: u64,
    byte_length: u32,
    backing_store_token_out: *mut u64,
    out_id: *mut u32,
) -> i32 {
    let source = if data_addr == 0 && byte_length != 0 {
        return NAPI_INVALID_ARG;
    } else if byte_length == 0 {
        &[]
    } else {
        unsafe { slice::from_raw_parts(data_addr as *const u8, byte_length as usize) }
    };
    let view = Uint8Array::from(source);
    let buffer = view.buffer();
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let id = state.agent.insert(buffer.into());
    state.agent.backing_tokens.insert(id, data_addr);
    if unsafe { write(out_id, id) }.is_err() {
        return NAPI_INVALID_ARG;
    }
    if !backing_store_token_out.is_null() {
        unsafe { backing_store_token_out.write(data_addr) }
    }
    NAPI_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_create_external_buffer(
    env: SnapiEnv,
    data_addr: u64,
    byte_length: u32,
    backing_store_token_out: *mut u64,
    out_id: *mut u32,
) -> i32 {
    let source = if data_addr == 0 && byte_length != 0 {
        return NAPI_INVALID_ARG;
    } else if byte_length == 0 {
        &[]
    } else {
        unsafe { slice::from_raw_parts(data_addr as *const u8, byte_length as usize) }
    };
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let array = Uint8Array::from(source);
    let value = wasmer_napi_buffer_view(&state.global_context, &array.buffer(), 0, array.length());
    let id = state.agent.insert(value);
    state.agent.backing_tokens.insert(id, data_addr);
    if unsafe { write(out_id, id) }.is_err() {
        return NAPI_INVALID_ARG;
    }
    if !backing_store_token_out.is_null() {
        unsafe { backing_store_token_out.write(data_addr) }
    }
    NAPI_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_detach_arraybuffer(env: SnapiEnv, id: u32) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = state.agent.get(id) else {
        return NAPI_INVALID_ARG;
    };
    // As V8: a SharedArrayBuffer is not an ArrayBuffer, and a buffer that
    // can't be detached (a WebAssembly memory's) is a failure.
    match wasmer_napi_detach_arraybuffer(value) {
        1 => NAPI_OK,
        0 => NAPI_GENERIC_FAILURE,
        _ => NAPI_ARRAYBUFFER_EXPECTED,
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_is_detached_arraybuffer(
    env: SnapiEnv,
    id: u32,
    result: *mut i32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = state.agent.get(id) else {
        return NAPI_INVALID_ARG;
    };
    // As the V8 backend: anything but an ArrayBuffer, a SharedArrayBuffer
    // included, is refused. (Node instead reports it as not detached.)
    let detached = match wasmer_napi_arraybuffer_detached_state(value) {
        0 => 0,
        1 => 1,
        _ => return NAPI_ARRAYBUFFER_EXPECTED,
    };
    unsafe { write(result, detached) }.map_or_else(|error| error, |()| NAPI_OK)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_is_sharedarraybuffer(
    env: SnapiEnv,
    id: u32,
    result: *mut i32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = state.agent.get(id) else {
        return NAPI_INVALID_ARG;
    };
    unsafe {
        write(
            result,
            i32::from(value.is_instance_of::<SharedArrayBuffer>()),
        )
    }
    .map_or_else(|error| error, |()| NAPI_OK)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_create_sharedarraybuffer(
    env: SnapiEnv,
    byte_length: u32,
    data_out: *mut u64,
    out_id: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let id = state
        .agent
        .insert(SharedArrayBuffer::new(byte_length).into());
    if unsafe { write(data_out, 0) }.is_err() || unsafe { write(out_id, id) }.is_err() {
        NAPI_INVALID_ARG
    } else {
        NAPI_OK
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_node_api_set_prototype(
    env: SnapiEnv,
    object_id: u32,
    prototype_id: u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let (Some(object), Some(prototype)) =
        (state.agent.get(object_id), state.agent.get(prototype_id))
    else {
        return NAPI_INVALID_ARG;
    };
    if object.is_null() || object.is_undefined() {
        return NAPI_OBJECT_EXPECTED;
    }
    // As in Node and the V8 backend, a refused change is a generic failure
    // with no exception pending (see wasmer_napi_set_prototype).
    match wasmer_napi_set_prototype(object, prototype) {
        Ok(true) => NAPI_OK,
        Ok(false) => NAPI_GENERIC_FAILURE,
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_create_typedarray(
    env: SnapiEnv,
    typ: i32,
    length: u32,
    arraybuffer_id: u32,
    byte_offset: u32,
    out_id: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(buffer) = state.agent.get(arraybuffer_id).cloned() else {
        return NAPI_INVALID_ARG;
    };
    match wasmer_napi_typed_array(typ, &buffer, byte_offset, length) {
        Ok(value) => {
            let id = state.agent.insert(value);
            unsafe { write(out_id, id) }.map_or_else(|err| err, |()| NAPI_OK)
        }
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_typedarray_info(
    env: SnapiEnv,
    id: u32,
    type_out: *mut i32,
    length_out: *mut u32,
    data_out: *mut u64,
    arraybuffer_out: *mut u32,
    byte_offset_out: *mut u32,
    backing_store_token_out: *mut u64,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = state.agent.get(id).cloned() else {
        return NAPI_INVALID_ARG;
    };
    // From the view's internal slots: a Buffer's own `length`, say, is not
    // its length.
    let info = wasmer_napi_typed_array_info(&value);
    if info.is_null() {
        return NAPI_INVALID_ARG;
    }
    let info: Array = info.unchecked_into();
    let kind = info.get(0).as_f64().unwrap_or(-1.0) as i32;
    let buffer = info.get(1);
    let length = info_u32(&info, 2);
    let byte_offset = info_u32(&info, 3);
    if (!type_out.is_null() && unsafe { write(type_out, kind) }.is_err())
        || (!length_out.is_null() && unsafe { write(length_out, length) }.is_err())
        || (!byte_offset_out.is_null() && unsafe { write(byte_offset_out, byte_offset) }.is_err())
    {
        return NAPI_INVALID_ARG;
    }
    if !data_out.is_null() {
        let raw = value_byte_view(&value)
            .map(|view| view.to_vec())
            .unwrap_or_default();
        let data = store_bytes(raw);
        if unsafe { write(data_out, data) }.is_err() {
            return NAPI_INVALID_ARG;
        }
        if !backing_store_token_out.is_null() {
            let backing_store_token = state.agent.backing_store_token(id).unwrap_or(id as u64);
            if unsafe { write(backing_store_token_out, backing_store_token) }.is_err() {
                return NAPI_INVALID_ARG;
            }
        }
    }
    if !arraybuffer_out.is_null() {
        let buffer_id = state.agent.insert(buffer);
        if unsafe { write(arraybuffer_out, buffer_id) }.is_err() {
            return NAPI_INVALID_ARG;
        }
    }
    NAPI_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_create_dataview(
    env: SnapiEnv,
    byte_length: u32,
    arraybuffer_id: u32,
    byte_offset: u32,
    out_id: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(buffer) = state.agent.get(arraybuffer_id) else {
        return NAPI_INVALID_ARG;
    };
    match wasmer_napi_create_dataview(buffer, byte_offset, byte_length) {
        Ok(view) if view.is_null() => NAPI_ARRAYBUFFER_EXPECTED,
        Ok(view) if view.is_falsy() => {
            // As V8, which throws this and returns napi_pending_exception.
            let error = js_sys::RangeError::new(
                "byte_offset + byte_length should be less than or equal to the size in bytes \
                 of the array passed in",
            );
            let _ = Reflect::set(
                &error,
                &JsValue::from_str("code"),
                &JsValue::from_str("ERR_NAPI_INVALID_DATAVIEW_ARGS"),
            );
            state.last_exception = Some(error.into());
            NAPI_PENDING_EXCEPTION
        }
        Ok(view) => unsafe { put_value(env, out_id, view) },
        Err(error) => {
            state.last_exception = Some(error);
            NAPI_PENDING_EXCEPTION
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_dataview_info(
    env: SnapiEnv,
    id: u32,
    byte_length_out: *mut u32,
    data_out: *mut u64,
    arraybuffer_out: *mut u32,
    byte_offset_out: *mut u32,
    backing_store_token_out: *mut u64,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = state.agent.get(id).cloned() else {
        return NAPI_INVALID_ARG;
    };
    let info = wasmer_napi_dataview_info(&value);
    if info.is_null() {
        return NAPI_INVALID_ARG;
    }
    let info: Array = info.unchecked_into();
    let buffer = info.get(0);
    let byte_offset = info_u32(&info, 1);
    let byte_length = info_u32(&info, 2);
    if (!byte_length_out.is_null() && unsafe { write(byte_length_out, byte_length) }.is_err())
        || (!byte_offset_out.is_null() && unsafe { write(byte_offset_out, byte_offset) }.is_err())
    {
        return NAPI_INVALID_ARG;
    }
    if !data_out.is_null() {
        let raw = value_byte_view(&value)
            .map(|view| view.to_vec())
            .unwrap_or_default();
        if unsafe { write(data_out, store_bytes(raw)) }.is_err() {
            return NAPI_INVALID_ARG;
        }
        if !backing_store_token_out.is_null() {
            let backing_store_token = state.agent.backing_store_token(id).unwrap_or(id as u64);
            if unsafe { write(backing_store_token_out, backing_store_token) }.is_err() {
                return NAPI_INVALID_ARG;
            }
        }
    }
    if !arraybuffer_out.is_null() {
        let buffer_id = state.agent.insert(buffer);
        if unsafe { write(arraybuffer_out, buffer_id) }.is_err() {
            return NAPI_INVALID_ARG;
        }
    }
    NAPI_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_create_external(
    env: SnapiEnv,
    data_val: u64,
    out_id: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let id = state.agent.insert(Object::new().into());
    state.agent.externals.insert(id, data_val);
    unsafe { write(out_id, id) }.map_or_else(|err| err, |()| NAPI_OK)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_open_handle_scope(env: SnapiEnv, scope_out: *mut u32) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let id = state.agent.open_value_frame();
    unsafe { write(scope_out, id) }.map_or_else(|err| err, |()| NAPI_OK)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_close_handle_scope(env: SnapiEnv, scope_id: u32) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    if state.agent.close_value_frame(scope_id) {
        NAPI_OK
    } else {
        NAPI_INVALID_ARG
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_value_external(
    env: SnapiEnv,
    id: u32,
    data_out: *mut u64,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(value) = state.agent.externals.get(&id).copied() else {
        return NAPI_INVALID_ARG;
    };
    unsafe { write(data_out, value) }.map_or_else(|err| err, |()| NAPI_OK)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_open_escapable_handle_scope(
    env: SnapiEnv,
    scope_out: *mut u32,
) -> i32 {
    unsafe { snapi_bridge_open_handle_scope(env, scope_out) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_close_escapable_handle_scope(
    env: SnapiEnv,
    scope_id: u32,
) -> i32 {
    unsafe { snapi_bridge_close_handle_scope(env, scope_id) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_escape_handle(
    env: SnapiEnv,
    scope_id: u32,
    escapee_id: u32,
    out_id: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    if state.agent.get(escapee_id).is_none() || !state.agent.escape_value(scope_id, escapee_id) {
        return NAPI_INVALID_ARG;
    }
    unsafe { write(out_id, escapee_id) }.map_or_else(|err| err, |()| NAPI_OK)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_create_bigint_words(
    env: SnapiEnv,
    sign_bit: i32,
    word_count: u32,
    words: *const u64,
    out_id: *mut u32,
) -> i32 {
    let _ = (env, sign_bit, word_count, words, out_id);
    NAPI_GENERIC_FAILURE
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_value_bigint_words(
    env: SnapiEnv,
    id: u32,
    sign_bit: *mut i32,
    word_count: *mut usize,
    words: *mut u64,
) -> i32 {
    let _ = (env, id, sign_bit, word_count, words);
    NAPI_GENERIC_FAILURE
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_adjust_external_memory(
    env: SnapiEnv,
    change: i64,
    adjusted: *mut i64,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    if adjusted.is_null() {
        return NAPI_INVALID_ARG;
    }
    // The host engine can't be told of memory outside its heap, so this only
    // keeps a running total, never below zero. V8 keeps one per isolate,
    // shared by its envs; this is the env's own.
    state.external_memory = state.external_memory.saturating_add(change).max(0);
    unsafe { adjusted.write(state.external_memory) };
    NAPI_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_node_version(
    env: SnapiEnv,
    major: *mut u32,
    minor: *mut u32,
    patch: *mut u32,
) -> i32 {
    let _ = env;
    if unsafe { write(major, 22) }.is_err()
        || unsafe { write(minor, 0) }.is_err()
        || unsafe { write(patch, 0) }.is_err()
    {
        NAPI_INVALID_ARG
    } else {
        NAPI_OK
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_add_finalizer(
    env: SnapiEnv,
    obj_id: u32,
    data_val: u64,
    ref_out: *mut u32,
) -> i32 {
    let _ = (env, obj_id, data_val, ref_out);
    NAPI_GENERIC_FAILURE
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_wrap_finalized(
    env: SnapiEnv,
    obj_id: u32,
    native_data: u64,
    guest_env: u32,
    wasm_fn_ptr: u32,
    finalize_data: u32,
    finalize_hint: u32,
    ref_out: *mut u32,
) -> i32 {
    let mut reference_id = 0u32;
    if !ref_out.is_null() {
        let status = unsafe { snapi_bridge_create_reference(env, obj_id, 0, &mut reference_id) };
        if status != NAPI_OK {
            return status;
        }
    }

    let registered = {
        let Ok(state) = (unsafe { env_mut(env) }) else {
            if reference_id != 0 {
                let _ = unsafe { snapi_bridge_delete_reference(env, reference_id) };
            }
            return NAPI_INVALID_ARG;
        };
        let Some(wrap_id) = state.agent.wrap_id(obj_id, true) else {
            if reference_id != 0 {
                let _ = unsafe { snapi_bridge_delete_reference(env, reference_id) };
            }
            return NAPI_INVALID_ARG;
        };
        if state.agent.wraps.contains_key(&wrap_id)
            || !state.agent.register_guest_finalizer(
                obj_id,
                guest_env,
                wasm_fn_ptr,
                finalize_data,
                finalize_hint,
                Some(wrap_id),
            )
        {
            false
        } else {
            state.agent.wraps.insert(wrap_id, native_data);
            true
        }
    };
    if !registered {
        if reference_id != 0 {
            let _ = unsafe { snapi_bridge_delete_reference(env, reference_id) };
        }
        return NAPI_INVALID_ARG;
    }
    if !ref_out.is_null() {
        if unsafe { write(ref_out, reference_id) }.is_err() {
            return NAPI_INVALID_ARG;
        }
    }
    NAPI_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_add_finalizer_cb(
    env: SnapiEnv,
    obj_id: u32,
    _data_val: u64,
    guest_env: u32,
    wasm_fn_ptr: u32,
    finalize_data: u32,
    finalize_hint: u32,
    ref_out: *mut u32,
) -> i32 {
    let mut reference_id = 0u32;
    if !ref_out.is_null() {
        let status = unsafe { snapi_bridge_create_reference(env, obj_id, 0, &mut reference_id) };
        if status != NAPI_OK {
            return status;
        }
    }
    let registered = unsafe { env_mut(env) }.is_ok_and(|state| {
        state.agent.register_guest_finalizer(
            obj_id,
            guest_env,
            wasm_fn_ptr,
            finalize_data,
            finalize_hint,
            None,
        )
    });
    if !registered {
        if reference_id != 0 {
            let _ = unsafe { snapi_bridge_delete_reference(env, reference_id) };
        }
        return NAPI_INVALID_ARG;
    }
    if !ref_out.is_null() {
        if unsafe { write(ref_out, reference_id) }.is_err() {
            return NAPI_INVALID_ARG;
        }
    }
    NAPI_OK
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_register_callback_pair(
    env: SnapiEnv,
    reg_id: u32,
    guest_env: u32,
    wasm_getter_fn_ptr: u32,
    wasm_setter_fn_ptr: u32,
    data_val: u64,
) {
    if let Ok(state) = unsafe { env_mut(env) } {
        state.callback_regs.insert(
            reg_id,
            CallbackReg {
                guest_env,
                wasm_fn_ptr: wasm_getter_fn_ptr,
                data: data_val,
            },
        );
        state.callback_regs.insert(
            reg_id | 0x8000_0000,
            CallbackReg {
                guest_env,
                wasm_fn_ptr: wasm_setter_fn_ptr,
                data: data_val,
            },
        );
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_get_new_target(
    env: SnapiEnv,
    cbinfo_id: u32,
    out_id: *mut u32,
) -> i32 {
    let Ok(state) = (unsafe { env_mut(env) }) else {
        return NAPI_INVALID_ARG;
    };
    let Some(info) = state.agent.callback_infos.get(&cbinfo_id) else {
        return NAPI_INVALID_ARG;
    };
    // A non-constructor callback succeeds with a null napi_value. The handle
    // stays valid for the whole callback, including reentrant and deferred ones.
    unsafe { write(out_id, info.new_target) }.map_or_else(|error| error, |_| NAPI_OK)
}

#[allow(clippy::too_many_arguments)]
unsafe fn define_properties_impl(
    env: SnapiEnv,
    object: &JsValue,
    count: u32,
    names: *const *const i8,
    name_ids: *const u32,
    types: *const u32,
    value_ids: *const u32,
    method_regs: *const u32,
    getter_regs: *const u32,
    setter_regs: *const u32,
    attributes: *const i32,
) -> i32 {
    let object = Object::from(object.clone());
    for index in 0..count as usize {
        let property_type = if types.is_null() {
            0
        } else {
            unsafe { *types.add(index) }
        };
        let key = {
            let Ok(state) = (unsafe { env_mut(env) }) else {
                return NAPI_INVALID_ARG;
            };
            let name_id = if name_ids.is_null() {
                0
            } else {
                unsafe { *name_ids.add(index) }
            };
            if name_id != 0 {
                state
                    .agent
                    .get(name_id)
                    .cloned()
                    .unwrap_or(JsValue::UNDEFINED)
            } else {
                if names.is_null() {
                    return NAPI_INVALID_ARG;
                }
                let name = unsafe { cstr(*names.add(index)) }.unwrap_or_default();
                JsValue::from_str(&name)
            }
        };
        let attrs = if attributes.is_null() {
            0
        } else {
            unsafe { *attributes.add(index) }
        };
        let descriptor = Object::new();
        let _ = Reflect::set(
            &descriptor,
            &JsValue::from_str("enumerable"),
            &JsValue::from_bool(attrs & 2 != 0),
        );
        let _ = Reflect::set(
            &descriptor,
            &JsValue::from_str("configurable"),
            &JsValue::from_bool(attrs & 4 != 0),
        );

        let callback_name = key.as_string().unwrap_or_default();
        let callback = |reg: u32, prefix: &str| -> Result<JsValue, i32> {
            if reg == 0 {
                return Err(NAPI_INVALID_ARG);
            }
            let callback_name = CString::new(callback_name.as_bytes()).unwrap_or_default();
            let mut id = 0;
            let status = unsafe {
                snapi_bridge_create_function(
                    env,
                    callback_name.as_ptr(),
                    callback_name.as_bytes().len() as u32,
                    reg,
                    &mut id,
                )
            };
            if status != NAPI_OK {
                return Err(status);
            }
            let state = unsafe { env_mut(env) }?;
            let function = state.agent.get(id).ok_or(NAPI_INVALID_ARG)?;
            // Match unofficial_napi_non_constructible in unofficial_napi.h.
            const NON_CONSTRUCTIBLE: i32 = 1 << 9;
            if attrs & NON_CONSTRUCTIBLE == 0 {
                return Ok(function.clone());
            }
            Ok(wasmer_napi_property_callback(function, &key, prefix))
        };

        match property_type {
            0 => {
                let value_id = if value_ids.is_null() {
                    0
                } else {
                    unsafe { *value_ids.add(index) }
                };
                let value = unsafe { env_mut(env) }
                    .ok()
                    .and_then(|state| state.agent.get(value_id).cloned())
                    .unwrap_or(JsValue::UNDEFINED);
                let _ = Reflect::set(&descriptor, &JsValue::from_str("value"), &value);
                let _ = Reflect::set(
                    &descriptor,
                    &JsValue::from_str("writable"),
                    &JsValue::from_bool(attrs & 1 != 0),
                );
            }
            1 => {
                let reg = if method_regs.is_null() {
                    0
                } else {
                    unsafe { *method_regs.add(index) }
                };
                let Ok(value) = callback(reg, "") else {
                    return NAPI_INVALID_ARG;
                };
                let _ = Reflect::set(&descriptor, &JsValue::from_str("value"), &value);
                let _ = Reflect::set(
                    &descriptor,
                    &JsValue::from_str("writable"),
                    &JsValue::from_bool(attrs & 1 != 0),
                );
            }
            2 => {
                let reg = if getter_regs.is_null() {
                    0
                } else {
                    unsafe { *getter_regs.add(index) }
                };
                let Ok(getter) = callback(reg, "get ") else {
                    return NAPI_INVALID_ARG;
                };
                let _ = Reflect::set(&descriptor, &JsValue::from_str("get"), &getter);
            }
            3 => {
                let reg = if setter_regs.is_null() {
                    0
                } else {
                    unsafe { *setter_regs.add(index) }
                };
                let Ok(setter) = callback(reg, "set ") else {
                    return NAPI_INVALID_ARG;
                };
                let _ = Reflect::set(&descriptor, &JsValue::from_str("set"), &setter);
            }
            4 => {
                let reg = if getter_regs.is_null() {
                    0
                } else {
                    unsafe { *getter_regs.add(index) }
                };
                let Ok(getter) = callback(reg, "get ") else {
                    return NAPI_INVALID_ARG;
                };
                let Ok(setter) = callback(reg | 0x8000_0000, "set ") else {
                    return NAPI_INVALID_ARG;
                };
                let _ = Reflect::set(&descriptor, &JsValue::from_str("get"), &getter);
                let _ = Reflect::set(&descriptor, &JsValue::from_str("set"), &setter);
            }
            _ => return NAPI_INVALID_ARG,
        }

        if let Err(error) = Reflect::define_property(&object, &key, &descriptor) {
            if let Ok(state) = unsafe { env_mut(env) } {
                state.last_exception = Some(error);
            }
            return NAPI_PENDING_EXCEPTION;
        }
    }
    NAPI_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_define_class(
    env: SnapiEnv,
    utf8name: *const i8,
    name_len: u32,
    ctor_reg_id: u32,
    prop_count: u32,
    prop_names: *const *const i8,
    prop_name_ids: *const u32,
    prop_types: *const u32,
    prop_value_ids: *const u32,
    prop_method_reg_ids: *const u32,
    prop_getter_reg_ids: *const u32,
    prop_setter_reg_ids: *const u32,
    prop_attributes: *const i32,
    out_id: *mut u32,
) -> i32 {
    let mut ctor_id = 0;
    let status =
        unsafe { snapi_bridge_create_function(env, utf8name, name_len, ctor_reg_id, &mut ctor_id) };
    if status != NAPI_OK {
        return status;
    }
    let (constructor, prototype) = {
        let Ok(state) = (unsafe { env_mut(env) }) else {
            return NAPI_INVALID_ARG;
        };
        let Some(ctor) = state.agent.get(ctor_id).cloned() else {
            return NAPI_INVALID_ARG;
        };
        match Reflect::get(&ctor, &JsValue::from_str("prototype")) {
            Ok(value) => (ctor, value),
            Err(error) => {
                state.last_exception = Some(error);
                return NAPI_PENDING_EXCEPTION;
            }
        }
    };
    for index in 0..prop_count as usize {
        let attrs = if prop_attributes.is_null() {
            0
        } else {
            unsafe { *prop_attributes.add(index) }
        };
        let target = if attrs & 1024 != 0 {
            &constructor
        } else {
            &prototype
        };
        let status = unsafe {
            define_properties_impl(
                env,
                target,
                1,
                if prop_names.is_null() {
                    ptr::null()
                } else {
                    prop_names.add(index)
                },
                if prop_name_ids.is_null() {
                    ptr::null()
                } else {
                    prop_name_ids.add(index)
                },
                if prop_types.is_null() {
                    ptr::null()
                } else {
                    prop_types.add(index)
                },
                if prop_value_ids.is_null() {
                    ptr::null()
                } else {
                    prop_value_ids.add(index)
                },
                if prop_method_reg_ids.is_null() {
                    ptr::null()
                } else {
                    prop_method_reg_ids.add(index)
                },
                if prop_getter_reg_ids.is_null() {
                    ptr::null()
                } else {
                    prop_getter_reg_ids.add(index)
                },
                if prop_setter_reg_ids.is_null() {
                    ptr::null()
                } else {
                    prop_setter_reg_ids.add(index)
                },
                if prop_attributes.is_null() {
                    ptr::null()
                } else {
                    prop_attributes.add(index)
                },
            )
        };
        if status != NAPI_OK {
            return status;
        }
    }
    unsafe { write(out_id, ctor_id) }.map_or_else(|err| err, |()| NAPI_OK)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_define_properties(
    env: SnapiEnv,
    obj_id: u32,
    prop_count: u32,
    prop_names: *const *const i8,
    prop_name_ids: *const u32,
    prop_types: *const u32,
    prop_value_ids: *const u32,
    prop_method_reg_ids: *const u32,
    prop_getter_reg_ids: *const u32,
    prop_setter_reg_ids: *const u32,
    prop_attributes: *const i32,
) -> i32 {
    let object = {
        let Ok(state) = (unsafe { env_mut(env) }) else {
            return NAPI_INVALID_ARG;
        };
        let Some(object) = state.agent.get(obj_id).cloned() else {
            return NAPI_INVALID_ARG;
        };
        object
    };
    unsafe {
        define_properties_impl(
            env,
            &object,
            prop_count,
            prop_names,
            prop_name_ids,
            prop_types,
            prop_value_ids,
            prop_method_reg_ids,
            prop_getter_reg_ids,
            prop_setter_reg_ids,
            prop_attributes,
        )
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn snapi_bridge_dispose() {
    let _ = ();
    ()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasm_bindgen_test::wasm_bindgen_test;

    /// A fresh environment, live as snapi_bridge_unofficial_create_env makes it.
    fn new_env() -> SnapiEnv {
        let state = Box::new(HostJsEnv::new());
        state
            .live_env_addr
            .set((&*state as *const HostJsEnv) as usize);
        Box::into_raw(state).cast::<SnapiEnvState>()
    }

    /// Runs `test` on a fresh environment and releases it afterwards, so its
    /// global context does not outlive the test.
    fn with_env(test: impl FnOnce(SnapiEnv, &mut HostJsEnv)) {
        let env = new_env();
        test(env, unsafe { env_mut(env) }.unwrap());
        assert_eq!(unsafe { snapi_bridge_unofficial_release_env(env) }, NAPI_OK);
    }

    #[wasm_bindgen_test]
    fn post_release_unregistration_does_not_touch_the_host_env() {
        with_env(|env, state| {
            let mut owner = crate::NapiEnv::new(
                crate::budget::ResourceBudget::unlimited(),
                None,
                std::sync::Arc::default(),
                std::sync::Arc::default(),
            );
            let (env_id, scope_id) = owner.register_napi_env(env);
            assert_eq!(
                owner.begin_unregister_napi_scope(scope_id),
                Some((env_id, env))
            );

            // After release the address can already belong to another env.
            // Simulate that reuse with a live env so a stale write is observable
            // without corrupting the allocator by writing into freed memory.
            let mut marker = 42u32;
            let callback_ctx = (&mut marker as *mut u32).cast::<c_void>();
            state.agent.active_callback_ctx = callback_ctx;
            owner.finish_unregister_napi_env(env_id, env, NAPI_OK);
            assert_eq!(state.agent.active_callback_ctx, callback_ctx);
            assert!(!owner.napi_envs.contains_key(&env_id));
        });
    }

    /// A guest callback or finalizer body: takes the cbinfo id or the
    /// finalizer's data, returns what the guest function would.
    type GuestFunction = Rc<dyn Fn(u32) -> u32>;

    thread_local! {
        /// The guest functions tests make, by their `wasm_fn_ptr`.
        static GUEST_FUNCTIONS: RefCell<Vec<GuestFunction>> = RefCell::default();
    }

    /// Registers `body` as a guest function and returns its `wasm_fn_ptr`.
    fn guest_function(body: impl Fn(u32) -> u32 + 'static) -> u32 {
        GUEST_FUNCTIONS.with(|functions| {
            let mut functions = functions.borrow_mut();
            functions.push(Rc::new(body));
            functions.len() as u32 - 1
        })
    }

    fn run_guest_function(wasm_fn: u32, arg: u32) -> u32 {
        let body = GUEST_FUNCTIONS.with(|functions| functions.borrow()[wasm_fn as usize].clone());
        body(arg)
    }

    /// Runs the guest function `wasm_fn` with the callback's cbinfo id.
    pub(super) unsafe fn snapi_host_invoke_wasm_callback(
        _ctx: *mut c_void,
        _guest_env: u32,
        wasm_fn: u32,
        cbinfo: u32,
    ) -> u32 {
        run_guest_function(wasm_fn, cbinfo)
    }

    /// Runs the guest function `wasm_fn` with the finalizer's data.
    pub(super) unsafe fn snapi_host_invoke_wasm_finalizer(
        _ctx: *mut c_void,
        _guest_env: u32,
        wasm_fn: u32,
        data: u32,
        _hint: u32,
    ) -> u32 {
        run_guest_function(wasm_fn, data)
    }

    /// Makes a native function whose callback runs `body` with its cbinfo id,
    /// and returns the function's value id.
    fn native_function(env: SnapiEnv, body: impl Fn(u32) -> u32 + 'static) -> u32 {
        // Any non-null context: the guest functions above do not read it.
        unsafe { env_mut(env) }.unwrap().agent.active_callback_ctx = env.cast();
        let reg = unsafe { snapi_bridge_alloc_cb_reg_id(env) };
        unsafe { snapi_bridge_register_callback(env, reg, 0, guest_function(body), 0) };
        let mut function = 0;
        assert_eq!(
            unsafe { snapi_bridge_create_function(env, ptr::null(), 0, reg, &mut function) },
            NAPI_OK
        );
        function
    }

    /// Calls the function `function` with no arguments.
    fn call(env: SnapiEnv, function: u32) {
        let mut out = 0;
        assert_eq!(
            unsafe { snapi_bridge_call_function(env, 0, function, 0, ptr::null(), &mut out) },
            NAPI_OK
        );
    }

    fn value(env: SnapiEnv, id: u32) -> JsValue {
        unsafe { env_mut(env) }
            .unwrap()
            .agent
            .get(id)
            .unwrap()
            .clone()
    }

    /// The value id of what napi_get_global returns now.
    fn global_id(env: SnapiEnv) -> u32 {
        let mut global = 0;
        assert_eq!(
            unsafe { snapi_bridge_get_global(env, &mut global) },
            NAPI_OK
        );
        global
    }

    /// The realm whose global napi_get_global returns now (0: the env's own).
    fn current_realm(env: SnapiEnv) -> u32 {
        realm_of(env, global_id(env)).unwrap()
    }

    fn enter(env: SnapiEnv, realm: u32) -> Result<u64, i32> {
        let mut scope = 0;
        match unsafe { snapi_bridge_unofficial_enter_realm(env, realm, &mut scope) } {
            NAPI_OK => Ok(scope),
            status => Err(status),
        }
    }

    fn leave(env: SnapiEnv, scope: u64) -> i32 {
        unsafe { snapi_bridge_unofficial_leave_realm(env, scope) }
    }

    #[wasm_bindgen_test]
    fn lazy_properties_bridge_validates_handles_and_records_exceptions() {
        with_env(|env, state| {
            let object = state.agent.insert(Object::new().into());
            let names = state
                .agent
                .insert(Array::of1(&JsValue::from_str("answer")).into());
            let key = state.agent.insert(JsValue::from_str("answer"));
            let initializer = state
                .agent
                .insert(Function::new_no_args("return 42").into());
            let number = state.agent.insert(JsValue::from_f64(1.0));
            let mut lazy = 99;
            unsafe {
                assert_eq!(
                    snapi_bridge_unofficial_define_lazy_data_properties(
                        ptr::null_mut(),
                        object,
                        names,
                        initializer,
                        7
                    ),
                    NAPI_INVALID_ARG
                );
                for bad in [0, u32::MAX] {
                    assert_eq!(
                        snapi_bridge_unofficial_define_lazy_data_properties(
                            env,
                            bad,
                            names,
                            initializer,
                            7
                        ),
                        NAPI_INVALID_ARG
                    );
                }
                assert_eq!(
                    snapi_bridge_unofficial_define_lazy_data_properties(
                        env,
                        object,
                        names,
                        initializer,
                        8
                    ),
                    NAPI_INVALID_ARG
                );
                assert_eq!(
                    snapi_bridge_unofficial_define_lazy_data_properties(
                        env,
                        number,
                        names,
                        initializer,
                        7
                    ),
                    NAPI_OBJECT_EXPECTED
                );
                assert_eq!(
                    snapi_bridge_unofficial_define_lazy_data_properties(
                        env,
                        object,
                        object,
                        initializer,
                        7
                    ),
                    NAPI_ARRAY_EXPECTED
                );
                assert_eq!(
                    snapi_bridge_unofficial_define_lazy_data_properties(
                        env, object, names, object, 7
                    ),
                    NAPI_FUNCTION_EXPECTED
                );
                assert_eq!(
                    snapi_bridge_unofficial_is_lazy_data_property(env, number, key, &mut lazy),
                    NAPI_OBJECT_EXPECTED
                );
                assert_eq!(lazy, 0);
                assert_eq!(
                    snapi_bridge_unofficial_is_lazy_data_property(env, object, number, &mut lazy),
                    NAPI_NAME_EXPECTED
                );
                assert_eq!(
                    snapi_bridge_unofficial_is_lazy_data_property(
                        env,
                        object,
                        key,
                        ptr::null_mut()
                    ),
                    NAPI_INVALID_ARG
                );
                assert_eq!(
                    snapi_bridge_unofficial_define_lazy_data_properties(
                        env,
                        object,
                        names,
                        initializer,
                        7
                    ),
                    NAPI_OK
                );
                assert_eq!(
                    snapi_bridge_unofficial_is_lazy_data_property(env, object, key, &mut lazy),
                    NAPI_OK
                );
                assert_eq!(lazy, 1);
            }
            assert_eq!(
                Reflect::get(&value(env, object), &value(env, key))
                    .unwrap()
                    .as_f64(),
                Some(42.0)
            );
            assert_eq!(
                unsafe {
                    snapi_bridge_unofficial_is_lazy_data_property(env, object, key, &mut lazy)
                },
                NAPI_OK
            );
            assert_eq!(lazy, 0);

            let names = Function::new_no_args(
                "return Object.defineProperty(['x'], '0', {get() { throw new Error('names getter'); }})"
            ).call0(&JsValue::UNDEFINED).unwrap();
            let names = unsafe { env_mut(env) }.unwrap().agent.insert(names);
            assert_eq!(
                unsafe {
                    snapi_bridge_unofficial_define_lazy_data_properties(
                        env,
                        object,
                        names,
                        initializer,
                        7,
                    )
                },
                NAPI_PENDING_EXCEPTION
            );
            let error = unsafe { env_mut(env) }
                .unwrap()
                .last_exception
                .take()
                .unwrap();
            assert_eq!(Error::from(error).message(), "names getter");
        });
    }

    #[wasm_bindgen_test]
    fn lazy_properties_keep_guest_initializer_realm_and_filter_without_initializing() {
        with_env(|env, state| {
            let object = state.agent.insert(Object::new().into());
            let key = state.agent.insert(JsValue::from_str("answer"));
            let names = state.agent.insert(Array::of1(&value(env, key)).into());
            let answer = state.agent.insert(JsValue::from_f64(42.0));
            let calls = Rc::new(Cell::new(0));
            let realm = new_realm(env, 0).unwrap();
            let scope = enter(env, realm).unwrap();
            let initializer = native_function(env, {
                let calls = calls.clone();
                move |info| {
                    calls.set(calls.get() + 1);
                    assert_eq!(current_realm(env), realm);
                    let (mut argc, mut argv, mut receiver) = (1, [0], 0);
                    assert_eq!(
                        unsafe {
                            snapi_bridge_get_cb_info(
                                env,
                                info,
                                &mut argc,
                                argv.as_mut_ptr(),
                                1,
                                &mut receiver,
                                ptr::null_mut(),
                            )
                        },
                        NAPI_OK
                    );
                    assert_eq!(argc, 1);
                    assert!(Object::is(&value(env, receiver), &value(env, object)));
                    assert_eq!(value(env, argv[0]), value(env, key));
                    answer
                }
            });
            assert_eq!(leave(env, scope), NAPI_OK);
            assert_eq!(
                unsafe {
                    snapi_bridge_unofficial_define_lazy_data_properties(
                        env,
                        object,
                        names,
                        initializer,
                        6,
                    )
                },
                NAPI_OK
            );
            let mut filtered = 0;
            for (filter, count) in [(1, 0), (2, 1), (4, 1)] {
                assert_eq!(
                    unsafe {
                        snapi_bridge_unofficial_get_own_non_index_properties(
                            env,
                            object,
                            filter,
                            &mut filtered,
                        )
                    },
                    NAPI_OK
                );
                assert_eq!(Array::from(&value(env, filtered)).length(), count);
            }
            assert_eq!(calls.get(), 0);
            // The property wrapper retains the guest function's creation realm.
            assert_eq!(
                Reflect::get(&value(env, object), &value(env, key))
                    .unwrap()
                    .as_f64(),
                Some(42.0)
            );
            assert_eq!(
                Reflect::get(&value(env, object), &value(env, key))
                    .unwrap()
                    .as_f64(),
                Some(42.0)
            );
            assert_eq!(calls.get(), 1);
            assert_eq!(current_realm(env), 0);
        });
    }

    // throw_val unwinds without running Rust destructors, so a callback must
    // not throw while it still owns its arguments or its result.
    #[wasm_bindgen_test]
    fn a_callback_that_throws_keeps_no_more_roots_than_one_that_returns() {
        with_env(|env, state| {
            let error = state.agent.insert(Error::new("thrown").into());
            let throwing = native_function(env, move |_| {
                assert_eq!(unsafe { snapi_bridge_throw(env, error) }, NAPI_OK);
                0
            });
            let returning = native_function(env, |_| 0);
            // JavaScript catches the exception: one caught by a wasm-bindgen
            // catch import, as napi_call_function's is, costs a root of its own.
            let call =
                Function::new_with_args("f", "try { return f(1, {}); } catch (e) { return e; }");
            let error = value(env, error);
            // The roots a call leaves behind, and whether it threw `error`.
            let left_behind = |function: u32| {
                let function = value(env, function);
                let before = wasm_bindgen::externref_heap_live_count();
                let result = call.call1(&JsValue::UNDEFINED, &function).unwrap();
                let threw = Object::is(&result, &error);
                drop(result);
                let after = wasm_bindgen::externref_heap_live_count();
                (i64::from(after) - i64::from(before), threw)
            };
            assert_eq!(left_behind(returning), (0, false));
            assert_eq!(left_behind(throwing), (0, true));
        });
    }

    // napi_get_typedarray_info, napi_get_dataview_info and
    // napi_get_buffer_info locate a view's bytes through its internal slots:
    // an own `length` (a Buffer may have one) or `byteLength` changes nothing.
    #[wasm_bindgen_test]
    fn view_info_comes_from_internal_slots() {
        with_env(|env, state| {
            let make = Function::new_no_args(
                "const buffer = new ArrayBuffer(16);\
                 new Uint8Array(buffer).forEach((_, i, a) => { a[i] = i; });\
                 const bytes = new Uint8Array(buffer, 4, 8);\
                 Object.defineProperty(bytes, 'length', { value: 999 });\
                 Object.defineProperty(bytes, 'byteOffset', { value: 999 });\
                 Object.defineProperty(bytes, 'byteLength', { value: 999 });\
                 const view = new DataView(buffer, 2, 6);\
                 Object.defineProperty(view, 'byteLength', { value: 999 });\
                 Object.defineProperty(view, 'byteOffset', { value: 999 });\
                 const detached = new DataView(new ArrayBuffer(4), 1, 2);\
                 detached.buffer.transfer?.();\
                 return [bytes, view, detached];",
            );
            let values: Array = make.call0(&JsValue::UNDEFINED).unwrap().unchecked_into();
            let bytes = state.agent.insert(values.get(0));
            let view = state.agent.insert(values.get(1));
            let detached = state.agent.insert(values.get(2));
            let null32 = std::ptr::null_mut::<u32>();
            let null64 = std::ptr::null_mut::<u64>();

            let (mut kind, mut length, mut offset) = (-1, 0u32, 0u32);
            let mut data = 0u64;
            assert_eq!(
                unsafe {
                    snapi_bridge_get_typedarray_info(
                        env,
                        bytes,
                        &mut kind,
                        &mut length,
                        &mut data,
                        null32,
                        &mut offset,
                        null64,
                    )
                },
                NAPI_OK
            );
            assert_eq!((kind, length, offset), (1, 8, 4));
            let copied = unsafe { std::slice::from_raw_parts(data as *const u8, 8) }.to_vec();
            assert_eq!(copied, (4u8..12).collect::<Vec<_>>());
            unsafe { snapi_bridge_free_buffer(data as *mut c_void) };

            let mut byte_length = 0u32;
            let mut buffer_id = 0u32;
            assert_eq!(
                unsafe {
                    snapi_bridge_get_dataview_info(
                        env,
                        view,
                        &mut byte_length,
                        &mut data,
                        &mut buffer_id,
                        &mut offset,
                        null64,
                    )
                },
                NAPI_OK
            );
            assert_eq!((byte_length, offset), (6, 2));
            let copied = unsafe { std::slice::from_raw_parts(data as *const u8, 6) }.to_vec();
            assert_eq!(copied, (2u8..8).collect::<Vec<_>>());
            unsafe { snapi_bridge_free_buffer(data as *mut c_void) };
            assert!(value(env, buffer_id).is_instance_of::<ArrayBuffer>());

            // napi_get_buffer_info: the bytes the view covers, a DataView too.
            let mut size = 0u32;
            assert_eq!(
                unsafe { snapi_bridge_get_buffer_info(env, bytes, &mut data, &mut size, null64) },
                NAPI_OK
            );
            assert_eq!(size, 8);
            unsafe { snapi_bridge_free_buffer(data as *mut c_void) };
            assert_eq!(
                unsafe { snapi_bridge_get_buffer_info(env, view, &mut data, &mut size, null64) },
                NAPI_OK
            );
            assert_eq!(size, 6);
            unsafe { snapi_bridge_free_buffer(data as *mut c_void) };

            // A DataView over a detached buffer is still one, of no bytes.
            let mut is_view = 0;
            assert_eq!(
                unsafe { snapi_bridge_is_dataview(env, detached, &mut is_view) },
                NAPI_OK
            );
            assert_eq!(is_view, 1);
            assert_eq!(
                unsafe {
                    snapi_bridge_get_dataview_info(
                        env,
                        detached,
                        &mut byte_length,
                        null64,
                        null32,
                        &mut offset,
                        null64,
                    )
                },
                NAPI_OK
            );
            assert_eq!((byte_length, offset), (0, 0));

            // Neither call takes the other's view.
            assert_eq!(
                unsafe {
                    snapi_bridge_get_dataview_info(
                        env,
                        bytes,
                        &mut byte_length,
                        null64,
                        null32,
                        null32,
                        null64,
                    )
                },
                NAPI_INVALID_ARG
            );
            assert_eq!(
                unsafe {
                    snapi_bridge_get_typedarray_info(
                        env,
                        view,
                        &mut kind,
                        &mut length,
                        null64,
                        null32,
                        null32,
                        null64,
                    )
                },
                NAPI_INVALID_ARG
            );
        });
    }

    #[wasm_bindgen_test]
    fn get_new_target_reports_the_constructor_or_null() {
        with_env(|env, state| {
            let target = state.agent.insert(Object::new().into());
            for (id, new_target) in [(7, target), (8, 0)] {
                state.agent.callback_infos.insert(
                    id,
                    CallbackInfo {
                        args: Vec::new(),
                        this_value: 0,
                        new_target,
                        data: 0,
                    },
                );
            }
            let mut out = u32::MAX;
            assert_eq!(
                unsafe { snapi_bridge_get_new_target(env, 7, &mut out) },
                NAPI_OK
            );
            assert_eq!(out, target);
            // A plain call succeeds with a null napi_value.
            assert_eq!(
                unsafe { snapi_bridge_get_new_target(env, 8, &mut out) },
                NAPI_OK
            );
            assert_eq!(out, 0);
            assert_eq!(
                unsafe { snapi_bridge_get_new_target(env, 9, &mut out) },
                NAPI_INVALID_ARG
            );
        });
    }

    #[wasm_bindgen_test]
    fn get_cb_info_reports_the_actual_count_and_undefined_for_missing_arguments() {
        with_env(|env, state| {
            let first = state.agent.insert(Object::new().into());
            let second = state.agent.insert(Object::new().into());
            for (id, args) in [(7, vec![first]), (8, vec![first, second])] {
                state.agent.callback_infos.insert(
                    id,
                    CallbackInfo {
                        args,
                        this_value: 0,
                        new_target: 0,
                        data: 0,
                    },
                );
            }
            // More slots than arguments: the rest are undefined.
            let (mut argc, mut argv) = (3u32, [u32::MAX; 3]);
            let status = unsafe {
                snapi_bridge_get_cb_info(
                    env,
                    7,
                    &mut argc,
                    argv.as_mut_ptr(),
                    3,
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            };
            assert_eq!(status, NAPI_OK);
            assert_eq!(argc, 1);
            assert_eq!(argv[0], first);
            for id in &argv[1..] {
                assert!(state.agent.get(*id).is_some_and(JsValue::is_undefined));
            }
            // Fewer slots than arguments: argc is still the actual count.
            let (mut argc, mut argv) = (1u32, [u32::MAX; 1]);
            let status = unsafe {
                snapi_bridge_get_cb_info(
                    env,
                    8,
                    &mut argc,
                    argv.as_mut_ptr(),
                    1,
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            };
            assert_eq!(status, NAPI_OK);
            assert_eq!(argc, 2);
            assert_eq!(argv[0], first);
        });
    }

    #[wasm_bindgen_test]
    fn release_is_refused_while_guest_code_runs() {
        // Envs share one realm, so guest code reached through one env can
        // release the other: both are refused while it runs.
        let new_env = || Box::into_raw(Box::new(HostJsEnv::new())).cast::<SnapiEnvState>();
        let (first, second) = (new_env(), new_env());
        unsafe {
            assert_eq!(snapi_bridge_unofficial_env_release_refused(first), 0);
            call_guest(|| {
                for env in [first, second] {
                    assert_eq!(snapi_bridge_unofficial_env_release_refused(env), 1);
                    assert_eq!(snapi_bridge_unofficial_release_env(env), NAPI_INVALID_ARG);
                }
            });
            assert_eq!(snapi_bridge_unofficial_env_release_refused(first), 0);
            assert_eq!(snapi_bridge_unofficial_release_env(first), NAPI_OK);
            assert_eq!(snapi_bridge_unofficial_release_env(second), NAPI_OK);
        }
    }

    #[wasm_bindgen_test]
    fn throwing_javascript_becomes_a_pending_exception() {
        with_env(|env, state| {
            let make = |source: &str| js_sys::eval(source).unwrap();
            let proxy = state.agent.insert(make(
                "new Proxy([], { get() { throw new Error('get'); }, \
                 getPrototypeOf() { throw new Error('getPrototypeOf'); }, \
                 setPrototypeOf() { throw new Error('setPrototypeOf'); }, \
                 preventExtensions() { throw new Error('preventExtensions'); }, \
                 ownKeys() { throw new Error('ownKeys'); } })",
            ));
            let typed_array = state.agent.insert(make("new Uint8Array(4)"));
            let object = state.agent.insert(make("({})"));
            let frozen = state.agent.insert(make("Object.freeze({})"));
            let number = state.agent.insert(JsValue::from_f64(5.0));
            let parent = state.agent.insert(make("({})"));
            let child = state.agent.insert(make("({})"));
            let ctor = state.agent.insert(make(
                "(() => { const f = function () {}; \
                 Object.defineProperty(f, Symbol.hasInstance, { value() { throw new Error('hasInstance'); } }); \
                 return f; })()",
            ));
            let throwing_ctor = state
                .agent
                .insert(make("(function () { throw new Error('construct'); })"));
            let revoked = state.agent.insert(make(
                "(() => { const { proxy, revoke } = Proxy.revocable([], {}); revoke(); return proxy; })()",
            ));
            let null = state.agent.insert(JsValue::NULL);
            let check = |message: &str, status: i32| {
                assert_eq!(status, NAPI_PENDING_EXCEPTION, "{message}");
                let error = unsafe { env_mut(env) }
                    .unwrap()
                    .last_exception
                    .take()
                    .expect("exception recorded");
                let text = Error::from(error).message().as_string().unwrap();
                assert!(text.contains(message), "{text} lacks {message}");
            };
            let (mut out, mut flag) = (0u32, 0i32);
            unsafe {
                check(
                    "getPrototypeOf",
                    snapi_bridge_get_prototype(env, proxy, &mut out),
                );
                check("get", snapi_bridge_get_array_length(env, proxy, &mut out));
                check("preventExtensions", snapi_bridge_object_seal(env, proxy));
                check(
                    "hasInstance",
                    snapi_bridge_instanceof(env, object, ctor, &mut flag),
                );
                check(
                    "Cannot freeze",
                    snapi_bridge_object_freeze(env, typed_array),
                );
                check(
                    "construct",
                    snapi_bridge_new_instance(env, throwing_ctor, 0, std::ptr::null(), &mut out),
                );
                check(
                    "ownKeys",
                    snapi_bridge_get_property_names(env, proxy, &mut out),
                );
                // As V8 under Node: a refused prototype change, or a throwing
                // setPrototypeOf trap, fails with no exception pending, and a
                // prototype that is neither an object nor null is ignored.
                assert_eq!(
                    snapi_bridge_node_api_set_prototype(env, proxy, object),
                    NAPI_GENERIC_FAILURE
                );
                assert_eq!(
                    snapi_bridge_node_api_set_prototype(env, frozen, object),
                    NAPI_GENERIC_FAILURE
                );
                assert_eq!(
                    snapi_bridge_node_api_set_prototype(env, child, parent),
                    NAPI_OK
                );
                assert_eq!(
                    snapi_bridge_node_api_set_prototype(env, parent, child),
                    NAPI_GENERIC_FAILURE,
                    "a prototype cycle is refused"
                );
                assert_eq!(
                    snapi_bridge_node_api_set_prototype(env, object, number),
                    NAPI_OK
                );
                assert!(env_mut(env).unwrap().last_exception.is_none());
                // Type checks don't throw, even on a revoked Proxy, and
                // report a status rather than an exception.
                flag = 1;
                assert_eq!(snapi_bridge_is_array(env, revoked, &mut flag), NAPI_OK);
                assert_eq!(flag, 0);
                assert_eq!(
                    snapi_bridge_get_array_length(env, revoked, &mut out),
                    NAPI_ARRAY_EXPECTED
                );
                assert_eq!(
                    snapi_bridge_get_array_length(env, object, &mut out),
                    NAPI_ARRAY_EXPECTED
                );
                assert_eq!(
                    snapi_bridge_get_property_names(env, null, &mut out),
                    NAPI_OBJECT_EXPECTED
                );
                // As in Node, null has no prototype and can't be frozen,
                // sealed or given a prototype.
                assert_eq!(
                    snapi_bridge_get_prototype(env, null, &mut out),
                    NAPI_OBJECT_EXPECTED
                );
                assert_eq!(snapi_bridge_object_freeze(env, null), NAPI_OBJECT_EXPECTED);
                assert_eq!(snapi_bridge_object_seal(env, null), NAPI_OBJECT_EXPECTED);
                assert_eq!(
                    snapi_bridge_node_api_set_prototype(env, null, object),
                    NAPI_OBJECT_EXPECTED
                );
                // A prototype that is an object or null is accepted.
                assert_eq!(
                    snapi_bridge_node_api_set_prototype(env, object, null),
                    NAPI_OK
                );
            }
            assert!(unsafe { env_mut(env) }.unwrap().last_exception.is_none());
        });
    }

    #[wasm_bindgen_test]
    fn objects_keep_their_handle_while_it_is_live() {
        with_env(|_, state| objects_keep_their_handle(state));
    }

    fn objects_keep_their_handle(state: &mut HostJsEnv) {
        let object: JsValue = Object::new().into();
        let id = state.agent.insert(object.clone());
        assert_eq!(state.agent.insert(object.clone()), id);
        assert_ne!(
            state.agent.insert_primitive("x".into()),
            state.agent.insert_primitive("x".into())
        );

        let frame = state.agent.open_value_frame();
        let scoped: JsValue = Object::new().into();
        let stale = state.agent.insert(scoped.clone());
        state.agent.externals.insert(stale, 7);
        assert!(state.agent.close_value_frame(frame));
        assert!(state.agent.get(stale).is_none());
        // A closed frame's handle is stale: the object moves, with its data.
        let fresh = state.agent.insert(scoped.clone());
        assert_ne!(fresh, stale);
        assert!(Object::is(state.agent.get(fresh).unwrap(), &scoped));
        assert_eq!(state.agent.externals.get(&fresh), Some(&7));
        assert_eq!(state.agent.insert(scoped), fresh);
    }

    #[wasm_bindgen_test]
    fn wrap_ids_are_recorded_once_per_object() {
        with_env(|_, state| wrap_ids_are_recorded_once(state));
    }

    fn wrap_ids_are_recorded_once(state: &mut HostJsEnv) {
        let object = state.agent.insert(Object::new().into());
        let number = state.agent.insert_primitive(JsValue::from_f64(1.0));
        assert_eq!(state.agent.wrap_id(object, false), None);
        let id = state.agent.wrap_id(object, true).unwrap();
        assert_eq!(state.agent.wrap_id(object, false), Some(id));
        assert_eq!(state.agent.wrap_id(object, true), Some(id));
        assert_eq!(state.agent.wrap_id(number, true), None);
        let other = state.agent.insert(Object::new().into());
        assert_eq!(state.agent.wrap_id(other, true), Some(id + 1));
    }

    fn assert_finalizers_indexed(agent: &HostJsAgent) {
        assert_eq!(
            agent.guest_finalizer_indices.len(),
            agent.guest_finalizers.len()
        );
        for (index, record) in agent.guest_finalizers.iter().enumerate() {
            assert_eq!(agent.guest_finalizer_indices.get(&record.id), Some(&index));
        }
    }

    #[wasm_bindgen_test]
    fn finalizers_are_taken_once_collected() {
        with_env(|_, state| {
            let agent = &mut state.agent;
            for data in 0..1000 {
                let object = agent.insert(Object::new().into());
                assert!(agent.register_guest_finalizer(object, 1, 2, data, 0, None));
            }
            // Nothing was collected, so there is nothing to take.
            assert!(agent.take_ready_guest_finalizer(false).is_none());
            // Queue two ids as the host does when it collects their objects.
            let ids: Vec<u64> = agent.guest_finalizers.iter().map(|r| r.id).collect();
            agent.guest_finalizer_queue.retry(ids[10]);
            agent.guest_finalizer_queue.retry(ids[999]);
            assert_eq!(agent.take_ready_guest_finalizer(false).unwrap().data, 10);
            assert_eq!(agent.take_ready_guest_finalizer(false).unwrap().data, 999);
            assert!(agent.take_ready_guest_finalizer(false).is_none());
            assert_finalizers_indexed(agent);
            // Releasing the env takes the rest.
            let mut rest = 0;
            while agent.take_ready_guest_finalizer(true).is_some() {
                rest += 1;
            }
            assert_eq!(rest, 998);
            assert!(agent.guest_finalizer_indices.is_empty());
        });
    }

    #[wasm_bindgen_test]
    fn remove_wrap_drops_its_finalizer() {
        with_env(|env, state| {
            let agent = &mut state.agent;
            let other = agent.insert(Object::new().into());
            assert!(agent.register_guest_finalizer(other, 1, 2, 7, 0, None));
            let object = agent.insert(Object::new().into());
            let wrap_id = agent.wrap_id(object, true).unwrap();
            assert!(agent.register_guest_finalizer(object, 1, 2, 8, 0, Some(wrap_id)));
            agent.wraps.insert(wrap_id, 42);
            // Even after its collection was reported, removing the wrap
            // cancels the finalizer.
            let first = agent.wrap_finalizers[&wrap_id];
            agent.guest_finalizer_queue.retry(first);
            let mut native = 0u64;
            assert_eq!(
                unsafe { snapi_bridge_remove_wrap(env, object, &mut native) },
                NAPI_OK
            );
            assert_eq!(native, 42);
            let agent = &mut unsafe { env_mut(env) }.unwrap().agent;
            assert!(agent.wrap_finalizers.is_empty());
            assert!(agent.take_ready_guest_finalizer(false).is_none());
            assert_finalizers_indexed(agent);
            // Wrapping the object again registers a new finalizer under the
            // same wrap id; a late report of the first one finds nothing.
            assert!(agent.register_guest_finalizer(object, 1, 2, 9, 0, Some(wrap_id)));
            agent.wraps.insert(wrap_id, 43);
            let second = agent.wrap_finalizers[&wrap_id];
            assert_ne!(second, first);
            agent.guest_finalizer_queue.retry(first);
            assert!(agent.take_ready_guest_finalizer(false).is_none());
            agent.guest_finalizer_queue.retry(second);
            assert_eq!(agent.take_ready_guest_finalizer(false).unwrap().data, 9);
            assert!(agent.wrap_finalizers.is_empty());
            assert_eq!(agent.take_ready_guest_finalizer(true).unwrap().data, 7);
            assert!(agent.take_ready_guest_finalizer(true).is_none());
        });
    }

    #[wasm_bindgen_test]
    fn buffer_finalizers_are_taken_once_collected() {
        with_env(|env, state| {
            let agent = &mut state.agent;
            let handles: Vec<u32> = (0..3).map(|_| agent.insert(Object::new().into())).collect();
            for (ptr, &handle) in handles.iter().enumerate() {
                assert_eq!(
                    unsafe {
                        snapi_bridge_register_guest_buffer_finalizer(env, handle, ptr as u32, 1)
                    },
                    NAPI_OK
                );
            }
            let agent = &mut unsafe { env_mut(env) }.unwrap().agent;
            let id = agent.guest_buffer_finalizers[1].id;
            agent.guest_buffer_finalizer_queue.retry(id);
            let take = |force| {
                let (mut handle, mut ptr, mut recyclable) = (0, 0, 0);
                let status = unsafe {
                    snapi_bridge_take_ready_guest_buffer_finalizer(
                        env,
                        force,
                        &mut handle,
                        &mut ptr,
                        &mut recyclable,
                    )
                };
                (status == NAPI_OK).then_some((handle, ptr, recyclable))
            };
            assert_eq!(take(0), Some((handles[1], 1, 1)));
            assert_eq!(take(0), None, "nothing else was collected");
            // Releasing the env takes the rest, in any order.
            let mut rest = vec![take(1).unwrap(), take(1).unwrap()];
            rest.sort();
            assert_eq!(rest, [(handles[0], 0, 1), (handles[2], 2, 1)]);
            assert_eq!(take(1), None);
        });
    }

    #[wasm_bindgen_test]
    fn is_detached_arraybuffer_reports_like_the_v8_backend() {
        with_env(|env, state| {
            let cases = [
                ("new ArrayBuffer(16)", NAPI_OK, 0),
                ("new ArrayBuffer(0)", NAPI_OK, 0),
                ("new ArrayBuffer(4, { maxByteLength: 16 })", NAPI_OK, 0),
                (
                    "(() => { const b = new ArrayBuffer(4, { maxByteLength: 16 }); \
                     b.resize(0); return b; })()",
                    NAPI_OK,
                    0,
                ),
                (
                    "(() => { const b = new ArrayBuffer(16); \
                     structuredClone(b, { transfer: [b] }); return b; })()",
                    NAPI_OK,
                    1,
                ),
                (
                    "(() => { const b = new ArrayBuffer(0); \
                     structuredClone(b, { transfer: [b] }); return b; })()",
                    NAPI_OK,
                    1,
                ),
                (
                    "(() => { const b = new ArrayBuffer(4, { maxByteLength: 16 }); \
                     b.transfer(); return b; })()",
                    NAPI_OK,
                    1,
                ),
                // Not ArrayBuffers: the result is left alone.
                ("new SharedArrayBuffer(16)", NAPI_ARRAYBUFFER_EXPECTED, -1),
                ("new Uint8Array(16)", NAPI_ARRAYBUFFER_EXPECTED, -1),
                ("({ byteLength: 16 })", NAPI_ARRAYBUFFER_EXPECTED, -1),
                (
                    "new Proxy(new ArrayBuffer(16), {})",
                    NAPI_ARRAYBUFFER_EXPECTED,
                    -1,
                ),
                ("undefined", NAPI_ARRAYBUFFER_EXPECTED, -1),
                ("null", NAPI_ARRAYBUFFER_EXPECTED, -1),
                ("16", NAPI_ARRAYBUFFER_EXPECTED, -1),
            ];
            for (source, status, expected) in cases {
                let id = state.agent.insert(js_sys::eval(source).unwrap());
                let mut result = -1;
                assert_eq!(
                    unsafe { snapi_bridge_is_detached_arraybuffer(env, id, &mut result) },
                    status,
                    "{source}"
                );
                assert_eq!(result, expected, "{source}");
            }
            let mut result = -1;
            assert_eq!(
                unsafe { snapi_bridge_is_detached_arraybuffer(env, 0, &mut result) },
                NAPI_INVALID_ARG
            );
        });
    }

    #[wasm_bindgen_test]
    fn number_getters_convert_like_node() {
        with_env(|env, state| {
            let big = state
                .agent
                .insert_primitive(JsValue::from_f64(4294967301.0));
            let negative = state.agent.insert_primitive(JsValue::from_f64(-1.0));
            let infinite = state
                .agent
                .insert_primitive(JsValue::from_f64(f64::INFINITY));
            let text = state.agent.insert_primitive("1".into());
            let (mut int32, mut uint32, mut int64) = (0i32, 0u32, 1i64);
            unsafe {
                assert_eq!(snapi_bridge_get_value_int32(env, big, &mut int32), NAPI_OK);
                assert_eq!(
                    snapi_bridge_get_value_uint32(env, negative, &mut uint32),
                    NAPI_OK
                );
                assert_eq!(
                    snapi_bridge_get_value_int64(env, infinite, &mut int64),
                    NAPI_OK
                );
                assert_eq!(
                    snapi_bridge_get_value_int32(env, text, &mut int32),
                    NAPI_NUMBER_EXPECTED
                );
            }
            assert_eq!((int32, uint32, int64), (5, u32::MAX, 0));
        });
    }

    #[wasm_bindgen_test]
    fn typeof_matches_napi_valuetype() {
        let cases: [(JsValue, i32); 9] = [
            (JsValue::UNDEFINED, 0),
            (JsValue::NULL, 1),
            (JsValue::TRUE, 2),
            (JsValue::from_f64(1.5), 3),
            ("s".into(), 4),
            (js_sys::Symbol::for_("napi").into(), 5),
            (Object::new().into(), 6),
            (Function::new_no_args("").into(), 7),
            (js_sys::BigInt::from(1).into(), 9),
        ];
        for (value, expected) in cases {
            assert_eq!(napi_typeof(&value), expected, "{value:?}");
        }
    }

    #[wasm_bindgen_test]
    fn coerce_to_string_keeps_lone_surrogates() {
        with_env(|env, state| {
            let lone = state
                .agent
                .insert_primitive(js_sys::JsString::from_char_code1(0xd800).into());
            let number = state.agent.insert_primitive(JsValue::from_f64(1.5));
            let mut out = 0;
            assert_eq!(
                unsafe { snapi_bridge_coerce_to_string(env, lone, &mut out) },
                NAPI_OK
            );
            let text: js_sys::JsString = unsafe { env_mut(env) }
                .unwrap()
                .agent
                .get(out)
                .unwrap()
                .clone()
                .unchecked_into();
            assert_eq!((text.length(), text.char_code_at(0)), (1, 0xd800 as f64));
            assert_eq!(
                unsafe { snapi_bridge_coerce_to_string(env, number, &mut out) },
                NAPI_OK
            );
            let text = unsafe { env_mut(env) }
                .unwrap()
                .agent
                .get(out)
                .and_then(JsValue::as_string);
            assert_eq!(text.as_deref(), Some("1.5"));
        });
    }

    #[wasm_bindgen_test]
    fn coerce_to_string_rejects_a_symbol_as_to_string_does() {
        with_env(|env, state| {
            let symbol = state
                .agent
                .insert_primitive(js_sys::Symbol::for_("napi").into());
            let mut out = 0;
            assert_eq!(
                unsafe { snapi_bridge_coerce_to_string(env, symbol, &mut out) },
                NAPI_PENDING_EXCEPTION
            );
            let error = unsafe { env_mut(env) }
                .unwrap()
                .last_exception
                .take()
                .expect("an exception");
            assert!(error.is_instance_of::<js_sys::TypeError>(), "{error:?}");
        });
    }

    /// Runs `source` in the realm `realm` (the env's own for 0).
    fn run_in(env: SnapiEnv, realm: u32, source: &str) -> Result<JsValue, i32> {
        let state = unsafe { env_mut(env) }.unwrap();
        let script = state.agent.insert_primitive(source.into());
        let mut out = 0;
        let status = unsafe {
            snapi_bridge_unofficial_run_script(
                env, realm, script, 0, 0, 0, 0, -1, 1, 0, 0, 0, &mut out,
            )
        };
        if status != NAPI_OK {
            return Err(status);
        }
        Ok(unsafe { env_mut(env) }
            .unwrap()
            .agent
            .get(out)
            .unwrap()
            .clone())
    }

    fn new_realm(env: SnapiEnv, sandbox: u32) -> Result<u32, i32> {
        let (mut realm, mut global) = (0, 0);
        let status = unsafe {
            snapi_bridge_unofficial_create_realm(
                env,
                sandbox,
                0,
                0,
                0,
                1,
                1,
                0,
                &mut realm,
                &mut global,
            )
        };
        if status != NAPI_OK {
            return Err(status);
        }
        assert_eq!(realm, global);
        Ok(realm)
    }

    fn realm_of(env: SnapiEnv, value: u32) -> Result<u32, i32> {
        let mut realm = u32::MAX;
        match unsafe { snapi_bridge_unofficial_get_realm(env, value, &mut realm) } {
            NAPI_OK => Ok(realm),
            status => Err(status),
        }
    }

    #[wasm_bindgen_test]
    fn realm_ids_name_the_realm_of_their_global_or_sandbox() {
        with_env(|env, state| {
            let sandbox: JsValue = Object::new().into();
            Reflect::set(&sandbox, &"x".into(), &JsValue::from_f64(2.0)).unwrap();
            let sandbox_id = state.agent.insert(sandbox);
            let realm = new_realm(env, sandbox_id).unwrap();
            assert_eq!(realm, sandbox_id);
            assert_eq!(run_in(env, realm, "x + 1").unwrap().as_f64(), Some(3.0));
            assert_eq!(
                run_in(env, 0, "typeof x").unwrap().as_string().as_deref(),
                Some("undefined")
            );
            assert_eq!(realm_of(env, sandbox_id), Ok(sandbox_id));

            // A sandbox belongs to one realm.
            assert_eq!(new_realm(env, sandbox_id), Err(NAPI_INVALID_ARG));

            // A realm with a fresh global is named by its global.
            let fresh = new_realm(env, 0).unwrap();
            let global = run_in(env, fresh, "globalThis").unwrap();
            let state = unsafe { env_mut(env) }.unwrap();
            assert!(Object::is(&global, state.agent.get(fresh).unwrap()));
            assert_eq!(realm_of(env, fresh), Ok(fresh));

            // Other objects and the env's own global name no realm.
            let state = unsafe { env_mut(env) }.unwrap();
            let other = state.agent.insert(Object::new().into());
            let number = state.agent.insert_primitive(JsValue::from_f64(1.0));
            assert_eq!(realm_of(env, other), Ok(0));
            assert_eq!(realm_of(env, number), Err(NAPI_OBJECT_EXPECTED));
            assert_eq!(run_in(env, other, "1").unwrap_err(), NAPI_INVALID_ARG);
            let mut env_global = 0;
            assert_eq!(
                unsafe { snapi_bridge_get_global(env, &mut env_global) },
                NAPI_OK
            );
            assert_eq!(realm_of(env, env_global), Ok(0));
            // It may still be a sandbox, as with vm.createContext(globalThis),
            // and the env keeps evaluating in its own context.
            assert!(new_realm(env, env_global).is_ok());
            let own = run_in(env, 0, "globalThis").unwrap();
            let state = unsafe { env_mut(env) }.unwrap();
            assert!(Object::is(&own, state.agent.get(env_global).unwrap()));
        });
    }

    /// The env's own global as a realm's sandbox, for the deprecated
    /// imports: named, it names that realm. Nothing names the env's realm,
    /// also while that realm is entered, since napi_get_global returns the
    /// sandbox there, the env's own global (as on QuickJS; V8 takes the
    /// realm).
    #[wasm_bindgen_test]
    fn the_env_global_as_a_sandbox_for_the_deprecated_imports() {
        use crate::guest::compat::{current_realm, realm_from_context};
        with_env(|env, _| {
            let env_global = global_id(env);
            let realm = new_realm(env, env_global).unwrap();
            assert_ne!(realm, 0);
            assert_eq!(realm_from_context(env, env_global, true), Ok(realm));
            assert_eq!(current_realm(env), Ok(0));
            let scope = enter(env, realm).unwrap();
            assert_eq!(realm_from_context(env, env_global, true), Ok(realm));
            assert_eq!(current_realm(env), Ok(0));
            assert_eq!(leave(env, scope), NAPI_OK);
        });
    }

    #[wasm_bindgen_test]
    fn functions_and_bytecode_compile_for_their_realm() {
        with_env(|env, state| {
            let sandbox: JsValue = Object::new().into();
            Reflect::set(&sandbox, &"x".into(), &JsValue::from_f64(5.0)).unwrap();
            let sandbox_id = state.agent.insert(sandbox);
            let realm = new_realm(env, sandbox_id).unwrap();

            let state = unsafe { env_mut(env) }.unwrap();
            let body = state.agent.insert_primitive("return x * 2;".into());
            let mut compiled = 0;
            assert_eq!(
                unsafe {
                    snapi_bridge_unofficial_compile_function(
                        env,
                        realm,
                        body,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        &mut compiled,
                    )
                },
                NAPI_OK
            );
            let state = unsafe { env_mut(env) }.unwrap();
            let function: Function =
                Reflect::get(state.agent.get(compiled).unwrap(), &"function".into())
                    .unwrap()
                    .unchecked_into();
            assert_eq!(
                function.call0(&JsValue::UNDEFINED).unwrap().as_f64(),
                Some(10.0)
            );

            let source = state.agent.insert_primitive("x".into());
            let open = |realm_id: u32, out: &mut u32| {
                let (mut rejected, mut module) = (0, 0);
                unsafe {
                    snapi_bridge_unofficial_bytecode_open(
                        env,
                        realm_id,
                        source,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        ptr::null(),
                        0,
                        0,
                        0,
                        out,
                        &mut rejected,
                        &mut module,
                    )
                }
            };
            let mut bytecode = 0;
            assert_eq!(open(realm, &mut bytecode), NAPI_OK);
            let state = unsafe { env_mut(env) }.unwrap();
            let other = state.agent.insert(Object::new().into());
            let mut unused = 0;
            assert_eq!(open(other, &mut unused), NAPI_INVALID_ARG);
            let mut out = 0;
            assert_eq!(
                unsafe {
                    snapi_bridge_unofficial_run_script(
                        env, realm, 0, bytecode, 0, 0, 0, -1, 1, 0, 0, 0, &mut out,
                    )
                },
                NAPI_OK
            );
            let state = unsafe { env_mut(env) }.unwrap();
            assert_eq!(state.agent.get(out).unwrap().as_f64(), Some(5.0));
        });
    }

    #[wasm_bindgen_test]
    fn get_global_returns_the_global_of_the_entered_realm() {
        with_env(|env, state| {
            let sandbox = state.agent.insert(Object::new().into());
            let sandboxed = new_realm(env, sandbox).unwrap();
            let fresh = new_realm(env, 0).unwrap();
            let own = value(env, global_id(env));

            let outer = enter(env, fresh).unwrap();
            assert!(Object::is(&value(env, global_id(env)), &value(env, fresh)));
            assert_eq!(current_realm(env), fresh);
            // napi_run_script runs in the current realm.
            let script = state.agent.insert_primitive("globalThis".into());
            let mut evaluated = 0;
            assert_eq!(
                unsafe { snapi_bridge_run_script(env, script, &mut evaluated) },
                NAPI_OK
            );
            assert!(Object::is(&value(env, evaluated), &value(env, fresh)));
            let inner = enter(env, sandboxed).unwrap();
            // A sandbox realm's global is its sandbox.
            assert!(Object::is(
                &value(env, global_id(env)),
                &value(env, sandbox)
            ));
            assert_eq!(current_realm(env), sandboxed);
            // Realm id 0 is the env's own realm, also from inside another.
            let own_scope = enter(env, 0).unwrap();
            assert!(Object::is(&value(env, global_id(env)), &own));
            assert_eq!(current_realm(env), 0);

            assert_eq!(leave(env, own_scope), NAPI_OK);
            assert_eq!(current_realm(env), sandboxed);
            assert_eq!(leave(env, inner), NAPI_OK);
            assert_eq!(current_realm(env), fresh);
            assert_eq!(leave(env, outer), NAPI_OK);
            assert!(Object::is(&value(env, global_id(env)), &own));
        });
    }

    #[wasm_bindgen_test]
    fn realm_scopes_close_innermost_first() {
        with_env(|env, state| {
            let error = state.agent.insert(Error::new("pending").into());
            let a = new_realm(env, 0).unwrap();
            let b = new_realm(env, 0).unwrap();
            let outer = enter(env, a).unwrap();
            let inner = enter(env, b).unwrap();
            assert!(outer != 0 && inner != 0 && outer != inner);
            // An outer, a null or an unknown token is refused and changes nothing.
            for token in [outer, 0, inner + 100] {
                assert_eq!(leave(env, token), NAPI_INVALID_ARG);
                assert_eq!(current_realm(env), b);
            }
            // Leaving keeps a pending exception pending.
            assert_eq!(unsafe { snapi_bridge_throw(env, error) }, NAPI_OK);
            assert_eq!(leave(env, inner), NAPI_OK);
            let mut pending = 0;
            assert_eq!(
                unsafe { snapi_bridge_is_exception_pending(env, &mut pending) },
                NAPI_OK
            );
            assert_eq!(pending, 1);
            // A scope closes once.
            assert_eq!(leave(env, inner), NAPI_INVALID_ARG);
            assert_eq!(current_realm(env), a);
            assert_eq!(leave(env, outer), NAPI_OK);
            assert_eq!(leave(env, outer), NAPI_INVALID_ARG);
            assert_eq!(current_realm(env), 0);
            // Tokens are not reused.
            let again = enter(env, b).unwrap();
            assert!(again != outer && again != inner);
            assert_eq!(leave(env, again), NAPI_OK);
        });
    }

    #[wasm_bindgen_test]
    fn only_realms_of_the_env_can_be_entered() {
        with_env(|env, state| {
            let object = state.agent.insert(Object::new().into());
            let number = state.agent.insert_primitive(JsValue::from_f64(1.0));
            // A realm of another env, also when this env has a handle to it.
            let other = new_env();
            let foreign = new_realm(other, 0).unwrap();
            let foreign = state.agent.insert(value(other, foreign));
            assert_eq!(
                unsafe { snapi_bridge_unofficial_release_env(other) },
                NAPI_OK
            );
            let own_global = global_id(env);
            for id in [object, number, own_global, foreign, u32::MAX - 1] {
                assert_eq!(enter(env, id), Err(NAPI_INVALID_ARG));
            }
            let realm = new_realm(env, 0).unwrap();
            assert_eq!(
                unsafe { snapi_bridge_unofficial_enter_realm(env, realm, ptr::null_mut()) },
                NAPI_INVALID_ARG
            );
            // Nothing was entered.
            assert_eq!(current_realm(env), 0);
            assert_eq!(leave(env, 1), NAPI_INVALID_ARG);
        });
    }

    #[wasm_bindgen_test]
    fn native_functions_run_in_the_realm_they_were_made_in() {
        with_env(|env, state| {
            let sandbox = state.agent.insert(Object::new().into());
            let a = new_realm(env, sandbox).unwrap();
            let b = new_realm(env, 0).unwrap();
            let seen = Rc::new(RefCell::new(Vec::new()));
            // A callback that records the realm it runs in.
            let record = move |seen: &Rc<RefCell<Vec<u32>>>| {
                let seen = seen.clone();
                move |_: u32| -> u32 {
                    seen.borrow_mut().push(current_realm(env));
                    0
                }
            };
            // A function made inside a callback, with no scope open, belongs to
            // the callback's realm.
            let made_inside = Rc::new(RefCell::new(None));

            let scope = enter(env, a).unwrap();
            let in_a = native_function(env, record(&seen));
            let maker = native_function(env, {
                let (seen, made_inside) = (seen.clone(), made_inside.clone());
                move |_| {
                    let function = native_function(env, record(&seen));
                    *made_inside.borrow_mut() = Some(value(env, function));
                    0
                }
            });
            assert_eq!(leave(env, scope), NAPI_OK);
            let in_env = native_function(env, record(&seen));

            call(env, in_a);
            let scope = enter(env, b).unwrap();
            call(env, in_a);
            call(env, in_env);
            call(env, maker);
            assert_eq!(leave(env, scope), NAPI_OK);
            let made_inside: Function = made_inside.borrow_mut().take().unwrap().unchecked_into();
            made_inside.call0(&JsValue::UNDEFINED).unwrap();
            assert_eq!(*seen.borrow(), [a, a, 0, a]);
            // The callbacks left the realm stack as they found it.
            assert_eq!(current_realm(env), 0);
        });
    }

    #[wasm_bindgen_test]
    fn a_callback_closes_the_scopes_it_leaves_open() {
        with_env(|env, _| {
            let a = new_realm(env, 0).unwrap();
            let b = new_realm(env, 0).unwrap();
            let outer = enter(env, a).unwrap();
            let statuses = Rc::new(RefCell::new(Vec::new()));
            let (left_open, realm_inside) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
            let function = native_function(env, {
                let (statuses, left_open, realm_inside) =
                    (statuses.clone(), left_open.clone(), realm_inside.clone());
                move |_| {
                    let mut statuses = statuses.borrow_mut();
                    // A scope opened outside the callback is not its to close.
                    statuses.push(leave(env, outer));
                    let nested = enter(env, b).unwrap();
                    let inner = enter(env, a).unwrap();
                    statuses.push(leave(env, nested));
                    statuses.push(leave(env, inner));
                    realm_inside.set(current_realm(env));
                    left_open.set(nested);
                    0
                }
            });
            call(env, function);
            assert_eq!(
                *statuses.borrow(),
                [NAPI_INVALID_ARG, NAPI_INVALID_ARG, NAPI_OK]
            );
            assert_eq!(realm_inside.get(), b);
            assert_eq!(current_realm(env), a);
            assert_eq!(leave(env, left_open.get()), NAPI_INVALID_ARG);
            assert_eq!(leave(env, outer), NAPI_OK);
        });
    }

    #[wasm_bindgen_test]
    fn deferred_callbacks_run_in_their_realm_when_drained() {
        with_env(|env, _| {
            let a = new_realm(env, 0).unwrap();
            let b = new_realm(env, 0).unwrap();
            let deferred = Rc::new(Cell::new(false));
            let seen = Rc::new(RefCell::new(Vec::new()));
            let scope = enter(env, a).unwrap();
            let function = native_function(env, {
                let (deferred, seen) = (deferred.clone(), seen.clone());
                move |_| {
                    // The first call does not run, as while JSPI holds the
                    // guest suspended.
                    if !deferred.replace(true) {
                        return CALLBACK_DEFERRED;
                    }
                    seen.borrow_mut().push(current_realm(env));
                    0
                }
            });
            assert_eq!(leave(env, scope), NAPI_OK);

            let outer = enter(env, b).unwrap();
            call(env, function);
            assert!(seen.borrow().is_empty());
            assert_eq!(current_realm(env), b);
            assert_eq!(
                unsafe { snapi_bridge_drain_pending_callbacks(env) },
                NAPI_OK
            );
            assert_eq!(*seen.borrow(), [a]);
            assert_eq!(current_realm(env), b);
            assert_eq!(leave(env, outer), NAPI_OK);
        });
    }

    #[wasm_bindgen_test]
    fn finalizers_run_in_the_env_realm() {
        with_env(|env, state| {
            let seen = Rc::new(Cell::new(u32::MAX));
            let finalizer = guest_function({
                let seen = seen.clone();
                move |_| {
                    seen.set(current_realm(env));
                    0
                }
            });
            let target = state.agent.insert(Object::new().into());
            assert!(
                state
                    .agent
                    .register_guest_finalizer(target, 0, finalizer, 0, 0, None)
            );
            let realm = new_realm(env, 0).unwrap();
            let scope = enter(env, realm).unwrap();
            assert_eq!(unsafe { drain_guest_finalizers(env, true) }, NAPI_OK);
            assert_eq!(seen.get(), 0);
            assert_eq!(current_realm(env), realm);
            assert_eq!(leave(env, scope), NAPI_OK);
        });
    }

    // The env keeps every callback closure for its whole life, so a realm a
    // closure referred to would live as long as the env. Only the function's
    // JS wrapper refers to it; tests/host-js checks that the realm is
    // collected with the wrapper. (Collection is not observable here: these
    // tests cannot await, which the atomics build needs shared memory for.)
    #[wasm_bindgen_test]
    fn only_the_js_wrapper_of_a_native_function_refers_to_its_realm() {
        with_env(|env, _| {
            let roots = wasm_bindgen::externref_heap_live_count;
            let before = roots();
            native_function(env, |_| 0);
            let per_function = roots() - before;

            let ran_in_realm = Rc::new(Cell::new(false));
            for sandboxed in [false, true] {
                let state = unsafe { env_mut(env) }.unwrap();
                let frame = state.agent.open_value_frame();
                let sandbox = if sandboxed {
                    state.agent.insert(Object::new().into())
                } else {
                    0
                };
                let realm = new_realm(env, sandbox).unwrap();
                let scope = enter(env, realm).unwrap();
                let before = roots();
                let function = native_function(env, {
                    let ran_in_realm = ran_in_realm.clone();
                    move |_| {
                        ran_in_realm.set(current_realm(env) != 0);
                        0
                    }
                });
                // The same roots as for a function of the env's own realm.
                assert_eq!(roots() - before, per_function);
                let function: Function = value(env, function).unchecked_into();
                assert_eq!(leave(env, scope), NAPI_OK);
                // With the realm's handles and scope gone, the function still
                // runs in it.
                assert!(
                    unsafe { env_mut(env) }
                        .unwrap()
                        .agent
                        .close_value_frame(frame)
                );
                ran_in_realm.set(false);
                function.call0(&JsValue::UNDEFINED).unwrap();
                assert!(ran_in_realm.get());
            }
        });
    }

    #[wasm_bindgen_test]
    fn a_callback_that_throws_keeps_no_root_for_its_realm() {
        with_env(|env, state| {
            let error = state.agent.insert(Error::new("thrown").into());
            let throwing = move |_: u32| -> u32 {
                assert_eq!(unsafe { snapi_bridge_throw(env, error) }, NAPI_OK);
                0
            };
            let in_env = native_function(env, throwing);
            let realm = new_realm(env, 0).unwrap();
            let scope = enter(env, realm).unwrap();
            let in_realm = native_function(env, throwing);
            assert_eq!(leave(env, scope), NAPI_OK);
            // The roots a throwing call leaves behind, its exception cleared.
            let left_behind = |function: u32| {
                let before = wasm_bindgen::externref_heap_live_count();
                let mut out = 0;
                assert_eq!(
                    unsafe {
                        snapi_bridge_call_function(env, 0, function, 0, ptr::null(), &mut out)
                    },
                    NAPI_PENDING_EXCEPTION
                );
                assert_eq!(
                    unsafe { snapi_bridge_get_and_clear_last_exception(env, &mut out) },
                    NAPI_OK
                );
                assert_eq!(out, error);
                wasm_bindgen::externref_heap_live_count() - before
            };
            assert_eq!(left_behind(in_realm), left_behind(in_env));
            assert_eq!(current_realm(env), 0);
        });
    }

    #[wasm_bindgen_test]
    fn released_callbacks_do_not_keep_externref_roots_and_remain_callable() {
        let before = wasm_bindgen::externref_heap_live_count();
        let mut state = Box::new(HostJsEnv::new());
        let liveness = Rc::downgrade(&state.live_env_addr);
        state
            .live_env_addr
            .set((&*state as *const HostJsEnv) as usize);
        // No guest dispatch is needed: invoke the saved function only after
        // release, when the liveness token must make it return undefined.
        state.callback_regs.insert(
            1,
            CallbackReg {
                guest_env: 0,
                wasm_fn_ptr: 0,
                data: 0,
            },
        );
        let env = Box::into_raw(state).cast::<SnapiEnvState>();
        let mut handle = 0;
        for _ in 0..64 {
            assert_eq!(
                unsafe { snapi_bridge_create_function(env, ptr::null(), 0, 1, &mut handle) },
                NAPI_OK
            );
        }
        let retained: Function = unsafe { env_mut(env) }
            .unwrap()
            .agent
            .get(handle)
            .unwrap()
            .clone()
            .unchecked_into();
        assert_eq!(unsafe { snapi_bridge_unofficial_release_env(env) }, NAPI_OK);
        assert!(
            liveness.upgrade().is_none(),
            "Rust callback captures must be freed during release without waiting for GC"
        );
        assert_eq!(
            wasm_bindgen::externref_heap_live_count(),
            before + 1,
            "only the saved JavaScript function should have a Rust externref root"
        );
        assert!(retained.call0(&JsValue::UNDEFINED).unwrap().is_undefined());
        drop(retained);
        assert_eq!(wasm_bindgen::externref_heap_live_count(), before);
    }

    /// Unsupported trusted-script imports still validate guest pointers and
    /// zero their outputs. Exercise real Wasmer dispatch, not adapter inference.
    #[wasm_bindgen_test]
    fn guest_trusted_script_imports_report_unsupported_and_validate_outputs() {
        use wasmer_engine::{FunctionEnv, Imports, Instance, Memory, MemoryType, Module, Store};
        let mut store = Store::default();
        let memory = Memory::new(&mut store, MemoryType::new(1, None, false).unwrap()).unwrap();
        let env = new_env();
        let mut napi_env = crate::env::NapiEnv::new(
            crate::budget::ResourceBudget::unlimited(),
            None,
            std::sync::Arc::default(),
            std::sync::Arc::default(),
        );
        napi_env.memory = Some(memory.clone());
        let (guest_env, _) = napi_env.register_napi_env(env);
        let fe = FunctionEnv::new(&mut store, napi_env);
        let mut imports = Imports::new();
        crate::guest::napi::register_napi_imports(&mut store, &fe, &mut imports);
        imports.define("env", "memory", memory.clone());
        let module = Module::new(
            &store,
            wat::parse_str(
                r#"(module
          (import "env" "memory" (memory 1))
          (import "napi_extension_wasmer_v0" "unofficial_napi_create_trusted_script"
            (func $create (param i32 i32 i32) (result i32)))
          (import "napi_extension_wasmer_v0" "unofficial_napi_is_executing_js"
            (func $executing (param i32 i32) (result i32)))
          (func (export "create") (param i32 i32) (result i32)
            (call $create (local.get 0) (i32.const 0) (local.get 1)))
          (func (export "executing") (param i32 i32) (result i32)
            (call $executing (local.get 0) (local.get 1))))"#,
            )
            .unwrap(),
        )
        .unwrap();
        let instance = Instance::new(&mut store, &module, &imports).unwrap();
        let create = instance
            .exports
            .get_typed_function::<(u32, u32), i32>(&store, "create")
            .unwrap();
        let executing = instance
            .exports
            .get_typed_function::<(u32, u32), i32>(&store, "executing")
            .unwrap();
        memory.view(&store).write(64, &[0x7f; 4]).unwrap();
        assert_eq!(
            create.call(&mut store, guest_env, 64).unwrap(),
            NAPI_GENERIC_FAILURE
        );
        let mut out = [0xff; 4];
        memory.view(&store).read(64, &mut out).unwrap();
        assert_eq!(out, [0; 4]);
        memory.view(&store).write(64, &[0x7f]).unwrap();
        assert_eq!(
            executing.call(&mut store, guest_env, 64).unwrap(),
            NAPI_GENERIC_FAILURE
        );
        memory.view(&store).read(64, &mut out[..1]).unwrap();
        assert_eq!(out[0], 0);
        for pointer in [0, 65536, u32::MAX] {
            assert_eq!(
                create.call(&mut store, guest_env, pointer).unwrap(),
                NAPI_INVALID_ARG
            );
            assert_eq!(
                executing.call(&mut store, guest_env, pointer).unwrap(),
                NAPI_INVALID_ARG
            );
        }
        // A u32 result needs four bytes; the bool result needs only one.
        assert_eq!(
            create.call(&mut store, guest_env, 65535).unwrap(),
            NAPI_INVALID_ARG
        );
        assert_eq!(
            executing.call(&mut store, guest_env, 65535).unwrap(),
            NAPI_GENERIC_FAILURE
        );
    }

    /// A guest that uses the realm imports as a C guest does: the scope token
    /// comes back through its memory as a u64 and goes out again as an i64.
    const REALM_GUEST: &str = r#"
        (module
          (import "env" "memory" (memory 1))
          (import "napi_extension_wasmer_v0" "unofficial_napi_enter_realm"
            (func $enter (param i32 i32 i32) (result i32)))
          (import "napi_extension_wasmer_v0" "unofficial_napi_leave_realm"
            (func $leave (param i32 i64) (result i32)))
          (import "napi" "napi_get_global" (func $get_global (param i32 i32) (result i32)))
          (func (export "enter") (param i32 i32 i32) (result i32)
            (call $enter (local.get 0) (local.get 1) (local.get 2)))
          ;; Leaves the scope whose token is stored at the pointer.
          (func (export "leave") (param i32 i32) (result i32)
            (call $leave (local.get 0) (i64.load (local.get 1))))
          (func (export "get_global") (param i32 i32) (result i32)
            (call $get_global (local.get 0) (local.get 1))))
    "#;

    #[wasm_bindgen_test]
    fn guest_imports_enter_and_leave_realms() {
        use wasmer_engine::{FunctionEnv, Imports, Instance, Memory, MemoryType, Module, Store};

        const TOKEN: u32 = 64;
        const OTHER_TOKEN: u32 = 72;
        const GLOBAL: u32 = 80;
        let mut store = Store::default();
        let memory = Memory::new(&mut store, MemoryType::new(1, None, false).unwrap()).unwrap();
        let env = new_env();
        let mut napi_env = crate::env::NapiEnv::new(
            crate::budget::ResourceBudget::unlimited(),
            None,
            std::sync::Arc::default(),
            std::sync::Arc::default(),
        );
        napi_env.memory = Some(memory.clone());
        // Dropping the store releases the env.
        let (guest_env, _) = napi_env.register_napi_env(env);
        let function_env = FunctionEnv::new(&mut store, napi_env);
        let mut imports = Imports::new();
        crate::guest::napi::register_napi_imports(&mut store, &function_env, &mut imports);
        imports.define("env", "memory", memory.clone());
        let module = Module::new(&store, wat::parse_str(REALM_GUEST).unwrap()).unwrap();
        let instance = Instance::new(&mut store, &module, &imports).unwrap();
        let enter = instance
            .exports
            .get_typed_function::<(u32, u32, u32), i32>(&store, "enter")
            .unwrap();
        let leave = instance
            .exports
            .get_typed_function::<(u32, u32), i32>(&store, "leave")
            .unwrap();
        let get_global = instance
            .exports
            .get_typed_function::<(u32, u32), i32>(&store, "get_global")
            .unwrap();
        let read = |store: &Store, ptr: u32, bytes: &mut [u8]| {
            memory.view(store).read(ptr.into(), bytes).unwrap();
        };
        let read_u64 = |store: &Store, ptr| {
            let mut bytes = [0; 8];
            read(store, ptr, &mut bytes);
            u64::from_le_bytes(bytes)
        };
        let read_u32 = |store: &Store, ptr| {
            let mut bytes = [0; 4];
            read(store, ptr, &mut bytes);
            u32::from_le_bytes(bytes)
        };
        let realm = new_realm(env, 0).unwrap();

        // Entered by its id, the realm's global is napi_get_global's.
        assert_eq!(
            enter.call(&mut store, guest_env, realm, TOKEN).unwrap(),
            NAPI_OK
        );
        assert_ne!(read_u64(&store, TOKEN), 0);
        assert_eq!(current_realm(env), realm);
        assert_eq!(
            get_global.call(&mut store, guest_env, GLOBAL).unwrap(),
            NAPI_OK
        );
        assert!(Object::is(
            &value(env, read_u32(&store, GLOBAL)),
            &value(env, realm)
        ));
        assert_eq!(leave.call(&mut store, guest_env, TOKEN).unwrap(), NAPI_OK);
        assert_eq!(current_realm(env), 0);

        // A token above 2^63 reaches the guest whole and is a negative i64 on
        // the way back. One that differs only in the sign bit closes nothing.
        let large = 0xfedc_ba98_7654_3210_u64;
        unsafe { env_mut(env) }.unwrap().next_realm_scope = large;
        assert_eq!(
            enter.call(&mut store, guest_env, realm, TOKEN).unwrap(),
            NAPI_OK
        );
        assert_eq!(read_u64(&store, TOKEN), large);
        memory
            .view(&store)
            .write(OTHER_TOKEN.into(), &(large & !(1 << 63)).to_le_bytes())
            .unwrap();
        assert_eq!(
            leave.call(&mut store, guest_env, OTHER_TOKEN).unwrap(),
            NAPI_INVALID_ARG
        );
        assert_eq!(current_realm(env), realm);
        assert_eq!(leave.call(&mut store, guest_env, TOKEN).unwrap(), NAPI_OK);
        assert_eq!(current_realm(env), 0);

        // With no room for the token, or no pointer, nothing stays entered.
        for ptr in [65536 - 4, 0] {
            assert_eq!(
                enter.call(&mut store, guest_env, realm, ptr).unwrap(),
                NAPI_INVALID_ARG
            );
            assert!(unsafe { env_mut(env) }.unwrap().realm_stack.is_empty());
        }
        assert_eq!(current_realm(env), 0);
    }

    /// A guest built against older headers: the deprecated contextify imports
    /// take a realm's global or sandbox as a context, and 0 for the current
    /// realm.
    const CONTEXTIFY_GUEST: &str = r#"
        (module
          (import "env" "memory" (memory 1))
          (import "napi_extension_wasmer_v0" "unofficial_napi_contextify_make_context"
            (func $make_context (param i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
          (import "napi_extension_wasmer_v0" "unofficial_napi_create_realm"
            (func $create_realm (param i32 i32 i32 i32) (result i32)))
          (import "napi_extension_wasmer_v0" "unofficial_napi_contextify_run_script"
            (func $run_script
              (param i32 i32 i32 i32 i32 i32 i64 i32 i32 i32 i32 i32) (result i32)))
          (import "napi_extension_wasmer_v0" "unofficial_napi_contextify_compile_function"
            (func $compile_function
              (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
          ;; (env, sandbox_or_symbol, name, result_ptr)
          (func (export "make_context") (param i32 i32 i32 i32) (result i32)
            (call $make_context (local.get 0) (local.get 1) (local.get 2) (i32.const 0)
              (i32.const 1) (i32.const 1) (i32.const 0) (i32.const 0) (local.get 3)))
          ;; As make_context, with both code generation flags off.
          (func (export "make_restricted_context") (param i32 i32 i32 i32) (result i32)
            (call $make_context (local.get 0) (local.get 1) (local.get 2) (i32.const 0)
              (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0) (local.get 3)))
          ;; (env, options_ptr, realm_ptr, global_ptr)
          (func (export "create_realm") (param i32 i32 i32 i32) (result i32)
            (call $create_realm (local.get 0) (local.get 1) (local.get 2) (local.get 3)))
          ;; (env, sandbox_or_null, source_ptr, filename, result_ptr)
          (func (export "run_script") (param i32 i32 i32 i32 i32) (result i32)
            (call $run_script (local.get 0) (local.get 1) (local.get 2) (local.get 3)
              (i32.const 0) (i32.const 0) (i64.const -1) (i32.const 1) (i32.const 0)
              (i32.const 0) (i32.const 0) (local.get 4)))
          ;; (env, source_ptr, filename, parsing_context, result_ptr)
          (func (export "compile_function") (param i32 i32 i32 i32 i32) (result i32)
            (call $compile_function (local.get 0) (local.get 1) (local.get 2) (i32.const 0)
              (i32.const 0) (local.get 3) (i32.const 0) (i32.const 0) (i32.const 0)
              (local.get 4))))
    "#;

    #[wasm_bindgen_test]
    fn guest_contextify_imports_resolve_contexts_to_realms() {
        use wasmer_engine::{FunctionEnv, Imports, Instance, Memory, MemoryType, Module, Store};

        const SOURCE: u32 = 16;
        const RESULT: u32 = 32;
        let mut store = Store::default();
        let memory = Memory::new(&mut store, MemoryType::new(1, None, false).unwrap()).unwrap();
        let env = new_env();
        let mut napi_env = crate::env::NapiEnv::new(
            crate::budget::ResourceBudget::unlimited(),
            None,
            std::sync::Arc::default(),
            std::sync::Arc::default(),
        );
        napi_env.memory = Some(memory.clone());
        // Dropping the store releases the env.
        let (guest_env, _) = napi_env.register_napi_env(env);
        let function_env = FunctionEnv::new(&mut store, napi_env);
        let mut imports = Imports::new();
        crate::guest::napi::register_napi_imports(&mut store, &function_env, &mut imports);
        imports.define("env", "memory", memory.clone());
        let module = Module::new(&store, wat::parse_str(CONTEXTIFY_GUEST).unwrap()).unwrap();
        let instance = Instance::new(&mut store, &module, &imports).unwrap();
        let make_context = instance
            .exports
            .get_typed_function::<(u32, u32, u32, u32), i32>(&store, "make_context")
            .unwrap();
        let make_restricted_context = instance
            .exports
            .get_typed_function::<(u32, u32, u32, u32), i32>(&store, "make_restricted_context")
            .unwrap();
        let create_realm = instance
            .exports
            .get_typed_function::<(u32, u32, u32, u32), i32>(&store, "create_realm")
            .unwrap();
        let run_script = instance
            .exports
            .get_typed_function::<(u32, u32, u32, u32, u32), i32>(&store, "run_script")
            .unwrap();
        let compile_function = instance
            .exports
            .get_typed_function::<(u32, u32, u32, u32, u32), i32>(&store, "compile_function")
            .unwrap();
        let read_u32 = |store: &Store| {
            let mut bytes = [0; 4];
            memory.view(store).read(RESULT.into(), &mut bytes).unwrap();
            u32::from_le_bytes(bytes)
        };
        // A text unofficial_napi_js_source at SOURCE.
        let set_source = |store: &Store, text: u32| {
            let mut bytes = [0; 12];
            bytes[4..8].copy_from_slice(&text.to_le_bytes());
            memory.view(store).write(SOURCE.into(), &bytes).unwrap();
        };
        let state = unsafe { env_mut(env) }.unwrap();
        let name = state.agent.insert_primitive("compat".into());
        let filename = state.agent.insert_primitive("compat.js".into());
        let script = state
            .agent
            .insert_primitive("typeof marker === 'number' ? marker : 0".into());
        let body = state
            .agent
            .insert_primitive("return typeof marker === 'number' ? marker : 0;".into());
        let sandbox_object = Object::new();
        Reflect::set(&sandbox_object, &"marker".into(), &73.into()).unwrap();
        let sandbox = state.agent.insert(sandbox_object.into());
        let plain = state.agent.insert(Object::new().into());
        let symbol = state.agent.insert(js_sys::Symbol::for_("compat").into());
        let number = state.agent.insert_primitive(1.into());
        set_source(&store, script);
        let run = |store: &mut Store, context: u32| -> Result<JsValue, i32> {
            match run_script
                .call(store, guest_env, context, SOURCE, filename, RESULT)
                .unwrap()
            {
                NAPI_OK => Ok(value(env, read_u32(store))),
                status => Err(status),
            }
        };

        // make_context makes the sandbox a realm's global, and its id names
        // that realm.
        assert_eq!(
            make_context
                .call(&mut store, guest_env, sandbox, name, RESULT)
                .unwrap(),
            NAPI_OK
        );
        let context = read_u32(&store);
        assert!(Object::is(&value(env, context), &value(env, sandbox)));
        assert_eq!(realm_of(env, context), Ok(context));
        assert_eq!(run(&mut store, context), Ok(73.into()));

        // 0 is the current realm, the env's unless a realm is entered. The
        // env's own global names the env's realm; other objects nothing.
        assert_eq!(run(&mut store, 0), Ok(0.into()));
        let scope = enter(env, context).unwrap();
        assert_eq!(run(&mut store, 0), Ok(73.into()));
        set_source(&store, body);
        assert_eq!(
            compile_function
                .call(&mut store, guest_env, SOURCE, filename, 0, RESULT)
                .unwrap(),
            NAPI_OK
        );
        let compiled = value(env, read_u32(&store));
        let function: js_sys::Function = Reflect::get(&compiled, &"function".into())
            .unwrap()
            .unchecked_into();
        assert_eq!(function.call0(&JsValue::UNDEFINED), Ok(73.into()));
        set_source(&store, script);
        let env_global = {
            let inner = enter(env, 0).unwrap();
            let global = global_id(env);
            assert_eq!(leave(env, inner), NAPI_OK);
            global
        };
        assert_eq!(run(&mut store, env_global), Ok(0.into()));
        assert_eq!(leave(env, scope), NAPI_OK);
        assert_eq!(run(&mut store, plain), Err(NAPI_INVALID_ARG));

        // A symbol makes a fresh global; other values and a missing name are
        // refused.
        assert_eq!(
            make_context
                .call(&mut store, guest_env, symbol, name, RESULT)
                .unwrap(),
            NAPI_OK
        );
        let fresh = read_u32(&store);
        assert_ne!(realm_of(env, fresh), Ok(0));
        assert_eq!(run(&mut store, fresh), Ok(0.into()));
        for (sandbox, name) in [(number, name), (0, name), (symbol, 0)] {
            assert_eq!(
                make_context
                    .call(&mut store, guest_env, sandbox, name, RESULT)
                    .unwrap(),
                NAPI_INVALID_ARG
            );
        }

        // Host-JS cannot enforce a code generation restriction: create_realm
        // refuses it, make_context has always ignored it.
        const OPTIONS: u32 = 64;
        for (flags, status) in [
            (0x000u32, NAPI_GENERIC_FAILURE),
            (0x001, NAPI_GENERIC_FAILURE),
            (0x100, NAPI_GENERIC_FAILURE),
            (0x101, NAPI_OK),
        ] {
            let words = [28, 1, 0, 0, 0, 0, flags];
            let view = memory.view(&store);
            view.write(OPTIONS.into(), &words.map(u32::to_le_bytes).concat())
                .unwrap();
            view.write(RESULT.into(), &[0xff; 8]).unwrap();
            assert_eq!(
                create_realm
                    .call(&mut store, guest_env, OPTIONS, RESULT, RESULT + 4)
                    .unwrap(),
                status
            );
            let mut outs = [0; 8];
            memory.view(&store).read(RESULT.into(), &mut outs).unwrap();
            assert_eq!(outs == [0; 8], status != NAPI_OK);
        }
        assert_eq!(
            make_restricted_context
                .call(&mut store, guest_env, symbol, name, RESULT)
                .unwrap(),
            NAPI_OK
        );

        // The ids `CALLS` calls store, whatever names the realm, also with a
        // realm entered.
        const CALLS: usize = 16;
        let live = || unsafe { env_mut(env) }.unwrap().agent.value_handles.len();
        let mut stored = Vec::new();
        for (context, entered) in [(0, 0), (env_global, 0), (fresh, 0), (0, fresh)] {
            let scope = (entered != 0).then(|| enter(env, entered).unwrap());
            let before = live();
            for _ in 0..CALLS {
                assert_eq!(run(&mut store, context), Ok(0.into()));
            }
            stored.push(live() - before);
            if let Some(scope) = scope {
                assert_eq!(leave(env, scope), NAPI_OK);
            }
        }
        // A realm entered whose global has no live id: its id is freed with
        // the handle scope it was made in.
        let mut frame = 0u32;
        assert_eq!(
            unsafe { snapi_bridge_open_handle_scope(env, &mut frame) },
            NAPI_OK
        );
        assert_eq!(
            make_context
                .call(&mut store, guest_env, symbol, name, RESULT)
                .unwrap(),
            NAPI_OK
        );
        let scope = enter(env, read_u32(&store)).unwrap();
        assert_eq!(
            unsafe { snapi_bridge_close_handle_scope(env, frame) },
            NAPI_OK
        );
        let before = live();
        for _ in 0..CALLS {
            assert_eq!(run(&mut store, 0), Ok(0.into()));
        }
        stored.push(live() - before);
        assert_eq!(leave(env, scope), NAPI_OK);
        // Each call stores its result. With another realm current it also
        // needs an id of the realm's global, and this backend gives an object
        // its live id: none is stored while the guest holds one, else one in
        // all, which the later calls reuse.
        assert_eq!(stored, [CALLS, CALLS, CALLS, CALLS, CALLS + 1]);
    }
}
