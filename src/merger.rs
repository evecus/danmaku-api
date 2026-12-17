//! 多源弹幕合并模块——移植自 danmu_api 的 merge-util.js / danmu-util.js 核心算法。
//!
//! 核心能力：
//! - `$$$` 分隔的多源 ID 拆分（与原版 MERGE_DELIMITER 一致）
//! - 跨源时间轴对齐：以弹幕最多的源为基准，按弹幕文本匹配投票计算全局偏移，
//!   解决不同平台片头长短不一导致的整体时间错位（原版以 dandan 为基准，这里泛化）
//! - 弹幕合并去重：按时间点（10ms 容差）聚类，同文本合并显示 `X N`，
//!   来源标签用 `＆` 连接，like 累加，保留最早时间
//! - 集号对齐：从分集标题提取第 N 集，把不同源的同集对齐为一条合并分集

use crate::models::{Anime, Comment, Episode};
use regex::Regex;
use std::collections::HashMap;
use std::sync::OnceLock;

/// 与原版一致的合并分隔符
pub const MERGE_DELIMITER: &str = "$$$";

/// 来源 key → 展示标签（对齐原版 platformKey）
pub fn source_label(source: &str) -> &'static str {
    match source {
        "tencent" => "腾讯",
        "youku" => "优酷",
        "iqiyi" => "爱奇艺",
        "mango" => "芒果TV",
        "bilibili" => "B站",
        "migu" => "咪咕",
        "sohu" => "搜狐",
        "leshi" => "乐视",
        "xigua" => "西瓜",
        _ => "未知",
    }
}

/// 拆分 `$$$` 多源 ID 为 [(source, real_id)]；单源返回空。
pub fn split_merge_id(id: &str) -> Vec<(String, String)> {
    if !id.contains(MERGE_DELIMITER) {
        return vec![];
    }
    id.split(MERGE_DELIMITER)
        .filter_map(|part| {
            let part = part.trim();
            if part.is_empty() {
                return None;
            }
            if let Some(pos) = part.find(':') {
                Some((part[..pos].to_string(), part[pos + 1..].to_string()))
            } else {
                // 无来源前缀，默认按 tencent（与原版 split_source_id 一致）
                Some(("tencent".to_string(), part.to_string()))
            }
        })
        .collect()
}

/// 判断是否为多源合并 ID
pub fn is_merge_id(id: &str) -> bool {
    id.contains(MERGE_DELIMITER)
}

