//! `/manage_api.php` 全部 action（JSON 接口）

use crate::db::{self, ProxyConfig, UrlCheck};
use crate::probe::ProbeResult;
use crate::scan;
use crate::AppState;
use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{header, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{json, Value};
use std::collections::HashMap;

type ApiResult = Result<Value, String>;

pub async fn handle(State(app): State<AppState>, req: Request) -> Response {
    let method = req.method().clone();
    let query = req.uri().query().unwrap_or("").to_string();
    let content_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let body = axum::body::to_bytes(req.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap_or_else(|_| Bytes::new());

    let mut params: HashMap<String, String> = HashMap::new();
    for (k, v) in crate::m3u::parse_form_bytes(query.as_bytes()) {
        params.insert(k, v);
    }
    if method == Method::POST && !content_type.starts_with("multipart/") {
        for (k, v) in crate::m3u::parse_form_bytes(&body) {
            params.insert(k, v);
        }
    }

    let action = params.get("action").cloned().unwrap_or_default();
    let result = dispatch(&app, &action, &method, &params).await;
    match result {
        Ok(v) => json_response(v),
        Err(msg) => json_response(json!({"ok": false, "error": msg})),
    }
}

fn json_response(v: Value) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        v.to_string(),
    )
        .into_response()
}

async fn dispatch(
    app: &AppState,
    action: &str,
    method: &Method,
    p: &HashMap<String, String>,
) -> ApiResult {
    match action {
        "info" => action_info(app, p),
        "check" => action_check(app, p).await,
        "delete" => action_delete(app, method, p),
        "file_proxy" => action_file_proxy(app, method, p),
        "scan_status" => action_scan_status(app),
        "tvbox_status" => action_tvbox_status(app),
        "tvbox_stop" => action_tvbox_stop(app, method),
        "scan_file_result" => action_scan_file_result(app, p),
        "scan_now" => action_scan_now(app, method),
        "scan_schedule_install" => action_scan_schedule_install(app, method),
        "proxy_test" => action_proxy_test(app, method, p).await,
        "available_list" => action_available_list(app),
        "available_add" => action_available_add(app, method, p),
        "available_groups_reorder" => action_available_groups_reorder(app, method, p),
        "available_group_move" => action_available_group_move(app, method, p),
        "available_group_add" => action_available_group_add(app, method, p),
        "available_group_proxy" => action_available_group_proxy(app, method, p),
        "available_delete_url" => action_available_delete_url(app, method, p),
        "available_delete_channel" => action_available_delete_channel(app, method, p),
        "available_delete_group" => action_available_delete_group(app, method, p),
        "available_move" => action_available_move(app, method, p),
        "channel_check" => action_channel_check(app, method, p).await,
        "deleted_list" => action_deleted_list(app),
        "channel_restore" => action_channel_restore(app, method, p),
        "channel_purge" => action_channel_purge(app, method, p),
        "" => Err("缺少操作参数".to_string()),
        _ => Err("未知操作".to_string()),
    }
}

/* ---------------- 工具 ---------------- */

fn need_post(method: &Method) -> Result<(), String> {
    if method == Method::POST {
        Ok(())
    } else {
        Err("请使用 POST".to_string())
    }
}

fn post_str<'a>(p: &'a HashMap<String, String>, key: &str, default: &'a str) -> &'a str {
    p.get(key).map(|s| s.as_str()).unwrap_or(default)
}

fn post_int(p: &HashMap<String, String>, key: &str, default: i64) -> i64 {
    p.get(key)
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(default)
}

fn clean_label(s: &str, fallback: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if matches!(c, '\r' | '\n' | '\t' | ',' | '#') {
                ' '
            } else {
                c
            }
        })
        .collect();
    let mut out = String::with_capacity(cleaned.len());
    let mut prev_space = false;
    for c in cleaned.chars() {
        if c.is_whitespace() {
            if !prev_space {
                out.push(' ');
            }
            prev_space = true;
        } else {
            out.push(c);
            prev_space = false;
        }
    }
    let t = out.trim();
    let t = if t.is_empty() { fallback } else { t };
    t.chars().take(60).collect()
}

