//! Engine-independent Temporal bindings. See include/napi_temporal.h.
mod fields;
mod napi;
mod parse;

use napi::{Js, Result};
pub use napi::{napi_temporal_create, napi_temporal_install};
use temporal_rs::{
    Calendar, Duration, Instant, MonthCode, PlainDate, PlainDateTime, PlainMonthDay, PlainTime,
    PlainYearMonth, Temporal, TemporalError, TimeZone, UtcOffset, ZonedDateTime,
    options::{OffsetDisambiguation, Overflow, RelativeTo, Unit},
    parsed_intermediates::ParsedZonedDateTime,
    partial::{PartialDate, PartialDateTime, PartialYearMonth, PartialZonedDateTime},
};

#[derive(Clone)]
enum Value {
    Inst(Instant),
    Dur(Duration),
    Date(PlainDate),
    Time(PlainTime),
    DateTime(PlainDateTime),
    YearMonth(PlainYearMonth),
    MonthDay(PlainMonthDay),
    Zoned(ZonedDateTime),
}

enum Output {
    Undefined,
    Null,
    Boolean(bool),
    Number(f64),
    Nanos(i128),
    String(std::string::String),
    Object(Value),
}
use Output::*;
use Value::*;

fn invalid() -> TemporalError {
    TemporalError::r#type().with_message("Invalid Temporal argument")
}

fn create(op: &str, input: Js, options: Js) -> Result<Value> {
    let overflow = options.parse(c"overflow")?;
    let disambiguation = options.parse(c"disambiguation")?;
    let offset = options.parse(c"offset")?;
    if let Some(source) = input.text(c"source")? {
        parse::check_annotation(&source)?;
        let s = source.as_bytes();
        return Ok(match op {
            "Instant" => Inst(Instant::from_utf8(s)?),
            "Duration" => Dur(parse::duration(&source)?),
            "PlainDate" => Date(PlainDate::from_utf8(s)?),
            "PlainTime" => Time(parse::time(&source)?),
            "PlainDateTime" => DateTime(PlainDateTime::from_utf8(s)?),
            "PlainYearMonth" => YearMonth(PlainYearMonth::from_utf8(s)?),
            "PlainMonthDay" => MonthDay(PlainMonthDay::from_utf8(s)?),
            "ZonedDateTime" => Zoned(ZonedDateTime::from_utf8(
                s,
                disambiguation.unwrap_or_default(),
                offset.unwrap_or(OffsetDisambiguation::Reject),
            )?),
            _ => return Err(invalid().into()),
        });
    }

    // Positional constructors use ISO fields even for non-ISO calendars.
    // from(object) interprets fields in the supplied calendar instead.
    let calendar = input.calendar()?;
    Ok(match op {
        "epochMilliseconds" => Inst(Instant::from_epoch_milliseconds(
            input
                .field(c"epochMilliseconds")?
                .ok_or_else(invalid)?
                .number()? as i64,
        )?),
        "Instant" => Inst(Instant::try_new(
            input
                .field(c"epochNanoseconds")?
                .ok_or_else(invalid)?
                .nanos()?,
        )?),
        "Duration" => Dur(input.duration(&Duration::default())?),
        "PlainTime" => Time(PlainTime::from_partial(input.time()?, overflow)?),
        "newPlainDate" | "newPlainDateTime" | "newPlainYearMonth" | "newPlainMonthDay" => {
            let f = input.date()?;
            let year = f.year.ok_or_else(invalid)?;
            let month = f.month.ok_or_else(invalid)?;
            let day = f.day.ok_or_else(invalid)?;
            match op {
                "newPlainYearMonth" => {
                    YearMonth(PlainYearMonth::try_new(year, month, Some(day), calendar)?)
                }
                "newPlainMonthDay" => MonthDay(PlainMonthDay::new_with_overflow(
                    month,
                    day,
                    calendar,
                    Overflow::Reject,
                    Some(year),
                )?),
                "newPlainDate" => Date(PlainDate::try_new(year, month, day, calendar)?),
                _ => DateTime(PlainDateTime::from_date_and_time(
                    PlainDate::try_new(year, month, day, calendar)?,
                    PlainTime::from_partial(input.time()?, Some(Overflow::Reject))?,
                )?),
            }
        }
        "newZonedDateTime" => Zoned(ZonedDateTime::try_new(
            input
                .field(c"epochNanoseconds")?
                .ok_or_else(invalid)?
                .nanos()?,
            TimeZone::try_from_identifier_str(&input.text(c"timeZone")?.ok_or_else(invalid)?)?,
            calendar,
        )?),
        "PlainDate" | "PlainMonthDay" => {
            let partial = PartialDate {
                calendar_fields: input.date()?,
                calendar,
            };
            if op == "PlainDate" {
                Date(PlainDate::from_partial(partial, overflow)?)
            } else {
                MonthDay(PlainMonthDay::from_partial(partial, overflow)?)
            }
        }
        "PlainDateTime" => DateTime(PlainDateTime::from_partial(
            PartialDateTime {
                fields: input.date_time()?,
                calendar,
            },
            overflow,
        )?),
        "PlainYearMonth" => YearMonth(PlainYearMonth::from_partial(
            PartialYearMonth {
                calendar_fields: input.date()?.into(),
                calendar,
            },
            overflow,
        )?),
        "ZonedDateTime" => Zoned(ZonedDateTime::from_partial(
            PartialZonedDateTime {
                fields: input.zoned()?,
                timezone: Some(input.zone()?.ok_or_else(invalid)?),
                calendar,
            },
            overflow,
            disambiguation,
            offset,
        )?),
        _ => return Err(invalid().into()),
    })
}

