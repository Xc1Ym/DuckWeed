//! OAuth 2.1 support for remote MCP servers.
//!
//! Remote MCP servers that require OAuth advertise their authorization server
//! through RFC 9728 protected-resource metadata (or through an explicit
//! `oauth.auth_server_metadata_url` override). This module discovers that
//! metadata, registers a client through RFC 7591 dynamic client registration
//! when no client id is configured, runs the PKCE S256 authorization code flow
//! with a loopback redirect, and stores and refreshes the resulting tokens.
//!
//! Tokens live in one JSON file shared by all servers (the caller passes
//! `~/.duckweed/mcp-oauth.json`), keyed by the canonical server URL. The file
//! and its directory are private to the current user. Token values are never
//! printed: every error message is redacted, and URLs are shortened to origin
//! and path before they are embedded in a message.
//!
//! The Streamable HTTP transport owns one [`OAuthSession`] per server, calls
//! [`OAuthSession::authorization_header`] before a request and
//! [`OAuthSession::refresh_after_unauthorized`] after a `401`.

use std::collections::BTreeMap;
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::header::{ACCEPT, CONTENT_TYPE};
use serde_json::{Map, Value};
use tokio::sync::Mutex as AsyncMutex;

/// A token is refreshed when it expires within this many seconds.
const TOKEN_REFRESH_MARGIN_SECS: i64 = 60;
/// Timeout of every OAuth HTTP request (connect, send and body read).
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
/// Largest OAuth response body accepted.
const MAX_BODY_BYTES: usize = 1024 * 1024;
/// How much of a failed response body is quoted in the error message.
const ERROR_BODY_CHARS: usize = 400;
/// How long the interactive flow waits for the browser redirect.
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(180);
/// How much of a server-provided error description is kept.
const ERROR_DESCRIPTION_CHARS: usize = 200;
/// Loopback redirect path registered and served by the interactive flow.
const CALLBACK_PATH: &str = "/callback";
/// Client name sent to the dynamic client registration endpoint.
const CLIENT_NAME: &str = "duckweed";

/// The `"oauth": {...}` object of one Streamable HTTP server entry.
///
/// Every field is optional: an empty object is still a valid configuration and
/// enables the default discovery flow.
#[allow(dead_code)] // Constructed by the HTTP transport wiring; covered by the tests here.
#[derive(Clone, Debug, Default)]
pub(crate) struct OAuthConfig {
    /// Pre-registered client id; disables dynamic client registration.
    pub client_id: Option<String>,
    /// Client secret for `client_secret_post` at the token endpoint.
    pub client_secret: Option<String>,
    /// Scopes requested by the authorization code flow.
    pub scopes: Vec<String>,
    /// Loopback redirect port; `None` or `0` picks any free port.
    pub callback_port: Option<u16>,
    /// Explicit RFC 8414 metadata URL; skips RFC 9728 discovery.
    pub auth_server_metadata_url: Option<String>,
}

#[allow(dead_code)] // Same: the HTTP transport consumes this API once wired.
impl OAuthConfig {
    /// Parse the `"oauth"` member of a server entry.
    ///
    /// A missing or `null` member yields the default (unconfigured) value and
    /// unknown fields are ignored. Wrong field types are reported in Chinese.
    pub(crate) fn from_json(value: Option<&Value>) -> Result<Self, String> {
        let Some(value) = value else {
            return Ok(Self::default());
        };
        if value.is_null() {
            return Ok(Self::default());
        }
        let Some(object) = value.as_object() else {
            return Err("oauth 必须是 JSON 对象".to_string());
        };
        Ok(Self {
            client_id: optional_string(object, "client_id")?,
            client_secret: optional_string(object, "client_secret")?,
            scopes: parse_scopes(object)?,
            callback_port: parse_callback_port(object)?,
            auth_server_metadata_url: optional_string(object, "auth_server_metadata_url")?,
        })
    }

    /// Whether the server entry asked for OAuth.
    pub(crate) fn is_configured(&self) -> bool {
        self.client_id.is_some()
            || self.client_secret.is_some()
            || !self.scopes.is_empty()
            || self.callback_port.is_some()
            || self.auth_server_metadata_url.is_some()
    }
}

fn optional_string(object: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if value.trim().is_empty() => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!("oauth.{key} 必须是字符串")),
    }
}

fn parse_scopes(object: &Map<String, Value>) -> Result<Vec<String>, String> {
    match object.get("scopes") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut scopes = Vec::with_capacity(items.len());
            for item in items {
                let Some(scope) = item.as_str() else {
                    return Err("oauth.scopes 必须是字符串数组".to_string());
                };
                if !scope.trim().is_empty() {
                    scopes.push(scope.to_string());
                }
            }
            Ok(scopes)
        }
        Some(_) => Err("oauth.scopes 必须是字符串数组".to_string()),
    }
}

fn parse_callback_port(object: &Map<String, Value>) -> Result<Option<u16>, String> {
    const MESSAGE: &str = "oauth.callback_port 必须是 0-65535 的整数";
    match object.get("callback_port") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => {
            match number.as_u64().and_then(|port| u16::try_from(port).ok()) {
                Some(port) => Ok(Some(port)),
                None => Err(MESSAGE.to_string()),
            }
        }
        Some(_) => Err(MESSAGE.to_string()),
    }
}

/// Authorization server metadata (the parts this client needs).
#[allow(dead_code)] // `issuer` and the advertised methods are diagnostics used by tests.
#[derive(Clone, Debug)]
pub(crate) struct AuthServerMetadata {
    issuer: Option<String>,
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: Option<String>,
    scopes_supported: Vec<String>,
    code_challenge_methods_supported: Vec<String>,
}

/// Client credentials, either configured or obtained from registration.
#[derive(Clone, Debug)]
struct ClientCredentials {
    client_id: String,
    client_secret: Option<String>,
}

/// A dynamically registered client, cached for the lifetime of the session.
#[derive(Clone, Debug)]
struct CachedClient {
    redirect_uri: String,
    credentials: ClientCredentials,
}

/// One failed OAuth HTTP exchange.
#[derive(Debug)]
struct HttpError {
    /// HTTP status when a response arrived; `None` for transport/parse errors.
    status: Option<u16>,
    /// Chinese message, already redacted.
    message: String,
}

impl HttpError {
    fn message(message: String) -> Self {
        Self {
            status: None,
            message,
        }
    }
}

/// One server's stored token, as kept in the shared token-store file.
#[derive(Clone, Debug)]
pub(crate) struct StoredToken {
    access_token: String,
    refresh_token: Option<String>,
    expires_at: Option<i64>,
    token_endpoint: Option<String>,
    client_id: Option<String>,
    client_secret: Option<String>,
    scope: Option<String>,
}

impl StoredToken {
    fn from_json(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let access_token = object
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())?
            .to_string();
        Some(Self {
            access_token,
            refresh_token: json_string(object, "refresh_token"),
            expires_at: object.get("expires_at").and_then(Value::as_i64),
            token_endpoint: json_string(object, "token_endpoint"),
            client_id: json_string(object, "client_id"),
            client_secret: json_string(object, "client_secret"),
            scope: json_string(object, "scope"),
        })
    }

    fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert(
            "access_token".to_string(),
            Value::String(self.access_token.clone()),
        );
        if let Some(refresh_token) = &self.refresh_token {
            object.insert(
                "refresh_token".to_string(),
                Value::String(refresh_token.clone()),
            );
        }
        if let Some(expires_at) = self.expires_at {
            object.insert("expires_at".to_string(), Value::from(expires_at));
        }
        if let Some(token_endpoint) = &self.token_endpoint {
            object.insert(
                "token_endpoint".to_string(),
                Value::String(token_endpoint.clone()),
            );
        }
        if let Some(client_id) = &self.client_id {
            object.insert("client_id".to_string(), Value::String(client_id.clone()));
        }
        if let Some(client_secret) = &self.client_secret {
            object.insert(
                "client_secret".to_string(),
                Value::String(client_secret.clone()),
            );
        }
        if let Some(scope) = &self.scope {
            object.insert("scope".to_string(), Value::String(scope.clone()));
        }
        Value::Object(object)
    }

    /// Whether the access token should be refreshed before the next request.
    fn needs_refresh(&self, now: i64) -> bool {
        self.expires_at
            .is_some_and(|expires_at| expires_at <= now + TOKEN_REFRESH_MARGIN_SECS)
    }
}

/// The token endpoint response.
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
    scope: Option<String>,
}

/// One server's OAuth state: configuration, token store and HTTP client.
///
/// The type is `Send + Sync` and every method takes `&self`; the HTTP transport
/// may keep it in an `Arc` and call it from several tasks. Interactive
/// authorization and refresh are serialised by an internal async mutex, so two
/// concurrent `401`s can never open two browser flows.
#[allow(dead_code)] // Constructed by the HTTP transport wiring; covered by the tests here.
pub(crate) struct OAuthSession {
    /// Canonical URL of the MCP server; token-store key and `resource` value.
    server_url: String,
    config: OAuthConfig,
    store_path: PathBuf,
    client: reqwest::Client,
    /// Serialises refresh and interactive authorization.
    flow: AsyncMutex<()>,
    /// Dynamic registration result, reused when the redirect URI matches.
    registered_client: AsyncMutex<Option<CachedClient>>,
}

#[allow(dead_code)] // Same as the type: the transport wiring calls into this impl.
impl OAuthSession {
    /// Create the OAuth state for one remote server.
    ///
    /// `store_path` is the token-store JSON file shared by all MCP servers.
    pub(crate) fn new(
        server_url: &str,
        config: OAuthConfig,
        store_path: PathBuf,
    ) -> Result<Self, String> {
        let server_url = canonical_server_url(server_url)?;
        if let Some(url) = &config.auth_server_metadata_url {
            ensure_safe_url(url)
                .map_err(|message| format!("oauth.auth_server_metadata_url 无效：{message}"))?;
        }
        let client = reqwest::Client::builder()
            .user_agent(concat!("duckweed-mcp/", env!("CARGO_PKG_VERSION")))
            .timeout(HTTP_TIMEOUT)
            .build()
            .map_err(|error| format!("创建 OAuth HTTP 客户端失败：{error}"))?;
        Ok(Self {
            server_url,
            config,
            store_path,
            client,
            flow: AsyncMutex::new(()),
            registered_client: AsyncMutex::new(None),
        })
    }

    /// Bearer token for the next request; refreshes or authorizes when needed.
    pub(crate) async fn authorization_header(&self) -> Result<String, String> {
        // Fast path: a stored token that is still valid needs no lock.
        if let Some(token) = self.load_token() {
            if !token.needs_refresh(now_secs()) {
                return Ok(bearer_token(&token.access_token));
            }
        }
        let _guard = self.flow.lock().await;
        // Re-check after acquiring the lock: a concurrent caller may have just
        // refreshed the token or completed the interactive flow.
        if let Some(token) = self.load_token() {
            if !token.needs_refresh(now_secs()) {
                return Ok(bearer_token(&token.access_token));
            }
            if let Some(refreshed) = self.refresh_stored().await? {
                return Ok(bearer_token(&refreshed.access_token));
            }
        }
        let token = self.authorize().await?;
        Ok(bearer_token(&token.access_token))
    }

    /// Refresh the access token once after the server answered `401`.
    ///
    /// Falls back to the interactive flow when there is no refresh token or the
    /// authorization server rejected it.
    pub(crate) async fn refresh_after_unauthorized(&self) -> Result<String, String> {
        let _guard = self.flow.lock().await;
        if let Some(refreshed) = self.refresh_stored().await? {
            return Ok(bearer_token(&refreshed.access_token));
        }
        let token = self.authorize().await?;
        Ok(bearer_token(&token.access_token))
    }

