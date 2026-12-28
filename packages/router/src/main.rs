use anyhow::Result;
use std::convert::Infallible;
use std::future::Future;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::pin::pin;
use std::time::Duration;

use axum::{body::Body, extract::ConnectInfo, http::Request, response::Response};
use hyper::body::Incoming;
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder,
    service::TowerToHyperService,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
};
use tower::{Service, ServiceExt};

// The route table and middlewares live in the crate's lib target so the
// integration tests can drive the assembled Router directly (oneshot); this
// binary only does process-level wiring around it.
use _database::init_db_conn;
use _router::routes::{router, service, socketio_layer};

/// 已知占位符 JWT_SECRET（比较时去空白、转小写）：示例/文档值被原样复制
/// 进生产配置是最常见的密钥泄漏来源（看过文档的人都能伪造 token），
/// 启动期一律拒绝。只影响启动检查，不改运行时 getter（集成测试在进程内
/// 设了短 secret）。
const JWT_SECRET_PLACEHOLDERS: [&str; 10] = [
    "change-me-to-a-strong-random-secret",
    "change_me_to_a_long_random_string",
    "changeme",
    "change-me",
    "secret",
    "dev-secret",
    "test-secret",
    "123456",
    "your-secret-key",
    "your_jwt_secret",
];

/// Tee target: forwards every formatted log record to stderr (always) and to
/// a log file (only when `LOG_DIR` is set). File output is append-only, so
/// container restarts never clobber previous logs.
struct TeeTarget {
    file: Option<std::fs::File>,
}

impl Write for TeeTarget {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        std::io::stderr().write_all(buf)?;
        if let Some(f) = self.file.as_mut() {
            f.write_all(buf)?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        std::io::stderr().flush()?;
        if let Some(f) = self.file.as_mut() {
            f.flush()?;
        }
        Ok(())
    }
}

/// Open `<LOG_DIR>/genshin-cloud.log` in append mode. Returns `None` (with a
/// warning) when `LOG_DIR` is unset or the file cannot be opened — logging
/// then stays on stderr only, and startup never fails because of logs.
fn open_log_file() -> Option<std::fs::File> {
    let dir = std::env::var("LOG_DIR").ok()?;
    // Create the directory when it doesn't exist yet (containers often mount
    // an empty volume; a missing dir should not silently disable file logs).
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("LOG_DIR set but {dir} cannot be created, logging to stderr only: {e}");
        return None;
    }
    let path = Path::new(&dir).join("genshin-cloud.log");
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        Ok(f) => {
            eprintln!("log file output enabled: {}", path.display());
            Some(f)
        },
        Err(e) => {
            eprintln!(
                "LOG_DIR set but {} open failed, logging to stderr only: {e}",
                path.display()
            );
            None
        },
    }
}

/// 构造 `env_logger::Builder`：读取 `RUST_LOG` 环境变量过滤日志，未设置时默认 `info`
/// （与 `Dockerfile` 的 `ENV RUST_LOG=info`、`packages/migration` 保持一致），
/// 并保留 `LOG_DIR` 开启时的文件 Tee 输出。
fn build_logger(file: Option<std::fs::File>) -> env_logger::Builder {
    let mut builder =
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"));
    if let Some(file) = file {
        builder.target(env_logger::Target::Pipe(Box::new(TeeTarget {
            file: Some(file),
        })));
    }
    builder
}