fn now(op: &str, input: Js) -> Result<Output> {
    let now = Temporal::local_now();
    if op == "instant" {
        return Ok(Object(Inst(now.instant()?)));
    }
    let zone = input.zone()?.unwrap_or_else(|| {
        Temporal::local_now()
            .time_zone()
            .unwrap_or_else(|_| TimeZone::utc())
    });
    Ok(match op {
        "timeZoneId" => String(zone.identifier()?),
        "zonedDateTimeISO" => Object(Zoned(now.zoned_date_time_iso(Some(zone))?)),
        "plainDateTimeISO" => Object(DateTime(now.plain_date_time_iso(Some(zone))?)),
        "plainDateISO" => Object(Date(now.plain_date_iso(Some(zone))?)),
        "plainTimeISO" => Object(Time(now.plain_time_iso(Some(zone))?)),
        _ => return Err(invalid().into()),
    })
}

fn format(value: &Value, opts: Js) -> Result<Output> {
    let calendar = opts.parse(c"calendarName")?.unwrap_or_default();
    Ok(String(match value {
        Inst(v) => v.to_ixdtf_string(opts.zone()?, opts.format()?)?,
        Dur(v) => v.as_temporal_string(opts.format()?)?,
        Date(v) => v.to_ixdtf_string(calendar),
        Time(v) => v.to_ixdtf_string(opts.format()?)?,
        DateTime(v) => v.to_ixdtf_string(opts.format()?, calendar)?,
        YearMonth(v) => v.to_ixdtf_string(calendar),
        MonthDay(v) => v.to_ixdtf_string(calendar),
        Zoned(v) => v.to_ixdtf_string(
            opts.parse(c"offset")?.unwrap_or_default(),
            opts.parse(c"timeZoneName")?.unwrap_or_default(),
            calendar,
            opts.format()?,
        )?,
    }))
}

