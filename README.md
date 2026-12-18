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
- **Two deployment shapes.** A single static binary for local use, or Docker
  behind your existing reverse proxy. Same config, same SQLite database.
- **No content hosting.** tvs-mobile aggregates public configuration
  metadata only; it does not store, proxy, or redistribute media content.

## License

MIT. See [LICENSE](LICENSE).
