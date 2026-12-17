# Xunlei SMS Login `xunleiSmsProfileBusy` Fix (4.4.6)

2026-12-15. Fixes a bug in `4.4.5` where clicking "Send code" (`POST /api/v1/xunlei/sms-login/send`) returned `409 Conflict` with `error_class=xunleiSmsProfileBusy` even when no other browser session was running.

## Root Cause

1. **Alpine `su-exec` reset `HOME` to `/`**: `docker/Dockerfile` sets `ENV HOME=/config`, and `tini` (PID 1) starts with `HOME=/config`. However, `docker/entrypoint.sh` drops privileges via `exec /sbin/su-exec "$run_uid:$run_gid" /bin/sh /entrypoint.sh "$@"`. Because numeric NAS UIDs (e.g. `1002:1003`) have no `/etc/passwd` entry, Alpine `su-exec` overwrote `HOME` to `/` for the server process (`download_manager`).
2. **Profile creation attempted under `/`**: `src/backend/main.rs` read `HOME` directly, causing `Profile::open` to attempt creating `/.download-manager-xunlei` inside root-owned (`0755`) `/`, which failed with permission denied.
3. **Overbroad error mapping**: `src/backend/plugins/xunlei/web_login.rs` mapped every `Profile::open` failure to `SmsLoginError::ProfileBusy` (HTTP `409`), masking directory creation/permission/ownership failures as "another login session is using the browser".

## Changes

- **`docker/entrypoint.sh`**: Save configured `HOME` (default `/config`, avoiding `/`) in `DOWNLOAD_MANAGER_HOME` before `su-exec`, restore `HOME` and unset `DOWNLOAD_MANAGER_HOME` after re-exec, and fall back to `/config` when `HOME` is empty or `/`. Preserves `XDG_CONFIG_HOME`, `XDG_CACHE_HOME`, and `BAIDUPCS_GO_CONFIG_DIR`.
- **`src/backend/plugins/xunlei/web_login.rs` & `src/backend/main.rs`**: Add shared `resolve_browser_home_from` / `resolve_browser_home` used by both the server and `download_manager xunlei-web-login` CLI so both resolve `/config/.download-manager-xunlei` consistently even if `HOME` is `/` or unset when `/config` exists.
- **`src/backend/plugins/xunlei/browser/lib.rs` & `src/backend/plugins/xunlei/browser/sms_login.rs`**: Replace string errors from `Profile::open`/`Profile::open_at` with typed `ProfileError` (`InvalidPath`, `CreateFailed`, `OpenFailed`, `InspectFailed`, `InvalidPermissions`, `LockFailed`, `Busy` for `TryLockError::WouldBlock`). Map only `ProfileError::Busy` to `SmsLoginError::ProfileBusy` (HTTP `409`); map all other profile setup/permission/ownership failures to `SmsLoginError::ProfileUnavailable` (`xunleiSmsProfileUnavailable`, HTTP `503`) and log only the sanitized `reason` code.
- **`src/frontend/locale.js`**: Add Chinese and English localized messages for `xunleiSmsProfileUnavailable`.
- **Tests (`tests/backend/plugins/xunlei/browser/main.rs`, `tests/backend/plugins/xunlei/mod.rs`)**: Cover `ProfileError` classification, `SmsLoginError` mapping and HTTP statuses, browser home resolution with `HOME=/`, and `docker/entrypoint.sh` `HOME` restoration after `su-exec`.
