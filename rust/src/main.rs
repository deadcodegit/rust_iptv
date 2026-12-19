//! IPTV 播放列表管理（Rust 版）
//! - 兼容原 PHP 的页面路径与 JSON API
//! - 单文件二进制，内置每日扫描调度，也可用 `--scan-once` / `--if-needed` 外部触发
//! - Windows 生产构建为无控制台程序，托盘图标常驻任务栏（见 tray.rs）

// release 构建不附带控制台窗口；debug 构建保留控制台便于开发。
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod api;
mod auth;
mod config;
mod db;
mod m3u;
mod pages;
mod probe;
mod scan;
mod stream;
mod tvbox;
#[cfg(windows)]
mod tray;

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use config::Config;
use db::Db;
use probe::Prober;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;
use tower_http::services::ServeDir;

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Config>,
    pub db: Arc<Db>,
    pub prober: Arc<Prober>,
    pub stream_client: reqwest::Client,
    pub stream_clients: Arc<std::sync::Mutex<HashMap<String, reqwest::Client>>>,
    pub scan_running: Arc<AtomicBool>,
    pub tvbox_running: Arc<AtomicBool>,
    pub tvbox_stop: Arc<AtomicBool>,
    pub auth: Arc<auth::Auth>,
}

impl AppState {
    /// 转发用的 HTTP 客户端：按代理地址复用
    pub fn stream_client_for(&self, proxy: Option<&db::ProxyConfig>) -> reqwest::Client {
        let Some(cfg) = proxy else {
            return self.stream_client.clone();
        };
        if !cfg.ready() {
            return self.stream_client.clone();
        }
        let key = probe::proxy_url_with_auth(cfg);
        {
            let guard = self
                .stream_clients
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(c) = guard.get(&key) {
                return c.clone();
            }
        }
        let built = match reqwest::Proxy::all(&key) {
            Ok(p) => reqwest::Client::builder()
                .danger_accept_invalid_certs(true)
                .user_agent(probe::USER_AGENT)
                .redirect(reqwest::redirect::Policy::limited(5))
                .connect_timeout(Duration::from_secs(15))
                .proxy(p)
                .build()
                .unwrap_or_else(|_| self.stream_client.clone()),
            Err(_) => self.stream_client.clone(),
        };
        self.stream_clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, built.clone());
        built
    }
}

#[tokio::main]
async fn main() {
    // 无控制台（windows 子系统）时 stdout/stderr 没有有效句柄，先改写到 server.log，
    // 避免 println!/eprintln! 失败；由 run.bat 重定向启动时句柄已有效，不会重复写入。
    #[cfg(windows)]
    redirect_stdio_to_log();
    #[cfg(windows)]
    tray::clear_quit_flag();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let mut cfg = Config::load();
    let args: Vec<String> = std::env::args().collect();
    let mut scan_once = false;
    let mut if_needed = false;
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return;
    }
    for (i, a) in args.iter().enumerate() {
        match a.as_str() {
            "--scan-once" | "--scan" => scan_once = true,
            "--if-needed" => if_needed = true,
            "--root" => {
                if let Some(v) = args.get(i + 1) {
                    cfg.apply_cli(Some(PathBuf::from(v)), None);
                }
            }
            "--port" => {
                if let Some(v) = args.get(i + 1).and_then(|v| v.parse::<u16>().ok()) {
                    cfg.apply_cli(None, Some(v));
                }
            }
            _ => {}
        }
    }

    let app = match build_state(cfg) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("启动失败：{}", e);
            std::process::exit(1);
        }
    };

    if scan_once || if_needed {
        use std::sync::atomic::Ordering;
        app.scan_running.store(true, Ordering::SeqCst);
        let run_if_needed = if_needed && !scan_once;
        scan::run_scan(app.clone(), run_if_needed).await;
        println!("扫描完成，状态见 {}", app.cfg.scan_status_path().display());
        return;
    }

    let router = build_router(&app);
    // 先完成端口绑定，避免端口被占用时调度器已经启动了扫描
    let listener = match tokio::net::TcpListener::bind(&app.cfg.addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("无法监听 {}：{}", app.cfg.addr, e);
            // 退出码 2：端口被占用（run.bat 据此结束重启循环，避免多实例空转）
            std::process::exit(2);
        }
    };

    // 服务运行期间内部调度：启动时检查一次，之后每 30 分钟检查
    let scheduler = app.clone();
    tokio::spawn(async move {
        scan::maybe_daily(&scheduler).await;
        tvbox::maybe_daily(&scheduler).await;
        let mut ticker = tokio::time::interval(Duration::from_secs(1800));
        ticker.tick().await;
        loop {
            ticker.tick().await;
            scan::maybe_daily(&scheduler).await;
            tvbox::maybe_daily(&scheduler).await;
        }
    });

    tracing::info!(
        "IPTV 服务已启动：http://{}（根目录 {}）",
        app.cfg.addr,
        app.cfg.root.display()
    );
    // 端口绑定成功后再挂托盘图标；托盘线程只负责 UI，不参与服务逻辑。
    #[cfg(windows)]
    {
        let port = app
            .cfg
            .addr
            .rsplit(':')
            .next()
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(8090);
        tray::spawn(port, app.cfg.root.clone());
    }
    if let Err(e) = axum::serve(listener, router).await {
        eprintln!("服务异常退出：{}", e);
    }
}

