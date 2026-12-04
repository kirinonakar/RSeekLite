use anyhow::{Context, Result, bail, ensure};
use chrono::{Datelike, Days, Local, Months, NaiveDate, NaiveDateTime, TimeZone};

pub(crate) struct NumericTest {
    pub ranges: Vec<Interval>,
    pub relative: bool,
    pub rolling: bool,
}

pub(crate) enum Interval {
    Unknown,
    Range { first: i64, last: i64, invert: bool },
}

impl NumericTest {
    pub(crate) fn matches(&self, value: Option<i64>) -> Option<bool> {
        let mut unknown = false;
        for range in &self.ranges {
            match range {
                Interval::Unknown if value.is_none() => return Some(true),
                Interval::Range {
                    first,
                    last,
                    invert,
                } => match value {
                    Some(value) if (*first..=*last).contains(&value) != *invert => {
                        return Some(true);
                    }
                    None => unknown = true,
                    _ => {}
                },
                Interval::Unknown => {}
            }
        }
        (!unknown).then_some(false)
    }
}

struct Span {
    first: i64,
    last: i64,
    relative: bool,
    rolling: bool,
}

impl Span {
    fn new(first: i64, last: i64) -> Self {
        Self {
            first,
            last,
            relative: false,
            rolling: false,
        }
    }
}

fn numeric_test(
    value: &str,
    parse: impl Fn(&str) -> Result<Span>,
    hyphen: bool,
) -> Result<NumericTest> {
    let mut result = NumericTest {
        ranges: Vec::new(),
        relative: false,
        rolling: false,
    };
    for item in value.split(';') {
        let item = item.trim();
        if item.eq_ignore_ascii_case("unknown") {
            result.ranges.push(Interval::Unknown);
            continue;
        }
        if item.is_empty() {
            result.ranges.push(Interval::Range {
                first: 0,
                last: 0,
                invert: true,
            });
            continue;
        }
        let (operator, raw) = ["!=", "==", "<=", ">=", "<", ">", "=", "!"]
            .into_iter()
            .find_map(|op| item.strip_prefix(op).map(|rest| (op, rest)))
            .unwrap_or(("", item));
        let mut literal = None;
        let range = raw.split_once("..").or_else(|| {
            if !operator.is_empty() || !raw.contains('-') {
                return None;
            }
            if let Ok(span) = parse(raw) {
                literal = Some(span);
                return None;
            }
            if hyphen {
                raw.split_once('-')
            } else {
                raw.match_indices('-').find_map(|(i, _)| {
                    let (first, last) = (&raw[..i], &raw[i + 1..]);
                    (parse(first).is_ok() && parse(last).is_ok()).then_some((first, last))
                })
            }
        });
        let (first, last, invert) = if let Some((start, end)) = range {
            ensure!(
                matches!(operator, "" | "=" | "==" | "!" | "!="),
                "Invalid range operator"
            );
            ensure!(!start.is_empty() || !end.is_empty(), "Missing range bounds");
            let first = if start.is_empty() {
                i64::MIN
            } else {
                let span = parse(start)?;
                result.relative |= span.relative;
                result.rolling |= span.rolling;
                span.first
            };
            let last = if end.is_empty() {
                i64::MAX
            } else {
                let span = parse(end)?;
                result.relative |= span.relative;
                result.rolling |= span.rolling;
                span.last
            };
            ensure!(first <= last, "Range start is after its end");
            (first, last, matches!(operator, "!" | "!="))
        } else {
            let span = match literal {
                Some(span) => span,
                None => parse(raw)?,
            };
            result.relative |= span.relative;
            result.rolling |= span.rolling;
            match operator {
                "=" | "==" | "!=" if hyphen => (span.first, span.first, operator == "!="),
                "<" => (
                    i64::MIN,
                    span.first.checked_sub(1).context("Value too small")?,
                    false,
                ),
                "<=" => (i64::MIN, span.last, false),
                ">" => (
                    span.last.checked_add(1).context("Value too large")?,
                    i64::MAX,
                    false,
                ),
                ">=" => (span.first, i64::MAX, false),
                _ => (span.first, span.last, matches!(operator, "!" | "!=")),
            }
        };
        result.ranges.push(Interval::Range {
            first,
            last,
            invert,
        });
    }
    Ok(result)
}

pub(crate) fn sizes(value: &str) -> Result<NumericTest> {
    numeric_test(value, size, true)
}

