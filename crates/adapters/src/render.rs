//! Subscription rendering per client and scope. Family and adult picks
//! go through the group-level type guarantee: a group enters family only
//! with a confirmed non-adult member and no adult-only or mixed sibling
//! (`Unknown` siblings, i.e. missing evidence, do not block). Groups with
//! no confirmed member enter no family subscription; mixed groups appear
//! only in `all`, marked adult.

use serde_json::{Value, json};
use tvs_mobile_core::{AdultStatus, Source, SourceGroup};

use crate::parse::base58_encode;

/// Subscription client format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Client {
    /// `LibreTV` `SourceList` JSON (max 100 sources).
    LibreTv,
    /// `TVBox` JSON for 映匣 / `FongMi` / 影视仓 and friends.
    TvBox,
    /// `LunaTV` Base58 document.
    LunaTv,
    /// Plain `name,url` lines.
    Plain,
}

impl Client {
    /// All clients, for export.
    pub const ALL: [Self; 4] = [Self::LibreTv, Self::TvBox, Self::LunaTv, Self::Plain];

    /// File stem used by static export.
    #[must_use]
    pub const fn file_stem(self) -> &'static str {
        match self {
            Self::LibreTv => "libretv",
            Self::TvBox => "tvbox",
            Self::LunaTv => "lunatv",
            Self::Plain => "plain",
        }
    }

    /// File extension used by static export.
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::LibreTv | Self::TvBox => "json",
            Self::LunaTv | Self::Plain => "txt",
        }
    }
}

/// Subscription scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Confirmed non-adult only.
    Family,
    /// Confirmed adult-only.
    Adult,
    /// Family + adult + mixed (adult entries marked).
    All,
}

impl Scope {
    /// All scopes, for export.
    pub const ALL: [Self; 3] = [Self::Family, Self::Adult, Self::All];

    /// File stem used by static export.
    #[must_use]
    pub const fn file_stem(self) -> &'static str {
        match self {
            Self::Family => "family",
            Self::Adult => "adult",
            Self::All => "all",
        }
    }
}

struct Entry<'a> {
    source: &'a Source,
    adult: bool,
}

fn entries<'a, S: std::hash::BuildHasher>(
    groups: &'a [SourceGroup],
    scope: Scope,
    client: Client,
    scores: &std::collections::HashMap<String, i64, S>,
    only_urls: Option<&std::collections::HashSet<String, S>>,
) -> Vec<Entry<'a>> {
    let rank = |source: &Source| scores.get(source.api_url()).copied().unwrap_or(0);
    // LibreTV/LunaTV speak JSON CMS only: type absent or 1. TVBox takes
    // every CMS type. Filter members before picking, so a group whose
    // best variant is XML still serves its JSON variant elsewhere.
    let eligible =
        |source: &Source| client == Client::TvBox || matches!(source.site_type(), None | Some(1));
    let mut out = Vec::new();
    for group in groups {
        match scope {
            Scope::Family => {
                if let Some(pick) = group.family().and_then(|g| g.best_by_where(eligible, rank)) {
                    out.push(Entry {
                        source: pick.source(),
                        adult: false,
                    });
                }
            }
            Scope::Adult => {
                if let Some(pick) = group.adult().and_then(|g| g.best_by_where(eligible, rank)) {
                    out.push(Entry {
                        source: pick.source(),
                        adult: true,
                    });
                }
            }
            Scope::All => {
                // A family-eligible group (confirmed non-adult member,
                // no adult/mixed sibling) serves that member unmarked,
                // exactly as in the family scope; only groups without
                // one fall through to the adult/mixed arms, where a
                // mixed group is served marked adult.
                if let Some(pick) = group.family().and_then(|g| g.best_by_where(eligible, rank)) {
                    out.push(Entry {
                        source: pick.source(),
                        adult: false,
                    });
                } else {
                    match group.effective_status() {
                        AdultStatus::AdultOnly => {
                            if let Some(pick) =
                                group.adult().and_then(|g| g.best_by_where(eligible, rank))
                            {
                                out.push(Entry {
                                    source: pick.source(),
                                    adult: true,
                                });
                            }
                        }
                        AdultStatus::Mixed => {
                            if let Some(source) = group
                                .members()
                                .iter()
                                .filter(|s| eligible(s))
                                .rev()
                                .max_by_key(|s| rank(s))
                            {
                                out.push(Entry {
                                    source,
                                    adult: true,
                                });
                            }
                        }
                        // Non-adult/unknown groups with no eligible
                        // family member serve nothing here.
                        AdultStatus::NonAdult | AdultStatus::Unknown => {}
                    }
                }
            }
        }
    }
    // Probed-dead sources (score at the unreachable floor) are dropped
    // rather than occupying subscription slots; unscored sources stay.
    out.retain(|e| rank(e.source) > -500_000);
    if let Some(only) = only_urls {
        out.retain(|e| only.contains(e.source.api_url()));
    }
    // Rank by probe score when available; stable sort keeps the
    // original order among unscored/equal entries.
    out.sort_by_key(|e| std::cmp::Reverse(rank(e.source)));
    out
}

/// Stable per-source key: FNV-1a of the api URL, so client history and
/// favorites survive list reordering.
fn stable_key(api_url: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in api_url.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("tvs_{hash:016x}")
}

