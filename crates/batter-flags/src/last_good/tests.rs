#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]

use std::sync::Arc;

use batter_flags_core::{
    CatalogBuilder, SafeState, SettingsPrefix, StaleRule,
    low_level::{
        Base, BaseBuilder, HoldCause, Provenance, Publisher, Record, Restored, Snapshot,
        SnapshotRejection,
    },
};
use sha2::{Digest, Sha256};

use super::{
    FileProblem,
    format::{EntryValue, FileEntry, FileSnapshot, LIMIT, decode, encode},
    read_file, scope_label,
};

fn load(base: &Base, bytes: &[u8]) -> Result<Arc<Snapshot>, FileProblem> {
    let file = read_file(base, bytes)?;
    let (publisher, restored) =
        Publisher::restore(&base.validation_scope(), 0_u64, file.version, file.rows);
    match (restored, publisher.record()) {
        (Restored::Published, Record::Published(published)) => Ok(Arc::clone(published.snapshot())),
        (Restored::Rejected(rejection), Record::Unpublished(_)) => {
            Err(FileProblem::Rejected(rejection))
        }
        (restored, record) => panic!("{restored:?} left {record:?}"),
    }
}

fn base() -> Base {
    let (mut catalog, serving, _) =
        CatalogBuilder::new(SettingsPrefix::new("FLAG_").unwrap(), "serving", "hosted").unwrap();
    catalog
        .kill_switch("halt", SafeState::Released, StaleRule::HoldLastKnown)
        .declare()
        .unwrap();
    BaseBuilder::new(catalog.build(), serving).unwrap().finish()
}

fn halt(base: &Base, state: &str) -> FileEntry {
    FileEntry {
        key: "halt".into(),
        kind: "switch".into(),
        value_type: "switch".into(),
        fingerprint: *base
            .catalog()
            .declaration("halt")
            .unwrap()
            .fingerprint()
            .as_bytes(),
        updated_version: 7,
        value: crate::last_good::format::EntryValue::State(format!(
            "{{\"encoding\":1,\"switch\":\"{state}\"}}"
        )),
    }
}

fn file(base: &Base, entries: Vec<FileEntry>) -> FileSnapshot {
    FileSnapshot {
        scope: scope_label(base),
        catalog_digest: *base.catalog().digest().as_bytes(),
        manifest_digest: *base.catalog().manifest_digest().as_bytes(),
        version: 9,
        entries,
    }
}

fn by_hand(file: &FileSnapshot) -> Vec<u8> {
    let mut out = b"BFSN\x01".to_vec();
    out.extend_from_slice(&(file.scope.len() as u16).to_be_bytes());
    out.extend_from_slice(file.scope.as_bytes());
    out.extend_from_slice(&file.catalog_digest);
    out.extend_from_slice(&file.manifest_digest);
    out.extend_from_slice(&file.version.to_be_bytes());
    out.extend_from_slice(&(file.entries.len() as u32).to_be_bytes());
    for entry in &file.entries {
        for text in [&entry.key, &entry.kind, &entry.value_type] {
            out.push(text.len() as u8);
            out.extend_from_slice(text.as_bytes());
        }
        out.extend_from_slice(&entry.fingerprint);
        out.extend_from_slice(&entry.updated_version.to_be_bytes());
        let state = match &entry.value {
            EntryValue::State(state) => state.as_str(),
            EntryValue::Absent => "",
        };
        out.extend_from_slice(&(state.len() as u16).to_be_bytes());
        out.extend_from_slice(state.as_bytes());
    }
    let trailer = Sha256::digest(&out);
    out.extend_from_slice(&trailer);
    out
}

#[test]
fn the_encoder_and_parser_match_the_documented_layout() {
    let base = base();
    let mut without = halt(&base, "engaged");
    without.key = "other".into();
    without.value = EntryValue::Absent;
    let file = file(&base, vec![halt(&base, "engaged"), without]);
    let bytes = by_hand(&file);
    assert_eq!(encode(&file).unwrap(), bytes);
    assert_eq!(decode(&bytes).unwrap(), file);
    assert_eq!(&bytes[..7], b"BFSN\x01\x00\x0d");
    assert_eq!(&bytes[7..20], b"FLAG_:serving");
}

