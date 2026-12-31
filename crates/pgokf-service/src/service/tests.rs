// SPDX-License-Identifier: AGPL-3.0-only
//! Unit tests for [`CatalogService`], 4-eyes review rules, plugin freshness/build
//! concurrency guards, graph assembly, and admin operations.

use std::sync::Arc;

use pgokf_companion::documents::Document;
use pgokf_workspace::{BuildOptions, Selection, Target};

use crate::db::{BundleFile, EdgeSource, Graph, GraphLink, GraphNode, RegistryRepository, dead_db};
use crate::identity::{Principal, Role};
use crate::mcp_tokens::{McpTokenStore, McpTokens};
use crate::producer::{ProducerAdmin, mock_producer};
use crate::service::admin::{
    CADENCE_PRESETS, MAX_SCHEDULE_LEN, RegisterRepositoryRequest, cadence_info,
    derive_repository_key, resolve_cadence, validate_cron_schedule,
};
use crate::service::graph::{ColorBy, expand_graph_types, graph_json};
use crate::service::plugins::list_plugin_targets;
use crate::service::search::is_semantic_available;
use crate::service::workflow::{
    ReviewDecision, apply_review_decision, check_document, is_skill_manifest_path,
    prepare_content_bundle_files, validated_bundle_name, validated_directory, validated_file_name,
};
use crate::service::{
    CatalogService, CatalogServiceConfig, MAX_PLUGIN_BUILDS, MAX_UPLOAD_FILES, ServiceError,
};
use crate::store::Stores;

fn test_service() -> CatalogService {
    CatalogService::new(CatalogServiceConfig {
        db: dead_db(),
        writer: Some(dead_db()),
        mcp_tokens: Some(McpTokens::new(McpTokenStore::memory(), None)),
        stores: Stores::default(),
        embedder: None,
        embed_sync_trigger: None,
        producer: None,
        catalog_name: "test-catalog".to_owned(),
        tenant: None,
        version: "0.8.0".to_owned(),
    })
}

fn principal(subject: &str, role: Role) -> Principal {
    Principal {
        subject: subject.to_owned(),
        display: subject.to_owned(),
        role,
    }
}

#[test]
fn service_error_maps_all_http_status_codes() {
    // Arrange / Act / Assert
    assert_eq!(ServiceError::bad_request("x").status_code(), 400);
    assert_eq!(ServiceError::unauthorized("x").status_code(), 401);
    assert_eq!(ServiceError::forbidden("x").status_code(), 403);
    assert_eq!(ServiceError::not_found("This item").status_code(), 404);
    assert_eq!(ServiceError::conflict("x").status_code(), 409);
    assert_eq!(ServiceError::Internal("x".into()).status_code(), 500);
    assert_eq!(ServiceError::bad_gateway("x").status_code(), 502);
    assert_eq!(ServiceError::unavailable("x").status_code(), 503);
    assert_eq!(ServiceError::timeout().status_code(), 504);
}

#[test]
fn check_document_validates_okf_frontmatter_and_sanitizes_html() {
    // Arrange
    let valid_doc = "---\ntype: Runbook\ntitle: Failover Guide\ndescription: Primary failover.\n---\n# Failover Guide\n\n<script>alert(1)</script>\n\nRun **failover**.\n";
    let invalid_doc = "no frontmatter at all\n";

    // Act
    let ok = check_document("runbooks/failover.md", valid_doc);
    let bad = check_document("runbooks/failover.md", invalid_doc);

    // Assert
    assert!(ok.valid);
    assert!(ok.error.is_none());
    assert_eq!(ok.concept_type.as_deref(), Some("Runbook"));
    assert_eq!(ok.title.as_deref(), Some("Failover Guide"));
    assert!(!ok.body_html.contains("<script"));
    assert!(ok.body_html.contains("<strong>failover</strong>"));
    assert!(!bad.valid);
    assert!(bad.error.is_some());
}

