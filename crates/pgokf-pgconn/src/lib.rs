// SPDX-License-Identifier: AGPL-3.0-only
//! Shared PostgreSQL connection helper for the `pgokf` companions.
//!
//! Every companion connects through this crate, in one of two ways:
//!
//! - **A pool** ([`Pool`]) for the long-running servers (`pgokf-web`,
//!   `pgokf-mcp`): each request borrows a connection, a connection the server
//!   or a proxy closed is replaced on the next checkout instead of handed out
//!   again, and every new connection is set up from one [`Session`] (tenant,
//!   statement and lock bounds) before it is used.
//! - **A single connection** ([`connect`]) for work that runs and ends
//!   (`pgokf-ingest`, `pgokf-embed`, one connection per pass) or that must
//!   keep one session for its whole run (`pgokf-confluence`, which holds a
//!   session-level bundle lock), set up from the same [`Session`].
//!
//! Historically each companion hard-coded `NoTls`, so an operator who
//! required an encrypted link (`sslmode=require`) could not connect at all.
//! This crate centralizes the connect step, adds **optional** TLS, and owns
//! the one tenant-scoping step every companion applies ([`set_tenant`]):
//!
//! - **`NoTls` stays the default** - a local Unix-socket or trusted-network
//!   deployment is unchanged and links in plaintext, negotiating no TLS.
//! - TLS is negotiated only when the operator asks for it: an `sslmode=require`
//!   in the connection string, or an explicit `--tls` flag threaded in as
//!   `force_tls`. The link then uses `rustls` with the platform trust store to
//!   verify the server certificate chain and host name.
//! - **`--tls` is a requirement, not a preference.** [`connection_config`]
//!   raises a weaker `sslmode` (`disable`, or the default `prefer`) to
//!   `require`, so a server that declines TLS is refused before any startup
//!   message - user name, database, or password exchange - crosses the wire.
//!
//! The crate reuses the `rustls` stack that `object_store -> reqwest` already
//! pulls into the workspace, so it introduces no new cryptographic dependency
//! and `cargo deny` stays green.

// The prose names products (PostgreSQL, TLS, rustls, ...); backticking each
// occurrence would harm readability more than it helps.
#![allow(clippy::doc_markdown)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_postgres::config::SslMode;
use tokio_postgres::tls::{MakeTlsConnect, TlsConnect};
use tokio_postgres::{AsyncMessage, Client, Config, NoTls, Notification, Socket};
use tokio_postgres_rustls::MakeRustlsConnect;

mod pool;

pub use deadpool_postgres::{PoolError, TimeoutType};
pub use pool::{Borrowed, Pool, PoolSettings, Session, TransactionError};

/// Default TCP keepalive settings applied to every companion connection so
/// cloud load balancers (such as Azure Load Balancer's 4-minute idle timeout)
/// do not silently drop long-running sessions.
const DEFAULT_KEEPALIVE_IDLE: Duration = Duration::from_secs(30);
const DEFAULT_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
const DEFAULT_KEEPALIVE_RETRIES: u32 = 3;

/// Scope the session to one pgokf tenant: sets the `pgokf.tenant` GUC for the
/// connection (session-wide, not transaction-local), so every later catalog
/// call sees and touches only that tenant's rows through row-level security,
/// and satisfies a catalog whose `require_tenant` policy is on. Every
/// companion applies its `--tenant` / `OKF_TENANT` through this one helper.
///
/// # Errors
///
/// Returns an error if the `set_config` call fails.
pub async fn set_tenant(client: &Client, tenant: &str) -> Result<()> {
    client
        .execute(
            "SELECT pg_catalog.set_config('pgokf.tenant', $1, false)",
            &[&tenant],
        )
        .await
        .context("failed to set pgokf.tenant")?;
    Ok(())
}

