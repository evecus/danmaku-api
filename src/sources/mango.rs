//! 芒果TV 视频源（Rust 原生移植，search / episodes / comments 全通）。
//! 对齐 danmu_api/sources/mango.js：
//!   search   -> mobileso.bz.mgtv.com/aphone/search/rebirth/v2 (seqId=md5(did.ts))
//!   episodes -> pcweb.api.mgtv.com/variety/showlist (按 tab_m 月份分页 + 综艺/电影过滤)
//!   comments -> video/info(时长) -> getctlbarrage(cdn) 否则 rdbarrage 回退 -> data.items[]
//! 弹幕 id 约定：{cid}_{vid}（episode_id / id 均携带 cid，供 comments 反解出 cid+vid）。

use crate::http_client::{HttpClient, UA_MAC, UA_PC};
use crate::models::{Anime, Comment, Episode};
use crate::sources::tencent::percent_encode;
use anyhow::{anyhow, Result};
use md5::{Digest, Md5};
use serde_json::Value;
use std::collections::BTreeSet;

const SEARCH_API: &str = "https://mobileso.bz.mgtv.com/aphone/search/rebirth/v2";
const SHOWLIST: &str = "https://pcweb.api.mgtv.com/variety/showlist";
const VIDEO_INFO: &str = "https://pcweb.api.mgtv.com/video/info";
const CTL_BARRAGE: &str = "https://galaxy.bz.mgtv.com/getctlbarrage";
const RD_BARRAGE: &str = "https://galaxy.bz.mgtv.com/rdbarrage";
// 搜索接口用 Android 客户端 UA
const UA_DALVIK: &str = "Dalvik/2.1.0 (Linux; U; Android 16; 23127PN0CC Build/AP1A.240505.003)";

pub struct MangoSource {
    http: HttpClient,
}

impl MangoSource {
    pub fn new(http: HttpClient) -> Self {
        Self { http }
    }

    // ==================== 搜索 ====================
    pub async fn search(&self, keyword: &str) -> Result<Vec<Anime>> {
        let ts = now_millis();
        let device_id = md5_hex(&format!("danmu-api-mango-{}", ts));
        let seq_id = md5_hex(&format!("{}.{}", device_id, ts));
        let url = format!(
            "{}?q={}&_support=10100001&device=23127PN0CC&osVersion=16&appVersion=9.3.3&did={}&mac={}&seqId={}&ticket=&userId=0&osType=android&type=10&abroad=0",
            SEARCH_API,
            percent_encode(keyword),
            device_id,
            device_id,
            seq_id
        );
        let text = self.http.get_text(&url, None, Some(UA_DALVIK)).await?;
        let root: Value = serde_json::from_str(&text)?;

        let mut out = Vec::new();
        let contents = root
            .get("data")
            .and_then(|d| as_object(d))
            .and_then(|o| o.get("contents"))
            .and_then(|c| c.as_array());
        let Some(contents) = contents else { return Ok(out) };

        for content in contents {
            // 兼容新版 mediaRebirthV3 与旧版 mediaRebirthV2（字段结构一致）
            let ctype = str_val(content, "type").unwrap_or_default();
            if ctype != "mediaRebirthV2" && ctype != "mediaRebirthV3" {
                continue;
            }
            let Some(items) = content.get("data").and_then(|d| d.as_array()) else {
                continue;
            };
            for item in items {
                // 只保留芒果自有内容（source 为空或 imgo）
                if let Some(src) = str_val(item, "source") {
                    if !src.is_empty() && src != "imgo" {
                        continue;
                    }
                }
                let clip_id = num_or_str(item.get("clipId")).unwrap_or_default();
                if clip_id.is_empty() {
                    continue;
                }
                let title = clean_title(&str_val(item, "title").unwrap_or_default());
                if title.is_empty() {
                    continue;
                }
                let desc = desc_text(item.get("desc"));
                let year = extract_year(&desc);
                let media_type = extract_media_type(&desc);
                let anime_id = if media_type == "电影" {
                    format!("movie_{}", clip_id)
                } else {
                    clip_id.clone()
                };
                out.push(Anime {
                    anime_id,
                    anime_title: title,
                    img_url: str_val(item, "img"),
                    type_description: Some(media_type),
                    source: Some("mango".into()),
                    year,
                    episode_count: item.get("videoCount").and_then(|x| x.as_i64()).map(|x| x as i32),
                });
            }
        }
        Ok(out)
    }

