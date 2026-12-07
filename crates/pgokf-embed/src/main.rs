// SPDX-License-Identifier: AGPL-3.0-only
//! `pgokf-embed` - the reference embedding-generation companion for `pgokf`.
//!
//! This standalone async binary is the embedder half of the shipped semantic
//! search feature. The `pgokf` extension stores caller-computed embedding
//! vectors (via `pgokf.set_concept_embedding_cas`, a compare-and-set against
//! the concept's current `file_hash`) and ranks concepts against a query
//! vector (via `pgokf.concept_search_semantic`), but it never computes an
//! embedding and never performs network I/O. This companion closes that loop:
//! it finds concepts whose embedding is missing or stale, computes one for
//! each against a configurable OpenAI-compatible, Azure OpenAI, or Microsoft
//! Foundry embeddings endpoint, and streams the vectors back through the
//! compare-and-set setter with full provenance.
//!
//! Execution modes:
//! - Default (one-shot / on-demand): runs one reconciliation pass and exits.
//! - `--listen <channel>` (`OKF_EMBED_LISTEN_CHANNEL`): event-driven mode
//!   waiting on PostgreSQL `LISTEN <channel>` with zero polling cadence; runs
//!   a reconciliation pass only when catalog updates commit.
//! - `--watch` (`OKF_WATCH`): fixed-interval polling daemon every `--interval`
//!   seconds until SIGINT / SIGTERM.

// The prose names many products (PostgreSQL, OpenAI, ...); backticking each
// occurrence would harm readability more than it helps.
#![allow(clippy::doc_markdown)]

use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Parser;
use pgokf_companion::embed_sync::{self, ReconcileConfig};
use pgokf_companion::embeddings::{EmbedAuth, EmbeddingsClient};

/// Command-line / environment configuration for `pgokf-embed`.
#[derive(Debug, Parser)]
#[command(
    name = "pgokf-embed",
    about = "Compute concept embeddings against an OpenAI-compatible or Microsoft Foundry endpoint and stream them into pgokf."
)]
struct Cli {
    /// PostgreSQL connection string for a `pgokf_writer`-capable role (for
    /// example `postgresql://okf_embed@db.internal/app`).
    #[arg(long, env = "OKF_PG_URL", hide_env_values = true)]
    database_url: String,

    /// Base URL of the OpenAI-compatible embeddings server, or a full Azure
    /// OpenAI / Microsoft Foundry embeddings URL.
    #[arg(long, env = "OKF_EMBED_ENDPOINT")]
    endpoint: String,

    /// Embedding model name passed through in the request body (for example
    /// `text-embedding-3-large`).
    #[arg(long, env = "OKF_EMBED_MODEL")]
    model: String,

    /// Authentication strategy: `auto` (default), `none`, `api-key`, or
    /// `azure-managed-identity`.
    #[arg(long, env = "OKF_EMBED_AUTH")]
    auth: Option<String>,

    /// Bearer / API key for the endpoint. Optional - a local server may need
    /// none, and Microsoft Foundry can authenticate with Managed Identity.
    #[arg(long, env = "OKF_EMBED_API_KEY", hide_env_values = true)]
    api_key: Option<String>,

    /// Optional Azure User-Assigned Managed Identity client ID used when
    /// authenticating to Microsoft Foundry / Azure OpenAI with Entra ID.
    #[arg(long, env = "OKF_EMBED_AZURE_CLIENT_ID")]
    azure_client_id: Option<String>,

    /// Only embed concepts in this bundle id. Omit to embed across all bundles.
    #[arg(long, env = "OKF_EMBED_BUNDLE")]
    bundle: Option<i64>,

    /// Expected embedding dimension. Defaults to the durable `embedding_dim`
    /// configuration key read from `pgokf.get_config`.
    #[arg(long, env = "OKF_EMBED_DIM")]
    dim: Option<i32>,

    /// Optional Matryoshka `dimensions` field passed in the embedding request
    /// body (for example `1536` with `text-embedding-3-large` to stay under
    /// pgvector's 2000-dimension HNSW cap).
    #[arg(long, env = "OKF_EMBED_DIMENSIONS")]
    dimensions: Option<usize>,

