//! Browser automation and CDP session capture for the official Xunlei web login.
//!
//! Credentials captured from the user's own official web session are kept strictly
//! in memory and redacted from all Debug output and logs.
use base64::Engine;
use chromiumoxide::{
    browser::{Browser, BrowserConfig},
    cdp::browser_protocol::{
        network::{
            EventLoadingFinished, EventRequestWillBeSent, EventResponseReceived,
            GetResponseBodyParams, RequestId,
        },
        page::AddScriptToEvaluateOnNewDocumentParams,
    },
    page::Page,
};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::HashMap,
    env, fmt,
    fs::{DirBuilder, File},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::{Instant, sleep, timeout};
use url::Url;

pub mod sms_login;

pub use sms_login::{
    LaunchOptions, SmsLoginError, SmsLoginSession, SmsSendResult, normalize_phone,
    normalize_sms_code,
};

pub const SITE: &str = "https://pan.xunlei.com/";
const LOGIN_SELECTOR: &str = ".login-page .login-wrap, .login-web iframe";
const DRIVE_SELECTOR: &str = ".files-wrapper, .files-list, .pan-wrapper-content";
const ACCOUNT_SELECTOR: &str = ".aside .user-info, .aside-inner .user-info, .user-info .avatar";
const MAX_FIELD_LEN: usize = 4096;
const INTERACTIVE_TIMEOUT: Duration = Duration::from_secs(600);
const HEADLESS_TIMEOUT: Duration = Duration::from_secs(45);
pub(crate) const DRIVE_CAPTCHA_GRACE: Duration = Duration::from_secs(8);
const CAPTCHA_REFRESH_TIMEOUT: Duration = Duration::from_secs(30);

pub type Result<T> = std::result::Result<T, &'static str>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    LoginRequired,
    DriveVisible,
    Unknown,
}

#[derive(Clone, PartialEq, Eq)]
pub struct CapturedCredentials {
    pub access_token: String,
    pub refresh_token: String,
    pub client_id: String,
    pub device_id: String,
    pub captcha_token: Option<String>,
    pub expires_in: Option<i64>,
}

// Never expose captured tokens or identifiers in debug formatting.
impl fmt::Debug for CapturedCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CapturedCredentials")
            .field("has_access_token", &!self.access_token.is_empty())
            .field("has_refresh_token", &!self.refresh_token.is_empty())
            .field("has_client_id", &!self.client_id.is_empty())
            .field("has_device_id", &!self.device_id.is_empty())
            .field("has_captcha_token", &self.captcha_token.is_some())
            .field("expires_in", &self.expires_in)
            .finish()
    }
}

impl CapturedCredentials {
    pub fn validate(&self) -> Result<()> {
        for field in [
            &self.access_token,
            &self.refresh_token,
            &self.client_id,
            &self.device_id,
        ] {
            if !valid_token(field) {
                return Err("捕获的迅雷网页会话凭据不完整或格式无效");
            }
        }
        if let Some(captcha) = &self.captcha_token
            && !valid_token(captcha)
        {
            return Err("捕获的迅雷验证码令牌格式无效");
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct CaptureOutcome {
    pub state: State,
    pub credentials: Option<CapturedCredentials>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileError {
    InvalidPath,
    CreateFailed,
    OpenFailed,
    InspectFailed,
    InvalidPermissions,
    LockFailed,
    Busy,
}

impl ProfileError {
    pub fn message(self) -> &'static str {
        match self {
            Self::InvalidPath => "专用浏览器目录必须为绝对路径",
            Self::CreateFailed => "无法创建专用浏览器目录",
            Self::OpenFailed => "无法打开专用目录",
            Self::InspectFailed => "无法检查专用目录",
            Self::InvalidPermissions => "专用目录必须属于当前用户且仅本人可访问",
            Self::LockFailed => "无法锁定专用浏览器目录",
            Self::Busy => "浏览器正在使用专用目录，请稍后重试",
        }
    }

    pub fn reason(self) -> &'static str {
        match self {
            Self::InvalidPath => "invalid_path",
            Self::CreateFailed => "create_failed",
            Self::OpenFailed => "open_failed",
            Self::InspectFailed => "inspect_failed",
            Self::InvalidPermissions => "invalid_permissions",
            Self::LockFailed => "lock_failed",
            Self::Busy => "busy",
        }
    }
}

impl fmt::Display for ProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for ProfileError {}

impl From<ProfileError> for &'static str {
    fn from(error: ProfileError) -> Self {
        error.message()
    }
}

pub struct Profile {
    path: PathBuf,
    _lock: File,
}

impl Profile {
    pub fn open(home: &Path) -> std::result::Result<Self, ProfileError> {
        if !home.is_absolute() {
            return Err(ProfileError::InvalidPath);
        }
        Self::open_at(home.join(".download-manager-xunlei"))
    }

