// SPDX-License-Identifier: AGPL-3.0-only
//! Administrative catalog operations:
//! - Bundles (`pg_cron` schedules with graceful degradation, register, create,
//!   cadence, refresh, enable/disable, retire/unretire, unregister)
//! - MCP Bearer Tokens (list, mint once-only, revoke)
//! - Code Registry (list, detail, register, pause/resume, poll interval,
//!   set/remove credential with tenant-visibility gate)
//! - Settings & on-demand embedding sync trigger.

use std::collections::HashMap;

use pgokf_companion::mcp_token::{Role as McpRole, valid_token_name};
use reqwest::StatusCode;
use serde::Serialize;
use serde_json::Value;

use crate::db::{self, AdminBundle, BundleFile, Failure, RegistryRepository, SyncOutcome};
use crate::identity::Principal;
use crate::mcp_tokens::{McpToken, Minted};
use crate::producer::{CredentialInfo, ProducerError, RegistrationReceipt};
use crate::service::error::{ServiceError, is_sql_state};
use crate::service::workflow::{prepare_content_bundle_files, validated_bundle_name};
use crate::service::{CatalogService, non_empty};

/// Maximum length of a `pg_cron` schedule string, mirroring
/// `crates/extension/src/catalog/schedule.rs`.
pub const MAX_SCHEDULE_LEN: usize = 128;

/// Built-in refresh cadence presets as `(value, label, cron_expression)`.
pub const CADENCE_PRESETS: &[(&str, &str, &str)] = &[
    ("15min", "every 15 minutes", "*/15 * * * *"),
    ("hourly", "hourly", "0 * * * *"),
    ("6h", "every 6 hours", "0 */6 * * *"),
    ("daily", "daily", "0 3 * * *"),
];

/// Supported code-registry fetch credential kinds.
pub const CREDENTIAL_KINDS: [&str; 2] = ["github_pat", "http_basic"];
/// Maximum credential label character length.
pub const MAX_CREDENTIAL_LABEL: usize = 200;
/// Maximum branch name character length.
pub const MAX_BRANCH: usize = 255;
/// Maximum project name character length.
pub const MAX_PROJECT_NAME: usize = 255;
/// Maximum checkout path character length.
pub const MAX_CHECKOUT_PATH: usize = 1024;
/// Minimum allowed repository poll interval in seconds.
pub const MIN_POLL_SECONDS: i32 = 5;
/// Maximum allowed repository poll interval in seconds.
pub const MAX_POLL_SECONDS: i32 = 86400;

/// Non-disclosing error message for an unknown or out-of-tenant repository id.
pub const REPOSITORY_NOT_VISIBLE: &str =
    "The registry lists no repository with that id for this catalog.";

/// Resolved refresh cadence metadata for one bundle.
#[derive(Debug, Clone, Serialize)]
pub struct BundleCadenceInfo {
    pub schedule: Option<String>,
    pub selected: String,
    pub label: String,
    pub custom_cron: String,
}

/// One admin bundle row paired with its resolved `pg_cron` refresh cadence.
#[derive(Debug, Clone, Serialize)]
pub struct AdminBundleWithSchedule {
    #[serde(flatten)]
    pub bundle: AdminBundle,
    pub cadence: BundleCadenceInfo,
}

/// Complete admin bundles report returned by [`CatalogService::list_admin_bundles`].
#[derive(Debug, Clone, Serialize)]
pub struct AdminBundlesReport {
    pub bundles: Vec<AdminBundleWithSchedule>,
    pub cadence_known: bool,
    pub cadence_note: Option<String>,
}

/// Credential summary state for one registered code repository.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum RepositoryCredentialState {
    Configured { info: CredentialInfo },
    Anonymous,
    Unknown,
}

/// One repository row paired with its credential status.
#[derive(Debug, Clone, Serialize)]
pub struct AdminRegistryRow {
    #[serde(flatten)]
    pub repo: RegistryRepository,
    pub credential: RepositoryCredentialState,
}

/// Complete admin code registry listing report.
#[derive(Debug, Clone, Serialize)]
// The four booleans mirror the registry's degradation and permission states 1:1.
#[allow(clippy::struct_excessive_bools)]
pub struct AdminRegistryReport {
    pub rows: Vec<AdminRegistryRow>,
    pub registry_known: bool,
    pub registry_note: Option<String>,
    pub writable: bool,
    pub producer_configured: bool,
    pub credentials_known: bool,
    pub credential_note: Option<String>,
}

/// Single repository detail report.
#[derive(Debug, Clone, Serialize)]
pub struct AdminRepositoryDetailReport {
    pub repo: RegistryRepository,
    pub credential: RepositoryCredentialState,
    pub checkout_path: Option<String>,
    pub producer_configured: bool,
    pub credentials_known: bool,
    pub credential_note: Option<String>,
}

/// Input for [`CatalogService::register_repository`].
#[derive(Debug, Clone)]
pub struct RegisterRepositoryRequest {
    pub remote: String,
    pub branch: String,
    pub project: String,
    pub checkout_path: String,
    pub credential_label: String,
    pub credential_kind: String,
    pub credential_secret: String,
}