fn require_list_file(app: &AppState, rel: &str) -> Result<std::path::PathBuf, String> {
    if rel.trim().is_empty() {
        return Err("缺少文件参数".to_string());
    }
    app.cfg
        .resolve_list_file(rel)
        .ok_or_else(|| "文件不存在".to_string())
}

fn groups_value(app: &AppState) -> Value {
    app.db
        .with(|c| db::list_channels(c, "active"))
        .ok()
        .and_then(|g| serde_json::to_value(g).ok())
        .unwrap_or_else(|| json!([]))
}

fn groups_response(app: &AppState, message: Option<&str>) -> Value {
    let mut v = json!({
        "ok": true,
        "groups": groups_value(app),
        "threshold": app.cfg.slow_ms,
    });
    if let Some(m) = message {
        v["message"] = json!(m);
    }
    v
}

/* ---------------- 待检查文件 ---------------- */

fn action_info(app: &AppState, p: &HashMap<String, String>) -> ApiResult {
    let file = require_list_file(app, post_str(p, "path", ""))?;
    let entries = crate::m3u::read_entries(&file).map_err(|e| format!("读取文件失败：{}", e))?;
    let mut url_count = 0usize;
    for line in &entries {
        let (_, urls) = crate::m3u::parse_entry(line);
        url_count += urls.len();
    }
    let size = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
    let rel = app.cfg.rel_path(&file);
    let use_proxy = app
        .db
        .with(|c| Ok(db::file_meta_use_proxy(c, &rel)))
        .unwrap_or(false);
    Ok(json!({
        "ok": true,
        "lines": entries.len(),
        "urls": url_count,
        "size": size,
        "pending": app.cfg.is_pending(&file),
        "use_proxy": if use_proxy { 1 } else { 0 },
    }))
}

