//! History schema DDL generator matching `spec/history-table.md`.
//!
//! Generates an ordered, deterministic sequence of single SQL statements that create the
//! database's owner role (see [`default_owner_role`]), move a previous owner's objects to it, the
//! audit schema, the monthly-partitioned `changes` table,
//! runtime partitions (DEFAULT + current UTC month + next 3 months), indexes (including
//! `changes_occurred_at_brin_idx` with `autosummarize = on`), `log_event()`, strict ACL
//! sanitization across tables, partitions, identity sequences, schema, and functions, grants
//! for application roles, LZ4 TOAST compression on `changes.(before, after)` when supported by
//! the server, leaf BRIN `autosummarize = on` reconciliation, and cleanup of any temporary
//! self-grant.
//!
//! No generated statement drops a role, schema, table, or owned object.

/// Default audit schema name from `spec/history-table.md`.
pub const DEFAULT_SCHEMA: &str = "auditstream";

/// Maximum UTF-8 byte length of a PostgreSQL identifier (`NAMEDATALEN - 1`).
pub const MAX_IDENTIFIER_BYTES: usize = 63;

/// Owner role name used by v0.1 for every database on a server. Upgrades move its objects to
/// the database's own owner role; it remains valid only as an explicit [`DdlOptions::owner_role`].
pub const V0_1_OWNER_ROLE: &str = "auditstream_owner";

/// Prefix of every derived per-database owner role name (see [`default_owner_role`]).
pub const OWNER_ROLE_PREFIX: &str = "auditstream_owner_";

/// Characters of the sanitized database name kept in a derived owner role name.
const OWNER_ROLE_SLUG_CHARS: usize = 32;

/// Lowercase hex digits of the database name's SHA-256 kept in a derived owner role name.
const OWNER_ROLE_HASH_CHARS: usize = 12;

/// Transaction-local setting holding the owner role resolved for the current database.
const OWNER_ROLE_SETTING: &str = "auditstream._owner_role";

/// Transaction-local setting recording how setup obtains the owner role: `new` when the role did
/// not exist at the adoption checks, `on` when setup adopts a role that exists but does not own
/// the audit schema yet (including a role another session created after the adoption checks), and
/// `off` when the owner role already owns the audit schema.
const OWNER_ADOPTED_SETTING: &str = "auditstream._owner_adopted";

/// SQL expression naming the owner role resolved by [`resolve_owner_role_sql`] for the
/// enclosing transaction.
pub(crate) const OWNER_ROLE_EXPR: &str = "pg_catalog.current_setting('auditstream._owner_role')";

/// Fixed 64-bit transaction advisory lock key (`"audstrow"` in ASCII) serializing owner role
/// creation across concurrent setup runs in one database.
const ROLE_LOCK_KEY: i64 = 0x6175_6473_7472_6f77;

/// Transaction-local PostgreSQL setting proving setup statements run inside one transaction.
pub(crate) const TX_GUARD_SETTING: &str = "auditstream._migration_tx";

/// Transaction-local PostgreSQL setting storing the caller's role before entering the owner role.
const PREV_ROLE_SETTING: &str = "auditstream._prev_role";

/// Validates an Auditstream schema name for CLI configuration and migration generation.
///
/// Enforces safe PostgreSQL identifier rules:
/// - non-empty and at most [`MAX_IDENTIFIER_BYTES`] (63) bytes, avoiding silent catalog truncation
/// - starts with an ASCII letter or underscore (`[A-Za-z_]`)
/// - remaining characters are ASCII letters, digits, or underscores (`[A-Za-z0-9_]`),
///   excluding `$`, quotes, whitespace, punctuation, and control characters
/// - does not start with PostgreSQL's reserved `pg_` system schema prefix (case-insensitive)
/// - is not PostgreSQL's built-in `information_schema` (case-insensitive)
///
/// # Errors
///
/// Returns a human-readable validation error message when `schema` violates any rule above.
pub fn validate_schema_name(schema: &str) -> Result<(), String> {
    if schema.is_empty() {
        return Err("audit schema name must not be empty".to_owned());
    }
    if schema.len() > MAX_IDENTIFIER_BYTES {
        return Err(format!(
            "audit schema name length {} exceeds PostgreSQL's {MAX_IDENTIFIER_BYTES}-byte identifier limit",
            schema.len()
        ));
    }
    let bytes = schema.as_bytes();
    if !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') {
        return Err(format!(
            "invalid audit schema name {schema:?}: must start with an ASCII letter or underscore"
        ));
    }
    if !bytes[1..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        return Err(format!(
            "invalid audit schema name {schema:?}: must contain only ASCII letters, digits, and underscores"
        ));
    }
    if schema
        .get(..3)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("pg_"))
    {
        return Err(format!(
            "invalid audit schema name {schema:?}: prefix `pg_` is reserved by PostgreSQL"
        ));
    }
    if schema.eq_ignore_ascii_case("information_schema") {
        return Err(format!(
            "invalid audit schema name {schema:?}: `information_schema` is reserved by PostgreSQL"
        ));
    }
    Ok(())
}

/// Validates an explicitly configured owner role name.
///
/// Accepts lowercase ASCII identifiers (`[a-z_][a-z0-9_]*`) of at most
/// [`MAX_IDENTIFIER_BYTES`] bytes that do not start with `pg_` and are not `public` or `none`,
/// so the name never needs quoting or case folding inside generated SQL.
///
/// # Errors
///
/// Returns a human-readable validation error message when `role` violates any rule above.
pub fn validate_owner_role_name(role: &str) -> Result<(), String> {
    let bytes = role.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= MAX_IDENTIFIER_BYTES
        && (bytes[0].is_ascii_lowercase() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
        && !role.starts_with("pg_")
        && !matches!(role, "public" | "none");
    if valid {
        Ok(())
    } else {
        Err(format!(
            "invalid owner role name {role:?}: use 1 to {MAX_IDENTIFIER_BYTES} lowercase ASCII letters, digits, or underscores, not starting with a digit or `pg_`"
        ))
    }
}

/// Derives the default owner role name for the database named `database`.
///
/// Role names are shared by every database on a PostgreSQL server, so the name combines
/// [`OWNER_ROLE_PREFIX`], the first 32 characters of the database name with ASCII letters
/// lowercased and every character other than `[a-z0-9_]` replaced by `_`, an underscore, and
/// the first 12 lowercase hex digits of the SHA-256 of the database name's UTF-8 bytes. The
/// result is at most 63 bytes, stays stable across dump and restore under the same database
/// name, and matches the name generated migrations derive on the server (see
/// [`default_owner_role_on_server`]).
///
/// ```
/// assert_eq!(
///     auditstream_pg::ddl::default_owner_role("postgres"),
///     "auditstream_owner_postgres_a942b37ccfaf"
/// );
/// ```
#[must_use]
pub fn default_owner_role(database: &str) -> String {
    use sha2::{Digest, Sha256};

    let slug: String = database
        .chars()
        .take(OWNER_ROLE_SLUG_CHARS)
        .map(|c| match c.to_ascii_lowercase() {
            lower @ ('a'..='z' | '0'..='9' | '_') => lower,
            _ => '_',
        })
        .collect();
    let hash = hex::encode(Sha256::digest(database.as_bytes()));
    format!(
        "{OWNER_ROLE_PREFIX}{slug}_{}",
        &hash[..OWNER_ROLE_HASH_CHARS]
    )
}

/// Returns a SQL expression computing [`default_owner_role`] from the SQL `text` expression
/// `database_expr`.
///
/// `database_expr` is interpolated as SQL, not quoted: pass only trusted expressions such as
/// `pg_catalog.current_database()::text` or a bind parameter placeholder (`$1::text`), never a
/// database name. Use [`default_owner_role_on_server`] to derive the name of a given database.
#[must_use]
pub(crate) fn default_owner_role_sql(database_expr: &str) -> String {
    format!(
        "('{OWNER_ROLE_PREFIX}' || pg_catalog.left(pg_catalog.regexp_replace(\
pg_catalog.translate(({database_expr}) COLLATE pg_catalog.\"C\", 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz'), \
'[^abcdefghijklmnopqrstuvwxyz0123456789_]', '_', 'g'), {OWNER_ROLE_SLUG_CHARS}) || '_' || \
pg_catalog.left(pg_catalog.encode(pg_catalog.sha256(pg_catalog.convert_to({database_expr}, 'UTF8')), 'hex'), {OWNER_ROLE_HASH_CHARS}))"
    )
}

/// Derives [`default_owner_role`] for the database named `database` on the server, with the
/// same SQL expression generated migrations evaluate, passing `database` as a bind parameter.
///
/// # Errors
///
/// Returns [`sqlx::Error`] if the query fails.
pub async fn default_owner_role_on_server<'e, E>(
    executor: E,
    database: &str,
) -> Result<String, sqlx::Error>
where
    E: sqlx::PgExecutor<'e>,
{
    let sql = format!("SELECT {}", default_owner_role_sql("$1::text"));
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(database)
        .fetch_one(executor)
        .await
}

/// Returns the owner role for the connected database: `owner_role` when configured, otherwise
/// the name derived from `current_database()` on the server (see [`default_owner_role`]).
///
/// # Errors
///
/// Returns [`sqlx::Error`] if the query fails.
pub async fn resolve_owner_role<'e, E>(
    executor: E,
    owner_role: Option<&str>,
) -> Result<String, sqlx::Error>
where
    E: sqlx::PgExecutor<'e>,
{
    if let Some(role) = owner_role {
        return Ok(role.to_owned());
    }
    let sql = format!(
        "SELECT {}",
        default_owner_role_sql("pg_catalog.current_database()::text")
    );
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .fetch_one(executor)
        .await
}

/// Resolves the owner role for the current database into a transaction-local setting read by
/// every later statement through [`OWNER_ROLE_EXPR`], and stops when that role already owns
/// objects in another database, because a migrator there could then rewrite this history.
pub(crate) fn resolve_owner_role_sql(owner_role: Option<&str>) -> String {
    let name = owner_role.map_or_else(
        || default_owner_role_sql("pg_catalog.current_database()::text"),
        quote_literal,
    );
    let other_database_check = other_database_check_sql();
    do_block(&format!(
        "DECLARE
  owner_name text := {name};
  other_db text;
  shared_obj boolean;
BEGIN
  PERFORM pg_catalog.set_config('{OWNER_ROLE_SETTING}', owner_name, true);
{other_database_check}
END"
    ))
}

/// PL/pgSQL statements (using the variables `owner_name text`, `other_db text` and
/// `shared_obj boolean`) that stop setup when the owner role owns objects in another database or
/// owns shared objects (a database or tablespace).
fn other_database_check_sql() -> &'static str {
    "  SELECT pg_catalog.string_agg(DISTINCT d.datname::text, ', ' ORDER BY d.datname::text),
         pg_catalog.bool_or(s.dbid = 0)
    INTO other_db, shared_obj
    FROM pg_catalog.pg_shdepend s
    JOIN pg_catalog.pg_roles r ON r.oid = s.refobjid
    LEFT JOIN pg_catalog.pg_database d ON d.oid = s.dbid
   WHERE s.refclassid = 'pg_catalog.pg_authid'::pg_catalog.regclass
     AND s.deptype = 'o'
     AND r.rolname = owner_name
     AND s.dbid <> (SELECT oid FROM pg_catalog.pg_database
                     WHERE datname = pg_catalog.current_database());
  IF shared_obj THEN
    RAISE EXCEPTION 'Auditstream owner role % owns shared objects (a database or tablespace)', owner_name
      USING ERRCODE = '42501',
            HINT = 'An owner role must own nothing outside its database. Set capture.owner_role to an unused role name, or have a superuser give those objects another owner.';
  END IF;
  IF other_db IS NOT NULL THEN
    RAISE EXCEPTION 'Auditstream owner role % already owns objects in database(s) %', owner_name, other_db
      USING ERRCODE = '42501',
            HINT = pg_catalog.format('Migrate %s with its own Auditstream migration, which gives it its own owner role, or drop it, if it is a copy of this database (CREATE DATABASE ... TEMPLATE, or a restore under another name). Otherwise set capture.owner_role to a role name no other database uses.', other_db);
  END IF;"
}

/// SQL `text[]` expression listing the roles trusted to hold memberships in an owner role that
/// setup adopts, besides the migration role itself and superusers: `migrator_roles` when
/// configured, otherwise the owner of the current database (the same default as
/// `auditstream verify`).
fn trusted_migrators_sql(migrator_roles: Option<&[String]>) -> String {
    match migrator_roles {
        Some(roles) => {
            let mut roles: Vec<&str> = roles.iter().map(String::as_str).collect();
            roles.sort_unstable();
            roles.dedup();
            let literals: Vec<String> = roles.into_iter().map(quote_literal).collect();
            format!("ARRAY[{}]::text[]", literals.join(", "))
        }
        None => "ARRAY(SELECT pg_catalog.pg_get_userbyid(d.datdba)::text \
FROM pg_catalog.pg_database d WHERE d.datname = pg_catalog.current_database())"
            .to_owned(),
    }
}

/// PL/pgSQL statements that stop setup before it hands its history to an owner role that
/// existed before the transaction, when anyone but the migration role, superusers and the trusted
/// migration roles could act as that role or when it is not a plain `NOLOGIN` role. On
/// PostgreSQL 15, where `verify` reports every member of the owner role, trusted migration roles
/// are not exempt either.
///
/// The derived owner role name is predictable, so another role on the server can create it first
/// and keep a membership in it. The row-movement state that sessions keep in their temporary
/// schemas (ADR-0011: temporary relations named `auditstream_move`, `auditstream_move_seq` and
/// `auditstream_move_tx`, created by `capture_move()` as the owner role) does not count as
/// owning objects: it exists whenever sessions moved rows under that role, also while a migration
/// adopts it again. Uses the variables `owner_name text`, `owner_oid oid`,
/// `schema_oid oid`, `trusted text[]`, `problem text`, `first_holder text` and `grant_hint text`.
#[allow(clippy::too_many_lines)]
fn adopted_owner_role_checks_sql(trusted: &str) -> String {
    format!(
        "  trusted := {trusted};
  SELECT pg_catalog.concat_ws(', ',
           CASE WHEN r.rolcanlogin THEN 'LOGIN' END,
           CASE WHEN r.rolsuper THEN 'SUPERUSER' END,
           CASE WHEN r.rolcreaterole THEN 'CREATEROLE' END,
           CASE WHEN r.rolcreatedb THEN 'CREATEDB' END,
           CASE WHEN r.rolreplication THEN 'REPLICATION' END,
           CASE WHEN r.rolbypassrls THEN 'BYPASSRLS' END)
    INTO problem
    FROM pg_catalog.pg_roles r
   WHERE r.oid = owner_oid;
  IF problem <> '' THEN
    RAISE EXCEPTION 'Auditstream owner role % already exists with attribute(s) %', owner_name, problem
      USING ERRCODE = '42501',
            HINT = 'An owner role must be a NOLOGIN role without other attributes. Set capture.owner_role to an unused role name, or have a superuser drop the existing role.';
  END IF;

  IF pg_catalog.current_setting('server_version_num')::int >= 160000 THEN
    SELECT pg_catalog.string_agg(h.entry, ', ' ORDER BY h.entry), pg_catalog.min(h.member_name)
      INTO problem, first_holder
      FROM (
        SELECT DISTINCT u.rolname::text AS member_name,
               pg_catalog.format('%s (%s)', u.rolname, pg_catalog.concat_ws(', ',
                 CASE WHEN m.admin_option THEN 'ADMIN' END,
                 CASE WHEN m.inherit_option THEN 'INHERIT' END,
                 CASE WHEN m.set_option THEN 'SET' END,
                 CASE WHEN NOT (m.admin_option OR m.inherit_option OR m.set_option) THEN 'MEMBER' END)) AS entry
          FROM pg_catalog.pg_auth_members m
          JOIN pg_catalog.pg_roles u ON u.oid = m.member
         WHERE m.roleid = owner_oid
           AND NOT u.rolsuper
           AND u.rolname <> current_user
           AND u.rolname::text <> ALL (trusted)
      ) h;
    grant_hint := pg_catalog.format(' and, unless %I already holds ADMIN OPTION on it, run GRANT %I TO %I WITH ADMIN TRUE, INHERIT FALSE, SET FALSE', current_user, owner_name, current_user);
  ELSE
    SELECT pg_catalog.string_agg(h.entry, ', ' ORDER BY h.entry), pg_catalog.min(h.member_name)
      INTO problem, first_holder
      FROM (
        SELECT DISTINCT u.rolname::text AS member_name,
               pg_catalog.format('%s (%s)', u.rolname,
                 CASE WHEN m.admin_option THEN 'MEMBER, ADMIN' ELSE 'MEMBER' END) AS entry
          FROM pg_catalog.pg_auth_members m
          JOIN pg_catalog.pg_roles u ON u.oid = m.member
         WHERE m.roleid = owner_oid
           AND NOT u.rolsuper
           AND u.rolname <> current_user
      ) h;
    grant_hint := '';
  END IF;
  IF problem IS NOT NULL THEN
    RAISE EXCEPTION 'Auditstream owner role % already exists and other roles hold memberships in it: %', owner_name, problem
      USING ERRCODE = '42501',
            DETAIL = 'Any role that can act as the owner role can change the history it owns.',
            HINT = pg_catalog.format('Have a superuser revoke those memberships (for example REVOKE %I FROM %I CASCADE)%s, list the roles you trust to run migrations in capture.migrator_roles, or set capture.owner_role to an unused role name.', owner_name, first_holder, grant_hint);
  END IF;

  SELECT pg_catalog.string_agg(DISTINCT pg_catalog.pg_get_userbyid(m.roleid)::text, ', '
           ORDER BY pg_catalog.pg_get_userbyid(m.roleid)::text)
    INTO problem
    FROM pg_catalog.pg_auth_members m
   WHERE m.member = owner_oid;
  IF problem IS NOT NULL THEN
    RAISE EXCEPTION 'Auditstream owner role % already exists and is a member of role(s) %', owner_name, problem
      USING ERRCODE = '42501',
            HINT = 'An owner role must not be a member of other roles. Have a superuser revoke those memberships, or set capture.owner_role to an unused role name.';
  END IF;

  SELECT pg_catalog.string_agg(i.type || ' ' || i.identity, ', ' ORDER BY i.type, i.identity)
    INTO problem
    FROM pg_catalog.pg_shdepend s
    CROSS JOIN LATERAL pg_catalog.pg_identify_object(s.classid, s.objid, s.objsubid) i
   WHERE s.refclassid = 'pg_catalog.pg_authid'::pg_catalog.regclass
     AND s.refobjid = owner_oid
     AND s.deptype = 'o'
     AND s.dbid = (SELECT oid FROM pg_catalog.pg_database
                    WHERE datname = pg_catalog.current_database())
     AND i.schema IS DISTINCT FROM (SELECT n.nspname::text FROM pg_catalog.pg_namespace n
                                     WHERE n.oid = schema_oid)
     AND NOT (s.classid = 'pg_catalog.pg_namespace'::pg_catalog.regclass
              AND s.objid IS NOT DISTINCT FROM schema_oid)
     AND NOT EXISTS (
       SELECT 1
         FROM pg_catalog.pg_class c
         JOIN pg_catalog.pg_namespace tn ON tn.oid = c.relnamespace
        WHERE s.classid = 'pg_catalog.pg_class'::pg_catalog.regclass
          AND c.oid = s.objid
          AND c.relpersistence = 't'
          AND tn.nspname ~ '^pg_temp_[0-9]+$'
          AND c.relname IN ('auditstream_move', 'auditstream_move_seq', 'auditstream_move_tx'));
  IF problem IS NOT NULL THEN
    RAISE EXCEPTION 'Auditstream owner role % already owns objects in this database: %', owner_name, problem
      USING ERRCODE = '42501',
            HINT = 'An owner role must own nothing but the audit schema. Set capture.owner_role to an unused role name, or have a superuser move those objects to another owner.';
  END IF;"
    )
}