/// Scope the current transaction to one pgokf tenant (`is_local = true`), safe
/// for transaction-pooled deployments (such as PgBouncer transaction mode).
///
/// # Errors
///
/// Returns an error if the `set_config` call fails.
pub async fn set_tenant_local(client: &Client, tenant: &str) -> Result<()> {
    client
        .execute(
            "SELECT pg_catalog.set_config('pgokf.tenant', $1, true)",
            &[&tenant],
        )
        .await
        .context("failed to set transaction-local pgokf.tenant")?;
    Ok(())
}

/// Connect to PostgreSQL, returning the [`Client`] and the [`JoinHandle`] of the
/// background task driving the connection's protocol future.
///
/// TLS is required when `force_tls` is set (the companion's `--tls` flag) or
/// the connection string's `sslmode` is `require`; otherwise the link uses
/// `NoTls` (the default), exactly as before. See [`connection_config`] for why
/// forcing TLS also rewrites the `sslmode`. Custom enterprise root CAs can be
/// supplied via `sslrootcert` in the connection string or the `OKF_PG_CA_CERT`
/// / `PGSSLROOTCERT` environment variables.
///
/// # Errors
///
/// Returns an error if the connection string cannot be parsed, the TLS trust
/// store cannot be built, or the connection cannot be established - including
/// when TLS is required and the server declines it.
pub async fn connect(database_url: &str, force_tls: bool) -> Result<(Client, JoinHandle<()>)> {
    let (cleaned_url, sslrootcert) = extract_sslrootcert(database_url);
    let config = connection_config(&cleaned_url, force_tls)?;

    if should_use_tls(config.get_ssl_mode(), force_tls) {
        let tls = rustls_connector_with_ca(sslrootcert.as_deref())?;
        spawn_connection(&config, tls).await
    } else {
        spawn_connection(&config, NoTls).await
    }
}

/// Bounded notification queue size for [`connect_listener`]. Coalescing full
/// bursts avoids back-pressuring the PostgreSQL protocol loop while callers
/// reconcile current state on wakeup.
const LISTENER_CHANNEL_CAPACITY: usize = 64;

/// Maximum length of a PostgreSQL `LISTEN`/`NOTIFY` channel identifier.
const MAX_LISTEN_CHANNEL_LEN: usize = 63;

/// Validate that `channel` is a safe unquoted PostgreSQL identifier suitable
/// for `LISTEN <channel>` (matching `pgokf`'s `notify_channel` validation).
///
/// # Errors
///
/// Returns an error if `channel` is empty, longer than 63 bytes, does not start
/// with an ASCII letter or underscore, or contains non-identifier characters.
pub fn validate_listen_channel(channel: &str) -> Result<()> {
    if channel.is_empty() || channel.len() > MAX_LISTEN_CHANNEL_LEN {
        bail!(
            "listen channel must be between 1 and {MAX_LISTEN_CHANNEL_LEN} ASCII identifier bytes"
        );
    }
    let mut bytes = channel.bytes();
    let Some(first) = bytes.next() else {
        bail!("listen channel must not be empty");
    };
    if !(first.is_ascii_alphabetic() || first == b'_')
        || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        bail!(
            "listen channel '{channel}' must be a safe PostgreSQL identifier \
             ([A-Za-z_][A-Za-z0-9_]*)"
        );
    }
    Ok(())
}

/// Subscribe a connection created by [`connect_listener`] to a validated
/// PostgreSQL `LISTEN`/`NOTIFY` channel using static SQL and a bound parameter.
///
/// # Errors
///
/// Returns an error if `channel` is not a valid PostgreSQL identifier or if
/// subscribing fails.
pub async fn listen(client: &Client, channel: &str) -> Result<()> {
    validate_listen_channel(channel)?;
    client
        .execute(
            "SELECT pg_catalog.set_config('pgokf.listen_channel', $1, false)",
            &[&channel],
        )
        .await
        .context("setting pgokf.listen_channel")?;
    client
        .batch_execute(
            "DO $$ BEGIN EXECUTE pg_catalog.format('LISTEN %I', pg_catalog.current_setting('pgokf.listen_channel')); END $$;",
        )
        .await
        .with_context(|| format!("subscribing to PostgreSQL channel '{channel}'"))?;
    Ok(())
}

