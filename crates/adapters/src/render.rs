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
    /// DRPY combined config: each CMS site becomes a type-3 site whose
    /// `ext.script` embeds a standard DRPY `var rule` script, packaged
    /// the way `PandaTv` expects (`api: "assets://panda/drpy.js"`).
    Drpy,
}

impl Client {
    /// All clients, for export.
    pub const ALL: [Self; 5] = [
        Self::LibreTv,
        Self::TvBox,
        Self::LunaTv,
        Self::Plain,
        Self::Drpy,
    ];

    /// File stem used by static export.
    #[must_use]
    pub const fn file_stem(self) -> &'static str {
        match self {
            Self::LibreTv => "libretv",
            Self::TvBox => "tvbox",
            Self::LunaTv => "lunatv",
            Self::Plain => "plain",
            Self::Drpy => "drpy",
        }
    }

    /// File extension used by static export.
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::LibreTv | Self::TvBox | Self::Drpy => "json",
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
        Client::Drpy => {
            // PandaTv rejects a route with duplicate keys or more than
            // 256 sites outright; keys are the stable api hash and the
            // list is capped after score ranking.
            let sites: Vec<Value> = entries
                .iter()
                .take(256)
                .map(|e| {
                    let name = drpy_name(
                        e.source.name(),
                        e.adult && scope == Scope::All,
                        e.source.api_url(),
                    );
                    json!({
                        "key": stable_key(e.source.api_url()),
                        "name": name,
                        "type": 3,
                        "api": "assets://panda/drpy.js",
                        "ext": { "script": drpy_script(&name, e.source.api_url()) },
                    })
                })
                .collect();
            let label = match scope {
                Scope::Family => "family CMS",
                Scope::Adult => "adult CMS",
                Scope::All => "all CMS",
            };
            serde_json::to_string_pretty(&json!({ "name": label, "sites": sites }))
                .unwrap_or_else(|_| "{}".to_owned())
        }
        Client::Plain => entries
            .iter()
            .map(|e| format!("{},{}", e.source.name(), e.source.api_url()))
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// Clean a site name for DRPY: keep ASCII alphanumerics, underscore,
/// space and CJK unified ideographs (matching the JS `[^\w\u4e00-\u9fff ]`
/// strip), fall back to the stable key, truncate to 80 chars, then add
/// the adult prefix so the total stays within `PandaTv`'s 80-char slice.
fn drpy_name(name: &str, adult: bool, api_url: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| {
            c.is_ascii_alphanumeric()
                || *c == '_'
                || *c == ' '
                || ('\u{4e00}'..='\u{9fff}').contains(c)
        })
        .collect();
    let cleaned = cleaned.trim();
    let base = if cleaned.is_empty() {
        stable_key(api_url)
    } else {
        cleaned.to_owned()
    };
    let prefix = if adult { "[成人] " } else { "" };
    let keep = 80usize.saturating_sub(prefix.chars().count());
    format!("{prefix}{}", base.chars().take(keep).collect::<String>())
}

