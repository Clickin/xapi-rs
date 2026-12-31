//! Supplemental measurements for additive APIs and candidate strategies.
use http::{header, HeaderMap, HeaderValue, StatusCode};
use std::{collections::HashMap, hint::black_box, io::Write, time::Instant};
use xapi::{driver, Format, XapiRoot, XapiRow};
use xapi_http::{decode_response_async, decode_response_slice, Options};

#[derive(XapiRow)]
struct Row {
    #[xapi(col = "a", wire = "STRING")]
    a: String,
    #[xapi(col = "b", wire = "STRING")]
    b: String,
    #[xapi(col = "c", wire = "STRING")]
    c: String,
    #[xapi(col = "d", wire = "STRING")]
    d: String,
    #[xapi(col = "e", wire = "STRING")]
    e: String,
}
#[derive(XapiRoot)]
struct Message {
    #[xapi(dataset = "res")]
    rows: Vec<Row>,
}

fn measure<T>(name: &str, n: usize, writes: usize, mut op: impl FnMut() -> T) {
    let mut batch = |k| {
        let start = Instant::now();
        for _ in 0..k {
            drop(black_box(op()));
        }
        start.elapsed().as_nanos() as f64 / k as f64
    };
    let count = (3e6 / batch(10)).clamp(1., 1000000.) as usize;
    let mut times = [0.; 11];
    for time in &mut times {
        *time = batch(count);
    }
    times.sort_by(f64::total_cmp);
    println!(
        "{name},{n},{writes},{:.2},{:.2},{:.2}",
        times[2], times[5], times[8]
    );
}

#[derive(Default)]
struct Output {
    bytes: Vec<u8>,
    calls: usize,
}
impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.calls += 1;
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn strategies() {
    let ids = ["a", "b", "c", "d", "e"];
    let map: HashMap<_, _> = ids.iter().copied().zip(0..).collect();
    measure("match", 5, 0, || {
        black_box(ids).map(|s| match s {
            "a" => 0,
            "b" => 1,
            "c" => 2,
            "d" => 3,
            "e" => 4,
            _ => 5,
        })
    });
    measure("ordered", 5, 0, || {
        black_box(ids).iter().zip(ids).all(|(s, t)| *s == t)
    });
    measure("hash", 5, 0, || black_box(ids).map(|s| map[s]));
    for n in [5, 23, 24, 32, 128, 1024] {
        let input = "a".repeat(n);
        measure("owned", n, 0, || black_box(input.as_str()).to_owned());
        measure("borrow", n, 0, || black_box(input.as_str()));
        measure("inline23", n, 0, || {
            let s = black_box(input.as_str());
            let mut bytes = [0u8; 23];
            if s.len() > bytes.len() {
                return Err(s.to_owned());
            }
            bytes[..s.len()].copy_from_slice(s.as_bytes());
            Ok((bytes, s.len() as u8))
        });
    }
}
fn main() {
    println!("path,items_or_bytes,writes,q1_ns,median_ns,q3_ns");
    strategies();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/xml"),
    );
    for n in [1, 10000] {
        let dto = Message {
            rows: (0..n)
                .map(|_| Row {
                    a: "test".into(),
                    b: "test".into(),
                    c: "test".into(),
                    d: "test".into(),
                    e: "test".into(),
                })
                .collect(),
        };
        let format = Format::XPlatformXml4000;
        let wire = xapi::to_vec(&dto, format).unwrap();
        let mut text = String::new();
        driver::encode_xml_into(&mut text, &dto, true).unwrap();
        assert_eq!(text.as_bytes(), wire);
        measure("encode_xml_into", n, 0, || {
            text.clear();
            driver::encode_xml_into(&mut text, black_box(&dto), true).unwrap();
            black_box(&text);
        });
        for stream in [false, true] {
            let mut out = Output::default();
            let write = |out: &mut Output| {
                out.bytes.clear();
                out.calls = 0;
                if stream {
                    driver::stream_xml(out, black_box(&dto), true).unwrap()
                } else {
                    xapi::to_writer(out, black_box(&dto), format).unwrap()
                }
            };
            write(&mut out);
            assert_eq!(out.bytes, wire);
            measure(
                if stream { "stream_xml" } else { "to_writer" },
                n,
                out.calls,
                || {
                    write(&mut out);
                    black_box(&out);
                },
            );
        }
        let body: std::sync::Arc<[u8]> = wire.into();
        let inline = || {
            decode_response_slice::<Message>(StatusCode::OK, &headers, &body, Options::default())
                .unwrap()
        };
        let bridge = || {
            runtime
                .block_on(decode_response_async::<Message, _>(
                    StatusCode::OK,
                    &headers,
                    std::io::Cursor::new(body.clone()),
                    Options::default(),
                    None,
                ))
                .unwrap()
        };
        assert_eq!(inline().rows.len(), n);
        assert_eq!(bridge().rows.len(), n);
        measure("http_slice", n, 0, inline);
        measure("http_bridge", n, 0, bridge);
    }
}