/// Connect to PostgreSQL and forward asynchronous `LISTEN`/`NOTIFY` messages on
/// the returned channel until the connection closes.
///
/// Uses the same TLS and TCP keepalive policy as [`connect`].
///
/// # Errors
///
/// Returns an error if the connection string cannot be parsed, the TLS trust
/// store cannot be built, or the connection cannot be established.
pub async fn connect_listener(
    database_url: &str,
    force_tls: bool,
) -> Result<(Client, mpsc::Receiver<Notification>, JoinHandle<()>)> {
    let (cleaned_url, sslrootcert) = extract_sslrootcert(database_url);
    let config = connection_config(&cleaned_url, force_tls)?;

    if should_use_tls(config.get_ssl_mode(), force_tls) {
        let tls = rustls_connector_with_ca(sslrootcert.as_deref())?;
        spawn_listener_connection(&config, tls).await
    } else {
        spawn_listener_connection(&config, NoTls).await
    }
}

/// Extract an optional `sslrootcert` parameter from a URI or key-value
/// connection string (which `tokio-postgres` itself ignores or rejects) and
/// return the cleaned connection string alongside the extracted path.
pub(crate) fn extract_sslrootcert(database_url: &str) -> (String, Option<PathBuf>) {
    if database_url.starts_with("postgres://") || database_url.starts_with("postgresql://") {
        let Some((base, query)) = database_url.split_once('?') else {
            return (database_url.to_owned(), None);
        };
        let mut kept = Vec::new();
        let mut cert = None;
        for pair in query.split('&') {
            if let Some(value) = pair.strip_prefix("sslrootcert=") {
                if !value.is_empty() {
                    cert = Some(PathBuf::from(percent_decode_simple(value)));
                }
            } else if !pair.is_empty() {
                kept.push(pair);
            }
        }
        let rebuilt = if kept.is_empty() {
            base.to_owned()
        } else {
            format!("{base}?{}", kept.join("&"))
        };
        return (rebuilt, cert);
    }
    let mut kept = Vec::new();
    let mut cert = None;
    for token in database_url.split_whitespace() {
        if let Some(value) = token.strip_prefix("sslrootcert=") {
            let trimmed = value.trim_matches('\'');
            if !trimmed.is_empty() {
                cert = Some(PathBuf::from(trimmed));
            }
        } else {
            kept.push(token);
        }
    }
    if cert.is_some() {
        (kept.join(" "), cert)
    } else {
        (database_url.to_owned(), None)
    }
}

