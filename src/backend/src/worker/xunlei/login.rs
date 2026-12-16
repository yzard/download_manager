use super::{Membership, api, changed, invalid};
use crate::{
    auth,
    settings::{Settings, XunleiSettings},
    storage,
    worker::FailureReason,
};
use download_manager_browser::{
    BrowserCaptchaRequest, CaptchaRefreshError, LaunchOptions, Profile, SITE, chrome,
    refresh_drive_captcha_with_options,
};
use reqwest::{Client, RequestBuilder};
use serde::Deserialize;
use serde_json::Value;
use std::{
    future::Future,
    io,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
};
use tokio::sync::{Mutex, watch};

pub(super) type BrowserCaptchaRefresher = Arc<
    dyn Fn(
            XunleiSettings,
        ) -> Pin<Box<dyn Future<Output = Result<String, CaptchaRefreshError>> + Send>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct Xunlei {
    settings: watch::Sender<Settings>,
    save_lock: Arc<Mutex<()>>,
    renewal: Arc<Mutex<()>>,
    failure: watch::Sender<Option<(u64, i64, FailureReason)>>,
    database: PathBuf,
    pub(super) user_api: String,
    pub(super) membership: watch::Sender<Membership>,
    captcha_refresher: Option<BrowserCaptchaRefresher>,
}

#[derive(Deserialize)]
struct Grant {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: i64,
}

#[derive(Clone, Copy)]
pub struct WebLoginSuccess {
    pub membership: Membership,
    pub access_token_verified: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebLoginFailure {
    pub access_token_verified: bool,
    pub error_key: &'static str,
}

pub(super) fn login_required() -> io::Error {
    io::Error::other(FailureReason::LoginRequired)
}

enum GrantError {
    Client,
    Rejected,
    Device,
    Verification,
    Account,
    Lookup(io::Error),
    Other(io::Error),
}

impl From<io::Error> for GrantError {
    fn from(error: io::Error) -> Self {
        Self::Other(error)
    }
}

impl GrantError {
    fn rejected(status: u16, data: &Value) -> Self {
        match data["error"].as_str() {
            Some("invalid_client" | "unauthorized_client") => Self::Client,
            Some("captcha_invalid" | "captcha_required") => Self::Verification,
            Some("invalid_device" | "device_mismatch") => Self::Device,
            _ if api::auth_code(data) == Some(9) => Self::Verification,
            _ if api::auth_code(data) == Some(4126) => Self::Rejected,
            Some("invalid_grant" | "invalid_token") => Self::Rejected,
            _ if matches!(status, 400 | 401 | 403) => Self::Rejected,
            _ => Self::Other(invalid()),
        }
    }

    fn message(&self) -> &'static str {
        match self {
            Self::Client => "xunleiClientRejected",
            Self::Device => "xunleiDeviceRejected",
            Self::Rejected => "xunleiGrantRejected",
            Self::Verification => "xunleiVerification",
            Self::Account => "xunleiWrongAccount",
            Self::Lookup(_) => "xunleiLookupFailed",
            Self::Other(e)
                if matches!(
                    FailureReason::from(e),
                    FailureReason::Network | FailureReason::Timeout
                ) =>
            {
                "xunleiLoginNetwork"
            }
            Self::Other(_) => "xunleiInvalidResponse",
        }
    }

    fn into_io(self) -> io::Error {
        match self {
            Self::Other(error) | Self::Lookup(error) => error,
            _ => login_required(),
        }
    }
}

impl Xunlei {
    pub fn new(
        settings: watch::Sender<Settings>,
        save_lock: Arc<Mutex<()>>,
        database: &Path,
    ) -> Self {
        Self {
            settings,
            save_lock,
            database: database.into(),
            renewal: Arc::default(),
            failure: watch::channel(None).0,
            membership: watch::channel(Membership::default()).0,
            user_api: "https://xluser-ssl.xunlei.com/v1".into(),
            captcha_refresher: None,
        }
    }

