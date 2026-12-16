use serde::{Deserialize, Serialize};
use std::{fs, io, io::Write, path::Path};

pub const DEFAULT_CHECK_INTERVAL_SECONDS: u32 = 300;

// Preserve the existing single-path API and SQLite field. A newline separates
// roots, since neither provider accepts control characters in paths.
pub fn monitor_roots(value: &str) -> impl Iterator<Item = &str> {
    value.lines().map(str::trim).filter(|line| !line.is_empty())
}

pub fn normalize_monitors(value: &str) -> String {
    monitor_roots(value).collect::<Vec<_>>().join("\n")
}

fn validate_monitors(value: &str, valid: impl Fn(&str) -> bool) -> Result<(), &'static str> {
    let mut roots = Vec::<&Path>::new();
    for name in monitor_roots(value) {
        if !name.starts_with('/') || name.len() > 4096 || !valid(name) {
            return Err("invalidMonitorDirectory");
        }
        let path = Path::new(name);
        for root in &roots {
            if root.starts_with(path) || path.starts_with(root) {
                return Err("overlappingMonitors");
            }
            if root.file_name() == path.file_name() {
                return Err("conflictingMonitors");
            }
        }
        roots.push(path);
    }
    if roots.is_empty() {
        return Err("invalidMonitorDirectory");
    }
    Ok(())
}

#[derive(Clone)]
pub struct BaiduSettings {
    pub bduss: String,
    pub stoken: String,
    pub monitor_directory: String,
    pub check_interval_seconds: u32,
    pub delete_after_download: bool,
    pub delete_on_remove: bool,
}

impl Default for BaiduSettings {
    fn default() -> Self {
        Self {
            bduss: String::new(),
            stoken: String::new(),
            monitor_directory: String::new(),
            check_interval_seconds: DEFAULT_CHECK_INTERVAL_SECONDS,
            delete_after_download: false,
            delete_on_remove: false,
        }
    }
}

impl BaiduSettings {
    pub fn logout(&mut self) {
        self.bduss.clear();
        self.stoken.clear();
    }

    pub fn has_tokens(&self) -> bool {
        !self.bduss.trim().is_empty() && !self.stoken.trim().is_empty()
    }

