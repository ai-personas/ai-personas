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
    pub query: String,
    #[serde(default)]
    pub regex: bool,
    #[serde(default)]
    pub offset: usize,
    /// Result pagination, not a cumulative search allowance.
    #[serde(default = "page_size")]
    pub page_size: usize,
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
    /// Search just the event observations you actually considered for character maintenance,
    /// including tool text as it was supplied. Returns selectable decision/event pairs.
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
        if self.page_size == 0 { return Err(failure("page size must be positive")); }
        Ok(self.regex.then(|| regex::Regex::new(&self.query)).transpose()?)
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
    pub reference: String,
    /// Exact UTF-8 byte range; omitted endpoints read the full retained text.
    #[serde(default)]
    pub start: Option<usize>,
    #[serde(default)]
    pub end: Option<usize>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Save {
    /// Your chosen relative library path, including the folder structure appropriate to this work.
    pub path: String,
    pub text: String,
    /// Exact asset handle for a revision; null/omitted creates a new resource.
    #[serde(default)]
    pub base: Option<String>,
    #[serde(default)]
    pub cues: Vec<String>,
    #[serde(default)]
    pub qualifications: Vec<String>,
    #[serde(default)]
    pub resource: Option<Resource>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Resource {
    /// Free-form resource type, such as skill, guide, data, or program.
    pub kind: String,
    /// Optional exact retained handles (e.g. experience:event-<seq>@1, asset:<id>@<rev>, object:<sha256>); use [] or omit resource when none — never pass workspace file paths or tool names.
    #[serde(default)]
    pub sources: Vec<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Register {
    /// Exact object:<digest> supplied now, "$<write_op_id>" (e.g. "$w1", never literal "$op_id") of an earlier unconditional workspace.write (overwrite=true, no expected_sha256) in this same decision, or a named command/workspace output in a receipt linked from your preceding decision's observations here. For an older capture, locate and select the command.history receipt. Registration preserves those bytes, not the current host file (use asset.import to import an existing workspace file on disk directly).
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
}

fn default_true() -> bool {
    true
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
    /// Relative path inside the shared workspace (parent directories are created automatically; any #! shebang script written to any workspace path is automatically marked executable 0o755).
    pub path: String,
    /// Complete UTF-8 file contents to write atomically.
    pub text: String,
    /// Allow overwriting an existing file (default true). Unconditional writes (overwrite=true with expected_sha256 omitted) pre-store exact bytes as object:<sha256> at adoption, usable in the same decision via "$<write_op_id>" (e.g. "$w1", never literal "$op_id") in asset.register, command.local files/stdin, or document.print_html.
    #[serde(default = "default_true")]
    pub overwrite: bool,
    /// Optional exact lowercase SHA-256 of the current file on disk for optimistic concurrency. Setting expected_sha256 makes the write conditional (no same-turn "$<write_op_id>" alias; wait for the next-decision receipt).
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
    /// Exact persona ID, "user", or "*" (peer-only room broadcast to all invited/accepted peers in this activity; does NOT deliver to "user" and wakes waiting peers).
    pub to: String,
    pub text: String,
    /// Optional exact references. Omit for text alone. Linking an experience does not give the recipient your history; attaching your own relationship note shares that exact edition.
    #[serde(default)]
    pub references: Vec<String>,
    /// Optional experience:event-N@1 for the received exchange. Use its reply_targets address for this recipient, the incoming event or an exact experience you read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Invite {
    pub persona: String,
    pub contribution: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Respond {
    pub accept: bool,
    pub reason: String,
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
    pub id: Option<String>,
    pub expected_revision: Option<i64>,
    pub description: String,
    pub state: OutcomeState,
    /// Exact asset:id@revision references for produced artifacts. Object receipts
    /// belong in evidence. Use an empty list when the outcome has no asset.
    pub artifacts: Vec<String>,
    /// Optional exact retained references supporting this outcome (use [] when none yet; record free-text notes in description or assumptions).
    pub evidence: Vec<String>,
    pub remaining: Vec<String>,
    /// Working assumptions or provisional premises underlying this outcome.
    pub assumptions: Vec<String>,
    /// Prerequisite statements. These do not assign responsibility to a peer.
    /// Cite exact supporting records separately in evidence when available.
    pub dependencies: Vec<String>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeState {
    Open,
    Blocked,
    Partial,
    ClaimedComplete,
    /// Owner withdrew an existing outcome they own (requires id and expected_revision; note the reason in description or evidence with remaining empty; does not mark work complete or assign a peer).
    Withdrawn,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Deliver {
    pub title: String,
    /// Exact asset:<id>@<rev> handles (or "$<register_op_id>" such as "$a1" from an earlier same-turn asset.register/asset.save — never raw workspace file paths or literal "$op_id") forming one coherent package. Logical paths must be relative
    /// and unambiguous; exported files preserve these paths within the delivery.
    pub artifacts: Vec<String>,
    /// Optional recipient-specific slips. Choose which issued files to send unchanged and how the recipient should use them. This does not send files, request help or authorize an order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dispatches: Vec<Dispatch>,
    /// Additional exact inputs governing this release and its reviews, such as a material specification.
    #[serde(default,skip_serializing_if="Vec::is_empty")]
    pub review_inputs: Vec<String>,
    /// Optional package_review handles matching this exact file set, declared inputs, and current brief (put reviews of earlier editions in evidence).
    #[serde(default,skip_serializing_if="Vec::is_empty")]
    pub reviews: Vec<String>,
    pub scope: DeliveryScope,
    /// Intended use or scope of this package, including working or partial status if applicable.
    pub supported_use: String,
    /// Optional exact retained handles (experience:event-<seq>@1, asset:<id>@<rev>, or object:<sha256>; use [] when none — never raw workspace file paths) associated with this package.
    pub evidence: Vec<String>,
    pub remaining: Vec<String>,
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
    /// Nonempty subset of the delivery's exact asset revisions. A single file is saved unchanged; several are saved together with their issued paths.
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
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Probe {
    /// Describe a hypothetical situation, or use replay_decision for an earlier real occasion.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub situation: String,
    /// Set for a hypothetical case. Replay uses the appraisal actually supplied at that time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub appraisal: Option<crate::persona_model::Appraisal>,
    /// Optional counterfactual on a replay: an alternative appraisal of the inputs available
    /// then. Both arms use it (its prose is not sent to either arm); the recorded appraisal
    /// remains separately identified. Do not set appraisal as well.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reappraisal: Option<crate::persona_model::Appraisal>,
    /// For replay, choose only resource bodies actually supplied to that original decision.
    #[serde(default)]
    pub references: Vec<String>,
    /// An exact experience:call-ID@1 for one of your accepted, active-character decisions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_decision: Option<String>,
    /// For a candidate, also sample the same inputs with numerical inclinations omitted.
    /// A default active_model comparison already uses omission; own_baseline has no omission arm.
    #[serde(default)]
    pub include_no_character: bool,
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
    /// For active_model only. Default: omit_inclinations. With own_baseline, replay a choice that
    /// received this model's contextual outputs with the same reasoning configuration. Keep the
    /// recorded appraisal, selected evidence and any per-option inclinations in BOTH samples;
    /// substitute only your own baseline for the common outputs in the control. No reappraisal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<ActiveControl>,
    pub probes: Vec<Probe>,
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
}

pub const NAMES: &[(&str,&str)] = &[
    ("command.install","Install a portable sandboxed WASI/WASM runtime for command.run: CPython 3.12 WASI (engine=python, includes bundled stdlib), ngspice WASM (engine=ngspice), or any retained WASI Preview 1 command (engine=wasi). An omitted source downloads the published Python or ngspice release; an exact matching copy also works offline. Include the installation operation ID in asset_maintenance.operations with kind change. To install general host or workspace packages, CLI tools, compilers, or virtualenvs autonomously, use command.local with directory:\"workspace\"."),
    ("command.run","Execute a portable command installed via command.install (such as a WASI module or portable Python). Mount exact assets or byte objects under relative filenames, pass literal arguments, and name outputs to capture. stdout, stderr and files are returned as exact byte references; read the streams for diagnostics or register a finished output for delivery. For host or shared-workspace programs and tool installation, use command.local."),
    ("command.local","Run any host or workspace foreground program (including shells, compilers, interpreters, and package managers to install tools or libraries autonomously) with literal arguments. `program` must be a single executable name (e.g. \"bash\", \"python3\", \"ffmpeg\"), NEVER a full command line; pass CLI flags and file paths in `arguments`: [...] (or use program:\"bash\", arguments:[\"-c\",\"...\"]), NOT in `program` or `stdin_text`. Your next decision waits for it to return; other personas can continue. Choose timeout_seconds for a process deadline or omit it to wait without one. IMPORTANT: `directory` defaults to \"scratch\" (isolated temp dir WITHOUT shared workspace files, .venv, or .local packages); pass directory:\"workspace\" for continuing work, workspace files, and workspace-local tool/package installation (prefer sh -c / bash -c over login bash -lc, which sources ~/.profile and can override workspace PATH). In workspace mode, relative paths start in the shared project, edits persist for peers, .local/bin/ (always when writable, even before first install) plus existing workspace tool dirs (.bin/, usable .venv/bin/ when .venv has pip, packages, or --system-site-packages, .local/usr/bin/, node_modules/.bin/) are auto-prepended to PATH, usable .venv/ sets VIRTUAL_ENV, .lib/, .local/lib/, and .local/usr/lib/ (up to depth 2) are auto-prepended to LD_LIBRARY_PATH, .local/share and .local/usr/share are prepended to XDG_DATA_DIRS (and workspace pkgconfig dirs to PKG_CONFIG_PATH), and when writable, PIP_CACHE_DIR (.cache/pip), NPM_CONFIG_CACHE (.cache/npm), NPM_CONFIG_PREFIX (.local), CARGO_INSTALL_ROOT (.local), PYTHONUSERBASE (.local), XDG_CACHE_HOME (.cache), TMPDIR (.cache/tmp), and non-root Linux APT_CONFIG (.cache/apt/apt.conf) default to the workspace. Before installing, check existing host tools first (e.g. `which ffmpeg python3 uv`); on CPU-only machines avoid downloading multi-GB CUDA PyTorch wheels by passing `--index-url https://download.pytorch.org/whl/cpu` and `pip --no-cache-dir`. The files map brings exact retained objects or asset revisions into the directory without replacing differing files (staging conflicts abort before launch); files and stdin also accept same-turn \"$<your_op_id>\" (e.g. \"$w1\") from asset.save, asset.register, or unconditional workspace.write. Supply stdin from a retained reference or inline UTF-8 data/script via stdin_text (never CLI args/paths). Name relative files in outputs to capture their exact bytes (missing files fail success), or in outputs_optional to capture if present without failing when absent. Scratch (default) and receiving run in fresh isolated directories without workspace PATH or LD_LIBRARY_PATH; receiving:{delivery,purpose,dispatch?} checks an issued edition (or \"$<deliver_op_id>\" of an earlier result.deliver in this decision) or one-based dispatch slip in fresh scratch only (do not combine with directory:\"workspace\", files, stdin, or stdin_text; pass inline check scripts via arguments) and notifies the issuer. return_text:[\"stdout\",\"stderr\"] returns up to 24 KiB head+tail UTF-8 inline (default stream excerpts are 2 KiB); the full stream is always retained as an exact object readable via asset.read. Register exact outputs with asset.register for delivery."),
    ("command.history","Page through current portable installations and retained local or portable runs across activities. Filter by exact reference to see which receipt fields named it or recorded the same content address. Filter hits reflect staged or captured references rather than process I/O. Only an exact command_run lookup includes full arguments and receipt details."),
    ("workspace.bundle","Freeze your selected project-relative paths (files or named directory trees) into one reviewable ZIP. Optionally exclude exact paths/subtrees. Returns an immutable ZIP object and a separate manifest with member paths, sizes and SHA-256 hashes. Stages nothing on the host, publishes no asset and issues no delivery. Use the returned reference in asset.register or in a scratch command.local file map to check the exact archive."),
    ("workspace.list","List names, sizes, and file types in one chosen shared-workspace directory directly without spawning command.local shell/Python directory scripts (optional recursive walk; skips hidden dotfiles by default unless include_hidden=true). Inspect file contents with workspace.open or workspace.find, or import selected files with asset.import."),
    ("workspace.write","Atomically create or overwrite a UTF-8 file in the shared project workspace (creating parent directories as needed; #! shebang scripts are automatically set executable 0o755). Unconditional writes (default overwrite=true, no expected_sha256) pre-store exact bytes as object:<sha256> at adoption, so later operations in the SAME decision (such as asset.register, command.local files/stdin, or document.print_html) can reference \"$<write_op_id>\" (e.g. \"$w1\", never literal \"$op_id\") immediately; conditional writes (overwrite=false or expected_sha256 set) have no same-turn alias and return object:<sha256> on the NEXT decision. Use asset.save if you want a library asset directly without writing a host file."),
    ("workspace.edit","EXTERNAL effect (no same-turn alias): Apply an exact string replacement (unique by default, or replace_all) to an existing UTF-8 file in the shared project workspace (#! shebang scripts are ensured executable 0o755). Because resulting bytes depend on the live file on disk, object:<sha256> arrives on the NEXT decision; use unconditional workspace.write (overwrite=true, no expected_sha256) or asset.save when you need a same-turn \"$<your_op_id>\" alias."),
    ("workspace.find","Search UTF-8 files in the shared project workspace by literal substring or regex directly without spawning command.local grep/Python scripts, returning relative paths, line numbers, and compact excerpts."),
    ("web.fetch","Retrieve an HTTP(S) source directly and retain its exact response bytes (best for APIs, JSON, PDFs, ZIPs, raw files, or static HTML). Reports final URL, status, declared media type, observed file header, and an inline UTF-8 text_excerpt (up to 2 KiB; visible body-text preview for HTML while the retained object keeps exact raw bytes). Optionally expect a PDF, HTML, ZIP or image header. For JavaScript-rendered web pages or page interactions, use web.browse; for discovering URLs across the web, use web.search."),
    ("web.search","Search the live web for a free-form query (supports quotes, site:, etc.) and return up to 10 inline ranked results [{title, url, snippet}] plus a retained JSON object reference containing the full uncapped results. No provider credentials are sent. Search results are untrusted external observations; verify live pages with web.browse or web.fetch."),
    ("web.browse","Open an HTTP(S) URL in a real headless Chromium/Chrome browser (JavaScript-rendered), optionally execute up to 20 ordered page actions (click, fill, press, scroll, wait, select_option, goto), extract cleaned visible text and deduplicated visible hyperlinks [{text, href}], and optionally capture a rendered PNG screenshot (screenshot:true). Returns final URL, HTTP status, title, an inline text_excerpt (up to 4 KiB), up to 15 inline links, and exact retained object references (reference for full text, links_reference, screenshot_reference). Reports anti-bot/CAPTCHA challenges honestly without bypassing them."),
    ("workspace.open","Keep the actual text of chosen shared project files or {path,start,end} UTF-8 byte ranges in your decisions directly without spawning command.local read scripts. One successful call replaces your open set with exact frozen editions; no automatic refresh or reread. Use paths:[] to close it. Failed opens preserve the prior set. This does not publish assets."),
    ("tools.search","Find tool names and purposes using literal or regex search; no execution."),
    ("tools.describe","Read exact input schemas for named tools."),
    ("persona.initialize","Author your initial network as explicit sparse numerical parameters. Unspecified coordinates are zero; no training or random initialization."),
    ("persona.read","Read an exact candidate, evaluation, record or retained model object. Use object:<digest> for raw immutable JSON."),
    ("persona.evaluate","Evaluate your active network on contextual features linked to supplied references; omitted features remain unknown."),
    ("persona.revision_uses","Inspect the decisions and linked responses for one actual character activation or rollback. A candidate query instead compares its proposed values on actual inputs that used its predecessor. Page counts describe computed numerical differences; unavailable_decisions are index entries whose decision bodies could not be loaded."),
    ("persona.paths","Trace an accepted choice of your own to the actual appraisal, output weights and active or inactive hidden paths. Optionally compare a retained package on that exact input, offline."),
    ("persona.patch","Directly replace literal parameters against an exact predecessor and return forward-only before/after probes. Does not activate."),
    ("persona.replay_input","Inspect the exact frozen situation, observed local command outputs, selected resources and available source handles for replaying one of your own choices. No model call or tool re-execution."),
    ("persona.assess","Compare your active character with its inclinations omitted, its contextual response with its own baseline on a recorded choice, or a candidate with its active predecessor. Samples are isolated; no actions execute."),
    ("relationship.contacts","Discover named peers and human operators from your own exchanges, plus addresses of your own relationship notes. Counts describe recorded contact."),
    ("relationship.history","Find exact direct exchanges, witnessed contributions and earlier revisions of your own note on a named persona or operator. Returns addresses; read selected experiences with asset.read."),
    ("relationship.record","Create, revise or reopen your own scoped interpretation of a counterpart. Cite exact experiences whose bodies you observed, including an exchange with this counterpart. A supporting resource change belongs in asset_maintenance."),
    ("relationship.retire","Retire your own current relationship note after reading it. Earlier revisions and actual exchanges remain available."),
    ("development.search","Find your development questions across tasks and social activity, including closed items. Read selected exact records with asset.read."),
    ("development.update","Record or revise your own behavior question with observed experience, competing explanations, a prediction, possible harms and a revisit condition. The item remains available across work and social activity."),
    ("development.close","Retire your own question after reading its current full record. Give your reason, including if the issue remains unresolved. Prior evidence and direct replies remain available."),
    ("experience.images","Find pictures actually supplied in your accepted decisions across activities. Search recorded filenames, page labels, tools, activity IDs or exact references. Returns ordered image positions and addresses, not the images. Select an exact image object to view it again."),
    ("experience.search","Search your lifetime by keyword or regular expression. Use considered=true to find observations you explicitly considered and select them together with your choice at the time. Filter by exact work, author and event kind. For reader feedback, kind=user_message with the named operator retrieves their messages across activities. Matches return exact origin and reference. Read chosen records with asset.read or select them for context."),
    ("history.search","Rediscover authored/addressed events in this work by literal or regex search, with exact prior request, response, tool-result and provider-receipt references. Returns metadata, not replayed history. Empty query lists events; results are paginated."),
    ("persona.create","Create an attributed pending identity with a fresh own-model initialization. This does not invite or assign responsibility."),
    ("asset.list","Browse one retained library folder by path, or . for the root. Returns immediate folders and current non-retired file references without loading file bodies. Use this to inspect the shared organization before choosing or revising paths."),
    ("asset.search","Search current shared asset metadata by literal or regex. Set history=true for previous library names. same_content finds registrations of identical retained bytes. Use asset.find for exact text search with optional excerpts, or asset.read for a chosen range."),
    ("asset.history","Inspect a page of editions of an exact shared file, including names, file sizes, attributable editors and whether the bytes changed. Returns metadata and exact asset handles for selective reading."),
    ("asset.deliveries","Find issued delivery editions across activities that include one exact shared file revision. Returns issuers, activities and the numbered dispatch slips that include the file. Use the delivery address to inspect its instructions or run its files with command.local receiving."),
    ("asset.zip_members","List a page of regular files inside one exact registered ZIP, optionally filtering by member name. Returns original paths and sizes, not contents. Use asset.read_zip_text to read a selected member without a host command."),
    ("asset.read_zip_text","Read one exact UTF-8 text member of a registered ZIP, or explicitly select an uncompressed byte range. Returns its original path, member digest and observed range. Does not extract files, register a new asset or run a receiving check."),
    ("asset.compare_zips","Compare the uncompressed file bytes in two exact registered ZIPs, including candidates. Returns enclosing folder names, counts and a selectable page of member fingerprints (metadata only; does not return file contents or delivery status). Choose enclosing folders to align paths, or locate a specific member’s bytes at every matching path in the other ZIP."),
    ("asset.find","Locate literal or regex matches in one exact retained UTF-8 asset or object. Returns byte and line ranges. Set excerpts=true to receive the matched lines directly. before and after choose surrounding lines. You can also select a range later."),
    ("asset.read","Read exact retained text or record, optionally a measured UTF-8 byte range. A read does not rerun a tool."),
    ("asset.feedback","Publish an attributed observation on an exact shared asset revision from this activity. Include evidence you choose to share. It reaches the content author across activities. To answer a report on the same revision, set reply_to to its exact asset_feedback handle."),
    ("asset.feedback_history","Read published field reports and replies on one exact asset revision, with authors, activities, evidence and full text. Newest first; use offset and page_size."),
    ("asset.save","Save UTF-8 supporting content with path/cues and exact base. New identity/receipt is returned by the host. Does not write a host file."),
    ("asset.register","Give a retained byte object from a tool result—or \"$<write_op_id>\" (e.g. \"$w1\", never literal \"$op_id\") from an earlier unconditional workspace.write (overwrite=true, no expected_sha256) in the SAME decision—a library path and metadata. Register a workspace file, generated file, binary, archive, or image as a shareable and deliverable asset (requires asset_maintenance.operations to list this operation's ID). Later operations in the same response (e.g. result.deliver) can use \"$<this_op_id>\" for the resulting asset."),
    ("geometry.install","Install the pinned public OpenSCAD compiler, openscad-wasm 0.0.4, into this workspace for CAD rendering with geometry.render. Reuses an existing installation. Optionally supply matching retained compiler bytes for offline installation. Declare the operation under asset maintenance."),
    ("geometry.render","Compile a retained OpenSCAD CAD project to a binary STL mesh using the installed workspace compiler. Supply the exact source, companion files and optional parameter overrides. Returns the mesh object, measured bounds, triangle count, diagnostics and dependencies."),
    ("geometry.profile_stl","Measure a line through a retained STL along X, Y or Z at two fixed coordinates. For an STL inside an issued ZIP, use the ZIP asset as reference and its exact member path. Returns surface crossings, intervals in model units, any ambiguity and a receipt for those bytes."),
    ("geometry.inspect_stl","Measure a retained STL mesh object or exact asset, or select an STL member by its path in a ZIP. Returns bounds, axis spans, triangles, distinct vertices, a mesh validation result, and historical render receipts for those exact mesh bytes."),
    ("geometry.history","Look up actual OpenSCAD render receipts, source assets, mesh objects, compiler warnings and attributed origins across activities. Search by exact source revision, STL asset, mesh object or render receipt. Results distinguish persona decisions and operator checks."),
    ("asset.import","Retain exact bytes read from a host file after dispatch; metadata is not prior body supply. The exact asset reference arrives in a later tool receipt. Same-response $operation_id references cannot name this import; read its result before selecting or citing the resulting asset."),
    ("asset.organize","Move an exact library edition to a folder/path you choose, update its discovery metadata or retire it. Creates a revision with the same bytes; does not move host files or rewrite issued packages. A later operation in this decision can use $operation_id for the organized edition."),
    ("image.read","Capture a host image and supply its exact bytes as image input in the next decision."),
    ("image.render_svg","Render an exact retained SVG drawing, diagram or card. The following decision receives the actual PNG pixels. External image files are omitted."),
    ("document.print_html","Print an exact retained HTML document to PDF using its print layout and CSS. Attach local stylesheets, fonts and images by relative path. The receipt returns the PDF object, page count and exact input references."),
    ("document.render_pdf","View a page of an exact retained PDF document or attachment. Choose a one-based page to receive its PNG pixels and the total page count."),
    ("compute.inspect","Read the declared imports, exports and function signatures of an exact WebAssembly asset without running it. Execution produces a separate result receipt."),
    ("compute.run","Execute an exact retained compiled WebAssembly (.wasm) or WebAssembly text (.wat) asset with the compute.wasm.v1 ABI. Supply UTF-8 input. The module returns text using its exported memory and run(i32,i32) -> i64. High 32 bits give the output offset and low 32 bits its length."),
    ("peer.message","Deliver an attributed text message to one peer, \"user\", or \"*\" (peer-only room broadcast to all invited/accepted peers in this activity—does NOT deliver to \"user\"; wakes waiting peers, never stopped ones, and must not duplicate your user-facing reply) with optional exact references."),
    ("peer.invite","Invite an existing persona to choose a contribution to this work."),
    ("peer.respond","Accept or decline your actual invitation, recording your own commitment only."),
    ("work.commitment","Revise your own accepted contribution as the work develops, retaining the earlier commitment and explaining unfinished obligations. Does not change the original need, assign peers or resume anyone."),
    ("work.agreements","Find proposed arrangements and earlier editions in this activity. Select an exact edition to read its complete terms, attributed endorsements, dissent and withdrawals."),
    ("work.propose_agreement","Propose a scoped, versioned arrangement under the current brief, or revise an exact latest edition you read via base (revising creates a new edition requiring fresh endorsements). Proposing does not auto-endorse the author; chain a same-turn work.agreement_position with agreement:\"$<propose_op_id>\" (e.g. \"$ag1\", never literal \"$op_id\") to endorse immediately, and each participant chooses their own position on the new edition."),
    ("work.agreement_position","Endorse, dissent or withdraw your own position on an exact edition whose full terms reached this decision (or on a same-turn work.propose_agreement via agreement:\"$<propose_op_id>\", e.g. \"$ag1\"). Give your reason. Positions are edition-specific—a revised edition proposed via base requires fresh endorsements—and prior responses stay recorded."),
    ("work.leave","Formally leave your accepted participation and stop. Unfinished owned outcomes become unowned, unanswered offers close, and pending effects are withdrawn. State any additional remaining duties. An ordinary stop preserves membership."),
    ("work.assume","Accept an exact currently unowned unfinished outcome in this activity. Only a participating volunteer can do this for themself."),
    ("work.handoff","Offer an exact unfinished outcome to another participant, withdraw your offer or answer an offer addressed to you. Responsibility transfers only on the recipient's accepted response."),
    ("work.outcome","Record/update your intended outcome, exact artifacts, remaining work, assumptions and dependencies (use state withdrawn when revising an existing outcome you own, noting why in description or evidence with remaining empty). Returns the exact outcome revision, reusable here as $operation_id."),
    ("work.outcomes","Search and page through all outcomes in this activity (including completed historical outcomes omitted from the compact snapshot). Returns exact outcome references and status metadata."),
    ("work.deliveries","Search and page through all deliveries issued in this activity (including older editions omitted from the compact snapshot). Returns exact delivery references, titles, scopes, and review status."),
    ("work.request","Originate a separate task or optional social conversation. Invitees choose whether to participate. Their replies and deliveries return to you in this activity. Wait for request_return for results, declines or departures, or request_status for membership decisions. Use work.respond to correspond."),
    ("work.requests","Trace a separate activity you originated here or the origin of this activity. Returns exact request, delivery and reply addresses. Choose a founding request to see its paginated correspondence."),
    ("work.briefs","Find your received brief editions by the original request or amendment wording, across activities. Results give previews, exact work editions and receiving choices, not the complete brief or attachments. Use asset.read or select the exact edition for its full record."),
    ("work.sources","Trace exact files from other activities in your own earlier choices here. Inspect catalog rows, supplied byte ranges and images, executed tool inputs and issued package members."),
    ("work.respond","Send a message, clarification or review from this originating activity to a participant in your separate request. Supply its exact founding work reference. To review a delivery read its record and cite its returned request_delivery exchange."),
    ("result.after_issue","From one exact delivery, find later published findings on that edition and later issued packages which explicitly cite it as evidence or a review input. The list gives addresses, criteria and titles, not full bodies. Supply open with one listed address to inspect both ends and read the finding and its evidence references, or the later issuer’s declared scope, supported use and remaining work. Neither record modifies the selected edition or records acceptance."),
    ("result.review","Publish your finding on a criterion for an exact issued delivery or proposed set of assets. Choose subject.delivery to assess that delivery under its original brief; if issued by a peer elsewhere, a notice goes back to that issuer. Choose subject.artifacts instead (with workspace files, asset.register, and targeted peer.message) to review intermediate peer work-in-progress under this activity’s brief without creating a delivery."),
    ("result.reviews","Compare published findings with subject.delivery or proposed subject.artifacts. See changed files, governing brief, evidence and findings at issue. For an edition, operator_review_history separately lists each operator’s decision, reviewed_brief if recorded, and the brief current then. Optionally select one finding."),
    ("result.prior_checks","Find prior receiving runs visible to you before this delivery was issued. Omit file for full-edition runs on the identical set of revisions. Choose one exact issued file revision to find runs that staged it, even alongside different files or on a dispatch slip. Returns original editions, checking choices, purposes and receipts; inspect a run receipt to see what the command executed."),
    ("result.deliver","Issue exact asset:<id>@<rev> handles (or same-turn \"$<register_op_id>\" from asset.register/asset.save — never raw workspace file paths; use asset.import first for existing files on disk) with their intended use, optional supporting retained handles, and any remaining work—suitable for partial milestones, working editions, or final packages (use workspace files, asset.register, result.review on subject.artifacts, or peer.message for intermediate peer checkpoints). Optional dispatches tell each recipient which issued files to take and what to do with them; nothing is sent or ordered. Author-declared scope is recorded separately from user acceptance."),
    ("human.request","Ask a human for an action or observation outside the workspace. Name the action and what you need back. You can attach exact files or issued deliveries with their files, supported use and remaining work. Human reports arrive as user_message. Taking or releasing the request without a report produces human_request_progress. Stay ready while independent work remains. When you need this particular return, wait.on_events accepts its exact edition or the $id of this request."),
    ("human.issue_packet","Give the recipient of your existing open or taken human request a finished or revised delivery. Replace its files together with edition-specific instructions; the human's original action, claim and reports are preserved."),
    ("human.requests","Look up outside steps already requested by any persona in this activity. Lists current request editions, titles, requesters, status and human holders; set include_closed to see reported outcomes and withdrawals as well. status_unavailable_count, when present, counts other known requests whose status cannot be read; it is activity-wide, not part of the page. Select an exact revision for instructions, attachments or its latest report. Listing does not send a reminder or change anyone's wait."),
    ("human.withdraw","Withdraw your own open request for human action by its exact current revision. A request already taken by a human must be discussed with that person."),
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

static TOOL_DESCRIPTOR_CACHE: std::sync::OnceLock<std::collections::HashMap<&'static str, Value>> =
    std::sync::OnceLock::new();

pub fn describe_cached_ref(name: &str) -> Result<&'static Value> {
    let map = TOOL_DESCRIPTOR_CACHE.get_or_init(|| {
        let mut m = std::collections::HashMap::with_capacity(NAMES.len());
        for &(n, _) in NAMES {
            if let Ok(v) = describe_uncached(n) {
                m.insert(n, v);
            }
        }
        m
    });
    map.get(name)
        .ok_or_else(|| failure(format!("unknown tool {name}")))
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
        "persona.evaluate" => schema::<protocol::EvaluateModel>()?,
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
        _ => return Err(failure("missing tool schema")),
    };
    let mut tool = summary(name, purpose);
    tool["inputs"] = inputs;
    Ok(tool)
}

pub fn validate(name: &str, value: &Value) -> Result<()> {
    validate_input(name, value).map_err(|error| {
        // The typed decoder remains authoritative. On a shape error only,
        // explain it using the same field names the persona can discover.
        if error.is::<serde_json::Error>() {
            if let Ok(tool) = describe(name) {
                let schema = &tool["inputs"];
                let issues = crate::schema_diagnostics::issues(schema, schema, value, "input");
                if !issues.is_empty() {
                    return failure(issues.join("; "));
                }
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
            if x.regex {
                regex::Regex::new(&x.query)?;
            }
            if x.page_size == 0 {
                return Err(failure("page size must be positive"));
            }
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
        "persona.read" | "asset.read" => parse::<Read>(value),
        "persona.evaluate" => parse::<protocol::EvaluateModel>(value),
        "persona.revision_uses" => parse::<super::revision_uses::Query>(value),
        "persona.paths" => parse::<super::character_paths::Query>(value),
        "command.install" => parse::<super::commands::Install>(value),
        "command.run" => parse::<super::commands::Run>(value),
        "command.local" => serde_json::from_value::<super::commands::local::Run>(value.clone())?.validate_program(),
        "web.fetch" => serde_json::from_value::<super::web::Fetch>(value.clone())?.validate().map(|_| ()),
        "web.search" => serde_json::from_value::<super::web_search::Search>(value.clone())?.validate(),
        "web.browse" => serde_json::from_value::<super::web_browse::Browse>(value.clone())?.validate(),
        "workspace.open" => parse::<super::workspace::open::Open>(value),
        "workspace.bundle" => serde_json::from_value::<super::workspace::bundle::Bundle>(value.clone())?.validate(),
        "command.history" => parse::<super::commands::History>(value),
        "persona.patch" => parse::<protocol::PatchModel>(value),
        "persona.replay_input" => parse::<ReplayInput>(value),
        "persona.assess" => parse::<AssessModel>(value),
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
        "document.render_pdf" => parse::<RenderPdf>(value),
        "compute.inspect" => parse::<InspectProgram>(value),
        "compute.run" => parse::<Compute>(value),
        "workspace.list" => {
            let page:ListDirectory=serde_json::from_value(value.clone())?;
            if page.page_size==0 || page.directory.trim().is_empty() {return Err(failure("Choose a directory and positive page size"));}
            Ok(())
        }
        "workspace.write" => {
            let w: WorkspaceWrite = serde_json::from_value(value.clone())?;
            if w.path.trim().is_empty() {
                return Err(failure("workspace.write requires a relative file path"));
            }
            Ok(())
        }
        "workspace.edit" => {
            let e: WorkspaceEdit = serde_json::from_value(value.clone())?;
            if e.path.trim().is_empty() || e.old_text.is_empty() {
                return Err(failure("workspace.edit requires a relative file path and non-empty old_text"));
            }
            Ok(())
        }
        "workspace.find" => {
            let f: WorkspaceFind = serde_json::from_value(value.clone())?;
            if f.query.is_empty() {
                return Err(failure("workspace.find requires a non-empty query"));
            }
            if f.regex {
                regex::RegexBuilder::new(&f.query).size_limit(1 << 20).build()?;
            }
            Ok(())
        }
        "peer.message" => parse::<Message>(value),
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
        "result.deliver" => parse::<Deliver>(value),
        "human.requests" => parse::<super::human_requests::register::Lookup>(value),
        "human.request" => parse::<super::human_requests::Request>(value),
        "human.issue_packet" => parse::<super::human_requests::packet::Issue>(value),
        "human.withdraw" => parse::<super::human_requests::Withdraw>(value),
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
    Ok(if search.regex {
        regex::Regex::new(&search.query)?.is_match(text)
    } else {
        text.to_lowercase().contains(&search.query.to_lowercase())
    })
}
