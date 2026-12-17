//! 兼容 danmu_api 的 HTTP 路由层（axum）。
//! 已接入真实源：tencent / youku / iqiyi(search)。

use crate::config::Config;
use crate::http_client::{HttpClient, SharedCookie, UA_PC};
use crate::matcher::{get_explicit_season_number, normalize_title_for_match, should_filter_episode, Matcher};
use crate::merger::{
    align_timelines, extract_episode_no, is_merge_id, merge_comment_lists, merge_episode_lists_remapped,
    merge_search_animes, source_label, split_merge_id,
};
use crate::models::*;
use crate::rules::{
    apply_offset, find_custom_rule, is_blocked, parse_auto_match_rules, parse_custom_merge_rules,
    parse_offset_rules, resolve_auto_match, resolve_offset_rule, AutoMatchRule, CustomMergeRule,
    OffsetCtx, OffsetRule,
};
use std::collections::HashMap;
use crate::sources::{
    bilibili::BilibiliSource, iqiyi::IqiyiSource, leshi::LeshiSource, mango::MangoSource,
    migu::MiguSource, sohu::SohuSource, tencent::TencentSource, xigua::XiguaSource,
    youku::YoukuSource,
};
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use moka::future::Cache;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

/// 弹幕 vid → (剧名, 季, 集) 元数据，供 DANMU_OFFSET 反查剧名上下文。
/// 播放器流程通常是 search → episodes → comment，episodes 阶段会填充此索引。
pub type VidMetaIndex = Arc<dashmap::DashMap<String, (String, Option<i32>, Option<i32>)>>;
pub type TitleIndex = Arc<dashmap::DashMap<String, String>>;

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Config>,
    pub tencent: Arc<TencentSource>,
    pub youku: Arc<YoukuSource>,
    pub iqiyi: Arc<IqiyiSource>,
    pub mango: Arc<MangoSource>,
    pub bilibili: Arc<BilibiliSource>,
    pub migu: Arc<MiguSource>,
    pub sohu: Arc<SohuSource>,
    pub leshi: Arc<LeshiSource>,
    pub xigua: Arc<XiguaSource>,
    pub search_cache: Cache<String, ApiResponse<AnimeList>>,
    /// 弹幕结果缓存（key = comment 路由里的 id）。
    /// 同时承担「同 id 并发请求合并」：客户端读超时后重试时，会直接等待上一次仍在进行的抓取，
    /// 而不是从头再抓一遍。
    pub comment_cache: Cache<String, ApiResponse<CommentList>>,
    /// search/episodes 结果缓存（弹窗每次打开都会重搜）
    pub episodes_cache: Cache<String, ApiResponse<SearchEpisodesResult>>,
    pub matcher: Arc<Matcher>,
    // ==== 匹配/合并进阶规则（启动时解析一次）====
    pub offset_rules: Arc<Vec<OffsetRule>>,
    pub auto_match_rules: Arc<Vec<AutoMatchRule>>,
    pub custom_merge_rules: Arc<Vec<CustomMergeRule>>,
    /// anime_id → anime_title，供分集阶段补全剧名
    pub anime_title_index: TitleIndex,
    /// vid → (剧名, 季, 集)
    pub vid_meta: VidMetaIndex,
    /// 共享 B 站 Cookie（管理接口保存后即时生效）
    pub bilibili_cookie: SharedCookie,
    /// HTTP 客户端句柄（管理接口复用同一 client）
    pub http_client: HttpClient,
    /// 配置文件路径（Cookie 保存时回写 TOML）；为空表示默认运行，仅内存生效不落盘。
    pub config_path: std::path::PathBuf,
}

impl AppState {
    fn http_handle(&self) -> &HttpClient {
        &self.http_client
    }
}

pub fn build_router(state: AppState) -> Router {
    // ==== 受 TOKEN 保护的接口：全部经过统一鉴权中间件 ====
    // 修复：此前这些 handler 未校验 token，导致自定义 token 时仍可匿名调用。
    let guarded = Router::new()
        .route("/api/v2/search/anime", get(search_anime))
        .route("/:token/api/v2/search/anime", get(search_anime))
        .route("/api/v2/search/episodes", get(search_episodes))
        .route("/:token/api/v2/search/episodes", get(search_episodes))
        .route("/api/v2/match", get(match_anime).post(match_anime_post))
        .route("/:token/api/v2/match", get(match_anime).post(match_anime_post))
        .route("/api/v2/comment/:id", get(comment))
        .route("/:token/api/v2/comment/:id", get(comment))
        .route("/api/v2/bangumi/:id", get(bangumi))
        .route("/:token/api/v2/bangumi/:id", get(bangumi))
        .route("/api/logs", get(logs))
        .route("/api/config", get(config_info))
        // 根路径同样纳入强制鉴权：不带 token 浏览器访问也返回 401。
        .route("/", get(root))
        .layer(middleware::from_fn_with_state(state.clone(), require_token));

    Router::new()
        .route("/:token", get(root_with_token))
        // ==== Cookie 管理接口（独立 ADMIN_TOKEN 鉴权，见 admin_ok / 各 handler）====
        .route("/api/cookie/status", get(cookie_status))
        .route("/:token/api/cookie/status", get(cookie_status))
        .route("/api/cookie/verify", post(cookie_verify))
        .route("/:token/api/cookie/verify", post(cookie_verify))
        .route("/api/cookie/save", post(cookie_save))
        .route("/:token/api/cookie/save", post(cookie_save))
        .route("/api/cookie/qr/generate", post(cookie_qr_generate))
        .route("/:token/api/cookie/qr/generate", post(cookie_qr_generate))
        .route("/api/cookie/qr/check", post(cookie_qr_check))
        .route("/:token/api/cookie/qr/check", post(cookie_qr_check))
        .merge(guarded)
        .with_state(state)
        // 响应 gzip 压缩 (客户端带 Accept-Encoding: gzip 时生效):
        // 一集弹幕 JSON 动辄几 MB, 压缩后通常只剩 1/10, 跨境 / 晚高峰差线路下载成功率显著提高.
        .layer(tower_http::compression::CompressionLayer::new())
}

fn auth_ok(state: &AppState, token: Option<&str>) -> bool {
    state.cfg.token_ok(token)
}

/// 从请求中提取 token，兼容三种传递方式（按优先级）：
///   1. query 参数 `?token=xxx`
///   2. Header `X-Token: xxx` 或 `Authorization: Bearer xxx`
///   3. 路径首段 `/:token/api/v2/...`（排除 `/api/...` 与根路径）
fn extract_token(req: &Request) -> Option<String> {
    if let Some(q) = req.uri().query() {
        for pair in q.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k == "token" && !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }
    if let Some(v) = req.headers().get("x-token").and_then(|h| h.to_str().ok()) {
        if !v.is_empty() {
            return Some(v.to_string());
        }
    }
    if let Some(v) = req.headers().get(header::AUTHORIZATION).and_then(|h| h.to_str().ok()) {
        if let Some(t) = v.strip_prefix("Bearer ").map(str::trim) {
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    let p = req.uri().path();
    if p != "/" && p.starts_with('/') && !p.starts_with("/api/") {
        let first = p[1..].split('/').next().unwrap_or("");
        if !first.is_empty() {
            return Some(first.to_string());
        }
    }
    None
}

/// 业务接口统一鉴权中间件：token 缺失或错误时返回 401。
async fn require_token(State(s): State<AppState>, req: Request, next: Next) -> Response {
    let token = extract_token(&req);
    if auth_ok(&s, token.as_deref()) {
        next.run(req).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "errorCode": 401, "success": false, "errorMessage": "Unauthorized"
            })),
        )
            .into_response()
    }
}

/// 管理接口鉴权：必须显式配置 ADMIN_TOKEN，且请求必须携带与之匹配的值。
/// 修复：不再回退到普通 TOKEN——否则一旦 TOKEN 从 /api/config 泄露或为默认值
/// dm1234，任何人都能接管 Cookie 管理接口（查看登录态/扫码/替换 Cookie）。
/// 未配置 ADMIN_TOKEN 时一律拒绝，管理接口默认关闭。
fn admin_ok(state: &AppState, token: Option<&str>) -> bool {
    if state.cfg.admin_token.is_empty() {
        return false;
    }
    let Some(t) = token else { return false; };
    t == state.cfg.admin_token
}

async fn root(State(_s): State<AppState>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "name": "danmaku-api",
        "version": env!("CARGO_PKG_VERSION"),
        "engine": "rust",
        "sources": ["tencent", "youku", "iqiyi", "mango", "bilibili", "migu", "sohu", "leshi", "xigua"],
        "token_required": true,
    }))
}

async fn root_with_token(
    State(s): State<AppState>,
    Path(token): Path<String>,
) -> Json<serde_json::Value> {
    if !auth_ok(&s, Some(&token)) {
        return Json(serde_json::json!({
            "errorCode": 401, "success": false, "errorMessage": "Unauthorized"
        }));
    }
    root(State(s)).await
}

#[derive(Debug, Deserialize)]
pub struct SearchQuery {
    pub keyword: String,
    #[serde(default)]
    pub source: Option<String>,
}