pub(crate) fn numbers(value: &str) -> Result<NumericTest> {
    numeric_test(
        value,
        |raw| {
            let n = raw.parse()?;
            Ok(Span::new(n, n))
        },
        true,
    )
}

fn size(value: &str) -> Result<Span> {
    if let Some((first, last)) = match value.to_ascii_lowercase().as_str() {
        "empty" => Some((0, 0)),
        "tiny" => Some((1, 10 << 10)),
        "small" => Some(((10 << 10) + 1, 100 << 10)),
        "medium" => Some(((100 << 10) + 1, 1 << 20)),
        "large" => Some(((1 << 20) + 1, 16 << 20)),
        "huge" => Some(((16 << 20) + 1, 128 << 20)),
        "gigantic" => Some(((128 << 20) + 1, i64::MAX)),
        _ => None,
    } {
        return Ok(Span::new(first, last));
    }
    let split = value
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(value.len());
    let (number, unit) = value.split_at(split);
    let scale = match unit.to_ascii_lowercase().as_str() {
        "" | "b" => 1_u64,
        "k" | "kb" | "kib" => 1 << 10,
        "m" | "mb" | "mib" => 1 << 20,
        "g" | "gb" | "gib" => 1 << 30,
        "t" | "tb" | "tib" => 1 << 40,
        "p" | "pb" | "pib" => 1 << 50,
        "e" | "eb" | "eib" => 1 << 60,
        _ => bail!("Invalid size unit"),
    };
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    let first = u128::from(if whole.is_empty() && !fraction.is_empty() {
        0
    } else {
        whole.parse::<u64>()?
    }) * u128::from(scale);
    let precision = 10_u128
        .checked_pow(fraction.len().try_into()?)
        .context("Size precision too large")?;
    let part = if fraction.is_empty() {
        0
    } else {
        fraction.parse::<u128>()?
    };
    let extra = part
        .checked_mul(u128::from(scale))
        .context("Invalid size")?
        / precision;
    let first = i64::try_from(first + extra).context("Invalid size")?;
    let granularity = i64::try_from((u128::from(scale) / precision).max(1))?;
    Ok(Span::new(first, first.saturating_add(granularity - 1)))
}

pub(crate) fn dates(value: &str) -> Result<NumericTest> {
    let now = Local::now();
    numeric_test(value, |raw| date(&raw.to_ascii_lowercase(), now), false)
}

#[derive(Clone, Copy)]
pub(crate) enum DatePart {
    Date,
    Year,
    Month,
    Day,
    Weekday,
    Hour,
    Time,
}

impl DatePart {
    pub(crate) fn test(self, value: &str) -> Result<NumericTest> {
        match self {
            Self::Date => dates(value),
            Self::Month | Self::Weekday => numeric_test(
                value,
                |raw| {
                    let known = if matches!(self, Self::Month) {
                        month_number(raw)
                    } else {
                        weekday_number(raw)
                    };
                    let n = i64::from(match known {
                        Some(n) => n,
                        None => raw.parse()?,
                    });
                    Ok(Span::new(n, n))
                },
                true,
            ),
            Self::Time => numeric_test(
                value,
                |raw| {
                    let raw = raw.to_ascii_lowercase();
                    let (value, meridiem) = if let Some(value) = raw.strip_suffix("am") {
                        (value, Some("AM"))
                    } else if let Some(value) = raw.strip_suffix("pm") {
                        (value, Some("PM"))
                    } else {
                        (raw.as_str(), None)
                    };
                    let fields = value.split(':').count();
                    let time = if let Some(meridiem) = meridiem {
                        let minutes = if fields == 1 { ":00" } else { "" };
                        NaiveDateTime::parse_from_str(
                            &format!("2000-01-01 {value}{minutes} {meridiem}"),
                            if fields <= 2 {
                                "%Y-%m-%d %I:%M %p"
                            } else {
                                "%Y-%m-%d %I:%M:%S %p"
                            },
                        )?
                        .time()
                    } else if fields == 1 {
                        chrono::NaiveTime::from_hms_opt(value.parse()?, 0, 0)
                            .context("Invalid hour")?
                    } else {
                        chrono::NaiveTime::parse_from_str(
                            value,
                            if fields == 2 { "%H:%M" } else { "%H:%M:%S" },
                        )?
                    };
                    use chrono::Timelike;
                    let start = i64::from(time.num_seconds_from_midnight());
                    Ok(Span::new(
                        start,
                        start
                            + match fields {
                                1 => 3599,
                                2 => 59,
                                _ => 0,
                            },
                    ))
                },
                true,
            ),
            _ => numbers(value),
        }
    }

