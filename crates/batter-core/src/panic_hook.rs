use std::{
    fs::File,
    io::{self, Cursor, Write},
    os::fd::AsFd,
    panic::PanicHookInfo,
};

const LINE_CAPACITY: usize = 512;

/// Build a panic hook that writes only the panic location to a duplicated stderr fd,
/// redacting the payload. Install unwrapped at the start of binary `main` (never in
/// libraries or tests); wrapping it, reading [`PanicHookInfo`], or calling `std::panic`
/// defaults can re-expose payloads, and a panic inside a hook aborts the process.
///
/// ```no_run
/// #[tokio::main]
/// async fn main() {
///     std::panic::set_hook(batter_core::redacting_panic_hook());
///     // Parse arguments, load configuration and initialize tracing after it.
/// }
/// ```
///
/// ```compile_fail
/// #![deny(unused_must_use)]
/// fn main() {
///     batter_core::redacting_panic_hook();
/// }
/// ```
///
/// ```text
/// a thread panicked at src/main.rs:12:5; panic payload redacted
/// ```
#[must_use = "the hook does nothing until the application root installs it"]
pub fn redacting_panic_hook() -> Box<dyn Fn(&PanicHookInfo<'_>) + Send + Sync + 'static> {
    Box::new(|info: &PanicHookInfo<'_>| {
        let site = info
            .location()
            .map(|location| Site::new(location.file(), location.line(), location.column()));
        report(site);
    })
}

#[derive(Clone, Copy)]
struct Site<'a> {
    file: &'a str,
    line: u32,
    column: u32,
}

impl<'a> Site<'a> {
    fn new(file: &'a str, line: u32, column: u32) -> Self {
        Self { file, line, column }
    }
}

// Write through a duplicate of descriptor 2, never through the `Stderr`
// lock; without a descriptor to spare, write nothing.
fn report(site: Option<Site<'_>>) {
    if let Ok(descriptor) = io::stderr().as_fd().try_clone_to_owned() {
        emit(&mut File::from(descriptor), site);
    }
}

fn emit(output: &mut dyn Write, site: Option<Site<'_>>) {
    let mut line = [0_u8; LINE_CAPACITY];
    let mut cursor = Cursor::new(&mut line[..]);
    let _ = match render(&mut cursor, site) {
        Ok(()) => {
            let rendered = usize::try_from(cursor.position()).unwrap_or(LINE_CAPACITY);
            output.write_all(&line[..rendered])
        }
        Err(_) => render(output, site),
    };
}

fn render(output: &mut dyn Write, site: Option<Site<'_>>) -> io::Result<()> {
    match site {
        Some(Site { file, line, column }) => write!(
            output,
            "\na thread panicked at {file}:{line}:{column}; panic payload redacted\n"
        ),
        None => output
            .write_all(b"\na thread panicked at an unknown location; panic payload redacted\n"),
    }
}

#[cfg(test)]
mod tests;
