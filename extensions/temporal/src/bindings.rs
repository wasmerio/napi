//! Realm-local native Temporal classes. The engine traces each function's
//! private capture, so a borrowed method keeps its own prototypes alive
//! without a persistent N-API reference keeping the realm alive forever.
use crate::{
    Output, Value,
    convert::*,
    dispatch, get, invalid,
    napi::{Js, Result},
};
use napi_sys::{PropertyAttributes, ValueType as Ty};
use std::sync::LazyLock;
use temporal_rs::{Instant, TemporalError};

#[derive(Clone, Copy, PartialEq)]
enum Role {
    Constructor,
    Static,
    Getter,
    Method,
    Namespace,
    Date,
}
use Role::*;
pub struct Binding {
    kind: &'static str,
    name: &'static str,
    pub arity: i32,
    role: Role,
}
impl Binding {
    pub fn is_constructor(&self) -> bool {
        self.role == Constructor
    }
    pub fn function_name(&self) -> String {
        if self.role == Getter {
            format!("get {}", self.name)
        } else {
            self.name.into()
        }
    }
}

static INITIALIZE: Binding = Binding {
    kind: "Temporal",
    name: "Temporal",
    arity: 1,
    role: Namespace,
};
static TO_INSTANT: Binding = Binding {
    kind: "Date",
    name: "toTemporalInstant",
    arity: 0,
    role: Date,
};

const TYPES: &[(&str, i32)] = &[
    ("Instant", 1),
    ("Duration", 0),
    ("PlainDate", 3),
    ("PlainTime", 0),
    ("PlainDateTime", 3),
    ("PlainYearMonth", 2),
    ("PlainMonthDay", 2),
    ("ZonedDateTime", 2),
];
// The table holds no engine handles and is immutable once published.
static BINDINGS: LazyLock<Vec<Binding>> = LazyLock::new(|| {
    let mut all = Vec::new();
    for &(kind, arity) in TYPES {
        let mut add = |role, name, arity| {
            all.push(Binding {
                kind,
                name,
                arity,
                role,
            })
        };
        add(Constructor, kind, arity);
        add(Static, "from", 1);
        if kind != "PlainMonthDay" {
            add(Static, "compare", 2);
        }
        if kind == "Instant" {
            add(Static, "fromEpochMilliseconds", 1);
            add(Static, "fromEpochNanoseconds", 1);
        }
        let mut getters = |names: &'static [&'static str]| {
            for name in names {
                add(Getter, name, 0);
            }
        };
        if matches!(kind, "Instant" | "ZonedDateTime") {
            getters(&["epochMilliseconds", "epochNanoseconds"]);
        }
        if kind == "Duration" {
            getters(DURATION);
            getters(&["sign", "blank"]);
        }
        if matches!(
            kind,
            "PlainDate" | "PlainDateTime" | "PlainYearMonth" | "ZonedDateTime"
        ) {
            getters(&[
                "calendarId",
                "era",
                "eraYear",
                "year",
                "month",
                "monthCode",
                "daysInMonth",
                "daysInYear",
                "monthsInYear",
                "inLeapYear",
            ]);
            if kind != "PlainYearMonth" {
                getters(&[
                    "day",
                    "dayOfWeek",
                    "dayOfYear",
                    "daysInWeek",
                    "weekOfYear",
                    "yearOfWeek",
                ]);
            }
        }
        if matches!(kind, "PlainDateTime" | "PlainTime" | "ZonedDateTime") {
            getters(TIME);
        }
        if kind == "PlainMonthDay" {
            getters(&["calendarId", "monthCode", "day"]);
        }
        if kind == "ZonedDateTime" {
            getters(&["timeZoneId", "offset", "offsetNanoseconds", "hoursInDay"]);
        }
        for name in ["valueOf", "toString", "toLocaleString", "toJSON"] {
            add(Method, name, 0);
        }
        if kind != "Duration" {
            add(Method, "equals", 1);
        }
        if kind != "Instant" {
            add(Method, "with", 1);
        }
        if kind != "PlainMonthDay" {
            for name in ["add", "subtract"] {
                add(Method, name, 1);
            }
            if kind != "Duration" {
                for name in ["until", "since"] {
                    add(Method, name, 1);
                }
            }
        }
        if matches!(
            kind,
            "Instant" | "Duration" | "PlainTime" | "PlainDateTime" | "ZonedDateTime"
        ) {
            add(Method, "round", 1);
        }
        if matches!(kind, "PlainDate" | "PlainDateTime" | "ZonedDateTime") {
            add(Method, "withCalendar", 1);
        }
        if matches!(kind, "PlainDateTime" | "ZonedDateTime") {
            for name in ["withPlainTime", "toPlainDate", "toPlainTime"] {
                add(Method, name, 0);
            }
        }
        match kind {
            "Instant" => add(Method, "toZonedDateTimeISO", 1),
            "Duration" => {
                add(Method, "abs", 0);
                add(Method, "negated", 0);
                add(Method, "total", 1);
            }
            "PlainYearMonth" | "PlainMonthDay" => add(Method, "toPlainDate", 1),
            "PlainDate" => {
                for name in ["toPlainYearMonth", "toPlainMonthDay", "toPlainDateTime"] {
                    add(Method, name, 0);
                }
                add(Method, "toZonedDateTime", 1);
            }
            "PlainDateTime" => add(Method, "toZonedDateTime", 1),
            "ZonedDateTime" => {
                for name in ["withTimeZone", "getTimeZoneTransition"] {
                    add(Method, name, 1);
                }
                for name in ["startOfDay", "toInstant", "toPlainDateTime"] {
                    add(Method, name, 0);
                }
            }
            _ => {}
        }
    }
    for name in [
        "instant",
        "timeZoneId",
        "plainDateISO",
        "plainTimeISO",
        "plainDateTimeISO",
        "zonedDateTimeISO",
    ] {
        all.push(Binding {
            kind: "Now",
            name,
            role: Static,
            arity: 0,
        });
    }
    all
});

