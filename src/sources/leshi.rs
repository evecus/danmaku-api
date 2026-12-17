//! 乐视视频源（Rust 原生移植，search / episodes / comments 全通）。
//! 对齐 danmu_api/sources/leshi.js：
//!   search   -> GET so.le.com/s （HTML，正则解析 So-detail 的 data-info JS 对象）
//!   episodes -> GET www.le.com/{tv|comic|playlet|movie}/{pid}.html （解析 vplay 链接）
//!   comments -> 从 vplay 页取 duration，按 300 秒分片 GET hd-my.le.com/danmu/list （JSONP）
//! ID 规则：anime_id = pid；episode_id = "{vid}:{pid}"。
//! 已实测：甄嬛传(pid=73868) 首集弹幕单段 1000 条。

use super::super::http_client::HttpClient;
use super::super::models::{Anime, Comment, Episode};
use anyhow::{anyhow, Result};
use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36";

pub struct LeshiSource {
    http: HttpClient,
}

impl LeshiSource {
    pub fn new(http: HttpClient) -> Self {
        Self { http }
    }


    // ==================== 搜索 ====================
    pub async fn search(&self, keyword: &str) -> Result<Vec<Anime>> {
        let params = format!(
            "wd={kw}&from=pc&ref=click&click_area=search_button&query={kw}&is_default_query=0&module=search_rst_page",
            kw = url_encode(keyword)
        );
        let url = format!("https://so.le.com/s?{}", params);
        let extra = [
            ("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"),
            ("Referer", "https://so.le.com/"),
        ];
        let html = self.http.get_text_with_headers(&url, None, Some(UA), &extra).await?;

        // <div class="So-detail..." ... data-info="{pid:'..',type:'..',total:'..',keyWord:'..'}" ...>
        re_static().data_info.find_iter(&html).for_each(|_| {});
        let mut out = Vec::new();
        for cap in re_static().data_info.captures_iter(&html) {
            let obj_str = &cap[1];
            let info = match parse_js_object(obj_str) {
                Some(v) => v,
                None => continue,
            };
            let pid = num_or_str(info.get("pid")).unwrap_or_default();
            if pid.is_empty() || pid == "0" { continue; }

            let start = cap.get(0).unwrap().start();
            let end = find_block_end(&html, start).unwrap_or_else(|| (start + 3000).min(html.len()));
            let block = &html[start..end];

            let title = extract_title(block)
                .or_else(|| {
                    info.get("keyWord").and_then(|v| v.as_str())
                        .map(|kw| strip_special(kw))
                })
                .unwrap_or_default();
            if title.is_empty() { continue; }

            let type_desc = type_map(
                info.get("type").and_then(|v| v.as_str()).unwrap_or("")
            );
            let year = extract_year(block)
                .or_else(|| info.get("keyWord").and_then(|v| v.as_str()).and_then(find_year_anywhere));
            let image = extract_image(block);
            let ep_count = num_or_str(info.get("total"))
                .and_then(|s| s.parse::<i32>().ok());

            out.push(Anime {
                anime_id: pid,
                anime_title: title,
                img_url: image,
                type_description: Some(type_desc),
                source: Some("leshi".into()),
                year,
                episode_count: ep_count,
            });
        }
        Ok(out)
    }

    // ==================== 分集 ====================
    /// id 为 pid。
    pub async fn episodes(&self, pid: &str) -> Result<Vec<Episode>> {
        let mut html: Option<String> = None;
        for typ in ["tv", "comic", "playlet", "movie"] {
            let url = format!("https://www.le.com/{}/{}.html", typ, pid);
            if let Ok(txt) = self.http.get_text(&url, None, Some(UA)).await {
                if txt.len() > 1000 && txt.contains("vplay") {
                    html = Some(txt);
                    break;
                }
            }
        }
        let html = html.ok_or_else(|| anyhow!("[leshi] 无法获取作品页面 pid={}", pid))?;

        // 全局提取 vplay 链接（去重保序），再尝试用 dl_temp 区块补标题。
        // 原版也是先试 col_4/dl_temp 容器、失败再用全局 vplay 链接；这里统一走全局更稳健。
        Ok(parse_vplay_links(&html, pid))
    }

