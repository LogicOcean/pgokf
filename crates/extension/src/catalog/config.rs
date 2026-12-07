// SPDX-License-Identifier: AGPL-3.0-only
//! Durable catalog configuration surface (`allowed_roots` and friends).
//!
//! This module owns the cluster-persistent policy that governs bundle
//! registration and sync behavior. It is deliberately separate from the
//! per-session resource ceilings in [`crate::guc`]: the GUCs are hard safety
//! limits set only in `postgresql.conf`, while the values here are catalog
//! policy an administrator manages through SQL and that survives restarts.
//!
//! # Storage
//!
//! Configuration lives in a single row of `pgokf_private.config` (a schema
//! bootstrap already created and hardened to administrators only). The table
//! is modeled with one typed column per setting and a boolean singleton
//! primary key so exactly one policy row can ever exist. No role is granted
//! direct DML on the table; every read and write flows through the
//! `SECURITY DEFINER` functions below, which authorize the caller first.
//!
//! # Admin API
//!
//! `pgokf.set_config(key, value)` and `pgokf.reset_config(key)` are the
//! admin-only mutators. The setter is intentionally `jsonb`-in rather than a
//! family of typed overloads: a single polymorphic entry point keeps the SQL
//! surface small while still letting each key carry its natural shape - a
//! `jsonb` array of strings for `allowed_roots`/`default_exclude`, a boolean
//! for `default_strict`/`store_source`, an integer for
//! `sync_log_retention_days`, and a string for `default_text_search_config`,
//! `search_backend`, `bm25_provider` (`auto`/`pg_textsearch`/`pg_search`),
//! a boolean for `require_tenant` (deny an unscoped session instead of the
//! see-all default),
//! `notify_channel` (a `LISTEN`/`NOTIFY` channel, or empty to disable),
//! `okf_version_policy` (`warn`/`reject`), and `change_event_retention_days`
//! (retention of acknowledged outbox events; unacknowledged events are never
//! pruned). The embedding contract keys - `embedding_dim` (an integer),
//! `embedding_model` and `embedding_contract` (optional pins, empty =
//! unpinned) - additionally drive stale-embedding invalidation: changing any
//! of them marks every bundle holding embedding rows stale
//! (`embedding_contract_changed`) in the same transaction, before new vectors
//! are queued. Every value is
//! validated and coerced per key (`coerce`); an unknown key or a value of the
//! wrong shape or domain is rejected with SQLSTATE `22023`. `pgokf.get_config()`
//! is a reader-level projection returning the effective policy as `jsonb`.
//!
//! # Enforcement seam
//!
//! [`allowed_roots`] reads the configured roots via SPI, and
//! [`enforce_allowed_roots`] is the seam the sync engine calls during bundle
//! registration: when roots are configured, a candidate path must resolve
//! inside one of them (symlink-escape-safe containment via
//! [`crate::security::canonicalize_contained_path`]); when none are
//! configured the interim policy documented in [`crate::catalog::sync`]
//! applies unchanged.

use std::path::{Path, PathBuf};

use pgrx::Spi;

use crate::catalog::spi_read;
use crate::errors::CatalogError;
use crate::security;

/// The durable configuration keys settable through `pgokf.set_config`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigKey {
    /// Absolute directory roots that bundle paths must resolve inside.
    AllowedRoots,
    /// Default text-search configuration used when weighting concept bodies.
    DefaultTextSearchConfig,
    /// Whether sync rejects malformed files instead of skipping them.
    DefaultStrict,
    /// Retention window, in days, for sync-log history.
    SyncLogRetentionDays,
    /// Default bundle-relative glob patterns excluded from discovery.
    DefaultExclude,
    /// Whether sync stores each concept's verbatim source bytes in Postgres.
    StoreSource,
    /// Ranked-search execution backend (`native` FTS or optional `bm25`).
    SearchBackend,
    /// `LISTEN`/`NOTIFY` channel a successful sync announces on; empty disables.
    NotifyChannel,
    /// How sync treats a declared-but-unsupported bundle `okf_version`
    /// (`warn` or `reject`).
    OkfVersionPolicy,
    /// Expected dimension of caller-supplied concept embeddings; governs the
    /// `set_concept_embedding` length check and the `rebuild_embedding_index`
    /// HNSW index typmod.
    EmbeddingDim,
    /// Optional pin on the embedding model a stored vector must carry to rank
    /// semantically; empty (the default) accepts any non-NULL model.
    EmbeddingModel,
    /// Optional pin on the render-contract identity a stored vector must carry
    /// to rank semantically; empty (the default) accepts any non-NULL contract.
    EmbeddingContract,
    /// Whether sync records an append-only SCD-2 version trail of each concept
    /// into `pgokf.concept_history` (opt-in; off by default for zero storage /
    /// behavior change).
    TrackHistory,
    /// Retention window, in days, for closed `pgokf.concept_history` versions;
    /// `0` keeps history indefinitely.
    HistoryRetentionDays,
    Bm25Provider,
    /// Whether a session must set `pgokf.tenant` to see or write anything
    /// (`true`), or an unset session is cross-tenant (`false`, the default).
    RequireTenant,
    /// Retention window, in days, for acknowledged `pgokf.catalog_change_event`
    /// rows; unacknowledged events are never pruned.
    ChangeEventRetentionDays,
}

impl ConfigKey {
    /// The canonical wire name of the key, as accepted by `set_config`.
    const fn as_str(self) -> &'static str {
        match self {
            Self::AllowedRoots => "allowed_roots",
            Self::DefaultTextSearchConfig => "default_text_search_config",
            Self::DefaultStrict => "default_strict",
            Self::SyncLogRetentionDays => "sync_log_retention_days",
            Self::DefaultExclude => "default_exclude",
            Self::StoreSource => "store_source",
            Self::SearchBackend => "search_backend",
            Self::NotifyChannel => "notify_channel",
            Self::OkfVersionPolicy => "okf_version_policy",
            Self::EmbeddingDim => "embedding_dim",
            Self::EmbeddingModel => "embedding_model",
            Self::EmbeddingContract => "embedding_contract",
            Self::TrackHistory => "track_history",
            Self::HistoryRetentionDays => "history_retention_days",
            Self::Bm25Provider => "bm25_provider",
            Self::RequireTenant => "require_tenant",
            Self::ChangeEventRetentionDays => "change_event_retention_days",
        }
    }

    /// Parse a caller-supplied key, rejecting unknown keys with SQLSTATE
    /// `22023`.
    fn parse(key: &str) -> Result<Self, CatalogError> {
        match key {
            "allowed_roots" => Ok(Self::AllowedRoots),
            "default_text_search_config" => Ok(Self::DefaultTextSearchConfig),
            "default_strict" => Ok(Self::DefaultStrict),
            "sync_log_retention_days" => Ok(Self::SyncLogRetentionDays),
            "default_exclude" => Ok(Self::DefaultExclude),
            "store_source" => Ok(Self::StoreSource),
            "search_backend" => Ok(Self::SearchBackend),
            "notify_channel" => Ok(Self::NotifyChannel),
            "okf_version_policy" => Ok(Self::OkfVersionPolicy),
            "embedding_dim" => Ok(Self::EmbeddingDim),
            "embedding_model" => Ok(Self::EmbeddingModel),
            "embedding_contract" => Ok(Self::EmbeddingContract),
            "track_history" => Ok(Self::TrackHistory),
            "history_retention_days" => Ok(Self::HistoryRetentionDays),
            "bm25_provider" => Ok(Self::Bm25Provider),
            "require_tenant" => Ok(Self::RequireTenant),
            "change_event_retention_days" => Ok(Self::ChangeEventRetentionDays),
            other => Err(CatalogError::invalid_parameter(
                format!("unknown configuration key: {other}"),
                Path::new(""),
            )),
        }
    }
}

/// A per-key value that has passed validation and is ready to persist.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ConfigValue {
    AllowedRoots(Vec<String>),
    DefaultTextSearchConfig(String),
    DefaultStrict(bool),
    SyncLogRetentionDays(i32),
    DefaultExclude(Vec<String>),
    StoreSource(bool),
    SearchBackend(String),
    NotifyChannel(String),
    OkfVersionPolicy(String),
    EmbeddingDim(i32),
    EmbeddingModel(String),
    EmbeddingContract(String),
    TrackHistory(bool),
    HistoryRetentionDays(i32),
    Bm25Provider(String),
    RequireTenant(bool),
    ChangeEventRetentionDays(i32),
}

/// The two accepted values of the `okf_version_policy` key.
const OKF_VERSION_POLICY_WARN: &str = "warn";
const OKF_VERSION_POLICY_REJECT: &str = "reject";

/// Longest accepted `notify_channel` identifier. A `PostgreSQL` identifier is
/// capped at 63 bytes (`NAMEDATALEN - 1`); a channel name is validated to the
/// same bound so it names a legal, un-truncated `LISTEN`/`NOTIFY` channel.
const MAX_NOTIFY_CHANNEL_LEN: usize = 63;

/// Inclusive bounds accepted for `embedding_dim`. The upper bound is pgvector's
/// hard `vector` dimension ceiling (16000); embeddings up to that dimension can
/// be stored and searched exactly, while `rebuild_embedding_index` only builds
/// an HNSW index up to pgvector's index limit (2000 dims) and emits a NOTICE
/// above it (semantic search then falls back to an exact scan).
const MIN_EMBEDDING_DIM: i64 = 1;
const MAX_EMBEDDING_DIM: i64 = 16_000;

fn spi_error(context: &str, error: &pgrx::spi::Error) -> CatalogError {
    CatalogError::internal(format!("{context}: {error}"), Path::new(""))
}

