//! B站视频源（Rust 原生移植，search / episodes / comments 全通）。
//! 对齐 danmu_api/sources/bilibili.js：
//!   search   -> nav 取 wbi_img -> mixin key -> wbi/search/type 签名搜索(media_bangumi+media_ft)
//!   episodes -> ss{season_id} 走 pgc/view/web/season；bv{bvid} 走 x/web-interface/view
//!   comments -> 拿 cid + duration(微秒) -> seg.so(type=1&oid=cid&segment_index=N) -> protobuf
//! ID 约定：搜索返回 ss{season_id} / bv{bvid}；弹幕 id 为 "{aid},{cid}"（分集 vid）。

use crate::http_client::{HttpClient, UA_MAC, UA_PC};
use crate::models::{Anime, Comment, Episode};
use crate::sources::tencent::percent_encode;
use anyhow::{anyhow, Result};
use md5::{Digest, Md5};
use serde_json::Value;
use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};

const NAV_URL: &str = "https://api.bilibili.com/x/web-interface/nav";
const SEARCH_URL: &str = "https://api.bilibili.com/x/web-interface/wbi/search/type";
const SEASON_URL: &str = "https://api.bilibili.com/pgc/view/web/season";
const VIEW_URL: &str = "https://api.bilibili.com/x/web-interface/view";
const SEG_URL: &str = "https://api.bilibili.com/x/v2/dm/web/seg.so";
const FALLBACK_MIXIN: &str = "dba4a5925b345b4598b7452c75070bca";
// WBI mixin key 重排表
const MIXIN_TABLE: [usize; 64] = [
    46, 47, 18, 2, 53, 8, 23, 32, 15, 50, 10, 31, 58, 3, 45, 35, 27, 43, 5, 49,
    33, 9, 42, 19, 29, 28, 14, 39, 12, 38, 41, 13, 37, 48, 7, 16, 24, 55, 40,
    61, 26, 17, 0, 1, 60, 51, 30, 4, 22, 25, 54, 21, 56, 59, 6, 63, 57, 62, 11,
    36, 20, 34, 44, 52,
];

pub struct BilibiliSource {
    http: HttpClient,
    mixin: RwLock<Option<(String, u64)>>, // (key, unix_secs)
}

impl BilibiliSource {
    pub fn new(http: HttpClient) -> Self {
        Self {
            http,
            mixin: RwLock::new(None),
        }
    }

    // ==================== WBI 签名 ====================
    fn get_mixin_key(&self) -> String {
        let now = now_secs();
        if let Ok(g) = self.mixin.read() {
            if let Some((k, ts)) = g.as_ref() {
                if now.saturating_sub(*ts) < 3600 {
                    return k.clone();
                }
            }
        }
        FALLBACK_MIXIN.to_string()
    }

    async fn refresh_mixin_key(&self) {
        // nav 返回未登录(-101)也带 wbi_img，仍可用
        match self
            .http
            .get_text(NAV_URL, Some("https://www.bilibili.com/"), Some(UA_PC))
            .await
        {
            Ok(text) => {
                if let Ok(root) = serde_json::from_str::<Value>(&text) {
                    if let Some(wbi) = root.get("data").and_then(|d| d.get("wbi_img")) {
                        let img = str_val(wbi, "img_url")
                            .and_then(|u| u.rsplit('/').next().map(|s| s.to_string()))
                            .and_then(|s| s.split('.').next().map(|x| x.to_string()))
                            .unwrap_or_default();
                        let sub = str_val(wbi, "sub_url")
                            .and_then(|u| u.rsplit('/').next().map(|s| s.to_string()))
                            .and_then(|s| s.split('.').next().map(|x| x.to_string()))
                            .unwrap_or_default();
                        let raw = format!("{}{}", img, sub);
                        if raw.len() >= 64 {
                            let chars: Vec<char> = raw.chars().collect();
                            let key: String = MIXIN_TABLE.iter().map(|&i| chars[i]).collect();
                            let key: String = key.chars().take(32).collect();
                            if let Ok(mut g) = self.mixin.write() {
                                *g = Some((key, now_secs()));
                            }
                        }
                    }
                }
            }
            Err(e) => tracing::warn!("[bilibili] 获取 WBI 密钥失败: {}", e),
        }
    }

