//! Frontend message shapes used in the scripted SQLx transcript.
/// One frontend message, as recorded in a transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Frontend {
    Startup,
    NamedParse(String),
    UnnamedParse(String),
    Describe,
    Bind,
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
    Bind(String),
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
                let name = fields.text()?.into();
                let formats = fields.formats()?;
                let count = fields.count()?;
                if formats > 1 && formats != count {
                    return None;
                }
                for _ in 0..count {
                    let len = i32::from_be_bytes(fields.take(4)?.try_into().ok()?);
                    if len != -1 {
                        fields.take(usize::try_from(len).ok()?)?;
                    }
                }
                fields.formats()?;
                Self::Bind(name)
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
            Self::Bind(_) => Frontend::Bind,
            Self::Execute => Frontend::Execute,
            Self::Close(_) => Frontend::Close,
            Self::Sync => Frontend::Sync,
            Self::Query(sql) => Frontend::Query(sql.clone()),
            Self::Terminate => Frontend::Terminate,
            Self::Other(kind) => Frontend::Other(*kind),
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

    fn formats(&mut self) -> Option<usize> {
        let count = self.count()?;
        for _ in 0..count {
            if !matches!(self.take(2)?, [0, 0] | [0, 1]) {
                return None;
            }
        }
        Some(count)
    }

    fn oids(&mut self) -> Option<Vec<u32>> {
        let count = self.count()?;
        let (oids, _) = self.take(count * 4)?.as_chunks::<4>();
        Some(oids.iter().copied().map(u32::from_be_bytes).collect())
    }
}
