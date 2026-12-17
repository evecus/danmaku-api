//! HTTP 客户端层：对齐 danmu_api 的 httpGet/httpPost 行为。
//! - 统一 UA / Referer
//! - 超时 / 重试
//! - 返回文本或 JSON，交由各源解析

use anyhow::{anyhow, Result};
use reqwest::header::{HeaderMap, HeaderValue, CONTENT_TYPE, REFERER, USER_AGENT};
use std::sync::{Arc, RwLock};
use std::time::Duration;

pub const UA_PC: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
pub const UA_MAC: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/91.0.4472.124 Safari/537.36";

/// 共享的 B 站 Cookie。保存后即时生效，无需重启。
pub type SharedCookie = Arc<RwLock<String>>;

#[derive(Clone)]
pub struct HttpClient {
    client: reqwest::Client,
    timeout: Duration,
    retries: u32,
    /// B站 Cookie（仅注入 *.bilibili.com / biliapi 请求）
    bilibili_cookie: SharedCookie,
}

impl HttpClient {
    pub fn new() -> Result<Self> {
        Self::with_cookie(Arc::new(RwLock::new(String::new())))
    }

    /// 构造时绑定共享 Cookie（应用_state 持有同一个 Arc，便于运行时更新）。
    pub fn with_cookie(bilibili_cookie: SharedCookie) -> Result<Self> {
        let client = reqwest::Client::builder()
            // 上游站点 (腾讯 / 爱奇艺等) 在跨境 / 晚高峰线路上较慢, 15s 容易误判超时而丢段.
            .timeout(Duration::from_secs(25))
            .connect_timeout(Duration::from_secs(10))
            .gzip(true)
            .brotli(true)
            .build()?;
        Ok(Self {
            client,
            timeout: Duration::from_secs(25),
            retries: 2,
            bilibili_cookie,
        })
    }

    /// 返回共享 Cookie 句柄，供管理接口读写。
    pub fn cookie_handle(&self) -> SharedCookie {
        self.bilibili_cookie.clone()
    }

    /// 是否为需要注入 B 站 Cookie 的域名。
    fn is_bilibili(url: &str) -> bool {
        url.contains("bilibili.com") || url.contains("biliapi.net") || url.contains("biliintl.com")
    }

    /// 按域名把 Cookie 注入请求头。
    fn apply_cookie(&self, headers: &mut HeaderMap, url: &str) {
        if Self::is_bilibili(url) {
            if let Ok(cookie) = self.bilibili_cookie.read() {
                if !cookie.is_empty() {
                    if let Ok(v) = HeaderValue::from_str(&cookie) {
                        headers.insert(reqwest::header::COOKIE, v);
                    }
                }
            }
        }
    }

    /// GET 请求，返回响应文本
    pub async fn get_text(&self, url: &str, referer: Option<&str>, ua: Option<&str>) -> Result<String> {
        let mut last_err = None;
        for _ in 0..=self.retries {
            let mut headers = HeaderMap::new();
            headers.insert(USER_AGENT, HeaderValue::from_str(ua.unwrap_or(UA_PC))?);
            if let Some(r) = referer {
                headers.insert(REFERER, HeaderValue::from_str(r)?);
            }
            self.apply_cookie(&mut headers, url);
            match self.client.get(url).headers(headers).send().await {
                Ok(resp) => {
                    if !resp.status().is_success() {
                        last_err = Some(anyhow!("HTTP {}", resp.status()));
                        continue;
                    }
                    return Ok(resp.text().await?);
                }
                Err(e) => last_err = Some(anyhow!(e.to_string())),
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("request failed")))
    }

