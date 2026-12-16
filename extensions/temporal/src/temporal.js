// Evaluated once per namespace in the active realm. Neither the N-API callback
// nor the native values are properties of the global or the public objects.
(function (native, install) {
  "use strict";
  if (install) {
    const existing = this.Temporal;
    if (existing !== undefined) return existing;
  }

  const { create, defineProperty, getOwnPropertyDescriptor } = Object;
  const { isFinite, isInteger } = Number;
  const { trunc, min, max } = Math;
  const dateTime = Function.prototype.call.bind(Date.prototype.getTime);
  const toBigInt = BigInt;
  const apply = Reflect.apply;
  const toPrimitive = Symbol.toPrimitive;
  const empty = create(null);
  const Temporal = {};
  const prototypes = create(null);
  const isObject = v => v !== null && (typeof v === "object" || typeof v === "function");

  // A derived class may initialize private fields on an object returned by
  // its base. This also works for subclasses, without visible properties,
  // per-env registries or any pointer conversion on a user-supplied value.
  class Slots extends class { constructor(target) { return target; } } {
    #type;
    #handle;
    constructor(target, type, handle) {
      super(target);
      this.#type = type;
      this.#handle = handle;
    }
    static type(value) {
      return isObject(value) && #type in value ? value.#type : undefined;
    }
    static call(op, self, other, input = empty, options = empty) {
      return native(op, self === undefined ? undefined : self.#handle,
                    other === undefined ? undefined : other.#handle, input, options,
                    options.relativeTo === undefined ? undefined : options.relativeTo.#handle);
    }
  }
  const call = Slots.call;
  function check(type, self) {
    if (Slots.type(self) !== type) throw new TypeError("Invalid Temporal." + type + " receiver");
    return self;
  }
  function wrap(type, handle) {
    if (handle === null) return null;
    return new Slots(create(prototypes[type]), type, handle);
  }
  function property(target, key, value) {
    defineProperty(target, key, { value, configurable: true, writable: true });
  }
  function tag(target, name) {
    defineProperty(target, Symbol.toStringTag, { value: name, configurable: true });
  }
  function method(target, key, length, fn) {
    // Concise methods, like the built-ins, cannot be called with new.
    const value = { [key](a, b, c) { return fn(this, a, b, c); } }[key];
    defineProperty(value, "length", { value: length });
    property(target, key, value);
  }
  function string(value) {
    if (typeof value !== "string") throw new TypeError("Expected a string");
    return value;
  }
  function integer(value, exact = false) {
    const n = +value;
    if (!isFinite(n) || (exact && !isInteger(n))) throw new RangeError("Expected a finite integer");
    return trunc(n);
  }
  // Month codes and offsets require a string primitive after coercion.
  // ToBigInt likewise needs to distinguish a boxed Number from a BigInt.
  function primitive(value, hint) {
    if (!isObject(value)) return value;
    const exotic = value[toPrimitive];
    if (exotic != null) {
      const result = apply(exotic, value, [hint]);
      if (!isObject(result)) return result;
    } else {
      for (let i = 0; i < 2; i++) {
        const fn = value[(i === 0) === (hint === "string") ? "toString" : "valueOf"];
        if (typeof fn !== "function") continue;
        const result = apply(fn, value, []);
        if (!isObject(result)) return result;
      }
    }
    throw new TypeError("Cannot convert object to primitive");
  }
  function nanos(value) {
    value = primitive(value, "number");
    // ToBigInt, unlike BigInt(), rejects numbers.
    if (typeof value === "number") throw new TypeError("Expected epoch nanoseconds as a BigInt");
    return toBigInt(value);
  }
  function zone(value) {
    return Slots.type(value) === "ZonedDateTime" ? call("get", value, undefined, "timeZoneId") : string(value);
  }
  function calendar(value) {
    const type = Slots.type(value);
    return type && type !== "Instant" && type !== "Duration" && type !== "PlainTime"
      ? call("get", value, undefined, "calendarId") : string(value);
  }

  function calendarId(value) {
    return value === "iso8601" ? value : call("calendarIdentifier", undefined, undefined, string(value));
  }

  const dateFields = ["day", "era", "eraYear", "month", "monthCode", "year"];
  const timeFields = ["hour", "microsecond", "millisecond", "minute", "nanosecond", "second"];
  const durationFields = ["years", "months", "weeks", "days", "hours", "minutes",
                          "seconds", "milliseconds", "microseconds", "nanoseconds"];
  const keys = {
    PlainDate: dateFields,
    PlainTime: timeFields,
    PlainDateTime: [...dateFields, ...timeFields].sort(),
    PlainYearMonth: ["era", "eraYear", "month", "monthCode", "year"],
    PlainMonthDay: dateFields,
    ZonedDateTime: [...dateFields, ...timeFields, "offset", "timeZone"].sort(),
    Duration: [...durationFields].sort()
  };

  // Snapshot user properties once. All subsequent N-API property reads are
  // from null-prototype records of primitives, even for Proxy inputs.
  function fields(type, value, receiver, selected) {
    const names = selected ?? keys[type];
    if (!isObject(value)) throw new TypeError("Expected a Temporal property bag");
    const out = create(null);
    let id = "iso8601";
    if (type !== "Duration") {
      if (selected) {
        // toPlainDate takes the calendar from the receiver.
        id = calendar(receiver);
      } else if (receiver) {
        if (Slots.type(value) || value.calendar !== undefined || value.timeZone !== undefined)
          throw new TypeError("Expected partial Temporal fields");
        if (type !== "PlainTime") id = calendar(receiver);
      } else if (type !== "PlainTime") {
        const cal = value.calendar;
        if (cal !== undefined) {
          id = call("calendar", undefined, undefined, calendar(cal));
          out.calendar = id;
        }
      }
    }
    let any = false;
    for (let i = 0; i < names.length; i++) {
      const key = names[i];
      if (key === "timeZone" && receiver) continue;
      if ((key === "era" || key === "eraYear") &&
          (id === "iso8601" || id === "chinese" || id === "dangi")) continue;
      const v = value[key];
      if (v === undefined) continue;
      any = true;
      switch (key) {
        case "timeZone": out[key] = zone(v); break;
        case "monthCode": case "offset":
          out[key] = string(primitive(v, "string"));
          call(key, undefined, undefined, out[key]);
          break;
        case "era":
          out[key] = `${v}`; break;
        default: {
          let n = integer(v, type === "Duration");
          if (key === "day" || key === "month") {
            if (n <= 0) throw new RangeError("Expected a positive day or month");
            n = min(255, n);
          }
          // An ISO month-day uses its year only for leap-year validation.
          if (key === "year" && type === "PlainMonthDay" && id === "iso8601") n %= 400;
          out[key] = n;
        }
      }
    }
    if (!any) throw new TypeError("No recognized Temporal fields");
    return out;
  }

  const overflow = ["overflow"];
  const zonedOptions = ["disambiguation", "offset", "overflow"];
  const difference = ["largestUnit", "roundingIncrement", "roundingMode", "smallestUnit"];
  const rounding = ["roundingIncrement", "roundingMode", "smallestUnit"];
  const durationRounding = ["largestUnit", "relativeTo", ...rounding];
  const format = ["fractionalSecondDigits", "roundingMode", "smallestUnit"];
  const formatOptions = {
    PlainDate: ["calendarName"], PlainYearMonth: ["calendarName"], PlainMonthDay: ["calendarName"],
    PlainTime: format, Duration: format, PlainDateTime: ["calendarName", ...format],
    Instant: [...format, "timeZone"],
    ZonedDateTime: ["calendarName", "fractionalSecondDigits", "offset", "roundingMode",
                    "smallestUnit", "timeZoneName"]
  };
  function options(value, names) {
    if (value === undefined) return empty;
    if (!isObject(value)) throw new TypeError("Expected Temporal options");
    const out = create(null);
    for (let i = 0; i < names.length; i++) {
      const name = names[i];
      const v = value[name];
      if (v === undefined) continue;
      switch (name) {
        case "timeZone": out.timeZone = zone(v); break;
        case "roundingIncrement": out.roundingIncrement = +v; break;
        case "relativeTo": out.relativeTo = relativeTo(v); break;
        case "fractionalSecondDigits":
          if (typeof v !== "number" && `${v}` === "auto") break;
          if (typeof v !== "number" || !(v >= 0 && v < 10)) throw new RangeError("Invalid fractionalSecondDigits");
          out[name] = trunc(v);
          break;
        default: out[name] = `${v}`;
      }
    }
    return out;
  }

  // temporal_rs stores clock components in unsigned fields. Constrain before
  // narrowing to avoid wraparound, and leave reject validation to the library.
  function constrainTime(input, opts) {
    if (opts.overflow === "reject") return;
    for (let i = 0; i < timeFields.length; i++) {
      const k = timeFields[i];
      if (input[k] === undefined) continue;
      const limit = k === "hour" ? 23 : k === "minute" || k === "second" ? 59 : 999;
      input[k] = max(0, min(limit, input[k]));
    }
  }

  function relativeTo(value) {
    if (typeof value === "string")
      return new Slots(create(null), "relativeTo", call("relativeTo", undefined, undefined, value));
    const source = Slots.type(value);
    if (source === "PlainDate" || source === "ZonedDateTime") return value;
    if (source === "PlainDateTime") return wrap("PlainDate", call("toPlainDate", value));
    const input = fields("ZonedDateTime", value);
    constrainTime(input, empty);
    const type = input.timeZone === undefined ? "PlainDate" : "ZonedDateTime";
    return wrap(type, call(type, undefined, undefined, input));
  }

  function from(type, value, opts) {
    const source = Slots.type(value);
    const names = type === "ZonedDateTime" ? zonedOptions : overflow;
    if (type === "Duration" || type === "Instant") opts = undefined;
    // Plain string parsing precedes option getters. For a zoned string,
    // disambiguation and offset are needed only after parsing the syntax.
    function validate() {
      if (opts !== undefined) call("validate", undefined, undefined, empty, options(opts, names));
    }
    if (source === type) {
      validate();
      return wrap(type, call("copy", value));
    }
    if (source === "ZonedDateTime" && type === "Instant") return wrap(type, call("toInstant", value));
    if (((source === "ZonedDateTime" || source === "PlainDateTime") &&
         (type === "PlainDate" || type === "PlainTime")) ||
        ((source === "ZonedDateTime" || source === "PlainDate") && type === "PlainDateTime")) {
      validate();
      return wrap(type, call("to" + type, value));
    }
    if (typeof value === "string" || type === "Instant") {
      const source = type === "Instant" && isObject(value) ? `${value}` : string(value);
      const input = { __proto__: null, source };
      if (type === "ZonedDateTime" && opts !== undefined) {
        call("parseZoned", undefined, undefined, source);
        return wrap(type, call(type, undefined, undefined, input, options(opts, names)));
      }
      const result = wrap(type, call(type, undefined, undefined, input));
      validate();
      return result;
    }
    const input = fields(type, value);
    const o = options(opts, names);
    constrainTime(input, o);
    if (type !== "PlainTime" && type !== "Duration" &&
        (input.month === undefined && input.monthCode === undefined))
      throw new TypeError("A month or monthCode is required");
    return wrap(type, call(type, undefined, undefined, input, o));
  }
  function coerce(type, value) {
    return Slots.type(value) === type ? value : from(type, value);
  }
  function plainTime(value) {
    return value === undefined ? undefined : coerce("PlainTime", value);
  }

  function init(target, type, op, data) {
    new Slots(target, type, call(op, undefined, undefined, data, { __proto__: null, overflow: "reject" }));
  }
  function clock(hour = 0, minute = 0, second = 0, millisecond = 0, microsecond = 0, nanosecond = 0) {
    return { __proto__: null, hour: integer(hour), minute: integer(minute), second: integer(second),
             millisecond: integer(millisecond), microsecond: integer(microsecond), nanosecond: integer(nanosecond) };
  }
  class Instant {
    constructor(epochNanoseconds) {
      init(this, "Instant", "Instant", { __proto__: null, epochNanoseconds: nanos(epochNanoseconds) });
    }
    static fromEpochMilliseconds(value) {
      const input = { __proto__: null, epochMilliseconds: integer(value, true) };
      return wrap("Instant", call("epochMilliseconds", undefined, undefined, input));
    }
    static fromEpochNanoseconds(value) { return new Instant(value); }
  }
  class Duration {
    constructor(...args) {
      const data = create(null);
      for (let i = 0; i < durationFields.length; i++) {
        if (args[i] !== undefined) data[durationFields[i]] = integer(args[i], true);
      }
      init(this, "Duration", "Duration", data);
    }
  }
  class PlainDate {
    constructor(year, month, day, cal = "iso8601") {
      init(this, "PlainDate", "newPlainDate", { __proto__: null, year: integer(year), month: integer(month),
           day: integer(day), calendar: calendarId(cal) });
    }
  }
  class PlainTime {
    constructor(hour = 0, minute, second, ms, us, ns) {
      init(this, "PlainTime", "PlainTime", clock(hour, minute, second, ms, us, ns));
    }
  }
  class PlainDateTime {
    constructor(year, month, day, hour = 0, minute, second, ms, us, ns, cal = "iso8601") {
      init(this, "PlainDateTime", "newPlainDateTime", {
        __proto__: null, year: integer(year), month: integer(month), day: integer(day),
        ...clock(hour, minute, second, ms, us, ns), calendar: calendarId(cal)
      });
    }
  }
  class PlainYearMonth {
    constructor(year, month, cal = "iso8601", day = 1) {
      init(this, "PlainYearMonth", "newPlainYearMonth", { __proto__: null, year: integer(year),
           month: integer(month), calendar: calendarId(cal), day: integer(day) });
    }
  }
  class PlainMonthDay {
    constructor(month, day, cal = "iso8601", year = 1972) {
      init(this, "PlainMonthDay", "newPlainMonthDay", { __proto__: null, month: integer(month),
           day: integer(day), calendar: calendarId(cal), year: integer(year) });
    }
  }
  class ZonedDateTime {
    constructor(epochNanoseconds, timeZone, cal = "iso8601") {
      init(this, "ZonedDateTime", "newZonedDateTime", { __proto__: null, epochNanoseconds: nanos(epochNanoseconds),
           timeZone: string(timeZone), calendar: calendarId(cal) });
    }
  }

  const yearMonth = ["calendarId", "era", "eraYear", "year", "month", "monthCode",
                     "daysInMonth", "daysInYear", "monthsInYear", "inLeapYear"];
  const date = [...yearMonth, "day", "dayOfWeek", "dayOfYear", "daysInWeek", "weekOfYear", "yearOfWeek"];
  const epoch = ["epochMilliseconds", "epochNanoseconds"];
  function register(ctor, getters) {
    const type = ctor.name;
    const p = prototypes[type] = ctor.prototype;
    property(Temporal, type, ctor);
    tag(p, "Temporal." + type);
    for (const key of getters) {
      const descriptor = getOwnPropertyDescriptor({
        get [key]() { return call("get", check(type, this), undefined, key); }
      }, key);
      descriptor.enumerable = false;
      defineProperty(p, key, descriptor);
    }
    method(ctor, "from", 1, (_, value, opts) => from(type, value, opts));
    if (type !== "PlainMonthDay") {
      method(ctor, "compare", 2, (_, a, b, opts) => call("compare", coerce(type, a), coerce(type, b),
        empty, type === "Duration" ? options(opts, ["relativeTo"]) : empty));
    }

    function member(name, length, fn) {
      method(p, name, length, (self, a, b) => fn(check(type, self), a, b));
    }
    member("valueOf", 0, () => { throw new TypeError("Temporal objects do not support numeric coercion"); });
    member("toJSON", 0, self => call("toString", self));
    member("toLocaleString", 0, self => call("toString", self));
    member("toString", 0, (self, opts) => call("toString", self, undefined, empty, options(opts, formatOptions[type])));
    if (type !== "Duration") {
      member("equals", 1, (self, other) => call("equals", self, coerce(type, other)));
    }
    if (type !== "Instant") {
      member("with", 1, (self, bag, opts) => {
        const input = fields(type, bag, self);
        const o = type === "Duration" ? empty : options(opts, type === "ZonedDateTime" ? zonedOptions : overflow);
        constrainTime(input, o);
        return wrap(type, call("with", self, undefined, input, o));
      });
    }
    if (type !== "PlainMonthDay") {
      const useOverflow = type !== "Instant" && type !== "Duration" && type !== "PlainTime";
      for (const op of ["add", "subtract"]) {
        member(op, 1, (self, duration, opts) => wrap(type, call(op, self, coerce("Duration", duration),
          empty, useOverflow ? options(opts, overflow) : empty)));
      }
      if (type !== "Duration") {
        for (const op of ["until", "since"]) {
          member(op, 1, (self, other, opts) => wrap("Duration",
            call(op, self, coerce(type, other), empty, options(opts, difference))));
        }
      }
    }
    if (type === "Duration" || type === "Instant" || type === "PlainTime" ||
        type === "PlainDateTime" || type === "ZonedDateTime") {
      member("round", 1, (self, opts) => {
        if (opts === undefined) throw new TypeError("Missing rounding options");
        const o = typeof opts === "string" ? { __proto__: null, smallestUnit: opts }
          : options(opts, type === "Duration" ? durationRounding : rounding);
        if (o.smallestUnit === undefined && o.largestUnit === undefined) throw new RangeError("Missing rounding unit");
        return wrap(type, call("round", self, undefined, empty, o));
      });
    }
    if (type === "PlainDate" || type === "PlainDateTime" || type === "ZonedDateTime") {
      member("withCalendar", 1, (self, cal) => wrap(type, call("withCalendar", self, undefined, calendar(cal))));
    }
    if (type === "PlainDateTime" || type === "ZonedDateTime") {
      member("withPlainTime", 0, (self, time) => wrap(type, call("withPlainTime", self, plainTime(time))));
      member("toPlainDate", 0, self => wrap("PlainDate", call("toPlainDate", self)));
      member("toPlainTime", 0, self => wrap("PlainTime", call("toPlainTime", self)));
    }
    const inZone = z => ({ __proto__: null, timeZone: zone(z) });
    switch (type) {
      case "Duration":
        member("abs", 0, self => wrap(type, call("abs", self)));
        member("negated", 0, self => wrap(type, call("negated", self)));
        member("total", 1, (self, opts) => {
          if (opts === undefined) throw new TypeError("Missing total options");
          const o = typeof opts === "string" ? { __proto__: null, unit: opts } : options(opts, ["relativeTo", "unit"]);
          if (o.unit === undefined) throw new RangeError("Missing total unit");
          return call("total", self, undefined, empty, o);
        });
        break;
      case "Instant":
        member("toZonedDateTimeISO", 1, (self, z) =>
          wrap("ZonedDateTime", call("toZonedDateTimeISO", self, undefined, inZone(z))));
        break;
      case "PlainYearMonth": case "PlainMonthDay":
        member("toPlainDate", 1, (self, bag) => wrap("PlainDate", call("toPlainDate", self, undefined,
          fields("PlainDate", bag, self, type === "PlainYearMonth" ? ["day"] : ["era", "eraYear", "year"]))));
        break;
      case "PlainDate":
        member("toPlainYearMonth", 0, self => wrap("PlainYearMonth", call("toPlainYearMonth", self)));
        member("toPlainMonthDay", 0, self => wrap("PlainMonthDay", call("toPlainMonthDay", self)));
        member("toPlainDateTime", 0, (self, time) =>
          wrap("PlainDateTime", call("toPlainDateTime", self, plainTime(time))));
        member("toZonedDateTime", 1, (self, arg) => {
          const bag = isObject(arg) && Slots.type(arg) !== "ZonedDateTime";
          const z = inZone(bag ? arg.timeZone : arg);
          return wrap("ZonedDateTime", call("toZonedDateTime", self, bag ? plainTime(arg.plainTime) : undefined, z));
        });
        break;
      case "PlainDateTime":
        member("toZonedDateTime", 1, (self, z, opts) =>
          wrap("ZonedDateTime", call("toZonedDateTime", self, undefined, inZone(z), options(opts, ["disambiguation"]))));
        break;
      case "ZonedDateTime":
        member("withTimeZone", 1, (self, z) => wrap(type, call("withTimeZone", self, undefined, inZone(z))));
        member("startOfDay", 0, self => wrap(type, call("startOfDay", self)));
        member("toInstant", 0, self => wrap("Instant", call("toInstant", self)));
        member("toPlainDateTime", 0, self => wrap("PlainDateTime", call("toPlainDateTime", self)));
        member("getTimeZoneTransition", 1, (self, opts) => {
          const o = typeof opts === "string" ? { __proto__: null, direction: opts } : options(opts, ["direction"]);
          if (opts === undefined) throw new TypeError("Missing transition options");
          if (o.direction === undefined) throw new RangeError("Missing transition direction");
          return wrap(type, call("getTimeZoneTransition", self, undefined, empty, o));
        });
        break;
    }
  }

  tag(Temporal, "Temporal");
  register(Instant, epoch);
  register(Duration, [...durationFields, "sign", "blank"]);
  register(PlainDate, date);
  register(PlainTime, timeFields);
  register(PlainDateTime, [...date, ...timeFields]);
  register(PlainYearMonth, yearMonth);
  register(PlainMonthDay, ["calendarId", "monthCode", "day"]);
  register(ZonedDateTime, [...date, ...timeFields, ...epoch, "timeZoneId", "offset", "offsetNanoseconds", "hoursInDay"]);

  const Now = {};
  tag(Now, "Temporal.Now");
  property(Temporal, "Now", Now);
  method(Now, "timeZoneId", 0, () => call("Now.timeZoneId"));
  method(Now, "instant", 0, () => wrap("Instant", call("Now.instant")));
  for (const type of ["PlainDate", "PlainTime", "PlainDateTime", "ZonedDateTime"]) {
    const name = type[0].toLowerCase() + type.slice(1) + "ISO";
    method(Now, name, 0, (_, z) => wrap(type, call("Now." + name, undefined, undefined,
      z === undefined ? empty : { __proto__: null, timeZone: zone(z) })));
  }

  if (install) {
    const original = getOwnPropertyDescriptor(this, "Temporal");
    property(this, "Temporal", Temporal);
    try {
      if (Date.prototype.toTemporalInstant === undefined) {
        const fromMillis = Instant.fromEpochMilliseconds;
        method(Date.prototype, "toTemporalInstant", 0, self => fromMillis(dateTime(self)));
      }
    } catch (error) {
      if (original) defineProperty(this, "Temporal", original);
      else delete this.Temporal;
      throw error;
    }
  }
  return Temporal;
})
