//! 每日扫描：list/pending 文件 + 可用频道，进度写入 data/scan_status.json
//! - 文件扫描只读，不修改/删除任何链接
//! - 频道扫描只记录延迟（apply_check 不再自动删除频道或地址）

use crate::db::{self, UrlCheck};
use crate::probe::ProbeResult;
use crate::{config::Config, AppState};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

fn progress_pct(checked: usize, total: usize) -> usize {
    if total > 0 {
        checked * 100 / total
    } else {
        100
    }
}

pub fn now_ts() -> i64 {
    chrono::Utc::now().timestamp()
}

pub fn now_local() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

pub fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

pub fn default_state() -> Value {
    json!({
        "running": false,
        "heartbeat": 0,
        "started_at": Value::Null,
        "finished_at": Value::Null,
        "current": "",
        "phase": "",
        "files": {},
        "channels": {
            "status": "queued",
            "total": 0,
            "checked": 0,
            "ok": 0,
            "unhealthy": 0,
            "skipped": 0,
            "percent": 0,
        },
        "error": "",
    })
}

pub fn read_state(cfg: &Config) -> Value {
    let mut out = default_state();
    let Ok(raw) = std::fs::read_to_string(cfg.scan_status_path()) else {
        return out;
    };
    if raw.trim().is_empty() {
        return out;
    }
    let Ok(data) = serde_json::from_str::<Value>(&raw) else {
        return out;
    };
    if let Some(obj) = data.as_object() {
        for key in [
            "running",
            "heartbeat",
            "started_at",
            "finished_at",
            "current",
            "phase",
            "error",
            "channels",
            "files",
        ] {
            if let Some(v) = obj.get(key) {
                out[key] = v.clone();
            }
        }
    }
    out["running"] = json!(out["running"].as_bool().unwrap_or(false));
    out["heartbeat"] = json!(out["heartbeat"].as_i64().unwrap_or(0));
    out
}

pub fn write_state(cfg: &Config, state: &Value) -> std::io::Result<()> {
    let path = cfg.scan_status_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let json = serde_json::to_string(state).unwrap_or_else(|_| "{}".to_string());
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, &path)
}

/// 读取逐文件扫描明细（点击待检查文件时展示）
pub fn read_results(cfg: &Config) -> Value {
    let mut out = json!({"finished_at": Value::Null, "files": {}});
    let Ok(raw) = std::fs::read_to_string(cfg.scan_results_path()) else {
        return out;
    };
    if raw.trim().is_empty() {
        return out;
    }
    let Ok(data) = serde_json::from_str::<Value>(&raw) else {
        return out;
    };
    if data.is_object() {
        out = data;
    }
    if !out["files"].is_object() {
        out["files"] = json!({});
    }
    out
}

/// 原子写入逐文件扫描明细
pub fn write_results(cfg: &Config, results: &Value) -> std::io::Result<()> {
    let path = cfg.scan_results_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let json = serde_json::to_string(results).unwrap_or_else(|_| "{}".to_string());
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, &path)
}

/// 心跳 3 分钟内视为仍在运行
pub fn is_running(state: &Value) -> bool {
    if !state["running"].as_bool().unwrap_or(false) {
        return false;
    }
    let hb = state["heartbeat"].as_i64().unwrap_or(0);
    hb > 0 && now_ts() - hb < 180
}

pub fn pending_files(cfg: &Config) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(cfg.pending_dir()) {
        for entry in rd.flatten() {
            let path = entry.path();
            if path.is_file() {
                files.push(path);
            }
        }
    }
    files.sort_by(|a, b| {
        let an = a.file_name().map(|s| s.to_string_lossy().to_lowercase());
        let bn = b.file_name().map(|s| s.to_string_lossy().to_lowercase());
        an.cmp(&bn)
    });
    files
}

pub fn request_scan(app: &AppState) -> bool {
    if !try_start(app) {
        return false;
    }
    let state = app.clone();
    tokio::spawn(async move {
        run_scan(state, false).await;
    });
    true
}

fn try_start(app: &AppState) -> bool {
    use std::sync::atomic::Ordering;
    app.scan_running
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
}