/// 并发搜索多个源并合并结果
async fn search_anime(
    State(s): State<AppState>,
    Query(q): Query<SearchQuery>,
) -> Json<ApiResponse<AnimeList>> {
    let cache_key = format!("{}|{}", q.source.as_deref().unwrap_or("all"), q.keyword);
    if let Some(v) = s.search_cache.get(&cache_key).await {
        return Json(v);
    }

    let src = q.source.as_deref().unwrap_or("all");
    let mut animes = Vec::new();
    let t = crate::sources::timed_search("tencent", s.tencent.search(&q.keyword));
    let y = crate::sources::timed_search("youku", s.youku.search(&q.keyword));
    let i = crate::sources::timed_search("iqiyi", s.iqiyi.search(&q.keyword));
    let m = crate::sources::timed_search("mango", s.mango.search(&q.keyword));
    let b = crate::sources::timed_search("bilibili", s.bilibili.search(&q.keyword));
    let g = crate::sources::timed_search("migu", s.migu.search(&q.keyword));
    let so = crate::sources::timed_search("sohu", s.sohu.search(&q.keyword));
    let le = crate::sources::timed_search("leshi", s.leshi.search(&q.keyword));
    let xi = crate::sources::timed_search("xigua", s.xigua.search(&q.keyword));
    let (tr, yr, ir, mr, br, gr, sr, lr, xr) = tokio::join!(t, y, i, m, b, g, so, le, xi);
    if let Err(ref e) = tr { tracing::warn!("[tencent] search error: {}", e); }
    if let Err(ref e) = yr { tracing::warn!("[youku] search error: {}", e); }
    if let Err(ref e) = ir { tracing::warn!("[iqiyi] search error: {}", e); }
    if let Err(ref e) = mr { tracing::warn!("[mango] search error: {}", e); }
    if let Err(ref e) = br { tracing::warn!("[bilibili] search error: {}", e); }
    if let Err(ref e) = gr { tracing::warn!("[migu] search error: {}", e); }
    if let Err(ref e) = sr { tracing::warn!("[sohu] search error: {}", e); }
    if let Err(ref e) = lr { tracing::warn!("[leshi] search error: {}", e); }
    if let Err(ref e) = xr { tracing::warn!("[xigua] search error: {}", e); }
    if src == "all" || src == "tencent" {
        animes.extend(tr.unwrap_or_default());
    }
    if src == "all" || src == "youku" {
        animes.extend(yr.unwrap_or_default());
    }
    if src == "all" || src == "iqiyi" {
        animes.extend(ir.unwrap_or_default());
    }
    if src == "all" || src == "mango" {
        animes.extend(mr.unwrap_or_default());
    }
    if src == "all" || src == "bilibili" {
        animes.extend(br.unwrap_or_default());
    }
    if src == "all" || src == "migu" {
        animes.extend(gr.unwrap_or_default());
    }
    if src == "all" || src == "sohu" {
        animes.extend(sr.unwrap_or_default());
    }
    if src == "all" || src == "leshi" {
        animes.extend(lr.unwrap_or_default());
    }
    if src == "all" || src == "xigua" {
        animes.extend(xr.unwrap_or_default());
    }

    // ==== 标题/剧集匹配过滤 ====
    // 用 keyword 作为 query，对每个候选标题做匹配判定（原版在各源内部做，这里统一到聚合层）。
    let parsed_season = get_explicit_season_number(&q.keyword);
    let keyword = q.keyword.clone();
    let query_norm = normalize_title_for_match(&keyword);
    let before = animes.len();

    // 先做标题映射（TOML 静态别名），得到完整候选列表（兼作兜底）
    let mut mapped_all: Vec<Anime> = Vec::with_capacity(animes.len());
    for mut a in animes {
        a.anime_title = s.matcher.map_title(&a.anime_title);
        mapped_all.push(a);
    }

    // 匹配打分
    let mut scored: Vec<(Anime, u8)> = Vec::new();
    for a in &mapped_all {
        if !s.matcher.matches(&a.anime_title, &keyword, parsed_season) {
            continue;
        }
        let t = normalize_title_for_match(&a.anime_title);
        let rank = if t == query_norm {
            3u8
        } else if t.starts_with(&query_norm) {
            2
        } else if t.contains(&query_norm) {
            1
        } else {
            0
        };
        scored.push((a.clone(), rank));
    }

    // 稳定排序：rank 高的排前，同 rank 按标题长度（短标题更精确）
    scored.sort_by_key(|(a, rank)| (std::cmp::Reverse(*rank), a.anime_title.len()));
    let matched: Vec<Anime> = scored.into_iter().map(|(a, _)| a).collect();

    // 不设兜底：原版为严格过滤。若上游返回的都是关联推荐词（标题不含关键词），
    // 返回空比返回一堆噪声更符合"准确"目标。
    if matched.is_empty() && before > 0 {
        tracing::debug!("[matcher] {} 条候选全部未命中，返回空结果", before);
    }
    let mut animes = matched;

    // ==== AUTO_MATCH_MAPPING_TABLE：搜索层季集映射已在 /api/v2/match 处理；
    // 此处记录 anime_id → 标题，供分集/弹幕阶段反查剧名（DANMU_OFFSET / CUSTOM_MERGE 需要）====
    for a in &animes {
        s.anime_title_index.insert(a.anime_id.clone(), a.anime_title.clone());
    }

    // ==== CUSTOM_MERGE_RULES：block 规则阻断特定异源配对 ====
    if !s.custom_merge_rules.is_empty() {
        let before_merge = animes.len();
        // 先确定被 block 的 id（避免 retain 内重复借用 animes）
        let blocked_ids: std::collections::HashSet<String> = animes
            .iter()
            .filter_map(|a| {
                let src = a.source.clone()?;
                if src == "merge" { return None; }
                let blocked = animes.iter().any(|b| {
                    let bsrc = b.source.clone().unwrap_or_default();
                    if bsrc == "merge" || bsrc == src || b.anime_id == a.anime_id {
                        return false;
                    }
                    is_blocked(&s.custom_merge_rules, &a.anime_title, &src, &b.anime_title, &bsrc)
                });
                if blocked { Some(a.anime_id.clone()) } else { None }
            })
            .collect();
        animes.retain(|a| !blocked_ids.contains(&a.anime_id));
        if animes.len() != before_merge {
            tracing::debug!("[merge-rule] block 规则过滤掉 {} 条搜索结果", before_merge - animes.len());
        }
    }

    // ==== 多源合并：source=all 时把同名异源条目合并成一个聚合入口 ====
    if src == "all" && s.cfg.merge_enabled {
        let (merged_items, consumed) = merge_search_animes(&animes);
        if !merged_items.is_empty() {
            tracing::debug!("[merge] 搜索生成 {} 条多源合并条目", merged_items.len());
            // 过滤掉被合并消耗的原条目，合并条目放最前
            animes.retain(|a| !consumed.contains(&a.anime_id));
            let mut out = merged_items;
            out.extend(animes);
            animes = out;
        }
    }

    // ==== 展示层：对齐原版 animeTitle 的「(年)【类型】from 平台」后缀 ====
    // 放在匹配/索引写入之后，避免污染 matcher 与 anime_title_index（反查剧名用纯标题）
    decorate_anime_titles(&mut animes);

    let resp = ApiResponse::ok(AnimeList { animes });
    s.search_cache.insert(cache_key, resp.clone()).await;
    Json(resp)
}

/// 原版每个源在构造 animeTitle 时统一拼「(year)【type】from source」，
/// 例如「庆余年 第二季(2024)【国产剧】from tencent」。这里在聚合层补齐，
/// 使客户端（弹弹play/quarktv）能看到平台来源。
/// - 普通条目：from 用 source 代号（tencent/youku/iqiyi/imgo/bilibili）
/// - 合并条目：from 用各源代号以 & 连接（如 tencent&youku）
/// - 幂等：标题已含 " from " 时跳过，避免重复追加
fn decorate_anime_titles(animes: &mut [Anime]) {
    for a in animes.iter_mut() {
        a.anime_title = decorated_title(a);
    }
}

/// 计算单个 Anime 的对外展示标题（含平台后缀）。
fn decorated_title(a: &Anime) -> String {
    // 幂等：源标题本身不含 "from "（展示后缀是唯一来源），命中即说明已装饰过
    if a.anime_title.contains("from ") {
        return a.anime_title.clone();
    }
    let year = a.year.map(|y| y.to_string()).unwrap_or_default();
    let kind = a.type_description.clone().unwrap_or_default();
    let from = if is_merge_id(&a.anime_id) {
        let parts = split_merge_id(&a.anime_id);
        parts.iter().map(|(src, _)| source_code(src))
            .collect::<Vec<_>>().join("&")
    } else {
        source_code(a.source.as_deref().unwrap_or(""))
    };
    if from.is_empty() {
        return a.anime_title.clone();
    }
    let year_part = if year.is_empty() { String::new() } else { format!("({})", year) };
    let kind_part = if kind.is_empty() { String::new() } else { format!("【{}】", kind) };
    format!("{}{}{}from {}", a.anime_title, year_part, kind_part, from)
}

/// 内部 source key → 原版对外展示的 source 代号。
fn source_code(source: &str) -> String {
    match source {
        "mango" => "imgo".to_string(),
        "" => String::new(),
        other => other.to_string(),
    }
}

#[derive(Debug, Deserialize)]
pub struct MatchQuery {
    /// 播放器传来的完整文件名或剧名（如 "永生 S05E02" / "[INT] 永生 S05E02.mp4"）
    pub title: String,
    #[serde(default)]
    pub season: Option<i32>,
    #[serde(default)]
    pub episode: Option<i32>,
    #[serde(default)]
    pub source: Option<String>,
}