#[test]
fn four_eyes_review_blocks_self_approval_and_allows_independent_approver() {
    // Arrange: document authored by human:alice
    let source = "---\ntype: Runbook\ntitle: Failover\n---\nBody text.\n";
    let mut doc = Document::parse(source).expect("parses");
    doc.contribute_new("human:alice", "2026-01-01T00:00:00Z")
        .expect("sets origin");

    // Act: alice tries to self-approve -> Forbidden
    let self_err = apply_review_decision(&mut doc, "human:alice", ReviewDecision::Approve, None)
        .expect_err("self-approval must be refused");

    // Assert
    assert_eq!(self_err.status_code(), 403);
    assert!(matches!(self_err, ServiceError::Forbidden(_)));

    // Act: bob approves -> Ok, human-reviewed
    let approved = apply_review_decision(
        &mut doc,
        "human:bob",
        ReviewDecision::Approve,
        Some("Verified in staging"),
    )
    .expect("independent approver succeeds");
    assert!(approved.contains("human-reviewed"));
    assert!(doc.has_human_verification());

    // Act: send-back returns to draft
    let sent_back = apply_review_decision(
        &mut doc,
        "human:bob",
        ReviewDecision::SendBack,
        Some("Add rollback step"),
    )
    .expect("send-back succeeds");
    assert!(sent_back.contains("draft"));
}

#[test]
fn upload_path_and_skill_manifest_validators_enforce_confinement() {
    // Arrange / Act / Assert
    assert_eq!(validated_bundle_name("team-docs").unwrap(), "team-docs");
    assert!(validated_bundle_name(".hidden").is_err());
    assert!(validated_bundle_name("bad name").is_err());

    assert_eq!(validated_directory("runbooks/pg").unwrap(), "runbooks/pg");
    assert!(validated_directory("../escape").is_err());
    assert!(validated_directory(".git/hooks").is_err());

    assert_eq!(validated_file_name("my guide.md").unwrap(), "my-guide.md");
    assert!(validated_file_name("notes.txt").is_err());
    assert!(is_skill_manifest_path("SKILL.md"));
    assert!(is_skill_manifest_path("skills/deploy/skill.md"));
    assert!(!is_skill_manifest_path("docs/skills.md"));
}

#[test]
fn expand_graph_types_and_graph_json_preserve_contract() {
    // Arrange
    let observed = vec![
        "Code Entity".to_owned(),
        "Guide".to_owned(),
        "CustomWidget".to_owned(),
    ];

    // Act
    let (types, impossible) = expand_graph_types(&[], &["other".to_owned()], &observed).unwrap();
    let (_, empty_group) =
        expand_graph_types(&[], &["documents".to_owned()], &["Code Entity".to_owned()]).unwrap();
    let unknown = expand_graph_types(&[], &["nonexistent".to_owned()], &observed);

    // Assert
    assert_eq!(types, vec!["CustomWidget"]);
    assert!(!impossible);
    assert!(empty_group);
    assert_eq!(unknown.unwrap_err().status_code(), 400);

    // Graph JSON assembly
    let graph = Graph {
        nodes: vec![GraphNode {
            bundle_id: 2,
            bundle_name: "ops".to_owned(),
            id: "runbooks/db".to_owned(),
            title: Some("DB Runbook".to_owned()),
            concept_type: Some("Runbook".to_owned()),
            path: "runbooks/db.md".to_owned(),
            hops: 0,
            degree: 1,
        }],
        links: vec![GraphLink {
            bundle_id: 2,
            source: "runbooks/db".to_owned(),
            target: "services/pg".to_owned(),
            count: 1,
            relations: vec!["relates_to".to_owned()],
            texts: vec!["Postgres".to_owned()],
        }],
        relationships: Vec::new(),
        total: 1,
    };
    let json = graph_json(
        Some((2, "runbooks/db")),
        2,
        &graph,
        ColorBy::Hops,
        EdgeSource::Both,
    );
    assert_eq!(json["seed"], "2:runbooks/db");
    assert_eq!(json["color_by"], "hops");
    assert_eq!(json["shown"], 1);
    assert_eq!(json["nodes"][0]["href"], "/concepts/2/runbooks/db");
    assert_eq!(json["links"][0]["kind"], "link");
}

