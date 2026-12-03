use super::jsonb::{
    JsonbArray, JsonbSlice, JsonbValue, MAX_JSONB_CONTAINER_DEPTH, Step, drop_value_iteratively,
    encode_jsonb_array_with_stack,
};
use super::private::Sealed;
use super::*;
use crate::PgDecisionQuery;
use serde_json::{Value, json};
use sqlx::{
    Arguments,
    postgres::{PgArgumentBuffer, PgTypeInfo, types::Oid},
};

fn assert_oid<T: Type<Postgres> + PgHasArrayType>() {
    assert!(T::type_info().oid().is_some());
    assert!(T::array_type_info().oid().is_some());
}

fn bind_non_static<'outer: 'inner, 'inner>(
    query: PgDecisionQuery,
    opt_str: &'inner Option<&'outer str>,
    opt_cow: &'inner Option<Cow<'outer, str>>,
    vec_str: &'inner Vec<&'outer str>,
    slice_opt_bytes: &'inner [Option<&'outer [u8]>],
    opt_vec_str: &'inner Option<Vec<&'outer str>>,
) -> PgDecisionQuery {
    query
        .bind(opt_str)
        .bind(opt_cow)
        .bind(vec_str)
        .bind(slice_opt_bytes)
        .bind(opt_vec_str)
}

fn bind_non_static_json<'outer: 'inner, 'inner>(
    query: PgDecisionQuery,
    json_ref: &'outer Value,
    opt_json_ref: &'inner Option<&'outer Value>,
    slice_json_refs: &'inner [&'outer Value],
    slice_opt_json_refs: &'inner [Option<&'outer Value>],
) -> PgDecisionQuery {
    query
        .bind(json_ref)
        .bind(opt_json_ref)
        .bind(slice_json_refs)
        .bind(slice_opt_json_refs)
}

#[test]
fn every_sealed_bind_family_carries_a_static_oid_and_encodes() {
    assert_oid::<bool>();
    assert_oid::<i16>();
    assert_oid::<i32>();
    assert_oid::<i64>();
    assert_oid::<f32>();
    assert_oid::<f64>();
    assert_oid::<Uuid>();
    assert_oid::<&str>();
    assert_oid::<String>();
    assert_oid::<Box<str>>();
    assert_oid::<Cow<'_, str>>();
    assert_oid::<&[u8]>();
    assert_oid::<Vec<u8>>();
    assert_oid::<Box<[u8]>>();
    assert_oid::<[u8; 4]>();
    assert_oid::<JsonbValue<'_>>();
    assert_eq!(
        <JsonbValue<'_> as Type<Postgres>>::type_info().oid(),
        Some(Oid(3802))
    );
    assert_eq!(
        <JsonbValue<'_> as PgHasArrayType>::array_type_info().oid(),
        Some(Oid(3807))
    );
    assert_eq!(
        <JsonbArray<'_> as Type<Postgres>>::type_info().oid(),
        Some(Oid(3807))
    );
    assert!(<JsonbValue<'_> as Type<Postgres>>::compatible(
        &PgTypeInfo::with_oid(Oid(3802))
    ));
    assert!(!<JsonbValue<'_> as Type<Postgres>>::compatible(
        &PgTypeInfo::with_name("custom_json")
    ));
    assert!(<JsonbArray<'_> as Type<Postgres>>::compatible(
        &PgTypeInfo::with_oid(Oid(3807))
    ));
    assert!(!<JsonbArray<'_> as Type<Postgres>>::compatible(
        &PgTypeInfo::with_name("_custom_json")
    ));
    assert!(
        <Cow<'_, [u8]> as Type<Postgres>>::type_info()
            .oid()
            .is_some()
    );
    assert!(<Arc<str> as Type<Postgres>>::type_info().oid().is_some());
    assert!(<Arc<[u8]> as Type<Postgres>>::type_info().oid().is_some());

    let mut args = EncodedArguments::new();
    true.encode_oid_bound(&mut args).expect("bool");
    7_i16.encode_oid_bound(&mut args).expect("i16");
    8_i32.encode_oid_bound(&mut args).expect("i32");
    9_i64.encode_oid_bound(&mut args).expect("i64");
    1.5_f32.encode_oid_bound(&mut args).expect("f32");
    2.5_f64.encode_oid_bound(&mut args).expect("f64");
    Uuid::nil().encode_oid_bound(&mut args).expect("uuid");
    "pending".encode_oid_bound(&mut args).expect("&str");
    String::from("ready")
        .encode_oid_bound(&mut args)
        .expect("String");
    (&b"bytes"[..]).encode_oid_bound(&mut args).expect("&[u8]");
    vec![1_u8, 2].encode_oid_bound(&mut args).expect("Vec<u8>");
    [3_u8, 4].encode_oid_bound(&mut args).expect("[u8; 2]");
    Some(42_i64)
        .encode_oid_bound(&mut args)
        .expect("Option<i64>");
    None::<Uuid>
        .encode_oid_bound(&mut args)
        .expect("None::<Uuid>");
    vec![1_i64, 2]
        .encode_oid_bound(&mut args)
        .expect("Vec<i64>");
    (&[Uuid::nil()][..])
        .encode_oid_bound(&mut args)
        .expect("&[Uuid]");
    vec![Some("a"), None]
        .encode_oid_bound(&mut args)
        .expect("Vec<Option<&str>>");
    json!({"state": "ready", "attempt": 1})
        .encode_oid_bound(&mut args)
        .expect("Value");
    Value::Null
        .encode_oid_bound(&mut args)
        .expect("Value::Null");
    None::<Value>
        .encode_oid_bound(&mut args)
        .expect("None::<Value>");
    vec![Some(json!({"step": 1})), None]
        .encode_oid_bound(&mut args)
        .expect("Vec<Option<Value>>");
    None::<Vec<Value>>
        .encode_oid_bound(&mut args)
        .expect("None::<Vec<Value>>");
    assert_eq!(args.len(), 22);
}

