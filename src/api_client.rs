//! Synchronous client for the qtr management API.
use std::{fs, path::Path, time::Duration};

use anyhow::{Context, Result, bail};
use reqwest::{Method, Url, blocking::Client, redirect::Policy};
use serde_json::Value;

pub struct ApiClient {
    client: Client,
    base: Url,
    token: String,
}

impl ApiClient {
    pub fn new(api_url: &str, token: String) -> Result<Self> {
        let base = Url::parse(&format!("{}/", api_url.trim().trim_end_matches('/')))
            .context("invalid API URL")?;
        if !matches!(base.scheme(), "http" | "https")
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
        {
            bail!("expected an HTTP or HTTPS API URL without credentials, query or fragment");
        }
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(30))
            .redirect(Policy::none())
            .no_proxy()
            .build()?;
        Ok(Self {
            client,
            base,
            token,
        })
    }

    pub fn request_json(&self, method: Method, path: &str) -> Result<Value> {
        self.send_json(method, path, None)
    }

    pub fn request_json_with_body(
        &self,
        method: Method,
        path: &str,
        body: &Value,
    ) -> Result<Value> {
        self.send_json(method, path, Some(body))
    }

    fn send_json(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Value> {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .expect("HTTP URL")
            .pop_if_empty()
            .extend(path.trim_start_matches('/').split('/'));
        let mut request = self
            .client
            .request(method.clone(), url)
            .bearer_auth(&self.token)
            .header(reqwest::header::ACCEPT, "application/json");
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request
            .send()
            .with_context(|| format!("failed to send {method} {path}"))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text()?;
            let problem = serde_json::from_str::<Value>(&body).unwrap_or_default();
            let detail = problem["detail"]
                .as_str()
                .or_else(|| problem["title"].as_str())
                .unwrap_or(body.trim());
            bail!("API {method} {path} failed ({}): {detail}", status.as_u16());
        }
        response
            .json()
            .with_context(|| format!("failed to decode JSON response from {method} {path}"))
    }
}

pub fn resolve_api_token(token: Option<&str>, token_file: Option<&Path>) -> Result<String> {
    let resolved = match (token, token_file) {
        (Some(_), Some(_)) => bail!("--token and --token-file are mutually exclusive"),
        (Some(token), None) => token.to_string(),
        (None, Some(path)) => fs::read_to_string(path)
            .with_context(|| format!("failed to read API token file {}", path.display()))?,
        (None, None) => bail!(
            "API token is required; pass --token, --token-file, QTR_API_TOKEN, or QTR_API_TOKEN_FILE"
        ),
    };
    let trimmed = resolved.trim();
    if trimmed.is_empty() {
        bail!("API token must not be empty");
    }
    Ok(trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::{JobRoots, JobService};
    use std::path::PathBuf;
    use tokio::net::TcpListener;
    use uuid::Uuid;

    #[test]
    fn accepts_https_and_rejects_invalid_bases() {
        let client = ApiClient::new("https://[::1]:18080/prefix/", "tok".into()).unwrap();
        assert_eq!(client.base.as_str(), "https://[::1]:18080/prefix/");
        for url in [
            "file:///tmp",
            "http://",
            "http://user@host",
            "http://host/?q",
        ] {
            assert!(ApiClient::new(url, "tok".into()).is_err());
        }
    }

    #[tokio::test]
    async fn executes_run_endpoints_and_formats_problem_details() {
        let directory =
            std::env::temp_dir().join(format!("qtr-api-client-test-{}", Uuid::new_v4()));
        let jobs = JobService::start(JobRoots {
            state: directory.join("state"),
            images: directory.join("images"),
            media: directory.join("media"),
            logs: directory.join("logs"),
            connect_uri: "test:///default".to_string(),
        })
        .unwrap();
        let router = crate::web::test_app_router(
            "test:///default".to_string(),
            PathBuf::from("web/dist"),
            "secret-token".to_string(),
            Some(jobs.clone()),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, axum::Router::new().nest("/prefix", router))
                .await
                .unwrap();
        });
        let result = tokio::task::spawn_blocking(move || -> Result<()> {
            let client = ApiClient::new(&format!("http://{addr}/prefix"), "secret-token".into())?;
            let created = client.request_json(Method::PUT, "/api/v1/runs/cli-test")?;
            assert_eq!(created["id"], "cli-test");
            assert_eq!(created["state"], "active");
            let runs = client.request_json(Method::GET, "/api/v1/runs")?;
            assert_eq!(runs.as_array().unwrap().len(), 1);
            assert_eq!(
                client.request_json(Method::GET, "/api/v1/runs/cli-test")?,
                created
            );
            let events = client.request_json(Method::GET, "/api/v1/runs/cli-test/events")?;
            assert_eq!(events[0]["kind"], "run_created");
            let cleaned = client.request_json(Method::POST, "/api/v1/runs/cli-test/cleanup")?;
            let evidence = client.request_json(Method::GET, "/api/v1/runs/cli-test/evidence")?;
            assert_eq!(evidence["run"], cleaned);
            assert_eq!(evidence["manifest"]["partial"], false);
            assert_eq!(evidence["manifest"]["runId"], "cli-test");
            assert_eq!(evidence["events"][0]["kind"], "run_created");
            assert_eq!(cleaned["state"], "closed");
            let error = client
                .request_json(Method::GET, "/api/v1/runs/does-not-exist")
                .unwrap_err();
            assert!(
                error.to_string().contains("404"),
                "unexpected error: {error}"
            );
            Ok(())
        })
        .await
        .unwrap();
        server.abort();
        drop(jobs);
        std::fs::remove_dir_all(directory).unwrap();
        result.unwrap();
    }
}