/// Build the `22023` error raised when a value has the wrong JSON shape.
fn type_error(key: ConfigKey, expected: &str) -> CatalogError {
    CatalogError::invalid_parameter(
        format!("configuration key {} expects {expected}", key.as_str()),
        Path::new(""),
    )
}

/// Validate `allowed_roots` entries: each must be an absolute, traversal-free
/// path (reusing the shared path-syntax policy).
fn validate_allowed_roots(roots: &[String]) -> Result<(), CatalogError> {
    for root in roots {
        security::validate_path_syntax(Path::new(root), Path::new(""))?;
    }
    Ok(())
}

/// Validate `default_exclude` glob patterns: non-empty and NUL-free.
fn validate_exclude_patterns(patterns: &[String]) -> Result<(), CatalogError> {
    for pattern in patterns {
        if pattern.is_empty() {
            return Err(CatalogError::invalid_parameter(
                "default_exclude patterns must not be empty",
                Path::new(""),
            ));
        }
        if pattern.contains('\0') {
            return Err(CatalogError::invalid_parameter(
                "default_exclude patterns must not contain NUL bytes",
                Path::new(""),
            ));
        }
    }
    Ok(())
}

/// Hard upper bound on retention windows (100 years). Larger values cause
/// `now() - make_interval(days => N)` to underflow `PostgreSQL`'s `timestamptz`
/// floor (`4713 BC`) and brick every subsequent sync and audited read.
const MAX_RETENTION_DAYS: i64 = 36_500;

/// Validate a non-negative retention-days value under `key_name`: it must be
/// `0..=36_500` so `make_interval(days => ...)` can never underflow `timestamptz`.
///
/// Shared by `sync_log_retention_days` and `history_retention_days` so both keys
/// enforce the identical domain while carrying their own name in the error text.
fn validate_nonneg_days(days: i64, key_name: &str) -> Result<i32, CatalogError> {
    if days < 0 {
        return Err(CatalogError::invalid_parameter(
            format!("{key_name} must be greater than or equal to 0"),
            Path::new(""),
        ));
    }
    if days > MAX_RETENTION_DAYS {
        return Err(CatalogError::invalid_parameter(
            format!("{key_name} must be at most {MAX_RETENTION_DAYS} days, got {days}"),
            Path::new(""),
        ));
    }
    i32::try_from(days).map_err(|_| {
        CatalogError::invalid_parameter(
            format!("{key_name} is out of range: {days}"),
            Path::new(""),
        )
    })
}

/// Validate `sync_log_retention_days`: non-negative and representable as the
/// `integer` column that stores it.
fn validate_retention_days(days: i64) -> Result<i32, CatalogError> {
    validate_nonneg_days(days, "sync_log_retention_days")
}

/// Validate the structural shape of `default_text_search_config`. Existence of
/// the configuration is checked separately against `pg_catalog.pg_ts_config`.
fn validate_text_search_config_name(name: &str) -> Result<(), CatalogError> {
    if name.trim().is_empty() {
        return Err(CatalogError::invalid_parameter(
            "default_text_search_config must not be empty",
            Path::new(""),
        ));
    }
    if name.matches('.').count() > 1 {
        return Err(CatalogError::invalid_parameter(
            format!("default_text_search_config must be `config` or `schema.config`, got {name}"),
            Path::new(""),
        ));
    }
    Ok(())
}

/// Validate `search_backend`: it must name one of the supported ranked-search
/// backends (`native` or `bm25`), matched by the shared registry in
/// [`crate::catalog::search_backend`] so the accepted set never drifts from the
/// backends the dispatcher can actually construct.
fn validate_search_backend(name: &str) -> Result<(), CatalogError> {
    if crate::catalog::search_backend::is_supported(name) {
        Ok(())
    } else {
        Err(CatalogError::invalid_parameter(
            format!(
                "search_backend must be one of {}, got {name}",
                crate::catalog::search_backend::supported_display()
            ),
            Path::new(""),
        ))
    }
}

/// Validate `bm25_provider`: `auto`, `pg_search`, or `pg_textsearch`, matched
/// by the shared registry in [`crate::catalog::search_backend`].
fn validate_bm25_provider(name: &str) -> Result<(), CatalogError> {
    if crate::catalog::search_backend::is_supported_provider(name) {
        Ok(())
    } else {
        Err(CatalogError::invalid_parameter(
            format!(
                "bm25_provider must be one of {}, got {name}",
                crate::catalog::search_backend::supported_providers_display()
            ),
            Path::new(""),
        ))
    }
}

/// Validate `notify_channel`: either empty (the disabled default) or a safe
/// `LISTEN`/`NOTIFY` channel identifier.
///
/// A non-empty value must be a conservative SQL identifier - a leading letter
/// or underscore followed by letters, digits, or underscores, no longer than
/// [`MAX_NOTIFY_CHANNEL_LEN`] bytes. The value is always bound as a parameter to
/// `pg_notify` (never interpolated), so this validation is defense in depth
/// against a surprising channel name rather than the sole injection barrier.
fn validate_notify_channel(channel: &str) -> Result<(), CatalogError> {
    if channel.is_empty() {
        return Ok(());
    }
    if channel.len() > MAX_NOTIFY_CHANNEL_LEN {
        return Err(CatalogError::invalid_parameter(
            format!(
                "notify_channel must be at most {MAX_NOTIFY_CHANNEL_LEN} bytes, got {}",
                channel.len()
            ),
            Path::new(""),
        ));
    }
    let mut characters = channel.chars();
    let valid_start = characters
        .next()
        .is_some_and(|first| first == '_' || first.is_ascii_alphabetic());
    let valid_rest =
        characters.all(|character| character == '_' || character.is_ascii_alphanumeric());
    if valid_start && valid_rest {
        Ok(())
    } else {
        Err(CatalogError::invalid_parameter(
            format!(
                "notify_channel must be a safe identifier \
                 (letters, digits, underscore; leading letter or underscore), got {channel}"
            ),
            Path::new(""),
        ))
    }
}

/// Validate `okf_version_policy`: it must be `warn` or `reject`.
fn validate_okf_version_policy(policy: &str) -> Result<(), CatalogError> {
    if matches!(policy, OKF_VERSION_POLICY_WARN | OKF_VERSION_POLICY_REJECT) {
        Ok(())
    } else {
        Err(CatalogError::invalid_parameter(
            format!(
                "okf_version_policy must be one of '{OKF_VERSION_POLICY_WARN}', \
                 '{OKF_VERSION_POLICY_REJECT}', got {policy}"
            ),
            Path::new(""),
        ))
    }
}

/// Validate `embedding_dim`: an integer within [`MIN_EMBEDDING_DIM`]..=
/// [`MAX_EMBEDDING_DIM`], representable as the `integer` column that stores it.
fn validate_embedding_dim(dim: i64) -> Result<i32, CatalogError> {
    if !(MIN_EMBEDDING_DIM..=MAX_EMBEDDING_DIM).contains(&dim) {
        return Err(CatalogError::invalid_parameter(
            format!(
                "embedding_dim must be between {MIN_EMBEDDING_DIM} and {MAX_EMBEDDING_DIM}, got {dim}"
            ),
            Path::new(""),
        ));
    }
    // The bounds already fit an i32, so this conversion cannot fail.
    i32::try_from(dim).map_err(|_| {
        CatalogError::invalid_parameter(
            format!("embedding_dim is out of range: {dim}"),
            Path::new(""),
        )
    })
}

/// Longest accepted `embedding_model` / `embedding_contract` label. These are
/// opaque identity strings compared for equality only; a generous bound keeps
/// the config row narrow without constraining real model or contract names.
const MAX_EMBEDDING_LABEL_LEN: usize = 200;

/// Validate an `embedding_model` / `embedding_contract` pin: empty (the
/// unpinned default) or a non-blank label of at most
/// [`MAX_EMBEDDING_LABEL_LEN`] bytes with no NUL.
fn validate_embedding_label(label: &str, key_name: &str) -> Result<(), CatalogError> {
    if label.is_empty() {
        return Ok(());
    }
    if label.trim().is_empty() {
        return Err(CatalogError::invalid_parameter(
            format!("{key_name} must not be blank (use the empty string to leave it unpinned)"),
            Path::new(""),
        ));
    }
    if label.len() > MAX_EMBEDDING_LABEL_LEN {
        return Err(CatalogError::invalid_parameter(
            format!(
                "{key_name} must be at most {MAX_EMBEDDING_LABEL_LEN} bytes, got {}",
                label.len()
            ),
            Path::new(""),
        ));
    }
    if label.contains('\0') {
        return Err(CatalogError::invalid_parameter(
            format!("{key_name} must not contain NUL bytes"),
            Path::new(""),
        ));
    }
    Ok(())
}

/// Coerce the `embedding_dim` integer key.
fn coerce_embedding_dim(value: pgrx::JsonB, key: ConfigKey) -> Result<ConfigValue, CatalogError> {
    let json = value.0;
    let raw = json.as_i64().ok_or_else(|| type_error(key, "an integer"))?;
    Ok(ConfigValue::EmbeddingDim(validate_embedding_dim(raw)?))
}

/// Read a `jsonb` value as an array of strings, or the shared shape error for
/// `key`. Consumes the wrapper (moving out its inner value) and never names
/// `serde_json`: shape inspection goes through the inherent accessors.
fn json_string_array(value: pgrx::JsonB, key: ConfigKey) -> Result<Vec<String>, CatalogError> {
    let json = value.0;
    let array = json
        .as_array()
        .ok_or_else(|| type_error(key, "an array of strings"))?;
    let mut out = Vec::with_capacity(array.len());
    for element in array {
        let text = element
            .as_str()
            .ok_or_else(|| type_error(key, "an array of strings"))?;
        out.push(text.to_owned());
    }
    Ok(out)
}

