# 迅雷网页登录与容器内无头 Chromium 登录

2026-12-15，版本 4.4.5。容器镜像已切换为基于 `alpine:3.22`（同时支持 `linux/amd64` 与 `linux/arm64`）并内置无头 Chromium（`/usr/bin/chromium`）、中文字体（`font-wqy-zenhei`）、`su-exec` 与 `tini`。用户可直接通过 NAS 上的 Download Manager 网页界面完成迅雷官方手机号与短信验证码登录，无需依赖外部 Mac。

## 已实现能力

1. **容器内无头 Chromium（`docker/Dockerfile`、`docker/entrypoint.sh`）**
   - 基于 `alpine:3.22` 安装 `chromium`、`font-wqy-zenhei`、`ca-certificates`、`tzdata`、`su-exec`、`tini`。
   - 保留原有运行时契约：`PUID`/`PGID`（NAS 上为 `1002:1003`）、`UMASK`、`TZ`、`/data`、`/config`、`/downloads`、BaiduPCS-Go v4.0.2 与 `serve`/`setup-code`/`import-baidu`/`xunlei-web-login` 入口。
   - 使用 `HOME=/config`、`XDG_CONFIG_HOME=/config/.chromium-config`、`XDG_CACHE_HOME=/tmp/chromium-cache`、`CHROMIUM_NO_SANDBOX=1` 让非 root 用户可直接启动无头 Chromium；`entrypoint.sh` 在 `su-exec` 降权后恢复 `HOME`（默认 `/config`），避免无 `/etc/passwd` 记录的数字 UID 被重置为 `HOME=/`；`tini` 负责回收 Chromium 子进程并转发退出信号。

2. **无头 Chromium 手机短信官方登录与 CDP 会话捕获（`src/backend/plugins/xunlei/browser/sms_login.rs`、`src/backend/plugins/xunlei/browser/lib.rs`）**
   - 专用浏览器目录位于 `$HOME/.download-manager-xunlei`（容器内即 `/config/.download-manager-xunlei`，服务端与 `xunlei-web-login` CLI 共用同一路径解析，且在 `HOME` 为 `/` 或缺失时回退到 `/config`），权限 `0700`，使用 `O_NOFOLLOW`、UID 校验和排他文件锁；仅在文件锁被其他会话持有时返回 `xunleiSmsProfileBusy`（HTTP 409），目录创建、权限、属主或打开异常会返回脱敏的 `xunleiSmsProfileUnavailable`（HTTP 503）。
   - `SmsLoginSession::start` 启动无头 Chromium，清除旧的迅雷站点会话，打开 `https://pan.xunlei.com/`，定位官方登录页及其 `https://i.xunlei.com/` OAuth iframe，填入用户提交的手机号、勾选协议并触发官方「获取验证码」。
   - `SmsLoginSession::submit_code` 在同一活跃无头浏览器会话中填入用户收到的短信验证码并点击官方「登录」；登录进入云盘界面后，仅针对官方迅雷 HTTPS 域名通过 CDP `Network` 事件和 `localStorage` 捕获 `access_token`、`refresh_token`、`client_id`、`device_id` 与云盘 API 请求上的 `x-captcha-token`（忽略 `i.xunlei.com` 登录 iframe 的临时验证码令牌），随即关闭无头浏览器并释放锁。
   - 当云盘接口返回 `captcha_invalid` 且直接 `POST /v1/shield/captcha/init` 无法通过云盘接口校验时，后端会通过容器内无头 Chromium 打开本机官方 `pan.xunlei.com` 会话（仅同步当前 `access_token`，不向浏览器写入 `refresh_token` 以避免与自动续期竞争），刷新并持久化官方云盘 `x-captcha-token`，不伪造签名也不绕过图形/滑块验证。
   - 若验证码错误会保留浏览器会话供直接重新输入；若迅雷触发图形/滑块等额外安全验证，程序不会尝试绕过，而是关闭浏览器并返回脱敏错误提示；空闲会话超过 5 分钟或关闭设置对话框/退出账号时自动关闭浏览器释放内存。
   - 绝不持久化或记录手机号、短信验证码、令牌或原始上游文本。

3. **后端已认证接口与凭据校验持久化（`src/backend/`）**
   - `POST /api/v1/xunlei/sms-login/send`：需要已登录会话及同源校验；驱动容器内无头 Chromium 发送官方短信验证码，返回脱敏状态与倒计时秒数。
   - `POST /api/v1/xunlei/sms-login/verify`：需要已登录会话及同源校验；提交短信验证码并捕获官方网页会话，随即通过 `Xunlei::login_web_session` 校验 `/v1/user/me` 与 `POST /v1/auth/token` 刷新轮换，持久化到 `/data/download_manager.sqlite3`（保持 `local_device = true` 保留 `device_id`），响应仅返回不含任何令牌的 `XunleiView`。
   - `POST /api/v1/xunlei/sms-login/cancel`：取消当前未完成的无头浏览器短信登录会话。
   - 原有 `POST /api/v1/xunlei/web-login` 与桌面端 CLI `download_manager xunlei-web-login` 仍保留作为备用。

## NAS 网页端登录步骤（无需 Mac）

1. 在浏览器打开 NAS 上的 Download Manager（例如 `https://app.zhuoyin.info/download_manager/`），使用 Download Manager 账号登录。
2. 点击右上角齿轮打开 **设置**，找到 **迅雷云盘** 区域中的 **手机短信登录**。
3. 输入中国大陆 `+86` 手机号，点击 **获取验证码**。等待提示「验证码已发送，请查看手机短信并输入验证码」（倒计时开始）。
4. 查看手机短信，在 **短信验证码** 输入框中填入收到的验证码，点击 **验证并登录**。
5. 验证通过后，页面会提示「迅雷云盘登录成功，已保存凭据并启用自动续期」，同时显示当前登录状态、会员有效期与访问令牌到期时间；如需设置或调整云盘监控目录、检查间隔和回收站开关，在下方填写后点击 **保存迅雷设置** 即可。
6. 如遇失败，页面会展示脱敏后的错误原因（如验证码错误、请求过于频繁、需要额外验证或刷新授权被拒）；在 NAS 上可通过 `docker logs --tail 100 download_manager` 查看仅含脱敏分类字段的日志（`xunlei sms-login: ...` / `xunlei auth failed ...`）。

## 测试

```sh
cargo test --locked --manifest-path src/backend/Cargo.toml
cargo test --locked --manifest-path src/backend/plugins/xunlei/browser/Cargo.toml -- --include-ignored --test-threads=1
node --check src/frontend/app.js && node --check src/frontend/locale.js
```
