//! tvs-mobile command line entry point.
//!
//! `once` / `export` fetch the configured seeds, aggregate them,
//! optionally probe liveness/speed, and write static subscription
//! documents ranked by probe score. `serve` runs the public
//! subscription surface and the admin surface on separate listeners,
//! refreshing from the seeds on a schedule.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::ExitCode;

use serde::Deserialize;
use tvs_mobile_adapters::{
    Client, Format, Scope, SeedInput, aggregate, render_filtered, render_scored,
};
use tvs_mobile_core::{AdultStatus, SourceGroup};
use tvs_mobile_probe::{Liveness, PolicyClient, ProbeResult, SpeedTier, Vantage};
use tvs_mobile_server::{AppState, RuntimeData, ServerSettings, apply_overrides};
use tvs_mobile_store::{SeedRecord, SeedSource, Store, merge_seeds};

/// Deploy-template / meta schema version: the single version number
/// shared by the Cloudflare free-tier template. `export` writes it
/// into `meta.json` as `schema`; the Worker template hard-codes the
/// same value and fails closed on mismatch. Bump on incompatible
/// template/meta changes, in lockstep with `deploy/cloudflare/`.
pub const DEPLOY_TEMPLATE_VERSION: u32 = 1;

/// Redact URLs from a log line (`--quiet-seeds`): seed and source
/// URLs must not land in CI logs. Replaces every whitespace-delimited
/// token containing `://` with `<url>`.
fn redact_urls(line: &str) -> String {
    line.split_whitespace()
        .map(|tok| {
            // Full URLs and bare host/path forms (error messages
            // sometimes drop the scheme).
            let host = tok.split('/').next().unwrap_or(tok);
            let host = host.split(':').next().unwrap_or(host);
            let bare_host = host.contains('.')
                && host.rsplit('.').next().is_some_and(|tld| {
                    tld.len() >= 2
                        && tld.chars().all(|c| c.is_ascii_alphabetic())
                        && !matches!(
                            tld.to_ascii_lowercase().as_str(),
                            "json" | "toml" | "txt" | "m3u" | "m3u8" | "yaml" | "yml" | "md"
                        )
                });
            if tok.contains("://") || bare_host {
                "<url>"
            } else {
                tok
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn maybe_redact(quiet: bool, line: String) -> String {
    if quiet { redact_urls(&line) } else { line }
}

#[derive(Debug, Clone, Deserialize)]
struct Config {
    #[serde(default)]
    adult: AdultConfig,
    #[serde(default)]
    probe: ProbeConfig,
    #[serde(default)]
    server: ServerConfig,
    #[serde(default)]
    seeds: Vec<SeedConfig>,
}

#[derive(Debug, Clone, Deserialize)]
struct ServerConfig {
    #[serde(default = "default_public_addr")]
    public_addr: String,
    #[serde(default = "default_admin_addr")]
    admin_addr: String,
    #[serde(default = "default_data_dir")]
    data_dir: String,
    #[serde(default = "default_refresh_hours")]
    refresh_hours: f64,
    /// Public base URL for subscription links in the admin page,
    /// e.g. `https://tvs.example.com` when the public surface is on
    /// a different domain than the admin page. Empty = admin origin.
    #[serde(default)]
    public_base_url: String,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            public_addr: default_public_addr(),
            admin_addr: default_admin_addr(),
            data_dir: default_data_dir(),
            refresh_hours: default_refresh_hours(),
            public_base_url: String::new(),
        }
    }
}

fn default_public_addr() -> String {
    "127.0.0.1:8911".to_owned()
}

fn default_admin_addr() -> String {
    "127.0.0.1:8912".to_owned()
}

fn default_data_dir() -> String {
    "./data".to_owned()
}

fn default_refresh_hours() -> f64 {
    6.0
}

#[derive(Debug, Clone, Default, Deserialize)]
struct AdultConfig {
    #[serde(default)]
    enabled: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct ProbeConfig {
    #[serde(default)]
    enabled: bool,
    #[serde(default = "default_vantage")]
    vantage: String,
    #[serde(default = "default_concurrency")]
    concurrency: usize,
    /// Also probe adult/mixed groups. Requires adult.enabled too;
    /// default off so the server never fetches adult playlists by
    /// surprise.
    #[serde(default)]
    probe_adult: bool,
}

impl Default for ProbeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            vantage: default_vantage(),
            concurrency: default_concurrency(),
            probe_adult: false,
        }
    }
}

