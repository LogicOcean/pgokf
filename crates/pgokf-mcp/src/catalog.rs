// SPDX-License-Identifier: AGPL-3.0-only
//! Catalog access and MCP tool definitions.
//!
//! Each MCP tool is backed by a single query against the shipped `pgokf` public
//! surface. Every query aggregates its result rows into one `jsonb` array with
//! `jsonb_agg(to_jsonb(...))`, so the server hands MCP a faithful JSON view of
//! exactly what the SQL functions return, with no per-column marshalling.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use pgokf_pgconn::{Borrowed, Pool, PoolSettings, Session};
use pgokf_workspace::{
    BuildOptions, Component, ConceptRef, CustomHarness, Direction, Profile, Selection, Shape,
    StalePolicy, TOKEN_ENV, Target, TokenRef,
};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio_postgres::IsolationLevel;
use tokio_postgres::types::ToSql;

use crate::service::DomainError;
use crate::write::{self, WriterConn};

/// Default `limit` for `concept_search` when the caller omits it.
const DEFAULT_SEARCH_LIMIT: i32 = 20;
/// Default `limit` for `find_similar` when the caller omits it.
const DEFAULT_SIMILAR_LIMIT: i32 = 10;
/// Default `max_hops` for `concept_neighbors` when the caller omits it.
const DEFAULT_MAX_HOPS: i32 = 2;
/// How long a write waits for another writer of the same bundle before it
/// gives up.
const WRITER_LOCK_WAIT: Duration = Duration::from_secs(15);
/// The bound on a writer's statements on a transport that sets none of its
/// own; the HTTP transport's own bound replaces it.
const WRITER_STATEMENT: Duration = Duration::from_secs(50);
/// The most reader connections open at once. Each request borrows one for
/// its work and gives it back before it borrows another, so this many run
/// side by side and the rest wait their turn, for at most [`POOL_WAIT`].
const READER_CONNECTIONS: usize = 8;
/// Max concurrent repeatable-read plugin builds so heavy builds never starve
/// lightweight search/get queries on the reader pool.
const MAX_CONCURRENT_BUILDS: usize = 4;
/// The health check's own connection, so it reports whether the catalog can
/// be reached, not whether every reader happens to be busy.
const HEALTH_CONNECTIONS: usize = 1;
/// How long a request waits for a free connection before it is refused: the
/// minute the HTTP transport gives a whole request, so a pool that stays
/// exhausted (or a request that waits on itself) fails instead of hanging,
/// on stdio as well.
pub(crate) const POOL_WAIT: Duration = Duration::from_mins(1);

/// Largest plugin whose file contents are returned inline (bytes); above
/// it the caller is told to narrow the selection.
const INLINE_PLUGIN_BYTES: usize = 1_048_576;

/// The catalog's connections, optionally scoped to one tenant.
///
/// Every connection comes from a pool that replaces one the server has
/// closed - an idle-timeout proxy, a restart, a failover - with a new one on
/// the next request, so a dropped link costs a reconnect, not the process.
pub struct Catalog {
    /// The reader connections. Each request borrows one, so a transaction -
    /// the repeatable-read snapshot a listing or a plugin build reads from -
    /// lives on a connection of its own.
    readers: Pool,
    /// The health check's connection, set up like a reader.
    health: Pool,
    cursor: crate::cursor::CursorCodec,
    /// Caps concurrent plugin builds so they cannot exhaust the reader pool.
    build_permits: Semaphore,
    /// The `pgokf_writer` connections, when the operator gave a writer URL:
    /// what the `writer` and `admin` roles need, and what this server does
    /// without entirely when it is not set.
    writer: Option<WriterConn>,
    /// The database name, shown in plugin indexes as the catalog name.
    database_name: String,
    /// The session's tenant, carried into generated MCP configurations.
    tenant: Option<String>,
    /// The transport's bound on each statement, carried to the writer.
    statement_timeout: Option<Duration>,
}

impl Catalog {
    /// Connect to PostgreSQL. Every connection is scoped to `tenant`, when
    /// set, so tenant row-level security is enforced, and bounded by
    /// `statement_timeout`, when set: cancelling a request does not cancel
    /// its query, and the server-side bound does.
    ///
    /// `force_tls` (the `--tls` flag) requires an encrypted link; TLS is also
    /// negotiated for an `sslmode=require` connection URL. One connection is
    /// opened now, so a catalog that cannot be reached is a startup error.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection or its setup fails.
    pub async fn connect(
        database_url: &str,
        tenant: Option<&str>,
        force_tls: bool,
        statement_timeout: Option<Duration>,
        cursor_key: Option<&str>,
    ) -> Result<Self> {
        let cursor = cursor_codec(cursor_key)?;
        let readers = Pool::new(PoolSettings {
            database_url,
            force_tls,
            max_size: READER_CONNECTIONS,
            wait_timeout: Some(POOL_WAIT),
            session: reader_session(tenant, statement_timeout),
        })?;
        let health = Pool::new(PoolSettings {
            database_url,
            force_tls,
            max_size: HEALTH_CONNECTIONS,
            wait_timeout: Some(POOL_WAIT),
            session: reader_session(tenant, statement_timeout),
        })?;
        let reader = readers
            .checkout()
            .await
            .context("connecting to PostgreSQL")?;
        let database_name: String = reader
            .client()
            .query_one("SELECT current_database()", &[])
            .await
            .context("reading the database name")?
            .try_get(0)?;
        reader.finish();

        Ok(Self {
            cursor,
            build_permits: Semaphore::new(MAX_CONCURRENT_BUILDS),
            readers,
            health,
            writer: None,
            database_name,
            tenant: tenant.map(str::to_owned),
            statement_timeout,
        })
    }

    /// Add the writer connections the `writer` and `admin` roles need, on
    /// `writer_url` - a `pgokf_writer`-capable role - scoped to the same
    /// tenant as the reader.
    ///
    /// A write waits a bounded time for another writer of the same bundle,
    /// on every transport, stdio included: that lock is shared with
    /// processes this one knows nothing about, and a write that waits for
    /// ever on one of them is worse than one that fails.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection or its setup fails, or the role
    /// is not a writer.
    pub async fn with_writer(mut self, writer_url: &str, force_tls: bool) -> Result<Self> {
        let writers = self.writer_pool(writer_url, force_tls)?;
        let writer = writers
            .checkout()
            .await
            .context("connecting to PostgreSQL as the writer")?;
        let permitted: bool = writer
            .client()
            .query_one(
                "SELECT pg_has_role(current_user, 'pgokf_writer', 'USAGE')",
                &[],
            )
            .await
            .context("checking writer capability")?
            .try_get(0)?;
        writer.finish();
        if !permitted {
            bail!("writer connection does not hold the required pgokf_writer privilege");
        }
        self.writer = Some(WriterConn::new(writers));
        Ok(self)
    }

    /// The writer's pool on `writer_url`, set up for this catalog's tenant
    /// and transport. No connection is opened until the first checkout.
    fn writer_pool(&self, writer_url: &str, force_tls: bool) -> Result<Pool> {
        Pool::new(PoolSettings {
            database_url: writer_url,
            force_tls,
            max_size: write::WRITER_CONNECTIONS,
            wait_timeout: Some(POOL_WAIT),
            session: writer_session(self.tenant.as_deref(), self.statement_timeout),
        })
    }

