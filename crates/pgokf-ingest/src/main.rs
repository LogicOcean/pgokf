// SPDX-License-Identifier: AGPL-3.0-only
//! `pgokf-ingest` - the mountless OKF ingestion companion.
//!
//! This standalone binary is the network-facing half of the mountless
//! deployment topology. The `pgokf` PostgreSQL extension never performs network
//! I/O; this process does: it reads an OKF bundle from an S3-compatible object
//! store (AWS S3, MinIO, SeaweedFS, Ceph, or GCS/Azure through their S3
//! surface), derives each object's bundle-relative path, and streams the
//! collected `(path, bytes)` into PostgreSQL by calling
//! `pgokf.register_bundle_content(name, paths[], contents[])` as a
//! `pgokf_writer`-capable role.
//!
//! Object-store credentials live here - in the companion's environment, CLI, or
//! an attached IAM instance profile - and never touch PostgreSQL. The server
//! only ever receives the bytes this process hands it, and diffs them against
//! the bundle's stored projection, so re-running the companion is an
//! incremental resync (changed concepts upserted, removed ones deleted).

// The prose in this crate names many products (PostgreSQL, MinIO, SeaweedFS,
// S3, AWS, IAM, ...); backticking each occurrence would harm readability more
// than it helps, so the pedantic doc-markdown lint is relaxed crate-wide.
#![allow(clippy::doc_markdown)]

use std::collections::{BTreeMap, HashSet};
use std::str::FromStr;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Parser;
use futures::{StreamExt, TryStreamExt};
use object_store::ClientOptions;
use object_store::aws::{AmazonS3Builder, AmazonS3ConfigKey};
use object_store::path::Path as ObjectPath;
use object_store::{ObjectMeta, ObjectStore, ObjectStoreExt};
use okf_sync::PackageIndex;
use serde_json::json;

/// Default hard ceilings guarding memory and PostgreSQL's 1 GiB protocol cap.
const DEFAULT_MAX_FILES: usize = 50_000;
const DEFAULT_MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const DEFAULT_MAX_SNAPSHOT_BYTES: u64 = 512 * 1024 * 1024;

/// Command-line / environment configuration for one ingestion run.
///
/// Every object-store credential can be supplied through the environment (the
/// standard `AWS_*` variables, honored via [`AmazonS3Builder::from_env`], which
/// also resolves an EC2/ECS instance-profile or IAM role when no static keys
/// are set) or overridden on the command line. Nothing is ever hard-coded.
#[derive(Debug, Parser)]
#[command(
    name = "pgokf-ingest",
    about = "Stream an OKF bundle from an S3-compatible object store into pgokf (mountless ingestion)."
)]
struct Cli {
    /// S3 bucket that holds the OKF bundle.
    #[arg(long, env = "OKF_S3_BUCKET")]
    bucket: String,

    /// Key prefix under which the bundle objects live (for example
    /// `handbook/`). The prefix is stripped to derive each bundle-relative
    /// path. Empty means the whole bucket.
    #[arg(long, env = "OKF_S3_PREFIX", default_value = "")]
    prefix: String,

    /// Object-store endpoint URL. Required for MinIO / SeaweedFS / Ceph and any
    /// non-AWS S3 endpoint; omit for real AWS S3 (the region selects it).
    #[arg(long, env = "OKF_S3_ENDPOINT")]
    endpoint: Option<String>,

    /// Object-store region (defaults to `us-east-1`, which MinIO accepts).
    #[arg(long, env = "AWS_REGION", default_value = "us-east-1")]
    region: String,

    /// Allow a plain-HTTP endpoint (needed for a local MinIO on `http://`).
    #[arg(long, env = "OKF_S3_ALLOW_HTTP", default_value_t = false)]
    allow_http: bool,

    /// Static access key id. Prefer the environment / instance profile; this
    /// override exists for ad-hoc runs and is never logged.
    #[arg(long, env = "AWS_ACCESS_KEY_ID", hide_env_values = true)]
    access_key_id: Option<String>,

