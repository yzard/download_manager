//! Headless Chrome automation for Xunlei phone + SMS web login via CDP.
//!
//! Drives the official `https://pan.xunlei.com/` login page (and its official
//! `https://i.xunlei.com/` OAuth iframe) inside headless Chrome, captures the
//! resulting web session credentials via CDP, and never logs phone numbers,
//! SMS verification codes, tokens, or raw provider messages.

use crate::{
    AuthEndpoint, CaptureBuffer, CapturedCredentials, DRIVE_CAPTCHA_GRACE, Profile, ProfileError,
    allowed_api_url, attach_network_capture, build_browser_config, classify_endpoint, poll_state,
    read_storage, state_expression, storage_expression,
};
use chromiumoxide::{
    browser::Browser,
    cdp::{
        browser_protocol::network::{
            ClearBrowserCookiesParams, EventLoadingFinished, EventResponseReceived,
            GetResponseBodyParams, RequestId,
        },
        js_protocol::runtime::{EvaluateParams, ExecutionContextId},
    },
    page::Page,
};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::{Instant, sleep, timeout};

const PAGE_READY_TIMEOUT: Duration = Duration::from_secs(30);
const SEND_SMS_TIMEOUT: Duration = Duration::from_secs(18);
const VERIFY_LOGIN_TIMEOUT: Duration = Duration::from_secs(35);
const EVAL_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LaunchOptions {
    pub no_sandbox: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SmsSendResult {
    pub cooldown_seconds: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmsLoginError {
    BrowserUnavailable,
    BrowserLaunchFailed,
    ProfileBusy,
    ProfileUnavailable,
    PageLoadFailed,
    InvalidPhone,
    InvalidCode,
    RateLimited,
    VerificationRequired,
    CodeRejected,
    SendCodeFailed,
    LoginFailed,
    CredentialsMissing,
    SessionExpired,
    Timeout,
}

impl From<ProfileError> for SmsLoginError {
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

impl SmsLoginError {
    /// Whether this error leaves the browser login form usable for another code entry.
    pub fn keeps_session(self) -> bool {
        matches!(self, Self::InvalidCode | Self::CodeRejected)
    }

    /// Stable frontend/backend localization key (never contains secrets or raw upstream text).
    pub fn error_key(self) -> &'static str {
        match self {
            Self::BrowserUnavailable => "xunleiSmsBrowserUnavailable",
            Self::BrowserLaunchFailed => "xunleiSmsBrowserLaunchFailed",
            Self::ProfileBusy => "xunleiSmsProfileBusy",
            Self::ProfileUnavailable => "xunleiSmsProfileUnavailable",
            Self::PageLoadFailed => "xunleiSmsPageLoadFailed",
            Self::InvalidPhone => "xunleiSmsInvalidPhone",
            Self::InvalidCode => "xunleiSmsInvalidCode",
            Self::RateLimited => "xunleiSmsRateLimited",
            Self::VerificationRequired => "xunleiSmsVerificationRequired",
            Self::CodeRejected => "xunleiSmsCodeRejected",
            Self::SendCodeFailed => "xunleiSmsSendFailed",
            Self::LoginFailed => "xunleiSmsLoginFailed",
            Self::CredentialsMissing => "xunleiSmsCredentialsMissing",
            Self::SessionExpired => "xunleiSmsSessionExpired",
            Self::Timeout => "xunleiSmsTimeout",
        }
    }
}

/// Normalize and validate a mainland China mobile phone number for Xunlei's +86 form.
pub fn normalize_phone(raw: &str) -> Result<String, SmsLoginError> {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_ascii_whitespace() && *c != '-')
        .collect();
    let stripped = cleaned
        .strip_prefix("+86")
        .or_else(|| cleaned.strip_prefix("0086"))
        .or_else(|| {
            if cleaned.len() == 13 && cleaned.starts_with("861") {
                cleaned.strip_prefix("86")
            } else {
                None
            }
        })
        .unwrap_or(&cleaned);
    let bytes = stripped.as_bytes();
    if bytes.len() == 11
        && bytes[0] == b'1'
        && (b'3'..=b'9').contains(&bytes[1])
        && bytes.iter().all(u8::is_ascii_digit)
    {
        Ok(stripped.to_owned())
    } else {
        Err(SmsLoginError::InvalidPhone)
    }
}

/// Normalize and validate an SMS verification code (4 to 8 ASCII digits).
pub fn normalize_sms_code(raw: &str) -> Result<String, SmsLoginError> {
    let trimmed = raw.trim();
    if (4..=8).contains(&trimmed.len()) && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        Ok(trimmed.to_owned())
    } else {
        Err(SmsLoginError::InvalidCode)
    }
}

