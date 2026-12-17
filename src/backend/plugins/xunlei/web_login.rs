use super::{Xunlei, api};
use crate::{
    auth,
    settings::{Settings, XunleiSettings},
    storage,
};
pub use download_manager_browser::SmsLoginError;
use download_manager_browser::{
    CapturedCredentials, LaunchOptions, Profile, SITE, SmsLoginSession, SmsSendResult, State,
    check_with_options, chrome, ensure_and_capture_with_options, login_and_capture_with_options,
    normalize_phone, normalize_sms_code,
};
use std::{
    env,
    ffi::OsStr,
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Mutex, watch},
    time::Instant,
};

const SMS_LOGIN_TTL: Duration = Duration::from_secs(300);
pub const DEFAULT_CONTAINER_HOME: &str = "/config";

pub(crate) fn browser_launch_options() -> LaunchOptions {
    let from_env = env::var("CHROMIUM_NO_SANDBOX")
        .ok()
        .is_some_and(|v| matches!(v.as_str(), "1" | "true"));
    let in_container = cfg!(target_os = "linux") && Path::new("/.dockerenv").exists();
    LaunchOptions {
        no_sandbox: from_env || in_container,
    }
}

/// Resolve the base directory for `.download-manager-xunlei`, recovering from
/// `HOME=/` (for example after Alpine `su-exec` drops to a UID without a passwd entry)
/// when the container config directory exists.
pub fn resolve_browser_home_from(home: Option<&OsStr>, config_dir: &Path) -> Option<PathBuf> {
    if let Some(raw) = home.filter(|value| !value.is_empty()) {
        let path = PathBuf::from(raw);
        if path != Path::new("/") {
            return Some(path);
        }
    }
    if config_dir.is_dir() {
        return Some(config_dir.to_path_buf());
    }
    home.filter(|value| !value.is_empty()).map(PathBuf::from)
}

pub fn resolve_browser_home() -> PathBuf {
    resolve_browser_home_from(
        env::var_os("HOME").as_deref(),
        Path::new(DEFAULT_CONTAINER_HOME),
    )
    .unwrap_or_else(|| PathBuf::from(DEFAULT_CONTAINER_HOME))
}

pub fn open_sms_profile(home: &Path) -> Result<Profile, SmsLoginError> {
    Profile::open(home).map_err(|err| {
        eprintln!(
            "xunlei sms-login: profile_open failed reason={}",
            err.reason()
        );
        SmsLoginError::from(err)
    })
}

struct ActiveSmsLogin {
    session: SmsLoginSession,
    expires_at: Instant,
    generation: u64,
}

/// Manages at most one active headless Chrome SMS login session in memory.
/// Never persists or logs phone numbers, SMS codes, or captured tokens.
#[derive(Clone)]
pub struct XunleiSmsLoginManager {
    state: Arc<Mutex<Option<ActiveSmsLogin>>>,
    generation: Arc<AtomicU64>,
    home: PathBuf,
    launch_options: LaunchOptions,
    site_url: String,
}

impl XunleiSmsLoginManager {
    pub fn new(home: PathBuf, launch_options: LaunchOptions) -> Self {
        Self {
            state: Arc::default(),
            generation: Arc::new(AtomicU64::new(0)),
            home,
            launch_options,
            site_url: SITE.to_owned(),
        }
    }

    pub async fn send_code(&self, phone: &str) -> Result<SmsSendResult, SmsLoginError> {
        let normalized = normalize_phone(phone)?;
        let exe = chrome().map_err(|_| SmsLoginError::BrowserUnavailable)?;
        let mut guard = self.state.lock().await;
        if let Some(previous) = guard.take() {
            previous.session.close().await;
        }
        let profile = open_sms_profile(&self.home)?;
        let (session, result) = SmsLoginSession::start(
            &exe,
            profile,
            &self.site_url,
            &normalized,
            self.launch_options,
        )
        .await?;
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        let expires_at = Instant::now() + SMS_LOGIN_TTL;
        *guard = Some(ActiveSmsLogin {
            session,
            expires_at,
            generation,
        });
        drop(guard);

        let state = self.state.clone();
        tokio::spawn(async move {
            tokio::time::sleep_until(expires_at).await;
            let expired = {
                let mut guard = state.lock().await;
                if guard
                    .as_ref()
                    .is_some_and(|active| active.generation == generation)
                {
                    guard.take()
                } else {
                    None
                }
            };
            if let Some(active) = expired {
                active.session.close().await;
            }
        });

        Ok(result)
    }

