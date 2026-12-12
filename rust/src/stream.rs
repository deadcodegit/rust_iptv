//! 播放转发：
//! - `/proxy_stream.php?u=<地址>&p=1` 经代理服务器获取（`p=0`/缺省保留旧直连行为）
//! - `/relay_stream.php?u=<地址>` 服务器直连源站转发（不经过代理，用于规避浏览器跨域限制）
//! - m3u8 清单会被缓冲并改写，使子清单 / 分片 / URI 属性继续走同一条转发路由
//! - HTTP-FLV 直播（无 Content-Length）会循环重连上游并去掉后续连接的 FLV 头，
//!   把源站周期性断开的短连接续接成一条连续流（否则播放器收到 EOF 就会停止）
//! - 其它媒体透传状态码与常用响应头，支持 Range

use crate::db;
use crate::AppState;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::{Bytes, BytesMut};
use futures_util::stream::{self, BoxStream};
use futures_util::StreamExt;
use regex::Regex;
use serde::Deserialize;
use std::sync::OnceLock;
use std::time::Duration;

#[derive(Deserialize)]
pub struct StreamQuery {
    pub u: Option<String>,
    pub p: Option<String>,
}

fn fail(msg: &str, status: StatusCode) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        msg.to_string(),
    )
        .into_response()
}

/// `/proxy_stream.php`：按 `p=1` 走代理；`p=0` 或未带参数时保持旧的直连行为
pub async fn handle(
    State(app): State<AppState>,
    Query(q): Query<StreamQuery>,
    headers: HeaderMap,
) -> Response {
    let target = q.u.unwrap_or_default().trim().to_string();
    let use_proxy = q.p.as_deref() == Some("1");
    /* 代理播放属于「海外模式」：没解锁就不允许经代理转发 */
    if use_proxy && !crate::auth::overseas_unlocked(&app, &headers) {
        return fail("海外模式未开启：请先在播放页输入密码", StatusCode::FORBIDDEN);
    }
    stream_response(app, target, use_proxy, headers).await
}

/// `/relay_stream.php`：服务器直连源站并转发（不经过代理）
pub async fn relay_handle(
    State(app): State<AppState>,
    Query(q): Query<StreamQuery>,
    headers: HeaderMap,
) -> Response {
    let target = q.u.unwrap_or_default().trim().to_string();
    stream_response(app, target, false, headers).await
}