    /// 对参数签名：wts + 按 key 排序拼 query + mixin -> md5 = w_rid
    fn wbi_sign(&self, keyword: &str, search_type: &str) -> String {
        let mixin = self.get_mixin_key();
        let wts = now_secs();
        // 参数按 key 排序：keyword, search_type, wts
        let mut params: Vec<(&str, String)> = vec![
            ("keyword", keyword.to_string()),
            ("search_type", search_type.to_string()),
            ("wts", wts.to_string()),
        ];
        params.sort_by(|a, b| a.0.cmp(b.0));
        let query = params
            .iter()
            .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
            .collect::<Vec<_>>()
            .join("&");
        let w_rid = md5_hex(&format!("{}{}", query, mixin));
        // 最终 URL 保留原参数顺序（keyword, search_type, wts, w_rid 追加末尾）
        format!(
            "keyword={}&search_type={}&wts={}&w_rid={}",
            percent_encode(keyword),
            percent_encode(search_type),
            wts,
            w_rid
        )
    }

    // ==================== 搜索 ====================
    pub async fn search(&self, keyword: &str) -> Result<Vec<Anime>> {
        // 每次搜索刷新一次 mixin key（原版 1 小时缓存，这里凭 RwLock 缓存；刷新失败不影响 fallback）
        if self.mixin.read().map(|g| g.is_none()).unwrap_or(true) {
            self.refresh_mixin_key().await;
        }
        let mut out = Vec::new();
        for st in ["media_bangumi", "media_ft"] {
            let qs = self.wbi_sign(keyword, st);
            let url = format!("{}?{}", SEARCH_URL, qs);
            match self
                .http
                .get_text(&url, Some("https://www.bilibili.com/"), Some(UA_PC))
                .await
            {
                Ok(text) => {
                    if let Ok(root) = serde_json::from_str::<Value>(&text) {
                        if root.get("code").and_then(|x| x.as_i64()) == Some(0) {
                            if let Some(items) = root
                                .get("data")
                                .and_then(|d| d.get("result"))
                                .and_then(|r| r.as_array())
                            {
                                for it in items {
                                    if let Some(a) = parse_search_item(it) {
                                        out.push(a);
                                    }
                                }
                            }
                        }
                    }
                }
                Err(e) => tracing::warn!("[bilibili] 搜索 {} 失败: {}", st, e),
            }
        }
        // 去重（同一 season/bvid 可能在两类型都出现）
        let mut seen = std::collections::HashSet::new();
        out.retain(|a| seen.insert(a.anime_id.clone()));
        Ok(out)
    }

    // ==================== 分集 ====================
    pub async fn episodes(&self, id: &str) -> Result<Vec<Episode>> {
        if let Some(season_id) = id.strip_prefix("ss") {
            self.pgc_episodes(season_id).await
        } else if let Some(bvid) = id.strip_prefix("bv") {
            self.ugc_episodes(bvid).await
        } else {
            Ok(vec![])
        }
    }

