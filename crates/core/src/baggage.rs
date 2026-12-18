//! W3C `baggage` header: parse, whitelist, serialize and propagate.
//!
//! Baggage is application-defined key/value context that rides alongside the
//! trace. It is a classic identifier-leak and memory-growth channel, so the
//! framework applies a closed-default whitelist: an inbound pair is kept only
//! when its key is explicitly allowed, the pair count, key length and value
//! length stay within bounds, and the characters are printable. Everything else
//! is dropped and counted.
//!
//! This module carries no transport: it parses an inbound header, holds the
//! filtered pairs in the request context, and serializes a filtered header
//! for outbound calls. Transport propagation reuses the existing
//! `traceparent`/request-context machinery; no new header or channel is added.

const MAX_PAIRS: usize = 16;
const MAX_KEY_LEN: usize = 64;
const MAX_VALUE_LEN: usize = 128;

/// Explicit allow-list for baggage keys.
///
/// The default whitelist is **empty**: no baggage key propagates unless the
/// application or operator adds it. Add a key only after reviewing what it
/// carries — session, user, tenant and request identifiers must not be
/// allowed through baggage.
#[derive(Clone, Debug)]
pub struct BaggageWhitelist {
    allowed: Vec<String>,
}

impl Default for BaggageWhitelist {
    fn default() -> Self {
        Self::empty()
    }
}

impl BaggageWhitelist {
    /// An empty whitelist: every inbound pair is dropped.
    pub fn empty() -> Self {
        Self {
            allowed: Vec::new(),
        }
    }

    /// Build a whitelist from an iterable of keys. Keys are lowercased for
    /// comparison; duplicates are ignored.
    pub fn new<I, T>(keys: I) -> Self
    where
        I: IntoIterator<Item = T>,
        T: Into<String>,
    {
        let mut whitelist = Self::empty();
        for key in keys {
            whitelist.allow(key.into());
        }
        whitelist
    }

    /// Add one key to the whitelist.
    pub fn allow(&mut self, key: impl Into<String>) {
        let key = key.into().to_ascii_lowercase();
        if !self.allowed.contains(&key) {
            self.allowed.push(key);
        }
    }

    /// Whether `key` is allowed. Comparison is case-insensitive.
    pub fn allows(&self, key: &str) -> bool {
        self.allowed
            .iter()
            .any(|allowed| allowed == &key.to_ascii_lowercase())
    }
}

/// Filtered baggage pairs, in inbound order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Baggage {
    pairs: Vec<(String, String)>,
}

/// Result of parsing one inbound `baggage` header.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedBaggage {
    /// The pairs that passed the whitelist and bounds.
    pub baggage: Baggage,
    /// Number of inbound pairs rejected by the whitelist, bounds or syntax.
    pub rejected: usize,
}

impl Baggage {
    /// An empty baggage set.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Parse an inbound `baggage` header, keeping only whitelisted, bounded,
    /// syntactically valid pairs.
    pub fn parse(header: &str, whitelist: &BaggageWhitelist) -> ParsedBaggage {
        let mut pairs = Vec::with_capacity(MAX_PAIRS);
        let mut rejected = 0usize;

        for entry in header.split(',') {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            // Strip baggage properties (`;prop=value`) — the framework does not
            // propagate them.
            let pair = entry.split(';').next().unwrap_or_default().trim();
            match pair.split_once('=') {
                Some((raw_key, raw_value)) => {
                    let key = raw_key.trim().to_string();
                    let value = raw_value.trim().to_string();
                    if pairs.len() < MAX_PAIRS
                        && whitelist.allows(&key)
                        && valid_key(&key)
                        && valid_value(&value)
                    {
                        pairs.push((key, value));
                    } else {
                        rejected += 1;
                    }
                }
                None => rejected += 1,
            }
        }

        // Last-wins dedupe: keep the last occurrence of each allowed key.
        let mut deduped: Vec<(String, String)> = Vec::new();
        for (key, value) in pairs {
            deduped.retain(|(existing, _)| existing != &key);
            deduped.push((key, value));
        }

        ParsedBaggage {
            baggage: Self { pairs: deduped },
            rejected,
        }
    }

    /// The retained `(key, value)` pairs in order.
    pub fn pairs(&self) -> &[(String, String)] {
        &self.pairs
    }

