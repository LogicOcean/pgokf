// SPDX-License-Identifier: AGPL-3.0-only
//! Shared `PostgreSQL` embedding reconciliation and event-driven
//! (`LISTEN`/`NOTIFY`) update loop for `pgokf-embed` and `pgokf-web`.
//!
//! Every statement goes through the shipped `pgokf` public surface
//! (`pgokf.concepts`, `pgokf.bundles`, `pgokf.concept_embedding`,
//! `pgokf.get_config`, and `pgokf.set_concept_embedding_cas`) as a
//! `pgokf_writer`-capable role.
//!
//! Removals are handled transactionally by the catalog itself:
//! - Deleting a concept or unregistering a bundle cascades to
//!   `pgokf.concept_embedding` via `ON DELETE CASCADE` in the same transaction.
//! - Re-staging an edited concept deletes its previous embedding row in the
//!   same transaction (`invalidate_synced_concepts`).
//! - Disabling or retiring a bundle immediately excludes its vectors from
//!   semantic and hybrid ranking.
//!
//! [`run_listen_loop`] holds a dedicated `PostgreSQL` `LISTEN <channel>`
//! connection with **zero polling cadence**: it stays completely idle until a
//! catalog update fires `pg_notify` (adds, edits, deletions, refreshes, or
//! bundle lifecycle changes) or an explicit on-demand trigger fires.

use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::sync::Notify;
use tokio_postgres::Client;

use crate::embeddings::{EmbeddingsClient, is_bad_request};

/// Maximum concepts fetched per database keyset page so large catalogs never
/// load hundreds of thousands of document bodies into RAM at once.
pub const PENDING_PAGE_LIMIT: i64 = 500;

/// Short coalescing window after a catalog update notification so rapid bursts
/// (such as multi-file uploads or batch syncs) merge into one batched pass.
const DEBOUNCE_WINDOW: Duration = Duration::from_millis(500);

/// Initial and maximum backoff when re-establishing a dropped `LISTEN`
/// connection (for example after a `PostgreSQL` restart).
const RECONNECT_INITIAL_BACKOFF: Duration = Duration::from_secs(2);
const RECONNECT_MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Bounded backoff schedule when a reconciliation pass fails (for example due
/// to a transient Foundry or database blip). Active only after a failed pass;
/// zero timers run while healthy/idle.
const PASS_RETRY_DELAYS: &[Duration] = &[
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_mins(1),
];

/// Hard cap on in-memory HTTP-400 poison-pill keys tracked by
/// [`run_listen_loop`] so reconnect catch-up passes do not repeatedly re-bill
/// unchanged invalid concepts while memory stays bounded.
const MAX_BAD_REQUEST_CACHE: usize = 4_096;

/// Bounded FIFO set of `(bundle_id, concept_id, file_hash)` tuples whose
/// current content already triggered a non-retryable HTTP `400 Bad Request`.
/// Editing the concept changes its `file_hash`, automatically re-enabling
/// embedding on the next update.
#[derive(Debug, Default)]
struct BadRequestCache {
    limit: usize,
    set: HashSet<(i64, String, String)>,
    order: VecDeque<(i64, String, String)>,
}

impl BadRequestCache {
    fn new(limit: usize) -> Self {
        Self {
            limit: limit.max(1),
            set: HashSet::new(),
            order: VecDeque::new(),
        }
    }

    fn contains(&self, concept: &PendingConcept) -> bool {
        self.set.contains(&(
            concept.bundle_id,
            concept.concept_id.clone(),
            concept.file_hash.clone(),
        ))
    }

    fn insert(&mut self, concept: &PendingConcept) {
        let key = (
            concept.bundle_id,
            concept.concept_id.clone(),
            concept.file_hash.clone(),
        );
        if self.set.contains(&key) {
            return;
        }
        while self.order.len() >= self.limit {
            if let Some(evicted) = self.order.pop_front() {
                self.set.remove(&evicted);
            }
        }
        self.set.insert(key.clone());
        self.order.push_back(key);
    }
}

enum PassOrShutdown<T> {
    Done(Result<T>),
    Shutdown(Result<()>),
}

/// One concept that needs an embedding (no stored row, or a stale one), with
/// the fields used to build its embedding input text and the `file_hash` the
/// compare-and-set store is bound to.
#[derive(Debug, Clone)]
pub struct PendingConcept {
    pub bundle_id: i64,
    pub concept_id: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub body_text: String,
    /// The concept's `file_hash` at poll time. Passed to
    /// `pgokf.set_concept_embedding_cas` as the expected hash: if the concept
    /// changed while inference ran, the store is rejected (retryable) instead
    /// of writing a stale vector.
    pub file_hash: String,
}

impl PendingConcept {
    /// Build the bounded text to embed: the title, description, and body joined
    /// with blank lines, truncated to at most `max_chars` characters on a UTF-8
    /// character boundary. Empty sections are skipped so the input carries no
    /// stray blank lines.
    #[must_use]
    pub fn embedding_input(&self, max_chars: usize) -> String {
        let mut sections: Vec<&str> = Vec::with_capacity(3);
        if let Some(title) = self.title.as_deref()
            && !title.is_empty()
        {
            sections.push(title);
        }
        if let Some(description) = self.description.as_deref()
            && !description.is_empty()
        {
            sections.push(description);
        }
        if !self.body_text.is_empty() {
            sections.push(&self.body_text);
        }

        let joined = sections.join("\n\n");
        if joined.trim().is_empty() {
            return self.concept_id.clone();
        }
        if joined.chars().count() <= max_chars {
            joined
        } else {
            joined.chars().take(max_chars).collect()
        }
    }
}

/// The render-contract identity this worker stamps on every vector it stores:
/// version `v1` of the `pgokf-embed` input construction (title, description,
/// body joined with blank lines, empty sections omitted), bounded at
/// `max_chars` characters.
#[must_use]
pub fn render_contract(max_chars: usize) -> String {
    format!("pgokf-embed/v1/max-chars:{max_chars}")
}

/// Hash of the exact bounded input text sent to the endpoint - the bytes of
/// the string [`PendingConcept::embedding_input`] produced, nothing else.
#[must_use]
pub fn input_hash(input: &str) -> String {
    blake3::hash(input.as_bytes()).to_hex().to_string()
}

/// The catalog's embedding policy: the expected dimension plus the optional
/// model / render-contract pins, all read through `pgokf.get_config`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingPolicy {
    pub dim: i32,
    /// The pinned `embedding_model`, or empty when unpinned (any non-NULL
    /// stored model is eligible).
    pub model: String,
    /// The pinned `embedding_contract`, or empty when unpinned.
    pub contract: String,
}

