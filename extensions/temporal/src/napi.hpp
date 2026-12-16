#pragma once

// Shared N-API conversions, lifetime management and callback dispatch.
// A captured state object keeps each factory's prototypes alive across callbacks.
#define NAPI_EXPERIMENTAL
#include "napi_extension.h"
#include "napi_temporal.h"
#include "unofficial_napi.h"
#include "temporal_rs/Instant.hpp"
#include "temporal_rs/Duration.hpp"
#include "temporal_rs/OwnedRelativeTo.hpp"
#include "temporal_rs/ParsedZonedDateTime.hpp"
#include "temporal_rs/PlainDate.hpp"
#include "temporal_rs/PlainDateTime.hpp"
#include "temporal_rs/PlainMonthDay.hpp"
#include "temporal_rs/PlainTime.hpp"
#include "temporal_rs/PlainYearMonth.hpp"
#include "temporal_rs/ZonedDateTime.hpp"

#include <algorithm>
#include <atomic>
#include <cmath>
#include <iterator>
#include <limits>
#include <memory>
#include <optional>
#include <string>
#include <string_view>
#include <utility>
#include <type_traits>

namespace {
using namespace temporal_rs;
using napi_extension::intrinsic;
using JS = napi_value;
using Kind = AnyCalendarKind;
using Overflow = ArithmeticOverflow;
// Diplomat stores the sign in bit 63 of the high word, N-API passes it separately.
constexpr uint64_t sign = uint64_t{1} << 63;
constexpr auto data = napi_default_method;

// The tag combines a namespace serial with a distinct per-type identifier.
struct Class {
  const char* name;
  uint64_t tag;
};
template <class T>
inline constexpr Class type_info{};
template <>
inline constexpr Class type_info<Instant>{"Instant", 0x3415a9295a341a33ULL};
template <>
inline constexpr Class type_info<PlainDate>{"PlainDate", 0x7584dbce8ef25301ULL};
template <>
inline constexpr Class type_info<Duration>{"Duration", 0x393294ab49deb811ULL};
template <>
inline constexpr Class type_info<PlainTime>{"PlainTime", 0x6715958273c78339ULL};
template <>
inline constexpr Class type_info<PlainDateTime>{"PlainDateTime", 0xd616591e0a472f8aULL};
template <>
inline constexpr Class type_info<PlainYearMonth>{"PlainYearMonth", 0xc24990d41ef507daULL};
template <>
inline constexpr Class type_info<PlainMonthDay>{"PlainMonthDay", 0xd21b94d5f9ad97bfULL};
template <>
inline constexpr Class type_info<ZonedDateTime>{"ZonedDateTime", 0x2229579732caf3d4ULL};

// No C++ exception crosses an N-API callback. Preserve the original exception
// if a user-supplied getter or conversion throws.
struct Failure {
  ErrorKind kind;
  std::string text;
};
[[noreturn]] void type_error() { throw Failure{ErrorKind::Type, "Invalid Temporal argument"}; }
[[noreturn]] void range_error() { throw Failure{ErrorKind::Range, "Value out of range"}; }
void check(napi_status status) {
  if (status != napi_ok) throw status;
}
template <class T>
T take(diplomat::result<T, TemporalError> result) {
  if (result.is_ok()) return *std::move(result).ok();
  auto error = *std::move(result).err();
  throw Failure{error.kind, std::string(error.msg.value_or("Invalid Temporal value"))};
}

template <class F>
napi_status boundary(napi_env env, JS* out, F fn) noexcept {
  try {
    *out = fn();
    return napi_ok;
  } catch (const Failure& failure) {
    if (failure.kind == ErrorKind::Type)
      napi_throw_type_error(env, nullptr, failure.text.c_str());
    else if (failure.kind == ErrorKind::Range || failure.kind == ErrorKind::Syntax)
      napi_throw_range_error(env, nullptr, failure.text.c_str());
    else
      napi_throw_error(env, nullptr, failure.text.c_str());
  } catch (napi_status status) {
    bool pending = false;
    napi_is_exception_pending(env, &pending);
    if (!pending && status != napi_pending_exception)
      napi_throw_error(env, nullptr, "N-API operation failed");
  } catch (...) {
    napi_throw_error(env, nullptr, "Temporal callback failed");
  }
  return napi_pending_exception;
}

struct Api {
  napi_env env;
  template <class Fn, class... A>
  JS out(Fn fn, A... args) const {
    JS value = nullptr;
    check(fn(env, args..., &value));
    return value;
  }
  JS undefined() const { return out(napi_get_undefined); }
  napi_valuetype type(JS v) const {
    napi_valuetype t;
    check(napi_typeof(env, v, &t));
    return t;
  }
  bool absent(JS v) const { return type(v) == napi_undefined; }
  bool object(JS v) const {
    auto t = type(v);
    return t == napi_object || t == napi_function;
  }
  JS get(JS v, const char* key) const { return out(napi_get_named_property, v, key); }
  JS js(const char* s) const { return js(std::string_view(s)); }
  JS js(std::string_view str) const { return out(napi_create_string_utf8, str.data(), str.size()); }
  JS js(Sign v) const { return js(static_cast<int>(v)); }
  JS js(bool v) const { return out(napi_get_boolean, v); }
  template <class I>
    requires std::is_arithmetic_v<I>
  JS js(I n) const {
    return out(napi_create_double, static_cast<double>(n));
  }
  template <class I>
  JS js(std::optional<I> n) const {
    return n ? js(*n) : undefined();
  }
  JS js(I128Nanoseconds n) const {
    uint64_t words[] = {n.low, n.high & ~sign};
    return out(napi_create_bigint_words, int(n.high >> 63), 2, words);
  }
  JS with_proto(JS proto) const {
    return out(node_api_create_object_with_properties, proto, nullptr, nullptr, 0);
  }
  void define(JS obj, JS key, JS v, napi_property_attributes attrs = data) const {
    napi_property_descriptor d{};
    d.name = key;
    d.value = v;
    d.attributes = attrs;
    check(napi_define_properties(env, obj, 1, &d));
  }
  void tag(JS obj, std::string_view name) const {
    define(obj, out(napi_extension::get_intrinsic, intrinsic::to_string_tag),
           js(name), napi_configurable);
  }
  std::string text(JS v) const {
    if (type(v) != napi_string) type_error();
    size_t n = 0;
    check(napi_get_value_string_utf8(env, v, nullptr, 0, &n));
    std::string s(n, '\0');
    check(napi_get_value_string_utf8(env, v, s.data(), n + 1, &n));
    return s;
  }
  double integer(JS v, bool exact = false) const {
    double n;
    check(napi_get_value_double(env, out(napi_coerce_to_number, v), &n));
    if (!std::isfinite(n) || (exact && n != std::trunc(n))) range_error();
    return std::trunc(n);
  }
  JS primitive(JS v, bool string_hint) const {
    if (!object(v)) return v;
    auto symbol = out(napi_extension::get_intrinsic, intrinsic::to_primitive);
    JS exotic = out(napi_get_property, v, symbol);
    if (!absent(exotic) && type(exotic) != napi_null) {
      if (type(exotic) != napi_function) type_error();
      JS hint = js(string_hint ? "string" : "number");
      JS result = out(napi_call_function, v, exotic, 1, &hint);
      if (object(result)) type_error();
      return result;
    }
    for (const char* name :
         {string_hint ? "toString" : "valueOf", string_hint ? "valueOf" : "toString"}) {
      JS method = get(v, name);
      if (type(method) == napi_function) {
        JS value = out(napi_call_function, v, method, 0, nullptr);
        if (!object(value)) return value;
      }
    }
    type_error();
  }
  I128Nanoseconds nanos(JS v) const {
    auto bigint = out(napi_extension::primitive_to_bigint, primitive(v, false));
    uint64_t words[2]{};
    int negative = 0;
    size_t n = 2;
    check(napi_get_value_bigint_words(env, bigint, &negative, &n, words));
    if (n > 2 || (words[1] & sign)) range_error();
    return {words[1] | (negative ? sign : 0), words[0]};
  }
  JS option(JS bag, const char* key) const {
    if (absent(bag)) return bag;
    if (!object(bag)) type_error();
    return get(bag, key);
  }
  std::optional<std::string> option_text(JS bag, const char* key) const {
    auto value = option(bag, key);
    if (absent(value)) return {};
    return text(out(napi_coerce_to_string, value));
  }
  std::string option_string(JS bag, const char* key, const char* fallback) const {
    return option_text(bag, key).value_or(fallback);
  }
};

template <class T>
T narrow(double n) {
  if (n < std::numeric_limits<T>::lowest() || n > std::numeric_limits<T>::max()) range_error();
  return static_cast<T>(n);
}

struct Call : Api {
  JS state, self, args[10];
  uint64_t serial;

