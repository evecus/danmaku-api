//! 西瓜视频源（Rust 原生移植，search / episodes / comments 全通）。
//! 对齐 danmu_api/sources/xigua.js：
//!   search   -> GET m.ixigua.com/s/{keyword}（HTML，解析「相关视频」卡片）
//!   episodes -> GET m.ixigua.com/video/{album_id}（从页面内嵌 JSON 提取 episodes_list）
//!   comments -> GET api.ixigua.com/vapp/danmaku/list/v1/（按 5 分钟分片并发拉取）
//! ID 规则：anime_id = album_id（搜索结果卡片中的 /video/{id}）；
//!          episode_id = "xigua:{gid}"（gid 为 episodes_list 中的视频 ID）。
//! 已实测：大宋提刑官第二部（album=6551332131648307725）分集与弹幕均正常。

use super::super::http_client::HttpClient;
use super::super::models::{Anime, Comment, Episode};
use anyhow::Result;
use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;

/// 与原版一致的 iPhone UA：移动页返回服务端渲染的「相关视频」卡片。
const UA: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 15_0 like Mac OS X) AppleWebKit/603.1.30 (KHTML, like Gecko) Version/17.5 Mobile/15A5370a Safari/602.1";
const SEGMENT_MS: u64 = 300_000; // 每片 5 分钟

pub struct XiguaSource {
    http: HttpClient,
}

impl XiguaSource {
    pub fn new(http: HttpClient) -> Self {
        Self { http }
    }

    // ==================== 搜索 ====================
    /// 搜索「相关视频」section 中的长视频卡片。
    pub async fn search(&self, keyword: &str) -> Result<Vec<Anime>> {
        let url = format!("https://m.ixigua.com/s/{}", url_encode(keyword));
        let html = self.http.get_text(&url, None, Some(UA)).await?;

        // 只看「相关视频」区块：定位该标题之后的第一个 s-long-video-card
        let section_pos = match html.find("相关视频") {
            Some(p) => p,
            None => return Ok(vec![]),
        };
        let card_pos = match html[section_pos..].find("<div class=\"s-long-video-card\">") {
            Some(p) => section_pos + p,
            None => return Ok(vec![]),
        };
        let section = &html[card_pos..];

        let re = re_static();
        let starts: Vec<usize> = re
            .card
            .find_iter(section)
            .map(|m| m.start())
            .collect();
        let mut out = Vec::new();
        for (i, &start) in starts.iter().enumerate() {
            let end = starts.get(i + 1).copied().unwrap_or(section.len());
            let block = &section[start..end];
            let url_cap = match re.href.captures(block) {
                Some(c) => c,
                None => continue,
            };
            let album_id = &url_cap[1];
            let title = re
                .title
                .captures(block)
                .map(|c| html_unescape(c[1].trim()))
                .unwrap_or_default();
            if album_id.is_empty() || title.is_empty() {
                continue;
            }
            let img = re.img.captures(block)
                .map(|c| html_unescape(c[1].trim()))
                .unwrap_or_default();
            let img = if img.starts_with("//") { format!("https:{}", img) } else { img };

            // 类型/年份：形如 <p>电视剧/中国大陆/2006</p>
            let (type_desc, year) = re.type_year.captures(block)
                .map(|c| {
                    let parts: Vec<&str> = c[1].split('/').map(str::trim).collect();
                    let ty = parts.first().copied().unwrap_or("").to_string();
                    let yr = parts.get(2).and_then(|s| s.parse::<i32>().ok());
                    (ty, yr)
                })
                .unwrap_or_default();

            let anime_title = if let Some(y) = year {
                format!("{}({})【{}】from xigua", title, y, type_desc)
            } else {
                format!("{}【{}】from xigua", title, type_desc)
            };

            out.push(Anime {
                anime_id: album_id.to_string(),
                anime_title,
                img_url: if img.is_empty() { None } else { Some(img) },
                type_description: if type_desc.is_empty() { None } else { Some(type_desc) },
                source: Some("xigua".into()),
                year,
                episode_count: None,
            });
        }
        tracing::debug!("[xigua] 搜索找到 {} 个结果", out.len());
        Ok(out)
    }