/// Configuration for running an embedding reconciliation pass or listener.
#[derive(Debug, Clone)]
pub struct ReconcileConfig {
    pub database_url: String,
    pub tls: bool,
    pub tenant: Option<String>,
    pub bundle: Option<i64>,
    pub dim_override: Option<i32>,
    pub batch_size: usize,
    pub max_chars: usize,
    pub log_prefix: String,
}

/// Outcome counts of a single reconciliation pass.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReconcileOutcome {
    pub stored: usize,
    pub skipped_bad_request: usize,
    pub skipped_race: usize,
}

/// Read the durable embedding policy keys through `pgokf.get_config`.
///
/// # Errors
///
/// Returns an error if the call fails or a value is missing / ill-typed.
pub async fn embedding_policy(client: &Client) -> Result<EmbeddingPolicy> {
    let row = client
        .query_one(
            "SELECT (cfg ->> 'embedding_dim')::int AS dim,
                    cfg ->> 'embedding_model' AS model,
                    cfg ->> 'embedding_contract' AS contract
             FROM (SELECT pgokf.get_config() AS cfg) AS c",
            &[],
        )
        .await
        .context("failed to read the embedding policy from pgokf.get_config()")?;
    Ok(EmbeddingPolicy {
        dim: row.get("dim"),
        model: row.get("model"),
        contract: row.get("contract"),
    })
}

/// Refuse to run if this worker's parameters conflict with the catalog's pinned
/// embedding policy (preventing an infinite paid-API re-embedding loop).
///
/// # Errors
///
/// Returns an error if the requested dimension, model, or render contract
/// disagrees with the catalog's pinned policy.
pub fn check_policy_alignment(
    dim_override: Option<i32>,
    request_dimensions: Option<usize>,
    model: &str,
    max_chars: usize,
    policy: &EmbeddingPolicy,
) -> Result<i32> {
    if let Some(dim) = dim_override
        && dim != policy.dim
    {
        bail!(
            "--dim ({dim}) disagrees with catalog policy embedding_dim ({}); \
             align --dim or update pgokf.set_config('embedding_dim', ...) first",
            policy.dim
        );
    }
    if let Some(dimensions) = request_dimensions
        && i32::try_from(dimensions).ok() != Some(policy.dim)
    {
        bail!(
            "--dimensions ({dimensions}) disagrees with catalog policy embedding_dim ({})",
            policy.dim
        );
    }
    if !policy.model.is_empty() && model != policy.model {
        bail!(
            "--model ('{model}') disagrees with pinned catalog policy embedding_model ('{}'); \
             refusing to embed to prevent an infinite re-embedding loop",
            policy.model
        );
    }
    let contract = render_contract(max_chars);
    if !policy.contract.is_empty() && contract != policy.contract {
        bail!(
            "worker render contract ('{contract}') disagrees with pinned catalog policy \
             embedding_contract ('{}'); align --max-chars or update embedding_contract",
            policy.contract
        );
    }
    Ok(policy.dim)
}