/// Before any role or schema change, records whether setup adopts an owner role that already
/// exists but does not own the audit schema yet, and stops with `42501` when that role is unsafe
/// to adopt (see [`adopted_owner_role_checks_sql`]). A no-op for a new role and for re-runs in a
/// database whose audit schema the owner role already owns.
fn owner_role_adoption_sql(schema_lit: &str, migrator_roles: Option<&[String]>) -> String {
    let checks = adopted_owner_role_checks_sql(&trusted_migrators_sql(migrator_roles));
    do_block(&format!(
        "DECLARE
  owner_name text := {OWNER_ROLE_EXPR};
  owner_oid oid;
  schema_oid oid;
  schema_owner oid;
  trusted text[];
  problem text;
  first_holder text;
  grant_hint text;
BEGIN
  SELECT r.oid INTO owner_oid FROM pg_catalog.pg_roles r WHERE r.rolname = owner_name;
  SELECT n.oid, n.nspowner INTO schema_oid, schema_owner
    FROM pg_catalog.pg_namespace n
   WHERE n.nspname = {schema_lit};
  IF owner_oid IS NULL THEN
    PERFORM pg_catalog.set_config('{OWNER_ADOPTED_SETTING}', 'new', true);
    RETURN;
  END IF;
  IF schema_owner IS NOT DISTINCT FROM owner_oid THEN
    PERFORM pg_catalog.set_config('{OWNER_ADOPTED_SETTING}', 'off', true);
    RETURN;
  END IF;
  PERFORM pg_catalog.set_config('{OWNER_ADOPTED_SETTING}', 'on', true);
{checks}
END"
    ))
}

/// Repeats the owner role checks after setup created its objects, so a concurrent setup in
/// another database that adopts the same owner role (an explicit `capture.owner_role`) cannot slip
/// past the checks that ran before either transaction committed.
///
/// `COMMENT ON ROLE` (rewriting the role's current comment) takes a self-conflicting lock on the
/// role that lasts until commit, so concurrent setups with the same owner role run this block one
/// at a time; under `READ COMMITTED`, the checks after the lock then see the objects the other
/// setup committed. Only roles that may comment on the owner role keep the lock until commit:
/// superusers, and `CREATEROLE` roles (on PostgreSQL 16+ with `ADMIN OPTION` on it). For any other
/// migration role, the permission error rolls back the subtransaction and releases the lock, so
/// two such setups can still both commit (on PostgreSQL 16+ their `GRANT` on the owner role
/// serializes them; on PostgreSQL 15 nothing does, and `verify` reports the shared role).
fn owner_role_recheck_sql(schema_lit: &str, migrator_roles: Option<&[String]>) -> String {
    let other_database_check = other_database_check_sql();
    let checks = adopted_owner_role_checks_sql(&trusted_migrators_sql(migrator_roles));
    do_block(&format!(
        "DECLARE
  owner_name text := {OWNER_ROLE_EXPR};
  owner_oid oid;
  schema_oid oid;
  trusted text[];
  problem text;
  first_holder text;
  grant_hint text;
  other_db text;
  shared_obj boolean;
BEGIN
  SELECT r.oid INTO owner_oid FROM pg_catalog.pg_roles r WHERE r.rolname = owner_name;
  SELECT n.oid INTO schema_oid FROM pg_catalog.pg_namespace n WHERE n.nspname = {schema_lit};
  BEGIN
    EXECUTE pg_catalog.format('COMMENT ON ROLE %I IS %L', owner_name,
      pg_catalog.shobj_description(owner_oid, 'pg_authid'));
  EXCEPTION WHEN insufficient_privilege THEN
    NULL;
  END;
{other_database_check}
  IF pg_catalog.current_setting('{OWNER_ADOPTED_SETTING}', true) = 'on' THEN
{checks}
  END IF;
END"
    ))
}

/// Selects a PostgreSQL dollar-quote tag (`$tag$`) for `CREATE OR REPLACE FUNCTION` bodies
/// that does not appear anywhere inside any string in `avoids`.
pub(crate) fn dollar_tag_avoiding(avoids: &[&str]) -> String {
    let collides = |tag: &str| avoids.iter().any(|text| text.contains(tag));
    for candidate in [
        "$fn$",
        "$auditfn$",
        "$auditstream_fn$",
        "$asfn$",
        "$auditstream_body$",
        "$auditstream_fn_body$",
    ] {
        if !collides(candidate) {
            return candidate.to_owned();
        }
    }
    let mut suffix: u64 = 1;
    loop {
        let candidate = format!("$auditstream_fn_{suffix}$");
        if !collides(&candidate) {
            return candidate;
        }
        suffix = suffix.saturating_add(1);
    }
}

/// Name of the transaction-local setting that keeps the `search_path` a generated statement
/// sequence found, so [`restore_search_path_sql`] can put it back.
const SAVED_SEARCH_PATH_SETTING: &str = "auditstream._search_path";

/// First statement of every generated statement sequence: saves the session's `search_path` and
/// pins it to `pg_catalog, pg_temp` for the rest of the enclosing transaction, so no operator,
/// function or relation that another role created in a schema on the caller's `search_path` can
/// be bound by the statements that follow, which may run with superuser privileges. The block
/// itself calls only schema-qualified functions and uses no operator.
pub(crate) fn pin_search_path_sql() -> String {
    format!(
        "DO $$\n\
BEGIN\n  \
  PERFORM pg_catalog.set_config('{SAVED_SEARCH_PATH_SETTING}', pg_catalog.current_setting('search_path'), true);\n  \
  PERFORM pg_catalog.set_config('search_path', 'pg_catalog, pg_temp', true);\n\
END\n\
$$"
    )
}

/// Second statement of every generated statement sequence: stops the run unless the
/// `search_path` is pinned to `pg_catalog, pg_temp` (spaces ignored) when it runs.
///
/// The pin of [`pin_search_path_sql`] lasts only for its transaction. A runner that sends each
/// statement in its own transaction and does not stop on errors (`psql -f` without `-1` and
/// `ON_ERROR_STOP`, for example) would otherwise run the remaining statements under the caller's
/// `search_path`. When the pin is not in effect, the block first pins `search_path` for the rest
/// of the session, then warns, then ends the session: raising an error does not stop such a
/// runner, losing the connection does (non-interactive `psql` exits with status 2). It first
/// resets `role` for the session, so a `role` setting on the database or the runner's role (which
/// makes `current_user` a role that may not end the session user's session) cannot keep the
/// session alive: through a transaction-mode pooler, the remaining statements of such a runner
/// would otherwise reach other server sessions that are not pinned. Ending the session can still
/// fail (`EXECUTE` on `pg_terminate_backend` revoked from a non-superuser runner); the error is
/// then caught, which also undoes the role reset, so the session keeps the session-level pin and
/// the runner goes on only under it. A session whose own
/// `search_path` is already pinned (`PGOPTIONS='-c search_path=pg_catalog,pg_temp'`) passes. The
/// block runs under the caller's `search_path`, so it calls only schema-qualified functions and
/// uses no operator.
pub(crate) fn check_search_path_pinned_sql() -> String {
    "DO $$\n\
DECLARE\n  \
  caller_path pg_catalog.text := pg_catalog.current_setting('search_path');\n\
BEGIN\n  \
  IF NOT pg_catalog.texteq(pg_catalog.replace(caller_path, ' ', ''), 'pg_catalog,pg_temp') THEN\n    \
    PERFORM pg_catalog.set_config('search_path', 'pg_catalog, pg_temp', false);\n    \
    RAISE WARNING 'Auditstream setup is not running in one transaction: search_path was %, not pg_catalog, pg_temp; this session now uses pg_catalog, pg_temp and is being ended before any change', caller_path\n      \
      USING HINT = 'Run the generated statements in one transaction, for example with psql -1 -v ON_ERROR_STOP=1, Prisma Migrate or Drizzle''s migrator.';\n    \
    BEGIN\n      \
      PERFORM pg_catalog.set_config('role', 'none', false);\n      \
      PERFORM pg_catalog.pg_terminate_backend(pg_catalog.pg_backend_pid());\n    \
    EXCEPTION WHEN OTHERS THEN\n      \
      RAISE WARNING 'Auditstream could not end this session (%); its search_path stays pg_catalog, pg_temp, so the remaining statements run without the transaction but with the pinned search_path', SQLERRM;\n    \
    END;\n  \
  END IF;\n\
END\n\
$$"
    .to_owned()
}

/// Last statement of every generated statement sequence: restores the `search_path` that
/// [`pin_search_path_sql`] saved, so statements that a migration runner executes later in the
/// same transaction (for example Drizzle's next migration file) see the caller's `search_path`.
pub(crate) fn restore_search_path_sql() -> String {
    format!(
        "DO $$\n\
BEGIN\n  \
  PERFORM pg_catalog.set_config('search_path', pg_catalog.current_setting('{SAVED_SEARCH_PATH_SETTING}'), true);\n\
END\n\
$$"
    )
}

/// Marks the enclosing transaction for standalone [`generate`] and [`crate::triggers::generate`]
/// sequences so role self-grant setup rejects autocommit callers before mutating roles.
pub(crate) fn tx_begin_guard_sql() -> String {
    format!(
        "DO $$\n\
BEGIN\n  \
  PERFORM pg_catalog.set_config('{TX_GUARD_SETTING}', 'on', true);\n\
END\n\
$$"
    )
}

/// Switches `current_user` to the owner role for subsequent top-level DDL statements
/// within the enclosing transaction, saving the previous role in a transaction-local setting.
pub(crate) fn enter_owner_role_sql(owner_lit: &str) -> String {
    format!(
        "DO $$\n\
BEGIN\n  \
  PERFORM pg_catalog.set_config('{PREV_ROLE_SETTING}', current_user, true);\n  \
  EXECUTE pg_catalog.format('SET LOCAL ROLE %I', {owner_lit});\n\
END\n\
$$"
    )
}

/// Restores the role saved by [`enter_owner_role_sql`] without clobbering any prior session-level
/// `SET ROLE`.
pub(crate) fn restore_prev_role_sql() -> String {
    format!(
        "DO $$\n\
DECLARE\n  \
  prev_role text := pg_catalog.current_setting('{PREV_ROLE_SETTING}', true);\n\
BEGIN\n  \
  SET LOCAL ROLE NONE;\n  \
  IF prev_role IS NOT NULL AND prev_role <> '' AND prev_role <> current_user THEN\n    \
    EXECUTE pg_catalog.format('SET LOCAL ROLE %I', prev_role);\n  \
  END IF;\n  \
  PERFORM pg_catalog.set_config('{PREV_ROLE_SETTING}', '', true);\n\
END\n\
$$"
    )
}

/// Transaction-scoped role elevation setup shared by [`generate`] and [`crate::triggers::generate`].
///
/// Rejects autocommit callers via [`TX_GUARD_SETTING`], creates the owner role resolved by
/// [`resolve_owner_role_sql`] when `create_role` is `true` (clearing `createrole_self_grant` on
/// PG 16+ so creation never persists implicit `INHERIT`/`SET` membership), resolves the
/// deterministic `ADMIN` grantor role for explicit `GRANTED BY`, stops with an actionable error
/// when a non-superuser caller has no `ADMIN` path to an existing owner role on PG 16+, acquires
/// only `SET` (never `INHERIT`) on PG 16+, and records the exact temporary grant mode (`none`,
/// `self_row`, or `set`) in transaction-local GUCs so cleanup revokes only what this transaction
/// granted without disturbing pre-existing memberships or breaking `SET`-only / `NOINHERIT`
/// migrator roles.
#[allow(clippy::too_many_lines)]
pub(crate) fn role_grant_setup_sql(
    setting_name: &str,
    context_label: &str,
    create_role: bool,
) -> String {
    let owner_lit = OWNER_ROLE_EXPR;
    let grantor_setting = format!("{setting_name}_grantor");
    let prev_self_grant_decl = if create_role {
        "  prev_self_grant text;\n"
    } else {
        ""
    };
    // A role that another session commits after the adoption checks ran (`new`) is adopted
    // only after the final re-check, which then runs the adoption checks. A concurrent CREATE
    // ROLE of the same name fails with an actionable error instead of a unique violation.
    let create_clause = if create_role {
        format!(
            "  PERFORM pg_catalog.pg_advisory_xact_lock({ROLE_LOCK_KEY});
  IF NOT EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = {owner_lit}) THEN
    BEGIN
      IF pg_catalog.current_setting('server_version_num')::int >= 160000 THEN
        prev_self_grant := pg_catalog.current_setting('createrole_self_grant');
        PERFORM pg_catalog.set_config('createrole_self_grant', '', true);
        EXECUTE pg_catalog.format('CREATE ROLE %I NOLOGIN', {owner_lit});
        PERFORM pg_catalog.set_config('createrole_self_grant', prev_self_grant, true);
      ELSE
        EXECUTE pg_catalog.format('CREATE ROLE %I NOLOGIN', {owner_lit});
      END IF;
    EXCEPTION WHEN unique_violation OR duplicate_object THEN
      RAISE EXCEPTION 'Auditstream owner role % was created by another session while this migration ran', {owner_lit}
        USING ERRCODE = '42501',
              HINT = 'Run the migration again; it then checks who else holds the role. If another database uses the same capture.owner_role, set it to a role name no other database uses.';
    END;
  ELSIF pg_catalog.current_setting('{OWNER_ADOPTED_SETTING}', true) = 'new' THEN
    PERFORM pg_catalog.set_config('{OWNER_ADOPTED_SETTING}', 'on', true);
  END IF;
"
        )
    } else {
        String::new()
    };

    format!(
        "DO $$\n\
DECLARE\n  \
  grant_mode text := 'none';\n  \
  grantor_role text := '';\n  \
  grantor_oid oid;\n  \
  has_grantor_row boolean := false;\n\
{prev_self_grant_decl}\
BEGIN\n  \
  IF pg_catalog.current_setting('{TX_GUARD_SETTING}', true) IS DISTINCT FROM 'on' THEN\n    \
    RAISE EXCEPTION '{context_label} must run inside a single transaction'\n      \
      USING HINT = 'Wrap the generated statements in BEGIN; ... COMMIT; or use a transactional migrator.';\n  \
  END IF;\n\
{create_clause}  \
  IF pg_catalog.current_setting('server_version_num')::int >= 160000 THEN\n    \
    IF NOT pg_catalog.pg_has_role(current_user, {owner_lit}, 'SET') THEN\n      \
      SELECT m.member\n        \
        INTO grantor_oid\n        \
        FROM pg_catalog.pg_auth_members m\n        \
        JOIN pg_catalog.pg_roles r ON r.oid = m.roleid\n        \
        JOIN pg_catalog.pg_roles u ON u.rolname = current_user\n       \
       WHERE r.rolname = {owner_lit}\n         \
         AND m.admin_option\n         \
         AND (m.member = u.oid OR pg_catalog.pg_has_role(u.oid, m.member, 'USAGE'))\n       \
       ORDER BY (m.member = u.oid) DESC, m.member\n       \
       LIMIT 1;\n      \
      IF grantor_oid IS NULL THEN\n        \
        IF NOT EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = current_user AND rolsuper) THEN\n          \
          RAISE EXCEPTION 'Auditstream owner role % exists, but % holds no ADMIN OPTION on it', {owner_lit}, current_user\n            \
            USING ERRCODE = '42501',\n                  \
                  HINT = pg_catalog.format('Have a superuser run GRANT %I TO %I WITH ADMIN TRUE, INHERIT FALSE, SET FALSE, or set capture.owner_role to an unused role name.', {owner_lit}, current_user);\n        \
        END IF;\n        \
        EXECUTE pg_catalog.format(\n          \
          'GRANT %I TO %I WITH INHERIT FALSE, SET TRUE',\n          \
          {owner_lit},\n          \
          current_user\n        \
        );\n        \
        grant_mode := 'self_row';\n      \
      ELSE\n        \
        grantor_role := pg_catalog.pg_get_userbyid(grantor_oid)::text;\n        \
        SELECT EXISTS (\n          \
          SELECT 1\n            \
            FROM pg_catalog.pg_auth_members m\n            \
            JOIN pg_catalog.pg_roles r ON r.oid = m.roleid\n            \
            JOIN pg_catalog.pg_roles u ON u.oid = m.member\n           \
           WHERE r.rolname = {owner_lit}\n             \
             AND u.rolname = current_user\n             \
             AND m.grantor = grantor_oid\n        \
        ) INTO has_grantor_row;\n        \
        IF NOT has_grantor_row THEN\n          \
          EXECUTE pg_catalog.format(\n            \
            'GRANT %I TO %I WITH INHERIT FALSE, SET TRUE GRANTED BY %I',\n            \
            {owner_lit},\n            \
            current_user,\n            \
            grantor_role\n          \
          );\n          \
          grant_mode := 'self_row';\n        \
        ELSE\n          \
          EXECUTE pg_catalog.format(\n            \
            'GRANT %I TO %I WITH SET TRUE GRANTED BY %I',\n            \
            {owner_lit},\n            \
            current_user,\n            \
            grantor_role\n          \
          );\n          \
          grant_mode := 'set';\n        \
        END IF;\n      \
      END IF;\n    \
    END IF;\n  \
  ELSIF NOT pg_catalog.pg_has_role(current_user, {owner_lit}, 'MEMBER') THEN\n    \
    EXECUTE pg_catalog.format('GRANT %I TO %I', {owner_lit}, current_user);\n    \
    grant_mode := 'self_row';\n  \
  END IF;\n  \
  PERFORM pg_catalog.set_config('{setting_name}', grant_mode, true);\n  \
  PERFORM pg_catalog.set_config('{grantor_setting}', grantor_role, true);\n\
END\n\
$$"
    )
}

/// Revokes only the temporary membership or role option acquired by [`role_grant_setup_sql`].
pub(crate) fn role_grant_cleanup_sql(setting_name: &str) -> String {
    let owner_lit = OWNER_ROLE_EXPR;
    let grantor_setting = format!("{setting_name}_grantor");
    format!(
        "DO $$\n\
DECLARE\n  \
  grant_mode text := pg_catalog.current_setting('{setting_name}', true);\n  \
  grantor_role text := pg_catalog.current_setting('{grantor_setting}', true);\n  \
  granted_by text := '';\n\
BEGIN\n  \
  IF grantor_role IS NOT NULL AND grantor_role <> '' THEN\n    \
    granted_by := pg_catalog.format(' GRANTED BY %I', grantor_role);\n  \
  END IF;\n  \
  IF grant_mode = 'self_row' THEN\n    \
    EXECUTE pg_catalog.format('REVOKE %I FROM %I', {owner_lit}, current_user) || granted_by;\n  \
  ELSIF grant_mode = 'set' THEN\n    \
    EXECUTE pg_catalog.format('REVOKE SET OPTION FOR %I FROM %I', {owner_lit}, current_user) || granted_by;\n  \
  END IF;\n  \
  IF grant_mode IS NOT NULL AND grant_mode <> '' THEN\n    \
    PERFORM pg_catalog.set_config('{setting_name}', '', true);\n  \
  END IF;\n  \
  IF grantor_role IS NOT NULL AND grantor_role <> '' THEN\n    \
    PERFORM pg_catalog.set_config('{grantor_setting}', '', true);\n  \
  END IF;\n\
END\n\
$$"
    )
}

