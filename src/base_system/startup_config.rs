use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use clap::ValueEnum;
use tracing::{info, warn};

use super::config::{ConfigLoad, create_config, load_or_create, read_config};
use super::context::Config;
use super::logging::redact_log_endpoints;

const RECOVERED_FILE_NAME: &str = "config.recovered.yml";

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum RecoveryChoice {
    Defaults,
    Trust,
    SaveDefaults,
}

pub struct ConfigSession {
    pub config: Config,
    pub path: Option<PathBuf>,
}

impl ConfigSession {
    pub fn load(path: PathBuf, requested: Option<RecoveryChoice>) -> Result<Option<Self>> {
        let recovered_path = path.with_file_name(RECOVERED_FILE_NAME);
        let path_display = display_path(&path);
        'check_original: loop {
            let mut original = read_config::<Config>(&path);
            let original_missing = original
                .as_ref()
                .is_err_and(|err| err.has_io_kind(io::ErrorKind::NotFound));

            if original_missing {
                if let Some(session) = Self::load_recovered(&recovered_path) {
                    return Ok(Some(session));
                }
                original = load_or_create(&path);
            }

            let candidate = match original {
                Ok(ConfigLoad::Ready(config)) => return Ok(Some(Self::saved(config, &path))),
                Ok(ConfigLoad::NeedsTrust(config, reason)) => {
                    let reason = redact_log_endpoints(&reason.to_string());
                    warn!(target: "config", path = %path_display, error = %reason, "配置权限需要确认");
                    eprintln!(
                        "配置文件可读取，但访问权限异常或无法核实。\n{path_display}\n{reason}"
                    );
                    Some(config)
                }
                Err(err) => {
                    report_recovery_error("配置文件无法加载", &err);
                    None
                }
            };

            if let Some(choice) = requested {
                return Self::apply_choice(choice, candidate.as_ref(), &recovered_path).map(Some);
            }
            if !original_missing && let Some(session) = Self::load_recovered(&recovered_path) {
                return Ok(Some(session));
            }

            if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
                let trust_hint = if candidate.is_some() {
                    "\n确认此文件可信时，可传入 --config-recovery trust 本次使用其配置。"
                } else {
                    ""
                };
                return Err(anyhow!(
                    "当前终端无法交互。可传入 --config-recovery defaults 临时启动，或传入 --config-recovery save-defaults 保存默认配置。{trust_hint}"
                ));
            }

            loop {
                let result = match prompt_recovery(candidate.is_some())? {
                    RecoveryAction::Exit => {
                        info!(target: "config", "用户退出配置恢复");
                        return Ok(None);
                    }
                    RecoveryAction::Retry => continue 'check_original,
                    RecoveryAction::Use(choice) => {
                        Self::apply_choice(choice, candidate.as_ref(), &recovered_path)
                    }
                    RecoveryAction::Import => {
                        let Some(source) =
                            read_input("请输入你信任的 YAML 配置文件路径（回车取消）> ")?
                        else {
                            continue;
                        };
                        let source = source
                            .strip_prefix('"')
                            .and_then(|path| path.strip_suffix('"'))
                            .unwrap_or(&source);
                        Self::import(Path::new(source), &recovered_path)
                    }
                };
                match result {
                    Ok(session) => return Ok(Some(session)),
                    Err(err) => report_recovery_error("配置恢复失败", &err),
                }
            }
        }
    }

    fn saved(config: Config, path: &Path) -> Self {
        Self {
            config,
            path: Some(path.to_path_buf()),
        }
    }

    fn load_recovered(path: &Path) -> Option<Self> {
        let path_display = display_path(path);
        match read_config(path) {
            Ok(ConfigLoad::Ready(config)) => {
                info!(target: "config", path = %path_display, "已加载恢复配置");
                eprintln!("已加载恢复配置。\n{path_display}");
                Some(Self::saved(config, path))
            }
            Ok(ConfigLoad::NeedsTrust(_, reason)) => {
                let detail = redact_log_endpoints(&reason.to_string());
                warn!(target: "config", path = %path_display, error = %detail, "恢复配置权限异常");
                eprintln!("恢复配置权限异常，已跳过此文件。\n{path_display}\n{detail}");
                None
            }
            Err(err) => {
                if !err.has_io_kind(io::ErrorKind::NotFound) {
                    report_recovery_error("恢复配置无法加载", &err);
                }
                None
            }
        }
    }

    fn apply_choice(
        choice: RecoveryChoice,
        candidate: Option<&Config>,
        recovered_path: &Path,
    ) -> Result<Self> {
        let config = match choice {
            RecoveryChoice::Defaults => Config::default(),
            RecoveryChoice::Trust => candidate.cloned().ok_or_else(|| {
                anyhow!(
                    "无法载入此配置文件。可传入 --config-recovery defaults 使用临时默认配置启动。"
                )
            })?,
            RecoveryChoice::SaveDefaults => {
                return Self::save_recovered(Config::default(), recovered_path);
            }
        };

        info!(target: "config", ?choice, "已使用临时配置启动");
        eprintln!("已使用临时配置启动。原配置文件不会被修改，本次设置在退出后不保留。");
        Ok(Self { config, path: None })
    }

    fn import(source: &Path, recovered_path: &Path) -> Result<Self> {
        let config = match read_config(source)? {
            ConfigLoad::Ready(config) | ConfigLoad::NeedsTrust(config, _) => config,
        };
        Self::save_recovered(config, recovered_path)
    }

    fn save_recovered(config: Config, path: &Path) -> Result<Self> {
        let path_display = display_path(path);
        if let Err(err) = create_config(&config, path) {
            if err.has_io_kind(io::ErrorKind::AlreadyExists) {
                return Err(anyhow!("恢复配置文件已存在，未覆盖。\n{path_display}"));
            }
            return Err(err.into());
        }
        info!(target: "config", path = %path_display, "已保存恢复配置");
        eprintln!(
            "已保存恢复配置。以后启动时优先读取原配置，原配置不可用时使用此文件。\n{path_display}"
        );
        Ok(Self::saved(config, path))
    }
}