    /// Whether a token (valid or not) is stored for this server.
    pub(crate) fn has_stored_token(&self) -> bool {
        self.load_token().is_some()
    }

    /// Discover the authorization server metadata.
    ///
    /// Implementation helper: the transport does not call it directly, but the
    /// tests drive discovery against a mock server without a browser.
    pub(crate) async fn discover(&self) -> Result<AuthServerMetadata, String> {
        if let Some(url) = &self.config.auth_server_metadata_url {
            let value = self.get_json(url).await.map_err(|error| error.message)?;
            return parse_auth_server_metadata(&value, url);
        }
        let authorization_servers = self.protected_resource().await?;
        let issuer = authorization_servers.first().ok_or_else(|| {
            "受保护资源元数据没有声明 authorization_servers，无法继续 OAuth 发现".to_string()
        })?;
        self.auth_server_metadata(issuer).await
    }

    /// Exchange an authorization code and persist the resulting token.
    ///
    /// Implementation helper: the interactive flow uses [`Self::exchange_at`];
    /// this wrapper runs discovery and registration first so tests can complete
    /// the token exchange without a browser.
    pub(crate) async fn exchange_code(
        &self,
        code: &str,
        verifier: &str,
        redirect_uri: &str,
    ) -> Result<StoredToken, String> {
        let metadata = self.discover().await?;
        let client = self.resolve_client(&metadata, redirect_uri).await?;
        let token = self
            .exchange_at(
                &metadata.token_endpoint,
                &client,
                code,
                verifier,
                redirect_uri,
            )
            .await
            .map_err(|error| error.message)?;
        self.store_token(&token)?;
        Ok(token)
    }

    /// Refresh a token by its refresh-token value and persist the result.
    ///
    /// Implementation helper: production refresh uses [`Self::refresh_stored`],
    /// which also deletes a token the server rejected; this wrapper exists so a
    /// test can observe the error of a rejecting token endpoint.
    pub(crate) async fn refresh_token(&self, refresh: &str) -> Result<StoredToken, String> {
        let stored = self.load_token();
        let token_endpoint = match stored
            .as_ref()
            .and_then(|token| token.token_endpoint.clone())
        {
            Some(endpoint) => endpoint,
            None => self.discover().await?.token_endpoint,
        };
        let client = match stored.as_ref() {
            Some(token) => {
                self.refresh_client(token.client_id.as_deref(), token.client_secret.as_deref())?
            }
            None => self.refresh_client(None, None)?,
        };
        let scope = stored.as_ref().and_then(|token| token.scope.as_deref());
        let token = self
            .refresh_at(&token_endpoint, refresh, &client, scope)
            .await
            .map_err(|error| error.message)?;
        self.store_token(&token)?;
        Ok(token)
    }

    /// Run the interactive authorization code flow.
    ///
    /// The caller must hold `self.flow`, which keeps two concurrent requests
    /// from opening two browser windows.
    async fn authorize(&self) -> Result<StoredToken, String> {
        let metadata = self.discover().await?;
        let requested_port = self.config.callback_port.unwrap_or(0);
        let listener = TcpListener::bind(("127.0.0.1", requested_port)).map_err(|error| {
            format!("无法监听本地授权回调端口 127.0.0.1:{requested_port}：{error}")
        })?;
        let port = listener
            .local_addr()
            .map_err(|error| format!("读取本地授权回调端口失败：{error}"))?
            .port();
        let redirect_uri = format!("http://127.0.0.1:{port}{CALLBACK_PATH}");
        let client = self.resolve_client(&metadata, &redirect_uri).await?;
        // RFC 7636: 32 random bytes, base64url without padding.
        let verifier = base64url_encode(&random_bytes(32));
        let challenge = base64url_encode(&sha256(verifier.as_bytes()));
        let state = base64url_encode(&random_bytes(16));
        let url = authorization_url(
            &metadata,
            &client.client_id,
            &redirect_uri,
            &challenge,
            &state,
            &self.config.scopes,
            &self.server_url,
        )?;
        match open_browser(&url) {
            Ok(()) => {}
            // A headless machine cannot spawn a browser; print the URL so the
            // user can open it elsewhere. The URL carries no token.
            Err(error) => {
                eprintln!("无法自动打开浏览器（{error}），请手动访问以下地址完成授权：\n{url}")
            }
        }
        let code = tokio::task::spawn_blocking(move || {
            wait_for_callback(listener, state, CALLBACK_TIMEOUT)
        })
        .await
        .map_err(|error| format!("等待授权回调的后台任务异常结束：{error}"))??;
        let token = self
            .exchange_at(
                &metadata.token_endpoint,
                &client,
                &code,
                &verifier,
                &redirect_uri,
            )
            .await
            .map_err(|error| error.message)?;
        self.store_token(&token)?;
        Ok(token)
    }

    /// Refresh the stored token if there is a refresh token.
    ///
    /// Returns `Ok(None)` when there is nothing to refresh, or when the server
    /// rejected the refresh token with `400`/`401` (the stale token is deleted
    /// so the caller can run the interactive flow).
    async fn refresh_stored(&self) -> Result<Option<StoredToken>, String> {
        let Some(token) = self.load_token() else {
            return Ok(None);
        };
        let Some(refresh) = token.refresh_token.clone() else {
            return Ok(None);
        };
        let token_endpoint = match token.token_endpoint.clone() {
            Some(endpoint) => endpoint,
            None => self.discover().await?.token_endpoint,
        };
        let client =
            self.refresh_client(token.client_id.as_deref(), token.client_secret.as_deref())?;
        match self
            .refresh_at(&token_endpoint, &refresh, &client, token.scope.as_deref())
            .await
        {
            Ok(refreshed) => {
                self.store_token(&refreshed)?;
                Ok(Some(refreshed))
            }
            Err(error) if matches!(error.status, Some(400 | 401)) => {
                self.remove_token();
                Ok(None)
            }
            Err(error) => Err(format!("刷新访问令牌失败：{}", error.message)),
        }
    }

    /// Client credentials for a refresh request.
    fn refresh_client(
        &self,
        stored_id: Option<&str>,
        stored_secret: Option<&str>,
    ) -> Result<ClientCredentials, String> {
        let client_id = match stored_id {
            Some(client_id) => client_id.to_string(),
            None => self.config.client_id.clone().ok_or_else(|| {
                "已保存的授权信息缺少 client_id，无法刷新令牌，需要重新授权".to_string()
            })?,
        };
        Ok(ClientCredentials {
            client_id,
            client_secret: stored_secret
                .map(str::to_string)
                .or_else(|| self.config.client_secret.clone()),
        })
    }

    /// Resolve the client id/secret, registering a client when necessary.
    async fn resolve_client(
        &self,
        metadata: &AuthServerMetadata,
        redirect_uri: &str,
    ) -> Result<ClientCredentials, String> {
        if let Some(client_id) = &self.config.client_id {
            return Ok(ClientCredentials {
                client_id: client_id.clone(),
                client_secret: self.config.client_secret.clone(),
            });
        }
        let mut cached = self.registered_client.lock().await;
        if let Some(client) = cached
            .as_ref()
            .filter(|client| client.redirect_uri == redirect_uri)
        {
            return Ok(client.credentials.clone());
        }
        let endpoint = metadata.registration_endpoint.as_deref().ok_or_else(|| {
            "授权服务器没有提供 registration_endpoint，且没有配置 oauth.client_id，无法注册 OAuth 客户端"
                .to_string()
        })?;
        let credentials = self
            .register_client(endpoint, redirect_uri)
            .await
            .map_err(|error| error.message)?;
        *cached = Some(CachedClient {
            redirect_uri: redirect_uri.to_string(),
            credentials: credentials.clone(),
        });
        Ok(credentials)
    }

    /// RFC 7591 dynamic client registration.
    async fn register_client(
        &self,
        registration_endpoint: &str,
        redirect_uri: &str,
    ) -> Result<ClientCredentials, HttpError> {
        let body = serde_json::json!({
            "client_name": CLIENT_NAME,
            "redirect_uris": [redirect_uri],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        });
        let value = self.post_json(registration_endpoint, &body).await?;
        let object = value
            .as_object()
            .ok_or_else(|| HttpError::message("动态客户端注册的响应不是 JSON 对象".to_string()))?;
        let client_id = object
            .get("client_id")
            .and_then(Value::as_str)
            .filter(|client_id| !client_id.is_empty())
            .ok_or_else(|| HttpError::message("动态客户端注册的响应缺少 client_id".to_string()))?
            .to_string();
        let client_secret = object
            .get("client_secret")
            .and_then(Value::as_str)
            .filter(|secret| !secret.is_empty())
            .map(str::to_string);
        Ok(ClientCredentials {
            client_id,
            client_secret,
        })
    }

    /// POST an authorization-code exchange to one token endpoint.
    async fn exchange_at(
        &self,
        token_endpoint: &str,
        client: &ClientCredentials,
        code: &str,
        verifier: &str,
        redirect_uri: &str,
    ) -> Result<StoredToken, HttpError> {
        let form = authorization_code_form(code, verifier, redirect_uri, client, &self.server_url);
        let mut secrets: Vec<&str> = vec![code, verifier, self.server_url.as_str()];
        if let Some(secret) = client.client_secret.as_deref() {
            secrets.push(secret);
        }
        let value = self.post_form(token_endpoint, &form, &secrets).await?;
        let response = parse_token_response(&value).map_err(HttpError::message)?;
        Ok(StoredToken {
            access_token: response.access_token,
            refresh_token: response.refresh_token,
            expires_at: response
                .expires_in
                .map(|seconds| now_secs().saturating_add(seconds)),
            token_endpoint: Some(token_endpoint.to_string()),
            client_id: Some(client.client_id.clone()),
            client_secret: client.client_secret.clone(),
            scope: response.scope.or_else(|| self.configured_scope()),
        })
    }

    /// POST a refresh to one token endpoint.
    async fn refresh_at(
        &self,
        token_endpoint: &str,
        refresh: &str,
        client: &ClientCredentials,
        previous_scope: Option<&str>,
    ) -> Result<StoredToken, HttpError> {
        let form = refresh_form(refresh, client, &self.server_url);
        let mut secrets: Vec<&str> = vec![refresh, self.server_url.as_str()];
        if let Some(secret) = client.client_secret.as_deref() {
            secrets.push(secret);
        }
        let value = self.post_form(token_endpoint, &form, &secrets).await?;
        let response = parse_token_response(&value).map_err(HttpError::message)?;
        Ok(StoredToken {
            access_token: response.access_token,
            // A server may keep the old refresh token by not rotating it.
            refresh_token: response.refresh_token.or_else(|| Some(refresh.to_string())),
            expires_at: response
                .expires_in
                .map(|seconds| now_secs().saturating_add(seconds)),
            token_endpoint: Some(token_endpoint.to_string()),
            client_id: Some(client.client_id.clone()),
            client_secret: client.client_secret.clone(),
            scope: response
                .scope
                .or_else(|| previous_scope.map(str::to_string))
                .or_else(|| self.configured_scope()),
        })
    }

