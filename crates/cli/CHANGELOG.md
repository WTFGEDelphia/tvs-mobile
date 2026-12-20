# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.7](https://github.com/WTFGEDelphia/tvs-mobile/compare/v0.1.6...v0.1.7) - 2026-12-20

### Fixed

- *(cli)* keep filenames in quiet-seeds logs; docs: readme pin 0.1.7
- *(cli)* redact bare host:port and domain in quiet-seeds logs

## [0.1.6](https://github.com/WTFGEDelphia/tvs-mobile/compare/v0.1.5...v0.1.6) - 2026-12-20

### Added

- *(cli)* export --quiet-seeds log redaction, meta.json, deploy template version
- Cloudflare free-tier deployment form (`deploy/cloudflare/`): GitHub Actions refresh, Workers KV distribution, D1 token store; see `docs/cloudflare-free.md`

### Fixed

- *(deploy)* guide copy steps, rate-limit text, narrow redaction
- *(deploy)* csp path, admin rate limit, kv key encoding, guide sync


## [0.1.5](https://github.com/WTFGEDelphia/tvs-mobile/compare/v0.1.4...v0.1.5) - 2026-12-19

### Fixed

- *(core)* family grouping tightened: mixed siblings block the whole group again, unknown siblings still allowed

### Other

- *(adapters)* libretv render emits the official `url` field alongside `api` (shipped in 0.1.4, noted here)

## [0.1.4](https://github.com/WTFGEDelphia/tvs-mobile/compare/v0.1.3...v0.1.4) - 2026-12-19

### Added

- admin UI redesign: theme auto/light/dark, stat cards, source search/filter, copy buttons
- *(core)* family tier picks non_adult members, adult sibling still blocks group

### Fixed

- *(server)* CSP nonce for admin page, relax seed delete guard with config fallback
- *(server)* CSP nonce generation failure is a 500, not a static fallback
- subtract reference guard, public_base_url validation, trust-declaration audit

### Other

- changelog_include library crates, backfill 0.1.2/0.1.3 notes

## [0.1.3](https://github.com/WTFGEDelphia/tvs-mobile/compare/v0.1.2...v0.1.3) - 2026-12-18

### Fixed

- refresh log reports adult/mixed/unknown group counts
- mixed seeds must not poison family sources, explicit mark wins

## [0.1.2](https://github.com/WTFGEDelphia/tvs-mobile/compare/v0.1.1...v0.1.2) - 2026-12-18

### Added

- admin seed management (DB seeds merged with config)
- server.public_base_url for subscription links on split domains

### Fixed

- doc markdown for public_base_url example
- parsers read url/is_adult fields, warn on zero sources

## [0.1.1](https://github.com/WTFGEDelphia/tvs-mobile/compare/v0.1.0...v0.1.1) - 2026-12-18

### Fixed

- healthcheck probes loopback for wildcard binds, explicit container data_dir

### Other

- healthcheck wildcard-to-loopback mapping, container data_dir note

## [0.1.0](https://github.com/WTFGEDelphia/tvs-mobile/releases/tag/v0.1.0) - 2026-12-18

### Added

- *(p4)* dist config, release-plz single-tag, Dockerfile
- *(p3)* store, server and cli serve
- *(p2)* probe crate, policy client, scored ranking
- *(p1)* format adapters, adult tagging, once/export static subscriptions
- workspace skeleton with core model and SSRF address policy

### Fixed

- *(p3)* override-safe refresh landing, panic guard, SIGTERM, auth ordering
- *(p2)* withdraw adult fast docs when probe_adult off, content-length bitrate
- *(p2)* fast subset membership, stale withdrawal, bandwidth estimate
- *(p2)* probe_adult gate, real throughput, dead exclusion, fast subset
- *(p1)* byte-wise hex_decode, mixed client filter, Url::parse host check
- *(p1)* byte-wise AES, client-filtered picks, url join, proptest
- *(p1)* webpki roots, real FongMi AES, detail passthrough, review round
- *(core)* group-level adult isolation, private Source fields, IANA table gaps

### Other

- workspace crates are not published to crates.io
- *(cli)* extract write_documents, fix fast subset filtering
- *(cli)* extract probe_scores
- *(core)* decouple isolation from variant ranking, review fixes