/// Coerce an array-of-strings key: parse, apply the key's own `validate`, then
/// wrap with the key's `ConfigValue` constructor.
fn coerce_string_array(
    value: pgrx::JsonB,
    key: ConfigKey,
    validate: fn(&[String]) -> Result<(), CatalogError>,
    make: fn(Vec<String>) -> ConfigValue,
) -> Result<ConfigValue, CatalogError> {
    let items = json_string_array(value, key)?;
    validate(&items)?;
    Ok(make(items))
}

/// Coerce a boolean key.
fn coerce_bool(
    value: pgrx::JsonB,
    key: ConfigKey,
    make: fn(bool) -> ConfigValue,
) -> Result<ConfigValue, CatalogError> {
    let json = value.0;
    let flag = json.as_bool().ok_or_else(|| type_error(key, "a boolean"))?;
    Ok(make(flag))
}

/// Coerce a string key: read, apply the key's own `validate`, then wrap.
fn coerce_string(
    value: pgrx::JsonB,
    key: ConfigKey,
    validate: fn(&str) -> Result<(), CatalogError>,
    make: fn(String) -> ConfigValue,
) -> Result<ConfigValue, CatalogError> {
    let json = value.0;
    let text = json.as_str().ok_or_else(|| type_error(key, "a string"))?;
    validate(text)?;
    Ok(make(text.to_owned()))
}

/// Coerce the `sync_log_retention_days` integer key.
fn coerce_retention_days(value: pgrx::JsonB, key: ConfigKey) -> Result<ConfigValue, CatalogError> {
    let json = value.0;
    let raw = json.as_i64().ok_or_else(|| type_error(key, "an integer"))?;
    Ok(ConfigValue::SyncLogRetentionDays(validate_retention_days(
        raw,
    )?))
}

/// Coerce the `history_retention_days` integer key.
fn coerce_history_retention_days(
    value: pgrx::JsonB,
    key: ConfigKey,
) -> Result<ConfigValue, CatalogError> {
    let json = value.0;
    let raw = json.as_i64().ok_or_else(|| type_error(key, "an integer"))?;
    Ok(ConfigValue::HistoryRetentionDays(validate_nonneg_days(
        raw,
        "history_retention_days",
    )?))
}

/// Coerce the `change_event_retention_days` integer key.
fn coerce_change_event_retention_days(
    value: pgrx::JsonB,
    key: ConfigKey,
) -> Result<ConfigValue, CatalogError> {
    let json = value.0;
    let raw = json.as_i64().ok_or_else(|| type_error(key, "an integer"))?;
    Ok(ConfigValue::ChangeEventRetentionDays(validate_nonneg_days(
        raw,
        "change_event_retention_days",
    )?))
}

/// Coerce and validate a `jsonb` value for `key` into a typed [`ConfigValue`].
///
/// A thin per-shape dispatch: each key owns its coercion by naming its own
/// validator and `ConfigValue` constructor, so every key's exact validation and
/// error text lives with the key rather than in one branchy match. Consumes the
/// wrapper so no argument is passed by value only to be borrowed.
fn coerce(key: ConfigKey, value: pgrx::JsonB) -> Result<ConfigValue, CatalogError> {
    match key {
        ConfigKey::AllowedRoots => coerce_string_array(
            value,
            key,
            validate_allowed_roots,
            ConfigValue::AllowedRoots,
        ),
        ConfigKey::DefaultExclude => coerce_string_array(
            value,
            key,
            validate_exclude_patterns,
            ConfigValue::DefaultExclude,
        ),
        ConfigKey::DefaultStrict => coerce_bool(value, key, ConfigValue::DefaultStrict),
        ConfigKey::StoreSource => coerce_bool(value, key, ConfigValue::StoreSource),
        ConfigKey::SyncLogRetentionDays => coerce_retention_days(value, key),
        ConfigKey::DefaultTextSearchConfig => coerce_string(
            value,
            key,
            validate_text_search_config_name,
            ConfigValue::DefaultTextSearchConfig,
        ),
        ConfigKey::SearchBackend => coerce_string(
            value,
            key,
            validate_search_backend,
            ConfigValue::SearchBackend,
        ),
        ConfigKey::NotifyChannel => coerce_string(
            value,
            key,
            validate_notify_channel,
            ConfigValue::NotifyChannel,
        ),
        ConfigKey::OkfVersionPolicy => coerce_string(
            value,
            key,
            validate_okf_version_policy,
            ConfigValue::OkfVersionPolicy,
        ),
        ConfigKey::EmbeddingDim => coerce_embedding_dim(value, key),
        ConfigKey::EmbeddingModel => coerce_string(
            value,
            key,
            |text| validate_embedding_label(text, "embedding_model"),
            ConfigValue::EmbeddingModel,
        ),
        ConfigKey::EmbeddingContract => coerce_string(
            value,
            key,
            |text| validate_embedding_label(text, "embedding_contract"),
            ConfigValue::EmbeddingContract,
        ),
        ConfigKey::TrackHistory => coerce_bool(value, key, ConfigValue::TrackHistory),
        ConfigKey::HistoryRetentionDays => coerce_history_retention_days(value, key),
        ConfigKey::Bm25Provider => coerce_string(
            value,
            key,
            validate_bm25_provider,
            ConfigValue::Bm25Provider,
        ),
        ConfigKey::RequireTenant => coerce_bool(value, key, ConfigValue::RequireTenant),
        ConfigKey::ChangeEventRetentionDays => coerce_change_event_retention_days(value, key),
    }
}

/// Confirm that `name` names an installed text-search configuration.
///
/// Resolution mirrors identifier lookup without ever raising a `PostgreSQL`
/// error: a name containing a `.` is matched as `schema.config` against
/// `pg_catalog.pg_ts_config`, and an unqualified name is matched by
/// visibility on the effective `search_path`. Unquoted identifiers fold to
/// lower case, which the comparison replicates. A missing configuration
/// returns cleanly as an invalid parameter (`22023`) rather than escaping as a
/// raw catalog-cast error via `longjmp` - the earlier `to_regconfig` approach
/// referenced a function `PostgreSQL` does not provide.
fn ensure_text_search_config_exists(name: &str) -> Result<(), CatalogError> {
    const EXISTS_QUERY: &str = "\
        SELECT EXISTS (
            SELECT 1
            FROM pg_catalog.pg_ts_config c
            JOIN pg_catalog.pg_namespace n ON n.oid = c.cfgnamespace
            WHERE CASE
                WHEN pg_catalog.strpos($1, '.') > 0 THEN
                    pg_catalog.lower(n.nspname)
                        = pg_catalog.lower(pg_catalog.split_part($1, '.', 1))
                    AND pg_catalog.lower(c.cfgname)
                        = pg_catalog.lower(pg_catalog.split_part($1, '.', 2))
                ELSE
                    pg_catalog.lower(c.cfgname) = pg_catalog.lower($1)
                    AND pg_catalog.pg_ts_config_is_visible(c.oid)
            END
        )";

    let exists = crate::catalog::spi_read::get_one_opt_with_args::<bool>(
        EXISTS_QUERY,
        &[name.into()],
        "failed to verify text search configuration",
    )?
    .unwrap_or(false);

    if exists {
        Ok(())
    } else {
        Err(CatalogError::invalid_parameter(
            format!("text search configuration does not exist: {name}"),
            Path::new(""),
        ))
    }
}

/// Persist a validated value into its column of the singleton config row.
///
/// The column identifier is fixed per [`ConfigValue`] variant (never derived
/// from caller input); only the value is bound as a parameter.
fn persist(value: &ConfigValue) -> Result<(), CatalogError> {
    match value {
        ConfigValue::AllowedRoots(roots) => Spi::run_with_args(
            "UPDATE pgokf_private.config SET allowed_roots = $1 WHERE singleton",
            &[roots.clone().into()],
        ),
        ConfigValue::DefaultExclude(patterns) => Spi::run_with_args(
            "UPDATE pgokf_private.config SET default_exclude = $1 WHERE singleton",
            &[patterns.clone().into()],
        ),
        ConfigValue::DefaultStrict(flag) => Spi::run_with_args(
            "UPDATE pgokf_private.config SET default_strict = $1 WHERE singleton",
            &[(*flag).into()],
        ),
        ConfigValue::SyncLogRetentionDays(days) => Spi::run_with_args(
            "UPDATE pgokf_private.config SET sync_log_retention_days = $1 WHERE singleton",
            &[(*days).into()],
        ),
        ConfigValue::DefaultTextSearchConfig(name) => Spi::run_with_args(
            "UPDATE pgokf_private.config SET default_text_search_config = $1 WHERE singleton",
            &[name.clone().into()],
        ),
        ConfigValue::StoreSource(flag) => Spi::run_with_args(
            "UPDATE pgokf_private.config SET store_source = $1 WHERE singleton",
            &[(*flag).into()],
        ),
        ConfigValue::SearchBackend(name) => Spi::run_with_args(
            "UPDATE pgokf_private.config SET search_backend = $1 WHERE singleton",
            &[name.clone().into()],
        ),
        ConfigValue::NotifyChannel(channel) => Spi::run_with_args(
            "UPDATE pgokf_private.config SET notify_channel = $1 WHERE singleton",
            &[channel.clone().into()],
        ),
        ConfigValue::OkfVersionPolicy(policy) => Spi::run_with_args(
            "UPDATE pgokf_private.config SET okf_version_policy = $1 WHERE singleton",
            &[policy.clone().into()],
        ),
        ConfigValue::EmbeddingDim(dim) => Spi::run_with_args(
            "UPDATE pgokf_private.config SET embedding_dim = $1 WHERE singleton",
            &[(*dim).into()],
        ),
        ConfigValue::EmbeddingModel(model) => Spi::run_with_args(
            "UPDATE pgokf_private.config SET embedding_model = $1 WHERE singleton",
            &[model.as_str().into()],
        ),
        ConfigValue::EmbeddingContract(contract) => Spi::run_with_args(
            "UPDATE pgokf_private.config SET embedding_contract = $1 WHERE singleton",
            &[contract.as_str().into()],
        ),
        ConfigValue::TrackHistory(flag) => Spi::run_with_args(
            "UPDATE pgokf_private.config SET track_history = $1 WHERE singleton",
            &[(*flag).into()],
        ),
        ConfigValue::HistoryRetentionDays(days) => Spi::run_with_args(
            "UPDATE pgokf_private.config SET history_retention_days = $1 WHERE singleton",
            &[(*days).into()],
        ),
        ConfigValue::Bm25Provider(name) => Spi::run_with_args(
            "UPDATE pgokf_private.config SET bm25_provider = $1 WHERE singleton",
            &[name.as_str().into()],
        ),
        ConfigValue::RequireTenant(flag) => Spi::run_with_args(
            "UPDATE pgokf_private.config SET require_tenant = $1 WHERE singleton",
            &[(*flag).into()],
        ),
        ConfigValue::ChangeEventRetentionDays(days) => Spi::run_with_args(
            "UPDATE pgokf_private.config SET change_event_retention_days = $1 WHERE singleton",
            &[(*days).into()],
        ),
    }
    .map_err(|error| spi_error("failed to persist configuration", &error))
}

