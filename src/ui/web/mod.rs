//! Web Server UI（纯 HTML 前端）。

mod base_path;
mod request_policy;
mod router;
mod routes;
mod state;
mod templates;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Result, anyhow};
use tracing::{info, warn};

use crate::base_system::context::Config;
use base_path::WebBasePath;
use state::{AppState, AuthState, ConfigView, JobStore, LibraryScanStore};

pub fn run(
    config: &mut Config,
    password: Option<String>,
    config_path: Option<PathBuf>,
    cookie_secure: bool,
) -> Result<()> {
    let bind_raw = std::env::var("TOMATO_WEB_ADDR").unwrap_or_else(|_| DEFAULT_BIND.to_string());
    let bind_addrs: Vec<SocketAddr> = parse_bind_addrs(&bind_raw)?;
    let base_path = WebBasePath::parse(&std::env::var("TOMATO_WEB_BASE_PATH").unwrap_or_default())?;

    let view = ConfigView {
        old_cli: config.old_cli,
        use_official_api: config.use_official_api,
        save_path: config.save_path.clone(),
        api_endpoints_len: config.api_endpoints.len(),
    };

    let library_root = config.default_save_dir();

    let auth = password
        .or_else(|| std::env::var("TOMATO_WEB_PASSWORD").ok())
        .and_then(|p| {
            let p = p.trim().to_string();
            if p.is_empty() {
                None
            } else {
                Some(AuthState::from_password(&p, cookie_secure))
            }
        });

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    rt.block_on(run_async(
        bind_addrs,
        view,
        config.clone(),
        config_path,
        library_root,
        auth,
        base_path,
    ))
}

const DEFAULT_BIND: &str = "127.0.0.1:18423";

fn parse_bind_addr(raw: &str) -> Result<SocketAddr> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(anyhow!("empty bind addr"));
    }

    // Standard formats:
    // - IPv4: 127.0.0.1:18423
    // - IPv6: [::1]:18423
    if let Ok(a) = s.parse::<SocketAddr>() {
        return Ok(a);
    }

    // Tolerate missing brackets for IPv6, e.g. "::1:18423".
    // We interpret the last ':' segment as port if it's all digits.
    if !s.starts_with('[')
        && s.contains(':')
        && let Some((host, port)) = s.rsplit_once(':')
        && !host.is_empty()
        && port.chars().all(|c| c.is_ascii_digit())
        && host.contains(':')
    {
        let wrapped = format!("[{host}]:{port}");
        if let Ok(a) = wrapped.parse::<SocketAddr>() {
            return Ok(a);
        }
    }

    Err(anyhow!(
        "invalid TOMATO_WEB_ADDR: '{s}'. Use '127.0.0.1:18423' or '[::1]:18423' (IPv6 needs brackets). For multiple binds, separate by comma: '0.0.0.0:18423,[::]:18423'."
    ))
}

fn parse_bind_addrs(raw: &str) -> Result<Vec<SocketAddr>> {
    let parts: Vec<&str> = raw
        .split([',', ';'])
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();

    if parts.is_empty() {
        return Err(anyhow!("empty TOMATO_WEB_ADDR"));
    }

    if parts.len() == 1 {
        return Ok(vec![parse_bind_addr(parts[0])?]);
    }

    let mut out = Vec::with_capacity(parts.len());
    for p in parts {
        let a = parse_bind_addr(p)?;
        if !out.contains(&a) {
            out.push(a);
        }
    }

    if out.is_empty() {
        return Err(anyhow!("no valid bind addresses"));
    }

    Ok(out)
}

async fn run_async(
    bind_addrs: Vec<SocketAddr>,
    view: ConfigView,
    config: Config,
    config_path: Option<PathBuf>,
    library_root: PathBuf,
    auth: Option<AuthState>,
    base_path: WebBasePath,
) -> Result<()> {
    let request_policy = request_policy::RequestPolicy::new(
        &bind_addrs,
        &std::env::var("TOMATO_WEB_ALLOWED_HOSTS").unwrap_or_default(),
        &std::env::var("TOMATO_WEB_TRUSTED_PROXIES").unwrap_or_default(),
    )?;
    let state = AppState {
        bind_addrs: Arc::new(bind_addrs.clone()),
        request_policy: Arc::new(request_policy),
        base_path,
        config_view: Arc::new(view),
        config: Arc::new(std::sync::Mutex::new(config)),
        config_path: config_path.map(Arc::new),
        library_root: Arc::new(library_root),
        jobs: Arc::new(JobStore::default()),
        self_update: Arc::new(state::SelfUpdateStore::default()),
        library_scan: Arc::new(LibraryScanStore::default()),
        update_scan: Arc::new(state::UpdateScanStore::default()),
        auth,
        // 最多允许 2 个并发的上游 API 请求（search / preview），
        // 单用户正常使用完全够用，SaaS 滥用场景下无法并发服务多用户。
        #[cfg(feature = "official-api")]
        api_semaphore: Arc::new(tokio::sync::Semaphore::new(2)),
    };

    routes::library::spawn_library_scan(
        state.library_root.as_ref().clone(),
        String::new(),
        state.library_scan.clone(),
    );

    let locked = state.auth.is_some();

    // Shared shutdown trigger for all listeners.
    let notify = Arc::new(tokio::sync::Notify::new());
    {
        let notify = notify.clone();
        tokio::spawn(async move {
            shutdown_signal().await;
            notify.notify_waiters();
        });
    }

    let mut servers = Vec::new();
    for bind in bind_addrs {
        let listener = match tokio::net::TcpListener::bind(bind).await {
            Ok(l) => l,
            Err(e) => {
                // On some platforms, binding both [::]:PORT and 0.0.0.0:PORT can fail with
                // AddrInUse because IPv6 listener may already accept IPv4 (dual-stack).
                // If at least one listener has started, treat AddrInUse as non-fatal.
                if !servers.is_empty() && e.kind() == std::io::ErrorKind::AddrInUse {
                    warn!(target: "web", bind = %bind, error = %e, "bind failed (AddrInUse), likely already covered by another listener; skipping");
                    continue;
                }
                return Err(anyhow!(e).context(format!("bind failed: {bind}")));
            }
        };

        let root = state.base_path.url("/");
        info!(target: "web", "Web UI listening on http://{bind}{root} (set TOMATO_WEB_ADDR / TOMATO_WEB_BASE_PATH to override)");
        if locked {
            info!(target: "web", "Web UI lock mode enabled (password required)");
            println!("Web UI listening on http://{bind}{root} (LOCKED)");
        } else {
            println!("Web UI listening on http://{bind}{root}");
        }

        let app = router::build_router(state.clone());
        let notify = notify.clone();
        servers.push(tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                notify.notified().await;
            })
            .await
        }));
    }

    if servers.is_empty() {
        return Err(anyhow!("no listeners started (check TOMATO_WEB_ADDR)"));
    }

    println!("Press Ctrl+C to stop.");

    // Wait for all servers to exit.
    for h in servers {
        h.await
            .map_err(|e| anyhow!("server task join failed: {e}"))?
            .map_err(|e| anyhow!(e))?;
    }

    Ok(())
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    println!("Stoping Server...");
}