    pub fn open_at(path: PathBuf) -> std::result::Result<Self, ProfileError> {
        if !path.is_absolute() {
            return Err(ProfileError::InvalidPath);
        }
        if let Err(err) = DirBuilder::new().mode(0o700).create(&path)
            && err.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(ProfileError::CreateFailed);
        }
        use rustix::fs::{Mode, OFlags, open};
        let lock = File::from(
            open(
                &path,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| ProfileError::OpenFailed)?,
        );
        let meta = lock.metadata().map_err(|_| ProfileError::InspectFailed)?;
        if meta.uid() != rustix::process::geteuid().as_raw()
            || meta.permissions().mode() & 0o077 != 0
        {
            return Err(ProfileError::InvalidPermissions);
        }
        lock.try_lock().map_err(|err| match err {
            std::fs::TryLockError::WouldBlock => ProfileError::Busy,
            std::fs::TryLockError::Error(_) => ProfileError::LockFailed,
        })?;
        Ok(Self { path, _lock: lock })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

pub fn chrome() -> Result<PathBuf> {
    [
        "/usr/bin/google-chrome-stable",
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
    ]
    .into_iter()
    .map(PathBuf::from)
    .find(|p| p.is_file())
    .ok_or("未找到 Chrome 或 Chromium")
}

fn valid_token(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_FIELD_LEN && value.bytes().all(|b| b.is_ascii_graphic())
}

fn clean_token(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim();
    valid_token(trimmed).then(|| trimmed.to_owned())
}

fn strip_bearer(value: &str) -> Option<String> {
    let trimmed = value.trim();
    let token = trimmed
        .strip_prefix("Bearer ")
        .or_else(|| trimmed.strip_prefix("bearer "))
        .unwrap_or(trimmed);
    clean_token(Some(token))
}

pub fn normalize_device_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains('.') && trimmed.len() > 32 {
        let mut parts = trimmed.split('.');
        let _prefix = parts.next();
        if let Some(segment) = parts.next() {
            let truncated: String = segment.chars().take(32).collect();
            if valid_token(&truncated) {
                return Some(truncated);
            }
        }
    }
    clean_token(Some(trimmed))
}

fn is_xunlei_api_host(host: &str) -> bool {
    matches!(
        host,
        "pan.xunlei.com"
            | "api-pan.xunlei.com"
            | "i.xunlei.com"
            | "xluser-ssl.xunlei.com"
            | "xluser2-ssl.xunlei.com"
            | "xluser3-ssl.xunlei.com"
    )
}

pub(crate) fn allowed_api_url(raw: &str, test_origin: Option<&str>) -> Option<Url> {
    let parsed = Url::parse(raw).ok()?;
    if let Some(origin) = test_origin {
        let allowed = Url::parse(origin).ok()?;
        if parsed.origin() == allowed.origin() {
            return Some(parsed);
        }
        return None;
    }
    if parsed.scheme() != "https" {
        return None;
    }
    let host = parsed.host_str()?;
    is_xunlei_api_host(host).then_some(parsed)
}

#[derive(Clone, Copy)]
pub(crate) enum AuthEndpoint {
    Token,
    Captcha,
}

pub(crate) fn classify_endpoint(url: &Url) -> Option<AuthEndpoint> {
    let path = url.path();
    if path.ends_with("/v1/auth/signin/token")
        || path.ends_with("/v1/auth/token")
        || path.ends_with("/v1/auth/oauth2/token")
        || path.ends_with("/v1/auth/signin")
    {
        Some(AuthEndpoint::Token)
    } else if path.ends_with("/v1/shield/captcha/init") {
        Some(AuthEndpoint::Captcha)
    } else {
        None
    }
}

pub(crate) fn is_drive_api_url(url: &Url, test_origin: Option<&str>) -> bool {
    if !url.path().starts_with("/drive/") {
        return false;
    }
    if test_origin.is_some() {
        return true;
    }
    url.host_str() == Some("api-pan.xunlei.com")
}

fn is_login_iframe_url(url: &Url) -> bool {
    url.host_str() == Some("i.xunlei.com")
}

#[derive(Default)]
pub(crate) struct CaptureBuffer {
    auth_access_token: Option<String>,
    auth_refresh_token: Option<String>,
    auth_expires_in: Option<i64>,
    header_access_token: Option<String>,
    drive_client_id: Option<String>,
    drive_device_id: Option<String>,
    drive_captcha_token: Option<String>,
    network_client_id: Option<String>,
    body_client_id: Option<String>,
    network_device_id: Option<String>,
    network_captcha_token: Option<String>,
    storage_client_id: Option<String>,
    storage_access_token: Option<String>,
    storage_refresh_token: Option<String>,
    storage_expires_in: Option<i64>,
    storage_device_id: Option<String>,
    storage_captcha_token: Option<String>,
}

#[derive(Deserialize)]
struct StorageSnapshot {
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    #[serde(default)]
    expires_in: Option<i64>,
    #[serde(default)]
    raw_device_id: String,
    #[serde(default)]
    captcha_token: String,
}

impl CaptureBuffer {
    fn record_request_headers(&mut self, url: &Url, headers: &Value, test_origin: Option<&str>) {
        if is_login_iframe_url(url) {
            return;
        }
        let Some(map) = headers.as_object() else {
            return;
        };
        let is_drive = is_drive_api_url(url, test_origin);
        for (name, value) in map {
            let Some(text) = value.as_str() else {
                continue;
            };
            if name.eq_ignore_ascii_case("x-client-id") {
                if let Some(id) = clean_token(Some(text)) {
                    if is_drive {
                        self.drive_client_id = Some(id.clone());
                    }
                    self.network_client_id = Some(id);
                }
            } else if name.eq_ignore_ascii_case("x-device-id") {
                if let Some(id) = clean_token(Some(text)) {
                    if is_drive {
                        self.drive_device_id = Some(id.clone());
                    }
                    self.network_device_id = Some(id);
                }
            } else if name.eq_ignore_ascii_case("x-captcha-token") {
                if let Some(token) = clean_token(Some(text)) {
                    if is_drive {
                        self.drive_captcha_token = Some(token.clone());
                    }
                    self.network_captcha_token = Some(token);
                }
            } else if name.eq_ignore_ascii_case("authorization")
                && let Some(token) = strip_bearer(text)
            {
                self.header_access_token = Some(token);
            }
        }
    }

