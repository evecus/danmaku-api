//! 优酷视频源（Rust 原生移植）。
//! 对齐 danmu_api/sources/youku.js：
//!   search   -> search.youku.com/api/search
//!   episodes -> openapi.youku.com/v2/shows/videos.json
//!   comments -> acs.youku.com mtop 签名弹幕接口

use crate::http_client::{HttpClient, UA_PC};
use crate::models::{Anime, Comment, Episode};
use crate::sources::tencent::percent_encode;
use anyhow::Result;
use md5::{Digest, Md5};
use serde::Deserialize;

const SEARCH_URL: &str = "https://search.youku.com/api/search";
const SHOWS_VIDEOS: &str = "https://openapi.youku.com/v2/shows/videos.json";
const VIDEO_INFO: &str = "https://openapi.youku.com/v2/videos/show.json";
const MTOP_TOKEN: &str = "https://acs.youku.com/h5/mtop.com.youku.aplatform.weakget/1.0/?jsv=2.5.1&appKey=24679788";
const DANMU_API: &str = "https://acs.youku.com/h5/mopen.youku.danmu.list/1.0/";
const UA_YK: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/79.0.3945.88 Safari/537.36";

pub struct YoukuSource {
    http: HttpClient,
}

impl YoukuSource {
    pub fn new(http: HttpClient) -> Self { Self { http } }

    pub async fn search(&self, keyword: &str) -> Result<Vec<Anime>> {
        let ua = percent_encode(UA_PC);
        let url = format!(
            "{}?keyword={}&userAgent={}&site=1&categories=0&ftype=0&ob=0&pg=1",
            SEARCH_URL,
            percent_encode(keyword),
            ua
        );
        let text = self.http.get_text(&url, Some("https://www.youku.com/"), Some(UA_PC)).await?;
        let resp: SearchResp = serde_json::from_str(&text)?;
        let mut results = Vec::new();
        for comp in resp.page_component_list.unwrap_or_default() {
            let Some(cd) = comp.common_data else { continue };
            if cd.is_youku != Some(1) && cd.has_youku != Some(1) { continue; }
            let Some(title_dto) = cd.title_dto.as_ref() else { continue };
            let title = title_dto.display_name.clone().unwrap_or_default();
            let skip = ["中配版", "抢先看", "非正片", "解读", "揭秘", "赏析", "《"];
            if skip.iter().any(|k| title.contains(k)) { continue; }
            let feature = cd.feature.clone().unwrap_or_default();
            let year = extract_year(&feature);
            let cleaned = clean_title(&title);
            if cleaned.is_empty() { continue; }
            let cats = cd.cats.clone().unwrap_or_default().to_lowercase();
            let feat_low = feature.to_lowercase();
            let media_type = extract_media_type(&cats, &feat_low);
            let img = cd.poster_dto.as_ref().and_then(|p| p.v_thumb_url.clone());
            results.push(Anime {
                anime_id: cd.show_id.clone().unwrap_or_default(),
                anime_title: cleaned,
                img_url: img,
                type_description: Some(media_type),
                source: Some("youku".into()),
                year,
                episode_count: cd.episode_total,
            });
        }
        Ok(results)
    }

    pub async fn episodes(&self, show_id: &str) -> Result<Vec<Episode>> {
        let url = format!(
            "{}?client_id=53e6cc67237fc59a&package=com.huawei.hwvplayer.youku&ext=show&show_id={}&page=1&count=100",
            SHOWS_VIDEOS, show_id
        );
        let text = self.http.get_text(&url, None, Some(UA_PC)).await?;
        let resp: VideosResp = serde_json::from_str(&text)?;
        let mut results = Vec::new();
        for v in resp.videos.unwrap_or_default() {
            let vid = v.id.clone().unwrap_or_default();
            if vid.is_empty() { continue; }
            let title = v.title.clone().unwrap_or_else(|| v.show_title.clone().unwrap_or_default());
            results.push(Episode {
                episode_id: vid.clone(),
                episode_id_camel: None,
                episode_title: title,
                source: Some("youku".into()),
                url: Some(format!("https://v.youku.com/v_show/id_{}.html", vid)),
                id: Some(vid),
            });
        }
        Ok(results)
    }