fn default_vantage() -> String {
    "local".to_owned()
}

fn default_concurrency() -> usize {
    16
}

#[derive(Debug, Clone, Deserialize)]
struct SeedConfig {
    name: String,
    url: String,
    format: String,
    /// `non_adult` | adult | mixed | unknown (default unknown)
    #[serde(default)]
    tier: Option<String>,
    #[serde(default)]
    subtract: Option<String>,
}

fn seed_record(seed: &SeedConfig) -> SeedRecord {
    SeedRecord {
        name: seed.name.clone(),
        url: seed.url.clone(),
        format: seed.format.clone(),
        tier: seed.tier.clone().unwrap_or_else(|| "unknown".to_owned()),
        subtract: seed.subtract.clone(),
        enabled: true,
    }
}

fn tier_of(seed: &str, name: Option<&str>) -> Result<AdultStatus, String> {
    match name {
        None | Some("unknown") => Ok(AdultStatus::Unknown),
        Some("non_adult") => Ok(AdultStatus::NonAdult),
        Some("adult") => Ok(AdultStatus::AdultOnly),
        Some("mixed") => Ok(AdultStatus::Mixed),
        Some(other) => Err(format!(
            "seed {seed}: unknown tier {other:?} (non_adult|adult|mixed|unknown)"
        )),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version" | "-V") => {
            println!("tvs-mobile {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("healthcheck") => match run_healthcheck(&args[1..]) {
            Ok(()) => {
                println!("ok");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("unhealthy: {e}");
                ExitCode::FAILURE
            }
        },
        Some("serve") => match run_serve(&args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        },
        Some("once" | "export") => match run_export(&args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        },
        _ => {
            eprintln!(
                "usage: tvs-mobile [--version | healthcheck [--addr <host:port> | --config <file>] | once|export --config <file> --out <dir> [--quiet-seeds] | serve --config <file>]"
            );
            ExitCode::from(2)
        }
    }
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.windows(2)
        .find(|pair| pair[0] == name)
        .map(|pair| pair[1].clone())
}

fn run_export(args: &[String]) -> Result<(), String> {
    let quiet = args.iter().any(|a| a == "--quiet-seeds");
    let config_path = flag(args, "--config").unwrap_or_else(|| "config.toml".to_owned());
    let out_dir = PathBuf::from(flag(args, "--out").unwrap_or_else(|| "out".to_owned()));
    let config = load_config(&config_path)?;
    if config.seeds.is_empty() {
        return Err("no seeds configured (the repository ships zero default seeds)".to_owned());
    }

    let client = PolicyClient::new()?;
    let runtime = tokio::runtime::Runtime::new().map_err(|e| format!("runtime: {e}"))?;

    let names: std::collections::HashSet<&str> =
        config.seeds.iter().map(|s| s.name.as_str()).collect();
    let mut inputs = Vec::new();
    for seed in &config.seeds {
        let format = Format::from_name(&seed.format)
            .ok_or_else(|| format!("seed {}: unknown format {}", seed.name, seed.format))?;
        if let Some(subtract) = &seed.subtract
            && !names.contains(subtract.as_str())
        {
            eprintln!(
                "warning: seed {}: subtract references unknown seed {subtract:?}; skipping",
                seed.name
            );
            continue;
        }
        // One seed failing must not abort the whole export.
        let payload = match runtime.block_on(fetch(&client, &seed.url)) {
            Ok(payload) => payload,
            Err(e) => {
                eprintln!(
                    "{}",
                    maybe_redact(quiet, format!("warning: seed {}: {e}", seed.name))
                );
                Vec::new()
            }
        };
        inputs.push(SeedInput {
            name: seed.name.clone(),
            format,
            tier: tier_of(&seed.name, seed.tier.as_deref())?,
            subtract: seed.subtract.clone(),
            payload,
            base_url: Some(seed.url.clone()),
        });
    }
    if inputs.iter().all(|i| i.payload.is_empty()) {
        return Err("every seed failed to fetch".to_owned());
    }

    let (groups, errors) = aggregate(&inputs);
    for error in &errors {
        if error.starts_with("note: ") {
            eprintln!("{}", maybe_redact(quiet, error.clone()));
        } else {
            eprintln!("{}", maybe_redact(quiet, format!("warning: {error}")));
        }
    }
    let family = groups.iter().filter(|g| g.family().is_some()).count();
    let adult = groups.iter().filter(|g| g.adult().is_some()).count();
    let unknown = groups
        .iter()
        .filter(|g| g.family().is_none() && g.effective_status() == AdultStatus::Unknown)
        .count();
    println!(
        "aggregated {} groups: {family} family, {adult} adult, {unknown} unknown (held for review)",
        groups.len()
    );

    let (scores, fast_urls) = probe_scores(&config, &client, &runtime, &groups, quiet);

    write_documents(&config, &out_dir, &groups, &scores, &fast_urls)?;
    write_meta(&config, &out_dir, &groups)
}
fn stale_documents(config: &Config) -> Vec<String> {
    let mut names = Vec::new();
    for client in Client::ALL {
        for scope in Scope::ALL {
            if !config.adult.enabled && scope != Scope::Family {
                names.push(format!(
                    "{}-{}.{}",
                    client.file_stem(),
                    scope.file_stem(),
                    client.extension()
                ));
                names.push(format!(
                    "{}-{}-fast.{}",
                    client.file_stem(),
                    scope.file_stem(),
                    client.extension()
                ));
            } else if !config.probe.enabled || (scope != Scope::Family && !config.probe.probe_adult)
            {
                names.push(format!(
                    "{}-{}-fast.{}",
                    client.file_stem(),
                    scope.file_stem(),
                    client.extension()
                ));
            }
        }
    }
    names
}

