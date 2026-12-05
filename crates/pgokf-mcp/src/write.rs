// SPDX-License-Identifier: AGPL-3.0-only
//! The tools that change the catalog, for the `writer` and `admin` roles.
//!
//! They need a connection of their own - a `pgokf_writer`-capable role,
//! given with `--writer-url` - because everything else this server does it
//! does as a reader. Without one the tools are not advertised (discovery
//! lists only what this process can execute; see `policy`), and a call to
//! one is refused with the `writer_unavailable` code.
//!
//! Four rules hold whatever writes:
//!
//! - **A contribution arrives unverified.** Whatever the incoming document
//!   claims under `verified` is set aside, visibly, with who set it aside and
//!   why ([`Document::contribute_new`] / [`Document::contribute_edit`], the
//!   same code the web UI's upload and edit paths run), and it may not put
//!   another person's name to its origin. A verification is granted by an
//!   approver reviewing the document; it is never something a contributor -
//!   a person or an agent - can type into one. `generated` names the token
//!   as `agent:<name>`, so the trust tier the extension derives says an
//!   agent produced it.
//! - **A write is a full snapshot.** `pgokf.register_bundle_content` replaces
//!   a content bundle with exactly the files it is given, so one document is
//!   written by reading the bundle, changing the one entry, and sending all
//!   of it back.
//! - **That snapshot is serialized across every writer**, not merely within
//!   this process: the read and the write run in one transaction holding a
//!   PostgreSQL advisory lock on the bundle's name, so a second server, or
//!   the web UI, cannot interleave and drop what the other wrote.
//! - **A write that could not put the bundle back as it found it is
//!   refused.** The snapshot is built from what the catalog stores, so a
//!   bundle carrying anything the catalog does not store the bytes of - an
//!   `index.md`, a `log.md` - is refused rather than written back without
//!   them. So is one too large to hold in memory, and one whose name does
//!   not resolve to the row that was read.

use crate::service::DomainError;
use anyhow::{Context, Result, anyhow};
use pgokf_companion::documents::{Document, now_iso};
use pgokf_pgconn::Pool;
use serde_json::{Value, json};
use tokio_postgres::{Client, Transaction};

/// The largest bundle a single document write will rewrite. A write reads
/// the whole bundle into memory and sends it back, so the ceiling is what
/// this process is willing to hold at once - far below the catalog's own
/// `max_bundle_files`.
const MAX_SNAPSHOT_FILES: i32 = 5_000;
/// The same ceiling in bytes.
const MAX_SNAPSHOT_BYTES: i64 = 64 * 1024 * 1024;
/// How much of a caller-supplied value an error message repeats back.
const ECHO_MAX: usize = 96;

/// The most writer connections open at once: one, so writes run one at a
/// time, as they always have. Writers of the same bundle in other processes
/// are kept apart by the bundle lock, not by this.
pub(crate) const WRITER_CONNECTIONS: usize = 1;

/// The `pgokf_writer` connections. Each write borrows one for the single
/// transaction it runs in; the pool sets each one's lock wait, statement
/// bound and tenant before handing it out (see `Catalog::with_writer`).
pub(crate) struct WriterConn {
    pool: Pool,
}

