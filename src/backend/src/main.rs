mod auth;
mod settings;
mod storage;
mod web_access;
mod worker;

use auth::{ACCESS_SECONDS, CookieKind, SESSION_SECONDS, TokenHash};
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, FromRequestParts, State},
    http::{HeaderMap, StatusCode, header, request::Parts},
    middleware,
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use settings::{
    BaiduSettings, DEFAULT_CHECK_INTERVAL_SECONDS, GeneralSettings, Language, Settings,
    XunleiSettings, normalize_base_url,
};
use std::{
    collections::BTreeMap,
    env,
    io::{self, Read},
    path::Path,
    sync::Arc,
};
use storage::accounts;
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
    sync::{Mutex, RwLock, oneshot, watch},
};
use web_access::RequestSecurity;
use worker::{
    Download, DownloadProvider, QueueAction, QueueError, QueueRequest, WorkerHandle,
    baidu::Baidu,
    xunlei::{Membership, Xunlei, web_login::XunleiSmsLoginManager},
};

const DATABASE: &str = "/data/download_manager.sqlite3";

#[derive(Clone)]
struct AppState {
    xunlei: Xunlei,
    xunlei_sms_login: XunleiSmsLoginManager,
    settings: watch::Sender<Settings>,
    base_url_from_env: bool,
    account_access: Arc<RwLock<auth::AccountAccess>>,
    save_lock: Arc<Mutex<()>>,
    downloads: Arc<BTreeMap<&'static str, WorkerHandle>>,
}

#[derive(Serialize)]
struct ProviderView {
    provider: &'static str,
    has_tokens: bool,
    setup_required: bool,
    monitor_directory: String,
    check_interval_seconds: u32,
    delete_after_download: bool,
    delete_on_remove: bool,
}

impl From<&BaiduSettings> for ProviderView {
    fn from(settings: &BaiduSettings) -> Self {
        Self {
            provider: Baidu::ID,
            has_tokens: settings.has_tokens(),
            setup_required: !settings.ready(),
            monitor_directory: settings.monitor_directory.clone(),
            check_interval_seconds: settings.check_interval_seconds,
            delete_after_download: settings.delete_after_download,
            delete_on_remove: settings.delete_on_remove,
        }
    }
}

#[derive(Serialize)]
struct Status {
    #[serde(flatten)]
    settings: ProviderView,
    phase: &'static str,
    next_check_at: Option<u64>,
    files: Vec<Download>,
}

async fn status(State(state): State<AppState>, _session: Session, _body: Bytes) -> Json<Status> {
    let settings = ProviderView::from(&state.settings.borrow().baidu);
    let snapshot = state.downloads[Baidu::ID].status.read().await;
    Json(Status {
        phase: if settings.setup_required {
            "setup"
        } else {
            snapshot.phase
        },
        settings,
        next_check_at: snapshot.next_check_at(),
        files: snapshot.files(),
    })
}

async fn baidu_settings(
    State(state): State<AppState>,
    _session: Session,
    _body: Bytes,
) -> Json<ProviderView> {
    Json(ProviderView::from(&state.settings.borrow().baidu))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BaiduSettingsInput {
    #[serde(default)]
    bduss: String,
    #[serde(default)]
    stoken: String,
    monitor_directory: String,
    check_interval_seconds: Option<u32>,
    delete_after_download: Option<bool>,
    delete_on_remove: Option<bool>,
}

struct AppError(StatusCode, &'static str);

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        #[derive(Serialize)]
        struct ErrorBody {
            error: &'static str,
        }
        (self.0, Json(ErrorBody { error: self.1 })).into_response()
    }
}

#[derive(Clone, Copy)]
struct Session {
    hash: TokenHash,
    secure: bool,
}

impl Session {
    fn from_headers(headers: &HeaderMap, security: &RequestSecurity) -> Option<Self> {
        Some(Self {
            hash: CookieKind::Access.read(headers, security.secure, &security.base_url)?,
            secure: security.secure,
        })
    }

    async fn remaining(self) -> Result<Option<i64>, AppError> {
        tokio::task::spawn_blocking(move || {
            let now = auth::now()?;
            accounts::active_access(Path::new(DATABASE), &self.hash, self.secure, now)
                .map(|expiry| expiry.map(|expiry| expiry - now))
        })
        .await
        .map_err(session_error)?
        .map_err(session_error)
    }

    async fn require_active(self) -> Result<(), AppError> {
        self.remaining()
            .await?
            .ok_or(AppError(StatusCode::UNAUTHORIZED, "loginRequired"))?;
        Ok(())
    }
}

impl FromRequestParts<AppState> for Session {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, _state: &AppState) -> Result<Self, AppError> {
        let security = parts
            .extensions
            .get::<RequestSecurity>()
            .ok_or(AppError(StatusCode::FORBIDDEN, "requestFailed"))?;
        let session = Self::from_headers(&parts.headers, security)
            .ok_or(AppError(StatusCode::UNAUTHORIZED, "loginRequired"))?;
        session.require_active().await?;
        Ok(session)
    }
}

fn session_error(error: impl std::fmt::Display) -> AppError {
    eprintln!("Download Manager session operation failed: {error}");
    AppError(StatusCode::INTERNAL_SERVER_ERROR, "sessionCreationFailed")
}

