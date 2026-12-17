use serde::Deserialize;
use std::path::Path;

/// danmaku-api 运行时配置（TOML 格式）。
///
/// - 指定配置：`danmaku-api -c config.toml`
/// - 默认运行：`./danmaku-api`（不读任何文件，全部使用下面 Default 中的值）
///
/// 所有字段都可以省略；缺省字段自动取 Default 中的值。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    pub token: String,
    pub port: u16,
    /// 出站代理地址，如 "127.0.0.1:1080" 或 "http://127.0.0.1:1080"。
    /// 留空（默认）表示不使用代理，所有弹幕搜索/抓取请求直连。
    pub proxy: String,
    /// 代理直连回退：配置了 proxy 且此值为 true（默认）时，
    /// 代理连不通（拒连/连接超时）自动回退直连，60 秒后再尝试恢复代理。
    pub proxy_fallback: bool,
    pub source_order: Vec<String>,
    pub search_cache_minutes: u64,
    pub comment_cache_minutes: u64,
    /// 搜索时单个平台的最长等待秒数：超时的平台直接跳过，不拖累其它平台。0 表示不限制。
    pub search_timeout_secs: u64,
    pub output_format: String,
    /// 弹幕颜色转换：white（默认，全部白色）/ default（保留源站颜色）。
    /// 对齐原版 CONVERT_COLOR，用户原版使用 white。
    pub convert_color: String,
    // ==== 标题/剧集匹配相关 ====
    pub title_noise_filter: String,
    /// TOML 中写成二维数组，如：[["别名", "标准名"], ["又一名", "标准名"]]
    pub title_mapping_table: Vec<(String, String)>,
    pub strict_title_match: bool,
    pub episode_title_filter: bool,
    // ==== 多源合并相关 ====
    pub merge_enabled: bool,
    pub merge_min_match_ratio: f64,
    pub merge_group_minute: u64,
    // ==== 匹配/合并进阶规则（原始文本，运行时解析）====
    pub danmu_offset: String,
    pub auto_match_mapping_table: String,
    pub custom_merge_rules: String,
    // ==== Cookie / 管理鉴权 ====
    /// B站 Cookie（用于访问大会员/登录可见内容），注入所有 bilibili.com 请求。
    pub bilibili_cookie: String,
    /// 系统管理接口（/api/cookie/* 等）专用 token；留空则管理接口一律拒绝（默认关闭）。
    /// 出于安全不再回退到普通 token，避免 token 泄露导致管理接口被接管。
    pub admin_token: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            token: "dm1234".into(),
            port: 9321,
            proxy: String::new(),
            proxy_fallback: true,
            source_order: vec![
                "douban".into(),
                "360".into(),
                "renren".into(),
                "hanjutv".into(),
            ],
            search_cache_minutes: 3,
            comment_cache_minutes: 10,
            search_timeout_secs: 8,
            output_format: "json".into(),
            convert_color: "white".into(),
            title_noise_filter: String::new(),
            title_mapping_table: vec![],
            strict_title_match: false,
            episode_title_filter: true,
            merge_enabled: true,
            merge_min_match_ratio: 0.15,
            merge_group_minute: 1,
            danmu_offset: String::new(),
            auto_match_mapping_table: String::new(),
            custom_merge_rules: String::new(),
            bilibili_cookie: String::new(),
            admin_token: String::new(),
        }
    }
}

impl Config {
    /// 从指定 TOML 文件加载配置。文件不存在或解析失败时回退到默认值。
    pub fn load(path: &Path) -> Self {
        if !path.exists() {
            tracing::warn!("配置文件 {} 不存在，使用默认配置", path.display());
            return Config::default();
        }
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!("读取配置文件 {} 失败: {}，使用默认配置", path.display(), e);
                return Config::default();
            }
        };
        match toml::from_str::<Config>(&text) {
            Ok(cfg) => cfg,
            Err(e) => {
                tracing::warn!("解析配置文件 {} 失败: {}，使用默认配置", path.display(), e);
                Config::default()
            }
        }
    }

    /// 校验请求路径中的 token 是否合法。
    /// 强制鉴权：无论默认 token 还是自定义 token，都必须在请求中显式携带正确 token，
    /// 不再允许默认 token 时免 token 直接访问。
    pub fn token_ok(&self, token: Option<&str>) -> bool {
        match token {
            None => false,
            Some(t) => t == self.token,
        }
    }

    /// 返回规范化后的出站代理地址；未配置（留空）返回 None。
    /// 兼容三种写法：
    ///   proxy = "127.0.0.1:1080"                → http://127.0.0.1:1080
    ///   proxy = "http://127.0.0.1:1080"         → 原样
    ///   proxy = "socks5://127.0.0.1:1080"       → 原样
    pub fn proxy_url(&self) -> Option<String> {
        let s = self.proxy.trim();
        if s.is_empty() {
            return None;
        }
        if s.contains("://") {
            Some(s.to_string())
        } else {
            Some(format!("http://{}", s))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_self_contained() {
        let c = Config::default();
        assert_eq!(c.token, "dm1234");
        assert_eq!(c.port, 9321);
        assert!(c.merge_enabled);
    }

    #[test]
    fn toml_partial_uses_defaults() {
        let c: Config = toml::from_str("token = \"abc\"\nport = 1234\n").unwrap();
        assert_eq!(c.token, "abc");
        assert_eq!(c.port, 1234);
        // 未写出的字段走 Default
        assert_eq!(c.proxy, "");
        assert_eq!(c.search_cache_minutes, 3);
        assert!(c.title_mapping_table.is_empty());
    }

    #[test]
    fn proxy_url_normalization() {
        // 未配置 → 不使用代理
        let c: Config = toml::from_str("proxy = \"\"").unwrap();
        assert_eq!(c.proxy_url(), None);
        let c: Config = toml::from_str("").unwrap();
        assert_eq!(c.proxy_url(), None);
        // 纯 host:port → 自动补 http://
        let c: Config = toml::from_str("proxy = \"127.0.0.1:1080\"").unwrap();
        assert_eq!(c.proxy_url(), Some("http://127.0.0.1:1080".into()));
        // 带协议 → 原样保留
        let c: Config = toml::from_str("proxy = \"socks5://127.0.0.1:1080\"").unwrap();
        assert_eq!(
            c.proxy_url(),
            Some("socks5://127.0.0.1:1080".into())
        );
        // 旧版配置项 proxy_port 已移除，忽略不报错
        let c: Config = toml::from_str("proxy_port = 5321").unwrap();
        assert_eq!(c.proxy_url(), None);
        // 回退开关默认开启，可显式关闭
        let c: Config = toml::from_str("proxy_fallback = false").unwrap();
        assert!(!c.proxy_fallback);
        let c = Config::default();
        assert!(c.proxy_fallback);
    }

    #[test]
    fn toml_title_mapping_table() {
        let c: Config = toml::from_str(
            "title_mapping_table = [[\"别名\", \"标准名\"], [\"另一个\", \"标准名2\"]]",
        )
        .unwrap();
        assert_eq!(c.title_mapping_table.len(), 2);
        assert_eq!(c.title_mapping_table[0], ("别名".into(), "标准名".into()));
    }
}
