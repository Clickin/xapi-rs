use super::measure;
use std::hint::black_box;
use xapi::{
    dynamic, from_reader, from_slice, to_vec, to_writer, Blob, Decimal, Format, Limits, Presence,
    XapiDate, XapiRoot, XapiRow,
};
use Format::XPlatformXml4000 as XML;

macro_rules! dataset {
    ($root:ident, $row:ident, $($id:ident:$label:tt),+) => {
        #[derive(XapiRow)]
        struct $row { $(#[xapi(col=$label,wire="STRING")] $id:String),+ }
        #[derive(XapiRoot)]
        struct $root { #[xapi(dataset="res")] rows: Vec<$row> }
        impl $root {
            fn make(n:usize, text:&str) -> Self {
                Self {rows:(0..n).map(|_| $row { $($id:text.to_owned()),+ }).collect()}
            }
        }
    };
}
dataset!(Two,Row2,a:"a",b:"b");
dataset!(Three,Row3,a:"a",b:"b",c:"c");
dataset!(Five,Row5,a:"a",b:"b",c:"c",d:"d",e:"e");
dataset!(Wide,Row20,a:"a",b:"b",c:"c",d:"d",e:"e",f:"f",g:"g",h:"h",i:"i",j:"j",k:"k",l:"l",m:"m",n:"n",o:"o",p:"p",q:"q",r:"r",s:"s",t:"t");
dataset!(Wider,Row50,a:"a",b:"b",c:"c",d:"d",e:"e",f:"f",g:"g",h:"h",i:"i",j:"j",k:"k",l:"l",m:"m",n:"n",o:"o",p:"p",q:"q",r:"r",s:"s",t:"t",u:"u",v:"v",w:"w",x:"x",y:"y",z:"z",aa:"aa",ab:"ab",ac:"ac",ad:"ad",ae:"ae",af:"af",ag:"ag",ah:"ah",ai:"ai",aj:"aj",ak:"ak",al:"al",am:"am",an:"an",ao:"ao",ap:"ap",aq:"aq",ar:"ar",az:"az",at:"at",au:"au",av:"av",aw:"aw",ax:"ax");

#[derive(XapiRow)]
struct Visit {
    #[xapi(col = "seq", wire = "INT")]
    seq: i32,
    #[xapi(col = "day", wire = "DATE")]
    day: XapiDate,
    #[xapi(col = "fee", wire = "DECIMAL")]
    fee: Decimal,
    #[xapi(col = "name", wire = "STRING")]
    name: String,
    #[xapi(col = "memo", wire = "STRING")]
    memo: String,
    #[xapi(col = "flag", wire = "STRING")]
    flag: Presence<String>,
    #[xapi(col = "extra", wire = "STRING")]
    extra: Option<String>,
}
#[derive(XapiRoot)]
struct Response {
    #[xapi(param = "ErrorCode", wire = "INT")]
    code: i32,
    #[xapi(param = "ErrorMsg", wire = "STRING")]
    message: String,
    #[xapi(dataset = "res")]
    visits: Vec<Visit>,
    #[xapi(dataset = "metadata")]
    metadata: Vec<Row3>,
}
#[derive(XapiRow)]
struct Payload {
    #[xapi(col = "data", wire = "BLOB")]
    data: Blob,
}
#[derive(XapiRoot)]
struct Blobs {
    #[xapi(dataset = "files")]
    files: Vec<Payload>,
}

fn case<T: XapiRoot>(name: &str, n: usize, dto: T, format: Format) {
    let raw = dto.encode_raw().unwrap();
    let wire = to_vec(&dto, format).unwrap();
    let mut output = Vec::new();
    dynamic::encode(&mut output, &raw, format).unwrap();
    assert_eq!(output, wire);
    output.clear();
    to_writer(&mut output, &dto, format).unwrap();
    assert_eq!(output, wire);
    if let Ok(dir) = std::env::var("WIRE_DIR") {
        std::fs::write(format!("{dir}/{name}"), &wire).unwrap();
    }
    let mut input = wire.clone();
    if name == "visit" {
        input = String::from_utf8(input)
            .unwrap()
            .replace(">memo<", "><![CDATA[memo]]><")
            .replacen("</Row>", "<Col id=\"flag\" null=\"true\"/></Row>", 1)
            .into_bytes();
    }
    let data = input.as_slice();
    let slice = || from_slice::<T>(black_box(data), format).unwrap();
    let reader = || from_reader::<T, _>(black_box(data), format).unwrap();
    assert_eq!(to_vec(&slice(), format).unwrap(), wire);
    assert_eq!(to_vec(&reader(), format).unwrap(), wire);
    measure(&format!("{name},slice"), n, data.len(), slice);
    measure(&format!("{name},reader"), n, data.len(), reader);
    measure(&format!("{name},dynamic_decode"), n, data.len(), || {
        dynamic::decode(black_box(data), format, Limits::default(), false).unwrap()
    });
    measure(&format!("{name},vec"), n, wire.len(), || {
        to_vec(black_box(&dto), format).unwrap()
    });
    measure(&format!("{name},writer"), n, wire.len(), || {
        let mut v = Vec::new();
        to_writer(&mut v, black_box(&dto), format).unwrap();
        v
    });
    measure(&format!("{name},reuse"), n, wire.len(), || {
        output.clear();
        to_writer(&mut output, black_box(&dto), format).unwrap();
        black_box(&output);
    });
    measure(&format!("{name},dynamic_encode"), n, wire.len(), || {
        let mut v = Vec::new();
        dynamic::encode(&mut v, black_box(&raw), format).unwrap();
        v
    });
    measure(&format!("{name},roundtrip"), n, data.len(), || {
        to_vec(&slice(), format).unwrap()
    });
}

pub fn run() {
    // First codec invocation in a fresh process, with no fixture encoding.
    let bytes = include_bytes!("request2.xml");
    measure("startup,slice", 1, bytes.len(), || {
        from_slice::<Two>(black_box(bytes), XML).unwrap()
    });
    assert_eq!(to_vec(&Two::make(1, "test"), XML).unwrap(), bytes);
    case("request2", 1, Two::make(1, "test"), XML);
    case("request3", 1, Three::make(1, "test"), XML);
    case("request5", 1, Five::make(1, "test"), XML);
    case(
        "vehicle",
        1,
        Three::make(1, "가상차량"),
        Format::NexacroXml4000,
    );
    for (name, code) in [("visit", 0), ("error", -1)] {
        let visits = if code == 0 {
            vec![Visit {
                seq: 42,
                day: XapiDate::new("20260201").unwrap(),
                fee: Decimal::new("23.50").unwrap(),
                name: "가상 & <A>".into(),
                memo: "memo".into(),
                flag: Presence::Null,
                extra: None,
            }]
        } else {
            vec![]
        };
        case(
            name,
            1 + visits.len(),
            Response {
                code,
                message: if code == 0 { "OK" } else { "업무 오류" }.into(),
                visits,
                metadata: Three::make(1, "meta").rows,
            },
            XML,
        );
    }
    for (n, len) in [(10, 23), (100, 24), (1000, 32), (10000, 4), (100000, 4)] {
        case(&format!("rows{n}"), n, Five::make(n, &"x".repeat(len)), XML);
    }
    case("wide20", 100, Wide::make(100, &"a".repeat(128)), XML);
    case("wide50", 10, Wider::make(10, &"b".repeat(1024)), XML);
    case(
        "blob",
        1,
        Blobs {
            files: vec![Payload {
                data: Blob::new(vec![7; 1 << 20]),
            }],
        },
        XML,
    );
    for (name, format) in [
        ("json", Format::NexacroJson10),
        ("ssv", Format::NexacroSsv),
        ("binary", Format::NexacroBinary5000),
    ] {
        case(name, 1000, Five::make(1000, "ASCII"), format);
    }
}
