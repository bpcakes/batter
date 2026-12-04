//! The `Cookie` field parser behind `BrowserCredentials::cookie`.
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]

use super::{CookieHeaderError, CookieHeaderPolicy, CookieName, CookieValue, read_fields};
use axum::http::{HeaderMap, HeaderValue, header};

fn headers(values: &[&str]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for value in values {
        headers.append(header::COOKIE, HeaderValue::from_str(value).unwrap());
    }
    headers
}

fn read(
    headers: &HeaderMap,
    policy: CookieHeaderPolicy,
) -> Result<Option<&str>, CookieHeaderError> {
    let name = CookieName::new("session").unwrap();
    read_fields(headers.get_all(header::COOKIE).iter(), &name, policy)
        .map(|value| value.map(CookieValue::as_str))
}

#[test]
fn every_cookie_field_is_scanned_and_target_values_remain_opaque() {
    for (fields, expected) in [
        (vec![], None),
        (vec!["session=abc"], Some("abc")),
        (vec!["other=x; session=abc"], Some("abc")),
        (vec!["session=abc; other=x"], Some("abc")),
        (vec!["Session=abc"], None),
        (vec!["session="], Some("")),
        (vec!["session=a=b"], Some("a=b")),
        (vec![" session = abc "], Some("abc")),
        (vec!["other=x", "session=abc"], Some("abc")),
        (vec!["session=abc; Session=def"], Some("abc")),
        (vec!["sessions=abc"], None),
        (vec!["__Host-session=abc"], None),
        (vec![";;session=abc;;"], Some("abc")),
        (vec!["session=abc%20def"], Some("abc%20def")),
    ] {
        let headers = headers(&fields);
        for policy in [CookieHeaderPolicy::Strict, CookieHeaderPolicy::TargetOnly] {
            assert_eq!(read(&headers, policy).unwrap(), expected, "{fields:?}");
        }
    }
}

#[test]
fn duplicate_or_malformed_targets_are_never_accepted() {
    for fields in [
        vec!["session=one; session=two"],
        vec!["session=one", "session=two"],
    ] {
        let headers = headers(&fields);
        for policy in [CookieHeaderPolicy::Strict, CookieHeaderPolicy::TargetOnly] {
            assert_eq!(
                read(&headers, policy),
                Err(CookieHeaderError::DuplicateTarget)
            );
        }
    }
    for field in [
        "session",
        "session=\"quoted\"",
        "session=comma,value",
        "session=tab\tvalue",
    ] {
        let headers = headers(&[field]);
        let expected = if field == "session" {
            CookieHeaderError::MalformedPair
        } else {
            CookieHeaderError::InvalidTargetValue
        };
        for policy in [CookieHeaderPolicy::Strict, CookieHeaderPolicy::TargetOnly] {
            assert_eq!(read(&headers, policy), Err(expected), "{field:?}");
        }
    }
}

#[test]
fn malformed_unrelated_pairs_obey_the_selected_policy() {
    for field in [
        "broken; session=abc",
        "other=\"bad\"; session=abc",
        "other=café; session=abc",
        "session=abc; other=café",
    ] {
        let headers = headers(&[field]);
        assert_eq!(
            read(&headers, CookieHeaderPolicy::TargetOnly),
            Ok(Some("abc"))
        );
        assert_eq!(
            read(&headers, CookieHeaderPolicy::Strict),
            Err(CookieHeaderError::MalformedPair)
        );
    }
    let headers = headers(&["broken"]);
    assert_eq!(read(&headers, CookieHeaderPolicy::TargetOnly), Ok(None));
    assert_eq!(
        read(&headers, CookieHeaderPolicy::Strict),
        Err(CookieHeaderError::MalformedPair)
    );
}

#[test]
fn non_utf8_fields_cannot_hide_a_target_before_or_after_it() {
    for non_utf8_first in [true, false] {
        let mut headers = HeaderMap::new();
        let invalid = HeaderValue::from_bytes(b"\xff").unwrap();
        if non_utf8_first {
            headers.append(header::COOKIE, invalid.clone());
        }
        headers.append(header::COOKIE, HeaderValue::from_static("session=abc"));
        if !non_utf8_first {
            headers.append(header::COOKIE, invalid);
        }
        for policy in [CookieHeaderPolicy::Strict, CookieHeaderPolicy::TargetOnly] {
            assert_eq!(read(&headers, policy), Err(CookieHeaderError::NonUtf8));
        }
    }
}

#[test]
fn cookie_header_errors_are_sanitized() {
    let secret = "secret-cookie-value";
    let headers = headers(&[&format!("session={secret}; session=other")]);
    let error = read(&headers, CookieHeaderPolicy::TargetOnly).unwrap_err();
    for text in [format!("{error:?}"), error.to_string()] {
        assert!(!text.contains(secret), "{text}");
    }
}