    /// RFC 9728 protected-resource metadata: the authorization server URLs.
    async fn protected_resource(&self) -> Result<Vec<String>, String> {
        let candidates = protected_resource_candidates(&self.server_url)?;
        let mut failures: Vec<String> = Vec::new();
        for url in candidates {
            match self.get_json(&url).await {
                Ok(value) => {
                    let servers =
                        string_array(value.get("authorization_servers")).unwrap_or_default();
                    if servers.is_empty() {
                        return Err(format!(
                            "受保护资源元数据 {} 没有声明 authorization_servers",
                            redact_url(&url)
                        ));
                    }
                    return Ok(servers);
                }
                Err(error) if is_missing_status(error.status) => failures.push(error.message),
                Err(error) => return Err(error.message),
            }
        }
        Err(format!(
            "未找到 OAuth 受保护资源元数据（RFC 9728）：{}",
            failures.join("；")
        ))
    }

    /// RFC 8414 authorization-server metadata, with the OpenID Connect fallback.
    async fn auth_server_metadata(&self, issuer: &str) -> Result<AuthServerMetadata, String> {
        ensure_safe_url(issuer)?;
        let mut failures: Vec<String> = Vec::new();
        for suffix in [
            "/.well-known/oauth-authorization-server",
            "/.well-known/openid-configuration",
        ] {
            for url in well_known_candidates(issuer, suffix)? {
                match self.get_json(&url).await {
                    Ok(value) => match parse_auth_server_metadata(&value, &url) {
                        Ok(metadata) => return Ok(metadata),
                        Err(error) => failures.push(error),
                    },
                    Err(error) => failures.push(error.message),
                }
            }
        }
        Err(format!("获取授权服务器元数据失败：{}", failures.join("；")))
    }

    /// One JSON GET, with URL validation, body cap and redaction.
    async fn get_json(&self, url: &str) -> Result<Value, HttpError> {
        let request = self.client.get(url).header(ACCEPT, "application/json");
        self.send(request, url, &[]).await
    }

    /// One JSON POST, with URL validation, body cap and redaction.
    async fn post_json(&self, url: &str, body: &Value) -> Result<Value, HttpError> {
        let request = self
            .client
            .post(url)
            .header(ACCEPT, "application/json")
            .header(CONTENT_TYPE, "application/json")
            .json(body);
        self.send(request, url, &[]).await
    }

    /// One form POST (token endpoint), with URL validation and redaction.
    async fn post_form(
        &self,
        url: &str,
        form: &str,
        extra_secrets: &[&str],
    ) -> Result<Value, HttpError> {
        let request = self
            .client
            .post(url)
            .header(ACCEPT, "application/json")
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(form.to_string());
        self.send(request, url, extra_secrets).await
    }

    /// Send a request, cap and read the body, then parse it as JSON.
    async fn send(
        &self,
        request: reqwest::RequestBuilder,
        url: &str,
        extra_secrets: &[&str],
    ) -> Result<Value, HttpError> {
        ensure_safe_url(url).map_err(HttpError::message)?;
        let response = request.send().await.map_err(|error| {
            HttpError::message(format!(
                "请求 {} 失败：{}",
                redact_url(url),
                self.redact_with(&error.to_string(), extra_secrets)
            ))
        })?;
        let status = response.status().as_u16();
        let body = self.read_body(response, url, extra_secrets).await?;
        if !(200..=299).contains(&status) {
            let excerpt = self.error_excerpt(&body, extra_secrets);
            return Err(HttpError {
                status: Some(status),
                message: format!("请求 {} 失败：HTTP {status}：{excerpt}", redact_url(url)),
            });
        }
        serde_json::from_str::<Value>(&body).map_err(|error| {
            HttpError::message(format!("解析 {} 的响应失败：{error}", redact_url(url)))
        })
    }

    /// Read a response body, refusing anything larger than [`MAX_BODY_BYTES`].
    async fn read_body(
        &self,
        mut response: reqwest::Response,
        url: &str,
        extra_secrets: &[&str],
    ) -> Result<String, HttpError> {
        if let Some(length) = response.content_length() {
            if length > MAX_BODY_BYTES as u64 {
                return Err(HttpError::message(format!(
                    "{} 的响应体过大（{length} 字节）",
                    redact_url(url)
                )));
            }
        }
        let mut body = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    if body.len() + chunk.len() > MAX_BODY_BYTES {
                        return Err(HttpError::message(format!(
                            "{} 的响应体超过 {MAX_BODY_BYTES} 字节上限",
                            redact_url(url)
                        )));
                    }
                    body.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(error) => {
                    return Err(HttpError::message(format!(
                        "读取 {} 的响应失败：{}",
                        redact_url(url),
                        self.redact_with(&error.to_string(), extra_secrets)
                    )));
                }
            }
        }
        Ok(String::from_utf8_lossy(&body).into_owned())
    }

    /// A short redacted excerpt of a failed response body.
    fn error_excerpt(&self, body: &str, extra_secrets: &[&str]) -> String {
        self.redact_with(body, extra_secrets)
            .trim()
            .chars()
            .take(ERROR_BODY_CHARS)
            .collect()
    }

    /// Redact token values known to this session plus the given extras.
    fn redact_with(&self, text: &str, extra_secrets: &[&str]) -> String {
        let mut secrets: Vec<String> = Vec::new();
        if let Some(secret) = &self.config.client_secret {
            secrets.push(secret.clone());
        }
        if let Some(token) = self.load_token() {
            secrets.push(token.access_token);
            if let Some(refresh) = token.refresh_token {
                secrets.push(refresh);
            }
            if let Some(secret) = token.client_secret {
                secrets.push(secret);
            }
        }
        secrets.extend(extra_secrets.iter().map(|secret| (*secret).to_string()));
        redact_text(text, &secrets)
    }

    /// The configured scopes joined the way the `scope` parameter wants them.
    fn configured_scope(&self) -> Option<String> {
        if self.config.scopes.is_empty() {
            None
        } else {
            Some(self.config.scopes.join(" "))
        }
    }

    /// The stored token of this server, if the store file holds a valid entry.
    fn load_token(&self) -> Option<StoredToken> {
        load_store(&self.store_path).get(&self.server_url).cloned()
    }

    /// Insert or replace the stored token of this server.
    fn store_token(&self, token: &StoredToken) -> Result<(), String> {
        let _guard = token_store_guard();
        let mut tokens = load_store(&self.store_path);
        tokens.insert(self.server_url.clone(), token.clone());
        save_store(&self.store_path, &tokens)
    }

    /// Delete the stored token of this server; a failure is reported but not fatal.
    fn remove_token(&self) {
        let _guard = token_store_guard();
        let mut tokens = load_store(&self.store_path);
        if tokens.remove(&self.server_url).is_none() {
            return;
        }
        if let Err(error) = save_store(&self.store_path, &tokens) {
            eprintln!("警告：清理已失效的 OAuth 令牌失败：{error}");
        }
    }
}

/// The `Authorization` header value for one access token.
fn bearer_token(access_token: &str) -> String {
    format!("Bearer {access_token}")
}

/// Current Unix time in seconds.
fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}

/// Canonical form of a server URL: no fragment, no query, no root trailing slash.
///
/// The canonical string is both the token-store key and the `resource`
/// indicator sent to the authorization server, so it must be stable across the
/// requests of one session and across processes.
fn canonical_server_url(server_url: &str) -> Result<String, String> {
    let mut url =
        reqwest::Url::parse(server_url).map_err(|error| format!("MCP 服务器地址无效：{error}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!(
            "MCP 服务器地址只支持 http/https：{}",
            redact_url(server_url)
        ));
    }
    url.set_fragment(None);
    url.set_query(None);
    let mut text = url.to_string();
    if url.path() == "/" && text.ends_with('/') {
        text.pop();
    }
    Ok(text)
}

/// Validate an OAuth endpoint URL: https everywhere, http only on loopback.
fn ensure_safe_url(url: &str) -> Result<reqwest::Url, String> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|error| format!("OAuth 端点地址无效（{}）：{error}", redact_url(url)))?;
    match parsed.scheme() {
        "https" => Ok(parsed),
        "http" if is_loopback(parsed.host_str()) => Ok(parsed),
        "http" => Err(format!(
            "OAuth 端点必须使用 https（仅本机回环地址允许 http）：{}",
            redact_url(url)
        )),
        scheme => Err(format!(
            "OAuth 端点不支持 {scheme} 协议：{}",
            redact_url(url)
        )),
    }
}

/// Whether a URL host is a loopback address that may use plain http.
fn is_loopback(host: Option<&str>) -> bool {
    matches!(
        host.map(str::to_ascii_lowercase).as_deref(),
        Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
    )
}

/// Strip a URL's query and fragment, which may carry credentials.
fn redact_url(url: &str) -> String {
    let cut = url.find(['?', '#']).unwrap_or(url.len());
    url[..cut].to_string()
}

/// Strip the query/fragment of every URL embedded in free-form error text.
fn strip_url_queries(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let next = [rest.find("http://"), rest.find("https://")]
            .into_iter()
            .flatten()
            .min();
        let Some(start) = next else {
            output.push_str(rest);
            return output;
        };
        output.push_str(&rest[..start]);
        let tail = &rest[start..];
        let end = tail
            .find(|character: char| {
                character.is_whitespace()
                    || matches!(character, '"' | '\'' | ')' | ']' | '}' | '<' | '>')
            })
            .unwrap_or(tail.len());
        output.push_str(&redact_url(&tail[..end]));
        rest = &tail[end..];
    }
}

/// JSON field names that carry a token or a secret.
fn token_field_pattern() -> &'static regex::Regex {
    static PATTERN: OnceLock<regex::Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        regex::Regex::new(
            r#"(?i)("(?:access_token|refresh_token|id_token|client_secret|code_verifier)"\s*:\s*")[^"]*(")"#,
        )
        .expect("static token-field redaction regex is valid")
    })
}

/// Query/form parameter names that carry a token or a secret.
fn token_query_pattern() -> &'static regex::Regex {
    static PATTERN: OnceLock<regex::Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        regex::Regex::new(
            r#"(?i)((?:access_token|refresh_token|id_token|client_secret|code_verifier|code)=)[^&\s"'<>]+"#,
        )
        .expect("static token-query redaction regex is valid")
    })
}

/// Redact known secret values, token-shaped JSON fields and URL queries.
fn redact_text(text: &str, secrets: &[String]) -> String {
    let mut redacted = text.to_string();
    for secret in secrets {
        if secret.len() >= 4 {
            redacted = redacted.replace(secret, "[REDACTED]");
        }
    }
    redacted = token_field_pattern()
        .replace_all(&redacted, "${1}[REDACTED]${2}")
        .into_owned();
    redacted = token_query_pattern()
        .replace_all(&redacted, "${1}[REDACTED]")
        .into_owned();
    strip_url_queries(&redacted)
}

