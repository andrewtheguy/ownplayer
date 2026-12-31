//! The only place that builds API URLs and attaches headers. Every request
//! carries `Authorization: Bearer <site token>`; `X-Player-Session` goes only
//! on the calls the player session protects (validate, and saving or deleting
//! progress), never on browse, audio or sign-in.

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use ownplayer_core::API_PREFIX;
use ownplayer_core::p2p::install_crypto_provider;
use reqwest::header::{ACCEPT, CONTENT_LENGTH, CONTENT_TYPE};
use reqwest::{Body, Method, RequestBuilder, Url};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::io::AsyncReadExt;
use tokio_util::io::{InspectReader, ReaderStream};

use crate::catalog::{
    ChapterSummary, EpisodeDetail, Episodes, FavoriteShow, Months, Progress, ProgressRequest,
    RecentEpisode, RecentShowEpisodes, ServerStatus, Show, Station, TrackId, Upload, Uploads,
};

pub const UNSUPPORTED_API_VERSION_MESSAGE: &str =
    "This app and the server use different API versions. Update the app or the server.";

/// How long sending a file may take, in place of the client's own limit: one
/// that no longer moves is given up by whoever sends it.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiErrorKind {
    Unauthorized,
    SessionDisplaced,
    NotFound,
    UnsupportedApiVersion,
    UpstreamFailure,
    Http,
    Transport,
    Decoding,
}

/// A request that failed; its text is for the user.
#[derive(Clone, Debug, thiserror::Error)]
#[error("{message}")]
pub struct ApiError {
    pub kind: ApiErrorKind,
    /// The HTTP status, or 0 when there was no answer.
    pub status: u16,
    message: String,
}

impl ApiError {
    fn status(kind: ApiErrorKind, status: u16) -> Self {
        let message = match kind {
            ApiErrorKind::Unauthorized => "Session expired. Please sign in again.".to_owned(),
            ApiErrorKind::SessionDisplaced => "Another device took over playback.".to_owned(),
            ApiErrorKind::NotFound => "Not found.".to_owned(),
            ApiErrorKind::UnsupportedApiVersion => UNSUPPORTED_API_VERSION_MESSAGE.to_owned(),
            ApiErrorKind::UpstreamFailure => "Upstream service is unavailable.".to_owned(),
            _ => format!("Request failed (HTTP {status})."),
        };
        Self {
            kind,
            status,
            message,
        }
    }

    fn transport(error: &reqwest::Error) -> Self {
        Self {
            kind: ApiErrorKind::Transport,
            status: 0,
            message: transport_message(error),
        }
    }

    fn decoding() -> Self {
        Self {
            kind: ApiErrorKind::Decoding,
            status: 0,
            message: "Could not parse server response.".to_owned(),
        }
    }
}

/// Why a request got no answer, in words for the user. reqwest's own text
/// leads with the URL and a chain of wrappers; what went wrong is at the end
/// of that chain.
pub(crate) fn transport_message(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        return "The request timed out.".to_owned();
    }
    if error.is_connect() {
        return "Could not reach the server.".to_owned();
    }
    let mut cause: &dyn std::error::Error = error;
    while let Some(next) = cause.source() {
        cause = next;
    }
    cause.to_string()
}

/// The start of every HTTP client of this app: TLS with the crypto provider
/// iroh uses, and no proxy. The bridge of a P2P session is a loopback address:
/// a system proxy must never be asked for it, and a host given by URL is
/// reached the same way.
pub fn http_client() -> reqwest::ClientBuilder {
    install_crypto_provider();
    reqwest::Client::builder().no_proxy()
}

/// The URL of an API path such as `shows/stations` on `host`.
pub fn api_url(host: &Url, path: &str) -> String {
    format!("{}{API_PREFIX}/{path}", host.as_str().trim_end_matches('/'))
}

/// A client for one sign-in: a host and its site token.
#[derive(Clone)]
pub struct Api {
    http: reqwest::Client,
    host: Url,
    token: String,
    unsupported_api_version: Rc<dyn Fn()>,
}