#[test]
fn large_jsonb_document_and_null_forms_encode_with_version_one_framing() {
    let entries: Vec<Value> = (0..4_096)
        .map(|index| {
            json!({
                "index": index,
                "token": "0123456789abcdef0123456789abcdef0123456789abcdef",
                "active": index % 2 == 0,
            })
        })
        .collect();
    let large = json!({
        "kind": "authority_context",
        "items": entries,
    });
    let expected_json = serde_json::to_vec(&large).expect("valid Value serializes");
    assert!(
        expected_json.len() > 256 * 1024,
        "document must exceed 256 KiB"
    );

    let mut wire = PgArgumentBuffer::default();
    let null_flag = Encode::<Postgres>::encode_by_ref(
        &JsonbValue::new(&large, MAX_BIND_PARAMS_BYTES),
        &mut wire,
    )
    .expect("large jsonb encodes");
    assert!(matches!(null_flag, sqlx::encode::IsNull::No));
    assert_eq!(wire[0], 1, "PostgreSQL binary jsonb version 1 prefix");
    assert_eq!(&wire[1..], expected_json.as_slice());

    let mut json_null_wire = PgArgumentBuffer::default();
    let json_null_flag = Encode::<Postgres>::encode_by_ref(
        &JsonbValue::new(&Value::Null, MAX_BIND_PARAMS_BYTES),
        &mut json_null_wire,
    )
    .expect("JSON null encodes");
    assert!(matches!(json_null_flag, sqlx::encode::IsNull::No));
    assert_eq!(&*json_null_wire, b"\x01null");

    let query = PgDecisionQuery::new("SELECT $1, $2, $3, $4")
        .bind(&large)
        .bind(None::<Value>)
        .bind(None::<&Value>)
        .bind(Value::Null);
    let (_, encoded, ()) = query.into_parts();
    assert_eq!(
        encoded
            .expect("large jsonb and NULL variants encoded")
            .len(),
        4
    );
}

fn bind_double_refs(
    query: PgDecisionQuery,
    str_ref: &&str,
    bytes_ref: &&[u8],
    slice_ref: &&[&str],
    json_slice_ref: &&[&Value],
) -> PgDecisionQuery {
    query
        .bind(str_ref)
        .bind(bytes_ref)
        .bind(slice_ref)
        .bind(json_slice_ref)
}

