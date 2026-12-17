//! HTTP 客户端层：对齐 danmu_api 的 httpGet/httpPost 行为。
//! - 统一 UA / Referer
//! - 超时 / 重试
//! - 返回文本或 JSON，交由各源解析

use anyhow::{anyhow, Result};
use reqwest::header::{HeaderMap, HeaderValue, CONTENT_TYPE, REFERER, USER_AGENT};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 回退直连后的保持时长（秒）：期间不再尝试代理，避免每个请求都白等代理超时。
const DIRECT_FALLBACK_HOLD_SECS: u64 = 60;

pub const UA_PC: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
pub const UA_MAC: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/91.0.4472.124 Safari/537.36";

/// 共享的 B 站 Cookie。保存后即时生效，无需重启。
pub type SharedCookie = Arc<RwLock<String>>;

#[derive(Clone)]
pub struct HttpClient {
    /// 主通道 client（配置代理时 = 代理通道；未配置 = 直连）
    client: reqwest::Client,
    /// 直连兜底 client：仅当配置了代理且启用回退时存在
    direct_client: Option<reqwest::Client>,
    /// 直连兜底生效截止时间（unix 秒）；0 表示当前走主通道。
    /// 代理故障回退直连成功后置为 now+60，60 秒后再自动尝试恢复代理。
    /// 用 Arc 使多个 HttpClient 克隆共享同一份回退状态。
    direct_until: Arc<AtomicU64>,
    timeout: Duration,
    retries: u32,
    /// B站 Cookie（仅注入 *.bilibili.com / biliapi 请求）
    bilibili_cookie: SharedCookie,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl HttpClient {
    pub fn new() -> Result<Self> {
        Self::with_cookie(Arc::new(RwLock::new(String::new())))
    }

    /// 构造时绑定共享 Cookie（应用_state 持有同一个 Arc，便于运行时更新）。
    pub fn with_cookie(bilibili_cookie: SharedCookie) -> Result<Self> {
        Self::with_cookie_and_proxy(bilibili_cookie, None, false)
    }

    /// 同 with_cookie，但可指定出站代理（弹幕搜索/抓取全部走该代理）。
    /// proxy=None 时不使用任何代理（包括环境变量里的 HTTP_PROXY 等），强制直连。
    /// fallback=true 且配置了代理时，代理连不通（拒连/连接超时）自动回退直连。
    pub fn with_cookie_and_proxy(
        bilibili_cookie: SharedCookie,
        proxy: Option<&str>,
        fallback: bool,
    ) -> Result<Self> {
        let mut builder = reqwest::Client::builder()
            // 上游站点 (腾讯 / 爱奇艺等) 在跨境 / 晚高峰线路上较慢, 15s 容易误判超时而丢段.
            .timeout(Duration::from_secs(25))
            .connect_timeout(Duration::from_secs(10))
            .gzip(true)
            .brotli(true);
        let mut direct_client = None;
        match proxy {
            Some(url) => {
                tracing::info!("HTTP 出站代理已启用: {}", url);
                // Proxy::all 对 https 走 CONNECT，兼容 mixed（HTTP+SOCKS）入站端口
                builder = builder.proxy(reqwest::Proxy::all(url)?);
                if fallback {
                    let direct = reqwest::Client::builder()
                        .timeout(Duration::from_secs(25))
                        .connect_timeout(Duration::from_secs(10))
                        .gzip(true)
                        .brotli(true)
                        .no_proxy()
                        .build()?;
                    tracing::info!("代理直连回退已启用：代理连不通时自动直连（保持 60 秒）");
                    direct_client = Some(direct);
                }
            }
            None => {
                tracing::info!("未配置代理，弹幕请求直连");
                // 显式忽略系统环境变量代理，保证「不配置就是不使用」
                builder = builder.no_proxy();
            }
        }
        let client = builder.build()?;
        Ok(Self {
            client,
            direct_client,
            direct_until: Arc::new(AtomicU64::new(0)),
            timeout: Duration::from_secs(25),
            retries: 2,
            bilibili_cookie,
        })
    }

    /// 统一出站入口：优先走主通道（代理）。
    /// - 直连兜底生效期内：直接走直连，直连也连不通再退回代理；
    /// - 主通道为连接类错误（代理拒连/连接超时）且启用了回退：本次请求改走直连，
    ///   成功后 60 秒内后续请求直接走直连，之后自动恢复尝试代理。
    /// 注意：只对"代理本身连不通"回退；上游站返回 HTTP 错误/响应慢不触发回退。
    pub async fn send_req(
        &self,
        url: &str,
        build: impl Fn(&reqwest::Client) -> reqwest::RequestBuilder,
    ) -> Result<reqwest::Response> {
        // 兜底生效期内：先试直连
        if self.direct_until.load(Ordering::Relaxed) > now_secs() {
            if let Some(direct) = &self.direct_client {
                match build(direct).send().await {
                    Ok(resp) => return Ok(resp),
                    Err(e) => {
                        tracing::warn!("直连兜底也失败({})，改走代理: {}", e, url);
                        self.direct_until.store(0, Ordering::Relaxed);
                        return build(&self.client).send().await.map_err(anyhow::Error::from);
                    }
                }
            }
        }
        match build(&self.client).send().await {
            Ok(resp) => Ok(resp),
            Err(e) => {
                if let Some(direct) = &self.direct_client {
                    if e.is_connect() {
                        tracing::warn!("代理连不通({})，本次请求回退直连: {}", e, url);
                        match build(direct).send().await {
                            Ok(resp) => {
                                // 直连可用：60 秒内后续请求直接走直连，之后自动尝试恢复代理
                                self.direct_until.store(
                                    now_secs() + DIRECT_FALLBACK_HOLD_SECS,
                                    Ordering::Relaxed,
                                );
                                return Ok(resp);
                            }
                            Err(e2) => {
                                return Err(anyhow!("proxy: {}; direct: {}", e, e2));
                            }
                        }
                    }
                }
                Err(e.into())
            }
        }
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
            match self.send_req(url, |c| c.get(url).headers(headers.clone())).await {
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
        let resp = self.send_req(url, |c| c.get(url).headers(headers.clone())).await?;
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
        let resp = self.send_req(url, |c| c.get(url).headers(headers.clone())).await?;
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
        let resp = self.send_req(url, |c| c.get(url).headers(headers.clone())).await?;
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
        let resp = self
            .send_req(url, |c| c.post(url).headers(headers.clone()).body(body.to_string()))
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
        let resp = self.send_req(url, |c| c.post(url).headers(headers.clone()).body(body.to_string())).await?;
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
