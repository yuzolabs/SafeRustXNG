//! Binary entry point: `saferustxng [--config FILE] [--bind ADDRESS] [--port PORT]`.

use std::io::Write as _;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};

use saferustxng::aggregator::Searcher;
use saferustxng::settings::Settings;
use saferustxng::version::version_string;
use saferustxng::web::{self, AppState};

const HELP: &str = "SafeRustXNG - a Rust rewrite of the SearXNG metasearch engine

USAGE:
    saferustxng [OPTIONS]

OPTIONS:
    -c, --config <FILE>    Settings file (default: $SEARXNG_SETTINGS_PATH)
    -b, --bind <ADDRESS>   Address to listen on (default: server.bind_address)
    -p, --port <PORT>      Port to listen on (default: server.port)
    --check-config         Validate the settings, build the engines and print
                           whether this instance can search (no socket is opened)
    --check-engines        Send a live diagnostic query to every enabled engine
                           and classify its response (uses network, no socket)
    --query <TEXT>         Probe query for --check-engines (default: rust)
    --timeout <SECONDS>    Per-engine timeout for --check-engines (default: 5)
    --json                 Print --check-engines output as JSON
    -v, --version          Print the version
    -h, --help             Print this help

ENVIRONMENT:
    SEARXNG_SETTINGS_PATH, SEARXNG_BIND_ADDRESS, SEARXNG_PORT, SEARXNG_SECRET,
    SEARXNG_BASE_URL, SEARXNG_DEBUG, SEARXNG_ENABLE_METRICS,
    SAFERUSTXNG_IDLE_TIMEOUT, RUST_LOG
";

struct Args {
    check_config: bool,
    check_engines: bool,
    query: Option<String>,
    timeout: Option<f64>,
    json: bool,
    config: Option<PathBuf>,
    bind: Option<String>,
    port: Option<u16>,
}

