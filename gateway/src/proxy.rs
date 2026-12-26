use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use axum::Form;
use axum::body::Body;
use axum::extract::{FromRequest, Query, Request, State};
use axum::http::header::{
    ACCEPT, CONNECTION, CONTENT_TYPE, COOKIE, HOST, ORIGIN, SET_COOKIE, UPGRADE,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use http_body_util::BodyExt;
use hyper::body::Bytes;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use serde::Deserialize;
use tokio::net::TcpStream;
use tracing::{debug, error, warn};

use crate::auth::{
    AuthMode, BOOT_PASS_COOKIE_NAME, SESSION_COOKIE_NAME, clear_cookie, get_cookie, html_response,
    is_allowed_gateway_origin, issue_boot_pass_cookie, issue_session_cookie, now_unix_secs,
    percent_encode_query_value, redirect_response, render_login_page, sanitize_next_path,
    strip_gateway_cookies, verify_password, verify_session_cookie,
};

const MINT_MAX_WAIT: Duration = Duration::from_secs(5);
const MINT_RETRY_DELAY: Duration = Duration::from_millis(150);
const UI_TOKEN_HEADER: HeaderName = HeaderName::from_static("x-codeium-ui-token");
const CSRF_TOKEN_HEADER: HeaderName = HeaderName::from_static("x-codeium-csrf-token");

pub struct GatewayConfig {
    pub upstream_addr: SocketAddr,
    pub csrf_token: String,
    pub hub_auth_secret: Option<String>,
    pub auth_mode: AuthMode,
    pub password_hash: Option<String>,
    pub auth_header: HeaderName,
    pub session_secret: [u8; 32],
    pub session_ttl_secs: u64,
    pub secure_cookie: bool,
    pub extra_origins: Vec<String>,
}

pub struct GatewayState {
    pub upstream_addr: SocketAddr,
    pub csrf_token: String,
    pub hub_auth_secret: Option<String>,
    pub auth_mode: AuthMode,
    pub password_hash: Option<String>,
    pub auth_header: HeaderName,
    pub session_secret: [u8; 32],
    pub session_ttl_secs: u64,
    pub secure_cookie: bool,
    pub extra_origins: Vec<String>,
    pub http_client: Client<HttpConnector, Body>,
}

impl GatewayState {
    pub fn new(cfg: GatewayConfig) -> Self {
        let mut connector = HttpConnector::new();
        connector.set_nodelay(true);
        let http_client = Client::builder(TokioExecutor::new()).build(connector);
        Self {
            upstream_addr: cfg.upstream_addr,
            csrf_token: cfg.csrf_token,
            hub_auth_secret: cfg.hub_auth_secret,
            auth_mode: cfg.auth_mode,
            password_hash: cfg.password_hash,
            auth_header: cfg.auth_header,
            session_secret: cfg.session_secret,
            session_ttl_secs: cfg.session_ttl_secs,
            secure_cookie: cfg.secure_cookie,
            extra_origins: cfg.extra_origins,
            http_client,
        }
    }

    pub fn upstream_authority(&self) -> String {
        self.upstream_addr.to_string()
    }

    pub fn upstream_origin(&self) -> String {
        format!("http://{}", self.upstream_addr)
    }
}

#[derive(Deserialize)]
struct MintResponse {
    #[serde(rename = "bootstrapToken")]
    bootstrap_token: String,
}

#[derive(Deserialize)]
struct LoginQuery {
    next: Option<String>,
}

#[derive(Deserialize)]
struct LoginForm {
    password: String,
    next: Option<String>,
}

fn is_hop_by_hop_header(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailers"
            | "transfer-encoding"
            | "upgrade"
            | "proxy-connection"
    )
}

fn is_websocket_upgrade(headers: &HeaderMap) -> bool {
    let has_ws_upgrade = headers
        .get(UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let has_upgrade_conn = headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| {
            v.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
        });
    has_ws_upgrade && has_upgrade_conn
}

fn accepts_html(headers: &HeaderMap) -> bool {
    headers
        .get(ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("text/html"))
}

fn should_bootstrap_redirect(method: &Method, uri: &Uri, headers: &HeaderMap) -> bool {
    if method != Method::GET || !accepts_html(headers) || is_websocket_upgrade(headers) {
        return false;
    }
    let path = uri.path();
    if path == "/healthz" || path == "/metrics" || path.starts_with("/_agy/") {
        return false;
    }
    if path == "/" || path == "/index.html" {
        return true;
    }
    if path.starts_with("/assets/")
        || path.starts_with("/static/")
        || path.starts_with("/debug/")
        || path.starts_with("/exa.")
    {
        return false;
    }
    // SPA routes typically have no file extension on the final segment.
    let last_seg = path.rsplit('/').next().unwrap_or("");
    !last_seg.contains('.')
}