impl WriterConn {
    pub(crate) fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

/// Whether `tool` is one of the tools that change the catalog. `list_bundles`
/// is not among them: it only reads, so it is served by the reader and works
/// on an endpoint with no writer connection at all.
#[cfg(test)]
pub(crate) fn is_write_tool(tool: &str) -> bool {
    crate::registry::by_name(tool)
        .is_some_and(|spec| spec.availability == crate::registry::Availability::Writer)
}

/// As much of a caller-supplied value as an error message repeats.
fn echo(value: &str) -> String {
    let mut out: String = value.chars().take(ECHO_MAX).collect();
    if out.chars().count() < value.chars().count() {
        out.push('…');
    }
    out
}

/// The writing and administering tools, as `tools/list` declares them.
#[cfg(test)]
pub(crate) fn tool_definitions() -> Value {
    Value::Array(
        crate::registry::all()
            .iter()
            .filter(|spec| {
                spec.availability == crate::registry::Availability::Writer
                    || spec.name == "list_bundles"
            })
            .map(|spec| spec.definition(false))
            .collect(),
    )
}

/// One bundle, as the write tools resolve it.
#[derive(Debug)]
struct Bundle {
    id: i64,
    name: String,
    source_type: String,
    file_count: i32,
    retired: bool,
}

impl Bundle {
    /// That this is a content bundle, which is the only kind this API writes.
    fn content(&self) -> Result<&Self> {
        if self.source_type == "content" {
            return Ok(self);
        }
        Err(DomainError::InvalidArgument(format!(
            "bundle {} ({}) is a {} bundle: its documents come from the directory the database \
             server reads, so they are changed there and picked up by refresh_bundle, not \
             written through this API",
            self.id,
            echo(&self.name),
            self.source_type
        ))
        .into())
    }
}

/// Dispatch one tool that changes the catalog. `actor` is the OKF actor
/// recorded as the producer of anything written.
pub(crate) async fn call(
    writer: &WriterConn,
    tool: &str,
    args: &Value,
    actor: &str,
) -> Result<Value> {
    // One transaction per call, so the read a write is based on and the
    // write itself cannot be separated by anyone else's. A refusal rolls it
    // back, so nothing half-written survives.
    let connection = writer.pool.checkout().await?;
    connection
        .transaction(None, async |tx| match tool {
            "put_document" => put_document(tx, args, actor).await,
            "delete_document" => delete_document(tx, args).await,
            "create_content_bundle" => create_content_bundle(tx, args).await,
            "refresh_bundle" => refresh_bundle(tx, args).await,
            "set_bundle_state" => set_bundle_state(tx, args).await,
            other => {
                Err(DomainError::InvalidArgument(format!("unknown tool '{}'", echo(other))).into())
            }
        })
        .await
}

/// The bundles in the catalog. A read, so it is served by the reader
/// connection and answers on an endpoint that holds no writer.
pub(crate) async fn list_bundles(client: &Client, args: &Value) -> Result<Value> {
    let include_retired = args
        .get("include_retired")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let row = client
        .query_one(
            "SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t.id), '[]'::jsonb) FROM (
                 SELECT b.id, coalesce(b.name, b.path) AS name, b.source_type,
                        b.enabled, (b.retired_at IS NOT NULL) AS retired, b.file_count
                 FROM pgokf.bundles b
                 WHERE $1 OR b.retired_at IS NULL
             ) t",
            &[&include_retired],
        )
        .await
        .context("listing bundles")?;
    Ok(row.get(0))
}

/// Hold the lock every writer of this content bundle takes, for the rest of
/// the transaction: the web UI, another instance of this server, and this
/// one all serialize on it, so a read-modify-write cannot interleave with
/// another and drop what it wrote. The key is the bundle's **name**, which
/// is what `register_bundle_content` addresses.
async fn lock_bundle_name(tx: &Transaction<'_>, name: &str) -> Result<()> {
    tx.execute(
        "SELECT pg_advisory_xact_lock(
             hashtext('pgokf.content_bundle:' || coalesce(nullif(current_setting('pgokf.tenant', true), ''), 'default')),
             hashtext($1)
         )",
        &[&name],
    )
    .await
    .context("waiting for the bundle's other writers")?;
    Ok(())
}

