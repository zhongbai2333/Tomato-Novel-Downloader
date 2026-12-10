//! 配置文件读写与带注释生成。

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_yaml::Value;
use thiserror::Error;

#[cfg(windows)]
#[path = "config_permissions_windows.rs"]
mod windows_permissions;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("io error at {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("invalid YAML at {path}{location}")]
    Parse { path: PathBuf, location: String },
    #[error("validation error: {0}")]
    Validation(String),
}

impl ConfigError {
    pub(super) fn has_io_kind(&self, kind: io::ErrorKind) -> bool {
        matches!(self, Self::Io { source, .. } if source.kind() == kind)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct FieldMeta {
    pub name: &'static str,
    pub description: &'static str,
}

pub trait ConfigSpec: Serialize + DeserializeOwned + Default {
    const FILE_NAME: &'static str;
    fn fields() -> &'static [FieldMeta];
}

pub enum ConfigLoad<T> {
    Ready(T),
    NeedsTrust(T, ConfigAccessWarning),
}

#[derive(Debug, Error)]
pub enum ConfigAccessWarning {
    #[error("config permissions do not match the private policy")]
    NotPrivate,
    #[error("could not verify private config permissions: {0}")]
    Unverified(io::Error),
}

pub fn load_or_create<T: ConfigSpec>(path: &Path) -> Result<ConfigLoad<T>, ConfigError> {
    match read_config(path) {
        Ok(loaded) => Ok(loaded),
        Err(ConfigError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            let config = T::default();
            match create_config(&config, path) {
                Ok(()) => Ok(ConfigLoad::Ready(config)),
                Err(ConfigError::Io { source, .. })
                    if source.kind() == io::ErrorKind::AlreadyExists =>
                {
                    read_config(path)
                }
                Err(err) => Err(err),
            }
        }
        Err(err) => Err(err),
    }
}

pub(super) fn read_config<T: ConfigSpec>(path: &Path) -> Result<ConfigLoad<T>, ConfigError> {
    let (raw, access) = read_regular_config(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let user_yaml: Value = serde_yaml::from_str(&raw).map_err(|source| ConfigError::Parse {
        path: path.to_path_buf(),
        location: source.location().map_or_else(String::new, |location| {
            format!(" (line {}, column {})", location.line(), location.column())
        }),
    })?;
    let mut merged = serde_yaml::to_value(T::default())
        .map_err(|err| ConfigError::Validation(err.to_string()))?;
    merge_values(&mut merged, user_yaml);

    // Serde diagnostics may include the rejected value, which can be an API token.
    let config = serde_yaml::from_value(merged).map_err(|_| {
        ConfigError::Validation(format!(
            "unexpected configuration value type at {}",
            path.display()
        ))
    })?;
    Ok(match access {
        Ok(true) => ConfigLoad::Ready(config),
        Ok(false) => ConfigLoad::NeedsTrust(config, ConfigAccessWarning::NotPrivate),
        Err(err) => ConfigLoad::NeedsTrust(config, ConfigAccessWarning::Unverified(err)),
    })
}

pub(super) fn create_config<T: ConfigSpec>(config: &T, path: &Path) -> Result<(), ConfigError> {
    write_config(config, path, false)
}

pub fn save_session_config<T: ConfigSpec>(
    config: &T,
    path: Option<&Path>,
) -> Result<(), ConfigError> {
    if let Some(path) = path {
        write_config(config, path, true)?;
    }
    Ok(())
}

fn write_config<T: ConfigSpec>(config: &T, path: &Path, replace: bool) -> Result<(), ConfigError> {
    ensure_parent(path)?;
    let yaml = generate_yaml_with_comments(config)?;
    let dir = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let write = || -> io::Result<()> {
        #[cfg(windows)]
        let mut tmp = tempfile::Builder::new().make_in(dir, windows_permissions::create)?;
        #[cfg(not(windows))]
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        #[cfg(windows)]
        windows_permissions::restrict(tmp.as_file())?;
        #[cfg(not(windows))]
        restrict_config_permissions(tmp.as_file())?;
        tmp.write_all(yaml.as_bytes())?;
        tmp.as_file().sync_all()?;
        if replace {
            tmp.persist(path).map_err(|err| err.error)?;
        } else {
            tmp.persist_noclobber(path).map_err(|err| err.error)?;
        }
        Ok(())
    };
    write().map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })
}

fn read_regular_config(path: &Path) -> io::Result<(String, io::Result<bool>)> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "configuration path must be a regular file",
        ));
    }
    #[cfg(windows)]
    let mut file = windows_permissions::open(path)?;
    #[cfg(not(windows))]
    let mut file = {
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        options.open(path)?
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "configuration path must be a regular file",
        ));
    }
    #[cfg(windows)]
    let access = {
        windows_permissions::validate_regular(&metadata)?;
        windows_permissions::is_private(&file)
    };
    #[cfg(unix)]
    let access = {
        use std::os::unix::fs::MetadataExt;
        // geteuid takes no inputs and returns the identity used for file access.
        Ok(metadata.mode() & 0o077 == 0 && metadata.uid() == unsafe { libc::geteuid() })
    };
    #[cfg(not(any(windows, unix)))]
    let access = Ok(true);
    let mut raw = String::new();
    file.read_to_string(&mut raw)?;
    Ok((raw, access))
}

#[cfg(not(windows))]
fn restrict_config_permissions(file: &fs::File) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = file.metadata()?.permissions();
        if permissions.mode() & 0o777 != 0o600 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
    }
    #[cfg(not(unix))]
    let _ = file;
    Ok(())
}

pub fn generate_yaml_with_comments<T: ConfigSpec>(config: &T) -> Result<String, ConfigError> {
    let value =
        serde_yaml::to_value(config).map_err(|err| ConfigError::Validation(err.to_string()))?;
    let mapping = match value {
        Value::Mapping(map) => map,
        _ => {
            return Err(ConfigError::Validation(
                "config must serialize to a mapping".to_string(),
            ));
        }
    };

    let mut lines = Vec::new();
    for field in T::fields() {
        if !field.description.is_empty() {
            lines.push(format!("# {}", field.description.replace('\n', "\n# ")));
        }
        let key = Value::String(field.name.to_string());
        let val = mapping.get(&key).cloned().unwrap_or(Value::Null);
        let yaml_line = serde_yaml::to_string(&serde_yaml::Mapping::from_iter([(key, val)]))
            .map_err(|err| ConfigError::Validation(err.to_string()))?;
        lines.push(yaml_line.trim().to_string());
    }

    Ok(lines.join("\n"))
}

fn merge_values(default: &mut Value, user: Value) {
    match (default, user) {
        (Value::Mapping(dest), Value::Mapping(src)) => {
            for (key, user_val) in src {
                if let Some(dest_val) = dest.get_mut(&key) {
                    merge_values(dest_val, user_val);
                } else {
                    dest.insert(key, user_val);
                }
            }
        }
        (dest, Value::Sequence(src_seq)) => {
            *dest = Value::Sequence(src_seq);
        }
        (dest, Value::Tagged(tagged)) => {
            *dest = Value::Tagged(tagged);
        }
        (dest, other) => {
            *dest = other;
        }
    }
}

fn ensure_parent(path: &Path) -> Result<(), ConfigError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|source| ConfigError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    Ok(())
}
