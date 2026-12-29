//! The strict JSON reader of a profile, on `falloc` (FA9): every allocation can say no. It takes what the shell's `data::from_json` takes (RFC 8259: the
//! only white space is space, tab, LF and CR; no comments, trailing commas or BOM; strings valid UTF-8 and `\u` escapes paired; a duplicate key is an
//! error; numbers exact, at most 38 digits) and no more, with the nesting bounded. `profile/tests/json_oracle.rs` holds it to `data::from_json`.
//! It exists because `data` is the shell's value library, whose `Vec` and `String` cannot report a refusal, and `sessiond` reads profiles (OD422).
//! A profile reads only strings, booleans, objects, arrays and whole numbers, so any other number is [`Json::Other`].

use falloc::{FString, FVec, NoMemory};

#[derive(Debug, PartialEq, Eq)]
pub enum Json {
    Null,
    Bool(bool),
    /// A number that is a whole number of 64 bits (however it is written: `1.0` and `1e0` are 1).
    Int(i64),
    /// Any other number.
    Other,
    Str(FString),
    List(FVec<Json>),
    /// The members in the order written.
    Map(FVec<(FString, Json)>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    NoMemory,
    TooDeep,
    NumberTooPrecise,
    DuplicateKey,
    UnexpectedEnd,
    Unexpected,
    BadNumber,
    BadEscape,
    LoneSurrogate,
    ControlInString,
    InvalidUtf8,
    TrailingData,
}

impl ErrorKind {
    pub fn message(self) -> &'static str {
        match self {
            ErrorKind::NoMemory => "out of memory",
            ErrorKind::TooDeep => "nested too deeply",
            ErrorKind::NumberTooPrecise => "number has too many digits",
            ErrorKind::DuplicateKey => "duplicate key",
            ErrorKind::UnexpectedEnd => "unexpected end of input",
            ErrorKind::Unexpected => "unexpected character",
            ErrorKind::BadNumber => "malformed number",
            ErrorKind::BadEscape => "bad escape",
            ErrorKind::LoneSurrogate => "unpaired surrogate escape",
            ErrorKind::ControlInString => "control character in string",
            ErrorKind::InvalidUtf8 => "invalid UTF-8",
            ErrorKind::TrailingData => "data after the value",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Error {
    pub kind: ErrorKind,
    /// 1-based.
    pub line: usize,
    /// 1-based, in bytes.
    pub col: usize,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "{} at line {} column {}",
            self.kind.message(),
            self.line,
            self.col
        )
    }
}

/// The most digits (and the largest scale) of a number, as `data`'s decimals.
const MAX_DIGITS: i64 = 38;

struct P<'a> {
    s: &'a [u8],
    i: usize,
    max_depth: usize,
}

