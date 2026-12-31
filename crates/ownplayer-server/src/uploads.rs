//! Audio uploaded by the user. `/api/v1/uploads*`.
//!
//! Uploads live in a bucket of their own, which the server reads and writes,
//! under one folder. The key is all there is to an upload: it holds when the
//! file was uploaded and what it was called, so there is no sidecar and no
//! table. Only the playback position is in Postgres.

use std::collections::HashMap;
use std::time::Duration;

use aws_sdk_s3::config::StalledStreamProtectionConfig;
use aws_sdk_s3::config::timeout::TimeoutConfig;
use aws_sdk_s3::error::{DisplayErrorContext, SdkError};
use aws_sdk_s3::primitives::ByteStream;
use axum::Json;
use axum::body::{Body, HttpBody};
use axum::extract::State;
use axum::http::{HeaderMap, header};
use axum::response::Response;
use chrono::{DateTime, NaiveDateTime, SubsecRound, TimeDelta, Utc};
use futures::TryStreamExt;
use http_body_util::StreamBody;
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, PgConnection};
use sync_wrapper::SyncStream;

use crate::audio::{audio_type, proxy_object};
use crate::error::AppError;
use crate::player::{ProgressRequest, ProgressResponse, session_token, touch_session};
use crate::s3::{S3, error_code};
use crate::server::{ApiJson, ApiQuery, AppState};
use crate::shows::{OK, StatusOk};

/// `2026/12/28/153000`, in UTC, so that S3 lists uploads oldest first.
const TIME_FORMAT: &str = "%Y/%m/%d/%H%M%S";
const TIME_LEN: usize = "2026/12/28/153000".len();

/// Some stores keep a key's segments as file names, which end at 255 bytes;
/// this leaves room for the time in front.
const MAX_FILENAME_BYTES: usize = 200;

/// How long an upload may stand still before it is given up.
const UPLOAD_STALL_LIMIT: Duration = Duration::from_secs(60);

/// How long to wait to hear whether a file exists. A save holds a database
/// connection meanwhile, and the player saves every 10 seconds, so with the
/// client's own timeouts a store that hangs would use them all up.
const LOOKUP_LIMIT: Duration = Duration::from_secs(5);

const PROGRESS_UPSERT_SQL: &str = "
INSERT INTO upload_play_state (upload_key, position_ms, duration_ms, last_played_at, completed)
VALUES ($1, $2, $3, now(), $4)
ON CONFLICT (upload_key) DO UPDATE
  SET position_ms = EXCLUDED.position_ms,
      duration_ms = COALESCE(EXCLUDED.duration_ms, upload_play_state.duration_ms),
      last_played_at = EXCLUDED.last_played_at,
      completed = EXCLUDED.completed";

/// The uploads bucket, and the folder of it that uploads are under.
#[derive(Clone)]
pub struct Uploads {
    pub s3: S3,
    /// The folder with its closing slash.
    pub prefix: String,
}

impl Uploads {
    pub fn new(s3: S3, folder: &str) -> anyhow::Result<Self> {
        let folder = folder.trim_matches('/');
        anyhow::ensure!(!folder.is_empty(), "the folder must have a name");
        Ok(Self {
            s3,
            prefix: format!("{folder}/"),
        })
    }

    fn object_key(&self, upload: &Upload) -> String {
        format!("{}{}", self.prefix, upload.key)
    }

    /// The uploads of one list request, oldest first, and whether there are
    /// more. Objects that are not named as uploads are left out.
    async fn first_page(&self) -> Result<(Vec<Upload>, bool), AppError> {
        let (keys, truncated) = self.s3.list_first_page(&self.prefix).await.map_err(|e| {
            AppError::BadGateway(anyhow::anyhow!("list uploads: {}", DisplayErrorContext(e)))
        })?;
        let uploads = keys
            .iter()
            .filter_map(|key| Upload::parse(key.strip_prefix(&self.prefix)?))
            .collect();
        Ok((uploads, truncated))
    }

