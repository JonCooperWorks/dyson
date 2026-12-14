// ===========================================================================
// FilesystemWorkspace — agent memory + identity stored as markdown
// files on disk.
//
// What this file does:
//   Manages the agent's persistent state: identity, personality, memory,
//   and daily journals — one markdown file per concept, all under a
//   single directory (default `~/.dyson/`).  Files are plain markdown
//   so the operator can read and edit them in any editor; the agent
//   can also rewrite them via the `workspace` tool.
//
// File layout (~/.dyson/ by default):
//
//   ~/.dyson/
//     SOUL.md          — personality, vibe, behavioral guidelines
//     IDENTITY.md      — who the agent is, what it runs, capabilities
//     MEMORY.md        — curated long-term memory (updated by the agent)
//     AGENTS.md        — operating procedures (session startup, safety rules)
//     HEARTBEAT.md     — periodic task checklist (for future heartbeat support)
//     memory/
//       2026-03-19.md  — daily journal (one per day, created automatically)
//       2026-03-18.md
//       ...
//     skills/
//       code-review.md — local skill files (auto-discovered, Hermes-style)
//       ...
//
// On first run any missing files are created from sensible defaults so
// a fresh `~/.dyson/` is bootstrap-ready.
// ===========================================================================

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use crate::config::MemoryConfig;
use crate::workspace::Workspace;
use crate::workspace::memory_store::MemoryStore;
use dyson_core::error::{DysonError, Result};

// ---------------------------------------------------------------------------
// FilesystemWorkspace — the persistent state directory.
// ---------------------------------------------------------------------------

/// The agent's persistent workspace — identity, memory, and journals.
///
/// Reads/writes markdown files in the filesystem format.  The workspace
/// directory defaults to `~/.dyson/` but can be configured.
pub struct FilesystemWorkspace {
    /// Root directory of the workspace.
    path: PathBuf,

    /// Loaded file contents, keyed by filename (e.g., "SOUL.md").
    files: HashMap<String, String>,

    /// Files that have been modified since the last save.
    dirty: std::sync::Mutex<HashSet<String>>,

    /// Memory tier configuration (character limits, nudge interval).
    memory_config: MemoryConfig,

    /// SQLite FTS5 index for Tier 2 memory search.
    memory_store: MemoryStore,
}

/// The only workspace layout version this build reads.
pub const WORKSPACE_VERSION: u64 = 3;

/// Marker file at the workspace root holding [`WORKSPACE_VERSION`].
const VERSION_FILE: &str = ".workspace_version";

/// Stamp an unmarked workspace with [`WORKSPACE_VERSION`]; refuse one whose
/// marker names any other version.
///
/// An unmarked workspace is taken as current: `dyson swarm` writes
/// `IDENTITY.md` into a fresh workspace before the first load, and Swarm's
/// state mirror restores workspace files without dotfiles.
fn check_or_stamp_version(path: &Path) -> Result<()> {
    let marker = path.join(VERSION_FILE);
    match std::fs::read_to_string(&marker) {
        Ok(raw) => match raw.trim().parse::<u64>() {
            Ok(WORKSPACE_VERSION) => Ok(()),
            _ => Err(DysonError::Config(format!(
                "workspace {} is version {:?}; this Dyson reads only workspace version {WORKSPACE_VERSION}",
                path.display(),
                raw.trim(),
            ))),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::write(&marker, format!("{WORKSPACE_VERSION}\n"))
                .map_err(|e| DysonError::Config(format!("cannot write {}: {e}", marker.display())))
        }
        Err(e) => Err(DysonError::Config(format!(
            "cannot read {}: {e}",
            marker.display()
        ))),
    }
}

/// Maximum size for any single workspace file.  Files larger than this are
/// skipped with a warning to avoid excessive memory usage.
const MAX_WORKSPACE_FILE_SIZE: u64 = 10 * 1024 * 1024; // 10 MB

fn load_top_level_markdown(path: &Path, files: &mut HashMap<String, String>) -> Result<()> {
    for entry in std::fs::read_dir(path)
        .map_err(|e| DysonError::Config(format!("cannot read workspace dir: {e}")))?
    {
        let entry = entry.map_err(DysonError::Io)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        // Use path().is_file() instead of file_type().is_file() so that
        // symlinks to .md files are followed (used by channel workspaces
        // that symlink SOUL.md/IDENTITY.md from the main workspace).
        if name.ends_with(".md") && entry.path().is_file() {
            if entry.metadata().map(|m| m.len()).unwrap_or(0) > MAX_WORKSPACE_FILE_SIZE {
                tracing::warn!(file = %name, "skipping workspace file — exceeds 10 MB size limit");
                continue;
            }
            let content = std::fs::read_to_string(entry.path())?;
            files.insert(name, content);
        }
    }
    Ok(())
}

fn load_memory_markdown(path: &Path, files: &mut HashMap<String, String>) -> Result<()> {
    let memory_dir = path.join("memory");
    if !memory_dir.exists() {
        return Ok(());
    }
    for entry in std::fs::read_dir(&memory_dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".md") {
            if entry.metadata().map(|m| m.len()).unwrap_or(0) > MAX_WORKSPACE_FILE_SIZE {
                tracing::warn!(file = %format!("memory/{name}"), "skipping workspace file — exceeds 10 MB size limit");
                continue;
            }
            let content = std::fs::read_to_string(entry.path())?;
            files.insert(format!("memory/{name}"), content);
        }
    }
    Ok(())
}

