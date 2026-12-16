//! 标题/剧集匹配模块——移植自 danmu_api 的 common-util.js。
//!
//! 核心能力：
//! - 繁体转简体（opencc TSCharacters 字典）
//! - 剧名杂音清理（TITLE_NOISE_FILTER 正则）
//! - 剔除非标题字符后归一化比对
//! - 季号校验（第N季 / S1 / Season 1 / Part 1）
//! - 包含匹配 + 相似度匹配（阈值 0.8）+ 年份噪音兜底
//! - 标题别名映射（TITLE_MAPPING_TABLE）
//! - 分集标题过滤（预告/花絮/纯享等黑名单）

use crate::t2s_table::to_simplified;
use regex::Regex;
use std::sync::OnceLock;

/// 默认的剧名杂音过滤正则（对应 config.toml 的 title_noise_filter）。
/// 去掉画质/配音/版本等噪音词，避免阻塞匹配。
/// 该正则已去除原版 JS 中不含 lookbehind 的部分，保留核心噪音词。
const DEFAULT_NOISE_FILTER: &str = concat!(
    r"[（(\[［]",
    r"(?:臻彩|真彩|高清|标清|超清|无修|未删减|完整版|中字|字幕|助听|",
    r"国配|中配|日配|粤配|港配|台配|台语|普通话|国语|粤语|日语|英语版|",
    r"原声|原版)",
    r"(?:版|配音)?",
    r"[\])）］]"
);

/// 剔除标题中的非文字字符，仅保留中日韩文字、假名、韩文、字母、数字。
/// 对应 stripNonTitleChars()。
pub fn strip_non_title_chars(s: &str) -> String {
    s.chars()
        .filter(|c| {
            matches!(c,
                '\u{4e00}'..='\u{9fff}'      // CJK 统一汉字
              | '\u{3400}'..='\u{4dbf}'      // CJK 扩展 A
              | '\u{20000}'..='\u{2ee5f}'    // CJK 扩展 B-F
              | '\u{30000}'..='\u{323af}'    // CJK 扩展 G-H
              | '\u{3040}'..='\u{30ff}'      // 日文假名
              | '\u{ff65}'..='\u{ff9f}'      // 半角片假名
              | '\u{ac00}'..='\u{d7af}'      // 韩文
              | 'a'..='z' | 'A'..='Z' | '0'..='9'
              | '\u{ff10}'..='\u{ff19}'      // 全角数字
              | '\u{ff21}'..='\u{ff3a}'      // 全角大写字母
              | '\u{ff41}'..='\u{ff5a}'      // 全角小写字母
              | '\u{2160}'..='\u{217f}'      // 罗马数字
              | '\u{0400}'..='\u{04ff}'      // 西里尔
              | '\u{00c0}'..='\u{024f}'      // 拉丁扩展
              | '\u{0370}'..='\u{03ff}'      // 希腊
            )
        })
        .collect()
}

/// 标题比对归一化：繁转简 → 剔除非文字字符 → 小写。
/// 对应 normalizeTitleForMatch().
pub fn normalize_title_for_match(s: &str) -> String {
    strip_non_title_chars(&to_simplified(s)).to_lowercase()
}

/// 中文数字转阿拉伯数字（简化版，覆盖 0-99）。
fn chinese_number_to_int(s: &str) -> Option<i32> {
    if s.is_empty() {
        return None;
    }
    if s.chars().all(|c| c.is_ascii_digit()) {
        return s.parse().ok();
    }
    let digits: fn(char) -> Option<i32> = |c| match c {
        '零' | '〇' => Some(0), '一' | '壹' => Some(1), '二' | '贰' => Some(2),
        '三' | '叁' => Some(3), '四' | '肆' => Some(4), '五' | '伍' => Some(5),
        '六' | '陆' | '陸' => Some(6), '七' | '柒' => Some(7), '八' | '捌' => Some(8),
        '九' | '玖' => Some(9), _ => None,
    };
    let chars: Vec<char> = s.chars().collect();
    let mut result = 0;
    let mut current = 0;
    let mut last_unit = 1;
    for &c in &chars {
        if let Some(d) = digits(c) {
            current = d;
        } else if c == '十' || c == '拾' {
            let unit = 10;
            if current == 0 { current = 1; }
            if unit >= last_unit {
                result += current * unit;
                last_unit = unit;
            } else {
                result += current * unit;
            }
            current = 0;
        } else if c == '百' || c == '佰' {
            if current == 0 { current = 1; }
            result += current * 100;
            last_unit = 100;
            current = 0;
        } else if c == '千' || c == '仟' {
            if current == 0 { current = 1; }
            result += current * 1000;
            last_unit = 1000;
            current = 0;
        }
    }
    result += current;
    if result == 0 && chars.iter().all(|c| digits(*c) == Some(0) || *c == '零' || *c == '〇') {
        Some(0)
    } else if result > 0 {
        Some(result)
    } else {
        None
    }
}

