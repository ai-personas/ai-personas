//! Shared desktop runtime helpers: path expansion, cancellation, IDs, and Codex discovery.
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::{atomic::AtomicBool, Arc},
};

pub type Result<T> = std::result::Result<T, String>;

pub type Cancel = Arc<AtomicBool>;

pub fn cancel() -> Cancel {
    Arc::new(AtomicBool::new(false))
}

pub fn id(prefix: &str) -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| "System randomness is unavailable.".to_owned())?;
    Ok(format!("{prefix}-{}", hex::encode(bytes)))
}

pub fn require(ok: bool, error: &str) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(error.into())
    }
}

pub fn io(error: std::io::Error) -> String {
    format!("Local file access failed: {error}")
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CodexPaths {
    pub executable: String,
    pub host_home: String,
    pub codex_home: String,
}

pub fn candidates() -> Vec<PathBuf> {
    if let Some(path) = std::env::var_os("PERSONAS_LAUNCHER_HOME") {
        return vec![expand(&PathBuf::from(path))];
    }
    let mut paths = vec![];
    if let Some(xdg) = std::env::var_os("XDG_STATE_HOME").filter(|p| Path::new(p).is_absolute()) {
        paths.push(PathBuf::from(xdg).join("ai-personas-launcher"));
    }
    if let Some(home) = ai_personas::platform::home_dir() {
        paths.push(home.join(".local/state/ai-personas-launcher"));
    }
    let mut seen = BTreeSet::new();
    paths.retain(|p| {
        seen.insert(ai_personas::platform::canonicalize(p).unwrap_or_else(|_| p.clone()))
    });
    paths
}

pub fn expand(path: &Path) -> PathBuf {
    if let Ok(rest) = path.strip_prefix("~") {
        if let Some(home) = ai_personas::platform::home_dir() {
            return home.join(rest);
        }
    }
    if path.is_absolute() {
        path.to_owned()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    }
}

pub fn find_executable(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .flat_map(|p| ai_personas::platform::executable_candidates(&p, name))
        .find(|p| executable(p))
}

fn executable(p: &Path) -> bool {
    ai_personas::platform::is_executable_file(p)
}

pub fn codex(saved: Option<&CodexPaths>) -> Option<CodexPaths> {
    if let Some(saved) = saved {
        return Some(saved.clone());
    }
    let home = ai_personas::platform::home_dir()?;
    let mut paths = vec![];
    if let Some(p) = find_executable("codex") {
        paths.push(p)
    }
    #[cfg(windows)]
    if let Some(appdata) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
        let npm_dir = PathBuf::from(appdata).join("npm");
        paths.push(npm_dir.join("codex.cmd"));
        paths.extend(ai_personas::platform::executable_candidates(
            &npm_dir, "codex",
        ));
    }
    for relative in [
        ".local/bin",
        ".npm-global/bin",
        ".cargo/bin",
        ".codex/packages/standalone/current/bin",
    ] {
        paths.extend(ai_personas::platform::executable_candidates(
            &home.join(relative),
            "codex",
        ));
    }
    #[cfg(not(windows))]
    for dir in ["/opt/homebrew/bin", "/usr/local/bin"] {
        paths.extend(ai_personas::platform::executable_candidates(
            Path::new(dir),
            "codex",
        ));
    }
    // Node version managers may not be initialized by a desktop login shell.
    if let Ok(versions) = fs::read_dir(home.join(".nvm/versions/node")) {
        let mut versions: Vec<_> = versions
            .flatten()
            .map(|v| v.path().join("bin"))
            .collect();
        versions.sort();
        versions.reverse();
        for dir in versions {
            paths.extend(ai_personas::platform::executable_candidates(&dir, "codex"));
        }
    }
    let executable = paths
        .into_iter()
        .find(|p| executable(p))
        .and_then(|p| ai_personas::platform::canonicalize(&p).ok())?;
    let state = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".codex"));
    Some(CodexPaths {
        executable: executable.to_string_lossy().into_owned(),
        host_home: home.to_string_lossy().into_owned(),
        codex_home: expand(&state).to_string_lossy().into_owned(),
    })
}
