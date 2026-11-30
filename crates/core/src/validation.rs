//! Declarative request-validation primitives.
//!
//! The `#[validate(...)]` attribute on a `WebxRequestMeta` field emits the
//! checks below after binding; failures land in the same `400` `errors` map as
//! binding failures (one response shape for the client):
//!
//! ```ignore
//! #[derive(WebxRequestMeta)]
//! struct CreateUserRequest {
//!     #[validate(length(min = 3, max = 64))]
//!     name: String,
//!     #[validate(email)]
//!     email: String,
//!     #[validate(range(min = 18, max = 120))]
//!     age: u8,
//!     #[validate(custom = "validate_slug")] // fn(&T) -> Result<(), String>
//!     slug: String,
//! }
//! ```
//!
//! Rules are compiled into the derive output (no runtime reflection): `length`
//! for strings (characters) and collections (items), `range` for numeric
//! scalars, `email`, `pattern` for compiled regular expressions, and `custom`
//! for arbitrary checks. An `Option<T>` field is validated only when present.

use regex::Regex;

/// Characters in `value` (Unicode scalar values, not bytes).
///
/// `length` counts characters for user-facing limits: a 3-character name may be
/// 3 or 9 bytes.
pub fn char_len(value: &str) -> usize {
    value.chars().count()
}

/// Whether `value` looks like a deliverable email address.
///
/// Deliberately a shape check, not RFC 5322: exactly one `@`, a non-empty local
/// part of at most 64 characters, a dotted domain without whitespace, and a
/// total length of at most 254. Deliverability is proven by sending the mail,
/// not by a regex.
pub fn email_is_valid(value: &str) -> bool {
    if value.len() > 254 || value.chars().any(char::is_whitespace) {
        return false;
    }
    let mut parts = value.split('@');
    let (Some(local), Some(domain), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    if local.is_empty() || local.chars().count() > 64 {
        return false;
    }
    if local.starts_with('.') || local.ends_with('.') || local.contains("..") {
        return false;
    }
    !domain.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !domain.contains("..")
}

/// Whether `value` looks like an absolute `http` / `https` URL.
///
/// Deliberately a shape check, not an RFC 3986 parser: the scheme must be
/// `http` or `https` in any case, the authority must be non-empty, no whitespace
/// or control character may appear anywhere, and the total length is capped at
/// 2048 bytes. Path, query and fragment are allowed but never inspected — the
/// authority is where the request would actually be sent, so that is all a
/// shape check can pin down without becoming a URL parser.
pub fn url_is_valid(value: &str) -> bool {
    if value.is_empty() || value.len() > 2048 {
        return false;
    }
    if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let Some(rest) = strip_prefix_ignoring_ascii_case(value, "https://")
        .or_else(|| strip_prefix_ignoring_ascii_case(value, "http://"))
    else {
        return false;
    };
    // A leading `/`, `?` or `#` is a delimiter here, so `http:///path` and
    // `http://?q=1` both leave an empty authority and are rejected.
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    !authority.is_empty()
}

/// Remove `prefix` from `value` when it matches, ignoring ASCII case.
///
/// Compares bytes so a scheme check neither allocates a lowercased copy nor can
/// panic on a `char` boundary; a match proves the byte offset is a boundary
/// because `prefix` is ASCII.
fn strip_prefix_ignoring_ascii_case<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let head = value.as_bytes().get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix.as_bytes()) {
        value.get(prefix.len()..)
    } else {
        None
    }
}