/// Configuration for [`generate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DdlOptions {
    /// Target schema name (defaults to [`DEFAULT_SCHEMA`], `"auditstream"`).
    pub schema: String,

    /// Application database roles granted `USAGE` on the schema, `SELECT` on `changes`,
    /// and `EXECUTE` on `log_event()`. Migrations revoke the privileges on these of every role
    /// other than the owner role, `app_roles`, `reader_roles` and the `USAGE` and `SELECT` of
    /// [`READER_ROLES`].
    pub app_roles: Vec<String>,

    /// Read-only database roles granted `USAGE` on the schema and `SELECT` on `changes`, and
    /// nothing on `log_event()` (a role also in `app_roles` gets the application privileges).
    pub reader_roles: Vec<String>,

    /// Owner role for this database's Auditstream objects. `None` (the default) derives the name
    /// from the database the statements run in ([`default_owner_role`]), so one migration file
    /// gives every database its own owner role.
    pub owner_role: Option<String>,

    /// Roles trusted to hold memberships in an owner role that already exists when setup first
    /// gives it the audit schema (usually the migration roles, as in `capture.migrator_roles`).
    /// `None` trusts the owner of the database. The role running the migration and superusers are
    /// always trusted; any other member stops setup.
    pub migrator_roles: Option<Vec<String>>,
}

impl Default for DdlOptions {
    fn default() -> Self {
        Self::new(DEFAULT_SCHEMA, Vec::new())
    }
}

impl DdlOptions {
    /// Creates [`DdlOptions`] with the given schema name and application roles.
    pub fn new(schema: impl Into<String>, app_roles: Vec<String>) -> Self {
        Self {
            schema: schema.into(),
            app_roles,
            reader_roles: Vec::new(),
            owner_role: None,
            migrator_roles: None,
        }
    }

    /// Grants `reader_roles` `USAGE` on the schema and `SELECT` on `changes` only.
    #[must_use]
    pub fn with_reader_roles(mut self, reader_roles: Vec<String>) -> Self {
        self.reader_roles = reader_roles;
        self
    }

    /// Uses `owner_role` (see [`validate_owner_role_name`]) instead of the derived owner role.
    #[must_use]
    pub fn with_owner_role(mut self, owner_role: impl Into<String>) -> Self {
        self.owner_role = Some(owner_role.into());
        self
    }

    /// Trusts exactly `migrator_roles` (instead of the database owner) to hold memberships in an
    /// existing owner role that setup adopts.
    #[must_use]
    pub fn with_migrator_roles(mut self, migrator_roles: Vec<String>) -> Self {
        self.migrator_roles = Some(migrator_roles);
        self
    }
}

/// Quotes a PostgreSQL identifier with double quotes, doubling embedded `"` characters.
pub fn quote_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

/// Quotes a PostgreSQL string literal with single quotes, doubling embedded `'` characters.
///
/// When `value` contains backslashes (`\`), emits a PostgreSQL `E'...'` escape string with
/// doubled `\` and `'` (matching PostgreSQL's own `quote_literal()`) so the literal remains safe
/// even if a session runs with `standard_conforming_strings = off`.
pub fn quote_literal(value: &str) -> String {
    if value.contains('\\') {
        format!("E'{}'", value.replace('\\', "\\\\").replace('\'', "''"))
    } else {
        format!("'{}'", value.replace('\'', "''"))
    }
}

/// Structured parts of [`generate`] so migration composers can interleave trigger statements
/// before enabling LZ4 TOAST compression, creating future monthly partitions, reconciling leaf
/// BRIN `autosummarize = on` options, and revoking the temporary self-grant.
pub(crate) struct GeneratedDdl {
    pub(crate) setup: Vec<String>,
    pub(crate) toast_compression: String,
    pub(crate) future_partitions: String,
    pub(crate) brin_autosummarize: String,
    pub(crate) record_index: String,
    pub(crate) history_definition: String,
    pub(crate) owner_recheck: String,
    pub(crate) role_cleanup: String,
}

/// Generates the ordered list of single SQL statements that initialize or idempotently
/// reconcile the Auditstream history schema.
///
/// Output is completely deterministic: monthly partitions (`changes_YYYY_MM` for the
/// current UTC month and the next three months, plus `changes_default`) are computed
/// inside PostgreSQL when the SQL executes rather than when `generate()` is called.
///
/// Callers MUST execute the returned statements sequentially inside a single transaction
/// (`BEGIN; ... COMMIT;`) so the temporary owner role self-grant is atomic and never
/// outlives a failed setup run. Autocommit execution is rejected before any role or schema DDL
/// executes.
///
/// When installing both the history schema (D2) and capture triggers (D3) together, prefer
/// [`crate::migrations::install_statements`] (for statement-by-statement transactional drivers)
/// or [`crate::migrations::render_install_sql`] (for `psql`) instead of manually stitching this
/// output with [`crate::triggers::generate`].
///
/// The statements before role cleanup enable `COMPRESSION lz4` on `before`/`after` (when the
/// PostgreSQL server supports LZ4), create the next three monthly partitions, ensure
/// `autosummarize = on` on `changes_default` and current/future leaf BRIN indexes, and create the
/// record lookup index (`changes_record_idx`). These
/// operations can lock `changes` until commit, so migrations run them after trigger statements to
/// preserve `audited_table -> changes` lock ordering.
pub fn generate(options: &DdlOptions) -> Vec<String> {
    let parts = generate_parts(options);
    let mut stmts = Vec::with_capacity(parts.setup.len() + 10);
    stmts.push(pin_search_path_sql());
    stmts.push(check_search_path_pinned_sql());
    stmts.push(tx_begin_guard_sql());
    stmts.extend(parts.setup);
    stmts.push(parts.toast_compression);
    stmts.push(parts.future_partitions);
    stmts.push(parts.brin_autosummarize);
    stmts.push(parts.record_index);
    stmts.push(parts.history_definition);
    stmts.push(parts.owner_recheck);
    stmts.push(parts.role_cleanup);
    stmts.push(restore_search_path_sql());
    stmts
}

pub(crate) fn generate_parts(options: &DdlOptions) -> GeneratedDdl {
    let schema_q = quote_ident(&options.schema);
    let schema_lit = quote_literal(&options.schema);
    let owner_lit = OWNER_ROLE_EXPR;
    let mut app_roles = options.app_roles.clone();
    app_roles.sort();
    app_roles.dedup();
    let mut reader_roles: Vec<String> = options
        .reader_roles
        .iter()
        .filter(|r| !app_roles.contains(r))
        .cloned()
        .collect();
    reader_roles.sort();
    reader_roles.dedup();

    let migrator_roles = options.migrator_roles.as_deref();

    let setup = vec![
        resolve_owner_role_sql(options.owner_role.as_deref()),
        owner_role_adoption_sql(&schema_lit, migrator_roles),
        role_grant_setup_sql(
            "auditstream._granted_self",
            "Auditstream DDL statements",
            true,
        ),
        hand_over_ownership_sql(&schema_lit, migrator_roles),
        do_block(&format!(
            "BEGIN\n  EXECUTE pg_catalog.format('CREATE SCHEMA IF NOT EXISTS %I AUTHORIZATION %I', {schema_lit}, {owner_lit});\nEND"
        )),
        reconcile_ddl_ownership_sql(&schema_lit, owner_lit),
        enter_owner_role_sql(owner_lit),
        changes_table_sql(&schema_q),
        partitions_sql(&schema_lit, owner_lit, 0, 0),
        // Named indexes: BRIN on occurred_at with autosummarize = on (so autovacuum summarizes
        // newly filled 128-page ranges without waiting for a table VACUUM) and B-tree on
        // (xact_id, id) for export cursor reads (PostgreSQL 15-19 has no BRIN operator class for
        // xid8). The record lookup index comes after the triggers (`record_index_sql`).
        history_index_sql(
            &schema_q,
            &schema_lit,
            "changes_occurred_at_brin_idx",
            "USING brin (occurred_at) WITH (autosummarize = on)",
        ),
        history_index_sql(
            &schema_q,
            &schema_lit,
            "changes_xact_id_idx",
            "(xact_id, id)",
        ),
        log_event_sql(&schema_q),
        harden_ddl_acls_sql(&schema_lit, &app_roles, &reader_roles),
        restore_prev_role_sql(),
    ];

    GeneratedDdl {
        setup,
        toast_compression: toast_compression_sql(&schema_lit, owner_lit),
        future_partitions: partitions_sql(&schema_lit, owner_lit, 1, 3),
        brin_autosummarize: brin_autosummarize_sql(&schema_lit, owner_lit),
        record_index: record_index_sql(&schema_q, &schema_lit, owner_lit),
        history_definition: history_definition_sql(&schema_lit, owner_lit),
        owner_recheck: owner_role_recheck_sql(&schema_lit, migrator_roles),
        role_cleanup: role_grant_cleanup_sql("auditstream._granted_self"),
    }
}

/// Returns a query listing every object in the schema whose OID is the SQL expression `ns_expr`
/// that Auditstream does not create, as rows of `object` (`<type> <identity>`, from
/// `pg_identify_object`) and `owner_name` (`NULL` for triggers and rules).
///
/// Auditstream creates `changes` and its partitions (`changes_default` and `changes_YYYY_MM`) with
/// their indexes, row types and identity sequence, and `capture()`, `capture_move()`,
/// `resolve_actor()`, and `log_event(text, jsonb, jsonb)`. Every other relation, type, routine, operator, operator class
/// or family, collation, conversion, text search object, statistics object or extension in the
/// schema is listed. `with_history_triggers_and_rules` also lists triggers and rules on the
/// history tables; `skip_helper_names` leaves out routines named like the three functions, whose
/// overloads `verify` reports on its own.
pub(crate) fn unexpected_objects_sql(
    ns_expr: &str,
    with_history_triggers_and_rules: bool,
    skip_helper_names: bool,
) -> String {
    use std::fmt::Write as _;

    let helpers = if skip_helper_names {
        "p.proname IN ('capture', 'capture_move', 'resolve_actor', 'log_event')".to_owned()
    } else {
        "(p.prokind = 'f' AND ((p.proname IN ('capture', 'capture_move', 'resolve_actor') AND p.pronargs = 0) \
         OR (p.proname = 'log_event' AND p.proargtypes = (ARRAY[\
         'pg_catalog.text'::pg_catalog.regtype::pg_catalog.oid, \
         'pg_catalog.jsonb'::pg_catalog.regtype::pg_catalog.oid, \
         'pg_catalog.jsonb'::pg_catalog.regtype::pg_catalog.oid])::pg_catalog.oidvector)))"
            .to_owned()
    };
    let history_triggers_and_rules = if with_history_triggers_and_rules {
        "
    UNION ALL
    SELECT 'pg_catalog.pg_trigger'::pg_catalog.regclass::pg_catalog.oid, t.oid
      FROM pg_catalog.pg_trigger t WHERE t.tgrelid IN (SELECT oid FROM own_tables)
    UNION ALL
    SELECT 'pg_catalog.pg_rewrite'::pg_catalog.regclass::pg_catalog.oid, r.oid
      FROM pg_catalog.pg_rewrite r WHERE r.ev_class IN (SELECT oid FROM own_tables)"
    } else {
        ""
    };
    let mut others = String::new();
    for (catalog, column) in [
        ("pg_operator", "oprnamespace"),
        ("pg_opclass", "opcnamespace"),
        ("pg_opfamily", "opfnamespace"),
        ("pg_collation", "collnamespace"),
        ("pg_conversion", "connamespace"),
        ("pg_ts_config", "cfgnamespace"),
        ("pg_ts_dict", "dictnamespace"),
        ("pg_ts_parser", "prsnamespace"),
        ("pg_ts_template", "tmplnamespace"),
        ("pg_statistic_ext", "stxnamespace"),
        ("pg_extension", "extnamespace"),
    ] {
        let _ = write!(
            others,
            "
    UNION ALL
    SELECT 'pg_catalog.{catalog}'::pg_catalog.regclass::pg_catalog.oid, x.oid
      FROM pg_catalog.{catalog} x WHERE x.{column} = {ns_expr}"
        );
    }
    format!(
        "WITH RECURSIVE history(relid) AS (
      SELECT c.oid FROM pg_catalog.pg_class c
       WHERE c.relnamespace = {ns_expr} AND c.relname = 'changes' AND c.relkind IN ('r', 'p')
      UNION
      SELECT i.inhrelid FROM history h JOIN pg_catalog.pg_inherits i ON i.inhparent = h.relid
    ),
    own_tables(oid) AS (
      SELECT c.oid FROM history h JOIN pg_catalog.pg_class c ON c.oid = h.relid
       WHERE c.relnamespace = {ns_expr}
         AND c.relkind IN ('r', 'p')
         AND (c.relname IN ('changes', 'changes_default')
              OR c.relname ~ '^changes_[0-9]{{4}}_[0-9]{{2}}$')
    ),
    own_relations(oid) AS (
      SELECT oid FROM own_tables
      UNION
      SELECT x.indexrelid FROM pg_catalog.pg_index x WHERE x.indrelid IN (SELECT oid FROM own_tables)
      UNION
      SELECT d.objid FROM pg_catalog.pg_depend d
       WHERE d.classid = 'pg_catalog.pg_class'::pg_catalog.regclass
         AND d.refclassid = 'pg_catalog.pg_class'::pg_catalog.regclass
         AND d.refobjid IN (SELECT oid FROM own_tables)
         AND d.deptype IN ('a', 'i')
    ),
    unexpected(classid, objid) AS (
    SELECT 'pg_catalog.pg_class'::pg_catalog.regclass::pg_catalog.oid, c.oid
      FROM pg_catalog.pg_class c
     WHERE c.relnamespace = {ns_expr} AND c.oid NOT IN (SELECT oid FROM own_relations)
    UNION ALL
    SELECT 'pg_catalog.pg_type'::pg_catalog.regclass::pg_catalog.oid, t.oid
      FROM pg_catalog.pg_type t
     WHERE t.typnamespace = {ns_expr}
       AND t.typrelid = 0
       AND t.typtype <> 'm'
       AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_type e WHERE e.typarray = t.oid)
    UNION ALL
    SELECT 'pg_catalog.pg_proc'::pg_catalog.regclass::pg_catalog.oid, p.oid
      FROM pg_catalog.pg_proc p
     WHERE p.pronamespace = {ns_expr} AND NOT {helpers}{others}{history_triggers_and_rules}
    )
    SELECT (i.type || ' ' || i.identity)::text AS object,
           (SELECT pg_catalog.pg_get_userbyid(sd.refobjid)::text
              FROM pg_catalog.pg_shdepend sd
             WHERE sd.classid = u.classid AND sd.objid = u.objid AND sd.objsubid = 0
               AND sd.deptype = 'o'
               AND sd.dbid = (SELECT oid FROM pg_catalog.pg_database
                               WHERE datname = pg_catalog.current_database())
             LIMIT 1) AS owner_name
      FROM unexpected u
      CROSS JOIN LATERAL pg_catalog.pg_identify_object(u.classid, u.objid, 0) i"
    )
}

