use std::time::Duration;

use reqwest::{RequestBuilder, StatusCode, Url};
use serde_json::Value;

use crate::{ApiKey, ModelError};

/// Deployment-owned settings every HTTP model API shares.
#[derive(Clone, Debug)]
pub(crate) struct Connection {
    base_url: String,
    pub(crate) api_key: ApiKey,
    pub(crate) model: String,
    timeout: Duration,
    max_response_item_bytes: usize,
}

impl Connection {
    pub(crate) fn new(
        base_url: impl AsRef<str>,
        api_key: ApiKey,
        model: impl Into<String>,
        timeout: Duration,
        max_response_item_bytes: usize,
    ) -> Self {
        Self {
            base_url: base_url.as_ref().to_owned(),
            api_key,
            model: model.into(),
            timeout,
            max_response_item_bytes,
        }
    }

    /// Validates the settings and builds a client that never follows redirects,
    /// so a provider cannot bounce the credential to another origin.
    pub(crate) fn http_client(&self) -> Result<reqwest::Client, ModelError> {
        self.validate()?;
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(self.timeout)
            .build()
            .map_err(|error| {
                ModelError::Configuration(format!("cannot create HTTP client: {error}"))
            })
    }

    fn validate(&self) -> Result<(), ModelError> {
        let base_url = self.base_url()?;
        if base_url.scheme() != "http" && base_url.scheme() != "https" {
            return Err(ModelError::Configuration(
                "base URL must use HTTP or HTTPS".to_owned(),
            ));
        }
        if !base_url.username().is_empty() || base_url.password().is_some() {
            return Err(ModelError::Configuration(
                "base URL must not contain userinfo".to_owned(),
            ));
        }
        if base_url.query().is_some() || base_url.fragment().is_some() {
            return Err(ModelError::Configuration(
                "base URL must not contain a query or fragment".to_owned(),
            ));
        }
        if base_url.path().is_empty() || base_url.path() == "/" {
            return Err(ModelError::Configuration(
                "base URL must end at an API prefix".to_owned(),
            ));
        }
        if self.model.trim().is_empty() {
            return Err(ModelError::Configuration(
                "model must not be empty".to_owned(),
            ));
        }
        if self.timeout.is_zero() {
            return Err(ModelError::Configuration(
                "timeout must be positive".to_owned(),
            ));
        }
        if self.max_response_item_bytes == 0 {
            return Err(ModelError::Configuration(
                "response item limit must be positive".to_owned(),
            ));
        }
        Ok(())
    }

    fn base_url(&self) -> Result<Url, ModelError> {
        Url::parse(&self.base_url)
            .map_err(|error| ModelError::Configuration(format!("invalid base URL: {error}")))
    }

    /// The URL of `resource` under the configured API prefix.
    pub(crate) fn endpoint(&self, resource: &str) -> Result<Url, ModelError> {
        let mut url = self.base_url()?;
        let path = format!("{}/{resource}", url.path().trim_end_matches('/'));
        url.set_path(&path);
        Ok(url)
    }

    /// Rejects an output item larger than the configured limit, measured as the
    /// Responses item Kiteframe will persist.
    pub(crate) fn check_item_size(&self, item: &Value) -> Result<(), ModelError> {
        let size = serde_json::to_vec(item)
            .map_err(|error| ModelError::Protocol(format!("cannot encode output item: {error}")))?
            .len();
        if size > self.max_response_item_bytes {
            return Err(ModelError::Protocol(
                "output item exceeds configured byte limit".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Sends a request and returns the JSON body of a successful reply.
///
/// 429 is a rate limit and 5xx is unavailability, both transient. Any other
/// non-success status is a protocol failure, so a rejected request is not
/// retried as if the provider were down.
pub(crate) async fn send_json(request: RequestBuilder) -> Result<Value, ModelError> {
    let response = request.send().await.map_err(|error| {
        if error.is_timeout() {
            ModelError::Timeout
        } else {
            ModelError::Unavailable(error.to_string())
        }
    })?;
    let status = response.status();
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Err(ModelError::RateLimited);
    }
    if status.is_server_error() {
        return Err(ModelError::Unavailable(format!(
            "provider returned {status}"
        )));
    }
    if !status.is_success() {
        return Err(ModelError::Protocol(format!("provider returned {status}")));
    }
    response
        .json::<Value>()
        .await
        .map_err(|error| ModelError::Protocol(format!("response is not JSON: {error}")))
}
