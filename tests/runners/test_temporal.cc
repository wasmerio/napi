#include "test_env.h"
#include "napi_temporal.h"

#include <cstdlib>
#include <string>
#ifdef NAPI_TEMPORAL_TEST262_ROOT
#include <filesystem>
#include <fstream>
#include <iterator>
#endif

namespace {

std::string Exception(napi_env env) {
  napi_value exception = nullptr, message = nullptr;
  char buffer[1024]{};
  if (napi_get_and_clear_last_exception(env, &exception) != napi_ok ||
      napi_coerce_to_string(env, exception, &message) != napi_ok ||
      napi_get_value_string_utf8(env, message, buffer, sizeof(buffer), nullptr) != napi_ok) {
    return "No exception message";
  }
  return buffer;
}

void Eval(napi_env env, const std::string& script) {
  napi_value source = nullptr, result = nullptr;
  ASSERT_EQ(napi_create_string_utf8(env, script.data(), script.size(), &source), napi_ok);
  ASSERT_EQ(napi_run_script(env, source, &result), napi_ok) << Exception(env);
}

void RunJS(napi_env env, const char* body) {
  std::string script = R"JS(
    (() => {
      "use strict";
      function eq(actual, expected) {
        if (!Object.is(actual, expected)) throw Error(`Expected ${expected}, got ${actual}`);
      }
      function throws(type, fn) {
        try { fn(); } catch (e) {
          if (e instanceof type) return;
          throw Error(`Expected ${type.name}, got ${e}`);
        }
        throw Error("Missing " + type.name);
      }
  )JS";
  script += body;
  script += "})();";
  Eval(env, script);
}

class TemporalTest : public FixtureTestBase {
 protected:
  void SetUp() override {
    // Always exercise our extension, including on V8 builds with native Temporal.
    napi_value global = nullptr, ns = nullptr;
    ASSERT_EQ(napi_get_global(env, &global), napi_ok);
    ASSERT_EQ(napi_temporal_create(env, &ns), napi_ok) << Exception(env);
    ASSERT_EQ(napi_set_named_property(env, global, "T", ns), napi_ok);
  }
  EnvScope scope{runtime_.get()};
  napi_env env = scope.env;
};

TEST_F(TemporalTest, InstallationTargetsOnlyTheEnteredRealm) {
  RunJS(env, "delete globalThis.Temporal; delete Date.prototype.toTemporalInstant;");
  unofficial_napi_realm realm = nullptr;
  napi_value child = nullptr, global = nullptr;
  ASSERT_EQ(unofficial_napi_create_realm(env, nullptr, &realm, &child), napi_ok);
  ASSERT_EQ(napi_get_global(env, &global), napi_ok);
  ASSERT_EQ(napi_set_named_property(env, global, "child", child), napi_ok);
  unofficial_napi_realm_scope entered = 0;
  ASSERT_EQ(unofficial_napi_enter_realm(env, realm, &entered), napi_ok);
  RunJS(env, "delete globalThis.Temporal; delete Date.prototype.toTemporalInstant;");
  EXPECT_EQ(unofficial_napi_temporal_install(env), napi_ok) << Exception(env);
  ASSERT_EQ(unofficial_napi_leave_realm(env, entered), napi_ok);
  RunJS(env, R"JS(
    eq("Temporal" in globalThis, false);
    eq("toTemporalInstant" in Date.prototype, false);
    eq(new child.Date(123).toTemporalInstant() instanceof child.Temporal.Instant, true);
  )JS");
  ASSERT_EQ(unofficial_napi_temporal_install(env), napi_ok);
  RunJS(env, "eq(child.Temporal.Instant === Temporal.Instant, false);");
}

TEST_F(TemporalTest, InstallationIsExplicitAndIdempotent) {
  EXPECT_EQ(napi_temporal_create(env, nullptr), napi_invalid_arg);
  EXPECT_EQ(unofficial_napi_temporal_install(nullptr), napi_invalid_arg);
  RunJS(env, R"JS(
    globalThis.Temporal = { existing: true };
  )JS");
  ASSERT_EQ(unofficial_napi_temporal_install(env), napi_ok) << Exception(env);
  RunJS(env, R"JS(
    eq(Temporal.existing, true);
    delete globalThis.Temporal;
    delete Date.prototype.toTemporalInstant;
  )JS");
  ASSERT_EQ(unofficial_napi_temporal_install(env), napi_ok) << Exception(env);
  RunJS(env, R"JS(
    globalThis.first = Temporal;
    eq(Object.keys(globalThis).includes("Temporal"), false);
    eq(new Date(-1).toTemporalInstant().epochNanoseconds, -1000000n);
    eq(new Date(0).toTemporalInstant() instanceof Temporal.Instant, true);
    throws(RangeError, () => new Date(NaN).toTemporalInstant());
    throws(TypeError, () => Date.prototype.toTemporalInstant.call({}));
  )JS");
  ASSERT_EQ(unofficial_napi_temporal_install(env), napi_ok);
  RunJS(env, "eq(Temporal, first);");
}

TEST_F(TemporalTest, InstallationFailurePreservesRealmAndException) {
  RunJS(env, R"JS(
    delete globalThis.Temporal;
    delete Date.prototype.toTemporalInstant;
    Object.freeze(Date.prototype);
  )JS");
  EXPECT_EQ(unofficial_napi_temporal_install(env), napi_pending_exception);
  bool pending = false;
  ASSERT_EQ(napi_is_exception_pending(env, &pending), napi_ok);
  ASSERT_TRUE(pending);
  EXPECT_NE(Exception(env).find("TypeError"), std::string::npos);
  RunJS(env, "eq('Temporal' in globalThis, false);");
}

TEST_F(TemporalTest, InstallationIgnoresReplacedGlobals) {
  RunJS(env, R"JS(
    delete globalThis.Temporal;
    delete Date.prototype.toTemporalInstant;
    const define = Object.defineProperty;
    const original = Object.getOwnPropertyDescriptor;
    const saved = [];
    const fail = () => { throw Error("unexpected builtin lookup"); };
    function poison(target, key) {
      const desc = original(target, key);
      saved.push(() => define(target, key, desc));
      define(target, key, {get: fail, configurable: true});
    }
    const date = new Date(123);
    const primitive = Symbol.toPrimitive;
    globalThis.exercise = (ns) => {
      const d = date.toTemporalInstant();
      const nanos = new ns.Instant({ [primitive]() { return "-123456789012345678901"; } });
      if (d.epochMilliseconds !== 123 || nanos.epochNanoseconds !== -123456789012345678901n)
        throw Error("incorrect conversion");
      if (ns.PlainDate.from("2000-02-29").year !== 2000) throw Error("incorrect date");
    };
    globalThis.restore = () => { for (const undo of saved) undo(); };
    poison(Date.prototype, "getTime");
    poison(Date.prototype, "valueOf");
    poison(Object, "defineProperty");
    poison(Object, "getOwnPropertyDescriptor");
    for (const key of ["WeakMap", "Date", "Object", "Symbol", "BigInt"]) poison(globalThis, key);
  )JS");
  ASSERT_EQ(unofficial_napi_temporal_install(env), napi_ok) << Exception(env);
  napi_value global, ns;
  ASSERT_EQ(napi_get_global(env, &global), napi_ok);
  ASSERT_EQ(napi_temporal_create(env, &ns), napi_ok) << Exception(env);
  ASSERT_EQ(napi_set_named_property(env, global, "other", ns), napi_ok);
  RunJS(env, R"JS(
    try {
      exercise(Temporal);
      exercise(other);
    } finally {
      restore();
    }
    throws(TypeError, () => new Temporal.Instant({valueOf() { return 1; }}));
    throws(TypeError, () => Date.prototype.toTemporalInstant.call({}));
    throws(RangeError, () => new Date(NaN).toTemporalInstant());
  )JS");
}

TEST_F(TemporalTest, FailedInstallationRestoresOwnDescriptor) {
  RunJS(env, R"JS(
    delete globalThis.Temporal;
    delete Date.prototype.toTemporalInstant;
    Object.freeze(Date.prototype);
    globalThis.read = () => undefined;
    globalThis.write = () => {};
    Object.defineProperty(globalThis, "Temporal",
      {get: read, set: write, enumerable: true, configurable: true});
  )JS");
  ASSERT_EQ(unofficial_napi_temporal_install(env), napi_pending_exception);
  EXPECT_NE(Exception(env).find("TypeError"), std::string::npos);
  RunJS(env, R"JS(
    const d = Object.getOwnPropertyDescriptor(globalThis, "Temporal");
    eq(d.get, read);
    eq(d.set, write);
    eq(d.enumerable, true);
    eq(d.configurable, true);
    Object.defineProperty(globalThis, "Temporal",
      {value: undefined, writable: false, configurable: true, enumerable: true});
  )JS");
  ASSERT_EQ(unofficial_napi_temporal_install(env), napi_pending_exception);
  EXPECT_NE(Exception(env).find("TypeError"), std::string::npos);
  RunJS(env, R"JS(
    const d = Object.getOwnPropertyDescriptor(globalThis, "Temporal");
    eq(d.value, undefined);
    eq(d.writable, false);
    eq(d.enumerable, true);
    eq(d.configurable, true);
  )JS");
}

TEST_F(TemporalTest, NativeFunctionsAndLazyInstallation) {
  RunJS(env, "delete globalThis.Temporal; delete Date.prototype.toTemporalInstant;");
  ASSERT_EQ(unofficial_napi_temporal_install(env), napi_ok) << Exception(env);
  ASSERT_EQ(unofficial_napi_temporal_install(env), napi_ok) << Exception(env);
  napi_value global, date, proto, temporal, to_instant;
  ASSERT_EQ(napi_get_global(env, &global), napi_ok);
  ASSERT_EQ(napi_get_named_property(env, global, "Date", &date), napi_ok);
  ASSERT_EQ(napi_get_named_property(env, date, "prototype", &proto), napi_ok);
  ASSERT_EQ(napi_create_string_utf8(env, "Temporal", NAPI_AUTO_LENGTH, &temporal), napi_ok);
  ASSERT_EQ(napi_create_string_utf8(env, "toTemporalInstant", NAPI_AUTO_LENGTH, &to_instant), napi_ok);
  auto lazy = [&](napi_value target, napi_value key, bool expected) {
    bool pending = !expected;
    EXPECT_EQ(unofficial_napi_is_lazy_data_property(env, target, key, &pending), napi_ok);
    EXPECT_EQ(pending, expected);
  };
  lazy(global, temporal, true);
  lazy(proto, to_instant, true);
  RunJS(env, R"JS(
    const convert = Date.prototype.toTemporalInstant;
    eq(convert.name, "toTemporalInstant");
    eq(convert.length, 0);
    eq(Object.hasOwn(convert, "prototype"), false);
  )JS");
  lazy(global, temporal, true);
  lazy(proto, to_instant, false);
  RunJS(env, R"JS(
    const descriptor = Object.getOwnPropertyDescriptor;
    const getTime = Date.prototype.getTime;
    const get = WeakMap.prototype.get;
    const set = WeakMap.prototype.set;
    const define = Object.defineProperty;
    const bigint = BigInt;
    const fail = () => { throw Error("late intrinsic lookup"); };
    try {
      Date.prototype.getTime = WeakMap.prototype.get = WeakMap.prototype.set = fail;
      Object.defineProperty = globalThis.BigInt = fail;
      const first = new Date(123).toTemporalInstant();
      eq(first instanceof Temporal.Instant, true);
      eq(first.epochMilliseconds, 123);
      eq(new Temporal.Instant("123").epochNanoseconds, 123n);
    } finally {
      Date.prototype.getTime = getTime;
      WeakMap.prototype.get = get;
      WeakMap.prototype.set = set;
      Object.defineProperty = define;
      globalThis.BigInt = bigint;
    }
    const P = Temporal.PlainDate;
    const year = descriptor(P.prototype, "year").get;
    for (const fn of [P, P.from, P.prototype.add, year, Temporal.Now.instant, Date.prototype.toTemporalInstant]) {
      eq(Function.prototype.toString.call(fn).includes("[native code]"), true);
      if (fn !== P) throws(TypeError, () => Reflect.construct(fn, []));
    }
    throws(TypeError, () => P.call(Function, 2025, 3, 1));
    eq(P.length, 3);
    eq(P.from.length, 1);
    eq(year.name, "get year");
    eq(descriptor(P, "prototype").writable, false);
    eq(descriptor(Temporal, "PlainDate").enumerable, false);
    eq(descriptor(P.prototype, "year").configurable, true);
    eq(year.call(new P(2025, 3, 1)), 2025);
    throws(TypeError, () => year.call(new T.PlainDate(2025, 3, 1)));
    const marker = {};
    const newTarget = Object.defineProperty(function() {}.bind(), "prototype", {
      get() { throw marker; }
    });
    let caught;
    try { Reflect.construct(P, [2025, 3, 1], newTarget); } catch (e) { caught = e; }
    eq(caught, marker);
  )JS");
  lazy(global, temporal, false);
}

TEST_F(TemporalTest, CapturesSurviveBorrowingAndAllowCollection) {
  napi_handle_scope handles = nullptr;
  ASSERT_EQ(napi_open_handle_scope(env, &handles), napi_ok);
  napi_value global, ns;
  ASSERT_EQ(napi_get_global(env, &global), napi_ok);
  ASSERT_EQ(napi_temporal_create(env, &ns), napi_ok);
  napi_ref weak;
  ASSERT_EQ(napi_create_reference(env, ns, 0, &weak), napi_ok);
  ASSERT_EQ(napi_set_named_property(env, global, "temporary", ns), napi_ok);
  RunJS(env, R"JS(
    globalThis.borrowed = temporary.PlainDate.from;
    delete globalThis.temporary;
  )JS");
  ASSERT_EQ(napi_close_handle_scope(env, handles), napi_ok);
  ASSERT_EQ(unofficial_napi_collect_garbage(env), napi_ok);
  RunJS(env, R"JS(
    const d = borrowed("2024-02-29");
    eq(d.add({years: 1}).toString(), "2025-02-28");
    eq(d instanceof T.PlainDate, false);
    delete globalThis.borrowed;
  )JS");
  ASSERT_EQ(unofficial_napi_collect_garbage(env), napi_ok);
  napi_value collected = nullptr;
  ASSERT_EQ(napi_get_reference_value(env, weak, &collected), napi_ok);
  EXPECT_EQ(collected, nullptr);
  ASSERT_EQ(napi_delete_reference(env, weak), napi_ok);
}

TEST_F(TemporalTest, SandboxedRealm) {
  unofficial_napi_realm_options options;
  unofficial_napi_realm_options_init(&options);
  ASSERT_EQ(napi_create_object(env, &options.sandbox_or_null), napi_ok);
  unofficial_napi_realm realm = nullptr;
  ASSERT_EQ(unofficial_napi_create_realm(env, &options, &realm, nullptr), napi_ok);
  unofficial_napi_realm_scope entered = 0;
  ASSERT_EQ(unofficial_napi_enter_realm(env, realm, &entered), napi_ok);
  RunJS(env, "delete globalThis.Temporal; delete Date.prototype.toTemporalInstant;");
  EXPECT_EQ(unofficial_napi_temporal_install(env), napi_ok) << Exception(env);
  RunJS(env, R"JS(
    eq(Object.getPrototypeOf(Temporal), Object.prototype);
    eq(new Date(0).toTemporalInstant() instanceof Temporal.Instant, true);
  )JS");
  EXPECT_EQ(unofficial_napi_leave_realm(env, entered), napi_ok);
}

TEST_F(TemporalTest, Instant) {
  RunJS(env, R"JS(
    const a = new T.Instant(-123456789012345678901n);
    eq(a.epochNanoseconds, -123456789012345678901n);
    eq(a.epochMilliseconds, -123456789012346);
    const b = T.Instant.from("2024-02-29T12:00:00.123456789+02:00");
    eq(b.toString(), "2024-02-29T10:00:00.123456789Z");
    eq(b.add({nanoseconds: 1}).epochNanoseconds, b.epochNanoseconds + 1n);
    eq(b.round("millisecond").toJSON(), "2024-02-29T10:00:00.123Z");
    eq(T.Instant.compare(a, b), -1);
    eq(T.Instant.fromEpochMilliseconds(0).until(T.Instant.fromEpochNanoseconds(7n)).nanoseconds, 7);
    throws(RangeError, () => new T.Instant(8640000000000000000001n));
    throws(RangeError, () => new T.Instant(1n << 200n));
    throws(TypeError, () => new T.Instant(1));
    throws(RangeError, () => T.Instant.fromEpochMilliseconds(1.5));
    throws(RangeError, () => b.add({ days: 1 }));
  )JS");
}

TEST_F(TemporalTest, PlainTypes) {
  RunJS(env, R"JS(
    const d = new T.PlainDate(2024, 1, 31).add({months: 1});
    eq(d.toString(), "2024-02-29");
    eq(d.inLeapYear, true);
    eq(d.dayOfWeek, 4);
    eq(d.daysInMonth, 29);
    eq(d.monthCode, "M02");
    eq(d.withCalendar("japanese").era, "reiwa");
    eq(d.withCalendar("japanese").eraYear, 6);
    eq(d.with({year: 2025}).day, 28);
    eq(d.until("2024-03-03").days, 3);
    eq(T.PlainDate.from({year: 2023, monthCode: "M02", day: 30}).day, 28);
    eq(d.toPlainYearMonth().toPlainDate({day: 1}).toString(), "2024-02-01");
    eq(d.toPlainMonthDay().toPlainDate({year: 2020}).toString(), "2020-02-29");
    eq(new T.PlainMonthDay(2, 29).equals("02-29"), true);
    eq(new T.PlainYearMonth(2023, 12).add("P2M").toString(), "2024-02");
    const t = new T.PlainTime(23, 59, 59, 999, 999, 999);
    eq(t.add("PT0.000000001S").toString(), "00:00:00");
    const dt = d.toPlainDateTime(t);
    eq(dt.add({nanoseconds: 1}).toString(), "2024-03-01T00:00:00");
    eq(dt.toPlainTime().equals(t), true);
    eq(new T.PlainDateTime(2024, 2, 29).toPlainDate().equals(d), true);
    eq(dt.withPlainTime("12:34").toString({smallestUnit: "minute"}), "2024-02-29T12:34");
    throws(RangeError, () => new T.PlainDate(2023, 2, 29));
    throws(RangeError, () => new T.PlainTime(25));
    throws(RangeError, () => d.with({ year: 2023 }, { overflow: "reject" }));
    throws(RangeError, () => T.PlainDate.from("bad"));
  )JS");
}

TEST_F(TemporalTest, ZonedDateTime) {
  RunJS(env, R"JS(
    const zone = "America/New_York";
    const z = T.ZonedDateTime.from("2024-03-10T01:30-05:00[America/New_York]");
    eq(z.hoursInDay, 23);
    eq(z.add({hours: 1}).hour, 3);
    eq(z.add({days: 1}).hour, 1);
    eq(z.add({hours: 24}).hour, 2);
    eq(z.getTimeZoneTransition("next").toInstant().toString(), "2024-03-10T07:00:00Z");
    eq(z.withTimeZone("UTC").getTimeZoneTransition("next"), null);
    eq(z.toInstant().toZonedDateTimeISO(zone).equals(z), true);
    eq(z.toPlainDateTime().toZonedDateTime(zone).equals(z), true);
    eq(z.toPlainDate().toZonedDateTime(zone).equals(z.startOfDay()), true);
    eq(new T.ZonedDateTime(0n, "UTC").epochNanoseconds, 0n);
    const gap = {year: 2024, month: 3, day: 10, hour: 2, timeZone: zone};
    throws(RangeError, () => T.ZonedDateTime.from(gap, {disambiguation: "reject"}));
    eq(T.ZonedDateTime.from(gap).hour, 3);
    throws(RangeError, () => z.withTimeZone("Invalid/Zone"));
  )JS");
}

TEST_F(TemporalTest, DurationAndNow) {
  RunJS(env, R"JS(
    const d = T.Duration.from("PT1H30M");
    eq(d.total("minutes"), 90);
    eq(d.negated().sign, -1);
    eq(d.with({minutes: 0}).toString(), "PT1H");
    eq(d.round("hour").toString(), "PT2H");
    eq(new T.Duration().blank, true);
    eq(T.Duration.compare("PT1H", {minutes: 90}), -1);
    eq(T.Duration.from({months: 1}).total({unit: "days", relativeTo: "2024-02-01"}), 29);
    throws(RangeError, () => T.Duration.from({days: 1, hours: -1}));
    throws(TypeError, () => T.Duration.from({}));
    eq(typeof T.Now.timeZoneId(), "string");
    eq(T.Now.instant() instanceof T.Instant, true);
    eq(T.Now.zonedDateTimeISO("UTC").timeZoneId, "UTC");
    eq(T.Now.plainDateTimeISO() instanceof T.PlainDateTime, true);
    eq(T.Now.plainDateISO("UTC").calendarId, "iso8601");
    eq(T.Now.plainTimeISO("UTC") instanceof T.PlainTime, true);
  )JS");
}

#ifndef _WIN32
TEST_F(TemporalTest, LocalTimeZone) {
  const char* tz = std::getenv("TZ");
  const bool had_tz = tz != nullptr;
  const std::string saved = tz ? tz : "";
  setenv("TZ", "Asia/Tokyo", 1);
  RunJS(env, R"JS(
    eq(T.Now.timeZoneId(), "Asia/Tokyo");
    eq(T.Now.zonedDateTimeISO().offset, "+09:00");
    eq(T.Now.zonedDateTimeISO("UTC").timeZoneId, "UTC");
  )JS");
  setenv("TZ", "Invalid/Zone", 1);
  RunJS(env, R"JS(eq(T.Now.timeZoneId(), "UTC");)JS");
  if (had_tz) setenv("TZ", saved.c_str(), 1);
  else unsetenv("TZ");
}
#endif

TEST_F(TemporalTest, PrivateSlotsAndExceptions) {
  RunJS(env, R"JS(
    class Sub extends T.PlainDate {}
    const d = Object.freeze(new Sub(2024, 1, 1));
    eq(d.year, 2024);
    eq(Object.prototype.toString.call(d), "[object Temporal.PlainDate]");
    eq(Reflect.ownKeys(d).length, 0);
    eq(JSON.stringify(d), '"2024-01-01"');
    eq(Object.keys(T).length, 0);
    eq(T.PlainDate.from(d) === d, false);
    throws(TypeError, () => T.PlainDate(2024, 1, 1));
    throws(TypeError, () => d.toString.call(Object.create(d)));
    throws(TypeError, () => d.add.call(new T.PlainTime(), "P1D"));
    throws(TypeError, () => new Proxy(d, {}).year);
    throws(TypeError, () => +d);
    const marker = {};
    let caught;
    try { d.with({get day() { throw marker; }}); } catch (e) { caught = e; }
    eq(caught, marker);
    eq(d.add({days: 1}).day, 2);
  )JS");
}

TEST_F(TemporalTest, ParsingAndCoercion) {
  RunJS(env, R"JS(
    throws(RangeError, () => T.PlainTime.from("1214"));
    eq(T.PlainTime.from("1200").toString(), "12:00:00");
    eq(T.PlainTime.from("2020-0101").toString(), "20:20:00");
    throws(RangeError, () => T.PlainDate.from("2024-01-01[Area/01]"));
    throws(RangeError, () => T.Duration.from("P1M2M"));
    throws(RangeError, () => T.Duration.from("P18446744073709551615D"));
    throws(TypeError, () => new T.Instant(Object(42)));
    throws(TypeError, () => T.PlainDate.from({ year: 2024, monthCode: 2, day: 29 }));
    throws(RangeError, () => T.PlainDate.from("invalid", {
      get overflow() { throw Error("Options read before parsing"); }
    }));
    const relativeTo = T.ZonedDateTime.from("2024-03-10T00:00-05:00[America/New_York]");
    eq(T.Duration.from("P1D").total({unit: "hours", relativeTo}), 23);
  )JS");
}

TEST_F(TemporalTest, NativeFieldConversions) {
  RunJS(env, R"JS(
    for (const type of [T.PlainDateTime, T.ZonedDateTime]) {
      const fields = { year: 2024, month: 1, hour: 25, timeZone: "UTC" };
      throws(TypeError, () => type.from(fields, { overflow: "reject" }));
      fields.day = 1;
      throws(RangeError, () => type.from(fields, { overflow: "reject" }));
      eq(type.from(fields).hour, 23);
    }

    // A nested call during option conversion must leave the outer fields intact.
    const outer = T.PlainDate.from({ year: 2024, monthCode: "M02", day: 29 }, {
      get overflow() {
        eq(T.PlainDate.from({ year: 2023, monthCode: "M03", day: 1 }).month, 3);
        return "reject";
      }
    });
    eq(outer.toString(), "2024-02-29");

    // These units exceed int64 but remain valid Temporal duration components.
    const ns = 2 ** 70;
    eq(T.Duration.from({ nanoseconds: ns }).nanoseconds, ns);
    eq(new T.Duration(0, 0, 0, 0, 0, 0, 0, 0, 0, -ns).nanoseconds, -ns);
  )JS");
}

TEST_F(TemporalTest, RealmAndCollection) {
  RunJS(env, "globalThis.Temporal = 123;");
  napi_handle_scope handles = nullptr;
  ASSERT_EQ(napi_open_handle_scope(env, &handles), napi_ok);
  unofficial_napi_realm realm = nullptr;
  ASSERT_EQ(unofficial_napi_create_realm(env, nullptr, &realm, nullptr), napi_ok);
  unofficial_napi_realm_scope entered = 0;
  ASSERT_EQ(unofficial_napi_enter_realm(env, realm, &entered), napi_ok);
  RunJS(env, "delete globalThis.Temporal; delete Date.prototype.toTemporalInstant;");
  ASSERT_EQ(unofficial_napi_temporal_install(env), napi_ok) << Exception(env);
  RunJS(env, R"JS(
    eq(typeof globalThis.T, "undefined");
    eq(Object.getPrototypeOf(Temporal), Object.prototype);
    throws(SyntaxError, () => new Temporal.Instant("invalid"));
    throws(TypeError, () => new Temporal.Instant(null));
    throws(TypeError, () => new Temporal.Instant(4));
    eq(new Temporal.Instant(true).epochNanoseconds, 1n);
    globalThis.keep = Temporal.PlainDate.from("2020-02-29");
    for (let i = 0; i < 500; ++i) keep.add({days: i});
    eq(new Date(0).toTemporalInstant() instanceof Temporal.Instant, true);
  )JS");
  ASSERT_EQ(unofficial_napi_collect_garbage(env), napi_ok);
  RunJS(env, "eq(keep.add({years: 1}).toString(), '2021-02-28');");
  ASSERT_EQ(unofficial_napi_leave_realm(env, entered), napi_ok);
  ASSERT_EQ(napi_close_handle_scope(env, handles), napi_ok);
  ASSERT_EQ(unofficial_napi_collect_garbage(env), napi_ok);
  RunJS(env, "eq(Temporal, 123); eq(typeof globalThis.keep, 'undefined');");
}

TEST_F(TemporalTest, FinalizedValuesCannotBeReadDuringRelease) {
  // The instance data finalizer runs after the native values are released
  // but before the realm itself goes away.
  bool ran = false;
  auto after = [](napi_env env, void* data, void*) {
    *static_cast<bool*>(data) = true;
    napi_handle_scope handles = nullptr;
    ASSERT_EQ(napi_open_handle_scope(env, &handles), napi_ok);
    RunJS(env, "throws(TypeError, () => keep.year);");
    EXPECT_EQ(napi_close_handle_scope(env, handles), napi_ok);
  };
  RunJS(env, "globalThis.keep = new T.PlainDate(2024, 1, 1);");
  ASSERT_EQ(napi_set_instance_data(env, &ran, after, nullptr), napi_ok);
  EXPECT_EQ(unofficial_napi_release_env(scope.scope, nullptr), napi_ok);
  scope.scope = nullptr;
  EXPECT_TRUE(ran);
}

#ifdef NAPI_TEMPORAL_TEST262_ROOT
namespace fs = std::filesystem;

std::string Read(const fs::path& path) {
  std::ifstream stream(path);
  EXPECT_TRUE(stream.good()) << path;
  return std::string(std::istreambuf_iterator<char>(stream), {});
}

// These two Test262 directories consist of synchronous, positive script
// tests. Each mode of each file gets a fresh environment and fresh intrinsics.
class TemporalConformance : public FixtureTestBase {};

TEST_F(TemporalConformance, Test262) {
  const fs::path root(NAPI_TEMPORAL_TEST262_ROOT);
  const auto harness = root / "harness";
  const auto base = Read(harness / "sta.js") + "\n" + Read(harness / "assert.js");
  size_t files = 0;
  for (const char* suite : {"Temporal", "Date/prototype/toTemporalInstant"}) {
    const auto dir = root / "test" / "built-ins" / suite;
    ASSERT_TRUE(fs::is_directory(dir)) << dir;
    for (const auto& entry : fs::recursive_directory_iterator(dir)) {
      if (entry.path().extension() != ".js") continue;
      SCOPED_TRACE(entry.path().string());
      const auto source = Read(entry.path());
      const auto header = source.substr(0, source.find("---*/"));
      ASSERT_EQ(header.find("negative:"), std::string::npos);
      ASSERT_EQ(header.find("flags:"), std::string::npos);
      std::string setup = base;
      const auto includes = header.find("includes: [");
      if (includes != std::string::npos) {
        const auto end = header.find(']', includes);
        ASSERT_NE(end, std::string::npos);
        auto pos = header.find('[', includes) + 1;
        while (pos < end) {
          const auto next = header.find_first_of(",]", pos);
          setup += "\n" + Read(harness / header.substr(pos, next - pos));
          pos = header.find_first_not_of(' ', next + 1);
        }
      }
      for (const char* mode : {"", "\"use strict\";\n"}) {
        SCOPED_TRACE(mode);
        EnvScope scope(runtime_.get());
        auto env = scope.env;
        ASSERT_NO_FATAL_FAILURE(Eval(env, "\"use strict\"; delete globalThis.Temporal;"
                                          "delete Date.prototype.toTemporalInstant;"));
        ASSERT_EQ(unofficial_napi_temporal_install(env), napi_ok) << Exception(env);
        ASSERT_NO_FATAL_FAILURE(Eval(env, setup));
        ASSERT_NO_FATAL_FAILURE(Eval(env, mode + source));
      }
      ++files;
    }
  }
  EXPECT_GT(files, 0u);
  RecordProperty("test262_files", static_cast<int>(files));
}
#endif

}  // namespace