/// Write `meta.json` next to the documents: counts, adult gate and
/// the schema version the Cloudflare Worker checks (fail closed).
fn write_meta(
    config: &Config,
    out_dir: &std::path::Path,
    groups: &[tvs_mobile_core::SourceGroup],
) -> Result<(), String> {
    let family = groups.iter().filter(|g| g.family().is_some()).count();
    let adult = groups.iter().filter(|g| g.adult().is_some()).count();
    let unknown = groups
        .iter()
        .filter(|g| g.family().is_none() && g.effective_status() == AdultStatus::Unknown)
        .count();
    let generated_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let meta = serde_json::json!({
        "schema": DEPLOY_TEMPLATE_VERSION,
        "version": env!("CARGO_PKG_VERSION"),
        "generated_at": generated_at,
        "groups": groups.len(),
        "family": family,
        "adult": adult,
        "unknown": unknown,
        "adult_enabled": config.adult.enabled,
    });
    let file = out_dir.join("meta.json");
    std::fs::write(&file, meta.to_string())
        .map_err(|e| format!("write {}: {e}", file.display()))?;
    println!("wrote {}", file.display());
    Ok(())
}

fn write_documents(
    config: &Config,
    out_dir: &std::path::Path,
    groups: &[tvs_mobile_core::SourceGroup],
    scores: &HashMap<String, i64>,
    fast_urls: &std::collections::HashSet<String>,
) -> Result<(), String> {
    std::fs::create_dir_all(out_dir).map_err(|e| format!("create {}: {e}", out_dir.display()))?;
    // Withdraw documents a previous run may have left behind:
    // adult/all (incl. -fast) when the adult tier is off, and every
    // -fast document when probing is off.
    for name in stale_documents(config) {
        let _ = std::fs::remove_file(out_dir.join(name));
    }
    for client in Client::ALL {
        for scope in Scope::ALL {
            if !config.adult.enabled && scope != Scope::Family {
                continue;
            }
            let doc = render_scored(groups, client, scope, scores);
            let file = out_dir.join(format!(
                "{}-{}.{}",
                client.file_stem(),
                scope.file_stem(),
                client.extension()
            ));
            std::fs::write(&file, doc).map_err(|e| format!("write {}: {e}", file.display()))?;
            println!("wrote {}", file.display());
        }
    }
    if config.probe.enabled {
        // -fast subset: only sources whose headroom tier is Fast.
        for client in Client::ALL {
            for scope in Scope::ALL {
                if !config.adult.enabled && scope != Scope::Family {
                    continue;
                }
                // Adult -fast documents only exist when adult sources
                // were actually probed.
                if scope != Scope::Family && !config.probe.probe_adult {
                    continue;
                }
                let doc = render_filtered(groups, client, scope, scores, Some(fast_urls));
                let file = out_dir.join(format!(
                    "{}-{}-fast.{}",
                    client.file_stem(),
                    scope.file_stem(),
                    client.extension()
                ));
                std::fs::write(&file, doc).map_err(|e| format!("write {}: {e}", file.display()))?;
                println!("wrote {}", file.display());
            }
        }
    }
    Ok(())
}