/// 无控制台启动时把 stdout/stderr 指向 exe 同目录的 server.log。
#[cfg(windows)]
fn redirect_stdio_to_log() {
    use std::io::Write;
    use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Console::{
        GetStdHandle, SetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
    };

    unsafe {
        let valid = |h: HANDLE| !h.is_null() && h != INVALID_HANDLE_VALUE;
        let out = GetStdHandle(STD_OUTPUT_HANDLE);
        let err = GetStdHandle(STD_ERROR_HANDLE);
        if valid(out) && valid(err) {
            return;
        }
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let dir = exe.parent().unwrap_or_else(|| std::path::Path::new("."));
        let Ok(mut file) = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(dir.join("server.log"))
        else {
            return;
        };
        let _ = file.write_all("\r\n--- iptv-server 启动 ---\r\n".as_bytes());
        let handle = std::os::windows::io::AsRawHandle::as_raw_handle(&file) as HANDLE;
        SetStdHandle(STD_OUTPUT_HANDLE, handle);
        SetStdHandle(STD_ERROR_HANDLE, handle);
        // 句柄要活到进程结束：不能随 File 析构而关闭。
        std::mem::forget(file);
    }
}

fn print_help() {
    println!(
        "iptv-server {}\n\
         用法：iptv-server [选项]\n\
         \n\
         选项：\n\
           --root <目录>     项目根目录（默认当前目录，或环境变量 IPTV_ROOT）\n\
           --port <端口>     监听端口（默认 8090，或环境变量 IPTV_ADDR）\n\
           --scan-once       立即执行一次完整扫描后退出\n\
           --if-needed       当天尚未扫描时执行扫描后退出（供计划任务 / cron 使用）\n\
           -h, --help        显示帮助\n\
         \n\
         环境变量：IPTV_ROOT / IPTV_ADDR / IPTV_DB / IPTV_SLOW_MS / IPTV_FILE_PROBE_MS",
        env!("CARGO_PKG_VERSION")
    );
}

fn build_state(cfg: Config) -> Result<AppState, String> {
    let root = cfg.root.clone();
    let db = Db::open(&cfg.db_path).map_err(|e| format!("无法打开数据库：{}", e))?;
    let _ = db.with(|c| db::migrate_available_txt(c, &root.join("list").join("available.txt")));

    /* 一次性迁移：清晰度标记（[1920*1080]、(1080p) 等）属于播放地址而非频道名，
    去掉后同分组内同名的重复频道合并为一个。 */
    let merged = db.with(|c| {
        if db::setting_get(c, "quality_name_merge_v1")?.is_some() {
            return Ok(0usize);
        }
        let merged = db::merge_duplicate_channels(c)?;
        db::setting_set(c, "quality_name_merge_v1", "1")?;
        Ok(merged)
    });
    if let Ok(n) = merged {
        if n > 0 {
            tracing::info!("已合并 {} 个重复频道（清晰度标记已从频道名移除）", n);
        }
    }

    /* 一次性迁移：检查已不再自动标记地址为 dead，恢复历史上被自动标记的链接。 */
    let restored = db.with(|c| {
        if db::setting_get(c, "keep_checked_urls_v1")?.is_some() {
            return Ok(0usize);
        }
        let restored = db::restore_checked_urls(c)?;
        db::setting_set(c, "keep_checked_urls_v1", "1")?;
        Ok(restored)
    });
    if let Ok(n) = restored {
        if n > 0 {
            tracing::info!("已恢复 {} 个历史上被自动标记为不可用的地址", n);
        }
    }
    let stream_client = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .user_agent(probe::USER_AGENT)
        .redirect(reqwest::redirect::Policy::limited(5))
        .connect_timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| format!("无法创建 HTTP 客户端：{}", e))?;
    let auth = auth::Auth::new(&cfg.root);
    Ok(AppState {
        cfg: Arc::new(cfg),
        db: Arc::new(db),
        prober: Arc::new(Prober::new()),
        stream_client,
        stream_clients: Arc::new(std::sync::Mutex::new(HashMap::new())),
        scan_running: Arc::new(AtomicBool::new(false)),
        tvbox_running: Arc::new(AtomicBool::new(false)),
        tvbox_stop: Arc::new(AtomicBool::new(false)),
        auth: Arc::new(auth),
    })
}