    fn record_request_body(&mut self, body: &str) {
        let Ok(data) = serde_json::from_str::<Value>(body) else {
            return;
        };
        if let Some(id) = clean_token(data["client_id"].as_str()) {
            self.body_client_id = Some(id);
        }
    }

    fn record_token_response(&mut self, data: &Value) {
        if let Some(token) = clean_token(data["access_token"].as_str()) {
            self.auth_access_token = Some(token);
        }
        if let Some(token) = clean_token(data["refresh_token"].as_str()) {
            self.auth_refresh_token = Some(token);
        }
        if let Some(expires_in) = data["expires_in"].as_i64().filter(|&n| n > 0) {
            self.auth_expires_in = Some(expires_in);
        }
    }

    fn record_captcha_response(&mut self, data: &Value) {
        let blocked = ["url", "error_url"]
            .iter()
            .any(|key| !data[*key].is_null() && data[*key] != "");
        if blocked {
            return;
        }
        if let Some(token) = clean_token(data["captcha_token"].as_str()) {
            self.network_captcha_token = Some(token);
        }
    }

    fn record_storage(&mut self, snapshot: StorageSnapshot) {
        if let Some(id) = clean_token(Some(&snapshot.client_id)) {
            self.storage_client_id = Some(id);
        }
        if let Some(token) = clean_token(Some(&snapshot.access_token)) {
            self.storage_access_token = Some(token);
        }
        if let Some(token) = clean_token(Some(&snapshot.refresh_token)) {
            self.storage_refresh_token = Some(token);
        }
        if let Some(expires_in) = snapshot.expires_in.filter(|&n| n > 0) {
            self.storage_expires_in = Some(expires_in);
        }
        if let Some(id) = normalize_device_id(&snapshot.raw_device_id) {
            self.storage_device_id = Some(id);
        }
        if let Some(token) = clean_token(Some(&snapshot.captcha_token)) {
            self.storage_captcha_token = Some(token);
        }
    }

    pub(crate) fn has_network_device_id(&self) -> bool {
        self.drive_device_id.is_some() || self.network_device_id.is_some()
    }

    pub(crate) fn has_drive_captcha(&self) -> bool {
        self.drive_captcha_token.is_some()
    }

    pub(crate) fn build(&self) -> Option<CapturedCredentials> {
        let access_token = self
            .auth_access_token
            .clone()
            .or_else(|| self.storage_access_token.clone())
            .or_else(|| self.header_access_token.clone())?;
        let refresh_token = self
            .auth_refresh_token
            .clone()
            .or_else(|| self.storage_refresh_token.clone())?;
        let client_id = self
            .drive_client_id
            .clone()
            .or_else(|| self.storage_client_id.clone())
            .or_else(|| self.network_client_id.clone())
            .or_else(|| self.body_client_id.clone())?;
        let device_id = self
            .drive_device_id
            .clone()
            .or_else(|| self.network_device_id.clone())
            .or_else(|| self.storage_device_id.clone())?;
        let captcha_token = self
            .drive_captcha_token
            .clone()
            .or_else(|| self.storage_captcha_token.clone())
            .or_else(|| self.network_captcha_token.clone());
        let expires_in = self.auth_expires_in.or(self.storage_expires_in);
        let credentials = CapturedCredentials {
            access_token,
            refresh_token,
            client_id,
            device_id,
            captcha_token,
            expires_in,
        };
        credentials.validate().ok().map(|()| credentials)
    }
}

pub(crate) fn state_expression(origin: &str) -> String {
    format!(
        r#"(() => {{
      if (location.origin !== '{origin}') return 0;
      const visible = s => Array.from(document.querySelectorAll(s)).some(e =>
        e.getClientRects().length > 0 && getComputedStyle(e).visibility !== 'hidden');
      return visible('{LOGIN_SELECTOR}') ? 1 : (visible('{DRIVE_SELECTOR}') && visible('{ACCOUNT_SELECTOR}') ? 2 : 0);
    }})()"#
    )
}

