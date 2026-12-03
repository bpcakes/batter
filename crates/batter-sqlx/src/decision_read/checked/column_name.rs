//! Strict SQLx 0.9 column-name and override-suffix matcher for [`super::PgCheckedRow`].
//!
//! Mirrors `sqlx-macros-core`'s `ColumnDecl::parse`: the base identifier must
//! match the struct field name with no whitespace or comments before `!`, `?`,
//! or `:`, and any `: Type` suffix must parse as a complete Rust type override
//! (honouring Rust whitespace and comments while rejecting bare keywords, empty
//! types, unclosed delimiters, or trailing tokens).

const MAX_TYPE_DEPTH: usize = 16;

const PATH_KEYWORDS: &[&str] = &["crate", "self", "super"];

const FORBIDDEN_TYPE_KEYWORDS: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "dyn", "else", "enum", "extern", "false",
    "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref",
    "return", "static", "struct", "trait", "true", "type", "unsafe", "use", "where", "while",
    "abstract", "become", "box", "do", "final", "gen", "macro", "override", "priv", "try",
    "typeof", "unsized", "virtual", "yield",
];

/// Match a PostgreSQL output column name against a Rust struct field name,
/// allowing SQLx 0.9's column override suffixes (`!`, `?`, `: Type`,
/// `!: Type`, `?: Type`) while rejecting malformed suffixes and pre-delimiter
/// whitespace or comments.
pub(super) fn matches_field_column(column_name: &str, field: &str) -> bool {
    let Some(suffix) = column_name.strip_prefix(field) else {
        return false;
    };
    if suffix.is_empty() {
        return true;
    }
    if let Some(after_null) = suffix
        .strip_prefix('!')
        .or_else(|| suffix.strip_prefix('?'))
    {
        let Some(trimmed) = skip_ws_and_comments(after_null) else {
            return false;
        };
        if trimmed.is_empty() {
            return true;
        }
        let Some(ty) = trimmed.strip_prefix(':') else {
            return false;
        };
        return is_valid_type_override(ty);
    }
    let Some(ty) = suffix.strip_prefix(':') else {
        return false;
    };
    is_valid_type_override(ty)
}

fn is_valid_type_override(input: &str) -> bool {
    let Some(rest) = parse_type(input, 0) else {
        return false;
    };
    matches!(skip_ws_and_comments(rest), Some(""))
}

/// Advance past Rust whitespace, `// ...` line comments, and nested `/* ... */`
/// block comments, returning `None` if a block comment is unclosed.
fn skip_ws_and_comments(mut s: &str) -> Option<&str> {
    loop {
        s = s.trim_start();
        if let Some(rest) = s.strip_prefix("//") {
            s = rest.find('\n').map_or("", |newline| &rest[newline + 1..]);
        } else if let Some(mut rest) = s.strip_prefix("/*") {
            let mut depth = 1_usize;
            while depth > 0 {
                let bytes = rest.as_bytes();
                let mut idx = 0;
                let mut found = false;
                while idx + 1 < bytes.len() {
                    if bytes[idx] == b'/' && bytes[idx + 1] == b'*' {
                        depth += 1;
                        rest = &rest[idx + 2..];
                        found = true;
                        break;
                    }
                    if bytes[idx] == b'*' && bytes[idx + 1] == b'/' {
                        depth -= 1;
                        rest = &rest[idx + 2..];
                        found = true;
                        break;
                    }
                    idx += 1;
                }
                if !found {
                    return None;
                }
            }
            s = rest;
        } else {
            return Some(s);
        }
    }
}

fn parse_type(input: &str, depth: usize) -> Option<&str> {
    if depth > MAX_TYPE_DEPTH {
        return None;
    }
    let s = skip_ws_and_comments(input)?;
    if s.is_empty() {
        return None;
    }
    if let Some(rest) = s.strip_prefix('_')
        && !rest.starts_with(is_ident_continue)
    {
        return Some(rest);
    }
    if let Some(rest) = s.strip_prefix('(') {
        return parse_tuple(rest, depth + 1);
    }
    if let Some(rest) = s.strip_prefix('[') {
        return parse_slice_or_array(rest, depth + 1);
    }
    if let Some(rest) = s.strip_prefix('&') {
        return parse_reference(rest, depth + 1);
    }
    parse_type_path(s, depth + 1)
}