fn parse_args() -> Result<Option<Args>, String> {
    let mut args = Args {
        check_config: false,
        check_engines: false,
        query: None,
        timeout: None,
        json: false,
        config: None,
        bind: None,
        port: None,
    };
    let mut argv = std::env::args().skip(1);
    while let Some(argument) = argv.next() {
        match argument.as_str() {
            "-h" | "--help" => {
                print!("{HELP}");
                return Ok(None);
            }
            "--check-config" => args.check_config = true,
            "--check-engines" => args.check_engines = true,
            "--json" => args.json = true,
            "--query" => {
                args.query = Some(argv.next().ok_or("--query needs a value")?);
            }
            "--timeout" => {
                let value = argv.next().ok_or("--timeout needs seconds")?;
                args.timeout = Some(value.parse().map_err(|_| "--timeout needs seconds")?);
            }
            "-v" | "--version" => {
                println!("{}", version_string());
                return Ok(None);
            }
            "-c" | "--config" => {
                args.config = Some(PathBuf::from(
                    argv.next().ok_or("--config needs a file path")?,
                ));
            }
            "-b" | "--bind" => args.bind = Some(argv.next().ok_or("--bind needs an address")?),
            "-p" | "--port" => {
                let value = argv.next().ok_or("--port needs a number")?;
                args.port = Some(value.parse().map_err(|_| "--port needs a number")?);
            }
            other if other.starts_with("--config=") => {
                args.config = Some(PathBuf::from(&other["--config=".len()..]));
            }
            other if other.starts_with("--port=") => {
                args.port = Some(
                    other["--port=".len()..]
                        .parse()
                        .map_err(|_| "--port needs a number")?,
                );
            }
            other if other.starts_with("--query=") => {
                args.query = Some(other["--query=".len()..].to_string());
            }
            other if other.starts_with("--timeout=") => {
                args.timeout = Some(
                    other["--timeout=".len()..]
                        .parse()
                        .map_err(|_| "--timeout needs seconds")?,
                );
            }
            other => return Err(format!("unknown argument {other:?} (try --help)")),
        }
    }
    Ok(Some(args))
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();

    let args = match parse_args() {
        Ok(Some(args)) => args,
        Ok(None) => return ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::from(2);
        }
    };
    if args.check_engines && args.check_config {
        eprintln!("error: --check-engines only accepts --config, --query, --timeout and --json");
        return ExitCode::from(2);
    }
    if args.check_engines && (args.bind.is_some() || args.port.is_some()) {
        eprintln!("error: --check-engines does not open a socket; drop --bind/--port");
        return ExitCode::from(2);
    }
    if !args.check_engines && (args.query.is_some() || args.timeout.is_some() || args.json) {
        eprintln!("error: --query, --timeout and --json need --check-engines");
        return ExitCode::from(2);
    }
    if let Some(timeout) = args.timeout {
        if !timeout.is_finite() || timeout <= 0.0 {
            eprintln!("error: --timeout needs a positive number of seconds");
            return ExitCode::from(2);
        }
    }

    let settings_path = args.config.or_else(Settings::path_from_env);
    let mut settings = match Settings::load(settings_path.as_deref()) {
        Ok(settings) => settings,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    let address = if args.check_engines {
        None
    } else {
        match apply_listener(&mut settings, args.bind, args.port) {
            Ok(address) => Some(address),
            Err(error) => {
                eprintln!("error: {error}");
                return ExitCode::FAILURE;
            }
        }
    };

    let warnings = settings.warnings();
    let searcher = match Searcher::new(settings) {
        Ok(searcher) => searcher,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    for warning in &warnings {
        tracing::warn!("{}", warning);
    }
    if args.check_engines {
        let options = saferustxng::probe::ProbeOptions {
            query: args
                .query
                .unwrap_or_else(|| saferustxng::probe::DEFAULT_QUERY.to_string()),
            timeout: std::time::Duration::from_secs_f64(
                args.timeout
                    .unwrap_or(saferustxng::probe::DEFAULT_TIMEOUT.as_secs_f64()),
            ),
            concurrency: saferustxng::probe::DEFAULT_CONCURRENCY,
        };
        let summary = saferustxng::probe::run(&searcher, &options).await;
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        if args.json {
            let _ = writeln!(out, "{}", summary.to_json());
        } else {
            for report in &summary.engines {
                if writeln!(out, "{}", report.line()).is_err() {
                    break;
                }
            }
        }
        return ExitCode::SUCCESS;
    }
    if args.check_config {
        let readiness = saferustxng::diagnostics::Readiness::evaluate(
            &searcher.settings,
            searcher.registry.len(),
            Some(searcher.local_index.is_some()),
        );
        // No search has run yet, so only the circuit policy can be reported
        // here. The live per-engine phases are on `/stats` and `/metrics`.
        let circuit = &searcher.settings.search.circuit;
        let report = serde_json::json!({
            "ready": readiness.ready,
            "engines": readiness.engines,
            "local_index": readiness.local_index,
            "reasons": readiness.reasons,
            "warnings": warnings,
            "circuit": {
                "enabled": circuit.enabled,
                "window": circuit.window,
                "failure_ratio": circuit.failure_ratio,
                "minimum_samples": circuit.minimum_samples,
                "open_seconds": circuit.open_seconds,
                "max_open_seconds": circuit.max_open_seconds,
            },
        });
        println!("{report}");
        return ExitCode::SUCCESS;
    }
    tracing::info!(engines = searcher.registry.len(), "{}", version_string());

    let shutdown_grace = settings_shutdown_grace(&searcher);
    let state = AppState::new(searcher);
    // Track the last request so an idle sidecar can exit on its own.
    let idle_seconds = idle_timeout_seconds(&state);
    let activity = std::sync::Arc::new(AtomicU64::new(unix_now()));
    let touched = activity.clone();
    let app = web::router(state)
        .layer(tower_http::trace::TraceLayer::new_for_http())
        .layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let touched = touched.clone();
                async move {
                    touched.store(unix_now(), Ordering::Relaxed);
                    next.run(request).await
                }
            },
        ));

    let address = address.expect("the listen address is resolved outside --check-engines");
    let listener = match tokio::net::TcpListener::bind(address).await {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("error: could not listen on {address}: {error}");
            return ExitCode::FAILURE;
        }
    };
    tracing::info!("listening on http://{address}");

    // Stop is decided once and shared: the server drains, and a watchdog ends
    // the drain when shutdown_grace elapses so a container or service manager
    // never has to kill the process.
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        shutdown_reason(activity, idle_seconds).await;
        let _ = stop_tx.send(true);
    });
    let mut drain_rx = stop_rx.clone();
    let graceful = async move {
        while drain_rx.changed().await.is_ok() {
            if *drain_rx.borrow() {
                return;
            }
        }
        std::future::pending::<()>().await;
    };
    let mut watchdog_rx = stop_rx.clone();
    let watchdog = async move {
        while watchdog_rx.changed().await.is_ok() {
            if *watchdog_rx.borrow() {
                break;
            }
        }
        tokio::time::sleep(shutdown_grace).await;
    };
    let serve = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(graceful);
    tokio::select! {
        result = serve => {
            if let Err(error) = result {
                eprintln!("error: server failed: {error}");
                return ExitCode::FAILURE;
            }
        }
        () = watchdog => {
            tracing::warn!(
                grace = ?shutdown_grace,
                "shutdown grace elapsed; stopping with requests still running"
            );
        }
    }
    ExitCode::SUCCESS
}