/// 核心匹配逻辑：应用 AUTO_MATCH_MAPPING_TABLE 季/集映射，
/// 用映射后的剧名搜索并返回匹配的 anime（取首个命中），附带映射后的季/集。
/// GET（query 参数）与 POST（JSON body，原版 {fileName}）共用此函数。
async fn match_core(s: &AppState, q: MatchQuery) -> Json<ApiResponse<serde_json::Value>> {
    // 从 title 中尝试解析 SxxExx（播放器常传整个文件名）
    static SE_RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = SE_RE.get_or_init(|| regex::Regex::new(r"(?i)S(\d{1,2})\s*E(\d{1,4})").unwrap());
    let (base_title, parsed_season, parsed_ep) = if let Some(c) = re.captures(&q.title) {
        let before = q.title[..c.get(0).unwrap().start()].trim();
        (
            before.to_string(),
            c.get(1).and_then(|m| m.as_str().parse().ok()),
            c.get(2).and_then(|m| m.as_str().parse().ok()),
        )
    } else {
        (q.title.clone(), None, None)
    };
    let season = q.season.or(parsed_season).unwrap_or(1);
    let episode = q.episode.or(parsed_ep).unwrap_or(1);

    // 查自动映射表
    let resolved = resolve_auto_match(&s.auto_match_rules, &base_title, season, episode);
    let (search_title, out_season, out_episode, platform) = if let Some(ref r) = resolved {
        tracing::debug!("[auto-match] {:?} 命中映射 → {} S{:02}E{:02}", q.title, r.target_title, r.target_season, r.target_episode);
        (r.target_title.clone(), r.target_season, r.target_episode, r.target_platform.clone())
    } else {
        (base_title.clone(), season, episode, None)
    };

    // 用映射后的剧名搜索（复用与 search_anime 相同的前端源并发）
    let src = q.source.as_deref().unwrap_or("all");
    let results = crate::sources::search_all(
        &s.tencent, &s.youku, &s.iqiyi, &s.mango, &s.bilibili, &s.migu, &s.sohu, &s.leshi, &s.xigua, &search_title, src,
    ).await;
    let best = results.first().cloned();

    let data = serde_json::json!({
        "animeId": best.as_ref().map(|a| a.anime_id.clone()).unwrap_or_default(),
        "animeTitle": best.as_ref().map(|a| a.anime_title.clone()).unwrap_or_else(|| search_title.clone()),
        "season": out_season,
        "episode": out_episode,
        "matchedByMapping": resolved.is_some(),
        "platform": platform,
        "candidates": results.iter().take(10).map(|a| serde_json::json!({
            "animeId": a.anime_id,
            "animeTitle": a.anime_title,
            "source": a.source,
        })).collect::<Vec<_>>(),
    });
    Json(ApiResponse::ok(data))
}

/// GET /api/v2/match?title=...&season=&episode=&source=
async fn match_anime(
    State(s): State<AppState>,
    Query(q): Query<MatchQuery>,
) -> Json<ApiResponse<serde_json::Value>> {
    match_core(&s, q).await
}

/// POST /api/v2/match，兼容原版 JSON body：{ "fileName": "..." }。
/// 也接受 title / query 作为 fileName 的别名，以及可选的 season/episode/source/platform。
#[derive(Debug, Deserialize)]
pub struct MatchBody {
    #[serde(rename = "fileName", alias = "query")]
    pub file_name: Option<String>,
    #[serde(alias = "title")]
    pub title: Option<String>,
    #[serde(default)]
    pub season: Option<i32>,
    #[serde(default)]
    pub episode: Option<i32>,
    #[serde(default)]
    pub source: Option<String>,
}

async fn match_anime_post(
    State(s): State<AppState>,
    Json(body): Json<MatchBody>,
) -> Json<ApiResponse<serde_json::Value>> {
    // 原版用 fileName；缺失时回退 title / query 别名
    let name = body.file_name.clone().or_else(|| body.title.clone()).unwrap_or_default();
    if name.trim().is_empty() {
        return Json(ApiResponse {
            error_code: 400,
            success: false,
            error_message: "Missing fileName parameter".into(),
            data: serde_json::json!({}),
        });
    }
    let q = MatchQuery {
        title: name,
        season: body.season,
        episode: body.episode,
        source: body.source,
    };
    match_core(&s, q).await
}

#[derive(Debug, Deserialize)]
pub struct EpisodesQuery {
    /// anime id（{source}:{id}）或剧名关键词（quarktv/弹弹play 传剧名）
    pub anime: String,
    /// 可选集号过滤（quarktv 传 episode=N）
    #[serde(default)]
    pub episode: Option<String>,
}

/// 单个 anime 的分集详情（对齐原版 search/episodes 的 animes[] 元素）
#[derive(Debug, Clone, Serialize)]
pub struct AnimeEpisodes {
    pub anime_id: String,
    #[serde(rename = "animeTitle")]
    pub anime_title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub type_description: Option<String>,
    pub episodes: Vec<Episode>,
}

/// search/episodes 返回：只含 animes[]，与原版一致（原版无顶层 episodes）。
/// 若同时返回顶层 episodes，ubox/quarktv 的 parseBuiltinSearchList 会把两份都遍历，
/// 导致同一批分集显示两遍（顶层无 animeTitle→纯集名、animes 带 animeTitle→带平台），
/// 表现为「有些有平台名、有些没有」。
#[derive(Debug, Clone, Serialize)]
pub struct SearchEpisodesResult {
    pub animes: Vec<AnimeEpisodes>,
}

fn split_source_id(s: &str) -> (&str, String) {
    if let Some(pos) = s.find(':') {
        (&s[..pos], s[pos + 1..].to_string())
    } else {
        ("tencent", s.to_string())
    }
}

/// 为一组多源分集构造集数重映射：来源 → (副源集号 → 主源集号)。
/// 依据 CUSTOM_MERGE_RULES 中命中"副源→主源"规则的 E 区间路由。
/// `anime_title` 由调用方从 anime_title_index 反查得到；`season` 为其季号。
fn build_episode_remap(
    s: &AppState,
    parts: &[(String, String)],
    anime_title: &str,
) -> HashMap<String, HashMap<i32, i32>> {
    let mut out: HashMap<String, HashMap<i32, i32>> = HashMap::new();
    if s.custom_merge_rules.is_empty() || parts.len() < 2 {
        return out;
    }
    let (primary_src, _) = &parts[0];
    let season = crate::matcher::get_explicit_season_number(anime_title);

    for (sec_src, _) in &parts[1..] {
        if let Some(rule) = find_custom_rule(
            &s.custom_merge_rules,
            anime_title,
            season,
            primary_src,
            anime_title,
            season,
            sec_src,
        ) {
            if rule.routes.is_empty() {
                continue;
            }
            let mut m = HashMap::new();
            for rt in &rule.routes {
                let span = (rt.sec_end - rt.sec_start).abs();
                for i in 0..=span {
                    let from = rt.sec_start + i;
                    let to = if rt.sec_end >= rt.sec_start {
                        rt.prim_start + i
                    } else {
                        rt.prim_start - i
                    };
                    m.insert(from, to);
                }
            }
            if !m.is_empty() {
                out.insert(sec_src.clone(), m);
            }
        }
    }
    out
}

/// 在分集拉取后，把剧名/季/集元数据写入索引，供 DANMU_OFFSET / 集数路由反查。
fn fill_vid_meta(s: &AppState, anime_id: &str, episodes: &[Episode]) {
    // 剧名：优先从 anime_title_index 反查；合并 anime 的标题由搜索阶段写入（key 为合并 id）
    let (title, season) = s
        .anime_title_index
        .get(anime_id)
        .map(|t| (t.clone(), crate::matcher::get_explicit_season_number(&t)))
        .unwrap_or_else(|| {
            // 合并 id：拼接各来源的剧名，取第一路非 merge 的标题
            let parts = split_merge_id(anime_id);
            let t = parts
                .first()
                .and_then(|(src, rid)| s.anime_title_index.get(rid).map(|x| x.clone()).or_else(|| Some(src.clone())))
                .unwrap_or_default();
            let se = crate::matcher::get_explicit_season_number(&t);
            (t, se)
        });
    for ep in episodes {
        // episode_id 可能是 $$$ 合并 id；为每一路 vid 都写入同一份元数据
        let vids = if is_merge_id(&ep.episode_id) {
            split_merge_id(&ep.episode_id).into_iter().map(|(_, rid)| rid).collect::<Vec<_>>()
        } else {
            vec![ep.episode_id.clone()]
        };
        let ep_no = crate::merger::extract_episode_no(&ep.episode_title);
        for vid in vids {
            s.vid_meta.insert(vid, (title.clone(), season, ep_no));
        }
    }
}

/// 根据 vid 反查元数据，解析出应应用的 (偏移秒数, 百分比模式)。
/// 无规则命中 / 无元数据时返回 None。
fn resolve_offset_for(s: &AppState, vid: &str, source: &str) -> Option<(f64, bool)> {
    if s.offset_rules.is_empty() {
        return None;
    }
    let meta = s.vid_meta.get(vid)?;
    let (title, season_opt, ep_opt) = meta.clone();
    drop(meta);
    let season_str = format!("S{:02}", season_opt.unwrap_or(1));
    let ep_str = ep_opt.map(|e| format!("E{:02}", e)).unwrap_or_default();
    let ctx = OffsetCtx {
        anime: &title,
        full_title: &title,
        season: Some(&season_str),
        episode: if ep_opt.is_some() { Some(&ep_str) } else { None },
        source: Some(source),
    };
    resolve_offset_rule(&s.offset_rules, &ctx).map(|r| (r.offset, r.use_percent))
}

/// 按来源分发拉取单源弹幕（供单源路由与多源合并复用）
async fn fetch_comments(s: &AppState, src: &str, real_id: &str) -> Vec<Comment> {
    let result = match src {
        "tencent" => s.tencent.comments(real_id).await,
        "youku" => s.youku.comments(real_id).await,
        "iqiyi" => s.iqiyi.comments(real_id).await,
        "mango" => s.mango.comments(real_id).await,
        "bilibili" => s.bilibili.comments(real_id).await,
        "migu" => s.migu.comments(real_id).await,
        "sohu" => s.sohu.comments(real_id).await,
        "leshi" => s.leshi.comments(real_id).await,
        "xigua" => s.xigua.comments(real_id).await,
        _ => s.tencent.comments(real_id).await,
    };
    match result {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("[merge][{}] comments error: {}", src, e);
            vec![]
        }
    }
}

