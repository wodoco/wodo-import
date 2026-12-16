//! Template types + instantiation helpers (the portable subset).
//!
//! `instantiate_template` and its date/UUID-remapping helpers are pure
//! (Yjs in, Yjs out — no I/O), so they live here and are reused by the import
//! builder. The template *serializer* is not part of this crate (it reads live
//! collaboration docs).

pub mod instantiator;
pub mod spec;
pub mod types;

pub use instantiator::{
    field_values_from_offsets, instantiate_template, DocumentManifestEntry, InstantiationResult,
};
pub use spec::{spec_to_template_content, TemplateSpec};
pub use types::{TemplateAttachment, TemplateContent};