pub(crate) fn storage_expression(origin: &str) -> String {
    format!(
        r#"(() => {{
      if (location.origin !== '{origin}') return null;
      let best = null;
      for (let i = 0; i < localStorage.length; i++) {{
        const k = localStorage.key(i);
        if (!k || !k.startsWith('credentials_')) continue;
        const cid = k.slice('credentials_'.length);
        if (!cid) continue;
        try {{
          const v = JSON.parse(localStorage.getItem(k) || 'null');
          if (!v || typeof v !== 'object') continue;
          const at = typeof v.access_token === 'string' ? v.access_token : '';
          const rt = typeof v.refresh_token === 'string' ? v.refresh_token : '';
          const exp = typeof v.expires_in === 'number' && Number.isFinite(v.expires_in) ? Math.trunc(v.expires_in) : null;
          if (!at && !rt) continue;
          if (!best || (rt && !best.refresh_token) || (at && rt && !(best.access_token && best.refresh_token))) {{
            best = {{ client_id: cid, access_token: at, refresh_token: rt, expires_in: exp }};
          }}
        }} catch {{}}
      }}
      const rawDev = localStorage.getItem('deviceid') || '';
      let captcha = '';
      if (best) {{
        for (let i = 0; i < localStorage.length; i++) {{
          const k = localStorage.key(i);
          if (!k || (k !== 'captcha_' + best.client_id && !k.startsWith('captcha_' + best.client_id + '.'))) continue;
          try {{
            const parsed = JSON.parse(localStorage.getItem(k) || 'null');
            if (parsed && typeof parsed.token === 'string' && parsed.token) {{
              captcha = parsed.token;
              break;
            }}
          }} catch {{}}
        }}
      }}
      return {{
        client_id: best ? best.client_id : '',
        access_token: best ? best.access_token : '',
        refresh_token: best ? best.refresh_token : '',
        expires_in: best ? best.expires_in : null,
        raw_device_id: rawDev,
        captcha_token: captcha,
      }};
    }})()"#
    )
}

pub(crate) async fn attach_network_capture(
    page: &Page,
    buffer: Arc<Mutex<CaptureBuffer>>,
    test_origin: Option<String>,
) -> Result<Vec<tokio::task::JoinHandle<()>>> {
    let pending: Arc<Mutex<HashMap<RequestId, AuthEndpoint>>> = Arc::default();

    let mut req_events = page
        .event_listener::<EventRequestWillBeSent>()
        .await
        .map_err(|_| "无法监听浏览器网络请求")?;
    let req_buf = buffer.clone();
    let req_origin = test_origin.clone();
    let req_task = tokio::spawn(async move {
        while let Some(event) = req_events.next().await {
            let Some(url) = allowed_api_url(&event.request.url, req_origin.as_deref()) else {
                continue;
            };
            let mut guard = req_buf.lock().unwrap_or_else(|e| e.into_inner());
            guard.record_request_headers(
                &url,
                event.request.headers.inner(),
                req_origin.as_deref(),
            );
            if matches!(classify_endpoint(&url), Some(AuthEndpoint::Token))
                && let Some(entries) = &event.request.post_data_entries
            {
                let mut raw = Vec::new();
                for entry in entries {
                    if let Some(bytes) = &entry.bytes
                        && let Ok(decoded) = base64::engine::general_purpose::STANDARD
                            .decode(AsRef::<[u8]>::as_ref(bytes))
                    {
                        raw.extend_from_slice(&decoded);
                    }
                }
                if let Ok(body) = std::str::from_utf8(&raw) {
                    guard.record_request_body(body);
                }
            }
        }
    });

    let mut resp_events = page
        .event_listener::<EventResponseReceived>()
        .await
        .map_err(|_| "无法监听浏览器网络响应")?;
    let resp_pending = pending.clone();
    let resp_origin = test_origin.clone();
    let resp_task = tokio::spawn(async move {
        while let Some(event) = resp_events.next().await {
            if !(200..=299).contains(&event.response.status) {
                continue;
            }
            let Some(url) = allowed_api_url(&event.response.url, resp_origin.as_deref()) else {
                continue;
            };
            if let Some(endpoint) = classify_endpoint(&url) {
                let mut guard = resp_pending.lock().unwrap_or_else(|e| e.into_inner());
                guard.insert(event.request_id.clone(), endpoint);
            }
        }
    });

    let mut done_events = page
        .event_listener::<EventLoadingFinished>()
        .await
        .map_err(|_| "无法监听浏览器响应完成事件")?;
    let done_page = page.clone();
    let done_buf = buffer;
    let done_pending = pending;
    let done_task = tokio::spawn(async move {
        while let Some(event) = done_events.next().await {
            let endpoint = {
                let mut guard = done_pending.lock().unwrap_or_else(|e| e.into_inner());
                guard.remove(&event.request_id)
            };
            let Some(endpoint) = endpoint else {
                continue;
            };
            let Ok(Ok(body)) = timeout(
                Duration::from_secs(5),
                done_page.execute(GetResponseBodyParams::new(event.request_id.clone())),
            )
            .await
            else {
                continue;
            };
            let bytes = if body.result.base64_encoded {
                match base64::engine::general_purpose::STANDARD.decode(&body.result.body) {
                    Ok(decoded) => decoded,
                    Err(_) => continue,
                }
            } else {
                body.result.body.into_bytes()
            };
            let Ok(data) = serde_json::from_slice::<Value>(&bytes) else {
                continue;
            };
            let mut guard = done_buf.lock().unwrap_or_else(|e| e.into_inner());
            match endpoint {
                AuthEndpoint::Token => guard.record_token_response(&data),
                AuthEndpoint::Captcha => guard.record_captcha_response(&data),
            }
        }
    });

    Ok(vec![req_task, resp_task, done_task])
}

