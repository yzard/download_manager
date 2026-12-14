use super::{Membership, api, changed, invalid};
use crate::{
    auth,
    settings::{Settings, XunleiSettings},
    storage,
    worker::FailureReason,
};
use reqwest::{Client, RequestBuilder};
use serde::Deserialize;
use serde_json::Value;
use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::{Mutex, watch};

#[derive(Clone)]
pub struct Xunlei {
    settings: watch::Sender<Settings>,
    save_lock: Arc<Mutex<()>>,
    renewal: Arc<Mutex<()>>,
    database: PathBuf,
    pub(super) user_api: String,
    pub(super) membership: watch::Sender<Membership>,
}

#[derive(Deserialize)]
struct Grant {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: i64,
}

pub(super) fn login_required() -> io::Error {
    io::Error::other(FailureReason::LoginRequired)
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
            membership: watch::channel(Membership::default()).0,
            user_api: "https://xluser-ssl.xunlei.com/v1".into(),
        }
    }

    pub fn membership(&self, revision: u64) -> Membership {
        let state = *self.membership.borrow();
        if state.revision == revision {
            state.current()
        } else {
            Membership::default()
        }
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

    async fn renew(&self, previous: XunleiSettings, client: Client) -> io::Result<XunleiSettings> {
        // Establish the account with the original bearer before trusting a refresh grant.
        if previous.refresh_token.is_empty() || previous.account_id.is_none() {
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
        let mut config = self.latest(previous.auth_version)?;
        if config.access_token != previous.access_token || config.expires_at != previous.expires_at
        {
            return Ok(config);
        }
        let response = api::captcha(
            client.post(format!("{}/auth/token", self.user_api)),
            &config,
        )?
        .json(&serde_json::json!({
            "client_id":config.client_id,
            "grant_type":"refresh_token",
            "refresh_token":config.refresh_token,
        }))
        .send()
        .await
        .map_err(api::network)?;
        if !response.status().is_success() {
            return Err(if response.status().is_client_error() {
                login_required()
            } else {
                invalid()
            });
        }
        let data = api::decode(response).await.map_err(|_| login_required())?;
        let grant: Grant = serde_json::from_value(data).map_err(|_| invalid())?;
        if grant.expires_in <= 0 {
            return Err(invalid());
        }
        config.access_token = grant.access_token;
        if let Some(token) = grant.refresh_token.filter(|t| !t.is_empty()) {
            config.refresh_token = token;
        }
        config.expires_at = Some(
            auth::now()?
                .checked_add(grant.expires_in)
                .ok_or_else(invalid)?,
        );
        config.validate().map_err(|_| invalid())?;
        let request = api::captcha(client.get(format!("{}/user/me", self.user_api)), &config)?
            .bearer_auth(&config.access_token);
        let me = api::read(request).await.map_err(api::ReadError::into_io);
        let (account, membership) = match me.and_then(|data| {
            Ok((
                api::account(&data)?,
                Membership::parse(&data, config.auth_version),
            ))
        }) {
            Ok(id) => id,
            Err(error) => {
                // The refresh token may already have rotated. Keep it for another
                // attempt, without enabling an unverified bearer on the active queue.
                if config.refresh_token != previous.refresh_token {
                    config.access_token = previous.access_token;
                    config.expires_at = previous.expires_at;
                    self.persist(config).await?;
                }
                return Err(error);
            }
        };
        if config.account_id.as_deref() != Some(account.as_str()) {
            return Err(login_required());
        }
        self.persist(config.clone()).await?;
        self.membership.send_modify(|old| {
            *old = Membership {
                mode: old.mode,
                ..membership
            }
        });
        Ok(config)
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
            config = self.renew(config, client.clone()).await?;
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
        if refresh {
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
            if !response.status().is_success() {
                return Err(login_required());
            }
            let data = api::decode(response).await.map_err(|_| login_required())?;
            if ["url", "error_url"]
                .iter()
                .any(|key| !data[*key].is_null() && data[*key] != "")
            {
                return Err(login_required());
            }
            config.captcha_token = data["captcha_token"]
                .as_str()
                .filter(|token| !token.is_empty() && *token != previous.captcha_token)
                .ok_or_else(login_required)?
                .to_owned();
            config.validate().map_err(|_| login_required())?;
        }
        self.latest(config.auth_version)?;
        let data = api::read(api::captcha(request, &config)?.bearer_auth(&config.access_token))
            .await
            .map_err(api::ReadError::into_io)?;
        if refresh {
            self.persist(config).await?;
            eprintln!("xunlei: captcha renewed");
        }
        Ok(data)
    }

    pub(super) async fn account(&self, client: &Client, revision: u64) -> io::Result<String> {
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