/// URLs worth probing: only groups that will actually be output.
/// Family always; adult/mixed only when both adult.enabled and
/// `probe_adult` are on, so the server never fetches adult playlists
/// by surprise.
fn probe_target_urls(config: &Config, groups: &[SourceGroup]) -> Vec<String> {
    let probe_adult = config.adult.enabled && config.probe.probe_adult;
    groups
        .iter()
        .flat_map(|g| {
            // Family-serving members are always probed, including the
            // non-adult member of a group with unknown siblings (mixed
            // or adult siblings block family entirely); other siblings
            // are only fetched under the adult-probing opt-in.
            let family_member = |m: &tvs_mobile_core::Source| {
                g.family().is_some()
                    && m.effective_status() == tvs_mobile_core::AdultStatus::NonAdult
            };
            g.members()
                .iter()
                .filter(move |m| {
                    family_member(m)
                        || (probe_adult
                            && matches!(
                                g.effective_status(),
                                AdultStatus::AdultOnly | AdultStatus::Mixed
                            ))
                })
                .map(|m| m.api_url().to_owned())
                .collect::<Vec<_>>()
        })
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect()
}

/// Scores and `-fast` membership from probe results, adjusted by the
/// liveness state machine: suspect ranks down, unreachable drops out.
fn scores_from_results(
    results: &[ProbeResult],
    liveness: &HashMap<String, Liveness>,
) -> (HashMap<String, i64>, std::collections::HashSet<String>) {
    let mut scores = HashMap::new();
    let mut fast_urls = std::collections::HashSet::new();
    for result in results {
        let state = liveness.get(&result.api_url).copied();
        let score = match state {
            Some(Liveness::Unreachable) => -1_000_000,
            Some(Liveness::Suspect) => result.score() - 10_000,
            _ => result.score(),
        };
        if result.ok
            && result.tier() == SpeedTier::Fast
            && state != Some(Liveness::Suspect)
            && state != Some(Liveness::Unreachable)
        {
            fast_urls.insert(result.api_url.clone());
        }
        scores.insert(result.api_url.clone(), score);
    }
    (scores, fast_urls)
}

fn load_config(path: &str) -> Result<Config, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("read {path}: {e}"))?;
    let config: Config = toml::from_str(&text).map_err(|e| format!("parse {path}: {e}"))?;
    validate_config(&config)?;
    Ok(config)
}

fn validate_config(config: &Config) -> Result<(), String> {
    let hours = config.server.refresh_hours;
    // Duration::from_secs_f64 panics on inf/NaN/negative; reject at
    // load time with a readable error instead. One week is a sane cap.
    if !hours.is_finite() || hours <= 0.0 || hours > 24.0 * 7.0 {
        return Err(format!(
            "server.refresh_hours must be finite, positive, and at most 168 (got {hours})"
        ));
    }
    // A mistyped public_base_url would silently generate broken
    // subscription links in the admin page; fail at startup instead.
    let base = config.server.public_base_url.trim();
    if !(base.is_empty() || base.starts_with("https://") || base.starts_with("http://")) {
        return Err(format!(
            "server.public_base_url must start with http:// or https:// (got {base:?})"
        ));
    }
    Ok(())
}

/// Map a wildcard bind address to loopback for probing: 0.0.0.0 / ::
/// are not connect targets everywhere (Linux happens to route them to
/// loopback), so healthcheck connects to `127.0.0.1` / `::1` instead.
fn probe_addr(mut socket: std::net::SocketAddr) -> std::net::SocketAddr {
    if socket.ip().is_unspecified() {
        socket.set_ip(match socket {
            std::net::SocketAddr::V4(_) => std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            std::net::SocketAddr::V6(_) => std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
        });
    }
    socket
}