async fn action_check(app: &AppState, p: &HashMap<String, String>) -> ApiResult {
    let file = require_list_file(app, post_str(p, "path", ""))?;
    let entries = crate::m3u::read_entries(&file).map_err(|e| format!("读取文件失败：{}", e))?;
    let total = entries.len();
    let start = post_int(p, "start", 0).clamp(0, total as i64) as usize;
    let count = post_int(p, "count", 2).clamp(1, 5) as usize;
    let end = (start + count).min(total);

    let rel = app.cfg.rel_path(&file);
    let use_proxy = if p.contains_key("use_proxy") {
        post_int(p, "use_proxy", 0) == 1
    } else {
        app.db
            .with(|c| Ok(db::file_meta_use_proxy(c, &rel)))
            .unwrap_or(false)
    };
    let proxy = if use_proxy {
        let cfg = app.db.with(|c| Ok(db::proxy_get(c))).unwrap_or_default();
        if !cfg.ready() {
            return Err(
                "已勾选走代理，但代理服务器尚未配置，请先到「代理设置」页面填写地址和端口"
                    .to_string(),
            );
        }
        Some(cfg)
    } else {
        None
    };

    let (bl_channels, bl_urls) = app.db.with(db::blacklist_lists).unwrap_or_default();
    let name_status = app.db.with(db::name_status_map).unwrap_or_default();

    let mut items: Vec<Value> = Vec::new();
    let mut saved = 0usize;

    for (i, line) in entries.iter().enumerate().take(end).skip(start) {
        let (raw_name, urls) = crate::m3u::parse_entry_parts(line);
        let (name, quality) = crate::m3u::split_quality(&raw_name);
        let save_name = if name.is_empty() {
            "频道".to_string()
        } else {
            name.clone()
        };
        if bl_channels.contains(&save_name) {
            items.push(json!({
                "index": i + 1,
                "name": name,
                "urls": [],
                "total_urls": urls.len(),
                "skipped": true,
                "blacklist": true,
                "reason": "频道已加入黑名单（已删除），跳过检查",
            }));
            continue;
        }
        if name_status.get(&save_name).map(|s| s.as_str()) == Some("deleted") {
            items.push(json!({
                "index": i + 1,
                "name": name,
                "urls": [],
                "total_urls": urls.len(),
                "skipped": true,
                "reason": "频道已在「已删除频道」中，跳过检查",
            }));
            continue;
        }

        let mut candidates: Vec<String> = Vec::new();
        for u in urls.iter().take(10) {
            let u = u.trim();
            if !u.is_empty() && !candidates.iter().any(|x| x == u) {
                candidates.push(u.to_string());
            }
        }
        let known = app
            .db
            .with(|c| db::urls_status_map(c, &candidates))
            .unwrap_or_default();

        let mut results: Vec<ProbeResult> = Vec::new();
        let mut ok_urls: Vec<String> = Vec::new();
        for u in &candidates {
            if bl_urls.contains(u) {
                results.push(ProbeResult {
                    url: u.clone(),
                    ok: true,
                    bl_skip: true,
                    error: "地址已加入黑名单，跳过检查".to_string(),
                    ..Default::default()
                });
                continue;
            }
            if let Some(status) = known.get(u) {
                let is_dead = status == "dead";
                results.push(ProbeResult {
                    url: u.clone(),
                    ok: true,
                    db_skip: true,
                    db_status: Some(status.clone()),
                    error: if is_dead {
                        "地址已标记为删除，跳过检查".to_string()
                    } else {
                        "地址已在数据库中，跳过检查".to_string()
                    },
                    ..Default::default()
                });
                continue;
            }
            let mut r = app
                .prober
                .probe_retry(u, app.cfg.probe_ms, proxy.as_ref())
                .await;
            if r.ok && r.ms.map(|ms| ms as u64 > app.cfg.probe_ms).unwrap_or(false) {
                let ms = r.ms.unwrap_or(0);
                r.slow = true;
                r.timeout = true;
                r.ok = false;
                r.error = format!("延迟 {} ms，超过 {} ms", ms, app.cfg.probe_ms);
            }
            if r.ok {
                ok_urls.push(r.url.clone());
            }
            results.push(r);
        }
        if !ok_urls.is_empty() {
            saved += app
                .db
                .with(|c| db::append_available(c, &save_name, &ok_urls))
                .unwrap_or(0);
        }
        items.push(json!({
            "index": i + 1,
            "name": name,
            "quality": quality,
            "urls": results,
            "total_urls": urls.len(),
        }));
    }

    Ok(json!({
        "ok": true,
        "total": total,
        "start": start,
        "items": items,
        "saved": saved,
        "done": end >= total,
    }))
}

fn action_delete(app: &AppState, method: &Method, p: &HashMap<String, String>) -> ApiResult {
    need_post(method)?;
    let file = require_list_file(app, post_str(p, "path", ""))?;
    if !app.cfg.is_pending(&file) {
        return Err("只允许删除 list/pending 中的文件".to_string());
    }
    std::fs::remove_file(&file).map_err(|_| "删除失败，请检查文件权限".to_string())?;
    let rel = app.cfg.rel_path(&file);
    let _ = app.db.with(|c| db::file_meta_delete(c, &rel));
    Ok(json!({"ok": true}))
}

/// 设置某个待检查文件「检测时走代理」（file_meta），手动检查与每日扫描共用
fn action_file_proxy(app: &AppState, method: &Method, p: &HashMap<String, String>) -> ApiResult {
    need_post(method)?;
    let file = require_list_file(app, post_str(p, "path", ""))?;
    if !app.cfg.is_pending(&file) {
        return Err("只允许设置 list/pending 中的文件".to_string());
    }
    let use_proxy = post_int(p, "use_proxy", 0) == 1;
    if use_proxy {
        let ready = app
            .db
            .with(|c| Ok(db::proxy_get(c).ready()))
            .unwrap_or(false);
        if !ready {
            return Err("代理服务器尚未配置，请先到「代理设置」页面填写地址和端口".to_string());
        }
    }
    let rel = app.cfg.rel_path(&file);
    app.db
        .with(|c| db::file_meta_set_proxy(c, &rel, use_proxy))
        .map_err(|e| e.to_string())?;
    Ok(json!({"ok": true, "use_proxy": if use_proxy { 1 } else { 0 }}))
}