    // ==================== 弹幕 ====================
    /// id 格式：{vid}:{pid}
    pub async fn comments(&self, id: &str) -> Result<Vec<Comment>> {
        let (vid, _pid) = id.split_once(':')
            .ok_or_else(|| anyhow!("[leshi] invalid episode id: {}", id))?;
        let vid = extract_vid_from_input(vid);
        if vid.is_empty() { return Ok(vec![]); }

        let duration = self.video_duration(&vid).await.unwrap_or(2400);
        let segments = ((duration + 299) / 300).max(1);
        let mut urls = Vec::new();
        for i in 0..segments {
            let start = i * 300;
            let end = ((i + 1) * 300).min(duration);
            let cb = format!("vjs_{}", now_ms());
            urls.push(format!(
                "https://hd-my.le.com/danmu/list?vid={}&start={}&end={}&callback={}",
                vid, start, end, cb
            ));
        }

        let mut all = Vec::new();
        for chunk in urls.chunks(10) {
            let tasks: Vec<_> = chunk.iter()
                .map(|u| self.http.get_text(u, None, Some(UA)))
                .collect();
            let results = futures::future::join_all(tasks).await;
            for r in results {
                match r {
                    Ok(txt) => {
                        // JSONP: vjs_xxx({...})
                        let json_str = match (txt.find('('), txt.rfind(')')) {
                            (Some(a), Some(b)) if b > a => &txt[a + 1..b],
                            _ => continue,
                        };
                        if let Ok(v) = serde_json::from_str::<Value>(json_str) {
                            if v.get("code").and_then(|c| c.as_i64()) == Some(200) {
                                if let Some(list) = v.get("data").and_then(|d| d.get("list")).and_then(|l| l.as_array()) {
                                    for c in list {
                                        if let Some(cm) = parse_comment(c) { all.push(cm); }
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => tracing::warn!("[leshi] 分段下载失败: {}", e),
                }
            }
        }
        Ok(all)
    }

    async fn video_duration(&self, vid: &str) -> Option<u64> {
        let url = format!("https://www.le.com/ptv/vplay/{}.html", vid);
        let text = self.http.get_text(&url, None, Some(UA)).await.ok()?;
        // duration:'02:23:58' / "MM:SS" / 纯数字
        let re = &re_static().duration;
        let c = re.captures(&text)?;
        if let (Some(h), Some(m), Some(s)) = (c.get(1), c.get(2), c.get(3)) {
            let hh: u64 = h.as_str().parse().ok()?;
            let mm: u64 = m.as_str().parse().ok()?;
            let ss: u64 = s.as_str().parse().ok()?;
            Some(hh * 3600 + mm * 60 + ss)
        } else if let (Some(m), Some(s)) = (c.get(4), c.get(5)) {
            let mm: u64 = m.as_str().parse().ok()?;
            let ss: u64 = s.as_str().parse().ok()?;
            Some(mm * 60 + ss)
        } else {
            c.get(6).and_then(|x| x.as_str().parse().ok())
        }
    }
}

// ==================== 正则集合（编译一次）====================

struct Res {
    data_info: Regex,
    duration: Regex,
}

fn re_static() -> &'static Res {
    static RE: OnceLock<Res> = OnceLock::new();
    RE.get_or_init(|| Res {
        data_info: Regex::new(r#"<div class="So-detail[^"]*"[^>]*data-info="(\{.*?\})"[^>]*>"#).unwrap(),
        duration: Regex::new(r#"duration['"]?\s*:\s*['"]?(?:(\d{2}):(\d{2}):(\d{2})|(\d{2}):(\d{2})|(\d+))['"]?"#).unwrap(),
    })
}

fn parse_vplay_links(html: &str, pid: &str) -> Vec<Episode> {
    // 建立 vid -> 标题 映射（来自 dl_temp 区块）
    let mut title_map: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let dl_re = Regex::new(r#"(?s)<dl class="dl_temp"[^>]*>.*?</dl>"#).unwrap();
    for m in dl_re.find_iter(html) {
        let block = m.as_str();
        let vid = Regex::new(r#"(?:https?:)?//www\.le\.com/ptv/vplay/(\d+)\.html"#)
            .ok().and_then(|r| r.captures(block).and_then(|c| c.get(1)).map(|x| x.as_str().to_string()));
        if let Some(vid) = vid {
            let title = Regex::new(r#"(?s)<dt class="d_tit">\s*<a[^>]*title="([^"]*)""#)
                .ok().and_then(|r| r.captures(block).and_then(|c| c.get(1)).map(|x| x.as_str().trim().to_string()))
                .or_else(|| Regex::new(r#"(?s)<dd class="d_cnt"[^>]*>([^<]*)"#)
                    .ok().and_then(|r| r.captures(block).and_then(|c| c.get(1)).map(|x| x.as_str().trim().to_string())));
            if let Some(t) = title {
                title_map.entry(vid).or_insert(t);
            }
        }
    }

    // 全局 vplay 链接去重保序
    let re = Regex::new(r#"(?:https?:)?//www\.le\.com/ptv/vplay/(\d+)\.html"#).unwrap();
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for cap in re.captures_iter(html) {
        let vid = &cap[1];
        if !seen.insert(vid.to_string()) { continue; }
        let title = title_map.get(vid).cloned()
            .unwrap_or_else(|| format!("第{}集", out.len() + 1));
        if title.contains("预告") || title.contains("Preview") || title.contains("preview") {
            continue;
        }
        let full_id = format!("{}:{}", vid, pid);
        let href = cap.get(0).unwrap().as_str();
        let url = if href.starts_with("http") { href.to_string() } else { format!("https:{}", href) };
        out.push(Episode {
            episode_id: full_id.clone(),
            episode_id_camel: None,
            episode_title: title,
            source: Some("leshi".into()),
            url: Some(url),
            id: Some(full_id),
        });
    }
    out
}

/// 把 JS 对象字面量 {pid:'x',type:'y'} 解析成 JSON Value。
fn parse_js_object(s: &str) -> Option<Value> {
    let mut json = s.replace('\'', "\"");
    // 给无引号的键加引号：{,key:  ->  {,"key":
    let re = Regex::new(r#"([{,])(\w+):"#).ok()?;
    json = re.replace_all(&json, r#"$1"$2":"#).to_string();
    serde_json::from_str(&json).ok()
}

/// 定位 So-detail 区块结束位置（下一个 So-detail 或若干结束标签）。
fn find_block_end(html: &str, start: usize) -> Option<usize> {
    let rest = &html[start..];
    // 下一个 So-detail 块起点
    if let Some(pos) = rest[50..].find("<div class=\"So-detail") {
        return Some(start + 50 + pos);
    }
    // 退回到常见结束标签
    for pat in ["</div>\n\t</div>", "</div>\n</div>", "</div></div>"] {
        if let Some(pos) = rest.find(pat) {
            return Some(start + pos + pat.len());
        }
    }
    None
}

fn extract_title(block: &str) -> Option<String> {
    // <h1>...<a title="xxx">
    if let Some(c) = Regex::new(r#"(?s)<h1>.*?<a[^>]*title="([^"]*)""#).ok()?.captures(block) {
        return Some(c[1].trim().to_string()).filter(|s| !s.is_empty());
    }
    // 任意 a title
    if let Some(c) = Regex::new(r#"<a[^>]*title="([^"]*)""#).ok()?.captures(block) {
        return Some(c[1].trim().to_string()).filter(|s| !s.is_empty());
    }
    None
}



fn extract_image(block: &str) -> Option<String> {
    let c = Regex::new(r#"<img[^>]*(?:src|data-src)="([^"]+)""#).ok()?.captures(block)?;
    let u = c[1].trim();
    let u = if u.starts_with("http") { u.to_string() } else { format!("https:{}", u) };
    Some(u)
}

fn extract_year(block: &str) -> Option<i32> {
    for pat in [
        r#"(?s)<b>年份：</b>.*?>(\d{4})</a>"#,
        r#"(?s)<b>上映时间：</b>.*?>(\d{4})</a>"#,
        r"_y(\d{4})_",
    ] {
        if let Some(c) = Regex::new(pat).ok()?.captures(block) {
            if let Some(y) = c.get(1).and_then(|m| m.as_str().parse().ok()) {
                return Some(y);
            }
        }
    }
    None
}

fn find_year_anywhere(s: &str) -> Option<i32> {
    Regex::new(r"(\d{4})").ok()?.captures(s)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse().ok())
}

fn strip_special(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric() || c.is_ascii() || (*c as u32) >= 0x4e00)
        .collect::<String>()
        .trim()
        .to_string()
}

fn type_map(t: &str) -> String {
    match t {
        "tv" => "电视剧",
        "movie" => "电影",
        "cartoon" | "comic" => "动漫",
        _ => "电视剧",
    }.to_string()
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

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn num_or_str(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn extract_vid_from_input(s: &str) -> &str {
    if let Some(pos) = s.rfind("/vplay/") {
        let rest = &s[pos + 7..];
        if let Some(end) = rest.find(".html") {
            return &rest[..end];
        }
    }
    s
}

/// 解析单条弹幕：{start:秒, txt:内容, color:hex, position, id/_id, uid}
/// positionMap: 4->1(滚动), 3->4(底部), 1->5(顶部), 2->1(滚动)
fn parse_comment(it: &Value) -> Option<Comment> {
    let text = it.get("txt").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if text.is_empty() { return None; }
    let time = it.get("start").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let color = it.get("color").and_then(|v| v.as_str())
        .and_then(|s| i64::from_str_radix(s.trim_start_matches('#'), 16).ok())
        .unwrap_or(0xffffff) as i32;
    let mode = match it.get("position").and_then(|v| v.as_i64()).unwrap_or(4) {
        3 => 4, // 底部
        1 => 5, // 顶部
        _ => 1, // 滚动
    };
    let cid = num_or_str(it.get("id"))
        .or_else(|| num_or_str(it.get("_id")));
    let user_id = num_or_str(it.get("uid"));
    Some(Comment {
        cid, text, time, mode, color, user_id,
        like: None, source: None, p: None, m: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_all_regex_compile() {
        let r = re_static();
        assert!(r.data_info.is_match(r#"<div class="So-detail" data-info="{pid:'1'}">"#));
        assert!(r.duration.is_match("duration:'02:23:58'"));
        let eps = parse_vplay_links(r#"<a href="//www.le.com/ptv/vplay/123.html">1</a>"#, "9");
        assert_eq!(eps.len(), 1);
        assert_eq!(eps[0].episode_id, "123:9");
    }

    #[test]
    fn test_parse_js_object() {
        let v = parse_js_object("{pid:'73868',type:'tv',total:'76',keyWord:'甄嬛传2012电视剧'}").unwrap();
        assert_eq!(num_or_str(v.get("pid")).as_deref(), Some("73868"));
        assert_eq!(v.get("type").and_then(|x| x.as_str()), Some("tv"));
    }

    #[test]
    fn test_type_map() {
        assert_eq!(type_map("tv"), "电视剧");
        assert_eq!(type_map("movie"), "电影");
        assert_eq!(type_map("comic"), "动漫");
    }

    #[test]
    fn test_parse_comment() {
        let v: Value = serde_json::from_str(
            r#"{"start":173.49,"txt":"测试","color":"ffffff","position":4,"id":"7973","uid":123}"#
        ).unwrap();
        let c = parse_comment(&v).unwrap();
        assert_eq!(c.text, "测试");
        assert_eq!(c.mode, 1);
        assert_eq!(c.color, 0xffffff);
        assert_eq!(c.cid.as_deref(), Some("7973"));
    }

    #[test]
    fn test_extract_vid_from_input() {
        assert_eq!(extract_vid_from_input("1578861"), "1578861");
        assert_eq!(extract_vid_from_input("https://www.le.com/ptv/vplay/1578861.html"), "1578861");
    }
}