fn percent_decode_simple(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parse a libpq-style connection string into a `tokio-postgres` [`Config`],
/// for callers that build their own connection pool on the same settings.
///
/// # Errors
///
/// Returns an error when the string is not a valid connection string.
pub fn parse_config(database_url: &str) -> Result<Config> {
    let (cleaned, _) = extract_sslrootcert(database_url);
    cleaned
        .parse()
        .context("parsing the PostgreSQL connection string")
}

/// Parse a connection string and apply the companion's TLS and TCP keepalive
/// policies: the [`Config`] every connection - single or pooled - must be built
/// from.
///
/// With `force_tls`, an `sslmode` weaker than `require` is raised to it.
/// Choosing a TLS connector is not enough on its own: under `prefer` (the
/// libpq default when no `sslmode` is given) `tokio-postgres` falls back to
/// plaintext when the server answers the TLS request with "no", and under
/// `disable` it never asks. Either would send the startup message and
/// credentials in clear text despite an explicit `--tls`. Without
/// `force_tls`, the string's own `sslmode` stands unchanged.
///
/// # Errors
///
/// Returns an error when the string is not a valid connection string.
pub fn connection_config(database_url: &str, force_tls: bool) -> Result<Config> {
    let mut config = parse_config(database_url)?;
    if force_tls && matches!(config.get_ssl_mode(), SslMode::Disable | SslMode::Prefer) {
        config.ssl_mode(SslMode::Require);
    }
    // Enable TCP keepalives so idle connections survive cloud load balancers
    // (e.g., Azure Load Balancer's 4-minute idle timeout).
    config
        .keepalives(true)
        .keepalives_idle(DEFAULT_KEEPALIVE_IDLE)
        .keepalives_interval(DEFAULT_KEEPALIVE_INTERVAL)
        .keepalives_retries(DEFAULT_KEEPALIVE_RETRIES);
    Ok(config)
}

/// The rustls-backed TLS connector [`connect`] uses, for callers that build a
/// pool and need the same trust configuration (native roots, optional custom
/// corporate CA from `OKF_PG_CA_CERT` / `PGSSLROOTCERT`, aws-lc-rs).
///
/// # Errors
///
/// Returns an error when the root store cannot be loaded or the custom CA file
/// cannot be read.
pub fn rustls_connector() -> Result<MakeRustlsConnect> {
    rustls_connector_with_ca(None)
}

/// Build a rustls TLS connector honoring an explicit `sslrootcert` path (or
/// falling back to `OKF_PG_CA_CERT` / `PGSSLROOTCERT`) on top of platform
/// native roots.
///
/// # Errors
///
/// Returns an error when the custom CA file cannot be read/parsed or when no
/// root certificates are available.
pub fn rustls_connector_with_ca(extra_ca_path: Option<&Path>) -> Result<MakeRustlsConnect> {
    build_rustls_connector(extra_ca_path).context("building the PostgreSQL TLS connector")
}

/// Extract an explicit `sslrootcert` path from a database URL (if present) for
/// callers constructing their own `deadpool-postgres` pool.
#[must_use]
pub fn sslrootcert_from_url(database_url: &str) -> Option<PathBuf> {
    extract_sslrootcert(database_url).1
}

/// Decide whether to negotiate TLS for this connection.
///
/// `NoTls` is the default so a local-socket / trusted-network deployment is
/// unchanged: TLS is used only when the operator opts in with the `--tls` flag
/// (`force_tls`) or an `sslmode` that demands encryption. `disable` and `prefer`
/// keep the plaintext default; `require` and the stricter verify modes - and any
/// future non-default mode - negotiate TLS.
#[must_use]
pub fn should_use_tls(ssl_mode: SslMode, force_tls: bool) -> bool {
    force_tls || !matches!(ssl_mode, SslMode::Disable | SslMode::Prefer)
}

/// Connect with a chosen TLS strategy and spawn the connection driver task.
///
/// Generic over the `tokio-postgres` TLS strategy so the `NoTls` and `rustls`
/// paths share one implementation (the connection-driver spawn is identical);
/// the bounds are the standard set `tokio_postgres::Config::connect` requires of
/// a `MakeTlsConnect`.
async fn spawn_connection<T>(config: &Config, tls: T) -> Result<(Client, JoinHandle<()>)>
where
    T: MakeTlsConnect<Socket>,
    T::Stream: Send + 'static,
    T::TlsConnect: Send,
    <T::TlsConnect as TlsConnect<Socket>>::Future: Send,
{
    let (client, connection) = config
        .connect(tls)
        .await
        .context("connecting to PostgreSQL")?;
    let handle = tokio::spawn(async move {
        if let Err(error) = connection.await {
            eprintln!("pgokf: PostgreSQL connection error: {error}");
        }
    });
    Ok((client, handle))
}

async fn spawn_listener_connection<T>(
    config: &Config,
    tls: T,
) -> Result<(Client, mpsc::Receiver<Notification>, JoinHandle<()>)>
where
    T: MakeTlsConnect<Socket>,
    T::Stream: Send + 'static,
    T::TlsConnect: Send,
    <T::TlsConnect as TlsConnect<Socket>>::Future: Send,
{
    let (client, mut connection) = config
        .connect(tls)
        .await
        .context("connecting to PostgreSQL")?;
    let (tx, rx) = mpsc::channel(LISTENER_CHANNEL_CAPACITY);
    let handle = tokio::spawn(async move {
        while let Some(message) = std::future::poll_fn(|cx| connection.poll_message(cx)).await {
            match message {
                Ok(AsyncMessage::Notification(notification)) => {
                    // Non-blocking send: a burst of notifications coalesces
                    // without ever stalling the PostgreSQL protocol driver.
                    let _ = tx.try_send(notification);
                }
                Ok(_) => {}
                Err(error) => {
                    eprintln!("pgokf: PostgreSQL listener connection error: {error}");
                    break;
                }
            }
        }
    });
    Ok((client, rx, handle))
}

/// Build a `rustls` TLS connector that verifies the server certificate against
/// the platform trust store.
///
/// The `aws_lc_rs` crypto provider (rustls' default) is selected explicitly so
/// no process-wide default provider needs to be installed - avoiding a global
/// mutation and the ambiguity of the tree carrying more than one provider.
fn build_rustls_connector(extra_ca_path: Option<&Path>) -> Result<MakeRustlsConnect> {
    let mut roots = rustls::RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    for certificate in native.certs {
        // Skip an individual malformed platform certificate rather than failing
        // the whole connection; the remaining roots still anchor verification.
        let _ = roots.add(certificate);
    }

    let env_ca = std::env::var_os("OKF_PG_CA_CERT")
        .or_else(|| std::env::var_os("PGSSLROOTCERT"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let custom_ca = extra_ca_path.map(Path::to_path_buf).or(env_ca);
    if let Some(ca_path) = custom_ca {
        let mut added = 0usize;
        let iter = CertificateDer::pem_file_iter(&ca_path).with_context(|| {
            format!(
                "reading custom PostgreSQL CA certificate bundle {}",
                ca_path.display()
            )
        })?;
        for cert in iter {
            let cert = cert.with_context(|| {
                format!(
                    "parsing PEM certificate from custom PostgreSQL CA bundle {}",
                    ca_path.display()
                )
            })?;
            roots
                .add(cert)
                .with_context(|| format!("adding CA certificate from {}", ca_path.display()))?;
            added += 1;
        }
        if added == 0 {
            bail!(
                "custom PostgreSQL CA bundle {} contained no PEM certificates",
                ca_path.display()
            );
        }
    }

    if roots.is_empty() {
        bail!(
            "no root certificates were found to verify the PostgreSQL server certificate; \
             install the system CA bundle, set OKF_PG_CA_CERT / sslrootcert, or connect without sslmode=require"
        );
    }

    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .context("selecting TLS protocol versions")?
    .with_root_certificates(roots)
    .with_no_client_auth();

    Ok(MakeRustlsConnect::new(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_use_tls_defaults_to_plaintext() {
        // Arrange / Act / Assert: without the flag, the plaintext-default modes
        // stay on NoTls (the local-socket default is preserved).
        assert!(!should_use_tls(SslMode::Disable, false));
        assert!(!should_use_tls(SslMode::Prefer, false));
    }

    #[test]
    fn should_use_tls_honors_sslmode_require() {
        // Arrange / Act / Assert: sslmode=require opts the link into TLS with no
        // flag needed.
        assert!(should_use_tls(SslMode::Require, false));
    }

    #[test]
    fn should_use_tls_honors_the_force_flag_over_any_mode() {
        // Arrange / Act / Assert: an explicit --tls flag forces TLS even for a
        // plaintext-default sslmode.
        assert!(should_use_tls(SslMode::Disable, true));
        assert!(should_use_tls(SslMode::Prefer, true));
    }

    #[test]
    fn connection_config_with_tls_requires_encryption_for_every_weaker_mode() {
        // Arrange: no sslmode (libpq's prefer default), and both explicit
        // modes that allow a plaintext session.
        let urls = [
            "postgresql://writer@localhost/catalog",
            "postgresql://writer@localhost/catalog?sslmode=prefer",
            "postgresql://writer@localhost/catalog?sslmode=disable",
        ];

        for url in urls {
            // Act
            let config = connection_config(url, true).expect("valid connection string");

            // Assert
            assert_eq!(config.get_ssl_mode(), SslMode::Require, "{url}");
        }
    }

    #[test]
    fn connection_config_without_tls_keeps_the_strings_own_mode() {
        // Arrange
        let cases = [
            ("postgresql://writer@localhost/catalog", SslMode::Prefer),
            (
                "postgresql://writer@localhost/catalog?sslmode=disable",
                SslMode::Disable,
            ),
            (
                "postgresql://writer@localhost/catalog?sslmode=require",
                SslMode::Require,
            ),
        ];

        for (url, expected) in cases {
            // Act
            let config = connection_config(url, false).expect("valid connection string");

            // Assert
            assert_eq!(config.get_ssl_mode(), expected, "{url}");
        }
    }

    #[test]
    fn connection_config_rejects_an_invalid_string() {
        // Arrange
        let url = "postgresql://writer@localhost/catalog?sslmode=sometimes";

        // Act
        let result = connection_config(url, true);

        // Assert
        assert!(result.is_err());
    }

    #[test]
    fn validate_listen_channel_accepts_safe_identifiers_and_rejects_unsafe() {
        assert!(validate_listen_channel("pgokf_changes").is_ok());
        assert!(validate_listen_channel("_events_1").is_ok());
        assert!(validate_listen_channel("").is_err());
        assert!(validate_listen_channel("1bad").is_err());
        assert!(validate_listen_channel("pgokf; DROP TABLE x").is_err());
        assert!(validate_listen_channel(&"a".repeat(64)).is_err());
    }

    #[tokio::test]
    async fn connect_with_tls_refuses_a_server_that_declines_encryption() {
        for mode in ["prefer", "disable"] {
            // Arrange: a local endpoint that refuses TLS, reached with a mode
            // that would otherwise permit a plaintext session.
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind a local port");
            let port = listener.local_addr().expect("bound address").port();
            let server = tokio::spawn(test_support::decline_tls_once(listener));
            let url = format!(
                "host=localhost hostaddr=127.0.0.1 port={port} user=writer dbname=catalog \
                 sslmode={mode} connect_timeout=5"
            );

            // Act
            let result = connect(&url, true).await;

            // Assert: the connection fails and nothing followed the declined
            // TLS request, so no credentials or startup data were exposed.
            assert!(result.is_err(), "sslmode={mode} must not fall back");
            let sent_plaintext = tokio::time::timeout(std::time::Duration::from_secs(5), server)
                .await
                .expect("server observes the client closing")
                .expect("server task completes");
            assert!(!sent_plaintext, "sslmode={mode} sent a plaintext startup");
        }
    }
}

/// What the connection tests in this crate share.
#[cfg(test)]
mod test_support {
    /// The PostgreSQL `SSLRequest` packet: length 8, request code 80877103.
    const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 4, 210, 22, 47];

    /// Accept one connection, decline its TLS request the way a server without
    /// TLS does (a single `N`), and report whether the client then sent
    /// anything - a startup message would mean a plaintext fallback.
    pub(crate) async fn decline_tls_once(listener: tokio::net::TcpListener) -> bool {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (mut stream, _) = listener.accept().await.expect("client connects");
        let mut request = [0_u8; 8];
        stream
            .read_exact(&mut request)
            .await
            .expect("client sends a request");
        assert_eq!(request, SSL_REQUEST, "first packet must be SSLRequest");
        stream.write_all(b"N").await.expect("decline TLS");
        let mut next = [0_u8; 1];
        let sent_more = stream.read(&mut next).await.expect("read after decline");
        sent_more > 0
    }
}