fn parse_reference(input: &str, depth: usize) -> Option<&str> {
    let mut s = skip_ws_and_comments(input)?;
    if let Some(after_tick) = s.strip_prefix('\'') {
        s = skip_ws_and_comments(parse_lifetime(after_tick)?)?;
    }
    if let Some(rest) = s.strip_prefix("mut")
        && !rest.starts_with(is_ident_continue)
    {
        s = skip_ws_and_comments(rest)?;
    }
    parse_type(s, depth)
}

fn parse_tuple(input: &str, depth: usize) -> Option<&str> {
    let mut s = skip_ws_and_comments(input)?;
    if let Some(rest) = s.strip_prefix(')') {
        return Some(rest);
    }
    loop {
        s = skip_ws_and_comments(parse_type(s, depth)?)?;
        if let Some(rest) = s.strip_prefix(',') {
            s = skip_ws_and_comments(rest)?;
            if let Some(end) = s.strip_prefix(')') {
                return Some(end);
            }
        } else {
            return s.strip_prefix(')');
        }
    }
}

fn parse_slice_or_array(input: &str, depth: usize) -> Option<&str> {
    let s = skip_ws_and_comments(parse_type(input, depth)?)?;
    if let Some(rest) = s.strip_prefix(']') {
        return Some(rest);
    }
    let after_semi = skip_ws_and_comments(s.strip_prefix(';')?)?;
    let rest = skip_ws_and_comments(parse_array_len(after_semi)?)?;
    rest.strip_prefix(']')
}

fn parse_array_len(s: &str) -> Option<&str> {
    if s.starts_with(|c: char| c.is_ascii_digit()) {
        let end = s
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(s.len());
        return Some(&s[end..]);
    }
    let mut cur = s.strip_prefix("::").map_or(s, |r| r);
    cur = skip_ws_and_comments(cur)?;
    let (first, mut rest) = parse_path_segment_ident(cur)?;
    let mut saw_sep = false;
    while let Some(after_sep) = skip_ws_and_comments(rest)?.strip_prefix("::") {
        saw_sep = true;
        let (_, next) = parse_path_segment_ident(skip_ws_and_comments(after_sep)?)?;
        rest = next;
    }
    if !saw_sep && PATH_KEYWORDS.contains(&first) {
        return None;
    }
    Some(rest)
}

fn parse_type_path(input: &str, depth: usize) -> Option<&str> {
    let mut s = skip_ws_and_comments(input)?;
    let has_leading_sep = if let Some(rest) = s.strip_prefix("::") {
        s = skip_ws_and_comments(rest)?;
        true
    } else {
        false
    };
    let mut segment_index = 0_usize;
    loop {
        let (ident, rest) = parse_path_segment_ident(s)?;
        if PATH_KEYWORDS.contains(&ident) && (has_leading_sep || segment_index > 0) {
            return None;
        }
        let last_was_path_kw = PATH_KEYWORDS.contains(&ident);
        s = skip_ws_and_comments(rest)?;
        if let Some(after_lt) = s.strip_prefix('<') {
            if last_was_path_kw {
                return None;
            }
            s = skip_ws_and_comments(parse_generic_args(after_lt, depth)?)?;
        }
        if let Some(after_sep) = s.strip_prefix("::") {
            s = skip_ws_and_comments(after_sep)?;
            segment_index += 1;
        } else {
            if last_was_path_kw {
                return None;
            }
            return Some(s);
        }
    }
}

fn parse_generic_args(input: &str, depth: usize) -> Option<&str> {
    let mut s = skip_ws_and_comments(input)?;
    if s.starts_with('>') {
        return None;
    }
    loop {
        let next = if let Some(after_tick) = s.strip_prefix('\'') {
            parse_lifetime(after_tick)?
        } else {
            parse_type(s, depth)?
        };
        s = skip_ws_and_comments(next)?;
        if let Some(rest) = s.strip_prefix(',') {
            s = skip_ws_and_comments(rest)?;
            if let Some(end) = s.strip_prefix('>') {
                return Some(end);
            }
        } else {
            return s.strip_prefix('>');
        }
    }
}