/// Whether `value` is a canonical hyphenated UUID string.
///
/// Only the 36-character `8-4-4-4-12` form is accepted, with ASCII hex digits in
/// either case: braces, the `urn:uuid:` prefix and the 32-character compact form
/// are the usual ways a UUID arrives malformed, and accepting any of them
/// silently would let one identifier be stored in several forms. Version and
/// variant are not checked — the nil UUID is a valid identifier too.
pub fn uuid_is_valid(value: &str) -> bool {
    const HYPHEN_POSITIONS: [usize; 4] = [8, 13, 18, 23];
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| {
            if HYPHEN_POSITIONS.contains(&index) {
                *byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

/// Whether `value` is a phone number a delivery pipeline can dial.
///
/// Two shapes are accepted and nothing else: E.164 (`+`, then 8 to 15 ASCII
/// digits, the first `1`-`9`) and mainland-China mobile (exactly 11 digits
/// starting `1` followed by `3`-`9`). Spaces, dashes and parentheses are
/// rejected on purpose: they let the same number be stored in several forms,
/// which defeats lookup, de-duplication and rate limiting keyed by number.
pub fn phone_is_valid(value: &str) -> bool {
    if let Some(digits) = value.strip_prefix('+') {
        let bytes = digits.as_bytes();
        return (8..=15).contains(&bytes.len())
            && bytes
                .first()
                .is_some_and(|first| (b'1'..=b'9').contains(first))
            && bytes.iter().all(u8::is_ascii_digit);
    }
    let bytes = value.as_bytes();
    bytes.len() == 11
        && bytes.first() == Some(&b'1')
        && bytes
            .get(1)
            .is_some_and(|second| (b'3'..=b'9').contains(second))
        && bytes.iter().all(u8::is_ascii_digit)
}

/// Whether `value` is a mainland-China 18-digit resident ID number.
///
/// Recomputes the GB 11643-1999 `mod 11` check character and requires a
/// calendar-plausible birth date in positions 6..14. Province codes are not
/// validated: they change over time and a resident may legitimately hold an ID
/// issued under an old code, so a rejected value is certainly malformed while an
/// accepted one may still fail the issuer's own checks.
pub fn id_card_is_valid(value: &str) -> bool {
    const WEIGHTS: [u32; 17] = [7, 9, 10, 5, 8, 4, 2, 1, 6, 3, 7, 9, 10, 5, 8, 4, 2];
    const CHECK_CHARS: [u8; 11] = *b"10X98765432";
    let bytes = value.as_bytes();
    if bytes.len() != 18 || !bytes[..17].iter().all(u8::is_ascii_digit) {
        return false;
    }
    if !birth_date_is_plausible(&bytes[6..14]) {
        return false;
    }
    let sum: u32 = bytes[..17]
        .iter()
        .zip(WEIGHTS)
        .map(|(byte, weight)| u32::from(*byte - b'0') * weight)
        .sum();
    CHECK_CHARS[(sum % 11) as usize] == bytes[17].to_ascii_uppercase()
}

/// Whether eight ASCII digits form a plausible `YYYYMMDD` birth date.
///
/// Only impossible calendar values are rejected: years outside `1900..=2100`, a
/// month of `0` or `13`, a day of `0`, `30` February, or `29` February in a
/// non-leap year (`2000` is a leap year, `1900` is not). Digits are re-checked
/// here so the helper stays total even if a caller ever stops checking them.
fn birth_date_is_plausible(digits: &[u8]) -> bool {
    if digits.len() != 8 || !digits.iter().all(u8::is_ascii_digit) {
        return false;
    }
    let at = |index: usize| u32::from(digits[index] - b'0');
    let year = at(0) * 1000 + at(1) * 100 + at(2) * 10 + at(3);
    let month = at(4) * 10 + at(5);
    let day = at(6) * 10 + at(7);
    if !(1900..=2100).contains(&year) || !(1..=12).contains(&month) {
        return false;
    }
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let days_in_month = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    (1..=days_in_month).contains(&day)
}

/// A compiled regular expression used by the `pattern` validation rule.
///
/// The derive macro compiles `#[validate(pattern = "...")]` with **this same
/// engine** at compile time (including its size limit), so a pattern that
/// reaches [`Pattern::new`] has already been proven to compile: an `Err` from
/// `new` means the macro emitted a pattern it never checked, i.e. a bug in the
/// framework, never bad input from the client. The wrapper keeps generated
/// validation code naming a framework type instead of a dependency's. Matching
/// is unanchored, exactly like [`Regex::is_match`], so a rule that must cover
/// the whole value writes `^...$` in the pattern itself.
#[derive(Debug, Clone)]
pub struct Pattern {
    regex: Regex,
}

impl Pattern {
    /// Compile `pattern`.
    ///
    /// Fails only if `pattern` is not a valid regular expression.
    pub fn new(pattern: &str) -> Result<Self, regex::Error> {
        Ok(Self {
            regex: Regex::new(pattern)?,
        })
    }

    /// Whether `value` contains a match for the compiled pattern.
    pub fn is_match(&self, value: &str) -> bool {
        self.regex.is_match(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn char_length_counts_characters_not_bytes() {
        assert_eq!(char_len("abc"), 3);
        assert_eq!(char_len("订单"), 2);
        assert_eq!(char_len("a订单b"), 4);
        assert_eq!(char_len(""), 0);
    }

    #[test]
    fn email_shape_is_checked_without_regex() {
        for valid in [
            "alice@example.com",
            "a.b+tag@sub.example.co",
            "用户@例子.公司",
        ] {
            assert!(email_is_valid(valid), "{valid} should be valid");
        }
        for invalid in [
            "alice",
            "@example.com",
            "alice@",
            "alice@example",
            "alice@@example.com",
            "alice @example.com",
            "alice@example..com",
            ".alice@example.com",
            "alice@.example.com",
            "alice@example.com.",
        ] {
            assert!(!email_is_valid(invalid), "{invalid} should be invalid");
        }
        let long_local = format!("{}@example.com", "a".repeat(65));
        assert!(!email_is_valid(&long_local));
        let long_total = format!("{}@example.com", "a".repeat(250));
        assert!(!email_is_valid(&long_total));
    }

    #[test]
    fn url_shape_is_checked_without_full_parser() {
        for valid in [
            "https://example.com",
            "http://example.com:8080/a/b?q=1#f",
            "HTTPS://EXAMPLE.COM",
            "HtTp://localhost/",
            "https://例子.公司/路径",
        ] {
            assert!(url_is_valid(valid), "{valid} should be valid");
        }
        for invalid in [
            "",
            "ftp://x",
            "http:/x",
            "http://",
            "http:// x",
            "https://exa mple.com",
            "https://example.com\n",
            "example.com",
            "//example.com",
            "http:///path",
        ] {
            assert!(!url_is_valid(invalid), "{invalid:?} should be invalid");
        }
    }

    #[test]
    fn url_length_limit_is_inclusive() {
        let path = "a".repeat(2048 - "https://example.com/".len());
        let at_limit = format!("https://example.com/{path}");
        assert_eq!(at_limit.len(), 2048);
        assert!(url_is_valid(&at_limit));
        assert!(!url_is_valid(&format!("{at_limit}a")));
    }

    #[test]
    fn uuid_requires_canonical_hyphenated_form() {
        for valid in [
            "550e8400-e29b-41d4-a716-446655440000",
            "6BA7B810-9DAD-11D1-80B4-00C04FD430C8",
            "00000000-0000-0000-0000-000000000000",
            "f47ac10b-58cc-4372-a567-0e02b2c3d479",
            "e3b0c442-98fc-4c14-9afb-f4c8996fb924",
        ] {
            assert!(uuid_is_valid(valid), "{valid} should be valid");
        }
        for invalid in [
            "",
            "550e8400e29b41d4a716446655440000",
            "{550e8400-e29b-41d4-a716-446655440000}",
            "urn:uuid:550e8400-e29b-41d4-a716-446655440000",
            "550e8400-e29b-41d4-a716-44665544000",
            "550e8400-e29b-41d4-a716-4466554400000",
            "550e8400-e29b-41d4-a716-44665544000g",
            "550e8400_e29b_41d4_a716_446655440000",
            " 550e8400-e29b-41d4-a716-446655440000",
            "550e8400-e29b-41d4-a716-44665544000 ",
        ] {
            assert!(!uuid_is_valid(invalid), "{invalid} should be invalid");
        }
    }

    #[test]
    fn phone_accepts_e164_and_mainland_mobile_only() {
        for valid in [
            "+14155552671",
            "+442071838750",
            "+8613812345678",
            "+12345678",
            "13812345678",
            "19912345678",
        ] {
            assert!(phone_is_valid(valid), "{valid} should be valid");
        }
        for invalid in [
            "",
            "1381234567",
            "138123456789",
            "12812345678",
            "12345678901",
            "1381234567a",
            "+0123456789",
            "+1234567",
            "+86 138 1234 5678",
            "138-1234-5678",
            "(138)12345678",
        ] {
            assert!(!phone_is_valid(invalid), "{invalid} should be invalid");
        }
    }

    /// Build a checksum-correct 18-digit ID from a 17-digit body.
    ///
    /// Mirrors the published GB 11643-1999 algorithm so date cases can be
    /// varied; the canonical example in `id_card_matches_gb11643_checksum` pins
    /// this helper to the real weights and table.
    fn id_card_with_body(body: &str) -> String {
        const WEIGHTS: [u32; 17] = [7, 9, 10, 5, 8, 4, 2, 1, 6, 3, 7, 9, 10, 5, 8, 4, 2];
        const CHECK_CHARS: [u8; 11] = *b"10X98765432";
        assert_eq!(body.len(), 17, "body must be 17 digits: {body}");
        let sum: u32 = body
            .bytes()
            .zip(WEIGHTS)
            .map(|(byte, weight)| u32::from(byte - b'0') * weight)
            .sum();
        format!("{body}{}", CHECK_CHARS[(sum % 11) as usize] as char)
    }

    /// Build a checksum-correct ID whose birth date is `birth_date`.
    ///
    /// `110105` is a real Beijing district code and `123` a sequence number, so
    /// the checksum is valid even when the date itself is impossible.
    fn id_card_with_birth_date(birth_date: &str) -> String {
        id_card_with_body(&format!("110105{birth_date}123"))
    }

    #[test]
    fn id_card_matches_gb11643_checksum() {
        // Published example for 11010519491231002; also pins the helper.
        let canonical = "11010519491231002X";
        assert_eq!(id_card_with_body("11010519491231002"), canonical);

        let born_1980 = id_card_with_birth_date("19800101");
        let born_2000 = id_card_with_birth_date("20000229");
        let born_2024 = id_card_with_birth_date("20240229");
        let born_1900 = id_card_with_birth_date("19000101");
        let born_2100 = id_card_with_birth_date("21001231");
        for valid in [
            canonical,
            "11010519491231002x",
            born_1980.as_str(),
            born_2000.as_str(),
            born_2024.as_str(),
            born_1900.as_str(),
            born_2100.as_str(),
        ] {
            assert!(id_card_is_valid(valid), "{valid} should be valid");
        }

        // A single body digit keeps the bytes plausible but breaks the checksum.
        let mut body_tampered = born_1980.clone();
        body_tampered.replace_range(16..17, "4");
        assert!(!id_card_is_valid(&body_tampered));

        for invalid in [
            "11010519491231002",
            "110105194912310023",
            "11010519491231002Y",
            "1101051949123100XX",
            "{11010519491231002X}",
            " 11010519491231002X",
        ] {
            assert!(!id_card_is_valid(invalid), "{invalid} should be invalid");
        }
    }

    #[test]
    fn id_card_rejects_impossible_birth_dates() {
        // The helper gives every case a correct checksum, so only the date
        // rules below decide. 2000 is a leap year (divisible by 400); 1900 and
        // 2100 are not (divisible by 100 but not 400).
        assert!(id_card_is_valid(&id_card_with_birth_date("20000229")));
        assert!(!id_card_is_valid(&id_card_with_birth_date("20010229")));
        assert!(!id_card_is_valid(&id_card_with_birth_date("19000229")));
        assert!(!id_card_is_valid(&id_card_with_birth_date("21000229")));
        assert!(!id_card_is_valid(&id_card_with_birth_date("20240230")));
        assert!(!id_card_is_valid(&id_card_with_birth_date("20241301")));
        assert!(!id_card_is_valid(&id_card_with_birth_date("20240100")));
        assert!(!id_card_is_valid(&id_card_with_birth_date("20240431")));
        assert!(!id_card_is_valid(&id_card_with_birth_date("18991231")));
        assert!(!id_card_is_valid(&id_card_with_birth_date("21010101")));
    }

    #[test]
    fn pattern_matches_compiled_regex() {
        let slug = Pattern::new("^[a-z0-9]+(?:-[a-z0-9]+)*$").expect("valid pattern");
        assert!(slug.is_match("my-first-post"));
        assert!(!slug.is_match("My First Post"));
        assert!(!slug.is_match("my_first_post"));

        let digits = Pattern::new(r"^\d{3}-\d{4}$").expect("valid pattern");
        assert!(digits.is_match("555-0199"));
        assert!(!digits.is_match("55-0199"));

        // Unanchored, like `Regex::is_match`.
        let fragment = Pattern::new("ab+").expect("valid pattern");
        assert!(fragment.is_match("xxabbbxx"));
    }

    #[test]
    fn pattern_new_rejects_invalid_syntax() {
        assert!(Pattern::new("(").is_err());
        assert!(Pattern::new("*").is_err());
        assert!(Pattern::new("[z-a]").is_err());
    }

    #[test]
    fn pattern_is_cloneable_and_debuggable() {
        let pattern = Pattern::new("^ok$").expect("valid pattern");
        let cloned = pattern.clone();
        assert!(cloned.is_match("ok"));
        assert!(format!("{pattern:?}").contains("Pattern"));
    }
}