/* ---------------- 每日扫描 ---------------- */

fn action_scan_status(app: &AppState) -> ApiResult {
    let state = scan::read_state(&app.cfg);
    let running = scan::is_running(&state);
    let last = app
        .db
        .with(|c| db::setting_get(c, "scan_last_date"))
        .ok()
        .flatten()
        .unwrap_or_default();
    Ok(json!({
        "ok": true,
        "running": running,
        "state": state,
        "last_date": last,
        "now": scan::now_local(),
    }))
}

fn action_tvbox_status(app: &AppState) -> ApiResult {
    let state = crate::tvbox::read_status(&app.cfg);
    let running = app
        .tvbox_running
        .load(std::sync::atomic::Ordering::SeqCst);
    let last = app
        .db
        .with(|c| db::setting_get(c, "tvbox_scan_last_date"))
        .ok()
        .flatten()
        .unwrap_or_default();
    Ok(json!({
        "ok": true,
        "running": running,
        "state": state,
        "last_date": last,
    }))
}

fn action_tvbox_stop(app: &AppState, method: &Method) -> ApiResult {
    need_post(method)?;
    let stopped = crate::tvbox::request_stop(app);
    Ok(json!({
        "ok": true,
        "stopped": stopped,
        "message": if stopped { "正在停止扫描" } else { "当前没有正在进行的扫描" },
    }))
}

/// 点击待检查文件时返回该文件最近一次每日扫描的逐行明细
fn action_scan_file_result(app: &AppState, p: &HashMap<String, String>) -> ApiResult {
    let file = require_list_file(app, post_str(p, "path", ""))?;
    let rel = app.cfg.rel_path(&file);
    let results = scan::read_results(&app.cfg);
    let result = results
        .get("files")
        .and_then(|f| f.get(&rel))
        .cloned()
        .unwrap_or(Value::Null);
    Ok(json!({
        "ok": true,
        "rel": rel,
        "finished_at": results.get("finished_at").cloned().unwrap_or(Value::Null),
        "result": result,
    }))
}

fn action_scan_now(app: &AppState, method: &Method) -> ApiResult {
    need_post(method)?;
    let started = scan::request_scan(app);
    Ok(json!({
        "ok": true,
        "started": started,
        "running": started || app.scan_running.load(std::sync::atomic::Ordering::SeqCst),
        "message": if started { "已在后台启动扫描" } else { "已有扫描正在运行" },
    }))
}

fn action_scan_schedule_install(app: &AppState, method: &Method) -> ApiResult {
    need_post(method)?;
    if !cfg!(windows) {
        let exe = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "iptv-server".to_string());
        return Ok(json!({
            "ok": false,
            "error": format!("当前系统不是 Windows，请用 cron 每天调用：\"{}\" --if-needed", exe),
        }));
    }
    let exe = std::env::current_exe().map_err(|e| format!("无法定位程序路径：{}", e))?;
    let bat = app.cfg.scan_bat_path();
    let log = app.cfg.data_dir().join("scan_run.log");
    let bat_body = format!(
        "@echo off\r\ncd /d \"{}\"\r\n\"{}\" --if-needed >> \"{}\" 2>&1\r\n",
        app.cfg.root.display(),
        exe.display(),
        log.display()
    );
    if let Some(dir) = bat.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    std::fs::write(&bat, bat_body)
        .map_err(|e| format!("无法写入扫描启动脚本：{}（{}）", bat.display(), e))?;

    let out = std::process::Command::new("schtasks")
        .args([
            "/Create",
            "/F",
            "/SC",
            "DAILY",
            "/ST",
            "04:00",
            "/TN",
            "IPTV-Daily-Scan",
            "/TR",
            &bat.to_string_lossy(),
        ])
        .output()
        .map_err(|e| format!("调用 schtasks 失败：{}", e))?;
    let mut text = String::new();
    text.push_str(&crate::m3u::decode_bytes(&out.stdout));
    text.push_str(&crate::m3u::decode_bytes(&out.stderr));
    if !out.status.success() {
        return Ok(json!({
            "ok": false,
            "error": format!("创建计划任务失败（可能需要管理员权限）：{}", text),
            "bat": "data/scan_run.bat",
        }));
    }
    Ok(json!({
        "ok": true,
        "message": "已创建 Windows 计划任务「IPTV-Daily-Scan」，每天 04:00 自动扫描；当天已扫描过会自动跳过。",
        "detail": text,
    }))
}

