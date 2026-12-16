#pragma once
#include "napi.hpp"

namespace {
template <class T>
constexpr bool has_time = std::is_same_v<T, PlainTime> || std::is_same_v<T, PlainDateTime> ||
                          std::is_same_v<T, ZonedDateTime>;
template <class T>
constexpr bool has_calendar =
    !std::is_same_v<T, PlainTime> && !std::is_same_v<T, Instant> && !std::is_same_v<T, Duration>;

Kind calendar_id(const Call& c, JS v) {
  if (c.absent(v)) return Kind::Iso;
  auto kind = Kind::get_for_str(c.text(v));
  if (!kind) range_error();
  return *kind;
}

Kind calendar_of(const Call& c, JS v) {
  if (c.object(v)) {
    if (auto* d = c.slot<PlainDate>(v)) return d->calendar().kind();
    if (auto* d = c.slot<PlainDateTime>(v)) return d->calendar().kind();
    if (auto* d = c.slot<PlainYearMonth>(v)) return d->calendar().kind();
    if (auto* d = c.slot<PlainMonthDay>(v)) return d->calendar().kind();
    if (auto* d = c.slot<ZonedDateTime>(v)) return d->calendar().kind();
  }
  auto kind = Kind::parse_temporal_calendar_string(c.text(v));
  if (!kind) range_error();
  return *kind;
}

TimeZone zone(const Call& c, JS value) {
  if (auto* z = c.slot<ZonedDateTime>(value)) return z->timezone();
  return take(TimeZone::try_from_str(c.text(value)));
}

template <class E>
E choice(std::string_view value, std::initializer_list<std::pair<std::string_view, E>> options) {
  for (auto [key, option] : options)
    if (key == value) return option;
  range_error();
}

Disambiguation disambiguation(std::string_view name) {
  return choice<Disambiguation>(name, {{"compatible", Disambiguation::Compatible},
                                       {"earlier", Disambiguation::Earlier},
                                       {"later", Disambiguation::Later},
                                       {"reject", Disambiguation::Reject}});
}

struct Options {
  Overflow overflow = Overflow::Constrain;
  Disambiguation disambiguate = Disambiguation::Compatible;
  std::optional<OffsetDisambiguation> offset;
};

// Options are observable. Read and coerce in spec order before validating the group.
template <class T>
Options options(const Call& c, JS bag) {
  Options out;
  if (c.absent(bag)) return out;
  if constexpr (!std::is_same_v<T, Instant> && !std::is_same_v<T, Duration>) {
    std::string disambiguate;
    std::optional<std::string> offset;
    if constexpr (std::is_same_v<T, ZonedDateTime>) {
      disambiguate = c.option_string(bag, "disambiguation", "compatible");
      offset = c.option_text(bag, "offset");
    }
    auto overflow = c.option_string(bag, "overflow", "constrain");
    out.overflow = choice<Overflow>(
        overflow, {{"constrain", Overflow::Constrain}, {"reject", Overflow::Reject}});
    if constexpr (std::is_same_v<T, ZonedDateTime>) {
      out.disambiguate = disambiguation(disambiguate);
      using O = OffsetDisambiguation;
      if (offset)
        out.offset = choice<O>(
            *offset,
            {{"use", O::Use}, {"prefer", O::Prefer}, {"ignore", O::Ignore}, {"reject", O::Reject}});
    }
  }
  return out;
}

// Read unbounded numbers first. A later overflow option controls clamping.
struct Clock {
  std::optional<double> hour, minute, second, millisecond, microsecond, nanosecond;

  PartialTime time(Overflow overflow) const {
    auto field = [overflow]<class N>(std::optional<double> value, N max) -> std::optional<N> {
      if (!value) return {};
      // Leave range rejection to Temporal after it checks required date fields.
      // Even an input outside the C integer range can be represented as max + 1.
      if (overflow == Overflow::Reject && (*value < 0 || *value > max))
        return static_cast<N>(max + 1);
      return static_cast<N>(std::clamp(*value, 0., static_cast<double>(max)));
    };
    return {field(hour, uint8_t{23}),          field(minute, uint8_t{59}),
            field(second, uint8_t{59}),        field(millisecond, uint16_t{999}),
            field(microsecond, uint16_t{999}), field(nanosecond, uint16_t{999})};
  }
};

Clock clock_args(const Call& c, size_t start) {
  auto next = [&] {
    JS v = c.args[start++];
    return c.absent(v) ? 0. : c.integer(v);
  };
  return {next(), next(), next(), next(), next(), next()};
}

// PartialDate borrows its strings. Keep their storage with the fields until
// temporal_capi has consumed them, including across reentrant option getters.
struct Fields {
  Fields() = default;
  Fields(const Fields&) = delete;
  Fields& operator=(const Fields&) = delete;

