# tvs-mobile

**tv-mobile-source** — a self-hosted source aggregation service for TVBox /
LibreTV / LunaTV / PandaTv (DRPY) clients, written in Rust.

It pulls source lists that *you* configure, parses and de-duplicates them,
tags adult sources separately, probes liveness and speed, and serves
ready-to-use subscription URLs (plus a small admin web UI) so clients such as
LibreTV and TVBox-compatible apps (映匣 / FongMi / 影视仓 …) always get a
fresh, ranked, family-safe-by-default source list.

Latest release: see [Releases](https://github.com/WTFGEDelphia/tvs-mobile/releases)
— five-platform binaries and a multi-arch Docker image
(`ghcr.io/wtfgedelphia/tvs-mobile`). Pin a version tag for deployment.

## Design principles

- **Zero default seeds.** The repository ships no source lists. Seeds are
  supplied by the deployer in local configuration only, and a real
  `config.toml` must never be committed.
- **Adult sources are tagged and isolated.** Family subscriptions contain
  only sources confirmed non-adult; adult and unknown sources never leak
  into them (enforced at the type level). The adult tier is opt-in and off
  by default, and adult sources are never probed unless explicitly enabled.
  Mirror variants are grouped by host: a group enters the family tier only
  if it has a confirmed non-adult member and no adult-only or mixed
  sibling (same host usually means the same catalogue, so a mixed sibling
  is evidence about the site); `Unknown` siblings (missing evidence) do
  not block the group.
- **Online subscriptions.** One URL per client × scope
  (`family` / `adult` / `all`, plus `-fast` subsets when probing is on),
  token-gated per scope and revocable, with ETag caching. Clients:
  `libretv`, `tvbox`, `lunatv`, `plain`, and `drpy` (DRPY combined
  config with embedded per-site scripts, packaged for PandaTv desktop /
  iOS remote import; Android clients keep using `tvbox`).
- **Two deployment shapes.** A single binary for local use (static musl
  builds on Linux), or Docker behind your existing reverse proxy. Same
  config, same SQLite database.
- **No content hosting.** tvs-mobile aggregates public configuration
  metadata only; it does not store, proxy, or redistribute media content.

## Quick start

### Binary

Download a package or the installer for your platform from the
[latest release](https://github.com/WTFGEDelphia/tvs-mobile/releases/latest),
then:

```bash
cp config/config.example.toml config.toml   # fill in your own seeds
tvs-mobile serve --config config.toml
```

The public subscription surface listens on `127.0.0.1:8911` and the admin
UI on `127.0.0.1:8912` (`/admin`) by default. On first run an admin token
is generated and printed once (or set `TVS_ADMIN_TOKEN`); use the admin UI
to issue per-scope subscription tokens and copy the URLs into your client.
TVBox subscription URLs come with a 映匣 `yingxia://import` deep-link button.

One-shot static export without the server:

```bash
tvs-mobile once --config config.toml --out ./out
```

### Docker

In the container config, bind `public_addr` / `admin_addr` to `0.0.0.0`
and set `data_dir = "/data"` (the default `./data` only lands on the
volume by working-directory accident), and publish on host loopback
only:

```bash
docker run -d --name tvs-mobile --read-only --tmpfs /tmp \
  -p 127.0.0.1:8911:8911 -p 127.0.0.1:8912:8912 \
  -v ./config.toml:/config.toml:ro \
  -v tvs-data:/data \
  ghcr.io/wtfgedelphia/tvs-mobile:0.1.7
```

Pin a version tag (or digest) for deployment rather than `latest`. Keep
the admin listener on loopback and reach it through an SSH tunnel; only
the public surface goes behind your reverse proxy. Subscription tokens
live in the URL path, so disable or redact access logging for `/s/*` at
the proxy — see [docs/serve.md](docs/serve.md) for a Caddy example.

## Configuration

See [`config/config.example.toml`](config/config.example.toml): server
addresses and refresh interval, the opt-in adult tier, probing
(liveness/speed, per-vantage results), and your seeds
(`libretv` / `lunatv` / `tvbox` / `plain` formats, with tier-difference
adult tagging via `subtract`).

Seed tiers are trust declarations: marking a seed `non_adult` asserts
every source in it is family-safe, and that confirmation wins over a
`mixed`/`unknown` listing of the same endpoint from another seed
(explicit per-source adult marks still win over everything). Only
declare `non_adult` for seeds you actually trust; the refresh log
counts how many mixed/unknown entries a family-tier seed confirmed.

## Development

Daily development happens on the `dev` branch; after each release `dev`
is squash-promoted to `main`, so `main` always carries the latest
released code. Releases are cut with release-plz + dist (binaries) and a
multi-arch GHCR image — see [docs/release.md](docs/release.md).

## 简介

tvs-mobile（tv-mobile-source）是自托管的影视源聚合服务：拉取部署者自备的
源清单，解析去重、成人源单独标签、测活测速，输出供 LibreTV 与 TVBox 系
客户端（映匣等）使用的在线订阅。仓库零默认种子，成人档默认关闭，家庭档
只含确认非成人的源。最新版见 [Releases](https://github.com/WTFGEDelphia/tvs-mobile/releases)，提供五平台二进制与多架构 Docker 镜像
`ghcr.io/wtfgedelphia/tvs-mobile:0.1.7`；日常开发在 `dev` 分支，每次发版后
squash 晋升到 `main`。快速上手见上文 Quick start，部署细节见
[docs/serve.md](docs/serve.md)。

## Cloudflare free tier

A zero-cost deployment form (GitHub Actions computes, Cloudflare
Workers/KV/D1 free tier distributes) lives in `deploy/cloudflare/`;
see [docs/cloudflare-free.md](docs/cloudflare-free.md).

## Acknowledgements

tvs-mobile ships with zero default seeds; deployers supply their own.
The following open-source projects publish source lists in formats
tvs-mobile is compatible with (LibreTV / LunaTV / TVBox) — thanks to
their maintainers for keeping the lists updated:

- [hafrey1/LunaTV-config](https://github.com/hafrey1/LunaTV-config) — LunaTV source lists
- [smallmain/moontv-aggr-config](https://github.com/smallmain/moontv-aggr-config) — aggregated LunaTV source lists
- [DaLongZhuaZi/moontv-config](https://github.com/DaLongZhuaZi/moontv-config) — merged LunaTV config
- [heardic/MoonTV-config](https://github.com/heardic/MoonTV-config) — LunaTV config
- [shijianus/moontv-source](https://github.com/shijianus/moontv-source) — LunaTV source list
- [looomix/TVbox-Configs](https://github.com/looomix/TVbox-Configs) — weekly-probed source lists
- [erxuw196/libretv-sources](https://github.com/erxuw196/libretv-sources) — auto-updated LibreTV source list
- [haojun19980728-prog/libretv-source-list](https://github.com/haojun19980728-prog/libretv-source-list) — LibreTV source list
- [rss1126/libretv-sources](https://github.com/rss1126/libretv-sources) — LibreTV source list
- [ljfbin2/tv-sources](https://github.com/ljfbin2/tv-sources) — LibreTV / LunaTV source lists
- [TVboxorg/TVbox](https://github.com/TVboxorg/TVbox) — TVBox site collection

Listing here is compatibility acknowledgement, not bundling: no source
list is included in this repository or its releases.

## License

MIT. See [LICENSE](LICENSE).
