use std::{collections::HashSet, io::Read};

use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::value::RawValue;
use std::fmt;

use crate::{
    optimize_raw, DecodeError, Error, RawRow, RawValue as XValue, Result, RowType, WireType,
    XapiRoot, XapiRootDecoder,
};

pub fn decode_stream<T: XapiRoot, R: Read>(
    reader: R,
    limits: crate::Limits,
    strict: bool,
) -> Result<T> {
    let mut limited = reader.take(limits.max_document_bytes.saturating_add(1));
    let depth_reader = JsonDepthReader {
        inner: &mut limited,
        state: JsonDepth::new(limits.max_depth),
    };
    let mut deserializer = serde_json::Deserializer::from_reader(depth_reader);
    let decoder = parse::<T>(&mut deserializer, limits, strict)?;
    if limited.limit() == 0 {
        return Err(Error::from(DecodeError::Limit("max_document_bytes")));
    }
    decoder.finish()
}

pub(crate) fn decode_slice<T: XapiRoot>(bytes: &[u8]) -> Result<T> {
    let limits = crate::Limits::default();
    if bytes.len() as u64 > limits.max_document_bytes {
        return Err(Error::from(DecodeError::Limit("max_document_bytes")));
    }
    JsonDepth::new(limits.max_depth)
        .check(bytes)
        .map_err(|_| Error::from(DecodeError::Limit("max_depth")))?;
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    parse::<T>(&mut deserializer, limits, false)?.finish()
}

fn parse<'de, T: XapiRoot>(
    deserializer: impl Deserializer<'de, Error = serde_json::Error>,
    limits: crate::Limits,
    strict: bool,
) -> Result<T::Decoder> {
    let mut decoder = T::decoder(strict, limits);
    deserializer
        .deserialize_any(RootVisitor::<T> {
            decoder: &mut decoder,
            limits,
            strict,
        })
        .map_err(|error| {
            if error.to_string().contains("limit exceeded: max_depth") {
                Error::from(DecodeError::Limit("max_depth"))
            } else {
                json_error(error)
            }
        })?;
    Ok(decoder)
}

struct JsonDepthReader<R> {
    inner: R,
    state: JsonDepth,
}

impl<R: Read> Read for JsonDepthReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let count = self.inner.read(buffer)?;
        self.state.check(&buffer[..count])?;
        Ok(count)
    }
}

struct JsonDepth {
    max_depth: usize,
    depth: usize,
    in_string: bool,
    escaped: bool,
}

impl JsonDepth {
    fn new(max_depth: usize) -> Self {
        Self {
            max_depth,
            depth: 0,
            in_string: false,
            escaped: false,
        }
    }
    fn check(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        let mut bytes = bytes.iter().copied();
        loop {
            let next = if self.in_string && !self.escaped {
                bytes.find(|b| matches!(b, b'"' | b'\\'))
            } else {
                bytes.next()
            };
            let Some(byte) = next else { return Ok(()) };
            if self.in_string {
                if self.escaped {
                    self.escaped = false;
                } else if byte == b'\\' {
                    self.escaped = true;
                } else if byte == b'"' {
                    self.in_string = false;
                }
                continue;
            }
            match byte {
                b'"' => self.in_string = true,
                b'{' | b'[' => {
                    self.depth += 1;
                    if self.depth > self.max_depth {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "limit exceeded: max_depth",
                        ));
                    }
                }
                b'}' | b']' => self.depth = self.depth.saturating_sub(1),
                _ => {}
            }
        }
    }
}

struct RootVisitor<'a, T: XapiRoot> {
    decoder: &'a mut T::Decoder,
    limits: crate::Limits,
    strict: bool,
}
impl<'de, T: XapiRoot> Visitor<'de> for RootVisitor<'_, T> {
    type Value = ();
    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an XAPI JSON root object")
    }
    fn visit_map<A: MapAccess<'de>>(
        self,
        mut map: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let mut seen = HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !seen.insert(key.to_ascii_lowercase()) {
                return Err(de::Error::custom("duplicate JSON object key"));
            }
            let normalized = key.to_ascii_lowercase();
            match normalized.as_str() {
                "version" => {
                    let version = map.next_value::<String>()?;
                    if self.strict && version != "1.0" {
                        return Err(de::Error::custom("unsupported Nexacro JSON version"));
                    }
                }
                "parameters" => {
                    map.next_value_seed(ParametersSeed::<T> {
                        decoder: self.decoder,
                        limits: self.limits,
                    })?;
                }
                "datasets" => {
                    map.next_value_seed(DatasetsSeed::<T> {
                        decoder: self.decoder,
                        limits: self.limits,
                    })?;
                }
                _ => {
                    self.decoder
                        .unknown_root_member(&key)
                        .map_err(de::Error::custom)?;
                    let _: IgnoredAny = map.next_value()?;
                }
            }
        }
        Ok(())
    }
}