    /// The writer connections, or why there are none to use.
    fn writer(&self) -> Result<&WriterConn> {
        self.writer.as_ref().context(
            "this MCP server has no writer connection, so it cannot change the catalog: start \
             it with --writer-url (OKF_PG_WRITER_URL) naming a pgokf_writer-capable role",
        )
    }

    /// Borrow a reader connection for one piece of work.
    async fn reader(&self) -> Result<Borrowed> {
        self.readers.checkout().await
    }

    /// Whether the catalog answers now, on the health check's own connection:
    /// readers all busy with work do not make a reachable catalog look down,
    /// and a connection the server closed is replaced on the next check, so
    /// this reports whether the catalog can be reached, not whether one old
    /// connection survived.
    ///
    /// # Errors
    ///
    /// No connection could be borrowed or opened, or it did not answer.
    pub async fn ping(&self) -> Result<()> {
        let connection = self
            .health
            .checkout()
            .await
            .context("the catalog did not answer")?;
        connection
            .client()
            .query_one("SELECT 1", &[])
            .await
            .context("the catalog did not answer")?;
        connection.finish();
        Ok(())
    }

    /// Registry projection used by inventory tests.
    #[cfg(test)]
    pub fn tool_definitions() -> Value {
        Value::Array(
            crate::registry::all()
                .iter()
                .map(|spec| spec.definition(false))
                .collect(),
        )
    }

    pub(crate) async fn read_method(
        &self,
        principal: &crate::service::PrincipalContext,
        method: &str,
        params: &Value,
    ) -> Result<Value, crate::service::DomainError> {
        use crate::service::DomainError;
        self.policy().authorize_read(principal)?;
        let reader = self.reader().await.map_err(|_| DomainError::internal())?;
        reader
            .transaction(Some(IsolationLevel::RepeatableRead), async |tx| {
                if !matches!(method, "resources/list" | "skills/list") {
                    return crate::resources::call(tx, method, params).await;
                }
                let generation = crate::resources::generation(tx).await?;
                let role = principal.role.to_string();
                let filter = filter_digest(params);
                let principal_tag = self.cursor.opaque_principal(&principal.principal_id);
                let binding = crate::cursor::CursorBinding {
                    method,
                    tenant: self.tenant.as_deref().unwrap_or(""),
                    principal: &principal_tag,
                    role: &role,
                    filter: &filter,
                    generation: &generation,
                };
                let now = epoch_seconds()?;
                let after = match params.get("cursor") {
                    None => Value::Null,
                    Some(Value::String(token)) => self
                        .cursor
                        .validate(token, &binding, now)
                        .map_err(cursor_error)?,
                    Some(_) => return Err(DomainError::InvalidCursor("invalid_cursor".into())),
                };
                let page = crate::resources::list(tx, method, &after).await?;
                let mut result = page.result;
                if let Some(next) = page.next {
                    result["nextCursor"] = json!(
                        self.cursor
                            .issue(&binding, next, now)
                            .map_err(cursor_error)?
                    );
                }
                Ok(result)
            })
            .await
    }

    pub(crate) async fn search_page(
        &self,
        principal: &crate::service::PrincipalContext,
        args: &Value,
    ) -> Result<(Value, Option<String>), crate::service::DomainError> {
        use crate::service::DomainError;
        let reader = self.reader().await.map_err(|_| DomainError::internal())?;
        reader
            .transaction(Some(IsolationLevel::RepeatableRead), async |tx| {
                let generation = crate::resources::generation(tx).await?;
                let role = principal.role.to_string();
                let filter = filter_digest(args);
                let principal_tag = self.cursor.opaque_principal(&principal.principal_id);
                let binding = crate::cursor::CursorBinding {
                    method: "concept_search",
                    tenant: self.tenant.as_deref().unwrap_or(""),
                    principal: &principal_tag,
                    role: &role,
                    filter: &filter,
                    generation: &generation,
                };
                let now = epoch_seconds()?;
                let after = args
                    .get("cursor")
                    .map(|token| {
                        token
                            .as_str()
                            .ok_or_else(|| DomainError::InvalidCursor("invalid_cursor".into()))
                            .and_then(|token| {
                                self.cursor
                                    .validate(token, &binding, now)
                                    .map_err(cursor_error)
                            })
                    })
                    .transpose()?;
                let limit =
                    i32::try_from(args.get("limit").and_then(Value::as_i64).unwrap_or(20))
                        .map_err(|_| DomainError::InvalidArgument("invalid limit".into()))?;
                let after = after.map(|key| search_position(&key)).transpose()?;
                let rows = search_rows(tx, args, limit, after.as_ref()).await?;
                let next = if rows
                    .as_array()
                    .is_some_and(|rows| i32::try_from(rows.len()).ok() == Some(limit))
                {
                    let last = rows
                        .as_array()
                        .and_then(|rows| rows.last())
                        .ok_or_else(DomainError::internal)?;
                    let key = json!({"rank":last["rank"],"bundle_id":last["bundle_id"],"concept_id":last["concept_id"]});
                    let more = search_rows(tx, args, 1, Some(&key)).await?;
                    if more.as_array().is_some_and(|rows| !rows.is_empty()) {
                        Some(
                            self.cursor
                                .issue(
                                    &binding,
                                    json!([key["rank"], key["bundle_id"], key["concept_id"]]),
                                    now,
                                )
                                .map_err(cursor_error)?,
                        )
                    } else {
                        None
                    }
                } else {
                    None
                };
                Ok((rows, next))
            })
            .await
    }

    /// A separate, explicitly generation-stamped observation of the returned
    /// identities. Never infer freshness from a Tool's bytes or cache TTL.
    pub(crate) async fn tool_evidence(
        &self,
        value: &Value,
        args: &Value,
    ) -> Result<Value, crate::service::DomainError> {
        let rows = value
            .as_array()
            .map_or_else(|| vec![value], |rows| rows.iter().collect());
        let identities: Vec<Value> = rows
            .into_iter()
            .map(|row| {
                json!({
                    "bundle_id": row.get("bundle_id").or_else(|| args.get("bundle_id")),
                    "concept_id": row.get("concept_id").or_else(|| row.get("neighbor_id"))
                })
            })
            .collect();
        let reader = self
            .reader()
            .await
            .map_err(|_| crate::service::DomainError::internal())?;
        let evidence = crate::resources::tool_evidence(reader.client(), &json!(identities)).await;
        reader.finish();
        evidence
    }

    pub(crate) fn policy(&self) -> crate::policy::PolicyService {
        crate::policy::PolicyService::new(true, self.writer.is_some())
    }