/// Fetch one keyset page of active concepts whose embedding is missing or stale,
/// optionally scoped to a single bundle and resuming strictly after
/// `after = (bundle_id, concept_id)`.
///
/// Only active bundles (`b.enabled AND b.retired_at IS NULL`) are selected so
/// disabled or retired bundles never burn embedding API quota.
///
/// # Errors
///
/// Returns an error if the query fails.
pub async fn pending_concepts_page(
    client: &Client,
    bundle_id: Option<i64>,
    policy: &EmbeddingPolicy,
    after: Option<(i64, &str)>,
    limit: i64,
) -> Result<Vec<PendingConcept>> {
    let after_bundle = after.map(|(b, _)| b);
    let after_concept = after.map(|(_, c)| c);
    let rows = client
        .query(
            "SELECT c.bundle_id, c.id, c.title, c.description, c.body_text, c.file_hash
             FROM pgokf.concepts c
             JOIN pgokf.bundles b
                 ON b.id = c.bundle_id AND b.enabled AND b.retired_at IS NULL
             LEFT JOIN pgokf.concept_embedding e
                 ON e.bundle_id = c.bundle_id AND e.concept_id = c.id
             WHERE (e.concept_id IS NULL
                    OR e.source_file_hash IS NULL
                    OR e.model IS NULL
                    OR e.contract IS NULL
                    OR e.source_file_hash <> c.file_hash
                    OR e.dim <> $2
                    OR ($3 <> '' AND e.model IS DISTINCT FROM $3)
                    OR ($4 <> '' AND e.contract IS DISTINCT FROM $4))
               AND ($1::bigint IS NULL OR c.bundle_id = $1)
               AND ($5::bigint IS NULL
                    OR (c.bundle_id, c.id) > ($5::bigint, $6::text))
             ORDER BY c.bundle_id, c.id
             LIMIT $7",
            &[
                &bundle_id,
                &policy.dim,
                &policy.model,
                &policy.contract,
                &after_bundle,
                &after_concept,
                &limit,
            ],
        )
        .await
        .context("failed to list concepts needing an embedding")?;

    Ok(rows
        .into_iter()
        .map(|row| PendingConcept {
            bundle_id: row.get("bundle_id"),
            concept_id: row.get("id"),
            title: row.get("title"),
            description: row.get("description"),
            body_text: row.get("body_text"),
            file_hash: row.get("file_hash"),
        })
        .collect())
}

/// Store one concept's embedding through `pgokf.set_concept_embedding_cas`,
/// compare-and-setting against the concept's current `file_hash`.
///
/// Returns `Ok(false)` when the concept changed or was removed while inference
/// ran (retryable skip).
///
/// # Errors
///
/// Returns an error on database errors other than a concurrent removal.
pub async fn store_embedding(
    client: &Client,
    concept: &PendingConcept,
    embedding: &[f32],
    input_hash: &str,
    model: &str,
    contract: &str,
) -> Result<bool> {
    let result = client
        .query_one(
            "SELECT pgokf.set_concept_embedding_cas($1, $2, $3, $4, $5, $6, $7) AS stored",
            &[
                &concept.bundle_id,
                &concept.concept_id,
                &embedding,
                &concept.file_hash,
                &input_hash,
                &model,
                &contract,
            ],
        )
        .await;
    match result {
        Ok(row) => Ok(row.get("stored")),
        Err(error) => {
            if let Some(db_err) = error.as_db_error()
                && db_err.code().code() == "22023"
                && db_err.message().starts_with("no such ")
            {
                return Ok(false);
            }
            Err(error).with_context(|| {
                format!(
                    "failed to store embedding for concept '{}'",
                    concept.concept_id
                )
            })
        }
    }
}