impl P<'_> {
    fn err<T>(&self, kind: ErrorKind, at: usize) -> Result<T, Error> {
        let before = &self.s[..at.min(self.s.len())];
        let line = 1 + before.iter().filter(|&&b| b == b'\n').count();
        let col = 1 + before.iter().rev().take_while(|&&b| b != b'\n').count();
        Err(Error { kind, line, col })
    }

    fn room<T>(&self, r: Result<T, NoMemory>) -> Result<T, Error> {
        match r {
            Ok(v) => Ok(v),
            Err(NoMemory) => self.err(ErrorKind::NoMemory, self.i),
        }
    }

    fn ws(&mut self) {
        while matches!(self.s.get(self.i), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.i += 1;
        }
    }

    fn value(&mut self, depth: usize) -> Result<Json, Error> {
        self.ws();
        let Some(&c) = self.s.get(self.i) else {
            return self.err(ErrorKind::UnexpectedEnd, self.i);
        };
        match c {
            b'{' => self.object(depth),
            b'[' => self.array(depth),
            b'"' => Ok(Json::Str(self.string()?)),
            b't' => self.word(b"true", Json::Bool(true)),
            b'f' => self.word(b"false", Json::Bool(false)),
            b'n' => self.word(b"null", Json::Null),
            b'-' | b'0'..=b'9' => self.number(),
            _ => self.err(ErrorKind::Unexpected, self.i),
        }
    }

    fn word(&mut self, w: &[u8], v: Json) -> Result<Json, Error> {
        for (k, &b) in w.iter().enumerate() {
            match self.s.get(self.i + k) {
                Some(&x) if x == b => {}
                Some(_) => return self.err(ErrorKind::Unexpected, self.i + k),
                None => return self.err(ErrorKind::UnexpectedEnd, self.i + k),
            }
        }
        self.i += w.len();
        Ok(v)
    }

    fn digits(&mut self) -> usize {
        let at = self.i;
        while self.s.get(self.i).is_some_and(u8::is_ascii_digit) {
            self.i += 1;
        }
        self.i - at
    }

    fn number(&mut self) -> Result<Json, Error> {
        let start = self.i;
        while matches!(
            self.s.get(self.i),
            Some(b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')
        ) {
            self.i += 1;
        }
        let end = self.i;
        let token = &self.s[start..end];
        match number(token) {
            Ok(v) => Ok(v),
            Err(kind) => self.err(kind, start),
        }
    }

    fn hex4(&mut self) -> Result<u32, Error> {
        let mut v = 0u32;
        for _ in 0..4 {
            let Some(&c) = self.s.get(self.i) else {
                return self.err(ErrorKind::UnexpectedEnd, self.i);
            };
            let Some(d) = char::from(c).to_digit(16) else {
                return self.err(ErrorKind::BadEscape, self.i);
            };
            v = v * 16 + d;
            self.i += 1;
        }
        Ok(v)
    }

    fn string(&mut self) -> Result<FString, Error> {
        self.i += 1; // the opening quote
        let mut out = FString::new();
        loop {
            let start = self.i;
            while let Some(&c) = self.s.get(self.i) {
                if c == b'"' || c == b'\\' || c < 0x20 {
                    break;
                }
                self.i += 1;
            }
            if self.i > start {
                match core::str::from_utf8(&self.s[start..self.i]) {
                    Ok(t) => {
                        let r = out.try_push_str(t);
                        self.room(r)?;
                    }
                    Err(e) => return self.err(ErrorKind::InvalidUtf8, start + e.valid_up_to()),
                }
            }
            let Some(&c) = self.s.get(self.i) else {
                return self.err(ErrorKind::UnexpectedEnd, self.i);
            };
            match c {
                b'"' => {
                    self.i += 1;
                    return Ok(out);
                }
                b'\\' => {
                    let ch = self.escape()?;
                    let r = out.try_push(ch);
                    self.room(r)?;
                }
                _ => return self.err(ErrorKind::ControlInString, self.i),
            }
        }
    }

    /// The character of the escape at `self.i` (a backslash).
    fn escape(&mut self) -> Result<char, Error> {
        let esc_at = self.i;
        self.i += 1;
        let Some(&e) = self.s.get(self.i) else {
            return self.err(ErrorKind::UnexpectedEnd, self.i);
        };
        self.i += 1;
        Ok(match e {
            b'"' => '"',
            b'\\' => '\\',
            b'/' => '/',
            b'b' => '\u{8}',
            b'f' => '\u{c}',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'u' => {
                let hi = self.hex4()?;
                match hi {
                    0xD800..=0xDBFF => {
                        if self.s.get(self.i) != Some(&b'\\')
                            || self.s.get(self.i + 1) != Some(&b'u')
                        {
                            return self.err(ErrorKind::LoneSurrogate, esc_at);
                        }
                        self.i += 2;
                        let lo = self.hex4()?;
                        if !(0xDC00..=0xDFFF).contains(&lo) {
                            return self.err(ErrorKind::LoneSurrogate, esc_at);
                        }
                        let cp = 0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00);
                        char::from_u32(cp).unwrap_or('\u{fffd}')
                    }
                    0xDC00..=0xDFFF => return self.err(ErrorKind::LoneSurrogate, esc_at),
                    _ => char::from_u32(hi).unwrap_or('\u{fffd}'),
                }
            }
            _ => return self.err(ErrorKind::BadEscape, self.i - 1),
        })
    }

    fn array(&mut self, depth: usize) -> Result<Json, Error> {
        if depth >= self.max_depth {
            return self.err(ErrorKind::TooDeep, self.i);
        }
        self.i += 1;
        let mut items = FVec::new();
        self.ws();
        if self.s.get(self.i) == Some(&b']') {
            self.i += 1;
            return Ok(Json::List(items));
        }
        loop {
            let v = self.value(depth + 1)?;
            let r = items.try_push(v);
            self.room(r)?;
            self.ws();
            match self.s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    return Ok(Json::List(items));
                }
                Some(_) => return self.err(ErrorKind::Unexpected, self.i),
                None => return self.err(ErrorKind::UnexpectedEnd, self.i),
            }
        }
    }

    fn object(&mut self, depth: usize) -> Result<Json, Error> {
        if depth >= self.max_depth {
            return self.err(ErrorKind::TooDeep, self.i);
        }
        self.i += 1;
        let mut map: FVec<(FString, Json)> = FVec::new();
        self.ws();
        if self.s.get(self.i) == Some(&b'}') {
            self.i += 1;
            return Ok(Json::Map(map));
        }
        loop {
            self.ws();
            match self.s.get(self.i) {
                Some(b'"') => {}
                Some(_) => return self.err(ErrorKind::Unexpected, self.i),
                None => return self.err(ErrorKind::UnexpectedEnd, self.i),
            }
            let key_at = self.i;
            let key = self.string()?;
            self.ws();
            match self.s.get(self.i) {
                Some(b':') => self.i += 1,
                Some(_) => return self.err(ErrorKind::Unexpected, self.i),
                None => return self.err(ErrorKind::UnexpectedEnd, self.i),
            }
            let v = self.value(depth + 1)?;
            if map.iter().any(|(k, _)| *k == key) {
                return self.err(ErrorKind::DuplicateKey, key_at);
            }
            let r = map.try_push((key, v));
            self.room(r)?;
            self.ws();
            match self.s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    return Ok(Json::Map(map));
                }
                Some(_) => return self.err(ErrorKind::Unexpected, self.i),
                None => return self.err(ErrorKind::UnexpectedEnd, self.i),
            }
        }
    }
}