    /// Static secret access key. Prefer the environment / instance profile;
    /// this override exists for ad-hoc runs and is never logged.
    #[arg(long, env = "AWS_SECRET_ACCESS_KEY", hide_env_values = true)]
    secret_access_key: Option<String>,

    /// PostgreSQL connection string for a `pgokf_writer`-capable role (for
    /// example `postgresql://ingest@db.internal/app`). Never carries
    /// object-store credentials.
    #[arg(long, env = "OKF_PG_URL", hide_env_values = true)]
    database_url: String,

    /// The bundle name to register the content under. The bundle is keyed in
    /// PostgreSQL as `content:<name>`; re-running with the same name resyncs.
    #[arg(long, env = "OKF_BUNDLE_NAME")]
    bundle_name: String,

    /// Optional multi-tenant scope applied as `pgokf.tenant` for the session:
    /// the bundle is registered under this tenant. Required once the catalog's
    /// `require_tenant` policy is on; an empty value means unset.
    #[arg(long, env = "OKF_TENANT")]
    tenant: Option<String>,

    /// Maximum number of objects downloaded concurrently.
    #[arg(long, env = "OKF_DOWNLOAD_CONCURRENCY", default_value_t = 8)]
    concurrency: usize,

    /// Run as a daemon: after the initial sync, re-list the object store every
    /// `--interval` seconds and re-ingest when the collected content changed.
    /// Omit for the default one-shot sync. Stops cleanly on SIGINT (Ctrl-C).
    #[arg(long, env = "OKF_WATCH", default_value_t = false)]
    watch: bool,

    /// Poll interval, in seconds, between watch passes (only used with
    /// `--watch`). Must be at least 1.
    #[arg(long, env = "OKF_WATCH_INTERVAL", default_value_t = 60)]
    interval: u64,

    /// Require a TLS-encrypted link to PostgreSQL. TLS is also enabled by an
    /// `sslmode=require` (or stricter) in the connection URL; otherwise the link
    /// is plaintext (the default, for a local socket / trusted network). Object-
    /// store TLS is independent and unaffected by this flag.
    #[arg(long, env = "OKF_PG_TLS", default_value_t = false)]
    tls: bool,

    /// Maximum objects accepted in one bundle snapshot.
    #[arg(long, env = "OKF_INGEST_MAX_FILES", default_value_t = DEFAULT_MAX_FILES)]
    max_files: usize,

    /// Maximum byte size accepted for any single object.
    #[arg(long, env = "OKF_INGEST_MAX_FILE_BYTES", default_value_t = DEFAULT_MAX_FILE_BYTES)]
    max_file_bytes: u64,

    /// Maximum aggregate byte size of one snapshot sent to PostgreSQL.
    #[arg(long, env = "OKF_INGEST_MAX_SNAPSHOT_BYTES", default_value_t = DEFAULT_MAX_SNAPSHOT_BYTES)]
    max_snapshot_bytes: u64,
}

/// Cached object metadata + bytes kept across `--watch` ticks so unchanged
/// objects (matching `e_tag`, `size`, and `last_modified`) are not re-downloaded
/// on every poll interval.
struct CachedObject {
    e_tag: Option<String>,
    size: u64,
    last_modified_ns: i64,
    bytes: Vec<u8>,
}

type ObjectCache = BTreeMap<String, CachedObject>;

/// One collected object: its bundle-relative path and verbatim bytes.
#[derive(Clone)]
struct BundleObject {
    path: String,
    bytes: Vec<u8>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse().normalized();
    run(cli).await
}

impl Cli {
    /// Apply the shared rule for optional values that also come from the
    /// environment: empty means unset (see [`pgokf_companion::cli::non_empty`]),
    /// so an empty endpoint or static key never overrides the AWS defaults.
    fn normalized(mut self) -> Self {
        self.endpoint = pgokf_companion::cli::non_empty(self.endpoint);
        self.tenant = pgokf_companion::cli::non_empty(self.tenant);
        self.access_key_id = pgokf_companion::cli::non_empty(self.access_key_id);
        self.secret_access_key = pgokf_companion::cli::non_empty(self.secret_access_key);
        self
    }
}