/// Run one complete reconciliation pass against `PostgreSQL`: connect, validate
/// policy alignment, embed every pending active concept in batches, and close
/// the connection. When nothing is pending, zero inference calls are made.
///
/// # Errors
///
/// Returns an error if connecting, reading policy, embedding, or storing fails.
pub async fn run_pass(
    cfg: &ReconcileConfig,
    embeddings_client: &EmbeddingsClient,
) -> Result<ReconcileOutcome> {
    let never = std::future::pending::<Result<()>>();
    tokio::pin!(never);
    match run_pass_cancellable(cfg, embeddings_client, None, never).await {
        PassOrShutdown::Done(result) => result,
        PassOrShutdown::Shutdown(result) => result.map(|()| ReconcileOutcome::default()),
    }
}

async fn run_pass_cancellable<Shutdown>(
    cfg: &ReconcileConfig,
    embeddings_client: &EmbeddingsClient,
    bad_cache: Option<&mut BadRequestCache>,
    mut shutdown: Pin<&mut Shutdown>,
) -> PassOrShutdown<ReconcileOutcome>
where
    Shutdown: Future<Output = Result<()>>,
{
    if cfg.batch_size == 0 {
        return PassOrShutdown::Done(Err(anyhow::anyhow!(
            "embedding batch_size must be at least 1"
        )));
    }
    if cfg.max_chars == 0 {
        return PassOrShutdown::Done(Err(anyhow::anyhow!(
            "embedding max_chars must be at least 1"
        )));
    }

    let connect_result = tokio::select! {
        biased;
        res = shutdown.as_mut() => return PassOrShutdown::Shutdown(res),
        conn = pgokf_pgconn::connect(&cfg.database_url, cfg.tls) => conn,
    };
    let (pg_client, connection_handle) = match connect_result {
        Ok(parts) => parts,
        Err(error) => {
            return PassOrShutdown::Done(Err(error).context("connecting to PostgreSQL"));
        }
    };

    let result = embed_all(cfg, &pg_client, embeddings_client, bad_cache, shutdown).await;

    drop(pg_client);
    if let Err(error) = connection_handle.await {
        return PassOrShutdown::Done(Err(error).context("joining the PostgreSQL connection task"));
    }
    result
}

async fn embed_all<Shutdown>(
    cfg: &ReconcileConfig,
    pg_client: &Client,
    embeddings_client: &EmbeddingsClient,
    mut bad_cache: Option<&mut BadRequestCache>,
    mut shutdown: Pin<&mut Shutdown>,
) -> PassOrShutdown<ReconcileOutcome>
where
    Shutdown: Future<Output = Result<()>>,
{
    if let Err(error) = pg_client
        .batch_execute("SET statement_timeout = '60s'; SET lock_timeout = '15s';")
        .await
        .context("setting PostgreSQL timeouts")
    {
        return PassOrShutdown::Done(Err(error));
    }
    if let Some(tenant) = &cfg.tenant
        && let Err(error) = pgokf_pgconn::set_tenant(pg_client, tenant).await
    {
        return PassOrShutdown::Done(Err(error));
    }

    let policy = match embedding_policy(pg_client)
        .await
        .context("resolving the embedding policy")
    {
        Ok(policy) => policy,
        Err(error) => return PassOrShutdown::Done(Err(error)),
    };
    let dim = match check_policy_alignment(
        cfg.dim_override,
        embeddings_client.dimensions(),
        embeddings_client.model(),
        cfg.max_chars,
        &policy,
    ) {
        Ok(dim) => dim,
        Err(error) => return PassOrShutdown::Done(Err(error)),
    };

    let mut outcome = ReconcileOutcome::default();
    let mut cursor: Option<(i64, String)> = None;
    loop {
        let after = cursor.as_ref().map(|(b, id)| (*b, id.as_str()));
        let page = tokio::select! {
            biased;
            res = shutdown.as_mut() => return PassOrShutdown::Shutdown(res),
            page = pending_concepts_page(
                pg_client,
                cfg.bundle,
                &policy,
                after,
                PENDING_PAGE_LIMIT,
            ) => match page {
                Ok(page) => page,
                Err(error) => return PassOrShutdown::Done(Err(error)),
            },
        };
        if page.is_empty() {
            break;
        }
        if let Some(last) = page.last() {
            cursor = Some((last.bundle_id, last.concept_id.clone()));
        }

        let eligible: Vec<PendingConcept> = if let Some(cache) = bad_cache.as_deref() {
            page.into_iter().filter(|c| !cache.contains(c)).collect()
        } else {
            page
        };
        if eligible.is_empty() {
            continue;
        }

        eprintln!(
            "{}: processing page of {} pending concept(s) (dim={dim}, batch={}, model={})",
            cfg.log_prefix,
            eligible.len(),
            cfg.batch_size,
            embeddings_client.model(),
        );

        for batch in eligible.chunks(cfg.batch_size) {
            match embed_batch_resilient(
                cfg,
                pg_client,
                embeddings_client,
                dim,
                batch,
                bad_cache.as_deref_mut(),
                shutdown.as_mut(),
            )
            .await
            {
                PassOrShutdown::Done(Ok(batch_outcome)) => {
                    outcome.stored += batch_outcome.stored;
                    outcome.skipped_bad_request += batch_outcome.skipped_bad_request;
                    outcome.skipped_race += batch_outcome.skipped_race;
                }
                PassOrShutdown::Done(Err(error)) => return PassOrShutdown::Done(Err(error)),
                PassOrShutdown::Shutdown(res) => return PassOrShutdown::Shutdown(res),
            }
        }
    }

    PassOrShutdown::Done(Ok(outcome))
}

