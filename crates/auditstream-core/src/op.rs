//! Operation, event source, and actor resolution source enums from spec 0.1.0.

use std::fmt;
use std::str::FromStr;

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::CoreError;

/// Maximum character length of an application event action (`spec/history-table.md`).
pub const MAX_ACTION_CHARS: usize = 64;

/// Origin of an audit event row (`auditstream.changes.source`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// Captured automatically by a database trigger.
    Db,
    /// Recorded explicitly via `auditstream.log_event()`.
    App,
}

/// Mechanism that produced the resolved actor (`auditstream.changes.actor_source`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorSource {
    /// Resolved from transaction-local `set_config('auditstream.actor', ..., true)`.
    SetConfig,
    /// Resolved from a trailing `/*auditstream='...'*/` SQL comment.
    Comment,
    /// Resolved from `request.jwt.claims` `sub`.
    Jwt,
    /// Present input was malformed, oversized, or failed decoding.
    Invalid,
}

/// Recorded operation (`auditstream.changes.op`).
///
/// Database DML operations map to [`Op::Insert`], [`Op::Update`], [`Op::Delete`], and
/// [`Op::Truncate`]; any other string represents an application event action recorded via
/// `auditstream.log_event()`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Op {
    /// Database `INSERT`.
    Insert,
    /// Database `UPDATE`.
    Update,
    /// Database `DELETE`.
    Delete,
    /// Database `TRUNCATE`.
    Truncate,
    /// Application event action name (for example `invoice.exported`).
    App(String),
}

impl Op {
    /// Constructs a validated application event action [`Op::App`].
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::NullByteInField`] if `action` contains a NUL character (`\0`),
    /// [`CoreError::EmptyAction`] if `action` is blank, [`CoreError::ActionTooLong`] if it
    /// exceeds 64 Unicode scalar values, [`CoreError::ReservedAction`] if it collides
    /// (case-insensitively) with `INSERT`, `UPDATE`, `DELETE`, or `TRUNCATE`, or
    /// [`CoreError::InvalidAction`] if it contains control characters or leading/trailing
    /// whitespace.
    pub fn app(action: impl Into<String>) -> Result<Self, CoreError> {
        let action = action.into();
        if action.contains('\0') {
            return Err(CoreError::NullByteInField { field: "action" });
        }
        if action.trim().is_empty() {
            return Err(CoreError::EmptyAction);
        }
        let char_len = action.chars().count();
        if char_len > MAX_ACTION_CHARS {
            return Err(CoreError::ActionTooLong {
                len: char_len,
                max: MAX_ACTION_CHARS,
            });
        }
        if matches!(
            action.trim().to_ascii_uppercase().as_str(),
            "INSERT" | "UPDATE" | "DELETE" | "TRUNCATE"
        ) {
            return Err(CoreError::ReservedAction { action });
        }
        if action.chars().any(char::is_control) {
            return Err(CoreError::InvalidAction {
                action,
                reason: "must not contain control characters",
            });
        }
        if action != action.trim() {
            return Err(CoreError::InvalidAction {
                action,
                reason: "must not have leading or trailing whitespace",
            });
        }
        Ok(Self::App(action))
    }

    /// Decodes an `op` value as stored in `auditstream.changes`, without the write-side rule of
    /// [`Op::app`].
    ///
    /// `INSERT`, `UPDATE`, `DELETE`, and `TRUNCATE` map to the DML variants; every other value,
    /// including actions that `log_event()` of an earlier release accepted and [`Op::app`] now
    /// rejects (leading or trailing whitespace, control characters, whitespace only, or a
    /// reserved name with padding), becomes [`Op::App`] exactly as stored, so readers never stop
    /// on a stored row (`spec/history-table.md`).
    #[must_use]
    pub fn from_stored(op: &str) -> Self {
        match op {
            "INSERT" => Self::Insert,
            "UPDATE" => Self::Update,
            "DELETE" => Self::Delete,
            "TRUNCATE" => Self::Truncate,
            other => Self::App(other.to_owned()),
        }
    }

    /// Returns `true` for an [`Op::App`] action that [`Op::app`] rejects, such as an action that
    /// `log_event()` of Auditstream 0.1.x recorded with leading or trailing whitespace or a
    /// control character.
    #[must_use]
    pub fn is_legacy_action(&self) -> bool {
        matches!(self, Self::App(action) if Self::app(action.as_str()).is_err())
    }

    /// Returns the wire string representation of this operation.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Insert => "INSERT",
            Self::Update => "UPDATE",
            Self::Delete => "DELETE",
            Self::Truncate => "TRUNCATE",
            Self::App(action) => action.as_str(),
        }
    }
}

impl fmt::Display for Op {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Op {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "INSERT" => Ok(Self::Insert),
            "UPDATE" => Ok(Self::Update),
            "DELETE" => Ok(Self::Delete),
            "TRUNCATE" => Ok(Self::Truncate),
            other => Self::app(other),
        }
    }
}

impl Serialize for Op {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

/// Deserializes an exported `op` value as [`Op::from_stored`] does, so every event that
/// `auditstream export` writes can be read back; only values containing NUL, which PostgreSQL
/// `text` cannot store, are rejected.
impl<'de> Deserialize<'de> for Op {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct OpVisitor;

        impl Visitor<'_> for OpVisitor {
            type Value = Op;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an operation string without NUL characters")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                if v.contains('\0') {
                    return Err(de::Error::custom(CoreError::NullByteInField {
                        field: "op",
                    }));
                }
                Ok(Op::from_stored(v))
            }
        }

        deserializer.deserialize_str(OpVisitor)
    }
}
