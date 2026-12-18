//! Domain model for tvs-mobile. No IO lives in this crate: parsing,
//! probing, storage and serving are layered on top of these types.

pub mod net;
pub mod source;

pub use source::{
    AdultGroup, AdultSource, AdultStatus, FamilyGroup, FamilySource, Source, SourceGroup,
};
