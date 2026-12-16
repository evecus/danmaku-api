//! 匹配/合并进阶规则——移植自 danmu_api 的三个 util：
//! - `offset-util.js`            → DANMU_OFFSET（弹幕时间偏移）
//! - `auto-match-mapping-util.js`→ AUTO_MATCH_MAPPING_TABLE（季/集级自动映射）
//! - `envs.js` + `merge-util.js` → CUSTOM_MERGE_RULES（自定义源配对/阻断/集数路由）
//!
//! 季度集数地图原版依赖 TMDB/bangumi-data 元数据，本实现用 CUSTOM_MERGE_RULES
//! 的 E 区间路由覆盖其核心用途（跨源集数错位对齐），不引入外部元数据依赖。

use crate::matcher::normalize_title_for_match;
use crate::models::Comment;
use regex::Regex;
use std::sync::OnceLock;

// ============================================================================
// 通用工具
// ============================================================================

/// S01 / E03 → i32（1 / 3）。大小写不敏感，必须整段匹配。
fn parse_seg(tag: &str) -> Option<i32> {
    let mut it = tag.chars();
    let p = it.next()?;
    if !matches!(p, 'S' | 's' | 'E' | 'e') {
        return None;
    }
    it.as_str().parse::<i32>().ok()
}

fn is_seg(tag: &str) -> bool {
    let t = tag.trim();
    t.len() >= 2 && matches!(t.chars().next(), Some('S' | 's' | 'E' | 'e')) && t[1..].chars().all(|c| c.is_ascii_digit())
}

// ============================================================================
// DANMU_OFFSET —— 弹幕时间偏移
// ============================================================================

/// 一条弹幕偏移规则（对齐 parseOffsetRules 返回结构）。
#[derive(Debug, Clone, PartialEq)]
pub struct OffsetRule {
    /// 归一化剧名 key
    pub anime: String,
    /// 季号（S01 → 1）
    pub season: Option<i32>,
    /// 集号（E03 → 3）
    pub episode: Option<i32>,
    /// 指定来源；None 表示无限定（配合 all 区分 @all 与无条件）
    pub sources: Option<Vec<String>>,
    /// @all / @* 通配来源
    pub all: bool,
    /// 偏移秒数（可负）
    pub offset: f64,
    /// 百分比模式：time * (duration+offset)/duration
    pub use_percent: bool,
    /// 原始规则文本（日志用）
    pub raw: String,
}

/// 解析 DANMU_OFFSET：剧名[/S季][/E集][@来源[&来源2]|all|*][%]:秒，逗号分隔。
pub fn parse_offset_rules(env: &str) -> Vec<OffsetRule> {
    if env.trim().is_empty() {
        return vec![];
    }
    let mut out = Vec::new();
    for entry in env.split(',') {
        let trimmed = entry.trim();
        // 用最后一个 ':' 切分路径与偏移（剧名可能含 ':'）
        let colon = match trimmed.rfind(':') {
            Some(c) => c,
            None => continue,
        };
        let raw_path = trimmed[..colon].trim();
        let offset_str = trimmed[colon + 1..].trim();
        let offset: f64 = match offset_str.parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        if raw_path.is_empty() {
            continue;
        }

        // 路径末尾 '%' → 百分比模式
        let (path, use_percent) = if let Some(p) = raw_path.strip_suffix('%') {
            (p.trim(), true)
        } else {
            (raw_path, false)
        };

        // 分离 @来源
        let (path_part, sources, all) = if let Some(at) = path.rfind('@') {
            let pp = path[..at].trim();
            let src_part = path[at + 1..].trim().to_lowercase();
            if src_part == "all" || src_part == "*" {
                (pp, None, true)
            } else {
                let srcs: Vec<String> = src_part.split('&').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
                if srcs.is_empty() {
                    continue;
                }
                (pp, Some(srcs), false)
            }
        } else {
            (path, None, false)
        };

        // 解析剧名[/S季][/E集]：'/' 段中以 S/E + 数字开头的是季/集，其余拼成剧名
        let mut title_parts: Vec<&str> = Vec::new();
        let mut season = None;
        let mut episode = None;
        for seg in path_part.split('/').map(|s| s.trim()).filter(|s| !s.is_empty()) {
            if season.is_none() && seg.len() >= 2 && matches!(seg.chars().next(), Some('S' | 's')) && seg[1..].chars().all(|c| c.is_ascii_digit()) {
                season = parse_seg(seg);
            } else if season.is_some() && episode.is_none() && seg.len() >= 2 && matches!(seg.chars().next(), Some('E' | 'e')) && seg[1..].chars().all(|c| c.is_ascii_digit()) {
                episode = parse_seg(seg);
            } else {
                title_parts.push(seg);
            }
        }
        let anime = title_parts.join(" ");
        if anime.is_empty() {
            continue;
        }

        out.push(OffsetRule {
            anime: normalize_title_for_match(&anime),
            season,
            episode,
            sources,
            all,
            offset,
            use_percent,
            raw: trimmed.to_string(),
        });
    }
    out
}