#[test]
fn every_published_file_version_fits_a_presence_report() {
    let base = base();
    let mut saved = file(&base, vec![]);
    let last = i64::MAX as u64;
    saved.version = last;
    let accepted = load(&base, &by_hand(&saved)).unwrap();
    assert_eq!(accepted.version().get(), last);
    for version in [last + 1, u64::MAX] {
        saved.version = version;
        assert_eq!(
            load(&base, &by_hand(&saved)).unwrap_err(),
            FileProblem::Malformed
        );
    }
}

#[test]
fn damage_of_every_kind_is_refused_by_name() {
    let base = base();
    let bytes = encode(&file(&base, vec![halt(&base, "engaged")])).unwrap();
    let mut tampered = bytes.clone();
    tampered[30] ^= 1;
    assert_eq!(decode(&tampered), Err(FileProblem::Tampered));
    let mut trailer = bytes.clone();
    *trailer.last_mut().unwrap() ^= 1;
    assert_eq!(decode(&trailer), Err(FileProblem::Tampered));
    assert_eq!(
        decode(&bytes[..bytes.len() - 1]),
        Err(FileProblem::Truncated)
    );
    assert_eq!(decode(&bytes[..40]), Err(FileProblem::Truncated));
    let mut trailing = bytes.clone();
    trailing.push(0);
    assert_eq!(decode(&trailing), Err(FileProblem::TrailingBytes));
    let mut magic = bytes.clone();
    magic[0] = b'X';
    assert_eq!(decode(&magic), Err(FileProblem::Malformed));
    let mut version = bytes.clone();
    version[4] = 2;
    assert_eq!(decode(&version), Err(FileProblem::UnsupportedVersion));
    assert_eq!(decode(&vec![0; LIMIT + 1]), Err(FileProblem::TooLarge));
    assert_eq!(decode(&[]), Err(FileProblem::Truncated));
}

fn sized(scope_length: usize, count: usize) -> FileSnapshot {
    let entry = |index: usize| FileEntry {
        key: format!("k{index:06}"),
        kind: "switch".into(),
        value_type: "switch".into(),
        fingerprint: [0; 32],
        updated_version: 1,
        value: EntryValue::State("x".repeat(960)),
    };
    FileSnapshot {
        scope: "s".repeat(scope_length),
        catalog_digest: [0; 32],
        manifest_digest: [0; 32],
        version: 1,
        entries: (0..count).map(entry).collect(),
    }
}

#[test]
fn encoding_fills_the_limit_exactly_and_refuses_one_byte_more() {
    let full = encode(&sized(909, 1023)).unwrap();
    assert_eq!(full.len(), LIMIT);
    assert_eq!(decode(&full).unwrap(), sized(909, 1023));
    assert_eq!(encode(&sized(910, 1023)), Err(FileProblem::TooLarge));
    assert_eq!(encode(&sized(909, 1024)), Err(FileProblem::TooLarge));
    assert_eq!(encode(&sized(0, 1 << 16)), Err(FileProblem::TooLarge));
}

#[test]
fn a_usable_file_loads_as_persisted_and_is_matched_entry_by_entry() {
    let base = base();
    let mut other_catalog = file(&base, vec![halt(&base, "engaged")]);
    other_catalog.catalog_digest = [0; 32];
    other_catalog.manifest_digest = [1; 32];
    let snapshot = load(&base, &encode(&other_catalog).unwrap()).unwrap();
    assert_eq!(snapshot.provenance(), Provenance::LastGoodFile);
    assert_eq!(snapshot.version().get(), 9);
    assert_eq!(
        snapshot.held(batter_flags_core::Freshness::Fresh).count(),
        0
    );
    assert_eq!(snapshot.unknown() + snapshot.not_owned(), 0);
}

