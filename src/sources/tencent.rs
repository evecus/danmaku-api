//! 腾讯视频源（Rust 原生移植）。
//! 对齐 danmu_api/sources/tencent.js 的核心链路：
//!   search      -> POST MbSearch
//!   episodes    -> POST GetPageData
//!   comments    -> dm.video.qq.com/barrage/base + segment

use crate::http_client::{HttpClient, UA_PC};
use crate::models::{Anime, Comment, Episode};
use anyhow::Result;
use serde::{Deserialize, Deserializer};
use serde::de::Error as DeError;

const SEARCH_URL: &str = "https://pbaccess.video.qq.com/trpc.videosearch.mobile_search.MultiTerminalSearch/MbSearch?vplatform=2";
const EPISODES_URL: &str = "https://pbaccess.video.qq.com/trpc.universal_backend_service.page_server_rpc.PageServer/GetPageData?video_appid=3000010&vversion_name=8.2.96&vversion_platform=2";
const DM_BASE: &str = "https://dm.video.qq.com/barrage/base/";
const DM_SEGMENT: &str = "https://dm.video.qq.com/barrage/segment/";

pub struct TencentSource {
    http: HttpClient,
}

impl TencentSource {
    pub fn new(http: HttpClient) -> Self {
        Self { http }
    }

    /// 搜索：POST MbSearch，遍历所有 areaBoxList 的 itemList（比原版 MainNeed 判断更稳健）
    pub async fn search(&self, keyword: &str) -> Result<Vec<Anime>> {
        let payload = serde_json::json!({
            "version": "25071701",
            "clientType": 1,
            "filterValue": "",
            "uuid": "0379274D-05A0-4EB6-A89C-878C9A460426",
            "query": keyword,
            "retry": 0,
            "pagenum": 0,
            "isPrefetch": true,
            "pagesize": 30,
            "queryFrom": 0,
            "searchDatakey": "",
            "transInfo": "",
            "isneedQc": true,
            "preQid": "",
            "adClientInfo": "",
            "extraInfo": {
                "multi_terminal_pc": "1",
                "themeType": "1",
                "sugRelatedIds": "{}",
                "appVersion": ""
            }
        });
        let referer = format!("https://v.qq.com/x/search/?q={}", urlencoding(keyword));
        let headers = [
            ("Origin", "https://v.qq.com"),
            ("Referer", referer.as_str()),
            ("H38", "220496a1fb1498325e9be6d938"),
            ("H42", "335a00a80ab9bbbef56793d8e7a97e87b9341dee34ebd83d61afc0cdb303214caaece3"),
            ("Uk", "8e91af25d3af99d0f0640327e7307666"),
        ];
        let text = self.http.post_json(SEARCH_URL, &payload.to_string(), &headers).await?;
        let resp: SearchResp = serde_json::from_str(&text)?;
        if resp.ret != 0 {
            tracing::warn!("[tencent] search ret={}", resp.ret);
            return Ok(vec![]);
        }

        let mut items: Vec<SearchItem> = Vec::new();
        let data = resp.data.unwrap_or_default();
        if let Some(normal) = data.normal_list {
            items.extend(normal.item_list.unwrap_or_default());
        }
        for boxx in data.area_box_list.unwrap_or_default() {
            if let Some(list) = boxx.item_list {
                items.extend(list);
            }
        }

        let allowed = ["电视剧", "动漫", "电影", "纪录片", "综艺", "综艺节目"];
        let mut seen = std::collections::HashSet::new();
        let mut results = Vec::new();
        for item in items {
            let vi = match &item.video_info { Some(v) => v, None => continue };
            let doc = match &item.doc { Some(d) => d, None => continue };
            let media_id = match &doc.id { Some(id) => id.clone(), None => continue };
            if seen.contains(&media_id) { continue; }
            let year = vi.year.unwrap_or(0);
            if year == 0 { continue; }
            let type_name = vi.type_name.clone().unwrap_or_default();
            if !allowed.contains(&type_name.as_str()) { continue; }
            let raw_title = vi.title.clone().unwrap_or_default();
            let title = strip_em(&raw_title);
            if title.is_empty() { continue; }
            // 过滤非腾讯内容
            let sites: Vec<_> = vi.play_sites.iter().chain(vi.episode_sites.iter()).collect();
            if !sites.is_empty() && !sites.iter().any(|s| s.en_name.as_deref() == Some("qq")) {
                continue;
            }
            seen.insert(media_id.clone());
            let episode_count = if type_name == "电影" { 1 } else {
                vi.subject_doc.as_ref().and_then(|s| s.video_num).unwrap_or(0)
            };
            results.push(Anime {
                anime_id: media_id,
                anime_title: title,
                img_url: vi.img_url.clone(),
                type_description: Some(type_name),
                source: Some("tencent".into()),
                year: Some(year),
                episode_count: Some(episode_count),
            });
        }
        Ok(results)
    }