async fn stream_response(
    app: AppState,
    target: String,
    use_proxy: bool,
    headers: HeaderMap,
) -> Response {
    if !crate::probe::is_http_url(&target) {
        return fail("无效的转发地址", StatusCode::BAD_REQUEST);
    }

    let proxy = if use_proxy {
        let cfg = app.db.with(|c| Ok(db::proxy_get(c))).unwrap_or_default();
        if !cfg.ready() {
            return fail(
                "该分组已启用代理，但代理服务器尚未配置（proxy.php）",
                StatusCode::BAD_GATEWAY,
            );
        }
        Some(cfg)
    } else {
        None
    };

    let client = app.stream_client_for(proxy.as_ref());
    let mut req = client.get(&target);
    if let Some(range) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        req = req.header(header::RANGE, range);
    }

    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            return fail(
                &format!("转发失败：{}", short_err(&e)),
                StatusCode::BAD_GATEWAY,
            )
        }
    };

    let status = resp.status();
    let upstream_headers = resp.headers().clone();
    let content_type = upstream_headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let looks_manifest = content_type.to_ascii_lowercase().contains("mpegurl");

    if looks_manifest {
        match resp.bytes().await {
            Ok(bytes) => {
                let text = crate::m3u::decode_bytes(&bytes);
                if status.as_u16() >= 400 {
                    return fail(
                        &format!("上游返回 HTTP {}", status.as_u16()),
                        StatusCode::BAD_GATEWAY,
                    );
                }
                let body = rewrite_m3u8(&text, &target, use_proxy);
                return no_cache_headers(
                    (
                        [(
                            header::CONTENT_TYPE,
                            "application/vnd.apple.mpegurl; charset=utf-8",
                        )],
                        body,
                    )
                        .into_response(),
                );
            }
            Err(e) => {
                return fail(
                    &format!("获取播放清单失败：{}", short_err(&e)),
                    StatusCode::BAD_GATEWAY,
                )
            }
        }
    }

    let mut stream = resp.bytes_stream();
    // 预读第一块，识别不带 Content-Type 的 m3u8
    let first = match stream.next().await {
        None => {
            return forward_headers(
                StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::OK),
                &upstream_headers,
                Body::empty(),
            );
        }
        Some(Err(e)) => {
            return fail(
                &format!("转发失败：{}", short_err(&e)),
                StatusCode::BAD_GATEWAY,
            )
        }
        Some(Ok(chunk)) => chunk,
    };

    let head = strip_bom(&first);
    if head.starts_with("#EXTM3U") {
        let mut buf = first.to_vec();
        while let Some(next) = stream.next().await {
            match next {
                Ok(chunk) => buf.extend_from_slice(&chunk),
                Err(e) => {
                    return fail(
                        &format!("获取播放清单失败：{}", short_err(&e)),
                        StatusCode::BAD_GATEWAY,
                    )
                }
            }
        }
        let text = crate::m3u::decode_bytes(&buf);
        let body = rewrite_m3u8(&text, &target, use_proxy);
        return no_cache_headers(
            (
                [(
                    header::CONTENT_TYPE,
                    "application/vnd.apple.mpegurl; charset=utf-8",
                )],
                body,
            )
                .into_response(),
        );
    }

    /* HTTP-FLV 直播：源站经常每推送一小段就主动断开（Connection: close），
       浏览器侧的 mpegts.js 收到 EOF 后会直接卡住。这里把上游连接循环续接，
       对后续连接只丢弃开头的 FLV 头，并始终在完整的 tag 边界转发。 */
    let range_requested = headers.contains_key(header::RANGE);
    let has_content_length = upstream_headers.contains_key(header::CONTENT_LENGTH);
    let is_flv = content_type.to_ascii_lowercase().contains("flv") || first.starts_with(b"FLV");
    if is_flv && !range_requested && !has_content_length {
        let initial: UpstreamStream = Box::pin(
            stream::once(async move { Ok::<Bytes, reqwest::Error>(first) }).chain(stream),
        );
        let stitched = flv_stitch_stream(initial, client, target.clone());
        let mut out = forward_headers(
            StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::OK),
            &upstream_headers,
            Body::from_stream(stitched),
        );
        if !out.headers().contains_key(header::CONTENT_TYPE) {
            out.headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static("video/x-flv"));
        }
        return out;
    }

    let rest = stream.map(|r| r.map_err(|e| std::io::Error::other(e.to_string())));
    let body_stream =
        futures_util::stream::once(async move { Ok::<_, std::io::Error>(first) }).chain(rest);
    forward_headers(
        StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::OK),
        &upstream_headers,
        Body::from_stream(body_stream),
    )
}

/* ---------------- HTTP-FLV 直播续接 ---------------- */

/// 单个 FLV tag 的合法上限（视频关键帧通常几十 KB，8 MiB 已远大于正常值）
const MAX_FLV_TAG: usize = 8 * 1024 * 1024;
/// 连续多次重连都拿不到数据时结束响应，交给播放器切换到下一个地址
const MAX_FLV_RECONNECTS: u32 = 5;
/// 重连后首个音视频 tag 的时间戳接近 0（且上一段已走远），视为点播文件从头重放。
/// 直播 CDN 重连会从当前 GOP 起点续播，时间戳只回退几秒，不能据此判定。
const FLV_RESTART_ZERO_MS: u32 = 10_000;
const FLV_RESTART_LAST_MS: u32 = 60_000;

type UpstreamStream = BoxStream<'static, Result<Bytes, reqwest::Error>>;

enum FlvStep {
    /// 一个可以原样转发的完整单元（FLV 头或一个完整 tag）
    Unit(Bytes),
    /// 数据还不够，继续读取
    NeedMore,
    /// 当前连接的数据不是 FLV（通常是错误页），需要重新连接
    Bad,
}

/// 按 FLV tag 切分字节流。第一个连接转发 FLV 头，后续连接的头直接丢弃，
/// 这样上游断开重连后，浏览器侧看到的仍是一条合法的连续 FLV 流。
#[derive(Default)]
struct FlvParser {
    buf: BytesMut,
    skip_header: bool,
    header_sent: bool,
}

