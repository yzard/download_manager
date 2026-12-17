# Xunlei Mixed Login Status & Drive Captcha Refresh Fix (4.4.7)

2026-12-15. Fixes a bug in `4.4.6` where Xunlei SMS login succeeded (`access_token_verified=true`, `refresh_verified=true`, `member_active=true`), yet 14 seconds later the background queue scan failed with `LoginRequired`, leaving the Xunlei settings card displaying contradictory states simultaneously:
- Red header: `登录失效，请更新凭据 · 检查于 20:46:15`
- Green SMS banner: `迅雷云盘登录成功，已保存凭据并开启自动续期。`
- Bottom status line: `迅雷登录失败，请在网页版检查会话并更新凭据。队列已保留。 · 已验证自动更新 · 访问令牌到期时间 ...`

## Root Cause

1. **Login-iframe `captcha_token` captured instead of drive `x-captcha-token`**:
   - During SMS login in headless Chromium, `CaptureBuffer` (`src/backend/plugins/xunlei/browser/lib.rs`) recorded headers and `/v1/shield/captcha/init` responses across all allowed Xunlei hosts including the `https://i.xunlei.com/` OAuth login iframe.
   - Because `has_network_device_id()` was already satisfied by login-iframe traffic, `SmsLoginSession::submit_code` returned immediately once the drive view appeared — before `https://pan.xunlei.com/` issued its `https://api-pan.xunlei.com/drive/v1/files` request carrying the drive `x-captcha-token`.
   - `storage_expression` also searched `localStorage` for `captcha_<client_id>.` (with a trailing dot) instead of `captcha_<client_id>` (the exact key used by `pan.xunlei.com`).
   - As a result, SQLite stored the login-iframe captcha token, which `/v1/user/me` and `/v1/auth/token` did not reject, but `GET https://api-pan.xunlei.com/drive/v1/files` rejected with `HTTP 400 error_code=9 error="captcha_invalid" detail="no client info found"`.
2. **Direct `/v1/shield/captcha/init` renewal without web client metadata rejected by Drive API**:
   - When `Xunlei::retry_captcha` (`src/backend/plugins/xunlei/login.rs`) renewed `captcha_token` directly via `POST /v1/shield/captcha/init` with only `meta: {"user_id": ...}`, Xunlei returned HTTP 200 with a captcha token that `api-pan.xunlei.com/drive/v1/files` still rejected with `captcha_invalid` (`no client info found`).
   - Drive API auth/captcha errors were also not logged by `api::read`, silently collapsing into `FailureReason::LoginRequired`.
3. **Frontend displayed stale SMS success alongside `login_failed` / `rejected` status**:
   - `renderCloudLogin()` (`src/frontend/app.js`) never cleared `#xunlei-sms-status` (`xunleiSmsVerified`, green) when the queue subsequently transitioned to `login_failed` / `rejected`.
   - `#xunlei-renew-status` unconditionally concatenated `xunleiReauth` with `xunleiAutomatic` (`已验证自动更新`) and `xunleiExpiry` on the same line when `queue.phase === "login_failed"` and `renewal_error === null`.

## Changes

- **`src/backend/plugins/xunlei/browser/lib.rs` & `src/backend/plugins/xunlei/browser/sms_login.rs`**:
  - Ignore `i.xunlei.com` login-iframe headers in `CaptureBuffer`; prioritize drive-API (`api-pan.xunlei.com/drive/...`) `x-client-id`, `x-device-id`, and `x-captcha-token` over login-iframe values.
  - Fix `storage_expression` to match both `captcha_<client_id>` and `captcha_<client_id>.*`.
  - Wait up to `DRIVE_CAPTCHA_GRACE` (8s, returning immediately once captured) after `drive_visible` so `pan.xunlei.com`'s drive `x-captcha-token` is captured during SMS/web login.
  - Add `refresh_drive_captcha_with_options`: loads the user's official `https://pan.xunlei.com/` web session in bundled headless Chromium (using the exclusive `0700` profile), syncs only the current `access_token` (with empty `refresh_token` so Chromium never races with `Xunlei::maintain`) and clears stale `captcha_<client_id>` via `Page.addScriptToEvaluateOnNewDocument`, captures the fresh official drive `x-captcha-token` via CDP without forging any signatures or bypassing challenges, and immediately shuts down Chromium.
- **`src/backend/plugins/xunlei/api.rs`, `login.rs` & `src/backend/main.rs`**:
  - Log sanitized `xunlei auth failed stage=drive ...` diagnostics on drive API auth/captcha rejections and classify `no client info found` (`client_info_missing`) and `captcha_token is empty` (`captcha_empty`) using allowlisted labels only.
  - Extend `Xunlei::retry_captcha` so that if direct `/v1/shield/captcha/init` produces a token still rejected with `ReadError::Captcha`, it falls back to `refresh_drive_captcha_with_options`, verifies the refreshed token on the retried drive request, and persists it to SQLite.
  - Map transient browser refresh errors (`ProfileBusy`, `Timeout`, etc.) to transient `FailureReason` instead of `LoginRequired`, preserving `LoginRequired` only for genuine sign-in/verification requirements.
- **`src/frontend/app.js`**:
  - Clear stale green SMS/refresh verification banners when Xunlei transitions to `login_failed` / `rejected` (without disturbing an active SMS code-entry flow).
  - Do not mix `xunleiReauth` with `xunleiAutomatic` or `xunleiExpiry` on the same status line when Xunlei is in `login_failed` / `rejected`.
- **Tests (`tests/backend/plugins/xunlei/browser/main.rs`, `tests/backend/plugins/xunlei/mod.rs`)**:
  - Cover login-iframe vs drive-API captcha capture priority, `refresh_drive_captcha_with_options` (token sync with empty `refresh_token`, challenge detection, login-required detection), sanitized drive captcha diagnostics, and backend `retry_captcha` browser fallback & error mapping.