struct ParametersSeed<'a, T: XapiRoot> {
    decoder: &'a mut T::Decoder,
    limits: crate::Limits,
}
impl<'de, T: XapiRoot> DeserializeSeed<'de> for ParametersSeed<'_, T> {
    type Value = ();
    fn deserialize<E: de::Deserializer<'de>>(
        self,
        deserializer: E,
    ) -> std::result::Result<(), E::Error> {
        deserializer.deserialize_any(ParametersVisitor::<T> {
            decoder: self.decoder,
            limits: self.limits,
        })
    }
}
struct ParametersVisitor<'a, T: XapiRoot> {
    decoder: &'a mut T::Decoder,
    limits: crate::Limits,
}
impl<'de, T: XapiRoot> Visitor<'de> for ParametersVisitor<'_, T> {
    type Value = ();
    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("XAPI parameters object or array")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<(), A::Error> {
        let mut seen = HashSet::new();
        while let Some(id) = map.next_key::<String>()? {
            if !seen.insert(id.clone()) {
                return Err(de::Error::custom("duplicate JSON object key"));
            }
            let raw: Box<RawValue> = map.next_value()?;
            let value = raw_scalar(raw, self.limits).map_err(de::Error::custom)?;
            let value = optimize_for::<T>(value, parameter_wire::<T>(&id), self.limits)
                .map_err(de::Error::custom)?;
            self.decoder
                .parameter(&id, &value)
                .map_err(de::Error::custom)?;
        }
        Ok(())
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<(), A::Error> {
        while seq
            .next_element_seed(ParameterItemSeed::<T> {
                decoder: self.decoder,
                limits: self.limits,
            })?
            .is_some()
        {}
        Ok(())
    }
}
struct ParameterItemSeed<'a, T: XapiRoot> {
    decoder: &'a mut T::Decoder,
    limits: crate::Limits,
}
impl<'de, T: XapiRoot> DeserializeSeed<'de> for ParameterItemSeed<'_, T> {
    type Value = ();
    fn deserialize<E: de::Deserializer<'de>>(
        self,
        deserializer: E,
    ) -> std::result::Result<(), E::Error> {
        deserializer.deserialize_map(ParameterItemVisitor::<T> {
            decoder: self.decoder,
            limits: self.limits,
        })
    }
}
struct ParameterItemVisitor<'a, T: XapiRoot> {
    decoder: &'a mut T::Decoder,
    limits: crate::Limits,
}
impl<'de, T: XapiRoot> Visitor<'de> for ParameterItemVisitor<'_, T> {
    type Value = ();
    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an XAPI parameter")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<(), A::Error> {
        let mut id = None;
        let mut value = None;
        let mut seen = HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            let normalized = key.to_ascii_lowercase();
            if !seen.insert(normalized.clone()) {
                return Err(de::Error::custom("duplicate JSON object key"));
            }
            match normalized.as_str() {
                "id" => id = Some(map.next_value::<String>()?),
                "value" | "val" => value = Some(map.next_value::<Box<RawValue>>()?),
                _ => {
                    let _: IgnoredAny = map.next_value()?;
                }
            }
        }
        let id = id.ok_or_else(|| de::Error::custom("parameter id is required"))?;
        let value = value
            .map(|raw| raw_scalar(raw, self.limits).map_err(de::Error::custom))
            .transpose()?
            .unwrap_or(XValue::Missing);
        let value = optimize_for::<T>(value, parameter_wire::<T>(&id), self.limits)
            .map_err(de::Error::custom)?;
        self.decoder
            .parameter(&id, &value)
            .map_err(de::Error::custom)
    }
}

