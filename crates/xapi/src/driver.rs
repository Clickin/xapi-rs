//! What the original XPLATFORM and Nexacro drivers write and read.
//!
//! The drivers convert every scalar through Java's `StringTypeConverter` and
//! print the result with the Java `toString` forms. The functions here
//! reproduce that conversion, and the writers produce the drivers' bytes for
//! each format: the XML, JSON, SSV and PlatformBinary encoders of this crate
//! all go through them.
//!
//! Rows are written in the drivers' saveType ALL layout: live rows in order,
//! then deleted rows; an updated row is written over its original row (an
//! empty one when it has none), and a cell the updated row leaves out keeps
//! the original value. Other rows are written without an original row.

use std::{borrow::Cow, fmt::Write as _, io::Write};

use base64::{engine::general_purpose::STANDARD, Engine};

use crate::{
    EncodeError, Error, FieldSchema, Format, RawDataset, RawDocument, RawValue, Result, RowType,
    WireType, XapiField, XapiRoot, XapiRow,
};

// ------------------------------------------------------------------- types

/// Upper-cases a type name; a missing type is `STRING`.
pub fn type_name(data_type: &str) -> String {
    if data_type.is_empty() {
        "STRING".to_owned()
    } else {
        data_type.to_ascii_uppercase()
    }
}

/// Whether the type holds bytes (`BLOB`, `FILE`).
pub fn is_blob(data_type: &str) -> bool {
    matches!(type_name(data_type).as_str(), "BLOB" | "FILE")
}

/// Whether the type holds text (`STRING`, `CHAR`, `BLOB`, `FILE`).
pub fn is_text(data_type: &str) -> bool {
    matches!(
        type_name(data_type).as_str(),
        "STRING" | "CHAR" | "BLOB" | "FILE"
    )
}

/// The type name the drivers put on the wire.
pub fn wire_type(data_type: &str) -> String {
    let name = type_name(data_type);
    known_type(&name).map_or_else(|| name.to_ascii_lowercase(), str::to_owned)
}

fn known_type(name: &str) -> Option<&'static str> {
    Some(match name {
        "BOOLEAN" | "SHORT" | "USHORT" | "INT" | "UINT" => "int",
        "LONG" | "ULONG" | "DECIMAL" | "BIGDECIMAL" => "bigdecimal",
        "FLOAT" | "DOUBLE" => "float",
        "FILE" | "BLOB" => "blob",
        "STRING" | "CHAR" => "string",
        "DATE" => "date",
        "TIME" => "time",
        "DATETIME" => "datetime",
        _ => return None,
    })
}

/// The column size the XML, JSON and PlatformBinary writers use when none is set.
pub fn default_size(data_type: &str) -> u32 {
    canonical_size(&type_name(data_type))
}

fn canonical_size(data_type: &str) -> u32 {
    match data_type {
        "SHORT" | "USHORT" | "INT" | "UINT" | "FLOAT" => 4,
        "LONG" | "ULONG" | "DOUBLE" => 8,
        "DECIMAL" | "BIGDECIMAL" => 16,
        "BOOLEAN" => 2,
        "DATE" => 6,
        "TIME" => 9,
        "DATETIME" => 17,
        "FILE" | "BLOB" => 256,
        _ => 32,
    }
}

/// The column size the SSV writer uses when none is set.
pub fn ssv_default_size(data_type: &str) -> u32 {
    match type_name(data_type).as_str() {
        "CHAR" => 1,
        "STRING" => 32,
        "SHORT" | "USHORT" | "BOOLEAN" => 2,
        "INT" | "UINT" | "FLOAT" => 4,
        "LONG" | "ULONG" | "DOUBLE" => 8,
        "DECIMAL" | "BIGDECIMAL" => 16,
        "DATE" => 6,
        "TIME" => 9,
        "DATETIME" => 17,
        "BLOB" | "FILE" => 256,
        _ => 0,
    }
}

// ------------------------------------------------------------- conversions

/// The values the drivers read as true.
pub fn is_true(value: &str) -> bool {
    matches!(
        value,
        "true" | "True" | "TRUE" | "yes" | "Yes" | "YES" | "y" | "Y" | "on" | "On" | "ON" | "1"
    )
}

/// Converts a value before it is written: the lexical the drivers write for a
/// cell or parameter of the type. `None` where the driver holds null (an
/// invalid BIGDECIMAL or date). An empty value stays empty.
pub fn encode(data_type: &str, lexical: &str) -> Option<String> {
    if lexical.is_empty() {
        return Some(String::new());
    }
    encode_value(&type_name(data_type), lexical)
}

fn encode_value(name: &str, lexical: &str) -> Option<String> {
    Some(match name {
        "BOOLEAN" => (if is_true(lexical) { "1" } else { "0" }).to_owned(),
        "SHORT" | "USHORT" | "INT" | "UINT" => java_integer(lexical, 32),
        "LONG" | "ULONG" => java_integer(lexical, 64),
        "FLOAT" => java_floating(lexical, 32),
        "DOUBLE" => java_floating(lexical, 64),
        "DECIMAL" | "BIGDECIMAL" => return java_big_decimal(lexical),
        "DATE" | "TIME" | "DATETIME" => return java_date_lexical(lexical, name),
        _ => lexical.to_owned(),
    })
}

/// Converts a decoded wire value as the drivers' typed setters do; the type
/// is the wire type. An empty number reads as zero, an empty BIGDECIMAL or
/// date as null, an empty BOOLEAN as false. BOOLEAN reads as `true`/`false`,
/// FLOAT as a double. BLOB text must be base64; other text reads as null.
pub fn decode(data_type: &str, lexical: &str) -> Option<String> {
    let name = type_name(data_type);
    match name.as_str() {
        "CHAR" | "SHORT" | "USHORT" | "INT" | "UINT" => Some(java_integer(lexical, 32)),
        "LONG" | "ULONG" => Some(java_integer(lexical, 64)),
        "FLOAT" | "DOUBLE" => Some(java_floating(lexical, 64)),
        "BIGDECIMAL" => java_big_decimal(lexical),
        "DATE" | "TIME" | "DATETIME" => java_date_lexical(lexical, &name),
        "BOOLEAN" => Some((if is_true(lexical) { "true" } else { "false" }).to_owned()),
        "BLOB" | "FILE" => {
            if lexical.is_empty() || STANDARD.decode(lexical).is_ok() {
                Some(lexical.to_owned())
            } else {
                None
            }
        }
        _ => Some(lexical.to_owned()),
    }
}

/// The text a BLOB parameter holds after a driver reads it from a text
/// format: the base64 of the bytes of the wire text itself.
pub fn text_blob(text: &str) -> String {
    if text.is_empty() {
        String::new()
    } else {
        STANDARD.encode(text.as_bytes())
    }
}

fn trim_java(value: &str) -> &str {
    value.trim_matches(|c: char| c <= ' ')
}

/// `StringTypeConverter.needTrim`: trims only when the value starts or ends
/// with a space, and then like `String.trim`.
fn trim_if_space(value: &str) -> &str {
    if value.starts_with(' ') || value.ends_with(' ') {
        trim_java(value)
    } else {
        value
    }
}

fn without_commas(value: &str) -> Cow<'_, str> {
    if value.contains(',') {
        Cow::Owned(value.replace(',', ""))
    } else {
        Cow::Borrowed(value)
    }
}

fn signed_digits(value: &str, digit: fn(u8) -> bool) -> bool {
    let body = value.strip_prefix(['+', '-']).unwrap_or(value);
    !body.is_empty() && body.bytes().all(digit)
}

/// `StringTypeConverter.toInt` (32 bits) or `toLong` (64 bits) as a decimal string.
pub fn java_integer(value: &str, bits: u32) -> String {
    if value.is_empty() {
        return "0".to_owned();
    }
    if value.len() <= 9 && !value.starts_with('0') && value.bytes().all(|b| b.is_ascii_digit()) {
        return value.to_owned();
    }
    let value = without_commas(trim_if_space(value));
    if !value.contains('.') {
        if bits == 32 && (value.starts_with("0x") || value.starts_with("0X")) {
            let hex = &value[2..];
            if !signed_digits(hex, |b| b.is_ascii_hexdigit()) {
                return "0".to_owned();
            }
            return i32::from_str_radix(hex, 16)
                .map(|n| n.to_string())
                .unwrap_or_else(|_| "0".to_owned());
        }
        if !signed_digits(&value, |b| b.is_ascii_digit()) {
            return "0".to_owned();
        }
        return if bits == 32 {
            value.parse::<i32>().map(|n| n.to_string())
        } else {
            value.parse::<i64>().map(|n| n.to_string())
        }
        .unwrap_or_else(|_| "0".to_owned());
    }
    let Some(decimal) = JavaDecimal::parse(&value) else {
        return "0".to_owned();
    };
    // BigDecimal.intValue/longValue: truncate toward zero, keep the low bits.
    let digits = decimal.digits.as_bytes();
    let (integer, zeros): (&[u8], u64) = if decimal.scale > 0 {
        let keep = digits.len() as i64 - decimal.scale;
        if keep <= 0 {
            (&[][..], 0)
        } else {
            (&digits[..keep as usize], 0)
        }
    } else {
        (digits, decimal.scale.unsigned_abs())
    };
    let mut low: u64 = 0;
    for digit in integer {
        low = low.wrapping_mul(10).wrapping_add(u64::from(digit - b'0'));
    }
    // 10^64 is a multiple of 2^64, so more zeros leave no low bits.
    if zeros >= 64 {
        low = 0;
    } else {
        for _ in 0..zeros {
            low = low.wrapping_mul(10);
        }
    }
    if decimal.negative {
        low = low.wrapping_neg();
    }
    if bits == 32 {
        (low as u32 as i32).to_string()
    } else {
        (low as i64).to_string()
    }
}

/// The `BigDecimal(String)` grammar: an unscaled digit string and a scale.
struct JavaDecimal {
    negative: bool,
    /// Digits without the sign, possibly with leading zeros.
    digits: String,
    scale: i64,
}