/// Build the object store and dispatch to the one-shot or watch-daemon flow.
async fn run(cli: Cli) -> Result<()> {
    if cli.watch && cli.interval == 0 {
        bail!("--interval must be at least 1 second");
    }

    let store = build_object_store(&cli).context("failed to build the S3 object store")?;
    let normalized_prefix = normalize_prefix(&cli.prefix);

    if cli.watch {
        run_watch(&cli, &store, normalized_prefix.as_deref()).await
    } else {
        run_once(&cli, &store, normalized_prefix.as_deref()).await
    }
}

/// One-shot sync: collect the bundle and stream it into PostgreSQL. Empty is a
/// hard error, matching the original single-run behavior.
async fn run_once<S: ObjectStore>(
    cli: &Cli,
    store: &S,
    normalized_prefix: Option<&str>,
) -> Result<()> {
    let mut cache = ObjectCache::new();
    let objects = collect_bundle(cli, store, normalized_prefix, &mut cache)
        .await
        .context("failed to read the bundle from the object store")?;

    if objects.is_empty() {
        bail!(
            "no OKF (.md / Skill package) objects found under s3://{}/{}",
            cli.bucket,
            cli.prefix
        );
    }

    eprintln!(
        "pgokf-ingest: collected {} object(s) from s3://{}/{}",
        objects.len(),
        cli.bucket,
        normalized_prefix.unwrap_or_default()
    );

    register_content(cli, normalized_prefix, objects)
        .await
        .context("failed to register the bundle content in PostgreSQL")
}

/// Watch daemon: run an initial sync, then re-list and re-ingest on each
/// interval, skipping passes whose collected content is byte-identical to the
/// previous one and caching unchanged objects by `(e_tag, size, last_modified)`
/// so unchanged ticks issue zero GET requests. Runs until SIGINT or SIGTERM.
async fn run_watch<S: ObjectStore>(
    cli: &Cli,
    store: &S,
    normalized_prefix: Option<&str>,
) -> Result<()> {
    eprintln!(
        "pgokf-ingest: watching s3://{}/{} every {}s (SIGINT/SIGTERM to stop)",
        cli.bucket,
        normalized_prefix.unwrap_or_default(),
        cli.interval,
    );

    let mut last_hash: Option<[u8; blake3::OUT_LEN]> = None;
    let mut cache = ObjectCache::new();
    let shutdown = pgokf_companion::daemon::shutdown_signal()?;
    pgokf_companion::daemon::run(
        Duration::from_secs(cli.interval),
        async || {
            // No change (or an empty bundle) keeps the prior fingerprint.
            if let Some(hash) =
                sync_pass(cli, store, normalized_prefix, last_hash, &mut cache).await?
            {
                last_hash = Some(hash);
            }
            Ok(())
        },
        shutdown,
        |error| eprintln!("pgokf-ingest: watch pass failed, retrying next interval: {error:#}"),
    )
    .await?;

    eprintln!("pgokf-ingest: shutdown requested, exiting");
    Ok(())
}

/// Run one watch pass: collect the current object set (reusing cached bytes for
/// unchanged objects), and register it only when its content hash differs from
/// `last_hash`.
async fn sync_pass<S: ObjectStore>(
    cli: &Cli,
    store: &S,
    normalized_prefix: Option<&str>,
    last_hash: Option<[u8; blake3::OUT_LEN]>,
    cache: &mut ObjectCache,
) -> Result<Option<[u8; blake3::OUT_LEN]>> {
    let objects = collect_bundle(cli, store, normalized_prefix, cache)
        .await
        .context("failed to read the bundle from the object store")?;

    if objects.is_empty() {
        eprintln!(
            "pgokf-ingest: no OKF (.md / Skill package) objects under s3://{}/{}; waiting",
            cli.bucket,
            normalized_prefix.unwrap_or_default(),
        );
        return Ok(None);
    }

    let hash = hash_objects(&objects);
    if Some(hash) == last_hash {
        eprintln!(
            "pgokf-ingest: {} object(s) unchanged; skipping resync",
            objects.len(),
        );
        return Ok(None);
    }

    eprintln!(
        "pgokf-ingest: collected {} object(s) from s3://{}/{}",
        objects.len(),
        cli.bucket,
        normalized_prefix.unwrap_or_default(),
    );
    register_content(cli, normalized_prefix, objects)
        .await
        .context("failed to register the bundle content in PostgreSQL")?;
    Ok(Some(hash))
}