/// The bundle an argument names, by id or by name.
async fn resolve(tx: &Transaction<'_>, args: &Value) -> Result<Bundle> {
    let by_id = match args.get("bundle_id") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_i64().ok_or_else(|| {
            DomainError::InvalidArgument("argument 'bundle_id' must be an integer".into())
        })?),
    };
    let by_name = args.get("bundle").and_then(Value::as_str);
    let row = match (by_id, by_name) {
        (None, None) => {
            return Err(DomainError::InvalidArgument(
                "name the bundle: pass 'bundle' (its name) or 'bundle_id'".into(),
            )
            .into());
        }
        (Some(_), Some(_)) => {
            return Err(DomainError::InvalidArgument(
                "pass 'bundle' or 'bundle_id', not both".into(),
            )
            .into());
        }
        (Some(id), None) => tx
            .query_opt(
                "SELECT b.id, coalesce(b.name, b.path), b.source_type, b.file_count,
                        (b.retired_at IS NOT NULL)
                 FROM pgokf.bundles b WHERE b.id = $1",
                &[&id],
            )
            .await
            .context("looking the bundle up")?
            .ok_or_else(|| DomainError::NotFound(format!("no bundle has id {id}")))?,
        (None, Some(name)) => tx
            .query_opt(
                "SELECT b.id, coalesce(b.name, b.path), b.source_type, b.file_count,
                        (b.retired_at IS NOT NULL)
                 FROM pgokf.bundles b WHERE b.name = $1",
                &[&name],
            )
            .await
            .map_err(|_| {
                // More than one row: a name that is not this session's alone.
                DomainError::Conflict(format!(
                    "'{}' does not name one bundle in this session: start this server with \
                     --tenant, or pass 'bundle_id'",
                    echo(name)
                ))
            })?
            .ok_or_else(|| {
                DomainError::NotFound(format!(
                    "no bundle is named '{}'; list_bundles shows them",
                    echo(name)
                ))
            })?,
    };
    Ok(Bundle {
        id: row.try_get(0)?,
        name: row.try_get(1)?,
        source_type: row.try_get(2)?,
        file_count: row.try_get(3)?,
        retired: row.try_get(4)?,
    })
}

/// That the bundle this write will address by name is the one that was read
/// by id, and that it is this session's to write.
///
/// `pgokf.register_bundle_content` resolves a content bundle by **name**
/// within the session's own tenant, which is not necessarily the row a
/// lookup by id found: on a session that is not scoped to a tenant, writing
/// a bundle read from one tenant would create or replace a different bundle
/// in another. Refuse rather than write to the wrong row.
async fn same_bundle(tx: &Transaction<'_>, bundle: &Bundle) -> Result<()> {
    let row = tx
        .query_one(
            "SELECT count(*), min(b.id)
             FROM pgokf.bundles b
             WHERE b.name = $1 AND b.source_type = 'content'
               AND b.tenant_id
                   = coalesce(nullif(current_setting('pgokf.tenant', true), ''), 'default')",
            &[&bundle.name],
        )
        .await
        .context("checking the bundle's name")?;
    let seen: i64 = row.try_get(0)?;
    let only: Option<i64> = row.try_get(1)?;
    if seen == 1 && only == Some(bundle.id) {
        return Ok(());
    }
    Err(DomainError::Conflict(format!(
        "this server cannot write bundle {}: a write addresses a content bundle by name, and \
         in this server's own tenant '{}' is not that bundle alone ({seen} match). A bundle \
         belonging to another tenant is written by a server started with that --tenant",
        bundle.id,
        echo(&bundle.name)
    ))
    .into())
}

/// That the catalog keeps document sources. Without them a bundle cannot be
/// read back to be written whole, so a write would drop every document it
/// did not carry.
async fn ensure_sources(tx: &Transaction<'_>) -> Result<()> {
    let row = tx
        .query_one(
            "SELECT coalesce((pgokf.get_config() ->> 'store_source')::boolean, false)",
            &[],
        )
        .await
        .context("reading the catalog's configuration")?;
    if row.try_get::<_, bool>(0)? {
        return Ok(());
    }
    Err(DomainError::Conflict(
        "this catalog does not keep document sources (store_source is off), so a bundle cannot \
         be read back to be written whole. An admin turns it on with \
         pgokf.set_config('store_source', 'true') and refreshes the bundles"
            .into(),
    )
    .into())
}