    /// 弹幕：获取 mtop token -> 逐分段签名请求
    pub async fn comments(&self, id: &str) -> Result<Vec<Comment>> {
        // 从 URL 或 vid 提取 video_id
        let video_id = extract_video_id(id);
        if video_id.is_empty() {
            return Ok(vec![]);
        }

        // 视频时长
        let info_url = format!(
            "{}?client_id=53e6cc67237fc59a&video_id={}&package=com.huawei.hwvplayer.youku&ext=show",
            VIDEO_INFO, video_id
        );
        let info_text = self.http.get_text(&info_url, None, Some(UA_YK)).await?;
        let info: VideoInfo = serde_json::from_str(&info_text)?;
        // duration 可能是小数（如 "3546.68"），先按 f64 解析再取整
        let duration = info.duration.and_then(|d| d.parse::<f64>().ok()).map(|d| d as u64).unwrap_or(0);
        if duration == 0 { return Ok(vec![]); }

        // 获取 _m_h5_tk / _m_h5_tk_enc（mtop token 必须成对下发、成对回传）
        // 注意：set-cookie 可能有多个 header，全部拼接后再提取，避免漏掉 enc
        let token_resp = self.http.client_for_cookie().get(MTOP_TOKEN).header("User-Agent", UA_YK).send().await?;
        let mut set_cookie = String::new();
        for v in token_resp.headers().get_all(reqwest::header::SET_COOKIE).iter() {
            if let Ok(s) = v.to_str() {
                set_cookie.push_str(s);
                set_cookie.push(';');
            }
        }
        let m_h5_tk = match extract_cookie(&set_cookie, "_m_h5_tk=") {
            Some(t) => t,
            None => { tracing::warn!("[youku] 未获取到 _m_h5_tk"); return Ok(vec![]); }
        };
        let m_h5_tk_enc = match extract_cookie(&set_cookie, "_m_h5_tk_enc=") {
            Some(t) => t,
            None => { tracing::warn!("[youku] 未获取到 _m_h5_tk_enc"); return Ok(vec![]); }
        };

        // 本地兜底 cna：24 位字母数字（与原 JS generateLocalCna 等价格式）
        let cna = generate_cna();
        let step = 60u64;
        let max_mat = duration / step + 1;
        let mut all = Vec::new();

        for mat in 0..max_mat {
            match self.fetch_segment(mat, &video_id, &m_h5_tk, &m_h5_tk_enc, &cna).await {
                Ok(mut seg) => all.append(&mut seg),
                Err(e) => tracing::warn!("[youku] 分段 {} 失败: {}", mat, e),
            }
        }
        Ok(all)
    }

    async fn fetch_segment(&self, mat: u64, video_id: &str, m_h5_tk: &str, m_h5_tk_enc: &str, cna: &str) -> Result<Vec<Comment>> {
        use std::time::{SystemTime, UNIX_EPOCH};
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as u64;

        // 手动构造 msg JSON 字符串，严格保持 JS 的字段插入顺序（serde_json 默认按字母序排，会破坏签名）
        // JS: { ctime, ctype, cver, guid, mat, mcount, pid, sver, type, vid }
        let msg_str = format!(
            "{{\"ctime\":{},\"ctype\":10004,\"cver\":\"v1.0\",\"guid\":\"{}\",\"mat\":{},\"mcount\":1,\"pid\":0,\"sver\":\"3.1.0\",\"type\":1,\"vid\":\"{}\"}}",
            now, cna, mat, video_id
        );
        let b64 = base64_encode(&utf8_to_latin1(&msg_str));
        let msg_sign = md5_hex(format!("{}MkmC9SoIw6xCkSKHhJ7b5D2r51kBiREr", b64).as_bytes());

        // JS: msg.msg = b64; msg.sign = md5sign; 追加在末尾，顺序不可变
        let data = format!(
            "{{\"ctime\":{},\"ctype\":10004,\"cver\":\"v1.0\",\"guid\":\"{}\",\"mat\":{},\"mcount\":1,\"pid\":0,\"sver\":\"3.1.0\",\"type\":1,\"vid\":\"{}\",\"msg\":\"{}\",\"sign\":\"{}\"}}",
            now, cna, mat, video_id, b64, msg_sign
        );

        let t = now;
        let tk32 = &m_h5_tk[..32.min(m_h5_tk.len())];
        let sign = md5_hex(format!("{}&{}&24679788&{}", tk32, t, data).as_bytes());
        let params = format!(
            "jsv=2.5.6&appKey=24679788&t={}&sign={}&api=mopen.youku.danmu.list&v=1.0&type=originaljson&dataType=jsonp&timeout=20000&jsonpIncPrefix=utility",
            t, sign
        );
        let url = format!("{}?{}", DANMU_API, params);
        // 关键修复：两个 token 都要回传
        let cookie = format!("_m_h5_tk={};_m_h5_tk_enc={};", m_h5_tk, m_h5_tk_enc);
        let body = format!("data={}", percent_encode(&data));

        let text = self.http.post_form(&url, &body, &cookie, Some("https://v.youku.com"), Some(UA_YK)).await?;
        // mtop 返回 jsonp: utility({...})，剥掉回调壳
        let json_text = if text.trim_start().starts_with("utility(") {
            let s = text.trim();
            if let (Some(a), Some(b)) = (s.find('('), s.rfind(')')) {
                s[a + 1..b].to_string()
            } else { text.clone() }
        } else { text.clone() };
        // 若签名/token 错误，mtop 返回顶层 ret/错误码，先打印便于诊断
        if mat == 0 && !json_text.contains("\"result\"") {
            tracing::warn!("[youku] mtop 首段响应: {}", &json_text[..json_text.len().min(300)]);
        }
        let resp: MtopResp = serde_json::from_str(&json_text)?;
        let mut results = Vec::new();
        if let Some(data_str) = resp.data.and_then(|d| d.result) {
            if let Ok(inner) = serde_json::from_str::<InnerResult>(&data_str) {
                if inner.code.as_deref() != Some("-1") {
                    for item in inner.data.and_then(|d| d.result).unwrap_or_default() {
                        results.push(format_comment(item));
                    }
                }
            }
        }
        Ok(results)
    }
}

