//! The hash functions, key width classes and stored keys the name resolver
//! uses.
//!
//! This module is included by both the runtime and the built-in table
//! generator (`build.rs`), so the two cannot disagree about which function a
//! namespace names or how a key is ordered.

/// The byte mapping both hashes apply: ASCII upper case to lower case and `\`
/// to `/`. No other byte changes.
pub fn fold(byte: u8) -> u8 {
    match byte {
        b'A'..=b'Z' => byte + 0x20,
        b'\\' => b'/',
        _ => byte,
    }
}

const C1: u64 = 0x87C3_7B91_1142_53D5;
const C2: u64 = 0x4CF5_AD43_2745_937F;

fn mix_k1(k1: u64) -> u64 {
    k1.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2)
}

fn mix_k2(k2: u64) -> u64 {
    k2.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1)
}

fn fmix(mut k: u64) -> u64 {
    k ^= k >> 33;
    k = k.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    k ^= k >> 33;
    k = k.wrapping_mul(0xC4CE_B9FE_1A85_EC53);
    k ^ (k >> 33)
}

fn words(block: [u8; 16]) -> (u64, u64) {
    let value = u128::from_le_bytes(block);
    (value as u64, (value >> 64) as u64)
}

/// The 64-bit path hash: the first word of MurmurHash3 x64-128 with seed 0
/// over the folded bytes. The engine mixes only the low byte of the length
/// into the final state, so from 256 bytes on the result differs from the
/// standard algorithm.
pub fn hash64(path: &[u8]) -> u64 {
    let (blocks, tail) = path.as_chunks::<16>();
    let (mut h1, mut h2) = (0u64, 0u64);
    for block in blocks {
        let (k1, k2) = words(block.map(fold));
        h1 ^= mix_k1(k1);
        h1 = h1.rotate_left(27).wrapping_add(h2);
        h1 = h1.wrapping_mul(5).wrapping_add(0x52DC_E729);
        h2 ^= mix_k2(k2);
        h2 = h2.rotate_left(31).wrapping_add(h1);
        h2 = h2.wrapping_mul(5).wrapping_add(0x3849_5AB5);
    }
    if !tail.is_empty() {
        let mut block = [0; 16];
        for (to, &from) in block.iter_mut().zip(tail) {
            *to = fold(from);
        }
        let (k1, k2) = words(block);
        if tail.len() > 8 {
            h2 ^= mix_k2(k2);
        }
        h1 ^= mix_k1(k1);
    }
    let len = (path.len() & 0xFF) as u64;
    h1 ^= len;
    h2 ^= len;
    h1 = h1.wrapping_add(h2);
    h2 = h2.wrapping_add(h1);
    fmix(h1).wrapping_add(fmix(h2))
}

/// The 32-bit key: Jenkins one-at-a-time with seed 0 over the folded bytes.
/// Like the engine, it stops at a NUL byte. Input that starts with `"` is
/// hashed from the next byte up to the next `"`.
pub fn joaat(text: &[u8]) -> u32 {
    let (body, quoted) = match text {
        [b'"', rest @ ..] => (rest, true),
        _ => (text, false),
    };
    let mut h = 0u32;
    for &byte in body {
        if byte == 0 || (quoted && byte == b'"') {
            break;
        }
        h = h.wrapping_add(u32::from(fold(byte)));
        h = h.wrapping_add(h << 10);
        h ^= h >> 6;
    }
    h = h.wrapping_add(h << 3);
    h ^= h >> 11;
    h.wrapping_add(h << 15)
}

/// Which row field holds the key of a type.
///
/// A LUT is organised by this value, because it is the hash function that
/// decides whether a text reproduces a key. Two namespaces that share a
/// function share a table; two that do not cannot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Class {
    /// [`hash64`] of the stem, in the name hash column.
    Hash64,
    /// [`joaat`] of the stem, in the 32-bit key column.
    Key32,
    /// [`crate::schema::identifier_hash`] of a document identifier exactly as
    /// written, in a metadata document's identifier field.
    Metadata32,
}

