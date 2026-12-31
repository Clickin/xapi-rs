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
