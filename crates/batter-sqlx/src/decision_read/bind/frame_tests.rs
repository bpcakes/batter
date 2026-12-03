use super::{
    EncodedArguments, PgDecisionBind,
    frame::{BIND_FRAME_LIMIT_ERR, WireBudget, ensure_fits},
    jsonb::MAX_JSONB_CONTAINER_DEPTH,
    private::Sealed,
};
use crate::PgDecisionQuery;
use serde_json::{Value, json};
use sqlx::{
    Arguments, Encode, Postgres, Type,
    encode::IsNull,
    error::BoxDynError,
    postgres::{PgArgumentBuffer, PgTypeInfo},
};
use std::{
    cell::Cell,
    sync::atomic::{AtomicBool, Ordering},
};
use uuid::Uuid;

struct PanicIfEncoded<'a>(&'a AtomicBool, usize);

impl Type<Postgres> for PanicIfEncoded<'_> {
    fn type_info() -> PgTypeInfo {
        <i64 as Type<Postgres>>::type_info()
    }
}

impl WireBudget for PanicIfEncoded<'_> {
    fn check_remaining(&self, remaining: usize) -> Result<(), BoxDynError> {
        ensure_fits(self.1, remaining)
    }
}

impl Encode<'_, Postgres> for PanicIfEncoded<'_> {
    fn encode_by_ref(&self, _buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        self.0.store(true, Ordering::SeqCst);
        panic!("SQLx Encode must not run when prefix or preflight rejects")
    }
}

/// Probes `PgArgumentBuffer`'s `(len, capacity, ptr)` by binding a `NULL`
/// parameter (4-byte `-1` length prefix) and optionally trimming capacity to
/// `len + spare` so any subsequent buffer growth forces a reallocation.
struct CapProbe<'a> {
    reserve_spare: Option<usize>,
    observed: &'a Cell<(usize, usize, usize)>,
}

impl Type<Postgres> for CapProbe<'_> {
    fn type_info() -> PgTypeInfo {
        <i64 as Type<Postgres>>::type_info()
    }
}

impl WireBudget for CapProbe<'_> {
    fn check_remaining(&self, _remaining: usize) -> Result<(), BoxDynError> {
        Ok(())
    }
}

impl Encode<'_, Postgres> for CapProbe<'_> {
    fn encode_by_ref(&self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        if let Some(spare) = self.reserve_spare {
            buf.shrink_to_fit();
            buf.reserve_exact(spare);
        }
        self.observed
            .set((buf.len(), buf.capacity(), buf.as_ptr() as usize));
        Ok(IsNull::Yes)
    }
}

fn nested_array(depth: usize) -> Value {
    let mut current = Value::from(1);
    for _ in 0..depth {
        current = Value::Array(vec![current]);
    }
    current
}

fn assert_exact_query_boundary<T: PgDecisionBind + Clone>(value: T, expected_payload: usize) {
    let prior_payload = 96 * 1024;
    let prior_wire = 4 + prior_payload;
    let exact_budget = prior_wire + 4 + expected_payload;

    let (_, ok_args, ()) = PgDecisionQuery::new("SELECT $1, $2")
        .with_bind_budget(exact_budget)
        .bind(vec![0xaa_u8; prior_payload])
        .bind(value.clone())
        .into_parts();
    assert_eq!(
        ok_args.expect("exact remaining budget must succeed").len(),
        2
    );

    let (_, fail_args, ()) = PgDecisionQuery::new("SELECT $1, $2")
        .with_bind_budget(exact_budget - 1)
        .bind(vec![0xaa_u8; prior_payload])
        .bind(value)
        .into_parts();
    let sqlx::Error::Encode(err) = fail_args.expect_err("one byte short must fail") else {
        panic!("expected Encode error");
    };
    assert_eq!(err.to_string(), BIND_FRAME_LIMIT_ERR);
}

