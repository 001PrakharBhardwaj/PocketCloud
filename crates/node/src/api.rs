//! Small typed client for the coordinator API.
//!
//! The coordinator is reached by its **cloud address** (`pocketcloud://…`):
//! an encrypted iroh connection to the coordinator's own identity, from any
//! network. A plain `http://` URL also works, for a coordinator on this machine
//! or a trusted network.

use anyhow::Context;
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, HOST, USER_AGENT};
use hyper::{Method, Request};
use hyper_util::rt::TokioIo;
use iroh::endpoint::Connection;
use iroh::{Endpoint, EndpointAddr};
use pocketcloud_proto::ApiError;
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long to wait to reach the coordinator.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long one request may take, all told (a backup of a large library over a
/// slow connection is the longest).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
/// Largest answer accepted from the coordinator (a backup of the database for
/// a library of about a million files).
const MAX_RESPONSE: usize = 512 * 1024 * 1024;

#[derive(Clone)]
pub struct Coordinator {
    /// For messages: which server this is.
    server: String,
    token: Option<String>,
    /// How requests introduce themselves (the sessions list shows it).
    agent: Option<String>,
    /// How long to wait to reach the coordinator.
    patience: Duration,
    link: Link,
}

#[derive(Clone)]
enum Link {
    Http {
        base: String,
        http: reqwest::Client,
    },
    Iroh(Arc<IrohLink>),
    /// The address couldn't be read; every request reports why.
    Invalid(String),
}

impl Coordinator {
    /// A client for the coordinator at `server` (a cloud address or an HTTP URL).
    pub fn new(server: &str, token: Option<String>) -> Self {
        let server = server.trim();
        let link = if pocketcloud_net::is_cloud_address(server) {
            match pocketcloud_net::parse_cloud_address(server) {
                Ok(addr) => Link::Iroh(Arc::new(IrohLink::new(addr))),
                Err(e) => Link::Invalid(format!("{e:#}")),
            }
        } else if server.starts_with("http://") || server.starts_with("https://") {
            Link::Http {
                base: server.trim_end_matches('/').to_string(),
                http: http_client(),
            }
        } else {
            Link::Invalid(format!(
                "'{server}' is not a PocketCloud address: use the address your coordinator shows \
                 (it starts with pocketcloud://)"
            ))
        };
        Self {
            server: describe_server(server),
            token,
            agent: None,
            patience: CONNECT_TIMEOUT,
            link,
        }
    }

    /// The same, giving up sooner if the coordinator can't be reached (for
    /// when it was unreachable a moment ago, and there's something else to do).
    pub fn with_patience(&self, patience: Duration) -> Self {
        Self {
            patience,
            ..self.clone()
        }
    }

    /// The same coordinator (and connection), acting with another sign-in.
    pub fn with_token(&self, token: Option<String>) -> Self {
        Self {
            token,
            ..self.clone()
        }
    }

    /// The same, introducing itself as `agent` instead of as this app.
    pub fn with_agent(&self, agent: String) -> Self {
        Self {
            agent: Some(agent),
            ..self.clone()
        }
    }

    /// Send a request and return the answer as it is: status and body.
    pub async fn forward(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> anyhow::Result<(u16, Bytes)> {
        let reply = self
            .send(method, path, body)
            .await
            .with_context(|| format!("cannot reach the PocketCloud server at {}", self.server))?;
        Ok((reply.status, reply.body))
    }

    pub async fn get<R: DeserializeOwned>(&self, path: &str) -> anyhow::Result<R> {
        self.call(Method::GET, path, None).await
    }

    pub async fn post<B: Serialize, R: DeserializeOwned>(&self, path: &str, body: &B) -> anyhow::Result<R> {
        self.call(Method::POST, path, Some(serde_json::to_vec(body)?))
            .await
    }

    pub async fn post_empty<R: DeserializeOwned>(&self, path: &str) -> anyhow::Result<R> {
        self.call(Method::POST, path, None).await
    }

    pub async fn patch<B: Serialize, R: DeserializeOwned>(&self, path: &str, body: &B) -> anyhow::Result<R> {
        self.call(Method::PATCH, path, Some(serde_json::to_vec(body)?))
            .await
    }

    pub async fn delete<R: DeserializeOwned>(&self, path: &str) -> anyhow::Result<R> {
        self.call(Method::DELETE, path, None).await
    }

    async fn call<R: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> anyhow::Result<R> {
        let reply = self
            .send(method, path, body)
            .await
            .with_context(|| format!("cannot reach the PocketCloud server at {}", self.server))?;
        if !(200..300).contains(&reply.status) {
            return Err(failure(reply).into());
        }
        serde_json::from_slice(&reply.body).context("unexpected response from server")
    }

    async fn send(&self, method: Method, path: &str, body: Option<Vec<u8>>) -> anyhow::Result<Reply> {
        match &self.link {
            Link::Invalid(why) => anyhow::bail!("{why}"),
            Link::Http { base, http } => {
                let mut req = http.request(method, format!("{base}{path}"));
                if let Some(agent) = &self.agent {
                    req = req.header(USER_AGENT, agent);
                }
                if let Some(t) = &self.token {
                    req = req.bearer_auth(t);
                }
                if let Some(body) = body {
                    req = req.header(CONTENT_TYPE, "application/json").body(body);
                }
                let resp = if self.patience < CONNECT_TIMEOUT {
                    tokio::time::timeout(self.patience, req.send())
                        .await
                        .map_err(|_| anyhow::anyhow!("it didn't answer"))??
                } else {
                    req.send().await?
                };
                let status = resp.status().as_u16();
                let body = resp.bytes().await?;
                Ok(Reply { status, body })
            }
            Link::Iroh(link) => tokio::time::timeout(
                REQUEST_TIMEOUT,
                link.send(
                    method,
                    path,
                    self.token.as_deref(),
                    self.agent.clone().unwrap_or_else(user_agent),
                    body,
                    self.patience,
                ),
            )
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("the server didn't answer in time"))),
        }
    }
}