fn get(value: &Value, key: &str) -> Result<Output> {
    // Delegate shared calendar and time getters to the corresponding plain
    // type. A zoned value's plain components include its actual UTC offset.
    let date = |d: &PlainDate| -> Result<Output> {
        Ok(match key {
            "day" => Number(d.day().into()),
            "dayOfWeek" => Number(d.day_of_week().into()),
            "dayOfYear" => Number(d.day_of_year().into()),
            "daysInWeek" => Number(d.days_in_week().into()),
            "weekOfYear" => d.week_of_year().map_or(Undefined, |n| Number(n.into())),
            "yearOfWeek" => d.year_of_week().map_or(Undefined, |n| Number(n.into())),
            _ => calendar_getters!(d, key),
        })
    };
    let time = |t: &PlainTime| -> Result<Output> {
        Ok(Number(match key {
            "hour" => t.hour().into(),
            "minute" => t.minute().into(),
            "second" => t.second().into(),
            "millisecond" => t.millisecond().into(),
            "microsecond" => t.microsecond().into(),
            "nanosecond" => t.nanosecond().into(),
            _ => return Err(invalid().into()),
        }))
    };
    let time_field = matches!(
        key,
        "hour" | "minute" | "second" | "millisecond" | "microsecond" | "nanosecond"
    );
    Ok(match value {
        Inst(v) => match key {
            "epochMilliseconds" => Number(v.epoch_milliseconds() as f64),
            "epochNanoseconds" => Nanos(v.as_i128()),
            _ => return Err(invalid().into()),
        },
        Dur(v) => match key {
            "years" => Number(v.years() as f64),
            "months" => Number(v.months() as f64),
            "weeks" => Number(v.weeks() as f64),
            "days" => Number(v.days() as f64),
            "hours" => Number(v.hours() as f64),
            "minutes" => Number(v.minutes() as f64),
            "seconds" => Number(v.seconds() as f64),
            "milliseconds" => Number(v.milliseconds() as f64),
            "microseconds" => Number(v.microseconds() as f64),
            "nanoseconds" => Number(v.nanoseconds() as f64),
            "sign" => Number(v.sign() as i8 as f64),
            "blank" => Boolean(v.is_zero()),
            _ => return Err(invalid().into()),
        },
        Date(v) => date(v)?,
        Time(v) => time(v)?,
        DateTime(v) if time_field => time(&v.to_plain_time())?,
        DateTime(v) => date(&v.to_plain_date())?,
        YearMonth(v) => calendar_getters!(v, key),
        MonthDay(v) => match key {
            "calendarId" => String(v.calendar_id().into()),
            "monthCode" => String(v.month_code().as_str().into()),
            "day" => Number(v.day().into()),
            _ => return Err(invalid().into()),
        },
        Zoned(v) => match key {
            "epochMilliseconds" => Number(v.epoch_milliseconds() as f64),
            "epochNanoseconds" => Nanos(v.epoch_nanoseconds().as_i128()),
            "timeZoneId" => String(v.time_zone().identifier()?),
            "offset" => String(v.offset()),
            "offsetNanoseconds" => Number(v.offset_nanoseconds() as f64),
            "hoursInDay" => Number(v.hours_in_day()?),
            _ if time_field => time(&v.to_plain_time())?,
            _ => date(&v.to_plain_date())?,
        },
    })
}

macro_rules! calendar_getters {
    ($v:expr, $key:expr) => {
        match $key {
            "calendarId" => String($v.calendar().identifier().into()),
            "era" => $v.era().map_or(Undefined, |e| String(e.to_string())),
            "eraYear" => $v.era_year().map_or(Undefined, |n| Number(n.into())),
            "year" => Number($v.year().into()),
            "month" => Number($v.month().into()),
            "monthCode" => String($v.month_code().as_str().into()),
            "daysInMonth" => Number($v.days_in_month().into()),
            "daysInYear" => Number($v.days_in_year().into()),
            "monthsInYear" => Number($v.months_in_year().into()),
            "inLeapYear" => Boolean($v.in_leap_year()),
            _ => return Err(invalid().into()),
        }
    };
}
use calendar_getters;

