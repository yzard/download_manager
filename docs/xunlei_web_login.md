# 迅雷网页登录与下载器续期跟踪

2026-12-15，版本 4.4.4。已发布并部署内置 Rust 网页登录 + CDP 会话捕获 + 下载器续期验证与持久化管线到 NAS（`ghcr.io/yzard/download_manager:4.4.4`），等待本人在官方网页完成真实手机号与短信登录实测，并在出错时通过 NAS 容器日志定位修复。

## 已实现能力

1. **CDP 官方网页登录与捕获（`src/browser/src/lib.rs`）**
   - 使用 `chromiumoxide` 管理私有专用 Chrome 配置目录（`~/.download-manager-xunlei`，权限 `0700`，`O_NOFOLLOW`，UID 校验及排他文件锁）。
   - `ensure` 先无头检查并尝试捕获；若处于未登录状态，自动启动可见 Chrome 并连接 CDP 打开 `https://pan.xunlei.com/`，由本人在官方页面完成手机号和短信验证码登录。绝不要求在聊天、终端或日志中粘贴短信码或令牌。
   - 仅限 `https://pan.xunlei.com`、`https://api-pan.xunlei.com` 与 `https://xluser{,2,3}-ssl.xunlei.com`：通过 CDP `Network` 事件捕获请求头中的 `x-client-id`、`x-device-id`、`x-captcha-token` 与 `/v1/auth/signin/token`、`/v1/auth/token` 响应中的 `access_token`、`refresh_token`、`expires_in`，并结合 `https://pan.xunlei.com` `localStorage`（`credentials_<client_id>`、`deviceid`、`captcha_*`）作为兜底。优先使用实际线上的 `x-device-id` 请求头。
   - 捕获到完整四项凭据并确认进入云盘界面后自动关闭专用 Chrome，避免后台标签页与下载器争用一次性刷新令牌。若用户提前手动关闭窗口，自动回退执行一次无头 CDP 捕获。
   - `CapturedCredentials` 自定义 `Debug` 实现屏蔽所有令牌和标识，不向日志或输出泄露敏感值。

2. **嵌入 `download_manager` 的交接、续期与重启持久化（`src/backend/`）**
   - 新增子命令：`download_manager xunlei-web-login [ensure | login | check] [--database PATH] [--profile PATH] [--push-url URL] [--verify-second-refresh]`。
   - 新增已认证接口：`POST /api/v1/xunlei/web-login`（支持从具备 Chrome 的桌面端把官方网页捕获的凭据通过 HTTPS 安全推送到 NAS 上运行中的 `download_manager`，由 NAS 容器完成验证与落盘，并在容器日志中仅输出脱敏诊断）。
   - `XunleiSettings::apply_web_login` 保存网页捕获的 `access_token`、`refresh_token`、`client_id`、`device_id`（以及可选 `captcha_token`），并设置 `local_device = true`，确保服务重启时 `storage::initialize_xunlei` 保留该会话对应的 `device_id`，不再被随机 ID 覆盖。
   - `Xunlei::login_web_session` 先用捕获的 `access_token` 请求 `/v1/user/me` 核对访问令牌，再用捕获的 `refresh_token` + `client_id` + `device_id` 调用 `POST /v1/auth/token` 验证刷新与轮换，随后用新 `access_token` 再次请求 `/v1/user/me` 绑定账号与会员状态；任何阶段失败均保留原配置不覆盖，仅输出脱敏后的错误分类。
   - `verify_grant` 与 `renew_if_due` 改用 `validate_credentials`，在尚未设置监控目录时也可完成登录验证与后台自动续期。
   - 已更新 `docker/Dockerfile`、`docker/Dockerfile.dockerignore` 和 `docker/entrypoint.sh` 以在容器构建中包含 `src/browser`。

## 4126 状态与假设

- 此前版本（4.4.1–4.4.3）在 `storage::initialize_xunlei` 与 `XunleiSettings::merge` 中强制丢弃外部 `device_id` 并生成本机随机 32 位十六进制 `device_id`，且拒绝在登录时同时传入同一网页会话的 `device_id`。
- 4126 `invalid_grant` 的根因尚需真人官方网页登录实测确认：4.4.4 将网页登录产生的 `access_token`、`refresh_token`、`client_id`、`device_id` 完整交给 NAS 上运行的下载器客户端，并在 NAS 容器内直接测试 `POST /v1/auth/token` 刷新与后续续期。
- 容器日志仅记录 `access_token_verified`、`refresh_verified`、`http`、白名单 `error_code`（如 `4126`）、白名单 `error`（如 `invalid_grant`）、`reason` 与 `error_class`，绝不记录任何令牌或个人凭据。

## NAS 部署后的真人网页登录步骤

由于 NAS 主机运行在无图形界面的 `multi-user.target` 且 `download_manager` 容器为 `FROM scratch`（不含 Chrome），推荐在已安装 Google Chrome 且可访问 `https://app.zhuoyin.info/download_manager` 的本机 Mac 仓库根目录运行 `xunlei-web-login` 并推送到 NAS：

1. 使用本机预编译的 release 二进制（推荐，免重新编译）：
   ```sh
   ./build/backend/release/download_manager xunlei-web-login ensure \
     --push-url https://app.zhuoyin.info/download_manager
   ```
   或直接通过 Cargo 运行：
   ```sh
   CARGO_HOME=/private/tmp/dm-xl-ref/cargo RUSTUP_HOME=/private/tmp/dm-xl-ref/rustup \
     PATH="/private/tmp/dm-xl-ref/cargo/bin:$PATH" \
     cargo run --locked --manifest-path src/backend/Cargo.toml -- \
     xunlei-web-login ensure --push-url https://app.zhuoyin.info/download_manager
   ```
2. 程序会先无头检查 `~/.download-manager-xunlei`；若尚未登录，会自动打开可见 Chrome 并加载 `https://pan.xunlei.com/`。
3. 在官方网页中完成手机号与短信验证码登录（不要在聊天、终端或日志中粘贴手机号、短信码或令牌）。
4. 进入云盘页面后，程序通过 CDP 捕获会话凭据并自动关闭专用 Chrome。
5. 随后终端会提示输入 NAS Download Manager 的用户名与密码（密码不回显），程序自动通过同源 HTTPS 登录 `https://app.zhuoyin.info/download_manager`，将捕获会话提交给 `POST /api/v1/xunlei/web-login` 由 NAS 容器完成 `/user/me` 与 `/auth/token` 刷新校验并持久化到 `/data/download_manager.sqlite3`，完成后自动注销本次临时会话。
6. 若此前已完成过一次推送且 NAS 已轮换消费过旧的 `refresh_token`，再次强制重新登录请将 `ensure` 换为 `login`（或在重新登录前移除本机 `~/.download-manager-xunlei`）。
7. 登录完成后打开 `https://app.zhuoyin.info/download_manager/` → 右上角设置 →「迅雷云盘」即可查看登录状态、会员状态与自动续期到期时间；若失败，在 NAS 上运行 `docker logs --tail 100 download_manager` 查看脱敏诊断日志（`xunlei auth failed ...` 与 `xunlei web-login failed: ...`）。

## 测试

```sh
cargo test --locked --manifest-path src/backend/Cargo.toml
cargo test --locked --manifest-path src/browser/Cargo.toml -- --include-ignored --test-threads=1
```

当前结果：后端 75/75 通过（含子路径 `--push-url` 登录/交接/注销测试），浏览器 7/7 通过（含真实 Chrome CDP 网络与 `localStorage` 捕获模拟测试及官网未登录检查）。日志保存于未提交的 `work/` 目录。