struct DatasetsSeed<'a, T: XapiRoot> {
    decoder: &'a mut T::Decoder,
    limits: crate::Limits,
}
impl<'de, T: XapiRoot> DeserializeSeed<'de> for DatasetsSeed<'_, T> {
    type Value = ();
    fn deserialize<E: de::Deserializer<'de>>(
        self,
        deserializer: E,
    ) -> std::result::Result<(), E::Error> {
        deserializer.deserialize_seq(DatasetsVisitor::<T> {
            decoder: self.decoder,
            limits: self.limits,
            count: 0,
        })
    }
}
struct DatasetsVisitor<'a, T: XapiRoot> {
    decoder: &'a mut T::Decoder,
    limits: crate::Limits,
    count: usize,
}
impl<'de, T: XapiRoot> Visitor<'de> for DatasetsVisitor<'_, T> {
    type Value = ();
    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an XAPI datasets array")
    }
    fn visit_seq<A: SeqAccess<'de>>(mut self, mut seq: A) -> std::result::Result<(), A::Error> {
        while seq
            .next_element_seed(DatasetSeed::<T> {
                decoder: self.decoder,
                limits: self.limits,
            })?
            .is_some()
        {
            self.count += 1;
            if self.count > self.limits.max_datasets {
                return Err(de::Error::custom("limit exceeded: max_datasets"));
            }
        }
        Ok(())
    }
}
struct DatasetSeed<'a, T: XapiRoot> {
    decoder: &'a mut T::Decoder,
    limits: crate::Limits,
}
impl<'de, T: XapiRoot> DeserializeSeed<'de> for DatasetSeed<'_, T> {
    type Value = ();
    fn deserialize<E: de::Deserializer<'de>>(
        self,
        deserializer: E,
    ) -> std::result::Result<(), E::Error> {
        deserializer.deserialize_map(DatasetVisitor::<T> {
            decoder: self.decoder,
            limits: self.limits,
            id: None,
            begun: false,
            columns: Vec::new(),
            const_columns: Vec::new(),
            rows: Vec::new(),
        })
    }
}
struct DatasetVisitor<'a, T: XapiRoot> {
    decoder: &'a mut T::Decoder,
    limits: crate::Limits,
    id: Option<String>,
    begun: bool,
    columns: Vec<(String, WireType)>,
    const_columns: Vec<(String, WireType, XValue)>,
    rows: Vec<RawRow>,
}
impl<'de, T: XapiRoot> Visitor<'de> for DatasetVisitor<'_, T> {
    type Value = ();
    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an XAPI dataset object")
    }
    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> std::result::Result<(), A::Error> {
        let mut seen = HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            let normalized = key.to_ascii_lowercase();
            if !seen.insert(normalized.clone()) {
                return Err(de::Error::custom("duplicate JSON object key"));
            }
            match normalized.as_str() {
                "id" => {
                    let id = map.next_value::<String>()?;
                    self.decoder.dataset_begin(&id).map_err(de::Error::custom)?;
                    self.begun = true;
                    self.id = Some(id);
                }
                "columninfo" | "columns" => {
                    let info = map.next_value_seed(ColumnInfoSeed {
                        limits: self.limits,
                    })?;
                    self.columns = info.columns;
                    self.const_columns = info.const_columns;
                }
                "rows" => {
                    if let Some(id) = self.id.as_deref() {
                        map.next_value_seed(RowsDispatchSeed::<T> {
                            decoder: self.decoder,
                            dataset: id,
                            columns: &self.columns,
                            has_blob: self.columns.iter().any(|(_, wire)| *wire == WireType::Blob)
                                || T::dataset_has_blob(id),
                            limits: self.limits,
                        })?;
                    } else {
                        self.rows = map.next_value_seed(RowsSeed {
                            limits: self.limits,
                        })?;
                    }
                }
                _ => {
                    let _: IgnoredAny = map.next_value()?;
                }
            }
        }
        let id = self
            .id
            .ok_or_else(|| de::Error::custom("dataset id is required"))?;
        if !self.begun {
            self.decoder.dataset_begin(&id).map_err(de::Error::custom)?;
        }
        let regular = self.columns.len();
        let mut all_columns = self.columns;
        all_columns.extend(
            self.const_columns
                .iter()
                .map(|(id, wire, _)| (id.clone(), *wire)),
        );
        self.decoder
            .dataset_columns(&id, &all_columns)
            .map_err(de::Error::custom)?;
        for (column, wire, value) in &self.const_columns {
            self.decoder
                .dataset_const_column(&id, column, *wire, value)
                .map_err(de::Error::custom)?;
        }
        if self.rows.is_empty() {
            return Ok(());
        }
        let columns = &all_columns[..regular];
        let has_blob =
            columns.iter().any(|(_, wire)| *wire == WireType::Blob) || T::dataset_has_blob(&id);
        for row in self.rows {
            let row = optimize_row::<T>(&id, row, columns, has_blob, self.limits)
                .map_err(de::Error::custom)?;
            self.decoder
                .dataset_row(&id, row)
                .map_err(de::Error::custom)?;
        }
        Ok(())
    }
}
struct ColumnInfoSeed {
    limits: crate::Limits,
}
struct ColumnInfoData {
    columns: Vec<(String, WireType)>,
    const_columns: Vec<(String, WireType, XValue)>,
}
impl<'de> DeserializeSeed<'de> for ColumnInfoSeed {
    type Value = ColumnInfoData;
    fn deserialize<E: de::Deserializer<'de>>(
        self,
        deserializer: E,
    ) -> std::result::Result<Self::Value, E::Error> {
        deserializer.deserialize_any(ColumnInfoVisitor {
            limits: self.limits,
            count: 0,
        })
    }
}
struct ColumnInfoVisitor {
    limits: crate::Limits,
    count: usize,
}
impl<'de> Visitor<'de> for ColumnInfoVisitor {
    type Value = ColumnInfoData;
    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an XAPI column info array or object")
    }
    fn visit_seq<A: SeqAccess<'de>>(
        mut self,
        mut seq: A,
    ) -> std::result::Result<ColumnInfoData, A::Error> {
        let mut columns = Vec::new();
        let mut seen = HashSet::new();
        while let Some(column) = seq.next_element_seed(ColumnItemSeed)? {
            self.count += 1;
            if self.count > self.limits.max_columns {
                return Err(de::Error::custom("limit exceeded: max_columns"));
            }
            if !seen.insert(column.0.clone()) {
                return Err(de::Error::custom("duplicate column id"));
            }
            columns.push(column);
        }
        Ok(ColumnInfoData {
            columns,
            const_columns: Vec::new(),
        })
    }

    fn visit_map<A: MapAccess<'de>>(
        self,
        mut map: A,
    ) -> std::result::Result<ColumnInfoData, A::Error> {
        let mut columns = Vec::new();
        let mut const_columns = Vec::new();
        let mut seen_keys = HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            let normalized = key.to_ascii_lowercase();
            if !seen_keys.insert(normalized.clone()) {
                return Err(de::Error::custom("duplicate JSON object key"));
            }
            match normalized.as_str() {
                "column" | "columns" => {
                    columns = map.next_value_seed(ColumnArraySeed {
                        limits: self.limits,
                    })?;
                }
                "constcolumn" | "constcolumns" => {
                    const_columns = map.next_value_seed(ConstColumnArraySeed {
                        limits: self.limits,
                    })?;
                }
                _ => {
                    let _: IgnoredAny = map.next_value()?;
                }
            }
        }
        let mut ids = HashSet::new();
        if columns.len().saturating_add(const_columns.len()) > self.limits.max_columns {
            return Err(de::Error::custom("limit exceeded: max_columns"));
        }
        for (id, _) in &columns {
            if !ids.insert(id) {
                return Err(de::Error::custom("duplicate column id"));
            }
        }
        for (id, _, _) in &const_columns {
            if !ids.insert(id) {
                return Err(de::Error::custom("duplicate column id"));
            }
        }
        Ok(ColumnInfoData {
            columns,
            const_columns,
        })
    }
}

