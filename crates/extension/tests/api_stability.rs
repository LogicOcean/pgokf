// SPDX-License-Identifier: AGPL-3.0-only
//! Stable-API guardrail tests for the `pgokf` extension.
//!
//! These tests lock the public SQL surface and its documentation coverage at
//! the source level, so a regression is caught by an ordinary
//! `cargo test -p pgokf` run without a live `PostgreSQL` backend. They are the
//! compile-time twin of the runtime `obj_description` coverage query in
//! `docs/release-checklist.md`, which the release process runs against an
//! installed extension:
//!
//! ```sql
//! SELECT n.nspname, p.proname
//! FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
//! WHERE n.nspname = 'pgokf' AND obj_description(p.oid, 'pg_proc') IS NULL;
//! ```
//!
//! The extension SQL is generated from `#[pg_extern]` items and
//! `extension_sql!` / `extension_sql_file!` blocks in `src/catalog/*.rs` and
//! `sql/bootstrap.sql`; every `COMMENT ON` statement for a public object lives
//! in one of those blocks. These tests read that source directly, so the
//! contract encoded below IS the stable public surface: adding a public object
//! without both listing it here and giving it a `COMMENT ON` fails the build.
//!
//! # Relationship to the in-database coverage test
//!
//! Because these checks are raw source-substring matches, they are blind to
//! signature drift and to the real installed catalog: a `COMMENT ON` whose
//! argument list no longer matches the generated function, or an object that
//! only exists once pgrx assembles the SQL, would slip past them. The
//! *authoritative* comment-coverage check therefore now also runs in-database,
//! as the `every_catalog_object_carries_a_comment` `#[pg_test]` in
//! `src/pg_tests.rs`: it queries `obj_description` for every `pgokf.*` /
//! `pgokf_private.*` function, standalone composite type, and table in the live
//! database and fails on any gap. These build-time contract tests remain the
//! fast, backend-free first line of defense; the in-DB test verifies coverage
//! against database truth.

use std::fs;
use std::path::{Path, PathBuf};

/// The 69 stable public functions, as `(name, argument-type list)`. The pair
/// renders to the exact `COMMENT ON FUNCTION pgokf.<name>(<args>)` prefix that
/// the hardening blocks emit.
const PUBLIC_FUNCTIONS: &[(&str, &str)] = &[
    ("register_bundle", "text, text, jsonb"),
    ("register_bundle_content", "text, text[], bytea[], jsonb"),
    (
        "register_bundle_content_with_context",
        "text, text[], bytea[], jsonb, jsonb",
    ),
    ("refresh_bundle", "bigint"),
    ("unregister_bundle", "bigint"),
    ("set_bundle_enabled", "bigint, boolean"),
    ("retire_bundle", "bigint"),
    ("unretire_bundle", "bigint"),
    ("purge_retired", "interval"),
    ("list_bundles", ""),
    ("bundle_info", "bigint"),
    ("duplicate_concepts", "bigint, integer"),
    (
        "concept_search",
        "text, bigint, integer, text, text[], text, text, jsonb",
    ),
    (
        "concept_search_fresh",
        "text, bigint, integer, text, text, text[], text, text, jsonb",
    ),
    (
        "search_facets",
        "text, bigint, text, text, text[], text, text",
    ),
    ("search_index_status", ""),
    ("schedule_refresh", "bigint, text"),
    ("unschedule_refresh", "bigint"),
    ("list_scheduled_refreshes", ""),
    ("find_similar", "text, bigint, integer"),
    ("concept_search_semantic", "real[], bigint, integer, text[]"),
    (
        "concept_search_hybrid",
        "text, real[], bigint, integer, text[]",
    ),
    ("set_concept_embedding", "bigint, text, real[]"),
    (
        "set_concept_embedding_cas",
        "bigint, text, real[], text, text, text, text",
    ),
    ("rebuild_embedding_index", ""),
    ("concept_neighbors", "text, integer, bigint"),
    ("concept_history", "bigint, text, integer"),
    ("concept_as_of", "bigint, text, timestamptz"),
    ("set_config", "text, jsonb"),
    ("reset_config", "text"),
    ("get_config", ""),
    ("list_sync_log", "bigint, integer"),
    ("list_sync_changes", "bigint, integer"),
    ("list_access_log", "bigint, integer"),
    ("list_bundle_log", "bigint, text, integer"),
    ("catalog_stats", ""),
    ("health", ""),
    ("stale_concepts", "bigint, timestamptz"),
    ("export_parquet", "bigint, text"),
    ("get_concept_source", "bigint, text"),
    ("export_sources", "bigint, text"),
    ("get_skill", "bigint, text"),
    ("get_script", "bigint, text"),
    ("get_reference", "bigint, text, boolean"),
    ("rebuild_search_index", ""),
    ("version", ""),
    ("tenant_required", ""),
    ("mcp_token_bearer", "text"),
    ("capabilities", ""),
    (
        "register_freshness_dependency",
        "text, bigint, text, bigint, text, text, text, text",
    ),
    ("disable_freshness_dependency", "bigint"),
    ("remove_freshness_dependency", "bigint"),
    ("mark_stale", "bigint, text[], text, text"),
    ("mark_reconciling", "bigint, text"),
    ("mark_blocked", "bigint, text[], text"),
    (
        "mark_fresh",
        "bigint, bigint, bigint, text, text, jsonb, text",
    ),
    ("mark_scope_stale", "bigint, text, text, text[], text"),
    ("clear_freshness_scope", "bigint, text, text"),
    ("list_freshness_dependencies", "integer"),
    ("repair_bundle_freshness", "bigint, text, text[]"),
    (
        "issue_publication_fence",
        "bigint, text, bigint, bigint, text, integer",
    ),
    ("release_publication_fence", "bigint, text, bigint"),
    ("claim_catalog_change_events", "text, integer, integer"),
    ("ack_catalog_change_event", "bigint, text, text"),
    ("list_catalog_change_events", "bigint, integer"),
    (
        "replace_relationships",
        "text, bigint, bigint, bigint, bigint, jsonb",
    ),
    (
        "concept_relationship_neighbors",
        "bigint, text, integer, text, text[], integer",
    ),
    ("registry_set_status", "uuid, text"),
    ("registry_set_poll_interval", "uuid, integer"),
];

/// The 24 stable public composite types.
const PUBLIC_TYPES: &[&str] = &[
    "bundle_sync_result",
    "concept_search_result",
    "concept_neighbor",
    "bundle_info",
    "export_result",
    "sync_log_entry",
    "catalog_stat",
    "stale_concept",
    "sync_change",
    "access_log_entry",
    "duplicate_group",
    "search_facet",
    "bundle_log_entry",
    "concept_version",
    "skill_result",
    "script_result",
    "reference_result",
    "freshness_dependency_info",
    "publication_fence_info",
    "claimed_change_event",
    "catalog_change_event_info",
    "concept_search_fresh_result",
    "relationship_publication_info",
    "relationship_neighbor",
];