    pub fn with_browser_captcha(mut self, home: PathBuf, launch_options: LaunchOptions) -> Self {
        self.captcha_refresher = Some(Arc::new(move |config: XunleiSettings| {
            let home = home.clone();
            Box::pin(async move {
                let exe = chrome().map_err(|_| CaptchaRefreshError::BrowserUnavailable)?;
                let profile = Profile::open(&home).map_err(|err| {
                    eprintln!(
                        "xunlei auth failed stage=captcha_browser reason={}",
                        err.reason()
                    );
                    CaptchaRefreshError::from(err)
                })?;
                let expires_in = config
                    .expires_at
                    .and_then(|at| auth::now().ok().map(|now| at - now))
                    .filter(|&secs| secs > 0);
                let req = BrowserCaptchaRequest {
                    url: SITE,
                    client_id: &config.client_id,
                    device_id: &config.device_id,
                    access_token: &config.access_token,
                    expires_in,
                };
                refresh_drive_captcha_with_options(&exe, &profile, &req, launch_options).await
            })
        }));
        self
    }

    #[cfg(test)]
    pub(super) fn with_captcha_refresher(mut self, refresher: BrowserCaptchaRefresher) -> Self {
        self.captcha_refresher = Some(refresher);
        self
    }

    pub fn membership(&self, revision: u64) -> Membership {
        let state = *self.membership.borrow();
        if state.revision == revision {
            state.current()
        } else {
            Membership::default()
        }
    }

    pub fn record_membership(&self, membership: Membership) {
        self.membership.send_replace(membership);
    }

    // The recovery check runs for every chunk. Avoid cloning credentials.
    pub(super) fn workers(&self, revision: u64) -> u8 {
        let settings = self.settings.borrow();
        if settings.xunlei.auth_version == revision {
            settings.xunlei.workers()
        } else {
            1
        }
    }

    pub(super) fn is_current(&self, session: &super::Session) -> bool {
        use crate::worker::DownloadSession;
        session.current(&self.settings.borrow())
    }

    pub(super) fn latest(&self, revision: u64) -> io::Result<XunleiSettings> {
        let current = self.settings.borrow();
        if current.xunlei.auth_version != revision {
            return Err(changed());
        }
        Ok(current.xunlei.clone())
    }

    // Persist first, and merge only the login fields into the user's latest settings.
    async fn persist(&self, config: XunleiSettings) -> io::Result<()> {
        let lock = self.save_lock.clone().lock_owned().await;
        let mut latest = self.latest(config.auth_version)?;
        latest.account_id = config.account_id;
        latest.access_token = config.access_token;
        latest.captcha_token = config.captcha_token;
        latest.refresh_token = config.refresh_token;
        latest.expires_at = config.expires_at;
        let path = self.database.clone();
        let settings = self.settings.clone();
        tokio::task::spawn_blocking(move || {
            let _lock = lock;
            storage::save_xunlei(&path, &latest)?;
            // A token rotation must not restart either provider's current round.
            settings.send_if_modified(|s| {
                s.xunlei = latest;
                false
            });
            Ok(())
        })
        .await
        .map_err(io::Error::other)?
    }

    pub fn renewal_failure(&self, revision: u64) -> Option<FailureReason> {
        self.failure
            .borrow()
            .filter(|(rev, _, _)| *rev == revision)
            .map(|(_, _, reason)| reason)
    }

    pub async fn maintain(self) {
        let mut updates = self.settings.subscribe();
        loop {
            updates.borrow_and_update();
            if let Err(error) = self.renew_if_due(api::client).await {
                eprintln!(
                    "xunlei automatic renewal failed: {}",
                    FailureReason::from(&error)
                );
            }
            tokio::select! {
                _ = updates.changed() => {},
                _ = tokio::time::sleep(std::time::Duration::from_secs(15)) => {},
            }
        }
    }

