use super::*;
use crate::desktop::{
    colab_ui::ColabPanel,
    helpers::{self, CodexPaths},
    local_llm_ui::LocalLlmPanel,
};
use ai_personas::{neural::runner::AuthRoute, provider::AccessMode};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(super) enum SettingsTab {
    #[default]
    Connection,
    PersonaModels,
    Appearance,
    Workspace,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Choice {
    Codex,
    Platform,
    Anthropic,
    Gemini,
    OpenRouter,
    Remote,
    LocalLlm,
    Colab,
    Acp,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkspaceRouteKind {
    Empty,
    Uniform(AccessMode),
    Mixed,
    Unknown,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsFilePick {
    OpenRouterKey,
    PlatformKey,
    AnthropicKey,
    GeminiKey,
    RemoteKey,
    BackupArchive,
}

enum KeySaveTarget {
    Platform {
        override_cfg: Option<PendingConnectionOverride>,
    },
    OpenRouter {
        override_cfg: Option<PendingConnectionOverride>,
    },
    Anthropic {
        model: Option<String>,
        effort: Option<String>,
    },
    Gemini {
        model: Option<String>,
        effort: Option<String>,
    },
    Remote {
        endpoint: String,
        model: Option<String>,
        effort: Option<String>,
    },
}

struct RecalledSettings {
    platform_key_file: Option<String>,
    openrouter_key_file: Option<String>,
    anthropic_key_file: Option<String>,
    gemini_key_file: Option<String>,
    remote_cfg: Option<ai_personas::neural::runner::WorkspaceRemoteEndpointConfig>,
    local_cfg: Option<ai_personas::local_llm::WorkspaceLocalLlmConfig>,
    colab_cfg: Option<ai_personas::colab_cli::WorkspaceColabConfig>,
    acp_cfg: Option<ai_personas::neural::runner::WorkspaceAcpConfig>,
    codex_model_effort: Option<(String, String)>,
    platform_model_effort: Option<(String, String)>,
    openrouter_model_effort: Option<(String, String)>,
    anthropic_model_effort: Option<(String, String)>,
    gemini_model_effort: Option<(String, String)>,
    remote_model_effort: Option<(String, String)>,
}

pub(super) struct SettingsBodyOutcome {
    pub immediate_command: Option<Command>,
    pub start_workspace: bool,
    pub primary_label: Option<String>,
    pub primary_enabled: bool,
    pub primary_hover: Option<String>,
    pub primary_disabled_hover: Option<String>,
    pub secondary_label: Option<String>,
    pub secondary_enabled: bool,
    pub secondary_hover: Option<String>,
    pub selection_summary: Option<String>,
    pub selection_summary_hover: Option<String>,
    pub colab_action_required: Option<String>,
    pub backup_path: Option<std::path::PathBuf>,
}

const COLAB_AUTH_CACHE_TTL_SECS: u64 = 15 * 60;
const COLAB_AUTH_CACHE_MAX_BYTES: u64 = 65_536;

static LAST_VALID_COLAB_AUTH: std::sync::OnceLock<
    std::sync::Mutex<Option<(ai_personas::colab_cli::ColabAuthMode, u64)>>,
> = std::sync::OnceLock::new();

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(serde::Deserialize)]
struct DiskCachedColabAuth {
    auth_mode: ai_personas::colab_cli::ColabAuthMode,
    cached_at_unix: u64,
    status: ai_personas::colab_cli::ColabAuthStatus,
}

fn read_disk_cached_colab_auth_valid(auth_mode: ai_personas::colab_cli::ColabAuthMode) -> bool {
    let Some(path) = ai_personas::colab_cli::state_dir().map(|d| d.join("auth-cache.json")) else {
        return false;
    };
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return false;
    };
    if ai_personas::platform::is_reparse_or_symlink(&meta)
        || !meta.is_file()
        || meta.len() > COLAB_AUTH_CACHE_MAX_BYTES
    {
        return false;
    }
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return false;
    };
    if raw.len() as u64 > COLAB_AUTH_CACHE_MAX_BYTES {
        return false;
    }
    let Ok(entry) = serde_json::from_str::<DiskCachedColabAuth>(&raw) else {
        return false;
    };
    if entry.auth_mode != auth_mode {
        return false;
    }
    let now = unix_now_secs();
    let Some(age) = now.checked_sub(entry.cached_at_unix) else {
        return false;
    };
    let max_ttl = match &entry.status {
        ai_personas::colab_cli::ColabAuthStatus::SignedIn {
            expires_in_min: Some(mins),
            ..
        } => {
            let Some(remaining) = mins.saturating_mul(60).checked_sub(60) else {
                return false;
            };
            COLAB_AUTH_CACHE_TTL_SECS.min(remaining)
        }
        ai_personas::colab_cli::ColabAuthStatus::SignedIn { .. } => COLAB_AUTH_CACHE_TTL_SECS,
        _ => return false,
    };
    max_ttl > 0 && age < max_ttl
}

fn has_valid_cached_colab_auth(auth_mode: ai_personas::colab_cli::ColabAuthMode) -> bool {
    if read_disk_cached_colab_auth_valid(auth_mode) {
        return true;
    }
    if let Some(lock) = LAST_VALID_COLAB_AUTH.get() {
        if let Ok(guard) = lock.lock() {
            if let Some((cached_mode, cached_at)) = *guard {
                if cached_mode == auth_mode
                    && unix_now_secs().saturating_sub(cached_at) < COLAB_AUTH_CACHE_TTL_SECS
                {
                    return true;
                }
            }
        }
    }
    false
}

fn record_colab_auth_cache(auth_mode: ai_personas::colab_cli::ColabAuthMode, signed_in: bool) {
    let lock = LAST_VALID_COLAB_AUTH.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        if signed_in {
            *guard = Some((auth_mode, unix_now_secs()));
        } else if guard.is_some_and(|(m, _)| m == auth_mode) {
            *guard = None;
        }
    }
}

fn short_colab_engine_label(engine: ai_personas::colab_cli::ColabServingEngine) -> &'static str {
    use ai_personas::colab_cli::ColabServingEngine;
    match engine {
        ColabServingEngine::Auto => "Auto",
        ColabServingEngine::LlamaServer => "llama-server",
        ColabServingEngine::Vllm => "vLLM",
        ColabServingEngine::Sglang => "SGLang",
        ColabServingEngine::VllmTpu => "vLLM-TPU",
        ColabServingEngine::SglangJax => "SGLang-JAX",
        ColabServingEngine::Ollama => "Ollama",
    }
}

fn compact_cta_model_name(short_model: &str) -> String {
    let trimmed = short_model.trim();
    const MAX_CHARS: usize = 26;
    if trimmed.chars().count() <= MAX_CHARS {
        trimmed.to_owned()
    } else {
        let mut out: String = trimmed.chars().take(MAX_CHARS - 1).collect();
        out.push('…');
        out
    }
}

/// Reconcile a saved workspace Colab config against a live managed fallback runtime
/// so reopening Settings reflects the actual running accelerator & model after fallback.
fn reconcile_colab_cfg_with_live(
    cfg: &ai_personas::colab_cli::WorkspaceColabConfig,
    workspace_model: Option<&str>,
) -> (ai_personas::colab_cli::WorkspaceColabConfig, Option<String>) {
    let mut effective = cfg.clone();
    let mut effective_model = workspace_model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    if let Some(live) = ai_personas::colab_cli::load_live_colab_state()
        .filter(|s| s.status.eq_ignore_ascii_case("running"))
    {
        if ai_personas::colab_cli::endpoint_matches_managed(&live, &cfg.endpoint_base) {
            let fell_back = live.requested_accelerator == Some(cfg.accelerator)
                || live
                    .fallback_note
                    .as_deref()
                    .is_some_and(|n| !n.trim().is_empty())
                || live
                    .requested_model_id
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|rm| {
                        effective_model
                            .as_deref()
                            .is_some_and(|wm| wm.eq_ignore_ascii_case(rm))
                    });
            let live_model = live.model_id.trim();
            if fell_back && !live_model.is_empty() {
                effective.accelerator = live.accelerator;
                effective.high_mem = live.high_mem && live.accelerator.supports_high_mem();
                effective.engine = if live.engine
                    == ai_personas::colab_cli::ColabServingEngine::LlamaServer
                    && !live.accelerator.is_tpu()
                {
                    ai_personas::colab_cli::ColabServingEngine::Auto
                } else {
                    live.engine
                };
                if !live.hf_repo.trim().is_empty() {
                    effective.hf_repo = Some(live.hf_repo.trim().to_owned());
                    effective.hf_file = live
                        .hf_file
                        .as_deref()
                        .map(str::trim)
                        .filter(|f| !f.is_empty())
                        .map(ToOwned::to_owned);
                }
                effective_model = Some(live_model.to_owned());
            }
        }
    }
    (effective, effective_model)
}

type WorkspaceColabCfgCacheMap = std::collections::HashMap<
    std::path::PathBuf,
    (u64, Option<ai_personas::colab_cli::WorkspaceColabConfig>),
>;

type KeySaveReceiver = (
    &'static str,
    std::sync::mpsc::Receiver<(Result<std::path::PathBuf, String>, KeySaveTarget)>,
);

static WORKSPACE_COLAB_CFG_CACHE: std::sync::OnceLock<
    std::sync::Mutex<WorkspaceColabCfgCacheMap>,
> = std::sync::OnceLock::new();

fn store_cached_workspace_colab_cfg(
    canonical_root: &std::path::Path,
    snapshot_generation: u64,
    cfg: Option<ai_personas::colab_cli::WorkspaceColabConfig>,
) {
    if snapshot_generation == 0 {
        return;
    }
    let cache = WORKSPACE_COLAB_CFG_CACHE
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    if let Ok(mut guard) = cache.lock() {
        if let Some((existing_gen, _)) = guard.get(canonical_root) {
            if *existing_gen > snapshot_generation {
                return;
            }
        }
        if guard.len() >= 16 && !guard.contains_key(canonical_root) {
            guard.clear();
        }
        guard.insert(canonical_root.to_path_buf(), (snapshot_generation, cfg));
    }
}

fn read_workspace_colab_cfg_cached(
    root: &std::path::Path,
    canonical_root: &std::path::Path,
    snapshot_generation: u64,
    status: &Value,
) -> Option<ai_personas::colab_cli::WorkspaceColabConfig> {
    if let Some(config_val) = status.get("config") {
        let status_cfg = &config_val["colab_cli"];
        let parsed = status_cfg
            .is_object()
            .then(|| {
                serde_json::from_value::<ai_personas::colab_cli::WorkspaceColabConfig>(
                    status_cfg.clone(),
                )
                .ok()
            })
            .flatten();
        store_cached_workspace_colab_cfg(canonical_root, snapshot_generation, parsed.clone());
        return parsed;
    }
    if snapshot_generation > 0 && !status.is_null() {
        let cache = WORKSPACE_COLAB_CFG_CACHE
            .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
        if let Ok(guard) = cache.lock() {
            if let Some((cached_gen, cached)) = guard.get(canonical_root) {
                if *cached_gen == snapshot_generation {
                    return cached.clone();
                }
            }
        }
    }
    let fresh = read_workspace_colab_cfg_sync(root);
    if !status.is_null() {
        store_cached_workspace_colab_cfg(canonical_root, snapshot_generation, fresh.clone());
    }
    fresh
}

fn read_workspace_colab_cfg_sync(
    root: &std::path::Path,
) -> Option<ai_personas::colab_cli::WorkspaceColabConfig> {
    let db = data::open(root).ok()?;
    let raw: String = db
        .query_row(
            "SELECT json_extract(CAST(o.bytes AS TEXT),'$.colab_cli')
                FROM heads h JOIN objects o ON o.digest=h.digest
                WHERE h.kind='config' AND h.id='runtime'
                AND json_type(CAST(o.bytes AS TEXT),'$.colab_cli')='object'",
            [],
            |r| r.get(0),
        )
        .ok()?;
    serde_json::from_str::<ai_personas::colab_cli::WorkspaceColabConfig>(&raw).ok()
}

/// Two-pass segmented tab rail that processes clicks BEFORE painting so active
/// selection updates on the exact click frame with zero double-highlighting,
/// and always triggers an immediate repaint on change.
fn show_segmented_tabs<T: PartialEq + Copy>(
    ui: &mut Ui,
    id: impl std::hash::Hash,
    current: &mut T,
    items: &[(T, &str)],
    tone: Option<Color32>,
) -> bool {
    let p = theme::palette(ui);
    let rail_fill = if p.dark { p.plinth } else { p.header };
    let mut changed = false;
    ui.push_id(id, |ui| {
        egui::Frame::new()
            .fill(rail_fill)
            .stroke(Stroke::new(1.0_f32, p.hairline))
            .corner_radius(7)
            .inner_margin(egui::Margin::same(3))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(3.0_f32, 3.0_f32);
                    let pad_x = 10.0_f32;
                    let pad_y = 4.5_f32;
                    let mut slots = Vec::with_capacity(items.len());
                    for &(value, label) in items {
                        let measure_galley =
                            egui::WidgetText::from(design::semibold(label, 13.0_f32)).into_galley(
                                ui,
                                Some(egui::TextWrapMode::Extend),
                                f32::INFINITY,
                                egui::FontSelection::Default,
                            );
                        let total_w = (pad_x * 2.0_f32 + measure_galley.size().x).ceil();
                        let total_h = (measure_galley.size().y + pad_y * 2.0_f32)
                            .max(26.0_f32)
                            .ceil();
                        let (rect, resp) = ui.allocate_exact_size(
                            egui::vec2(total_w, total_h),
                            egui::Sense::click(),
                        );
                        let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                        if resp.clicked() && *current != value {
                            *current = value;
                            changed = true;
                            ui.ctx().request_repaint();
                        }
                        slots.push((value, label, rect, resp));
                    }
                    for (value, label, rect, resp) in slots {
                        let active = *current == value;
                        let hovered = resp.hovered();
                        let focused = resp.has_focus();
                        let label_rich = if active {
                            design::semibold(label, 13.0_f32)
                        } else {
                            design::medium(label, 13.0_f32)
                        };
                        let label_galley = egui::WidgetText::from(label_rich).into_galley(
                            ui,
                            Some(egui::TextWrapMode::Extend),
                            f32::INFINITY,
                            egui::FontSelection::Default,
                        );
                        let (fill, stroke, text_col) = if active {
                            if let Some(accent_tone) = tone {
                                let f = p.wash(accent_tone);
                                let ink = p.ink_on(accent_tone, f);
                                (f, Stroke::new(1.0_f32, p.border_for(accent_tone)), ink)
                            } else {
                                (p.panel, Stroke::new(1.0_f32, p.border), p.text)
                            }
                        } else if hovered {
                            (p.hover.gamma_multiply(0.78_f32), Stroke::NONE, p.text)
                        } else {
                            (Color32::TRANSPARENT, Stroke::NONE, p.muted)
                        };
                        let painter = ui.painter();
                        if fill != Color32::TRANSPARENT {
                            painter.rect_filled(rect, 5.0_f32, fill);
                        }
                        let final_stroke = if focused {
                            Stroke::new(1.2_f32, tone.map(|t| p.ink(t)).unwrap_or(p.accent))
                        } else {
                            stroke
                        };
                        if final_stroke != Stroke::NONE {
                            painter.rect_stroke(
                                rect,
                                5.0_f32,
                                final_stroke,
                                egui::StrokeKind::Inside,
                            );
                        }
                        if active && tone.is_none() && rect.width() > 10.0_f32 {
                            painter.line_segment(
                                [
                                    egui::pos2(rect.left() + 4.0_f32, rect.top() + 1.0_f32),
                                    egui::pos2(rect.right() - 4.0_f32, rect.top() + 1.0_f32),
                                ],
                                Stroke::new(1.0_f32, p.specular),
                            );
                        }
                        let label_sz = label_galley.size();
                        painter.galley(
                            egui::pos2(
                                rect.center().x - label_sz.x * 0.5_f32,
                                rect.center().y - label_sz.y * 0.5_f32,
                            ),
                            label_galley,
                            text_col,
                        );
                        resp.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::WidgetType::SelectableLabel,
                                ui.is_enabled(),
                                active,
                                label,
                            )
                        });
                    }
                });
            });
    });
    changed
}

fn parse_access_mode(value: &Value) -> Option<AccessMode> {
    serde_json::from_value::<AccessMode>(value.clone()).ok()
}

fn detect_workspace_route(people: &[Value]) -> WorkspaceRouteKind {
    if people.is_empty() {
        return WorkspaceRouteKind::Empty;
    }
    let mut first: Option<AccessMode> = None;
    for person in people {
        let Some(mode) = parse_access_mode(&person["body"]["provider"]["mode"]) else {
            return WorkspaceRouteKind::Unknown;
        };
        match first {
            None => first = Some(mode),
            Some(prev) if prev == mode => {}
            Some(prev) => {
                let both_codex = matches!(prev, AccessMode::ChatgptOAuth | AccessMode::SiwcOAuth)
                    && matches!(mode, AccessMode::ChatgptOAuth | AccessMode::SiwcOAuth);
                if !both_codex {
                    return WorkspaceRouteKind::Mixed;
                }
            }
        }
    }
    match first {
        Some(mode) => WorkspaceRouteKind::Uniform(mode),
        None => WorkspaceRouteKind::Unknown,
    }
}

fn default_private_key_path(filename: &str) -> std::path::PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            ai_personas::platform::home_dir()
                .unwrap_or_else(|| std::path::PathBuf::from("."))
                .join(".local/state")
        })
        .join("ai-personas/keys")
        .join(filename)
}

fn is_local_model_slug(model: &str) -> bool {
    model.trim().starts_with("hf/")
}

fn workspace_source_label(people: &[Value], include_hf_hint: bool) -> &'static str {
    match detect_workspace_route(people) {
        WorkspaceRouteKind::Uniform(AccessMode::ColabCli) => return "Google Colab",
        WorkspaceRouteKind::Uniform(AccessMode::LocalLlm) => {
            return if include_hf_hint {
                "Local LLM (hf/…)"
            } else {
                "Local LLM"
            };
        }
        WorkspaceRouteKind::Uniform(AccessMode::Acp) => return "ACP Harness",
        WorkspaceRouteKind::Uniform(mode) => {
            return crate::desktop::neural::access_mode_route_badge(mode);
        }
        _ => {}
    }
    let any_colab = people.iter().any(|p| {
        parse_access_mode(&p["body"]["provider"]["mode"]) == Some(AccessMode::ColabCli)
    });
    let any_non_colab_local = people.iter().any(|p| {
        let mode = parse_access_mode(&p["body"]["provider"]["mode"]);
        mode == Some(AccessMode::LocalLlm)
            || (mode != Some(AccessMode::ColabCli)
                && is_local_model_slug(s(&p["body"]["provider"], "model")))
    });
    match (any_colab, any_non_colab_local) {
        (true, true) => "Local LLM / Google Colab",
        (true, false) => "Google Colab",
        (false, true) if include_hf_hint => "Local LLM (hf/…)",
        (false, true) => "Local LLM",
        (false, false) => "another provider",
    }
}

fn valid_identifier(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty() && !trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn spawn_file_dialog(
    ctx: &egui::Context,
    title: &'static str,
    save_name: Option<&'static str>,
) -> std::sync::mpsc::Receiver<Option<std::path::PathBuf>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let wake_ctx = ctx.clone();
    std::thread::spawn(move || {
        let mut picker = rfd::FileDialog::new().set_title(title);
        let chosen = if let Some(name) = save_name {
            picker = picker.set_file_name(name);
            picker.save_file()
        } else {
            picker.pick_file()
        };
        let _ = tx.send(chosen);
        wake_ctx.request_repaint_of(egui::ViewportId::ROOT);
    });
    rx
}

struct BoxLabelEntry {
    badge: String,
    title: String,
    guarantees: String,
    live_summary: String,
}

struct CachedBoxLabels {
    meta_line: String,
    workspace_inspected: bool,
    labels: Vec<BoxLabelEntry>,
    pretty_json: String,
    notice: Option<String>,
}

fn json_u64(v: &Value) -> u64 {
    v.as_u64()
        .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
        .unwrap_or(0)
}

fn sum_json_map(v: &Value) -> u64 {
    v.as_object()
        .map(|m| m.values().map(json_u64).sum::<u64>())
        .unwrap_or(0)
}

fn summarize_str_list(v: &Value, max_items: usize) -> String {
    let Some(arr) = v.as_array() else {
        return "none".to_owned();
    };
    let items: Vec<&str> = arr
        .iter()
        .filter_map(Value::as_str)
        .filter(|item| !item.is_empty())
        .collect();
    if items.is_empty() {
        return "none".to_owned();
    }
    if items.len() <= max_items {
        items.join(", ")
    } else {
        format!(
            "{} (+{} more)",
            items[..max_items].join(", "),
            items.len() - max_items
        )
    }
}

fn short_digest(hex: &str) -> String {
    if hex.is_empty() {
        "none".to_owned()
    } else {
        hex.chars().take(12).collect()
    }
}

fn summarize_box_labels(box_labels: &Value) -> Vec<BoxLabelEntry> {
    let static_hint = "Static declaration (workspace not inspected)";

    let l1 = &box_labels["character_compass_interface"];
    let e1 = BoxLabelEntry {
        badge: format!("{:02}", l1["label_number"].as_u64().unwrap_or(1)),
        title: l1["title"]
            .as_str()
            .unwrap_or("Character compass interface")
            .to_owned(),
        guarantees: format!(
            "Contract v{} ({}) · {}→{} compass · private single-owner weights · no background mutation or decay timers · separate wrapper & numerical digests.",
            l1["feature_contract_version"].as_u64().unwrap_or(0),
            short_digest(l1["feature_contract_digest"].as_str().unwrap_or("")),
            json_u64(&l1["input_count"]),
            json_u64(&l1["output_count"]),
        ),
        live_summary: if let Some(live) = l1["live_personas"].as_object() {
            let distinct_weights = live
                .get("distinct_active_weight_digests")
                .filter(|v| !v.is_null())
                .or_else(|| live.get("distinct_active_model_digests"))
                .unwrap_or(&Value::Null);
            format!(
                "Live: {} personas ({} active, {} bootstrap, {} retired) · {} distinct weight digests.",
                json_u64(live.get("total").unwrap_or(&Value::Null)),
                json_u64(live.get("active").unwrap_or(&Value::Null)),
                json_u64(live.get("bootstrap").unwrap_or(&Value::Null)),
                json_u64(live.get("retired").unwrap_or(&Value::Null)),
                json_u64(distinct_weights),
            )
        } else {
            static_hint.to_owned()
        },
    };

    let l2 = &box_labels["direct_reasoning_provider"];
    let e2 = BoxLabelEntry {
        badge: format!("{:02}", l2["label_number"].as_u64().unwrap_or(2)),
        title: l2["title"]
            .as_str()
            .unwrap_or("Direct reasoning provider")
            .to_owned(),
        guarantees: format!(
            "{} direct access modes · no Codex CLI orchestrator in reasoning path · auth helper outside generation · account SHA-256 digests only (zero raw secrets).",
            l2["supported_access_modes"].as_array().map_or(0, Vec::len),
        ),
        live_summary: if let Some(live) = l2["live_configuration"].as_object() {
            let route = live
                .get("runtime_route")
                .and_then(|r| r["kind"].as_str())
                .unwrap_or("unconfigured");
            let modes = summarize_str_list(live.get("configured_modes").unwrap_or(&Value::Null), 3);
            let models =
                summarize_str_list(live.get("configured_models").unwrap_or(&Value::Null), 3);
            let acct_count = live
                .get("configured_account_sha256s")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            format!(
                "Live: route {route} · modes [{modes}] · models [{models}] · {acct_count} account SHA-256s."
            )
        } else {
            static_hint.to_owned()
        },
    };

    let l3 = &box_labels["persistence_and_atomic_recovery"];
    let e3 = BoxLabelEntry {
        badge: format!("{:02}", l3["label_number"].as_u64().unwrap_or(3)),
        title: l3["title"]
            .as_str()
            .unwrap_or("Persistence & atomic recovery")
            .to_owned(),
        guarantees: format!(
            "SQLite ({}) · {} + {} · atomic 5+1 gate · outbox committed before dispatch · Lanes A/B/C with destination check (no blind replay).",
            l3["store_format"]
                .as_str()
                .unwrap_or(ai_personas::neural::manifest::STORE_FORMAT),
            l3["journal_mode_required"].as_str().unwrap_or("WAL"),
            l3["synchronous_contract"].as_str().unwrap_or("FULL"),
        ),
        live_summary: if let Some(live) = l3["live_persistence"].as_object() {
            let jm = live
                .get("journal_mode")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let sync = live
                .get("synchronous")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let fk = if live
                .get("foreign_keys")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                "ON"
            } else {
                "OFF"
            };
            let auth_idx = if live
                .get("one_decision_authority_index_present")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                "present"
            } else {
                "missing"
            };
            let inv_total = sum_json_map(
                live.get("invocations_by_state").unwrap_or(&Value::Null),
            );
            let outbox_total = sum_json_map(live.get("outbox_by_state").unwrap_or(&Value::Null));
            let uncertain = json_u64(
                live.get("uncertain_outside_effects")
                    .unwrap_or(&Value::Null),
            );
            format!(
                "Live: journal={jm}, sync={sync}, FK={fk}, authority-idx={auth_idx} · {inv_total} invocations · {outbox_total} outbox ({uncertain} uncertain)."
            )
        } else {
            static_hint.to_owned()
        },
    };

    let l4 = &box_labels["execution_and_live_controls"];
    let e4 = BoxLabelEntry {
        badge: format!("{:02}", l4["label_number"].as_u64().unwrap_or(4)),
        title: l4["title"]
            .as_str()
            .unwrap_or("Execution & live controls")
            .to_owned(),
        guarantees: format!(
            "{} host tools · instant pause/cancel/stop · controls never wake sleeping stops · no stale-PID trust across reboots · SHA-256 workspace concurrency.",
            json_u64(&l4["host_tool_catalog_count"]),
        ),
        live_summary: if let Some(live) = l4["live_execution"].as_object() {
            let controls = live
                .get("controls")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let non_running = controls
                .iter()
                .filter(|c| c["state"].as_str() != Some("running"))
                .count();
            let jobs_total = sum_json_map(live.get("jobs_by_state").unwrap_or(&Value::Null));
            let wd = live
                .get("working_directory")
                .and_then(Value::as_str)
                .filter(|dir| !dir.is_empty());
            if let Some(dir) = wd {
                format!(
                    "Live: {} controls ({non_running} paused/stopped) · {jobs_total} jobs · working dir recorded ({dir}).",
                    controls.len(),
                )
            } else {
                format!(
                    "Live: {} controls ({non_running} paused/stopped) · {jobs_total} jobs · working dir unset.",
                    controls.len(),
                )
            }
        } else {
            static_hint.to_owned()
        },
    };

    let l5 = &box_labels["clear_workbench_assembly"];
    let rc = &l5["recovery_contract"];
    let e5 = BoxLabelEntry {
        badge: format!("{:02}", l5["label_number"].as_u64().unwrap_or(5)),
        title: l5["title"]
            .as_str()
            .unwrap_or("Clear-workbench assembly")
            .to_owned(),
        guarantees: format!(
            "{} recessed trays · lexical & regex search (no hidden vector DB or semantic picker) · byte-exact slices · zero-scissors recovery (no silent truncation or image downsampling).",
            l5["recessed_trays"].as_array().map_or(4, Vec::len),
        ),
        live_summary: format!(
            "Contract: RECOVERY_CONTRACT {} ({} B, sha256 {}) · {} core discovery tools.",
            if rc["present"].as_bool().unwrap_or(false) {
                "present"
            } else {
                "missing"
            },
            json_u64(&rc["bytes"]),
            short_digest(rc["sha256"].as_str().unwrap_or("")),
            l5["core_discovery_tools"].as_array().map_or(0, Vec::len),
        ),
    };

    let l6 = &box_labels["lifetime_experience_continuity"];
    let e6 = BoxLabelEntry {
        badge: format!("{:02}", l6["label_number"].as_u64().unwrap_or(6)),
        title: l6["title"]
            .as_str()
            .unwrap_or("Lifetime experience continuity")
            .to_owned(),
        guarantees: format!(
            "Single-event deduplication · {} epistemic source types · identity-level task-surviving development items · non-revisionist late reviews · no host-authored morals.",
            l6["epistemic_source_types"].as_array().map_or(5, Vec::len),
        ),
        live_summary: if let Some(live) = l6["live_experience"].as_object() {
            format!(
                "Live: {} events · {} open / {} closed development items · {} relationship notes.",
                json_u64(live.get("events_total").unwrap_or(&Value::Null)),
                json_u64(live.get("open_development_items").unwrap_or(&Value::Null)),
                json_u64(live.get("closed_development_items").unwrap_or(&Value::Null)),
                json_u64(live.get("relationship_notes_total").unwrap_or(&Value::Null)),
            )
        } else {
            static_hint.to_owned()
        },
    };

    let l7 = &box_labels["off_stage_comparison_setup"];
    let e7 = BoxLabelEntry {
        badge: format!("{:02}", l7["label_number"].as_u64().unwrap_or(7)),
        title: l7["title"]
            .as_str()
            .unwrap_or("Off-stage comparison setup")
            .to_owned(),
        guarantees: format!(
            "{} matched blind-twin evaluation · zero live tool or ledger authority · {} scientific verdicts (no single maturity score) · full observed evidence required for adoption.",
            l7["assessment_tool"].as_str().unwrap_or("persona.assess"),
            l7["supported_scientific_verdicts"]
                .as_array()
                .map_or(6, Vec::len),
        ),
        live_summary: if let Some(live) = l7["live_assessment"].as_object() {
            format!(
                "Live: {} assessments · {} candidates.",
                json_u64(live.get("assessments_total").unwrap_or(&Value::Null)),
                json_u64(live.get("candidates_total").unwrap_or(&Value::Null)),
            )
        } else {
            static_hint.to_owned()
        },
    };

    let l8 = &box_labels["observability_and_full_cost_meter"];
    let e8 = BoxLabelEntry {
        badge: format!("{:02}", l8["label_number"].as_u64().unwrap_or(8)),
        title: l8["title"]
            .as_str()
            .unwrap_or("Observability & full cost meter")
            .to_owned(),
        guarantees: format!(
            "Separate ledgers ({}) · unmeasured reported as \"{}\" (never 0) · meters failed calls, retries & assessments · tamper-evident character-use receipts.",
            summarize_str_list(&l8["separate_cost_ledgers"], 4),
            l8["unmeasured_metric_sentinel"]
                .as_str()
                .unwrap_or("unknown"),
        ),
        live_summary: if let Some(live) = l8["live_observability"].as_object() {
            format!(
                "Live: {} character-use receipts · {} retained provider outputs.",
                json_u64(
                    live.get("character_use_receipts_total")
                        .unwrap_or(&Value::Null),
                ),
                json_u64(
                    live.get("provider_outputs_retained_total")
                        .unwrap_or(&Value::Null),
                ),
            )
        } else {
            static_hint.to_owned()
        },
    };

    let l9 = &box_labels["truthful_migration_policy"];
    let e9 = BoxLabelEntry {
        badge: format!("{:02}", l9["label_number"].as_u64().unwrap_or(9)),
        title: l9["title"]
            .as_str()
            .unwrap_or("Truthful migration policy")
            .to_owned(),
        guarantees: format!(
            "Origins ({}) · no ghost second system prompt · synthetic backfilled comparisons blocked · preserves open promises, sleeping stops & Lane C checks.",
            summarize_str_list(&l9["supported_persona_origins"], 3),
        ),
        live_summary: if let Some(live) = l9["live_migration"].as_object() {
            let origins = live.get("personas_by_origin").unwrap_or(&Value::Null);
            let lane_c_outbox = json_u64(
                live.get("unresolved_lane_c_outbox_entries")
                    .unwrap_or(&Value::Null),
            );
            let lane_c_invocations = json_u64(
                live.get("unresolved_lane_c_invocations")
                    .unwrap_or(&Value::Null),
            );
            let lane_c_total = lane_c_outbox.saturating_add(lane_c_invocations);
            let lane_c_detail = if lane_c_total == 0 {
                "0 unresolved Lane C".to_owned()
            } else {
                format!(
                    "{lane_c_total} unresolved Lane C ({lane_c_outbox} outbox, {lane_c_invocations} calls)"
                )
            };
            format!(
                "Live: origins fresh={}, prose={}, compass={} · {} participations ({} sleeping stops) · {lane_c_detail}.",
                json_u64(&origins["fresh_seed"]),
                json_u64(&origins["imported_prose"]),
                json_u64(&origins["imported_compass"]),
                json_u64(live.get("participations_total").unwrap_or(&Value::Null)),
                json_u64(live.get("sleeping_stops_preserved").unwrap_or(&Value::Null)),
            )
        } else {
            static_hint.to_owned()
        },
    };

    let l10 = &box_labels["governance_sharing_and_privacy"];
    let e10 = BoxLabelEntry {
        badge: format!("{:02}", l10["label_number"].as_u64().unwrap_or(10)),
        title: l10["title"]
            .as_str()
            .unwrap_or("Governance, sharing & privacy")
            .to_owned(),
        guarantees: "Private weights never shared on Pegboard · inline enduring warnings · secret scanning & credential redaction at export border · honest local-only erasure.".to_owned(),
        live_summary: if let Some(live) = l10["live_governance"].as_object() {
            format!(
                "Live: {} active / {} resolved Pegboard warnings · {} issued deliveries.",
                json_u64(live.get("active_pegboard_warnings").unwrap_or(&Value::Null)),
                json_u64(
                    live.get("resolved_pegboard_warnings")
                        .unwrap_or(&Value::Null),
                ),
                json_u64(live.get("issued_deliveries_total").unwrap_or(&Value::Null)),
            )
        } else {
            static_hint.to_owned()
        },
    };

    vec![e1, e2, e3, e4, e5, e6, e7, e8, e9, e10]
}