pub fn create(global: Js, install: bool) -> Result<Js> {
    if install && (global.is_lazy("Temporal")? || !global.get("Temporal")?.is_undefined()?) {
        return global.undefined();
    }
    // Capture intrinsics before page code can replace them. Leave class
    // creation until the first read, including descriptor reads.
    let state = global.record()?;
    let object = global.get("Object")?;
    let symbol = global.get("Symbol")?;
    let weak_map = global.get("WeakMap")?;
    let proto = weak_map.get("prototype")?;
    state.set("empty", global.record()?)?;
    state.set("slots", weak_map.construct()?)?;
    for key in ["get", "set"] {
        state.set(key, proto.get(key)?)?;
    }
    state.set("toPrimitive", symbol.get("toPrimitive")?)?;
    state.set("tag", symbol.get("toStringTag")?)?;
    state.set("BigInt", global.get("BigInt")?)?;
    state.set("define", object.get("defineProperty")?)?;
    if !install {
        return state.namespace();
    }
    let date = global.get("Date")?.get("prototype")?;
    state.set("getTime", date.get("getTime")?)?;
    let add_date =
        !date.is_lazy("toTemporalInstant")? && date.get("toTemporalInstant")?.is_undefined()?;
    let original = object
        .get("getOwnPropertyDescriptor")?
        .call(object, &[global, global.utf8("Temporal")?])?;
    let init = state.function(&INITIALIZE)?;
    global.lazy("Temporal", init)?;
    if add_date && let Err(error) = date.lazy("toTemporalInstant", init) {
        global.restore("Temporal", original, state.get("define")?)?;
        return Err(error);
    }
    global.undefined()
}

