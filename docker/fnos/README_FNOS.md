# RushDrop 飞牛 fnOS NAS 版部署指南

只需在飞牛 NAS（x86_64）上跑一个轻量 Docker 容器，**鸿蒙手机/平板、iPhone、安卓、iPad 浏览器**即可零装 App 向飞牛 NAS 投递视频与文件链接，24 小时后台下载并自动通过内置 `yt-dlp + deno + ffmpeg` 合并音视频。

> **安全边界**：默认仅放行局域网/私网/Tailscale IP，所有 API 强制校验 `RUSHDROP_LAN_DROP_TOKEN` 口令，且 Web 端禁止删除硬盘文件。请勿将 `18765` 端口直接裸暴露到公网。

---

## 方式一：飞牛 Compose 在线部署（推荐）

1. 打开飞牛 fnOS → **文件管理**，新建目录例如 `/vol1/1000/docker/rushdrop-nas`。
2. 打开飞牛 fnOS → **Docker** → **Compose** → **新增项目**：
   - 项目名称：`rushdrop-nas`
   - 路径：选择刚刚新建的目录
   - 粘贴 [docker-compose.yml](docker-compose.yml) 内容，并修改两项：
     - `RUSHDROP_LAN_DROP_TOKEN`：改成你自己的访问口令
     - `/vol1/1000/Downloads:/downloads`：改成你的飞牛下载目录
3. 点击 **构建/启动**，等待容器状态变为 `healthy`。

## 方式二：国内网络离线导入（无需拉取 GHCR）

1. 前往 [GitHub Releases](https://github.com/northwaterzuma/RushDrop/releases/latest) 下载 `rushdrop-fnos-docker-image.tar.gz` 与 `docker-compose.fnos.yml`。
2. 打开飞牛 fnOS → **Docker** → **镜像** → **本地导入**，上传 `rushdrop-fnos-docker-image.tar.gz`。
3. 将 `docker-compose.fnos.yml` 中的 `image:` 改为导入后的本地镜像标签（例如 `rushdrop-nas:smoke` 或你重命名后的 `rushdrop-nas:latest`），按方式一启动即可。

---

## 手机端使用方法（鸿蒙 / iPhone / 安卓 / iPad）

1. 确保手机与飞牛 NAS 在同一局域网（或已连回家中 Tailscale/WireGuard 组网）。
2. 手机浏览器打开：`http://<飞牛NAS局域网IP>:18765`
3. 输入 `RUSHDROP_LAN_DROP_TOKEN` 口令连接（会自动保存在浏览器本地，下次免输）。
4. 建议把该网页 **「添加到主屏幕」**，以后在 B站/油管/Facebook/微博/抖音点「分享 → 复制链接」，切回桌面图标粘贴并点 **「推送到飞牛 NAS 下载」**（支持直接粘贴含中文废话的整段分享文案，自动提取链接）。

## 常见问题

- **如何在飞牛 NAS 上下载 YouTube / Facebook 视频？**
  1. 在手机网页底部展开 **「NAS 代理与登录态 Cookies 设置」**；
  2. 填写局域网代理地址（如 `http://192.168.1.2:7890` 或 `socks5://192.168.1.2:1080`，`socks5://` 会自动升级为 `socks5h://` 防 DNS 污染），点击「保存代理」与「测试连通性」；
  3. 若遇人机验证或登录墙，在同一面板上传/粘贴 Netscape 格式的 `cookies.txt`（仅本地原子保存，日志零明文记录）。
- **下载的文件权限看不到？**
  可在飞牛文件管理对挂载目录赋予读写权限，或查看 `./logs/site-dialogue/`（已自动脱敏，不包含口令与 Cookies）排障。