#[test]
fn non_static_borrowed_options_cows_and_arrays_encode_cleanly() {
    let owned = String::from("ephemeral");
    let json_owned = json!({"ephemeral": owned.as_str(), "items": [1, 2, 3]});
    let opt_str = Some(owned.as_str());
    let opt_cow = Some(Cow::Borrowed(owned.as_str()));
    let vec_str = vec![owned.as_str()];
    let slice_opt_bytes = [Some(owned.as_bytes()), None];
    let opt_vec_str = Some(vec![owned.as_str()]);
    let opt_json = Some(json_owned.clone());
    let opt_json_ref = Some(&json_owned);
    let vec_json_ref = vec![&json_owned];
    let slice_opt_json = [Some(&json_owned), None];
    let str_ref = owned.as_str();
    let bytes_ref = owned.as_bytes();
    let slice_ref: &[&str] = vec_str.as_slice();
    let json_slice_ref: &[&Value] = vec_json_ref.as_slice();

    let query = bind_non_static(
        PgDecisionQuery::new("SELECT 1"),
        &opt_str,
        &opt_cow,
        &vec_str,
        &slice_opt_bytes,
        &opt_vec_str,
    );
    let query = bind_non_static_json(
        query,
        &json_owned,
        &opt_json_ref,
        &vec_json_ref,
        &slice_opt_json,
    );
    let query = bind_double_refs(query, &str_ref, &bytes_ref, &slice_ref, &json_slice_ref)
        .bind(opt_str.as_ref())
        .bind(&opt_json);
    let (_, encoded, ()) = query.into_parts();
    assert_eq!(encoded.expect("all non-static borrows encoded").len(), 15);
}

fn nested_array(depth: usize) -> Value {
    let mut current = Value::from(7_i64);
    for _ in 0..depth {
        current = Value::Array(vec![current]);
    }
    current
}

fn nested_object(depth: usize) -> Value {
    let mut current = Value::Bool(true);
    for _ in 0..depth {
        let mut map = serde_json::Map::new();
        map.insert("k".into(), current);
        current = Value::Object(map);
    }
    current
}

#[test]
fn iterative_jsonb_encoder_matches_serde_json_and_enforces_exact_nesting_bound() {
    let mixed = json!({
        "empty_arr": [],
        "empty_obj": {},
        "escaped": "quote\"slash\\tab\tline\nctrl\u{001f}",
        "nums": [-42, 0, 3.25, 9_007_199_254_740_991_i64],
        "flags": [true, false, null],
        "nested": {"a": [1, {"b": "x"}], "c": "y"},
    });
    let mut wire = PgArgumentBuffer::default();
    let mixed_null = Encode::<Postgres>::encode_by_ref(
        &JsonbValue::new(&mixed, MAX_BIND_PARAMS_BYTES),
        &mut wire,
    )
    .expect("mixed encodes");
    assert!(matches!(mixed_null, sqlx::encode::IsNull::No));
    assert_eq!(wire[0], 1);
    assert_eq!(&wire[1..], serde_json::to_vec(&mixed).unwrap().as_slice());

    for at_limit in [
        nested_array(MAX_JSONB_CONTAINER_DEPTH),
        nested_object(MAX_JSONB_CONTAINER_DEPTH),
    ] {
        let mut buf = PgArgumentBuffer::default();
        let limit_null = Encode::<Postgres>::encode_by_ref(
            &JsonbValue::new(&at_limit, MAX_BIND_PARAMS_BYTES),
            &mut buf,
        )
        .expect("127 nested containers must succeed");
        assert!(matches!(limit_null, sqlx::encode::IsNull::No));
        assert_eq!(&buf[1..], serde_json::to_vec(&at_limit).unwrap().as_slice());
        let decoded: Value =
            serde_json::from_slice(&buf[1..]).expect("127 containers round-trip in serde_json");
        assert_eq!(decoded, at_limit);
    }

    for over_limit in [
        nested_array(MAX_JSONB_CONTAINER_DEPTH + 1),
        nested_object(MAX_JSONB_CONTAINER_DEPTH + 1),
    ] {
        let (_, result, ()) = PgDecisionQuery::new("SELECT $1")
            .bind(over_limit)
            .into_parts();
        let sqlx::Error::Encode(err) = result.expect_err("128 nested containers must fail") else {
            panic!("expected Encode failure");
        };
        assert_eq!(
            err.to_string(),
            "decision jsonb parameter exceeds maximum nesting depth of 127"
        );
    }
}