    pub fn ready(&self) -> bool {
        self.validate().is_ok()
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if !self.has_tokens()
            || [&self.bduss, &self.stoken].iter().any(|token| {
                token.len() > 4096 || token.chars().any(|c| c.is_whitespace() || c.is_control())
            })
        {
            return Err("invalidTokens");
        }
        validate_monitors(&self.monitor_directory, |path| {
            !path.chars().any(char::is_control)
                && !path.split('/').any(|part| matches!(part, "." | ".."))
                && !path.contains(['*', '?', '[', ']', '\\'])
        })?;
        if self.check_interval_seconds == 0 {
            return Err("invalidCheckInterval");
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
pub enum Language {
    #[default]
    #[serde(rename = "zh-CN")]
    Chinese,
    #[serde(rename = "en")]
    English,
}

impl Language {
    pub fn code(self) -> &'static str {
        match self {
            Self::Chinese => "zh-CN",
            Self::English => "en",
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GeneralSettings {
    pub download_directory: String,
    pub language: Language,
    pub base_url: String,
}

impl Default for GeneralSettings {
    fn default() -> Self {
        Self {
            download_directory: "/downloads".to_owned(),
            language: Language::default(),
            base_url: "/".to_owned(),
        }
    }
}

impl GeneralSettings {
    pub fn validate(&self) -> Result<(), &'static str> {
        if !Path::new(&self.download_directory).starts_with("/downloads")
            || self.download_directory.len() > 4096
            || self.download_directory.chars().any(char::is_control)
            || self
                .download_directory
                .split('/')
                .any(|part| matches!(part, "." | ".."))
        {
            return Err("invalidDownloadDirectory");
        }
        Ok(())
    }

    pub fn prepare_destination(&self) -> io::Result<()> {
        prepare_under(Path::new("/downloads"), Path::new(&self.download_directory))
    }
}

pub fn prepare_under(root: &Path, destination: &Path) -> io::Result<()> {
    if !root.is_absolute() || root.canonicalize()? != root {
        return Err(io::Error::other("Invalid download root"));
    }
    let mut path = root.to_path_buf();
    let relative = destination.strip_prefix(&path).map_err(io::Error::other)?;
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(io::Error::other("Invalid download directory"));
        };
        path.push(name);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(io::Error::other(
                    "Download directory is not a real directory",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => fs::create_dir(&path)?,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

pub fn normalize_base_url(value: &str) -> Result<&str, &'static str> {
    if value == "/" {
        return Ok(value);
    }
    let base = value.strip_suffix('/').unwrap_or(value);
    if base.len() > 256
        || !base.strip_prefix('/').is_some_and(|path| {
            path.split('/').all(|segment| {
                !matches!(segment, "" | "." | "..")
                    && segment
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"-._~".contains(&byte))
            })
        })
    {
        return Err("invalidBaseUrl");
    }
    Ok(base)
}

#[derive(Clone)]
pub struct Settings {
    pub general: GeneralSettings,
    pub baidu: BaiduSettings,
    pub xunlei: XunleiSettings,
}

pub fn save_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("Missing configuration directory"))?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

#[derive(Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct XunleiSettings {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub auth_version: u64,
    #[serde(default)]
    pub captcha_token: String,
    #[serde(default)]
    pub workers: Option<u8>,
    #[serde(default)]
    pub local_device: bool,
    pub device_id: String,
    pub client_id: String,
    pub monitor_directory: String,
    pub check_interval_seconds: u32,
    pub delete_after_download: bool,
    pub delete_on_remove: bool,
}

impl XunleiSettings {
    pub fn logout(&mut self) {
        self.auth_version = self.auth_version.wrapping_add(1);
        self.access_token.clear();
        self.refresh_token.clear();
        // Device and public client identifiers are reused on the next login.
        self.captcha_token.clear();
        self.account_id = None;
        self.expires_at = None;
    }

    pub fn has_tokens(&self) -> bool {
        !self.access_token.is_empty() || !self.refresh_token.is_empty()
    }

    pub fn workers(&self) -> u8 {
        self.workers.unwrap_or(8)
    }

    // Only the service can set account binding, expiry and credential revision.
    pub fn merge(&mut self, old: &Self, clear_refresh: bool) {
        let refresh_login = !clear_refresh
            && !self.refresh_token.trim().is_empty()
            && self.access_token.trim().is_empty();
        self.local_device = old.local_device;
        self.device_id = old.device_id.clone();
        for (value, saved) in [
            (&mut self.access_token, &old.access_token),
            (&mut self.client_id, &old.client_id),
        ] {
            *value = if value.trim().is_empty() {
                saved.clone()
            } else {
                value.trim().to_owned()
            };
        }
        // A rejected, never-bound bearer must not block an explicit refresh-only login.
        if refresh_login && (old.account_id.is_none() || self.client_id != old.client_id) {
            self.access_token.clear();
        }
        self.access_token = self
            .access_token
            .strip_prefix("Bearer ")
            .unwrap_or(&self.access_token)
            .to_owned();
        self.monitor_directory = normalize_monitors(&self.monitor_directory);
        let new_identity = self.access_token != old.access_token
            || self.device_id != old.device_id
            || self.client_id != old.client_id;
        self.workers = self.workers.or(old.workers);
        self.captcha_token = if new_identity {
            String::new()
        } else {
            old.captcha_token.clone()
        };
        self.refresh_token = self.refresh_token.trim().to_owned();
        if clear_refresh {
            self.refresh_token.clear();
        } else if self.refresh_token.is_empty() && !new_identity {
            self.refresh_token = old.refresh_token.clone();
        }
        self.account_id = if new_identity && !refresh_login {
            None
        } else {
            old.account_id.clone()
        };
        self.expires_at = if new_identity || self.refresh_token != old.refresh_token {
            None
        } else {
            old.expires_at
        };
        let changed = new_identity || self.refresh_token != old.refresh_token;
        self.auth_version = old.auth_version.wrapping_add(u64::from(changed));
    }

    pub fn apply_web_login(
        &mut self,
        access_token: &str,
        refresh_token: &str,
        client_id: &str,
        device_id: &str,
        captcha_token: Option<&str>,
        expires_at: Option<i64>,
    ) {
        let access = access_token.trim();
        self.access_token = access.strip_prefix("Bearer ").unwrap_or(access).to_owned();
        self.refresh_token = refresh_token.trim().to_owned();
        self.client_id = client_id.trim().to_owned();
        self.device_id = device_id.trim().to_owned();
        self.local_device = true;
        self.captcha_token = captcha_token
            .map(|token| token.trim().to_owned())
            .unwrap_or_default();
        self.expires_at = expires_at;
        self.auth_version = self.auth_version.wrapping_add(1);
    }

    pub fn validate_credentials(&self) -> Result<(), &'static str> {
        if [
            &self.access_token,
            &self.refresh_token,
            &self.captcha_token,
            &self.device_id,
            &self.client_id,
        ]
        .iter()
        .any(|value| value.len() > 4096 || !value.bytes().all(|b| b.is_ascii_graphic()))
            || !self.has_tokens()
            || self.device_id.is_empty()
            || self.client_id.is_empty()
        {
            return Err("invalidXunleiTokens");
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        self.validate_credentials()?;
        if !(1..=16).contains(&self.workers()) {
            return Err("invalidXunleiWorkers");
        }
        if self.check_interval_seconds == 0 {
            return Err("invalidCheckInterval");
        }
        validate_monitors(&self.monitor_directory, |path| {
            path == "/" || path[1..].split('/').all(Self::valid_name)
        })
    }

    pub fn valid_name(name: &str) -> bool {
        !matches!(name, "" | "." | "..")
            && !name.contains(['/', '\\'])
            && !name.chars().any(char::is_control)
            && !name.starts_with(".xunlei-part-")
    }
}
