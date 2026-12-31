// SPDX-License-Identifier: AGPL-3.0-only
//! End-to-end Axum router tests for `/api/v1/*`:
//! - Fail-closed `ServiceTokenAuth` (unconfigured, invalid, non-v1 scoping,
//!   actor validation, role clamping)
//! - JSON-only auth guards (`401`/`403`/`503`, never `303` redirects)
//! - Cookie CSRF enforcement vs verified service-token bypass
//! - Functional `/api/v1/*` routes (plugins targets/preview/build/freshness,
//!   document check, MCP tokens with `Cache-Control: no-store`, code registry,
//!   embeddings sync, and input validation).

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use pgokf_service::db::{RegistryRepository, dead_db};
use pgokf_service::mcp_tokens::{McpTokenStore, McpTokens};
use pgokf_service::producer::{ProducerAdmin, mock_producer};
use serde_json::Value;
use tower::ServiceExt as _;

use crate::auth::{
    Authenticator, Role, SERVICE_ACTOR_HEADER, SERVICE_ROLE_HEADER, ServiceTokenAuth, Sessions,
    UsersAuth,
};
use crate::routes::{App, router, tests::test_app};
use crate::session_store::SessionStore;
use crate::user_store::UserStore;

const TEST_SERVICE_TOKEN: &str = "pgokf-test-service-token-0123456789abcdef";

async fn read_json(response: axum::response::Response) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("read body");
    let json: Value = serde_json::from_slice(&bytes).unwrap_or_else(|err| {
        panic!(
            "expected JSON body for status {status}, got {:?} ({err})",
            String::from_utf8_lossy(&bytes)
        )
    });
    (status, json)
}

async fn users_app_with_cookie(role: Role, with_writer: bool) -> (App, String) {
    let sessions = Arc::new(
        Sessions::new(vec![9_u8; 32], 3600, false)
            .expect("valid")
            .with_store(SessionStore::memory()),
    );
    let users = UsersAuth::new(UserStore::memory([]), Arc::clone(&sessions));
    users
        .add_user("alice", role, Some("Alice"), "correct horse battery staple")
        .await
        .expect("add user");
    let principal = users
        .verify("alice", "correct horse battery staple", None)
        .await
        .expect("verify")
        .expect("alice exists");
    let set_cookie = users.issue_cookie(&principal).await.expect("cookie");
    let cookie_pair = set_cookie
        .split(';')
        .next()
        .expect("cookie pair")
        .to_owned();

    let mut app = test_app(with_writer.then(dead_db));
    app.auth = Authenticator::Users(Box::new(users));
    (app, cookie_pair)
}

fn app_with_service_token(max_role: Role, with_writer: bool) -> App {
    let mut app = test_app(with_writer.then(dead_db));
    app.service_token =
        Some(ServiceTokenAuth::new(TEST_SERVICE_TOKEN, max_role).expect("valid token"));
    app
}

#[tokio::test]
async fn unconfigured_or_invalid_service_bearer_fails_closed_even_in_mode_none() {
    // Arrange: Mode::None with service_token unset (None)
    let unset_app = router(Arc::new(test_app(None)));
    let req = Request::builder()
        .uri("/api/v1/plugins/targets")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .body(Body::empty())
        .unwrap();

    // Act
    let (status, body) = read_json(unset_app.oneshot(req).await.unwrap()).await;

    // Assert: 401 JSON, never falls back to Mode::None!
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["status"], 401);

    // Arrange: configured token, but wrong bearer presented in Mode::None
    let configured_app = router(Arc::new(app_with_service_token(Role::Admin, false)));
    let wrong = Request::builder()
        .uri("/api/v1/plugins/targets")
        .header(header::AUTHORIZATION, "Bearer wrong-token-value-1234567890")
        .body(Body::empty())
        .unwrap();

    // Act
    let (status, body) = read_json(configured_app.oneshot(wrong).await.unwrap()).await;

    // Assert
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["status"], 401);
}