    // ==================== 分集 ====================
    pub async fn episodes(&self, id: &str) -> Result<Vec<Episode>> {
        // 电影正片：movie_{cid}，取 isIntact=1 或非预告的首条
        if let Some(cid) = id.strip_prefix("movie_") {
            return self.movie_episode(cid).await;
        }
        // 电视剧/综艺：按 tab_m 月份分页拉全部分集
        let mut all: Vec<Value> = Vec::new();
        let mut month = String::new();
        let mut seen = BTreeSet::new();
        for _ in 0..24 {
            let url = format!(
                "{}?allowedRC=1&collection_id={}&month={}&page=1&_support=10000000",
                SHOWLIST,
                percent_encode(id),
                percent_encode(&month)
            );
            let text = self
                .http
                .get_text(&url, Some("https://www.mgtv.com/"), Some(UA_PC))
                .await?;
            let root: Value = serde_json::from_str(&text)?;
            let Some(data) = root.get("data") else { break };
            let Some(list) = data.get("list").and_then(|l| l.as_array()) else {
                break;
            };
            for ep in list {
                if num_or_str(ep.get("src_clip_id")).as_deref() == Some(id) {
                    all.push(ep.clone());
                }
            }
            // 下一页月份
            let tabs = data
                .get("tab_m")
                .and_then(|t| t.as_array())
                .cloned()
                .unwrap_or_default();
            let next = if tabs.is_empty() {
                String::new()
            } else if month.is_empty() {
                // 首次请求已拿到 tab_m[0]，下一页从 tab_m[1] 开始
                if tabs.len() > 1 {
                    num_or_str(tabs[1].get("m")).unwrap_or_default()
                } else {
                    String::new()
                }
            } else {
                let idx = tabs
                    .iter()
                    .position(|t| num_or_str(t.get("m")).as_deref() == Some(month.as_str()));
                match idx {
                    Some(i) if i + 1 < tabs.len() => num_or_str(tabs[i + 1].get("m")).unwrap_or_default(),
                    _ => String::new(),
                }
            };
            if next.is_empty() || !seen.insert(next.clone()) {
                break;
            }
            month = next;
        }
        Ok(self.process_episodes(&all))
    }

    /// 电影正片：showlist 取 isIntact=1 或非预告首条，返回单个正片
    async fn movie_episode(&self, cid: &str) -> Result<Vec<Episode>> {
        let url = format!(
            "{}?allowedRC=1&collection_id={}&month=&page=1&_support=10000000",
            SHOWLIST,
            percent_encode(cid)
        );
        let text = self
            .http
            .get_text(&url, Some("https://www.mgtv.com/"), Some(UA_PC))
            .await?;
        let root: Value = serde_json::from_str(&text)?;
        let Some(list) = root
            .get("data")
            .and_then(|d| d.get("list"))
            .and_then(|l| l.as_array())
        else {
            return Ok(vec![]);
        };
        let pick = list
            .iter()
            .find(|ep| num_or_str(ep.get("isIntact")).as_deref() == Some("1"))
            .or_else(|| list.iter().find(|ep| num_or_str(ep.get("isnew")).as_deref() != Some("2")))
            .or_else(|| list.first());
        let Some(ep) = pick else { return Ok(vec![]) };
        let vid = num_or_str(ep.get("video_id")).unwrap_or_default();
        let title = {
            let t = format!(
                "{} {}",
                str_val(ep, "t2").unwrap_or_default(),
                str_val(ep, "t1").unwrap_or_default()
            );
            let t = t.trim().to_string();
            if t.is_empty() { "正片".into() } else { t }
        };
        let eid = format!("{}_{}", cid, vid);
        Ok(vec![Episode {
            episode_id: eid.clone(),
            episode_id_camel: None,
            episode_title: title,
            source: Some("mango".into()),
            url: Some(format!("https://www.mgtv.com/b/{}/{}.html", cid, vid)),
            id: Some(eid),
        }])
    }