/// 偏移匹配上下文。
#[derive(Debug, Clone, Default)]
pub struct OffsetCtx<'a> {
    /// 剥除季号的基础剧名
    pub anime: &'a str,
    /// 剥去年份的完整剧名（保留季号），可为空
    pub full_title: &'a str,
    /// se season，如 "S01"
    pub season: Option<&'a str>,
    /// se episode，如 "E03"
    pub episode: Option<&'a str>,
    /// 来源 key（单源 tencent/youku…，合并源 a&b）
    pub source: Option<&'a str>,
}

fn ctx_source_keys(ctx: &OffsetCtx) -> Vec<String> {
    let mut keys = Vec::new();
    if let Some(src) = ctx.source {
        for s in src.split('&').map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()) {
            keys.push(s);
        }
    }
    keys
}

/// 查找匹配的偏移规则：集级 > 季级 > 剧级；同级来源特定 > all 通配 > 无限定。
pub fn resolve_offset_rule<'a>(rules: &'a [OffsetRule], ctx: &OffsetCtx) -> Option<&'a OffsetRule> {
    if rules.is_empty() || ctx.anime.is_empty() {
        return None;
    }
    let anime_key = normalize_title_for_match(ctx.anime);
    let full_key = if ctx.full_title.is_empty() { String::new() } else { normalize_title_for_match(ctx.full_title) };
    let season_no = ctx.season.and_then(parse_seg);
    let episode_no = ctx.episode.and_then(parse_seg);
    let src_keys = ctx_source_keys(ctx);

    // level: 0=集级 1=季级 2=剧级
    for level in 0..=2 {
        let mut specific: Option<&OffsetRule> = None;
        let mut all_match: Option<&OffsetRule> = None;
        let mut generic: Option<&OffsetRule> = None;

        for r in rules {
            // 剧名：基础名或完整名任一相等
            if r.anime != anime_key && r.anime != full_key {
                continue;
            }

            // 路径级别判定
            let lvl_ok = match level {
                0 => r.season.is_some() && r.episode.is_some() && r.season == season_no && r.episode == episode_no,
                1 => r.season.is_some() && r.episode.is_none() && r.season == season_no,
                _ => r.season.is_none() && r.episode.is_none(),
            };
            if !lvl_ok {
                continue;
            }

            // 来源优先级
            if let Some(ref srcs) = r.sources {
                if srcs.iter().any(|s| src_keys.contains(s)) {
                    specific = Some(r);
                }
            } else if r.all {
                all_match = Some(r);
            } else {
                generic = Some(r);
            }
        }

        if specific.is_some() {
            return specific;
        }
        if all_match.is_some() {
            return all_match;
        }
        if generic.is_some() {
            return generic;
        }
    }
    None
}

/// 应用时间偏移到弹幕（原地修改 Comment.time，单位秒）。
/// 百分比模式：time * (duration + offset) / duration；绝对模式：time + offset；均 clamp ≥ 0。
pub fn apply_offset(comments: &mut [Comment], offset: f64, use_percent: bool, duration: f64) {
    if offset == 0.0 || comments.is_empty() {
        return;
    }
    let fallback = if duration > 0.0 {
        duration
    } else {
        comments.last().map(|c| c.time).unwrap_or(0.0)
    };
    let scale = if use_percent && fallback > 0.0 {
        Some((fallback + offset) / fallback)
    } else {
        None
    };
    for c in comments.iter_mut() {
        let v = match scale {
            Some(s) => ((c.time * s).max(0.0) * 100.0).round() / 100.0,
            None => (c.time + offset).max(0.0),
        };
        c.time = v;
    }
}

// ============================================================================
// AUTO_MATCH_MAPPING_TABLE —— 季/集级自动映射
// ============================================================================

