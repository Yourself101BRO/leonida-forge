use super::*;
use crate::rpf::metadata::{Location, RecordLayout};
use crate::rpf::names::{
    IndexedTable, MountPrefix, NameContext, StringTable, TableEntry, Types, hash64,
};

fn entry(row: u32, hash: u64) -> Entry {
    Entry {
        row,
        location: Ok(Some(Location {
            layout: RecordLayout::F,
            payload_offset: 0,
            stored_len: 0,
            logical_len: 0,
            type_id: 0,
            mode: 0,
        })),
        name_hash: Ok(Some(hash)),
        name_key: Ok(None),
        chunks: Ok(None),
        payload_transform: Ok(false),
        payload_cipher: Ok(None),
        payload_range: Ok(None),
        read_source: Ok(None),
        payload_end: None,
    }
}

fn table(records: &[(&str, Option<NameContext>)]) -> StringTable {
    let mut table = StringTable::default();
    for (text, context) in records {
        table.add(TableEntry {
            name: (*text).to_string().into(),
            uses: Use::FILENAME,
            declared: Some(Key::Hash64(hash64(b"owner"))),
            context: *context,
        });
    }
    table
}

fn resolve(table: &StringTable, context: Option<NameContext>) -> ResolutionSet {
    let entries = [entry(0, hash64(b"owner"))];
    Resolver::new(table, &Types::default(), MountPrefix::EMPTY).resolve_contextual(&[
        ContextualEntry {
            entry: &entries[0],
            context,
        },
    ])
}

#[test]
fn an_exact_context_wins_over_a_global_mapping() {
    let owner = NameContext::structure(0x1234_5678);
    let table = table(&[("Position", None), ("Rotation", Some(owner))]);
    let exact = resolve(&table, Some(owner));
    assert_eq!(exact.rows[0].display().as_deref(), Some("Rotation"));
    let global = resolve(&table, None);
    assert_eq!(global.rows[0].display().as_deref(), Some("Position"));
}

#[test]
fn a_context_free_lookup_does_not_pick_a_scoped_mapping() {
    let owner = NameContext::structure(0x1234_5678);
    let table = table(&[("Rotation", Some(owner))]);
    let global = resolve(&table, None);
    assert!(global.rows[0].resolution.is_unresolved());
}

#[test]
fn a_known_context_conflict_is_not_overridden_by_global() {
    let owner = NameContext::structure(0x1234_5678);
    let table = table(&[
        ("Position", Some(owner)),
        ("Rotation", Some(owner)),
        ("Global", None),
    ]);
    let exact = resolve(&table, Some(owner));
    assert!(exact.rows[0].resolution.is_ambiguous(), "{exact:?}");
    assert_eq!(
        exact.rows[0].resolution.names().len(),
        2,
        "the exact candidates stay visible"
    );
}

#[test]
fn a_global_mapping_is_used_when_the_context_has_none() {
    let owner = NameContext::structure(0x1234_5678);
    let table = table(&[("Global", None)]);
    let exact = resolve(&table, Some(owner));
    assert_eq!(exact.rows[0].display().as_deref(), Some("Global"));
}

#[test]
fn another_context_does_not_leak_into_the_requested_one() {
    let requested = NameContext::structure(0x1234_5678);
    let other = NameContext::structure(0x8765_4321);
    let table = table(&[("Rotation", Some(other))]);
    let exact = resolve(&table, Some(requested));
    assert!(exact.rows[0].resolution.is_unresolved());
}

#[test]
fn a_scoped_local_record_does_not_hide_the_global_builtin_record() {
    let owner = NameContext::structure(0x1234_5678);
    let local = table(&[("Position", Some(owner))]);
    let builtin = IndexedTable::new(table(&[("Position", None)]));
    let entries = [entry(0, hash64(b"owner"))];
    let types = Types::default();
    let resolver = Resolver::layered(&local, &builtin, &types, MountPrefix::EMPTY);
    let contextual = resolver.resolve_contextual(&[ContextualEntry {
        entry: &entries[0],
        context: Some(owner),
    }]);
    assert_eq!(contextual.rows[0].display().as_deref(), Some("Position"));
    let global = resolver.resolve_contextual(&[ContextualEntry {
        entry: &entries[0],
        context: None,
    }]);
    assert_eq!(global.rows[0].display().as_deref(), Some("Position"));
}