/// 按来源分发拉取单源分集（供分集合并复用）
async fn fetch_episodes(s: &AppState, src: &str, real_id: &str) -> Vec<Episode> {
    match src {
        "tencent" => s.tencent.episodes(real_id).await.unwrap_or_default(),
        "youku" => s.youku.episodes(real_id).await.unwrap_or_default(),
        "iqiyi" => s.iqiyi.episodes(real_id).await.unwrap_or_default(),
        "mango" => s.mango.episodes(real_id).await.unwrap_or_default(),
        "bilibili" => s.bilibili.episodes(real_id).await.unwrap_or_default(),
        "migu" => s.migu.episodes(real_id).await.unwrap_or_default(),
        "sohu" => s.sohu.episodes(real_id).await.unwrap_or_default(),
        "leshi" => s.leshi.episodes(real_id).await.unwrap_or_default(),
        "xigua" => s.xigua.episodes(real_id).await.unwrap_or_default(),
        _ => vec![],
    }
}

/// 剧名关键词搜索 + 标题匹配打分，返回匹配到的 anime（不含 block/merge，供 search_episodes 剧名路径复用）。
async fn search_animes_by_title(s: &AppState, keyword: &str) -> Vec<Anime> {
    let raw = crate::sources::search_all(
        &s.tencent, &s.youku, &s.iqiyi, &s.mango, &s.bilibili, &s.migu, &s.sohu, &s.leshi, &s.xigua, keyword, "all",
    ).await;
    let season = get_explicit_season_number(keyword);
    let qn = normalize_title_for_match(keyword);
    let mut scored: Vec<(Anime, u8)> = Vec::new();
    for mut a in raw {
        a.anime_title = s.matcher.map_title(&a.anime_title);
        if !s.matcher.matches(&a.anime_title, keyword, season) {
            continue;
        }
        let t = normalize_title_for_match(&a.anime_title);
        let rank = if t == qn { 3u8 } else if t.starts_with(&qn) { 2 } else if t.contains(&qn) { 1 } else { 0 };
        scored.push((a, rank));
    }
    scored.sort_by_key(|(a, rank)| (std::cmp::Reverse(*rank), a.anime_title.len()));
    scored.into_iter().map(|(a, _)| a).collect()
}

/// 判断 anime 参数是否为「ID 形态」：含冒号前缀或 $$$ 合并标记；否则视为剧名关键词。
fn looks_like_anime_id(s: &str) -> bool {
    s.contains(':') || is_merge_id(s)
}

async fn search_episodes(
    State(s): State<AppState>,
    Query(q): Query<EpisodesQuery>,
) -> Json<ApiResponse<SearchEpisodesResult>> {
    // 缓存：弹窗每次打开都会重搜，命中缓存可直接返回；空结果不缓存
    let cache_key = format!("{}|{}", q.anime, q.episode.as_deref().unwrap_or(""));
    if let Some(v) = s.episodes_cache.get(&cache_key).await {
        return Json(v);
    }
    let resp = search_episodes_uncached(&s, &q).await;
    if !resp.data.animes.is_empty() {
        s.episodes_cache.insert(cache_key, resp.clone()).await;
    }
    Json(resp)
}

async fn search_episodes_uncached(s: &AppState, q: &EpisodesQuery) -> ApiResponse<SearchEpisodesResult> {
    let t0 = std::time::Instant::now();
    let mut animes_out: Vec<AnimeEpisodes> = Vec::new();

    if looks_like_anime_id(&q.anime) {
        // ==== 路径 A：ID 直查（原逻辑，保持向后兼容）====
        let (src, id) = split_source_id(&q.anime);
        let episodes = if is_merge_id(&q.anime) {
            let parts = split_merge_id(&q.anime);
            let tasks: Vec<_> = parts.iter().map(|(s2, rid)| fetch_episodes(&s, s2, rid)).collect();
            let results = futures::future::join_all(tasks).await;
            let groups: Vec<(String, Vec<Episode>)> = parts.iter().zip(results.into_iter())
                .map(|((s2, _), eps)| (s2.clone(), eps)).collect();
            let anime_title = s.anime_title_index.get(&q.anime).map(|t| t.clone())
                .unwrap_or_else(|| parts.first().map(|(s2, _)| s2.clone()).unwrap_or_default());
            let merged = merge_episode_lists_remapped(groups, &build_episode_remap(&s, &parts, &anime_title));
            fill_vid_meta(&s, &q.anime, &merged);
            merged
        } else {
            let eps = fetch_episodes(&s, src, &id).await;
            fill_vid_meta(&s, &q.anime, &eps);
            eps
        };
        let episodes = filter_episode_titles(&s, episodes);
        let episodes = filter_by_episode_arg(episodes, q.episode.as_deref());
        let anime_title = s.anime_title_index.get(&q.anime).map(|t| t.clone()).unwrap_or_default();
        animes_out.push(AnimeEpisodes {
            anime_id: q.anime.clone(),
            anime_title,
            type_description: None,
            episodes,
        });
    } else {
        // ==== 路径 B：剧名关键词（quarktv / 弹弹play 传剧名）====
        // 用剧名搜索并按标题匹配，对每个命中 anime 逐源取分集。
        let matched = search_animes_by_title(s, &q.anime).await;
        tracing::debug!("[episodes] 剧名「{}」匹配到 {} 个 anime", q.anime, matched.len());
        // 各命中 anime 的分集并发拉取（原先逐个串行等待），结果按搜索排序保持顺序
        let fetched = futures::future::join_all(matched.iter().filter_map(|a| {
            let src = a.source.clone().unwrap_or_else(|| "tencent".to_string());
            if src == "merge" || is_merge_id(&a.anime_id) {
                return None; // 合并条目在剧名路径下拆成各源单条，避免重复
            }
            let id = a.anime_id.clone();
            Some(async move {
                let eps = fetch_episodes(s, &src, &id).await;
                (src, a, eps)
            })
        }))
        .await;
        for (src, a, eps) in fetched {
            if eps.is_empty() {
                continue;
            }
            // 关键：给 episode_id 加 {source}: 前缀，quarktv 拼 comment/{id} 才能正确路由到该源
            let prefixed: Vec<Episode> = eps.into_iter().map(|mut e| {
                e.source = Some(src.clone());
                e.episode_id = format!("{}:{}", src, e.episode_id);
                e
            }).collect();
            fill_vid_meta(s, &a.anime_id, &prefixed);
            let episodes = filter_by_episode_arg(filter_episode_titles(s, prefixed), q.episode.as_deref());
            if episodes.is_empty() {
                continue;
            }
            let display_title = decorated_title(a);
            animes_out.push(AnimeEpisodes {
                anime_id: format!("{}:{}", src, a.anime_id),
                anime_title: display_title,
                type_description: a.type_description.clone(),
                episodes,
            });
        }
    }

    // 补 episodeId（驼峰）：UBox / 弹弹play 等客户端只读 episodeId（其次 id），不认识 episode_id。
    // 值取带 {source}: 前缀的 episode_id，确保 comment/{id} 能路由到正确的源。
    for a in animes_out.iter_mut() {
        a.episodes = with_episode_id_fields(std::mem::take(&mut a.episodes));
    }
    // 与原版一致：只返回 animes，不返回顶层 episodes。
    // 顶层 episodes 会让客户端把同一批分集解析两遍（一遍带平台、一遍不带），造成列表显示不一致。
    tracing::debug!("[episodes] 「{}」完成 {}ms，{} 个剧", q.anime, t0.elapsed().as_millis(), animes_out.len());
    ApiResponse::ok(SearchEpisodesResult { animes: animes_out })
}

/// 分集标题过滤（预告/花絮/纯享等），失败时回退保留原始集数。
fn filter_episode_titles(s: &AppState, episodes: Vec<Episode>) -> Vec<Episode> {
    if !s.cfg.episode_title_filter {
        return episodes;
    }
    let filtered: Vec<Episode> = episodes.iter()
        .filter(|e| !should_filter_episode(&e.episode_title))
        .cloned()
        .collect();
    if filtered.is_empty() { episodes } else { filtered }
}

/// 按 episode 参数过滤集号（quarktv 传 episode=N）：纯数字按集标题集号匹配，
/// 无匹配时保留全部（避免误伤 movie / 特殊标题）。
fn filter_by_episode_arg(episodes: Vec<Episode>, episode: Option<&str>) -> Vec<Episode> {
    let Some(ep) = episode else { return episodes; };
    let Ok(target) = ep.trim().parse::<i32>() else { return episodes; };
    let filtered: Vec<Episode> = episodes.iter()
        .filter(|e| extract_episode_no(&e.episode_title) == Some(target))
        .cloned()
        .collect();
    if filtered.is_empty() { episodes } else { filtered }
}

async fn comment(
    State(s): State<AppState>,
    Path(params): Path<std::collections::HashMap<String, String>>,
) -> Json<ApiResponse<CommentList>> {
    let id = params.get("id").cloned().unwrap_or_default();

    let st = s.clone();
    let key = id.clone();
    let resp = cached_spawn(s.comment_cache.clone(), id, move || async move {
        build_comment_response(&st, &key).await
    })
    .await;
    Json(resp)
}

