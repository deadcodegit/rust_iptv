//! 运行配置：根目录、数据库路径、监听地址与阈值

use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Config {
    pub root: PathBuf,
    pub db_path: PathBuf,
    pub addr: String,
    /// 文件检查单地址超时（毫秒）
    pub probe_ms: u64,
    /// 频道延迟阈值（毫秒）；超过仅标记为异常，不会自动删除
    pub slow_ms: i64,
    /// 频道测速单地址超时（毫秒）
    pub channel_ms: u64,
    /// 代理连通性测试超时（毫秒）
    pub proxy_test_ms: u64,
    /// 文件扫描并发探测数
    pub scan_workers: usize,
}

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

/// 词法规范化路径：展开 `.` 与 `..`，不访问文件系统（避免 Windows `\\?\` 前缀）
fn normalize_path(path: PathBuf) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

impl Config {
    pub fn load() -> Self {
        let root = normalize_path(
            std::env::var("IPTV_ROOT")
                .map(PathBuf::from)
                .unwrap_or_else(|_| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))),
        );
        let db_path = std::env::var("IPTV_DB")
            .map(PathBuf::from)
            .unwrap_or_else(|_| root.join("data").join("iptv.db"));
        let addr = std::env::var("IPTV_ADDR").unwrap_or_else(|_| "127.0.0.1:8090".to_string());
        Self {
            root,
            db_path,
            addr,
            probe_ms: env_u64("IPTV_FILE_PROBE_MS", 8000),
            slow_ms: std::env::var("IPTV_SLOW_MS")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(3000),
            channel_ms: env_u64("IPTV_CHANNEL_PROBE_MS", 6000),
            proxy_test_ms: env_u64("IPTV_PROXY_TEST_MS", 12000),
            scan_workers: env_u64("IPTV_SCAN_WORKERS", 8).max(1) as usize,
        }
    }

    /// 以命令行参数覆盖（`--root` / `--port`）
    pub fn apply_cli(&mut self, root: Option<PathBuf>, port: Option<u16>) {
        if let Some(root) = root {
            let root = normalize_path(root);
            self.db_path = root.join("data").join("iptv.db");
            self.root = root;
        }
        if let Some(port) = port {
            let host = self
                .addr
                .rsplit_once(':')
                .map(|(h, _)| h.to_string())
                .unwrap_or_else(|| "127.0.0.1".to_string());
            self.addr = format!("{}:{}", host, port);
        }
    }

    pub fn list_dir(&self) -> PathBuf {
        self.root.join("list")
    }

    pub fn pending_dir(&self) -> PathBuf {
        self.list_dir().join("pending")
    }

    pub fn data_dir(&self) -> PathBuf {
        self.root.join("data")
    }

    pub fn assets_dir(&self) -> PathBuf {
        self.root.join("assets")
    }

    pub fn scan_status_path(&self) -> PathBuf {
        self.data_dir().join("scan_status.json")
    }

    /// 每日扫描的逐文件明细（供页面点击文件查看）
    pub fn scan_results_path(&self) -> PathBuf {
        self.data_dir().join("scan_results.json")
    }

    pub fn scan_lock_path(&self) -> PathBuf {
        self.data_dir().join("scan.lock")
    }

    pub fn scan_bat_path(&self) -> PathBuf {
        self.data_dir().join("scan_run.bat")
    }

    /// 绝对路径 → 相对根目录的路径（统一 `/`）
    pub fn rel_path(&self, abs: &Path) -> String {
        let norm = abs.to_string_lossy().replace('\\', "/");
        let root = self.root.to_string_lossy().replace('\\', "/");
        let root = root.trim_end_matches('/');
        if let Some(rest) = norm.strip_prefix(root) {
            rest.trim_start_matches('/').to_string()
        } else {
            norm
        }
    }

    /// 把相对路径解析为 `list/` 目录内的文件（拒绝越界路径）
    pub fn resolve_list_file(&self, rel: &str) -> Option<PathBuf> {
        let rel = rel.trim().replace('\\', "/");
        if rel.is_empty() {
            return None;
        }
        let rel = rel.trim_start_matches('/');
        // 只接受 list/ 或 list/pending/ 前缀
        if !(rel == "list" || rel.starts_with("list/")) {
            return None;
        }
        let mut out = self.root.clone();
        for part in rel.split('/') {
            if part.is_empty() || part == "." || part == ".." {
                return None;
            }
            out.push(part);
        }
        let list = self.list_dir();
        if !out.starts_with(&list) || !out.is_file() {
            return None;
        }
        Some(out)
    }

    pub fn is_pending(&self, abs: &Path) -> bool {
        abs.starts_with(self.pending_dir())
    }
}