/// That nothing in this bundle would be lost by writing it back from what
/// the catalog stores.
///
/// A bundle's reserved files - `index.md`, which carries its `okf_version`,
/// and `log.md`, which carries its changelog - are read at sync time and
/// are not concepts, so the catalog keeps no bytes to write back. A full
/// snapshot that omitted them would silently drop the bundle's version and
/// its whole log, so a bundle that has them is refused instead.
async fn ensure_nothing_lost(tx: &Transaction<'_>, bundle: &Bundle) -> Result<()> {
    let row = tx
        .query_one(
            "SELECT b.okf_version IS NOT NULL,
                    EXISTS (SELECT 1 FROM pgokf.bundle_log l WHERE l.bundle_id = b.id)
             FROM pgokf.bundles b WHERE b.id = $1",
            &[&bundle.id],
        )
        .await
        .context("checking what the bundle carries")?;
    let has_index: bool = row.try_get(0)?;
    let has_log: bool = row.try_get(1)?;
    if !has_index && !has_log {
        return Ok(());
    }
    let carries = match (has_index, has_log) {
        (true, true) => "an index.md and a log.md",
        (true, false) => "an index.md",
        _ => "a log.md",
    };
    Err(DomainError::Conflict(format!(
        "bundle {} ({}) carries {carries}. Those are the bundle's own bookkeeping, not \
         documents, so the catalog keeps no bytes of them - and writing one document rewrites \
         the whole bundle from what it does keep, which would drop them. The write is refused \
         rather than made at that cost. A bundle an ingestion companion streams in is changed \
         at its source and re-synced; one built here can be re-created without those files",
        bundle.id,
        echo(&bundle.name)
    ))
    .into())
}

/// That this write will not put more into memory than this process is
/// willing to hold.
fn ensure_small_enough(bundle: &Bundle) -> Result<()> {
    if bundle.file_count > MAX_SNAPSHOT_FILES {
        return Err(DomainError::InvalidArgument(format!(
            "bundle {} holds {} files; writing one document rewrites the whole bundle, and this \
             server rewrites at most {MAX_SNAPSHOT_FILES}",
            bundle.id, bundle.file_count
        ))
        .into());
    }
    Ok(())
}

/// The paths a document write may not take: a skill package's manifest, and
/// anything inside a package this bundle already holds (including root-level
/// skill packages with `package_root == ""`). A package is served to agents
/// whole by `get_skill`, scripts included, so it is not something a
/// contribution edits its way into.
async fn ensure_not_a_package(tx: &Transaction<'_>, bundle: &Bundle, path: &str) -> Result<()> {
    let lower = path.to_ascii_lowercase();
    if lower == "skill.md" || lower.ends_with("/skill.md") {
        return Err(DomainError::InvalidArgument(format!(
            "{} would be a skill package's manifest. A package is served to agents whole, \
             scripts included, so it is not written through this API",
            echo(path)
        ))
        .into());
    }
    let roots = tx
        .query(
            "SELECT package_root FROM pgokf.skills WHERE bundle_id = $1",
            &[&bundle.id],
        )
        .await
        .context("reading the bundle's skill packages")?;
    for row in &roots {
        let root: String = row.try_get(0)?;
        if root.is_empty() {
            if path.starts_with("scripts/")
                || path.starts_with("references/")
                || path.starts_with("assets/")
            {
                return Err(DomainError::InvalidArgument(format!(
                    "{} is inside the root skill package, which is served to agents whole; it is \
                     not written through this API",
                    echo(path)
                ))
                .into());
            }
        } else if path.starts_with(&format!("{root}/")) {
            return Err(DomainError::InvalidArgument(format!(
                "{} is inside the skill package {root}, which is served to agents whole; it is \
                 not written through this API",
                echo(path)
            ))
            .into());
        }
    }
    Ok(())
}

