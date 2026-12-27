use async_trait::async_trait;
use regex::RegexBuilder;
use serde_json::json;
use std::collections::BTreeSet;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult};
use zeroclaw_config::policy::SecurityPolicy;

const MAX_RESULTS: usize = 1000;
const MAX_OUTPUT_BYTES: usize = 1_048_576; // 1 MB
const TIMEOUT_SECS: u64 = 30;

pub struct ContentSearchTool {
    security: Arc<SecurityPolicy>,
    backend: SearchBackend,
}

impl ContentSearchTool {
    pub fn new(security: Arc<SecurityPolicy>) -> Self {
        Self {
            security,
            backend: detect_search_backend(),
        }
    }

    #[cfg(test)]
    fn new_with_backend(security: Arc<SecurityPolicy>, backend: SearchBackend) -> Self {
        Self { security, backend }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SearchBackend {
    Ripgrep,
    Grep,
    Internal,
}

fn detect_search_backend() -> SearchBackend {
    if which::which("rg").is_ok() {
        SearchBackend::Ripgrep
    } else if which::which("grep").is_ok() {
        SearchBackend::Grep
    } else {
        SearchBackend::Internal
    }
}

#[async_trait]
impl Tool for ContentSearchTool {
    fn name(&self) -> &str {
        "content_search"
    }

    fn description(&self) -> &str {
        "Search file contents by regex pattern within the workspace. \
         Supports ripgrep (rg) with grep or internal fallback. \
         Output modes: 'content' (matching lines with context), \
         'files_with_matches' (file paths only), 'count' (match counts per file). \
         Example: pattern='fn main', include='*.rs', output_mode='content'."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Regular expression pattern to search for"
                },
                "path": {
                    "type": "string",
                    "description": "Directory to search in, relative to workspace root. Defaults to '.'",
                    "default": "."
                },
                "output_mode": {
                    "type": "string",
                    "description": "Output format: 'content' (matching lines), 'files_with_matches' (paths only), 'count' (match counts)",
                    "enum": ["content", "files_with_matches", "count"],
                    "default": "content"
                },
                "include": {
                    "type": "string",
                    "description": "File glob filter, e.g. '*.rs', '*.{ts,tsx}'"
                },
                "case_sensitive": {
                    "type": "boolean",
                    "description": "Case-sensitive matching. Defaults to true",
                    "default": true
                },
                "context_before": {
                    "type": "integer",
                    "description": "Lines of context before each match (content mode only)",
                    "default": 0
                },
                "context_after": {
                    "type": "integer",
                    "description": "Lines of context after each match (content mode only)",
                    "default": 0
                },
                "multiline": {
                    "type": "boolean",
                    "description": "Enable multiline matching (ripgrep only, errors on non-ripgrep fallback)",
                    "default": false
                },
                "max_results": {
                    "type": "integer",
                    "description": "Maximum number of results to return. Defaults to 1000",
                    "default": 1000
                }
            },
            "required": ["pattern"]
        })
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        // --- Parse parameters ---
        let pattern = args
            .get("pattern")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"param": "pattern"})),
                    "content_search: missing pattern parameter"
                );
                anyhow::Error::msg("Missing 'pattern' parameter")
            })?;

        if pattern.is_empty() {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some("Empty pattern is not allowed.".into()),
            });
        }

        let search_path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");

        let output_mode = args
            .get("output_mode")
            .and_then(|v| v.as_str())
            .unwrap_or("content");

        if !matches!(output_mode, "content" | "files_with_matches" | "count") {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!(
                    "Invalid output_mode '{output_mode}'. Allowed values: content, files_with_matches, count."
                )),
            });
        }

        let include = args.get("include").and_then(|v| v.as_str());

        // A mistyped value such as "false" or "20" must not silently fall back
        // to the default, or the search runs with options the caller did not ask for.
        let parsed = (|| {
            Ok::<_, String>((
                optional_bool_arg(&args, "case_sensitive")?.unwrap_or(true),
                optional_u64_arg(&args, "context_before")?.unwrap_or(0) as usize,
                optional_u64_arg(&args, "context_after")?.unwrap_or(0) as usize,
                optional_bool_arg(&args, "multiline")?.unwrap_or(false),
                optional_u64_arg(&args, "max_results")?
                    .map(|v| v as usize)
                    .unwrap_or(MAX_RESULTS)
                    .min(MAX_RESULTS),
            ))
        })();
        let (case_sensitive, context_before, context_after, multiline, max_results) = match parsed {
            Ok(values) => values,
            Err(error) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(error),
                });
            }
        };

        // Rate limiting and path-allowlist checks are applied by the
        // RateLimitedTool + PathGuardedTool wrappers at registration time
        // (see zeroclaw-runtime::tools::mod).

        // Path-shape checks only; the allowlist gate is
        // `SecurityPolicy::is_resolved_path_readable` after canonicalize
        // (sees `allowed_roots` ∪ `allowed_roots_read_only`).
        if search_path.contains("../") || search_path.contains("..\\") || search_path == ".." {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some("Path traversal ('..') is not allowed.".into()),
            });
        }

        // --- Resolve search directory ---
        let resolved_path = self.security.resolve_tool_path(search_path);

        let resolved_canon = match std::fs::canonicalize(&resolved_path) {
            Ok(p) => p,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(format!("Cannot resolve path '{search_path}': {e}")),
                });
            }
        };

        if !self.security.is_resolved_path_readable(&resolved_canon) {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!(
                    "Resolved path for '{search_path}' is outside the allowed workspace."
                )),
            });
        }

        // A de-verbatimized Windows path is safe to hand to legacy grep only
        // when it still identifies the exact path that passed authorization.
        // Otherwise use the internal backend, which opens the canonical path.
        let backend = effective_search_backend(self.backend, &resolved_canon, &self.security);

        // --- Multiline check for non-ripgrep fallbacks ---
        if multiline && backend != SearchBackend::Ripgrep {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(
                    "Multiline matching requires ripgrep (rg), which is not available.".into(),
                ),
            });
        }

        // --- Parse and format output ---
        let workspace = &self.security.workspace_dir;
        let workspace_canon =
            std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.clone());

        let formatted = match backend {
            SearchBackend::Ripgrep | SearchBackend::Grep => {
                let raw_stdout = match self
                    .execute_external_search(
                        backend,
                        pattern,
                        &resolved_canon,
                        output_mode,
                        include,
                        case_sensitive,
                        context_before,
                        context_after,
                        multiline,
                    )
                    .await
                {
                    Ok(output) => output,
                    Err(result) => return Ok(result),
                };

                if backend == SearchBackend::Ripgrep {
                    format_rg_output(&raw_stdout, &workspace_canon, output_mode, max_results)
                } else {
                    // grep receives a de-verbatimized search path (see build_grep_command), so its
                    // output paths are de-verbatimized too — relativize against a matching prefix.
                    let ws = strip_verbatim_prefix(&workspace_canon);
                    format_grep_output(&raw_stdout, ws.as_ref(), output_mode, max_results)
                }
            }
            SearchBackend::Internal => {
                let pattern = pattern.to_string();
                let resolved_canon = resolved_canon.clone();
                let workspace_canon = workspace_canon.clone();
                let output_mode = output_mode.to_string();
                let include = include.map(str::to_string);
                let security = (*self.security).clone();
                let deadline = Instant::now() + Duration::from_secs(TIMEOUT_SECS);

                let task = tokio::task::spawn_blocking(move || {
                    run_internal_search_with_deadline(
                        &pattern,
                        &resolved_canon,
                        &workspace_canon,
                        &output_mode,
                        include.as_deref(),
                        case_sensitive,
                        context_before,
                        context_after,
                        max_results,
                        &security,
                        deadline,
                    )
                });

                match tokio::time::timeout(Duration::from_secs(TIMEOUT_SECS), task).await {
                    Ok(Ok(Ok(output))) => output,
                    Ok(Ok(Err(e))) => {
                        return Ok(ToolResult {
                            success: false,
                            output: ToolOutput::default(),
                            error: Some(format!("Search error: {e}")),
                        });
                    }
                    Ok(Err(e)) => {
                        return Ok(ToolResult {
                            success: false,
                            output: ToolOutput::default(),
                            error: Some(format!("Search task failed: {e}")),
                        });
                    }
                    Err(_) => {
                        return Ok(ToolResult {
                            success: false,
                            output: ToolOutput::default(),
                            error: Some(format!("Search timed out after {TIMEOUT_SECS} seconds.")),
                        });
                    }
                }
            }
        };

        // Truncate output if too large
        let final_output = if formatted.len() > MAX_OUTPUT_BYTES {
            let mut truncated = truncate_utf8(&formatted, MAX_OUTPUT_BYTES).to_string();
            truncated.push_str("\n\n[Output truncated: exceeded 1 MB limit]");
            truncated
        } else {
            formatted
        };

        Ok(ToolResult {
            success: true,
            output: final_output.into(),
            error: None,
        })
    }
}

