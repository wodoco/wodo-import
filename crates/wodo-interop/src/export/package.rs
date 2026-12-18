//! Package a [`SpaceExport`] into the import-wizard ZIP archive.
//!
//! The archive layout mirrors what the export pipeline emits and what
//! [`crate::import::build_space_from_export`] (via the import wizard) consumes:
//!
//! ```text
//! data.json                         ← serde_json of the SpaceExport
//! attachments/{att_id}/{filename}   ← one entry per downloaded attachment blob
//! ```
//!
//! The archive streams: each entry's sizes follow its data (a data
//! descriptor) instead of being patched into its header afterwards, so the
//! sink is written once, front to back, and never seeks. The server stages
//! it in S3 piece by piece while the fetch runs; the CLI writes a file.

use std::io::Write;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncWrite, AsyncWriteExt};
use zip::write::{SimpleFileOptions, StreamWriter};
use zip::{CompressionMethod, ZipWriter};

use crate::export::types::SpaceExport;
use crate::import::limits::{check_data_json, check_rich_text};

/// How much of an entry is compressed before it goes to the sink
const PART_BYTES: usize = 1024 * 1024;

/// Streaming writer for the import-wizard ZIP.
///
/// Attachments are added one at a time and written through to the sink `W`,
/// so the archive never lives in memory: one blob at a time, and at most a
/// part of it compressed. `W` is the injected destination: a file for the CLI,
/// S3 staging on the server. `data.json` is written **last** (in
/// [`finish`](Self::finish)) so the caller can backfill the export, e.g. real
/// attachment sizes learned during download, before it is serialized; readers
/// use the central directory, so entry order doesn't matter to them.
pub struct SpaceExportZip<W> {
    zip: ZipWriter<StreamWriter<Pending>>,
    pending: Pending,
    sink: W,
    written: u64,
    options: SimpleFileOptions,
}

/// Compressed bytes not yet in the sink. The ZIP writer is synchronous and the
/// sink is not: the writer fills this, and the archive empties it into the
/// sink after every part.
#[derive(Clone, Default)]
struct Pending(Arc<Mutex<Vec<u8>>>);

impl Pending {
    fn take(&self) -> Vec<u8> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

impl Write for Pending {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Move what the ZIP writer produced into the sink
async fn drain<W: AsyncWrite + Unpin>(
    pending: &Pending,
    sink: &mut W,
    written: &mut u64,
) -> std::io::Result<()> {
    let bytes = pending.take();
    if !bytes.is_empty() {
        sink.write_all(&bytes).await?;
        *written += bytes.len() as u64;
    }
    Ok(())
}

impl<W: AsyncWrite + Unpin + Send> SpaceExportZip<W> {
    /// Open the archive over `sink`.
    pub fn new(sink: W) -> Self {
        let pending = Pending::default();
        Self {
            zip: ZipWriter::new_stream(pending.clone()),
            pending,
            sink,
            written: 0,
            options: SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
        }
    }

    /// Stream one attachment blob into `attachments/{att_id}/{filename}`.
    pub async fn add_attachment(
        &mut self,
        att_id: &str,
        filename: &str,
        bytes: &[u8],
    ) -> Result<(), String> {
        self.add(&format!("attachments/{att_id}/{filename}"), bytes)
            .await
    }

    /// Write `data.json` (the serialized export) and close the archive and
    /// the sink. Returns the archive size in bytes, or an error for an export
    /// the import would refuse.
    pub async fn finish(mut self, export: &SpaceExport) -> Result<u64, String> {
        let json = serde_json::to_vec(export).map_err(|e| format!("serialize export: {e}"))?;
        check_data_json(&json).and_then(|()| check_rich_text(export))?;
        self.add("data.json", &json).await?;
        let Self {
            zip,
            pending,
            mut sink,
            mut written,
            ..
        } = self;
        zip.finish().map_err(|e| format!("finish zip: {e}"))?;
        drain(&pending, &mut sink, &mut written)
            .await
            .map_err(|e| format!("write zip: {e}"))?;
        sink.shutdown()
            .await
            .map_err(|e| format!("close zip: {e}"))?;
        Ok(written)
    }

