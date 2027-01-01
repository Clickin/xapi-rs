use crate::scalar::BlobDecoder;
use std::borrow::Cow;
use std::io::{BufRead, Read};

use quick_xml::{
    escape::{resolve_predefined_entity, unescape},
    events::{BytesStart, Event},
    Reader, XmlVersion,
};

use crate::{
    optimize_raw, DecodeError, Error, Limits, RawRow, RawValue, Result, RowType, WireType,
    XapiRoot, XapiRootDecoder,
};

pub fn decode_stream<T: XapiRoot, R: Read>(input: R, limits: Limits, strict: bool) -> Result<T> {
    parse::<T, _>(
        std::io::BufReader::new(input.take(limits.max_document_bytes.saturating_add(1))),
        limits,
        strict,
        |r| r.into_inner().limit() == 0,
    )
}

pub(crate) fn decode_slice<T: XapiRoot>(input: &[u8]) -> Result<T> {
    let limits = Limits::default();
    if input.len() as u64 > limits.max_document_bytes {
        return decode_stream(input, limits, false);
    }
    parse::<T, _>(input, limits, false, |_| false)
}

// Keep just the values while IDs form a prefix of the derived schema.
// On the first mismatch restore the named cells for ordinary dispatch,
// including duplicate and unknown-column checks in their original order.
#[derive(Default)]
struct OrderedCells {
    fields: &'static [crate::FieldSchema],
    values: Vec<RawValue>,
    has_blob: bool,
}

impl OrderedCells {
    fn id(&self, id: Cow<'_, str>) -> Cow<'static, str> {
        match self.fields.get(self.values.len()) {
            Some(field) if field.id == id => Cow::Borrowed(field.id),
            _ => Cow::Owned(id.into_owned()),
        }
    }

    fn restore(&mut self, row: &mut RawRow) {
        row.values.extend(
            self.fields
                .iter()
                .zip(self.values.drain(..))
                .map(|(field, value)| (field.id.to_owned(), value)),
        );
        self.fields = &[];
    }

    fn wire<T: XapiRoot>(
        &self,
        row: &RawRow,
        original: bool,
        dataset: Option<&str>,
        columns: &[(String, WireType)],
        id: &str,
    ) -> Option<WireType> {
        if let Some(field) = self
            .fields
            .get(self.values.len())
            .filter(|f| f.id == id && !original)
        {
            if !self.has_blob || columns.is_empty() {
                return Some(field.wire);
            }
            return crate::column_wire::<T>(
                dataset.unwrap_or_default(),
                columns,
                self.values.len(),
                id,
            );
        }
        let count = row.values.len() + self.values.len();
        let index = if original {
            row.original.as_ref().map_or(count, Vec::len)
        } else {
            count
        };
        dataset.and_then(|name| crate::column_wire::<T>(name, columns, index, id))
    }

    fn push(&mut self, row: &mut RawRow, original: bool, id: Cow<'static, str>, raw: RawValue) {
        if !original
            && self
                .fields
                .get(self.values.len())
                .is_some_and(|f| f.id == id)
        {
            self.values.push(raw);
            return;
        }
        if !self.fields.is_empty() {
            self.restore(row);
        }
        let target = if original {
            row.original.as_mut().unwrap_or(&mut row.values)
        } else {
            &mut row.values
        };
        target.push((id.into_owned(), raw));
    }
}

trait Events {
    fn blob_text(&mut self, _: &mut BlobDecoder) -> Result<usize> {
        Ok(0)
    }
    fn next<'a>(&'a mut self, buffer: &'a mut Vec<u8>) -> quick_xml::Result<Event<'a>>;
}

impl Events for Reader<&[u8]> {
    fn next<'a>(&'a mut self, _: &'a mut Vec<u8>) -> quick_xml::Result<Event<'a>> {
        self.read_event()
    }
}

impl<R: Read> Events for Reader<std::io::BufReader<R>> {
    fn blob_text(&mut self, blob: &mut BlobDecoder) -> Result<usize> {
        let mut stream = self.stream();
        let mut after_cr = false;
        let mut consumed = 0;
        loop {
            let bytes = match stream.fill_buf() {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    return Err(DecodeError::message(format!(
                        "malformed XML: {}",
                        quick_xml::Error::from(e)
                    ))
                    .into())
                }
                Ok(bytes) => bytes,
            };
            if bytes.is_empty() || matches!(bytes[0], b'<' | b'&') {
                return Ok(0);
            }
            // quick-xml reads text that is already buffered faster.
            if consumed == 0 && bytes.contains(&b'<') {
                return Ok(0);
            }
            // Leave split UTF-8 and malformed text to quick-xml.
            let Ok(text) = std::str::from_utf8(bytes) else {
                return Ok(consumed);
            };
            let end = text.find('<').unwrap_or(text.len());
            let end = text[..end].find('&').unwrap_or(end);
            let done = end < bytes.len();
            let mut text = &text[..end];
            if after_cr {
                text = text.strip_prefix('\n').unwrap_or(text);
            }
            after_cr = text.ends_with('\r');
            normalized(text, |piece| blob.push(piece.as_bytes()))?;
            stream.consume(end);
            consumed += end;
            if done {
                return Ok(0);
            }
        }
    }

