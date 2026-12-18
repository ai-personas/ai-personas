//! Commit a derived document or page image in the same transaction as its receipt.
use super::{control_observation, failure, Operation, Result, ReturnedFile, Store};
use crate::neural::{context, html_print, tools::RenderPdf};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::path::Path;

pub(super) async fn execute(
    root: &Path,
    work: &str,
    actor: &str,
    op: Operation,
) -> Result<(Value, Option<ReturnedFile>)> {
    let root = root.to_owned();
    let work = work.to_owned();
    let actor = actor.to_owned();
    tokio::task::spawn_blocking(move || {
        let store = Store::open(&root)?;
        let stopped = || control_observation(&store, &work, &actor).is_some();
        match op.tool.as_str() {
            "document.print_html" => {
                let input = serde_json::from_value(op.input)?;
                let (mut result, pdf) = html_print::print_retained(&store.db, &input, stopped);
                if let Some(err) = result["error"].as_str() {
                    result["error"] =
                        json!(super::sanitize_user_facing_error_for_db(&store.db, err));
                }
                Ok((result, pdf.map(ReturnedFile::Pdf)))
            }
            "document.render_pdf" => {
                render(&store.db, &actor, serde_json::from_value(op.input)?, stopped)
            }
            _ => Err(failure("Unknown document effect")),
        }
    })
    .await?
}

fn render(
    db: &Connection,
    actor: &str,
    input: RenderPdf,
    stopped: impl FnMut() -> bool,
) -> Result<(Value, Option<ReturnedFile>)> {
    let mut result = json!({
        "success": false,
        "source": input.reference,
        "page": input.page,
        "automatic_retry": false
    });
    let source = context::byte_resource_for(db, Some(actor), &input.reference)
        .map(|res| (res.digest, res.bytes));
    let (digest, bytes) = match source {
        Ok(source) => source,
        Err(error) => {
            result["error"] = json!(super::sanitize_user_facing_error_for_db(
                db,
                &error.to_string(),
            ));
            return Ok((result, None));
        }
    };
    result["source_bytes"] = json!(format!("object:{digest}"));
    result["source_byte_count"] = json!(bytes.len());
    let rendered = crate::pdf_preview::render_with_control(&bytes, input.page, stopped);
    match rendered {
        Ok(page) => {
            let receipt = json!({
                "success": true,
                "source": input.reference,
                "source_bytes": format!("object:{digest}"),
                "source_byte_count": bytes.len(),
                "page": input.page,
                "page_count": page.page_count,
                "renderer": "Poppler pdftoppm",
                "width": page.width,
                "height": page.height,
                "mime": "image/png",
                "bytes": page.png.len()
            });
            Ok((receipt, Some(ReturnedFile::PageImage(page.png))))
        }
        Err(error) => {
            result["error"] = json!(super::sanitize_user_facing_error_for_db(
                db,
                &error.to_string(),
            ));
            if let Some(count) = error.page_count {
                result["page_count"] = json!(count);
            }
            Ok((result, None))
        }
    }
}
