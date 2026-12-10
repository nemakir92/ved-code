//! HTTP routes for Ved Server: pages, sign-in, the person's API, the admin API, the WebSocket
//! relay and Ved Ops.
//!
//! Browser security:
//! * session cookie `ved_sid`: random, HttpOnly, SameSite=Strict, Secure on https; only its
//!   SHA-256 is stored; it expires after `session_hours`;
//! * every state-changing API call must carry `X-Ved: 1` (a header other sites can't send
//!   without a CORS preflight, which this server never grants) and, when present, a same-site
//!   Origin; the WebSocket checks Origin too;
//! * strict Content-Security-Policy (no inline script), no framing by other sites, no referrer;
//! * sign-in is rate-limited per address and per username; unknown usernames cost the same
//!   time as wrong passwords.

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{any, get, post, put};
use axum::{Json, Router};
use base64::Engine;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use super::db::{month_start, now, User};
use super::runner::{is_link, real_dir, user_dirs, valid_project, Policy};
use super::{crypto, gateway, make_link, AppState};

const LOGIN_HTML: &str = include_str!("../server_page/login.html");
const INVITE_HTML: &str = include_str!("../server_page/invite.html");
const APP_HTML: &str = include_str!("../server_page/app.html");
const ADMIN_HTML: &str = include_str!("../server_page/admin.html");
const PAGES_JS: &str = include_str!("../server_page/pages.js");
const APP_JS: &str = include_str!("../server_page/app.js");
const ADMIN_JS: &str = include_str!("../server_page/admin.js");
const SERVER_CSS: &str = include_str!("../server_page/server.css");
const CHAT_JS: &str = include_str!("../../../../editors/vscode/media/chat.js");
const CHAT_CSS: &str = include_str!("../../../../editors/vscode/media/chat.css");
const ICON: &[u8] = include_bytes!("../../../../editors/vscode/media/icon.png");
const OPS_HTML: &str = include_str!("../ops_page/index.html");
const OPS_JS: &str = include_str!("../ops_page/app.js");
const OPS_CSS: &str = include_str!("../ops_page/app.css");

type St = State<Arc<AppState>>;
type ApiResult = Result<Json<Value>, ApiError>;

pub struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.1}))).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        ApiError(StatusCode::BAD_REQUEST, format!("{e:#}"))
    }
}

fn bad(msg: impl Into<String>) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, msg.into())
}

fn forbidden(msg: impl Into<String>) -> ApiError {
    ApiError(StatusCode::FORBIDDEN, msg.into())
}

pub fn router(st: Arc<AppState>) -> Router {
    let api = Router::new()
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/api/invite", get(invite_info).post(invite_accept))
        .route("/api/me", get(me))
        .route("/api/me/password", put(change_password))
        .route(
            "/api/me/keys/{provider}",
            put(put_own_key).delete(drop_own_key),
        )
        .route("/api/projects", get(projects).post(create_project))
        .route("/api/conversations", get(conversations))
        .route(
            "/api/conversations/{id}",
            put(rename_conversation).delete(forget_conversation),
        )
        .route("/api/files", get(files))
        .route("/api/upload", post(upload))
        .route("/api/admin/overview", get(admin_overview))
        .route("/api/admin/invites", post(admin_invite))
        .route(
            "/api/admin/invites/{id}",
            axum::routing::delete(admin_revoke_invite),
        )
        .route(
            "/api/admin/users/{id}",
            axum::routing::patch(admin_update_user),
        )
        .route("/api/admin/users/{id}/reset", post(admin_reset))
        .route("/api/admin/users/{id}/stop", post(admin_stop))
        .route(
            "/api/admin/keys/{provider}",
            put(admin_put_key).delete(admin_drop_key),
        )
        .route("/api/admin/settings", put(admin_settings))
        .route("/api/admin/log", get(admin_log))
        .route("/api/admin/usage", get(admin_usage));
    Router::new()
        .route("/", get(root))
        .route("/login", get(login_page))
        .route("/invite/{token}", get(invite_page))
        .route("/app", get(app_page))
        .route("/admin", get(admin_page))
        .route("/admin/ops/", get(ops_page))
        .route("/admin/ops", get(|| async { Redirect::to("/admin/ops/") }))
        .route(
            "/admin/ops/app.js",
            get(|| async { asset("text/javascript", OPS_JS) }),
        )
        .route(
            "/admin/ops/app.css",
            get(|| async { asset("text/css", OPS_CSS) }),
        )
        .route("/admin/ops/api/summary", get(ops_summary))
        .route(
            "/static/pages.js",
            get(|| async { asset("text/javascript", PAGES_JS) }),
        )
        .route(
            "/static/app.js",
            get(|| async { asset("text/javascript", APP_JS) }),
        )
        .route(
            "/static/admin.js",
            get(|| async { asset("text/javascript", ADMIN_JS) }),
        )
        .route(
            "/static/chat.js",
            get(|| async { asset("text/javascript", CHAT_JS) }),
        )
        .route(
            "/static/chat.css",
            get(|| async { asset("text/css", CHAT_CSS) }),
        )
        .route(
            "/static/server.css",
            get(|| async { asset("text/css", SERVER_CSS) }),
        )
        .route(
            "/static/icon.png",
            get(|| async {
                (
                    [
                        (header::CONTENT_TYPE, "image/png"),
                        (header::CACHE_CONTROL, "max-age=3600"),
                    ],
                    ICON,
                )
            }),
        )
        .route(
            "/healthz",
            get(|| async { Json(json!({"ok": true, "version": env!("CARGO_PKG_VERSION")})) }),
        )
        .route("/ws", get(ws))
        .merge(api)
        .layer(middleware::from_fn_with_state(st.clone(), guard))
        // The gateway is for sandboxes only: no cookies, its own token, bigger bodies.
        .route(
            "/gw/{provider}/{*rest}",
            any(gateway::handle).layer(DefaultBodyLimit::max(64 << 20)),
        )
        .layer(DefaultBodyLimit::max(16 << 20))
        .with_state(st)
}

