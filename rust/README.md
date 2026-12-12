# iptv-server（Rust 版）

原 PHP 版 IPTV 播放列表管理系统的完整重写：单文件二进制、内置 HTTP 服务与每日扫描调度，
继续使用原有 `data/iptv.db`、`list/`、`assets/`，页面路径与 JSON API 保持兼容。

## 功能

- 首页播放器（ArtPlayer + hls.js + mpegts.js），分组勾选代理后经 `proxy_stream.php` 转发；
  顶部标题显示 `[代理]`，直连 15 秒无内容时自动改走代理重试一次；播放器底部实时显示下载
  速度（KB/s）
- 支持 FLV 直播（如 `https://live.metshop.top/huya/11342412` 这类 302 到 `.flv` 的中转地址）：
  无扩展名地址先经本地转发读取 `Content-Type`，`video/x-flv` 用 mpegts.js 播放，失败时自动
  改用 `relay_stream.php` 中转
- 直连 HLS 若被源站跨域策略拦截（源站无 `Access-Control-Allow-Origin`，如 `117.135.56.x`），
  播放器自动改用同源 `relay_stream.php` 转发（m3u8 与分片均由服务器直连中转，不使用代理）
- 列表管理：上传 `.txt/.m3u/.m3u8`、按文件检查（可走代理）、待检查文件每日扫描状态；
  列表内可逐个文件勾选「代理检查」、单独检查或删除；点击文件名在页面下方查看每日扫描明细
- 频道名归一化：`[1920*1080]`、`(1080p)` 等清晰度标记视为播放地址标签，入库时从频道名剥离，
  同名重复频道自动合并
- 可用频道：分组增删 / 拖拽排序 / 分组代理、频道与地址增删、延迟检查；检查只记录延迟，
  不可用或超过 3000ms 的频道和地址都会保留，不自动删除；频道前复选框支持批量移动 / 删除
- 已删除频道：保留历史软删除记录（新检查不再产生），每天自动检查一次（不自动恢复）、
  恢复、彻底删除并加入黑名单
- 代理设置：HTTP / SOCKS5（远端 DNS）、连通性测试
- 播放转发：`proxy_stream.php`（经代理）与 `relay_stream.php`（服务器直连中转）两条路由，
  m3u8 清单与 `URI="..."` 全量改写，其它媒体透传 Range
- `/list.php` 输出 IPTV TXT；保留旧版 `/check.php`

## 本地运行（Windows）

```bat
cd /d D:\IPTV\rust
cargo build --release
run.bat
```

或直接运行（前台）：

```bat
target\release\iptv-server.exe --root D:\IPTV --port 18090
```

`run.bat` 使用 `18090`（本机 8090 已被 nginx 占用）；程序默认端口仍是 8090，可用 `--port` 或 `IPTV_ADDR` 覆盖。

`run.bat` 说明：

- 纯 ASCII + CRLF 保存（Windows `cmd` 在 936 代码页下按 UTF-8/LF 解析会报错，请勿用编辑器改成 UTF-8 或 LF）
- 检测到已有 `iptv-server.exe` 时直接退出，重复双击不会产生多个实例
- 进程异常退出 5 秒后自动重启；端口被占用（退出码 2）时结束循环
- 日志写入 `rust\server.log`
- 计划任务 `IPTV-Rust-Server`（登录时启动）调用 `wscript.exe run-hidden.vbs`，开机也不闪控制台

### 无控制台运行与托盘图标

release 构建是 Windows GUI 子系统程序（`windows_subsystem = "windows"`），不附带控制台窗口；
debug 构建仍保留控制台，便于开发调试。

- 双击 `run.bat` 时会自动改用 `wscript run-hidden.vbs` 隐藏窗口启动，因此不会闪出 cmd 窗口；
  也可以直接双击 `run-hidden.vbs`
- 服务在任务栏通知区域（系统托盘）显示图标（`rust/res/iptv.ico`，由 `tools/make_icon.py` 生成）。
  图标默认可能收在溢出区，可在「任务栏设置 → 选择哪些图标显示在任务栏上」中固定
- 左键双击图标：打开播放页（`http://127.0.0.1:18090/`）
- 右键菜单：打开播放页 / 打开后台管理 / 打开数据目录 / 退出服务
- 选择「退出服务」会写入 `rust\quit.flag` 并结束进程，`run.bat` 见到该标记后不再自动重启；
  下次启动时程序会清除残留标记
- 直接运行 exe（不经 `run.bat`）时 stdout/stderr 无效，会自动追加写入 `rust\server.log`

## 命令行

| 参数 | 说明 |
|---|---|
| `--root <目录>` | 项目根目录（默认当前目录或 `IPTV_ROOT`） |
| `--port <端口>` | 监听端口（默认 8090） |
| `--scan-once` | 立即执行一次完整扫描后退出 |
| `--if-needed` | 当天未扫描过才扫描（供计划任务 / cron） |
| `-h, --help` | 帮助 |