impl Class {
    /// The stable identifier used in LUT files and CLI output.
    pub fn namespace(self) -> &'static str {
        match self {
            Class::Hash64 => "hash64",
            Class::Key32 => "key32",
            Class::Metadata32 => "metadata32",
        }
    }

    /// The algorithm the namespace's hash implements, as the research notes
    /// name it.
    pub fn algorithm(self) -> &'static str {
        match self {
            Class::Hash64 => "MurmurHash3 x64-128, first word",
            Class::Key32 => "Jenkins one-at-a-time over folded bytes",
            Class::Metadata32 => "Jenkins one-at-a-time over the bytes as written",
        }
    }

    /// The file a table of this namespace is published as. The name states the
    /// algorithm, not an archive format or a subsystem.
    pub const fn lut_file(self) -> &'static str {
        match self {
            Class::Hash64 => "murmur3-x64-128.lut",
            Class::Key32 => "joaat.lut",
            Class::Metadata32 => "joaat-case-sensitive.lut",
        }
    }

    /// The directory that holds this namespace's sharded table source. The
    /// name is the algorithm without the file extension.
    pub const fn data_dir(self) -> &'static str {
        match self {
            Class::Hash64 => "murmur3-x64-128",
            Class::Key32 => "joaat",
            Class::Metadata32 => "joaat-case-sensitive",
        }
    }

    /// Every namespace, in report order.
    pub const ALL: [Class; 3] = [Class::Hash64, Class::Key32, Class::Metadata32];

    /// The number of hexadecimal digits of a canonical key.
    pub fn width(self) -> usize {
        match self {
            Class::Hash64 => 16,
            Class::Key32 | Class::Metadata32 => 8,
        }
    }

    pub fn parse_namespace(text: &str) -> Option<Self> {
        Class::ALL
            .into_iter()
            .find(|class| class.namespace() == text)
    }

    /// The key this namespace reads from `value`.
    pub fn key(self, value: u64) -> Key {
        match self {
            Class::Hash64 => Key::Hash64(value),
            Class::Key32 => Key::Key32(value as u32),
            Class::Metadata32 => Key::Metadata32(value as u32),
        }
    }

    /// The byte that identifies this namespace in the generated built-in
    /// table. The value is part of the on-disk format and MUST NOT change.
    #[allow(dead_code)] // the writer is compiled into build.rs
    pub(crate) fn code(self) -> u8 {
        match self {
            Class::Hash64 => 0,
            Class::Key32 => 1,
            Class::Metadata32 => 2,
        }
    }

    /// [`Class::code`] in reverse. Only the three defined codes are accepted.
    pub(crate) fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Class::Hash64),
            1 => Some(Class::Key32),
            2 => Some(Class::Metadata32),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Key {
    Hash64(u64),
    Key32(u32),
    /// A metadata schema identifier. Same width as [`Key::Key32`], different
    /// function: this one does not fold case.
    Metadata32(u32),
}

impl Key {
    pub fn class(self) -> Class {
        match self {
            Key::Hash64(_) => Class::Hash64,
            Key::Key32(_) => Class::Key32,
            Key::Metadata32(_) => Class::Metadata32,
        }
    }

    /// The value as a `u64`, which is exact for every width.
    pub fn value(self) -> u64 {
        match self {
            Key::Hash64(hash) => hash,
            Key::Key32(key) => u64::from(key),
            Key::Metadata32(key) => u64::from(key),
        }
    }

    /// `0x` followed by the namespace's exact uppercase width.
    pub fn canonical(self) -> String {
        match self {
            Key::Hash64(hash) => format!("0x{hash:016X}"),
            Key::Key32(key) => format!("0x{key:08X}"),
            Key::Metadata32(key) => format!("0x{key:08X}"),
        }
    }
}
