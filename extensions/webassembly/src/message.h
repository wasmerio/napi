#ifndef NAPI_WEBASSEMBLY_MESSAGE_H_
#define NAPI_WEBASSEMBLY_MESSAGE_H_

// Factory evaluated once at installation. The callbacks and transport
// buffers are private to the codec. Built-ins are captured before user JS.
constexpr char kMessageCodec[] = R"JS(
(function(classifyOrShare, obtain) {
  'use strict';
  const {defineProperty, getOwnPropertyDescriptor, keys} = Object;
  const MapCtor = Map, SetCtor = Set, ErrorCtor = Error;
  const DOMError = typeof DOMException === 'function' ? DOMException : null;
  const bind = fn => Function.prototype.call.bind(fn);
  const mapGet = bind(Map.prototype.get), mapSet = bind(Map.prototype.set);
  const eachMap = bind(Map.prototype.forEach), eachSet = bind(Set.prototype.forEach);
  const add = bind(Set.prototype.add);

  function put(target, key, value) {
    defineProperty(target, key, {__proto__: null, value, configurable: true,
                                 writable: true, enumerable: true});
  }

  // Traverse once per direction, including when a getter is the only way
  // to reach a Memory. Use the snapshot even if no carrier was needed.
  // Map.forEach visits appended work, so cycles and deep graphs need no
  // recursion. Neither the caller's iterators nor overridden methods run.
  function transform(root, seen, placeholders, carriers) {
    const work = new MapCtor();
    function replace(value) {
      if (value === null || typeof value !== 'object') return value;
      const prior = mapGet(seen, value);
      if (prior !== undefined) return prior;
      const kind = classifyOrShare(value);
      if (kind === undefined) return value; // Native serializer handles leaves.
      if (kind === null) {
        const message = 'A non-shared WebAssembly.Memory cannot be cloned';
        if (DOMError) throw new DOMError(message, 'DataCloneError');
        const error = new ErrorCtor(message);
        put(error, 'name', 'DataCloneError');
        throw error;
      }
      let copy;
      if (typeof kind === 'object') {
        copy = {};
        put(placeholders, placeholders.length, copy);
        put(carriers, carriers.length, kind);
      } else {
        copy = kind === 'array' ? [] : kind === 'map' ? new MapCtor() :
               kind === 'set' ? new SetCtor() : {};
        mapSet(work, value, kind);
      }
      mapSet(seen, value, copy);
      return copy;
    }

    const result = replace(root);
    eachMap(work, (kind, source) => {
      const target = mapGet(seen, source);
      if (kind === 'array') {
        const length = source.length;
        for (let i = 0; i < length; ++i) put(target, i, replace(source[i]));
      } else if (kind === 'map') {
        eachMap(source, (v, k) => mapSet(target, replace(k), replace(v)));
      } else if (kind === 'set') {
        eachSet(source, v => add(target, replace(v)));
      } else {
        const names = keys(source);
        for (let i = 0; i < names.length; ++i) {
          const key = names[i];
          const desc = getOwnPropertyDescriptor(source, key);
          if (desc && desc.enumerable) put(target, key, replace(source[key]));
        }
      }
    });
    return result;
  }

  return [
    function encode(value) {
      const placeholders = [], carriers = [];
      const copy = transform(value, new MapCtor(), placeholders, carriers);
      return carriers.length ? [[copy, placeholders, carriers], true] : [copy, false];
    },
    function decode(envelope) {
      const seen = new MapCtor(), placeholders = envelope[1], carriers = envelope[2];
      for (let i = 0; i < placeholders.length; ++i)
        mapSet(seen, placeholders[i], obtain(carriers[i]));
      return transform(envelope[0], seen);
    }
  ];
})
)JS";

#endif  // NAPI_WEBASSEMBLY_MESSAGE_H_