    /// Whether the upload's file is in the bucket.
    async fn exists(&self, upload: &Upload) -> Result<bool, AppError> {
        let key = self.object_key(upload);
        let head = self
            .s3
            .client
            .head_object()
            .bucket(&self.s3.bucket)
            .key(&key)
            .send();
        let result = tokio::time::timeout(LOOKUP_LIMIT, head)
            .await
            .map_err(|_| AppError::BadGateway(anyhow::anyhow!("HeadObject {key}: timed out")))?;
        match result {
            Ok(_) => Ok(true),
            Err(e) => match error_code(&e).as_deref() {
                Some("NoSuchKey" | "NotFound" | "404") => Ok(false),
                _ => Err(AppError::BadGateway(anyhow::anyhow!(
                    "HeadObject {key}: {}",
                    DisplayErrorContext(e)
                ))),
            },
        }
    }
}

fn configured(state: &AppState) -> Result<&Uploads, AppError> {
    state
        .uploads
        .as_ref()
        .ok_or(AppError::NotFound("uploads are not configured"))
}

/// Hold an upload's saved position until the transaction ends. A save takes
/// this before it looks for the file, and a delete after the file is gone, so
/// a save that still found it is done before the delete drops the position.
async fn lock_position(conn: &mut PgConnection, upload: &Upload) -> Result<(), AppError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(&upload.key)
        .execute(conn)
        .await?;
    Ok(())
}

/// One upload, as its key describes it.
#[derive(Debug, PartialEq, Serialize)]
pub struct Upload {
    /// `yyyy/mm/dd/hhmmss-filename`, relative to the folder. It is what
    /// clients name an upload by.
    key: String,
    filename: String,
    uploaded_at: DateTime<Utc>,
}

impl Upload {
    fn new(filename: String, uploaded_at: DateTime<Utc>) -> Self {
        Self {
            key: format!("{}-{filename}", uploaded_at.format(TIME_FORMAT)),
            filename,
            uploaded_at,
        }
    }

    /// `None` for anything but a key this server would have written, so a
    /// client cannot name an object outside the folder's uploads.
    fn parse(key: &str) -> Option<Self> {
        let (time, rest) = key.split_at_checked(TIME_LEN)?;
        let filename = rest.strip_prefix('-')?;
        if filename.contains('/') || audio_type(filename).is_none() {
            return None;
        }
        let uploaded_at = NaiveDateTime::parse_from_str(time, TIME_FORMAT)
            .ok()?
            .and_utc();
        // The parser also takes times written another way, such as unpadded.
        let upload = Self::new(filename.to_string(), uploaded_at);
        (upload.key == key).then_some(upload)
    }
}

/// The name to store a file under: what `name` has after its last slash.
fn clean_filename(name: &str) -> Result<&str, AppError> {
    let name = name.rsplit(['/', '\\']).next().unwrap_or(name).trim();
    if name.is_empty() || name.contains(char::is_control) {
        return Err(AppError::unprocessable("not a valid file name"));
    }
    if name.len() > MAX_FILENAME_BYTES {
        return Err(AppError::unprocessable(format!(
            "file name is longer than {MAX_FILENAME_BYTES} bytes"
        )));
    }
    if audio_type(name).is_none() {
        return Err(AppError::unprocessable("not a supported audio file type"));
    }
    Ok(name)
}

#[derive(Deserialize)]
pub struct KeyQuery {
    key: String,
}

impl KeyQuery {
    fn upload(&self) -> Result<Upload, AppError> {
        Upload::parse(&self.key).ok_or_else(|| AppError::unprocessable("not an upload's key"))
    }
}

#[derive(Deserialize)]
pub struct CreateQuery {
    filename: String,
}

/// An upload and where it was left, zero/incomplete when it was never played.
#[derive(Serialize)]
pub struct ListedUpload {
    #[serde(flatten)]
    upload: Upload,
    #[serde(flatten)]
    progress: ProgressResponse,
}

#[derive(FromRow)]
struct SavedPosition {
    upload_key: String,
    #[sqlx(flatten)]
    progress: ProgressResponse,
}

#[derive(Serialize)]
pub struct UploadsResponse {
    uploads: Vec<ListedUpload>,
    /// There are more uploads than one list request returns. Those left out
    /// are the newest, because S3 lists in ascending order.
    truncated: bool,
}

