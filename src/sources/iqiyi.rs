//! 爱奇艺视频源（Rust 原生移植，search / episodes / comments 全通）。
//! 对齐 danmu_api/sources/iqiyi.js：
//!   search   -> mesh.if.iqiyi.com/portal/lw/search/homePageV3
//!   episodes -> video_id --XOR--> entity_id -> www.iqiyi.com/.../base_info (签名)
//!   comments -> decode -> baseinfo(时长) -> cmts.iqiyi.com .br 分片
//!                -> brotli 解压 -> XML 或 protobuf 解析

use crate::http_client::{HttpClient, UA_MAC, UA_PC};
use crate::models::{Anime, Comment, Episode};
use crate::sources::tencent::percent_encode;
use anyhow::{anyhow, Result};
use md5::{Digest, Md5};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Read;

const SEARCH_URL: &str = "https://mesh.if.iqiyi.com/portal/lw/search/homePageV3";
const BASE_INFO: &str = "https://www.iqiyi.com/prelw/tvg/v2/lw/base_info";
// 电影正片用 mesh 域名的 base_info（原版 iqiyi.js _getMovieVideoId）
const MOVIE_BASE_INFO: &str = "https://mesh.if.iqiyi.com/tvg/v2/lw/base_info";
const DECODE_URL: &str = "https://pcw-api.iq.com/api/decode";
const VIDEO_BASEINFO: &str = "https://pcw-api.iqiyi.com/video/video/baseinfo";
const DM_BASE: &str = "https://cmts.iqiyi.com/bullet";
const XOR_KEY: u64 = 0x7570_6971_676c;
const SECRET: &str = "howcuteitis";

pub struct IqiyiSource {
    http: HttpClient,
}

impl IqiyiSource {
    pub fn new(http: HttpClient) -> Self {
        Self { http }
    }

    // ============ 搜索 ============
    pub async fn search(&self, keyword: &str) -> Result<Vec<Anime>> {
        let params = format!(
            "key={}&current_page=1&mode=1&source=input&pcv=13.074.22699&version=13.074.22699&pageNum=1&pageSize=25&u=f6440fc5d919dca1aea12b6aff56e1c7&scale=200&userVip=0&conduit=&vipType=-1&osShortName=win10&dataType=&appMode=&ad=%7B%22lm%22%3A3%7D&adExt=%7B%22r%22%3A%222.1.5-ares6-pure%22%7D",
            percent_encode(keyword)
        );
        let url = format!("{}?{}", SEARCH_URL, params);
        let text = self
            .http
            .get_text(&url, Some("https://www.iqiyi.com/"), Some(UA_PC))
            .await?;
        let root: Value = serde_json::from_str(&text)?;
        if str_val(&root, "code").as_deref() == Some("-1") {
            tracing::warn!("[iqiyi] search 风控 code=-1");
            return Ok(vec![]);
        }

        let mut results = Vec::new();
        if let Some(templates) = root
            .get("data")
            .and_then(|d| d.get("templates"))
            .and_then(|t| t.as_array())
        {
            for tpl in templates {
                let tpl_type = tpl.get("template").and_then(|x| x.as_i64()).unwrap_or(0);
                let mut albums: Vec<&Value> = Vec::new();
                if tpl_type == 112 {
                    if let Some(arr) = tpl.get("intentAlbumInfos").and_then(|x| x.as_array()) {
                        albums.extend(arr);
                    }
                } else if matches!(tpl_type, 101 | 102 | 103) {
                    if let Some(a) = tpl.get("albumInfo") {
                        albums.push(a);
                    }
                }
                for album in albums {
                    if let Some(a) = filter_album(album) {
                        results.push(a);
                    }
                }
            }
        }
        Ok(results)
    }

