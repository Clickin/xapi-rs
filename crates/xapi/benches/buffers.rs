#[path = "common/counter.rs"]
mod counter;
use std::hint::black_box;
use xapi::{driver, Format, XapiRoot, XapiRow};

#[derive(XapiRow)]
struct Row {
    #[xapi(col = "a", wire = "STRING")]
    a: String,
    #[xapi(col = "b", wire = "STRING")]
    b: String,
}
#[derive(XapiRoot)]
struct Message {
    #[xapi(dataset = "res")]
    rows: Vec<Row>,
}

fn main() {
    counter::header();
    for n in [1, 10000] {
        let dto = Message {
            rows: (0..n)
                .map(|_| Row {
                    a: "test".into(),
                    b: "test".into(),
                })
                .collect(),
        };
        let expected = xapi::to_vec(&dto, Format::XPlatformXml4000).unwrap();
        let mut text = String::new();
        counter::measure(
            &format!("rows{n},encode_xml_into"),
            n,
            expected.len(),
            || {
                text.clear();
                driver::encode_xml_into(&mut text, black_box(&dto), true).unwrap();
                black_box(&text);
            },
        );
        assert_eq!(text.as_bytes(), expected);
        let mut output = Vec::with_capacity(expected.len());
        counter::measure(&format!("rows{n},stream_xml"), n, expected.len(), || {
            output.clear();
            driver::stream_xml(&mut output, black_box(&dto), true).unwrap();
            black_box(&output);
        });
        assert_eq!(output, expected);
    }
}
