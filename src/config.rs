use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    io::Write,
    path::{Path, PathBuf},
};

pub const MASK: &str = "********";

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Settings {
    pub api_key: String,
    pub sid_cookie: String,
    pub custom_paths: Vec<String>,
}

impl Settings {
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read(path) {
            Ok(data) => {
                serde_json::from_slice(&data).context("Invalid configuration JSON; file preserved")
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).context("Cannot read configuration"),
        }
    }

    pub fn public(&self, root: &Path) -> serde_json::Value {
        serde_json::json!({
            "api_key": if self.api_key.is_empty() { "" } else { MASK },
            "has_key": !self.api_key.is_empty(),
            "sid_cookie": if self.sid_cookie.is_empty() { "" } else { MASK },
            "has_sid": !self.sid_cookie.is_empty(),
            "custom_paths": if self.custom_paths.is_empty() {
                vec![root.to_string_lossy().into_owned()]
            } else { self.custom_paths.clone() },
            "headless": true,
        })
    }

    pub fn update(&mut self, patch: SettingsPatch) {
        if let Some(key) = patch.api_key.filter(|key| key != MASK) {
            self.api_key = key.trim().to_owned();
        }
        if let Some(cookie) = patch.sid_cookie.filter(|cookie| cookie != MASK) {
            self.sid_cookie = cookie.trim().to_owned();
        }
        if let Some(paths) = patch.custom_paths {
            self.custom_paths = paths;
        }
    }
}

#[derive(Deserialize)]
pub struct SettingsPatch {
    pub api_key: Option<String>,
    pub sid_cookie: Option<String>,
    pub custom_paths: Option<Vec<String>>,
}

pub fn private_directory(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub fn save(path: &Path, settings: &Settings) -> Result<()> {
    let parent = path
        .parent()
        .context("Configuration has no parent directory")?;
    private_directory(parent)?;
    // NamedTempFile is created with mode 0600 on Unix, before writing secrets.
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(&mut temporary, settings)?;
    temporary.flush()?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

pub fn filename(name: &str) -> Result<()> {
    let stem = name.split('.').next().unwrap_or("").to_uppercase();
    let reserved = ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str())
        || (1..=9).any(|n| stem == format!("COM{n}") || stem == format!("LPT{n}"));
    if name.is_empty()
        || name.len() > 200
        || name == "."
        || name == ".."
        || name.ends_with(['.', ' '])
        || reserved
        || name
            .chars()
            .any(|c| c.is_control() || "\\/<>:\"|?*".contains(c))
    {
        bail!("Invalid filename: use a plain filename without path separators");
    }
    Ok(())
}

pub fn destination(root: &Path, directory: &str, name: &str) -> Result<PathBuf> {
    filename(name)?;
    let requested = if directory.is_empty() {
        root.to_path_buf()
    } else {
        let path = Path::new(directory);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            root.join(path)
        }
    };
    // Walk one component at a time: never create directories outside the root,
    // including when a parent is a symlink.
    let relative = requested
        .strip_prefix(root)
        .context("Destination must be inside the downloads directory")?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        match component {
            std::path::Component::Normal(part) => {
                current.push(part);
                match std::fs::symlink_metadata(&current) {
                    Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                        bail!("Destination contains a link or is not a directory")
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        std::fs::create_dir(&current)?
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            std::path::Component::CurDir => {}
            _ => bail!("Destination cannot leave the downloads directory"),
        }
    }
    let target = current.join(name);
    if std::fs::symlink_metadata(&target).is_ok() {
        bail!("Destination already exists; existing file preserved");
    }
    Ok(target)
}
