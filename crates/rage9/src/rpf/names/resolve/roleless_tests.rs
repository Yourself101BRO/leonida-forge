//! What a name that states no use does at lookup time.
//!
//! A table exported with external names holds records whose role the evidence
//! never established. The reader treats them as the last resort: they resolve a
//! row only when nothing established resolves it, they never stand in front of
//! a mapping proved for the owner or for the whole table, and a conflict in the
//! requested owner is not rescued by one.

use super::*;
use crate::rpf::metadata::{Location, RecordLayout};
use crate::rpf::names::{
    Class, IndexedTable, MountPrefix, NameContext, StringTable, TableEntry, Types, hash64,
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

fn table(records: &[(&str, Use, Option<NameContext>)]) -> StringTable {
    let mut table = StringTable::default();
    for (text, uses, context) in records {
        table.add(TableEntry {
            name: (*text).to_string().into(),
            uses: *uses,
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
fn a_roleless_global_name_resolves_a_row_that_has_no_owner() {
    let table = table(&[("vehicles.ytd", Use::UNKNOWN, None)]);
    let resolved = resolve(&table, None);
    assert_eq!(resolved.rows[0].display().as_deref(), Some("vehicles.ytd"));
}

#[test]
fn a_roleless_global_name_resolves_a_row_a_known_owner_named_nothing_else() {
    let owner = NameContext::structure(0x1234_5678);
    let table = table(&[("vehicles.ytd", Use::UNKNOWN, None)]);
    let resolved = resolve(&table, Some(owner));
    assert_eq!(resolved.rows[0].display().as_deref(), Some("vehicles.ytd"));
}

#[test]
fn a_roleless_global_name_never_stands_in_front_of_a_mapping_proved_globally() {
    let table = table(&[
        ("vehicles.ytd", Use::FILENAME, None),
        ("external.ytd", Use::UNKNOWN, None),
    ]);
    let resolved = resolve(&table, None);
    assert_eq!(resolved.rows[0].display().as_deref(), Some("vehicles.ytd"));
    assert_eq!(resolved.rows[0].resolution.names().len(), 1);
}

#[test]
fn a_roleless_global_name_never_stands_in_front_of_a_mapping_proved_for_the_owner() {
    let owner = NameContext::structure(0x1234_5678);
    let table = table(&[
        ("Rotation", Use::FILENAME, Some(owner)),
        ("external", Use::UNKNOWN, None),
    ]);
    let resolved = resolve(&table, Some(owner));
    assert_eq!(resolved.rows[0].display().as_deref(), Some("Rotation"));
    assert_eq!(resolved.rows[0].resolution.names().len(), 1);
}

#[test]
fn a_roleless_mapping_of_the_requested_owner_beats_a_roleless_global_one() {
    let owner = NameContext::structure(0x1234_5678);
    let table = table(&[
        ("Rotation", Use::UNKNOWN, Some(owner)),
        ("external", Use::UNKNOWN, None),
    ]);
    let resolved = resolve(&table, Some(owner));
    assert_eq!(resolved.rows[0].display().as_deref(), Some("Rotation"));
}

#[test]
fn a_conflict_in_the_requested_owner_is_not_rescued_by_a_roleless_global_name() {
    let owner = NameContext::structure(0x1234_5678);
    let table = table(&[
        ("Position", Use::FILENAME, Some(owner)),
        ("Rotation", Use::FILENAME, Some(owner)),
        ("external", Use::UNKNOWN, None),
    ]);
    let resolved = resolve(&table, Some(owner));
    assert!(resolved.rows[0].resolution.is_ambiguous(), "{resolved:?}");
    assert!(
        !resolved.rows[0]
            .resolution
            .names()
            .iter()
            .any(|name| name.text == "external"),
        "the role-less name is not one of the conflicting candidates"
    );
}

#[test]
fn a_roleless_mapping_of_another_owner_does_not_resolve_this_one() {
    let requested = NameContext::structure(0x1234_5678);
    let other = NameContext::structure(0x8765_4321);
    let table = table(&[("Rotation", Use::UNKNOWN, Some(other))]);
    let resolved = resolve(&table, Some(requested));
    assert!(resolved.rows[0].resolution.is_unresolved());
}

#[test]
fn a_roleless_global_name_alone_does_not_report_an_ambiguous_row() {
    let table = table(&[("vehicles.ytd", Use::UNKNOWN, None)]);
    let resolved = resolve(&table, None);
    assert!(resolved.rows[0].resolution.is_resolved());
    assert_eq!(resolved.rows[0].resolution.names().len(), 1);
}

#[test]
fn a_roleless_name_reaches_the_resolver_from_a_version_eight_table() {
    let text = "# leonida-forge-lut: 8\n# namespace: hash64\n\n\
                0x0000000000000001\tvehicles.ytd\tunknown\n";
    let lut = crate::rpf::names::lut::Lut::parse(text.as_bytes()).expect("the table parses");
    assert_eq!(lut.namespace(), Class::Hash64);
    assert_eq!(
        lut.entries().len() + lut.strings().len(),
        1,
        "the role-less record is kept"
    );
    let uses: Vec<Use> = lut
        .entries()
        .iter()
        .map(|entry| entry.uses)
        .chain(lut.strings().iter().map(|string| string.uses))
        .collect();
    assert!(uses[0].is_unknown(), "with no established use: {uses:?}");
    let mut table = StringTable::default();
    table.merge_lut(&lut);
    let indexed = IndexedTable::new(table);
    let types = Types::default();
    let entries = [entry(0, 1)];
    let resolved = Resolver::indexed(&indexed, &types, MountPrefix::EMPTY).resolve(&entries);
    assert_eq!(resolved.rows[0].display().as_deref(), Some("vehicles.ytd"));
}
