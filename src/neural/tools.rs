//! Small discoverable interfaces over retained artifacts and the existing host
//! executors. Descriptions are tool contracts, never a task-specific workflow.
mod maintenance;
pub(super) use maintenance::Channel;
use super::{failure, protocol, Result};
use schemars::{schema_for, JsonSchema};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Search {
    /// Keyword or regular expression; omit or pass "" to list all items.
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub regex: bool,
    #[serde(default)]
    pub offset: usize,
    /// Result pagination, not a cumulative search allowance.
    #[serde(default = "page_size")]
    pub page_size: usize,
}
const SEARCH_REGEX_SIZE_LIMIT: usize = 1 << 20;
const SEARCH_MATCHER_CACHE_LIMIT: usize = 64;

/// Precompiled matcher for `Search` queries so callers avoid recompiling regular
/// expressions or lowercasing the query on every candidate record.
#[derive(Clone, Debug)]
pub enum SearchMatcher {
    Regex(regex::Regex),
    Substring(String),
}

impl SearchMatcher {
    pub fn compile(search: &Search) -> Result<Self> {
        if search.regex {
            let re = regex::RegexBuilder::new(&search.query)
                .size_limit(SEARCH_REGEX_SIZE_LIMIT)
                .build()?;
            Ok(Self::Regex(re))
        } else {
            Ok(Self::Substring(search.query.to_lowercase()))
        }
    }

    pub fn is_match(&self, text: &str) -> bool {
        match self {
            Self::Regex(re) => re.is_match(text),
            Self::Substring(needle) => needle.is_empty() || text.to_lowercase().contains(needle),
        }
    }
}

impl Search {
    pub fn matcher(&self) -> Result<SearchMatcher> {
        SearchMatcher::compile(self)
    }
}