impl JavaDecimal {
    fn parse(value: &str) -> Option<Self> {
        let (negative, body) = match value.as_bytes().first() {
            Some(b'-') => (true, &value[1..]),
            Some(b'+') => (false, &value[1..]),
            _ => (false, value),
        };
        let (mantissa, exponent) = match body.find(['e', 'E']) {
            Some(index) => {
                let exponent = &body[index + 1..];
                if !signed_digits(exponent, |b| b.is_ascii_digit()) {
                    return None;
                }
                let exponent = exponent.strip_prefix('+').unwrap_or(exponent);
                (&body[..index], exponent.parse::<i64>().ok()?)
            }
            None => (body, 0),
        };
        let (integer, fraction) = match mantissa.split_once('.') {
            Some((integer, fraction)) => (integer, fraction),
            None => (mantissa, ""),
        };
        if integer.is_empty() && fraction.is_empty()
            || !integer.bytes().all(|b| b.is_ascii_digit())
            || !fraction.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        Some(Self {
            negative,
            digits: format!("{integer}{fraction}"),
            scale: (fraction.len() as i64).checked_sub(exponent)?,
        })
    }
}

/// `StringTypeConverter.toBigDecimal` followed by `BigDecimal.toString`;
/// `None` where the driver yields null.
pub fn java_big_decimal(value: &str) -> Option<String> {
    if value.is_empty() {
        return None;
    }
    let decimal = JavaDecimal::parse(&without_commas(value))?;
    let digits = decimal.digits.trim_start_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    let sign = if decimal.negative && digits != "0" {
        "-"
    } else {
        ""
    };
    let scale = decimal.scale;
    let length = digits.len() as i64;
    let adjusted = -scale + length - 1;
    if scale == 0 {
        return Some(format!("{sign}{digits}"));
    }
    if scale > 0 && adjusted >= -6 {
        if length <= scale {
            let zeros = "0".repeat((scale - length) as usize);
            return Some(format!("{sign}0.{zeros}{digits}"));
        }
        let point = (length - scale) as usize;
        return Some(format!("{sign}{}.{}", &digits[..point], &digits[point..]));
    }
    let mut out = format!("{sign}{}", &digits[..1]);
    if digits.len() > 1 {
        out.push('.');
        out.push_str(&digits[1..]);
    }
    out.push('E');
    if adjusted >= 0 {
        out.push('+');
    }
    out.push_str(&adjusted.to_string());
    Some(out)
}

/// Java's decimal floating literal: digits with an optional point, an
/// optional exponent and an optional `f`/`d` suffix, or NaN/Infinity.
fn is_java_double(value: &str) -> bool {
    let body = value.strip_prefix(['+', '-']).unwrap_or(value);
    if body == "NaN" || body == "Infinity" {
        return true;
    }
    let body = body.strip_suffix(['f', 'F', 'd', 'D']).unwrap_or(body);
    let (mantissa, exponent) = match body.find(['e', 'E']) {
        Some(index) => (&body[..index], Some(&body[index + 1..])),
        None => (body, None),
    };
    if let Some(exponent) = exponent {
        if !signed_digits(exponent, |b| b.is_ascii_digit()) {
            return false;
        }
    }
    let (integer, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    !(integer.is_empty() && fraction.is_empty())
        && integer.bytes().all(|b| b.is_ascii_digit())
        && fraction.bytes().all(|b| b.is_ascii_digit())
}

/// Java's hexadecimal floating literal (`0x1.8p1`), as a value.
fn java_hex_double(value: &str) -> Option<f64> {
    let (negative, body) = match value.as_bytes().first() {
        Some(b'-') => (true, &value[1..]),
        Some(b'+') => (false, &value[1..]),
        _ => (false, value),
    };
    let body = body
        .strip_prefix("0x")
        .or_else(|| body.strip_prefix("0X"))?;
    let body = body.strip_suffix(['f', 'F', 'd', 'D']).unwrap_or(body);
    let index = body.find(['p', 'P'])?;
    let (mantissa, exponent) = (&body[..index], &body[index + 1..]);
    if !signed_digits(exponent, |b| b.is_ascii_digit()) {
        return None;
    }
    let (integer, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if integer.is_empty() && fraction.is_empty()
        || !integer.bytes().all(|b| b.is_ascii_hexdigit())
        || !fraction.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    let mut x = 0f64;
    for digit in integer.chars().chain(fraction.chars()) {
        x = x * 16.0 + f64::from(digit.to_digit(16)?);
    }
    let exponent = exponent
        .strip_prefix('+')
        .unwrap_or(exponent)
        .parse::<i64>()
        .unwrap_or(i64::MAX)
        .saturating_sub(4 * fraction.len() as i64)
        .clamp(-2200, 2200) as i32;
    let x = x * 2f64.powi(exponent);
    Some(if negative { -x } else { x })
}

/// `StringTypeConverter.toDouble` (64 bits) or `toFloat` (32 bits) followed by
/// `Double.toString` or `Float.toString`.
pub fn java_floating(value: &str, bits: u32) -> String {
    let value = without_commas(value);
    let value = trim_java(&value);
    let x = if is_java_double(value) {
        let text = value.trim_end_matches(['f', 'F', 'd', 'D']);
        if text.ends_with("Infinity") {
            if text.starts_with('-') {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            }
        } else if text.ends_with("NaN") {
            f64::NAN
        } else {
            let parsed = if bits == 32 {
                text.parse::<f32>().map(f64::from)
            } else {
                text.parse::<f64>()
            };
            parsed.unwrap_or(0.0)
        }
    } else if let Some(x) = java_hex_double(value) {
        if bits == 32 {
            f64::from(x as f32)
        } else {
            x
        }
    } else {
        0.0
    };
    java_float_string(x, bits)
}

/// `Double.toString` (64 bits) or `Float.toString` (32 bits) as JDK 19 and
/// later print them: the shortest digits that read back as the same value.
pub fn java_float_string(x: f64, bits: u32) -> String {
    if x.is_nan() {
        return "NaN".to_owned();
    }
    if x.is_infinite() {
        return (if x > 0.0 { "Infinity" } else { "-Infinity" }).to_owned();
    }
    if x == 0.0 {
        return (if x.is_sign_negative() { "-0.0" } else { "0.0" }).to_owned();
    }
    let sign = if x < 0.0 { "-" } else { "" };
    let x = x.abs();
    let scientific = if bits == 32 {
        format!("{:e}", x as f32)
    } else {
        format!("{x:e}")
    };
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let digits = mantissa.replacen('.', "", 1);
    if (1e-3..1e7).contains(&x) {
        if exponent >= 0 {
            let whole = exponent as usize + 1;
            if digits.len() <= whole {
                return format!("{sign}{digits}{}.0", "0".repeat(whole - digits.len()));
            }
            return format!("{sign}{}.{}", &digits[..whole], &digits[whole..]);
        }
        return format!("{sign}0.{}{digits}", "0".repeat((-exponent - 1) as usize));
    }
    let rest = if digits.len() > 1 { &digits[1..] } else { "0" };
    format!("{sign}{}.{rest}E{exponent}", &digits[..1])
}

// ------------------------------------------------------------------- dates

const DAY_MILLIS: i64 = 86_400_000;

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let doe = days - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// A lenient calendar date as epoch milliseconds (UTC): out-of-range fields
/// carry into the next larger field.
fn lenient(fields: [i64; 7]) -> i64 {
    let [year, month, day, hour, minute, second, millis] = fields;
    let month = month - 1;
    let days = days_from_civil(year + month.div_euclid(12), month.rem_euclid(12) + 1, 1) + day - 1;
    days * DAY_MILLIS + ((hour * 60 + minute) * 60 + second) * 1000 + millis
}

/// `StringTypeConverter.toDate`/`toTime`/`toDateTime` as epoch milliseconds
/// (UTC): the length picks the layout (17 `yyyyMMddHHmmssSSS`, 14
/// `yyyyMMddHHmmss`, 8 `yyyyMMdd`, 9 `HHmmssSSS`, 6 `HHmmss`), each field is
/// read as `(char - '0')` arithmetic and overflow is normalized leniently.
/// DATE drops the time and TIME moves to 1970-01-01; a time-only value read
/// as DATE or DATETIME is put on 1970-01-01. `None` for any other length.
pub fn java_date(value: &str, data_type: &str) -> Option<i64> {
    let units: Vec<u16> = value.encode_utf16().collect();
    let field = |offset: usize, length: usize| {
        units[offset..offset + length]
            .iter()
            .fold(0i64, |n, unit| n * 10 + i64::from(*unit) - i64::from(b'0'))
    };
    let fields = match units.len() {
        17 => [
            field(0, 4),
            field(4, 2),
            field(6, 2),
            field(8, 2),
            field(10, 2),
            field(12, 2),
            field(14, 3),
        ],
        14 => [
            field(0, 4),
            field(4, 2),
            field(6, 2),
            field(8, 2),
            field(10, 2),
            field(12, 2),
            0,
        ],
        8 => [field(0, 4), field(4, 2), field(6, 2), 0, 0, 0, 0],
        9 => [
            1970,
            1,
            1,
            field(0, 2),
            field(2, 2),
            field(4, 2),
            field(6, 3),
        ],
        6 => [1970, 1, 1, field(0, 2), field(2, 2), field(4, 2), 0],
        _ => return None,
    };
    let millis = lenient(fields);
    Some(match type_name(data_type).as_str() {
        "DATE" => millis.div_euclid(DAY_MILLIS) * DAY_MILLIS,
        "TIME" => millis.rem_euclid(DAY_MILLIS),
        _ => millis,
    })
}

fn date_parts(millis: i64) -> (i64, i64, i64, i64, i64, i64, i64) {
    let (year, month, day) = civil_from_days(millis.div_euclid(DAY_MILLIS));
    let clock = millis.rem_euclid(DAY_MILLIS);
    (
        year,
        month,
        day,
        clock / 3_600_000,
        clock / 60_000 % 60,
        clock / 1000 % 60,
        clock % 1000,
    )
}

/// Formats epoch milliseconds like the drivers' `DatetimeFormat` for the
/// type; the year is padded to four digits and never cut.
pub fn format_date(millis: i64, data_type: &str) -> String {
    let (year, month, day, hour, minute, second, ms) = date_parts(millis);
    match type_name(data_type).as_str() {
        "DATE" => format!("{year:04}{month:02}{day:02}"),
        "TIME" => format!("{hour:02}{minute:02}{second:02}{ms:03}"),
        _ => format!("{year:04}{month:02}{day:02}{hour:02}{minute:02}{second:02}{ms:03}"),
    }
}

/// The driver lexical of a date value, or `None` where the driver yields null.
pub fn java_date_lexical(value: &str, data_type: &str) -> Option<String> {
    java_date(value, data_type).map(|millis| format_date(millis, data_type))
}

/// Epoch milliseconds (UTC) of a date lexical as PlatformBinary carries it,
/// or `None` when the lexical is not a date. A year longer than four digits
/// is accepted in the normalized form.
pub fn epoch_millis(lexical: &str, data_type: &str) -> Option<i64> {
    long_year_date(lexical, data_type).or_else(|| java_date(lexical, data_type))
}

fn long_year_date(value: &str, data_type: &str) -> Option<i64> {
    let tail = match type_name(data_type).as_str() {
        "TIME" => return None,
        "DATE" => 4,
        _ => 13,
    };
    if value.len() <= tail + 4 || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let year = i64::from(value[..value.len() - tail].parse::<i32>().ok()?);
    let rest = &value[value.len() - tail..];
    let n = |from: usize, to: usize| rest[from..to].parse::<i64>().unwrap_or(0);
    Some(if tail == 4 {
        lenient([year, n(0, 2), n(2, 4), 0, 0, 0, 0])
    } else {
        lenient([
            year,
            n(0, 2),
            n(2, 4),
            n(4, 6),
            n(6, 8),
            n(8, 10),
            n(10, 13),
        ])
    })
}

/// The lexical of a PlatformBinary date (epoch milliseconds, UTC) read as the type.
pub fn format_epoch(millis: f64, data_type: &str) -> String {
    let (year, month, day, hour, minute, second, ms) = date_parts(millis as i64);
    let year = if year < 0 {
        format!("-{:04}", -year)
    } else {
        format!("{year:04}")
    };
    let date = format!("{year}{month:02}{day:02}");
    let clock = format!("{hour:02}{minute:02}{second:02}{ms:03}");
    match type_name(data_type).as_str() {
        "DATE" => date,
        "TIME" => clock,
        _ => date + &clock,
    }
}

// -------------------------------------------------------------------- rows

/// A value as the writers see it: missing, null, or a lexical (`""` is empty).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Cell<'a> {
    Missing,
    Null,
    Value(Cow<'a, str>),
}

impl<'a> Cell<'a> {
    fn of(value: &'a RawValue) -> Self {
        match value {
            RawValue::Missing => Self::Missing,
            RawValue::Null => Self::Null,
            RawValue::Text(text) => Self::Value(Cow::Borrowed(text)),
            RawValue::Bytes(bytes) => Self::Value(Cow::Owned(STANDARD.encode(bytes))),
        }
    }

    /// Converted to the type as the drivers convert a written value.
    fn encoded(self, data_type: &str) -> Self {
        match self {
            Self::Value(text)
                if text.is_empty() || matches!(data_type, "STRING" | "CHAR" | "BLOB" | "FILE") =>
            {
                Self::Value(text)
            }
            Self::Value(text) if data_type == "BOOLEAN" => Self::Value(if is_true(&text) {
                "1".into()
            } else {
                "0".into()
            }),
            Self::Value(text) => {
                encode_value(data_type, &text).map_or(Self::Null, |v| Self::Value(v.into()))
            }
            other => other,
        }
    }

    fn lexical(&self) -> Option<&str> {
        match self {
            Self::Value(text) => Some(text),
            _ => None,
        }
    }
}

type Fields = [(String, RawValue)];

#[derive(Clone, Copy)]
struct Values<'a> {
    ordered: bool,
    base: &'a Fields,
    updates: &'a Fields,
}

impl<'a> Values<'a> {
    fn cells(
        self,
        dataset: &'a RawDataset,
    ) -> impl Iterator<Item = (&'a str, &'static str, &'a RawValue)> {
        dataset
            .columns
            .iter()
            .enumerate()
            .map(move |(index, (id, wire))| {
                let value = if self.ordered {
                    &self.base[index].1
                } else {
                    self.get(id)
                };
                (id.as_str(), wire.as_str(), value)
            })
    }

    fn get(self, id: &str) -> &'a RawValue {
        // The last update wins, including explicit Missing and Null.
        self.updates
            .iter()
            .rev()
            .find(|(key, _)| key == id)
            .map_or_else(|| crate::raw_get(self.base, id), |(_, value)| value)
    }
}