enum RecoveryAction {
    Use(RecoveryChoice),
    Import,
    Retry,
    Exit,
}

fn prompt_recovery(can_trust: bool) -> io::Result<RecoveryAction> {
    eprintln!("1. 本次使用默认配置");
    if can_trust {
        eprintln!("2. 信任此文件，本次使用其配置");
    }
    eprintln!("3. 用默认设置创建恢复配置");
    eprintln!("4. 从可信来源导入配置");
    eprintln!("5. 重新检查原配置");
    eprintln!("0. 退出，保留原配置文件");
    loop {
        let line = read_input("请选择（回车退出）> ")?;
        match line.as_deref() {
            None | Some("0") => return Ok(RecoveryAction::Exit),
            Some("1") => return Ok(RecoveryAction::Use(RecoveryChoice::Defaults)),
            Some("2") if can_trust => return Ok(RecoveryAction::Use(RecoveryChoice::Trust)),
            Some("3") => return Ok(RecoveryAction::Use(RecoveryChoice::SaveDefaults)),
            Some("4") => return Ok(RecoveryAction::Import),
            Some("5") => return Ok(RecoveryAction::Retry),
            _ => eprintln!("请输入列表中的选项编号。"),
        }
    }
}

fn read_input(prompt: &str) -> io::Result<Option<String>> {
    eprint!("{prompt}");
    io::stderr().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let line = line.trim();
    Ok((!line.is_empty()).then(|| line.to_owned()))
}

fn display_path(path: &Path) -> String {
    redact_log_endpoints(&path.display().to_string())
}