#[test]
fn an_environment_restriction_precedes_a_file_fingerprint_mismatch() {
    let (mut catalog, serving, hosted) =
        CatalogBuilder::new(SettingsPrefix::new("FLAG_").unwrap(), "serving", "hosted").unwrap();
    catalog
        .mode_flag("preview", batter_flags_core::Toggle::Off)
        .only_in(&hosted)
        .declare()
        .unwrap();
    let base = BaseBuilder::new(catalog.build(), serving).unwrap().finish();
    let declaration = base.catalog().declaration("preview").unwrap();
    let mut fingerprint = *declaration.fingerprint().as_bytes();
    fingerprint[0] ^= 1;
    let changed = FileEntry {
        key: "preview".into(),
        kind: "mode".into(),
        value_type: "toggle".into(),
        fingerprint,
        updated_version: 7,
        value: EntryValue::State(r#"{"encoding":1,"variant":"on"}"#.into()),
    };
    let snapshot = load(&base, &encode(&file(&base, vec![changed])).unwrap()).unwrap();
    assert_eq!(snapshot.provenance(), Provenance::LastGoodFile);
    assert_eq!(
        snapshot
            .held(batter_flags_core::Freshness::Fresh)
            .collect::<Vec<_>>(),
        [(declaration.key(), HoldCause::EnvironmentRestricted)]
    );
}

#[test]
fn a_foreign_scope_a_changed_declaration_and_a_corrupt_entry_list_publish_nothing_of_theirs() {
    let base = base();
    let mut foreign = file(&base, vec![halt(&base, "engaged")]);
    foreign.scope = "FLAG_:worker".into();
    assert_eq!(
        load(&base, &encode(&foreign).unwrap()).unwrap_err(),
        FileProblem::Foreign
    );

    let mut changed = halt(&base, "engaged");
    changed.fingerprint = [7; 32];
    let snapshot = load(&base, &encode(&file(&base, vec![changed])).unwrap()).unwrap();
    let held: Vec<_> = snapshot
        .held(batter_flags_core::Freshness::Fresh)
        .map(|(key, cause)| (key.as_str().to_owned(), cause))
        .collect();
    assert_eq!(held, [("halt".to_owned(), HoldCause::EntryTypeMismatch)]);

    let mut unknown = halt(&base, "engaged");
    unknown.key = "retired_switch".into();
    let snapshot = load(&base, &encode(&file(&base, vec![unknown])).unwrap()).unwrap();
    assert_eq!(snapshot.unknown(), 1);

    let twice = file(&base, vec![halt(&base, "engaged"), halt(&base, "released")]);
    assert_eq!(
        load(&base, &encode(&twice).unwrap()).unwrap_err(),
        FileProblem::Rejected(SnapshotRejection::DuplicateKey { row: 1 })
    );
}

#[test]
fn an_absent_entry_counts_against_a_repeated_key() {
    let base = base();
    let mut absent = halt(&base, "engaged");
    absent.value = EntryValue::Absent;
    for (entries, row) in [
        (vec![absent.clone(), halt(&base, "engaged")], 1),
        (vec![halt(&base, "engaged"), absent], 1),
    ] {
        assert_eq!(
            load(&base, &encode(&file(&base, entries)).unwrap()).unwrap_err(),
            FileProblem::Rejected(SnapshotRejection::DuplicateKey { row })
        );
    }
}

#[test]
fn an_entry_without_a_value_loads_as_absent() {
    let base = base();
    let mut absent = halt(&base, "engaged");
    absent.value = EntryValue::Absent;
    let snapshot = load(&base, &encode(&file(&base, vec![absent])).unwrap()).unwrap();
    assert_eq!(
        snapshot.held(batter_flags_core::Freshness::Fresh).count(),
        0
    );
    assert_eq!(snapshot.carried().count(), 0);
}

#[test]
fn file_formatting_never_shows_a_state() {
    let base = base();
    let mut entry = halt(&base, "engaged");
    entry.value = EntryValue::State("{\"encoding\":1,\"switch\":\"SECRET-MARKER\"}".into());
    let rendered = format!("{:?} {:#?}", file(&base, vec![entry.clone()]), entry);
    assert!(!rendered.contains("SECRET-MARKER"), "{rendered}");
    assert!(rendered.contains("halt"));
}

#[test]
fn only_owned_declared_rows_are_written_and_a_held_one_without_its_value() {
    use batter_flags_core::{
        CivilDate, Expiry, Toggle, Version,
        low_level::{Candidate, CandidateRow, Snapshot},
    };
    let (mut catalog, serving, _) =
        CatalogBuilder::new(SettingsPrefix::new("FLAG_").unwrap(), "serving", "hosted").unwrap();
    let worker = catalog.process_kind("worker").unwrap();
    let expiry = Expiry::on(CivilDate::new(2027, 3, 31).unwrap());
    let mine = catalog
        .release_flag("mine", Toggle::Off, expiry)
        .declare()
        .unwrap();
    let theirs = catalog
        .release_flag("theirs", Toggle::Off, expiry)
        .owned_only_by(&worker)
        .declare()
        .unwrap();
    let broken = catalog
        .release_flag("broken", Toggle::Off, expiry)
        .declare()
        .unwrap();
    let base = BaseBuilder::new(catalog.build(), serving).unwrap().finish();
    let scope = base.validation_scope();
    let at = Version::new(5);
    let rows = vec![
        CandidateRow::flag(&mine, Toggle::On, at),
        CandidateRow::flag(&theirs, Toggle::On, at),
        CandidateRow::new("broken", "release", "toggle", at, "{\"encoding\":9}"),
        CandidateRow::new(
            "unknown",
            "release",
            "toggle",
            at,
            "{\"encoding\":1,\"variant\":\"on\"}",
        ),
    ];
    let _ = broken;
    let snapshot = Snapshot::validate(Candidate::new(&scope, at).rows(rows.clone())).unwrap();
    let file = super::file_of(&base, &snapshot, &rows).unwrap();
    let written: Vec<_> = file
        .entries
        .iter()
        .map(|entry| {
            (
                entry.key.as_str(),
                matches!(entry.value, EntryValue::State(_)),
            )
        })
        .collect();
    assert_eq!(written, [("mine", true), ("broken", false)]);
}

#[test]
fn a_held_switch_is_written_with_its_carried_state_only_when_engaged() {
    use batter_flags_core::{
        SwitchState, Version,
        low_level::{Candidate, CandidateRow, Disposition},
    };
    let base = base();
    let scope = base.validation_scope();
    for (state, expected) in [
        (SwitchState::Released, EntryValue::Absent),
        (
            SwitchState::Engaged,
            EntryValue::State("{\"encoding\":1,\"switch\":\"engaged\"}".into()),
        ),
    ] {
        let mut publisher = Publisher::new(&scope, 0_u64);
        let first = Version::new(1);
        let published = CandidateRow::new(
            "halt",
            "switch",
            "switch",
            first,
            &format!("{{\"encoding\":1,\"switch\":\"{}\"}}", state.as_str()),
        );
        let candidate = Candidate::new(&scope, first).rows(vec![published]);
        assert_eq!(publisher.judge(candidate).publish(1), Disposition::Applied);
        let at = Version::new(2);
        let rows = vec![CandidateRow::new(
            "halt",
            "release",
            "toggle",
            at,
            "{\"encoding\":1,\"variant\":\"on\"}",
        )];
        let candidate = Candidate::new(&scope, at).rows(rows.clone());
        assert_eq!(publisher.judge(candidate).publish(2), Disposition::Applied);
        let Record::Published(published) = publisher.record() else {
            panic!("version 2 is published");
        };
        let snapshot = published.snapshot();
        let carried: Vec<_> = snapshot.carried().map(|kept| kept.state()).collect();
        assert_eq!(carried, [state], "the hold carries the published state");
        let file = super::file_of(&base, snapshot, &rows).unwrap();
        let [entry] = file.entries.as_slice() else {
            panic!("only halt is written");
        };
        assert_eq!(entry.key, "halt");
        assert!(entry.value == expected, "{state:?} is written wrongly");
    }
}