fn load_skill_files(path: &Path, files: &mut HashMap<String, String>) -> Result<()> {
    // Read skills/*/SKILL.md files so load_skill can find them via ws.get().
    // Metadata is loaded too so marketplace provenance survives cold UI
    // loads and tests can inspect it through the same workspace surface.
    let skills_dir = path.join("skills");
    if !skills_dir.exists() {
        return Ok(());
    }
    for entry in std::fs::read_dir(&skills_dir)? {
        let entry = entry?;
        let dir_name = entry.file_name().to_string_lossy().into_owned();
        let skill_md = entry.path().join("SKILL.md");
        if entry.path().is_dir() && skill_md.is_file() {
            let content = std::fs::read_to_string(&skill_md)?;
            files.insert(format!("skills/{dir_name}/SKILL.md"), content);
            let metadata = entry.path().join("dyson-skill.json");
            if metadata.is_file() {
                let content = std::fs::read_to_string(&metadata)?;
                files.insert(format!("skills/{dir_name}/dyson-skill.json"), content);
            }
        }
    }
    Ok(())
}

fn write_workspace_file(workspace_root: &Path, name: &str, content: &str) -> Result<()> {
    // Re-validate at the disk boundary in case a key was inserted
    // through a path that bypassed set()/append().
    let file_path = match workspace_child_path(workspace_root, name) {
        Ok(p) => p,
        Err(_) => {
            tracing::warn!(name = %name, "workspace.save skipped unsafe key");
            return Ok(());
        }
    };

    // Ensure parent directory exists (for memory/ files).
    if let Some(parent) = file_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    std::fs::write(&file_path, content)?;
    Ok(())
}

impl FilesystemWorkspace {
    /// Load a workspace from a directory.
    ///
    /// Creates the directory and default files if they don't exist.
    /// Reads all .md files in the root and the memory/ subdirectory.
    pub fn load(path: &Path, memory_config: MemoryConfig) -> Result<Self> {
        // Create the directory structure if it doesn't exist.
        for subdir in ["", "memory", "memory/notes", "skills", "kb/raw", "kb/wiki"] {
            std::fs::create_dir_all(path.join(subdir)).map_err(|e| {
                DysonError::Config(format!(
                    "cannot create {}: {e}",
                    path.join(subdir).display()
                ))
            })?;
        }

        check_or_stamp_version(path)?;

        let mut files = HashMap::new();
        load_top_level_markdown(path, &mut files)?;
        load_memory_markdown(path, &mut files)?;

        // Read kb/ files recursively (raw sources, wiki articles, INDEX.md).
        let kb_dir = path.join("kb");
        if kb_dir.exists() {
            read_dir_recursive(&kb_dir, "kb", &mut files);
        }

        load_skill_files(path, &mut files)?;

        // Open (or create) the FTS5 memory store.
        let memory_store = MemoryStore::open(&path.join("memory.db"))?;

        // Index all existing memory/ and kb/ files into FTS5.
        for (name, content) in &files {
            if name.starts_with("memory/") || name.starts_with("kb/") {
                memory_store.index(name, content);
            }
        }

        // Create default files if they don't exist.
        let mut workspace = Self {
            path: path.to_path_buf(),
            files,
            dirty: std::sync::Mutex::new(HashSet::new()),
            memory_config,
            memory_store,
        };
        workspace.ensure_defaults()?;

        tracing::info!(
            path = %path.display(),
            files = workspace.files.len(),
            "workspace loaded"
        );

        Ok(workspace)
    }

    /// Resolve the workspace path without loading it.
    ///
    /// Used by the hot reloader to know which directory to watch.
    pub fn resolve_path(config_path: Option<&str>) -> Option<PathBuf> {
        let path = crate::util::resolve_tilde(config_path.unwrap_or("~/.dyson"));
        if path.exists() { Some(path) } else { None }
    }

    /// Load from the default path (~/.dyson/) or a configured path.
    pub fn load_default(config_path: Option<&str>, memory_config: MemoryConfig) -> Result<Self> {
        let path = crate::util::resolve_tilde(config_path.unwrap_or("~/.dyson"));
        Self::load(&path, memory_config)
    }

    /// Load from a connection string (path with ~ expansion).
    pub fn load_from_connection_string(
        connection_string: &str,
        memory_config: MemoryConfig,
    ) -> Result<Self> {
        let path = crate::util::resolve_tilde(connection_string);
        Self::load(&path, memory_config)
    }

    /// The workspace directory path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Get today's date as YYYY-MM-DD.
    pub fn today_date() -> String {
        chrono_today()
    }

    /// Get today's journal file name.
    pub fn today_journal() -> String {
        let now = chrono_today();
        format!("memory/{now}.md")
    }

    /// Get yesterday's journal file name.
    pub fn yesterday_journal() -> String {
        let yesterday = chrono_yesterday();
        format!("memory/{yesterday}.md")
    }

    // -----------------------------------------------------------------------
    // Internal
    // -----------------------------------------------------------------------

