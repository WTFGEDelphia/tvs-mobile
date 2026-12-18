//! tvs-mobile command line entry point.
//!
//! `once` / `export` fetch the configured seeds, aggregate them and write
//! static subscription documents. `serve` lands in P3; probing in P2.

use std::io::Read as _;
use std::net::ToSocketAddrs as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use serde::Deserialize;
use tvs_mobile_adapters::{Client, Format, Scope, SeedInput, aggregate, render};
use tvs_mobile_core::{AdultStatus, net::is_globally_routable};

#[derive(Debug, Deserialize)]
struct Config {
    #[serde(default)]
    adult: AdultConfig,
    #[serde(default)]
    seeds: Vec<SeedConfig>,
}

#[derive(Debug, Default, Deserialize)]
struct AdultConfig {
    #[serde(default)]
    enabled: bool,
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

fn tier_of(name: Option<&str>) -> AdultStatus {
    match name {
        Some("non_adult") => AdultStatus::NonAdult,
        Some("adult") => AdultStatus::AdultOnly,
        Some("mixed") => AdultStatus::Mixed,
        _ => AdultStatus::Unknown,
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

    // ring is the only TLS crypto provider; aws-lc must never enter the
    // tree. rustls deprecates ring for lacking post-quantum algorithms,
    // which this service does not need.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    let mut inputs = Vec::new();
    for seed in &config.seeds {
        let format = Format::from_name(&seed.format)
            .ok_or_else(|| format!("seed {}: unknown format {}", seed.name, seed.format))?;
        let payload = fetch(&seed.url).map_err(|e| format!("seed {}: {e}", seed.name))?;
        inputs.push(SeedInput {
            name: seed.name.clone(),
            format,
            tier: tier_of(seed.tier.as_deref()),
            subtract: seed.subtract.clone(),
            payload,
        });
    }

    let (groups, errors) = aggregate(&inputs);
    for error in &errors {
        eprintln!("warning: {error}");
    }
    let family = groups.iter().filter(|g| g.family_pick().is_some()).count();
    let adult = groups.iter().filter(|g| g.adult_pick().is_some()).count();
    let unknown = groups
        .iter()
        .filter(|g| g.effective_status() == AdultStatus::Unknown)
        .count();
    println!(
        "aggregated {} groups: {family} family, {adult} adult, {unknown} unknown (held for review)",
        groups.len()
    );

    std::fs::create_dir_all(&out_dir).map_err(|e| format!("create {}: {e}", out_dir.display()))?;
    for client in Client::ALL {
        for scope in Scope::ALL {
            if !config.adult.enabled && scope != Scope::Family {
                continue;
            }
            let doc = render(&groups, client, scope);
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
    Ok(())
}

/// Fetch a seed payload. `http(s)://` URLs go through the SSRF address
/// check; anything else is treated as a local file path (useful for
/// tests and hand-maintained lists).
fn fetch(url: &str) -> Result<Vec<u8>, String> {
    if let Some(path) = url.strip_prefix("file://") {
        return std::fs::read(path).map_err(|e| format!("read {path}: {e}"));
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return std::fs::read(url).map_err(|e| format!("read {url}: {e}"));
    }
    check_url_host(url)?;
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(30)))
        .max_redirects(5)
        .build()
        .new_agent();
    let mut response = agent
        .get(url)
        .header("User-Agent", "tvs-mobile/0.1")
        .call()
        .map_err(|e| format!("fetch {url}: {e}"))?;
    let mut body = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take(tvs_mobile_adapters::unpack::MAX_PAYLOAD as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|e| format!("read {url}: {e}"))?;
    if body.len() > tvs_mobile_adapters::unpack::MAX_PAYLOAD {
        return Err(format!("{url}: payload too large"));
    }
    Ok(body)
}

/// URL-layer SSRF check: IP literals and every resolved address must be
/// globally routable. The resolver-layer pinning that closes the
/// remaining TOCTOU window arrives with the probe engine in P2; seed
/// URLs are deployer-configured, not attacker-controlled.
fn check_url_host(url: &str) -> Result<(), String> {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split('/').next().unwrap_or(rest);
    if authority.contains('@') {
        return Err(format!("{url}: userinfo not allowed"));
    }
    let (host, port) = split_host_port(authority, url.starts_with("https://"));
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        if !is_globally_routable(ip) {
            return Err(format!("{url}: non-global IP literal"));
        }
        return Ok(());
    }
    let addrs: Vec<_> = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| format!("resolve {host}: {e}"))?
        .collect();
    if addrs.is_empty() || addrs.iter().any(|a| !is_globally_routable(a.ip())) {
        return Err(format!("{url}: resolves to a non-global address"));
    }
    Ok(())
}

fn split_host_port(authority: &str, https: bool) -> (String, u16) {
    let default_port = if https { 443 } else { 80 };
    if let Some(rest) = authority.strip_prefix('[')
        && let Some((host, tail)) = rest.split_once(']')
    {
        let port = tail
            .strip_prefix(':')
            .and_then(|p| p.parse().ok())
            .unwrap_or(default_port);
        return (host.to_owned(), port);
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => {
            (host.to_owned(), port.parse().unwrap_or(default_port))
        }
        _ => (authority.to_owned(), default_port),
    }
}
