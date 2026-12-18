//! tvs-mobile command line entry point.
//!
//! `once` / `export` fetch the configured seeds, aggregate them,
//! optionally probe liveness/speed, and write static subscription
//! documents ranked by probe score. `serve` lands in P3.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::ExitCode;

use serde::Deserialize;
use tvs_mobile_adapters::{
    Client, Format, Scope, SeedInput, aggregate, render_filtered, render_scored,
};
use tvs_mobile_core::AdultStatus;
use tvs_mobile_probe::{PolicyClient, Vantage};

#[derive(Debug, Deserialize)]
struct Config {
    #[serde(default)]
    adult: AdultConfig,
    #[serde(default)]
    probe: ProbeConfig,
    #[serde(default)]
    seeds: Vec<SeedConfig>,
}

#[derive(Debug, Default, Deserialize)]
struct AdultConfig {
    #[serde(default)]
    enabled: bool,
}

#[derive(Debug, Deserialize)]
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

#[derive(Debug, Deserialize)]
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
        Some("healthcheck") => {
            // Placeholder until the server lands: the process itself is up.
            // Do not wire this to a Docker HEALTHCHECK yet — it would
            // report healthy for a server that does not exist.
            println!("ok");
            ExitCode::SUCCESS
        }
        Some("once" | "export") => match run_export(&args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        },
        _ => {
            eprintln!(
                "usage: tvs-mobile [--version | healthcheck | once|export --config <file> --out <dir>]"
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
    let config_path = flag(args, "--config").unwrap_or_else(|| "config.toml".to_owned());
    let out_dir = PathBuf::from(flag(args, "--out").unwrap_or_else(|| "out".to_owned()));
    let text =
        std::fs::read_to_string(&config_path).map_err(|e| format!("read {config_path}: {e}"))?;
    let config: Config = toml::from_str(&text).map_err(|e| format!("parse {config_path}: {e}"))?;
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
            return Err(format!(
                "seed {}: subtract references unknown seed {subtract:?}",
                seed.name
            ));
        }
        // One seed failing must not abort the whole export.
        let payload = match runtime.block_on(fetch(&client, &seed.url)) {
            Ok(payload) => payload,
            Err(e) => {
                eprintln!("warning: seed {}: {e}", seed.name);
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
        eprintln!("warning: {error}");
    }
    let family = groups.iter().filter(|g| g.family().is_some()).count();
    let adult = groups.iter().filter(|g| g.adult().is_some()).count();
    let unknown = groups
        .iter()
        .filter(|g| g.effective_status() == AdultStatus::Unknown)
        .count();
    println!(
        "aggregated {} groups: {family} family, {adult} adult, {unknown} unknown (held for review)",
        groups.len()
    );

    let (scores, fast_urls) = probe_scores(&config, &client, &runtime, &groups);

    write_documents(&config, &out_dir, &groups, &scores, &fast_urls)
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

fn probe_scores(
    config: &Config,
    client: &PolicyClient,
    runtime: &tokio::runtime::Runtime,
    groups: &[tvs_mobile_core::SourceGroup],
) -> (HashMap<String, i64>, std::collections::HashSet<String>) {
    let mut scores: HashMap<String, i64> = HashMap::new();
    let mut fast_urls = std::collections::HashSet::new();
    if !config.probe.enabled {
        return (scores, fast_urls);
    }
    let vantage = Vantage(config.probe.vantage.clone());
    // Only probe groups that will actually be output: family always,
    // adult/mixed only when both adult.enabled and probe_adult are on.
    let probe_adult = config.adult.enabled && config.probe.probe_adult;
    let urls: Vec<String> = groups
        .iter()
        .filter(|g| match g.effective_status() {
            AdultStatus::NonAdult => true,
            AdultStatus::AdultOnly | AdultStatus::Mixed => probe_adult,
            AdultStatus::Unknown => false,
        })
        .flat_map(|g| g.members().iter().map(|m| m.api_url().to_owned()))
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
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
                "warning: probe {}: {}",
                result.api_url,
                result.error.as_deref().unwrap_or("unreachable")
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
    fn disabling_adult_and_probe_withdraws_fast_documents() {
        let mut config = super::Config {
            adult: super::AdultConfig { enabled: false },
            probe: super::ProbeConfig::default(),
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