/// The 29 catalog tables, as fully-qualified `schema.table` identifiers.
/// Nineteen are public (`pgokf`); the singleton policy row and the three
/// admin-only history/audit logs live in the `pgokf_private` schema; the
/// web UI's people, sessions, MCP tokens, and identity-provider settings
/// live in `pgokf_web` (writer-only). All are documented all the same.
const CATALOG_TABLES: &[&str] = &[
    "pgokf.bundles",
    "pgokf.concepts",
    "pgokf.concept_metadata",
    "pgokf.links",
    "pgokf.concept_provenance",
    "pgokf.concept_verification",
    "pgokf.concept_provenance_source",
    "pgokf.concept_source",
    "pgokf.concept_embedding",
    "pgokf.bundle_log",
    "pgokf.concept_history",
    "pgokf.skills",
    "pgokf.scripts",
    "pgokf.reference_documents",
    "pgokf.bundle_freshness",
    "pgokf.concept_freshness",
    "pgokf.freshness_dependency",
    "pgokf.publication_fence",
    "pgokf.catalog_change_event",
    "pgokf.relationship_publication",
    "pgokf.relationship",
    "pgokf_private.config",
    "pgokf_private.sync_log",
    "pgokf_private.sync_log_change",
    "pgokf_private.access_log",
    "pgokf_web.users",
    "pgokf_web.sessions",
    "pgokf_web.mcp_tokens",
    "pgokf_web.identity_providers",
];

/// The four public API roles created by `sql/bootstrap.sql`
/// (`pgokf_reader` < `pgokf_writer` < `pgokf_admin`, plus the out-of-ladder
/// `pgokf_dispatcher` outbox delivery role).
const API_ROLES: &[&str] = &[
    "pgokf_reader",
    "pgokf_writer",
    "pgokf_admin",
    "pgokf_dispatcher",
];

/// The number of `#[pg_extern]` functions defined under `src/catalog/`. Seven
/// public functions are not `#[pg_extern]`s there: `pgokf.version()` is
/// declared in `src/lib.rs`, `pgokf.tenant_required()` is plain SQL in
/// `sql/bootstrap.sql` (every row-level-security policy references it, so it
/// must exist before any table), `pgokf.mcp_token_bearer(text)` is plain
/// SQL beside the table it reads (`src/catalog/web_identity.rs`),
/// `pgokf.capabilities()` is plain SQL in the `effective_freshness_view` block
/// of `src/catalog/freshness.rs` (an immutable constant, so no Rust wrapper is
/// needed), `pgokf.list_scheduled_refreshes()` is plain SQL in the
/// `scheduled_refreshes_reader` block of `src/catalog/schedule.rs` (a
/// SECURITY DEFINER read over the runtime-only `cron.job`, so no Rust
/// wrapper is needed either), and `pgokf.registry_set_status(uuid, text)` /
/// `pgokf.registry_set_poll_interval(uuid, integer)` are plain SQL in the
/// `registry_surface` block of `src/catalog/registry.rs` (SECURITY DEFINER
/// writes over the runtime-only `ast_graph.repository_registry`, so no Rust
/// wrapper is needed for them either), so the catalog count is seven less
/// than [`PUBLIC_FUNCTIONS`].
const CATALOG_PG_EXTERN_COUNT: usize = PUBLIC_FUNCTIONS.len() - 7;

/// SQL keywords that must never appear in an executable upgrade statement,
/// because they would break the no-data-loss guarantee.
fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Read every `.rs` file under `src/catalog/` plus `sql/bootstrap.sql` and
/// concatenate them. Every `COMMENT ON` for a public object is emitted from
/// one of these sources, so the join is the searchable SQL surface.
fn sql_surface() -> String {
    let mut surface = String::new();

    let catalog = crate_dir().join("src").join("catalog");
    let mut rs_files: Vec<PathBuf> = fs::read_dir(&catalog)
        .expect("src/catalog must be readable")
        .map(|entry| entry.expect("directory entry must be readable").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "rs"))
        .collect();
    rs_files.sort();

    for path in rs_files {
        surface.push_str(&read_to_string(&path));
        surface.push('\n');
    }

    surface.push_str(&read_to_string(
        &crate_dir().join("sql").join("bootstrap.sql"),
    ));
    surface
}

fn read_to_string(path: &Path) -> String {
    fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()))
}

#[test]
fn every_public_function_carries_a_comment() {
    // Arrange
    let surface = sql_surface();

    // Act / Assert
    for (name, args) in PUBLIC_FUNCTIONS {
        let needle = format!("COMMENT ON FUNCTION pgokf.{name}({args})");
        assert!(
            surface.contains(&needle),
            "public function pgokf.{name}({args}) is missing a COMMENT ON FUNCTION statement; \
             expected to find `{needle}` in the catalog SQL source",
        );
    }
}

#[test]
fn every_public_type_carries_a_comment() {
    // Arrange
    let surface = sql_surface();

    // Act / Assert
    for name in PUBLIC_TYPES {
        let needle = format!("COMMENT ON TYPE pgokf.{name}");
        assert!(
            surface.contains(&needle),
            "public type pgokf.{name} is missing a COMMENT ON TYPE statement",
        );
    }
}

#[test]
fn every_catalog_table_carries_a_comment() {
    // Arrange
    let surface = sql_surface();

    // Act / Assert
    for table in CATALOG_TABLES {
        let needle = format!("COMMENT ON TABLE {table}");
        assert!(
            surface.contains(&needle),
            "catalog table {table} is missing a COMMENT ON TABLE statement",
        );
    }
}

#[test]
fn all_api_roles_carry_a_comment() {
    // Arrange
    let surface = sql_surface();

    // Act / Assert
    for role in API_ROLES {
        let needle = format!("COMMENT ON ROLE {role}");
        assert!(
            surface.contains(&needle),
            "API role {role} is missing a COMMENT ON ROLE statement in bootstrap.sql",
        );
    }
}