fn asset(ct: &'static str, body: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, format!("{ct}; charset=utf-8")),
            (header::CACHE_CONTROL, "no-cache".into()),
        ],
        body,
    )
        .into_response()
}

fn html(body: String) -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Origin the browser must come from: the public URL, else whatever Host it used.
fn origin_ok(st: &AppState, headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return true;
    };
    if let Some(p) = &st.cfg.public_url {
        let want = p.trim_end_matches('/');
        // Scheme + host[:port] of the public URL.
        let want = match want.find("://").map(|i| i + 3) {
            Some(i) => match want[i..].find('/') {
                Some(j) => &want[..i + j],
                None => want,
            },
            None => want,
        };
        return origin == want;
    }
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    origin == format!("http://{host}") || origin == format!("https://{host}")
}

/// Security headers on every answer; CSRF checks on every state-changing API call.
async fn guard(State(st): St, req: Request, next: Next) -> Response {
    let is_api = req.uri().path().starts_with("/api/");
    let unsafe_method = !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    if is_api && unsafe_method {
        let marked = req
            .headers()
            .get("x-ved")
            .map(|v| v == "1")
            .unwrap_or(false);
        if !marked || !origin_ok(&st, req.headers()) {
            return ApiError(StatusCode::FORBIDDEN, "cross-site request refused".into())
                .into_response();
        }
    }
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    let set = |h: &mut HeaderMap, k: &'static str, v: &'static str| {
        h.insert(k, HeaderValue::from_static(v));
    };
    set(h, "content-security-policy", "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; font-src 'self'; object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'self'");
    set(h, "x-content-type-options", "nosniff");
    set(h, "x-frame-options", "SAMEORIGIN");
    set(h, "referrer-policy", "no-referrer");
    set(
        h,
        "permissions-policy",
        "camera=(), microphone=(), geolocation=()",
    );
    set(h, "cross-origin-opener-policy", "same-origin");
    if st.secure_cookies {
        set(h, "strict-transport-security", "max-age=31536000");
    }
    if is_api {
        set(h, header::CACHE_CONTROL.as_str(), "no-store");
    }
    resp
}

// ───────────────────────────── sessions ─────────────────────────────

fn cookie_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|c| c.trim().strip_prefix("ved_sid=").map(String::from))
}

fn current(st: &AppState, headers: &HeaderMap) -> Option<User> {
    let t = cookie_token(headers)?;
    st.db
        .web_session_user(&crypto::token_hash(&t))
        .ok()
        .flatten()
}

fn need_user(st: &AppState, headers: &HeaderMap) -> Result<User, ApiError> {
    current(st, headers).ok_or_else(|| ApiError(StatusCode::UNAUTHORIZED, "please sign in".into()))
}

fn need_admin(st: &AppState, headers: &HeaderMap) -> Result<User, ApiError> {
    let u = need_user(st, headers)?;
    if !u.is_admin() {
        return Err(forbidden("admins only"));
    }
    Ok(u)
}

fn session_cookie(st: &AppState, token: &str, max_age: i64) -> String {
    format!(
        "ved_sid={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age}{}",
        if st.secure_cookies { "; Secure" } else { "" }
    )
}

fn client_ip(st: &AppState, headers: &HeaderMap, peer: SocketAddr) -> String {
    if st.cfg.trust_proxy {
        if let Some(f) = headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
        {
            return f.trim().to_string();
        }
    }
    peer.ip().to_string()
}

/// Sign in and return the Set-Cookie value.
fn start_session(st: &AppState, u: &User, ip: &str) -> Result<String, ApiError> {
    let t = crypto::token();
    let ttl = st.cfg.session_hours.max(1) * 3600;
    st.db
        .add_web_session(&crypto::token_hash(&t), u.id, ttl, ip)?;
    st.db.touch_login(u.id);
    Ok(session_cookie(st, &t, ttl))
}

// ── sign-in rate limit ──