    // ============ 分集 ============
    pub async fn episodes(&self, id: &str) -> Result<Vec<Episode>> {
        // 电影：movie_{qipuId}，走 base_info 取 videoId，返回单个"正片"
        if let Some(qipu) = id.strip_prefix("movie_") {
            return self.movie_episode(qipu).await;
        }

        // video_id(36进制) -> entity_id；纯数字 id 直接用
        let entity = if !id.is_empty() && id.bytes().all(|c| c.is_ascii_digit()) {
            id.to_string()
        } else {
            video_id_to_entity(id)
        };
        if entity.is_empty() {
            return Ok(vec![]);
        }

        let text = self.fetch_base_info(&entity).await?;
        let root: Value = serde_json::from_str(&text)?;
        if root.get("status_code").and_then(|x| x.as_i64()) != Some(0) {
            tracing::warn!("[iqiyi] base_info status_code 非 0");
            return Ok(vec![]);
        }
        let tabs = root
            .get("data")
            .and_then(|d| d.get("template"))
            .and_then(|t| t.get("tabs"))
            .and_then(|x| x.as_array());
        let Some(tabs) = tabs else { return Ok(vec![]) };
        let Some(blocks) = tabs.first().and_then(|t| t.get("blocks")).and_then(|x| x.as_array()) else {
            return Ok(vec![]);
        };

        let mut eps: Vec<Episode> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for b in blocks {
            let bk = b.get("bk_type").and_then(|x| x.as_str()).unwrap_or("");
            let tag = b.get("tag").map(|t| t.to_string()).unwrap_or_default();
            let Some(dd) = b.get("data").and_then(|d| d.get("data")) else { continue };

            if bk == "video_list" && tag.contains("episodes") {
                // 新版：data.data 是 group 数组，每个 group.videos 是分集数组或含 data 的对象
                if let Some(groups) = dd.as_array() {
                    for group in groups {
                        for ep in collect_season_videos(group.get("videos")) {
                            push_episode(&mut eps, &mut seen, ep);
                        }
                    }
                }
            } else if bk == "album_episodes" {
                // 旧版：group.videos.feature_paged 是 {range: [ep,...]} 对象
                if let Some(groups) = dd.as_array() {
                    for group in groups {
                        for ep in collect_season_videos(group.get("videos")) {
                            push_episode(&mut eps, &mut seen, ep);
                        }
                    }
                }
            }
        }
        Ok(eps)
    }