/// Every file of a content bundle as it stands, ready to be sent back.
async fn snapshot(tx: &Transaction<'_>, bundle_id: i64) -> Result<Vec<(String, Vec<u8>)>> {
    // Asked before the bytes are fetched: reading them to find out how many
    // there were would be the very thing the ceiling is for.
    let held: i64 = tx
        .query_one(
            "SELECT coalesce(sum(octet_length(
                 coalesce(sk.skill_md, sc.exact_bytes, rd.exact_bytes, s.raw_content)
             )), 0)::bigint
             FROM pgokf.concepts c
             LEFT JOIN pgokf.concept_source s
                    ON s.bundle_id = c.bundle_id AND s.concept_id = c.id
             LEFT JOIN pgokf.skills sk ON sk.bundle_id = c.bundle_id AND sk.concept_id = c.id
             LEFT JOIN pgokf.scripts sc ON sc.bundle_id = c.bundle_id AND sc.concept_id = c.id
             LEFT JOIN pgokf.reference_documents rd
                    ON rd.bundle_id = c.bundle_id AND rd.concept_id = c.id
             WHERE c.bundle_id = $1",
            &[&bundle_id],
        )
        .await
        .context("measuring the bundle")?
        .try_get(0)?;
    if held > MAX_SNAPSHOT_BYTES {
        return Err(DomainError::InvalidArgument(format!(
            "bundle {bundle_id} holds {} MiB of documents; writing one rewrites the whole \
             bundle, and this server does not hold more than {} MiB at once",
            held / (1024 * 1024),
            MAX_SNAPSHOT_BYTES / (1024 * 1024)
        ))
        .into());
    }
    let rows = tx
        .query(
            "SELECT c.path,
                    coalesce(sk.skill_md, sc.exact_bytes, rd.exact_bytes, s.raw_content)
             FROM pgokf.concepts c
             LEFT JOIN pgokf.concept_source s
                    ON s.bundle_id = c.bundle_id AND s.concept_id = c.id
             LEFT JOIN pgokf.skills sk ON sk.bundle_id = c.bundle_id AND sk.concept_id = c.id
             LEFT JOIN pgokf.scripts sc ON sc.bundle_id = c.bundle_id AND sc.concept_id = c.id
             LEFT JOIN pgokf.reference_documents rd
                    ON rd.bundle_id = c.bundle_id AND rd.concept_id = c.id
             WHERE c.bundle_id = $1
             ORDER BY c.path",
            &[&bundle_id],
        )
        .await
        .context("reading the bundle's documents")?;
    let mut files = Vec::with_capacity(rows.len());
    let mut carried = 0_i64;
    for row in &rows {
        let path: String = row.try_get(0)?;
        let bytes: Option<Vec<u8>> = row.try_get(1)?;
        // A document whose bytes the catalog does not hold cannot be sent
        // back, and sending the rest would delete it. Refuse the write.
        let bytes = bytes.ok_or_else(|| {
            anyhow!(
                "the catalog holds no source for {}, so the bundle cannot be written whole \
                 without losing it; refresh the bundle with store_source on first",
                echo(&path)
            )
        })?;
        // The measure above is the bound; this is the same tally kept while
        // the rows are turned into owned buffers, in case they disagree.
        carried = carried.saturating_add(i64::try_from(bytes.len()).unwrap_or(i64::MAX));
        if carried > MAX_SNAPSHOT_BYTES {
            return Err(DomainError::InvalidArgument(format!(
                "bundle {bundle_id} holds more than {} MiB of documents; writing one rewrites \
                 the whole bundle, and this server does not hold that much at once",
                MAX_SNAPSHOT_BYTES / (1024 * 1024)
            ))
            .into());
        }
        files.push((path, bytes));
    }
    Ok(files)
}