/// 提取明确的季度数字（第N季/第N期/第N部/S1/Season 1/Part 1）。
/// 特别篇后缀（OVA/OAD/SP/特别篇/番外）归为第 0 季。
pub fn get_explicit_season_number(text: &str) -> Option<i32> {
    if text.is_empty() { return None; }
    let t = to_simplified(text);
    // 第N季 / 第N期 / 第N部
    let re_cn = Regex::new(r"(?:第\s*([0-9一二三四五六七八九十百千万壹贰叁肆伍陆柒捌玖拾佰仟]+)\s*[季期部])").unwrap();
    if let Some(cap) = re_cn.captures(&t) {
        if let Some(num) = cap.get(1) {
            if let Some(n) = chinese_number_to_int(num.as_str()) {
                return Some(n);
            }
        }
    }
    // S1 / Season 1 / Part 1
    let re_en = Regex::new(r"(?i)(?:S(?:eason)?\s*(\d+)|Part\s*(\d+))").unwrap();
    if let Some(cap) = re_en.captures(&t) {
        let num = cap.get(1).or_else(|| cap.get(2)).unwrap();
        if let Ok(n) = num.as_str().parse() { return Some(n); }
    }
    // 特别篇 → 第 0 季
    if Regex::new(r"(?i)(特别篇|番外篇?|OVA|OAD|SP|Specials?)\s*\d*$").unwrap().is_match(t.trim()) {
        return Some(0);
    }
    None
}

/// 去掉季号后提取基础剧名（用于 S0 特别篇比对）。
fn season_stripped_base(text: &str) -> String {
    let t = to_simplified(text);
    let re = Regex::new(r"(?i)(?:season|s|第)\s*[0-9一二三四五六七八九十]+\s*(?:季|期|部)?").unwrap();
    let stripped = re.replace_all(&t, "");
    normalize_title_for_match(stripped.trim())
}

/// 去掉年份噪音（(2026) / 2026）。
fn year_stripped(text: &str) -> String {
    let re = Regex::new(r"[\(（]\s*(?:19|20)\d{2}\s*[\)）]|\b(?:19|20)\d{2}\b").unwrap();
    re.replace_all(text, "").trim().to_string()
}

fn has_year(text: &str) -> bool {
    Regex::new(r"[\(（]\s*(?:19|20)\d{2}\s*[\)）]|\b(?:19|20)\d{2}\b")
        .unwrap().is_match(text)
}

/// 相似度：子序列匹配率。对应 titleMatches 策略3。
/// 当长度差异过大或 query 为纯英文/数字时返回 false。
fn similarity_match(title_norm: &str, query_norm: &str, threshold: f64) -> bool {
    let tlen = title_norm.chars().count();
    let qlen = query_norm.chars().count();
    if qlen == 0 { return false; }
    if (tlen as i32 - qlen as i32).abs() > (tlen.max(qlen) as f64 * 0.7) as i32 {
        return false;
    }
    if query_norm.chars().all(|c| c.is_ascii_alphanumeric()) {
        return false;
    }
    let tc: Vec<char> = title_norm.chars().collect();
    let mut matched = 0;
    let mut idx = 0;
    for qc in query_norm.chars() {
        while idx < tc.len() {
            if tc[idx] == qc {
                matched += 1;
                idx += 1;
                break;
            }
            idx += 1;
        }
    }
    (matched as f64 / qlen as f64) > threshold
}

