//! Source model and adult tagging.
//!
//! Adult isolation is a type-level guarantee, not a filter that callers
//! must remember to apply: family subscription renderers accept only
//! `&[FamilySource]`, and a `FamilySource` is always a member whose own
//! effective status is [`AdultStatus::NonAdult`]. Mirror variants of one
//! site form a group; a group enters the family tier only through such a
//! member, and any [`AdultStatus::AdultOnly`] or [`AdultStatus::Mixed`]
//! member blocks the whole group: mirror variants share one host and
//! usually one CMS/catalogue, so a mixed sibling is evidence about the
//! site itself, not just that endpoint. Only `Unknown` siblings do not
//! block — absence of evidence about a variant does not taint a member
//! with positive non-adult evidence (cross-seed merging lets adult
//! evidence win for the same endpoint).

/// Adult classification of a source.
///
/// Upstream `isAdult` flags are systematically unreliable, so classification
/// is four-state and `Unknown` never defaults to non-adult.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AdultStatus {
    /// Confirmed adult-only content.
    AdultOnly,
    /// Mainstream source that also carries adult categories.
    Mixed,
    /// Confirmed free of adult content.
    NonAdult,
    /// Not yet classified. Excluded from every subscription until reviewed.
    Unknown,
}

impl AdultStatus {
    /// Strictness rank: a group takes the strictest status among members.
    #[must_use]
    pub const fn strictness(self) -> u8 {
        match self {
            Self::AdultOnly => 3,
            Self::Mixed => 2,
            Self::Unknown => 1,
            Self::NonAdult => 0,
        }
    }

    /// Stable string form used by persistence and the admin API.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AdultOnly => "adult",
            Self::Mixed => "mixed",
            Self::NonAdult => "non_adult",
            Self::Unknown => "unknown",
        }
    }

    /// Parse the string form written by [`Self::as_str`].
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "adult" => Some(Self::AdultOnly),
            "mixed" => Some(Self::Mixed),
            "non_adult" => Some(Self::NonAdult),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }

    /// The stricter of two statuses.
    #[must_use]
    pub fn strictest(self, other: Self) -> Self {
        if other.strictness() > self.strictness() {
            other
        } else {
            self
        }
    }
}

/// A single aggregated source (one CMS API endpoint). Fields are private;
/// adult classification is read only through [`Source::effective_status`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    name: String,
    api_url: String,
    adult_status: AdultStatus,
    manual_override: Option<AdultStatus>,
    detail_url: Option<String>,
    site_type: Option<i64>,
}

impl Source {
    /// Create a source with its classified adult status.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        api_url: impl Into<String>,
        adult_status: AdultStatus,
    ) -> Self {
        Self {
            name: name.into(),
            api_url: api_url.into(),
            adult_status,
            manual_override: None,
            detail_url: None,
            site_type: None,
        }
    }

    /// Display name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// CMS API base URL.
    #[must_use]
    pub fn api_url(&self) -> &str {
        &self.api_url
    }

    /// Upstream detail-page URL, when the seed provided one. Never
    /// synthesized: some clients scrape it as HTML when present.
    #[must_use]
    pub fn detail_url(&self) -> Option<&str> {
        self.detail_url.as_deref()
    }

    /// Attach the upstream detail-page URL.
    pub fn set_detail_url(&mut self, detail_url: Option<String>) {
        self.detail_url = detail_url;
    }

    /// `TVBox` site type (0 = XML CMS, 1 = JSON CMS), when known.
    #[must_use]
    pub fn site_type(&self) -> Option<i64> {
        self.site_type
    }

    /// Record the `TVBox` site type.
    pub fn set_site_type(&mut self, site_type: Option<i64>) {
        self.site_type = site_type;
    }

    /// Set or clear the operator's manual override. Once a source is in
    /// a group there is no override entry point by design: the store
    /// layer persists overrides and rebuilds groups from the database,
    /// so a group in memory is always a consistent snapshot.
    pub fn set_manual_override(&mut self, status: Option<AdultStatus>) {
        self.manual_override = status;
    }

    /// Classified status before any manual override (persistence).
    #[must_use]
    pub fn classified_status(&self) -> AdultStatus {
        self.adult_status
    }

    /// The operator override, when set (persistence).
    #[must_use]
    pub fn manual_override(&self) -> Option<AdultStatus> {
        self.manual_override
    }

    /// The single entry point for adult classification.
    #[must_use]
    pub fn effective_status(&self) -> AdultStatus {
        self.manual_override.unwrap_or(self.adult_status)
    }
}