fn binary(
    op: &str,
    value: &Value,
    other: &Value,
    opts: Js,
    relative: Option<RelativeTo>,
) -> Result<Output> {
    // Each pair has the same difference API, but its own comparison semantics.
    macro_rules! pair {
        ($a:expr, $b:expr, $cmp:expr, $eq:expr) => {
            match op {
                "compare" => Number($cmp as i8 as f64),
                "equals" => Boolean($eq),
                "until" => Object(Dur($a.until($b, opts.difference()?)?)),
                "since" => Object(Dur($a.since($b, opts.difference()?)?)),
                _ => return Err(invalid().into()),
            }
        };
    }
    Ok(match (value, other) {
        (Inst(a), Inst(b)) => pair!(a, b, a.cmp(b), a == b),
        (Time(a), Time(b)) => pair!(a, b, a.cmp(b), a == b),
        (Date(a), Date(b)) => pair!(a, b, a.compare_iso(b), a == b),
        (DateTime(a), DateTime(b)) => pair!(a, b, a.compare_iso(b), a == b),
        (YearMonth(a), YearMonth(b)) => pair!(a, b, a.compare_iso(b), a == b),
        (Zoned(a), Zoned(b)) => pair!(a, b, a.compare_instant(b), a.equals(b)?),
        (MonthDay(a), MonthDay(b)) => Boolean(a == b),
        (Dur(a), Dur(b)) => Number(a.compare(b, relative)? as i8 as f64),
        _ => return Err(invalid().into()),
    })
}