/// 带缓存的弹幕抓取：
/// - 抓取放进独立的 tokio 任务：客户端（如 UBox 读超时 20s）断开连接时，axum 会丢弃 handler 的 future，
///   若抓取直接跑在 handler 里就会被一并取消，客户端重试又从头开始，永远抓不完。
///   spawn 出的任务不受 handler 取消影响，结果写入缓存后，客户端重试即可命中。
/// - 同 key 的并发请求由 try_get_with 合并为同一次抓取（重试会等待仍在进行的那一次）。
/// - 抓取结果为空（视为失败）时不写缓存，下次请求会重新抓取。
async fn cached_spawn<F, Fut>(
    cache: Cache<String, ApiResponse<CommentList>>,
    key: String,
    make: F,
) -> ApiResponse<CommentList>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ApiResponse<CommentList>> + Send + 'static,
{
    // 命中缓存：直接返回
    if let Some(v) = cache.get(&key).await {
        return v;
    }
    let handle = tokio::spawn(async move {
        cache
            .try_get_with(key, async move {
                let resp = make().await;
                if resp.data.comments.is_empty() {
                    Err(())
                } else {
                    Ok(resp)
                }
            })
            .await
    });
    match handle.await {
        Ok(Ok(resp)) => resp,
        // 抓取为空 / 任务异常：返回空列表（与原行为一致）
        _ => ApiResponse::ok(CommentList { comments: vec![], count: Some(0) }),
    }
}

/// 实际抓取并组装弹幕响应（单源 / 多源合并）。
async fn build_comment_response(s: &AppState, id: &str) -> ApiResponse<CommentList> {
    let id = id.to_string();

    // ==== 多源合并路径：id 为 source1:vid1$$$source2:vid2... ====
    if is_merge_id(&id) {
        let parts = split_merge_id(&id);
        if parts.len() >= 2 {
            // 并发拉取各源弹幕
            let tasks: Vec<_> = parts
                .iter()
                .map(|(src, rid)| fetch_comments(&s, src, rid))
                .collect();
            let results = futures::future::join_all(tasks).await;

            let labels: Vec<String> = parts
                .iter()
                .map(|(src, _)| source_label(src).to_string())
                .collect();
            let total_raw: usize = results.iter().map(|v| v.len()).sum();
            tracing::debug!(
                "[merge] 多源弹幕拉取 {} 路 [{}]，原始 {} 条",
                parts.len(),
                labels.join("+"),
                total_raw
            );

            // 时间轴对齐（弹幕最多的源作基准），再合并去重
            let mut lists: Vec<Vec<Comment>> = results;
            if s.cfg.merge_enabled {
                align_timelines(&mut lists, s.cfg.merge_min_match_ratio, 1.0);
            }
            // DANMU_OFFSET：按每路的 vid 反查剧名上下文，对该源弹幕单独应用时间偏移
            for ((src, rid), list) in parts.iter().zip(lists.iter_mut()) {
                if let Some((offset, pct)) = resolve_offset_for(&s, rid, src) {
                    tracing::debug!("[offset] 合并源 {} {} 应用偏移 {}s (百分比={})", src, rid, offset, pct);
                    apply_offset(list, offset, pct, 0.0);
                }
            }
            let groups: Vec<(String, Vec<Comment>)> = parts
                .iter()
                .zip(lists.into_iter())
                .map(|((src, _), list)| (src.clone(), list))
                .collect();
            let comments = merge_comment_lists(groups, s.cfg.merge_group_minute);
            // 给每条弹幕打上来源聚合标签（供播放器显示）
            let source_union = labels.join("＆");
            let comments: Vec<Comment> = comments
                .into_iter()
                .map(|mut c| {
                    if c.source.is_none() {
                        c.source = Some(source_union.clone());
                    }
                    c
                })
                .collect();
            let convert_color = ConvertColor::parse(&s.cfg.convert_color);
            let comments = with_danmaku_fields(comments, convert_color);
            let count = comments.len();
            return ApiResponse::ok(CommentList { comments, count: Some(count) });
        }
    }

    // ==== 单源路径（原逻辑）====
    let (src, real_id) = split_source_id(&id);
    let mut comments = fetch_comments(s, src, &real_id).await;
    // DANMU_OFFSET：按 vid 反查剧名上下文应用时间偏移
    if let Some((offset, pct)) = resolve_offset_for(&s, &real_id, src) {
        tracing::debug!("[offset] 单源 {} {} 应用偏移 {}s (百分比={})", src, real_id, offset, pct);
        apply_offset(&mut comments, offset, pct, 0.0);
    }
    let convert_color = ConvertColor::parse(&s.cfg.convert_color);
    let comments = with_danmaku_fields(comments, convert_color);
    let count = comments.len();
    ApiResponse::ok(CommentList { comments, count: Some(count) })
}

async fn bangumi(
    State(s): State<AppState>,
    Path(params): Path<std::collections::HashMap<String, String>>,
) -> Json<ApiResponse<BangumiList>> {
    let id = params.get("id").cloned().unwrap_or_default();
    let (src, real_id) = split_source_id(&id);
    let episodes = if is_merge_id(&id) {
        let parts = split_merge_id(&id);
        let tasks: Vec<_> = parts
            .iter()
            .map(|(s2, rid)| fetch_episodes(&s, s2, rid))
            .collect();
        let results = futures::future::join_all(tasks).await;
        let groups: Vec<(String, Vec<Episode>)> = parts
            .iter()
            .zip(results.into_iter())
            .map(|((s2, _), eps)| (s2.clone(), eps))
            .collect();
        let anime_title = s
            .anime_title_index
            .get(&id)
            .map(|t| t.clone())
            .unwrap_or_else(|| parts.first().map(|(s2, _)| s2.clone()).unwrap_or_default());
        let merged = merge_episode_lists_remapped(groups, &build_episode_remap(&s, &parts, &anime_title));
        fill_vid_meta(&s, &id, &merged);
        merged
    } else {
        let eps = fetch_episodes(&s, src, &real_id).await;
        fill_vid_meta(&s, &id, &eps);
        eps
    };
    let episodes = if s.cfg.episode_title_filter {
        let filtered: Vec<Episode> = episodes.iter()
            .filter(|e| !should_filter_episode(&e.episode_title))
            .cloned()
            .collect();
        if filtered.is_empty() { episodes } else { filtered }
    } else {
        episodes
    };
    let episodes = with_episode_id_fields(episodes);
    Json(ApiResponse::ok(BangumiList {
        bangumi: vec![Bangumi {
            anime_id: id,
            anime_title: String::new(),
            episodes,
        }],
    }))
}

async fn logs() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "logs": ["danmaku-api ready"] }))
}

/// 对 token 做脱敏：仅保留首尾各 1 位，中间以 * 遮盖；空/短 token 全部遮盖。
fn mask_token(token: &str) -> String {
    let chars: Vec<char> = token.chars().collect();
    if chars.len() <= 2 {
        return "*".repeat(chars.len().max(1));
    }
    format!(
        "{}{}{}",
        chars[0],
        "*".repeat(chars.len().saturating_sub(2)),
        chars[chars.len() - 1]
    )
}

async fn config_info(State(s): State<AppState>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        // 修复：不再返回明文 token，仅返回脱敏掩码 + 是否启用鉴权。
        "token": mask_token(&s.cfg.token),
        "token_required": true,
        "port": s.cfg.port,
        "source_order": s.cfg.source_order,
        "search_cache_minutes": s.cfg.search_cache_minutes,
        "strict_title_match": s.cfg.strict_title_match,
        "title_mapping_rules": s.cfg.title_mapping_table.len(),
        "episode_title_filter": s.cfg.episode_title_filter,
        "merge_enabled": s.cfg.merge_enabled,
        "merge_min_match_ratio": s.cfg.merge_min_match_ratio,
        "merge_group_minute": s.cfg.merge_group_minute,
        "danmu_offset_rules": s.offset_rules.len(),
        "auto_match_rules": s.auto_match_rules.len(),
        "custom_merge_rules": s.custom_merge_rules.len(),
        "bilibili_cookie_configured": !s.cfg.bilibili_cookie.is_empty(),
        "admin_token_configured": !s.cfg.admin_token.is_empty(),
    }))
}

// ===================== Cookie 管理接口 =====================
type QMap = HashMap<String, String>;

/// 从路径段或 query 中取 token（兼容 /:token/... 与 ?token=... 两种）。
fn pick_token(path: &QMap, query: &QMap) -> Option<String> {
    path.get("token")
        .or_else(|| query.get("token"))
        .cloned()
}

/// 读取当前共享的 B 站 Cookie。
fn current_cookie(s: &AppState) -> String {
    s.bilibili_cookie.read().map(|c| c.clone()).unwrap_or_default()
}

/// 调用 B 站 nav 接口验证 Cookie 登录态。
async fn verify_nav(http: &HttpClient, cookie: &str) -> serde_json::Value {
    if cookie.is_empty() {
        return serde_json::json!({ "isValid": false, "error": "未配置Cookie" });
    }
    if !cookie.contains("SESSDATA") || !cookie.contains("bili_jct") {
        return serde_json::json!({
            "isValid": false,
            "error": "Cookie格式不完整（需要包含 SESSDATA 和 bili_jct）"
        });
    }
    let url = "https://api.bilibili.com/x/web-interface/nav";
    match http
        .get_text_with_cookie(
            url,
            Some(cookie),
            Some("https://www.bilibili.com/"),
            Some(UA_PC),
        )
        .await
    {
        Err(e) => serde_json::json!({ "isValid": false, "error": format!("验证请求失败: {}", e) }),
        Ok(text) => match serde_json::from_str::<serde_json::Value>(&text) {
            Err(_) => serde_json::json!({
                "isValid": false,
                "error": format!("验证响应解析失败: {}", &text[..text.len().min(80)])
            }),
            Ok(data) => {
                let code = data.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
                let d = data.get("data");
                let is_login = d.and_then(|x| x.get("isLogin")).and_then(|v| v.as_bool()).unwrap_or(false);
                if code == 0 && is_login {
                    serde_json::json!({
                        "isValid": true,
                        "uname": d.and_then(|x| x.get("uname")).and_then(|v| v.as_str()).unwrap_or("未知用户"),
                        "mid": d.and_then(|x| x.get("mid")).and_then(|v| v.as_i64()).unwrap_or(0),
                        "expiresAt": parse_cookie_expiry(cookie),
                    })
                } else if code == 0 {
                    serde_json::json!({ "isValid": false, "error": "账号未登录（Cookie 已失效）" })
                } else {
                    let msg = data.get("message").and_then(|v| v.as_str()).unwrap_or("");
                    serde_json::json!({
                        "isValid": false,
                        "error": if msg.is_empty() { "Cookie无效或已过期".to_string() } else { msg.to_string() }
                    })
                }
            }
        },
    }
}