    pub(crate) async fn call_handler(
        &self,
        handler: crate::registry::Handler,
        arguments: &Value,
        actor: &str,
    ) -> Result<Value> {
        use crate::registry::Handler;
        match handler {
            Handler::ListBundles => {
                let reader = self.reader().await?;
                let listed = write::list_bundles(reader.client(), arguments).await;
                reader.finish();
                listed
            }
            Handler::ConceptSearch => self.concept_search(arguments).await,
            Handler::FindSimilar => self.find_similar(arguments).await,
            Handler::ConceptNeighbors => self.concept_neighbors(arguments).await,
            Handler::TraverseConcepts => self.traverse_concepts(arguments).await,
            Handler::GetConcept => self.get_concept(arguments).await,
            Handler::GetSkill => self.get_skill(arguments).await,
            Handler::ListPluginTargets => Ok(Self::list_plugin_targets()),
            Handler::BuildWorkspacePlugin => self.build_workspace_plugin(arguments).await,
            Handler::CheckWorkspacePluginFreshness => {
                self.check_workspace_plugin_freshness(arguments).await
            }
            Handler::PutDocument => {
                write::call(self.writer()?, "put_document", arguments, actor).await
            }
            Handler::DeleteDocument => {
                write::call(self.writer()?, "delete_document", arguments, actor).await
            }
            Handler::CreateContentBundle => {
                write::call(self.writer()?, "create_content_bundle", arguments, actor).await
            }
            Handler::RefreshBundle => {
                write::call(self.writer()?, "refresh_bundle", arguments, actor).await
            }
            Handler::SetBundleState => {
                write::call(self.writer()?, "set_bundle_state", arguments, actor).await
            }
        }
    }