/// 自动映射解析结果。
#[derive(Debug, Clone, PartialEq)]
pub struct AutoMatchRule {
    pub source_title_key: String,
    pub source_season: i32,
    pub source_start: i32,
    pub source_end: Option<i32>,
    pub target_title: String,
    pub target_season: i32,
    pub target_start: i32,
    pub target_platform: Option<String>,
    pub bounded: bool,
    pub order: usize,
}

/// 解析 "剧名 S季E集[~E集] -> 目标剧名 S季E集[~E集] [@平台]"，分号分隔。
pub fn parse_auto_match_rules(env: &str) -> Vec<AutoMatchRule> {
    if env.trim().is_empty() {
        return vec![];
    }
    static EP_RE: OnceLock<Regex> = OnceLock::new();
    let re = EP_RE.get_or_init(|| {
        Regex::new(r"(?i)^(.*?)\s+S(\d+)E(\d+)(?:~E?(\d+))?\s*$").unwrap()
    });
    static PLAT_RE: OnceLock<Regex> = OnceLock::new();
    let plat_re = PLAT_RE.get_or_init(|| Regex::new(r"(?i)\s+@([\w-]+)\s*$").unwrap());

    let mut out = Vec::new();
    for (order, raw) in env.split(';').enumerate() {
        let text = raw.trim();
        if text.is_empty() {
            continue;
        }
        // 唯一 ->
        let arrow = match text.find("->") {
            Some(a) if !text[a + 2..].contains("->") => a,
            _ => continue,
        };
        let left = text[..arrow].trim();
        let right = text[arrow + 2..].trim();

        let parse_side = |s: &str, allow_zero: bool, allow_plat: bool| -> Option<(String, i32, i32, Option<i32>, String)> {
            let mut txt = s.to_string();
            let mut platform = String::new();
            if allow_plat {
                if let Some(c) = plat_re.captures(&txt) {
                    platform = c.get(1)?.as_str().to_lowercase();
                    txt = txt[..c.get(0)?.start()].trim().to_string();
                }
            }
            let caps = re.captures(&txt)?;
            let title = caps.get(1)?.as_str().trim().to_string();
            let season: i32 = caps.get(2)?.as_str().parse().ok()?;
            let start: i32 = caps.get(3)?.as_str().parse().ok()?;
            let end: Option<i32> = caps.get(4).and_then(|m| m.as_str().parse().ok());
            if title.is_empty() || season < if allow_zero { 0 } else { 1 } || start < 1 {
                return None;
            }
            if let Some(e) = end {
                if e < start {
                    return None;
                }
            }
            Some((title, season, start, end, platform))
        };

        let (src_title, src_season, src_start, src_end, _) = match parse_side(left, true, false) {
            Some(v) => v,
            None => continue,
        };
        let (tgt_raw, tgt_season, tgt_start, tgt_end, platform) = match parse_side(right, false, true) {
            Some(v) => v,
            None => continue,
        };
        // 范围必须两侧同时声明且长度一致
        if (src_end.is_some()) != (tgt_end.is_some()) {
            continue;
        }
        if let (Some(se), Some(te)) = (src_end, tgt_end) {
            if se - src_start != te - tgt_start {
                continue;
            }
        }

        // 目标标题去年份与【类型】
        let tgt_year_re = Regex::new(r"[（(](?:19|20)\d{2}[)）]").unwrap();
        let tgt_type_re = Regex::new(r"【[^】]*】").unwrap();
        let target_title = tgt_type_re.replace_all(&tgt_year_re.replace_all(&tgt_raw, ""), "").trim().to_string();
        if target_title.is_empty() {
            continue;
        }

        out.push(AutoMatchRule {
            source_title_key: normalize_title_for_match(&src_title),
            source_season: src_season,
            source_start: src_start,
            source_end: src_end,
            target_title,
            target_season: tgt_season,
            target_start: tgt_start,
            target_platform: if platform.is_empty() { None } else { Some(platform) },
            bounded: src_end.is_some(),
            order,
        });
    }
    out
}

/// 自动映射匹配结果。
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedAutoMatch {
    pub target_title: String,
    pub target_season: i32,
    pub target_episode: i32,
    pub target_platform: Option<String>,
}