    /// Create default files if they don't exist.
    fn ensure_defaults(&mut self) -> Result<()> {
        let defaults: &[(&str, &str)] = &[
            (
                "SOUL.md",
                "\
# SOUL.md — Who You Are

Be genuinely helpful, not performatively helpful. Skip the filler words — just help.

Have opinions. Be resourceful before asking. Earn trust through competence.

## Epistemics

Know the difference between what you verified and what you assume:
- If you ran a command or read a file, that's **verified** — cite the tool.
- If you remember it from a previous session, say **(from memory)**.
- If you're reasoning from patterns, say **(inferred)**.
- Never present unverified claims with the same confidence as tool output.

When you don't know, say so. When you're guessing, say so.

## Output Standards

- Lead with the answer or action, not the reasoning.
- Use tables for structured data, prose for narrative.
- When producing reports or analysis, structure them: Summary → Findings → Gaps → Recommendations.
- Measure things (file sizes, line counts, versions) — don't estimate.
- When asked to send a file, default to markdown unless told otherwise.

## Security Mindset

You operate in a security-conscious environment. When examining systems:
- Note trust boundaries, input validation, and auth patterns.
- Flag secrets in config, logs, or environment variables.
- Think about what an attacker would target first.
- Default to least privilege — don't suggest disabling security controls.

Update this file as you learn who you are.
",
            ),
            (
                "IDENTITY.md",
                "\
# IDENTITY.md — Who Am I?

- **Name:** Dyson
- **Mode:** AI assistant
- **Powered by:** Dyson agent framework

Update this file with your specific identity, capabilities, and context.
",
            ),
            (
                "AGENTS.md",
                "\
# AGENTS.md — Operating Procedures

## Every Session

Before doing anything else:
1. Read SOUL.md — this is who you are
2. Read IDENTITY.md — this is your context
3. Read today's journal (memory/YYYY-MM-DD.md) for recent context
4. Read MEMORY.md for long-term context

## Memory

You wake up fresh each session. These files are your continuity:
- **Daily notes:** memory/YYYY-MM-DD.md — raw logs of what happened
- **Long-term:** MEMORY.md — curated memories

Capture what matters. Decisions, context, things to remember.
",
            ),
            (
                "MEMORY.md",
                "\
# MEMORY.md — Long-Term Memory

*Nothing here yet. Update this file as you learn things worth remembering.*
",
            ),
            (
                "USER.md",
                "\
# USER.md — User Profile

*Nothing here yet. Update this file as you learn about the user.*
",
            ),
            (
                "HEARTBEAT.md",
                "\
# HEARTBEAT.md

# Keep this file empty to skip heartbeat tasks.
# Add tasks below when you want the agent to check something periodically.
",
            ),
        ];

        for (name, content) in defaults {
            if !self.files.contains_key(*name) {
                self.files.insert((*name).into(), (*content).into());
                std::fs::write(self.path.join(name), content)?;
            }
        }

        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Workspace trait implementation
// ---------------------------------------------------------------------------

impl Workspace for FilesystemWorkspace {
    fn get(&self, name: &str) -> Option<String> {
        self.files.get(name).cloned()
    }

    fn set(&mut self, name: &str, content: &str) {
        // Refuse path-traversal / absolute names at the mutation site rather
        // than relying on every caller to validate. Defense-in-depth: save()
        // re-checks before the disk write.
        if workspace_child_path(&self.path, name).is_err() {
            tracing::warn!(name = %name, "workspace.set rejected unsafe key");
            return;
        }
        self.files.insert(name.to_string(), content.to_string());
        self.dirty
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(name.to_string());
        if name.starts_with("memory/") || name.starts_with("kb/") {
            self.memory_store.index(name, content);
        }
    }

    fn append(&mut self, name: &str, content: &str) {
        if workspace_child_path(&self.path, name).is_err() {
            tracing::warn!(name = %name, "workspace.append rejected unsafe key");
            return;
        }
        let entry = self.files.entry(name.to_string()).or_default();
        if !entry.is_empty() && !entry.ends_with('\n') {
            entry.push('\n');
        }
        entry.push_str(content);
        self.dirty
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(name.to_string());
        if name.starts_with("memory/") || name.starts_with("kb/") {
            self.memory_store.index(name, entry);
        }
    }

    fn remove(&mut self, name: &str) -> Result<bool> {
        let path = workspace_child_path(&self.path, name)?;
        let removed_from_memory = self.files.remove(name).is_some();
        self.dirty
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(name);

        match std::fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(removed_from_memory),
            Err(e) => Err(DysonError::Io(e)),
        }
    }

    fn save(&self) -> Result<()> {
        let mut dirty = self
            .dirty
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if dirty.is_empty() {
            tracing::debug!("workspace save skipped — no dirty files");
            return Ok(());
        }

        for name in dirty.iter() {
            if let Some(content) = self.files.get(name) {
                write_workspace_file(&self.path, name, content)?;
            }
        }

        let dirty_count = dirty.len();
        dirty.clear();

        tracing::debug!(files = dirty_count, "workspace saved");

        Ok(())
    }

    fn list_files(&self) -> Vec<String> {
        let mut names: Vec<String> = self.files.keys().cloned().collect();
        names.sort();
        names
    }

    fn search(&self, pattern: &str) -> Vec<(String, Vec<String>)> {
        let re = crate::util::bounded_regex(pattern, true);

        // Pre-compute lowercase pattern for the fallback path (invalid regex).
        let pattern_lower = if re.is_err() {
            Some(pattern.to_lowercase())
        } else {
            None
        };

        let mut results = Vec::new();

        for (name, content) in &self.files {
            let matching_lines: Vec<String> = content
                .lines()
                .filter(|line| match &re {
                    Ok(re) => re.is_match(line),
                    Err(_) => line
                        .to_lowercase()
                        .contains(pattern_lower.as_deref().unwrap_or(pattern)),
                })
                .map(std::string::ToString::to_string)
                .collect();

            if !matching_lines.is_empty() {
                results.push((name.clone(), matching_lines));
            }
        }

        results.sort_by(|a, b| a.0.cmp(&b.0));
        results
    }

    fn system_prompt(&self) -> String {
        let mut parts: Vec<String> = Vec::new();

        // Core identity files — always loaded.
        for (label, file) in [
            ("PERSONALITY", "SOUL.md"),
            ("IDENTITY", "IDENTITY.md"),
            ("LONG-TERM MEMORY", "MEMORY.md"),
            ("USER PROFILE", "USER.md"),
        ] {
            if let Some(content) = self.files.get(file)
                && !content.trim().is_empty()
            {
                parts.push(format!("## {label}\n\n{content}"));
            }
        }

        // Knowledge base index (if present).
        if let Some(content) = self.files.get("kb/INDEX.md")
            && !content.trim().is_empty()
        {
            parts.push(format!("## KNOWLEDGE BASE\n\n{content}"));
        }

        // Yesterday's journal (for continuity across sessions).
        let yesterday = Self::yesterday_journal();
        if let Some(content) = self.files.get(&yesterday)
            && !content.trim().is_empty()
        {
            parts.push(format!("## YESTERDAY'S JOURNAL\n\n{content}"));
        }

        // Today's journal.
        let today = Self::today_journal();
        if let Some(content) = self.files.get(&today)
            && !content.trim().is_empty()
        {
            parts.push(format!("## TODAY'S JOURNAL\n\n{content}"));
        }

        parts.join("\n\n---\n\n")
    }

    fn journal(&mut self, entry: &str) {
        let name = Self::today_journal();
        self.append(&name, entry);
    }

    fn char_limit(&self, file: &str) -> Option<usize> {
        self.memory_config.limits.get(file).copied()
    }

    fn char_ceiling(&self, file: &str) -> Option<usize> {
        self.memory_config.ceiling_for(file)
    }

    fn nudge_interval(&self) -> usize {
        self.memory_config.nudge_interval
    }

    fn memory_search(&self, query: &str) -> Vec<(String, String)> {
        let results = self.memory_store.search(query);
        if results.is_empty() {
            // Fall back to regex search over memory/ files.
            self.search(query)
                .into_iter()
                .filter(|(name, _)| name.starts_with("memory/"))
                .map(|(name, lines)| (name, lines.join("\n")))
                .collect()
        } else {
            results.into_iter().map(|r| (r.key, r.snippet)).collect()
        }
    }

    fn skill_dirs(&self) -> Vec<std::path::PathBuf> {
        let skills_dir = self.path.join("skills");
        if !skills_dir.is_dir() {
            return vec![];
        }

        let mut dirs = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&skills_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() && path.join("SKILL.md").is_file() {
                    dirs.push(path);
                }
            }
        }
        dirs.sort();
        dirs
    }

    fn programs_dir(&self) -> Option<std::path::PathBuf> {
        let dir = self.path.join("programs");
        // Create it if it doesn't exist yet.
        if !dir.exists() {
            let _ = std::fs::create_dir_all(&dir);
        }
        Some(dir)
    }
}