    pub async fn submit_code(&self, code: &str) -> Result<CapturedCredentials, SmsLoginError> {
        let normalized = normalize_sms_code(code)?;
        let mut guard = self.state.lock().await;
        let Some(active) = guard.as_mut() else {
            return Err(SmsLoginError::SessionExpired);
        };
        if Instant::now() >= active.expires_at {
            if let Some(expired) = guard.take() {
                expired.session.close().await;
            }
            return Err(SmsLoginError::SessionExpired);
        }
        match active.session.submit_code(&normalized).await {
            Ok(credentials) => {
                if let Some(done) = guard.take() {
                    done.session.close().await;
                }
                Ok(credentials)
            }
            Err(err) => {
                if !err.keeps_session()
                    && let Some(failed) = guard.take()
                {
                    failed.session.close().await;
                }
                Err(err)
            }
        }
    }

    pub async fn cancel(&self) {
        let active = {
            let mut guard = self.state.lock().await;
            guard.take()
        };
        if let Some(active) = active {
            active.session.close().await;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Ensure,
    Login,
    Check,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub mode: Mode,
    pub database: PathBuf,
    pub profile: Option<PathBuf>,
    pub push_url: Option<String>,
    pub verify_second_refresh: bool,
}

impl Options {
    pub fn parse(args: &[String], default_database: &Path) -> io::Result<Self> {
        let mut mode = None;
        let mut database = default_database.to_path_buf();
        let mut profile = None;
        let mut push_url = None;
        let mut verify_second_refresh = false;
        let mut index = 0;
        while index < args.len() {
            match args[index].as_str() {
                "ensure" if mode.is_none() => mode = Some(Mode::Ensure),
                "login" if mode.is_none() => mode = Some(Mode::Login),
                "check" if mode.is_none() => mode = Some(Mode::Check),
                "--database" => {
                    index += 1;
                    let value = args
                        .get(index)
                        .ok_or_else(|| io::Error::other("--database requires a path"))?;
                    database = PathBuf::from(value);
                }
                "--profile" => {
                    index += 1;
                    let value = args
                        .get(index)
                        .ok_or_else(|| io::Error::other("--profile requires a path"))?;
                    profile = Some(PathBuf::from(value));
                }
                "--push-url" => {
                    index += 1;
                    let value = args
                        .get(index)
                        .ok_or_else(|| io::Error::other("--push-url requires a URL"))?;
                    validate_push_url(value)?;
                    push_url = Some(value.clone());
                }
                "--verify-second-refresh" => verify_second_refresh = true,
                _ => {
                    return Err(io::Error::other(
                        "Usage: download_manager xunlei-web-login [ensure | login | check] [--database PATH] [--profile PATH] [--push-url URL] [--verify-second-refresh]",
                    ));
                }
            }
            index += 1;
        }
        Ok(Self {
            mode: mode.unwrap_or(Mode::Ensure),
            database,
            profile,
            push_url,
            verify_second_refresh,
        })
    }
}

pub async fn run(
    args: &[String],
    default_database: &Path,
    launch_options: LaunchOptions,
) -> io::Result<()> {
    let options = Options::parse(args, default_database)?;
    let exe = chrome().map_err(io::Error::other)?;
    let profile = match &options.profile {
        Some(path) => Profile::open_at(path.clone()),
        None => {
            let home = resolve_browser_home_from(
                env::var_os("HOME").as_deref(),
                Path::new(DEFAULT_CONTAINER_HOME),
            )
            .ok_or_else(|| io::Error::other("缺少 HOME"))?;
            Profile::open(&home)
        }
    }
    .map_err(io::Error::other)?;

    match options.mode {
        Mode::Check => {
            match check_with_options(&exe, &profile, SITE, launch_options)
                .await
                .map_err(io::Error::other)?
            {
                State::DriveVisible => {
                    println!("xunlei web-login: state=drive_visible");
                    Ok(())
                }
                State::LoginRequired => Err(io::Error::other(
                    "xunlei web-login: state=login_required (run `download_manager xunlei-web-login ensure`)",
                )),
                State::Unknown => Err(io::Error::other("xunlei web-login: state=unknown")),
            }
        }
        Mode::Ensure | Mode::Login => {
            let outcome = if options.mode == Mode::Ensure {
                ensure_and_capture_with_options(&exe, &profile, SITE, launch_options).await
            } else {
                login_and_capture_with_options(&exe, &profile, SITE, launch_options).await
            }
            .map_err(io::Error::other)?;

            if outcome.state != State::DriveVisible {
                return Err(io::Error::other(format!(
                    "xunlei web-login did not reach drive view: state={:?}",
                    outcome.state
                )));
            }
            let Some(credentials) = outcome.credentials else {
                return Err(io::Error::other(
                    "xunlei web-login reached drive view but did not capture complete credentials (access_token, refresh_token, client_id, device_id)",
                ));
            };
            credentials.validate().map_err(io::Error::other)?;
            eprintln!(
                "xunlei web-login: captured session fields (access_token=present refresh_token=present client_id=present device_id=present captcha_token={})",
                if credentials.captcha_token.is_some() {
                    "present"
                } else {
                    "absent"
                }
            );

            if let Some(url) = &options.push_url {
                push_to_server(url, &credentials).await
            } else {
                apply_locally(
                    &options.database,
                    &credentials,
                    options.verify_second_refresh,
                )
                .await
            }
        }
    }
}

pub fn candidate_from_captured(
    previous: &XunleiSettings,
    captured: &CapturedCredentials,
    now: i64,
) -> XunleiSettings {
    let mut candidate = previous.clone();
    let expires_at = captured
        .expires_in
        .filter(|&secs| secs > 0)
        .and_then(|secs| now.checked_add(secs));
    candidate.apply_web_login(
        &captured.access_token,
        &captured.refresh_token,
        &captured.client_id,
        &captured.device_id,
        captured.captcha_token.as_deref(),
        expires_at,
    );
    candidate
}

async fn apply_locally(
    database: &Path,
    captured: &CapturedCredentials,
    verify_second_refresh: bool,
) -> io::Result<()> {
    let initial = Settings {
        general: storage::load_general(database)?,
        xunlei: storage::initialize_xunlei(database)?,
        baidu: storage::load_baidu(database)?,
    };
    let previous = initial.xunlei.clone();
    let (settings_tx, _) = watch::channel(initial);
    let save_lock = Arc::new(Mutex::new(()));
    let xunlei = Xunlei::new(settings_tx, save_lock, database);
    let mut candidate = candidate_from_captured(&previous, captured, auth::now()?);

    let success = match xunlei.login_web_session(&previous, &mut candidate).await {
        Ok(success) => success,
        Err(failure) => {
            eprintln!(
                "xunlei web-login: access_token_verified={} refresh_verified=false error_class={}",
                failure.access_token_verified, failure.error_key
            );
            return Err(io::Error::other(format!(
                "xunlei web-login refresh verification failed: {}",
                failure.error_key
            )));
        }
    };

    storage::save_xunlei(database, &candidate)?;
    let reloaded = storage::initialize_xunlei(database)?;
    let restart_persisted = reloaded.local_device
        && reloaded.device_id == candidate.device_id
        && reloaded.client_id == candidate.client_id
        && reloaded.access_token == candidate.access_token
        && reloaded.refresh_token == candidate.refresh_token
        && reloaded.account_id == candidate.account_id
        && reloaded.expires_at == candidate.expires_at;
    if !restart_persisted {
        return Err(io::Error::other(
            "xunlei web-login persistence check failed after reload",
        ));
    }

    let mut second_refresh_verified = false;
    if verify_second_refresh {
        let mut restarted = Settings {
            general: storage::load_general(database)?,
            xunlei: reloaded.clone(),
            baidu: storage::load_baidu(database)?,
        };
        // Simulate expiry after restart so renew_if_due exercises automatic renewal end-to-end.
        restarted.xunlei.expires_at = Some(auth::now()?);
        let (tx, _) = watch::channel(restarted);
        let provider = Xunlei::new(tx, Arc::new(Mutex::new(())), database);
        provider.renew_if_due(api::client).await?;
        let after_second = storage::initialize_xunlei(database)?;
        if after_second.expires_at.unwrap_or(0) <= auth::now()? {
            return Err(io::Error::other(
                "xunlei post-restart refresh did not extend expires_at",
            ));
        }
        second_refresh_verified = true;
    }

    println!(
        "xunlei web-login: access_token_verified={} refresh_verified=true restart_persisted=true second_refresh_verified={} member_active={} expires_at={}",
        success.access_token_verified,
        second_refresh_verified,
        success.membership.active,
        candidate.expires_at.unwrap_or(0)
    );
    Ok(())
}

fn read_line_prompt(prompt: &str) -> io::Result<String> {
    eprint!("{prompt}");
    io::stderr().flush()?;
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

fn read_secret_prompt(prompt: &str) -> io::Result<String> {
    use std::os::fd::AsRawFd;
    eprint!("{prompt}");
    io::stderr().flush()?;
    let tty = std::fs::OpenOptions::new().read(true).open("/dev/tty");
    match tty {
        Ok(file) => {
            let fd = file.as_raw_fd();
            let mut old: libc::termios = unsafe { std::mem::zeroed() };
            let got_attr = unsafe { libc::tcgetattr(fd, &mut old) } == 0;
            if got_attr {
                let mut disabled = old;
                disabled.c_lflag &= !libc::ECHO;
                let _ = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &disabled) };
            }
            let mut reader = io::BufReader::new(file);
            let mut line = String::new();
            let read_result = reader.read_line(&mut line);
            if got_attr {
                let _ = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &old) };
            }
            eprintln!();
            read_result?;
            Ok(line.trim_end_matches(['\r', '\n']).to_owned())
        }
        Err(_) => {
            let mut line = String::new();
            io::stdin().lock().read_line(&mut line)?;
            Ok(line.trim_end_matches(['\r', '\n']).to_owned())
        }
    }
}

