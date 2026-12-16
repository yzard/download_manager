# Download Manager

Download Manager 提供 Rust API 和 JavaScript 页面，显示下载文件、进度、速度、队列和来源。百度网盘通过 [BaiduPCS-Go v4.0.2](https://github.com/qjfoidnh/BaiduPCS-Go/releases/tag/v4.0.2) 下载。迅雷云盘使用内置的 Rust 客户端（实验性）。两者可独立配置，每个网盘同时下载一个文件。

## 构建和发布

`VERSION` 保存 Download Manager 的镜像版本。每次发布前递增版本号，再把改动连同版本号一起推到 `main`。GitHub Actions 仅发布 Linux AMD64 镜像，并验证版本 tag 和 `latest` 指向同一个镜像摘要。BaiduPCS-Go 的版本在 Dockerfile 中独立管理。

运行 `./build_docker.sh` 在本地构建并打两个 tag。运行 `./build_docker.sh --publish` 可以手动发布 Linux AMD64 镜像，需要先登录 GHCR。NAS 可拉取 `ghcr.io/yzard/download_manager:latest`，也可以指定版本 tag，例如 `ghcr.io/yzard/download_manager:4.0.3`。

## 本地开发

Rust 后端在 `src/backend/`，网页在 `src/frontend/`。测试在 `tests/backend/`，容器配置在 `docker/`。

在仓库根目录运行 Rust 测试。

```sh
cargo test --manifest-path src/backend/Cargo.toml --target-dir build/backend --locked
```

用 Docker Compose 和 Python 3 运行 `./run_playground.sh`，构建镜像并启动本地服务。运行数据保存在 `playground/`。打开 `http://127.0.0.1:8085` 创建登录账号。如需通过局域网访问，在 `playground/.env` 的 `WEB_ALLOWED_HOSTS` 中填入本机地址和端口。

## NAS Compose 配置

在 `/data/docker/4_torrent.yaml` 中使用下面的服务配置。`lsio.env` 提供 `PUID`、`PGID`、`UMASK` 和 `TZ`。

```yaml
services:
  download_manager:
    container_name: download_manager
    image: ghcr.io/yzard/download_manager:latest
    restart: always
    env_file: ./lsio.env
    environment:
      # RESET_USER_PASSWORD: "true"
      # BASE_URL: "/download-manager"
      WEB_ALLOWED_HOSTS: "192.168.1.10:8085"
    ports:
      - "0.0.0.0:8085:8080"
    volumes:
      - ./data/download_manager:/data
      - ./configs/download_manager:/config
      - /data/downloads/baidu:/downloads
```

`/data` 保存 SQLite 数据库，其中存放登录账号、会话哈希、常规设置和百度网盘设置。`/config` 保存 BaiduPCS-Go 的登录状态、续传配置以及无头 Chromium 的迅雷登录配置目录（`/config/.download-manager-xunlei`）。`/downloads` 是下载输出目录。镜像把 `HOME` 和 `BAIDUPCS_GO_CONFIG_DIR` 固定为 `/config`，并在 `su-exec` 降权后保持 `HOME` 指向配置目录。

以下命令使用 NAS 上已有的 UID `1002` 和 GID `1003`。

```sh
ssh nas
sudo install -d -o 1002 -g 1003 -m 700 /data/docker/data/download_manager
sudo install -d -o 1002 -g 1003 -m 700 /data/docker/configs/download_manager
sudo install -d -o 1002 -g 1003 -m 755 /data/downloads/baidu
docker compose -f /data/docker/4_torrent.yaml pull download_manager
```

从旧版服务迁移时，先停止 `baidupcs-go`，再改名和启动新服务。沿用旧的 BaiduPCS-Go 配置及下载文件，可以保留登录状态和续传数据。

## 创建或重设登录账号

首次打开网页时，创建唯一的登录账号。先在 NAS 终端生成一次性设置码。

```sh
docker exec download_manager /bin/sh /entrypoint.sh setup-code
```

在网页填写设置码、用户名和密码。设置码有效期为 15 分钟，密码至少需要 12 个字符。保存后，网页显示登录表单。用户名和 Argon2id 密码哈希保存在 `/data/download_manager.sqlite3`。

忘记密码时，在 NAS 的服务配置中加入 `RESET_USER_PASSWORD: "true"`，然后在 NAS 运行下面的命令。

```sh
docker compose -f /data/docker/4_torrent.yaml up -d --no-deps download_manager
```

用同一条 `setup-code` 命令生成新的设置码。打开网页，填写设置码、用户名和新密码。保存后重设入口关闭。同一次启用期间，重启容器也会保持关闭。

重设完成后，删除该变量并再次应用 Compose 配置。以后需要重设时，再设为 `"true"` 并应用配置。

浏览器每 30 分钟更新访问令牌。登录会话从登录起有效 30 天。未过期的会话在服务重启后仍有效。退出会撤销当前会话。改密或启用重设会撤销所有会话。

## 打开网页

在局域网浏览器打开 `http://192.168.1.10:8085`。将示例地址替换为你的 NAS 地址，并把相同的主机和端口填入 `WEB_ALLOWED_HOSTS`。多个地址用逗号分隔。按网页提示创建账号或登录。

网页使用 POST 接口。登录、下载队列、百度设置和迅雷设置分别位于 `/api/v1/auth/`、`/api/v1/downloads/`、`/api/v1/baidu/` 和 `/api/v1/xunlei/` 下。浏览器会话需要同源请求。

让 Caddy 终止 TLS 并负责 HTTP 跳转。在 Download Manager 中设置 `WEB_HTTPS_HOST` 为浏览器访问的域名。Caddy 保留 Host，并转发 `X-Forwarded-Proto: https`。应用会校验域名和转发协议，使用 Secure Cookie，并对写请求校验同源。

在这种部署中，取消 Download Manager 的 `ports` 映射。将 Download Manager 和 Caddy 放在专用 Docker 网络中，只允许 Caddy 访问应用端口。网盘下载需要出站网络连接。升级现有部署时，移除 `WEB_TRUSTED_PROXY`。

## 挂载到网站子路径

在网页右上角的「常规」中设置 Base URL，保存到 SQLite。下次重启时启用新路径。默认路径是 `/`。

也可以在 Compose 中设置 `BASE_URL: "/download-manager"`，然后重新创建容器。环境变量优先。移除变量后，服务会在下次启动时读取 SQLite 的值。

在现有 Caddy 站点块中添加以下路由。Caddy 和 Download Manager 必须能通过 Docker 网络相互访问。

```caddyfile
@downloadManager path /download-manager /download-manager/*
reverse_proxy @downloadManager download_manager:8080
```

使用 Caddy Full 的 Docker 标签时，设置 `caddy.0.domain`、`caddy.0.port=8080` 和 `caddy.0.paths=download-manager:8080`。标签里的路径要与 `BASE_URL` 一致。Caddy 转发时保留这个前缀。

打开同一站点下的 `/download-manager/`。同源页面也可以用 iframe 嵌入这个路径。API 和 Cookie 都使用同一个前缀。更改路径后，在新地址登录一次。

## 常规设置

登录后，打开右上角的齿轮。在「常规」里选择下载保存位置和界面语言，然后保存。保存位置可以是 `/downloads` 或其子目录，例如 `/downloads/archive`。界面支持中文和英语。这些设置都存入 SQLite。

## 百度专属设置

登录后，如果两个网盘都未配置，网页会自动打开设置窗口。在“百度网盘”区域填写以下内容。

- `BDUSS` 和 `STOKEN` 是百度网盘的登录凭据。
- 监控目录每行填写一个百度网盘绝对路径，例如 `/NAS下载`。
- 检查间隔以秒为单位，默认 300 秒。
- “下载完成后删除云端原文件”默认关闭。开启后，每轮下载结束时，应用核对新下载文件的字节数和 MD5 校验值，并再次确认云端文件身份，再将原文件移到百度网盘回收站。校验失败或本地已有的文件会保留云端原文件。

保存后，设置写入 SQLite。后续通过右上角齿轮修改。已有 Token 时，输入框留空会保留原值。设置在当前下载轮次结束后应用。

获取百度 Token 时，先在电脑浏览器登录 [百度网盘](https://pan.baidu.com/)。在 Chrome 或 Edge 中按 `F12`，打开“应用程序 → Cookie → https://pan.baidu.com”，复制 `BDUSS` 和 `STOKEN` 的完整值。`STOKEN` 的名称为大写。[BaiduPCS-Go 登录说明](https://github.com/qjfoidnh/BaiduPCS-Go#登录百度帐号)

百度队列每次下载一个文件。非会员用户可以把单个文件的下载线程数设为 1。这个设置由 BaiduPCS-Go 保存在 `/config/pcs_config.json` 中。

```sh
docker compose -f /data/docker/4_torrent.yaml run --rm --no-deps download_manager config set -max_parallel 1
```

## 网盘登录与退出

两个网盘的「登录」会保存当前表单并立即检查网盘。设置页显示最近一次检查的时间和结果。下载过程中仍会定期检查。网络或目录读取异常时，界面会提示暂时无法确认登录状态。

「退出」只清除该网盘在 Download Manager 中的登录凭据并停止其下载，保留目录设置、历史、暂停记录和本地文件。重新登录原账号后重新扫描并沿用进度。此操作不会注销电脑或手机上的官方客户端。

## 迅雷云盘设置（实验性）

内置客户端用于把迅雷云盘中的普通文件下载到本地。容器镜像内置无头 Chromium，可直接在 NAS 网页端完成迅雷官方手机号与短信验证码登录。只使用迅雷时可以留空百度设置。当前依赖非公开接口，自动更新访问令牌能否使用取决于登录会话。首次使用建议选一个只含测试文件的目录，保持两项回收设置关闭。

1. 推荐直接使用网页端「设置 → 迅雷云盘 → 手机短信登录」：输入 `+86` 手机号并点击「获取验证码」，容器内的无头 Chromium 会打开迅雷官方登录页并触发官方短信发送；收到短信后在网页端输入验证码并点击「验证并登录」，服务会自动捕获并核验官方网页会话（`access_token`、`refresh_token`、`client_id`、`device_id`）后保存到 SQLite 并关闭无头浏览器。手机号、短信码与令牌绝不写入日志，也不会回传给前端页面。详见 [docs/xunlei_web_login.md](docs/xunlei_web_login.md)。
2. 如需手动提供令牌，可在「令牌登录」中填写同一会话的 Refresh Token（首次手动配置需同时提供匹配的 X-Client-Id），或在只有 Access Token 时用 Authorization 临时登录（允许保留 `Bearer ` 前缀）。验证码令牌由服务自动管理。请勿分享登录信息、请求头、截图或数据库。更换账号请先退出。
3. 每行填写一个云盘绝对路径，再填写扫描间隔（默认 300 秒）并保存。例如监控 `/我的云盘/迅雷下载` 时，`/我的云盘/迅雷下载/子目录/a.txt` 会保存到配置的本地目录下的 `迅雷下载/子目录/a.txt`。两个网盘共用本地保存位置，建议使用不同的监控目录名，避免同名冲突。

### 自动续期（可选）

如果同一网页版会话在 `xluser-ssl.xunlei.com/v1/auth/signin/token` 或 `/v1/auth/token` 的成功响应中提供 `refresh_token`，可以把最新的值填到「Refresh Token」。如果没有，保持该字段为空，登录失效后手动更新。请勿填写账号密码、其他账号的令牌或第三方客户端密钥。该功能只尝试使用无需客户端密钥的刷新流程，具体是否可用取决于迅雷当前的授权策略。浏览器和 NAS 共用一次性刷新令牌时，任一端轮换令牌都可能使另一端需要重新登录。

Refresh Token 用于更新 Access Token，与会员续费无关。单独填写 Refresh Token 时，服务会尝试换取访问令牌并通过账号接口核实身份。请留空 Authorization，不要同时勾选清除刷新令牌。点击登录或保存后，服务会先验证新授权，再保存新令牌和到期时间。若令牌被拒绝或账号不匹配，原设置保持不变。服务重启后继续使用保存的凭据。后台每 15 秒检查本地到期时间，剩余不超过 60 秒时自动刷新。读取接口报告访问令牌失效后，也会尝试续期并重试读取一次。授权失败后等待 15 分钟，其他失败等待 1 分钟。不会自动重发回收请求。

使用 Authorization 临时登录会清除之前的刷新令牌。更换客户端时，请提供匹配的 Refresh Token。也可以勾选「保存时清除刷新令牌」关闭续期。若出现验证码或二次验证提示，请在迅雷网页版完成验证，更新凭据后保存。登录失败会保留队列。

### 迅雷会员与下载速度

速度列每秒刷新，显示最近 3 秒内所有下载连接合计的平均接收速率。分段还在缓冲时也会更新速度。进度只统计已按顺序写入磁盘的数据。断点中已有的字节和后台测速流量不计入速度。

服务连接云盘和刷新登录令牌时会重新检查会员状态。设置页分开显示会员和访问令牌的有效期。会员到期不会清除登录信息或下载进度。续费后重新连接会再次检查，当前普通下载可以继续。

有效会员的文件有 GCID 时，客户端优先选用迅雷返回的二进制原件或明确标为原画的文件链接，不选转码视频。剩余超过 8 MiB 时按 8 MiB 分段。设置中可选择 1 至 16 个线程，默认 8，设为 1 时使用单连接，下次传输生效。分段收到响应头后，每次收到数据都会重新计时。连续 30 秒没有数据、网络中断或网关返回 502、503、504 时，分别等待 5 秒、10 秒，只重试该段未收到的部分。其他分段可以继续传输。连续写入的字节可断点续传。任务行显示实际传输方式。并行分段也可以使用普通原件地址，不代表已取得官方高速通道，实际速度取决于服务器、网络和账号权益。

单连接下载时，若线程数大于 1、文件有 GCID 且剩余超过 16 MiB，服务会在第 1、3、5、10 分钟后台检查并行下载能否恢复，之后每 10 分钟检查一次。探测前重新核对账号、目录、文件 ID、大小和 GCID。普通连接继续写入。探测用 20 秒以内读取一个 8 MiB 分段，只有速度达到同期普通连接均速的 1.5 倍才恢复并行。切换时跳过已写入的重叠字节。探测失败或过慢时保留原连接。会员到期后只定期查询会员状态，确认续费后再探测。

云盘 API 的连接超时为 30 秒，单次请求总超时为 60 秒。下载连接超时为 30 秒，读取超时为 120 秒。分段正文使用上面的 30 秒停滞判定，单连接不设最低速度。

下载链接返回 401、403、410 或持续出现网关错误时，服务会重新获取链接。单连接网络中断也会触发此流程。每次传输最多重新获取四次，依次等待 15、20、25、30 秒。服务会重新核对账号、目录、文件 ID、大小及校验信息，从已写入的断点继续，最后一次使用单连接。会员到期、分段网络重试耗尽或字节范围不符时，也会尝试单连接续传。仍然失败时保留断点，等待下一次完整扫描。

云盘读取请求遇到验证码令牌失效时，服务会使用当前账号和设备向迅雷申请新的 X-Captcha-Token，并重试一次。读取成功后保存新令牌。此过程不依赖 refresh_token，不会重发回收请求。若迅雷拒绝申请或要求额外验证，服务会保留队列并报告登录失败。

### 迅雷下载与回收

每次扫描读取所有分页和子目录，按字节记录文件大小。下载使用 HTTPS 原文件链接。断点文件名以 `.xunlei-part-` 开头，服务器必须支持 HTTP Range 才能续传。保存位置需要支持硬链接，以便在不覆盖已有文件的情况下发布下载结果。校验失败的内容保留为 `.corrupt` 文件。

「下载完成后删除云端原文件」和「移除任务时也删除云端原文件」默认都关闭。前者只在新下载的本地文件通过大小和 GCID 校验，且云端文件身份再次确认后才移入回收站。缺少校验值或跳过已有文件时保留原件。后者也会回收尚未下载完的原件，结果不明确时任务保持暂停。回收按文件 ID 发起，身份检查与回收之间仍可能发生云端移动。

## 自动下载和续传

在百度网盘网页版创建设置中指定的目录，再把要下载到 NAS 的内容放进去。

左侧分别显示各网盘的登录状态、下载状态、监控目录、检查间隔和下次检查时间。各网盘独立调度，启动时立即检查一次，每次扫描结束后按该网盘的间隔安排下一次检查。下载期间也会扫描。

百度和迅雷均支持多目录监控。在「网盘监控目录」中每行填写一个绝对路径，包含该目录的所有子目录。原来的单目录配置可继续使用。各路径共用所属网盘的检查间隔、队列和回收设置。每次扫描成功后合并所有目录的结果，按文件大小、路径排序。任一目录扫描失败时保留上次队列。

同一网盘内不能重复填写、同时填写父子目录，或填写末级名称相同的目录。比如 `/工作/书籍` 和 `/影音/电影` 会分别保存到本地的 `书籍` 和 `电影` 子目录。两个网盘共用保存位置，建议跨网盘也使用不同的末级名称。

监控 `/NAS下载` 并保存到 `/downloads` 时，文件落在 NAS 的 `/data/downloads/baidu/NAS下载` 中。保存到 `/downloads/archive` 时，文件落在 `/data/downloads/baidu/archive/NAS下载` 中。

已经下载的同名文件会跳过，中断后会尝试续传未完成的文件。同名文件内容变更时需要手动处理旧文件。下载速度受百度非会员限制。服务先扫描整个监控目录，再逐个下载。进度页面每秒更新，排队中的文件也会显示大小和进度，未开始的文件显示 0%。拖动表头右侧的分隔线可调整列宽。浏览器会保留调整后的宽度。

```sh
docker compose -f /data/docker/4_torrent.yaml logs -f download_manager
docker compose -f /data/docker/4_torrent.yaml stop download_manager
```

下载未成功时，状态显示「等待重试」，并显示上次失败原因。页面会使用已报告的进度或 NAS 上有效的断点。仅有本地文件时，页面会标注其大小未经校验。页面显示预计重试时间。如果本轮还有任务在下载，失败项会等到下一轮成功扫描后再排队。

状态列右边有暂停、继续和移除按钮。暂停会保留已下载的部分，继续时尝试续传。点击叉号会移除任务。暂停和移除在服务重启后仍然生效。

百度设置中的「移除任务时也删除云端原文件」默认关闭。开启后，点击叉号会把云端原文件移到回收站，即使下载尚未完成。若百度未确认操作，任务会保持暂停，方便重试。服务确认云端文件已不存在时，也会移除对应任务。

已完成的任务会保留在 SQLite 中。列表默认显示「进行中」，包括排队、暂停和等待重试的任务。切换到「全部」可以查看归档记录。实际下载完成和本地已有文件都显示「已下载」。重启和轮询时，服务会直接读取这些历史记录，并跳过对应的逐文件检查。服务按同一来源账号、完整网盘路径和大小匹配已下载记录。同一路径出现不同大小的文件时会重新入队。百度使用目录列表的大小精度进行匹配。

如果一次完整的百度扫描确认队列中的文件已从监控目录消失，系统会归档该任务，并标注「远程文件已删除」。如果扫描发现同一个文件移到了监控范围内的其他路径，会标注「远程文件已移动」。同一路径换成不同的文件时，原任务标注「远程文件已替换」。扫描失败时保留原状态。

如果页面提示百度登录失败，使用齿轮重新填写 Token。

## 许可证

Download Manager 采用 Apache License 2.0，完整条款见 [LICENSE](LICENSE)。

镜像包含 BaiduPCS-Go。该组件采用上游的 Apache License 2.0，版权声明见 [BaiduPCS-Go v4.0.2 的上游许可证](https://github.com/qjfoidnh/BaiduPCS-Go/blob/v4.0.2/LICENSE)。构建时从上游获取该版本的许可证，并将两份许可证放入镜像的 `/licenses/` 目录。
