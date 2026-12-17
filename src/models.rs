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
    /// 与 episode_id 同值（带 {source}: 前缀），供按弹弹play 驼峰字段取 id 的客户端使用。
    /// 由 with_episode_id_fields 在输出前填充，缺省不输出。
    #[serde(rename = "episodeId", skip_serializing_if = "Option::is_none")]
    pub episode_id_camel: Option<String>,
    #[serde(rename = "episodeTitle")]
    pub episode_title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

/// 在分集输出前统一补 `episodeId`（驼峰）字段，值取带 `{source}:` 前缀的 episode_id。
/// 弹弹play / UBox 等客户端只读 `episodeId`（其次 `id`），不认识下划线 `episode_id`；
/// 缺该字段时它们会退回 `id`（裸 vid），导致 comment 路由到默认腾讯源而取不到其它平台弹幕。
pub fn with_episode_id_fields(mut episodes: Vec<Episode>) -> Vec<Episode> {
    for e in episodes.iter_mut() {
        if e.episode_id_camel.is_none() {
            e.episode_id_camel = Some(e.episode_id.clone());
        }
    }
    episodes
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
    /// 生成弹弹play 兼容的 p 字段。
    ///
    /// 关键：颜色必须在第 3 段。原版 danmu_api 内部统一用 `time,mode,color,[平台]`，
    /// 弹弹play 系客户端（ubox / quarktv 等）的 `normalizeDanmakuParam` 会把第 3 段
    /// 当作颜色（`isColorValue(values[2])`），第 3 段若为字号 25 会被误判成颜色 25（近黑）。
    /// 因此这里把颜色放在第 3 段（对齐原版），其余补 0 保持 8 段结构兼容其它解析。
    /// 格式：time,mode,color,0,0,0,0,id
    pub fn danmaku_p(&self) -> String {
        let time = format!("{:.1}", self.time);
        // ID 用 cid 的数字部分或 0
        let id = self
            .cid
            .as_deref()
            .and_then(|s| s.chars().filter(|c| c.is_ascii_digit()).collect::<String>().parse::<u64>().ok())
            .unwrap_or(0);
        format!("{},{},{},0,0,0,0,{}", time, self.mode, self.color, id)
    }
}

/// 弹幕颜色转换模式（对齐原版 CONVERT_COLOR）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConvertColor {
    /// 保留各源原始颜色（原版 default）
    Default,
    /// 全部强制为白色 0xFFFFFF（原版 white，本项目默认值）
    #[default]
    White,
}

impl ConvertColor {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "default" => ConvertColor::Default,
            _ => ConvertColor::White, // white 及其它未知值统一当 white
        }
    }
}

/// 在 comment 输出前统一给每条弹幕填充弹弹play 的 p/m 字段，并按 convert_color 转换颜色。
/// 默认把所有弹幕强制为白色（对齐用户原版 CONVERT_COLOR=white 的行为），
/// 因为各源原始颜色里存在深色弹幕，在部分客户端/主题下看起来像黑字。
pub fn with_danmaku_fields(mut comments: Vec<Comment>, convert_color: ConvertColor) -> Vec<Comment> {
    for c in comments.iter_mut() {
        if convert_color == ConvertColor::White {
            c.color = 0xFFFFFF;
        }
        // 颜色可能在上面被改写，始终重新生成 p，确保 p[3] 与 color 一致
        c.p = Some(c.danmaku_p());
        if c.m.is_none() {
            c.m = Some(c.text.clone());
        }
    }
    comments
}