struct Row<'a> {
    row_type: RowType,
    values: Values<'a>,
    original: Option<Values<'a>>,
}

fn driver_rows(dataset: &RawDataset) -> impl Iterator<Item = Row<'_>> {
    // Only unique columns can use positional access without changing duplicate-key semantics.
    let mut seen = std::collections::HashSet::new();
    let unique = dataset.columns.iter().all(|(id, _)| seen.insert(id));
    let is_ordered = move |base: &Fields| {
        unique
            && base.len() == dataset.columns.len()
            && base
                .iter()
                .zip(&dataset.columns)
                .all(|((id, _), (column, _))| id == column)
    };
    let live = dataset
        .rows
        .iter()
        .filter(|r| !matches!(r.row_type, RowType::Original | RowType::Delete));
    let removed = dataset
        .rows
        .iter()
        .filter(|r| r.row_type == RowType::Delete);
    live.chain(removed).map(move |row| {
        let original = (row.row_type == RowType::Update).then(|| {
            let base = row.original.as_deref().unwrap_or_default();
            Values {
                ordered: is_ordered(base),
                base,
                updates: &[],
            }
        });
        let ordered = is_ordered(&row.values);
        let values = match original {
            Some(old) if !ordered => Values {
                ordered: false,
                updates: &row.values,
                ..old
            },
            _ => Values {
                ordered,
                base: &row.values,
                updates: &[],
            },
        };
        Row {
            row_type: row.row_type,
            values,
            original,
        }
    })
}

// --------------------------------------------------------------- document

fn parameter_type(document: &RawDocument, index: usize) -> String {
    type_name(
        document
            .parameter_wires
            .get(index)
            .and_then(Option::as_deref)
            .unwrap_or("STRING"),
    )
}

fn column_size(sizes: &[Option<String>], index: usize, fallback: u32) -> String {
    sizes
        .get(index)
        .and_then(Option::as_deref)
        .filter(|size| !size.is_empty())
        .map_or_else(|| fallback.to_string(), str::to_owned)
}

fn encode_error(message: impl Into<String>) -> Error {
    Error::from(EncodeError::Message(message.into()))
}

/// The text of a parameter or cell in XML and JSON, or `None` when the
/// drivers write no value. An unset BOOLEAN is written as 0, an empty number
/// as its zero.
fn scalar_text<'a>(data_type: &str, cell: Cell<'a>) -> Option<Cow<'a, str>> {
    match cell {
        Cell::Value(text)
            if !text.is_empty() || matches!(data_type, "STRING" | "CHAR" | "FILE" | "BLOB") =>
        {
            Some(text)
        }
        _ if data_type == "BOOLEAN" => Some("0".into()),
        _ => None,
    }
}

/// The value of a constant column in the text formats: as given, except that
/// a BOOLEAN constant is always 1 or 0 (null and empty as 0).
fn const_text<'a>(data_type: &str, cell: Cell<'a>) -> Option<Cow<'a, str>> {
    if data_type == "BOOLEAN" && cell != Cell::Missing {
        let truth = cell.lexical().is_some_and(is_true);
        return Some((if truth { "1" } else { "0" }).into());
    }
    match cell {
        Cell::Value(text) => Some(text),
        _ => None,
    }
}

// --------------------------------------------------------------------- XML

/// Appends one XML document, rolling back the append on a conversion error.
/// Clear the string between documents to reuse its capacity.
pub fn encode_xml_into<T: XapiRoot>(out: &mut String, value: &T, xplatform: bool) -> Result<()> {
    let mark = out.len();
    let result = encode_xml(out, None, value, xplatform);
    if result.is_err() {
        out.truncate(mark);
    }
    result
}

/// Writes complete rows in batches. A later error can leave partial XML in
/// the writer. Tracked, constant and manually implemented rows use the
/// buffered compatibility path. The caller owns flushing the writer.
pub fn stream_xml<T: XapiRoot, W: Write>(mut writer: W, value: &T, xplatform: bool) -> Result<()> {
    let mut out = String::with_capacity(8192);
    encode_xml(&mut out, Some(&mut writer), value, xplatform)?;
    writer.write_all(out.as_bytes())?;
    Ok(())
}

fn encode_xml<'a, T: XapiRoot>(
    out: &'a mut String,
    writer: Option<&'a mut dyn Write>,
    value: &T,
    xplatform: bool,
) -> Result<()> {
    let mut sink = XmlOutput {
        out,
        writer,
        xplatform,
        error: None,
        target: Target::Xml,
        has_dataset: false,
    };
    if !value.encode_xml_body(&mut sink)? {
        return xml_document(sink.out, &value.encode_raw()?, xplatform);
    }
    if let Some(error) = sink.error {
        return Err(error);
    }
    sink.out.push_str("</Root>\n");
    Ok(())
}

