#![cfg(feature = "derive")]

use std::io::Read;
use xapi::{from_reader_with_limits, from_slice, Blob, Format, Limits, XapiRoot, XapiRow};
#[derive(XapiRow)]
struct BlobRow {
    #[xapi(col = "payload", wire = "BLOB")]
    payload: Blob,
}
#[derive(XapiRoot)]
struct Response {
    #[xapi(dataset = "blobs")]
    blobs: Vec<BlobRow>,
}

fn documents(s: &str) -> [(Format, String); 5] {
    [
        (
            Format::NexacroXml4000,
            format!(
                r#"<Root><Dataset id="blobs"><Rows><Row><Col id="payload">{s}</Col></Row></Rows></Dataset></Root>"#
            ),
        ),
        (
            Format::NexacroJson10,
            format!(r#"{{"Datasets":[{{"id":"blobs","Rows":[{{"payload":"{s}"}}]}}]}}"#),
        ),
        (
            Format::NexacroSsv,
            format!("SSV:utf-8\x1eDataset:blobs\x1e_RowType_\x1fpayload:BLOB\x1eN\x1f{s}\x1e"),
        ),
        (
            Format::XPlatformSsv,
            format!("SSV:utf-8\x1eDataset:blobs\x1e_RowType_\x1fpayload:STRING\x1eN\x1f{s}\x1e"),
        ),
        (
            Format::XPlatformXml4000,
            format!(
                r#"<Root><Dataset id="blobs"><ColumnInfo><Column id="payload" type="BLOB"/></ColumnInfo><Rows><Row><Col id="payload">{s}</Col></Row></Rows></Dataset></Root>"#
            ),
        ),
    ]
}

struct Chunks<'a>(&'a [u8], usize);
impl Read for Chunks<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = buf.len().min(self.1);
        self.0.read(&mut buf[..n])
    }
}

fn check(
    format: Format,
    doc: &str,
    limits: Option<Limits>,
    mut verify: impl FnMut(xapi::Result<Response>),
) {
    if limits.is_none() {
        verify(from_slice(doc.as_bytes(), format));
    }
    for chunk in [1, 2, 3, 5, 4096] {
        verify(from_reader_with_limits(
            Chunks(doc.as_bytes(), chunk),
            format,
            limits.unwrap_or_default(),
        ));
    }
}

#[test]
fn sizes() {
    for size in (0..=10)
        .chain(3071..=3074)
        .chain(4095..=4097)
        .chain([100000])
    {
        let expected = Blob::new((0..size).map(|i| i as u8).collect());
        for (format, mut doc) in documents(&expected.to_base64()) {
            if format == Format::NexacroJson10 {
                doc = doc.replace('/', r"\/");
            }
            check(format, &doc, None, |r| {
                assert_eq!(r.unwrap().blobs[0].payload, expected)
            });
        }
    }
}

#[test]
fn pieces() {
    let xml = documents("&#43;<!--p--><![CDATA[/]]><?pi x?>&#x2F;/")[0].clone();
    let json = documents(r"+\/\u002f/")[1].clone();
    for (format, doc) in [xml, json] {
        check(format, &doc, None, |r| {
            assert_eq!(r.unwrap().blobs[0].payload.as_bytes(), [251, 255, 255])
        });
    }
}

#[test]
fn errors() {
    for (s, msg) in [
        ("T$==", "invalid BLOB base64"),
        ("TQ=", "invalid BLOB base64 length"),
        ("TQ==TQ==", "invalid BLOB base64 padding"),
        ("TR==", "invalid BLOB base64 padding"),
        ("A===", "limit exceeded: max_blob_bytes"),
        (
            &format!("{}TQ==AAAA", "A".repeat(4092)),
            "invalid BLOB base64 padding",
        ),
        (
            &format!("{}TWF=", "A".repeat(4096)),
            "invalid BLOB base64 padding",
        ),
    ] {
        for (format, doc) in documents(s) {
            let expected = match format {
                Format::NexacroJson10 => format!(
                    "decode error at : invalid JSON: decode error at : {msg} at line 1 column {}",
                    50 + s.len()
                ),
                Format::XPlatformSsv | Format::NexacroSsv => {
                    "decode error at BlobRow.payload: invalid BLOB base64".to_owned()
                }
                _ => format!("decode error at : {msg}"),
            };
            check(format, &doc, None, |r| {
                assert_eq!(r.err().unwrap().to_string(), expected)
            });
        }
    }
}