#[tokio::test]
async fn service_token_is_strictly_scoped_to_api_v1_and_never_authenticates_html_routes() {
    // Arrange: Users mode + valid service token
    let (mut app, _cookie) = users_app_with_cookie(Role::Admin, true).await;
    app.service_token =
        Some(ServiceTokenAuth::new(TEST_SERVICE_TOKEN, Role::Admin).expect("valid"));
    let router = router(Arc::new(app));

    // Act: present valid service bearer token on HTML `/admin/people`
    let req = Request::builder()
        .uri("/admin/people")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .header(SERVICE_ACTOR_HEADER, "alice")
        .header(SERVICE_ROLE_HEADER, "admin")
        .body(Body::empty())
        .unwrap();
    let response = router.oneshot(req).await.unwrap();

    // Assert: ignored on non-`/api/v1/*`, so Users mode redirects to /login (303)
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn service_token_validates_actor_and_role_headers_and_clamps_role() {
    // Arrange: max_role = Approver, with writer
    let app = Arc::new(app_with_service_token(Role::Approver, true));

    // 1. Invalid actor -> 400 JSON
    let bad_actor = Request::builder()
        .uri("/api/v1/plugins/targets")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .header(SERVICE_ACTOR_HEADER, "alice smith")
        .body(Body::empty())
        .unwrap();
    let (status, body) =
        read_json(router(Arc::clone(&app)).oneshot(bad_actor).await.unwrap()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["status"], 400);

    // 2. Invalid role -> 400 JSON
    let bad_role = Request::builder()
        .uri("/api/v1/plugins/targets")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .header(SERVICE_ROLE_HEADER, "superuser")
        .body(Body::empty())
        .unwrap();
    let (status, body) = read_json(router(Arc::clone(&app)).oneshot(bad_role).await.unwrap()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["status"], 400);

    // 3. Valid actor + requested admin clamped to max_role=Approver -> admin route returns 403 JSON!
    let clamped = Request::builder()
        .uri("/api/v1/admin/bundles")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .header(SERVICE_ACTOR_HEADER, "alice")
        .header(SERVICE_ROLE_HEADER, "admin")
        .body(Body::empty())
        .unwrap();
    let (status, body) = read_json(router(Arc::clone(&app)).oneshot(clamped).await.unwrap()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["status"], 403);
}

#[tokio::test]
async fn api_v1_guards_return_json_401_403_503_and_never_redirect() {
    // Arrange: Users mode without writer
    let (app, viewer_cookie) = users_app_with_cookie(Role::Viewer, false).await;
    let app = Arc::new(app);

    // 1. Unauthenticated -> 401 JSON (NOT 303!)
    for (method, path) in [
        (Method::GET, "/api/v1/overview"),
        (Method::GET, "/api/v1/review"),
        (Method::POST, "/api/v1/documents/check"),
        (Method::GET, "/api/v1/admin/bundles"),
        (Method::POST, "/api/v1/admin/tokens"),
    ] {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .unwrap();
        let (status, body) = read_json(router(Arc::clone(&app)).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path} must return 401");
        assert_eq!(body["error"]["status"], 401);
    }

    // 2. Authenticated Viewer on editor/approver/admin routes -> 403 JSON
    for (method, path, payload) in [
        (Method::GET, "/api/v1/review", ""),
        (Method::GET, "/api/v1/admin/bundles", ""),
        (
            Method::POST,
            "/api/v1/documents/check",
            r#"{"source":"hi"}"#,
        ),
    ] {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header(header::COOKIE, &viewer_cookie)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(payload))
            .unwrap();
        let (status, body) = read_json(router(Arc::clone(&app)).oneshot(req).await.unwrap()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path} must return 403");
        assert_eq!(body["error"]["status"], 403);
    }

    // 3. Authenticated Admin without writer -> 503 JSON on writer-backed routes
    let no_writer = Arc::new(app_with_service_token(Role::Admin, false));
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/documents/check")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"source":"hi"}"#))
        .unwrap();
    let (status, body) = read_json(router(no_writer).oneshot(req).await.unwrap()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["status"], 503);
}

