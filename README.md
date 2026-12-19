# IPTV 直播源管理系统

用 Rust 单二进制（axum + rusqlite + reqwest）实现的 IPTV 播放列表管理系统：上传并检查 M3U/TXT 源、
管理分组与频道、测速与每日扫描，并提供浏览器播放页、播放转发和 TVBox 聚合源。
旧 PHP 实现已归档在 `legacy-php/`，仅作参考。

## 主要功能

- **播放页**：ArtPlayer + hls.js + mpegts.js，支持 HLS / FLV 直播 / 普通媒体；
  自动故障转移、多清晰度切换、实时下载速度；直连跨域失败自动改走同源中转，
  FLV 转发层自动续接断流
- **海外模式 / 代理播放**：可按分组开启代理（HTTP / SOCKS5），需输入密码解锁海外模式；
  未开启时首页不显示海外分类的频道
- **列表管理**：上传 `.txt/.m3u/.m3u8`（自动转 TXT、GBK 转码、M3U 合并），按文件代理检查；
  每日定时扫描写入进度与逐文件明细
- **可用频道 / 已删除频道**：分组排序、代理开关、延迟检查、批量移动/删除；彻底删除加入黑名单
  且不物理删行；检查只记录延迟，不自动删除频道或地址
- **播放转发**：`proxy_stream.php`（经代理）与 `relay_stream.php`（服务器直连中转），
  m3u8 清单与子地址全量改写，支持 Range 透传
- **TVBox 源**：聚合生成 TVBox 配置（`/tvbox.json`、`/tvbox_8.json`），后台页面 `tvbox.php`
- **IPTV 列表输出**：`/list.php` 输出 `分组名,#genre#` 的 TXT 播放列表

## 快速开始

```bat
cd /d D:\IPTV\rust
cargo build --release
run.bat
```

- Windows 下 `run.bat` 自动隐藏窗口启动，监听 `18090`，托盘图标可打开播放页 / 后台 / 退出
- 直接运行：`target\release\iptv-server.exe --root D:\IPTV --port 8090`
- 访问 `http://127.0.0.1:18090/`；后台入口 `/manage.php`（账号密码见下方环境变量）

### Docker（NAS / Linux）

```bash
docker build -t iptv-server ./rust
docker run -d --name iptv --restart unless-stopped \
  -p 8090:8090 -v /path/to/IPTV:/data iptv-server
```

挂载目录包含 `data/`、`list/`、`assets/` 即可（容器内 `IPTV_ROOT=/data`）。

### 常用环境变量

| 变量 | 默认值 | 说明 |
|---|---|---|
| `IPTV_ROOT` | 当前目录 | 根目录（含 `data/`、`list/`、`assets/`） |
| `IPTV_ADDR` | `127.0.0.1:8090` | 监听地址 |
| `IPTV_DB` | `<root>/data/iptv.db` | SQLite 路径 |
| `IPTV_ADMIN_USER` | `admin` | 后台登录账号 |
| `IPTV_ADMIN_PASS` | 首次启动生成 `data/admin_pass.txt` | 后台登录与海外模式解锁密码 |

其余超时 / 并发阈值见 `rust/README.md`。

### 命令行参数

`--root <目录>`、`--port <端口>`、`--scan-once`、`--if-needed`、`--help`。

## 目录结构

```
rust/                Rust 服务源码（axum）与模板 / 启动脚本 / Dockerfile
legacy-php/          已归档的旧 PHP 页面（不运行）
sources/             原始 M3U/TXT 源文件
list/pending/        上传待检查的 TXT
data/                SQLite 数据库、扫描状态与结果
assets/              播放器前端依赖（hls / artplayer / mpegts）
```

更详细的路由、数据模型、扫描与播放转发说明见 [`rust/README.md`](rust/README.md) 和 `CLAUDE.md`。