fn run_healthcheck(args: &[String]) -> Result<(), String> {
    use std::io::{Read, Write};
    let addr = match flag(args, "--addr") {
        Some(addr) => addr,
        None => match flag(args, "--config") {
            Some(path) => load_config(&path)?.server.public_addr,
            None => default_public_addr(),
        },
    };
    let socket: std::net::SocketAddr = probe_addr(
        addr.parse()
            .map_err(|e| format!("bad --addr {addr}: {e}"))?,
    );
    let mut stream =
        std::net::TcpStream::connect_timeout(&socket, std::time::Duration::from_secs(2))
            .map_err(|e| format!("connect {addr}: {e}"))?;
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .map_err(|e| format!("timeout setup: {e}"))?;
    stream
        .write_all(b"GET /healthz HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .map_err(|e| format!("write: {e}"))?;
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .map_err(|e| format!("read: {e}"))?;
    if response.starts_with("HTTP/1.1 200") || response.starts_with("HTTP/1.0 200") {
        Ok(())
    } else {
        Err(format!(
            "unexpected response: {}",
            response.lines().next().unwrap_or("(empty)")
        ))
    }
}

fn run_serve(args: &[String]) -> Result<(), String> {
    let config_path = flag(args, "--config").unwrap_or_else(|| "config.toml".to_owned());
    let config = load_config(&config_path)?;
    let data_dir = PathBuf::from(&config.server.data_dir);
    std::fs::create_dir_all(&data_dir)
        .map_err(|e| format!("create {}: {e}", data_dir.display()))?;
    let store = std::sync::Arc::new(Store::open(&data_dir.join("tvs-mobile.db"))?);

    // Admin token: env wins; otherwise a generated token whose hash is
    // persisted and whose plaintext prints exactly once, on first run.
    let admin_hash = if let Ok(token) = std::env::var("TVS_ADMIN_TOKEN") {
        if token.is_empty() {
            return Err("TVS_ADMIN_TOKEN is set but empty".to_owned());
        }
        let hash = tvs_mobile_store::sha256_hex(token.as_bytes());
        store.meta_set("admin_token_hash", &hash)?;
        hash
    } else if let Some(hash) = store.meta_get("admin_token_hash")? {
        hash
    } else {
        let token = format!("tvs_admin_{}", tvs_mobile_store::random_hex(24)?);
        let hash = tvs_mobile_store::sha256_hex(token.as_bytes());
        store.meta_set("admin_token_hash", &hash)?;
        println!("admin token (shown once, store it now): {token}");
        hash
    };

    let state = AppState::new(
        store.clone(),
        ServerSettings {
            adult_enabled: config.adult.enabled,
            probe_enabled: config.probe.enabled,
            probe_adult: config.probe.probe_adult,
            vantage: config.probe.vantage.clone(),
            public_base_url: config
                .server
                .public_base_url
                .trim_end_matches('/')
                .to_owned(),
            config_seeds: config.seeds.iter().map(seed_record).collect(),
        },
        admin_hash,
    );

    // Serve the persisted snapshot immediately; the first refresh
    // replaces it when it lands.
    if let Some((groups, saved_at)) = store.load_snapshot()? {
        let groups = apply_overrides(groups, &store.overrides()?);
        let results = store.probe_results(&config.probe.vantage)?;
        let liveness = store.liveness_map(&config.probe.vantage)?;
        let (scores, fast_urls) = scores_from_results(&results, &liveness);
        println!("loaded snapshot: {} groups from {saved_at}", groups.len());
        state.set_data(RuntimeData {
            groups,
            scores,
            fast_urls,
            snapshot_at: Some(saved_at),
            last_refresh_at: None,
            last_error: None,
        });
    }

    let client = PolicyClient::new()?;
    {
        let config = config.clone();
        let store = store.clone();
        let weak = std::sync::Arc::downgrade(&state);
        state.set_refresh_fn(std::sync::Arc::new(move || {
            let config = config.clone();
            let client = client.clone();
            let store = store.clone();
            let weak = weak.clone();
            Box::pin(async move {
                let state = weak.upgrade().ok_or_else(|| "server gone".to_owned())?;
                do_refresh(&config, &client, &store, &state).await
            })
        }));
    }

    let runtime = tokio::runtime::Runtime::new().map_err(|e| format!("runtime: {e}"))?;
    runtime.block_on(serve_listeners(config, state))
}

async fn serve_listeners(config: Config, state: std::sync::Arc<AppState>) -> Result<(), String> {
    let public = tokio::net::TcpListener::bind(&config.server.public_addr)
        .await
        .map_err(|e| format!("bind {}: {e}", config.server.public_addr))?;
    let admin = tokio::net::TcpListener::bind(&config.server.admin_addr)
        .await
        .map_err(|e| format!("bind {}: {e}", config.server.admin_addr))?;
    println!("public surface on http://{}", config.server.public_addr);
    println!("admin surface on http://{}/admin", config.server.admin_addr);

    if let Err(e) = state.trigger_refresh() {
        eprintln!("warning: initial refresh: {e}");
    }
    let period =
        std::time::Duration::from_secs_f64((config.server.refresh_hours * 3600.0).max(60.0));
    let periodic = {
        let state = state.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(period);
            ticker.tick().await; // initial refresh already triggered
            loop {
                ticker.tick().await;
                if let Err(e) = state.trigger_refresh() {
                    eprintln!("warning: scheduled refresh skipped: {e}");
                }
            }
        })
    };

    let public_server = axum::serve(public, tvs_mobile_server::public_router(state.clone()))
        .with_graceful_shutdown(shutdown_signal());
    let admin_server = axum::serve(
        admin,
        tvs_mobile_server::admin_router(state)
            .into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal());
    let (public_result, admin_result) = tokio::join!(public_server, admin_server);
    periodic.abort();
    public_result.map_err(|e| format!("public server: {e}"))?;
    admin_result.map_err(|e| format!("admin server: {e}"))?;
    println!("shutting down");
    Ok(())
}

