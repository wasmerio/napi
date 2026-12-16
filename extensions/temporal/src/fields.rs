//! Convert the primitive, null-prototype records prepared by temporal.js.
//! Temporal's calendar, overflow and time zone rules stay in temporal_rs.
use crate::napi::{Js, Result};
use std::{ffi::CStr, str::FromStr};
use temporal_rs::{
    Calendar, Duration, TemporalError, TimeZone,
    fields::{CalendarFields, DateTimeFields, ZonedDateTimeFields},
    options::{
        DifferenceSettings, RoundingIncrement, RoundingOptions, ToStringRoundingOptions, Unit,
    },
    parsers::Precision,
    partial::PartialTime,
};

fn range() -> TemporalError {
    TemporalError::range().with_message("Invalid Temporal field or option")
}

impl Js {
    pub fn text(self, key: &CStr) -> Result<Option<String>> {
        self.field(key)?.map(Js::string).transpose()
    }

    pub fn parse<T: FromStr>(self, key: &CStr) -> Result<Option<T>> {
        self.text(key)?
            .map(|v| v.parse().map_err(|_| range().into()))
            .transpose()
    }

    fn numeric(self, key: &CStr) -> Result<Option<f64>> {
        self.field(key)?.map(Js::number).transpose()
    }

    fn int<T: TryFrom<i128>>(self, key: &CStr) -> Result<Option<T>> {
        self.numeric(key)?
            .map(|v| T::try_from(v as i128).map_err(|_| range().into()))
            .transpose()
    }

    pub fn calendar(self) -> Result<Calendar> {
        Ok(self.parse(c"calendar")?.unwrap_or_default())
    }

    pub fn zone(self) -> Result<Option<TimeZone>> {
        Ok(self
            .text(c"timeZone")?
            .as_deref()
            .map(TimeZone::try_from_str)
            .transpose()?)
    }

    pub fn date(self) -> Result<CalendarFields> {
        Ok(CalendarFields {
            year: self.int(c"year")?,
            month: self.int(c"month")?,
            month_code: self.parse(c"monthCode")?,
            day: self.int(c"day")?,
            era: self.parse(c"era")?,
            era_year: self.int(c"eraYear")?,
        })
    }

    pub fn time(self) -> Result<PartialTime> {
        Ok(PartialTime {
            hour: self.int(c"hour")?,
            minute: self.int(c"minute")?,
            second: self.int(c"second")?,
            millisecond: self.int(c"millisecond")?,
            microsecond: self.int(c"microsecond")?,
            nanosecond: self.int(c"nanosecond")?,
        })
    }

    pub fn date_time(self) -> Result<DateTimeFields> {
        Ok(DateTimeFields {
            calendar_fields: self.date()?,
            time: self.time()?,
        })
    }

    pub fn zoned(self) -> Result<ZonedDateTimeFields> {
        Ok(ZonedDateTimeFields {
            calendar_fields: self.date()?,
            time: self.time()?,
            offset: self.parse(c"offset")?,
        })
    }

    pub fn duration(self, base: &Duration) -> Result<Duration> {
        Ok(Duration::new(
            self.int(c"years")?.unwrap_or(base.years()),
            self.int(c"months")?.unwrap_or(base.months()),
            self.int(c"weeks")?.unwrap_or(base.weeks()),
            self.int(c"days")?.unwrap_or(base.days()),
            self.int(c"hours")?.unwrap_or(base.hours()),
            self.int(c"minutes")?.unwrap_or(base.minutes()),
            self.int(c"seconds")?.unwrap_or(base.seconds()),
            self.int(c"milliseconds")?.unwrap_or(base.milliseconds()),
            self.int(c"microseconds")?.unwrap_or(base.microseconds()),
            self.int(c"nanoseconds")?.unwrap_or(base.nanoseconds()),
        )?)
    }

    fn smallest(self) -> Result<Option<Unit>> {
        match self.parse(c"smallestUnit")? {
            Some(Unit::Auto) => Err(range().into()),
            unit => Ok(unit),
        }
    }

    pub fn rounding(self) -> Result<RoundingOptions> {
        let mut options = RoundingOptions::default();
        options.largest_unit = self.parse(c"largestUnit")?;
        options.smallest_unit = self.smallest()?;
        options.rounding_mode = self.parse(c"roundingMode")?;
        options.increment = self
            .numeric(c"roundingIncrement")?
            .map(RoundingIncrement::try_from)
            .transpose()?;
        Ok(options)
    }

    pub fn difference(self) -> Result<DifferenceSettings> {
        let opts = self.rounding()?;
        let mut settings = DifferenceSettings::default();
        settings.largest_unit = opts.largest_unit;
        settings.smallest_unit = opts.smallest_unit;
        settings.rounding_mode = opts.rounding_mode;
        settings.increment = opts.increment;
        Ok(settings)
    }

    pub fn format(self) -> Result<ToStringRoundingOptions> {
        Ok(ToStringRoundingOptions {
            precision: self
                .int(c"fractionalSecondDigits")?
                .map_or(Precision::Auto, Precision::Digit),
            smallest_unit: self.smallest()?,
            rounding_mode: self.parse(c"roundingMode")?,
        })
    }
}
