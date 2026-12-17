//! 咪咕视频源（Rust 原生移植，search / episodes / comments 全通）。
//! 对齐 danmu_api/sources/migu.js + utils/migu-util.js：
//!   search   -> POST jadeite.migu.cn/search/v3/open-search
//!   episodes -> GET v3-sc.miguvideo.com/program/v4/cont/content-info/{epsId}/1 的 body.data.datas[]
//!   comments -> 按 30 秒分片 GET webapi.miguvideo.com/.../barrage/v2/list/{epsId}/{itemId}/{start}/{end}/020
//!               响应为 base64 + AES-256-ECB 密文，key = base64(DEFAULT_GATEWAY_KEY) 经 nibble 替换派生；
//!               解密后取 body.result[]。
//! 弹幕 id 约定：{epsId}_{itemId}（episode_id / id 均携带 epsId，供 comments 反解）。
//! 注：原版搜索依赖的 extraData.episodes[0] / year / isLong 字段已失效，
//!     本实现基于接口真实返回：直接用命中项的 pID 作为剧集 epsId，年份从 publishTime 提取。

use crate::http_client::{HttpClient, UA_PC};
use crate::models::{Anime, Comment, Episode};
use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockDecryptMut, KeyInit};
use aes::Aes256;
use anyhow::{anyhow, Result};
use base64::Engine;
use ecb::Decryptor;
use serde_json::Value;

const SEARCH_API: &str = "https://jadeite.migu.cn/search/v3/open-search";
const CONTENT_INFO: &str = "https://v3-sc.miguvideo.com/program/v4/cont/content-info";
const BARRAGE_LIST: &str = "https://webapi.miguvideo.com/gateway/live_barrage/videox/barrage/v2/list";
const SID: &str = "1X4A395AL3XS3UV5MT8PQ1L5JUYK6KFM8VKDSDD48S5Y7YX5WY1MOUHRT6512988";
const PACK_ID: &str = "1002581,1002601,1003861,1003862,1003863,1003864,1003865,1003866,1004041,1004121,1004261,1004262,1004281,1004321,1004262,1004281,1004322,1004261,1004421,1004422,1002781,1004301,1004641,1004761,1005061,1005261,1005301,1005321,1005361,1005362,1005341,1005342,1005521,1005722,1005721,1015749,1015761,1015760,1015762,1015763,1015768,1015786,1015790,1015812,1015813,1015814,1015815,1015816,1015817,1015820,1015819,1015821";
const DEFAULT_GATEWAY_KEY: &str = "vwwLu7e6ug4HAQMAug8CsA8HD7oHDwuxAg4HAQG6DLA=";
/// 咪咕弹幕接口 UA（原版固定 Chrome/144）
const UA_MIGU: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/144.0.0.0 Safari/537.36";

type Aes256EcbDec = Decryptor<Aes256>;

pub struct MiguSource {
    http: HttpClient,
}

impl MiguSource {
    pub fn new(http: HttpClient) -> Self {
        Self { http }
    }