  template <class T>
  napi_type_tag brand() const {
    static_assert(type_info<T>.tag != 0);
    return {serial, type_info<T>.tag};
  }
  template <class T>
  const T* slot(JS obj) const {
    if (!object(obj)) return nullptr;
    bool tagged = false;
    auto id = brand<T>();
    check(napi_check_object_type_tag(env, obj, &id, &tagged));
    if (!tagged) return nullptr;
    void* ptr = nullptr;
    if (napi_unwrap(env, obj, &ptr) != napi_ok || !ptr) type_error();
    return static_cast<const T*>(ptr);
  }
  template <class T>
  const T& receiver() const {
    auto* ptr = slot<T>(self);
    if (!ptr) type_error();
    return *ptr;
  }
  template <class T>
  JS wrap(std::unique_ptr<T> value, JS obj = nullptr) const {
    if (!value) return out(napi_get_null);  // No time zone transition.
    if (!obj) obj = with_proto(get(state, type_info<T>.name));
    auto id = brand<T>();
    check(napi_type_tag_object(env, obj, &id));
    check(napi_wrap(
        env, obj, value.get(),
        [](node_api_basic_env, void* raw, void*) { delete static_cast<T*>(raw); }, nullptr,
        nullptr));
    value.release();
    return obj;
  }
};

using Operation = JS (*)(const Call&);
struct Entry {
  enum Role { Constructor, Static, Getter, Method } role;
  const char* name;
  int length;
  Operation run;
};
JS NAPI_CDECL invoke(napi_env env, napi_callback_info info) {
  JS result = nullptr;
  boundary(env, &result, [&] {
    Call c{{env}, nullptr, nullptr, {}, 0};
    size_t count = std::size(c.args);
    void* raw = nullptr;
    check(napi_get_cb_info(env, info, &count, c.args, &c.self, &raw));
    if (!raw || !c.self) type_error();
    auto* capture = static_cast<napi_extension::callback_capture*>(raw);
    auto& entry = *static_cast<const Entry*>(capture->data);
    c.state = capture->value;
    if (entry.role == Entry::Constructor) {
      JS target = nullptr;
      check(napi_get_new_target(env, info, &target));
      if (!target) type_error();
    }
    double id;
    check(napi_get_value_double(env, c.get(c.state, "id"), &id));
    c.serial = static_cast<uint64_t>(id);
    return entry.run(c);
  });
  return result;
}

template <auto Member, class T>
JS read(const Call& c) {
  return c.js((c.receiver<T>().*Member)());
}
template <auto Member>
constexpr Entry getter(const char* name) {
  return []<class T, class R>(const char* key, R (T::*)() const) {
    return Entry{Entry::Getter, key, 0, read<Member, T>};
  }(name, Member);
}

JS function(Api api, JS state, const Entry& entry) {
  auto name =
      entry.role == Entry::Getter ? std::string("get ") + entry.name : std::string(entry.name);
  // Only immutable, process-lifetime entries are captured by native functions.
  return api.out(napi_extension::create_function, name.c_str(), entry.length,
                 entry.role == Entry::Constructor, invoke, const_cast<Entry*>(&entry), state);
}
}  // namespace