    async fn traverse_concepts(&self, args: &Value) -> Result<Value> {
        let bundle = opt_i64(args, "bundle_id")?.ok_or_else(|| anyhow!("bundle_id is required"))?;
        let concept = require_str(args, "concept_id")?;
        let hops = opt_i32(args, "max_hops")?.unwrap_or(2);
        let limit = opt_i32(args, "limit")?.unwrap_or(500);
        if opt_str(args, "graph") == Some("links") {
            let rows = self.fetch_json(
                "SELECT coalesce(jsonb_agg(to_jsonb(t)), '[]'::jsonb) FROM (
                 SELECT n.*, b.catalog_generation, COALESCE(fc.state, fp.state, fb.state, 'unknown') AS freshness_state,
                 COALESCE(fc.reasons, fp.reasons, fb.reasons, ARRAY[]::text[]) AS freshness_reasons
                 FROM pgokf.concept_neighbors($1, $2, $3) n
                 JOIN pgokf.concepts c ON c.bundle_id = $3 AND c.id = n.neighbor_id
                 JOIN pgokf.bundles b ON b.id=c.bundle_id AND b.enabled AND b.retired_at IS NULL
                 LEFT JOIN pgokf.effective_freshness fc ON fc.bundle_id=$3 AND fc.scope_kind='concept' AND fc.scope_key=n.neighbor_id
                 LEFT JOIN pgokf.effective_freshness fp ON fp.bundle_id=$3 AND fp.scope_kind='path' AND fp.scope_key=c.path
                 LEFT JOIN pgokf.effective_freshness fb ON fb.bundle_id=$3 AND fb.scope_kind='bundle'
                 ORDER BY n.hops, n.neighbor_id LIMIT $4::integer) t",
                &[&concept, &hops, &bundle, &limit],
            ).await?;
            return crate::service::map_link_rows(&rows, bundle).map_err(Into::into);
        }
        let direction = opt_str(args, "direction").unwrap_or("outbound");
        let types = opt_string_vec(args, "relation_types")?;
        let rows = self
            .fetch_json(
                "SELECT coalesce(jsonb_agg(to_jsonb(t)), '[]'::jsonb)
             FROM pgokf.concept_relationship_neighbors($1,$2,$3,$4,$5,$6) t",
                &[&bundle, &concept, &hops, &direction, &types, &limit],
            )
            .await?;
        let mut nodes = crate::service::map_relationship_rows(&rows)?;
        if let Some(nodes) = nodes.as_array_mut() {
            for node in nodes {
                node["direction"] = json!(direction);
            }
        }
        Ok(nodes)
    }

    async fn concept_search(&self, args: &Value) -> Result<Value> {
        let query = require_str(args, "query")?;
        let bundle_id = opt_i64(args, "bundle_id")?;
        let limit = opt_i32(args, "limit")?.unwrap_or(DEFAULT_SEARCH_LIMIT);
        let concept_type = opt_str(args, "type");
        let tags = opt_string_vec(args, "tags")?;
        let status = opt_str(args, "status");
        let trust_tier = opt_str(args, "trust_tier");

        self.fetch_json(
            "SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t.rank DESC, t.bundle_id, t.concept_id), '[]'::jsonb)
             FROM pgokf.concept_search($1, $2, $3, $4, $5, $6, $7) t",
            &[
                &query,
                &bundle_id,
                &limit,
                &concept_type,
                &tags,
                &status,
                &trust_tier,
            ],
        )
        .await
    }

    async fn find_similar(&self, args: &Value) -> Result<Value> {
        let concept_id = require_str(args, "concept_id")?;
        let bundle_id = opt_i64(args, "bundle_id")?;
        let limit = opt_i32(args, "limit")?.unwrap_or(DEFAULT_SIMILAR_LIMIT);

        self.fetch_json(
            "SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t.rank DESC, t.bundle_id, t.concept_id), '[]'::jsonb)
             FROM pgokf.find_similar($1, $2, $3) t",
            &[&concept_id, &bundle_id, &limit],
        )
        .await
    }

    async fn concept_neighbors(&self, args: &Value) -> Result<Value> {
        let concept_id = require_str(args, "concept_id")?;
        let max_hops = opt_i32(args, "max_hops")?.unwrap_or(DEFAULT_MAX_HOPS);
        let bundle_id = opt_i64(args, "bundle_id")?;

        self.fetch_json(
            "SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t.hops, t.neighbor_id), '[]'::jsonb)
             FROM pgokf.concept_neighbors($1, $2, $3) t",
            &[&concept_id, &max_hops, &bundle_id],
        )
        .await
    }

    async fn get_concept(&self, args: &Value) -> Result<Value> {
        let concept_id = require_str(args, "concept_id")?;
        let bundle_id = opt_i64(args, "bundle_id")?;

        self.fetch_json(
            "SELECT coalesce(jsonb_agg(to_jsonb(c) ORDER BY c.bundle_id), '[]'::jsonb)
             FROM (
                 SELECT c.bundle_id, c.id AS concept_id, c.path, c.type, c.title, c.description,
                        c.tags, c.resource, c.body_text, c.modified_at
                 FROM pgokf.concepts c JOIN pgokf.bundles b ON b.id=c.bundle_id
                 WHERE c.id = $1 AND ($2::bigint IS NULL OR c.bundle_id = $2)
                   AND b.enabled AND b.retired_at IS NULL
                   AND ((nullif(current_setting('pgokf.tenant',true),'') IS NULL AND NOT pgokf.tenant_required())
                        OR b.tenant_id=current_setting('pgokf.tenant',true))
             ) c",
            &[&concept_id, &bundle_id],
        )
        .await
    }

    /// `pgokf.get_skill`: the package's metadata, resource listing, and the
    /// exact `SKILL.md` as text (it is UTF-8 by construction). An audited
    /// read, like every exact-byte retrieval.
    async fn get_skill(&self, args: &Value) -> Result<Value> {
        let bundle_id = opt_i64(args, "bundle_id")?
            .ok_or_else(|| anyhow!("missing required integer argument 'bundle_id'"))?;
        let concept_id = require_str(args, "concept_id")?;
        let reader = self.reader().await?;
        let visibility = reader.client().query_one(
            "SELECT EXISTS(SELECT 1 FROM pgokf.bundles b WHERE b.id=$1 AND b.enabled AND b.retired_at IS NULL
             AND ((nullif(current_setting('pgokf.tenant',true),'') IS NULL AND NOT pgokf.tenant_required())
                  OR b.tenant_id=current_setting('pgokf.tenant',true)))", &[&bundle_id],
        ).await;
        reader.finish();
        let visible: bool = visibility?.try_get(0)?;
        if !visible {
            return Err(crate::service::DomainError::NotFound("object not found".into()).into());
        }
        self.fetch_json(
            "SELECT (to_jsonb(s) - 'skill_md')
                    || jsonb_build_object('skill_md', convert_from(s.skill_md, 'UTF8'))
             FROM pgokf.get_skill($1, $2) AS s",
            &[&bundle_id, &concept_id],
        )
        .await
    }

    /// `check_workspace_plugin_freshness`: the lockfile is compared with the
    /// live catalog in one read; the answer is the plugin's status with
    /// per-bundle reasons.
    async fn check_workspace_plugin_freshness(&self, args: &Value) -> Result<Value> {
        let lock = require_str(args, "lock")?;
        let reader = self.reader().await?;
        let checked = pgokf_workspace::check_plugin_freshness(reader.client(), lock).await;
        reader.finish();
        let check = checked?;
        serde_json::to_value(check).context("rendering the freshness check")
    }

    fn list_plugin_targets() -> Value {
        Value::Array(
            Profile::all()
                .iter()
                .map(|p| {
                    json!({
                        "id": p.id,
                        "label": p.label,
                        "kind": p.shape.id(),
                        "kind_label": p.shape.label(),
                        "shape": format!("{:?}", p.shape),
                        "root": p.root,
                        "documented_at": p.source,
                        "verified": p.verified,
                        "notes": p.notes,
                        // What `mcp_url` would do for this target: where the
                        // entry lands, and how the token reaches it. Absent
                        // when the target has no MCP configuration at all.
                        "mcp": p.mcp.map(|spec| {
                            let (remote_path, auto_loaded) = spec.location(true);
                            json!({
                                "path": spec.path,
                                "auto_loaded": spec.auto_loaded,
                                "remote": spec.remote.map(|remote| json!({
                                    "path": remote_path,
                                    "auto_loaded": auto_loaded,
                                    "merge_into": spec.merge_target(true),
                                    "url_key": remote.url_key,
                                    "type": remote.type_word,
                                    "token": remote.token_ref.id(),
                                    "token_env": (remote.token_ref != TokenRef::Forbidden)
                                        .then_some(TOKEN_ENV),
                                    "documented_at": remote.source,
                                })),
                            })
                        }),
                    })
                })
                .collect(),
        )
    }

    /// The selection the tool arguments describe.
    fn selection_from_args(args: &Value) -> Result<Selection> {
        let picks = ConceptRef::parse_list(
            &opt_string_vec(args, "picks")?
                .unwrap_or_default()
                .join("\n"),
        )?;
        let seeds = ConceptRef::parse_list(
            &opt_string_vec(args, "seeds")?
                .unwrap_or_default()
                .join("\n"),
        )?;
        let stale_policy = match opt_str(args, "stale_policy") {
            None => StalePolicy::Warn,
            Some(id) => StalePolicy::parse(id)
                .ok_or_else(|| anyhow!("argument 'stale_policy' must be 'warn' or 'exclude'"))?,
        };
        let direction = match opt_str(args, "direction") {
            None => Direction::Outbound,
            Some(id) => Direction::parse(id).ok_or_else(|| {
                anyhow!("argument 'direction' must be 'outbound', 'inbound', or 'both'")
            })?,
        };
        let hops = match opt_i64(args, "hops")? {
            None => None,
            Some(n)
                if usize::try_from(n)
                    .is_ok_and(|n| (1..=pgokf_workspace::MAX_HOPS).contains(&n)) =>
            {
                usize::try_from(n).ok()
            }
            Some(_) => bail!(
                "argument 'hops' must be between 1 and {}",
                pgokf_workspace::MAX_HOPS
            ),
        };
        Ok(Selection {
            picks,
            stale_policy,
            seeds,
            relation_types: opt_string_vec(args, "relation_types")?.unwrap_or_default(),
            direction,
            hops,
            require_closure: args
                .get("require_closure")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            all: args.get("all").and_then(Value::as_bool).unwrap_or(false),
            bundle_ids: opt_i64_vec(args, "bundle_ids")?.unwrap_or_default(),
            concept_ids: opt_string_vec(args, "concept_ids")?.unwrap_or_default(),
            tags: opt_string_vec(args, "tags")?.unwrap_or_default(),
            types: opt_string_vec(args, "types")?.unwrap_or_default(),
            query: opt_str(args, "query").map(str::to_owned),
            verified_only: args
                .get("verified_only")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            limit: match opt_i64(args, "limit")? {
                None => None,
                Some(n)
                    if usize::try_from(n)
                        .is_ok_and(|n| (1..=pgokf_workspace::MAX_CONCEPTS).contains(&n)) =>
                {
                    usize::try_from(n).ok()
                }
                Some(_) => bail!(
                    "argument 'limit' must be between 1 and {}",
                    pgokf_workspace::MAX_CONCEPTS
                ),
            },
        })
    }

    /// The build options the tool arguments describe.
    fn options_from_args(&self, args: &Value, target: Target) -> Result<BuildOptions> {
        let components = match opt_string_vec(args, "components")? {
            None => Component::all().to_vec(),
            Some(ids) => ids
                .iter()
                .map(|id| {
                    Component::parse(id).ok_or_else(|| {
                        anyhow!("unknown component '{id}'; use mcp, guide, or tools")
                    })
                })
                .collect::<Result<Vec<_>>>()?,
        };
        Ok(BuildOptions {
            target,
            harness: harness_from_args(args, target)?,
            name: opt_str(args, "name").unwrap_or("okf-knowledge").to_owned(),
            title: opt_str(args, "title").map(str::to_owned),
            catalog_name: self.database_name.clone(),
            base_model: opt_str(args, "base_model").map(str::to_owned),
            components,
            mcp_command: opt_str(args, "mcp_command").map(str::to_owned),
            mcp_url: opt_str(args, "mcp_url").map(str::to_owned),
            tenant: self.tenant.clone(),
            web_url: opt_str(args, "web_url").map(str::to_owned),
        })
    }

    async fn build_workspace_plugin(&self, args: &Value) -> Result<Value> {
        let target_id = require_str(args, "target")?;
        let target = Target::parse(target_id).ok_or_else(|| {
            DomainError::InvalidArgument(format!(
                "unknown target '{target_id}'; list_plugin_targets names the supported ones"
            ))
        })?;
        let selection = Self::selection_from_args(args)?;
        let options = self.options_from_args(args, target)?;
        // The build holds one repeatable-read snapshot for its whole run, on
        // a reader connection of its own, bounded by `build_permits` so heavy
        // builds never starve concurrent searches or resource reads. Only a
        // build that completed hands the connection back; one that failed part
        // way closes it, so no later request inherits whatever state it was
        // left in.
        let plugin = {
            let _permit = self
                .build_permits
                .acquire()
                .await
                .context("acquiring build permit")?;
            let mut build = self.reader().await?;
            let outcome =
                pgokf_workspace::build_in_transaction(build.client_mut(), &options, &selection)
                    .await;
            match outcome {
                Ok(plugin) => {
                    build.finish();
                    plugin
                }
                Err(error) => {
                    // A stale-policy or closure refusal is a normal answer,
                    // returned with the enumerations, not an error string.
                    if let Some(refusal) = error
                        .chain()
                        .find_map(|cause| cause.downcast_ref::<pgokf_workspace::BuildRefusal>())
                    {
                        return Ok(refusal.to_json());
                    }
                    return Err(error);
                }
            }
        };

        let mut result = json!({
            "target": plugin.target,
            "name": plugin.name,
            "root": plugin.root,
            "concept_count": plugin.concept_count,
            "size_bytes": plugin.size(),
            "concepts": plugin.concepts.iter().map(|c| json!({
                "bundle_id": c.bundle_id,
                "concept_id": c.concept_id,
                "title": c.title,
                "type": c.concept_type,
                "trust_tier": c.trust_tier,
                "exact_source": c.exact,
                "freshness": c.freshness.state,
            })).collect::<Vec<_>>(),
            "files": plugin.files.iter().map(|f| json!({
                "path": f.path,
                "bytes": f.bytes.len(),
                "sha256": f.sha256,
                "executable": f.executable,
            })).collect::<Vec<_>>(),
        });
        if !plugin.warnings.is_empty() {
            result["warnings"] = serde_json::to_value(&plugin.warnings).unwrap_or_default();
        }
        if !plugin.excluded.is_empty() {
            result["excluded"] = serde_json::to_value(&plugin.excluded).unwrap_or_default();
        }
        match opt_str(args, "output_dir") {
            Some(dir) => {
                let overwrite = args
                    .get("overwrite")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let written = pgokf_workspace::write_to_dir(&plugin, Path::new(dir), overwrite)?;
                result["written"] = Value::Array(
                    written
                        .iter()
                        .map(|p| Value::String(p.display().to_string()))
                        .collect(),
                );
            }
            None if plugin.size() <= INLINE_PLUGIN_BYTES => {
                result["contents"] = Value::Object(
                    plugin
                        .files
                        .iter()
                        .map(|f| (f.path.clone(), inline_content(&f.bytes)))
                        .collect(),
                );
            }
            None => {
                result["note"] = Value::String(format!(
                    "the tree is {} bytes; narrow the selection (fewer concepts, or fewer \
                     components), or on a local transport pass output_dir to write it instead \
                     of returning it inline",
                    plugin.size()
                ));
            }
        }
        Ok(result)
    }

    /// Run a query whose single row / single column is a `jsonb` aggregate, and
    /// return it as a `serde_json::Value`.
    async fn fetch_json(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Value> {
        let reader = self.reader().await?;
        let row = reader
            .client()
            .query_one(sql, params)
            .await
            .context("catalog query failed");
        reader.finish();
        Ok(row?.get(0))
    }
}