#[derive(Serialize)]
struct SessionInfo {
    language: Language,
    refresh_in: Option<i64>,
    can_refresh: bool,
    active_base_url: String,
    base_url_from_env: bool,
    general: Option<GeneralSettings>,
    account_setup: Option<auth::AccountSetup>,
    username: Option<String>,
}

async fn session_info(
    State(state): State<AppState>,
    Extension(security): Extension<RequestSecurity>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Json<SessionInfo>, AppError> {
    let refresh_in = match Session::from_headers(&headers, &security) {
        Some(session) => session.remaining().await?,
        None => None,
    };
    let access = state.account_access.read().await;
    let account_setup = access.setup_mode();
    let authenticated = account_setup.is_none() && refresh_in.is_some() && access.account.is_some();
    let can_refresh = account_setup.is_none()
        && CookieKind::Refresh
            .read(&headers, security.secure, &security.base_url)
            .is_some();
    let general = state.settings.borrow().general.clone();
    Ok(Json(SessionInfo {
        language: general.language,
        general: authenticated.then_some(general),
        refresh_in: if authenticated { refresh_in } else { None },
        can_refresh,
        active_base_url: if security.base_url.is_empty() {
            "/".to_owned()
        } else {
            security.base_url.to_string()
        },
        base_url_from_env: state.base_url_from_env,
        account_setup,
        username: access
            .account
            .as_ref()
            .filter(|_| authenticated)
            .map(|account| account.username.clone()),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Credentials {
    username: String,
    password: String,
}

fn verify_attempt(
    password: &str,
    account: &auth::Account,
    matches_username: bool,
    invalid: AppError,
) -> Result<(), AppError> {
    let path = Path::new(DATABASE);
    let now = auth::now().map_err(session_error)?;
    let throttle = accounts::login_throttle(path).map_err(session_error)?;
    if throttle.retry_after > now {
        return Err(AppError(StatusCode::TOO_MANY_REQUESTS, "retryLogin"));
    }
    let password_matches = auth::verify_password(password, &account.password_hash);
    if !password_matches || !matches_username {
        throttle
            .record_failure(path, auth::now().map_err(session_error)?)
            .map_err(session_error)?;
        return Err(invalid);
    }
    Ok(())
}

async fn login(
    State(state): State<AppState>,
    Extension(security): Extension<RequestSecurity>,
    Json(input): Json<Credentials>,
) -> Result<(StatusCode, HeaderMap), AppError> {
    let guard = state.save_lock.clone().lock_owned().await;
    let account = {
        let access = state.account_access.read().await;
        if access.setup_mode().is_some() {
            return Err(AppError(StatusCode::CONFLICT, "accountSetupRequired"));
        }
        access
            .account
            .clone()
            .ok_or(AppError(StatusCode::CONFLICT, "accountSetupRequired"))?
    };
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        verify_attempt(
            &input.password,
            &account,
            input.username == account.username,
            AppError(StatusCode::UNAUTHORIZED, "invalidCredentials"),
        )?;
        let (refresh, refresh_hash) = generate_token()?;
        let (access, access_hash) = generate_token()?;
        let path = Path::new(DATABASE);
        accounts::clear_throttle(path).map_err(session_error)?;
        accounts::create_session(
            path,
            &refresh_hash,
            &access_hash,
            security.secure,
            auth::now().map_err(session_error)?,
            &account.password_hash,
        )
        .map_err(session_error)?;
        let mut headers = HeaderMap::new();
        headers.append(
            header::SET_COOKIE,
            CookieKind::Access.header(&access, ACCESS_SECONDS, security.secure, &security.base_url),
        );
        headers.append(
            header::SET_COOKIE,
            CookieKind::Refresh.header(
                &refresh,
                SESSION_SECONDS,
                security.secure,
                &security.base_url,
            ),
        );
        Ok((StatusCode::NO_CONTENT, headers))
    })
    .await
    .map_err(session_error)?
}

fn generate_token() -> Result<(String, TokenHash), AppError> {
    let token = auth::new_token().map_err(session_error)?;
    let hash = auth::token_hash(&token).expect("generated tokens have 64 hexadecimal digits");
    Ok((token, hash))
}

async fn renew_session(
    Extension(security): Extension<RequestSecurity>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<impl IntoResponse, AppError> {
    let refresh = CookieKind::Refresh
        .read(&headers, security.secure, &security.base_url)
        .ok_or(AppError(StatusCode::UNAUTHORIZED, "loginRequired"))?;
    let cookie = tokio::task::spawn_blocking(move || {
        let (access, access_hash) = generate_token()?;
        let now = auth::now().map_err(session_error)?;
        let expires = accounts::renew_access(
            Path::new(DATABASE),
            &refresh,
            &access_hash,
            security.secure,
            now,
        )
        .map_err(session_error)?
        .ok_or(AppError(StatusCode::UNAUTHORIZED, "loginRequired"))?;
        Ok::<_, AppError>(CookieKind::Access.header(
            &access,
            expires - now,
            security.secure,
            &security.base_url,
        ))
    })
    .await
    .map_err(session_error)??;
    Ok((StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetupCredentials {
    username: String,
    password: String,
    setup_code: String,
}

async fn setup_account(
    State(state): State<AppState>,
    Json(input): Json<SetupCredentials>,
) -> Result<StatusCode, AppError> {
    let guard = state.save_lock.clone().lock_owned().await;
    let closed = || AppError(StatusCode::CONFLICT, "accountSetupClosed");
    let reset_pending = {
        let access = state.account_access.read().await;
        if access.setup_mode().is_none() {
            return Err(closed());
        }
        access.reset_pending
    };
    if !auth::valid_username(&input.username) {
        return Err(AppError(StatusCode::BAD_REQUEST, "invalidUsername"));
    }
    if !auth::valid_password(&input.password) {
        return Err(AppError(StatusCode::BAD_REQUEST, "invalidPassword"));
    }

    let invalid_code = || AppError(StatusCode::FORBIDDEN, "invalidSetupCode");
    let code = auth::token_hash(input.setup_code.trim()).ok_or_else(invalid_code)?;
    // Publish the saved account even if the browser disconnects.
    tokio::spawn(async move {
        let _guard = guard;
        let account = tokio::task::spawn_blocking(move || {
            let path = Path::new(DATABASE);
            if !accounts::setup_code_valid(path, &code, auth::now().map_err(save_error)?)
                .map_err(save_error)?
            {
                return Err(invalid_code());
            }
            let account = auth::Account {
                username: input.username,
                password_hash: auth::hash_password(&input.password).map_err(save_error)?,
            };
            if !accounts::save_account_setup(
                path,
                &account,
                reset_pending,
                &code,
                auth::now().map_err(save_error)?,
            )
            .map_err(save_error)?
            {
                return Err(invalid_code());
            }
            Ok(account)
        })
        .await
        .map_err(save_error)??;
        *state.account_access.write().await = auth::AccountAccess {
            account: Some(account),
            reset_pending: false,
        };
        Ok::<_, AppError>(())
    })
    .await
    .map_err(save_error)??;

    Ok(StatusCode::NO_CONTENT)
}

async fn logout(
    State(state): State<AppState>,
    Extension(security): Extension<RequestSecurity>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<(StatusCode, HeaderMap), AppError> {
    state.xunlei_sms_login.cancel().await;
    let refresh = CookieKind::Refresh.read(&headers, security.secure, &security.base_url);
    let access = CookieKind::Access.read(&headers, security.secure, &security.base_url);
    if refresh.is_some() || access.is_some() {
        let secure = security.secure;
        tokio::task::spawn_blocking(move || {
            accounts::revoke_session(Path::new(DATABASE), refresh, access, secure)
        })
        .await
        .map_err(session_error)?
        .map_err(session_error)?;
    }
    Ok((StatusCode::NO_CONTENT, expired_session(&security)))
}

fn expired_session(security: &RequestSecurity) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.append(
        header::SET_COOKIE,
        CookieKind::Access.header("", 0, security.secure, &security.base_url),
    );
    headers.append(
        header::SET_COOKIE,
        CookieKind::Refresh.header("", 0, security.secure, &security.base_url),
    );
    headers
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PasswordInput {
    current_password: String,
    new_password: String,
}

async fn change_password(
    State(state): State<AppState>,
    Extension(security): Extension<RequestSecurity>,
    session: Session,
    Json(input): Json<PasswordInput>,
) -> Result<impl IntoResponse, AppError> {
    if !auth::valid_password(&input.new_password) {
        return Err(AppError(StatusCode::BAD_REQUEST, "invalidPassword"));
    }
    let guard = state.save_lock.clone().lock_owned().await;
    session.require_active().await?;
    // Keep the write and session revocation together even if the browser disconnects.
    tokio::spawn(async move {
        let _guard = guard;
        let account = state
            .account_access
            .read()
            .await
            .account
            .clone()
            .ok_or(AppError(StatusCode::UNAUTHORIZED, "loginRequired"))?;
        let saved_account = tokio::task::spawn_blocking(move || {
            verify_attempt(
                &input.current_password,
                &account,
                true,
                AppError(StatusCode::BAD_REQUEST, "invalidCurrentPassword"),
            )?;
            let new_hash = auth::hash_password(&input.new_password).map_err(save_error)?;
            accounts::change_password(Path::new(DATABASE), &account.password_hash, &new_hash)
                .map_err(save_error)?;
            Ok::<_, AppError>(auth::Account {
                password_hash: new_hash,
                ..account
            })
        })
        .await
        .map_err(save_error)??;
        state.account_access.write().await.account = Some(saved_account);
        Ok::<_, AppError>(())
    })
    .await
    .map_err(save_error)??;
    Ok((StatusCode::NO_CONTENT, expired_session(&security)))
}

fn save_error(error: impl std::fmt::Display) -> AppError {
    eprintln!("Cannot save Download Manager configuration: {error}");
    AppError(StatusCode::INTERNAL_SERVER_ERROR, "saveFailed")
}

#[derive(Serialize)]
struct QueueStatus {
    provider: &'static str,
    phase: &'static str,
    login_state: &'static str,
    checked_at: Option<i64>,
    next_check_at: Option<u64>,
    delete_on_remove: bool,
}

#[derive(Serialize)]
struct DownloadStatus {
    queues: Vec<QueueStatus>,
    files: Vec<Download>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DownloadStatusInput {
    #[serde(default)]
    include_completed: bool,
}

async fn download_status(
    State(state): State<AppState>,
    _session: Session,
    body: Bytes,
) -> Result<Json<DownloadStatus>, AppError> {
    let input = if body.is_empty() {
        DownloadStatusInput::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|_| AppError(StatusCode::BAD_REQUEST, "invalidDownloadFilter"))?
    };
    let settings = state.settings.borrow().clone();
    let mut queues = Vec::new();
    let mut files = Vec::new();
    let mut completed = Vec::new();
    for (&provider, queue) in state.downloads.iter() {
        let snapshot = queue.status.read().await;
        let configured = match provider {
            Baidu::ID => settings.baidu.has_tokens(),
            Xunlei::ID => settings.xunlei.has_tokens(),
            _ => true,
        };
        if !configured {
            queues.push(QueueStatus {
                provider,
                phase: "setup",
                login_state: "signed_out",
                checked_at: None,
                next_check_at: None,
                delete_on_remove: (queue.recycle_on_remove)(&settings),
            });
            continue;
        }
        queues.push(QueueStatus {
            provider,
            phase: snapshot.phase,
            login_state: snapshot.login_state,
            checked_at: snapshot.checked_at,
            next_check_at: snapshot.next_check_at(),
            delete_on_remove: (queue.recycle_on_remove)(&settings),
        });
        files.extend(snapshot.files());
        if input.include_completed {
            completed.extend(snapshot.completed_files());
        }
    }
    if !completed.is_empty() {
        let history = tokio::task::spawn_blocking(move || {
            worker::check_history(Path::new("/downloads"), completed)
        })
        .await
        .map_err(|_| AppError(StatusCode::INTERNAL_SERVER_ERROR, "requestFailed"))?;
        files.extend(history);
    }
    Ok(Json(DownloadStatus { queues, files }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DownloadActionInput {
    provider: String,
    id: String,
    action: QueueAction,
    #[serde(default)]
    recycle: bool,
}

async fn update_download(
    State(state): State<AppState>,
    session: Session,
    Json(input): Json<DownloadActionInput>,
) -> Result<StatusCode, AppError> {
    session.require_active().await?;
    if input.id.len() != 64
        || !input.id.bytes().all(|byte| byte.is_ascii_hexdigit())
        || (input.recycle && input.action != QueueAction::Remove)
    {
        return Err(AppError(StatusCode::BAD_REQUEST, "invalidDownloadAction"));
    }
    let unavailable = || AppError(StatusCode::SERVICE_UNAVAILABLE, "queueUnavailable");
    let (reply, result) = oneshot::channel();
    let queue = state
        .downloads
        .get(input.provider.as_str())
        .ok_or(AppError(StatusCode::NOT_FOUND, "downloadMissing"))?;
    queue
        .requests
        .try_send(QueueRequest {
            id: input.id,
            action: input.action,
            recycle: input.recycle,
            reply,
        })
        .map_err(|_| unavailable())?;
    match result.await.map_err(|_| unavailable())? {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(QueueError::NotFound) => Err(AppError(StatusCode::NOT_FOUND, "downloadMissing")),
        Err(QueueError::Conflict) => Err(AppError(StatusCode::CONFLICT, "downloadChanged")),
        Err(QueueError::RecycleFailed) => Err(AppError(StatusCode::BAD_GATEWAY, "recycleFailed")),
        Err(QueueError::Unavailable) => Err(unavailable()),
    }
}

#[derive(Serialize)]
struct XunleiView {
    workers: u8,
    membership: Membership,
    #[serde(flatten)]
    provider: ProviderView,
    has_client: bool,
    auto_refresh: bool,
    renewal_error: Option<worker::FailureReason>,
    expires_at: Option<i64>,
}

async fn xunlei_settings(
    State(state): State<AppState>,
    _session: Session,
    _body: Bytes,
) -> Json<XunleiView> {
    let settings = state.settings.borrow();
    let config = &settings.xunlei;
    let mut view = xunlei_view(config, state.xunlei.membership(config.auth_version));
    view.renewal_error = state.xunlei.renewal_failure(config.auth_version);
    Json(view)
}

fn xunlei_view(config: &XunleiSettings, membership: Membership) -> XunleiView {
    XunleiView {
        workers: config.workers(),
        membership,
        has_client: !config.client_id.is_empty(),
        auto_refresh: !config.refresh_token.is_empty(),
        renewal_error: None,
        expires_at: config.expires_at,
        provider: ProviderView {
            provider: Xunlei::ID,
            has_tokens: config.has_tokens(),
            setup_required: config.validate().is_err(),
            monitor_directory: config.monitor_directory.clone(),
            check_interval_seconds: config.check_interval_seconds,
            delete_after_download: config.delete_after_download,
            delete_on_remove: config.delete_on_remove,
        },
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct XunleiInput {
    #[serde(default)]
    clear_refresh: bool,
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    #[serde(default)]
    client_id: String,
    workers: Option<u8>,
    monitor_directory: String,
    check_interval_seconds: u32,
    delete_after_download: bool,
    delete_on_remove: bool,
}

impl XunleiInput {
    fn merge(self, old: &XunleiSettings) -> XunleiSettings {
        let mut settings = XunleiSettings {
            access_token: self.access_token,
            refresh_token: self.refresh_token,
            client_id: self.client_id,
            workers: self.workers,
            monitor_directory: self.monitor_directory,
            check_interval_seconds: self.check_interval_seconds,
            delete_after_download: self.delete_after_download,
            delete_on_remove: self.delete_on_remove,
            ..Default::default()
        };
        settings.merge(old, self.clear_refresh);
        settings
    }
}

async fn logout_xunlei(
    State(state): State<AppState>,
    session: Session,
    Json(()): Json<()>,
) -> Result<StatusCode, AppError> {
    state.xunlei_sms_login.cancel().await;
    let guard = state.save_lock.clone().lock_owned().await;
    session.require_active().await?;
    let mut config = state.settings.borrow().xunlei.clone();
    config.logout();
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        storage::save_xunlei(Path::new(DATABASE), &config).map_err(save_error)?;
        state.settings.send_modify(|s| s.xunlei = config);
        Ok(StatusCode::NO_CONTENT)
    })
    .await
    .map_err(save_error)?
}

async fn logout_baidu(
    State(state): State<AppState>,
    session: Session,
    Json(()): Json<()>,
) -> Result<StatusCode, AppError> {
    let login = Baidu::login_guard().await;
    let guard = state.save_lock.clone().lock_owned().await;
    session.require_active().await?;
    let mut config = state.settings.borrow().baidu.clone();
    if !config.has_tokens() {
        return Ok(StatusCode::NO_CONTENT);
    }
    config.logout();
    tokio::task::spawn_blocking(move || {
        let _guards = (guard, login);
        Baidu::clear_login().map_err(save_error)?;
        storage::save_baidu(Path::new(DATABASE), &config).map_err(save_error)?;
        state.settings.send_modify(|s| s.baidu = config);
        Ok(StatusCode::NO_CONTENT)
    })
    .await
    .map_err(save_error)?
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct XunleiWebLoginInput {
    #[serde(default)]
    access_token: String,
    refresh_token: String,
    client_id: String,
    device_id: String,
    #[serde(default)]
    captcha_token: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct XunleiSmsSendInput {
    phone: String,
}

#[derive(Serialize)]
struct XunleiSmsSendView {
    status: &'static str,
    cooldown_seconds: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct XunleiSmsVerifyInput {
    code: String,
}

fn sms_error_response(error: download_manager_browser::SmsLoginError) -> AppError {
    use download_manager_browser::SmsLoginError;
    let status = match error {
        SmsLoginError::InvalidPhone | SmsLoginError::InvalidCode => StatusCode::BAD_REQUEST,
        SmsLoginError::SessionExpired | SmsLoginError::ProfileBusy => StatusCode::CONFLICT,
        SmsLoginError::RateLimited => StatusCode::TOO_MANY_REQUESTS,
        SmsLoginError::BrowserUnavailable
        | SmsLoginError::BrowserLaunchFailed
        | SmsLoginError::ProfileUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        SmsLoginError::PageLoadFailed
        | SmsLoginError::VerificationRequired
        | SmsLoginError::CodeRejected
        | SmsLoginError::SendCodeFailed
        | SmsLoginError::LoginFailed
        | SmsLoginError::CredentialsMissing
        | SmsLoginError::Timeout => StatusCode::BAD_GATEWAY,
    };
    AppError(status, error.error_key())
}

async fn commit_web_login(
    state: &AppState,
    session: Session,
    previous: XunleiSettings,
    mut settings: XunleiSettings,
    source: &'static str,
) -> Result<Json<XunleiView>, AppError> {
    if settings.refresh_token.is_empty() {
        return Err(AppError(StatusCode::BAD_REQUEST, "invalidXunleiTokens"));
    }
    settings
        .validate_credentials()
        .map_err(|e| AppError(StatusCode::BAD_REQUEST, e))?;
    let verified = state
        .xunlei
        .login_web_session(&previous, &mut settings)
        .await
        .map_err(|failure| {
            eprintln!(
                "xunlei {source} failed: access_token_verified={} refresh_verified=false error_class={}",
                failure.access_token_verified, failure.error_key
            );
            let status = match failure.error_key {
                "downloadChanged" => StatusCode::CONFLICT,
                "invalidXunleiTokens" => StatusCode::BAD_REQUEST,
                _ => StatusCode::BAD_GATEWAY,
            };
            AppError(status, failure.error_key)
        })?;
    let guard = state.save_lock.clone().lock_owned().await;
    session.require_active().await?;
    if state.settings.borrow().xunlei != previous {
        return Err(AppError(StatusCode::CONFLICT, "downloadChanged"));
    }
    let view = xunlei_view(&settings, verified.membership);
    let membership = verified.membership;
    let xunlei = state.xunlei.clone();
    let settings_tx = state.settings.clone();
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        storage::save_xunlei(Path::new(DATABASE), &settings).map_err(save_error)?;
        xunlei.record_membership(membership);
        settings_tx.send_modify(|current| current.xunlei = settings);
        Ok::<_, AppError>(())
    })
    .await
    .map_err(save_error)??;
    eprintln!(
        "xunlei {source} succeeded: access_token_verified={} refresh_verified=true member_active={}",
        verified.access_token_verified, verified.membership.active
    );
    Ok(Json(view))
}

async fn web_login_xunlei(
    State(state): State<AppState>,
    session: Session,
    Json(input): Json<XunleiWebLoginInput>,
) -> Result<Json<XunleiView>, AppError> {
    let previous = state.settings.borrow().xunlei.clone();
    let mut settings = previous.clone();
    let captcha = (!input.captcha_token.trim().is_empty()).then_some(input.captcha_token.as_str());
    settings.apply_web_login(
        &input.access_token,
        &input.refresh_token,
        &input.client_id,
        &input.device_id,
        captcha,
        None,
    );
    commit_web_login(&state, session, previous, settings, "web-login").await
}

async fn send_xunlei_sms_login(
    State(state): State<AppState>,
    _session: Session,
    Json(input): Json<XunleiSmsSendInput>,
) -> Result<Json<XunleiSmsSendView>, AppError> {
    match state.xunlei_sms_login.send_code(&input.phone).await {
        Ok(result) => {
            eprintln!(
                "xunlei sms-login: send_code succeeded cooldown_seconds={}",
                result.cooldown_seconds
            );
            Ok(Json(XunleiSmsSendView {
                status: "code_sent",
                cooldown_seconds: result.cooldown_seconds,
            }))
        }
        Err(error) => {
            eprintln!(
                "xunlei sms-login: send_code failed error_class={}",
                error.error_key()
            );
            Err(sms_error_response(error))
        }
    }
}

async fn verify_xunlei_sms_login(
    State(state): State<AppState>,
    session: Session,
    Json(input): Json<XunleiSmsVerifyInput>,
) -> Result<Json<XunleiView>, AppError> {
    let captured = state
        .xunlei_sms_login
        .submit_code(&input.code)
        .await
        .map_err(|error| {
            eprintln!(
                "xunlei sms-login: verify_code failed error_class={}",
                error.error_key()
            );
            sms_error_response(error)
        })?;
    let previous = state.settings.borrow().xunlei.clone();
    let now = auth::now().map_err(save_error)?;
    let settings = worker::xunlei::web_login::candidate_from_captured(&previous, &captured, now);
    commit_web_login(&state, session, previous, settings, "sms-login").await
}

async fn cancel_xunlei_sms_login(
    State(state): State<AppState>,
    _session: Session,
    _body: Bytes,
) -> StatusCode {
    state.xunlei_sms_login.cancel().await;
    StatusCode::NO_CONTENT
}

async fn save_xunlei_settings(
    State(state): State<AppState>,
    session: Session,
    Json(input): Json<XunleiInput>,
) -> Result<Json<XunleiView>, AppError> {
    let login = !input.refresh_token.trim().is_empty();
    let temporary = !input.access_token.trim().is_empty();
    if login && (input.clear_refresh || !input.access_token.trim().is_empty()) {
        return Err(AppError(StatusCode::BAD_REQUEST, "xunleiRefreshOnly"));
    }
    let previous = state.settings.borrow().xunlei.clone();
    let mut settings = input.merge(&previous);
    if settings.client_id.is_empty() {
        return Err(AppError(StatusCode::BAD_REQUEST, "missingXunleiClient"));
    }
    settings
        .validate()
        .map_err(|e| AppError(StatusCode::BAD_REQUEST, e))?;
    let membership = if login || temporary {
        state
            .xunlei
            .login_manual(&previous, &mut settings, temporary)
            .await
            .map_err(|key| AppError(StatusCode::BAD_GATEWAY, key))?
    } else {
        state.xunlei.membership(settings.auth_version)
    };
    let guard = state.save_lock.clone().lock_owned().await;
    session.require_active().await?;
    if state.settings.borrow().xunlei != previous {
        return Err(AppError(StatusCode::CONFLICT, "downloadChanged"));
    }
    let view = xunlei_view(&settings, membership);
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        storage::save_xunlei(Path::new(DATABASE), &settings).map_err(save_error)?;
        state
            .settings
            .send_modify(|current| current.xunlei = settings);
        Ok::<_, AppError>(())
    })
    .await
    .map_err(save_error)??;
    Ok(Json(view))
}

async fn save_baidu_settings(
    State(state): State<AppState>,
    session: Session,
    Json(input): Json<BaiduSettingsInput>,
) -> Result<StatusCode, AppError> {
    let guard = state.save_lock.clone().lock_owned().await;
    session.require_active().await?;
    let mut settings = state.settings.borrow().baidu.clone();
    if !input.bduss.trim().is_empty() {
        settings.bduss = input.bduss.trim().to_owned();
    }
    if !input.stoken.trim().is_empty() {
        settings.stoken = input.stoken.trim().to_owned();
    }
    settings.monitor_directory = settings::normalize_monitors(&input.monitor_directory);
    if let Some(interval) = input.check_interval_seconds {
        settings.check_interval_seconds = interval;
    }
    if let Some(delete_after_download) = input.delete_after_download {
        settings.delete_after_download = delete_after_download;
    }
    if let Some(delete_on_remove) = input.delete_on_remove {
        settings.delete_on_remove = delete_on_remove;
    }
    settings
        .validate()
        .map_err(|error| AppError(StatusCode::BAD_REQUEST, error))?;
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        storage::save_baidu(Path::new(DATABASE), &settings).map_err(save_error)?;
        state
            .settings
            .send_modify(|current| current.baidu = settings);
        Ok::<_, AppError>(())
    })
    .await
    .map_err(save_error)??;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GeneralSettingsInput {
    download_directory: String,
    language: Language,
    base_url: Option<String>,
}

async fn save_general_settings(
    State(state): State<AppState>,
    session: Session,
    Json(input): Json<GeneralSettingsInput>,
) -> Result<Json<GeneralSettings>, AppError> {
    let guard = state.save_lock.clone().lock_owned().await;
    session.require_active().await?;
    let base_url = match input.base_url {
        Some(_) if state.base_url_from_env => {
            return Err(AppError(StatusCode::CONFLICT, "baseUrlFromEnvironment"));
        }
        Some(value) => normalize_base_url(value.trim())
            .map_err(|error| AppError(StatusCode::BAD_REQUEST, error))?
            .to_owned(),
        None => state.settings.borrow().general.base_url.clone(),
    };
    let settings = GeneralSettings {
        download_directory: input.download_directory.trim().to_owned(),
        language: input.language,
        base_url,
    };
    settings
        .validate()
        .map_err(|error| AppError(StatusCode::BAD_REQUEST, error))?;
    let destination_changed =
        state.settings.borrow().general.download_directory != settings.download_directory;
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        if destination_changed {
            settings
                .prepare_destination()
                .map_err(|_| AppError(StatusCode::BAD_REQUEST, "unusableDownloadDirectory"))?;
        }
        storage::save_general(Path::new(DATABASE), &settings).map_err(save_error)?;
        state.settings.send_if_modified(|current| {
            current.general = settings.clone();
            destination_changed
        });
        Ok(Json(settings))
    })
    .await
    .map_err(save_error)?
}

fn app(state: AppState, web_access: web_access::AllowedHosts) -> Router {
    let routes = Router::new()
        .route(
            "/",
            get(|| async { Html(include_str!("../../frontend/index.html")) }),
        )
        .route(
            "/app.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../frontend/app.js"),
                )
            }),
        )
        .route(
            "/locale.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../frontend/locale.js"),
                )
            }),
        )
        .route(
            "/style.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../../frontend/style.css"),
                )
            }),
        )
        .route("/api/v1/baidu/status", post(status))
        .route("/api/v1/xunlei/settings", post(xunlei_settings))
        .route("/api/v1/xunlei/save-settings", post(save_xunlei_settings))
        .route("/api/v1/xunlei/web-login", post(web_login_xunlei))
        .route("/api/v1/xunlei/sms-login/send", post(send_xunlei_sms_login))
        .route(
            "/api/v1/xunlei/sms-login/verify",
            post(verify_xunlei_sms_login),
        )
        .route(
            "/api/v1/xunlei/sms-login/cancel",
            post(cancel_xunlei_sms_login),
        )
        .route("/api/v1/baidu/logout", post(logout_baidu))
        .route("/api/v1/xunlei/logout", post(logout_xunlei))
        .route("/api/v1/baidu/settings", post(baidu_settings))
        .route("/api/v1/downloads/status", post(download_status))
        .route("/api/v1/downloads/update-download", post(update_download))
        .route("/api/v1/auth/session", post(session_info))
        .route("/api/v1/auth/login", post(login))
        .route("/api/v1/auth/refresh", post(renew_session))
        .route("/api/v1/auth/setup-account", post(setup_account))
        .route("/api/v1/auth/logout", post(logout))
        .route("/api/v1/auth/change-password", post(change_password))
        .route("/api/v1/baidu/save-settings", post(save_baidu_settings))
        .route("/api/v1/settings/save-general", post(save_general_settings));
    let routes = if web_access.base_url().is_empty() {
        routes
    } else {
        let prefix = web_access.base_url();
        let root = format!("{prefix}/");
        Router::new()
            .route(
                prefix,
                get({
                    let root = root.clone();
                    move || async move { Redirect::permanent(&root) }
                }),
            )
            .nest(&root, routes)
    };
    routes
        .layer(DefaultBodyLimit::max(24 * 1024))
        .layer(middleware::from_fn_with_state(
            web_access,
            web_access::handle,
        ))
        .with_state(state)
}