    /// GET 文本，附带自定义请求头（如咪咕弹幕的 appCode），并按域名注入 Cookie。
    pub async fn get_text_with_headers(
        &self,
        url: &str,
        referer: Option<&str>,
        ua: Option<&str>,
        extra: &[(&str, &str)],
    ) -> Result<String> {
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_str(ua.unwrap_or(UA_PC))?);
        if let Some(r) = referer {
            headers.insert(REFERER, HeaderValue::from_str(r)?);
        }
        for (k, v) in extra {
            if let (Ok(name), Ok(val)) = (
                reqwest::header::HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                headers.insert(name, val);
            }
        }
        self.apply_cookie(&mut headers, url);
        let resp = self.client.get(url).headers(headers).send().await?;
        if !resp.status().is_success() {
            return Err(anyhow!("HTTP {}", resp.status()));
        }
        Ok(resp.text().await?)
    }

    /// GET 请求，返回原始字节（用于 protobuf / 压缩数据）
    pub async fn get_bytes(&self, url: &str, referer: Option<&str>, ua: Option<&str>) -> Result<Vec<u8>> {
        self.get_bytes_with_headers(url, referer, ua, &[]).await
    }

    /// GET 原始字节，附带自定义请求头（如 B 站弹幕段的 Content-Type），并按域名注入 Cookie。
    pub async fn get_bytes_with_headers(
        &self,
        url: &str,
        referer: Option<&str>,
        ua: Option<&str>,
        extra: &[(&str, &str)],
    ) -> Result<Vec<u8>> {
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_str(ua.unwrap_or(UA_PC))?);
        if let Some(r) = referer {
            headers.insert(REFERER, HeaderValue::from_str(r)?);
        }
        for (k, v) in extra {
            if let (Ok(name), Ok(val)) = (
                reqwest::header::HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                headers.insert(name, val);
            }
        }
        self.apply_cookie(&mut headers, url);
        let resp = self.client.get(url).headers(headers).send().await?;
        if !resp.status().is_success() {
            return Err(anyhow!("HTTP {}", resp.status()));
        }
        Ok(resp.bytes().await?.to_vec())
    }

    /// GET 文本，使用「指定 Cookie」而非共享 Cookie（供 Cookie 验证接口用）。
    /// cookie=Some 时覆盖；referer / ua 可选。
    pub async fn get_text_with_cookie(
        &self,
        url: &str,
        cookie: Option<&str>,
        referer: Option<&str>,
        ua: Option<&str>,
    ) -> Result<String> {
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_str(ua.unwrap_or(UA_PC))?);
        if let Some(r) = referer {
            headers.insert(REFERER, HeaderValue::from_str(r)?);
        }
        if let Some(c) = cookie {
            if !c.is_empty() {
                headers.insert(reqwest::header::COOKIE, HeaderValue::from_str(c)?);
            }
        }
        let resp = self.client.get(url).headers(headers).send().await?;
        if !resp.status().is_success() {
            return Err(anyhow!("HTTP {}", resp.status()));
        }
        Ok(resp.text().await?)
    }

    /// POST JSON 请求，返回响应文本
    pub async fn post_json(&self, url: &str, body: &str, extra_headers: &[(&str, &str)]) -> Result<String> {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(USER_AGENT, HeaderValue::from_str(UA_PC)?);
        headers.insert(REFERER, HeaderValue::from_static("https://v.qq.com/"));
        for (k, v) in extra_headers {
            if let (Ok(name), Ok(val)) = (
                reqwest::header::HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                headers.insert(name, val);
            }
        }
        let resp = self.client
            .post(url)
            .headers(headers)
            .body(body.to_string())
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(anyhow!("HTTP {}", resp.status()));
        }
        Ok(resp.text().await?)
    }

    /// POST form-urlencoded（优酷 mtop 弹幕接口需要）
    pub async fn post_form(&self, url: &str, body: &str, cookie: &str, referer: Option<&str>, ua: Option<&str>) -> Result<String> {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/x-www-form-urlencoded"));
        headers.insert(USER_AGENT, HeaderValue::from_str(ua.unwrap_or(UA_PC))?);
        if !cookie.is_empty() {
            headers.insert(reqwest::header::COOKIE, HeaderValue::from_str(cookie)?);
        }
        if let Some(r) = referer {
            headers.insert(REFERER, HeaderValue::from_str(r)?);
        }
        let resp = self.client.post(url).headers(headers).body(body.to_string()).send().await?;
        if !resp.status().is_success() {
            return Err(anyhow!("HTTP {}", resp.status()));
        }
        Ok(resp.text().await?)
    }

    /// 暴露底层 client（需要读取响应头如 set-cookie 时使用）
    pub fn client_for_cookie(&self) -> &reqwest::Client {
        &self.client
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_bilibili_domain() {
        assert!(HttpClient::is_bilibili("https://api.bilibili.com/x/web-interface/nav"));
        assert!(HttpClient::is_bilibili("https://api.bilibili.com/x/v2/dm/web/seg.so"));
        assert!(HttpClient::is_bilibili("https://app.bilibili.com/x/v2/search"));
        assert!(HttpClient::is_bilibili("https://api.biliapi.net/x"));
        assert!(!HttpClient::is_bilibili("https://api.qq.com/search"));
        assert!(!HttpClient::is_bilibili("https://www.iqiyi.com/"));
    }

    #[test]
    fn test_shared_cookie_update() {
        let shared: SharedCookie = Arc::new(RwLock::new(String::new()));
        let http = HttpClient::with_cookie(shared.clone()).unwrap();
        assert_eq!(http.cookie_handle().read().unwrap().as_str(), "");
        *shared.write().unwrap() = "SESSDATA=x; bili_jct=y".to_string();
        // 管理接口更新共享句柄后，HttpClient 侧立即可见
        assert_eq!(
            http.cookie_handle().read().unwrap().as_str(),
            "SESSDATA=x; bili_jct=y"
        );
    }
}
