//! Temporal input conversions. Read observable properties once, in spec
//! order, then pass only normalized null-prototype records to temporal_rs.
use crate::{
    Output, Value, create, dispatch, get, invalid,
    napi::{Js, Result},
};
use napi_sys::ValueType as Ty;
use temporal_rs::TemporalError;

pub const DATE: &[&str] = &["day", "era", "eraYear", "month", "monthCode", "year"];
pub const TIME: &[&str] = &[
    "hour",
    "microsecond",
    "millisecond",
    "minute",
    "nanosecond",
    "second",
];
pub const DURATION: &[&str] = &[
    "years",
    "months",
    "weeks",
    "days",
    "hours",
    "minutes",
    "seconds",
    "milliseconds",
    "microseconds",
    "nanoseconds",
];
const CLOCK: &[&str] = &[
    "hour",
    "minute",
    "second",
    "millisecond",
    "microsecond",
    "nanosecond",
];
pub const OVERFLOW: &[&str] = &["overflow"];
pub const ZONED: &[&str] = &["disambiguation", "offset", "overflow"];
pub const DIFFERENCE: &[&str] = &[
    "largestUnit",
    "roundingIncrement",
    "roundingMode",
    "smallestUnit",
];
pub const ROUNDING: &[&str] = &["roundingIncrement", "roundingMode", "smallestUnit"];
pub const DURATION_ROUNDING: &[&str] = &[
    "largestUnit",
    "relativeTo",
    "roundingIncrement",
    "roundingMode",
    "smallestUnit",
];

