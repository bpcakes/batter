mod index;
#[cfg(test)]
mod tests;

pub(super) use index::Index;

const FILLER: u8 = b'x';

// matchit 0.8.4 names captures from `a` and panics while naming a 26th.
const MAX_CAPTURES: usize = 25;

#[derive(Debug, Eq, PartialEq)]
pub(super) enum SharedPath {
    Disjoint,
    Witness(String),
    Unanalyzed,
}

pub(super) fn shared_path(first: Option<&[Segment]>, second: Option<&[Segment]>) -> SharedPath {
    let (Some(first), Some(second)) = (first, second) else {
        return SharedPath::Unanalyzed;
    };
    // A different literal makes the entire witness impossible. Avoid
    // building and then discarding the common prefix for disjoint groups.
    for (a, b) in first.iter().zip(second) {
        let (Segment::Literal(a), Segment::Literal(b)) = (a, b) else {
            break;
        };
        if a != b {
            return SharedPath::Disjoint;
        }
    }
    match witness(first, second).map(String::from_utf8) {
        None => SharedPath::Disjoint,
        Some(Ok(path)) => SharedPath::Witness(path),
        Some(Err(_)) => SharedPath::Unanalyzed,
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum Segment {
    Literal(Vec<u8>),
    Capture(Vec<u8>),
    Wildcard(Vec<u8>),
}

pub(super) fn parse(pattern: &str) -> Option<Vec<Segment>> {
    let bytes = pattern.as_bytes().strip_prefix(b"/")?;
    let mut segments = Vec::new();
    let mut index = 0;
    loop {
        let (segment, end) = parse_segment(bytes, index)?;
        let last = end == bytes.len();
        if matches!(segment, Segment::Wildcard(_)) && !last {
            return None;
        }
        segments.push(segment);
        if last {
            break;
        }
        index = end + 1;
    }
    let captures = segments
        .iter()
        .filter(|segment| matches!(segment, Segment::Capture(_)))
        .count();
    (captures <= MAX_CAPTURES).then_some(segments)
}

fn parse_segment(bytes: &[u8], mut index: usize) -> Option<(Segment, usize)> {
    let mut literal = Vec::new();
    while let Some(&byte) = bytes.get(index) {
        if byte == b'/' {
            break;
        } else if matches!(byte, b'{' | b'}') && bytes.get(index + 1) == Some(&byte) {
            literal.push(byte);
            index += 2;
        } else if byte == b'{' {
            let (wildcard, close) = parameter(bytes, index + 1)?;
            let end = close + 1;
            if !matches!(bytes.get(end), None | Some(b'/')) {
                return None;
            }
            let segment = if wildcard {
                Segment::Wildcard(literal)
            } else {
                Segment::Capture(literal)
            };
            return Some((segment, end));
        } else if byte == b'}' {
            return None;
        } else {
            literal.push(byte);
            index += 1;
        }
    }
    Some((Segment::Literal(literal), index))
}

fn parameter(bytes: &[u8], start: usize) -> Option<(bool, usize)> {
    let first = *bytes.get(start)?;
    if first == b'}' {
        return None;
    }
    let mut index = start + 1;
    while let Some(&byte) = bytes.get(index) {
        match byte {
            b'}' if bytes.get(index + 1) == Some(&b'}') => index += 2,
            b'}' => {
                let wildcard = first == b'*';
                return (!wildcard || index > start + 1).then_some((wildcard, index));
            }
            b'*' | b'/' => return None,
            _ => index += 1,
        }
    }
    None
}

fn witness(first: &[Segment], second: &[Segment]) -> Option<Vec<u8>> {
    let mut path = Vec::new();
    for index in 0.. {
        let pair = (first.get(index), second.get(index));
        match pair {
            (None, None) => return Some(path),
            (Some(Segment::Wildcard(a)), Some(Segment::Wildcard(b))) => {
                path.push(b'/');
                path.extend_from_slice(longer_compatible(a, b)?);
                path.push(FILLER);
                return Some(path);
            }
            (Some(Segment::Wildcard(prefix)), Some(_)) => {
                return wildcard_tail(path, prefix, &second[index..]);
            }
            (Some(_), Some(Segment::Wildcard(prefix))) => {
                return wildcard_tail(path, prefix, &first[index..]);
            }
            (Some(a), Some(b)) => {
                let last = index + 1 == first.len();
                path.push(b'/');
                path.extend(segment_witness(
                    a,
                    b,
                    if last {
                        SegmentPosition::Last
                    } else {
                        SegmentPosition::Interior
                    },
                )?);
            }
            (None, Some(_)) | (Some(_), None) => return None,
        }
    }
    None
}

fn segment_witness(first: &Segment, second: &Segment, last: SegmentPosition) -> Option<Vec<u8>> {
    let last = last == SegmentPosition::Last;
    match (first, second) {
        (Segment::Literal(a), Segment::Literal(b)) => (a == b).then(|| a.clone()),
        (Segment::Literal(literal), Segment::Capture(prefix))
        | (Segment::Capture(prefix), Segment::Literal(literal)) => {
            let remainder_allowed = !last || literal.len() > prefix.len();
            (literal.starts_with(prefix) && remainder_allowed).then(|| literal.clone())
        }
        (Segment::Capture(a), Segment::Capture(b)) => {
            let mut segment = longer_compatible(a, b)?.to_vec();
            segment.push(FILLER);
            Some(segment)
        }
        (Segment::Wildcard(_), _) | (_, Segment::Wildcard(_)) => None,
    }
}

fn wildcard_tail(mut path: Vec<u8>, prefix: &[u8], rest: &[Segment]) -> Option<Vec<u8>> {
    let (head, tail) = rest.split_first()?;
    path.push(b'/');
    match head {
        Segment::Literal(literal) => {
            if !literal.starts_with(prefix) || (literal.len() == prefix.len() && tail.is_empty()) {
                return None;
            }
            path.extend_from_slice(literal);
        }
        Segment::Capture(capture) | Segment::Wildcard(capture) => {
            path.extend_from_slice(longer_compatible(capture, prefix)?);
            path.push(FILLER);
        }
    }
    for segment in tail {
        path.push(b'/');
        match segment {
            Segment::Literal(literal) => path.extend_from_slice(literal),
            Segment::Capture(prefix) | Segment::Wildcard(prefix) => {
                path.extend_from_slice(prefix);
                path.push(FILLER);
            }
        }
    }
    Some(path)
}

fn longer_compatible<'a>(first: &'a [u8], second: &'a [u8]) -> Option<&'a [u8]> {
    if first.starts_with(second) {
        Some(first)
    } else if second.starts_with(first) {
        Some(second)
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SegmentPosition {
    Last,
    Interior,
}