/// Apply the `--bind`/`--port` overrides to `settings.server` and return the
/// listen address.
///
/// The overrides are written back so everything derived from the settings
/// (notably the generated `Settings::base_url` used for feeds, OpenSearch and
/// proxied links) points at the port actually listened on. An explicitly
/// configured `server.base_url` is left untouched: it names the public URL,
/// which may differ from the local listener (reverse proxy, container port
/// mapping).
fn apply_listener(
    settings: &mut Settings,
    bind: Option<String>,
    port: Option<u16>,
) -> Result<SocketAddr, String> {
    if let Some(bind) = bind {
        settings.server.bind_address = bind;
    }
    if let Some(port) = port {
        settings.server.port = port;
    }
    let (bind, port) = (&settings.server.bind_address, settings.server.port);
    format!("{bind}:{port}")
        .parse()
        .map_err(|error| format!("invalid listen address {bind}:{port}: {error}"))
}

fn settings_shutdown_grace(searcher: &Searcher) -> std::time::Duration {
    searcher.settings.server.shutdown_grace()
}

/// Seconds since the epoch.
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// The idle timeout the settings or SAFERUSTXNG_IDLE_TIMEOUT ask for.
fn idle_timeout_seconds(state: &AppState) -> u64 {
    if let Ok(value) = std::env::var("SAFERUSTXNG_IDLE_TIMEOUT") {
        if let Ok(seconds) = value.trim().parse() {
            return seconds;
        }
    }
    state.searcher.settings.server.idle_timeout
}

/// Resolve when the process should stop: a signal, or an idle timeout.
async fn shutdown_reason(activity: std::sync::Arc<AtomicU64>, idle_seconds: u64) {
    if idle_seconds == 0 {
        shutdown_signal().await;
        return;
    }
    tokio::select! {
        () = shutdown_signal() => {}
        () = async {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                let idle = unix_now().saturating_sub(activity.load(Ordering::Relaxed));
                if idle >= idle_seconds {
                    tracing::info!(idle, "idle timeout reached, shutting down");
                    return;
                }
            }
        } => {}
    }
}

/// Resolve on SIGINT (Ctrl-C) or, on Unix, SIGTERM.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = terminate.recv() => {}
                    _ = tokio::signal::ctrl_c() => {}
                }
            }
            Err(error) => {
                tracing::warn!(%error, "cannot watch SIGTERM, only Ctrl-C is handled");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
    tracing::info!("shutting down");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings_on(bind: &str, port: u16, base_url: Option<&str>) -> Settings {
        let mut settings = Settings::default();
        settings.server.bind_address = bind.into();
        settings.server.port = port;
        settings.server.base_url = base_url.map(str::to_string);
        settings
    }

    #[test]
    fn cli_port_reaches_the_generated_base_url() {
        let mut settings = settings_on("127.0.0.1", 29483, None);
        let address = apply_listener(&mut settings, None, Some(9000)).unwrap();
        assert_eq!(address, "127.0.0.1:9000".parse::<SocketAddr>().unwrap());
        assert_eq!(settings.base_url(), "http://127.0.0.1:9000");
    }

    #[test]
    fn cli_bind_and_port_reach_the_generated_base_url() {
        let mut settings = settings_on("127.0.0.1", 29483, None);
        let address = apply_listener(&mut settings, Some("0.0.0.0".into()), Some(8123)).unwrap();
        assert_eq!(address, "0.0.0.0:8123".parse::<SocketAddr>().unwrap());
        // A wildcard bind is not a reachable host; the generated URL uses localhost.
        assert_eq!(settings.base_url(), "http://localhost:8123");
    }

    #[test]
    fn explicit_public_base_url_survives_listener_overrides() {
        let public = "https://search.example.org/";
        let mut settings = settings_on("127.0.0.1", 29483, Some(public));
        let address = apply_listener(&mut settings, Some("0.0.0.0".into()), Some(9000)).unwrap();
        assert_eq!(address, "0.0.0.0:9000".parse::<SocketAddr>().unwrap());
        assert_eq!(settings.server.base_url.as_deref(), Some(public));
        assert_eq!(settings.base_url(), public);
    }

    #[test]
    fn without_overrides_the_configured_listener_is_used() {
        let mut settings = settings_on("127.0.0.1", 29483, None);
        let address = apply_listener(&mut settings, None, None).unwrap();
        assert_eq!(address, "127.0.0.1:29483".parse::<SocketAddr>().unwrap());
        assert_eq!(settings.base_url(), "http://127.0.0.1:29483");
    }

    #[test]
    fn invalid_bind_address_is_reported() {
        let mut settings = settings_on("127.0.0.1", 29483, None);
        let error = apply_listener(&mut settings, Some("not an ip".into()), None).unwrap_err();
        assert!(error.contains("not an ip:29483"), "{error}");
    }
}