    pub(crate) fn project(self, stamp: i64) -> Option<i64> {
        use chrono::Timelike;
        let time = Local.timestamp_opt(stamp, 0).single()?;
        Some(match self {
            Self::Date => local_seconds(time.date_naive().and_hms_opt(0, 0, 0)?).ok()?,
            Self::Year => i64::from(time.year()),
            Self::Month => i64::from(time.month()),
            Self::Day => i64::from(time.day()),
            Self::Weekday => i64::from(time.weekday().num_days_from_sunday()),
            Self::Hour => i64::from(time.hour()),
            Self::Time => i64::from(time.num_seconds_from_midnight()),
        })
    }
}

fn date(value: &str, now: chrono::DateTime<Local>) -> Result<Span> {
    let today = now.date_naive();
    let month_start = today.with_day(1).unwrap();
    let year_start = today.with_ordinal(1).unwrap();
    let day = Days::new(1);
    let week_start = today - Days::new(today.weekday().num_days_from_sunday().into());
    let quarter_start = month_start - Months::new(today.month0() % 3);
    let current = match value {
        "today" => Some((today, today + day)),
        "yesterday" => Some((today - day, today)),
        "tomorrow" => Some((today + day, today + Days::new(2))),
        "thisweek" | "currentweek" => Some((week_start, week_start + Days::new(7))),
        "lastweek" | "prevweek" | "pastweek" => Some((week_start - Days::new(7), week_start)),
        "nextweek" | "comingweek" => Some((week_start + Days::new(7), week_start + Days::new(14))),
        "thismonth" | "currentmonth" => Some((month_start, month_start + Months::new(1))),
        "lastmonth" | "prevmonth" | "pastmonth" => {
            Some((month_start - Months::new(1), month_start))
        }
        "nextmonth" | "comingmonth" => {
            Some((month_start + Months::new(1), month_start + Months::new(2)))
        }
        "thisyear" | "currentyear" => Some((year_start, year_start + Months::new(12))),
        "lastyear" | "prevyear" | "pastyear" => Some((year_start - Months::new(12), year_start)),
        "nextyear" | "comingyear" => {
            Some((year_start + Months::new(12), year_start + Months::new(24)))
        }
        "mtd" => Some((month_start, today + day)),
        "qtd" => Some((quarter_start, today + day)),
        "ytd" => Some((year_start, today + day)),
        _ => None,
    };
    if let Some((first, end)) = current {
        let mut span = calendar(first, end)?;
        span.relative = true;
        return Ok(span);
    }
    let prefix = ["last", "past", "prev", "coming", "next"]
        .into_iter()
        .find_map(|prefix| value.strip_prefix(prefix).map(|rest| (prefix, rest)));
    let interval = prefix.map_or(value, |(_, rest)| rest);
    if let Some(split) = interval.find(|c: char| !c.is_ascii_digit())
        && split != 0
        && interval[split..].bytes().all(|ch| ch.is_ascii_alphabetic())
    {
        let (count, unit) = interval.split_at(split);
        let count: u32 = count.parse()?;
        let future = prefix.is_some_and(|(prefix, _)| matches!(prefix, "coming" | "next"));
        let seconds = match unit {
            "s" | "sec" | "secs" | "second" | "seconds" => Some(1),
            "min" | "mins" | "minute" | "minutes" => Some(60),
            "h" | "hr" | "hrs" | "hour" | "hours" => Some(3600),
            "d" | "day" | "days" => Some(86400),
            "w" | "week" | "weeks" => Some(604800),
            "month" | "months" | "y" | "year" | "years" => None,
            _ => bail!("Invalid date interval: {value}"),
        };
        let boundary = if let Some(seconds) = seconds {
            let elapsed = i64::from(count) * seconds;
            if future {
                now.timestamp() + elapsed
            } else {
                now.timestamp() - elapsed
            }
        } else {
            let months = if unit.starts_with('y') {
                count.checked_mul(12)
            } else {
                Some(count)
            };
            let months = Months::new(months.context("Date interval too large")?);
            if future {
                now.checked_add_months(months)
            } else {
                now.checked_sub_months(months)
            }
            .context("Invalid local date interval")?
            .timestamp()
        };
        return Ok(Span {
            first: boundary.min(now.timestamp()),
            last: boundary.max(now.timestamp()),
            relative: true,
            rolling: true,
        });
    }
    if let Some(weekday) = weekday_number(value) {
        let elapsed = (today.weekday().num_days_from_sunday() + 7 - weekday) % 7;
        let start = today - Days::new(elapsed.into());
        let mut span = calendar(start, start + day)?;
        span.relative = true;
        return Ok(span);
    }
    let month_part = value
        .find(|ch: char| !ch.is_ascii_alphabetic())
        .unwrap_or(value.len());
    if let Some(month) = month_number(&value[..month_part]) {
        let supplied_year = value[month_part..].trim_start_matches('-');
        let year = if supplied_year.is_empty() {
            today.year() - i32::from(month > today.month())
        } else {
            parse_year(supplied_year, today)?
        };
        let first = NaiveDate::from_ymd_opt(year, month, 1).context("Invalid calendar month")?;
        let mut span = calendar(
            first,
            first
                .checked_add_months(Months::new(1))
                .context("Date overflow")?,
        )?;
        span.relative = supplied_year.len() < 4;
        return Ok(span);
    }
    let filetime = if let Some(hex) = value.strip_prefix("0x") {
        Some(u64::from_str_radix(hex, 16)?)
    } else if value.len() >= 9 && value.bytes().all(|ch| ch.is_ascii_digit()) {
        Some(value.parse()?)
    } else {
        None
    };
    if let Some(filetime) = filetime {
        let seconds = (filetime / 10_000_000) as i64 - 11_644_473_600;
        return Ok(Span::new(seconds, seconds));
    }
    if let Some((date, time)) = value.split_once('t') {
        let date = parse_date(date, today)?;
        for (format, seconds) in [
            ("%H:%M:%S%.f", 1),
            ("%H:%M", 60),
            ("%H%M%S%.f", 1),
            ("%H%M", 60),
        ] {
            if let Ok(time) = chrono::NaiveTime::parse_from_str(time, format) {
                let start = local_seconds(date.and_time(time))?;
                return Ok(Span::new(start, start + seconds - 1));
            }
        }
        // chrono requires minutes for parsing a NaiveTime.
        if let Ok(hour) = time.parse::<u32>()
            && let Some(start) = date.and_hms_opt(hour, 0, 0)
        {
            let start = local_seconds(start)?;
            return Ok(Span::new(start, start + 3599));
        }
        bail!("Invalid time: {value}");
    }
    if let Ok(first) = parse_date(value, today) {
        return calendar(first, first.succ_opt().context("Date overflow")?);
    }
    let parts: Vec<_> = value.split(['-', '/']).collect();
    let (year, month, months) = match parts.as_slice() {
        [year] if matches!(year.len(), 2 | 4) => (parse_year(year, today)?, 1, 12),
        [year, month] if year.len() == 4 => (year.parse()?, month.parse()?, 1),
        [month, year] if year.len() == 4 && value.contains('/') => {
            (year.parse()?, month.parse()?, 1)
        }
        _ => bail!("Invalid date: {value}"),
    };
    let first = NaiveDate::from_ymd_opt(year, month, 1).context("Invalid calendar date")?;
    let end = first
        .checked_add_months(Months::new(months))
        .context("Date overflow")?;
    let mut span = calendar(first, end)?;
    span.relative = value.len() == 2;
    Ok(span)
}