fn parse_cookies(headers: &reqwest::header::HeaderMap) -> String {
    headers
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|cookie| cookie.split(';').next())
        .map(str::trim)
        .filter(|pair| !pair.is_empty())
        .collect::<Vec<_>>()
        .join("; ")
}

fn validate_push_url(base_url: &str) -> io::Result<reqwest::Url> {
    let parsed = reqwest::Url::parse(base_url)
        .map_err(|_| io::Error::other("Invalid --push-url (expected http:// or https:// URL)"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(io::Error::other("--push-url must use http or https"));
    }
    if parsed.host_str().is_none() || parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(io::Error::other(
            "--push-url must be a base URL without query or fragment",
        ));
    }
    Ok(parsed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PushOutcome {
    pub auto_refresh: bool,
    pub expires_at: i64,
}

async fn push_to_server(base_url: &str, captured: &CapturedCredentials) -> io::Result<()> {
    validate_push_url(base_url)?;
    let username = read_line_prompt("Download Manager username: ")?;
    let password = read_secret_prompt("Download Manager password: ")?;
    let outcome = push_with_credentials(base_url, &username, &password, captured).await?;
    println!(
        "xunlei web-login: pushed and verified on remote server (auto_refresh={} expires_at={})",
        outcome.auto_refresh, outcome.expires_at
    );
    Ok(())
}

pub(crate) async fn push_with_credentials(
    base_url: &str,
    username: &str,
    password: &str,
    captured: &CapturedCredentials,
) -> io::Result<PushOutcome> {
    let parsed = validate_push_url(base_url)?;
    let origin = parsed.origin().ascii_serialization();
    let root = base_url.trim_end_matches('/');

    if username.is_empty() || password.is_empty() {
        return Err(io::Error::other("Username and password are required"));
    }

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(io::Error::other)?;

    let login_resp = client
        .post(format!("{root}/api/v1/auth/login"))
        .header("origin", &origin)
        .json(&serde_json::json!({
            "username": username,
            "password": password,
        }))
        .send()
        .await
        .map_err(io::Error::other)?;
    if !login_resp.status().is_success() {
        return Err(io::Error::other(format!(
            "Download Manager login failed (HTTP {})",
            login_resp.status().as_u16()
        )));
    }
    let cookie_header = parse_cookies(login_resp.headers());
    if cookie_header.is_empty() {
        return Err(io::Error::other(
            "Download Manager login did not return session cookies",
        ));
    }

    let push_resp = client
        .post(format!("{root}/api/v1/xunlei/web-login"))
        .header("origin", &origin)
        .header(reqwest::header::COOKIE, &cookie_header)
        .json(&serde_json::json!({
            "access_token": captured.access_token,
            "refresh_token": captured.refresh_token,
            "client_id": captured.client_id,
            "device_id": captured.device_id,
            "captcha_token": captured.captcha_token.as_deref().unwrap_or(""),
        }))
        .send()
        .await;

    let _ = client
        .post(format!("{root}/api/v1/auth/logout"))
        .header("origin", &origin)
        .header(reqwest::header::COOKIE, &cookie_header)
        .json(&serde_json::json!({}))
        .send()
        .await;

    let resp = push_resp.map_err(io::Error::other)?;
    let status = resp.status();
    let body = resp
        .json::<serde_json::Value>()
        .await
        .unwrap_or(serde_json::Value::Null);
    if !status.is_success() {
        let error_key = body["error"].as_str().unwrap_or("requestFailed");
        return Err(io::Error::other(format!(
            "Download Manager rejected web-login handoff: http={} error_class={error_key}",
            status.as_u16()
        )));
    }
    Ok(PushOutcome {
        auto_refresh: body["auto_refresh"].as_bool().unwrap_or(false),
        expires_at: body["expires_at"].as_i64().unwrap_or(0),
    })
}
