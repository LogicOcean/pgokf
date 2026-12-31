// SPDX-License-Identifier: AGPL-3.0-only
//! `pgokf-web`: the pgokf catalog's web UI and JSON API.
//!
//! A thin companion: it renders what the `pgokf_reader` role can see
//! through the public SQL API (search, browse, inspect, monitor) and never
//! holds catalogue semantics of its own. With a writer connection and an
//! authentication mode it also carries the human workflow (upload, edit,
//! review), which writes ordinary OKF documents into content bundles.
//! Configuration is by flags or `OKF_*` environment variables like the
//! other companions; the companions image ships the binary.

mod api_v1;
mod auth;
mod config;
mod graph;
mod oidc;
mod provider;
mod provider_settings;
mod routes;
mod seal;
mod session_store;
mod user_store;

pub(crate) use pgokf_service::{
    CatalogService, db, links, markdown, mcp_tokens, producer, store, type_groups,
};

use std::io::Read;
use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use axum::http::HeaderName;
use clap::Parser;
use pgokf_companion::embed_sync::{self, ReconcileConfig};
use pgokf_companion::embeddings::{EmbedAuth, EmbeddingsClient};
use pgokf_companion::mcp_token::Role as McpRole;

use crate::auth::{
    Authenticator, Cidr, HeaderAuth, Role, RoleMapping, ServiceTokenAuth, Sessions, UsersAuth,
};
use crate::config::{Cli, Command, McpTokenCommand, UserCommand};
use crate::db::{Db, DbConfig};
use crate::mcp_tokens::{McpTokenStore, McpTokens, Minted};
use crate::provider::ProviderRegistry;
use crate::provider_settings::{ProviderKind, ProviderSettingsStore};
use crate::routes::App;
use crate::seal::Sealer;
use crate::session_store::SessionStore;
use crate::user_store::UserStore;

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse().normalized();
    if let Some(command) = &cli.command {
        return run_command(&cli, command).await;
    }
    cli.validate()?;
    let database_url = cli
        .database_url
        .clone()
        .context("--database-url (OKF_PG_URL) is required")?;

    let db = Db::connect(&DbConfig {
        database_url: &database_url,
        force_tls: cli.tls,
        pool_size: cli.pool_size,
        tenant: cli.tenant.as_deref(),
        statement_timeout_ms: cli.statement_timeout_ms,
    })?;
    let writer = connect_writer(&cli).await?;
    let identity = connect_identity(&cli).await?;
    let authenticator = build_authenticator(&cli, identity.as_ref())?;
    let stores = configured_stores(&cli)?;
    // Fail fast on a bad connection string or role: the first page would
    // otherwise be the first error.
    let (version, sql_version) = db
        .versions()
        .await
        .context("the catalog is not reachable with the configured reader connection")?;

    let embedder = match (&cli.embed_endpoint, &cli.embed_model) {
        (Some(endpoint), Some(model)) => {
            let auth = EmbedAuth::from_config(
                cli.embed_auth.as_deref(),
                cli.embed_api_key.clone(),
                cli.embed_azure_client_id.clone(),
            )?;
            let client = EmbeddingsClient::with_auth(endpoint, model.clone(), auth)?
                .with_dimensions(cli.embed_dimensions);
            check_embedding_dimension(&db, &client, model).await?;
            Some(client)
        }
        _ => None,
    };

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let (embed_sync_trigger, embed_sync_task) =
        spawn_embed_listener(&cli, embedder.as_ref(), &shutdown_rx);
    let catalog_name = cli.title.clone().unwrap_or_else(|| {
        pgokf_pgconn::parse_config(&database_url)
            .ok()
            .and_then(|c| c.get_dbname().map(str::to_owned))
            .unwrap_or_else(|| "pgokf".to_owned())
    });

    // The registry producer's admin API, for the Registry tab's credential
    // controls; an unreachable endpoint is not a startup error (the tab says
    // "unavailable" when it matters), exactly like the embeddings endpoint.
    let producer = producer_client(&cli)?;

    let trusted_proxies = auth::TrustedProxies::parse(&cli.auth_trusted_proxy)
        .context("parsing --auth-trusted-proxy")?;

    // MCP tokens are an admin's to mint, over the identity pool: small, and
    // never behind the workflow's minute-long resyncs.
    let mcp_tokens = identity
        .clone()
        .map(|identity| McpTokens::new(McpTokenStore::Pg(identity), cli.tenant.clone()));
    let service_token = build_service_token(&cli)?;
    let service = Arc::new(CatalogService::new(
        pgokf_service::service::CatalogServiceConfig {
            db,
            writer,
            mcp_tokens,
            stores,
            embedder,
            embed_sync_trigger,
            producer,
            catalog_name,
            tenant: cli.tenant.clone(),
            version: version.clone(),
        },
    ));
    let app = Arc::new(App {
        service,
        auth: authenticator,
        service_token,
        trusted_proxies,
        portal_url: cli.portal_url.clone(),
        portal_label: cli.resolved_portal_label(),
    });
    let router = routes::router(app.clone());

    let listener = tokio::net::TcpListener::bind(cli.bind)
        .await
        .with_context(|| format!("binding {}", cli.bind))?;
    log_startup_banner(&cli, &app, &version, &sql_version);
    let shutdown = pgokf_companion::daemon::shutdown_signal()?;
    // Connection info gives the auth seam the peer address, which is what
    // decides whether a proxy's identity headers are believed.
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        if let Err(error) = shutdown.await {
            eprintln!("pgokf-web: shutdown signal error: {error}");
        }
        let _ = shutdown_tx.send(true);
    })
    .await
    .context("serving HTTP")?;
    if let Some(handle) = embed_sync_task {
        let _ = handle.await;
    }
    eprintln!("pgokf-web: stopped");
    Ok(())
}

