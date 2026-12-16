//! 与 danmu_api / 弹弹play 接口兼容的数据结构。

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ApiResponse<T> {
    pub error_code: i32,
    pub success: bool,
    #[serde(rename = "errorMessage")]
    pub error_message: String,
    #[serde(flatten)]
    pub data: T,
}

impl<T> ApiResponse<T> {
    pub fn ok(data: T) -> Self {
        Self { error_code: 0, success: true, error_message: String::new(), data }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AnimeList {
    pub animes: Vec<Anime>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Anime {
    pub anime_id: String,
    #[serde(rename = "animeTitle")]
    pub anime_title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub img_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub type_description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub year: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode_count: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EpisodeList {
    pub episodes: Vec<Episode>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Episode {
    pub episode_id: String,
    #[serde(rename = "episodeTitle")]
    pub episode_title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Bangumi {
    pub anime_id: String,
    pub anime_title: String,
    pub episodes: Vec<Episode>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BangumiList {
    pub bangumi: Vec<Bangumi>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CommentList {
    pub comments: Vec<Comment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Comment {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cid: Option<String>,
    pub text: String,
    pub time: f64,
    pub mode: i32,
    pub color: i32,
    #[serde(rename = "user_id", skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub like: Option<i64>,
    /// 多源合并时标注来源（如「腾讯＆优酷」）；单源时为 None 不输出
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// 弹弹play 标准字段：p=「时间,模式,字号,颜色,时间戳,弹幕池,用户哈希,弹幕ID」
    /// 由 with_danmaku_fields 在输出前填充，供 quarktv 等按 p/m 解析的客户端使用
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p: Option<String>,
    /// 弹弹play 标准字段：m=弹幕文本（与 text 同值）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub m: Option<String>,
}

impl Comment {
    /// 生成弹弹play 标准的 p 字段：time,mode,fontsize,color,timestamp,pool,userhash,danmuId
    pub fn danmaku_p(&self) -> String {
        let time = format!("{:.1}", self.time);
        // 时间戳/池/哈希固定值，符合弹弹play 标准格式；ID 用 cid 的数字部分或 0
        let id = self
            .cid
            .as_deref()
            .and_then(|s| s.chars().filter(|c| c.is_ascii_digit()).collect::<String>().parse::<u64>().ok())
            .unwrap_or(0);
        format!("{},{},25,{},0,0,0,{}", time, self.mode, self.color, id)
    }
}

/// 在 comment 输出前统一给每条弹幕填充弹弹play 的 p/m 字段（不改动各源构造逻辑）。
pub fn with_danmaku_fields(mut comments: Vec<Comment>) -> Vec<Comment> {
    for c in comments.iter_mut() {
        if c.p.is_none() {
            c.p = Some(c.danmaku_p());
        }
        if c.m.is_none() {
            c.m = Some(c.text.clone());
        }
    }
    comments
}