fn locked(st: &AppState, keys: &[String]) -> Option<i64> {
    let m = st.limiter.lock().unwrap();
    keys.iter()
        .filter_map(|k| m.get(k))
        .map(|(_, until)| until - now())
        .filter(|s| *s > 0)
        .max()
}

fn failed(st: &AppState, keys: &[String]) {
    let mut m = st.limiter.lock().unwrap();
    if m.len() > 10_000 {
        m.retain(|_, (_, until)| *until > now() - 3600);
    }
    for k in keys {
        // Five tries per username; more per address, since an office shares one address.
        let free = if k.starts_with("ip:") { 25 } else { 5 };
        let e = m.entry(k.clone()).or_insert((0, 0));
        e.0 += 1;
        if e.0 >= free {
            let secs = (30i64 << (e.0 - free).min(5)).min(900);
            e.1 = now() + secs;
        }
    }
}

fn succeeded(st: &AppState, keys: &[String]) {
    let mut m = st.limiter.lock().unwrap();
    for k in keys {
        m.remove(k);
    }
}

// ───────────────────────────── pages ─────────────────────────────

async fn root(State(st): St, headers: HeaderMap) -> Response {
    if current(&st, &headers).is_some() {
        Redirect::to("/app").into_response()
    } else {
        Redirect::to("/login").into_response()
    }
}

async fn login_page(State(st): St, headers: HeaderMap) -> Response {
    if current(&st, &headers).is_some() {
        return Redirect::to("/app").into_response();
    }
    html(LOGIN_HTML.to_string())
}

async fn invite_page() -> Response {
    html(INVITE_HTML.to_string())
}

async fn app_page(State(st): St, headers: HeaderMap) -> Response {
    match current(&st, &headers) {
        Some(_) => html(APP_HTML.to_string()),
        None => Redirect::to("/login").into_response(),
    }
}

async fn admin_page(State(st): St, headers: HeaderMap) -> Response {
    match current(&st, &headers) {
        Some(u) if u.is_admin() => html(ADMIN_HTML.to_string()),
        Some(_) => Redirect::to("/app").into_response(),
        None => Redirect::to("/login").into_response(),
    }
}

async fn ops_page(State(st): St, headers: HeaderMap) -> Response {
    match current(&st, &headers) {
        Some(u) if u.is_admin() => html(OPS_HTML.replace("{{TITLE}}", &html_escape("Ved Ops"))),
        Some(_) => Redirect::to("/app").into_response(),
        None => Redirect::to("/login").into_response(),
    }
}

async fn ops_summary(
    State(st): St,
    headers: HeaderMap,
    axum::extract::RawQuery(q): axum::extract::RawQuery,
) -> Result<Json<Value>, ApiError> {
    need_admin(&st, &headers)?;
    let q = crate::ops::Query::from_params(&q.unwrap_or_default());
    // Each person's own usage log (written inside their sandbox): numbers and names only.
    let dirs: Vec<std::path::PathBuf> = st
        .db
        .users()?
        .iter()
        .map(|u| user_dirs(&st.data, u.id).home.join(".ved"))
        .filter(|v| !is_link(v) && !is_link(&v.join("usage")))
        .map(|v| v.join("usage"))
        .filter(|d| d.is_dir())
        .collect();
    let mut v = tokio::task::spawn_blocking(move || crate::ops::summary_for(&dirs, &q))
        .await
        .map_err(|e| bad(e.to_string()))?;
    // Host paths are not the admin's business.
    if let Some(s) = v.get_mut("source") {
        s["dirs"] = json!(["people's usage logs"]);
    }
    Ok(Json(v))
}

// ───────────────────────────── sign-in ─────────────────────────────

async fn login(
    State(st): St,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(b): Json<Value>,
) -> Result<Response, ApiError> {
    let username = b["username"].as_str().unwrap_or("").trim().to_lowercase();
    let password = b["password"].as_str().unwrap_or("");
    let ip = client_ip(&st, &headers, peer);
    let keys = vec![format!("ip:{ip}"), format!("user:{username}")];
    if let Some(wait) = locked(&st, &keys) {
        return Err(ApiError(
            StatusCode::TOO_MANY_REQUESTS,
            format!("too many attempts; try again in {wait} s"),
        ));
    }
    let found = st.db.user_by_name(&username)?;
    let (u, hash) = match found {
        Some((u, Some(h))) => (Some(u), h),
        _ => (None, crypto::dummy_hash().to_string()),
    };
    let pw = password.to_string();
    let ok = tokio::task::spawn_blocking(move || crypto::verify_password(&pw, &hash))
        .await
        .unwrap_or(false);
    let u = match (u, ok) {
        (Some(u), true) if u.active => u,
        (Some(_), true) => return Err(forbidden("this account is disabled")),
        _ => {
            failed(&st, &keys);
            return Err(ApiError(
                StatusCode::UNAUTHORIZED,
                "wrong username or password".into(),
            ));
        }
    };
    succeeded(&st, &keys);
    let cookie = start_session(&st, &u, &ip)?;
    Ok((
        [(header::SET_COOKIE, cookie)],
        Json(json!({"ok": true, "admin": u.is_admin()})),
    )
        .into_response())
}