pub(crate) async fn read_storage(
    page: &Page,
    storage_expr: &str,
    buffer: &Arc<Mutex<CaptureBuffer>>,
) {
    if let Ok(Ok(eval)) = timeout(
        Duration::from_secs(6),
        page.evaluate_expression(storage_expr),
    )
    .await
        && let Ok(Some(snapshot)) = eval.into_value::<Option<StorageSnapshot>>()
    {
        let mut guard = buffer.lock().unwrap_or_else(|e| e.into_inner());
        guard.record_storage(snapshot);
    }
}

pub(crate) async fn poll_state(page: &Page, state_expr: &str) -> Result<u8> {
    match timeout(
        Duration::from_secs(12),
        page.evaluate_expression(state_expr),
    )
    .await
    .map_err(|_| "读取页面状态超时")?
    {
        Ok(value) => Ok(value.into_value::<u8>().unwrap_or(0)),
        Err(_) => Ok(0),
    }
}

async fn observe(
    browser: &Browser,
    url: &str,
    capture_credentials: bool,
    interactive: bool,
) -> Result<CaptureOutcome> {
    let page = timeout(Duration::from_secs(10), browser.new_page("about:blank"))
        .await
        .map_err(|_| "创建标签页超时")?
        .map_err(|_| "无法打开页面")?;
    let origin = url.trim_end_matches('/');
    let test_origin = if origin == SITE.trim_end_matches('/') {
        None
    } else {
        Some(origin.to_owned())
    };
    let buffer = Arc::new(Mutex::new(CaptureBuffer::default()));
    let tasks = if capture_credentials {
        attach_network_capture(&page, buffer.clone(), test_origin).await?
    } else {
        Vec::new()
    };

    let nav_result = page
        .evaluate_expression(format!("location.assign('{url}')"))
        .await
        .map_err(|_| "页面导航失败");
    if let Err(err) = nav_result {
        for task in tasks {
            task.abort();
        }
        return Err(err);
    }

    let state_expr = state_expression(origin);
    let storage_expr = storage_expression(origin);
    let max_polls: usize = if interactive { 1200 } else { 40 };
    let mut last = 0u8;
    let mut drive_since: Option<Instant> = None;

    for _ in 0..max_polls {
        sleep(Duration::from_millis(500)).await;
        let value = poll_state(&page, &state_expr).await?;
        if value == 1 && last == 1 && !interactive {
            break;
        }
        if value == 2 && last == 2 {
            if !capture_credentials {
                for task in tasks {
                    task.abort();
                }
                return Ok(CaptureOutcome {
                    state: State::DriveVisible,
                    credentials: None,
                });
            }
            let first_seen = *drive_since.get_or_insert_with(Instant::now);
            read_storage(&page, &storage_expr, &buffer).await;
            let (built, has_net_device, has_drive_captcha) = {
                let guard = buffer.lock().unwrap_or_else(|e| e.into_inner());
                (
                    guard.build(),
                    guard.has_network_device_id(),
                    guard.has_drive_captcha(),
                )
            };
            if let Some(credentials) = built
                && ((has_net_device && has_drive_captcha)
                    || first_seen.elapsed() >= DRIVE_CAPTCHA_GRACE)
            {
                for task in tasks {
                    task.abort();
                }
                return Ok(CaptureOutcome {
                    state: State::DriveVisible,
                    credentials: Some(credentials),
                });
            }
            if !interactive && first_seen.elapsed() >= Duration::from_secs(10) {
                let credentials = buffer.lock().unwrap_or_else(|e| e.into_inner()).build();
                for task in tasks {
                    task.abort();
                }
                return Ok(CaptureOutcome {
                    state: State::DriveVisible,
                    credentials,
                });
            }
        } else {
            drive_since = None;
        }
        last = value;
    }

    let outcome = if last == 1 {
        CaptureOutcome {
            state: State::LoginRequired,
            credentials: None,
        }
    } else if drive_since.is_some() {
        let credentials = buffer.lock().unwrap_or_else(|e| e.into_inner()).build();
        CaptureOutcome {
            state: State::DriveVisible,
            credentials,
        }
    } else {
        CaptureOutcome {
            state: State::Unknown,
            credentials: None,
        }
    };

    for task in tasks {
        task.abort();
    }
    Ok(outcome)
}

pub(crate) fn build_browser_config(
    exe: &Path,
    profile: &Profile,
    headless: bool,
    options: LaunchOptions,
) -> Result<BrowserConfig> {
    let mut builder = BrowserConfig::builder()
        .chrome_executable(exe)
        .user_data_dir(profile.path())
        .disable_default_args()
        .args([
            "no-first-run",
            "no-default-browser-check",
            "disable-background-networking",
            "disable-sync",
            "disable-background-mode",
            "disable-extensions",
        ])
        .respect_https_errors()
        .port(0);
    builder = if headless {
        builder.new_headless_mode().args([
            "window-size=1280,900",
            "lang=zh-CN",
            "disable-dev-shm-usage",
            "disable-gpu",
        ])
    } else {
        builder.with_head()
    };
    if options.no_sandbox {
        builder = builder.no_sandbox();
    }
    builder.build().map_err(|_| "浏览器配置错误")
}