    /// 电影分集：对齐原版 _getMovieVideoId。
    /// movie_{qipuId} -> mesh 域名 base_info -> 从 base_data.page_url / share_url 提取 v_xxx
    async fn movie_episode(&self, qipu: &str) -> Result<Vec<Episode>> {
        let mut p = BTreeMap::new();
        p.insert("entity_id".to_string(), qipu.to_string());
        p.insert("device_id".to_string(), "qd5fwuaj4hunxxdgzwkcqmefeb3ww5hx".into());
        p.insert("auth_cookie".to_string(), String::new());
        p.insert("user_id".to_string(), "0".into());
        p.insert("vip_type".to_string(), "-1".into());
        p.insert("vip_status".to_string(), "0".into());
        p.insert("conduit_id".to_string(), String::new());
        p.insert("pcv".to_string(), "13.103.23529".into());
        p.insert("app_version".to_string(), "13.103.23529".into());
        p.insert("ext".to_string(), String::new());
        p.insert("app_mode".to_string(), "standard".into());
        p.insert("scale".to_string(), "125".into());
        p.insert("timestamp".to_string(), now_millis().to_string());
        p.insert("src".to_string(), "pca_tvg".into());
        p.insert("os".to_string(), String::new());
        p.insert("ad_ext".to_string(), "{\"r\":\"2.5.0-ares6-pure\"}".into());
        let sign = create_sign(&p);
        p.insert("sign".to_string(), sign);
        let qs = p
            .iter()
            .map(|(k, v)| format!("{}={}", k, percent_encode(v)))
            .collect::<Vec<_>>()
            .join("&");
        let url = format!("{}?{}", MOVIE_BASE_INFO, qs);
        let text = self
            .http
            .get_text(&url, Some("https://www.iqiyi.com/"), Some(UA_PC))
            .await?;
        let root: Value = serde_json::from_str(&text)?;
        // 从 base_data.page_url / share_url 提取 v_xxx.html 里的 videoId
        let video_id = find_movie_videoid(&root)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| qipu.to_string());
        tracing::debug!("[iqiyi] 电影 qipu={} -> videoId={}", qipu, video_id);
        Ok(vec![Episode {
            episode_id: video_id.clone(),
            episode_id_camel: None,
            episode_title: "正片".into(),
            source: Some("iqiyi".into()),
            url: Some(format!("https://www.iqiyi.com/v_{}.html", video_id)),
            id: Some(video_id),
        }])
    }

    async fn fetch_base_info(&self, entity: &str) -> Result<String> {
        let mut p = BTreeMap::new();
        p.insert("entity_id".to_string(), entity.to_string());
        p.insert("device_id".to_string(), "qd5fwuaj4hunxxdgzwkcqmefeb3ww5hx".into());
        p.insert("auth_cookie".to_string(), String::new());
        p.insert("user_id".to_string(), "0".into());
        p.insert("vip_type".to_string(), "-1".into());
        p.insert("vip_status".to_string(), "0".into());
        p.insert("conduit_id".to_string(), String::new());
        p.insert("pcv".to_string(), "13.082.22866".into());
        p.insert("app_version".to_string(), "13.082.22866".into());
        p.insert("ext".to_string(), String::new());
        p.insert("app_mode".to_string(), "standard".into());
        p.insert("scale".to_string(), "100".into());
        p.insert("timestamp".to_string(), now_millis().to_string());
        p.insert("src".to_string(), "pca_tvg".into());
        p.insert("os".to_string(), String::new());
        p.insert("ad_ext".to_string(), "{\"r\":\"2.2.0-ares6-pure\"}".into());
        let sign = create_sign(&p);
        p.insert("sign".to_string(), sign);
        // 签名用原始值；发送时才 urlencode（与 JS buildQueryString 一致）
        let qs = p
            .iter()
            .map(|(k, v)| format!("{}={}", k, percent_encode(v)))
            .collect::<Vec<_>>()
            .join("&");
        let url = format!("{}?{}", BASE_INFO, qs);
        let mut last_err = None;
        for attempt in 0..3 {
            match self
                .http
                .get_text(&url, Some("https://www.iqiyi.com/"), Some(UA_PC))
                .await
            {
                Ok(text) => {
                    if let Ok(root) = serde_json::from_str::<Value>(&text) {
                        if root.get("status_code").and_then(|x| x.as_i64()) == Some(0)
                            && root.get("data").and_then(|d| d.get("template")).is_some()
                        {
                            return Ok(text);
                        }
                    }
                    last_err = Some(anyhow!("base_info 响应异常 (attempt {})", attempt));
                }
                Err(e) => last_err = Some(e),
            }
            if attempt < 2 {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("base_info failed")))
    }

    // ============ 弹幕 ============
    pub async fn comments(&self, id: &str) -> Result<Vec<Comment>> {
        let original = extract_tvid(id);
        if original.is_empty() {
            return Ok(vec![]);
        }

        // decode：非纯数字（URL/v_xxx）时先解码出数字 tvid
        let mut tvid = original.clone();
        if !tvid.bytes().all(|c| c.is_ascii_digit()) {
            if let Ok(decoded) = self.decode_tvid(&tvid).await {
                if !decoded.is_empty() {
                    tvid = decoded;
                }
            }
        }

        // baseinfo 拿时长与 displayBarrage
        let mut duration = self.get_duration(&tvid).await.unwrap_or(0);
        // decode 后的 tvid 无效时回退原始 tvid
        if duration == 0 && original != tvid {
            tvid = original.clone();
            duration = self.get_duration(&tvid).await.unwrap_or(0);
        }
        if duration == 0 {
            return Ok(vec![]);
        }

        // 生成分片 URL（60 秒一片，md5 后缀签名）
        let page = (duration / 60) + 1;
        let padded = format!("0000{}", tvid);
        let plen = padded.len();
        let bullet_path = format!("{}/{}", &padded[plen - 4..plen - 2], &padded[plen - 2..]);
        let mut urls = Vec::with_capacity(page as usize);
        for i in 0..page {
            let page_no = i + 1;
            let sg = &md5_hex(&format!("{}_60_{}cbzuw1259a", tvid, page_no))[24..32];
            urls.push(format!(
                "{}/{}/{}_60_{}_{}.br",
                DM_BASE, bullet_path, tvid, page_no, sg
            ));
        }

        // 分批并发下载（每批 40 片），brotli 解压 + XML/protobuf 解析
        let mut all = Vec::new();
        for chunk in urls.chunks(40) {
            let tasks: Vec<_> = chunk.iter().map(|u| self.fetch_segment(u)).collect();
            let results = futures::future::join_all(tasks).await;
            for r in results {
                match r {
                    Ok(mut seg) => all.append(&mut seg),
                    Err(e) => tracing::warn!("[iqiyi] 分片下载失败: {}", e),
                }
            }
        }
        Ok(all)
    }

    async fn decode_tvid(&self, tvid: &str) -> Result<String> {
        let url = format!(
            "{}/{}?platformId=3&modeCode=intl&langCode=sg",
            DECODE_URL, tvid
        );
        let text = self.http.get_text(&url, None, Some(UA_MAC)).await?;
        let root: Value = serde_json::from_str(&text)?;
        Ok(match root.get("data") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => String::new(),
        })
    }

    async fn get_duration(&self, tvid: &str) -> Result<u64> {
        let url = format!("{}/{}", VIDEO_BASEINFO, tvid);
        let text = self.http.get_text(&url, None, Some(UA_MAC)).await?;
        let root: Value = serde_json::from_str(&text)?;
        if root.get("code").and_then(|x| x.as_str()) != Some("A00000") {
            return Ok(0);
        }
        let data = root.get("data").ok_or_else(|| anyhow!("no data"))?;
        if data.get("displayBarrage").and_then(|x| x.as_bool()) == Some(false) {
            return Ok(0);
        }
        let dur = data
            .get("durationSec")
            .and_then(|x| x.as_u64().or_else(|| x.as_str().and_then(|s| s.parse().ok())))
            .unwrap_or(0);
        Ok(dur)
    }

    async fn fetch_segment(&self, url: &str) -> Result<Vec<Comment>> {
        let resp = self
            .http
            .client_for_cookie()
            .get(url)
            .header("User-Agent", UA_MAC)
            .header("Accept-Encoding", "br")
            .header("Content-Type", "application/octet-stream")
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            return Ok(vec![]); // 404 等视为无弹幕
        }
        let raw = resp.bytes().await?.to_vec();
        if raw.is_empty() {
            return Ok(vec![]);
        }
        // reqwest 可能已按 Content-Encoding 解压；尝试再解压，失败则视为明文
        let payload = {
            let mut out = Vec::new();
            let mut dec = brotli::Decompressor::new(&raw[..], 4096);
            match dec.read_to_end(&mut out) {
                Ok(_) if !out.is_empty() => out,
                _ => raw.clone(),
            }
        };
        // 首字节 60 = '<'，XML 格式
        if payload.first() == Some(&b'<') {
            let xml = String::from_utf8_lossy(&payload);
            Ok(parse_xml_danmu(&xml))
        } else {
            Ok(parse_proto_danmu(&payload))
        }
    }
}