impl Js {
    fn tag(self, object: Js, name: &str) -> Result<()> {
        object.define(
            self.get("tag")?,
            self.utf8(name)?,
            PropertyAttributes::configurable,
        )
    }
    fn namespace(self) -> Result<Js> {
        let saved = self.get("namespace")?;
        if !saved.is_undefined()? {
            return Ok(saved);
        }
        let ns = self.plain()?;
        self.tag(ns, "Temporal")?;
        let now = self.plain()?;
        self.tag(now, "Temporal.Now")?;
        ns.property("Now", now)?;
        let define = self.get("define")?;
        for entry in BINDINGS.iter() {
            let func = self.function(entry)?;
            let kind = entry.kind;
            let name = entry.name;
            match entry.role {
                Constructor => {
                    let proto = func.get("prototype")?;
                    func.define(self.utf8("prototype")?, proto, 0)?;
                    self.tag(proto, &format!("Temporal.{kind}"))?;
                    self.set(kind, proto)?;
                    ns.property(kind, func)?;
                }
                Static => ns.get(kind)?.property(name, func)?,
                Method => self.get(kind)?.property(name, func)?,
                Getter => {
                    let desc = self.record()?;
                    desc.set("get", func)?;
                    desc.set("configurable", self.boolean(true)?)?;
                    define.call(
                        self.undefined()?,
                        &[self.get(kind)?, self.utf8(name)?, desc],
                    )?;
                }
                _ => unreachable!(),
            }
        }
        self.set("namespace", ns)?;
        Ok(ns)
    }
    fn wrap(self, output: Output) -> Result<Js> {
        if let Output::Object(v) = output {
            let object = self.with_proto(self.get(v.kind())?)?;
            self.store(object, v)?;
            Ok(object)
        } else {
            self.primitive(output)
        }
    }
    fn zone_arg(self, arg: Js) -> Result<Js> {
        let record = self.record()?;
        record.set("timeZone", self.zone_name(arg)?)?;
        Ok(record)
    }
    fn milliseconds(self, arg: Js) -> Result<Js> {
        self.wrap(Output::Object(Value::Inst(
            Instant::from_epoch_milliseconds(arg.integer(true)? as i64)?,
        )))
    }
}

