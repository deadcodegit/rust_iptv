//! 页面渲染（askama）与文件上传

use crate::config::Config;
use crate::db::{self, ProxyConfig};
use crate::scan;
use crate::AppState;
use askama::Template;
use axum::extract::{Multipart, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Serialize)]
struct IndexChannel {
    name: String,
    group: String,
    proxy: bool,
    urls: Vec<String>,
}

#[derive(Template)]
#[template(path = "index.html")]
struct IndexPage {
    channels_json: String,
    channel_count: usize,
    channels_empty: bool,
    has_local_hls: bool,
    has_local_art: bool,
    has_local_mpegts: bool,
    proxy_ready: bool,
}

#[derive(Serialize, Clone)]
pub struct FileOpt {
    pub path: String,
    pub name: String,
    pub size: String,
}

#[derive(Template)]
#[template(path = "manage.html")]
struct ManagePage {
    has_notice: bool,
    notice_err: bool,
    notice: String,
    proxy_ready: bool,
    proxy_disabled: bool,
    proxy_desc: String,
    pending_files: Vec<FileOpt>,
    has_pending: bool,
    list_files: Vec<FileOpt>,
    has_list: bool,
    proxy_default_checked: bool,
    probe_ms: u64,
    fast_ms: i64,
    available_count: i64,
    pending_json: String,
    initial_scan_json: String,
    scan_last_date_json: String,
}

#[derive(Template)]
#[template(path = "available.html")]
struct AvailablePage {
    threshold: i64,
}

#[derive(Template)]
#[template(path = "deleted.html")]
struct DeletedPage {
    threshold: i64,
}

#[derive(Template)]
#[template(path = "proxy.html")]
struct ProxyPage {
    has_notice: bool,
    notice_err: bool,
    notice: String,
    ready: bool,
    enabled: bool,
    proxy_type: String,
    port_value: String,
    host: String,
    user: String,
    pass: String,
    current: String,
    probe_ms: u64,
}

/// 渲染结果统一为 500 文本
fn render<T: Template>(t: T) -> Response {
    match t.render() {
        Ok(html) => (
            [(axum::http::header::CONTENT_TYPE, "text/html; charset=UTF-8")],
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

fn json_for_script<T: Serialize>(v: &T) -> String {
    let raw = serde_json::to_string(v).unwrap_or_else(|_| "null".to_string());
    raw.replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\'', "\\u0027")
}

fn format_bytes(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1048576.0 {
        format!("{:.2} MB", b / 1048576.0)
    } else if b >= 1024.0 {
        format!("{:.1} KB", b / 1024.0)
    } else {
        format!("{} B", bytes)
    }
}

/* ---------------- 首页 ---------------- */

pub async fn index(State(app): State<AppState>) -> Response {
    let groups = app
        .db
        .with(|c| db::list_channels(c, "active"))
        .unwrap_or_default();
    let mut list: Vec<IndexChannel> = Vec::new();
    for g in groups {
        for ch in g.channels {
            let urls: Vec<String> = ch
                .urls
                .iter()
                .filter(|u| u.status == "active" && !u.url.is_empty())
                .map(|u| u.url.clone())
                .collect();
            if urls.is_empty() {
                continue;
            }
            list.push(IndexChannel {
                name: ch.name,
                group: g.name.clone(),
                proxy: g.use_proxy == 1,
                urls,
            });
        }
    }
    let count = list.len();
    let proxy_ready = app
        .db
        .with(|c| Ok(db::proxy_get(c).ready()))
        .unwrap_or(false);
    render(IndexPage {
        channels_json: json_for_script(&list),
        channel_count: count,
        channels_empty: count == 0,
        has_local_hls: app.cfg.assets_dir().join("hls.min.js").is_file(),
        has_local_art: app.cfg.assets_dir().join("artplayer.min.js").is_file(),
        has_local_mpegts: app.cfg.assets_dir().join("mpegts.min.js").is_file(),
        proxy_ready,
    })
}

/* ---------------- 列表管理 ---------------- */

#[derive(Deserialize)]
pub struct NoticeQuery {
    pub msg: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
}

fn file_options(cfg: &Config, dir: &PathBuf, exclude: &str) -> Vec<FileOpt> {
    let mut files: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for entry in rd.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if path.file_name().map(|n| n == exclude).unwrap_or(false) {
                continue;
            }
            files.push(path);
        }
    }
    files.sort_by(|a, b| {
        let an = a.file_name().map(|s| s.to_string_lossy().to_lowercase());
        let bn = b.file_name().map(|s| s.to_string_lossy().to_lowercase());
        an.cmp(&bn)
    });
    files
        .into_iter()
        .map(|p| FileOpt {
            path: cfg.rel_path(&p),
            name: p
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default(),
            size: format_bytes(std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0)),
        })
        .collect()
}