/// 严格标题匹配：完全相等，或标题以搜索词开头且后缀为季号/特别篇标识。
pub fn strict_title_match(title: &str, query: &str, parsed_season: Option<i32>, noise_re: &Regex) -> bool {
    if title.is_empty() || query.is_empty() { return false; }
    let clean_title = noise_re.replace_all(title, "").trim().to_string();
    let clean_query = noise_re.replace_all(query, "").trim().to_string();
    let t = normalize_title_for_match(&clean_title);
    let q = normalize_title_for_match(&clean_query);
    let candidate_season = get_explicit_season_number(&clean_title);

    if parsed_season == Some(0) && candidate_season != Some(0) { return false; }
    if let (Some(p), Some(c)) = (parsed_season, candidate_season) {
        if p != c { return false; }
    }
    if t == q { return true; }

    if candidate_season == Some(0) {
        let base = season_stripped_base(&clean_title);
        let qbase = season_stripped_base(&clean_query);
        if base == qbase { return true; }
    }

    // 标题以搜索词开头 + 后缀是季号/特别篇
    if t.starts_with(&q) && t.len() > q.len() {
        let suffix = &t[q.len()..];
        let season_suffix = Regex::new(
            r"(?i)^(?:[\dⅠⅡⅢⅣⅤⅥⅦⅧⅨⅩⅰⅱⅲⅳⅴⅵⅶⅷⅸⅹ]|s\d+|season\s*\d+|part\s*\d+|第\d+|[第]?\s*[零一二三四五六七八九十]+\s*[季期部]|年番|合集|部|部分|篇|剧场|完结|最终)"
        ).unwrap();
        if season_suffix.is_match(suffix) { return true; }
        if Regex::new(r"(?i)^(?:特别篇|番外篇?|OVA|OAD|SP|Specials?)$").unwrap().is_match(suffix) {
            return true;
        }
    }
    false
}

/// 宽松标题匹配：包含匹配 + 相似度 + 年份兜底。对应 titleMatches() 默认分支。
pub fn loose_title_match(title: &str, query: &str, parsed_season: Option<i32>, threshold: f64, noise_re: &Regex) -> bool {
    if title.is_empty() || query.is_empty() { return false; }
    let clean_title = noise_re.replace_all(title, "").trim().to_string();
    let t = normalize_title_for_match(&clean_title);
    let q = normalize_title_for_match(query);

    // 查询词候选池：原查询 + 去季号 + 去杂音
    let mut candidates: Vec<String> = vec![q.clone()];
    let query_season = parsed_season.or_else(|| get_explicit_season_number(query));
    if let Some(qs) = query_season {
        let base = season_stripped_base(query);
        if !base.is_empty() && base != q { candidates.push(base); }
        // S0 查询基础名
        let _ = qs;
    }
    let query_no_noise = noise_re.replace_all(query, "").trim().to_string();
    if !query_no_noise.is_empty() && query_no_noise != query {
        let n = normalize_title_for_match(&query_no_noise);
        if !n.is_empty() { candidates.push(n); }
    }
    candidates.dedup();

    // 季号校验（先于包含匹配）
    if let Some(qs) = query_season {
        let ts = get_explicit_season_number(title);
        match qs {
            n if n > 1 => {
                if let Some(t) = ts { if t != n { return false; } }
            }
            1 => {
                if let Some(t) = ts { if t != 1 { return false; } }
            }
            0 => {
                if ts != Some(0) { return false; }
                let tbase = season_stripped_base(title);
                let qbase = season_stripped_base(query);
                if !qbase.is_empty() && tbase == qbase { return true; }
                return false;
            }
            _ => {}
        }
    }

    // 策略2：包含匹配
    if candidates.iter().any(|kw| t.contains(kw)) { return true; }

    // 策略3：相似度
    let sim = candidates.iter().any(|kw| similarity_match(&t, kw, threshold));
    if sim { return true; }

    // 年份兜底
    let stripped = year_stripped(query);
    if !stripped.is_empty() && stripped != query {
        let clean = noise_re.replace_all(&stripped, "").trim().to_string();
        let yq = normalize_title_for_match(&clean);
        if !yq.is_empty() && t.contains(&yq) && !has_year(title) {
            return true;
        }
    }
    false
}

/// 匹配器：持有编译好的噪声正则与标题映射表。
pub struct Matcher {
    noise_re: Regex,
    mapping: Vec<(String, String)>,
    strict: bool,
    threshold: f64,
}

