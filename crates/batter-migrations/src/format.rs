use crate::Error;
use crate::error::Result;
use crate::file::parse_name;
use std::collections::BTreeMap;
use std::io::{Read, Take};

pub(super) const MAX_BYTES: u64 = 64 * 1024 * 1024;
const BLOCK: usize = 512;
const NAME: usize = 100;
const LONG_LINK: &[u8] = b"././@LongLink";
type Header = [u8; BLOCK];

fn header(name: &[u8], size: usize, kind: u8) -> Header {
    let mut block = [0; BLOCK];
    let n = NAME.min(name.len());
    block[..n].copy_from_slice(&name[..n]);
    block[100..107].copy_from_slice(b"0000644");
    // Format 1 uses NULs for regular-file owners, octal zeros for GNU long names.
    if kind == b'L' {
        block[108..115].fill(b'0');
        block[116..123].fill(b'0');
    }
    block[124..135].copy_from_slice(format!("{size:011o}").as_bytes());
    block[136..147].fill(b'0');
    block[148..156].fill(b' ');
    block[156] = kind;
    block[257..265].copy_from_slice(b"ustar  \0");
    let sum: u32 = block.iter().copied().map(u32::from).sum();
    block[148..155].copy_from_slice(format!("{sum:07o}").as_bytes());
    block[155] = 0;
    block
}

#[cfg(any(test, feature = "pack"))]
pub(super) fn encode(entries: BTreeMap<&str, &[u8]>) -> Result<Vec<u8>> {
    fn append(raw: &mut Vec<u8>, name: &[u8], data: &[u8], kind: u8) -> Result<()> {
        let size = data.len() + usize::from(kind == b'L');
        let end = raw.len() + BLOCK + size.next_multiple_of(BLOCK);
        if end + 2 * BLOCK > MAX_BYTES as usize {
            return Err(Error::ExpandedLimit);
        }
        raw.extend_from_slice(&header(name, size, kind));
        raw.extend_from_slice(data);
        raw.resize(end, 0);
        Ok(())
    }

    let mut raw = Vec::new();
    for (name, data) in entries {
        if name.len() > NAME {
            append(&mut raw, LONG_LINK, name.as_bytes(), b'L')?;
        }
        append(&mut raw, name.as_bytes(), data, 0)?;
    }
    raw.resize(raw.len() + 2 * BLOCK, 0);
    Ok(raw)
}

fn noncanonical() -> Error {
    Error::Integrity("non-canonical format-1 migration archive".into())
}

fn block(input: &mut Take<impl Read>) -> Result<Header> {
    if input.limit() <= BLOCK as u64 {
        return Err(Error::ExpandedLimit);
    }
    let mut bytes = [0; BLOCK];
    input.read_exact(&mut bytes).map_err(Error::Archive)?;
    Ok(bytes)
}

fn body(input: &mut Take<impl Read>, actual: &Header, name: &[u8], kind: u8) -> Result<Vec<u8>> {
    let size = std::str::from_utf8(&actual[124..135])
        .ok()
        .and_then(|value| usize::from_str_radix(value, 8).ok())
        .ok_or_else(noncanonical)?;
    let needed = size
        .checked_next_multiple_of(BLOCK)
        .and_then(|padded| padded.checked_add(2 * BLOCK))
        .ok_or(Error::ExpandedLimit)?;
    if needed as u64 >= input.limit() {
        return Err(Error::ExpandedLimit);
    }
    if *actual != header(name, size, kind) {
        return Err(noncanonical());
    }
    let mut data = vec![0; size];
    input.read_exact(&mut data).map_err(Error::Archive)?;
    let mut padding = [0; BLOCK];
    let tail = &mut padding[..size.next_multiple_of(BLOCK) - size];
    input.read_exact(tail).map_err(Error::Archive)?;
    if tail.iter().any(|&byte| byte != 0) {
        return Err(noncanonical());
    }
    Ok(data)
}

pub(super) fn decode(reader: impl Read) -> Result<BTreeMap<String, String>> {
    let mut input = reader.take(MAX_BYTES + 1);
    let mut files = BTreeMap::new();
    loop {
        let mut actual = block(&mut input)?;
        if actual == [0; BLOCK] {
            if block(&mut input)? != [0; BLOCK]
                || input.read(&mut [0]).map_err(Error::Archive)? != 0
            {
                return Err(noncanonical());
            }
            return Ok(files);
        }
        let name = if actual[156] == b'L' {
            let mut name = body(&mut input, &actual, LONG_LINK, b'L')?;
            if name.pop() != Some(0) || name.len() <= NAME {
                return Err(noncanonical());
            }
            actual = block(&mut input)?;
            name
        } else {
            let bytes = &actual[..NAME];
            let len = bytes.iter().position(|&b| b == 0).unwrap_or(NAME);
            bytes[..len].to_vec()
        };
        let name = String::from_utf8(name).map_err(|_| noncanonical())?;
        parse_name(&name)?;
        if files
            .last_key_value()
            .is_some_and(|(last, _)| last >= &name)
        {
            return Err(noncanonical());
        }
        let sql = body(&mut input, &actual, name.as_bytes(), 0)?;
        let sql = String::from_utf8(sql)
            .map_err(|_| Error::Integrity(format!("invalid UTF-8 in archived {name}")))?;
        files.insert(name, sql);
    }
}

#[cfg(test)]
mod tests;
