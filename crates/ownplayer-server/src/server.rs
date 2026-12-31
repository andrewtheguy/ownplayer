use std::sync::Arc;

use anyhow::Context;
use axum::extract::{FromRequest, FromRequestParts, Request};
use axum::http::Uri;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Router, middleware};
use log::info;
use ownplayer_core::API_PREFIX;
use ownplayer_core::p2p::iroh::EndpointId;
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use crate::error::AppError;
use crate::p2p::P2pConfig;
use crate::s3::S3;
use crate::uploads::{self, Uploads};
use crate::{assets, audio, auth, p2p, player, shows, status, summaries};

#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    pub s3: S3,
    /// `None` when no bucket is set for them.
    pub uploads: Option<Uploads>,
    pub site_password: Arc<str>,
    /// `auth::expected_token(site_password)`, computed once.
    pub auth_token: Arc<str>,
    /// The endpoint this server is also served on; set by [`serve`] once it
    /// is bound.
    pub p2p_endpoint_id: Option<EndpointId>,
}

impl AppState {
    pub fn new(pool: PgPool, s3: S3, uploads: Option<Uploads>, site_password: &str) -> Self {
        Self {
            pool,
            s3,
            uploads,
            site_password: site_password.into(),
            auth_token: auth::expected_token(site_password).into(),
            p2p_endpoint_id: None,
        }
    }
}

/// `axum::extract::Path` with a JSON 422 rejection.
#[derive(FromRequestParts)]
#[from_request(via(axum::extract::Path), rejection(AppError))]
pub struct ApiPath<T>(pub T);

/// `axum::extract::Query` with a JSON 422 rejection.
#[derive(FromRequestParts)]
#[from_request(via(axum::extract::Query), rejection(AppError))]
pub struct ApiQuery<T>(pub T);

/// `axum::Json` with a JSON 422 rejection.
#[derive(FromRequest)]
#[from_request(via(axum::Json), rejection(AppError))]
pub struct ApiJson<T>(pub T);

/// `axum::Form` with a JSON 422 rejection.
#[derive(FromRequest)]
#[from_request(via(axum::Form), rejection(AppError))]
pub struct ApiForm<T>(pub T);

/// Reject a database id below 1 the way a malformed path is rejected.
pub fn positive_id(id: i32) -> Result<i32, AppError> {
    if id < 1 {
        return Err(AppError::unprocessable("id must be >= 1"));
    }
    Ok(id)
}

/// Validate an optional `limit` query parameter against `1..=50`.
pub fn limit_param(limit: Option<i64>, default: i64) -> Result<i64, AppError> {
    let limit = limit.unwrap_or(default);
    if !(1..=50).contains(&limit) {
        return Err(AppError::unprocessable("limit must be between 1 and 50"));
    }
    Ok(limit)
}

/// The rest of `path` after [`API_PREFIX`], or `None` for a path outside the
/// served API version.
pub fn api_path(path: &str) -> Option<&str> {
    path.strip_prefix(API_PREFIX)
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Unknown paths of the served API version are JSON 404s; everything else is
/// the SPA.
async fn fallback(uri: Uri) -> Response {
    if api_path(uri.path()).is_some() {
        return AppError::NotFound("not found").into_response();
    }
    assets::static_handler(uri).await
}

/// Answer 400 for an `/api/*` path outside the served version.
async fn api_version_gate(req: Request, next: Next) -> Response {
    let path = req.uri().path();
    if path.starts_with("/api/") && api_path(path).is_none() {
        return AppError::UnsupportedApiVersion.into_response();
    }
    next.run(req).await
}

/// The public JSON API, mounted at [`API_PREFIX`].
fn api_router() -> Router<AppState> {
    Router::new()
        .route("/auth/login", post(auth::api_login))
        .route("/status", get(status::get_status))
        .route("/shows/stations", get(shows::list_stations))
        .route("/shows/stations/{station}/shows", get(shows::list_shows))
        .route("/shows/favorites", get(shows::list_favorites))
        .route("/shows/{show_id}", get(shows::get_show))
        .route(
            "/shows/{show_id}/favorite",
            post(shows::add_favorite).delete(shows::remove_favorite),
        )
        .route(
            "/shows/{show_id}/recent-episodes",
            get(shows::list_recent_episodes),
        )
        .route("/shows/{show_id}/months", get(shows::list_months))
        .route(
            "/shows/{show_id}/months/{year}/{month}/episodes",
            get(shows::list_episodes),
        )
        .route("/shows/episodes/{episode_id}", get(shows::get_episode))
        .route(
            "/shows/episodes/{episode_id}/audio_url",
            get(audio::audio_url),
        )
        .route(
            "/shows/episodes/{episode_id}/audio",
            get(audio::stream_audio),
        )
        .route(
            "/shows/episodes/{episode_id}/chapter_summaries",
            get(summaries::list_chapter_summaries),
        )
        .route("/player/session/claim", post(player::claim_session))
        .route("/player/session/validate", post(player::validate_session))
        .route(
            "/player/episodes/{episode_id}/progress",
            get(player::get_progress)
                .post(player::save_progress)
                .delete(player::delete_progress),
        )
        .route(
            "/player/recent-completed",
            get(player::list_recent_completed),
        )
        .route("/player/in-progress", get(player::list_in_progress))
        .route(
            "/uploads",
            get(uploads::list_uploads)
                .post(uploads::create_upload)
                .delete(uploads::delete_upload),
        )
        .route("/uploads/audio", get(uploads::stream_upload))
        .route(
            "/uploads/progress",
            get(uploads::get_progress).post(uploads::save_progress),
        )
}

pub fn router(state: AppState) -> Router {
    Router::new()
        // Internal: HTML login form and browser auth cookie.
        .route("/login", get(auth::login_page).post(auth::login_submit))
        .nest(API_PREFIX, api_router())
        .fallback(fallback)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::site_password_gate,
        ))
        // Outermost, so it answers with or without credentials: a client
        // built for another API version, or for none, learns it is
        // incompatible instead of being asked to sign in.
        .layer(middleware::from_fn(api_version_gate))
        .with_state(state)
}