pub(crate) fn encode_typed<T: XapiRoot>(value: &T, format: Format) -> Result<Vec<u8>> {
    let mut text = String::new();
    let mut sink = XmlOutput {
        out: &mut text,
        writer: None,
        xplatform: format == Format::XPlatformSsv,
        error: None,
        has_dataset: false,
        target: match format {
            Format::NexacroJson10 => Target::Json(Default::default()),
            Format::NexacroSsv | Format::XPlatformSsv => Target::Ssv,
            Format::NexacroBinary5000 | Format::XPlatformBinary5000 => {
                Target::Binary(BinaryOut(Vec::new()), BinaryOut(Vec::new()))
            }
            _ => unreachable!(),
        },
    };
    if !value.encode_xml_body(&mut sink)? {
        let document = value.encode_raw()?;
        return match sink.target {
            Target::Ssv => encode_ssv(&document, sink.xplatform),
            Target::Binary(..) => encode_binary(&document),
            Target::Json(_) => Ok(encode_json(&document)),
            Target::Xml => unreachable!(),
        };
    }
    if let Some(error) = sink.error {
        return Err(error);
    }
    match sink.target {
        Target::Binary(out, _) => return Ok(out.0),
        Target::Ssv if !sink.xplatform => text.push(RECORD),
        Target::Json(json) => {
            if sink.has_dataset {
                text.push_str("],");
            }
            write_json_members(&mut text, json_root(&json.parameters).iter());
            text.push('}');
        }
        _ => {}
    }
    Ok(text.into_bytes())
}

enum Target {
    Xml,
    Ssv,
    Binary(BinaryOut, BinaryOut),
    Json(JsonOutput),
}

// Keep the visitor name and signatures used by previously generated derives.
#[doc(hidden)]
pub struct XmlOutput<'a> {
    out: &'a mut String,
    writer: Option<&'a mut dyn Write>,
    xplatform: bool,
    target: Target,
    has_dataset: bool,
    // As in encode_raw, field conversion errors precede format errors.
    error: Option<Error>,
}

impl XmlOutput<'_> {
    pub fn begin(&mut self, parameters: Vec<(String, RawValue)>) {
        let document = RawDocument {
            parameters,
            ..Default::default()
        };
        self.error = match &mut self.target {
            Target::Xml => xml_header(self.out, &document, self.xplatform).err(),
            Target::Ssv => ssv_header(&document, self.xplatform)
                .map(|out| *self.out = out)
                .err(),
            Target::Binary(out, _) => binary_header(&document).map(|header| *out = header).err(),
            Target::Json(json) => {
                self.out.push('{');
                json.parameters = document;
                None
            }
        };
    }

    pub fn dataset<R: XapiRow + 'static>(&mut self, id: &str, rows: &[R]) -> Result<()> {
        let fields = R::schema().fields;
        if matches!(self.target, Target::Xml) {
            self.xml_dataset_header(id, fields, rows.len());
        } else if self.error.is_none() {
            // Only the metadata is needed by the raw header writers. Derived IDs are unique.
            let dataset = RawDataset {
                id: id.to_owned(),
                columns: fields.iter().map(|f| (f.id.to_owned(), f.wire)).collect(),
                column_sizes: fields
                    .iter()
                    .map(|f| f.size.map(|s| s.to_string()))
                    .collect(),
                column_meta: Vec::new(),
                const_columns: Vec::new(),
                const_column_sizes: Vec::new(),
                rows: Vec::new(),
            };
            self.error = match &mut self.target {
                Target::Ssv => {
                    if self.has_dataset {
                        self.out.push(RECORD);
                    }
                    ssv_dataset_header(self.out, &dataset).err()
                }
                Target::Binary(out, body) => binary_dataset_header(out, &dataset)
                    .map(|header| *body = header)
                    .err(),
                Target::Json(json) => {
                    // Datasets sorts first at the root and Rows last in each dataset.
                    self.out.push_str(if self.has_dataset {
                        ","
                    } else {
                        "\"Datasets\":["
                    });
                    self.out.push('{');
                    write_json_members(self.out, json_dataset_fields(&dataset).iter());
                    if !rows.is_empty() {
                        self.out.push_str(",\"Rows\":[");
                        json.hashes = json_hashes(&dataset);
                        json.columns = fields;
                    }
                    None
                }
                Target::Xml => unreachable!(),
            };
            self.has_dataset = true;
        }
        for (index, row) in rows.iter().enumerate() {
            if self.error.is_none() {
                match &mut self.target {
                    Target::Ssv => self.out.push('N'),
                    Target::Binary(_, body) => {
                        body.0.clear();
                        body.u16(1);
                        body.u16(fields.len() as u16);
                    }
                    Target::Json(json) => {
                        if index > 0 {
                            self.out.push(',');
                        }
                        json.begin_row();
                    }
                    Target::Xml => self.out.push_str("\t\t\t<Row>\n"),
                }
            }
            row.encode_xml_fields(self)?;
            if self.error.is_some() {
                continue;
            }
            match &mut self.target {
                Target::Ssv => self.out.push(RECORD),
                Target::Binary(out, body) => self.error = out.bytes(&body.0).err(),
                Target::Json(json) => json.end_row(self.out),
                Target::Xml => {
                    self.out.push_str("\t\t\t</Row>\n");
                    if let Some(writer) = &mut self.writer {
                        if self.out.len() >= 8192 {
                            writer.write_all(self.out.as_bytes())?;
                            self.out.clear();
                        }
                    }
                }
            }
        }
        match &mut self.target {
            Target::Binary(out, _) => out.u32(0),
            Target::Json(_) => self.out.push_str(if rows.is_empty() { "}" } else { "]}" }),
            Target::Xml => self.out.push_str("\t\t</Rows>\n\t</Dataset>\n"),
            Target::Ssv => {}
        }
        Ok(())
    }

    fn xml_dataset_header(&mut self, id: &str, fields: &[FieldSchema], rows: usize) {
        if self.writer.is_none() {
            reserve_xml_rows(self.out, fields.len(), rows);
        }
        if self.error.is_none() {
            self.out.push_str("\t<Dataset id=\"");
            self.error = escape_xml(self.out, id, self.xplatform).err();
            self.out.push_str("\">\n\t\t<ColumnInfo>\n");
            for field in fields {
                if self.error.is_some() {
                    break;
                }
                self.error = xml_column(
                    self.out,
                    field.id,
                    field.wire,
                    None,
                    field.size,
                    self.xplatform,
                )
                .err();
            }
            self.out.push_str("\t\t</ColumnInfo>\n\t\t<Rows>\n");
        }
    }

    pub fn field<F: XapiField>(&mut self, id: &str, wire: WireType, value: &F) -> Result<()> {
        if wire == WireType::Blob {
            if let Some(bytes) = value.xml_blob() {
                if self.error.is_some() {
                    return Ok(());
                }
                match &mut self.target {
                    Target::Binary(_, body) => self.error = body.blob(bytes).err(),
                    Target::Ssv => {
                        self.out.push(UNIT);
                        STANDARD.encode_string(bytes, self.out);
                    }
                    Target::Json(json) => {
                        let start = json.values.len();
                        STANDARD.encode_string(bytes, &mut json.values);
                        json.fields.push((json.index, start..json.values.len()));
                        json.index += 1;
                    }
                    Target::Xml => {
                        self.error = xml_open_cell(self.out, id, false, self.xplatform).err();
                        if self.error.is_none() {
                            // Standard base64 contains no XML metacharacters.
                            self.out.reserve(bytes.len().div_ceil(3) * 4 + 64);
                            STANDARD.encode_string(bytes, self.out);
                            self.out.push_str("</Col>\n");
                        }
                    }
                }
                return Ok(());
            }
        }
        let raw;
        let cell = if let Some(text) = value.xml_text(wire) {
            Cell::Value(Cow::Borrowed(text))
        } else {
            raw = value.encode_field(wire)?;
            Cell::of(&raw)
        };
        if self.error.is_none() {
            let ty = wire.as_str();
            self.error = match &mut self.target {
                Target::Xml => xml_cell(self.out, id, ty, cell, self.xplatform, false).err(),
                Target::Ssv => {
                    self.out.push(UNIT);
                    ssv_typed_cell(ty, cell.encoded(ty), self.xplatform)
                        .map(|text| self.out.push_str(&text))
                        .err()
                }
                Target::Binary(_, body) => binary_value(body, ty, &cell.encoded(ty)).err(),
                Target::Json(json) => {
                    json.push(scalar_text(ty, cell.encoded(ty)).as_deref());
                    None
                }
            };
        }
        Ok(())
    }
}

/// Writes the XML the drivers write: XPLATFORM (`xplatform`) or Nexacro.
///
/// XPLATFORM writes a `ver` attribute, constant columns after the columns,
/// and every character below U+0020 and the space as character references.
/// Nexacro writes constant columns first and only the predefined entities;
/// it rejects the control characters other than TAB, LF and CR, which XML
/// 1.0 cannot hold.
pub fn write_xml<W: Write>(mut output: W, document: &RawDocument, xplatform: bool) -> Result<()> {
    let mut out = String::with_capacity(512);
    xml_document(&mut out, document, xplatform)?;
    output.write_all(out.as_bytes()).map_err(Error::from)
}

fn xml_document(out: &mut String, document: &RawDocument, xplatform: bool) -> Result<()> {
    xml_header(out, document, xplatform)?;
    for dataset in &document.datasets {
        write_xml_dataset(out, dataset, xplatform)?;
    }
    out.push_str("</Root>\n");
    Ok(())
}

fn xml_header(out: &mut String, document: &RawDocument, xplatform: bool) -> Result<()> {
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    if xplatform {
        out.push_str("<Root xmlns=\"http://www.tobesoft.com/platform/dataset\" ver=\"5000\">\n");
    } else {
        out.push_str("<Root xmlns=\"http://www.nexacroplatform.com/platform/dataset\">\n");
    }
    if document.parameters.is_empty() {
        out.push_str("\t<Parameters/>\n");
    } else {
        out.push_str("\t<Parameters>\n");
        for (index, (id, value)) in document.parameters.iter().enumerate() {
            let data_type = &parameter_type(document, index);
            let text = scalar_text(data_type, Cell::of(value).encoded(data_type));
            out.push_str("\t\t<Parameter id=\"");
            escape_xml(out, id, xplatform)?;
            out.push_str("\" type=\"");
            escape_xml(out, &wire_type(data_type), xplatform)?;
            out.push('"');
            let Some(text) = text else {
                out.push_str("/>\n");
                continue;
            };
            if is_blob(data_type) {
                out.push_str(" encrypt=\"base64\"");
            }
            out.push('>');
            escape_xml(out, &text, xplatform)?;
            out.push_str("</Parameter>\n");
        }
        out.push_str("\t</Parameters>\n");
    }
    Ok(())
}