/// `GET /api/v1/uploads` — the uploads of one list request, oldest first,
/// each with its saved position. 502 if listing fails.
pub async fn list_uploads(
    State(state): State<AppState>,
) -> Result<Json<UploadsResponse>, AppError> {
    let (uploads, truncated) = configured(&state)?.first_page().await?;
    let keys: Vec<&str> = uploads.iter().map(|upload| upload.key.as_str()).collect();
    let saved: Vec<SavedPosition> = sqlx::query_as(
        "SELECT upload_key, position_ms, duration_ms, completed, last_played_at
         FROM upload_play_state WHERE upload_key = ANY($1)",
    )
    .bind(keys)
    .fetch_all(&state.pool)
    .await?;
    let mut saved: HashMap<String, ProgressResponse> = saved
        .into_iter()
        .map(|row| (row.upload_key, row.progress))
        .collect();
    let uploads = uploads
        .into_iter()
        .map(|upload| ListedUpload {
            progress: saved.remove(&upload.key).unwrap_or_default(),
            upload,
        })
        .collect();
    Ok(Json(UploadsResponse { uploads, truncated }))
}

/// `POST /api/v1/uploads?filename=` — store the request body as a new upload,
/// passing it on to S3 as it arrives. S3 keeps nothing of a body that ends
/// early, so a cancelled upload leaves no object. 422 for a name that is not
/// an audio file's or a body that is empty or of unknown length.
pub async fn create_upload(
    State(state): State<AppState>,
    ApiQuery(query): ApiQuery<CreateQuery>,
    body: Body,
) -> Result<Json<Upload>, AppError> {
    let uploads = configured(&state)?;
    let filename = clean_filename(&query.filename)?;
    // A single PUT has to say how much is coming.
    let length = body
        .size_hint()
        .exact()
        .filter(|length| *length > 0)
        .and_then(|length| i64::try_from(length).ok())
        .ok_or_else(|| {
            AppError::unprocessable("the file must not be empty and needs a Content-Length")
        })?;
    // To the second, which is what the key keeps.
    let mut upload = Upload::new(filename.to_string(), Utc::now().trunc_subsecs(0));
    // One of the same name in the same second would be overwritten.
    while uploads.exists(&upload).await? {
        upload = Upload::new(upload.filename, upload.uploaded_at + TimeDelta::seconds(1));
    }
    let key = uploads.object_key(&upload);
    let body = SyncStream::new(body.into_data_stream()).map_ok(http_body::Frame::data);
    uploads
        .s3
        .client
        .put_object()
        .bucket(&uploads.s3.bucket)
        .key(&key)
        .set_content_type(audio_type(filename).map(str::to_string))
        .content_length(length)
        .body(ByteStream::from_body_1_x(StreamBody::new(body)))
        .customize()
        // The client's read timeout runs while the body is sent, and would
        // end every upload that takes longer. One that stands still is ended
        // instead.
        .config_override(
            aws_sdk_s3::config::Builder::new()
                .timeout_config(TimeoutConfig::builder().disable_read_timeout().build())
                .stalled_stream_protection(
                    StalledStreamProtectionConfig::enabled()
                        .grace_period(UPLOAD_STALL_LIMIT)
                        .build(),
                ),
        )
        .send()
        .await
        .map_err(|e| match &e {
            // The body failed, not S3: the client cancelled or went away.
            SdkError::DispatchFailure(failure) if failure.is_user() => {
                AppError::unprocessable("the upload ended early")
            }
            _ => AppError::BadGateway(anyhow::anyhow!(
                "PutObject {key}: {}",
                DisplayErrorContext(e)
            )),
        })?;
    Ok(Json(upload))
}

/// `DELETE /api/v1/uploads?key=` — delete the file and its saved position.
/// Idempotent.
pub async fn delete_upload(
    State(state): State<AppState>,
    ApiQuery(query): ApiQuery<KeyQuery>,
) -> Result<Json<StatusOk>, AppError> {
    let uploads = configured(&state)?;
    let upload = query.upload()?;
    let key = uploads.object_key(&upload);
    uploads
        .s3
        .client
        .delete_object()
        .bucket(&uploads.s3.bucket)
        .key(&key)
        .send()
        .await
        .map_err(|e| {
            AppError::BadGateway(anyhow::anyhow!(
                "DeleteObject {key}: {}",
                DisplayErrorContext(e)
            ))
        })?;
    let mut tx = state.pool.begin().await?;
    lock_position(&mut tx, &upload).await?;
    sqlx::query("DELETE FROM upload_play_state WHERE upload_key = $1")
        .bind(&upload.key)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(OK)
}

