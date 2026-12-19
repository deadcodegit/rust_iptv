//! M3U / TXT 播放列表解析与上传预处理

use encoding_rs::GBK;
use rand::seq::index::sample;
use std::path::Path;

pub struct UploadResult {
    pub content: String,
    pub lines: usize,
}

/// 判断文件是否按 M3U 解析
pub fn is_m3u(filename: &str, content: &str) -> bool {
    let lower = filename.to_lowercase();
    if lower.ends_with(".m3u") || lower.ends_with(".m3u8") {
        return true;
    }
    content.trim_start().to_uppercase().starts_with("#EXTM3U")
}

/// M3U/M3U8 → `名称,地址` 每行一条
pub fn m3u_to_entries(content: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut name = String::new();
    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() || line.eq_ignore_ascii_case("#EXTM3U") {
            continue;
        }
        if line.to_uppercase().starts_with("#EXTINF") {
            if let Some(pos) = line.rfind(',') {
                let raw = line[pos + 1..].trim().replace([',', '\t', '\r', '\n'], " ");
                name = normalize_channel_name(&raw);
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if !looks_like_url_scheme(line) {
            continue;
        }
        let n = if name.is_empty() {
            "频道"
        } else {
            name.as_str()
        };
        out.push(format!("{},{}", n, line));
        name.clear();
    }
    out.join("\n")
}

fn looks_like_url_scheme(line: &str) -> bool {
    let Some(pos) = line.find("://") else {
        return false;
    };
    if pos == 0 {
        return false;
    }
    let scheme = &line[..pos];
    let mut chars = scheme.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
}

/// 括号内的内容是否为清晰度标记（1920*1080、1280x720、1080p、720i、4K 等）
fn is_quality_label(inner: &str) -> bool {
    let s = inner.trim();
    if s.is_empty() {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    // 分辨率：1920*1080 / 1280x720 / 1047×576
    let seps = ['*', 'x', '×'];
    if let Some(pos) = lower.find(&seps[..]) {
        let (w, rest) = lower.split_at(pos);
        let h = &rest[1..];
        return (3..=4).contains(&w.len())
            && (3..=4).contains(&h.len())
            && w.chars().all(|c| c.is_ascii_digit())
            && h.chars().all(|c| c.is_ascii_digit());
    }
    // 逐行扫描：1080p / 720i / 1080p60
    let digits_len = lower
        .trim_end_matches(|c: char| c.is_ascii_alphabetic())
        .len();
    if (3..=4).contains(&digits_len) {
        let suffix = &lower[digits_len..];
        if matches!(suffix, "p" | "i") {
            return true;
        }
        if suffix.len() >= 2
            && (suffix.starts_with('p') || suffix.starts_with('i'))
            && suffix[1..].chars().all(|c| c.is_ascii_digit())
        {
            return true;
        }
    }
    matches!(
        lower.as_str(),
        "2k" | "4k" | "8k" | "fhd" | "uhd" | "qhd" | "hd" | "sd"
    )
}

/// 从频道名中剥离清晰度标记，返回（标准频道名, 被剥离的清晰度列表）。
/// 清晰度属于播放地址而不是频道名，剥离后同名频道可以正常合并。
pub fn split_quality(name: &str) -> (String, Vec<String>) {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::with_capacity(name.len());
    let mut labels: Vec<String> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let close = match chars[i] {
            '[' => ']',
            '(' => ')',
            '（' => '）',
            '【' => '】',
            _ => {
                out.push(chars[i]);
                i += 1;
                continue;
            }
        };
        let mut j = i + 1;
        while j < chars.len() && chars[j] != close {
            j += 1;
        }
        if j >= chars.len() {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let inner: String = chars[i + 1..j].iter().collect();
        if is_quality_label(&inner) {
            labels.push(inner.trim().to_string());
        } else {
            out.extend(chars[i..=j].iter());
        }
        i = j + 1;
    }
    let cleaned = out.split_whitespace().collect::<Vec<_>>().join(" ");
    let cleaned = cleaned.trim().to_string();
    if cleaned.is_empty() && !name.trim().is_empty() {
        (name.trim().to_string(), labels)
    } else {
        (cleaned, labels)
    }
}

/// 频道名归一化：去掉括号中的清晰度标记
pub fn normalize_channel_name(name: &str) -> String {
    split_quality(name).0
}

/// 解析一行：返回 (原始名称, 地址列表)
pub fn parse_entry_parts(line: &str) -> (String, Vec<String>) {
    let mut urls = Vec::new();
    let name;
    match line.find(',') {
        None => {
            if looks_like_url_scheme(line) {
                name = String::new();
                urls.push(line.to_string());
            } else {
                name = line.to_string();
            }
        }
        Some(pos) => {
            name = line[..pos].trim().to_string();
            for u in line[pos + 1..].split('#') {
                let u = u.trim();
                if !u.is_empty() {
                    urls.push(u.to_string());
                }
            }
        }
    }
    (name, urls)
}

/// 解析一行：返回 (频道名（已去掉清晰度标记）, 地址列表)
pub fn parse_entry(line: &str) -> (String, Vec<String>) {
    let (name, urls) = parse_entry_parts(line);
    (normalize_channel_name(&name), urls)
}

/// 读取文件内容并按 TXT / M3U 解析成非空行
pub fn read_entries(path: &Path) -> std::io::Result<Vec<String>> {
    let bytes = std::fs::read(path)?;
    let content = decode_bytes(&bytes);
    let content = strip_bom(&content).to_string();
    let filename = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let content = if is_m3u(&filename, &content) {
        m3u_to_entries(&content)
    } else {
        content
    };
    Ok(content
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect())
}

/// 上传文件预处理：编码转换、M3U→TXT、统一 CRLF、统计行数
pub fn prepare_upload(bytes: &[u8], filename: &str) -> Result<UploadResult, String> {
    let text = decode_bytes(bytes);
    let ext = Path::new(filename)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let mut content = if ext == "txt" {
        text
    } else {
        m3u_to_entries(&text)
    };
    if content.trim().is_empty() {
        return Err("文件内容为空".to_string());
    }
    content = content.replace("\r\n", "\n").replace('\r', "\n");
    content = strip_bom(&content).to_string();
    // 合并 3 个以上连续换行
    while content.contains("\n\n\n") {
        content = content.replace("\n\n\n", "\n\n");
    }
    if content.trim().is_empty() {
        return Err("文件内容为空".to_string());
    }
    let lines = content.lines().filter(|l| !l.trim().is_empty()).count();
    let mut crlf = content.replace('\n', "\r\n");
    if !crlf.ends_with("\r\n") {
        crlf.push_str("\r\n");
    }
    Ok(UploadResult {
        content: crlf,
        lines,
    })
}

/// GBK → UTF-8（文件不是合法 UTF-8 时）
pub fn decode_bytes(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => {
            let (cow, _, _) = GBK.decode(bytes);
            cow.into_owned()
        }
    }
}

fn strip_bom(s: &str) -> &str {
    s.strip_prefix('\u{feff}').unwrap_or(s)
}

/// 解析 URL 编码的表单/查询字符串。
/// 浏览器发送 UTF-8；个别命令行工具会发送 GBK，这里统一解码为 UTF-8。
pub fn parse_form_bytes(raw: &[u8]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for pair in raw.split(|&b| b == b'&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.iter().position(|&b| b == b'=') {
            Some(pos) => (&pair[..pos], &pair[pos + 1..]),
            None => (pair, &b""[..]),
        };
        out.push((decode_percent(k), decode_percent(v)));
    }
    out
}