fn reserve_xml_rows(out: &mut String, columns: usize, rows: usize) {
    // Approximate row markup and small cells. Limit speculation for sparse data.
    out.reserve((24 + 28 * columns).saturating_mul(rows).min(16 << 20));
}

fn write_xml_dataset(out: &mut String, dataset: &RawDataset, xplatform: bool) -> Result<()> {
    out.push_str("\t<Dataset id=\"");
    escape_xml(out, &dataset.id, xplatform)?;
    out.push_str("\">\n\t\t<ColumnInfo>\n");
    if !xplatform {
        write_xml_constants(out, dataset, xplatform)?;
    }
    for (index, (id, wire)) in dataset.columns.iter().enumerate() {
        xml_column(
            out,
            id,
            *wire,
            dataset.column_sizes.get(index).and_then(Option::as_deref),
            None,
            xplatform,
        )?;
    }
    if xplatform {
        write_xml_constants(out, dataset, xplatform)?;
    }
    out.push_str("\t\t</ColumnInfo>\n\t\t<Rows>\n");
    reserve_xml_rows(out, dataset.columns.len(), dataset.rows.len());
    for row in driver_rows(dataset) {
        out.push_str("\t\t\t<Row");
        match row.row_type {
            RowType::Insert => out.push_str(" type=\"insert\""),
            RowType::Update => out.push_str(" type=\"update\""),
            RowType::Delete => out.push_str(" type=\"delete\""),
            _ => {}
        }
        out.push_str(">\n");
        write_xml_cells(out, dataset, row.values, xplatform, false)?;
        if let Some(original) = row.original {
            out.push_str("\t\t\t\t<OrgRow>\n");
            write_xml_cells(out, dataset, original, xplatform, true)?;
            out.push_str("\t\t\t\t</OrgRow>\n");
        }
        out.push_str("\t\t\t</Row>\n");
    }
    out.push_str("\t\t</Rows>\n\t</Dataset>\n");
    Ok(())
}

fn write_xml_constants(out: &mut String, dataset: &RawDataset, xplatform: bool) -> Result<()> {
    for (index, (id, wire, value)) in dataset.const_columns.iter().enumerate() {
        let data_type = wire.as_str();
        out.push_str("\t\t\t<ConstColumn id=\"");
        escape_xml(out, id, xplatform)?;
        out.push_str("\" type=\"");
        escape_xml(out, &wire_type(data_type), xplatform)?;
        out.push_str("\" size=\"");
        let size = column_size(&dataset.const_column_sizes, index, default_size(data_type));
        escape_xml(out, &size, xplatform)?;
        out.push('"');
        let Some(text) = const_text(data_type, Cell::of(value)) else {
            out.push_str("/>\n");
            continue;
        };
        let blob = is_blob(data_type);
        if blob {
            out.push_str(" encrypt=\"base64\"");
        }
        out.push_str(" value=\"");
        escape_xml(out, &text, xplatform)?;
        out.push('"');
        out.push_str(if blob { "></ConstColumn>\n" } else { "/>\n" });
    }
    Ok(())
}

fn write_xml_cells(
    out: &mut String,
    dataset: &RawDataset,
    values: Values<'_>,
    xplatform: bool,
    original: bool,
) -> Result<()> {
    for (id, data_type, raw) in values.cells(dataset) {
        xml_cell(out, id, data_type, Cell::of(raw), xplatform, original)?;
    }
    Ok(())
}

fn xml_column(
    out: &mut String,
    id: &str,
    wire: WireType,
    size: Option<&str>,
    declared: Option<usize>,
    xplatform: bool,
) -> Result<()> {
    let data_type = wire.as_str();
    out.push_str("\t\t\t<Column id=\"");
    escape_xml(out, id, xplatform)?;
    out.push_str("\" type=\"");
    out.push_str(known_type(data_type).expect("canonical wire type"));
    out.push_str("\" size=\"");
    if let Some(size) = size.filter(|s| !s.is_empty()) {
        escape_xml(out, size, xplatform)?;
    } else {
        write!(
            out,
            "{}",
            declared.unwrap_or_else(|| canonical_size(data_type) as usize)
        )
        .unwrap();
    }
    out.push('"');
    if wire == WireType::Blob {
        out.push_str(" encrypt=\"base64\"");
    }
    out.push_str("/>\n");
    Ok(())
}

fn xml_open_cell(out: &mut String, id: &str, original: bool, xplatform: bool) -> Result<()> {
    if original {
        out.push('\t');
    }
    out.push_str("\t\t\t\t<Col id=\"");
    escape_xml(out, id, xplatform)?;
    out.push_str("\">");
    Ok(())
}

fn xml_cell(
    out: &mut String,
    id: &str,
    data_type: &str,
    cell: Cell<'_>,
    xplatform: bool,
    original: bool,
) -> Result<()> {
    let cell = cell.encoded(data_type);
    let text = match cell {
        Cell::Value(text) => text,
        // The drivers hold an unset BOOLEAN as false; an original row the
        // driver never filled has no cells.
        _ if original || data_type != "BOOLEAN" => return Ok(()),
        _ => "0".into(),
    };
    xml_open_cell(out, id, original, xplatform)?;
    escape_xml(out, &text, xplatform)?;
    out.push_str("</Col>\n");

    Ok(())
}

const fn xml_special(xplatform: bool) -> [bool; 256] {
    let mut table = [false; 256];
    let mut i = 0;
    while i < 32 {
        table[i] = true;
        i += 1;
    }
    table[b' ' as usize] = xplatform;
    table[b'&' as usize] = true;
    table[b'<' as usize] = true;
    table[b'>' as usize] = true;
    table[b'"' as usize] = true;
    table[b'\'' as usize] = true;
    table
}

fn escape_xml(out: &mut String, value: &str, xplatform: bool) -> Result<()> {
    const SPECIAL: [[bool; 256]; 2] = [xml_special(false), xml_special(true)];
    let special = &SPECIAL[xplatform as usize];
    if !value.bytes().any(|b| special[b as usize]) {
        out.push_str(value);
        return Ok(());
    }
    let mut start = 0;
    for (i, b) in value.bytes().enumerate() {
        if !special[b as usize] {
            continue;
        }
        let escape = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            b'\'' => "&apos;",
            b' ' if xplatform => "&#32;",
            0..=31 if xplatform => {
                out.push_str(&value[start..i]);
                write!(out, "&#{b};").unwrap();
                start = i + 1;
                continue;
            }
            0..=31 if !matches!(b, b'\t' | b'\n' | b'\r') => {
                return Err(encode_error(format!(
                    "character U+{b:04X} is not valid XML 1.0"
                )))
            }
            _ => continue,
        };
        out.push_str(&value[start..i]);
        out.push_str(escape);
        start = i + 1;
    }
    out.push_str(&value[start..]);
    Ok(())
}

// -------------------------------------------------------------------- JSON

/// A JSON value the JSON writer builds: a string, an array, or an object
/// whose keys come out in `java.util.HashMap` order.
enum Json<'a> {
    Text(Cow<'a, str>),
    Array(Vec<Json<'a>>),
    Rows(&'a RawDataset),
    Object(Vec<(&'a str, Json<'a>)>),
}

/// The spread hash used by `java.util.HashMap`.
fn java_hash(key: &str) -> usize {
    let mut hash: u32 = 0;
    for unit in key.encode_utf16() {
        hash = hash.wrapping_mul(31).wrapping_add(u32::from(unit));
    }
    hash ^= hash >> 16;
    hash as usize
}

fn java_bucket_mask(len: usize) -> usize {
    let mut capacity = 16;
    while len > capacity * 3 / 4 {
        capacity *= 2;
    }
    capacity - 1
}

fn java_order<K: AsRef<str>, V>(mut fields: Vec<(K, V)>) -> Vec<(K, V)> {
    let mask = java_bucket_mask(fields.len());
    fields.sort_by_key(|(key, _)| java_hash(key.as_ref()) & mask);
    fields
}

fn write_json_value(out: &mut String, value: &Json) {
    match value {
        Json::Text(text) => write_json_string(out, text),
        Json::Rows(dataset) => write_json_rows(out, dataset),
        Json::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_json_value(out, item);
            }
            out.push(']');
        }
        Json::Object(fields) => write_json_object(out, fields.iter()),
    }
}

fn write_json_object<'a>(out: &mut String, fields: impl Iterator<Item = &'a (&'a str, Json<'a>)>) {
    out.push('{');
    write_json_members(out, fields);
    out.push('}');
}

fn write_json_members<'a>(out: &mut String, fields: impl Iterator<Item = &'a (&'a str, Json<'a>)>) {
    for (index, (key, item)) in fields.enumerate() {
        if index > 0 {
            out.push(',');
        }
        write_json_string(out, key);
        out.push(':');
        write_json_value(out, item);
    }
}

/// Escapes like json-simple's `JSONValue.escape`: `/` is escaped,
/// U+0000-U+001F, U+007F-U+009F and U+2000-U+20FF become an upper-case
/// `\uXXXX`, nothing else is.
fn write_json_string(out: &mut String, value: &str) {
    out.reserve(value.len() + 2);
    out.push('"');
    // C2 and E2 lead the UTF-8 sequences for U+0080–009F and U+2000–20FF.
    if !value
        .bytes()
        .any(|b| b < 0x20 || matches!(b, b'"' | b'\\' | b'/' | 0x7f | 0xc2 | 0xe2))
    {
        out.push_str(value);
        out.push('"');
        return;
    }
    let mut start = 0;
    for (i, c) in value.char_indices() {
        let escaped = match c {
            '"' => "\\\"",
            '\\' => "\\\\",
            '\u{8}' => "\\b",
            '\u{c}' => "\\f",
            '\n' => "\\n",
            '\r' => "\\r",
            '\t' => "\\t",
            '/' => "\\/",
            '\0'..='\u{1f}' | '\u{7f}'..='\u{9f}' | '\u{2000}'..='\u{20ff}' => {
                out.push_str(&value[start..i]);
                write!(out, "\\u{:04X}", c as u32).unwrap();
                start = i + c.len_utf8();
                continue;
            }
            _ => continue,
        };
        out.push_str(&value[start..i]);
        out.push_str(escaped);
        start = i + c.len_utf8();
    }
    out.push_str(&value[start..]);
    out.push('"');
}