  PartialDate date{};
  Clock clock;
  std::string era, code;
  std::optional<std::string> offset;
  std::optional<TimeZone> timezone;

  template <class T>
  void read(const Call& c, JS bag, const T* base) {
    if (!c.object(bag)) type_error();
    if (base) {
      if (c.slot<Instant>(bag) || c.slot<Duration>(bag) || c.slot<PlainTime>(bag) ||
          c.slot<PlainDate>(bag) || c.slot<PlainDateTime>(bag) || c.slot<PlainMonthDay>(bag) ||
          c.slot<PlainYearMonth>(bag) || c.slot<ZonedDateTime>(bag) ||
          !c.absent(c.get(bag, "calendar")) || !c.absent(c.get(bag, "timeZone")))
        type_error();
    }
    if constexpr (has_calendar<T>) {
      if (base)
        date.calendar = base->calendar().kind();
      else {
        JS cal = c.get(bag, "calendar");
        date.calendar = c.absent(cal) ? Kind(Kind::Iso) : calendar_of(c, cal);
      }
    }

    bool any = false;
    auto number = [&](const char* key) -> std::optional<double> {
      auto v = c.get(bag, key);
      if (c.absent(v)) return {};
      any = true;
      return c.integer(v);
    };
    auto positive = [&](const char* key) -> std::optional<uint8_t> {
      auto n = number(key);
      if (!n) return {};
      if (*n <= 0) range_error();
      return static_cast<uint8_t>(std::min(255., *n));
    };
    if constexpr (has_calendar<T>) {
      if constexpr (!std::is_same_v<T, PlainYearMonth>) date.day = positive("day");
      if (date.calendar != Kind::Iso && date.calendar != Kind::Chinese &&
          date.calendar != Kind::Dangi) {
        auto v = c.get(bag, "era");
        if (!c.absent(v)) {
          any = true;
          era = c.text(c.out(napi_coerce_to_string, v));
          date.era = era;
        }
        if (auto y = number("eraYear")) date.era_year = narrow<int32_t>(*y);
      }
    }
    if constexpr (has_time<T>) {
      clock.hour = number("hour");
      clock.microsecond = number("microsecond");
      clock.millisecond = number("millisecond");
      clock.minute = number("minute");
    }
    if constexpr (has_calendar<T>) {
      date.month = positive("month");
      auto v = c.get(bag, "monthCode");
      if (!c.absent(v)) {
        any = true;
        code = c.text(c.primitive(v, true));
        if (!((code.size() == 3 || (code.size() == 4 && code[3] == 'L')) && code[0] == 'M' &&
              code[1] >= '0' && code[1] <= '9' && code[2] >= '0' && code[2] <= '9'))
          range_error();
        date.month_code = code;
      }
    }
    if constexpr (has_time<T>) clock.nanosecond = number("nanosecond");
    if constexpr (std::is_same_v<T, ZonedDateTime>) {
      auto v = c.get(bag, "offset");
      if (!c.absent(v)) {
        any = true;
        offset = c.text(c.primitive(v, true));
        take(TimeZone::try_from_offset_str(*offset));
      }
    }
    if constexpr (has_time<T>) clock.second = number("second");
    if constexpr (std::is_same_v<T, ZonedDateTime>) {
      if (!base) {
        auto v = c.get(bag, "timeZone");
        if (!c.absent(v)) timezone = zone(c, v);
      }
    }
    if constexpr (has_calendar<T>) {
      if (auto y = number("year")) {
        if (std::is_same_v<T, PlainMonthDay> && date.calendar == Kind::Iso)
          *y = std::fmod(*y, 400.);
        date.year = narrow<int32_t>(*y);
      }
    }
    if (!any && !timezone) type_error();
  }