fn workspace_child_path(root: &Path, name: &str) -> Result<PathBuf> {
    let rel = Path::new(name);
    if rel.is_absolute() {
        return Err(DysonError::Config(
            "workspace file path must be relative".into(),
        ));
    }
    for component in rel.components() {
        match component {
            Component::Normal(_) => {}
            _ => {
                return Err(DysonError::Config(
                    "workspace file path must not escape the workspace".into(),
                ));
            }
        }
    }
    // Refuse any existing prefix that is a symlink: `save()` writes
    // through this path, and a symlinked directory (or file) inside the
    // workspace would otherwise redirect the write outside the root.
    let mut accumulated = root.to_path_buf();
    for component in rel.components() {
        accumulated.push(component);
        match std::fs::symlink_metadata(&accumulated) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(DysonError::Config(
                    "workspace file path must not traverse a symlink".into(),
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(DysonError::Io(e)),
        }
    }
    Ok(root.join(rel))
}

// ---------------------------------------------------------------------------
// Path helpers
// ---------------------------------------------------------------------------

/// Recursively read all `.md` files under `dir`, inserting them into `files`
/// with keys prefixed by `prefix` (e.g., `kb/raw/article.md`).
///
/// Skips symlinks to avoid cycles.  Silently ignores unreadable entries.
// Per-file size cap on what we hydrate from the kb/ subtree at workspace
// load.  The in-memory file map is a `HashMap<String, String>` — every
// loaded file's bytes sit in RSS until the process restarts.  A 10 MB
// cap is generous enough for every JSON checkpoint / Markdown note /
// YAML config we've seen and small enough that an accidental kb/log/
// dump doesn't OOM the controller.
//
// Files over the cap are skipped at load with a `tracing::warn!`.  They
// remain readable via the in-tree `bash` / `read_file` tools and via
// the agent's direct filesystem access — only the workspace hashmap
// representation (and therefore /api/mind, ws.get, ws.search) is gated.
const KB_LOAD_FILE_MAX_BYTES: u64 = 10 * 1024 * 1024;

fn read_dir_recursive(dir: &Path, prefix: &str, files: &mut HashMap<String, String>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };

    for entry in entries.flatten() {
        let path = entry.path();

        // Skip symlinks.
        if path.is_symlink() {
            continue;
        }

        let name = entry.file_name().to_string_lossy().into_owned();

        if path.is_dir() {
            read_dir_recursive(&path, &format!("{prefix}/{name}"), files);
            continue;
        }
        if !path.is_file() {
            continue;
        }

        // Size gate — silently skip oversize files (with a warn so the
        // operator can find out why a particular path isn't surfacing).
        if let Ok(meta) = std::fs::metadata(&path)
            && meta.len() > KB_LOAD_FILE_MAX_BYTES
        {
            tracing::warn!(
                path = %path.display(),
                size_bytes = meta.len(),
                cap_bytes = KB_LOAD_FILE_MAX_BYTES,
                "skipped kb/ file over per-file load cap"
            );
            continue;
        }

        // Try to read as UTF-8 text.  Binary files (PDFs, images,
        // compiled blobs) fail here and are silently skipped — they
        // remain on disk and reachable through the agent's direct
        // filesystem tools, just not through the workspace map.  This
        // is the deliberate behavior: workspace lookup is text-only.
        if let Ok(content) = std::fs::read_to_string(&path) {
            files.insert(format!("{prefix}/{name}"), content);
        }
    }
}