/// Writes the Nexacro JSON the driver writes (json-simple): keys in hash
/// order, every value a string.
pub fn write_json<W: Write>(mut output: W, document: &RawDocument) -> Result<()> {
    output
        .write_all(&encode_json(document))
        .map_err(Error::from)
}

pub(crate) fn encode_json(document: &RawDocument) -> Vec<u8> {
    let mut out = String::new();
    write_json_object(&mut out, json_root(document).iter());
    out.into_bytes()
}

fn json_root(document: &RawDocument) -> Vec<(&str, Json<'_>)> {
    let mut root = vec![("version", Json::Text("1.0".into()))];
    let parameters = document
        .parameters
        .iter()
        .enumerate()
        .map(|(index, (id, value))| {
            let data_type = &parameter_type(document, index);
            let mut fields = vec![
                ("id", Json::Text(id.as_str().into())),
                ("type", Json::Text(wire_type(data_type).into())),
            ];
            if let Some(text) = scalar_text(data_type, Cell::of(value).encoded(data_type)) {
                fields.push(("value", Json::Text(text)));
            }
            Json::Object(java_order(fields))
        })
        .collect::<Vec<_>>();
    if !parameters.is_empty() {
        root.push(("Parameters", Json::Array(parameters)));
    }
    let datasets = document
        .datasets
        .iter()
        .map(|dataset| Json::Object(json_dataset_fields(dataset)))
        .collect::<Vec<_>>();
    if !datasets.is_empty() {
        root.push(("Datasets", Json::Array(datasets)));
    }
    java_order(root)
}

fn json_dataset_fields(dataset: &RawDataset) -> Vec<(&str, Json<'_>)> {
    let columns = dataset
        .columns
        .iter()
        .enumerate()
        .map(|(index, (id, wire))| {
            let data_type = wire.as_str();
            Json::Object(java_order(vec![
                ("id", Json::Text(id.as_str().into())),
                ("type", Json::Text(wire_type(data_type).into())),
                (
                    "size",
                    Json::Text(
                        column_size(&dataset.column_sizes, index, default_size(data_type)).into(),
                    ),
                ),
            ]))
        })
        .collect::<Vec<_>>();
    let constants = dataset
        .const_columns
        .iter()
        .enumerate()
        .map(|(index, (id, wire, value))| {
            let data_type = wire.as_str();
            let mut fields = vec![
                ("id", Json::Text(id.as_str().into())),
                ("type", Json::Text(wire_type(data_type).into())),
                (
                    "size",
                    Json::Text(
                        column_size(&dataset.const_column_sizes, index, default_size(data_type))
                            .into(),
                    ),
                ),
            ];
            if let Some(text) = const_text(data_type, Cell::of(value)) {
                fields.push(("value", Json::Text(text)));
            }
            Json::Object(java_order(fields))
        })
        .collect::<Vec<_>>();
    let mut fields = vec![("id", Json::Text(dataset.id.as_str().into()))];
    if !constants.is_empty() || !columns.is_empty() {
        let mut info = Vec::new();
        if !constants.is_empty() {
            info.push(("ConstColumn", Json::Array(constants)));
        }
        if !columns.is_empty() {
            info.push(("Column", Json::Array(columns)));
        }
        fields.push(("ColumnInfo", Json::Object(java_order(info))));
    }
    if dataset
        .rows
        .iter()
        .any(|row| row.row_type != RowType::Original)
    {
        fields.push(("Rows", Json::Rows(dataset)));
    }
    java_order(fields)
}

fn json_hashes(dataset: &RawDataset) -> Vec<usize> {
    std::iter::once(java_hash("_RowType_"))
        .chain(dataset.columns.iter().map(|(id, _)| java_hash(id)))
        .collect()
}

fn sort_json_fields<T>(fields: &mut [(usize, T)], hashes: &[usize]) {
    let mask = java_bucket_mask(fields.len());
    // Break ties in insertion order without allocating sort scratch space.
    fields.sort_unstable_by_key(|&(index, _)| (hashes[index] & mask, index));
}

// Field borrows expire after each visit. Retain the text until the row's
// present count determines their bucket order.
#[derive(Default)]
struct JsonOutput {
    parameters: RawDocument,
    hashes: Vec<usize>,
    columns: &'static [FieldSchema],
    values: String,
    fields: Vec<(usize, std::ops::Range<usize>)>,
    index: usize,
}

impl JsonOutput {
    fn begin_row(&mut self) {
        self.values.clear();
        self.fields.clear();
        self.index = 0;
        self.push(Some("N"));
    }

    fn push(&mut self, text: Option<&str>) {
        if let Some(text) = text {
            let start = self.values.len();
            self.values.push_str(text);
            self.fields.push((self.index, start..self.values.len()));
        }
        self.index += 1;
    }

    fn end_row(&mut self, out: &mut String) {
        sort_json_fields(&mut self.fields, &self.hashes);
        out.push('{');
        for (i, (index, range)) in self.fields.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let id = if *index == 0 {
                "_RowType_"
            } else {
                self.columns[index - 1].id
            };
            write_json_string(out, id);
            out.push(':');
            write_json_string(out, &self.values[range.clone()]);
        }
        out.push('}');
    }
}

// The hash table capacity depends on the number of present cells, so
// retain the field buffer but sort each row independently.
fn write_json_rows<'a>(out: &mut String, dataset: &'a RawDataset) {
    out.push('[');
    let hashes = json_hashes(dataset);
    let mut fields = Vec::with_capacity(hashes.len());
    let mut first = true;
    let mut emit = |code: &'static str, values: Values<'a>, original: bool| {
        if !first {
            out.push(',');
        }
        first = false;
        fields.push((0, ("_RowType_", Json::Text(code.into()))));
        for (index, (id, data_type, raw)) in values.cells(dataset).enumerate() {
            if original && matches!(raw, RawValue::Missing) {
                continue;
            }
            if let Some(text) = scalar_text(data_type, Cell::of(raw).encoded(data_type)) {
                fields.push((index + 1, (id, Json::Text(text))));
            }
        }
        sort_json_fields(&mut fields, &hashes);
        write_json_object(out, fields.iter().map(|(_, field)| field));
        fields.clear();
    };
    for row in driver_rows(dataset) {
        emit(row_code(row.row_type), row.values, false);
        if let Some(original) = row.original {
            emit("O", original, true);
        }
    }
    out.push(']');
}

fn row_code(row_type: RowType) -> &'static str {
    match row_type {
        RowType::Insert => "I",
        RowType::Update => "U",
        RowType::Delete => "D",
        RowType::Original => "O",
        RowType::Normal => "N",
    }
}

// --------------------------------------------------------------------- SSV

const UNIT: char = '\u{1f}';
const RECORD: char = '\u{1e}';

/// Writes the SSV the drivers write: XPLATFORM (`xplatform`) or Nexacro.
///
/// Nexacro marks null with U+0003 and ends every dataset and the document
/// with an empty record; XPLATFORM writes null as an empty field and puts an
/// empty record only between datasets.
pub fn write_ssv<W: Write>(mut output: W, document: &RawDocument, xplatform: bool) -> Result<()> {
    output
        .write_all(&encode_ssv(document, xplatform)?)
        .map_err(Error::from)
}

pub(crate) fn encode_ssv(document: &RawDocument, xplatform: bool) -> Result<Vec<u8>> {
    let mut out = ssv_header(document, xplatform)?;
    for (index, dataset) in document.datasets.iter().enumerate() {
        ssv_dataset_header(&mut out, dataset)?;
        for row in driver_rows(dataset) {
            ssv_row(
                &mut out,
                dataset,
                row_code(row.row_type),
                row.values,
                xplatform,
                false,
            )?;
            if let Some(original) = row.original {
                ssv_row(&mut out, dataset, "O", original, xplatform, true)?;
            }
        }
        if !xplatform || index + 1 < document.datasets.len() {
            out.push(RECORD);
        }
    }
    if !xplatform && document.datasets.is_empty() {
        out.push(RECORD);
    }
    Ok(out.into_bytes())
}

fn ssv_header(document: &RawDocument, xplatform: bool) -> Result<String> {
    let mut out = String::new();
    out.push_str("SSV:UTF-8");
    out.push(RECORD);
    for (index, (id, value)) in document.parameters.iter().enumerate() {
        check_ssv(id)?;
        let data_type = &parameter_type(document, index);
        let mut text = format!("{id}:{}", wire_type(data_type));
        let mut cell = Cell::of(value);
        if cell != Cell::Missing {
            if cell == Cell::Null && is_blob(data_type) {
                // The drivers write a null BLOB variable as an empty value.
                cell = Cell::Value("".into());
            }
            text.push('=');
            text.push_str(&ssv_typed_cell(
                data_type,
                cell.encoded(data_type),
                xplatform,
            )?);
        }
        out.push_str(&text);
        out.push(RECORD);
    }
    Ok(out)
}

fn ssv_dataset_header(out: &mut String, dataset: &RawDataset) -> Result<()> {
    check_ssv(&dataset.id)?;
    write!(out, "Dataset:{}{RECORD}", dataset.id).unwrap();
    if !dataset.const_columns.is_empty() {
        let mut fields = vec!["_Const_".to_owned()];
        for (position, (id, wire, value)) in dataset.const_columns.iter().enumerate() {
            check_ssv(id)?;
            let data_type = wire.as_str();
            let size = column_size(
                &dataset.const_column_sizes,
                position,
                ssv_default_size(data_type),
            );
            let mut field = format!("{id}:{}({size})", wire_type(data_type));
            let cell = Cell::of(value);
            if cell != Cell::Missing {
                // A constant has no null marker: null is an empty value.
                let text = const_text(data_type, cell).unwrap_or_default();
                check_ssv(&text)?;
                field.push('=');
                field.push_str(&text);
            }
            fields.push(field);
        }
        out.push_str(&fields.join(&UNIT.to_string()));
        out.push(RECORD);
    }
    if dataset.columns.is_empty() {
        return Err(encode_error(format!(
            "SSV dataset {:?} has no columns",
            dataset.id
        )));
    }
    out.push_str("_RowType_");
    for (position, (id, wire)) in dataset.columns.iter().enumerate() {
        check_ssv(id)?;
        let data_type = wire.as_str();
        let size = column_size(&dataset.column_sizes, position, ssv_default_size(data_type));
        write!(out, "{UNIT}{id}:{}({size})", wire_type(data_type)).unwrap();
    }
    out.push(RECORD);
    Ok(())
}