async fn run_browser(
    exe: &Path,
    profile: &Profile,
    url: &str,
    headless: bool,
    capture_credentials: bool,
    interactive: bool,
    options: LaunchOptions,
) -> Result<CaptureOutcome> {
    if !headless
        && cfg!(target_os = "linux")
        && env::var_os("DISPLAY").is_none()
        && env::var_os("WAYLAND_DISPLAY").is_none()
    {
        return Err("交互式网页登录需要图形桌面环境");
    }
    let config = build_browser_config(exe, profile, headless, options)?;
    let (mut browser, mut handler) = Browser::launch(config).await.map_err(|_| {
        if headless {
            "无法启动无头浏览器，请检查沙箱和配置目录是否可用"
        } else {
            "无法启动 Chrome 浏览器"
        }
    })?;
    let mut pump = tokio::spawn(async move { while let Some(Ok(_)) = handler.next().await {} });
    let total_timeout = if interactive {
        INTERACTIVE_TIMEOUT
    } else {
        HEADLESS_TIMEOUT
    };
    let result = tokio::select! {
        res = timeout(total_timeout, observe(&browser, url, capture_credentials, interactive)) => {
            res.unwrap_or(Err(if interactive { "等待网页登录超时" } else { "页面检查超时" }))
        }
        _ = &mut pump => Err("浏览器控制连接已断开"),
        _ = tokio::signal::ctrl_c() => Err("已取消操作"),
    };
    let shutdown = timeout(Duration::from_secs(6), async {
        let _ = browser.close().await;
        browser.wait().await
    })
    .await;
    if !matches!(shutdown, Ok(Ok(_))) {
        let _ = browser.kill().await;
        let _ = browser.wait().await;
    }
    pump.abort();
    result
}

/// Check page layout state in headless Chrome without reading credentials.
pub async fn check(exe: &Path, profile: &Profile, url: &str) -> Result<State> {
    check_with_options(exe, profile, url, LaunchOptions::default()).await
}

pub async fn check_with_options(
    exe: &Path,
    profile: &Profile,
    url: &str,
    options: LaunchOptions,
) -> Result<State> {
    Ok(run_browser(exe, profile, url, true, false, false, options)
        .await?
        .state)
}

/// Inspect an existing Chrome profile in headless mode and capture web-session credentials via CDP.
pub async fn capture_headless(exe: &Path, profile: &Profile, url: &str) -> Result<CaptureOutcome> {
    capture_headless_with_options(exe, profile, url, LaunchOptions::default()).await
}

pub async fn capture_headless_with_options(
    exe: &Path,
    profile: &Profile,
    url: &str,
    options: LaunchOptions,
) -> Result<CaptureOutcome> {
    run_browser(exe, profile, url, true, true, false, options).await
}

/// Open visible Chrome with CDP attached so the user can complete official Xunlei login directly.
/// If the user closes Chrome right after login completes, falls back to one headless CDP capture pass.
pub async fn login_and_capture(exe: &Path, profile: &Profile, url: &str) -> Result<CaptureOutcome> {
    login_and_capture_with_options(exe, profile, url, LaunchOptions::default()).await
}

pub async fn login_and_capture_with_options(
    exe: &Path,
    profile: &Profile,
    url: &str,
    options: LaunchOptions,
) -> Result<CaptureOutcome> {
    eprintln!(
        "请在打开的迅雷官方网页中完成登录（包括手机号和短信验证码）。切勿将验证码或令牌粘贴到聊天或日志中；云盘加载完成后程序将自动捕获会话并关闭窗口。"
    );
    match run_browser(exe, profile, url, false, true, true, options).await {
        Ok(outcome) if outcome.credentials.is_some() => Ok(outcome),
        Ok(_) | Err("浏览器控制连接已断开") => {
            capture_headless_with_options(exe, profile, url, options).await
        }
        Err(err) => Err(err),
    }
}

/// Request inputs for refreshing a drive `x-captcha-token` through the official web page.
pub struct BrowserCaptchaRequest<'a> {
    pub url: &'a str,
    pub client_id: &'a str,
    pub device_id: &'a str,
    pub access_token: &'a str,
    pub expires_in: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptchaRefreshError {
    BrowserUnavailable,
    BrowserLaunchFailed,
    ProfileBusy,
    ProfileUnavailable,
    LoginRequired,
    VerificationRequired,
    Timeout,
    Failed,
}

impl CaptchaRefreshError {
    pub fn reason(self) -> &'static str {
        match self {
            Self::BrowserUnavailable => "browser_unavailable",
            Self::BrowserLaunchFailed => "browser_launch_failed",
            Self::ProfileBusy => "profile_busy",
            Self::ProfileUnavailable => "profile_unavailable",
            Self::LoginRequired => "login_required",
            Self::VerificationRequired => "verification_required",
            Self::Timeout => "timeout",
            Self::Failed => "failed",
        }
    }
}