/// Reset a single key to its column default.
fn reset_key(key: ConfigKey) -> Result<(), CatalogError> {
    let statement = match key {
        ConfigKey::AllowedRoots => {
            "UPDATE pgokf_private.config SET allowed_roots = DEFAULT WHERE singleton"
        }
        ConfigKey::DefaultTextSearchConfig => {
            "UPDATE pgokf_private.config SET default_text_search_config = DEFAULT WHERE singleton"
        }
        ConfigKey::DefaultStrict => {
            "UPDATE pgokf_private.config SET default_strict = DEFAULT WHERE singleton"
        }
        ConfigKey::SyncLogRetentionDays => {
            "UPDATE pgokf_private.config SET sync_log_retention_days = DEFAULT WHERE singleton"
        }
        ConfigKey::DefaultExclude => {
            "UPDATE pgokf_private.config SET default_exclude = DEFAULT WHERE singleton"
        }
        ConfigKey::StoreSource => {
            "UPDATE pgokf_private.config SET store_source = DEFAULT WHERE singleton"
        }
        ConfigKey::SearchBackend => {
            "UPDATE pgokf_private.config SET search_backend = DEFAULT WHERE singleton"
        }
        ConfigKey::NotifyChannel => {
            "UPDATE pgokf_private.config SET notify_channel = DEFAULT WHERE singleton"
        }
        ConfigKey::OkfVersionPolicy => {
            "UPDATE pgokf_private.config SET okf_version_policy = DEFAULT WHERE singleton"
        }
        ConfigKey::EmbeddingDim => {
            "UPDATE pgokf_private.config SET embedding_dim = DEFAULT WHERE singleton"
        }
        ConfigKey::EmbeddingModel => {
            "UPDATE pgokf_private.config SET embedding_model = DEFAULT WHERE singleton"
        }
        ConfigKey::EmbeddingContract => {
            "UPDATE pgokf_private.config SET embedding_contract = DEFAULT WHERE singleton"
        }
        ConfigKey::TrackHistory => {
            "UPDATE pgokf_private.config SET track_history = DEFAULT WHERE singleton"
        }
        ConfigKey::HistoryRetentionDays => {
            "UPDATE pgokf_private.config SET history_retention_days = DEFAULT WHERE singleton"
        }
        ConfigKey::Bm25Provider => {
            "UPDATE pgokf_private.config SET bm25_provider = DEFAULT WHERE singleton"
        }
        ConfigKey::RequireTenant => {
            "UPDATE pgokf_private.config SET require_tenant = DEFAULT WHERE singleton"
        }
        ConfigKey::ChangeEventRetentionDays => {
            "UPDATE pgokf_private.config SET change_event_retention_days = DEFAULT WHERE singleton"
        }
    };
    Spi::run(statement).map_err(|error| spi_error("failed to reset configuration key", &error))
}

/// Reset every key to its column default.
fn reset_all() -> Result<(), CatalogError> {
    Spi::run(
        "UPDATE pgokf_private.config SET \
             allowed_roots = DEFAULT, \
             default_text_search_config = DEFAULT, \
             default_strict = DEFAULT, \
             sync_log_retention_days = DEFAULT, \
             default_exclude = DEFAULT, \
             store_source = DEFAULT, \
             search_backend = DEFAULT, \
             notify_channel = DEFAULT, \
             okf_version_policy = DEFAULT, \
             embedding_dim = DEFAULT, \
             embedding_model = DEFAULT, \
             embedding_contract = DEFAULT, \
             track_history = DEFAULT, \
             history_retention_days = DEFAULT, \
             bm25_provider = DEFAULT, \
             require_tenant = DEFAULT, \
             change_event_retention_days = DEFAULT \
         WHERE singleton",
    )
    .map_err(|error| spi_error("failed to reset configuration", &error))
}

/// The embedding contract policy: the three durable keys whose change revokes
/// every stored vector's currency (`embedding_dim`, `embedding_model`,
/// `embedding_contract`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct EmbeddingContractPolicy {
    dim: i32,
    model: String,
    contract: String,
}

/// Read the current embedding contract policy from the singleton config row.
fn embedding_contract_policy() -> Result<EmbeddingContractPolicy, CatalogError> {
    Spi::connect(|client| {
        let table = client
            .select(
                "SELECT embedding_dim, embedding_model, embedding_contract
                 FROM pgokf_private.config WHERE singleton",
                Some(1),
                &[],
            )
            .map_err(|error| spi_error("failed to read the embedding contract policy", &error))?;
        let Some(row) = table.into_iter().next() else {
            return Err(CatalogError::internal(
                "configuration row is missing",
                Path::new(""),
            ));
        };
        Ok(EmbeddingContractPolicy {
            dim: spi_read::required_column(
                &row,
                1,
                "failed to read embedding_dim",
                "embedding_dim is NULL",
            )?,
            model: spi_read::required_column(
                &row,
                2,
                "failed to read embedding_model",
                "embedding_model is NULL",
            )?,
            contract: spi_read::required_column(
                &row,
                3,
                "failed to read embedding_contract",
                "embedding_contract is NULL",
            )?,
        })
    })
}

/// Reason code recorded when an embedding contract policy change revokes
/// semantic currency.
const REASON_EMBEDDING_CONTRACT_CHANGED: &str = "embedding_contract_changed";

/// Mark every bundle that holds embedding rows stale when the embedding
/// contract policy changes.
///
/// A model/dimension/render-contract change is a catalog event for embedding
/// purposes: the affected scope - every bundle with stored vectors - is marked
/// stale with reason `embedding_contract_changed` **in the configuration
/// change's own transaction, before any new vector can be queued**. The
/// physical rows are kept (audit/rollback): they are already ineligible under
/// the new policy (semantic ranking requires model/dimension/contract to match
/// it), and the embedding watcher's missing-or-stale poll re-embeds them
/// against the new contract. `reconciling`/`blocked`/`stale` bundles are
/// already effectively stale; `retired` bundles stay retired.
///
/// No `pgokf.catalog_change_event` row is emitted: that outbox is
/// generation-bound per bundle mutation, and a cluster-wide policy change has
/// no single catalog generation to carry. The freshness rows' reason code and
/// `updated_at` are the durable record.
fn invalidate_embeddings_for_contract_change() -> Result<(), CatalogError> {
    Spi::run_with_args(
        "UPDATE pgokf.bundle_freshness f
         SET state = 'stale',
             reason_codes = ARRAY[$1]::text[],
             stale_since = pg_catalog.now(),
             updated_at = pg_catalog.now()
         WHERE f.state = 'fresh'
           AND EXISTS (SELECT 1 FROM pgokf.concept_embedding e
                       WHERE e.bundle_id = f.bundle_id)",
        &[REASON_EMBEDDING_CONTRACT_CHANGED.into()],
    )
    .map_err(|error| spi_error("failed to mark embedding scope stale", &error))
}

/// Run `mutation` (a config write), and when it changed the embedding contract
/// policy, mark the affected embedding scope stale in the same transaction.
fn with_embedding_contract_invalidation(
    mutation: impl FnOnce() -> Result<(), CatalogError>,
) -> Result<(), CatalogError> {
    let before = embedding_contract_policy()?;
    mutation()?;
    if embedding_contract_policy()? != before {
        invalidate_embeddings_for_contract_change()?;
    }
    Ok(())
}

fn set_config_impl(key: &str, value: pgrx::JsonB) -> Result<(), CatalogError> {
    security::authorize_current_user(security::Operation::Register, Path::new(""))?;
    let parsed = ConfigKey::parse(key)?;
    let coerced = coerce(parsed, value)?;
    if let ConfigValue::DefaultTextSearchConfig(name) = &coerced {
        ensure_text_search_config_exists(name)?;
    }
    with_embedding_contract_invalidation(|| persist(&coerced))
}

