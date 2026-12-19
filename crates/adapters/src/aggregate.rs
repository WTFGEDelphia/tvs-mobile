//! Adult tagging, de-duplication and mirror grouping.
//!
//! Tagging: explicit upstream mark and tier-difference classify
//! `AdultOnly`; otherwise the seed tier stands (`Unknown` means missing
//! evidence and stays queued for review).
//! > A seed may declare `subtract`: sources present in this seed but absent
//! > from the subtracted seed are the adult set (the hafrey1
//! > jingjian − jin18 pattern), computed fresh on every pull.

use std::collections::{HashMap, HashSet};

use tvs_mobile_core::{AdultStatus, Source, SourceGroup};

use crate::parse::{Format, parse_detailed};
use crate::unpack::unpack;

/// One configured seed with its fetched payload.
#[derive(Debug, Clone)]
pub struct SeedInput {
    /// Seed name from configuration (referenced by `subtract`).
    pub name: String,
    /// Payload format.
    pub format: Format,
    /// Tier the deployer assigns this seed as a whole.
    pub tier: AdultStatus,
    /// Name of another seed to diff against: sources only in this seed
    /// are classified `AdultOnly`, the rest keep this seed's tier.
    pub subtract: Option<String>,
    /// Raw fetched payload.
    pub payload: Vec<u8>,
    /// Seed URL, for resolving relative api paths (`FongMi` fix).
    pub base_url: Option<String>,
}

/// Per-endpoint aggregation entry: (source, name votes, statuses seen).
type Entry = (Source, HashMap<String, usize>, HashSet<AdultStatus>);

/// Parse, tag, de-duplicate and group all seeds. A failing seed is
/// reported in the error list and skipped; the rest still aggregate.
pub fn aggregate(seeds: &[SeedInput]) -> (Vec<SourceGroup>, Vec<String>) {
    let mut errors = Vec::new();
    let mut parsed: HashMap<&str, Vec<crate::RawSource>> = HashMap::new();
    for seed in seeds {
        match unpack(&seed.payload).and_then(|text| parse_detailed(seed.format, &text)) {
            Ok((mut sources, notes)) => {
                for note in notes {
                    errors.push(format!("seed {}: {note}", seed.name));
                }
                // Resolve relative api paths once, up front, so the
                // subtract diff and de-duplication see the same keys.
                // Anything still not http(s) is dropped with a note
                // instead of leaking into subscriptions.
                sources.retain_mut(|raw| {
                    raw.api_url = resolve_relative(seed.base_url.as_deref(), &raw.api_url);
                    let ok =
                        raw.api_url.starts_with("http://") || raw.api_url.starts_with("https://");
                    if !ok {
                        errors.push(format!(
                            "seed {}: dropped unresolvable api {:?}",
                            seed.name, raw.api_url
                        ));
                    }
                    ok
                });
                parsed.insert(&seed.name, sources);
            }
            Err(e) => errors.push(format!("seed {}: {e}", seed.name)),
        }
    }

    // normalized api_url -> (source, name votes, statuses seen)
    let mut by_url: HashMap<String, Entry> = HashMap::new();
    let seed_names: HashSet<&str> = seeds.iter().map(|s| s.name.as_str()).collect();
    for seed in seeds {
        let Some(sources) = parsed.get(seed.name.as_str()) else {
            continue;
        };
        if subtract_guard(seed, &seed_names, &parsed, &mut errors) {
            continue;
        }
        let subtracted: HashSet<String> = seed
            .subtract
            .as_deref()
            .and_then(|name| parsed.get(name))
            .map(|list| list.iter().map(|s| normalize_url(&s.api_url)).collect())
            .unwrap_or_default();
        for raw in sources {
            let api_url = raw.api_url.clone();
            let key = normalize_url(&api_url);
            let mut status = seed.tier;
            if seed.subtract.is_some() && !subtracted.contains(&key) {
                status = AdultStatus::AdultOnly;
            }
            if raw.explicit_adult {
                // A per-source explicit mark (`is_adult` / 🔞) is
                // positive evidence about this entry and beats the
                // seed-level tier, family seeds included.
                status = AdultStatus::AdultOnly;
            }
            let entry = by_url.entry(key).or_insert_with(|| {
                let mut source = Source::new(raw.name.clone(), api_url.clone(), status);
                source.set_detail_url(raw.detail_url.clone());
                source.set_site_type(raw.site_type);
                (source, HashMap::new(), HashSet::new())
            });
            entry.2.insert(status);
            // Same endpoint from several seeds: positive evidence
            // beats absence of evidence. AdultOnly (explicit mark or
            // tier difference) wins over everything; a family-tier
            // NonAdult confirmation wins over Mixed/Unknown, which
            // only say "this seed mixes tiers / we do not know" —
            // otherwise one mixed seed poisons every family source
            // it also lists.
            let merged = merge_status(entry.0.effective_status(), status);
            let mut replaced = Source::new(
                entry.0.name().to_owned(),
                entry.0.api_url().to_owned(),
                merged,
            );
            replaced.set_detail_url(
                entry
                    .0
                    .detail_url()
                    .map(str::to_owned)
                    .or_else(|| raw.detail_url.clone()),
            );
            replaced.set_site_type(entry.0.site_type().or(raw.site_type));
            entry.0 = replaced;
            *entry.1.entry(raw.name.clone()).or_default() += 1;
        }
    }

    audit_confirmed(&by_url, &mut errors);

    // Most frequent name wins; group mirror variants by host.
    let mut groups: HashMap<String, Vec<Source>> = HashMap::new();
    for (source, votes, _) in by_url.into_values() {
        let name = votes
            .into_iter()
            .max_by_key(|(_, count)| *count)
            .map_or_else(|| source.name().to_owned(), |(name, _)| name);
        let mut renamed = Source::new(name, source.api_url().to_owned(), source.effective_status());
        renamed.set_detail_url(source.detail_url().map(str::to_owned));
        renamed.set_site_type(source.site_type());
        let source = renamed;
        groups
            .entry(host_of(source.api_url()))
            .or_default()
            .push(source);
    }
    let mut groups: Vec<SourceGroup> = groups.into_values().map(SourceGroup::new).collect();
    groups.sort_by(|a, b| a.members()[0].name().cmp(b.members()[0].name()));
    (groups, errors)
}