/// The setup every reader (and health check) connection gets: the catalog's
/// tenant, when it is scoped to one, so row-level security applies, and the
/// transport's statement bound, when it sets one.
fn reader_session(tenant: Option<&str>, statement_timeout: Option<Duration>) -> Session {
    let mut session = Session::default();
    if let Some(tenant) = tenant {
        session = session.tenant(tenant);
    }
    if let Some(timeout) = statement_timeout {
        session = session.statement_timeout(timeout);
    }
    session
}

/// The setup every writer connection gets: the reader's tenant, a bounded
/// wait for another writer's lock, and the transport's statement bound or,
/// on a transport without one, [`WRITER_STATEMENT`].
fn writer_session(tenant: Option<&str>, statement_timeout: Option<Duration>) -> Session {
    let mut session = Session::default()
        .lock_timeout(WRITER_LOCK_WAIT)
        .statement_timeout(statement_timeout.unwrap_or(WRITER_STATEMENT));
    if let Some(tenant) = tenant {
        session = session.tenant(tenant);
    }
    session
}

/// Build the HMAC cursor codec from an explicit 32-byte base64 key or fresh OS
/// entropy.
fn cursor_codec(explicit_key: Option<&str>) -> Result<crate::cursor::CursorCodec> {
    use base64::Engine as _;
    let mut key = [0; 32];
    if let Some(value) = explicit_key {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(value.trim())
            .map_err(|_| anyhow!("cursor key must be 32 base64-encoded bytes"))?;
        key = bytes
            .try_into()
            .map_err(|_| anyhow!("cursor key must be 32 base64-encoded bytes"))?;
    } else if let Some(value) = std::env::var_os("OKF_MCP_CURSOR_KEY") {
        let value = value
            .to_str()
            .ok_or_else(|| anyhow!("invalid cursor key encoding"))?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(value.trim())
            .map_err(|_| anyhow!("cursor key must be 32 base64-encoded bytes"))?;
        key = bytes
            .try_into()
            .map_err(|_| anyhow!("cursor key must be 32 base64-encoded bytes"))?;
    } else {
        getrandom::fill(&mut key).map_err(|_| anyhow!("cursor key entropy unavailable"))?;
    }
    Ok(crate::cursor::CursorCodec::new(key))
}

fn epoch_seconds() -> Result<u64, crate::service::DomainError> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .map_err(|_| crate::service::DomainError::internal())
}