/// 优雅停机信号源：Ctrl+C 或（Unix 下）SIGTERM 二者先到者。
///
/// 生产容器里 tini 把 `docker stop` 的 SIGTERM 转发给本进程（见 Dockerfile
/// 的 tini 注释），本函数兑现其宣称的优雅停机：收到信号后**先**广播关闭
/// 全部 WebSocket 会话（`begin_shutdown`），再返回交给 axum 的 graceful
/// shutdown 等待 HTTP 在途请求排空。axum 会等所有连接关闭才退出，长连
/// WS 若不主动断开会把进程在停机窗口内一直挂住——所以 WS 侧必须配合
/// 先关（停机广播的实现见 `_functions::functions::ws`）。
/// 会话表过期清理任务（round-13 P2）：启动 1 分钟后清一次存量，此后每
/// 小时一轮。删除走各自的过期索引；失败只告警不退出——下一轮会再试。
/// 停机信号（WS 广播同一 watch）到达即退出，不拖慢停机排空。
async fn session_sweep_task(store: _database::SharedTokenStore) {
    // 首轮延后 1 分钟：让启动路径（迁移预热、端口绑定）先行，也把「清上次
    // 停机前的存量」与进程冷启动的其它 IO 错开。
    tokio::time::sleep(Duration::from_secs(60)).await;
    let mut ticker = tokio::time::interval(Duration::from_secs(3600));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut shutdown = _functions::functions::ws::shutdown_subscribe();
    loop {
        tokio::select! {
            _ = ticker.tick() => match store.sweep_expired().await {
                Ok(0) => {},
                Ok(removed) => log::info!("expired session sweep removed {removed} rows"),
                Err(error) => {
                    log::warn!("expired session sweep failed, will retry next tick: {error:#}");
                },
            },
            _ = shutdown.changed() => break,
        }
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            },
            // 信号处理注册失败（极端环境）：该分支永不成真，仅剩 Ctrl+C 可触发。
            Err(_) => std::future::pending::<()>().await,
        }
    };

    // Windows 无 SIGTERM：用永不成真的 future 占位，保持 select 形状一致，
    // 同一份代码在两个平台都能编译（CI 含 windows-latest 测试 job）。
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    _functions::functions::ws::begin_shutdown().await;
    log::info!("shutdown signal received, WS sessions closed, draining in-flight requests");
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<()> {
    // Install the ring crypto provider for jsonwebtoken (v10 requires an
    // explicit process-level CryptoProvider). This must happen before any
    // JWT encode/decode call. We use ring (not aws-lc-rs) to stay consistent
    // with the workspace's aws-lc-free rustls+ring policy.
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("Failed to install rustls crypto provider");

    build_logger(open_log_file()).init();

    // 启动即安装 Prometheus recorder（router() 内也有幂等调用，测试路径用）。
    _router::routes::observability::init_metrics();

    // Fail fast on a missing JWT secret. The lazy JWT key statics would
    // otherwise panic on the first authenticated request — and with
    // `panic = "abort"` in the release profile that kills the whole process
    // mid-traffic instead of refusing to start with a clear message.
    if std::env::var("JWT_SECRET").is_err() {
        anyhow::bail!(
            "JWT_SECRET must be set (see .env.example); generate one with: openssl rand -base64 48"
        );
    }

    // 强度校验：只查存在不查强度等于放行弱密钥——短密钥可被离线暴力破解，
    // 占位符值则任何看过文档的人都能伪造 token。阈值 32 字符与占位符集合
    // 均为启动期硬拒绝（对齐上方缺失即 bail 的 fail-fast 风格）。
    if let Ok(secret) = std::env::var("JWT_SECRET") {
        let trimmed = secret.trim();
        let normalized = trimmed.to_ascii_lowercase();
        if trimmed.len() < 32 || JWT_SECRET_PLACEHOLDERS.contains(&normalized.as_str()) {
            anyhow::bail!(
                "JWT_SECRET is too weak: use at least 32 random characters and never a placeholder value (see .env.example); generate one with: openssl rand -base64 48"
            );
        }
    }

    // Fail fast on malformed RSA key material: parse failures used to leave
    // is_rsa_signing() true while the signer fell back to HMAC, breaking every
    // login/token verification and publishing an empty JWKS without failing
    // startup.
    _utils::jwt::validate_key_configuration()?;

    let port = std::env::var("PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(80);

    log::info!("Site will run on port {}", port);
    // 同一 Arc 两路分发：State 供 handler 业务调用注入，全局供鉴权中间件
    // 的非阻塞读取（取舍说明见 routes::SharedDb 文档注释）。
    let db = init_db_conn().await?;

    // 会话表过期清理（round-13 P2）：令牌按 30 分钟节奏签发，会话行只增不
    // 减——过期行没有任何读路径会顺手删。每小时回收一次（首次在启动 1 分
    // 钟后，清掉上次停机前遗留的存量）；停机信号到达即退出。
    tokio::spawn(session_sweep_task(db.token_store.clone()));

    // Socket.IO 兼容通道：挂在 Java 的上下文路径（默认 /ws），与裸 WS
    // /ws/{userId} 按请求分流；事件经共享注册表转发给两种客户端。
    // 再包一层 routes::service：在整棵路由（含 /ws 上下文层）之外做两件 Java
    // 网关行为——未配置 CORS 白名单时在一切组件之前拒绝真预检（放在最外层才
    // 能覆盖 /ws，否则预检会先撞上 Socket.IO 的非升级 400），以及按 Java 口径
    // 规整 Allow 响应头（非 405 一律剥离、405 规整为大写字母序；axum 在
    // Router::layer 之外才附着 Allow，只能由服务级响应映射处理）。
    let app = service(socketio_layer(router(db.clone()).await?, db)?);

    let listener = TcpListener::bind(format!("0.0.0.0:{port}"))
        .await
        .expect("Failed to bind");
    // 优雅停机：tini 转发的 SIGTERM / Ctrl+C 触发 shutdown_signal——先广播
    // 关闭 WS 会话，再等 HTTP 在途请求排空后退出（细节见 shutdown_signal）。
    // 使用自定义 hyper-util accept 循环关闭 HTTP/1 `auto_date_header`，
    // 使网关侧响应（鉴权 401/403、未路由 404、/ws 400、101 升级）不带 `Date` 头。
    serve_without_auto_date(listener, app, shutdown_signal()).await;

    Ok(())
}

/// 复刻 `axum::serve(...).with_graceful_shutdown(...)` 的 accept 循环，唯一差异是
/// 在 hyper-util 的 HTTP/1 builder 上关闭 `auto_date_header(false)`（axum 0.8 未暴露
/// 该开关）。每个连接注入 `ConnectInfo<SocketAddr>`、保留 `serve_connection_with_upgrades`
/// （WebSocket 101 升级必需），并在停机信号到达后停止接收新连接、通知每条活跃连接
/// `graceful_shutdown()` 并等待全部连接任务退出。
async fn serve_without_auto_date<S, F>(listener: TcpListener, app: S, signal: F)
where
    S: Service<Request<Body>, Response = Response, Error = Infallible, Future: Send + 'static>
        + Clone
        + Send
        + 'static,
    F: Future<Output = ()> + Send + 'static,
{
    let (signal_tx, signal_rx) = watch::channel(());
    tokio::spawn(async move {
        signal.await;
        drop(signal_rx);
    });

    let (close_tx, close_rx) = watch::channel(());

    loop {
        let (io, remote_addr) = tokio::select! {
            accepted = accept_with_backoff(&listener) => accepted,
            _ = signal_tx.closed() => break,
        };

        let io = TokioIo::new(io);
        let tower_service = app.clone().map_request(move |mut req: Request<Incoming>| {
            req.extensions_mut().insert(ConnectInfo(remote_addr));
            req.map(Body::new)
        });
        let hyper_service = TowerToHyperService::new(tower_service);
        let signal_tx = signal_tx.clone();
        let close_rx = close_rx.clone();

        tokio::spawn(async move {
            let mut builder = Builder::new(TokioExecutor::new());
            // HTTP/1 与 HTTP/2（明文 h2c）都关闭 hyper 的自动 `Date`，由
            // framework::date_header 按组件归属补齐。
            builder.http1().auto_date_header(false);
            builder.http2().auto_date_header(false);

            let mut conn = pin!(builder.serve_connection_with_upgrades(io, hyper_service));
            let mut shutting_down = false;

            loop {
                tokio::select! {
                    result = conn.as_mut() => {
                        if let Err(err) = result {
                            tracing::trace!("failed to serve connection: {err:#}");
                        }
                        break;
                    },
                    _ = signal_tx.closed(), if !shutting_down => {
                        shutting_down = true;
                        conn.as_mut().graceful_shutdown();
                    },
                }
            }

            drop(close_rx);
        });
    }

    drop(close_rx);
    drop(listener);
    close_tx.closed().await;
}

/// 带退避的 accept，口径同 axum 0.8 `serve::listener::handle_accept_error`：
/// - 单条连接的瞬时错误（拒绝 / 中止 / 重置）静默重试，不记日志；
/// - 其余错误（典型如文件描述符耗尽 `EMFILE`）记一条 error 日志并退避 1 秒，
///   否则 `accept` 会立即连续失败、空转打满一个核并刷爆日志。
///
/// 退避发生在本 future 内部：外层 `select!` 仍可用停机信号打断它。
async fn accept_with_backoff(listener: &TcpListener) -> (TcpStream, SocketAddr) {
    loop {
        match listener.accept().await {
            Ok(accepted) => return accepted,
            Err(err) if is_connection_error(&err) => continue,
            Err(err) => {
                log::error!("accept error: {err}");
                tokio::time::sleep(Duration::from_secs(1)).await;
            },
        }
    }
}

fn is_connection_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

#[cfg(test)]
mod tests {
    use super::build_logger;
    use std::sync::Mutex;

    static RUST_LOG_LOCK: Mutex<()> = Mutex::new(());

    struct RustLogGuard(Option<String>);

    impl RustLogGuard {
        fn set(val: Option<&str>) -> Self {
            let prev = std::env::var("RUST_LOG").ok();
            // SAFETY: 进程内仅本模块测试经 RUST_LOG_LOCK 串行读写 RUST_LOG。
            unsafe {
                match val {
                    Some(v) => std::env::set_var("RUST_LOG", v),
                    None => std::env::remove_var("RUST_LOG"),
                }
            }
            Self(prev)
        }
    }

    impl Drop for RustLogGuard {
        fn drop(&mut self) {
            // SAFETY: 同上，持有 RUST_LOG_LOCK 期间恢复原值。
            unsafe {
                match &self.0 {
                    Some(v) => std::env::set_var("RUST_LOG", v),
                    None => std::env::remove_var("RUST_LOG"),
                }
            }
        }
    }

    fn matches(logger: &env_logger::Logger, level: log::Level, target: &str) -> bool {
        let record = log::Record::builder().level(level).target(target).build();
        logger.matches(&record)
    }

    #[test]
    fn logger_honors_rust_log_and_defaults_to_info() {
        let _lock = RUST_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        // 未设置 RUST_LOG 时默认 info
        {
            let _guard = RustLogGuard::set(None);
            let logger = build_logger(None).build();
            assert_eq!(logger.filter(), log::LevelFilter::Info);
            assert!(matches(&logger, log::Level::Info, "_router"));
            assert!(!matches(&logger, log::Level::Debug, "_router"));
        }

        // RUST_LOG=debug 生效
        {
            let _guard = RustLogGuard::set(Some("debug"));
            let logger = build_logger(None).build();
            assert_eq!(logger.filter(), log::LevelFilter::Debug);
            assert!(matches(&logger, log::Level::Debug, "_router"));
        }

        // RUST_LOG=warn 收紧级别（info 被过滤）
        {
            let _guard = RustLogGuard::set(Some("warn"));
            let logger = build_logger(None).build();
            assert_eq!(logger.filter(), log::LevelFilter::Warn);
            assert!(matches(&logger, log::Level::Warn, "_router"));
            assert!(!matches(&logger, log::Level::Info, "_router"));
        }

        // 模块粒度过滤：RUST_LOG=error,_router=debug
        {
            let _guard = RustLogGuard::set(Some("error,_router=debug"));
            let logger = build_logger(None).build();
            assert!(matches(&logger, log::Level::Debug, "_router"));
            assert!(!matches(&logger, log::Level::Info, "other_crate"));
            assert!(matches(&logger, log::Level::Error, "other_crate"));
        }
    }
}