fn browser_launch_options() -> download_manager_browser::LaunchOptions {
    let from_env = env::var("CHROMIUM_NO_SANDBOX")
        .ok()
        .is_some_and(|v| matches!(v.as_str(), "1" | "true"));
    let in_container = cfg!(target_os = "linux") && Path::new("/.dockerenv").exists();
    download_manager_browser::LaunchOptions {
        no_sandbox: from_env || in_container,
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> io::Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    let launch_options = browser_launch_options();
    match args.as_slice() {
        [] => {}
        [command] if command == "import-baidu" => return import_baidu(),
        [command] if command == "setup-code" => return setup_code(),
        [command, rest @ ..] if command == "xunlei-web-login" => {
            return worker::xunlei::web_login::run(rest, Path::new(DATABASE), launch_options).await;
        }
        _ => {
            return Err(io::Error::other(
                "Usage: download_manager [import-baidu | setup-code | xunlei-web-login ...]",
            ));
        }
    }
    let initial = Settings {
        general: storage::load_general(Path::new(DATABASE))?,
        xunlei: storage::initialize_xunlei(Path::new(DATABASE))?,
        baidu: storage::load_baidu(Path::new(DATABASE))?,
    };
    let account_access = accounts::load_account_access(Path::new(DATABASE), reset_requested()?)?;
    let allowed_hosts = match env::var("WEB_ALLOWED_HOSTS") {
        Ok(value) => web_access::AllowedHosts::parse(&value)?,
        Err(env::VarError::NotPresent) => web_access::AllowedHosts::default(),
        Err(error) => return Err(io::Error::other(error)),
    };
    let allowed_hosts = match env::var("WEB_HTTPS_HOST") {
        Ok(host) => allowed_hosts.with_https(&host)?,
        Err(env::VarError::NotPresent) => allowed_hosts,
        Err(error) => return Err(io::Error::other(error)),
    };
    let base_url_override = match env::var("BASE_URL") {
        Ok(value) => Some(value),
        Err(env::VarError::NotPresent) => None,
        Err(error) => return Err(io::Error::other(error)),
    };
    let base_url_from_env = base_url_override.is_some();
    let allowed_hosts = allowed_hosts.with_base_url(
        base_url_override
            .as_deref()
            .unwrap_or(&initial.general.base_url),
    )?;
    let listener =
        TcpListener::bind(env::var("WEB_BIND").unwrap_or_else(|_| "127.0.0.1:8080".to_owned()))
            .await?;
    let (settings, updates) = watch::channel(initial);
    let (baidu, worker) = worker::spawn(Baidu, updates.clone());
    let save_lock = Arc::new(Mutex::new(()));
    let browser_home = worker::xunlei::web_login::resolve_browser_home();
    let xunlei_provider = Xunlei::new(settings.clone(), save_lock.clone(), Path::new(DATABASE))
        .with_browser_captcha(browser_home.clone(), launch_options);
    let maintenance = tokio::spawn(xunlei_provider.clone().maintain());
    let (xunlei, xl_worker) = worker::spawn(xunlei_provider.clone(), updates);
    let xunlei_sms_login = XunleiSmsLoginManager::new(browser_home, launch_options);
    let state = AppState {
        xunlei: xunlei_provider,
        xunlei_sms_login: xunlei_sms_login.clone(),
        settings,
        base_url_from_env,
        account_access: Arc::new(RwLock::new(account_access)),
        save_lock,
        downloads: Arc::new(BTreeMap::from([(Baidu::ID, baidu), (Xunlei::ID, xunlei)])),
    };
    let mut terminate = signal(SignalKind::terminate())?;
    eprintln!(
        "Download Manager listening on {}{}/",
        listener.local_addr()?,
        allowed_hosts.base_url()
    );
    let result = axum::serve(listener, app(state, allowed_hosts))
        .with_graceful_shutdown(async move {
            tokio::select! { _ = terminate.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
        })
        .await;
    xunlei_sms_login.cancel().await;
    maintenance.abort();
    xl_worker.abort();
    worker.abort();
    let _ = xl_worker.await;
    let _ = worker.await;
    result
}

fn reset_requested() -> io::Result<bool> {
    match env::var("RESET_USER_PASSWORD") {
        Ok(value) if value == "true" => Ok(true),
        Ok(value) if value == "false" => Ok(false),
        Err(env::VarError::NotPresent) => Ok(false),
        _ => Err(io::Error::other(
            "RESET_USER_PASSWORD must be true or false",
        )),
    }
}

fn setup_code() -> io::Result<()> {
    let code = auth::new_token()?;
    let hash = auth::token_hash(&code).expect("generated setup codes have 64 hexadecimal digits");
    if !accounts::issue_setup_code(Path::new(DATABASE), &hash, reset_requested()?, auth::now()?)? {
        return Err(io::Error::other("Account setup is closed"));
    }
    println!("{code}");
    Ok(())
}

#[derive(Deserialize)]
struct BaiduImportInput {
    #[serde(flatten)]
    baidu: BaiduSettingsInput,
    download_directory: String,
}

fn import_baidu() -> io::Result<()> {
    let mut input = String::new();
    io::stdin().take(24 * 1024 + 1).read_to_string(&mut input)?;
    if input.len() > 24 * 1024 {
        return Err(io::Error::other("Import input is too large"));
    }
    let input: BaiduImportInput =
        serde_json::from_str(&input).map_err(|_| io::Error::other("Invalid Baidu import input"))?;
    let baidu = BaiduSettings {
        bduss: input.baidu.bduss,
        stoken: input.baidu.stoken,
        monitor_directory: input.baidu.monitor_directory,
        check_interval_seconds: input
            .baidu
            .check_interval_seconds
            .unwrap_or(DEFAULT_CHECK_INTERVAL_SECONDS),
        delete_after_download: input.baidu.delete_after_download.unwrap_or(false),
        delete_on_remove: input.baidu.delete_on_remove.unwrap_or(false),
    };
    let general = GeneralSettings {
        download_directory: input.download_directory,
        ..GeneralSettings::default()
    };
    baidu.validate().map_err(io::Error::other)?;
    general.validate().map_err(io::Error::other)?;
    if !storage::import_baidu(Path::new(DATABASE), &baidu, &general)? {
        return Err(io::Error::other("Baidu settings are already configured"));
    }
    println!("Baidu settings imported into SQLite.");
    Ok(())
}