/// One site's DRPY script, ported from tvs-drpy's `siteScript` with the
/// generic four categories fixed (real per-site categories are a later
/// enhancement). Name/api/host are JSON-escaped before injection.
fn drpy_script(name: &str, api_url: &str) -> String {
    // Placeholder substitution, not format!: the JS body is full of
    // braces that would all need doubling. The comment line takes the
    // cleaned raw name; only title/host/api literals are JSON-escaped.
    const TEMPLATE: &str = concat!(
        "// \u{1}NAME\u{1} - CMS采集站转DRPY\n",
        r#"
var API = __API__;
function vodList(data) {
  return (data.list || []).map(function(v) {
    return { vod_id: String(v.vod_id), vod_name: v.vod_name || '', vod_pic: v.vod_pic || '',
      vod_remarks: v.vod_remarks || '', vod_year: v.vod_year || '', type_name: v.type_name || '' };
  });
}
var rule = {
  title: __TITLE__,
  host: __HOST__,
  class_name: "电影&电视剧&综艺&动漫",
  class_url: "1&2&3&4",
  headers: { 'User-Agent': 'Mozilla/5.0' },
  '推荐': async function(input, ctx) {
    var data = await ctx.json(API + '?ac=detail&pg=1');
    return vodList(data);
  },
  '一级': async function(input, ctx) {
    var page = ctx.page || 1;
    var url = API + '?ac=detail&pg=' + page + (ctx.category ? '&t=' + encodeURIComponent(ctx.category) : '');
    var data = await ctx.json(url);
    return { list: vodList(data), page: page, pagecount: data.pagecount || page };
  },
  '搜索': async function(input, ctx) {
    var page = ctx.page || 1;
    var data = await ctx.json(API + '?ac=detail&wd=' + encodeURIComponent(ctx.keyword || '') + '&pg=' + page);
    return { list: vodList(data), page: page, pagecount: data.pagecount || page };
  },
  '二级': async function(input, ctx) {
    var data = await ctx.json(API + '?ac=detail&ids=' + encodeURIComponent(ctx.id));
    var v = (data.list || [])[0];
    if (!v) throw Error('详情为空');
    return { vod_id: String(v.vod_id), vod_name: v.vod_name || '', vod_pic: v.vod_pic || '',
      vod_year: v.vod_year || '', type_name: v.type_name || '', vod_remarks: v.vod_remarks || '',
      vod_content: (v.vod_content || '').replace(/<[^>]*>/g, ''),
      vod_play_from: v.vod_play_from || '', vod_play_url: v.vod_play_url || '' };
  },
  lazy: async function(input, ctx) {
    var url = String(input || '');
    if (!/^https?:\/\//i.test(url)) return { parse: 1, url: url };
    var type = /\.m3u8(\?|$)/i.test(url) ? 'hls' : /\.mp4(\?|$)/i.test(url) ? 'mp4' : undefined;
    return { parse: 0, url: url, type: type, header: { 'User-Agent': 'Mozilla/5.0' } };
  },
};
"#
    );
    let esc = |v: &str| serde_json::to_string(v).unwrap_or_else(|_| "\"\"".to_owned());
    // Single pass over the template: substituted values are never
    // rescanned, so a cleaned name like "HOST" cannot corrupt the script.
    let mut out = String::with_capacity(TEMPLATE.len() + 128);
    let mut rest = TEMPLATE;
    while let Some(i) = rest.find("__") {
        let tail = &rest[i..];
        let (token, value) = if tail.starts_with("__NAME__") {
            ("__NAME__", name.to_owned())
        } else if tail.starts_with("__TITLE__") {
            ("__TITLE__", esc(name))
        } else if tail.starts_with("__HOST__") {
            ("__HOST__", esc(&url_origin(api_url)))
        } else if tail.starts_with("__API__") {
            ("__API__", esc(api_url))
        } else {
            out.push_str(&rest[..i + 2]);
            rest = &rest[i + 2..];
            continue;
        };
        out.push_str(&rest[..i]);
        out.push_str(&value);
        rest = &tail[token.len()..];
    }
    out.push_str(rest);
    out
}

/// `scheme://host[:port]` of an api URL, for `rule.host`.
fn url_origin(api_url: &str) -> String {
    match api_url.find("://") {
        Some(i) => {
            let rest = &api_url[i + 3..];
            let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            format!("{}://{}", &api_url[..i], &rest[..end])
        }
        None => api_url.to_owned(),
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

    fn seed_groups(payload: &str, tier: AdultStatus) -> Vec<SourceGroup> {
        seed_groups_fmt(payload, tier, Format::LibreTv)
    }

    fn seed_groups_fmt(payload: &str, tier: AdultStatus, format: Format) -> Vec<SourceGroup> {
        let seed = SeedInput {
            name: "s".to_owned(),
            format,
            tier,
            subtract: None,
            payload: payload.as_bytes().to_vec(),
            base_url: None,
        };
        aggregate(&[seed]).0
    }

    #[test]
    fn drpy_family_document_shape() {
        // TVBox seed format carries site_type; type 0 is XML CMS.
        let groups = seed_groups_fmt(
            r#"{"sites":[
                {"key":"a","name":"clean 站","api":"https://a.invalid/api","type":1},
                {"key":"x","name":"xml","api":"https://x.invalid/api","type":0}
            ]}"#,
            AdultStatus::NonAdult,
            Format::TvBox,
        );
        let doc: Value =
            serde_json::from_str(&render(&groups, Client::Drpy, Scope::Family)).unwrap();
        let sites = doc["sites"].as_array().unwrap();
        assert_eq!(sites.len(), 1, "XML site must be excluded: {doc}");
        assert_eq!(sites[0]["type"], 3);
        assert_eq!(sites[0]["api"], "assets://panda/drpy.js");
        let script = sites[0]["ext"]["script"].as_str().unwrap();
        assert!(script.contains("var rule"));
        assert!(script.contains("https://a.invalid/api"));
    }

    #[test]
    fn drpy_keys_unique_for_same_name() {
        let groups = seed_groups(
            r#"{"sources":[
                {"name":"same","api":"https://a.invalid/api"},
                {"name":"same","api":"https://b.invalid/api"}
            ]}"#,
            AdultStatus::NonAdult,
        );
        let doc: Value =
            serde_json::from_str(&render(&groups, Client::Drpy, Scope::Family)).unwrap();
        let sites = doc["sites"].as_array().unwrap();
        assert_eq!(sites.len(), 2);
        assert_ne!(sites[0]["key"], sites[1]["key"]);
    }

    #[test]
    fn drpy_caps_at_256_sites() {
        let sources: Vec<String> = (0..300)
            .map(|i| format!(r#"{{"name":"s{i}","api":"https://h{i}.invalid/api"}}"#))
            .collect();
        let payload = format!(r#"{{"sources":[{}]}}"#, sources.join(","));
        let groups = seed_groups(&payload, AdultStatus::NonAdult);
        let doc = render(&groups, Client::Drpy, Scope::Family);
        assert!(doc.len() < 2 * 1024 * 1024, "route must stay under 2 MiB");
        let parsed: Value = serde_json::from_str(&doc).unwrap();
        assert_eq!(parsed["sites"].as_array().unwrap().len(), 256);
    }

    #[test]
    fn drpy_all_marks_adult() {
        let groups = groups();
        let doc: Value = serde_json::from_str(&render(&groups, Client::Drpy, Scope::All)).unwrap();
        let sites = doc["sites"].as_array().unwrap();
        let adult = sites
            .iter()
            .find(|s| s["name"].as_str().unwrap().contains("adult"))
            .unwrap();
        assert!(adult["name"].as_str().unwrap().starts_with("[成人] "));
        assert!(
            adult["ext"]["script"]
                .as_str()
                .unwrap()
                .contains("[成人] adult")
        );
    }

    #[test]
    fn drpy_cap_keeps_highest_scored() {
        let sources: Vec<String> = (0..300)
            .map(|i| format!(r#"{{"name":"s{i}","api":"https://h{i}.invalid/api"}}"#))
            .collect();
        let payload = format!(r#"{{"sources":[{}]}}"#, sources.join(","));
        let groups = seed_groups(&payload, AdultStatus::NonAdult);
        let scores: std::collections::HashMap<String, i64> = (0..300)
            .map(|i| (format!("https://h{i}.invalid/api"), i64::from(i)))
            .collect();
        let doc: Value = serde_json::from_str(&render_filtered(
            &groups,
            Client::Drpy,
            Scope::Family,
            &scores,
            None,
        ))
        .unwrap();
        let sites = doc["sites"].as_array().unwrap();
        assert_eq!(sites.len(), 256);
        let names: Vec<&str> = sites.iter().map(|s| s["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"s299") && names.contains(&"s44"));
        assert!(!names.contains(&"s43"));
    }

    #[test]
    fn drpy_name_truncation_and_fallback() {
        let long = "站".repeat(100);
        assert_eq!(
            drpy_name(&long, false, "https://a.invalid/api")
                .chars()
                .count(),
            80
        );
        let adult = drpy_name(&long, true, "https://a.invalid/api");
        assert_eq!(adult.chars().count(), 80);
        assert!(adult.starts_with("[成人] "));
        assert_eq!(
            drpy_name("!!!", false, "https://a.invalid/api"),
            stable_key("https://a.invalid/api")
        );
        // A cleaned name equal to a placeholder word must not corrupt
        // the script via chained replacement.
        let script = drpy_script("HOST", "https://a.invalid/api");
        assert!(script.contains(r#"title: "HOST""#), "{script}");
        assert!(script.contains(r#"host: "https://a.invalid""#));
    }

    #[test]
    fn drpy_script_escapes_name() {
        let script = drpy_script("a\"b\\c", "https://a.invalid/api?x=\"1\"");
        assert!(script.contains(r#"title: "a\"b\\c""#), "{script}");
        assert!(script.contains(r#"var API = "https://a.invalid/api?x=\"1\"";"#));
    }
}