struct ColumnArraySeed {
    limits: crate::Limits,
}
impl<'de> DeserializeSeed<'de> for ColumnArraySeed {
    type Value = Vec<(String, WireType)>;
    fn deserialize<E: de::Deserializer<'de>>(
        self,
        deserializer: E,
    ) -> std::result::Result<Self::Value, E::Error> {
        deserializer.deserialize_seq(ColumnArrayVisitor {
            limits: self.limits,
            count: 0,
        })
    }
}
struct ColumnArrayVisitor {
    limits: crate::Limits,
    count: usize,
}
impl<'de> Visitor<'de> for ColumnArrayVisitor {
    type Value = Vec<(String, WireType)>;
    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an XAPI column array")
    }
    fn visit_seq<A: SeqAccess<'de>>(
        mut self,
        mut seq: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let mut columns = Vec::new();
        let mut seen = HashSet::new();
        while let Some(column) = seq.next_element_seed(ColumnItemSeed)? {
            self.count += 1;
            if self.count > self.limits.max_columns {
                return Err(de::Error::custom("limit exceeded: max_columns"));
            }
            if !seen.insert(column.0.clone()) {
                return Err(de::Error::custom("duplicate column id"));
            }
            columns.push(column);
        }
        Ok(columns)
    }
}

struct ConstColumnArraySeed {
    limits: crate::Limits,
}
impl<'de> DeserializeSeed<'de> for ConstColumnArraySeed {
    type Value = Vec<(String, WireType, XValue)>;
    fn deserialize<E: de::Deserializer<'de>>(
        self,
        deserializer: E,
    ) -> std::result::Result<Self::Value, E::Error> {
        deserializer.deserialize_seq(ConstColumnArrayVisitor {
            limits: self.limits,
            count: 0,
        })
    }
}
struct ConstColumnArrayVisitor {
    limits: crate::Limits,
    count: usize,
}
impl<'de> Visitor<'de> for ConstColumnArrayVisitor {
    type Value = Vec<(String, WireType, XValue)>;
    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an XAPI constant column array")
    }
    fn visit_seq<A: SeqAccess<'de>>(
        mut self,
        mut seq: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let mut columns = Vec::new();
        let mut seen = HashSet::new();
        while let Some(column) = seq.next_element_seed(ConstColumnItemSeed {
            limits: self.limits,
        })? {
            self.count += 1;
            if self.count > self.limits.max_columns {
                return Err(de::Error::custom("limit exceeded: max_columns"));
            }
            if !seen.insert(column.0.clone()) {
                return Err(de::Error::custom("duplicate column id"));
            }
            columns.push(column);
        }
        Ok(columns)
    }
}

