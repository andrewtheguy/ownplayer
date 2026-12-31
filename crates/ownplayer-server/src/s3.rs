use std::time::Duration;

use aws_sdk_s3::config::http::HttpResponse;
use aws_sdk_s3::config::retry::RetryConfig;
use aws_sdk_s3::config::timeout::TimeoutConfig;
use aws_sdk_s3::config::{
    BehaviorVersion, Credentials, Region, RequestChecksumCalculation, ResponseChecksumValidation,
};
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_s3::operation::list_objects_v2::{ListObjectsV2Error, ListObjectsV2Output};

use crate::cli::S3Args;

#[derive(Clone)]
pub struct S3 {
    pub client: aws_sdk_s3::Client,
    pub bucket: String,
}

/// The most objects one list request returns.
pub const LIST_PAGE_SIZE: i32 = 1000;

type ListError = Box<SdkError<ListObjectsV2Error, HttpResponse>>;

/// The keys of one list response.
fn page_keys(page: &ListObjectsV2Output) -> impl Iterator<Item = String> {
    page.contents()
        .iter()
        .filter_map(|o| o.key().map(str::to_string))
}

impl S3Args {
    pub fn build(&self) -> S3 {
        S3::new(
            &self.s3_endpoint,
            &self.s3_bucket,
            &self.s3_region,
            &self.s3_access_key_id,
            &self.s3_secret_access_key,
        )
    }
}

impl S3 {
    /// A client for one bucket. Nothing is contacted yet.
    pub fn new(
        endpoint: &str,
        bucket: &str,
        region: &str,
        access_key_id: &str,
        secret_access_key: &str,
    ) -> Self {
        let creds = Credentials::new(access_key_id, secret_access_key, None, None, "env");
        let config = aws_sdk_s3::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .credentials_provider(creds)
            .region(Region::new(region.to_string()))
            .endpoint_url(endpoint)
            .timeout_config(
                TimeoutConfig::builder()
                    .connect_timeout(Duration::from_secs(10))
                    .read_timeout(Duration::from_secs(60))
                    .build(),
            )
            .retry_config(RetryConfig::standard().with_max_attempts(3))
            // S3-compatible stores don't all speak the SDK's default checksums.
            .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
            .response_checksum_validation(ResponseChecksumValidation::WhenRequired)
            // Path-style, as boto3 used against a custom endpoint: S3-compatible
            // stores don't all serve virtual-hosted bucket names.
            .force_path_style(true)
            .build();
        Self {
            client: aws_sdk_s3::Client::from_conf(config),
            bucket: bucket.to_string(),
        }
    }

    /// The first [`LIST_PAGE_SIZE`] object keys under `prefix`, in the
    /// ascending order S3 lists them in, and whether there are more.
    pub async fn list_first_page(&self, prefix: &str) -> Result<(Vec<String>, bool), ListError> {
        let page = self
            .client
            .list_objects_v2()
            .bucket(&self.bucket)
            .prefix(prefix)
            .max_keys(LIST_PAGE_SIZE)
            .send()
            .await?;
        let truncated = page.is_truncated().unwrap_or(false);
        Ok((page_keys(&page).collect(), truncated))
    }

    /// Every object key under `prefix`, across all pages.
    pub async fn list_keys(&self, prefix: &str) -> Result<Vec<String>, ListError> {
        let mut pages = self
            .client
            .list_objects_v2()
            .bucket(&self.bucket)
            .prefix(prefix)
            .into_paginator()
            .send();
        let mut keys = Vec::new();
        while let Some(page) = pages.next().await {
            keys.extend(page_keys(&page?));
        }
        Ok(keys)
    }

    /// The whole body of one object.
    pub async fn get_bytes(&self, key: &str) -> anyhow::Result<Vec<u8>> {
        let output = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "GetObject {key}: {}",
                    aws_sdk_s3::error::DisplayErrorContext(e)
                )
            })?;
        let body = output.body.collect().await?;
        Ok(body.into_bytes().to_vec())
    }
}