/// 弹幕文本标准化：移除标点、括号、空白并转小写（移植 normalizeText）。
/// 用于跨源弹幕匹配与去重。
pub fn normalize_danmu_text(text: &str) -> String {
    static PUNCT_RE: OnceLock<Regex> = OnceLock::new();
    let re = PUNCT_RE.get_or_init(|| {
        Regex::new(r#"[\s.,!?"'(){}\[\]<>;:，。！？、“”‘’（）【】《》；：~～]"#).unwrap()
    });
    re.replace_all(text, "").to_lowercase()
}

/// 从分集标题提取集号（第N集 / 第N话 / EP N / 纯数字开头），提取失败返回 None。
pub fn extract_episode_no(title: &str) -> Option<i32> {
    static EP_RE: OnceLock<Regex> = OnceLock::new();
    let re = EP_RE.get_or_init(|| {
        Regex::new(r"(?i)(?:第\s*(\d+)\s*[集话期回篇部]|EP(?:ISODE)?\s*[:.]?\s*(\d+)|(\d+)\s*[集话期])").unwrap()
    });
    if let Some(caps) = re.captures(title) {
        for i in 1..=3 {
            if let Some(m) = caps.get(i) {
                if let Ok(n) = m.as_str().parse::<i32>() {
                    return Some(n);
                }
            }
        }
    }
    // 兜底：标题开头纯数字
    let t = title.trim_start();
    let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
    if !digits.is_empty() {
        return digits.parse().ok();
    }
    None
}

/// 跨源时间轴对齐。
///
/// 以弹幕数量最多的源为基准（原版以 dandan 为基准，这里泛化到任意源），
/// 构建「基准弹幕文本 → 最早时间」映射；对每个其他源，统计相同文本弹幕的时间差
/// 作为偏移投票，取得票最多的偏移。仅当匹配率与集中度达标、且偏移超过阈值时应用，
/// 防止误对齐。返回应用了对齐的源数量。
pub fn align_timelines(
    lists: &mut [Vec<Comment>],
    min_match_ratio: f64,
    offset_threshold: f64,
) -> usize {
    if lists.len() < 2 {
        return 0;
    }
    // 基准 = 弹幕最多的源（长度相同时取靠前的，即主源优先）
    let mut base_idx = 0usize;
    for i in 1..lists.len() {
        if lists[i].len() > lists[base_idx].len() {
            base_idx = i;
        }
    }
    if lists[base_idx].is_empty() {
        return 0;
    }
    let base_total = lists[base_idx].len();

    // 基准文本 → 最早时间
    let mut base_map: HashMap<String, f64> = HashMap::with_capacity(base_total);
    for d in &lists[base_idx] {
        let text = normalize_danmu_text(&d.text);
        if text.is_empty() {
            continue;
        }
        base_map
            .entry(text)
            .and_modify(|t| {
                if d.time < *t {
                    *t = d.time;
                }
            })
            .or_insert(d.time);
    }

    let mut aligned = 0usize;
    for idx in 0..lists.len() {
        if idx == base_idx || lists[idx].is_empty() {
            continue;
        }
        let mut offset_counts: HashMap<i64, usize> = HashMap::new();
        let mut match_count = 0usize;
        let parsed: Vec<(f64, String)> = lists[idx]
            .iter()
            .map(|d| (d.time, normalize_danmu_text(&d.text)))
            .collect();
        for (time, text) in &parsed {
            if !text.is_empty() {
                if let Some(&bt) = base_map.get(text) {
                    match_count += 1;
                    let offset = ((time - bt).round()) as i64;
                    *offset_counts.entry(offset).or_insert(0) += 1;
                }
            }
        }
        let min_count = base_total.min(lists[idx].len());
        if min_count == 0 || match_count == 0 {
            continue;
        }
        let (best_offset, max_count) = offset_counts
            .iter()
            .max_by_key(|(_, c)| **c)
            .map(|(o, c)| (*o, *c))
            .unwrap_or((0, 0));
        let effective_ratio = max_count as f64 / min_count as f64;
        let consensus_ratio = max_count as f64 / match_count as f64;
        let match_ratio = match_count as f64 / min_count as f64;

        // 阈值判定：匹配率、有效率、集中度都要达标（移植原版防误对齐策略，
        // 但 min_match_ratio 放宽到可配置值，因为这里没有 dandan 标准源，跨真实平台文本重合率低）
        if match_ratio < min_match_ratio || effective_ratio < 0.03 || consensus_ratio < 0.15 {
            tracing::debug!(
                "[merge][align] 源{} 匹配率或集中度过低 (匹配{:.1}% 有效{:.1}% 集中{:.1}%)，跳过",
                idx,
                match_ratio * 100.0,
                effective_ratio * 100.0,
                consensus_ratio * 100.0
            );
            continue;
        }
        if (best_offset as f64).abs() < offset_threshold {
            continue;
        }
        tracing::debug!(
            "[merge][align] 源{} 应用偏移 {}s (获 {} 票 / 匹配 {} 条)",
            idx,
            best_offset,
            max_count,
            match_count
        );
        for d in &mut lists[idx] {
            d.time = (d.time - best_offset as f64).max(0.0);
        }
        aligned += 1;
    }
    aligned
}

/// 弹幕合并去重（移植 groupDanmusByMinute）。
///
/// 输入：每组的 (来源key, 弹幕列表) 与分组分钟数 `group_minute`。
/// - `group_minute > 0`：按 `floor(time / (n*60))` 分钟桶分组（原版 GROUP_MINUTE 默认 1）
/// - `group_minute == 0`：相邻 10ms 内归为同一时间点（精确去重）
/// 同一分组内按标准化文本聚合：
/// - 同文本多条合并，来源标签集合用 `＆` 连接
/// - 显示计数 = round(合并数 / 独立来源数)，>1 时文本追加 `X N`（窄空格）
/// - like 累加，时间取最早，mode/color 取组内第一条
pub fn merge_comment_lists(groups: Vec<(String, Vec<Comment>)>, group_minute: u64) -> Vec<Comment> {
    // 打平：给每条弹幕附上来源
    #[derive(Clone)]
    struct Tagged {
        comment: Comment,
        source: String,
        norm_text: String,
    }
    let mut all: Vec<Tagged> = Vec::new();
    for (source, list) in groups {
        for c in list {
            let norm_text = normalize_danmu_text(&c.text);
            all.push(Tagged {
                comment: c,
                source: source.clone(),
                norm_text,
            });
        }
    }
    if all.is_empty() {
        return vec![];
    }
    // 按时间升序（稳定：同源内保持原顺序）
    all.sort_by(|a, b| a.comment.time.partial_cmp(&b.comment.time).unwrap_or(std::cmp::Ordering::Equal));

    // 时间点聚类：
    // - group_minute>0：按分钟桶 floor(time/(n*60))（原版 GROUP_MINUTE 分支）
    // - group_minute==0：相邻 10ms 内归为同一点（原版 buildTimePointKeys 分支）
    const TOLERANCE_MS: i64 = 10;
    let mut point_keys: Vec<usize> = Vec::with_capacity(all.len());
    if group_minute > 0 {
        let bucket = (group_minute * 60) as f64;
        for item in &all {
            point_keys.push((item.comment.time / bucket).floor() as usize);
        }
    } else {
        let mut point_index = 0usize;
        let mut prev_ms: Option<i64> = None;
        for item in &all {
            let ms = (item.comment.time * 1000.0).round() as i64;
            if prev_ms.is_none() || ms - prev_ms.unwrap() > TOLERANCE_MS {
                point_index += 1;
            }
            prev_ms = Some(ms);
            point_keys.push(point_index);
        }
    }

    // 按 (时间点, 标准化文本) 分组
    struct Agg {
        first: Comment,
        count: usize,
        like_sum: i64,
        sources: Vec<String>,
    }
    let mut grouped: HashMap<(usize, String), Agg> = HashMap::new();
    // 用插入顺序保持输出稳定
    let mut order: Vec<(usize, String)> = Vec::new();
    for (i, item) in all.iter().enumerate() {
        if item.norm_text.is_empty() {
            continue;
        }
        let key = (point_keys[i], item.norm_text.clone());
        if let Some(agg) = grouped.get_mut(&key) {
            agg.count += 1;
            agg.like_sum += item.comment.like.unwrap_or(0);
            if !agg.sources.contains(&item.source) {
                agg.sources.push(item.source.clone());
            }
            if item.comment.time < agg.first.time {
                agg.first.time = item.comment.time;
            }
        } else {
            let mut agg = Agg {
                first: item.comment.clone(),
                count: 1,
                like_sum: item.comment.like.unwrap_or(0),
                sources: vec![item.source.clone()],
            };
            agg.first.like = None; // like 在下面统一处理
            grouped.insert(key.clone(), agg);
            order.push(key);
        }
    }

    let mut result: Vec<Comment> = Vec::with_capacity(order.len());
    for key in order {
        let agg = grouped.remove(&key).unwrap();
        let source_union = agg.sources.join("＆");
        // 显示计数：round(count / 独立来源数)，最少 1
        let src_n = agg.sources.len().max(1);
        let display = ((agg.count as f64 / src_n as f64).round() as i64).max(1);
        let mut comment = agg.first;
        // 来源标签写入 cid 前缀不可行，改用 text 后缀的 [来源] 需兼容播放器；
        // 这里把来源标签附加到文本末尾的方括号中（与 danmu_api 的 p[3] 语义对齐）。
        if display > 1 {
            comment.text = format!("{}\u{200A}X\u{200A}{}", comment.text, display);
        }
        // 多源来源标签：仅当来源>1 时附加，避免污染单源输出
        if agg.sources.len() > 1 {
            comment.text = format!("{}[{}]", comment.text, source_union);
        }
        comment.like = if agg.like_sum > 0 { Some(agg.like_sum) } else { None };
        result.push(comment);
    }
    // 最终按时间升序
    result.sort_by(|a, b| a.time.partial_cmp(&b.time).unwrap_or(std::cmp::Ordering::Equal));
    result
}

/// 无去重的简单多路合并（仅按时间排序），用于不需要去重时。
pub fn merge_concat(groups: Vec<Vec<Comment>>) -> Vec<Comment> {
    let mut all: Vec<Comment> = groups.into_iter().flatten().collect();
    all.sort_by(|a, b| a.time.partial_cmp(&b.time).unwrap_or(std::cmp::Ordering::Equal));
    all
}

/// 按集号对齐多路分集，生成合并分集列表。
///
/// 以第一路（主源）的分集顺序为基准，其余各源按集号（从标题提取）对齐：
/// - 集号相同的多源分集合并为一条，episode_id 用 `$$$` 拼接 `source:realId`
/// - 主源分集中没有对应集号的副源集，作为 orphan 追加
/// - 提取不到集号的分集按索引位置兜底对齐
pub fn merge_episode_lists(groups: Vec<(String, Vec<Episode>)>) -> Vec<Episode> {
    merge_episode_lists_remapped(groups, &HashMap::new())
}

/// 带集数重映射的分集合并。
/// `remap` 的 key 为来源，value 为 (副源集号 -> 主源集号)，来自 CUSTOM_MERGE_RULES 的 E 区间路由。
/// 副源分集在对齐前先按映射转换集号，解决跨源集数错位。
pub fn merge_episode_lists_remapped(
    groups: Vec<(String, Vec<Episode>)>,
    remap: &HashMap<String, HashMap<i32, i32>>,
) -> Vec<Episode> {
    if groups.is_empty() {
        return vec![];
    }
    if groups.len() == 1 {
        return groups.into_iter().next().unwrap().1;
    }

    let mut result: Vec<Episode> = Vec::new();
    let (primary_source, primary_eps) = &groups[0];

    // 副源：source -> (集号 -> 索引列表) 与 未带集号的队列索引
    let mut secondary_maps: Vec<(&String, &Vec<Episode>, HashMap<i32, Vec<usize>>)> = Vec::new();
    for (source, eps) in &groups[1..] {
        let mut map: HashMap<i32, Vec<usize>> = HashMap::new();
        let src_remap = remap.get(source.as_str());
        for (i, e) in eps.iter().enumerate() {
            if let Some(n) = extract_episode_no(&e.episode_title) {
                // 应用该来源的集数重映射；无映射则取原集号
                let mapped = src_remap.and_then(|m| m.get(&n)).copied().unwrap_or(n);
                map.entry(mapped).or_default().push(i);
            }
        }
        secondary_maps.push((source, eps, map));
    }

    let mut used: Vec<Vec<bool>> = secondary_maps
        .iter()
        .map(|(_, eps, _)| vec![false; eps.len()])
        .collect();

    for (i, pep) in primary_eps.iter().enumerate() {
        let p_no = extract_episode_no(&pep.episode_title).unwrap_or(i as i32 + 1);
        let mut parts: Vec<String> = vec![format!("{}:{}", primary_source, pep.episode_id)];
        let mut any = false;
        for (si, (source, eps, map)) in secondary_maps.iter().enumerate() {
            let pick = map
                .get(&p_no)
                .and_then(|idxs| idxs.iter().copied().find(|&j| !used[si][j]));
            if let Some(j) = pick {
                used[si][j] = true;
                parts.push(format!("{}:{}", source, eps[j].episode_id));
                any = true;
            }
        }
        let mut ep = pep.clone();
        ep.source = Some("merge".into());
        ep.id = Some(pep.episode_id.clone());
        if any {
            ep.episode_id = parts.join(MERGE_DELIMITER);
        }
        result.push(ep);
    }

    // 副源中未被对齐的孤儿集，按原顺序追加为单源条目
    for (si, (_source, eps, _)) in secondary_maps.iter().enumerate() {
        for (j, e) in eps.iter().enumerate() {
            if !used[si][j] {
                result.push(e.clone());
            }
        }
    }
    result
}

/// 搜索结果合并：把标题标准化后相同、来自不同源的 Anime 合并成一条合并条目。
///
/// 返回 (合并条目列表, 被合并消耗的原 anime_id 集合)。合并条目 anime_id 为
/// `source1:id1$$$source2:id2...`，source 标记为 "merge"，放在列表最前。
pub fn merge_search_animes(animes: &[Anime]) -> (Vec<Anime>, std::collections::HashSet<String>) {
    use crate::matcher::normalize_title_for_match;

    let mut groups: Vec<(String, Vec<Anime>)> = Vec::new();
    let mut key_idx: HashMap<String, usize> = HashMap::new();
    for a in animes {
        let key = normalize_title_for_match(&a.anime_title);
        if let Some(&i) = key_idx.get(&key) {
            groups[i].1.push(a.clone());
        } else {
            key_idx.insert(key.clone(), groups.len());
            groups.push((key, vec![a.clone()]));
        }
    }

    let mut merged = Vec::new();
    let mut consumed = std::collections::HashSet::new();
    for (_key, group) in groups {
        // 统计不同来源
        let mut sources: Vec<String> = Vec::new();
        for a in &group {
            let s = a.source.clone().unwrap_or_default();
            if !s.is_empty() && !sources.contains(&s) {
                sources.push(s);
            }
        }
        if sources.len() < 2 {
            continue; // 单源不合并
        }
        // 以第一条为元数据基准
        let base = &group[0];
        let parts: Vec<String> = group
            .iter()
            .map(|a| format!("{}:{}", a.source.clone().unwrap_or_default(), a.anime_id))
            .collect();
        let mut anime = base.clone();
        anime.anime_id = parts.join(MERGE_DELIMITER);
        anime.source = Some("merge".into());
        anime.type_description = Some(format!(
            "多源合并({})",
            sources.iter().map(|s| source_label(s)).collect::<Vec<_>>().join("+")
        ));
        for a in &group {
            consumed.insert(a.anime_id.clone());
        }
        merged.push(anime);
    }
    (merged, consumed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_split_merge_id() {
        let parts = split_merge_id("tencent:abc$$$youku:def$$$iqiyi:ghi");
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0], ("tencent".into(), "abc".into()));
        assert_eq!(parts[2], ("iqiyi".into(), "ghi".into()));
        assert!(split_merge_id("tencent:abc").is_empty());
    }

    #[test]
    fn test_normalize_text() {
        assert_eq!(normalize_danmu_text("你好，世界！"), "你好世界");
        assert_eq!(normalize_danmu_text("Hello (test)"), "hellotest");
    }

    #[test]
    fn test_extract_episode_no() {
        assert_eq!(extract_episode_no("庆余年 第01集"), Some(1));
        assert_eq!(extract_episode_no("狂飙第2集 安欣"), Some(2));
        assert_eq!(extract_episode_no("EP 12"), Some(12));
        assert_eq!(extract_episode_no("第3期"), Some(3));
    }

    #[test]
    fn test_merge_episode_lists_remapped() {
        let ep = |title: &str, id: &str| Episode {
            episode_id: id.into(),
            episode_id_camel: None,
            episode_title: title.into(),
            source: None,
            url: None,
            id: None,
        };
        // 主源 3 集；副源集号整体偏移（副 E28/E29/E30 → 主 E1/E2/E3）
        let groups = vec![
            ("youku".into(), vec![ep("第1集", "y1"), ep("第2集", "y2"), ep("第3集", "y3")]),
            ("bilibili".into(), vec![ep("第28集", "b28"), ep("第29集", "b29"), ep("第30集", "b30")]),
        ];
        let mut sub = HashMap::new();
        sub.insert(28, 1);
        sub.insert(29, 2);
        sub.insert(30, 3);
        let mut remap = HashMap::new();
        remap.insert("bilibili".to_string(), sub);
        let merged = merge_episode_lists_remapped(groups, &remap);
        assert_eq!(merged.len(), 3, "3 集应对齐，无孤儿");
        assert!(merged[0].episode_id.contains("b28"), "副源 E28 应映射到主源 E1");
        assert!(merged[1].episode_id.contains("b29"));
        assert!(merged[2].episode_id.contains("b30"));
    }

    #[test]
    fn test_merge_dedup() {
        let c = |t: f64, text: &str, src: &str, like: i64| Comment {
            cid: None,
            text: text.into(),
            time: t,
            mode: 1,
            color: 0xffffff,
            user_id: None,
            like: Some(like),
            source: None,
            p: None,
            m: None,
        };
        let groups = vec![
            ("tencent".into(), vec![c(1.0, "好看", "tencent", 3), c(1.001, "哈哈哈", "tencent", 0)]),
            ("youku".into(), vec![c(1.002, "好看", "youku", 2)]),
        ];
        let merged = merge_comment_lists(groups, 0);
        // 两条："好看"(2源合并) + "哈哈哈"
        assert_eq!(merged.len(), 2);
        let hk = merged.iter().find(|x| x.text.contains("好看")).unwrap();
        assert!(hk.text.contains("tencent＆youku"), "来源标签应合并, got {}", hk.text);
        assert_eq!(hk.like, Some(5)); // 3+2
        assert!(!hk.text.contains("X 2"), "跨2源各1条应折叠为1, got {}", hk.text);
    }

    #[test]
    fn test_align_timelines() {
        // 基准源（弹幕多）：文本相同，时间为 10/20/30
        let base: Vec<Comment> = ["aaa", "bbb", "ccc", "ddd", "eee"]
            .iter()
            .enumerate()
            .map(|(i, t)| Comment {
                text: (*t).into(), time: 10.0 + i as f64 * 10.0,
                mode: 1, color: 0xffffff, like: None, cid: None, user_id: None, source: None,
                p: None, m: None,
            })
            .collect();
        // 副源整体偏移 +5 秒（片头更长），文本相同
        let mut other: Vec<Comment> = ["aaa", "bbb", "ccc", "ddd", "eee"]
            .iter()
            .enumerate()
            .map(|(i, t)| Comment {
                text: (*t).into(), time: 15.0 + i as f64 * 10.0,
                mode: 1, color: 0xffffff, like: None, cid: None, user_id: None, source: None,
                p: None, m: None,
            })
            .collect();
        let mut lists = vec![base, other];
        let aligned = align_timelines(&mut lists, 0.5, 1.0);
        assert_eq!(aligned, 1, "应检测到1个源偏移");
        assert_eq!(lists[1][0].time, 10.0, "偏移+5应被减去，回到10秒");
    }
}