#[derive(Default)]
struct NetworkSignals {
    captcha_required: bool,
    rate_limited: bool,
    code_rejected: bool,
    invalid_phone: bool,
}

impl NetworkSignals {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn record_api_response(&mut self, status: u16, data: &Value) {
        if status == 429 {
            self.rate_limited = true;
        }
        let error = data["error"].as_str().unwrap_or("");
        let code = data["error_code"]
            .as_i64()
            .or_else(|| data["error_code"].as_str().and_then(|s| s.parse().ok()));
        let has_challenge_url = ["url", "error_url"]
            .iter()
            .any(|k| data[*k].as_str().is_some_and(|v| !v.is_empty()));

        if has_challenge_url
            || code == Some(9)
            || matches!(
                error,
                "captcha_required" | "captcha_invalid" | "verification_required" | "risk_control"
            )
        {
            self.captcha_required = true;
        } else if matches!(
            error,
            "rate_limit" | "too_many_requests" | "sms_send_limit" | "frequency_limit"
        ) || matches!(code, Some(4022 | 4128 | 4129))
        {
            self.rate_limited = true;
        } else if matches!(
            error,
            "invalid_code" | "verification_code_invalid" | "verification_code_expired"
        ) || matches!(code, Some(4124 | 4125))
        {
            self.code_rejected = true;
        } else if matches!(error, "invalid_phone" | "invalid_phone_number") {
            self.invalid_phone = true;
        }
    }
}

fn classify_page_note(note: &str, verify_step: bool) -> SmsLoginError {
    let lower = note.to_ascii_lowercase();
    if note.contains("滑块")
        || note.contains("图形")
        || note.contains("拼图")
        || note.contains("安全验证")
        || note.contains("风险")
        || note.contains("风控")
        || lower.contains("captcha")
    {
        return SmsLoginError::VerificationRequired;
    }
    if note.contains("频繁")
        || note.contains("上限")
        || note.contains("稍后")
        || note.contains("次数")
        || lower.contains("too many")
        || lower.contains("limit")
    {
        return SmsLoginError::RateLimited;
    }
    if note.contains("手机号") || note.contains("手机号码") || lower.contains("phone") {
        return SmsLoginError::InvalidPhone;
    }
    if verify_step
        && (note.contains("验证码")
            || note.contains("过期")
            || note.contains("错误")
            || note.contains("失效")
            || lower.contains("code"))
    {
        return SmsLoginError::CodeRejected;
    }
    if verify_step {
        SmsLoginError::LoginFailed
    } else {
        SmsLoginError::SendCodeFailed
    }
}

#[derive(Deserialize)]
struct SendPollResult {
    kind: String,
    #[serde(default)]
    cooldown: Option<u32>,
    #[serde(default)]
    text: String,
}

#[derive(Deserialize)]
struct VerifyPollResult {
    kind: String,
    #[serde(default)]
    text: String,
}

async fn eval_in_context<T: serde::de::DeserializeOwned>(
    page: &Page,
    ctx: ExecutionContextId,
    expression: String,
) -> Option<T> {
    let params = EvaluateParams::builder()
        .expression(expression)
        .context_id(ctx)
        .return_by_value(true)
        .build()
        .ok()?;
    let eval = timeout(EVAL_TIMEOUT, page.evaluate_expression(params))
        .await
        .ok()?
        .ok()?;
    eval.into_value::<T>().ok()
}