/// Mirror variants of one site. A lone source is a one-member group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceGroup {
    members: Vec<Source>,
}

impl SourceGroup {
    /// Group mirror variants of one site.
    #[must_use]
    pub fn new(members: Vec<Source>) -> Self {
        Self { members }
    }

    /// A one-member group.
    #[must_use]
    pub fn single(source: Source) -> Self {
        Self {
            members: vec![source],
        }
    }

    /// Members of the group.
    #[must_use]
    pub fn members(&self) -> &[Source] {
        &self.members
    }

    /// Group status: strictest effective status among members. An empty
    /// group is `Unknown`, never non-adult.
    #[must_use]
    pub fn effective_status(&self) -> AdultStatus {
        if self.members.is_empty() {
            return AdultStatus::Unknown;
        }
        self.members
            .iter()
            .map(Source::effective_status)
            .fold(AdultStatus::NonAdult, AdultStatus::strictest)
    }

    /// The group as family-safe, iff it has a confirmed non-adult member
    /// and no adult-only or mixed member (`Unknown` siblings allowed).
    /// Isolation is decided here; which
    /// non-adult variant to serve is chosen afterwards per vantage point
    /// via [`FamilyGroup::best_by`], which never picks a member of any
    /// other status.
    #[must_use]
    pub fn family(&self) -> Option<FamilyGroup<'_>> {
        let has_non_adult = self
            .members
            .iter()
            .any(|m| m.effective_status() == AdultStatus::NonAdult);
        let has_blocking = self.members.iter().any(|m| {
            matches!(
                m.effective_status(),
                AdultStatus::AdultOnly | AdultStatus::Mixed
            )
        });
        if has_non_adult && !has_blocking {
            Some(FamilyGroup { group: self })
        } else {
            None
        }
    }

    /// The group as adult-only. Mixed and unknown groups enter neither
    /// tier.
    #[must_use]
    pub fn adult(&self) -> Option<AdultGroup<'_>> {
        match self.effective_status() {
            AdultStatus::AdultOnly if !self.members.is_empty() => Some(AdultGroup { group: self }),
            _ => None,
        }
    }
}

/// A group proven family-safe. Variant selection is decoupled from the
/// isolation decision so each vantage point (oci/home) can rank the same
/// group by its own probe scores without rebuilding it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FamilyGroup<'a> {
    group: &'a SourceGroup,
}

impl<'a> FamilyGroup<'a> {
    /// Members of the group.
    #[must_use]
    pub fn members(&self) -> &'a [Source] {
        self.group.members()
    }

    /// Best non-adult variant by score (higher wins; ties keep the first
    /// member). Members of any other status are never picked, however
    /// high they score.
    ///
    /// # Panics
    /// Never in practice: construction guarantees a non-adult member.
    #[must_use]
    pub fn best_by(&self, score: impl Fn(&Source) -> i64) -> FamilySource<'a> {
        // rev first: max_by_key returns the last maximum on ties, and
        // the contract is first member wins ties.
        let source = self
            .group
            .members
            .iter()
            .filter(|source| source.effective_status() == AdultStatus::NonAdult)
            .rev()
            .max_by_key(|source| score(source))
            .expect("family group has a non-adult member by construction");
        FamilySource { source }
    }

    /// Best non-adult variant among members passing `eligible` (e.g.
    /// JSON CMS for non-`TVBox` clients), ranked by score; ties keep the
    /// first.
    #[must_use]
    pub fn best_by_where(
        &self,
        eligible: impl Fn(&Source) -> bool,
        score: impl Fn(&Source) -> i64,
    ) -> Option<FamilySource<'a>> {
        self.group
            .members
            .iter()
            .filter(|source| source.effective_status() == AdultStatus::NonAdult)
            .filter(|source| eligible(source))
            .rev()
            .max_by_key(|source| score(source))
            .map(|source| FamilySource { source })
    }
}