async fn embed_batch_resilient<Shutdown>(
    cfg: &ReconcileConfig,
    pg_client: &Client,
    embeddings_client: &EmbeddingsClient,
    dim: i32,
    batch: &[PendingConcept],
    mut bad_cache: Option<&mut BadRequestCache>,
    mut shutdown: Pin<&mut Shutdown>,
) -> PassOrShutdown<ReconcileOutcome>
where
    Shutdown: Future<Output = Result<()>>,
{
    let mut queue: Vec<&[PendingConcept]> = vec![batch];
    let mut total = ReconcileOutcome::default();
    while let Some(slice) = queue.pop() {
        if slice.is_empty() {
            continue;
        }
        match embed_batch(
            cfg,
            pg_client,
            embeddings_client,
            dim,
            slice,
            shutdown.as_mut(),
        )
        .await
        {
            PassOrShutdown::Shutdown(res) => return PassOrShutdown::Shutdown(res),
            PassOrShutdown::Done(Ok(part)) => {
                total.stored += part.stored;
                total.skipped_race += part.skipped_race;
            }
            PassOrShutdown::Done(Err(error)) if is_bad_request(&error) && slice.len() > 1 => {
                let mid = slice.len() / 2;
                queue.push(&slice[mid..]);
                queue.push(&slice[..mid]);
            }
            PassOrShutdown::Done(Err(error)) if is_bad_request(&error) => {
                let bad = &slice[0];
                total.skipped_bad_request += 1;
                if let Some(cache) = bad_cache.as_deref_mut() {
                    cache.insert(bad);
                }
                eprintln!(
                    "{}: skipping concept {}:{} after HTTP 400 from embeddings endpoint: {error:#}",
                    cfg.log_prefix, bad.bundle_id, bad.concept_id
                );
            }
            PassOrShutdown::Done(Err(error)) => return PassOrShutdown::Done(Err(error)),
        }
    }
    PassOrShutdown::Done(Ok(total))
}

async fn embed_batch<Shutdown>(
    cfg: &ReconcileConfig,
    pg_client: &Client,
    embeddings_client: &EmbeddingsClient,
    dim: i32,
    batch: &[PendingConcept],
    mut shutdown: Pin<&mut Shutdown>,
) -> PassOrShutdown<ReconcileOutcome>
where
    Shutdown: Future<Output = Result<()>>,
{
    let contract = render_contract(cfg.max_chars);
    let inputs: Vec<String> = batch
        .iter()
        .map(|concept| concept.embedding_input(cfg.max_chars))
        .collect();

    let vectors = tokio::select! {
        biased;
        res = shutdown.as_mut() => return PassOrShutdown::Shutdown(res),
        result = embeddings_client.embed(&inputs) => match result.context("calling the embeddings endpoint") {
            Ok(vectors) => vectors,
            Err(error) => return PassOrShutdown::Done(Err(error)),
        },
    };

    let mut outcome = ReconcileOutcome::default();
    for ((concept, input), vector) in batch.iter().zip(&inputs).zip(vectors) {
        let actual = i32::try_from(vector.len()).unwrap_or(i32::MAX);
        if actual != dim {
            return PassOrShutdown::Done(Err(anyhow::anyhow!(
                "endpoint returned a {actual}-dimension vector for concept '{}', but embedding_dim is {dim}",
                concept.concept_id,
            )));
        }
        let hash = input_hash(input);
        match store_embedding(
            pg_client,
            concept,
            &vector,
            &hash,
            embeddings_client.model(),
            &contract,
        )
        .await
        {
            Ok(true) => outcome.stored += 1,
            Ok(false) => {
                outcome.skipped_race += 1;
                eprintln!(
                    "{}: concept '{}' changed or was removed while embedding; skipping",
                    cfg.log_prefix, concept.concept_id,
                );
            }
            Err(error) => return PassOrShutdown::Done(Err(error)),
        }
    }

    PassOrShutdown::Done(Ok(outcome))
}

