//! Deterministic malformed-input sweep for parser tests.
//!
//! A sweep feeds a parser prefixes of a valid synthetic seed, single-byte
//! overwrites, boundary values written over 32- and 64-bit words at any
//! alignment, and seeded multi-byte corruption. The parser may accept or reject each one; a
//! panic fails the test. Panics are grouped by source location, and each group
//! names the first mutation that reached it.
//!
//! Only unwinding panics are caught: a stack overflow or an aborted allocation
//! still ends the test binary.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::panic::{self, AssertUnwindSafe, catch_unwind};
use std::sync::Once;

const BYTE_VALUES: [u8; 3] = [0x00, 0xFF, 0x80];
const SEEDED_ROUNDS: u32 = 512;
/// Leading offsets mutated one by one. Past them, at most [`SPARSE`] offsets
/// are mutated on an odd stride, which still reaches every word alignment; a
/// parse reads the whole seed, so an exhaustive sweep grows with its square.
const DENSE: usize = 1024;
const SPARSE: usize = 512;
/// Panic sites listed in a failure message.
const LISTED: usize = 8;

thread_local! {
    /// Set while a sweep runs its mutations on this thread.
    static ARMED: Cell<bool> = const { Cell::new(false) };
    /// The location and message of the last panic caught while armed.
    static CAUGHT: RefCell<Option<(String, String)>> = const { RefCell::new(None) };
}

/// Chains a hook that records a panic quietly while a sweep is armed on the
/// panicking thread, and defers to the previous hook otherwise.
fn install_hook() {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let previous = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            if !ARMED.get() {
                return previous(info);
            }
            let location = info.location().map_or_else(
                || "unknown location".to_owned(),
                |at| format!("{}:{}:{}", at.file(), at.line(), at.column()),
            );
            let message = info.payload_as_str().unwrap_or("non-string panic");
            CAUGHT.set(Some((location, message.to_owned())));
        }));
    });
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Mutation {
    Prefix(usize),
    Byte { at: usize, value: u8 },
    Word32 { at: usize, value: u32 },
    Word64 { at: usize, value: u64 },
    Seeded { round: u32 },
}

struct Site {
    message: String,
    first: Mutation,
    count: usize,
}