/// Moves the audit schema and the objects Auditstream creates in it (`changes` and its partitions
/// with their indexes and identity sequence, `capture()`, `capture_move()`, `resolve_actor()`,
/// and `log_event(text, jsonb, jsonb)`) from a previous owner role (such as the v0.1 role
/// `auditstream_owner`, which may still serve other databases) to this database's owner role.
///
/// Before it changes anything, it stops with `55000` when the schema holds any other object (see
/// [`unexpected_objects_sql`]), a trigger or rule on the history tables, or when the previous role
/// owns large objects in the database (which belong to no schema). It revokes privileges
/// on the schema and its objects held by roles that a member of the previous role other than the
/// caller, superusers and the trusted migration roles can act as, and drops the default privileges
/// the previous role has in the schema. Runs as the caller, borrowing the previous owner's privileges through a temporary
/// `INHERIT` grant on PG 16+ (plain membership on PG 15) revoked before the block ends. Rows,
/// grants to application roles, and the previous role itself stay intact. Audited tables are
/// locked before the history tables to keep the `audited_table -> changes` lock order. A no-op
/// when the schema is missing or already owned by the owner role or by the caller.
#[allow(clippy::too_many_lines)]
fn hand_over_ownership_sql(schema_lit: &str, migrator_roles: Option<&[String]>) -> String {
    let unexpected_objects = unexpected_objects_sql("schema_oid", true, false);
    let trusted = trusted_migrators_sql(migrator_roles);
    do_block(&format!(
        "DECLARE
  new_owner text := {OWNER_ROLE_EXPR};
  caller name := current_user;
  schema_oid oid;
  old_owner_oid oid;
  old_owner name;
  grantor_oid oid;
  grantor_role name;
  grant_mode text := 'none';
  lock_schema name;
  lock_table name;
  obj record;
  leftover text;
  extra_objects text;
BEGIN
  SELECT n.oid, n.nspowner, r.rolname
    INTO schema_oid, old_owner_oid, old_owner
    FROM pg_catalog.pg_namespace n
    JOIN pg_catalog.pg_roles r ON r.oid = n.nspowner
   WHERE n.nspname = {schema_lit};
  IF schema_oid IS NULL OR old_owner = new_owner OR old_owner = caller THEN
    RETURN;
  END IF;

  IF NOT pg_catalog.pg_has_role(caller, old_owner_oid, 'USAGE') THEN
    IF pg_catalog.current_setting('server_version_num')::int >= 160000 THEN
      SELECT m.member
        INTO grantor_oid
        FROM pg_catalog.pg_auth_members m
        JOIN pg_catalog.pg_roles u ON u.rolname = caller
       WHERE m.roleid = old_owner_oid
         AND m.admin_option
         AND (m.member = u.oid OR pg_catalog.pg_has_role(u.oid, m.member, 'USAGE'))
       ORDER BY (m.member = u.oid) DESC, m.member
       LIMIT 1;
      IF grantor_oid IS NULL THEN
        RAISE EXCEPTION 'Auditstream cannot move schema % from role % to role %', {schema_lit}, old_owner, new_owner
          USING ERRCODE = '42501',
                HINT = pg_catalog.format('Run the migration as a role with ADMIN OPTION on %I, or have a superuser run GRANT %I TO %I WITH ADMIN TRUE, INHERIT FALSE, SET FALSE first.', old_owner, old_owner, caller);
      END IF;
      grantor_role := pg_catalog.pg_get_userbyid(grantor_oid);
      IF EXISTS (
        SELECT 1
          FROM pg_catalog.pg_auth_members m
          JOIN pg_catalog.pg_roles u ON u.oid = m.member
         WHERE m.roleid = old_owner_oid
           AND u.rolname = caller
           AND m.grantor = grantor_oid
      ) THEN
        EXECUTE pg_catalog.format('GRANT %I TO %I WITH INHERIT TRUE GRANTED BY %I', old_owner, caller, grantor_role);
        grant_mode := 'inherit';
      ELSE
        EXECUTE pg_catalog.format('GRANT %I TO %I WITH INHERIT TRUE, SET FALSE GRANTED BY %I', old_owner, caller, grantor_role);
        grant_mode := 'self_row';
      END IF;
    ELSIF NOT pg_catalog.pg_has_role(caller, old_owner_oid, 'MEMBER') THEN
      EXECUTE pg_catalog.format('GRANT %I TO %I', old_owner, caller);
      grant_mode := 'self_row';
    END IF;
    IF NOT pg_catalog.pg_has_role(caller, old_owner_oid, 'USAGE') THEN
      RAISE EXCEPTION 'Auditstream cannot act as role % to move schema % to role %', old_owner, {schema_lit}, new_owner
        USING ERRCODE = '42501',
              HINT = 'Run the migration as a superuser or as a role with the INHERIT attribute.';
    END IF;
  END IF;

  FOR lock_schema, lock_table IN
    SELECT DISTINCT n.nspname, c.relname
      FROM pg_catalog.pg_trigger t
      JOIN pg_catalog.pg_proc p ON p.oid = t.tgfoid
      JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid
      JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
     WHERE p.pronamespace = schema_oid
       AND p.proname IN ('capture', 'capture_move')
       AND NOT c.relispartition
     ORDER BY 1, 2
  LOOP
    EXECUTE pg_catalog.format('LOCK TABLE %I.%I IN SHARE ROW EXCLUSIVE MODE', lock_schema, lock_table);
  END LOOP;

  -- Hand over only the objects Auditstream creates; stop before changing anything if the schema
  -- holds others.
  SELECT pg_catalog.string_agg(x.object, ', ' ORDER BY x.object)
    INTO extra_objects
    FROM ({unexpected_objects}) AS x(object, owner_name);
  IF extra_objects IS NOT NULL THEN
    RAISE EXCEPTION 'Auditstream cannot hand over schema % from role % to role %: it contains objects Auditstream does not create: %', {schema_lit}, old_owner, new_owner, extra_objects
      USING ERRCODE = '55000',
            HINT = pg_catalog.format('Inspect those objects, then drop them or move them out of schema %I (ALTER ... SET SCHEMA), and run the migration again.', {schema_lit});
  END IF;
  -- Large objects belong to no schema, so the check above does not see them. Auditstream creates
  -- none and neither moves nor drops them.
  SELECT pg_catalog.string_agg(l.oid::text, ', ' ORDER BY l.oid)
    INTO extra_objects
    FROM pg_catalog.pg_largeobject_metadata l
   WHERE l.lomowner = old_owner_oid;
  IF extra_objects IS NOT NULL THEN
    RAISE EXCEPTION 'Auditstream cannot hand over schema % from role % to role %: role % owns large objects in this database: %', {schema_lit}, old_owner, new_owner, old_owner, extra_objects
      USING ERRCODE = '55000',
            HINT = 'Auditstream does not create large objects. Inspect them, then remove them (SELECT lo_unlink(<oid>)) or give them another owner (ALTER LARGE OBJECT <oid> OWNER TO <role>), and run the migration again.';
  END IF;

  -- Revoke privileges on the schema and its objects held by roles that members of the previous
  -- role, other than the migration role, superusers and the trusted migration roles, can act as.
  -- Grants to other roles (such as application roles) stay.
  FOR obj IN
    WITH RECURSIVE untrusted(member) AS (
      SELECT m.member
        FROM pg_catalog.pg_auth_members m
        JOIN pg_catalog.pg_roles u ON u.oid = m.member
       WHERE m.roleid = old_owner_oid
         AND NOT u.rolsuper
         AND u.rolname <> caller
         AND u.rolname::text <> ALL ({trusted})
    ),
    reachable(role_oid) AS (
      SELECT member FROM untrusted
      UNION
      SELECT m.roleid
        FROM reachable r
        JOIN pg_catalog.pg_auth_members m ON m.member = r.role_oid
    ),
    acls(kind, target, grantee) AS (
      SELECT 'SCHEMA', pg_catalog.format('%I', n.nspname), a.grantee
        FROM pg_catalog.pg_namespace n
        CROSS JOIN LATERAL pg_catalog.aclexplode(n.nspacl) AS a
       WHERE n.oid = schema_oid
      UNION
      SELECT CASE WHEN c.relkind = 'S' THEN 'SEQUENCE' ELSE 'TABLE' END,
             pg_catalog.format('%I.%I', {schema_lit}, c.relname), a.grantee
        FROM pg_catalog.pg_class c
        CROSS JOIN LATERAL pg_catalog.aclexplode(c.relacl) AS a
       WHERE c.relnamespace = schema_oid
         AND c.relkind IN ('r', 'p', 'S')
      UNION
      SELECT CASE WHEN c.relkind = 'S' THEN 'SEQUENCE' ELSE 'TABLE' END,
             pg_catalog.format('%I.%I', {schema_lit}, c.relname), a.grantee
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_attribute att
          ON att.attrelid = c.oid AND att.attnum > 0 AND NOT att.attisdropped AND att.attacl IS NOT NULL
        CROSS JOIN LATERAL pg_catalog.aclexplode(att.attacl) AS a
       WHERE c.relnamespace = schema_oid
         AND c.relkind IN ('r', 'p')
      UNION
      SELECT 'FUNCTION',
             pg_catalog.format('%I.%I(%s)', {schema_lit}, p.proname,
               pg_catalog.pg_get_function_identity_arguments(p.oid)), a.grantee
        FROM pg_catalog.pg_proc p
        CROSS JOIN LATERAL pg_catalog.aclexplode(p.proacl) AS a
       WHERE p.pronamespace = schema_oid
    )
    SELECT DISTINCT acls.kind, acls.target, pg_catalog.pg_get_userbyid(acls.grantee) AS grantee
      FROM acls
     WHERE acls.grantee IN (SELECT role_oid FROM reachable)
       AND acls.grantee <> old_owner_oid
     ORDER BY 1, 2, 3
  LOOP
    EXECUTE pg_catalog.format('REVOKE ALL ON %s %s FROM %I CASCADE', obj.kind, obj.target, obj.grantee);
  END LOOP;

  -- Auditstream sets no default privileges; drop those the previous role has in the schema.
  FOR obj IN
    SELECT CASE d.defaclobjtype
             WHEN 'r' THEN 'TABLES' WHEN 'S' THEN 'SEQUENCES' WHEN 'f' THEN 'FUNCTIONS'
             WHEN 'T' THEN 'TYPES' ELSE NULL
           END AS kind,
           CASE WHEN a.grantee = 0 THEN 'PUBLIC'
                ELSE pg_catalog.quote_ident(pg_catalog.pg_get_userbyid(a.grantee)::text) END AS grantee
      FROM pg_catalog.pg_default_acl d
      CROSS JOIN LATERAL pg_catalog.aclexplode(d.defaclacl) AS a
     WHERE d.defaclrole = old_owner_oid
       AND d.defaclnamespace = schema_oid
     ORDER BY 1, 2
  LOOP
    IF obj.kind IS NOT NULL THEN
      EXECUTE pg_catalog.format('ALTER DEFAULT PRIVILEGES FOR ROLE %I IN SCHEMA %I REVOKE ALL ON %s FROM %s',
        old_owner, {schema_lit}, obj.kind, obj.grantee);
    END IF;
  END LOOP;

  -- The new owner needs CREATE on the schema to take over its objects, and the caller keeps USAGE
  -- through the previous owner until the schema itself moves last.
  EXECUTE pg_catalog.format('GRANT CREATE ON SCHEMA %I TO %I', {schema_lit}, new_owner);
  FOR obj IN
    SELECT 1 AS step, 'TABLE' AS kind, pg_catalog.format('%I.%I', {schema_lit}, c.relname) AS target
      FROM pg_catalog.pg_class c
     WHERE c.relnamespace = schema_oid
       AND c.relowner = old_owner_oid
       AND c.relkind IN ('r', 'p')
    UNION ALL
    SELECT 2, 'FUNCTION',
           pg_catalog.format('%I.%I(%s)', {schema_lit}, p.proname,
             pg_catalog.pg_get_function_identity_arguments(p.oid))
      FROM pg_catalog.pg_proc p
     WHERE p.pronamespace = schema_oid
       AND p.proowner = old_owner_oid
     ORDER BY 1, 3
  LOOP
    EXECUTE pg_catalog.format('ALTER %s %s OWNER TO %I', obj.kind, obj.target, new_owner);
  END LOOP;

  -- Nothing in the schema may stay with a role that can serve other databases.
  SELECT pg_catalog.string_agg(i.type || ' ' || i.identity, ', ' ORDER BY i.type, i.identity)
    INTO leftover
    FROM pg_catalog.pg_shdepend s
    CROSS JOIN LATERAL pg_catalog.pg_identify_object(s.classid, s.objid, s.objsubid) i
   WHERE s.refclassid = 'pg_catalog.pg_authid'::pg_catalog.regclass
     AND s.refobjid = old_owner_oid
     AND s.deptype = 'o'
     AND s.dbid = (SELECT oid FROM pg_catalog.pg_database
                    WHERE datname = pg_catalog.current_database())
     AND i.schema = {schema_lit};
  IF leftover IS NOT NULL THEN
    RAISE EXCEPTION 'Auditstream cannot move % in schema % from role % to role %', leftover, {schema_lit}, old_owner, new_owner
      USING ERRCODE = '55000',
            HINT = pg_catalog.format('Drop those objects or move them out of schema %I (ALTER ... SET SCHEMA), then run the migration again.', {schema_lit});
  END IF;
  EXECUTE pg_catalog.format('ALTER SCHEMA %I OWNER TO %I', {schema_lit}, new_owner);

  IF grant_mode = 'inherit' THEN
    EXECUTE pg_catalog.format('REVOKE INHERIT OPTION FOR %I FROM %I GRANTED BY %I', old_owner, caller, grantor_role);
  ELSIF grant_mode = 'self_row' AND grantor_role IS NOT NULL THEN
    EXECUTE pg_catalog.format('REVOKE %I FROM %I GRANTED BY %I', old_owner, caller, grantor_role);
  ELSIF grant_mode = 'self_row' THEN
    EXECUTE pg_catalog.format('REVOKE %I FROM %I', old_owner, caller);
  END IF;
END"
    ))
}

/// Reconciles pre-existing ownership of the audit schema, `changes` (which cascades to owned
/// identity sequences), all attached child partitions, and `log_event()` as the caller role
/// *before* switching to `SET LOCAL ROLE` the owner role.
#[allow(clippy::too_many_lines)]
fn reconcile_ddl_ownership_sql(schema_lit: &str, owner_lit: &str) -> String {
    do_block(&format!(
        "DECLARE
  caller name := current_user;
  obj_schema name;
  obj_name name;
  fn_oid oid;
  need_reconcile boolean := false;
  granted_schema_usage boolean := false;
BEGIN
  IF EXISTS (
    SELECT 1 FROM pg_catalog.pg_namespace
     WHERE nspname = {schema_lit}
       AND nspowner OPERATOR(pg_catalog.<>) {owner_lit}::pg_catalog.regrole::pg_catalog.oid
  ) THEN
    EXECUTE pg_catalog.format('ALTER SCHEMA %I OWNER TO %I', {schema_lit}, {owner_lit});
  END IF;

  SELECT EXISTS (
    WITH RECURSIVE tree(relid) AS (
      SELECT c.oid
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
       WHERE n.nspname = {schema_lit}
         AND c.relname = 'changes'
         AND c.relkind IN ('r', 'p')
      UNION ALL
      SELECT i.inhrelid
        FROM tree
        JOIN pg_catalog.pg_inherits i ON i.inhparent = tree.relid
    )
    SELECT 1
      FROM tree
      JOIN pg_catalog.pg_class c ON c.oid = tree.relid
     WHERE c.relowner OPERATOR(pg_catalog.<>) {owner_lit}::pg_catalog.regrole::pg_catalog.oid
  ) OR EXISTS (
    SELECT 1
      FROM pg_catalog.pg_proc p
      JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
     WHERE n.nspname = {schema_lit}
       AND p.proname = 'log_event'
       AND p.prokind = 'f'
       AND p.pronargs = 3
       AND p.proargtypes = (ARRAY[
         'pg_catalog.text'::pg_catalog.regtype::pg_catalog.oid,
         'pg_catalog.jsonb'::pg_catalog.regtype::pg_catalog.oid,
         'pg_catalog.jsonb'::pg_catalog.regtype::pg_catalog.oid
       ])::pg_catalog.oidvector
       AND p.proowner OPERATOR(pg_catalog.<>) {owner_lit}::pg_catalog.regrole::pg_catalog.oid
  ) INTO need_reconcile;

  IF NOT need_reconcile THEN
    RETURN;
  END IF;

  IF NOT pg_catalog.pg_has_role(caller, {owner_lit}, 'USAGE') THEN
    IF NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_namespace n
      CROSS JOIN LATERAL pg_catalog.aclexplode(
        COALESCE(n.nspacl, pg_catalog.acldefault('n', n.nspowner))
      ) AS a
       WHERE n.nspname = {schema_lit}
         AND a.grantee <> 0
         AND pg_catalog.pg_get_userbyid(a.grantee)::text = caller::text
         AND a.privilege_type = 'USAGE'
    ) THEN
      EXECUTE pg_catalog.format('SET LOCAL ROLE %I', {owner_lit});
      EXECUTE pg_catalog.format('GRANT USAGE ON SCHEMA %I TO %I', {schema_lit}, caller);
      SET LOCAL ROLE NONE;
      IF caller <> current_user THEN
        EXECUTE pg_catalog.format('SET LOCAL ROLE %I', caller);
      END IF;
      granted_schema_usage := true;
    END IF;
  END IF;

  FOR obj_schema, obj_name IN
    WITH RECURSIVE tree(relid) AS (
      SELECT c.oid
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
       WHERE n.nspname = {schema_lit}
         AND c.relname = 'changes'
         AND c.relkind IN ('r', 'p')
      UNION ALL
      SELECT i.inhrelid
        FROM tree
        JOIN pg_catalog.pg_inherits i ON i.inhparent = tree.relid
    )
    SELECT cn.nspname, c.relname
      FROM tree
      JOIN pg_catalog.pg_class c ON c.oid = tree.relid
      JOIN pg_catalog.pg_namespace cn ON cn.oid = c.relnamespace
     WHERE c.relowner OPERATOR(pg_catalog.<>) {owner_lit}::pg_catalog.regrole::pg_catalog.oid
     ORDER BY cn.nspname, c.relname
  LOOP
    EXECUTE pg_catalog.format('ALTER TABLE %I.%I OWNER TO %I', obj_schema, obj_name, {owner_lit});
  END LOOP;

  SELECT p.oid INTO fn_oid
    FROM pg_catalog.pg_proc p
    JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
   WHERE n.nspname = {schema_lit}
     AND p.proname = 'log_event'
     AND p.prokind = 'f'
     AND p.pronargs = 3
     AND p.proargtypes = (ARRAY[
       'pg_catalog.text'::pg_catalog.regtype::pg_catalog.oid,
       'pg_catalog.jsonb'::pg_catalog.regtype::pg_catalog.oid,
       'pg_catalog.jsonb'::pg_catalog.regtype::pg_catalog.oid
     ])::pg_catalog.oidvector;
  IF fn_oid IS NOT NULL AND EXISTS (
    SELECT 1 FROM pg_catalog.pg_proc
     WHERE oid = fn_oid AND proowner OPERATOR(pg_catalog.<>) {owner_lit}::pg_catalog.regrole::pg_catalog.oid
  ) THEN
    EXECUTE pg_catalog.format('ALTER FUNCTION %I.log_event(text, jsonb, jsonb) OWNER TO %I', {schema_lit}, {owner_lit});
  END IF;

  IF granted_schema_usage THEN
    EXECUTE pg_catalog.format('SET LOCAL ROLE %I', {owner_lit});
    EXECUTE pg_catalog.format('REVOKE USAGE ON SCHEMA %I FROM %I', {schema_lit}, caller);
    SET LOCAL ROLE NONE;
    IF caller <> current_user THEN
      EXECUTE pg_catalog.format('SET LOCAL ROLE %I', caller);
    END IF;
  END IF;
END"
    ))
}

/// One column of `{schema}.changes` as [`changes_table_sql`] creates it.
pub(crate) struct HistoryColumn {
    pub(crate) name: &'static str,
    /// The type as `pg_catalog.format_type` renders it.
    pub(crate) type_name: &'static str,
    pub(crate) not_null: bool,
    /// The `DEFAULT` as `pg_get_expr` renders it with `search_path = pg_catalog, pg_temp`.
    pub(crate) default_expr: Option<&'static str>,
    /// The `DEFAULT` as SQL.
    pub(crate) default_sql: Option<&'static str>,
}

const fn column(
    name: &'static str,
    type_name: &'static str,
    not_null: bool,
    default: Option<(&'static str, &'static str)>,
) -> HistoryColumn {
    let (default_expr, default_sql) = match default {
        Some((expr, sql)) => (Some(expr), Some(sql)),
        None => (None, None),
    };
    HistoryColumn {
        name,
        type_name,
        not_null,
        default_expr,
        default_sql,
    }
}

/// The columns of `{schema}.changes`, in order.
pub(crate) const HISTORY_COLUMNS: &[HistoryColumn] = &[
    column("id", "bigint", true, None),
    column(
        "event_id",
        "uuid",
        true,
        Some(("gen_random_uuid()", "pg_catalog.gen_random_uuid()")),
    ),
    column(
        "occurred_at",
        "timestamp with time zone",
        true,
        Some(("clock_timestamp()", "pg_catalog.clock_timestamp()")),
    ),
    column(
        "xact_id",
        "xid8",
        true,
        Some(("pg_current_xact_id()", "pg_catalog.pg_current_xact_id()")),
    ),
    column("source", "text", true, Some(("'db'::text", "'db'::text"))),
    column("schema_name", "text", false, None),
    column("table_name", "text", false, None),
    column("table_oid", "oid", false, None),
    column("op", "text", true, None),
    column("record_id", "jsonb", false, None),
    column("before", "jsonb", false, None),
    column("after", "jsonb", false, None),
    column("changed", "text[]", false, None),
    column("actor", "jsonb", false, None),
    column("context", "jsonb", false, None),
    column("actor_source", "text", false, None),
    column(
        "db_user",
        "text",
        true,
        Some(("SESSION_USER", "SESSION_USER")),
    ),
    column("schema_version", "smallint", true, Some(("1", "1"))),
];

/// A `CHECK` constraint of `{schema}.changes`: name, `pg_get_constraintdef` output, and SQL.
pub(crate) const HISTORY_CHECKS: &[(&str, &str, &str)] = &[
    (
        "changes_source_check",
        "CHECK ((source = ANY (ARRAY['db'::text, 'app'::text])))",
        "CHECK (source OPERATOR(pg_catalog.=) ANY (ARRAY['db', 'app']))",
    ),
    (
        "changes_actor_source_check",
        "CHECK (((actor_source IS NULL) OR (actor_source = ANY (ARRAY['set_config'::text, 'comment'::text, 'jwt'::text, 'invalid'::text]))))",
        "CHECK (actor_source IS NULL OR actor_source OPERATOR(pg_catalog.=) ANY (ARRAY['set_config', 'comment', 'jwt', 'invalid']))",
    ),
    (
        "changes_schema_version_check",
        "CHECK ((schema_version >= 1))",
        "CHECK (schema_version OPERATOR(pg_catalog.>=) 1)",
    ),
];

/// Read-only roles that the documentation sets up for export and verification. Besides the owner
/// role and the configured application roles, only they may hold privileges on the audit schema
/// and `changes`: `USAGE` and `SELECT`, which migrations keep when you grant them but never grant.
pub const READER_ROLES: &[&str] = &["auditstream_exporter", "auditstream_verify"];