/// A short name for `server` in messages.
fn describe_server(server: &str) -> String {
    match pocketcloud_net::parse_cloud_address(server) {
        Ok(addr) => format!("pocketcloud://{}…", &addr.id.to_string()[..12]),
        Err(_) => server.to_string(),
    }
}

struct Reply {
    status: u16,
    body: Bytes,
}

/// How this app introduces itself. Shown in the sessions list, so people can
/// tell their sign-ins apart.
fn user_agent() -> String {
    format!(
        "pocketcloud/{} ({})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS
    )
}

pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .user_agent(user_agent())
        .build()
        .expect("http client")
}

/// An encrypted connection to the coordinator, opened on first use and reused.
struct IrohLink {
    addr: EndpointAddr,
    endpoint: tokio::sync::OnceCell<Endpoint>,
    conn: tokio::sync::Mutex<Option<Connection>>,
}

impl IrohLink {
    fn new(addr: EndpointAddr) -> Self {
        Self {
            addr,
            endpoint: tokio::sync::OnceCell::new(),
            conn: tokio::sync::Mutex::new(None),
        }
    }

    /// The open connection, or a new one.
    async fn connection(&self, fresh: bool, patience: Duration) -> anyhow::Result<Connection> {
        let endpoint = self
            .endpoint
            .get_or_try_init(|| pocketcloud_net::coordinator_client(&self.addr))
            .await?;
        let mut current = self.conn.lock().await;
        if let Some(conn) = current.as_ref() {
            if !fresh && conn.close_reason().is_none() {
                return Ok(conn.clone());
            }
        }
        let conn = tokio::time::timeout(
            patience,
            endpoint.connect(self.addr.clone(), pocketcloud_net::API_ALPN),
        )
        .await
        .map_err(|_| anyhow::anyhow!("it didn't answer"))?
        .map_err(|e| anyhow::anyhow!("{e}"))?;
        *current = Some(conn.clone());
        Ok(conn)
    }

    /// One HTTP request on its own stream.
    async fn send(
        &self,
        method: Method,
        path: &str,
        token: Option<&str>,
        agent: String,
        body: Option<Vec<u8>>,
        patience: Duration,
    ) -> anyhow::Result<Reply> {
        // A connection that broke while idle is only noticed when used: then
        // nothing was sent yet, so a new connection can safely be tried.
        let (send, recv) = match self.connection(false, patience).await?.open_bi().await {
            Ok(streams) => streams,
            Err(_) => self.connection(true, patience).await?.open_bi().await?,
        };
        let io = TokioIo::new(tokio::io::join(recv, send));
        let (mut sender, connection) = hyper::client::conn::http1::handshake(io).await?;
        let driver = tokio::spawn(async move {
            let _ = connection.await;
        });
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(HOST, "coordinator")
            .header(USER_AGENT, agent);
        if let Some(t) = token {
            request = request.header(AUTHORIZATION, format!("Bearer {t}"));
        }
        if body.is_some() {
            request = request.header(CONTENT_TYPE, "application/json");
        }
        let request = request.body(Full::new(Bytes::from(body.unwrap_or_default())))?;
        let result = async {
            let response = sender.send_request(request).await?;
            let status = response.status().as_u16();
            let body = Limited::new(response.into_body(), MAX_RESPONSE)
                .collect()
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .to_bytes();
            anyhow::Ok(Reply { status, body })
        }
        .await;
        driver.abort();
        result
    }
}

impl Drop for IrohLink {
    fn drop(&mut self) {
        // Close the endpoint properly (it can't be done here: closing waits).
        if let Some(endpoint) = self.endpoint.take() {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let closing = runtime.spawn(async move { endpoint.close().await });
                CLOSING.lock().unwrap().push(closing);
            }
        }
    }
}

/// Endpoints being closed in the background.
static CLOSING: Mutex<Vec<tokio::task::JoinHandle<()>>> = Mutex::new(Vec::new());

/// Wait until connections to the coordinator that are no longer used have
/// closed properly. Call before the program exits.
pub async fn finish() {
    let pending: Vec<_> = std::mem::take(&mut *CLOSING.lock().unwrap());
    for closing in pending {
        let _ = tokio::time::timeout(Duration::from_secs(3), closing).await;
    }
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

/// Turn an error answer into a readable message.
fn failure(reply: Reply) -> ApiFailure {
    let text = String::from_utf8_lossy(&reply.body);
    let message = match serde_json::from_slice::<ApiError>(&reply.body) {
        Ok(e) => e.error,
        Err(_) if text.is_empty() => format!("request failed: {}", reply.status),
        Err(_) => format!("request failed: {}: {text}", reply.status),
    };
    ApiFailure {
        status: reply.status,
        message,
    }
}