/// Escape text interpolated into the tiny callback HTML page.
fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Wait for the browser redirect on the loopback listener and return the code.
///
/// Runs on the blocking thread pool. Accepts exactly one authorization response
/// within `timeout`, verifies the `state` value and answers with a small Chinese
/// HTML page before returning.
fn wait_for_callback(
    listener: TcpListener,
    expected_state: String,
    timeout: Duration,
) -> Result<String, String> {
    listener
        .set_nonblocking(true)
        .map_err(|error| format!("设置授权回调端口为非阻塞失败：{error}"))?;
    let deadline = Instant::now() + timeout;
    loop {
        if Instant::now() >= deadline {
            return Err(format!(
                "等待浏览器授权超时（{} 秒），请重试并确认浏览器已打开授权页面",
                timeout.as_secs()
            ));
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                if let Err(error) = stream.set_nonblocking(false) {
                    return Err(format!("接收授权回调失败：{error}"));
                }
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let request = match read_callback_request(&mut stream) {
                    Ok(request) => request,
                    Err(error) => {
                        let _ = write_callback_page(&mut stream, 400, "授权失败", &error);
                        continue;
                    }
                };
                let params = match parse_callback_request(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        let _ = write_callback_page(&mut stream, 400, "授权失败", &error);
                        continue;
                    }
                };
                if params.error.is_some() {
                    let error = callback_error(&params);
                    let _ = write_callback_page(&mut stream, 400, "授权失败", &error);
                    return Err(error);
                }
                if params.state.as_deref() != Some(expected_state.as_str()) {
                    let error =
                        "授权回调的 state 与请求不一致，可能存在安全风险，请重试".to_string();
                    let _ = write_callback_page(&mut stream, 400, "授权失败", &error);
                    return Err(error);
                }
                let Some(code) = params.code else {
                    let error = "授权回调缺少 code 参数".to_string();
                    let _ = write_callback_page(&mut stream, 400, "授权失败", &error);
                    return Err(error);
                };
                let _ =
                    write_callback_page(&mut stream, 200, "授权完成", "授权完成，可以关闭此页面");
                return Ok(code);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => return Err(format!("接收授权回调失败：{error}")),
        }
    }
}

/// Read the HTTP request line and headers of one callback connection.
fn read_callback_request(stream: &mut TcpStream) -> Result<String, String> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let read = stream
            .read(&mut chunk)
            .map_err(|error| format!("读取授权回调请求失败：{error}"))?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
        if buffer.len() > 16 * 1024 {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buffer).into_owned())
}

/// The query parameters of the authorization redirect.
#[derive(Default)]
struct CallbackParams {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

/// Parse `GET /callback?code=...&state=... HTTP/1.1` into its query values.
fn parse_callback_request(request: &str) -> Result<CallbackParams, String> {
    let request_line = request
        .lines()
        .next()
        .ok_or_else(|| "授权回调请求为空".to_string())?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    if method != "GET" {
        return Err(format!("授权回调只接受 GET 请求，收到 {method}"));
    }
    let target = parts
        .next()
        .ok_or_else(|| "授权回调请求缺少路径".to_string())?;
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, query),
        None => (target, ""),
    };
    if path != CALLBACK_PATH {
        return Err(format!("授权回调路径 {path} 不是预期的 {CALLBACK_PATH}"));
    }
    let mut params = CallbackParams::default();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (name, value) = match pair.split_once('=') {
            Some((name, value)) => (name, value),
            None => (pair, ""),
        };
        let value = percent_decode(value)?;
        match percent_decode(name)?.as_str() {
            "code" => params.code = Some(value),
            "state" => params.state = Some(value),
            "error" => params.error = Some(value),
            "error_description" => params.error_description = Some(value),
            _ => {}
        }
    }
    Ok(params)
}

/// A Chinese error message for the `error` returned by the authorization server.
fn callback_error(params: &CallbackParams) -> String {
    let error = params.error.as_deref().unwrap_or("未知错误");
    let message = match error {
        "access_denied" => "授权被拒绝（access_denied），未获得访问令牌".to_string(),
        "invalid_scope" => "授权请求的 scope 无效（invalid_scope）".to_string(),
        "temporarily_unavailable" => "授权服务器暂时不可用（temporarily_unavailable）".to_string(),
        other => format!("授权失败（{other}）"),
    };
    match params
        .error_description
        .as_deref()
        .filter(|description| !description.is_empty())
    {
        Some(description) => {
            let description: String = description.chars().take(ERROR_DESCRIPTION_CHARS).collect();
            format!("{message}：{description}")
        }
        None => message,
    }
}

/// Answer the browser with a tiny Chinese page.
fn write_callback_page(
    stream: &mut TcpStream,
    status: u16,
    title: &str,
    message: &str,
) -> std::io::Result<()> {
    let reason = if status == 200 { "OK" } else { "Bad Request" };
    let html = format!(
        "<!doctype html><html lang=\"zh-CN\"><head><meta charset=\"utf-8\"><title>{title}</title></head><body><p>{message}</p></body></html>",
        title = html_escape(title),
        message = html_escape(message),
    );
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
        html.len()
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()
}

/// Open the authorization page in the user's default browser, without waiting.
fn open_browser(url: &str) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    let (program, arguments): (&str, &[&str]) = ("open", &[]);
    #[cfg(target_os = "windows")]
    let (program, arguments): (&str, &[&str]) = ("cmd", &["/C", "start", ""]);
    #[cfg(all(unix, not(target_os = "macos")))]
    let (program, arguments): (&str, &[&str]) = ("xdg-open", &[]);
    std::process::Command::new(program)
        .args(arguments)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_child| ())
}

/// Build the authorization request URL for the PKCE code flow.
fn authorization_url(
    metadata: &AuthServerMetadata,
    client_id: &str,
    redirect_uri: &str,
    code_challenge: &str,
    state: &str,
    scopes: &[String],
    resource: &str,
) -> Result<String, String> {
    let mut url = reqwest::Url::parse(&metadata.authorization_endpoint)
        .map_err(|error| format!("授权服务器 authorization_endpoint 无效：{error}"))?;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("response_type", "code");
        query.append_pair("client_id", client_id);
        query.append_pair("redirect_uri", redirect_uri);
        query.append_pair("code_challenge", code_challenge);
        query.append_pair("code_challenge_method", "S256");
        query.append_pair("state", state);
        if !scopes.is_empty() {
            query.append_pair("scope", &scopes.join(" "));
        }
        query.append_pair("resource", resource);
    }
    Ok(url.to_string())
}

/// Form body of an authorization-code exchange.
fn authorization_code_form(
    code: &str,
    verifier: &str,
    redirect_uri: &str,
    client: &ClientCredentials,
    resource: &str,
) -> String {
    let mut fields: Vec<(&str, &str)> = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("client_id", &client.client_id),
        ("code_verifier", verifier),
    ];
    if let Some(secret) = client.client_secret.as_deref() {
        fields.push(("client_secret", secret));
    }
    fields.push(("resource", resource));
    form_encode(&fields)
}

/// Form body of a refresh-token exchange.
fn refresh_form(refresh: &str, client: &ClientCredentials, resource: &str) -> String {
    let mut fields: Vec<(&str, &str)> = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh),
        ("client_id", &client.client_id),
    ];
    if let Some(secret) = client.client_secret.as_deref() {
        fields.push(("client_secret", secret));
    }
    fields.push(("resource", resource));
    form_encode(&fields)
}

/// `application/x-www-form-urlencoded` encoding of name/value pairs.
fn form_encode(fields: &[(&str, &str)]) -> String {
    fields
        .iter()
        .map(|(name, value)| format!("{name}={}", percent_encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Parse the token endpoint response.
fn parse_token_response(value: &Value) -> Result<TokenResponse, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "令牌端点的响应不是 JSON 对象".to_string())?;
    let access_token = object
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| "令牌端点的响应缺少 access_token".to_string())?
        .to_string();
    let expires_in = object
        .get("expires_in")
        .and_then(json_seconds)
        .filter(|seconds| *seconds > 0);
    Ok(TokenResponse {
        access_token,
        refresh_token: json_string(object, "refresh_token"),
        expires_in,
        scope: json_string(object, "scope"),
    })
}

/// An integer JSON field such as `expires_in`.
fn json_seconds(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| {
        value
            .as_u64()
            .and_then(|seconds| i64::try_from(seconds).ok())
    })
}

/// Validate an endpoint advertised by the authorization server.
fn verify_endpoint(name: &str, url: &str) -> Result<(), String> {
    ensure_safe_url(url)
        .map(|_| ())
        .map_err(|message| format!("授权服务器元数据里的 {name} 无效：{message}"))
}

/// Parse and validate RFC 8414 authorization-server metadata.
fn parse_auth_server_metadata(value: &Value, source: &str) -> Result<AuthServerMetadata, String> {
    let object = value
        .as_object()
        .ok_or_else(|| format!("授权服务器元数据 {} 不是 JSON 对象", redact_url(source)))?;
    let authorization_endpoint =
        required_string(object, "authorization_endpoint", source)?.to_string();
    let token_endpoint = required_string(object, "token_endpoint", source)?.to_string();
    verify_endpoint("authorization_endpoint", &authorization_endpoint)?;
    verify_endpoint("token_endpoint", &token_endpoint)?;
    let registration_endpoint = object
        .get("registration_endpoint")
        .and_then(Value::as_str)
        .filter(|url| !url.trim().is_empty())
        .map(str::to_string);
    if let Some(endpoint) = &registration_endpoint {
        verify_endpoint("registration_endpoint", endpoint)?;
    }
    let code_challenge_methods =
        string_array(object.get("code_challenge_methods_supported")).unwrap_or_default();
    if !code_challenge_methods.is_empty()
        && !code_challenge_methods.iter().any(|method| method == "S256")
    {
        return Err(format!(
            "授权服务器 {} 不支持 PKCE S256（code_challenge_methods_supported：{}）",
            redact_url(source),
            code_challenge_methods.join(", ")
        ));
    }
    if code_challenge_methods.is_empty() {
        // RFC 8414 does not require the field; RFC 7636 default is plain, but
        // every MCP authorization server in practice supports S256, so keep it.
        eprintln!(
            "警告：授权服务器 {} 未声明 code_challenge_methods_supported，仍按规范使用 PKCE S256",
            redact_url(source)
        );
    }
    Ok(AuthServerMetadata {
        issuer: object
            .get("issuer")
            .and_then(Value::as_str)
            .map(str::to_string),
        authorization_endpoint,
        token_endpoint,
        registration_endpoint,
        scopes_supported: string_array(object.get("scopes_supported")).unwrap_or_default(),
        code_challenge_methods_supported: code_challenge_methods,
    })
}

/// A required string member of a metadata document.
fn required_string<'a>(
    object: &'a Map<String, Value>,
    key: &str,
    source: &str,
) -> Result<&'a str, String> {
    object
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| format!("授权服务器元数据 {} 缺少 {key}", redact_url(source)))
}

/// The string members of a JSON array, ignoring other element types.
fn string_array(value: Option<&Value>) -> Option<Vec<String>> {
    value.and_then(Value::as_array).map(|items| {
        items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    })
}

/// Candidate metadata URLs for a resource server (RFC 9728).
fn protected_resource_candidates(server_url: &str) -> Result<Vec<String>, String> {
    let url =
        reqwest::Url::parse(server_url).map_err(|error| format!("MCP 服务器地址无效：{error}"))?;
    let origin = url.origin().ascii_serialization();
    let path = url.path().trim_matches('/');
    let mut candidates = vec![format!("{origin}/.well-known/oauth-protected-resource")];
    if !path.is_empty() {
        candidates.push(format!(
            "{origin}/.well-known/oauth-protected-resource/{path}"
        ));
    }
    Ok(candidates)
}

/// Candidate metadata URLs for an authorization server (RFC 8414).
fn well_known_candidates(base: &str, suffix: &str) -> Result<Vec<String>, String> {
    let url = reqwest::Url::parse(base).map_err(|error| format!("授权服务器地址无效：{error}"))?;
    let origin = url.origin().ascii_serialization();
    let path = url.path().trim_matches('/');
    let mut candidates = Vec::new();
    if path.is_empty() {
        candidates.push(format!("{origin}{suffix}"));
    } else {
        // RFC 8414 inserts the well-known component between host and path.
        candidates.push(format!("{origin}{suffix}/{path}"));
        // Also accept the literal concatenation some servers deploy.
        candidates.push(format!("{}{suffix}", base.trim_end_matches('/')));
    }
    Ok(candidates)
}

