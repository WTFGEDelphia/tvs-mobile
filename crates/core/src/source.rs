//! Source model and adult tagging.
//!
//! Adult isolation is a type-level guarantee, not a filter that callers
//! must remember to apply: family subscription renderers accept only
//! `&[FamilySource]`, and a `FamilySource` can only be constructed from a
//! [`Source`] whose effective adult status is [`AdultStatus::NonAdult`].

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
    /// Strictness rank for mirror groups: a group takes the strictest
    /// status among its members so the "best variant" pick can never pull
    /// a mixed group into the family tier.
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

/// A single aggregated source (one CMS API endpoint).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    /// Display name.
    pub name: String,
    /// CMS API base URL.
    pub api_url: String,
    /// Classified adult status.
    pub adult_status: AdultStatus,
    /// Manual override set by the operator; wins over `adult_status`.
    pub manual_override: Option<AdultStatus>,
}

impl Source {
    /// The single entry point for adult classification. Callers must not
    /// read `adult_status` / `manual_override` directly for tier decisions.
    #[must_use]
    pub fn effective_status(&self) -> AdultStatus {
        self.manual_override.unwrap_or(self.adult_status)
    }
}

/// A source proven non-adult. Fields are private; the only construction
/// path is `TryFrom<&Source>`.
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

/// Error returned when a source may not enter the family tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotFamilySafe(pub AdultStatus);

impl core::fmt::Display for NotFamilySafe {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "source is not family-safe: {:?}", self.0)
    }
}

impl std::error::Error for NotFamilySafe {}

impl<'a> TryFrom<&'a Source> for FamilySource<'a> {
    type Error = NotFamilySafe;

    fn try_from(source: &'a Source) -> Result<Self, Self::Error> {
        match source.effective_status() {
            AdultStatus::NonAdult => Ok(Self { source }),
            other => Err(NotFamilySafe(other)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(status: AdultStatus, manual_override: Option<AdultStatus>) -> Source {
        Source {
            name: "example".to_owned(),
            api_url: "https://example.invalid/api".to_owned(),
            adult_status: status,
            manual_override,
        }
    }

    #[test]
    fn only_non_adult_enters_family() {
        assert!(FamilySource::try_from(&source(AdultStatus::NonAdult, None)).is_ok());
        for status in [
            AdultStatus::AdultOnly,
            AdultStatus::Mixed,
            AdultStatus::Unknown,
        ] {
            assert!(FamilySource::try_from(&source(status, None)).is_err());
        }
    }

    #[test]
    fn manual_override_wins_both_ways() {
        let cleared = source(AdultStatus::Unknown, Some(AdultStatus::NonAdult));
        assert!(FamilySource::try_from(&cleared).is_ok());
        let flagged = source(AdultStatus::NonAdult, Some(AdultStatus::Mixed));
        assert!(FamilySource::try_from(&flagged).is_err());
    }

    #[test]
    fn group_status_is_strictest_member() {
        let group = [
            AdultStatus::NonAdult,
            AdultStatus::Unknown,
            AdultStatus::NonAdult,
        ];
        let status = group
            .into_iter()
            .fold(AdultStatus::NonAdult, AdultStatus::strictest);
        assert_eq!(status, AdultStatus::Unknown);
    }
}