#[tokio::test]
async fn cookie_sessions_enforce_csrf_with_json_403_while_service_token_bypasses_csrf() {
    // Arrange: Users mode with admin cookie + service token + embed_sync_trigger
    let (mut app, admin_cookie) = users_app_with_cookie(Role::Admin, true).await;
    let trigger = Arc::new(tokio::sync::Notify::new());
    app.embed_sync_trigger = Some(Arc::clone(&trigger));
    app.service_token =
        Some(ServiceTokenAuth::new(TEST_SERVICE_TOKEN, Role::Admin).expect("valid"));
    let app = Arc::new(app);

    // 1. Cookie session + cross-site Sec-Fetch-Site -> 403 Forbidden JSON!
    let csrf_req = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/admin/embeddings/sync")
        .header(header::COOKIE, &admin_cookie)
        .header("sec-fetch-site", "cross-site")
        .body(Body::empty())
        .unwrap();
    let (status, body) = read_json(router(Arc::clone(&app)).oneshot(csrf_req).await.unwrap()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["status"], 403);
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("Cross-site")
    );

    // 2. Same-origin cookie session -> 200 OK JSON!
    let same_origin_req = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/admin/embeddings/sync")
        .header(header::COOKIE, &admin_cookie)
        .header("sec-fetch-site", "same-origin")
        .body(Body::empty())
        .unwrap();
    let (status, body) = read_json(
        router(Arc::clone(&app))
            .oneshot(same_origin_req)
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["triggered"], true);

    // 3. Verified service bearer token + cross-site header -> 200 OK JSON (server-to-server allowed)!
    let s2s_req = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/admin/embeddings/sync")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .header("sec-fetch-site", "cross-site")
        .body(Body::empty())
        .unwrap();
    let (status, body) = read_json(router(app).oneshot(s2s_req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["triggered"], true);
}