/// Whether a metadata request failed because the resource does not exist.
fn is_missing_status(status: Option<u16>) -> bool {
    matches!(status, Some(404 | 410))
}

// ---------------------------------------------------------------------------
// Token store
// ---------------------------------------------------------------------------

/// One server URL to one token. Invalid entries are skipped, never fatal.
type TokenStore = BTreeMap<String, StoredToken>;

/// Serialises read-modify-write cycles on the shared token file.
///
/// Every OAuth session of the process writes the same file, so two servers
/// refreshing at the same time must not overwrite each other's entry. The
/// guard is only held for the synchronous load/modify/save, never across an
/// await point.
fn token_store_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Read the shared token store; a missing or corrupt file is simply empty.
fn load_store(path: &Path) -> TokenStore {
    let Ok(text) = fs::read_to_string(path) else {
        return TokenStore::new();
    };
    let Ok(Value::Object(object)) = serde_json::from_str::<Value>(&text) else {
        return TokenStore::new();
    };
    object
        .iter()
        .filter_map(|(url, value)| StoredToken::from_json(value).map(|token| (url.clone(), token)))
        .collect()
}

/// Write the shared token store atomically with owner-only permissions.
fn save_store(path: &Path, tokens: &TokenStore) -> Result<(), String> {
    let mut object = Map::new();
    for (url, token) in tokens {
        object.insert(url.clone(), token.to_json());
    }
    let text = serde_json::to_string_pretty(&Value::Object(object))
        .map_err(|error| format!("序列化 OAuth 令牌失败：{error}"))?;
    if let Some(directory) = path.parent() {
        if !directory.as_os_str().is_empty() {
            fs::create_dir_all(directory).map_err(|error| {
                format!("创建 OAuth 令牌目录 {} 失败：{error}", directory.display())
            })?;
            restrict_permissions(directory, 0o700);
        }
    }
    let temporary = temporary_sibling(path);
    write_private_file(&temporary, &text).map_err(|error| {
        format!(
            "写入 OAuth 令牌临时文件 {} 失败：{error}",
            temporary.display()
        )
    })?;
    fs::rename(&temporary, path).map_err(|error| {
        let _ = fs::remove_file(&temporary);
        format!("替换 OAuth 令牌文件 {} 失败：{error}", path.display())
    })
}

/// Write a new file that only the current user can read and write.
fn write_private_file(path: &Path, contents: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(contents.as_bytes())?;
        file.flush()?;
        // The mode above is ignored for an existing file; force it anyway.
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::write(path, contents)
    }
}

/// Best effort owner-only permissions on a directory.
fn restrict_permissions(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
}

/// A unique temporary path next to the store file, same filesystem for rename.
fn temporary_sibling(path: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "mcp-oauth.json".to_string());
    path.with_file_name(format!(".{name}.tmp.{}.{counter}", std::process::id()))
}

/// A non-empty string member of a JSON object.
fn json_string(object: &Map<String, Value>, key: &str) -> Option<String> {
    object
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

// ---------------------------------------------------------------------------
// Crypto and encoding helpers (no external crates)
// ---------------------------------------------------------------------------

/// Minimal SHA-256 (FIPS 180-4); PKCE only needs this one digest.
struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffered: usize,
    length: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09_e667,
                0xbb67_ae85,
                0x3c6e_f372,
                0xa54f_f53a,
                0x510e_527f,
                0x9b05_688c,
                0x1f83_d9ab,
                0x5be0_cd19,
            ],
            buffer: [0u8; 64],
            buffered: 0,
            length: 0,
        }
    }

    fn update(&mut self, mut bytes: &[u8]) {
        self.length = self.length.wrapping_add(bytes.len() as u64);
        if self.buffered > 0 {
            let needed = 64 - self.buffered;
            let take = needed.min(bytes.len());
            self.buffer[self.buffered..self.buffered + take].copy_from_slice(&bytes[..take]);
            self.buffered += take;
            bytes = &bytes[take..];
            if self.buffered == 64 {
                let block = self.buffer;
                Self::compress(&mut self.state, &block);
                self.buffered = 0;
            }
        }
        while bytes.len() >= 64 {
            let (block, rest) = bytes.split_at(64);
            let mut chunk = [0u8; 64];
            chunk.copy_from_slice(block);
            Self::compress(&mut self.state, &chunk);
            bytes = rest;
        }
        if !bytes.is_empty() {
            self.buffer[..bytes.len()].copy_from_slice(bytes);
            self.buffered = bytes.len();
        }
    }

    fn finish(mut self) -> [u8; 32] {
        let bit_length = self.length.wrapping_mul(8);
        let mut padding = [0u8; 72];
        padding[0] = 0x80;
        let position = (self.buffered + 1) % 64;
        let zeros = (120 - position) % 64;
        let padding_len = 1 + zeros + 8;
        padding[zeros + 1..padding_len].copy_from_slice(&bit_length.to_be_bytes());
        self.update(&padding[..padding_len]);
        let mut digest = [0u8; 32];
        let (chunks, _) = digest.as_chunks_mut::<4>();
        for (chunk, word) in chunks.iter_mut().zip(self.state) {
            chunk.copy_from_slice(&word.to_be_bytes());
        }
        digest
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        const K: [u32; 64] = [
            0x428a_2f98,
            0x7137_4491,
            0xb5c0_fbcf,
            0xe9b5_dba5,
            0x3956_c25b,
            0x59f1_11f1,
            0x923f_82a4,
            0xab1c_5ed5,
            0xd807_aa98,
            0x1283_5b01,
            0x2431_85be,
            0x550c_7dc3,
            0x72be_5d74,
            0x80de_b1fe,
            0x9bdc_06a7,
            0xc19b_f174,
            0xe49b_69c1,
            0xefbe_4786,
            0x0fc1_9dc6,
            0x240c_a1cc,
            0x2de9_2c6f,
            0x4a74_84aa,
            0x5cb0_a9dc,
            0x76f9_88da,
            0x983e_5152,
            0xa831_c66d,
            0xb003_27c8,
            0xbf59_7fc7,
            0xc6e0_0bf3,
            0xd5a7_9147,
            0x06ca_6351,
            0x1429_2967,
            0x27b7_0a85,
            0x2e1b_2138,
            0x4d2c_6dfc,
            0x5338_0d13,
            0x650a_7354,
            0x766a_0abb,
            0x81c2_c92e,
            0x9272_2c85,
            0xa2bf_e8a1,
            0xa81a_664b,
            0xc24b_8b70,
            0xc76c_51a3,
            0xd192_e819,
            0xd699_0624,
            0xf40e_3585,
            0x106a_a070,
            0x19a4_c116,
            0x1e37_6c08,
            0x2748_774c,
            0x34b0_bcb5,
            0x391c_0cb3,
            0x4ed8_aa4a,
            0x5b9c_ca4f,
            0x682e_6ff3,
            0x748f_82ee,
            0x78a5_636f,
            0x84c8_7814,
            0x8cc7_0208,
            0x90be_fffa,
            0xa450_6ceb,
            0xbef9_a3f7,
            0xc671_78f2,
        ];
        let mut words = [0u32; 64];
        let (chunks, _) = block.as_chunks::<4>();
        for (index, chunk) in chunks.iter().enumerate() {
            words[index] = u32::from_be_bytes(*chunk);
        }
        for index in 16..64 {
            let s0 = words[index - 15].rotate_right(7)
                ^ words[index - 15].rotate_right(18)
                ^ (words[index - 15] >> 3);
            let s1 = words[index - 2].rotate_right(17)
                ^ words[index - 2].rotate_right(19)
                ^ (words[index - 2] >> 10);
            words[index] = words[index - 16]
                .wrapping_add(s0)
                .wrapping_add(words[index - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for (index, constant) in K.iter().enumerate() {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choose = (e & f) ^ (!e & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(choose)
                .wrapping_add(*constant)
                .wrapping_add(words[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(majority);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(value);
        }
    }
}

/// SHA-256 of a byte slice.
fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finish()
}

const BASE64URL_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Unpadded base64url encoding (RFC 4648 §5).
fn base64url_encode(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        encoded.push(BASE64URL_ALPHABET[(first >> 2) as usize] as char);
        encoded.push(BASE64URL_ALPHABET[(((first & 0x03) << 4) | (second >> 4)) as usize] as char);
        if chunk.len() > 1 {
            encoded
                .push(BASE64URL_ALPHABET[(((second & 0x0f) << 2) | (third >> 6)) as usize] as char);
        }
        if chunk.len() > 2 {
            encoded.push(BASE64URL_ALPHABET[(third & 0x3f) as usize] as char);
        }
    }
    encoded
}

/// Decode unpadded (or padded) base64url; used by the tests and diagnostics.
#[allow(dead_code)] // Encoding is what the flow needs; decoding keeps the codec testable.
fn base64url_decode(text: &str) -> Result<Vec<u8>, String> {
    let mut decoded = Vec::with_capacity(text.len() * 3 / 4);
    let mut accumulator: u32 = 0;
    let mut bits: u32 = 0;
    for character in text.chars() {
        if character == '=' {
            continue;
        }
        let value = match character {
            'A'..='Z' => character as u32 - 'A' as u32,
            'a'..='z' => character as u32 - 'a' as u32 + 26,
            '0'..='9' => character as u32 - '0' as u32 + 52,
            '-' => 62,
            '_' => 63,
            other => return Err(format!("base64url 字符串包含非法字符 {other:?}")),
        };
        accumulator = (accumulator << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            decoded.push(((accumulator >> bits) & 0xff) as u8);
        }
    }
    Ok(decoded)
}

/// Percent-encode one form/query value, keeping the RFC 3986 unreserved set.
fn percent_encode(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char);
            }
            _ => {
                encoded.push('%');
                encoded.push(HEX[(byte >> 4) as usize] as char);
                encoded.push(HEX[(byte & 0x0f) as usize] as char);
            }
        }
    }
    encoded
}

/// Percent-decode one form/query value (`+` means space).
fn percent_decode(text: &str) -> Result<String, String> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let high = bytes
                    .get(index + 1)
                    .and_then(|byte| hex_value(*byte))
                    .ok_or_else(|| "百分号编码无效".to_string())?;
                let low = bytes
                    .get(index + 2)
                    .and_then(|byte| hex_value(*byte))
                    .ok_or_else(|| "百分号编码无效".to_string())?;
                decoded.push(high * 16 + low);
                index += 3;
            }
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(decoded).map_err(|error| format!("百分号编码不是有效的 UTF-8：{error}"))
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Cryptographically random bytes from the OS entropy device.
fn random_bytes(length: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; length];
    if fill_from_os_entropy(&mut bytes) {
        return bytes;
    }
    fill_from_entropy_mix(&mut bytes);
    bytes
}

/// Fill from `/dev/urandom`; false when the device is unavailable.
fn fill_from_os_entropy(bytes: &mut [u8]) -> bool {
    let Ok(mut file) = fs::File::open("/dev/urandom") else {
        return false;
    };
    file.read_exact(bytes).is_ok()
}

