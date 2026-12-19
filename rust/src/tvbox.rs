//! TVBox 源管理：每天 8 点抓取已保存的源地址，解析单仓 / 多仓配置，汇总可用源列表

use crate::db;
use crate::probe::Prober;
use crate::AppState;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const FETCH_TIMEOUT_MS: u64 = 10000;
const MAX_BODY: usize = 4 * 1024 * 1024;
/// 递归解析子源总数上限
const MAX_SUBS: usize = 200;
/// 多仓子源递归解析层数（源自身为第 0 层，最多向下解析三层子源）
const MAX_DEPTH: u32 = 3;
const WORKERS: usize = 8;
const PROBE_WORKERS: usize = 16;
const RESOURCE_PROBE_MS: u64 = 6000;
const LAST_DATE_KEY: &str = "tvbox_scan_last_date";

fn status_path(cfg: &crate::config::Config) -> std::path::PathBuf {
    cfg.data_dir().join("tvbox_status.json")
}

pub fn read_status(cfg: &crate::config::Config) -> Value {
    let mut out = json!({
        "running": false,
        "total": 0,
        "done": 0,
        "ok": 0,
        "fail": 0,
        "found": 0,
        "current": "",
        "current_done": 0,
        "current_total": 0,
        "items": {},
        "stopped": false,
        "started_at": Value::Null,
        "finished_at": Value::Null,
    });
    if let Ok(raw) = std::fs::read_to_string(status_path(cfg)) {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&raw) {
            for (k, v) in obj {
                out[k] = v;
            }
        }
    }
    out
}