async fn logout(State(st): St, headers: HeaderMap) -> Response {
    if let Some(t) = cookie_token(&headers) {
        st.db.drop_web_session(&crypto::token_hash(&t));
    }
    (
        [(header::SET_COOKIE, session_cookie(&st, "", 0))],
        Json(json!({"ok": true})),
    )
        .into_response()
}

async fn invite_info(State(st): St, Query(q): Query<HashMap<String, String>>) -> ApiResult {
    let t = q.get("token").cloned().unwrap_or_default();
    match st.db.invite(&crypto::token_hash(&t))? {
        Some((kind, username, _, _)) => Ok(Json(json!({"kind": kind, "username": username}))),
        None => Err(ApiError(
            StatusCode::NOT_FOUND,
            "this link has expired or was already used".into(),
        )),
    }
}

async fn invite_accept(
    State(st): St,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(b): Json<Value>,
) -> Result<Response, ApiError> {
    let t = b["token"].as_str().unwrap_or("");
    let th = crypto::token_hash(t);
    let ip = client_ip(&st, &headers, peer);
    let keys = vec![format!("ip:{ip}")];
    if let Some(wait) = locked(&st, &keys) {
        return Err(ApiError(
            StatusCode::TOO_MANY_REQUESTS,
            format!("too many attempts; try again in {wait} s"),
        ));
    }
    let Some((kind, username, role, user_id)) = st.db.invite(&th)? else {
        failed(&st, &keys);
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            "this link has expired or was already used".into(),
        ));
    };
    let pw = b["password"].as_str().unwrap_or("").to_string();
    let hash = tokio::task::spawn_blocking(move || crypto::hash_password(&pw))
        .await
        .map_err(|e| bad(e.to_string()))??;
    let uid = if kind == "reset" {
        let id = user_id.ok_or_else(|| bad("bad link"))?;
        st.db.set_password(id, &hash)?;
        id
    } else {
        let name = b["name"]
            .as_str()
            .unwrap_or("")
            .trim()
            .chars()
            .take(80)
            .collect::<String>();
        let km = st.runtime_settings().default_key_mode;
        st.db.create_user(&username, &name, &role, &hash, &km)?
    };
    st.db.drop_invite(&th);
    st.db.log(
        &username,
        if kind == "reset" {
            "password-set"
        } else {
            "account-created"
        },
        &username,
        "",
    );
    let u = st.db.user(uid)?.ok_or_else(|| bad("account missing"))?;
    if !u.active {
        return Err(forbidden("this account is disabled"));
    }
    let cookie = start_session(&st, &u, &ip)?;
    Ok(([(header::SET_COOKIE, cookie)], Json(json!({"ok": true}))).into_response())
}

// ───────────────────────────── the person ─────────────────────────────

fn budget_json(st: &AppState, u: &User) -> Value {
    let rs = st.runtime_settings();
    let limit = if u.key_mode == "own" {
        None
    } else {
        u.budget_usd.or(rs.default_budget_usd)
    };
    json!({"limit_usd": limit, "spent_usd": st.db.org_spend(u.id, month_start()), "key_mode": u.key_mode})
}

async fn me(State(st): St, headers: HeaderMap) -> ApiResult {
    let u = need_user(&st, &headers)?;
    let rs = st.runtime_settings();
    let providers: Vec<Value> = st
        .cfg
        .providers
        .iter()
        .filter(|(n, c)| ved_core::providers::key_required(n, c))
        .map(|(n, _)| json!(n))
        .collect();
    Ok(Json(json!({
        "user": {"id": u.id, "username": u.username, "name": u.name, "role": u.role, "key_mode": u.key_mode},
        "admin": u.is_admin(),
        "allowed_modes": rs.allowed_modes,
        "default_model": rs.default_model,
        "allowed_models": rs.allowed_models,
        "budget": budget_json(&st, &u),
        "keys": st.db.key_hints(u.id)?,
        "providers": providers,
        "version": env!("CARGO_PKG_VERSION"),
    })))
}

async fn change_password(
    State(st): St,
    headers: HeaderMap,
    Json(b): Json<Value>,
) -> Result<Response, ApiError> {
    let u = need_user(&st, &headers)?;
    let (_, hash) = st
        .db
        .user_by_name(&u.username)?
        .ok_or_else(|| bad("account missing"))?;
    let cur = b["current"].as_str().unwrap_or("").to_string();
    let hash = hash.unwrap_or_default();
    let ok = tokio::task::spawn_blocking(move || crypto::verify_password(&cur, &hash))
        .await
        .unwrap_or(false);
    if !ok {
        return Err(forbidden("the current password is wrong"));
    }
    let new = b["new"].as_str().unwrap_or("").to_string();
    let h = tokio::task::spawn_blocking(move || crypto::hash_password(&new))
        .await
        .map_err(|e| bad(e.to_string()))??;
    st.db.set_password(u.id, &h)?;
    st.db.log(&u.username, "password-changed", &u.username, "");
    // set_password signed out every browser; sign this one back in.
    let cookie = start_session(&st, &u, "")?;
    Ok(([(header::SET_COOKIE, cookie)], Json(json!({"ok": true}))).into_response())
}

