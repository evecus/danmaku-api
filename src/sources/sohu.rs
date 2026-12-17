//! 搜狐视频源（Rust 原生移植，search / episodes / comments 全通）。
//! 对齐 danmu_api/sources/sohu.js：
//!   search   -> GET m.so.tv.sohu.com/search/pc/keyword （fpc/timeStamp/code = md5 签名）
//!   episodes -> GET pl.hd.sohu.com/videolist?playlistid={aid} （GBK / 可能 JSONP）
//!   comments -> GET api.danmu.tv.sohu.com/dmh5/dmListAll （按 300 秒分片，vid:aid）
//! ID 规则：anime_id = aid；episode_id = "{vid}:{aid}"。
//! 已实测：site=1 的搜狐自有内容（如「他来了请闭眼」aid=9016644）弹幕可取（首集 937 条）。

use super::super::http_client::HttpClient;
use super::super::models::{Anime, Comment, Episode};
use anyhow::{anyhow, Result};
use md5::{Digest, Md5};
use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;

const SEARCH_SECRET: &str = "vxWaXm3C5SA9&fpc";
const PLAYLIST_API: &str = "https://pl.hd.sohu.com/videolist";
const PLAYLIST_KEY: &str = "f351515304020cad28c92f70f002261c";
const DANMU_API: &str = "https://api.danmu.tv.sohu.com/dmh5/dmListAll";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36";

pub struct SohuSource {
    http: HttpClient,
}

impl SohuSource {
    pub fn new(http: HttpClient) -> Self {
        Self { http }
    }

    // ==================== 搜索 ====================
    pub async fn search(&self, keyword: &str) -> Result<Vec<Anime>> {
        let fpc = md5_hex(&format!("sohu-{}-{}", std::process::id(), now_ms()));
        let ts = now_ms().to_string();
        let code = md5_hex(&format!("{}{}{}", ts, fpc, SEARCH_SECRET));
        let uid = now_ms().to_string();

        // 手工拼 query，避免 reqwest 对空值/特殊字符的编码差异
        let params = format!(
            "key={key}&type=1&page=1&page_size=20&user_id=&tabsChosen=0&poster=4&tuple=6&extSource=1&show_star_detail=3&pay=1&hl=3&uid={uid}&passport=&plat=-1&ssl=0&fpc={fpc}&timeStamp={ts}&code={code}",
            key = url_encode(keyword),
        );
        let url = format!("https://m.so.tv.sohu.com/search/pc/keyword?{}", params);
        let extra = [
            ("Accept", "application/json, text/plain, */*"),
            ("Referer", "https://tv.sohu.com/"),
            ("Origin", "https://tv.sohu.com"),
        ];
        let text = self.http.get_text_with_headers(&url, None, Some(UA), &extra).await?;
        let root: Value = serde_json::from_str(&text)?;
        let items = root
            .get("data")
            .and_then(|d| d.get("items"))
            .and_then(|i| i.as_array());
        let Some(items) = items else { return Ok(vec![]) };

        let mut out = Vec::new();
        for it in items {
            // 过滤预告片
            if it.get("is_trailer").and_then(|v| v.as_i64()) == Some(1) {
                continue;
            }
            if let Some(cm) = it.get("corner_mark") {
                if cm.get("text").and_then(|v| v.as_str()) == Some("预告") {
                    continue;
                }
            }
            // 只要专辑项（有 aid + album_name），视频项跳过避免碎片结果
            let aid = num_or_str(it.get("aid")).unwrap_or_default();
            let raw_name = it
                .get("album_name")
                .and_then(|v| v.as_str())
                .or_else(|| it.get("video_name").and_then(|v| v.as_str()))
                .unwrap_or_default();
            if aid.is_empty() || aid == "0" || raw_name.is_empty() {
                continue;
            }
            let title = clean_highlight(raw_name);

            // 类型：从 meta 中找含 "|" 的条目，取其首段
            let mut type_name: Option<String> = None;
            if let Some(meta) = it.get("meta").and_then(|m| m.as_array()) {
                for m in meta {
                    let txt = m.as_str().or_else(|| m.get("txt").and_then(|v| v.as_str())).unwrap_or("");
                    if txt.contains('|') {
                        let first = txt.split('|').next().unwrap_or("").trim();
                        if first.contains("别名") {
                            if let Some(second) = txt.split('|').nth(1) {
                                type_name = Some(second.trim().to_string());
                            }
                        } else {
                            type_name = Some(first.to_string());
                        }
                        break;
                    }
                }
            }
            let type_desc = type_name
                .or_else(|| it.get("type_name").and_then(|v| v.as_str()).map(str::to_string))
                .or_else(|| it.get("type").and_then(|v| v.as_str()).map(str::to_string));
            let year = num_or_str(it.get("year"))
                .and_then(|s| s.chars().take(4).collect::<String>().parse::<i32>().ok())
                .or_else(|| {
                    let meta = it.get("meta").and_then(|m| m.as_array())?;
                    for m in meta {
                        let txt = m.as_str().or_else(|| m.get("txt").and_then(|v| v.as_str())).unwrap_or("");
                        if let Some(y) = find_year(txt) { return Some(y); }
                    }
                    None
                });
            let img = it.get("ver_big_pic").and_then(|v| v.as_str())
                .or_else(|| it.get("album_pic").and_then(|v| v.as_str()))
                .map(|s| s.replacen("http://", "https://", 1));
            let ep_count = it.get("total_video_count").and_then(|v| v.as_i64()).map(|n| n as i32);

            out.push(Anime {
                anime_id: aid,
                anime_title: title,
                img_url: img,
                type_description: type_desc,
                source: Some("sohu".into()),
                year,
                episode_count: ep_count,
            });
        }
        Ok(out)
    }