/// Ctrl-C everywhere, plus SIGTERM on Unix: `docker stop` sends
/// SIGTERM, and as PID 1 the process has no default handler, so
/// without this every container stop waits out the kill timeout.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
}

/// One refresh cycle: fetch seeds, aggregate, apply overrides, probe,
/// persist snapshot/probe/liveness, swap serving data. A total seed
/// failure keeps the previous snapshot serving.
async fn do_refresh(
    config: &Config,
    client: &PolicyClient,
    store: &Store,
    state: &AppState,
) -> Result<String, String> {
    // Config seeds merged with admin-managed DB seeds; DB wins on
    // name clash so the admin UI can retarget a config seed.
    let config_seeds: Vec<SeedRecord> = config.seeds.iter().map(seed_record).collect();
    let db_seeds = store.list_seeds()?;
    for (seed, source) in merge_seeds(&config_seeds, &db_seeds) {
        if source == SeedSource::Db && config_seeds.iter().any(|c| c.name == seed.name) {
            eprintln!("seed {}: DB entry overrides config seed", seed.name);
        }
    }
    let seeds: Vec<SeedRecord> = merge_seeds(&config_seeds, &db_seeds)
        .into_iter()
        .map(|(seed, _)| seed)
        .filter(|seed| seed.enabled)
        .collect();
    if seeds.is_empty() {
        return Err("no seeds configured (the repository ships zero default seeds)".to_owned());
    }
    let names: std::collections::HashSet<&str> = seeds.iter().map(|s| s.name.as_str()).collect();
    let mut inputs = Vec::new();
    for seed in &seeds {
        let format = Format::from_name(&seed.format)
            .ok_or_else(|| format!("seed {}: unknown format {}", seed.name, seed.format))?;
        if let Some(subtract) = &seed.subtract
            && !names.contains(subtract.as_str())
        {
            // Deleted/disabled reference: skip this seed, never abort
            // the whole refresh and freeze the old snapshot.
            eprintln!(
                "warning: seed {}: subtract references unknown seed {subtract:?}; skipping",
                seed.name
            );
            continue;
        }
        let payload = match fetch(client, &seed.url).await {
            Ok(payload) => payload,
            Err(e) => {
                eprintln!(
                    "{}",
                    maybe_redact(false, format!("warning: seed {}: {e}", seed.name))
                );
                Vec::new()
            }
        };
        inputs.push(SeedInput {
            name: seed.name.clone(),
            format,
            tier: tier_of(&seed.name, Some(seed.tier.as_str()))?,
            subtract: seed.subtract.clone(),
            payload,
            base_url: Some(seed.url.clone()),
        });
    }
    if inputs.iter().all(|i| i.payload.is_empty()) {
        return Err("every seed failed to fetch; keeping previous snapshot".to_owned());
    }
    let (groups, errors) = aggregate(&inputs);
    for error in &errors {
        if error.starts_with("note: ") {
            eprintln!("{error}");
        } else {
            eprintln!("warning: {error}");
        }
    }
    let groups = apply_overrides(groups, &store.overrides()?);

    let now = tvs_mobile_store::now_unix();
    let (scores, fast_urls, probe_detail) = if config.probe.enabled {
        let vantage = Vantage(config.probe.vantage.clone());
        let urls = probe_target_urls(config, &groups);
        let results = probe_all(client, urls, &vantage, config.probe.concurrency.max(1)).await;
        let mut liveness = HashMap::new();
        for result in &results {
            liveness.insert(result.api_url.clone(), store.record_probe(result, now)?);
        }
        let ok = results.iter().filter(|r| r.ok).count();
        let detail = format!(", probe {ok}/{} reachable", results.len());
        let (scores, fast) = scores_from_results(&results, &liveness);
        (scores, fast, detail)
    } else {
        (
            HashMap::new(),
            std::collections::HashSet::new(),
            String::new(),
        )
    };

    // commit_refresh re-reads overrides under the override lock, so a
    // ruling made while probing survives this refresh.
    let groups = state.commit_refresh(groups, scores, fast_urls, now)?;
    let family = groups.iter().filter(|g| g.family().is_some()).count();
    let adult = groups.iter().filter(|g| g.adult().is_some()).count();
    let mixed = groups
        .iter()
        .filter(|g| g.family().is_none() && g.effective_status() == AdultStatus::Mixed)
        .count();
    let unknown = groups
        .iter()
        .filter(|g| g.family().is_none() && g.effective_status() == AdultStatus::Unknown)
        .count();
    let detail = format!(
        "{} groups ({family} family, {adult} adult, {mixed} mixed, {unknown} unknown){probe_detail}",
        groups.len()
    );
    println!("refresh: {detail}");
    Ok(detail)
}