fn reset_config_impl(key: Option<String>) -> Result<(), CatalogError> {
    security::authorize_current_user(security::Operation::Register, Path::new(""))?;
    match key {
        None => with_embedding_contract_invalidation(reset_all),
        Some(key) => {
            let parsed = ConfigKey::parse(&key)?;
            with_embedding_contract_invalidation(|| reset_key(parsed))
        }
    }
}

fn get_config_impl() -> Result<pgrx::JsonB, CatalogError> {
    security::authorize_current_user(security::Operation::Search, Path::new(""))?;
    crate::catalog::spi_read::get_one_opt::<pgrx::JsonB>(
        "SELECT pg_catalog.jsonb_build_object(
             'allowed_roots', pg_catalog.to_jsonb(allowed_roots),
             'default_text_search_config', pg_catalog.to_jsonb(default_text_search_config),
             'default_strict', pg_catalog.to_jsonb(default_strict),
             'sync_log_retention_days', pg_catalog.to_jsonb(sync_log_retention_days),
             'default_exclude', pg_catalog.to_jsonb(default_exclude),
             'store_source', pg_catalog.to_jsonb(store_source),
             'search_backend', pg_catalog.to_jsonb(search_backend),
             'notify_channel', pg_catalog.to_jsonb(notify_channel),
             'okf_version_policy', pg_catalog.to_jsonb(okf_version_policy),
             'embedding_dim', pg_catalog.to_jsonb(embedding_dim),
             'embedding_model', pg_catalog.to_jsonb(embedding_model),
             'embedding_contract', pg_catalog.to_jsonb(embedding_contract),
             'track_history', pg_catalog.to_jsonb(track_history),
             'history_retention_days', pg_catalog.to_jsonb(history_retention_days),
             'bm25_provider', pg_catalog.to_jsonb(bm25_provider),
             'require_tenant', pg_catalog.to_jsonb(require_tenant),
             'change_event_retention_days', pg_catalog.to_jsonb(change_event_retention_days))
         FROM pgokf_private.config
         WHERE singleton",
        "failed to read configuration",
    )?
    .ok_or_else(|| CatalogError::internal("configuration row is missing", Path::new("")))
}

/// The configured allowed bundle roots, as absolute paths.
///
/// Reads the singleton `pgokf_private.config` row via SPI. An empty result
/// means no roots are configured and the interim registration policy applies.
///
/// # Errors
///
/// Returns a [`CatalogError`] when the configuration row cannot be read.
pub fn allowed_roots() -> Result<Vec<PathBuf>, CatalogError> {
    let roots = crate::catalog::spi_read::get_one_opt::<Vec<String>>(
        "SELECT allowed_roots FROM pgokf_private.config WHERE singleton",
        "failed to read allowed_roots configuration",
    )?
    .unwrap_or_default();
    Ok(roots.into_iter().map(PathBuf::from).collect())
}

/// Enforce configured allowed roots for a candidate bundle path.
///
/// When no roots are configured this is a no-op and the interim policy in
/// [`crate::catalog::sync`] governs. When roots are configured, the path must
/// resolve inside one of them via
/// [`crate::security::canonicalize_contained_path`] (which resolves symlinks
/// on both sides so containment cannot be escaped); otherwise registration is
/// rejected with SQLSTATE `22023`.
///
/// # Errors
///
/// Returns a [`CatalogError`] when the configuration cannot be read, or when
/// the resolved path escapes every configured root.
pub fn enforce_allowed_roots(requested_path: &str) -> Result<(), CatalogError> {
    let roots = allowed_roots()?;
    if roots.is_empty() {
        return Ok(());
    }
    security::canonicalize_contained_path(Path::new(requested_path), &roots, Path::new(""))?;
    Ok(())
}

/// The durable `sync_log` retention window, in days.
///
/// Read from the singleton config row for the audit path that does not go
/// through [`sync_defaults`] (bundle unregistration). `0` means keep history
/// indefinitely. Intended for the `SECURITY DEFINER` admin path only (it reads
/// the admin-only config table).
///
/// # Errors
///
/// Returns a [`CatalogError`] when the configuration row cannot be read or is
/// missing.
pub fn sync_log_retention_days() -> Result<i32, CatalogError> {
    crate::catalog::spi_read::get_one_opt::<i32>(
        "SELECT sync_log_retention_days FROM pgokf_private.config WHERE singleton",
        "failed to read sync_log_retention_days",
    )?
    .ok_or_else(|| CatalogError::internal("sync_log_retention_days is missing", Path::new("")))
}

/// The durable opt-in `LISTEN`/`NOTIFY` channel, or `None` when disabled
/// (empty). Used by `SECURITY DEFINER` bundle lifecycle paths (`unregister`,
/// `set_bundle_enabled`, `retire`, `unretire`) so update listeners observe
/// every catalog mutation alongside sync notifications.
///
/// # Errors
///
/// Returns a [`CatalogError`] when the configuration row cannot be read.
pub fn notify_channel() -> Result<Option<String>, CatalogError> {
    Ok(crate::catalog::spi_read::get_one_opt::<String>(
        "SELECT notify_channel FROM pgokf_private.config WHERE singleton",
        "failed to read notify_channel",
    )?
    .filter(|channel| !channel.is_empty()))
}

/// The durable expected embedding dimension.
///
/// Read from the singleton config row for the embedding-ingestion and
/// index-build paths (`set_concept_embedding`, `rebuild_embedding_index`), which
/// run `SECURITY DEFINER` and hold privileges on the admin-only config table.
/// Reader-level search callers cannot read the table directly and instead obtain
/// the value through the `pgokf.get_config` projection.
///
/// # Errors
///
/// Returns a [`CatalogError`] when the configuration row cannot be read or is
/// missing.
pub fn embedding_dim() -> Result<i32, CatalogError> {
    crate::catalog::spi_read::get_one_opt::<i32>(
        "SELECT embedding_dim FROM pgokf_private.config WHERE singleton",
        "failed to read embedding_dim",
    )?
    .ok_or_else(|| CatalogError::internal("embedding_dim is missing", Path::new("")))
}

/// The durable acknowledged-event retention window, in days.
///
/// Read from the singleton config row by the outbox prune that runs at the
/// tail of a successful sync (the `SECURITY DEFINER` sync path holds privileges
/// on the admin-only config table). `0` keeps acknowledged events indefinitely.
/// Unacknowledged events are never pruned regardless of this value.
///
/// # Errors
///
/// Returns a [`CatalogError`] when the configuration row cannot be read or is
/// missing.
pub fn change_event_retention_days() -> Result<i32, CatalogError> {
    crate::catalog::spi_read::get_one_opt::<i32>(
        "SELECT change_event_retention_days FROM pgokf_private.config WHERE singleton",
        "failed to read change_event_retention_days",
    )?
    .ok_or_else(|| CatalogError::internal("change_event_retention_days is missing", Path::new("")))
}

/// The durable, sync-time defaults consumed by the register/refresh engine.
///
/// Read once per sync from the singleton `pgokf_private.config` row through the
/// `SECURITY DEFINER` sync path, which holds privileges on the administrator-only
/// table. Reader-level callers cannot read the table directly and must instead
/// obtain the effective policy through the `pgokf.get_config` function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncDefaults {
    /// Whether a malformed file aborts the sync (`true`) or is logged and
    /// skipped (`false`).
    pub strict: bool,
    /// Bundle-relative glob patterns excluded from discovery.
    pub exclude: Vec<String>,
    /// Text-search configuration used to build concept `tsvector`s at index
    /// time.
    pub text_search_config: String,
    /// Whether the sync persists each concept's verbatim source bytes into
    /// `pgokf.concept_source` (small self-contained tier) or leaves the source
    /// in its external store (enterprise data-lake tier, the default).
    pub store_source: bool,
    /// Retention window in days for `pgokf_private.sync_log`; `0` keeps history
    /// indefinitely. Consumed by the audit prune at the tail of every sync.
    pub sync_log_retention_days: i32,
    /// `LISTEN`/`NOTIFY` channel a successful sync announces on, or `None` when
    /// the durable `notify_channel` key is empty (the disabled default).
    pub notify_channel: Option<String>,
    /// How a declared-but-unsupported bundle `okf_version` is handled: `warn`
    /// (log and index anyway) or `reject` (abort the sync).
    pub okf_version_policy: String,
    /// Whether the sync records an append-only SCD-2 version trail into
    /// `pgokf.concept_history`. `false` (the default) records nothing, so an
    /// install behaves exactly as before with zero extra storage.
    pub track_history: bool,
    /// Retention window in days for closed `pgokf.concept_history` versions;
    /// `0` keeps history indefinitely. Consumed by the history prune at the tail
    /// of a sync only when `track_history` is on.
    pub history_retention_days: i32,
}