/// Outcome of registering a repository (and optional first credential).
#[derive(Debug, Clone, Serialize)]
pub struct RegisterRepositoryOutcome {
    pub receipt: RegistrationReceipt,
    pub notice: String,
    pub credential_warning: Option<String>,
}

/// Admin settings report.
#[derive(Debug, Clone, Serialize)]
pub struct AdminSettingsReport {
    pub config: Value,
    pub embed_sync_enabled: bool,
}

/// Describe a stored `pg_cron` schedule as preset or custom label.
#[must_use]
pub fn cadence_info(schedule: Option<&str>) -> BundleCadenceInfo {
    let Some(schedule) = schedule.map(str::trim).filter(|s| !s.is_empty()) else {
        return BundleCadenceInfo {
            schedule: None,
            selected: "off".to_owned(),
            label: "Off".to_owned(),
            custom_cron: String::new(),
        };
    };
    if let Some((value, label, _)) = CADENCE_PRESETS
        .iter()
        .find(|(_, _, cron)| *cron == schedule)
    {
        return BundleCadenceInfo {
            schedule: Some(schedule.to_owned()),
            selected: (*value).to_owned(),
            label: (*label).to_owned(),
            custom_cron: String::new(),
        };
    }
    BundleCadenceInfo {
        schedule: Some(schedule.to_owned()),
        selected: "custom".to_owned(),
        label: schedule.to_owned(),
        custom_cron: schedule.to_owned(),
    }
}

/// Resolve a cadence preset name (`off`, preset id, or `custom`) plus optional
/// custom cron expression into the normalized `pg_cron` schedule string.
///
/// # Errors
///
/// Returns [`ServiceError::BadRequest`] on unknown presets or invalid cron syntax.
pub fn resolve_cadence(cadence: &str, custom: &str) -> Result<Option<String>, ServiceError> {
    match cadence.trim() {
        "" | "off" => Ok(None),
        "custom" => validate_cron_schedule(custom).map(Some),
        "15m" => Ok(Some("*/15 * * * *".to_owned())),
        value => CADENCE_PRESETS
            .iter()
            .find(|(v, _, _)| *v == value)
            .map(|(_, _, cron)| Some((*cron).to_owned()))
            .ok_or_else(|| ServiceError::bad_request("Choose a refresh cadence from the list.")),
    }
}

/// Validate a custom cron expression or interval phrase (`1-59 seconds`,
/// `1-59 minutes`, or day-dividing hours) and normalize it for `pg_cron`.
///
/// # Errors
///
/// Returns [`ServiceError::BadRequest`] when `raw` cannot be scheduled by `pg_cron`.
pub fn validate_cron_schedule(raw: &str) -> Result<String, ServiceError> {
    let schedule = raw.trim();
    let bad = |why: String| {
        ServiceError::bad_request(format!(
            "The custom schedule is not one pg_cron accepts: {why}. Give five cron fields \
             (e.g. */30 * * * *) or an interval: 1-59 seconds, 1-59 minutes, or a number of \
             hours that divides the day."
        ))
    };
    if schedule.is_empty() {
        return Err(bad("it is empty".to_owned()));
    }
    if schedule.len() > MAX_SCHEDULE_LEN {
        return Err(bad(format!("it is longer than {MAX_SCHEDULE_LEN} bytes")));
    }
    if schedule.contains('\0') {
        return Err(bad("it contains a NUL byte".to_owned()));
    }
    match interval_phrase(schedule) {
        Some(Ok(translated)) => Ok(translated),
        Some(Err(why)) => Err(bad(why)),
        None if valid_cron_expression(schedule) => Ok(schedule.to_owned()),
        None => Err(bad(
            "give five fields (minute hour day-of-month month day-of-week)".to_owned(),
        )),
    }
}

fn interval_phrase(schedule: &str) -> Option<Result<String, String>> {
    let words: Vec<&str> = schedule.split_whitespace().collect();
    let [count, unit] = words.as_slice() else {
        return None;
    };
    let unit = unit.to_ascii_lowercase();
    let kind = match unit.as_str() {
        "second" | "seconds" => "second",
        "minute" | "minutes" => "minute",
        "hour" | "hours" => "hour",
        _ => return None,
    };
    let Ok(n) = count.parse::<u64>() else {
        return Some(Err(format!("{count:?} is not a count")));
    };
    if n == 0 {
        return Some(Err("the count must be positive".to_owned()));
    }
    Some(match kind {
        "second" if n <= 59 => Ok(format!("{n} seconds")),
        "second" => Err(format!(
            "pg_cron's interval syntax accepts only 1-59 seconds, not {n}"
        )),
        "minute" if n <= 59 => Ok(format!("*/{n} * * * *")),
        "minute" => Err(format!(
            "{n} minutes does not map onto a minute field; give five cron fields"
        )),
        "hour" if n == 1 => Ok("0 * * * *".to_owned()),
        "hour" if n == 24 => Ok("0 0 * * *".to_owned()),
        "hour" if 24 % n == 0 => Ok(format!("0 */{n} * * *")),
        "hour" => Err(format!(
            "{n} hours does not divide the day (1, 2, 3, 4, 6, 8, 12, or 24 do); \
             give five cron fields"
        )),
        _ => unreachable!("unit is one of second, minute, hour"),
    })
}