/// Subtract-reference guard. Returns true when the seed must be
/// skipped: its `subtract` target is not configured at all (deleted
/// or disabled after this seed was created) — skipping with a named
/// warning beats aborting the refresh and freezing subscriptions on
/// the old snapshot. A configured target that yielded no sources
/// (fetch/parse failure) only warns: the diff is empty, so the
/// whole seed is marked adult, which is the safe direction.
fn subtract_guard(
    seed: &SeedInput,
    seed_names: &HashSet<&str>,
    parsed: &HashMap<&str, Vec<crate::RawSource>>,
    errors: &mut Vec<String>,
) -> bool {
    let Some(target) = &seed.subtract else {
        return false;
    };
    if !seed_names.contains(target.as_str()) {
        errors.push(format!(
            "seed {}: subtract references unknown seed {target:?}; skipping this seed",
            seed.name
        ));
        return true;
    }
    if parsed.get(target.as_str()).is_none_or(Vec::is_empty) {
        errors.push(format!(
            "seed {}: subtract target {target:?} yielded no sources; \
             whole seed marked adult (safe direction)",
            seed.name
        ));
    }
    false
}

/// Audit count: endpoints a mixed/unknown seed listed that a
/// `non_adult` (family-tier) seed confirmed into the family tier.
/// `non_adult` is a trust declaration; this makes its reach visible
/// in the refresh log.
fn audit_confirmed(by_url: &HashMap<String, Entry>, errors: &mut Vec<String>) {
    let confirmed = by_url
        .values()
        .filter(|(source, _, seen)| {
            source.effective_status() == AdultStatus::NonAdult
                && seen.contains(&AdultStatus::NonAdult)
                && (seen.contains(&AdultStatus::Mixed) || seen.contains(&AdultStatus::Unknown))
        })
        .count();
    if confirmed > 0 {
        errors.push(format!(
            "note: {confirmed} mixed/unknown entries confirmed non_adult by family-tier seeds"
        ));
    }
}