fn parse_lifetime(s: &str) -> Option<&str> {
    if let Some(rest) = s.strip_prefix('_')
        && !rest.starts_with(is_ident_continue)
    {
        return Some(rest);
    }
    if let Some(rest) = s.strip_prefix("static")
        && !rest.starts_with(is_ident_continue)
    {
        return Some(rest);
    }
    let (_, rest) = parse_plain_ident(s)?;
    Some(rest)
}

fn parse_path_segment_ident(s: &str) -> Option<(&str, &str)> {
    if let Some(after_raw) = s.strip_prefix("r#") {
        let (ident, rest) = take_ident_chars(after_raw)?;
        if ident == "_" || ident == "Self" || PATH_KEYWORDS.contains(&ident) {
            return None;
        }
        return Some((ident, rest));
    }
    let (ident, rest) = take_ident_chars(s)?;
    if ident == "_" || FORBIDDEN_TYPE_KEYWORDS.contains(&ident) {
        return None;
    }
    Some((ident, rest))
}

fn parse_plain_ident(s: &str) -> Option<(&str, &str)> {
    let (ident, rest) = parse_path_segment_ident(s)?;
    if PATH_KEYWORDS.contains(&ident) || ident == "Self" {
        return None;
    }
    Some((ident, rest))
}

fn take_ident_chars(s: &str) -> Option<(&str, &str)> {
    let mut chars = s.chars();
    let first = chars.next()?;
    if !(first.is_alphabetic() || first == '_') {
        return None;
    }
    let len = first.len_utf8()
        + chars
            .take_while(|c| is_ident_continue(*c))
            .map(char::len_utf8)
            .sum::<usize>();
    Some((&s[..len], &s[len..]))
}

fn is_ident_continue(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

#[cfg(test)]
mod tests {
    use super::matches_field_column;

    #[test]
    fn matches_exact_names_and_valid_sqlx_override_suffixes_only() {
        for accepted in [
            "allowed",
            "allowed!",
            "allowed?",
            "allowed! ",
            "allowed? ",
            "allowed! /* note */",
            "allowed! /* note */ : bool",
            "allowed!: /*units*/ i64",
            "allowed!: /* outer /* inner */ */ Option<String>",
            "allowed!: // line comment\n i64",
            "allowed: _",
            "allowed!: _",
            "allowed?: _",
            "allowed: bool",
            "allowed!: bool",
            "allowed?: bool",
            "allowed! : bool",
            "allowed? : Option<String>",
            "allowed:crate::Status",
            "allowed: super::Status",
            "allowed: self::Status",
            "allowed: Self",
            "allowed: ::std::option::Option<Vec<u8>>",
            "allowed: std::borrow::Cow<'static, str>",
            "allowed: &'static str",
            "allowed: [u8; 16]",
            "allowed: (i32, String)",
            "allowed: ()",
            "allowed: r#type::Value",
            "allowed: r#fn",
        ] {
            assert!(
                matches_field_column(accepted, "allowed"),
                "expected {accepted:?} to match field 'allowed'"
            );
        }

        for rejected in [
            "allow",
            "allowed_extra",
            "allowed2",
            "allowed ",
            "allowed : bool",
            "allowed /* comment */ !: bool",
            "allowed !",
            "allowed ?",
            "allowed:",
            "allowed: ",
            "allowed!:",
            "allowed!: ",
            "allowed!: !!!",
            "allowed: !!!",
            "allowed!: fn",
            "allowed!: struct",
            "allowed!: impl",
            "allowed!: let",
            "allowed!: crate",
            "allowed!: self",
            "allowed!: super",
            "allowed!: ::crate::Status",
            "allowed!: Foo::crate::Bar",
            "allowed!: r#self",
            "allowed!: r#crate",
            "allowed!: r#Self",
            "allowed!: /* unclosed i64",
            "allowed! /* unclosed",
            "allowed!extra",
            "allowed?extra",
            "allowed! extra",
            "allowed!!",
            "allowed??",
            "allowed: Foo Bar",
            "allowed: Foo<Bar",
            "allowed: Foo<>",
            "allowed: ::",
            "allowed: 123",
            "x_allowed",
            "",
        ] {
            assert!(
                !matches_field_column(rejected, "allowed"),
                "expected {rejected:?} NOT to match field 'allowed'"
            );
        }
    }
}