fn valid_cron_expression(schedule: &str) -> bool {
    const MONTHS: [&str; 12] = [
        "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
    ];
    const WEEKDAYS: [&str; 7] = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];
    let fields: Vec<&str> = schedule.split_whitespace().collect();
    let [minute, hour, day, month, weekday] = fields.as_slice() else {
        return false;
    };
    valid_cron_field(minute, 0, 59, &[])
        && valid_cron_field(hour, 0, 23, &[])
        && valid_cron_field(day, 1, 31, &[])
        && valid_cron_field(month, 1, 12, &MONTHS)
        && valid_cron_field(weekday, 0, 7, &WEEKDAYS)
}

fn valid_cron_field(field: &str, min: u32, max: u32, names: &[&str]) -> bool {
    let atom = |token: &str| {
        if let Ok(value) = token.parse::<u32>() {
            return (min..=max).contains(&value);
        }
        names.iter().any(|name| token.eq_ignore_ascii_case(name))
    };
    field.split(',').all(|item| {
        let (base, step) = item
            .split_once('/')
            .map_or((item, None), |(b, s)| (b, Some(s)));
        let step_ok = step.is_none_or(|s| s.parse::<u32>().is_ok_and(|n| n > 0));
        let base_ok = match base.split_once('-') {
            Some((from, to)) => atom(from) && atom(to),
            None => base == "*" || atom(base),
        };
        step_ok && base_ok
    })
}

/// Validate credential fields before forwarding to the producer admin API.
///
/// # Errors
///
/// Returns an explanatory static message on invalid label, kind, or empty secret.
pub fn check_credential(label: &str, kind: &str, secret: &str) -> Result<(), &'static str> {
    if label.is_empty() || label.chars().count() > MAX_CREDENTIAL_LABEL {
        return Err("Give the credential a label (at most 200 characters).");
    }
    if !CREDENTIAL_KINDS.contains(&kind) {
        return Err("Choose a credential type from the list.");
    }
    if secret.trim().is_empty() {
        return Err("Give the credential's secret.");
    }
    Ok(())
}

/// Validate a repository registration remote URL (`https://`, no embedded credentials).
#[must_use]
pub fn registration_remote_error(remote: &str) -> Option<&'static str> {
    if remote.is_empty() {
        return Some("Give the repository's remote URL.");
    }
    if !remote.to_ascii_lowercase().starts_with("https://") {
        return Some(
            "The remote URL must be an explicit https:// URL; ssh, git, and http forms are \
             not accepted.",
        );
    }
    let authority = remote["https://".len()..]
        .split('/')
        .next()
        .unwrap_or_default();
    if authority.contains('@') {
        return Some(
            "The remote URL must not embed credentials; give the credential in the credential \
             fields instead.",
        );
    }
    None
}

/// Derive the canonical repository key slug from a remote URL.
#[must_use]
pub fn derive_repository_key(remote: &str) -> Option<String> {
    let after_scheme = remote.split_once("://").map(|(_, rest)| rest)?;
    let without_query = after_scheme.split(['?', '#']).next().unwrap_or_default();
    let (host, path) = without_query.split_once('/').unwrap_or((without_query, ""));
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let base = match segments.as_slice() {
        [] => host.to_owned(),
        [only] => only.strip_suffix(".git").unwrap_or(only).to_owned(),
        [.., owner, name] => format!("{owner}-{}", name.strip_suffix(".git").unwrap_or(name)),
    };
    let mut slug = String::new();
    let mut pending_dash = false;
    for c in base.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            if pending_dash && !slug.is_empty() {
                slug.push('-');
            }
            pending_dash = false;
            slug.push(c);
        } else {
            pending_dash = true;
        }
    }
    slug.truncate(64);
    (!slug.is_empty()).then_some(slug)
}

/// Format the human-readable notice for a registration receipt.
#[must_use]
pub fn graph_outcome_notice(receipt: &RegistrationReceipt, project: &str) -> String {
    if receipt.already_registered {
        return format!(
            "Repository {project} is already registered; nothing changed (the existing \
             registration stands)."
        );
    }
    match receipt.graph_outcome.as_str() {
        "created" => format!("Repository {project} registered; a new graph was created for it."),
        "reused" => {
            format!("Repository {project} registered against the project name's existing graph.")
        }
        "adopted" => format!(
            "Repository {project} registered; it adopted a pre-existing graph whose roots \
             differ from this checkout path - confirm that is intended."
        ),
        "provided" => format!("Repository {project} registered against the provided graph."),
        other => format!("Repository {project} registered (graph outcome: {other})."),
    }
}

/// Map a producer registration error into a typed [`ServiceError`].
#[must_use]
pub fn registration_producer_error(error: &ProducerError) -> ServiceError {
    match error {
        ProducerError::Rejected(status) if *status == StatusCode::CONFLICT => {
            ServiceError::conflict(
                "The producer refused the registration (HTTP 409): this key and branch are already \
                 registered under another tenant, or the project name collides with an existing \
                 graph on a different branch. Re-registering the same repository is not an error; \
                 a different branch or project name resolves the collision.",
            )
        }
        ProducerError::Rejected(status) if *status == StatusCode::TOO_MANY_REQUESTS => {
            ServiceError::unavailable(
                "The producer's admin API rate limit was reached (HTTP 429); wait a minute and \
                 try again.",
            )
        }
        _ if error.is_unavailable() => ServiceError::unavailable(error.message()),
        _ => ServiceError::bad_request(error.message()),
    }
}