    // ==================== 分集 ====================
    /// id 为 album_id（搜索结果 /video/{id} 中的 ID）。
    pub async fn episodes(&self, album_id: &str) -> Result<Vec<Episode>> {
        let html = self
            .http
            .get_text(&format!("https://m.ixigua.com/video/{}", album_id), None, Some(UA))
            .await?;
        let arr = extract_episodes_list(&html)?;
        let mut out = Vec::new();
        for ep in arr {
            let gid = get_str(ep.get("gid"));
            if gid.is_empty() {
                continue;
            }
            let seq = ep.get("seq_num").and_then(Value::as_u64).unwrap_or(0);
            let title = {
                let t = get_str(ep.get("title"));
                if t.is_empty() { format!("第{}集", seq.max(1)) } else { t }
            };
            let full_id = format!("xigua:{}", gid);
            out.push(Episode {
                episode_id: full_id.clone(),
                episode_id_camel: None,
                episode_title: title,
                source: Some("xigua".into()),
                url: Some(format!("https://m.ixigua.com/video/{}", gid)),
                id: Some(full_id),
            });
        }
        Ok(out)
    }

    // ==================== 弹幕 ====================
    /// id 为 gid（episode_id 去掉 "xigua:" 前缀后的部分）。
    pub async fn comments(&self, gid: &str) -> Result<Vec<Comment>> {
        if gid.is_empty() {
            return Ok(vec![]);
        }
        let html = self
            .http
            .get_text(&format!("https://m.ixigua.com/video/{}", gid), None, Some(UA))
            .await
            .unwrap_or_default();
        let duration = parse_duration(&html).unwrap_or(1800.0);
        let segments = ((duration * 1000.0) as u64 + SEGMENT_MS - 1) / SEGMENT_MS;

        let mut urls = Vec::with_capacity(segments as usize);
        for i in 0..segments {
            let start = i * SEGMENT_MS;
            let end = ((i + 1) * SEGMENT_MS).min((duration * 1000.0) as u64);
            urls.push(format!(
                "https://api.ixigua.com/vapp/danmaku/list/v1/?item_id={}&start_time={}&end_time={}&format=json",
                gid, start, end
            ));
        }

        let mut all = Vec::new();
        // 分批并发，避免一次发出过多请求（与 JS 版 100 并发批次一致，这里取 20 更保守）
        for chunk in urls.chunks(20) {
            let tasks: Vec<_> = chunk.iter()
                .map(|u| self.http.get_text(u, None, Some(UA)))
                .collect();
            for result in futures::future::join_all(tasks).await {
                match result {
                    Ok(text) => parse_comments(&text, &mut all),
                    Err(e) => tracing::warn!("[xigua] 弹幕分片失败: {}", e),
                }
            }
        }
        Ok(all)
    }
}

// ==================== 解析辅助 ====================

struct Res {
    card: Regex,
    href: Regex,
    title: Regex,
    img: Regex,
    type_year: Regex,
    duration: Regex,
}