#[test]
fn query_bind_checks_prefix_and_exact_preflight_before_sqlx_allocates() {
    assert_exact_query_boundary(true, 1);
    assert_exact_query_boundary(7_i16, 2);
    assert_exact_query_boundary(8_i32, 4);
    assert_exact_query_boundary(9_i64, 8);
    assert_exact_query_boundary(1.5_f32, 4);
    assert_exact_query_boundary(2.5_f64, 8);
    assert_exact_query_boundary(Uuid::nil(), 16);
    assert_exact_query_boundary("hello", 5);
    assert_exact_query_boundary(&b"bytes"[..], 5);
    assert_exact_query_boundary(None::<i64>, 0);
    assert_exact_query_boundary(&[][..] as &[&str], 20);
    assert_exact_query_boundary(&[Some("abc"), None, Some("")][..], 20 + 12 + 3);
    assert_exact_query_boundary(&[Some(&b"xy"[..]), None][..], 20 + 8 + 2);
    assert_exact_query_boundary(&[[1_u8, 2, 3]][..], 20 + 4 + 3);
    assert_exact_query_boundary(json!({"a": "b\nc"}), 1 + r#"{"a":"b\nc"}"#.len());
    assert_exact_query_boundary(
        vec![Some(json!({"k": 1})), None, Some(Value::Null)],
        20 + 4 + (1 + 7) + 4 + 4 + (1 + 4),
    );
    let scalar_json = json!("hi");
    assert_exact_query_boundary(&[&scalar_json][..], 20 + 4 + (1 + 4));

    // When only 2 bytes remain in the frame, even SQL NULL (4-byte prefix)
    // must fail before PgArguments::add runs.
    let budget = 128 * 1024;
    let called = AtomicBool::new(false);
    let mut args = EncodedArguments::new();
    args.set_max_bytes(budget);
    args.add_oid_bound(vec![0xaa_u8; budget - 6])
        .expect("fills buffer to budget - 2");
    assert_eq!(args.encoded_bytes(), budget - 2);
    let prefix_err = args
        .add_oid_bound(None::<PanicIfEncoded<'_>>)
        .expect_err("4-byte NULL prefix must reject before PgArguments::add");
    assert_eq!(prefix_err.to_string(), BIND_FRAME_LIMIT_ERR);
    assert!(!called.load(Ordering::SeqCst));
    assert_eq!(args.encoded_bytes(), budget - 2);

    // Repeated borrowed text[], bytea[], and jsonb[] after a prior 96 KiB
    // parameter must all reject through PgDecisionQuery::bind under a
    // 128 KiB budget without expanding into a 320 MiB buffer.
    let text_chunk = "t".repeat(32 * 1024);
    let text_refs: Vec<&str> = vec![text_chunk.as_str(); 10_000];
    let byte_chunk = vec![0xab_u8; 32 * 1024];
    let byte_refs: Vec<&[u8]> = vec![byte_chunk.as_slice(); 10_000];
    let json_doc = json!({"payload": "j".repeat(32 * 1024)});
    let json_refs: Vec<&Value> = vec![&json_doc; 10_000];
    let prior = vec![0xaa_u8; 96 * 1024];

    for failed in [
        PgDecisionQuery::new("SELECT $1, $2")
            .with_bind_budget(budget)
            .bind(prior.as_slice())
            .bind(text_refs.as_slice()),
        PgDecisionQuery::new("SELECT $1, $2")
            .with_bind_budget(budget)
            .bind(prior.as_slice())
            .bind(&text_refs[..2]),
        PgDecisionQuery::new("SELECT $1, $2")
            .with_bind_budget(budget)
            .bind(prior.as_slice())
            .bind(byte_refs.as_slice()),
        PgDecisionQuery::new("SELECT $1, $2")
            .with_bind_budget(budget)
            .bind(prior.as_slice())
            .bind(json_refs.as_slice()),
        PgDecisionQuery::new("SELECT $1, $2")
            .with_bind_budget(budget)
            .bind(prior.as_slice())
            .bind(&json_refs[..2]),
        PgDecisionQuery::new("SELECT $1, $2")
            .with_bind_budget(budget)
            .bind(vec![0xaa_u8; budget - 6])
            .bind(None::<i64>),
    ] {
        let (_, result, ()) = failed.into_parts();
        let sqlx::Error::Encode(err) = result.expect_err("must reject over Bind budget") else {
            panic!("expected Encode error");
        };
        assert_eq!(err.to_string(), BIND_FRAME_LIMIT_ERR);
    }
}

#[test]
fn rejected_jsonb_and_native_binds_never_grow_the_argument_buffer() {
    let mut args = EncodedArguments::new();
    let before = Cell::new((0_usize, 0_usize, 0_usize));
    let after = Cell::new((0_usize, 0_usize, 0_usize));

    vec![0xaa_u8; 64 * 1024]
        .encode_oid_bound(&mut args)
        .expect("prior bytea");
    args.add_oid_bound(CapProbe {
        reserve_spare: Some(4),
        observed: &before,
    })
    .expect("pin buffer capacity to len + 4");

    let (len_before, cap_before, ptr_before) = before.get();
    assert_eq!(args.encoded_bytes(), len_before);
    assert_eq!(cap_before, len_before + 4);

    // Leave 60 remaining payload bytes: more than the 2-byte scalar jsonb
    // minimum and 28-byte 2-element jsonb[] header, so any post-allocation
    // rejection would append [0; 4] + payload (> 4 spare bytes) and reallocate.
    args.set_max_bytes(len_before + 4 + 60);

    let one_byte_over_scalar = json!({"k": "a".repeat(52)}); // 1 + 60 = 61 bytes > 60
    let large_scalar = json!({"payload": "x".repeat(4096)});
    let elem = json!({"p": "y".repeat(20)});
    let two_elem_over: Vec<&Value> = vec![&elem, &elem]; // 20 + 8 + 2*(1+28) = 86 > 60
    let repeated_over: Vec<&Value> = vec![&large_scalar; 10_000];
    let wide_text = "z".repeat(61);
    let text_arr = ["a".repeat(20), "b".repeat(20)];

    for err in [
        one_byte_over_scalar
            .encode_oid_bound(&mut args)
            .expect_err("1-byte-over scalar jsonb must reject before growing"),
        large_scalar
            .encode_oid_bound(&mut args)
            .expect_err("large scalar jsonb must reject before growing"),
        two_elem_over
            .encode_oid_bound(&mut args)
            .expect_err("2-element jsonb[] must reject before growing"),
        repeated_over
            .encode_oid_bound(&mut args)
            .expect_err("repeated jsonb[] must reject before growing"),
        wide_text
            .encode_oid_bound(&mut args)
            .expect_err("oversized text must reject before growing"),
        text_arr
            .encode_oid_bound(&mut args)
            .expect_err("oversized text[] must reject before growing"),
    ] {
        assert_eq!(err.to_string(), BIND_FRAME_LIMIT_ERR);
        assert_eq!(args.encoded_bytes(), len_before);
    }

    // Also verify depth rejection happens before PgArguments::add even when
    // plenty of byte budget remains.
    args.set_max_bytes(len_before + 4 + 4096);
    let deep = nested_array(MAX_JSONB_CONTAINER_DEPTH + 1);
    let deep_arr = [None, Some(&deep)];
    for err in [
        deep.encode_oid_bound(&mut args)
            .expect_err("over-deep scalar jsonb must reject before growing"),
        deep_arr
            .encode_oid_bound(&mut args)
            .expect_err("over-deep jsonb[] must reject before growing"),
    ] {
        assert_eq!(
            err.to_string(),
            "decision jsonb parameter exceeds maximum nesting depth of 127"
        );
        assert_eq!(args.encoded_bytes(), len_before);
    }

    // Bind a final 4-byte NULL probe: if none of the rejections above grew the
    // buffer, this fits inside the 4 reserved spare bytes with identical
    // capacity and backing pointer.
    args.add_oid_bound(CapProbe {
        reserve_spare: None,
        observed: &after,
    })
    .expect("final probe fits in reserved 4 bytes");
    let (len_after, cap_after, ptr_after) = after.get();
    assert_eq!(len_after, len_before + 4);
    assert_eq!(cap_after, cap_before);
    assert_eq!(ptr_after, ptr_before);
}

#[test]
fn large_fixed_arrays_bind_without_extra_stack_slots_on_two_mib_debug_stack() {
    #[inline(never)]
    fn bind_u8_array() {
        let (_, ok, ()) = PgDecisionQuery::new("SELECT $1")
            .bind([0x5a_u8; 192 * 1024])
            .into_parts();
        assert_eq!(ok.expect("192 KiB [u8; N] binds").len(), 1);
    }

    #[inline(never)]
    fn bind_opt_u8_array() {
        let (_, ok, ()) = PgDecisionQuery::new("SELECT $1")
            .bind(Some([0x5a_u8; 192 * 1024]))
            .into_parts();
        assert_eq!(ok.expect("Some(192 KiB [u8; N]) binds").len(), 1);
    }

    #[inline(never)]
    fn bind_i32_array() {
        let (_, ok, ()) = PgDecisionQuery::new("SELECT $1")
            .bind([7_i32; 65_536])
            .into_parts();
        assert_eq!(ok.expect("256 KiB [i32; 65536] binds").len(), 1);
    }

    #[inline(never)]
    fn bind_opt_i32_array() {
        let (_, ok, ()) = PgDecisionQuery::new("SELECT $1")
            .bind(Some([7_i32; 65_536]))
            .into_parts();
        assert_eq!(ok.expect("Some(256 KiB [i32; 65536]) binds").len(), 1);
    }

    #[inline(never)]
    fn bind_half_mib_i32_array() {
        let (_, ok, ()) = PgDecisionQuery::new("SELECT $1")
            .bind([9_i32; 131_072])
            .into_parts();
        assert_eq!(ok.expect("512 KiB [i32; 131072] binds").len(), 1);
    }

    #[inline(never)]
    fn bind_i32_array_in_failed_state() {
        let (_, failed_after, ()) = PgDecisionQuery::new("SELECT $1, $2")
            .with_bind_budget(8)
            .bind("overflows-8-byte-budget")
            .bind([7_i32; 65_536])
            .into_parts();
        assert!(failed_after.is_err());
    }

    std::thread::Builder::new()
        .name("fixed-array-2mib-stack".into())
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            bind_u8_array();
            bind_opt_u8_array();
            bind_i32_array();
            bind_opt_i32_array();
            bind_half_mib_i32_array();
            bind_i32_array_in_failed_state();
        })
        .expect("spawn 2 MiB stack thread")
        .join()
        .expect("large fixed arrays must not overflow a 2 MiB debug stack");
}
