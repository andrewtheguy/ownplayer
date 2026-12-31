//! What this server is, for a client's status view. `/api/v1/status`.

use axum::Json;
use axum::extract::State;
use serde::Serialize;

use crate::server::AppState;

#[derive(Serialize)]
pub struct Status {
    version: &'static str,
    /// The iroh endpoint ID clients dial; `null` without `--p2p`.
    p2p_endpoint_id: Option<String>,
    /// Whether `/api/v1/uploads` has a bucket to work with.
    uploads_enabled: bool,
}

pub async fn get_status(State(state): State<AppState>) -> Json<Status> {
    Json(Status {
        version: env!("CARGO_PKG_VERSION"),
        p2p_endpoint_id: state.p2p_endpoint_id.map(|id| id.to_string()),
        uploads_enabled: state.uploads.is_some(),
    })
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use ownplayer_core::p2p::iroh::SecretKey;
    use serde_json::json;
    use tower::ServiceExt;

    use crate::server::router;
    use crate::test_support::{authed_get, body_json, test_state};

    const PATH: &str = "/api/v1/status";

    #[tokio::test]
    async fn status_is_behind_the_gate() {
        let request = Request::get(PATH).body(Body::empty()).unwrap();
        let response = router(test_state()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn status_reports_the_version_and_no_endpoint_without_p2p() {
        assert_eq!(
            authed_get(PATH).await,
            (
                StatusCode::OK,
                json!({
                    "version": env!("CARGO_PKG_VERSION"),
                    "p2p_endpoint_id": null,
                    "uploads_enabled": false,
                })
            )
        );
    }

    #[tokio::test]
    async fn status_reports_the_endpoint_id_with_p2p() {
        let id = SecretKey::generate().public();
        let mut state = test_state();
        state.p2p_endpoint_id = Some(id);
        let token = state.auth_token.clone();
        let request = Request::get(PATH)
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = router(state).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            body_json(response).await["p2p_endpoint_id"],
            json!(id.to_string())
        );
    }
}