/// Event-driven embedding reconciliation loop backed by `PostgreSQL`
/// `LISTEN`/`NOTIFY` plus an optional on-demand [`Notify`] trigger.
///
/// - Issues `LISTEN <channel>` *before* running a startup/reconnect catch-up
///   pass so notifications arriving during startup are never missed.
/// - Remains completely idle between updates (zero polling cadence, zero
///   background database queries, zero idle inference calls).
/// - Reconciles on every catalog update notification (additions, edits,
///   removals, refreshes, or bundle lifecycle changes) and on every explicit
///   `on_demand` trigger, coalescing rapid bursts over a 500ms debounce window.
/// - Reconnects automatically with bounded exponential backoff if the database
///   restarts.
///
/// # Errors
///
/// Returns an error if `channel` is not a valid `PostgreSQL` identifier or if the
/// `shutdown` future resolves with an error.
pub async fn run_listen_loop<Shutdown>(
    cfg: &ReconcileConfig,
    embeddings_client: &EmbeddingsClient,
    channel: &str,
    on_demand: Option<Arc<Notify>>,
    shutdown: Shutdown,
) -> Result<()>
where
    Shutdown: Future<Output = Result<()>>,
{
    pgokf_pgconn::validate_listen_channel(channel)?;
    eprintln!(
        "{}: listening for catalog updates on PostgreSQL channel '{channel}' \
         (event-driven; no polling cadence)",
        cfg.log_prefix
    );

    tokio::pin!(shutdown);
    let mut backoff = RECONNECT_INITIAL_BACKOFF;
    let mut bad_cache = BadRequestCache::new(MAX_BAD_REQUEST_CACHE);

    loop {
        let connect_result = tokio::select! {
            biased;
            res = &mut shutdown => return res,
            conn = pgokf_pgconn::connect_listener(&cfg.database_url, cfg.tls) => conn,
        };

        let (listener_client, mut rx, conn_handle) = match connect_result {
            Ok(parts) => parts,
            Err(error) => {
                eprintln!(
                    "{}: listener connect failed ({error:#}); retrying in {}s",
                    cfg.log_prefix,
                    backoff.as_secs()
                );
                if let Some(res) = sleep_or_shutdown(backoff, shutdown.as_mut()).await {
                    return res;
                }
                backoff = (backoff * 2).min(RECONNECT_MAX_BACKOFF);
                continue;
            }
        };

        // Subscribe BEFORE the catch-up pass so updates committing during
        // catch-up are queued by PostgreSQL rather than missed.
        if let Err(error) = pgokf_pgconn::listen(&listener_client, channel).await {
            eprintln!(
                "{}: LISTEN {channel} failed ({error:#}); reconnecting in {}s",
                cfg.log_prefix,
                backoff.as_secs()
            );
            drop(listener_client);
            let _ = conn_handle.await;
            if let Some(res) = sleep_or_shutdown(backoff, shutdown.as_mut()).await {
                return res;
            }
            backoff = (backoff * 2).min(RECONNECT_MAX_BACKOFF);
            continue;
        }

        backoff = RECONNECT_INITIAL_BACKOFF;
        let initial_retry = match run_pass_cancellable(
            cfg,
            embeddings_client,
            Some(&mut bad_cache),
            shutdown.as_mut(),
        )
        .await
        {
            PassOrShutdown::Shutdown(res) => {
                drop(listener_client);
                let _ = conn_handle.await;
                return res;
            }
            PassOrShutdown::Done(result) => {
                let failed = result.is_err();
                log_pass_result(cfg, "catch-up", result);
                if failed { schedule_retry(cfg, 0) } else { None }
            }
        };

        let shutdown_result = drive_listener_session(
            cfg,
            embeddings_client,
            &mut rx,
            on_demand.as_deref(),
            &mut bad_cache,
            initial_retry,
            shutdown.as_mut(),
        )
        .await;

        drop(listener_client);
        let _ = conn_handle.await;

        if let Some(res) = shutdown_result {
            return res;
        }

        eprintln!(
            "{}: PostgreSQL listener connection closed; reconnecting in {}s",
            cfg.log_prefix,
            backoff.as_secs()
        );
        if let Some(res) = sleep_or_shutdown(backoff, shutdown.as_mut()).await {
            return res;
        }
        backoff = (backoff * 2).min(RECONNECT_MAX_BACKOFF);
    }
}

