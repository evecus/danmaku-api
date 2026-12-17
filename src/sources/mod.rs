pub mod tencent;
pub mod youku;
pub mod iqiyi;
pub mod mango;
pub mod bilibili;
pub mod migu;
pub mod sohu;
pub mod leshi;
pub mod xigua;

use crate::models::Anime;
use bilibili::BilibiliSource;
use iqiyi::IqiyiSource;
use leshi::LeshiSource;
use mango::MangoSource;
use migu::MiguSource;
use sohu::SohuSource;
use tencent::TencentSource;
use youku::YoukuSource;
use xigua::XiguaSource;

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// 单个平台搜索的超时秒数（0 = 不限制），启动时由配置写入。
static SEARCH_TIMEOUT_SECS: AtomicU64 = AtomicU64::new(8);

pub fn set_search_timeout_secs(secs: u64) {
    SEARCH_TIMEOUT_SECS.store(secs, Ordering::Relaxed);
}

/// 给单个平台的搜索加超时并记录耗时：某个平台卡住时只丢弃它自己的结果，
/// 不再让整个搜索等到 HTTP 超时（15s）+ 重试。
pub async fn timed_search<F>(name: &str, fut: F) -> anyhow::Result<Vec<Anime>>
where
    F: std::future::Future<Output = anyhow::Result<Vec<Anime>>>,
{
    let start = Instant::now();
    let limit = SEARCH_TIMEOUT_SECS.load(Ordering::Relaxed);
    let res = if limit == 0 {
        fut.await
    } else {
        match tokio::time::timeout(Duration::from_secs(limit), fut).await {
            Ok(r) => r,
            Err(_) => Err(anyhow::anyhow!("搜索超时（>{}s），已跳过", limit)),
        }
    };
    let ms = start.elapsed().as_millis();
    match &res {
        Ok(v) => tracing::debug!("[search] {} {}ms，{} 条", name, ms, v.len()),
        Err(e) => tracing::warn!("[search] {} {}ms 失败: {}", name, ms, e),
    }
    res
}

/// 并发搜索八源，按 source 参数过滤（all 表示全部）。
/// 供 search_anime 与 /api/v2/match 复用。返回 (source, Vec<Anime>) 便于上层标注来源。
pub async fn search_all_grouped(
    tencent: &TencentSource,
    youku: &YoukuSource,
    iqiyi: &IqiyiSource,
    mango: &MangoSource,
    bilibili: &BilibiliSource,
    migu: &MiguSource,
    sohu: &SohuSource,
    leshi: &LeshiSource,
    xigua: &XiguaSource,
    keyword: &str,
    src: &str,
) -> Vec<(String, Vec<Anime>)> {
    let t = timed_search("tencent", tencent.search(keyword));
    let y = timed_search("youku", youku.search(keyword));
    let i = timed_search("iqiyi", iqiyi.search(keyword));
    let m = timed_search("mango", mango.search(keyword));
    let b = timed_search("bilibili", bilibili.search(keyword));
    let g = timed_search("migu", migu.search(keyword));
    let s = timed_search("sohu", sohu.search(keyword));
    let l = timed_search("leshi", leshi.search(keyword));
    let x = timed_search("xigua", xigua.search(keyword));
    let (tr, yr, ir, mr, br, gr, sr, lr, xr) = tokio::join!(t, y, i, m, b, g, s, l, x);
    if let Err(ref e) = tr { tracing::warn!("[tencent] search error: {}", e); }
    if let Err(ref e) = yr { tracing::warn!("[youku] search error: {}", e); }
    if let Err(ref e) = ir { tracing::warn!("[iqiyi] search error: {}", e); }
    if let Err(ref e) = mr { tracing::warn!("[mango] search error: {}", e); }
    if let Err(ref e) = br { tracing::warn!("[bilibili] search error: {}", e); }
    if let Err(ref e) = gr { tracing::warn!("[migu] search error: {}", e); }
    if let Err(ref e) = sr { tracing::warn!("[sohu] search error: {}", e); }
    if let Err(ref e) = lr { tracing::warn!("[leshi] search error: {}", e); }
    if let Err(ref e) = xr { tracing::warn!("[xigua] search error: {}", e); }

    let want = |s: &str| src == "all" || src == s;
    let mut out = Vec::new();
    if want("tencent") { out.push(("tencent".into(), tr.unwrap_or_default())); }
    if want("youku") { out.push(("youku".into(), yr.unwrap_or_default())); }
    if want("iqiyi") { out.push(("iqiyi".into(), ir.unwrap_or_default())); }
    if want("mango") { out.push(("mango".into(), mr.unwrap_or_default())); }
    if want("bilibili") { out.push(("bilibili".into(), br.unwrap_or_default())); }
    if want("migu") { out.push(("migu".into(), gr.unwrap_or_default())); }
    if want("sohu") { out.push(("sohu".into(), sr.unwrap_or_default())); }
    if want("leshi") { out.push(("leshi".into(), lr.unwrap_or_default())); }
    if want("xigua") { out.push(("xigua".into(), xr.unwrap_or_default())); }
    out
}

/// 扁平化版本：返回合并后的 Anime 列表。
pub async fn search_all(
    tencent: &TencentSource,
    youku: &YoukuSource,
    iqiyi: &IqiyiSource,
    mango: &MangoSource,
    bilibili: &BilibiliSource,
    migu: &MiguSource,
    sohu: &SohuSource,
    leshi: &LeshiSource,
    xigua: &XiguaSource,
    keyword: &str,
    src: &str,
) -> Vec<Anime> {
    search_all_grouped(tencent, youku, iqiyi, mango, bilibili, migu, sohu, leshi, xigua, keyword, src)
        .await
        .into_iter()
        .flat_map(|(_, v)| v)
        .collect()
}

#[cfg(test)]
mod timed_search_tests {
    use super::*;

    /// 一个平台卡住时只丢弃它自己，其它平台正常返回，整体耗时不被拖到最慢者。
    #[tokio::test]
    async fn slow_source_is_skipped_without_blocking_others() {
        set_search_timeout_secs(1);
        let start = Instant::now();
        let slow = timed_search("slow", async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok(vec![Anime::default()])
        });
        let fast = timed_search("fast", async { Ok(vec![Anime::default(), Anime::default()]) });
        let (s, f) = tokio::join!(slow, fast);
        assert!(s.is_err());
        assert_eq!(f.unwrap().len(), 2);
        assert!(start.elapsed() < Duration::from_secs(3));
        set_search_timeout_secs(8);
    }
}