/// Returns a query (using `search_path = pg_catalog, pg_temp`) that lists every difference between
/// the history tables (`changes` and its partitions) in the schema whose OID is `ns_expr` and the
/// definition Auditstream creates, as rows of `step` (order of the fixes), `code`, `object`,
/// `issue`, `structural` (cannot be reset safely), `fix_sql` (the statement that resets it, as
/// the owner role, when `structural` is false) and `on_parent` (`object` is `changes`). A structural difference that a partition only
/// inherits from `changes` is listed once, on `changes`.
///
/// Structural differences: a missing, extra, generated or retyped column, an identity on another
/// column or none on `id`, a constraint Auditstream does not create, a changed primary key, a
/// trigger or rule on the history tables, a policy on a partition, membership in a publication,
/// and an index that uses a function, operator, operator class, collation or type outside
/// `pg_catalog`. Reset differences: column defaults, `NOT NULL`, storage, the `id` identity mode
/// and its sequence's options and persistence, table and TOAST storage parameters, persistence,
/// `REPLICA IDENTITY`, `FORCE ROW LEVEL SECURITY`, and the `CHECK` constraints Auditstream creates. Enabling Row-Level
/// Security and the policies on `changes` are left as they are.
#[allow(clippy::too_many_lines)]
pub(crate) fn history_definition_issues_sql(ns_expr: &str) -> String {
    use std::fmt::Write as _;

    let mut columns = String::new();
    for (i, c) in HISTORY_COLUMNS.iter().enumerate() {
        let sep = if i == 0 { "" } else { ",\n        " };
        let default_expr = c.default_expr.map_or("NULL".to_owned(), quote_literal);
        let default_sql = c.default_sql.map_or("NULL".to_owned(), quote_literal);
        let _ = write!(
            columns,
            "{sep}({}, {}, {}, {default_expr}, {default_sql})",
            quote_literal(c.name),
            quote_literal(c.type_name),
            c.not_null
        );
    }
    let mut checks = String::new();
    for (i, (name, definition, sql)) in HISTORY_CHECKS.iter().enumerate() {
        let sep = if i == 0 { "" } else { ",\n        " };
        let _ = write!(
            checks,
            "{sep}({}, {}, {})",
            quote_literal(name),
            quote_literal(definition),
            quote_literal(sql)
        );
    }
    format!(
        "WITH RECURSIVE history(relid) AS (
      SELECT c.oid FROM pg_catalog.pg_class c
       WHERE c.relnamespace = {ns_expr} AND c.relname = 'changes' AND c.relkind IN ('r', 'p')
      UNION
      SELECT i.inhrelid FROM history h JOIN pg_catalog.pg_inherits i ON i.inhparent = h.relid
    ),
    parent(oid) AS (
      SELECT c.oid FROM pg_catalog.pg_class c
       WHERE c.relnamespace = {ns_expr} AND c.relname = 'changes' AND c.relkind IN ('r', 'p')
    ),
    tbl AS (
      SELECT c.oid, c.oid::pg_catalog.regclass::text AS rel, c.oid = (SELECT oid FROM parent) AS is_parent,
             c.relpersistence, c.reloptions, c.reltoastrelid, c.relreplident, c.relrowsecurity,
             c.relforcerowsecurity
        FROM history h JOIN pg_catalog.pg_class c ON c.oid = h.relid
       WHERE c.relkind IN ('r', 'p')
    ),
    canon(name, type_name, not_null, default_expr, default_sql) AS (
      VALUES
        {columns}
    ),
    canon_check(name, definition, sql) AS (
      VALUES
        {checks}
    ),
    col AS (
      SELECT t.oid, t.rel, t.is_parent, a.attname::text AS name,
             pg_catalog.format_type(a.atttypid, a.atttypmod) AS type_name,
             a.attcollation = ty.typcollation AS default_collation,
             a.attnotnull, a.attidentity, a.attgenerated, a.attstorage, ty.typstorage,
             -- pg_get_expr locks the table it reads, so a partition default is only rendered
             -- when it differs from the one on changes.
             CASE
               WHEN t.is_parent THEN pg_catalog.pg_get_expr(d.adbin, d.adrelid)
               WHEN d.adbin IS NULL AND pd.adbin IS NULL THEN NULL
               WHEN pg_catalog.regexp_replace(d.adbin::text, ' :location -?[0-9]+', '', 'g')
                    = pg_catalog.regexp_replace(pd.adbin::text, ' :location -?[0-9]+', '', 'g')
                 THEN pg_catalog.pg_get_expr(pd.adbin, pd.adrelid)
               ELSE pg_catalog.pg_get_expr(d.adbin, d.adrelid)
             END AS default_expr
        FROM tbl t
        JOIN pg_catalog.pg_attribute a ON a.attrelid = t.oid AND a.attnum > 0 AND NOT a.attisdropped
        JOIN pg_catalog.pg_type ty ON ty.oid = a.atttypid
        LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
        LEFT JOIN pg_catalog.pg_attribute pa
          ON pa.attrelid = (SELECT oid FROM parent) AND pa.attname = a.attname AND NOT pa.attisdropped
        LEFT JOIN pg_catalog.pg_attrdef pd ON pd.adrelid = pa.attrelid AND pd.adnum = pa.attnum
    ),
    seq AS (
      SELECT s.seqrelid, s.seqrelid::pg_catalog.regclass::text AS rel, s.seqtypid, s.seqincrement,
             s.seqmin, s.seqmax, s.seqstart, s.seqcache, s.seqcycle, c.relpersistence
        FROM pg_catalog.pg_depend dep
        JOIN pg_catalog.pg_sequence s ON s.seqrelid = dep.objid
        JOIN pg_catalog.pg_class c ON c.oid = s.seqrelid
       WHERE dep.classid = 'pg_catalog.pg_class'::pg_catalog.regclass
         AND dep.refclassid = 'pg_catalog.pg_class'::pg_catalog.regclass
         AND dep.refobjid = (SELECT oid FROM parent)
         AND dep.deptype IN ('a', 'i')
    ),
    issue(step, code, object, issue, structural, fix_sql) AS (
      SELECT 0, 'missing_column', t.rel, pg_catalog.format('has no column %s', cn.name), true, NULL::text
        FROM tbl t CROSS JOIN canon cn
       WHERE NOT EXISTS (SELECT 1 FROM col WHERE col.oid = t.oid AND col.name = cn.name)
      UNION ALL
      SELECT 0, 'extra_column', col.rel, pg_catalog.format('has column %s, which Auditstream does not create', col.name), true, NULL
        FROM col WHERE col.name NOT IN (SELECT name FROM canon)
      UNION ALL
      SELECT 0, 'column_type', col.rel,
             pg_catalog.format('column %s is %s%s, expected %s', col.name, col.type_name,
               CASE WHEN col.default_collation THEN '' ELSE ' with a non-default collation' END, cn.type_name),
             true, NULL
        FROM col JOIN canon cn ON cn.name = col.name
       WHERE col.type_name <> cn.type_name OR NOT col.default_collation
      UNION ALL
      SELECT 0, 'generated_column', col.rel, pg_catalog.format('column %s is a generated column', col.name), true, NULL
        FROM col WHERE col.attgenerated <> ''
      UNION ALL
      SELECT 0, 'identity', col.rel,
             CASE WHEN col.name = 'id' THEN 'column id is not an identity column'
                  ELSE pg_catalog.format('column %s is an identity column', col.name) END,
             true, NULL
        FROM col
       WHERE (col.name <> 'id' AND col.attidentity <> '')
          OR (col.name = 'id' AND col.is_parent AND col.attidentity = '')
      UNION ALL
      SELECT 0, 'extra_constraint', t.rel,
             pg_catalog.format('has constraint %s (%s), which Auditstream does not create', con.conname,
               pg_catalog.pg_get_constraintdef(con.oid)),
             true, NULL
        FROM tbl t JOIN pg_catalog.pg_constraint con ON con.conrelid = t.oid
       WHERE NOT (con.contype = 'n'
              OR (con.contype = 'p' AND t.is_parent AND con.conname = 'changes_pkey')
              OR (con.contype = 'p' AND NOT t.is_parent AND con.conparentid <> 0)
              OR (con.contype = 'c' AND con.conname IN (SELECT name FROM canon_check)
                  AND (t.is_parent OR con.coninhcount > 0)))
      UNION ALL
      SELECT 0, 'primary_key', t.rel, 'primary key changes_pkey (id, occurred_at) is missing or different', true, NULL
        FROM (SELECT * FROM tbl WHERE is_parent) AS t
       WHERE NOT EXISTS (SELECT 1 FROM pg_catalog.pg_constraint con
                          WHERE con.conrelid = t.oid AND con.contype = 'p' AND con.conname = 'changes_pkey'
                            AND pg_catalog.pg_get_constraintdef(con.oid) = 'PRIMARY KEY (id, occurred_at)')
      UNION ALL
      SELECT 0, 'trigger', t.rel, pg_catalog.format('has trigger %s', tg.tgname), true, NULL
        FROM tbl t JOIN pg_catalog.pg_trigger tg ON tg.tgrelid = t.oid
      UNION ALL
      SELECT 0, 'rule', t.rel, pg_catalog.format('has rule %s', rw.rulename), true, NULL
        FROM tbl t JOIN pg_catalog.pg_rewrite rw ON rw.ev_class = t.oid
      UNION ALL
      SELECT 0, 'child_policy', t.rel, pg_catalog.format('has policy %s on a partition', pol.polname), true, NULL
        FROM tbl t JOIN pg_catalog.pg_policy pol ON pol.polrelid = t.oid
       WHERE NOT t.is_parent
      UNION ALL
      SELECT 0, 'publication', t.rel, pg_catalog.format('is in publication %s', pub.pubname), true, NULL
        FROM tbl t
        JOIN pg_catalog.pg_publication_rel pr ON pr.prrelid = t.oid
        JOIN pg_catalog.pg_publication pub ON pub.oid = pr.prpubid
      UNION ALL
      SELECT 0, 'publication', pg_catalog.format('schema %s', n.nspname), pg_catalog.format('is in publication %s', pub.pubname), true, NULL
        FROM pg_catalog.pg_publication_namespace pn
        JOIN pg_catalog.pg_publication pub ON pub.oid = pn.pnpubid
        JOIN pg_catalog.pg_namespace n ON n.oid = pn.pnnspid
       WHERE pn.pnnspid = {ns_expr}
      UNION ALL
      SELECT 0, 'index_dependency', t.rel,
             pg_catalog.format('index %s uses %s', ix.indexrelid::pg_catalog.regclass::text,
               pg_catalog.pg_describe_object(dp.refclassid, dp.refobjid, dp.refobjsubid)),
             true, NULL
        FROM tbl t
        JOIN pg_catalog.pg_index ix ON ix.indrelid = t.oid
        JOIN pg_catalog.pg_depend dp ON dp.classid = 'pg_catalog.pg_class'::pg_catalog.regclass
                                    AND dp.objid = ix.indexrelid
       WHERE dp.refclassid IN ('pg_catalog.pg_proc'::pg_catalog.regclass, 'pg_catalog.pg_operator'::pg_catalog.regclass,
                               'pg_catalog.pg_opclass'::pg_catalog.regclass, 'pg_catalog.pg_collation'::pg_catalog.regclass,
                               'pg_catalog.pg_type'::pg_catalog.regclass)
         AND (pg_catalog.pg_identify_object(dp.refclassid, dp.refobjid, 0)).schema IS DISTINCT FROM 'pg_catalog'
         AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_inherits pi WHERE pi.inhrelid = ix.indexrelid)
      UNION ALL
      SELECT 1, 'default', col.rel,
             pg_catalog.format('column %s has DEFAULT %s, expected %s', col.name,
               COALESCE(col.default_expr, 'none'), COALESCE(cn.default_expr, 'none')),
             false,
             CASE WHEN cn.default_sql IS NULL
                  THEN pg_catalog.format('ALTER TABLE ONLY %s ALTER COLUMN %I DROP DEFAULT', col.rel, col.name)
                  ELSE pg_catalog.format('ALTER TABLE ONLY %s ALTER COLUMN %I SET DEFAULT %s', col.rel, col.name, cn.default_sql) END
        FROM col JOIN canon cn ON cn.name = col.name
       WHERE col.default_expr IS DISTINCT FROM cn.default_expr
      UNION ALL
      SELECT CASE WHEN col.is_parent THEN 2 ELSE 3 END, 'not_null', col.rel,
             pg_catalog.format('column %s is %s, expected %s', col.name,
               CASE WHEN col.attnotnull THEN 'NOT NULL' ELSE 'nullable' END,
               CASE WHEN cn.not_null THEN 'NOT NULL' ELSE 'nullable' END),
             false,
             CASE WHEN cn.not_null
                  THEN pg_catalog.format('ALTER TABLE %s ALTER COLUMN %I SET NOT NULL', (SELECT oid FROM parent)::pg_catalog.regclass::text, col.name)
                  ELSE pg_catalog.format('ALTER TABLE %s ALTER COLUMN %I DROP NOT NULL', col.rel, col.name) END
        FROM col JOIN canon cn ON cn.name = col.name
       WHERE col.attnotnull <> cn.not_null
      UNION ALL
      SELECT 1, 'storage', col.rel,
             pg_catalog.format('column %s uses storage %s, expected %s', col.name, col.attstorage, col.typstorage),
             false,
             pg_catalog.format('ALTER TABLE ONLY %s ALTER COLUMN %I SET STORAGE %s', col.rel, col.name,
               CASE col.typstorage WHEN 'p' THEN 'PLAIN' WHEN 'e' THEN 'EXTERNAL' WHEN 'm' THEN 'MAIN' ELSE 'EXTENDED' END)
        FROM col WHERE col.attstorage <> col.typstorage
      UNION ALL
      SELECT 1, 'identity_mode', col.rel, 'column id is GENERATED BY DEFAULT, expected GENERATED ALWAYS', false,
             pg_catalog.format('ALTER TABLE %s ALTER COLUMN id SET GENERATED ALWAYS', col.rel)
        FROM col WHERE col.is_parent AND col.name = 'id' AND col.attidentity = 'd'
      UNION ALL
      SELECT 1, 'sequence', seq.rel,
             pg_catalog.format('has options AS %s INCREMENT %s MINVALUE %s MAXVALUE %s START %s CACHE %s%s, expected AS bigint INCREMENT 1 MINVALUE 1 MAXVALUE 9223372036854775807 START 1 CACHE 1 NO CYCLE',
               seq.seqtypid::pg_catalog.regtype::text, seq.seqincrement, seq.seqmin, seq.seqmax, seq.seqstart,
               seq.seqcache, CASE WHEN seq.seqcycle THEN ' CYCLE' ELSE ' NO CYCLE' END),
             false,
             pg_catalog.format('ALTER SEQUENCE %s AS bigint INCREMENT BY 1 MINVALUE 1 MAXVALUE 9223372036854775807 START WITH 1 CACHE 1 NO CYCLE', seq.rel)
        FROM seq
       WHERE seq.seqtypid <> 'pg_catalog.int8'::pg_catalog.regtype OR seq.seqincrement <> 1 OR seq.seqmin <> 1
          OR seq.seqmax <> 9223372036854775807 OR seq.seqstart <> 1 OR seq.seqcache <> 1 OR seq.seqcycle
      UNION ALL
      SELECT 1, 'unlogged', seq.rel, 'is UNLOGGED', false, pg_catalog.format('ALTER SEQUENCE %s SET LOGGED', seq.rel)
        FROM seq WHERE seq.relpersistence = 'u'
      UNION ALL
      SELECT 1, 'reloptions', t.rel, pg_catalog.format('has storage parameters %s', pg_catalog.array_to_string(t.reloptions, ', ')),
             false,
             pg_catalog.format('ALTER TABLE %s RESET (%s)', t.rel,
               (SELECT pg_catalog.string_agg(pg_catalog.split_part(o, '=', 1), ', ') FROM pg_catalog.unnest(t.reloptions) AS o))
        FROM tbl t WHERE t.reloptions IS NOT NULL AND pg_catalog.cardinality(t.reloptions) > 0
      UNION ALL
      SELECT 1, 'reloptions', t.rel, pg_catalog.format('has TOAST storage parameters %s', pg_catalog.array_to_string(tt.reloptions, ', ')),
             false,
             pg_catalog.format('ALTER TABLE %s RESET (%s)', t.rel,
               (SELECT pg_catalog.string_agg('toast.' || pg_catalog.split_part(o, '=', 1), ', ') FROM pg_catalog.unnest(tt.reloptions) AS o))
        FROM tbl t JOIN pg_catalog.pg_class tt ON tt.oid = t.reltoastrelid
       WHERE tt.reloptions IS NOT NULL AND pg_catalog.cardinality(tt.reloptions) > 0
      UNION ALL
      SELECT 1, 'unlogged', t.rel, 'is UNLOGGED', false, pg_catalog.format('ALTER TABLE %s SET LOGGED', t.rel)
        FROM tbl t WHERE t.relpersistence = 'u'
      UNION ALL
      SELECT 1, 'replica_identity', t.rel,
             pg_catalog.format('has REPLICA IDENTITY %s, expected DEFAULT',
               CASE t.relreplident WHEN 'n' THEN 'NOTHING' WHEN 'f' THEN 'FULL' WHEN 'i' THEN 'USING INDEX'
                    ELSE t.relreplident::text END),
             false, pg_catalog.format('ALTER TABLE %s REPLICA IDENTITY DEFAULT', t.rel)
        FROM tbl t WHERE t.relreplident <> 'd'
      UNION ALL
      SELECT 1, 'force_rls', t.rel, 'forces Row-Level Security', false,
             pg_catalog.format('ALTER TABLE %s NO FORCE ROW LEVEL SECURITY', t.rel)
        FROM tbl t WHERE t.relforcerowsecurity
      UNION ALL
      SELECT 4, 'check', t.rel,
             CASE WHEN con.oid IS NULL THEN pg_catalog.format('constraint %s is missing', cc.name)
                  WHEN pg_catalog.pg_get_constraintdef(con.oid) <> cc.definition
                    THEN pg_catalog.format('constraint %s is %s, expected %s', cc.name, pg_catalog.pg_get_constraintdef(con.oid), cc.definition)
                  ELSE pg_catalog.format('constraint %s is not validated', cc.name) END,
             false,
             CASE WHEN con.oid IS NULL THEN pg_catalog.format('ALTER TABLE %s ADD CONSTRAINT %I %s', t.rel, cc.name, cc.sql)
                  WHEN pg_catalog.pg_get_constraintdef(con.oid) <> cc.definition
                    THEN pg_catalog.format('ALTER TABLE %s DROP CONSTRAINT %I, ADD CONSTRAINT %I %s', t.rel, cc.name, cc.name, cc.sql)
                  ELSE pg_catalog.format('ALTER TABLE %s VALIDATE CONSTRAINT %I', t.rel, cc.name) END
        FROM (SELECT * FROM tbl WHERE is_parent) AS t CROSS JOIN canon_check cc
        LEFT JOIN pg_catalog.pg_constraint con ON con.conrelid = t.oid AND con.conname = cc.name AND con.contype = 'c'
       WHERE (con.oid IS NULL OR pg_catalog.pg_get_constraintdef(con.oid) <> cc.definition OR NOT con.convalidated)
    )
    SELECT i.step, i.code, i.object, i.issue, i.structural, i.fix_sql,
           i.object = (SELECT oid FROM parent)::pg_catalog.regclass::text AS on_parent
      FROM issue i
     WHERE NOT (i.structural
                AND i.object <> (SELECT oid FROM parent)::pg_catalog.regclass::text
                AND EXISTS (SELECT 1 FROM issue p
                             WHERE p.structural AND p.code = i.code AND p.issue = i.issue
                               AND p.object = (SELECT oid FROM parent)::pg_catalog.regclass::text))"
    )
}