#[tokio::test]
async fn api_v1_plugins_targets_freshness_and_document_check_work_end_to_end() {
    // Arrange
    let app = Arc::new(app_with_service_token(Role::Admin, true));

    // 1. GET /api/v1/plugins/targets
    let targets_req = Request::builder()
        .uri("/api/v1/plugins/targets")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .body(Body::empty())
        .unwrap();
    let (status, body) =
        read_json(router(Arc::clone(&app)).oneshot(targets_req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["shapes"].as_array().is_some_and(|a| a.len() == 5));
    assert!(
        body["targets"]
            .as_array()
            .is_some_and(|a| a.iter().any(|t| t["id"] == "agent-plugin"))
    );

    // 2. POST /api/v1/plugins/freshness with malformed lockfile -> 400 JSON
    let bad_lock = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/plugins/freshness")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"lockfile":"not-json"}"#))
        .unwrap();
    let (status, body) = read_json(router(Arc::clone(&app)).oneshot(bad_lock).await.unwrap()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["status"], 400);

    // 3. POST /api/v1/plugins/preview with empty selection -> 400 JSON
    let empty_preview = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/plugins/preview")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"target":"agent-plugin"}"#))
        .unwrap();
    let (status, _) = read_json(
        router(Arc::clone(&app))
            .oneshot(empty_preview)
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 4. POST /api/v1/documents/check -> 200 JSON with sanitized HTML
    let doc_source = "---\ntype: Runbook\ntitle: Restart\n---\n# Restart\n\n<script>bad()</script>\n\nCheck **logs**.\n";
    let check_req = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/documents/check")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({ "source": doc_source, "path": "runbooks/restart.md" }).to_string(),
        ))
        .unwrap();
    let (status, body) =
        read_json(router(Arc::clone(&app)).oneshot(check_req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["valid"], true);
    assert_eq!(body["title"], "Restart");
    assert_eq!(body["concept_type"], "Runbook");
    let html = body["body_html"].as_str().unwrap_or("");
    assert!(html.contains("<strong>logs</strong>"));
    assert!(!html.contains("<script"));
}

#[tokio::test]
async fn api_v1_admin_tokens_mint_sets_no_store_lists_and_revokes() {
    // Arrange
    let mut app = app_with_service_token(Role::Admin, true);
    app.mcp_tokens = Some(McpTokens::new(McpTokenStore::memory(), Some("acme".into())));
    let app = Arc::new(app);

    // 1. POST /api/v1/admin/tokens -> 201 Created + Cache-Control: no-store
    let mint_req = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/admin/tokens")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .header(SERVICE_ACTOR_HEADER, "alice")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"name":"agent-1","role":"builder"}"#))
        .unwrap();
    let response = router(Arc::clone(&app)).oneshot(mint_req).await.unwrap();
    assert_eq!(
        response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let (status, body) = read_json(response).await;
    assert_eq!(status, StatusCode::CREATED);
    let plaintext = body["token"].as_str().expect("plaintext token");
    assert!(plaintext.starts_with("pgokf_"));
    assert_eq!(body["record"]["name"], "agent-1");
    assert_eq!(body["record"]["role"], "builder");
    assert_eq!(body["record"]["tenant"], "acme");
    assert_eq!(body["record"]["created_by"], "alice");

    // 2. Duplicate mint -> 409 Conflict
    let dup_req = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/admin/tokens")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"name":"agent-1","role":"reader"}"#))
        .unwrap();
    let (status, _) = read_json(router(Arc::clone(&app)).oneshot(dup_req).await.unwrap()).await;
    assert_eq!(status, StatusCode::CONFLICT);

    // 3. GET /api/v1/admin/tokens -> lists record, never leaks plaintext
    let list_req = Request::builder()
        .uri("/api/v1/admin/tokens")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .body(Body::empty())
        .unwrap();
    let (status, body) = read_json(router(Arc::clone(&app)).oneshot(list_req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["managed"], true);
    assert_eq!(body["tokens"].as_array().unwrap().len(), 1);
    assert!(!body.to_string().contains(plaintext));

    // 4. DELETE /api/v1/admin/tokens/agent-1 -> 200 OK, second delete -> 404
    let del_req = Request::builder()
        .method(Method::DELETE)
        .uri("/api/v1/admin/tokens/agent-1")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .body(Body::empty())
        .unwrap();
    let (status, body) = read_json(router(Arc::clone(&app)).oneshot(del_req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["revoked"], true);

    let del_again = Request::builder()
        .method(Method::DELETE)
        .uri("/api/v1/admin/tokens/agent-1")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .body(Body::empty())
        .unwrap();
    let (status, _) = read_json(router(app).oneshot(del_again).await.unwrap()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn api_v1_admin_registry_lists_details_and_mutates_credentials_through_producer() {
    // Arrange
    let repo_id = "8d2e1c4a-0000-4000-8000-0000000000aa";
    let cred_json = r#"{"label":"deploy","type":"github_pat","secret_last4":"a1b2","state":"configured","updated_at":"2026-09-13T10:00:00Z"}"#;
    let detail_json = r#"{"checkout_path":"/srv/checkouts/atlas"}"#;
    let (base, served) = mock_producer(&[
        ("200 OK", cred_json),
        ("200 OK", cred_json),
        ("200 OK", detail_json),
        ("201 Created", ""),
    ])
    .await;
    let mut app = app_with_service_token(Role::Admin, true);
    app.producer = Some(ProducerAdmin::new(&base, "admin-tok").expect("client"));
    app.registry_visible = Some(true);
    app.registry_rows = Some(vec![RegistryRepository {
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
    let app = Arc::new(app);

    // 1. GET /api/v1/admin/registry
    let list_req = Request::builder()
        .uri("/api/v1/admin/registry")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .body(Body::empty())
        .unwrap();
    let (status, body) = read_json(router(Arc::clone(&app)).oneshot(list_req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["rows"][0]["project"], "atlas");
    assert_eq!(body["rows"][0]["credential"]["status"], "configured");

    // 2. GET /api/v1/admin/registry/{id}
    let detail_req = Request::builder()
        .uri(format!("/api/v1/admin/registry/{repo_id}"))
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .body(Body::empty())
        .unwrap();
    let (status, body) =
        read_json(router(Arc::clone(&app)).oneshot(detail_req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["checkout_path"], "/srv/checkouts/atlas");

    // 3. POST /api/v1/admin/registry/{id} set-credential (never echoes secret)
    let canary = "canary-api-v1-secret-999";
    let set_req = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/v1/admin/registry/{repo_id}"))
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({
                "action": "set-credential",
                "label": "deploy",
                "kind": "github_pat",
                "secret": canary,
            })
            .to_string(),
        ))
        .unwrap();
    let (status, body) = read_json(router(app).oneshot(set_req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.to_string().contains(canary));

    let captured = served.await.expect("captured");
    assert_eq!(captured.len(), 4);
}

#[tokio::test]
async fn api_v1_validates_query_parameters_and_unknown_routes_as_json() {
    // Arrange
    let app = Arc::new(app_with_service_token(Role::Admin, true));

    // Bad search mode -> 400 JSON
    let bad_mode = Request::builder()
        .uri("/api/v1/search?q=pg&mode=bogus")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .body(Body::empty())
        .unwrap();
    let (status, body) = read_json(router(Arc::clone(&app)).oneshot(bad_mode).await.unwrap()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["status"], 400);

    // Bad graph edges -> 400 JSON
    let bad_edges = Request::builder()
        .uri("/api/v1/graph?edges=bogus")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .body(Body::empty())
        .unwrap();
    let (status, _) = read_json(router(Arc::clone(&app)).oneshot(bad_edges).await.unwrap()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Oversized bundle detail limit -> 400 JSON
    let bad_limit = Request::builder()
        .uri("/api/v1/bundles/1?limit=9999")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .body(Body::empty())
        .unwrap();
    let (status, _) = read_json(router(Arc::clone(&app)).oneshot(bad_limit).await.unwrap()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Unknown /api/v1 route -> 404 JSON
    let missing = Request::builder()
        .uri("/api/v1/does-not-exist")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .body(Body::empty())
        .unwrap();
    let (status, body) = read_json(router(Arc::clone(&app)).oneshot(missing).await.unwrap()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["status"], 404);

    // Mutually exclusive search `type` + `type_group` -> 400 JSON
    let both_types = Request::builder()
        .uri("/api/v1/search?type=Guide&type_group=documents")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .body(Body::empty())
        .unwrap();
    let (status, body) = read_json(router(app).oneshot(both_types).await.unwrap()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["status"], 400);
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("mutually exclusive")
    );
}

#[tokio::test]
async fn duplicate_authorization_actor_and_role_headers_fail_closed_through_router() {
    // Arrange: Mode::None + valid configured service token
    let app = Arc::new(app_with_service_token(Role::Admin, true));

    // 1. Duplicate Authorization headers (even with valid token) -> 401 JSON (never Mode::None fallback!)
    let dup_auth = Request::builder()
        .uri("/api/v1/plugins/targets")
        .header(header::AUTHORIZATION, "Basic Zm9vOmJhcg==")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .body(Body::empty())
        .unwrap();
    let (status, body) = read_json(router(Arc::clone(&app)).oneshot(dup_auth).await.unwrap()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["status"], 401);

    // 2. Malformed Bearer header -> 401 JSON (never Mode::None fallback!)
    let malformed_bearer = Request::builder()
        .uri("/api/v1/plugins/targets")
        .header(header::AUTHORIZATION, "BearerNoSpace")
        .body(Body::empty())
        .unwrap();
    let (status, body) = read_json(
        router(Arc::clone(&app))
            .oneshot(malformed_bearer)
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["status"], 401);

    // 3. Duplicate X-Pgokf-Actor -> 400 JSON
    let dup_actor = Request::builder()
        .uri("/api/v1/plugins/targets")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .header(SERVICE_ACTOR_HEADER, "alice")
        .header(SERVICE_ACTOR_HEADER, "bob")
        .body(Body::empty())
        .unwrap();
    let (status, body) =
        read_json(router(Arc::clone(&app)).oneshot(dup_actor).await.unwrap()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["status"], 400);

    // 4. Duplicate X-Pgokf-Role -> 400 JSON
    let dup_role = Request::builder()
        .uri("/api/v1/plugins/targets")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .header(SERVICE_ROLE_HEADER, "viewer")
        .header(SERVICE_ROLE_HEADER, "admin")
        .body(Body::empty())
        .unwrap();
    let (status, body) = read_json(router(app).oneshot(dup_role).await.unwrap()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["status"], 400);
}

#[tokio::test]
async fn oversized_api_v1_upload_returns_413_payload_too_large_json() {
    // Arrange: body exceeding UPLOAD_LIMIT (32 MiB + 16 bytes)
    let app = Arc::new(app_with_service_token(Role::Uploader, true));
    let oversized = vec![b'a'; pgokf_service::service::UPLOAD_LIMIT + 16];
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/documents/upload")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {TEST_SERVICE_TOKEN}"),
        )
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(oversized))
        .unwrap();

    // Act
    let (status, body) = read_json(router(app).oneshot(req).await.unwrap()).await;

    // Assert
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(body["error"]["status"], 413);
}