    /// Look up a retained value by key (case-insensitive).
    pub fn get(&self, key: &str) -> Option<&str> {
        self.pairs
            .iter()
            .find(|(existing, _)| existing.eq_ignore_ascii_case(key))
            .map(|(_, value)| value.as_str())
    }

    /// Whether any pair is retained.
    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }

    /// Serialize to an outbound `baggage` header value.
    ///
    /// Spaces, commas and control characters in a value are percent-encoded so
    /// the header stays parseable on the other side.
    pub fn serialize(&self) -> String {
        self.pairs
            .iter()
            .map(|(key, value)| format!("{key}={}", encode_value(value)))
            .collect::<Vec<_>>()
            .join(",")
    }
}

fn valid_key(key: &str) -> bool {
    key.len() <= MAX_KEY_LEN
        && !key.is_empty()
        && key.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_' || byte == b'.'
        })
}

fn valid_value(value: &str) -> bool {
    value.len() <= MAX_VALUE_LEN && !value.bytes().any(|byte| byte.is_ascii_control())
}

fn encode_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b' ' => out.push_str("%20"),
            b',' | b';' | b'=' | b'\n' | b'\r' => out.push_str(&format!("%{byte:02X}")),
            _ if byte.is_ascii_control() => out.push_str(&format!("%{byte:02X}")),
            _ => out.push(byte as char),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_whitelist_drops_everything() {
        let whitelist = BaggageWhitelist::default();
        let parsed = Baggage::parse("x=1,tenant=acme", &whitelist);
        assert!(parsed.baggage.is_empty());
        assert_eq!(parsed.rejected, 2);
    }

    #[test]
    fn whitelisted_pairs_are_kept_in_order() {
        let whitelist = BaggageWhitelist::new(["x-request-id"]);
        let parsed = Baggage::parse("x-request-id=abc,other=1", &whitelist);
        assert_eq!(
            parsed.baggage.pairs(),
            &[("x-request-id".into(), "abc".into())]
        );
        assert_eq!(parsed.rejected, 1);
    }

    #[test]
    fn properties_are_stripped_and_last_wins_dedupe() {
        let whitelist = BaggageWhitelist::new(["trace-bucket"]);
        let parsed = Baggage::parse("trace-bucket=old;prop=1, trace-bucket=new", &whitelist);
        assert_eq!(
            parsed.baggage.pairs(),
            &[("trace-bucket".into(), "new".into())]
        );
    }

    #[test]
    fn oversized_keys_and_values_are_dropped() {
        let whitelist = BaggageWhitelist::new(["ok", "longkey", "longvalue"]);
        let long_key = "a".repeat(MAX_KEY_LEN + 1);
        let long_value = "a".repeat(MAX_VALUE_LEN + 1);
        let header = format!("ok=1,{long_key}=x,longvalue={long_value}");
        let parsed = Baggage::parse(&header, &whitelist);
        assert_eq!(parsed.baggage.pairs(), &[("ok".into(), "1".into())]);
        assert_eq!(parsed.rejected, 2);
    }

    #[test]
    fn pair_count_is_capped() {
        let whitelist = BaggageWhitelist::new((0..MAX_PAIRS + 4).map(|i| format!("k{i}")));
        let header = (0..MAX_PAIRS + 4)
            .map(|i| format!("k{i}=v{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let parsed = Baggage::parse(&header, &whitelist);
        assert_eq!(parsed.baggage.pairs().len(), MAX_PAIRS);
        assert_eq!(parsed.rejected, 4);
    }

    #[test]
    fn serialize_encodes_delimiters() {
        let whitelist = BaggageWhitelist::new(["x"]);
        let parsed = Baggage::parse("x=a b", &whitelist);
        assert_eq!(parsed.baggage.serialize(), "x=a%20b");
    }

    #[test]
    fn malformed_entries_are_rejected() {
        let whitelist = BaggageWhitelist::new(["ok"]);
        let parsed = Baggage::parse("ok=1,garbage,ok=two=three", &whitelist);
        assert_eq!(parsed.baggage.pairs(), &[("ok".into(), "two=three".into())]);
        assert_eq!(parsed.rejected, 1);
    }
}