fn filter_digest(params: &Value) -> String {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;
    let mut normalized = params.clone();
    if let Some(object) = normalized.as_object_mut() {
        object.remove("cursor");
        object.remove("_meta");
    }
    Sha256::digest(normalized.to_string().as_bytes())
        .iter()
        .fold(String::with_capacity(64), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

fn cursor_error(error: crate::cursor::CursorError) -> crate::service::DomainError {
    match error {
        crate::cursor::CursorError::Invalid => {
            crate::service::DomainError::InvalidCursor("invalid_cursor".into())
        }
        crate::cursor::CursorError::Stale => {
            crate::service::DomainError::StaleCursor("stale_cursor".into())
        }
    }
}

fn search_position(key: &Value) -> Result<Value, crate::service::DomainError> {
    let invalid = || crate::service::DomainError::InvalidCursor("invalid_cursor".into());
    let key = key
        .as_array()
        .filter(|key| key.len() == 3)
        .ok_or_else(invalid)?;
    if !key[0].is_number() || key[1].as_i64().is_none_or(|id| id < 1) || !key[2].is_string() {
        return Err(invalid());
    }
    Ok(json!({"rank":key[0],"bundle_id":key[1],"concept_id":key[2]}))
}

async fn search_rows(
    client: &(impl tokio_postgres::GenericClient + Sync),
    args: &Value,
    limit: i32,
    after: Option<&Value>,
) -> Result<Value, crate::service::DomainError> {
    let query = args["query"].as_str().unwrap_or_default();
    let bundle = args.get("bundle_id").and_then(Value::as_i64);
    let concept_type = args.get("type").and_then(Value::as_str);
    let tags: Option<Vec<String>> = args.get("tags").and_then(Value::as_array).map(|values| {
        values
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    });
    let status = args.get("status").and_then(Value::as_str);
    let trust = args.get("trust_tier").and_then(Value::as_str);
    client.query_one("SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t.rank DESC,t.bundle_id,t.concept_id),'[]'::jsonb)
        FROM pgokf.concept_search($1,$2,$3,$4,$5,$6,$7,$8) t",
        &[&query,&bundle,&limit,&concept_type,&tags,&status,&trust,&after]).await
        .map_err(|error| crate::service::fail("concept_search", &error.into()))?
        .try_get(0).map_err(|_| crate::service::DomainError::internal())
}

fn harness_from_args(args: &Value, target: Target) -> Result<Option<CustomHarness>> {
    if target != Target::Custom {
        return Ok(None);
    }
    let harness = args
        .get("harness")
        .filter(|h| h.is_object())
        .ok_or_else(|| {
            DomainError::InvalidArgument(
                "target 'custom' needs a 'harness' object: label, kind, and for a skills package \
             skills_dir"
                    .into(),
            )
        })?;
    let label = require_str(harness, "label")?;
    let kind = match opt_str(harness, "kind") {
        None => Shape::Skills,
        Some(id) => Shape::parse(id).ok_or_else(|| {
            DomainError::InvalidArgument(format!(
                "unknown harness kind '{id}'; use agent-plugin, skills, instruction-file, \
                 prompt-bundle, or generic"
            ))
        })?,
    };
    CustomHarness::new(label, kind, opt_str(harness, "skills_dir"))
        .map(Some)
        .map_err(|error| DomainError::InvalidArgument(error.to_string()).into())
}

/// A file's content for the inline result: UTF-8 text as a string, anything
/// else as `{"encoding": "base64", "data": ...}` so a binary asset (a PNG in
/// a skill package) comes back byte-exact instead of with replacement
/// characters.
fn inline_content(bytes: &[u8]) -> Value {
    match std::str::from_utf8(bytes) {
        Ok(text) => Value::String(text.to_owned()),
        Err(_) => json!({ "encoding": "base64", "data": base64_encode(bytes) }),
    }
}

/// Standard base64 (RFC 4648 §4, with padding).
fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let word = chunk
            .iter()
            .enumerate()
            .fold(0u32, |acc, (i, b)| acc | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                let index = ((word >> (18 - 6 * i)) & 0x3f) as usize;
                out.push(char::from(ALPHABET[index]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Read a required string argument.
fn require_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    opt_str(args, key).ok_or_else(|| {
        DomainError::InvalidArgument(format!("missing required string argument '{key}'")).into()
    })
}

/// Read an optional string argument (absent or JSON null → `None`).
fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

/// Read an optional 64-bit integer argument.
fn opt_i64(args: &Value, key: &str) -> Result<Option<i64>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value.as_i64().map(Some).ok_or_else(|| {
            DomainError::InvalidArgument(format!("argument '{key}' must be an integer")).into()
        }),
    }
}

/// Read an optional 32-bit integer argument, range-checking the value.
fn opt_i32(args: &Value, key: &str) -> Result<Option<i32>> {
    match opt_i64(args, key)? {
        None => Ok(None),
        Some(value) => i32::try_from(value).map(Some).map_err(|_| {
            DomainError::InvalidArgument(format!(
                "argument '{key}' is out of range for a 32-bit integer"
            ))
            .into()
        }),
    }
}

/// Read an optional array-of-integers argument.
fn opt_i64_vec(args: &Value, key: &str) -> Result<Option<Vec<i64>>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_i64().ok_or_else(|| {
                    DomainError::InvalidArgument(format!(
                        "argument '{key}' must be an array of integers"
                    ))
                    .into()
                })
            })
            .collect::<Result<Vec<_>>>()
            .map(Some),
        Some(_) => Err(DomainError::InvalidArgument(format!(
            "argument '{key}' must be an array of integers"
        ))
        .into()),
    }
}