    async fn pgc_episodes(&self, season_id: &str) -> Result<Vec<Episode>> {
        // 主接口 + section 回退
        for url in [
            format!("{}?season_id={}", SEASON_URL, season_id),
            format!(
                "https://api.bilibili.com/pgc/web/season/section?season_id={}",
                season_id
            ),
        ] {
            let text = match self
                .http
                .get_text(&url, Some("https://www.bilibili.com/"), Some(UA_PC))
                .await
            {
                Ok(t) => t,
                Err(_) => continue,
            };
            let root: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if root.get("code").and_then(|x| x.as_i64()) != Some(0) {
                continue;
            }
            let result = root.get("result").or_else(|| root.get("data"));
            let Some(result) = result else { continue };
            // main_section.episodes 或 episodes
            let raw = result
                .get("main_section")
                .and_then(|m| m.get("episodes"))
                .and_then(|e| e.as_array())
                .or_else(|| result.get("episodes").and_then(|e| e.as_array()));
            let Some(raw) = raw else { continue };
            if raw.is_empty() {
                continue;
            }
            let mut eps: Vec<Episode> = Vec::new();
            for ep in raw {
                // 过滤预告
                if str_val(ep, "badge").as_deref() == Some("预告") {
                    continue;
                }
                let aid = num_or_str(ep.get("aid")).unwrap_or_default();
                let cid = num_or_str(ep.get("cid")).unwrap_or_default();
                let ep_id = num_or_str(ep.get("id")).unwrap_or_default();
                if cid.is_empty() {
                    continue;
                }
                let title = str_val(ep, "show_title")
                    .or_else(|| str_val(ep, "title"))
                    .unwrap_or_else(|| "未知".into());
                eps.push(Episode {
                    episode_id: format!("{},{}", aid, cid),
                    episode_id_camel: None,
                    episode_title: title,
                    source: Some("bilibili".into()),
                    url: Some(format!("https://www.bilibili.com/bangumi/play/ep{}", ep_id)),
                    id: Some(format!("{},{}", aid, cid)),
                });
            }
            if !eps.is_empty() {
                return Ok(eps);
            }
        }
        Ok(vec![])
    }

    async fn ugc_episodes(&self, bvid: &str) -> Result<Vec<Episode>> {
        let url = format!("{}?bvid={}", VIEW_URL, bvid);
        let text = self
            .http
            .get_text(&url, Some("https://www.bilibili.com/"), Some(UA_PC))
            .await?;
        let root: Value = serde_json::from_str(&text)?;
        if root.get("code").and_then(|x| x.as_i64()) != Some(0) {
            return Ok(vec![]);
        }
        let data = root.get("data").ok_or_else(|| anyhow!("no data"))?;
        let aid = num_or_str(data.get("aid")).unwrap_or_default();
        let pages = data.get("pages").and_then(|p| p.as_array()).map_or(&[][..], |v| v);
        let mut eps = Vec::new();
        for (i, page) in pages.iter().enumerate() {
            let cid = num_or_str(page.get("cid")).unwrap_or_default();
            if cid.is_empty() {
                continue;
            }
            let title = str_val(page, "part").unwrap_or_else(|| format!("P{}", i + 1));
            eps.push(Episode {
                episode_id: format!("{},{}", aid, cid),
                episode_id_camel: None,
                episode_title: title,
                source: Some("bilibili".into()),
                url: Some(format!("https://www.bilibili.com/video/{}?p={}", bvid, i + 1)),
                id: Some(format!("{},{}", aid, cid)),
            });
        }
        Ok(eps)
    }

    // ==================== 弹幕 ====================
    /// id 格式："{aid},{cid}"；也支持纯 cid
    pub async fn comments(&self, id: &str) -> Result<Vec<Comment>> {
        let (aid, cid) = if let Some((a, c)) = id.split_once(',') {
            (a.to_string(), c.to_string())
        } else {
            (String::new(), id.to_string())
        };
        if cid.is_empty() {
            return Ok(vec![]);
        }

        // 时长：用 view 接口按 cid 反查（aid 优先），单位微秒
        let duration_us = self.get_duration(&aid, &cid).await.unwrap_or(0);
        let duration_sec = duration_us / 1_000_000;
        let max_len = if duration_sec > 0 {
            ((duration_sec + 359) / 360).max(1)
        } else {
            36
        };

        // 并发下载分段（每批 6），失败视为结束（熔断）
        let mut all = Vec::new();
        for start in (0..max_len).step_by(6) {
            let mut tasks = Vec::new();
            for i in start..(start + 6).min(max_len) {
                let url = if aid.is_empty() {
                    format!("{}?type=1&oid={}&segment_index={}", SEG_URL, cid, i + 1)
                } else {
                    format!(
                        "{}?type=1&oid={}&pid={}&segment_index={}",
                        SEG_URL, cid, aid, i + 1
                    )
                };
                tasks.push(self.fetch_segment(url));
            }
            let results = futures::future::join_all(tasks).await;
            let mut stop = false;
            for r in results {
                match r {
                    Ok(mut seg) => all.append(&mut seg),
                    Err(_) => stop = true,
                }
            }
            if stop {
                break;
            }
        }
        Ok(all)
    }

