//! SQLite 数据层（对应原 db.php）

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const DEFAULT_GROUP: &str = "未分组";

#[derive(Serialize, Clone, Debug, Default)]
pub struct UrlRow {
    pub id: i64,
    pub url: String,
    pub status: String,
    pub latency: Option<i64>,
    /// 最近一次检查时间；`latency` 为空且此值非空表示检查过但不可用
    pub checked_at: Option<String>,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct ChannelRow {
    pub id: i64,
    pub name: String,
    pub status: String,
    pub latency: Option<i64>,
    pub reason: Option<String>,
    pub checked_at: Option<String>,
    pub urls: Vec<UrlRow>,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct GroupRow {
    pub id: i64,
    pub name: String,
    pub use_proxy: i64,
    pub channels: Vec<ChannelRow>,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct DeletedRow {
    pub id: i64,
    pub name: String,
    pub group: String,
    pub latency: Option<i64>,
    pub reason: Option<String>,
    pub checked_at: Option<String>,
    pub urls: Vec<UrlRow>,
}

#[derive(Clone, Debug)]
pub struct UrlCheck {
    pub url: String,
    pub ok: bool,
    pub ms: Option<i64>,
}

#[derive(Serialize, Clone, Debug)]
pub struct CheckOutcome {
    pub status: String,
    pub latency: Option<i64>,
    pub reason: Option<String>,
    pub restorable: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ProxyConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(rename = "type", default = "default_proxy_type")]
    pub proxy_type: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub port: i64,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub pass: String,
}

fn default_proxy_type() -> String {
    "http".to_string()
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            proxy_type: default_proxy_type(),
            host: String::new(),
            port: 0,
            user: String::new(),
            pass: String::new(),
        }
    }
}

impl ProxyConfig {
    pub fn normalize(mut self) -> Self {
        if self.proxy_type != "socks5" {
            self.proxy_type = "http".to_string();
        }
        self.host = self.host.trim().to_string();
        if self.port < 0 {
            self.port = 0;
        }
        self
    }

    pub fn ready(&self) -> bool {
        !self.host.is_empty() && self.port > 0
    }

    pub fn label(&self) -> String {
        format!("{}://{}:{}", self.proxy_type, self.host, self.port)
    }

    /// reqwest 使用的代理地址（SOCKS5 用远端 DNS）
    pub fn url(&self) -> String {
        let scheme = if self.proxy_type == "socks5" {
            "socks5h"
        } else {
            "http"
        };
        format!("{}://{}:{}", scheme, self.host, self.port)
    }
}

pub fn now_str() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

pub struct Db {
    conn: Mutex<Connection>,
    #[allow(dead_code)]
    path: PathBuf,
}

impl Db {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA journal_mode = WAL;",
        )?;
        init_schema(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            path: path.to_path_buf(),
        })
    }

    pub fn with<T>(
        &self,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        f(&guard)
    }
}

fn init_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS settings (
            key TEXT PRIMARY KEY,
            value TEXT
        );
        CREATE TABLE IF NOT EXISTS groups (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL UNIQUE,
            sort_order INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS channels (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            group_id INTEGER NOT NULL,
            name TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'active',
            latency INTEGER,
            deleted_reason TEXT,
            checked_at TEXT,
            created_at TEXT NOT NULL DEFAULT (datetime('now','localtime')),
            UNIQUE(group_id, name)
        );
        CREATE TABLE IF NOT EXISTS urls (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            channel_id INTEGER NOT NULL,
            url TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'active',
            latency INTEGER,
            checked_at TEXT,
            UNIQUE(channel_id, url)
        );
        CREATE TABLE IF NOT EXISTS blacklist (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            type TEXT NOT NULL,
            value TEXT NOT NULL,
            created_at TEXT NOT NULL DEFAULT (datetime('now','localtime')),
            UNIQUE(type, value)
        );
        CREATE TABLE IF NOT EXISTS file_meta (
            path TEXT PRIMARY KEY,
            use_proxy INTEGER NOT NULL DEFAULT 0,
            updated_at TEXT NOT NULL DEFAULT (datetime('now','localtime'))
        );
        CREATE TABLE IF NOT EXISTS tvbox_sources (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL DEFAULT '',
            url TEXT NOT NULL UNIQUE,
            overseas INTEGER NOT NULL DEFAULT 0,
            status TEXT NOT NULL DEFAULT '',
            latency INTEGER,
            http_code INTEGER NOT NULL DEFAULT 0,
            note TEXT NOT NULL DEFAULT '',
            checked_at TEXT
        );
        CREATE TABLE IF NOT EXISTS tvbox_entries (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            source_id INTEGER NOT NULL,
            name TEXT NOT NULL,
            url TEXT NOT NULL,
            config_id INTEGER NOT NULL DEFAULT 0,
            latency INTEGER,
            checked_at TEXT,
            UNIQUE(source_id, url)
        );
        CREATE TABLE IF NOT EXISTS tvbox_configs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            source_id INTEGER NOT NULL,
            name TEXT NOT NULL,
            orig_url TEXT NOT NULL,
            content TEXT NOT NULL,
            total_resources INTEGER NOT NULL DEFAULT 0,
            ok_resources INTEGER NOT NULL DEFAULT 0,
            checked_at TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_channels_status ON channels(status);
        CREATE INDEX IF NOT EXISTS idx_urls_channel ON urls(channel_id);
        CREATE INDEX IF NOT EXISTS idx_blacklist_type ON blacklist(type);",
    )?;

    // 旧库升级：groups.use_proxy
    let mut has = false;
    {
        let mut stmt = conn.prepare("PRAGMA table_info(groups)")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
        for name in rows {
            if name? == "use_proxy" {
                has = true;
                break;
            }
        }
    }
    if !has {
        conn.execute(
            "ALTER TABLE groups ADD COLUMN use_proxy INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    // 旧库升级：tvbox_sources.overseas
    let mut has_overseas = false;
    {
        let mut stmt = conn.prepare("PRAGMA table_info(tvbox_sources)")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
        for name in rows {
            if name? == "overseas" {
                has_overseas = true;
                break;
            }
        }
    }
    if !has_overseas {
        conn.execute(
            "ALTER TABLE tvbox_sources ADD COLUMN overseas INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    // 旧库升级：tvbox_entries.config_id
    let mut has_config_id = false;
    {
        let mut stmt = conn.prepare("PRAGMA table_info(tvbox_entries)")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
        for name in rows {
            if name? == "config_id" {
                has_config_id = true;
                break;
            }
        }
    }
    if !has_config_id {
        conn.execute(
            "ALTER TABLE tvbox_entries ADD COLUMN config_id INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    Ok(())
}

/* ---------------- settings ---------------- */

pub fn setting_get(conn: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT value FROM settings WHERE key = ?1",
        params![key],
        |r| r.get::<_, String>(0),
    )
    .optional()
}

pub fn setting_set(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO settings(key, value) VALUES(?1, ?2)",
        params![key, value],
    )?;
    Ok(())
}

pub fn proxy_get(conn: &Connection) -> ProxyConfig {
    match setting_get(conn, "proxy") {
        Ok(Some(raw)) => serde_json::from_str::<ProxyConfig>(&raw)
            .map(|c| c.normalize())
            .unwrap_or_default(),
        _ => ProxyConfig::default(),
    }
}

pub fn proxy_save(conn: &Connection, cfg: &ProxyConfig) -> rusqlite::Result<ProxyConfig> {
    let cfg = cfg.clone().normalize();
    let json = serde_json::to_string(&cfg).unwrap_or_else(|_| "{}".to_string());
    setting_set(conn, "proxy", &json)?;
    Ok(cfg)
}

/* ---------------- file_meta ---------------- */

pub fn file_meta_use_proxy(conn: &Connection, path: &str) -> bool {
    conn.query_row(
        "SELECT use_proxy FROM file_meta WHERE path = ?1",
        params![path],
        |r| r.get::<_, i64>(0),
    )
    .optional()
    .ok()
    .flatten()
    .map(|v| v == 1)
    .unwrap_or(false)
}

pub fn file_meta_set_proxy(conn: &Connection, path: &str, use_proxy: bool) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO file_meta(path, use_proxy, updated_at)
         VALUES(?1, ?2, datetime('now','localtime'))",
        params![path, if use_proxy { 1 } else { 0 }],
    )?;
    Ok(())
}

pub fn file_meta_delete(conn: &Connection, path: &str) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM file_meta WHERE path = ?1", params![path])?;
    Ok(())
}

