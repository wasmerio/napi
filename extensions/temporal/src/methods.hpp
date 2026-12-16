#pragma once
#include "convert.hpp"

namespace {
template <class T>
JS construct(const Call& c) {
  const auto& a = c.args;
  // Evaluate arguments left to right before narrowing integral fields.
  if constexpr (std::is_same_v<T, Instant>) {
    return c.wrap(take(Instant::try_new(c.nanos(a[0]))), c.self);
  } else if constexpr (std::is_same_v<T, ZonedDateTime>) {
    auto ns = c.nanos(a[0]);
    auto name = c.text(a[1]);
    auto cal = calendar_id(c, a[2]);
    return c.wrap(take(T::try_new(ns, cal, take(TimeZone::try_from_identifier_str(name)))), c.self);
  } else if constexpr (std::is_same_v<T, Duration>) {
    double d[10]{};
    for (size_t i = 0; i < 10; ++i)
      if (!c.absent(a[i])) d[i] = c.integer(a[i], true);
    return c.wrap(take(T::try_new(int64(d[0]), int64(d[1]), int64(d[2]), int64(d[3]), int64(d[4]),
                                  int64(d[5]), int64(d[6]), int64(d[7]), d[8], d[9])),
                  c.self);
  } else if constexpr (std::is_same_v<T, PlainTime>) {
    return c.wrap(take(T::from_partial(clock_args(c, 0).time(Overflow::Reject), Overflow::Reject)),
                  c.self);
  } else if constexpr (std::is_same_v<T, PlainMonthDay>) {
    auto month = c.integer(a[0]);
    auto day = c.integer(a[1]);
    auto cal = calendar_id(c, a[2]);
    auto year = c.absent(a[3]) ? 1972 : c.integer(a[3]);
    return c.wrap(take(T::try_new_with_overflow(narrow<uint8_t>(month), narrow<uint8_t>(day), cal,
                                                Overflow::Reject, narrow<int32_t>(year))),
                  c.self);
  } else {
    auto year = c.integer(a[0]);
    auto month = c.integer(a[1]);
    if constexpr (std::is_same_v<T, PlainYearMonth>) {
      auto cal = calendar_id(c, a[2]);
      auto day = c.absent(a[3]) ? 1 : c.integer(a[3]);
      return c.wrap(take(T::try_new_with_overflow(narrow<int32_t>(year), narrow<uint8_t>(month),
                                                  narrow<uint8_t>(day), cal, Overflow::Reject)),
                    c.self);
    } else {
      auto day = c.integer(a[2]);
      Clock clock;
      if constexpr (std::is_same_v<T, PlainDateTime>) clock = clock_args(c, 3);
      auto cal = calendar_id(c, a[has_time<T> ? 9 : 3]);
      auto date = take(PlainDate::try_new(narrow<int32_t>(year), narrow<uint8_t>(month),
                                          narrow<uint8_t>(day), cal));
      if constexpr (std::is_same_v<T, PlainDate>)
        return c.wrap(std::move(date), c.self);
      else {
        auto time = take(PlainTime::from_partial(clock.time(Overflow::Reject), Overflow::Reject));
        return c.wrap(take(date->to_plain_date_time(time.get())), c.self);
      }
    }
  }
}

template <class T>
JS compare(const Call& c) {
  auto a = from<T>(c, c.args[0], c.undefined());
  auto b = from<T>(c, c.args[1], c.undefined());
  if constexpr (std::is_same_v<T, Instant>)
    return c.js(a->compare(*b));
  else if constexpr (std::is_same_v<T, ZonedDateTime>)
    return c.js(a->compare_instant(*b));
  else if constexpr (std::is_same_v<T, Duration>) {
    auto relative = relative_to(c, c.args[2]);
    return c.js(take(a->compare(*b, borrow(relative))));
  } else
    return c.js(T::compare(*a, *b));
}

template <class T>
JS with_fields(const Call& c) {
  const T& self = c.receiver<T>();
  if constexpr (std::is_same_v<T, Duration>)
    return c.wrap(duration_fields(c, c.args[0], &self));
  else {
    Fields fields;
    fields.read(c, c.args[0], &self);
    return c.wrap(fields.make(options<T>(c, c.args[1]), &self));
  }
}

template <class T, bool subtract>
JS arithmetic(const Call& c) {
  const T& self = c.receiver<T>();
  auto d = from<Duration>(c, c.args[0], c.undefined());
  if constexpr (has_calendar<T>) {
    auto mode = options<PlainDate>(c, c.args[1]).overflow;
    return c.wrap(take(subtract ? self.subtract(*d, mode) : self.add(*d, mode)));
  } else {
    return c.wrap(take(subtract ? self.subtract(*d) : self.add(*d)));
  }
}

Unit unit(std::string_view s) {
  if (s.ends_with('s')) s.remove_suffix(1);
  if (s == "day") return Unit::Day;
  if (s == "week") return Unit::Week;
  if (s == "month") return Unit::Month;
  if (s == "year") return Unit::Year;
  if (s == "hour") return Unit::Hour;
  if (s == "minute") return Unit::Minute;
  if (s == "second") return Unit::Second;
  if (s == "millisecond") return Unit::Millisecond;
  if (s == "microsecond") return Unit::Microsecond;
  if (s == "nanosecond") return Unit::Nanosecond;
  range_error();
}

RoundingMode rounding(std::string_view s) {
  if (s == "trunc") return RoundingMode::Trunc;
  if (s == "expand") return RoundingMode::Expand;
  if (s == "floor") return RoundingMode::Floor;
  if (s == "ceil") return RoundingMode::Ceil;
  if (s == "halfEven") return RoundingMode::HalfEven;
  if (s == "halfExpand") return RoundingMode::HalfExpand;
  if (s == "halfTrunc") return RoundingMode::HalfTrunc;
  if (s == "halfFloor") return RoundingMode::HalfFloor;
  if (s == "halfCeil") return RoundingMode::HalfCeil;
  range_error();
}

// Duration.round, the other round methods, and until/since share a settings
// layout, but only some of them read largestUnit or relativeTo.
RoundingOptions read_rounding(const Call& c, JS bag, bool difference,
                              OwnedRelativeTo* relative = nullptr) {
  RoundingOptions out{};
  if (!difference) {
    if (c.absent(bag)) type_error();
    if (c.type(bag) == napi_string) {
      out.smallest_unit = unit(c.text(bag));
      return out;
    }
  }
  std::optional<std::string> largest;
  if (difference || relative) largest = c.option_text(bag, "largestUnit");
  if (relative) *relative = relative_to(c, bag);
  JS inc = c.option(bag, "roundingIncrement");
  if (!c.absent(inc)) out.increment = narrow<uint32_t>(c.integer(inc));
  auto mode = c.option_text(bag, "roundingMode");
  auto smallest = c.option_text(bag, "smallestUnit");
  if (largest) out.largest_unit = *largest == "auto" ? Unit(Unit::Auto) : unit(*largest);
  if (mode) out.rounding_mode = rounding(*mode);
  if (smallest) out.smallest_unit = unit(*smallest);
  if (!difference && !smallest && !largest) range_error();
  return out;
}

template <class T>
JS round_value(const Call& c) {
  const auto& self = c.receiver<T>();
  if constexpr (std::is_same_v<T, Duration>) {
    OwnedRelativeTo relative;
    auto opts = read_rounding(c, c.args[0], false, &relative);
    return c.wrap(take(self.round(opts, borrow(relative))));
  } else
    return c.wrap(take(self.round(read_rounding(c, c.args[0], false))));
}

template <class T, bool since>
JS difference(const Call& c) {
  const auto& self = c.receiver<T>();
  auto other = from<T>(c, c.args[0], c.undefined());
  auto r = read_rounding(c, c.args[1], true);
  DifferenceSettings opts{r.largest_unit, r.smallest_unit, r.rounding_mode, r.increment};
  return c.wrap(take(since ? self.since(*other, opts) : self.until(*other, opts)));
}

JS total(const Call& c) {
  const auto& d = c.receiver<Duration>();
  auto bag = c.args[0];
  if (c.absent(bag)) type_error();
  if (c.type(bag) == napi_string) return c.js(take(d.total(unit(c.text(bag)), {})));
  auto relative = relative_to(c, bag);
  return c.js(take(d.total(unit(c.option_string(bag, "unit", "")), borrow(relative))));
}

DisplayCalendar calendar_display(std::string_view name) {
  using D = DisplayCalendar;
  return choice<D>(
      name,
      {{"auto", D::Auto}, {"always", D::Always}, {"never", D::Never}, {"critical", D::Critical}});
}

template <class T, bool use_options>
JS format(const Call& c) {
  const T& value = c.receiver<T>();
  JS bag = use_options ? c.args[0] : c.undefined();
  std::string calendar;
  if constexpr (has_calendar<T>) calendar = c.option_string(bag, "calendarName", "auto");
  if constexpr (has_calendar<T> && !has_time<T>) {
    return c.js(value.to_ixdtf_string(calendar_display(calendar)));
  } else {
    ToStringRoundingOptions opts{};
    auto digits = c.option(bag, "fractionalSecondDigits");
    if (c.type(digits) == napi_number) {
      double n;
      check(napi_get_value_double(c.env, digits, &n));
      if (!(n >= 0 && n < 10)) range_error();
      opts.precision.precision = static_cast<uint8_t>(n);
    } else if (!c.absent(digits) && c.text(c.out(napi_coerce_to_string, digits)) != "auto")
      range_error();
    std::string offset, zone_name;
    if constexpr (std::is_same_v<T, ZonedDateTime>) offset = c.option_string(bag, "offset", "auto");
    auto mode = c.option_text(bag, "roundingMode");
    auto smallest = c.option_text(bag, "smallestUnit");
    JS tz = nullptr;
    if constexpr (std::is_same_v<T, Instant>) tz = c.option(bag, "timeZone");
    if constexpr (std::is_same_v<T, ZonedDateTime>)
      zone_name = c.option_string(bag, "timeZoneName", "auto");
    if (mode) opts.rounding_mode = rounding(*mode);
    if (smallest) {
      opts.smallest_unit = unit(*smallest);
      if (*opts.smallest_unit >= Unit::Hour) range_error();
    }
    if constexpr (std::is_same_v<T, Instant>) {
      std::optional<TimeZone> time_zone;
      if (!c.absent(tz)) time_zone = zone(c, tz);
      return c.js(take(value.to_ixdtf_string_with_compiled_data(time_zone, opts)));
    } else if constexpr (std::is_same_v<T, ZonedDateTime>) {
      using O = DisplayOffset;
      using Z = DisplayTimeZone;
      auto o = choice<O>(offset, {{"auto", O::Auto}, {"never", O::Never}});
      auto z =
          choice<Z>(zone_name, {{"auto", Z::Auto}, {"never", Z::Never}, {"critical", Z::Critical}});
      return c.js(take(value.to_ixdtf_string(o, z, calendar_display(calendar), opts)));
    } else if constexpr (std::is_same_v<T, PlainDateTime>)
      return c.js(take(value.to_ixdtf_string(opts, calendar_display(calendar))));
    else if constexpr (std::is_same_v<T, PlainTime>)
      return c.js(take(value.to_ixdtf_string(opts)));
    else
      return c.js(take(value.to_string(opts)));
  }
}

template <class T>
JS to_date(const Call& c) {
  const T& self = c.receiver<T>();
  JS bag = c.args[0];
  if (!c.object(bag)) type_error();
  PartialDate fields{};
  fields.calendar = self.calendar().kind();
  if constexpr (std::is_same_v<T, PlainYearMonth>) {
    JS v = c.get(bag, "day");
    if (c.absent(v)) type_error();
    auto n = c.integer(v);
    if (n <= 0) range_error();
    fields.day = static_cast<uint8_t>(std::min(255., n));
    return c.wrap(take(self.to_plain_date(fields)));
  } else {
    std::string era;
    if (fields.calendar != Kind::Iso && fields.calendar != Kind::Chinese &&
        fields.calendar != Kind::Dangi) {
      auto v = c.option_text(bag, "era");
      if (v) {
        era = *v;
        fields.era = era;
      }
      JS year = c.get(bag, "eraYear");
      if (!c.absent(year)) fields.era_year = narrow<int32_t>(c.integer(year));
    }
    JS year = c.get(bag, "year");
    if (!c.absent(year)) fields.year = narrow<int32_t>(c.integer(year));
    return c.wrap(take(self.to_plain_date(fields)));
  }
}

JS date_to_zoned(const Call& c) {
  const auto& date = c.receiver<PlainDate>();
  JS arg = c.args[0];
  bool bag = c.object(arg) && !c.slot<ZonedDateTime>(arg);
  auto tz = zone(c, bag ? c.get(arg, "timeZone") : arg);
  auto time = bag ? optional_time(c, c.get(arg, "plainTime")) : nullptr;
  return c.wrap(take(date.to_zoned_date_time(tz, time.get())));
}

JS date_time_to_zoned(const Call& c) {
  const auto& dt = c.receiver<PlainDateTime>();
  auto tz = zone(c, c.args[0]);
  auto mode = disambiguation(c.option_string(c.args[1], "disambiguation", "compatible"));
  return c.wrap(take(dt.to_zoned_date_time(tz, mode)));
}

JS transition(const Call& c) {
  const auto& z = c.receiver<ZonedDateTime>();
  JS arg = c.args[0];
  if (c.absent(arg)) type_error();
  auto name = c.type(arg) == napi_string ? c.text(arg) : c.option_string(arg, "direction", "");
  auto direction = choice<TransitionDirection>(
      name, {{"next", TransitionDirection::Next}, {"previous", TransitionDirection::Previous}});
  return c.wrap(take(z.get_time_zone_transition(direction)));
}
}  // namespace