// ============ 辅助算法 ============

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

/// JS parseInt(vid, 36)
fn parse_base36(s: &str) -> u64 {
    let mut n = 0u64;
    for c in s.bytes() {
        let d = match c {
            b'0'..=b'9' => (c - b'0') as u64,
            b'a'..=b'z' => (c - b'a' + 10) as u64,
            b'A'..=b'Z' => (c - b'A' + 10) as u64,
            _ => break,
        };
        n = n.saturating_mul(36).saturating_add(d);
    }
    n
}

/// _videoIdToEntityId：base36 -> XOR -> 小值偏移
fn video_id_to_entity(vid: &str) -> String {
    let x = parse_base36(vid) ^ XOR_KEY;
    if x < 900_000 {
        (100 * (x + 900_000)).to_string()
    } else {
        x.to_string()
    }
}

/// _createSign：参数按 key 排序拼 k=v&...&secret_key=howcuteitis，MD5 转大写
fn create_sign(params: &BTreeMap<String, String>) -> String {
    let s = params
        .iter()
        .filter(|(k, _)| k.as_str() != "sign")
        .map(|(k, v)| format!("{}={}", k, v))
        .collect::<Vec<_>>()
        .join("&");
    md5_hex(&format!("{}&secret_key={}", s, SECRET)).to_uppercase()
}