/* ---------------- tvbox ---------------- */

#[derive(Serialize, Clone, Debug, Default)]
pub struct TvboxSource {
    pub id: i64,
    pub name: String,
    pub url: String,
    pub overseas: i64,
    pub status: String,
    pub latency: Option<i64>,
    pub http_code: i64,
    pub note: String,
    pub checked_at: Option<String>,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct TvboxEntry {
    pub id: i64,
    pub source_id: i64,
    pub name: String,
    pub url: String,
    /// 过滤后配置的行 id；0 表示直接使用原始地址
    pub config_id: i64,
    pub latency: Option<i64>,
    pub checked_at: Option<String>,
    /// 所属源是否标记为海外
    pub overseas: i64,
}

/// 单次扫描产出的一个可用源条目
pub struct TvboxNewEntry {
    pub name: String,
    pub url: String,
    pub latency: Option<i64>,
    /// 过滤掉不可用资源后的配置内容；None 表示未过滤/可直接用原地址
    pub config_json: Option<String>,
    pub total_resources: i64,
    pub ok_resources: i64,
}

pub fn tvbox_sources_list(conn: &Connection) -> rusqlite::Result<Vec<TvboxSource>> {
    let mut stmt = conn.prepare(
        "SELECT id, name, url, overseas, status, latency, http_code, note, checked_at
         FROM tvbox_sources ORDER BY id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(TvboxSource {
            id: r.get(0)?,
            name: r.get(1)?,
            url: r.get(2)?,
            overseas: r.get(3)?,
            status: r.get(4)?,
            latency: r.get(5)?,
            http_code: r.get(6)?,
            note: r.get(7)?,
            checked_at: r.get(8)?,
        })
    })?;
    rows.collect()
}

pub fn tvbox_entries_list(conn: &Connection) -> rusqlite::Result<Vec<TvboxEntry>> {
    let mut stmt = conn.prepare(
        "SELECT e.id, e.source_id, e.name, e.url, e.config_id, e.latency, e.checked_at, s.overseas
         FROM tvbox_entries e JOIN tvbox_sources s ON s.id = e.source_id
         ORDER BY e.source_id, e.id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(TvboxEntry {
            id: r.get(0)?,
            source_id: r.get(1)?,
            name: r.get(2)?,
            url: r.get(3)?,
            config_id: r.get(4)?,
            latency: r.get(5)?,
            checked_at: r.get(6)?,
            overseas: r.get(7)?,
        })
    })?;
    rows.collect()
}

pub fn tvbox_config_get(conn: &Connection, id: i64) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT content FROM tvbox_configs WHERE id = ?1",
        params![id],
        |r| r.get::<_, String>(0),
    )
    .optional()
}

/// 指定区域（普通/海外）下所有可用源过滤后的配置内容
pub fn tvbox_region_configs(conn: &Connection, overseas: bool) -> rusqlite::Result<Vec<String>> {
    let flag = if overseas { 1 } else { 0 };
    let mut stmt = conn.prepare(
        "SELECT c.content
         FROM tvbox_entries e
         JOIN tvbox_sources s ON s.id = e.source_id
         JOIN tvbox_configs c ON c.id = e.config_id
         WHERE s.overseas = ?1 AND e.config_id > 0
         ORDER BY e.source_id, e.id",
    )?;
    let rows = stmt.query_map(params![flag], |r| r.get::<_, String>(0))?;
    rows.collect()
}

pub fn tvbox_source_add(
    conn: &Connection,
    name: &str,
    url: &str,
    overseas: bool,
) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "INSERT OR IGNORE INTO tvbox_sources(name, url, overseas) VALUES(?1, ?2, ?3)",
        params![name, url, if overseas { 1 } else { 0 }],
    )?;
    Ok(changed > 0)
}

pub fn tvbox_source_set_overseas(
    conn: &Connection,
    id: i64,
    overseas: bool,
) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "UPDATE tvbox_sources SET overseas = ?1 WHERE id = ?2",
        params![if overseas { 1 } else { 0 }, id],
    )?;
    Ok(changed > 0)
}

pub fn tvbox_source_delete(conn: &Connection, id: i64) -> rusqlite::Result<bool> {
    let tx = conn.unchecked_transaction()?;
    tx.execute("DELETE FROM tvbox_entries WHERE source_id = ?1", params![id])?;
    tx.execute("DELETE FROM tvbox_configs WHERE source_id = ?1", params![id])?;
    let changed = tx.execute("DELETE FROM tvbox_sources WHERE id = ?1", params![id])?;
    tx.commit()?;
    Ok(changed > 0)
}