fn build_service_token(cli: &Cli) -> Result<Option<ServiceTokenAuth>> {
    let Some(token) = cli.service_token.as_deref() else {
        return Ok(None);
    };
    let max_role = Role::parse(&cli.service_token_max_role).with_context(|| {
        format!(
            "unknown --service-token-max-role {:?}",
            cli.service_token_max_role
        )
    })?;
    Ok(Some(ServiceTokenAuth::new(token, max_role)?))
}

fn spawn_embed_listener(
    cli: &Cli,
    embedder: Option<&EmbeddingsClient>,
    shutdown_rx: &tokio::sync::watch::Receiver<bool>,
) -> (
    Option<Arc<tokio::sync::Notify>>,
    Option<tokio::task::JoinHandle<()>>,
) {
    let (Some(channel), Some(writer_url), Some(embed_client)) = (
        cli.embed_listen_channel.as_deref(),
        cli.writer_url.as_deref(),
        embedder,
    ) else {
        return (None, None);
    };

    let trigger = Arc::new(tokio::sync::Notify::new());
    let task_trigger = Arc::clone(&trigger);
    let task_client = embed_client.clone();
    let channel_name = channel.to_owned();
    let reconcile_cfg = ReconcileConfig {
        database_url: writer_url.to_owned(),
        tls: cli.tls,
        tenant: cli.tenant.clone(),
        bundle: None,
        dim_override: None,
        batch_size: cli.embed_batch_size,
        max_chars: cli.embed_max_chars,
        log_prefix: "pgokf-web".to_owned(),
    };
    let mut task_shutdown = shutdown_rx.clone();
    let handle = tokio::spawn(async move {
        let stop = async move {
            let _ = task_shutdown.wait_for(|&stopped| stopped).await;
            Ok(())
        };
        if let Err(error) = embed_sync::run_listen_loop(
            &reconcile_cfg,
            &task_client,
            &channel_name,
            Some(task_trigger),
            stop,
        )
        .await
        {
            eprintln!("pgokf-web: embedding listener stopped with error: {error:#}");
        }
    });
    (Some(trigger), Some(handle))
}