struct ConstColumnItemSeed {
    limits: crate::Limits,
}
impl<'de> DeserializeSeed<'de> for ConstColumnItemSeed {
    type Value = (String, WireType, XValue);
    fn deserialize<E: de::Deserializer<'de>>(
        self,
        deserializer: E,
    ) -> std::result::Result<Self::Value, E::Error> {
        deserializer.deserialize_map(ConstColumnItemVisitor {
            limits: self.limits,
        })
    }
}
struct ConstColumnItemVisitor {
    limits: crate::Limits,
}
impl<'de> Visitor<'de> for ConstColumnItemVisitor {
    type Value = (String, WireType, XValue);
    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an XAPI constant column descriptor")
    }
    fn visit_map<A: MapAccess<'de>>(
        self,
        mut map: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let mut seen = HashSet::new();
        let mut id = None;
        let mut wire = None;
        let mut raw_value = None;
        while let Some(key) = map.next_key::<String>()? {
            let normalized = key.to_ascii_lowercase();
            if !seen.insert(normalized.clone()) {
                return Err(de::Error::custom("duplicate JSON object key"));
            }
            match normalized.as_str() {
                "id" => id = Some(map.next_value::<String>()?),
                "type" => {
                    let value = map.next_value::<String>()?;
                    wire = Some(parse_wire(Some(&value)).map_err(de::Error::custom)?);
                }
                // The drivers read size as a JSON string and reject a number.
                "size" => {
                    let _: String = map.next_value()?;
                }
                "value" => {
                    let raw: Box<RawValue> = map.next_value()?;
                    raw_value = Some(raw_scalar(raw, self.limits).map_err(de::Error::custom)?);
                }
                _ => {
                    let _: IgnoredAny = map.next_value()?;
                }
            }
        }
        Ok((
            id.ok_or_else(|| de::Error::custom("column id is required"))?,
            wire.unwrap_or(WireType::String),
            raw_value.unwrap_or(XValue::Missing),
        ))
    }
}

struct ColumnItemSeed;

impl<'de> DeserializeSeed<'de> for ColumnItemSeed {
    type Value = (String, WireType);

    fn deserialize<E: de::Deserializer<'de>>(
        self,
        deserializer: E,
    ) -> std::result::Result<Self::Value, E::Error> {
        deserializer.deserialize_map(ColumnItemVisitor)
    }
}

struct ColumnItemVisitor;

impl<'de> Visitor<'de> for ColumnItemVisitor {
    type Value = (String, WireType);

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an XAPI column descriptor")
    }

    fn visit_map<A: MapAccess<'de>>(
        self,
        mut map: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let mut seen = HashSet::new();
        let mut id = None;
        let mut wire = None;
        while let Some(key) = map.next_key::<String>()? {
            if !seen.insert(key.clone()) {
                return Err(de::Error::custom("duplicate JSON object key"));
            }
            match key.to_ascii_lowercase().as_str() {
                "id" => id = Some(map.next_value::<String>()?),
                "type" => {
                    let value = map.next_value::<String>()?;
                    wire = Some(parse_wire(Some(&value)).map_err(de::Error::custom)?);
                }
                // The drivers read size as a JSON string and reject a number.
                "size" => {
                    let _: String = map.next_value()?;
                }
                _ => {
                    let _: IgnoredAny = map.next_value()?;
                }
            }
        }
        Ok((
            id.ok_or_else(|| de::Error::custom("column id is required"))?,
            wire.unwrap_or(WireType::String),
        ))
    }
}

struct RowsSeed {
    limits: crate::Limits,
}

struct RowsDispatchSeed<'a, T: XapiRoot> {
    decoder: &'a mut T::Decoder,
    dataset: &'a str,
    columns: &'a [(String, WireType)],
    has_blob: bool,
    limits: crate::Limits,
}