    /// 过滤预告/黑名单、综艺智能处理与排序
    fn process_episodes(&self, raw: &[Value]) -> Vec<Episode> {
        let blacklist = [
            "抢先看", "抢先版", "加更", "花絮", "预告", "特辑", "企划", "彩蛋", "专访",
            "幕后", "直播", "纯享", "未播", "衍生", "番外", "合伙人手记", "会员专享",
            "会员加长", "片花", "精华", "看点", "速看", "解读", "reaction", "超前营业",
            "陪看", "影评",
        ];
        let mut kept: Vec<(String, &Value)> = Vec::new(); // (full_title, ep)
        for ep in raw {
            let full = format!(
                "{} {}",
                str_val(ep, "t2").unwrap_or_default(),
                str_val(ep, "t1").unwrap_or_default()
            )
            .trim()
            .to_string();
            if num_or_str(ep.get("isnew")).as_deref() == Some("2") {
                continue;
            }
            if blacklist.iter().any(|kw| full.contains(kw)) {
                continue;
            }
            if full.contains("广告") || full.contains("推广") {
                continue;
            }
            kept.push((full, ep));
        }
        let has_qi = kept.iter().any(|(t, _)| extract_cn_num(t, '期').is_some());
        kept.sort_by(|a, b| {
            if has_qi {
                let na = extract_cn_num(&a.0, '期').unwrap_or(999999);
                let nb = extract_cn_num(&b.0, '期').unwrap_or(999999);
                na.cmp(&nb)
            } else {
                let na = extract_cn_num(&a.0, '集').unwrap_or(999999);
                let nb = extract_cn_num(&b.0, '集').unwrap_or(999999);
                if na == 999999 && nb == 999999 {
                    let ta = num_or_str(a.1.get("ts")).unwrap_or_default();
                    let tb = num_or_str(b.1.get("ts")).unwrap_or_default();
                    ta.cmp(&tb)
                } else {
                    na.cmp(&nb)
                }
            }
        });

        kept.into_iter()
            .map(|(_, ep)| {
                let cid = num_or_str(ep.get("src_clip_id")).unwrap_or_default();
                let vid = num_or_str(ep.get("video_id")).unwrap_or_default();
                let title = {
                    let t = format!(
                        "{} {}",
                        str_val(ep, "t2").unwrap_or_default(),
                        str_val(ep, "t1").unwrap_or_default()
                    );
                    let t = t.trim().to_string();
                    if t.is_empty() { "未知分集".into() } else { t }
                };
                let eid = format!("{}_{}", cid, vid);
                Episode {
                    episode_id: eid.clone(),
                    episode_id_camel: None,
                    episode_title: title,
                    source: Some("mango".into()),
                    url: Some(format!("https://www.mgtv.com/b/{}/{}.html", cid, vid)),
                    id: Some(eid),
                }
            })
            .collect()
    }