fn merge_status(a: AdultStatus, b: AdultStatus) -> AdultStatus {
    use AdultStatus::{AdultOnly, Mixed, NonAdult, Unknown};
    match (a, b) {
        (AdultOnly, _) | (_, AdultOnly) => AdultOnly,
        (NonAdult, _) | (_, NonAdult) => NonAdult,
        (Mixed, _) | (_, Mixed) => Mixed,
        _ => Unknown,
    }
}

/// Resolve a relative api path against the seed URL (`FongMi` fix).
fn resolve_relative(base_url: Option<&str>, api_url: &str) -> String {
    if api_url.starts_with("http://") || api_url.starts_with("https://") {
        return api_url.to_owned();
    }
    let Some(base) = base_url.and_then(|b| url::Url::parse(b).ok()) else {
        return api_url.to_owned();
    };
    base.join(api_url)
        .map_or_else(|_| api_url.to_owned(), |u| u.to_string())
}

/// Normalize for de-duplication: lowercase scheme/host, drop default
/// ports and trailing slashes. Paths stay case-sensitive.
#[must_use]
pub fn normalize_url(url: &str) -> String {
    let Some((scheme, rest)) = url.trim().split_once("://") else {
        return url.trim().to_owned();
    };
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let authority = authority.to_ascii_lowercase();
    let authority = match (scheme, authority.rsplit_once(':')) {
        ("http", Some((host, "80"))) | ("https", Some((host, "443"))) => host.to_owned(),
        _ => authority,
    };
    format!(
        "{}://{}{}",
        scheme.to_ascii_lowercase(),
        authority,
        path.trim_end_matches('/')
    )
}

fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split('/').next().unwrap_or(rest);
    let host = authority.rsplit_once(':').map_or(authority, |(host, _)| {
        if host.contains(':') {
            authority // IPv6 literal with port ambiguity: keep whole
        } else {
            host
        }
    });
    let host = host.to_ascii_lowercase();
    host.strip_prefix("www.").unwrap_or(&host).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed(name: &str, tier: AdultStatus, subtract: Option<&str>, json: &str) -> SeedInput {
        SeedInput {
            name: name.to_owned(),
            format: Format::LibreTv,
            tier,
            subtract: subtract.map(str::to_owned),
            payload: json.as_bytes().to_vec(),
            base_url: None,
        }
    }

    #[test]
    fn tier_difference_marks_adult_set() {
        let family = seed(
            "jin18",
            AdultStatus::NonAdult,
            None,
            r#"{"sources":[{"name":"甲","api":"https://a.invalid/api"}]}"#,
        );
        let mixed_seed = seed(
            "jingjian",
            AdultStatus::NonAdult,
            Some("jin18"),
            r#"{"sources":[
                {"name":"甲","api":"https://a.invalid/api"},
                {"name":"🔞乙","api":"https://b.invalid/api"}
            ]}"#,
        );
        let (groups, errors) = aggregate(&[family, mixed_seed]);
        assert_eq!(errors, [] as [std::string::String; 0]);
        assert_eq!(groups.len(), 2);
        let family_groups: Vec<_> = groups.iter().filter(|g| g.family().is_some()).collect();
        let adult_groups: Vec<_> = groups.iter().filter(|g| g.adult().is_some()).collect();
        assert_eq!(family_groups.len(), 1);
        assert_eq!(adult_groups.len(), 1);
    }

    #[test]
    fn mixed_seed_does_not_poison_family_and_explicit_mark_wins() {
        let family = seed(
            "jin18",
            AdultStatus::NonAdult,
            None,
            r#"{"sources":[{"name":"甲","api":"https://a.invalid/api"}]}"#,
        );
        let mixed = seed(
            "full",
            AdultStatus::Mixed,
            None,
            r#"{"sources":[
                {"name":"甲","api":"https://a.invalid/api"},
                {"name":"乙","api":"https://b.invalid/api","is_adult":true},
                {"name":"丙","api":"https://c.invalid/api"}
            ]}"#,
        );
        let (groups, errors) = aggregate(&[family, mixed]);
        assert!(
            errors
                .iter()
                .any(|e| e.contains("note: 1 mixed/unknown entries confirmed non_adult"))
        );
        assert_eq!(groups.len(), 3);
        assert_eq!(groups.iter().filter(|g| g.family().is_some()).count(), 1);
        assert_eq!(groups.iter().filter(|g| g.adult().is_some()).count(), 1);
    }

    #[test]
    fn explicit_mark_on_sibling_endpoint_blocks_family() {
        // Same host, two interfaces in a family seed: one carries an
        // explicit is_adult mark (classified AdultOnly), the other is
        // unmarked. The unmarked endpoint must not enter family.
        let family = seed(
            "jin18",
            AdultStatus::NonAdult,
            None,
            r#"{"sources":[
                {"name":"甲","api":"https://a.invalid/json"},
                {"name":"甲xml","api":"https://a.invalid/xml","is_adult":true}
            ]}"#,
        );
        let (groups, _) = aggregate(&[family]);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].members().len(), 2);
        assert!(groups[0].family().is_none());
    }

    #[test]
    fn mixed_seed_sibling_endpoint_blocks_family_pick() {
        // jin18 lists interface A of host X; a mixed-tier seed lists
        // interface B of the same host. B's Mixed status is evidence
        // about the site, so A must not enter family.
        let family = seed(
            "jin18",
            AdultStatus::NonAdult,
            None,
            r#"{"sources":[{"name":"甲","api":"https://a.invalid/json"}]}"#,
        );
        let full = seed(
            "full",
            AdultStatus::Mixed,
            None,
            r#"{"sources":[{"name":"甲","api":"https://a.invalid/xml"}]}"#,
        );
        let (groups, _) = aggregate(&[family, full]);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].members().len(), 2);
        assert!(groups[0].family().is_none());
    }

    #[test]
    fn subtract_unknown_target_skips_seed_not_refresh() {
        let orphan = seed(
            "plus",
            AdultStatus::NonAdult,
            Some("gone"),
            r#"{"sources":[{"name":"甲","api":"https://a.invalid/api"}]}"#,
        );
        let other = seed(
            "base",
            AdultStatus::NonAdult,
            None,
            r#"{"sources":[{"name":"乙","api":"https://b.invalid/api"}]}"#,
        );
        let (groups, errors) = aggregate(&[orphan, other]);
        assert_eq!(groups.len(), 1);
        assert!(
            errors
                .iter()
                .any(|e| e.contains("plus") && e.contains("gone"))
        );
    }

    #[test]
    fn subtract_target_empty_marks_adult_and_names_it() {
        let family = seed("jin18", AdultStatus::NonAdult, None, r#"{"sources":[]}"#);
        let plus = seed(
            "jingjian",
            AdultStatus::NonAdult,
            Some("jin18"),
            r#"{"sources":[{"name":"甲","api":"https://a.invalid/api"}]}"#,
        );
        let (groups, errors) = aggregate(&[family, plus]);
        assert_eq!(groups.len(), 1);
        assert!(groups[0].adult().is_some());
        assert!(
            errors
                .iter()
                .any(|e| e.contains("jingjian") && e.contains("jin18"))
        );
    }

    #[test]
    fn dedup_normalizes_and_strictest_wins() {
        let a = seed(
            "a",
            AdultStatus::NonAdult,
            None,
            r#"{"sources":[{"name":"甲","api":"https://A.invalid:443/api/"}]}"#,
        );
        let b = seed(
            "b",
            AdultStatus::Unknown,
            None,
            r#"{"sources":[{"name":"甲站","api":"https://a.invalid/api"}]}"#,
        );
        let (groups, _) = aggregate(&[a, b]);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].members().len(), 1);
        // Unknown is absence of evidence: family-tier confirmation stands.
        assert!(groups[0].family().is_some());
    }

    #[test]
    fn mirror_variants_group_by_host() {
        let a = seed(
            "a",
            AdultStatus::NonAdult,
            None,
            r#"{"sources":[
                {"name":"甲","api":"https://a.invalid/api1"},
                {"name":"甲","api":"https://www.a.invalid/api2"}
            ]}"#,
        );
        let (groups, _) = aggregate(&[a]);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].members().len(), 2);
    }
}