fn ssv_row(
    out: &mut String,
    dataset: &RawDataset,
    code: &str,
    values: Values<'_>,
    xplatform: bool,
    original: bool,
) -> Result<()> {
    out.push_str(code);
    for (_, data_type, raw) in values.cells(dataset) {
        let cell = Cell::of(raw).encoded(data_type);
        // An original row keeps no BOOLEAN default.
        let typed = if original { "STRING" } else { data_type };
        out.push(UNIT);
        out.push_str(&ssv_typed_cell(typed, cell, xplatform)?);
    }
    out.push(RECORD);
    Ok(())
}

/// An SSV field; an unset BOOLEAN is written as 0, as the drivers hold it as false.
fn ssv_typed_cell<'a>(data_type: &str, cell: Cell<'a>, xplatform: bool) -> Result<Cow<'a, str>> {
    match cell {
        Cell::Value(text) => {
            check_ssv(&text)?;
            Ok(text)
        }
        _ if data_type == "BOOLEAN" => Ok("0".into()),
        _ if xplatform => Ok("".into()),
        _ => Ok("\u{3}".into()),
    }
}

fn check_ssv(value: &str) -> Result<()> {
    if value.contains([UNIT, RECORD]) {
        return Err(encode_error("value contains an SSV separator"));
    }
    Ok(())
}

// ------------------------------------------------------------- PlatformBinary

const VARIABLE_MARK: u16 = 0xfe10;
const DATASET_MARK: u16 = 0xfe01;
const BINARY_VERSION: u16 = 5000;
const MAX_LENGTH: usize = 0x7fff_ffff;

struct BinaryOut(Vec<u8>);

impl BinaryOut {
    fn u16(&mut self, value: u16) {
        self.0.extend_from_slice(&value.to_be_bytes());
    }

    fn u32(&mut self, value: u32) {
        self.0.extend_from_slice(&value.to_be_bytes());
    }

    fn f64(&mut self, value: f64) {
        // Double.doubleToLongBits writes one canonical NaN.
        let bits = if value.is_nan() {
            0x7ff8_0000_0000_0000
        } else {
            value.to_bits()
        };
        self.0.extend_from_slice(&bits.to_be_bytes());
    }

    fn length(&mut self, length: usize) -> Result<()> {
        if length > MAX_LENGTH {
            return Err(encode_error(
                "PlatformBinary value exceeds the length limit",
            ));
        }
        if length < 0x8000 {
            self.u16(length as u16);
        } else {
            self.u32(length as u32 | 0x8000_0000);
        }
        Ok(())
    }

    fn bytes(&mut self, bytes: &[u8]) -> Result<()> {
        self.length(bytes.len())?;
        self.0.extend_from_slice(bytes);
        Ok(())
    }

    fn blob(&mut self, bytes: &[u8]) -> Result<()> {
        self.u16(26);
        self.bytes(bytes)
    }

    fn short_string(&mut self, text: &str) -> Result<()> {
        if text.len() > 0x7fff {
            return Err(encode_error(
                "PlatformBinary string exceeds the short length",
            ));
        }
        self.u16(text.len() as u16);
        self.0.extend_from_slice(text.as_bytes());
        Ok(())
    }

    fn block(&mut self, block: BinaryOut) -> Result<()> {
        self.length(block.0.len())?;
        self.0.extend(block.0);
        Ok(())
    }
}

/// Writes PlatformBinary 5000 as the drivers write it (both profiles share
/// the layout). Dates go on the wire as epoch milliseconds in UTC.
pub fn write_binary<W: Write>(mut output: W, document: &RawDocument) -> Result<()> {
    output
        .write_all(&encode_binary(document)?)
        .map_err(Error::from)
}

pub(crate) fn encode_binary(document: &RawDocument) -> Result<Vec<u8>> {
    let mut out = binary_header(document)?;
    for dataset in &document.datasets {
        write_binary_dataset(&mut out, dataset)?;
    }
    Ok(out.0)
}

fn binary_header(document: &RawDocument) -> Result<BinaryOut> {
    let mut out = BinaryOut(Vec::new());
    // The drivers write the variable block only when there are variables.
    if !document.parameters.is_empty() {
        let mut block = BinaryOut(Vec::new());
        block.u16(
            u16::try_from(document.parameters.len())
                .map_err(|_| encode_error("too many PlatformBinary variables"))?,
        );
        for (index, (id, value)) in document.parameters.iter().enumerate() {
            let data_type = &parameter_type(document, index);
            block.short_string(id)?;
            let cell = primitive_null_as_zero(data_type, Cell::of(value)).encoded(data_type);
            binary_value(&mut block, data_type, &cell)?;
        }
        out.u16(VARIABLE_MARK);
        out.u16(BINARY_VERSION);
        out.block(block)?;
    }
    Ok(out)
}

/// A null of a primitive Java type is written as that type's zero.
fn primitive_null_as_zero<'a>(data_type: &str, cell: Cell<'a>) -> Cell<'a> {
    match (&cell, type_name(data_type).as_str()) {
        (
            Cell::Null | Cell::Missing,
            "SHORT" | "USHORT" | "INT" | "UINT" | "LONG" | "ULONG" | "BOOLEAN" | "FLOAT" | "DOUBLE",
        ) => Cell::Value("0".into()),
        _ => cell,
    }
}

fn write_binary_dataset(out: &mut BinaryOut, dataset: &RawDataset) -> Result<()> {
    let mut body = binary_dataset_header(out, dataset)?;
    for row in driver_rows(dataset) {
        body.0.clear();
        body.u16(match row.row_type {
            RowType::Insert => 2,
            RowType::Update => 4,
            RowType::Delete => 8,
            _ => 1,
        });
        binary_cells(&mut body, dataset, row.values)?;
        if let Some(original) = row.original {
            binary_cells(&mut body, dataset, original)?;
        }
        out.bytes(&body.0)?;
    }
    out.u32(0);
    Ok(())
}

fn binary_dataset_header(out: &mut BinaryOut, dataset: &RawDataset) -> Result<BinaryOut> {
    let mut header = BinaryOut(Vec::new());
    header.short_string(&dataset.id)?;
    let mut constants = BinaryOut(Vec::new());
    constants.u16(
        u16::try_from(dataset.const_columns.len())
            .map_err(|_| encode_error("too many PlatformBinary constants"))?,
    );
    for (id, wire, value) in &dataset.const_columns {
        let data_type = wire.as_str();
        constants.short_string(id)?;
        // PlatformBinary writes a constant converted to the column type; an
        // empty value converts like any other lexical.
        let cell = primitive_null_as_zero(data_type, Cell::of(value));
        let cell = if is_text(data_type) {
            cell
        } else {
            match cell {
                Cell::Value(text) if text.is_empty() => encode_value(&type_name(data_type), "")
                    .map_or(Cell::Null, |v| Cell::Value(v.into())),
                other => other.encoded(data_type),
            }
        };
        binary_value(&mut constants, data_type, &cell)?;
    }
    header.u16(VARIABLE_MARK);
    header.u16(BINARY_VERSION);
    header.block(constants)?;
    header.u16(
        u16::try_from(dataset.columns.len())
            .map_err(|_| encode_error("too many PlatformBinary columns"))?,
    );
    for (index, (id, wire)) in dataset.columns.iter().enumerate() {
        let data_type = wire.as_str();
        header.short_string(id)?;
        header.u16(binary_column_code(data_type));
        let size = column_size(&dataset.column_sizes, index, default_size(data_type));
        header.u16(size.parse::<u16>().unwrap_or(0));
        let (property, sum_text) = dataset
            .column_meta
            .get(index)
            .map(|(property, sum_text)| (property.as_deref(), sum_text.as_deref()))
            .unwrap_or((None, None));
        if property.is_some_and(|property| property.eq_ignore_ascii_case("SUM")) {
            header.u16(0x6000);
            header.short_string(sum_text.unwrap_or_default())?;
        } else {
            header.u16(1);
        }
    }
    out.u16(DATASET_MARK);
    out.u16(BINARY_VERSION);
    out.bytes(&header.0)?;
    Ok(header)
}

fn binary_cells(out: &mut BinaryOut, dataset: &RawDataset, values: Values<'_>) -> Result<()> {
    out.u16(
        u16::try_from(dataset.columns.len())
            .map_err(|_| encode_error("too many PlatformBinary columns"))?,
    );
    for (_, data_type, value) in values.cells(dataset) {
        if let ("BLOB", RawValue::Bytes(bytes)) = (data_type, value) {
            out.blob(bytes)?;
        } else {
            binary_value(out, data_type, &Cell::of(value).encoded(data_type))?;
        }
    }
    Ok(())
}

fn binary_column_code(data_type: &str) -> u16 {
    match type_name(data_type).as_str() {
        "STRING" | "CHAR" => 1,
        "SHORT" | "USHORT" | "INT" | "UINT" | "BOOLEAN" => 2,
        "FLOAT" | "DOUBLE" => 3,
        "LONG" | "ULONG" | "DECIMAL" | "BIGDECIMAL" => 4,
        "DATE" => 5,
        "TIME" => 6,
        "DATETIME" => 7,
        "BLOB" | "FILE" => 8,
        _ => 0,
    }
}