/* ---------------- 代理测试 ---------------- */

async fn action_proxy_test(
    app: &AppState,
    method: &Method,
    p: &HashMap<String, String>,
) -> ApiResult {
    need_post(method)?;
    let cfg = ProxyConfig {
        enabled: true,
        proxy_type: if post_str(p, "type", "http") == "socks5" {
            "socks5".to_string()
        } else {
            "http".to_string()
        },
        host: post_str(p, "host", "").trim().to_string(),
        port: post_int(p, "port", 0),
        user: post_str(p, "user", "").to_string(),
        pass: post_str(p, "pass", "").to_string(),
    }
    .normalize();
    if !cfg.ready() {
        return Err("请先填写代理地址和端口".to_string());
    }
    let mut target = post_str(p, "url", "").trim().to_string();
    if target.is_empty() {
        target = "https://www.baidu.com/".to_string();
    }
    if !crate::probe::is_http_url(&target) {
        return Err("测试地址必须以 http:// 或 https:// 开头".to_string());
    }
    let result = app
        .prober
        .probe_retry(&target, app.cfg.proxy_test_ms, Some(&cfg))
        .await;
    Ok(json!({
        "ok": true,
        "url": target,
        "result": result,
        "proxy": cfg.label(),
    }))
}

/* ---------------- 可用频道 ---------------- */

fn action_available_list(app: &AppState) -> ApiResult {
    Ok(json!({
        "ok": true,
        "groups": groups_value(app),
        "threshold": app.cfg.slow_ms,
    }))
}

fn action_available_add(app: &AppState, method: &Method, p: &HashMap<String, String>) -> ApiResult {
    need_post(method)?;
    let group = clean_label(post_str(p, "group", ""), "未分组");
    let name = clean_label(post_str(p, "name", ""), "");
    if name.is_empty() {
        return Err("请输入频道名称".to_string());
    }
    let mut urls: Vec<String> = Vec::new();
    for u in post_str(p, "urls", "").split(['\r', '\n', '#']) {
        let u = u.trim();
        if u.is_empty() {
            continue;
        }
        if !crate::probe::is_http_url(u) {
            return Err(format!("无效地址：{}", u));
        }
        if !urls.iter().any(|x| x == u) {
            urls.push(u.to_string());
        }
    }
    if urls.is_empty() {
        return Err("请至少输入一个播放地址".to_string());
    }
    if urls.len() > 20 {
        return Err("单个频道最多 20 个地址".to_string());
    }
    app.db
        .with(|c| db::add_channel(c, &group, &name, &urls))
        .map_err(|e| e.to_string())?;
    Ok(groups_response(
        app,
        Some(&format!("已保存频道「{}」到分组「{}」", name, group)),
    ))
}

fn action_available_groups_reorder(
    app: &AppState,
    method: &Method,
    p: &HashMap<String, String>,
) -> ApiResult {
    need_post(method)?;
    let mut order: Vec<i64> = Vec::new();
    for v in post_str(p, "order", "").split(',') {
        let v = v.trim();
        if v.is_empty() {
            continue;
        }
        let id: i64 = v.parse().map_err(|_| "参数错误".to_string())?;
        if id < 0 {
            return Err("参数错误".to_string());
        }
        order.push(id);
    }
    if order.is_empty() {
        return Err("参数错误".to_string());
    }
    let ok = app
        .db
        .with(|c| db::reorder_groups(c, &order))
        .unwrap_or(false);
    if !ok {
        return Err("分组顺序无效，请刷新页面后重试".to_string());
    }
    Ok(groups_response(app, Some("已调整分组顺序")))
}

