//! Strict SQLx 0.9 column-name and override-suffix matcher for [`super::PgCheckedRow`].
//!
//! Mirrors `sqlx-macros-core`'s `ColumnDecl::parse`: the base identifier must
//! match the struct field name with no whitespace before `!`, `?`, or `:`, and
//! any `: Type` suffix must parse as a complete Rust type override (no empty
//! type or trailing junk).

const MAX_TYPE_DEPTH: usize = 16;

/// Match a PostgreSQL output column name against a Rust struct field name,
/// allowing SQLx 0.9's column override suffixes (`!`, `?`, `: Type`,
/// `!: Type`, `?: Type`) while rejecting malformed suffixes and pre-delimiter
/// whitespace.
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
        let trimmed = after_null.trim();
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
    rest.trim().is_empty()
}

fn parse_type(input: &str, depth: usize) -> Option<&str> {
    if depth > MAX_TYPE_DEPTH {
        return None;
    }
    let s = input.trim_start();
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
    parse_type_path(s, depth + 1)
}

fn parse_tuple(input: &str, depth: usize) -> Option<&str> {
    let mut s = input.trim_start();
    if let Some(rest) = s.strip_prefix(')') {
        return Some(rest);
    }
    loop {
        s = parse_type(s, depth)?.trim_start();
        if let Some(rest) = s.strip_prefix(',') {
            s = rest.trim_start();
            if let Some(end) = s.strip_prefix(')') {
                return Some(end);
            }
        } else {
            return s.strip_prefix(')');
        }
    }
}

fn parse_slice_or_array(input: &str, depth: usize) -> Option<&str> {
    let s = parse_type(input, depth)?.trim_start();
    if let Some(rest) = s.strip_prefix(']') {
        return Some(rest);
    }
    let after_semi = s.strip_prefix(';')?.trim_start();
    let rest = parse_array_len(after_semi)?.trim_start();
    rest.strip_prefix(']')
}

fn parse_array_len(s: &str) -> Option<&str> {
    if s.starts_with(|c: char| c.is_ascii_digit()) {
        let end = s
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(s.len());
        return Some(&s[end..]);
    }
    // Simple const path (e.g. `LEN` or `crate::LEN`).
    let mut cur = s.strip_prefix("::").unwrap_or(s);
    cur = parse_ident(cur)?;
    while let Some(after_sep) = cur.trim_start().strip_prefix("::") {
        cur = parse_ident(after_sep.trim_start())?;
    }
    Some(cur)
}

fn parse_type_path(input: &str, depth: usize) -> Option<&str> {
    let mut s = input.trim_start();
    if let Some(rest) = s.strip_prefix("::") {
        s = rest.trim_start();
    }
    loop {
        s = parse_ident(s)?.trim_start();
        if let Some(after_lt) = s.strip_prefix('<') {
            s = parse_generic_args(after_lt, depth)?.trim_start();
        }
        if let Some(after_sep) = s.strip_prefix("::") {
            s = after_sep.trim_start();
        } else {
            return Some(s);
        }
    }
}

fn parse_generic_args(input: &str, depth: usize) -> Option<&str> {
    let mut s = input.trim_start();
    if s.starts_with('>') {
        return None;
    }
    loop {
        s = if let Some(after_tick) = s.strip_prefix('\'') {
            parse_lifetime(after_tick)?
        } else {
            parse_type(s, depth)?
        }
        .trim_start();
        if let Some(rest) = s.strip_prefix(',') {
            s = rest.trim_start();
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
    parse_ident(s)
}

fn parse_ident(s: &str) -> Option<&str> {
    let s = s.strip_prefix("r#").unwrap_or(s);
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
    if &s[..len] == "_" {
        return None;
    }
    Some(&s[len..])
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
            "allowed: _",
            "allowed!: _",
            "allowed?: _",
            "allowed: bool",
            "allowed!: bool",
            "allowed?: bool",
            "allowed! : bool",
            "allowed? : Option<String>",
            "allowed:crate::Status",
            "allowed: ::std::option::Option<Vec<u8>>",
            "allowed: std::borrow::Cow<'static, str>",
            "allowed: [u8; 16]",
            "allowed: (i32, String)",
            "allowed: ()",
            "allowed: r#type::Value",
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
            "allowed !",
            "allowed ?",
            "allowed:",
            "allowed: ",
            "allowed!:",
            "allowed!: ",
            "allowed!: !!!",
            "allowed: !!!",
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