    async fn add(&mut self, entry: &str, bytes: &[u8]) -> Result<(), String> {
        self.zip
            .start_file(entry, self.options)
            .map_err(|e| format!("start {entry}: {e}"))?;
        for part in bytes.chunks(PART_BYTES) {
            self.zip
                .write_all(part)
                .map_err(|e| format!("write {entry}: {e}"))?;
            drain(&self.pending, &mut self.sink, &mut self.written)
                .await
                .map_err(|e| format!("write {entry}: {e}"))?;
        }
        Ok(())
    }
}

/// Convenience: build the whole archive in memory and return its bytes. Prefer
/// [`SpaceExportZip`] for large or streamed exports; this is for small exports
/// and tests.
pub async fn write_space_export_zip(
    export: &SpaceExport,
    attachments: &[(String, String, Vec<u8>)],
) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    let mut zw = SpaceExportZip::new(&mut buf);
    for (att_id, filename, bytes) in attachments {
        zw.add_attachment(att_id, filename, bytes).await?;
    }
    zw.finish(export).await?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::import::{build_space_from_export, ImportMaps};
    use std::io::{Cursor, Read};
    use yrs::{ReadTxn, Transact};

    const ATTACH: &str = "77777777-7777-7777-7777-777777777777";

    fn tiny_export() -> SpaceExport {
        serde_json::from_value(serde_json::json!({
            "format": "wodo-space-export-v2",
            "exported_at": "2026-06-11T00:00:00Z",
            "space": {
                "id": "66666666-6666-6666-6666-666666666666",
                "name": "Demo", "slug": "demo", "region": "eu",
                "short_id_visible": true, "created_at": "2026-01-01T00:00:00Z"
            },
            "labels": {"order": [], "primary_label_id": null, "definitions": {}},
            "milestones": {"order": [], "definitions": {}},
            "cycles": [],
            "views": {"order": [], "definitions": {}},
            "items": [],
            "documents": [],
            "attachments": [{
                "id": ATTACH, "filename": "report.pdf",
                "content_type": "application/pdf", "size_bytes": 3,
                "uploaded_by": "22222222-2222-2222-2222-222222222222",
                "uploaded_at": "2026-05-02T09:14:00Z",
                "orphaned": false
            }],
            "users": [],
            "teams": []
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn round_trips_and_imports() {
        let export = tiny_export();
        let blobs = vec![(
            ATTACH.to_string(),
            "report.pdf".to_string(),
            b"PDF".to_vec(),
        )];

        let zip_bytes = write_space_export_zip(&export, &blobs).await.unwrap();
        assert!(zip_bytes.starts_with(b"PK"), "output is a ZIP");

        let mut archive = zip::ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        let names: Vec<String> = (0..archive.len())
            .map(|i| archive.by_index(i).unwrap().name().unwrap().to_string())
            .collect();
        assert!(names.contains(&"data.json".to_string()));
        assert!(
            names.contains(&format!("attachments/{ATTACH}/report.pdf")),
            "attachment entry present: {names:?}"
        );

        // data.json parses back into a SpaceExport …
        let mut json = Vec::new();
        archive
            .by_name("data.json")
            .unwrap()
            .read_to_end(&mut json)
            .unwrap();
        let parsed: SpaceExport = serde_json::from_slice(&json).unwrap();
        assert_eq!(parsed.space.name, "Demo");

        // … and is import-valid (build_space_from_export must not panic).
        let result = build_space_from_export(
            &parsed,
            "bbbbbbbb-0000-0000-0000-000000000002",
            "cccccccc-0000-0000-0000-000000000003",
            &ImportMaps::default(),
        );
        assert!(result.space_doc.transact().get_map("config").is_some());

        // The attachment blob survives the round-trip byte-for-byte.
        let mut pdf = Vec::new();
        archive
            .by_name(&format!("attachments/{ATTACH}/report.pdf"))
            .unwrap()
            .read_to_end(&mut pdf)
            .unwrap();
        assert_eq!(pdf, b"PDF");
    }
}