/// 估算 Cookie 过期时间：从 SESSDATA 中提取未来的 10+ 位时间戳，失败则 now+30d。
fn parse_cookie_expiry(cookie: &str) -> i64 {
    use chrono::Utc;
    let now = Utc::now().timestamp();
    let mut best: Option<i64> = None;
    if let Some(pos) = cookie.find("SESSDATA=") {
        let seg = &cookie[pos + 9..];
        let seg = seg.split(';').next().unwrap_or("");
        let decoded = percent_decode_lite(seg);
        let digits: Vec<&str> = decoded
            .split(|c: char| !c.is_ascii_digit())
            .filter(|x| x.len() >= 10)
            .collect();
        let ten_years = 10i64 * 365 * 24 * 3600;
        for d in digits {
            if let Ok(ts) = d.parse::<i64>() {
                if ts > now && ts < now + ten_years {
                    best = Some(best.map_or(ts, |b| b.max(ts)));
                }
            }
        }
    }
    best.unwrap_or(now + 30 * 24 * 3600)
}

/// 轻量百分号解码（SESSDATA 里的时间戳通常无需解码，这里兜底处理 %XX）。
fn percent_decode_lite(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// 未通过管理鉴权时的统一 401 响应。
fn unauthorized() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "errorCode": 401, "success": false,
        "errorMessage": "Unauthorized: 系统管理接口需要 ADMIN_TOKEN"
    }))
}

async fn cookie_status(
    State(s): State<AppState>,
    Path(path): Path<QMap>,
    Query(query): Query<QMap>,
) -> Json<serde_json::Value> {
    let Some(t) = pick_token(&path, &query) else { return unauthorized(); };
    if !admin_ok(&s, Some(&t)) {
        return unauthorized();
    }
    let cookie = current_cookie(&s);
    let mut result = verify_nav(&s.http_handle(), &cookie).await;
    if let Some(obj) = result.as_object_mut() {
        obj.insert("checked".into(), serde_json::json!("saved"));
        obj.insert("success".into(), serde_json::json!(true));
    }
    Json(result)
}

async fn cookie_verify(
    State(s): State<AppState>,
    Path(path): Path<QMap>,
    Query(query): Query<QMap>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let Some(t) = pick_token(&path, &query) else { return unauthorized(); };
    if !admin_ok(&s, Some(&t)) {
        return unauthorized();
    }
    let raw = body.get("cookie").and_then(|v| v.as_str()).unwrap_or("").trim();
    // 全为 * 表示校验已保存的 Cookie（前端掩码场景）
    let (cookie, checked) = if raw.is_empty() || raw.chars().all(|c| c == '*') {
        (current_cookie(&s), "saved")
    } else {
        (raw.to_string(), "input")
    };
    let mut result = verify_nav(&s.http_handle(), &cookie).await;
    if let Some(obj) = result.as_object_mut() {
        obj.insert("checked".into(), serde_json::json!(checked));
        obj.insert("success".into(), serde_json::json!(true));
    }
    Json(result)
}

async fn cookie_save(
    State(s): State<AppState>,
    Path(path): Path<QMap>,
    Query(query): Query<QMap>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let Some(t) = pick_token(&path, &query) else { return unauthorized(); };
    if !admin_ok(&s, Some(&t)) {
        return unauthorized();
    }
    let cookie = body.get("cookie").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if cookie.is_empty() {
        return Json(serde_json::json!({ "success": false, "message": "缺少cookie参数" }));
    }
    let verify = verify_nav(&s.http_handle(), &cookie).await;
    let valid = verify.get("isValid").and_then(|v| v.as_bool()).unwrap_or(false);
    if !valid {
        let err = verify.get("error").and_then(|v| v.as_str()).unwrap_or("无效");
        return Json(serde_json::json!({
            "success": false,
            "message": format!("Cookie验证失败: {}", err)
        }));
    }
    // 写回 TOML 配置文件；默认运行（未指定 -c）时仅内存生效，不落盘。
    let saved_msg = if s.config_path.as_os_str().is_empty() {
        "当前为默认配置运行（未指定 -c），Cookie 仅本次运行有效".to_string()
    } else {
        if let Err(e) = write_cookie_to_toml(&s.config_path, &cookie) {
            return Json(serde_json::json!({
                "success": false,
                "message": format!("Cookie保存失败：配置文件写入失败: {}", e)
            }));
        }
        format!("已写入 {}", s.config_path.display())
    };
    // 即时生效：更新共享 Cookie
    if let Ok(mut guard) = s.bilibili_cookie.write() {
        *guard = cookie;
    }
    Json(serde_json::json!({
        "success": true,
        "data": { "uname": verify.get("uname").and_then(|v| v.as_str()).unwrap_or("未知用户") },
        "message": format!("Cookie保存成功（{}）", saved_msg)
    }))
}

/// 生成 B 站登录二维码。
async fn cookie_qr_generate(
    State(s): State<AppState>,
    Path(path): Path<QMap>,
    Query(query): Query<QMap>,
) -> Json<serde_json::Value> {
    let Some(t) = pick_token(&path, &query) else { return unauthorized(); };
    if !admin_ok(&s, Some(&t)) {
        return unauthorized();
    }
    let url = "https://passport.bilibili.com/x/passport-login/web/qrcode/generate";
    match s.http_handle().get_text_with_cookie(url, None, Some("https://www.bilibili.com/"), None).await {
        Err(e) => Json(serde_json::json!({ "success": false, "message": format!("生成二维码失败: {}", e) })),
        Ok(text) => match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(data) if data.get("code").and_then(|v| v.as_i64()) == Some(0) => {
                Json(serde_json::json!({ "success": true, "data": data.get("data") }))
            }
            Ok(data) => Json(serde_json::json!({
                "success": false,
                "message": data.get("message").and_then(|v| v.as_str()).unwrap_or("生成二维码失败")
            })),
            Err(_) => Json(serde_json::json!({ "success": false, "message": "生成二维码响应解析失败" })),
        },
    }
}