impl Api {
    /// `unsupported_api_version` is called when the server answers 400, which
    /// it does for nothing but a version it does not serve: the session ends
    /// there, for every caller.
    pub fn new(
        http: reqwest::Client,
        host: Url,
        token: String,
        unsupported_api_version: Rc<dyn Fn()>,
    ) -> Self {
        Self {
            http,
            host,
            token,
            unsupported_api_version,
        }
    }

    pub fn host(&self) -> &Url {
        &self.host
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub async fn status(&self) -> Result<ServerStatus, ApiError> {
        self.get("status").await
    }

    pub async fn stations(&self) -> Result<Vec<Station>, ApiError> {
        #[derive(Deserialize)]
        struct Response {
            stations: Vec<Station>,
        }
        let response: Response = self.get("shows/stations").await?;
        Ok(response.stations)
    }

    pub async fn shows(&self, station: &str) -> Result<Vec<Show>, ApiError> {
        #[derive(Deserialize)]
        struct Response {
            shows: Vec<Show>,
        }
        let path = format!("shows/stations/{}/shows", urlencoding::encode(station));
        let response: Response = self.get(&path).await?;
        Ok(response.shows)
    }

    pub async fn favorites(&self) -> Result<Vec<FavoriteShow>, ApiError> {
        #[derive(Deserialize)]
        struct Response {
            favorites: Vec<FavoriteShow>,
        }
        let response: Response = self.get("shows/favorites").await?;
        Ok(response.favorites)
    }

    pub async fn add_favorite(&self, show_id: i64) -> Result<(), ApiError> {
        let path = format!("shows/{show_id}/favorite");
        self.request(Method::POST, &path, None, None).await?;
        Ok(())
    }

    pub async fn remove_favorite(&self, show_id: i64) -> Result<(), ApiError> {
        let path = format!("shows/{show_id}/favorite");
        self.request(Method::DELETE, &path, None, None).await?;
        Ok(())
    }

    pub async fn recent_show_episodes(
        &self,
        show_id: i64,
        limit: u32,
    ) -> Result<RecentShowEpisodes, ApiError> {
        self.get(&format!("shows/{show_id}/recent-episodes?limit={limit}"))
            .await
    }

    pub async fn months(&self, show_id: i64) -> Result<Months, ApiError> {
        self.get(&format!("shows/{show_id}/months")).await
    }

    pub async fn episodes(
        &self,
        show_id: i64,
        year: i32,
        month: u32,
    ) -> Result<Episodes, ApiError> {
        self.get(&format!("shows/{show_id}/months/{year}/{month}/episodes"))
            .await
    }

    pub async fn episode_detail(&self, episode_id: i64) -> Result<EpisodeDetail, ApiError> {
        self.get(&format!("shows/episodes/{episode_id}")).await
    }

    pub async fn chapter_summaries(
        &self,
        episode_id: i64,
    ) -> Result<Vec<ChapterSummary>, ApiError> {
        #[derive(Deserialize)]
        struct Response {
            summaries: Vec<ChapterSummary>,
        }
        let path = format!("shows/episodes/{episode_id}/chapter_summaries");
        let response: Response = self.get(&path).await?;
        Ok(response.summaries)
    }

    /// The track's audio file, downloaded whole before playback.
    pub fn audio_url(&self, track: &TrackId) -> String {
        let path = match track {
            TrackId::Episode(id) => format!("shows/episodes/{id}/audio"),
            TrackId::Upload(key) => format!("uploads/audio?key={}", urlencoding::encode(key)),
        };
        api_url(&self.host, &path)
    }

    pub async fn progress(&self, track: &TrackId) -> Result<Progress, ApiError> {
        self.get(&progress_path(track)).await
    }

    pub async fn uploads(&self) -> Result<Uploads, ApiError> {
        self.get("uploads").await
    }

    /// Send `length` bytes of `file` as an upload called `filename`. `sent`
    /// counts them as they go.
    pub async fn upload(
        &self,
        filename: &str,
        file: tokio::fs::File,
        length: u64,
        sent: Arc<AtomicU64>,
    ) -> Result<Upload, ApiError> {
        let path = format!("uploads?filename={}", urlencoding::encode(filename));
        let counted = InspectReader::new(file.take(length), move |bytes: &[u8]| {
            sent.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        });
        let request = self
            .start(Method::POST, &path)
            .timeout(UPLOAD_TIMEOUT)
            .header(CONTENT_TYPE, "application/octet-stream")
            .header(CONTENT_LENGTH, length)
            .body(Body::wrap_stream(ReaderStream::with_capacity(
                counted,
                64 * 1024,
            )));
        decode(&self.send(request).await?)
    }

    /// Delete an upload and its saved position; one already gone is no error.
    pub async fn delete_upload(&self, key: &str) -> Result<(), ApiError> {
        let path = format!("uploads?key={}", urlencoding::encode(key));
        self.request(Method::DELETE, &path, None, None).await?;
        Ok(())
    }

    pub async fn recent_completed(&self, limit: u32) -> Result<Vec<RecentEpisode>, ApiError> {
        self.recent(&format!("player/recent-completed?limit={limit}"))
            .await
    }

    pub async fn in_progress(&self, limit: u32) -> Result<Vec<RecentEpisode>, ApiError> {
        self.recent(&format!("player/in-progress?limit={limit}"))
            .await
    }

    pub async fn delete_progress(
        &self,
        episode_id: i64,
        player_token: &str,
    ) -> Result<(), ApiError> {
        let path = progress_path(&TrackId::Episode(episode_id));
        self.request(Method::DELETE, &path, None, Some(player_token))
            .await?;
        Ok(())
    }

    /// Claim the server's one player session; the answer is its token.
    pub async fn claim_session(&self) -> Result<String, ApiError> {
        #[derive(Deserialize)]
        struct Response {
            session_token: String,
        }
        let body = self
            .request(Method::POST, "player/session/claim", None, None)
            .await?;
        let response: Response = decode(&body)?;
        Ok(response.session_token)
    }

    pub async fn validate_session(&self, player_token: &str) -> Result<(), ApiError> {
        self.request(
            Method::POST,
            "player/session/validate",
            None,
            Some(player_token),
        )
        .await?;
        Ok(())
    }

    pub async fn save_progress(
        &self,
        track: &TrackId,
        player_token: &str,
        progress: &ProgressRequest,
    ) -> Result<(), ApiError> {
        let path = progress_path(track);
        self.request(Method::POST, &path, Some(progress), Some(player_token))
            .await?;
        Ok(())
    }

    async fn recent(&self, path: &str) -> Result<Vec<RecentEpisode>, ApiError> {
        #[derive(Deserialize)]
        struct Response {
            episodes: Vec<RecentEpisode>,
        }
        let response: Response = self.get(path).await?;
        Ok(response.episodes)
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, ApiError> {
        decode(&self.request(Method::GET, path, None, None).await?)
    }

    /// A request with what every one carries.
    fn start(&self, method: Method, path: &str) -> RequestBuilder {
        self.http
            .request(method, api_url(&self.host, path))
            .bearer_auth(&self.token)
            .header(ACCEPT, "application/json")
    }

    /// Send one request and return the body of a successful answer.
    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<&ProgressRequest>,
        player_token: Option<&str>,
    ) -> Result<Vec<u8>, ApiError> {
        let mut request = self.start(method, path);
        if let Some(player_token) = player_token {
            request = request.header("X-Player-Session", player_token);
        }
        if let Some(body) = body {
            let json = serde_json::to_vec(body).map_err(|_| ApiError::decoding())?;
            request = request.header(CONTENT_TYPE, "application/json").body(json);
        }
        self.send(request).await
    }

    async fn send(&self, request: RequestBuilder) -> Result<Vec<u8>, ApiError> {
        let response = request
            .send()
            .await
            .map_err(|error| ApiError::transport(&error))?;
        let status = response.status();
        let data = response
            .bytes()
            .await
            .map_err(|error| ApiError::transport(&error))?;
        if status.is_success() {
            return Ok(data.to_vec());
        }
        let kind = match status.as_u16() {
            // The server uses 400 for nothing else; malformed input is 422.
            400 => {
                (self.unsupported_api_version)();
                ApiErrorKind::UnsupportedApiVersion
            }
            401 => ApiErrorKind::Unauthorized,
            404 => ApiErrorKind::NotFound,
            409 => ApiErrorKind::SessionDisplaced,
            502 => ApiErrorKind::UpstreamFailure,
            _ => ApiErrorKind::Http,
        };
        let mut error = ApiError::status(kind, status.as_u16());
        // What the server will not take, it gives a reason for.
        if status.as_u16() == 422
            && let Ok(refusal) = serde_json::from_slice::<Refusal>(&data)
        {
            error.message = refusal.detail;
        }
        Err(error)
    }
}

/// The body of the server's errors.
#[derive(Deserialize)]
struct Refusal {
    detail: String,
}

fn progress_path(track: &TrackId) -> String {
    match track {
        TrackId::Episode(id) => format!("player/episodes/{id}/progress"),
        TrackId::Upload(key) => format!("uploads/progress?key={}", urlencoding::encode(key)),
    }
}

fn decode<T: DeserializeOwned>(body: &[u8]) -> Result<T, ApiError> {
    serde_json::from_slice(body).map_err(|_| ApiError::decoding())
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use ownplayer_desktop_base::testing::run;

    use super::*;
    use crate::testing::{FakeServer, Reply};

    fn client(server: &FakeServer) -> Api {
        Api::new(
            server.client(),
            server.url(),
            "site-token".to_owned(),
            Rc::new(|| {}),
        )
    }

    #[test]
    fn every_request_is_under_the_api_version_with_the_bearer_token() {
        run(async {
            let server =
                FakeServer::new(|_| Reply::json(r#"{"stations":[{"id":"rthk1","show_count":2}]}"#));

            let stations = client(&server).stations().await.unwrap();

            let calls = server.calls();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].path, "/api/v1/shows/stations");
            assert_eq!(calls[0].authorization.as_deref(), Some("Bearer site-token"));
            assert_eq!(calls[0].player_session, None);
            assert_eq!(stations.len(), 1);
            assert_eq!(stations[0].id, "rthk1");
        });
    }

    #[test]
    fn host_with_a_trailing_slash_or_path_still_builds_the_same_url() {
        assert_eq!(
            api_url(&Url::parse("http://h:1/").unwrap(), "status"),
            "http://h:1/api/v1/status"
        );
        assert_eq!(
            api_url(&Url::parse("https://h/base/").unwrap(), "status"),
            "https://h/base/api/v1/status"
        );
    }

    #[test]
    fn player_session_header_goes_only_on_protected_calls() {
        run(async {
            let server = FakeServer::new(|call| {
                if call.path.ends_with("/claim") {
                    Reply::json(r#"{"session_token":"p1"}"#)
                } else {
                    Reply::json(r#"{"status":"ok"}"#)
                }
            });
            let client = client(&server);
            let progress = ProgressRequest {
                position_ms: 1000,
                duration_ms: Some(2000),
                completed: false,
            };

            assert_eq!(client.claim_session().await.unwrap(), "p1");
            client.validate_session("p1").await.unwrap();
            client
                .save_progress(&TrackId::Episode(7), "p1", &progress)
                .await
                .unwrap();
            client.delete_progress(7, "p1").await.unwrap();
            client.add_favorite(3).await.unwrap();

            let calls = server.calls();
            let sessions: Vec<_> = calls.iter().map(|c| c.player_session.as_deref()).collect();
            assert_eq!(sessions, [None, Some("p1"), Some("p1"), Some("p1"), None]);
            assert_eq!(
                calls[2].body,
                r#"{"position_ms":1000,"duration_ms":2000,"completed":false}"#
            );
            assert_eq!(calls[3].method, "DELETE");
        });
    }

    #[test]
    fn statuses_become_typed_errors() {
        run(async {
            for (status, kind) in [
                (401, ApiErrorKind::Unauthorized),
                (404, ApiErrorKind::NotFound),
                (409, ApiErrorKind::SessionDisplaced),
                (502, ApiErrorKind::UpstreamFailure),
                (500, ApiErrorKind::Http),
            ] {
                let server = FakeServer::new(move |_| Reply::Status(status));

                let error = client(&server).stations().await.unwrap_err();

                assert_eq!(error.kind, kind);
                assert_eq!(error.status, status);
            }
        });
    }

    #[test]
    fn a_400_ends_the_session_as_a_version_mismatch() {
        run(async {
            let server = FakeServer::new(|_| Reply::Status(400));
            let ended = Rc::new(Cell::new(0));
            let counter = ended.clone();
            let client = Api::new(
                server.client(),
                server.url(),
                "site-token".to_owned(),
                Rc::new(move || counter.set(counter.get() + 1)),
            );

            let error = client.status().await.unwrap_err();

            assert_eq!(error.kind, ApiErrorKind::UnsupportedApiVersion);
            assert_eq!(ended.get(), 1);
        });
    }

    #[test]
    fn an_unreachable_server_is_a_transport_error() {
        run(async {
            let server = FakeServer::new(|_| Reply::Drop);

            let error = client(&server).status().await.unwrap_err();

            assert_eq!(error.kind, ApiErrorKind::Transport);
        });
    }

    #[test]
    fn an_unreadable_body_is_a_decoding_error() {
        run(async {
            let server = FakeServer::new(|_| Reply::json("<html>"));

            let error = client(&server).status().await.unwrap_err();

            assert_eq!(error.kind, ApiErrorKind::Decoding);
        });
    }

    #[test]
    fn station_names_are_escaped_in_the_path() {
        run(async {
            let server = FakeServer::new(|_| Reply::json(r#"{"shows":[]}"#));

            client(&server).shows("a b/c").await.unwrap();

            let calls = server.calls();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].path, "/api/v1/shows/stations/a%20b%2Fc/shows");
        });
    }

    async fn upload_of(server: &FakeServer, contents: &[u8]) -> (Result<Upload, ApiError>, u64) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.mp3");
        std::fs::write(&path, contents).unwrap();
        let file = tokio::fs::File::open(&path).await.unwrap();
        let sent = Arc::new(AtomicU64::new(0));
        let result = client(server)
            .upload("戲曲 & 1.mp3", file, contents.len() as u64, sent.clone())
            .await;
        (result, sent.load(Ordering::Relaxed))
    }

    #[test]
    fn a_file_is_sent_whole_and_counted() {
        run(async {
            let server = FakeServer::new(|_| {
                Reply::json(
                    r#"{"key":"2026/12/28/153000-a.mp3","filename":"a.mp3","uploaded_at":"2026-12-28T15:30:00Z"}"#,
                )
            });
            // More than one read of the file.
            let contents = "0123456789".repeat(30_000);

            let (upload, sent) = upload_of(&server, contents.as_bytes()).await;

            assert_eq!(upload.unwrap().key, "2026/12/28/153000-a.mp3");
            assert_eq!(sent, contents.len() as u64);
            let calls = server.calls();
            assert_eq!(calls[0].method, "POST");
            assert_eq!(
                calls[0].path,
                "/api/v1/uploads?filename=%E6%88%B2%E6%9B%B2%20%26%201.mp3"
            );
            assert_eq!(calls[0].body, contents);
            assert_eq!(calls[0].player_session, None);
        });
    }

    #[test]
    fn a_refused_upload_says_why() {
        run(async {
            let server = FakeServer::new(|_| Reply::Refused("file name is too long"));

            let (upload, _) = upload_of(&server, b"x").await;

            assert_eq!(upload.unwrap_err().to_string(), "file name is too long");
        });
    }

    #[test]
    fn an_upload_is_named_by_its_key_in_the_query() {
        run(async {
            let server = FakeServer::new(|_| {
                Reply::json(
                    r#"{"position_ms":0,"duration_ms":null,"completed":false,"last_played_at":null}"#,
                )
            });
            let client = client(&server);
            let track = TrackId::Upload("2026/12/28/153000-a b.mp3".to_owned());
            let key = "2026%2F12%2F28%2F153000-a%20b.mp3";

            client.progress(&track).await.unwrap();
            client
                .delete_upload("2026/12/28/153000-a b.mp3")
                .await
                .unwrap();

            let paths: Vec<_> = server.calls().iter().map(|c| c.path.clone()).collect();
            assert_eq!(
                paths,
                [
                    format!("/api/v1/uploads/progress?key={key}"),
                    format!("/api/v1/uploads?key={key}"),
                ]
            );
            assert!(
                client
                    .audio_url(&track)
                    .ends_with(&format!("/api/v1/uploads/audio?key={key}"))
            );
        });
    }
}
