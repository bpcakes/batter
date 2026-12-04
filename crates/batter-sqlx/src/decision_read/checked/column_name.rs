//! SQLx splits a column declaration at the first override delimiter and parses
//! its suffix as optional nullability followed by an optional Rust type.
//! Field-name equality against the macro's Rust identifiers checks the base.
use syn::{Token, Type, parse::ParseStream, parse::Parser};

pub(super) fn field_name(column: &str) -> Option<&str> {
    let Some(start) = column.find(['!', '?', ':']) else {
        return Some(column);
    };
    let (name, suffix) = column.split_at(start);
    if matches!(suffix, "!" | "?") {
        return Some(name);
    }
    parse_override.parse_str(suffix).ok().map(|()| name)
}

fn parse_override(input: ParseStream<'_>) -> syn::Result<()> {
    if input.peek(Token![!]) {
        input.parse::<Token![!]>()?;
    } else if input.peek(Token![?]) {
        input.parse::<Token![?]>()?;
    }
    if input.peek(Token![:]) {
        input.parse::<Token![:]>()?;
        input.parse::<Type>()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::field_name;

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
            "allowed!: [u8; 8 + 8]",
            "allowed!: super::super::Status",
            "allowed: (i32, String)",
            "allowed: ()",
            "allowed: r#type::Value",
            "allowed: r#fn",
        ] {
            assert!(
                field_name(accepted) == Some("allowed"),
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
            "allowed: ::",
            "allowed: 123",
            "allowed!: [u8; 0x]",
            "x_allowed",
            "",
        ] {
            assert!(
                field_name(rejected) != Some("allowed"),
                "expected {rejected:?} NOT to match field 'allowed'"
            );
        }
    }
}
