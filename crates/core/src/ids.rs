//! Strongly typed identifiers.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// Tenant-local identifier ("slug") of an agent, e.g. `assistant`.
///
/// This is the agent `id` users see and type (`/agent bind agent:<id>`,
/// console). It is unique only within one tenant: two tenants may both have
/// an `assistant`. Storage, directories and foreign keys use the internal
/// [`AgentKey`] instead, so renaming a slug never moves data.
///
/// Must be non-empty and contain only ASCII lowercase letters, digits, `-`
/// and `_`, because it is used in directory names, container names and
/// volume names.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AgentId(String);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid agent id {0:?}: use 1-63 chars of [a-z0-9_-], starting with a letter or digit")]
pub struct InvalidAgentId(pub String);

impl AgentId {
    pub fn new(id: impl Into<String>) -> Result<Self, InvalidAgentId> {
        let id = id.into();
        let valid = !id.is_empty()
            && id.len() <= 63
            && id
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
            && id
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
        if valid {
            Ok(Self(id))
        } else {
            Err(InvalidAgentId(id))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for AgentId {
    type Error = InvalidAgentId;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<AgentId> for String {
    fn from(value: AgentId) -> Self {
        value.0
    }
}

impl fmt::Display for AgentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Identifier of a single agent execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RunId(pub Uuid);

impl RunId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for RunId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for RunId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Error for a string that is not a UUID.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid {kind} {value:?}: expected a UUID")]
pub struct InvalidUuidId {
    pub kind: &'static str,
    pub value: String,
}

macro_rules! uuid_id {
    ($(#[$meta:meta])* $name:ident, $kind:literal) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub Uuid);

        impl $name {
            /// A new random (v4) identifier.
            pub fn random() -> Self {
                Self(Uuid::new_v4())
            }

            pub fn as_uuid(&self) -> Uuid {
                self.0
            }
        }

        impl fmt::Display for $name {
            /// Lowercase hyphenated form; also the stored and directory form.
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0.hyphenated(), f)
            }
        }

        impl FromStr for $name {
            type Err = InvalidUuidId;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Uuid::parse_str(s).map(Self).map_err(|_| InvalidUuidId {
                    kind: $kind,
                    value: s.to_owned(),
                })
            }
        }
    };
}

uuid_id!(
    /// Identifier of a tenant (design D1).
    TenantId,
    "tenant id"
);

uuid_id!(
    /// Identifier of a billing account (billing-accounts D1): the payer of
    /// one or more tenants' platform usage.
    BillingAccountId,
    "billing account id"
);

uuid_id!(
    /// Internal identity of an agent (design D1): primary key, directory
    /// name and foreign key everywhere. Never shown as the agent's `id`;
    /// that is the tenant-local [`AgentId`] slug.
    AgentKey,
    "agent key"
);

impl TenantId {
    /// A tenant id from a fixed 128-bit value (tests use well-known ids).
    pub const fn from_u128(v: u128) -> Self {
        Self(Uuid::from_u128(v))
    }
}

impl AgentKey {
    /// Deterministic key for `slug` in `tenant` (SHA-256 based, laid out as
    /// an RFC 9562 version 8 UUID). Used by tests that address agents by
    /// slug; console-created agents use [`AgentKey::random`].
    pub fn derive(tenant: TenantId, slug: &AgentId) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(b"agents-hosting/agent-key/v1\0");
        hasher.update(tenant.0.as_bytes());
        hasher.update(slug.as_str().as_bytes());
        let digest = hasher.finalize();
        let mut bytes = [0u8; 16];
        bytes.copy_from_slice(&digest[..16]);
        bytes[6] = (bytes[6] & 0x0f) | 0x80; // version 8
        bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC 4122 variant
        Self(Uuid::from_bytes(bytes))
    }
}

/// Role of a tenant member (tenant-management spec).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TenantRole {
    /// Manages members and the bot, and can delete the tenant.
    Owner,
    /// Manages agents and settings, but not members.
    Admin,
}

/// Lifecycle state of a tenant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TenantStatus {
    Active,
    /// Suspended by the operator: no runs, bot offline, data kept.
    Suspended,
    /// Deletion in progress: treated as gone by everything but the deleter.
    Deleting,
}

/// Error for an unknown role or status string.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown {kind} {value:?}")]
pub struct UnknownVariant {
    pub kind: &'static str,
    pub value: String,
}

