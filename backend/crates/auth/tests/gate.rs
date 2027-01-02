//! The auth gate over a live axum stack: the two-stage gate (verify,
//! then the session check) admits a verified-and-whitelisted request
//! with its claims injected, and renders the four-field envelope
//! anchored to the owning BFF's error tables on every refusal.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use rushwind_authn::{AuthClaims, Authenticator, AuthnError};
use serde_json::Value;
use tower::ServiceExt;

use auth::{auth_gate, AccessTokenChecker};

/// Accepts exactly one bearer token; everything else refuses.
struct FixedAuthenticator(&'static str);

impl Authenticator for FixedAuthenticator {
    fn scheme(&self) -> &'static str {
        "Bearer"
    }
    fn authenticate_token(&self, token: &str) -> Result<AuthClaims, AuthnError> {
        if token == self.0 {
            let claims: serde_json::Map<String, Value> =
                serde_json::from_value(serde_json::json!({
                    "sub": "alice", "uid": 7, "tid": 3, "jti": "jti-1", "roc": ["editor"]
                }))
                .unwrap();
            Ok(AuthClaims(claims))
        } else {
            Err(AuthnError::Unauthenticated)
        }
    }
    fn create_identity(&self, _claims: &AuthClaims) -> Result<String, AuthnError> {
        Ok("minted".into())
    }
}

/// The session stage: `jti-1` whitelisted, `jti-revoked` off the
/// whitelist, `jti-blocked` on the blacklist.
struct FixedChecker;

#[async_trait::async_trait]
impl AccessTokenChecker for FixedChecker {
    async fn is_valid_access_token(&self, _uid: i64, jti: &str, _token: &str) -> bool {
        jti == "jti-1"
    }
    async fn is_blocked_access_token(&self, jti: &str) -> bool {
        jti == "jti-blocked"
    }
}

fn app(package: &'static str) -> Router {
    let auth: Arc<dyn Authenticator> = Arc::new(FixedAuthenticator("good-token"));
    let checker: Arc<dyn AccessTokenChecker + 'static> = Arc::new(FixedChecker);
    Router::new()
        .route(
            "/probe",
            get(|req: axum::extract::Request| async move {
                let claims = req.extensions().get::<AuthClaims>();
                match claims {
                    // The axum build carries no json feature — hand-roll
                    // the body.
                    Some(c) => (
                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                        serde_json::to_string(&serde_json::Value::Object(c.0.clone()))
                            .unwrap_or_default(),
                    )
                        .into_response(),
                    None => "missing".into_response(),
                }
            }),
        )
        .layer(axum::middleware::from_fn(move |req, next| {
            let auth = Arc::clone(&auth);
            let checker = Arc::clone(&checker);
            async move { auth_gate(auth, checker, package, req, next).await }
        }))
}

async fn body_json(body: Body) -> Value {
    let bytes = axum::body::to_bytes(body, 1 << 20).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn get_with_bearer(token: Option<&str>) -> axum::http::Response<Body> {
    let mut builder = Request::builder().method("GET").uri("/probe");
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    app("admin.service.v1")
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn a_valid_whitelisted_request_passes_with_claims_injected() {
    let resp = get_with_bearer(Some("good-token")).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let claims = body_json(resp.into_body()).await;
    assert_eq!(claims["uid"], 7);
    assert_eq!(claims["tid"], 3);
    assert_eq!(claims["sub"], "alice");
    assert_eq!(claims["roc"][0], "editor");
}

#[tokio::test]
async fn a_missing_bearer_renders_the_missing_credential_envelope() {
    let resp = get_with_bearer(None).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let body = body_json(resp.into_body()).await;
    assert_eq!(body["code"], 401);
    assert_eq!(body["reason"], "UNAUTHORIZED");
    assert_eq!(body["message"], "missing bearer token");
}

#[tokio::test]
async fn an_unverifiable_bearer_renders_the_expired_envelope() {
    let resp = get_with_bearer(Some("forged")).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let body = body_json(resp.into_body()).await;
    assert_eq!(body["message"], "access token expired");
    assert_eq!(body["reason"], "UNAUTHORIZED");
}

#[tokio::test]
async fn a_session_miss_answers_like_an_expired_token() {
    // Off the whitelist (revoked/expired row).
    let resp = get_with_bearer(Some("good-token-for-jti-revoked")).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        body_json(resp.into_body()).await["message"],
        "access token expired"
    );
}

#[tokio::test]
async fn a_malformed_authorization_header_still_refuses() {
    let resp = app("admin.service.v1")
        .oneshot(
            Request::builder()
                .uri("/probe")
                .header("authorization", "good-token") // no scheme
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    // A foreign scheme refuses the same way.
    let resp = app("admin.service.v1")
        .oneshot(
            Request::builder()
                .uri("/probe")
                .header("authorization", "Basic Zm9v")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_app_package_anchors_the_same_envelope() {
    // The app BFF's table carries the same UNAUTHORIZED anchor — the
    // gate body is deployment-shared, only the package differs.
    let auth: Arc<dyn Authenticator> = Arc::new(FixedAuthenticator("good-token"));
    let checker: Arc<dyn AccessTokenChecker + 'static> = Arc::new(FixedChecker);
    let app =
        Router::new()
            .route("/probe", get(|| async { "x" }))
            .layer(axum::middleware::from_fn(move |req, next| {
                let auth = Arc::clone(&auth);
                let checker = Arc::clone(&checker);
                async move { auth_gate(auth, checker, "app.service.v1", req, next).await }
            }));
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/probe")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let body = body_json(resp.into_body()).await;
    assert_eq!(body["code"], 401);
    assert_eq!(body["reason"], "UNAUTHORIZED");
}
