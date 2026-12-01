//! PostgreSQL introspection, DDL and trigger generation, migration writers and history reader.

pub mod ddl;
pub mod introspect;
pub mod migrations;
pub mod partitions;
pub mod reader;
pub(crate) mod rls;
pub mod triggers;
pub mod verify;

use std::borrow::Cow;
use std::net::IpAddr;
use std::str::FromStr;
use std::time::Duration;

use sqlx::ConnectOptions as _;
pub use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgConnection, PgPoolOptions, PgSslMode};
use sqlx::{Postgres, Transaction};
use thiserror::Error;
use tokio as _;

/// Crate identifier retained for workspace smoke checks.
pub const CRATE_NAME: &str = "auditstream-pg";

/// `search_path` that every transaction Auditstream opens runs with: only the system catalogs
/// and the session's own temporary schema, so its queries never bind an operator, function or
/// relation that another role created in a schema on the session's `search_path`.
pub const PINNED_SEARCH_PATH: &str = "pg_catalog, pg_temp";

/// Pins [`PINNED_SEARCH_PATH`] for the rest of the transaction open on `conn`.
///
/// The setting is transaction-local (`SET LOCAL`): it ends with the transaction, whether it
/// commits or rolls back, so it never stays on the session. A transaction-mode connection
/// pooler therefore never hands it to another client, and every transaction Auditstream opens
/// pins it again.
pub(crate) async fn pin_search_path(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::raw_sql("SET LOCAL search_path = pg_catalog, pg_temp")
        .execute(conn)
        .await
        .map(|_| ())
}

/// Begins a transaction on `pool` and pins its `search_path` ([`pin_search_path`]).
pub(crate) async fn begin_pinned(
    pool: &PgPool,
) -> Result<Transaction<'static, Postgres>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    pin_search_path(&mut tx).await?;
    Ok(tx)
}

/// Default maximum pool size opened by [`connect`].
const DEFAULT_MAX_CONNECTIONS: u32 = 5;

/// Default connection acquisition timeout used by [`connect`].
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// TLS enforcement posture applied to non-loopback PostgreSQL hosts by [`connect_with_options`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum TlsPolicy {
    /// Emit a `tracing::warn!` diagnostic when connecting to a non-loopback TCP host without
    /// `sslmode=verify-full`, while preserving backwards compatibility.
    #[default]
    WarnInsecure,
    /// Refuse connections to non-loopback TCP hosts unless `sslmode=verify-full` is configured.
    RequireVerifyFull,
}

/// TLS options for [`connect_with_options`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConnectOptions {
    /// TLS enforcement policy applied before opening a connection to non-loopback TCP hosts.
    pub tls_policy: TlsPolicy,
}

impl ConnectOptions {
    /// Creates [`ConnectOptions`] with the specified [`TlsPolicy`].
    #[must_use]
    pub const fn with_tls_policy(tls_policy: TlsPolicy) -> Self {
        Self { tls_policy }
    }

    /// Creates [`ConnectOptions`] with strict `sslmode=verify-full` enforcement on non-loopback hosts.
    #[must_use]
    pub const fn require_verify_full() -> Self {
        Self::with_tls_policy(TlsPolicy::RequireVerifyFull)
    }
}

/// Error returned by [`connect`] and [`connect_with_options`] when PostgreSQL cannot be reached
/// or fails connection validation.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ConnectError {
    /// The supplied connection string could not be parsed (raw credentials are never echoed).
    #[error("failed to connect to PostgreSQL: invalid connection URL or parameters")]
    InvalidUrl,

    /// Strict TLS policy rejected a non-loopback connection without `sslmode=verify-full`.
    #[error(
        "failed to connect to PostgreSQL: refusing insecure connection to non-loopback host `{host}` with sslmode={ssl_mode}; configure sslmode=verify-full"
    )]
    InsecureTls {
        /// Target PostgreSQL host name or address.
        host: String,
        /// Effective `sslmode` parsed from the connection string.
        ssl_mode: &'static str,
    },

    /// Opening or authenticating the PostgreSQL pool failed.
    #[error("failed to connect to PostgreSQL: {0}")]
    Database(#[from] sqlx::Error),
}