impl Value {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Inst(_) => "Instant",
            Self::Dur(_) => "Duration",
            Self::Date(_) => "PlainDate",
            Self::Time(_) => "PlainTime",
            Self::DateTime(_) => "PlainDateTime",
            Self::YearMonth(_) => "PlainYearMonth",
            Self::MonthDay(_) => "PlainMonthDay",
            Self::Zoned(_) => "ZonedDateTime",
        }
    }
}
impl Output {
    pub fn value(self) -> Result<Value> {
        match self {
            Self::Object(v) => Ok(v),
            _ => Err(invalid().into()),
        }
    }
}
pub fn format_names(kind: &str) -> &'static [&'static str] {
    match kind {
        "PlainDate" | "PlainYearMonth" | "PlainMonthDay" => &["calendarName"],
        "PlainDateTime" => &[
            "calendarName",
            "fractionalSecondDigits",
            "roundingMode",
            "smallestUnit",
        ],
        "Instant" => &[
            "fractionalSecondDigits",
            "roundingMode",
            "smallestUnit",
            "timeZone",
        ],
        "ZonedDateTime" => &[
            "calendarName",
            "fractionalSecondDigits",
            "offset",
            "roundingMode",
            "smallestUnit",
            "timeZoneName",
        ],
        _ => &["fractionalSecondDigits", "roundingMode", "smallestUnit"],
    }
}
fn field_names(kind: &str) -> &'static [&'static str] {
    match kind {
        "Duration" => &[
            "days",
            "hours",
            "microseconds",
            "milliseconds",
            "minutes",
            "months",
            "nanoseconds",
            "seconds",
            "weeks",
            "years",
        ],
        "PlainYearMonth" => &["era", "eraYear", "month", "monthCode", "year"],
        "PlainDateTime" => &[
            "day",
            "era",
            "eraYear",
            "hour",
            "microsecond",
            "millisecond",
            "minute",
            "month",
            "monthCode",
            "nanosecond",
            "second",
            "year",
        ],
        "ZonedDateTime" => &[
            "day",
            "era",
            "eraYear",
            "hour",
            "microsecond",
            "millisecond",
            "minute",
            "month",
            "monthCode",
            "nanosecond",
            "offset",
            "second",
            "timeZone",
            "year",
        ],
        "PlainTime" => TIME,
        _ => DATE,
    }
}
fn range() -> TemporalError {
    TemporalError::range().with_message("Invalid Temporal field or option")
}
impl Js {
    fn require_string(self) -> Result<Js> {
        if self.ty()? != Ty::napi_string {
            return Err(invalid().into());
        }
        Ok(self)
    }
    pub fn integer(self, exact: bool) -> Result<f64> {
        let n = self.to_number()?;
        if !n.is_finite() || (exact && n.fract() != 0.) {
            return Err(range().into());
        }
        Ok(n.trunc())
    }
    // ToBigInt must reject a Number even after unboxing. Month codes and
    // offsets also require the primitive itself to be a string.
    fn to_primitive(self, value: Js, hint: &str) -> Result<Js> {
        if !value.object()? {
            return Ok(value);
        }
        let exotic = value.symbol(self.get("toPrimitive")?)?;
        if !matches!(exotic.ty()?, Ty::napi_null | Ty::napi_undefined) {
            if exotic.ty()? != Ty::napi_function {
                return Err(invalid().into());
            }
            let v = exotic.call(value, &[self.utf8(hint)?])?;
            if !v.object()? {
                return Ok(v);
            }
        } else {
            for name in if hint == "string" {
                ["toString", "valueOf"]
            } else {
                ["valueOf", "toString"]
            } {
                let f = value.get(name)?;
                if f.ty()? == Ty::napi_function {
                    let v = f.call(value, &[])?;
                    if !v.object()? {
                        return Ok(v);
                    }
                }
            }
        }
        Err(invalid().into())
    }
    fn bigint(self, v: Js) -> Result<Js> {
        let v = self.to_primitive(v, "number")?;
        if v.ty()? == Ty::napi_number {
            return Err(invalid().into());
        }
        self.get("BigInt")?.call(self.undefined()?, &[v])
    }
    pub fn zone_name(self, v: Js) -> Result<Js> {
        if let Some(value @ Value::Zoned(_)) = self.slot(v)? {
            self.primitive(get(&value, "timeZoneId")?)
        } else {
            v.require_string()
        }
    }
    pub fn calendar_name(self, v: Js) -> Result<Js> {
        match self.slot(v)? {
            None | Some(Value::Inst(_) | Value::Dur(_) | Value::Time(_)) => v.require_string(),
            Some(value) => self.primitive(get(&value, "calendarId")?),
        }
    }
    fn parse_field(self, op: &str, input: Js) -> Result<Js> {
        self.primitive(dispatch(op, None, None, input, self.get("empty")?, None)?)
    }
    pub fn fields(
        self,
        kind: &str,
        bag: Js,
        receiver: Option<&Value>,
        selected: Option<&[&str]>,
    ) -> Result<Js> {
        if !bag.object()? {
            return Err(invalid().into());
        }
        let out = self.record()?;
        let mut calendar = String::from("iso8601");
        if kind != "Duration" {
            if let Some(r) = receiver {
                if selected.is_none()
                    && (self.slot(bag)?.is_some()
                        || !bag.get("calendar")?.is_undefined()?
                        || !bag.get("timeZone")?.is_undefined()?)
                {
                    return Err(invalid().into());
                }
                if kind != "PlainTime" {
                    calendar = self.primitive(get(r, "calendarId")?)?.string()?;
                }
            } else if kind != "PlainTime" {
                let cal = bag.get("calendar")?;
                if !cal.is_undefined()? {
                    let id = self.parse_field("calendar", self.calendar_name(cal)?)?;
                    calendar = id.string()?;
                    out.set("calendar", id)?;
                }
            }
        }
        let mut any = false;
        for &name in selected.unwrap_or_else(|| field_names(kind)) {
            if name == "timeZone" && receiver.is_some() {
                continue;
            }
            if matches!(name, "era" | "eraYear")
                && matches!(calendar.as_str(), "iso8601" | "chinese" | "dangi")
            {
                continue;
            }
            let v = bag.get(name)?;
            if v.is_undefined()? {
                continue;
            }
            any = true;
            let field = match name {
                "timeZone" => self.zone_name(v)?,
                "monthCode" | "offset" => {
                    let s = self.to_primitive(v, "string")?.require_string()?;
                    self.parse_field(name, s)?;
                    s
                }
                "era" => v.to_string_value()?,
                _ => {
                    let mut n = v.integer(kind == "Duration")?;
                    if matches!(name, "day" | "month") {
                        if n <= 0. {
                            return Err(range().into());
                        }
                        n = n.min(255.);
                    }
                    if name == "year" && kind == "PlainMonthDay" && calendar == "iso8601" {
                        n %= 400.;
                    }
                    self.num(n)?
                }
            };
            out.set(name, field)?;
        }
        if !any {
            return Err(invalid().into());
        }
        Ok(out)
    }

