# Download Manager

在 NAS 或 Linux 主机上运行，定时扫描网盘目录，把新文件自动下载到本地。**仅提供 Web UI**，网盘登录、目录设置和任务管理都在浏览器中完成。

## 支持的网盘

- **百度网盘** · 使用 BDUSS 和 STOKEN 登录，镜像已内置 BaiduPCS-Go。
- **迅雷云盘（实验性）** · 支持手机短信和令牌登录。会话失效或需要额外验证时，可能需要重新登录。

两个网盘可以单独使用，也可以同时下载。每个网盘有独立的监控目录、检查间隔和下载队列。

![下载面板，左侧显示每个网盘的状态和下次检查时间，右侧显示文件进度、速度和操作](docs/screenshots/downloads.png)

## 用 Docker Compose 启动

公共镜像支持 **Linux AMD64（x86-64）**。准备好 Docker 和 Compose，在空目录中将 [示例配置](docker/compose.example.yaml) 保存为 `compose.yaml`，或直接复制下方内容。

```yaml
services:
  download_manager:
    image: ghcr.io/yzard/download_manager:latest
    restart: unless-stopped
    environment:
      PUID: "${PUID:-1000}"
      PGID: "${PGID:-1000}"
      TZ: Asia/Shanghai
      WEB_ALLOWED_HOSTS: "${DM_HOST:-127.0.0.1}:8085"
    ports:
      - "${DM_HOST:-127.0.0.1}:8085:8080"
    volumes:
      - ./config:/config
      - ./data:/data
      - ./downloads:/downloads
```

- **本机访问** · 默认地址为 [http://127.0.0.1:8085](http://127.0.0.1:8085)。
- **NAS 访问** · 在同目录的 `.env` 中写入 `DM_HOST=192.168.1.10`，替换为 NAS 的局域网 IP。启动后打开 `http://192.168.1.10:8085`。仅在可信网络使用 HTTP。
- **目录权限** · 用有 Docker 权限的普通用户执行以下命令。若 `id -u` 或 `id -g` 与默认值 1000 不同，在 `.env` 中分别设置 `PUID`、`PGID`，每行一项。

```sh
mkdir -p config data downloads
docker compose pull
docker compose up -d
docker compose exec download_manager /bin/sh /entrypoint.sh setup-code
```

最后一条命令生成一次性设置码，**15 分钟内有效**。首次打开网页时，用它创建 Download Manager 账号，密码至少 12 个字符。

## 开始下载

- 打开右上角 **设置**，在 **常规** 中选择保存位置。默认的 `/downloads` 对应主机上的 `./downloads`。
- 选择 **百度网盘** 或 **迅雷云盘**，登录后填写监控目录，每行一个网盘绝对路径。子目录会自动扫描，同一网盘的路径不能互相包含或使用相同的末级目录名。
- 设置检查间隔并保存。例如监控 `/工作/资料`，网盘里的 `/工作/资料/报告.pdf` 会保存到 `./downloads/资料/报告.pdf`。
- 在 **进行中** 暂停、恢复或移除任务，在 **全部** 查看下载历史。云端回收默认关闭。若开启「移除任务时也删除云端原文件」，未下载完成的原文件也会移入网盘回收站。

| 百度网盘设置 | 迅雷云盘设置 |
| --- | --- |
| ![百度网盘的多目录监控和检查间隔](docs/screenshots/baidu.png) | ![迅雷云盘的登录方式、下载线程数和监控目录](docs/screenshots/xunlei.png) |

截图使用模拟数据。设置标签页从 4.4.10 版本开始提供。

## 更新与备份

- 更新前备份 `./data` 和 `./config`，两者包含账号、网盘会话、配置及任务记录，请勿公开。下载文件保存在 `./downloads`。
- 在 `compose.yaml` 所在目录运行 `docker compose pull && docker compose up -d` 更新服务。