/// Before committing, makes the history tables match the definition Auditstream creates (see
/// [`history_definition_issues_sql`]): stops with `55000` naming every difference that cannot be
/// reset safely, then resets the others as the owner role. Runs after the audited tables are
/// locked, so it keeps the `audited_table -> changes` lock order, and locks a partition only when
/// it changes it (it reads the defaults of `changes` to compare them).
fn history_definition_sql(schema_lit: &str, owner_lit: &str) -> String {
    let issues = history_definition_issues_sql(&format!(
        "(SELECT oid FROM pg_catalog.pg_namespace WHERE nspname = {schema_lit})"
    ));
    do_block(&format!(
        "DECLARE
  prev_role name := current_user;
  prev_path text := pg_catalog.current_setting('search_path');
  switched_role boolean := false;
  problems text;
  fix record;
BEGIN
  IF NOT EXISTS (SELECT 1 FROM pg_catalog.pg_class c
                  WHERE c.relnamespace = (SELECT oid FROM pg_catalog.pg_namespace WHERE nspname = {schema_lit})
                    AND c.relname = 'changes' AND c.relkind IN ('r', 'p')) THEN
    RETURN;
  END IF;
  PERFORM pg_catalog.set_config('search_path', 'pg_catalog, pg_temp', true);
  SELECT pg_catalog.string_agg(x.object || ' ' || x.issue, '; ' ORDER BY x.object, x.issue)
    INTO problems
    FROM ({issues}) AS x
   WHERE x.structural;
  IF problems IS NOT NULL THEN
    RAISE EXCEPTION 'Auditstream cannot reset the history tables to their definition: %', problems
      USING ERRCODE = '55000',
            HINT = 'Auditstream does not create these. Inspect them, remove them (or restore the column definition), and run the migration again.';
  END IF;
  IF prev_role <> {owner_lit} THEN
    EXECUTE pg_catalog.format('SET LOCAL ROLE %I', {owner_lit});
    switched_role := true;
  END IF;
  FOR fix IN
    SELECT x.fix_sql FROM ({issues}) AS x
     WHERE NOT x.structural
     ORDER BY x.step, x.object, x.issue
  LOOP
    EXECUTE fix.fix_sql;
  END LOOP;
  IF switched_role THEN
    SET LOCAL ROLE NONE;
    IF prev_role <> current_user THEN
      EXECUTE pg_catalog.format('SET LOCAL ROLE %I', prev_role);
    END IF;
  END IF;
  PERFORM pg_catalog.set_config('search_path', prev_path, true);
END"
    ))
}

fn changes_table_sql(schema_q: &str) -> String {
    format!(
        "CREATE TABLE IF NOT EXISTS {schema_q}.changes (\n  \
  id bigint GENERATED ALWAYS AS IDENTITY,\n  \
  event_id uuid NOT NULL DEFAULT pg_catalog.gen_random_uuid(),\n  \
  occurred_at timestamptz NOT NULL DEFAULT pg_catalog.clock_timestamp(),\n  \
  xact_id xid8 NOT NULL DEFAULT pg_catalog.pg_current_xact_id(),\n  \
  source text NOT NULL DEFAULT 'db',\n  \
  schema_name text,\n  \
  table_name text,\n  \
  table_oid oid,\n  \
  op text NOT NULL,\n  \
  record_id jsonb,\n  \
  before jsonb,\n  \
  after jsonb,\n  \
  changed text[],\n  \
  actor jsonb,\n  \
  context jsonb,\n  \
  actor_source text,\n  \
  db_user text NOT NULL DEFAULT session_user,\n  \
  schema_version smallint NOT NULL DEFAULT 1,\n  \
  PRIMARY KEY (id, occurred_at),\n  \
  CONSTRAINT changes_source_check CHECK (source OPERATOR(pg_catalog.=) ANY (ARRAY['db', 'app'])),\n  \
  CONSTRAINT changes_actor_source_check CHECK (\n    \
    actor_source IS NULL\n    \
    OR actor_source OPERATOR(pg_catalog.=) ANY (ARRAY['set_config', 'comment', 'jwt', 'invalid'])\n  \
  ),\n  \
  CONSTRAINT changes_schema_version_check CHECK (schema_version OPERATOR(pg_catalog.>=) 1)\n\
) PARTITION BY RANGE (occurred_at)"
    )
}

/// Creates the missing monthly partitions `first_month..=last_month` months after the current
/// UTC month under the owner role (preventing `ALTER DEFAULT PRIVILEGES` for the migrator
/// role from granting table writes on child partitions) and strips any leaked non-owner grants
/// while still running as the owner role (safe for `NOINHERIT` migrator roles).
///
/// Month 0 also creates `changes_default`, strips leaked non-owner privileges across **all**
/// attached child partitions (including historical partitions from prior upgrades), revokes
/// dangerous/grantable/PUBLIC privileges on parent `changes`, and strips all non-owner grants on
/// the implicit `changes_id_seq` identity sequence.
#[allow(clippy::too_many_lines)]
fn partitions_sql(schema_lit: &str, owner_lit: &str, first_month: u32, last_month: u32) -> String {
    let default_partition = if first_month == 0 {
        format!(
            "  EXECUTE pg_catalog.format(
    'CREATE TABLE IF NOT EXISTS %I.changes_default PARTITION OF %I.changes DEFAULT',
    {schema_lit},
    {schema_lit}
  );
"
        )
    } else {
        String::new()
    };

    let acl_cleanup = if first_month == 0 {
        format!(
            "  FOR obj_schema, part_name, grantee_oid IN
    WITH RECURSIVE tree(relid) AS (
      SELECT i.inhrelid
        FROM pg_catalog.pg_inherits i
        JOIN pg_catalog.pg_class parent ON parent.oid = i.inhparent
        JOIN pg_catalog.pg_namespace pn ON pn.oid = parent.relnamespace
       WHERE pn.nspname = {schema_lit}
         AND parent.relname = 'changes'
      UNION ALL
      SELECT i.inhrelid
        FROM tree
        JOIN pg_catalog.pg_inherits i ON i.inhparent = tree.relid
    ),
    child_grants AS (
      SELECT cn.nspname AS rel_schema, c.relname AS rel_name, a.grantee
        FROM tree
        JOIN pg_catalog.pg_class c ON c.oid = tree.relid
        JOIN pg_catalog.pg_namespace cn ON cn.oid = c.relnamespace
        CROSS JOIN LATERAL pg_catalog.aclexplode(
          COALESCE(c.relacl, pg_catalog.acldefault('r', c.relowner))
        ) AS a
       WHERE a.grantee <> c.relowner
      UNION
      SELECT cn.nspname AS rel_schema, c.relname AS rel_name, a.grantee
        FROM tree
        JOIN pg_catalog.pg_class c ON c.oid = tree.relid
        JOIN pg_catalog.pg_namespace cn ON cn.oid = c.relnamespace
        JOIN pg_catalog.pg_attribute att
          ON att.attrelid = c.oid
         AND att.attnum > 0
         AND NOT att.attisdropped
         AND att.attacl IS NOT NULL
        CROSS JOIN LATERAL pg_catalog.aclexplode(att.attacl) AS a
       WHERE a.grantee <> c.relowner
    )
    SELECT child_grants.rel_schema, child_grants.rel_name, child_grants.grantee
      FROM child_grants
     ORDER BY child_grants.rel_schema, child_grants.rel_name, child_grants.grantee
  LOOP
    IF grantee_oid = 0 THEN
      EXECUTE pg_catalog.format('REVOKE ALL ON TABLE %I.%I FROM PUBLIC CASCADE', obj_schema, part_name);
    ELSE
      EXECUTE pg_catalog.format(
        'REVOKE ALL ON TABLE %I.%I FROM %I CASCADE',
        obj_schema,
        part_name,
        pg_catalog.pg_get_userbyid(grantee_oid)
      );
    END IF;
  END LOOP;

  FOR grantee_oid IN
    SELECT parent_grants.grantee FROM (
      SELECT a.grantee
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        CROSS JOIN LATERAL pg_catalog.aclexplode(
          COALESCE(c.relacl, pg_catalog.acldefault('r', c.relowner))
        ) AS a
       WHERE n.nspname = {schema_lit}
         AND c.relname = 'changes'
         AND a.grantee <> c.relowner
         AND (a.grantee = 0 OR a.privilege_type <> 'SELECT' OR a.is_grantable)
      UNION
      SELECT a.grantee
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        JOIN pg_catalog.pg_attribute att
          ON att.attrelid = c.oid
         AND att.attnum > 0
         AND NOT att.attisdropped
         AND att.attacl IS NOT NULL
        CROSS JOIN LATERAL pg_catalog.aclexplode(att.attacl) AS a
       WHERE n.nspname = {schema_lit}
         AND c.relname = 'changes'
         AND a.grantee <> c.relowner
         AND (a.grantee = 0 OR a.privilege_type <> 'SELECT' OR a.is_grantable)
    ) AS parent_grants
     ORDER BY parent_grants.grantee
  LOOP
    IF grantee_oid = 0 THEN
      EXECUTE pg_catalog.format('REVOKE ALL ON TABLE %I.changes FROM PUBLIC CASCADE', {schema_lit});
    ELSE
      EXECUTE pg_catalog.format(
        'REVOKE INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER ON TABLE %I.changes FROM %I CASCADE',
        {schema_lit},
        pg_catalog.pg_get_userbyid(grantee_oid)
      );
      EXECUTE pg_catalog.format(
        'REVOKE GRANT OPTION FOR SELECT ON TABLE %I.changes FROM %I CASCADE',
        {schema_lit},
        pg_catalog.pg_get_userbyid(grantee_oid)
      );
      IF pg_catalog.current_setting('server_version_num')::int >= 170000 THEN
        EXECUTE pg_catalog.format(
          'REVOKE MAINTAIN ON TABLE %I.changes FROM %I CASCADE',
          {schema_lit},
          pg_catalog.pg_get_userbyid(grantee_oid)
        );
      END IF;
    END IF;
  END LOOP;

  FOR obj_schema, part_name, grantee_oid IN
    SELECT DISTINCT sn.nspname, s.relname, a.grantee
      FROM pg_catalog.pg_class c
      JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
      JOIN pg_catalog.pg_depend d
        ON d.refclassid = 'pg_catalog.pg_class'::pg_catalog.regclass
       AND d.refobjid = c.oid
       AND d.classid = 'pg_catalog.pg_class'::pg_catalog.regclass
       AND d.deptype IN ('a', 'i')
      JOIN pg_catalog.pg_class s ON s.oid = d.objid AND s.relkind = 'S'
      JOIN pg_catalog.pg_namespace sn ON sn.oid = s.relnamespace
      CROSS JOIN LATERAL pg_catalog.aclexplode(
        COALESCE(s.relacl, pg_catalog.acldefault('s', s.relowner))
      ) AS a
     WHERE n.nspname = {schema_lit}
       AND c.relname = 'changes'
       AND a.grantee <> s.relowner
     ORDER BY sn.nspname, s.relname, a.grantee
  LOOP
    IF grantee_oid = 0 THEN
      EXECUTE pg_catalog.format('REVOKE ALL ON SEQUENCE %I.%I FROM PUBLIC CASCADE', obj_schema, part_name);
    ELSE
      EXECUTE pg_catalog.format(
        'REVOKE ALL ON SEQUENCE %I.%I FROM %I CASCADE',
        obj_schema,
        part_name,
        pg_catalog.pg_get_userbyid(grantee_oid)
      );
    END IF;
  END LOOP;"
        )
    } else {
        format!(
            "  FOR part_name, grantee_oid IN
    SELECT future_grants.rel_name, future_grants.grantee FROM (
      SELECT c.relname AS rel_name, a.grantee
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        CROSS JOIN LATERAL pg_catalog.aclexplode(
          COALESCE(c.relacl, pg_catalog.acldefault('r', c.relowner))
        ) AS a
       WHERE n.nspname = {schema_lit}
         AND c.relname = ANY (managed_tables)
         AND a.grantee <> c.relowner
      UNION
      SELECT c.relname AS rel_name, a.grantee
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        JOIN pg_catalog.pg_attribute att
          ON att.attrelid = c.oid
         AND att.attnum > 0
         AND NOT att.attisdropped
         AND att.attacl IS NOT NULL
        CROSS JOIN LATERAL pg_catalog.aclexplode(att.attacl) AS a
       WHERE n.nspname = {schema_lit}
         AND c.relname = ANY (managed_tables)
         AND a.grantee <> c.relowner
    ) AS future_grants
     ORDER BY future_grants.rel_name, future_grants.grantee
  LOOP
    IF grantee_oid = 0 THEN
      EXECUTE pg_catalog.format('REVOKE ALL ON TABLE %I.%I FROM PUBLIC CASCADE', {schema_lit}, part_name);
    ELSE
      EXECUTE pg_catalog.format(
        'REVOKE ALL ON TABLE %I.%I FROM %I CASCADE',
        {schema_lit},
        part_name,
        pg_catalog.pg_get_userbyid(grantee_oid)
      );
    END IF;
  END LOOP;"
        )
    };

    do_block(&format!(
        "DECLARE
  prev_role name := current_user;
  switched_role boolean := false;
  base_month timestamp := pg_catalog.date_trunc('month', pg_catalog.now() AT TIME ZONE 'UTC');
  m int;
  month_start timestamp;
  month_end timestamp;
  obj_schema name;
  part_name name;
  grantee_oid oid;
  managed_tables name[] := ARRAY[]::name[];
BEGIN
  IF prev_role <> {owner_lit} THEN
    EXECUTE pg_catalog.format('SET LOCAL ROLE %I', {owner_lit});
    switched_role := true;
  END IF;
{default_partition}  FOR m IN {first_month}..{last_month} LOOP
    month_start := base_month + pg_catalog.make_interval(months => m);
    month_end := base_month + pg_catalog.make_interval(months => m + 1);
    part_name := 'changes_' || pg_catalog.to_char(month_start, 'YYYY_MM');
    EXECUTE pg_catalog.format(
      'CREATE TABLE IF NOT EXISTS %I.%I PARTITION OF %I.changes FOR VALUES FROM (%L) TO (%L)',
      {schema_lit},
      part_name,
      {schema_lit},
      pg_catalog.to_char(month_start, 'YYYY-MM-DD HH24:MI:SS') || '+00',
      pg_catalog.to_char(month_end, 'YYYY-MM-DD HH24:MI:SS') || '+00'
    );
    managed_tables := pg_catalog.array_append(managed_tables, part_name);
  END LOOP;
{acl_cleanup}
  IF switched_role THEN
    SET LOCAL ROLE NONE;
    IF prev_role <> current_user THEN
      EXECUTE pg_catalog.format('SET LOCAL ROLE %I', prev_role);
    END IF;
  END IF;
END"
    ))
}

/// Enables PostgreSQL `COMPRESSION lz4` on `before` and `after` for parent `changes`,
/// `changes_default`, and current/future monthly partitions (`changes_YYYY_MM >= current UTC
/// month`, plus any attached non-foreign sub-partitions underneath them) when the server supports
/// LZ4 TOAST compression.
///
/// Checks `pg_catalog.pg_settings` lock-free before acquiring any relation lock or switching
/// roles, skips relations whose `before` and `after` columns already have `attcompression = 'l'`,
/// acquires `ACCESS EXCLUSIVE` on parent `changes` first whenever any child partition needs
/// altering (preserving `parent -> changes_default -> changes_YYYY_MM` lock order even when parent
/// `changes` already uses LZ4 while a child partition does not), and leaves historical partitions
/// (`< current UTC month`) untouched. Runs under the owner role so non-superuser migrators
/// succeed.
#[allow(clippy::too_many_lines)]
fn toast_compression_sql(schema_lit: &str, owner_lit: &str) -> String {
    do_block(&format!(
        "DECLARE
  prev_role name := current_user;
  switched_role boolean := false;
  parent_locked boolean := false;
  current_part text;
  obj_schema name;
  rel_name name;
  is_parent boolean;
BEGIN
  IF NOT EXISTS (
    SELECT 1
      FROM pg_catalog.pg_settings
     WHERE name = 'default_toast_compression'
       AND 'lz4' = ANY(enumvals)
  ) THEN
    RETURN;
  END IF;

  current_part := 'changes_' || pg_catalog.to_char(
    pg_catalog.date_trunc('month', pg_catalog.now() AT TIME ZONE 'UTC'),
    'YYYY_MM'
  );

  FOR obj_schema, rel_name, is_parent IN
    WITH RECURSIVE parent AS (
      SELECT c.oid, n.nspname, c.relname
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
       WHERE n.nspname = {schema_lit}
         AND c.relname = 'changes'
         AND c.relkind IN ('r', 'p')
    ),
    child_tree(relid, rel_schema, rel_name, sort_group, depth) AS (
      SELECT
        child.oid,
        cn.nspname,
        child.relname,
        CASE WHEN child.relname = 'changes_default' THEN 1 ELSE 2 END,
        1
        FROM parent p
        JOIN pg_catalog.pg_inherits i ON i.inhparent = p.oid
        JOIN pg_catalog.pg_class child ON child.oid = i.inhrelid
        JOIN pg_catalog.pg_namespace cn ON cn.oid = child.relnamespace
       WHERE cn.nspname = {schema_lit}
         AND child.relispartition
         AND child.relkind IN ('r', 'p')
         AND (
           child.relname = 'changes_default'
           OR (
             pg_catalog.regexp_like(
               child.relname::text COLLATE pg_catalog.\"C\",
               '^changes_[0-9]{{4}}_(0[1-9]|1[0-2])$'
             )
             AND child.relname::text COLLATE pg_catalog.\"C\" >= current_part COLLATE pg_catalog.\"C\"
           )
         )
      UNION ALL
      SELECT sub.oid, sn.nspname, sub.relname, ct.sort_group, ct.depth + 1
        FROM child_tree ct
        JOIN pg_catalog.pg_inherits i ON i.inhparent = ct.relid
        JOIN pg_catalog.pg_class sub ON sub.oid = i.inhrelid
        JOIN pg_catalog.pg_namespace sn ON sn.oid = sub.relnamespace
       WHERE sub.relispartition
         AND sub.relkind IN ('r', 'p')
    ),
    targets AS (
      SELECT p.oid AS relid, p.nspname AS rel_schema, p.relname AS rel_name, 0 AS sort_group, 0 AS depth
        FROM parent p
      UNION ALL
      SELECT ct.relid, ct.rel_schema, ct.rel_name, ct.sort_group, ct.depth
        FROM child_tree ct
    )
    SELECT t.rel_schema, t.rel_name, (t.sort_group = 0)
      FROM targets t
     WHERE EXISTS (
       SELECT 1
         FROM pg_catalog.pg_attribute a
        WHERE a.attrelid = t.relid
          AND a.attname IN ('before', 'after')
          AND a.attnum > 0
          AND NOT a.attisdropped
          AND a.attcompression IS DISTINCT FROM 'l'
     )
     ORDER BY t.sort_group ASC, t.depth ASC, t.rel_schema, t.rel_name
  LOOP
    IF NOT switched_role AND prev_role <> {owner_lit} THEN
      EXECUTE pg_catalog.format('SET LOCAL ROLE %I', {owner_lit});
      switched_role := true;
    END IF;
    IF NOT is_parent AND NOT parent_locked THEN
      EXECUTE pg_catalog.format('LOCK TABLE ONLY %I.changes IN ACCESS EXCLUSIVE MODE', {schema_lit});
      parent_locked := true;
    END IF;
    EXECUTE pg_catalog.format(
      'ALTER TABLE ONLY %I.%I ALTER COLUMN before SET COMPRESSION lz4, ALTER COLUMN after SET COMPRESSION lz4',
      obj_schema,
      rel_name
    );
    IF is_parent THEN
      parent_locked := true;
    END IF;
  END LOOP;

  IF switched_role THEN
    SET LOCAL ROLE NONE;
    IF prev_role <> current_user THEN
      EXECUTE pg_catalog.format('SET LOCAL ROLE %I', prev_role);
    END IF;
  END IF;
END"
    ))
}