fn probe_scores(
    config: &Config,
    client: &PolicyClient,
    runtime: &tokio::runtime::Runtime,
    groups: &[tvs_mobile_core::SourceGroup],
    quiet: bool,
) -> (HashMap<String, i64>, std::collections::HashSet<String>) {
    let mut scores: HashMap<String, i64> = HashMap::new();
    let mut fast_urls = std::collections::HashSet::new();
    if !config.probe.enabled {
        return (scores, fast_urls);
    }
    let vantage = Vantage(config.probe.vantage.clone());
    let urls = probe_target_urls(config, groups);
    println!("probing {} sources from vantage {}", urls.len(), vantage.0);
    let results = runtime.block_on(probe_all(
        client,
        urls,
        &vantage,
        config.probe.concurrency.max(1),
    ));
    let ok = results.iter().filter(|r| r.ok).count();
    println!("probe: {ok}/{} reachable", results.len());
    for result in results {
        if !result.ok {
            eprintln!(
                "{}",
                maybe_redact(
                    quiet,
                    format!(
                        "warning: probe {}: {}",
                        result.api_url,
                        result.error.as_deref().unwrap_or("unreachable")
                    )
                )
            );
        }
        if result.tier() == tvs_mobile_probe::SpeedTier::Fast {
            fast_urls.insert(result.api_url.clone());
        }
        scores.insert(result.api_url.clone(), result.score());
    }
    (scores, fast_urls)
}

/// Fetch a seed payload. `http(s)://` URLs go through the policy
/// client (SSRF layers included); anything else is a local file path.
async fn fetch(client: &PolicyClient, url: &str) -> Result<Vec<u8>, String> {
    if let Some(path) = url.strip_prefix("file://") {
        return std::fs::read(path).map_err(|e| format!("read {path}: {e}"));
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return std::fs::read(url).map_err(|e| format!("read {url}: {e}"));
    }
    client.get_bytes(url, 8 * 1024 * 1024).await
}

async fn probe_all(
    client: &PolicyClient,
    urls: Vec<String>,
    vantage: &Vantage,
    concurrency: usize,
) -> Vec<tvs_mobile_probe::ProbeResult> {
    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(concurrency));
    let host_limits: std::sync::Arc<
        std::sync::Mutex<HashMap<String, std::sync::Arc<tokio::sync::Semaphore>>>,
    > = std::sync::Arc::default();
    let mut handles = Vec::new();
    for url in urls {
        let client = client.clone();
        let vantage = vantage.clone();
        let semaphore = semaphore.clone();
        let host = url::Url::parse(&url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned))
            .unwrap_or_default();
        let host_semaphore = host_limits
            .lock()
            .expect("host limits")
            .entry(host)
            .or_insert_with(|| std::sync::Arc::new(tokio::sync::Semaphore::new(2)))
            .clone();
        handles.push(tokio::spawn(async move {
            // Host permit first: queued hot-host tasks must not hold
            // global slots while waiting.
            let _host_permit = host_semaphore.acquire().await.expect("semaphore open");
            let _permit = semaphore.acquire().await.expect("semaphore open");
            client.probe_source(&url, &vantage).await
        }));
    }
    let mut results = Vec::new();
    for handle in handles {
        if let Ok(result) = handle.await {
            results.push(result);
        }
    }
    results
}