/// Render one subscription document.
#[must_use]
pub fn render(groups: &[SourceGroup], client: Client, scope: Scope) -> String {
    render_scored(groups, client, scope, &std::collections::HashMap::new())
}

/// Render with probe scores (`api_url` -> score) ranking groups and
/// picking each group's best variant.
#[must_use]
pub fn render_scored<S: std::hash::BuildHasher>(
    groups: &[SourceGroup],
    client: Client,
    scope: Scope,
    scores: &std::collections::HashMap<String, i64, S>,
) -> String {
    render_filtered(groups, client, scope, scores, None)
}

/// Render restricted to an explicit membership set (the `-fast`
/// subset): sources outside `only_urls` never appear, probed or not.
#[must_use]
pub fn render_filtered<S: std::hash::BuildHasher>(
    groups: &[SourceGroup],
    client: Client,
    scope: Scope,
    scores: &std::collections::HashMap<String, i64, S>,
    only_urls: Option<&std::collections::HashSet<String, S>>,
) -> String {
    let entries = entries(groups, scope, client, scores, only_urls);
    match client {
        Client::LibreTv => {
            // LibreTV truncates beyond 100 sources; cap explicitly.
            let sources: Vec<Value> = entries
                .iter()
                .take(100)
                .map(|e| {
                    // LibreTV's subscription format keys the endpoint
                    // as `url`; `api` is kept for importers that read
                    // the LunaTV-style field.
                    json!({
                        "name": e.source.name(),
                        "url": e.source.api_url(),
                        "api": e.source.api_url(),
                        "isAdult": e.adult,
                    })
                })
                .collect();
            serde_json::to_string_pretty(&json!({ "sources": sources }))
                .unwrap_or_else(|_| "{}".to_owned())
        }
        Client::TvBox => {
            // TVBox has no isAdult field: isolation is by document, plus
            // a name prefix on adult entries in mixed documents.
            let sites: Vec<Value> = entries
                .iter()
                .map(|e| {
                    let name = if e.adult && scope == Scope::All {
                        format!("[成人] {}", e.source.name())
                    } else {
                        e.source.name().to_owned()
                    };
                    json!({
                        "key": stable_key(e.source.api_url()),
                        "name": name,
                        "type": e.source.site_type().unwrap_or(1),
                        "api": e.source.api_url(),
                        "searchable": 1,
                        "quickSearch": 1,
                        "filterable": 1,
                    })
                })
                .collect();
            serde_json::to_string_pretty(&json!({ "sites": sites }))
                .unwrap_or_else(|_| "{}".to_owned())
        }
        Client::LunaTv => {
            let mut api_site = serde_json::Map::new();
            for e in &entries {
                // detail only when upstream provided one: LunaTV scrapes
                // it as HTML whenever it is non-empty.
                let mut site = json!({
                    "name": e.source.name(),
                    "api": e.source.api_url(),
                });
                if let Some(detail) = e.source.detail_url() {
                    site["detail"] = json!(detail);
                }
                api_site.insert(stable_key(e.source.api_url()), site);
            }
            let doc = json!({ "cache_time": 7200, "api_site": api_site });
            base58_encode(doc.to_string().as_bytes())
        }
        Client::Plain => entries
            .iter()
            .map(|e| format!("{},{}", e.source.name(), e.source.api_url()))
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aggregate::{SeedInput, aggregate};
    use crate::parse::Format;

    fn groups() -> Vec<SourceGroup> {
        let seed = SeedInput {
            name: "s".to_owned(),
            format: Format::LibreTv,
            tier: AdultStatus::Unknown,
            subtract: None,
            payload: br#"{"sources":[
                {"name":"clean","api":"https://a.invalid/api"},
                {"name":"adult","api":"https://b.invalid/api","isAdult":true}
            ]}"#
            .to_vec(),
            base_url: None,
        };
        // clean is Unknown-tier here; promote via a family seed instead.
        let family = SeedInput {
            name: "f".to_owned(),
            format: Format::LibreTv,
            tier: AdultStatus::NonAdult,
            subtract: None,
            payload: br#"{"sources":[{"name":"clean","api":"https://a.invalid/api"}]}"#.to_vec(),
            base_url: None,
        };
        let (groups, errors) = aggregate(&[seed, family]);
        assert_eq!(
            errors,
            ["note: 1 mixed/unknown entries confirmed non_adult by family-tier seeds"]
        );
        groups
    }

    #[test]
    fn family_document_excludes_adult_and_unknown() {
        let groups = groups();
        let doc = render(&groups, Client::LibreTv, Scope::Family);
        assert!(doc.contains("clean"));
        assert!(!doc.contains("adult"));
        let adult_doc = render(&groups, Client::TvBox, Scope::Adult);
        assert!(adult_doc.contains("adult"));
        assert!(!adult_doc.contains("clean"));
    }

    #[test]
    fn lunatv_document_decodes() {
        let groups = groups();
        let doc = render(&groups, Client::LunaTv, Scope::All);
        let decoded = crate::parse::base58_decode(&doc).unwrap();
        let text = String::from_utf8(decoded).unwrap();
        assert!(text.contains("api_site"));
        assert!(text.contains("clean"));
    }
}