    fn next<'a>(&'a mut self, buffer: &'a mut Vec<u8>) -> quick_xml::Result<Event<'a>> {
        self.read_event_into(buffer)
    }
}

fn parse<T: XapiRoot, R: std::io::BufRead>(
    input: R,
    limits: Limits,
    strict: bool,
    exhausted: impl FnOnce(R) -> bool,
) -> Result<T>
where
    Reader<R>: Events,
{
    let mut reader = Reader::from_reader(input);
    reader.config_mut().trim_text(false);
    let mut buffer = Vec::new();
    let mut decoder = T::decoder(strict, limits);
    let mut rules = DocumentRules::default();
    let mut dataset = None::<String>;
    let mut dataset_columns = Vec::<(String, crate::WireType)>::new();
    let mut dataset_const_columns = Vec::<(String, crate::WireType, RawValue)>::new();
    let mut row = None::<RawRow>;
    let mut in_original = false;
    let mut value_target = None::<(Cow<'static, str>, bool, bool)>;
    let mut ordered = OrderedCells::default();
    let mut plan = None;
    let mut parameter_wire = None::<crate::WireType>;
    let mut value = String::new();
    let mut blob = None;
    let mut depth = 0usize;
    let mut datasets = 0usize;
    let mut columns = 0usize;
    let mut rows = 0usize;
    loop {
        let prefix = if let Some(blob) = &mut blob {
            reader.blob_text(blob)?
        } else {
            0
        };
        let encoding = reader.decoder();
        let event = reader.next(&mut buffer);
        if let Ok(event) = &event {
            rules.check(event)?;
        }
        match event {
            Ok(Event::Start(start)) => {
                depth += 1;
                if depth > limits.max_depth {
                    return Err(Error::from(DecodeError::Limit("max_depth")));
                }
                if depth == 2
                    && !matches!(
                        start.local_name().as_ref(),
                        b"Parameters" | b"Datasets" | b"Dataset" | b"Parameter"
                    )
                {
                    let local_name = start.local_name();
                    let id = std::str::from_utf8(local_name.as_ref()).map_err(|_| {
                        Error::from(DecodeError::message("invalid XML root member"))
                    })?;
                    decoder.unknown_root_member(id)?;
                }
                match start.local_name().as_ref() {
                    b"Dataset" => {
                        datasets += 1;
                        if datasets > limits.max_datasets {
                            return Err(Error::from(DecodeError::Limit("max_datasets")));
                        }
                        let id = attr(encoding, &start, b"id")?
                            .filter(|id| !id.is_empty())
                            .ok_or_else(|| {
                                Error::from(DecodeError::message("dataset id is required"))
                            })?;
                        decoder.dataset_begin(&id)?;
                        if let Some(active) = &mut row {
                            ordered.restore(active);
                        }
                        plan = decoder.ordered_dataset(&id);
                        ordered.has_blob = plan.as_ref().is_some_and(|plan| {
                            plan.fields.iter().any(|f| f.wire == WireType::Blob)
                        });
                        dataset = Some(id.into_owned());
                        dataset_columns.clear();
                        dataset_const_columns.clear();
                        columns = 0;
                        rows = 0;
                    }
                    b"Column" => {
                        columns += 1;
                        if columns > limits.max_columns {
                            return Err(Error::from(DecodeError::Limit("max_columns")));
                        }
                        if let Some(id) = attr(encoding, &start, b"id")? {
                            if dataset_columns.iter().any(|(column, _)| column == &id) {
                                return Err(Error::from(DecodeError::message(
                                    "duplicate XML column id",
                                )));
                            }
                            let wire = parse_wire(attr(encoding, &start, b"type")?.as_deref())?;
                            ordered.has_blob |= wire == WireType::Blob;
                            dataset_columns.push((id.into_owned(), wire));
                        }
                    }
                    b"ConstColumn" => {
                        columns += 1;
                        if columns > limits.max_columns {
                            return Err(Error::from(DecodeError::Limit("max_columns")));
                        }
                        let id = attr(encoding, &start, b"id")?
                            .unwrap_or_default()
                            .into_owned();
                        let wire = parse_wire(attr(encoding, &start, b"type")?.as_deref())?;
                        // The drivers fail on a BLOB constant without a value attribute.
                        let declared = attr(encoding, &start, b"value")?;
                        if wire == WireType::Blob && declared.is_none() {
                            return Err(Error::from(DecodeError::message(
                                "BLOB ConstColumn has no value",
                            )));
                        }
                        if dataset_columns.iter().any(|(column, _)| column == &id)
                            || dataset_const_columns
                                .iter()
                                .any(|(column, _, _)| column == &id)
                        {
                            return Err(Error::from(DecodeError::message(
                                "duplicate XML column id",
                            )));
                        }
                        ordered.has_blob |= wire == WireType::Blob;
                        dataset_columns.push((id.clone(), wire));
                        let raw = if is_null(encoding, &start)? || declared.is_none() {
                            RawValue::Null
                        } else {
                            let value = declared.unwrap_or_default().into_owned();
                            enforce_scalar_limit(&value, limits)?;
                            RawValue::Text(value)
                        };
                        dataset_const_columns.push((
                            id,
                            wire,
                            optimize_raw(raw, Some(wire), limits)?,
                        ));
                    }
                    b"Row" => {
                        ordered.values.clear();
                        ordered.fields = plan.as_ref().map_or(&[][..], |p| p.fields);
                        row = Some(RawRow {
                            row_type: parse_row_type(attr(encoding, &start, b"type")?.as_deref())?,
                            values: Vec::new(),
                            original: None,
                        })
                    }
                    b"OrgRow" => {
                        if row.is_none() {
                            return Err(Error::from(DecodeError::message("OrgRow outside Row")));
                        }
                        if let Some(current) = row.as_mut() {
                            current.original = Some(Vec::new());
                        }
                        in_original = true;
                    }
                    b"Col" if row.is_some() => {
                        let (id, null) = col_attrs(encoding, &start)?;
                        let id = ordered.id(id);
                        // An ordered id without any BLOB column needs no lookup.
                        let plain =
                            !ordered.has_blob && !in_original && matches!(id, Cow::Borrowed(_));
                        if !plain
                            && !null
                            && !T::schema().fields.is_empty()
                            && ordered.wire::<T>(
                                row.as_ref().unwrap(),
                                in_original,
                                dataset.as_deref(),
                                &dataset_columns,
                                &id,
                            ) == Some(WireType::Blob)
                        {
                            blob = Some(BlobDecoder::new(limits));
                        } else if blob.is_some() {
                            blob = None;
                        }
                        value_target = Some((id, true, null))
                    }
                    b"Parameter" => {
                        value.clear();
                        let id = attr(encoding, &start, b"id")?
                            .filter(|id| !id.is_empty())
                            .ok_or_else(|| {
                                Error::from(DecodeError::message("parameter id is required"))
                            })?;
                        let null = is_null(encoding, &start)?;
                        blob = (!null && crate::parameter_wire::<T>(&id) == Some(WireType::Blob))
                            .then(|| BlobDecoder::new(limits));
                        value_target = Some((Cow::Owned(id.into_owned()), false, null));
                        parameter_wire = attr(encoding, &start, b"type")?
                            .as_deref()
                            .map(|wire| parse_wire(Some(wire)))
                            .transpose()?;
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(text)) if value_target.is_some() => {
                let decoded = text.decode().map_err(|error| {
                    let mut message = format!("invalid XML text: {error}");
                    // quick-xml only sees the suffix after the streamed prefix.
                    if prefix != 0 {
                        if let Err(e) = std::str::from_utf8(&text) {
                            message = message.replace(
                                &format!("index {}", e.valid_up_to()),
                                &format!("index {}", prefix + e.valid_up_to()),
                            );
                        }
                    }
                    DecodeError::message(message)
                })?;
                append_normalized(&mut value, blob.as_mut(), &decoded)?;
                if value.len() > limits.max_scalar_bytes {
                    return Err(Error::from(DecodeError::Limit("max_scalar_bytes")));
                }
            }
            Ok(Event::GeneralRef(reference)) => {
                let decoded = reference.decode().map_err(|error| {
                    Error::from(DecodeError::message(format!(
                        "invalid XML character reference: {error}"
                    )))
                })?;
                if let Some(character) = reference.resolve_char_ref().map_err(|error| {
                    Error::from(DecodeError::message(format!(
                        "invalid XML character reference: {error}"
                    )))
                })? {
                    value.push(character);
                } else if let Some(entity) = resolve_predefined_entity(&decoded) {
                    value.push_str(entity);
                } else {
                    value.push_str(
                        unescape(&format!("&{decoded};"))
                            .map_err(|error| {
                                Error::from(DecodeError::message(format!(
                                    "invalid XML entity: {error}"
                                )))
                            })?
                            .as_ref(),
                    );
                }
                if value.len() > limits.max_scalar_bytes {
                    return Err(Error::from(DecodeError::Limit("max_scalar_bytes")));
                }
            }
            Ok(Event::CData(text)) if value_target.is_some() => {
                let text = std::str::from_utf8(&text).map_err(|error| {
                    Error::from(DecodeError::message(format!("invalid XML CDATA: {error}")))
                })?;
                append_normalized(&mut value, blob.as_mut(), text)?;
                if value.len() > limits.max_scalar_bytes {
                    return Err(Error::from(DecodeError::Limit("max_scalar_bytes")));
                }
            }
            Ok(Event::Empty(start)) => {
                if depth == 1
                    && !matches!(
                        start.local_name().as_ref(),
                        b"Parameters" | b"Datasets" | b"Dataset" | b"Parameter"
                    )
                {
                    let local_name = start.local_name();
                    let id = std::str::from_utf8(local_name.as_ref()).map_err(|_| {
                        Error::from(DecodeError::message("invalid XML root member"))
                    })?;
                    decoder.unknown_root_member(id)?;
                }
                match start.local_name().as_ref() {
                    b"Parameter" => {
                        let id = attr(encoding, &start, b"id")?
                            .filter(|id| !id.is_empty())
                            .ok_or_else(|| {
                                Error::from(DecodeError::message("parameter id is required"))
                            })?;
                        let declared_wire = attr(encoding, &start, b"type")?;
                        let wire = if let Some(field) = T::schema().fields.iter().find(|field| {
                            field.kind == crate::RootFieldKind::Parameter && field.id == id
                        }) {
                            Some(field.wire)
                        } else {
                            declared_wire
                                .as_deref()
                                .map(|wire| parse_wire(Some(wire)))
                                .transpose()?
                        };
                        let raw = if is_null(encoding, &start)? {
                            RawValue::Null
                        } else {
                            RawValue::Text(String::new())
                        };
                        let raw = optimize_for::<T>(raw, wire, limits)?;
                        decoder.parameter_owned(&id, raw)?;
                        decoder.parameter_wire(wire)?;
                    }
                    b"Row" => {
                        let current = RawRow {
                            row_type: parse_row_type(attr(encoding, &start, b"type")?.as_deref())?,
                            values: Vec::new(),
                            original: None,
                        };
                        rows += 1;
                        if rows > limits.max_rows {
                            return Err(Error::from(DecodeError::Limit("max_rows")));
                        }
                        decoder.dataset_row(dataset.as_deref().unwrap_or_default(), current)?;
                    }
                    b"OrgRow" => {
                        // A self-closing OrgRow carries no original values.
                        in_original = false;
                    }
                    b"Dataset" => {
                        datasets += 1;
                        if datasets > limits.max_datasets {
                            return Err(Error::from(DecodeError::Limit("max_datasets")));
                        }
                        let id = attr(encoding, &start, b"id")?.ok_or_else(|| {
                            Error::from(DecodeError::message("dataset id is required"))
                        })?;
                        decoder.dataset_begin(&id)?;
                        decoder.dataset_columns(&id, &[])?;
                        columns = 0;
                        rows = 0;
                    }
                    b"Column" => {
                        columns += 1;
                        if columns > limits.max_columns {
                            return Err(Error::from(DecodeError::Limit("max_columns")));
                        }
                        if let Some(id) = attr(encoding, &start, b"id")? {
                            if dataset_columns.iter().any(|(column, _)| column == &id) {
                                return Err(Error::from(DecodeError::message(
                                    "duplicate XML column id",
                                )));
                            }
                            let wire = parse_wire(attr(encoding, &start, b"type")?.as_deref())?;
                            ordered.has_blob |= wire == WireType::Blob;
                            dataset_columns.push((id.into_owned(), wire));
                        }
                    }
                    b"ConstColumn" => {
                        columns += 1;
                        if columns > limits.max_columns {
                            return Err(Error::from(DecodeError::Limit("max_columns")));
                        }
                        let id = attr(encoding, &start, b"id")?
                            .unwrap_or_default()
                            .into_owned();
                        let wire = parse_wire(attr(encoding, &start, b"type")?.as_deref())?;
                        // The drivers fail on a BLOB constant without a value attribute.
                        let declared = attr(encoding, &start, b"value")?;
                        if wire == WireType::Blob && declared.is_none() {
                            return Err(Error::from(DecodeError::message(
                                "BLOB ConstColumn has no value",
                            )));
                        }
                        if dataset_columns.iter().any(|(column, _)| column == &id)
                            || dataset_const_columns
                                .iter()
                                .any(|(column, _, _)| column == &id)
                        {
                            return Err(Error::from(DecodeError::message(
                                "duplicate XML column id",
                            )));
                        }
                        ordered.has_blob |= wire == WireType::Blob;
                        dataset_columns.push((id.clone(), wire));
                        let raw = if is_null(encoding, &start)? {
                            RawValue::Null
                        } else if declared.is_none() {
                            RawValue::Missing
                        } else {
                            let value = declared.unwrap_or_default().into_owned();
                            enforce_scalar_limit(&value, limits)?;
                            RawValue::Text(value)
                        };
                        dataset_const_columns.push((
                            id,
                            wire,
                            optimize_for::<T>(raw, Some(wire), limits)?,
                        ));
                    }
                    b"Col" => {
                        if let Some(current) = row.as_mut() {
                            let (id, null) = col_attrs(encoding, &start)?;
                            let raw = if null {
                                RawValue::Null
                            } else {
                                RawValue::Text(String::new())
                            };
                            let wire = ordered.wire::<T>(
                                current,
                                in_original,
                                dataset.as_deref(),
                                &dataset_columns,
                                &id,
                            );
                            ordered.push(
                                current,
                                in_original,
                                ordered.id(id),
                                optimize_for::<T>(raw, wire, limits)?,
                            );
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::End(end)) => {
                match end.local_name().as_ref() {
                    b"Col" | b"Parameter" => {
                        if let Some((id, is_col, null)) = value_target.take() {
                            let raw = if null {
                                RawValue::Null
                            } else if let Some(blob) = blob.take() {
                                RawValue::Bytes(blob.finish()?)
                            } else {
                                RawValue::Text(std::mem::take(&mut value))
                            };
                            if is_col {
                                if let Some(current) = row.as_mut() {
                                    ordered.push(current, in_original, id, raw);
                                }
                            } else {
                                decoder.parameter_owned(&id, raw)?;
                                decoder.parameter_wire(parameter_wire.take())?;
                            }
                        }
                    }
                    b"Row" => {
                        if let Some(current) = row.take() {
                            rows += 1;
                            if rows > limits.max_rows {
                                return Err(Error::from(DecodeError::Limit("max_rows")));
                            }
                            if let Some(plan) = plan.as_ref().filter(|_| !ordered.fields.is_empty())
                            {
                                (plan.push)(&mut decoder, &mut ordered.values)?;
                            } else {
                                decoder
                                    .dataset_row(dataset.as_deref().unwrap_or_default(), current)?;
                            }
                        }
                    }
                    b"OrgRow" => in_original = false,
                    b"Dataset" => {
                        let dataset_id = dataset.as_deref().unwrap_or_default();
                        for (column, wire, value) in &dataset_const_columns {
                            decoder.dataset_const_column(dataset_id, column, *wire, value)?;
                        }
                        decoder.dataset_columns(dataset_id, &dataset_columns)?;
                        if let Some(active) = &mut row {
                            ordered.restore(active);
                        }
                        plan = None;
                        dataset = None;
                    }
                    _ => {}
                }
                depth = depth.saturating_sub(1);
            }
            Ok(Event::DocType(_)) => {
                return Err(Error::from(DecodeError::message(
                    "DOCTYPE/DTD is not permitted",
                )))
            }
            Ok(Event::Eof) => break,
            Err(error) => {
                return Err(Error::from(DecodeError::message(format!(
                    "malformed XML: {error}"
                ))))
            }
            _ => {}
        }
        if let Some(blob) = &mut blob {
            if !value.is_empty() {
                blob.push(value.as_bytes())?;
                value.clear();
            }
        }
        buffer.clear();
    }
    if exhausted(reader.into_inner()) {
        return Err(Error::from(DecodeError::Limit("max_document_bytes")));
    }
    if depth != 0 {
        return Err(Error::from(DecodeError::message(
            "malformed XML: unclosed element",
        )));
    }
    rules.finish()?;
    decoder.finish()
}

fn parse_row_type(value: Option<&str>) -> Result<RowType> {
    let Some(value) = value else {
        return Ok(RowType::Normal);
    };
    match value.to_ascii_uppercase().as_str() {
        "N" | "NORMAL" => Ok(RowType::Normal),
        "I" | "INSERT" => Ok(RowType::Insert),
        "U" | "UPDATE" => Ok(RowType::Update),
        "D" | "DELETE" => Ok(RowType::Delete),
        _ => Err(Error::from(DecodeError::message("invalid row type"))),
    }
}

#[allow(dead_code)]
fn optimize_for<T: XapiRoot>(
    raw: RawValue,
    wire: Option<crate::WireType>,
    limits: Limits,
) -> Result<RawValue> {
    if T::schema().fields.is_empty() {
        Ok(raw)
    } else {
        optimize_raw(raw, wire, limits)
    }
}

fn parse_wire(value: Option<&str>) -> Result<crate::WireType> {
    let value = value.unwrap_or("STRING");
    let mut name = [0; "BIGDECIMAL".len()];
    if value.len() > name.len() {
        return Ok(WireType::String);
    }
    let name = &mut name[..value.len()];
    name.copy_from_slice(value.as_bytes());
    name.make_ascii_uppercase();
    match std::str::from_utf8(name).unwrap_or_default() {
        "STRING" | "STRING(L)" => Ok(crate::WireType::String),
        "INT" => Ok(crate::WireType::Int),
        "LONG" => Ok(crate::WireType::Long),
        "FLOAT" => Ok(crate::WireType::Float),
        "DOUBLE" => Ok(crate::WireType::Double),
        "DECIMAL" => Ok(crate::WireType::Decimal),
        "BIGDECIMAL" => Ok(crate::WireType::BigDecimal),
        "DATE" => Ok(crate::WireType::Date),
        "TIME" => Ok(crate::WireType::Time),
        "DATETIME" => Ok(crate::WireType::DateTime),
        "BLOB" => Ok(crate::WireType::Blob),
        "BOOLEAN" | "BOOL" => Ok(crate::WireType::Boolean),
        _ => Ok(crate::WireType::String),
    }
}

// quick-xml normally allocates a duplicate-key list per element. Check the
// first few names on the stack, replaying the checked iterator for larger
// tags and duplicates so errors and their offsets stay identical.
fn attributes<'a>(
    start: &'a BytesStart<'_>,
) -> impl Iterator<
    Item = std::result::Result<
        quick_xml::events::attributes::Attribute<'a>,
        quick_xml::events::attributes::AttrError,
    >,
> {
    let mut iter = start.attributes();
    iter.with_checks(false);
    let mut keys = [&[][..]; 4];
    let mut count = 0;
    let mut checked = false;
    std::iter::from_fn(move || {
        let item = iter.next()?;
        if !checked {
            if let Ok(attr) = &item {
                if count == keys.len() || keys[..count].contains(&attr.key.into_inner()) {
                    iter = start.attributes();
                    checked = true;
                    return iter.nth(count);
                }
                keys[count] = attr.key.into_inner();
                count += 1;
            }
        }
        Some(item)
    })
}

fn col_attrs<'a>(
    encoding: quick_xml::encoding::Decoder,
    start: &'a BytesStart<'_>,
) -> Result<(Cow<'a, str>, bool)> {
    let mut id = None;
    let mut null = None;
    let mut is_null = None;
    for item in attributes(start) {
        let item = item.map_err(|error| malformed(format!("invalid XML attribute: {error}")))?;
        let key = item.key.local_name();
        let slot = match key.as_ref() {
            b"id" => &mut id,
            b"null" => &mut null,
            b"isNull" => &mut is_null,
            _ => continue,
        };
        if slot.is_none() {
            *slot = Some(
                item.decoded_and_normalized_value(XmlVersion::Implicit1_0, encoding)
                    .map_err(|error| malformed(format!("invalid XML attribute value: {error}")))?,
            );
        }
    }
    Ok((
        id.unwrap_or_default(),
        null.as_deref() == Some("true") || is_null.as_deref() == Some("true"),
    ))
}

fn attr<'a>(
    encoding: quick_xml::encoding::Decoder,
    start: &'a BytesStart<'_>,
    key: &[u8],
) -> Result<Option<Cow<'a, str>>> {
    for item in attributes(start) {
        let item = item.map_err(|error| {
            Error::from(DecodeError::message(format!(
                "invalid XML attribute: {error}"
            )))
        })?;
        if item.key.local_name().as_ref() == key {
            return item
                .decoded_and_normalized_value(XmlVersion::Implicit1_0, encoding)
                .map(Some)
                .map_err(|error| {
                    Error::from(DecodeError::message(format!(
                        "invalid XML attribute value: {error}"
                    )))
                });
        }
    }
    Ok(None)
}

fn is_null(encoding: quick_xml::encoding::Decoder, start: &BytesStart<'_>) -> Result<bool> {
    Ok(attr(encoding, start, b"null")?.as_deref() == Some("true")
        || attr(encoding, start, b"isNull")?.as_deref() == Some("true"))
}

fn append_normalized(value: &mut String, blob: Option<&mut BlobDecoder>, text: &str) -> Result<()> {
    if let Some(blob) = blob {
        blob.reserve(text.as_bytes());
        normalized(text, |piece| blob.push(piece.as_bytes()))?;
    } else if !text.contains('\r') {
        value.push_str(text);
    } else {
        normalized(text, |piece| {
            value.push_str(piece);
            Ok(())
        })?;
    }
    Ok(())
}

/// Character references are read separately, so `&#13;` stays a carriage return.
fn normalized(
    mut text: &str,
    mut push: impl FnMut(&str) -> std::result::Result<(), DecodeError>,
) -> std::result::Result<(), DecodeError> {
    while let Some((head, tail)) = text.split_once('\r') {
        push(head)?;
        push("\n")?;
        text = tail.strip_prefix('\n').unwrap_or(tail);
    }
    push(text)
}

/// Document-level rules the event reader leaves to its caller.
#[derive(Default)]
struct DocumentRules {
    depth: usize,
    closed: bool,
    root_seen: bool,
    leading_whitespace: bool,
    prefixes: Vec<(usize, Vec<u8>)>,
}

impl DocumentRules {
    fn check(&mut self, event: &Event<'_>) -> Result<()> {
        match event {
            Event::Decl(_) if self.leading_whitespace => Err(malformed(
                "XML declaration must be at the start of the document",
            )),
            Event::Start(start) => {
                self.open(start)?;
                self.depth += 1;
                Ok(())
            }
            Event::Empty(start) => {
                self.open(start)?;
                self.close_scope();
                Ok(())
            }
            Event::End(_) => {
                self.depth = self.depth.saturating_sub(1);
                self.close_scope();
                Ok(())
            }
            Event::Text(text) if self.depth == 0 => {
                if !text
                    .iter()
                    .all(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r'))
                {
                    return Err(malformed("text outside the root element"));
                }
                self.leading_whitespace = !self.closed;
                Ok(())
            }
            Event::CData(_) | Event::GeneralRef(_) if self.depth == 0 => {
                Err(malformed("text outside the root element"))
            }
            Event::GeneralRef(reference) => match reference.resolve_char_ref() {
                Ok(Some(character)) if !is_xml_char(character) => Err(malformed(
                    "character reference to a character XML does not allow",
                )),
                _ => Ok(()),
            },
            _ => Ok(()),
        }
    }

    fn open(&mut self, start: &BytesStart<'_>) -> Result<()> {
        if self.closed {
            return Err(malformed("more than one root element"));
        }
        self.root_seen |= start.local_name().as_ref() == b"Root";
        // Most elements have no colon anywhere, so they skip the attribute walk.
        if start.contains(&b':') {
            self.check_prefixes(start)?;
        }
        Ok(())
    }

    fn close_scope(&mut self) {
        while self
            .prefixes
            .last()
            .is_some_and(|(depth, _)| *depth >= self.depth)
        {
            self.prefixes.pop();
        }
        self.closed = self.depth == 0;
    }

    fn check_prefixes(&mut self, start: &BytesStart<'_>) -> Result<()> {
        let mut names = Vec::new();
        let name = start.name().into_inner();
        if name.contains(&b':') {
            names.push(name);
        }
        for attribute in attributes(start) {
            let attribute =
                attribute.map_err(|error| malformed(format!("invalid XML attribute: {error}")))?;
            let key = attribute.key.into_inner();
            match key.strip_prefix(b"xmlns:") {
                Some(prefix) => self.prefixes.push((self.depth, prefix.to_vec())),
                None if key.contains(&b':') => names.push(key),
                None => {}
            }
        }
        for name in &names {
            let Some(colon) = name.iter().position(|byte| *byte == b':') else {
                continue;
            };
            let prefix = &name[..colon];
            if prefix != b"xml" && !self.prefixes.iter().any(|(_, known)| known == prefix) {
                return Err(malformed(format!(
                    "undeclared XML prefix {:?}",
                    String::from_utf8_lossy(prefix)
                )));
            }
        }
        Ok(())
    }

    fn finish(&self) -> Result<()> {
        if self.root_seen {
            Ok(())
        } else {
            Err(malformed("root element must be Root"))
        }
    }
}

fn malformed(message: impl Into<String>) -> Error {
    Error::from(DecodeError::message(format!(
        "malformed XML: {}",
        message.into()
    )))
}

fn is_xml_char(character: char) -> bool {
    matches!(character, '\t' | '\n' | '\r' | '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..)
}

fn enforce_scalar_limit(value: &str, limits: Limits) -> Result<()> {
    if value.len() > limits.max_scalar_bytes {
        return Err(Error::from(DecodeError::Limit("max_scalar_bytes")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stack_attribute_checks_match_quick_xml() {
        for attrs in [
            "id='a' id='b'",
            "a='1' b='2' c='3' d='4' e='5' f='6'",
            "a='1' b='2' c='3' d='4' e='5' b='6'",
            "id='a' invalid",
            "a:id='a' b:id='b'",
        ] {
            let start = BytesStart::from_content(format!("Col {attrs}"), 3);
            assert_eq!(
                attributes(&start).collect::<Vec<_>>(),
                start.attributes().collect::<Vec<_>>()
            );
        }
    }
}