struct PendingRetry {
    sleep: Pin<Box<tokio::time::Sleep>>,
    next_attempt: usize,
}

fn schedule_retry(cfg: &ReconcileConfig, attempt_index: usize) -> Option<PendingRetry> {
    let delay = PASS_RETRY_DELAYS.get(attempt_index).copied()?;
    eprintln!(
        "{}: scheduling bounded retry {}/{} in {}s",
        cfg.log_prefix,
        attempt_index + 1,
        PASS_RETRY_DELAYS.len(),
        delay.as_secs(),
    );
    Some(PendingRetry {
        sleep: Box::pin(tokio::time::sleep(delay)),
        next_attempt: attempt_index + 1,
    })
}

async fn wait_retry(retry: Option<&mut PendingRetry>) {
    match retry {
        Some(pending) => pending.sleep.as_mut().await,
        None => std::future::pending::<()>().await,
    }
}

async fn sleep_or_shutdown<Shutdown>(
    delay: Duration,
    mut shutdown: Pin<&mut Shutdown>,
) -> Option<Result<()>>
where
    Shutdown: Future<Output = Result<()>>,
{
    tokio::select! {
        biased;
        res = shutdown.as_mut() => Some(res),
        () = tokio::time::sleep(delay) => None,
    }
}

async fn drive_listener_session<Shutdown>(
    cfg: &ReconcileConfig,
    embeddings_client: &EmbeddingsClient,
    rx: &mut tokio::sync::mpsc::Receiver<tokio_postgres::Notification>,
    on_demand: Option<&Notify>,
    bad_cache: &mut BadRequestCache,
    mut pending_retry: Option<PendingRetry>,
    mut shutdown: Pin<&mut Shutdown>,
) -> Option<Result<()>>
where
    Shutdown: Future<Output = Result<()>>,
{
    loop {
        let (trigger_label, retry_attempt): (String, usize) = tokio::select! {
            biased;
            res = shutdown.as_mut() => return Some(res),
            maybe_notif = rx.recv() => {
                let notif = maybe_notif?;
                match debounce_burst(rx, shutdown.as_mut()).await {
                    DebounceOutcome::Shutdown(res) => return Some(res),
                    DebounceOutcome::Disconnected => return None,
                    DebounceOutcome::Ready(1) => (format!("catalog update ({})", notif.payload()), 0),
                    DebounceOutcome::Ready(n) => (
                        format!("catalog update ({n} coalesced notifications)"),
                        0,
                    ),
                }
            }
            () = wait_on_demand(on_demand) => ("on-demand request".to_owned(), 0),
            () = wait_retry(pending_retry.as_mut()) => {
                let attempt = pending_retry.take().map_or(0, |r| r.next_attempt);
                (format!("bounded retry {attempt}/{}", PASS_RETRY_DELAYS.len()), attempt)
            }
        };

        // Preempt any earlier retry timer once a fresh pass starts.
        pending_retry = None;
        match run_pass_cancellable(cfg, embeddings_client, Some(bad_cache), shutdown.as_mut()).await
        {
            PassOrShutdown::Shutdown(res) => return Some(res),
            PassOrShutdown::Done(result) => {
                let failed = result.is_err();
                log_pass_result(cfg, &trigger_label, result);
                if failed {
                    pending_retry = schedule_retry(cfg, retry_attempt);
                }
            }
        }
    }
}

enum DebounceOutcome {
    Ready(usize),
    Disconnected,
    Shutdown(Result<()>),
}

async fn debounce_burst<Shutdown>(
    rx: &mut tokio::sync::mpsc::Receiver<tokio_postgres::Notification>,
    mut shutdown: std::pin::Pin<&mut Shutdown>,
) -> DebounceOutcome
where
    Shutdown: Future<Output = Result<()>>,
{
    let debounce = tokio::time::sleep(DEBOUNCE_WINDOW);
    tokio::pin!(debounce);
    let mut burst = 1_usize;
    loop {
        tokio::select! {
            biased;
            res = shutdown.as_mut() => return DebounceOutcome::Shutdown(res),
            () = &mut debounce => return DebounceOutcome::Ready(burst),
            more = rx.recv() => {
                if more.is_some() {
                    burst += 1;
                } else {
                    return DebounceOutcome::Disconnected;
                }
            }
        }
    }
}