/// Ensures `autosummarize = on` on leaf BRIN indexes of `{schema}.changes_occurred_at_brin_idx`
/// for `changes_default` and current/future monthly partitions (`changes_YYYY_MM >= current UTC
/// month`, plus any attached non-foreign sub-partitions underneath them).
///
/// Fresh installations inherit `autosummarize = on` automatically from the partitioned parent
/// index created with `WITH (autosummarize = on)`, so this block is a lock-free no-op on fresh
/// installs and clean reruns. On upgraded pre-existing installations (where PostgreSQL does not
/// support `ALTER INDEX ... SET (...)` on partitioned parent indexes), it updates only active and
/// future leaf BRIN indexes under the owner role, locking parent `changes` first to preserve
/// `audited_table -> changes -> child_brin_idx` lock ordering while leaving historical partitions
/// (`< current UTC month`) untouched.
#[allow(clippy::too_many_lines)]
fn brin_autosummarize_sql(schema_lit: &str, owner_lit: &str) -> String {
    do_block(&format!(
        "DECLARE
  prev_role name := current_user;
  switched_role boolean := false;
  parent_locked boolean := false;
  current_part text := 'changes_' || pg_catalog.to_char(
    pg_catalog.date_trunc('month', pg_catalog.now() AT TIME ZONE 'UTC'),
    'YYYY_MM'
  );
  idx_schema name;
  idx_name name;
BEGIN
  FOR idx_schema, idx_name IN
    WITH RECURSIVE parent AS (
      SELECT c.oid, c.relnamespace
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
       WHERE n.nspname = {schema_lit}
         AND c.relname = 'changes'
         AND c.relkind IN ('r', 'p')
    ),
    child_tree(relid, sort_group, depth) AS (
      SELECT
        child.oid,
        CASE WHEN child.relname = 'changes_default' THEN 1 ELSE 2 END,
        1
        FROM parent p
        JOIN pg_catalog.pg_inherits i ON i.inhparent = p.oid
        JOIN pg_catalog.pg_class child ON child.oid = i.inhrelid
        JOIN pg_catalog.pg_namespace cn ON cn.oid = child.relnamespace
       WHERE cn.nspname = {schema_lit}
         AND child.relispartition
         AND child.relkind IN ('r', 'p')
         AND (
           child.relname = 'changes_default'
           OR (
             pg_catalog.regexp_like(
               child.relname::text COLLATE pg_catalog.\"C\",
               '^changes_[0-9]{{4}}_(0[1-9]|1[0-2])$'
             )
             AND child.relname::text COLLATE pg_catalog.\"C\" >= current_part COLLATE pg_catalog.\"C\"
           )
         )
      UNION ALL
      SELECT sub.oid, ct.sort_group, ct.depth + 1
        FROM child_tree ct
        JOIN pg_catalog.pg_inherits i ON i.inhparent = ct.relid
        JOIN pg_catalog.pg_class sub ON sub.oid = i.inhrelid
       WHERE sub.relispartition
         AND sub.relkind IN ('r', 'p')
    ),
    target_tables AS (
      SELECT p.oid AS relid, 0 AS sort_group, 0 AS depth
        FROM parent p
      UNION ALL
      SELECT ct.relid, ct.sort_group, ct.depth
        FROM child_tree ct
    ),
    idx_tree(idx_oid) AS (
      SELECT ic.oid
        FROM parent p
        JOIN pg_catalog.pg_index ix ON ix.indrelid = p.oid
        JOIN pg_catalog.pg_class ic ON ic.oid = ix.indexrelid
        JOIN pg_catalog.pg_am am ON am.oid = ic.relam
       WHERE ic.relnamespace = p.relnamespace
         AND ic.relname = 'changes_occurred_at_brin_idx'
         AND am.amname = 'brin'
      UNION ALL
      SELECT i.inhrelid
        FROM idx_tree it
        JOIN pg_catalog.pg_inherits i ON i.inhparent = it.idx_oid
    )
    SELECT idx_ns.nspname, idx_c.relname
      FROM idx_tree it
      JOIN pg_catalog.pg_class idx_c ON idx_c.oid = it.idx_oid
      JOIN pg_catalog.pg_namespace idx_ns ON idx_ns.oid = idx_c.relnamespace
      JOIN pg_catalog.pg_am am ON am.oid = idx_c.relam
      JOIN pg_catalog.pg_index ix ON ix.indexrelid = idx_c.oid
      JOIN target_tables tt ON tt.relid = ix.indrelid
     WHERE idx_c.relkind = 'i'
       AND am.amname = 'brin'
       AND NOT EXISTS (
         SELECT 1
           FROM pg_catalog.pg_options_to_table(idx_c.reloptions) AS opt
          WHERE CASE
                  WHEN opt.option_name COLLATE pg_catalog.\"C\" = 'autosummarize' COLLATE pg_catalog.\"C\"
                  THEN opt.option_value::pg_catalog.bool
                  ELSE false
                END
       )
     ORDER BY tt.sort_group ASC, tt.depth ASC, idx_ns.nspname, idx_c.relname
  LOOP
    IF NOT switched_role AND prev_role <> {owner_lit} THEN
      EXECUTE pg_catalog.format('SET LOCAL ROLE %I', {owner_lit});
      switched_role := true;
    END IF;
    IF NOT parent_locked THEN
      EXECUTE pg_catalog.format('LOCK TABLE ONLY %I.changes IN ACCESS EXCLUSIVE MODE', {schema_lit});
      parent_locked := true;
    END IF;
    EXECUTE pg_catalog.format('ALTER INDEX %I.%I SET (autosummarize = on)', idx_schema, idx_name);
  END LOOP;

  IF switched_role THEN
    SET LOCAL ROLE NONE;
    IF prev_role <> current_user THEN
      EXECUTE pg_catalog.format('SET LOCAL ROLE %I', prev_role);
    END IF;
  END IF;
END"
    ))
}

/// Name of the index that `auditstream history` and the adapters use to find the events of one
/// row (ADR-0008).
pub(crate) const RECORD_INDEX: &str = "changes_record_idx";

/// First key of [`RECORD_INDEX`]: a 64-bit hash of `record_id` seeded with the hash of
/// `table_name`. Equal keys of different tables hash apart, and the events of one row share one
/// B-tree posting list however many there are. The second key is `schema_name`. A lookup repeats
/// this expression with its own table and key (see `reader::lookup`) so PostgreSQL can use the
/// index; the plain `table_name` and `record_id` conditions stay to discard hash collisions.
pub(crate) const RECORD_KEY_SQL: &str =
    "pg_catalog.jsonb_hash_extended(record_id, pg_catalog.hashtext(table_name))";

/// Creates [`RECORD_INDEX`] and drops `changes_lookup_idx`, the hash index on `record_id` that
/// releases up to 0.2 created, as the owner role. Building the index locks `changes` and its
/// partitions until commit, so migrations run this after the trigger statements to keep the
/// `audited_table -> changes` lock order. A lock-free no-op once the index exists and the old one
/// is gone.
fn record_index_sql(schema_q: &str, schema_lit: &str, owner_lit: &str) -> String {
    do_block(&format!(
        "DECLARE
  prev_role name := current_user;
  has_new boolean;
  has_old boolean;
BEGIN
  SELECT COALESCE(pg_catalog.bool_or(c.relname = '{RECORD_INDEX}'), false),
         COALESCE(pg_catalog.bool_or(c.relname = 'changes_lookup_idx'), false)
    INTO has_new, has_old
    FROM pg_catalog.pg_class c
    JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
   WHERE n.nspname = {schema_lit}
     AND c.relname IN ('{RECORD_INDEX}', 'changes_lookup_idx');
  IF has_new AND NOT has_old THEN
    RETURN;
  END IF;
  IF prev_role <> {owner_lit} THEN
    EXECUTE pg_catalog.format('SET LOCAL ROLE %I', {owner_lit});
  END IF;
  IF has_old THEN
    DROP INDEX {schema_q}.changes_lookup_idx;
  END IF;
  IF NOT has_new THEN
    CREATE INDEX {RECORD_INDEX} ON {schema_q}.changes (({RECORD_KEY_SQL}), schema_name)
      WHERE record_id IS NOT NULL;
  END IF;
  IF prev_role <> {owner_lit} THEN
    SET LOCAL ROLE NONE;
    IF prev_role <> current_user THEN
      EXECUTE pg_catalog.format('SET LOCAL ROLE %I', prev_role);
    END IF;
  END IF;
END"
    ))
}

/// Returns `ARRAY[...]::text[]` with `roles` as literals.
fn text_array_sql<S: AsRef<str>>(roles: &[S]) -> String {
    if roles.is_empty() {
        return "ARRAY[]::text[]".to_owned();
    }
    let items: Vec<String> = roles.iter().map(|r| quote_literal(r.as_ref())).collect();
    format!("ARRAY[{}]::text[]", items.join(", "))
}

/// Returns a query listing, as rows of `issue`, every privilege on the schema `schema_lit`,
/// `changes` (table and columns) and `log_event()` that the generated definition does not grant,
/// and every default privilege of the role `owner_expr`. The generated privileges are the owner's,
/// `USAGE` on the schema and `SELECT` on `changes` for the roles in the `text[]` expressions
/// `app_roles_expr` and `reader_roles_expr`, and `EXECUTE` on `log_event()` for `app_roles_expr`,
/// none of them with the grant option.
pub(crate) fn privilege_issues_sql(
    schema_lit: &str,
    owner_expr: &str,
    app_roles_expr: &str,
    reader_roles_expr: &str,
) -> String {
    format!(
        "SELECT pg_catalog.format('schema %I: %s has %s%s', n.nspname,
              CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE pg_catalog.quote_ident(pg_catalog.pg_get_userbyid(a.grantee)) END,
              a.privilege_type, CASE WHEN a.is_grantable THEN ' WITH GRANT OPTION' ELSE '' END) AS issue
       FROM pg_catalog.pg_namespace n
      CROSS JOIN LATERAL pg_catalog.aclexplode(COALESCE(n.nspacl, pg_catalog.acldefault('n', n.nspowner))) AS a
      WHERE n.nspname = {schema_lit}
        AND a.grantee <> n.nspowner
        AND (a.grantee = 0 OR a.privilege_type <> 'USAGE' OR a.is_grantable
             OR pg_catalog.pg_get_userbyid(a.grantee) <> ALL (({app_roles_expr} || {reader_roles_expr})::pg_catalog.name[]))
     UNION ALL
     SELECT pg_catalog.format('table %s: %s has %s%s', c.oid::pg_catalog.regclass::text,
              CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE pg_catalog.quote_ident(pg_catalog.pg_get_userbyid(a.grantee)) END,
              a.privilege_type, CASE WHEN a.is_grantable THEN ' WITH GRANT OPTION' ELSE '' END)
       FROM pg_catalog.pg_class c
      CROSS JOIN LATERAL pg_catalog.aclexplode(COALESCE(c.relacl, pg_catalog.acldefault('r', c.relowner))) AS a
      WHERE c.relnamespace = (SELECT oid FROM pg_catalog.pg_namespace WHERE nspname = {schema_lit})
        AND c.relname = 'changes' AND c.relkind IN ('r', 'p')
        AND a.grantee <> c.relowner
        AND (a.grantee = 0 OR a.privilege_type <> 'SELECT' OR a.is_grantable
             OR pg_catalog.pg_get_userbyid(a.grantee) <> ALL (({app_roles_expr} || {reader_roles_expr})::pg_catalog.name[]))
     UNION ALL
     SELECT pg_catalog.format('column %s.%I: %s has %s%s', c.oid::pg_catalog.regclass::text, att.attname,
              CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE pg_catalog.quote_ident(pg_catalog.pg_get_userbyid(a.grantee)) END,
              a.privilege_type, CASE WHEN a.is_grantable THEN ' WITH GRANT OPTION' ELSE '' END)
       FROM pg_catalog.pg_class c
       JOIN pg_catalog.pg_attribute att ON att.attrelid = c.oid AND att.attnum > 0 AND NOT att.attisdropped
      CROSS JOIN LATERAL pg_catalog.aclexplode(att.attacl) AS a
      WHERE c.relnamespace = (SELECT oid FROM pg_catalog.pg_namespace WHERE nspname = {schema_lit})
        AND c.relname = 'changes' AND c.relkind IN ('r', 'p')
        AND att.attacl IS NOT NULL
     UNION ALL
     SELECT pg_catalog.format('function %s: %s has %s%s', p.oid::pg_catalog.regprocedure::text,
              CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE pg_catalog.quote_ident(pg_catalog.pg_get_userbyid(a.grantee)) END,
              a.privilege_type, CASE WHEN a.is_grantable THEN ' WITH GRANT OPTION' ELSE '' END)
       FROM pg_catalog.pg_proc p
      CROSS JOIN LATERAL pg_catalog.aclexplode(COALESCE(p.proacl, pg_catalog.acldefault('f', p.proowner))) AS a
      WHERE p.pronamespace = (SELECT oid FROM pg_catalog.pg_namespace WHERE nspname = {schema_lit})
        AND p.proname = 'log_event' AND p.prokind = 'f' AND p.pronargs = 3
        AND p.proargtypes = (ARRAY[
          'pg_catalog.text'::pg_catalog.regtype::pg_catalog.oid,
          'pg_catalog.jsonb'::pg_catalog.regtype::pg_catalog.oid,
          'pg_catalog.jsonb'::pg_catalog.regtype::pg_catalog.oid
        ])::pg_catalog.oidvector
        AND a.grantee <> p.proowner
        AND (a.grantee = 0 OR a.is_grantable
             OR pg_catalog.pg_get_userbyid(a.grantee) <> ALL ({app_roles_expr}::pg_catalog.name[]))
     UNION ALL
     SELECT pg_catalog.format('default privileges of %I%s on new %s: %s has %s', pg_catalog.pg_get_userbyid(d.defaclrole),
              CASE WHEN d.defaclnamespace = 0 THEN ''
                   ELSE pg_catalog.format(' in schema %I', (SELECT nspname FROM pg_catalog.pg_namespace WHERE oid = d.defaclnamespace)) END,
              CASE d.defaclobjtype WHEN 'r' THEN 'tables' WHEN 'S' THEN 'sequences' WHEN 'f' THEN 'functions'
                   WHEN 'T' THEN 'types' WHEN 'n' THEN 'schemas' ELSE 'large objects' END,
              CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE pg_catalog.quote_ident(pg_catalog.pg_get_userbyid(a.grantee)) END,
              a.privilege_type)
       FROM pg_catalog.pg_default_acl d
      CROSS JOIN LATERAL pg_catalog.aclexplode(d.defaclacl) AS a
      WHERE d.defaclrole = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = {owner_expr})"
    )
}