/// 从 id 提取 tvid：纯数字直接用；URL/v_xxx 提取 v_ 后的 alnum
fn extract_tvid(id: &str) -> String {
    if !id.is_empty() && id.bytes().all(|c| c.is_ascii_digit()) {
        return id.to_string();
    }
    if let Some(pos) = id.find("v_") {
        let rest = &id[pos + 2..];
        let end = rest
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(rest.len());
        return rest[..end].to_string();
    }
    id.to_string()
}

fn collect_season_videos(videos: Option<&Value>) -> Vec<&Value> {
    let Some(v) = videos else { return vec![] };
    // feature_paged: {range: [ep,...]}
    if let Some(fp) = v.get("feature_paged") {
        let mut out = Vec::new();
        if let Some(obj) = fp.as_object() {
            for arr in obj.values() {
                if let Some(a) = arr.as_array() {
                    out.extend(a.iter());
                }
            }
        }
        return out;
    }
    // data.videos 数组
    if let Some(arr) = v.get("data").and_then(|d| d.get("videos")).and_then(|x| x.as_array()) {
        return arr.iter().collect();
    }
    // videos 自身是数组
    if let Some(arr) = v.as_array() {
        let mut out = Vec::new();
        for seg in arr {
            if let Some(a) = seg.as_array() {
                out.extend(a.iter());
            } else if let Some(a) = seg.get("data").and_then(|x| x.as_array()) {
                out.extend(a.iter());
            }
        }
        return out;
    }
    // 对象里含 data 数组的字段
    let mut out = Vec::new();
    if let Some(obj) = v.as_object() {
        for val in obj.values() {
            if let Some(a) = val.get("data").and_then(|x| x.as_array()) {
                out.extend(a.iter());
            }
        }
    }
    out
}

fn push_episode(eps: &mut Vec<Episode>, seen: &mut std::collections::HashSet<String>, ep: &Value) {
    if ep.get("content_type").and_then(|x| x.as_i64()) != Some(1) {
        return;
    }
    let play_url = ep.get("play_url").and_then(|x| x.as_str()).unwrap_or("");
    let tvid = match extract_tvid_from_playurl(play_url) {
        Some(t) => t,
        None => return,
    };
    let Some(link) = ep.get("page_url").and_then(|x| x.as_str()) else { return };
    if !seen.insert(tvid.clone()) {
        return;
    }
    let mut title = ep
        .get("short_display_name")
        .and_then(|x| x.as_str())
        .or_else(|| ep.get("title").and_then(|x| x.as_str()))
        .unwrap_or("未知分集")
        .to_string();
    if let Some(sub) = ep.get("subtitle").and_then(|x| x.as_str()) {
        if !sub.is_empty() && !title.contains(sub) {
            title.push(' ');
            title.push_str(sub);
        }
    }
    eps.push(Episode {
        episode_id: tvid.clone(),
        episode_id_camel: None,
        episode_title: title,
        source: Some("iqiyi".into()),
        url: Some(link.to_string()),
        id: Some(tvid),
    });
}

fn extract_tvid_from_playurl(play_url: &str) -> Option<String> {
    let pos = play_url.find("tvid=")? + 5;
    let rest = &play_url[pos..];
    let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    if end == 0 { None } else { Some(rest[..end].to_string()) }
}

fn find_movie_videoid(root: &Value) -> Option<String> {
    // 优先：base_data.page_url / share_url 里的 v_xxx.html（原版 _getMovieVideoId 主路径）
    if let Some(bd) = root.get("data").and_then(|d| d.get("base_data")) {
        for key in ["page_url", "share_url", "play_url"] {
            if let Some(url) = bd.get(key).and_then(|x| x.as_str()) {
                if let Some(pos) = url.find("v_") {
                    let rest = &url[pos + 2..];
                    let id: String = rest
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric())
                        .collect();
                    if !id.is_empty() {
                        return Some(id);
                    }
                }
            }
        }
    }
    // 兜底：递归找 tvId / videoId / vid 字段
    fn walk(v: &Value) -> Option<String> {
        match v {
            Value::Object(m) => {
                for key in ["tvId", "videoId", "vid", "tvid"] {
                    if let Some(x) = m.get(key) {
                        let s = match x {
                            Value::String(s) => s.clone(),
                            Value::Number(n) => n.to_string(),
                            _ => continue,
                        };
                        if !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()) {
                            return Some(s);
                        }
                    }
                }
                for val in m.values() {
                    if let Some(s) = walk(val) {
                        return Some(s);
                    }
                }
                None
            }
            Value::Array(a) => a.iter().find_map(walk),
            _ => None,
        }
    }
    walk(root)
}

