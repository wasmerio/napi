#include "methods.hpp"

#include <chrono>
#include <cstdlib>
#include <filesystem>
#include <fstream>
#include <span>
#include <stdexcept>

namespace {
using enum Entry::Role;

JS milliseconds(const Call& c, double ms) {
  if (!std::isfinite(ms) || std::abs(ms) > 8640000000000000.) range_error();
  return c.wrap(take(Instant::from_epoch_milliseconds(static_cast<int64_t>(ms))));
}

// The callback stores a pointer to its immutable entry. Names describe the
// JavaScript surface only. Each operation calls its typed implementation directly.
template <class T>
constexpr Entry common[] = {
    {Static, "from", 1, [](const Call& c) { return c.wrap(from<T>(c, c.args[0], c.args[1])); }},
    {Method, "valueOf", 0, [](const Call&) -> JS { type_error(); }},
    {Method, "toString", 0, format<T, true>},
    {Method, "toJSON", 0, format<T, false>},
    {Method, "toLocaleString", 0, format<T, false>},
};

template <class T>
constexpr Entry math_methods[] = {
    {Static, "compare", 2, compare<T>},
    {Method, "add", 1, arithmetic<T, false>},
    {Method, "subtract", 1, arithmetic<T, true>},
};

template <class T>
constexpr Entry differences[] = {
    {Method, "since", 1, difference<T, true>},
    {Method, "until", 1, difference<T, false>},
};

template <class T>
constexpr Entry epoch[] = {
    getter<&T::epoch_nanoseconds>("epochNanoseconds"),
    getter<&T::epoch_milliseconds>("epochMilliseconds"),
};

template <class T>
constexpr Entry calendar[] = {
    {Getter, "calendarId", 0,
     [](const Call& c) { return c.js(c.receiver<T>().calendar().identifier()); }},
    getter<&T::month_code>("monthCode"),
};

template <class T>
constexpr Entry year_fields[] = {
    {Getter, "era", 0,
     [](const Call& c) {
       auto era = c.receiver<T>().era();
       return era.empty() ? c.undefined() : c.js(era);
     }},
    getter<&T::era_year>("eraYear"),
    getter<&T::year>("year"),
    getter<&T::month>("month"),
    getter<&T::days_in_month>("daysInMonth"),
    getter<&T::days_in_year>("daysInYear"),
    getter<&T::months_in_year>("monthsInYear"),
    getter<&T::in_leap_year>("inLeapYear"),
};

template <class T>
constexpr Entry date_fields[] = {
    getter<&T::day>("day"),
    getter<&T::day_of_week>("dayOfWeek"),
    getter<&T::day_of_year>("dayOfYear"),
    getter<&T::week_of_year>("weekOfYear"),
    getter<&T::year_of_week>("yearOfWeek"),
    getter<&T::days_in_week>("daysInWeek"),
    {Method, "withCalendar", 1,
     [](const Call& c) {
       return c.wrap(c.receiver<T>().with_calendar(calendar_of(c, c.args[0])));
     }},
};

template <class T>
constexpr Entry time_fields[] = {
    getter<&T::hour>("hour"),
    getter<&T::minute>("minute"),
    getter<&T::second>("second"),
    getter<&T::millisecond>("millisecond"),
    getter<&T::microsecond>("microsecond"),
    getter<&T::nanosecond>("nanosecond"),
};

template <class T>
constexpr Entry split_date_time[] = {
    {Method, "toPlainDate", 0,
     [](const Call& c) { return c.wrap(c.receiver<T>().to_plain_date()); }},
    {Method, "toPlainTime", 0,
     [](const Call& c) { return c.wrap(c.receiver<T>().to_plain_time()); }},
    {Method, "withPlainTime", 0,
     [](const Call& c) {
       const auto& self = c.receiver<T>();
       auto time = optional_time(c, c.args[0]);
       if constexpr (std::is_same_v<T, PlainDateTime>)
         return c.wrap(take(self.with_time(time.get())));
       else
         return c.wrap(take(self.with_plain_time(time.get())));
     }},
};

constexpr Entry instant[] = {
    {Static, "fromEpochNanoseconds", 1,
     [](const Call& c) { return c.wrap(take(Instant::try_new(c.nanos(c.args[0])))); }},
    {Static, "fromEpochMilliseconds", 1,
     [](const Call& c) { return milliseconds(c, c.integer(c.args[0], true)); }},
    {Method, "toZonedDateTimeISO", 1,
     [](const Call& c) {
       return c.wrap(take(c.receiver<Instant>().to_zoned_date_time_iso(zone(c, c.args[0]))));
     }},
};

constexpr Entry duration[] = {
    getter<&Duration::years>("years"),
    getter<&Duration::months>("months"),
    getter<&Duration::weeks>("weeks"),
    getter<&Duration::days>("days"),
    getter<&Duration::hours>("hours"),
    getter<&Duration::minutes>("minutes"),
    getter<&Duration::seconds>("seconds"),
    getter<&Duration::milliseconds>("milliseconds"),
    getter<&Duration::microseconds>("microseconds"),
    getter<&Duration::nanoseconds>("nanoseconds"),
    getter<&Duration::sign>("sign"),
    getter<&Duration::is_zero>("blank"),
    {Method, "abs", 0, [](const Call& c) { return c.wrap(c.receiver<Duration>().abs()); }},
    {Method, "negated", 0, [](const Call& c) { return c.wrap(c.receiver<Duration>().negated()); }},
    {Method, "total", 1, total},
};

constexpr Entry date[] = {
    {Method, "toPlainYearMonth", 0,
     [](const Call& c) { return c.wrap(take(c.receiver<PlainDate>().to_plain_year_month())); }},
    {Method, "toPlainMonthDay", 0,
     [](const Call& c) { return c.wrap(take(c.receiver<PlainDate>().to_plain_month_day())); }},
    {Method, "toPlainDateTime", 0,
     [](const Call& c) {
       return c.wrap(
           take(c.receiver<PlainDate>().to_plain_date_time(optional_time(c, c.args[0]).get())));
     }},
    {Method, "toZonedDateTime", 1, date_to_zoned},
};
constexpr Entry date_time[] = {{Method, "toZonedDateTime", 1, date_time_to_zoned}};
constexpr Entry year_month[] = {{Method, "toPlainDate", 1, to_date<PlainYearMonth>}};
constexpr Entry month_day[] = {getter<&PlainMonthDay::day>("day"),
                               {Method, "toPlainDate", 1, to_date<PlainMonthDay>}};

constexpr Entry zoned[] = {
    {Getter, "timeZoneId", 0,
     [](const Call& c) { return c.js(c.receiver<ZonedDateTime>().timezone().identifier()); }},
    {Getter, "offset", 0,
     [](const Call& c) { return c.js(take(c.receiver<ZonedDateTime>().offset())); }},
    {Getter, "hoursInDay", 0,
     [](const Call& c) { return c.js(take(c.receiver<ZonedDateTime>().hours_in_day())); }},
    getter<&ZonedDateTime::offset_nanoseconds>("offsetNanoseconds"),
    {Method, "toInstant", 0,
     [](const Call& c) { return c.wrap(c.receiver<ZonedDateTime>().to_instant()); }},
    {Method, "startOfDay", 0,
     [](const Call& c) { return c.wrap(take(c.receiver<ZonedDateTime>().start_of_day())); }},
    {Method, "toPlainDateTime", 0,
     [](const Call& c) { return c.wrap(c.receiver<ZonedDateTime>().to_plain_datetime()); }},
    {Method, "withTimeZone", 1,
     [](const Call& c) {
       return c.wrap(take(c.receiver<ZonedDateTime>().with_timezone(zone(c, c.args[0]))));
     }},
    {Method, "getTimeZoneTransition", 1, transition},
};

template <class T, int length>
void bind_type(Api api, JS ns, JS state,
               std::initializer_list<std::span<const Entry>> groups = {}) {
  static constexpr Entry constructor{Constructor, type_info<T>.name, length, construct<T>};
  JS ctor = function(api, state, constructor);
  JS proto = api.get(ctor, "prototype");
  api.define(ctor, api.js("prototype"), proto, napi_default);
  api.tag(proto, std::string("Temporal.") + type_info<T>.name);
  auto key = api.js(type_info<T>.name);
  api.define(state, key, proto);
  api.define(ns, key, ctor);
  auto add = [&](const Entry& e) {
    auto name = api.js(e.name);
    auto fn = function(api, state, e);
    if (e.role == Getter)
      check(napi_extension::define_accessor(api.env, proto, name, fn, api.undefined(),
                                           napi_configurable));
    else
      api.define(e.role == Static ? ctor : proto, name, fn);
  };
  for (auto& e : common<T>) add(e);
  if constexpr (!std::is_same_v<T, Duration>) {
    static constexpr Entry equals{Method, "equals", 1, [](const Call& c) {
                                    const auto& self = c.receiver<T>();
                                    return c.js(self.equals(*from<T>(c, c.args[0], c.undefined())));
                                  }};
    add(equals);
  }
  if constexpr (!std::is_same_v<T, Instant>) {
    static constexpr Entry with{Method, "with", 1, with_fields<T>};
    add(with);
  }
  if constexpr (!std::is_same_v<T, PlainMonthDay>) {
    for (auto& e : math_methods<T>) add(e);
    if constexpr (!std::is_same_v<T, Duration>)
      for (auto& e : differences<T>) add(e);
  }
  if constexpr (has_time<T> || !has_calendar<T>) {
    static constexpr Entry round{Method, "round", 1, round_value<T>};
    add(round);
  }
  for (auto group : groups)
    for (auto& e : group) add(e);
}

// temporal_capi resolves IANA names but leaves system zone discovery to the host.
TimeZone local_zone() {
  std::string name;
  if (const char* tz = std::getenv("TZ")) {
    name = *tz == ':' ? tz + 1 : tz;
  } else {
#if __cpp_lib_chrono >= 201907L
    try {
      name = std::chrono::current_zone()->name();
    } catch (const std::runtime_error&) {
      // Fall back to the system files if the C++ time zone database is unavailable.
    }
#endif
#ifndef _WIN32
    if (name.empty()) {
      std::error_code ec;
      name = std::filesystem::read_symlink("/etc/localtime", ec).string();
      if (ec) std::ifstream("/etc/timezone") >> name;
    }
#endif
  }
  constexpr std::string_view prefix = "zoneinfo/";
  if (auto pos = name.rfind(prefix); pos != std::string::npos) name.erase(0, pos + prefix.size());
  return TimeZone::try_from_identifier_str(name).ok().value_or(TimeZone::utc());
}

template <class T>
JS now(const Call& c) {
  using namespace std::chrono;
  auto timestamp = [] {
    auto ns = duration_cast<nanoseconds>(system_clock::now().time_since_epoch()).count();
    return I128Nanoseconds{ns < 0 ? sign : 0, ns < 0 ? uint64_t{0} - uint64_t(ns) : uint64_t(ns)};
  };
  if constexpr (std::is_same_v<T, Instant>)
    return c.wrap(take(T::try_new(timestamp())));
  else {
    auto tz = c.absent(c.args[0]) ? local_zone() : zone(c, c.args[0]);
    return c.wrap(take(T::from_epoch_nanoseconds(timestamp(), tz)));
  }
}

JS namespace_for(Api api, JS state) {
  JS saved = api.get(state, "namespace");
  if (!api.absent(saved)) return saved;
  JS ns = api.out(napi_create_object);
  api.tag(ns, "Temporal");
  JS clock = api.out(napi_create_object);
  api.tag(clock, "Temporal.Now");
  api.define(ns, api.js("Now"), clock);
  static constexpr Entry methods[] = {
      {Entry::Static, "timeZoneId", 0,
       [](const Call& c) { return c.js(local_zone().identifier()); }},
      {Entry::Static, "instant", 0, now<Instant>},
      {Entry::Static, "plainDateISO", 0, now<PlainDate>},
      {Entry::Static, "plainTimeISO", 0, now<PlainTime>},
      {Entry::Static, "plainDateTimeISO", 0, now<PlainDateTime>},
      {Entry::Static, "zonedDateTimeISO", 0, now<ZonedDateTime>},
  };
  for (auto& entry : methods) api.define(clock, api.js(entry.name), function(api, state, entry));
  bind_type<Instant, 1>(api, ns, state, {epoch<Instant>, instant});
  bind_type<Duration, 0>(api, ns, state, {duration});
  bind_type<PlainDate, 3>(
      api, ns, state, {calendar<PlainDate>, year_fields<PlainDate>, date_fields<PlainDate>, date});
  bind_type<PlainTime, 0>(api, ns, state, {time_fields<PlainTime>});
  bind_type<PlainDateTime, 3>(
      api, ns, state,
      {calendar<PlainDateTime>, year_fields<PlainDateTime>, date_fields<PlainDateTime>,
       time_fields<PlainDateTime>, split_date_time<PlainDateTime>, date_time});
  bind_type<PlainYearMonth, 2>(api, ns, state,
                               {calendar<PlainYearMonth>, year_fields<PlainYearMonth>, year_month});
  bind_type<PlainMonthDay, 2>(api, ns, state, {calendar<PlainMonthDay>, month_day});
  bind_type<ZonedDateTime, 2>(api, ns, state,
                              {epoch<ZonedDateTime>, calendar<ZonedDateTime>,
                               year_fields<ZonedDateTime>, date_fields<ZonedDateTime>,
                               time_fields<ZonedDateTime>, split_date_time<ZonedDateTime>, zoned});
  api.define(state, api.js("namespace"), ns);
  return ns;
}

JS date_instant(const Call& c) {
  double ms;
  auto s = napi_get_date_value(c.env, c.self, &ms);
  if (s == napi_date_expected) type_error();
  check(s);
  namespace_for(c, c.state);
  return milliseconds(c, ms);
}

JS initialize(const Call& c) {
  static constexpr Entry convert{Entry::Method, "toTemporalInstant", 0, date_instant};
  if (c.text(c.args[0]) == "Temporal") return namespace_for(c, c.state);
  return function(c, c.state, convert);
}

JS new_state(Api api) {
  JS state = api.with_proto(api.out(napi_get_null));
  static std::atomic<uint64_t> serial{1};
  auto id = serial.fetch_add(1);
  if (id >= (uint64_t{1} << 53)) range_error();
  api.define(state, api.js("id"), api.js(id));
  return state;
}

bool missing(Api api, JS target, JS key) {
  bool lazy;
  check(unofficial_napi_is_lazy_data_property(api.env, target, key, &lazy));
  return !lazy && api.absent(api.out(napi_get_property, target, key));
}

void install(Api api) {
  auto global = api.out(napi_extension::get_intrinsic, intrinsic::global);
  auto key = api.js("Temporal");
  if (!missing(api, global, key)) return;
  auto date = api.out(napi_get_prototype, api.out(napi_create_date, 0.));
  auto method = api.js("toTemporalInstant");
  bool add_date = missing(api, date, method);
  static constexpr Entry initializer{Entry::Static, "Temporal", 1, initialize};
  auto init = function(api, new_state(api), initializer);
  auto lazy = [&](JS object, JS name) {
    auto keys = api.out(napi_create_array_with_length, 1);
    api.define(keys, api.js("0"), name);
    auto status = unofficial_napi_define_lazy_data_properties(api.env, object, keys, init, data);
    if (status == napi_generic_failure) type_error();
    check(status);
  };
  napi_extension::own_descriptor original{};
  if (add_date) check(napi_extension::get_own_descriptor(api.env, global, key, &original));
  lazy(global, key);
  if (!add_date) return;
  try {
    lazy(date, method);
  } catch (...) {
    // If Date.prototype is frozen, undo the global definition as well.
    if (original.value)
      api.define(global, key, original.value, original.attributes);
    else if (original.getter)
      check(napi_extension::define_accessor(api.env, global, key, original.getter, original.setter,
                                           original.attributes));
    else
      check(napi_delete_property(api.env, global, key, nullptr));
    throw;
  }
}
}  // namespace

extern "C" napi_status NAPI_CDECL napi_temporal_create(napi_env env, JS* out) {
  if (!env || !out) return napi_invalid_arg;
  return boundary(env, out, [&] { return namespace_for(Api{env}, new_state(Api{env})); });
}

extern "C" napi_status NAPI_CDECL unofficial_napi_temporal_install(napi_env env) {
  if (!env) return napi_invalid_arg;
  JS result;
  return boundary(env, &result, [&] {
    install(Api{env});
    return Api{env}.undefined();
  });
}