    pub fn constrain_time(self, opts: Js) -> Result<()> {
        if opts.text(c"overflow")?.as_deref() == Some("reject") {
            return Ok(());
        }
        for &name in TIME {
            let v = self.get(name)?;
            if v.is_undefined()? {
                continue;
            }
            let limit = match name {
                "hour" => 23.,
                "minute" | "second" => 59.,
                _ => 999.,
            };
            self.set(name, self.num(v.number()?.clamp(0., limit))?)?;
        }
        Ok(())
    }
    pub fn options(self, source: Js, names: &[&str]) -> Result<(Js, Option<Value>)> {
        if source.is_undefined()? {
            return Ok((self.get("empty")?, None));
        }
        if !source.object()? {
            return Err(invalid().into());
        }
        let opts = self.record()?;
        let mut relative = None;
        for &name in names {
            let v = source.get(name)?;
            if v.is_undefined()? {
                continue;
            }
            let field = match name {
                "timeZone" => self.zone_name(v)?,
                "roundingIncrement" => self.num(v.to_number()?)?,
                "relativeTo" => {
                    relative = Some(self.relative(v)?);
                    continue;
                }
                "fractionalSecondDigits" => {
                    if v.ty()? != Ty::napi_number {
                        if v.to_string_value()?.string()? == "auto" {
                            continue;
                        }
                        return Err(range().into());
                    }
                    let n = v.number()?;
                    if !(0.0..10.).contains(&n) {
                        return Err(range().into());
                    }
                    self.num(n.trunc())?
                }
                _ => v.to_string_value()?,
            };
            opts.set(name, field)?;
        }
        Ok((opts, relative))
    }
    fn relative(self, v: Js) -> Result<Value> {
        let empty = self.get("empty")?;
        if v.ty()? == Ty::napi_string {
            return dispatch("relativeTo", None, None, v, empty, None)?.value();
        }
        match self.slot(v)? {
            Some(val @ (Value::Date(_) | Value::Zoned(_))) => Ok(val),
            Some(Value::DateTime(dt)) => Ok(Value::Date(dt.to_plain_date())),
            _ => {
                let input = self.fields("ZonedDateTime", v, None, None)?;
                input.constrain_time(empty)?;
                create(
                    if input.get("timeZone")?.is_undefined()? {
                        "PlainDate"
                    } else {
                        "ZonedDateTime"
                    },
                    input,
                    empty,
                )
            }
        }
    }