#[test]
fn decision_bind_remains_dyn_compatible_and_disposes_wide_owned_json_in_place() {
    fn accepts_dyn(items: &[&dyn PgDecisionBind], boxed: Box<dyn PgDecisionBind>) -> usize {
        let _ = boxed;
        items.len()
    }

    let doc = json!({"ready": true});
    let count = accepts_dyn(&[&42_i64, &doc, &"text"], Box::new(doc.clone()));
    assert_eq!(count, 3);

    let wide_array = Value::Array((0..32_768).map(Value::from).collect());
    let wide_object = Value::Object(
        (0..8_192)
            .map(|i| (format!("k{i}"), Value::from(i)))
            .collect(),
    );
    let (_, failed, ()) = PgDecisionQuery::new("SELECT $1, $2, $3")
        .bind(nested_array(MAX_JSONB_CONTAINER_DEPTH + 1))
        .bind(wide_array)
        .bind(wide_object)
        .into_parts();
    assert!(failed.is_err());
}

#[test]
fn jsonb_bind_frame_limit_accounts_for_prior_arguments_and_frame_overhead() {
    assert_eq!(PQ_LARGE_MESSAGE_LIMIT, 0x3fff_fffe);
    assert_eq!(BIND_FRAME_OVERHEAD, 33);
    assert_eq!(
        MAX_BIND_PARAMS_BYTES,
        PQ_LARGE_MESSAGE_LIMIT - BIND_FRAME_OVERHEAD
    );
    assert!(MAX_BIND_PARAMS_BYTES < usize::try_from(i32::MAX).unwrap());

    // 96 KiB of prior encoded arguments + 4-byte length prefix under a 128 KiB
    // Bind frame budget: a 40 KiB JSON value fits alone yet fails once prior bytes count.
    let budget = 128 * 1024;
    let mut ok_buf = PgArgumentBuffer::default();
    ok_buf.resize(96 * 1024 + 4, 0);
    let fits = JsonbValue {
        value: &json!({"payload": "a".repeat(16 * 1024)}),
        max_buf_len: budget,
    };
    assert!(matches!(
        Encode::<Postgres>::encode_by_ref(&fits, &mut ok_buf).expect("fits remaining"),
        sqlx::encode::IsNull::No
    ));

    let mut full_buf = PgArgumentBuffer::default();
    full_buf.resize(96 * 1024 + 4, 0);
    let exceeds = JsonbValue {
        value: &json!({"payload": "b".repeat(40 * 1024)}),
        max_buf_len: budget,
    };
    let prior_err = Encode::<Postgres>::encode_by_ref(&exceeds, &mut full_buf)
        .err()
        .expect("prior arguments reduce remaining Bind frame budget");
    assert_eq!(prior_err.to_string(), BIND_FRAME_LIMIT_ERR);
    assert!(full_buf.len() <= budget);

    let doc = json!({"payload": "x".repeat(32 * 1024)});
    let refs: Vec<&Value> = vec![&doc; 10_000];
    let mut wire = PgArgumentBuffer::default();
    let arr = JsonbArray {
        slice: JsonbSlice::Borrowed(&refs),
        max_buf_len: budget,
    };
    let err = Encode::<Postgres>::encode_by_ref(&arr, &mut wire)
        .err()
        .expect("repeated large document stops at Bind frame budget");
    assert_eq!(err.to_string(), BIND_FRAME_LIMIT_ERR);
    assert!(wire.len() <= budget);
}