impl From<ProfileError> for CaptchaRefreshError {
    fn from(error: ProfileError) -> Self {
        match error {
            ProfileError::Busy => Self::ProfileBusy,
            ProfileError::InvalidPath
            | ProfileError::CreateFailed
            | ProfileError::OpenFailed
            | ProfileError::InspectFailed
            | ProfileError::InvalidPermissions
            | ProfileError::LockFailed => Self::ProfileUnavailable,
        }
    }
}

#[derive(Default)]
struct CaptchaRefreshState {
    files_token: Option<String>,
    any_drive_token: Option<(String, Instant)>,
    verification_required: bool,
}

fn sync_access_token_script(req: &BrowserCaptchaRequest<'_>, origin: &str) -> Option<String> {
    let origin_json = serde_json::to_string(origin).ok()?;
    let client_json = serde_json::to_string(req.client_id).ok()?;
    let access_json = serde_json::to_string(req.access_token).ok()?;
    let expires_json = match req.expires_in.filter(|&secs| secs > 0) {
        Some(secs) => secs.to_string(),
        None => "null".to_owned(),
    };
    Some(format!(
        r#"(() => {{
  try {{
    if (location.origin !== {origin_json}) return;
    const cid = {client_json};
    const key = 'credentials_' + cid;
    let existing = {{}};
    try {{
      const parsed = JSON.parse(localStorage.getItem(key) || 'null');
      if (parsed && typeof parsed === 'object') existing = parsed;
    }} catch {{}}
    existing.access_token = {access_json};
    existing.refresh_token = '';
    existing.token_type = existing.token_type || 'Bearer';
    if ({expires_json} !== null) existing.expires_in = {expires_json};
    localStorage.setItem(key, JSON.stringify(existing));
    for (let i = localStorage.length - 1; i >= 0; i--) {{
      const k = localStorage.key(i);
      if (k === 'captcha_' + cid || (k && k.startsWith('captcha_' + cid + '.'))) {{
        localStorage.removeItem(k);
      }}
    }}
  }} catch {{}}
}})();"#
    ))
}