    pub fn convert(self, kind: &str, value: Js, options: Js) -> Result<Value> {
        let empty = self.get("empty")?;
        let names = if kind == "ZonedDateTime" {
            ZONED
        } else {
            OVERFLOW
        };
        let has_options = !matches!(kind, "Duration" | "Instant") && !options.is_undefined()?;
        let opts = || {
            if has_options {
                Ok(self.options(options, names)?.0)
            } else {
                Ok::<_, crate::napi::Error>(empty)
            }
        };
        let validate = || -> Result<()> {
            if has_options {
                dispatch("validate", None, None, empty, opts()?, None)?;
            }
            Ok(())
        };
        if let Some(source) = self.slot(value)? {
            let op = match (source.kind(), kind) {
                (s, k) if s == k => {
                    validate()?;
                    return Ok(source);
                }
                ("ZonedDateTime", "Instant") => Some("toInstant"),
                ("ZonedDateTime" | "PlainDateTime", "PlainDate") => Some("toPlainDate"),
                ("ZonedDateTime" | "PlainDateTime", "PlainTime") => Some("toPlainTime"),
                ("ZonedDateTime" | "PlainDate", "PlainDateTime") => Some("toPlainDateTime"),
                _ => None,
            };
            if let Some(op) = op {
                validate()?;
                return dispatch(op, Some(&source), None, empty, empty, None)?.value();
            }
        }
        if value.ty()? == Ty::napi_string || kind == "Instant" {
            let source = if kind == "Instant" && value.object()? {
                value.to_string_value()?
            } else {
                value.require_string()?
            };
            let input = self.record()?;
            input.set("source", source)?;
            if kind == "ZonedDateTime" && has_options {
                self.parse_field("parseZoned", source)?;
                return create(kind, input, opts()?);
            }
            let result = create(kind, input, empty)?;
            validate()?;
            return Ok(result);
        }
        let input = self.fields(kind, value, None, None)?;
        let opts = opts()?;
        input.constrain_time(opts)?;
        if !matches!(kind, "Duration" | "PlainTime")
            && input.get("month")?.is_undefined()?
            && input.get("monthCode")?.is_undefined()?
        {
            return Err(invalid().into());
        }
        create(kind, input, opts)
    }
    pub fn positional(self, kind: &str, args: &[Js; 10]) -> Result<Value> {
        let data = self.record()?;
        let reject = self.record()?;
        reject.set("overflow", self.utf8("reject")?)?;
        let set = |name: &str, v: Js, default: Option<f64>| -> Result<()> {
            let n = if let Some(n) = default
                && v.is_undefined()?
            {
                n
            } else {
                v.integer(kind == "Duration")?
            };
            data.set(name, self.num(n)?)
        };
        let calendar = |cal: Js| -> Result<()> {
            if !cal.is_undefined()? {
                data.set(
                    "calendar",
                    self.parse_field("calendarIdentifier", cal.require_string()?)?,
                )?;
            }
            Ok(())
        };
        let clock = |i: usize| -> Result<()> {
            for (key, &v) in CLOCK.iter().zip(&args[i..]) {
                set(key, v, Some(0.))?;
            }
            Ok(())
        };
        let op = match kind {
            "Instant" => {
                data.set("epochNanoseconds", self.bigint(args[0])?)?;
                kind
            }
            "Duration" => {
                for (key, &v) in DURATION.iter().zip(args) {
                    set(key, v, Some(0.))?;
                }
                kind
            }
            "PlainTime" => {
                clock(0)?;
                kind
            }
            "PlainDate" | "PlainDateTime" => {
                set("year", args[0], None)?;
                set("month", args[1], None)?;
                set("day", args[2], None)?;
                if kind == "PlainDateTime" {
                    clock(3)?;
                    calendar(args[9])?;
                    "newPlainDateTime"
                } else {
                    calendar(args[3])?;
                    "newPlainDate"
                }
            }
            "PlainYearMonth" => {
                set("year", args[0], None)?;
                set("month", args[1], None)?;
                calendar(args[2])?;
                set("day", args[3], Some(1.))?;
                "newPlainYearMonth"
            }
            "PlainMonthDay" => {
                set("month", args[0], None)?;
                set("day", args[1], None)?;
                calendar(args[2])?;
                set("year", args[3], Some(1972.))?;
                "newPlainMonthDay"
            }
            "ZonedDateTime" => {
                data.set("epochNanoseconds", self.bigint(args[0])?)?;
                data.set("timeZone", args[1].require_string()?)?;
                calendar(args[2])?;
                "newZonedDateTime"
            }
            _ => return Err(invalid().into()),
        };
        create(op, data, reject)
    }
}