/// Best-effort fallback for platforms without `/dev/urandom`.
///
/// Mixes the process id, the clock, a counter and the randomly seeded
/// `RandomState` through SHA-256. The PKCE verifier and the `state` parameter
/// are short lived, so this is only a safety net, not the primary source.
fn fill_from_entropy_mix(bytes: &mut [u8]) {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut offset = 0;
    while offset < bytes.len() {
        let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut hasher = Sha256::new();
        hasher.update(&std::process::id().to_le_bytes());
        if let Ok(elapsed) = SystemTime::now().duration_since(UNIX_EPOCH) {
            hasher.update(&elapsed.as_nanos().to_le_bytes());
        }
        hasher.update(&counter.to_le_bytes());
        let seed = std::collections::hash_map::RandomState::new();
        let mut sip = seed.build_hasher();
        sip.write_u64(counter);
        sip.write_u64(std::process::id().into());
        hasher.update(&sip.finish().to_le_bytes());
        let digest = hasher.finish();
        let take = (bytes.len() - offset).min(digest.len());
        bytes[offset..offset + take].copy_from_slice(&digest[..take]);
        offset += take;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;
    use std::sync::Mutex as SyncMutex;

    // ------------------------------------------------------------------
    // Encoding and hashing
    // ------------------------------------------------------------------

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn sha256_matches_known_vectors() {
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        let million_a = vec![b'a'; 1_000_000];
        assert_eq!(
            hex(&sha256(&million_a)),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn base64url_matches_known_vectors() {
        assert_eq!(base64url_encode(b"hello"), "aGVsbG8");
        assert_eq!(base64url_encode(b"<<???>>"), "PDw_Pz8-Pg");
        assert_eq!(base64url_encode(b""), "");
        assert_eq!(base64url_decode("aGVsbG8").expect("decode"), b"hello");
        assert_eq!(base64url_decode("PDw_Pz8-Pg").expect("decode"), b"<<???>>");
        assert!(base64url_decode("a+b/").is_err());
        for length in 0..80usize {
            let bytes: Vec<u8> = (0..length).map(|index| (index * 37 % 256) as u8).collect();
            let encoded = base64url_encode(&bytes);
            assert_eq!(base64url_decode(&encoded).expect("round trip"), bytes);
        }
    }

    #[test]
    fn generates_the_rfc7636_pkce_challenge() {
        // RFC 7636 appendix B test vector.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            base64url_encode(&sha256(verifier.as_bytes())),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        // A generated verifier is 43 base64url characters (32 random bytes).
        let generated = base64url_encode(&random_bytes(32));
        assert_eq!(generated.len(), 43);
        assert!(!base64url_decode(&generated).expect("decode").is_empty());
    }

    #[test]
    fn percent_encodes_and_decodes_form_values() {
        assert_eq!(percent_encode("read write"), "read%20write");
        assert_eq!(percent_encode("a&b=c"), "a%26b%3Dc");
        assert_eq!(percent_encode("~-._"), "~-._");
        assert_eq!(
            percent_decode("read%20write").expect("decode"),
            "read write"
        );
        assert_eq!(percent_decode("a+b").expect("decode"), "a b");
        assert_eq!(percent_decode("100%25").expect("decode"), "100%");
        assert!(percent_decode("%zz").is_err());
        assert!(percent_decode("%4").is_err());
    }

    #[test]
    fn redacts_tokens_from_error_text() {
        let secrets = vec!["super-secret-refresh".to_string()];
        let text =
            "token super-secret-refresh leaked from https://as.example.com/token?access_token=abc123";
        let redacted = redact_text(text, &secrets);
        assert!(!redacted.contains("super-secret-refresh"), "{redacted}");
        assert!(!redacted.contains("abc123"), "{redacted}");
        assert!(
            redacted.contains("https://as.example.com/token"),
            "{redacted}"
        );
        let json = r#"{"access_token":"fake-token","error":"boom"}"#;
        let redacted = redact_text(json, &[]);
        assert!(!redacted.contains("fake-token"), "{redacted}");
        let form = "grant_type=refresh_token&refresh_token=fake-refresh&client_id=client";
        let redacted = redact_text(form, &[]);
        assert!(!redacted.contains("fake-refresh"), "{redacted}");
        assert!(redacted.contains("client_id=client"), "{redacted}");
    }

    // ------------------------------------------------------------------
    // Configuration
    // ------------------------------------------------------------------

    #[test]
    fn parses_a_full_oauth_object() {
        let value = json!({
            "client_id": "client-1",
            "client_secret": "secret-1",
            "scopes": ["read", "write"],
            "callback_port": 8765,
            "auth_server_metadata_url": "https://as.example.com/.well-known/oauth-authorization-server",
            "unknown_field": {"ignored": true}
        });
        let config = OAuthConfig::from_json(Some(&value)).expect("config");
        assert_eq!(config.client_id.as_deref(), Some("client-1"));
        assert_eq!(config.client_secret.as_deref(), Some("secret-1"));
        assert_eq!(config.scopes, vec!["read".to_string(), "write".to_string()]);
        assert_eq!(config.callback_port, Some(8765));
        assert_eq!(
            config.auth_server_metadata_url.as_deref(),
            Some("https://as.example.com/.well-known/oauth-authorization-server")
        );
        assert!(config.is_configured());
    }

    #[test]
    fn accepts_missing_and_null_oauth_objects() {
        assert!(!OAuthConfig::from_json(None)
            .expect("absent oauth")
            .is_configured());
        assert!(!OAuthConfig::from_json(Some(&Value::Null))
            .expect("null oauth")
            .is_configured());
        let empty = OAuthConfig::from_json(Some(&json!({}))).expect("empty oauth");
        assert!(!empty.is_configured());
        assert!(empty.scopes.is_empty());
        assert_eq!(empty.callback_port, None);
    }

    #[test]
    fn rejects_wrong_oauth_field_types() {
        let error =
            OAuthConfig::from_json(Some(&json!({"client_id": 5}))).expect_err("number client id");
        assert!(error.contains("oauth.client_id"), "{error}");
        let error = OAuthConfig::from_json(Some(&json!({"client_secret": true})))
            .expect_err("boolean secret");
        assert!(error.contains("oauth.client_secret"), "{error}");
        let error = OAuthConfig::from_json(Some(&json!({"scopes": "read write"})))
            .expect_err("string scopes");
        assert!(error.contains("oauth.scopes"), "{error}");
        let error =
            OAuthConfig::from_json(Some(&json!({"scopes": [1]}))).expect_err("numeric scopes");
        assert!(error.contains("oauth.scopes"), "{error}");
        let error = OAuthConfig::from_json(Some(&json!({"callback_port": 70000})))
            .expect_err("invalid port");
        assert!(error.contains("oauth.callback_port"), "{error}");
        let error =
            OAuthConfig::from_json(Some(&json!({"callback_port": "80"}))).expect_err("string port");
        assert!(error.contains("oauth.callback_port"), "{error}");
        let error =
            OAuthConfig::from_json(Some(&json!(["not", "an", "object"]))).expect_err("array");
        assert!(error.contains("oauth"), "{error}");
    }

    #[test]
    fn canonicalizes_server_urls() {
        assert_eq!(
            canonical_server_url("https://example.com/").expect("root"),
            "https://example.com"
        );
        assert_eq!(
            canonical_server_url("https://example.com/mcp?token=abc#fragment")
                .expect("query and fragment"),
            "https://example.com/mcp"
        );
        assert!(canonical_server_url("ftp://example.com").is_err());
        assert!(canonical_server_url("not a url").is_err());
    }

    #[test]
    fn only_loopback_may_use_plain_http() {
        assert!(ensure_safe_url("https://example.com/token").is_ok());
        assert!(ensure_safe_url("http://127.0.0.1:9000/token").is_ok());
        assert!(ensure_safe_url("http://localhost:9000/token").is_ok());
        assert!(ensure_safe_url("http://example.com/token").is_err());
        assert!(ensure_safe_url("ftp://example.com/token").is_err());
    }

    #[test]
    fn authorization_url_carries_the_pkce_parameters() {
        let metadata = AuthServerMetadata {
            issuer: None,
            authorization_endpoint: "https://as.example.com/authorize".to_string(),
            token_endpoint: "https://as.example.com/token".to_string(),
            registration_endpoint: None,
            scopes_supported: Vec::new(),
            code_challenge_methods_supported: vec!["S256".to_string()],
        };
        let url = authorization_url(
            &metadata,
            "client-1",
            "http://127.0.0.1:1234/callback",
            "challenge-1",
            "state-1",
            &["read".to_string(), "write".to_string()],
            "https://mcp.example.com/mcp",
        )
        .expect("authorization url");
        let parsed = reqwest::Url::parse(&url).expect("parse URL");
        let params: BTreeMap<String, String> = parsed
            .query_pairs()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        assert_eq!(params["response_type"], "code");
        assert_eq!(params["client_id"], "client-1");
        assert_eq!(params["redirect_uri"], "http://127.0.0.1:1234/callback");
        assert_eq!(params["code_challenge"], "challenge-1");
        assert_eq!(params["code_challenge_method"], "S256");
        assert_eq!(params["state"], "state-1");
        assert_eq!(params["scope"], "read write");
        assert_eq!(params["resource"], "https://mcp.example.com/mcp");
    }

    // ------------------------------------------------------------------
    // Token store
    // ------------------------------------------------------------------

    struct TempStore {
        directory: PathBuf,
    }

    impl TempStore {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .expect("clock before epoch");
            let directory = std::env::temp_dir().join(format!(
                "duckweed-oauth-test-{}-{nanos}-{unique}",
                std::process::id()
            ));
            fs::create_dir_all(&directory).expect("create temp store directory");
            Self { directory }
        }

        fn path(&self) -> PathBuf {
            self.directory.join("mcp-oauth.json")
        }
    }

    impl Drop for TempStore {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.directory);
        }
    }

    fn sample_token(access_token: &str) -> StoredToken {
        StoredToken {
            access_token: access_token.to_string(),
            refresh_token: Some("refresh-1".to_string()),
            expires_at: Some(1_700_000_000),
            token_endpoint: Some("https://as.example.com/token".to_string()),
            client_id: Some("client-1".to_string()),
            client_secret: Some("secret-1".to_string()),
            scope: Some("read".to_string()),
        }
    }

    #[test]
    fn token_store_round_trips_and_stays_private() {
        let store = TempStore::new();
        let path = store.path();
        let mut tokens = TokenStore::new();
        tokens.insert(
            "https://example.com/mcp".to_string(),
            sample_token("access-1"),
        );
        save_store(&path, &tokens).expect("save store");
        let loaded = load_store(&path);
        assert_eq!(loaded.len(), 1);
        let token = loaded.get("https://example.com/mcp").expect("stored entry");
        assert_eq!(token.access_token, "access-1");
        assert_eq!(token.refresh_token.as_deref(), Some("refresh-1"));
        assert_eq!(token.expires_at, Some(1_700_000_000));
        assert_eq!(
            token.token_endpoint.as_deref(),
            Some("https://as.example.com/token")
        );
        assert_eq!(token.client_id.as_deref(), Some("client-1"));
        assert_eq!(token.client_secret.as_deref(), Some("secret-1"));
        assert_eq!(token.scope.as_deref(), Some("read"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path)
                .expect("store metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
            let directory = path.parent().expect("store parent");
            let mode = fs::metadata(directory)
                .expect("directory metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700);
        }
        // The atomic write must not leave the temporary sibling behind.
        let entries: Vec<String> = fs::read_dir(path.parent().expect("store parent"))
            .expect("read store directory")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["mcp-oauth.json".to_string()]);
    }

    #[test]
    fn corrupt_token_store_reads_as_empty() {
        let store = TempStore::new();
        fs::write(store.path(), "this is not json").expect("write corrupt store");
        assert!(load_store(&store.path()).is_empty());
        let session = OAuthSession::new(
            "https://example.com/mcp",
            OAuthConfig::default(),
            store.path(),
        )
        .expect("session");
        assert!(!session.has_stored_token());
    }

    #[test]
    fn token_entries_without_an_access_token_are_skipped() {
        let store = TempStore::new();
        fs::write(
            store.path(),
            r#"{"https://example.com/mcp": {"refresh_token": "only-refresh"}}"#,
        )
        .expect("write store");
        assert!(load_store(&store.path()).is_empty());
    }

    fn put_token(path: &Path, server_url: &str, token: StoredToken) {
        let mut tokens = TokenStore::new();
        tokens.insert(server_url.to_string(), token);
        save_store(path, &tokens).expect("seed token store");
    }

    // ------------------------------------------------------------------
    // Mock HTTP server
    // ------------------------------------------------------------------

    #[derive(Clone, Debug)]
    struct MockRequest {
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        body: String,
    }

    struct MockResponse {
        status: u16,
        body: String,
    }

    impl MockResponse {
        fn json(status: u16, body: impl Into<String>) -> Self {
            Self {
                status,
                body: body.into(),
            }
        }
    }

    struct MockServer {
        port: u16,
        requests: Arc<SyncMutex<Vec<MockRequest>>>,
        stop: Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl MockServer {
        fn start(handler: impl Fn(u16, &MockRequest) -> MockResponse + Send + 'static) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock OAuth server");
            listener
                .set_nonblocking(true)
                .expect("nonblocking mock listener");
            let port = listener.local_addr().expect("mock server address").port();
            let requests = Arc::new(SyncMutex::new(Vec::new()));
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let thread_requests = Arc::clone(&requests);
            let thread_stop = Arc::clone(&stop);
            let handle = std::thread::spawn(move || {
                while !thread_stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            let Ok(request) = read_mock_request(&mut stream) else {
                                continue;
                            };
                            thread_requests
                                .lock()
                                .expect("mock request log")
                                .push(request.clone());
                            let response = handler(port, &request);
                            write_mock_response(&mut stream, response);
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                port,
                requests,
                stop,
                handle: Some(handle),
            }
        }

        fn base(&self) -> String {
            format!("http://127.0.0.1:{}", self.port)
        }

        fn url(&self, path: &str) -> String {
            format!("{}{path}", self.base())
        }

        fn requests(&self) -> Vec<MockRequest> {
            self.requests.lock().expect("mock request log").clone()
        }

        fn request(&self, method: &str, path: &str) -> Option<MockRequest> {
            self.requests()
                .into_iter()
                .find(|request| request.method == method && request.path == path)
        }

        fn request_count(&self) -> usize {
            self.requests.lock().expect("mock request log").len()
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    fn read_mock_request(stream: &mut TcpStream) -> Result<MockRequest, String> {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 1024];
        let header_end = loop {
            if let Some(position) = find_bytes(&buffer, b"\r\n\r\n") {
                break position + 4;
            }
            let read = stream
                .read(&mut chunk)
                .map_err(|error| format!("mock 读取请求失败：{error}"))?;
            if read == 0 {
                return Err("mock 连接提前关闭".to_string());
            }
            buffer.extend_from_slice(&chunk[..read]);
            if buffer.len() > 64 * 1024 {
                return Err("mock 请求过大".to_string());
            }
        };
        let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
        let mut lines = head.lines();
        let request_line = lines
            .next()
            .ok_or_else(|| "mock 请求缺少请求行".to_string())?;
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let path = parts.next().unwrap_or("").to_string();
        let mut headers = Vec::new();
        let mut content_length = 0usize;
        for line in lines {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            let name = name.trim().to_string();
            let value = value.trim().to_string();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse::<usize>().unwrap_or(0);
            }
            headers.push((name, value));
        }
        let mut body = buffer[header_end..].to_vec();
        while body.len() < content_length {
            let read = stream
                .read(&mut chunk)
                .map_err(|error| format!("mock 读取请求体失败：{error}"))?;
            if read == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..read]);
        }
        body.truncate(content_length);
        Ok(MockRequest {
            method,
            path,
            headers,
            body: String::from_utf8_lossy(&body).into_owned(),
        })
    }

    fn write_mock_response(stream: &mut TcpStream, response: MockResponse) {
        let reason = match response.status {
            200 => "OK",
            201 => "Created",
            400 => "Bad Request",
            401 => "Unauthorized",
            404 => "Not Found",
            500 => "Internal Server Error",
            _ => "Unknown",
        };
        let head = format!(
            "HTTP/1.1 {} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            response.status,
            response.body.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(response.body.as_bytes());
        let _ = stream.flush();
    }

    fn metadata_json(base: &str) -> String {
        json!({
            "issuer": base,
            "authorization_endpoint": format!("{base}/authorize"),
            "token_endpoint": format!("{base}/token"),
            "registration_endpoint": format!("{base}/register"),
            "scopes_supported": ["read", "write"],
            "code_challenge_methods_supported": ["S256"],
        })
        .to_string()
    }

    fn protected_resource_json(base: &str) -> String {
        json!({
            "resource": format!("{base}/mcp"),
            "authorization_servers": [base],
        })
        .to_string()
    }

    // ------------------------------------------------------------------
    // Discovery, registration and token exchange against a mock server
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn discovers_registers_exchanges_and_authorizes() {
        let server = MockServer::start(|port, request| {
            let base = format!("http://127.0.0.1:{port}");
            match (request.method.as_str(), request.path.as_str()) {
                ("GET", "/.well-known/oauth-protected-resource") => {
                    MockResponse::json(200, protected_resource_json(&base))
                }
                ("GET", "/.well-known/oauth-authorization-server") => {
                    MockResponse::json(200, metadata_json(&base))
                }
                ("POST", "/register") => MockResponse::json(
                    201,
                    json!({"client_id": "dynamic-client", "client_secret": "dynamic-secret"})
                        .to_string(),
                ),
                ("POST", "/token") => MockResponse::json(
                    200,
                    json!({
                        "access_token": "access-token-1",
                        "token_type": "Bearer",
                        "refresh_token": "refresh-token-1",
                        "expires_in": 3600,
                        "scope": "read write",
                    })
                    .to_string(),
                ),
                _ => MockResponse::json(404, "{}"),
            }
        });
        let store = TempStore::new();
        let server_url = format!("{}/mcp", server.base());
        let config = OAuthConfig::from_json(Some(&json!({"scopes": ["read", "write"]})))
            .expect("oauth config");
        let session = OAuthSession::new(&server_url, config, store.path()).expect("session");

        let metadata = session.discover().await.expect("discovery");
        assert_eq!(
            metadata.authorization_endpoint,
            format!("{}/authorize", server.base())
        );
        assert_eq!(metadata.token_endpoint, format!("{}/token", server.base()));
        assert_eq!(
            metadata.registration_endpoint.as_deref(),
            Some(format!("{}/register", server.base()).as_str())
        );
        assert_eq!(metadata.issuer.as_deref(), Some(server.base().as_str()));
        assert_eq!(metadata.scopes_supported.join(","), "read,write");

        let redirect_uri = "http://127.0.0.1:49152/callback";
        let token = session
            .exchange_code("auth-code", "verifier-value", redirect_uri)
            .await
            .expect("token exchange");
        assert_eq!(token.access_token, "access-token-1");
        assert_eq!(token.refresh_token.as_deref(), Some("refresh-token-1"));
        assert_eq!(token.client_id.as_deref(), Some("dynamic-client"));
        assert_eq!(token.client_secret.as_deref(), Some("dynamic-secret"));
        assert!(token.expires_at.is_some());

        let registration = server
            .request("POST", "/register")
            .expect("registration request");
        let content_type = registration
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            .map(|(_, value)| value.clone())
            .expect("registration content type");
        assert!(
            content_type.starts_with("application/json"),
            "{content_type}"
        );
        let body: Value = serde_json::from_str(&registration.body).expect("registration JSON");
        assert_eq!(body["client_name"], "duckweed");
        assert_eq!(body["redirect_uris"][0], redirect_uri);
        assert_eq!(
            body["grant_types"],
            json!(["authorization_code", "refresh_token"])
        );
        assert_eq!(body["response_types"], json!(["code"]));
        assert_eq!(body["token_endpoint_auth_method"], "none");

        let exchange = server.request("POST", "/token").expect("token request");
        let content_type = exchange
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            .map(|(_, value)| value.clone())
            .expect("token content type");
        assert_eq!(content_type, "application/x-www-form-urlencoded");
        assert!(exchange.body.contains("grant_type=authorization_code"));
        assert!(exchange.body.contains("code=auth-code"));
        assert!(exchange.body.contains("code_verifier=verifier-value"));
        assert!(exchange.body.contains("client_id=dynamic-client"));
        assert!(exchange.body.contains("client_secret=dynamic-secret"));
        assert!(exchange
            .body
            .contains(&format!("resource={}", percent_encode(&server_url))));

        let requests_before = server.request_count();
        assert!(session.has_stored_token());
        assert_eq!(
            session.authorization_header().await.expect("header"),
            "Bearer access-token-1"
        );
        // A valid stored token is returned without touching the network.
        assert_eq!(server.request_count(), requests_before);

        let stored = load_store(&store.path());
        let stored = stored.get(&server_url).expect("stored token");
        assert_eq!(stored.access_token, "access-token-1");
        assert_eq!(
            stored.token_endpoint.as_deref(),
            Some(format!("{}/token", server.base()).as_str())
        );
        assert_eq!(stored.client_id.as_deref(), Some("dynamic-client"));
        assert_eq!(stored.scope.as_deref(), Some("read write"));
    }

    #[tokio::test]
    async fn falls_back_to_the_path_metadata_and_openid_configuration() {
        let server = MockServer::start(|port, request| {
            let base = format!("http://127.0.0.1:{port}");
            match (request.method.as_str(), request.path.as_str()) {
                ("GET", "/.well-known/oauth-protected-resource/mcp") => {
                    MockResponse::json(200, protected_resource_json(&base))
                }
                ("GET", "/.well-known/openid-configuration") => {
                    MockResponse::json(200, metadata_json(&base))
                }
                _ => MockResponse::json(404, "{}"),
            }
        });
        let session = OAuthSession::new(
            &format!("{}/mcp", server.base()),
            OAuthConfig::default(),
            TempStore::new().path(),
        )
        .expect("session");
        let metadata = session.discover().await.expect("discovery fallbacks");
        assert_eq!(metadata.token_endpoint, format!("{}/token", server.base()));
        let paths: Vec<String> = server
            .requests()
            .into_iter()
            .map(|request| request.path)
            .collect();
        assert!(
            paths.contains(&"/.well-known/oauth-protected-resource/mcp".to_string()),
            "{paths:?}"
        );
        assert!(
            paths.contains(&"/.well-known/openid-configuration".to_string()),
            "{paths:?}"
        );
    }

    #[tokio::test]
    async fn requires_pkce_s256_when_the_server_lists_methods() {
        let server = MockServer::start(|port, request| {
            let base = format!("http://127.0.0.1:{port}");
            match (request.method.as_str(), request.path.as_str()) {
                ("GET", "/.well-known/oauth-protected-resource") => {
                    MockResponse::json(200, protected_resource_json(&base))
                }
                ("GET", "/.well-known/oauth-authorization-server") => MockResponse::json(
                    200,
                    json!({
                        "authorization_endpoint": format!("{base}/authorize"),
                        "token_endpoint": format!("{base}/token"),
                        "code_challenge_methods_supported": ["plain"],
                    })
                    .to_string(),
                ),
                _ => MockResponse::json(404, "{}"),
            }
        });
        let session = OAuthSession::new(
            &format!("{}/mcp", server.base()),
            OAuthConfig::default(),
            TempStore::new().path(),
        )
        .expect("session");
        let error = session.discover().await.expect_err("S256 is required");
        assert!(error.contains("S256"), "{error}");
    }

    #[tokio::test]
    async fn accepts_metadata_that_omits_the_pkce_methods() {
        let server = MockServer::start(|port, request| {
            let base = format!("http://127.0.0.1:{port}");
            match (request.method.as_str(), request.path.as_str()) {
                ("GET", "/.well-known/oauth-protected-resource") => {
                    MockResponse::json(200, protected_resource_json(&base))
                }
                ("GET", "/.well-known/oauth-authorization-server") => MockResponse::json(
                    200,
                    json!({
                        "authorization_endpoint": format!("{base}/authorize"),
                        "token_endpoint": format!("{base}/token"),
                    })
                    .to_string(),
                ),
                _ => MockResponse::json(404, "{}"),
            }
        });
        let session = OAuthSession::new(
            &format!("{}/mcp", server.base()),
            OAuthConfig::default(),
            TempStore::new().path(),
        )
        .expect("session");
        let metadata = session
            .discover()
            .await
            .expect("S256 stays the default when not advertised");
        assert_eq!(metadata.token_endpoint, format!("{}/token", server.base()));
        assert!(metadata.code_challenge_methods_supported.is_empty());
    }

    #[tokio::test]
    async fn reports_missing_protected_resource_metadata() {
        let server = MockServer::start(|_port, _request| MockResponse::json(404, "{}"));
        let session = OAuthSession::new(
            &format!("{}/mcp", server.base()),
            OAuthConfig::default(),
            TempStore::new().path(),
        )
        .expect("session");
        let error = session.discover().await.expect_err("discovery must fail");
        assert!(error.contains("RFC 9728"), "{error}");
        assert!(error.contains("404"), "{error}");
    }

    #[tokio::test]
    async fn explicit_metadata_url_skips_resource_discovery() {
        let server = MockServer::start(|port, request| {
            let base = format!("http://127.0.0.1:{port}");
            match (request.method.as_str(), request.path.as_str()) {
                ("GET", "/custom-as-metadata") => MockResponse::json(200, metadata_json(&base)),
                _ => MockResponse::json(404, "{}"),
            }
        });
        let config = OAuthConfig {
            auth_server_metadata_url: Some(server.url("/custom-as-metadata")),
            ..OAuthConfig::default()
        };
        let session = OAuthSession::new(
            &format!("{}/mcp", server.base()),
            config,
            TempStore::new().path(),
        )
        .expect("session");
        let metadata = session.discover().await.expect("explicit metadata");
        assert_eq!(metadata.token_endpoint, format!("{}/token", server.base()));
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{requests:?}");
        assert_eq!(requests[0].path, "/custom-as-metadata");
    }

    #[tokio::test]
    async fn rejects_an_insecure_explicit_metadata_url() {
        let config = OAuthConfig {
            auth_server_metadata_url: Some("http://example.com/metadata".to_string()),
            ..OAuthConfig::default()
        };
        let error =
            match OAuthSession::new("https://example.com/mcp", config, TempStore::new().path()) {
                Ok(_) => panic!("an insecure metadata URL must be rejected"),
                Err(error) => error,
            };
        assert!(error.contains("https"), "{error}");
    }

    fn refresh_server(response: impl Fn() -> MockResponse + Send + 'static) -> MockServer {
        MockServer::start(move |_port, request| {
            if request.method == "POST" && request.path == "/token" {
                response()
            } else {
                MockResponse::json(404, "{}")
            }
        })
    }

    fn token_endpoint_session(
        server: &MockServer,
        token: StoredToken,
    ) -> (OAuthSession, TempStore) {
        let store = TempStore::new();
        let server_url = format!("{}/mcp", server.base());
        put_token(&store.path(), &server_url, token);
        let session =
            OAuthSession::new(&server_url, OAuthConfig::default(), store.path()).expect("session");
        (session, store)
    }

    #[tokio::test]
    async fn refresh_after_unauthorized_rotates_the_stored_token() {
        let server = refresh_server(|| {
            MockResponse::json(
                200,
                json!({
                    "access_token": "fresh-token",
                    "refresh_token": "fresh-refresh",
                    "expires_in": 3600,
                })
                .to_string(),
            )
        });
        let mut token = sample_token("old-token");
        token.expires_at = Some(now_secs() + 3600);
        token.token_endpoint = Some(server.url("/token"));
        let (session, store) = token_endpoint_session(&server, token);

        assert_eq!(
            session.authorization_header().await.expect("stored header"),
            "Bearer old-token"
        );
        assert_eq!(
            session
                .refresh_after_unauthorized()
                .await
                .expect("refreshed header"),
            "Bearer fresh-token"
        );
        let body = &server
            .request("POST", "/token")
            .expect("refresh request")
            .body;
        assert!(body.contains("grant_type=refresh_token"), "{body}");
        assert!(body.contains("refresh_token=refresh-1"), "{body}");
        assert!(body.contains("client_id=client-1"), "{body}");
        assert!(body.contains("client_secret=secret-1"), "{body}");
        let stored = load_store(&store.path());
        assert_eq!(
            stored
                .get(&format!("{}/mcp", server.base()))
                .expect("rotated token")
                .access_token,
            "fresh-token"
        );
    }

    #[tokio::test]
    async fn expired_token_is_refreshed_before_the_next_request() {
        let server = refresh_server(|| {
            MockResponse::json(
                200,
                json!({
                    "access_token": "refreshed-token",
                    "refresh_token": "rotated-refresh",
                    "expires_in": 3600,
                })
                .to_string(),
            )
        });
        let mut token = sample_token("expired-token");
        token.expires_at = Some(now_secs() - 10);
        token.token_endpoint = Some(server.url("/token"));
        let (session, _store) = token_endpoint_session(&server, token);
        assert_eq!(
            session
                .authorization_header()
                .await
                .expect("refreshed header"),
            "Bearer refreshed-token"
        );
        let body = &server
            .request("POST", "/token")
            .expect("refresh request")
            .body;
        assert!(body.contains("refresh_token=refresh-1"), "{body}");
    }

    #[tokio::test]
    async fn rejected_refresh_deletes_the_stored_token() {
        let server = refresh_server(|| {
            MockResponse::json(400, json!({"error": "invalid_grant"}).to_string())
        });
        let mut token = sample_token("expired-token");
        token.expires_at = Some(now_secs() - 10);
        token.token_endpoint = Some(server.url("/token"));
        let (session, store) = token_endpoint_session(&server, token);
        assert!(session.has_stored_token());
        let refreshed = session.refresh_stored().await.expect("no fatal error");
        assert!(refreshed.is_none());
        assert!(!session.has_stored_token());
        assert!(load_store(&store.path()).is_empty());
    }

    #[tokio::test]
    async fn refresh_failures_never_echo_tokens() {
        let server = refresh_server(|| {
            MockResponse::json(
                500,
                json!({
                    "error": "server_error",
                    "echo": "refresh-1",
                    "client_secret": "secret-1",
                    "access_token": "fake-access-token",
                })
                .to_string(),
            )
        });
        let mut token = sample_token("stored-access-token");
        token.expires_at = Some(now_secs() - 10);
        token.token_endpoint = Some(server.url("/token"));
        let (session, _store) = token_endpoint_session(&server, token);
        let error = session
            .refresh_token("refresh-1")
            .await
            .expect_err("refresh must fail");
        assert!(error.contains("HTTP 500"), "{error}");
        assert!(!error.contains("refresh-1"), "{error}");
        assert!(!error.contains("secret-1"), "{error}");
        assert!(!error.contains("fake-access-token"), "{error}");
        assert!(error.contains("[REDACTED]"), "{error}");
    }

    #[tokio::test]
    async fn authorization_header_uses_the_store_without_network() {
        let store = TempStore::new();
        let server_url = "https://mcp.example.com/mcp";
        let mut token = sample_token("offline-token");
        token.expires_at = Some(now_secs() + 3600);
        put_token(&store.path(), server_url, token);
        let session =
            OAuthSession::new(server_url, OAuthConfig::default(), store.path()).expect("session");
        assert!(session.has_stored_token());
        assert_eq!(
            session.authorization_header().await.expect("header"),
            "Bearer offline-token"
        );
    }

    // ------------------------------------------------------------------
    // Loopback callback
    // ------------------------------------------------------------------

    fn callback_endpoint(request: &'static str) -> (TcpListener, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind callback listener");
        let port = listener.local_addr().expect("callback address").port();
        let handle = std::thread::spawn(move || {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect callback");
            stream
                .write_all(request.as_bytes())
                .expect("write callback request");
            let mut response = String::new();
            let _ = stream.read_to_string(&mut response);
            response
        });
        (listener, handle)
    }

    #[test]
    fn waits_for_the_authorization_code() {
        let (listener, client) = callback_endpoint(
            "GET /callback?code=auth-code&state=expected-state HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        );
        let code = wait_for_callback(
            listener,
            "expected-state".to_string(),
            Duration::from_secs(5),
        )
        .expect("callback code");
        assert_eq!(code, "auth-code");
        let response = client.join().expect("callback client thread");
        assert!(response.contains("200"), "{response}");
        assert!(
            response.contains("Content-Type: text/html; charset=utf-8"),
            "{response}"
        );
        assert!(response.contains("授权完成，可以关闭此页面"), "{response}");
    }

    #[test]
    fn rejects_a_mismatched_callback_state() {
        let (listener, client) = callback_endpoint(
            "GET /callback?code=auth-code&state=wrong-state HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        );
        let error = wait_for_callback(
            listener,
            "expected-state".to_string(),
            Duration::from_secs(5),
        )
        .expect_err("state mismatch");
        assert!(error.contains("state"), "{error}");
        let response = client.join().expect("callback client thread");
        assert!(response.contains("400"), "{response}");
    }

    #[test]
    fn reports_a_denied_authorization() {
        let (listener, client) = callback_endpoint(
            "GET /callback?error=access_denied&error_description=user+cancelled&state=expected-state HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        );
        let error = wait_for_callback(
            listener,
            "expected-state".to_string(),
            Duration::from_secs(5),
        )
        .expect_err("access denied");
        assert!(error.contains("access_denied"), "{error}");
        assert!(error.contains("拒绝"), "{error}");
        let response = client.join().expect("callback client thread");
        assert!(response.contains("400"), "{response}");
    }

    #[test]
    fn times_out_waiting_for_the_callback() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind callback listener");
        let error = wait_for_callback(
            listener,
            "expected-state".to_string(),
            Duration::from_millis(150),
        )
        .expect_err("timeout");
        assert!(error.contains("超时"), "{error}");
    }

    #[test]
    fn parses_callback_query_values() {
        let params = parse_callback_request(
            "GET /callback?code=a%2Fb&state=state-1&error=ignored HTTP/1.1\r\n\r\n",
        )
        .expect("callback params");
        assert_eq!(params.code.as_deref(), Some("a/b"));
        assert_eq!(params.state.as_deref(), Some("state-1"));
        assert!(parse_callback_request("POST /callback HTTP/1.1\r\n\r\n").is_err());
        assert!(parse_callback_request("GET /wrong?code=x HTTP/1.1\r\n\r\n").is_err());
    }

    // ------------------------------------------------------------------
    // API shape
    // ------------------------------------------------------------------

    #[test]
    fn session_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<OAuthSession>();
    }
}