impl<'de, T: XapiRoot> DeserializeSeed<'de> for RowsDispatchSeed<'_, T> {
    type Value = ();

    fn deserialize<E: de::Deserializer<'de>>(
        self,
        deserializer: E,
    ) -> std::result::Result<(), E::Error> {
        deserializer.deserialize_seq(RowsDispatchVisitor::<T> {
            decoder: self.decoder,
            dataset: self.dataset,
            columns: self.columns,
            has_blob: self.has_blob,
            limits: self.limits,
            count: 0,
            pending: None,
        })
    }
}

struct RowsDispatchVisitor<'a, T: XapiRoot> {
    decoder: &'a mut T::Decoder,
    dataset: &'a str,
    columns: &'a [(String, WireType)],
    has_blob: bool,
    limits: crate::Limits,
    count: usize,
    pending: Option<RawRow>,
}

impl<'de, T: XapiRoot> Visitor<'de> for RowsDispatchVisitor<'_, T> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an XAPI rows array")
    }

    fn visit_seq<A: SeqAccess<'de>>(mut self, mut seq: A) -> std::result::Result<(), A::Error> {
        while let Some(row) = seq.next_element_seed(RowSeed {
            // Use the previous actual width, so sparse rows do not reserve a whole schema.
            width: self
                .pending
                .as_ref()
                .map_or(0, |row| row.values.len().min(64)),
            limits: self.limits,
        })? {
            let row =
                optimize_row::<T>(self.dataset, row, self.columns, self.has_blob, self.limits)
                    .map_err(de::Error::custom)?;
            if row.row_type == RowType::Original {
                let Some(current) = self.pending.as_mut() else {
                    return Err(de::Error::custom(
                        "original row must follow a materialized row",
                    ));
                };
                if current.original.is_some() {
                    return Err(de::Error::custom("row has duplicate original values"));
                }
                current.original = Some(row.values);
            } else {
                if let Some(current) = self.pending.take() {
                    self.decoder
                        .dataset_row(self.dataset, current)
                        .map_err(de::Error::custom)?;
                }
                self.count += 1;
                if self.count > self.limits.max_rows {
                    return Err(de::Error::custom("limit exceeded: max_rows"));
                }
                self.pending = Some(row);
            }
        }
        if let Some(current) = self.pending.take() {
            self.decoder
                .dataset_row(self.dataset, current)
                .map_err(de::Error::custom)?;
        }
        Ok(())
    }
}