fn report_recovery_error(message: &str, err: &dyn std::fmt::Display) {
    let detail = redact_log_endpoints(&err.to_string());
    warn!(target: "config", error = %detail, "{message}");
    eprintln!("{message}。\n{detail}");
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::base_system::config::{ConfigSpec, save_session_config};

    #[test]
    fn program_written_config_reopens_without_recovery() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let original = dir.path().join(Config::FILE_NAME);
        let first = ConfigSession::load(original.clone(), None)?.expect("new config");
        assert_eq!(first.path.as_deref(), Some(original.as_path()));
        let mut config = first.config;
        config.max_workers += 1;
        save_session_config(&config, first.path.as_deref())?;
        let reopened = ConfigSession::load(original.clone(), None)?.expect("saved config");
        assert_eq!(reopened.path.as_deref(), Some(original.as_path()));
        assert_eq!(reopened.config.max_workers, config.max_workers);
        Ok(())
    }

    #[test]
    fn invalid_config_can_run_on_isolated_defaults() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let original = dir.path().join(Config::FILE_NAME);
        let bad_yaml = "max_workers: [";
        fs::write(&original, bad_yaml)?;

        let refused = ConfigSession::load(original.clone(), Some(RecoveryChoice::Trust));
        assert!(refused.is_err());
        let session = ConfigSession::load(original.clone(), Some(RecoveryChoice::Defaults))?
            .expect("session using defaults");
        assert_eq!(session.config.max_workers, Config::default().max_workers);
        assert!(session.path.is_none());

        let mut updated = session.config.clone();
        updated.max_workers += 1;
        save_session_config(&updated, session.path.as_deref())?;
        assert_eq!(fs::read_to_string(&original)?, bad_yaml);
        Ok(())
    }

    #[test]
    fn saved_fallback_persists_until_the_original_is_restored() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let original = dir.path().join(Config::FILE_NAME);
        let recovered = dir.path().join(RECOVERED_FILE_NAME);
        let bad_yaml = "max_workers: [";
        fs::write(&original, bad_yaml)?;

        let session = ConfigSession::load(original.clone(), Some(RecoveryChoice::SaveDefaults))?
            .expect("saved recovery config");
        assert_eq!(session.path.as_deref(), Some(recovered.as_path()));
        let mut config = session.config;
        config.max_workers += 1;
        save_session_config(&config, session.path.as_deref())?;
        assert_eq!(fs::read_to_string(&original)?, bad_yaml);

        let reopened = ConfigSession::load(original.clone(), None)?.expect("fallback config");
        assert_eq!(reopened.path.as_deref(), Some(recovered.as_path()));
        assert_eq!(reopened.config.max_workers, config.max_workers);

        fs::remove_file(&original)?;
        let reopened = ConfigSession::load(original.clone(), None)?.expect("fallback config");
        assert_eq!(reopened.path.as_deref(), Some(recovered.as_path()));
        assert!(!original.exists());

        create_config(&Config::default(), &original)?;
        let reopened = ConfigSession::load(original.clone(), None)?.expect("restored config");
        assert_eq!(reopened.path.as_deref(), Some(original.as_path()));
        assert_eq!(reopened.config.max_workers, Config::default().max_workers);
        assert!(recovered.is_file());
        Ok(())
    }

    #[test]
    fn imports_a_readable_backup_without_overwriting_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("backup.yml");
        let recovered = dir.path().join(RECOVERED_FILE_NAME);
        let yaml = "max_workers: 7\n";
        fs::write(&source, yaml)?;
        let session = ConfigSession::import(&source, &recovered)?;
        assert_eq!(session.config.max_workers, 7);
        assert_eq!(session.path.as_deref(), Some(recovered.as_path()));

        fs::write(&source, "max_workers: 8\n")?;
        assert!(ConfigSession::import(&source, &recovered).is_err());
        assert_eq!(fs::read_to_string(&source)?, "max_workers: 8\n");
        let reopened = ConfigSession::load_recovered(&recovered).expect("imported config");
        assert_eq!(reopened.config.max_workers, 7);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn readable_config_with_unexpected_permissions_requires_trust() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir()?;
        let original = dir.path().join(Config::FILE_NAME);
        fs::write(&original, "max_workers: 7\n")?;
        fs::set_permissions(&original, fs::Permissions::from_mode(0o644))?;

        let defaults = ConfigSession::load(original.clone(), Some(RecoveryChoice::Defaults))?
            .expect("session using defaults");
        assert_eq!(defaults.config.max_workers, Config::default().max_workers);
        let trusted = ConfigSession::load(original.clone(), Some(RecoveryChoice::Trust))?
            .expect("session using trusted settings");
        assert_eq!(trusted.config.max_workers, 7);
        assert!(trusted.path.is_none());
        assert_eq!(fs::metadata(&original)?.permissions().mode() & 0o777, 0o644);
        assert_eq!(fs::read_to_string(&original)?, "max_workers: 7\n");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn recovery_does_not_follow_or_replace_config_symlinks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("other.yml");
        fs::write(&target, "max_workers: 7\n")?;
        let original = dir.path().join(Config::FILE_NAME);
        std::os::unix::fs::symlink(&target, &original)?;

        assert!(ConfigSession::load(original.clone(), Some(RecoveryChoice::Trust)).is_err());
        let fallback = ConfigSession::load(original.clone(), Some(RecoveryChoice::Defaults))?
            .expect("fallback session");
        assert!(fallback.path.is_none());
        let recovered = dir.path().join(RECOVERED_FILE_NAME);
        std::os::unix::fs::symlink(&target, &recovered)?;
        assert!(ConfigSession::load_recovered(&recovered).is_none());
        assert!(ConfigSession::import(&original, &recovered).is_err());
        assert!(ConfigSession::load(original.clone(), Some(RecoveryChoice::SaveDefaults)).is_err());
        assert_eq!(fs::read_link(original)?, target);
        assert_eq!(fs::read_link(recovered)?, target);
        assert_eq!(fs::read_to_string(target)?, "max_workers: 7\n");
        Ok(())
    }
}