impl FlvParser {
    fn new() -> Self {
        Self {
            buf: BytesMut::new(),
            skip_header: true,
            header_sent: false,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    /// 当前连接结束：丢弃末尾未完整的 tag，下一个连接需要重新处理 FLV 头
    fn reset_connection(&mut self) {
        self.buf.clear();
        self.skip_header = true;
    }

    fn next_unit(&mut self) -> FlvStep {
        if self.skip_header {
            if self.buf.len() < 13 {
                return FlvStep::NeedMore;
            }
            if &self.buf[0..3] != b"FLV" {
                return FlvStep::Bad;
            }
            let data_offset = u32::from_be_bytes([
                self.buf[5], self.buf[6], self.buf[7], self.buf[8],
            ]) as usize;
            let skip = data_offset.saturating_add(4);
            if !(13..=1024).contains(&skip) {
                return FlvStep::Bad;
            }
            if self.buf.len() < skip {
                return FlvStep::NeedMore;
            }
            let header = self.buf.split_to(skip).freeze();
            self.skip_header = false;
            if !self.header_sent {
                self.header_sent = true;
                return FlvStep::Unit(header);
            }
            /* 后续连接：头丢弃，继续解析后面的 tag */
        }

        if self.buf.len() < 11 {
            return FlvStep::NeedMore;
        }
        let tag_size = ((self.buf[1] as usize) << 16)
            | ((self.buf[2] as usize) << 8)
            | (self.buf[3] as usize);
        if tag_size > MAX_FLV_TAG {
            return FlvStep::Bad;
        }
        let total = 11 + tag_size + 4;
        if self.buf.len() < total {
            return FlvStep::NeedMore;
        }
        FlvStep::Unit(self.buf.split_to(total).freeze())
    }
}

/// FLV tag 头里的绝对时间戳（毫秒）：bytes[4..7] 为大端低 24 位，byte[7] 为高 8 位
fn tag_timestamp(tag: &[u8]) -> u32 {
    if tag.len() < 8 {
        return 0;
    }
    ((tag[4] as u32) << 16)
        | ((tag[5] as u32) << 8)
        | (tag[6] as u32)
        | ((tag[7] as u32) << 24)
}

struct FlvStitch {
    client: reqwest::Client,
    target: String,
    body: Option<UpstreamStream>,
    parser: FlvParser,
    failures: u32,
    got_data: bool,
    /// 已转发媒体 tag 的最大时间戳（仅用于点播重放判断）
    last_ts: Option<u32>,
    /// 音/视频各自已转发的最大时间戳（去重必须按轨道分开，
    /// 否则同一毫秒的音频会让紧随其后的视频帧被误删，参考帧断裂导致解码错误）
    last_audio_ts: Option<u32>,
    last_video_ts: Option<u32>,
    check_restart: bool,
    /// 重连时上一段各轨道的最后时间戳；新连接里 ≤ 它的媒体是重复内容
    resume_audio: Option<u32>,
    resume_video: Option<u32>,
    /// 上游连接序号（仅用于日志排查）
    conn: u32,
}

async fn reopen_flv(client: reqwest::Client, target: String) -> Result<UpstreamStream, ()> {
    let resp = client.get(&target).send().await.map_err(|_| ())?;
    if !resp.status().is_success() {
        return Err(());
    }
    Ok(Box::pin(resp.bytes_stream()))
}

fn flv_stitch_stream(
    initial: UpstreamStream,
    client: reqwest::Client,
    target: String,
) -> impl futures_util::Stream<Item = Result<Bytes, std::io::Error>> + Send {
    let state = FlvStitch {
        client,
        target,
        body: Some(initial),
        parser: FlvParser::new(),
        failures: 0,
        got_data: false,
        last_ts: None,
        last_audio_ts: None,
        last_video_ts: None,
        check_restart: false,
        resume_audio: None,
        resume_video: None,
        conn: 1,
    };
    stream::unfold(state, |mut st| async move {
        loop {
            match st.parser.next_unit() {
                FlvStep::Unit(unit) => {
                    /* 只对音视频 tag（类型 8/9）处理时间戳，跳过 FLV 头与脚本 tag */
                    let is_media = matches!(unit.first().copied(), Some(8) | Some(9));
                    if is_media && unit.len() >= 11 {
                        let ts = tag_timestamp(&unit);
                        /* 重连后时间戳从 0 附近重新开始，且上一段已走远：点播文件从头重放，停止续接 */
                        if st.check_restart {
                            st.check_restart = false;
                            if ts < FLV_RESTART_ZERO_MS {
                                if let Some(last) = st.last_ts {
                                    if last >= FLV_RESTART_LAST_MS {
                                        tracing::debug!("FLV 续接结束：时间戳回到 {}（上一段 {}），不是直播", ts, last);
                                        return None;
                                    }
                                }
                            }
                        }
                        /* 上游重连会从缓存窗口开头重发：按轨道丢弃时间戳不新的重复媒体，
                           从第一个更新的包继续（它的参考帧上一段已经发给客户端）。
                           这样时间轴连续，不会因为等关键帧而整段跳过内容。 */
                        let is_audio = unit.first().copied() == Some(8);
                        let resume = if is_audio {
                            st.resume_audio
                        } else {
                            st.resume_video
                        };
                        if let Some(resume) = resume {
                            if ts <= resume {
                                continue;
                            }
                            tracing::debug!(
                                "FLV 续接：连接 {} {} 从时间戳 {} 继续（上一段 {}）",
                                st.conn,
                                if is_audio { "音频" } else { "视频" },
                                ts,
                                resume
                            );
                            if is_audio {
                                st.resume_audio = None;
                            } else {
                                st.resume_video = None;
                            }
                        }
                        if is_audio {
                            st.last_audio_ts = Some(st.last_audio_ts.map_or(ts, |v| v.max(ts)));
                        } else {
                            st.last_video_ts = Some(st.last_video_ts.map_or(ts, |v| v.max(ts)));
                        }
                        st.last_ts = Some(st.last_ts.map_or(ts, |v| v.max(ts)));
                    }
                    return Some((Ok(unit), st));
                }
                FlvStep::Bad => {
                    if !st.parser.header_sent {
                        /* 首个连接就不是 FLV，没有可转发的数据，直接结束 */
                        tracing::debug!("FLV 续接结束：首个响应不是 FLV");
                        return None;
                    }
                    /* 重连拿到错误页：丢弃并计入失败，避免无间隔地反复重连 */
                    tracing::debug!("FLV 续接：上游返回的不是 FLV 数据，重新连接");
                    st.parser.reset_connection();
                    st.body = None;
                    st.got_data = false;
                    st.failures += 1;
                }
                FlvStep::NeedMore => {}
            }

            let next = match st.body.as_mut() {
                Some(body) => Some(body.next().await),
                None => None,
            };
            match next {
                Some(Some(Ok(chunk))) => {
                    st.got_data = true;
                    st.parser.push(&chunk);
                    continue;
                }
                Some(_) => {
                    /* 当前连接结束（正常 EOF 或读错误） */
                    st.body = None;
                    st.parser.reset_connection();
                    if st.got_data {
                        st.failures = 0;
                    } else {
                        st.failures += 1;
                    }
                    st.got_data = false;
                    continue;
                }
                None => {}
            }

            if st.failures >= MAX_FLV_RECONNECTS {
                tracing::debug!("FLV 续接结束：连续 {} 次重连失败", st.failures);
                return None;
            }
            if st.failures > 0 {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            match reopen_flv(st.client.clone(), st.target.clone()).await {
                Ok(body) => {
                    st.conn += 1;
                    tracing::debug!(
                        "FLV 续接：连接 {} 重新请求上游（上一段 {}）",
                        st.conn,
                        st.last_ts.map(|v| v.to_string()).unwrap_or_else(|| "-".into())
                    );
                    st.body = Some(body);
                    st.check_restart = true;
                    st.resume_audio = st.last_audio_ts;
                    st.resume_video = st.last_video_ts;
                }
                Err(()) => {
                    st.failures += 1;
                    tracing::debug!("FLV 续接：重连失败（第 {} 次）", st.failures);
                }
            }
        }
    })
}

fn strip_bom(bytes: &[u8]) -> &str {
    let text = std::str::from_utf8(bytes).unwrap_or("");
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

fn forward_headers(status: StatusCode, upstream: &HeaderMap, body: Body) -> Response {
    const FORWARD: [header::HeaderName; 6] = [
        header::CONTENT_TYPE,
        header::CONTENT_RANGE,
        header::ACCEPT_RANGES,
        header::LAST_MODIFIED,
        header::ETAG,
        header::CACHE_CONTROL,
    ];
    let mut out = Response::new(body);
    *out.status_mut() = status;
    let h = out.headers_mut();
    h.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    for name in FORWARD {
        if let Some(v) = upstream.get(&name) {
            h.insert(name, v.clone());
        }
    }
    out
}

fn no_cache_headers(mut resp: Response) -> Response {
    resp.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp
}

fn short_err(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "连接超时".to_string()
    } else if e.is_connect() {
        "无法连接".to_string()
    } else {
        "连接错误".to_string()
    }
}

/// 改写 m3u8：把所有子地址与 `URI="..."` 指回本路由
pub fn rewrite_m3u8(text: &str, base_url: &str, use_proxy: bool) -> String {
    static URI_RE: OnceLock<Regex> = OnceLock::new();
    let uri_re = URI_RE.get_or_init(|| Regex::new(r#"(?i)URI="([^"]+)""#).expect("valid regex"));
    /* 代理与直连使用各自的转发路由，避免名称混淆 */
    let prefix = if use_proxy {
        "proxy_stream.php?p=1&u="
    } else {
        "relay_stream.php?u="
    };
    let wrap = |abs: &str| -> String {
        if crate::probe::is_http_url(abs) {
            format!("{}{}", prefix, crate::probe::raw_urlencode(abs))
        } else {
            abs.to_string()
        }
    };

    let mut out = String::with_capacity(text.len() + 64);
    for line in text.split(['\n', '\r']) {
        let t = line.trim();
        if t.is_empty() {
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if t.starts_with('#') {
            let replaced = uri_re.replace_all(line, |caps: &regex::Captures| {
                let abs = resolve_url(base_url, &caps[1]);
                format!("URI=\"{}\"", wrap(&abs))
            });
            out.push_str(&replaced);
            out.push('\n');
            continue;
        }
        let abs = resolve_url(base_url, t);
        out.push_str(&wrap(&abs));
        out.push('\n');
    }
    out
}

/// 相对地址 → 绝对地址（与 PHP ps_abs_url 语义一致）
pub fn resolve_url(base: &str, rel: &str) -> String {
    let rel = rel.trim();
    if rel.is_empty() {
        return rel.to_string();
    }
    if has_scheme(rel) {
        return rel.to_string();
    }
    match url::Url::parse(base).and_then(|b| b.join(rel)) {
        Ok(u) => u.to_string(),
        Err(_) => rel.to_string(),
    }
}

fn has_scheme(s: &str) -> bool {
    let Some(pos) = s.find(':') else {
        return false;
    };
    if pos == 0 {
        return false;
    }
    let scheme = &s[..pos];
    let mut chars = scheme.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_relative_segments() {
        let text = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\nseg1.ts\nhttp://cdn.example.com/abs/seg2.ts\n";
        let out = rewrite_m3u8(text, "http://host/live/index.m3u8", true);
        assert!(out.contains("URI=\"proxy_stream.php?p=1&u=http%3A%2F%2Fhost%2Flive%2Fkey.bin\""));
        assert!(out.contains("proxy_stream.php?p=1&u=http%3A%2F%2Fhost%2Flive%2Fseg1.ts"));
        assert!(out.contains("proxy_stream.php?p=1&u=http%3A%2F%2Fcdn.example.com%2Fabs%2Fseg2.ts"));
        assert!(out.starts_with("#EXTM3U\n"));
    }

    #[test]
    fn direct_mode_uses_relay_route() {
        let out = rewrite_m3u8(
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\nseg1.ts\n",
            "http://host/live/index.m3u8",
            false,
        );
        assert!(out.contains("URI=\"relay_stream.php?u=http%3A%2F%2Fhost%2Flive%2Fkey.bin\""));
        assert!(out.contains("relay_stream.php?u=http%3A%2F%2Fhost%2Flive%2Fseg1.ts"));
        assert!(!out.contains("proxy_stream.php"));
    }

    #[test]
    fn keeps_non_http_uris() {
        let out = rewrite_m3u8(
            "#EXT-X-MAP:URI=\"data:image/png;base64,AA\"\n",
            "http://h/a.m3u8",
            false,
        );
        assert!(out.contains("URI=\"data:image/png;base64,AA\""));
    }

    #[test]
    fn resolves_protocol_relative_and_parent_paths() {
        assert_eq!(
            resolve_url("https://h/a/b/c.m3u8", "../d.ts"),
            "https://h/a/d.ts"
        );
        assert_eq!(
            resolve_url("https://h/a/b/c.m3u8", "//cdn.x/y.ts"),
            "https://cdn.x/y.ts"
        );
    }

    fn flv_header(data_offset: u32) -> Vec<u8> {
        let mut h = Vec::new();
        h.extend_from_slice(b"FLV");
        h.push(1);
        h.push(5);
        h.extend_from_slice(&data_offset.to_be_bytes());
        h.extend_from_slice(&0u32.to_be_bytes());
        h
    }

    fn flv_tag(kind: u8, ts: u32, payload: &[u8]) -> Vec<u8> {
        let mut t = Vec::new();
        t.push(kind);
        t.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
        /* FLV 时间戳低 24 位大端，随后是高 8 位 */
        t.extend_from_slice(&(ts & 0x00ff_ffff).to_be_bytes()[1..]);
        t.push((ts >> 24) as u8);
        t.extend_from_slice(&[0, 0, 0]);
        t.extend_from_slice(payload);
        t.extend_from_slice(&((11 + payload.len()) as u32).to_be_bytes());
        t
    }

    fn drain(parser: &mut FlvParser) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while let FlvStep::Unit(b) = parser.next_unit() {
            out.push(b.to_vec());
        }
        out
    }

    #[test]
    fn flv_forwards_first_header_and_skips_reconnect_headers() {
        let mut p = FlvParser::new();
        let h = flv_header(9);
        let t1 = flv_tag(9, 1000, &[1, 2, 3]);
        let t2 = flv_tag(8, 1000, &[4, 5]);
        p.push(&h);
        p.push(&t1);
        p.push(&t2);
        assert_eq!(drain(&mut p), vec![h.clone(), t1.clone(), t2.clone()]);

        /* 上游断开后重连：新的 FLV 头必须丢弃，tag 继续转发 */
        p.reset_connection();
        let t3 = flv_tag(9, 1600, &[6, 7, 8, 9]);
        p.push(&h);
        p.push(&t3);
        assert_eq!(drain(&mut p), vec![t3]);
    }

    #[test]
    fn flv_waits_for_complete_tags() {
        let mut p = FlvParser::new();
        let h = flv_header(9);
        let t = flv_tag(9, 42, &[0u8; 100]);
        p.push(&h);
        assert_eq!(drain(&mut p), vec![h]);

        p.push(&t[..20]);
        assert!(drain(&mut p).is_empty());
        p.push(&t[20..]);
        assert_eq!(drain(&mut p), vec![t]);
    }

    #[test]
    fn flv_discards_partial_tag_when_connection_ends() {
        let mut p = FlvParser::new();
        let h = flv_header(9);
        let t = flv_tag(18, 0, &[0u8; 100]);
        p.push(&h);
        p.push(&t[..40]);
        assert_eq!(drain(&mut p), vec![h]);

        /* 连接在 tag 中间断开：残留数据丢弃，重连后不会错位 */
        p.reset_connection();
        let t2 = flv_tag(9, 2000, &[1, 2]);
        p.push(&flv_header(9));
        p.push(&t2);
        assert_eq!(drain(&mut p), vec![t2]);
    }

    #[test]
    fn flv_rejects_non_flv_reconnect_body() {
        let mut p = FlvParser::new();
        p.push(&flv_header(9));
        assert!(matches!(p.next_unit(), FlvStep::Unit(_)));

        p.reset_connection();
        p.push(b"<html>error</html>");
        assert!(matches!(p.next_unit(), FlvStep::Bad));
    }

    #[test]
    fn flv_tag_timestamp_reads_absolute_ms() {
        let t = flv_tag(9, 53_373_393, &[0, 0]);
        assert_eq!(tag_timestamp(&t), 53_373_393);
    }

}