    /// 分集：POST GetPageData
    pub async fn episodes(&self, cid: &str) -> Result<Vec<Episode>> {
        let payload = serde_json::json!({
            "has_cache": 1,
            "page_params": {
                "req_from": "web_vsite",
                "page_id": "vsite_episode_list",
                "page_type": "detail_operation",
                "id_type": "1",
                "page_size": "",
                "cid": cid,
                "vid": "",
                "lid": "",
                "page_num": "",
                "page_context": format!("cid={}&detail_page_type=1&req_from=web_vsite&req_from_second_type=&req_type=0", cid),
                "detail_page_type": "1"
            }
        });
        let referer = format!("https://v.qq.com/x/cover/{}.html", cid);
        let headers = [
            ("Origin", "https://v.qq.com"),
            ("Referer", referer.as_str()),
        ];
        let text = self.http.post_json(EPISODES_URL, &payload.to_string(), &headers).await?;
        let resp: EpisodesResp = serde_json::from_str(&text)?;
        if resp.ret != 0 { return Ok(vec![]); }

        let mut episodes = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let data = match resp.data { Some(d) => d, None => return Ok(episodes) };
        for mld in data.module_list_datas.unwrap_or_default() {
            for md in mld.module_datas.unwrap_or_default() {
                if let Some(items) = md.item_data_lists.and_then(|l| l.item_datas) {
                    for item in items {
                        if let Some(p) = item.item_params {
                            let vid = match p.vid.clone() { Some(v) => v, None => continue };
                            if p.is_trailer.as_deref() == Some("1") { continue; }
                            if seen.contains(&vid) { continue; }
                            seen.insert(vid.clone());
                            let title = build_episode_title(&p);
                            episodes.push(Episode {
                                episode_id: vid.clone(),
                                episode_id_camel: None,
                                episode_title: title,
                                source: Some("tencent".into()),
                                url: Some(format!("https://v.qq.com/x/cover/{}/{}.html", cid, vid)),
                                id: Some(vid),
                            });
                        }
                    }
                }
            }
        }
        Ok(episodes)
    }

    /// 弹幕：base 拿分段，逐段取 barrage_list，转成弹弹play 风格
    pub async fn comments(&self, id: &str) -> Result<Vec<Comment>> {
        let vid = extract_vid(id);
        let base_url = format!("{}{}", DM_BASE, vid);
        let base_text = self.http.get_text(&base_url, None, Some(UA_PC)).await?;
        let base: BaseResp = serde_json::from_str(&base_text)?;

        let mut segments: Vec<String> = Vec::new();
        if let Some(idx) = base.segment_index {
            let mut entries: Vec<_> = idx.into_iter().collect();
            // segment_index 是 map，value 里有 segment_name
            entries.sort_by(|a, b| {
                let sa = a.1.segment_start.parse::<u64>().unwrap_or(0);
                let sb = b.1.segment_start.parse::<u64>().unwrap_or(0);
                sa.cmp(&sb)
            });
            for (_, v) in entries {
                segments.push(v.segment_name);
            }
        }

        // 并发拉取各段（限制并发数）
        let mut result = Vec::new();
        let batch_size = 20;
        for chunk in segments.chunks(batch_size) {
            let mut tasks = Vec::new();
            for seg_name in chunk {
                let url = format!("{}{}/{}", DM_SEGMENT, vid, seg_name);
                let http = self.http.clone();
                tasks.push(async move { http.get_text(&url, None, Some(UA_PC)).await });
            }
            let results = futures::future::join_all(tasks).await;
            for r in results {
                if let Ok(text) = r {
                    if let Ok(seg) = serde_json::from_str::<SegmentResp>(&text) {
                        for b in seg.barrage_list.unwrap_or_default() {
                            result.push(format_comment(b));
                        }
                    }
                }
            }
        }
        Ok(result)
    }
}

