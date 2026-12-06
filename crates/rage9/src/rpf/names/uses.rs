//! What a name-table string is used for.
//!
//! A record's classification states the function the text performs, not how
//! sure anyone is of it. Three uses are established, and a record that carries
//! none of them is [`Use::UNKNOWN`].
//!
//! One text can serve more than one function, so the value is a set. Its order
//! is fixed — `filename`, `identifier`, `text` — because a file that spells the
//! same set differently would not be byte-identical on a round trip.

use std::fmt;

/// A set of the functions a string performs.
///
/// The bits are private so that no caller can invent a fourth use or a
/// half-ordered combination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Use(u8);

const FILENAME: u8 = 1 << 0;
const IDENTIFIER: u8 = 1 << 1;
const TEXT: u8 = 1 << 2;

/// The word an unresolved record's type column does not hold, and the word a
/// record with no established use does.
const UNKNOWN_WORD: &str = "unknown";

/// Every use, in the order a record spells them.
pub const WORDS: [&str; 3] = ["filename", "identifier", "text"];

impl Use {
    /// A file name or resource path, including a name without an extension.
    pub const FILENAME: Use = Use(FILENAME);
    /// The name of a structure, element, attribute, property, field, enum or
    /// enum member.
    pub const IDENTIFIER: Use = Use(IDENTIFIER);
    /// A string stored as a value inside a structure.
    pub const TEXT: Use = Use(TEXT);
    /// A string whose function is not established.
    pub const UNKNOWN: Use = Use(0);

    /// Whether no function is established.
    pub fn is_unknown(self) -> bool {
        self.0 == 0
    }

    /// The bit set, as stored in the generated built-in table. The encoding is
    /// part of that format and MUST NOT change.
    #[allow(dead_code)] // the writer is compiled into build.rs
    pub(crate) fn bits(self) -> u8 {
        self.0
    }

    /// [`Use::bits`] in reverse. Only the three defined bits are accepted; an
    /// empty set is a valid record that states no use.
    pub(crate) fn from_bits(bits: u8) -> Option<Self> {
        (bits & !0b111 == 0).then_some(Self(bits))
    }

    /// Whether this set includes `other`.
    pub fn includes(self, other: Use) -> bool {
        self.0 & other.0 == other.0
    }

    /// Both sets at once.
    ///
    /// [`Use::UNKNOWN`] is the empty set: it states that no use is established,
    /// so a text the table classifies twice ends up with the uses that were
    /// actually stated, and `unknown` never survives beside one.
    pub fn union(self, other: Use) -> Use {
        Use(self.0 | other.0)
    }

    /// The uses both records state. An empty result means the two records
    /// describe different roles and may share a hash and context.
    pub fn intersection(self, other: Use) -> Use {
        Use(self.0 & other.0)
    }

    /// The uses this set holds, in canonical order.
    pub fn words(self) -> Vec<&'static str> {
        WORDS
            .iter()
            .enumerate()
            .filter(|(index, _)| self.0 & (1 << index) != 0)
            .map(|(_, word)| *word)
            .collect()
    }

    /// The third column of a record: the uses, comma-separated, or `unknown`.
    pub fn to_field(self) -> String {
        let words = self.words();
        if words.is_empty() {
            return UNKNOWN_WORD.to_string();
        }
        words.join(",")
    }

    /// Reads the third column. An empty field is not a classification, so it
    /// reads as `None`; the caller decides whether that is allowed.
    pub fn parse(field: &str) -> Option<Use> {
        if field.is_empty() {
            return None;
        }
        let mut uses = Use::UNKNOWN;
        for word in field.split(',') {
            let word = word.trim();
            if word == UNKNOWN_WORD {
                // `unknown` stands for the absence of an established use, so it
                // cannot sit beside one.
                return (field.trim() == UNKNOWN_WORD).then_some(Use::UNKNOWN);
            }
            let index = WORDS.iter().position(|known| *known == word)?;
            uses.0 |= 1 << index;
        }
        Some(uses)
    }
}

impl fmt::Display for Use {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_field())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_order_is_fixed() {
        let uses = Use::TEXT.union(Use::FILENAME).union(Use::IDENTIFIER);
        assert_eq!(uses.to_field(), "filename,identifier,text");
        assert_eq!(Use::TEXT.union(Use::FILENAME).to_field(), "filename,text");
    }

    #[test]
    fn unknown_is_the_empty_set_and_its_own_word() {
        assert!(Use::UNKNOWN.is_unknown());
        assert_eq!(Use::UNKNOWN.to_field(), "unknown");
        assert_eq!(Use::parse("unknown"), Some(Use::UNKNOWN));
        assert_eq!(Use::parse(""), None);
    }

    #[test]
    fn a_record_round_trips_through_its_field() {
        for uses in [
            Use::FILENAME,
            Use::IDENTIFIER,
            Use::TEXT,
            Use::FILENAME.union(Use::TEXT),
            Use::UNKNOWN,
            Use::FILENAME.union(Use::IDENTIFIER).union(Use::TEXT),
        ] {
            let field = uses.to_field();
            assert_eq!(Use::parse(&field), Some(uses), "{field}");
        }
    }

    #[test]
    fn an_unsupported_word_is_refused() {
        for field in [
            "name",
            "filename,",
            "filename,unknown",
            "unknown,text",
            "Filename",
            "1",
        ] {
            assert_eq!(Use::parse(field), None, "{field}");
        }
    }

    #[test]
    fn a_use_reports_what_it_includes() {
        let uses = Use::FILENAME.union(Use::TEXT);
        assert!(uses.includes(Use::FILENAME));
        assert!(uses.includes(Use::TEXT));
        assert!(!uses.includes(Use::IDENTIFIER));
        assert!(!uses.is_unknown());
    }
}
