use xapi::{driver, dynamic, from_slice, Format, Limits, RawDocument, RawValue};

#[test]
fn dynamic_xml_keeps_owned_ids_and_original_values() {
    let input=br#"<Root><Dataset id="r"><ColumnInfo><Column id="a&amp;b" type="string"/></ColumnInfo><Rows><Row type="update"><Col id="a&amp;b">a&amp;b</Col><OrgRow><Col id="a&amp;b"><![CDATA[<x>]]></Col></OrgRow></Row></Rows></Dataset></Root>"#;
    for (format, xp) in [
        (Format::XPlatformXml4000, true),
        (Format::NexacroXml4000, false),
    ] {
        let doc: RawDocument = from_slice(input, format).unwrap();
        let row = &doc.datasets[0].rows[0];
        assert_eq!(row.values, [("a&b".into(), RawValue::Text("a&b".into()))]);
        assert_eq!(
            row.original.as_deref().unwrap(),
            [("a&b".into(), RawValue::Text("<x>".into()))]
        );
        let mut bytes = Vec::new();
        dynamic::encode(&mut bytes, &doc, format).unwrap();
        assert_eq!(
            dynamic::decode(bytes.as_slice(), format, Limits::default(), true).unwrap(),
            doc
        );
        let mut text = String::new();
        driver::encode_xml_into(&mut text, &doc, xp).unwrap();
        assert_eq!(text.as_bytes(), bytes);
        #[cfg(feature = "zlib")]
        {
            let compressed = xapi::zlib::deflate(&bytes).unwrap();
            assert_eq!(
                xapi::zlib::inflate(&compressed, bytes.len()).unwrap(),
                bytes
            );
            assert!(xapi::zlib::inflate(&compressed, bytes.len() - 1).is_err());
        }
    }
}

#[test]
fn variable_width_rows_preserve_all_cells() {
    let json =
        br#"{"Datasets":[{"id":"r","Rows":[{"a":"x","b":"y"},{},{"a":"z"},{"a":"p","b":"q"}]}]}"#;
    let ssv=b"SSV:UTF-8\x1eDataset:r\x1e_RowType_\x1fa:string(32)\x1fb:string(32)\x1eN\x1fx\x1fy\x1eN\x1eN\x1fz\x1eN\x1fp\x1fq\x1e";
    for (input, format) in [
        (json.as_slice(), Format::NexacroJson10),
        (ssv.as_slice(), Format::NexacroSsv),
    ] {
        let doc: RawDocument = from_slice(input, format).unwrap();
        let rows = &doc.datasets[0].rows;
        assert_eq!(
            rows.iter().map(|r| r.values.len()).collect::<Vec<_>>(),
            [2, 0, 1, 2]
        );
        assert_eq!(rows[3].values[1], ("b".into(), RawValue::Text("q".into())));
    }
}