impl ContentSearchTool {
    async fn execute_external_search(
        &self,
        backend: SearchBackend,
        pattern: &str,
        resolved_canon: &Path,
        output_mode: &str,
        include: Option<&str>,
        case_sensitive: bool,
        context_before: usize,
        context_after: usize,
        multiline: bool,
    ) -> Result<String, ToolResult> {
        // Under a nested read denial ripgrep still recurses into denied
        // subtrees, so its output is filtered per file by the policy before
        // it is returned (see `effective_search_backend`).
        let null_paths = backend == SearchBackend::Ripgrep
            && self.security.has_nested_read_denial(resolved_canon);
        let mut cmd = match backend {
            SearchBackend::Ripgrep => build_rg_command(
                pattern,
                resolved_canon,
                output_mode,
                include,
                case_sensitive,
                context_before,
                context_after,
                multiline,
                null_paths,
            ),
            SearchBackend::Grep => build_grep_command(
                pattern,
                resolved_canon,
                output_mode,
                include,
                case_sensitive,
                context_before,
                context_after,
            ),
            SearchBackend::Internal => {
                return Err(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(
                        "Internal search backend cannot be executed as a subprocess".to_string(),
                    ),
                });
            }
        };

        // Security: clear environment, keep only safe variables
        cmd.env_clear();
        for key in &["PATH", "HOME", "LANG", "LC_ALL", "LC_CTYPE"] {
            if let Ok(val) = std::env::var(key) {
                cmd.env(key, val);
            }
        }

        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        let output = match tokio::time::timeout(
            std::time::Duration::from_secs(TIMEOUT_SECS),
            tokio::process::Command::from(cmd).output(),
        )
        .await
        {
            Ok(Ok(out)) => out,
            Ok(Err(e)) => {
                return Err(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(format!("Failed to execute search command: {e}")),
                });
            }
            Err(_) => {
                return Err(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(format!("Search timed out after {TIMEOUT_SECS} seconds.")),
                });
            }
        };

        // Exit code: 0 = matches found, 1 = no matches (grep/rg), 2 = error
        let exit_code = output.status.code().unwrap_or(-1);
        if exit_code >= 2 {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!("Search error: {}", stderr.trim())),
            });
        }

        if null_paths {
            Ok(filter_rg_output_by_policy(
                &output.stdout,
                output_mode,
                resolved_canon,
                &self.security,
            ))
        } else {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "takes seven search options, both paths, the security policy and the deadline"
)]
fn run_internal_search_with_deadline(
    pattern: &str,
    search_path: &Path,
    workspace_canon: &Path,
    output_mode: &str,
    include: Option<&str>,
    case_sensitive: bool,
    context_before: usize,
    context_after: usize,
    max_results: usize,
    security: &SecurityPolicy,
    deadline: Instant,
) -> anyhow::Result<String> {
    check_internal_deadline(deadline)?;
    let regex = RegexBuilder::new(pattern)
        .case_insensitive(!case_sensitive)
        .build()?;
    let include_pattern = include.map(glob::Pattern::new).transpose()?;

    let mut raw_lines = Vec::new();
    let mut results_seen = 0usize;
    visit_internal_search_path(
        search_path,
        workspace_canon,
        include_pattern.as_ref(),
        security,
        &regex,
        output_mode,
        context_before,
        context_after,
        max_results,
        deadline,
        &mut raw_lines,
        &mut results_seen,
    )?;

    Ok(format_line_output(
        &raw_lines.join("\n"),
        workspace_canon,
        output_mode,
        max_results,
    ))
}

fn check_internal_deadline(deadline: Instant) -> anyhow::Result<()> {
    if Instant::now() >= deadline {
        anyhow::bail!("Search timed out after {TIMEOUT_SECS} seconds.");
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "the recursive walk hands every level the settings, output lines and result count"
)]
fn visit_internal_search_path(
    path: &Path,
    workspace_canon: &Path,
    include: Option<&glob::Pattern>,
    security: &SecurityPolicy,
    regex: &regex::Regex,
    output_mode: &str,
    context_before: usize,
    context_after: usize,
    max_results: usize,
    deadline: Instant,
    raw_lines: &mut Vec<String>,
    results_seen: &mut usize,
) -> anyhow::Result<()> {
    if *results_seen >= max_results {
        return Ok(());
    }
    check_internal_deadline(deadline)?;

    let Ok(resolved) = std::fs::canonicalize(path) else {
        return Ok(());
    };

    if resolved.is_file() {
        if !security.is_resolved_path_readable(&resolved) {
            return Ok(());
        }
        if internal_include_matches(&resolved, workspace_canon, include) {
            search_internal_file(
                &resolved,
                regex,
                output_mode,
                context_before,
                context_after,
                max_results,
                deadline,
                raw_lines,
                results_seen,
            )?;
        }
        return Ok(());
    }

    if !resolved.is_dir() {
        return Ok(());
    }

    // A directory the policy denies for reads is NOT pruned from the
    // traversal: a MORE SPECIFIC allow root can re-permit a subtree beneath
    // it (RFC 6996 read specificity), and direct file admission already
    // works there. Descend and admit each entry by its own effective
    // permission — the denied directory's own entries are still filtered by
    // their per-entry checks below, so nothing denied is ever read.
    let Ok(entries) = std::fs::read_dir(&resolved) else {
        return Ok(());
    };

    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.path());

    for entry in entries {
        if *results_seen >= max_results {
            break;
        }
        check_internal_deadline(deadline)?;

        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            let Ok(target) = std::fs::canonicalize(&path) else {
                continue;
            };
            if target.is_file()
                && security.is_resolved_path_readable(&target)
                && internal_include_matches(&target, workspace_canon, include)
            {
                search_internal_file(
                    &target,
                    regex,
                    output_mode,
                    context_before,
                    context_after,
                    max_results,
                    deadline,
                    raw_lines,
                    results_seen,
                )?;
            }
            continue;
        }

        if file_type.is_dir() {
            visit_internal_search_path(
                &path,
                workspace_canon,
                include,
                security,
                regex,
                output_mode,
                context_before,
                context_after,
                max_results,
                deadline,
                raw_lines,
                results_seen,
            )?;
        } else if file_type.is_file()
            && let Ok(file) = std::fs::canonicalize(&path)
            && security.is_resolved_path_readable(&file)
            && internal_include_matches(&file, workspace_canon, include)
        {
            search_internal_file(
                &file,
                regex,
                output_mode,
                context_before,
                context_after,
                max_results,
                deadline,
                raw_lines,
                results_seen,
            )?;
        }
    }

    Ok(())
}