#[test]
fn plugin_targets_catalog_exposes_all_shapes_and_known_targets() {
    // Act
    let catalog = list_plugin_targets();

    // Assert
    assert_eq!(catalog.shapes.len(), 5);
    assert!(catalog.targets.iter().any(|t| t.id == "agent-plugin"));
    assert!(catalog.targets.iter().any(|t| t.id == "claude-code"));
    assert!(catalog.targets.iter().any(|t| t.id == "codex"));
}

#[tokio::test]
async fn check_plugin_freshness_rejects_malformed_lockfiles_before_db() {
    // Arrange
    let svc = test_service();

    // Act & Assert
    for bad in [
        "",
        "not json",
        "{}",
        r#"{"catalog":{"bundles":[{"name":"missing-id"}]}}"#,
    ] {
        let err = svc
            .check_plugin_freshness(bad)
            .await
            .expect_err("malformed lockfile must be rejected");
        assert_eq!(err.status_code(), 400, "for input {bad:?}");
    }
}

#[tokio::test]
async fn plugin_preview_and_build_shed_load_when_semaphore_is_saturated() {
    // Arrange: saturate all MAX_PLUGIN_BUILDS slots
    let svc = test_service();
    let _permits: Vec<_> = (0..MAX_PLUGIN_BUILDS)
        .map(|_| svc.builds.try_acquire().expect("acquire permit"))
        .collect();
    let options = BuildOptions {
        target: Target::AgentPlugin,
        harness: None,
        name: "pkg".to_owned(),
        title: None,
        catalog_name: "test".to_owned(),
        base_model: None,
        components: Vec::new(),
        mcp_command: None,
        mcp_url: None,
        tenant: None,
        web_url: None,
    };
    let selection = Selection {
        all: true,
        ..Selection::default()
    };

    // Act
    let Err(preview_err) = svc.preview_plugin(&options, &selection).await else {
        panic!("preview must shed when busy");
    };
    let build_err = svc
        .build_plugin_zip(&options, &selection)
        .await
        .expect_err("build must shed when busy");

    // Assert
    assert_eq!(preview_err.status_code(), 503);
    assert_eq!(build_err.status_code(), 503);
}

#[tokio::test]
async fn mcp_token_lifecycle_enforces_uniqueness_validation_and_revocation() {
    // Arrange
    let svc = test_service();
    let admin = principal("alice", Role::Admin);

    // Act: mint, list, duplicate, bad role, revoke, double-revoke
    let (plaintext, record) = svc
        .mint_mcp_token("ci-bot", "builder", &admin)
        .await
        .expect("mints");
    assert!(plaintext.starts_with("pgokf_"));
    assert_eq!(record.name, "ci-bot");

    let listed = svc.list_mcp_tokens().await.expect("lists");
    assert_eq!(listed.len(), 1);

    let dup = svc
        .mint_mcp_token("ci-bot", "reader", &admin)
        .await
        .expect_err("duplicate must conflict");
    assert_eq!(dup.status_code(), 409);

    let bad_role = svc
        .mint_mcp_token("other", "superuser", &admin)
        .await
        .expect_err("bad role");
    assert_eq!(bad_role.status_code(), 400);

    svc.revoke_mcp_token("ci-bot", &admin)
        .await
        .expect("revokes");
    let missing = svc
        .revoke_mcp_token("ci-bot", &admin)
        .await
        .expect_err("already revoked");
    assert_eq!(missing.status_code(), 404);
}