fn decode_percent(raw: &[u8]) -> String {
    let mut bytes = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        match raw[i] {
            b'+' => {
                bytes.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < raw.len() => {
                let hi = hex_val(raw[i + 1]);
                let lo = hex_val(raw[i + 2]);
                match (hi, lo) {
                    (Some(hi), Some(lo)) => {
                        bytes.push(hi * 16 + lo);
                        i += 3;
                    }
                    _ => {
                        bytes.push(raw[i]);
                        i += 1;
                    }
                }
            }
            b => {
                bytes.push(b);
                i += 1;
            }
        }
    }
    decode_bytes(&bytes)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 生成 /list.php 输出
pub fn build_list_output(groups: &[crate::db::GroupRow], max_per_group: usize) -> String {
    let mut out = String::new();
    for group in groups {
        if group.channels.is_empty() {
            continue;
        }
        let mut indices: Vec<usize> = (0..group.channels.len()).collect();
        if max_per_group > 0 && indices.len() > max_per_group {
            indices = sample(&mut rand::thread_rng(), indices.len(), max_per_group)
                .into_iter()
                .collect();
        }
        let mut block = String::new();
        for idx in indices {
            let ch = &group.channels[idx];
            let urls: Vec<&str> = ch
                .urls
                .iter()
                .filter(|u| u.status == "active" && !u.url.is_empty())
                .map(|u| u.url.as_str())
                .collect();
            if urls.is_empty() {
                continue;
            }
            block.push_str(&ch.name);
            block.push(',');
            block.push_str(&urls.join("#"));
            block.push_str("\r\n");
        }
        if !block.is_empty() {
            out.push_str(&group.name);
            // 代理分组在分类名后加标记，方便客户端识别该分类需要代理播放
            if group.use_proxy != 0 {
                out.push_str("[代理]");
            }
            out.push_str(",#genre#\r\n");
            out.push_str(&block);
            out.push_str("\r\n");
        }
    }
    out
}

/// available.txt 结构：[(分组, [(频道, [urls])])]
pub type AvailableGroups = Vec<(String, Vec<(String, Vec<String>)>)>;

/// 旧版 available.txt 解析：[(分组, [(频道, [urls])])]
pub fn parse_available_txt(content: &str) -> AvailableGroups {
    let content = strip_bom(content);
    let mut groups: AvailableGroups = Vec::new();
    let mut current = "未分组".to_string();
    let ensure = |groups: &mut AvailableGroups, name: &str| {
        if !groups.iter().any(|(g, _)| g == name) {
            groups.push((name.to_string(), Vec::new()));
        }
    };
    ensure(&mut groups, &current);
    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(idx) = line.to_lowercase().rfind("#genre#") {
            let g = line[..idx].trim().trim_end_matches(',').trim();
            current = if g.is_empty() {
                "未分组".to_string()
            } else {
                g.to_string()
            };
            ensure(&mut groups, &current);
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        let (name, rest) = match line.find(',') {
            Some(pos) => {
                let n = line[..pos].trim();
                (
                    if n.is_empty() {
                        "未命名频道".to_string()
                    } else {
                        normalize_channel_name(n)
                    },
                    &line[pos + 1..],
                )
            }
            None => ("未命名频道".to_string(), line),
        };
        let mut urls = Vec::new();
        for u in rest.split('#') {
            let u = u.trim();
            if (u.starts_with("http://") || u.starts_with("https://"))
                && !urls.iter().any(|x: &String| x == u)
            {
                urls.push(u.to_string());
            }
        }
        if let Some((_, chans)) = groups.iter_mut().find(|(g, _)| g == &current) {
            if let Some((_, existing)) = chans.iter_mut().find(|(n, _)| n.as_str() == name) {
                for u in urls {
                    if !existing.contains(&u) {
                        existing.push(u);
                    }
                }
            } else {
                chans.push((name, urls));
            }
        }
    }
    groups.retain(|(_, chs)| !chs.is_empty());
    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn m3u_entries_use_extinf_names() {
        let content = "#EXTM3U\n#EXTINF:-1 tvg-id=\"x\",CCTV-1 HD\nhttp://example.com/a.m3u8\n#EXTINF:-1,No comma name, extra\nhttp://example.com/b.ts\n";
        let out = m3u_to_entries(content);
        // 与原 PHP 一致：取最后一个逗号后的名称
        assert_eq!(
            out,
            "CCTV-1 HD,http://example.com/a.m3u8\nextra,http://example.com/b.ts"
        );
    }

    #[test]
    fn parse_entry_splits_urls() {
        let (name, urls) = parse_entry("频道A,http://a/1#http://a/2");
        assert_eq!(name, "频道A");
        assert_eq!(urls, vec!["http://a/1", "http://a/2"]);
        let (name, urls) = parse_entry("http://only/url");
        assert_eq!(name, "");
        assert_eq!(urls, vec!["http://only/url"]);
    }

    #[test]
    fn quality_suffix_belongs_to_url_not_channel_name() {
        assert_eq!(normalize_channel_name("CCTV-1[1920*1080]"), "CCTV-1");
        assert_eq!(normalize_channel_name("CCTV-2[1047*576]"), "CCTV-2");
        assert_eq!(normalize_channel_name("MNB World (1080p)"), "MNB World");
        assert_eq!(normalize_channel_name("Olelo 49 (720p)"), "Olelo 49");
        assert_eq!(normalize_channel_name("Rai 2 （1080P）"), "Rai 2");
        assert_eq!(
            normalize_channel_name("Sci Fi (Poland) (1080p)"),
            "Sci Fi (Poland)"
        );
        /* 非清晰度的括号内容必须保留 */
        assert_eq!(
            normalize_channel_name("Chuxiong News Channel [Not 24/7]"),
            "Chuxiong News Channel [Not 24/7]"
        );
        let (name, labels) = split_quality("新闻综合[1920*1080]");
        assert_eq!(name, "新闻综合");
        assert_eq!(labels, vec!["1920*1080".to_string()]);
        let (name, urls) = parse_entry("新闻综合[1920*1080],http://a/1");
        assert_eq!(name, "新闻综合");
        assert_eq!(urls, vec!["http://a/1"]);
        let out = m3u_to_entries("#EXTM3U\n#EXTINF:-1,东方卫视[1920*1080]\nhttp://x/1.m3u8\n");
        assert_eq!(out, "东方卫视,http://x/1.m3u8");
    }

    #[test]
    fn upload_converts_m3u_and_normalizes_crlf() {
        let r = prepare_upload(b"#EXTM3U\n#EXTINF:-1,CCTV\nhttp://x/y.m3u8\n", "a.m3u").unwrap();
        assert_eq!(r.lines, 1);
        assert_eq!(r.content, "CCTV,http://x/y.m3u8\r\n");
        assert!(prepare_upload(b"   ", "a.txt").is_err());
    }

    #[test]
    fn list_output_skips_dead_urls_and_samples() {
        use crate::db::{ChannelRow, GroupRow, UrlRow};
        let group = GroupRow {
            id: 1,
            name: "测试".into(),
            use_proxy: 0,
            channels: vec![
                ChannelRow {
                    id: 1,
                    name: "频道1".into(),
                    urls: vec![
                        UrlRow {
                            id: 1,
                            url: "http://ok/1".into(),
                            status: "active".into(),
                            latency: None,
                            ..Default::default()
                        },
                        UrlRow {
                            id: 2,
                            url: "http://dead/2".into(),
                            status: "dead".into(),
                            latency: None,
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                },
                ChannelRow {
                    id: 2,
                    name: "频道2".into(),
                    urls: vec![UrlRow {
                        id: 3,
                        url: "http://ok/3".into(),
                        status: "active".into(),
                        latency: None,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            ],
        };
        let all = build_list_output(std::slice::from_ref(&group), 0);
        assert!(all.starts_with("测试,#genre#\r\n"));
        assert!(all.contains("频道1,http://ok/1\r\n"));
        assert!(!all.contains("http://dead/2"));
        let one = build_list_output(std::slice::from_ref(&group), 1);
        let lines = one.lines().filter(|l| l.contains(',')).count();
        assert_eq!(lines, 2); // 分组标题 + 1 个频道

        let mut proxied = group.clone();
        proxied.use_proxy = 1;
        let text = build_list_output(std::slice::from_ref(&proxied), 0);
        assert!(text.starts_with("测试[代理],#genre#\r\n"));
    }

    #[test]
    fn available_txt_parses_groups_and_merges_channels() {
        let text = "分组A,#genre#\n频道1,http://a/1\n频道1,http://a/2#http://a/1\n分组B,#genre#\n频道2,http://b/1\n";
        let groups = parse_available_txt(text);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0, "分组A");
        assert_eq!(groups[0].1.len(), 1);
        assert_eq!(groups[0].1[0].1, vec!["http://a/1", "http://a/2"]);
    }
}
