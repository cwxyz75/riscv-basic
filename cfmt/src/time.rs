//! Calendar time (C11 7.27) in UTC: `gmtime`, `timegm` (the normalising core of `mktime`) and
//! `strftime` in the "C" locale. There is no time zone database: local time is UTC.

use alloc::format;
use alloc::vec::Vec;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Tm {
    pub sec: i32,
    pub min: i32,
    pub hour: i32,
    pub mday: i32,
    /// 0-11
    pub mon: i32,
    /// Years since 1900.
    pub year: i32,
    /// 0 is Sunday.
    pub wday: i32,
    /// 0-365.
    pub yday: i32,
}

/// Days from 1970-01-01 to the civil date (proleptic Gregorian), Howard Hinnant's algorithm.
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Break `t` (seconds since the epoch) into UTC fields. `None` if the year does not fit.
pub fn gmtime(t: i64) -> Option<Tm> {
    let days = t.div_euclid(86_400);
    let rem = t.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let year = i32::try_from(y - 1900).ok()?;
    let yday = days - days_from_civil(y, 1, 1);
    Some(Tm {
        sec: (rem % 60) as i32,
        min: (rem / 60 % 60) as i32,
        hour: (rem / 3600) as i32,
        mday: d as i32,
        mon: (m - 1) as i32,
        year,
        wday: (days + 4).rem_euclid(7) as i32,
        yday: yday as i32,
    })
}

/// Seconds since the epoch for fields that need not be normalised (`mktime` semantics: months
/// outside 0-11 carry into the year, the other fields are added as offsets).
pub fn timegm(tm: &Tm) -> Option<i64> {
    let mon = i64::from(tm.mon);
    let y = i64::from(tm.year) + 1900 + mon.div_euclid(12);
    let m = mon.rem_euclid(12) + 1;
    let days = days_from_civil(y, m, 1) + i64::from(tm.mday) - 1;
    days.checked_mul(86_400)?
        .checked_add(i64::from(tm.hour) * 3600 + i64::from(tm.min) * 60 + i64::from(tm.sec))
}

const DAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// ISO 8601 week number and week-based year.
fn iso_week(tm: &Tm) -> (i64, i64) {
    let year = i64::from(tm.year) + 1900;
    let wday = (i64::from(tm.wday) + 6) % 7; // Monday = 0
    let mut week = (i64::from(tm.yday) - wday + 10) / 7;
    let leap = |y: i64| (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let weeks_in = |y: i64| {
        // a year has 53 weeks if Jan 1 is a Thursday, or a Wednesday in a leap year
        let jan1 = (days_from_civil(y, 1, 1) + 4).rem_euclid(7); // 0 = Sunday
        if jan1 == 4 || (leap(y) && jan1 == 3) {
            53
        } else {
            52
        }
    };
    if week < 1 {
        return (weeks_in(year - 1), year - 1);
    }
    if week > weeks_in(year) {
        week = 1;
        return (week, year + 1);
    }
    (week, year)
}

/// The result would be longer than the caller has room for: the one way `strftime` fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TooLong;

/// The flags and width of one conversion, as glibc reads them.
#[derive(Debug, Clone, Copy, Default)]
struct Spec {
    /// `_`, `-` or `0`: the last one given.
    pad: Option<u8>,
    width: usize,
    /// `^`
    upper: bool,
    /// `#`
    swap: bool,
}

#[derive(Debug, Clone, Copy)]
enum Case {
    Keep,
    Upper,
    Lower,
}

/// The output, never longer than `limit`.
struct Sink<'a> {
    out: &'a mut Vec<u8>,
    limit: usize,
}