/// 轮询扫码状态；登录成功时从 Set-Cookie 提取组装 Cookie。
async fn cookie_qr_check(
    State(s): State<AppState>,
    Path(path): Path<QMap>,
    Query(query): Query<QMap>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let Some(t) = pick_token(&path, &query) else { return unauthorized(); };
    if !admin_ok(&s, Some(&t)) {
        return unauthorized();
    }
    let key = body
        .get("qrcodeKey")
        .or_else(|| body.get("qrcode_key"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if key.is_empty() {
        return Json(serde_json::json!({ "success": false, "message": "缺少qrcodeKey参数" }));
    }
    let url = format!(
        "https://passport.bilibili.com/x/passport-login/web/qrcode/poll?qrcode_key={}",
        key
    );
    let resp = s.http_handle()
        .send_req(&url, |c| {
            c.get(&url)
                .header("User-Agent", UA_PC)
                .header("Referer", "https://www.bilibili.com/")
        })
        .await;
    let resp = match resp {
        Ok(r) => r,
        Err(e) => return Json(serde_json::json!({ "success": false, "message": format!("轮询失败: {}", e) })),
    };
    // 先保留 Set-Cookie（后续 text() 会消费 resp）
    let cookie_map = extract_set_cookies(resp.headers());
    let text = resp.text().await.unwrap_or_default();
    let data: serde_json::Value = match serde_json::from_str(&text) {
        Ok(d) => d,
        Err(_) => return Json(serde_json::json!({ "success": false, "message": "轮询响应解析失败" })),
    };
    let code = data.get("data").and_then(|d| d.get("code")).and_then(|v| v.as_i64()).unwrap_or(-1);
    let mut out = serde_json::json!({
        "success": true,
        "data": {
            "code": code,
            "message": data.get("data").and_then(|d| d.get("message")).and_then(|v| v.as_str()).unwrap_or("")
        }
    });
    if code == 0 {
        // 从响应头 Set-Cookie 提取登录所需字段
        let sess = cookie_map.get("SESSDATA").cloned().unwrap_or_default();
        if !sess.is_empty() {
            let mut parts = vec![format!("SESSDATA={}", sess)];
            for k in ["bili_jct", "DedeUserID", "DedeUserID__ckMd5", "sid"] {
                if let Some(v) = cookie_map.get(k) {
                    parts.push(format!("{}={}", k, v));
                }
            }
            if let Some(obj) = out.get_mut("data").and_then(|v| v.as_object_mut()) {
                obj.insert("cookie".into(), serde_json::json!(parts.join("; ")));
            }
        }
    }
    Json(out)
}

/// 从 reqwest 响应头收集 Set-Cookie 的 name=value。
fn extract_set_cookies(headers: &reqwest::header::HeaderMap) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for val in headers.get_all(reqwest::header::SET_COOKIE).iter() {
        if let Ok(s) = val.to_str() {
            let first = s.split(';').next().unwrap_or("");
            if let Some((name, value)) = first.split_once('=') {
                map.insert(name.trim().to_string(), value.trim().to_string());
            }
        }
    }
    map
}

/// 把 bilibili_cookie 写回 TOML 配置：替换已有行（含被注释的），否则追加。
/// 用 toml::Value 生成合法字面量，避免 Cookie 中的引号/反斜杠破坏 TOML。
fn write_cookie_to_toml(path: &std::path::Path, cookie: &str) -> anyhow::Result<()> {
    let encoded = toml::Value::String(cookie.to_string()).to_string();
    let old = std::fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<String> = Vec::new();
    let mut replaced = false;
    for line in old.lines() {
        let trimmed = line.trim_start().trim_start_matches('#').trim_start();
        let key = trimmed.split('=').next().unwrap_or("").trim();
        if key == "bilibili_cookie" {
            lines.push(format!("bilibili_cookie = {}", encoded));
            replaced = true;
        } else {
            lines.push(line.to_string());
        }
    }
    if !replaced {
        lines.push(format!("bilibili_cookie = {}", encoded));
    }
    std::fs::write(path, format!("{}\n", lines.join("\n")))?;
    Ok(())
}

pub fn make_app_state(cfg: Config, config_path: std::path::PathBuf) -> AppState {
    let ttl = Duration::from_secs(cfg.search_cache_minutes * 60);
    // 弹幕缓存至少保留 1 分钟：即使配置为 0，也要保证客户端超时重试时能命中上一次的抓取结果。
    let comment_ttl = Duration::from_secs(cfg.comment_cache_minutes.max(1) * 60);
    // 共享 Cookie：管理接口保存后即时生效，无需重启
    let shared_cookie: SharedCookie = Arc::new(RwLock::new(cfg.bilibili_cookie.clone()));
    let http = HttpClient::with_cookie_and_proxy(
        shared_cookie.clone(),
        cfg.proxy_url().as_deref(),
        cfg.proxy_fallback,
    )
    .expect("HTTP client init failed");
    let matcher = Matcher::new(
        if cfg.title_noise_filter.is_empty() { None } else { Some(&cfg.title_noise_filter) },
        &cfg.title_mapping_table,
        cfg.strict_title_match,
        0.8,
    );
    let offset_rules = parse_offset_rules(&cfg.danmu_offset);
    let auto_match_rules = parse_auto_match_rules(&cfg.auto_match_mapping_table);
    let custom_merge_rules = parse_custom_merge_rules(&cfg.custom_merge_rules);
    tracing::info!(
        "进阶规则: DANMU_OFFSET {} 条 / AUTO_MATCH {} 条 / CUSTOM_MERGE {} 条",
        offset_rules.len(),
        auto_match_rules.len(),
        custom_merge_rules.len()
    );
    AppState {
        cfg: Arc::new(cfg),
        tencent: Arc::new(TencentSource::new(http.clone())),
        youku: Arc::new(YoukuSource::new(http.clone())),
        iqiyi: Arc::new(IqiyiSource::new(http.clone())),
        mango: Arc::new(MangoSource::new(http.clone())),
        bilibili: Arc::new(BilibiliSource::new(http.clone())),
        migu: Arc::new(MiguSource::new(http.clone())),
        sohu: Arc::new(SohuSource::new(http.clone())),
        leshi: Arc::new(LeshiSource::new(http.clone())),
        xigua: Arc::new(XiguaSource::new(http.clone())),
        search_cache: Cache::builder().time_to_live(ttl).build(),
        episodes_cache: Cache::builder().time_to_live(ttl).max_capacity(256).build(),
        comment_cache: Cache::builder()
            .time_to_live(comment_ttl)
            .max_capacity(64)
            .build(),
        matcher: Arc::new(matcher),
        offset_rules: Arc::new(offset_rules),
        auto_match_rules: Arc::new(auto_match_rules),
        custom_merge_rules: Arc::new(custom_merge_rules),
        anime_title_index: Arc::new(dashmap::DashMap::<String, String>::new()),
        vid_meta: Arc::new(dashmap::DashMap::new()),
        bilibili_cookie: shared_cookie,
        http_client: http.clone(),
        config_path,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_comments(n: usize) -> ApiResponse<CommentList> {
        let comments = (0..n)
            .map(|i| Comment { text: format!("c{}", i), time: i as f64, mode: 1, color: 0xFFFFFF, ..Default::default() })
            .collect::<Vec<_>>();
        ApiResponse::ok(CommentList { count: Some(n), comments })
    }

    // ==== 安全修复回归测试 ====

    #[test]
    fn test_mask_token_never_leaks_full_value() {
        assert_eq!(mask_token("87654321"), "8******1");
        assert_eq!(mask_token("a"), "*");
        assert_eq!(mask_token("abcd"), "a**d");
        assert_eq!(mask_token(""), "*");
        // 脱敏结果不得包含原始完整 token
        let secret = "supersecret-token-xyz";
        let masked = mask_token(secret);
        assert!(!masked.contains(secret));
        assert!(masked.contains('*'));
    }

    fn req_from_uri(uri: &str) -> Request {
        Request::builder().uri(uri).body(axum::body::Body::empty()).unwrap()
    }

    #[test]
    fn test_extract_token_from_query_header_path() {
        // query
        assert_eq!(extract_token(&req_from_uri("/api/v2/match?token=abc")), Some("abc".into()));
        // 路径首段 /:token/...
        assert_eq!(extract_token(&req_from_uri("/mytoken/api/v2/match")), Some("mytoken".into()));
        // 无 token 的常规路径：不得把 "api" 误当作 token
        assert_eq!(extract_token(&req_from_uri("/api/v2/match")), None);
        assert_eq!(extract_token(&req_from_uri("/api/config")), None);
        assert_eq!(extract_token(&req_from_uri("/")), None);
        // header
        let req = Request::builder()
            .uri("/api/config")
            .header("x-token", "hdr-token")
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(extract_token(&req), Some("hdr-token".into()));
        let req = Request::builder()
            .uri("/api/config")
            .header("authorization", "Bearer bearer-token")
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(extract_token(&req), Some("bearer-token".into()));
    }

    /// 问题1：自定义 token 时，缺失/错误的 token 必须被拒绝，正确 token 放行。
    #[test]
    fn test_auth_ok_custom_token_semantics() {
        let mut cfg = Config::default();
        cfg.token = "mysecret".into();
        assert!(!cfg.token_ok(None), "自定义 token 时禁止匿名访问");
        assert!(!cfg.token_ok(Some("wrong")), "错误 token 应被拒绝");
        assert!(cfg.token_ok(Some("mysecret")), "正确 token 应放行");
    }

    /// 问题1：强制鉴权 —— 默认 token 也不再允许匿名访问，必须显式携带正确 token。
    #[test]
    fn test_auth_ok_default_token_forced() {
        let cfg = Config::default();
        assert!(!cfg.token_ok(None), "默认 token 也禁止匿名访问（强制鉴权）");
        assert!(cfg.token_ok(Some("dm1234")));
    }

    /// 问题3：admin_ok 不得回退到普通 token；未配置 admin_token 时一律拒绝。
    /// 这里用最小闭包复刻 admin_ok 的判定逻辑以避免构造重量级 AppState。
    fn admin_logic(admin_token: &str, token: Option<&str>) -> bool {
        if admin_token.is_empty() { return false; }
        token.map(|t| t == admin_token).unwrap_or(false)
    }

    #[test]
    fn test_admin_requires_explicit_admin_token() {
        // 未配置 admin_token：即便携带默认/普通 token 也一律拒绝
        assert!(!admin_logic("", Some("87654321")));
        assert!(!admin_logic("", Some("anytoken")));
        assert!(!admin_logic("", None));
        // 配置后：仅认 admin_token，普通 token 与错误值均拒绝
        assert!(admin_logic("admin-secret", Some("admin-secret")));
        assert!(!admin_logic("admin-secret", Some("87654321")));
        assert!(!admin_logic("admin-secret", None));
    }

    /// 复现并验证修复：慢抓取 + 客户端中途断开（handler future 被丢弃）+ 重试。
    /// 期望：抓取只执行 1 次，重试拿到完整结果；空结果不被缓存。
    #[tokio::test]
    async fn comment_fetch_survives_client_disconnect_and_retry() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let cache: Cache<String, ApiResponse<CommentList>> =
            Cache::builder().time_to_live(Duration::from_secs(60)).build();
        let runs = Arc::new(AtomicUsize::new(0));

        let slow = |runs: Arc<AtomicUsize>| {
            move || async move {
                runs.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(300)).await;
                fake_comments(5)
            }
        };

        // 第 1 次：客户端 50ms 后“超时断开”，handler future 被丢弃
        let first = tokio::time::timeout(
            Duration::from_millis(50),
            cached_spawn(cache.clone(), "tencent:x".into(), slow(runs.clone())),
        )
        .await;
        assert!(first.is_err(), "第一次请求应当被客户端超时丢弃");

        // 第 2 次（重试）：应等待仍在进行的抓取，而不是重新开始
        let second = cached_spawn(cache.clone(), "tencent:x".into(), slow(runs.clone())).await;
        assert_eq!(second.data.comments.len(), 5);
        assert_eq!(runs.load(Ordering::SeqCst), 1, "重试不应重新抓取");

        // 第 3 次：直接命中缓存
        let third = cached_spawn(cache.clone(), "tencent:x".into(), slow(runs.clone())).await;
        assert_eq!(third.data.comments.len(), 5);
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        // 空结果不缓存：下次会重新抓取
        let empty_runs = Arc::new(AtomicUsize::new(0));
        for _ in 0..2 {
            let r = empty_runs.clone();
            let resp = cached_spawn(cache.clone(), "bad:y".into(), move || async move {
                r.fetch_add(1, Ordering::SeqCst);
                fake_comments(0)
            })
            .await;
            assert!(resp.data.comments.is_empty());
        }
        assert_eq!(empty_runs.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn test_write_cookie_to_toml() {
        let dir = std::env::temp_dir().join(format!("danmaku-api-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            "# 配置注释\ntoken = \"abc\"\n# bilibili_cookie = \"old\"\nport = 1234\n",
        )
        .unwrap();
        write_cookie_to_toml(&path, "SESSDATA=x; bili_jct=y").unwrap();
        let out = std::fs::read_to_string(&path).unwrap();
        assert!(out.contains("bilibili_cookie = \"SESSDATA=x; bili_jct=y\""));
        assert!(!out.contains("old"));
        assert!(out.contains("token = \"abc\""));
        // 第二次写入应替换而非重复追加
        write_cookie_to_toml(&path, "new=1").unwrap();
        let out2 = std::fs::read_to_string(&path).unwrap();
        assert_eq!(out2.matches("bilibili_cookie").count(), 1);
        assert!(out2.contains("new=1"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_match_body_file_name_aliases() {
        // 原版字段名 fileName
        let b: MatchBody = serde_json::from_str(r#"{"fileName":"永生 S05E02"}"#).unwrap();
        assert_eq!(b.file_name.as_deref(), Some("永生 S05E02"));
        // title 别名
        let b: MatchBody = serde_json::from_str(r#"{"title":"永生 S05E02"}"#).unwrap();
        assert_eq!(b.file_name.as_deref(), None);
        assert_eq!(b.title.as_deref(), Some("永生 S05E02"));
        // query 别名（落到 file_name）
        let b: MatchBody = serde_json::from_str(r#"{"query":"永生"}"#).unwrap();
        assert_eq!(b.file_name.as_deref(), Some("永生"));
        // 可选字段解析
        let b: MatchBody = serde_json::from_str(r#"{"fileName":"X","season":2,"episode":3,"source":"tencent"}"#).unwrap();
        assert_eq!(b.season, Some(2));
        assert_eq!(b.episode, Some(3));
        assert_eq!(b.source.as_deref(), Some("tencent"));
    }

    #[test]
    fn test_percent_decode_lite() {
        assert_eq!(percent_decode_lite("abc%20def"), "abc def");
        assert_eq!(percent_decode_lite("SESSDATA%3Dxxx"), "SESSDATA=xxx");
        assert_eq!(percent_decode_lite("plain123"), "plain123");
    }

    #[test]
    fn test_parse_cookie_expiry_future() {
        use chrono::Utc;
        let future = Utc::now().timestamp() + 7 * 24 * 3600;
        let cookie = format!("SESSDATA=abc{}def%2Cx; bili_jct=yyy", future);
        let got = parse_cookie_expiry(&cookie);
        assert_eq!(got, future);
    }

    #[test]
    fn test_parse_cookie_expiry_fallback() {
        let now = chrono::Utc::now().timestamp();
        let got = parse_cookie_expiry("SESSDATA=abc; bili_jct=yyy");
        // 无未来时间戳时回退到 now+30d（允许几秒误差）
        assert!(got >= now + 30 * 24 * 3600 - 5 && got <= now + 30 * 24 * 3600 + 5);
    }

    #[test]
    fn test_danmaku_p_m_fields() {
        // quarktv / 弹弹play 依赖 p（参数串）与 m（文本）
        // 关键：颜色必须在第 3 段（index 2），对齐原版 time,mode,color,...；
        // 否则客户端 isColorValue(第3段) 会把字号 25 误判成颜色（近黑）。
        let c = Comment {
            text: "测试弹幕".into(), time: 12.34, mode: 1, color: 0xffffff,
            ..Default::default()
        };
        let filled = with_danmaku_fields(vec![c], ConvertColor::Default);
        let p = filled[0].p.as_ref().unwrap();
        let parts: Vec<&str> = p.split(',').collect();
        assert_eq!(parts.len(), 8, "p 应为8字段, got {}", p);
        assert_eq!(parts[0], "12.3", "时间保留1位小数");
        assert_eq!(parts[1], "1");
        assert_eq!(parts[2], "16777215", "颜色必须在第3段（白色十进制）");
        assert_eq!(filled[0].m.as_deref(), Some("测试弹幕"));
        assert_eq!(filled[0].text, "测试弹幕", "原 text 字段保留兼容");
    }

    /// 模拟 ubox/quarktv 的 normalizeDanmakuParam：把第3段当颜色。
    /// 若服务端把字号 25 放第3段，客户端会得到 color=25（近黑）——本测试防回归。
    #[test]
    fn test_p_color_segment_client_interop() {
        let filled = with_danmaku_fields(
            vec![Comment { text: "x".into(), time: 1.0, mode: 1, color: 0xffffff, ..Default::default() }],
            ConvertColor::parse("white"),
        );
        let p = filled[0].p.as_ref().unwrap();
        let v: Vec<&str> = p.split(',').collect();
        // 客户端逻辑：isColorValue(v[2]) 为真 → color=v[2]，size 重置为 25
        let client_color = v[2].parse::<i64>().unwrap_or(-1);
        assert!((0..=0x00FFFFFF).contains(&client_color), "第3段必须是合法颜色值");
        assert_eq!(client_color, 0xFFFFFF, "客户端解析出的颜色必须是白色，不能是字号25");
    }

    #[test]
    fn test_convert_color_white_and_default() {
        let mk = || Comment {
            text: "深色弹幕".into(), time: 1.0, mode: 1, color: 0x000000,
            ..Default::default()
        };
        // white（默认）：强制白，且 p[2]（颜色段）同步为白
        let white = with_danmaku_fields(vec![mk()], ConvertColor::parse("white"));
        assert_eq!(white[0].color, 0xFFFFFF);
        assert_eq!(white[0].p.as_deref().unwrap().split(',').nth(2), Some("16777215"));
        // default：保留源站黑色
        let def = with_danmaku_fields(vec![mk()], ConvertColor::parse("default"));
        assert_eq!(def[0].color, 0x000000);
        assert_eq!(def[0].p.as_deref().unwrap().split(',').nth(2), Some("0"));
        // 未知值按 white 处理
        assert_eq!(ConvertColor::parse("color"), ConvertColor::White);
    }

    #[test]
    fn test_episode_id_fields_serialization() {
        // 客户端按驼峰 episodeId 取 id；确保输出含该字段且等于带 source 前缀的 episode_id
        let eps = vec![
            Episode { episode_id: "tencent:i0032qxbi2v".into(), episode_title: "第1集".into(), ..Default::default() },
            Episode { episode_id: "youku:abc$$$bilibili:1,2".into(), episode_title: "第2集".into(), ..Default::default() },
        ];
        let filled = with_episode_id_fields(eps);
        assert_eq!(filled[0].episode_id_camel.as_deref(), Some("tencent:i0032qxbi2v"));
        assert_eq!(filled[1].episode_id_camel.as_deref(), Some("youku:abc$$$bilibili:1,2"));
        // 序列化后 JSON 顶层应同时含 episode_id 与 episodeId
        let json = serde_json::to_value(&filled[0]).unwrap();
        assert_eq!(json.get("episode_id").and_then(|v| v.as_str()), Some("tencent:i0032qxbi2v"));
        assert_eq!(json.get("episodeId").and_then(|v| v.as_str()), Some("tencent:i0032qxbi2v"));
        // 未填充时 episodeId 缺省不输出
        let raw = Episode { episode_id: "x".into(), episode_title: "e".into(), ..Default::default() };
        let raw_json = serde_json::to_value(&raw).unwrap();
        assert!(raw_json.get("episodeId").is_none());
    }

    #[test]
    fn test_looks_like_anime_id() {
        assert!(looks_like_anime_id("tencent:mzc123"));
        assert!(looks_like_anime_id("youku:abc$$$bilibili:1,2"));
        assert!(!looks_like_anime_id("庆余年"));
        assert!(!looks_like_anime_id("永生之海"));
    }

    #[test]
    fn test_filter_by_episode_arg() {
        let eps = vec![
            Episode { episode_id: "t:1".into(), episode_title: "第1集".into(), ..Default::default() },
            Episode { episode_id: "t:2".into(), episode_title: "第2集".into(), ..Default::default() },
        ];
        let f = filter_by_episode_arg(eps.clone(), Some("2"));
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].episode_title, "第2集");
        // 非数字参数不过滤
        assert_eq!(filter_by_episode_arg(eps.clone(), Some("movie")).len(), 2);
        // 无参数不过滤
        assert_eq!(filter_by_episode_arg(eps, None).len(), 2);
    }

    #[test]
    fn test_decorated_title() {
        // 普通源：对齐原版「标题(年)【类型】from 平台」
        let a = Anime {
            anime_title: "庆余年 第二季".into(), year: Some(2024),
            type_description: Some("国产剧".into()), source: Some("tencent".into()),
            ..Default::default()
        };
        assert_eq!(decorated_title(&a), "庆余年 第二季(2024)【国产剧】from tencent");
        // 芒果源对外代号 imgo
        let m = Anime {
            anime_title: "狂飙".into(), year: Some(2023),
            type_description: Some("电视剧".into()), source: Some("mango".into()),
            ..Default::default()
        };
        assert_eq!(decorated_title(&m), "狂飙(2023)【电视剧】from imgo");
        // 合并源：from 用各源代号以 & 连接
        let mg = Anime {
            anime_id: "tencent:x$$$youku:y".into(), anime_title: "庆余年".into(),
            year: Some(2019), type_description: Some("多源合并".into()),
            source: Some("merge".into()), ..Default::default()
        };
        assert_eq!(decorated_title(&mg), "庆余年(2019)【多源合并】from tencent&youku");
        // 幂等：已含 from 不重复
        let dup = Anime { anime_title: "X(2020)【剧】from tencent".into(), source: Some("tencent".into()), ..Default::default() };
        assert_eq!(decorated_title(&dup), "X(2020)【剧】from tencent");
    }
}