fn log_startup_banner(cli: &Cli, app: &App, version: &str, sql_version: &str) {
    eprintln!(
        "pgokf-web: serving catalog {} (pgokf {version}, SQL {sql_version}) on http://{}{}; auth {}{}",
        cli.title.as_deref().unwrap_or("(from connection)"),
        cli.bind,
        cli.tenant
            .as_deref()
            .map(|t| format!(" as tenant {t}"))
            .unwrap_or_default(),
        app.auth.mode().id(),
        if cli.writer_url.is_some() {
            ", human workflow on"
        } else {
            ", read-only"
        }
    );
    if app.auth.mode() == auth::Mode::None && !cli.bind.ip().is_loopback() {
        eprintln!(
            "pgokf-web: warning: --auth none on non-loopback bind {} leaves the catalog open \
             without authentication; configure --auth oidc, users, or header for team deployments",
            cli.bind
        );
    }
}

/// The registry producer's admin API client, for the Registry tab's
/// credential controls. The token lives in this process only; it is
/// environment-only by design (a CLI flag would leak it through the process
/// listing).
fn producer_client(cli: &Cli) -> Result<Option<producer::ProducerAdmin>> {
    match (&cli.producer_admin_url, &cli.producer_admin_token) {
        (Some(url), Some(token)) => Ok(Some(
            producer::ProducerAdmin::new(url, token)
                .context("configuring the producer admin API client")?,
        )),
        _ => Ok(None),
    }
}

/// The writer pool: small, and used only by the human workflow.
async fn connect_writer(cli: &Cli) -> Result<Option<Db>> {
    let Some(url) = &cli.writer_url else {
        return Ok(None);
    };
    let writer = Db::connect(&DbConfig {
        database_url: url,
        force_tls: cli.tls,
        // Three, not two: a content change holds one connection for the lock
        // every writer of that bundle takes and does its work on another, so
        // an admin action must not have to wait for both.
        pool_size: 3,
        tenant: cli.tenant.as_deref(),
        statement_timeout_ms: cli.statement_timeout_ms.max(60_000),
    })?;
    writer
        .versions()
        .await
        .context("the catalog is not reachable with the configured writer connection")?;
    Ok(Some(writer))
}

/// Connections for identity lookups (`pgokf_web.users` / `pgokf_web.sessions`):
/// the writer URL, but a pool of its own, never shared with the human
/// workflow's minute-long resyncs, so a session check can never queue behind
/// an upload - and with a short statement budget, since a lookup that takes
/// longer than this is a fault, not work.
const IDENTITY_POOL: usize = 4;
const IDENTITY_STATEMENT_MS: u64 = 5_000;

/// The `pgokf_web` tables the identity modes keep people and sessions in,
/// and the one every writer-backed deployment keeps its MCP tokens in.
const IDENTITY_TABLES: &[&str] = &[
    "pgokf_web.users",
    "pgokf_web.sessions",
    "pgokf_web.identity_providers",
];
const MCP_TOKEN_TABLES: &[&str] = &["pgokf_web.mcp_tokens"];

/// The identity pool, whenever there is a writer URL: the `users` and
/// `oidc` modes keep people and sessions in it, every mode with a writer
/// keeps the MCP tokens the Admin page mints in it, and the maintenance
/// commands need nothing bigger. Probed at startup, so a writer URL that
/// cannot see `pgokf_web` (a reader role, a catalog older than 0.2.0) fails
/// here, with the reason, rather than at the first person's sign-in or on
/// the Admin page.
async fn connect_identity(cli: &Cli) -> Result<Option<Db>> {
    let Some(url) = cli.writer_url.as_deref() else {
        return Ok(None);
    };
    let identity = identity_pool(cli, url)?;
    probe_tables(&identity, MCP_TOKEN_TABLES).await?;
    let mode = cli.auth.trim();
    if !matches!(mode, "users" | "oidc") {
        return Ok(Some(identity));
    }
    probe_tables(&identity, IDENTITY_TABLES).await?;
    if mode == "users" {
        let people = identity
            .query_one("SELECT count(*) FROM pgokf_web.users", &[])
            .await
            .and_then(|row| row.try_get::<_, i64>(0).context("reading the count"))?;
        if people == 0 {
            eprintln!(
                "pgokf-web: warning: nobody can sign in yet - add the first admin with \
                 `pgokf-web user add --name NAME --role admin < password.txt`"
            );
        }
    }
    Ok(Some(identity))
}

