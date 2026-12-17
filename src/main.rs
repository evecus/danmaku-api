mod rules;
mod api;
mod config;
mod http_client;
mod matcher;
mod merger;
mod models;
mod quickjs_extension;
mod sources;
mod t2s_table;

use api::{build_router, make_app_state};
use config::Config;
use quickjs_extension::JsExtension;
use std::path::{Path, PathBuf};

/// 解析命令行参数：
///   danmaku-api -c config.toml   /   danmaku-api --config config.toml
///   danmaku-api                 （不带参数，全部使用默认值）
fn parse_config_arg() -> Option<PathBuf> {
    let mut args = std::env::args().skip(1);
    let mut path = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-c" | "--config" => match args.next() {
                Some(v) => path = Some(PathBuf::from(v)),
                None => eprintln!("警告: -c 未指定配置文件路径，将使用默认配置"),
            },
            _ => {
                if let Some(v) = arg.strip_prefix("--config=") {
                    path = Some(PathBuf::from(v));
                } else if let Some(v) = arg.strip_prefix("-c=") {
                    path = Some(PathBuf::from(v));
                } else {
                    eprintln!("忽略未知参数: {}", arg);
                }
            }
        }
    }
    path
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    // 只有显式 -c 时才读取配置文件；否则不读任何文件，全部使用默认值。
    let config_path = parse_config_arg();
    let cfg = match &config_path {
        Some(p) => Config::load(p),
        None => Config::default(),
    };
    tracing::info!(
        "配置加载完成: port={} proxy={} token={} sources={:?} config={}",
        cfg.port,
        cfg.proxy.as_str().is_empty().then_some("<未配置，直连>").unwrap_or(&cfg.proxy),
        cfg.token,
        cfg.source_order,
        config_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<defaults>".into())
    );

    sources::set_search_timeout_secs(cfg.search_timeout_secs);

    // 初始化 QuickJS 扩展层，加载自定义脚本（若存在）
    let js = JsExtension::new()?;
    let script_dir = Path::new("/opt/dammu/scripts_js");
    let n = js.load_scripts(script_dir).await?;
    tracing::info!("加载 JS 扩展脚本 {} 个", n);

    // Cookie 在线保存时回写同一份 TOML；默认运行时仅内存生效，不落盘。
    let state = make_app_state(cfg.clone(), js, config_path.unwrap_or_default());
    let app = build_router(state);

    let addr = format!("0.0.0.0:{}", cfg.port);
    tracing::info!("danmaku-api 监听 http://{}", addr);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}