/// Fingerprint the collected object set so an unchanged watch pass can skip the
/// PostgreSQL round-trip. Objects arrive sorted by path (see [`collect_bundle`]),
/// so the digest is order-stable; length prefixes make the concatenation
/// unambiguous (no path/content boundary can be forged by concatenation).
fn hash_objects(objects: &[BundleObject]) -> [u8; blake3::OUT_LEN] {
    let mut hasher = blake3::Hasher::new();
    for object in objects {
        hasher.update(&(object.path.len() as u64).to_le_bytes());
        hasher.update(object.path.as_bytes());
        hasher.update(&(object.bytes.len() as u64).to_le_bytes());
        hasher.update(&object.bytes);
    }
    *hasher.finalize().as_bytes()
}

/// Construct the S3 object store from non-empty `AWS_*` environment variables
/// (preserving EC2/ECS/IRSA instance-profile resolution even when a Compose
/// template sets `AWS_ACCESS_KEY_ID=""`) with CLI overrides and explicit HTTP
/// timeouts layered on top.
fn build_object_store(cli: &Cli) -> Result<impl ObjectStore> {
    let client_options = ClientOptions::new()
        .with_connect_timeout(Duration::from_secs(10))
        .with_timeout(Duration::from_mins(1));
    let mut builder = AmazonS3Builder::new()
        .with_client_options(client_options)
        .with_bucket_name(&cli.bucket)
        .with_region(&cli.region);

    // Honor standard non-empty AWS_* environment variables without calling
    // `AmazonS3Builder::from_env()`, which turns empty env vars (like
    // `AWS_ACCESS_KEY_ID=""` from Docker Compose) into static empty keys that
    // disable IAM/IRSA/IMDS credential resolution.
    for (key, value) in std::env::vars() {
        if value.is_empty() {
            continue;
        }
        if let Ok(config_key) = AmazonS3ConfigKey::from_str(&key.to_ascii_lowercase()) {
            builder = builder.with_config(config_key, value);
        }
    }

    // CLI flags always win over env-derived config.
    builder = builder
        .with_bucket_name(&cli.bucket)
        .with_region(&cli.region);
    if let Some(endpoint) = &cli.endpoint {
        builder = builder.with_endpoint(endpoint);
    }
    if cli.allow_http {
        builder = builder.with_allow_http(true);
    }
    if let Some(access_key_id) = &cli.access_key_id {
        builder = builder.with_access_key_id(access_key_id);
    }
    if let Some(secret_access_key) = &cli.secret_access_key {
        builder = builder.with_secret_access_key(secret_access_key);
    }

    builder.build().map_err(anyhow::Error::from)
}

