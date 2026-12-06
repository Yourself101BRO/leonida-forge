//! The native owner a contextual name record belongs to.
//!
//! A context is a small, strict, canonical identity. It names the schema owner
//! the engine itself stores, not a discovery position:
//!
//! ```text
//! structure:0x12345678
//! enumeration:0x87654321
//! ```
//!
//! The number is the metadata identifier hash of the owning structure or
//! enumeration. Values are eight uppercase hexadecimal digits. No offsets,
//! row numbers, paths or discovery identifiers are accepted. An empty context
//! is the global scope and is represented by `None`, never by an empty string
//! inside this type.

use std::fmt;

/// What kind of native owner a context names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ContextKind {
    Structure,
    Enumeration,
}

impl ContextKind {
    pub fn name(self) -> &'static str {
        match self {
            ContextKind::Structure => "structure",
            ContextKind::Enumeration => "enumeration",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "structure" => Some(ContextKind::Structure),
            "enumeration" => Some(ContextKind::Enumeration),
            _ => None,
        }
    }
}

/// A canonical owner identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NameContext {
    kind: ContextKind,
    owner: u32,
}

impl NameContext {
    pub fn structure(owner: u32) -> Self {
        Self {
            kind: ContextKind::Structure,
            owner,
        }
    }

    pub fn enumeration(owner: u32) -> Self {
        Self {
            kind: ContextKind::Enumeration,
            owner,
        }
    }

    pub fn kind(self) -> ContextKind {
        self.kind
    }

    pub fn owner(self) -> u32 {
        self.owner
    }

    /// Parses exactly one canonical context. Lowercase hex is accepted and
    /// written back in uppercase; a prefix, suffix, extra colon, short value or
    /// unknown kind is refused rather than interpreted as global.
    pub fn parse(text: &str) -> Option<Self> {
        let (kind, value) = text.split_once(':')?;
        let kind = ContextKind::parse(kind)?;
        let hex = value.strip_prefix("0x")?;
        if hex.len() != 8 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let owner = u32::from_str_radix(hex, 16).ok()?;
        Some(Self { kind, owner })
    }
}

impl fmt::Display for NameContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:0x{:08X}", self.kind.name(), self.owner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_forms_round_trip() {
        for text in ["structure:0x00000000", "enumeration:0xFFFFFFFF"] {
            let context = NameContext::parse(text).expect(text);
            assert_eq!(context.to_string(), text);
        }
        let lower = NameContext::parse("structure:0xabcdef01").expect("lowercase");
        assert_eq!(lower.to_string(), "structure:0xABCDEF01");
    }

    #[test]
    fn invalid_forms_are_refused() {
        for text in [
            "",
            "structure",
            "structure:",
            "structure:0x1",
            "structure:0x000000001",
            "structure:00000001",
            "structure:0xGGGGGGGG",
            "archive:0x00000001",
            "structure:0x00000001:extra",
            " structure:0x00000001",
        ] {
            assert_eq!(NameContext::parse(text), None, "{text:?}");
        }
    }

    #[test]
    fn kinds_and_owners_are_distinct() {
        assert_ne!(
            NameContext::structure(1),
            NameContext::enumeration(1),
            "the same 32-bit value in two owner kinds is not one context"
        );
        assert!(
            NameContext::structure(1) < NameContext::structure(2),
            "contexts need a stable order"
        );
    }
}
