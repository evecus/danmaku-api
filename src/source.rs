//! 弹幕源抽象层。
//! 原生源（Rust）与 QuickJS 脚本源实现同一接口，由 SourceRegistry 统一调度。

use crate::models::{Anime, Bangumi, Comment, Episode};
use async_trait::async_trait;

#[async_trait]
pub trait DanmuSource: Send + Sync {
    fn name(&self) -> &str;
    async fn search(&self, keyword: &str) -> anyhow::Result<Vec<Anime>>;
    async fn episodes(&self, anime_id: &str) -> anyhow::Result<Vec<Episode>>;
    async fn bangumi(&self, anime_id: &str) -> anyhow::Result<Option<Bangumi>>;
    async fn comments(&self, episode_id: &str) -> anyhow::Result<Vec<Comment>>;
}

/// 一个内置的演示源：返回离线样例数据，证明接口链路可用。
/// 真实部署时可按此模板移植各平台源（bilibili / tencent / iqiyi ...）。
pub struct DemoSource;

#[async_trait]
impl DanmuSource for DemoSource {
    fn name(&self) -> &str {
        "demo"
    }

    async fn search(&self, keyword: &str) -> anyhow::Result<Vec<Anime>> {
        Ok(vec![Anime {
            anime_id: format!("demo:{}", keyword),
            anime_title: format!("{}（演示源）", keyword),
            source: Some("demo".into()),
            ..Default::default()
        }])
    }

    async fn episodes(&self, anime_id: &str) -> anyhow::Result<Vec<Episode>> {
        Ok(vec![Episode {
            episode_id: format!("{}:1", anime_id),
            episode_title: "第1集".into(),
            source: Some("demo".into()),
            ..Default::default()
        }])
    }

    async fn bangumi(&self, anime_id: &str) -> anyhow::Result<Option<Bangumi>> {
        Ok(Some(Bangumi {
            anime_id: anime_id.into(),
            anime_title: "演示番剧".into(),
            episodes: self.episodes(anime_id).await?,
        }))
    }

    async fn comments(&self, _episode_id: &str) -> anyhow::Result<Vec<Comment>> {
        Ok(vec![Comment {
            cid: "1".into(),
            text: "这是来自 Rust 服务的弹幕".into(),
            time: 1.0,
            mode: 1,
            color: 0xffffff,
            user_id: "danmaku-api".into(),
        }])
    }
}