fn binary_value(out: &mut BinaryOut, data_type: &str, cell: &Cell) -> Result<()> {
    let Some(lexical) = cell.lexical() else {
        out.u16(0);
        return Ok(());
    };
    match data_type {
        "STRING" | "CHAR" | "UNDEFINED" | "DATASET" | "INVALID" => {
            out.u16(21);
            out.bytes(lexical.as_bytes())
        }
        "SHORT" | "USHORT" | "INT" | "UINT" | "BOOLEAN" => {
            let value = binary_integer(lexical).ok_or_else(|| {
                encode_error(format!("invalid PlatformBinary integer {lexical:?}"))
            })?;
            out.u16(3);
            out.u32(value as i32 as u32);
            Ok(())
        }
        "LONG" | "ULONG" | "DECIMAL" | "BIGDECIMAL" => {
            out.u16(40);
            out.bytes(lexical.as_bytes())
        }
        "FLOAT" | "DOUBLE" => {
            let value = parse_java_double(lexical.trim()).ok_or_else(|| {
                encode_error(format!("invalid PlatformBinary number {lexical:?}"))
            })?;
            out.u16(4);
            out.f64(value);
            Ok(())
        }
        "DATE" | "TIME" | "DATETIME" => {
            let millis = epoch_millis(lexical, data_type).ok_or_else(|| {
                encode_error(format!(
                    "invalid PlatformBinary {} {lexical:?}",
                    data_type.to_ascii_lowercase()
                ))
            })?;
            out.u16(41);
            out.f64(millis as f64);
            Ok(())
        }
        "BLOB" | "FILE" => {
            let bytes = STANDARD
                .decode(lexical)
                .map_err(|_| encode_error("invalid base64 BLOB value"))?;
            out.blob(&bytes)
        }
        "NULL" => {
            out.u16(0);
            Ok(())
        }
        _ => Err(encode_error(format!(
            "unsupported PlatformBinary type {data_type:?}"
        ))),
    }
}

fn binary_integer(text: &str) -> Option<i64> {
    let text = without_commas(text.trim());
    match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => i64::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

/// A double from its Java `toString` form (`NaN`, `Infinity`, digits).
fn parse_java_double(text: &str) -> Option<f64> {
    match text {
        "NaN" => Some(f64::NAN),
        "Infinity" | "+Infinity" => Some(f64::INFINITY),
        "-Infinity" => Some(f64::NEG_INFINITY),
        _ if is_java_double(text) => text.trim_end_matches(['f', 'F', 'd', 'D']).parse().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn driver_rows_preserve_sparse_updates_and_column_order() {
        use crate::{RawRow, WireType};

        let old = RawValue::Text("old".into());
        let base = vec![("a".into(), old.clone()), ("b".into(), old.clone())];
        let dataset = RawDataset {
            id: "rows".into(),
            columns: vec![
                ("a".into(), WireType::String),
                ("b".into(), WireType::String),
            ],
            column_sizes: vec![],
            column_meta: vec![],
            const_columns: vec![],
            const_column_sizes: vec![],
            rows: vec![
                RawRow {
                    row_type: RowType::Delete,
                    values: vec![("b".into(), RawValue::Null), ("a".into(), old.clone())],
                    original: None,
                },
                RawRow {
                    row_type: RowType::Update,
                    values: vec![
                        ("a".into(), RawValue::Null),
                        ("a".into(), RawValue::Missing),
                    ],
                    original: Some(base),
                },
            ],
        };
        let mut rows = driver_rows(&dataset);
        let update = rows.next().unwrap();
        let cells = |values: Values<'_>| {
            values
                .cells(&dataset)
                .map(|(_, _, v)| v.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(cells(update.values), [RawValue::Missing, old.clone()]);
        assert_eq!(cells(update.original.unwrap()), [old.clone(), old.clone()]);
        assert_eq!(cells(rows.next().unwrap().values), [old, RawValue::Null]);
    }

    #[test]
    fn binary_blob_bytes_match_base64_text() {
        let bytes = vec![0, 1, 255];
        let mut document = RawDocument::default();
        document.datasets.push(RawDataset {
            id: "rows".into(),
            columns: vec![("blob".into(), crate::WireType::Blob)],
            column_sizes: vec![],
            column_meta: vec![],
            const_columns: vec![],
            const_column_sizes: vec![],
            rows: vec![crate::RawRow {
                row_type: RowType::Normal,
                values: vec![("blob".into(), RawValue::Text(STANDARD.encode(&bytes)))],
                original: None,
            }],
        });
        let mut expected = Vec::new();
        write_binary(&mut expected, &document).unwrap();
        document.datasets[0].rows[0].values[0].1 = RawValue::Bytes(bytes);
        let mut actual = Vec::new();
        write_binary(&mut actual, &document).unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn converts_scalars_as_the_driver_does() {
        // From vectors/driver/scalar/driver.nexacro-ssv.scalar-*.encode.
        let cases = [
            ("BIGDECIMAL", "001.20", Some("1.20")),
            ("BIGDECIMAL", "-0.0", Some("0.0")),
            ("BIGDECIMAL", "1e3", Some("1E+3")),
            ("BIGDECIMAL", "-1.5e-3", Some("-0.0015")),
            ("BIGDECIMAL", "1E7", Some("1E+7")),
            ("BIGDECIMAL", "1,234", Some("1234")),
            ("BIGDECIMAL", " 2 ", None),
            ("BIGDECIMAL", "NaN", None),
            ("INT", "0x1F", Some("31")),
            ("INT", "2147483648", Some("0")),
            ("INT", "+5", Some("5")),
            ("INT", "1.9", Some("1")),
            ("LONG", "9223372036854775808", Some("0")),
            ("BOOLEAN", "Y", Some("1")),
            ("BOOLEAN", " true", Some("0")),
            ("FLOAT", "0.1", Some("0.1")),
            ("DOUBLE", "1e7", Some("1.0E7")),
            ("DOUBLE", "abc", Some("0.0")),
            ("DOUBLE", "1.5f", Some("1.5")),
            ("DATE", "20261332", Some("20270201")),
            ("DATE", "2026111", None),
            ("TIME", "123456", Some("123456000")),
            ("DATETIME", "20261116123456", Some("20261116123456000")),
        ];
        for (data_type, input, expected) in cases {
            assert_eq!(
                encode(data_type, input).as_deref(),
                expected,
                "{data_type} {input:?}"
            );
        }
        assert_eq!(java_float_string(1.25e-4, 64), "1.25E-4");
        assert_eq!(java_float_string(1200.0, 64), "1200.0");
        assert_eq!(java_floating("0x1p1", 64), "2.0");
        assert_eq!(decode("BOOLEAN", "yes").as_deref(), Some("true"));
        assert_eq!(decode("BLOB", "!"), None);
        assert_eq!(format_epoch(86_400_000.0, "DATE"), "19700102");
        assert_eq!(epoch_millis("19700102", "DATE"), Some(86_400_000));
    }

    #[test]
    fn integer_shortcut_preserves_normalization_and_overflow() {
        for bits in [32, 64] {
            assert_eq!(java_integer("999999999", bits), "999999999");
            assert_eq!(java_integer("1000000000", bits), "1000000000");
            assert_eq!(java_integer("000001", bits), "1");
            assert_eq!(java_integer("1,234", bits), "1234");
        }
        assert_eq!(java_integer("2147483648", 32), "0");
        assert_eq!(java_integer("2147483648", 64), "2147483648");
    }

    #[test]
    fn xml_spaces_and_controls_follow_driver_mode() {
        let mut out = String::new();
        escape_xml(&mut out, "한 글", false).unwrap();
        escape_xml(&mut out, "\t\n\r&<>\"'", false).unwrap();
        assert_eq!(out, "한 글\t\n\r&amp;&lt;&gt;&quot;&apos;");
        let error = escape_xml(&mut out, "x\x1f", false).unwrap_err();
        assert!(
            matches!(error, Error::Encode { source: EncodeError::Message(m), .. }
            if m == "character U+001F is not valid XML 1.0")
        );
        out.clear();
        escape_xml(&mut out, "한 글\x1f", true).unwrap();
        assert_eq!(out, "한&#32;글&#31;");
    }

    #[test]
    fn json_escape_boundaries() {
        for (value, expected) in [
            ("한 글😀", "한 글😀"),
            ("\x1f ", r"\u001F "),
            ("\x7f", r"\u007F"),
            ("\u{80}\u{9f}\u{a0}", "\\u0080\\u009F\u{a0}"),
            (
                "\u{1fff}\u{2000}\u{20ff}\u{2100}",
                "\u{1fff}\\u2000\\u20FF\u{2100}",
            ),
        ] {
            let mut out = String::new();
            write_json_string(&mut out, value);
            assert_eq!(out, format!("\"{expected}\""));
        }
    }

    #[test]
    fn json_rows_keep_collision_order_across_resize() {
        let ids = ["q", "a", "BB", "Aa", "b", "c", "d", "e", "f", "g", "h", "i"];
        let dataset = RawDataset {
            id: "rows".into(),
            columns: ids
                .iter()
                .map(|&id| (id.into(), WireType::String))
                .collect(),
            column_sizes: vec![],
            column_meta: vec![],
            const_columns: vec![],
            const_column_sizes: vec![],
            rows: [11, 12]
                .map(|len| crate::RawRow {
                    row_type: RowType::Normal,
                    values: ids[..len]
                        .iter()
                        .map(|&id| (id.into(), RawValue::Text("x".into())))
                        .collect(),
                    original: None,
                })
                .into(),
        };
        let mut out = String::new();
        write_json_rows(&mut out, &dataset);
        let expected = [11, 12].map(|len| {
            let mut fields = vec![("_RowType_", Json::Text("N".into()))];
            fields.extend(ids[..len].iter().map(|&id| (id, Json::Text("x".into()))));
            let mut row = String::new();
            write_json_value(&mut row, &Json::Object(java_order(fields)));
            row
        });
        assert_eq!(out, format!("[{}]", expected.join(",")));
    }

    #[test]
    fn json_escapes_preserve_adjacent_utf8() {
        let mut out = String::new();
        write_json_string(&mut out, "한/글\u{200a}\n\"😀");
        assert_eq!(out, r#""한\/글\u200A\n\"😀""#);
    }

    #[test]
    fn orders_json_keys_like_java_hash_map() {
        let fields = java_order(vec![("id", 0), ("type", 1), ("size", 2)]);
        let keys: Vec<_> = fields.iter().map(|(key, _)| *key).collect();
        assert_eq!(keys, ["size", "id", "type"]);
    }
}