fn write_status(cfg: &crate::config::Config, state: &Value) {
    let path = status_path(cfg);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, state.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

#[allow(clippy::too_many_arguments)]
fn progress_json(
    total: usize,
    done: usize,
    ok: usize,
    fail: usize,
    found: usize,
    current: &str,
    current_done: usize,
    current_total: usize,
    started_at: &str,
    finished_at: Option<&str>,
    items: &serde_json::Map<String, Value>,
    stopped: bool,
) -> Value {
    json!({
        "running": finished_at.is_none(),
        "total": total,
        "done": done,
        "ok": ok,
        "fail": fail,
        "found": found,
        "current": current,
        "current_done": current_done,
        "current_total": current_total,
        "items": Value::Object(items.clone()),
        "stopped": stopped,
        "started_at": started_at,
        "finished_at": finished_at,
    })
}

async fn wait_stop(stop: &AtomicBool) {
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

pub fn request_stop(app: &AppState) -> bool {
    if !app.tvbox_running.load(Ordering::SeqCst) {
        return false;
    }
    app.tvbox_stop.store(true, Ordering::SeqCst);
    true
}

type FetchResult = Result<(Value, i64, u16), (String, u16)>;

enum Parsed {
    Config { items: usize },
    Multi(Vec<(String, String)>),
    Unknown(String),
}

/// 源地址带 GitHub 加速前缀时提取原始 GitHub 地址（如 ghproxy 形式）
fn github_origin(url: &str) -> Option<String> {
    for marker in [
        "https://github.com/",
        "http://github.com/",
        "https://raw.githubusercontent.com/",
        "http://raw.githubusercontent.com/",
    ] {
        if let Some(idx) = url.find(marker) {
            if idx > 0 {
                return Some(url[idx..].to_string());
            }
        }
    }
    None
}

/// 去掉 JSON 字符串之外的 // 与 /* */ 注释
fn strip_json_comments(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    let mut in_string = false;
    while i < chars.len() {
        let c = chars[i];
        if in_string {
            out.push(c);
            if c == '\\' && i + 1 < chars.len() {
                out.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if c == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if c == '"' {
            in_string = true;
            out.push(c);
            i += 1;
        } else if c == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            i += 2;
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(chars.len());
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

/// 去掉对象/数组结尾多余的逗号
fn strip_trailing_commas(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    let mut in_string = false;
    while i < chars.len() {
        let c = chars[i];
        if in_string {
            out.push(c);
            if c == '\\' && i + 1 < chars.len() {
                out.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if c == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if c == '"' {
            in_string = true;
            out.push(c);
            i += 1;
            continue;
        }
        if c == ',' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j < chars.len() && (chars[j] == '}' || chars[j] == ']') {
                i += 1;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

fn sanitize_json(raw: &str) -> String {
    strip_trailing_commas(&strip_json_comments(raw))
}

/// 兼容带注释、尾逗号的非标准 JSON；标准 JSON 直接解析
fn parse_json_tolerant(raw: &str) -> Result<Value, serde_json::Error> {
    match serde_json::from_str(raw) {
        Ok(v) => Ok(v),
        Err(_) => serde_json::from_str(&sanitize_json(raw)),
    }
}

fn brief(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        return "连接超时".to_string();
    }
    if e.is_connect() {
        return "无法连接".to_string();
    }
    if e.is_body() || e.is_decode() {
        return "读取响应失败".to_string();
    }
    "连接错误".to_string()
}

async fn fetch_once(client: &reqwest::Client, url: &str) -> FetchResult {
    if !crate::probe::is_http_url(url) {
        return Err(("不支持的协议".to_string(), 0));
    }
    let start = Instant::now();
    let fut = async {
        let resp = client
            .get(url)
            .send()
            .await
            .map_err(|e| (brief(&e), 0u16))?;
        let code = resp.status().as_u16();
        if !(200..400).contains(&code) {
            return Err((format!("HTTP {}", code), code));
        }
        let mut stream = resp.bytes_stream();
        let mut buf: Vec<u8> = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| (brief(&e), code))?;
            buf.extend_from_slice(&chunk);
            if buf.len() > MAX_BODY {
                return Err(("内容超过 4 MB".to_string(), code));
            }
        }
        let text = String::from_utf8_lossy(&buf);
        let text = text.trim_start_matches('\u{feff}');
        let value: Value = parse_json_tolerant(text)
            .map_err(|e| (format!("不是有效的 JSON：{}", e), code))?;
        Ok((value, code))
    };
    match tokio::time::timeout(Duration::from_millis(FETCH_TIMEOUT_MS), fut).await {
        Err(_) => Err((format!("超过 {} ms 未响应", FETCH_TIMEOUT_MS), 0)),
        Ok(Ok((v, code))) => Ok((v, start.elapsed().as_millis() as i64, code)),
        Ok(Err(e)) => Err(e),
    }
}

/// 加速地址请求失败时，改用原始 GitHub 地址通过代理重试
async fn fetch_json(
    client: &reqwest::Client,
    proxy_client: Option<&reqwest::Client>,
    url: &str,
) -> FetchResult {
    match fetch_once(client, url).await {
        Ok(v) => Ok(v),
        Err(first) => {
            if let (Some(origin), Some(pc)) = (github_origin(url), proxy_client) {
                if let Ok(v) = fetch_once(pc, &origin).await {
                    return Ok(v);
                }
            }
            Err(first)
        }
    }
}

fn resolve_url(base: &str, raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if crate::probe::is_http_url(raw) {
        return Some(raw.to_string());
    }
    let joined = url::Url::parse(base).ok()?.join(raw).ok()?.to_string();
    crate::probe::is_http_url(&joined).then_some(joined)
}

fn multi_from(arr: &[Value], base: &str) -> Parsed {
    let mut out = Vec::new();
    for (i, item) in arr.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(raw) = obj.get("url").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(u) = resolve_url(base, raw) else {
            continue;
        };
        let name = obj
            .get("name")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("源{}", i + 1));
        out.push((name, u));
        if out.len() >= MAX_SUBS {
            break;
        }
    }
    if out.is_empty() {
        Parsed::Unknown("多仓列表中没有子源地址".to_string())
    } else {
        Parsed::Multi(out)
    }
}

fn parse_tvbox(v: &Value, base: &str) -> Parsed {
    match v {
        Value::Array(arr) => multi_from(arr, base),
        Value::Object(obj) => {
            let sites = obj
                .get("sites")
                .and_then(|x| x.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            let lives = obj
                .get("lives")
                .and_then(|x| x.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            if sites > 0 || lives > 0 {
                return Parsed::Config {
                    items: sites + lives,
                };
            }
            if let Some(urls) = obj.get("urls").and_then(|x| x.as_array()) {
                return multi_from(urls, base);
            }
            Parsed::Unknown("不是 TVBox 配置（缺少 sites / lives / urls）".to_string())
        }
        _ => Parsed::Unknown("不是 TVBox 配置".to_string()),
    }
}

fn clean_name(name: &str, url: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let trimmed = cleaned.trim();
    let s = if trimmed.is_empty() {
        url::Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_string()))
            .unwrap_or_else(|| "源".to_string())
    } else {
        trimmed.to_string()
    };
    s.chars().take(80).collect()
}

fn site_target(v: &Value) -> Option<String> {
    let obj = v.as_object()?;
    for key in ["api", "ext"] {
        if let Some(raw) = obj.get(key).and_then(|x| x.as_str()) {
            let s = raw.trim();
            if crate::probe::is_http_url(s)
                && !s.contains('{')
                && !s.contains('}')
                && !s.contains(' ')
                && !s.contains('\n')
            {
                return Some(s.to_string());
            }
        }
    }
    None
}

fn live_target(v: &Value) -> Option<String> {
    let raw = v.as_object()?.get("url")?.as_str()?.trim();
    let first = raw
        .split(['#', '\n', '\r'])
        .map(str::trim)
        .find(|s| !s.is_empty())?;
    (crate::probe::is_http_url(first) && !first.contains('{') && !first.contains('}'))
        .then(|| first.to_string())
}

struct FilteredConfig {
    value: Value,
    total: usize,
    ok: usize,
}

async fn filter_array(
    prober: &Prober,
    items: &[Value],
    target: fn(&Value) -> Option<String>,
    stop: &AtomicBool,
) -> Option<(Vec<Value>, usize)> {
    let targets: Vec<Option<String>> = items.iter().map(target).collect();
    let urls: HashSet<String> = targets.iter().flatten().cloned().collect();
    let mut results: HashMap<String, bool> = HashMap::new();
    if !urls.is_empty() {
        let mut stream = futures_util::stream::iter(urls.into_iter().map(|u| async move {
            let ok = prober.probe_retry(&u, RESOURCE_PROBE_MS, None).await.ok;
            (u, ok)
        }))
        .buffer_unordered(PROBE_WORKERS);
        loop {
            let next = tokio::select! {
                v = stream.next() => v,
                _ = wait_stop(stop) => return None,
            };
            match next {
                Some((u, ok)) => {
                    results.insert(u, ok);
                }
                None => break,
            }
        }
    }
    if stop.load(Ordering::SeqCst) {
        return None;
    }
    let mut kept = Vec::new();
    let mut ok_count = 0usize;
    for (item, target) in items.iter().zip(targets) {
        match target {
            /* 没有可探测地址的资源（如依赖 spider 的站点）无法判定，保留 */
            None => {
                kept.push(item.clone());
                ok_count += 1;
            }
            Some(u) => {
                if results.get(&u).copied().unwrap_or(false) {
                    kept.push(item.clone());
                    ok_count += 1;
                }
            }
        }
    }
    Some((kept, ok_count))
}

/// 探测单仓配置下 sites / lives 的资源地址，返回删掉不可用资源后的配置
async fn filter_config(prober: &Prober, val: &Value, stop: &AtomicBool) -> Option<FilteredConfig> {
    let sites = val.get("sites").and_then(|v| v.as_array()).cloned();
    let lives = val.get("lives").and_then(|v| v.as_array()).cloned();
    let mut sites_kept = None;
    let mut lives_kept = None;
    let mut total = 0usize;
    let mut ok = 0usize;
    if let Some(arr) = sites {
        total += arr.len();
        let (kept, kept_ok) = filter_array(prober, &arr, site_target, stop).await?;
        ok += kept_ok;
        sites_kept = Some(kept);
    }
    if let Some(arr) = lives {
        total += arr.len();
        let (kept, kept_ok) = filter_array(prober, &arr, live_target, stop).await?;
        ok += kept_ok;
        lives_kept = Some(kept);
    }
    let mut out = val.clone();
    if let Some(obj) = out.as_object_mut() {
        if let Some(kept) = sites_kept {
            obj.insert("sites".to_string(), Value::Array(kept));
        }
        if let Some(kept) = lives_kept {
            obj.insert("lives".to_string(), Value::Array(kept));
        }
    }
    Some(FilteredConfig {
        value: out,
        total,
        ok,
    })
}

/// 扫描单个源地址，返回 (状态, 延迟, HTTP 状态码, 说明, 可用源条目)
pub async fn scan_source<F: FnMut(usize, usize, usize)>(
    client: &reqwest::Client,
    proxy_client: Option<&reqwest::Client>,
    prober: &Prober,
    stop: &AtomicBool,
    src: &db::TvboxSource,
    mut progress: F,
) -> (String, Option<i64>, i64, String, Vec<db::TvboxNewEntry>) {
    let base_name = if src.name.trim().is_empty() {
        clean_name("", &src.url)
    } else {
        src.name.trim().to_string()
    };
    let stopped_result = |root_latency: Option<i64>, root_code: u16| {
        (
            "stopped".to_string(),
            root_latency,
            root_code as i64,
            "扫描已停止".to_string(),
            Vec::new(),
        )
    };
    let mut queue: Vec<(String, String, u32)> = vec![(src.url.clone(), base_name.clone(), 0)];
    let mut visited: HashSet<String> = HashSet::new();
    visited.insert(src.url.clone());
    let mut entries: Vec<db::TvboxNewEntry> = Vec::new();
    let mut root_latency: Option<i64> = None;
    let mut root_code: u16 = 0;
    let mut root_err: Option<String> = None;
    let mut root_note = String::new();
    let mut sub_seen = 0usize;
    let mut sub_queued = 0usize;
    let mut root_done = false;

    while !queue.is_empty() {
        if stop.load(Ordering::SeqCst) {
            return stopped_result(root_latency, root_code);
        }
        let batch = std::mem::take(&mut queue);
        let mut fetch_stream =
            futures_util::stream::iter(batch.into_iter().map(|(url, name, depth)| {
                let client = client.clone();
                let proxy = proxy_client.cloned();
                async move {
                    let r = fetch_json(&client, proxy.as_ref(), &url).await;
                    (url, name, depth, r)
                }
            }))
            .buffer_unordered(WORKERS);
        let mut results: Vec<(String, String, u32, FetchResult)> = Vec::new();
        loop {
            let next = tokio::select! {
                v = fetch_stream.next() => v,
                _ = wait_stop(stop) => return stopped_result(root_latency, root_code),
            };
            match next {
                Some(r) => results.push(r),
                None => break,
            }
        }
        if stop.load(Ordering::SeqCst) {
            return stopped_result(root_latency, root_code);
        }

        for (url, name, depth, r) in results {
            if depth > 0 {
                sub_seen += 1;
            } else {
                root_done = true;
            }
            match r {
                Err((msg, code)) => {
                    if depth == 0 {
                        root_err = Some(msg);
                        root_code = code;
                    }
                }
                Ok((val, ms, code)) => match parse_tvbox(&val, &url) {
                    Parsed::Config { items } => {
                        let Some(filtered) = filter_config(prober, &val, stop).await else {
                            return stopped_result(root_latency, root_code);
                        };
                        if depth == 0 {
                            root_latency = Some(ms);
                            root_code = code;
                            root_note = format!(
                                "单仓配置资源 {}/{} 可用（共 {} 个配置项）",
                                filtered.ok, filtered.total, items
                            );
                        }
                        /* 源下没有资源或资源全部不可用：判定为不可用，跳过该配置 */
                        if filtered.total == 0 || filtered.ok == 0 {
                            continue;
                        }
                        let nm = if depth == 0 {
                            base_name.clone()
                        } else {
                            clean_name(&name, &url)
                        };
                        let config_json = serde_json::to_string(&filtered.value).ok();
                        entries.push(db::TvboxNewEntry {
                            name: nm,
                            url: url.clone(),
                            latency: Some(ms),
                            config_json,
                            total_resources: filtered.total as i64,
                            ok_resources: filtered.ok as i64,
                        });
                    }
                    Parsed::Multi(subs) => {
                        if depth == 0 {
                            root_latency = Some(ms);
                            root_code = code;
                            root_note = format!("多仓（{} 个子源链接）", subs.len());
                        }
                        if depth < MAX_DEPTH {
                            for (sname, surl) in subs {
                                if sub_queued >= MAX_SUBS {
                                    break;
                                }
                                if visited.insert(surl.clone()) {
                                    sub_queued += 1;
                                    queue.push((surl, sname, depth + 1));
                                }
                            }
                        }
                    }
                    Parsed::Unknown(msg) => {
                        if depth == 0 {
                            root_err = Some(msg);
                            root_code = code;
                        }
                    }
                },
            }
        }
        progress(
            root_done as usize + sub_seen,
            1 + sub_queued,
            entries.len(),
        );
    }

    entries.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.url.cmp(&b.url)));

    if root_err.is_some() && entries.is_empty() {
        return (
            "fail".to_string(),
            root_latency,
            root_code as i64,
            root_err.unwrap_or_default(),
            entries,
        );
    }
    let mut note = root_note;
    if sub_seen > 0 {
        note.push_str(&format!("，子源 {} 个，可用 {}", sub_seen, entries.len()));
    }
    if entries.is_empty() {
        return ("fail".to_string(), root_latency, root_code as i64, note, entries);
    }
    (
        "ok".to_string(),
        root_latency,
        root_code as i64,
        note,
        entries,
    )
}

pub async fn run_scan(app: AppState, if_needed: bool) {
    if if_needed {
        let last = app
            .db
            .with(|c| db::setting_get(c, LAST_DATE_KEY))
            .ok()
            .flatten()
            .unwrap_or_default();
        if last == crate::scan::today() {
            app.tvbox_running.store(false, Ordering::SeqCst);
            return;
        }
    }
    let sources = app.db.with(db::tvbox_sources_list).unwrap_or_default();
    let proxy = app.db.with(|c| Ok(db::proxy_get(c))).unwrap_or_default();
    let proxy_client = if proxy.ready() {
        Some(app.stream_client_for(Some(&proxy)))
    } else {
        None
    };
    let total = sources.len();
    let started_at = crate::scan::now_local();
    let mut done = 0usize;
    let mut ok_count = 0usize;
    let mut fail_count = 0usize;
    let mut found = 0usize;
    let mut items = serde_json::Map::new();
    for src in &sources {
        items.insert(
            src.id.to_string(),
            json!({"state": "queued", "percent": 0, "found": 0}),
        );
    }
    let cfg = &app.cfg;
    write_status(
        cfg,
        &progress_json(total, 0, 0, 0, 0, "", 0, 0, &started_at, None, &items, false),
    );
    for src in &sources {
        if app.tvbox_stop.load(Ordering::SeqCst) {
            break;
        }
        let src_key = src.id.to_string();
        let (status, latency, code, note, entries) = scan_source(
            &app.stream_client,
            proxy_client.as_ref(),
            &app.prober,
            &app.tvbox_stop,
            src,
            |current_done, current_total, current_found| {
                let percent = if current_total > 0 {
                    ((current_done as f64 * 100.0 / current_total as f64).round() as u64).min(99)
                } else {
                    0
                };
                items.insert(
                    src_key.clone(),
                    json!({
                        "state": "running",
                        "percent": percent,
                        "found": current_found,
                        "done": current_done,
                        "total": current_total,
                    }),
                );
                write_status(
                    cfg,
                    &progress_json(
                        total,
                        done,
                        ok_count,
                        fail_count,
                        found + current_found,
                        &src.url,
                        current_done,
                        current_total,
                        &started_at,
                        None,
                        &items,
                        false,
                    ),
                );
            },
        )
        .await;
        if status == "stopped" {
            let prev = items
                .get(&src_key)
                .and_then(|v| v.get("percent"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            items.insert(
                src_key,
                json!({"state": "stopped", "percent": prev, "found": 0}),
            );
            break;
        }
        let _ = app.db.with(|c| {
            db::tvbox_save_scan(c, src.id, &status, latency, code, &note, &entries)
        });
        done += 1;
        if status == "ok" {
            ok_count += 1;
        } else {
            fail_count += 1;
        }
        found += entries.len();
        items.insert(
            src_key,
            json!({
                "state": if status == "ok" { "ok" } else { "fail" },
                "percent": 100,
                "found": entries.len(),
            }),
        );
        write_status(
            cfg,
            &progress_json(
                total,
                done,
                ok_count,
                fail_count,
                found,
                "",
                0,
                0,
                &started_at,
                None,
                &items,
                false,
            ),
        );
        tracing::info!("TVBox 源扫描完成：{} {}", src.url, note);
        if app.tvbox_stop.load(Ordering::SeqCst) {
            break;
        }
    }
    let stopped = app.tvbox_stop.load(Ordering::SeqCst);
    if if_needed && !stopped {
        let _ = app
            .db
            .with(|c| db::setting_set(c, LAST_DATE_KEY, &crate::scan::today()));
    }
    write_status(
        cfg,
        &progress_json(
            total,
            done,
            ok_count,
            fail_count,
            found,
            "",
            0,
            0,
            &started_at,
            Some(&crate::scan::now_local()),
            &items,
            stopped,
        ),
    );
    app.tvbox_running.store(false, Ordering::SeqCst);
}

/// 内部调度：每天 8 点以后尚未扫描则执行一次
pub async fn maybe_daily(app: &AppState) {
    if app.tvbox_running.load(Ordering::SeqCst) {
        return;
    }
    let last = app
        .db
        .with(|c| db::setting_get(c, LAST_DATE_KEY))
        .ok()
        .flatten()
        .unwrap_or_default();
    if last == crate::scan::today() {
        return;
    }
    use chrono::Timelike;
    if chrono::Local::now().hour() < 8 {
        return;
    }
    app.tvbox_stop.store(false, Ordering::SeqCst);
    if app
        .tvbox_running
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    run_scan(app.clone(), true).await;
}

pub fn request_scan(app: &AppState) -> bool {
    if app.tvbox_running.load(Ordering::SeqCst) {
        return false;
    }
    app.tvbox_stop.store(false, Ordering::SeqCst);
    if app
        .tvbox_running
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return false;
    }
    let state = app.clone();
    tokio::spawn(async move {
        run_scan(state, false).await;
    });
    true
}

fn site_dedup_key(item: &Value) -> String {
    let Some(obj) = item.as_object() else {
        return item.to_string();
    };
    if let Some(key) = obj
        .get("key")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return format!("k:{}", key);
    }
    let name = obj.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let api = obj.get("api").and_then(|v| v.as_str()).unwrap_or("");
    format!("na:{}|{}", name, api)
}

fn live_dedup_key(item: &Value) -> String {
    let Some(obj) = item.as_object() else {
        return item.to_string();
    };
    let url = obj.get("url").and_then(|v| v.as_str()).unwrap_or("").trim();
    if !url.is_empty() {
        return format!("u:{}", url);
    }
    let name = obj.get("name").and_then(|v| v.as_str()).unwrap_or("");
    format!("n:{}", name)
}

/// 把多个源过滤后的配置合并成一个 TVBox 单仓配置（sites / lives 去重合并）
fn merge_configs(contents: Vec<String>) -> Value {
    let mut sites: Vec<Value> = Vec::new();
    let mut lives: Vec<Value> = Vec::new();
    let mut seen_sites: HashSet<String> = HashSet::new();
    let mut seen_lives: HashSet<String> = HashSet::new();
    let mut spider: Option<String> = None;

    for raw in contents {
        let Ok(v) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if spider.is_none() {
            if let Some(s) = v
                .get("spider")
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                spider = Some(s.to_string());
            }
        }
        if let Some(arr) = v.get("sites").and_then(|x| x.as_array()) {
            for item in arr {
                if seen_sites.insert(site_dedup_key(item)) {
                    sites.push(item.clone());
                }
            }
        }
        if let Some(arr) = v.get("lives").and_then(|x| x.as_array()) {
            for item in arr {
                if seen_lives.insert(live_dedup_key(item)) {
                    lives.push(item.clone());
                }
            }
        }
    }

    let mut out = json!({"sites": sites, "lives": lives});
    if let Some(sp) = spider {
        out["spider"] = json!(sp);
    }
    out
}

/// `/tvbox.json` / `/tvbox_8.json`：把该区域多个源下的可用资源组合为一个 TVBox 配置
pub fn output_json(app: &AppState, overseas: bool) -> String {
    let contents = app
        .db
        .with(|c| db::tvbox_region_configs(c, overseas))
        .unwrap_or_default();
    merge_configs(contents).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_origin_detects_accelerator_prefix() {
        assert_eq!(
            github_origin("https://mirror.ghproxy.com/https://raw.githubusercontent.com/a/b/main/c.json").as_deref(),
            Some("https://raw.githubusercontent.com/a/b/main/c.json")
        );
        assert_eq!(
            github_origin("https://gh-proxy.com/https://github.com/a/b/raw/main/c.json").as_deref(),
            Some("https://github.com/a/b/raw/main/c.json")
        );
        assert_eq!(
            github_origin("https://raw.githubusercontent.com/a/b/main/c.json"),
            None
        );
        assert_eq!(github_origin("https://example.com/a.json"), None);
    }

    #[test]
    fn parse_single_config() {
        let v = json!({"sites": [{"key": "a"}], "lives": [{"name": "l"}]});
        assert!(matches!(parse_tvbox(&v, "http://x/y.json"), Parsed::Config { items: 2 }));
    }

    #[test]
    fn parse_multi_and_resolve_relative() {
        let v = json!({"urls": [{"name": "A", "url": "sub.json"}, {"url": "http://b/c.json"}]});
        match parse_tvbox(&v, "http://host/dir/store.json") {
            Parsed::Multi(items) => {
                assert_eq!(items.len(), 2);
                assert_eq!(items[0].0, "A");
                assert_eq!(items[0].1, "http://host/dir/sub.json");
                assert_eq!(items[1].0, "源2");
                assert_eq!(items[1].1, "http://b/c.json");
            }
            _ => panic!("expected multi"),
        }
        let arr = json!([{"name": "X", "url": "http://x/a.json"}]);
        assert!(matches!(parse_tvbox(&arr, "http://host/"), Parsed::Multi(_)));
    }

    #[test]
    fn parse_unknown() {
        assert!(matches!(parse_tvbox(&json!({"foo": 1}), "http://x/"), Parsed::Unknown(_)));
        assert!(matches!(parse_tvbox(&json!("text"), "http://x/"), Parsed::Unknown(_)));
    }

    #[test]
    fn merge_configs_dedupes_resources() {
        let a = json!({
            "sites": [{"key": "k1", "name": "A", "api": "http://a"}],
            "lives": [{"name": "L1", "url": "http://l/1"}],
            "spider": "http://spider/a.jar"
        })
        .to_string();
        let b = json!({
            "sites": [
                {"key": "k1", "name": "A2", "api": "http://a2"},
                {"key": "k2", "name": "B", "api": "http://b"}
            ],
            "lives": [
                {"name": "L1", "url": "http://l/1"},
                {"name": "L2", "url": "http://l/2"}
            ]
        })
        .to_string();
        let merged = merge_configs(vec![a, b]);
        assert_eq!(merged["sites"].as_array().unwrap().len(), 2);
        assert_eq!(merged["lives"].as_array().unwrap().len(), 2);
        assert_eq!(merged["spider"], "http://spider/a.jar");
    }

    #[test]
    fn parse_tolerant_of_comments_and_trailing_commas() {
        let raw = r#"{
            // line comment
            "sites": [
                {"api": "http://a/api.php/provide/vod/"}, // trailing comment
                {"api": "https://b/x?u=http://c/d"}, /* block */
            ],
            "lives": [],
        }"#;
        let v = parse_json_tolerant(raw).unwrap();
        assert_eq!(v["sites"].as_array().unwrap().len(), 2);
        assert_eq!(v["sites"][1]["api"], "https://b/x?u=http://c/d");
        assert_eq!(v["lives"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn resource_targets() {
        assert_eq!(
            site_target(&json!({"api": "csp_Demo", "ext": "http://a/cfg.json"})).as_deref(),
            Some("http://a/cfg.json")
        );
        assert_eq!(
            site_target(&json!({"api": "http://a/api.php/provide/vod/"})).as_deref(),
            Some("http://a/api.php/provide/vod/")
        );
        assert_eq!(site_target(&json!({"api": "csp_Demo", "ext": "http://a/{cateId}"})), None);
        assert_eq!(
            live_target(&json!({"url": "http://a/live.txt#http://b/live.txt"})).as_deref(),
            Some("http://a/live.txt")
        );
        assert_eq!(live_target(&json!({"url": ""})), None);
    }
}