/// Read the durable sync-time defaults from the singleton config row.
///
/// Combines `default_strict`, `default_exclude`, `default_text_search_config`,
/// and `store_source` into one round trip so the register/refresh engine can
/// honor every knob without an N+1 read. Intended for the `SECURITY DEFINER`
/// sync path only (it reads the admin-only config table).
///
/// # Errors
///
/// Returns a [`CatalogError`] when the configuration row cannot be read or is
/// missing.
pub fn sync_defaults() -> Result<SyncDefaults, CatalogError> {
    Spi::connect(|client| {
        let table = client
            .select(
                "SELECT default_strict, default_exclude, default_text_search_config, store_source,
                        sync_log_retention_days, notify_channel, okf_version_policy,
                        track_history, history_retention_days
                 FROM pgokf_private.config
                 WHERE singleton",
                Some(1),
                &[],
            )
            .map_err(|error| spi_error("failed to read sync defaults", &error))?;
        let Some(row) = table.into_iter().next() else {
            return Err(CatalogError::internal(
                "configuration row is missing",
                Path::new(""),
            ));
        };
        Ok(SyncDefaults {
            strict: spi_read::required_column(
                &row,
                1,
                "failed to read default_strict",
                "default_strict is NULL",
            )?,
            exclude: spi_read::column::<Vec<String>>(&row, 2, "failed to read default_exclude")?
                .unwrap_or_default(),
            text_search_config: spi_read::required_column(
                &row,
                3,
                "failed to read default_text_search_config",
                "default_text_search_config is NULL",
            )?,
            store_source: spi_read::required_column(
                &row,
                4,
                "failed to read store_source",
                "store_source is NULL",
            )?,
            sync_log_retention_days: spi_read::required_column(
                &row,
                5,
                "failed to read sync_log_retention_days",
                "sync_log_retention_days is NULL",
            )?,
            // An empty channel string is the disabled default; normalize it to
            // None so callers branch on presence rather than emptiness.
            notify_channel: spi_read::column::<String>(&row, 6, "failed to read notify_channel")?
                .filter(|channel| !channel.is_empty()),
            okf_version_policy: spi_read::required_column(
                &row,
                7,
                "failed to read okf_version_policy",
                "okf_version_policy is NULL",
            )?,
            track_history: spi_read::required_column(
                &row,
                8,
                "failed to read track_history",
                "track_history is NULL",
            )?,
            history_retention_days: spi_read::required_column(
                &row,
                9,
                "failed to read history_retention_days",
                "history_retention_days is NULL",
            )?,
        })
    })
}

// Durable configuration storage: one typed, singleton policy row in the
// administrator-only `pgokf_private` schema.
pgrx::extension_sql!(
    r"
CREATE TABLE pgokf_private.config (
    singleton                  boolean PRIMARY KEY DEFAULT true,
    allowed_roots              text[]  NOT NULL DEFAULT '{}',
    default_text_search_config text    NOT NULL DEFAULT 'pg_catalog.english',
    default_strict             boolean NOT NULL DEFAULT true,
    sync_log_retention_days    integer NOT NULL DEFAULT 30,
    default_exclude            text[]  NOT NULL DEFAULT '{}',
    store_source               boolean NOT NULL DEFAULT false,
    search_backend             text    NOT NULL DEFAULT 'native',
    notify_channel             text    NOT NULL DEFAULT '',
    okf_version_policy         text    NOT NULL DEFAULT 'warn',
    embedding_dim              integer NOT NULL DEFAULT 1536,
    -- track_history / history_retention_days are appended last so a fresh
    -- install matches, column-for-column, an existing install upgraded via
    -- ADD COLUMN (see sql/pgokf--0.1.10--0.1.11.sql).
    track_history              boolean NOT NULL DEFAULT false,
    history_retention_days     integer NOT NULL DEFAULT 0,
    -- bm25_provider is appended last for the same reason (see
    -- sql/pgokf--0.1.14--0.1.15.sql).
    bm25_provider              text    NOT NULL DEFAULT 'auto',
    -- require_tenant is appended last for the same reason (see
    -- sql/pgokf--0.1.15--0.1.16.sql).
    require_tenant             boolean NOT NULL DEFAULT false,
    -- change_event_retention_days is appended last relative to earlier columns
    -- for the same reason (see sql/pgokf--0.2.0--0.3.0-dev.sql).
    change_event_retention_days integer NOT NULL DEFAULT 30,
    -- embedding_model / embedding_contract are appended last for the same
    -- reason (see sql/pgokf--0.2.0--0.3.0-dev.sql).
    embedding_model            text    NOT NULL DEFAULT '',
    embedding_contract         text    NOT NULL DEFAULT '',
    CONSTRAINT config_singleton_chk CHECK (singleton),
    CONSTRAINT config_retention_nonneg_chk CHECK (sync_log_retention_days >= 0),
    CONSTRAINT config_search_backend_chk CHECK (search_backend IN ('native', 'bm25')),
    CONSTRAINT config_okf_version_policy_chk CHECK (okf_version_policy IN ('warn', 'reject')),
    CONSTRAINT config_embedding_dim_chk CHECK (embedding_dim BETWEEN 1 AND 16000),
    CONSTRAINT config_history_retention_nonneg_chk CHECK (history_retention_days >= 0),
    CONSTRAINT config_bm25_provider_chk CHECK (bm25_provider IN ('auto', 'pg_search', 'pg_textsearch')),
    CONSTRAINT config_change_event_retention_nonneg_chk CHECK (change_event_retention_days >= 0)
);

INSERT INTO pgokf_private.config DEFAULT VALUES;

-- A logical restore (pg_restore / psql of a pg_dump archive) replays CREATE
-- EXTENSION - which seeds the row above - and then COPYs the dumped policy row
-- into the same singleton key. Fold that COPY into an UPDATE of the seeded row
-- so the restored catalog carries the dumped policy instead of failing on a
-- duplicate key. The column list is derived from the catalog at run time, so a
-- column added by a later upgrade is carried across automatically.
CREATE FUNCTION pgokf_private.config_restore_upsert() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog, pg_temp
    AS $fn$
DECLARE
    assignments text;
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pgokf_private.config WHERE singleton) THEN
        RETURN NEW;
    END IF;
    SELECT string_agg(format('%I = ($1).%I', attname, attname), ', ' ORDER BY attnum)
      INTO assignments
      FROM pg_catalog.pg_attribute
     WHERE attrelid = 'pgokf_private.config'::regclass
       AND attnum > 0
       AND NOT attisdropped
       AND attname <> 'singleton';
    EXECUTE format('UPDATE pgokf_private.config SET %s WHERE singleton', assignments)
      USING NEW;
    RETURN NULL;
END
$fn$;

CREATE TRIGGER config_restore_upsert
    BEFORE INSERT ON pgokf_private.config
    FOR EACH ROW EXECUTE FUNCTION pgokf_private.config_restore_upsert();
-- ALWAYS: a logical-replication subscriber (session_replication_role = replica)
-- applying the row must fold it too. pg_restore --disable-triggers is the one
-- path that bypasses it, and is documented as unsupported for this table.
ALTER TABLE pgokf_private.config ENABLE ALWAYS TRIGGER config_restore_upsert;

REVOKE ALL ON FUNCTION pgokf_private.config_restore_upsert() FROM PUBLIC;
COMMENT ON FUNCTION pgokf_private.config_restore_upsert() IS
    'BEFORE INSERT trigger on pgokf_private.config: when the singleton policy row already exists (seeded by CREATE EXTENSION), an incoming row - the COPY of a pg_dump archive during restore - replaces it column for column (a column omitted by the INSERT takes its default) and the insert is suppressed, so a restore carries the dumped policy across without a duplicate-key failure. Policy changes go through pgokf.set_config, never through INSERT.';

REVOKE ALL ON pgokf_private.config FROM PUBLIC;

COMMENT ON TABLE pgokf_private.config IS
    'Cluster-persistent catalog policy: a single row managed only through the pgokf.set_config / reset_config SECURITY DEFINER functions.';
COMMENT ON COLUMN pgokf_private.config.allowed_roots IS
    'Absolute directory roots that a registered bundle path must resolve inside; empty means the interim any-absolute-path policy applies.';
COMMENT ON COLUMN pgokf_private.config.default_text_search_config IS
    'Default text-search configuration used to build concept tsvectors at index time and to parse search queries; must name an installed configuration (verified against pg_catalog.pg_ts_config). A change takes effect for bundles synced or refreshed afterward; existing rows keep their tsvector until refresh_bundle re-indexes them.';
COMMENT ON COLUMN pgokf_private.config.default_strict IS
    'Whether sync rejects malformed files (true) instead of skipping them.';
COMMENT ON COLUMN pgokf_private.config.sync_log_retention_days IS
    'Retention window in days for pgokf_private.sync_log history: rows older than now() - this many days are pruned in the same transaction after each successful sync appends its audit row. 0 (or any value with no older rows) keeps history indefinitely; must be >= 0.';
COMMENT ON COLUMN pgokf_private.config.default_exclude IS
    'Default bundle-relative glob patterns excluded from discovery.';
COMMENT ON COLUMN pgokf_private.config.store_source IS
    'Whether sync stores each concept''s verbatim source bytes in pgokf.concept_source (true = small self-contained tier: the original files live in Postgres) or leaves the source in its external object-store/data-lake (false, the default = enterprise tier: Postgres holds only metadata and search). Not retroactive: a change takes effect for bundles synced or refreshed afterward; existing rows keep their stored source (or absence of one) until refresh_bundle re-indexes them.';
COMMENT ON COLUMN pgokf_private.config.search_backend IS
    'Ranked-search execution backend for pgokf.concept_search: ''native'' (the default, zero-dependency PostgreSQL FTS available on every supported server) or ''bm25'' (BM25 top-k over the external provider extension that bm25_provider resolves to: Tiger Data pg_textsearch or ParadeDB pg_search). When set to ''bm25'' the search transparently falls back to native, with a warning, if the resolved provider is not installed or no bm25 index exists on pgokf.concepts (build one with pgokf.rebuild_search_index).';
COMMENT ON COLUMN pgokf_private.config.notify_channel IS
    'LISTEN/NOTIFY channel that a successful sync (register/refresh/register_bundle_content) announces on with a JSON payload {bundle_id, op, added, updated, removed, total}. Empty (the default) disables notification, with zero overhead. A non-empty value must be a safe channel identifier (letters, digits, underscore; leading letter or underscore; <= 63 bytes).';
