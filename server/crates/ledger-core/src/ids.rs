//! Validated identifiers. Each can only be built from text that passes its rule, so a
//! value of one of these types never needs checking again.
//!
//! Lengths count UTF-16 code units, as the TypeScript server's schema does, so both
//! servers accept and refuse exactly the same strings.

use std::fmt;

use serde::Serialize;

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

macro_rules! text_id {
    ($(#[$doc:meta])* $name:ident, $check:expr) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            pub fn parse(text: &str) -> Option<Self> {
                let check: fn(&str) -> bool = $check;
                check(text).then(|| Self(text.to_owned()))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

text_id!(
    /// The agent's stable id for one request; the deduplication key per device.
    EventId,
    |text| {
        (1..=200).contains(&text.len())
            && text.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'_' | b'-'))
    }
);

text_id!(
    /// A portable project id from the agent's configuration.
    ProjectId,
    |text| {
        (1..=100).contains(&text.len())
            && text.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
            && text.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
    }
);

text_id!(
    /// The client's conversation or session id.
    SessionId,
    |text| (1..=200).contains(&utf16_len(text))
);

text_id!(
    /// A model name exactly as the client reported it; prices match it exactly.
    ModelName,
    |text| (1..=200).contains(&utf16_len(text))
);

fn is_uuid(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
        })
}

text_id!(
    /// A device's UUID in lowercase. Use [`DeviceId::parse_any_case`] for request input.
    DeviceId,
    is_uuid
);

text_id!(
    /// A tenant's UUID in lowercase. The primary tenant shares the installation's id.
    TenantId,
    is_uuid
);

impl DeviceId {
    pub fn parse_any_case(text: &str) -> Option<Self> {
        Self::parse(&text.to_ascii_lowercase())
    }
}

/// A device's name as an operator types it: trimmed, 1–100 characters, no control
/// characters, unique per tenant.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct DeviceName(String);

impl DeviceName {
    pub fn parse(text: &str) -> Option<Self> {
        let trimmed = text.trim();
        ((1..=100).contains(&utf16_len(trimmed)) && !trimmed.chars().any(char::is_control))
            .then(|| Self(trimmed.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DeviceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Formats 16 random bytes as a version 4 UUID; the caller supplies the randomness.
pub fn uuid_v4(mut bytes: [u8; 16]) -> String {
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &hex[0..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_ids_follow_the_server_pattern() {
        assert!(EventId::parse("claude:req:abc_1.2-3").is_some());
        for bad in ["", "has space", "slash/inside", "ümlaut", &"x".repeat(201)] {
            assert!(EventId::parse(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn project_ids_are_lowercase_and_start_with_a_letter_or_digit() {
        assert!(ProjectId::parse("acme-web").is_some());
        assert!(ProjectId::parse("0.web_x").is_some());
        for bad in ["Acme Web", "-web", ".web", "", "acme/web", &"a".repeat(101)] {
            assert!(ProjectId::parse(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn bounded_text_counts_utf16_units_like_the_typescript_schema() {
        // One astral-plane character is two UTF-16 units.
        assert!(ModelName::parse(&"😀".repeat(100)).is_some());
        assert!(ModelName::parse(&"😀".repeat(101)).is_none());
        assert!(SessionId::parse("").is_none());
    }

    #[test]
    fn uuids_are_lowercase_and_versioned() {
        let id = uuid_v4([0xab; 16]);
        assert_eq!(id, "abababab-abab-4bab-abab-abababababab");
        assert!(DeviceId::parse(&id).is_some());
        assert!(DeviceId::parse(&id.to_uppercase()).is_none());
        assert_eq!(DeviceId::parse_any_case(&id.to_uppercase()).map(|d| d.to_string()), Some(id));
    }

    #[test]
    fn device_names_are_trimmed_and_free_of_control_characters() {
        assert_eq!(DeviceName::parse("  laptop ").map(|n| n.to_string()).as_deref(), Some("laptop"));
        assert!(DeviceName::parse("   ").is_none());
        assert!(DeviceName::parse("lap\ntop").is_none());
    }
}