fn search_internal_file(
    file: &Path,
    regex: &regex::Regex,
    output_mode: &str,
    context_before: usize,
    context_after: usize,
    max_results: usize,
    deadline: Instant,
    raw_lines: &mut Vec<String>,
    results_seen: &mut usize,
) -> anyhow::Result<()> {
    check_internal_deadline(deadline)?;
    let Ok(content) = std::fs::read_to_string(file) else {
        return Ok(());
    };
    if content.as_bytes().contains(&0) {
        return Ok(());
    }

    match output_mode {
        "files_with_matches" => {
            if content.lines().any(|line| regex.is_match(line)) {
                raw_lines.push(file.to_string_lossy().to_string());
                *results_seen += 1;
            }
        }
        "count" => {
            let count = content.lines().filter(|line| regex.is_match(line)).count();
            if count > 0 {
                raw_lines.push(format!("{}:{count}", file.to_string_lossy()));
                *results_seen += 1;
            }
        }
        _ => {
            append_internal_content_matches(
                file,
                &content,
                regex,
                context_before,
                context_after,
                max_results,
                raw_lines,
                results_seen,
            );
        }
    }

    Ok(())
}

fn internal_include_matches(
    path: &Path,
    workspace_canon: &Path,
    include: Option<&glob::Pattern>,
) -> bool {
    let Some(include) = include else {
        return true;
    };

    let relative = path.strip_prefix(workspace_canon).unwrap_or(path);
    let relative = relative.to_string_lossy().replace('\\', "/");
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default();

    include.matches(&relative) || include.matches(&file_name)
}

fn append_internal_content_matches(
    file: &Path,
    content: &str,
    regex: &regex::Regex,
    context_before: usize,
    context_after: usize,
    max_results: usize,
    raw_lines: &mut Vec<String>,
    results_seen: &mut usize,
) {
    let lines: Vec<&str> = content.lines().collect();
    let mut match_indexes = BTreeSet::new();
    let mut output_indexes = BTreeSet::new();

    for (idx, line) in lines.iter().enumerate() {
        if *results_seen + match_indexes.len() >= max_results {
            break;
        }
        if !regex.is_match(line) {
            continue;
        }
        match_indexes.insert(idx);

        let start = idx.saturating_sub(context_before);
        let end = (idx + context_after).min(lines.len().saturating_sub(1));
        for context_idx in start..=end {
            output_indexes.insert(context_idx);
        }
    }

    for context_idx in output_indexes {
        let separator = if match_indexes.contains(&context_idx) {
            ':'
        } else {
            '-'
        };
        raw_lines.push(format!(
            "{}{}{}{}{}",
            file.to_string_lossy(),
            separator,
            context_idx + 1,
            separator,
            lines[context_idx]
        ));
        if separator == ':' {
            *results_seen += 1;
        }
    }
}

fn build_rg_command(
    pattern: &str,
    search_path: &std::path::Path,
    output_mode: &str,
    include: Option<&str>,
    case_sensitive: bool,
    context_before: usize,
    context_after: usize,
    multiline: bool,
    null_paths: bool,
) -> std::process::Command {
    let mut cmd = std::process::Command::new("rg");

    // Use line-based output for structured parsing
    cmd.arg("--no-heading");
    cmd.arg("--line-number");
    cmd.arg("--with-filename");
    if null_paths {
        // Terminate each file path with NUL so the policy filter reads the
        // exact path; a `:` in a filename cannot shift the split.
        cmd.arg("--null");
    }

    match output_mode {
        "files_with_matches" => {
            cmd.arg("--files-with-matches");
        }
        "count" => {
            cmd.arg("--count");
        }
        _ => {
            // content mode (default)
            if context_before > 0 {
                cmd.arg("-B").arg(context_before.to_string());
            }
            if context_after > 0 {
                cmd.arg("-A").arg(context_after.to_string());
            }
        }
    }

    if !case_sensitive {
        cmd.arg("-i");
    }

    if multiline {
        cmd.arg("-U");
        cmd.arg("--multiline-dotall");
    }

    if let Some(glob) = include {
        cmd.arg("--glob").arg(glob);
    }

    // Separator to prevent pattern from being parsed as flag
    cmd.arg("--");
    cmd.arg(pattern);
    cmd.arg(search_path);

    cmd
}

fn build_grep_command(
    pattern: &str,
    search_path: &std::path::Path,
    output_mode: &str,
    include: Option<&str>,
    case_sensitive: bool,
    context_before: usize,
    context_after: usize,
) -> std::process::Command {
    let mut cmd = std::process::Command::new("grep");

    cmd.arg("-r"); // recursive
    cmd.arg("-n"); // line numbers
    cmd.arg("-E"); // extended regex
    cmd.arg("--binary-files=without-match");

    match output_mode {
        "files_with_matches" => {
            cmd.arg("-l");
        }
        "count" => {
            cmd.arg("-c");
        }
        _ => {
            // content mode
            if context_before > 0 {
                cmd.arg("-B").arg(context_before.to_string());
            }
            if context_after > 0 {
                cmd.arg("-A").arg(context_after.to_string());
            }
        }
    }

    if !case_sensitive {
        cmd.arg("-i");
    }

    if let Some(glob) = include {
        cmd.arg("--include").arg(glob);
    }

    cmd.arg("--");
    cmd.arg(pattern);
    cmd.arg(strip_verbatim_prefix(search_path).as_ref());

    cmd
}

/// Keep only the ripgrep output that belongs to files the canonical read
/// policy admits. `raw` is the exact stdout of `rg --null`: every record
/// starts with a pathname terminated by NUL (pathnames cannot contain NUL but
/// can contain newlines), so records are parsed as bytes from the NUL, never
/// by splitting lines first. A record is kept only when its pathname is valid
/// UTF-8, lies under `search_root`, names an existing file and is readable
/// under the policy; anything else is dropped, so the filter fails closed.
/// Kept records are rewritten to the ordinary `path:N:text` /
/// `path-N-text` / `path:count` form for `format_rg_output`.
fn filter_rg_output_by_policy(
    raw: &[u8],
    output_mode: &str,
    search_root: &Path,
    security: &SecurityPolicy,
) -> String {
    let mut admitted: std::collections::HashMap<Vec<u8>, Option<String>> =
        std::collections::HashMap::new();
    let mut admit = |path: &[u8]| -> Option<String> {
        admitted
            .entry(path.to_vec())
            .or_insert_with(|| {
                let text = std::str::from_utf8(path).ok()?;
                let candidate = Path::new(text);
                let is_file = std::fs::symlink_metadata(candidate)
                    .map(|meta| meta.is_file())
                    .unwrap_or(false);
                (candidate.is_absolute()
                    && candidate.starts_with(search_root)
                    && is_file
                    && security.is_resolved_path_readable(candidate))
                .then(|| text.to_string())
            })
            .clone()
    };

    let mut out: Vec<String> = Vec::new();
    let mut rest = raw;
    while !rest.is_empty() {
        if output_mode != "files_with_matches" && rest.starts_with(b"--\n") {
            // Context group separator. Pathnames are absolute, so a record
            // never starts with `--`.
            if out.last().is_some_and(|last| last != "--") {
                out.push("--".to_string());
            }
            rest = &rest[3..];
            continue;
        }
        let Some(nul) = rest.iter().position(|b| *b == 0) else {
            break;
        };
        let path = &rest[..nul];
        rest = &rest[nul + 1..];
        if output_mode == "files_with_matches" {
            if let Some(path) = admit(path) {
                out.push(path);
            }
            continue;
        }
        let end = rest.iter().position(|b| *b == b'\n').unwrap_or(rest.len());
        let tail = String::from_utf8_lossy(&rest[..end]).into_owned();
        rest = rest.get(end + 1..).unwrap_or_default();
        let Some(path) = admit(path) else {
            continue;
        };
        if output_mode == "count" {
            out.push(format!("{path}:{tail}"));
            continue;
        }
        let digits = tail.bytes().take_while(u8::is_ascii_digit).count();
        let separator = match tail.as_bytes().get(digits) {
            Some(b':') => ':',
            Some(b'-') => '-',
            _ => continue,
        };
        out.push(format!("{path}{separator}{tail}"));
    }
    if out.last().is_some_and(|last| last == "--") {
        out.pop();
    }
    out.join("\n")
}

