//! 基础设施模块。
//!
//! 统一放置配置、日志、重试、路径与通用工具，供下载/解析/UI 层复用。

pub mod app_update;
pub mod book_id;
pub mod book_paths;
pub mod config;
pub mod context;
pub mod cooldown_retry;
pub mod download_history;
pub mod json_extract;
pub mod logging;
pub mod novel_updates;
pub mod self_update;
pub mod startup_config;