/// Send a whole content bundle back, replacing what is there.
async fn resync(
    tx: &Transaction<'_>,
    bundle: &Bundle,
    files: &[(String, Vec<u8>)],
) -> Result<Value> {
    let paths: Vec<&str> = files.iter().map(|(path, _)| path.as_str()).collect();
    let contents: Vec<&[u8]> = files.iter().map(|(_, bytes)| bytes.as_slice()).collect();
    let row = tx
        .query_one(
            "SELECT to_jsonb(r) FROM pgokf.register_bundle_content($1, $2, $3, '{}'::jsonb) r",
            &[&bundle.name, &paths, &contents],
        )
        .await
        .context("writing the bundle")?;
    let outcome: Value = row.get(0);
    // The write addressed the bundle by name; prove it landed on the row
    // that was read, rather than creating or replacing another.
    let landed = outcome.get("bundle_id").and_then(Value::as_i64);
    if landed != Some(bundle.id) {
        return Err(anyhow!(
            "the write addressed bundle {} by name but landed on {:?}; nothing was kept",
            bundle.id,
            landed
        ));
    }
    Ok(outcome)
}

/// The content bundle a document tool names, checked every way a write
/// needs before anything is read: locked, this session's, whole, and small
/// enough to rewrite.
async fn writable(tx: &Transaction<'_>, args: &Value) -> Result<Bundle> {
    ensure_sources(tx).await?;
    let bundle = resolve(tx, args).await?;
    bundle.content()?;
    lock_bundle_name(tx, &bundle.name).await?;
    // Re-read under the lock: another writer may have changed it between
    // the lookup and the lock.
    let bundle = resolve(tx, args).await?;
    bundle.content()?;
    same_bundle(tx, &bundle).await?;
    if bundle.retired {
        return Err(DomainError::Conflict(format!(
            "bundle {} ({}) is retired: it is out of the catalog until it is brought back, \
             which set_bundle_state does",
            bundle.id,
            echo(&bundle.name)
        ))
        .into());
    }
    ensure_nothing_lost(tx, &bundle).await?;
    ensure_small_enough(&bundle)?;
    Ok(bundle)
}

async fn put_document(tx: &Transaction<'_>, args: &Value, actor: &str) -> Result<Value> {
    let path = require_path(args)?;
    let text = args.get("text").and_then(Value::as_str).ok_or_else(|| {
        DomainError::InvalidArgument("missing required string argument 'text'".into())
    })?;

    let bundle = writable(tx, args).await?;
    ensure_not_a_package(tx, &bundle, &path).await?;

    let mut files = snapshot(tx, bundle.id).await?;
    let existing = files.iter().position(|(stored, _)| *stored == path);
    // Whether this replaces a document is decided by the path being there,
    // never by whether the stored bytes happen to parse: a stored file that
    // does not parse is still a document being replaced.
    let stored = existing
        .and_then(|at| std::str::from_utf8(&files[at].1).ok())
        .and_then(|text| Document::parse(text).ok());

    let mut document = Document::parse(text)
        .map_err(|why| DomainError::InvalidArgument(format!("{}: {why}", echo(&path))))?;
    let now = now_iso();
    let set_aside = if existing.is_some() {
        document.contribute_edit(actor, &now, stored.as_ref())
    } else {
        document
            .contribute_new(actor, &now)
            .map_err(|why| DomainError::InvalidArgument(format!("{}: {why}", echo(&path))))?
    };
    document
        .validate(&path)
        .map_err(|why| DomainError::InvalidArgument(format!("{}: {why}", echo(&path))))?;
    let bytes = document.render().into_bytes();

    match existing {
        Some(at) => files[at].1 = bytes,
        None => files.push((path.clone(), bytes)),
    }
    files.sort_by(|(a, _), (b, _)| a.cmp(b));
    let outcome = resync(tx, &bundle, &files).await?;

    // What the document ends up declaring, which is what the catalog derives
    // the trust tier from - not simply this token, since a contribution may
    // record the pipeline that produced it.
    let generated_by = document
        .actor_of("generated")
        .unwrap_or_else(|| actor.to_owned());
    Ok(json!({
        "bundle_id": bundle.id,
        "bundle": bundle.name,
        "path": path,
        "replaced": existing.is_some(),
        "written_by": actor,
        "generated_by": generated_by,
        "verifications_set_aside": set_aside,
        "sync": outcome,
        "note": "Written as machine-generated. A person reviews it in the catalog's web UI; \
                 until then its trust tier is not human-reviewed.",
    }))
}