async fn find_login_frame_context(page: &Page) -> Option<ExecutionContextId> {
    let frames = timeout(Duration::from_secs(4), page.frames())
        .await
        .ok()?
        .ok()?;
    let mut prioritized = Vec::with_capacity(frames.len());
    let mut fallback = Vec::new();
    for frame_id in frames {
        let url = page
            .frame_url(frame_id.clone())
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        if url.contains("i.xunlei.com") || url.contains("/auth") || url.contains("login-frame") {
            prioritized.push(frame_id);
        } else {
            fallback.push(frame_id);
        }
    }
    prioritized.extend(fallback);

    const PROBE_EXPR: &str = r#"(() => {
      const visible = el => el && el.getClientRects().length > 0 && getComputedStyle(el).visibility !== 'hidden';
      const phone = document.querySelector('input[placeholder*="手机号"], input[type="tel"], .xlubase-login-input');
      const codeBtn = document.querySelector('.xlubase-login-content__code');
      const smsTab = Array.from(document.querySelectorAll('.xluweb-login-tabs__item')).find(el => (el.innerText || '').includes('手机'));
      return Boolean((phone && visible(phone)) || (codeBtn && visible(codeBtn)) || (smsTab && visible(smsTab)));
    })()"#;

    for frame_id in prioritized {
        if let Ok(Some(ctx)) = page.frame_execution_context(frame_id).await
            && eval_in_context::<bool>(page, ctx, PROBE_EXPR.to_owned()).await == Some(true)
        {
            return Some(ctx);
        }
    }
    None
}

async fn attach_signal_listener(
    page: &Page,
    signals: Arc<Mutex<NetworkSignals>>,
    test_origin: Option<String>,
) -> Result<Vec<tokio::task::JoinHandle<()>>, SmsLoginError> {
    let pending: Arc<Mutex<HashMap<RequestId, u16>>> = Arc::default();

    let mut resp_events = page
        .event_listener::<EventResponseReceived>()
        .await
        .map_err(|_| SmsLoginError::PageLoadFailed)?;
    let resp_pending = pending.clone();
    let resp_origin = test_origin;
    let resp_task = tokio::spawn(async move {
        while let Some(event) = resp_events.next().await {
            let Some(url) = allowed_api_url(&event.response.url, resp_origin.as_deref()) else {
                continue;
            };
            let path = url.path();
            let relevant = path.contains("/v1/auth/")
                || path.contains("/v1/shield/")
                || matches!(
                    classify_endpoint(&url),
                    Some(AuthEndpoint::Token | AuthEndpoint::Captcha)
                );
            if relevant {
                let status = u16::try_from(event.response.status).unwrap_or(0);
                let mut guard = resp_pending.lock().unwrap_or_else(|e| e.into_inner());
                guard.insert(event.request_id.clone(), status);
            }
        }
    });

    let mut done_events = page
        .event_listener::<EventLoadingFinished>()
        .await
        .map_err(|_| SmsLoginError::PageLoadFailed)?;
    let done_page = page.clone();
    let done_pending = pending;
    let done_signals = signals;
    let done_task = tokio::spawn(async move {
        while let Some(event) = done_events.next().await {
            let status = {
                let mut guard = done_pending.lock().unwrap_or_else(|e| e.into_inner());
                guard.remove(&event.request_id)
            };
            let Some(status) = status else {
                continue;
            };
            let Ok(Ok(body)) = timeout(
                Duration::from_secs(4),
                done_page.execute(GetResponseBodyParams::new(event.request_id.clone())),
            )
            .await
            else {
                continue;
            };
            let bytes = if body.result.base64_encoded {
                use base64::Engine;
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
            let mut guard = done_signals.lock().unwrap_or_else(|e| e.into_inner());
            guard.record_api_response(status, &data);
        }
    });

    Ok(vec![resp_task, done_task])
}

/// Active headless Chrome session waiting for the user's SMS code on the official Xunlei page.
pub struct SmsLoginSession {
    browser: Browser,
    page: Page,
    origin: String,
    buffer: Arc<Mutex<CaptureBuffer>>,
    signals: Arc<Mutex<NetworkSignals>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    pump: tokio::task::JoinHandle<()>,
    _profile: Profile,
}

impl Drop for SmsLoginSession {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        self.pump.abort();
        // Browser::drop terminates the owned Chromium child process if close() was not awaited.
    }
}

