//! 后台管理登录
//!
//! 列表管理 / 可用频道管理 / 已删除频道 / 代理设置以及它们背后的 manage_api.php
//! 都需要先用账号密码登录。账号默认 `admin`，密码取 `IPTV_ADMIN_PASS` 环境变量；
//! 未设置时读取 `<root>/data/admin_pass.txt`，文件不存在则生成随机密码并写入该文件。
//!
//! 会话保存在内存中（服务重启后需要重新登录），浏览器只拿到一个随机 token 的
//! HttpOnly Cookie，token 本身不含任何账号信息。

use crate::m3u;
use crate::AppState;
use askama::Template;
use axum::body::Bytes;
use axum::extract::{Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use rand::{distributions::Alphanumeric, Rng, RngCore};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const COOKIE_NAME: &str = "iptv_admin";
/// 海外模式（代理播放）的解锁标记
pub const OVERSEAS_COOKIE: &str = "iptv_overseas";
/// 会话有效期（12 小时），每次访问不续期
const SESSION_TTL: Duration = Duration::from_secs(12 * 3600);
/// 登录失败后的固定延迟，减缓暴力尝试
const LOGIN_FAIL_DELAY: Duration = Duration::from_millis(500);

/// 后台登录状态
pub struct Auth {
    user: String,
    pass: String,
    sessions: Mutex<HashMap<String, Instant>>,
}

impl Auth {
    pub fn new(root: &Path) -> Self {
        let user = std::env::var("IPTV_ADMIN_USER")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "admin".to_string());
        let pass = load_password(root);
        Self {
            user,
            pass,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    /// 测试用：直接指定凭据，避免把默认密码写进仓库。
    #[cfg(test)]
    fn with_credentials(user: &str, pass: &str) -> Self {
        Self {
            user: user.to_string(),
            pass: pass.to_string(),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    /// 校验账号密码（定长时间比较，避免按字节猜密码）
    pub fn verify(&self, user: &str, pass: &str) -> bool {
        let user_ok = ct_eq(user.trim(), &self.user);
        let pass_ok = ct_eq(pass, &self.pass);
        user_ok & pass_ok
    }

    /// 只校验密码（海外模式）
    pub fn verify_pass(&self, pass: &str) -> bool {
        ct_eq(pass, &self.pass)
    }

    /// 新建会话，返回随机 token
    pub fn create_session(&self) -> String {
        let mut buf = [0u8; 24];
        rand::thread_rng().fill_bytes(&mut buf);
        let mut token = String::with_capacity(48);
        for b in buf.iter() {
            use std::fmt::Write;
            let _ = write!(token, "{:02x}", b);
        }
        let now = Instant::now();
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, t| now.duration_since(*t) < SESSION_TTL);
        guard.insert(token.clone(), now);
        token
    }

    pub fn check(&self, token: &str) -> bool {
        let now = Instant::now();
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        match guard.get(token) {
            Some(t) if now.duration_since(*t) < SESSION_TTL => true,
            Some(_) => {
                guard.remove(token);
                false
            }
            None => false,
        }
    }

    pub fn remove(&self, token: &str) {
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(token);
    }
}

fn ct_eq(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// 从 Cookie 头里取出指定名称的值
pub fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    let prefix = format!("{}=", name);
    for part in raw.split(';') {
        let part = part.trim();
        if let Some(v) = part.strip_prefix(&prefix) {
            let v = v.trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// 当前请求是否已开启海外模式（代理播放）
pub fn overseas_unlocked(app: &AppState, headers: &HeaderMap) -> bool {
    cookie_value(headers, OVERSEAS_COOKIE)
        .map(|t| app.auth.check(&t))
        .unwrap_or(false)
}

fn cookie_token(headers: &HeaderMap) -> Option<String> {
    cookie_value(headers, COOKIE_NAME)
}

fn session_cookie(name: &str, token: &str) -> String {
    format!(
        "{}={}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}",
        name,
        token,
        SESSION_TTL.as_secs()
    )
}

fn expired_cookie(name: &str) -> HeaderValue {
    HeaderValue::from_str(&format!(
        "{}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0",
        name
    ))
    .unwrap_or_else(|_| HeaderValue::from_static("iptv_admin=; Max-Age=0"))
}

/// 登录后跳转目标：只接受后台页面路径，避免被当作开放重定向
pub fn safe_next(raw: Option<&str>) -> String {
    let fallback = "manage.php".to_string();
    let Some(v) = raw else {
        return fallback;
    };
    let v = v.trim();
    if !v.starts_with('/') || v.starts_with("//") || v.contains('\\') {
        return fallback;
    }
    if v.contains(['\r', '\n']) {
        return fallback;
    }
    let path = v.split('?').next().unwrap_or("");
    match path {
        "/manage.php" | "/available.php" | "/deleted.php" | "/proxy.php" | "/tvbox.php" => {
            v.to_string()
        }
        _ => fallback,
    }
}

/* ---------------- 中间件 ---------------- */

/// 未登录时：页面请求跳转到登录页，接口请求返回 401 JSON
pub async fn require_login(State(app): State<AppState>, req: Request, next: Next) -> Response {
    if let Some(token) = cookie_token(req.headers()) {
        if app.auth.check(&token) {
            return next.run(req).await;
        }
    }
    if req.uri().path().starts_with("/manage_api.php") {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::CONTENT_TYPE, "application/json; charset=UTF-8")],
            r#"{"ok":false,"error":"登录已过期，请重新登录","login":true}"#,
        )
            .into_response();
    }
    let target = req
        .uri()
        .path_and_query()
        .map(|v| v.as_str())
        .unwrap_or("/manage.php");
    let mut resp = Redirect::to(&format!(
        "login.php?next={}",
        crate::probe::raw_urlencode(target)
    ))
    .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

/* ---------------- 登录 / 退出 ---------------- */

#[derive(Deserialize)]
pub struct LoginQuery {
    pub err: Option<String>,
    pub next: Option<String>,
}

#[derive(Template)]
#[template(path = "login.html")]
struct LoginPage {
    error: bool,
    next: String,
}

fn render_login(page: LoginPage) -> Response {
    match page.render() {
        Ok(html) => (
            [
                (
                    header::CONTENT_TYPE,
                    "text/html; charset=UTF-8",
                ),
                (header::CACHE_CONTROL, "no-store"),
            ],
            html,
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("模板渲染失败：{}", e),
        )
            .into_response(),
    }
}

pub async fn login_page(State(app): State<AppState>, headers: HeaderMap, Query(q): Query<LoginQuery>) -> Response {
    let next = safe_next(q.next.as_deref());
    // 已登录直接进入目标页面
    if let Some(token) = cookie_token(&headers) {
        if app.auth.check(&token) {
            return Redirect::to(&next).into_response();
        }
    }
    render_login(LoginPage {
        error: q.err.as_deref() == Some("1"),
        next,
    })
}

pub async fn login_submit(State(app): State<AppState>, body: Bytes) -> Response {
    let mut fields: HashMap<String, String> = HashMap::new();
    for (k, v) in m3u::parse_form_bytes(&body) {
        fields.insert(k, v);
    }
    let user = fields.get("user").cloned().unwrap_or_default();
    let pass = fields.get("pass").cloned().unwrap_or_default();
    let next = safe_next(fields.get("next").map(|s| s.as_str()));

    if app.auth.verify(&user, &pass) {
        let token = app.auth.create_session();
        tracing::info!("后台登录成功：{}", user.trim());
        let mut resp = Redirect::to(&next).into_response();
        if let Ok(v) = HeaderValue::from_str(&session_cookie(COOKIE_NAME, &token)) {
            resp.headers_mut().insert(header::SET_COOKIE, v);
        }
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return resp;
    }

    tokio::time::sleep(LOGIN_FAIL_DELAY).await;
    tracing::warn!("后台登录失败：{}", if user.trim().is_empty() { "（空账号）" } else { user.trim() });
    Redirect::to(&format!(
        "login.php?err=1&next={}",
        crate::probe::raw_urlencode(&next)
    ))
    .into_response()
}

pub async fn logout(State(app): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(token) = cookie_token(&headers) {
        app.auth.remove(&token);
    }
    let mut resp = Redirect::to("login.php").into_response();
    resp.headers_mut()
        .insert(header::SET_COOKIE, expired_cookie(COOKIE_NAME));
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

/* ---------------- 海外模式（代理播放解锁） ---------------- */

fn json_response(v: serde_json::Value) -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/json; charset=UTF-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        v.to_string(),
    )
        .into_response()
}

/// GET /overseas.php：当前浏览器是否已开启海外模式
pub async fn overseas_status(State(app): State<AppState>, headers: HeaderMap) -> Response {
    let ready = app
        .db
        .with(|c| Ok(crate::db::proxy_get(c).ready()))
        .unwrap_or(false);
    json_response(serde_json::json!({
        "ok": true,
        "unlocked": overseas_unlocked(&app, &headers),
        "proxy_ready": ready,
    }))
}

/// POST /overseas.php：`pass=…` 解锁；`action=lock` 退出海外模式
pub async fn overseas_toggle(
    State(app): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut fields: HashMap<String, String> = HashMap::new();
    for (k, v) in m3u::parse_form_bytes(&body) {
        fields.insert(k, v);
    }

    if fields.get("action").map(|v| v.as_str()) == Some("lock") {
        if let Some(t) = cookie_value(&headers, OVERSEAS_COOKIE) {
            app.auth.remove(&t);
        }
        let mut resp = json_response(serde_json::json!({"ok": true, "unlocked": false}));
        resp.headers_mut()
            .insert(header::SET_COOKIE, expired_cookie(OVERSEAS_COOKIE));
        return resp;
    }

    let pass = fields.get("pass").cloned().unwrap_or_default();
    if !app.auth.verify_pass(&pass) {
        tokio::time::sleep(LOGIN_FAIL_DELAY).await;
        tracing::warn!("海外模式密码错误");
        return json_response(serde_json::json!({"ok": false, "error": "密码错误"}));
    }

    let token = app.auth.create_session();
    let mut resp = json_response(serde_json::json!({"ok": true, "unlocked": true}));
    if let Ok(v) = HeaderValue::from_str(&session_cookie(OVERSEAS_COOKIE, &token)) {
        resp.headers_mut().insert(header::SET_COOKIE, v);
    }
    resp
}

/// 后台密码：环境变量 → `<root>/data/admin_pass.txt` → 生成随机密码并写文件。
fn load_password(root: &Path) -> String {
    if let Ok(v) = std::env::var("IPTV_ADMIN_PASS") {
        let v = v.trim().to_string();
        if !v.is_empty() {
            return v;
        }
    }
    let path = root.join("data").join("admin_pass.txt");
    if let Ok(s) = std::fs::read_to_string(&path) {
        let s = s.trim().to_string();
        if !s.is_empty() {
            return s;
        }
    }
    let pass: String = rand::thread_rng()
        .sample_iter(&Alphanumeric)
        .take(16)
        .map(char::from)
        .collect();
    match write_password_file(&path, &pass) {
        Ok(()) => tracing::warn!(
            "未设置 IPTV_ADMIN_PASS，已生成随机后台密码并写入 {}",
            path.display()
        ),
        Err(e) => tracing::error!("无法写入后台密码文件 {}：{e}", path.display()),
    }
    pass
}

fn write_password_file(path: &Path, pass: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(pass.as_bytes())?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, pass.as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_accepts_credentials() {
        let auth = Auth::with_credentials("admin", "test-pass");
        assert!(auth.verify("admin", "test-pass"));
        assert!(auth.verify(" admin ", "test-pass"));
        assert!(!auth.verify("admin", "test-pass2"));
        assert!(!auth.verify("Admin", "test-pass"));
        assert!(!auth.verify("", ""));
    }

    #[test]
    fn session_lifecycle() {
        let auth = Auth::with_credentials("admin", "test-pass");
        let token = auth.create_session();
        assert_eq!(token.len(), 48);
        assert!(auth.check(&token));
        assert!(!auth.check("deadbeef"));
        auth.remove(&token);
        assert!(!auth.check(&token));
    }

    #[test]
    fn safe_next_allows_only_admin_pages() {
        assert_eq!(safe_next(Some("/manage.php?msg=x")), "/manage.php?msg=x");
        assert_eq!(safe_next(Some("/available.php")), "/available.php");
        assert_eq!(safe_next(Some("/proxy.php")), "/proxy.php");
        assert_eq!(safe_next(Some("/deleted.php")), "/deleted.php");
        assert_eq!(safe_next(Some("/tvbox.php")), "/tvbox.php");
        assert_eq!(safe_next(Some("https://evil.example/")), "manage.php");
        assert_eq!(safe_next(Some("//evil.example/")), "manage.php");
        assert_eq!(safe_next(Some("/list.php")), "manage.php");
        assert_eq!(safe_next(None), "manage.php");
    }
}