/// Makes the privileges on schema `{schema}`, `{schema}.changes` (table and columns) and
/// `{schema}.log_event()` exactly the generated ones (see [`privilege_issues_sql`]), as the owner
/// role and without taking locks on clean refreshes: grants `app_roles` and `reader_roles` theirs,
/// keeps `USAGE` and `SELECT` that the read-only [`READER_ROLES`] were granted, revokes every other
/// privilege, grant option and column privilege, and removes the owner role's default privileges.
/// Stops with `55000` if a privilege is left that the owner role cannot revoke.
#[allow(clippy::too_many_lines)]
fn harden_ddl_acls_sql(schema_lit: &str, app_roles: &[String], reader_roles: &[String]) -> String {
    let app_array = text_array_sql(app_roles);
    let granted_reader_array = text_array_sql(reader_roles);
    let all_readers: Vec<&str> = reader_roles
        .iter()
        .map(String::as_str)
        .chain(READER_ROLES.iter().copied())
        .collect();
    let reader_array = text_array_sql(&all_readers);
    let issues = privilege_issues_sql(schema_lit, "owner_name", "app_roles", "reader_roles");
    let who = "CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE pg_catalog.quote_ident(pg_catalog.pg_get_userbyid(a.grantee)) END";
    let log_event_match = "p.proname = 'log_event'
         AND p.prokind = 'f'
         AND p.pronargs = 3
         AND p.proargtypes = (ARRAY[
           'pg_catalog.text'::pg_catalog.regtype::pg_catalog.oid,
           'pg_catalog.jsonb'::pg_catalog.regtype::pg_catalog.oid,
           'pg_catalog.jsonb'::pg_catalog.regtype::pg_catalog.oid
         ])::pg_catalog.oidvector";
    do_block(&format!(
        "DECLARE
  app_roles text[] := {app_array};
  granted_readers text[] := {granted_reader_array};
  reader_roles text[] := {reader_array};
  owner_name text := pg_catalog.current_setting('auditstream._owner_role');
  target_role text;
  entry record;
  problems text;
BEGIN
  FOR entry IN
    SELECT DISTINCT a.grantee, {who} AS who,
           (a.grantee <> 0 AND pg_catalog.pg_get_userbyid(a.grantee) = ANY ((app_roles || reader_roles)::pg_catalog.name[])) AS allowed
      FROM pg_catalog.pg_namespace n
      CROSS JOIN LATERAL pg_catalog.aclexplode(
        COALESCE(n.nspacl, pg_catalog.acldefault('n', n.nspowner))
      ) AS a
     WHERE n.nspname = {schema_lit}
       AND a.grantee <> n.nspowner
       AND (a.grantee = 0 OR a.privilege_type <> 'USAGE' OR a.is_grantable
            OR pg_catalog.pg_get_userbyid(a.grantee) <> ALL ((app_roles || reader_roles)::pg_catalog.name[]))
     ORDER BY a.grantee
  LOOP
    IF entry.allowed THEN
      EXECUTE pg_catalog.format('REVOKE CREATE ON SCHEMA %I FROM %s CASCADE', {schema_lit}, entry.who);
      EXECUTE pg_catalog.format('REVOKE GRANT OPTION FOR USAGE ON SCHEMA %I FROM %s CASCADE', {schema_lit}, entry.who);
    ELSE
      EXECUTE pg_catalog.format('REVOKE ALL ON SCHEMA %I FROM %s CASCADE', {schema_lit}, entry.who);
    END IF;
  END LOOP;

  FOR entry IN
    SELECT g.grantee, g.who,
           (g.grantee <> 0 AND pg_catalog.pg_get_userbyid(g.grantee) = ANY ((app_roles || reader_roles)::pg_catalog.name[])) AS allowed,
           pg_catalog.bool_or(NOT g.is_column AND g.privilege_type = 'SELECT') AS had_select
      FROM (
        SELECT a.grantee, {who} AS who, a.privilege_type, a.is_grantable, false AS is_column
          FROM pg_catalog.pg_class c
          JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
          CROSS JOIN LATERAL pg_catalog.aclexplode(
            COALESCE(c.relacl, pg_catalog.acldefault('r', c.relowner))
          ) AS a
         WHERE n.nspname = {schema_lit}
           AND c.relname = 'changes'
           AND c.relkind IN ('r', 'p')
           AND a.grantee <> c.relowner
        UNION ALL
        SELECT a.grantee, {who} AS who, a.privilege_type, a.is_grantable, true AS is_column
          FROM pg_catalog.pg_class c
          JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
          JOIN pg_catalog.pg_attribute att
            ON att.attrelid = c.oid
           AND att.attnum > 0
           AND NOT att.attisdropped
           AND att.attacl IS NOT NULL
          CROSS JOIN LATERAL pg_catalog.aclexplode(att.attacl) AS a
         WHERE n.nspname = {schema_lit}
           AND c.relname = 'changes'
           AND c.relkind IN ('r', 'p')
      ) AS g
     GROUP BY g.grantee, g.who
    HAVING pg_catalog.bool_or(
             g.is_column OR g.grantee = 0 OR g.privilege_type <> 'SELECT' OR g.is_grantable
             OR pg_catalog.pg_get_userbyid(g.grantee) <> ALL ((app_roles || reader_roles)::pg_catalog.name[]))
     ORDER BY g.grantee
  LOOP
    EXECUTE pg_catalog.format('REVOKE ALL ON TABLE %I.changes FROM %s CASCADE', {schema_lit}, entry.who);
    IF entry.allowed AND entry.had_select THEN
      EXECUTE pg_catalog.format('GRANT SELECT ON TABLE %I.changes TO %s', {schema_lit}, entry.who);
    END IF;
  END LOOP;

  FOR entry IN
    SELECT DISTINCT a.grantee, {who} AS who,
           (a.grantee <> 0 AND pg_catalog.pg_get_userbyid(a.grantee) = ANY (app_roles::pg_catalog.name[])) AS allowed
      FROM pg_catalog.pg_proc p
      JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
      CROSS JOIN LATERAL pg_catalog.aclexplode(
        COALESCE(p.proacl, pg_catalog.acldefault('f', p.proowner))
      ) AS a
     WHERE n.nspname = {schema_lit}
       AND {log_event_match}
       AND a.grantee <> p.proowner
       AND (a.grantee = 0 OR a.is_grantable
            OR pg_catalog.pg_get_userbyid(a.grantee) <> ALL (app_roles::pg_catalog.name[]))
     ORDER BY a.grantee
  LOOP
    IF entry.allowed THEN
      EXECUTE pg_catalog.format('REVOKE GRANT OPTION FOR EXECUTE ON FUNCTION %I.log_event(text, jsonb, jsonb) FROM %s CASCADE', {schema_lit}, entry.who);
    ELSE
      EXECUTE pg_catalog.format('REVOKE ALL ON FUNCTION %I.log_event(text, jsonb, jsonb) FROM %s CASCADE', {schema_lit}, entry.who);
    END IF;
  END LOOP;

  FOREACH target_role IN ARRAY app_roles || granted_readers LOOP
    IF NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_namespace n
      CROSS JOIN LATERAL pg_catalog.aclexplode(
        COALESCE(n.nspacl, pg_catalog.acldefault('n', n.nspowner))
      ) AS a
       WHERE n.nspname = {schema_lit}
         AND a.grantee <> 0
         AND pg_catalog.pg_get_userbyid(a.grantee) = target_role::pg_catalog.name
         AND a.privilege_type = 'USAGE'
    ) THEN
      EXECUTE pg_catalog.format('GRANT USAGE ON SCHEMA %I TO %I', {schema_lit}, target_role);
    END IF;
    IF NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_class c
      JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
      CROSS JOIN LATERAL pg_catalog.aclexplode(
        COALESCE(c.relacl, pg_catalog.acldefault('r', c.relowner))
      ) AS a
       WHERE n.nspname = {schema_lit}
         AND c.relname = 'changes'
         AND a.grantee <> 0
         AND pg_catalog.pg_get_userbyid(a.grantee) = target_role::pg_catalog.name
         AND a.privilege_type = 'SELECT'
    ) THEN
      EXECUTE pg_catalog.format('GRANT SELECT ON TABLE %I.changes TO %I', {schema_lit}, target_role);
    END IF;
    IF target_role = ANY (app_roles) AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_proc p
      JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
      CROSS JOIN LATERAL pg_catalog.aclexplode(
        COALESCE(p.proacl, pg_catalog.acldefault('f', p.proowner))
      ) AS a
       WHERE n.nspname = {schema_lit}
         AND {log_event_match}
         AND a.grantee <> 0
         AND pg_catalog.pg_get_userbyid(a.grantee) = target_role::pg_catalog.name
         AND a.privilege_type = 'EXECUTE'
    ) THEN
      EXECUTE pg_catalog.format(
        'GRANT EXECUTE ON FUNCTION %I.log_event(text, jsonb, jsonb) TO %I',
        {schema_lit},
        target_role
      );
    END IF;
  END LOOP;

  FOR entry IN
    SELECT d.defaclnamespace, d.defaclobjtype, {who} AS who,
           CASE d.defaclobjtype WHEN 'r' THEN 'TABLES' WHEN 'S' THEN 'SEQUENCES' WHEN 'f' THEN 'FUNCTIONS'
                WHEN 'T' THEN 'TYPES' WHEN 'n' THEN 'SCHEMAS' ELSE 'LARGE OBJECTS' END AS objects,
           CASE WHEN d.defaclnamespace = 0 THEN ''
                ELSE pg_catalog.format(' IN SCHEMA %I', (SELECT nspname FROM pg_catalog.pg_namespace WHERE oid = d.defaclnamespace)) END AS scope
      FROM pg_catalog.pg_default_acl d
      CROSS JOIN LATERAL pg_catalog.aclexplode(d.defaclacl) AS a
     WHERE d.defaclrole = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = owner_name)
     ORDER BY d.defaclnamespace, d.defaclobjtype, a.grantee
  LOOP
    EXECUTE pg_catalog.format('ALTER DEFAULT PRIVILEGES FOR ROLE %I%s REVOKE ALL ON %s FROM %s',
      owner_name, entry.scope, entry.objects, entry.who);
  END LOOP;
  FOR entry IN
    SELECT d.defaclobjtype,
           CASE d.defaclobjtype WHEN 'r' THEN 'TABLES' WHEN 'S' THEN 'SEQUENCES' WHEN 'f' THEN 'FUNCTIONS'
                WHEN 'T' THEN 'TYPES' WHEN 'n' THEN 'SCHEMAS' ELSE 'LARGE OBJECTS' END AS objects
      FROM pg_catalog.pg_default_acl d
     WHERE d.defaclrole = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = owner_name)
       AND d.defaclnamespace = 0
     ORDER BY d.defaclobjtype
  LOOP
    EXECUTE pg_catalog.format('ALTER DEFAULT PRIVILEGES FOR ROLE %I GRANT ALL ON %s TO %I', owner_name, entry.objects, owner_name);
    IF entry.defaclobjtype = 'f' THEN
      EXECUTE pg_catalog.format('ALTER DEFAULT PRIVILEGES FOR ROLE %I GRANT EXECUTE ON FUNCTIONS TO PUBLIC', owner_name);
    ELSIF entry.defaclobjtype = 'T' THEN
      EXECUTE pg_catalog.format('ALTER DEFAULT PRIVILEGES FOR ROLE %I GRANT USAGE ON TYPES TO PUBLIC', owner_name);
    END IF;
  END LOOP;

  SELECT pg_catalog.string_agg(x.issue, '; ' ORDER BY x.issue) INTO problems FROM ({issues}) AS x;
  IF problems IS NOT NULL THEN
    RAISE EXCEPTION 'Auditstream cannot reset the privileges on its objects: %', problems
      USING ERRCODE = '55000',
            HINT = 'Another role granted these. Have that role or a superuser revoke them, and run the migration again.';
  END IF;
END"
    ))
}

/// Creates a history index unless one with this name exists. `CREATE INDEX IF NOT EXISTS`
/// takes a SHARE lock on `changes` and every partition before it checks the name, and a
/// migration holds that lock until it commits, blocking every audited write meanwhile.
fn history_index_sql(schema_q: &str, schema_lit: &str, name: &str, definition: &str) -> String {
    do_block(&format!(
        "BEGIN
  IF NOT EXISTS (SELECT 1 FROM pg_catalog.pg_class c
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                 WHERE n.nspname = {schema_lit} AND c.relname = '{name}') THEN
    CREATE INDEX IF NOT EXISTS {name} ON {schema_q}.changes {definition};
  END IF;
END"
    ))
}

pub(crate) fn do_block(body: &str) -> String {
    // A quoted schema identifier or role name can itself contain `$$` or any fixed tag.
    // Pick a collision-free dollar-quote delimiter dynamically so `DO` blocks can never
    // terminate early and stay immune to `standard_conforming_strings = off`.
    if !body.contains("$$") {
        return format!("DO $$\n{body}\n$$");
    }
    for candidate in ["$do$", "$audit_do$", "$auditstream_do$"] {
        if !body.contains(candidate) {
            return format!("DO {candidate}\n{body}\n{candidate}");
        }
    }
    let mut suffix: u64 = 1;
    loop {
        let candidate = format!("$auditstream_do_{suffix}$");
        if !body.contains(&candidate) {
            return format!("DO {candidate}\n{body}\n{candidate}");
        }
        suffix = suffix.saturating_add(1);
    }
}

fn log_event_sql(schema_q: &str) -> String {
    let body = format!(
        "DECLARE\n  \
  resolved record;\n  \
  v_event_id uuid;\n\
BEGIN\n  \
  IF action IS NULL\n     \
     OR pg_catalog.char_length(action) < 1\n     \
     OR pg_catalog.char_length(action) > 64\n     \
     OR pg_catalog.regexp_like(action COLLATE pg_catalog.\"C\", E'[\\\\x01-\\\\x1f\\\\x7f\\\\u0080-\\\\u009f]')\n     \
     OR pg_catalog.btrim(\n          \
          action,\n          \
          E' \\t\\n\\r\\f\\x0b\\u0085\\u00a0\\u1680\\u2000\\u2001\\u2002\\u2003\\u2004\\u2005\\u2006\\u2007\\u2008\\u2009\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000'\n        \
        ) COLLATE pg_catalog.\"C\" <> action COLLATE pg_catalog.\"C\"\n     \
     OR pg_catalog.translate(\n          \
          action,\n          \
          'abcdefghijklmnopqrstuvwxyz',\n          \
          'ABCDEFGHIJKLMNOPQRSTUVWXYZ'\n        \
        ) COLLATE pg_catalog.\"C\" IN ('INSERT', 'UPDATE', 'DELETE', 'TRUNCATE') THEN\n    \
    RAISE EXCEPTION 'auditstream.log_event: invalid action %', action\n      \
      USING ERRCODE = '22023';\n  \
  END IF;\n\n  \
  IF target IS NOT NULL\n     \
     AND pg_catalog.jsonb_typeof(target) IS DISTINCT FROM 'object' THEN\n    \
    RAISE EXCEPTION 'auditstream.log_event: target must be a JSON object or NULL'\n      \
      USING ERRCODE = '22023';\n  \
  END IF;\n\n  \
  IF data IS NOT NULL\n     \
     AND pg_catalog.jsonb_typeof(data) IS DISTINCT FROM 'object' THEN\n    \
    RAISE EXCEPTION 'auditstream.log_event: data must be a JSON object or NULL'\n      \
      USING ERRCODE = '22023';\n  \
  END IF;\n\n  \
  SELECT r.actor, r.context, r.actor_source\n    \
    INTO resolved\n    \
    FROM {schema_q}.resolve_actor() AS r;\n\n  \
  INSERT INTO {schema_q}.changes (\n    \
    source,\n    \
    op,\n    \
    record_id,\n    \
    after,\n    \
    actor,\n    \
    context,\n    \
    actor_source,\n    \
    db_user,\n    \
    schema_version\n  \
  )\n  \
  VALUES (\n    \
    'app',\n    \
    action,\n    \
    target,\n    \
    data,\n    \
    resolved.actor,\n    \
    resolved.context,\n    \
    resolved.actor_source,\n    \
    session_user,\n    \
    1\n  \
  )\n  \
  RETURNING event_id INTO v_event_id;\n\n  \
  RETURN v_event_id;\n\
END"
    );
    let tag = dollar_tag_avoiding(&[schema_q, &body]);
    format!(
        "CREATE OR REPLACE FUNCTION {schema_q}.log_event(\n  \
  action text,\n  \
  target jsonb DEFAULT NULL,\n  \
  data jsonb DEFAULT NULL\n\
)\n\
RETURNS uuid\n\
LANGUAGE plpgsql\n\
SECURITY DEFINER\n\
SET search_path = pg_catalog, pg_temp\n\
AS {tag}\n\
{body}\n\
{tag}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dollar_tag_avoids_delimiter_collision_in_schema_name() {
        let stmts = generate(&DdlOptions::new("audit$fn$stream", vec![]));
        let log_event = stmts
            .iter()
            .find(|s| s.starts_with("CREATE OR REPLACE FUNCTION "))
            .expect("log_event emitted");
        assert!(
            log_event.contains("AS $auditfn$"),
            "expected fallback tag $auditfn$, got: {log_event}"
        );

        // Exhausting every fixed fallback tag plus `_1` exercises the dynamic retry loop (`_2`).
        let all_fixed_fn = "$fn$$auditfn$$auditstream_fn$$asfn$$auditstream_body$$auditstream_fn_body$$auditstream_fn_1$";
        let stmts_all = generate(&DdlOptions::new(all_fixed_fn, vec![]));
        let log_event_all = stmts_all
            .iter()
            .find(|s| s.starts_with("CREATE OR REPLACE FUNCTION "))
            .expect("log_event emitted");
        assert!(
            log_event_all.contains("AS $auditstream_fn_2$\n")
                && log_event_all.ends_with("\n$auditstream_fn_2$"),
            "expected dynamic tag $auditstream_fn_2$, got: {log_event_all}"
        );
        assert_eq!(
            log_event_all.matches("$auditstream_fn_2$").count(),
            2,
            "dollar tag must appear only as opening and closing delimiters"
        );
    }

    #[test]
    fn do_block_uses_collision_free_dollar_quotes_even_when_all_fixed_tags_appear() {
        let simple = do_block("BEGIN NULL; END");
        assert_eq!(simple, "DO $$\nBEGIN NULL; END\n$$");

        let with_empty_tag = do_block("BEGIN PERFORM '$$'; END");
        assert_eq!(with_empty_tag, "DO $do$\nBEGIN PERFORM '$$'; END\n$do$");

        let all_fixed_do =
            "BEGIN PERFORM '$$$do$$audit_do$$auditstream_do$$auditstream_do_1$'; END";
        let wrapped = do_block(all_fixed_do);
        assert!(
            wrapped.starts_with("DO $auditstream_do_2$\n")
                && wrapped.ends_with("\n$auditstream_do_2$"),
            "expected dynamic $auditstream_do_2$ tag, got: {wrapped}"
        );
        assert_eq!(wrapped.matches("$auditstream_do_2$").count(), 2);

        // Adversarial app_roles with `$$` and `$do$` cannot break out of harden_ddl_acls_sql.
        let stmts = generate(&DdlOptions::new(
            DEFAULT_SCHEMA,
            vec!["evil$$$do$$audit_do$$auditstream_do$role".to_owned()],
        ));
        let acl_stmt = stmts
            .iter()
            .find(|s| s.contains("reader_roles text[]"))
            .expect("harden_ddl_acls_sql emitted");
        assert!(
            acl_stmt.starts_with("DO $auditstream_do_1$\n")
                && acl_stmt.ends_with("\n$auditstream_do_1$"),
            "expected dynamic tag on harden_ddl_acls_sql, got: {acl_stmt}"
        );
        assert_eq!(acl_stmt.matches("$auditstream_do_1$").count(), 2);

        // Adversarial schema names with all fixed DO tags also use dynamic tags in toast_compression_sql.
        let evil_schema_stmts = generate(&DdlOptions::new(
            "s$$$do$$audit_do$$auditstream_do$",
            vec![],
        ));
        let toast_stmt = evil_schema_stmts
            .iter()
            .find(|s| s.contains("default_toast_compression"))
            .expect("toast_compression_sql emitted");
        assert!(
            toast_stmt.starts_with("DO $auditstream_do_1$\n")
                && toast_stmt.ends_with("\n$auditstream_do_1$"),
            "expected dynamic tag on toast_compression_sql, got: {toast_stmt}"
        );
        assert_eq!(toast_stmt.matches("$auditstream_do_1$").count(), 2);

        let brin_stmt = evil_schema_stmts
            .iter()
            .find(|s| s.contains("SET (autosummarize = on)"))
            .expect("brin_autosummarize_sql emitted");
        assert!(
            brin_stmt.starts_with("DO $auditstream_do_1$\n")
                && brin_stmt.ends_with("\n$auditstream_do_1$"),
            "expected dynamic tag on brin_autosummarize_sql, got: {brin_stmt}"
        );
        assert_eq!(brin_stmt.matches("$auditstream_do_1$").count(), 2);
    }

    #[test]
    fn validate_schema_name_accepts_safe_identifiers_and_rejects_breakouts() {
        for valid in [
            "a",
            "pg",
            "auditstream",
            "custom_audit",
            "_audit_2",
            "AuditStream_V2",
            &"a".repeat(MAX_IDENTIFIER_BYTES),
        ] {
            assert!(
                validate_schema_name(valid).is_ok(),
                "expected valid schema {valid:?}"
            );
        }

        for invalid in [
            "",
            " ",
            "123audit",
            "audit-stream",
            "audit.stream",
            "audit$$stream",
            "audit$fn$stream",
            "audit\"stream",
            "audit'stream",
            "audit; DROP TABLE x;--",
            "audit\nstream",
            "audit\0stream",
            "pg_audit",
            "PG_audit",
            "pg_catalog",
            "information_schema",
            "INFORMATION_SCHEMA",
            &"a".repeat(MAX_IDENTIFIER_BYTES + 1),
        ] {
            assert!(
                validate_schema_name(invalid).is_err(),
                "expected invalid schema {invalid:?}"
            );
        }
    }

    #[test]
    fn quote_literal_escapes_backslashes_with_e_string_for_standard_conforming_strings_off() {
        assert_eq!(quote_literal("auditstream"), "'auditstream'");
        assert_eq!(quote_literal("it's"), "'it''s'");
        assert_eq!(quote_literal(r"a\b"), r"E'a\\b'");
        assert_eq!(
            quote_literal(r"t\'); DROP TABLE x;--"),
            r"E't\\''); DROP TABLE x;--'"
        );
    }

    #[test]
    fn generate_canonicalizes_app_roles_order_and_duplicates() {
        let a = generate(&DdlOptions::new(
            DEFAULT_SCHEMA,
            vec!["z_app".into(), "a_app".into(), "z_app".into()],
        ));
        let b = generate(&DdlOptions::new(
            DEFAULT_SCHEMA,
            vec!["a_app".into(), "z_app".into()],
        ));
        assert_eq!(a, b);
    }
}