impl Binding {
    pub fn invoke(&self, state: Js, this: Js, args: [Js; 10]) -> Result<Js> {
        let [a, b, c, ..] = args;
        let kind = self.kind;
        let op = self.name;
        let empty = state.get("empty")?;
        let undefined = state.undefined()?;
        match self.role {
            Namespace => {
                return if a.string()? == "Temporal" {
                    state.namespace()
                } else {
                    state.function(&TO_INSTANT)
                };
            }
            Date => {
                let millis = state.get("getTime")?.call(this, &[])?;
                state.namespace()?;
                return state.milliseconds(millis);
            }
            Constructor => {
                state.store(this, state.positional(kind, &args)?)?;
                return Ok(this);
            }
            Static if kind == "Now" => {
                let input = if a.is_undefined()? || matches!(op, "instant" | "timeZoneId") {
                    empty
                } else {
                    state.zone_arg(a)?
                };
                return state.wrap(crate::now(op, input)?);
            }
            Static => {
                return match op {
                    "from" => state.wrap(Output::Object(state.convert(kind, a, b)?)),
                    "fromEpochMilliseconds" => state.milliseconds(a),
                    "fromEpochNanoseconds" => {
                        state.wrap(Output::Object(state.positional("Instant", &args)?))
                    }
                    "compare" => {
                        let left = state.convert(kind, a, undefined)?;
                        let right = state.convert(kind, b, undefined)?;
                        let relative = if kind == "Duration" {
                            state.options(c, &["relativeTo"])?.1
                        } else {
                            None
                        };
                        state.wrap(dispatch(
                            "compare",
                            Some(&left),
                            Some(&right),
                            empty,
                            empty,
                            relative.as_ref(),
                        )?)
                    }
                    _ => Err(invalid().into()),
                };
            }
            Method | Getter => {}
        }
        let receiver = state
            .slot(this)?
            .filter(|v| v.kind() == kind)
            .ok_or_else(invalid)?;
        if self.role == Getter {
            return state.primitive(get(&receiver, op)?);
        }
        let mut input = empty;
        let mut opts = empty;
        let mut operand = None;
        let mut relative = None;
        let plain_time = |arg: Js| -> Result<Option<Value>> {
            if arg.is_undefined()? {
                Ok(None)
            } else {
                Ok(Some(state.convert("PlainTime", arg, undefined)?))
            }
        };
        match op {
            "valueOf" => return Err(invalid().into()),
            "toJSON" | "toLocaleString" => return state.wrap(crate::format(&receiver, empty)?),
            "toString" => opts = state.options(a, format_names(kind))?.0,
            "equals" | "until" | "since" => {
                operand = Some(state.convert(kind, a, undefined)?);
                if op != "equals" {
                    opts = state.options(b, DIFFERENCE)?.0;
                }
            }
            "with" => {
                input = state.fields(kind, a, Some(&receiver), None)?;
                if kind != "Duration" {
                    opts = state
                        .options(
                            b,
                            if kind == "ZonedDateTime" {
                                ZONED
                            } else {
                                OVERFLOW
                            },
                        )?
                        .0;
                }
                input.constrain_time(opts)?;
            }
            "add" | "subtract" => {
                operand = Some(state.convert("Duration", a, undefined)?);
                if !matches!(kind, "Instant" | "Duration" | "PlainTime") {
                    opts = state.options(b, OVERFLOW)?.0;
                }
            }
            "total" | "round" | "getTimeZoneTransition" => {
                if a.is_undefined()? {
                    return Err(invalid().into());
                }
                let (key, names): (&str, &[&str]) = match op {
                    "total" => ("unit", &["relativeTo", "unit"]),
                    "getTimeZoneTransition" => ("direction", &["direction"]),
                    _ => (
                        "smallestUnit",
                        if kind == "Duration" {
                            DURATION_ROUNDING
                        } else {
                            ROUNDING
                        },
                    ),
                };
                if a.ty()? == Ty::napi_string {
                    opts = state.record()?;
                    opts.set(key, a)?;
                } else {
                    (opts, relative) = state.options(a, names)?;
                }
                if opts.get(key)?.is_undefined()?
                    && (op != "round" || opts.get("largestUnit")?.is_undefined()?)
                {
                    return Err(TemporalError::range().into());
                }
            }
            "withCalendar" => input = state.calendar_name(a)?,
            "withPlainTime" => operand = plain_time(a)?,
            "toPlainDate" if matches!(kind, "PlainYearMonth" | "PlainMonthDay") => {
                let fields: &[&str] = if kind == "PlainYearMonth" {
                    &["day"]
                } else {
                    &["era", "eraYear", "year"]
                };
                input = state.fields("PlainDate", a, Some(&receiver), Some(fields))?;
            }
            "toPlainDateTime" if kind == "PlainDate" => operand = plain_time(a)?,
            "toZonedDateTime" if kind == "PlainDate" => {
                let bag = a.object()? && !matches!(state.slot(a)?, Some(Value::Zoned(_)));
                input = state.zone_arg(if bag { a.get("timeZone")? } else { a })?;
                if bag {
                    operand = plain_time(a.get("plainTime")?)?;
                }
            }
            "toZonedDateTime" => {
                input = state.zone_arg(a)?;
                opts = state.options(b, &["disambiguation"])?.0;
            }
            "toZonedDateTimeISO" | "withTimeZone" => input = state.zone_arg(a)?,
            _ => {}
        }
        state.wrap(dispatch(
            op,
            Some(&receiver),
            operand.as_ref(),
            input,
            opts,
            relative.as_ref(),
        )?)
    }
}