fn action_available_group_move(
    app: &AppState,
    method: &Method,
    p: &HashMap<String, String>,
) -> ApiResult {
    need_post(method)?;
    let group_id = post_int(p, "group_id", 0);
    let dir = post_int(p, "dir", 0);
    if group_id <= 0 || !(dir == -1 || dir == 1) {
        return Err("参数错误".to_string());
    }
    let ok = app
        .db
        .with(|c| db::move_group(c, group_id, dir))
        .unwrap_or(false);
    if !ok {
        return Err("已经到边界或分组不存在".to_string());
    }
    Ok(groups_response(app, Some("已调整分组顺序")))
}

fn action_available_group_add(
    app: &AppState,
    method: &Method,
    p: &HashMap<String, String>,
) -> ApiResult {
    need_post(method)?;
    let name = clean_label(post_str(p, "name", ""), "");
    if name.is_empty() {
        return Err("请输入分组名称".to_string());
    }
    if name == db::DEFAULT_GROUP {
        return Err("「未分组」是保留分组".to_string());
    }
    let created = app.db.with(|c| db::create_group(c, &name)).unwrap_or(false);
    if !created {
        return Err(format!("分组「{}」已存在", name));
    }
    Ok(groups_response(
        app,
        Some(&format!("已添加分组「{}」", name)),
    ))
}

fn action_available_group_proxy(
    app: &AppState,
    method: &Method,
    p: &HashMap<String, String>,
) -> ApiResult {
    need_post(method)?;
    let group_id = post_int(p, "group_id", 0);
    let use_proxy = post_int(p, "use_proxy", 0) == 1;
    if group_id <= 0 {
        return Err("缺少分组".to_string());
    }
    let ok = app
        .db
        .with(|c| db::set_group_proxy(c, group_id, use_proxy))
        .unwrap_or(false);
    if !ok {
        return Err("分组不存在".to_string());
    }
    let proxy_ok = app
        .db
        .with(|c| Ok(db::proxy_get(c).ready()))
        .unwrap_or(false);
    if use_proxy && !proxy_ok {
        let mut v = groups_response(
            app,
            Some("已开启分组代理，但代理服务器尚未配置，请先到「代理设置」页面填写地址和端口"),
        );
        v["warning"] = json!(true);
        return Ok(v);
    }
    Ok(groups_response(
        app,
        Some(if use_proxy {
            "该分组的测速与播放已改为走代理"
        } else {
            "该分组已取消代理，恢复直连"
        }),
    ))
}

fn action_available_delete_url(
    app: &AppState,
    method: &Method,
    p: &HashMap<String, String>,
) -> ApiResult {
    need_post(method)?;
    let url_id = post_int(p, "url_id", 0);
    let ok = app.db.with(|c| db::delete_url(c, url_id)).unwrap_or(false);
    if !ok {
        return Err("地址不存在".to_string());
    }
    Ok(groups_response(app, Some("已删除地址")))
}

fn action_available_delete_channel(
    app: &AppState,
    method: &Method,
    p: &HashMap<String, String>,
) -> ApiResult {
    need_post(method)?;
    let channel_id = post_int(p, "channel_id", 0);
    app.db
        .with(|c| db::delete_channel(c, channel_id))
        .map_err(|e| e.to_string())?;
    Ok(groups_response(app, Some("已删除频道")))
}

fn action_available_delete_group(
    app: &AppState,
    method: &Method,
    p: &HashMap<String, String>,
) -> ApiResult {
    need_post(method)?;
    let group_id = post_int(p, "group_id", 0);
    if group_id <= 0 {
        return Err("缺少分组".to_string());
    }
    app.db
        .with(|c| db::delete_group(c, group_id))
        .map_err(|e| e.to_string())?;
    Ok(groups_response(app, Some("已删除分组")))
}

