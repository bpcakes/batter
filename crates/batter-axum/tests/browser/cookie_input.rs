//! Cookie name and value validation. The `Cookie` field parser that
//! `BrowserCredentials::cookie` reads through is unit-tested beside it.
use batter_axum::browser::{CookieName, CookieValue};

#[test]
fn cookie_names_use_the_exact_case_sensitive_token_subset() {
    for name in [
        "session",
        "studio_session",
        "identity-session",
        "__Host-session",
        "A",
        "a1",
        "!#$%&'*+-.^_`|~",
    ] {
        assert_eq!(CookieName::new(name).unwrap().as_str(), name);
    }
    for name in [
        "",
        " session",
        "ses sion",
        "session\t",
        "session\n",
        "session\r",
        "session\0",
        "sessión",
        "name=value",
        "name;value",
        "name,value",
        "name/value",
        "name\\value",
        "name\"value",
        "name(value",
        "name<value",
        "name>value",
        "name@value",
        "name:value",
        "name[value",
        "name]value",
        "name?value",
        "name{value",
        "name}value",
        "name\u{7f}",
    ] {
        let error = CookieName::new(name).unwrap_err();
        for text in [format!("{error:?}"), error.to_string()] {
            if !name.is_empty() {
                assert!(!text.contains(name), "{name:?}: {text}");
            }
        }
    }
    assert_ne!(
        CookieName::new("Session").unwrap(),
        CookieName::new("session").unwrap()
    );
}

#[test]
fn opaque_values_are_unquoted_unchanged_and_redacted() {
    let long = "a".repeat(8 * 1024);
    for value in [
        "",
        "abc_DEF-123",
        "YWJjZA==",
        "deadbeef",
        "DEADBEEF",
        "!#$%&'()*+-./:<=>?@[]^_`{|}~",
        long.as_str(),
    ] {
        let value = CookieValue::new(value).unwrap();
        if !value.as_str().is_empty() {
            assert!(!format!("{value:?}").contains(value.as_str()));
        }
    }
    for value in [
        " leading",
        "trailing ",
        "tab\tvalue",
        "line\nvalue",
        "return\rvalue",
        "nul\0value",
        "quoted\"value",
        "comma,value",
        "semi;value",
        "slash\\value",
        "delete\u{7f}",
        "unicodé",
        "\"quoted\"",
    ] {
        let error = CookieValue::new(value).unwrap_err();
        for text in [format!("{error:?}"), error.to_string()] {
            assert!(!text.contains(value), "{value:?}: {text}");
        }
    }
}