    // ==================== 分集 ====================
    /// id 为 aid。
    pub async fn episodes(&self, aid: &str) -> Result<Vec<Episode>> {
        let url = format!("{}?playlistid={}&api_key={}", PLAYLIST_API, aid, PLAYLIST_KEY);
        let bytes = self.http.get_bytes(&url, Some("https://tv.sohu.com/"), Some(UA)).await?;
        // videolist 历史接口以 GBK 返回中文标题
        let text = decode_gbk(&bytes);
        let json_str = if text.trim_start().starts_with("jsonp") {
            let s = text.trim();
            match (s.find('('), s.rfind(')')) {
                (Some(a), Some(b)) if b > a => &s[a + 1..b],
                _ => return Ok(vec![]),
            }
        } else {
            text.trim()
        };
        let root: Value = serde_json::from_str(json_str)?;
        let videos = root.get("videos").and_then(|v| v.as_array());
        let Some(videos) = videos else { return Ok(vec![]) };

        let mut out = Vec::new();
        for (i, v) in videos.iter().enumerate() {
            let vid = num_or_str(v.get("vid")).unwrap_or_default();
            if vid.is_empty() { continue; }
            let title = v.get("video_name").and_then(|x| x.as_str())
                .or_else(|| v.get("name").and_then(|x| x.as_str()))
                .map(str::to_string)
                .unwrap_or_else(|| format!("第{}集", i + 1));
            let mut ep_url = v.get("url_html5").and_then(|x| x.as_str())
                .or_else(|| v.get("pageUrl").and_then(|x| x.as_str()))
                .unwrap_or("").to_string();
            if ep_url.is_empty() {
                ep_url = format!("https://tv.sohu.com/v/{}.html", vid);
            }
            ep_url = ep_url.replacen("http://", "https://", 1);
            let full_id = format!("{}:{}", vid, aid);
            out.push(Episode {
                episode_id: full_id.clone(),
                episode_id_camel: None,
                episode_title: title,
                source: Some("sohu".into()),
                url: Some(ep_url),
                id: Some(full_id),
            });
        }
        Ok(out)
    }

    // ==================== 弹幕 ====================
    /// id 格式：{vid}:{aid}
    pub async fn comments(&self, id: &str) -> Result<Vec<Comment>> {
        let (vid, aid) = id.split_once(':')
            .ok_or_else(|| anyhow!("[sohu] invalid episode id: {}", id))?;
        if vid.is_empty() || aid.is_empty() { return Ok(vec![]); }

        // 时长：优先从 playlist 接口拿 playLength（秒），失败按 10800（3 小时）兜底
        let duration = self.playlist_duration(aid).await.unwrap_or(10800).max(300);
        let mut urls = Vec::new();
        let mut start = 0u64;
        while start < duration {
            let end = (start + 300).min(duration);
            urls.push(format!(
                "{}?act=dmlist_v2&vid={}&aid={}&pct=2&time_begin={}&time_end={}&dct=1&request_from=h5_js",
                DANMU_API, vid, aid, start, end
            ));
            start = end;
        }

        let extra = [("Referer", "https://tv.sohu.com/")];
        let mut all = Vec::new();
        for chunk in urls.chunks(10) {
            let tasks: Vec<_> = chunk.iter()
                .map(|u| self.http.get_text_with_headers(u, None, Some(UA), &extra))
                .collect();
            let results = futures::future::join_all(tasks).await;
            for r in results {
                match r {
                    Ok(txt) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                            if let Some(cs) = v.get("info").and_then(|i| i.get("comments")).and_then(|c| c.as_array()) {
                                for c in cs {
                                    if let Some(cm) = parse_comment(c) { all.push(cm); }
                                }
                            }
                        }
                    }
                    Err(e) => tracing::warn!("[sohu] 分段下载失败: {}", e),
                }
            }
        }
        Ok(all)
    }

    async fn playlist_duration(&self, aid: &str) -> Option<u64> {
        let url = format!("{}?playlistid={}&api_key={}", PLAYLIST_API, aid, PLAYLIST_KEY);
        let bytes = self.http.get_bytes(&url, Some("https://tv.sohu.com/"), Some(UA)).await.ok()?;
        let text = decode_gbk(&bytes);
        let json_str = if text.trim_start().starts_with("jsonp") {
            let s = text.trim();
            &s[s.find('(')? + 1..s.rfind(')')?]
        } else { text.trim() };
        let root: Value = serde_json::from_str(json_str).ok()?;
        let videos = root.get("videos")?.as_array()?;
        // 取最大 playLength 作为时长（一般每集一致）
        let max = videos.iter()
            .filter_map(|v| v.get("playLength").and_then(|x| num_or_str(Some(x))))
            .filter_map(|s| s.parse::<u64>().ok())
            .max()?;
        Some(max)
    }
}