/// Normalize a caller-supplied prefix through [`ObjectPath::from`] so interior
/// `//` segments collapse identically to what object-store listings return.
fn normalize_prefix(prefix: &str) -> Option<String> {
    let normalized = ObjectPath::from(prefix).to_string();
    let trimmed = normalized.trim_matches('/');
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// List every catalog object (Markdown documents, `SKILL.md` manifests,
/// reserved `index.md`/`log.md`, and Agent Skills package resources under
/// `scripts/`, `references/`, `assets/`) under `prefix`, enforce size/count
/// ceilings, and download only objects not already cached with matching
/// `(e_tag, size, last_modified)`.
async fn collect_bundle<S: ObjectStore>(
    cli: &Cli,
    store: &S,
    prefix: Option<&str>,
    cache: &mut ObjectCache,
) -> Result<Vec<BundleObject>> {
    let strip = prefix.map(|value| format!("{value}/"));
    let metas = list_catalog_objects(store, prefix, strip.as_deref()).await?;

    if metas.len() > cli.max_files {
        bail!(
            "object store contains {} catalog files, exceeding --max-files ({})",
            metas.len(),
            cli.max_files
        );
    }

    let mut total_bytes: u64 = 0;
    let mut live_paths = HashSet::with_capacity(metas.len());
    let mut to_download: Vec<(String, ObjectMeta)> = Vec::new();

    for (rel_path, meta) in metas {
        if meta.size > cli.max_file_bytes {
            bail!(
                "object '{rel_path}' is {} bytes, exceeding --max-file-bytes ({})",
                meta.size,
                cli.max_file_bytes
            );
        }
        total_bytes = total_bytes.saturating_add(meta.size);
        if total_bytes > cli.max_snapshot_bytes {
            bail!(
                "bundle snapshot is {total_bytes} bytes, exceeding --max-snapshot-bytes ({})",
                cli.max_snapshot_bytes
            );
        }
        live_paths.insert(rel_path.clone());
        let last_modified_ns = meta.last_modified.timestamp_nanos_opt().unwrap_or(0);
        let cache_hit = cache.get(&rel_path).is_some_and(|cached| {
            cached.e_tag.is_some()
                && cached.e_tag == meta.e_tag
                && cached.size == meta.size
                && cached.last_modified_ns == last_modified_ns
        });
        if !cache_hit {
            to_download.push((rel_path, meta));
        }
    }

    // Evict objects that no longer exist in the bucket.
    cache.retain(|path, _| live_paths.contains(path));

    let max_file_bytes = cli.max_file_bytes;
    let downloaded: Vec<(String, CachedObject)> = futures::stream::iter(
        to_download
            .into_iter()
            .map(|(rel_path, meta)| download_object(store, rel_path, meta, max_file_bytes)),
    )
    .buffer_unordered(cli.concurrency.max(1))
    .try_collect()
    .await?;

    for (rel_path, entry) in downloaded {
        cache.insert(rel_path, entry);
    }

    let mut objects: Vec<BundleObject> = cache
        .iter()
        .map(|(path, entry)| BundleObject {
            path: path.clone(),
            bytes: entry.bytes.clone(),
        })
        .collect();
    objects.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(objects)
}

/// List objects under `prefix` and select the exact catalog set accepted by
/// `okf_sync::PackageIndex` (Markdown documents with lowercase `.md`, `SKILL.md`
/// manifests, reserved files, and package `scripts/`/`references/`/`assets/`).
async fn list_catalog_objects<S: ObjectStore>(
    store: &S,
    prefix: Option<&str>,
    strip: Option<&str>,
) -> Result<Vec<(String, ObjectMeta)>> {
    let list_prefix = prefix.map(ObjectPath::from);
    let mut listing = store.list(list_prefix.as_ref());

    let mut all: Vec<(String, ObjectMeta)> = Vec::new();
    while let Some(meta) = listing.next().await {
        let meta = meta.context("listing object store")?;
        let full = meta.location.to_string();
        let rel = relative_path(&full, strip);
        if !rel.is_empty() {
            all.push((rel, meta));
        }
    }

    let index = PackageIndex::from_paths(all.iter().map(|(rel, _)| rel.as_str()));
    Ok(all
        .into_iter()
        .filter(|(rel, _)| index.classify(rel).is_some())
        .collect())
}

/// Download one object and verify its actual byte length against `max_file_bytes`.
async fn download_object<S: ObjectStore>(
    store: &S,
    rel_path: String,
    meta: ObjectMeta,
    max_file_bytes: u64,
) -> Result<(String, CachedObject)> {
    let bytes = store
        .get(&meta.location)
        .await
        .with_context(|| format!("downloading {}", meta.location))?
        .bytes()
        .await
        .with_context(|| format!("reading {}", meta.location))?;
    if bytes.len() as u64 > max_file_bytes {
        bail!(
            "downloaded object '{rel_path}' is {} bytes, exceeding --max-file-bytes ({max_file_bytes})",
            bytes.len()
        );
    }
    let last_modified_ns = meta.last_modified.timestamp_nanos_opt().unwrap_or(0);
    Ok((
        rel_path,
        CachedObject {
            e_tag: meta.e_tag,
            size: meta.size,
            last_modified_ns,
            bytes: bytes.to_vec(),
        },
    ))
}

/// Derive an object's bundle-relative path by stripping the listing prefix.
///
/// The strip value, when present, is the normalized prefix plus a trailing
/// slash (built in [`collect_bundle`]), so stripping it turns
/// `handbook/topics/a.md` into the bundle-relative `topics/a.md`. `None` (a
/// whole-bucket listing) keeps the key verbatim. An object whose key does not
/// start with the prefix - which the prefixed listing should never surface - is
/// returned whole rather than mangled.
fn relative_path(full: &str, strip: Option<&str>) -> String {
    match strip {
        Some(prefix) => full.strip_prefix(prefix).unwrap_or(full).to_owned(),
        None => full.to_owned(),
    }
}

/// Connect to PostgreSQL and call `pgokf.register_bundle_content_with_context`,
/// recording provenance and printing the per-bucket sync counts it returns.
async fn register_content(
    cli: &Cli,
    normalized_prefix: Option<&str>,
    objects: Vec<BundleObject>,
) -> Result<()> {
    let manifest_hash = blake3::Hash::from(hash_objects(&objects))
        .to_hex()
        .to_string();
    let origin = match normalized_prefix {
        Some(prefix) => format!("s3://{}/{prefix}", cli.bucket),
        None => format!("s3://{}", cli.bucket),
    };
    let context = json!({
        "producer": "pgokf-ingest",
        "origin": origin,
        "manifest_hash": manifest_hash,
    });
    let (paths, contents): (Vec<String>, Vec<Vec<u8>>) =
        objects.into_iter().map(|o| (o.path, o.bytes)).unzip();

    let (client, connection_handle) = pgokf_pgconn::connect(&cli.database_url, cli.tls)
        .await
        .context("connecting to PostgreSQL")?;
    client
        .batch_execute("SET statement_timeout = '120s'; SET lock_timeout = '30s';")
        .await
        .context("setting PostgreSQL timeouts")?;
    if let Some(tenant) = &cli.tenant {
        pgokf_pgconn::set_tenant(&client, tenant).await?;
    }

    let empty_options = json!({});
    let row = client
        .query_one(
            "SELECT bundle_id, added, updated, removed, unchanged, total
             FROM pgokf.register_bundle_content_with_context($1, $2, $3, $4, $5) AS r",
            &[
                &cli.bundle_name,
                &paths,
                &contents,
                &empty_options,
                &context,
            ],
        )
        .await
        .context("calling pgokf.register_bundle_content_with_context")?;

    let bundle_id: i64 = row.get("bundle_id");
    let added: i32 = row.get("added");
    let updated: i32 = row.get("updated");
    let removed: i32 = row.get("removed");
    let unchanged: i32 = row.get("unchanged");
    let total: i32 = row.get("total");

    println!(
        "pgokf-ingest: registered content bundle '{}' (bundle_id={bundle_id}, source_type=content)\n\
         \tadded={added} updated={updated} removed={removed} unchanged={unchanged} total={total}",
        cli.bundle_name,
    );

    // Drop the client so the connection future completes, then join it.
    drop(client);
    connection_handle
        .await
        .context("joining the PostgreSQL connection task")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{BundleObject, Cli, hash_objects, normalize_prefix, relative_path};
    use clap::Parser;

    /// Parse the CLI with the required arguments supplied and `extra` appended.
    fn parse(extra: &[&str]) -> Cli {
        let mut args = vec![
            "pgokf-ingest",
            "--bucket",
            "okf-bundles",
            "--database-url",
            "postgresql://ingest@localhost/app",
            "--bundle-name",
            "handbook",
        ];
        args.extend_from_slice(extra);
        Cli::parse_from(args)
    }

    #[test]
    fn normalized_treats_an_empty_tenant_as_unset() {
        // Arrange: the shape the compose stack produces for an unset OKF_TENANT.
        let cli = parse(&["--tenant", ""]);

        // Act
        let cli = cli.normalized();

        // Assert
        assert_eq!(cli.tenant, None);
    }

    #[test]
    fn normalized_keeps_a_set_tenant() {
        // Arrange
        let cli = parse(&["--tenant", "acme"]);

        // Act
        let cli = cli.normalized();

        // Assert
        assert_eq!(cli.tenant.as_deref(), Some("acme"));
    }

    fn object(path: &str, bytes: &[u8]) -> BundleObject {
        BundleObject {
            path: path.to_owned(),
            bytes: bytes.to_vec(),
        }
    }

    #[test]
    fn relative_path_strips_the_listing_prefix() {
        // Arrange: a nested key under a `handbook/` prefix.
        let full = "handbook/topics/alpha.md";

        // Act
        let relative = relative_path(full, Some("handbook/"));

        // Assert: the prefix is removed, leaving the bundle-relative path.
        assert_eq!(relative, "topics/alpha.md");
    }

    #[test]
    fn relative_path_keeps_the_whole_key_without_a_prefix() {
        // Arrange / Act: a whole-bucket listing passes no strip prefix.
        let relative = relative_path("alpha.md", None);

        // Assert
        assert_eq!(relative, "alpha.md");
    }

    #[test]
    fn relative_path_leaves_a_non_matching_key_unmangled() {
        // Arrange: a key that does not start with the strip prefix (which a
        // prefixed listing should never surface) is returned whole, not
        // truncated mid-segment.
        let full = "other/alpha.md";

        // Act
        let relative = relative_path(full, Some("handbook/"));

        // Assert
        assert_eq!(relative, "other/alpha.md");
    }

    #[test]
    fn normalize_prefix_trims_slashes_and_empties_to_none() {
        // Arrange / Act / Assert: surrounding slashes are trimmed, and an
        // effectively empty prefix normalizes to a whole-bucket listing.
        assert_eq!(normalize_prefix("/handbook/"), Some("handbook".to_owned()));
        assert_eq!(normalize_prefix("handbook"), Some("handbook".to_owned()));
        assert_eq!(normalize_prefix(""), None);
        assert_eq!(normalize_prefix("///"), None);
    }

    #[test]
    fn hash_objects_is_stable_for_identical_content() {
        // Arrange: two independently built but byte-identical object sets.
        let first = [object("a.md", b"alpha"), object("b.md", b"beta")];
        let second = [object("a.md", b"alpha"), object("b.md", b"beta")];

        // Act / Assert: an unchanged pass fingerprints identically, so the watch
        // daemon can skip the resync.
        assert_eq!(hash_objects(&first), hash_objects(&second));
    }

    #[test]
    fn hash_objects_changes_when_content_changes() {
        // Arrange: same paths, one differing body.
        let before = [object("a.md", b"alpha"), object("b.md", b"beta")];
        let after = [object("a.md", b"alpha"), object("b.md", b"BETA")];

        // Act / Assert: a content change flips the fingerprint, forcing a resync.
        assert_ne!(hash_objects(&before), hash_objects(&after));
    }

    #[test]
    fn hash_objects_is_unambiguous_across_the_path_content_boundary() {
        // Arrange: the same concatenated bytes split differently between path and
        // content. Length-prefixing must keep the two fingerprints distinct so a
        // boundary shift cannot be forged into a "no change" pass.
        let left_split = [object("a.md", b"xbeta")];
        let right_split = [object("a.mdx", b"beta")];

        // Act / Assert
        assert_ne!(hash_objects(&left_split), hash_objects(&right_split));
    }
}
