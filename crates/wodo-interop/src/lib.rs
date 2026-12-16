//! Wodo interop: the pure import/export core for Wodo's data portability.
//!
//! Everything needed to convert an external issue tracker (Jira, Linear, …)
//! into a `wodo-space-export-v2` archive, and to rebuild a space's Yjs
//! documents from one. It depends on no server infrastructure — no database,
//! no search index, no object storage, no realtime-collab server — so it is
//! safe to reuse anywhere a `SpaceExport` is produced or consumed.
//!
//! - [`import`] — `build_space_from_export` + the Jira/Linear converters & fetchers
//! - [`export`] — the `SpaceExport` types and ZIP packaging
//! - [`rich_text_markdown`] — rich text ↔ markdown plus the editor's tags
//!   (MCP reads and writes, templates)
//! - [`markdown`] — Markdown → Yjs `XmlFragment` encoding (importers)
//! - [`template`] — template type definitions + instantiation helpers
//! - [`filter_token`] — saved-view filter UUID codec
//! - [`fields`] — custom field definitions and values: types, validation, Yjs reading

pub mod export;
pub mod fields;
pub mod filter_token;
pub mod import;
pub mod markdown;
pub mod rich_text_markdown;
pub mod template;
pub mod yrs_xml_copy;
