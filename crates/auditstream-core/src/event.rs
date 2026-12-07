//! Exported audit event record matching `spec/export.md` and `spec/schemas/event.schema.json`.

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{ActorSource, Op, RawJson, Source};

/// Initial `schema_version` value defined by Auditstream Specification 0.1.0.
pub const CURRENT_SCHEMA_VERSION: u16 = 1;

/// Exported audit event record containing the 15 normative fields in fixed `snake_case` order.
///
/// JSON columns (`record_id`, `before`, `after`, `actor`, `context`) are stored as [`RawJson`]
/// so `auditstream export` passes arbitrary-precision PostgreSQL `numeric` values and stored actor
/// payloads through byte-for-byte without rounding or rewriting.
///
/// Write an event with [`Event::write_json`]. The `Serialize` implementation goes through
/// `serde_json`'s `RawValue`, which refuses some stored values (see [`crate::json`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    /// Stable globally unique event identifier for downstream deduplication.
    pub event_id: Uuid,

    /// UTC timestamp when the row was recorded (serialized as RFC 3339 with microseconds).
    #[serde(with = "rfc3339_micros")]
    pub occurred_at: OffsetDateTime,

    /// Event origin (`db` or `app`).
    pub source: Source,

    /// Audited table schema name (`None` for `app` events).
    pub schema_name: Option<String>,

    /// Audited table name (`None` for `app` events).
    pub table_name: Option<String>,

    /// Database DML operation or application event action name.
    pub op: Op,

    /// Primary key JSON object (`None` for tables without a PK, `TRUNCATE`, or untargeted `app` events).
    pub record_id: Option<RawJson>,

    /// Pre-change row snapshot as raw JSON (`None` for `INSERT`, `TRUNCATE`, and `app` events).
    pub before: Option<RawJson>,

    /// Post-change row snapshot or `app` event data as raw JSON (`None` for `DELETE` and `TRUNCATE`).
    pub after: Option<RawJson>,

    /// Column names changed by an `UPDATE` (`None` for other operations).
    pub changed: Option<Vec<String>>,

    /// Resolved actor object as raw JSON (`None` if no actor was resolved or input was invalid).
    pub actor: Option<RawJson>,

    /// Resolved execution context object as raw JSON (`None` if absent).
    pub context: Option<RawJson>,

    /// Transport mechanism that resolved the actor (`None` if no actor was supplied).
    pub actor_source: Option<ActorSource>,

    /// PostgreSQL `session_user` that executed the statement.
    pub db_user: String,

    /// History record schema version (starts at `1`).
    pub schema_version: u16,
}

impl Event {
    /// Appends the event to `out` as one compact JSON object, with the 15 fields in spec order.
    ///
    /// The JSON fields are written verbatim. For every event that `serde_json` can serialize, the
    /// bytes equal `serde_json::to_vec(&event)`; unlike it, this also writes stored values whose
    /// keys `serde_json` reserves.
    ///
    /// # Errors
    ///
    /// Returns an error only if `serde_json` fails to write one of the scalar fields.
    pub fn write_json(&self, out: &mut Vec<u8>) -> Result<(), serde_json::Error> {
        out.extend_from_slice(br#"{"event_id":"#);
        serde_json::to_writer(&mut *out, &self.event_id)?;
        write_key(out, "occurred_at");
        rfc3339_micros::serialize(
            &self.occurred_at,
            &mut serde_json::Serializer::new(&mut *out),
        )?;
        write_field(out, "source", &self.source)?;
        write_field(out, "schema_name", &self.schema_name)?;
        write_field(out, "table_name", &self.table_name)?;
        write_field(out, "op", &self.op)?;
        write_raw_field(out, "record_id", self.record_id.as_ref());
        write_raw_field(out, "before", self.before.as_ref());
        write_raw_field(out, "after", self.after.as_ref());
        write_field(out, "changed", &self.changed)?;
        write_raw_field(out, "actor", self.actor.as_ref());
        write_raw_field(out, "context", self.context.as_ref());
        write_field(out, "actor_source", &self.actor_source)?;
        write_field(out, "db_user", &self.db_user)?;
        write_field(out, "schema_version", &self.schema_version)?;
        out.push(b'}');
        Ok(())
    }
}

/// Writes `,"key":`; every field but the first, `event_id`, follows another one.
fn write_key(out: &mut Vec<u8>, key: &str) {
    out.extend_from_slice(b",\"");
    out.extend_from_slice(key.as_bytes());
    out.extend_from_slice(b"\":");
}

fn write_field<T: Serialize + ?Sized>(
    out: &mut Vec<u8>,
    key: &str,
    value: &T,
) -> Result<(), serde_json::Error> {
    write_key(out, key);
    serde_json::to_writer(&mut *out, value)
}

fn write_raw_field(out: &mut Vec<u8>, key: &str, value: Option<&RawJson>) {
    write_key(out, key);
    out.extend_from_slice(value.map_or("null", RawJson::get).as_bytes());
}

mod rfc3339_micros {
    use serde::{Deserialize, Deserializer, Serializer, de};
    use time::format_description::well_known::Rfc3339;
    use time::{OffsetDateTime, UtcOffset};

    pub(super) fn serialize<S>(dt: &OffsetDateTime, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let utc = dt.to_offset(UtcOffset::UTC);
        let formatted = format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}Z",
            utc.year(),
            u8::from(utc.month()),
            utc.day(),
            utc.hour(),
            utc.minute(),
            utc.second(),
            utc.microsecond(),
        );
        serializer.serialize_str(&formatted)
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<OffsetDateTime, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        OffsetDateTime::parse(&raw, &Rfc3339)
            .map(|dt| dt.to_offset(UtcOffset::UTC))
            .map_err(de::Error::custom)
    }
}