fn re_static() -> &'static Res {
    static RE: OnceLock<Res> = OnceLock::new();
    RE.get_or_init(|| Res {
        card: Regex::new(r#"<div class="s-long-video">"#).unwrap(),
        href: Regex::new(r#"href="/video/(\d+)""#).unwrap(),
        title: Regex::new(r#"(?s)<h3 class="s-long-video-info-title">.*?title="([^"]+)""#).unwrap(),
        img: Regex::new(r#"<img src="([^"]+)""#).unwrap(),
        type_year: Regex::new(r#"<p>([^<]+/[^<]+/\d{4})</p>"#).unwrap(),
        duration: Regex::new(r#""duration"\s*:\s*"?(\d+(?:\.\d+)?)"?"#).unwrap(),
    })
}

/// 从页面内嵌 JS 中取出 episodes_list 数组，用括号配平避免非贪婪正则截断。
fn extract_episodes_list(html: &str) -> Result<Vec<Value>> {
    let pos = html.find("\"episodes_list\"")
        .ok_or_else(|| anyhow::anyhow!("[xigua] 页面无 episodes_list"))?;
    let after = &html[pos..];
    let start = after.find('[')
        .ok_or_else(|| anyhow::anyhow!("[xigua] episodes_list 不是数组"))?;
    let bytes = after.as_bytes();
    let mut depth = 0i32;
    let mut in_str = false;
    let mut escape = false;
    for (i, &b) in bytes.iter().enumerate().skip(start) {
        if in_str {
            if escape { escape = false; }
            else if b == b'\\' { escape = true; }
            else if b == b'"' { in_str = false; }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    let json = &after[start..=i];
                    let v: Value = serde_json::from_str(json)?;
                    return Ok(v.as_array().cloned().unwrap_or_default());
                }
            }
            _ => {}
        }
    }
    Err(anyhow::anyhow!("[xigua] episodes_list JSON 不完整"))
}

/// 页面里有数字 duration（秒），也有 ISO 8601（PT45M55.985S），优先数字。
fn parse_duration(html: &str) -> Option<f64> {
    if let Some(c) = re_static().duration.captures(html) {
        if let Ok(v) = c[1].parse::<f64>() {
            return Some(v);
        }
    }
    // ISO 8601 回退：PT1H2M3.5S
    let re = Regex::new(r#""duration"\s*:\s*"PT(?:(\d+)H)?(?:(\d+)M)?((\d+(?:\.\d+)?)S)""#).ok()?;
    let c = re.captures(html)?;
    let h: f64 = c.get(1).and_then(|m| m.as_str().parse().ok()).unwrap_or(0.0);
    let m: f64 = c.get(2).and_then(|m| m.as_str().parse().ok()).unwrap_or(0.0);
    let s: f64 = c.get(4).and_then(|m| m.as_str().parse().ok()).unwrap_or(0.0);
    Some(h * 3600.0 + m * 60.0 + s)
}

fn parse_comments(text: &str, out: &mut Vec<Comment>) {
    let v: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(_) => return,
    };
    let list = match v.get("data").and_then(Value::as_array) {
        Some(l) => l,
        None => return,
    };
    for c in list {
        let content = get_str(c.get("text"));
        if content.is_empty() {
            continue;
        }
        let offset_ms: f64 = c.get("offset_time")
            .and_then(|x| x.as_str().and_then(|s| s.parse().ok()).or_else(|| x.as_f64()))
            .unwrap_or(0.0);
        let user_id = c.get("user_info")
            .and_then(|u| u.get("user_id"))
            .map(|v| get_str(Some(v)))
            .filter(|s| !s.is_empty());
        out.push(Comment {
            cid: Some(get_str(c.get("danmaku_id"))),
            text: content,
            time: offset_ms / 1000.0,
            mode: 1,
            color: 0xffffff,
            user_id,
            like: c.get("digg_count")
                .and_then(|x| x.as_str().and_then(|s| s.parse().ok()).or_else(|| x.as_i64())),
            source: None,
            p: None,
            m: None,
        });
    }
}

fn get_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn html_unescape(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_search_html() {
        let html = r#"<section class="search-section"><h2 class="search-section-title">相关视频</h2><div class="s-long-video-card"><div class="s-long-video"><a href="/video/123" title="测试剧"><img src="//img.test/a.jpg"></a><div class="s-long-video-info"><h3 class="s-long-video-info-title"><a href="/video/123" title="测试剧&amp;续集"><span>测试剧</span></a></h3><p>电视剧/中国大陆/2006</p></div></div></div></div>"#;
        // 直接调用内部解析逻辑的等价校验（search 需要网络，这里检查正则）
        let re = re_static();
        let section = &html[html.find("相关视频").unwrap()..];
        assert!(re.card.find(section).is_some());
        let block = section.split("<div class=\"s-long-video\">").nth(1).unwrap();
        assert_eq!(&re.href.captures(block).unwrap()[1], "123");
        assert_eq!(&re.title.captures(block).unwrap()[1], "测试剧&amp;续集");
        assert_eq!(&re.type_year.captures(block).unwrap()[1], "电视剧/中国大陆/2006");
    }

    #[test]
    fn parse_episodes_json_with_nested_objects() {
        let html = r#"xxx,"episodes_list":[{"seq_num":1,"gid":"111","title":"","more":{"a":[1,2]}},{"seq_num":2,"gid":"222","title":"第2集"}],"other":1"#;
        let list = extract_episodes_list(html).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(get_str(list[0].get("gid")), "111");
        assert_eq!(get_str(list[1].get("title")), "第2集");
    }

    #[test]
    fn parse_duration_numeric_and_iso() {
        assert_eq!(parse_duration(r#"{"duration":2755.985,"gid":"1"}"#), Some(2755.985));
        assert_eq!(parse_duration(r#"{"duration":"PT1H2M3.5S"}"#), Some(3723.5));
        assert_eq!(parse_duration("no duration"), None);
    }

    #[test]
    fn parse_danmu_segments() {
        let json = r#"{"data":[{"danmaku_id":"123","offset_time":"1500","text":"哈哈","digg_count":"3","user_info":{"user_id":"u1"}}]}"#;
        let mut out = Vec::new();
        parse_comments(json, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].text, "哈哈");
        assert_eq!(out[0].time, 1.5);
        assert_eq!(out[0].cid.as_deref(), Some("123"));
        assert_eq!(out[0].user_id.as_deref(), Some("u1"));
    }
}