pub(crate) fn month_number(value: &str) -> Option<u32> {
    let months = [
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
    ];
    months
        .iter()
        .position(|month| {
            value.eq_ignore_ascii_case(month) || value.eq_ignore_ascii_case(&month[..3])
        })
        .map(|month| month as u32 + 1)
}

pub(crate) fn weekday_number(value: &str) -> Option<u32> {
    let weekdays = [
        "sunday",
        "monday",
        "tuesday",
        "wednesday",
        "thursday",
        "friday",
        "saturday",
    ];
    weekdays
        .iter()
        .position(|day| value.eq_ignore_ascii_case(day) || value.eq_ignore_ascii_case(&day[..3]))
        .map(|day| day as u32)
}

fn parse_year(value: &str, today: NaiveDate) -> Result<i32> {
    let year: i32 = value.parse()?;
    Ok(if value.len() == 2 {
        today.year().div_euclid(100) * 100 + year
    } else {
        year
    })
}

fn parse_date(value: &str, today: NaiveDate) -> Result<NaiveDate> {
    if value.len() == 6 && value.bytes().all(|ch| ch.is_ascii_digit()) {
        return NaiveDate::from_ymd_opt(
            parse_year(&value[..2], today)?,
            value[2..4].parse()?,
            value[4..].parse()?,
        )
        .context("Invalid calendar date");
    }
    for format in ["%Y-%m-%d", "%Y/%m/%d", "%Y%m%d", "%m/%d/%Y", "%d/%m/%Y"] {
        if (format != "%Y%m%d" || value.len() == 8)
            && let Ok(date) = NaiveDate::parse_from_str(value, format)
        {
            return Ok(date);
        }
    }
    bail!("Invalid calendar date");
}