/// The value of a number token: the whole of `s` must be `-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][+-]?[0-9]+)?`, exact within [`MAX_DIGITS`].
fn number(s: &[u8]) -> Result<Json, ErrorKind> {
    let mut p = P {
        s,
        i: 0,
        max_depth: 0,
    };
    let neg = s.first() == Some(&b'-');
    if neg {
        p.i = 1;
    }
    let int_start = p.i;
    match s.get(p.i) {
        Some(b'0') => p.i += 1,
        Some(b'1'..=b'9') => {
            p.digits();
        }
        _ => return Err(ErrorKind::BadNumber),
    }
    let int = &s[int_start..p.i];
    let mut frac: &[u8] = &[];
    if s.get(p.i) == Some(&b'.') {
        p.i += 1;
        let at = p.i;
        if p.digits() == 0 {
            return Err(ErrorKind::BadNumber);
        }
        frac = &s[at..p.i];
    }
    let mut exp: i64 = 0;
    if matches!(s.get(p.i), Some(b'e' | b'E')) {
        p.i += 1;
        let eneg = s.get(p.i) == Some(&b'-');
        if matches!(s.get(p.i), Some(b'-' | b'+')) {
            p.i += 1;
        }
        let at = p.i;
        while let Some(d) = s.get(p.i).filter(|c| c.is_ascii_digit()) {
            exp = (exp * 10 + i64::from(d - b'0')).min(1_000_000);
            p.i += 1;
        }
        if p.i == at {
            return Err(ErrorKind::BadNumber);
        }
        if eneg {
            exp = -exp;
        }
    }
    if p.i != s.len() {
        return Err(ErrorKind::BadNumber);
    }
    // the digits without the point, leading and trailing zeros dropped (each trailing zero lowers the scale)
    let all = || {
        int.iter()
            .chain(frac.iter())
            .copied()
            .skip_while(|&d| d == b'0')
    };
    let total = all().count() as i64;
    let significant = all()
        .enumerate()
        .filter(|&(_, d)| d != b'0')
        .last()
        .map_or(0, |(i, _)| i as i64 + 1);
    if significant == 0 {
        return Ok(Json::Int(0));
    }
    if significant > MAX_DIGITS {
        return Err(ErrorKind::NumberTooPrecise);
    }
    let mut scale = frac.len() as i64 - exp - (total - significant);
    let mut mant: i128 = 0;
    for d in all().take(significant as usize) {
        mant = mant * 10 + i128::from(d - b'0');
    }
    if scale < 0 {
        if significant - scale > MAX_DIGITS {
            return Err(ErrorKind::NumberTooPrecise);
        }
        mant *= 10i128.pow((-scale) as u32);
        scale = 0;
    }
    if scale > MAX_DIGITS {
        return Err(ErrorKind::NumberTooPrecise);
    }
    if neg {
        mant = -mant;
    }
    Ok(match i64::try_from(mant) {
        Ok(i) if scale == 0 => Json::Int(i),
        _ => Json::Other,
    })
}

/// Parse one JSON document; lists and objects nest at most `max_depth` deep.
pub fn parse(input: &[u8], max_depth: usize) -> Result<Json, Error> {
    let mut p = P {
        s: input,
        i: 0,
        max_depth,
    };
    let v = p.value(0)?;
    p.ws();
    if p.i != input.len() {
        return p.err(ErrorKind::TrailingData, p.i);
    }
    Ok(v)
}