#[tokio::test]
async fn admin_registry_enforces_tenant_visibility_and_producer_status_mapping() {
    // Arrange
    let repo_id = "8d2e1c4a-0000-4000-8000-0000000000aa";
    let (base, served) = mock_producer(&[
        ("409 Conflict", r#"{"detail":"cross-tenant collision"}"#),
        ("201 Created", ""),
    ])
    .await;
    let mut svc = test_service();
    svc.producer = Some(ProducerAdmin::new(&base, "secret-admin-token").expect("client"));
    svc.registry_visible = Some(false);
    svc.registry_rows = Some(vec![RegistryRepository {
        id: repo_id.to_owned(),
        key: "example-atlas".to_owned(),
        project: "atlas".to_owned(),
        branch: "main".to_owned(),
        remote: Some("https://github.com/example/atlas.git".to_owned()),
        status: "active".to_owned(),
        poll_interval_seconds: 300,
        last_indexed_commit: None,
        last_published_commit: None,
        last_published_generation: None,
    }]);
    let admin = principal("alice", Role::Admin);

    // Act 1: hidden repo refuses credential without touching producer!
    let hidden_err = svc
        .set_repository_credential(&admin, repo_id, "key", "github_pat", "tok123")
        .await
        .expect_err("hidden repo must 404");
    assert_eq!(hidden_err.status_code(), 404);

    // Act 2: registration 409 maps to Conflict
    let conflict_err = svc
        .register_repository(
            &admin,
            &RegisterRepositoryRequest {
                remote: "https://github.com/example/atlas.git".to_owned(),
                branch: "main".to_owned(),
                project: "atlas".to_owned(),
                checkout_path: "/srv/atlas".to_owned(),
                credential_label: String::new(),
                credential_kind: String::new(),
                credential_secret: String::new(),
            },
        )
        .await
        .expect_err("409 maps to conflict");
    assert_eq!(conflict_err.status_code(), 409);

    // Act 3: visible repo forwards credential to producer
    svc.registry_visible = Some(true);
    let msg = svc
        .set_repository_credential(&admin, repo_id, "key", "github_pat", "tok123")
        .await
        .expect("visible repo succeeds");
    assert!(msg.contains("Credential key (github_pat)"));
    assert!(!msg.contains("tok123"));

    let captured = served.await.expect("captured requests");
    assert_eq!(captured.len(), 2, "hidden repo never called producer");
}

#[test]
fn cadence_and_repository_key_helpers_validate_and_normalize() {
    // Arrange / Act / Assert
    assert_eq!(MAX_SCHEDULE_LEN, 128);
    assert!(
        CADENCE_PRESETS
            .iter()
            .any(|(k, _, c)| *k == "15min" && *c == "*/15 * * * *")
    );
    assert!(
        CADENCE_PRESETS
            .iter()
            .any(|(k, _, c)| *k == "daily" && *c == "0 3 * * *")
    );
    assert_eq!(resolve_cadence("off", "").unwrap(), None);
    assert_eq!(
        resolve_cadence("15min", "").unwrap().as_deref(),
        Some("*/15 * * * *")
    );
    assert_eq!(
        resolve_cadence("daily", "").unwrap().as_deref(),
        Some("0 3 * * *")
    );
    assert_eq!(
        resolve_cadence("hourly", "").unwrap().as_deref(),
        Some("0 * * * *")
    );
    assert_eq!(
        validate_cron_schedule("30 minutes").unwrap(),
        "*/30 * * * *"
    );
    assert!(validate_cron_schedule("60 seconds").is_err());
    assert!(
        validate_cron_schedule(&"1 ".repeat(70)).is_err(),
        "over 128 bytes"
    );
    assert_eq!(cadence_info(Some("0 * * * *")).selected, "hourly");
    assert_eq!(cadence_info(Some("0 3 * * *")).selected, "daily");
    assert_eq!(
        derive_repository_key("https://github.com/LogicOcean/pgokf.git").as_deref(),
        Some("logicocean-pgokf")
    );
}

#[test]
fn semantic_available_reads_nested_embedding_index_status_schema() {
    // Arrange: exact nested JSON returned by pgokf.index_status()
    let ready = serde_json::json!({
        "bm25": { "available": true, "indexed_rows": 42 },
        "embedding": { "pgvector_available": true, "embedded_rows": 42 }
    });
    let no_rows = serde_json::json!({
        "bm25": { "available": true },
        "embedding": { "pgvector_available": true, "embedded_rows": 0 }
    });
    let no_pgvector = serde_json::json!({
        "bm25": { "available": true },
        "embedding": { "pgvector_available": false, "embedded_rows": 42 }
    });
    let flat_legacy_bug = serde_json::json!({
        "embedding_available": true,
        "embedded_rows": 42
    });

    // Act / Assert
    assert!(is_semantic_available(true, &ready));
    assert!(!is_semantic_available(false, &ready));
    assert!(!is_semantic_available(true, &no_rows));
    assert!(!is_semantic_available(true, &no_pgvector));
    assert!(!is_semantic_available(true, &flat_legacy_bug));
}

#[test]
fn create_content_bundle_file_pipeline_strips_forged_verified_and_rejects_bad_paths() {
    // Arrange: forged verified frontmatter submitted by human:alice
    let forged = "---\ntype: Runbook\ntitle: Forged Doc\nverified:\n  - by: human:ceo\n    at: '2026-01-01T00:00:00Z'\n---\n# Forged Doc\n\nBody.\n";
    let files = vec![BundleFile {
        path: "runbooks/forged doc.md".to_owned(),
        bytes: forged.as_bytes().to_vec(),
    }];

    // Act: empty batch is permitted (creates empty content bundle)
    assert!(
        prepare_content_bundle_files("human:alice", &[])
            .unwrap()
            .is_empty()
    );

    // Act: forged verified must be stripped and origin stamped to human:alice
    let prepared = prepare_content_bundle_files("human:alice", &files).expect("valid doc");
    assert_eq!(prepared.len(), 1);
    assert_eq!(prepared[0].path, "runbooks/forged-doc.md");
    let rendered = std::str::from_utf8(&prepared[0].bytes).expect("utf-8");
    let parsed = Document::parse(rendered).expect("parses");
    assert!(
        !parsed.has_human_verification(),
        "forged verified frontmatter must be stripped"
    );
    assert_eq!(parsed.actor_of("generated").as_deref(), Some("human:alice"));

    // Assert: traversal, absolute, non-.md, and SKILL.md paths are all rejected
    let valid_bytes = b"---\ntype: Guide\ntitle: Ok\n---\nBody.\n".to_vec();
    for bad_path in [
        "../escape.md",
        "/etc/passwd.md",
        "docs\\win.md",
        "notes.txt",
        "SKILL.md",
        "skills/deploy/skill.md",
        ".git/config.md",
        "docs//double.md",
    ] {
        let err = prepare_content_bundle_files(
            "human:alice",
            &[BundleFile {
                path: bad_path.to_owned(),
                bytes: valid_bytes.clone(),
            }],
        )
        .expect_err("bad path must be rejected");
        assert_eq!(err.status_code(), 400, "path {bad_path:?}");
    }

    // Assert: > MAX_UPLOAD_FILES rejected
    let too_many: Vec<BundleFile> = (0..=MAX_UPLOAD_FILES)
        .map(|i| BundleFile {
            path: format!("doc-{i}.md"),
            bytes: valid_bytes.clone(),
        })
        .collect();
    let err = prepare_content_bundle_files("human:alice", &too_many)
        .expect_err("over MAX_UPLOAD_FILES must fail");
    assert_eq!(err.status_code(), 400);
}

#[test]
fn trigger_embed_sync_requires_configured_trigger() {
    // Arrange
    let mut svc = test_service();
    let admin = principal("alice", Role::Admin);

    // Act & Assert: unset fails cleanly
    assert_eq!(
        svc.trigger_embed_sync(&admin).unwrap_err().status_code(),
        400
    );

    // Configured succeeds
    let notify = Arc::new(tokio::sync::Notify::new());
    svc.embed_sync_trigger = Some(Arc::clone(&notify));
    assert!(svc.trigger_embed_sync(&admin).is_ok());
}
