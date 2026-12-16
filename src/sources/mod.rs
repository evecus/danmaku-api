pub mod tencent;
pub mod youku;
pub mod iqiyi;
pub mod mango;
pub mod bilibili;

use crate::models::Anime;
use bilibili::BilibiliSource;
use iqiyi::IqiyiSource;
use mango::MangoSource;
use tencent::TencentSource;
use youku::YoukuSource;

/// 并发搜索五源，按 source 参数过滤（all 表示全部）。
/// 供 search_anime 与 /api/v2/match 复用。返回 (source, Vec<Anime>) 便于上层标注来源。
pub async fn search_all_grouped(
    tencent: &TencentSource,
    youku: &YoukuSource,
    iqiyi: &IqiyiSource,
    mango: &MangoSource,
    bilibili: &BilibiliSource,
    keyword: &str,
    src: &str,
) -> Vec<(String, Vec<Anime>)> {
    let t = tencent.search(keyword);
    let y = youku.search(keyword);
    let i = iqiyi.search(keyword);
    let m = mango.search(keyword);
    let b = bilibili.search(keyword);
    let (tr, yr, ir, mr, br) = tokio::join!(t, y, i, m, b);
    if let Err(ref e) = tr { tracing::warn!("[tencent] search error: {}", e); }
    if let Err(ref e) = yr { tracing::warn!("[youku] search error: {}", e); }
    if let Err(ref e) = ir { tracing::warn!("[iqiyi] search error: {}", e); }
    if let Err(ref e) = mr { tracing::warn!("[mango] search error: {}", e); }
    if let Err(ref e) = br { tracing::warn!("[bilibili] search error: {}", e); }

    let want = |s: &str| src == "all" || src == s;
    let mut out = Vec::new();
    if want("tencent") { out.push(("tencent".into(), tr.unwrap_or_default())); }
    if want("youku") { out.push(("youku".into(), yr.unwrap_or_default())); }
    if want("iqiyi") { out.push(("iqiyi".into(), ir.unwrap_or_default())); }
    if want("mango") { out.push(("mango".into(), mr.unwrap_or_default())); }
    if want("bilibili") { out.push(("bilibili".into(), br.unwrap_or_default())); }
    out
}

/// 扁平化版本：返回合并后的 Anime 列表。
pub async fn search_all(
    tencent: &TencentSource,
    youku: &YoukuSource,
    iqiyi: &IqiyiSource,
    mango: &MangoSource,
    bilibili: &BilibiliSource,
    keyword: &str,
    src: &str,
) -> Vec<Anime> {
    search_all_grouped(tencent, youku, iqiyi, mango, bilibili, keyword, src)
        .await
        .into_iter()
        .flat_map(|(_, v)| v)
        .collect()
}