#[test]
fn jsonb_array_reuses_traversal_stack_without_scalar_allocations() {
    let scalars: Vec<Value> = (0..4_096)
        .map(|i| match i % 6 {
            0 => Value::Null,
            1 => Value::Bool(true),
            2 => Value::from(i),
            3 => Value::String("ok".into()),
            4 => json!([]),
            _ => json!({}),
        })
        .collect();
    let run_with_stack = |slice: JsonbSlice<'_>| -> (usize, usize) {
        let mut buf = PgArgumentBuffer::default();
        let mut stack: Vec<Step<'_>> = Vec::new();
        let arr = JsonbArray {
            slice,
            max_buf_len: MAX_BIND_PARAMS_BYTES,
        };
        let null_flag = encode_jsonb_array_with_stack(&arr, &mut buf, &mut stack).expect("encodes");
        assert!(matches!(null_flag, sqlx::encode::IsNull::No));
        (stack.len(), stack.capacity())
    };
    assert_eq!(run_with_stack(JsonbSlice::Owned(&scalars)), (0, 0));

    let nested: Vec<Value> = (0..4_096)
        .map(|i| json!({"i": [i, {"ok": true}]}))
        .collect();
    let (_, one_cap) = run_with_stack(JsonbSlice::Owned(&nested[..1]));
    let (many_len, many_cap) = run_with_stack(JsonbSlice::Owned(&nested));
    assert_eq!(many_len, 0);
    assert_eq!(many_cap, one_cap);
}

#[test]
fn over_deep_owned_and_borrowed_jsonb_values_fail_without_stack_overflow() {
    const DEEP: usize = 25_000;
    const EXPECTED: &str = "decision jsonb parameter exceeds maximum nesting depth of 127";

    let make_large_blocks = || -> Vec<[u8; 512 * 1024]> {
        let mut blocks = Vec::with_capacity(2);
        blocks.resize_with(2, || [7_u8; 512 * 1024]);
        blocks
    };
    let blocks_ok = make_large_blocks();
    let blocks_discarded = make_large_blocks();

    std::thread::Builder::new()
        .name("jsonb-small-stack".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            let (_, ok_blocks, ()) = PgDecisionQuery::new("SELECT $1")
                .bind(blocks_ok)
                .into_parts();
            assert_eq!(
                ok_blocks.expect("large [u8; N] vec binds in place").len(),
                1
            );

            let assert_depth_err = |query: PgDecisionQuery| {
                let (_, result, ()) = query.into_parts();
                let sqlx::Error::Encode(err) = result.expect_err("over-deep jsonb must fail")
                else {
                    panic!("expected Encode error");
                };
                assert_eq!(err.to_string(), EXPECTED);
            };

            assert_depth_err(
                PgDecisionQuery::new("SELECT $1, $2")
                    .bind(nested_array(MAX_JSONB_CONTAINER_DEPTH + 1))
                    .bind(blocks_discarded),
            );
            assert_depth_err(PgDecisionQuery::new("SELECT $1").bind(nested_array(DEEP)));
            assert_depth_err(PgDecisionQuery::new("SELECT $1").bind(Some(nested_object(DEEP))));
            assert_depth_err(PgDecisionQuery::new("SELECT $1").bind(vec![nested_array(DEEP)]));
            assert_depth_err(
                PgDecisionQuery::new("SELECT $1").bind([Some(nested_object(DEEP)), None]),
            );
            assert_depth_err(
                PgDecisionQuery::new("SELECT $1").bind(Some(vec![Some(nested_array(DEEP))])),
            );
            assert_depth_err(
                PgDecisionQuery::new("SELECT $1, $2")
                    .bind(nested_array(MAX_JSONB_CONTAINER_DEPTH + 1))
                    .bind(nested_object(DEEP)),
            );

            let borrowed = nested_array(DEEP);
            assert_depth_err(PgDecisionQuery::new("SELECT $1").bind(&borrowed));
            drop_value_iteratively(borrowed);
        })
        .expect("spawn small-stack thread")
        .join()
        .expect("small-stack jsonb bind must not overflow");
}