    pub(super) async fn renew_if_due(
        &self,
        make_client: impl FnOnce(&XunleiSettings) -> io::Result<Client>,
    ) -> io::Result<()> {
        let now = auth::now()?;
        let config = {
            let settings = self.settings.borrow();
            let c = &settings.xunlei;
            if c.account_id.is_none()
                || c.refresh_token.is_empty()
                || c.validate_credentials().is_err()
                || c.expires_at.is_some_and(|at| at > now + 60)
                || self.cooldown(c.auth_version, now).is_some()
            {
                return Ok(());
            }
            c.clone()
        };
        let client = make_client(&config)?;
        self.renew(config, client).await.map(|_| ())
    }

    fn cooldown(&self, revision: u64, now: i64) -> Option<FailureReason> {
        self.failure
            .borrow()
            .filter(|(rev, until, _)| *rev == revision && now < *until)
            .map(|(_, _, reason)| reason)
    }

    async fn renew(&self, previous: XunleiSettings, client: Client) -> io::Result<XunleiSettings> {
        // When both credentials were supplied, verify the original bearer first.
        if previous.refresh_token.is_empty()
            || (previous.account_id.is_none() && !previous.access_token.is_empty())
        {
            return Err(login_required());
        }
        let provider = self.clone();
        // A scan can be interrupted by the scheduler while a one-use token is rotating.
        tokio::spawn(async move { provider.exchange(previous, client).await })
            .await
            .map_err(io::Error::other)?
    }

    async fn exchange(
        &self,
        previous: XunleiSettings,
        client: Client,
    ) -> io::Result<XunleiSettings> {
        let _guard = self.renewal.lock().await;
        let config = self.latest(previous.auth_version)?;
        if config.access_token != previous.access_token || config.expires_at != previous.expires_at
        {
            return Ok(config);
        }
        let now = auth::now()?;
        if let Some(reason) = self.cooldown(config.auth_version, now) {
            return Err(io::Error::other(reason));
        }
        let revision = config.auth_version;
        let result = self.request_grant(config, client).await;
        self.failure
            .send_replace(result.as_ref().err().map(|error| {
                let reason = FailureReason::from(error);
                let delay = if reason == FailureReason::LoginRequired {
                    900
                } else {
                    60
                };
                (revision, auth::now().unwrap_or(now) + delay, reason)
            }));
        result
    }

