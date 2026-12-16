//! ECMAScript grammar checks for inputs on which temporal_rs 0.2.6's
//! underlying IXDTF parser is more permissive (or rejects a valid plain time).
use temporal_rs::{
    Duration, PlainMonthDay, PlainTime, PlainYearMonth, TemporalError, TemporalResult,
};

// Even when a plain type ignores a zone annotation, each IANA component
// must start with a TZLeadingChar. ixdtf only checks the first component.
pub fn check_annotation(source: &str) -> TemporalResult<()> {
    if source
        .as_bytes()
        .windows(2)
        .any(|pair| pair[0] == b'/' && !matches!(pair[1], b'a'..=b'z' | b'A'..=b'Z' | b'.' | b'_'))
    {
        return Err(TemporalError::range().with_message("Invalid time zone annotation"));
    }
    Ok(())
}

pub fn time(source: &str) -> TemporalResult<PlainTime> {
    PlainTime::from_utf8(source.as_bytes()).or_else(|error| {
        // Only a *complete* MonthDay or YearMonth before the annotations
        // makes a time ambiguous. ixdtf also rejects some prefixes and day 00.
        let bare = source.split('[').next().unwrap_or_default().as_bytes();
        if !matches!(bare.first(), Some(b'0'..=b'9'))
            || PlainMonthDay::from_utf8(bare).is_ok()
            || PlainYearMonth::from_utf8(bare).is_ok()
        {
            return Err(error);
        }
        PlainTime::from_utf8(format!("T{source}").as_bytes())
    })
}

pub fn duration(source: &str) -> TemporalResult<Duration> {
    // Check before temporal_rs converts unsigned components to signed ones.
    // No single ISO duration component can exceed the safe seconds limit.
    let mut number = 0u64;
    let mut units = 0u32;
    for byte in source.bytes() {
        match byte.to_ascii_uppercase() {
            b'0'..=b'9' => {
                number = number * 10 + u64::from(byte - b'0');
                if number >= 1 << 53 {
                    return Err(
                        TemporalError::range().with_message("Duration component out of range")
                    );
                }
            }
            b'T' => units = 0, // M means months before T and minutes after it.
            unit @ (b'Y' | b'M' | b'W' | b'D' | b'H' | b'S') => {
                let mask = 1 << (unit - b'A');
                if units & mask != 0 {
                    return Err(TemporalError::range().with_message("Repeated duration unit"));
                }
                units |= mask;
                number = 0;
            }
            _ => number = 0,
        }
    }
    Duration::from_utf8(source.as_bytes())
}