fn check_key(key: &str) -> Result<String, ApiError> {
    let k = key.trim();
    if k.len() < 8 || k.len() > 512 || k.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(bad("that doesn't look like an API key"));
    }
    Ok(k.to_string())
}

async fn put_own_key(
    State(st): St,
    headers: HeaderMap,
    Path(provider): Path<String>,
    Json(b): Json<Value>,
) -> ApiResult {
    let u = need_user(&st, &headers)?;
    if u.key_mode != "own" {
        return Err(forbidden("your account uses the organisation's keys"));
    }
    if !st.cfg.providers.contains_key(&provider) {
        return Err(bad("unknown provider"));
    }
    let k = check_key(b["key"].as_str().unwrap_or(""))?;
    let (n, c) = st.vault.seal(u.id, &provider, &k)?;
    st.db.put_key(u.id, &provider, &n, &c, &crypto::hint(&k))?;
    st.db
        .log(&u.username, "own-key-set", &provider, &crypto::hint(&k));
    Ok(Json(json!({"ok": true, "hint": crypto::hint(&k)})))
}

async fn drop_own_key(
    State(st): St,
    headers: HeaderMap,
    Path(provider): Path<String>,
) -> ApiResult {
    let u = need_user(&st, &headers)?;
    let gone = st.db.drop_key(u.id, &provider)?;
    if gone {
        st.db.log(&u.username, "own-key-removed", &provider, "");
    }
    Ok(Json(json!({"ok": gone})))
}

async fn projects(State(st): St, headers: HeaderMap) -> ApiResult {
    let u = need_user(&st, &headers)?;
    let work = user_dirs(&st.data, u.id).work;
    let _ = std::fs::create_dir_all(&work);
    let mut v: Vec<(i64, String)> = std::fs::read_dir(&work)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                .filter_map(|e| {
                    let n = e.file_name().to_string_lossy().to_string();
                    let m = e
                        .metadata()
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    valid_project(&n).then_some((m, n))
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by_key(|p| std::cmp::Reverse(p.0));
    Ok(Json(
        json!({"projects": v.into_iter().map(|(m, n)| json!({"name": n, "modified": m})).collect::<Vec<_>>()}),
    ))
}

async fn create_project(State(st): St, headers: HeaderMap, Json(b): Json<Value>) -> ApiResult {
    let u = need_user(&st, &headers)?;
    let name = b["name"].as_str().unwrap_or("").trim().to_string();
    if name.is_empty() || !valid_project(&name) {
        return Err(bad(
            "project names use letters, digits and . _ - (no spaces)",
        ));
    }
    let d = user_dirs(&st.data, u.id).work.join(&name);
    if d.exists() {
        return Err(bad("that project already exists"));
    }
    std::fs::create_dir_all(&d).map_err(|e| bad(e.to_string()))?;
    Ok(Json(json!({"ok": true, "name": name})))
}

async fn conversations(State(st): St, headers: HeaderMap) -> ApiResult {
    let u = need_user(&st, &headers)?;
    let live: Vec<String> = st
        .runners
        .get(u.id)
        .map(|r| r.live_sessions().into_iter().map(|(s, _)| s).collect())
        .unwrap_or_default();
    Ok(Json(
        json!({"conversations": st.db.conversations(u.id)?, "live": live}),
    ))
}

async fn rename_conversation(
    State(st): St,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(b): Json<Value>,
) -> ApiResult {
    let u = need_user(&st, &headers)?;
    Ok(Json(
        json!({"ok": st.db.rename_conversation(u.id, &id, b["title"].as_str().unwrap_or(""))?}),
    ))
}

async fn forget_conversation(
    State(st): St,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult {
    let u = need_user(&st, &headers)?;
    Ok(Json(json!({"ok": st.db.forget_conversation(u.id, &id)?})))
}

/// Fuzzy file search for @-mentions, inside one project.
async fn files(
    State(st): St,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    let u = need_user(&st, &headers)?;
    let project = q.get("project").cloned().unwrap_or_default();
    if !valid_project(&project) {
        return Err(bad("bad project"));
    }
    let root = user_dirs(&st.data, u.id).work.join(&project);
    if is_link(&root) {
        return Err(bad("that project folder is a link"));
    }
    let query = q.get("q").cloned().unwrap_or_default().to_lowercase();
    let items = tokio::task::spawn_blocking(move || {
        let mut out: Vec<(usize, String)> = vec![];
        let walk = ignore::WalkBuilder::new(&root)
            .hidden(true)
            .follow_links(false)
            .max_depth(Some(12))
            .build();
        for (n, e) in walk.flatten().enumerate() {
            if n > 20_000 {
                break;
            }
            if !e.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            let Ok(rel) = e.path().strip_prefix(&root) else {
                continue;
            };
            let rel = rel.to_string_lossy().to_string();
            if let Some(score) = fuzzy(&rel.to_lowercase(), &query) {
                out.push((score, rel));
            }
        }
        out.sort();
        out.into_iter().take(12).map(|(_, r)| r).collect::<Vec<_>>()
    })
    .await
    .unwrap_or_default();
    Ok(Json(json!({"items": items})))
}

/// Subsequence match; lower is better (gaps + length).
fn fuzzy(hay: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return Some(hay.len());
    }
    let mut it = hay.char_indices();
    let mut last = 0usize;
    let mut gaps = 0usize;
    for c in needle.chars() {
        let (i, _) = it.find(|(_, h)| *h == c)?;
        gaps += i.saturating_sub(last);
        last = i + 1;
    }
    Some(gaps * 4 + hay.len())
}

/// Pasted images go to ~/uploads inside the person's sandbox.
async fn upload(State(st): St, headers: HeaderMap, Json(b): Json<Value>) -> ApiResult {
    let u = need_user(&st, &headers)?;
    let mime = b["mime"].as_str().unwrap_or("");
    let ext = match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => return Err(bad("only PNG, JPEG, GIF and WebP images can be pasted")),
    };
    let data = base64::engine::general_purpose::STANDARD
        .decode(b["data"].as_str().unwrap_or(""))
        .map_err(|_| bad("bad image data"))?;
    if data.len() > 10 << 20 {
        return Err(bad("images up to 10 MB"));
    }
    let home = user_dirs(&st.data, u.id).home;
    std::fs::create_dir_all(&home).map_err(|e| bad(e.to_string()))?;
    let dir = home.join("uploads");
    real_dir(&dir).map_err(|e| bad(e.to_string()))?;
    let name = format!(
        "paste-{}-{}.{ext}",
        now(),
        &uuid::Uuid::new_v4().simple().to_string()[..6]
    );
    {
        use std::io::Write;
        // create_new never writes through a link.
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(&name))
            .map_err(|e| bad(e.to_string()))?;
        f.write_all(&data).map_err(|e| bad(e.to_string()))?;
    }
    Ok(Json(json!({"path": format!("/home/ved/uploads/{name}")})))
}

