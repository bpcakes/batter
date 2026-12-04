//! Frontend message shapes used in the scripted SQLx transcript.
/// One frontend message, as recorded in a transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Frontend {
    Startup,
    NamedParse(String),
    UnnamedParse(String),
    Describe,
    Bind(Vec<Argument>),
    Execute,
    Close,
    Sync,
    Query(String),
    Terminate,
    Other(u8),
}

impl Frontend {
    pub fn carries_sql(&self, sql: &str) -> bool {
        matches!(self, Self::Query(text) | Self::NamedParse(text) | Self::UnnamedParse(text) if text == sql)
    }
}

/// One decoded frontend message with the names its replies depend on;
/// `Describe` and `Bind` carry their statement name.
pub enum Wire {
    Parse {
        name: String,
        sql: String,
        parameters: Vec<u32>,
    },
    Describe(String),
    Bind {
        statement: String,
        arguments: Vec<Argument>,
        results: Formats,
    },
    Execute,
    Close(Target),
    Sync,
    Query(String),
    Terminate,
    Other(u8),
}

pub enum Target {
    Statement(String),
    Portal,
}

impl Wire {
    pub fn decode(kind: u8, body: &[u8]) -> Option<Self> {
        let mut fields = Fields(body);
        let wire = match kind {
            b'P' => Self::Parse {
                name: fields.text()?.into(),
                sql: fields.text()?.into(),
                parameters: fields.oids()?,
            },
            b'D' if fields.take(1)? == b"S" => Self::Describe(fields.text()?.into()),
            b'B' if fields.text()?.is_empty() => {
                let statement = fields.text()?.into();
                let formats = fields.formats()?;
                let count = fields.count()?;
                if !formats.valid_count(count) {
                    return None;
                }
                let mut arguments = Vec::new();
                for index in 0..count {
                    let len = i32::from_be_bytes(fields.take(4)?.try_into().ok()?);
                    let value = match len {
                        -1 => None,
                        bytes => Some(fields.take(usize::try_from(bytes).ok()?)?.to_vec()),
                    };
                    arguments.push(Argument {
                        format: formats.at(index)?,
                        value,
                    });
                }
                Self::Bind {
                    statement,
                    arguments,
                    results: fields.formats()?,
                }
            }
            // The scripted replies run the unnamed portal to completion.
            b'E' if fields.text()?.is_empty() && fields.take(4)? == [0; 4] => Self::Execute,
            b'C' => {
                let target = fields.take(1)?;
                let name = fields.text()?;
                Self::Close(match target {
                    b"S" => Target::Statement(name.into()),
                    b"P" if name.is_empty() => Target::Portal,
                    _ => return None,
                })
            }
            b'S' => Self::Sync,
            b'Q' => Self::Query(fields.text()?.into()),
            b'X' => Self::Terminate,
            b'D' | b'B' | b'E' => return None,
            other => return Some(Self::Other(other)),
        };
        fields.0.is_empty().then_some(wire)
    }

    pub fn recorded(&self) -> Frontend {
        match self {
            Self::Parse { name, sql, .. } if name.is_empty() => Frontend::UnnamedParse(sql.clone()),
            Self::Parse { sql, .. } => Frontend::NamedParse(sql.clone()),
            Self::Describe(_) => Frontend::Describe,
            Self::Bind { arguments, .. } => Frontend::Bind(arguments.clone()),
            Self::Execute => Frontend::Execute,
            Self::Close(_) => Frontend::Close,
            Self::Sync => Frontend::Sync,
            Self::Query(sql) => Frontend::Query(sql.clone()),
            Self::Terminate => Frontend::Terminate,
            Self::Other(kind) => Frontend::Other(*kind),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Argument {
    pub format: Format,
    pub value: Option<Vec<u8>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Text,
    Binary,
}

/// An omitted format list means uniform text.
pub enum Formats {
    Uniform(Format),
    PerValue(Vec<Format>),
}

impl Formats {
    pub fn valid_count(&self, values: usize) -> bool {
        match self {
            Self::Uniform(_) => true,
            Self::PerValue(codes) => codes.len() == values,
        }
    }

    fn at(&self, index: usize) -> Option<Format> {
        match self {
            Self::Uniform(code) => Some(*code),
            Self::PerValue(codes) => codes.get(index).copied(),
        }
    }

    pub fn serves_binary(&self, columns: usize) -> bool {
        columns == 0
            || match self {
                Self::Uniform(format) => *format == Format::Binary,
                Self::PerValue(codes) => codes.iter().all(|code| *code == Format::Binary),
            }
    }
}

/// A protocol 3.0 startup for the scripted login, fully terminated.
pub fn startup(body: &[u8], login: &str) -> Option<()> {
    let mut fields = Fields(body);
    if fields.take(4)? != 196_608_i32.to_be_bytes() {
        return None;
    }
    let mut user = None;
    loop {
        let key = fields.text()?;
        if key.is_empty() {
            return (fields.0.is_empty() && user == Some(login)).then_some(());
        }
        let value = fields.text()?;
        if key == "user" && user.replace(value).is_some() {
            return None;
        }
    }
}

struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn take(&mut self, length: usize) -> Option<&'a [u8]> {
        let (part, rest) = self.0.split_at_checked(length)?;
        self.0 = rest;
        Some(part)
    }

    fn text(&mut self) -> Option<&'a str> {
        let end = self.0.iter().position(|byte| *byte == 0)?;
        let text = std::str::from_utf8(self.take(end)?).ok()?;
        self.take(1)?;
        Some(text)
    }

    fn count(&mut self) -> Option<usize> {
        Some(usize::from(u16::from_be_bytes(
            self.take(2)?.try_into().ok()?,
        )))
    }

    fn formats(&mut self) -> Option<Formats> {
        let count = self.count()?;
        let mut codes = Vec::new();
        for _ in 0..count {
            codes.push(match self.take(2)? {
                [0, 0] => Format::Text,
                [0, 1] => Format::Binary,
                _ => return None,
            });
        }
        Some(match codes.as_slice() {
            [] => Formats::Uniform(Format::Text),
            [one] => Formats::Uniform(*one),
            _ => Formats::PerValue(codes),
        })
    }

    fn oids(&mut self) -> Option<Vec<u32>> {
        let count = self.count()?;
        let (oids, _) = self.take(count * 4)?.as_chunks::<4>();
        Some(oids.iter().copied().map(u32::from_be_bytes).collect())
    }
}