fn identity_pool(cli: &Cli, url: &str) -> Result<Db> {
    Db::connect(&DbConfig {
        database_url: url,
        force_tls: cli.tls,
        pool_size: IDENTITY_POOL,
        tenant: cli.tenant.as_deref(),
        statement_timeout_ms: IDENTITY_STATEMENT_MS,
    })
}

/// Fail fast when `tables` cannot be read as configured.
async fn probe_tables(db: &Db, tables: &[&str]) -> Result<()> {
    for table in tables {
        db.query(&format!("SELECT 1 FROM {table} LIMIT 0"), &[])
            .await
            .with_context(|| {
                format!(
                    "the writer connection cannot read {table}: --writer-url must be the \
                     pgokf_writer role and the catalog must be at 0.2.0 or later"
                )
            })?;
    }
    Ok(())
}

/// Where directory bundles are reachable, from the flags.
fn configured_stores(cli: &Cli) -> Result<store::Stores> {
    let Some(dir) = &cli.bundles_dir else {
        return Ok(store::Stores::default());
    };
    let local_root = dir
        .canonicalize()
        .with_context(|| format!("--bundles-dir {} is not a directory", dir.display()))?;
    Ok(store::Stores {
        db_root: Some(
            cli.bundles_db_dir
                .clone()
                .unwrap_or_else(|| dir.to_string_lossy().into_owned()),
        ),
        local_root: Some(local_root),
    })
}

/// The session signer for the modes that hold a session, remembering every
/// session it issues in the catalog (`pgokf_web.sessions`) through
/// `identity`, so a session can be ended rather than merely left to expire.
/// Without a configured secret a random one is used, which means the
/// sessions end when the process does. `serving` says whether to say so:
/// a maintenance command mints no cookie and need not warn.
fn build_sessions(cli: &Cli, identity: Db, serving: bool) -> Result<Arc<Sessions>> {
    let secret = if let Some(secret) = &cli.session_secret {
        secret.as_bytes().to_vec()
    } else {
        if serving {
            eprintln!(
                "pgokf-web: warning: no OKF_WEB_SESSION_SECRET; sessions end when the \
                 process does"
            );
        }
        auth::random_bytes(32)?
    };
    let cookie_secure = cli.cookie_secure
        || cli
            .oidc_redirect_url
            .as_deref()
            .is_some_and(|u| u.trim().starts_with("https://"));
    if serving && cookie_secure && !cli.cookie_secure {
        eprintln!(
            "pgokf-web: enabling Secure session cookies automatically because --oidc-redirect-url \
             uses https://"
        );
    }
    let sessions = Sessions::new(
        secret,
        cli.session_hours.saturating_mul(3_600),
        cookie_secure,
    )?;
    if serving {
        eprintln!(
            "pgokf-web: live sessions are recorded in the catalog (pgokf_web.sessions), so \
             signing out ends a session everywhere"
        );
    }
    Ok(Arc::new(sessions.with_store(SessionStore::Pg(identity))))
}