impl SmsLoginSession {
    /// Launch headless Chrome, open the official Xunlei login page, enter the phone number,
    /// and trigger the official "send verification code" action.
    pub async fn start(
        exe: &Path,
        profile: Profile,
        url: &str,
        phone: &str,
        options: LaunchOptions,
    ) -> Result<(Self, SmsSendResult), SmsLoginError> {
        let normalized_phone = normalize_phone(phone)?;
        let config = build_browser_config(exe, &profile, true, options)
            .map_err(|_| SmsLoginError::BrowserLaunchFailed)?;
        let (browser, mut handler) = Browser::launch(config)
            .await
            .map_err(|_| SmsLoginError::BrowserLaunchFailed)?;
        let pump = tokio::spawn(async move { while let Some(Ok(_)) = handler.next().await {} });

        let page = match timeout(Duration::from_secs(10), browser.new_page("about:blank")).await {
            Ok(Ok(page)) => page,
            _ => {
                shutdown_browser(browser, pump, Vec::new()).await;
                return Err(SmsLoginError::PageLoadFailed);
            }
        };

        let origin = url.trim_end_matches('/').to_owned();
        let test_origin = if origin == crate::SITE.trim_end_matches('/') {
            None
        } else {
            Some(origin.clone())
        };
        let buffer = Arc::new(Mutex::new(CaptureBuffer::default()));
        let signals = Arc::new(Mutex::new(NetworkSignals::default()));
        let mut tasks =
            match attach_network_capture(&page, buffer.clone(), test_origin.clone()).await {
                Ok(tasks) => tasks,
                Err(_) => {
                    shutdown_browser(browser, pump, Vec::new()).await;
                    return Err(SmsLoginError::PageLoadFailed);
                }
            };
        match attach_signal_listener(&page, signals.clone(), test_origin).await {
            Ok(extra) => tasks.extend(extra),
            Err(err) => {
                shutdown_browser(browser, pump, tasks).await;
                return Err(err);
            }
        }

        let mut session = Self {
            browser,
            page,
            origin,
            buffer,
            signals,
            tasks,
            pump,
            _profile: profile,
        };

        // Ensure a fresh official login flow instead of reusing stale cookies or tokens.
        let _ = timeout(
            Duration::from_secs(4),
            session.page.execute(ClearBrowserCookiesParams::default()),
        )
        .await;

        if session
            .page
            .evaluate_expression(format!("location.assign('{url}')"))
            .await
            .is_err()
        {
            session.close().await;
            return Err(SmsLoginError::PageLoadFailed);
        }

        let ctx = match session.wait_for_login_frame(url).await {
            Ok(ctx) => ctx,
            Err(err) => {
                session.close().await;
                return Err(err);
            }
        };

        match session.trigger_send_code(ctx, &normalized_phone).await {
            Ok(result) => Ok((session, result)),
            Err(err) => {
                session.close().await;
                Err(err)
            }
        }
    }

    async fn wait_for_login_frame(
        &mut self,
        url: &str,
    ) -> Result<ExecutionContextId, SmsLoginError> {
        let state_expr = state_expression(&self.origin);
        let deadline = Instant::now() + PAGE_READY_TIMEOUT;
        let mut cleared_storage = false;
        while Instant::now() < deadline {
            if self.pump.is_finished() {
                return Err(SmsLoginError::SessionExpired);
            }
            if let Some(ctx) = find_login_frame_context(&self.page).await {
                return Ok(ctx);
            }
            // If the browser profile had an old localStorage session showing the drive,
            // clear site storage once and reload so the official login form appears.
            if !cleared_storage && matches!(poll_state(&self.page, &state_expr).await, Ok(2)) {
                cleared_storage = true;
                let _ = timeout(
                    EVAL_TIMEOUT,
                    self.page.evaluate_expression(
                        "(() => { try { localStorage.clear(); sessionStorage.clear(); } catch {} })()",
                    ),
                )
                .await;
                let _ = timeout(
                    Duration::from_secs(4),
                    self.page.execute(ClearBrowserCookiesParams::default()),
                )
                .await;
                let _ = self
                    .page
                    .evaluate_expression(format!("location.assign('{url}')"))
                    .await;
            }
            sleep(Duration::from_millis(300)).await;
        }
        Err(SmsLoginError::PageLoadFailed)
    }