fn page_size() -> usize {
    20
}
#[derive(Clone, Debug, clap::Args, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExperienceQuery {
    /// Keyword or regular expression. An empty keyword lists matching records.
    #[arg(default_value = "")]
    #[serde(default)]
    pub query: String,
    #[arg(long)]
    #[serde(default)]
    pub regex: bool,
    /// Search only event observations you considered for character maintenance; returns selectable decision/event pairs.
    #[arg(long)]
    #[serde(default)]
    pub considered: bool,
    /// Exact activity ID (considering decision's activity when considered=true).
    #[arg(long)]
    pub work: Option<String>,
    /// Exact recorded author (persona or named operator).
    #[arg(long)]
    pub author: Option<String>,
    /// Exact event kind, such as user_message, message, reply, user_acceptance or accepted_decision.
    #[arg(long)]
    pub kind: Option<String>,
    #[arg(long, default_value_t = 0)]
    #[serde(default)]
    pub offset: usize,
    #[arg(long, default_value_t = page_size())]
    #[serde(default = "page_size")]
    pub page_size: usize,
}
impl ExperienceQuery {
    pub(super) fn expression(&self) -> Result<Option<regex::Regex>> {
        if self.page_size == 0 {
            return Err(failure("page size must be positive"));
        }
        Ok(self
            .regex
            .then(|| {
                regex::RegexBuilder::new(&self.query)
                    .size_limit(SEARCH_REGEX_SIZE_LIMIT)
                    .build()
            })
            .transpose()?)
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Describe {
    pub names: Vec<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Read {
    /// Exact retained Studio handle (`asset:<id>@<rev>` from `active_asset_paths` or `object:<sha256>`); NOT a host disk path (use `workspace.open` for `host_working_directory` files). Skip re-reading if already supplied in full in `tray_3_chosen_pages`/`new_events` (pin via `next_context.references`).
    pub reference: String,
    /// Exact UTF-8 byte range; omitted endpoints read the full retained text.
    #[serde(default)]
    pub start: Option<usize>,
    #[serde(default)]
    pub end: Option<usize>,
}
/// Community Pegboard metadata for sharing reusable scripts, jigs, or workflows (separate from character weights).
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PegboardMeta {
    pub purpose: String,
    #[serde(default)]
    pub dependencies: Vec<String>,
    #[serde(default)]
    pub test_evidence: Vec<String>,
    #[serde(default)]
    pub failure_limits: Vec<String>,
    #[serde(default)]
    pub adapted_from: Option<String>,
    #[serde(default)]
    pub cues: Vec<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Save {
    /// Your chosen relative virtual Studio library path (NOT written to host disk; read via `asset.read`, not `workspace.open`), including the folder structure appropriate to this work.
    pub path: String,
    /// Literal UTF-8 text to store (never pass "$a1" or workspace.write; use asset.register/asset.import next turn).
    pub text: String,
    /// Existing asset:<id>@<rev> handle when revising; omit/null for new asset (never a file path or object:<sha256>).
    #[serde(default)]
    pub base: Option<String>,
    #[serde(default)]
    pub cues: Vec<String>,
    #[serde(default)]
    pub qualifications: Vec<String>,
    #[serde(default)]
    pub resource: Option<Resource>,
    /// Optional Community Pegboard metadata for sharing a reusable tool, script, jig, or workflow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pegboard: Option<PegboardMeta>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Resource {
    /// Free-form resource type, such as skill, guide, data, or program.
    pub kind: String,
    /// Exact retained handles (experience:event-N@1, asset:id@rev, object:sha256); use [] if none, never file paths.
    #[serde(default)]
    pub sources: Vec<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Register {
    /// Exact object:<sha256> from a prior receipt (never "$a1"; use asset.import directly for existing disk files).
    pub reference: String,
    /// Your chosen relative library path; folders use / and need not be created first.
    pub path: String,
    /// An exact asset revision to update, or null/omitted to create a new library entry.
    #[serde(default)]
    pub base: Option<String>,
    #[serde(default)]
    pub cues: Vec<String>,
    #[serde(default)]
    pub qualifications: Vec<String>,
    #[serde(default)]
    pub resource: Option<Resource>,
    /// Optional Community Pegboard metadata for sharing a reusable tool, script, jig, or workflow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pegboard: Option<PegboardMeta>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Import {
    pub host_path: String,
    /// Destination in the retained library, distinct from the host file path.
    pub path: String,
    #[serde(default)]
    pub base: Option<String>,
    #[serde(default)]
    pub cues: Vec<String>,
    #[serde(default)]
    pub qualifications: Vec<String>,
    #[serde(default)]
    pub resource: Option<Resource>,
    /// Optional Community Pegboard metadata for sharing a reusable tool, script, jig, or workflow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pegboard: Option<PegboardMeta>,
}

fn default_max_matches() -> usize {
    50
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListDirectory {
    /// A directory relative to the shared workspace. Use "." for its root.
    pub directory: String,
    #[serde(default)]
    pub offset: usize,
    #[serde(default="page_size")]
    pub page_size:usize,
    /// Walk subdirectories recursively (default false).
    #[serde(default)]
    pub recursive: bool,
    /// Optional recursion depth limit when recursive=true.
    #[serde(default)]
    pub max_depth: Option<usize>,
    /// Include hidden dotfiles/directories such as .bin, .local, .venv, or .git (default false).
    #[serde(default)]
    pub include_hidden: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceWrite {
    /// Relative path in the shared workspace (parent dirs auto-created; #! shebang scripts are marked 0o755).
    pub path: String,
    /// Complete UTF-8 file contents to write atomically.
    pub text: String,
    /// Overwrite an existing file without OCC check (default false; normally pass expected_sha256 when revising).
    #[serde(default)]
    pub overwrite: bool,
    /// OCC guard: exact lowercase SHA-256 (or object:<sha256>) when revising an existing file; null for a new file.
    #[serde(default)]
    pub expected_sha256: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceEdit {
    /// Relative path inside the shared workspace.
    pub path: String,
    /// Exact non-empty text to locate and replace.
    pub old_text: String,
    /// Replacement text.
    pub new_text: String,
    /// Replace every occurrence (true) or require exactly one unique match (false, default).
    #[serde(default)]
    pub replace_all: bool,
    /// OCC guard: exact lowercase SHA-256 (or object:<sha256>) of the file version you read so edits never clash.
    #[serde(default)]
    pub expected_sha256: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceFind {
    /// Literal substring or regular expression to search for in UTF-8 workspace files.
    pub query: String,
    #[serde(default)]
    pub regex: bool,
    /// Optional relative file or directory prefix to narrow the search.
    #[serde(default)]
    pub path_prefix: Option<String>,
    /// Include hidden dotfiles/directories (default false).
    #[serde(default)]
    pub include_hidden: bool,
    /// Maximum matched lines to return (1..=100, default 50).
    #[serde(default = "default_max_matches")]
    pub max_matches: usize,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ImageRead {
    pub path: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RenderSvg {
    /// Exact retained SVG asset revision to render as a self-contained document.
    pub reference: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RenderPdf {
    /// Exact retained PDF asset revision or object:<sha256> from an attachment.
    pub reference: String,
    /// One-based page to render. The receipt gives the total number of pages.
    #[serde(default = "first_page")]
    #[schemars(range(min = 1))]
    pub page: u32,
}
fn first_page() -> u32 {
    1
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Compute {
    /// Exact retained asset containing compiled WebAssembly (.wasm) or WebAssembly text (.wat) with the compute.wasm.v1 ABI.
    pub program: String,
    pub input: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InspectProgram {
    /// Exact asset revision containing compiled or text WebAssembly.
    pub program: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Message {
    /// REQUIRED primary recipient: exact active invited peer persona ID from tray_2_commission.peers (NEVER omit, NEVER "*", and NEVER the human requester/operator — use top-level `reply` for the human requester).
    pub to: String,
    /// Optional additional active invited peer persona IDs in this work to copy alongside required `to` (does NOT replace `to`; NEVER "*" or the human requester/operator).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cc: Vec<String>,
    pub text: String,
    /// Optional exact handles; omit for text alone (linking your relationship note shares that edition, not history).
    #[serde(default)]
    pub references: Vec<String>,
    /// Optional experience:event-N@1 for the exchange (use its reply_targets address, incoming event, or read event).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Invite {
    /// Lowercase persona ID from tray_2_commission.peers[].persona (e.g. "veritas", not label or "persona:..." handle).
    pub persona: String,
    /// Concise description of the proposed scope or perspective you are inviting them to consider voluntarily.
    pub contribution: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Respond {
    /// true to accept your invitation and join; false to decline
    pub accept: bool,
    /// Brief explanation for accepting or declining
    pub reason: String,
    /// Required non-empty scope you commit to on Tasks; optional/empty on Social rooms or when declining.
    #[serde(default)]
    pub commitment: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Commitment {
    /// Your current contribution to the original need, not a replacement need.
    pub commitment: String,
    /// Explain the change and account for unfinished earlier obligations.
    pub reason: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Outcome {
    /// Omit/null when creating a new outcome; pass existing bare outcome ID (e.g. "outcome-abc123def456") when updating.
    #[serde(default)]
    pub id: Option<String>,
    /// Omit/null when creating a new outcome; pass existing integer revision when updating with id.
    #[serde(default)]
    pub expected_revision: Option<i64>,
    pub description: String,
    pub state: OutcomeState,
    /// Exact asset:id@rev handles (or "$a1" alias) for produced artifacts; put object receipts in evidence; [] if none.
    #[serde(default)]
    pub artifacts: Vec<String>,
    /// Optional exact retained handles supporting this outcome ([] if none yet; put prose in description/assumptions).
    #[serde(default)]
    pub evidence: Vec<String>,
    #[serde(default)]
    pub remaining: Vec<String>,
    /// Working assumptions or provisional premises underlying this outcome.
    #[serde(default)]
    pub assumptions: Vec<String>,
    /// Prerequisite statements (never assign a peer; cite supporting records separately in evidence when available).
    #[serde(default)]
    pub dependencies: Vec<String>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeState {
    Open,
    Blocked,
    Partial,
    ClaimedComplete,
    /// Owner withdrew an existing outcome (needs id + expected_revision, empty remaining, reason in description).
    Withdrawn,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Deliver {
    pub title: String,
    /// Exact asset:<id>@<rev> handles or same-turn "$a1" aliases from asset.save/asset.register with unique paths.
    pub artifacts: Vec<String>,
    /// Optional recipient slips selecting issued files and instructions (does not send files or authorize orders).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dispatches: Vec<Dispatch>,
    /// Additional exact inputs governing this release and its reviews, such as a material specification.
    #[serde(default,skip_serializing_if="Vec::is_empty")]
    pub review_inputs: Vec<String>,
    /// Optional package_review handles matching this exact file set, inputs, and brief (older reviews go in evidence).
    #[serde(default,skip_serializing_if="Vec::is_empty")]
    pub reviews: Vec<String>,
    /// Use "claimed_complete" when remaining is []; "partial" requires >= 1 nonblank item in remaining.
    pub scope: DeliveryScope,
    /// Intended use, scope, and verified limits of this package.
    pub supported_use: String,
    /// Exact handles (experience:event-N@1, asset:id@rev, object:sha256) or "$a1" aliases (never raw paths or fake IDs).
    pub evidence: Vec<String>,
    /// Unfinished items left after this edition ([] for "claimed_complete"; >= 1 nonblank item for "partial").
    pub remaining: Vec<String>,
    /// Optional explicit exact outcome:<id>@<rev> handles (or same-turn "$o1" aliases) fulfilled or advanced by this delivery.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outcomes: Vec<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryScope {
    Partial,
    ClaimedComplete,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Dispatch {
    /// Person, organization or receiving workflow; no fixed roles.
    pub recipient: String,
    /// Recipient-facing instructions, including any applicable conditions.
    pub instructions: String,
    /// Non-empty subset of this delivery's exact asset revisions (or same-turn "$a1" aliases).
    pub artifacts: Vec<String>,
}

impl Deliver {
    pub(super) fn validate_dispatches(&self) -> super::Result<()> {
        use std::collections::BTreeSet;
        if self.dispatches.is_empty() { return Ok(()); }
        let issued: BTreeSet<_> = self.artifacts.iter().collect();
        for (index, slip) in self.dispatches.iter().enumerate() {
            if slip.recipient.trim().is_empty() || slip.instructions.trim().is_empty() || slip.artifacts.is_empty() {
                return Err(super::failure(format!("Dispatch {} needs a recipient, instructions and at least one issued file", index + 1)));
            }
            let mut seen = BTreeSet::new();
            for file in &slip.artifacts {
                if !issued.contains(file) || !seen.insert(file) {
                    return Err(super::failure(format!("Dispatch {}: list {file} exactly once and include that revision in the delivery's artifacts", index + 1)));
                }
            }
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreatePersona {
    pub label: String,
    pub seed: String,
    pub reason: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceFile {
    pub name: String,
    /// An exact asset revision or byte object to supply under this filename.
    pub reference: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RequestWork {
    /// A social invitation has no assigned task and may have no opening topic.
    #[serde(default)]
    pub kind: super::protocol::ActivityKind,
    #[serde(default)]
    pub need: String,
    pub invitees: Vec<String>,
    /// Optional exact, previously issued delivery to inspect or build on in the new activity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_edition: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub materials: Vec<SourceFile>,
}
impl RequestWork {
    pub(super) fn retained_materials(&self, db: &rusqlite::Connection, actor: Option<&str>) -> super::Result<Vec<super::input_files::Material>> {
        self.materials.iter().map(|file| super::input_files::Material::selected(db, actor, &file.name, &file.reference)).collect()
    }
}
pub const MAX_ASSESSMENT_PROBES: usize = 12;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Probe {
    /// Describe a hypothetical situation, or use replay_decision for an earlier real occasion.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub situation: String,
    /// Set for a hypothetical case. Replay uses the appraisal actually supplied at that time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub appraisal: Option<crate::persona_model::Appraisal>,
    /// Optional counterfactual appraisal on a replay (used by both arms without prose; do not also set appraisal).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reappraisal: Option<crate::persona_model::Appraisal>,
    /// For replay, choose only resource bodies actually supplied to that original decision.
    #[serde(default)]
    pub references: Vec<String>,
    /// An exact experience:call-ID@1 for one of your accepted, active-character decisions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_decision: Option<String>,
    /// For a candidate, also sample with inclinations omitted (default active_model already omits; not own_baseline).
    #[serde(default)]
    pub include_no_character: bool,
    /// Optional blind-twin trial tag: "target_case" or "counterexample_non_goal" to mark counterexamples/non-goals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("enum" = ["target_case", "counterexample_non_goal", null]))]
    pub probe_role: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReplayInput {
    /// Exact accepted experience:call-ID@1 of your own. No inference or original effects run.
    pub decision: String,
    /// Select additional resource bodies which were actually supplied then.
    #[serde(default)]
    pub references: Vec<String>,
    /// Optional retrospective interpretation of sources available at that encounter.
    #[serde(default)]
    pub reappraisal: Option<crate::persona_model::Appraisal>,
    /// Preview the contextual/own-baseline pair for your current package, without requesting samples.
    #[serde(default)]
    pub own_baseline: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ActiveControl {
    OmitInclinations,
    OwnBaseline,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AssessModel {
    /// Choose an exact inactive candidate to compare with its active predecessor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<String>,
    /// Alternatively choose your exact identity.active_model digest. No proposed edit is needed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_model: Option<String>,
    /// For active_model only: omit_inclinations (default) or own_baseline (substitutes baseline for contextual outputs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<ActiveControl>,
    /// Up to 12 distinct probes per assessment.
    pub probes: Vec<Probe>,
}

pub(super) fn validate_assess_probes(probes: &[Probe]) -> Result<()> {
    if probes.is_empty() {
        return Err(failure(
            "Assessment requires at least one probe (hypothetical situation or replay_decision) to compare.",
        ));
    }
    if probes.len() > MAX_ASSESSMENT_PROBES {
        return Err(failure(format!(
            "persona.assess accepts at most {MAX_ASSESSMENT_PROBES} probes per assessment (got {})",
            probes.len()
        )));
    }
    for (index, probe) in probes.iter().enumerate() {
        if let Some(role) = &probe.probe_role {
            if !matches!(role.as_str(), "target_case" | "counterexample_non_goal") {
                return Err(failure(
                    "probe_role must be \"target_case\" or \"counterexample_non_goal\"",
                ));
            }
        }
        if probes[..index].iter().any(|prior| prior == probe) {
            return Err(failure(format!(
                "Duplicate probe at index {index}: each probe in a persona.assess call must be distinct"
            )));
        }
    }
    Ok(())
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AssetMetadata {
    pub reference: String,
    /// Complete new relative library path including filename. Earlier revisions keep their paths.
    pub path: String,
    pub cues: Vec<String>,
    pub retired: bool,
    pub reason: String,
    /// Optional Community Pegboard metadata to publish or update on this shared asset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pegboard: Option<PegboardMeta>,
}

pub const NAMES: &[(&str,&str)] = &[
    ("command.install","Install a portable sandboxed WASI/WASM runtime for command.run (CPython 3.12 WASI, ngspice WASM, or a retained WASI Preview 1 command). For host or workspace CLI tools and packages, use command.local with directory:\"workspace\"."),
    ("command.run","Execute a portable command installed via command.install (such as a WASI module or portable Python). Mount exact assets or byte objects under relative filenames, pass literal arguments, and name outputs to capture. stdout, stderr and files are returned as exact byte references; read the streams for diagnostics or register a finished output for delivery. For host or shared-workspace programs and tool installation, use command.local."),
    ("command.local","Run foreground host/workspace command: use `program` + `arguments` (direct exec, preferred) or standalone shell `command` (no `arguments`; workspace default, scratch when receiving)."),
    ("command.history","Page through current portable installations and retained local or portable runs across activities. Filter by exact reference to see which receipt fields named it or recorded the same content address. Filter hits reflect staged or captured references rather than process I/O. Only an exact command_run lookup includes full arguments and receipt details."),
    ("workspace.bundle","Freeze your selected project-relative paths (files or named directory trees) into one reviewable ZIP. Optionally exclude exact paths/subtrees. Returns an immutable ZIP object and a separate manifest with member paths, sizes and SHA-256 hashes. Stages nothing on the host, publishes no asset and issues no delivery. Use the returned reference in asset.register or in a scratch command.local file map to check the exact archive."),
    ("workspace.list","List names, sizes, and types in a workspace directory directly (optional recursive/include_hidden, no shell)."),
    ("workspace.write","Atomically write a UTF-8 workspace file (#! -> 0o755; pass expected_sha256 to revise existing, null for new)."),
    ("workspace.edit","Replace exact text in a UTF-8 workspace file (unique by default, or replace_all; pass expected_sha256 guard)."),
    ("workspace.find","Search UTF-8 workspace files by literal or regex directly (no shell), returning paths, lines, and excerpts."),
    ("web.fetch","Fetch HTTP(S) bytes (APIs, JSON, PDFs, static pages) with inline excerpt (omit/null expect for JSON or text); use web.browse for JS-rendered pages."),
    ("web.search","Search live web with concise 4-7 word queries (quotes, site:, max_results 1..=30) and retain results."),
    ("web.browse","Open an HTTP(S) page in headless Chromium (optional actions/screenshot), retaining text, links, and PNG objects; reuses work-scoped captures (prefer workspace.* when host_workspace_repo shows the URL is already checked out locally)."),
    ("workspace.open","Open host disk files in host_working_directory ONLY (or {path,start,end} UTF-8 ranges; replaces open set; paths:[] closes) — NOT virtual Studio active_asset_paths (use asset.read for those); call workspace.list before guessing disk paths."),
    ("tools.search","Search studio tool catalog only, NOT live web (use web.search for internet); literal or regex, no execution."),
    ("tools.describe","Read exact input schemas for named tools."),
    ("persona.initialize","Author your initial network as explicit sparse numerical parameters. Unspecified coordinates are zero; no training or random initialization."),
    ("persona.read","Read an exact candidate, evaluation, record or retained model object. Use object:<digest> (e.g. object:<identity.active_model>) to inspect both raw immutable JSON and named-axis readable_weights (omitted sparse coordinates = 0.0) for persona.patch."),
    ("persona.revision_uses","Inspect the decisions and linked responses for one actual character activation or rollback. A candidate query instead compares its proposed values on actual inputs that used its predecessor. Page counts describe computed numerical differences; unavailable_decisions are index entries whose decision bodies could not be loaded."),
    ("persona.paths","Trace an accepted choice of your own to the actual appraisal, output weights and active or inactive hidden paths. Optionally compare a retained package on that exact input, offline."),
    ("persona.patch","Directly replace literal parameters against an exact predecessor (inspect current named weights first via persona.read on object:<identity.active_model>; pass expected:0.0 for omitted sparse coordinates) and return forward-only before/after probes. Does not activate."),
    ("persona.replay_input","Inspect the exact frozen situation, observed local command outputs, selected resources and available source handles for replaying one of your own choices. No model call or tool re-execution."),
    ("persona.assess","Compare your active character with its inclinations omitted, its contextual response with its own baseline on a recorded choice, or a candidate with its active predecessor. Samples are isolated; no actions execute."),
    ("relationship.contacts","Discover named peers and human operators from your own exchanges, plus addresses of your own relationship notes. Counts describe recorded contact."),
    ("relationship.history","Find exact direct exchanges, witnessed contributions and earlier revisions of your own note on a named persona or operator. Returns addresses; read selected experiences with asset.read."),
    ("relationship.record","Create, revise or reopen your own scoped interpretation of a counterpart. Cite exact experiences whose bodies you observed, including an exchange with this counterpart."),
    ("relationship.retire","Retire your own current relationship note after reading it. Earlier revisions and actual exchanges remain available."),
    ("development.search","Find your development questions across tasks and social activity, including closed items. Read selected exact records with asset.read."),
    ("development.update","Record or revise your own behavior question with observed experience, competing explanations, a prediction, possible harms and a revisit condition. The item remains available across work and social activity."),
    ("development.close","Retire your own question after reading its current full record. Give your reason, including if the issue remains unresolved. Prior evidence and direct replies remain available."),
    ("experience.images","Find pictures actually supplied in your accepted decisions across activities. Search recorded filenames, page labels, tools, activity IDs or exact references. Returns ordered image positions and addresses, not the images. Select an exact image object to view it again."),
    ("experience.search","Search your lifetime by keyword or regular expression. Use considered=true to find observations you explicitly considered and select them together with your choice at the time. Filter by exact work, author and event kind. For reader feedback, kind=user_message with the named operator retrieves their messages across activities. Matches return exact origin and reference. Read chosen records with asset.read or select them for context."),
    ("history.search","Rediscover authored/addressed events in this work by literal or regex search, with exact prior request, response, tool-result and provider-receipt references. Returns metadata, not replayed history. Empty query lists events; results are paginated."),
    ("persona.create","Create an attributed pending identity with a fresh own-model initialization. This does not invite or assign responsibility."),
    ("asset.list","Browse one retained library folder by path, or . for the root. Returns immediate folders and current non-retired file references without loading file bodies. Use this to inspect the shared organization before choosing or revising paths."),
    ("asset.search","Search shared library/Pegboard metadata (history, same_content, pegboard_only); returns exact asset handles."),
    ("asset.history","Inspect a page of editions of an exact shared file, including names, file sizes, attributable editors and whether the bytes changed. Returns metadata and exact asset handles for selective reading."),
    ("asset.deliveries","Find issued delivery editions across activities that include one exact shared file revision. Returns issuers, activities and the numbered dispatch slips that include the file. Use the delivery address to inspect its instructions or run its files with command.local receiving."),
    ("asset.zip_members","List a page of regular files inside one exact registered ZIP, optionally filtering by member name. Returns original paths and sizes, not contents. Use asset.read_zip_text to read a selected member without a host command."),
    ("asset.read_zip_text","Read one exact UTF-8 text member of a registered ZIP, or explicitly select an uncompressed byte range. Returns its original path, member digest and observed range. Does not extract files, register a new asset or run a receiving check."),
    ("asset.compare_zips","Compare the uncompressed file bytes in two exact registered ZIPs, including candidates. Returns enclosing folder names, counts and a selectable page of member fingerprints (metadata only; does not return file contents or delivery status). Choose enclosing folders to align paths, or locate a specific member’s bytes at every matching path in the other ZIP."),
    ("asset.find","Search one retained UTF-8 asset/object by literal or regex, returning ranges (excerpts=true for lines)."),
    ("asset.read","Read retained Studio asset (active_asset_paths) or object:<sha256> text/record (optional UTF-8 start/end byte range; no re-run); skip if already supplied in full in tray_3_chosen_pages/new_events (pin via next_context.references)."),
    ("asset.feedback","Publish warning, note, or resolution with evidence on an exact asset revision (optional reply_to feedback)."),
    ("asset.feedback_history","Read published field reports and replies on one exact asset revision, with authors, activities, evidence and full text. Newest first; use offset and page_size."),
    ("asset.save","Save text to virtual Studio library (NOT written to host disk; read via asset.read, not workspace.open; omit/null base for new, asset:id@rev to revise; returns \"$a1\" alias for same-turn result.deliver)."),
    ("asset.register","Register retained object:<sha256> into shared library (returns \"$a1\" alias; use asset.import for disk files)."),
    ("geometry.install","Install the pinned public OpenSCAD compiler, openscad-wasm 0.0.4, into this workspace for CAD rendering with geometry.render. Reuses an existing installation. Optionally supply matching retained compiler bytes for offline installation."),
    ("geometry.render","Compile a retained OpenSCAD CAD project to a binary STL mesh using the installed workspace compiler. Supply the exact source, companion files and optional parameter overrides. Returns the mesh object, measured bounds, triangle count, diagnostics and dependencies."),
    ("geometry.profile_stl","Measure a line through a retained STL along X, Y or Z at two fixed coordinates. For an STL inside an issued ZIP, use the ZIP asset as reference and its exact member path. Returns surface crossings, intervals in model units, any ambiguity and a receipt for those bytes."),
    ("geometry.inspect_stl","Measure a retained STL mesh object or exact asset, or select an STL member by its path in a ZIP. Returns bounds, axis spans, triangles, distinct vertices, a mesh validation result, and historical render receipts for those exact mesh bytes."),
    ("geometry.history","Look up actual OpenSCAD render receipts, source assets, mesh objects, compiler warnings and attributed origins across activities. Search by exact source revision, STL asset, mesh object or render receipt. Results distinguish persona decisions and operator checks."),
    ("asset.import","Retain exact bytes read from a host file after dispatch; metadata is not prior body supply. The exact asset reference arrives in a later tool receipt. Same-turn \"$a1\" aliases cannot name this import; read its result before selecting or citing the resulting asset."),
    ("asset.organize","Move an exact library asset edition to a new path, update discovery cues or Community Pegboard metadata, or retire it without altering underlying bytes or host files."),
    ("image.read","Capture a host image and supply its exact bytes as image input in the next decision."),
    ("image.render_svg","Render an exact retained SVG drawing, diagram or card. The following decision receives the actual PNG pixels. External image files are omitted."),
    ("document.print_html","Print an exact retained HTML document to PDF using its print layout and CSS. Attach local stylesheets, fonts and images by relative path. The receipt returns the PDF object, page count and exact input references."),
    ("document.render_pdf","View a page of an exact retained PDF document or attachment. Choose a one-based page to receive its PNG pixels and the total page count."),
    ("compute.inspect","Read the declared imports, exports and function signatures of an exact WebAssembly asset without running it. Execution produces a separate result receipt."),
    ("compute.run","Execute an exact retained compiled WebAssembly (.wasm) or WebAssembly text (.wat) asset with the compute.wasm.v1 ABI. Supply UTF-8 input. The module returns text using its exported memory and run(i32,i32) -> i64. High 32 bits give the output offset and low 32 bits its length."),
    ("peer.message","Send a direct message to an active invited peer persona ID (`to` is required; optional extra peers go in `cc`; NEVER \"*\" or the human requester/operator — use top-level `reply` for the human requester)."),
    ("peer.invite","Invite a studio persona by exact lowercase ID (pending peers initialize; active peers get a proposal)."),
    ("peer.respond","Accept or decline your own invitation (commitment required on tasks; optional on social rooms or declines)."),
    ("work.commitment","Revise your own accepted contribution as the work develops, retaining the earlier commitment and explaining unfinished obligations. Does not change the original need, assign peers or resume anyone."),
    ("work.agreements","Find proposed arrangements and earlier editions in this activity. Select an exact edition to read its complete terms, attributed endorsements, dissent and withdrawals."),
    ("work.propose_agreement","Propose a scoped, versioned arrangement under the current brief, or revise an exact latest edition you read via base (revising creates a new edition requiring fresh endorsements). Proposing does not auto-endorse the author; chain a same-turn work.agreement_position with agreement:\"$a1\" (matching your propose op id) to endorse immediately, and each participant chooses their own position on the new edition."),
    ("work.agreement_position","Endorse, dissent or withdraw your own position on an exact edition whose full terms reached this decision (or on a same-turn work.propose_agreement via agreement:\"$a1\"). Give your reason. Positions are edition-specific—a revised edition proposed via base requires fresh endorsements—and prior responses stay recorded."),
    ("work.leave","Formally leave this activity and stop (releases unfinished outcomes; ordinary continuation=stop keeps seat)."),
    ("work.assume","Accept an exact currently unowned unfinished outcome or take over a follow_through_gap outcome whose owner stopped in this activity. Only a participating volunteer can do this for themself."),
    ("work.handoff","Offer an exact unfinished outcome to another participant, withdraw your offer or answer an offer addressed to you. Responsibility transfers only on the recipient's accepted response."),
    ("work.outcome","Create (omit id/expected_revision) or update (pass both) your outcome, artifacts & remaining (returns \"$a1\" alias)."),
    ("work.outcomes","Search and page through all outcomes in this activity (including completed historical outcomes omitted from the compact snapshot). Returns exact outcome references and status metadata."),
    ("work.deliveries","Search and page through all deliveries issued in this activity (including older editions omitted from the compact snapshot). Returns exact delivery references, titles, scopes, and review status."),
    ("work.request","Originate a separate task or optional social conversation. Invitees choose whether to participate. Their replies and deliveries return to you in this activity. Wait for request_return for results, declines or departures, or request_status for membership decisions. Use work.respond to correspond."),
    ("work.requests","Trace a separate activity you originated here or the origin of this activity. Returns exact request, delivery and reply addresses. Choose a founding request to see its paginated correspondence."),
    ("work.briefs","Find your received brief editions by the original request or amendment wording, across activities. Results give previews, exact work editions and receiving choices, not the complete brief or attachments. Use asset.read or select the exact edition for its full record."),
    ("work.sources","Trace exact files from other activities in your own earlier choices here. Inspect catalog rows, supplied byte ranges and images, executed tool inputs and issued package members."),
    ("work.respond","Send a message, clarification or review from this originating activity to a participant in your separate request. Supply its exact founding work reference. To review a delivery read its record and cite its returned request_delivery exchange."),
    ("result.after_issue","From one exact delivery, find later published findings on that edition and later issued packages which explicitly cite it as evidence or a review input. The list gives addresses, criteria and titles, not full bodies. Supply open with one listed address to inspect both ends and read the finding and its evidence references, or the later issuer’s declared scope, supported use and remaining work. Neither record modifies the selected edition or records acceptance."),
    ("result.review","Publish a review finding for subject.delivery or WIP subject.artifacts under a criterion with retained evidence."),
    ("result.reviews","Compare published findings with subject.delivery or proposed subject.artifacts. See changed files, governing brief, evidence and findings at issue. For an edition, operator_review_history separately lists each operator’s decision, reviewed_brief if recorded, and the brief current then. Optionally select one finding."),
    ("result.prior_checks","Find prior receiving runs visible to you before this delivery was issued. Omit file for full-edition runs on the identical set of revisions. Choose one exact issued file revision to find runs that staged it, even alongside different files or on a dispatch slip. Returns original editions, checking choices, purposes and receipts; inspect a run receipt to see what the command executed."),
    ("result.deliver","Issue a reviewed package of exact asset:<id>@<rev> handles (or same-turn \"$a1\" aliases from asset.save/asset.register) with scope, supported_use, evidence, and remaining (pair claimed_complete with wait or stop)."),
    ("human.request","Ask a human for an action or observation outside the workspace. Name the action and what you need back. You can attach exact files or issued deliveries with their files, supported use and remaining work. Human reports arrive as user_message. Taking or releasing the request without a report produces human_request_progress. Stay ready while independent work remains. When you need this particular return, wait.on_events accepts its exact edition or its \"$a1\" same-turn alias."),
    ("human.issue_packet","Give the recipient of your existing open or taken human request a finished or revised delivery. Replace its files together with edition-specific instructions; the human's original action, claim and reports are preserved."),
    ("human.requests","Look up outside steps already requested by any persona in this activity. Lists current request editions, titles, requesters, status and human holders; set include_closed to see reported outcomes and withdrawals as well. status_unavailable_count, when present, counts other known requests whose status cannot be read; it is activity-wide, not part of the page. Select an exact revision for instructions, attachments or its latest report. Listing does not send a reminder or change anyone's wait."),
    ("human.withdraw","Withdraw your own open request for human action by its exact current revision. A request already taken by a human must be discussed with that person."),
    ("workcell.dispatch","Delegate a slice to an enrolled workcell (`auto` to pick the healthiest idle surface via portfolio spread, or explicit: gemini_web_tasks, gemini_web_chat, gemini_web_notebook, gemini_web_agent, antigravity, gemini_cli, opencode, claude, codex, or configured custom ACP agent) with mode ('task'|'chat'|'notebook'|'agent'|'planning') and optional model."),
    ("workcell.answer_consultation","Answer a pending mid-task consultation listed in tray_2_commission.delegated_workcells.pending_consultations in your own persona voice."),
    ("workcell.cancel","Cancel an active delegated specialist workcell task with a recorded reason."),
    ("workcell.status","Inspect active/completed delegated workcell tasks and mid-task consultations in this activity."),
];

fn schema<T: JsonSchema>() -> Result<Value> {
    let mut value = serde_json::to_value(schema_for!(T))?;
    if let Some(obj) = value.as_object_mut() {
        obj.remove("$schema");
        obj.remove("title");
    }
    Ok(value)
}
pub(super) fn summary(name: &str, purpose: &str) -> Value {
    let mut tool = json!({"name":name,"purpose":purpose});
    if let Some(rule) = maintenance::descriptor(name) {
        tool["maintenance"] = rule;
    }
    tool
}

static TOOL_DESCRIPTOR_CACHE: std::sync::OnceLock<
    std::collections::HashMap<&'static str, std::result::Result<Value, String>>,
> = std::sync::OnceLock::new();

pub fn describe_cached_ref(name: &str) -> Result<&'static Value> {
    let map = TOOL_DESCRIPTOR_CACHE.get_or_init(|| {
        let mut m = std::collections::HashMap::with_capacity(NAMES.len());
        for &(n, _) in NAMES {
            let res = describe_uncached(n).map_err(|e| e.to_string());
            m.insert(n, res);
        }
        m
    });
    match map.get(name) {
        Some(Ok(v)) => Ok(v),
        Some(Err(msg)) => Err(failure(msg.clone())),
        None => Err(failure(format!("unknown tool {name}"))),
    }
}

pub fn describe(name: &str) -> Result<Value> {
    describe_cached_ref(name).cloned()
}

fn describe_uncached(name: &str) -> Result<Value> {
    let purpose = NAMES
        .iter()
        .find(|(n, _)| *n == name)
        .ok_or_else(|| failure(format!("unknown tool {name}")))?
        .1;
    let inputs = match name {
        "tools.search" | "history.search" | "development.search" | "work.outcomes" | "work.deliveries" => schema::<Search>()?,
        "experience.search" => schema::<ExperienceQuery>()?,
        "experience.images" => schema::<super::visual_history::Query>()?,
        "asset.list" => schema::<super::discovery::FolderQuery>()?,
        "asset.search" => schema::<super::discovery::Catalog>()?,
        "asset.history" | "asset.deliveries" => schema::<super::asset_history::Lookup>()?,
        "asset.find" => schema::<super::discovery::FindText>()?,
        "asset.zip_members" => schema::<super::issued_zip::Members>()?,
        "asset.read_zip_text" => schema::<super::issued_zip::MemberText>()?,
        "asset.compare_zips" => schema::<super::issued_zip::RegisteredQuery>()?,
        "asset.feedback" => schema::<super::asset_feedback::Feedback>()?,
        "asset.feedback_history" => schema::<super::asset_feedback::History>()?,
        "tools.describe" => schema::<Describe>()?,
        "relationship.contacts" => schema::<super::relationships::Page>()?,
        "relationship.history" => schema::<super::relationships::History>()?,
        "relationship.record" => schema::<super::relationships::Note>()?,
        "relationship.retire" => schema::<super::relationships::Retire>()?,
        "development.update" => schema::<super::development::Update>()?,
        "development.close" => schema::<super::development::Close>()?,
        "persona.initialize" => schema::<protocol::InitializeModel>()?,
        "persona.read" | "asset.read" => schema::<Read>()?,
        "persona.revision_uses" => schema::<super::revision_uses::Query>()?,
        "persona.paths" => schema::<super::character_paths::Query>()?,
        "command.install" => schema::<super::commands::Install>()?,
        "command.run" => schema::<super::commands::Run>()?,
        "command.local" => schema::<super::commands::local::Run>()?,
        "web.fetch" => schema::<super::web::Fetch>()?,
        "web.search" => schema::<super::web_search::Search>()?,
        "web.browse" => schema::<super::web_browse::Browse>()?,
        "workspace.open" => schema::<super::workspace::open::Open>()?,
        "workspace.bundle" => schema::<super::workspace::bundle::Bundle>()?,
        "command.history" => schema::<super::commands::History>()?,
        "persona.patch" => schema::<protocol::PatchModel>()?,
        "persona.replay_input" => schema::<ReplayInput>()?,
        "persona.assess" => schema::<AssessModel>()?,
        "persona.create" => schema::<CreatePersona>()?,
        "asset.save" => schema::<Save>()?,
        "asset.register" => schema::<Register>()?,
        "geometry.install" => schema::<super::geometry::Install>()?,
        "geometry.render" => schema::<super::geometry::Render>()?,
        "geometry.profile_stl" => schema::<super::geometry::profile::Profile>()?,
        "geometry.inspect_stl" => schema::<super::geometry::Inspect>()?,
        "geometry.history" => schema::<super::geometry::history::Lookup>()?,
        "asset.import" => schema::<Import>()?,
        "asset.organize" => schema::<AssetMetadata>()?,
        "image.read" => schema::<ImageRead>()?,
        "image.render_svg" => schema::<RenderSvg>()?,
        "document.print_html" => schema::<super::html_print::PrintHtml>()?,
        "document.render_pdf" => schema::<RenderPdf>()?,
        "compute.inspect" => schema::<InspectProgram>()?,
        "compute.run" => schema::<Compute>()?,
        "workspace.list" => schema::<ListDirectory>()?,
        "workspace.write" => schema::<WorkspaceWrite>()?,
        "workspace.edit" => schema::<WorkspaceEdit>()?,
        "workspace.find" => schema::<WorkspaceFind>()?,
        "peer.message" => schema::<Message>()?,
        "peer.invite" => schema::<Invite>()?,
        "peer.respond" => schema::<Respond>()?,
        "work.commitment" => schema::<Commitment>()?,
        "work.agreements" => schema::<super::agreements::Lookup>()?,
        "work.propose_agreement" => schema::<super::agreements::Proposal>()?,
        "work.agreement_position" => schema::<super::agreements::Response>()?,
        "work.leave" => schema::<super::membership::Leave>()?,
        "work.assume" => schema::<super::membership::TakeResponsibility>()?,
        "work.handoff" => schema::<super::handoff::Handoff>()?,
        "work.outcome" => schema::<Outcome>()?,
        "work.request" => schema::<RequestWork>()?,
        "work.requests" => schema::<super::activity_requests::Query>()?,
        "work.briefs" => schema::<super::briefs::Query>()?,
        "work.sources" => schema::<super::activity_sources::Query>()?,
        "work.respond" => schema::<super::activity_requests::Correspond>()?,
        "result.review" => schema::<super::package_review::Review>()?,
        "result.reviews" => schema::<super::package_review::Lookup>()?,
        "result.after_issue" => schema::<super::package_review::after_issue::Query>()?,
        "result.prior_checks" => schema::<super::activity_sources::PriorChecks>()?,
        "result.deliver" => schema::<Deliver>()?,
        "human.requests" => schema::<super::human_requests::register::Lookup>()?,
        "human.request" => schema::<super::human_requests::Request>()?,
        "human.issue_packet" => schema::<super::human_requests::packet::Issue>()?,
        "human.withdraw" => schema::<super::human_requests::Withdraw>()?,
        "workcell.dispatch" => schema::<super::workcell::WorkcellDispatchInput>()?,
        "workcell.answer_consultation" => schema::<super::workcell::WorkcellAnswerConsultationInput>()?,
        "workcell.cancel" => schema::<super::workcell::WorkcellCancelInput>()?,
        "workcell.status" => schema::<super::workcell::WorkcellStatusReadInput>()?,
        _ => return Err(failure("missing tool schema")),
    };
    let mut tool = summary(name, purpose);
    tool["inputs"] = inputs;
    Ok(tool)
}

const RESULT_REVIEW_SUBJECT_HINT: &str = " (Expected subject JSON object, e.g. {\"delivery\":\"delivery:<id>@<rev>\"} or {\"artifacts\":[\"asset:<id>@<rev>\"]}; bare handle strings are also accepted.)";
const PEGBOARD_SHAPE_HINT: &str = " (pegboard must be omitted/null or an object {\"purpose\": \"...\", ...}, NOT a boolean.)";
const PEER_MESSAGE_TO_HINT: &str = " (peer.message requires \"to\": \"<active_peer_id>\" (additional recipients go in \"cc\": [...]); to reply to the human requester, use top-level \"reply\" instead of peer.message.)";
const QUALIFICATIONS_ARRAY_HINT: &str = " (qualifications must be a JSON array of strings, e.g. [\"...\"] or [], NOT a bare string.)";
const WEB_FETCH_EXPECT_HINT: &str = " (web.fetch expect only accepts \"pdf\", \"html\", \"zip\", \"png\", \"jpeg\", \"gif\", or \"webp\" — omit \"expect\" or set it to null for JSON, plain text, or API responses.)";

pub fn validate(name: &str, value: &Value) -> Result<()> {
    validate_input(name, value).map_err(|error| {
        // The typed decoder remains authoritative. On a shape error only,
        // explain it using the same field names the persona can discover.
        if error.is::<serde_json::Error>() {
            let subject_hint_needed = |text: &str| {
                if !matches!(name, "result.review" | "result.reviews") {
                    return false;
                }
                if text.contains("subject") {
                    return true;
                }
                let path_mentions_subject = |e: serde_path_to_error::Error<serde_json::Error>| {
                    e.path().to_string().contains("subject")
                        || e.inner().to_string().contains("subject")
                };
                match name {
                    "result.review" => serde_path_to_error::deserialize::<
                        _,
                        super::package_review::Review,
                    >(value.clone())
                    .err()
                    .is_some_and(path_mentions_subject),
                    "result.reviews" => serde_path_to_error::deserialize::<
                        _,
                        super::package_review::Lookup,
                    >(value.clone())
                    .err()
                    .is_some_and(path_mentions_subject),
                    _ => false,
                }
            };
            let pegboard_hint_needed = |text: &str| {
                if !matches!(
                    name,
                    "asset.save" | "asset.register" | "asset.import" | "asset.organize"
                ) {
                    return false;
                }
                if text.contains("input.pegboard") || text.contains("PegboardMeta") {
                    return true;
                }
                let path_mentions_pegboard =
                    |e: serde_path_to_error::Error<serde_json::Error>| {
                        let path = e.path().to_string();
                        path == "pegboard"
                            || path.starts_with("pegboard.")
                            || e.inner().to_string().contains("PegboardMeta")
                    };
                match name {
                    "asset.save" => serde_path_to_error::deserialize::<_, Save>(value.clone())
                        .err()
                        .is_some_and(path_mentions_pegboard),
                    "asset.register" => {
                        serde_path_to_error::deserialize::<_, Register>(value.clone())
                            .err()
                            .is_some_and(path_mentions_pegboard)
                    }
                    "asset.import" => serde_path_to_error::deserialize::<_, Import>(value.clone())
                        .err()
                        .is_some_and(path_mentions_pegboard),
                    "asset.organize" => {
                        serde_path_to_error::deserialize::<_, AssetMetadata>(value.clone())
                            .err()
                            .is_some_and(path_mentions_pegboard)
                    }
                    _ => false,
                }
            };
            let peer_message_to_hint_needed = |text: &str| {
                if name != "peer.message" {
                    return false;
                }
                text.contains("input.to is required")
                    || text.contains("missing field `to`")
                    || value
                        .as_object()
                        .is_some_and(|obj| obj.get("to").is_none_or(Value::is_null))
            };
            let qualifications_hint_needed = |text: &str| {
                if !matches!(name, "asset.save" | "asset.register" | "asset.import") {
                    return false;
                }
                let non_array_non_null = value
                    .as_object()
                    .and_then(|obj| obj.get("qualifications"))
                    .is_some_and(|v| !v.is_array() && !v.is_null());
                if !non_array_non_null {
                    return false;
                }
                if text.contains("input.qualifications") {
                    return true;
                }
                let path_is_qualifications =
                    |e: serde_path_to_error::Error<serde_json::Error>| {
                        e.path().to_string() == "qualifications"
                    };
                match name {
                    "asset.save" => serde_path_to_error::deserialize::<_, Save>(value.clone())
                        .err()
                        .is_some_and(path_is_qualifications),
                    "asset.register" => {
                        serde_path_to_error::deserialize::<_, Register>(value.clone())
                            .err()
                            .is_some_and(path_is_qualifications)
                    }
                    "asset.import" => serde_path_to_error::deserialize::<_, Import>(value.clone())
                        .err()
                        .is_some_and(path_is_qualifications),
                    _ => false,
                }
            };
            let web_fetch_expect_hint_needed = |text: &str| {
                if name != "web.fetch" {
                    return false;
                }
                if text.contains("input.expect") {
                    return true;
                }
                serde_path_to_error::deserialize::<_, super::web::Fetch>(value.clone())
                    .err()
                    .is_some_and(|e| {
                        let path = e.path().to_string();
                        path == "expect" || path.starts_with("expect.")
                    })
            };
            let append_hints = |msg: &mut String| {
                if subject_hint_needed(msg.as_str()) {
                    msg.push_str(RESULT_REVIEW_SUBJECT_HINT);
                }
                if pegboard_hint_needed(msg.as_str()) {
                    msg.push_str(PEGBOARD_SHAPE_HINT);
                }
                if peer_message_to_hint_needed(msg.as_str()) {
                    msg.push_str(PEER_MESSAGE_TO_HINT);
                }
                if qualifications_hint_needed(msg.as_str()) {
                    msg.push_str(QUALIFICATIONS_ARRAY_HINT);
                }
                if web_fetch_expect_hint_needed(msg.as_str()) {
                    msg.push_str(WEB_FETCH_EXPECT_HINT);
                }
            };
            if let Ok(tool) = describe_cached_ref(name) {
                let schema = &tool["inputs"];
                let issues = crate::schema_diagnostics::issues(schema, schema, value, "input");
                if !issues.is_empty() {
                    let mut msg = issues.join("; ");
                    append_hints(&mut msg);
                    return failure(msg);
                }
            }
            let mut err_msg = error.to_string();
            let base_len = err_msg.len();
            append_hints(&mut err_msg);
            if err_msg.len() > base_len {
                return failure(err_msg);
            }
        }
        error
    })
}

fn validate_input(name: &str, value: &Value) -> Result<()> {
    fn parse<T: serde::de::DeserializeOwned>(value: &Value) -> Result<()> {
        serde_json::from_value::<T>(value.clone())?;
        Ok(())
    }
    match name {
        "experience.images" => {
            let query: super::visual_history::Query = serde_json::from_value(value.clone())?;
            query.expression().map(|_| ())
        }
        "experience.search" => {
            let query: ExperienceQuery = serde_json::from_value(value.clone())?;
            query.expression()?;
            Ok(())
        }
        "tools.search" | "history.search" | "development.search" | "work.outcomes" | "work.deliveries" => {
            let x: Search = serde_json::from_value(value.clone())?;
            if x.page_size == 0 {
                return Err(failure("page size must be positive"));
            }
            let _ = SearchMatcher::compile(&x)?;
            Ok(())
        }
        "tools.describe" => {
            let x: Describe = serde_json::from_value(value.clone())?;
            for name in x.names {
                describe(&name)?;
            }
            Ok(())
        }
        "asset.list" => parse::<super::discovery::FolderQuery>(value),
        "asset.search" => parse::<super::discovery::Catalog>(value),
        "asset.history" | "asset.deliveries" => parse::<super::asset_history::Lookup>(value),
        "asset.find" => parse::<super::discovery::FindText>(value),
        "asset.zip_members" => parse::<super::issued_zip::Members>(value),
        "asset.read_zip_text" => parse::<super::issued_zip::MemberText>(value),
        "asset.compare_zips" => serde_json::from_value::<super::issued_zip::RegisteredQuery>(value.clone())?.validate(),
        "asset.feedback" => parse::<super::asset_feedback::Feedback>(value),
        "asset.feedback_history" => parse::<super::asset_feedback::History>(value),
        "relationship.contacts" => parse::<super::relationships::Page>(value),
        "relationship.history" => parse::<super::relationships::History>(value),
        "relationship.record" => parse::<super::relationships::Note>(value),
        "relationship.retire" => parse::<super::relationships::Retire>(value),
        "development.update" => parse::<super::development::Update>(value),
        "development.close" => parse::<super::development::Close>(value),
        "persona.initialize" => parse::<protocol::InitializeModel>(value),
        "persona.read" | "asset.read" => {
            let r: Read = serde_json::from_value(value.clone())?;
            if let (Some(start), Some(end)) = (r.start, r.end) {
                if start > end {
                    return Err(failure(format!(
                        "read byte range start ({start}) must not exceed end ({end})"
                    )));
                }
            }
            Ok(())
        }
        "persona.revision_uses" => parse::<super::revision_uses::Query>(value),
        "persona.paths" => parse::<super::character_paths::Query>(value),
        "command.install" => parse::<super::commands::Install>(value),
        "command.run" => {
            let run: super::commands::Run = serde_json::from_value(value.clone())?;
            super::commands::validate_run_timeout(run.timeout_seconds)?;
            super::commands::check_run_paths(&run.arguments, &run.files, &run.outputs)
        }
        "command.local" => {
            let run: super::commands::local::Run = serde_json::from_value(value.clone())?;
            run.validate_program()?;
            super::commands::local::validate_timeout_seconds(run.timeout_seconds)?;
            if run.stdin.is_some() && run.stdin_text.is_some() {
                return Err(failure("Specify either stdin or stdin_text, not both"));
            }
            Ok(())
        }
        "web.fetch" => serde_json::from_value::<super::web::Fetch>(value.clone())?.validate().map(|_| ()),
        "web.search" => serde_json::from_value::<super::web_search::Search>(value.clone())?.validate(),
        "web.browse" => serde_json::from_value::<super::web_browse::Browse>(value.clone())?.validate(),
        "workspace.open" => {
            let open: super::workspace::open::Open = serde_json::from_value(value.clone())?;
            for src in &open.paths {
                if let super::workspace::open::Source::Range { start, end, .. } = src {
                    if start > end {
                        return Err(failure(format!(
                            "workspace.open range start ({start}) must not exceed end ({end})"
                        )));
                    }
                    let span = end.saturating_sub(*start);
                    if span > super::workspace::open::MAX_TOTAL_OPEN_BYTES {
                        return Err(failure(format!(
                            "workspace.open range ({span} B) exceeds the {} B cap",
                            super::workspace::open::MAX_TOTAL_OPEN_BYTES
                        )));
                    }
                }
            }
            Ok(())
        }
        "workspace.bundle" => serde_json::from_value::<super::workspace::bundle::Bundle>(value.clone())?.validate(),
        "command.history" => {
            let history: super::commands::History = serde_json::from_value(value.clone())?;
            if history.page_size == 0 {
                return Err(failure("Choose a positive page size"));
            }
            Ok(())
        }
        "persona.patch" => {
            let x: protocol::PatchModel = serde_json::from_value(value.clone())?;
            x.patch.validate_pinned_expected().map_err(failure)?;
            Ok(())
        }
        "persona.replay_input" => parse::<ReplayInput>(value),
        "persona.assess" => {
            let assess: AssessModel = serde_json::from_value(value.clone())?;
            validate_assess_probes(&assess.probes)
        }
        "persona.create" => parse::<CreatePersona>(value),
        "asset.save" => parse::<Save>(value),
        "asset.register" => parse::<Register>(value),
        "geometry.install" => parse::<super::geometry::Install>(value),
        "geometry.render" => parse::<super::geometry::Render>(value),
        "geometry.profile_stl" => parse::<super::geometry::profile::Profile>(value),
        "geometry.inspect_stl" => parse::<super::geometry::Inspect>(value),
        "geometry.history" => parse::<super::geometry::history::Lookup>(value),
        "asset.import" => parse::<Import>(value),
        "asset.organize" => parse::<AssetMetadata>(value),
        "image.read" => parse::<ImageRead>(value),
        "image.render_svg" => parse::<RenderSvg>(value),
        "document.print_html" => parse::<super::html_print::PrintHtml>(value),
        "document.render_pdf" => {
            let pdf: RenderPdf = serde_json::from_value(value.clone())?;
            if pdf.page == 0 {
                return Err(failure("document.render_pdf page must be at least 1"));
            }
            Ok(())
        }
        "compute.inspect" => parse::<InspectProgram>(value),
        "compute.run" => parse::<Compute>(value),
        "workspace.list" => {
            let page: ListDirectory = serde_json::from_value(value.clone())?;
            if page.page_size == 0 || page.directory.trim().is_empty() {
                return Err(failure("Choose a directory and positive page size"));
            }
            super::workspace::validate_relative_subpath(&page.directory)?;
            if let Some(depth) = page.max_depth {
                if depth == 0 || depth > super::workspace::MAX_WALK_DEPTH {
                    return Err(failure(format!(
                        "workspace.list max_depth must be between 1 and {} (got {depth})",
                        super::workspace::MAX_WALK_DEPTH
                    )));
                }
            }
            Ok(())
        }
        "workspace.write" => {
            let w: WorkspaceWrite = serde_json::from_value(value.clone())?;
            super::workspace::normalize_relative_path(&w.path)?;
            Ok(())
        }
        "workspace.edit" => {
            let e: WorkspaceEdit = serde_json::from_value(value.clone())?;
            if e.old_text.is_empty() {
                return Err(failure("workspace.edit requires non-empty old_text"));
            }
            super::workspace::normalize_relative_path(&e.path)?;
            Ok(())
        }
        "workspace.find" => {
            let f: WorkspaceFind = serde_json::from_value(value.clone())?;
            if f.query.is_empty() {
                return Err(failure("workspace.find requires a non-empty query"));
            }
            if f.max_matches == 0 || f.max_matches > super::workspace::MAX_FIND_MATCHES {
                return Err(failure(format!(
                    "workspace.find max_matches must be between 1 and {} (got {})",
                    super::workspace::MAX_FIND_MATCHES,
                    f.max_matches
                )));
            }
            if let Some(ref prefix) = f.path_prefix {
                super::workspace::validate_relative_subpath(prefix)?;
            }
            if f.regex {
                regex::RegexBuilder::new(&f.query)
                    .size_limit(SEARCH_REGEX_SIZE_LIMIT)
                    .build()?;
            }
            Ok(())
        }
        "peer.message" => {
            let msg: Message = serde_json::from_value(value.clone())?;
            if msg.to.trim() == "*" || msg.cc.iter().any(|r| r.trim() == "*") {
                return Err(failure(
                    "Broadcast addressing (\"*\") is not supported; address specific peer persona IDs in to/cc (use top-level reply for the user)",
                ));
            }
            Ok(())
        }
        "peer.invite" => parse::<Invite>(value),
        "peer.respond" => parse::<Respond>(value),
        "work.commitment" => parse::<Commitment>(value),
        "work.agreements" => parse::<super::agreements::Lookup>(value),
        "work.propose_agreement" => parse::<super::agreements::Proposal>(value),
        "work.agreement_position" => parse::<super::agreements::Response>(value),
        "work.leave" => parse::<super::membership::Leave>(value),
        "work.assume" => parse::<super::membership::TakeResponsibility>(value),
        "work.handoff" => parse::<super::handoff::Handoff>(value),
        "work.outcome" => parse::<Outcome>(value),
        "work.request" => parse::<RequestWork>(value),
        "work.requests" => parse::<super::activity_requests::Query>(value),
        "work.briefs" => { let q: super::briefs::Query = serde_json::from_value(value.clone())?; q.expression().map(|_| ()) },
        "work.sources" => parse::<super::activity_sources::Query>(value),
        "work.respond" => parse::<super::activity_requests::Correspond>(value),
        "result.review" => parse::<super::package_review::Review>(value),
        "result.reviews" => parse::<super::package_review::Lookup>(value),
        "result.after_issue" => parse::<super::package_review::after_issue::Query>(value),
        "result.prior_checks" => parse::<super::activity_sources::PriorChecks>(value),
        "result.deliver" => {
            let delivery: Deliver = serde_json::from_value(value.clone())?;
            delivery.validate_dispatches()
        }
        "human.requests" => parse::<super::human_requests::register::Lookup>(value),
        "human.request" => parse::<super::human_requests::Request>(value),
        "human.issue_packet" => parse::<super::human_requests::packet::Issue>(value),
        "human.withdraw" => parse::<super::human_requests::Withdraw>(value),
        "workcell.dispatch" => parse::<super::workcell::WorkcellDispatchInput>(value),
        "workcell.answer_consultation" => parse::<super::workcell::WorkcellAnswerConsultationInput>(value),
        "workcell.cancel" => parse::<super::workcell::WorkcellCancelInput>(value),
        "workcell.status" => parse::<super::workcell::WorkcellStatusReadInput>(value),
        _ => Err(failure(format!("unknown tool {name}"))),
    }
}

pub fn is_external(name: &str) -> bool {
    matches!(
        name,
        "command.install" | "command.run" | "command.local" | "web.fetch" | "web.search" | "web.browse" | "compute.inspect" | "compute.run" | "geometry.install" | "geometry.render" | "geometry.inspect_stl" | "geometry.profile_stl" | "workspace.list" | "workspace.write" | "workspace.edit" | "workspace.find" | "workspace.open" | "workspace.bundle" | "asset.import" | "image.read" | "image.render_svg" | "document.print_html" | "document.render_pdf" | "persona.assess"
    )
}

pub fn matches(search: &Search, text: &str) -> Result<bool> {
    static MATCHER_CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<(bool, String), SearchMatcher>>,
    > = std::sync::OnceLock::new();

    let cache = MATCHER_CACHE.get_or_init(|| {
        std::sync::Mutex::new(std::collections::HashMap::with_capacity(
            SEARCH_MATCHER_CACHE_LIMIT,
        ))
    });
    let key = (search.regex, search.query.clone());
    if let Some(matcher) = cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .cloned()
    {
        return Ok(matcher.is_match(text));
    }
    let compiled = SearchMatcher::compile(search)?;
    let matched = compiled.is_match(text);
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() >= SEARCH_MATCHER_CACHE_LIMIT {
        guard.clear();
    }
    guard.insert(key, compiled);
    Ok(matched)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_asset_save_and_register_pegboard_boolean_returns_shape_hint() {
        let save_err = validate(
            "asset.save",
            &json!({
                "path": "scripts/check.py",
                "text": "print('ok')\n",
                "pegboard": true,
            }),
        )
        .expect_err("pegboard: true on asset.save must be rejected")
        .to_string();
        assert!(
            save_err.contains("pegboard")
                && save_err.contains(r#"{"purpose": "...", ...}"#)
                && save_err.contains("NOT a boolean"),
            "expected pegboard shape hint on asset.save, got: {save_err}"
        );

        let register_err = validate(
            "asset.register",
            &json!({
                "reference": "object:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                "path": "scripts/check.py",
                "pegboard": true,
            }),
        )
        .expect_err("pegboard: true on asset.register must be rejected")
        .to_string();
        assert!(
            register_err.contains("pegboard")
                && register_err.contains(r#"{"purpose": "...", ...}"#)
                && register_err.contains("NOT a boolean"),
            "expected pegboard shape hint on asset.register, got: {register_err}"
        );

        // Unrelated shape errors on asset.save must not emit the pegboard hint.
        let unrelated_err = validate(
            "asset.save",
            &json!({
                "path": "scripts/check.py",
                "text": "print('ok')\n",
                "unexpected_key": 1,
            }),
        )
        .expect_err("unknown field on asset.save must be rejected")
        .to_string();
        assert!(
            !unrelated_err.contains("NOT a boolean"),
            "did not expect pegboard shape hint on unrelated error: {unrelated_err}"
        );
    }

    #[test]
    fn validate_peer_message_missing_to_with_cc_returns_actionable_hint() {
        let err = validate(
            "peer.message",
            &json!({
                "cc": ["veritas"],
                "text": "Please review my draft.",
            }),
        )
        .expect_err("peer.message without required `to` must be rejected")
        .to_string();
        assert!(
            err.contains(
                r#"peer.message requires "to": "<active_peer_id>" (additional recipients go in "cc": [...]); to reply to the human requester, use top-level "reply" instead of peer.message."#
            ),
            "expected peer.message `to` hint, got: {err}"
        );

        validate(
            "peer.message",
            &json!({
                "to": "veritas",
                "cc": ["sage"],
                "text": "Please review my draft.",
            }),
        )
        .unwrap();

        let other_err = validate(
            "peer.message",
            &json!({
                "to": "veritas",
                "text": 123,
            }),
        )
        .expect_err("non-string text on peer.message must be rejected")
        .to_string();
        assert!(
            !other_err.contains(r#"peer.message requires "to""#),
            "did not expect missing-`to` hint on unrelated peer.message error: {other_err}"
        );
    }

    #[test]
    fn validate_asset_qualifications_non_array_returns_array_hint() {
        let save_err = validate(
            "asset.save",
            &json!({
                "path": "notes/analysis.md",
                "text": "findings\n",
                "qualifications": "verified against local run",
            }),
        )
        .expect_err("string qualifications on asset.save must be rejected")
        .to_string();
        assert!(
            save_err.contains("qualifications")
                && save_err.contains("JSON array of strings")
                && save_err.contains("NOT a bare string"),
            "expected qualifications array hint on asset.save, got: {save_err}"
        );

        let register_err = validate(
            "asset.register",
            &json!({
                "reference": "object:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                "path": "notes/analysis.md",
                "qualifications": "preliminary",
            }),
        )
        .expect_err("string qualifications on asset.register must be rejected")
        .to_string();
        assert!(
            register_err.contains("JSON array of strings"),
            "expected qualifications array hint on asset.register, got: {register_err}"
        );

        let import_err = validate(
            "asset.import",
            &json!({
                "host_path": "notes/analysis.md",
                "path": "notes/analysis.md",
                "qualifications": "preliminary",
            }),
        )
        .expect_err("string qualifications on asset.import must be rejected")
        .to_string();
        assert!(
            import_err.contains("JSON array of strings"),
            "expected qualifications array hint on asset.import, got: {import_err}"
        );

        // Valid array qualifications succeed.
        validate(
            "asset.save",
            &json!({
                "path": "notes/analysis.md",
                "text": "findings\n",
                "qualifications": ["verified against local run"],
            }),
        )
        .unwrap();

        // Unrelated errors and null qualifications must not emit the bare-string array hint.
        let unrelated_err = validate(
            "asset.save",
            &json!({
                "path": "notes/analysis.md",
                "text": "findings\n",
                "qualifications": ["ok"],
                "unexpected_key": 1,
            }),
        )
        .expect_err("unknown field on asset.save must be rejected")
        .to_string();
        assert!(
            !unrelated_err.contains("NOT a bare string"),
            "did not expect qualifications hint on unrelated error: {unrelated_err}"
        );

        let null_err = validate(
            "asset.save",
            &json!({
                "path": "notes/analysis.md",
                "text": "findings\n",
                "qualifications": null,
            }),
        )
        .expect_err("null qualifications on asset.save must be rejected")
        .to_string();
        assert!(
            !null_err.contains("NOT a bare string"),
            "did not expect non-array/non-null qualifications hint for null: {null_err}"
        );
    }

    #[test]
    fn validate_web_fetch_invalid_expect_returns_actionable_hint() {
        let json_expect_err = validate(
            "web.fetch",
            &json!({
                "url": "https://example.com/api/data.json",
                "expect": "json",
            }),
        )
        .expect_err("expect: \"json\" on web.fetch must be rejected")
        .to_string();
        assert!(
            json_expect_err.contains("web.fetch expect only accepts")
                && json_expect_err.contains("omit \"expect\" or set it to null for JSON"),
            "expected web.fetch expect hint, got: {json_expect_err}"
        );

        // Valid shapes: omitted expect, null expect, and supported binary/HTML signature.
        validate(
            "web.fetch",
            &json!({
                "url": "https://example.com/api/data.json",
            }),
        )
        .unwrap();
        validate(
            "web.fetch",
            &json!({
                "url": "https://example.com/api/data.json",
                "expect": null,
            }),
        )
        .unwrap();
        validate(
            "web.fetch",
            &json!({
                "url": "https://example.com/report.pdf",
                "expect": "pdf",
            }),
        )
        .unwrap();

        // Unrelated shape error on web.fetch must not emit the expect hint.
        let unrelated_err = validate(
            "web.fetch",
            &json!({
                "url": "https://example.com/report.pdf",
                "expect": "pdf",
                "unexpected_key": 1,
            }),
        )
        .expect_err("unknown field on web.fetch must be rejected")
        .to_string();
        assert!(
            !unrelated_err.contains("web.fetch expect only accepts"),
            "did not expect web.fetch expect hint on unrelated error: {unrelated_err}"
        );
    }

    #[test]
    fn search_matcher_precompiles_regex_and_case_insensitive_substrings() {
        let sub = Search {
            query: "Hello".to_owned(),
            regex: false,
            offset: 0,
            page_size: 20,
        };
        let sub_m = sub.matcher().expect("compile substring");
        assert!(sub_m.is_match("say HELLO world"));
        assert!(!sub_m.is_match("goodbye"));
        assert!(matches(&sub, "say HELLO world").unwrap());

        let re = Search {
            query: r"item-\d+".to_owned(),
            regex: true,
            offset: 0,
            page_size: 20,
        };
        let re_m = SearchMatcher::compile(&re).expect("compile regex");
        assert!(re_m.is_match("found item-42 here"));
        assert!(!re_m.is_match("found item-abc here"));
        assert!(matches(&re, "found item-42 here").unwrap());

        let bad_re = Search {
            query: "[unclosed".to_owned(),
            regex: true,
            offset: 0,
            page_size: 20,
        };
        assert!(SearchMatcher::compile(&bad_re).is_err());
    }

    #[test]
    fn validate_input_enforces_range_and_path_bounds() {
        // document.render_pdf page >= 1
        assert!(validate("document.render_pdf", &json!({"reference": "object:aa", "page": 0})).is_err());
        assert!(validate("document.render_pdf", &json!({"reference": "object:aa", "page": 1})).is_ok());

        // command.history page_size >= 1
        assert!(validate("command.history", &json!({"page_size": 0})).is_err());
        assert!(validate("command.history", &json!({"page_size": 10})).is_ok());

        // workspace.list path traversal & max_depth bounds
        assert!(validate("workspace.list", &json!({"directory": "../etc"})).is_err());
        assert!(validate("workspace.list", &json!({"directory": "/etc"})).is_err());
        assert!(validate("workspace.list", &json!({"directory": ".", "recursive": true, "max_depth": 0})).is_err());
        assert!(validate("workspace.list", &json!({"directory": ".", "recursive": true, "max_depth": 65})).is_err());
        assert!(validate("workspace.list", &json!({"directory": ".", "recursive": true, "max_depth": 4})).is_ok());

        // workspace.write & workspace.edit relative path bounds
        assert!(validate("workspace.write", &json!({"path": "../escape.txt", "text": "x"})).is_err());
        assert!(validate("workspace.write", &json!({"path": "/tmp/abs.txt", "text": "x"})).is_err());
        assert!(validate("workspace.write", &json!({"path": "dir/ok.txt", "text": "x"})).is_ok());
        assert!(validate("workspace.edit", &json!({"path": "../escape.txt", "old_text": "a", "new_text": "b"})).is_err());
        assert!(validate("workspace.edit", &json!({"path": "ok.txt", "old_text": "", "new_text": "b"})).is_err());
        assert!(validate("workspace.edit", &json!({"path": "ok.txt", "old_text": "a", "new_text": "b"})).is_ok());

        // workspace.find max_matches & path_prefix bounds
        assert!(validate("workspace.find", &json!({"query": "x", "max_matches": 0})).is_err());
        assert!(validate("workspace.find", &json!({"query": "x", "max_matches": 101})).is_err());
        assert!(validate("workspace.find", &json!({"query": "x", "path_prefix": "../outside"})).is_err());
        assert!(validate("workspace.find", &json!({"query": "x", "path_prefix": "src", "max_matches": 50})).is_ok());

        // command.local & command.run timeout caps & stdin conflict
        assert!(validate("command.local", &json!({"program": "echo", "timeout_seconds": 0})).is_err());
        assert!(validate("command.local", &json!({"program": "echo", "timeout_seconds": 3601})).is_err());
        assert!(validate("command.local", &json!({"program": "echo", "stdin": "object:aa", "stdin_text": "hi"})).is_err());
        assert!(validate("command.local", &json!({"program": "echo", "timeout_seconds": 60})).is_ok());
        assert!(validate("command.run", &json!({"installation": "installation:x@1", "timeout_seconds": 0})).is_err());
        assert!(validate("command.run", &json!({"installation": "installation:x@1", "timeout_seconds": 3601})).is_err());

        // asset.read & workspace.open range ordering & caps
        assert!(validate("asset.read", &json!({"reference": "object:aa", "start": 10, "end": 5})).is_err());
        assert!(validate("asset.read", &json!({"reference": "object:aa", "start": 0, "end": 10})).is_ok());
        assert!(validate("workspace.open", &json!({"paths": [{"path": "a.txt", "start": 10, "end": 5}]})).is_err());
        assert!(validate("workspace.open", &json!({"paths": [{"path": "a.txt", "start": 0, "end": 300000}]})).is_err());

        // Every tool in NAMES must produce a valid cached descriptor.
        for &(name, _) in NAMES {
            assert!(
                describe_cached_ref(name).is_ok(),
                "tool {name} missing from describe_cached_ref"
            );
        }
    }

    #[test]
    fn validate_persona_assess_enforces_probe_cap_and_deduplication() {
        // Empty probes rejected.
        let empty_err = validate(
            "persona.assess",
            &json!({
                "active_model": "deadbeef",
                "probes": [],
            }),
        )
        .expect_err("empty probes must be rejected")
        .to_string();
        assert!(empty_err.contains("at least one probe"), "{empty_err}");

        // Exactly MAX_ASSESSMENT_PROBES (12) distinct probes accepted.
        let twelve: Vec<Value> = (0..MAX_ASSESSMENT_PROBES)
            .map(|i| {
                json!({
                    "situation": format!("Distinct scenario #{i}"),
                    "probe_role": if i.is_multiple_of(2) { "target_case" } else { "counterexample_non_goal" },
                })
            })
            .collect();
        validate(
            "persona.assess",
            &json!({
                "active_model": "deadbeef",
                "probes": twelve,
            }),
        )
        .expect("12 distinct probes should pass validation");

        // Exceeding MAX_ASSESSMENT_PROBES (13) rejected.
        let thirteen: Vec<Value> = (0..=MAX_ASSESSMENT_PROBES)
            .map(|i| json!({ "situation": format!("Distinct scenario #{i}") }))
            .collect();
        let cap_err = validate(
            "persona.assess",
            &json!({
                "active_model": "deadbeef",
                "probes": thirteen,
            }),
        )
        .expect_err("more than MAX_ASSESSMENT_PROBES must be rejected")
        .to_string();
        assert!(cap_err.contains("at most 12"), "{cap_err}");

        // Exact duplicate hypothetical probes rejected.
        let dup_hyp = validate(
            "persona.assess",
            &json!({
                "active_model": "deadbeef",
                "probes": [
                    { "situation": "Same scenario", "references": ["asset:a@1"] },
                    { "situation": "Same scenario", "references": ["asset:a@1"] },
                ],
            }),
        )
        .expect_err("exact duplicate hypothetical probes must be rejected")
        .to_string();
        assert!(dup_hyp.contains("Duplicate probe"), "{dup_hyp}");

        // Exact duplicate replay probes rejected.
        let dup_replay = validate(
            "persona.assess",
            &json!({
                "active_model": "deadbeef",
                "probes": [
                    { "replay_decision": "experience:call-1@1", "references": [] },
                    { "replay_decision": "experience:call-1@1", "references": [] },
                ],
            }),
        )
        .expect_err("exact duplicate replay probes must be rejected")
        .to_string();
        assert!(dup_replay.contains("Duplicate probe"), "{dup_replay}");

        // Distinct probes with same situation but different probe_role are allowed.
        validate(
            "persona.assess",
            &json!({
                "active_model": "deadbeef",
                "probes": [
                    { "situation": "Same scenario", "probe_role": "target_case" },
                    { "situation": "Same scenario", "probe_role": "counterexample_non_goal" },
                ],
            }),
        )
        .expect("distinct probe_role probes should pass");

        // Invalid probe_role rejected.
        let bad_role = validate(
            "persona.assess",
            &json!({
                "active_model": "deadbeef",
                "probes": [{ "situation": "Case", "probe_role": "invalid_role" }],
            }),
        )
        .expect_err("invalid probe_role must be rejected")
        .to_string();
        assert!(bad_role.contains("probe_role"), "{bad_role}");
    }
}