/// The identity mode, from the flags. The two that keep state - `users`
/// (people) and `oidc` (sessions) - keep it in the catalog through the
/// identity pool, which [`connect_identity`] has already opened and probed.
fn build_authenticator(cli: &Cli, identity: Option<&Db>) -> Result<Authenticator> {
    let identity_for = |mode: &str| {
        identity.cloned().with_context(|| {
            format!("--auth {mode} needs --writer-url: its people and sessions live in the catalog")
        })
    };
    match cli.auth.trim() {
        "oidc" => {
            let required = |value: &Option<String>, flag: &str| -> Result<String> {
                value
                    .clone()
                    .with_context(|| format!("--auth oidc needs {flag}"))
            };
            let default_role = Role::parse(&cli.auth_default_role)
                .with_context(|| format!("unknown default role {:?}", cli.auth_default_role))?;
            let subject_claims: Vec<String> = cli
                .oidc_subject_claims
                .split(',')
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .map(str::to_owned)
                .collect();
            let config = oidc::OidcConfig {
                id: None,
                kind: ProviderKind::Oidc,
                issuer: required(&cli.oidc_issuer, "--oidc-issuer")?,
                client_id: required(&cli.oidc_client_id, "--oidc-client-id")?,
                client_secret: cli.oidc_client_secret.clone(),
                redirect_uri: required(&cli.oidc_redirect_url, "--oidc-redirect-url")?,
                scopes: cli.oidc_scopes.clone(),
                subject_claims,
                groups_claim: cli.oidc_groups_claim.trim().to_owned(),
                roles: RoleMapping::parse(&cli.auth_role_map, default_role)?,
                provider_name: cli.oidc_provider_name.trim().to_owned(),
            };
            Ok(Authenticator::Oidc(Arc::new(oidc::OidcAuth::new(
                config,
                build_sessions(cli, identity_for("oidc")?, true)?,
            )?)))
        }
        "header" => {
            let header = |name: &str| {
                HeaderName::from_bytes(name.trim().as_bytes())
                    .with_context(|| format!("{name:?} is not a valid header name"))
            };
            let trusted_text = cli.auth_trusted_proxy.trim();
            let trust_any_peer = trusted_text.eq_ignore_ascii_case("any");
            let trusted = if trust_any_peer {
                Vec::new()
            } else {
                trusted_text
                    .split(',')
                    .filter(|c| !c.trim().is_empty())
                    .map(Cidr::parse)
                    .collect::<Result<Vec<_>>>()?
            };
            let default_role = Role::parse(&cli.auth_default_role)
                .with_context(|| format!("unknown default role {:?}", cli.auth_default_role))?;
            Ok(Authenticator::Header(HeaderAuth {
                user_header: header(&cli.auth_user_header)?,
                name_header: cli.auth_name_header.as_deref().map(header).transpose()?,
                groups_header: cli.auth_groups_header.as_deref().map(header).transpose()?,
                roles: RoleMapping::parse(&cli.auth_role_map, default_role)?,
                trusted,
                trust_any_peer,
            }))
        }
        "users" => {
            let identity = identity_for("users")?;
            let sessions = build_sessions(cli, identity.clone(), true)?;
            // The identity provider an admin sets up on the Admin page: its
            // client secret can be kept only under a session secret of the
            // operator's own, so that it survives a restart.
            let sealer = cli
                .session_secret
                .as_deref()
                .map(|secret| Sealer::from_secret(secret.as_bytes()))
                .transpose()?;
            let provider = ProviderRegistry::new(
                ProviderSettingsStore::Pg(identity.clone()),
                sealer,
                Arc::clone(&sessions),
            );
            Ok(Authenticator::Users(Box::new(
                UsersAuth::new(UserStore::Pg(identity), sessions).with_provider(provider),
            )))
        }
        _ => Ok(Authenticator::Anonymous),
    }
}

/// The `user` commands: the people of the `users` mode live in the catalog,
/// so these open the identity pool with the writer URL and go through the
/// same [`UsersAuth`] the site uses (its validation, hashing, and the
/// ending of sessions on a password change). No server is started.
async fn run_command(cli: &Cli, command: &Command) -> Result<()> {
    let url = cli.writer_url.as_deref().context(
        "a maintenance command needs --writer-url (OKF_PG_WRITER_URL): people, sessions, and MCP \
         tokens live in the catalog",
    )?;
    let writer = identity_pool(cli, url)?;
    match command {
        Command::User(command) => run_user_command(cli, writer, command).await,
        Command::McpToken(command) => {
            probe_tables(&writer, MCP_TOKEN_TABLES).await?;
            let tokens = McpTokens::new(McpTokenStore::Pg(writer), cli.tenant.clone());
            run_mcp_token_command(tokens, command).await
        }
    }
}

async fn run_user_command(cli: &Cli, identity: Db, command: &UserCommand) -> Result<()> {
    probe_tables(&identity, IDENTITY_TABLES).await?;
    let sessions = build_sessions(cli, identity.clone(), false)?;
    let users = UsersAuth::new(UserStore::Pg(identity), sessions);
    let password = read_password()?;
    match command {
        UserCommand::Add {
            name,
            role,
            display,
        } => {
            let role = Role::parse(role).with_context(|| format!("unknown role {role:?}"))?;
            users
                .add_user(name, role, display.as_deref(), &password)
                .await?;
            eprintln!("pgokf-web: added {name} as {}", role.id());
        }
        UserCommand::SetPassword { name } => {
            users.set_password(name, &password).await?;
            eprintln!("pgokf-web: changed the password of {name} and ended their sessions");
        }
    }
    Ok(())
}

