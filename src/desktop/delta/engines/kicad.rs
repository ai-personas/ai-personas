//! KiCad (.kicad_sch, .kicad_pcb, .kicad_mod, .kicad_sym) visual/structural delta engine.

use super::super::{DeltaKey, DeltaResult, DeltaVisual};
use super::{
    binary_summary_result, decode_text, finish_result, DeltaComputeContext, DeltaEngine,
};
use crate::desktop::renderers::kicad::diff::compute_kicad_diff;
use crate::desktop::renderers::probe::FileProbe;
use std::sync::Arc;

const CAP_KICAD: u64 = 24 * 1024 * 1024;

pub struct KicadDeltaEngine;

impl DeltaEngine for KicadDeltaEngine {
    fn id(&self) -> &'static str {
        "delta.kicad"
    }

    fn score(&self, probe: &FileProbe) -> Option<i16> {
        if matches!(
            probe.format_id.as_str(),
            "kicad_sch" | "kicad_pcb" | "kicad_mod" | "kicad_sym"
        ) || matches!(
            probe.ext.as_str(),
            "kicad_sch" | "kicad_pcb" | "kicad_mod" | "kicad_sym"
        ) {
            Some(100)
        } else {
            None
        }
    }

    fn max_bytes(&self, _probe: &FileProbe) -> u64 {
        CAP_KICAD
    }

    fn compute(&self, ctx: &DeltaComputeContext<'_>) -> DeltaResult {
        let ext = if !ctx.probe.ext.is_empty() {
            ctx.probe.ext.as_str()
        } else {
            ctx.probe.format_id.as_str()
        };
        compute_kicad_result(
            ctx.key,
            ext,
            ctx.prev_bytes.as_deref(),
            &ctx.curr_bytes,
            ctx.prev_len,
            ctx.curr_len,
        )
    }
}

fn compute_kicad_result(
    key: &DeltaKey,
    ext: &str,
    prev_bytes: Option<&[u8]>,
    curr_bytes: &[u8],
    prev_len: Option<u64>,
    curr_len: u64,
) -> DeltaResult {
    let Some(curr_str) = decode_text(curr_bytes) else {
        return binary_summary_result(
            key,
            prev_len,
            curr_len,
            Some("KiCad file is not valid UTF-8 text".to_owned()),
        );
    };
    let prev_str = match prev_bytes {
        Some(bytes) => decode_text(bytes).unwrap_or_default(),
        None => String::new(),
    };

    match compute_kicad_diff(ext, &prev_str, &curr_str) {
        Ok(diff) => {
            let headline = diff.summary_line();
            let chips = diff.summary_chips();
            finish_result(
                key.clone(),
                headline,
                chips,
                DeltaVisual::Kicad(Arc::new(diff)),
            )
        }
        Err(err) => binary_summary_result(
            key,
            prev_len,
            curr_len,
            Some(format!("KiCad diff fallback: {err}")),
        ),
    }
}