/// The S3 error code of a failed call, falling back to the bare HTTP status
/// (`"416"`) for error responses without a parseable body. The SDK itself
/// codes a bodyless 404 as `"NotFound"`.
pub fn error_code<E: ProvideErrorMetadata>(e: &SdkError<E, HttpResponse>) -> Option<String> {
    e.code()
        .map(str::to_string)
        .or_else(|| e.raw_response().map(|r| r.status().as_u16().to_string()))
}

#[cfg(test)]
mod tests {
    use crate::test_support::mock_s3;
    use aws_sdk_s3::operation::get_object::{GetObjectError, GetObjectOutput};
    use aws_sdk_s3::operation::list_objects_v2::ListObjectsV2Output;
    use aws_sdk_s3::primitives::ByteStream;
    use aws_sdk_s3::types::Object;
    use aws_smithy_mocks::{RuleMode, mock, mock_client};

    fn page(keys: &[&str], next: Option<&str>) -> ListObjectsV2Output {
        ListObjectsV2Output::builder()
            .set_contents(Some(
                keys.iter()
                    .map(|k| Object::builder().key(*k).build())
                    .collect(),
            ))
            .is_truncated(next.is_some())
            .set_next_continuation_token(next.map(str::to_string))
            .build()
    }

    #[tokio::test]
    async fn list_keys_follows_continuation_tokens() {
        let first = mock!(aws_sdk_s3::Client::list_objects_v2)
            .match_requests(|r| r.prefix() == Some("p/") && r.continuation_token().is_none())
            .then_output(|| page(&["p/1", "p/2"], Some("t1")));
        let second = mock!(aws_sdk_s3::Client::list_objects_v2)
            .match_requests(|r| r.continuation_token() == Some("t1"))
            .then_output(|| page(&["p/3"], Some("t2")));
        let last = mock!(aws_sdk_s3::Client::list_objects_v2)
            .match_requests(|r| r.continuation_token() == Some("t2"))
            .then_output(|| page(&[], None));
        let s3 = mock_s3(mock_client!(
            aws_sdk_s3,
            RuleMode::MatchAny,
            [&first, &second, &last]
        ));
        assert_eq!(s3.list_keys("p/").await.unwrap(), vec!["p/1", "p/2", "p/3"]);
        assert_eq!(
            (first.num_calls(), second.num_calls(), last.num_calls()),
            (1, 1, 1)
        );
    }

    #[tokio::test]
    async fn list_first_page_asks_once_and_says_when_there_is_more() {
        let more = mock!(aws_sdk_s3::Client::list_objects_v2)
            .match_requests(|r| r.prefix() == Some("p/") && r.max_keys() == Some(1000))
            .then_output(|| page(&["p/1", "p/2"], Some("t1")));
        let all = mock!(aws_sdk_s3::Client::list_objects_v2)
            .match_requests(|r| r.prefix() == Some("q/"))
            .then_output(|| page(&["q/1"], None));
        let s3 = mock_s3(mock_client!(aws_sdk_s3, RuleMode::MatchAny, [&more, &all]));
        assert_eq!(
            s3.list_first_page("p/").await.unwrap(),
            (vec!["p/1".to_string(), "p/2".to_string()], true)
        );
        assert_eq!(more.num_calls(), 1);
        assert_eq!(
            s3.list_first_page("q/").await.unwrap(),
            (vec!["q/1".to_string()], false)
        );
    }

    #[tokio::test]
    async fn get_bytes_collects_the_body_or_names_the_key() {
        let ok = mock!(aws_sdk_s3::Client::get_object)
            .match_requests(|r| r.bucket() == Some("b") && r.key() == Some("good"))
            .then_output(|| {
                GetObjectOutput::builder()
                    .body(ByteStream::from_static(b"hello"))
                    .build()
            });
        let bad = mock!(aws_sdk_s3::Client::get_object)
            .match_requests(|r| r.key() == Some("bad"))
            .then_error(|| GetObjectError::unhandled("boom"));
        let s3 = mock_s3(mock_client!(aws_sdk_s3, RuleMode::MatchAny, [&ok, &bad]));
        assert_eq!(s3.get_bytes("good").await.unwrap(), b"hello");
        let error = s3.get_bytes("bad").await.unwrap_err().to_string();
        assert!(error.starts_with("GetObject bad: "), "{error}");
    }
}