fn strip_em(s: &str) -> String {
    s.replace("<em>", "").replace("</em>", "").trim().to_string()
}

fn urlencoding(s: &str) -> String {
    percent_encode(s)
}

/// 简单百分号编码（UTF-8 字节）
pub fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(*b as char),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn extract_vid(id: &str) -> String {
    if let Some(pos) = id.find("vid=") {
        let rest = &id[pos + 4..];
        return rest.split('&').next().unwrap_or(rest).to_string();
    }
    id.trim_end_matches('/').rsplit('/').next().unwrap_or(id).to_string()
}

fn build_episode_title(p: &ItemParams) -> String {
    for candidate in [&p.play_title, &p.union_title, &p.title] {
        if let Some(t) = candidate {
            let t = t.trim();
            if !t.is_empty() {
                // "剧名_01" -> "剧名 第1集"
                if let Some(idx) = t.rfind('_') {
                    let (name, num) = t.split_at(idx);
                    let num = num.trim_start_matches('_');
                    if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) {
                        let n: u32 = num.parse().unwrap_or(0);
                        return format!("{} 第{}集", name, n);
                    }
                }
                return t.to_string();
            }
        }
    }
    String::new()
}

fn format_comment(b: Barrage) -> Comment {
    let mut color = 0xffffffi32;
    let mut mode = 1;
    if let Some(style) = b.content_style.as_deref() {
        if !style.is_empty() {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(style) {
                if let Some(g) = v.get("gradient_colors").and_then(|x| x.as_array()).and_then(|a| a.first()).and_then(|x| x.as_str()) {
                    color = i32::from_str_radix(g.trim_start_matches('#'), 16).unwrap_or(0xffffff);
                } else if let Some(c) = v.get("color").and_then(|x| x.as_str()) {
                    if c != "ffffff" {
                        color = i32::from_str_radix(c.trim_start_matches('#'), 16).unwrap_or(0xffffff);
                    }
                }
                if v.get("position").and_then(|x| x.as_i64()) == Some(2) { mode = 5; }
                if v.get("position").and_then(|x| x.as_i64()) == Some(3) { mode = 4; }
            }
        }
    }
    Comment {
        cid: None,
        text: b.content.unwrap_or_default(),
        time: b.time_offset.unwrap_or(0) as f64 / 1000.0,
        mode,
        color,
        user_id: None,
        like: b.up_count.and_then(|x| x.parse().ok()),
        source: None,
        p: None,
        m: None,
    }
}

// ============ 响应数据模型 ============

#[derive(Debug, Deserialize, Default)]
struct SearchResp {
    ret: i32,
    data: Option<SearchData>,
}

#[derive(Debug, Deserialize, Default)]
struct SearchData {
    #[serde(rename = "normalList", default)]
    normal_list: Option<ItemBox>,
    #[serde(rename = "areaBoxList", default)]
    area_box_list: Option<Vec<ItemBox>>,
}

#[derive(Debug, Deserialize, Default)]
struct ItemBox {
    #[serde(rename = "itemList", default)]
    item_list: Option<Vec<SearchItem>>,
}

#[derive(Debug, Deserialize, Default)]
struct SearchItem {
    doc: Option<Doc>,
    #[serde(rename = "videoInfo", default)]
    video_info: Option<VideoInfo>,
}

#[derive(Debug, Deserialize, Default)]
struct Doc { id: Option<String> }