async fn delete_document(tx: &Transaction<'_>, args: &Value) -> Result<Value> {
    let path = require_path(args)?;
    let bundle = writable(tx, args).await?;
    // A package is served to agents whole; taking a file out of one - its
    // manifest most of all - is not a document deletion.
    ensure_not_a_package(tx, &bundle, &path).await?;

    let mut files = snapshot(tx, bundle.id).await?;
    let before = files.len();
    files.retain(|(stored, _)| *stored != path);
    if files.len() == before {
        return Err(DomainError::NotFound(format!(
            "{} holds no document at {}",
            echo(&bundle.name),
            echo(&path)
        ))
        .into());
    }
    let outcome = resync(tx, &bundle, &files).await?;

    Ok(json!({
        "bundle_id": bundle.id,
        "bundle": bundle.name,
        "path": path,
        "deleted": true,
        "sync": outcome,
    }))
}

async fn create_content_bundle(tx: &Transaction<'_>, args: &Value) -> Result<Value> {
    let name = args
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            DomainError::InvalidArgument("missing required string argument 'name'".into())
        })?;
    // Registering an existing content bundle with no files would empty it,
    // so the check and the creation are one: the lock is what every other
    // writer of this name takes too.
    lock_bundle_name(tx, name).await?;
    let taken: bool = tx
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pgokf.bundles WHERE name = $1 OR path = 'content:' || $1)",
            &[&name],
        )
        .await
        .context("checking the bundle name")?
        .try_get(0)?;
    if taken {
        return Err(DomainError::Conflict(format!(
            "a bundle named '{}' already exists",
            echo(name)
        ))
        .into());
    }
    let row = tx
        .query_one(
            "SELECT to_jsonb(r)
             FROM pgokf.register_bundle_content($1, '{}'::text[], '{}'::bytea[], '{}'::jsonb) r",
            &[&name],
        )
        .await
        .context("creating the bundle")?;
    Ok(json!({ "created": name, "sync": row.get::<_, Value>(0) }))
}

async fn refresh_bundle(tx: &Transaction<'_>, args: &Value) -> Result<Value> {
    let bundle = resolve(tx, args).await?;
    if bundle.source_type == "content" {
        return Err(DomainError::InvalidArgument(format!(
            "bundle {} ({}) is a content bundle: it has no source to re-read, and its documents \
             are written with put_document",
            bundle.id,
            echo(&bundle.name)
        ))
        .into());
    }
    let row = tx
        .query_one(
            "SELECT to_jsonb(r) FROM pgokf.refresh_bundle($1) r",
            &[&bundle.id],
        )
        .await
        .context("refreshing the bundle")?;
    Ok(json!({ "bundle_id": bundle.id, "bundle": bundle.name, "sync": row.get::<_, Value>(0) }))
}

async fn set_bundle_state(tx: &Transaction<'_>, args: &Value) -> Result<Value> {
    let state = args.get("state").and_then(Value::as_str).ok_or_else(|| {
        DomainError::InvalidArgument("missing required string argument 'state'".into())
    })?;
    let bundle = resolve(tx, args).await?;
    let sql = match state {
        "enabled" => "SELECT pgokf.set_bundle_enabled($1, true)",
        "disabled" => "SELECT pgokf.set_bundle_enabled($1, false)",
        "retired" => "SELECT pgokf.retire_bundle($1)",
        "active" => "SELECT pgokf.unretire_bundle($1)",
        other => {
            return Err(DomainError::InvalidArgument(format!(
                "'state' is enabled, disabled, retired, or active, not '{}'",
                echo(other)
            ))
            .into());
        }
    };
    tx.execute(sql, &[&bundle.id])
        .await
        .with_context(|| format!("setting bundle {} to {state}", bundle.id))?;
    Ok(json!({ "bundle_id": bundle.id, "bundle": bundle.name, "state": state }))
}