fn path_and_query(uri: &Uri) -> String {
    uri.path_and_query()
        .map_or_else(|| "/".to_string(), |pq| pq.as_str().to_string())
}

fn check_gateway_auth(state: &GatewayState, headers: &HeaderMap) -> bool {
    match state.auth_mode {
        AuthMode::None => true,
        AuthMode::Header => headers
            .get(&state.auth_header)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| !v.trim().is_empty()),
        AuthMode::Password => {
            let cookie_header = headers.get(COOKIE).and_then(|v| v.to_str().ok());
            verify_session_cookie(cookie_header, &state.session_secret, now_unix_secs())
        }
    }
}

fn rewrite_upstream_headers(
    state: &GatewayState,
    src: &HeaderMap,
    preserve_upgrade: bool,
) -> HeaderMap {
    let mut dst = HeaderMap::new();
    for (name, value) in src {
        if name == HOST || name == ORIGIN || name == COOKIE || name == UI_TOKEN_HEADER {
            continue;
        }
        if !preserve_upgrade && is_hop_by_hop_header(name) {
            continue;
        }
        dst.append(name.clone(), value.clone());
    }

    if let Ok(host_val) = HeaderValue::from_str(&state.upstream_authority()) {
        dst.insert(HOST, host_val);
    }
    if src.contains_key(ORIGIN)
        && let Ok(origin_val) = HeaderValue::from_str(&state.upstream_origin())
    {
        dst.insert(ORIGIN, origin_val);
    }
    if let Some(raw_cookie) = src.get(COOKIE).and_then(|v| v.to_str().ok())
        && let Some(filtered) = strip_gateway_cookies(raw_cookie)
        && let Ok(cookie_val) = HeaderValue::from_str(&filtered)
    {
        dst.insert(COOKIE, cookie_val);
    }
    if let Some(ref secret) = state.hub_auth_secret
        && let Ok(secret_val) = HeaderValue::from_str(secret)
    {
        dst.insert(UI_TOKEN_HEADER, secret_val);
    }
    dst
}

pub async fn mint_bootstrap_token(state: &GatewayState) -> Result<String> {
    let deadline = Instant::now() + MINT_MAX_WAIT;
    let mint_uri: Uri = format!("http://{}/auth/mint", state.upstream_addr)
        .parse()
        .context("invalid upstream /auth/mint URI")?;

    loop {
        let mut req_builder = hyper::Request::builder()
            .method(Method::POST)
            .uri(mint_uri.clone())
            .header(HOST, state.upstream_authority())
            .header(CONTENT_TYPE, "application/json");
        // Omit Origin header intentionally: POST /auth/mint accepts omitted Origin from local host.
        req_builder = req_builder.header(CSRF_TOKEN_HEADER, &state.csrf_token);
        if let Some(ref secret) = state.hub_auth_secret {
            req_builder = req_builder.header(UI_TOKEN_HEADER, secret);
        }

        let req = req_builder
            .body(Body::from(Bytes::from_static(b"{}")))
            .context("failed to build /auth/mint request")?;

        match state.http_client.request(req).await {
            Ok(resp) => {
                let status = resp.status();
                if matches!(
                    status,
                    StatusCode::BAD_GATEWAY
                        | StatusCode::SERVICE_UNAVAILABLE
                        | StatusCode::GATEWAY_TIMEOUT
                ) && Instant::now() < deadline
                {
                    tokio::time::sleep(MINT_RETRY_DELAY).await;
                    continue;
                }
                let body = resp
                    .into_body()
                    .collect()
                    .await
                    .context("failed to read /auth/mint response body")?
                    .to_bytes();
                if status != StatusCode::OK {
                    let snippet = String::from_utf8_lossy(&body);
                    anyhow::bail!("upstream /auth/mint returned HTTP {status}: {snippet}");
                }
                let parsed: MintResponse = serde_json::from_slice(&body)
                    .context("failed to parse /auth/mint JSON response")?;
                if parsed.bootstrap_token.is_empty() {
                    anyhow::bail!("upstream /auth/mint returned empty bootstrapToken");
                }
                return Ok(parsed.bootstrap_token);
            }
            Err(err) if Instant::now() < deadline => {
                debug!("retrying /auth/mint after transient error: {err}");
                tokio::time::sleep(MINT_RETRY_DELAY).await;
            }
            Err(err) => {
                return Err(err).context("upstream /auth/mint request failed");
            }
        }
    }
}