#[test]
fn public_function_surface_count_is_locked() {
    // Arrange
    let catalog = crate_dir().join("src").join("catalog");
    let mut count = 0usize;
    for entry in fs::read_dir(&catalog).expect("src/catalog must be readable") {
        let path = entry.expect("directory entry must be readable").path();
        if path.extension().is_some_and(|ext| ext == "rs") {
            count += read_to_string(&path).matches("#[pg_extern").count();
        }
    }

    // Act / Assert
    assert_eq!(
        count, CATALOG_PG_EXTERN_COUNT,
        "the number of #[pg_extern] functions under src/catalog changed \
         (found {count}, expected {CATALOG_PG_EXTERN_COUNT}); the public API surface is stable - \
         update PUBLIC_FUNCTIONS and add a COMMENT ON FUNCTION before changing it",
    );
}

#[test]
fn every_upgrade_script_is_forward_compatible() {
    // Arrange: every shipped upgrade script, not just the first. An
    // upgrade runs against a live catalog, so none of them may lose data.
    let sql = crate_dir().join("sql");
    let mut scripts: Vec<PathBuf> = std::fs::read_dir(&sql)
        .expect("sql directory is readable")
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.starts_with("pgokf--") && name.contains("--"))
        })
        .filter(|path| {
            // An upgrade script names two versions; the base install script
            // names one.
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.matches("--").count() == 2)
        })
        .collect();
    scripts.sort();
    assert!(
        scripts.len() >= 2,
        "expected several upgrade scripts, found {}",
        scripts.len()
    );

    // Act / Assert
    for script in &scripts {
        let name = script.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if RESHAPED_DELIBERATELY.contains(&name) {
            continue;
        }
        // Strip line comments so prose that mentions destructive keywords
        // (the "never DROP/TRUNCATE/DELETE" guidance, say) is not mistaken
        // for an executable statement.
        let executable: String = read_to_string(script)
            .lines()
            .map(|line| line.split("--").next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n")
            .to_uppercase();
        for statement in executable.split(';') {
            let statement = statement.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(
                !destroys_data(&statement),
                "upgrade script {name} has a destructive statement; upgrades must lose no \
                 data:\n  {statement}"
            );
        }
    }
}

/// The one shipped script that drops columns, and did so on purpose: 0.1.3
/// re-modelled `concept_provenance` from the boolean `verified` shape to
/// the event shape the catalog has now. It is history and cannot change;
/// every script since is held to the rule.
const RESHAPED_DELIBERATELY: &[&str] = &["pgokf--0.1.2--0.1.3.sql"];

/// The `default_version` declared in `pgokf.control`.
fn control_default_version() -> String {
    let control = read_to_string(&crate_dir().join("pgokf.control"));
    for line in control.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if let Some(value) = line.strip_prefix("default_version") {
            let value = value.trim().strip_prefix('=').unwrap_or(value).trim();
            return value.trim_matches('\'').trim_matches('"').to_string();
        }
    }
    panic!("pgokf.control must declare a default_version");
}

/// Every `(from, to)` edge a shipped upgrade script declares, parsed out of
/// the `pgokf--<from>--<to>.sql` file names.
fn upgrade_edges() -> Vec<(String, String)> {
    let sql = crate_dir().join("sql");
    let mut edges: Vec<(String, String)> = std::fs::read_dir(&sql)
        .expect("sql directory is readable")
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter_map(|path| {
            let name = path.file_name()?.to_str()?.to_string();
            let stem = name.strip_prefix("pgokf--")?.strip_suffix(".sql")?;
            let (from, to) = stem.split_once("--")?;
            Some((from.to_string(), to.to_string()))
        })
        .collect();
    edges.sort();
    edges
}

/// The control file's `default_version` is the version pgrx names the
/// generated install script (`pgokf--<default_version>.sql`) after, and
/// `cargo pgrx package` refuses to build when it disagrees with the crate
/// version. Failing here, at source level, keeps the two pins from drifting
/// between packaging runs.
#[test]
fn default_version_matches_the_crate_version() {
    // Arrange
    let default_version = control_default_version();

    // Act / Assert
    assert_eq!(
        default_version,
        env!("CARGO_PKG_VERSION"),
        "pgokf.control's default_version ({default_version}) does not match the crate version \
         ({}); bump them together so the generated install script \
         pgokf--{default_version}.sql matches the packaged extension",
        env!("CARGO_PKG_VERSION"),
    );
}

/// A development-cycle default version is a point version: `MAJOR.MINOR.PATCH`
/// optionally followed by `-devN` with N >= 1 (`0.3.0-dev1`, `0.3.0-dev2`,
/// ...). A clean `MAJOR.MINOR.PATCH` with no suffix is a finalized release
/// version and is equally valid. `PostgreSQL` treats extension version names
/// as opaque strings and finds update paths by exact
/// `pgokf--<from>--<to>.sql` file-name matching, so the suffix needs no
/// ordering semantics - but the convention keeps the chain readable and
/// collapses into the clean tag at finalization.
#[test]
fn default_version_follows_the_point_version_convention() {
    // Arrange
    let default_version = control_default_version();

    // Act / Assert
    if let Err(reason) = check_point_version_convention(&default_version) {
        panic!("default_version {default_version}: {reason}");
    }
}