COMMENT ON COLUMN pgokf_private.config.okf_version_policy IS
    'How sync treats a bundle-root index.md that declares an okf_version this build does not support (only 0.2 / 0.2.x is supported): ''warn'' (the default) logs a WARNING and indexes anyway, ''reject'' aborts the sync with 22023. An absent okf_version is always accepted and leaves pgokf.bundles.okf_version NULL.';
COMMENT ON COLUMN pgokf_private.config.embedding_dim IS
    'Expected dimension (1..=16000) of the caller-computed concept embeddings streamed in via pgokf.set_concept_embedding / set_concept_embedding_cas: the setters reject any real[] whose length differs, and pgokf.rebuild_embedding_index builds its pgvector HNSW index with this typmod (vector(embedding_dim)). Default 1536. The extension never computes embeddings. Semantic ranking additionally requires a stored row''s dim to equal this key, so a change revokes the eligibility of every stored vector and marks every bundle holding embedding rows stale (reason embedding_contract_changed) in the same transaction; follow a change with re-ingestion and pgokf.rebuild_embedding_index. HNSW indexing applies only up to pgvector''s 2000-dimension index limit; above it semantic search still works via an exact scan.';
COMMENT ON COLUMN pgokf_private.config.track_history IS
    'Whether a register/refresh/content sync records an append-only SCD-2 version trail of each changed concept into pgokf.concept_history (true = keep point-in-time history; storage/retention tradeoff) or records nothing (false, the default). Off by default so an existing install, and any bundle synced with history disabled, behaves exactly as before with zero extra storage. Not retroactive: enabling it starts recording at the next sync; a concept first versioned after it was enabled begins at version 1 with the change_kind of that sync.';
COMMENT ON COLUMN pgokf_private.config.require_tenant IS
    'Whether the catalog requires an active tenant: when true, a session that has not set pgokf.tenant sees no rows through the row-level-security policies and every reader surface built on them, the SECURITY DEFINER readers apply the same rule (empty results; get_concept_source raises the same not-found error a foreign tenant gets), and the ingestion-tier and bundle-addressed write functions refuse it with SQLSTATE 42501 - including a pg_cron refresh job whose session carries no tenant, which is why schedule_refresh pins the bundle''s tenant into the job command; when false (the default) an unset session is cross-tenant - the backward-compatible see-all behavior. Read by pgokf.tenant_required(). Admin configuration (set_config/reset_config) never needs a tenant, so the policy can always be turned back off.';
COMMENT ON COLUMN pgokf_private.config.bm25_provider IS
    'Which BM25 provider extension the bm25 search backend uses: ''auto'' (the default: pg_textsearch when installed, else pg_search), ''pg_textsearch'' (Tiger Data, PostgreSQL license, PostgreSQL 17 and 18), or ''pg_search'' (ParadeDB, AGPL-3.0). Both providers name their index access method bm25 and cannot coexist in one database. A named provider that is not installed makes bm25 search fall back to native with a warning; rebuild_search_index builds the resolved provider''s index.';
COMMENT ON COLUMN pgokf_private.config.history_retention_days IS
    'Retention window in days for CLOSED pgokf.concept_history versions (valid_to IS NOT NULL): closed versions whose valid_to predates now() - this many days are pruned in the same transaction after each successful sync appends its history, when track_history is on. The single current open version of a concept (valid_to IS NULL) is never pruned. 0 (the default) keeps history indefinitely; must be >= 0.';
COMMENT ON COLUMN pgokf_private.config.change_event_retention_days IS
    'Retention window in days for ACKNOWLEDGED pgokf.catalog_change_event rows: an acknowledged event whose acknowledged_at predates now() - this many days is pruned in the same transaction after a successful sync appends new events. Pending or claimed-but-unacknowledged events are NEVER pruned (delivery is at-least-once; an unacknowledged event stays retryable). 0 keeps acknowledged events indefinitely; must be >= 0. Default 30.';
COMMENT ON COLUMN pgokf_private.config.embedding_model IS
    'Optional pin on the embedding model a stored concept vector must carry to be eligible for semantic ranking: empty (the default) accepts any non-NULL model; a non-empty value requires an exact match. A change marks every bundle holding embedding rows stale (reason embedding_contract_changed) in the same transaction, before new vectors are queued; the embedding watcher re-embeds the now-stale rows against the new policy. A row with NULL model is legacy and never ranks regardless.';
COMMENT ON COLUMN pgokf_private.config.embedding_contract IS
    'Optional pin on the render-contract identity (input construction and truncation version, e.g. pgokf-embed/v1/max-chars:8000) a stored concept vector must carry to be eligible for semantic ranking: empty (the default) accepts any non-NULL contract; a non-empty value requires an exact match. A change marks every bundle holding embedding rows stale (reason embedding_contract_changed) in the same transaction. A row with NULL contract is legacy and never ranks regardless.';
",
    name = "config_table",
    requires = ["catalog_tables"]
);

/// SQL-facing configuration API, installed into the `pgokf` schema.
#[pgrx::pg_schema]
mod pgokf {
    use pgrx::{default, extension_sql, pg_extern};

    use super::{get_config_impl, reset_config_impl, set_config_impl};

    /// Set a durable configuration key. Requires membership in `pgokf_admin`.
    ///
    /// The `value` is `jsonb` and is validated and coerced per key: an array
    /// of strings for `allowed_roots` / `default_exclude`, a boolean for
    /// `default_strict` / `store_source`, an integer for
    /// `sync_log_retention_days`, and a string for
    /// `default_text_search_config` (any installed configuration),
    /// `search_backend` (`native` or `bm25`), `bm25_provider` (`auto`,
    /// `pg_textsearch`, or `pg_search`), a boolean for `require_tenant`,
    /// `notify_channel` (a safe
    /// `LISTEN`/`NOTIFY` identifier, or empty to disable),
    /// `okf_version_policy` (`warn` or `reject`), a boolean for
    /// `track_history`, and an integer for `sync_log_retention_days`,
    /// `history_retention_days`, `change_event_retention_days` (acknowledged
    /// outbox events only; unacknowledged events are never pruned), and
    /// `embedding_dim` (1..=16000), plus the embedding contract pins
    /// `embedding_model` / `embedding_contract` (a string; empty leaves the
    /// policy unpinned). Changing an embedding contract key marks every bundle
    /// holding embedding rows stale in the same transaction. Unknown keys
    /// and wrong-shaped or out-of-domain values raise SQLSTATE `22023`.
    #[pg_extern(requires = ["config_table"])]
    fn set_config(key: &str, value: pgrx::JsonB) {
        set_config_impl(key, value).unwrap_or_else(|error| error.raise());
    }

    /// Reset one configuration key to its default, or every key when `key`
    /// is `NULL`. Requires membership in `pgokf_admin`.
    #[pg_extern(requires = ["config_table"])]
    fn reset_config(key: default!(Option<String>, "NULL")) {
        reset_config_impl(key).unwrap_or_else(|error| error.raise());
    }

    /// Return the effective catalog configuration as a `jsonb` object.
    ///
    /// Reader-level: available to `pgokf_reader` and `pgokf_admin`.
    #[pg_extern(requires = ["config_table"])]
    fn get_config() -> pgrx::JsonB {
        get_config_impl().unwrap_or_else(|error| error.raise())
    }