pub async fn manage(State(app): State<AppState>, Query(q): Query<NoticeQuery>) -> Response {
    let notice = q.msg.unwrap_or_default();
    let has_notice = !notice.is_empty();
    let notice_err = has_notice && q.kind.as_deref() == Some("err");

    let pending_files = file_options(&app.cfg, &app.cfg.pending_dir(), "");
    let list_files = file_options(&app.cfg, &app.cfg.list_dir(), "available.txt");

    let available_count = app.db.with(db::active_channel_count).unwrap_or(0);
    let proxy = app.db.with(|c| Ok(db::proxy_get(c))).unwrap_or_default();
    let proxy_ready = proxy.ready();
    let proxy_desc = proxy.label();

    let pending_json: Vec<Value> = pending_files
        .iter()
        .map(|f| {
            let use_proxy = app
                .db
                .with(|c| Ok(db::file_meta_use_proxy(c, &f.path)))
                .unwrap_or(false);
            json!({
                "path": f.path,
                "name": f.name,
                "size": std::fs::metadata(app.cfg.root.join(&f.path)).map(|m| m.len()).unwrap_or(0),
                "use_proxy": if use_proxy { 1 } else { 0 },
            })
        })
        .collect();

    let initial_scan = scan::read_state(&app.cfg);
    let last_date = app
        .db
        .with(|c| db::setting_get(c, "scan_last_date"))
        .ok()
        .flatten()
        .unwrap_or_default();

    render(ManagePage {
        has_notice,
        notice_err,
        notice,
        proxy_ready,
        proxy_disabled: !proxy_ready,
        proxy_desc,
        has_pending: !pending_files.is_empty(),
        pending_json: json_for_script(&pending_json),
        pending_files,
        has_list: !list_files.is_empty(),
        list_files,
        proxy_default_checked: proxy_ready && proxy.enabled,
        probe_ms: app.cfg.probe_ms,
        fast_ms: app.cfg.slow_ms,
        available_count,
        initial_scan_json: json_for_script(&initial_scan),
        scan_last_date_json: json_for_script(&last_date),
    })
}

pub async fn upload(State(app): State<AppState>, mut multipart: Multipart) -> Response {
    let mut file_bytes: Option<(String, Vec<u8>)> = None;
    let mut use_proxy = false;

    loop {
        let field = match multipart.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                return redirect_manage(&format!("上传失败：{}", e), true);
            }
        };
        let name = field.name().unwrap_or("").to_string();
        if name == "use_proxy" {
            use_proxy = field.text().await.map(|t| t == "1").unwrap_or(false);
            continue;
        }
        if name == "file" {
            let filename = field.file_name().unwrap_or("upload.txt").to_string();
            match field.bytes().await {
                Ok(b) => file_bytes = Some((filename, b.to_vec())),
                Err(e) => return redirect_manage(&format!("上传失败：{}", e), true),
            }
        }
    }

    let Some((filename, bytes)) = file_bytes else {
        return redirect_manage("没有选择文件", true);
    };
    if bytes.is_empty() {
        return redirect_manage("文件为空", true);
    }
    if bytes.len() > 5 * 1024 * 1024 {
        return redirect_manage("文件超过 5 MB 限制", true);
    }
    let ext = std::path::Path::new(&filename)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if !matches!(ext.as_str(), "txt" | "m3u" | "m3u8") {
        return redirect_manage("仅支持 .txt / .m3u / .m3u8 文件", true);
    }
    let prepared = match crate::m3u::prepare_upload(&bytes, &filename) {
        Ok(p) => p,
        Err(e) => return redirect_manage(&e, true),
    };

    let dir = app.cfg.pending_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        return redirect_manage("创建 pending 目录失败", true);
    }
    let base = std::path::Path::new(&filename)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let base = sanitize_name(&base);
    let mut target = dir.join(format!("{}.txt", base));
    if target.exists() {
        target = dir.join(format!(
            "{}_{}.txt",
            base,
            chrono::Local::now().format("%Y%m%d%H%M%S")
        ));
    }
    if let Err(e) = std::fs::write(&target, prepared.content.as_bytes()) {
        return redirect_manage(&format!("保存文件失败：{}", e), true);
    }
    let rel = app.cfg.rel_path(&target);
    let _ = app.db.with(|c| db::file_meta_set_proxy(c, &rel, use_proxy));

    let shown = target
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    redirect_manage(&format!("已上传 {}（{} 行）", shown, prepared.lines), false)
}

