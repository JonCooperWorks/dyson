//! Local targets: paths under `/workspace` that a launcher reads or mounts
//! into a scanner container (Source scan, Image scan, Strix, API test's
//! schema and auth files). One rule for all of them, mirrored by the
//! launchers after they resolve symlinks:
//!
//! - written `./x`, `../x` or `/x`, resolved lexically under `/workspace`;
//! - no `,`, `"`, `=` or control character, which could change the meaning
//!   of a `docker run --mount` option;
//! - no hidden component (one starting with `.`): `.git`, `.state` (a
//!   run's scratch, where another run's hostile checkout lives), `.auth`
//!   and the like are never a target;
//! - neither inside Glitch's own state nor a directory that holds it, such as
//!   `/workspace` itself: `/workspace/kb/testing` (every run's directory),
//!   `/workspace/kb/glitch` (agent sessions) and `/workspace/kb/ledger` (the
//!   findings record). Scanning another run's checkout is how a hostile
//!   repository reaches a launcher, and a scanner that can write its target
//!   could rewrite the record.

use std::path::{Component, Path, PathBuf};

pub(crate) const ROOT: &str = "/workspace";
/// The prefixes that make a target a local path.
pub(crate) const LOCAL: [&str; 3] = ["./", "../", "/"];
/// Glitch's own state under the workspace.
pub(crate) const STATE: [&str; 3] = [
    "/workspace/kb/testing",
    "/workspace/kb/glitch",
    "/workspace/kb/ledger",
];

pub(crate) fn is_local(target: &str) -> bool {
    LOCAL.iter().any(|prefix| target.starts_with(prefix))
}

/// Lexical `..`/`.` resolution (the path need not exist).
pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::ParentDir => {
                out.pop();
            }
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    out
}

/// A local target resolved under `/workspace` and checked as the module
/// says. `hidden_ok` lets an operator-only credential file live in a
/// hidden directory (`/workspace/.auth/...`); every other caller passes
/// false.
pub(crate) fn resolve(target: &str, what: &str, hidden_ok: bool) -> Result<PathBuf, String> {
    if !is_local(target) {
        return Err(format!(
            "{what} must be a path under {ROOT} (./path or {ROOT}/path)"
        ));
    }
    if target
        .chars()
        .any(|c| c.is_control() || matches!(c, ',' | '"' | '='))
    {
        return Err(format!(
            "{what} must not contain commas, quotes, '=' or control characters"
        ));
    }
    let path = normalize(&Path::new(ROOT).join(target));
    if !path.starts_with(ROOT) {
        return Err(format!("{what} must stay under {ROOT}"));
    }
    let inside = path.strip_prefix(ROOT).unwrap_or(&path);
    if !hidden_ok
        && inside
            .components()
            .any(|part| part.as_os_str().as_encoded_bytes().starts_with(b"."))
    {
        return Err(format!(
            "{what} must not be in a hidden directory or file (a name starting with '.')"
        ));
    }
    if STATE
        .iter()
        .any(|state| path.starts_with(state) || Path::new(state).starts_with(&path))
    {
        return Err(format!(
            "{what} must not be, or contain, Glitch's run, session or ledger directories ({}); name one project directory under {ROOT}",
            STATE.join(", ")
        ));
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_resolve_under_the_workspace() {
        for (input, want) in [
            ("./app", "/workspace/app"),
            ("./repo/../app", "/workspace/app"),
            ("/workspace/app/Dockerfile", "/workspace/app/Dockerfile"),
            ("./--config", "/workspace/--config"),
            ("./kb/notes", "/workspace/kb/notes"),
            ("./.git/../app", "/workspace/app"),
        ] {
            assert_eq!(
                resolve(input, "x", false).unwrap(),
                Path::new(want),
                "{input}"
            );
        }
    }

    #[test]
    fn mount_options_hidden_paths_and_run_directories_are_refused() {
        for input in [
            "app",
            "../../etc",
            "/etc/passwd",
            "/workspace/../etc",
            "./a,source=/root",
            "./a\"b",
            "./--config=evil",
            "./a\nb",
            "./a\u{0}b",
            "./.git",
            "./app/.git/config",
            "./.auth/api.example.test/token",
            "/workspace/kb/testing",
            "/workspace/kb/testing/0123456789abcdef0123456789abcdef/.state/src",
            "/workspace/kb/testing/0123456789abcdef0123456789abcdef/report",
            "./kb/glitch/session",
            "./x/../kb/testing/abc",
            "./",
            "/workspace",
            "./app/..",
            "./kb",
            "./kb/",
            "./kb/ledger",
            "./kb/ledger/findings.jsonl",
        ] {
            assert!(resolve(input, "x", false).is_err(), "{input:?}");
        }
        assert_eq!(
            resolve("./.auth/api.example.test/token", "x", true).unwrap(),
            Path::new("/workspace/.auth/api.example.test/token")
        );
        assert!(resolve("./kb/testing/x", "x", true).is_err());
        assert!(resolve("./a,b", "x", true).is_err());
    }
}