fn str_val(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(|x| x.as_str().map(|s| s.to_string()))
}

fn num_or_str(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn extract_year_str(album: &Value) -> String {
    if let Some(y) = album.get("year") {
        match y {
            Value::Object(m) => {
                return m
                    .get("value")
                    .or_else(|| m.get("name"))
                    .and_then(|x| {
                        x.as_str()
                            .map(|s| s.to_string())
                            .or_else(|| x.as_u64().map(|n| n.to_string()))
                    })
                    .unwrap_or_default();
            }
            Value::String(s) => return s.clone(),
            Value::Number(n) => return n.to_string(),
            _ => {}
        }
    }
    str_val(album, "superscript").unwrap_or_default()
}

fn extract_link_id(url: &str) -> Option<String> {
    let pos = url.find("v_")? + 2;
    let rest = &url[pos..];
    let end = rest.find(".html").unwrap_or(rest.len());
    let id = &rest[..end];
    if id.is_empty() {
        None
    } else {
        Some(id.to_string())
    }
}

fn clean_title(title: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in title.chars() {
        if c == '<' {
            in_tag = true;
            continue;
        }
        if c == '>' {
            in_tag = false;
            continue;
        }
        if in_tag {
            continue;
        }
        out.push(if c == ':' { '：' } else { c });
    }
    out.trim().to_string()
}

fn filter_album(album: &Value) -> Option<Anime> {
    let title = str_val(album, "title")?;
    if str_val(album, "btnText").as_deref() == Some("外站付费播放") {
        return None;
    }
    let channel = str_val(album, "channel").unwrap_or_default();
    let media_type = if channel.contains("电影") {
        "电影"
    } else if channel.contains("动漫") {
        "动漫"
    } else if channel.contains("综艺") {
        "综艺"
    } else if channel.contains("纪录片") {
        "纪录片"
    } else if channel.contains("电视剧") {
        "电视剧"
    } else {
        return None;
    };

    let year_str = extract_year_str(album);
    let year = if year_str.len() == 4 {
        year_str.parse::<i32>().ok()
    } else {
        None
    };
    let cleaned = clean_title(&title);
    if cleaned.is_empty() {
        return None;
    }
    let img = str_val(album, "img").or_else(|| str_val(album, "imgH"));

    if media_type == "电影" {
        let qipu = num_or_str(album.get("qipuId").or_else(|| album.get("playQipuId")))?;
        return Some(Anime {
            anime_id: format!("movie_{}", qipu),
            anime_title: cleaned,
            img_url: img,
            type_description: Some(media_type.into()),
            source: Some("iqiyi".into()),
            year,
            episode_count: Some(1),
        });
    }

    let page_url = str_val(album, "pageUrl")?;
    let link_id = extract_link_id(&page_url)?;
    let episode_count = album
        .get("totalNumber")
        .and_then(|x| x.as_i64())
        .map(|x| x as i32)
        .or_else(|| {
            album
                .get("videos")
                .and_then(|x| x.as_array())
                .map(|a| a.len() as i32)
        });

    Some(Anime {
        anime_id: link_id,
        anime_title: cleaned,
        img_url: img,
        type_description: Some(media_type.into()),
        source: Some("iqiyi".into()),
        year,
        episode_count,
    })
}

// ============ XML / Protobuf 弹幕解析 ============

fn parse_xml_danmu(xml: &str) -> Vec<Comment> {
    fn extract(tag: &str, xml: &str) -> Vec<String> {
        let open = format!("<{}>", tag);
        let close = format!("</{}>", tag);
        let mut out = Vec::new();
        let mut rest = xml;
        while let Some(a) = rest.find(&open) {
            let start = a + open.len();
            if let Some(b) = rest[start..].find(&close) {
                out.push(rest[start..start + b].to_string());
                rest = &rest[start + b + close.len()..];
            } else {
                break;
            }
        }
        out
    }
    let contents = extract("content", xml);
    let times = extract("showTime", xml);
    let colors = extract("color", xml);
    let likes = extract("likeCount", xml);
    let mut out = Vec::new();
    for (i, content) in contents.iter().enumerate() {
        let time = times.get(i).and_then(|s| s.parse().ok()).unwrap_or(0.0);
        let color = colors.get(i).and_then(|s| parse_color(s)).unwrap_or(0xffffff);
        let like = likes.get(i).and_then(|s| s.parse().ok()).unwrap_or(0);
        out.push(make_comment(content, time, color, like));
    }
    out
}

#[derive(Debug)]
struct PField {
    num: u64,
    wire: u64,
    bytes: Option<Vec<u8>>,
    value: Option<String>,
}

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

fn parse_fields(b: &[u8]) -> Vec<PField> {
    let mut fields = Vec::new();
    let mut off = 0usize;
    while off < b.len() {
        let (key, noff) = match read_varint(b, off) {
            Ok(v) => v,
            Err(_) => break,
        };
        off = noff;
        let num = key >> 3;
        let wire = key & 7;
        if num == 0 {
            break;
        }
        match wire {
            0 => match read_varint(b, off) {
                Ok((v, nxt)) => {
                    fields.push(PField {
                        num,
                        wire,
                        bytes: None,
                        value: Some(v.to_string()),
                    });
                    off = nxt;
                }
                Err(_) => break,
            },
            1 => {
                fields.push(PField { num, wire, bytes: None, value: None });
                off += 8;
            }
            2 => match read_varint(b, off) {
                Ok((len, nxt)) => {
                    off = nxt;
                    let end = off + len as usize;
                    if end > b.len() {
                        break;
                    }
                    let raw = &b[off..end];
                    fields.push(PField {
                        num,
                        wire,
                        value: Some(String::from_utf8_lossy(raw).to_string()),
                        bytes: Some(raw.to_vec()),
                    });
                    off = end;
                }
                Err(_) => break,
            },
            5 => {
                fields.push(PField { num, wire, bytes: None, value: None });
                off += 4;
            }
            _ => break,
        }
    }
    fields
}

fn pstr(fields: &[PField], num: u64) -> Option<&str> {
    fields
        .iter()
        .find(|f| f.num == num)
        .and_then(|f| f.value.as_deref())
}

fn parse_proto_danmu(bytes: &[u8]) -> Vec<Comment> {
    let mut out = Vec::new();
    for f in parse_fields(bytes) {
        if f.num != 6 {
            continue;
        }
        let Some(block_bytes) = f.bytes else { continue };
        let block = parse_fields(&block_bytes);
        let block_time = pstr(&block, 1).unwrap_or("");
        for it in &block {
            if it.num != 2 {
                continue;
            }
            let Some(item_bytes) = &it.bytes else { continue };
            let item = parse_fields(item_bytes);
            let Some(content) = pstr(&item, 2) else { continue };
            if content.is_empty() {
                continue;
            }
            let show = pstr(&item, 6).filter(|s| !s.is_empty()).unwrap_or(block_time);
            let color = pstr(&item, 8).filter(|s| !s.is_empty()).unwrap_or("ffffff");
            let like = pstr(&item, 14).and_then(|s| s.parse().ok()).unwrap_or(0);
            let time = show.parse::<f64>().unwrap_or(0.0);
            let color_i = parse_color(color).unwrap_or(0xffffff);
            out.push(make_comment(content, time, color_i, like));
        }
    }
    out
}

fn parse_color(s: &str) -> Option<i32> {
    let t = s.trim().trim_start_matches('#');
    if let Ok(v) = i64::from_str_radix(t, 16) {
        return Some(v as i32);
    }
    s.parse::<i64>().ok().map(|v| v as i32)
}

fn decode_html(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
}

fn make_comment(content: &str, time: f64, color: i32, like: i64) -> Comment {
    Comment {
        cid: None,
        text: decode_html(content),
        time,
        mode: 1,
        color,
        user_id: None,
        like: Some(like),
        source: None,
        p: None,
        m: None,
    }
}