fn map_registry_write_error(error: anyhow::Error, function: &str) -> ServiceError {
    if db::classify(&error) == Failure::InvalidInput {
        return ServiceError::bad_request(
            db::db_message(&error)
                .unwrap_or_else(|| "The catalog rejected a request value.".to_owned()),
        );
    }
    if is_sql_state(&error, "42501") {
        return ServiceError::forbidden(format!(
            "Registry changes need the writer connection to hold the pgokf_admin tier: \
             {function} is admin-only."
        ));
    }
    ServiceError::from(error)
}

impl CatalogService {
    /// List all bundles (including retired) with their `pg_cron` refresh schedules,
    /// degrading gracefully when `pg_cron` or the writer connection is unavailable.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] if listing bundles fails or schedule loading hits an unexpected error.
    pub async fn list_admin_bundles(&self) -> Result<AdminBundlesReport, ServiceError> {
        let bundles = self.db.admin_bundles().await?;
        let (schedules, cadence_note) = match &self.writer {
            Some(writer) => match writer.refresh_schedules().await {
                Ok(schedules) => (Some(schedules), None),
                Err(error) if is_sql_state(&error, "22023") || is_sql_state(&error, "42P01") => (
                    None,
                    Some(
                        "pg_cron is not installed in this database, so no refresh cadence can be \
                         read or set here (scheduled refresh needs pg_cron; see docs/operations.md)."
                            .to_owned(),
                    ),
                ),
                Err(error) if is_sql_state(&error, "42501") => (
                    None,
                    Some(
                        "The writer connection cannot execute pgokf.list_scheduled_refreshes, so \
                         the cadence column is unknown: the extension grants it to pgokf_reader \
                         (which the app's roles inherit), and a database admin can re-grant \
                         EXECUTE after a partial restore. Setting a cadence additionally needs \
                         the writer role to hold the pgokf_admin tier (pgokf.schedule_refresh is \
                         admin-only)."
                            .to_owned(),
                    ),
                ),
                Err(error) if is_sql_state(&error, "42883") => (
                    None,
                    Some(
                        "The installed pgokf extension predates the schedule read surface \
                         (pgokf.list_scheduled_refreshes), so the cadence column is unknown; \
                         upgrade the extension to read and set refresh cadences here."
                            .to_owned(),
                    ),
                ),
                Err(error)
                    if matches!(db::classify(&error), Failure::Busy | Failure::Timeout) =>
                {
                    (
                        None,
                        Some(
                            "The schedule read did not answer (the catalog is busy); the cadence \
                             column is unknown for now - reload to try again."
                                .to_owned(),
                        ),
                    )
                }
                Err(error) => return Err(ServiceError::from(error)),
            },
            None => (
                None,
                Some(
                    "Refresh cadences need the writer connection (OKF_PG_WRITER_URL); this server \
                     is read-only."
                        .to_owned(),
                ),
            ),
        };
        let by_bundle: HashMap<i64, String> = schedules
            .unwrap_or_default()
            .into_iter()
            .map(|s| (s.bundle_id, s.schedule))
            .collect();
        let cadence_known = cadence_note.is_none();
        let rows = bundles
            .into_iter()
            .map(|bundle| {
                let cadence = cadence_info(by_bundle.get(&bundle.id).map(String::as_str));
                AdminBundleWithSchedule { bundle, cadence }
            })
            .collect();
        Ok(AdminBundlesReport {
            bundles: rows,
            cadence_known,
            cadence_note,
        })
    }