/// The Admin page's token actions from a shell, for a stack that runs the
/// MCP endpoint without the UI. A minted token goes to standard output
/// alone, once; everything else to standard error, so a redirect captures
/// exactly the secret and nothing beside it.
async fn run_mcp_token_command(tokens: McpTokens, command: &McpTokenCommand) -> Result<()> {
    match command {
        McpTokenCommand::Mint { name, role } => {
            let name = name.trim();
            let role = McpRole::parse(role).with_context(|| {
                format!("unknown role {role:?}; use reader, builder, writer, or admin")
            })?;
            match tokens.mint(name, role, "cli").await? {
                Minted::Token { token, record } => {
                    println!("{token}");
                    eprintln!(
                        "pgokf-web: minted MCP token {name} ({role}{}); the token above is shown \
                         once and cannot be recovered",
                        record
                            .tenant
                            .as_deref()
                            .map(|tenant| format!(", tenant {tenant}"))
                            .unwrap_or_default()
                    );
                }
                Minted::NameTaken => {
                    bail!(
                        "a token named {name} already exists; revoke it first, or choose another name"
                    )
                }
                Minted::InvalidName(why) => bail!("{why}"),
            }
        }
        McpTokenCommand::List => {
            for token in tokens.list().await? {
                println!(
                    "{}\t{}\t{}\t{}\t{}",
                    token.name,
                    token.role,
                    token.tenant.as_deref().unwrap_or("-"),
                    token.created_by,
                    token.created_at
                );
            }
        }
        McpTokenCommand::Revoke { name } => {
            let name = name.trim();
            if !tokens.revoke(name).await? {
                bail!("no token is named {name}");
            }
            eprintln!(
                "pgokf-web: revoked MCP token {name}; it is refused from the next request on"
            );
        }
    }
    Ok(())
}

/// A password from standard input, so it never sits in a command line.
fn read_password() -> Result<String> {
    let mut password = String::new();
    std::io::stdin()
        .read_to_string(&mut password)
        .context("reading the password from standard input")?;
    let password = password.trim_end_matches(['\r', '\n']);
    if password.is_empty() {
        bail!("the password (read from standard input) is empty");
    }
    Ok(password.to_owned())
}

/// Probe the embeddings endpoint once and compare the vector width with the
/// catalog's `embedding_dim`: a model of the wrong width can never answer a
/// semantic query, so that is a startup error, while an endpoint that is
/// merely unreachable right now is only a warning (searches fall back to
/// lexical results until it answers).
async fn check_embedding_dimension(db: &Db, client: &EmbeddingsClient, model: &str) -> Result<()> {
    let expected = db.config().await?["embedding_dim"].as_i64();
    if let (Some(expected), Some(configured)) = (expected, client.dimensions())
        && i64::try_from(configured).ok() != Some(expected)
    {
        bail!(
            "configured --embed-dimensions ({configured}) disagrees with the catalog's \
             embedding_dim ({expected}); align OKF_EMBED_DIMENSIONS or update \
             pgokf.set_config('embedding_dim', ...) first"
        );
    }
    match client.embed(&["pgokf".to_owned()]).await {
        Ok(vectors) => {
            let width = vectors.first().map(Vec::len).unwrap_or_default();
            if let Some(expected) = expected
                && i64::try_from(width).ok() != Some(expected)
            {
                bail!(
                    "embedding model {model} produces {width}-dimensional vectors but the \
                     catalog's embedding_dim is {expected}; semantic search would never match"
                );
            }
            eprintln!("pgokf-web: embeddings endpoint answered ({width}-d, model {model})");
        }
        Err(error) => eprintln!(
            "pgokf-web: warning: the embeddings endpoint did not answer ({error:#}); semantic \
             and hybrid searches fall back to lexical results until it does"
        ),
    }
    Ok(())
}
