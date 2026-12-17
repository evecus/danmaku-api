//! QuickJS 扩展层：把 JS 当作「脚本扩展」而非「运行时」。
//!
//! QuickJS 引擎不是 Send/Sync（单线程），因此采用 actor 模式：
//! 引擎独占一个专用线程，外部通过 channel 发送命令并等待结果。
//!
//! 设计要点（与"用 QuickJS 替代整个 Node"的根本区别）：
//! - Rust 宿主提供全部系统能力（网络、文件、缓存、日志）
//! - JS 只负责纯逻辑：自定义源 URL 拼装、结果解析、标题映射规则
//! - 用户写几行 JS 即可扩展新弹幕源，无需重启/重编译 Rust 主程序

use anyhow::Result;
use rquickjs::{Context, Function, Runtime};
use std::path::PathBuf;
use tokio::sync::{mpsc, oneshot};

type MapResult = Result<Option<String>>;
type LoadResult = Result<usize>;

enum Command {
    LoadScripts(PathBuf, oneshot::Sender<LoadResult>),
    MapTitle(String, oneshot::Sender<MapResult>),
    Shutdown,
}

/// 供外部使用的句柄（轻量、可克隆、Send+Sync），内部通过 channel 与 JS 线程通信。
#[derive(Clone)]
pub struct JsExtension {
    tx: mpsc::Sender<Command>,
}

impl JsExtension {
    pub fn new() -> Result<Self> {
        let (tx, mut rx) = mpsc::channel::<Command>(64);

        // 专用线程：QuickJS 引擎在此独占运行
        std::thread::Builder::new()
            .name("quickjs-worker".into())
            .spawn(move || {
                let Ok(engine) = JsEngine::new() else {
                    tracing::error!("QuickJS 引擎初始化失败");
                    return;
                };
                while let Some(cmd) = rx.blocking_recv() {
                    match cmd {
                        Command::LoadScripts(dir, reply) => {
                            let _ = reply.send(engine.load_scripts(&dir));
                        }
                        Command::MapTitle(title, reply) => {
                            let _ = reply.send(engine.map_title(&title));
                        }
                        Command::Shutdown => break,
                    }
                }
                tracing::info!("QuickJS worker 退出");
            })?;

        Ok(Self { tx })
    }

    pub async fn load_scripts(&self, dir: &std::path::Path) -> LoadResult {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(Command::LoadScripts(dir.to_path_buf(), reply_tx))
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        reply_rx.await.map_err(|e| anyhow::anyhow!(e.to_string()))?
    }

    pub async fn map_title(&self, title: &str) -> MapResult {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(Command::MapTitle(title.to_string(), reply_tx))
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        reply_rx.await.map_err(|e| anyhow::anyhow!(e.to_string()))?
    }
}

/// 真正的 JS 引擎，只在 worker 线程内使用。
struct JsEngine {
    runtime: Runtime,
    context: Context,
}

impl JsEngine {
    fn new() -> Result<Self> {
        let runtime = Runtime::new()?;
        let context = Context::full(&runtime)?;
        {
            let ctx = context.with(|ctx| {
                let globals = ctx.globals();
                // 宿主注入：JS 可调 host_log() 写日志
                globals.set(
                    "host_log",
                    Function::new(ctx.clone(), |msg: String| {
                        tracing::debug!("[js] {}", msg);
                    })?,
                )?;
                // 宿主注入：标题归一化
                globals.set(
                    "host_normalize",
                    Function::new(ctx.clone(), |s: String| -> String {
                        s.trim().to_lowercase()
                    })?,
                )?;
                Ok::<(), rquickjs::Error>(())
            });
            ctx?;
        }
        Ok(Self { runtime, context })
    }

    fn load_scripts(&self, dir: &std::path::Path) -> LoadResult {
        let mut loaded = 0usize;
        if !dir.exists() {
            return Ok(0);
        }
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("js") {
                continue;
            }
            let code = std::fs::read_to_string(&path)?;
            self.context.with(|ctx| {
                ctx.eval::<(), _>(code.as_bytes())?;
                Ok::<(), rquickjs::Error>(())
            })?;
            loaded += 1;
            tracing::info!("已加载 JS 扩展脚本: {:?}", path);
        }
        Ok(loaded)
    }

    fn map_title(&self, title: &str) -> MapResult {
        self.context.with(|ctx| {
            let globals = ctx.globals();
            let func: Option<Function> = globals.get("mapTitle")?;
            match func {
                Some(f) => {
                    let r: String = f.call((title.to_string(),))?;
                    Ok(Some(r))
                }
                None => Ok(None),
            }
        })
    }
}