fn format_rg_output(
    raw: &str,
    workspace_canon: &std::path::Path,
    output_mode: &str,
    max_results: usize,
) -> String {
    format_line_output(raw, workspace_canon, output_mode, max_results)
}

fn format_grep_output(
    raw: &str,
    workspace_canon: &std::path::Path,
    output_mode: &str,
    max_results: usize,
) -> String {
    format_line_output(raw, workspace_canon, output_mode, max_results)
}

fn format_line_output(
    raw: &str,
    workspace_canon: &std::path::Path,
    output_mode: &str,
    max_results: usize,
) -> String {
    if raw.trim().is_empty() {
        return "No matches found.".to_string();
    }

    let workspace_prefix = workspace_canon.to_string_lossy();

    let mut lines: Vec<String> = Vec::new();
    let mut truncated = false;
    let mut file_set = std::collections::HashSet::new();
    let mut total_matches: usize = 0;
    let mut content_limit_reached = false;

    for line in raw.lines() {
        if line.is_empty() {
            continue;
        }

        // Relativize paths: strip workspace prefix
        let relativized = relativize_path(line, &workspace_prefix);

        match output_mode {
            "files_with_matches" => {
                let path = relativized.trim();
                if !path.is_empty() && file_set.insert(path.to_string()) {
                    lines.push(path.to_string());
                    if lines.len() >= max_results {
                        truncated = true;
                        break;
                    }
                }
            }
            "count" => {
                // Format: path:count — filter out zero-count entries
                if let Some((path, count)) = parse_count_line(&relativized)
                    && count > 0
                {
                    file_set.insert(path.to_string());
                    total_matches += count;
                    lines.push(format!("{path}:{count}"));
                    if lines.len() >= max_results {
                        truncated = true;
                        break;
                    }
                }
            }
            _ => {
                // content mode: pass through with relativized paths
                // Track files from both match and context lines.
                if relativized == "--" {
                    lines.push(relativized);
                    continue;
                }
                if let Some((path, is_match)) = parse_content_line(&relativized) {
                    if content_limit_reached && is_match {
                        break;
                    }
                    file_set.insert(path.to_string());
                    if is_match {
                        if total_matches >= max_results {
                            truncated = true;
                            break;
                        }
                        total_matches += 1;
                        if total_matches >= max_results {
                            truncated = true;
                            content_limit_reached = true;
                        }
                    }
                } else {
                    // Unknown line format: keep output visible and count conservatively as a match.
                    if total_matches >= max_results {
                        truncated = true;
                        break;
                    }
                    total_matches += 1;
                    if total_matches >= max_results {
                        truncated = true;
                        content_limit_reached = true;
                    }
                }
                lines.push(relativized);
            }
        }
    }

    if lines.is_empty() {
        return "No matches found.".to_string();
    }

    use std::fmt::Write;
    let mut buf = lines.join("\n");

    if truncated {
        let _ = write!(
            buf,
            "\n\n[Results truncated: showing first {max_results} results]"
        );
    }

    match output_mode {
        "files_with_matches" => {
            let _ = write!(buf, "\n\nTotal: {} files", file_set.len());
        }
        "count" => {
            let _ = write!(
                buf,
                "\n\nTotal: {} matches in {} files",
                total_matches,
                file_set.len()
            );
        }
        _ => {
            // content mode: show summary
            let _ = write!(
                buf,
                "\n\nTotal: {} matching lines in {} files",
                total_matches,
                file_set.len()
            );
        }
    }

    buf
}

/// Strip workspace prefix from a line, converting absolute paths to relative.
fn relativize_path(line: &str, workspace_prefix: &str) -> String {
    if let Some(rest) = line.strip_prefix(workspace_prefix) {
        // Strip leading separator
        let trimmed = rest
            .strip_prefix('/')
            .or_else(|| rest.strip_prefix('\\'))
            .unwrap_or(rest);
        return trimmed.to_string();
    }
    line.to_string()
}

/// Strip a Windows extended-length (`\\?\`) verbatim prefix so external tools
/// such as `grep` receive a plain path they can parse. No-op for non-verbatim
/// paths (and thus on non-Windows). Handles both the disk form `\\?\C:\..`
/// (→ `C:\..`) and the UNC form `\\?\UNC\server\share` (→ `\\server\share`).
fn strip_verbatim_prefix(path: &Path) -> std::borrow::Cow<'_, Path> {
    match path.to_str() {
        Some(s) => {
            if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
                std::borrow::Cow::Owned(std::path::PathBuf::from(format!(r"\\{rest}")))
            } else if let Some(rest) = s.strip_prefix(r"\\?\") {
                std::borrow::Cow::Owned(std::path::PathBuf::from(rest))
            } else {
                std::borrow::Cow::Borrowed(path)
            }
        }
        None => std::borrow::Cow::Borrowed(path),
    }
}

fn effective_search_backend(
    configured: SearchBackend,
    authorized_path: &Path,
    security: &SecurityPolicy,
) -> SearchBackend {
    // External backends authorize only `authorized_path` itself and then
    // recurse without re-checking each returned file against the canonical
    // read policy. Under a nested `deny_read`/forbidden entry, ripgrep stays
    // in use with NUL-delimited paths and every output line is filtered by
    // the policy (see `filter_rg_output_by_policy`), which keeps multiline
    // search available. grep cannot delimit paths exactly, so it falls back
    // to the internal backend, which checks every visited file individually.
    if configured == SearchBackend::Grep && security.has_nested_read_denial(authorized_path) {
        return SearchBackend::Internal;
    }
    if configured == SearchBackend::Grep && !grep_plain_path_preserves_identity(authorized_path) {
        SearchBackend::Internal
    } else {
        configured
    }
}

fn grep_plain_path_preserves_identity(authorized_path: &Path) -> bool {
    let plain_path = strip_verbatim_prefix(authorized_path);
    if matches!(plain_path, std::borrow::Cow::Borrowed(_)) {
        return true;
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;

        // grep.exe is not guaranteed to be long-path aware. Keep paths that
        // need extended-length handling on the internal backend even when
        // Rust itself can reopen the plain spelling.
        if plain_path.as_os_str().encode_wide().count() >= 260 {
            return false;
        }
    }

    std::fs::canonicalize(plain_path.as_ref()).is_ok_and(|round_trip| round_trip == authorized_path)
}

fn parse_content_line(line: &str) -> Option<(&str, bool)> {
    static MATCH_RE: OnceLock<regex::Regex> = OnceLock::new();
    static CONTEXT_RE: OnceLock<regex::Regex> = OnceLock::new();

    let match_re = MATCH_RE.get_or_init(|| {
        regex::Regex::new(r"^(?P<path>.+?):\d+:").expect("match line regex must be valid")
    });
    if let Some(caps) = match_re.captures(line) {
        return caps.name("path").map(|m| (m.as_str(), true));
    }

    let context_re = CONTEXT_RE.get_or_init(|| {
        regex::Regex::new(r"^(?P<path>.+?)-\d+-").expect("context line regex must be valid")
    });
    if let Some(caps) = context_re.captures(line) {
        return caps.name("path").map(|m| (m.as_str(), false));
    }

    None
}

