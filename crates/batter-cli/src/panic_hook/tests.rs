use super::{LINE_CAPACITY, Site, emit};
use std::io::{self, Write};

#[derive(Default)]
struct Writes(Vec<Vec<u8>>);

impl Writes {
    fn joined(&self) -> String {
        String::from_utf8(self.0.concat()).expect("redacted output is UTF-8")
    }
}

impl Write for Writes {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.push(buf.to_vec());
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Refuses(usize);

impl Write for Refuses {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        self.0 += 1;
        Err(io::Error::from(io::ErrorKind::BrokenPipe))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn redacting_hook_formats_locations_and_handles_long_or_failed_writes() {
    let mut located = Writes::default();
    emit(&mut located, Some(Site::new("src/main.rs", 12, 5)));
    assert_eq!(
        located.0,
        [b"\na thread panicked at src/main.rs:12:5; panic payload redacted\n".to_vec()],
        "single write for normal location"
    );

    let mut unknown = Writes::default();
    emit(&mut unknown, None);
    assert_eq!(
        unknown.0,
        [b"\na thread panicked at an unknown location; panic payload redacted\n".to_vec()],
        "fallback when location is absent"
    );

    let file = format!("src/{}.rs", "nested/".repeat(LINE_CAPACITY / 7 + 1));
    let mut long = Writes::default();
    emit(&mut long, Some(Site::new(&file, u32::MAX, u32::MAX)));
    assert_eq!(
        long.joined(),
        format!(
            "\na thread panicked at {file}:{}:{}; panic payload redacted\n",
            u32::MAX,
            u32::MAX
        ),
        "long locations render intact"
    );

    let mut refuses = Refuses(0);
    emit(&mut refuses, Some(Site::new("src/main.rs", 1, 1)));
    assert_eq!(refuses.0, 1, "write failure is not retried");
}