impl<'de> DeserializeSeed<'de> for RowsSeed {
    type Value = Vec<RawRow>;
    fn deserialize<E: de::Deserializer<'de>>(
        self,
        deserializer: E,
    ) -> std::result::Result<Self::Value, E::Error> {
        deserializer.deserialize_seq(RowsVisitor {
            limits: self.limits,
            count: 0,
            pending: None,
        })
    }
}
struct RowsVisitor {
    limits: crate::Limits,
    count: usize,
    pending: Option<RawRow>,
}
impl<'de> Visitor<'de> for RowsVisitor {
    type Value = Vec<RawRow>;
    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an XAPI rows array")
    }
    fn visit_seq<A: SeqAccess<'de>>(
        mut self,
        mut seq: A,
    ) -> std::result::Result<Vec<RawRow>, A::Error> {
        let mut rows = Vec::new();
        while let Some(row) = seq.next_element_seed(RowSeed {
            // Use the previous actual width, so sparse rows do not reserve a whole schema.
            width: self
                .pending
                .as_ref()
                .map_or(0, |row| row.values.len().min(64)),
            limits: self.limits,
        })? {
            if row.row_type == RowType::Original {
                let Some(current) = self.pending.as_mut() else {
                    return Err(de::Error::custom(
                        "original row must follow a materialized row",
                    ));
                };
                if current.original.is_some() {
                    return Err(de::Error::custom("row has duplicate original values"));
                }
                current.original = Some(row.values);
            } else {
                if let Some(current) = self.pending.take() {
                    rows.push(current);
                }
                self.count += 1;
                if self.count > self.limits.max_rows {
                    return Err(de::Error::custom("limit exceeded: max_rows"));
                }
                self.pending = Some(row);
            }
        }
        if let Some(current) = self.pending.take() {
            rows.push(current);
        }
        Ok(rows)
    }
}
struct RowSeed {
    width: usize,
    limits: crate::Limits,
}
impl<'de> DeserializeSeed<'de> for RowSeed {
    type Value = RawRow;
    fn deserialize<E: de::Deserializer<'de>>(
        self,
        deserializer: E,
    ) -> std::result::Result<RawRow, E::Error> {
        deserializer.deserialize_map(RowVisitor {
            limits: self.limits,
            kind: RowType::Normal,
            values: Vec::with_capacity(self.width),
            original: None,
        })
    }
}
struct RowVisitor {
    limits: crate::Limits,
    kind: RowType,
    values: Vec<(String, XValue)>,
    original: Option<Vec<(String, XValue)>>,
}
impl<'de> Visitor<'de> for RowVisitor {
    type Value = RawRow;
    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an XAPI row object")
    }
    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> std::result::Result<RawRow, A::Error> {
        let mut seen_insert = false;
        let mut seen_update = false;
        let mut seen_delete = false;
        let mut seen_original = false;
        while let Some(key) = map.next_key::<String>()? {
            let duplicate = match key.as_str() {
                "_RowType_" => std::mem::replace(&mut seen_update, true),
                "I" => std::mem::replace(&mut seen_insert, true),
                "U" => std::mem::replace(&mut seen_update, true),
                "D" => std::mem::replace(&mut seen_delete, true),
                "O" => std::mem::replace(&mut seen_original, true),
                _ => self.values.iter().any(|(id, _)| id == &key),
            };
            if duplicate {
                return Err(de::Error::custom("duplicate JSON object key"));
            }
            match key.as_str() {
                "_RowType_" => {
                    self.kind = map.next_value_seed(RowTypeSeed)?;
                }
                "I" => {
                    self.kind = RowType::Insert;
                    self.values = map.next_value_seed(RowValuesSeed {
                        limits: self.limits,
                    })?;
                }
                "U" => {
                    self.kind = RowType::Update;
                    self.values = map.next_value_seed(RowValuesSeed {
                        limits: self.limits,
                    })?;
                }
                "D" => {
                    self.kind = RowType::Delete;
                    self.values = map.next_value_seed(RowValuesSeed {
                        limits: self.limits,
                    })?;
                }
                "O" => {
                    self.original = Some(map.next_value_seed(RowValuesSeed {
                        limits: self.limits,
                    })?)
                }
                _ => {
                    let raw: Box<RawValue> = map.next_value()?;
                    self.values.push((
                        key,
                        raw_scalar(raw, self.limits).map_err(de::Error::custom)?,
                    ));
                }
            }
        }
        Ok(RawRow {
            row_type: self.kind,
            values: self.values,
            original: self.original,
        })
    }
}
// Accept borrowed and scratch-buffer strings without owning a row marker.
struct RowTypeSeed;
impl<'de> DeserializeSeed<'de> for RowTypeSeed {
    type Value = RowType;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> std::result::Result<RowType, D::Error> {
        d.deserialize_str(self)
    }
}
impl Visitor<'_> for RowTypeSeed {
    type Value = RowType;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a string")
    }
    fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<RowType, E> {
        match value {
            "N" | "n" => Ok(RowType::Normal),
            "I" | "i" => Ok(RowType::Insert),
            "U" | "u" => Ok(RowType::Update),
            "D" | "d" => Ok(RowType::Delete),
            "O" | "o" => Ok(RowType::Original),
            _ => Err(E::custom("invalid JSON row type")),
        }
    }
}

struct RowValuesSeed {
    limits: crate::Limits,
}
impl<'de> DeserializeSeed<'de> for RowValuesSeed {
    type Value = Vec<(String, XValue)>;
    fn deserialize<E: de::Deserializer<'de>>(
        self,
        deserializer: E,
    ) -> std::result::Result<Self::Value, E::Error> {
        deserializer.deserialize_map(RowValuesVisitor {
            limits: self.limits,
        })
    }
}
struct RowValuesVisitor {
    limits: crate::Limits,
}
impl<'de> Visitor<'de> for RowValuesVisitor {
    type Value = Vec<(String, XValue)>;
    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an XAPI row values object")
    }
    fn visit_map<A: MapAccess<'de>>(
        self,
        mut map: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let mut values = Vec::new();
        while let Some(key) = map.next_key::<String>()? {
            if values.iter().any(|(id, _)| id == &key) {
                return Err(de::Error::custom("duplicate JSON object key"));
            }
            let raw: Box<RawValue> = map.next_value()?;
            values.push((
                key,
                raw_scalar(raw, self.limits).map_err(de::Error::custom)?,
            ));
        }
        Ok(values)
    }
}

fn raw_scalar(raw: Box<RawValue>, limits: crate::Limits) -> Result<XValue> {
    if raw.get().len() > limits.max_scalar_bytes {
        return Err(Error::from(DecodeError::Limit("max_scalar_bytes")));
    }
    let text: Box<str> = raw.into();
    scalar(text.into_string())
}

fn parameter_wire<T: XapiRoot>(id: &str) -> Option<WireType> {
    T::schema()
        .fields
        .iter()
        .find(|field| field.kind == crate::RootFieldKind::Parameter && field.id == id)
        .map(|field| field.wire)
}