/// The `path` argument, which every document tool needs. Rejects NUL bytes,
/// leading slashes, backslashes, and `.` / `..` segments up front.
fn require_path(args: &Value) -> Result<String> {
    let path = args
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .ok_or_else(|| {
            DomainError::InvalidArgument("missing required string argument 'path'".into())
        })?;
    if path.starts_with('/')
        || path.contains('\0')
        || path.contains('\\')
        || path
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(DomainError::InvalidArgument(format!(
            "invalid document path '{}'",
            echo(path)
        ))
        .into());
    }
    Ok(path.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_declared_write_tool_is_one_this_module_dispatches() {
        // Arrange
        let Value::Array(tools) = tool_definitions() else {
            panic!("the definitions are an array");
        };

        // Act / Assert
        for tool in &tools {
            let name = tool["name"].as_str().expect("a name");
            assert!(
                is_write_tool(name) || name == "list_bundles",
                "{name} is declared but not dispatched"
            );
        }
        assert!(
            !is_write_tool("list_bundles"),
            "listing only reads, so it must not need the writer connection"
        );
        assert_eq!(tools.len(), 6);
    }

    #[test]
    fn a_filesystem_bundle_is_not_written_through_this_api() {
        // Arrange
        let content = Bundle {
            id: 1,
            name: "team-docs".to_owned(),
            source_type: "content".to_owned(),
            file_count: 3,
            retired: false,
        };
        let directory = Bundle {
            id: 2,
            name: "handbook".to_owned(),
            source_type: "filesystem".to_owned(),
            file_count: 3,
            retired: false,
        };

        // Act / Assert
        assert!(content.content().is_ok());
        let refused = directory.content().expect_err("refused");
        assert!(refused.to_string().contains("refresh_bundle"), "{refused}");
    }

    #[test]
    fn a_bundle_too_large_to_hold_is_refused_before_it_is_read() {
        // Arrange
        let small = Bundle {
            id: 1,
            name: "team-docs".to_owned(),
            source_type: "content".to_owned(),
            file_count: MAX_SNAPSHOT_FILES,
            retired: false,
        };
        let huge = Bundle {
            file_count: MAX_SNAPSHOT_FILES + 1,
            ..Bundle {
                id: 2,
                name: "everything".to_owned(),
                source_type: "content".to_owned(),
                file_count: 0,
                retired: false,
            }
        };

        // Act / Assert
        assert!(ensure_small_enough(&small).is_ok());
        let refused = ensure_small_enough(&huge).expect_err("refused");
        assert!(refused.to_string().contains("rewrites the whole bundle"));
    }

    #[test]
    fn an_error_repeats_only_a_bounded_piece_of_what_the_caller_sent() {
        // Arrange
        let long = "a".repeat(5_000);

        // Act
        let echoed = echo(&long);

        // Assert
        assert_eq!(
            echoed.chars().count(),
            ECHO_MAX + 1,
            "bounded, with an ellipsis"
        );
        assert!(echoed.ends_with('…'));
        assert_eq!(echo("short"), "short");
    }

    #[test]
    fn a_path_argument_is_required_and_trimmed() {
        // Arrange
        let given = json!({"path": "  runbooks/failover.md "});
        let blank = json!({"path": "   "});

        // Act / Assert
        assert_eq!(
            require_path(&given).expect("a path"),
            "runbooks/failover.md"
        );
        assert!(require_path(&blank).is_err());
        assert!(require_path(&json!({})).is_err());
    }
}