/// 内部调度：当天还没扫描过就启动
pub async fn maybe_daily(app: &AppState) {
    if app.scan_running.load(std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let last = app
        .db
        .with(|c| db::setting_get(c, "scan_last_date"))
        .ok()
        .flatten()
        .unwrap_or_default();
    if last == today() {
        return;
    }
    if !try_start(app) {
        return;
    }
    let state = app.clone();
    run_scan(state, true).await;
}

/// 实际扫描（调用前应已占用 scan_running）
pub async fn run_scan(app: AppState, if_needed: bool) {
    use std::sync::atomic::Ordering;
    let result = do_scan(&app, if_needed).await;
    if let Err(msg) = result {
        let mut state = read_state(&app.cfg);
        state["running"] = json!(false);
        state["current"] = json!("");
        state["error"] = json!(msg);
        state["finished_at"] = json!(now_local());
        state["heartbeat"] = json!(now_ts());
        let _ = write_state(&app.cfg, &state);
    }
    app.scan_running.store(false, Ordering::SeqCst);
}

async fn do_scan(app: &AppState, if_needed: bool) -> Result<(), String> {
    let cfg = &app.cfg;
    if if_needed {
        let last = app
            .db
            .with(|c| db::setting_get(c, "scan_last_date"))
            .map_err(|e| e.to_string())?
            .unwrap_or_default();
        if last == today() {
            return Ok(());
        }
        if is_running(&read_state(cfg)) {
            return Ok(());
        }
    }

    let proxy = app.db.with(|c| Ok(db::proxy_get(c))).unwrap_or_default();
    let proxy_ok = proxy.ready();

    /* 已彻底删除（purged）或进入黑名单的地址/频道名：扫描时直接跳过，不再探测 */
    let (bl_channels, bl_urls) = app.db.with(db::blacklist_lists).unwrap_or_default();
    let name_status = app.db.with(db::name_status_map).unwrap_or_default();
    let purged_urls: std::collections::HashSet<String> = app
        .db
        .with(|c| {
            let mut stmt = c.prepare("SELECT url FROM urls WHERE status = 'purged'")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<std::collections::HashSet<_>>>()
        })
        .unwrap_or_default();

    let mut state = default_state();
    state["running"] = json!(true);
    state["heartbeat"] = json!(now_ts());
    state["started_at"] = json!(now_local());
    state["phase"] = json!("files");
    state["channels"] = json!({
        "status": "queued",
        "total": 0,
        "checked": 0,
        "ok": 0,
        "unhealthy": 0,
        "skipped": 0,
        "percent": 0,
    });

    let files = pending_files(cfg);
    for f in &files {
        let rel = cfg.rel_path(f);
        let total = crate::m3u::read_entries(f).map(|v| v.len()).unwrap_or(0);
        let want_proxy = app
            .db
            .with(|c| Ok(db::file_meta_use_proxy(c, &rel)))
            .unwrap_or(false);
        state["files"][&rel] = json!({
            "status": "queued",
            "total": total,
            "checked": 0,
            "ok": 0,
            "fail": 0,
            "percent": 0,
            "use_proxy": if want_proxy { 1 } else { 0 },
            "started_at": Value::Null,
            "finished_at": Value::Null,
            "error": "",
            "note": if want_proxy && !proxy_ok { "代理未配置，已直连检测" } else { "" },
        });
    }
    write_state(cfg, &state).map_err(|e| format!("无法写入扫描状态：{}", e))?;

    let mut cache: HashMap<String, ProbeResult> = HashMap::new();
    /* 逐文件明细：每次扫描重建，文件完成时整体原子写盘 */
    let mut scan_results = json!({"finished_at": Value::Null, "files": {}});
    let _ = write_results(cfg, &scan_results);

    // ---------- 1. 扫描 list/pending 文件 ----------
    for f in &files {
        let rel = cfg.rel_path(f);
        state["current"] = json!(rel);
        state["files"][&rel]["status"] = json!("running");
        state["files"][&rel]["started_at"] = json!(now_local());
        state["heartbeat"] = json!(now_ts());
        let _ = write_state(cfg, &state);

        let want_proxy = state["files"][&rel]["use_proxy"].as_i64().unwrap_or(0) == 1;
        let file_proxy = if want_proxy && proxy_ok {
            Some(&proxy)
        } else {
            None
        };
        let cache_prefix = if file_proxy.is_some() {
            "filep:"
        } else {
            "filed:"
        };

        match crate::m3u::read_entries(f) {
            Ok(entries) => {
                let total = entries.len();
                let mut ok = 0usize;
                let mut fail = 0usize;

                /* 建立「地址 → 行/地址」映射：同一地址只探测一次，结果回填到所有出现位置。
                黑名单频道名 / 已删除频道整行跳过；purged 或黑名单地址不再探测。
                records 同时收集逐行明细，供页面点击文件查看扫描结果。 */
                struct UrlRec {
                    url: String,
                    status: &'static str, // pending | ok | fail | skip
                    ms: Option<i64>,
                    http_code: u16,
                    note: String,
                }
                struct LineRec {
                    name: String,
                    /// 从名称中剥离的清晰度标记（属于播放地址）
                    quality: Vec<String>,
                    skip: Option<String>,
                    urls: Vec<UrlRec>,
                }
                let mut records: Vec<LineRec> = Vec::with_capacity(total);
                let mut line_remaining = vec![0usize; total];
                let mut key_lines: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
                for (li, line) in entries.iter().enumerate() {
                    let (raw_name, urls) = crate::m3u::parse_entry_parts(line);
                    let (name, quality) = crate::m3u::split_quality(&raw_name);
                    let save_name = if name.is_empty() {
                        "频道".to_string()
                    } else {
                        name.clone()
                    };
                    let mut rec = LineRec {
                        name: save_name.clone(),
                        quality,
                        skip: None,
                        urls: Vec::new(),
                    };
                    if bl_channels.contains(&save_name) {
                        rec.skip = Some("频道名在黑名单中，跳过".to_string());
                    } else if name_status.get(&save_name).map(|s| s.as_str()) == Some("deleted") {
                        rec.skip = Some("频道已在「已删除频道」中，跳过".to_string());
                    }
                    if rec.skip.is_none() {
                        for u in urls.iter().take(10) {
                            let u = u.trim();
                            if u.is_empty() || !crate::probe::is_http_url(u) {
                                continue;
                            }
                            let note = if bl_urls.contains(u) {
                                Some("黑名单地址，跳过".to_string())
                            } else if purged_urls.contains(u) {
                                Some("已彻底删除的地址，跳过".to_string())
                            } else {
                                None
                            };
                            let ui = rec.urls.len();
                            let skipping = note.is_some();
                            rec.urls.push(UrlRec {
                                url: u.to_string(),
                                status: if skipping { "skip" } else { "pending" },
                                ms: None,
                                http_code: 0,
                                note: note.unwrap_or_default(),
                            });
                            if !skipping {
                                let key = format!("{}{}", cache_prefix, u);
                                key_lines.entry(key).or_default().push((li, ui));
                                line_remaining[li] += 1;
                            }
                        }
                    }
                    records.push(rec);
                }
                let mut checked = line_remaining.iter().filter(|&&n| n == 0).count();

                /* 已有缓存结果（前几个文件探测过的地址）直接回填 */
                for (key, hits) in &key_lines {
                    if let Some(r) = cache.get(key) {
                        let ok_result = r.ok;
                        let ms = r.ms;
                        let code = r.http_code;
                        let note = r.error.clone();
                        for &(li, ui) in hits {
                            let ur = &mut records[li].urls[ui];
                            ur.status = if ok_result { "ok" } else { "fail" };
                            ur.ms = ms;
                            ur.http_code = code;
                            ur.note = note.clone();
                            if line_remaining[li] > 0 {
                                line_remaining[li] -= 1;
                            }
                            if ok_result {
                                ok += 1;
                            } else {
                                fail += 1;
                            }
                            if line_remaining[li] == 0 {
                                checked += 1;
                            }
                        }
                    }
                }

                state["files"][&rel]["checked"] = json!(checked);
                state["files"][&rel]["ok"] = json!(ok);
                state["files"][&rel]["fail"] = json!(fail);
                state["files"][&rel]["percent"] = json!(progress_pct(checked, total));
                let _ = write_state(cfg, &state);

                /* 并发探测未缓存的地址（默认 8 个并发，可用 IPTV_SCAN_WORKERS 调整） */
                let pending: Vec<String> = key_lines
                    .keys()
                    .filter(|k| !cache.contains_key(*k))
                    .cloned()
                    .collect();
                let prober = app.prober.clone();
                let workers = cfg.scan_workers.max(1);
                let probe_timeout = cfg.probe_ms;
                let mut stream = futures_util::stream::iter(pending.into_iter().map(|key| {
                    let prober = prober.clone();
                    async move {
                        let url = key
                            .strip_prefix(cache_prefix)
                            .unwrap_or(key.as_str())
                            .to_string();
                        let r = prober.probe_retry(&url, probe_timeout, file_proxy).await;
                        (key, r)
                    }
                }))
                .buffer_unordered(workers);

                let mut last_write = Instant::now();
                while let Some((key, r)) = stream.next().await {
                    let ok_result = r.ok;
                    let ms = r.ms;
                    let code = r.http_code;
                    let note = r.error.clone();
                    if cache.len() > 5000 {
                        cache.clear();
                    }
                    cache.insert(key.clone(), r);
                    if let Some(hits) = key_lines.get(&key) {
                        for &(li, ui) in hits {
                            let ur = &mut records[li].urls[ui];
                            ur.status = if ok_result { "ok" } else { "fail" };
                            ur.ms = ms;
                            ur.http_code = code;
                            ur.note = note.clone();
                            if line_remaining[li] > 0 {
                                line_remaining[li] -= 1;
                            }
                            if ok_result {
                                ok += 1;
                            } else {
                                fail += 1;
                            }
                            if line_remaining[li] == 0 {
                                checked += 1;
                            }
                        }
                    }
                    state["heartbeat"] = json!(now_ts());
                    if last_write.elapsed().as_millis() >= 500 || checked >= total {
                        state["files"][&rel]["checked"] = json!(checked);
                        state["files"][&rel]["ok"] = json!(ok);
                        state["files"][&rel]["fail"] = json!(fail);
                        state["files"][&rel]["percent"] = json!(progress_pct(checked, total));
                        let _ = write_state(cfg, &state);
                        last_write = Instant::now();
                    }
                }

                state["files"][&rel]["checked"] = json!(checked);
                state["files"][&rel]["ok"] = json!(ok);
                state["files"][&rel]["fail"] = json!(fail);
                state["files"][&rel]["status"] = json!("done");
                state["files"][&rel]["percent"] = json!(100);
                state["files"][&rel]["finished_at"] = json!(now_local());

                /* 逐行明细（上限 20000 行，避免异常大文件拖慢页面与写盘） */
                const MAX_RESULT_LINES: usize = 20000;
                let truncated = records.len() > MAX_RESULT_LINES;
                let lines_json: Vec<Value> = records
                    .iter()
                    .take(MAX_RESULT_LINES)
                    .enumerate()
                    .map(|(li, rec)| {
                        json!({
                            "index": li + 1,
                            "name": rec.name,
                            "quality": rec.quality,
                            "skip": rec.skip,
                            "urls": rec.urls.iter().map(|u| json!({
                                "url": u.url,
                                "status": u.status,
                                "ms": u.ms,
                                "http_code": u.http_code,
                                "note": u.note,
                            })).collect::<Vec<Value>>(),
                        })
                    })
                    .collect();
                scan_results["files"][&rel] = json!({
                    "finished_at": now_local(),
                    "total": total,
                    "checked": checked,
                    "ok": ok,
                    "fail": fail,
                    "use_proxy": file_proxy.is_some(),
                    "truncated": truncated,
                    "lines": lines_json,
                });
                scan_results["finished_at"] = json!(now_local());
                let _ = write_results(cfg, &scan_results);
            }
            Err(e) => {
                state["files"][&rel]["status"] = json!("error");
                state["files"][&rel]["error"] = json!(e.to_string());
            }
        }
        state["heartbeat"] = json!(now_ts());
        let _ = write_state(cfg, &state);
    }

    // ---------- 2. 检测可用频道 ----------
    state["phase"] = json!("channels");
    state["current"] = json!("可用频道测速");
    state["channels"]["status"] = json!("running");
    state["heartbeat"] = json!(now_ts());
    let _ = write_state(cfg, &state);

    struct ScanChannel {
        id: i64,
        proxy: bool,
        urls: Vec<String>,
    }
    let mut channels: Vec<ScanChannel> = Vec::new();
    if let Ok(groups) = app.db.with(|c| db::list_channels(c, "active")) {
        for g in groups {
            for ch in g.channels {
                channels.push(ScanChannel {
                    id: ch.id,
                    proxy: g.use_proxy == 1,
                    urls: ch.urls.into_iter().map(|u| u.url).collect(),
                });
            }
        }
    }

    let total_channels = channels.len();
    state["channels"]["total"] = json!(total_channels);
    let _ = write_state(cfg, &state);

    let mut checked = 0usize;
    let mut ok_count = 0usize;
    let mut unhealthy_count = 0usize;
    let mut skipped_count = 0usize;

    for ch in &channels {
        let use_proxy = if ch.proxy {
            if !proxy_ok {
                skipped_count += 1;
                checked += 1;
                state["channels"]["checked"] = json!(checked);
                state["channels"]["skipped"] = json!(skipped_count);
                state["channels"]["percent"] = json!(if total_channels > 0 {
                    checked * 100 / total_channels
                } else {
                    100
                });
                state["heartbeat"] = json!(now_ts());
                let _ = write_state(cfg, &state);
                continue;
            }
            Some(&proxy)
        } else {
            None
        };

        let mut results: Vec<UrlCheck> = Vec::new();
        for u in ch.urls.iter().take(10) {
            let u = u.trim();
            if u.is_empty() || !crate::probe::is_http_url(u) {
                continue;
            }
            let key = format!("{}{}", if use_proxy.is_some() { "p:" } else { "d:" }, u);
            if !cache.contains_key(&key) {
                if cache.len() > 5000 {
                    cache.clear();
                }
                let r = app.prober.probe_retry(u, 0, use_proxy).await;
                cache.insert(key.clone(), r);
            }
            let r = &cache[&key];
            results.push(UrlCheck {
                url: u.to_string(),
                ok: r.ok,
                ms: r.ms,
            });
            state["heartbeat"] = json!(now_ts());
        }

        if !results.is_empty() {
            match app.db.with(|c| db::apply_check(c, ch.id, &results)) {
                Ok(outcome) => {
                    /* 检查不再删除频道：延迟正常且至少一个地址可用才算健康 */
                    let healthy = outcome.status == "active"
                        && outcome
                            .latency
                            .map(|ms| ms <= app.cfg.slow_ms)
                            .unwrap_or(false);
                    if healthy {
                        ok_count += 1;
                    } else {
                        unhealthy_count += 1;
                    }
                }
                Err(_) => unhealthy_count += 1,
            }
        }

        checked += 1;
        state["channels"]["checked"] = json!(checked);
        state["channels"]["ok"] = json!(ok_count);
        state["channels"]["unhealthy"] = json!(unhealthy_count);
        state["channels"]["skipped"] = json!(skipped_count);
        state["channels"]["percent"] = json!(if total_channels > 0 {
            checked * 100 / total_channels
        } else {
            100
        });
        state["heartbeat"] = json!(now_ts());
        let _ = write_state(cfg, &state);
    }

    state["channels"]["status"] = json!("done");
    state["channels"]["percent"] = json!(100);
    state["running"] = json!(false);
    state["current"] = json!("");
    state["phase"] = json!("done");
    state["heartbeat"] = json!(now_ts());
    state["finished_at"] = json!(now_local());
    let _ = write_state(cfg, &state);

    let _ = app
        .db
        .with(|c| db::setting_set(c, "scan_last_date", &today()));
    Ok(())
}