/// 保存一次源扫描结果，并用新的可用条目替换该源旧条目
pub fn tvbox_save_scan(
    conn: &Connection,
    source_id: i64,
    status: &str,
    latency: Option<i64>,
    http_code: i64,
    note: &str,
    entries: &[TvboxNewEntry],
) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE tvbox_sources
         SET status = ?1, latency = ?2, http_code = ?3, note = ?4, checked_at = datetime('now','localtime')
         WHERE id = ?5",
        params![status, latency, http_code, note, source_id],
    )?;
    tx.execute("DELETE FROM tvbox_entries WHERE source_id = ?1", params![source_id])?;
    tx.execute("DELETE FROM tvbox_configs WHERE source_id = ?1", params![source_id])?;
    let mut config_stmt = tx.prepare(
        "INSERT INTO tvbox_configs(source_id, name, orig_url, content, total_resources, ok_resources, checked_at)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, datetime('now','localtime'))",
    )?;
    let mut stmt = tx.prepare(
        "INSERT OR IGNORE INTO tvbox_entries(source_id, name, url, config_id, latency, checked_at)
         VALUES(?1, ?2, ?3, ?4, ?5, datetime('now','localtime'))",
    )?;
    for e in entries {
        let config_id = match &e.config_json {
            Some(content) => {
                config_stmt.execute(params![
                    source_id,
                    e.name,
                    e.url,
                    content,
                    e.total_resources,
                    e.ok_resources
                ])?;
                tx.last_insert_rowid()
            }
            None => 0,
        };
        stmt.execute(params![source_id, e.name, e.url, config_id, e.latency])?;
    }
    drop(stmt);
    drop(config_stmt);
    tx.commit()
}

/* ---------------- groups ---------------- */

pub fn ensure_group(conn: &Connection, name: &str) -> rusqlite::Result<i64> {
    if let Some(id) = conn
        .query_row(
            "SELECT id FROM groups WHERE name = ?1",
            params![name],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
    {
        return Ok(id);
    }
    let sort: i64 = if name == DEFAULT_GROUP {
        0
    } else {
        conn.query_row("SELECT COALESCE(MAX(sort_order), 0) FROM groups", [], |r| {
            r.get::<_, i64>(0)
        })? + 1
    };
    match conn.execute(
        "INSERT INTO groups(name, sort_order) VALUES(?1, ?2)",
        params![name, sort],
    ) {
        Ok(_) => Ok(conn.last_insert_rowid()),
        Err(_) => conn.query_row(
            "SELECT id FROM groups WHERE name = ?1",
            params![name],
            |r| r.get::<_, i64>(0),
        ),
    }
}

pub fn create_group(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    let exists = conn
        .query_row(
            "SELECT id FROM groups WHERE name = ?1",
            params![name],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
        .is_some();
    if exists {
        return Ok(false);
    }
    ensure_group(conn, name)?;
    Ok(true)
}

pub fn set_group_proxy(
    conn: &Connection,
    group_id: i64,
    use_proxy: bool,
) -> rusqlite::Result<bool> {
    let exists = conn
        .query_row(
            "SELECT id FROM groups WHERE id = ?1",
            params![group_id],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
        .is_some();
    if !exists {
        return Ok(false);
    }
    conn.execute(
        "UPDATE groups SET use_proxy = ?1 WHERE id = ?2",
        params![if use_proxy { 1 } else { 0 }, group_id],
    )?;
    Ok(true)
}

pub fn move_group(conn: &Connection, group_id: i64, dir: i64) -> rusqlite::Result<bool> {
    let mut ids: Vec<i64> = {
        let mut stmt = conn.prepare("SELECT id FROM groups ORDER BY sort_order, id")?;
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let Some(pos) = ids.iter().position(|&id| id == group_id) else {
        return Ok(false);
    };
    let target = pos as i64 + if dir < 0 { -1 } else { 1 };
    if target < 0 || target >= ids.len() as i64 {
        return Ok(false);
    }
    ids.swap(pos, target as usize);
    renumber_groups(conn, &ids)?;
    Ok(true)
}

fn renumber_groups(conn: &Connection, ids: &[i64]) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    {
        let mut stmt = tx.prepare("UPDATE groups SET sort_order = ?1 WHERE id = ?2")?;
        for (i, id) in ids.iter().enumerate() {
            stmt.execute(params![i as i64 + 1, id])?;
        }
    }
    tx.commit()
}

pub fn reorder_groups(conn: &Connection, ids: &[i64]) -> rusqlite::Result<bool> {
    let existing: Vec<i64> = {
        let mut stmt = conn.prepare("SELECT id FROM groups")?;
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if ids.len() != existing.len() {
        return Ok(false);
    }
    let mut a = ids.to_vec();
    let mut b = existing.clone();
    a.sort_unstable();
    b.sort_unstable();
    if a != b {
        return Ok(false);
    }
    renumber_groups(conn, ids)?;
    Ok(true)
}

/* ---------------- channels / urls ---------------- */

pub fn get_channel_urls(conn: &Connection, channel_id: i64) -> rusqlite::Result<Vec<UrlRow>> {
    let mut stmt = conn
        .prepare(
            "SELECT id, url, status, latency, checked_at FROM urls WHERE channel_id = ?1 AND status != 'purged' ORDER BY id",
        )?;
    let rows = stmt.query_map(params![channel_id], |r| {
        Ok(UrlRow {
            id: r.get(0)?,
            url: r.get(1)?,
            status: r.get(2)?,
            latency: r.get(3)?,
            checked_at: r.get(4)?,
        })
    })?;
    rows.collect()
}

pub fn get_channel(conn: &Connection, channel_id: i64) -> rusqlite::Result<Option<ChannelRow>> {
    let row = conn
        .query_row(
            "SELECT c.id, c.name, c.status, c.latency, c.deleted_reason, c.checked_at
             FROM channels c JOIN groups g ON g.id = c.group_id WHERE c.id = ?1",
            params![channel_id],
            |r| {
                Ok(ChannelRow {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    status: r.get(2)?,
                    latency: r.get(3)?,
                    reason: r.get(4)?,
                    checked_at: r.get(5)?,
                    urls: Vec::new(),
                })
            },
        )
        .optional()?;
    match row {
        None => Ok(None),
        Some(mut ch) => {
            ch.urls = get_channel_urls(conn, channel_id)?;
            Ok(Some(ch))
        }
    }
}

pub fn channel_uses_proxy(conn: &Connection, channel_id: i64) -> bool {
    conn.query_row(
        "SELECT g.use_proxy FROM channels c JOIN groups g ON g.id = c.group_id WHERE c.id = ?1",
        params![channel_id],
        |r| r.get::<_, i64>(0),
    )
    .optional()
    .ok()
    .flatten()
    .map(|v| v == 1)
    .unwrap_or(false)
}

pub fn list_channels(conn: &Connection, status: &str) -> rusqlite::Result<Vec<GroupRow>> {
    let mut groups: Vec<GroupRow> = Vec::new();
    let mut index: HashMap<i64, usize> = HashMap::new();
    {
        let mut stmt =
            conn.prepare("SELECT id, name, use_proxy FROM groups ORDER BY sort_order, id")?;
        let rows = stmt.query_map([], |r| {
            Ok(GroupRow {
                id: r.get(0)?,
                name: r.get(1)?,
                use_proxy: r.get(2)?,
                channels: Vec::new(),
            })
        })?;
        for g in rows {
            let g = g?;
            index.insert(g.id, groups.len());
            groups.push(g);
        }
    }

    let mut channels: Vec<(i64, ChannelRow)> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT c.id, c.group_id, c.name, c.status, c.latency, c.deleted_reason, c.checked_at
             FROM channels c JOIN groups g ON g.id = c.group_id
             WHERE c.status = ?1
             ORDER BY g.sort_order, g.id, c.id",
        )?;
        let rows = stmt.query_map(params![status], |r| {
            Ok((
                r.get::<_, i64>(1)?,
                ChannelRow {
                    id: r.get(0)?,
                    name: r.get(2)?,
                    status: r.get(3)?,
                    latency: r.get(4)?,
                    reason: r.get(5)?,
                    checked_at: r.get(6)?,
                    urls: Vec::new(),
                },
            ))
        })?;
        for row in rows {
            channels.push(row?);
        }
    }

    let ids: Vec<i64> = channels.iter().map(|(_, c)| c.id).collect();
    let mut urls: HashMap<i64, Vec<UrlRow>> = HashMap::new();
    if !ids.is_empty() {
        let ph = vec!["?"; ids.len()].join(",");
        let sql = format!(
            "SELECT id, channel_id, url, status, latency, checked_at FROM urls WHERE channel_id IN ({}) AND status != 'purged' ORDER BY id",
            ph
        );
        let mut stmt = conn.prepare(&sql)?;
        let params_refs: Vec<&dyn rusqlite::ToSql> =
            ids.iter().map(|id| id as &dyn rusqlite::ToSql).collect();
        let rows = stmt.query_map(params_refs.as_slice(), |r| {
            Ok((
                r.get::<_, i64>(1)?,
                UrlRow {
                    id: r.get(0)?,
                    url: r.get(2)?,
                    status: r.get(3)?,
                    latency: r.get(4)?,
                    checked_at: r.get(5)?,
                },
            ))
        })?;
        for row in rows {
            let (cid, u) = row?;
            urls.entry(cid).or_default().push(u);
        }
    }

    for (gid, mut ch) in channels {
        ch.urls = urls.remove(&ch.id).unwrap_or_default();
        if let Some(&i) = index.get(&gid) {
            groups[i].channels.push(ch);
        } else {
            let name: String =
                conn.query_row("SELECT name FROM groups WHERE id = ?1", params![gid], |r| {
                    r.get(0)
                })?;
            index.insert(gid, groups.len());
            groups.push(GroupRow {
                id: gid,
                name,
                use_proxy: 0,
                channels: vec![ch],
            });
        }
    }
    Ok(groups)
}

pub fn list_deleted(conn: &Connection) -> rusqlite::Result<Vec<DeletedRow>> {
    let mut list: Vec<DeletedRow> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT c.id, c.name, g.name, c.latency, c.deleted_reason, c.checked_at
             FROM channels c JOIN groups g ON g.id = c.group_id
             WHERE c.status = 'deleted'
             ORDER BY g.sort_order, g.id, c.id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(DeletedRow {
                id: r.get(0)?,
                name: r.get(1)?,
                group: r.get(2)?,
                latency: r.get(3)?,
                reason: r.get(4)?,
                checked_at: r.get(5)?,
                urls: Vec::new(),
            })
        })?;
        for row in rows {
            list.push(row?);
        }
    }
    let ids: Vec<i64> = list.iter().map(|c| c.id).collect();
    let mut urls: HashMap<i64, Vec<UrlRow>> = HashMap::new();
    if !ids.is_empty() {
        let ph = vec!["?"; ids.len()].join(",");
        let sql = format!(
            "SELECT id, channel_id, url, status, latency, checked_at FROM urls WHERE channel_id IN ({}) AND status != 'purged' ORDER BY id",
            ph
        );
        let mut stmt = conn.prepare(&sql)?;
        let refs: Vec<&dyn rusqlite::ToSql> =
            ids.iter().map(|id| id as &dyn rusqlite::ToSql).collect();
        let rows = stmt.query_map(refs.as_slice(), |r| {
            Ok((
                r.get::<_, i64>(1)?,
                UrlRow {
                    id: r.get(0)?,
                    url: r.get(2)?,
                    status: r.get(3)?,
                    latency: r.get(4)?,
                    checked_at: r.get(5)?,
                },
            ))
        })?;
        for row in rows {
            let (cid, u) = row?;
            urls.entry(cid).or_default().push(u);
        }
    }
    for ch in list.iter_mut() {
        ch.urls = urls.remove(&ch.id).unwrap_or_default();
    }
    Ok(list)
}

