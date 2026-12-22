use crate::peer::MARKER;
use crate::protocol::LOGIN;

pub const BOOL: u32 = 16;
pub const INT8: u32 = 20;
pub const TEXT: u32 = 25;
pub const BOOL_ARRAY: u32 = 1000;
pub const TEXT_ARRAY: u32 = 1009;
pub const INT8_ARRAY: u32 = 1016;
pub const JSONB: u32 = 3802;
pub const JSONB_ARRAY: u32 = 3807;
const SEARCH_PATH: &str = "\"public\", pg_temp";

pub fn message(out: &mut Vec<u8>, kind: u8, body: &[u8]) {
    out.push(kind);
    out.extend_from_slice(&i32::try_from(body.len() + 4).unwrap().to_be_bytes());
    out.extend_from_slice(body);
}

pub fn parameter_description(out: &mut Vec<u8>, parameters: &[u32]) {
    let mut body = u16::try_from(parameters.len())
        .unwrap()
        .to_be_bytes()
        .to_vec();
    for oid in parameters {
        body.extend_from_slice(&oid.to_be_bytes());
    }
    message(out, b't', &body);
}

pub fn verification_row(out: &mut Vec<u8>) {
    let text = |value: &str| Some(value.as_bytes().to_vec());
    let zero = || Some(0_i64.to_be_bytes().to_vec());
    let settings = ["read committed", "off", "off", "on"].map(text);
    let columns = [
        text(LOGIN),
        text(LOGIN),
        Some(vec![1]),
        text(SEARCH_PATH),
        Some(array(BOOL, &[Some(vec![1])])),
        Some(array(INT8, &[zero(), zero(), zero(), zero()])),
        Some(array(TEXT, &settings)),
        None,
        text("read committed"),
        text("off"),
        text("180007"),
        text("18.7"),
    ];
    data_row(out, &columns);
}

pub fn verification_row_text(out: &mut Vec<u8>) {
    let text = |value: &str| Some(value.as_bytes().to_vec());
    let columns = [
        text(LOGIN),
        text(LOGIN),
        text("t"),
        text(SEARCH_PATH),
        text("{t}"),
        text("{0,0,0,0}"),
        text("{\"read committed\",off,off,on}"),
        None,
        text("read committed"),
        text("off"),
        text("180007"),
        text("18.7"),
    ];
    data_row(out, &columns);
}

pub fn row(out: &mut Vec<u8>, value: i64) {
    data_row(out, &[Some(value.to_be_bytes().to_vec())]);
    message(out, b'C', b"SELECT 1\0");
}

pub fn data_row(out: &mut Vec<u8>, columns: &[Option<Vec<u8>>]) {
    let mut body = i16::try_from(columns.len()).unwrap().to_be_bytes().to_vec();
    for column in columns {
        value(&mut body, column.as_deref());
    }
    message(out, b'D', &body);
}

// PostgreSQL's binary array: one dimension, lower bound one, no NULL elements.
pub fn array(element: u32, items: &[Option<Vec<u8>>]) -> Vec<u8> {
    let mut body = 1_i32.to_be_bytes().to_vec();
    body.extend_from_slice(&0_i32.to_be_bytes());
    body.extend_from_slice(&element.to_be_bytes());
    body.extend_from_slice(&i32::try_from(items.len()).unwrap().to_be_bytes());
    body.extend_from_slice(&1_i32.to_be_bytes());
    for item in items {
        value(&mut body, item.as_deref());
    }
    body
}

fn value(body: &mut Vec<u8>, value: Option<&[u8]>) {
    match value {
        Some(bytes) => {
            body.extend_from_slice(&i32::try_from(bytes.len()).unwrap().to_be_bytes());
            body.extend_from_slice(bytes);
        }
        None => body.extend_from_slice(&(-1_i32).to_be_bytes()),
    }
}

pub fn error(out: &mut Vec<u8>, severity: &str, code: &str) {
    error_with_routine(out, severity, code, None);
}

pub fn error_with_routine(out: &mut Vec<u8>, severity: &str, code: &str, routine: Option<&str>) {
    let mut body = Vec::new();
    for (field, value) in [
        (b'S', severity),
        (b'V', severity),
        (b'C', code),
        (b'M', MARKER),
    ]
    .into_iter()
    .chain(routine.map(|name| (b'R', name)))
    {
        body.push(field);
        body.extend_from_slice(value.as_bytes());
        body.push(0);
    }
    body.push(0);
    message(out, b'E', &body);
}