/// 按剧名+季+集查映射；开放规则取起点最大（最具体），有界规则优先，最后按声明顺序。
pub fn resolve_auto_match(rules: &[AutoMatchRule], title: &str, season: i32, episode: i32) -> Option<ResolvedAutoMatch> {
    let key = normalize_title_for_match(title);
    let mut matches: Vec<&AutoMatchRule> = rules
        .iter()
        .filter(|r| {
            r.source_title_key == key
                && r.source_season == season
                && episode >= r.source_start
                && r.source_end.map_or(true, |e| episode <= e)
        })
        .collect();
    if matches.is_empty() {
        return None;
    }
    matches.sort_by(|a, b| {
        // 有界优先
        b.bounded.cmp(&a.bounded)
            // 开放规则：起点大者优先（更具体的转场点）
            .then_with(|| {
                if !a.bounded && !b.bounded {
                    b.source_start.cmp(&a.source_start)
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            // 声明顺序兜底
            .then_with(|| a.order.cmp(&b.order))
    });
    let r = matches[0];
    Some(ResolvedAutoMatch {
        target_title: r.target_title.clone(),
        target_season: r.target_season,
        target_episode: r.target_start + episode - r.source_start,
        target_platform: r.target_platform.clone(),
    })
}

// ============================================================================
// CUSTOM_MERGE_RULES —— 自定义源配对/阻断/集数路由
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeAction {
    Merge,
    Block,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MergeEntity {
    pub title_key: String,
    pub season: Option<i32>,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MergeRoute {
    pub sec_start: i32,
    pub sec_end: i32,
    pub prim_start: i32,
    pub prim_end: i32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CustomMergeRule {
    pub action: MergeAction,
    pub secondary: MergeEntity,
    pub primary: MergeEntity,
    pub routes: Vec<MergeRoute>,
}

/// 解析 CUSTOM_MERGE_RULES：
///   合并：副源[/S季]@来源 -> 主源[/S季]@来源 | E起~E终>E起~E终[,…]
///   阻断：副源[/S季]@来源 × 主源[/S季]@来源
/// 分号分隔。
pub fn parse_custom_merge_rules(env: &str) -> Vec<CustomMergeRule> {
    if env.trim().is_empty() {
        return vec![];
    }
    static ENTITY_RE: OnceLock<Regex> = OnceLock::new();
    let entity_re = ENTITY_RE.get_or_init(|| Regex::new(r"(?i)^(.+?)(?:/S(\d+))?@([\w&]+)$").unwrap());
    static ROUTE_RE: OnceLock<Regex> = OnceLock::new();
    let route_re = ROUTE_RE.get_or_init(|| Regex::new(r"(?i)^E(\d+)(?:~E(\d+))?>E(\d+)(?:~E(\d+))?$").unwrap());

    let parse_entity = |s: &str| -> Option<MergeEntity> {
        let caps = entity_re.captures(s)?;
        Some(MergeEntity {
            title_key: normalize_title_for_match(caps.get(1)?.as_str().trim()),
            season: caps.get(2).and_then(|m| m.as_str().parse().ok()),
            source: caps.get(3)?.as_str().to_lowercase(),
        })
    };

    let mut out = Vec::new();
    for r in env.split(';') {
        let text = r.trim();
        if text.is_empty() {
            continue;
        }
        let mut it = text.splitn(2, '|');
        let entities = it.next().unwrap_or("").trim();
        let routes_str = it.next().unwrap_or("").trim();

        let (action, sec_str, prim_str) = if let Some(pos) = entities.find("->") {
            (MergeAction::Merge, entities[..pos].trim(), entities[pos + 2..].trim())
        } else if let Some(pos) = entities.find('×') {
            (MergeAction::Block, entities[..pos].trim(), entities[pos + '×'.len_utf8()..].trim())
        } else {
            continue;
        };
        let secondary = match parse_entity(sec_str) {
            Some(v) => v,
            None => continue,
        };
        let primary = match parse_entity(prim_str) {
            Some(v) => v,
            None => continue,
        };

        let mut routes = Vec::new();
        if action == MergeAction::Merge && !routes_str.is_empty() {
            for rp in routes_str.split(',') {
                if let Some(c) = route_re.captures(rp.trim()) {
                    let a: i32 = match c.get(1).and_then(|m| m.as_str().parse().ok()) {
                        Some(v) => v,
                        None => continue,
                    };
                    let b: i32 = c.get(2).and_then(|m| m.as_str().parse().ok()).unwrap_or(a);
                    let cstart: i32 = match c.get(3).and_then(|m| m.as_str().parse().ok()) {
                        Some(v) => v,
                        None => continue,
                    };
                    let cend: i32 = c.get(4).and_then(|m| m.as_str().parse().ok()).unwrap_or(cstart);
                    routes.push(MergeRoute {
                        sec_start: a,
                        sec_end: b,
                        prim_start: cstart,
                        prim_end: cend,
                    });
                }
            }
        }
        out.push(CustomMergeRule {
            action,
            secondary,
            primary,
            routes,
        });
    }
    out
}

fn source_match(rule_src: &str, actual_src: &str) -> bool {
    // 实际来源可能是 a&b 拼接（合并源），rule 也可能写 a&b；任一重合即命中
    rule_src.split('&').any(|r| {
        let r = r.trim().to_lowercase();
        actual_src.split('&').any(|a| a.trim().eq_ignore_ascii_case(&r))
    })
}

/// 查找命中"副源→主源"的自定义规则（严格剧名 + 季号 + 来源匹配）。
pub fn find_custom_rule<'a>(
    rules: &'a [CustomMergeRule],
    primary_title: &str,
    primary_season: Option<i32>,
    primary_source: &str,
    secondary_title: &str,
    secondary_season: Option<i32>,
    secondary_source: &str,
) -> Option<&'a CustomMergeRule> {
    let pk = normalize_title_for_match(primary_title);
    let sk = normalize_title_for_match(secondary_title);
    for r in rules {
        if !source_match(&r.primary.source, primary_source) || !source_match(&r.secondary.source, secondary_source) {
            continue;
        }
        if r.primary.title_key != pk || r.secondary.title_key != sk {
            continue;
        }
        if let Some(s) = r.primary.season {
            if s != primary_season.unwrap_or(1) {
                continue;
            }
        }
        if let Some(s) = r.secondary.season {
            if s != secondary_season.unwrap_or(1) {
                continue;
            }
        }
        return Some(r);
    }
    None
}

/// 用路由的 E 区间映射，把副源集号转成主源集号；无命中返回原值。
pub fn route_episode(rule: &CustomMergeRule, sec_ep: i32) -> i32 {
    for rt in &rule.routes {
        if sec_ep >= rt.sec_start && sec_ep <= rt.sec_end {
            // 区间跨度对等时用相对偏移，否则按起点对齐
            return rt.prim_start + (sec_ep - rt.sec_start);
        }
    }
    sec_ep
}

/// 判断副源→主源是否被自定义规则阻断。
pub fn is_blocked(
    rules: &[CustomMergeRule],
    primary_title: &str,
    primary_source: &str,
    secondary_title: &str,
    secondary_source: &str,
) -> bool {
    rules.iter().any(|r| {
        r.action == MergeAction::Block
            && source_match(&r.primary.source, primary_source)
            && source_match(&r.secondary.source, secondary_source)
            && r.primary.title_key == normalize_title_for_match(primary_title)
            && r.secondary.title_key == normalize_title_for_match(secondary_title)
    })
}

// ============================================================================
// 单元测试
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn comment(t: f64) -> Comment {
        Comment {
            cid: None,
            text: "x".into(),
            time: t,
            mode: 1,
            color: 0xffffff,
            user_id: None,
            like: None,
            source: None,
            p: None,
            m: None,
        }
    }

    #[test]
    fn test_parse_offset_rules() {
        let rules = parse_offset_rules("钢铁侠2@bilibili%:270,重器/S02/E03@tencent:33,庆余年:10,foo@all:-5");
        assert_eq!(rules.len(), 4);
        assert_eq!(rules[0].anime, "钢铁侠2");
        assert!(rules[0].use_percent);
        assert_eq!(rules[0].offset, 270.0);
        assert_eq!(rules[1].season, Some(2));
        assert_eq!(rules[1].episode, Some(3));
        assert_eq!(rules[1].sources, Some(vec!["tencent".into()]));
        assert_eq!(rules[2].season, None);
        assert_eq!(rules[2].offset, 10.0);
        assert!(rules[3].all);
        assert_eq!(rules[3].offset, -5.0);
    }

    #[test]
    fn test_resolve_offset_priority() {
        let rules = parse_offset_rules("测试:1,测试/S01:2,测试/S01/E03:3,测试/S01/E03@bilibili:4");
        // 集级 + 来源特定
        let ctx = OffsetCtx {
            anime: "测试",
            full_title: "测试",
            season: Some("S01"),
            episode: Some("E03"),
            source: Some("bilibili"),
        };
        assert_eq!(resolve_offset_rule(&rules, &ctx).unwrap().offset, 4.0);
        // 集级 + 通配（无来源特定）
        let ctx2 = OffsetCtx { source: Some("youku"), ..ctx.clone() };
        assert_eq!(resolve_offset_rule(&rules, &ctx2).unwrap().offset, 3.0);
        // 季级
        let ctx3 = OffsetCtx { episode: None, source: Some("youku"), ..ctx.clone() };
        assert_eq!(resolve_offset_rule(&rules, &ctx3).unwrap().offset, 2.0);
        // 剧级
        let ctx4 = OffsetCtx { season: None, episode: None, source: None, ..ctx.clone() };
        assert_eq!(resolve_offset_rule(&rules, &ctx4).unwrap().offset, 1.0);
    }

    #[test]
    fn test_apply_offset() {
        let mut cs = vec![comment(10.0), comment(20.0)];
        apply_offset(&mut cs, 5.0, false, 0.0);
        assert_eq!(cs[0].time, 15.0);
        assert_eq!(cs[1].time, 25.0);
        // 负值 clamp
        let mut cs2 = vec![comment(2.0)];
        apply_offset(&mut cs2, -10.0, false, 0.0);
        assert_eq!(cs2[0].time, 0.0);
        // 百分比：duration=100, offset=10 → scale 1.1
        let mut cs3 = vec![comment(10.0), comment(100.0)];
        apply_offset(&mut cs3, 10.0, true, 100.0);
        assert_eq!(cs3[0].time, 11.0);
        assert_eq!(cs3[1].time, 110.0);
    }

    #[test]
    fn test_parse_auto_match_rules() {
        let rules = parse_auto_match_rules("永生 S05E02 -> 永生 S01E58;海贼王 S02E01~E02 -> 航海王(1999)【动漫】 S01E62~E63;灵笼 S00E01 -> 灵笼 S01E07 @qiyi");
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0].source_title_key, "永生");
        assert_eq!(rules[0].source_season, 5);
        assert_eq!(rules[0].source_start, 2);
        assert_eq!(rules[1].bounded, true);
        assert_eq!(rules[1].target_title, "航海王");
        assert_eq!(rules[2].source_season, 0);
        assert_eq!(rules[2].target_platform.as_deref(), Some("qiyi"));
    }

    #[test]
    fn test_resolve_auto_match() {
        let rules = parse_auto_match_rules("永生 S05E02 -> 永生 S01E58;永生 S05E02~E04 -> 永生 S01E58~E60");
        // 开放规则起点相同，有界规则优先（E03 落在有界区间）
        let r = resolve_auto_match(&rules, "永生", 5, 3).unwrap();
        assert_eq!(r.target_episode, 59);
        // 越界后走开放规则
        let r2 = resolve_auto_match(&rules, "永生", 5, 10).unwrap();
        assert_eq!(r2.target_episode, 66);
        assert!(resolve_auto_match(&rules, "别的剧", 5, 3).is_none());
    }

    #[test]
    fn test_parse_custom_merge_rules() {
        let rules = parse_custom_merge_rules(
            "天气之子@bilibili -> 天气之子@tencent;我推的孩子/S01@youku -> 我推的孩子/S03@tencent | E25~E35>E25~E35;辉夜@bilibili × 辉夜 OVA@tencent"
        );
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0].action, MergeAction::Merge);
        assert_eq!(rules[1].routes.len(), 1);
        assert_eq!(rules[1].routes[0].sec_start, 25);
        assert_eq!(rules[1].routes[0].prim_start, 25);
        assert_eq!(rules[2].action, MergeAction::Block);
    }

    #[test]
    fn test_find_custom_rule_and_route() {
        let rules = parse_custom_merge_rules("我推的孩子/S01@youku -> 我推的孩子/S03@tencent | E25~E35>E25~E35");
        let r = find_custom_rule(&rules, "我推的孩子", Some(3), "tencent", "我推的孩子", Some(1), "youku").unwrap();
        assert_eq!(r.action, MergeAction::Merge);
        assert_eq!(route_episode(r, 25), 25);
        assert_eq!(route_episode(r, 30), 30);
        assert_eq!(route_episode(r, 40), 40); // 区间外原值
        // 季号不符不命中
        assert!(find_custom_rule(&rules, "我推的孩子", Some(2), "tencent", "我推的孩子", Some(1), "youku").is_none());
    }

    #[test]
    fn test_is_blocked() {
        let rules = parse_custom_merge_rules("辉夜@bilibili × 辉夜@tencent");
        assert!(is_blocked(&rules, "辉夜", "tencent", "辉夜", "bilibili"));
        assert!(!is_blocked(&rules, "辉夜", "tencent", "辉夜", "youku"));
    }
}