    // ==================== 弹幕 ====================
    /// id 格式：{cid}_{vid}
    pub async fn comments(&self, id: &str) -> Result<Vec<Comment>> {
        let (cid, vid) = id
            .split_once('_')
            .ok_or_else(|| anyhow!("[mango] invalid episode id: {}", id))?;
        if cid.is_empty() || vid.is_empty() {
            return Ok(vec![]);
        }

        // 1) 视频信息拿时长 "H:MM:SS" / "M:SS"
        let info_url = format!("{}?cid={}&vid={}", VIDEO_INFO, cid, vid);
        let info_text = self
            .http
            .get_text(&info_url, Some("https://www.mgtv.com/"), Some(UA_MAC))
            .await?;
        let info: Value = serde_json::from_str(&info_text)?;
        let time_str = info
            .get("data")
            .and_then(|d| d.get("info"))
            .and_then(|i| i.get("time"))
            .and_then(|t| t.as_str())
            .unwrap_or("0");
        let duration = time_to_second(time_str);
        if duration == 0 {
            return Ok(vec![]);
        }

        // 2) getctlbarrage：若有 cdn_list + cdn_version 走新版，否则 rdbarrage 回退
        let ctl_url = format!(
            "{}?version=8.1.39&abroad=0&uuid=&os=10.15.7&platform=0&mac=&vid={}&pid=&cid={}&ticket=",
            CTL_BARRAGE, vid, cid
        );
        let ctl_text = self
            .http
            .get_text(&ctl_url, Some("https://www.mgtv.com/"), Some(UA_MAC))
            .await
            .unwrap_or_default();
        let cdn = serde_json::from_str::<Value>(&ctl_text)
            .ok()
            .and_then(|c| {
                let d = c.get("data")?;
                let list = d.get("cdn_list")?.as_str()?;
                let ver = d.get("cdn_version")?.as_str()?;
                let first = list.split(',').next()?.to_string();
                Some((first, ver.to_string()))
            });

        // 3) 生成分片 URL（每 60 秒一片）
        let total = (duration / 60) + 1;
        let mut urls = Vec::with_capacity(total as usize);
        match cdn {
            Some((host, ver)) => {
                for i in 0..total {
                    urls.push(format!("https://{}/{}/{}.json", host, ver, i));
                }
            }
            None => {
                for i in 0..total {
                    urls.push(format!(
                        "{}?vid={}&cid={}&time={}",
                        RD_BARRAGE,
                        vid,
                        cid,
                        i * 60_000
                    ));
                }
            }
        }

        // 4) 并发下载分片（每批 30 片），解析 data.items[]
        let mut all = Vec::new();
        for chunk in urls.chunks(30) {
            let tasks: Vec<_> = chunk
                .iter()
                .map(|u| self.http.get_text(u, Some("https://www.mgtv.com/"), Some(UA_MAC)))
                .collect();
            let results = futures::future::join_all(tasks).await;
            for r in results {
                match r {
                    Ok(t) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&t) {
                            if let Some(items) = v
                                .get("data")
                                .and_then(|d| d.get("items"))
                                .and_then(|i| i.as_array())
                            {
                                for it in items {
                                    if let Some(c) = parse_comment(it) {
                                        all.push(c);
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => tracing::warn!("[mango] 分片下载失败: {}", e),
                }
            }
        }
        Ok(all)
    }
}

// ==================== 辅助函数 ====================

fn now_millis() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn md5_hex(s: &str) -> String {
    let mut h = Md5::new();
    h.update(s.as_bytes());
    format!("{:x}", h.finalize())
}

fn as_object(v: &Value) -> Option<&serde_json::Map<String, Value>> {
    v.as_object()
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

fn desc_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::Array(a)) => a
            .first()
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

fn clean_title(s: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in s.chars() {
        if c == '<' {
            in_tag = true;
            continue;
        }
        if c == '>' {
            in_tag = false;
            continue;
        }
        if !in_tag {
            out.push(if c == ':' { '：' } else { c });
        }
    }
    out.trim().to_string()
}

fn extract_year(desc: &str) -> Option<i32> {
    // 匹配 [12][890][0-9][0-9]
    let bytes = desc.as_bytes();
    if bytes.len() < 4 {
        return None;
    }
    for i in 0..bytes.len() - 3 {
        let b = &bytes[i..i + 4];
        if matches!(b[0], b'1' | b'2')
            && matches!(b[1], b'8' | b'9' | b'0')
            && b[2].is_ascii_digit()
            && b[3].is_ascii_digit()
        {
            let s = std::str::from_utf8(b).ok()?;
            if let Ok(y) = s.parse::<i32>() {
                return Some(y);
            }
        }
    }
    None
}

fn extract_media_type(desc: &str) -> String {
    let first = desc.split('/').next().unwrap_or("").trim();
    let t = first.strip_prefix("类型:").unwrap_or(first).trim();
    if t.contains("电影") || t.to_lowercase().contains("movie") {
        "电影"
    } else if t.contains("动漫") || t.contains("动画") || t.to_lowercase().contains("anime") {
        "动漫"
    } else if t.contains("综艺") || t.contains("真人秀") || t.to_lowercase().contains("variety") {
        "综艺"
    } else if t.contains("纪录片") || t.to_lowercase().contains("documentary") {
        "纪录片"
    } else {
        "电视剧"
    }
    .to_string()
}

/// 从标题里提取 "第N期" / "第N集" 的 N（支持阿拉伯数字与简单中文数字）
fn extract_cn_num(s: &str, unit: char) -> Option<u64> {
    let marker = format!("第",);
    let pos = s.find(&marker)?;
    let rest = &s[pos + marker.len()..];
    // 阿拉伯数字
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if !digits.is_empty() {
        return digits.parse().ok();
    }
    // 中文数字（一到九十九，够用）
    let cn = ['零', '一', '二', '三', '四', '五', '六', '七', '八', '九'];
    let chars: Vec<char> = rest.chars().take(4).collect();
    let mut value = 0u64;
    let mut found = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '十' {
            value = if value == 0 { 10 } else { value * 10 };
            found = true;
            i += 1;
        } else if let Some(d) = cn.iter().position(|x| *x == c) {
            value += d as u64;
            found = true;
            i += 1;
            if i < chars.len() && chars[i] == '十' {
                value *= 10;
                i += 1;
            }
        } else {
            break;
        }
        if found && !rest.contains(unit) {
            break;
        }
    }
    if found { Some(value) } else { None }
}

fn time_to_second(t: &str) -> u64 {
    let parts: Vec<u64> = t
        .split(':')
        .map(|p| p.trim().parse::<u64>().unwrap_or(0))
        .collect();
    match parts.len() {
        3 => parts[0] * 3600 + parts[1] * 60 + parts[2],
        2 => parts[0] * 60 + parts[1],
        1 => parts[0],
        _ => 0,
    }
}

/// 解析单条弹幕（time 为毫秒 -> 秒；v2_position 1=顶端 2=底部；v2_color 取左右均值）
fn parse_comment(it: &Value) -> Option<Comment> {
    let content = str_val(it, "content")?;
    let time = num_or_str(it.get("time"))
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0)
        / 1000.0;
    let user_id = num_or_str(it.get("uid"));
    let like = num_or_str(it.get("v2_up_count")).and_then(|s| s.parse::<i64>().ok());
    let mut mode = 1;
    if let Some(pos) = num_or_str(it.get("v2_position")) {
        match pos.as_str() {
            "1" => mode = 5, // 顶端
            "2" => mode = 4, // 底部
            _ => {}
        }
    }
    let color = it.get("v2_color").and_then(transform_v2_color).unwrap_or(0xffffff);
    Some(Comment {
        cid: num_or_str(it.get("ids")),
        text: content,
        time,
        mode,
        color,
        user_id,
        like,
        source: None,
        p: None,
        m: None,
    })
}

fn transform_v2_color(v: &Value) -> Option<i32> {
    fn rgb_int(x: Option<&Value>) -> i32 {
        let Some(x) = x else { return -1 };
        let r = x.get("r").and_then(|v| v.as_i64()).unwrap_or(-1);
        let g = x.get("g").and_then(|v| v.as_i64()).unwrap_or(-1);
        let b = x.get("b").and_then(|v| v.as_i64()).unwrap_or(-1);
        if !(0..=255).contains(&r) || !(0..=255).contains(&g) || !(0..=255).contains(&b) {
            -1
        } else {
            (r * 65536 + g * 256 + b) as i32
        }
    }
    let left = rgb_int(v.get("color_left"));
    let right = rgb_int(v.get("color_right"));
    match (left, right) {
        (-1, -1) => None,
        (-1, x) => Some(x),
        (x, -1) => Some(x),
        (x, y) => Some((x + y) / 2),
    }
}