    // Validate user-supplied credentials without installing them in the queue.
    // Only the authenticated settings handler may commit the verified candidate.
    pub async fn login_manual(
        &self,
        previous: &XunleiSettings,
        config: &mut XunleiSettings,
        temporary: bool,
    ) -> Result<Membership, &'static str> {
        let client = api::client(config).map_err(|_| "invalidXunleiTokens")?;
        self.login_with_client(previous, config, client, temporary)
            .await
    }

    pub(super) async fn login_with_client(
        &self,
        previous: &XunleiSettings,
        config: &mut XunleiSettings,
        client: Client,
        temporary: bool,
    ) -> Result<Membership, &'static str> {
        let _guard = self.renewal.lock().await;
        if self.settings.borrow().xunlei != *previous {
            return Err("downloadChanged");
        }
        let mut candidate = config.clone();
        candidate.account_id = previous.account_id.clone();
        candidate.auth_version = previous.auth_version.wrapping_add(1);
        candidate.captcha_token.clear();
        let membership = if temporary {
            candidate.refresh_token.clear();
            candidate.expires_at = None;
            self.verify_account(&mut candidate, &client).await
        } else {
            self.verify_grant(&mut candidate, client).await
        }
        .map_err(|err| err.message())?;
        *config = candidate;
        Ok(membership)
    }

    /// Verify credentials captured from the official Xunlei web login:
    /// 1. Check whether the captured access_token is accepted by /user/me.
    /// 2. Exchange the captured refresh_token via /auth/token with the captured client_id and device_id.
    /// 3. Verify the rotated access_token via /user/me and bind/confirm the account ID.
    pub async fn login_web_session(
        &self,
        previous: &XunleiSettings,
        config: &mut XunleiSettings,
    ) -> Result<WebLoginSuccess, WebLoginFailure> {
        let client = api::client(config).map_err(|_| WebLoginFailure {
            access_token_verified: false,
            error_key: "invalidXunleiTokens",
        })?;
        self.login_web_session_with_client(previous, config, client)
            .await
    }

    pub(super) async fn login_web_session_with_client(
        &self,
        previous: &XunleiSettings,
        config: &mut XunleiSettings,
        client: Client,
    ) -> Result<WebLoginSuccess, WebLoginFailure> {
        let _guard = self.renewal.lock().await;
        if self.settings.borrow().xunlei != *previous {
            return Err(WebLoginFailure {
                access_token_verified: false,
                error_key: "downloadChanged",
            });
        }
        if config.refresh_token.is_empty() || config.validate_credentials().is_err() {
            return Err(WebLoginFailure {
                access_token_verified: false,
                error_key: "invalidXunleiTokens",
            });
        }
        let mut candidate = config.clone();
        candidate.account_id = previous.account_id.clone();
        candidate.auth_version = previous.auth_version.wrapping_add(1);
        candidate.local_device = true;

        let mut access_token_verified = false;
        if !candidate.access_token.is_empty()
            && let Ok(request) =
                api::captcha(client.get(format!("{}/user/me", self.user_api)), &candidate)
            && let Ok(me) = api::read(request.bearer_auth(&candidate.access_token)).await
            && let Ok(account) = api::account(&me)
        {
            if candidate
                .account_id
                .as_ref()
                .is_some_and(|expected| *expected != account)
            {
                eprintln!("xunlei auth failed stage=account reason=account_mismatch");
                return Err(WebLoginFailure {
                    access_token_verified: true,
                    error_key: "xunleiWrongAccount",
                });
            }
            access_token_verified = true;
        }

        let membership = self
            .verify_grant(&mut candidate, client)
            .await
            .map_err(|err| WebLoginFailure {
                access_token_verified,
                error_key: err.message(),
            })?;
        *config = candidate;
        Ok(WebLoginSuccess {
            membership,
            access_token_verified,
        })
    }

    async fn request_grant(
        &self,
        mut config: XunleiSettings,
        client: Client,
    ) -> io::Result<XunleiSettings> {
        let previous = config.clone();
        let membership = match self.verify_grant(&mut config, client).await {
            Ok(membership) => membership,
            Err(error) => {
                // A background refresh may consume a one-use grant. Retain its
                // replacement on a failed identity lookup, never on mismatch.
                if matches!(error, GrantError::Lookup(_))
                    && previous.refresh_token != config.refresh_token
                {
                    let mut retry = previous;
                    retry.refresh_token = config.refresh_token;
                    self.persist(retry).await?;
                }
                return Err(error.into_io());
            }
        };
        self.persist(config.clone()).await?;
        self.membership.send_modify(|old| {
            *old = Membership {
                mode: old.mode,
                ..membership
            }
        });
        Ok(config)
    }

    async fn verify_grant(
        &self,
        config: &mut XunleiSettings,
        client: Client,
    ) -> Result<Membership, GrantError> {
        let response = api::captcha(client.post(format!("{}/auth/token", self.user_api)), config)?
            .json(&serde_json::json!({
                "client_id":config.client_id,
                "grant_type":"refresh_token",
                "refresh_token":config.refresh_token,
            }))
            .send()
            .await
            .map_err(|err| {
                let error = api::network(err);
                eprintln!(
                    "xunlei auth failed stage=refresh reason={}",
                    FailureReason::from(&error)
                );
                error
            })?;
        let status = response.status();
        let data = api::auth_json("refresh", response).await;
        if !status.is_success() || api::failed(&data) {
            return Err(GrantError::rejected(status.as_u16(), &data));
        }
        let grant: Grant = serde_json::from_value::<Grant>(data)
            .ok()
            .filter(|grant| grant.expires_in > 0 && !grant.access_token.is_empty())
            .ok_or_else(|| {
                eprintln!(
                    "xunlei auth failed stage=refresh http={} reason=incomplete_grant",
                    status.as_u16()
                );
                invalid()
            })?;
        config.access_token = grant.access_token;
        if let Some(token) = grant.refresh_token.filter(|t| !t.is_empty()) {
            config.refresh_token = token;
        }
        config.expires_at = Some(
            auth::now()?
                .checked_add(grant.expires_in)
                .ok_or_else(invalid)?,
        );
        config.validate_credentials().map_err(|_| invalid())?;
        self.verify_account(config, &client).await
    }

    async fn verify_account(
        &self,
        config: &mut XunleiSettings,
        client: &Client,
    ) -> Result<Membership, GrantError> {
        let request = api::captcha(client.get(format!("{}/user/me", self.user_api)), config)?
            .bearer_auth(&config.access_token);
        let me = api::read(request)
            .await
            .map_err(|err| GrantError::Lookup(err.into_io()))?;
        let account = api::account(&me).map_err(|error| {
            eprintln!("xunlei auth failed stage=account reason=missing_identity");
            GrantError::Lookup(error)
        })?;
        if config.account_id.as_ref().is_some_and(|id| *id != account) {
            eprintln!("xunlei auth failed stage=account reason=account_mismatch");
            return Err(GrantError::Account);
        }
        config.account_id = Some(account);
        Ok(Membership::parse(&me, config.auth_version))
    }

    pub(super) async fn get(
        &self,
        client: &Client,
        request: RequestBuilder,
        revision: u64,
    ) -> io::Result<Value> {
        let mut config = self.latest(revision)?;
        let now = auth::now()?;
        let due =
            !config.refresh_token.is_empty() && config.expires_at.is_some_and(|at| at <= now + 60);
        if due {
            match self.renew(config.clone(), client.clone()).await {
                Ok(next) => config = next,
                Err(_)
                    if config
                        .expires_at
                        .is_some_and(|at| at > auth::now().unwrap_or(i64::MAX)) =>
                {
                    config = self.latest(revision)?;
                }
                Err(error) => return Err(error),
            }
        }
        let mut renewed = due;
        loop {
            let first = api::captcha(request.try_clone().ok_or_else(invalid)?, &config)?
                .bearer_auth(&config.access_token);
            match api::read(first).await {
                Ok(data) => return Ok(data),
                Err(api::ReadError::Expired) if !renewed => {
                    config = self.renew(config, client.clone()).await?;
                    renewed = true;
                }
                Err(api::ReadError::Captcha) => {
                    return self.retry_captcha(client, request, config).await;
                }
                Err(e) => return Err(e.into_io()),
            }
        }
    }

    // A captcha token is tied to an action. Only retry an idempotent read,
    // and commit the replacement after the original request has succeeded.
    async fn retry_captcha(
        &self,
        client: &Client,
        request: RequestBuilder,
        previous: XunleiSettings,
    ) -> io::Result<Value> {
        let _guard = self.renewal.lock().await;
        let mut config = self.latest(previous.auth_version)?;
        let account = config.account_id.as_deref().ok_or_else(login_required)?;
        let refresh = config.captcha_token == previous.captcha_token;
        if !refresh {
            self.latest(config.auth_version)?;
            return api::read(api::captcha(request, &config)?.bearer_auth(&config.access_token))
                .await
                .map_err(api::ReadError::into_io);
        }

        let built = request
            .try_clone()
            .ok_or_else(invalid)?
            .build()
            .map_err(api::network)?;
        if built.method() != reqwest::Method::GET {
            return Err(invalid());
        }
        let mut url = built.url().clone();
        url.set_query(None);
        url.set_fragment(None);

        let fallback_request = request.try_clone().ok_or_else(invalid)?;
        let response = client
            .post(format!("{}/shield/captcha/init", self.user_api))
            .json(&serde_json::json!({
                "action":format!("GET:{url}"),
                "captcha_token":config.captcha_token,
                "client_id":config.client_id,
                "device_id":config.device_id,
                "meta":{"user_id":account}
            }))
            .send()
            .await
            .map_err(api::network)?;
        let status = response.status();
        let data = api::auth_json("captcha", response).await;
        if ["url", "error_url"]
            .iter()
            .any(|key| !data[*key].is_null() && data[*key] != "")
        {
            eprintln!("xunlei auth failed stage=captcha reason=verification_required");
            return Err(login_required());
        }
        if status.is_success()
            && !api::failed(&data)
            && let Some(token) = data["captcha_token"]
                .as_str()
                .filter(|token| !token.is_empty() && *token != previous.captcha_token)
        {
            config.captcha_token = token.to_owned();
            if config.validate().is_ok() {
                self.latest(config.auth_version)?;
                match api::read(api::captcha(request, &config)?.bearer_auth(&config.access_token))
                    .await
                {
                    Ok(data) => {
                        self.persist(config).await?;
                        eprintln!("xunlei: captcha renewed");
                        return Ok(data);
                    }
                    Err(api::ReadError::Captcha) => {}
                    Err(err) => return Err(err.into_io()),
                }
            }
        }

        if let Some(refresher) = &self.captcha_refresher {
            let mut browser_config = self.latest(previous.auth_version)?;
            match refresher(browser_config.clone()).await {
                Ok(token) if !token.is_empty() && token != previous.captcha_token => {
                    browser_config.captcha_token = token;
                    browser_config.validate().map_err(|_| login_required())?;
                    self.latest(browser_config.auth_version)?;
                    let data = api::read(
                        api::captcha(fallback_request, &browser_config)?
                            .bearer_auth(&browser_config.access_token),
                    )
                    .await
                    .map_err(api::ReadError::into_io)?;
                    self.persist(browser_config).await?;
                    eprintln!("xunlei: captcha renewed via=browser");
                    return Ok(data);
                }
                Ok(_) => {
                    eprintln!("xunlei auth failed stage=captcha_browser reason=unchanged_token");
                    return Err(io::Error::other(FailureReason::Network));
                }
                Err(
                    err @ (CaptchaRefreshError::LoginRequired
                    | CaptchaRefreshError::VerificationRequired),
                ) => {
                    eprintln!(
                        "xunlei auth failed stage=captcha_browser reason={}",
                        err.reason()
                    );
                    return Err(login_required());
                }
                Err(CaptchaRefreshError::Timeout) => {
                    eprintln!("xunlei auth failed stage=captcha_browser reason=timeout");
                    return Err(io::Error::other(FailureReason::Timeout));
                }
                Err(err) => {
                    eprintln!(
                        "xunlei auth failed stage=captcha_browser reason={}",
                        err.reason()
                    );
                    return Err(io::Error::other(FailureReason::Network));
                }
            }
        }

        Err(login_required())
    }

    pub(super) async fn account(&self, client: &Client, revision: u64) -> io::Result<String> {
        let config = self.latest(revision)?;
        if config.access_token.is_empty() {
            // The grant is verified with /user/me before it is persisted.
            return self
                .renew(config, client.clone())
                .await?
                .account_id
                .ok_or_else(login_required);
        }
        let me = self
            .get(
                client,
                client.get(format!("{}/user/me", self.user_api)),
                revision,
            )
            .await?;
        let account = api::account(&me)?;
        let mut config = self.latest(revision)?;
        if config.account_id.as_ref().is_some_and(|id| *id != account) {
            return Err(login_required());
        }
        if config.account_id.is_none() {
            config.account_id = Some(account.clone());
            self.persist(config).await?;
        }
        self.membership.send_modify(|old| {
            let mut state = Membership::parse(&me, revision);
            if old.revision == revision {
                state.mode = old.mode;
            }
            *old = state;
        });
        Ok(account)
    }
}