fn calendar(first: NaiveDate, end: NaiveDate) -> Result<Span> {
    Ok(Span::new(
        local_seconds(first.and_hms_opt(0, 0, 0).unwrap())?,
        local_seconds(end.and_hms_opt(0, 0, 0).unwrap())? - 1,
    ))
}

pub(crate) fn to_millionths(value: f64) -> Option<i64> {
    let scaled = (value * 1_000_000.0).round();
    (scaled >= i64::MIN as f64 && scaled < i64::MAX as f64).then_some(scaled as i64)
}

pub(crate) fn decimals(value: &str) -> Result<NumericTest> {
    numeric_test(
        value,
        |raw| {
            let value = to_millionths(raw.parse()?).context("Invalid decimal value")?;
            Ok(Span::new(value, value))
        },
        false,
    )
}

pub(crate) fn durations(value: &str) -> Result<NumericTest> {
    numeric_test(
        value,
        |raw| {
            let mut seconds = 0.0;
            if raw
                .bytes()
                .all(|ch| ch.is_ascii_digit() || matches!(ch, b':' | b'.'))
            {
                for part in raw.split(':') {
                    seconds = seconds * 60.0 + part.parse::<f64>()?;
                }
            } else {
                let raw = raw.to_ascii_lowercase();
                let mut rest = raw.as_str();
                while !rest.is_empty() {
                    let split = rest
                        .find(|ch: char| !(ch.is_ascii_digit() || ch == '.'))
                        .context("Missing duration unit")?;
                    let (count, unit) = rest.split_at(split);
                    let split = unit
                        .find(|ch: char| !ch.is_ascii_alphabetic())
                        .unwrap_or(unit.len());
                    let (unit, suffix) = unit.split_at(split);
                    let multiplier = match unit {
                        "d" | "day" | "days" => 86400.0,
                        "h" | "hour" | "hours" => 3600.0,
                        "m" | "min" | "mins" | "minute" | "minutes" => 60.0,
                        "s" | "sec" | "secs" | "second" | "seconds" => 1.0,
                        _ => bail!("Invalid duration unit: {unit}"),
                    };
                    seconds += count.parse::<f64>()? * multiplier;
                    rest = suffix;
                }
            }
            let value = to_millionths(seconds).context("Invalid duration")?;
            Ok(Span::new(value, value))
        },
        true,
    )
}

fn local_seconds(value: NaiveDateTime) -> Result<i64> {
    Local
        .from_local_datetime(&value)
        .earliest()
        .map(|date| date.timestamp())
        .context("Invalid local date")
}

pub(crate) fn attributes(value: &str) -> Result<u32> {
    if let Some(hex) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        return Ok(u32::from_str_radix(hex, 16)?);
    }
    if let Ok(mask) = value.parse() {
        return Ok(mask);
    }
    let mut mask = 0;
    for ch in value.bytes() {
        mask |= match ch.to_ascii_lowercase() {
            b'r' => 0x1,
            b'h' => 0x2,
            b's' => 0x4,
            b'd' => 0x10,
            b'a' => 0x20,
            b'n' => 0x80,
            b't' => 0x100,
            b'l' => 0x400,
            b'c' => 0x800,
            b'o' => 0x1000,
            b'i' => 0x2000,
            b'e' => 0x4000,
            b'v' => 0x8000,
            b'x' => 0x20000,
            b'p' => 0x80000,
            b'u' => 0x100000,
            b'm' => 0x400000,
            _ => bail!("Invalid Windows file attribute: {}", char::from(ch)),
        };
    }
    Ok(mask)
}