/// A group proven adult-only; see [`FamilyGroup`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdultGroup<'a> {
    group: &'a SourceGroup,
}

impl<'a> AdultGroup<'a> {
    /// Members of the group.
    #[must_use]
    pub fn members(&self) -> &'a [Source] {
        self.group.members()
    }

    /// Best variant by score (higher wins; ties keep the first member).
    ///
    /// # Panics
    /// Never in practice: construction guarantees a non-empty group.
    #[must_use]
    pub fn best_by(&self, score: impl Fn(&Source) -> i64) -> AdultSource<'a> {
        let source = self
            .group
            .members
            .iter()
            .rev()
            .max_by_key(|source| score(source))
            .expect("adult group is non-empty by construction");
        AdultSource { source }
    }

    /// Best variant among members passing `eligible`; see
    /// [`FamilyGroup::best_by_where`].
    #[must_use]
    pub fn best_by_where(
        &self,
        eligible: impl Fn(&Source) -> bool,
        score: impl Fn(&Source) -> i64,
    ) -> Option<AdultSource<'a>> {
        self.group
            .members
            .iter()
            .filter(|source| eligible(source))
            .rev()
            .max_by_key(|source| score(source))
            .map(|source| AdultSource { source })
    }
}

/// A source proven family-safe at group level. Private field; the only
/// construction path is [`FamilyGroup::best_by`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FamilySource<'a> {
    source: &'a Source,
}

impl<'a> FamilySource<'a> {
    /// The underlying source.
    #[must_use]
    pub fn source(&self) -> &'a Source {
        self.source
    }
}

/// A source proven adult-only at group level. Private field; the only
/// construction path is [`AdultGroup::best_by`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdultSource<'a> {
    source: &'a Source,
}

impl<'a> AdultSource<'a> {
    /// The underlying source.
    #[must_use]
    pub fn source(&self) -> &'a Source {
        self.source
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(status: AdultStatus) -> Source {
        Source::new(
            "example".to_owned(),
            "https://example.invalid/api".to_owned(),
            status,
        )
    }

    #[test]
    fn only_non_adult_group_enters_family() {
        assert!(
            SourceGroup::single(source(AdultStatus::NonAdult))
                .family()
                .is_some()
        );
        for status in [
            AdultStatus::AdultOnly,
            AdultStatus::Mixed,
            AdultStatus::Unknown,
        ] {
            assert!(SourceGroup::single(source(status)).family().is_none());
        }
    }

    #[test]
    fn mixed_sibling_blocks_clean_variant_from_family() {
        // Mirror variants share one host/CMS, so a mixed sibling is
        // evidence about the site: the clean endpoint must not carry
        // the group into the family tier.
        let group = SourceGroup::new(vec![
            Source::new("clean", "https://a.invalid/1", AdultStatus::NonAdult),
            Source::new("mixed", "https://a.invalid/2", AdultStatus::Mixed),
            Source::new("unknown", "https://a.invalid/3", AdultStatus::Unknown),
        ]);
        assert_eq!(group.effective_status(), AdultStatus::Mixed);
        assert!(group.family().is_none());
        assert!(group.adult().is_none());
    }

    #[test]
    fn unknown_sibling_does_not_block_clean_variant_from_family() {
        // Unknown is absence of evidence about that variant; the
        // confirmed non-adult member still serves the family tier and
        // is the only possible pick, however siblings score.
        let group = SourceGroup::new(vec![
            Source::new("clean", "https://a.invalid/1", AdultStatus::NonAdult),
            Source::new("unknown", "https://a.invalid/2", AdultStatus::Unknown),
        ]);
        assert_eq!(group.effective_status(), AdultStatus::Unknown);
        let family = group.family().expect("clean member enters family");
        let pick = family.best_by(|s| if s.name() == "clean" { 1 } else { 100 });
        assert_eq!(pick.source().name(), "clean");
    }