fn build_router(app: &AppState) -> Router {
    let assets = ServeDir::new(app.cfg.assets_dir());

    // 后台页面与接口：统一要求先登录
    let admin = Router::new()
        .route(
            "/manage.php",
            get(pages::manage)
                .post(pages::upload)
                .layer(axum::extract::DefaultBodyLimit::max(8 * 1024 * 1024)),
        )
        .route("/available.php", get(pages::available))
        .route("/deleted.php", get(pages::deleted))
        .route("/proxy.php", get(pages::proxy_page).post(pages::proxy_save))
        .route("/tvbox.php", get(pages::tvbox_page).post(pages::tvbox_post))
        .route("/manage_api.php", get(api::handle).post(api::handle))
        .route_layer(axum::middleware::from_fn_with_state(
            app.clone(),
            auth::require_login,
        ));

    Router::new()
        .route("/", get(pages::index))
        .route("/index.php", get(pages::index))
        .route("/login.php", get(auth::login_page).post(auth::login_submit))
        .route("/logout.php", get(auth::logout))
        .route(
            "/overseas.php",
            get(auth::overseas_status).post(auth::overseas_toggle),
        )
        .route("/proxy_stream.php", get(stream::handle))
        .route("/relay_stream.php", get(stream::relay_handle))
        .route("/list.php", get(list_php))
        .route("/tvbox.json", get(tvbox_json))
        .route("/tvbox_8.json", get(tvbox_8_json))
        .route("/tvbox_config.php", get(tvbox_config))
        .route("/check.php", get(check_php))
        .merge(admin)
        .nest_service("/assets", assets)
        .fallback(not_found)
        .with_state(app.clone())
}

async fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "页面不存在").into_response()
}

/// TVBox 聚合源：把普通源下的可用资源合并为一个可用的 TVBox 配置
async fn tvbox_json(State(app): State<AppState>) -> Response {
    let body = tvbox::output_json(&app, false);
    (
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        body,
    )
        .into_response()
}

/// 海外 TVBox 聚合源（标记为海外的源）
async fn tvbox_8_json(State(app): State<AppState>) -> Response {
    let body = tvbox::output_json(&app, true);
    (
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        body,
    )
        .into_response()
}

/// 过滤掉不可用资源后的 TVBox 单仓配置
async fn tvbox_config(
    State(app): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let id = q
        .get("id")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    match app.db.with(|c| db::tvbox_config_get(c, id)) {
        Ok(Some(body)) => (
            [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
            body,
        )
            .into_response(),
        _ => (StatusCode::NOT_FOUND, "配置不存在").into_response(),
    }
}

async fn list_php(
    State(app): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let max_per_group = q
        .get("n")
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(0)
        .max(0) as usize;
    let groups = app
        .db
        .with(|c| db::list_channels(c, "active"))
        .unwrap_or_default();
    let body = m3u::build_list_output(&groups, max_per_group);
    ([(header::CONTENT_TYPE, "text/plain; charset=UTF-8")], body).into_response()
}

/// 旧版检测脚本（UI 已不使用）：输出 `频道名, Onlilne: n`
async fn check_php(State(app): State<AppState>) -> Response {
    let mut result = String::new();
    let mut files: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(app.cfg.list_dir()) {
        for entry in rd.flatten() {
            let path = entry.path();
            if path.is_file()
                && path
                    .extension()
                    .map(|e| e.eq_ignore_ascii_case("txt"))
                    .unwrap_or(false)
                && path
                    .file_name()
                    .map(|n| n != "available.txt")
                    .unwrap_or(false)
            {
                files.push(path);
            }
        }
    }
    let mut site_cache: HashMap<String, bool> = HashMap::new();

    for file in files {
        let Ok(entries) = m3u::read_entries(&file) else {
            continue;
        };
        for line in entries {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.to_ascii_lowercase().ends_with(",#genre#") {
                continue;
            }
            let Some(pos) = trimmed.find(',') else {
                continue;
            };
            let stream_name = &trimmed[..pos];
            let addrs = &trimmed[pos + 1..];
            let mut online = 0usize;
            for addr in addrs.split('#') {
                let addr = addr.trim();
                let Some(site) = site_of(addr) else {
                    continue;
                };
                let site_ok = match site_cache.get(&site) {
                    Some(v) => *v,
                    None => {
                        let ok = app.prober.probe(&site, 5000, None).await.ok;
                        site_cache.insert(site, ok);
                        ok
                    }
                };
                if !site_ok {
                    continue;
                }
                if app.prober.probe(addr, 5000, None).await.ok {
                    online += 1;
                }
            }
            result.push_str(&format!("\r\n{}, Onlilne: {}", stream_name, online));
        }
    }
    (
        [(header::CONTENT_TYPE, "text/json;charset=UTF-8")],
        Body::from(result),
    )
        .into_response()
}

/// 提取 `http(s)://host[:port]/` 形式的站点前缀
fn site_of(addr: &str) -> Option<String> {
    let lower = addr.to_ascii_lowercase();
    let start = if lower.starts_with("https://") {
        8
    } else if lower.starts_with("http://") {
        7
    } else {
        return None;
    };
    let rest = &addr[start..];
    let end = rest.find('/')?;
    Some(format!("{}{}/", &addr[..start], &rest[..end]))
}