/// Serve on `host:port` and, with `p2p`, over iroh as well, until SIGINT or
/// SIGTERM. Both get the same router, so the same auth gate.
pub async fn serve(
    mut state: AppState,
    host: &str,
    port: u16,
    p2p: Option<P2pConfig>,
) -> anyhow::Result<()> {
    let addr = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| format!("failed to bind to {addr}"))?;
    info!("listening on http://{addr}");
    let p2p = match p2p {
        Some(config) => Some(p2p::bind(config).await?),
        None => None,
    };
    state.p2p_endpoint_id = p2p.as_ref().map(|(endpoint, _)| endpoint.id());

    // One signal stops both servers.
    let shutdown = CancellationToken::new();
    tokio::spawn({
        let shutdown = shutdown.clone();
        async move {
            shutdown_signal().await;
            shutdown.cancel();
        }
    });
    let http = axum::serve(listener, router(state.clone()))
        .with_graceful_shutdown(shutdown.clone().cancelled_owned());
    let Some((endpoint, p2p_listener)) = p2p else {
        return http.await.context("server error");
    };
    let p2p =
        axum::serve(p2p_listener, router(state)).with_graceful_shutdown(shutdown.cancelled_owned());
    let served = tokio::try_join!(http.into_future(), p2p.into_future());
    // After the streams are done, so their last responses get out.
    endpoint.close().await;
    served.map(|_| ()).context("server error")
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
    info!("shutting down");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positive_id_rejects_zero_and_negatives() {
        assert_eq!(positive_id(1).unwrap(), 1);
        assert!(matches!(positive_id(0), Err(AppError::Unprocessable(_))));
        assert!(matches!(positive_id(-5), Err(AppError::Unprocessable(_))));
    }

    #[test]
    fn api_path_is_relative_to_the_served_version() {
        assert_eq!(api_path("/api/v1/shows/stations"), Some("/shows/stations"));
        assert_eq!(api_path("/api/v1"), Some(""));
        for outside in ["/api/v10/shows", "/api/v2/shows", "/api/shows", "/stations"] {
            assert_eq!(api_path(outside), None, "{outside}");
        }
    }

    #[tokio::test]
    async fn other_api_versions_are_400_with_or_without_auth() {
        use crate::test_support::{authed_request, body_json, test_state};
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;

        let expected = serde_json::json!({
            "detail": "unsupported api version, this server serves /api/v1"
        });
        for path in [
            "/api/shows/stations",
            "/api/auth/login",
            "/api/v0/shows/stations",
            "/api/v2/shows/stations",
            "/api/v10/shows/stations",
            "/api/v1x/shows/stations",
            "/api/",
        ] {
            let request = || Request::get(path).body(Body::empty()).unwrap();
            let unauthenticated = router(test_state()).oneshot(request()).await.unwrap();
            for response in [unauthenticated, authed_request(request()).await] {
                assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
                assert_eq!(body_json(response).await, expected, "{path}");
            }
        }
    }

    #[test]
    fn limit_param_defaults_and_bounds() {
        assert_eq!(limit_param(None, 20).unwrap(), 20);
        assert_eq!(limit_param(Some(1), 20).unwrap(), 1);
        assert_eq!(limit_param(Some(50), 20).unwrap(), 50);
        for bad in [0, 51, -1] {
            assert!(limit_param(Some(bad), 20).is_err(), "{bad}");
        }
    }
}
