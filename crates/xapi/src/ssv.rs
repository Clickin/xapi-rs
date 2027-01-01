use std::io::Read;

use crate::{
    scalar::BlobDecoder, DecodeError, Error, Format, Limits, RawDataset, RawDocument, RawRow,
    RawValue, Result, RowType, WireType, XapiRoot,
};

const RS: u8 = 0x1e;
const US: u8 = 0x1f;
const ETX: u8 = 0x03;

pub fn decode_raw<R: Read>(
    input: R,
    format: Format,
    limits: Limits,
    strict: bool,
) -> Result<RawDocument> {
    decode_reader::<RawDocument, _>(input, format, limits, strict)
}

pub(crate) fn decode_reader<T: XapiRoot, R: Read>(
    input: R,
    format: Format,
    limits: Limits,
    strict: bool,
) -> Result<RawDocument> {
    let mut bytes = Vec::new();
    input
        .take(limits.max_document_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(Error::from)?;
    decode_slice::<T>(&bytes, format, limits, strict)
}

pub(crate) fn decode_slice<T: XapiRoot>(
    bytes: &[u8],
    format: Format,
    limits: Limits,
    strict: bool,
) -> Result<RawDocument> {
    if bytes.len() as u64 > limits.max_document_bytes {
        return Err(Error::from(DecodeError::Limit("max_document_bytes")));
    }
    let mut document = RawDocument::default();
    let mut records = bytes
        .split(|byte| *byte == RS)
        .filter(|record| !record.is_empty());
    let Some(header) = records.next() else {
        return Ok(document);
    };
    if !header.starts_with(b"SSV") {
        return Ok(document);
    }
    let mut dataset = None;
    let profile = format_profile(format);
    for record in records {
        if record.is_empty() || record == [ETX] {
            continue;
        }
        let mut fields = record.split(|byte| *byte == US);
        let first = text(fields.next().unwrap_or_default())?;
        if dataset.is_none() && !first.starts_with("Dataset:") {
            let parameter = first;
            let (header, value, has_value) = parameter
                .split_once('=')
                .map(|(header, value)| (header, value, true))
                .unwrap_or((parameter, "", false));
            let (id, _wire) = typed_name(header)?;
            document.parameters.push((
                id,
                if has_value {
                    scalar_for(value, profile)
                } else {
                    RawValue::Missing
                },
            ));
            continue;
        }
        if let Some(id) = first.strip_prefix("Dataset:") {
            if let Some(current) = dataset.take() {
                document.datasets.push(current);
            }
            dataset = Some(RawDataset {
                id: id.to_owned(),
                columns: Vec::new(),
                column_sizes: Vec::new(),
                column_meta: Vec::new(),
                const_columns: Vec::new(),
                const_column_sizes: Vec::new(),
                rows: Vec::new(),
            });
            if strict && id.is_empty() {
                return Err(malformed("empty SSV dataset id"));
            }
            continue;
        }
        let Some(current) = dataset.as_mut() else {
            if strict {
                return Err(malformed("record outside dataset"));
            }
            continue;
        };
        if first == "_Const_" {
            current.const_columns.clear();
            for field in fields {
                let descriptor = text(field)?;
                let (header, value, has_value) = descriptor
                    .split_once('=')
                    .map(|(header, value)| (header, value, true))
                    .unwrap_or((descriptor, "", false));
                let (id, wire) = typed_name(header)?;
                if has_value {
                    // A constant has no null marker: the drivers keep \x03 as the character.
                    current
                        .const_columns
                        .push((id, wire, RawValue::Text(value.to_owned())));
                }
            }
            continue;
        }
        if first == "_RowType_" {
            current.columns.clear();
            for field in fields {
                let descriptor = text(field)?;
                current.columns.push(column(descriptor)?);
            }
            continue;
        }
        let kind = match first {
            "N" => RowType::Normal,
            "I" => RowType::Insert,
            "U" => RowType::Update,
            "D" => RowType::Delete,
            "O" => RowType::Original,
            _ => continue,
        };
        let width = current
            .rows
            .last()
            .map_or(0, |row| row.values.len().min(64));
        let mut values = Vec::with_capacity(width);
        for ((id, _), value) in current.columns.iter().zip(fields) {
            let text = std::str::from_utf8(value).unwrap_or_default();
            let value = if T::ssv_blob(&current.id, id) {
                // decode_raw uses default limits and attaches the field path on failure.
                let mut blob = BlobDecoder::new(Limits::default());
                blob.reserve(text.as_bytes());
                blob.push(text.as_bytes())
                    .and_then(|_| blob.finish())
                    .map(RawValue::Bytes)
                    .unwrap_or_else(|_| scalar_for(text, profile))
            } else {
                scalar_for(text, profile)
            };
            values.push((id.clone(), value));
        }
        if kind == RowType::Original {
            if let Some(row) = current.rows.last_mut() {
                row.original = Some(values);
            }
        } else {
            if current.rows.len() >= limits.max_rows {
                return Err(Error::from(DecodeError::Limit("max_rows")));
            }
            current.rows.push(RawRow {
                row_type: kind,
                values,
                original: None,
            });
        }
    }
    if let Some(current) = dataset {
        document.datasets.push(current);
    }
    Ok(document)
}

fn column(field: &str) -> Result<(String, WireType)> {
    let end = field
        .match_indices(':')
        .nth(1)
        .map_or(field.len(), |(i, _)| i);
    typed_name(&field[..end])
}
fn typed_name(value: &str) -> Result<(String, WireType)> {
    let (id, type_and_size) = value.split_once(':').unwrap_or((value, "STRING"));
    let wire = parse_wire(type_and_size.split('(').next().unwrap_or(type_and_size))?;
    if id.is_empty() {
        Ok((value.to_owned(), wire))
    } else {
        Ok((id.to_owned(), wire))
    }
}
fn parse_wire(value: &str) -> Result<WireType> {
    if value.trim().is_empty() {
        return Ok(WireType::String);
    }
    Ok(match value.to_ascii_uppercase().as_str() {
        "STRING" => WireType::String,
        "INT" => WireType::Int,
        "LONG" => WireType::Long,
        "FLOAT" => WireType::Float,
        "DOUBLE" => WireType::Double,
        "DECIMAL" => WireType::Decimal,
        "BIGDECIMAL" => WireType::BigDecimal,
        "DATE" => WireType::Date,
        "TIME" => WireType::Time,
        "DATETIME" => WireType::DateTime,
        "BLOB" | "FILE" => WireType::Blob,
        "BOOLEAN" | "BOOL" => WireType::Boolean,
        _ => WireType::String,
    })
}
fn scalar(value: &str) -> RawValue {
    if value == "#NULL#" {
        RawValue::Null
    } else {
        RawValue::Text(value.to_owned())
    }
}

fn scalar_for(value: &str, profile: &str) -> RawValue {
    if profile == "xplatform-ssv" {
        if value == "\x02" {
            return RawValue::Null;
        }
        if value.is_empty() {
            return RawValue::Text(String::new());
        }
    } else if value == "\x03" {
        return RawValue::Null;
    }
    scalar(value)
}
fn format_profile(format: Format) -> &'static str {
    match format {
        Format::XPlatformSsv => "xplatform-ssv",
        _ => "nexacro-ssv",
    }
}
fn text(value: &[u8]) -> Result<&str> {
    std::str::from_utf8(value).map_err(|_| malformed("SSV is not UTF-8"))
}
fn malformed(message: &str) -> Error {
    Error::from(DecodeError::message(message))
}