/// `GET /api/v1/uploads/audio?key=` — the file, proxied as an episode's audio is.
pub async fn stream_upload(
    State(state): State<AppState>,
    ApiQuery(query): ApiQuery<KeyQuery>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let uploads = configured(&state)?;
    let key = uploads.object_key(&query.upload()?);
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    proxy_object(&uploads.s3, key, range).await
}

/// `GET /api/v1/uploads/progress?key=` — saved position, defaulting to
/// zero/incomplete when nothing is recorded.
pub async fn get_progress(
    State(state): State<AppState>,
    ApiQuery(query): ApiQuery<KeyQuery>,
) -> Result<Json<ProgressResponse>, AppError> {
    configured(&state)?;
    let progress = sqlx::query_as(
        "SELECT position_ms, duration_ms, completed, last_played_at
         FROM upload_play_state WHERE upload_key = $1",
    )
    .bind(query.upload()?.key)
    .fetch_optional(&state.pool)
    .await?
    .unwrap_or_default();
    Ok(Json(progress))
}

/// `POST /api/v1/uploads/progress?key=` — save the position, under the same
/// player session as an episode's. 404 if the upload is missing.
pub async fn save_progress(
    State(state): State<AppState>,
    ApiQuery(query): ApiQuery<KeyQuery>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<ProgressRequest>,
) -> Result<Json<StatusOk>, AppError> {
    let uploads = configured(&state)?;
    let upload = query.upload()?;
    let body = body.validate()?;
    let token = session_token(&headers)?;
    let mut tx = state.pool.begin().await?;
    lock_position(&mut tx, &upload).await?;
    if !uploads.exists(&upload).await? {
        return Err(AppError::NotFound("upload not found"));
    }
    // Its update holds the session row, so no claim comes in between.
    touch_session(&mut tx, token).await?;
    sqlx::query(PROGRESS_UPSERT_SQL)
        .bind(&upload.key)
        .bind(body.position_ms)
        .bind(body.duration_ms)
        .bind(body.completed)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(OK)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::router;
    use crate::test_support::{authed_request, body_json, mock_s3, offline_s3, test_state};
    use aws_sdk_s3::operation::list_objects_v2::ListObjectsV2Output;
    use aws_sdk_s3::types::Object;
    use aws_smithy_mocks::{mock, mock_client};
    use axum::http::{Method, Request, StatusCode};
    use tower::ServiceExt;

    const KEY: &str = "2026/12/28/153000-My show - 1.mp3";
    const KEY_QUERY: &str = "2026/12/28/153000-My%20show%20-%201.mp3";

    #[test]
    fn a_key_is_the_time_and_the_name() {
        let at = "2026-12-28T15:30:00Z".parse().unwrap();
        let upload = Upload::new("My show - 1.mp3".to_string(), at);
        assert_eq!(upload.key, KEY);
        assert_eq!(Upload::parse(KEY), Some(upload));
        let upload = Upload::parse("2026/12/28/153000-戲曲天地.m4a").unwrap();
        assert_eq!(upload.filename, "戲曲天地.m4a");
    }

    #[test]
    fn only_keys_of_uploads_are_parsed() {
        for key in [
            "",
            "2026/12/28/",
            "2026/12/28/153000",
            "2026/12/28/153000.mp3",
            "2026/12/28/153000-",
            "2026/12/28/153000-notes.txt",
            "2026/12/28/153000-a.wav",
            "2026/12/28/153000-../../a.mp3",
            "2026/12/28/153000-a/b.mp3",
            "../2026/12/28/153000-a.mp3",
            "/2026/12/28/153000-a.mp3",
            "2026/13/28/153000-a.mp3",
            "2026/12/28/253000-a.mp3",
            "2026/1/028/153000-a.mp3",
            "2026/12/28/15300戲-a.mp3",
        ] {
            assert_eq!(Upload::parse(key), None, "{key}");
        }
    }

    #[test]
    fn filenames_are_cut_to_the_last_segment_and_checked() {
        for (given, stored) in [
            ("a.mp3", "a.mp3"),
            (" a b.M4A ", "a b.M4A"),
            ("dir/../a.mp3", "a.mp3"),
            (r"C:\music\a.mp3", "a.mp3"),
        ] {
            assert_eq!(clean_filename(given).unwrap(), stored);
        }
        let long = format!("{}.mp3", "a".repeat(MAX_FILENAME_BYTES));
        for bad in ["", " ", "a/", "a\n.mp3", "a\0.mp3", "a.html", "mp3", &long] {
            assert!(clean_filename(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_folder_is_a_prefix_with_one_slash() {
        for folder in ["my/uploads", "/my/uploads/", "my/uploads//"] {
            let uploads = Uploads::new(offline_s3(), folder).unwrap();
            assert_eq!(uploads.prefix, "my/uploads/");
        }
        assert!(Uploads::new(offline_s3(), "").is_err());
    }

    fn with_uploads(s3: S3) -> AppState {
        let mut state = test_state();
        state.uploads = Some(Uploads::new(s3, "up").unwrap());
        state
    }

    async fn send(
        state: AppState,
        method: Method,
        path: &str,
        body: &'static str,
    ) -> (StatusCode, serde_json::Value) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(
                header::AUTHORIZATION,
                format!("Bearer {}", state.auth_token),
            )
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap();
        let response = router(state).oneshot(request).await.unwrap();
        (response.status(), body_json(response).await)
    }

    #[tokio::test]
    async fn listing_keeps_uploads_and_passes_on_truncation() {
        let list = mock!(aws_sdk_s3::Client::list_objects_v2)
            .match_requests(|r| r.prefix() == Some("up/"))
            .then_output(|| {
                let object = |key: &str| Object::builder().key(key).build();
                ListObjectsV2Output::builder()
                    .contents(object("up/"))
                    .contents(object("up/2026/12/27/080000-a.mp3"))
                    .contents(object("up/2026/12/27/cover.jpg"))
                    .contents(object("up/2026/12/28/090000-b.ogg"))
                    .is_truncated(true)
                    .build()
            });
        let uploads = Uploads::new(mock_s3(mock_client!(aws_sdk_s3, [&list])), "up").unwrap();
        let (uploads, truncated) = uploads.first_page().await.unwrap();
        let keys: Vec<&str> = uploads.iter().map(|upload| upload.key.as_str()).collect();
        assert_eq!(keys, ["2026/12/27/080000-a.mp3", "2026/12/28/090000-b.ogg"]);
        assert!(truncated);
    }

    #[tokio::test]
    async fn every_route_is_404_without_a_bucket() {
        for (method, path, body) in [
            (Method::GET, "/api/v1/uploads".to_string(), ""),
            (Method::POST, "/api/v1/uploads?filename=a.mp3".into(), "x"),
            (
                Method::DELETE,
                format!("/api/v1/uploads?key={KEY_QUERY}"),
                "",
            ),
            (
                Method::GET,
                format!("/api/v1/uploads/audio?key={KEY_QUERY}"),
                "",
            ),
            (
                Method::GET,
                format!("/api/v1/uploads/progress?key={KEY_QUERY}"),
                "",
            ),
            (
                Method::POST,
                format!("/api/v1/uploads/progress?key={KEY_QUERY}"),
                r#"{"position_ms": 1}"#,
            ),
        ] {
            let request = Request::builder()
                .method(&method)
                .uri(&path)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap();
            let response = authed_request(request).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method} {path}");
            assert_eq!(
                body_json(response).await["detail"],
                "uploads are not configured"
            );
        }
    }

    #[tokio::test]
    async fn bad_requests_are_refused_before_s3_and_the_database() {
        for (method, path, body) in [
            (Method::POST, "/api/v1/uploads", "x"),
            (Method::POST, "/api/v1/uploads?filename=a.html", "x"),
            (Method::POST, "/api/v1/uploads?filename=a.mp3", ""),
            (Method::DELETE, "/api/v1/uploads", ""),
            (Method::DELETE, "/api/v1/uploads?key=../other.mp3", ""),
            (Method::GET, "/api/v1/uploads/audio?key=x", ""),
            (Method::GET, "/api/v1/uploads/progress?key=x", ""),
        ] {
            let state = with_uploads(offline_s3());
            let (status, _) = send(state, method.clone(), path, body).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{method} {path}");
        }
    }

    #[tokio::test]
    async fn saving_a_position_needs_a_session_token() {
        let path = format!("/api/v1/uploads/progress?key={KEY_QUERY}");
        let state = with_uploads(offline_s3());
        let (status, body) = send(state, Method::POST, &path, r#"{"position_ms": 1}"#).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["detail"], "missing session token");
        let state = with_uploads(offline_s3());
        let (status, _) = send(state, Method::POST, &path, r#"{"position_ms": -1}"#).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }
}