/// Runs `parse` over every mutation of `seed` that changes it, and fails the
/// test if any of them panics. `parse` returns whether the input reached the
/// end of the parser without an issue; it must for the unmutated seed, so a
/// fixture change cannot quietly make the sweep shallow.
pub(crate) fn sweep(name: &str, seed: &[u8], mut parse: impl FnMut(&[u8]) -> bool) {
    assert!(
        !seed.is_empty(),
        "{name}: the seed is empty, so nothing is mutated"
    );
    assert!(parse(seed), "{name}: the seed does not parse cleanly");
    install_hook();
    let mut sites: BTreeMap<String, Site> = BTreeMap::new();
    let mut runs = 0usize;
    ARMED.set(true);
    for mutation in mutations(seed.len()) {
        let bytes = apply(seed, &mutation);
        if bytes == seed {
            continue;
        }
        runs += 1;
        if catch_unwind(AssertUnwindSafe(|| parse(&bytes))).is_err() {
            let (location, message) = CAUGHT
                .take()
                .unwrap_or_else(|| ("unknown location".to_owned(), String::new()));
            sites
                .entry(location)
                .or_insert(Site {
                    message,
                    first: mutation,
                    count: 0,
                })
                .count += 1;
        }
    }
    ARMED.set(false);
    assert!(
        sites.is_empty(),
        "{name}: panics at {} sites over {runs} mutations of a {}-byte seed:\n{}",
        sites.len(),
        seed.len(),
        sites
            .iter()
            .take(LISTED)
            .map(|(location, site)| format!(
                "  {location}: {} (first at {:?}, {} times)",
                site.message, site.first, site.count
            ))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

fn offsets(len: usize) -> impl Iterator<Item = usize> + Clone {
    let dense = len.min(DENSE);
    // Rounded up so the sparse offsets stay within SPARSE; making the stride
    // odd only lengthens it.
    let stride = (len - dense).div_ceil(SPARSE) | 1;
    (0..dense).chain((dense..len).step_by(stride))
}

fn mutations(len: usize) -> impl Iterator<Item = Mutation> {
    let len32 = u32::try_from(len).unwrap_or(u32::MAX);
    let prefixes = offsets(len).map(Mutation::Prefix);
    let bytes = offsets(len).flat_map(|at| {
        BYTE_VALUES
            .into_iter()
            .map(move |value| Mutation::Byte { at, value })
    });
    let words32 = offsets(len)
        .filter(move |at| at + 4 <= len)
        .flat_map(move |at| {
            [
                0,
                1,
                0x7FFF_FFFF,
                0x8000_0000,
                u32::MAX,
                len32,
                len32.wrapping_add(1),
            ]
            .into_iter()
            .map(move |value| Mutation::Word32 { at, value })
        });
    let words64 = offsets(len)
        .filter(move |at| at + 8 <= len)
        .flat_map(move |at| {
            [u64::MAX, 1 << 63, 0x7FFF_FFFF_FFFF_FFFF, len as u64]
                .into_iter()
                .map(move |value| Mutation::Word64 { at, value })
        });
    // A seeded edit picks a byte of the seed, so an empty seed has none.
    let rounds = if len == 0 { 0 } else { SEEDED_ROUNDS };
    let seeded = (0..rounds).map(|round| Mutation::Seeded { round });
    prefixes
        .chain(bytes)
        .chain(words32)
        .chain(words64)
        .chain(seeded)
}

fn apply(seed: &[u8], mutation: &Mutation) -> Vec<u8> {
    let mut bytes = seed.to_vec();
    match *mutation {
        Mutation::Prefix(len) => bytes.truncate(len),
        Mutation::Byte { at, value } => bytes[at] = value,
        Mutation::Word32 { at, value } => bytes[at..at + 4].copy_from_slice(&value.to_le_bytes()),
        Mutation::Word64 { at, value } => bytes[at..at + 8].copy_from_slice(&value.to_le_bytes()),
        Mutation::Seeded { round } => {
            let mut state = 0x9E37_79B9_7F4A_7C15u64 ^ u64::from(round);
            let mut next = || {
                // xorshift64*: reproducible without a dependency.
                state ^= state >> 12;
                state ^= state << 25;
                state ^= state >> 27;
                state.wrapping_mul(0x2545_F491_4F6C_DD1D)
            };
            let edits = 1 + next() % 8;
            for _ in 0..edits {
                let at = (next() % bytes.len() as u64) as usize;
                bytes[at] = next() as u8;
            }
            if next() % 4 == 0 {
                let keep = (next() % bytes.len() as u64) as usize;
                bytes.truncate(keep);
            }
        }
    }
    bytes
}

#[test]
fn every_class_runs_and_only_changed_inputs_reach_the_parser() {
    let seed = [0xAAu8; 17];
    let mut calls = Vec::new();
    sweep("self-check", &seed, |bytes| {
        assert!(bytes.len() <= seed.len());
        calls.push(bytes.to_vec());
        true
    });
    assert_eq!(calls[0], seed, "the seed is checked first");
    assert!(calls[1..].iter().all(|bytes| bytes[..] != seed[..]));
    // Prefixes, bytes, words at offsets 0..=13 and 0..=9; no fixed value
    // equals the seed's 0xAA bytes, so none of these is skipped.
    let fixed = 17 + 3 * 17 + 7 * 14 + 4 * 10;
    assert!(calls.len() > 1 + fixed, "the seeded rounds run");
}

#[test]
fn a_long_seed_is_dense_at_the_start_and_reaches_every_alignment_after() {
    let len = DENSE + 64 * SPARSE;
    let all: Vec<usize> = offsets(len).collect();
    assert_eq!(all[..DENSE], (0..DENSE).collect::<Vec<_>>()[..]);
    let sparse = &all[DENSE..];
    assert!(sparse.len() <= SPARSE);
    assert!(sparse.windows(2).all(|pair| pair[1] - pair[0] == 65));
    for alignment in 0..8 {
        assert!(sparse.iter().any(|at| at % 8 == alignment));
    }
    assert!(offsets(DENSE + SPARSE).eq(0..DENSE + SPARSE));
}

#[test]
fn the_sparse_offsets_never_exceed_their_limit() {
    // 1,023 bytes past the dense region once gave a stride of 1 and mutated
    // every one of them.
    assert!(offsets(DENSE + 2 * SPARSE - 1).skip(DENSE).count() <= SPARSE);
    for len in 0..=DENSE + 8 * SPARSE + 7 {
        let all: Vec<usize> = offsets(len).collect();
        let dense = len.min(DENSE);
        assert!(all[..dense].iter().copied().eq(0..dense), "{len}");
        assert!(
            all.len() - dense <= SPARSE,
            "{len}: {} sparse",
            all.len() - dense
        );
        assert!(all.windows(2).all(|pair| pair[0] < pair[1]), "{len}");
        assert!(all.last().is_none_or(|&at| at < len), "{len}");
        if len <= DENSE + SPARSE {
            assert_eq!(
                all.len(),
                len,
                "{len}: short seeds are swept at every offset"
            );
        }
    }
}

#[test]
fn an_empty_seed_has_no_mutations() {
    assert_eq!(mutations(0).count(), 0);
}

#[test]
#[should_panic(expected = "the seed is empty")]
fn an_empty_seed_is_refused() {
    sweep("self-check", &[], |_| true);
}

#[test]
fn a_one_byte_seed_runs_every_class() {
    let mut calls = 0;
    sweep("self-check", &[0x42], |bytes| {
        calls += 1;
        bytes.len() <= 1
    });
    // The seed, the empty prefix, three overwrites, and seeded rounds that
    // changed the byte or truncated it.
    assert!(calls > 1 + 1 + 3, "{calls}");
}

#[test]
fn panics_from_one_site_group_together_and_sites_stay_apart() {
    let result = catch_unwind(|| {
        sweep("self-check", &[1, 2, 3, 4, 5, 6, 7, 8], |bytes| {
            if bytes.len() < 8 {
                let _ = bytes[bytes.len()];
            }
            if bytes[0] == 0xFF {
                let _ = u8::MAX.checked_add(bytes[0]).expect("overflow");
            }
            true
        })
    });
    let payload = result.expect_err("the sweep must fail");
    let message = payload
        .downcast_ref::<String>()
        .expect("a formatted message");
    assert!(message.contains("panics at 2 sites"), "{message}");
    assert!(message.contains("index out of bounds"), "{message}");
    assert!(message.contains("first at Prefix(0)"), "{message}");
    assert!(
        message.contains("overflow (first at Byte { at: 0, value: 255 }"),
        "{message}"
    );
    assert!(message.contains("malformed.rs:"), "{message}");
}

#[test]
#[should_panic(expected = "the seed does not parse cleanly")]
fn a_seed_that_does_not_parse_cleanly_is_refused() {
    sweep("self-check", &[1, 2, 3], |_| false);
}