/// Validate the point-version shape: `MAJOR.MINOR.PATCH` (a finalized
/// release) or `MAJOR.MINOR.PATCH-devN` with N >= 1 (a development point).
fn check_point_version_convention(version: &str) -> Result<(), String> {
    let (core, dev) = match version.split_once('-') {
        Some((core, suffix)) => (core, Some(suffix)),
        None => (version, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    if !(parts.len() == 3 && parts.iter().all(|part| part.parse::<u32>().is_ok())) {
        return Err(format!("{version} is not MAJOR.MINOR.PATCH[-devN]"));
    }
    if let Some(suffix) = dev {
        let number = suffix
            .strip_prefix("dev")
            .ok_or_else(|| format!("{version}: pre-release suffix must be devN"))?;
        if !number.parse::<u32>().is_ok_and(|n| n >= 1) {
            return Err(format!("{version}: dev point numbers start at 1"));
        }
    }
    Ok(())
}

/// Final release versions are first-class point versions: a clean
/// `MAJOR.MINOR.PATCH` validates, and the dev-suffix rules are not weakened -
/// dev numbering still starts at 1 and no other pre-release suffix is
/// accepted.
#[test]
fn final_release_versions_follow_the_point_version_convention() {
    // Act / Assert: clean releases and proper dev points are recognized.
    for good in ["0.3.0", "0.2.0", "1.0.0", "0.3.0-dev1", "0.3.0-dev3"] {
        assert!(
            check_point_version_convention(good).is_ok(),
            "{good} must be a valid point version",
        );
    }
    // The dev rules are unchanged: no dev0, no bare -dev, no other suffixes.
    for bad in ["0.3.0-dev0", "0.3.0-dev", "0.3.0-rc1", "0.3", "0.3.0.1"] {
        assert!(
            check_point_version_convention(bad).is_err(),
            "{bad} must be rejected",
        );
    }
}

/// The first released version: the root every deployment's update path
/// starts from.
const CHAIN_ROOT: &str = "0.1.0";

/// Terminal versions of the upgrade graph tolerated besides
/// `default_version`: historical branches that were deliberately forked and
/// frozen. Empty today - the shipped chain is a single line from `0.1.0` to
/// the default - so any second terminal means a shipped script diverges from
/// the supported update path and must be justified here explicitly.
const PERMITTED_BRANCH_TERMINALS: &[&str] = &[];

/// The shipped upgrade scripts must form a walkable chain from the first
/// released version to the current `default_version`, and `default_version`
/// must be the chain's TERMINAL node: no script may name it as a source. A
/// change that ships a `<from>--<to>.sql` step without bumping
/// `default_version` to that step's target leaves bare
/// `ALTER EXTENSION pgokf UPDATE` aiming at the old terminal, so the new
/// script never runs. This is the forward discipline of the dev
/// point-version convention, enforced. Version names are opaque to
/// `PostgreSQL`, so nothing here compares strings - the graph edges carry the
/// ordering.
#[test]
fn upgrade_chain_reaches_the_default_version() {
    // Arrange
    let default_version = control_default_version();
    let edges = upgrade_edges();
    assert!(
        !edges.is_empty(),
        "expected the shipped upgrade scripts, found none",
    );

    // Act / Assert
    if let Err(reason) = check_upgrade_chain_terminates_at(&edges, CHAIN_ROOT, &default_version) {
        panic!("{reason}");
    }
}

/// Validate the upgrade graph structurally: `default_version` must be
/// reachable from `root` and must be the graph's only terminal (a version
/// with no outgoing upgrade edges), up to [`PERMITTED_BRANCH_TERMINALS`].
fn check_upgrade_chain_terminates_at(
    edges: &[(String, String)],
    root: &str,
    default_version: &str,
) -> Result<(), String> {
    // Breadth-first walk from the chain's root.
    let mut visited = std::collections::HashSet::from([root.to_string()]);
    let mut frontier = std::collections::VecDeque::from([root.to_string()]);
    while let Some(version) = frontier.pop_front() {
        for (from, to) in edges {
            if *from == version && visited.insert(to.clone()) {
                frontier.push_back(to.clone());
            }
        }
    }

    if !visited.contains(default_version) {
        return Err(format!(
            "no upgrade-script path leads from {root} to default_version {default_version}; \
             every deployment must reach it through ALTER EXTENSION pgokf UPDATE (edges: {edges:?})"
        ));
    }

    if let Some((from, to)) = edges.iter().find(|(from, _)| !visited.contains(from)) {
        return Err(format!(
            "unreachable upgrade edge {from} -> {to}: every shipped step must be reachable from {root}"
        ));
    }

    // A script whose source IS the default means a new step shipped without
    // bumping default_version: bare UPDATE still targets the old terminal
    // and never runs the new script.
    if let Some((_, to)) = edges.iter().find(|(from, _)| from == default_version) {
        return Err(format!(
            "default_version {default_version} is the source of an upgrade script \
             (pgokf--{default_version}--{to}.sql); the step shipped without bumping \
             default_version, so bare ALTER EXTENSION pgokf UPDATE never runs it"
        ));
    }

    // Every version with no outgoing edge must be the default (or an
    // explicitly permitted historical branch). A terminal anywhere else
    // means a shipped step leads somewhere bare UPDATE does not.
    let sources: std::collections::HashSet<&str> =
        edges.iter().map(|(from, _)| from.as_str()).collect();
    let mut terminals: Vec<&str> = edges
        .iter()
        .flat_map(|(from, to)| [from.as_str(), to.as_str()])
        .filter(|version| !sources.contains(version))
        .collect();
    terminals.sort_unstable();
    terminals.dedup();
    for terminal in terminals {
        if terminal != default_version && !PERMITTED_BRANCH_TERMINALS.contains(&terminal) {
            return Err(format!(
                "upgrade chain terminates at {terminal}, not default_version {default_version}; \
                 the newest step's target must BE the default (ship \
                 pgokf--<previous>--{default_version}.sql), or list a deliberate historical \
                 branch in PERMITTED_BRANCH_TERMINALS",
            ));
        }
    }

    // A reachable closed cycle has no terminal, but installs on that
    // branch can never update to the default. Walk backwards from every
    // permitted destination and require every shipped version to reach one.
    let mut reaches_terminal = std::collections::HashSet::from([default_version.to_string()]);
    reaches_terminal.extend(PERMITTED_BRANCH_TERMINALS.iter().map(|s| (*s).to_string()));
    let mut frontier: std::collections::VecDeque<String> =
        reaches_terminal.iter().cloned().collect();
    while let Some(version) = frontier.pop_front() {
        for (from, to) in edges {
            if *to == version && reaches_terminal.insert(from.clone()) {
                frontier.push_back(from.clone());
            }
        }
    }
    if let Some(version) = visited.iter().find(|v| !reaches_terminal.contains(*v)) {
        return Err(format!(
            "upgrade version {version} cannot reach a permitted terminal"
        ));
    }

    Ok(())
}

/// The append-without-bump negative case, locked as a fixture: shipping a
/// valid `dev1 -> dev2` script while `default_version` stays `dev1` must be
/// rejected, because bare `ALTER EXTENSION pgokf UPDATE` would still target
/// `dev1` and silently never run the new script.
#[test]
fn appended_step_without_default_bump_is_rejected() {
    // Arrange: a valid chain to dev1, then a hypothetical dev1 -> dev2 step
    // appended with the default left at dev1.
    let valid: Vec<(String, String)> = vec![("0.1.0".to_string(), "0.3.0-dev1".to_string())];
    let mut appended = valid.clone();
    appended.push(("0.3.0-dev1".to_string(), "0.3.0-dev2".to_string()));

    // Act
    let control_ok = check_upgrade_chain_terminates_at(&valid, CHAIN_ROOT, "0.3.0-dev1");
    let result = check_upgrade_chain_terminates_at(&appended, CHAIN_ROOT, "0.3.0-dev1");

    // Assert
    assert!(
        control_ok.is_ok(),
        "the un-appended chain must validate, so the rejection below isolates the missing bump: {control_ok:?}",
    );
    let reason =
        result.expect_err("an appended step without a default_version bump must be rejected");
    assert!(
        reason.contains("without bumping default_version"),
        "the rejection must name the missing bump, got: {reason}",
    );
}

/// A disconnected cycle has no terminal, so checking terminal names alone
/// misses scripts no supported installation can ever execute.
#[test]
fn disconnected_upgrade_cycle_is_rejected() {
    let edges = vec![
        ("0.1.0".to_string(), "0.3.0".to_string()),
        ("orphan-a".to_string(), "orphan-b".to_string()),
        ("orphan-b".to_string(), "orphan-a".to_string()),
    ];
    let result = check_upgrade_chain_terminates_at(&edges, CHAIN_ROOT, "0.3.0");
    assert!(
        result.is_err(),
        "unreachable upgrade edges must be rejected"
    );
}

#[test]
fn reachable_cycle_without_a_path_to_default_is_rejected() {
    let edges = vec![
        ("0.1.0".to_string(), "0.3.0".to_string()),
        ("0.1.0".to_string(), "stranded-a".to_string()),
        ("stranded-a".to_string(), "stranded-b".to_string()),
        ("stranded-b".to_string(), "stranded-a".to_string()),
    ];
    assert!(check_upgrade_chain_terminates_at(&edges, CHAIN_ROOT, "0.3.0").is_err());
}

#[test]
fn missing_and_renamed_upgrade_targets_are_rejected() {
    let valid = vec![("0.1.0".to_string(), "0.3.0-dev3".to_string())];
    assert!(check_upgrade_chain_terminates_at(&valid, CHAIN_ROOT, "0.3.0").is_err());
    let renamed = vec![("0.1.0".to_string(), "0.3.0-typo".to_string())];
    assert!(check_upgrade_chain_terminates_at(&renamed, CHAIN_ROOT, "0.3.0-dev3").is_err());
}

/// The finalization step of a point-versioned cycle, locked as fixtures: the
/// terminal `devN -> X.Y.Z` edge must exist and be named exactly, and the
/// clean release it lands on is the graph's terminal - no script may be
/// sourced from it.
#[test]
fn finalization_edge_fixtures() {
    // Arrange: a dev chain that stops at dev3 without the finalization edge.
    let dev_chain: Vec<(String, String)> = vec![
        ("0.1.0".to_string(), "0.3.0-dev".to_string()),
        ("0.3.0-dev".to_string(), "0.3.0-dev1".to_string()),
        ("0.3.0-dev1".to_string(), "0.3.0-dev2".to_string()),
        ("0.3.0-dev2".to_string(), "0.3.0-dev3".to_string()),
    ];
    let mut finalized = dev_chain.clone();
    finalized.push(("0.3.0-dev3".to_string(), "0.3.0".to_string()));

    // Act
    let missing = check_upgrade_chain_terminates_at(&dev_chain, CHAIN_ROOT, "0.3.0");
    let complete = check_upgrade_chain_terminates_at(&finalized, CHAIN_ROOT, "0.3.0");
    let mut renamed_edges = dev_chain.clone();
    renamed_edges.push(("0.3.0-dev3".to_string(), "0.3.0-final".to_string()));
    let renamed = check_upgrade_chain_terminates_at(&renamed_edges, CHAIN_ROOT, "0.3.0");
    let mut sourced_edges = finalized.clone();
    sourced_edges.push(("0.3.0".to_string(), "0.3.1".to_string()));
    let sourced = check_upgrade_chain_terminates_at(&sourced_edges, CHAIN_ROOT, "0.3.0");

    // Assert
    assert!(
        missing.is_err(),
        "a dev chain missing its finalization edge must be rejected"
    );
    assert!(
        complete.is_ok(),
        "the finalized chain must validate: {complete:?}"
    );
    assert!(
        renamed.is_err(),
        "a finalization edge under a renamed target must be rejected"
    );
    assert!(
        sourced.is_err(),
        "a script sourced from the final release must be rejected"
    );
}

/// The terminal edge that closed the 0.3.0 development cycle into the clean
/// 0.3.0 release is a pure receipt: it re-registers the dump relations and
/// touches nothing else - no object redefinition, no data rewrite. The file
/// is historical once shipped; this test keeps it minimal forever.
#[test]
fn the_0_3_0_finalization_edge_is_a_minimal_receipt() {
    // Arrange
    let script = read_to_string(&crate_dir().join("sql").join("pgokf--0.3.0-dev3--0.3.0.sql"));

    // Act: strip line comments and split into normalized statements.
    let executable: String = script
        .lines()
        .map(|line| line.split("--").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n")
        .to_uppercase();
    let statements: Vec<String> = executable
        .split(';')
        .map(|statement| statement.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|statement| !statement.is_empty())
        .collect();

    // Assert: exactly one statement, the standing dump-relation receipt.
    assert_eq!(
        statements,
        ["SELECT PGOKF_PRIVATE.REGISTER_DUMP_RELATIONS()"],
        "pgokf--0.3.0-dev3--0.3.0.sql must be a minimal receipt - the dump-relation \
         registration and nothing else; finalization rewrites no object and no data",
    );
}

/// The 0.4.0 finalization edge is an additive receipt from the installed dev3
/// point. It must remain present and must never carry object or data changes.
#[test]
fn the_0_4_0_finalization_edge_is_a_minimal_receipt() {
    let script = read_to_string(&crate_dir().join("sql").join("pgokf--0.4.0-dev3--0.4.0.sql"));
    let executable: String = script
        .lines()
        .map(|line| line.split("--").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n")
        .to_uppercase();
    let statements: Vec<String> = executable
        .split(';')
        .map(|statement| statement.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|statement| !statement.is_empty())
        .collect();

    assert_eq!(
        statements,
        ["SELECT PGOKF_PRIVATE.REGISTER_DUMP_RELATIONS()"],
        "pgokf--0.4.0-dev3--0.4.0.sql must remain a minimal receipt",
    );
}

/// The 0.5.0 release edge is a receipt from the installed 0.4.0 release: the
/// release changes companions only, so the edge must never carry object or
/// data changes.
#[test]
fn the_0_5_0_release_edge_is_a_minimal_receipt() {
    let script = read_to_string(&crate_dir().join("sql").join("pgokf--0.4.0--0.5.0.sql"));
    let executable: String = script
        .lines()
        .map(|line| line.split("--").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n")
        .to_uppercase();
    let statements: Vec<String> = executable
        .split(';')
        .map(|statement| statement.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|statement| !statement.is_empty())
        .collect();

    assert_eq!(
        statements,
        ["SELECT PGOKF_PRIVATE.REGISTER_DUMP_RELATIONS()"],
        "pgokf--0.4.0--0.5.0.sql must remain a minimal receipt",
    );
}

/// The 0.6.0 release edge is a receipt from the installed 0.5.0 release: the
/// release changes companions only, so the edge must never carry object or
/// data changes.
#[test]
fn the_0_6_0_release_edge_is_a_minimal_receipt() {
    let script = read_to_string(&crate_dir().join("sql").join("pgokf--0.5.0--0.6.0.sql"));
    let executable: String = script
        .lines()
        .map(|line| line.split("--").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n")
        .to_uppercase();
    let statements: Vec<String> = executable
        .split(';')
        .map(|statement| statement.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|statement| !statement.is_empty())
        .collect();

    assert_eq!(
        statements,
        ["SELECT PGOKF_PRIVATE.REGISTER_DUMP_RELATIONS()"],
        "pgokf--0.5.0--0.6.0.sql must remain a minimal receipt",
    );
}

/// The 0.7.0 release edge is a receipt from the installed 0.6.0 release: the
/// release changes companions only, so the edge must never carry object or
/// data changes.
#[test]
fn the_0_7_0_release_edge_is_a_minimal_receipt() {
    let script = read_to_string(&crate_dir().join("sql").join("pgokf--0.6.0--0.7.0.sql"));
    let executable: String = script
        .lines()
        .map(|line| line.split("--").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n")
        .to_uppercase();
    let statements: Vec<String> = executable
        .split(';')
        .map(|statement| statement.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|statement| !statement.is_empty())
        .collect();

    assert_eq!(
        statements,
        ["SELECT PGOKF_PRIVATE.REGISTER_DUMP_RELATIONS()"],
        "pgokf--0.6.0--0.7.0.sql must remain a minimal receipt",
    );
}

/// The 0.8.0 release edge is a receipt from the installed 0.7.0 release: no
/// catalog object or data changes, so the edge must remain a minimal receipt.
#[test]
fn the_0_8_0_release_edge_is_a_minimal_receipt() {
    let script = read_to_string(&crate_dir().join("sql").join("pgokf--0.7.0--0.8.0.sql"));
    let executable: String = script
        .lines()
        .map(|line| line.split("--").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n")
        .to_uppercase();
    let statements: Vec<String> = executable
        .split(';')
        .map(|statement| statement.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|statement| !statement.is_empty())
        .collect();

    assert_eq!(
        statements,
        ["SELECT PGOKF_PRIVATE.REGISTER_DUMP_RELATIONS()"],
        "pgokf--0.7.0--0.8.0.sql must remain a minimal receipt",
    );
}

/// A finalized (clean, suffix-free) `default_version` commits its fresh
/// install script: `sql/pgokf--<default_version>.sql` is generated by the
/// pgrx schema workflow and checked in, so the release tree carries the
/// canonical base install the PGXN artifact points at and the parity harness
/// validates semantically (pgrx's entity ordering is unstable across
/// invocations, so equality is the resulting catalog, not bytes). Mid-cycle
/// (dev point versions) the install script is a build product and is not
/// committed.
#[test]
fn a_clean_release_commits_its_fresh_install_script() {
    // Arrange
    let default_version = control_default_version();
    if default_version.contains('-') {
        // A dev point version: generated at build time, not committed.
        return;
    }

    // Act / Assert
    let script = crate_dir()
        .join("sql")
        .join(format!("pgokf--{default_version}.sql"));
    assert!(
        script.is_file(),
        "clean release {default_version} must commit its generated install script \
         sql/pgokf--{default_version}.sql (cargo pgrx schema); the parity harness \
         applies it in a scratch database and compares the resulting catalog",
    );
    let content = read_to_string(&script);
    assert!(
        content.contains("CREATE EXTENSION"),
        "sql/pgokf--{default_version}.sql does not look like a pgrx-generated install script",
    );
}

/// The `0.3.0-dev -> 0.3.0-dev1` script receipts the objects that entered the
/// dev cycle after the first `0.3.0-dev` deployments: the registry reader
/// grant, the two registry writers, and the scheduled-refresh reader. Because
/// field installations of `0.3.0-dev` exist both with and without them (the
/// `0.2.0 -> 0.3.0-dev` script gained them mid-cycle, and some were applied
/// by hand), every statement must be idempotent, and hand-applied copies must
/// be adopted into extension membership.
#[test]
fn dev1_upgrade_script_replays_the_dev_cycle_delta() {
    // Arrange
    let script = read_to_string(
        &crate_dir()
            .join("sql")
            .join("pgokf--0.3.0-dev--0.3.0-dev1.sql"),
    );

    // Act / Assert
    let expected = [
        "CREATE OR REPLACE FUNCTION pgokf.list_scheduled_refreshes()",
        "CREATE OR REPLACE FUNCTION pgokf.registry_set_status(repository_id uuid, status text)",
        "CREATE OR REPLACE FUNCTION pgokf.registry_set_poll_interval(repository_id uuid, poll_interval_seconds integer)",
        "DO $registry_reader_grant$",
        "REVOKE ALL ON FUNCTION pgokf.list_scheduled_refreshes() FROM PUBLIC;",
        "GRANT EXECUTE ON FUNCTION pgokf.list_scheduled_refreshes() TO pgokf_reader;",
        "COMMENT ON FUNCTION pgokf.list_scheduled_refreshes()",
        "REVOKE ALL ON FUNCTION pgokf.registry_set_status(uuid, text) FROM PUBLIC;",
        "GRANT EXECUTE ON FUNCTION pgokf.registry_set_status(uuid, text) TO pgokf_admin;",
        "COMMENT ON FUNCTION pgokf.registry_set_status(uuid, text)",
        "REVOKE ALL ON FUNCTION pgokf.registry_set_poll_interval(uuid, integer) FROM PUBLIC;",
        "GRANT EXECUTE ON FUNCTION pgokf.registry_set_poll_interval(uuid, integer) TO pgokf_admin;",
        "COMMENT ON FUNCTION pgokf.registry_set_poll_interval(uuid, integer)",
        "ALTER EXTENSION pgokf ADD FUNCTION",
        "SELECT pgokf_private.register_dump_relations();",
    ];
    for needle in expected {
        assert!(
            script.contains(needle),
            "pgokf--0.3.0-dev--0.3.0-dev1.sql is missing `{needle}`; the dev1 step must \
             receipt the mid-cycle objects idempotently and adopt hand-applied copies \
             into extension membership",
        );
    }

    // Idempotency: no bare CREATE for the replayed functions - a late or
    // hand-patched 0.3.0-dev already holds them, and a plain CREATE would
    // fail the update outright.
    for name in [
        "pgokf.list_scheduled_refreshes",
        "pgokf.registry_set_status",
        "pgokf.registry_set_poll_interval",
    ] {
        let bare = format!("CREATE FUNCTION {name}");
        assert!(
            !script.contains(&bare),
            "pgokf--0.3.0-dev--0.3.0-dev1.sql creates {name} non-idempotently; use CREATE OR REPLACE",
        );
    }

    // Ordering is load-bearing: PostgreSQL refuses CREATE OR REPLACE on an
    // object the extension does not own during an update, so the
    // membership-adoption DO block must precede the first re-creation.
    let adopt = script
        .find("DO $dev1_membership$")
        .expect("membership adoption block present");
    let recreate = script
        .find("CREATE OR REPLACE FUNCTION")
        .expect("idempotent re-creation present");
    assert!(
        adopt < recreate,
        "pgokf--0.3.0-dev--0.3.0-dev1.sql must adopt hand-applied copies into the extension \
         (DO $dev1_membership$) before any CREATE OR REPLACE, or the update is refused",
    );
}

/// The `extension_sql!` block named `name` in `src/catalog/<file>`: the raw
/// string literal immediately preceding its `name = "..."` argument.
fn extension_sql_block(file: &str, name: &str) -> String {
    let source = read_to_string(&crate_dir().join("src").join("catalog").join(file));
    let marker = source
        .find(&format!("name = \"{name}\""))
        .unwrap_or_else(|| panic!("{file} defines no extension_sql! block named {name}"));
    let end = source[..marker]
        .rfind("\",")
        .unwrap_or_else(|| panic!("{name}: raw string end not found"));
    let start = source[..end]
        .rfind("r\"")
        .unwrap_or_else(|| panic!("{name}: raw string start not found"))
        + 2;
    source[start..end].trim().to_string()
}

/// The `0.4.0-dev1 -> 0.4.0-dev2` reconciliation step re-creates SQL that the
/// fresh install generates from Rust sources. Its copies must stay verbatim
/// (the helper definition modulo `CREATE OR REPLACE`), so a fresh install and
/// a reconciled catalog cannot drift apart; the in-database upgrade-parity
/// gate then proves the member catalogs equal.
#[test]
fn dev2_reconciliation_replays_the_fresh_install_sources() {
    // Arrange
    let script = read_to_string(
        &crate_dir()
            .join("sql")
            .join("pgokf--0.4.0-dev1--0.4.0-dev2.sql"),
    );
    let helper = extension_sql_block("search_backend.rs", "bm25_hits_function");
    let (definition, grants) = helper
        .split_once("$fn$;")
        .expect("the helper block defines one $fn$ body");
    let definition = format!("{definition}$fn$;").replacen(
        "CREATE FUNCTION pgokf.bm25_hits(",
        "CREATE OR REPLACE FUNCTION pgokf.bm25_hits(",
        1,
    );
    let hardening = extension_sql_block("embedding.rs", "embedding_function_hardening");
    let packages = extension_sql_block("packages.rs", "package_function_hardening");

    // Act / Assert: the helper definition and its grants/comment.
    assert!(
        definition.starts_with("CREATE OR REPLACE FUNCTION pgokf.bm25_hits("),
        "the bm25_hits_function block must start with its CREATE FUNCTION"
    );
    assert!(
        script.contains(&definition),
        "pgokf--0.4.0-dev1--0.4.0-dev2.sql must re-create bm25_hits verbatim from \
         the bm25_hits_function block of src/catalog/search_backend.rs"
    );
    assert!(
        script.contains(grants.trim()),
        "pgokf--0.4.0-dev1--0.4.0-dev2.sql must replay the helper's REVOKE/GRANT/COMMENT verbatim"
    );
    // The search-overload privileges and comments, and the package-reader
    // comments, statement by statement.
    let mut replayed = 0;
    for statement in hardening.split(";\n").chain(packages.split(";\n")) {
        let statement = statement.trim().trim_end_matches(';');
        let search = statement.contains("pgokf.concept_search_semantic(")
            || statement.contains("pgokf.concept_search_hybrid(");
        let package_comment = statement.starts_with("COMMENT ON FUNCTION pgokf.get_");
        if search || package_comment {
            replayed += 1;
            assert!(
                script.contains(&format!("{statement};")),
                "pgokf--0.4.0-dev1--0.4.0-dev2.sql is missing the fresh-install statement:\n{statement}"
            );
        }
    }
    assert_eq!(
        replayed, 9,
        "2 REVOKE + 2 GRANT + 2 search and 3 package comments"
    );

    // Ordering and shape of the retirement: the named guard first, then only
    // the three retired signatures, RESTRICT, then the re-creation; never
    // CASCADE; the dump receipt last.
    let executable: String = script
        .lines()
        .map(|line| line.split("--").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n");
    let guard = executable
        .find("DO $dev2_reconciliation_guard$")
        .expect("named reconciliation guard present");
    let first_drop = executable
        .find("DROP FUNCTION")
        .expect("retirement present");
    let recreate = executable
        .find("CREATE OR REPLACE FUNCTION pgokf.bm25_hits(")
        .expect("helper re-creation present");
    assert!(
        guard < first_drop && first_drop < recreate,
        "guard, drop, re-create order"
    );
    assert!(!executable.to_uppercase().contains("CASCADE"), "no CASCADE");
    let drops: Vec<&str> = executable
        .split(';')
        .map(str::trim)
        .filter(|statement| statement.starts_with("DROP"))
        .collect();
    assert_eq!(
        drops,
        [
            "DROP FUNCTION IF EXISTS pgokf.concept_search_semantic(real[], bigint, integer) RESTRICT",
            "DROP FUNCTION IF EXISTS pgokf.concept_search_hybrid(text, real[], bigint, integer) RESTRICT",
            "DROP FUNCTION IF EXISTS pgokf.bm25_hits(text, bigint, bigint, text, text, text[], text, text, real, bigint, text) RESTRICT",
        ]
    );
    assert!(
        executable
            .trim_end()
            .ends_with("SELECT pgokf_private.register_dump_relations();"),
        "the dump receipt must be the last statement"
    );
}

/// The seven `pgokf_web` comments the `0.4.0-dev2 -> 0.4.0-dev3` step
/// restores, in script order: the ones a field catalog created by an early
/// development build still carried in their superseded wording.
const DEV3_RECONCILED_COMMENTS: [&str; 7] = [
    "COMMENT ON SCHEMA pgokf_web IS",
    "COMMENT ON TABLE pgokf_web.users IS",
    "COMMENT ON COLUMN pgokf_web.users.name IS",
    "COMMENT ON COLUMN pgokf_web.users.role IS",
    "COMMENT ON COLUMN pgokf_web.users.password_hash IS",
    "COMMENT ON COLUMN pgokf_web.users.created_at IS",
    "COMMENT ON COLUMN pgokf_web.users.updated_at IS",
];

/// The executable statements of `sql`, in order: `--` comments removed and
/// split on `;` outside single-quoted literals (a comment's text may hold
/// both), each trimmed and without its `;`.
fn sql_statements(sql: &str) -> Vec<String> {
    let mut statements = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        if !quoted && c == '-' && chars.peek() == Some(&'-') {
            for skipped in chars.by_ref() {
                if skipped == '\n' {
                    current.push('\n');
                    break;
                }
            }
            continue;
        }
        if c == '\'' {
            quoted = !quoted;
        }
        if !quoted && c == ';' {
            statements.push(current.trim().to_string());
            current.clear();
        } else {
            current.push(c);
        }
    }
    statements.push(current.trim().to_string());
    statements.retain(|statement| !statement.is_empty());
    statements
}

/// Why the `0.4.0-dev2 -> 0.4.0-dev3` script `script` does not replay the
/// seven comments of the `web_identity_tables` block `block` verbatim - and
/// nothing else but the dump receipt - or `Ok` when it does.
fn check_dev3_comment_replay(script: &str, block: &str) -> Result<(), String> {
    let fresh = sql_statements(block);
    let mut expected = Vec::new();
    for prefix in DEV3_RECONCILED_COMMENTS {
        let matching: Vec<&String> = fresh
            .iter()
            .filter(|statement| {
                statement
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with(char::is_whitespace))
            })
            .collect();
        if matching.len() != 1 {
            return Err(format!(
                "web_identity_tables must hold exactly one `{prefix} ...`, found {}",
                matching.len()
            ));
        }
        expected.push(matching[0].clone());
    }
    expected.push("SELECT pgokf_private.register_dump_relations()".to_string());
    let actual = sql_statements(script);
    if actual != expected {
        let first = actual
            .iter()
            .zip(&expected)
            .position(|(a, e)| a != e)
            .unwrap_or_else(|| actual.len().min(expected.len()));
        return Err(format!(
            "pgokf--0.4.0-dev2--0.4.0-dev3.sql must be exactly the seven fresh-install \
             comments of src/catalog/web_identity.rs, verbatim and in order, then the dump \
             receipt; statement {} differs:\n  script: {:?}\n  fresh:  {:?}",
            first + 1,
            actual.get(first),
            expected.get(first)
        ));
    }
    Ok(())
}

/// The `0.4.0-dev2 -> 0.4.0-dev3` step restores seven `pgokf_web` comments a
/// field catalog carried in superseded wording. Its copies must stay
/// verbatim equal to the fresh-install source, so a fresh install and a
/// reconciled catalog cannot drift apart, and it must do nothing else (the
/// column-order difference is a declared exception, never rebuilt here); the
/// in-database upgrade-parity gate then proves the member catalog equal.
#[test]
fn dev3_reconciliation_replays_the_web_identity_comments() {
    // Arrange
    let script = read_to_string(
        &crate_dir()
            .join("sql")
            .join("pgokf--0.4.0-dev2--0.4.0-dev3.sql"),
    );
    let block = extension_sql_block("web_identity.rs", "web_identity_tables");

    // Act / Assert: the shipped script replays the source exactly.
    assert_eq!(check_dev3_comment_replay(&script, &block), Ok(()));

    // Mutations: every way the replay could silently weaken is refused.
    let statements = sql_statements(&script);
    assert_eq!(statements.len(), 8, "seven comments and the receipt");
    for (index, statement) in statements[..7].iter().enumerate() {
        let omitted = script.replacen(&format!("{statement};"), "", 1);
        assert_ne!(omitted, script, "statement {index} is replaceable");
        assert!(
            check_dev3_comment_replay(&omitted, &block).is_err(),
            "omitting comment {index} must be refused"
        );
        let weakened = script.replacen(
            &format!("{statement};"),
            &format!(
                "{}';",
                statement.trim_end_matches('\'').trim_end_matches('.')
            ),
            1,
        );
        assert!(
            check_dev3_comment_replay(&weakened, &block).is_err(),
            "rewording comment {index} must be refused"
        );
        let nulled = script.replacen(
            &format!("{statement};"),
            &format!("{} NULL;", DEV3_RECONCILED_COMMENTS[index]),
            1,
        );
        assert!(
            check_dev3_comment_replay(&nulled, &block).is_err(),
            "clearing comment {index} must be refused"
        );
        // The Rust source changing without the replay following it.
        let reworded_source = block.replacen(
            statement.as_str(),
            &format!("{}!'", &statement[..statement.len() - 2]),
            1,
        );
        assert_ne!(
            reworded_source, block,
            "source statement {index} is present"
        );
        assert!(
            check_dev3_comment_replay(&script, &reworded_source).is_err(),
            "a source change not replayed for comment {index} must be refused"
        );
    }
    for extra in [
        "ALTER TABLE pgokf_web.users ALTER COLUMN display_name SET DEFAULT NULL;\n",
        "COMMENT ON COLUMN pgokf_web.sessions.provider IS NULL;\n",
        "DROP FUNCTION IF EXISTS pgokf.version() RESTRICT;\n",
    ] {
        let widened = script.replacen(
            "SELECT pgokf_private.register_dump_relations();",
            &format!("{extra}SELECT pgokf_private.register_dump_relations();"),
            1,
        );
        assert!(
            check_dev3_comment_replay(&widened, &block).is_err(),
            "an added statement must be refused: {extra}"
        );
    }
    let reordered = script
        .replacen(&format!("{};", statements[0]), "", 1)
        .replacen(
            "SELECT pgokf_private.register_dump_relations();",
            &format!(
                "{};\nSELECT pgokf_private.register_dump_relations();",
                statements[0]
            ),
            1,
        );
    assert!(
        check_dev3_comment_replay(&reordered, &block).is_err(),
        "the receipt must stay last and the comments in order"
    );
    assert!(
        check_dev3_comment_replay(
            &script,
            &block.replace(
                "COMMENT ON SCHEMA pgokf_web IS",
                "COMMENT ON SCHEMA pgokf_web  IS"
            )
        )
        .is_err(),
        "a source block without the schema comment must be refused"
    );
}

/// Whether one normalized, upper-cased statement would lose data.
///
/// `ON DELETE CASCADE` is a foreign-key clause, and dropping a `CHECK`
/// constraint to re-add a wider one keeps every row - so the rule is about
/// what is dropped, not about the word.
fn destroys_data(statement: &str) -> bool {
    statement.contains("TRUNCATE ")
        || statement.starts_with("DELETE FROM")
        || statement.contains("DROP TABLE")
        || statement.contains("DROP COLUMN")
        || statement.contains("DROP SCHEMA")
        || statement.contains("DROP DATABASE")
}