impl Sink<'_> {
    /// `n` copies of `byte`.
    fn fill(&mut self, byte: u8, n: usize) -> Result<(), TooLong> {
        if n > self.limit.saturating_sub(self.out.len()) {
            return Err(TooLong);
        }
        self.out.resize(self.out.len() + n, byte);
        Ok(())
    }

    /// `text` in a field of at least `spec.width`, filled on the left with zeros under the `0` flag and spaces otherwise.
    fn add(&mut self, text: &[u8], spec: Spec, case: Case) -> Result<(), TooLong> {
        let fill = if spec.pad == Some(b'0') { b'0' } else { b' ' };
        self.fill(fill, spec.width.saturating_sub(text.len()))?;
        if text.len() > self.limit.saturating_sub(self.out.len()) {
            return Err(TooLong);
        }
        let at = self.out.len();
        self.out.extend_from_slice(text);
        match case {
            Case::Keep => {}
            Case::Upper => self.out[at..].make_ascii_uppercase(),
            Case::Lower => self.out[at..].make_ascii_lowercase(),
        }
        Ok(())
    }

    /// A number padded to `digits` characters (the sign among them): with zeros, with spaces under `_`, not at all under `-`. What is
    /// left of the width is filled as for text.
    fn padded(&mut self, value: i64, digits: usize, mut spec: Spec) -> Result<(), TooLong> {
        let text = format!("{value}");
        let mut text = text.as_bytes();
        if spec.pad != Some(b'-') {
            let padding = digits.saturating_sub(text.len());
            if padding > 0 {
                if spec.pad == Some(b'_') {
                    self.fill(b' ', padding)?;
                    spec.width = spec.width.saturating_sub(padding);
                } else {
                    if value < 0 {
                        self.fill(b'-', 1)?;
                        text = &text[1..];
                    }
                    self.fill(b'0', padding)?;
                    spec.width = 0;
                }
            }
        }
        self.add(text, spec, Case::Keep)
    }

    /// A number of at least `min` digits, or as many as the width says.
    fn number(&mut self, value: i64, min: usize, spec: Spec) -> Result<(), TooLong> {
        self.padded(value, min.max(spec.width), spec)
    }
}

/// `strftime` in the "C" locale with glibc's flags (`_ - 0 ^ #`), field widths and `E`/`O` modifiers. What glibc does not know (a
/// conversion, or a modifier a conversion does not take, or a format that ends inside one) is copied as it stands. The result is appended
/// to `out`, which never grows beyond `limit` bytes.
pub fn strftime(fmt: &[u8], tm: &Tm, limit: usize, out: &mut Vec<u8>) -> Result<(), TooLong> {
    let mut sink = Sink { out, limit };
    let mut i = 0;
    while i < fmt.len() {
        if fmt[i] != b'%' {
            sink.fill(fmt[i], 1)?;
            i += 1;
            continue;
        }
        i += 1;
        let mut spec = Spec::default();
        while let Some(&f) = fmt.get(i) {
            match f {
                b'_' | b'-' | b'0' => spec.pad = Some(f),
                b'^' => spec.upper = true,
                b'#' => spec.swap = true,
                _ => break,
            }
            i += 1;
        }
        while let Some(d) = fmt.get(i).filter(|d| d.is_ascii_digit()) {
            spec.width = spec
                .width
                .saturating_mul(10)
                .saturating_add(usize::from(d - b'0'))
                .min(i32::MAX as usize);
            i += 1;
        }
        let modifier = fmt.get(i).copied().filter(|&m| m == b'E' || m == b'O');
        if modifier.is_some() {
            i += 1;
        }
        let c = fmt.get(i).copied();
        // (a format that ends here: what there is of the conversion is copied)
        let end = if c.is_some() { i + 1 } else { fmt.len() };
        i = end;
        if !convert(&mut sink, c, modifier, spec, tm)? {
            // (from the nearest `%`, as glibc looks for it)
            let start = fmt[..end].iter().rposition(|&b| b == b'%').unwrap_or(0);
            // (glibc's `%b` and `%h` read `#` before they refuse `E`, so it upper-cases their copy too)
            let month = modifier == Some(b'E') && matches!(c, Some(b'b' | b'h'));
            let case = if spec.upper || (spec.swap && month) {
                Case::Upper
            } else {
                Case::Keep
            };
            sink.add(&fmt[start..end], spec, case)?;
        }
    }
    Ok(())
}