macro_rules! str_enum {
    ($name:ident, $kind:literal, { $($variant:ident => $s:literal),+ $(,)? }) => {
        impl $name {
            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $s,)+
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = UnknownVariant;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s {
                    $($s => Ok(Self::$variant),)+
                    _ => Err(UnknownVariant { kind: $kind, value: s.to_owned() }),
                }
            }
        }
    };
}

str_enum!(TenantRole, "tenant role", { Owner => "owner", Admin => "admin" });
str_enum!(TenantStatus, "tenant status", {
    Active => "active",
    Suspended => "suspended",
    Deleting => "deleting",
});

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tenant_id_and_agent_key_round_trip_through_display() {
        let t = TenantId::random();
        assert_eq!(t.to_string().parse::<TenantId>().unwrap(), t);
        let k = AgentKey::random();
        assert_eq!(k.to_string().parse::<AgentKey>().unwrap(), k);
        // Display is the lowercase hyphenated form.
        let s = "6f9619ff-8b86-d011-b42d-00c04fc964ff";
        assert_eq!(s.parse::<TenantId>().unwrap().to_string(), s);
        assert_eq!(
            "6F9619FF-8B86-D011-B42D-00C04FC964FF"
                .parse::<AgentKey>()
                .unwrap()
                .to_string(),
            s
        );
    }

    #[test]
    fn uuid_ids_reject_garbage() {
        for bad in ["", "abc", "../x", "6f9619ff-8b86-d011-b42d-00c04fc964fz"] {
            let err = bad.parse::<TenantId>().unwrap_err();
            assert_eq!(err.kind, "tenant id");
            assert!(bad.parse::<AgentKey>().is_err());
        }
    }

    #[test]
    fn uuid_ids_serialize_as_plain_strings() {
        let k: AgentKey = "6f9619ff-8b86-d011-b42d-00c04fc964ff".parse().unwrap();
        let json = serde_json::to_string(&k).unwrap();
        assert_eq!(json, "\"6f9619ff-8b86-d011-b42d-00c04fc964ff\"");
        assert_eq!(serde_json::from_str::<AgentKey>(&json).unwrap(), k);
    }

    #[test]
    fn derived_agent_keys_are_stable_and_scoped() {
        let a = AgentId::new("assistant").unwrap();
        let b = AgentId::new("assistant2").unwrap();
        let t1 = TenantId::from_u128(1);
        let t2 = TenantId::random();
        assert_eq!(AgentKey::derive(t1, &a), AgentKey::derive(t1, &a));
        assert_ne!(AgentKey::derive(t1, &a), AgentKey::derive(t1, &b));
        assert_ne!(AgentKey::derive(t1, &a), AgentKey::derive(t2, &a));
        let k = AgentKey::derive(t1, &a).0;
        assert_eq!(k.get_version_num(), 8);
        assert_eq!(k.get_variant(), uuid::Variant::RFC4122);
    }

    #[test]
    fn role_and_status_parse_and_display() {
        for role in [TenantRole::Owner, TenantRole::Admin] {
            assert_eq!(role.to_string().parse::<TenantRole>().unwrap(), role);
        }
        for status in [
            TenantStatus::Active,
            TenantStatus::Suspended,
            TenantStatus::Deleting,
        ] {
            assert_eq!(status.as_str().parse::<TenantStatus>().unwrap(), status);
        }
        assert_eq!(TenantRole::Owner.as_str(), "owner");
        assert_eq!(TenantStatus::Suspended.as_str(), "suspended");
        assert!("Owner".parse::<TenantRole>().is_err());
        assert!("member".parse::<TenantRole>().is_err());
        assert!("deleted".parse::<TenantStatus>().is_err());
        // serde uses the same lowercase names.
        assert_eq!(
            serde_json::to_string(&TenantStatus::Deleting).unwrap(),
            "\"deleting\""
        );
    }

    #[test]
    fn agent_id_accepts_valid_ids() {
        for id in ["a", "agent-a", "ops_bot2", "9lives"] {
            assert!(AgentId::new(id).is_ok(), "{id}");
        }
    }

    #[test]
    fn agent_id_rejects_invalid_ids() {
        for id in ["", "Agent", "-a", "a/b", "a b", "../x", &"a".repeat(64)] {
            assert!(AgentId::new(id).is_err(), "{id}");
        }
    }
}