    /// Refresh a bundle (directory/object-store refresh, or content bundle full rebuild under lock).
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::Unavailable`] without a writer, [`ServiceError::BadRequest`] when
    /// a content bundle cannot be rebuilt, or another [`ServiceError`].
    pub async fn refresh_bundle(&self, id: i64) -> Result<SyncOutcome, ServiceError> {
        let writer = self.writer()?;
        if matches!(self.db.bundle_source(id).await?, Some((kind, _)) if kind == "content") {
            let store = self
                .open_store(id)
                .await?
                .map_err(ServiceError::bad_request)?;
            self.ensure_store_sources(&store, writer).await?;
            return self.apply_change(writer, &store, Vec::new(), &[]).await;
        }
        let _one_at_a_time = self.rebuilds.lock().await;
        Ok(writer.refresh_bundle(id).await?)
    }

    /// Register a filesystem/object-store directory bundle.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::BadRequest`] if `path` is empty, [`ServiceError::Unavailable`]
    /// without a writer, or catalog errors.
    pub async fn register_directory_bundle(
        &self,
        path: &str,
        name: Option<&str>,
    ) -> Result<SyncOutcome, ServiceError> {
        let writer = self.writer()?;
        let path = path.trim();
        if path.is_empty() {
            return Err(ServiceError::bad_request("Give the bundle's path."));
        }
        let _one_at_a_time = self.rebuilds.lock().await;
        Ok(writer
            .register_bundle(path, name.and_then(non_empty).as_deref())
            .await?)
    }

    /// Create an empty or pre-populated content bundle by name.
    ///
    /// Every supplied document passes through the same validation and
    /// provenance pipeline as [`CatalogService::upload_documents`] (path
    /// confinement, `.md` / non-`SKILL.md` enforcement, [`MAX_UPLOAD_FILES`],
    /// `Document::parse`, `contribute_new(&who.actor(), &now)` stripping forged
    /// verifications, and `Document::validate`). Passing `files: []` creates an
    /// empty content bundle.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::BadRequest`] on invalid/duplicate bundle name or
    /// invalid document path/content, or [`ServiceError::Unavailable`] without a
    /// writer or `store_source`.
    pub async fn create_content_bundle(
        &self,
        who: &Principal,
        name: &str,
        files: Vec<BundleFile>,
    ) -> Result<SyncOutcome, ServiceError> {
        let writer = self.writer()?;
        self.ensure_sources(writer).await?;
        let name = validated_bundle_name(name)?;
        let prepared = prepare_content_bundle_files(&who.actor(), &files)?;
        self.create_bundle_with(writer, &name, prepared).await
    }

    /// Enable or disable a bundle.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::Unavailable`] without a writer or catalog errors.
    pub async fn set_bundle_enabled(&self, id: i64, enabled: bool) -> Result<(), ServiceError> {
        let writer = self.writer()?;
        Ok(writer.set_bundle_enabled(id, enabled).await?)
    }

    /// Retire or unretire a bundle.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::Unavailable`] without a writer or catalog errors.
    pub async fn retire_bundle(&self, id: i64, retire: bool) -> Result<(), ServiceError> {
        let writer = self.writer()?;
        Ok(writer.retire_bundle(id, retire).await?)
    }

    /// Unregister a bundle.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::Unavailable`] without a writer or catalog errors.
    pub async fn unregister_bundle(&self, id: i64) -> Result<(), ServiceError> {
        let writer = self.writer()?;
        Ok(writer.unregister_bundle(id).await?)
    }

    /// Schedule or remove a bundle's `pg_cron` refresh cadence.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::BadRequest`] on invalid cadence or DB rejection,
    /// [`ServiceError::Forbidden`] on missing `pgokf_admin` grant, or [`ServiceError::Unavailable`].
    pub async fn set_bundle_cadence(
        &self,
        bundle_id: i64,
        cadence: &str,
        custom_cron: &str,
    ) -> Result<String, ServiceError> {
        let writer = self.writer()?;
        let schedule = resolve_cadence(cadence, custom_cron)?;
        let result = match &schedule {
            Some(schedule) => writer
                .schedule_refresh(bundle_id, schedule)
                .await
                .map(|job| {
                    format!(
                        "Bundle {bundle_id} now refreshes {} (job {job}). A refresh re-reads the \
                         source; it does not attest freshness.",
                        cadence_info(Some(schedule)).label
                    )
                }),
            None => writer.unschedule_refresh(bundle_id).await.map(|removed| {
                if removed {
                    format!(
                        "Bundle {bundle_id} no longer refreshes on a schedule; the job was removed."
                    )
                } else {
                    format!("Bundle {bundle_id} had no scheduled refresh.")
                }
            }),
        };
        match result {
            Ok(notice) => Ok(notice),
            Err(error) if db::classify(&error) == Failure::InvalidInput => {
                Err(ServiceError::bad_request(
                    db::db_message(&error)
                        .unwrap_or_else(|| "The catalog rejected the cadence.".to_owned()),
                ))
            }
            Err(error) if is_sql_state(&error, "42501") => Err(ServiceError::forbidden(
                "Scheduling a refresh needs the writer connection to hold the pgokf_admin tier: \
                 pgokf.schedule_refresh is admin-only.",
            )),
            Err(error) => Err(ServiceError::from(error)),
        }
    }

    /// List MCP bearer tokens for this instance's tenant.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::Unavailable`] when MCP tokens are not configured or DB errors.
    pub async fn list_mcp_tokens(&self) -> Result<Vec<McpToken>, ServiceError> {
        let tokens = self.mcp_tokens_store()?;
        Ok(tokens.list().await?)
    }

    /// Mint a new MCP bearer token (returning the plaintext token once alongside its record).
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::BadRequest`] on invalid role/name, [`ServiceError::Conflict`]
    /// if the name already exists, or [`ServiceError::Unavailable`] when unconfigured.
    pub async fn mint_mcp_token(
        &self,
        name: &str,
        role_str: &str,
        by: &Principal,
    ) -> Result<(String, McpToken), ServiceError> {
        let tokens = self.mcp_tokens_store()?;
        let name = name.trim();
        let role = McpRole::parse(role_str).ok_or_else(|| {
            ServiceError::bad_request("Choose a role: reader, builder, writer, or admin.")
        })?;
        if valid_token_name(name).is_err() {
            return Err(ServiceError::bad_request(
                "Name the token: letters, digits, and . _ - @ + (at most 128).",
            ));
        }
        match tokens.mint(name, role, &by.subject).await? {
            Minted::Token { token, record } => {
                eprintln!(
                    "pgokf-service: {} minted MCP token {name} ({role})",
                    by.actor()
                );
                Ok((token, record))
            }
            Minted::NameTaken => Err(ServiceError::conflict(format!(
                "A token named {name} already exists; revoke it first, or choose another name."
            ))),
            Minted::InvalidName(why) => Err(ServiceError::bad_request(why)),
        }
    }

    /// Revoke an MCP bearer token by name.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::BadRequest`] on invalid name, [`ServiceError::NotFound`] when
    /// no token with that name exists, or [`ServiceError::Unavailable`] when unconfigured.
    pub async fn revoke_mcp_token(&self, name: &str, by: &Principal) -> Result<(), ServiceError> {
        let tokens = self.mcp_tokens_store()?;
        let name = name.trim();
        if valid_token_name(name).is_err() {
            return Err(ServiceError::bad_request("Name the token to revoke."));
        }
        if !tokens.revoke(name).await? {
            return Err(ServiceError::not_found(&format!("MCP token {name}")));
        }
        eprintln!("pgokf-service: {} revoked MCP token {name}", by.actor());
        Ok(())
    }

    /// Fetch visible code-registry rows (honoring the test seam under `test-support`).
    ///
    /// # Errors
    ///
    /// Returns the raw [`anyhow::Error`] so callers can inspect `SQLSTATE` for graceful degradation.
    pub async fn raw_registry_repositories(&self) -> anyhow::Result<Vec<RegistryRepository>> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(rows) = &self.registry_rows {
            return Ok(rows.clone());
        }
        self.db.registry_repositories().await
    }

    /// Check whether `id` names a registry repository visible to this session's tenant.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] on catalog read failures.
    pub async fn registry_repository_visible(&self, id: &str) -> Result<bool, ServiceError> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(visible) = self.registry_visible {
            return Ok(visible);
        }
        Ok(self.db.registry_repository_visible(id).await?)
    }

    /// List tenant-scoped code-registry repositories paired with producer credential state.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] on unexpected database faults.
    pub async fn list_registry(&self) -> Result<AdminRegistryReport, ServiceError> {
        let (repos, registry_note) = match self.raw_registry_repositories().await {
            Ok(repos) => (repos, None),
            Err(error) if is_sql_state(&error, "42P01") => (
                Vec::new(),
                Some(
                    "This database holds no repository registry (the producer service's \
                     ast_graph.repository_registry is not present), so there is nothing to \
                     configure here."
                        .to_owned(),
                ),
            ),
            Err(error) if is_sql_state(&error, "42501") => (
                Vec::new(),
                Some(
                    "The reader connection cannot see the registry: the extension grants its \
                     listable columns to pgokf_reader (with USAGE on the ast_graph schema) where \
                     the producer's table exists; a database admin can re-grant SELECT after a \
                     partial restore."
                        .to_owned(),
                ),
            ),
            Err(error) if matches!(db::classify(&error), Failure::Busy | Failure::Timeout) => (
                Vec::new(),
                Some(
                    "The registry read did not answer (the catalog is busy); reload to try again."
                        .to_owned(),
                ),
            ),
            Err(error) => return Err(ServiceError::from(error)),
        };
        let registry_known = registry_note.is_none();
        let producer_configured = self.producer.is_some();
        let mut credentials_known = true;
        let mut credential_note = None;
        let mut rows = Vec::with_capacity(repos.len());
        for repo in repos {
            let credential = match self.producer.as_ref() {
                _ if !credentials_known => RepositoryCredentialState::Unknown,
                Some(producer) => match producer.credential(&repo.id).await {
                    Ok(Some(info)) => RepositoryCredentialState::Configured { info },
                    Ok(None) => RepositoryCredentialState::Anonymous,
                    Err(ProducerError::Unavailable) => {
                        credentials_known = false;
                        credential_note = Some(
                            "The producer admin API did not answer, so the credential column is \
                             unknown - reload to try again. The registry itself (read from the \
                             database) is unaffected."
                                .to_owned(),
                        );
                        RepositoryCredentialState::Unknown
                    }
                    Err(_) => RepositoryCredentialState::Unknown,
                },
                None => RepositoryCredentialState::Unknown,
            };
            rows.push(AdminRegistryRow { repo, credential });
        }
        if !producer_configured && registry_known {
            credential_note = Some(
                "Credential controls need the producer admin API (OKF_PRODUCER_ADMIN_URL and \
                 OKF_PRODUCER_ADMIN_TOKEN together); without them a repository's credential state \
                 reads as unknown here."
                    .to_owned(),
            );
        }
        Ok(AdminRegistryReport {
            rows,
            registry_known,
            registry_note,
            writable: self.writer.is_some(),
            producer_configured,
            credentials_known: credentials_known && producer_configured,
            credential_note,
        })
    }

    /// Load one tenant-scoped repository detail including producer credential and checkout path.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::NotFound`] if the repository does not exist or belongs to another tenant.
    pub async fn registry_detail(
        &self,
        id: &str,
    ) -> Result<AdminRepositoryDetailReport, ServiceError> {
        let repos = self.raw_registry_repositories().await?;
        let Some(repo) = repos.into_iter().find(|r| r.id == id) else {
            return Err(ServiceError::not_found("This repository"));
        };
        let producer_configured = self.producer.is_some();
        let mut credentials_known = true;
        let mut credential_note = None;
        let credential = match self.producer.as_ref() {
            Some(producer) => match producer.credential(id).await {
                Ok(Some(info)) => RepositoryCredentialState::Configured { info },
                Ok(None) => RepositoryCredentialState::Anonymous,
                Err(ProducerError::Unavailable) => {
                    credentials_known = false;
                    credential_note = Some(
                        "The producer admin API did not answer, so the credential state and the \
                         checkout path are unknown - reload to try again. The registry row itself \
                         (read from the database) is unaffected."
                            .to_owned(),
                    );
                    RepositoryCredentialState::Unknown
                }
                Err(_) => RepositoryCredentialState::Unknown,
            },
            None => RepositoryCredentialState::Unknown,
        };
        let checkout_path = match self.producer.as_ref() {
            Some(producer) if credentials_known => match producer.repository(id).await {
                Ok(Some(detail)) => Some(detail.checkout_path),
                Ok(None) | Err(_) => None,
            },
            _ => None,
        };
        if !producer_configured {
            credential_note = Some(
                "Credential management needs the producer admin API (OKF_PRODUCER_ADMIN_URL and \
                 OKF_PRODUCER_ADMIN_TOKEN together); without them the credential state and the \
                 checkout path read as unknown here."
                    .to_owned(),
            );
        }
        Ok(AdminRepositoryDetailReport {
            repo,
            credential,
            checkout_path,
            producer_configured,
            credentials_known: credentials_known && producer_configured,
            credential_note,
        })
    }

    /// Register a repository (and optional first credential) through the producer admin API.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::BadRequest`] on invalid input, [`ServiceError::Conflict`] on
    /// producer 409, or [`ServiceError::Unavailable`] when the producer is unconfigured/down.
    pub async fn register_repository(
        &self,
        who: &Principal,
        req: &RegisterRepositoryRequest,
    ) -> Result<RegisterRepositoryOutcome, ServiceError> {
        let producer = self.producer_admin()?;
        let remote = req.remote.trim();
        if let Some(why) = registration_remote_error(remote) {
            return Err(ServiceError::bad_request(why));
        }
        let branch = non_empty(&req.branch).unwrap_or_else(|| "main".to_owned());
        if branch.chars().count() > MAX_BRANCH {
            return Err(ServiceError::bad_request(
                "The branch name must be at most 255 characters.",
            ));
        }
        let project = req.project.trim();
        if project.is_empty() || project.chars().count() > MAX_PROJECT_NAME {
            return Err(ServiceError::bad_request(
                "Give the project name (at most 255 characters).",
            ));
        }
        let checkout_path = req.checkout_path.trim();
        if checkout_path.is_empty() || checkout_path.chars().count() > MAX_CHECKOUT_PATH {
            return Err(ServiceError::bad_request(
                "Give the checkout path - where the producer stages its worktree (at most 1024 \
                 characters).",
            ));
        }
        let Some(key) = derive_repository_key(remote) else {
            return Err(ServiceError::bad_request(
                "Could not derive a registry key from that remote URL.",
            ));
        };
        let label = req.credential_label.trim();
        let kind = req.credential_kind.trim();
        let credential = if label.is_empty() && kind.is_empty() && req.credential_secret.is_empty()
        {
            None
        } else {
            check_credential(label, kind, &req.credential_secret)
                .map_err(ServiceError::bad_request)?;
            Some((label, kind, req.credential_secret.as_str()))
        };

        let receipt = producer
            .register(
                remote,
                &key,
                &branch,
                checkout_path,
                project,
                self.tenant.as_deref(),
            )
            .await
            .map_err(|err| registration_producer_error(&err))?;
        eprintln!(
            "pgokf-service: {} registered registry repository {} ({key}, {branch}, graph {})",
            who.actor(),
            receipt.repository_id,
            receipt.graph_outcome
        );
        let mut notice = graph_outcome_notice(&receipt, project);
        let mut credential_warning = None;
        if let Some((label, kind, secret)) = credential {
            if receipt.already_registered {
                notice = format!(
                    "{notice} Existing fetch credentials were left unchanged; update or rotate \
                     credentials explicitly from this repository's page."
                );
            } else {
                match producer
                    .set_credential(&receipt.repository_id, label, kind, secret)
                    .await
                {
                    Ok(()) => {
                        eprintln!(
                            "pgokf-service: {} set a {kind} credential ({label}) on registry repository {}",
                            who.actor(),
                            receipt.repository_id
                        );
                        notice = format!(
                            "{notice} The credential {label} ({kind}) is set, so the first reconcile \
                             is already authenticated."
                        );
                    }
                    Err(error) => {
                        credential_warning = Some(format!(
                            "Repository {project} registered (id {}), but setting its credential \
                             failed: {} Set it from the repository's page.",
                            receipt.repository_id,
                            error.message()
                        ));
                    }
                }
            }
        }
        Ok(RegisterRepositoryOutcome {
            receipt,
            notice,
            credential_warning,
        })
    }

    /// Pause or resume a registered repository.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::Unavailable`] without a writer, [`ServiceError::BadRequest`] on
    /// rejected id, or [`ServiceError::Forbidden`] on missing `pgokf_admin` tier.
    pub async fn set_repository_paused(
        &self,
        who: &Principal,
        id: &str,
        paused: bool,
    ) -> Result<String, ServiceError> {
        let writer = self.writer()?;
        let id = id.trim();
        if id.is_empty() {
            return Err(ServiceError::bad_request("Choose a repository."));
        }
        let status = if paused { "paused" } else { "active" };
        writer
            .registry_set_status(id, status)
            .await
            .map_err(|err| map_registry_write_error(err, "pgokf.registry_set_status"))?;
        eprintln!(
            "pgokf-service: {} {status} registry repository {id}",
            who.actor()
        );
        Ok(format!(
            "Repository {id} {}.",
            if paused { "paused" } else { "resumed" }
        ))
    }

    /// Update a registered repository's poll interval (validated to `5..=86400` seconds).
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::BadRequest`] on out-of-range interval or unknown id,
    /// [`ServiceError::Unavailable`] without a writer, or [`ServiceError::Forbidden`].
    pub async fn set_repository_poll_interval(
        &self,
        who: &Principal,
        id: &str,
        seconds: i32,
    ) -> Result<String, ServiceError> {
        let writer = self.writer()?;
        let id = id.trim();
        if id.is_empty() {
            return Err(ServiceError::bad_request("Choose a repository."));
        }
        if !(MIN_POLL_SECONDS..=MAX_POLL_SECONDS).contains(&seconds) {
            return Err(ServiceError::bad_request(format!(
                "The poll interval must be a number of seconds between {MIN_POLL_SECONDS} and \
                 {MAX_POLL_SECONDS}."
            )));
        }
        writer
            .registry_set_poll_interval(id, seconds)
            .await
            .map_err(|err| map_registry_write_error(err, "pgokf.registry_set_poll_interval"))?;
        eprintln!(
            "pgokf-service: {} set the poll interval of registry repository {id} to {seconds}s",
            who.actor()
        );
        Ok(format!(
            "Repository {id} now polls every {seconds} seconds."
        ))
    }

    /// Set a repository's fetch credential after verifying tenant visibility.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::NotFound`] if the repository is not visible to this tenant,
    /// [`ServiceError::BadRequest`] on invalid credential fields, or [`ServiceError::Unavailable`].
    pub async fn set_repository_credential(
        &self,
        who: &Principal,
        id: &str,
        label: &str,
        kind: &str,
        secret: &str,
    ) -> Result<String, ServiceError> {
        let producer = self.producer_admin()?;
        let id = id.trim();
        if id.is_empty() {
            return Err(ServiceError::bad_request("Choose a repository."));
        }
        if !self.registry_repository_visible(id).await? {
            return Err(ServiceError::not_found("This repository"));
        }
        let label = label.trim();
        let kind = kind.trim();
        check_credential(label, kind, secret).map_err(ServiceError::bad_request)?;
        producer
            .set_credential(id, label, kind, secret)
            .await
            .map_err(|err| {
                if err.is_unavailable() {
                    ServiceError::unavailable(err.message())
                } else {
                    ServiceError::bad_request(err.message())
                }
            })?;
        eprintln!(
            "pgokf-service: {} set a {kind} credential ({label}) on registry repository {id}",
            who.actor()
        );
        Ok(format!(
            "Credential {label} ({kind}) is set for repository {id}; only its last four \
             characters are ever shown."
        ))
    }

    /// Remove a repository's fetch credential after verifying tenant visibility.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::NotFound`] if not visible to this tenant or [`ServiceError::Unavailable`].
    pub async fn remove_repository_credential(
        &self,
        who: &Principal,
        id: &str,
    ) -> Result<String, ServiceError> {
        let producer = self.producer_admin()?;
        let id = id.trim();
        if id.is_empty() {
            return Err(ServiceError::bad_request("Choose a repository."));
        }
        if !self.registry_repository_visible(id).await? {
            return Err(ServiceError::not_found("This repository"));
        }
        producer.remove_credential(id).await.map_err(|err| {
            if err.is_unavailable() {
                ServiceError::unavailable(err.message())
            } else {
                ServiceError::bad_request(err.message())
            }
        })?;
        eprintln!(
            "pgokf-service: {} removed the credential of registry repository {id}",
            who.actor()
        );
        Ok(format!(
            "Repository {id} has no credential now; it fetches anonymously."
        ))
    }

    /// Load catalog policy config JSON and embedding sync status.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] on catalog read failures.
    pub async fn admin_settings(&self) -> Result<AdminSettingsReport, ServiceError> {
        let config = self.db.config().await?;
        Ok(AdminSettingsReport {
            config,
            embed_sync_enabled: self.embed_sync_trigger.is_some(),
        })
    }

    /// Trigger an on-demand embedding sync reconciliation pass.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::BadRequest`] when embedding sync is not configured.
    pub fn trigger_embed_sync(&self, who: &Principal) -> Result<(), ServiceError> {
        let Some(trigger) = self.embed_sync_trigger.as_ref() else {
            return Err(ServiceError::bad_request(
                "On-demand embedding sync requires OKF_EMBED_LISTEN_CHANNEL, OKF_EMBED_ENDPOINT, \
                 OKF_EMBED_MODEL, and OKF_PG_WRITER_URL.",
            ));
        };
        trigger.notify_one();
        eprintln!(
            "pgokf-service: {} triggered an on-demand embedding sync",
            who.actor()
        );
        Ok(())
    }
}