/// Returns `true` when `host` refers solely to a local Unix domain socket path or loopback address.
#[must_use]
pub fn is_local_host(host: &str) -> bool {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return true;
    }
    trimmed.split(',').all(|segment| {
        let h = segment.trim();
        if h.is_empty() || h.starts_with('/') {
            return true;
        }
        let fqdn_stripped = h.strip_suffix('.').unwrap_or(h);
        if fqdn_stripped.eq_ignore_ascii_case("localhost") {
            return true;
        }
        let unbracketed = h
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(h);
        unbracketed
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
    })
}

const fn ssl_mode_name(mode: PgSslMode) -> &'static str {
    match mode {
        PgSslMode::Disable => "disable",
        PgSslMode::Allow => "allow",
        PgSslMode::Prefer => "prefer",
        PgSslMode::Require => "require",
        PgSslMode::VerifyCa => "verify-ca",
        PgSslMode::VerifyFull => "verify-full",
    }
}

fn is_valid_uri_scheme(prefix: &str) -> bool {
    let mut bytes = prefix.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

fn percent_decode_form_key(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                decoded.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                    decoded.push((hi << 4) | lo);
                    i += 3;
                } else {
                    decoded.push(bytes[i]);
                    i += 1;
                }
            }
            byte => {
                decoded.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn is_unrecognized_sqlx_secret_key(raw_key: &str) -> bool {
    let decoded = percent_decode_form_key(raw_key);
    let compact: String = decoded
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect();
    compact.eq_ignore_ascii_case("sslpassword")
        || compact.eq_ignore_ascii_case("ssl-password")
        || compact.eq_ignore_ascii_case("oauth_client_secret")
        || (compact.eq_ignore_ascii_case("password") && decoded != "password")
}

/// Strips unrecognized secret query parameters (`sslpassword`, `ssl-password`,
/// `oauth_client_secret`, and non-exact-lowercase `password` variants) before passing a PostgreSQL
/// URI to `sqlx::PgConnectOptions::from_str`.
///
/// Mirrors WHATWG URL preprocessing (leading/trailing C0+space trimming and global `\t`/`\n`/`\r`
/// stripping before scheme, `?`, `#`, and `%XX` parsing) performed by `url::Url::parse` inside
/// `sqlx-postgres`, including authority-less `postgres:`/`postgresql:` URIs. Exact lowercase
/// `password` is preserved so normal authentication continues to work without triggering `sqlx`
/// warnings.
fn sanitize_database_url_for_sqlx(database_url: &str) -> Cow<'_, str> {
    let trimmed = database_url.trim_matches(|c: char| c <= ' ');
    let normalized: Cow<'_, str> = if trimmed.contains(['\t', '\n', '\r']) {
        Cow::Owned(
            trimmed
                .chars()
                .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
                .collect(),
        )
    } else {
        Cow::Borrowed(trimmed)
    };
    let Some(scheme_end) = normalized.find(':') else {
        return Cow::Borrowed(database_url);
    };
    if !is_valid_uri_scheme(&normalized[..scheme_end]) {
        return Cow::Borrowed(database_url);
    }
    let after_scheme = &normalized[scheme_end + 1..];
    let q_limit = after_scheme.find('#').unwrap_or(after_scheme.len());
    let Some(q_rel) = after_scheme[..q_limit].find('?') else {
        return Cow::Borrowed(database_url);
    };
    let q_pos = scheme_end + 1 + q_rel;
    let after_q = &normalized[q_pos + 1..];
    let (query, fragment) = match after_q.find('#') {
        Some(hash_pos) => (&after_q[..hash_pos], &after_q[hash_pos..]),
        None => (after_q, ""),
    };

    let mut stripped = false;
    let mut kept = Vec::new();
    for pair in query.split('&') {
        if let Some(eq_pos) = pair.find('=')
            && is_unrecognized_sqlx_secret_key(&pair[..eq_pos])
        {
            stripped = true;
            continue;
        }
        kept.push(pair);
    }

    if !stripped {
        return Cow::Borrowed(database_url);
    }

    let mut out = String::with_capacity(normalized.len());
    out.push_str(&normalized[..q_pos]);
    if !kept.is_empty() {
        out.push('?');
        out.push_str(&kept.join("&"));
    }
    out.push_str(fragment);
    Cow::Owned(out)
}