/* ---------------- blacklist ---------------- */

pub fn blacklist_add(conn: &Connection, kind: &str, value: &str) -> rusqlite::Result<()> {
    let v = value.trim();
    if v.is_empty() {
        return Ok(());
    }
    conn.execute(
        "INSERT OR IGNORE INTO blacklist(type, value) VALUES(?1, ?2)",
        params![kind, v],
    )?;
    Ok(())
}

pub fn blacklist_remove(conn: &Connection, kind: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM blacklist WHERE type = ?1 AND value = ?2",
        params![kind, value.trim()],
    )?;
    Ok(())
}

pub fn blacklist_remove_values(
    conn: &Connection,
    kind: &str,
    values: &[String],
) -> rusqlite::Result<()> {
    if values.is_empty() {
        return Ok(());
    }
    let ph = vec!["?"; values.len()].join(",");
    let sql = format!(
        "DELETE FROM blacklist WHERE type = ?1 AND value IN ({})",
        ph
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut params_vec: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(values.len() + 1);
    params_vec.push(&kind);
    for v in values {
        params_vec.push(v);
    }
    stmt.execute(params_vec.as_slice())?;
    Ok(())
}

pub fn blacklist_lists(
    conn: &Connection,
) -> rusqlite::Result<(
    std::collections::HashSet<String>,
    std::collections::HashSet<String>,
)> {
    let mut channels = std::collections::HashSet::new();
    let mut urls = std::collections::HashSet::new();
    let mut stmt = conn.prepare("SELECT type, value FROM blacklist")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    for row in rows {
        let (t, v) = row?;
        if t == "channel" {
            channels.insert(v);
        } else if t == "url" {
            urls.insert(v);
        }
    }
    Ok((channels, urls))
}

/* ---------------- mutations ---------------- */

pub fn add_channel(
    conn: &Connection,
    group: &str,
    name: &str,
    urls: &[String],
) -> rusqlite::Result<i64> {
    /* 清晰度标记属于播放地址，不应留在频道名里（否则同名频道会被拆开） */
    let name = crate::m3u::normalize_channel_name(name);
    let name = if name.is_empty() {
        "未命名频道".to_string()
    } else {
        name
    };
    let tx = conn.unchecked_transaction()?;
    blacklist_remove(&tx, "channel", &name)?;
    let clean = dedup(urls);
    blacklist_remove_values(&tx, "url", &clean)?;
    let gid = ensure_group(&tx, group)?;
    let existing: Option<i64> = tx
        .query_row(
            "SELECT id FROM channels WHERE group_id = ?1 AND name = ?2",
            params![gid, name],
            |r| r.get(0),
        )
        .optional()?;
    let cid = match existing {
        Some(id) => {
            tx.execute(
                "UPDATE channels SET status = 'active', deleted_reason = NULL WHERE id = ?1",
                params![id],
            )?;
            id
        }
        None => {
            tx.execute(
                "INSERT INTO channels(group_id, name, status) VALUES(?1, ?2, 'active')",
                params![gid, name],
            )?;
            tx.last_insert_rowid()
        }
    };
    {
        /* 手动重新添加会解除黑名单；已存在的 purged 地址行恢复为 active */
        let mut ins = tx.prepare(
            "INSERT INTO urls(channel_id, url, status) VALUES(?1, ?2, 'active')
             ON CONFLICT(channel_id, url) DO UPDATE SET status = 'active', latency = NULL, checked_at = NULL
             WHERE urls.status = 'purged'",
        )?;
        for u in &clean {
            ins.execute(params![cid, u])?;
        }
    }
    tx.commit()?;
    Ok(cid)
}

/// 记录一次频道检查结果。
///
/// 检查只写入延迟与检测时间，**不会自动删除频道或地址**：
/// 不可用 / 超时的地址保留原状态（不会被标记为 `dead`），频道始终保持 `active`。
/// 历史上已软删除（`deleted`）的频道仍按原规则处理：通过检查只提示可手动恢复。
pub fn apply_check(
    conn: &Connection,
    channel_id: i64,
    results: &[UrlCheck],
) -> rusqlite::Result<CheckOutcome> {
    let now = now_str();
    let mut any_ok = false;
    let mut min: Option<i64> = None;
    {
        /* 可用地址记录延迟；失败地址只更新检测时间，状态保持不变 */
        let mut ok_stmt = conn.prepare(
            "UPDATE urls SET status = 'active', latency = ?1, checked_at = ?2
             WHERE channel_id = ?3 AND url = ?4 AND status != 'purged'",
        )?;
        let mut fail_stmt = conn.prepare(
            "UPDATE urls SET latency = NULL, checked_at = ?1
             WHERE channel_id = ?2 AND url = ?3 AND status != 'purged'",
        )?;
        for r in results {
            if r.ok {
                ok_stmt.execute(params![r.ms, now, channel_id, r.url])?;
                any_ok = true;
                if let Some(ms) = r.ms {
                    if min.map(|m| ms < m).unwrap_or(true) {
                        min = Some(ms);
                    }
                }
            } else {
                fail_stmt.execute(params![now, channel_id, r.url])?;
            }
        }
    }

    let cur: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT status, deleted_reason FROM channels WHERE id = ?1",
            params![channel_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((cur_status, cur_reason)) = cur {
        if cur_status == "deleted" {
            let healthy = any_ok && min.map(|m| m <= iptv_slow_ms()).unwrap_or(false);
            if healthy {
                conn.execute(
                    "UPDATE channels SET latency = ?1, checked_at = ?2 WHERE id = ?3",
                    params![min, now, channel_id],
                )?;
                return Ok(CheckOutcome {
                    status: "deleted".to_string(),
                    latency: min,
                    reason: cur_reason,
                    restorable: true,
                });
            }
            let reason = if !any_ok {
                Some("offline".to_string())
            } else if min.map(|m| m > iptv_slow_ms()).unwrap_or(false) {
                Some("slow".to_string())
            } else {
                cur_reason
            };
            conn.execute(
                "UPDATE channels SET latency = ?1, deleted_reason = ?2, checked_at = ?3 WHERE id = ?4",
                params![min, reason, now, channel_id],
            )?;
            return Ok(CheckOutcome {
                status: "deleted".to_string(),
                latency: min,
                reason,
                restorable: false,
            });
        }
    }

    /* 可用频道：只更新延迟，不因超时 / 不可用改变状态或删除地址 */
    conn.execute(
        "UPDATE channels SET status = 'active', deleted_reason = NULL, latency = ?1, checked_at = ?2 WHERE id = ?3",
        params![min, now, channel_id],
    )?;
    Ok(CheckOutcome {
        status: "active".to_string(),
        latency: min,
        reason: None,
        restorable: false,
    })
}

pub fn iptv_slow_ms() -> i64 {
    std::env::var("IPTV_SLOW_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3000)
}

pub fn delete_url(conn: &Connection, url_id: i64) -> rusqlite::Result<bool> {
    let row: Option<(i64, String)> = conn
        .query_row(
            "SELECT channel_id, url FROM urls WHERE id = ?1",
            params![url_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((cid, url)) = row else {
        return Ok(false);
    };
    blacklist_add(conn, "url", &url)?;
    /* 不物理删除：标记为 purged，后续扫描可在数据库内快速跳过 */
    conn.execute(
        "UPDATE urls SET status = 'purged', latency = NULL, checked_at = NULL WHERE id = ?1",
        params![url_id],
    )?;
    let left: i64 = conn.query_row(
        "SELECT COUNT(*) FROM urls WHERE channel_id = ?1 AND status != 'purged'",
        params![cid],
        |r| r.get(0),
    )?;
    if left == 0 {
        conn.execute(
            "UPDATE channels SET status = 'purged', deleted_reason = NULL, latency = NULL, checked_at = NULL WHERE id = ?1",
            params![cid],
        )?;
    }
    Ok(true)
}

pub fn delete_channel(conn: &Connection, channel_id: i64) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    let name: Option<String> = tx
        .query_row(
            "SELECT name FROM channels WHERE id = ?1",
            params![channel_id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(name) = name {
        blacklist_add(&tx, "channel", &name)?;
    }
    {
        let urls: Vec<String> = {
            let mut stmt = tx.prepare("SELECT url FROM urls WHERE channel_id = ?1")?;
            let rows = stmt.query_map(params![channel_id], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for u in urls {
            blacklist_add(&tx, "url", &u)?;
        }
    }
    /* 保留数据库行：统一标记为 purged，扫描时按状态快速跳过 */
    tx.execute(
        "UPDATE urls SET status = 'purged', latency = NULL, checked_at = NULL WHERE channel_id = ?1",
        params![channel_id],
    )?;
    tx.execute(
        "UPDATE channels SET status = 'purged', deleted_reason = NULL, latency = NULL, checked_at = NULL WHERE id = ?1",
        params![channel_id],
    )?;
    tx.commit()
}

pub fn delete_group(conn: &Connection, group_id: i64) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    {
        let mut stmt = tx.prepare("SELECT id, name FROM channels WHERE group_id = ?1")?;
        let rows = stmt.query_map(params![group_id], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        let chans: Vec<(i64, String)> = rows.collect::<rusqlite::Result<_>>()?;
        for (id, name) in chans {
            blacklist_add(&tx, "channel", &name)?;
            let mut u = tx.prepare("SELECT url FROM urls WHERE channel_id = ?1")?;
            let urls = u.query_map(params![id], |r| r.get::<_, String>(0))?;
            for url in urls {
                blacklist_add(&tx, "url", &url?)?;
            }
        }
    }
    /* 频道与地址保留为 purged（不物理删除），只删除分组本身 */
    tx.execute(
        "UPDATE urls SET status = 'purged', latency = NULL, checked_at = NULL
         WHERE channel_id IN (SELECT id FROM channels WHERE group_id = ?1)",
        params![group_id],
    )?;
    tx.execute(
        "UPDATE channels SET status = 'purged', deleted_reason = NULL, latency = NULL, checked_at = NULL WHERE group_id = ?1",
        params![group_id],
    )?;
    tx.execute("DELETE FROM groups WHERE id = ?1", params![group_id])?;
    tx.commit()
}

pub fn move_channel(conn: &Connection, channel_id: i64, to_group: &str) -> rusqlite::Result<bool> {
    let row: Option<(i64, String)> = conn
        .query_row(
            "SELECT group_id, name FROM channels WHERE id = ?1",
            params![channel_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((from_gid, name)) = row else {
        return Ok(false);
    };
    let tx = conn.unchecked_transaction()?;
    let to_gid = ensure_group(&tx, to_group)?;
    if from_gid == to_gid {
        tx.commit()?;
        return Ok(true);
    }
    let target: Option<i64> = tx
        .query_row(
            "SELECT id FROM channels WHERE group_id = ?1 AND name = ?2",
            params![to_gid, name],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(target_id) = target {
        tx.execute(
            "INSERT OR IGNORE INTO urls(channel_id, url) SELECT ?1, url FROM urls WHERE channel_id = ?2",
            params![target_id, channel_id],
        )?;
        tx.execute(
            "DELETE FROM urls WHERE channel_id = ?1",
            params![channel_id],
        )?;
        tx.execute("DELETE FROM channels WHERE id = ?1", params![channel_id])?;
    } else {
        tx.execute(
            "UPDATE channels SET group_id = ?1 WHERE id = ?2",
            params![to_gid, channel_id],
        )?;
    }
    tx.commit()?;
    Ok(true)
}

pub fn restore_channel(conn: &Connection, channel_id: i64) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "UPDATE channels SET status = 'active', deleted_reason = NULL WHERE id = ?1",
        params![channel_id],
    )?;
    if changed == 0 {
        return Ok(false);
    }
    let name: Option<String> = conn
        .query_row(
            "SELECT name FROM channels WHERE id = ?1",
            params![channel_id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(name) = name {
        blacklist_remove(conn, "channel", &name)?;
    }
    let urls: Vec<String> = {
        let mut stmt = conn.prepare("SELECT url FROM urls WHERE channel_id = ?1")?;
        let rows = stmt.query_map(params![channel_id], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    blacklist_remove_values(conn, "url", &urls)?;
    Ok(true)
}

pub fn purge_channel(conn: &Connection, channel_id: i64) -> rusqlite::Result<()> {
    delete_channel(conn, channel_id)
}

/// 数据库检查结果写库：同名可用频道追加，否则新建到「未分组」
pub fn append_available(conn: &Connection, name: &str, urls: &[String]) -> rusqlite::Result<usize> {
    if urls.is_empty() {
        return Ok(0);
    }
    /* 清晰度标记属于播放地址，写入数据库前从频道名中去掉 */
    let name = crate::m3u::normalize_channel_name(name);
    let name = if name.is_empty() {
        "未命名频道".to_string()
    } else {
        name
    };
    let (bl_channel, bl_url) = blacklist_lists(conn)?;
    if bl_channel.contains(&name) {
        return Ok(0);
    }
    let clean: Vec<String> = {
        let mut seen = std::collections::HashSet::new();
        urls.iter()
            .map(|u| u.trim().to_string())
            .filter(|u| {
                (u.starts_with("http://") || u.starts_with("https://"))
                    && !bl_url.contains(u)
                    && seen.insert(u.clone())
            })
            .collect()
    };
    if clean.is_empty() {
        return Ok(0);
    }

    let tx = conn.unchecked_transaction()?;
    let existing: Option<i64> = tx
        .query_row(
            "SELECT c.id FROM channels c JOIN groups g ON g.id = c.group_id
             WHERE c.name = ?1 AND c.status = 'active'
             ORDER BY g.sort_order, g.id, c.id LIMIT 1",
            params![name],
            |r| r.get(0),
        )
        .optional()?;

    let cid;
    let new_urls: Vec<String>;
    if let Some(id) = existing {
        cid = id;
        let have: std::collections::HashSet<String> = {
            let mut stmt = tx.prepare("SELECT url FROM urls WHERE channel_id = ?1")?;
            let rows = stmt.query_map(params![id], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        new_urls = clean.into_iter().filter(|u| !have.contains(u)).collect();
    } else {
        let seen: std::collections::HashSet<String> = {
            let mut stmt = tx.prepare("SELECT url FROM urls")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        new_urls = clean.into_iter().filter(|u| !seen.contains(u)).collect();
        if new_urls.is_empty() {
            tx.commit()?;
            return Ok(0);
        }
        let gid = ensure_group(&tx, DEFAULT_GROUP)?;
        let existing_cid: Option<i64> = tx
            .query_row(
                "SELECT id FROM channels WHERE group_id = ?1 AND name = ?2",
                params![gid, name],
                |r| r.get(0),
            )
            .optional()?;
        cid = match existing_cid {
            Some(id) => {
                tx.execute(
                    "UPDATE channels SET status = 'active', deleted_reason = NULL WHERE id = ?1",
                    params![id],
                )?;
                id
            }
            None => {
                tx.execute(
                    "INSERT INTO channels(group_id, name, status) VALUES(?1, ?2, 'active')",
                    params![gid, name],
                )?;
                tx.last_insert_rowid()
            }
        };
    }

    let mut added = 0usize;
    {
        /* 扫描写入的新可用地址：仅把 purged 行恢复为 active（黑名单已在前面过滤） */
        let mut ins = tx.prepare(
            "INSERT INTO urls(channel_id, url, status) VALUES(?1, ?2, 'active')
             ON CONFLICT(channel_id, url) DO UPDATE SET status = 'active', latency = NULL, checked_at = NULL
             WHERE urls.status = 'purged'",
        )?;
        for u in &new_urls {
            added += ins.execute(params![cid, u])?;
        }
    }
    tx.commit()?;
    Ok(added)
}

/// 待合并频道：(id, 原名称, 状态)
type MergeRow = (i64, String, String);
type MergeBuckets = HashMap<(i64, String), Vec<MergeRow>>;

/// 合并同分组内「归一化后同名」的重复频道：把重复频道的地址迁移到保留频道
/// （active 优先、其次 id 最小），删除重复频道行。返回被合并掉的频道数。
pub fn merge_duplicate_channels(conn: &Connection) -> rusqlite::Result<usize> {
    let mut rows: Vec<(i64, i64, String, String)> = Vec::new();
    {
        let mut stmt = conn.prepare("SELECT id, group_id, name, status FROM channels")?;
        let iter = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        for row in iter {
            rows.push(row?);
        }
    }

    let mut buckets: MergeBuckets = HashMap::new();
    for (id, gid, name, status) in rows {
        let norm = crate::m3u::normalize_channel_name(&name);
        let norm = if norm.is_empty() { name.clone() } else { norm };
        buckets
            .entry((gid, norm))
            .or_default()
            .push((id, name, status));
    }

    let tx = conn.unchecked_transaction()?;
    let mut merged = 0usize;
    for ((_, norm), mut chans) in buckets {
        chans.sort_by_key(|(id, _, status)| (status.as_str() != "active", *id));
        let keep_id = chans[0].0;
        let any_active = chans.iter().any(|(_, _, s)| s == "active");
        for (dup_id, _, _) in chans.iter().skip(1) {
            /* 与保留频道重复的地址直接丢弃，其余迁移到保留频道 */
            tx.execute(
                "DELETE FROM urls WHERE channel_id = ?1
                 AND url IN (SELECT url FROM urls WHERE channel_id = ?2)",
                params![dup_id, keep_id],
            )?;
            tx.execute(
                "UPDATE urls SET channel_id = ?1 WHERE channel_id = ?2",
                params![keep_id, dup_id],
            )?;
            tx.execute("DELETE FROM channels WHERE id = ?1", params![dup_id])?;
            merged += 1;
        }
        tx.execute(
            "UPDATE channels SET name = ?1 WHERE id = ?2",
            params![norm, keep_id],
        )?;
        if any_active {
            tx.execute(
                "UPDATE channels SET status = 'active', deleted_reason = NULL WHERE id = ?1",
                params![keep_id],
            )?;
        }
    }
    tx.commit()?;
    Ok(merged)
}

/// 一次性恢复历史上被检查自动标记为 `dead` 的地址。
/// 现在检查只记录延迟，不再标记删除；恢复后这些链接会重新出现在 `/list.php` 输出中。
pub fn restore_checked_urls(conn: &Connection) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE urls SET status = 'active' WHERE status = 'dead'",
        [],
    )
}

fn dedup(values: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for v in values {
        if !out.iter().any(|x| x == v) {
            out.push(v.clone());
        }
    }
    out
}

/* ---------------- 辅助查询 ---------------- */

pub fn active_channel_count(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COUNT(*) FROM channels WHERE status = 'active'",
        [],
        |r| r.get(0),
    )
}

/// 频道名 → 状态（存在同名可用频道时优先为 active）
pub fn name_status_map(conn: &Connection) -> rusqlite::Result<HashMap<String, String>> {
    let mut out: HashMap<String, String> = HashMap::new();
    let mut stmt = conn.prepare("SELECT name, status FROM channels")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    for row in rows {
        let (name, status) = row?;
        /* purged 视为已删除：文件检查遇到同名频道整行跳过 */
        let mapped = if status == "purged" {
            "deleted".to_string()
        } else {
            status
        };
        match out.get(&name) {
            None => {
                out.insert(name, mapped);
            }
            Some(cur) => {
                if mapped == "active" || cur != "active" {
                    out.insert(name, mapped);
                }
            }
        }
    }
    Ok(out)
}

/// 地址 → 状态（同地址出现在多个频道时，只要有可用的就按可用处理）
pub fn urls_status_map(
    conn: &Connection,
    urls: &[String],
) -> rusqlite::Result<HashMap<String, String>> {
    let mut out: HashMap<String, String> = HashMap::new();
    if urls.is_empty() {
        return Ok(out);
    }
    let ph = vec!["?"; urls.len()].join(",");
    let sql = format!("SELECT url, status FROM urls WHERE url IN ({})", ph);
    let mut stmt = conn.prepare(&sql)?;
    let refs: Vec<&dyn rusqlite::ToSql> = urls.iter().map(|u| u as &dyn rusqlite::ToSql).collect();
    let rows = stmt.query_map(refs.as_slice(), |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (url, status) = row?;
        let st = if status == "active" { "active" } else { "dead" };
        match out.get(&url) {
            None => {
                out.insert(url, st.to_string());
            }
            Some(cur) => {
                if st == "active" || cur != "active" {
                    out.insert(url, st.to_string());
                }
            }
        }
    }
    Ok(out)
}

/* ---------------- 首次迁移 available.txt ---------------- */

pub fn migrate_available_txt(conn: &Connection, file: &Path) -> rusqlite::Result<bool> {
    if setting_get(conn, "migrated_txt")?.is_some() {
        return Ok(false);
    }
    let count: i64 = conn.query_row("SELECT COUNT(*) FROM channels", [], |r| r.get(0))?;
    if count == 0 && file.is_file() {
        if let Ok(bytes) = std::fs::read(file) {
            let content = crate::m3u::decode_bytes(&bytes);
            let parsed = crate::m3u::parse_available_txt(&content);
            let tx = conn.unchecked_transaction()?;
            for (gname, channels) in parsed {
                let gid = ensure_group(&tx, &gname)?;
                for (cname, urls) in channels {
                    tx.execute(
                        "INSERT INTO channels(group_id, name, status) VALUES(?1, ?2, 'active')",
                        params![gid, cname],
                    )?;
                    let cid = tx.last_insert_rowid();
                    let mut ins =
                        tx.prepare("INSERT OR IGNORE INTO urls(channel_id, url) VALUES(?1, ?2)")?;
                    for u in urls {
                        ins.execute(params![cid, u])?;
                    }
                }
            }
            tx.commit()?;
        }
    }
    setting_set(conn, "migrated_txt", "1")?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db() -> (Db, PathBuf) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "iptv-test-{}-{}-{}.db",
            std::process::id(),
            chrono::Local::now().timestamp_nanos_opt().unwrap_or(0),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_file(&path);
        (Db::open(&path).expect("open db"), path)
    }

    #[test]
    fn add_channel_and_blacklist() {
        let (db, path) = temp_db();
        db.with(|c| {
            let cid = add_channel(
                c,
                "未分组",
                "频道1",
                &["http://a/1".into(), "http://a/1".into()],
            )
            .unwrap();
            let urls = get_channel_urls(c, cid).unwrap();
            assert_eq!(urls.len(), 1);
            assert!(!channel_uses_proxy(c, cid));
            let name = get_channel(c, cid).unwrap().unwrap().name;
            assert_eq!(name, "频道1");
            delete_channel(c, cid).unwrap();
            /* 彻底删除不物理删除：频道与地址保留为 purged */
            let purged = get_channel(c, cid).unwrap().unwrap();
            assert_eq!(purged.status, "purged");
            /* purged 地址行保留在数据库中，但不再出现在频道 URL 列表里 */
            assert!(purged.urls.is_empty());
            let raw: (i64, String) = c
                .query_row(
                    "SELECT COUNT(*), MAX(status) FROM urls WHERE channel_id = ?1",
                    params![cid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(raw.0, 1);
            assert_eq!(raw.1, "purged");
            let map = urls_status_map(c, &["http://a/1".to_string()]).unwrap();
            assert_eq!(map.get("http://a/1").map(|s| s.as_str()), Some("dead"));
            let names = name_status_map(c).unwrap();
            assert_eq!(names.get("频道1").map(|s| s.as_str()), Some("deleted"));
            let (bl_ch, bl_url) = blacklist_lists(c).unwrap();
            assert!(bl_ch.contains("频道1"));
            assert!(bl_url.contains("http://a/1"));
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn apply_check_keeps_channels_and_links() {
        let (db, path) = temp_db();
        db.with(|c| {
            /* 延迟超过阈值：只记录延迟，频道和地址都保留 */
            let slow = add_channel(c, "未分组", "慢频道", &["http://a/slow".into()]).unwrap();
            let out = apply_check(
                c,
                slow,
                &[UrlCheck {
                    url: "http://a/slow".into(),
                    ok: true,
                    ms: Some(9000),
                }],
            )
            .unwrap();
            assert_eq!(out.status, "active");
            assert_eq!(out.reason, None);
            assert_eq!(out.latency, Some(9000));
            assert_eq!(
                get_channel(c, slow).unwrap().unwrap().status.as_str(),
                "active"
            );
            let urls = get_channel_urls(c, slow).unwrap();
            assert_eq!(urls[0].status, "active");
            assert_eq!(urls[0].latency, Some(9000));
            assert!(urls[0].checked_at.is_some());

            /* 地址不可用：频道保持 active，地址也不标记 dead */
            let offline = add_channel(c, "未分组", "坏频道", &["http://a/dead".into()]).unwrap();
            let out = apply_check(
                c,
                offline,
                &[UrlCheck {
                    url: "http://a/dead".into(),
                    ok: false,
                    ms: None,
                }],
            )
            .unwrap();
            assert_eq!(out.status, "active");
            assert_eq!(out.reason, None);
            assert_eq!(out.latency, None);
            let urls = get_channel_urls(c, offline).unwrap();
            assert_eq!(urls[0].status, "active");
            assert!(urls[0].latency.is_none());
            assert!(urls[0].checked_at.is_some());

            /* 两个频道都仍在可用列表中 */
            let active = list_channels(c, "active")?;
            let ids: Vec<i64> = active
                .iter()
                .flat_map(|g| g.channels.iter().map(|ch| ch.id))
                .collect();
            assert!(ids.contains(&slow));
            assert!(ids.contains(&offline));

            /* 历史软删除频道：保持 deleted，通过检查只提示可手动恢复 */
            c.execute(
                "UPDATE channels SET status = 'deleted', deleted_reason = 'offline' WHERE id = ?1",
                params![offline],
            )?;
            let out = apply_check(
                c,
                offline,
                &[UrlCheck {
                    url: "http://a/dead".into(),
                    ok: true,
                    ms: Some(120),
                }],
            )
            .unwrap();
            assert_eq!(out.status, "deleted");
            assert!(out.restorable);
            assert_eq!(
                get_channel(c, offline).unwrap().unwrap().status.as_str(),
                "deleted"
            );
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn append_available_skips_blacklist_and_dedupes() {
        let (db, path) = temp_db();
        db.with(|c| {
            blacklist_add(c, "url", "http://x/blocked")?;
            let added = append_available(
                c,
                "新频道",
                &["http://x/1".into(), "http://x/blocked".into()],
            )?;
            assert_eq!(added, 1);
            let added = append_available(c, "新频道", &["http://x/1".into()])?;
            assert_eq!(added, 0);
            let groups = list_channels(c, "active")?;
            let ch = groups
                .iter()
                .flat_map(|g| g.channels.iter())
                .find(|ch| ch.name == "新频道")
                .unwrap();
            assert_eq!(ch.urls.len(), 1);
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn duplicate_quality_channels_are_merged() {
        let (db, path) = temp_db();
        db.with(|c| {
            let gid = ensure_group(c, "卫视")?;
            c.execute(
                "INSERT INTO channels(group_id, name, status)
                 VALUES(?1, '山东卫视[1920*1080]', 'active')",
                params![gid],
            )?;
            let a = c.last_insert_rowid();
            c.execute(
                "INSERT INTO channels(group_id, name, status)
                 VALUES(?1, '山东卫视[768*576]', 'active')",
                params![gid],
            )?;
            let b = c.last_insert_rowid();
            c.execute(
                "INSERT INTO urls(channel_id, url) VALUES(?1, 'http://a/1')",
                params![a],
            )?;
            c.execute(
                "INSERT INTO urls(channel_id, url) VALUES(?1, 'http://a/2')",
                params![b],
            )?;
            c.execute(
                "INSERT INTO urls(channel_id, url) VALUES(?1, 'http://a/1')",
                params![b],
            )?;

            assert_eq!(merge_duplicate_channels(c)?, 1);
            let rows: Vec<(i64, String)> = {
                let mut stmt =
                    c.prepare("SELECT id, name FROM channels WHERE group_id = ?1 ORDER BY id")?;
                let it = stmt.query_map(params![gid], |r| Ok((r.get(0)?, r.get(1)?)))?;
                it.collect::<rusqlite::Result<_>>()?
            };
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].0, a);
            assert_eq!(rows[0].1, "山东卫视");
            let mut urls: Vec<String> =
                get_channel_urls(c, a)?.into_iter().map(|u| u.url).collect();
            urls.sort();
            assert_eq!(
                urls,
                vec!["http://a/1".to_string(), "http://a/2".to_string()]
            );
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn group_proxy_flag_roundtrip() {
        let (db, path) = temp_db();
        db.with(|c| {
            let gid = ensure_group(c, "代理组")?;
            assert!(set_group_proxy(c, gid, true)?);
            let groups = list_channels(c, "active")?;
            assert!(groups
                .iter()
                .any(|g| g.name == "代理组" && g.use_proxy == 1));
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_file(&path);
    }
}