    #[test]
    fn override_to_mixed_blocks_sibling_endpoints_from_family() {
        // The operator overrides one mirror to Mixed ("this site mixes
        // adult content"); same-host non-adult endpoints must not slip
        // into the family tier around that ruling.
        let mut overridden = Source::new("flagged", "https://a.invalid/2", AdultStatus::NonAdult);
        overridden.set_manual_override(Some(AdultStatus::Mixed));
        let group = SourceGroup::new(vec![
            Source::new("clean", "https://a.invalid/1", AdultStatus::NonAdult),
            overridden,
        ]);
        assert_eq!(group.effective_status(), AdultStatus::Mixed);
        assert!(group.family().is_none());
    }

    #[test]
    fn adult_member_blocks_whole_group_from_family() {
        // Adult evidence anywhere in the group is a hard block, even
        // with a confirmed non-adult sibling.
        let group = SourceGroup::new(vec![
            source(AdultStatus::NonAdult),
            source(AdultStatus::AdultOnly),
        ]);
        assert!(group.family().is_none());
    }

    #[test]
    fn manual_override_wins_both_ways() {
        let mut cleared = source(AdultStatus::Unknown);
        cleared.set_manual_override(Some(AdultStatus::NonAdult));
        assert!(SourceGroup::single(cleared).family().is_some());

        let mut flagged = source(AdultStatus::NonAdult);
        flagged.set_manual_override(Some(AdultStatus::Mixed));
        assert!(SourceGroup::single(flagged).family().is_none());
    }

    #[test]
    fn group_status_uses_effective_status() {
        // Raw statuses are all NonAdult; the override makes one Mixed.
        // Group status follows the override, and the mixed member blocks
        // the whole group from the family tier.
        let mut overridden = Source::new("flagged", "https://a.invalid/2", AdultStatus::NonAdult);
        overridden.set_manual_override(Some(AdultStatus::Mixed));
        let group = SourceGroup::new(vec![
            Source::new("clean", "https://a.invalid/1", AdultStatus::NonAdult),
            overridden,
        ]);
        assert_eq!(group.effective_status(), AdultStatus::Mixed);
        assert!(group.family().is_none());
    }

    #[test]
    fn empty_group_is_unknown_and_enters_no_tier() {
        let group = SourceGroup::new(vec![]);
        assert_eq!(group.effective_status(), AdultStatus::Unknown);
        assert!(group.family().is_none());
        assert!(group.adult().is_none());
    }

    #[test]
    fn best_by_ranks_variants_per_vantage() {
        let group = SourceGroup::new(vec![
            Source::new("slow", "https://a.invalid/1", AdultStatus::NonAdult),
            Source::new("fast", "https://a.invalid/2", AdultStatus::NonAdult),
        ]);
        let family = group.family().unwrap();
        let pick = family.best_by(|s| if s.name() == "fast" { 10 } else { 1 });
        assert_eq!(pick.source().name(), "fast");
        // A different vantage may rank the same group the other way.
        let pick = family.best_by(|s| if s.name() == "slow" { 10 } else { 1 });
        assert_eq!(pick.source().name(), "slow");
    }

    #[test]
    fn best_by_ties_keep_first_member() {
        let group = SourceGroup::new(vec![
            Source::new("first", "https://a.invalid/1", AdultStatus::NonAdult),
            Source::new("second", "https://a.invalid/2", AdultStatus::NonAdult),
        ]);
        let pick = group.family().unwrap().best_by(|_| 0);
        assert_eq!(pick.source().name(), "first");
    }

    #[test]
    fn adult_only_for_adult_only_group() {
        assert!(
            SourceGroup::single(source(AdultStatus::AdultOnly))
                .adult()
                .is_some()
        );
        assert!(
            SourceGroup::single(source(AdultStatus::Mixed))
                .adult()
                .is_none()
        );
    }
}