/// Read an optional array-of-strings argument.
fn opt_string_vec(args: &Value, key: &str) -> Result<Option<Vec<String>>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let text = item.as_str().ok_or_else(|| {
                    DomainError::InvalidArgument(format!(
                        "argument '{key}' must be an array of strings"
                    ))
                })?;
                out.push(text.to_owned());
            }
            Ok(Some(out))
        }
        Some(_) => Err(DomainError::InvalidArgument(format!(
            "argument '{key}' must be an array of strings"
        ))
        .into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_digest_preserves_sha256_hex_and_ignores_transport_fields() {
        let expected = "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a";
        assert_eq!(filter_digest(&json!({})), expected);
        assert_eq!(
            filter_digest(&json!({"cursor": "next", "_meta": {"progressToken": 1}})),
            expected
        );
    }

    #[test]
    fn inline_content_keeps_text_and_base64_encodes_binary() {
        // Arrange / Act
        let text = inline_content(b"echo ok\n");
        let binary = inline_content(b"\x89PNG\r\n\x1a\n");

        // Assert
        assert_eq!(text, Value::String("echo ok\n".to_owned()));
        assert_eq!(binary["encoding"], "base64");
        assert_eq!(binary["data"], "iVBORw0KGgo=");
    }

    #[test]
    fn base64_encode_matches_rfc_4648_vectors() {
        // Arrange / Act / Assert
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn require_str_reads_a_present_string() {
        // Arrange
        let args = json!({"query": "widgets"});

        // Act
        let value = require_str(&args, "query").expect("present");

        // Assert
        assert_eq!(value, "widgets");
    }

    #[test]
    fn require_str_errors_when_absent() {
        // Arrange
        let args = json!({});

        // Act & Assert
        assert!(require_str(&args, "query").is_err());
    }

    #[test]
    fn opt_i32_rejects_an_out_of_range_value() {
        // Arrange: one past i32::MAX.
        let args = json!({"limit": i64::from(i32::MAX) + 1});

        // Act & Assert
        assert!(opt_i32(&args, "limit").is_err());
    }

    #[test]
    fn opt_string_vec_reads_a_string_array() {
        // Arrange
        let args = json!({"tags": ["a", "b"]});

        // Act
        let tags = opt_string_vec(&args, "tags")
            .expect("valid")
            .expect("present");

        // Assert
        assert_eq!(tags, vec!["a".to_owned(), "b".to_owned()]);
    }

    #[test]
    fn opt_string_vec_rejects_a_non_string_element() {
        // Arrange
        let args = json!({"tags": ["a", 3]});

        // Act & Assert
        assert!(opt_string_vec(&args, "tags").is_err());
    }

    #[test]
    fn opt_i64_vec_reads_integers_and_rejects_strings() {
        // Arrange
        let ok = json!({"bundle_ids": [1, 2]});
        let bad = json!({"bundle_ids": ["1"]});

        // Act & Assert
        assert_eq!(
            opt_i64_vec(&ok, "bundle_ids").expect("valid"),
            Some(vec![1, 2])
        );
        assert!(opt_i64_vec(&bad, "bundle_ids").is_err());
    }

    #[test]
    fn list_plugin_targets_names_every_documented_profile() {
        // Arrange & Act
        let targets = Catalog::list_plugin_targets();

        // Assert
        let ids: Vec<&str> = targets
            .as_array()
            .expect("array")
            .iter()
            .filter_map(|t| t["id"].as_str())
            .collect();
        assert!(
            ids.contains(&"claude-code") && ids.contains(&"agents-md") && ids.contains(&"ollama")
        );
        assert!(
            targets[0]["documented_at"]
                .as_str()
                .is_some_and(|s| s.starts_with("https://"))
        );
    }

    #[test]
    fn a_custom_target_needs_a_valid_harness_and_registry_targets_ignore_one() {
        // Arrange
        let described = json!({
            "target": "custom",
            "harness": { "label": "Acme Agent", "kind": "skills", "skills_dir": ".acme/skills" }
        });
        let defaulted = json!({ "target": "custom", "harness": { "label": "Acme" } });
        let bad_kind =
            json!({ "target": "custom", "harness": { "label": "Acme", "kind": "plugin" } });
        let registry = json!({ "target": "codex", "harness": { "label": "ignored" } });

        // Act
        let harness = harness_from_args(&described, Target::Custom)
            .expect("valid")
            .expect("described");
        let missing_dir = harness_from_args(&defaulted, Target::Custom);
        let unknown_kind = harness_from_args(&bad_kind, Target::Custom);
        let none = harness_from_args(&registry, Target::Codex).expect("ok");
        let absent = harness_from_args(&json!({ "target": "custom" }), Target::Custom);

        // Assert
        assert_eq!(harness.label, "Acme Agent");
        assert_eq!(harness.skills_dir.as_deref(), Some(".acme/skills"));
        assert!(
            missing_dir
                .expect_err("skills needs a directory")
                .to_string()
                .contains("reads Agent Skills")
        );
        assert!(
            unknown_kind
                .expect_err("bad kind")
                .to_string()
                .contains("unknown harness kind")
        );
        assert!(none.is_none());
        assert!(
            absent
                .expect_err("no harness")
                .to_string()
                .contains("'harness' object")
        );
    }

    #[test]
    fn selections_carry_the_everything_scope() {
        // Arrange / Act
        let all = Catalog::selection_from_args(&json!({ "all": true, "types": ["Runbook"] }))
            .expect("valid");
        let plain = Catalog::selection_from_args(&json!({ "types": ["Runbook"] })).expect("valid");

        // Assert
        assert!(all.all && all.has_filters());
        assert!(!plain.all);
    }

    #[test]
    fn tool_definitions_lists_the_catalog_plugin_and_writing_tools() {
        // Arrange & Act
        let tools = Catalog::tool_definitions();

        // Assert
        let names: Vec<&str> = tools
            .as_array()
            .expect("array")
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                "concept_search",
                "find_similar",
                "concept_neighbors",
                "get_concept",
                "get_skill",
                "list_plugin_targets",
                "build_workspace_plugin",
                "check_workspace_plugin_freshness",
                "list_bundles",
                "put_document",
                "delete_document",
                "create_content_bundle",
                "refresh_bundle",
                "set_bundle_state",
                "traverse_concepts",
            ],
        );
    }

    #[test]
    fn the_build_selection_parses_the_stale_policy_and_closure_arguments() {
        // Arrange / Act
        let full = Catalog::selection_from_args(&json!({
            "stale_policy": "exclude",
            "seeds": ["1:runbooks/a", "2:b"],
            "relation_types": ["docs:references"],
            "direction": "both",
            "hops": 3,
            "require_closure": true,
        }))
        .expect("valid");
        let plain = Catalog::selection_from_args(&json!({})).expect("defaults");

        // Assert
        assert_eq!(full.stale_policy, StalePolicy::Exclude);
        assert_eq!(
            full.seeds
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["1:runbooks/a", "2:b"]
        );
        assert_eq!(full.relation_types, ["docs:references"]);
        assert_eq!(full.direction, Direction::Both);
        assert_eq!(full.hops, Some(3));
        assert!(full.require_closure);
        assert_eq!(plain.stale_policy, StalePolicy::Warn);
        assert!(plain.seeds.is_empty() && !plain.require_closure);
        assert_eq!(plain.direction, Direction::Outbound);

        // Bad values are named.
        for args in [
            json!({"stale_policy": "drop"}),
            json!({"direction": "up"}),
            json!({"hops": 0}),
            json!({"hops": 99}),
            json!({"seeds": ["no-colon"]}),
        ] {
            assert!(
                Catalog::selection_from_args(&args).is_err(),
                "{args} should fail"
            );
        }
    }

    /// The scratch server the live tests run against: `PGOKF_MCP_TEST_DB`
    /// when set, else the local default. `None`, with a notice, when no
    /// server answers, as pgokf-web's scratch tests do.
    async fn scratch_url() -> Option<String> {
        let url = std::env::var("PGOKF_MCP_TEST_DB").unwrap_or_else(|_| {
            let user = std::env::var("USER").unwrap_or_else(|_| "postgres".to_owned());
            format!("host=localhost dbname=postgres user={user}")
        });
        match pgokf_pgconn::connect(&url, false).await {
            Ok(_) => Some(url),
            Err(error) => {
                eprintln!("skipping a catalog test: no scratch PostgreSQL answers ({error:#})");
                None
            }
        }
    }

    #[tokio::test]
    async fn the_catalog_answers_again_after_the_server_closes_its_connections() {
        let Some(url) = scratch_url().await else {
            return;
        };
        // Arrange: a catalog whose every connection the server then closes,
        // as an idle-timeout proxy, a restart or a failover does.
        let marked = format!("{url} application_name=pgokf-mcp-reconnect-test");
        let catalog = Catalog::connect(&marked, None, false, None, None)
            .await
            .expect("connect the catalog");
        catalog.ping().await.expect("the catalog answers at first");
        let (admin, _driver) = pgokf_pgconn::connect(&url, false)
            .await
            .expect("admin connection");
        let closed: i64 = admin
            .query_one(
                "SELECT count(pg_catalog.pg_terminate_backend(pid)) FROM pg_catalog.pg_stat_activity \
                 WHERE application_name = 'pgokf-mcp-reconnect-test'",
                &[],
            )
            .await
            .expect("close the catalog's connections")
            .get(0);
        assert!(closed > 0, "the catalog held at least one connection");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let left: i64 = admin
                .query_one(
                    "SELECT count(*) FROM pg_catalog.pg_stat_activity \
                     WHERE application_name = 'pgokf-mcp-reconnect-test'",
                    &[],
                )
                .await
                .expect("count the catalog's connections")
                .get(0);
            if left == 0 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the connections closed"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        // Let the client side read the close, as it has long since done by
        // the time a request follows an idle cut.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        // Act
        let answered = catalog.ping().await;

        // Assert
        assert!(
            answered.is_ok(),
            "the catalog reconnects instead of staying dead: {answered:?}"
        );
    }

    #[test]
    fn a_reader_is_scoped_to_the_tenant_and_bounded_by_the_transport() {
        // Arrange
        let bound = std::time::Duration::from_secs(50);

        // Act
        let session = reader_session(Some("acme"), Some(bound));

        // Assert
        assert_eq!(
            session,
            Session::default().tenant("acme").statement_timeout(bound)
        );
    }

    #[test]
    fn a_reader_on_a_transport_without_bounds_keeps_the_servers_defaults() {
        // Arrange / Act
        let session = reader_session(None, None);

        // Assert
        assert_eq!(session, Session::default());
    }

    #[test]
    fn a_writer_is_scoped_to_the_tenant_and_waits_a_bounded_time_for_locks() {
        // Arrange
        let bound = std::time::Duration::from_secs(50);

        // Act
        let session = writer_session(Some("acme"), Some(bound));

        // Assert
        assert_eq!(
            session,
            Session::default()
                .tenant("acme")
                .lock_timeout(WRITER_LOCK_WAIT)
                .statement_timeout(bound)
        );
    }

    #[test]
    fn a_writer_on_a_transport_without_a_statement_bound_gets_its_own() {
        // Arrange / Act
        let session = writer_session(None, None);

        // Assert
        assert_eq!(
            session,
            Session::default()
                .lock_timeout(WRITER_LOCK_WAIT)
                .statement_timeout(WRITER_STATEMENT)
        );
    }

    /// How long a live test waits for the catalog before it calls the wait a
    /// failure: far longer than any answer here takes, far shorter than a
    /// hang.
    const SETTLE: std::time::Duration = std::time::Duration::from_secs(5);

    /// Just enough of the `pgokf` schema for `get_skill`: one visible bundle
    /// and a skill function that answers at once.
    const SKILL_SCHEMA: &str = "
        CREATE SCHEMA pgokf;
        CREATE TABLE pgokf.bundles (
            id bigint PRIMARY KEY, enabled boolean NOT NULL,
            retired_at timestamptz, tenant_id text);
        INSERT INTO pgokf.bundles VALUES (1, true, NULL, NULL);
        CREATE FUNCTION pgokf.tenant_required() RETURNS boolean
            LANGUAGE sql AS 'SELECT false';
        CREATE FUNCTION pgokf.get_skill(bigint, text)
            RETURNS TABLE (concept_id text, skill_md bytea)
            LANGUAGE sql AS $$ SELECT $2, convert_to('# skill', 'UTF8') $$;";

    /// A database of a test's own on the scratch server, set up by a script
    /// and dropped when the test ends, whether it passed or panicked.
    struct ScratchDatabase {
        server_url: String,
        name: String,
    }

    impl ScratchDatabase {
        async fn create(server_url: &str, setup: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let name = format!(
                "pgokf_mcp_test_{}_{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            );
            let (admin, _driver) = pgokf_pgconn::connect(server_url, false)
                .await
                .expect("admin connection");
            admin
                .batch_execute(&format!("CREATE DATABASE {name}"))
                .await
                .expect("create the scratch database");
            let database = Self {
                server_url: server_url.to_owned(),
                name,
            };
            let (client, _driver) = pgokf_pgconn::connect(&database.url(), false)
                .await
                .expect("connect to the scratch database");
            client
                .batch_execute(setup)
                .await
                .expect("set the scratch database up");
            database
        }

        /// The connection string, naming this database (the last `dbname`
        /// in a connection string wins).
        fn url(&self) -> String {
            format!("{} dbname={}", self.server_url, self.name)
        }
    }

    impl Drop for ScratchDatabase {
        fn drop(&mut self) {
            let server_url = self.server_url.clone();
            let name = std::mem::take(&mut self.name);
            // The test's own runtime may be shutting down; drop the database
            // from a runtime of its own.
            let _ = std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .ok()?;
                runtime.block_on(async {
                    let (admin, _driver) = pgokf_pgconn::connect(&server_url, false).await.ok()?;
                    admin
                        .batch_execute(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"))
                        .await
                        .ok()
                })
            })
            .join();
        }
    }

    #[tokio::test]
    async fn a_skill_read_holds_one_reader_at_a_time() {
        let Some(url) = scratch_url().await else {
            return;
        };
        // Arrange: every reader but one is busy, so a read that holds one
        // reader while it asks for another could never finish.
        let database = ScratchDatabase::create(&url, SKILL_SCHEMA).await;
        let catalog = Catalog::connect(&database.url(), None, false, None, None)
            .await
            .expect("connect the catalog");
        let mut busy = Vec::new();
        for _ in 1..READER_CONNECTIONS {
            busy.push(catalog.readers.checkout().await.expect("hold a reader"));
        }

        // Act
        let read = tokio::time::timeout(
            SETTLE,
            catalog.get_skill(&json!({"bundle_id": 1, "concept_id": "intro"})),
        )
        .await;

        // Assert
        let skill = read
            .expect("the read finished with one reader free")
            .expect("the skill is returned");
        assert_eq!(skill["skill_md"], "# skill");
        drop(busy);
    }

    /// The tenant and the bounds a connection's session carries.
    async fn session_settings(connection: &Borrowed) -> (String, String, String) {
        let row = connection
            .client()
            .query_one(
                "SELECT current_setting('pgokf.tenant', true), \
                 current_setting('statement_timeout'), current_setting('lock_timeout')",
                &[],
            )
            .await
            .expect("read the session settings");
        (row.get(0), row.get(1), row.get(2))
    }

    #[tokio::test]
    async fn every_catalog_connection_is_scoped_to_the_tenant_and_bounded() {
        let Some(url) = scratch_url().await else {
            return;
        };
        // Arrange: a tenant-scoped catalog on a transport that bounds
        // statements.
        let bound = std::time::Duration::from_millis(4321);
        let catalog = Catalog::connect(&url, Some("acme"), false, Some(bound), None)
            .await
            .expect("connect the catalog");
        let writers = catalog
            .writer_pool(&url, false)
            .expect("build the writer pool");

        // Act
        let reader = catalog.readers.checkout().await.expect("a reader");
        let health = catalog
            .health
            .checkout()
            .await
            .expect("the health connection");
        let writer = writers.checkout().await.expect("a writer");

        // Assert
        let scoped = ("acme".to_owned(), "4321ms".to_owned());
        for (name, connection) in [("reader", &reader), ("health", &health)] {
            let (tenant, statement, _) = session_settings(connection).await;
            assert_eq!((tenant, statement), scoped, "the {name} connection");
        }
        let (tenant, statement, lock) = session_settings(&writer).await;
        assert_eq!((tenant, statement), scoped, "the writer connection");
        assert_eq!(lock, "15s", "the writer waits a bounded time for a lock");
    }

    #[tokio::test]
    async fn the_health_check_answers_while_every_reader_is_busy() {
        let Some(url) = scratch_url().await else {
            return;
        };
        // Arrange: every reader is taken by work that is still running.
        let catalog = Catalog::connect(&url, None, false, None, None)
            .await
            .expect("connect the catalog");
        let mut busy = Vec::new();
        for _ in 0..READER_CONNECTIONS {
            busy.push(catalog.readers.checkout().await.expect("hold a reader"));
        }

        // Act
        let answered = tokio::time::timeout(SETTLE, catalog.ping()).await;

        // Assert
        assert!(
            matches!(answered, Ok(Ok(()))),
            "the catalog can be reached, so the health check answers: {answered:?}"
        );
        drop(busy);
    }
}