// ==================== 辅助函数 ====================

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn md5_hex(s: &str) -> String {
    let mut h = Md5::new();
    h.update(s.as_bytes());
    format!("{:x}", h.finalize())
}

fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(*b as char),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn clean_highlight(s: &str) -> String {
    s.replace("<<<", "").replace(">>>", "")
}

fn find_year(s: &str) -> Option<i32> {
    let re = Regex::new(r"((?:19|20)\d{2})年?").ok()?;
    re.captures(s)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<i32>().ok())
}

fn num_or_str(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// GBK 解码（搜狐 videolist 返回 GBK）。优先 UTF-8，失败用 GBK 解码器。
fn decode_gbk(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    let (cow, _, _) = encoding_rs::GBK.decode(bytes);
    cow.into_owned()
}

/// 解析单条弹幕：搜狐返回 {v:秒, c:内容, t:{c:颜色(十进制字符串),p:位置}, created, uid, i, fcount}
fn parse_comment(it: &Value) -> Option<Comment> {
    let text = it.get("c").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if text.is_empty() { return None; }
    let time = num_or_str(it.get("v"))
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);
    let color = num_or_str(it.get("t").and_then(|t| t.get("c")))
        .and_then(|s| {
            if s.chars().all(|c| c.is_ascii_digit()) {
                s.parse::<i64>().ok()
            } else {
                i64::from_str_radix(s.trim_start_matches('#'), 16).ok()
            }
        })
        .unwrap_or(0xffffff) as i32;
    let mut mode = 1i32;
    if let Some(p) = num_or_str(it.get("t").and_then(|t| t.get("p"))) {
        // 原版 positionMap: 1->1(滚动), 4->5(顶部), 5->4(底部)
        mode = match p.as_str() { "4" => 5, "5" => 4, _ => 1 };
    }
    let user_id = num_or_str(it.get("uid"));
    let cid = num_or_str(it.get("i"));
    let like = num_or_str(it.get("fcount")).and_then(|s| s.parse::<i64>().ok());
    Some(Comment {
        cid, text, time, mode, color, user_id, like,
        source: None, p: None, m: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_md5_hex() {
        // md5("abc") = 900150983cd24fb0d6963f7d28e17f72
        assert_eq!(md5_hex("abc"), "900150983cd24fb0d6963f7d28e17f72");
    }

    #[test]
    fn test_clean_highlight() {
        assert_eq!(clean_highlight("<<<庆余年>>> 第二季"), "庆余年 第二季");
    }

    #[test]
    fn test_find_year() {
        assert_eq!(find_year("电视剧 | 内地 | 2015年"), Some(2015));
        assert_eq!(find_year("电影 | 香港 | 2019"), Some(2019));
    }

    #[test]
    fn test_parse_comment() {
        let v: Value = serde_json::from_str(
            r#"{"v":12.5,"c":"测试弹幕","t":{"c":"16777215","p":1},"created":"1700000000","uid":"123","i":"456","fcount":2}"#
        ).unwrap();
        let c = parse_comment(&v).unwrap();
        assert_eq!(c.text, "测试弹幕");
        assert_eq!(c.time, 12.5);
        assert_eq!(c.color, 16777215);
        assert_eq!(c.mode, 1);
        assert_eq!(c.cid.as_deref(), Some("456"));
    }
}