fn action_available_move(
    app: &AppState,
    method: &Method,
    p: &HashMap<String, String>,
) -> ApiResult {
    need_post(method)?;
    let channel_id = post_int(p, "channel_id", 0);
    let to = clean_label(post_str(p, "to", ""), "未分组");
    let ok = app
        .db
        .with(|c| db::move_channel(c, channel_id, &to))
        .unwrap_or(false);
    if !ok {
        return Err("频道不存在".to_string());
    }
    Ok(groups_response(
        app,
        Some(&format!("已移动到分组「{}」", to)),
    ))
}

async fn action_channel_check(
    app: &AppState,
    method: &Method,
    p: &HashMap<String, String>,
) -> ApiResult {
    need_post(method)?;
    let channel_id = post_int(p, "channel_id", 0);
    let url_rows = app
        .db
        .with(|c| db::get_channel_urls(c, channel_id))
        .unwrap_or_default();
    if url_rows.is_empty() {
        return Err("频道不存在".to_string());
    }
    let via_proxy = app
        .db
        .with(|c| Ok(db::channel_uses_proxy(c, channel_id)))
        .unwrap_or(false);
    let proxy = if via_proxy {
        let cfg = app.db.with(|c| Ok(db::proxy_get(c))).unwrap_or_default();
        if !cfg.ready() {
            return Err(
                "该频道所在分组已勾选代理，但代理服务器尚未配置，请先到「代理设置」页面填写地址和端口"
                    .to_string(),
            );
        }
        Some(cfg)
    } else {
        None
    };

    let mut results: Vec<ProbeResult> = Vec::new();
    let mut checks: Vec<UrlCheck> = Vec::new();
    for row in url_rows.iter().take(10) {
        let r = app.prober.probe_retry(&row.url, 0, proxy.as_ref()).await;
        checks.push(UrlCheck {
            url: row.url.clone(),
            ok: r.ok,
            ms: r.ms,
        });
        results.push(r);
    }

    let outcome = app
        .db
        .with(|c| db::apply_check(c, channel_id, &checks))
        .map_err(|e| e.to_string())?;
    let channel = app
        .db
        .with(|c| db::get_channel(c, channel_id))
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "频道不存在".to_string())?;
    let restorable = outcome.restorable;

    let mut chv = serde_json::to_value(&channel).unwrap_or_else(|_| json!({}));
    chv["restorable"] = json!(restorable);

    Ok(json!({
        "ok": true,
        "channel": chv,
        "urls": results,
        "threshold": app.cfg.slow_ms,
        "via_proxy": via_proxy,
    }))
}

/* ---------------- 已删除频道 ---------------- */

fn action_deleted_list(app: &AppState) -> ApiResult {
    let channels = app
        .db
        .with(db::list_deleted)
        .ok()
        .and_then(|v| serde_json::to_value(v).ok())
        .unwrap_or_else(|| json!([]));
    Ok(json!({
        "ok": true,
        "channels": channels,
        "threshold": app.cfg.slow_ms,
    }))
}

fn action_channel_restore(
    app: &AppState,
    method: &Method,
    p: &HashMap<String, String>,
) -> ApiResult {
    need_post(method)?;
    let channel_id = post_int(p, "channel_id", 0);
    let ok = app
        .db
        .with(|c| db::restore_channel(c, channel_id))
        .unwrap_or(false);
    if !ok {
        return Err("频道不存在".to_string());
    }
    Ok(json!({"ok": true, "message": "频道已恢复"}))
}

fn action_channel_purge(app: &AppState, method: &Method, p: &HashMap<String, String>) -> ApiResult {
    need_post(method)?;
    let channel_id = post_int(p, "channel_id", 0);
    app.db
        .with(|c| db::purge_channel(c, channel_id))
        .map_err(|e| e.to_string())?;
    Ok(json!({"ok": true, "message": "频道已彻底删除"}))
}