impl Matcher {
    pub fn new(noise_pattern: Option<&str>, mapping: &[(String, String)], strict: bool, threshold: f64) -> Self {
        let pattern = noise_pattern.filter(|s| !s.is_empty()).unwrap_or(DEFAULT_NOISE_FILTER);
        let noise_re = Regex::new(pattern).unwrap_or_else(|_| Regex::new(DEFAULT_NOISE_FILTER).unwrap());
        Self { noise_re, mapping: mapping.to_vec(), strict, threshold }
    }

    /// 判断是否匹配（自动选择严格/宽松模式）。
    pub fn matches(&self, title: &str, query: &str, parsed_season: Option<i32>) -> bool {
        if self.strict {
            strict_title_match(title, query, parsed_season, &self.noise_re)
        } else {
            loose_title_match(title, query, parsed_season, self.threshold, &self.noise_re)
        }
    }

    /// 应用标题映射：把别名映射到标准名。
    pub fn map_title(&self, title: &str) -> String {
        for (from, to) in &self.mapping {
            if title == from || title.contains(from.as_str()) {
                return title.replace(from.as_str(), to);
            }
        }
        title.to_string()
    }
}

/// 分集标题黑名单过滤（预告/花絮/纯享/幕后等）。
/// 用关键词表代替原版带 lookbehind 的巨型正则（Rust regex 不支持 lookbehind）。
const EPISODE_BLACKLIST: &[&str] = &[
    "预告", "花絮", "纯享", "加更版", "加更篇", "抢先看", "抢先版", "抢鲜",
    "专注", "速览", "VLOG", "vlog", "幕后", "制作特辑", "拍摄特辑", "导演特辑",
    "演员特辑", "主创特辑", "花絮特辑", "彩蛋", "NG镜头", "NG花絮", "采访", "专访",
    "解说", "影评", "吐槽", "盘点", "混剪", "剪辑合集", "精选合集", "高光回顾",
    "前情回顾", "往期回顾", "剧情回顾", "片尾曲", "插曲", "OST", "音乐MV", "歌曲MV",
    "宣传片", "定档预告", "正式预告", "终极预告", "先导预告", "发布会", "陪看",
    "试看版", "短剧", "精编", "会员专享", "会员加长", "番外彩蛋", "未播片段",
];

/// 判断分集标题是否应被过滤（返回 true 表示过滤掉）。
pub fn should_filter_episode(title: &str) -> bool {
    let t = to_simplified(title);
    EPISODE_BLACKLIST.iter().any(|kw| t.contains(kw))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_simplified() {
        assert_eq!(to_simplified("慶餘年"), "庆余年");
        assert_eq!(to_simplified(" hypothéses"), " hypothéses");
    }

    #[test]
    fn test_normalize() {
        // 归一化只做繁简 + 剔除非文字符，噪声词由 Matcher 的 noise_re 过滤
        assert_eq!(normalize_title_for_match("庆余年（臻彩）"), "庆余年臻彩");
        assert_eq!(normalize_title_for_match("慶餘年"), "庆余年");
        // 噪声词在 matches 中过滤掉
        let m = Matcher::new(None, &[], false, 0.8);
        assert!(m.matches("庆余年（臻彩）", "庆余年", None));
    }

    #[test]
    fn test_season() {
        assert_eq!(get_explicit_season_number("庆余年第二季"), Some(2));
        assert_eq!(get_explicit_season_number("狂飙 S1"), Some(1));
        assert_eq!(get_explicit_season_number("某剧 特别篇"), Some(0));
    }

    #[test]
    fn test_matching() {
        let m = Matcher::new(None, &[], false, 0.8);
        assert!(m.matches("庆余年", "庆余年", None));
        assert!(m.matches("庆余年第二季", "庆余年", None));
        assert!(!m.matches("雪中悍刀行", "庆余年", None));
        assert!(m.matches("庆余年", "慶餘年", None)); // 繁简
    }

    #[test]
    fn test_episode_filter() {
        assert!(should_filter_episode("第1期 预告"));
        assert!(should_filter_episode("花絮：幕后"));
        assert!(!should_filter_episode("第1期"));
    }
}