fn dispatch(
    op: &str,
    receiver: Option<&Value>,
    operand: Option<&Value>,
    input: Js,
    opts: Js,
    relative: Option<&Value>,
) -> Result<Output> {
    let relative = match relative {
        None => None,
        Some(Date(d)) => Some(RelativeTo::PlainDate(d.clone())),
        Some(Zoned(d)) => Some(RelativeTo::ZonedDateTime(d.clone())),
        _ => return Err(invalid().into()),
    };
    let Some(value) = receiver else {
        // Some fields are validated as soon as JS retrieves them, before
        // the next observable getter. Keep the actual parsers in temporal_rs.
        match op {
            "calendarIdentifier" => {
                return Ok(String(
                    Calendar::try_from_utf8(input.string()?.as_bytes())?
                        .identifier()
                        .into(),
                ));
            }
            "calendar" => {
                return Ok(String(
                    input.string()?.parse::<Calendar>()?.identifier().into(),
                ));
            }
            "monthCode" => {
                input.string()?.parse::<MonthCode>()?;
            }
            "offset" => {
                input.string()?.parse::<UtcOffset>()?;
            }
            "parseZoned" => {
                ParsedZonedDateTime::from_utf8(input.string()?.as_bytes())?;
            }
            "relativeTo" => {
                return Ok(Object(match RelativeTo::try_from_str(&input.string()?)? {
                    RelativeTo::PlainDate(date) => Date(date),
                    RelativeTo::ZonedDateTime(zoned) => Zoned(zoned),
                }));
            }
            "validate" => {
                opts.parse::<Overflow>(c"overflow")?;
                opts.parse::<temporal_rs::options::Disambiguation>(c"disambiguation")?;
                opts.parse::<OffsetDisambiguation>(c"offset")?;
            }
            _ => {
                return match op.strip_prefix("Now.") {
                    Some(method) => now(method, input),
                    None => Ok(Object(create(op, input, opts)?)),
                };
            }
        }
        return Ok(Undefined);
    };
    let time = || match operand {
        None => Ok(None),
        Some(Time(t)) => Ok(Some(*t)),
        _ => Err(invalid()),
    };
    let zone = || -> Result<TimeZone> { input.zone()?.ok_or_else(|| invalid().into()) };
    let overflow = || opts.parse(c"overflow");
    Ok(Object(match op {
        "copy" => value.clone(),
        "get" => return get(value, &input.string()?),
        "toString" => return format(value, opts),
        "compare" | "equals" | "until" | "since" => {
            return binary(op, value, operand.ok_or_else(invalid)?, opts, relative);
        }
        "add" | "subtract" => {
            let Some(Dur(d)) = operand else {
                return Err(invalid().into());
            };
            let duration = if op == "subtract" { &d.negated() } else { d };
            match value {
                Inst(v) => Inst(v.add(duration)?),
                Dur(v) => Dur(v.add(duration)?),
                Time(v) => Time(v.add(duration)?),
                Date(v) => Date(v.add(duration, overflow()?)?),
                DateTime(v) => DateTime(v.add(duration, overflow()?)?),
                YearMonth(v) => YearMonth(v.add(duration, overflow()?.unwrap_or_default())?),
                Zoned(v) => Zoned(v.add(duration, overflow()?)?),
                _ => return Err(invalid().into()),
            }
        }
        "with" => match value {
            Dur(v) => Dur(input.duration(v)?),
            Date(v) => Date(v.with(input.date()?, overflow()?)?),
            Time(v) => Time(v.with(input.time()?, overflow()?)?),
            DateTime(v) => DateTime(v.with(input.date_time()?, overflow()?)?),
            YearMonth(v) => YearMonth(v.with(input.date()?.into(), overflow()?)?),
            MonthDay(v) => MonthDay(v.with(input.date()?, overflow()?)?),
            Zoned(v) => Zoned(v.with(
                input.zoned()?,
                opts.parse(c"disambiguation")?,
                opts.parse(c"offset")?,
                overflow()?,
            )?),
            _ => return Err(invalid().into()),
        },
        "round" => {
            let rounding = opts.rounding()?;
            match value {
                Inst(v) => Inst(v.round(rounding)?),
                Dur(v) => Dur(v.round(rounding, relative)?),
                Time(v) => Time(v.round(rounding)?),
                DateTime(v) => DateTime(v.round(rounding)?),
                Zoned(v) => Zoned(v.round(rounding)?),
                _ => return Err(invalid().into()),
            }
        }
        "withCalendar" => {
            let calendar: Calendar = input.string()?.parse()?;
            match value {
                Date(v) => Date(v.with_calendar(calendar)),
                DateTime(v) => DateTime(v.with_calendar(calendar)),
                Zoned(v) => Zoned(v.with_calendar(calendar)),
                _ => return Err(invalid().into()),
            }
        }
        _ => match (op, value) {
            ("abs", Dur(v)) => Dur(v.abs()),
            ("negated", Dur(v)) => Dur(v.negated()),
            ("total", Dur(v)) => {
                let unit = opts.parse(c"unit")?.ok_or_else(invalid)?;
                if unit == Unit::Auto {
                    return Err(TemporalError::range().into());
                }
                return Ok(Number(v.total(unit, relative)?.as_inner()));
            }
            ("toZonedDateTimeISO", Inst(v)) => Zoned(v.to_zoned_date_time_iso(zone()?)?),
            ("toPlainDateTime", Date(v)) => DateTime(v.to_plain_date_time(time()?)?),
            ("toPlainYearMonth", Date(v)) => YearMonth(v.to_plain_year_month()?),
            ("toPlainMonthDay", Date(v)) => MonthDay(v.to_plain_month_day()?),
            ("toZonedDateTime", Date(v)) => Zoned(v.to_zoned_date_time(zone()?, time()?)?),
            ("toPlainDate", MonthDay(v)) => Date(v.to_plain_date(Some(input.date()?))?),
            ("toPlainDate", YearMonth(v)) => Date(v.to_plain_date(Some(input.date()?))?),
            ("withPlainTime", DateTime(v)) => DateTime(v.with_time(time()?)?),
            ("toPlainDate", DateTime(v)) => Date(v.to_plain_date()),
            ("toPlainTime", DateTime(v)) => Time(v.to_plain_time()),
            ("toZonedDateTime", DateTime(v)) => Zoned(
                v.to_zoned_date_time(zone()?, opts.parse(c"disambiguation")?.unwrap_or_default())?,
            ),
            ("toInstant", Zoned(v)) => Inst(v.to_instant()),
            ("toPlainDate", Zoned(v)) => Date(v.to_plain_date()),
            ("toPlainTime", Zoned(v)) => Time(v.to_plain_time()),
            ("toPlainDateTime", Zoned(v)) => DateTime(v.to_plain_date_time()),
            ("withPlainTime", Zoned(v)) => Zoned(v.with_plain_time(time()?)?),
            ("withTimeZone", Zoned(v)) => Zoned(v.with_timezone(zone()?)?),
            ("startOfDay", Zoned(v)) => Zoned(v.start_of_day()?),
            ("getTimeZoneTransition", Zoned(v)) => {
                let dir = opts.parse(c"direction")?.ok_or_else(invalid)?;
                match v.get_time_zone_transition(dir)? {
                    Some(t) => Zoned(t),
                    None => return Ok(Null),
                }
            }
            _ => return Err(invalid().into()),
        },
    }))
}