fn load_studio_box_labels(state_root: std::path::PathBuf) -> Result<CachedBoxLabels, String> {
    let mut notice: Option<String> = None;
    let value = if !state_root.as_os_str().is_empty() && state_root.exists() {
        let resolved = state_root
            .canonicalize()
            .unwrap_or_else(|_| state_root.clone());
        if resolved.join("neural.sqlite").is_file() {
            match data::open(&resolved) {
                Ok(db) => ai_personas::neural::manifest::build(Some(&db), Some(resolved.as_path()))
                    .map_err(|e| e.to_string())?,
                Err(err) => {
                    notice = Some(format!(
                        "Read-only workspace inspection unavailable ({err}); showing static runtime declaration."
                    ));
                    ai_personas::neural::manifest::build(None, Some(resolved.as_path()))
                        .map_err(|e| e.to_string())?
                }
            }
        } else {
            ai_personas::neural::manifest::build(None, Some(resolved.as_path()))
                .map_err(|e| e.to_string())?
        }
    } else {
        ai_personas::neural::manifest::build(None, None).map_err(|e| e.to_string())?
    };

    let pretty_json = serde_json::to_string_pretty(&value)
        .map_err(|e| format!("Failed to serialize Studio Box Labels manifest: {e}"))?;
    let schema = value["schema"]
        .as_str()
        .unwrap_or(ai_personas::neural::manifest::SCHEMA);
    let runtime_version = value["runtime_version"]
        .as_str()
        .unwrap_or(env!("CARGO_PKG_VERSION"));
    let store_format = value["store_format"]
        .as_str()
        .unwrap_or(ai_personas::neural::manifest::STORE_FORMAT);
    let workspace_inspected = value["workspace_inspected"].as_bool().unwrap_or(false);
    let labels = summarize_box_labels(&value["box_labels"]);

    Ok(CachedBoxLabels {
        meta_line: format!("{schema} · v{runtime_version} · {store_format}"),
        workspace_inspected,
        labels,
        pretty_json,
        notice,
    })
}

pub(in crate::desktop::neural) struct Form {
    pub(super) active_tab: SettingsTab,
    choice: Option<Choice>,
    codex: CodexPaths,
    key_file: String,
    key_file_edited: bool,
    platform_key_input: String,
    openrouter_key_file: String,
    openrouter_key_file_edited: bool,
    openrouter_key_input: String,
    anthropic_key_file: String,
    anthropic_key_file_edited: bool,
    anthropic_key_input: String,
    anthropic_model: String,
    anthropic_effort: String,
    anthropic_model_edited: bool,
    gemini_key_file: String,
    gemini_key_file_edited: bool,
    gemini_key_input: String,
    gemini_model: String,
    gemini_effort: String,
    gemini_model_edited: bool,
    remote_endpoint: String,
    remote_endpoint_edited: bool,
    remote_key_file: String,
    remote_key_file_edited: bool,
    remote_key_input: String,
    remote_model: String,
    remote_effort: String,
    remote_model_edited: bool,
    local_llm: LocalLlmPanel,
    local_llm_active: bool,
    local_llm_edited: bool,
    pending_apply_after_local_llm: bool,
    workspace_local_model: Option<String>,
    colab: ColabPanel,
    colab_active: bool,
    colab_edited: bool,
    colab_cfg_applied_sync: bool,
    cached_colab_signed_in: bool,
    last_colab_auth_mode: ai_personas::colab_cli::ColabAuthMode,
    pending_colab_drain_switch: bool,
    colab_switch_force_cancel: bool,
    resume_workspace_after_colab: bool,
    workspace_colab_model: Option<String>,
    colab_session_check_started: Option<std::time::Instant>,
    acp_agent: String,
    acp_model: String,
    acp_edited: bool,
    acp_brain_agents: Option<Vec<ai_personas::protocol::acp::AcpAgentDescriptor>>,
    draft_scale: f32,
    last_applied_scale: f32,
    codex_switch_model: String,
    codex_switch_effort: String,
    platform_switch_model: String,
    platform_switch_effort: String,
    openrouter_switch_model: String,
    openrouter_switch_effort: String,
    switch_fields_edited: bool,
    key_file_root: Option<(std::path::PathBuf, std::path::PathBuf, u64)>,
    key_file_rx: Option<std::sync::mpsc::Receiver<RecalledSettings>>,
    file_picker: Option<(
        SettingsFilePick,
        std::sync::mpsc::Receiver<Option<std::path::PathBuf>>,
    )>,
    picked_backup: Option<std::path::PathBuf>,
    key_save_rx: Option<KeySaveReceiver>,
    persona_count_pill: (usize, String),
    edit_persona_id: String,
    edit_model: String,
    edit_effort: String,
    edit_reason: String,
    local_error: Option<String>,
    box_labels: Option<CachedBoxLabels>,
    box_labels_root: Option<std::path::PathBuf>,
    box_labels_error: Option<String>,
    box_labels_rx: Option<std::sync::mpsc::Receiver<Result<CachedBoxLabels, String>>>,
    box_labels_copied: bool,
}

impl Drop for Form {
    fn drop(&mut self) {
        self.pending_apply_after_local_llm = false;
        if self.local_llm.busy_pulling {
            self.local_llm.cancel_pull();
        }
        self.pending_colab_drain_switch = false;
        self.colab_switch_force_cancel = false;
        self.resume_workspace_after_colab = false;
        if self.colab.is_starting() {
            self.colab.cancel_start();
        }
    }
}

impl Form {
    pub(in crate::desktop::neural) fn is_pulling_local_llm(&self) -> bool {
        self.local_llm.busy_pulling
    }

    pub(in crate::desktop::neural) fn cancel_local_llm_pull(&mut self) {
        self.pending_apply_after_local_llm = false;
        if self.local_llm.busy_pulling {
            self.local_llm.cancel_pull();
        }
    }

    pub(in crate::desktop::neural) fn poll_local_llm_if_pulling(&mut self, ctx: &egui::Context) {
        if self.local_llm.busy_pulling {
            let _ = self.local_llm.poll(ctx);
        }
    }

    pub(in crate::desktop::neural) fn is_starting_colab(&self) -> bool {
        self.colab.is_starting() || self.pending_colab_drain_switch
    }

    pub(in crate::desktop::neural) fn is_stopping_colab(&self) -> bool {
        self.colab.is_stopping()
    }

    pub(super) fn take_resume_workspace_after_colab(&mut self) -> bool {
        std::mem::take(&mut self.resume_workspace_after_colab)
    }

    pub(super) fn has_colab_action_required(&self) -> bool {
        self.active_tab == SettingsTab::Connection
            && self.choice == Some(Choice::Colab)
            && self.colab.action_required_summary().is_some()
    }

    pub(in crate::desktop::neural) fn cancel_colab_start(&mut self) {
        self.pending_colab_drain_switch = false;
        self.colab_switch_force_cancel = false;
        self.resume_workspace_after_colab = false;
        if self.colab.is_starting() {
            self.colab.cancel_start();
        }
    }

    pub(in crate::desktop::neural) fn poll_colab_if_starting(&mut self, ctx: &egui::Context) {
        if self.colab.is_starting() {
            let _ = self.colab.poll(ctx);
        }
    }

    pub(in crate::desktop::neural) fn poll_colab_if_stopping(&mut self, ctx: &egui::Context) {
        if self.colab.is_stopping() {
            let _ = self.colab.poll(ctx);
        }
    }

    pub(super) fn is_clean(&self) -> bool {
        !self.local_llm.busy_pulling
            && !self.pending_apply_after_local_llm
            && !self.colab.is_busy()
            && !self.pending_colab_drain_switch
            && self.key_save_rx.is_none()
            && self.file_picker.is_none()
            && !self.key_file_edited
            && self.platform_key_input.trim().is_empty()
            && !self.openrouter_key_file_edited
            && self.openrouter_key_input.trim().is_empty()
            && !self.anthropic_key_file_edited
            && self.anthropic_key_input.trim().is_empty()
            && !self.anthropic_model_edited
            && !self.gemini_key_file_edited
            && self.gemini_key_input.trim().is_empty()
            && !self.gemini_model_edited
            && !self.remote_endpoint_edited
            && !self.remote_key_file_edited
            && self.remote_key_input.trim().is_empty()
            && !self.remote_model_edited
            && !self.local_llm_edited
            && !self.colab_edited
            && !self.acp_edited
            && !self.switch_fields_edited
            && self.edit_reason.trim().is_empty()
    }

    pub(super) fn is_picking_backup(&self) -> bool {
        self.file_picker
            .as_ref()
            .is_some_and(|(kind, _)| *kind == SettingsFilePick::BackupArchive)
    }

    pub(super) fn pick_backup_archive(&mut self, ctx: &egui::Context) {
        if self.file_picker.is_none() {
            self.file_picker = Some((
                SettingsFilePick::BackupArchive,
                spawn_file_dialog(
                    ctx,
                    "Save workspace archive",
                    Some("personas-workspace.sqlite"),
                ),
            ));
        }
    }