#[test]
fn limits() {
    for (format, doc) in documents("AAEC") {
        let ssv = matches!(format, Format::XPlatformSsv | Format::NexacroSsv);
        let mut limits = Limits {
            max_blob_bytes: 3,
            max_scalar_bytes: if format == Format::NexacroJson10 {
                6
            } else {
                4
            },
            max_document_bytes: doc.len() as u64,
            ..Limits::default()
        };
        check(format, &doc, Some(limits), |r| {
            assert_eq!(r.unwrap().blobs[0].payload.as_bytes(), [0, 1, 2])
        });
        limits.max_blob_bytes -= 1;
        check(format, &doc, Some(limits), |r| {
            if ssv {
                assert!(r.is_ok())
            } else {
                assert!(r.err().unwrap().to_string().contains("max_blob_bytes"))
            }
        });
        limits.max_blob_bytes += 1;
        limits.max_scalar_bytes -= 1;
        check(format, &doc, Some(limits), |r| {
            if ssv {
                assert!(r.is_ok())
            } else {
                assert!(r.err().unwrap().to_string().contains("max_scalar_bytes"))
            }
        });
        limits.max_scalar_bytes += 1;
        limits.max_document_bytes -= 1;
        check(format, &doc, Some(limits), |r| {
            assert!(r.err().unwrap().to_string().contains("max_document_bytes"))
        });
    }
}

#[test]
fn raw_text_and_ssv_wrappers() {
    use xapi::{Presence, RawDocument, RawValue, Tracked};

    for (format, doc) in documents("TQ==") {
        let raw = from_slice::<RawDocument>(doc.as_bytes(), format).unwrap();
        assert_eq!(
            raw.datasets[0].rows[0].values[0].1,
            RawValue::Text("TQ==".into())
        );
    }

    #[derive(XapiRow)]
    struct Row {
        #[xapi(col = "payload", wire = "BLOB")]
        payload: Option<Vec<u8>>,
        #[xapi(col = "label", wire = "STRING")]
        label: Presence<String>,
    }

    #[derive(XapiRoot)]
    struct Rows {
        #[xapi(param = "text", wire = "BLOB")]
        text: String,
        #[xapi(dataset = "blobs")]
        blobs: Vec<Tracked<Row>>,
    }

    let doc=b"SSV:utf-8\x1etext:BLOB=TQ==\x1eDataset:blobs\x1e_RowType_\x1fpayload:STRING\x1flabel:BLOB\x1eU\x1fTQ==\x1fTQ==\x1eO\x1f\x03\x1f#NULL#\x1eN\x1f\xff\x1e";
    let rows = from_slice::<Rows>(doc, Format::NexacroSsv).unwrap();
    assert_eq!(rows.text, "TQ==");
    let row = &rows.blobs[0];
    assert_eq!(row.current.payload.as_deref(), Some(&b"M"[..]));
    assert_eq!(row.current.label, Presence::Value("TQ==".into()));
    let old = row.original.as_ref().unwrap();
    assert_eq!(old.payload, None);
    assert_eq!(old.label, Presence::Null);
    assert_eq!(rows.blobs[1].current.payload, Some(vec![]));
    assert_eq!(rows.blobs[1].current.label, Presence::Missing);
}

#[test]
fn parameters_and_line_endings() {
    #[derive(XapiRoot)]
    struct Param {
        #[xapi(param = "p", wire = "BLOB")]
        p: Vec<u8>,
    }
    for (format, doc) in [
        (
            Format::NexacroXml4000,
            r#"<Root><Parameter id="p">&#43;<![CDATA[/]]>//</Parameter></Root>"#,
        ),
        (
            Format::NexacroJson10,
            r#"{"Parameters":[{"value":"+\/\u002F/","id":"p"}]}"#,
        ),
        (
            Format::NexacroJson10,
            r#"{"Parameters":{"p":"+\/\u002F/"}}"#,
        ),
    ] {
        assert_eq!(
            from_slice::<Param>(doc.as_bytes(), format).unwrap().p,
            [251, 255, 255]
        );
        for chunk in [1, 2, 3, 5, 4096] {
            assert_eq!(
                from_reader_with_limits::<Param, _>(
                    Chunks(doc.as_bytes(), chunk),
                    format,
                    Limits::default()
                )
                .unwrap()
                .p,
                [251, 255, 255]
            );
        }
    }
    let (format, doc) = &documents("T\r\n==")[0];
    check(*format, doc, None, |r| {
        assert_eq!(
            r.err().unwrap().to_string(),
            "decode error at : invalid BLOB base64"
        )
    });
}