    async fn get_duration(&self, aid: &str, cid: &str) -> Result<u64> {
        // 优先用 aid 查 view（返回 pages[].duration 微秒）
        if !aid.is_empty() {
            let url = format!("{}?aid={}", VIEW_URL, aid);
            if let Ok(text) = self.http.get_text(&url, None, Some(UA_MAC)).await {
                if let Ok(root) = serde_json::from_str::<Value>(&text) {
                    if root.get("code").and_then(|x| x.as_i64()) == Some(0) {
                        if let Some(pages) = root.get("data").and_then(|d| d.get("pages")).and_then(|p| p.as_array()) {
                            for p in pages {
                                if num_or_str(p.get("cid")).as_deref() == Some(cid) {
                                    return Ok(num_or_str(p.get("duration")).and_then(|s| s.parse().ok()).unwrap_or(0));
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(0)
    }

    async fn fetch_segment(&self, url: String) -> Result<Vec<Comment>> {
        // 走统一入口：自动注入 B 站 Cookie + Content-Type，保存 Cookie 后即时生效
        let raw = self
            .http
            .get_bytes_with_headers(
                &url,
                Some("https://www.bilibili.com/"),
                Some(UA_MAC),
                &[("Content-Type", "application/octet-stream")],
            )
            .await?;
        Ok(parse_proto(&raw))
    }
}

// ==================== 辅助函数 ====================

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn md5_hex(s: &str) -> String {
    let mut h = Md5::new();
    h.update(s.as_bytes());
    format!("{:x}", h.finalize())
}

fn str_val(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(|x| x.as_str().map(|s| s.to_string()))
        .filter(|s| !s.is_empty())
}

fn num_or_str(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn clean_title(s: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in s.chars() {
        if c == '<' {
            in_tag = true;
        } else if c == '>' {
            in_tag = false;
        } else if !in_tag {
            out.push(if c == ':' { '：' } else { c });
        }
    }
    out.trim().to_string()
}

fn extract_media_type(s: &str) -> String {
    let t = s.to_lowercase();
    if t.contains("电影") || t.contains("movie") {
        "电影"
    } else if t.contains("番剧") || t.contains("国创") || t.contains("动漫") || t.contains("anime") {
        "动漫"
    } else if t.contains("纪录片") || t.contains("documentary") {
        "纪录片"
    } else if t.contains("综艺") || t.contains("variety") {
        "综艺"
    } else if t.contains("电视剧") || t.contains("剧集") || t.contains("drama") || t.contains("tv") {
        "电视剧"
    } else {
        "电视剧"
    }
    .to_string()
}

fn parse_search_item(it: &Value) -> Option<Anime> {
    let media_id = if let Some(sid) = it.get("season_id").and_then(|x| x.as_u64().or_else(|| x.as_str().and_then(|s| s.parse().ok()))) {
        format!("ss{}", sid)
    } else if let Some(bv) = str_val(it, "bvid") {
        format!("bv{}", bv)
    } else {
        return None;
    };
    let title = clean_title(&str_val(it, "title").unwrap_or_default());
    if title.is_empty() {
        return None;
    }
    let media_type = extract_media_type(&str_val(it, "season_type_name").unwrap_or_default());
    let episode_count = if media_type == "电影" {
        Some(1)
    } else {
        it.get("ep_size").and_then(|x| x.as_i64()).map(|x| x as i32)
    };
    // 年份：pubdate/pubtime 是秒级 unix 时间戳，或字符串年份
    let year = it
        .get("pubdate")
        .or_else(|| it.get("pubtime"))
        .and_then(|x| x.as_i64())
        .and_then(|ts| year_from_unix(ts))
        .or_else(|| {
            str_val(it, "pubdate")
                .and_then(|s| s.get(0..4).and_then(|y| y.parse().ok()))
        });
    Some(Anime {
        anime_id: media_id,
        anime_title: title,
        img_url: str_val(it, "cover"),
        type_description: Some(media_type),
        source: Some("bilibili".into()),
        year,
        episode_count,
    })
}

fn year_from_unix(ts: i64) -> Option<i32> {
    // 用 UTC 近似取年份（足以判断年份，无需时区库）
    let days = ts / 86400;
    let mut y = 1970i64;
    let mut remaining = days;
    loop {
        let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
        let dy = if leap { 366 } else { 365 };
        if remaining >= dy {
            remaining -= dy;
            y += 1;
        } else {
            break;
        }
    }
    Some(y as i32)
}

// ==================== seg.so protobuf 解析 ====================

fn read_varint(b: &[u8], off: usize) -> Result<(u64, usize)> {
    let mut value = 0u64;
    let mut shift = 0u32;
    let mut pos = off;
    while pos < b.len() {
        let byte = b[pos];
        pos += 1;
        value |= ((byte & 0x7f) as u64) << shift;
        if byte & 0x80 == 0 {
            return Ok((value, pos));
        }
        shift += 7;
        if shift >= 64 {
            return Err(anyhow!("varint too long"));
        }
    }
    Err(anyhow!("varint incomplete"))
}

fn read_len_delim(b: &[u8], off: usize) -> Result<(&[u8], usize)> {
    let (len, n) = read_varint(b, off)?;
    let end = n + len as usize;
    if end > b.len() {
        return Err(anyhow!("len out of range"));
    }
    Ok((&b[n..end], end))
}

struct Elem {
    progress: u64,
    mode: i32,
    color: i32,
    content: String,
    like: i64,
    id_str: Option<String>,
}

fn parse_proto(bytes: &[u8]) -> Vec<Comment> {
    let mut elems = Vec::new();
    let mut off = 0usize;
    while off < bytes.len() {
        let (key, noff) = match read_varint(bytes, off) {
            Ok(v) => v,
            Err(_) => break,
        };
        off = noff;
        let field = key >> 3;
        let wire = key & 7;
        // 外层 field 1 = DanmakuElem (length-delimited)
        if field != 1 || wire != 2 {
            // 跳过其它字段
            match wire {
                0 => {
                    if let Ok((_, n)) = read_varint(bytes, off) { off = n } else { break }
                }
                1 => off += 8,
                2 => {
                    if let Ok((_, n)) = read_len_delim(bytes, off) { off = n } else { break }
                }
                5 => off += 4,
                _ => break,
            }
            continue;
        }
        let (msg, n) = match read_len_delim(bytes, off) {
            Ok(v) => v,
            Err(_) => break,
        };
        off = n;
        if let Some(e) = parse_elem(msg) {
            elems.push(e);
        }
    }
    elems
        .into_iter()
        .filter(|e| !e.content.is_empty())
        .map(|e| Comment {
            cid: e.id_str,
            text: decode_html(&e.content),
            time: e.progress as f64 / 1000.0,
            mode: e.mode,
            color: e.color,
            user_id: None,
            like: Some(e.like),
            source: None,
            p: None,
            m: None,
        })
        .collect()
}

fn parse_elem(msg: &[u8]) -> Option<Elem> {
    let mut e = Elem {
        progress: 0,
        mode: 1,
        color: 0xffffff,
        content: String::new(),
        like: 0,
        id_str: None,
    };
    let mut off = 0usize;
    while off < msg.len() {
        let (tag, noff) = read_varint(msg, off).ok()?;
        off = noff;
        let field = tag >> 3;
        let wire = tag & 7;
        match wire {
            0 => {
                let (v, n) = read_varint(msg, off).ok()?;
                off = n;
                match field {
                    2 => e.progress = v,
                    3 => e.mode = v as i32,
                    5 => e.color = v as i32,
                    15 => e.like = v as i64,
                    _ => {}
                }
            }
            2 => {
                let (raw, n) = read_len_delim(msg, off).ok()?;
                off = n;
                let s = String::from_utf8_lossy(raw);
                match field {
                    7 => e.content = s.to_string(),
                    12 => e.id_str = Some(s.to_string()),
                    _ => {}
                }
            }
            1 => off += 8,
            5 => off += 4,
            _ => return None,
        }
    }
    Some(e)
}

fn decode_html(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
}