// ───────────────────────────── WebSocket relay ─────────────────────────────

async fn ws(State(st): St, headers: HeaderMap, up: WebSocketUpgrade) -> Response {
    if !origin_ok(&st, &headers) {
        return (StatusCode::FORBIDDEN, "origin not allowed").into_response();
    }
    let Some(u) = current(&st, &headers) else {
        return (StatusCode::UNAUTHORIZED, "please sign in").into_response();
    };
    up.max_message_size(8 << 20)
        .on_upgrade(move |sock| relay(st, u, sock))
}

async fn relay(st: Arc<AppState>, u: User, sock: WebSocket) {
    let (mut sink, mut source) = sock.split();
    let runner = match st.runner_for(&u).await {
        Ok(r) => r,
        Err(e) => {
            let m = json!({"jsonrpc": "2.0", "method": "server/error", "params": {"message": format!("{e:#}")}});
            let _ = sink.send(Message::Text(m.to_string().into())).await;
            let _ = sink.close().await;
            return;
        }
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let conn = runner.attach(tx);
    let writer = tokio::spawn(async move {
        while let Some(v) = rx.recv().await {
            if sink
                .send(Message::Text(v.to_string().into()))
                .await
                .is_err()
            {
                break;
            }
        }
        let _ = sink.close().await;
    });
    let user_id = u.id;
    while let Some(Ok(m)) = source.next().await {
        match m {
            Message::Text(t) => {
                // Re-read the account each time: a disabled person is cut off at once.
                let Ok(Some(cur)) = st.db.user(user_id) else {
                    break;
                };
                if !cur.active {
                    break;
                }
                let rs = st.runtime_settings();
                let pol = Policy {
                    allowed_modes: rs.allowed_modes,
                    allowed_models: rs.allowed_models,
                };
                runner.handle_client(conn, t.as_str(), &st.db, &pol);
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    runner.detach(conn);
    writer.abort();
}

// ───────────────────────────── admin ─────────────────────────────

async fn admin_overview(State(st): St, headers: HeaderMap) -> ApiResult {
    need_admin(&st, &headers)?;
    let rs = st.runtime_settings();
    let spend: HashMap<i64, Value> = st
        .db
        .spend_by_user(month_start())?
        .into_iter()
        .map(|v| (v["user_id"].as_i64().unwrap_or(0), v))
        .collect();
    let users: Vec<Value> = st
        .db
        .users()?
        .into_iter()
        .map(|u| {
            let r = st.runners.get(u.id);
            let limit = if u.key_mode == "own" { None } else { u.budget_usd.or(rs.default_budget_usd) };
            json!({
                "id": u.id, "username": u.username, "name": u.name, "role": u.role, "active": u.active,
                "key_mode": u.key_mode, "budget_usd": u.budget_usd, "limit_usd": limit,
                "created": u.created, "last_login": u.last_login,
                "month": spend.get(&u.id).cloned().unwrap_or(json!({"calls": 0, "cost_usd": 0.0, "org_cost_usd": 0.0, "tokens": 0, "errors": 0})),
                "own_keys": st.db.key_hints(u.id).unwrap_or_default(),
                "runner": r.map(|r| json!({
                    "started": r.started, "connections": r.connections(),
                    "last_activity": r.last_activity.load(std::sync::atomic::Ordering::Relaxed),
                    "sessions": r.live_sessions().len(), "pid": r.pid,
                })),
            })
        })
        .collect();
    let org_keys = st.db.key_hints(0)?;
    let providers: Vec<Value> = st
        .cfg
        .providers
        .iter()
        .map(|(n, c)| {
            let env_key = c.api_key_env.as_ref().map(|e| std::env::var(e).map(|v| !v.is_empty()).unwrap_or(false)).unwrap_or(false);
            json!({
                "name": n, "kind": c.kind, "base_url": c.base_url,
                "key_required": ved_core::providers::key_required(n, c),
                "org_key": org_keys.iter().find(|k| k["provider"] == n.as_str()).map(|k| k["hint"].clone()),
                "env_key": env_key, "env_name": c.api_key_env,
            })
        })
        .collect();
    Ok(Json(json!({
        "users": users,
        "invites": st.db.invites()?,
        "settings": rs,
        "providers": providers,
        "server": {
            "version": env!("CARGO_PKG_VERSION"),
            "sandbox": st.cfg.sandbox.driver, "limits": st.cgroups,
            "memory_mb": st.cfg.sandbox.memory_mb, "max_processes": st.cfg.sandbox.max_processes,
            "idle_minutes": st.cfg.sandbox.idle_minutes,
            "max_runners": st.cfg.max_runners, "active_runners": st.runners.all().len(),
            "public_url": st.cfg.base_url(),
        },
    })))
}

async fn admin_invite(State(st): St, headers: HeaderMap, Json(b): Json<Value>) -> ApiResult {
    let a = need_admin(&st, &headers)?;
    let username = b["username"].as_str().unwrap_or("").trim().to_lowercase();
    let role = b["role"].as_str().unwrap_or("member");
    if !matches!(role, "admin" | "member") {
        return Err(bad("role must be admin or member"));
    }
    if !super::db::valid_username(&username) {
        return Err(bad("usernames use letters, digits and . _ - @"));
    }
    if st.db.user_by_name(&username)?.is_some() {
        return Err(bad("that username already has an account"));
    }
    let l = make_link(&st.db, "invite", &username, role, None, a.id, 72)?;
    st.db.log(&a.username, "invite", &username, role);
    Ok(Json(json!({"link": st.link(&l), "expires_hours": 72})))
}

async fn admin_revoke_invite(
    State(st): St,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult {
    let a = need_admin(&st, &headers)?;
    let ok = st.db.revoke_invite(&id)?;
    if ok {
        st.db.log(&a.username, "invite-revoked", &id, "");
    }
    Ok(Json(json!({"ok": ok})))
}

async fn admin_update_user(
    State(st): St,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Json(b): Json<Value>,
) -> ApiResult {
    let a = need_admin(&st, &headers)?;
    let u = st
        .db
        .user(id)?
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "no such account".into()))?;
    let demote = b["role"].as_str().map(|r| r != "admin").unwrap_or(false);
    let disable = b["active"].as_bool() == Some(false);
    if (demote || disable) && u.is_admin() && u.active && st.db.active_admins()? <= 1 {
        return Err(bad("this is the last active admin"));
    }
    if disable && u.id == a.id {
        return Err(bad("you can't disable your own account"));
    }
    st.db.update_user(id, &b)?;
    if disable {
        st.runners.stop_user(id);
    }
    let mut changes: Vec<String> = vec![];
    for k in ["role", "active", "key_mode", "budget_usd", "name"] {
        if let Some(v) = b.get(k) {
            changes.push(format!("{k}={v}"));
        }
    }
    st.db
        .log(&a.username, "user-updated", &u.username, &changes.join(" "));
    Ok(Json(json!({"ok": true})))
}

async fn admin_reset(State(st): St, headers: HeaderMap, Path(id): Path<i64>) -> ApiResult {
    let a = need_admin(&st, &headers)?;
    let u = st
        .db
        .user(id)?
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "no such account".into()))?;
    let l = make_link(&st.db, "reset", &u.username, &u.role, Some(u.id), a.id, 24)?;
    st.db.log(&a.username, "password-link", &u.username, "");
    Ok(Json(json!({"link": st.link(&l), "expires_hours": 24})))
}

async fn admin_stop(State(st): St, headers: HeaderMap, Path(id): Path<i64>) -> ApiResult {
    let a = need_admin(&st, &headers)?;
    let ok = st.runners.stop_user(id);
    if ok {
        let name = st.db.user(id)?.map(|u| u.username).unwrap_or_default();
        st.db.log(&a.username, "session-stopped", &name, "");
    }
    Ok(Json(json!({"ok": ok})))
}

async fn admin_put_key(
    State(st): St,
    headers: HeaderMap,
    Path(provider): Path<String>,
    Json(b): Json<Value>,
) -> ApiResult {
    let a = need_admin(&st, &headers)?;
    if !st.cfg.providers.contains_key(&provider) {
        return Err(bad("unknown provider"));
    }
    let k = check_key(b["key"].as_str().unwrap_or(""))?;
    let (n, c) = st.vault.seal(0, &provider, &k)?;
    st.db.put_key(0, &provider, &n, &c, &crypto::hint(&k))?;
    st.db
        .log(&a.username, "org-key-set", &provider, &crypto::hint(&k));
    Ok(Json(json!({"ok": true, "hint": crypto::hint(&k)})))
}

async fn admin_drop_key(
    State(st): St,
    headers: HeaderMap,
    Path(provider): Path<String>,
) -> ApiResult {
    let a = need_admin(&st, &headers)?;
    let ok = st.db.drop_key(0, &provider)?;
    if ok {
        st.db.log(&a.username, "org-key-removed", &provider, "");
    }
    Ok(Json(json!({"ok": ok})))
}

async fn admin_settings(State(st): St, headers: HeaderMap, Json(b): Json<Value>) -> ApiResult {
    let a = need_admin(&st, &headers)?;
    const MODES: &[&str] = &["default", "accept-edits", "plan", "bypass"];
    if let Some(v) = b.get("default_model") {
        let m = v
            .as_str()
            .ok_or_else(|| bad("default_model must be text"))?;
        st.db.set_setting("default_model", &json!(m.trim()))?;
    }
    if let Some(v) = b.get("default_key_mode") {
        let m = v
            .as_str()
            .filter(|m| *m == "org" || *m == "own")
            .ok_or_else(|| bad("default_key_mode must be org or own"))?;
        st.db.set_setting("default_key_mode", &json!(m))?;
    }
    if let Some(v) = b.get("default_budget_usd") {
        if !(v.is_null() || v.as_f64().map(|x| x >= 0.0).unwrap_or(false)) {
            return Err(bad("default_budget_usd must be a number ≥ 0 or empty"));
        }
        st.db.set_setting("default_budget_usd", v)?;
    }
    if let Some(v) = b.get("allowed_modes") {
        let m: Vec<String> =
            serde_json::from_value(v.clone()).map_err(|_| bad("allowed_modes must be a list"))?;
        if m.is_empty() || m.iter().any(|x| !MODES.contains(&x.as_str())) {
            return Err(bad(
                "allowed_modes: choose from default, accept-edits, plan, bypass",
            ));
        }
        st.db.set_setting("allowed_modes", &json!(m))?;
    }
    if let Some(v) = b.get("allowed_models") {
        let m: Vec<String> =
            serde_json::from_value(v.clone()).map_err(|_| bad("allowed_models must be a list"))?;
        let m: Vec<String> = m
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        st.db.set_setting("allowed_models", &json!(m))?;
    }
    if let Some(v) = b.get("policy") {
        if !v.is_object() {
            return Err(bad("policy must be a JSON object"));
        }
        // Must be a valid managed policy.
        serde_json::from_value::<ved_core::managed::ManagedPolicy>(v.clone())
            .map_err(|e| bad(format!("policy: {e}")))?;
        st.db.set_setting("policy", v)?;
    }
    let keys: Vec<&str> = b
        .as_object()
        .map(|o| o.keys().map(|k| k.as_str()).collect())
        .unwrap_or_default();
    st.db
        .log(&a.username, "settings-changed", &keys.join(","), "");
    Ok(Json(
        json!({"ok": true, "settings": st.runtime_settings(), "note": "policy changes apply when a person's session next starts"}),
    ))
}

async fn admin_log(State(st): St, headers: HeaderMap) -> ApiResult {
    need_admin(&st, &headers)?;
    Ok(Json(json!({"log": st.db.admin_log(300)?})))
}

async fn admin_usage(
    State(st): St,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    need_admin(&st, &headers)?;
    let days: i64 = q
        .get("days")
        .and_then(|d| d.parse().ok())
        .unwrap_or(30)
        .clamp(1, 400);
    let since = now() - days * 86400;
    Ok(Json(json!({
        "days": days,
        "by_day": st.db.spend_by_day(since, None)?,
        "by_user": st.db.spend_by_user(since)?,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_prefers_tight_matches() {
        assert!(fuzzy("src/main.rs", "main").unwrap() < fuzzy("src/mod/a/i/n.rs", "main").unwrap());
        assert!(fuzzy("readme.md", "xyz").is_none());
    }
}
