//! Store complete returned bytes atomically with their terminal outbox receipt.
use crate::neural::{store, web, web_browse, web_search, Result};
use rusqlite::Connection;
use serde_json::{json, Value};

pub(super) enum ReturnedFile {
    ProjectZip(crate::neural::workspace::bundle::Capture),
    PageImage(Vec<u8>),
    Pdf(Vec<u8>),
    Web(web::Body),
    WebSearch(web_search::Output),
    WebBrowse(web_browse::Output),
}

pub(super) struct PreparedReturnedFile {
    blobs: Vec<(&'static str, String, Vec<u8>)>,
    manifest_digest: Option<String>,
    links_digest: Option<String>,
    screenshot_digest: Option<String>,
    primary_digest: String,
    set_image_blob: bool,
}

impl ReturnedFile {
    /// Pre-serialize and SHA-256-hash all returned byte payloads completely
    /// outside SQLite's `BEGIN IMMEDIATE` write lock.
    pub(super) fn prepare(self) -> Result<PreparedReturnedFile> {
        let mut blobs = Vec::with_capacity(3);
        let mut manifest_digest = None;
        let mut links_digest = None;
        let mut screenshot_digest = None;
        let mut set_image_blob = false;
        let primary_digest = match self {
            Self::ProjectZip(capture) => {
                let manifest_bytes = serde_json::to_vec(&capture.members)?;
                let manifest = crate::store::sha256_bytes(&manifest_bytes);
                blobs.push(("application/json", manifest.clone(), manifest_bytes));
                manifest_digest = Some(manifest);
                let zip_digest = crate::store::sha256_bytes(&capture.bytes);
                blobs.push(("application/zip", zip_digest.clone(), capture.bytes));
                zip_digest
            }
            Self::Web(body) => {
                let digest = crate::store::sha256_bytes(&body.bytes);
                blobs.push((body.media, digest.clone(), body.bytes));
                digest
            }
            Self::WebSearch(output) => {
                let digest = crate::store::sha256_bytes(&output.results_json);
                blobs.push(("application/json", digest.clone(), output.results_json));
                digest
            }
            Self::WebBrowse(output) => {
                if let Some(links) = output.links_json {
                    let digest = crate::store::sha256_bytes(&links);
                    blobs.push(("application/json", digest.clone(), links));
                    links_digest = Some(digest);
                }
                if let Some(png) = output.screenshot_png {
                    let digest = crate::store::sha256_bytes(&png);
                    blobs.push(("image/png", digest.clone(), png));
                    screenshot_digest = Some(digest);
                }
                let text_digest = crate::store::sha256_bytes(&output.text_bytes);
                blobs.push((
                    "text/plain; charset=utf-8",
                    text_digest.clone(),
                    output.text_bytes,
                ));
                text_digest
            }
            Self::Pdf(bytes) => {
                let digest = crate::store::sha256_bytes(&bytes);
                blobs.push(("application/pdf", digest.clone(), bytes));
                digest
            }
            Self::PageImage(bytes) => {
                let digest = crate::store::sha256_bytes(&bytes);
                blobs.push(("image/png", digest.clone(), bytes));
                set_image_blob = true;
                digest
            }
        };
        Ok(PreparedReturnedFile {
            blobs,
            manifest_digest,
            links_digest,
            screenshot_digest,
            primary_digest,
            set_image_blob,
        })
    }
}

impl PreparedReturnedFile {
    pub(super) fn retain(&self, db: &Connection, result: &mut Value) -> Result<()> {
        for (media, digest, bytes) in &self.blobs {
            store::put_prehashed_bytes(db, digest, media, bytes)?;
        }
        if let Some(manifest) = &self.manifest_digest {
            result["manifest"] = json!(format!("object:{manifest}"));
        }
        if let Some(links) = &self.links_digest {
            result["links_reference"] = json!(format!("object:{links}"));
        }
        if let Some(shot) = &self.screenshot_digest {
            result["screenshot_reference"] = json!(format!("object:{shot}"));
        }
        if self.set_image_blob {
            result["image_blob"] = json!(self.primary_digest);
        }
        result["reference"] = json!(format!("object:{}", self.primary_digest));
        Ok(())
    }
}
