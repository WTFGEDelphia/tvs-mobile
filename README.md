# tvs-mobile

**tv-mobile-source** — a self-hosted source aggregation service for TVBox /
LibreTV / LunaTV clients, written in Rust.

It pulls source lists that *you* configure, parses and de-duplicates them,
tags adult sources separately, probes liveness and speed, and serves
ready-to-use subscription URLs (plus a small admin web UI) so clients such as
LibreTV and TVBox-compatible apps (映匣 / FongMi / 影视仓 …) always get a
fresh, ranked, family-safe-by-default source list.

## Status

Early development. The `main` branch carries project documentation, the
license, and CI configuration; implementation work lands on the `dev` branch
first.

## Design principles

- **Zero default seeds.** The repository ships no source lists. Seeds are
  supplied by the deployer in local configuration only.
- **Adult sources are tagged and isolated.** Family subscriptions contain
  only sources confirmed non-adult; adult and unknown sources never leak
  into them (enforced at the type level). The adult tier is opt-in and off
  by default.
- **Online subscriptions.** One URL per client × scope
  (`family` / `adult` / `all`, plus `-fast` subsets), token-gated and
  revocable, with ETag caching.
- **Two deployment shapes.** A single binary for local use (static musl
  builds on Linux), or Docker behind your existing reverse proxy. Same
  config, same SQLite database.
- **No content hosting.** tvs-mobile aggregates public configuration
  metadata only; it does not store, proxy, or redistribute media content.

## 简介

tvs-mobile（tv-mobile-source）是自托管的影视源聚合服务：拉取部署者自备的
源清单，解析去重、成人源单独标签、测活测速，输出供 LibreTV 与 TVBox 系
客户端（映匣等）使用的在线订阅。仓库零默认种子，成人档默认关闭，家庭档
只含确认非成人的源。开发在 `dev` 分支，`main` 只放说明、许可证与 CI。

## License

MIT. See [LICENSE](LICENSE).