    /// Number of concepts embedded per HTTP request.
    #[arg(long, env = "OKF_EMBED_BATCH", default_value_t = 32)]
    batch_size: usize,

    /// Maximum characters of `title + description + body_text` sent per concept.
    #[arg(long, env = "OKF_EMBED_MAX_CHARS", default_value_t = 8000)]
    max_chars: usize,

    /// Optional multi-tenant scope applied as `pgokf.tenant` for the session.
    #[arg(long, env = "OKF_TENANT")]
    tenant: Option<String>,

    /// Require a TLS-encrypted link to PostgreSQL. TLS is also enabled by an
    /// `sslmode=require` (or stricter) in the connection URL.
    #[arg(long, env = "OKF_PG_TLS", default_value_t = false)]
    tls: bool,

    /// Event-driven mode: stay idle on PostgreSQL `LISTEN <channel>` and run a
    /// reconciliation pass only when catalog updates fire `pg_notify` (zero
    /// polling cadence). Match the catalog's `notify_channel` config key.
    #[arg(long, env = "OKF_EMBED_LISTEN_CHANNEL")]
    listen: Option<String>,

    /// Run as a polling daemon: after the initial pass, look for concepts
    /// without an embedding every `--interval` seconds until SIGINT or SIGTERM.
    #[arg(long, env = "OKF_WATCH", default_value_t = false)]
    watch: bool,

    /// Poll interval, in seconds, between watch passes (only used with
    /// `--watch`). Must be at least 1.
    #[arg(long, env = "OKF_WATCH_INTERVAL", default_value_t = 60)]
    interval: u64,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse().normalized();
    run(cli).await
}

impl Cli {
    /// Apply the shared rule for optional values that also come from the
    /// environment: empty means unset.
    fn normalized(mut self) -> Self {
        self.auth = pgokf_companion::cli::non_empty(self.auth);
        self.api_key = pgokf_companion::cli::non_empty(self.api_key);
        self.azure_client_id = pgokf_companion::cli::non_empty(self.azure_client_id);
        self.tenant = pgokf_companion::cli::non_empty(self.tenant);
        self.listen = pgokf_companion::cli::non_empty(self.listen);
        self
    }

    fn reconcile_config(&self) -> ReconcileConfig {
        ReconcileConfig {
            database_url: self.database_url.clone(),
            tls: self.tls,
            tenant: self.tenant.clone(),
            bundle: self.bundle,
            dim_override: self.dim,
            batch_size: self.batch_size,
            max_chars: self.max_chars,
            log_prefix: "pgokf-embed".to_owned(),
        }
    }
}

/// Validate configuration and dispatch to one-shot, listen, or watch mode.
async fn run(cli: Cli) -> Result<()> {
    let auth = validate(&cli)?;
    let embeddings_client = EmbeddingsClient::with_auth(&cli.endpoint, cli.model.clone(), auth)
        .context("building the embeddings client")?
        .with_dimensions(cli.dimensions);
    let cfg = cli.reconcile_config();

    if let Some(channel) = cli.listen.as_deref() {
        let shutdown = pgokf_companion::daemon::shutdown_signal()?;
        embed_sync::run_listen_loop(&cfg, &embeddings_client, channel, None, shutdown).await?;
        eprintln!("pgokf-embed: shutdown requested, exiting");
        Ok(())
    } else if cli.watch {
        run_watch(&cfg, cli.interval, &embeddings_client).await
    } else {
        let outcome = embed_sync::run_pass(&cfg, &embeddings_client).await?;
        if outcome.stored == 0 {
            println!("pgokf-embed: no concepts need an embedding; nothing to do");
        } else {
            println!("pgokf-embed: stored {} embedding(s)", outcome.stored);
        }
        Ok(())
    }
}