/// Parse count output line in `path:count` format.
fn parse_count_line(line: &str) -> Option<(&str, usize)> {
    static COUNT_RE: OnceLock<regex::Regex> = OnceLock::new();
    let count_re = COUNT_RE.get_or_init(|| {
        regex::Regex::new(r"^(?P<path>.+?):(?P<count>\d+)\s*$").expect("count line regex valid")
    });

    let caps = count_re.captures(line)?;
    let path = caps.name("path")?.as_str();
    let count = caps.name("count")?.as_str().parse::<usize>().ok()?;
    Some((path, count))
}

fn truncate_utf8(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    // The loop leaves `end` on a char boundary, so the split always succeeds.
    input.split_at_checked(end).map_or("", |(head, _)| head)
}

/// Reads an optional boolean argument. Absent or `null` means "use the
/// default"; any other non-boolean value is an error.
fn optional_bool_arg(args: &serde_json::Value, key: &str) -> Result<Option<bool>, String> {
    match args.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(raw) => raw.as_bool().map(Some).ok_or_else(|| {
            crate::i18n::get_required_tool_string_with_args(
                "tool-content-search-bool-argument",
                &[("param", key)],
            )
        }),
    }
}

/// Reads an optional non-negative integer argument. Absent or `null` means
/// "use the default"; any other value that is not a JSON unsigned integer
/// is an error.
fn optional_u64_arg(args: &serde_json::Value, key: &str) -> Result<Option<u64>, String> {
    match args.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(raw) => raw.as_u64().map(Some).ok_or_else(|| {
            crate::i18n::get_required_tool_string_with_args(
                "tool-content-search-integer-argument",
                &[("param", key)],
            )
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tempfile::TempDir;
    use zeroclaw_config::autonomy::AutonomyLevel;
    use zeroclaw_config::policy::SecurityPolicy;

    fn test_security(workspace: PathBuf) -> Arc<SecurityPolicy> {
        Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: workspace,
            ..SecurityPolicy::default()
        })
    }

    #[cfg(target_os = "windows")]
    fn absolute_path_outside_workspace() -> &'static str {
        r"C:\Windows"
    }

    #[cfg(not(target_os = "windows"))]
    fn absolute_path_outside_workspace() -> &'static str {
        "/etc"
    }

    fn create_test_files(dir: &TempDir) {
        std::fs::write(
            dir.path().join("hello.rs"),
            "fn main() {\n    println!(\"hello\");\n}\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("lib.rs"),
            "pub fn greet() {\n    println!(\"greet\");\n}\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("readme.txt"), "This is a readme file.\n").unwrap();
    }

    #[tokio::test]
    async fn content_search_rejects_mistyped_flag_and_count_arguments() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("test.txt"), "Hello World\nhello world\n").unwrap();
        let tool = ContentSearchTool::new(test_security(dir.path().to_path_buf()));

        // These used to be dropped in favour of the default: "false" ran a
        // case-sensitive search and "1" returned up to 1000 results.
        for (param, value) in [
            ("case_sensitive", json!("false")),
            ("multiline", json!("true")),
            ("context_before", json!("2")),
            ("context_after", json!(-1)),
            ("max_results", json!("1")),
            ("max_results", json!(1.5)),
        ] {
            let mut args = json!({"pattern": "hello"});
            args[param] = value.clone();
            let result = tool.execute(args).await.unwrap();
            assert!(!result.success, "{param} = {value} was accepted");
            let error = result.error.unwrap_or_default();
            assert!(error.contains(param), "{param}: unexpected error {error:?}");
        }

        // Absent or null still means the default.
        let result = tool
            .execute(json!({"pattern": "hello", "case_sensitive": null, "max_results": null}))
            .await
            .unwrap();
        assert!(result.success);
        assert!(result.output.contains("hello world"));
        assert!(!result.output.contains("Hello World"));
    }

    #[test]
    fn content_search_name_and_schema() {
        let tool = ContentSearchTool::new(test_security(std::env::temp_dir()));
        assert_eq!(tool.name(), "content_search");

        let schema = tool.parameters_schema();
        assert!(schema["properties"]["pattern"].is_object());
        assert!(schema["properties"]["path"].is_object());
        assert!(schema["properties"]["output_mode"].is_object());
        assert!(
            schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("pattern"))
        );
    }

    #[tokio::test]
    async fn content_search_basic_match() {
        let dir = TempDir::new().unwrap();
        create_test_files(&dir);

        let tool = ContentSearchTool::new(test_security(dir.path().to_path_buf()));
        let result = tool.execute(json!({"pattern": "fn main"})).await.unwrap();

        assert!(result.success);
        assert!(result.output.contains("hello.rs"));
        assert!(result.output.contains("fn main"));
    }

    #[tokio::test]
    async fn content_search_files_with_matches_mode() {
        let dir = TempDir::new().unwrap();
        create_test_files(&dir);

        let tool = ContentSearchTool::new(test_security(dir.path().to_path_buf()));
        let result = tool
            .execute(json!({"pattern": "println", "output_mode": "files_with_matches"}))
            .await
            .unwrap();

        assert!(result.success);
        assert!(result.output.contains("hello.rs"));
        assert!(result.output.contains("lib.rs"));
        assert!(!result.output.contains("readme.txt"));
        assert!(result.output.contains("Total: 2 files"));
    }

    #[tokio::test]
    async fn content_search_count_mode() {
        let dir = TempDir::new().unwrap();
        create_test_files(&dir);

        let tool = ContentSearchTool::new(test_security(dir.path().to_path_buf()));
        let result = tool
            .execute(json!({"pattern": "println", "output_mode": "count"}))
            .await
            .unwrap();

        assert!(result.success);
        assert!(result.output.contains("hello.rs"));
        assert!(result.output.contains("lib.rs"));
        assert!(result.output.contains("Total:"));
    }

    #[tokio::test]
    async fn content_search_case_insensitive() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("test.txt"), "Hello World\nhello world\n").unwrap();

        let tool = ContentSearchTool::new(test_security(dir.path().to_path_buf()));
        let result = tool
            .execute(json!({"pattern": "HELLO", "case_sensitive": false}))
            .await
            .unwrap();

        assert!(result.success);
        assert!(result.output.contains("Hello World"));
        assert!(result.output.contains("hello world"));
    }

    #[tokio::test]
    async fn content_search_include_filter() {
        let dir = TempDir::new().unwrap();
        create_test_files(&dir);

        let tool = ContentSearchTool::new(test_security(dir.path().to_path_buf()));
        let result = tool
            .execute(json!({"pattern": "fn", "include": "*.rs"}))
            .await
            .unwrap();

        assert!(result.success);
        assert!(result.output.contains("hello.rs"));
        assert!(!result.output.contains("readme.txt"));
    }

    #[tokio::test]
    async fn content_search_context_lines() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("ctx.rs"),
            "line1\nline2\ntarget_line\nline4\nline5\n",
        )
        .unwrap();

        let tool = ContentSearchTool::new(test_security(dir.path().to_path_buf()));
        let result = tool
            .execute(json!({"pattern": "target_line", "context_before": 1, "context_after": 1}))
            .await
            .unwrap();

        assert!(result.success);
        assert!(result.output.contains("target_line"));
        assert!(result.output.contains("line2"));
        assert!(result.output.contains("line4"));
    }

    #[tokio::test]
    async fn content_search_no_matches() {
        let dir = TempDir::new().unwrap();
        create_test_files(&dir);

        let tool = ContentSearchTool::new(test_security(dir.path().to_path_buf()));
        let result = tool
            .execute(json!({"pattern": "nonexistent_string_xyz"}))
            .await
            .unwrap();

        assert!(result.success);
        assert!(result.output.contains("No matches found"));
    }

    #[tokio::test]
    async fn content_search_empty_pattern_rejected() {
        let tool = ContentSearchTool::new(test_security(std::env::temp_dir()));
        let result = tool.execute(json!({"pattern": ""})).await.unwrap();

        assert!(!result.success);
        assert!(result.error.as_ref().unwrap().contains("Empty pattern"));
    }

    #[tokio::test]
    async fn content_search_missing_pattern() {
        let tool = ContentSearchTool::new(test_security(std::env::temp_dir()));
        let result = tool.execute(json!({})).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn content_search_invalid_output_mode_rejected() {
        let dir = TempDir::new().unwrap();
        create_test_files(&dir);

        let tool = ContentSearchTool::new(test_security(dir.path().to_path_buf()));
        let result = tool
            .execute(json!({"pattern": "fn", "output_mode": "invalid_mode"}))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(
            result
                .error
                .as_ref()
                .unwrap()
                .contains("Invalid output_mode")
        );
    }

    #[tokio::test]
    async fn content_search_subdirectory() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("sub/deep")).unwrap();
        std::fs::write(dir.path().join("sub/deep/nested.rs"), "fn nested() {}\n").unwrap();
        std::fs::write(dir.path().join("root.rs"), "fn root() {}\n").unwrap();

        let tool = ContentSearchTool::new(test_security(dir.path().to_path_buf()));
        let result = tool
            .execute(json!({"pattern": "fn nested", "path": "sub"}))
            .await
            .unwrap();

        assert!(result.success);
        assert!(result.output.contains("nested"));
        assert!(!result.output.contains("root"));
    }

    // --- Security tests ---

    #[tokio::test]
    async fn content_search_rejects_absolute_path_outside_allowlist() {
        let tool = ContentSearchTool::new(test_security(std::env::temp_dir()));
        let result = tool
            .execute(json!({"pattern": "test", "path": absolute_path_outside_workspace()}))
            .await
            .unwrap();

        assert!(!result.success);
        let err = result.error.as_ref().unwrap();
        assert!(
            err.contains("outside the allowed workspace") || err.contains("Cannot resolve path"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn content_search_admits_absolute_path_under_read_only_root() {
        let workspace = TempDir::new().unwrap();
        let ro_root = TempDir::new().unwrap();
        std::fs::write(ro_root.path().join("notes.rs"), "fn shared() {}\n").unwrap();

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: workspace.path().to_path_buf(),
            allowed_roots_read_only: vec![ro_root.path().to_path_buf()],
            ..SecurityPolicy::default()
        });
        let tool = ContentSearchTool::new(security);

        let result = tool
            .execute(json!({
                "pattern": "fn shared",
                "path": ro_root.path().to_string_lossy().to_string(),
            }))
            .await
            .unwrap();

        assert!(
            result.success,
            "absolute path under read-only root must search: {result:?}"
        );
        assert!(result.output.contains("shared"));
    }

    #[tokio::test]
    async fn content_search_descends_denied_dir_to_more_specific_allowed_subtree() {
        // Read specificity in traversal: the denied `secret/` directory
        // contains a subtree a MORE SPECIFIC allow root re-permits. The
        // walk used to prune the whole denied directory, so the allowed
        // subtree was unreachable even though direct file admission works.
        // Descent must continue; each entry is still admitted by its own
        // effective permission.
        let workspace = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let secret = root.path().join("secret");
        let public = secret.join("public");
        std::fs::create_dir_all(&public).unwrap();
        std::fs::write(public.join("found.rs"), "fn needle() {}\n").unwrap();
        std::fs::write(secret.join("hidden.rs"), "fn needle() {}\n").unwrap();

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: workspace.path().to_path_buf(),
            allowed_roots: vec![root.path().to_path_buf(), public.clone()],
            forbidden_paths: vec![secret.to_string_lossy().into_owned()],
            ..SecurityPolicy::default()
        });
        let tool = ContentSearchTool::new(security);

        let result = tool
            .execute(json!({
                "pattern": "fn needle",
                "path": root.path().to_string_lossy().to_string(),
            }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);
        assert!(
            result.output.contains("found.rs"),
            "the more-specific allowed subtree under the denied directory must be reachable: {}",
            result.output
        );
        assert!(
            !result.output.contains("hidden.rs"),
            "the denied directory's own files stay filtered: {}",
            result.output
        );
    }

    #[tokio::test]
    async fn content_search_rejects_path_traversal() {
        let tool = ContentSearchTool::new(test_security(std::env::temp_dir()));
        let result = tool
            .execute(json!({"pattern": "test", "path": "../../../etc"}))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(result.error.as_ref().unwrap().contains("Path traversal"));
    }

    // Rate-limit behavior is covered by RateLimitedTool's own tests in
    // zeroclaw-tools::wrappers; this tool delegates the concern to the wrapper
    // at registration time.

    #[cfg(unix)]
    #[tokio::test]
    async fn content_search_symlink_escape_blocked() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().unwrap();
        let workspace = root.path().join("workspace");
        let outside = root.path().join("outside");

        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "secret data\n").unwrap();

        // Symlink inside workspace pointing outside
        symlink(&outside, workspace.join("escape_dir")).unwrap();
        // Also add a legitimate file
        std::fs::write(workspace.join("legit.txt"), "legit data\n").unwrap();

        let tool = ContentSearchTool::new(test_security(workspace.clone()));
        let result = tool.execute(json!({"pattern": "data"})).await.unwrap();

        assert!(result.success);
        // Legit file should be found
        assert!(result.output.contains("legit.txt"));
        // The search runs in workspace, rg/grep may or may not follow symlinks,
        // but results are relativized — we mainly verify no crash
    }

    #[tokio::test]
    async fn content_search_external_backend_hides_nested_denied_file() {
        // Regression: the external (rg/grep) backend authorized only the
        // requested root directory and then recursed without re-checking
        // each returned file, so a nested `deny_read`/forbidden entry (here
        // `secret/`) leaked matching content through a standard read tool.
        // `effective_search_backend` now falls back to the internal backend
        // whenever a nested denial exists under the search root, so this
        // must find the public match but never surface the denied one even
        // though the tool is configured to use `grep`.
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("public.txt"), "needle in public\n").unwrap();
        std::fs::create_dir(dir.path().join("secret")).unwrap();
        std::fs::write(dir.path().join("secret/token.txt"), "needle in secret\n").unwrap();

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: dir.path().to_path_buf(),
            forbidden_paths: vec!["secret".to_string()],
            ..SecurityPolicy::default()
        });

        let tool = ContentSearchTool::new_with_backend(security, SearchBackend::Grep);
        let result = tool.execute(json!({"pattern": "needle"})).await.unwrap();

        assert!(result.success, "expected success, got {result:?}");
        assert!(
            result.output.contains("public.txt"),
            "public match must still be found: {}",
            result.output
        );
        assert!(
            !result.output.contains("token.txt") && !result.output.contains("in secret"),
            "denied nested file must never appear in results: {}",
            result.output
        );
    }

    #[tokio::test]
    async fn content_search_multiline_without_rg() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("test.txt"), "line1\nline2\n").unwrap();

        let tool = ContentSearchTool::new_with_backend(
            test_security(dir.path().to_path_buf()),
            SearchBackend::Grep,
        );
        let result = tool
            .execute(json!({"pattern": "line1", "multiline": true}))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(result.error.as_ref().unwrap().contains("ripgrep"));
    }

    #[tokio::test]
    async fn internal_search_preserves_unicode_paths_and_counts_matching_lines() {
        let dir = TempDir::new().unwrap();
        let relative = PathBuf::from("资料 space").join("🦀.rs");
        std::fs::create_dir_all(dir.path().join("资料 space")).unwrap();
        std::fs::write(
            dir.path().join(&relative),
            "first 中\r\nsecond 中文🦀\r\nthird 中文 中文 e\u{301}\r\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("excluded.txt"), "中文\n").unwrap();
        std::fs::write(dir.path().join("unmatched.rs"), "no match\n").unwrap();
        let tool = ContentSearchTool::new_with_backend(
            test_security(dir.path().to_path_buf()),
            SearchBackend::Internal,
        );
        let path = relative.display();
        for (mode, expected) in [
            (
                "content",
                format!(
                    "{path}:2:second 中文🦀\n{path}:3:third 中文 中文 e\u{301}\n\nTotal: 2 matching lines in 1 files"
                ),
            ),
            ("files_with_matches", format!("{path}\n\nTotal: 1 files")),
            ("count", format!("{path}:2\n\nTotal: 2 matches in 1 files")),
        ] {
            let result = tool
                .execute(json!({
                    "pattern": "中文", "include": "*.rs", "output_mode": mode
                }))
                .await
                .unwrap();
            assert!(result.success, "{mode}: {:?}", result.error);
            assert_eq!(result.output.as_str(), expected, "{mode}");
        }
    }

    #[tokio::test]
    async fn content_search_internal_backend_finds_matches_without_external_tools() {
        let dir = TempDir::new().unwrap();
        create_test_files(&dir);

        let tool = ContentSearchTool::new_with_backend(
            test_security(dir.path().to_path_buf()),
            SearchBackend::Internal,
        );
        let result = tool
            .execute(json!({"pattern": "fn main", "include": "*.rs"}))
            .await
            .unwrap();

        assert!(result.success);
        assert!(result.output.contains("hello.rs"));
        assert!(result.output.contains("fn main"));
        assert!(!result.output.contains("readme.txt"));
        assert!(result.output.contains("Total: 1 matching lines in 1 files"));
    }

    #[tokio::test]
    async fn content_search_internal_backend_merges_overlapping_context_windows() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("ctx.txt"),
            "before\nmatch one\nmatch two\nafter\n",
        )
        .unwrap();

        let tool = ContentSearchTool::new_with_backend(
            test_security(dir.path().to_path_buf()),
            SearchBackend::Internal,
        );
        let result = tool
            .execute(json!({
                "pattern": "match",
                "context_before": 1,
                "context_after": 1
            }))
            .await
            .unwrap();

        assert!(result.success);
        assert!(result.output.contains("ctx.txt:2:match one"));
        assert!(result.output.contains("ctx.txt:3:match two"));
        assert!(!result.output.contains("ctx.txt-2-match one"));
        assert!(!result.output.contains("ctx.txt-3-match two"));
        assert!(result.output.contains("Total: 2 matching lines in 1 files"));
    }

    #[tokio::test]
    async fn content_search_internal_backend_max_results_counts_matches_not_context() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("ctx.txt"),
            "before\nmatch one\nmatch two\nafter\n",
        )
        .unwrap();

        let tool = ContentSearchTool::new_with_backend(
            test_security(dir.path().to_path_buf()),
            SearchBackend::Internal,
        );
        let result = tool
            .execute(json!({
                "pattern": "match",
                "context_before": 1,
                "context_after": 0,
                "max_results": 1
            }))
            .await
            .unwrap();

        assert!(result.success);
        assert!(result.output.contains("ctx.txt-1-before"));
        assert!(result.output.contains("ctx.txt:2:match one"));
        assert!(!result.output.contains("ctx.txt:3:match two"));
        assert!(result.output.contains("Total: 1 matching lines in 1 files"));
    }

    #[test]
    fn content_search_internal_backend_reports_expired_deadline() {
        let dir = TempDir::new().unwrap();
        create_test_files(&dir);
        let security = test_security(dir.path().to_path_buf());
        let workspace_canon = std::fs::canonicalize(dir.path()).unwrap();

        let result = run_internal_search_with_deadline(
            "fn",
            dir.path(),
            &workspace_canon,
            "content",
            None,
            true,
            0,
            0,
            MAX_RESULTS,
            &security,
            std::time::Instant::now() - std::time::Duration::from_secs(1),
        );

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("timed out"));
    }

    #[test]
    fn relativize_path_strips_prefix() {
        let result = relativize_path("/workspace/src/main.rs:42:fn main()", "/workspace");
        assert_eq!(result, "src/main.rs:42:fn main()");
    }

    #[test]
    fn relativize_path_no_prefix() {
        let result = relativize_path("src/main.rs:42:fn main()", "/workspace");
        assert_eq!(result, "src/main.rs:42:fn main()");
    }

    #[test]
    fn format_line_output_content_counts_match_lines_only() {
        let raw = "src/main.rs-1-use std::fmt;\nsrc/main.rs:2:fn main() {}\n--\nsrc/lib.rs:10:pub fn f() {}";
        let output = format_line_output(raw, std::path::Path::new("/workspace"), "content", 100);
        assert!(output.contains("Total: 2 matching lines in 2 files"));
    }

    #[test]
    fn parse_count_line_supports_colons_in_path() {
        let parsed = parse_count_line("dir:with:colon/file.rs:12");
        assert_eq!(parsed, Some(("dir:with:colon/file.rs", 12)));
    }

    #[test]
    fn truncate_utf8_keeps_char_boundary() {
        let text = "abc你好";
        // Byte index 4 splits the first Chinese character.
        let truncated = truncate_utf8(text, 4);
        assert_eq!(truncated, "abc");
    }

    #[test]
    fn strip_verbatim_prefix_strips_disk_form() {
        let result = strip_verbatim_prefix(Path::new(r"\\?\C:\Users\me\ws"));
        assert_eq!(result.as_ref(), Path::new(r"C:\Users\me\ws"));
    }

    #[test]
    fn strip_verbatim_prefix_strips_unc_form() {
        let result = strip_verbatim_prefix(Path::new(r"\\?\UNC\server\share\dir"));
        assert_eq!(result.as_ref(), Path::new(r"\\server\share\dir"));
    }

    #[test]
    fn strip_verbatim_prefix_noop_on_plain_paths() {
        let unix_path = Path::new("/tmp/ws/sub");
        assert_eq!(strip_verbatim_prefix(unix_path).as_ref(), unix_path);

        let windows_path = Path::new(r"C:\ws\sub");
        let result = strip_verbatim_prefix(windows_path);
        assert_eq!(result.as_ref(), windows_path);
        assert!(
            matches!(result, std::borrow::Cow::Borrowed(_)),
            "plain paths must not be reallocated"
        );
    }

    #[test]
    fn build_grep_command_de_verbatimizes_search_path() {
        let cmd = build_grep_command("pat", Path::new(r"\\?\C:\ws"), "content", None, true, 0, 0);
        let args: Vec<&std::ffi::OsStr> = cmd.get_args().collect();
        assert_eq!(args.last().copied(), Some(std::ffi::OsStr::new(r"C:\ws")));

        let plain_cmd = build_grep_command("pat", Path::new(r"C:\ws"), "content", None, true, 0, 0);
        let plain_args: Vec<&std::ffi::OsStr> = plain_cmd.get_args().collect();
        assert_eq!(
            plain_args.last().copied(),
            Some(std::ffi::OsStr::new(r"C:\ws"))
        );
    }

    #[test]
    fn rg_policy_filter_drops_denied_files_in_every_output_mode() {
        let dir = TempDir::new().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir(root.join("private")).unwrap();
        std::fs::write(root.join("private/s.txt"), "needle").unwrap();
        std::fs::write(root.join("x.txt"), "b\nneedle").unwrap();
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: root.clone(),
            forbidden_paths: vec![root.join("private").display().to_string()],
            ..SecurityPolicy::default()
        });
        let denied = root.join("private/s.txt").display().to_string();
        let allowed = root.join("x.txt").display().to_string();

        let content =
            format!("{denied}\x001:needle\n--\n{allowed}\x001-b\n{allowed}\x002:needle\n");
        assert_eq!(
            filter_rg_output_by_policy(content.as_bytes(), "content", &root, &security),
            format!("{allowed}-1-b\n{allowed}:2:needle")
        );

        let files = format!("{denied}\x00{allowed}\x00");
        assert_eq!(
            filter_rg_output_by_policy(files.as_bytes(), "files_with_matches", &root, &security),
            allowed
        );

        let count = format!("{denied}\x001\n{allowed}\x001\n");
        assert_eq!(
            filter_rg_output_by_policy(count.as_bytes(), "count", &root, &security),
            format!("{allowed}:1")
        );

        // A line without the NUL path terminator is dropped, not guessed.
        assert_eq!(
            filter_rg_output_by_policy(
                format!("{denied}:1:needle\n").as_bytes(),
                "content",
                &root,
                &security
            ),
            ""
        );

        // A denied pathname containing a newline followed by an allowed-looking
        // suffix is judged as the whole pathname, not the suffix.
        let crafted = format!("{}/private/a\n{allowed}\x001:needle\n", root.display());
        assert_eq!(
            filter_rg_output_by_policy(crafted.as_bytes(), "content", &root, &security),
            ""
        );

        // A pathname that is not valid UTF-8 is dropped rather than repaired.
        let mut invalid = root.join("x").display().to_string().into_bytes();
        invalid.extend_from_slice(b"\xff\x001:needle\n");
        assert_eq!(
            filter_rg_output_by_policy(&invalid, "content", &root, &security),
            ""
        );
    }

    #[tokio::test]
    async fn search_does_not_return_files_under_a_nested_write_only_root() {
        if which::which("rg").is_err() {
            return;
        }
        let dir = TempDir::new().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let workspace = root.join("ws");
        let data = root.join("data");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(data.join("drop")).unwrap();
        std::fs::write(data.join("drop/s.txt"), "needle secret").unwrap();
        std::fs::write(data.join("x.txt"), "needle public").unwrap();
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: workspace,
            workspace_only: false,
            forbidden_paths: vec![],
            allowed_roots_write_only: vec![data.join("drop")],
            ..SecurityPolicy::default()
        });
        assert!(!security.is_resolved_path_readable(&data.join("drop/s.txt")));
        assert!(security.is_resolved_path_readable(&data.join("x.txt")));
        let tool = ContentSearchTool::new(security);

        let result = tool
            .execute(json!({"pattern": "needle", "path": data.display().to_string()}))
            .await
            .unwrap();

        let output = format!("{result:?}");
        assert!(
            !output.contains("secret"),
            "write-only content leaked: {output}"
        );
        assert!(output.contains("x.txt"), "readable match missing: {output}");
    }

    #[tokio::test]
    async fn relative_search_under_a_deeper_allow_passes_the_registered_wrapper() {
        let dir = TempDir::new().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("private/public")).unwrap();
        std::fs::write(root.join("private/public/x.txt"), "needle public").unwrap();
        std::fs::write(root.join("private/s.txt"), "needle secret").unwrap();
        let mut profile = zeroclaw_config::schema::RiskProfileConfig::default();
        profile.sandbox_policy.allow_read = Some(vec![".".into(), "private/public".into()]);
        profile.sandbox_policy.deny_read = Some(vec!["private".into()]);
        let security = Arc::new(SecurityPolicy::from_risk_profile(&profile, &root));
        let tool = crate::wrappers::PathGuardedTool::new(
            ContentSearchTool::new(security.clone()),
            security,
            crate::wrappers::PathAccessMode::Legacy,
        );

        let result = tool
            .execute(json!({"pattern": "needle", "path": "private/public"}))
            .await
            .unwrap();

        assert!(result.success, "search refused: {:?}", result.error);
        let output = format!("{result:?}");
        assert!(output.contains("x.txt"), "allowed match missing: {output}");
        assert!(
            !output.contains("secret"),
            "denied content leaked: {output}"
        );
    }

    #[tokio::test]
    async fn multiline_search_stays_available_under_a_nested_read_denial() {
        if which::which("rg").is_err() {
            return;
        }
        let dir = TempDir::new().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir(root.join("private")).unwrap();
        std::fs::write(root.join("private/s.txt"), "alpha\nbeta secret").unwrap();
        std::fs::write(root.join("x.txt"), "alpha\nbeta public").unwrap();
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: root.clone(),
            forbidden_paths: vec![root.join("private").display().to_string()],
            ..SecurityPolicy::default()
        });
        let tool = ContentSearchTool::new(security);

        let result = tool
            .execute(json!({"pattern": "alpha\\nbeta", "multiline": true}))
            .await
            .unwrap();

        assert!(
            result.success,
            "multiline search failed: {:?}",
            result.error
        );
        let output = format!("{result:?}");
        assert!(output.contains("x.txt"), "allowed match missing: {output}");
        assert!(
            !output.contains("secret"),
            "denied content leaked: {output}"
        );
        assert!(!output.contains("s.txt"), "denied file listed: {output}");
    }

    #[test]
    fn grep_backend_accepts_plain_canonical_path() {
        let dir = TempDir::new().unwrap();
        let authorized = std::fs::canonicalize(dir.path()).unwrap();
        let security = test_security(authorized.clone());

        assert_eq!(
            effective_search_backend(SearchBackend::Grep, &authorized, &security),
            SearchBackend::Grep
        );
    }

    #[cfg(windows)]
    #[test]
    fn grep_backend_rejects_normalization_changing_component() {
        let dir = TempDir::new().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let tricky = root.join(".. ");
        std::fs::create_dir(&tricky).unwrap();
        let authorized = std::fs::canonicalize(&tricky).unwrap();
        let security = test_security(root.clone());

        let backend = effective_search_backend(SearchBackend::Grep, &authorized, &security);
        std::fs::remove_dir(&tricky).unwrap();

        assert_eq!(backend, SearchBackend::Internal);
    }

    #[cfg(windows)]
    #[test]
    fn grep_backend_rejects_path_that_needs_extended_length_handling() {
        use std::os::windows::ffi::OsStrExt;

        let dir = TempDir::new().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let mut long_path = root.clone();
        while strip_verbatim_prefix(&long_path)
            .as_os_str()
            .encode_wide()
            .count()
            < 270
        {
            long_path.push("extended_length_component_0123456789");
            std::fs::create_dir(&long_path).unwrap();
        }
        let authorized = std::fs::canonicalize(&long_path).unwrap();
        let security = test_security(root.clone());

        let backend = effective_search_backend(SearchBackend::Grep, &authorized, &security);
        std::fs::remove_dir_all(&root).unwrap();

        assert_eq!(backend, SearchBackend::Internal);
    }

    #[tokio::test]
    async fn content_search_refuses_path_under_write_only_root() {
        let workspace = TempDir::new().unwrap();
        let sibling = TempDir::new().unwrap();
        std::fs::write(sibling.path().join("a.rs"), "needle").unwrap();

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: workspace.path().to_path_buf(),
            allowed_roots_write_only: vec![sibling.path().to_path_buf()],
            workspace_only: false,
            ..SecurityPolicy::default()
        });
        let tool = ContentSearchTool::new(security);

        let result = tool
            .execute(json!({
                "pattern": "needle",
                "path": sibling.path().to_string_lossy(),
            }))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("outside the allowed workspace")
                || result
                    .error
                    .as_deref()
                    .unwrap_or_default()
                    .contains("Absolute paths are not allowed"),
            "expected refusal of write-only root for read operation; got: {:?}",
            result.error
        );
    }
}
