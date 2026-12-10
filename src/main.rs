//! Tomato Novel Downloader（番茄小说下载器）Rust 实现。
//!
//! 本 crate 负责：配置加载、交互界面（TUI/CLI）、下载调度、内容解析与导出（txt/epub/有声书等）。
//!
//! 代码结构（读代码入口）：
//! - `base_system`：配置/日志/重试/路径等基础设施
//! - `download`：下载流程编排（拉目录、拉内容、冷却/重试等）
//! - `book_parser`：解析与导出（epub/txt/媒体/有声书）
//! - `ui`：TUI 与无 UI（old cli）两套交互
//! - `prewarm_state`：启动预热状态（与 UI 协作显示）

use anyhow::{Result, anyhow};
use clap::Parser;
use std::thread;
#[cfg(feature = "official-api")]
use std::time::Instant;

mod base_system;
mod book_parser;
mod download;
mod network_parser;
mod prewarm_state;
mod third_party;
mod ui;

use base_system::config::ConfigSpec;
use base_system::context::Config;
use base_system::logging::redact_log_endpoints;
use base_system::logging::{LogOptions, LogSystem};
use base_system::startup_config::{ConfigSession, RecoveryChoice};
use tracing::{error, info, warn};

#[cfg(all(feature = "official-api", feature = "no-official-api"))]
compile_error!(
    "features 'official-api' and 'no-official-api' are mutually exclusive; use exactly one"
);

#[cfg(feature = "official-api")]
use tomato_novel_official_api::prewarm_iid;

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Parser)]
#[command(name = "tomato-novel-downloader")]
#[command(about = "Tomato Novel Downloader (Rust TUI)")]
struct Cli {
    /// 启用调试日志输出
    #[arg(long, default_value_t = false)]
    debug: bool,

    /// 启用服务器模式（Web UI）
    #[arg(long, default_value_t = false)]
    server: bool,

    /// Web UI 密码（启用锁模式，防止陌生人使用）
    #[arg(long)]
    password: Option<String>,

    /// 为 Web UI 登录 Cookie 添加 Secure 标志（HTTPS/反代部署建议开启）
    #[arg(long, default_value_t = false)]
    cookie_secure: bool,

    /// 显示版本信息后退出
    #[arg(long, default_value_t = false)]
    version: bool,

    /// 检查并执行程序自更新（从 GitHub Releases 下载并替换当前可执行文件）
    #[arg(long, default_value_t = false)]
    self_update: bool,

    /// 自更新时自动确认（等价于提示输入 Y）
    #[arg(long, default_value_t = false)]
    self_update_yes: bool,

    /// 数据目录路径（用于存放 config.yml 和 logs 等文件，方便 Docker 挂载）
    #[arg(long)]
    data_dir: Option<String>,

    /// 配置异常时，临时使用默认配置、临时信任原配置或保存默认配置
    #[arg(long, value_enum)]
    config_recovery: Option<RecoveryChoice>,

    /// 已禁用：为防止滥用，CLI 模式不再支持新建下载（保留参数仅用于输出友好报错）
    #[arg(long, hide = true)]
    download: Option<String>,

    /// 更新指定 book_id 的已下载小说（非交互模式）
    #[arg(long)]
    update: Option<String>,

    /// 非交互模式下失败章节重试一次
    #[arg(long, default_value_t = false)]
    retry_failed: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    if cli.version {
        println!("Tomato Novel Downloader v{}", VERSION);
        return Ok(());
    }

    let data_dir = cli.data_dir.as_ref().map(std::path::Path::new);
    let _log = init_logging(cli.debug, data_dir)?;
    // Record errors before the log guard flushes and archives the session.
    run(cli).map_err(|err| {
        let detail = redact_log_endpoints(&format!("{err:#}"));
        error!(target: "startup", error = %detail, "程序因错误退出");
        anyhow!(detail)
    })
}