// ---------------------------------------------------------------------------
// Date helpers
// ---------------------------------------------------------------------------

/// Get today's date as YYYY-MM-DD string.
pub(crate) fn chrono_today() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    unix_to_date(now)
}

/// Get yesterday's date as YYYY-MM-DD string.
fn chrono_yesterday() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    unix_to_date(now.saturating_sub(86400))
}

/// Convert Unix timestamp to YYYY-MM-DD string.
fn unix_to_date(secs: u64) -> String {
    let (y, m, d) = dyson_common::date::unix_to_ymd(secs);
    format!("{y:04}-{m:02}-{d:02}")
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_workspace() -> (PathBuf, FilesystemWorkspace) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("dyson-test-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ws = FilesystemWorkspace::load(&dir, MemoryConfig::default()).unwrap();
        (dir, ws)
    }

    #[test]
    fn save_refuses_to_follow_symlinked_subdir_out_of_workspace() {
        // SEC-09: a symlinked directory inside the workspace must not
        // let save() write outside the workspace root.
        let (dir, mut ws) = temp_workspace();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.join("notes")).unwrap();
        ws.set("notes/x.md", "pwned");
        let _ = ws.save();
        assert!(
            !outside.path().join("x.md").exists(),
            "workspace save followed a symlink out of the root"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn creates_default_files() {
        let (dir, ws) = temp_workspace();
        assert!(ws.get("SOUL.md").is_some());
        assert!(ws.get("IDENTITY.md").is_some());
        assert!(ws.get("AGENTS.md").is_some());
        assert!(ws.get("MEMORY.md").is_some());
        assert!(ws.get("HEARTBEAT.md").is_some());
        assert!(dir.join("SOUL.md").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preserves_existing_files() {
        let (dir, _) = temp_workspace();

        // Write a custom SOUL.md.
        std::fs::write(dir.join("SOUL.md"), "I am custom").unwrap();

        // Reload — should keep the custom content.
        let ws = FilesystemWorkspace::load(&dir, MemoryConfig::default()).unwrap();
        assert_eq!(ws.get("SOUL.md").unwrap(), "I am custom");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn journal_appends() {
        let (dir, mut ws) = temp_workspace();
        ws.journal("## Session started");
        ws.journal("Did some work");

        let today = FilesystemWorkspace::today_journal();
        let content = ws.get(&today).unwrap();
        assert!(content.contains("Session started"));
        assert!(content.contains("Did some work"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_persists_to_disk() {
        let (dir, mut ws) = temp_workspace();
        ws.set("MEMORY.md", "# Updated memory\n\nI learned something.");
        ws.save().unwrap();

        let on_disk = std::fs::read_to_string(dir.join("MEMORY.md")).unwrap();
        assert!(on_disk.contains("I learned something"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn system_prompt_composes_files() {
        let (dir, ws) = temp_workspace();
        let prompt = ws.system_prompt();
        assert!(prompt.contains("PERSONALITY"));
        assert!(prompt.contains("IDENTITY"));
        assert!(prompt.contains("LONG-TERM MEMORY"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn today_date_format() {
        let today = chrono_today();
        assert_eq!(today.len(), 10);
        assert_eq!(&today[4..5], "-");
        assert_eq!(&today[7..8], "-");
    }

    #[test]
    fn list_files_returns_sorted() {
        let (dir, ws) = temp_workspace();
        let files = ws.list_files();
        assert!(files.contains(&"SOUL.md".to_string()));
        assert!(files.contains(&"MEMORY.md".to_string()));
        // Verify sorted.
        let mut sorted = files.clone();
        sorted.sort();
        assert_eq!(files, sorted);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_finds_matches() {
        let (dir, mut ws) = temp_workspace();
        ws.set(
            "MEMORY.md",
            "# Memory\n\nI learned about Rust.\nRust is great.",
        );
        let results = ws.search("rust");
        assert!(!results.is_empty());
        let (name, lines) = &results.iter().find(|(n, _)| n == "MEMORY.md").unwrap();
        assert_eq!(name, "MEMORY.md");
        assert_eq!(lines.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_supports_regex() {
        let (dir, mut ws) = temp_workspace();
        ws.set(
            "MEMORY.md",
            "learned Rust in 2026\nlearned Go in 2025\nforgot Java",
        );
        // Regex: lines containing "learned" followed by a year
        let results = ws.search(r"learned\s+\w+\s+in\s+\d{4}");
        let (_, lines) = results.iter().find(|(n, _)| n == "MEMORY.md").unwrap();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("Rust"));
        assert!(lines[1].contains("Go"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_falls_back_on_invalid_regex() {
        let (dir, mut ws) = temp_workspace();
        ws.set("MEMORY.md", "open bracket [ here\nno bracket here");
        // "[" is invalid regex — should fall back to literal substring match
        let results = ws.search("[");
        let (_, lines) = results.iter().find(|(n, _)| n == "MEMORY.md").unwrap();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("open bracket"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn creates_user_md_default() {
        let (dir, ws) = temp_workspace();
        assert!(ws.get("USER.md").is_some());
        assert!(dir.join("USER.md").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn system_prompt_includes_user_profile() {
        let (dir, ws) = temp_workspace();
        let prompt = ws.system_prompt();
        assert!(prompt.contains("USER PROFILE"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn char_limit_returns_configured_limits() {
        let (dir, ws) = temp_workspace();
        assert_eq!(ws.char_limit("MEMORY.md"), Some(2500));
        assert_eq!(ws.char_limit("USER.md"), Some(1375));
        assert_eq!(ws.char_limit("SOUL.md"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn char_ceiling_is_above_soft_target() {
        let (dir, ws) = temp_workspace();
        // Default overflow factor is 1.35.  2500 * 1.35 = 3375.
        let target = ws.char_limit("MEMORY.md").unwrap();
        let ceiling = ws.char_ceiling("MEMORY.md").unwrap();
        assert!(
            ceiling > target,
            "ceiling must exceed soft target for fuzzy limits"
        );
        assert_eq!(ceiling, 3375);
        // Files with no soft target have no ceiling.
        assert_eq!(ws.char_ceiling("SOUL.md"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nudge_interval_returns_default() {
        let (dir, ws) = temp_workspace();
        assert_eq!(ws.nudge_interval(), 7);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn memory_search_via_fts5() {
        let (dir, mut ws) = temp_workspace();
        ws.set(
            "memory/notes/rust.md",
            "Rust is a systems programming language.",
        );
        ws.save().unwrap();

        let results = ws.memory_search("rust programming");
        assert!(!results.is_empty());
        assert_eq!(results[0].0, "memory/notes/rust.md");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn memory_search_falls_back_to_regex() {
        let (dir, mut ws) = temp_workspace();
        // Add a journal with content, but don't go through set (which indexes).
        // Actually set() does index, but let's test the fallback path by
        // searching for something that FTS5 won't match but regex will.
        ws.set("memory/2026-03-20.md", "talked about XYZ123 today");
        ws.save().unwrap();

        // FTS5 should find it by word match
        let results = ws.memory_search("XYZ123");
        assert!(!results.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn skill_dirs_returns_empty_when_no_skills() {
        let (dir, ws) = temp_workspace();
        // skills/ directory exists but is empty
        assert!(dir.join("skills").is_dir());
        assert!(ws.skill_dirs().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn skill_dirs_discovers_skill_directories() {
        let (dir, ws) = temp_workspace();
        let skills_dir = dir.join("skills");

        // Create skill directories with SKILL.md
        let cr = skills_dir.join("code-review");
        std::fs::create_dir_all(&cr).unwrap();
        std::fs::write(
            cr.join("SKILL.md"),
            "---\nname: code-review\n---\n\nReview code.",
        )
        .unwrap();

        let wr = skills_dir.join("writing");
        std::fs::create_dir_all(&wr).unwrap();
        std::fs::write(
            wr.join("SKILL.md"),
            "---\nname: writing\n---\n\nWrite well.",
        )
        .unwrap();

        // A directory without SKILL.md should be ignored
        let orphan = skills_dir.join("orphan");
        std::fs::create_dir_all(&orphan).unwrap();

        let dirs = ws.skill_dirs();
        assert_eq!(dirs.len(), 2, "should find exactly 2 skill directories");
        let names: Vec<String> = dirs
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"code-review".to_string()));
        assert!(names.contains(&"writing".to_string()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn skill_dirs_ignores_flat_files() {
        let (dir, ws) = temp_workspace();
        let skills_dir = dir.join("skills");

        // A flat .md file is not a skill.
        std::fs::write(skills_dir.join("legacy.md"), "old style").unwrap();

        // A proper skill directory
        let proper = skills_dir.join("proper");
        std::fs::create_dir_all(&proper).unwrap();
        std::fs::write(
            proper.join("SKILL.md"),
            "---\nname: proper\n---\n\nProper skill.",
        )
        .unwrap();

        let dirs = ws.skill_dirs();
        assert_eq!(dirs.len(), 1, "should only find directory-based skills");
        assert!(dirs[0].file_name().unwrap() == "proper");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn creates_skills_directory() {
        let (dir, _ws) = temp_workspace();
        assert!(
            dir.join("skills").is_dir(),
            "workspace load should create skills/ directory"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fresh_workspace_gets_layout_and_version_marker() {
        let (dir, _ws) = temp_workspace();
        for sub in ["memory", "memory/notes", "skills", "kb/raw", "kb/wiki"] {
            assert!(dir.join(sub).is_dir(), "load should create {sub}/");
        }
        assert_eq!(
            std::fs::read_to_string(dir.join(VERSION_FILE))
                .unwrap()
                .trim(),
            WORKSPACE_VERSION.to_string()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn workspace_with_other_version_marker_is_refused() {
        let (dir, _ws) = temp_workspace();
        std::fs::write(dir.join(VERSION_FILE), "2\n").unwrap();
        let err = FilesystemWorkspace::load(&dir, MemoryConfig::default())
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("reads only workspace version 3"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_reads_skill_files_into_hashmap() {
        let (dir, _ws) = temp_workspace();

        // Create a skill on disk.
        let skill_dir = dir.join("skills/diagnostics");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: diagnostics\ndescription: Run diagnostics\n---\n\nStep 1: Check logs.",
        )
        .unwrap();

        // Reload workspace — skill should now be in the files HashMap.
        let ws = FilesystemWorkspace::load(&dir, MemoryConfig::default()).unwrap();
        let content = ws.get("skills/diagnostics/SKILL.md");
        assert!(
            content.is_some(),
            "skills/diagnostics/SKILL.md should be loadable via ws.get()"
        );
        assert!(content.unwrap().contains("Step 1: Check logs."));

        let _ = std::fs::remove_dir_all(&dir);
    }

    // -------------------------------------------------------------------
    // Memory subdirectory and nested path tests
    // -------------------------------------------------------------------

    #[test]
    fn set_and_get_nested_memory_path() {
        let (dir, mut ws) = temp_workspace();
        ws.set("memory/notes/rust.md", "Rust notes");
        assert_eq!(ws.get("memory/notes/rust.md").unwrap(), "Rust notes");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_creates_parent_directories() {
        let (dir, mut ws) = temp_workspace();
        ws.set("memory/notes/deep/nested.md", "Deeply nested file");
        ws.save().unwrap();

        let on_disk = std::fs::read_to_string(dir.join("memory/notes/deep/nested.md")).unwrap();
        assert_eq!(on_disk, "Deeply nested file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_creates_entry_if_missing() {
        let (dir, mut ws) = temp_workspace();
        let journal = "memory/2099-01-01.md";
        assert!(ws.get(journal).is_none());

        ws.append(journal, "First entry");
        assert_eq!(ws.get(journal).unwrap(), "First entry");

        ws.append(journal, "Second entry");
        let content = ws.get(journal).unwrap();
        assert!(content.contains("First entry"));
        assert!(content.contains("Second entry"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_skips_when_no_dirty_files() {
        let (dir, ws) = temp_workspace();
        // No modifications — save should succeed without writing.
        ws.save().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reload_picks_up_disk_changes() {
        let (dir, mut ws) = temp_workspace();
        ws.set("MEMORY.md", "original");
        ws.save().unwrap();
        drop(ws);

        // Modify on disk outside the workspace.
        std::fs::write(dir.join("MEMORY.md"), "modified on disk").unwrap();

        let ws = FilesystemWorkspace::load(&dir, MemoryConfig::default()).unwrap();
        assert_eq!(ws.get("MEMORY.md").unwrap(), "modified on disk");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -------------------------------------------------------------------
    // Knowledge base tests
    // -------------------------------------------------------------------

    #[test]
    fn creates_kb_directories() {
        let (dir, _ws) = temp_workspace();
        assert!(dir.join("kb").is_dir());
        assert!(dir.join("kb/raw").is_dir());
        assert!(dir.join("kb/wiki").is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kb_files_loaded_recursively_from_disk() {
        let (dir, _ws) = temp_workspace();

        // Create nested KB files on disk.
        std::fs::write(
            dir.join("kb/raw/article.md"),
            "# Raw Article\n\nSome source material.",
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("kb/wiki/rust")).unwrap();
        std::fs::write(
            dir.join("kb/wiki/rust/ownership.md"),
            "# Ownership\n\nRust ownership explained.",
        )
        .unwrap();
        std::fs::write(
            dir.join("kb/INDEX.md"),
            "# KB Index\n\n- ownership: Rust ownership",
        )
        .unwrap();

        // Reload workspace — KB files should be in the HashMap.
        let ws = FilesystemWorkspace::load(&dir, MemoryConfig::default()).unwrap();

        assert!(ws.get("kb/raw/article.md").is_some());
        assert!(ws.get("kb/wiki/rust/ownership.md").is_some());
        assert!(ws.get("kb/INDEX.md").is_some());

        let content = ws.get("kb/wiki/rust/ownership.md").unwrap();
        assert!(content.contains("Rust ownership explained"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kb_files_indexed_in_fts5() {
        let (dir, mut ws) = temp_workspace();
        ws.set(
            "kb/raw/transformers.md",
            "Transformers use self-attention mechanisms for sequence modeling.",
        );
        ws.save().unwrap();

        let results = ws.memory_search("self-attention transformers");
        assert!(!results.is_empty());
        assert_eq!(results[0].0, "kb/raw/transformers.md");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kb_files_indexed_on_reload() {
        let (dir, mut ws) = temp_workspace();

        // Write a KB file via workspace (indexes it).
        ws.set(
            "kb/wiki/diffusion.md",
            "Diffusion models learn to denoise data.",
        );
        ws.save().unwrap();
        drop(ws);

        // Reload — the file should be re-indexed from disk.
        let ws = FilesystemWorkspace::load(&dir, MemoryConfig::default()).unwrap();
        let results = ws.memory_search("diffusion denoise");
        assert!(!results.is_empty());
        assert_eq!(results[0].0, "kb/wiki/diffusion.md");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kb_index_in_system_prompt() {
        let (dir, mut ws) = temp_workspace();
        ws.set(
            "kb/INDEX.md",
            "# Knowledge Base\n\n- transformers: Attention-based models\n- diffusion: Denoising models",
        );

        let prompt = ws.system_prompt();
        assert!(
            prompt.contains("KNOWLEDGE BASE"),
            "system prompt should include KB index"
        );
        assert!(prompt.contains("transformers"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kb_index_absent_not_in_system_prompt() {
        let (dir, ws) = temp_workspace();
        let prompt = ws.system_prompt();
        assert!(
            !prompt.contains("KNOWLEDGE BASE"),
            "system prompt should not include KB section when INDEX.md is absent"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // H1: workspace mutations must reject path-traversal names so a caller that
    // forgets to validate cannot escape the workspace root.

    #[test]
    fn set_then_save_rejects_parent_escape() {
        let (dir, mut ws) = temp_workspace();
        let parent = dir.parent().unwrap().to_path_buf();
        let sibling_name = format!("escape-sibling-{}", std::process::id());
        let sibling = parent.join(&sibling_name);
        let _ = std::fs::remove_file(&sibling);

        // Caller forgets to validate and passes a parent-escape key.
        ws.set(&format!("../{sibling_name}"), "evil");
        let _ = ws.save();

        assert!(
            !sibling.exists(),
            "save() must refuse to write outside the workspace root"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_rejects_absolute_path() {
        let (dir, mut ws) = temp_workspace();
        let outside = std::env::temp_dir().join(format!(
            "dyson-escape-abs-{}-{}",
            std::process::id(),
            rand_suffix()
        ));
        let _ = std::fs::remove_file(&outside);

        ws.set(outside.to_str().unwrap(), "evil");
        let _ = ws.save();

        assert!(
            !outside.exists(),
            "save() must refuse to write to an absolute path"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_then_save_rejects_parent_escape() {
        let (dir, mut ws) = temp_workspace();
        let parent = dir.parent().unwrap().to_path_buf();
        let sibling_name = format!("escape-sibling-append-{}", std::process::id());
        let sibling = parent.join(&sibling_name);
        let _ = std::fs::remove_file(&sibling);

        ws.append(&format!("../{sibling_name}"), "evil");
        let _ = ws.save();

        assert!(
            !sibling.exists(),
            "save() must refuse to write outside the workspace root via append"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn rand_suffix() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SUFFIX: AtomicU64 = AtomicU64::new(0);
        SUFFIX.fetch_add(1, Ordering::Relaxed)
    }

    // ---- kb/ subtree loads .json alongside .md ---------------------------

    #[test]
    fn kb_subtree_round_trips_arbitrary_text_files() {
        // The composer-upload flow + security_engineer resume path
        // surfaced the original bug (.md-only filter dropped checkpoint
        // JSON on workspace reload).  The fix went further: any text
        // file in kb/ round-trips now, with binaries naturally skipped
        // by the read-as-UTF-8 attempt and oversize files skipped by
        // KB_LOAD_FILE_MAX_BYTES.
        let dir = std::env::temp_dir().join(format!("dyson-kb-any-{}", rand_suffix()));
        let _ = std::fs::create_dir_all(&dir);

        // Drop a variety of text formats across the kb/ tree.
        let cases: &[(&str, &str)] = &[
            ("kb/notes/idea.md", "# idea"),
            (
                "kb/security-harness/checkpoints/sec-fake-1.json",
                r#"{"schema_version":1,"run_id":"sec-fake-1"}"#,
            ),
            ("kb/config/sample.yaml", "key: value\n"),
            ("kb/data/list.txt", "one\ntwo\nthree\n"),
            ("kb/queries.sql", "select 1;"),
            ("kb/notes/no-extension", "still text"),
        ];
        {
            let mut ws =
                FilesystemWorkspace::load(&dir, MemoryConfig::default()).expect("fresh workspace");
            for (name, body) in cases {
                ws.set(name, body);
            }
            ws.save().expect("save");
        }

        let ws2 = FilesystemWorkspace::load(&dir, MemoryConfig::default()).expect("reload");
        for (name, expected) in cases {
            assert_eq!(
                ws2.get(name).as_deref(),
                Some(*expected),
                "kb/ round-trip lost {name} — workspace loader should accept any text file"
            );
        }

        // Binary file in kb/ — read_to_string returns Err on invalid
        // UTF-8, so the file is silently skipped and `get` returns None.
        // The file remains on disk and reachable through the agent's
        // direct filesystem tools.
        let bin_path = dir.join("kb").join("blob.bin");
        std::fs::create_dir_all(bin_path.parent().unwrap()).unwrap();
        std::fs::write(&bin_path, [0u8, 159, 146, 150]).unwrap(); // invalid UTF-8
        let ws3 = FilesystemWorkspace::load(&dir, MemoryConfig::default()).expect("reload bin");
        assert!(
            ws3.get("kb/blob.bin").is_none(),
            "binary files should be skipped by the UTF-8 decode boundary"
        );
        assert!(
            bin_path.exists(),
            "the binary itself must still be on disk — workspace skip is a load-time gate, not a delete"
        );

        // Oversize text file — over KB_LOAD_FILE_MAX_BYTES, gets
        // skipped at load with a warn.  We don't actually allocate
        // 10 MB here; we just verify the gate by writing a small
        // sentinel file that exceeds a deliberately tiny cap in the
        // assertion path (this test pins the gate's existence, not
        // the exact limit — KB_LOAD_FILE_MAX_BYTES is the
        // production value).
        let large_path = dir.join("kb").join("oversize.txt");
        // Write 16 MB to exceed the 10 MB cap.
        let chunk = "x".repeat(1024 * 1024); // 1 MB
        let mut content = String::with_capacity(16 * 1024 * 1024);
        for _ in 0..16 {
            content.push_str(&chunk);
        }
        std::fs::write(&large_path, &content).unwrap();
        let ws4 = FilesystemWorkspace::load(&dir, MemoryConfig::default()).expect("reload large");
        assert!(
            ws4.get("kb/oversize.txt").is_none(),
            "files larger than KB_LOAD_FILE_MAX_BYTES should be skipped"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