fn format_comment(item: YkDanmu) -> Comment {
    let mut color = 0xffffffi32;
    let mut mode = 1;
    let mut like = 0i64;
    if let Some(prop_str) = item.propertis.as_deref() {
        if let Ok(prop) = serde_json::from_str::<serde_json::Value>(prop_str) {
            if let Some(c) = prop.get("color") {
                color = c.as_str().and_then(|s| s.parse().ok())
                    .or_else(|| c.as_i64().map(|x| x as i32))
                    .unwrap_or(0xffffff);
            }
            match prop.get("pos").and_then(|x| x.as_i64()) {
                Some(1) => mode = 5,
                Some(2) => mode = 4,
                _ => {}
            }
        }
    }
    if let Some(ext) = item.ext_fields {
        like = ext.vote_up.and_then(|x| x.parse().ok()).unwrap_or(0);
    }
    let time = item.playat.and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0) / 1000.0;
    Comment {
        cid: None,
        text: item.content.unwrap_or_default(),
        time,
        mode,
        color,
        user_id: None,
        like: Some(like),
        source: None,
        p: None,
        m: None,
    }
}

fn extract_video_id(id: &str) -> String {
    if let Some(pos) = id.find("vid=") {
        let rest = &id[pos + 4..];
        return rest.split('&').next().unwrap_or(rest).to_string();
    }
    // v_show/id_XNjQ4...html
    let last = id.trim_end_matches('/').rsplit('/').next().unwrap_or(id);
    last.trim_start_matches("id_").split('.').next().unwrap_or(last).to_string()
}

/// 生成 24 位字母数字的本地兜底 cna（对齐 JS generateLocalCna 的格式）
fn generate_cna() -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    use std::time::{SystemTime, UNIX_EPOCH};
    let seed = SystemTime::now().duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64).unwrap_or(0x9E3779B97F4A7C15);
    // 简单 xorshift 伪随机，避免引入 rand 依赖
    let mut x = seed | 1;
    let mut out = String::with_capacity(24);
    for _ in 0..24 {
        x ^= x << 13; x ^= x >> 7; x ^= x << 17;
        out.push(CHARS[(x % CHARS.len() as u64) as usize] as char);
    }
    out
}

fn extract_cookie(cookies: &str, key: &str) -> Option<String> {
    for part in cookies.split(';') {
        let part = part.trim();
        if let Some(v) = part.strip_prefix(key) {
            return Some(v.split(';').next().unwrap_or(v).to_string());
        }
    }
    None
}

fn extract_year(feature: &str) -> Option<i32> {
    let bytes = feature.as_bytes();
    for i in 0..bytes.len().saturating_sub(3) {
        if let Ok(s) = std::str::from_utf8(&bytes[i..i + 4]) {
            if let Ok(y) = s.parse::<i32>() {
                if (1000..=2999).contains(&y) { return Some(y); }
            }
        }
    }
    None
}