/// One conversion. False: it is not one, and is to be copied.
fn convert(
    sink: &mut Sink<'_>,
    c: Option<u8>,
    modifier: Option<u8>,
    spec: Spec,
    tm: &Tm,
) -> Result<bool, TooLong> {
    let Some(c) = c else {
        return Ok(false);
    };
    let refused = match c {
        b'a' | b'A' | b'D' | b'F' | b'%' => modifier.is_some(),
        b'b' | b'h' | b'B' | b'd' | b'e' | b'H' | b'I' | b'k' | b'l' | b'j' | b'M' | b'm'
        | b'S' | b'U' | b'V' | b'g' | b'G' | b'W' | b'w' => modifier == Some(b'E'),
        b'c' | b'x' | b'X' | b'Y' => modifier == Some(b'O'),
        _ => false,
    };
    if refused {
        return Ok(false);
    }
    let day = usize::try_from(tm.wday).ok().and_then(|d| DAYS.get(d));
    let day = day.copied().unwrap_or("?");
    let month = usize::try_from(tm.mon).ok().and_then(|m| MONTHS.get(m));
    let month = month.copied().unwrap_or("?");
    let short = |name: &'static str| &name.as_bytes()[..name.len().min(3)];
    let year = i64::from(tm.year) + 1900;
    let hour = i64::from(tm.hour);
    let hour12 = if hour % 12 == 0 { 12 } else { hour % 12 };
    let since_monday = (i64::from(tm.wday) + 6).rem_euclid(7);
    let name_case = if spec.upper || spec.swap {
        Case::Upper
    } else {
        Case::Keep
    };
    // (`%e`, `%k` and `%l` are padded with spaces unless `0` or `-` says otherwise)
    let spaced = Spec {
        pad: match spec.pad {
            None => Some(b'_'),
            p => p,
        },
        ..spec
    };
    let composite: &[u8] = match c {
        b'c' => b"%a %b %e %H:%M:%S %Y",
        b'D' | b'x' => b"%m/%d/%y",
        b'F' => b"%Y-%m-%d",
        b'r' => b"%I:%M:%S %p",
        b'R' => b"%H:%M",
        b'T' | b'X' => b"%H:%M:%S",
        _ => b"",
    };
    if !composite.is_empty() {
        let mut inner = Vec::new();
        strftime(
            composite,
            tm,
            sink.limit.saturating_sub(sink.out.len()),
            &mut inner,
        )?;
        let case = if spec.upper { Case::Upper } else { Case::Keep };
        sink.add(&inner, spec, case)?;
        return Ok(true);
    }
    match c {
        b'a' => sink.add(short(day), spec, name_case)?,
        b'A' => sink.add(day.as_bytes(), spec, name_case)?,
        b'b' | b'h' => sink.add(short(month), spec, name_case)?,
        b'B' => sink.add(month.as_bytes(), spec, name_case)?,
        b'C' => sink.number(year.div_euclid(100), 1, spec)?,
        b'd' => sink.number(tm.mday.into(), 2, spec)?,
        b'e' => sink.number(tm.mday.into(), 2, spaced)?,
        b'g' => sink.number(iso_week(tm).1.rem_euclid(100), 2, spec)?,
        b'G' => sink.number(iso_week(tm).1, 1, spec)?,
        b'H' => sink.number(hour, 2, spec)?,
        b'I' => sink.number(hour12, 2, spec)?,
        b'j' => sink.number(i64::from(tm.yday) + 1, 3, spec)?,
        b'k' => sink.number(hour, 2, spaced)?,
        b'l' => sink.number(hour12, 2, spaced)?,
        b'm' => sink.number(i64::from(tm.mon) + 1, 2, spec)?,
        b'M' => sink.number(tm.min.into(), 2, spec)?,
        b'n' => sink.add(b"\n", spec, Case::Keep)?,
        b'p' | b'P' => {
            let text: &[u8] = if hour >= 12 { b"PM" } else { b"AM" };
            let case = if c == b'P' || spec.swap {
                Case::Lower
            } else {
                Case::Keep
            };
            sink.add(text, spec, case)?;
        }
        // (the zone is UTC: what `mktime` would say, -1 where it would fail)
        b's' => sink.padded(timegm(tm).unwrap_or(-1), 1, spec)?,
        b'S' => sink.number(tm.sec.into(), 2, spec)?,
        b't' => sink.add(b"\t", spec, Case::Keep)?,
        b'u' => sink.number(since_monday + 1, 1, spec)?,
        b'U' => sink.number((i64::from(tm.yday) + 7 - i64::from(tm.wday)) / 7, 2, spec)?,
        b'V' => sink.number(iso_week(tm).0, 2, spec)?,
        b'w' => sink.number(tm.wday.into(), 1, spec)?,
        b'W' => sink.number((i64::from(tm.yday) + 7 - since_monday) / 7, 2, spec)?,
        b'y' => sink.number(year.rem_euclid(100), 2, spec)?,
        b'Y' => sink.number(year, 1, spec)?,
        b'z' => {
            // (the sign has the field's width, and so do the digits)
            sink.add(b"+", spec, Case::Keep)?;
            sink.number(0, 4, spec)?;
        }
        b'Z' => {
            let case = if spec.swap { Case::Lower } else { Case::Keep };
            sink.add(b"UTC", spec, case)?;
        }
        b'%' => sink.add(b"%", spec, Case::Keep)?,
        _ => return Ok(false),
    }
    Ok(true)
}
