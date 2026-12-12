//! Small typed client for the coordinator API.

use anyhow::Context;
use pocketcloud_proto::ApiError;
use reqwest::{Method, RequestBuilder, Response};
use serde::de::DeserializeOwned;
use serde::Serialize;

#[derive(Clone)]
pub struct Coordinator {
    base: String,
    token: Option<String>,
    http: reqwest::Client,
}

impl Coordinator {
    pub fn new(base: &str, token: Option<String>) -> Self {
        Self {
            base: base.trim_end_matches('/').to_string(),
            token,
            http: http_client(),
        }
    }

    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        let req = self.http.request(method, format!("{}{}", self.base, path));
        match &self.token {
            Some(t) => req.bearer_auth(t),
            None => req,
        }
    }

    pub async fn get<R: DeserializeOwned>(&self, path: &str) -> anyhow::Result<R> {
        decode(self.send(self.request(Method::GET, path)).await?).await
    }

    pub async fn post<B: Serialize, R: DeserializeOwned>(&self, path: &str, body: &B) -> anyhow::Result<R> {
        decode(self.send(self.request(Method::POST, path).json(body)).await?).await
    }

    pub async fn post_empty<R: DeserializeOwned>(&self, path: &str) -> anyhow::Result<R> {
        decode(self.send(self.request(Method::POST, path)).await?).await
    }

    pub async fn patch<B: Serialize, R: DeserializeOwned>(&self, path: &str, body: &B) -> anyhow::Result<R> {
        decode(self.send(self.request(Method::PATCH, path).json(body)).await?).await
    }

    pub async fn delete<R: DeserializeOwned>(&self, path: &str) -> anyhow::Result<R> {
        decode(self.send(self.request(Method::DELETE, path)).await?).await
    }

    async fn send(&self, req: RequestBuilder) -> anyhow::Result<Response> {
        req.send()
            .await
            .with_context(|| format!("cannot reach the PocketCloud server at {}", self.base))
    }
}

pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        // Shown in the sessions list, so people can tell their sign-ins apart.
        .user_agent(format!(
            "pocketcloud/{} ({})",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS
        ))
        .build()
        .expect("http client")
}

/// A request the server (or another device) answered with an error.
#[derive(Debug)]
pub struct ApiFailure {
    pub status: u16,
    pub message: String,
}

impl std::fmt::Display for ApiFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ApiFailure {}

/// The HTTP status of a failed request, if the failure came from an answer.
pub fn failure_status(err: &anyhow::Error) -> Option<u16> {
    err.chain()
        .find_map(|e| e.downcast_ref::<ApiFailure>())
        .map(|f| f.status)
}

/// Turn an error response into a readable message.
pub async fn check(resp: Response) -> anyhow::Result<Response> {
    if resp.status().is_success() {
        return Ok(resp);
    }
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    let message = match serde_json::from_str::<ApiError>(&text) {
        Ok(e) => e.error,
        Err(_) if text.is_empty() => format!("request failed: {status}"),
        Err(_) => format!("request failed: {status}: {text}"),
    };
    Err(ApiFailure {
        status: status.as_u16(),
        message,
    }
    .into())
}

async fn decode<R: DeserializeOwned>(resp: Response) -> anyhow::Result<R> {
    let resp = check(resp).await?;
    resp.json().await.context("unexpected response from server")
}