/// Reject configurations that could only fail later or conflict with each other.
fn validate(cli: &Cli) -> Result<EmbedAuth> {
    if cli.batch_size == 0 {
        bail!("--batch-size must be at least 1");
    }
    if cli.max_chars == 0 {
        bail!("--max-chars must be at least 1");
    }
    if cli.dimensions == Some(0) {
        bail!("--dimensions must be at least 1");
    }
    if cli.watch && cli.listen.is_some() {
        bail!(
            "--watch and --listen cannot be used together; choose event-driven --listen or polling --watch"
        );
    }
    if let Some(channel) = cli.listen.as_deref() {
        pgokf_pgconn::validate_listen_channel(channel)?;
    }
    if cli.watch && cli.interval == 0 {
        bail!("--interval must be at least 1 second");
    }
    EmbedAuth::from_config(
        cli.auth.as_deref(),
        cli.api_key.clone(),
        cli.azure_client_id.clone(),
    )
}

/// Legacy polling daemon: embed whatever is pending now, then again every
/// interval, until SIGINT / SIGTERM.
async fn run_watch(
    cfg: &ReconcileConfig,
    interval: u64,
    embeddings_client: &EmbeddingsClient,
) -> Result<()> {
    eprintln!(
        "pgokf-embed: watching for concepts without an embedding every {interval}s (SIGINT/SIGTERM to stop)",
    );

    let shutdown = pgokf_companion::daemon::shutdown_signal()?;
    pgokf_companion::daemon::run(
        Duration::from_secs(interval),
        async || {
            let outcome = embed_sync::run_pass(cfg, embeddings_client).await?;
            if outcome.stored > 0 {
                eprintln!(
                    "pgokf-embed: watch pass stored {} embedding(s)",
                    outcome.stored
                );
            }
            Ok(())
        },
        shutdown,
        |error| eprintln!("pgokf-embed: watch pass failed, retrying next interval: {error:#}"),
    )
    .await?;

    eprintln!("pgokf-embed: shutdown requested, exiting");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(extra: &[&str]) -> Cli {
        let mut args = vec![
            "pgokf-embed",
            "--database-url",
            "postgresql://okf_embed@localhost/app",
            "--endpoint",
            "http://127.0.0.1:8080",
            "--model",
            "test-model",
        ];
        args.extend_from_slice(extra);
        Cli::parse_from(args)
    }

    #[test]
    fn normalized_treats_empty_optional_values_as_unset() {
        let cli = parse(&[
            "--auth",
            "",
            "--api-key",
            "",
            "--azure-client-id",
            "",
            "--tenant",
            "",
            "--listen",
            "",
        ]);
        let cli = cli.normalized();
        assert_eq!(cli.auth, None);
        assert_eq!(cli.api_key, None);
        assert_eq!(cli.azure_client_id, None);
        assert_eq!(cli.tenant, None);
        assert_eq!(cli.listen, None);
    }

    #[test]
    fn validate_accepts_defaults_listen_and_managed_identity() {
        let cli = parse(&[]);
        assert_eq!(validate(&cli).unwrap(), EmbedAuth::None);
        assert!(!cli.watch);
        assert_eq!(cli.interval, 60);

        let listen_mi = parse(&[
            "--listen",
            "pgokf_changes",
            "--auth",
            "azure-managed-identity",
            "--azure-client-id",
            "00000000-0000-0000-0000-000000000001",
            "--dimensions",
            "1536",
        ]);
        assert!(matches!(
            validate(&listen_mi).unwrap(),
            EmbedAuth::AzureManagedIdentity {
                client_id: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn validate_rejects_conflicting_watch_and_listen_or_bad_channel() {
        let both = parse(&["--watch", "--listen", "pgokf_changes"]);
        assert!(validate(&both).is_err());

        let unsafe_channel = parse(&["--listen", "pgokf; DROP TABLE x"]);
        assert!(validate(&unsafe_channel).is_err());
    }

    #[test]
    fn validate_rejects_zero_watch_interval_batch_or_chars() {
        let zero_interval = parse(&["--watch", "--interval", "0"]);
        assert_eq!(
            validate(&zero_interval).unwrap_err().to_string(),
            "--interval must be at least 1 second"
        );
        assert!(validate(&parse(&["--interval", "0"])).is_ok());

        let no_batch = parse(&["--batch-size", "0"]);
        let no_chars = parse(&["--max-chars", "0"]);
        assert_eq!(
            validate(&no_batch).unwrap_err().to_string(),
            "--batch-size must be at least 1"
        );
        assert_eq!(
            validate(&no_chars).unwrap_err().to_string(),
            "--max-chars must be at least 1"
        );
    }
}