    // ==================== 搜索 ====================
    pub async fn search(&self, keyword: &str) -> Result<Vec<Anime>> {
        let payload = serde_json::json!({
            "appVersion": "6.1.1.00",
            "ct": 101,
            "isCorrectWord": 1,
            "k": keyword,
            "mediaSource": 9000000,
            "packId": PACK_ID,
            "pageIdx": 1,
            "pageSize": 30,
            "sid": SID,
            "copyrightTerminal": 3,
            "searchScene": 2,
            "uiVersion": "A3.26.0"
        });
        let extra = [
            ("Origin", "https://www.miguvideo.com"),
            ("Referer", "https://www.miguvideo.com/"),
            ("appId", "miguvideo"),
            ("terminalId", "www"),
        ];
        let text = self
            .http
            .post_json(SEARCH_API, &payload.to_string(), &extra)
            .await?;
        let root: Value = serde_json::from_str(&text)?;
        let mut out = Vec::new();
        let list = root
            .get("body")
            .and_then(|b| b.get("contentInfoList"))
            .and_then(|l| l.as_array());
        let Some(list) = list else { return Ok(out) };

        for item in list {
            let sa = item.get("shortMediaAsset").unwrap_or(&Value::Null);
            let name = str_val(sa, "name").unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let pid = num_or_str(sa.get("pID")).unwrap_or_default();
            if pid.is_empty() {
                continue;
            }
            let media_type = str_val(sa, "contDisplayName").unwrap_or_default();
            let year = str_val(sa, "publishTime")
                .and_then(|s| s.chars().take(4).collect::<String>().parse::<i32>().ok());
            let img = sa
                .get("h5pics")
                .and_then(|p| p.get("highResolutionV"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            out.push(Anime {
                anime_id: pid,
                anime_title: name,
                img_url: img,
                type_description: if media_type.is_empty() { None } else { Some(media_type) },
                source: Some("migu".into()),
                year,
                episode_count: None,
            });
        }
        Ok(out)
    }

    // ==================== 分集 ====================
    /// id 为剧集 epsId；content-info 返回 datas[] 则为长剧，否则回退单集。
    pub async fn episodes(&self, id: &str) -> Result<Vec<Episode>> {
        let root = self.fetch_content_info(id).await?;
        let data = root.get("body").and_then(|b| b.get("data")).unwrap_or(&Value::Null);
        let eps_id = num_or_str(data.get("epsID")).unwrap_or_else(|| id.to_string());

        let mut out = Vec::new();
        if let Some(datas) = data.get("datas").and_then(|d| d.as_array()) {
            for ep in datas {
                let item_id = num_or_str(ep.get("pID")).unwrap_or_default();
                if item_id.is_empty() {
                    continue;
                }
                let name = str_val(ep, "name").unwrap_or_else(|| "正片".into());
                let full_id = format!("{}_{}", eps_id, item_id);
                out.push(Episode {
                    episode_id: full_id.clone(),
                    episode_id_camel: None,
                    episode_title: name,
                    source: Some("migu".into()),
                    url: Some(format!("https://www.miguvideo.com/mgs/player/prd/6.1.1.00/{}.html", item_id)),
                    id: Some(full_id),
                });
            }
        }
        if out.is_empty() {
            // 单集（无 datas）：playing.pID + name
            let playing = data.get("playing").unwrap_or(&Value::Null);
            let item_id = num_or_str(playing.get("pID")).unwrap_or_else(|| id.to_string());
            let name = str_val(data, "name").unwrap_or_else(|| str_val(playing, "name").unwrap_or_else(|| "正片".into()));
            let full_id = format!("{}_{}", eps_id, item_id);
            out.push(Episode {
                episode_id: full_id.clone(),
                episode_id_camel: None,
                episode_title: name,
                source: Some("migu".into()),
                url: Some(format!("https://www.miguvideo.com/mgs/player/prd/6.1.1.00/{}.html", item_id)),
                id: Some(full_id),
            });
        }
        Ok(out)
    }

    // ==================== 弹幕 ====================
    /// id 格式：{epsId}_{itemId}
    pub async fn comments(&self, id: &str) -> Result<Vec<Comment>> {
        let (eps_id, item_id) = id
            .split_once('_')
            .ok_or_else(|| anyhow!("[migu] invalid episode id: {}", id))?;
        if eps_id.is_empty() || item_id.is_empty() {
            return Ok(vec![]);
        }

        // 1) 单集时长 "H:MM:SS" / "M:SS"
        let root = self.fetch_content_info(item_id).await?;
        let data = root.get("body").and_then(|b| b.get("data")).unwrap_or(&Value::Null);
        let time_str = data
            .get("playing")
            .and_then(|p| p.get("duration"))
            .and_then(|d| d.as_str())
            .unwrap_or("0");
        let duration = time_to_second(time_str);
        if duration == 0 {
            return Ok(vec![]);
        }

        // 2) 30 秒分片 URL
        let mut urls = Vec::new();
        let mut start = 0u64;
        while start < duration {
            let end = (start + 30).min(duration);
            urls.push(format!(
                "{}/{}/{}/{}/{}/020",
                BARRAGE_LIST, eps_id, item_id, start, end
            ));
            start = end;
        }

        // 3) 并发下载密文分片（每批 50），AES 解密并解析 body.result[]
        let mut all = Vec::new();
        for chunk in urls.chunks(50) {
            let tasks: Vec<_> = chunk
                .iter()
                .map(|u| {
                    self.http.get_text_with_headers(
                        u,
                        None,
                        Some(UA_MIGU),
                        &[("appCode", "miguvideo_default_h5")],
                    )
                })
                .collect();
            let results = futures::future::join_all(tasks).await;
            for r in results {
                match r {
                    Ok(ct) => match decrypt_barrage(&ct) {
                        Ok(plain) => {
                            if let Ok(v) = serde_json::from_str::<Value>(&plain) {
                                if let Some(res) = v
                                    .get("body")
                                    .and_then(|b| b.get("result"))
                                    .and_then(|r| r.as_array())
                                {
                                    for it in res {
                                        if let Some(c) = parse_comment(it) {
                                            all.push(c);
                                        }
                                    }
                                }
                            }
                        }
                        Err(e) => tracing::warn!("[migu] 分片解密失败: {}", e),
                    },
                    Err(e) => tracing::warn!("[migu] 分片下载失败: {}", e),
                }
            }
        }
        Ok(all)
    }

    async fn fetch_content_info(&self, id: &str) -> Result<Value> {
        let url = format!("{}/{}/1", CONTENT_INFO, id);
        let text = self.http.get_text(&url, None, Some(UA_PC)).await?;
        Ok(serde_json::from_str(&text)?)
    }
}

// ==================== 辅助函数 ====================

/// 派生咪咕网关 AES key：base64(DEFAULT_GATEWAY_KEY) 得到 32 字节，逐字节做 nibble 替换。
fn gateway_key() -> [u8; 32] {
    const SUB: [u8; 16] = [3, 5, 7, 0, 15, 10, 13, 1, 11, 14, 4, 6, 9, 12, 8, 2];
    let src = base64::engine::general_purpose::STANDARD
        .decode(DEFAULT_GATEWAY_KEY)
        .expect("invalid gateway key");
    debug_assert_eq!(src.len(), 32);
    let mut key = [0u8; 32];
    for (i, b) in src.iter().take(32).enumerate() {
        key[i] = (SUB[(b >> 4) as usize] << 4) | SUB[(b & 0x0f) as usize];
    }
    key
}

/// base64 密文 -> AES-256-ECB 解密 -> 去 PKCS7 -> UTF-8 明文 JSON
fn decrypt_barrage(cipher_b64: &str) -> Result<String> {
    let compact: String = cipher_b64.chars().filter(|c| !c.is_whitespace()).collect();
    let cipher = base64::engine::general_purpose::STANDARD
        .decode(compact.as_bytes())
        .map_err(|e| anyhow!("[migu] base64 decode error: {}", e))?;
    if cipher.is_empty() || cipher.len() % 16 != 0 {
        return Err(anyhow!("[migu] bad cipher length {}", cipher.len()));
    }
    let key = gateway_key();
    let mut dec = Aes256EcbDec::new_from_slice(&key)
        .map_err(|e| anyhow!("[migu] cipher init error: {}", e))?;
    // ECB：逐 16 字节块独立解密
    let mut plain = Vec::with_capacity(cipher.len());
    for block in cipher.chunks_exact(16) {
        let mut out = GenericArray::clone_from_slice(block);
        dec.decrypt_block_mut(&mut out);
        plain.extend_from_slice(&out);
    }
    // 去 PKCS#7 padding
    if let Some(&pad) = plain.last() {
        let pad = pad as usize;
        if (1..=16).contains(&pad) && plain[plain.len() - pad..].iter().all(|&b| b == pad as u8) {
            plain.truncate(plain.len() - pad);
        }
    }
    String::from_utf8(plain).map_err(|e| anyhow!("[migu] utf8 error: {}", e))
}

fn str_val(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(|x| x.as_str().map(|s| s.to_string()))
        .filter(|s| !s.is_empty())
}

fn num_or_str(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn time_to_second(t: &str) -> u64 {
    let parts: Vec<u64> = t
        .split(':')
        .map(|p| p.trim().parse::<u64>().unwrap_or(0))
        .collect();
    match parts.len() {
        3 => parts[0] * 3600 + parts[1] * 60 + parts[2],
        2 => parts[0] * 60 + parts[1],
        1 => parts[0],
        _ => 0,
    }
}

/// 6 位 hex 颜色（如 FBFFFF）转十进制 int，无效返回白色
fn hex_to_int(hex: &str) -> i64 {
    if hex.len() != 6 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return 0xffffff;
    }
    i64::from_str_radix(hex, 16).unwrap_or(0xffffff)
}

/// 解析单条弹幕：playtime（秒）、textcolor（hex）、msg、uid、praiseCount、SPointY（位置）
fn parse_comment(it: &Value) -> Option<Comment> {
    let text = str_val(it, "msg")?;
    let time = num_or_str(it.get("playtime"))
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);
    let color = str_val(it, "textcolor")
        .map(|s| hex_to_int(&s))
        .unwrap_or(0xffffff) as i32;
    let mut mode = 1i32;
    // SPointY：0 顶端 / 2 底部（原版 type=6 为滚动）
    if let Some(pos) = num_or_str(it.get("SPointY")) {
        match pos.as_str() {
            "0" => mode = 5, // 顶端
            "2" => mode = 4, // 底部
            _ => {}
        }
    }
    let user_id = num_or_str(it.get("uid"));
    let like = num_or_str(it.get("praiseCount")).and_then(|s| s.parse::<i64>().ok());
    let cid = num_or_str(it.get("cid"));
    Some(Comment {
        cid,
        text,
        time,
        mode,
        color,
        user_id,
        like,
        source: None,
        p: None,
        m: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gateway_key_length() {
        assert_eq!(gateway_key().len(), 32);
    }

    #[test]
    fn test_decrypt_barrage_known() {
        // 用实测拿到的第一段密文验证解密出 result 结构
        let ct = "JC+ssUOw2pdJ5AAPHofIXIGfii6fufgztv6qaxe5nyVDLrlLYrwj1AI/alkv8v4tpJWuvdCqRriwI6MD7pLjqgqdasBfhTBUGYTwa3bnC50=";
        let plain = decrypt_barrage(ct).unwrap();
        assert!(plain.contains("\"body\""), "plain={}", plain);
    }

    #[test]
    fn test_hex_to_int() {
        assert_eq!(hex_to_int("FBFFFF"), 0xFBFFFF);
        assert_eq!(hex_to_int("FFFFFF"), 0xffffff);
        assert_eq!(hex_to_int("bad"), 0xffffff);
    }

    #[test]
    fn test_time_to_second() {
        assert_eq!(time_to_second("42:44"), 42 * 60 + 44);
        assert_eq!(time_to_second("1:02:03"), 3600 + 120 + 3);
        assert_eq!(time_to_second("03:30"), 210);
    }
}