    extension_sql!(
        r"
ALTER FUNCTION pgokf.set_config(text, jsonb)
    SECURITY DEFINER SET search_path = pg_catalog, pg_temp;
ALTER FUNCTION pgokf.reset_config(text)
    SECURITY DEFINER SET search_path = pg_catalog, pg_temp;
ALTER FUNCTION pgokf.get_config()
    SECURITY DEFINER SET search_path = pg_catalog, pg_temp;
REVOKE ALL ON FUNCTION pgokf.set_config(text, jsonb) FROM PUBLIC;
REVOKE ALL ON FUNCTION pgokf.reset_config(text) FROM PUBLIC;
REVOKE ALL ON FUNCTION pgokf.get_config() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION pgokf.set_config(text, jsonb) TO pgokf_admin;
GRANT EXECUTE ON FUNCTION pgokf.reset_config(text) TO pgokf_admin;
GRANT EXECUTE ON FUNCTION pgokf.get_config() TO pgokf_reader;
COMMENT ON FUNCTION pgokf.set_config(text, jsonb) IS
    'Set a durable catalog configuration key from a validated, coerced jsonb value. Admin-only; raises 22023 on unknown keys or invalid values.';
COMMENT ON FUNCTION pgokf.reset_config(text) IS
    'Reset one configuration key to its default, or every key when the argument is NULL. Admin-only.';
COMMENT ON FUNCTION pgokf.get_config() IS
    'Return the effective catalog configuration as a jsonb object. Available to pgokf_reader and pgokf_admin.';
",
        name = "config_function_hardening",
        requires = [set_config, reset_config, get_config]
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_rejects_unknown_key_as_invalid_parameter() {
        // Arrange
        let key = "totally_unknown";

        // Act
        let error = ConfigKey::parse(key).expect_err("unknown keys must be rejected");

        // Assert
        assert_eq!(error.sqlstate(), "22023");
        assert!(error.message().contains("totally_unknown"));
    }

    #[test]
    fn parse_accepts_every_known_key() {
        // Arrange
        let expected = [
            ("allowed_roots", ConfigKey::AllowedRoots),
            (
                "default_text_search_config",
                ConfigKey::DefaultTextSearchConfig,
            ),
            ("default_strict", ConfigKey::DefaultStrict),
            ("sync_log_retention_days", ConfigKey::SyncLogRetentionDays),
            ("default_exclude", ConfigKey::DefaultExclude),
            ("store_source", ConfigKey::StoreSource),
            ("search_backend", ConfigKey::SearchBackend),
            ("bm25_provider", ConfigKey::Bm25Provider),
            ("require_tenant", ConfigKey::RequireTenant),
            ("notify_channel", ConfigKey::NotifyChannel),
            ("okf_version_policy", ConfigKey::OkfVersionPolicy),
            ("embedding_dim", ConfigKey::EmbeddingDim),
            ("embedding_model", ConfigKey::EmbeddingModel),
            ("embedding_contract", ConfigKey::EmbeddingContract),
            ("track_history", ConfigKey::TrackHistory),
            ("history_retention_days", ConfigKey::HistoryRetentionDays),
            (
                "change_event_retention_days",
                ConfigKey::ChangeEventRetentionDays,
            ),
        ];

        for (name, key) in expected {
            // Act
            let parsed = ConfigKey::parse(name).expect("known key must parse");

            // Assert
            assert_eq!(parsed, key);
            assert_eq!(parsed.as_str(), name);
        }
    }

    #[test]
    fn validate_allowed_roots_accepts_absolute_paths() {
        // Arrange
        let roots = vec!["/srv/bundles".to_owned(), "/data/okf".to_owned()];

        // Act
        let result = validate_allowed_roots(&roots);

        // Assert
        assert!(result.is_ok());
    }

    #[test]
    fn validate_allowed_roots_rejects_relative_path() {
        // Arrange
        let roots = vec!["/srv/ok".to_owned(), "relative/dir".to_owned()];

        // Act
        let error = validate_allowed_roots(&roots).expect_err("relative roots must be rejected");

        // Assert
        assert_eq!(error.sqlstate(), "22023");
    }

    #[test]
    fn validate_allowed_roots_rejects_parent_traversal() {
        // Arrange
        let roots = vec!["/srv/bundles/../secrets".to_owned()];

        // Act
        let error = validate_allowed_roots(&roots).expect_err("traversal must be rejected");

        // Assert
        assert_eq!(error.sqlstate(), "22023");
    }

    #[test]
    fn validate_retention_days_accepts_zero() {
        // Arrange
        let days = 0;

        // Act
        let coerced = validate_retention_days(days).expect("zero retention is valid");

        // Assert
        assert_eq!(coerced, 0);
    }

    #[test]
    fn validate_retention_days_rejects_negative() {
        // Arrange
        let days = -1;

        // Act
        let error = validate_retention_days(days).expect_err("negative retention must fail");

        // Assert
        assert_eq!(error.sqlstate(), "22023");
    }

    #[test]
    fn validate_retention_days_rejects_out_of_range() {
        // Arrange
        let days = i64::from(i32::MAX) + 1;

        // Act
        let error = validate_retention_days(days).expect_err("out-of-range retention must fail");

        // Assert
        assert_eq!(error.sqlstate(), "22023");
    }

    #[test]
    fn validate_nonneg_days_accepts_zero_and_rejects_negative_with_key_name() {
        // Arrange / Act: history_retention_days shares the non-negative domain
        // but carries its own name in the error text.
        let ok = validate_nonneg_days(0, "history_retention_days").expect("zero is valid");
        let error = validate_nonneg_days(-1, "history_retention_days")
            .expect_err("negative retention must fail");

        // Assert
        assert_eq!(ok, 0);
        assert_eq!(error.sqlstate(), "22023");
        assert!(error.message().contains("history_retention_days"));
    }

    #[test]
    fn validate_exclude_patterns_accepts_globs() {
        // Arrange
        let patterns = vec!["*.tmp".to_owned(), "drafts/**".to_owned()];

        // Act
        let result = validate_exclude_patterns(&patterns);

        // Assert
        assert!(result.is_ok());
    }

    #[test]
    fn validate_exclude_patterns_rejects_empty_pattern() {
        // Arrange
        let patterns = vec!["ok".to_owned(), String::new()];

        // Act
        let error =
            validate_exclude_patterns(&patterns).expect_err("empty patterns must be rejected");

        // Assert
        assert_eq!(error.sqlstate(), "22023");
    }

    #[test]
    fn validate_text_search_config_name_rejects_blank() {
        // Arrange
        let name = "   ";

        // Act
        let error =
            validate_text_search_config_name(name).expect_err("blank config name must fail");

        // Assert
        assert_eq!(error.sqlstate(), "22023");
    }

    #[test]
    fn validate_search_backend_accepts_supported_backends() {
        // Arrange & Act & Assert
        assert!(validate_search_backend("native").is_ok());
        assert!(validate_search_backend("bm25").is_ok());
    }

    #[test]
    fn validate_bm25_provider_accepts_supported_providers() {
        // Arrange & Act & Assert
        assert!(validate_bm25_provider("auto").is_ok());
        assert!(validate_bm25_provider("pg_search").is_ok());
        assert!(validate_bm25_provider("pg_textsearch").is_ok());
    }

    #[test]
    fn validate_bm25_provider_rejects_unknown_provider() {
        // Arrange
        let name = "tantivy";

        // Act
        let error = validate_bm25_provider(name).expect_err("unknown provider must be rejected");

        // Assert
        assert!(error.to_string().contains("bm25_provider must be one of"));
    }

    #[test]
    fn validate_search_backend_rejects_unknown_backend() {
        // Arrange
        let name = "elasticsearch";

        // Act
        let error = validate_search_backend(name).expect_err("unknown backend must be rejected");

        // Assert
        assert_eq!(error.sqlstate(), "22023");
        assert!(error.message().contains("elasticsearch"));
    }

    #[test]
    fn validate_notify_channel_accepts_empty_and_safe_identifiers() {
        // Arrange / Act / Assert: empty disables; safe identifiers pass.
        assert!(validate_notify_channel("").is_ok());
        assert!(validate_notify_channel("pgokf_events").is_ok());
        assert!(validate_notify_channel("_ch1").is_ok());
    }

    #[test]
    fn validate_notify_channel_rejects_unsafe_names() {
        // Arrange: names with a leading digit, punctuation, or whitespace.
        for unsafe_name in ["1bad", "drop table", "ev;ent", "chan-nel"] {
            // Act
            let error = validate_notify_channel(unsafe_name)
                .expect_err("unsafe channel names must be rejected");

            // Assert
            assert_eq!(error.sqlstate(), "22023");
        }
    }

    #[test]
    fn validate_notify_channel_rejects_overlong_names() {
        // Arrange: 64 bytes, one over the identifier bound.
        let name = "a".repeat(MAX_NOTIFY_CHANNEL_LEN + 1);

        // Act
        let error = validate_notify_channel(&name).expect_err("overlong channels must be rejected");

        // Assert
        assert_eq!(error.sqlstate(), "22023");
    }

    #[test]
    fn validate_okf_version_policy_accepts_the_two_policies() {
        // Arrange / Act / Assert
        assert!(validate_okf_version_policy("warn").is_ok());
        assert!(validate_okf_version_policy("reject").is_ok());
    }

    #[test]
    fn validate_okf_version_policy_rejects_unknown_values() {
        // Arrange / Act
        let error =
            validate_okf_version_policy("ignore").expect_err("unknown policies must be rejected");

        // Assert
        assert_eq!(error.sqlstate(), "22023");
        assert!(error.message().contains("ignore"));
    }

    #[test]
    fn validate_embedding_dim_accepts_in_range_values() {
        // Arrange / Act / Assert: the default, the lower bound, and the upper
        // bound all coerce cleanly.
        assert_eq!(
            validate_embedding_dim(1536).expect("default is valid"),
            1536
        );
        assert_eq!(validate_embedding_dim(1).expect("lower bound is valid"), 1);
        assert_eq!(
            validate_embedding_dim(16_000).expect("upper bound is valid"),
            16_000
        );
    }

    #[test]
    fn validate_embedding_dim_rejects_out_of_range_values() {
        // Arrange: zero, negative, and past the pgvector ceiling.
        for invalid in [0_i64, -1, 16_001, i64::from(i32::MAX)] {
            // Act
            let error =
                validate_embedding_dim(invalid).expect_err("out-of-range dims must be rejected");

            // Assert
            assert_eq!(error.sqlstate(), "22023");
        }
    }

    #[test]
    fn validate_embedding_label_accepts_empty_and_plain_labels() {
        // Arrange / Act / Assert: the unpinned default and ordinary identities.
        assert!(validate_embedding_label("", "embedding_model").is_ok());
        assert!(validate_embedding_label("text-embedding-3-small", "embedding_model").is_ok());
        assert!(
            validate_embedding_label("pgokf-embed/v1/max-chars:8000", "embedding_contract").is_ok()
        );
    }

    #[test]
    fn validate_embedding_label_rejects_blank_overlong_and_nul() {
        // Arrange / Act / Assert
        let blank = validate_embedding_label("   ", "embedding_model")
            .expect_err("a whitespace-only pin must be rejected");
        assert_eq!(blank.sqlstate(), "22023");
        let overlong =
            validate_embedding_label(&"m".repeat(MAX_EMBEDDING_LABEL_LEN + 1), "embedding_model")
                .expect_err("an overlong pin must be rejected");
        assert_eq!(overlong.sqlstate(), "22023");
        let nul = validate_embedding_label("bad\0label", "embedding_contract")
            .expect_err("a NUL byte must be rejected");
        assert_eq!(nul.sqlstate(), "22023");
    }

    #[test]
    fn validate_text_search_config_name_accepts_qualified_name() {
        // Arrange
        let name = "pg_catalog.english";

        // Act
        let result = validate_text_search_config_name(name);

        // Assert
        assert!(result.is_ok());
    }
}
