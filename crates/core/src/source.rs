//! Source model and adult tagging.
//!
//! Adult isolation is a type-level guarantee, not a filter that callers
//! must remember to apply: family subscription renderers accept only
//! `&[FamilySource]`, and a `FamilySource` can only be obtained from a
//! [`SourceGroup`] whose strictest effective member status is
//! [`AdultStatus::NonAdult`]. Group-level construction matters: mirror
//! variants of one site form a group, and a clean-looking variant must not
//! carry a mixed group into the family tier.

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
}

impl Source {
    /// Create a source with its classified adult status.
    #[must_use]
    pub fn new(name: String, api_url: String, adult_status: AdultStatus) -> Self {
        Self {
            name,
            api_url,
            adult_status,
            manual_override: None,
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

    /// Set or clear the operator's manual override.
    pub fn set_manual_override(&mut self, status: Option<AdultStatus>) {
        self.manual_override = status;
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

    /// Pick the family-tier representative: the first member, but only
    /// when the whole group is confirmed non-adult. Variant ranking by
    /// probe score happens before grouping; isolation is decided here.
    #[must_use]
    pub fn family_pick(&self) -> Option<FamilySource<'_>> {
        match self.effective_status() {
            AdultStatus::NonAdult => self.members.first().map(|source| FamilySource { source }),
            _ => None,
        }
    }

    /// Pick the adult-tier representative: only for confirmed adult-only
    /// groups. Mixed and unknown groups enter neither tier.
    #[must_use]
    pub fn adult_pick(&self) -> Option<AdultSource<'_>> {
        match self.effective_status() {
            AdultStatus::AdultOnly => self.members.first().map(|source| AdultSource { source }),
            _ => None,
        }
    }
}

/// A source proven family-safe at group level. Private field; the only
/// construction path is [`SourceGroup::family_pick`].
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
/// construction path is [`SourceGroup::adult_pick`].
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
                .family_pick()
                .is_some()
        );
        for status in [
            AdultStatus::AdultOnly,
            AdultStatus::Mixed,
            AdultStatus::Unknown,
        ] {
            assert!(SourceGroup::single(source(status)).family_pick().is_none());
        }
    }

    #[test]
    fn mixed_member_blocks_clean_variant_from_family() {
        // The best variant looks NonAdult, but a Mixed mirror variant
        // makes the whole group mixed: no family pick.
        let group = SourceGroup::new(vec![
            source(AdultStatus::NonAdult),
            source(AdultStatus::Mixed),
        ]);
        assert_eq!(group.effective_status(), AdultStatus::Mixed);
        assert!(group.family_pick().is_none());
        assert!(group.adult_pick().is_none());
    }

    #[test]
    fn manual_override_wins_both_ways() {
        let mut cleared = source(AdultStatus::Unknown);
        cleared.set_manual_override(Some(AdultStatus::NonAdult));
        assert!(SourceGroup::single(cleared).family_pick().is_some());

        let mut flagged = source(AdultStatus::NonAdult);
        flagged.set_manual_override(Some(AdultStatus::Mixed));
        assert!(SourceGroup::single(flagged).family_pick().is_none());
    }

    #[test]
    fn group_status_uses_effective_status() {
        // Raw statuses are all NonAdult; the override makes one Mixed.
        let mut overridden = source(AdultStatus::NonAdult);
        overridden.set_manual_override(Some(AdultStatus::Mixed));
        let group = SourceGroup::new(vec![source(AdultStatus::NonAdult), overridden]);
        assert_eq!(group.effective_status(), AdultStatus::Mixed);
        assert!(group.family_pick().is_none());
    }

    #[test]
    fn adult_pick_only_for_adult_only_group() {
        assert!(
            SourceGroup::single(source(AdultStatus::AdultOnly))
                .adult_pick()
                .is_some()
        );
        assert!(
            SourceGroup::single(source(AdultStatus::Mixed))
                .adult_pick()
                .is_none()
        );
    }
}