async fn handle_login_get(req: Request) -> Response {
    let query = Query::<LoginQuery>::try_from_uri(req.uri()).ok();
    let next = sanitize_next_path(query.as_ref().and_then(|q| q.0.next.as_deref()));
    html_response(StatusCode::OK, render_login_page(&next, None))
}

async fn handle_login_post(state: &Arc<GatewayState>, req: Request) -> Response {
    let form = match Form::<LoginForm>::from_request(req, &()).await {
        Ok(f) => f.0,
        Err(_) => {
            return html_response(
                StatusCode::BAD_REQUEST,
                render_login_page("/", Some("Invalid login request.")),
            );
        }
    };
    let next = sanitize_next_path(form.next.as_deref());
    let Some(ref hash) = state.password_hash else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Gateway password is not configured.",
        )
            .into_response();
    };
    if !verify_password(&form.password, hash) {
        return html_response(
            StatusCode::UNAUTHORIZED,
            render_login_page(&next, Some("Invalid password.")),
        );
    }
    let session_cookie = issue_session_cookie(
        &state.session_secret,
        state.session_ttl_secs,
        state.secure_cookie,
    );
    match redirect_response(&next, &[session_cookie]) {
        Ok(resp) => resp,
        Err(err) => {
            error!("failed to build login redirect: {err:#}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn handle_logout_post(state: &Arc<GatewayState>) -> Response {
    let expired = clear_cookie(SESSION_COOKIE_NAME, state.secure_cookie);
    match redirect_response("/_agy/login", &[expired]) {
        Ok(resp) => resp,
        Err(err) => {
            error!("failed to build logout redirect: {err:#}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn proxy_websocket(state: Arc<GatewayState>, mut req: Request) -> Response {
    let upstream_stream = match TcpStream::connect(state.upstream_addr).await {
        Ok(s) => s,
        Err(err) => {
            warn!("failed to connect upstream for websocket: {err}");
            return (StatusCode::BAD_GATEWAY, "Upstream unavailable").into_response();
        }
    };
    let _ = upstream_stream.set_nodelay(true);

    let io = hyper_util::rt::TokioIo::new(upstream_stream);
    let (mut sender, conn) = match hyper::client::conn::http1::handshake(io).await {
        Ok(pair) => pair,
        Err(err) => {
            warn!("upstream HTTP/1 handshake failed for websocket: {err}");
            return (StatusCode::BAD_GATEWAY, "Upstream handshake failed").into_response();
        }
    };
    tokio::spawn(async move {
        if let Err(err) = conn.with_upgrades().await {
            debug!("upstream websocket connection ended: {err}");
        }
    });

    let pq = path_and_query(req.uri());
    let upstream_uri: Uri = match format!("http://{}{pq}", state.upstream_addr).parse() {
        Ok(u) => u,
        Err(_) => return (StatusCode::BAD_REQUEST, "Invalid request URI").into_response(),
    };
    let upstream_headers = rewrite_upstream_headers(&state, req.headers(), true);
    let mut upstream_req = hyper::Request::builder()
        .method(req.method().clone())
        .uri(upstream_uri)
        .body(Body::empty())
        .expect("empty upgrade request builder cannot fail");
    *upstream_req.headers_mut() = upstream_headers;

    let mut upstream_resp = match sender.send_request(upstream_req).await {
        Ok(r) => r,
        Err(err) => {
            warn!("upstream websocket upgrade request failed: {err}");
            return (StatusCode::BAD_GATEWAY, "Upstream upgrade failed").into_response();
        }
    };

    let status = upstream_resp.status();
    let mut client_resp_builder = Response::builder().status(status);
    for (name, value) in upstream_resp.headers() {
        client_resp_builder = client_resp_builder.header(name.clone(), value.clone());
    }

    if status != StatusCode::SWITCHING_PROTOCOLS {
        let body = upstream_resp
            .into_body()
            .collect()
            .await
            .map_or_else(|_| Bytes::new(), |c| c.to_bytes());
        return client_resp_builder
            .body(Body::from(body))
            .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response());
    }

    let client_upgrade = hyper::upgrade::on(&mut req);
    let upstream_upgrade = hyper::upgrade::on(&mut upstream_resp);
    tokio::spawn(async move {
        let (Ok(client_io), Ok(upstream_io)) = (client_upgrade.await, upstream_upgrade.await)
        else {
            debug!("websocket upgrade future failed");
            return;
        };
        let mut client_io = hyper_util::rt::TokioIo::new(client_io);
        let mut upstream_io = hyper_util::rt::TokioIo::new(upstream_io);
        if let Err(err) = tokio::io::copy_bidirectional(&mut client_io, &mut upstream_io).await {
            debug!("websocket tunnel closed: {err}");
        }
    });

    client_resp_builder
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub async fn handle_request(State(state): State<Arc<GatewayState>>, req: Request) -> Response {
    let path = req.uri().path();
    let method = req.method().clone();

    // 1. Internal login/logout endpoints.
    if path == "/_agy/login" {
        return match method {
            Method::GET => handle_login_get(req).await,
            Method::POST => handle_login_post(&state, req).await,
            _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
        };
    }
    if path == "/_agy/logout" {
        return match method {
            Method::POST => handle_logout_post(&state).await,
            _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
        };
    }

    // 2. Never expose LS's /auth/mint directly to browsers.
    if path == "/auth/mint" {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }

    // 3. Gateway authentication gate.
    if !check_gateway_auth(&state, req.headers()) {
        if method == Method::GET
            && accepts_html(req.headers())
            && !is_websocket_upgrade(req.headers())
        {
            let next = percent_encode_query_value(&path_and_query(req.uri()));
            let location = format!("/_agy/login?next={next}");
            return redirect_response(&location, &[])
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }

    // 4. Gateway CSRF / Origin validation on state-changing requests and WebSockets.
    let ws_upgrade = is_websocket_upgrade(req.headers());
    if let Some(origin) = req.headers().get(ORIGIN).and_then(|v| v.to_str().ok())
        && (ws_upgrade || (method != Method::GET && method != Method::HEAD))
    {
        let host = req.headers().get(HOST).and_then(|v| v.to_str().ok());
        if !is_allowed_gateway_origin(origin, host, &state.extra_origins) {
            warn!("rejected cross-origin request: origin={origin} host={host:?} path={path}");
            return (StatusCode::FORBIDDEN, "Forbidden origin").into_response();
        }
    }

    // 5. Transparent loop-free #t=<bootstrapToken> injection for HTML navigations.
    let mut clear_boot_pass = false;
    if should_bootstrap_redirect(&method, req.uri(), req.headers()) {
        let cookie_header = req.headers().get(COOKIE).and_then(|v| v.to_str().ok());
        if get_cookie(cookie_header, BOOT_PASS_COOKIE_NAME) == Some("1") {
            clear_boot_pass = true;
        } else {
            match mint_bootstrap_token(&state).await {
                Ok(token) => {
                    let location = format!("{}#t={token}", path_and_query(req.uri()));
                    let pass_cookie = issue_boot_pass_cookie(state.secure_cookie);
                    return redirect_response(&location, &[pass_cookie])
                        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
                }
                Err(err) => {
                    error!("failed to mint bootstrap token: {err:#}");
                    return (StatusCode::BAD_GATEWAY, "Failed to mint UI bootstrap token")
                        .into_response();
                }
            }
        }
    }

    // 6. WebSocket upgrade tunneling.
    if ws_upgrade {
        return proxy_websocket(state, req).await;
    }

    // 7. Streaming HTTP/1.1 reverse proxy.
    let pq = path_and_query(req.uri());
    let upstream_uri: Uri = match format!("http://{}{pq}", state.upstream_addr).parse() {
        Ok(u) => u,
        Err(_) => return (StatusCode::BAD_REQUEST, "Invalid request URI").into_response(),
    };
    let upstream_headers = rewrite_upstream_headers(&state, req.headers(), false);
    let mut upstream_req = hyper::Request::builder()
        .method(method)
        .uri(upstream_uri)
        .body(req.into_body())
        .expect("proxied HTTP request builder cannot fail");
    *upstream_req.headers_mut() = upstream_headers;

    let upstream_resp = match state.http_client.request(upstream_req).await {
        Ok(r) => r,
        Err(err) => {
            warn!("upstream proxy request failed for {pq}: {err}");
            return (StatusCode::BAD_GATEWAY, "Upstream unavailable").into_response();
        }
    };

    let (parts, body) = upstream_resp.into_parts();
    let mut resp = Response::builder().status(parts.status);
    for (name, value) in &parts.headers {
        if is_hop_by_hop_header(name) {
            continue;
        }
        resp = resp.header(name.clone(), value.clone());
    }
    if clear_boot_pass
        && let Ok(val) =
            HeaderValue::from_str(&clear_cookie(BOOT_PASS_COOKIE_NAME, state.secure_cookie))
    {
        resp = resp.header(SET_COOKIE, val);
    }

    resp.body(Body::new(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}
