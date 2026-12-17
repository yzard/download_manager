# 迅雷云盘浏览器登录与 CDP 捕获

此 crate 既可作为独立检查工具运行，也已嵌入 `download_manager`（`download_manager xunlei-web-login`）。在 macOS 或 Linux 上使用已安装的 Chrome 或 Chromium，并在 `~/.download-manager-xunlei`（权限 `0700`，排他锁）维护专用配置目录。

## 验证范围

排查登录问题时，区分浏览器登录成功、凭据写入和再次续期三个结果。记录失败阶段和错误类型，分享日志前移除 Cookie、令牌、验证码和个人账号信息。下列命令会访问实际账号和指定数据库。

## 通过 `download_manager` 完成网页登录并验证续期

```sh
cargo run --locked --manifest-path src/backend/Cargo.toml -- \
  xunlei-web-login ensure --database /path/to/download_manager.sqlite3 --verify-second-refresh
```

或推送到已运行的 NAS 实例：

```sh
cargo run --locked --manifest-path src/backend/Cargo.toml -- \
  xunlei-web-login ensure --push-url https://nas.example.com/download-manager
```

程序会先无头检查专用配置目录；若需要登录则打开可见 Chrome 访问 `https://pan.xunlei.com/`，由本人在官方网页完成手机号与短信登录。云盘加载后程序通过 CDP 捕获该会话的 `access_token`、`refresh_token`、`client_id` 与 `device_id`（不打印、不落盘日志），自动关闭 Chrome，并立即交由 `download_manager` 客户端验证刷新与持久化。

## 独立浏览器状态检查

```sh
cargo run --locked --manifest-path src/backend/plugins/xunlei/browser/Cargo.toml -- check
cargo run --locked --manifest-path src/backend/plugins/xunlei/browser/Cargo.toml -- ensure
cargo run --locked --manifest-path src/backend/plugins/xunlei/browser/Cargo.toml -- login
```

| 退出码 | 含义 |
| --- | --- |
| 0 | 同时看到云盘和账号区域 |
| 1 | 启动、连接或检查出错 |
| 2 | 看到网页登录入口，可重新运行 `login` 或 `ensure` |
| 3 | 页面标志不明确，需人工确认 |

## 测试

```sh
cargo test --manifest-path src/backend/plugins/xunlei/browser/Cargo.toml --locked
cargo test --manifest-path src/backend/plugins/xunlei/browser/Cargo.toml --locked -- --include-ignored --test-threads=1
```

第二条命令需要本机 Chrome 与访问迅雷官网的网络，覆盖本地测试页跨进程隔离、CDP 网络响应/请求头 + `localStorage` 凭据捕获，以及官网未登录检查。