fn run(cli: Cli) -> Result<()> {
    let data_dir = cli.data_dir.as_ref().map(std::path::Path::new);

    if cli.self_update {
        use base_system::self_update::SelfUpdateOutcome;

        println!("正在检查程序更新…");
        match base_system::self_update::check_for_updates(VERSION, cli.self_update_yes) {
            Ok(SelfUpdateOutcome::UpToDate) => println!("已是最新版本，无需更新"),
            Ok(SelfUpdateOutcome::Skipped) => println!("已跳过自更新"),
            Ok(SelfUpdateOutcome::UpdateLaunched) => println!("更新已启动，程序即将重启"),
            Err(err) => {
                let message = redact_log_endpoints(&format!("自更新失败: {err:#}"));
                tracing::warn!(target: "self_update", "{message}");
                return Err(anyhow!(message));
            }
        }
        return Ok(());
    }

    if cli.download.is_some() && cli.update.is_some() {
        return Err(anyhow!("--download 和 --update 不能同时使用"));
    }

    // 启动时强制热更新（仅当 SHA256 不同且 tag 相同）。
    // 例外：cargo run/开发态运行时跳过。
    if let Err(err) = base_system::self_update::check_hotfix_and_apply(VERSION) {
        let detail = redact_log_endpoints(&format!("{err:#}"));
        warn!(target: "self_update", error = %detail, "启动时检查热更新失败，继续启动");
    }

    prewarm_state::mark_prewarm_start();
    thread::spawn(|| {
        #[cfg(feature = "official-api")]
        {
            let started = Instant::now();
            // 注意：这里只应“预热/确保可用”，不得在每次启动时强制更换 IID。
            // `prewarm_iid()` 现在会优先复用本地文件缓存，仅在缓存缺失或过期时才注册新的 IID。
            match prewarm_iid() {
                Ok(_) => info!(
                    target: "startup",
                    stage = "iid_prewarm",
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "IID 预热完成"
                ),
                Err(err) => {
                    let safe_error = redact_log_endpoints(&err.to_string());
                    warn!(
                        target: "startup",
                        stage = "iid_prewarm",
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        error = %err,
                        error_debug = ?err,
                        "IID 预热失败"
                    );
                    prewarm_state::mark_prewarm_failed(safe_error);
                    if let Some(message) = prewarm_state::prewarm_error() {
                        warn!(target: "startup", "{message}");
                    }
                    return;
                }
            }
        }

        #[cfg(not(feature = "official-api"))]
        {
            info!(target: "startup", "no-official-api 构建：跳过 IID 预热");
        }
        prewarm_state::mark_prewarm_done();
    });

    let Some(ConfigSession {
        mut config,
        path: config_path,
    }) = ConfigSession::load(config_path_from_data_dir(data_dir), cli.config_recovery)?
    else {
        return Ok(());
    };

    // Handle command-line download/update modes
    if cli.download.is_some() || cli.update.is_some() {
        info!(target: "startup", "当前版本: v{}", VERSION);

        if cli.download.is_some() {
            return Err(anyhow!(
                "出于防滥用考虑，CLI 模式已禁用新建下载；请先使用 Web UI / TUI 下载书籍，后续仅可通过 --update 更新本地已有小说。"
            ));
        }

        if let Some(book_id) = cli.update.as_deref() {
            println!("更新指定书籍 book_id={}", book_id);
            return ui::noui::update_existing_book_non_interactive(
                book_id,
                &config,
                cli.retry_failed,
            );
        }
    }

    if cli.server {
        let password = cli
            .password
            .or_else(|| std::env::var("TOMATO_WEB_PASSWORD").ok());
        let cookie_secure = cli.cookie_secure
            || parse_bool_env("TOMATO_WEB_COOKIE_SECURE")
            || parse_bool_env("TOMATO_COOKIE_SECURE");
        return ui::web::run(&mut config, password, config_path, cookie_secure);
    }

    if config.old_cli {
        info!(target: "startup", "当前版本: v{}", VERSION);
        return ui::noui::run(&mut config, config_path.as_deref());
    }

    match ui::tui::run(config, config_path.clone())? {
        ui::tui::TuiExit::Quit => Ok(()),
        ui::tui::TuiExit::SwitchToOldCli(mut config) => {
            ui::noui::run(&mut config, config_path.as_deref())
        }
    }
}

fn config_path_from_data_dir(data_dir: Option<&std::path::Path>) -> std::path::PathBuf {
    if let Some(dir) = data_dir {
        dir.join(<Config as ConfigSpec>::FILE_NAME)
    } else {
        std::path::PathBuf::from(<Config as ConfigSpec>::FILE_NAME)
    }
}

fn parse_bool_env(key: &str) -> bool {
    std::env::var(key)
        .ok()
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn init_logging(debug: bool, base_dir: Option<&std::path::Path>) -> Result<LogSystem> {
    let opts = LogOptions {
        debug,
        use_color: true,
        archive_on_exit: true,
        console: false,
        broadcast_to_ui: true,
    };
    let err = match LogSystem::init_with_base(opts, base_dir) {
        Ok(log) => return Ok(log),
        Err(err) => redact_log_endpoints(&err.to_string()),
    };
    let fallback = tempfile::Builder::new()
        .prefix("tnd-startup-logs-")
        .tempdir()
        .map_err(|fallback_err| {
            anyhow!("无法打开原日志目录（{err}），也无法创建临时日志目录（{fallback_err}）。")
        })?;
    let log = LogSystem::init_with_base(opts, Some(fallback.path())).map_err(|fallback_err| {
        anyhow!("无法打开原日志目录（{err}）或临时日志目录（{fallback_err}）。")
    })?;
    let path = fallback.keep().join("logs");
    let log_path = redact_log_endpoints(&path.display().to_string());
    eprintln!("原日志目录无法写入，日志已改存到 {log_path}。\n{err}");
    warn!(target: "logging", error = %err, path = %log_path, "已切换到临时日志目录");
    Ok(log)
}