  template <class T>
  std::unique_ptr<T> make(Options opts, const T* base = nullptr) const {
    if constexpr (has_calendar<T>) {
      if (!base && !date.month && date.month_code.empty()) type_error();
    }
    if constexpr (std::is_same_v<T, ZonedDateTime>) {
      PartialZonedDateTime fields{date, clock.time(opts.overflow), offset, timezone};
      if (base) return take(base->with(fields, opts.disambiguate, opts.offset, opts.overflow));
      if (!timezone) type_error();
      return take(T::from_partial(fields, opts.overflow, opts.disambiguate, opts.offset));
    } else {
      auto fields = [&] {
        if constexpr (std::is_same_v<T, PlainDateTime>)
          return PartialDateTime{date, clock.time(opts.overflow)};
        else if constexpr (std::is_same_v<T, PlainTime>)
          return clock.time(opts.overflow);
        else
          return date;
      }();
      return take(base ? base->with(fields, opts.overflow)
                       : T::from_partial(fields, opts.overflow));
    }
  }
};

int64_t int64(double n) {
  if (n < -0x1p63 || n >= 0x1p63) range_error();
  return static_cast<int64_t>(n);
}

std::unique_ptr<Duration> duration_fields(const Call& c, JS bag, const Duration* base = nullptr) {
  if (!c.object(bag)) type_error();
  PartialDuration d{};
  auto field = [&](auto& dest, const char* name) {
    auto v = c.get(bag, name);
    if (c.absent(v)) return;
    auto n = c.integer(v, true);
    if constexpr (std::is_same_v<std::decay_t<decltype(dest)>, std::optional<double>>)
      dest = n;
    else
      dest = int64(n);
  };
  field(d.days, "days");
  field(d.hours, "hours");
  field(d.microseconds, "microseconds");
  field(d.milliseconds, "milliseconds");
  field(d.minutes, "minutes");
  field(d.months, "months");
  field(d.nanoseconds, "nanoseconds");
  field(d.seconds, "seconds");
  field(d.weeks, "weeks");
  field(d.years, "years");
  if (d.is_empty()) type_error();
  if (!base) return take(Duration::from_partial_duration(d));
  return take(Duration::try_new(
      d.years.value_or(base->years()), d.months.value_or(base->months()),
      d.weeks.value_or(base->weeks()), d.days.value_or(base->days()),
      d.hours.value_or(base->hours()), d.minutes.value_or(base->minutes()),
      d.seconds.value_or(base->seconds()), d.milliseconds.value_or(base->milliseconds()),
      d.microseconds.value_or(base->microseconds()), d.nanoseconds.value_or(base->nanoseconds())));
}

// The IXDTF parser in temporal_rs 0.2.6 accepts repeated duration units
// and oversized unsigned components that would overflow during conversion.
void validate_duration(std::string_view source) {
  uint64_t number = 0;
  uint32_t units = 0;
  for (char ch : source) {
    if (ch >= '0' && ch <= '9') {
      number = number * 10 + (ch - '0');
      if (number >= (uint64_t{1} << 53)) range_error();
      continue;
    }
    number = 0;
    if (ch >= 'a' && ch <= 'z') ch -= 'a' - 'A';
    if (ch == 'T') units = 0;
    if (std::string_view("YMWDHS").find(ch) != std::string_view::npos) {
      auto bit = 1u << (ch - 'A');
      if (units & bit) range_error();
      units |= bit;
    }
  }
}

template <class T>
std::unique_ptr<T> parse(const Call& c, const std::string& source, JS bag) {
  // IXDTF only checks the first component of a time zone annotation.
  for (size_t pos = source.find('/'); pos != std::string::npos; pos = source.find('/', pos + 1)) {
    char ch = source[pos + 1];
    if (!(('a' <= ch && ch <= 'z') || ('A' <= ch && ch <= 'Z') || ch == '.' || ch == '_'))
      range_error();
  }
  if constexpr (std::is_same_v<T, ZonedDateTime>) {
    auto parsed = take(ParsedZonedDateTime::from_utf8(source));
    auto opts = options<T>(c, bag);
    return take(T::from_parsed(*parsed, opts.disambiguate,
                               opts.offset.value_or(OffsetDisambiguation::Reject)));
  } else {
    if constexpr (std::is_same_v<T, Duration>) validate_duration(source);
    auto result = T::from_utf8(source);
    if constexpr (std::is_same_v<T, PlainTime>) {
      // Only complete MonthDay and YearMonth strings make a time ambiguous.
      auto bare = std::string_view(source).substr(0, source.find('['));
      if (!result.is_ok() && !bare.empty() && bare.front() >= '0' && bare.front() <= '9' &&
          !PlainMonthDay::from_utf8(bare).is_ok() && !PlainYearMonth::from_utf8(bare).is_ok())
        result = T::from_utf8("T" + source);
    }
    auto value = take(std::move(result));
    options<T>(c, bag);
    return value;
  }
}

// Native Temporal inputs bypass observable property lookups, even for subclasses.
template <class T>
std::unique_ptr<T> from_slot(const Call& c, JS value, JS bag) {
  if (auto* v = c.slot<T>(value)) {
    options<T>(c, bag);
    return v->clone();
  }
  if constexpr (std::is_same_v<T, Instant>) {
    if (auto* z = c.slot<ZonedDateTime>(value)) return z->to_instant();
  }
  if constexpr (std::is_same_v<T, PlainDate> || std::is_same_v<T, PlainTime> ||
                std::is_same_v<T, PlainDateTime>) {
    if (auto* z = c.slot<ZonedDateTime>(value)) {
      options<T>(c, bag);
      if constexpr (std::is_same_v<T, PlainDate>) return z->to_plain_date();
      if constexpr (std::is_same_v<T, PlainTime>) return z->to_plain_time();
      if constexpr (std::is_same_v<T, PlainDateTime>) return z->to_plain_datetime();
    }
    if constexpr (std::is_same_v<T, PlainDateTime>) {
      if (auto* d = c.slot<PlainDate>(value)) {
        options<T>(c, bag);
        return take(d->to_plain_date_time(nullptr));
      }
    } else if (auto* dt = c.slot<PlainDateTime>(value)) {
      options<T>(c, bag);
      if constexpr (std::is_same_v<T, PlainDate>)
        return dt->to_plain_date();
      else
        return dt->to_plain_time();
    }
  }
  return nullptr;
}

template <class T>
std::unique_ptr<T> from(const Call& c, JS value, JS bag) {
  if (c.type(value) == napi_string) return parse<T>(c, c.text(value), bag);
  if (!c.object(value)) type_error();
  if (auto native = from_slot<T>(c, value, bag)) return native;
  if constexpr (std::is_same_v<T, Instant>) {
    return parse<T>(c, c.text(c.out(napi_coerce_to_string, value)), bag);
  } else if constexpr (std::is_same_v<T, Duration>) {
    return duration_fields(c, value);
  } else {
    Fields fields;
    fields.read<T>(c, value, nullptr);
    return fields.make<T>(options<T>(c, bag));
  }
}

OwnedRelativeTo relative_to(const Call& c, JS options) {
  JS v = c.option(options, "relativeTo");
  if (c.absent(v)) return {};
  if (c.type(v) == napi_string) return take(OwnedRelativeTo::from_utf8(c.text(v)));
  if (auto* d = c.slot<PlainDate>(v)) return {d->clone(), nullptr};
  if (auto* dt = c.slot<PlainDateTime>(v)) return {dt->to_plain_date(), nullptr};
  if (auto* z = c.slot<ZonedDateTime>(v)) return {nullptr, z->clone()};
  Fields fields;
  fields.read<ZonedDateTime>(c, v, nullptr);
  if (fields.timezone) return {nullptr, fields.make<ZonedDateTime>({})};
  return {fields.make<PlainDate>({}), nullptr};
}

RelativeTo borrow(const OwnedRelativeTo& relative) {
  return {relative.date.get(), relative.zoned.get()};
}

std::unique_ptr<PlainTime> optional_time(const Call& c, JS v) {
  return c.absent(v) ? nullptr : from<PlainTime>(c, v, c.undefined());
}
}  // namespace