/// Load the official `pan.xunlei.com` web session in headless Chromium to obtain a fresh
/// drive `x-captcha-token` without forging signatures or consuming `refresh_token`.
pub async fn refresh_drive_captcha_with_options(
    exe: &Path,
    profile: &Profile,
    req: &BrowserCaptchaRequest<'_>,
    options: LaunchOptions,
) -> std::result::Result<String, CaptchaRefreshError> {
    if !valid_token(req.client_id) || !valid_token(req.device_id) || !valid_token(req.access_token)
    {
        return Err(CaptchaRefreshError::Failed);
    }
    let origin = req.url.trim_end_matches('/');
    let test_origin = if origin == SITE.trim_end_matches('/') {
        None
    } else {
        Some(origin.to_owned())
    };
    let init_script = sync_access_token_script(req, origin).ok_or(CaptchaRefreshError::Failed)?;

    let config = build_browser_config(exe, profile, true, options)
        .map_err(|_| CaptchaRefreshError::BrowserLaunchFailed)?;
    let (mut browser, mut handler) = Browser::launch(config)
        .await
        .map_err(|_| CaptchaRefreshError::BrowserLaunchFailed)?;
    let pump = tokio::spawn(async move { while let Some(Ok(_)) = handler.next().await {} });

    let result = async {
        let page = timeout(Duration::from_secs(10), browser.new_page("about:blank"))
            .await
            .map_err(|_| CaptchaRefreshError::Timeout)?
            .map_err(|_| CaptchaRefreshError::Failed)?;

        let _ = timeout(
            Duration::from_secs(5),
            page.execute(AddScriptToEvaluateOnNewDocumentParams::new(init_script)),
        )
        .await;

        let shared = Arc::new(Mutex::new(CaptchaRefreshState::default()));
        let pending_captcha: Arc<Mutex<HashMap<RequestId, ()>>> = Arc::default();
        let mut tasks = Vec::new();

        let mut req_events = page
            .event_listener::<EventRequestWillBeSent>()
            .await
            .map_err(|_| CaptchaRefreshError::Failed)?;
        let req_shared = shared.clone();
        let req_origin = test_origin.clone();
        let expected_client = req.client_id.to_owned();
        let expected_device = req.device_id.to_owned();
        tasks.push(tokio::spawn(async move {
            while let Some(event) = req_events.next().await {
                let Some(url) = allowed_api_url(&event.request.url, req_origin.as_deref()) else {
                    continue;
                };
                if !is_drive_api_url(&url, req_origin.as_deref()) {
                    continue;
                }
                let Some(map) = event.request.headers.inner().as_object() else {
                    continue;
                };
                let mut captcha = None;
                let mut client_id = None;
                let mut device_id = None;
                for (name, value) in map {
                    let Some(text) = value.as_str() else {
                        continue;
                    };
                    if name.eq_ignore_ascii_case("x-captcha-token") {
                        captcha = clean_token(Some(text));
                    } else if name.eq_ignore_ascii_case("x-client-id") {
                        client_id = clean_token(Some(text));
                    } else if name.eq_ignore_ascii_case("x-device-id") {
                        device_id = clean_token(Some(text));
                    }
                }
                let Some(token) = captcha else {
                    continue;
                };
                if client_id
                    .as_deref()
                    .is_some_and(|cid| cid != expected_client)
                    || device_id
                        .as_deref()
                        .is_some_and(|did| did != expected_device)
                {
                    continue;
                }
                let mut guard = req_shared.lock().unwrap_or_else(|e| e.into_inner());
                if url.path().ends_with("/drive/v1/files") {
                    guard.files_token = Some(token);
                } else if guard.any_drive_token.is_none() {
                    guard.any_drive_token = Some((token, Instant::now()));
                }
            }
        }));

        let mut resp_events = page
            .event_listener::<EventResponseReceived>()
            .await
            .map_err(|_| CaptchaRefreshError::Failed)?;
        let resp_pending = pending_captcha.clone();
        let resp_origin = test_origin;
        tasks.push(tokio::spawn(async move {
            while let Some(event) = resp_events.next().await {
                let Some(url) = allowed_api_url(&event.response.url, resp_origin.as_deref()) else {
                    continue;
                };
                if matches!(classify_endpoint(&url), Some(AuthEndpoint::Captcha)) {
                    resp_pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(event.request_id.clone(), ());
                }
            }
        }));

        let mut done_events = page
            .event_listener::<EventLoadingFinished>()
            .await
            .map_err(|_| CaptchaRefreshError::Failed)?;
        let done_page = page.clone();
        let done_shared = shared.clone();
        tasks.push(tokio::spawn(async move {
            while let Some(event) = done_events.next().await {
                let tracked = pending_captcha
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&event.request_id)
                    .is_some();
                if !tracked {
                    continue;
                }
                let Ok(Ok(body)) = timeout(
                    Duration::from_secs(4),
                    done_page.execute(GetResponseBodyParams::new(event.request_id.clone())),
                )
                .await
                else {
                    continue;
                };
                let bytes = if body.result.base64_encoded {
                    match base64::engine::general_purpose::STANDARD.decode(&body.result.body) {
                        Ok(decoded) => decoded,
                        Err(_) => continue,
                    }
                } else {
                    body.result.body.into_bytes()
                };
                let Ok(data) = serde_json::from_slice::<Value>(&bytes) else {
                    continue;
                };
                let blocked = ["url", "error_url"]
                    .iter()
                    .any(|key| !data[*key].is_null() && data[*key] != "");
                if blocked {
                    done_shared
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .verification_required = true;
                }
            }
        }));

        let nav_url = serde_json::to_string(req.url).map_err(|_| CaptchaRefreshError::Failed)?;
        if page
            .evaluate_expression(format!("location.assign({nav_url})"))
            .await
            .is_err()
        {
            for task in tasks {
                task.abort();
            }
            return Err(CaptchaRefreshError::Failed);
        }

        let state_expr = state_expression(origin);
        let deadline = Instant::now() + CAPTCHA_REFRESH_TIMEOUT;
        let mut login_seen = 0u8;
        let outcome = loop {
            {
                let guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                if guard.verification_required {
                    break Err(CaptchaRefreshError::VerificationRequired);
                }
                if let Some(token) = &guard.files_token {
                    break Ok(token.clone());
                }
                if let Some((token, seen_at)) = &guard.any_drive_token
                    && seen_at.elapsed() >= Duration::from_secs(2)
                {
                    break Ok(token.clone());
                }
            }
            if Instant::now() >= deadline {
                let fallback = shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .any_drive_token
                    .as_ref()
                    .map(|(t, _)| t.clone());
                break fallback.ok_or(CaptchaRefreshError::Timeout);
            }
            if pump.is_finished() {
                break Err(CaptchaRefreshError::Failed);
            }
            if matches!(poll_state(&page, &state_expr).await, Ok(1)) {
                login_seen = login_seen.saturating_add(1);
                if login_seen >= 2 {
                    break Err(CaptchaRefreshError::LoginRequired);
                }
            } else {
                login_seen = 0;
            }
            sleep(Duration::from_millis(300)).await;
        };

        for task in tasks {
            task.abort();
        }
        outcome
    }
    .await;

    let shutdown = timeout(Duration::from_secs(6), async {
        let _ = browser.close().await;
        browser.wait().await
    })
    .await;
    if !matches!(shutdown, Ok(Ok(_))) {
        let _ = browser.kill().await;
        let _ = browser.wait().await;
    }
    pump.abort();
    result
}

/// Ensure a valid official Xunlei web session and capture its credentials via CDP.
/// Checks headless first; opens visible Chrome only when login is required or credentials are absent.
pub async fn ensure_and_capture(
    exe: &Path,
    profile: &Profile,
    url: &str,
) -> Result<CaptureOutcome> {
    ensure_and_capture_with_options(exe, profile, url, LaunchOptions::default()).await
}

pub async fn ensure_and_capture_with_options(
    exe: &Path,
    profile: &Profile,
    url: &str,
    options: LaunchOptions,
) -> Result<CaptureOutcome> {
    let first = capture_headless_with_options(exe, profile, url, options).await?;
    if first.state == State::DriveVisible && first.credentials.is_some() {
        return Ok(first);
    }
    if first.state == State::Unknown {
        return Ok(first);
    }
    login_and_capture_with_options(exe, profile, url, options).await
}