    async fn trigger_send_code(
        &mut self,
        ctx: ExecutionContextId,
        phone: &str,
    ) -> Result<SmsSendResult, SmsLoginError> {
        self.signals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset();

        let phone_json = serde_json::to_string(phone).map_err(|_| SmsLoginError::InvalidPhone)?;
        let fill_and_send = format!(
            r#"(() => {{
          const visible = el => el && el.getClientRects().length > 0 && getComputedStyle(el).visibility !== 'hidden';
          const tabs = Array.from(document.querySelectorAll('.xluweb-login-tabs__item'));
          const smsTab = tabs.find(el => (el.innerText || '').includes('手机') && visible(el));
          if (smsTab && !smsTab.classList.contains('is-active')) {{
            smsTab.click();
          }}
          const phoneInput = Array.from(document.querySelectorAll('input[placeholder*="手机号"], input[type="tel"], .xlubase-login-input'))
            .find(visible);
          if (!phoneInput) return 'missing_phone_input';
          const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set;
          phoneInput.focus();
          setter.call(phoneInput, {phone_json});
          phoneInput.dispatchEvent(new Event('input', {{ bubbles: true }}));
          phoneInput.dispatchEvent(new Event('change', {{ bubbles: true }}));
          const checkbox = document.querySelector('.xlucommon-login-checkbox');
          if (checkbox && !checkbox.checked) {{
            checkbox.click();
          }}
          const sendBtn = document.querySelector('.xlubase-login-content__code');
          if (!sendBtn || !visible(sendBtn)) return 'missing_send_button';
          sendBtn.click();
          return 'clicked';
        }})()"#
        );

        let action = eval_in_context::<String>(&self.page, ctx, fill_and_send)
            .await
            .ok_or(SmsLoginError::PageLoadFailed)?;
        if action != "clicked" {
            return Err(SmsLoginError::PageLoadFailed);
        }

        const POLL_SEND_EXPR: &str = r#"(() => {
          const visible = el => el && el.getClientRects().length > 0 && getComputedStyle(el).visibility !== 'hidden';
          const cover = document.querySelector('.xlucommon-login-cover');
          if (cover && visible(cover)) {
            const okBtn = cover.querySelector('.xlucommon-login-button:not(.xlucommon-login-button--other)');
            if (okBtn) {
              okBtn.click();
              return { kind: 'confirming' };
            }
          }
          const shield = document.querySelector('#shield-app');
          if (shield && (shield.children.length > 0 || (shield.innerText || '').trim().length > 0)) {
            const rect = shield.getBoundingClientRect();
            if (rect.width > 0 || rect.height > 0 || shield.querySelector('iframe, canvas, img')) {
              return { kind: 'verification_required' };
            }
          }
          const risk = document.querySelector('[class*="common-risk"], [class*="geetest"], [class*="nc_wrapper"], [class*="tcaptcha"]');
          if (risk && visible(risk) && risk.getBoundingClientRect().height > 10) {
            return { kind: 'verification_required' };
          }
          const btn = document.querySelector('.xlubase-login-content__code');
          const btnText = btn ? (btn.innerText || '').trim() : '';
          const disabled = btn ? (btn.classList.contains('is-disabled') || btn.getAttribute('aria-disabled') === 'true') : false;
          const m = btnText.match(/(\d+)\s*(?:秒|s\b)/i);
          if (m) {
            return { kind: 'sent', cooldown: Number(m[1]) };
          }
          if (disabled && btnText && btnText !== '获取验证码' && btnText !== '重新获取') {
            return { kind: 'sent', cooldown: 60 };
          }
          const note = document.querySelector('.xlucommon-login-note.is-show') || document.querySelector('.xlucommon-login-note');
          const noteText = note ? (note.innerText || '').trim() : '';
          if (noteText) {
            return { kind: 'note', text: noteText };
          }
          return { kind: 'waiting' };
        })()"#;

        let deadline = Instant::now() + SEND_SMS_TIMEOUT;
        while Instant::now() < deadline {
            if self.pump.is_finished() {
                return Err(SmsLoginError::SessionExpired);
            }
            {
                let sig = self.signals.lock().unwrap_or_else(|e| e.into_inner());
                if sig.captcha_required {
                    return Err(SmsLoginError::VerificationRequired);
                }
                if sig.rate_limited {
                    return Err(SmsLoginError::RateLimited);
                }
                if sig.invalid_phone {
                    return Err(SmsLoginError::InvalidPhone);
                }
            }
            if let Some(res) =
                eval_in_context::<SendPollResult>(&self.page, ctx, POLL_SEND_EXPR.to_owned()).await
            {
                match res.kind.as_str() {
                    "sent" => {
                        let cooldown = res.cooldown.unwrap_or(60).clamp(1, 300);
                        return Ok(SmsSendResult {
                            cooldown_seconds: cooldown,
                        });
                    }
                    "verification_required" => return Err(SmsLoginError::VerificationRequired),
                    "note" => return Err(classify_page_note(&res.text, false)),
                    _ => {}
                }
            }
            sleep(Duration::from_millis(250)).await;
        }
        Err(SmsLoginError::Timeout)
    }

    /// Submit the user's SMS verification code on the official page and capture the web session credentials.
    pub async fn submit_code(&mut self, code: &str) -> Result<CapturedCredentials, SmsLoginError> {
        let normalized_code = normalize_sms_code(code)?;
        if self.pump.is_finished() {
            return Err(SmsLoginError::SessionExpired);
        }
        let ctx = find_login_frame_context(&self.page)
            .await
            .ok_or(SmsLoginError::SessionExpired)?;

        self.signals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset();

        let code_json =
            serde_json::to_string(&normalized_code).map_err(|_| SmsLoginError::InvalidCode)?;
        let submit_expr = format!(
            r#"(() => {{
          const visible = el => el && el.getClientRects().length > 0 && getComputedStyle(el).visibility !== 'hidden';
          const codeInput = Array.from(document.querySelectorAll('input[placeholder*="验证码"]')).find(visible)
            || Array.from(document.querySelectorAll('.xlubase-login-input')).filter(visible)[1];
          if (!codeInput) return 'missing_code_input';
          const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set;
          codeInput.focus();
          setter.call(codeInput, {code_json});
          codeInput.dispatchEvent(new Event('input', {{ bubbles: true }}));
          codeInput.dispatchEvent(new Event('change', {{ bubbles: true }}));
          const checkbox = document.querySelector('.xlucommon-login-checkbox');
          if (checkbox && !checkbox.checked) {{
            checkbox.click();
          }}
          const submitBtn = document.querySelector('.xluweb-login-button-wrapper button, .xluweb-login-panel button.xlucommon-login-button');
          if (!submitBtn || !visible(submitBtn)) return 'missing_submit_button';
          submitBtn.click();
          return 'clicked';
        }})()"#
        );

        let action = eval_in_context::<String>(&self.page, ctx, submit_expr)
            .await
            .ok_or(SmsLoginError::SessionExpired)?;
        if action != "clicked" {
            return Err(SmsLoginError::SessionExpired);
        }

        const POLL_VERIFY_EXPR: &str = r#"(() => {
          const visible = el => el && el.getClientRects().length > 0 && getComputedStyle(el).visibility !== 'hidden';
          const cover = document.querySelector('.xlucommon-login-cover');
          if (cover && visible(cover)) {
            const okBtn = cover.querySelector('.xlucommon-login-button:not(.xlucommon-login-button--other)');
            if (okBtn) {
              okBtn.click();
              return { kind: 'confirming' };
            }
          }
          const shield = document.querySelector('#shield-app');
          if (shield && (shield.children.length > 0 || (shield.innerText || '').trim().length > 0)) {
            const rect = shield.getBoundingClientRect();
            if (rect.width > 0 || rect.height > 0 || shield.querySelector('iframe, canvas, img')) {
              return { kind: 'verification_required' };
            }
          }
          const risk = document.querySelector('[class*="common-risk"], [class*="geetest"], [class*="nc_wrapper"], [class*="tcaptcha"]');
          if (risk && visible(risk) && risk.getBoundingClientRect().height > 10) {
            return { kind: 'verification_required' };
          }
          const note = document.querySelector('.xlucommon-login-note.is-show') || document.querySelector('.xlucommon-login-note');
          const noteText = note ? (note.innerText || '').trim() : '';
          if (noteText) {
            return { kind: 'note', text: noteText };
          }
          return { kind: 'waiting' };
        })()"#;

        let state_expr = state_expression(&self.origin);
        let storage_expr = storage_expression(&self.origin);
        let deadline = Instant::now() + VERIFY_LOGIN_TIMEOUT;
        let mut drive_since: Option<Instant> = None;

        while Instant::now() < deadline {
            if self.pump.is_finished() {
                return Err(SmsLoginError::SessionExpired);
            }
            let page_state = poll_state(&self.page, &state_expr).await.unwrap_or(0);
            if page_state == 2 {
                let first_seen = *drive_since.get_or_insert_with(Instant::now);
                read_storage(&self.page, &storage_expr, &self.buffer).await;
                let (built, has_net_device, has_drive_captcha) = {
                    let guard = self.buffer.lock().unwrap_or_else(|e| e.into_inner());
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
                    return Ok(credentials);
                }
                if first_seen.elapsed() >= Duration::from_secs(10) {
                    return self
                        .buffer
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .build()
                        .ok_or(SmsLoginError::CredentialsMissing);
                }
                sleep(Duration::from_millis(300)).await;
                continue;
            }
            drive_since = None;

            {
                let sig = self.signals.lock().unwrap_or_else(|e| e.into_inner());
                if sig.captcha_required {
                    return Err(SmsLoginError::VerificationRequired);
                }
                if sig.code_rejected {
                    return Err(SmsLoginError::CodeRejected);
                }
                if sig.rate_limited {
                    return Err(SmsLoginError::RateLimited);
                }
            }

            if let Some(login_ctx) = find_login_frame_context(&self.page).await
                && let Some(res) = eval_in_context::<VerifyPollResult>(
                    &self.page,
                    login_ctx,
                    POLL_VERIFY_EXPR.to_owned(),
                )
                .await
            {
                match res.kind.as_str() {
                    "verification_required" => return Err(SmsLoginError::VerificationRequired),
                    "note" => return Err(classify_page_note(&res.text, true)),
                    _ => {}
                }
            }

            sleep(Duration::from_millis(300)).await;
        }

        if drive_since.is_some() {
            return self
                .buffer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .build()
                .ok_or(SmsLoginError::CredentialsMissing);
        }
        Err(SmsLoginError::Timeout)
    }

    /// Cleanly shut down the headless Chrome process and release the profile lock.
    pub async fn close(mut self) {
        let tasks = std::mem::take(&mut self.tasks);
        for task in tasks {
            task.abort();
        }
        let shutdown = timeout(Duration::from_secs(6), async {
            let _ = self.browser.close().await;
            self.browser.wait().await
        })
        .await;
        if !matches!(shutdown, Ok(Ok(_))) {
            let _ = self.browser.kill().await;
            let _ = self.browser.wait().await;
        }
        self.pump.abort();
    }
}

async fn shutdown_browser(
    mut browser: Browser,
    pump: tokio::task::JoinHandle<()>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
) {
    for task in tasks {
        task.abort();
    }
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
}