    pub(super) fn new(app: &App) -> Self {
        let people = app.records("personas");
        let route_kind = detect_workspace_route(people);
        let local_llm_active = route_kind == WorkspaceRouteKind::Uniform(AccessMode::LocalLlm);
        let colab_active = route_kind == WorkspaceRouteKind::Uniform(AccessMode::ColabCli);
        let any_non_openai = people.iter().any(|p| {
            matches!(
                parse_access_mode(&p["body"]["provider"]["mode"]),
                Some(
                    AccessMode::LocalLlm
                        | AccessMode::ColabCli
                        | AccessMode::AnthropicApiKey
                        | AccessMode::GeminiApiKey
                        | AccessMode::RemoteEndpoint
                        | AccessMode::OpenRouterApiKey
                        | AccessMode::Acp
                )
            ) || is_local_model_slug(s(&p["body"]["provider"], "model"))
        });
        let choice = match route_kind {
            WorkspaceRouteKind::Uniform(AccessMode::LocalLlm) => Some(Choice::LocalLlm),
            WorkspaceRouteKind::Uniform(AccessMode::ColabCli) => Some(Choice::Colab),
            WorkspaceRouteKind::Uniform(AccessMode::OpenRouterApiKey) => Some(Choice::OpenRouter),
            WorkspaceRouteKind::Uniform(AccessMode::PlatformApiKey) => Some(Choice::Platform),
            WorkspaceRouteKind::Uniform(AccessMode::AnthropicApiKey) => Some(Choice::Anthropic),
            WorkspaceRouteKind::Uniform(AccessMode::GeminiApiKey) => Some(Choice::Gemini),
            WorkspaceRouteKind::Uniform(AccessMode::RemoteEndpoint) => Some(Choice::Remote),
            WorkspaceRouteKind::Uniform(AccessMode::Acp) => Some(Choice::Acp),
            WorkspaceRouteKind::Uniform(AccessMode::ChatgptOAuth | AccessMode::SiwcOAuth) => {
                Some(Choice::Codex)
            }
            WorkspaceRouteKind::Uniform(AccessMode::OpenCodeApiKey)
            | WorkspaceRouteKind::Mixed
            | WorkspaceRouteKind::Unknown
            | WorkspaceRouteKind::Empty => None,
        };
        let (acp_agent, acp_model) = people
            .iter()
            .find(|p| parse_access_mode(&p["body"]["provider"]["mode"]) == Some(AccessMode::Acp))
            .map(|p| {
                let ag = s(&p["body"]["provider"], "acp_agent").trim();
                let m = s(&p["body"]["provider"], "model").trim();
                (
                    if ag.is_empty() {
                        "auto".to_owned()
                    } else {
                        ag.to_owned()
                    },
                    if m.is_empty()
                        || m.eq_ignore_ascii_case("auto")
                        || m.eq_ignore_ascii_case("default")
                    {
                        String::new()
                    } else {
                        m.to_owned()
                    },
                )
            })
            .unwrap_or_else(|| ("auto".to_owned(), String::new()));
        let active_provider_model_effort = |target: AccessMode| -> Option<(String, String)> {
            let first = people
                .iter()
                .find(|p| parse_access_mode(&p["body"]["provider"]["mode"]) == Some(target))?;
            let model = s(&first["body"]["provider"], "model").trim();
            let effort = s(&first["body"]["provider"], "effort").trim();
            (!model.is_empty()).then(|| {
                (
                    model.to_owned(),
                    if effort.is_empty() {
                        "default".to_owned()
                    } else {
                        effort.to_owned()
                    },
                )
            })
        };
        let (anthropic_model, anthropic_effort) =
            active_provider_model_effort(AccessMode::AnthropicApiKey)
                .unwrap_or_else(|| ("claude-sonnet-4-5".into(), "default".into()));
        let (gemini_model, gemini_effort) = active_provider_model_effort(AccessMode::GeminiApiKey)
            .unwrap_or_else(|| ("gemini-2.5-flash".into(), "default".into()));
        let (remote_model, remote_effort) =
            active_provider_model_effort(AccessMode::RemoteEndpoint)
                .unwrap_or_else(|| (String::new(), "default".into()));
        let remote_endpoint = people
            .iter()
            .find(|p| {
                parse_access_mode(&p["body"]["provider"]["mode"])
                    == Some(AccessMode::RemoteEndpoint)
            })
            .and_then(|p| p["body"]["provider"]["endpoint_url"].as_str())
            .map(str::trim)
            .filter(|ep| !ep.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_default();
        let codex = helpers::codex(None).unwrap_or_else(|| {
            let home_path = ai_personas::platform::home_dir();
            let home = home_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let codex_home = std::env::var("CODEX_HOME").unwrap_or_else(|_| {
                home_path
                    .as_ref()
                    .map(|p| p.join(".codex").to_string_lossy().into_owned())
                    .unwrap_or_else(|| ".codex".to_owned())
            });
            CodexPaths {
                executable: String::new(),
                codex_home,
                host_home: home,
            }
        });
        let mut local_llm = LocalLlmPanel::new();
        let workspace_local_model = local_llm_active
            .then(|| {
                people
                    .first()
                    .and_then(|p| p["body"]["provider"]["model"].as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            })
            .flatten();
        if let Some(active_model) = &workspace_local_model {
            local_llm.selected_model_id = active_model.clone();
            local_llm.selected_hf_repo = None;
            local_llm.selected_hf_file = None;
        }
        let mut colab = ColabPanel::new();
        let workspace_colab_model = colab_active
            .then(|| {
                people
                    .first()
                    .and_then(|p| p["body"]["provider"]["model"].as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            })
            .flatten();
        // Hydrate saved Colab workspace config from already-loaded status or cached read
        // BEFORE `colab.poll(ctx)` starts background hydration so `apply_workspace_config`
        // never invalidates `auth-cache.json` or triggers a redundant slow `colab whoami`.
        let mut colab_cfg_applied_sync = false;
        if colab_active {
            if let Some(cfg) = read_workspace_colab_cfg_cached(
                &app.root,
                &app.canonical_root,
                app.snapshot_generation,
                &app.snapshot.status,
            ) {
                let (effective_cfg, effective_model) =
                    reconcile_colab_cfg_with_live(&cfg, workspace_colab_model.as_deref());
                colab.apply_workspace_config(&effective_cfg, effective_model.as_deref());
                colab_cfg_applied_sync = true;
            } else if let Some(active_model) = &workspace_colab_model {
                colab.set_selected_model_fallback(active_model);
            }
        } else if let Some(active_model) = &workspace_colab_model {
            colab.set_selected_model_fallback(active_model);
        }
        // Seed initial live Compute Units balance from `app.llm_tracker.colab_live` so
        // Frame 1 immediately matches the topbar live balance instead of falling back to
        // a stale boot-time snapshot from `session.json`.
        if let Some(live_cu) = app
            .llm_tracker
            .colab_live
            .as_ref()
            .filter(|s| s.connected)
        {
            if let Some(balance) = live_cu.balance_compute_units.filter(|b| b.is_finite()) {
                let mode_matches = ai_personas::colab_cli::ColabAuthMode::parse(&live_cu.auth_mode)
                    .is_none_or(|m| m == colab.auth_mode());
                if mode_matches {
                    colab.seed_usage_info(ai_personas::colab_cli::ColabUsageInfo {
                        balance_compute_units: balance,
                        consumption_rate_hourly: live_cu
                            .consumption_rate_hourly
                            .filter(|r| r.is_finite() && *r >= 0.0)
                            .unwrap_or(0.0),
                        active_assignments: live_cu.active_assignments.unwrap_or(0),
                        probed_unix: live_cu.retrieved_unix,
                    });
                }
            }
        }
        let last_colab_auth_mode = colab.auth_mode();
        let cached_colab_signed_in = has_valid_cached_colab_auth(last_colab_auth_mode);
        Self {
            active_tab: SettingsTab::Connection,
            choice,
            codex,
            key_file: String::new(),
            key_file_edited: false,
            platform_key_input: String::new(),
            openrouter_key_file: String::new(),
            openrouter_key_file_edited: false,
            openrouter_key_input: String::new(),
            anthropic_key_file: String::new(),
            anthropic_key_file_edited: false,
            anthropic_key_input: String::new(),
            anthropic_model,
            anthropic_effort,
            anthropic_model_edited: false,
            gemini_key_file: String::new(),
            gemini_key_file_edited: false,
            gemini_key_input: String::new(),
            gemini_model,
            gemini_effort,
            gemini_model_edited: false,
            remote_endpoint,
            remote_endpoint_edited: false,
            remote_key_file: String::new(),
            remote_key_file_edited: false,
            remote_key_input: String::new(),
            remote_model,
            remote_effort,
            remote_model_edited: false,
            local_llm,
            local_llm_active,
            local_llm_edited: false,
            pending_apply_after_local_llm: false,
            workspace_local_model,
            colab,
            colab_active,
            colab_edited: false,
            colab_cfg_applied_sync,
            cached_colab_signed_in,
            last_colab_auth_mode,
            pending_colab_drain_switch: false,
            colab_switch_force_cancel: false,
            resume_workspace_after_colab: false,
            workspace_colab_model,
            colab_session_check_started: None,
            acp_agent,
            acp_model,
            acp_edited: false,
            acp_brain_agents: None,
            draft_scale: app.layout.scale.clamp(theme::MIN_ZOOM, theme::MAX_ZOOM),
            last_applied_scale: app.layout.scale.clamp(theme::MIN_ZOOM, theme::MAX_ZOOM),
            codex_switch_model: if any_non_openai {
                "gpt-5.4".into()
            } else {
                String::new()
            },
            codex_switch_effort: "high".into(),
            platform_switch_model: "gpt-5.4".into(),
            platform_switch_effort: "high".into(),
            openrouter_switch_model: "openai/gpt-4o-mini".into(),
            openrouter_switch_effort: "default".into(),
            switch_fields_edited: false,
            key_file_root: Some((
                app.root.clone(),
                app.canonical_root.clone(),
                app.snapshot_generation,
            )),
            key_file_rx: None,
            file_picker: None,
            picked_backup: None,
            key_save_rx: None,
            persona_count_pill: (0, String::new()),
            edit_persona_id: String::new(),
            edit_model: String::new(),
            edit_effort: String::new(),
            edit_reason: String::new(),
            local_error: None,
            box_labels: None,
            box_labels_root: None,
            box_labels_error: None,
            box_labels_rx: None,
            box_labels_copied: false,
        }
    }

    fn poll_async(&mut self, ctx: &egui::Context, app: &mut App) -> Option<Command> {
        self.poll_key_file(ctx);
        if let Some(rx) = &self.box_labels_rx {
            match rx.try_recv() {
                Ok(Ok(cached)) => {
                    self.box_labels_rx = None;
                    self.box_labels = Some(cached);
                    self.box_labels_error = None;
                }
                Ok(Err(err)) => {
                    self.box_labels_rx = None;
                    self.box_labels = None;
                    self.box_labels_error = Some(err);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.box_labels_rx = None;
                    self.box_labels = None;
                    self.box_labels_error =
                        Some("Studio Box Labels inspection stopped unexpectedly.".into());
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some((kind, rx)) = &self.file_picker {
            match rx.try_recv() {
                Ok(chosen) => {
                    let kind = *kind;
                    self.file_picker = None;
                    if let Some(path) = chosen {
                        match kind {
                            SettingsFilePick::OpenRouterKey => {
                                self.openrouter_key_file = path.display().to_string();
                                self.openrouter_key_file_edited = true;
                            }
                            SettingsFilePick::PlatformKey => {
                                self.key_file = path.display().to_string();
                                self.key_file_edited = true;
                            }
                            SettingsFilePick::AnthropicKey => {
                                self.anthropic_key_file = path.display().to_string();
                                self.anthropic_key_file_edited = true;
                            }
                            SettingsFilePick::GeminiKey => {
                                self.gemini_key_file = path.display().to_string();
                                self.gemini_key_file_edited = true;
                            }
                            SettingsFilePick::RemoteKey => {
                                self.remote_key_file = path.display().to_string();
                                self.remote_key_file_edited = true;
                            }
                            SettingsFilePick::BackupArchive => {
                                self.picked_backup = Some(path);
                            }
                        }
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.file_picker = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some((_, rx)) = &self.key_save_rx {
            match rx.try_recv() {
                Ok((res, target)) => {
                    self.key_save_rx = None;
                    match res {
                        Ok(saved) => match target {
                            KeySaveTarget::Platform { override_cfg } => {
                                self.platform_key_input.clear();
                                self.key_file = saved.display().to_string();
                                app.pending_connection_override = override_cfg;
                                return Some(Command::ConnectPlatform {
                                    platform_key_file: saved,
                                });
                            }
                            KeySaveTarget::OpenRouter { override_cfg } => {
                                self.openrouter_key_input.clear();
                                self.openrouter_key_file = saved.display().to_string();
                                app.pending_connection_override = override_cfg;
                                return Some(Command::ConnectOpenRouter {
                                    openrouter_key_file: saved,
                                });
                            }
                            KeySaveTarget::Anthropic { model, effort } => {
                                self.anthropic_key_input.clear();
                                self.anthropic_key_file = saved.display().to_string();
                                app.pending_connection_override = None;
                                return Some(Command::ConnectAnthropic {
                                    anthropic_key_file: saved,
                                    model,
                                    effort,
                                });
                            }
                            KeySaveTarget::Gemini { model, effort } => {
                                self.gemini_key_input.clear();
                                self.gemini_key_file = saved.display().to_string();
                                app.pending_connection_override = None;
                                return Some(Command::ConnectGemini {
                                    gemini_key_file: saved,
                                    model,
                                    effort,
                                });
                            }
                            KeySaveTarget::Remote {
                                endpoint,
                                model,
                                effort,
                            } => {
                                self.remote_key_input.clear();
                                self.remote_key_file = saved.display().to_string();
                                app.pending_connection_override = None;
                                return Some(Command::ConnectRemote {
                                    endpoint,
                                    key_file: Some(saved),
                                    model,
                                    effort,
                                });
                            }
                        },
                        Err(err) => {
                            self.local_error = Some(err);
                        }
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.key_save_rx = None;
                    self.local_error = Some("Saving private key stopped unexpectedly.".into());
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if self.active_tab != SettingsTab::Connection || self.choice != Some(Choice::LocalLlm) {
            let _ = self.local_llm.poll(ctx);
        }
        if (self.active_tab != SettingsTab::Connection || self.choice != Some(Choice::Colab))
            && self.colab.is_busy()
        {
            let _ = self.colab.poll(ctx);
        }
        if self.pending_apply_after_local_llm && !self.local_llm.busy_pulling {
            self.pending_apply_after_local_llm = false;
            if self.choice == Some(Choice::LocalLlm)
                && self.local_llm.error.is_none()
                && self.local_llm.is_selected_running()
            {
                let endpoint_trimmed = self.local_llm.endpoint_base.trim();
                self.local_error = None;
                app.pending_connection_override = None;
                return Some(Command::ConnectLocalLlm {
                    endpoint: (!endpoint_trimmed.is_empty()).then(|| endpoint_trimmed.to_owned()),
                    model: Some(self.local_llm.selected_model_id.trim().to_owned()),
                    hf_repo: self.local_llm.selected_hf_repo.clone(),
                    hf_file: self.local_llm.selected_hf_file.clone(),
                    auto_start: false,
                });
            }
        }
        if self.pending_colab_drain_switch {
            let run_active = app.running || app.runner_observed();
            if run_active || app.busy {
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            } else {
                self.pending_colab_drain_switch = false;
                self.colab_switch_force_cancel = false;
                if self.choice == Some(Choice::Colab) {
                    self.local_error = None;
                    app.pending_colab_launch_info = Some(self.build_colab_launch_notice());
                    self.colab.commit_start_detached(ctx);
                    app.pending_connection_override = None;
                    return Some(self.build_connect_colab_command(false));
                } else {
                    self.resume_workspace_after_colab = false;
                    if app.restore_global_after_colab_switch {
                        app.restore_global_scheduling_async(ctx);
                    }
                }
            }
        }
        self.sync_cached_colab_auth();
        None
    }

    fn sync_cached_colab_auth(&mut self) {
        let mode = self.colab.auth_mode();
        if mode != self.last_colab_auth_mode {
            self.last_colab_auth_mode = mode;
            self.cached_colab_signed_in = has_valid_cached_colab_auth(mode);
        }
        if self.colab.auth_probed() {
            let signed_in = self.colab.is_signed_in();
            self.cached_colab_signed_in = signed_in;
            record_colab_auth_cache(mode, signed_in);
        }
    }

    fn colab_effectively_signed_in(&self) -> bool {
        if self.colab.auth_probed() {
            self.colab.is_signed_in()
        } else {
            self.colab.is_signed_in() || self.cached_colab_signed_in
        }
    }

    fn colab_probing(&self) -> bool {
        let has_known_auth_or_live =
            self.colab.is_live_bridge_ready() || self.colab_effectively_signed_in();
        (!has_known_auth_or_live && self.colab.is_probing())
            || (self.colab_active && !self.colab_cfg_applied_sync && self.key_file_rx.is_some())
    }

    fn colab_resolved_engine(&self) -> ai_personas::colab_cli::ColabServingEngine {
        let model = self.colab.selected_model_id();
        let has_gguf = self.colab.hf_file().is_some()
            || ai_personas::colab_cli::looks_like_gguf_selector(model)
            || self
                .colab
                .hf_repo()
                .is_some_and(ai_personas::colab_cli::looks_like_gguf_selector);
        self.colab
            .engine()
            .resolve(self.colab.accelerator(), has_gguf, model)
    }

    fn colab_short_model(&self) -> String {
        colab_short_model_label(self.colab.selected_model_id(), self.colab.hf_file())
    }

    fn colab_same_vm_diff_model(&self) -> bool {
        let running_matches = self.colab.is_selected_running();
        let running_differs = !running_matches && self.colab.running_differs_from_selection();
        if !running_differs {
            return false;
        }
        let target_hw = self
            .colab
            .accelerator()
            .short_label(self.colab.high_mem());
        self.colab
            .running_instance_label()
            .as_deref()
            .map(str::trim)
            .is_some_and(|hw| !hw.is_empty() && hw.eq_ignore_ascii_case(target_hw))
    }

    fn build_colab_launch_notice(&self) -> ColabLaunchNotice {
        let target_hw = self
            .colab
            .accelerator()
            .short_label(self.colab.high_mem())
            .to_owned();
        let short_model = self.colab_short_model();
        let already_running_match = self.colab.is_selected_running();
        let is_switch = !already_running_match && self.colab.running_differs_from_selection();
        let same_vm_switch = self.colab_same_vm_diff_model();
        ColabLaunchNotice {
            target_hw,
            short_model,
            already_running_match,
            is_switch,
            same_vm_switch,
        }
    }

    fn colab_selection_summary(&self) -> Option<(String, String)> {
        let target_hw = self
            .colab
            .accelerator()
            .short_label(self.colab.high_mem());
        let engine = short_colab_engine_label(self.colab_resolved_engine());
        let short_model = self.colab_short_model();
        let summary = if short_model.is_empty() {
            format!("{target_hw} · {engine} · (no model selected)")
        } else {
            format!("{target_hw} · {engine} · {short_model}")
        };
        let full_model = self.colab.selected_model_id();
        let hover = if full_model.is_empty() {
            summary.clone()
        } else {
            format!(
                "{target_hw} · {engine} · {full_model} ({})",
                self.colab.endpoint_base()
            )
        };
        Some((summary, hover))
    }

    fn local_llm_selection_summary(&self) -> Option<(String, String)> {
        let short_model = colab_short_model_label(
            &self.local_llm.selected_model_id,
            self.local_llm.selected_hf_file.as_deref(),
        );
        let endpoint = self.local_llm.endpoint_base.trim();
        let status = if self.local_llm.is_selected_running() {
            "Local LLM (Running)"
        } else {
            "Local LLM"
        };
        let summary = if short_model.is_empty() {
            format!("{status} · {endpoint}")
        } else {
            format!("{status} · llama-server · {short_model}")
        };
        let full_model = self.local_llm.selected_model_id.trim();
        let hover = if full_model.is_empty() {
            summary.clone()
        } else {
            format!("{status} · {full_model} ({endpoint})")
        };
        Some((summary, hover))
    }

    fn build_connect_colab_command(&self, auto_start: bool) -> Command {
        let endpoint_trimmed = self.colab.endpoint_base();
        let (gpu, tpu) = match self.colab.accelerator().cli_flag_pair() {
            Some(("--gpu", v)) => (Some(v.to_owned()), None),
            Some(("--tpu", v)) => (None, Some(v.to_owned())),
            _ => (Some("cpu".to_owned()), None),
        };
        let model = self.colab.selected_model_id();
        Command::ConnectColab {
            endpoint: (!endpoint_trimmed.is_empty()).then(|| endpoint_trimmed.to_owned()),
            model: (!model.is_empty()).then(|| model.to_owned()),
            gpu,
            tpu,
            high_mem: self.colab.high_mem(),
            engine: Some(self.colab.engine().as_str().to_owned()),
            auth_mode: Some(self.colab.auth_mode().cli_value().to_owned()),
            session: Some(
                self.colab
                    .session_name()
                    .unwrap_or(ai_personas::colab_cli::DEFAULT_COLAB_SESSION_NAME)
                    .to_owned(),
            ),
            colab_bin: Some(self.colab.colab_binary_raw().trim().to_owned()),
            hf_repo: self.colab.hf_repo().map(str::to_owned),
            hf_file: self.colab.hf_file().map(str::to_owned),
            auto_start,
            auto_stop_on_exit: Some(self.colab.auto_stop_on_exit()),
            strict_accelerator: self.colab.strict_accelerator(),
        }
    }

    fn poll_key_file(&mut self, ctx: &egui::Context) {
        if let Some((root, canonical_root, snapshot_generation)) = self.key_file_root.take() {
            let (tx, rx) = std::sync::mpsc::channel();
            let ctx = ctx.clone();
            self.key_file_rx = Some(rx);
            std::thread::spawn(move || {
                let db = data::open(&root).ok();
                let query_field = |field: &str| -> Option<String> {
                    let db = db.as_ref()?;
                    db.query_row(
                        &format!(
                            "SELECT json_extract(CAST(o.bytes AS TEXT),'$.{field}')
                                FROM versions v JOIN objects o ON o.digest=v.digest WHERE v.kind='config' AND v.id='runtime'
                                AND json_type(CAST(o.bytes AS TEXT),'$.{field}')='text' ORDER BY v.revision DESC LIMIT 1"
                        ),
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .ok()
                };
                let local_cfg = db.as_ref().and_then(|db| {
                    let raw: String = db
                        .query_row(
                            "SELECT json_extract(CAST(o.bytes AS TEXT),'$.local_llm')
                                FROM heads h JOIN objects o ON o.digest=h.digest
                                WHERE h.kind='config' AND h.id='runtime'
                                AND json_type(CAST(o.bytes AS TEXT),'$.local_llm')='object'",
                            [],
                            |r| r.get(0),
                        )
                        .ok()?;
                    serde_json::from_str::<ai_personas::local_llm::WorkspaceLocalLlmConfig>(&raw)
                        .ok()
                });
                let colab_cfg = db.as_ref().and_then(|db| {
                    let raw: String = db
                        .query_row(
                            "SELECT json_extract(CAST(o.bytes AS TEXT),'$.colab_cli')
                                FROM heads h JOIN objects o ON o.digest=h.digest
                                WHERE h.kind='config' AND h.id='runtime'
                                AND json_type(CAST(o.bytes AS TEXT),'$.colab_cli')='object'",
                            [],
                            |r| r.get(0),
                        )
                        .ok()?;
                    serde_json::from_str::<ai_personas::colab_cli::WorkspaceColabConfig>(&raw).ok()
                });
                store_cached_workspace_colab_cfg(
                    &canonical_root,
                    snapshot_generation,
                    colab_cfg.clone(),
                );
                let remote_cfg = db.as_ref().and_then(|db| {
                    let raw: String = db
                        .query_row(
                            "SELECT json_extract(CAST(o.bytes AS TEXT),'$.remote_endpoint')
                                FROM heads h JOIN objects o ON o.digest=h.digest
                                WHERE h.kind='config' AND h.id='runtime'
                                AND json_type(CAST(o.bytes AS TEXT),'$.remote_endpoint')='object'",
                            [],
                            |r| r.get(0),
                        )
                        .or_else(|_| {
                            db.query_row(
                                "SELECT json_extract(CAST(o.bytes AS TEXT),'$.remote_endpoint')
                                    FROM versions v JOIN objects o ON o.digest=v.digest
                                    WHERE v.kind='config' AND v.id='runtime'
                                    AND json_type(CAST(o.bytes AS TEXT),'$.remote_endpoint')='object'
                                    ORDER BY v.revision DESC LIMIT 1",
                                [],
                                |r| r.get(0),
                            )
                        })
                        .ok()?;
                    serde_json::from_str::<ai_personas::neural::runner::WorkspaceRemoteEndpointConfig>(
                        &raw,
                    )
                    .ok()
                });
                let acp_cfg = db.as_ref().and_then(|db| {
                    let raw: String = db
                        .query_row(
                            "SELECT json_extract(CAST(o.bytes AS TEXT),'$.acp_cli')
                                FROM heads h JOIN objects o ON o.digest=h.digest
                                WHERE h.kind='config' AND h.id='runtime'
                                AND json_type(CAST(o.bytes AS TEXT),'$.acp_cli')='object'",
                            [],
                            |r| r.get(0),
                        )
                        .or_else(|_| {
                            db.query_row(
                                "SELECT json_extract(CAST(o.bytes AS TEXT),'$.acp_cli')
                                    FROM versions v JOIN objects o ON o.digest=v.digest
                                    WHERE v.kind='config' AND v.id='runtime'
                                    AND json_type(CAST(o.bytes AS TEXT),'$.acp_cli')='object'
                                    ORDER BY v.revision DESC LIMIT 1",
                                [],
                                |r| r.get(0),
                            )
                        })
                        .ok()?;
                    serde_json::from_str::<ai_personas::neural::runner::WorkspaceAcpConfig>(&raw)
                        .ok()
                });
                let mut codex_model_effort: Option<(String, String)> = None;
                let mut platform_model_effort: Option<(String, String)> = None;
                let mut openrouter_model_effort: Option<(String, String)> = None;
                let mut anthropic_model_effort: Option<(String, String)> = None;
                let mut gemini_model_effort: Option<(String, String)> = None;
                let mut remote_model_effort: Option<(String, String)> = None;
                if let Some(db) = db.as_ref() {
                    if let Ok(mut stmt) = db.prepare(
                        "SELECT json_extract(CAST(o.bytes AS TEXT),'$.provider.mode'),
                                json_extract(CAST(o.bytes AS TEXT),'$.provider.model'),
                                json_extract(CAST(o.bytes AS TEXT),'$.provider.effort')
                         FROM versions v JOIN objects o ON o.digest=v.digest
                         WHERE v.kind='persona'
                         ORDER BY v.created DESC, v.revision DESC LIMIT 48",
                    ) {
                        if let Ok(rows) = stmt.query_map([], |r| {
                            Ok((
                                r.get::<_, Option<String>>(0)?,
                                r.get::<_, Option<String>>(1)?,
                                r.get::<_, Option<String>>(2)?,
                            ))
                        }) {
                            for row in rows.flatten() {
                                let (Some(mode_str), Some(model), Some(effort)) = row else {
                                    continue;
                                };
                                let Some(mode) = parse_access_mode(&Value::String(mode_str)) else {
                                    continue;
                                };
                                if !valid_identifier(&model) || !valid_identifier(&effort) {
                                    continue;
                                }
                                if mode != AccessMode::RemoteEndpoint && is_local_model_slug(&model)
                                {
                                    continue;
                                }
                                match mode {
                                    AccessMode::ChatgptOAuth | AccessMode::SiwcOAuth
                                        if effort != "default" && codex_model_effort.is_none() =>
                                    {
                                        codex_model_effort = Some((model, effort));
                                    }
                                    AccessMode::PlatformApiKey
                                        if platform_model_effort.is_none() =>
                                    {
                                        platform_model_effort = Some((model, effort));
                                    }
                                    AccessMode::OpenRouterApiKey
                                        if openrouter_model_effort.is_none() =>
                                    {
                                        openrouter_model_effort = Some((model, effort));
                                    }
                                    AccessMode::AnthropicApiKey
                                        if anthropic_model_effort.is_none() =>
                                    {
                                        anthropic_model_effort = Some((model, effort));
                                    }
                                    AccessMode::GeminiApiKey if gemini_model_effort.is_none() => {
                                        gemini_model_effort = Some((model, effort));
                                    }
                                    AccessMode::RemoteEndpoint if remote_model_effort.is_none() => {
                                        remote_model_effort = Some((model, effort));
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                let _ = tx.send(RecalledSettings {
                    platform_key_file: query_field("platform_key_file"),
                    openrouter_key_file: query_field("openrouter_key_file"),
                    anthropic_key_file: query_field("anthropic_key_file"),
                    gemini_key_file: query_field("gemini_key_file"),
                    remote_cfg,
                    local_cfg,
                    colab_cfg,
                    acp_cfg,
                    codex_model_effort,
                    platform_model_effort,
                    openrouter_model_effort,
                    anthropic_model_effort,
                    gemini_model_effort,
                    remote_model_effort,
                });
                ctx.request_repaint();
            });
        }
        let loaded = self.key_file_rx.as_ref().map(|rx| rx.try_recv());
        match loaded {
            Some(Ok(recalled)) => {
                if !self.key_file_edited {
                    if let Some(path) = recalled.platform_key_file {
                        self.key_file = path;
                    }
                }
                if !self.openrouter_key_file_edited {
                    if let Some(path) = recalled.openrouter_key_file {
                        self.openrouter_key_file = path;
                    }
                }
                if !self.anthropic_key_file_edited {
                    if let Some(path) = recalled.anthropic_key_file {
                        self.anthropic_key_file = path;
                    }
                }
                if !self.gemini_key_file_edited {
                    if let Some(path) = recalled.gemini_key_file {
                        self.gemini_key_file = path;
                    }
                }
                if let Some(cfg) = recalled.remote_cfg {
                    if !self.remote_endpoint_edited && !cfg.endpoint_base.trim().is_empty() {
                        self.remote_endpoint = cfg.endpoint_base;
                    }
                    if !self.remote_key_file_edited {
                        if let Some(kf) = cfg.key_file {
                            self.remote_key_file = kf.display().to_string();
                        }
                    }
                }
                if self.local_llm_active && !self.local_llm_edited {
                    if let Some(cfg) = recalled.local_cfg {
                        let active_model = self.workspace_local_model.clone();
                        self.local_llm
                            .apply_workspace_config(&cfg, active_model.as_deref());
                    }
                }
                if self.colab_active && !self.colab_edited && !self.colab_cfg_applied_sync {
                    if let Some(cfg) = recalled.colab_cfg {
                        let (effective_cfg, effective_model) = reconcile_colab_cfg_with_live(
                            &cfg,
                            self.workspace_colab_model.as_deref(),
                        );
                        self.colab
                            .apply_workspace_config(&effective_cfg, effective_model.as_deref());
                        self.colab_cfg_applied_sync = true;
                        self.last_colab_auth_mode = self.colab.auth_mode();
                        self.cached_colab_signed_in =
                            has_valid_cached_colab_auth(self.last_colab_auth_mode);
                    }
                }
                if !self.acp_edited {
                    if let Some(cfg) = recalled.acp_cfg {
                        if let Some(ag) = cfg
                            .agent
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            self.acp_agent = ag.to_owned();
                        }
                        if let Some(m) = cfg.model.as_deref().map(str::trim).filter(|s| {
                            !s.is_empty()
                                && !s.eq_ignore_ascii_case("auto")
                                && !s.eq_ignore_ascii_case("default")
                        }) {
                            self.acp_model = m.to_owned();
                        }
                    }
                }
                if !self.anthropic_model_edited && self.choice != Some(Choice::Anthropic) {
                    if let Some((m, e)) = recalled.anthropic_model_effort {
                        self.anthropic_model = m;
                        self.anthropic_effort = e;
                    }
                }
                if !self.gemini_model_edited && self.choice != Some(Choice::Gemini) {
                    if let Some((m, e)) = recalled.gemini_model_effort {
                        self.gemini_model = m;
                        self.gemini_effort = e;
                    }
                }
                if !self.remote_model_edited && self.remote_model.trim().is_empty() {
                    if let Some((m, e)) = recalled.remote_model_effort {
                        self.remote_model = m;
                        self.remote_effort = e;
                    }
                }
                if !self.switch_fields_edited {
                    if let Some((m, e)) = recalled.codex_model_effort {
                        if !self.codex_switch_model.is_empty() {
                            self.codex_switch_model = m;
                        }
                        self.codex_switch_effort = e;
                    }
                    if let Some((m, e)) = recalled.platform_model_effort {
                        self.platform_switch_model = m;
                        self.platform_switch_effort = e;
                    }
                    if let Some((m, e)) = recalled.openrouter_model_effort {
                        self.openrouter_switch_model = m;
                        self.openrouter_switch_effort = e;
                    }
                }
                self.key_file_rx = None;
            }
            Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                self.key_file_rx = None;
            }
            Some(Err(std::sync::mpsc::TryRecvError::Empty)) | None => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn show_cloud_transition_fields(
        ui: &mut Ui,
        palette: theme::Palette,
        editable: bool,
        banner: &str,
        model: &mut String,
        model_hint: &str,
        model_required: bool,
        effort: &mut String,
        effort_choices: &[&str],
        disallow_default_effort: bool,
        edited: &mut bool,
    ) -> bool {
        ui.add_space(4.0_f32);
        modal_notice(ui, palette.amber, banner);
        ui.add_space(5.0_f32);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0_f32;
            let model_lbl = ui.label(if model_required {
                "Cloud model"
            } else {
                "Model override (optional)"
            });
            let hint_col = super::placeholder_color(palette.dark);
            if ui
                .add_enabled(
                    editable,
                    egui::TextEdit::singleline(model)
                        .hint_text(RichText::new(model_hint).color(hint_col))
                        .desired_width(210.0_f32),
                )
                .labelled_by(model_lbl.id)
                .changed()
            {
                *edited = true;
            }
            let effort_lbl = ui.label("Effort");
            if ui
                .add_enabled(
                    editable,
                    egui::TextEdit::singleline(effort)
                        .hint_text(
                            RichText::new(if disallow_default_effort {
                                "high"
                            } else {
                                "default"
                            })
                            .color(hint_col),
                        )
                        .desired_width(76.0_f32),
                )
                .labelled_by(effort_lbl.id)
                .changed()
            {
                *edited = true;
            }
        });
        ui.add_space(3.0_f32);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0_f32;
            ui.label(
                RichText::new("Quick effort:")
                    .size(12.0_f32)
                    .color(palette.muted_subtle()),
            );
            for &level in effort_choices {
                if ui
                    .add_enabled(
                        editable,
                        egui::Button::selectable(effort.trim() == level, level),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    *effort = level.to_owned();
                    *edited = true;
                    ui.ctx().request_repaint();
                }
            }
        });
        let model_ok = if model_required {
            valid_identifier(model) && !is_local_model_slug(model)
        } else {
            model.trim().is_empty() || (valid_identifier(model) && !is_local_model_slug(model))
        };
        let effort_ok = valid_identifier(effort)
            && (!disallow_default_effort || effort.trim() != "default");
        if !model_ok {
            ui.add_space(3.0_f32);
            ui.label(
                RichText::new("Enter a valid non-local cloud model slug (not hf/…).")
                    .size(12.0_f32)
                    .color(palette.ink_on(theme::CORAL, palette.panel)),
            );
        }
        if !effort_ok {
            ui.add_space(3.0_f32);
            let msg = if disallow_default_effort {
                "Codex login requires an explicit reasoning effort (low, medium, high, or xhigh)."
            } else {
                "Enter a valid reasoning effort."
            };
            ui.label(
                RichText::new(msg)
                    .size(12.0_f32)
                    .color(palette.ink_on(theme::CORAL, palette.panel)),
            );
        }
        model_ok && effort_ok
    }

    fn spawn_save_private_key(
        &mut self,
        ctx: &egui::Context,
        app: &App,
        provider_label: &'static str,
        target_path: std::path::PathBuf,
        raw_key: String,
        target: KeySaveTarget,
    ) {
        let working_dir = (!app.snapshot.directory.as_os_str().is_empty()
            && app.snapshot.directory.exists())
        .then(|| app.snapshot.directory.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        let wake_ctx = ctx.clone();
        self.key_save_rx = Some((provider_label, rx));
        std::thread::spawn(move || {
            let res = ai_personas::neural::platform_key::save_private_key_outside(
                &target_path,
                &raw_key,
                working_dir.as_deref(),
            )
            .map_err(|e| e.to_string());
            let _ = tx.send((res, target));
            wake_ctx.request_repaint_of(egui::ViewportId::ROOT);
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn show_key_file_row(
        ui: &mut Ui,
        ctx: &egui::Context,
        palette: theme::Palette,
        editable: bool,
        loading_saved: bool,
        label_text: &str,
        default_hint: &str,
        pick_kind: SettingsFilePick,
        dialog_title: &'static str,
        allow_clear: bool,
        path_value: &mut String,
        edited: &mut bool,
        file_picker: &mut Option<(
            SettingsFilePick,
            std::sync::mpsc::Receiver<Option<std::path::PathBuf>>,
        )>,
    ) {
        let label = form_label(ui, label_text);
        let hint = if loading_saved {
            "Loading saved key file path…"
        } else {
            default_hint
        };
        let picking = file_picker.as_ref().is_some_and(|(k, _)| *k == pick_kind);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0_f32;
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let pick_label = if picking { "Choosing…" } else { "Choose file…" };
                if ui
                    .add_enabled_ui(editable && file_picker.is_none(), |ui| {
                        theme::ghost_btn(ui, pick_label)
                    })
                    .inner
                    .clicked()
                {
                    *file_picker = Some((pick_kind, spawn_file_dialog(ctx, dialog_title, None)));
                    ui.ctx().request_repaint();
                }
                if allow_clear
                    && !path_value.trim().is_empty()
                    && ui
                        .add_enabled_ui(editable, |ui| theme::ghost_btn(ui, "Clear"))
                        .inner
                        .on_hover_text("Clear key file path for keyless endpoint")
                        .clicked()
                {
                    path_value.clear();
                    *edited = true;
                    ui.ctx().request_repaint();
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(
                            editable,
                            egui::TextEdit::singleline(path_value)
                                .hint_text(
                                    RichText::new(hint)
                                        .color(super::placeholder_color(palette.dark)),
                                )
                                .desired_width(ui.available_width().max(80.0_f32)),
                        )
                        .labelled_by(label.id)
                        .changed()
                    {
                        *edited = true;
                    }
                });
            });
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn show_direct_model_fields(
        ui: &mut Ui,
        palette: theme::Palette,
        editable: bool,
        model_label: &str,
        model_hint: &str,
        model_presets: &[&str],
        disallow_local_slug: bool,
        model: &mut String,
        effort: &mut String,
        effort_choices: &[&str],
        edited: &mut bool,
    ) -> bool {
        let hint_col = super::placeholder_color(palette.dark);
        if !model_presets.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(4.0_f32, 4.0_f32);
                ui.label(
                    RichText::new("Models:")
                        .size(12.0_f32)
                        .color(palette.muted_subtle()),
                );
                for &preset in model_presets {
                    if ui
                        .add_enabled(
                            editable,
                            egui::Button::selectable(model.trim() == preset, preset),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        *model = preset.to_owned();
                        *edited = true;
                        ui.ctx().request_repaint();
                    }
                }
            });
            ui.add_space(5.0_f32);
        }
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0_f32;
            let m_lbl = ui.label(design::semibold(model_label, 12.5_f32).color(palette.text));
            if ui
                .add_enabled(
                    editable,
                    egui::TextEdit::singleline(model)
                        .hint_text(RichText::new(model_hint).color(hint_col))
                        .desired_width(240.0_f32),
                )
                .labelled_by(m_lbl.id)
                .changed()
            {
                *edited = true;
            }
            let e_lbl = ui.label(design::semibold("Effort", 12.5_f32).color(palette.text));
            if ui
                .add_enabled(
                    editable,
                    egui::TextEdit::singleline(effort)
                        .hint_text(RichText::new("default").color(hint_col))
                        .desired_width(76.0_f32),
                )
                .labelled_by(e_lbl.id)
                .changed()
            {
                *edited = true;
            }
        });
        ui.add_space(3.0_f32);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0_f32;
            ui.label(
                RichText::new("Quick effort:")
                    .size(12.0_f32)
                    .color(palette.muted_subtle()),
            );
            for &level in effort_choices {
                if ui
                    .add_enabled(
                        editable,
                        egui::Button::selectable(effort.trim() == level, level),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    *effort = level.to_owned();
                    *edited = true;
                    ui.ctx().request_repaint();
                }
            }
        });
        let model_ok =
            valid_identifier(model) && (!disallow_local_slug || !is_local_model_slug(model));
        let effort_ok = valid_identifier(effort);
        if !model_ok {
            ui.add_space(3.0_f32);
            let msg = if disallow_local_slug {
                "Enter a valid non-local model ID (not hf/…)."
            } else {
                "Enter a valid model ID without spaces."
            };
            ui.label(
                RichText::new(msg)
                    .size(12.0_f32)
                    .color(palette.ink_on(theme::CORAL, palette.panel)),
            );
        }
        if !effort_ok {
            ui.add_space(3.0_f32);
            ui.label(
                RichText::new("Enter a valid reasoning effort.")
                    .size(12.0_f32)
                    .color(palette.ink_on(theme::CORAL, palette.panel)),
            );
        }
        model_ok && effort_ok
    }

    /// Fixed-height, non-jumpy centered `Workspace settings` modal with pinned
    /// header + tabs, single scrollable middle body, and always-visible pinned footer.
    /// Returns `(keep_open, command_to_dispatch, start_workspace)`.
    pub(in crate::desktop::neural) fn show_modal(
        &mut self,
        ctx: &egui::Context,
        app: &mut App,
    ) -> (bool, Option<Command>, bool) {
        if !app.submitting_dialog {
            ctx.data_mut(|d| {
                d.remove_temp::<&'static str>(egui::Id::new(SETTINGS_SUBMITTING_LABEL_ID));
            });
        }
        let scroll_identity = egui::Id::new("studio-settings-body-scroll").with(self.active_tab);
        let fresh = app.dialog_scroll_identity != Some(scroll_identity);
        app.dialog_scroll_identity = Some(scroll_identity);

        let dark = ctx.style().visuals.dark_mode;
        let pal = theme::Palette::new(dark);
        let screen = ctx.content_rect();
        let vm = 14.0_f32;
        let viewport = if screen.width() > vm * 2.0_f32 + 2.0_f32
            && screen.height() > vm * 2.0_f32 + 2.0_f32
        {
            screen.shrink(vm)
        } else {
            screen
        };
        const MODAL_FRAME_MARGIN: i8 = 16;
        let frame = design::modal_frame(
            pal,
            design::ModalSurface::Panel,
            10,
            egui::Margin::same(MODAL_FRAME_MARGIN),
        );
        let frame_chrome = frame.total_margin().sum();
        let max_outer_h = (screen.height() - 48.0_f32).max(360.0_f32);
        let max_inner_w = (viewport.width() - frame_chrome.x - 2.0_f32).max(260.0_f32);
        let max_inner_h = (max_outer_h - frame_chrome.y - 2.0_f32)
            .min((viewport.height() - frame_chrome.y - 2.0_f32).max(200.0_f32))
            .max(200.0_f32);
        let target_w = (screen.width() * 0.72_f32)
            .clamp(860.0_f32, 1080.0_f32)
            .min(max_inner_w)
            .floor();
        let target_h = (screen.height() * 0.84_f32)
            .clamp(600.0_f32, 900.0_f32)
            .min(max_inner_h)
            .floor();
        let fixed_inner = egui::vec2(target_w, target_h);

        let window_id = egui::Id::new("studio-workspace-settings");
        let scrim_id = window_id.with("scrim");
        let popup_open_before = egui::Popup::is_any_open(ctx);
        let scrim_resp = design::backdrop_scrim(ctx, scrim_id, egui::Order::Foreground);
        ctx.set_sublayer(
            egui::LayerId::new(egui::Order::Foreground, scrim_id),
            egui::LayerId::new(egui::Order::Foreground, window_id),
        );

        let title = if fixed_inner.x < 360.0_f32 {
            "Settings"
        } else {
            "Workspace settings"
        };
        let operator_desk_open = ctx.memory(|m| {
            let desk_layer =
                egui::LayerId::new(egui::Order::Foreground, egui::Id::new("operator-desk"));
            m.areas()
                .visible_layer_ids()
                .into_iter()
                .any(|layer| layer == desk_layer)
        });
        let dismissible = !app.busy;
        let allow_scrim = self.is_clean() && !app.workspace_find.open && !operator_desk_open;
        let allow_escape = !app.workspace_find.open && !operator_desk_open;

        let mut header_closed = false;
        let mut close_clicked = false;
        let mut command: Option<Command> = None;
        let mut start_workspace = false;
        let mut active_scroll_identity = scroll_identity;

        let window = egui::Window::new(title)
            .id(window_id)
            .order(egui::Order::Foreground)
            .title_bar(false)
            .collapsible(false)
            .resizable(false)
            .movable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .fixed_size(fixed_inner)
            .frame(frame)
            .constrain_to(viewport)
            .fade_in(false)
            .vscroll(false);

        let win_resp = window.show(ctx, |ui| {
            let inner_size = ui.max_rect().size().min(fixed_inner);
            ui.set_min_size(inner_size);
            ui.set_max_size(inner_size);
            let p = theme::palette(ui);

            // ── Pinned Top Header (title + settings tabs) ──
            let esc_hint = dismissible && allow_escape;
            if design::sheet_header_bar(ui, title, Some("STUDIO"), esc_hint) && dismissible {
                header_closed = true;
            }
            let tab_changed = self.show_tabs(ui);
            if tab_changed {
                active_scroll_identity =
                    egui::Id::new("studio-settings-body-scroll").with(self.active_tab);
            }
            let body_fresh = fresh || tab_changed;

            // Drain any ready Colab background probe results before measuring footer
            // reservation and rendering the top status banner so both stay in lockstep.
            if self.active_tab == SettingsTab::Connection && self.choice == Some(Choice::Colab) {
                if self.colab.is_probing() {
                    self.colab_session_check_started
                        .get_or_insert_with(std::time::Instant::now);
                }
                let _ = self.colab.poll(ctx);
                self.sync_cached_colab_auth();
            }

            // Reserve exact footer height + inter-widget spacing + bottom clearance so
            // the pinned bottom footer (`Ctrl+Enter to apply`, `Close`, primary CTA) is
            // always 100% visible, unclipped, and clickable at any screen height.
            let has_summary_pre = self.active_tab == SettingsTab::Connection
                && matches!(self.choice, Some(Choice::Colab | Choice::LocalLlm));
            let has_action_pre = self.has_colab_action_required();
            let footer_key = (
                has_summary_pre,
                app.submitting_dialog,
                app.error.is_some(),
                has_action_pre,
            );
            let est_footer_h = 60.0_f32
                + if has_summary_pre { 32.0_f32 } else { 0.0_f32 }
                + if app.submitting_dialog { 30.0_f32 } else { 0.0_f32 }
                + if app.error.is_some() { 64.0_f32 } else { 0.0_f32 }
                + if has_action_pre { 58.0_f32 } else { 0.0_f32 };
            let avail_h = ui.available_height().max(120.0_f32);
            let body_footer_gap = ui.spacing().item_spacing.y;
            let footer_bottom_safety = 4.0_f32;
            let min_body_h = 80.0_f32;
            let max_footer_h =
                (avail_h - min_body_h - body_footer_gap - footer_bottom_safety).max(60.0_f32);
            let footer_cache_id = window_id.with(("footer-h", footer_key));
            let reserved_footer_h = ctx
                .data(|d| d.get_temp::<f32>(footer_cache_id))
                .map(|h| h.max(44.0_f32))
                .unwrap_or(est_footer_h)
                .min(max_footer_h);
            let body_h = (avail_h - reserved_footer_h - body_footer_gap - footer_bottom_safety)
                .max(min_body_h);
            let body_w = ui.available_width().max(1.0_f32);

            // ── Single Scrollable Middle Body ──
            let mut outcome_opt: Option<SettingsBodyOutcome> = None;
            ui.allocate_ui_with_layout(
                egui::vec2(body_w, body_h),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    ui.set_min_size(egui::vec2(body_w, body_h));
                    ui.set_max_size(egui::vec2(body_w, body_h));
                    let prev_scroll = ui.spacing().scroll;
                    {
                        let sc = &mut ui.spacing_mut().scroll;
                        sc.floating = true;
                        sc.bar_width = sc.bar_width.max(6.0_f32);
                        sc.floating_width = sc.floating_width.max(4.0_f32);
                        sc.floating_allocated_width = sc.floating_allocated_width.max(8.0_f32);
                        sc.dormant_background_opacity =
                            sc.dormant_background_opacity.max(0.18_f32);
                        sc.active_background_opacity = sc.active_background_opacity.max(0.32_f32);
                        sc.dormant_handle_opacity = sc.dormant_handle_opacity.max(0.36_f32);
                        sc.active_handle_opacity = sc.active_handle_opacity.max(0.55_f32);
                        sc.interact_handle_opacity = sc.interact_handle_opacity.max(0.78_f32);
                    }
                    let mut area = egui::ScrollArea::vertical()
                        .id_salt(active_scroll_identity)
                        .max_height(body_h)
                        .min_scrolled_height(body_h.min(64.0_f32))
                        .scroll_bar_visibility(
                            egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                        )
                        .auto_shrink([false, false]);
                    if body_fresh {
                        area = area.vertical_scroll_offset(0.0_f32);
                    }
                    let prev_clip_margin = ui.visuals().clip_rect_margin;
                    ui.visuals_mut().clip_rect_margin = 0.0_f32;
                    let scroll_out = area.show(ui, |ui| {
                        ui.spacing_mut().scroll = prev_scroll;
                        ui.visuals_mut().clip_rect_margin = prev_clip_margin;
                        ui.set_min_width(ui.available_width());
                        outcome_opt = Some(self.show_body(ui, ctx, app));
                        ui.add_space(16.0_f32);
                    });
                    ui.visuals_mut().clip_rect_margin = prev_clip_margin;
                    ui.spacing_mut().scroll = prev_scroll;

                    let overflows_bottom = scroll_out.content_size.y
                        > scroll_out.inner_rect.height() + 2.0_f32
                        && scroll_out.state.offset.y + scroll_out.inner_rect.height()
                            < scroll_out.content_size.y - 2.0_f32;
                    let vp = scroll_out.inner_rect;
                    if overflows_bottom && vp.is_finite() && vp.is_positive() {
                        let clip = ui.clip_rect().intersect(vp);
                        if clip.is_finite() && clip.is_positive() {
                            let fade_h = 24.0_f32.min(clip.height() * 0.4_f32);
                            let fade_rect = egui::Rect::from_min_max(
                                egui::pos2(clip.left(), clip.bottom() - fade_h),
                                clip.right_bottom(),
                            );
                            if fade_rect.is_finite() && fade_rect.is_positive() {
                                let bg = p.panel;
                                let top_c =
                                    Color32::from_rgba_unmultiplied(bg.r(), bg.g(), bg.b(), 0);
                                let bot_c =
                                    Color32::from_rgba_unmultiplied(bg.r(), bg.g(), bg.b(), 255);
                                let mut mesh = egui::Mesh::default();
                                mesh.colored_vertex(fade_rect.left_top(), top_c);
                                mesh.colored_vertex(fade_rect.right_top(), top_c);
                                mesh.colored_vertex(fade_rect.right_bottom(), bot_c);
                                mesh.colored_vertex(fade_rect.left_bottom(), bot_c);
                                mesh.add_triangle(0, 1, 2);
                                mesh.add_triangle(0, 2, 3);
                                ui.painter().with_clip_rect(clip).add(mesh);
                            }
                        }
                    }
                },
            );

            let outcome = outcome_opt.unwrap_or(SettingsBodyOutcome {
                immediate_command: None,
                start_workspace: false,
                primary_label: None,
                primary_enabled: false,
                primary_hover: None,
                primary_disabled_hover: None,
                secondary_label: None,
                secondary_enabled: false,
                secondary_hover: None,
                selection_summary: None,
                selection_summary_hover: None,
                colab_action_required: None,
                backup_path: None,
            });
            command = outcome.immediate_command;
            if command.is_some() {
                start_workspace = outcome.start_workspace;
            }
            if let Some(archive) = outcome.backup_path {
                app.command(
                    ctx,
                    Command::Backup {
                        archive,
                        allow_secrets: false,
                    },
                );
            }

            let shortcut_submit = consume_submit_shortcut(
                ui,
                app,
                !app.busy && outcome.primary_label.is_some() && outcome.primary_enabled,
            );

            // ── Pinned Bottom Footer (always visible, never clipped) ──
            let mut primary_clicked = false;
            let mut secondary_clicked = false;
            let footer_resp = ui.vertical(|ui| {
                ui.add_space(4.0_f32);
                design::divider_h(ui);
                ui.add_space(6.0_f32);

                if app.submitting_dialog {
                    ui.scope(|ui| {
                        ui.spacing_mut().interact_size.y = 18.0_f32;
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 7.0_f32;
                            design::inline_calm_spinner(ui, 13.0_f32, p.accent);
                            let submitting_text = ctx
                                .data(|d| {
                                    d.get_temp::<&'static str>(egui::Id::new(
                                        SETTINGS_SUBMITTING_LABEL_ID,
                                    ))
                                })
                                .unwrap_or("Applying connection…");
                            ui.label(
                                RichText::new(submitting_text)
                                    .size(theme::SMALL_TEXT)
                                    .color(p.muted),
                            );
                        });
                    });
                    ui.add_space(5.0_f32);
                }

                if let Some(error) = &app.error {
                    modal_notice(ui, theme::CORAL, error.as_str());
                    ui.add_space(6.0_f32);
                }

                if let Some(msg) = outcome.colab_action_required.as_deref() {
                    let fill = p.wash(theme::CORAL);
                    let ink = p.ink_on(theme::CORAL, fill);
                    egui::Frame::new()
                        .fill(fill)
                        .stroke(Stroke::new(0.9_f32, p.border_for(theme::CORAL)))
                        .corner_radius(6)
                        .inner_margin(egui::Margin::symmetric(9, 6))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(7.0_f32, 4.0_f32);
                                modal_pill(ui, "ACTION NEEDED", theme::CORAL);
                                ui.add(
                                    egui::Label::new(
                                        design::semibold(msg, theme::SMALL_TEXT).color(ink),
                                    )
                                    .wrap(),
                                )
                                .on_hover_text(msg);
                            });
                        });
                    ui.add_space(6.0_f32);
                }

                if let Some(summary) = outcome.selection_summary.as_deref() {
                    ui.scope(|ui| {
                        ui.spacing_mut().interact_size.y = 18.0_f32;
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0_f32;
                            ui.label(
                                design::semibold("Selected:", 12.0_f32).color(p.muted_subtle()),
                            );
                            let lbl = ui.add(
                                egui::Label::new(
                                    design::mono_bold(summary, 11.5_f32).color(p.text),
                                )
                                .truncate(),
                            );
                            if let Some(tip) = outcome.selection_summary_hover.as_deref() {
                                lbl.on_hover_text(tip);
                            }
                        });
                    });
                    ui.add_space(6.0_f32);
                }

                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 7.0_f32;
                        if let Some(label) = outcome.primary_label.as_deref() {
                            let enabled = !app.busy && outcome.primary_enabled;
                            ui.add_enabled_ui(enabled, |ui| {
                                let mut resp = theme::primary_btn(ui, label);
                                if let Some(tip) = outcome.primary_hover.as_deref() {
                                    resp = resp.on_hover_text(tip);
                                }
                                let disabled_tip = if app.busy {
                                    Some("Please wait for the current operation to finish.")
                                } else {
                                    outcome.primary_disabled_hover.as_deref()
                                };
                                if let Some(disabled_tip) = disabled_tip {
                                    resp = resp.on_disabled_hover_text(disabled_tip);
                                }
                                if resp.clicked() {
                                    primary_clicked = true;
                                    ui.ctx().request_repaint();
                                }
                            });
                        }
                        if let Some(sec) = outcome.secondary_label.as_deref() {
                            let enabled = !app.busy && outcome.secondary_enabled;
                            ui.add_enabled_ui(enabled, |ui| {
                                let mut resp = theme::tinted_btn(ui, sec, p.amber);
                                if let Some(tip) = outcome.secondary_hover.as_deref() {
                                    resp = resp.on_hover_text(tip);
                                }
                                if resp.clicked() {
                                    secondary_clicked = true;
                                    ui.ctx().request_repaint();
                                }
                            });
                        }
                        ui.add_enabled_ui(!app.busy, |ui| {
                            if theme::ghost_btn(ui, "Close")
                                .on_disabled_hover_text(
                                    "Please wait for the current operation to finish.",
                                )
                                .clicked()
                            {
                                close_clicked = true;
                                ui.ctx().request_repaint();
                            }
                        });
                        if !app.busy
                            && outcome.primary_label.is_some()
                            && outcome.primary_enabled
                            && ui.available_width() >= 90.0_f32
                        {
                            ui.with_layout(
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                                    let key_str = if cfg!(target_os = "macos") {
                                        "⌘↵"
                                    } else {
                                        "Ctrl+↵"
                                    };
                                    design::paint_keycap(ui, key_str, p);
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new("to apply")
                                                .size(11.5_f32)
                                                .color(p.muted_subtle()),
                                        )
                                        .truncate(),
                                    );
                                },
                            );
                        }
                    });
                });
            });

            let actual_footer_h = footer_resp.response.rect.height().ceil();
            let actual_key = (
                outcome.selection_summary.is_some(),
                app.submitting_dialog,
                app.error.is_some(),
                outcome.colab_action_required.is_some(),
            );
            let actual_cache_id = window_id.with(("footer-h", actual_key));
            let _ = design::update_layout_height_bounded(ctx, actual_cache_id, actual_footer_h);

            if !app.busy && command.is_none() {
                if secondary_clicked {
                    command = self.submit_colab_switch_now(ctx, app);
                    if command.is_some() {
                        start_workspace = self.take_resume_workspace_after_colab();
                    }
                    ctx.request_repaint();
                } else if primary_clicked || shortcut_submit {
                    command = self.submit_primary(ctx, app);
                    if command.is_some() {
                        start_workspace = self.take_resume_workspace_after_colab();
                    }
                    ctx.request_repaint();
                }
            }
        });

        let win_rect = win_resp.as_ref().map(|resp| {
            let rect = resp.response.rect;
            let layer_painter = ctx.layer_painter(resp.response.layer_id);
            design::specimen_card_chrome(
                &layer_painter,
                rect.intersect(viewport),
                10.0_f32,
                Some(theme::ACCENT),
                pal,
                dark,
            );
            rect
        });

        let mut dismissed = header_closed || (!app.busy && close_clicked);
        if !dismissed
            && dismissible
            && !popup_open_before
            && !egui::Popup::is_any_open(ctx)
            && ctx.memory(|m| m.top_modal_layer().is_none())
        {
            let scrim_clicked = allow_scrim
                && scrim_resp.clicked()
                && win_rect.is_none_or(|rect| {
                    ctx.input(|i| i.pointer.interact_pos().or_else(|| i.pointer.latest_pos()))
                        .is_none_or(|pos| !rect.contains(pos))
                });
            let escape_pressed = !scrim_clicked
                && allow_escape
                && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
            if scrim_clicked || escape_pressed {
                dismissed = true;
            }
        }
        if dismissed {
            ctx.request_repaint();
        }
        let keep_open = !dismissed;
        if keep_open {
            if let Some(cmd) = &command {
                let label = match cmd {
                    Command::ConnectLocalLlm { .. } => "Starting Local LLM…",
                    Command::ConnectColab { .. } => "Connecting Google Colab…",
                    Command::ConnectAnthropic { .. } => "Connecting Anthropic…",
                    Command::ConnectGemini { .. } => "Connecting Gemini API…",
                    Command::ConnectRemote { .. } => "Connecting remote endpoint…",
                    Command::ConnectAcp { .. } => "Connecting ACP harness…",
                    Command::Configure { .. } => "Updating persona model…",
                    _ => "Applying connection…",
                };
                ctx.data_mut(|d| {
                    d.insert_temp(egui::Id::new(SETTINGS_SUBMITTING_LABEL_ID), label);
                });
            }
            app.dialog_scroll_identity = Some(active_scroll_identity);
        }
        (keep_open, command, start_workspace)
    }

    /// Clean underline tab strip anchored to a full-width 1px `p.hairline` rule.
    /// Two-pass allocate-then-paint so the active underline moves immediately on
    /// the click frame and never lags behind the body.
    /// Returns `true` when the active tab changed.
    pub(super) fn show_tabs(&mut self, ui: &mut Ui) -> bool {
        let p = theme::palette(ui);
        let full_w = ui.available_width().max(1.0_f32);
        let mut changed = false;
        let items: [(SettingsTab, &str); 4] = [
            (SettingsTab::Connection, "Connection"),
            (SettingsTab::PersonaModels, "Persona Models"),
            (SettingsTab::Appearance, "Appearance"),
            (SettingsTab::Workspace, "Workspace"),
        ];
        let mut active_underline: Option<(f32, f32, f32)> = None;
        let mut hover_underline: Option<(f32, f32, f32)> = None;
        let row_resp = ui
            .horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(20.0_f32, 4.0_f32);
                let mut slots = Vec::with_capacity(items.len());
                for (tab, label) in items {
                    let measure_galley =
                        egui::WidgetText::from(design::semibold(label, 13.5_f32)).into_galley(
                            ui,
                            Some(egui::TextWrapMode::Extend),
                            f32::INFINITY,
                            egui::FontSelection::Default,
                        );
                    let sz = egui::vec2(
                        (measure_galley.size().x + 4.0_f32).ceil(),
                        (measure_galley.size().y + 12.0_f32).max(28.0_f32).ceil(),
                    );
                    let (rect, resp) = ui.allocate_exact_size(sz, egui::Sense::click());
                    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                    if resp.clicked() && self.active_tab != tab {
                        self.active_tab = tab;
                        self.local_error = None;
                        changed = true;
                        ui.ctx().request_repaint();
                    }
                    slots.push((tab, label, rect, resp));
                }
                for (tab, label, rect, resp) in slots {
                    let active = self.active_tab == tab;
                    let hovered = resp.hovered();
                    let focused = resp.has_focus();
                    let rich = if active {
                        design::semibold(label, 13.5_f32)
                    } else {
                        design::medium(label, 13.5_f32)
                    };
                    let galley = egui::WidgetText::from(rich).into_galley(
                        ui,
                        Some(egui::TextWrapMode::Extend),
                        f32::INFINITY,
                        egui::FontSelection::Default,
                    );
                    let fg = if active || hovered || focused {
                        p.text
                    } else {
                        p.muted
                    };
                    if ui.is_rect_visible(rect) {
                        if focused {
                            ui.painter().rect_stroke(
                                rect.expand2(egui::vec2(3.0_f32, 0.0_f32)),
                                4.0_f32,
                                Stroke::new(1.25_f32, p.accent),
                                egui::StrokeKind::Inside,
                            );
                        }
                        let gx = rect.center().x - galley.size().x * 0.5_f32;
                        let gy = rect.top() + 4.0_f32;
                        ui.painter().galley(egui::pos2(gx, gy), galley, fg);
                        if active {
                            active_underline = Some((rect.left(), rect.right(), rect.bottom()));
                        } else if hovered {
                            hover_underline = Some((rect.left(), rect.right(), rect.bottom()));
                        }
                    }
                    resp.widget_info(|| {
                        egui::WidgetInfo::selected(
                            egui::WidgetType::SelectableLabel,
                            ui.is_enabled(),
                            active,
                            label,
                        )
                    });
                }
            })
            .response;
        let track_y = row_resp.rect.bottom();
        let track_right = (row_resp.rect.left() + full_w).max(row_resp.rect.right());
        ui.painter().line_segment(
            [
                egui::pos2(row_resp.rect.left(), track_y),
                egui::pos2(track_right, track_y),
            ],
            Stroke::new(1.0_f32, p.hairline),
        );
        if let Some((x0, x1, y)) = hover_underline {
            ui.painter().line_segment(
                [egui::pos2(x0, y - 0.5_f32), egui::pos2(x1, y - 0.5_f32)],
                Stroke::new(2.0_f32, p.border),
            );
        }
        if let Some((x0, x1, y)) = active_underline {
            ui.painter().line_segment(
                [egui::pos2(x0, y - 0.5_f32), egui::pos2(x1, y - 0.5_f32)],
                Stroke::new(2.0_f32, p.accent),
            );
        }
        ui.add_space(6.0_f32);
        changed
    }

    pub(super) fn submit_primary(&mut self, ctx: &egui::Context, app: &mut App) -> Option<Command> {
        match self.active_tab {
            SettingsTab::Connection => self.submit_connection(ctx, app),
            SettingsTab::PersonaModels => self.submit_persona_model(app),
            SettingsTab::Appearance | SettingsTab::Workspace => None,
        }
    }

    fn submit_persona_model(&mut self, app: &App) -> Option<Command> {
        let running = app.running
            || matches!(
                app.runner_observation,
                ai_personas::neural::live::RunnerObservation::Observed { .. }
            );
        if running
            || !app.can_start_run()
            || self.key_save_rx.is_some()
            || self.colab.is_starting()
            || self.colab.is_stopping()
            || self.pending_colab_drain_switch
        {
            return None;
        }
        let persona = self.edit_persona_id.trim();
        let model = self.edit_model.trim();
        let effort = self.edit_effort.trim();
        if persona.is_empty() || model.is_empty() || effort.is_empty() {
            return None;
        }
        self.local_error = None;
        let reason = if self.edit_reason.trim().is_empty() {
            "Operator updated model selection in Studio settings".to_owned()
        } else {
            self.edit_reason.trim().to_owned()
        };
        Some(Command::Configure {
            persona: persona.to_owned(),
            model: Some(model.to_owned()),
            effort: Some(effort.to_owned()),
            expected: None,
            reason,
        })
    }

    fn can_submit_colab_now(&self, allow_already_draining: bool) -> bool {
        if self.colab.is_stopping()
            || self.colab.is_cancelling()
            || (!allow_already_draining && self.pending_colab_drain_switch)
            || self.colab_probing()
            || self.colab.action_required_summary().is_some()
            || self.colab.has_error()
            || self.colab.selected_model_id().is_empty()
            || (!self.colab.is_selected_running() && !self.colab_effectively_signed_in())
        {
            return false;
        }
        ai_personas::colab_cli::normalize_colab_endpoint_base(self.colab.endpoint_base()).is_ok()
    }

    fn submit_colab_switch_now(
        &mut self,
        ctx: &egui::Context,
        app: &mut App,
    ) -> Option<Command> {
        if self.active_tab != SettingsTab::Connection || self.choice != Some(Choice::Colab) {
            return None;
        }
        if !self.can_submit_colab_now(true) || self.colab_switch_force_cancel {
            return None;
        }
        let run_active = app.running || app.runner_observed();
        if run_active {
            self.local_error = None;
            self.pending_colab_drain_switch = true;
            self.colab_switch_force_cancel = true;
            self.resume_workspace_after_colab = true;
            self.colab.trigger_prefetch_selected();
            app.request_cancel_active_run_for_switch(ctx);
            ctx.request_repaint_after(std::time::Duration::from_millis(120));
            return None;
        }
        self.local_error = None;
        self.pending_colab_drain_switch = false;
        self.colab_switch_force_cancel = false;
        self.resume_workspace_after_colab = app
            .records("work")
            .iter()
            .any(|w| w["body"]["phase"] == "open");
        app.pending_colab_launch_info = Some(self.build_colab_launch_notice());
        self.colab.commit_start_detached(ctx);
        app.pending_connection_override = None;
        Some(self.build_connect_colab_command(false))
    }

    fn submit_connection(&mut self, ctx: &egui::Context, app: &mut App) -> Option<Command> {
        let personas_snapshot = app.records("personas");
        let any_local_llm = personas_snapshot.iter().any(|p| {
            matches!(
                parse_access_mode(&p["body"]["provider"]["mode"]),
                Some(AccessMode::LocalLlm | AccessMode::ColabCli)
            ) || is_local_model_slug(s(&p["body"]["provider"], "model"))
        });
        let any_non_openai = any_local_llm
            || personas_snapshot.iter().any(|p| {
                matches!(
                    parse_access_mode(&p["body"]["provider"]["mode"]),
                    Some(
                        AccessMode::AnthropicApiKey
                            | AccessMode::GeminiApiKey
                            | AccessMode::RemoteEndpoint
                            | AccessMode::OpenRouterApiKey
                            | AccessMode::Acp
                    )
                )
            });
        let any_non_openrouter = any_local_llm
            || personas_snapshot.iter().any(|p| {
                parse_access_mode(&p["body"]["provider"]["mode"])
                    != Some(AccessMode::OpenRouterApiKey)
                    && !s(&p["body"]["provider"], "model").contains('/')
            });
        let current_source_label = workspace_source_label(personas_snapshot, false);
        let any_default_effort = personas_snapshot
            .iter()
            .any(|p| s(&p["body"]["provider"], "effort").trim() == "default");
        let persona_ids: Vec<String> = personas_snapshot
            .iter()
            .map(|p| s(&p["body"], "id").to_owned())
            .filter(|id| !id.is_empty())
            .collect();

        match self.choice {
            None => None,
            Some(Choice::LocalLlm) => {
                let endpoint_trimmed = self.local_llm.endpoint_base.trim();
                if ai_personas::local_llm::normalize_loopback_endpoint_base(endpoint_trimmed)
                    .is_err()
                {
                    return None;
                }
                let will_auto_start = !self.local_llm.is_selected_running()
                    && self.local_llm.selected_hf_repo.is_some();
                if will_auto_start {
                    self.local_error = None;
                    self.pending_apply_after_local_llm = true;
                    self.local_llm.trigger_pull_and_start(ctx);
                    return None;
                }
                self.local_error = None;
                app.pending_connection_override = None;
                Some(Command::ConnectLocalLlm {
                    endpoint: (!endpoint_trimmed.is_empty()).then(|| endpoint_trimmed.to_owned()),
                    model: Some(self.local_llm.selected_model_id.trim().to_owned()),
                    hf_repo: self.local_llm.selected_hf_repo.clone(),
                    hf_file: self.local_llm.selected_hf_file.clone(),
                    auto_start: false,
                })
            }
            Some(Choice::Colab) => {
                if !self.can_submit_colab_now(false) {
                    return None;
                }
                let run_active = app.running || app.runner_observed();
                if run_active {
                    self.local_error = None;
                    self.pending_colab_drain_switch = true;
                    self.colab_switch_force_cancel = false;
                    self.resume_workspace_after_colab = true;
                    // Stage model weights on the live remote supervisor while the active turn drains.
                    self.colab.trigger_prefetch_selected();
                    app.request_finish_active_run(ctx);
                    ctx.request_repaint_after(std::time::Duration::from_millis(150));
                    return None;
                }
                let has_open_work = app
                    .records("work")
                    .iter()
                    .any(|w| w["body"]["phase"] == "open");
                let any_runtime_paused = app.records("controls").iter().any(|c| {
                    c["state"] == "paused"
                        && s(c, "scope").starts_with("persona:")
                        && c["origin"]["kind"] == "runtime"
                });
                let running_matches = self.colab.is_selected_running();
                let save_only_unchanged = running_matches
                    && self.colab_active
                    && !self.colab_edited
                    && !any_runtime_paused
                    && self.workspace_colab_model.as_deref().is_some_and(|m| {
                        m.eq_ignore_ascii_case(self.colab.selected_model_id())
                    });
                self.resume_workspace_after_colab = has_open_work && !save_only_unchanged;
                self.local_error = None;
                app.pending_colab_launch_info = Some(self.build_colab_launch_notice());
                self.colab.commit_start_detached(ctx);
                app.pending_connection_override = None;
                Some(self.build_connect_colab_command(false))
            }
            Some(Choice::OpenRouter) => {
                if self.key_save_rx.is_some() {
                    return None;
                }
                self.local_error = None;
                let target_path = if !self.openrouter_key_file.trim().is_empty() {
                    helpers::expand(std::path::Path::new(self.openrouter_key_file.trim()))
                } else {
                    default_private_key_path("openrouter.key")
                };
                let next_override = any_non_openrouter.then(|| PendingConnectionOverride {
                    personas: persona_ids,
                    model: Some(self.openrouter_switch_model.trim().to_owned()),
                    effort: Some(self.openrouter_switch_effort.trim().to_owned()),
                    reason: format!(
                        "Operator switched workspace from {current_source_label} to OpenRouter in Studio settings"
                    ),
                });
                let raw_key = self.openrouter_key_input.trim().to_owned();
                if !raw_key.is_empty() {
                    self.spawn_save_private_key(
                        ctx,
                        app,
                        "OpenRouter",
                        target_path,
                        raw_key,
                        KeySaveTarget::OpenRouter {
                            override_cfg: next_override,
                        },
                    );
                    None
                } else if !self.openrouter_key_file.trim().is_empty() {
                    app.pending_connection_override = next_override;
                    Some(Command::ConnectOpenRouter {
                        openrouter_key_file: target_path,
                    })
                } else {
                    None
                }
            }
            Some(Choice::Platform) => {
                if self.key_save_rx.is_some() {
                    return None;
                }
                self.local_error = None;
                let target_path = if !self.key_file.trim().is_empty() {
                    helpers::expand(std::path::Path::new(self.key_file.trim()))
                } else {
                    default_private_key_path("openai.key")
                };
                let next_override = any_non_openai.then(|| PendingConnectionOverride {
                    personas: persona_ids,
                    model: Some(self.platform_switch_model.trim().to_owned()),
                    effort: Some(self.platform_switch_effort.trim().to_owned()),
                    reason: format!(
                        "Operator switched workspace from {current_source_label} to OpenAI API key in Studio settings"
                    ),
                });
                let raw_key = self.platform_key_input.trim().to_owned();
                if !raw_key.is_empty() {
                    self.spawn_save_private_key(
                        ctx,
                        app,
                        "OpenAI",
                        target_path,
                        raw_key,
                        KeySaveTarget::Platform {
                            override_cfg: next_override,
                        },
                    );
                    None
                } else if !self.key_file.trim().is_empty() {
                    app.pending_connection_override = next_override;
                    Some(Command::ConnectPlatform {
                        platform_key_file: target_path,
                    })
                } else {
                    None
                }
            }
            Some(Choice::Anthropic) => {
                if self.key_save_rx.is_some() {
                    return None;
                }
                let model = self.anthropic_model.trim();
                let effort = self.anthropic_effort.trim();
                if !valid_identifier(model)
                    || is_local_model_slug(model)
                    || !valid_identifier(effort)
                {
                    return None;
                }
                self.local_error = None;
                let target_path = if !self.anthropic_key_file.trim().is_empty() {
                    helpers::expand(std::path::Path::new(self.anthropic_key_file.trim()))
                } else {
                    default_private_key_path("anthropic.key")
                };
                let raw_key = self.anthropic_key_input.trim().to_owned();
                let model_opt = Some(model.to_owned());
                let effort_opt = Some(effort.to_owned());
                if !raw_key.is_empty() {
                    self.spawn_save_private_key(
                        ctx,
                        app,
                        "Anthropic",
                        target_path,
                        raw_key,
                        KeySaveTarget::Anthropic {
                            model: model_opt,
                            effort: effort_opt,
                        },
                    );
                    None
                } else if !self.anthropic_key_file.trim().is_empty() {
                    app.pending_connection_override = None;
                    Some(Command::ConnectAnthropic {
                        anthropic_key_file: target_path,
                        model: model_opt,
                        effort: effort_opt,
                    })
                } else {
                    None
                }
            }
            Some(Choice::Gemini) => {
                if self.key_save_rx.is_some() {
                    return None;
                }
                let model = self.gemini_model.trim();
                let effort = self.gemini_effort.trim();
                if !valid_identifier(model)
                    || is_local_model_slug(model)
                    || !valid_identifier(effort)
                {
                    return None;
                }
                self.local_error = None;
                let target_path = if !self.gemini_key_file.trim().is_empty() {
                    helpers::expand(std::path::Path::new(self.gemini_key_file.trim()))
                } else {
                    default_private_key_path("gemini.key")
                };
                let raw_key = self.gemini_key_input.trim().to_owned();
                let model_opt = Some(model.to_owned());
                let effort_opt = Some(effort.to_owned());
                if !raw_key.is_empty() {
                    self.spawn_save_private_key(
                        ctx,
                        app,
                        "Gemini API",
                        target_path,
                        raw_key,
                        KeySaveTarget::Gemini {
                            model: model_opt,
                            effort: effort_opt,
                        },
                    );
                    None
                } else if !self.gemini_key_file.trim().is_empty() {
                    app.pending_connection_override = None;
                    Some(Command::ConnectGemini {
                        gemini_key_file: target_path,
                        model: model_opt,
                        effort: effort_opt,
                    })
                } else {
                    None
                }
            }
            Some(Choice::Remote) => {
                if self.key_save_rx.is_some() {
                    return None;
                }
                let Ok(endpoint) =
                    ai_personas::provider::capability_probe::normalize_remote_endpoint_base(
                        self.remote_endpoint.trim(),
                    )
                else {
                    return None;
                };
                let model = self.remote_model.trim();
                let effort = self.remote_effort.trim();
                if !valid_identifier(model) || !valid_identifier(effort) {
                    return None;
                }
                self.local_error = None;
                let model_opt = Some(model.to_owned());
                let effort_opt = Some(effort.to_owned());
                let raw_key = self.remote_key_input.trim().to_owned();
                if !raw_key.is_empty() {
                    let target_path = if !self.remote_key_file.trim().is_empty() {
                        helpers::expand(std::path::Path::new(self.remote_key_file.trim()))
                    } else {
                        default_private_key_path("remote.key")
                    };
                    self.spawn_save_private_key(
                        ctx,
                        app,
                        "Remote endpoint",
                        target_path,
                        raw_key,
                        KeySaveTarget::Remote {
                            endpoint,
                            model: model_opt,
                            effort: effort_opt,
                        },
                    );
                    None
                } else {
                    let key_file = (!self.remote_key_file.trim().is_empty())
                        .then(|| helpers::expand(std::path::Path::new(self.remote_key_file.trim())));
                    app.pending_connection_override = None;
                    Some(Command::ConnectRemote {
                        endpoint,
                        key_file,
                        model: model_opt,
                        effort: effort_opt,
                    })
                }
            }
            Some(Choice::Acp) => {
                let agents = self.acp_brain_agents.get_or_insert_with(
                    ai_personas::provider::acp::list_installed_acp_brain_agents,
                );
                if agents.is_empty() {
                    return None;
                }
                let agent_trimmed = self.acp_agent.trim();
                let agent =
                    if agent_trimmed.is_empty() || agent_trimmed.eq_ignore_ascii_case("auto") {
                        Some("auto".to_owned())
                    } else {
                        if !agents.iter().any(|a| a.id.eq_ignore_ascii_case(agent_trimmed)) {
                            return None;
                        }
                        Some(agent_trimmed.to_owned())
                    };
                let model_trimmed = self.acp_model.trim();
                if !model_trimmed.is_empty() && !valid_identifier(model_trimmed) {
                    return None;
                }
                let model = (!model_trimmed.is_empty()
                    && !model_trimmed.eq_ignore_ascii_case("auto"))
                .then(|| model_trimmed.to_owned());
                self.local_error = None;
                app.pending_connection_override = None;
                Some(Command::ConnectAcp { agent, model })
            }
            Some(Choice::Codex) => {
                let needs_codex_transition = any_non_openai || any_default_effort;
                self.local_error = None;
                app.pending_connection_override = needs_codex_transition.then(|| {
                    let model_trimmed = self.codex_switch_model.trim();
                    PendingConnectionOverride {
                        personas: persona_ids,
                        model: (!model_trimmed.is_empty()).then(|| model_trimmed.to_owned()),
                        effort: Some(self.codex_switch_effort.trim().to_owned()),
                        reason: "Operator switched workspace to Codex login in Studio settings"
                            .to_owned(),
                    }
                });
                Some(Command::ConnectCodex(AuthRoute {
                    codex_executable: helpers::expand(std::path::Path::new(
                        self.codex.executable.trim(),
                    )),
                    host_home: helpers::expand(std::path::Path::new(self.codex.host_home.trim())),
                    codex_home: helpers::expand(std::path::Path::new(self.codex.codex_home.trim())),
                }))
            }
        }
    }

    pub(super) fn show_body(
        &mut self,
        ui: &mut Ui,
        ctx: &egui::Context,
        app: &mut App,
    ) -> SettingsBodyOutcome {
        let async_cmd = self.poll_async(ctx, app);
        let start_workspace = async_cmd
            .as_ref()
            .is_some_and(|c| matches!(c, Command::ConnectColab { .. }))
            && self.take_resume_workspace_after_colab();
        let backup_path = self.picked_backup.take();
        let mut outcome = match self.active_tab {
            SettingsTab::Connection => {
                self.show_connection_tab(ui, ctx, app, async_cmd, backup_path)
            }
            SettingsTab::PersonaModels => {
                self.show_persona_models_tab(ui, app, async_cmd, backup_path)
            }
            SettingsTab::Appearance => {
                self.show_appearance_tab(ui, ctx, app, async_cmd, backup_path)
            }
            SettingsTab::Workspace => {
                self.show_workspace_tab(ui, ctx, app, async_cmd, backup_path)
            }
        };
        outcome.start_workspace = start_workspace;
        outcome
    }

    fn show_connection_tab(
        &mut self,
        ui: &mut Ui,
        ctx: &egui::Context,
        app: &mut App,
        async_cmd: Option<Command>,
        backup_path: Option<std::path::PathBuf>,
    ) -> SettingsBodyOutcome {
        let palette = theme::palette(ui);
        let run_active = app.running || app.runner_observed();
        let runner_has_workers = matches!(
            &app.runner_observation,
            ai_personas::neural::live::RunnerObservation::Observed { workers, .. }
                if !workers.is_empty()
        );
        let has_active_turns = {
            let pulse = &app.stage.model.pulse;
            pulse.live > 0 || pulse.calls > 0 || pulse.tools > 0 || runner_has_workers
        };
        let all_personas_paused = {
            let pulse = &app.stage.model.pulse;
            !app.stage.model.personas.is_empty()
                && pulse.live == 0
                && pulse.ready == 0
                && pulse.paused > 0
        };
        let any_runtime_paused = app.records("controls").iter().any(|c| {
            c["state"] == "paused"
                && s(c, "scope").starts_with("persona:")
                && c["origin"]["kind"] == "runtime"
        });
        let colab_initial_probing = self.choice == Some(Choice::Colab) && self.colab.is_probing();
        if self.choice == Some(Choice::Colab) {
            if colab_initial_probing {
                self.colab_session_check_started
                    .get_or_insert_with(std::time::Instant::now);
            }
            let _ = self.colab.poll(ctx);
            self.sync_cached_colab_auth();
        }
        let cached_live_colab = self.colab.live_state();
        let cached_live_starting =
            cached_live_colab.is_some_and(|s| s.status.eq_ignore_ascii_case("starting"));
        let cached_live_running = cached_live_colab.is_some_and(|s| {
            !s.status.eq_ignore_ascii_case("starting") && !s.status.eq_ignore_ascii_case("stopped")
        });
        let colab_live_hw = self
            .colab
            .running_instance_label()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                cached_live_colab.map(|s| s.accelerator.short_label(s.high_mem).to_owned())
            });
        let colab_running = self.colab.is_live_bridge_ready();
        let colab_booting = self.colab.is_starting()
            || cached_live_starting
            || ai_personas::colab_cli::in_flight_colab_boot_status().is_some();
        let colab_stopping = self.colab.is_stopping();
        let colab_has_cached_live = colab_live_hw.is_some() || cached_live_running;
        let colab_probing_now =
            colab_initial_probing || self.colab.is_probing() || self.colab_probing();
        if colab_running
            || colab_booting
            || colab_stopping
            || (!colab_has_cached_live && !colab_probing_now)
        {
            self.colab_session_check_started = None;
        } else if colab_has_cached_live || colab_probing_now {
            self.colab_session_check_started
                .get_or_insert_with(std::time::Instant::now);
        }
        let colab_check_elapsed_secs = self
            .colab_session_check_started
            .map_or(0.0_f32, |t| t.elapsed().as_secs_f32());
        let colab_checking_session = !colab_running
            && !colab_booting
            && !colab_stopping
            && (colab_probing_now
                || (colab_has_cached_live && colab_check_elapsed_secs < 12.0_f32));
        let colab_live_unverified = !colab_running
            && !colab_booting
            && !colab_stopping
            && !colab_checking_session
            && colab_has_cached_live;
        if run_active {
            let target_hw = self
                .colab
                .accelerator()
                .short_label(self.colab.high_mem());
            if self.pending_colab_drain_switch {
                let fill = palette.wash(palette.teal);
                let ink = palette.ink_on(palette.teal, fill);
                egui::Frame::new()
                    .fill(fill)
                    .stroke(Stroke::new(1.0_f32, palette.border_for(palette.teal)))
                    .corner_radius(7)
                    .inner_margin(egui::Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(8.0_f32, 4.0_f32);
                            design::inline_calm_spinner(ui, 13.0_f32, ink);
                            let drain_msg = if self.colab_switch_force_cancel {
                                format!(
                                    "Cancelling active turns before switching Google Colab to {target_hw}… Your workspace run will automatically resume once connected."
                                )
                            } else if has_active_turns {
                                format!(
                                    "Finishing active turn before switching Google Colab to {target_hw}… Your workspace run will automatically resume once connected."
                                )
                            } else if colab_running || colab_has_cached_live {
                                format!(
                                    "Closing workspace runner before switching Google Colab to {target_hw}… Your workspace run will automatically resume once connected."
                                )
                            } else {
                                format!(
                                    "Closing paused runner before starting Google Colab {target_hw}… Your workspace run will automatically resume once connected."
                                )
                            };
                            ui.label(
                                RichText::new(drain_msg)
                                    .size(theme::SMALL_TEXT)
                                    .color(ink),
                            );
                            if !self.colab_switch_force_cancel
                                && !app.busy
                                && theme::tinted_btn(ui, "Switch Now", palette.amber)
                                    .on_hover_text("Cancel in-flight turns and switch immediately")
                                    .clicked()
                            {
                                let _ = self.submit_colab_switch_now(ctx, app);
                                ui.ctx().request_repaint();
                            }
                            if theme::ghost_btn(ui, "Cancel switch").clicked() {
                                self.pending_colab_drain_switch = false;
                                self.colab_switch_force_cancel = false;
                                self.resume_workspace_after_colab = false;
                                if app.restore_global_after_colab_switch {
                                    app.restore_global_scheduling_async(ctx);
                                }
                                ui.ctx().request_repaint();
                            }
                        });
                    });
                ui.add_space(8.0_f32);
            } else {
                let (banner_tone, show_spinner, msg) = if self.choice == Some(Choice::Colab) {
                    if colab_booting {
                        (
                            palette.teal,
                            false,
                            "Workspace run is open while Google Colab is provisioning below. You can finish the run or adjust your GPU/TPU & model once startup settles."
                                .to_owned(),
                        )
                    } else if colab_stopping {
                        (
                            palette.amber,
                            false,
                            "Workspace run is open while Google Colab is stopping below."
                                .to_owned(),
                        )
                    } else if colab_checking_session {
                        let checking_msg = match (colab_live_hw.as_deref(), all_personas_paused) {
                            (Some(hw), true) => format!(
                                "Checking live Colab session ({hw})… Personas are currently paused; once verified below, click Resume to continue or switch hardware below."
                            ),
                            (Some(hw), false) => format!(
                                "Checking live Colab session ({hw})… Verifying loopback bridge health below."
                            ),
                            (None, true) => "Checking live Colab session… Personas are currently paused while session status is verified below.".to_owned(),
                            (None, false) => "Checking live Colab session… Verifying authentication and loopback bridge status below.".to_owned(),
                        };
                        (palette.teal, true, checking_msg)
                    } else if colab_running {
                        if all_personas_paused {
                            let live_msg = match colab_live_hw.as_deref() {
                                Some(hw) => format!(
                                    "Colab session is live ({hw}); personas are currently paused — click Resume to continue, or pick another GPU/TPU & model below to switch."
                                ),
                                None => "Colab session is live; personas are currently paused — click Resume to continue, or pick another GPU/TPU & model below to switch."
                                    .to_owned(),
                            };
                            (palette.teal, false, live_msg)
                        } else {
                            (
                                palette.amber,
                                false,
                                "Workspace run is active. Pick another GPU/TPU or model below and click “Finish Turn & Switch” (or “Switch Now” to cancel in-flight turns immediately)."
                                    .to_owned(),
                            )
                        }
                    } else if colab_live_unverified {
                        let unverified_msg = match (colab_live_hw.as_deref(), all_personas_paused) {
                            (Some(hw), true) => format!(
                                "Colab session ({hw}) is active, but the loopback bridge is busy or unreachable and personas are paused. Check session status below or reconnect."
                            ),
                            (Some(hw), false) => format!(
                                "Colab session ({hw}) is active, but the loopback bridge is busy or unreachable. Check session status below or reconnect."
                            ),
                            (None, true) => "A Colab session is active, but the loopback bridge is busy or unreachable and personas are paused. Check session status below or reconnect.".to_owned(),
                            (None, false) => "A Colab session is active, but the loopback bridge is busy or unreachable. Check session status below or reconnect.".to_owned(),
                        };
                        (palette.amber, false, unverified_msg)
                    } else if all_personas_paused {
                        (
                            palette.amber,
                            false,
                            format!(
                                "Workspace run is open, but Colab is stopped and personas are paused. Configure your GPU/TPU & model below and click “Start {target_hw} & Resume” to start Colab and resume."
                            ),
                        )
                    } else {
                        let cta = if has_active_turns {
                            format!("Finish Turn & Start {target_hw}")
                        } else {
                            format!("Start {target_hw} & Resume")
                        };
                        (
                            palette.amber,
                            false,
                            format!(
                                "Workspace run is open, but Colab is currently stopped. Configure your GPU/TPU & model below and click “{cta}” to start Colab and reconnect."
                            ),
                        )
                    }
                } else if all_personas_paused {
                    (
                        palette.amber,
                        false,
                        "A workspace run is open, but all personas are paused. Finish the run before switching to another provider (or select Google Colab to start or switch instances)."
                            .to_owned(),
                    )
                } else {
                    (
                        palette.amber,
                        false,
                        "A workspace run is currently active. Finish the run before switching to another provider (or select Google Colab to drain & switch instances)."
                            .to_owned(),
                    )
                };
                if show_spinner {
                    let fill = palette.wash(banner_tone);
                    let ink = palette.ink_on(banner_tone, fill);
                    egui::Frame::new()
                        .fill(fill)
                        .stroke(Stroke::new(0.8_f32, palette.border_for(banner_tone)))
                        .corner_radius(6)
                        .inner_margin(egui::Margin::symmetric(10, 7))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 7.0_f32;
                                design::inline_calm_spinner(ui, 13.0_f32, ink);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&msg)
                                            .size(theme::SMALL_TEXT)
                                            .color(ink),
                                    )
                                    .wrap(),
                                );
                            });
                        });
                    ctx.request_repaint_after(std::time::Duration::from_millis(250));
                } else {
                    modal_notice(ui, banner_tone, &msg);
                }
                ui.add_space(6.0_f32);
                app.finish_run_button(ui);
                ui.add_space(8.0_f32);
            }
        }

        let ready = !run_active
            && app.can_start_run()
            && self.key_save_rx.is_none()
            && !self.colab.is_stopping()
            && !self.colab.is_cancelling();
        let editable = !app.busy && self.key_save_rx.is_none() && !self.pending_colab_drain_switch;
        let personas_snapshot = app.records("personas");
        let workspace_route = detect_workspace_route(personas_snapshot);
        let any_local_llm = personas_snapshot.iter().any(|p| {
            matches!(
                parse_access_mode(&p["body"]["provider"]["mode"]),
                Some(AccessMode::LocalLlm | AccessMode::ColabCli)
            ) || is_local_model_slug(s(&p["body"]["provider"], "model"))
        });
        let any_non_openai = any_local_llm
            || personas_snapshot.iter().any(|p| {
                matches!(
                    parse_access_mode(&p["body"]["provider"]["mode"]),
                    Some(
                        AccessMode::AnthropicApiKey
                            | AccessMode::GeminiApiKey
                            | AccessMode::RemoteEndpoint
                            | AccessMode::OpenRouterApiKey
                            | AccessMode::Acp
                    )
                )
            });
        let any_non_openrouter = any_local_llm
            || personas_snapshot.iter().any(|p| {
                parse_access_mode(&p["body"]["provider"]["mode"])
                    != Some(AccessMode::OpenRouterApiKey)
                    && !s(&p["body"]["provider"], "model").contains('/')
            });
        let current_source_label = workspace_source_label(personas_snapshot, true);
        let any_default_effort = personas_snapshot
            .iter()
            .any(|p| s(&p["body"]["provider"], "effort").trim() == "default");
        if any_non_openai && self.codex_switch_model.trim().is_empty() && !self.switch_fields_edited
        {
            self.codex_switch_model = "gpt-5.4".into();
        }

        let mut primary_label: Option<String> = None;
        let mut primary_enabled = false;
        let mut primary_hover: Option<String> = None;
        let mut primary_disabled_hover: Option<String> = None;
        let mut secondary_label: Option<String> = None;
        let mut secondary_enabled = false;
        let mut secondary_hover: Option<String> = None;
        let mut selection_summary: Option<String> = None;
        let mut selection_summary_hover: Option<String> = None;
        let mut colab_action_required: Option<String> = None;

        if let Some((provider_label, _)) = &self.key_save_rx {
            ui.horizontal(|ui| {
                design::inline_calm_spinner(ui, 13.0_f32, palette.accent);
                ui.label(
                    RichText::new(format!("Saving private {provider_label} key…"))
                        .size(theme::SMALL_TEXT)
                        .color(palette.muted),
                );
            });
            ui.add_space(6.0_f32);
        }
        if let Some(err) = &self.local_error {
            modal_notice(ui, theme::CORAL, err);
            ui.add_space(6.0_f32);
        }

        ui.horizontal_wrapped(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new("Shared engine · preserves private compasses & history")
                        .size(11.5_f32)
                        .color(palette.muted_subtle()),
                );
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    design::quiet_section_label(ui, "Provider for future calls");
                });
            });
        });
        ui.add_space(4.0_f32);
        let prev_choice = self.choice;
        let tab_changed = ui
            .add_enabled_ui(editable, |ui| {
                show_segmented_tabs(
                    ui,
                    "connection-auth-choice",
                    &mut self.choice,
                    &[
                        (Some(Choice::Codex), "Codex login"),
                        (Some(Choice::Platform), "OpenAI API key"),
                        (Some(Choice::Anthropic), "Anthropic"),
                        (Some(Choice::Gemini), "Gemini API"),
                        (Some(Choice::OpenRouter), "OpenRouter"),
                        (Some(Choice::Remote), "Custom / Remote"),
                        (Some(Choice::LocalLlm), "Local LLM"),
                        (Some(Choice::Colab), "Google Colab"),
                        (Some(Choice::Acp), "ACP Harness"),
                    ],
                    None,
                )
            })
            .inner;
        if tab_changed && self.choice != prev_choice {
            self.local_error = None;
            self.pending_apply_after_local_llm = false;
            self.pending_colab_drain_switch = false;
            self.colab_switch_force_cancel = false;
            self.resume_workspace_after_colab = false;
            self.colab_session_check_started = None;
            if prev_choice == Some(Choice::LocalLlm) && self.local_llm.busy_pulling {
                self.local_llm.cancel_pull();
            }
            if prev_choice == Some(Choice::Colab) && self.colab.is_starting() {
                self.colab.cancel_start();
            }
            if self.choice == Some(Choice::Acp) && self.acp_brain_agents.is_none() {
                self.acp_brain_agents =
                    Some(ai_personas::provider::acp::list_installed_acp_brain_agents());
            }
            ui.ctx().request_repaint();
        }
        ui.add_space(5.0_f32);
        design::divider_h(ui);
        ui.add_space(5.0_f32);

        match self.choice {
            None => {
                let summary = match workspace_route {
                    WorkspaceRouteKind::Uniform(AccessMode::Acp) => {
                        "This workspace currently uses an ACP Harness. Select a provider above if you want to switch the ensemble to another route."
                            .to_owned()
                    }
                    WorkspaceRouteKind::Uniform(mode) => format!(
                        "This workspace currently uses {} credentials. Select a provider above if you want to switch the ensemble to another route.",
                        crate::desktop::neural::access_mode_route_badge(mode)
                    ),
                    WorkspaceRouteKind::Mixed => {
                        "Personas in this workspace currently use mixed provider routes. Select a provider above to unify future calls on one route."
                            .to_owned()
                    }
                    _ => "Select a provider above to configure future calls for this ensemble."
                        .to_owned(),
                };
                ui.add(
                    egui::Label::new(
                        RichText::new(summary)
                            .size(theme::SMALL_TEXT)
                            .color(palette.muted),
                    )
                    .wrap(),
                );
            }
            Some(Choice::LocalLlm) => {
                let snapshot_before = (!self.local_llm_edited).then(|| {
                    (
                        self.local_llm.selected_model_id.clone(),
                        self.local_llm.selected_hf_repo.clone(),
                        self.local_llm.selected_hf_file.clone(),
                        self.local_llm.endpoint_base.clone(),
                    )
                });
                // Inline without nested ScrollArea and without duplicate standalone CTA;
                // Settings uses the ONE unified primary CTA pinned in the modal footer.
                let selection_changed = self.local_llm.show(ui, ctx, editable, None, false);
                if let Some(before) = snapshot_before {
                    if selection_changed
                        || before.0 != self.local_llm.selected_model_id
                        || before.1 != self.local_llm.selected_hf_repo
                        || before.2 != self.local_llm.selected_hf_file
                        || before.3 != self.local_llm.endpoint_base
                    {
                        self.local_llm_edited = true;
                    }
                }
                let endpoint_ok = ai_personas::local_llm::normalize_loopback_endpoint_base(
                    self.local_llm.endpoint_base.trim(),
                )
                .is_ok();
                let has_model = !self.local_llm.selected_model_id.trim().is_empty();
                let will_auto_start = !self.local_llm.is_selected_running()
                    && self.local_llm.selected_hf_repo.is_some();
                primary_label = Some(
                    if self.local_llm.busy_pulling {
                        "Pulling & starting…"
                    } else if will_auto_start {
                        "Pull, Start & Use Local LLM"
                    } else {
                        "Save & Use Local LLM"
                    }
                    .to_owned(),
                );
                primary_enabled =
                    ready && has_model && endpoint_ok && !self.local_llm.busy_pulling;
                primary_hover = Some(
                    if will_auto_start {
                        "Pull the selected Hugging Face GGUF (with cancellable live progress), start llama-server on loopback, and connect this workspace."
                    } else {
                        "Save this loopback Local LLM endpoint and model selection for this workspace."
                    }
                    .to_owned(),
                );
                if let Some((sum, tip)) = self.local_llm_selection_summary() {
                    selection_summary = Some(sum);
                    selection_summary_hover = Some(tip);
                }
            }
            Some(Choice::Colab) => {
                let was_stopping = self.colab.is_stopping();
                self.colab.set_defer_lifecycle_actions(run_active);
                let _ = self.colab.show(ui, ctx, editable, None, false);
                self.sync_cached_colab_auth();
                if run_active && self.colab.is_stopping() && !was_stopping {
                    app.request_finish_active_run(ctx);
                }
                if self.colab.is_user_edited() {
                    self.colab_edited = true;
                }
                if let Some((sum, tip)) = self.colab_selection_summary() {
                    selection_summary = Some(sum);
                    selection_summary_hover = Some(tip);
                }
                let endpoint_ok = ai_personas::colab_cli::normalize_colab_endpoint_base(
                    self.colab.endpoint_base(),
                )
                .is_ok();
                let has_model = !self.colab.selected_model_id().is_empty();
                let probing = self.colab_probing();
                if probing && !self.colab.is_starting() && !self.colab.is_stopping() {
                    ui.add_space(6.0_f32);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                        design::inline_calm_spinner(ui, 13.0_f32, palette.teal);
                        ui.label(
                            RichText::new(
                                "Checking Google Colab CLI authentication, active sessions, and loopback bridge…",
                            )
                            .size(theme::SMALL_TEXT)
                            .color(palette.muted),
                        );
                    });
                }
                let running_matches = self.colab.is_selected_running();
                let running_differs =
                    !running_matches && self.colab.running_differs_from_selection();
                let running_hw = self
                    .colab
                    .running_instance_label()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                let target_hw = self
                    .colab
                    .accelerator()
                    .short_label(self.colab.high_mem());
                let same_vm_switch = self.colab_same_vm_diff_model();
                let short_model = self.colab_short_model();
                let cta_model = compact_cta_model_name(&short_model);
                let auth_ok = running_matches || self.colab_effectively_signed_in();
                colab_action_required = self.colab.action_required_summary();
                let action_needed = colab_action_required.is_some() || self.colab.has_error();
                let save_only_unchanged = running_matches
                    && self.colab_active
                    && !self.colab_edited
                    && !any_runtime_paused
                    && self.workspace_colab_model.as_deref().is_some_and(|m| {
                        m.eq_ignore_ascii_case(self.colab.selected_model_id())
                    });
                primary_label = Some(if self.pending_colab_drain_switch {
                    if self.colab_switch_force_cancel {
                        "Cancelling turn & switching…".to_owned()
                    } else if has_active_turns {
                        "Finishing active turn…".to_owned()
                    } else {
                        "Preparing Colab…".to_owned()
                    }
                } else if self.colab.is_cancelling() {
                    "Cancelling Colab…".to_owned()
                } else if self.colab.is_stopping() {
                    "Stopping Colab…".to_owned()
                } else if probing {
                    "Checking Colab…".to_owned()
                } else if run_active {
                    if running_matches {
                        if has_active_turns {
                            "Finish Turn & Save".to_owned()
                        } else {
                            "Save Settings".to_owned()
                        }
                    } else if same_vm_switch {
                        if has_active_turns {
                            "Finish Turn & Switch Model".to_owned()
                        } else if !cta_model.is_empty() {
                            format!("Switch Model to {cta_model}")
                        } else {
                            "Switch Model".to_owned()
                        }
                    } else if running_differs {
                        if has_active_turns {
                            format!("Finish Turn & Switch to {target_hw}")
                        } else {
                            format!("Switch VM to {target_hw} & Resume")
                        }
                    } else if has_active_turns {
                        format!("Finish Turn & Start {target_hw}")
                    } else {
                        format!("Start {target_hw} & Resume")
                    }
                } else if self.colab.is_starting() {
                    if self.colab.is_starting_selected_target() {
                        format!("Use {target_hw}")
                    } else {
                        format!("Switch VM to {target_hw} & Start")
                    }
                } else if running_matches {
                    if save_only_unchanged {
                        "Save Settings".to_owned()
                    } else if let Some(hw) = running_hw.as_deref() {
                        format!("Use Running {hw}")
                    } else {
                        "Save Settings".to_owned()
                    }
                } else if same_vm_switch {
                    if !cta_model.is_empty() {
                        format!("Switch Model to {cta_model}")
                    } else {
                        "Switch Model".to_owned()
                    }
                } else if running_differs {
                    format!("Switch VM to {target_hw} & Start")
                } else {
                    format!("Start {target_hw} & Run")
                });
                let colab_ready = if run_active {
                    !app.busy
                        && self.key_save_rx.is_none()
                        && !self.colab.is_stopping()
                        && !self.colab.is_cancelling()
                } else {
                    ready
                };
                let colab_config_valid = colab_ready
                    && !probing
                    && has_model
                    && endpoint_ok
                    && auth_ok
                    && !action_needed
                    && !self.colab.is_stopping()
                    && !self.colab.is_cancelling();
                primary_enabled = colab_config_valid && !self.pending_colab_drain_switch;
                if run_active
                    && (running_differs || !colab_running)
                    && !self.colab_switch_force_cancel
                    && !self.colab.is_stopping()
                    && !self.colab.is_cancelling()
                    && (has_active_turns || self.pending_colab_drain_switch)
                {
                    secondary_label = Some("Switch Now".to_owned());
                    secondary_enabled = colab_config_valid;
                    secondary_hover =
                        Some("Cancel in-flight turns and switch immediately".to_owned());
                }
                let (cu_rate, cu_live) = if running_matches {
                    self.colab
                        .active_cu_rate()
                        .unwrap_or_else(|| self.colab.selected_cu_rate())
                } else {
                    self.colab.selected_cu_rate()
                };
                let cu_rate_desc = if cu_rate.is_finite() && cu_rate > 0.0 {
                    Some(if cu_live {
                        format!("{cu_rate:.2} CU/hr live")
                    } else {
                        format!("~{cu_rate:.2} CU/hr ref")
                    })
                } else {
                    None
                };
                let mut hover = if run_active {
                    let fast_note = if same_vm_switch {
                        " Reuses the already-running VM & installed runtime for a fast model/engine swap (~35–55s)."
                    } else {
                        ""
                    };
                    let lead = if has_active_turns {
                        if running_differs {
                            "Gracefully finish the in-flight turn, switch Google Colab to"
                        } else if running_matches {
                            "Gracefully finish the in-flight turn, keep Google Colab on"
                        } else {
                            "Gracefully finish the in-flight turn, start Google Colab on"
                        }
                    } else if running_differs {
                        "Switch Google Colab to"
                    } else if running_matches {
                        "Save this workspace onto the running Google Colab"
                    } else {
                        "Start a Google Colab"
                    };
                    match cu_rate_desc.as_deref() {
                        Some(rate) => format!(
                            "{lead} {target_hw} ({rate}) with the selected model, update the workspace, and automatically resume the run.{fast_note}"
                        ),
                        None => format!(
                            "{lead} {target_hw} with the selected model, update the workspace, and automatically resume the run.{fast_note}"
                        ),
                    }
                } else if running_matches {
                    match (running_hw.as_deref(), cu_rate_desc.as_deref()) {
                        (Some(hw), Some(rate)) => format!(
                            "Save this workspace onto the already-running Google Colab {hw} instance ({rate}) with zero downtime — no restart or re-provisioning."
                        ),
                        (Some(hw), None) => format!(
                            "Save this workspace onto the already-running Google Colab {hw} instance with zero downtime — no restart or re-provisioning."
                        ),
                        (None, Some(rate)) => format!(
                            "Save this workspace onto the already-running Google Colab instance ({rate}) with zero downtime — no restart or re-provisioning."
                        ),
                        (None, None) => "Save this workspace onto the already-running Google Colab instance with zero downtime — no restart or re-provisioning."
                            .to_owned(),
                    }
                } else if running_differs {
                    match (running_hw.as_deref(), cu_rate_desc.as_deref()) {
                        (Some(active_hw), Some(rate)) => format!(
                            "Replace the running {active_hw} session by starting a new Google Colab {target_hw} VM ({rate}) with the selected model, then connect this workspace."
                        ),
                        (Some(active_hw), None) => format!(
                            "Replace the running {active_hw} session by starting a new Google Colab {target_hw} VM with the selected model, then connect this workspace."
                        ),
                        (None, Some(rate)) => format!(
                            "Switch from the running Colab instance to a new Google Colab {target_hw} VM ({rate}) with the selected model, then connect this workspace."
                        ),
                        (None, None) => format!(
                            "Switch from the running Colab instance to a new Google Colab {target_hw} VM with the selected model, then connect this workspace."
                        ),
                    }
                } else {
                    match cu_rate_desc.as_deref() {
                        Some(rate) => format!(
                            "Start a new Google Colab {target_hw} VM ({rate}), boot the inference server over a loopback bridge, and connect this workspace."
                        ),
                        None => format!(
                            "Start a new Google Colab {target_hw} VM, boot the inference server over a loopback bridge, and connect this workspace."
                        ),
                    }
                };
                if let Some(fb) = self.colab.active_fallback_summary() {
                    hover.push(' ');
                    hover.push_str(&fb);
                    if !fb.ends_with('.') {
                        hover.push('.');
                    }
                }
                if !self.colab.auto_stop_on_exit() {
                    match cu_rate_desc.as_deref() {
                        Some(rate) => hover.push_str(&format!(
                            " Warning: Stays on at exit — Colab VM stays running & burning compute units ({rate}) after Studio exits (exit auto-stop is off, separate from Colab's remote idle timeout)."
                        )),
                        None => hover.push_str(
                            " Warning: Stays on at exit — Colab VM stays running & burning compute units after Studio exits (exit auto-stop is off, separate from Colab's remote idle timeout).",
                        ),
                    }
                }
                primary_hover = Some(hover);
                primary_disabled_hover = if self.pending_colab_drain_switch {
                    Some("Finishing the active turn before switching Google Colab…".to_owned())
                } else if self.colab.is_cancelling() {
                    Some("Cancelling Google Colab startup…".to_owned())
                } else if self.colab.is_stopping() {
                    Some("Google Colab VM release is still in progress.".to_owned())
                } else if probing {
                    Some(
                        "Checking Google Colab CLI authentication and loopback bridge status…"
                            .to_owned(),
                    )
                } else if let Some(action) = colab_action_required.as_ref() {
                    Some(action.clone())
                } else if self.colab.has_error() {
                    Some("Resolve the Google Colab error above before connecting.".to_owned())
                } else if !auth_ok && self.colab.is_probing() {
                    Some(
                        "Checking Google Colab CLI authentication before starting a new runtime…"
                            .to_owned(),
                    )
                } else if !auth_ok {
                    Some(
                        "Complete Google Colab setup above before provisioning or connecting a Colab runtime."
                            .to_owned(),
                    )
                } else if !has_model {
                    Some(
                        "Select or enter a Google Colab model above before connecting."
                            .to_owned(),
                    )
                } else if !endpoint_ok {
                    Some("Enter a valid loopback Google Colab endpoint URL above.".to_owned())
                } else if !ready && !app.busy {
                    Some("Waiting for current workspace action to complete...".to_owned())
                } else {
                    None
                };
            }
            Some(Choice::OpenRouter) => {
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Paste an OpenRouter API key (saved privately with 0600 permissions outside the workspace) or select a private key file.",
                        )
                        .size(theme::SMALL_TEXT)
                        .color(palette.muted),
                    )
                    .wrap(),
                );
                ui.add_space(8.0_f32);
                let key_lbl = form_label(ui, "OpenRouter API key (optional paste)");
                ui.add_enabled(
                    editable,
                    egui::TextEdit::singleline(&mut self.openrouter_key_input)
                        .password(true)
                        .hint_text(
                            RichText::new("sk-or-v1-…")
                                .color(super::placeholder_color(palette.dark)),
                        )
                        .desired_width(f32::INFINITY),
                )
                .labelled_by(key_lbl.id);
                ui.add_space(8.0_f32);
                Self::show_key_file_row(
                    ui,
                    ctx,
                    palette,
                    editable,
                    self.key_file_rx.is_some(),
                    "Private key file",
                    "~/.local/state/ai-personas/keys/openrouter.key",
                    SettingsFilePick::OpenRouterKey,
                    "Choose OpenRouter key file",
                    false,
                    &mut self.openrouter_key_file,
                    &mut self.openrouter_key_file_edited,
                    &mut self.file_picker,
                );
                let transition_ok = if any_non_openrouter {
                    let banner = format!(
                        "This workspace currently uses {current_source_label}. Switching to OpenRouter will update all personas to the OpenRouter model slug and effort below."
                    );
                    Self::show_cloud_transition_fields(
                        ui,
                        palette,
                        editable,
                        &banner,
                        &mut self.openrouter_switch_model,
                        "e.g. openai/gpt-4o-mini",
                        true,
                        &mut self.openrouter_switch_effort,
                        &["default", "low", "medium", "high"],
                        false,
                        &mut self.switch_fields_edited,
                    )
                } else {
                    true
                };
                let has_input = !self.openrouter_key_input.trim().is_empty()
                    || !self.openrouter_key_file.trim().is_empty();
                primary_label = Some("Use OpenRouter".to_owned());
                primary_enabled = ready && has_input && transition_ok;
                primary_hover = Some(
                    if any_non_openrouter {
                        "Save this OpenRouter connection and update personas to the selected OpenRouter model and effort."
                    } else {
                        "Save this OpenRouter connection for the ensemble. Each persona keeps its model and effort."
                    }
                    .to_owned(),
                );
            }
            Some(Choice::Platform) => {
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Paste an OpenAI API key (saved privately with 0600 permissions outside the workspace) or select a private key file.",
                        )
                        .size(theme::SMALL_TEXT)
                        .color(palette.muted),
                    )
                    .wrap(),
                );
                ui.add_space(8.0_f32);
                let key_lbl = form_label(ui, "OpenAI API key (optional paste)");
                ui.add_enabled(
                    editable,
                    egui::TextEdit::singleline(&mut self.platform_key_input)
                        .password(true)
                        .hint_text(
                            RichText::new("sk-…").color(super::placeholder_color(palette.dark)),
                        )
                        .desired_width(f32::INFINITY),
                )
                .labelled_by(key_lbl.id);
                ui.add_space(8.0_f32);
                Self::show_key_file_row(
                    ui,
                    ctx,
                    palette,
                    editable,
                    self.key_file_rx.is_some(),
                    "Private key file",
                    "~/.local/state/ai-personas/keys/openai.key",
                    SettingsFilePick::PlatformKey,
                    "Choose OpenAI key file",
                    false,
                    &mut self.key_file,
                    &mut self.key_file_edited,
                    &mut self.file_picker,
                );
                let transition_ok = if any_non_openai {
                    let banner = format!(
                        "This workspace currently uses {current_source_label}. Switching to OpenAI API key will update all personas to the OpenAI model and reasoning effort below."
                    );
                    Self::show_cloud_transition_fields(
                        ui,
                        palette,
                        editable,
                        &banner,
                        &mut self.platform_switch_model,
                        "e.g. gpt-5.4",
                        true,
                        &mut self.platform_switch_effort,
                        &["low", "medium", "high", "xhigh"],
                        false,
                        &mut self.switch_fields_edited,
                    )
                } else {
                    true
                };
                let has_input = !self.platform_key_input.trim().is_empty()
                    || !self.key_file.trim().is_empty();
                primary_label = Some("Use OpenAI API key".to_owned());
                primary_enabled = ready && has_input && transition_ok;
                primary_hover = Some(
                    if any_non_openai {
                        "Save this OpenAI API key connection and update personas to the selected OpenAI model and reasoning effort."
                    } else {
                        "Save this connection for the ensemble. Each persona keeps its model and effort."
                    }
                    .to_owned(),
                );
            }
            Some(Choice::Anthropic) => {
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Connect directly to Anthropic's Messages API. Paste an API key (saved privately with 0600 permissions outside the workspace) or select a private key file.",
                        )
                        .size(theme::SMALL_TEXT)
                        .color(palette.muted),
                    )
                    .wrap(),
                );
                ui.add_space(8.0_f32);
                let key_lbl = form_label(ui, "Anthropic API key (optional paste)");
                ui.add_enabled(
                    editable,
                    egui::TextEdit::singleline(&mut self.anthropic_key_input)
                        .password(true)
                        .hint_text(
                            RichText::new("sk-ant-…")
                                .color(super::placeholder_color(palette.dark)),
                        )
                        .desired_width(f32::INFINITY),
                )
                .labelled_by(key_lbl.id);
                ui.add_space(8.0_f32);
                Self::show_key_file_row(
                    ui,
                    ctx,
                    palette,
                    editable,
                    self.key_file_rx.is_some(),
                    "Private key file",
                    "~/.local/state/ai-personas/keys/anthropic.key",
                    SettingsFilePick::AnthropicKey,
                    "Choose Anthropic key file",
                    false,
                    &mut self.anthropic_key_file,
                    &mut self.anthropic_key_file_edited,
                    &mut self.file_picker,
                );
                ui.add_space(8.0_f32);
                let model_ok = Self::show_direct_model_fields(
                    ui,
                    palette,
                    editable,
                    "Anthropic model",
                    "e.g. claude-sonnet-4-5",
                    &[
                        "claude-sonnet-4-5",
                        "claude-opus-4-6",
                        "claude-sonnet-4-6",
                        "claude-haiku-4-5",
                    ],
                    true,
                    &mut self.anthropic_model,
                    &mut self.anthropic_effort,
                    &["default", "low", "medium", "high"],
                    &mut self.anthropic_model_edited,
                );
                let has_input = !self.anthropic_key_input.trim().is_empty()
                    || !self.anthropic_key_file.trim().is_empty();
                primary_label = Some("Use Anthropic".to_owned());
                primary_enabled = ready && has_input && model_ok;
                primary_hover = Some(
                    "Connect this workspace to Anthropic's Messages API with the selected Claude model and reasoning effort."
                        .to_owned(),
                );
                primary_disabled_hover = if !has_input {
                    Some("Paste an Anthropic API key or choose a private key file above.".to_owned())
                } else if !model_ok {
                    Some("Enter a valid Anthropic model ID and reasoning effort above.".to_owned())
                } else {
                    None
                };
            }
            Some(Choice::Gemini) => {
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Connect directly to Google's Gemini API (AI Studio). Paste an API key (saved privately with 0600 permissions outside the workspace) or select a private key file.",
                        )
                        .size(theme::SMALL_TEXT)
                        .color(palette.muted),
                    )
                    .wrap(),
                );
                ui.add_space(8.0_f32);
                let key_lbl = form_label(ui, "Gemini API key (optional paste)");
                ui.add_enabled(
                    editable,
                    egui::TextEdit::singleline(&mut self.gemini_key_input)
                        .password(true)
                        .hint_text(
                            RichText::new("AIza…").color(super::placeholder_color(palette.dark)),
                        )
                        .desired_width(f32::INFINITY),
                )
                .labelled_by(key_lbl.id);
                ui.add_space(8.0_f32);
                Self::show_key_file_row(
                    ui,
                    ctx,
                    palette,
                    editable,
                    self.key_file_rx.is_some(),
                    "Private key file",
                    "~/.local/state/ai-personas/keys/gemini.key",
                    SettingsFilePick::GeminiKey,
                    "Choose Gemini API key file",
                    false,
                    &mut self.gemini_key_file,
                    &mut self.gemini_key_file_edited,
                    &mut self.file_picker,
                );
                ui.add_space(8.0_f32);
                let model_ok = Self::show_direct_model_fields(
                    ui,
                    palette,
                    editable,
                    "Gemini model",
                    "e.g. gemini-2.5-flash",
                    &[
                        "gemini-2.5-flash",
                        "gemini-2.5-pro",
                        "gemini-2.5-flash-lite",
                        "gemini-2.0-flash",
                    ],
                    true,
                    &mut self.gemini_model,
                    &mut self.gemini_effort,
                    &["default", "low", "medium", "high"],
                    &mut self.gemini_model_edited,
                );
                let has_input = !self.gemini_key_input.trim().is_empty()
                    || !self.gemini_key_file.trim().is_empty();
                primary_label = Some("Use Gemini API".to_owned());
                primary_enabled = ready && has_input && model_ok;
                primary_hover = Some(
                    "Connect this workspace to Google's Gemini API with the selected Gemini model and reasoning effort."
                        .to_owned(),
                );
                primary_disabled_hover = if !has_input {
                    Some("Paste a Gemini API key or choose a private key file above.".to_owned())
                } else if !model_ok {
                    Some("Enter a valid Gemini model ID and reasoning effort above.".to_owned())
                } else {
                    None
                };
            }
            Some(Choice::Remote) => {
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Connect to any OpenAI-compatible remote API or self-hosted server (DeepSeek, Groq, Together, vLLM, SGLang, or SSH loopback tunnel). HTTPS is required for remote hosts; API key is optional.",
                        )
                        .size(theme::SMALL_TEXT)
                        .color(palette.muted),
                    )
                    .wrap(),
                );
                ui.add_space(8.0_f32);
                let ep_lbl = form_label(ui, "Endpoint Base URL");
                if ui
                    .add_enabled(
                        editable,
                        egui::TextEdit::singleline(&mut self.remote_endpoint)
                            .hint_text(
                                RichText::new(
                                    "https://api.deepseek.com/v1  or  http://127.0.0.1:8000/v1",
                                )
                                .color(super::placeholder_color(palette.dark)),
                            )
                            .desired_width(f32::INFINITY),
                    )
                    .labelled_by(ep_lbl.id)
                    .changed()
                {
                    self.remote_endpoint_edited = true;
                }
                ui.add_space(4.0_f32);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(4.0_f32, 4.0_f32);
                    ui.label(
                        RichText::new("Presets:")
                            .size(12.0_f32)
                            .color(palette.muted_subtle()),
                    );
                    for (name, url, default_model) in [
                        ("DeepSeek", "https://api.deepseek.com/v1", "deepseek-chat"),
                        (
                            "Groq",
                            "https://api.groq.com/openai/v1",
                            "llama-3.3-70b-versatile",
                        ),
                        ("Together", "https://api.together.xyz/v1", ""),
                        ("SSH / Loopback", "http://127.0.0.1:8000/v1", ""),
                    ] {
                        let active = self.remote_endpoint.trim().trim_end_matches('/') == url;
                        if ui
                            .add_enabled(editable, egui::Button::selectable(active, name))
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(url)
                            .clicked()
                        {
                            self.remote_endpoint = url.to_owned();
                            self.remote_endpoint_edited = true;
                            if self.remote_model.trim().is_empty() && !default_model.is_empty() {
                                self.remote_model = default_model.to_owned();
                                self.remote_model_edited = true;
                            }
                            ui.ctx().request_repaint();
                        }
                    }
                });
                let endpoint_check =
                    ai_personas::provider::capability_probe::normalize_remote_endpoint_base(
                        self.remote_endpoint.trim(),
                    );
                if !self.remote_endpoint.trim().is_empty() {
                    if let Err(ref err) = endpoint_check {
                        ui.add_space(3.0_f32);
                        ui.label(
                            RichText::new(err.as_str())
                                .size(12.0_f32)
                                .color(palette.ink_on(theme::CORAL, palette.panel)),
                        );
                    }
                }
                ui.add_space(8.0_f32);
                let model_ok = Self::show_direct_model_fields(
                    ui,
                    palette,
                    editable,
                    "Model ID",
                    "e.g. deepseek-chat, llama-3.3-70b-versatile, Qwen/Qwen3-32B",
                    &[],
                    false,
                    &mut self.remote_model,
                    &mut self.remote_effort,
                    &["default", "low", "medium", "high"],
                    &mut self.remote_model_edited,
                );
                ui.add_space(8.0_f32);
                let key_lbl = form_label(
                    ui,
                    "API key (optional paste — leave blank for keyless / SSH tunnels)",
                );
                ui.add_enabled(
                    editable,
                    egui::TextEdit::singleline(&mut self.remote_key_input)
                        .password(true)
                        .hint_text(
                            RichText::new("Optional bearer token (saved privately with 0600)")
                                .color(super::placeholder_color(palette.dark)),
                        )
                        .desired_width(f32::INFINITY),
                )
                .labelled_by(key_lbl.id);
                ui.add_space(6.0_f32);
                Self::show_key_file_row(
                    ui,
                    ctx,
                    palette,
                    editable,
                    self.key_file_rx.is_some(),
                    "Private key file (optional)",
                    "Leave blank for keyless endpoint",
                    SettingsFilePick::RemoteKey,
                    "Choose remote endpoint key file",
                    true,
                    &mut self.remote_key_file,
                    &mut self.remote_key_file_edited,
                    &mut self.file_picker,
                );
                let endpoint_ok = endpoint_check.is_ok();
                primary_label = Some("Use Custom / Remote".to_owned());
                primary_enabled = ready && endpoint_ok && model_ok;
                primary_hover = Some(
                    "Connect this workspace to the OpenAI-compatible remote endpoint and update personas to the selected model."
                        .to_owned(),
                );
                primary_disabled_hover = if let Err(err) = endpoint_check {
                    Some(err)
                } else if !model_ok {
                    Some("Enter a valid remote model ID and reasoning effort above.".to_owned())
                } else {
                    None
                };
            }
            Some(Choice::Acp) => {
                let agents = self
                    .acp_brain_agents
                    .get_or_insert_with(
                        ai_personas::provider::acp::list_installed_acp_brain_agents,
                    )
                    .clone();
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Run persona character forming and active turns directly over an installed stdio ACP CLI harness (opencode, antigravity, gemini_cli, claude, codex) in strict toolless JSON mode — preserves private compasses and history.",
                        )
                        .size(theme::SMALL_TEXT)
                        .color(palette.muted),
                    )
                    .wrap(),
                );
                ui.add_space(8.0_f32);
                ui.horizontal(|ui| {
                    let _ = form_label(ui, "ACP Harness");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled_ui(editable, |ui| theme::ghost_btn(ui, "Rescan"))
                            .inner
                            .on_hover_text("Re-scan PATH for installed stdio ACP CLI harnesses")
                            .clicked()
                        {
                            self.acp_brain_agents = Some(
                                ai_personas::provider::acp::list_installed_acp_brain_agents(),
                            );
                            ui.ctx().request_repaint();
                        }
                    });
                });
                ui.add_space(4.0_f32);
                let is_auto = self.acp_agent.trim().is_empty()
                    || self.acp_agent.trim().eq_ignore_ascii_case("auto");
                if agents.is_empty() {
                    modal_notice(
                        ui,
                        palette.amber,
                        "No installed stdio ACP CLI harness found in PATH (supported: opencode, antigravity, gemini_cli, claude-agent-acp, codex-acp). Install one or choose another provider above.",
                    );
                } else {
                    let auto_target = agents
                        .first()
                        .map(|a| a.display_name.as_str())
                        .unwrap_or("first installed");
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(4.0_f32, 4.0_f32);
                        if ui
                            .add_enabled(
                                editable,
                                egui::Button::selectable(is_auto, format!("Auto ({auto_target})")),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(format!(
                                "Automatically selects the highest-priority installed StdioAcp harness ({auto_target}) with multi-harness fallback."
                            ))
                            .clicked()
                        {
                            self.acp_agent = "auto".into();
                            self.acp_edited = true;
                            ui.ctx().request_repaint();
                        }
                        for agent in &agents {
                            let active = !is_auto
                                && self.acp_agent.trim().eq_ignore_ascii_case(&agent.id);
                            let tip = match agent.resolved_path.as_ref() {
                                Some(path) => format!(
                                    "{} ({}) · {}",
                                    agent.display_name,
                                    agent.id,
                                    path.display()
                                ),
                                None => format!("{} ({})", agent.display_name, agent.id),
                            };
                            if ui
                                .add_enabled(
                                    editable,
                                    egui::Button::selectable(
                                        active,
                                        format!("{} ({})", agent.display_name, agent.id),
                                    ),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(tip)
                                .clicked()
                            {
                                self.acp_agent = agent.id.clone();
                                self.acp_edited = true;
                                ui.ctx().request_repaint();
                            }
                        }
                    });
                }
                ui.add_space(8.0_f32);
                let model_lbl = form_label(ui, "Model override (optional)");
                if ui
                    .add_enabled(
                        editable,
                        egui::TextEdit::singleline(&mut self.acp_model)
                            .hint_text(
                                RichText::new("auto (use harness default model)")
                                    .color(super::placeholder_color(palette.dark)),
                            )
                            .desired_width(f32::INFINITY),
                    )
                    .labelled_by(model_lbl.id)
                    .changed()
                {
                    self.acp_edited = true;
                }
                let model_trimmed = self.acp_model.trim();
                let model_ok = model_trimmed.is_empty() || valid_identifier(model_trimmed);
                if !model_ok {
                    ui.add_space(3.0_f32);
                    ui.label(
                        RichText::new("Model ID cannot contain spaces or control characters.")
                            .size(12.0_f32)
                            .color(palette.ink_on(theme::CORAL, palette.panel)),
                    );
                }
                let agent_ok = !agents.is_empty()
                    && (is_auto
                        || agents
                            .iter()
                            .any(|a| a.id.eq_ignore_ascii_case(self.acp_agent.trim())));
                primary_label = Some("Use ACP Harness".to_owned());
                primary_enabled = ready && agent_ok && model_ok;
                primary_hover = Some(
                    "Switch this workspace to the selected stdio ACP harness for character forming and active persona turns."
                        .to_owned(),
                );
                primary_disabled_hover = if agents.is_empty() {
                    Some("No installed stdio ACP CLI harness detected in PATH.".to_owned())
                } else if !agent_ok {
                    Some("Select Auto or an installed ACP harness above.".to_owned())
                } else if !model_ok {
                    Some("Enter a valid ACP model ID without spaces, or leave blank for auto.".to_owned())
                } else {
                    None
                };
            }
            Some(Choice::Codex) => {
                ui.add(
                    egui::Label::new(
                        RichText::new("Use your signed-in Codex account for authentication.")
                            .size(theme::SMALL_TEXT)
                            .color(palette.muted),
                    )
                    .wrap(),
                );
                ui.add_space(6.0_f32);
                let c = &mut self.codex;
                ui.collapsing("Codex account location", |ui| {
                    for (label, path) in [
                        ("Executable", &mut c.executable),
                        ("Account home", &mut c.host_home),
                        ("Codex home", &mut c.codex_home),
                    ] {
                        let lbl = ui.label(design::medium(label, 12.5_f32).color(palette.muted));
                        ui.add_enabled(
                            editable,
                            egui::TextEdit::singleline(path).desired_width(f32::INFINITY),
                        )
                        .labelled_by(lbl.id);
                    }
                });
                let needs_codex_transition = any_non_openai || any_default_effort;
                let transition_ok = if needs_codex_transition {
                    let banner = if any_non_openai {
                        format!(
                            "This workspace currently uses {current_source_label}. Codex login requires an OpenAI cloud model and explicit reasoning effort (low, medium, high, or xhigh). Switching will update all personas below."
                        )
                    } else {
                        "One or more personas currently use 'default' reasoning effort, which Codex login does not accept. Switching will update their reasoning effort (and optional model) below."
                            .to_owned()
                    };
                    Self::show_cloud_transition_fields(
                        ui,
                        palette,
                        editable,
                        &banner,
                        &mut self.codex_switch_model,
                        "e.g. gpt-5.4",
                        any_non_openai,
                        &mut self.codex_switch_effort,
                        &["low", "medium", "high", "xhigh"],
                        true,
                        &mut self.switch_fields_edited,
                    )
                } else {
                    true
                };
                let complete = [
                    &self.codex.executable,
                    &self.codex.host_home,
                    &self.codex.codex_home,
                ]
                .iter()
                .all(|s| !s.trim().is_empty());
                primary_label = Some("Use Codex login".to_owned());
                primary_enabled = ready && complete && transition_ok;
                primary_hover = Some(
                    if needs_codex_transition {
                        "Save this Codex connection and update personas to the selected cloud model and reasoning effort."
                    } else {
                        "Save this connection for the ensemble. Each persona keeps its model and effort."
                    }
                    .to_owned(),
                );
            }
        }

        ui.add_space(12.0_f32);
        design::divider_h(ui);
        ui.add_space(10.0_f32);

        if app.fabric.entitlements.is_none()
            && !app.fabric.probing
            && app.fabric.last_error.is_none()
        {
            app.fabric.refresh_async();
            ctx.request_repaint();
        }
        if app.fabric.poll() {
            ctx.request_repaint();
        }

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0_f32;
            design::quiet_section_label(ui, "Delegated Workcells & ACP Agents");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let refresh_lbl = if app.fabric.probing {
                    "Probing…"
                } else {
                    "Refresh"
                };
                if ui
                    .add_enabled_ui(!app.fabric.probing, |ui| theme::ghost_btn(ui, refresh_lbl))
                    .inner
                    .clicked()
                {
                    app.fabric.refresh_async();
                    ctx.request_repaint();
                }
            });
        });
        ui.add_space(4.0_f32);
        ui.add(
            egui::Label::new(
                RichText::new(
                    "Enable or disable individual local ACP agents and delegated workcells available to personas for specialist runs.",
                )
                .size(theme::SMALL_TEXT)
                .color(palette.muted),
            )
            .wrap(),
        );
        ui.add_space(6.0_f32);
        crate::desktop::fabric::render_chrome_acp_bridge_strip(ui, &palette, &mut app.fabric);
        ui.add_space(8.0_f32);
        crate::desktop::fabric::render_acp_agents_section(ui, &palette, &mut app.fabric, false);

        SettingsBodyOutcome {
            immediate_command: async_cmd,
            start_workspace: false,
            primary_label,
            primary_enabled,
            primary_hover,
            primary_disabled_hover,
            secondary_label,
            secondary_enabled,
            secondary_hover,
            selection_summary,
            selection_summary_hover,
            colab_action_required,
            backup_path,
        }
    }

    fn show_persona_models_tab(
        &mut self,
        ui: &mut Ui,
        app: &mut App,
        async_cmd: Option<Command>,
        backup_path: Option<std::path::PathBuf>,
    ) -> SettingsBodyOutcome {
        let palette = theme::palette(ui);
        let running = app.running
            || matches!(
                app.runner_observation,
                ai_personas::neural::live::RunnerObservation::Observed { .. }
            );
        if running {
            modal_notice(
                ui,
                palette.amber,
                "A workspace run is currently active. Finish the run before editing persona model assignments.",
            );
            ui.add_space(6.0_f32);
            app.finish_run_button(ui);
            ui.add_space(8.0_f32);
            design::divider_h(ui);
            ui.add_space(8.0_f32);
        }

        let colab_busy_transition = self.colab.is_starting()
            || self.colab.is_stopping()
            || self.pending_colab_drain_switch;
        let ready = !running
            && app.can_start_run()
            && self.key_save_rx.is_none()
            && !colab_busy_transition;
        let editable =
            !running && !app.busy && self.key_save_rx.is_none() && !colab_busy_transition;

        if let Some(err) = &self.local_error {
            modal_notice(ui, theme::CORAL, err);
            ui.add_space(6.0_f32);
        }

        let personas_len = app.records("personas").len();
        if personas_len > 0 && self.persona_count_pill.0 != personas_len {
            self.persona_count_pill = (
                personas_len,
                counted(personas_len as u64, "persona", "personas"),
            );
        }
        let count_pill = (personas_len > 0).then_some(self.persona_count_pill.1.as_str());
        let wf = (!app.work.is_empty()).then_some(app.work.as_str());
        let personas = app.records("personas");

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 7.0_f32;
            design::quiet_section_label(ui, "Current ensemble");
            if let Some(pill) = count_pill {
                modal_pill(ui, pill, TEAL);
            }
        });
        ui.add_space(6.0_f32);

        if personas.is_empty() {
            ui.label(
                RichText::new("No personas configured yet.")
                    .size(theme::SMALL_TEXT)
                    .color(palette.muted),
            );
            return SettingsBodyOutcome {
                immediate_command: async_cmd,
                start_workspace: false,
                primary_label: None,
                primary_enabled: false,
                primary_hover: None,
                primary_disabled_hover: None,
                secondary_label: None,
                secondary_enabled: false,
                secondary_hover: None,
                selection_summary: None,
                selection_summary_hover: None,
                colab_action_required: None,
                backup_path,
            };
        }

        let live_colab = self
            .colab
            .live_state()
            .filter(|s| s.status.eq_ignore_ascii_case("running") && !s.model_id.trim().is_empty())
            .cloned();
        let effective_persona_model = |settings: &Value| -> (String, Option<String>) {
            let stored = s(settings, "model").trim();
            if parse_access_mode(&settings["mode"]) == Some(AccessMode::ColabCli) {
                if let Some(live) = live_colab.as_ref() {
                    let ep = s(settings, "endpoint_url");
                    let ep_ok = ep.is_empty()
                        || ai_personas::colab_cli::endpoint_matches_managed(live, ep);
                    let live_model = live.model_id.trim();
                    let fell_back = live.requested_accelerator.is_some_and(|ra| {
                        ra != live.accelerator
                            || (ra.supports_high_mem()
                                && live.requested_high_mem.unwrap_or(live.high_mem)
                                    != live.high_mem)
                    }) || live
                        .fallback_note
                        .as_deref()
                        .is_some_and(|n| !n.trim().is_empty())
                        || live
                            .requested_model_id
                            .as_deref()
                            .map(str::trim)
                            .is_some_and(|rm| rm.eq_ignore_ascii_case(stored));
                    if ep_ok && fell_back && !stored.eq_ignore_ascii_case(live_model) {
                        return (
                            live_model.to_owned(),
                            Some(format!(
                                "Active Colab runtime model on {} (fell back from {stored})",
                                live.accelerator.short_label(live.high_mem)
                            )),
                        );
                    }
                }
            }
            (stored.to_owned(), None)
        };

        if self.edit_persona_id.is_empty() {
            if let Some(first) = personas.first() {
                let (eff_model, _) = effective_persona_model(&first["body"]["provider"]);
                self.edit_persona_id = s(&first["body"], "id").to_owned();
                self.edit_model = eff_model;
                self.edit_effort = s(&first["body"]["provider"], "effort").to_owned();
            }
        }

        let dark = ui.visuals().dark_mode;
        for (idx, person) in personas.iter().enumerate() {
            if idx > 0 {
                design::divider_h(ui);
            }
            let p = &person["body"];
            let id = s(p, "id");
            let label = s(p, "label");
            let settings = &p["provider"];
            let (model, fallback_tip) = effective_persona_model(settings);
            let effort = s(settings, "effort");
            let acp_route_owned;
            let route = if parse_access_mode(&settings["mode"]) == Some(AccessMode::Acp) {
                let ag = s(settings, "acp_agent").trim();
                if ag.is_empty() || ag.eq_ignore_ascii_case("auto") {
                    "ACP Harness"
                } else {
                    acp_route_owned = format!("ACP · {ag}");
                    acp_route_owned.as_str()
                }
            } else {
                provider_route_label(settings).unwrap_or("Configured provider")
            };
            let hue = persona_color(id);
            let selected = self.edit_persona_id == id;
            let row_fill = if selected {
                palette
                    .panel
                    .lerp_to_gamma(hue, if dark { 0.12_f32 } else { 0.08_f32 })
            } else {
                Color32::TRANSPARENT
            };
            let ink = palette.ink_on(hue, if selected { row_fill } else { palette.panel });

            ui.push_id(("settings-ensemble-row", id), |ui| {
                let mut frame = egui::Frame::new()
                    .fill(row_fill)
                    .corner_radius(6)
                    .inner_margin(egui::Margin::symmetric(8, 6))
                    .begin(ui);
                {
                    let ui = &mut frame.content_ui;
                    ui.set_min_width(ui.available_width());
                    ui.style_mut().interaction.selectable_labels = false;
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0_f32;
                        let name_col_w = 136.0_f32.min((ui.available_width() * 0.32_f32).max(96.0_f32));
                        ui.allocate_ui_with_layout(
                            egui::vec2(name_col_w, 24.0_f32),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 7.0_f32;
                                let (mark, _) = ui.allocate_exact_size(
                                    egui::Vec2::splat(22.0_f32),
                                    egui::Sense::hover(),
                                );
                                app.paint_persona_sigil(ui, mark, id, wf);
                                ui.add(
                                    egui::Label::new(design::semibold(label, 13.5_f32).color(ink))
                                        .truncate(),
                                );
                            },
                        );
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(7.0_f32, 4.0_f32);
                            if !model.is_empty() {
                                modal_pill(ui, &model, TEAL);
                            }
                            if !effort.is_empty()
                                && (effort != "default"
                                    || !matches!(
                                        parse_access_mode(&settings["mode"]),
                                        Some(
                                            AccessMode::LocalLlm
                                                | AccessMode::ColabCli
                                                | AccessMode::Acp
                                        )
                                    ))
                            {
                                modal_pill(ui, effort, palette.amber);
                            }
                            ui.label(
                                RichText::new(route)
                                    .size(12.0_f32)
                                    .color(palette.muted_subtle()),
                            );
                        });
                    });
                }
                let row_resp = frame.allocate_space(ui);
                let hover_msg = fallback_tip
                    .as_deref()
                    .unwrap_or("Click to edit this persona's model and reasoning effort");
                let click = ui
                    .interact(
                        row_resp.rect,
                        ui.id().with("select-persona"),
                        egui::Sense::click(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(hover_msg);
                if click.hovered() && !selected {
                    frame.frame.fill = palette.hover;
                }
                frame.paint(ui);
                if click.clicked() {
                    self.edit_persona_id = id.to_owned();
                    self.edit_model = model.clone();
                    self.edit_effort = effort.to_owned();
                    ui.ctx().request_repaint();
                }
            });
        }

        ui.add_space(10.0_f32);
        design::divider_h(ui);
        ui.add_space(10.0_f32);

        design::quiet_section_label(ui, "Edit model assignment");
        ui.add_space(6.0_f32);
        match detect_workspace_route(personas) {
            WorkspaceRouteKind::Uniform(AccessMode::LocalLlm) => {
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Local LLM workspaces typically share the model configured on the Connection tab. You can still override an individual persona's model slug below.",
                        )
                        .size(12.0_f32)
                        .color(palette.muted_subtle()),
                    )
                    .wrap(),
                );
                ui.add_space(6.0_f32);
            }
            WorkspaceRouteKind::Uniform(AccessMode::ColabCli) => {
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Google Colab workspaces typically share the model configured on the Connection tab. You can still override an individual persona's model ID below.",
                        )
                        .size(12.0_f32)
                        .color(palette.muted_subtle()),
                    )
                    .wrap(),
                );
                ui.add_space(6.0_f32);
            }
            WorkspaceRouteKind::Uniform(AccessMode::Acp) => {
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "ACP Harness workspaces route turns through the configured stdio ACP CLI agent. Leave the model as \"auto\" or specify a harness-supported model ID below.",
                        )
                        .size(12.0_f32)
                        .color(palette.muted_subtle()),
                    )
                    .wrap(),
                );
                ui.add_space(6.0_f32);
            }
            _ => {}
        }

        let body_font = egui::TextStyle::Body.resolve(ui.style());
        let btn_font = egui::TextStyle::Button.resolve(ui.style());
        let (body_row_h, btn_row_h) =
            ui.fonts_mut(|f| (f.row_height(&body_font), f.row_height(&btn_font)));
        let orig_pad_y = ui.spacing().button_padding.y;
        let combo_inner_h = btn_row_h.max(ui.spacing().icon_width);
        let row_h = ui
            .spacing()
            .interact_size
            .y
            .max(body_row_h + 4.0_f32)
            .max(combo_inner_h + orig_pad_y * 2.0_f32);
        let combo_pad_y = ((row_h - combo_inner_h) * 0.5_f32).max(orig_pad_y);
        let selected_person = personas
            .iter()
            .find(|p| s(&p["body"], "id") == self.edit_persona_id);
        let selected_label = selected_person
            .map(|p| s(&p["body"], "label"))
            .unwrap_or(self.edit_persona_id.as_str())
            .to_owned();
        let (cur_model, cur_effort) = selected_person
            .map(|p| {
                let (m, _) = effective_persona_model(&p["body"]["provider"]);
                (m, s(&p["body"]["provider"], "effort").to_owned())
            })
            .unwrap_or_default();

        let is_colab_choice = self.choice == Some(Choice::Colab);
        let colab_models = if is_colab_choice {
            self.colab.selectable_models()
        } else {
            Vec::new()
        };
        let wide_fields = ui.available_width() >= 480.0_f32;

        // Row 1: Persona (labeled) + Full-width Model ID (labeled, unclipped!) + inline Colab presets
        if wide_fields {
            let gap = 12.0_f32;
            let persona_w = 180.0_f32;
            let model_w = (ui.available_width() - persona_w - gap).max(200.0_f32);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                ui.vertical(|ui| {
                    ui.set_width(persona_w);
                    let persona_lbl = form_label(ui, "Persona");
                    ui.add_space(4.0_f32);
                    ui.add_enabled_ui(editable, |ui| {
                        ui.scope(|ui| {
                            ui.spacing_mut().interact_size.y = row_h;
                            ui.spacing_mut().button_padding.y = combo_pad_y;
                            egui::ComboBox::from_id_salt("settings-edit-persona")
                                .width(persona_w)
                                .truncate()
                                .selected_text(&selected_label)
                                .show_ui(ui, |ui| {
                                    ui.spacing_mut().button_padding.y = orig_pad_y;
                                    let pal = theme::palette(ui);
                                    for person in personas {
                                        let pid = s(&person["body"], "id");
                                        let plabel = s(&person["body"], "label");
                                        let is_sel = self.edit_persona_id == pid;
                                        let ink = pal.ink(persona_color(pid));
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 6.0_f32;
                                            let (sr, sr_resp) = ui.allocate_exact_size(
                                                egui::Vec2::splat(18.0_f32),
                                                egui::Sense::click(),
                                            );
                                            app.paint_persona_sigil(ui, sr, pid, wf);
                                            let resp = ui.selectable_label(
                                                is_sel,
                                                design::semibold(plabel, 13.0_f32)
                                                    .color(if is_sel { pal.text } else { ink }),
                                            );
                                            let sr_clicked = sr_resp
                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                .clicked();
                                            if sr_clicked || resp.clicked() {
                                                let (eff_model, _) =
                                                    effective_persona_model(&person["body"]["provider"]);
                                                self.edit_persona_id = pid.to_owned();
                                                self.edit_model = eff_model;
                                                self.edit_effort =
                                                    s(&person["body"]["provider"], "effort").to_owned();
                                                if sr_clicked {
                                                    ui.close();
                                                }
                                                ui.ctx().request_repaint();
                                            }
                                        });
                                    }
                                })
                                .response
                                .labelled_by(persona_lbl.id);
                        });
                    });
                });
                ui.vertical(|ui| {
                    ui.set_width(model_w);
                    let mut model_lbl_id = None;
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if !colab_models.is_empty() {
                                ui.add_enabled_ui(editable, |ui| {
                                    ui.menu_button(
                                        design::medium("Presets ▾", 12.0_f32)
                                            .color(palette.ink(TEAL)),
                                        |ui| {
                                            ui.set_min_width(260.0_f32);
                                            for slug in &colab_models {
                                                if ui
                                                    .selectable_value(
                                                        &mut self.edit_model,
                                                        slug.clone(),
                                                        slug.as_str(),
                                                    )
                                                    .changed()
                                                {
                                                    if self.edit_effort.trim().is_empty() {
                                                        self.edit_effort = "default".to_owned();
                                                    }
                                                    ui.close();
                                                    ui.ctx().request_repaint();
                                                }
                                            }
                                        },
                                    );
                                });
                            }
                            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                model_lbl_id = Some(form_label(ui, "Model ID").id);
                            });
                        });
                    });
                    ui.add_space(4.0_f32);
                    let mut model_edit = ui.add_enabled(
                        editable,
                        egui::TextEdit::singleline(&mut self.edit_model)
                            .hint_text(
                                RichText::new(match self.choice {
                                    Some(Choice::Colab | Choice::LocalLlm) => {
                                        "e.g. hf/unsloth/Qwen3.5-9B-GGUF:Q4_K_M"
                                    }
                                    Some(Choice::Anthropic) => "e.g. claude-sonnet-4-5",
                                    Some(Choice::Gemini) => "e.g. gemini-2.5-flash",
                                    Some(Choice::Remote) => {
                                        "e.g. deepseek-chat or Qwen/Qwen3-32B"
                                    }
                                    Some(Choice::Acp) => "auto (or harness model ID)",
                                    _ => "e.g. gpt-5.4 or anthropic/claude-sonnet-4",
                                })
                                .color(super::placeholder_color(palette.dark)),
                            )
                            .desired_width(f32::INFINITY)
                            .min_size(egui::vec2(0.0_f32, row_h))
                            .vertical_align(egui::Align::Center),
                    );
                    if let Some(id) = model_lbl_id {
                        model_edit = model_edit.labelled_by(id);
                    }
                    let _ = model_edit;
                });
            });
        } else {
            let persona_lbl = form_label(ui, "Persona");
            ui.add_space(3.0_f32);
            ui.add_enabled_ui(editable, |ui| {
                ui.scope(|ui| {
                    ui.spacing_mut().interact_size.y = row_h;
                    ui.spacing_mut().button_padding.y = combo_pad_y;
                    egui::ComboBox::from_id_salt("settings-edit-persona")
                        .width(ui.available_width().clamp(160.0_f32, 320.0_f32))
                        .truncate()
                        .selected_text(&selected_label)
                        .show_ui(ui, |ui| {
                            ui.spacing_mut().button_padding.y = orig_pad_y;
                            let pal = theme::palette(ui);
                            for person in personas {
                                let pid = s(&person["body"], "id");
                                let plabel = s(&person["body"], "label");
                                let is_sel = self.edit_persona_id == pid;
                                let ink = pal.ink(persona_color(pid));
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                                    let (sr, sr_resp) = ui.allocate_exact_size(
                                        egui::Vec2::splat(18.0_f32),
                                        egui::Sense::click(),
                                    );
                                    app.paint_persona_sigil(ui, sr, pid, wf);
                                    let resp = ui.selectable_label(
                                        is_sel,
                                        design::semibold(plabel, 13.0_f32)
                                            .color(if is_sel { pal.text } else { ink }),
                                    );
                                    let sr_clicked = sr_resp
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked();
                                    if sr_clicked || resp.clicked() {
                                        let (eff_model, _) =
                                            effective_persona_model(&person["body"]["provider"]);
                                        self.edit_persona_id = pid.to_owned();
                                        self.edit_model = eff_model;
                                        self.edit_effort =
                                            s(&person["body"]["provider"], "effort").to_owned();
                                        if sr_clicked {
                                            ui.close();
                                        }
                                        ui.ctx().request_repaint();
                                    }
                                });
                            }
                        })
                        .response
                        .labelled_by(persona_lbl.id);
                });
            });
            ui.add_space(8.0_f32);
            let model_lbl = form_label(ui, "Model ID");
            ui.add_space(3.0_f32);
            ui.add_enabled(
                editable,
                egui::TextEdit::singleline(&mut self.edit_model)
                    .hint_text(
                        RichText::new("e.g. hf/unsloth/Qwen3.5-9B-GGUF:Q4_K_M")
                            .color(super::placeholder_color(palette.dark)),
                    )
                    .desired_width(f32::INFINITY)
                    .min_size(egui::vec2(0.0_f32, row_h))
                    .vertical_align(egui::Align::Center),
            )
            .labelled_by(model_lbl.id);
        }

        ui.add_space(9.0_f32);
        // Row 2: Reasoning effort (labeled) + Swap log note (labeled)
        let hint_col = super::placeholder_color(palette.dark);
        if wide_fields {
            let gap = 12.0_f32;
            let effort_w = 180.0_f32;
            let note_w = (ui.available_width() - effort_w - gap).max(200.0_f32);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                ui.vertical(|ui| {
                    ui.set_width(effort_w);
                    let effort_lbl = form_label(ui, "Reasoning effort");
                    ui.add_space(4.0_f32);
                    ui.add_enabled(
                        editable,
                        egui::TextEdit::singleline(&mut self.edit_effort)
                            .hint_text(
                                RichText::new("default / low / medium / high").color(hint_col),
                            )
                            .desired_width(f32::INFINITY)
                            .min_size(egui::vec2(0.0_f32, row_h))
                            .vertical_align(egui::Align::Center),
                    )
                    .labelled_by(effort_lbl.id);
                });
                ui.vertical(|ui| {
                    ui.set_width(note_w);
                    let reason_lbl = form_label(ui, "Swap log note (optional)");
                    ui.add_space(4.0_f32);
                    ui.add_enabled(
                        editable,
                        egui::TextEdit::singleline(&mut self.edit_reason)
                            .hint_text(
                                RichText::new("Logged separately from character growth…")
                                    .color(hint_col),
                            )
                            .desired_width(f32::INFINITY)
                            .min_size(egui::vec2(0.0_f32, row_h))
                            .vertical_align(egui::Align::Center),
                    )
                    .labelled_by(reason_lbl.id);
                });
            });
        } else {
            let effort_lbl = form_label(ui, "Reasoning effort");
            ui.add_space(3.0_f32);
            ui.add_enabled(
                editable,
                egui::TextEdit::singleline(&mut self.edit_effort)
                    .hint_text(RichText::new("default / low / medium / high").color(hint_col))
                    .desired_width(f32::INFINITY)
                    .min_size(egui::vec2(0.0_f32, row_h))
                    .vertical_align(egui::Align::Center),
            )
            .labelled_by(effort_lbl.id);
            ui.add_space(8.0_f32);
            let reason_lbl = form_label(ui, "Swap log note (optional)");
            ui.add_space(3.0_f32);
            ui.add_enabled(
                editable,
                egui::TextEdit::singleline(&mut self.edit_reason)
                    .hint_text(
                        RichText::new("Logged separately from character growth…").color(hint_col),
                    )
                    .desired_width(f32::INFINITY)
                    .min_size(egui::vec2(0.0_f32, row_h))
                    .vertical_align(egui::Align::Center),
            )
            .labelled_by(reason_lbl.id);
        }

        ui.add_space(12.0_f32);
        editorial_quote(ui, TEAL, |ui| {
            let p = theme::palette(ui);
            ui.label(design::caption("Engine swap provenance", p.ink_on(TEAL, p.panel)));
            ui.add_space(3.0_f32);
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Changing a persona's reasoning engine keeps their continuing identity, private 18→12 character compass, open promises, and history intact — recorded separately from character growth.",
                    )
                    .size(12.0_f32)
                    .color(p.muted),
                )
                .wrap(),
            );
        });

        let has_changes = self.edit_model.trim() != cur_model.trim()
            || self.edit_effort.trim() != cur_effort.trim();
        let can_save = ready
            && has_changes
            && !self.edit_persona_id.trim().is_empty()
            && !self.edit_model.trim().is_empty()
            && !self.edit_effort.trim().is_empty();

        let primary_disabled_hover = if self.pending_colab_drain_switch {
            Some("Finishing the active turn before switching Google Colab…".to_owned())
        } else if self.colab.is_starting() {
            Some("Google Colab runtime provisioning is still in progress.".to_owned())
        } else if self.colab.is_stopping() {
            Some("Google Colab VM release is still in progress.".to_owned())
        } else if !has_changes {
            Some("Select a different model or reasoning effort to update this persona.".to_owned())
        } else {
            None
        };

        SettingsBodyOutcome {
            immediate_command: async_cmd,
            start_workspace: false,
            primary_label: Some("Update persona model".to_owned()),
            primary_enabled: can_save,
            primary_hover: Some(
                "Save the model and reasoning effort assignment for the selected persona."
                    .to_owned(),
            ),
            primary_disabled_hover,
            secondary_label: None,
            secondary_enabled: false,
            secondary_hover: None,
            selection_summary: None,
            selection_summary_hover: None,
            colab_action_required: None,
            backup_path,
        }
    }

    fn show_appearance_tab(
        &mut self,
        ui: &mut Ui,
        ctx: &egui::Context,
        app: &mut App,
        async_cmd: Option<Command>,
        backup_path: Option<std::path::PathBuf>,
    ) -> SettingsBodyOutcome {
        let p = theme::palette(ui);

        design::quiet_section_label(ui, "Studio theme");
        ui.add_space(6.0_f32);
        let mut dark_changed = false;
        let swatch_gap = 12.0_f32;
        let avail_w = ui.available_width();
        let wide_swatches = avail_w >= 440.0_f32;
        let swatch_w = if wide_swatches {
            ((avail_w - swatch_gap) * 0.5_f32).clamp(200.0_f32, 320.0_f32)
        } else {
            avail_w.max(200.0_f32)
        };
        let cur_dark = app.layout.dark;
        let paint_theme_swatch =
            |ui: &mut Ui, target_dark: bool, title: &str, subtitle: &str| -> bool {
                let sw = theme::Palette::new(target_dark);
                let active = cur_dark == target_dark;
                let (rect, resp) = ui.allocate_exact_size(
                    egui::vec2(swatch_w, 108.0_f32),
                    egui::Sense::click(),
                );
                let hovered = resp.hovered();
                let border_col = if active {
                    p.ink(p.accent)
                } else if hovered {
                    p.border_for(p.accent)
                } else {
                    p.border
                };
                let painter = ui.painter();
                painter.rect_filled(rect, 9, sw.canvas);
                // Miniature atelier preview: header hairline + left card + right card + jewel dots
                let inner = rect.shrink(10.0_f32);
                let mini_h = 46.0_f32;
                let mini_rect = egui::Rect::from_min_size(
                    inner.min,
                    egui::vec2(inner.width(), mini_h),
                );
                painter.rect(
                    mini_rect,
                    6,
                    sw.panel,
                    Stroke::new(0.85_f32, sw.border),
                    egui::StrokeKind::Inside,
                );
                let sample_g = egui::WidgetText::from(
                    design::semibold("Studio", theme::HEADING_TEXT).color(sw.text),
                )
                .into_galley(
                    ui,
                    Some(egui::TextWrapMode::Extend),
                    f32::INFINITY,
                    egui::TextStyle::Body,
                );
                painter.galley(
                    egui::pos2(mini_rect.left() + 10.0_f32, mini_rect.top() + 7.0_f32),
                    sample_g,
                    sw.text,
                );
                // Three jewel persona dots on right of mini specimen
                let dot_y = mini_rect.center().y;
                for (i, dot_col) in [sw.accent, sw.teal, sw.purple].into_iter().enumerate() {
                    let cx = mini_rect.right() - 14.0_f32 - (i as f32) * 14.0_f32;
                    painter.circle_filled(egui::pos2(cx, dot_y), 4.2_f32, sw.ink_on(dot_col, sw.panel));
                }
                // Mini accent hairline bar inside specimen
                painter.line_segment(
                    [
                        egui::pos2(mini_rect.left() + 10.0_f32, mini_rect.bottom() - 8.0_f32),
                        egui::pos2(mini_rect.left() + 76.0_f32, mini_rect.bottom() - 8.0_f32),
                    ],
                    Stroke::new(2.0_f32, sw.ink_on(sw.accent, sw.panel)),
                );
                // Swatch title + caption + active badge at bottom
                let title_g = egui::WidgetText::from(
                    design::semibold(title, 13.5_f32).color(sw.text),
                )
                .into_galley(
                    ui,
                    Some(egui::TextWrapMode::Extend),
                    f32::INFINITY,
                    egui::TextStyle::Body,
                );
                let sub_g = egui::WidgetText::from(
                    RichText::new(subtitle).size(11.0_f32).color(sw.muted),
                )
                .into_galley(
                    ui,
                    Some(egui::TextWrapMode::Extend),
                    f32::INFINITY,
                    egui::TextStyle::Body,
                );
                let title_y = mini_rect.bottom() + 7.0_f32;
                painter.galley(egui::pos2(inner.left(), title_y), title_g, sw.text);
                painter.galley(
                    egui::pos2(inner.left(), title_y + 17.0_f32),
                    sub_g,
                    sw.muted,
                );
                if active {
                    let tag_fill = sw.wash(sw.accent);
                    let tag_ink = sw.ink_on(sw.accent, tag_fill);
                    let tag_g = egui::WidgetText::from(
                        design::mono_bold("ACTIVE", 10.0_f32).color(tag_ink),
                    )
                    .into_galley(
                        ui,
                        Some(egui::TextWrapMode::Extend),
                        f32::INFINITY,
                        egui::TextStyle::Body,
                    );
                    let tw = tag_g.size().x + 12.0_f32;
                    let th = tag_g.size().y + 4.0_f32;
                    let tag_rect = egui::Rect::from_min_size(
                        egui::pos2(inner.right() - tw, title_y + 2.0_f32),
                        egui::vec2(tw, th),
                    );
                    painter.rect(
                        tag_rect,
                        5,
                        tag_fill,
                        Stroke::new(0.8_f32, sw.border_for(sw.accent)),
                        egui::StrokeKind::Inside,
                    );
                    painter.galley(
                        egui::pos2(
                            tag_rect.center().x - tag_g.size().x * 0.5_f32,
                            tag_rect.center().y - tag_g.size().y * 0.5_f32,
                        ),
                        tag_g,
                        tag_ink,
                    );
                }
                painter.rect_stroke(
                    rect,
                    9,
                    Stroke::new(if active { 1.75_f32 } else { 1.0_f32 }, border_col),
                    egui::StrokeKind::Inside,
                );
                resp.on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(format!("Switch to {title}"))
                    .clicked()
            };

        if wide_swatches {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = swatch_gap;
                if paint_theme_swatch(ui, true, "Graphite", "Candlelit walnut-obsidian atelier")
                    && !app.layout.dark
                {
                    app.layout.dark = true;
                    dark_changed = true;
                }
                if paint_theme_swatch(ui, false, "Paper", "Sunlit warm vellum drafting table")
                    && app.layout.dark
                {
                    app.layout.dark = false;
                    dark_changed = true;
                }
            });
        } else {
            if paint_theme_swatch(ui, true, "Graphite", "Candlelit walnut-obsidian atelier")
                && !app.layout.dark
            {
                app.layout.dark = true;
                dark_changed = true;
            }
            ui.add_space(8.0_f32);
            if paint_theme_swatch(ui, false, "Paper", "Sunlit warm vellum drafting table")
                && app.layout.dark
            {
                app.layout.dark = false;
                dark_changed = true;
            }
        }
        ui.add_space(5.0_f32);
        ui.label(
            RichText::new(
                "Applies immediately across the Start Library, Stage, dialogs, and artifact viewers.",
            )
            .size(12.5_f32)
            .color(p.muted),
        );

        ui.add_space(12.0_f32);
        design::divider_h(ui);
        ui.add_space(12.0_f32);

        design::quiet_section_label(ui, "Interface scale");
        ui.add_space(6.0_f32);
        let current_scale = app.layout.scale.clamp(theme::MIN_ZOOM, theme::MAX_ZOOM);
        if (current_scale - self.last_applied_scale).abs() > 0.001_f32 {
            self.draft_scale = current_scale;
            self.last_applied_scale = current_scale;
        }
        let mut preset_committed = false;
        let dark_mode = ui.visuals().dark_mode;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 5.0_f32);
            for (scale_val, label) in [
                (0.85_f32, "85%"),
                (1.00_f32, "100%"),
                (1.15_f32, "115%"),
                (1.25_f32, "125%"),
                (1.50_f32, "150%"),
            ] {
                let is_active = (self.draft_scale - scale_val).abs() < 0.015_f32;
                let fill = if is_active {
                    p.panel
                        .lerp_to_gamma(p.accent, if dark_mode { 0.22_f32 } else { 0.13_f32 })
                } else {
                    p.field
                };
                let fg = if is_active {
                    p.ink_on(p.accent, fill)
                } else {
                    p.text
                };
                let stroke = if is_active {
                    Stroke::new(1.1_f32, p.border_for(p.accent))
                } else {
                    Stroke::new(0.9_f32, p.border)
                };
                let btn = egui::Button::new(design::mono_bold(label, 12.0_f32).color(fg))
                    .fill(fill)
                    .stroke(stroke)
                    .corner_radius(6)
                    .min_size(egui::vec2(48.0_f32, 26.0_f32));
                if ui
                    .add(btn)
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(format!("Set interface scale to {label}"))
                    .clicked()
                {
                    self.draft_scale = scale_val;
                    preset_committed = true;
                }
            }
        });
        ui.add_space(7.0_f32);

        let mut scale_reset = false;
        let (zoom_resp, zoom_changed) = ui
            .horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0_f32;
                let resp = ui
                    .scope(|ui| {
                        if dark_mode {
                            let v = ui.visuals_mut();
                            v.slider_trailing_fill = true;
                            v.selection.bg_fill = p.panel.lerp_to_gamma(p.accent, 0.58_f32);
                            v.widgets.inactive.bg_fill =
                                p.border.lerp_to_gamma(p.muted, 0.28_f32);
                            v.widgets.hovered.bg_fill =
                                p.border.lerp_to_gamma(p.accent, 0.35_f32);
                            v.widgets.active.bg_fill = p.accent;
                        }
                        ui.add(
                            egui::Slider::new(
                                &mut self.draft_scale,
                                theme::MIN_ZOOM..=theme::MAX_ZOOM,
                            )
                            .step_by(0.05_f64)
                            .clamping(egui::SliderClamping::Always)
                            .update_while_editing(false)
                            .custom_formatter(|n, _| format!("{}%", (n * 100.0_f64).round() as i32))
                            .custom_parser(|raw| {
                                let t = raw.trim().trim_end_matches('%').trim();
                                let v = t.parse::<f64>().ok()?;
                                Some(if v > 10.0_f64 { v / 100.0_f64 } else { v })
                            }),
                        )
                    })
                    .inner;
                let at_default = (self.draft_scale - 1.0_f32).abs() < 0.005_f32
                    && (app.layout.scale - 1.0_f32).abs() < 0.005_f32;
                let reset_btn = egui::Button::new(
                    design::medium("Reset scale", 12.5_f32).color(if at_default {
                        p.muted_subtle()
                    } else {
                        p.text
                    }),
                )
                .fill(p.field)
                .stroke(Stroke::new(1.0_f32, p.border))
                .corner_radius(6)
                .min_size(egui::vec2(0.0_f32, 26.0_f32));
                if ui
                    .add_enabled(!at_default, reset_btn)
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("Restore 100% interface scale")
                    .on_disabled_hover_text("Interface scale is already at 100%")
                    .clicked()
                {
                    self.draft_scale = 1.0_f32;
                    scale_reset = true;
                }
                let ch = resp.changed();
                (resp, ch)
            })
            .inner;

        let draft_pct = (self.draft_scale * 100.0_f32).round() as i32;
        let active_pct = (app.layout.scale * 100.0_f32).round() as i32;
        if zoom_resp.dragged() || draft_pct != active_pct {
            ui.add_space(5.0_f32);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 7.0_f32;
                modal_pill(ui, &format!("Preview: {draft_pct}%"), p.accent);
                ui.label(
                    RichText::new("Release to apply interface scale without layout jitter.")
                        .size(12.0_f32)
                        .color(p.muted_subtle()),
                );
            });
        }

        // Live typography scale specimen strip
        ui.add_space(8.0_f32);
        let specimen_ratio = (self.draft_scale / current_scale.max(0.5_f32)).clamp(0.75_f32, 1.65_f32);
        let body_pt = theme::BODY_TEXT.round() as u32;
        let mono_pt = theme::MONO_TEXT.round() as u32;
        egui::Frame::new()
            .fill(p.field)
            .stroke(Stroke::new(0.85_f32, p.hairline))
            .corner_radius(7)
            .inner_margin(egui::Margin::symmetric(12, 9))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(10.0_f32, 4.0_f32);
                    ui.label(
                        design::semibold(
                            "Section Heading",
                            (theme::HEADING_TEXT * specimen_ratio).clamp(13.0_f32, 26.0_f32),
                        )
                        .color(p.text),
                    );
                    ui.label(
                        RichText::new(format!("Body {body_pt}pt"))
                            .size((theme::BODY_TEXT * specimen_ratio).clamp(10.0_f32, 20.0_f32))
                            .color(p.text),
                    );
                    ui.label(
                        RichText::new(format!("Mono {mono_pt}pt"))
                            .monospace()
                            .size((theme::MONO_TEXT * specimen_ratio).clamp(9.5_f32, 18.0_f32))
                            .color(p.ink(TEAL)),
                    );
                    ui.label(design::caption(&format!("SCALE {draft_pct}%"), p.muted_subtle()));
                });
            });

        // Never thrash `pixels_per_point` / `zoom_factor` mid-drag: commit STRICTLY on
        // drag release (`drag_stopped()`), reset, discrete preset click, or non-drag numeric entry.
        let commit_zoom = preset_committed
            || scale_reset
            || zoom_resp.drag_stopped()
            || (zoom_changed && !zoom_resp.dragged());
        if commit_zoom {
            let clamped = self.draft_scale.clamp(theme::MIN_ZOOM, theme::MAX_ZOOM);
            self.draft_scale = clamped;
            app.layout.scale = clamped;
            self.last_applied_scale = clamped;
        }
        if dark_changed {
            crate::desktop::start::save_theme_preference(app.layout.dark);
        }
        if dark_changed || commit_zoom {
            theme::apply(ctx, app.layout.dark, app.layout.scale);
            app.save_layout();
            ctx.request_repaint();
        }

        ui.add_space(12.0_f32);
        design::divider_h(ui);
        ui.add_space(12.0_f32);

        design::quiet_section_label(ui, "Workspace layout");
        ui.add_space(4.0_f32);
        ui.add(
            egui::Label::new(
                RichText::new("Restore default theme, interface scale, and pane focus for this workspace.")
                    .size(12.5_f32)
                    .color(p.muted),
            )
            .wrap(),
        );
        ui.add_space(6.0_f32);
        let def_layout = Layout::default();
        let layout_is_default = matches!(app.layout.focus, Focus::None)
            && app.layout.delivery == def_layout.delivery
            && app.layout.dark == def_layout.dark
            && (app.layout.scale - def_layout.scale).abs() < 0.005_f32;
        let reset_layout_btn = egui::Button::new(
            design::medium("Reset layout", 12.5_f32).color(if layout_is_default {
                p.muted_subtle()
            } else {
                p.text
            }),
        )
        .fill(p.field)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(6)
        .min_size(egui::vec2(0.0_f32, 26.0_f32));
        if ui
            .add_enabled(!layout_is_default, reset_layout_btn)
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("Restore default theme, scale, and pane layout")
            .on_disabled_hover_text("Layout is already at workspace defaults")
            .clicked()
        {
            app.layout = Layout::default();
            self.draft_scale = app.layout.scale;
            self.last_applied_scale = app.layout.scale;
            crate::desktop::start::save_theme_preference(app.layout.dark);
            theme::apply(ctx, app.layout.dark, app.layout.scale);
            app.save_layout();
            ctx.request_repaint();
        }

        SettingsBodyOutcome {
            immediate_command: async_cmd,
            start_workspace: false,
            primary_label: None,
            primary_enabled: false,
            primary_hover: None,
            primary_disabled_hover: None,
            secondary_label: None,
            secondary_enabled: false,
            secondary_hover: None,
            selection_summary: None,
            selection_summary_hover: None,
            colab_action_required: None,
            backup_path,
        }
    }

    fn show_workspace_tab(
        &mut self,
        ui: &mut Ui,
        ctx: &egui::Context,
        app: &mut App,
        async_cmd: Option<Command>,
        backup_path: Option<std::path::PathBuf>,
    ) -> SettingsBodyOutcome {
        let p = theme::palette(ui);

        design::quiet_section_label(ui, "Operator desk");
        ui.add_space(6.0_f32);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0_f32;
            human_crest(ui, 24.0_f32);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::ghost_btn(ui, "Open another desk…").clicked() {
                    app.operator_desk.open();
                    ctx.request_repaint();
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(
                        egui::Label::new(
                            design::semibold(format!("Writing as {}", app.operator), 14.0_f32)
                                .color(p.text),
                        )
                        .truncate(),
                    )
                    .on_hover_text(&app.operator);
                });
            });
        });
        ui.add_space(4.0_f32);
        ui.add(
            egui::Label::new(
                RichText::new(
                    "This window keeps its operator name. Open a separate desk to work under another name.",
                )
                .size(theme::SMALL_TEXT)
                .color(p.muted),
            )
            .wrap(),
        );

        ui.add_space(12.0_f32);
        design::divider_h(ui);
        ui.add_space(12.0_f32);

        design::quiet_section_label(ui, "Workspace directory & backup");
        ui.add_space(6.0_f32);
        ui.add(
            egui::Label::new(
                RichText::new(app.root.display().to_string())
                    .monospace()
                    .size(12.5_f32)
                    .color(p.text),
            )
            .wrap()
            .selectable(true),
        );
        ui.add_space(8.0_f32);
        let backup_label = if self.is_picking_backup() {
            "Choosing…"
        } else {
            "Back up workspace…"
        };
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0_f32;
            if ui
                .add_enabled_ui(!app.busy && !self.is_picking_backup(), |ui| {
                    theme::tinted_btn(ui, backup_label, TEAL)
                })
                .inner
                .clicked()
            {
                self.pick_backup_archive(ctx);
                ctx.request_repaint();
            }
            if theme::ghost_btn(ui, "Copy location").clicked() {
                ctx.copy_text(app.root.display().to_string());
                ctx.request_repaint();
            }
        });

        ui.add_space(12.0_f32);
        design::divider_h(ui);
        ui.add_space(12.0_f32);

        self.show_studio_box_labels_section(ui, ctx, app, p);

        ui.add_space(12.0_f32);
        design::divider_h(ui);
        ui.add_space(12.0_f32);

        if app.fabric.entitlements.is_none()
            && !app.fabric.probing
            && app.fabric.last_error.is_none()
        {
            app.fabric.refresh_async();
            ctx.request_repaint();
        }
        crate::desktop::fabric::render_fabric_summary_panel(ui, &mut app.fabric);

        SettingsBodyOutcome {
            immediate_command: async_cmd,
            start_workspace: false,
            primary_label: None,
            primary_enabled: false,
            primary_hover: None,
            primary_disabled_hover: None,
            secondary_label: None,
            secondary_enabled: false,
            secondary_hover: None,
            selection_summary: None,
            selection_summary_hover: None,
            colab_action_required: None,
            backup_path,
        }
    }

    fn trigger_box_labels_inspect(&mut self, ctx: &egui::Context, root: &std::path::Path) {
        let state_root = root.to_path_buf();
        self.box_labels_root = Some(state_root.clone());
        self.box_labels_error = None;
        self.box_labels_copied = false;
        let (tx, rx) = std::sync::mpsc::channel();
        let wake_ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = load_studio_box_labels(state_root);
            let _ = tx.send(result);
            wake_ctx.request_repaint();
        });
        self.box_labels_rx = Some(rx);
        ctx.request_repaint();
    }

    fn show_studio_box_labels_section(
        &mut self,
        ui: &mut Ui,
        ctx: &egui::Context,
        app: &App,
        p: theme::Palette,
    ) {
        if self
            .box_labels_root
            .as_ref()
            .is_some_and(|r| r != &app.root)
            && self.box_labels_rx.is_none()
        {
            self.box_labels = None;
            self.box_labels_error = None;
            self.box_labels_copied = false;
        }

        egui::CollapsingHeader::new(
            design::semibold("Studio Box Labels (10)", 13.5_f32).color(p.text),
        )
        .id_salt("settings-studio-box-labels")
        .default_open(false)
        .show(ui, |ui| {
            ui.add_space(4.0_f32);
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Open runtime guarantees and live read-only workspace state. Raw credentials, API keys, tokens, and seed prose are excluded.",
                    )
                    .size(theme::SMALL_TEXT)
                    .color(p.muted),
                )
                .wrap(),
            );
            ui.add_space(6.0_f32);

            if self.box_labels.is_none()
                && self.box_labels_error.is_none()
                && self.box_labels_rx.is_none()
            {
                self.trigger_box_labels_inspect(ctx, &app.root);
            }
            let loading = self.box_labels_rx.is_some();

            let mut want_refresh = false;
            let mut copy_json: Option<String> = None;
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(7.0_f32, 6.0_f32);
                let action_label = if loading {
                    if self.box_labels.is_some() {
                        "Refreshing…"
                    } else {
                        "Inspecting…"
                    }
                } else if self.box_labels.is_some() {
                    "Refresh"
                } else {
                    "Inspect Studio Box Labels"
                };
                if ui
                    .add_enabled_ui(!loading, |ui| theme::ghost_btn(ui, action_label))
                    .inner
                    .on_hover_text(
                        "Read-only snapshot of the Ten Studio Box Labels manifest (never locks or mutates the workspace).",
                    )
                    .clicked()
                {
                    want_refresh = true;
                }
                if let Some(cached) = &self.box_labels {
                    if theme::tinted_btn(ui, "Copy manifest JSON", TEAL)
                        .on_hover_text(
                            "Copy the full canonical studio-box-labels-v1 JSON manifest (zero secrets).",
                        )
                        .clicked()
                    {
                        copy_json = Some(cached.pretty_json.clone());
                    }
                    if self.box_labels_copied {
                        modal_pill(ui, "Copied", p.green);
                    }
                    modal_pill(
                        ui,
                        if cached.workspace_inspected {
                            "Live workspace"
                        } else {
                            "Static declaration"
                        },
                        if cached.workspace_inspected {
                            TEAL
                        } else {
                            p.amber
                        },
                    );
                    ui.label(
                        RichText::new(cached.meta_line.as_str())
                            .monospace()
                            .size(11.5_f32)
                            .color(p.muted_subtle()),
                    );
                } else if loading {
                    design::inline_calm_spinner(ui, 13.0_f32, p.accent);
                    ui.label(
                        RichText::new("Inspecting read-only workspace state…")
                            .size(theme::SMALL_TEXT)
                            .color(p.muted),
                    );
                }
            });

            if want_refresh {
                self.trigger_box_labels_inspect(ctx, &app.root);
            }
            if let Some(json) = copy_json {
                ctx.copy_text(json);
                self.box_labels_copied = true;
                ctx.request_repaint();
            }

            if let Some(err) = &self.box_labels_error {
                ui.add_space(6.0_f32);
                modal_notice(ui, theme::CORAL, err.as_str());
            }

            if let Some(cached) = &self.box_labels {
                if let Some(notice) = &cached.notice {
                    ui.add_space(6.0_f32);
                    modal_notice(ui, p.amber, notice.as_str());
                }
                ui.add_space(8.0_f32);
                for (idx, entry) in cached.labels.iter().enumerate() {
                    if idx > 0 {
                        ui.add_space(6.0_f32);
                    }
                    egui::Frame::new()
                        .fill(if p.dark { p.plinth } else { p.header })
                        .stroke(Stroke::new(0.8_f32, p.hairline))
                        .corner_radius(6)
                        .inner_margin(egui::Margin::symmetric(10, 7))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(7.0_f32, 3.0_f32);
                                modal_pill(ui, entry.badge.as_str(), TEAL);
                                ui.label(
                                    design::semibold(entry.title.as_str(), 13.0_f32).color(p.text),
                                );
                            });
                            ui.add_space(3.0_f32);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(entry.guarantees.as_str())
                                        .size(12.0_f32)
                                        .color(p.muted),
                                )
                                .wrap(),
                            );
                            ui.add_space(2.0_f32);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(entry.live_summary.as_str())
                                        .size(11.5_f32)
                                        .color(p.muted_subtle()),
                                )
                                .wrap(),
                            );
                        });
                }
            }
        });
    }
}