async fn wait_on_demand(trigger: Option<&Notify>) {
    match trigger {
        Some(notify) => notify.notified().await,
        None => std::future::pending::<()>().await,
    }
}

fn log_pass_result(cfg: &ReconcileConfig, reason: &str, result: Result<ReconcileOutcome>) {
    match result {
        Ok(outcome) => {
            if outcome.stored > 0 || outcome.skipped_bad_request > 0 || outcome.skipped_race > 0 {
                eprintln!(
                    "{}: reconciled after {reason}: stored={} skipped_400={} skipped_race={}",
                    cfg.log_prefix,
                    outcome.stored,
                    outcome.skipped_bad_request,
                    outcome.skipped_race
                );
            } else if reason != "catch-up" {
                eprintln!(
                    "{}: reconciled after {reason}: 0 pending embeddings (removals already cascaded)",
                    cfg.log_prefix
                );
            }
        }
        Err(error) => {
            eprintln!(
                "{}: embedding reconciliation failed after {reason}: {error:#}",
                cfg.log_prefix
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn concept(title: Option<&str>, description: Option<&str>, body: &str) -> PendingConcept {
        PendingConcept {
            bundle_id: 1,
            concept_id: "a/b".to_owned(),
            title: title.map(str::to_owned),
            description: description.map(str::to_owned),
            body_text: body.to_owned(),
            file_hash: "hash".to_owned(),
        }
    }

    #[test]
    fn embedding_input_joins_present_sections_with_blank_lines() {
        let concept = concept(Some("Title"), Some("Desc"), "Body");
        assert_eq!(concept.embedding_input(1000), "Title\n\nDesc\n\nBody");
    }

    #[test]
    fn embedding_input_skips_absent_and_empty_sections() {
        let concept = concept(Some(""), None, "Body");
        assert_eq!(concept.embedding_input(1000), "Body");
    }

    #[test]
    fn embedding_input_truncates_on_a_char_boundary() {
        let concept = concept(None, None, "áéíóú");
        assert_eq!(concept.embedding_input(3), "áéí");
    }

    #[test]
    fn render_contract_and_input_hash_are_deterministic() {
        assert_eq!(render_contract(8000), "pgokf-embed/v1/max-chars:8000");
        assert_eq!(render_contract(4000), "pgokf-embed/v1/max-chars:4000");
        let hash = input_hash("Title\n\nBody");
        assert_eq!(hash, blake3::hash(b"Title\n\nBody").to_hex().to_string());
        assert_eq!(hash.len(), 64);
        assert_ne!(hash, input_hash("Title\n\nBody!"));
    }

    #[test]
    fn check_policy_alignment_validates_dim_model_and_contract() {
        let policy = EmbeddingPolicy {
            dim: 1536,
            model: "text-embedding-3-large".to_owned(),
            contract: "pgokf-embed/v1/max-chars:8000".to_owned(),
        };
        assert_eq!(
            check_policy_alignment(
                Some(1536),
                Some(1536),
                "text-embedding-3-large",
                8000,
                &policy
            )
            .unwrap(),
            1536
        );
        assert!(
            check_policy_alignment(None, Some(3072), "text-embedding-3-large", 8000, &policy)
                .is_err()
        );
        assert!(
            check_policy_alignment(None, Some(1536), "text-embedding-3-small", 8000, &policy)
                .is_err()
        );
        assert!(
            check_policy_alignment(None, Some(1536), "text-embedding-3-large", 4000, &policy)
                .is_err()
        );
    }

    #[test]
    fn bad_request_cache_evicts_fifo_and_resets_when_file_hash_changes() {
        let mut cache = BadRequestCache::new(2);
        let c1 = PendingConcept {
            bundle_id: 1,
            concept_id: "doc/1".to_owned(),
            title: None,
            description: None,
            body_text: "body".to_owned(),
            file_hash: "hash-v1".to_owned(),
        };
        let c1_edited = PendingConcept {
            file_hash: "hash-v2".to_owned(),
            ..c1.clone()
        };
        let c2 = PendingConcept {
            concept_id: "doc/2".to_owned(),
            ..c1.clone()
        };
        let c3 = PendingConcept {
            concept_id: "doc/3".to_owned(),
            ..c1.clone()
        };

        cache.insert(&c1);
        assert!(cache.contains(&c1));
        assert!(!cache.contains(&c1_edited));

        cache.insert(&c2);
        cache.insert(&c3);
        assert!(!cache.contains(&c1), "oldest entry evicted at capacity");
        assert!(cache.contains(&c2));
        assert!(cache.contains(&c3));
    }
}