#[derive(Debug, Deserialize, Default)]
struct VideoInfo {
    year: Option<i32>,
    title: Option<String>,
    #[serde(rename = "typeName", default)]
    type_name: Option<String>,
    #[serde(rename = "imgUrl", default)]
    img_url: Option<String>,
    #[serde(rename = "playSites", default)]
    play_sites: Vec<Site>,
    #[serde(rename = "episodeSites", default)]
    episode_sites: Vec<Site>,
    #[serde(rename = "subjectDoc", default)]
    subject_doc: Option<SubjectDoc>,
}

#[derive(Debug, Deserialize, Default)]
struct Site { #[serde(rename = "enName", default)] en_name: Option<String> }

#[derive(Debug, Deserialize, Default)]
struct SubjectDoc { #[serde(rename = "videoNum", default)] video_num: Option<i32> }

#[derive(Debug, Deserialize, Default)]
struct EpisodesResp {
    ret: i32,
    data: Option<EpisodesData>,
}

#[derive(Debug, Deserialize, Default)]
struct EpisodesData {
    #[serde(rename = "module_list_datas", default)]
    module_list_datas: Option<Vec<ModuleListData>>,
}

#[derive(Debug, Deserialize, Default)]
struct ModuleListData {
    #[serde(rename = "module_datas", default)]
    module_datas: Option<Vec<ModuleData>>,
}

#[derive(Debug, Deserialize, Default)]
struct ModuleData {
    #[serde(rename = "item_data_lists", default)]
    item_data_lists: Option<ItemDataLists>,
}

#[derive(Debug, Deserialize, Default)]
struct ItemDataLists {
    #[serde(rename = "item_datas", default)]
    item_datas: Option<Vec<ItemData>>,
}

#[derive(Debug, Deserialize, Default)]
struct ItemData {
    #[serde(rename = "item_params", default)]
    item_params: Option<ItemParams>,
}

#[derive(Debug, Deserialize, Default)]
struct ItemParams {
    vid: Option<String>,
    title: Option<String>,
    #[serde(rename = "union_title", default)]
    union_title: Option<String>,
    #[serde(rename = "play_title", default)]
    play_title: Option<String>,
    #[serde(rename = "is_trailer", default)]
    is_trailer: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct BaseResp {
    #[serde(rename = "segment_index", default)]
    segment_index: Option<std::collections::HashMap<String, SegmentInfo>>,
}

#[derive(Debug, Deserialize, Default)]
struct SegmentInfo {
    #[serde(rename = "segment_start", default)]
    segment_start: String,
    #[serde(rename = "segment_name", default)]
    segment_name: String,
}

#[derive(Debug, Deserialize, Default)]
struct SegmentResp {
    #[serde(rename = "barrage_list", default)]
    barrage_list: Option<Vec<Barrage>>,
}

#[derive(Debug, Deserialize, Default)]
struct Barrage {
    content: Option<String>,
    #[serde(rename = "time_offset", default, deserialize_with = "opt_i64_flex")]
    time_offset: Option<i64>,
    #[serde(rename = "content_style", default)]
    content_style: Option<String>,
    #[serde(rename = "up_count", default, deserialize_with = "opt_string_flex")]
    up_count: Option<String>,
}

/// time_offset 可能是数字或字符串
fn opt_i64_flex<'de, D>(d: D) -> Result<Option<i64>, D::Error>
where D: Deserializer<'de> {
    let v = serde_json::Value::deserialize(d)?;
    match v {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::Number(n) => Ok(Some(n.as_i64().unwrap_or(0))),
        serde_json::Value::String(s) => Ok(Some(s.parse().map_err(DeError::custom)?)),
        _ => Ok(None),
    }
}

/// up_count 可能是数字或字符串
fn opt_string_flex<'de, D>(d: D) -> Result<Option<String>, D::Error>
where D: Deserializer<'de> {
    let v = serde_json::Value::deserialize(d)?;
    match v {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::String(s) => Ok(Some(s)),
        serde_json::Value::Number(n) => Ok(Some(n.to_string())),
        _ => Ok(None),
    }
}