#[cfg(test)]
mod tests {
    #[test]
    fn healthcheck_wildcard_binds_probe_loopback() {
        let v4: std::net::SocketAddr = "0.0.0.0:8911".parse().unwrap();
        assert_eq!(super::probe_addr(v4).to_string(), "127.0.0.1:8911");
        let v6: std::net::SocketAddr = "[::]:8911".parse().unwrap();
        assert_eq!(super::probe_addr(v6).to_string(), "[::1]:8911");
        let specific: std::net::SocketAddr = "192.0.2.1:8911".parse().unwrap();
        assert_eq!(super::probe_addr(specific), specific);
    }

    #[test]
    fn disabling_adult_and_probe_withdraws_fast_documents() {
        let mut config = super::Config {
            adult: super::AdultConfig { enabled: false },
            probe: super::ProbeConfig::default(),
            server: super::ServerConfig::default(),
            seeds: Vec::new(),
        };
        let stale = super::stale_documents(&config);
        assert!(stale.iter().any(|n| n == "tvbox-adult-fast.json"));
        assert!(stale.iter().any(|n| n == "libretv-all-fast.json"));
        assert!(stale.iter().any(|n| n == "tvbox-family-fast.json"));
        assert!(!stale.iter().any(|n| n == "tvbox-family.json"));
        config.adult.enabled = true;
        config.probe.enabled = true;
        // probe_adult off: adult -fast documents are stale.
        let stale = super::stale_documents(&config);
        assert!(stale.iter().any(|n| n == "tvbox-adult-fast.json"));
        assert!(!stale.iter().any(|n| n == "tvbox-family-fast.json"));
        config.probe.probe_adult = true;
        assert_eq!(super::stale_documents(&config).len(), 0);
    }

    #[test]
    fn refresh_hours_must_be_finite_and_sane() {
        let mut config = super::Config {
            adult: super::AdultConfig::default(),
            probe: super::ProbeConfig::default(),
            server: super::ServerConfig::default(),
            seeds: Vec::new(),
        };
        assert!(super::validate_config(&config).is_ok());
        for bad in [f64::INFINITY, f64::NAN, 0.0, -1.0, 24.0 * 8.0] {
            config.server.refresh_hours = bad;
            assert!(super::validate_config(&config).is_err(), "{bad}");
        }
        config.server.refresh_hours = 6.0;
        for bad in [
            "tvs.example.com",
            "ftp://tvs.example.com",
            "//tvs.example.com",
        ] {
            config.server.public_base_url = bad.to_owned();
            assert!(super::validate_config(&config).is_err(), "{bad}");
        }
        config.server.public_base_url = "https://tvs.example.com".to_owned();
        assert!(super::validate_config(&config).is_ok());
    }

    /// Live-network smoke test through the full policy client.
    /// Ignored by default; run with `cargo test -- --ignored`.
    /// Sandboxed DNS may return fake IPs and fail the resolver policy;
    /// run on a normal network or point `TVS_SMOKE_URL` at a real seed.
    #[test]
    #[ignore = "live network"]
    fn https_seed_fetch_smoke() {
        let client = super::PolicyClient::new().expect("client");
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let url =
            std::env::var("TVS_SMOKE_URL").unwrap_or_else(|_| "https://example.com/".to_owned());
        let body = runtime
            .block_on(super::fetch(&client, &url))
            .expect("https fetch works");
        assert_ne!(body.len(), 0);
    }
}

#[cfg(test)]
mod redact_tests {
    use super::{maybe_redact, redact_urls};

    #[test]
    fn redact_urls_hides_seed_and_source_urls() {
        assert_eq!(
            redact_urls("warning: seed x: fetch https://example.com/a.json: HTTP 404"),
            "warning: seed x: fetch <url> HTTP 404"
        );
        assert_eq!(
            redact_urls("note: parsed 0 sources"),
            "note: parsed 0 sources"
        );
        assert_eq!(maybe_redact(false, "https://a.b/c".into()), "https://a.b/c");
        assert_eq!(
            redact_urls("warning: seed x: connect example.com/secret.json failed"),
            "warning: seed x: connect <url> failed"
        );
        assert_eq!(
            redact_urls("connect example.com:8443/secret failed example.org down"),
            "connect <url> failed <url> down"
        );
        assert_eq!(
            redact_urls("read config.toml and seed.json failed"),
            "read config.toml and seed.json failed"
        );
        assert_eq!(
            redact_urls("version v0.1.6 took 1.5s done."),
            "version v0.1.6 took 1.5s done."
        );
    }
}