fn sanitize_name(base: &str) -> String {
    let mut out = String::with_capacity(base.len());
    for c in base.chars() {
        if matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || (c as u32) < 0x20 {
            out.push('_');
        } else {
            out.push(c);
        }
    }
    let out = out.trim().to_string();
    let out = if out.is_empty() {
        "upload".to_string()
    } else {
        out
    };
    out.chars().take(80).collect()
}

fn redirect_manage(msg: &str, err: bool) -> Response {
    Redirect::to(&format!(
        "manage.php?msg={}&type={}",
        crate::probe::raw_urlencode(msg),
        if err { "err" } else { "ok" }
    ))
    .into_response()
}

/* ---------------- 可用频道 / 已删除 ---------------- */

pub async fn available(State(app): State<AppState>) -> Response {
    render(AvailablePage {
        threshold: app.cfg.slow_ms,
    })
}

pub async fn deleted(State(app): State<AppState>) -> Response {
    render(DeletedPage {
        threshold: app.cfg.slow_ms,
    })
}

/* ---------------- 代理设置 ---------------- */

pub async fn proxy_page(State(app): State<AppState>, Query(q): Query<NoticeQuery>) -> Response {
    let cfg = app.db.with(|c| Ok(db::proxy_get(c))).unwrap_or_default();
    let notice = q.msg.unwrap_or_default();
    let has_notice = !notice.is_empty();
    render(ProxyPage {
        has_notice,
        notice_err: has_notice && q.kind.as_deref() == Some("err"),
        notice,
        ready: cfg.ready(),
        enabled: cfg.enabled,
        proxy_type: cfg.proxy_type.clone(),
        port_value: if cfg.port > 0 {
            cfg.port.to_string()
        } else {
            String::new()
        },
        host: cfg.host.clone(),
        user: cfg.user.clone(),
        pass: cfg.pass.clone(),
        current: cfg.label(),
        probe_ms: app.cfg.probe_ms,
    })
}

pub async fn proxy_save(State(app): State<AppState>, body: axum::body::Bytes) -> Response {
    let mut fields: HashMap<String, String> = HashMap::new();
    for (k, v) in crate::m3u::parse_form_bytes(&body) {
        fields.insert(k, v);
    }
    let cfg = ProxyConfig {
        enabled: fields.get("enabled").map(|v| v == "1").unwrap_or(false),
        proxy_type: if fields.get("type").map(|v| v.as_str()) == Some("socks5") {
            "socks5".to_string()
        } else {
            "http".to_string()
        },
        host: fields.get("host").cloned().unwrap_or_default(),
        port: fields
            .get("port")
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0),
        user: fields.get("user").cloned().unwrap_or_default(),
        pass: fields.get("pass").cloned().unwrap_or_default(),
    };
    let saved = app.db.with(|c| db::proxy_save(c, &cfg)).unwrap_or_default();
    let msg = if saved.ready() {
        format!("已保存代理设置：{}", saved.label())
    } else {
        "已保存代理设置（尚未填写地址或端口，代理不可用）".to_string()
    };
    Redirect::to(&format!(
        "proxy.php?msg={}&type=ok",
        crate::probe::raw_urlencode(&msg)
    ))
    .into_response()
}