fn optimize_row<T: XapiRoot>(
    dataset: &str,
    mut row: RawRow,
    columns: &[(String, WireType)],
    has_blob: bool,
    limits: crate::Limits,
) -> Result<RawRow> {
    if !has_blob {
        return Ok(row);
    }
    for fields in std::iter::once(&mut row.values).chain(&mut row.original) {
        for (index, (id, value)) in fields.iter_mut().enumerate() {
            let wire = crate::column_wire::<T>(dataset, columns, index, id);
            if wire == Some(WireType::Blob) {
                let current = std::mem::replace(value, XValue::Missing);
                *value = optimize_for::<T>(current, wire, limits)?;
            }
        }
    }
    Ok(row)
}

fn parse_wire(value: Option<&str>) -> Result<WireType> {
    match value.unwrap_or("STRING").to_ascii_uppercase().as_str() {
        "STRING" => Ok(WireType::String),
        "SHORT" | "USHORT" | "INT" | "UINT" => Ok(WireType::Int),
        "LONG" | "ULONG" => Ok(WireType::Long),
        "FLOAT" => Ok(WireType::Float),
        "DOUBLE" => Ok(WireType::Double),
        "DECIMAL" => Ok(WireType::Decimal),
        "BIGDECIMAL" => Ok(WireType::BigDecimal),
        "DATE" => Ok(WireType::Date),
        "TIME" => Ok(WireType::Time),
        "DATETIME" => Ok(WireType::DateTime),
        "BLOB" | "FILE" => Ok(WireType::Blob),
        "BOOLEAN" | "BOOL" => Ok(WireType::Boolean),
        _ => Ok(WireType::String),
    }
}

fn scalar(mut value: String) -> Result<XValue> {
    if value == "null" {
        return Ok(XValue::Null);
    }
    if value.starts_with('"') {
        if !value.contains('\\') {
            // RawValue already checked UTF-8 and rejected unescaped controls.
            value.pop();
            value.remove(0);
            return Ok(XValue::Text(value));
        }
        return serde_json::from_str::<String>(&value)
            .map(XValue::Text)
            .map_err(json_error);
    }
    if value == "true" || value == "false" || value.parse::<serde_json::Number>().is_ok() {
        return Ok(XValue::Text(value));
    }
    Err(Error::from(DecodeError::message(
        "JSON scalar must be string, number, boolean, or null",
    )))
}

fn json_error(error: serde_json::Error) -> Error {
    Error::from(DecodeError::message(format!("invalid JSON: {error}")))
}

fn optimize_for<T: XapiRoot>(
    raw: XValue,
    wire: Option<WireType>,
    limits: crate::Limits,
) -> Result<XValue> {
    if T::schema().fields.is_empty() {
        Ok(raw)
    } else {
        optimize_raw(raw, wire, limits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Limits, RawDocument};

    #[test]
    fn depth_skips_quoted_delimiters_across_reads() {
        let input = br#"["abc\"[{\\",[]]"#;
        for split in 0..=input.len() {
            let mut depth = JsonDepth::new(2);
            depth.check(&input[..split]).unwrap();
            depth.check(&input[split..]).unwrap();
            assert_eq!(depth.depth, 0);
            assert!(!depth.in_string);
        }
        assert_eq!(
            JsonDepth::new(1).check(input).unwrap_err().to_string(),
            "limit exceeded: max_depth"
        );
    }

    #[test]
    fn raw_strings_are_validated_on_slice_and_reader() {
        let input = r#"{"Parameters":{"s":" 한😀","empty":""}}"#.as_bytes();
        for doc in [
            decode_slice::<RawDocument>(input).unwrap(),
            decode_stream::<RawDocument, _>(input, Limits::default(), false).unwrap(),
        ] {
            assert_eq!(doc.parameters[0].1, XValue::Text(" 한😀".into()));
            assert_eq!(doc.parameters[1].1, XValue::Text(String::new()));
        }
        for (byte, message) in [
            (0xff, "invalid unicode code point"),
            (0x1f, "control character"),
        ] {
            let mut input = input.to_vec();
            let space = input.iter().position(|&b| b == b' ').unwrap();
            input[space] = byte;
            for result in [
                decode_slice::<RawDocument>(&input),
                decode_stream::<RawDocument, _>(&input[..], Limits::default(), false),
            ] {
                assert!(
                    matches!(result, Err(Error::Decode { source: DecodeError::Message(m), .. })
                    if m.starts_with(&format!("invalid JSON: {message}")))
                );
            }
        }
    }
}