## 环境变量

| 变量 | 默认值 | 说明 |
|---|---|---|
| `IPTV_ROOT` | 当前目录 | 根目录（含 `data/`、`list/`、`assets/`） |
| `IPTV_ADDR` | `127.0.0.1:8090` | 监听地址（Docker 用 `0.0.0.0:8090`） |
| `IPTV_DB` | `<root>/data/iptv.db` | SQLite 路径 |
| `IPTV_FILE_PROBE_MS` | `8000` | 文件检查单地址超时 |
| `IPTV_SLOW_MS` | `3000` | 频道延迟阈值（超过只标记为异常，不删除） |
| `IPTV_CHANNEL_PROBE_MS` | `6000` | 频道测速单地址超时 |
| `IPTV_PROXY_TEST_MS` | `12000` | 代理连通性测试超时 |
| `IPTV_SCAN_WORKERS` | `8` | 每日扫描文件阶段的并发探测数（地址同时检测） |
| `IPTV_ADMIN_USER` | `admin` | 后台管理登录账号 |
| `IPTV_ADMIN_PASS` | 首次启动生成于 `data/admin_pass.txt` | 后台管理登录密码 / 海外模式解锁密码 |

## 每日扫描

- 服务运行期间内部调度：启动时检查一次，此后每 30 分钟检查；`scan_last_date` 为当天则跳过
- 外部触发（可选）：Windows 计划任务运行 `iptv-server.exe --if-needed`；Linux 用 cron
- 管理页「启用每日定时扫描」会创建 Windows 计划任务 `IPTV-Daily-Scan`
- 进度写入 `data/scan_status.json`，管理页轮询展示；文件扫描只读
- 文件阶段默认以 8 个地址并发探测（`IPTV_SCAN_WORKERS` 可调），同一地址只探测一次；
  黑名单和已彻底删除（purged）的频道/地址直接跳过
- 分组勾选代理时，后台频道检测同样经代理执行；代理未配置时跳过并计数
- 频道检测只写入延迟与检测时间，不可用 / 超时的频道和地址不会自动删除
  （历史 `dead` 地址在启动时一次性恢复为可用）
- 彻底删除不物理删除数据库行：频道/地址标记为 `purged` 保留，便于后续扫描快速跳过
- 每个文件完成时把逐行明细（含清晰度标签、延迟、HTTP、说明）写入 `data/scan_results.json`，
  管理页点击文件名即可在下方查看；结果只读，不写入可用库
- 频道名尾部的清晰度标记（`[1920*1080]`、`(1080p)` 等）在解析和入库时剥离；
  启动时一次性执行迁移，把同分组内因此重复的频道合并（标记 `quality_name_merge_v1`）

## Docker（NAS / Linux）

```bash
docker build -t iptv-server ./rust
docker run -d --name iptv \
  -p 8090:8090 \
  -v /path/to/IPTV:/data \
  --restart unless-stopped \
  iptv-server
```

挂载目录需包含 `data/`、`list/`、`assets/`（即原 `D:\IPTV` 的全部数据）。
容器内 `IPTV_ROOT=/data`。

## 通过 Apache 访问（可选）

`httpd.conf` 启用 `mod_proxy_http` 后用反向代理取代原来的 `Alias /iptv`：

```apache
ProxyPass        /iptv http://127.0.0.1:8090/
ProxyPassReverse /iptv http://127.0.0.1:8090/
```

注意结尾斜杠：Apache 会剥掉 `/iptv` 前缀。也可直接访问 `http://127.0.0.1:8090/`。

## 目录

```
rust/
├── src/
│   ├── main.rs      启动、路由、静态资源、内部调度、CLI
│   ├── config.rs    根目录 / 数据库 / 监听地址 / 阈值
│   ├── db.rs        SQLite schema、迁移与全部数据访问
│   ├── probe.rs     地址探测（HTTP/SOCKS5、首块即停、失败重试）
│   ├── stream.rs    播放转发与 m3u8 改写
│   ├── scan.rs      每日扫描与进度 JSON
│   ├── api.rs       /manage_api.php 全部 action
│   ├── pages.rs     页面渲染与文件上传
│   ├── auth.rs      后台登录与海外模式
│   └── tray.rs      Windows 托盘图标（cfg(windows)）
├── templates/       从 PHP 页面移植的 askama 模板
├── res/iptv.ico     托盘 / 窗口图标（tools/make_icon.py 生成）
├── run.bat          启动器（双击时自动隐藏窗口）
├── run-hidden.vbs   无窗口启动器（供 run.bat / 快捷方式调用）
└── tools/           图标生成（make_icon.py）与一次性迁移脚本（extract_templates.js）
```
