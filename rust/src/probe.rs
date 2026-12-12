//! 地址探测：可用性 + 延迟，可经 HTTP / SOCKS5 代理，失败重试一次

use crate::db::ProxyConfig;
use futures_util::StreamExt;
use serde::Serialize;
use std::time::{Duration, Instant};

pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0 Safari/537.36";

#[derive(Serialize, Clone, Debug, Default)]
pub struct ProbeResult {
    pub url: String,
    pub ok: bool,
    pub ms: Option<i64>,
    pub http_code: u16,
    pub error: String,
    pub timeout: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub slow: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub db_skip: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub db_status: Option<String>,
    #[serde(skip_serializing_if = "is_false")]
    pub bl_skip: bool,
}

fn is_false(v: &bool) -> bool {
    !*v
}

pub fn is_http_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// 百分号编码（与 PHP rawurlencode 一致）
pub fn raw_urlencode(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// 代理地址（含认证信息，SOCKS5 使用远端 DNS）
pub fn proxy_url_with_auth(cfg: &ProxyConfig) -> String {
    let scheme = if cfg.proxy_type == "socks5" {
        "socks5h"
    } else {
        "http"
    };
    if cfg.user.is_empty() {
        format!("{}://{}:{}", scheme, cfg.host, cfg.port)
    } else {
        format!(
            "{}://{}:{}@{}:{}",
            scheme,
            raw_urlencode(&cfg.user),
            raw_urlencode(&cfg.pass),
            cfg.host,
            cfg.port
        )
    }
}

pub struct Prober {
    base: reqwest::Client,
    proxies: std::sync::Mutex<std::collections::HashMap<String, reqwest::Client>>,
}

impl Default for Prober {
    fn default() -> Self {
        Self::new()
    }
}

impl Prober {
    pub fn new() -> Self {
        let base = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .user_agent(USER_AGENT)
            .redirect(reqwest::redirect::Policy::limited(3))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            base,
            proxies: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// 按代理配置复用 Client（同一代理只创建一次）
    fn client_for(&self, proxy: Option<&ProxyConfig>) -> reqwest::Client {
        let Some(cfg) = proxy else {
            return self.base.clone();
        };
        if !cfg.ready() {
            return self.base.clone();
        }
        let key = proxy_url_with_auth(cfg);
        {
            let guard = self.proxies.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(c) = guard.get(&key) {
                return c.clone();
            }
        }
        let built = match reqwest::Proxy::all(&key) {
            Ok(p) => reqwest::Client::builder()
                .danger_accept_invalid_certs(true)
                .user_agent(USER_AGENT)
                .redirect(reqwest::redirect::Policy::limited(3))
                .proxy(p)
                .build()
                .unwrap_or_else(|_| self.base.clone()),
            Err(_) => self.base.clone(),
        };
        self.proxies
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, built.clone());
        built
    }

    /// 探测单个地址
    pub async fn probe(
        &self,
        url: &str,
        timeout_ms: u64,
        proxy: Option<&ProxyConfig>,
    ) -> ProbeResult {
        let url = url.trim().to_string();
        let start = Instant::now();
        let mut out = ProbeResult {
            url: url.clone(),
            ok: false,
            ms: Some(0),
            http_code: 0,
            error: String::new(),
            timeout: false,
            slow: false,
            db_skip: false,
            db_status: None,
            bl_skip: false,
        };
        if !is_http_url(&url) {
            out.error = "不支持的协议".to_string();
            return out;
        }
        let timeout_ms = if timeout_ms > 0 { timeout_ms } else { 6000 };
        let total = Duration::from_millis(timeout_ms);

        let client = self.client_for(proxy);
        let req = client.get(&url);

        let resp = match tokio::time::timeout(total, req.send()).await {
            Err(_) => {
                out.timeout = true;
                out.error = format!("超过 {} ms 未响应，已终止检查", timeout_ms);
                out.ms = Some(start.elapsed().as_millis() as i64);
                return out;
            }
            Ok(Err(e)) => {
                out.error = brief_error(&e);
                out.ms = Some(start.elapsed().as_millis() as i64);
                return out;
            }
            Ok(Ok(r)) => r,
        };

        let code = resp.status().as_u16();
        out.http_code = code;
        let remain = total
            .saturating_sub(start.elapsed())
            .max(Duration::from_millis(1));

        // 读取首块正文即中止（直播流不会结束）；读不到正文但连接正常结束也算可用
        let mut stream = resp.bytes_stream();
        let first = tokio::time::timeout(remain, stream.next()).await;
        match first {
            Err(_) => {
                out.timeout = true;
                out.error = format!("超过 {} ms 未响应，已终止检查", timeout_ms);
            }
            Ok(None) => {
                out.ok = (200..400).contains(&code);
                if !out.ok {
                    out.error = if code > 0 {
                        format!("HTTP {}", code)
                    } else {
                        "无法连接".to_string()
                    };
                }
            }
            Ok(Some(Ok(_chunk))) => {
                out.ok = (200..400).contains(&code);
                if !out.ok {
                    out.error = format!("HTTP {}", code);
                }
            }
            Ok(Some(Err(e))) => {
                out.error = brief_error(&e);
            }
        }
        out.ms = Some(start.elapsed().as_millis() as i64);
        out
    }

    /// 失败重试一次（明确超时的不再重试）
    pub async fn probe_retry(
        &self,
        url: &str,
        timeout_ms: u64,
        proxy: Option<&ProxyConfig>,
    ) -> ProbeResult {
        let first = self.probe(url, timeout_ms, proxy).await;
        if first.ok || first.timeout {
            return first;
        }
        self.probe(url, timeout_ms, proxy).await
    }
}

fn brief_error(e: &reqwest::Error) -> String {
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