/// Resolves the effective non-local TCP host target for TLS checks, returning `None` for Unix
/// domain sockets and loopback TCP addresses.
///
/// Accounts for `pg_opts.get_socket()` and slash-prefixed Unix socket hosts (which override
/// `hostaddr`), and inspects `hostaddr` / `PGHOSTADDR` via a sanitized clone so `sqlx`'s
/// `to_url_lossy()` can neither panic on local socket/malformed hosts nor suffer `?hostaddr=`
/// username query injection (and never copies the real password into a `Url` buffer).
fn effective_remote_tcp_host(pg_opts: &PgConnectOptions) -> Option<String> {
    let host = pg_opts.get_host();
    if pg_opts.get_socket().is_some() || host.starts_with('/') {
        return None;
    }

    let probe = pg_opts
        .clone()
        .username("u")
        .host("localhost")
        .database("")
        .password("");
    let lossy = probe.to_url_lossy();
    let hostaddr = lossy
        .query_pairs()
        .find_map(|(k, v)| (k == "hostaddr" && !v.is_empty()).then(|| v.into_owned()));

    if let Some(addr) = hostaddr {
        return (!is_local_host(&addr)).then_some(addr);
    }

    (!is_local_host(host)).then(|| host.to_owned())
}

/// Validates TLS posture for parsed `pg_opts` and emits a `tracing::warn!` or returns
/// [`ConnectError::InsecureTls`] as configured by `policy`.
fn enforce_tls_policy(pg_opts: &PgConnectOptions, policy: TlsPolicy) -> Result<(), ConnectError> {
    let Some(remote_host) = effective_remote_tcp_host(pg_opts) else {
        return Ok(());
    };
    let ssl_mode = pg_opts.get_ssl_mode();

    match (policy, ssl_mode) {
        (TlsPolicy::RequireVerifyFull, mode) if !matches!(mode, PgSslMode::VerifyFull) => {
            Err(ConnectError::InsecureTls {
                host: remote_host,
                ssl_mode: ssl_mode_name(mode),
            })
        }
        (
            TlsPolicy::WarnInsecure,
            PgSslMode::Disable | PgSslMode::Allow | PgSslMode::Prefer | PgSslMode::Require,
        ) => {
            tracing::warn!(
                host = %remote_host,
                ssl_mode = ssl_mode_name(ssl_mode),
                "connecting to non-loopback PostgreSQL host without verified TLS certificates; set sslmode=verify-full in your connection URL for production"
            );
            Ok(())
        }
        (TlsPolicy::WarnInsecure, PgSslMode::VerifyCa) => {
            tracing::warn!(
                host = %remote_host,
                ssl_mode = "verify-ca",
                "connecting to non-loopback PostgreSQL host without TLS hostname verification; set sslmode=verify-full in your connection URL for production"
            );
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Connects a [`PgPool`] to `database_url` using CLI-appropriate pool size, timeout, and default
/// TLS warning posture ([`TlsPolicy::WarnInsecure`]).
///
/// Re-exported so callers such as the `auditstream` CLI binary can connect to PostgreSQL and
/// pass `&PgPool` to `auditstream-pg` APIs without depending on `sqlx` directly.
///
/// The pool's sessions keep their own settings. Every `auditstream-pg` function that queries the
/// pool does so in a transaction that pins `search_path` to [`PINNED_SEARCH_PATH`] with
/// `SET LOCAL`, so the pin ends with the transaction and a transaction-mode pooler never hands
/// it to another client. For the same reason it uses no named prepared statements.
///
/// # Errors
///
/// Returns [`ConnectError`] if `database_url` is invalid or PostgreSQL cannot be reached.
pub async fn connect(database_url: &str) -> Result<PgPool, ConnectError> {
    connect_with_options(database_url, &ConnectOptions::default()).await
}

/// Connects a [`PgPool`] to `database_url` applying explicit [`ConnectOptions`].
///
/// # Errors
///
/// Returns [`ConnectError::InvalidUrl`] if `database_url` cannot be parsed,
/// [`ConnectError::InsecureTls`] if [`TlsPolicy::RequireVerifyFull`] rejects a non-loopback host,
/// or [`ConnectError::Database`] if PostgreSQL cannot be reached.
pub async fn connect_with_options(
    database_url: &str,
    options: &ConnectOptions,
) -> Result<PgPool, ConnectError> {
    let sanitized = sanitize_database_url_for_sqlx(database_url);
    let pg_opts = PgConnectOptions::from_str(&sanitized).map_err(|_| ConnectError::InvalidUrl)?;
    enforce_tls_policy(&pg_opts, options.tls_policy)?;
    // Named prepared statements outlive a transaction. A transaction-mode pooler that does not
    // track them (Supabase Supavisor, PgBouncer with `max_prepared_statements = 0`) gives the
    // session to another client, whose statement of the same name then fails.
    let pg_opts = pg_opts.statement_cache_capacity(0);

    PgPoolOptions::new()
        .max_connections(DEFAULT_MAX_CONNECTIONS)
        .acquire_timeout(DEFAULT_CONNECT_TIMEOUT)
        .connect_with(pg_opts)
        .await
        .map_err(ConnectError::Database)
}

/// Re-verify dependency wiring to `auditstream-core`.
pub fn core_crate_name() -> &'static str {
    auditstream_core::CRATE_NAME
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use sqlx::postgres::PgConnectOptions;

    use super::{
        ConnectError, ConnectOptions, TlsPolicy, connect_with_options, effective_remote_tcp_host,
        enforce_tls_policy, is_local_host, sanitize_database_url_for_sqlx,
    };

    struct WarnCounter(Arc<AtomicUsize>);

    impl tracing::Subscriber for WarnCounter {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() == tracing::Level::WARN
        }

        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            if *event.metadata().level() == tracing::Level::WARN {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        fn enter(&self, _span: &tracing::span::Id) {}

        fn exit(&self, _span: &tracing::span::Id) {}
    }

    #[test]
    fn warn_insecure_emits_warning_for_all_unverified_remote_modes_and_stays_silent_for_safe_targets()
     {
        for url in [
            "postgresql://app:pw@db.example.com:5432/prod?sslmode=disable",
            "postgresql://app:pw@db.example.com:5432/prod?sslmode=allow",
            "postgresql://app:pw@db.example.com:5432/prod?sslmode=prefer",
            "postgresql://app:pw@db.example.com:5432/prod?sslmode=require",
            "postgresql://app:pw@db.example.com:5432/prod?sslmode=verify-ca",
            "postgresql://app:pw@localhost:5432/prod?hostaddr=203.0.113.10&sslmode=disable",
        ] {
            let count = Arc::new(AtomicUsize::new(0));
            let opts = PgConnectOptions::from_str(url).expect("parse url");
            tracing::subscriber::with_default(WarnCounter(Arc::clone(&count)), || {
                enforce_tls_policy(&opts, TlsPolicy::WarnInsecure).expect("warn mode allows");
            });
            assert_eq!(
                count.load(Ordering::SeqCst),
                1,
                "expected exactly one WARN for {url}"
            );
        }

        for safe_url in [
            "postgresql://app:pw@db.example.com:5432/prod?sslmode=verify-full",
            "postgresql://app:pw@localhost:5432/prod?sslmode=disable",
            "postgresql://app:pw@localhost.:5432/prod?sslmode=disable",
            "postgresql://app:pw@127.0.0.1:5432/prod?sslmode=disable",
        ] {
            let count = Arc::new(AtomicUsize::new(0));
            let opts = PgConnectOptions::from_str(safe_url).expect("parse safe url");
            tracing::subscriber::with_default(WarnCounter(Arc::clone(&count)), || {
                enforce_tls_policy(&opts, TlsPolicy::WarnInsecure).expect("safe target allows");
            });
            assert_eq!(
                count.load(Ordering::SeqCst),
                0,
                "expected zero warnings for {safe_url}"
            );
        }
    }

    #[test]
    fn is_local_host_distinguishes_loopback_and_unix_sockets_from_remote_hosts() {
        for local in [
            "",
            "/var/run/postgresql",
            "localhost",
            "LOCALHOST",
            "localhost.",
            "127.0.0.1",
            "127.0.0.42",
            "::1",
            "[::1]",
            "0:0:0:0:0:0:0:1",
            "localhost,127.0.0.1",
        ] {
            assert!(is_local_host(local), "expected local host for {local:?}");
        }

        for remote in [
            "db.example.com",
            "postgres",
            "@abstract-socket",
            "localhost..",
            "10.0.0.5",
            "192.168.1.10",
            "2001:db8::1",
            "localhost,db.example.com",
        ] {
            assert!(
                !is_local_host(remote),
                "expected remote host for {remote:?}"
            );
        }
    }

    #[test]
    fn sanitize_strips_unrecognized_secret_query_params_before_sqlx() {
        let raw = " \tpostgresql://app@db.example.com:5432/prod?sslmode=verify-full&sslpassword=KEY_SECRET&ssl-password=DASH_SECRET&oauth_client_secret=OAUTH_SECRET&PASSWORD=UPPER_SECRET&ssl\tpassword=TAB_SECRET&%53slPassword=PCT_SECRET&password=REAL_PW#frag ";
        let sanitized = sanitize_database_url_for_sqlx(raw);
        for leaked in [
            "KEY_SECRET",
            "DASH_SECRET",
            "OAUTH_SECRET",
            "UPPER_SECRET",
            "TAB_SECRET",
            "PCT_SECRET",
        ] {
            assert!(
                !sanitized.contains(leaked),
                "unrecognized secret param {leaked} leaked into sanitized URL: {sanitized}"
            );
        }
        assert!(
            sanitized.contains("password=REAL_PW"),
            "lowercase password param must be preserved for auth: {sanitized}"
        );
        assert!(sanitized.ends_with("#frag"), "fragment lost: {sanitized}");

        // Authority-less URIs, raw tabs/newlines inside `://` or `%XX` escapes, and `%09` inside
        // `password` (which `url::Url` does NOT strip so `sqlx` logs at WARN) must all be stripped.
        for edge in [
            "postgresql:?host=localhost&sslpassword=KEY_SECRET",
            "postgres:prod?oauth_client_secret=KEY_SECRET",
            "postgresql:\t//app@db.example.com/prod?sslpassword=KEY_SECRET",
            "postgresql://app@db.example.com/prod?%5\t3slpassword=KEY_SECRET",
            "postgresql://app@db.example.com/prod?pass%09word=KEY_SECRET",
        ] {
            let cleaned = sanitize_database_url_for_sqlx(edge);
            assert!(
                !cleaned.contains("KEY_SECRET"),
                "edge URI leaked secret into sqlx: {cleaned}"
            );
            assert!(
                PgConnectOptions::from_str(&cleaned).is_ok(),
                "sanitized edge URI must still parse in sqlx: {cleaned}"
            );
        }
    }

    #[test]
    fn tls_policy_handles_hostaddr_bypass_username_injection_and_unix_sockets() {
        // Remote ?hostaddr= overrides localhost and must be treated as non-local!
        let hostaddr_opts = PgConnectOptions::from_str(
            "postgresql://app:pw@localhost/prod?hostaddr=203.0.113.10&sslmode=disable",
        )
        .expect("parse hostaddr URL");
        assert_eq!(
            effective_remote_tcp_host(&hostaddr_opts).as_deref(),
            Some("203.0.113.10")
        );
        let err = enforce_tls_policy(&hostaddr_opts, TlsPolicy::RequireVerifyFull)
            .expect_err("hostaddr bypass must be rejected");
        assert!(matches!(
            err,
            ConnectError::InsecureTls { ref host, ssl_mode: "disable" } if host == "203.0.113.10"
        ));

        // Username query-injection (`?hostaddr=127.0.0.1&`) must NOT bypass remote TLS enforcement.
        for injected in [
            "postgresql://app%3Fhostaddr%3D127.0.0.1%26@db.example.com:5432/prod?sslmode=disable",
            "postgresql://db.example.com:5432/prod?user=app?hostaddr=127.0.0.1%26&sslmode=disable",
            "postgresql://app%3Fhostaddr%3D127.0.0.1%26@localhost:5432/prod?hostaddr=203.0.113.10&sslmode=disable",
        ] {
            let opts = PgConnectOptions::from_str(injected).expect("parse injected URL");
            let err = enforce_tls_policy(&opts, TlsPolicy::RequireVerifyFull)
                .expect_err("username query injection must not bypass RequireVerifyFull");
            assert!(
                matches!(err, ConnectError::InsecureTls { .. }),
                "expected InsecureTls for {injected}, got {err:?}"
            );
        }

        // Local Unix socket URIs (both `socket(...)` and slash-prefixed `host("/var/run/...")`)
        // and malformed `?host=` values must NEVER panic in `effective_remote_tcp_host`.
        let uds_opts = PgConnectOptions::new()
            .host("db.example.com")
            .socket("/var/run/postgresql");
        assert_eq!(effective_remote_tcp_host(&uds_opts), None);
        enforce_tls_policy(&uds_opts, TlsPolicy::RequireVerifyFull)
            .expect("unix domain socket must never be rejected by TCP TLS policy");

        let slash_host_opts = PgConnectOptions::new().host("/var/run/postgresql");
        assert_eq!(effective_remote_tcp_host(&slash_host_opts), None);
        enforce_tls_policy(&slash_host_opts, TlsPolicy::RequireVerifyFull)
            .expect("slash-prefixed socket host must not panic or fail TLS policy");

        for weird in [
            "postgresql:///mydb",
            "postgresql:///?host=bad%20host&sslmode=disable",
            "postgresql:///?user=%5Bbad/&host=db.example.com&sslmode=disable",
        ] {
            let opts = PgConnectOptions::from_str(weird).expect("parse edge URL");
            let _ = effective_remote_tcp_host(&opts);
        }

        // Loopback host is allowed under RequireVerifyFull even with sslmode=disable.
        let local_opts =
            PgConnectOptions::from_str("postgresql://app:pw@127.0.0.1:5432/prod?sslmode=disable")
                .expect("parse local URL");
        assert_eq!(effective_remote_tcp_host(&local_opts), None);
        enforce_tls_policy(&local_opts, TlsPolicy::RequireVerifyFull)
            .expect("loopback host must pass RequireVerifyFull");
    }

    #[tokio::test]
    async fn require_verify_full_rejects_non_loopback_without_verify_full_and_never_echoes_password()
     {
        let secret = "super_secret_pw_123";
        for mode in [
            "",
            "?sslmode=disable",
            "?sslmode=allow",
            "?sslmode=prefer",
            "?sslmode=require",
            "?sslmode=verify-ca",
        ] {
            let url = format!("postgresql://app:{secret}@db.example.com:5432/prod{mode}");
            let err = connect_with_options(&url, &ConnectOptions::require_verify_full())
                .await
                .expect_err("non-loopback without verify-full must fail");
            assert!(
                matches!(err, ConnectError::InsecureTls { ref host, .. } if host == "db.example.com"),
                "unexpected error for {mode:?}: {err:?}"
            );
            assert!(
                !err.to_string().contains(secret),
                "error leaked secret: {err}"
            );
        }

        // Hostaddr bypass must also fail via connect_with_options without echoing password.
        let hostaddr_url = format!(
            "postgresql://app:{secret}@localhost:5432/prod?hostaddr=203.0.113.10&sslmode=disable"
        );
        let err = connect_with_options(&hostaddr_url, &ConnectOptions::require_verify_full())
            .await
            .expect_err("hostaddr non-loopback without verify-full must fail");
        assert!(matches!(
            err,
            ConnectError::InsecureTls { ref host, .. } if host == "203.0.113.10"
        ));
        assert!(!err.to_string().contains(secret));

        // Invalid URL and libpq KV errors must also never echo embedded passwords.
        for bad_url in [
            format!("postgresql://app:{secret}@db.example.com:notaport/prod"),
            format!("host=db.example.com password={secret} dbname=prod"),
        ] {
            let err = connect_with_options(&bad_url, &ConnectOptions::default())
                .await
                .expect_err("invalid URL must fail");
            assert!(matches!(err, ConnectError::InvalidUrl));
            assert!(!err.to_string().contains(secret));
        }
    }
}