fn clean_title(title: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    let mut in_bracket = false;
    for c in title.chars() {
        if c == '<' { in_tag = true; continue; }
        if c == '>' { in_tag = false; continue; }
        if in_tag { continue; }
        if c == '【' { in_bracket = true; continue; }
        if c == '】' { in_bracket = false; continue; }
        if in_bracket { continue; }
        out.push(if c == ':' { '：' } else { c });
    }
    out.trim().to_string()
}

fn extract_media_type(cats: &str, feature: &str) -> String {
    let check = |s: &str| -> Option<&'static str> {
        if s.contains("动漫") || s.contains("anime") { Some("动漫") }
        else if s.contains("电影") || s.contains("movie") { Some("电影") }
        else if s.contains("电视剧") || s.contains("drama") { Some("电视剧") }
        else if s.contains("综艺") || s.contains("variety") { Some("综艺") }
        else { None }
    };
    check(cats).or_else(|| check(feature)).unwrap_or("电视剧").to_string()
}

fn utf8_to_latin1(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if (c as u32) > 255 {
            out.push_str(&percent_encode(&c.to_string()));
        } else {
            out.push(c);
        }
    }
    out
}

fn base64_encode(input: &str) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(input.as_bytes())
}

fn md5_hex(data: &[u8]) -> String {
    let mut h = Md5::new();
    h.update(data);
    format!("{:x}", h.finalize())
}

// ============ 数据模型 ============

#[derive(Debug, Deserialize, Default)]
struct SearchResp { #[serde(rename = "pageComponentList", default)] page_component_list: Option<Vec<Component>> }

#[derive(Debug, Deserialize, Default)]
struct Component { #[serde(rename = "commonData", default)] common_data: Option<CommonData> }

#[derive(Debug, Deserialize, Default)]
struct CommonData {
    #[serde(rename = "isYouku", default)] is_youku: Option<i32>,
    #[serde(rename = "hasYouku", default)] has_youku: Option<i32>,
    #[serde(rename = "titleDTO", default)] title_dto: Option<TitleDto>,
    feature: Option<String>,
    cats: Option<String>,
    #[serde(rename = "showId", default)] show_id: Option<String>,
    #[serde(rename = "posterDTO", default)] poster_dto: Option<PosterDto>,
    #[serde(rename = "episodeTotal", default)] episode_total: Option<i32>,
}

#[derive(Debug, Deserialize, Default)]
struct TitleDto { #[serde(rename = "displayName", default)] display_name: Option<String> }

#[derive(Debug, Deserialize, Default)]
struct PosterDto { #[serde(rename = "vThumbUrl", default)] v_thumb_url: Option<String> }

#[derive(Debug, Deserialize, Default)]
struct VideosResp { videos: Option<Vec<Video>> }

#[derive(Debug, Deserialize, Default)]
struct Video {
    id: Option<String>,
    title: Option<String>,
    #[serde(rename = "show_title", default)] show_title: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct VideoInfo { duration: Option<String> }

#[derive(Debug, Deserialize, Default)]
struct MtopResp { data: Option<MtopData> }

#[derive(Debug, Deserialize, Default)]
struct MtopData { result: Option<String> }

/// 兼容字段：数字或字符串都转成 Option<String>（优酷 API 同一字段时数值时字符串）
fn num_or_str<'de, D>(d: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum N { S(String), I(i64), F(f64) }
    let v = Option::<N>::deserialize(d)?;
    Ok(v.map(|n| match n {
        N::S(s) => s,
        N::I(i) => i.to_string(),
        N::F(f) => f.to_string(),
    }))
}

#[derive(Debug, Deserialize, Default)]
struct InnerResult {
    #[serde(default, deserialize_with = "num_or_str")]
    code: Option<String>,
    data: Option<InnerData>,
}

#[derive(Debug, Deserialize, Default)]
struct InnerData { result: Option<Vec<YkDanmu>> }

#[derive(Debug, Deserialize, Default)]
struct YkDanmu {
    content: Option<String>,
    #[serde(default, deserialize_with = "num_or_str")]
    playat: Option<String>,
    propertis: Option<String>,
    #[serde(rename = "extFields", default)] ext_fields: Option<ExtFields>,
}

#[derive(Debug, Deserialize, Default)]
struct ExtFields {
    #[serde(rename = "voteUp", default, deserialize_with = "num_or_str")]
    vote_up: Option<String>,
}
