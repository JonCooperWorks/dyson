// ===========================================================================
// ListFiles tool — glob-based file discovery.
// ===========================================================================

use std::fmt::Write;

use async_trait::async_trait;

use crate::tool::{Tool, ToolContext, ToolOutput};
use dyson_core::error::Result;

/// Maximum number of results to return.
const MAX_RESULTS: usize = 1000;

pub struct ListFilesTool;

#[async_trait]
impl Tool for ListFilesTool {
    fn name(&self) -> &str {
        "list_files"
    }

    fn description(&self) -> &str {
        "List files matching a glob pattern (e.g. '**/*.rs', 'src/*.py'). \
         Returns relative paths, one per line. Capped at 1000 results."
    }

    fn agent_only(&self) -> bool {
        true
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Glob pattern to match files (e.g. '**/*.rs', 'src/**/*.ts')"
                },
                "path": {
                    "type": "string",
                    "description": "Subdirectory to search in (relative to working directory). Defaults to working directory."
                }
            },
            "required": ["pattern"]
        })
    }

    async fn run(&self, input: &serde_json::Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let pattern = crate::tool::required_str(input, "pattern", "list_files")?;
        let confined = ctx.cyber_workspace.is_some() || ctx.sandbox_bypass.is_none();

        if confined
            && (pattern.starts_with('/')
                || std::path::Path::new(pattern).is_absolute()
                || std::path::Path::new(pattern).components().any(|c| {
                    matches!(
                        c,
                        std::path::Component::ParentDir
                            | std::path::Component::RootDir
                            | std::path::Component::Prefix(_)
                    )
                }))
        {
            let msg = if ctx.cyber_workspace.is_some() {
                "cyber workspace confinement: glob pattern cannot be absolute or contain '..'"
            } else {
                "sandbox confinement: glob pattern cannot be absolute or contain '..'"
            };
            return Ok(ToolOutput::error(msg));
        }

        let base_dir = match input["path"].as_str() {
            Some(sub) => match ctx.resolve_path(sub) {
                Ok(p) => p.into_path_buf(),
                Err(e) => return Ok(e),
            },
            None => ctx.working_dir.clone(),
        };

        if !base_dir.exists() {
            return Ok(ToolOutput::error(format!(
                "directory does not exist: '{}'",
                base_dir.display()
            )));
        }

        // Build the full glob pattern.
        let full_pattern = base_dir.join(pattern);
        let full_pattern_str = full_pattern.to_string_lossy();

        let entries = match glob::glob(&full_pattern_str) {
            Ok(paths) => paths,
            Err(e) => {
                return Ok(ToolOutput::error(format!("invalid glob pattern: {e}")));
            }
        };

        let working_dir_canon = crate::tool::canonical_or_self(&ctx.working_dir);

        let mut results = Vec::with_capacity(64);
        for entry in entries {
            if results.len() >= MAX_RESULTS {
                break;
            }
            match entry {
                Ok(path) => {
                    if confined {
                        let Ok(canon) = path.canonicalize() else {
                            continue;
                        };
                        if !canon.starts_with(&working_dir_canon) {
                            continue;
                        }
                        if let Some(ws) = &ctx.cyber_workspace
                            && crate::cyber::validate_cyber_read_path(ws, &canon).is_err()
                        {
                            continue;
                        }
                    }
                    // Make path relative to working dir.
                    let rel = path
                        .strip_prefix(&working_dir_canon)
                        .map(std::path::Path::to_path_buf)
                        .unwrap_or_else(|_| {
                            path.strip_prefix(&ctx.working_dir)
                                .map(std::path::Path::to_path_buf)
                                .unwrap_or(path)
                        });
                    results.push(rel.to_string_lossy().into_owned());
                }
                Err(e) => {
                    tracing::debug!(error = %e, "glob entry error — skipping");
                }
            }
        }

        if results.is_empty() {
            return Ok(ToolOutput::success("No files matched the pattern."));
        }

        let mut output = results.join("\n");
        if results.len() >= MAX_RESULTS {
            write!(&mut output, "\n\n... (truncated at {MAX_RESULTS} results)").unwrap();
        }

        Ok(ToolOutput::success(output))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::ToolContext;

    #[tokio::test]
    async fn list_files_glob() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.rs"), "").unwrap();
        std::fs::write(tmp.path().join("b.rs"), "").unwrap();
        std::fs::write(tmp.path().join("c.txt"), "").unwrap();

        let tool = ListFilesTool;
        let input = serde_json::json!({"pattern": "*.rs"});
        let output = tool
            .run(&input, &ToolContext::for_test(tmp.path()))
            .await
            .unwrap();
        assert!(!output.is_error);
        assert!(output.content.contains("a.rs"));
        assert!(output.content.contains("b.rs"));
        assert!(!output.content.contains("c.txt"));
    }

    #[tokio::test]
    async fn invalid_pattern() {
        let tmp = tempfile::tempdir().unwrap();
        let tool = ListFilesTool;
        let input = serde_json::json!({"pattern": "[invalid"});
        let output = tool
            .run(&input, &ToolContext::for_test(tmp.path()))
            .await
            .unwrap();
        assert!(output.is_error);
    }

    #[test]
    fn is_agent_only() {
        assert!(ListFilesTool.agent_only());
    }

    #[tokio::test]
    async fn list_empty_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let tool = ListFilesTool;
        let input = serde_json::json!({"pattern": "*"});
        let output = tool
            .run(&input, &ToolContext::for_test(tmp.path()))
            .await
            .unwrap();
        assert!(!output.is_error);
        assert!(output.content.contains("No files matched"));
    }

    #[tokio::test]
    async fn list_truncates_at_max_results() {
        let tmp = tempfile::tempdir().unwrap();
        // Create more than MAX_RESULTS files.
        for i in 0..1005 {
            std::fs::write(tmp.path().join(format!("file_{i:04}.txt")), "").unwrap();
        }

        let tool = ListFilesTool;
        let input = serde_json::json!({"pattern": "*.txt"});
        let output = tool
            .run(&input, &ToolContext::for_test(tmp.path()))
            .await
            .unwrap();
        assert!(!output.is_error);
        assert!(output.content.contains("truncated"));
    }

    #[tokio::test]
    async fn list_files_rejects_absolute_and_parent_traversal_patterns_when_sandboxed() {
        // Regression for security review finding #63.
        let work = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "top secret").unwrap();
        std::fs::write(work.path().join("inside.txt"), "ok").unwrap();

        let tool = ListFilesTool;
        let ctx = ToolContext::for_test(work.path());

        let abs_pattern = format!("{}/*", outside.path().display());
        for bad_pattern in [abs_pattern.as_str(), "/etc/*", "../*", "sub/../../etc/*"] {
            let out = tool
                .run(
                    &serde_json::json!({"path": ".", "pattern": bad_pattern}),
                    &ctx,
                )
                .await
                .unwrap();
            assert!(
                out.is_error,
                "pattern {bad_pattern:?} must be refused under sandbox: {}",
                out.content
            );
            assert!(
                out.content.contains("confinement"),
                "unexpected error for {bad_pattern:?}: {}",
                out.content
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn list_files_drops_symlink_results_escaping_working_dir() {
        // Regression for security review finding #63 (symlink escape via glob).
        let work = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, "top secret").unwrap();
        std::fs::write(work.path().join("inside.txt"), "ok").unwrap();
        std::os::unix::fs::symlink(&secret, work.path().join("escape_file.txt")).unwrap();
        std::os::unix::fs::symlink(outside.path(), work.path().join("escape_dir")).unwrap();

        let tool = ListFilesTool;
        let ctx = ToolContext::for_test(work.path());

        let out = tool
            .run(&serde_json::json!({"pattern": "*"}), &ctx)
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("inside.txt"), "{}", out.content);
        assert!(
            !out.content.contains("escape_file.txt"),
            "symlink to outside file must be dropped: {}",
            out.content
        );
        assert!(
            !out.content.contains("escape_dir"),
            "symlink to outside dir must be dropped: {}",
            out.content
        );

        let out_nested = tool
            .run(&serde_json::json!({"pattern": "escape_dir/*"}), &ctx)
            .await
            .unwrap();
        assert!(!out_nested.is_error, "{}", out_nested.content);
        assert!(
            out_nested.content.contains("No files matched"),
            "glob traversing symlinked dir outside working dir must return nothing: {}",
            out_nested.content
        );
    }
}
