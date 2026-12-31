use crate::helpers::filesystem_boundary::{
    FilesystemBoundaryError, copy_file_atomic, create_dir_path_nofollow,
    open_absolute_dir_nofollow, open_dir_nofollow, open_file_nofollow, write_file_atomic,
};
use async_trait::async_trait;
use cap_std::fs::Dir;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult};
use zeroclaw_config::policy::{SecurityPolicy, ToolOperation};

mod sqlite;

/// Shared-data backup tool: create, list, verify, and restore timestamped backups
/// with SHA-256 manifest integrity checking.
#[derive(Clone)]
pub struct BackupTool {
    data_root: PathBuf,
    include_dirs: Vec<String>,
    max_keep: usize,
    security: Arc<SecurityPolicy>,
}

impl BackupTool {
    pub fn new(workspace_dir: PathBuf, include_dirs: Vec<String>, max_keep: usize) -> Self {
        let security = Arc::new(SecurityPolicy {
            workspace_dir: workspace_dir.clone(),
            ..SecurityPolicy::default()
        });
        Self::new_with_data_root_and_security(workspace_dir, include_dirs, max_keep, security)
    }

    pub fn new_with_security(
        include_dirs: Vec<String>,
        max_keep: usize,
        security: Arc<SecurityPolicy>,
    ) -> Self {
        Self::new_with_data_root_and_security(
            security.workspace_dir.clone(),
            include_dirs,
            max_keep,
            security,
        )
    }

    pub fn new_with_data_root_and_security(
        data_root: PathBuf,
        include_dirs: Vec<String>,
        max_keep: usize,
        security: Arc<SecurityPolicy>,
    ) -> Self {
        // Extend only this tool's policy view; the shared per-agent policy
        // remains unchanged for every other tool.
        let mut scoped_security = (*security).clone();
        if !scoped_security.allowed_roots.contains(&data_root) {
            scoped_security.allowed_roots.push(data_root.clone());
        }
        Self {
            data_root,
            include_dirs,
            max_keep,
            security: Arc::new(scoped_security),
        }
    }

    fn cmd_create(
        &self,
        cancellation: &BlockingOperationCancellation,
    ) -> anyhow::Result<ToolResult> {
        cancellation.checkpoint()?;
        if self.max_keep == 0 {
            return Ok(rejected(tool_text("tool-backup-error-max-keep")));
        }

        let ts = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
        let name = format!("backup-{ts}");
        let (workspace_path, workspace) = self.open_workspace()?;
        let backups_path = workspace_path.join("backups");
        self.authorize_write(&backups_path, WriteTarget::Archive)?;

        // Validate every source tree before creating the backup directory so
        // a stable symlink rejection cannot leave a partial backup behind.
        let mut sources = Vec::new();
        for sub in &self.include_dirs {
            let relative = contained_relative_path(sub)?.to_path_buf();
            if overlaps_backups_output(&relative) {
                return Ok(rejected(tool_text_arg(
                    "tool-backup-error-source-overlap",
                    "path",
                    &relative.display().to_string(),
                )));
            }
            let source_path = workspace_path.join(&relative);
            if let Some(src) = open_dir_no_symlinks_checked(
                &workspace,
                &relative,
                &workspace_path,
                &self.security,
            )? {
                validate_tree_no_symlinks(&src, &relative, &source_path, &self.security)?;
                sources.push((relative, src));
            }
        }

        #[cfg(windows)]
        {
            let existing = open_dir_no_symlinks_checked(
                &workspace,
                Path::new("backups"),
                &workspace_path,
                &self.security,
            )?
            .map(|backups| list_backup_names(&backups, &backups_path, &self.security))
            .transpose()?
            .map_or(0, |names| names.len());
            if existing >= self.max_keep {
                return Err(boundary_violation(tool_text(
                    "tool-backup-error-rotation-platform",
                )));
            }
        }

        let backup_path = backups_path.join(&name);
        self.authorize_write(&backup_path, WriteTarget::Archive)?;
        self.authorize_write(&backup_path.join("manifest.json"), WriteTarget::Archive)?;
        for (relative, src) in &sources {
            self.authorize_write_prefixes(&backup_path, relative, WriteTarget::Archive)?;
            validate_copy_destination(
                src,
                None,
                relative,
                &workspace_path.join(relative),
                &backup_path.join(relative),
                &self.security,
                WriteTarget::Archive,
            )?;
        }

        cancellation.checkpoint()?;
        let backups = create_dir_path_nofollow(&workspace, Path::new("backups"))?;
        cancellation.checkpoint()?;
        backups.create_dir(&name)?;
        let backup = open_dir_nofollow(&backups, Path::new(&name))?;

        let filled = self.fill_backup(
            sources,
            &workspace_path,
            &backup,
            &backup_path,
            cancellation,
        );
        // Rotation counts every backup directory, so a partial one could push
        // out a complete backup. Windows has no rotation, see enforce_max_keep.
        #[cfg(not(windows))]
        if filled.is_err() {
            let _ = backups.remove_dir_all(&name);
        }
        let file_count = filled?;

        // Enforce max_keep: remove oldest backups beyond the limit.
        self.enforce_max_keep(&backups, &backups_path, cancellation)?;

        Ok(ToolResult {
            success: true,
            output: json!({
                "backup": name,
                "file_count": file_count,
            })
            .to_string()
            .into(),
            error: None,
        })
    }

    /// Copy the sources and write the manifest. Returns the number of files.
    fn fill_backup(
        &self,
        sources: Vec<(PathBuf, Dir)>,
        workspace_path: &Path,
        backup: &Dir,
        backup_path: &Path,
        cancellation: &BlockingOperationCancellation,
    ) -> anyhow::Result<usize> {
        for (relative, src) in sources {
            cancellation.checkpoint()?;
            let destination_path = backup_path.join(&relative);
            self.authorize_write_prefixes(backup_path, &relative, WriteTarget::Archive)?;
            cancellation.checkpoint()?;
            let dst = create_dir_path_nofollow(backup, &relative)?;
            copy_dir_recursive(
                &src,
                &workspace_path.join(&relative),
                &dst,
                &destination_path,
                &self.security,
                WriteTarget::Archive,
                cancellation,
            )?;
        }

        cancellation.checkpoint()?;
        let checksums = compute_checksums(backup, backup_path, &self.security)?;
        let file_count = checksums.len();
        let manifest = serde_json::to_string_pretty(&checksums)?;
        self.authorize_write(&backup_path.join("manifest.json"), WriteTarget::Archive)?;
        cancellation.checkpoint()?;
        write_file_atomic(backup, Path::new("manifest.json"), manifest.as_bytes())?;
        Ok(file_count)
    }

    fn enforce_max_keep(
        &self,
        backups_dir: &Dir,
        backups_path: &Path,
        cancellation: &BlockingOperationCancellation,
    ) -> anyhow::Result<()> {
        let mut backups = list_backup_names(backups_dir, backups_path, &self.security)?;
        // Sorted newest-first; drop excess from the tail.
        while backups.len() > self.max_keep {
            cancellation.checkpoint()?;
            if let Some(old) = backups.pop() {
                authorize_deletion_tree(
                    backups_dir,
                    Path::new(&old),
                    &backups_path.join(&old),
                    &self.security,
                )?;
                cancellation.checkpoint()?;
                #[cfg(not(windows))]
                backups_dir.remove_dir_all(old)?;
                #[cfg(windows)]
                return Err(boundary_violation(tool_text(
                    "tool-backup-error-rotation-platform",
                )));
            }
        }
        Ok(())
    }

    fn open_workspace(&self) -> anyhow::Result<(PathBuf, Dir)> {
        let canonical = std::fs::canonicalize(&self.data_root)?;
        if !self.security.is_resolved_path_readable(&canonical) {
            return Err(boundary_violation(tool_text_arg(
                "tool-backup-error-read-blocked",
                "path",
                &canonical.display().to_string(),
            )));
        }
        let dir = open_absolute_dir_nofollow(&canonical)?;
        Ok((canonical, dir))
    }

    fn authorize_write(&self, path: &Path, target: WriteTarget) -> anyhow::Result<()> {
        if !target.allows(&self.security, path) {
            return Err(boundary_violation(tool_text_arg(
                "tool-backup-error-write-blocked",
                "path",
                &path.display().to_string(),
            )));
        }
        Ok(())
    }

    fn authorize_read(&self, path: &Path) -> anyhow::Result<()> {
        ensure_readable(&self.security, path)
    }

    fn authorize_write_prefixes(
        &self,
        root: &Path,
        relative: &Path,
        target: WriteTarget,
    ) -> anyhow::Result<()> {
        let mut path = root.to_path_buf();
        for component in relative.components() {
            path.push(component);
            self.authorize_write(&path, target)?;
        }
        Ok(())
    }

    fn cmd_list(&self) -> anyhow::Result<ToolResult> {
        let (workspace_path, workspace) = self.open_workspace()?;
        let backups_path = workspace_path.join("backups");
        let Some(backups) = open_dir_no_symlinks_checked(
            &workspace,
            Path::new("backups"),
            &workspace_path,
            &self.security,
        )?
        else {
            return Ok(ToolResult {
                success: true,
                output: "[]".into(),
                error: None,
            });
        };
        let dirs = list_backup_names(&backups, &backups_path, &self.security)?;
        let mut items = Vec::new();
        for name in dirs {
            let backup_path = backups_path.join(&name);
            let backup = open_named_backup(&backups, &name, &backup_path, &self.security)?;
            self.authorize_read(&backup_path)?;
            let file_count = match backup.symlink_metadata("manifest.json") {
                Ok(meta) if meta.is_file() && !meta.is_symlink() => {
                    let manifest_path = backup_path.join("manifest.json");
                    self.authorize_read(&manifest_path)?;
                    let data = read_file_to_string_nofollow(
                        &backup,
                        Path::new("manifest.json"),
                        &manifest_path,
                        &self.security,
                    )?;
                    let map: HashMap<String, String> =
                        serde_json::from_str(&data).unwrap_or_default();
                    map.len()
                }
                Ok(_) => 0,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
                Err(error) => return Err(error.into()),
            };
            let meta = backup.dir_metadata()?;
            let created = meta
                .created()
                .or_else(|_| meta.modified())
                .map(cap_std::time::SystemTime::into_std)?;
            let dt: chrono::DateTime<chrono::Utc> = created.into();
            items.push(json!({
                "name": name,
                "file_count": file_count,
                "created": dt.to_rfc3339(),
            }));
        }
        Ok(ToolResult {
            success: true,
            output: serde_json::to_string_pretty(&items)?.into(),
            error: None,
        })
    }

    fn cmd_verify(&self, backup_name: &str) -> anyhow::Result<ToolResult> {
        if let Err(error) = validate_backup_name(backup_name) {
            return Ok(rejected(error.to_string()));
        }
        let (workspace_path, workspace) = self.open_workspace()?;
        let backups_path = workspace_path.join("backups");
        let Some(backups) = open_dir_no_symlinks_checked(
            &workspace,
            Path::new("backups"),
            &workspace_path,
            &self.security,
        )?
        else {
            return Ok(rejected(tool_text_arg(
                "tool-backup-error-not-found",
                "name",
                backup_name,
            )));
        };
        let backup_path = backups_path.join(backup_name);
        let backup = match open_named_backup(&backups, backup_name, &backup_path, &self.security) {
            Ok(dir) => dir,
            Err(error) if is_not_found(&error) => {
                return Ok(rejected(tool_text_arg(
                    "tool-backup-error-not-found",
                    "name",
                    backup_name,
                )));
            }
            Err(error) => return Err(error),
        };
        let manifest_path = backup_path.join("manifest.json");
        reject_symlink(&backup, Path::new("manifest.json"))?;
        self.authorize_read(&manifest_path)?;
        let data = read_file_to_string_nofollow(
            &backup,
            Path::new("manifest.json"),
            &manifest_path,
            &self.security,
        )?;
        let expected: HashMap<String, String> = serde_json::from_str(&data)?;
        let actual = compute_checksums(&backup, &backup_path, &self.security)?;

        let mut mismatches = Vec::new();
        for (path, expected_hash) in &expected {
            match actual.get(path) {
                Some(actual_hash) if actual_hash == expected_hash => {}
                Some(actual_hash) => mismatches.push(json!({
                    "file": path,
                    "expected": expected_hash,
                    "actual": actual_hash,
                })),
                None => mismatches.push(json!({
                    "file": path,
                    "error": "missing",
                })),
            }
        }
        for path in actual.keys().filter(|path| !expected.contains_key(*path)) {
            mismatches.push(json!({
                "file": path,
                "error": "unexpected",
            }));
        }
        let pass = mismatches.is_empty();
        Ok(ToolResult {
            success: pass,
            output: json!({
                "backup": backup_name,
                "pass": pass,
                "checked": expected.len(),
                "mismatches": mismatches,
            })
            .to_string()
            .into(),
            error: if pass {
                None
            } else {
                Some(tool_text("tool-backup-error-integrity"))
            },
        })
    }

    fn cmd_restore(
        &self,
        backup_name: &str,
        confirm: bool,
        cancellation: Option<&BlockingOperationCancellation>,
    ) -> anyhow::Result<ToolResult> {
        if let Err(error) = validate_backup_name(backup_name) {
            return Ok(rejected(error.to_string()));
        }
        let (workspace_path, workspace) = self.open_workspace()?;
        let backups_path = workspace_path.join("backups");
        let Some(backups) = open_dir_no_symlinks_checked(
            &workspace,
            Path::new("backups"),
            &workspace_path,
            &self.security,
        )?
        else {
            return Ok(rejected(tool_text_arg(
                "tool-backup-error-not-found",
                "name",
                backup_name,
            )));
        };
        let backup_path = backups_path.join(backup_name);
        let backup = match open_named_backup(&backups, backup_name, &backup_path, &self.security) {
            Ok(dir) => dir,
            Err(error) if is_not_found(&error) => {
                return Ok(rejected(tool_text_arg(
                    "tool-backup-error-not-found",
                    "name",
                    backup_name,
                )));
            }
            Err(error) => return Err(error),
        };

        self.authorize_read(&backup_path)?;
        // Collect restorable subdirectories (skip manifest.json).
        let mut restore_items: Vec<String> = Vec::new();
        for entry in backup.entries()? {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| boundary_violation(tool_text("tool-backup-error-non-utf8")))?;
            if name == "manifest.json" {
                continue;
            }
            let source_path = backup_path.join(&name);
            self.authorize_read(&source_path)?;
            if overlaps_backups_output(Path::new(&name)) {
                return Ok(rejected(tool_text_arg(
                    "tool-backup-error-source-overlap",
                    "path",
                    &name,
                )));
            }
            let file_type = entry.file_type()?;
            if file_type.is_symlink() {
                return Err(boundary_violation(tool_text_arg(
                    "tool-backup-error-symlink",
                    "path",
                    &name,
                )));
            }
            if file_type.is_dir() {
                validate_tree_no_symlinks(
                    &open_dir_nofollow(&backup, Path::new(&name))?,
                    Path::new(&name),
                    &source_path,
                    &self.security,
                )?;
                restore_items.push(name);
            }
        }
        restore_items.sort();

        if !confirm {
            return Ok(ToolResult {
                success: true,
                output: json!({
                    "dry_run": true,
                    "backup": backup_name,
                    "would_restore": restore_items,
                })
                .to_string()
                .into(),
                error: None,
            });
        }
        let cancellation = cancellation.ok_or_else(|| {
            anyhow::Error::msg("confirmed restore requires a cancellation handle")
        })?;

        // Validate every source/destination pair before restoring the first
        // directory so a stable destination symlink cannot cause a partial
        // restore before rejection.
        for sub in &restore_items {
            let destination_path = workspace_path.join(sub);
            self.authorize_write(&destination_path, WriteTarget::Live)?;
            let src = open_dir_no_symlinks_checked(
                &backup,
                Path::new(sub),
                &backup_path,
                &self.security,
            )?
            .ok_or_else(|| anyhow::Error::msg(format!("Backup entry disappeared: {sub}")))?;
            let destination = open_restore_destination(&workspace, sub, &destination_path)?;
            validate_copy_destination(
                &src,
                destination.as_ref(),
                Path::new(sub),
                &backup_path.join(sub),
                &destination_path,
                &self.security,
                WriteTarget::Live,
            )?;
            validate_archived_databases(&src, &backup_path.join(sub), cancellation)?;
        }

        for sub in &restore_items {
            cancellation.checkpoint()?;
            let src = open_dir_no_symlinks_checked(
                &backup,
                Path::new(sub),
                &backup_path,
                &self.security,
            )?
            .ok_or_else(|| anyhow::Error::msg(format!("Backup entry disappeared: {sub}")))?;
            let source_path = backup_path.join(sub);
            let destination_path = workspace_path.join(sub);
            self.authorize_write(&destination_path, WriteTarget::Live)?;
            cancellation.checkpoint()?;
            let dst = create_dir_path_nofollow(&workspace, Path::new(sub))?;
            copy_dir_recursive(
                &src,
                &source_path,
                &dst,
                &destination_path,
                &self.security,
                WriteTarget::Live,
                cancellation,
            )?;
        }
        Ok(ToolResult {
            success: true,
            output: json!({
                "restored": backup_name,
                "directories": restore_items,
            })
            .to_string()
            .into(),
            error: None,
        })
    }
}

#[async_trait]
impl Tool for BackupTool {
    fn name(&self) -> &str {
        "backup"
    }

    fn description(&self) -> &str {
        "Create, list, verify, and restore shared data directory backups"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "enum": ["create", "list", "verify", "restore"],
                    "description": "Backup command to execute"
                },
                "backup_name": {
                    "type": "string",
                    "description": "Name of backup (for verify/restore)"
                },
                "confirm": {
                    "type": "boolean",
                    "description": "Confirm restore (required for actual restore, default false)"
                }
            },
            "required": ["command"]
        })
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        let command = match args.get("command").and_then(|v| v.as_str()) {
            Some(c) => c,
            None => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some("Missing 'command' parameter".into()),
                });
            }
        };

        let result = match command {
            "create" => {
                if self
                    .security
                    .enforce_tool_operation(ToolOperation::Act, "backup create")
                    .is_err()
                {
                    return Ok(rejected(tool_text("tool-backup-error-action-blocked")));
                }
                let tool = self.clone();
                spawn_cancellable_blocking(move |cancellation| tool.cmd_create(&cancellation))
                    .await?
            }
            "list" => {
                let tool = self.clone();
                tokio::task::spawn_blocking(move || tool.cmd_list()).await?
            }
            "verify" => {
                let name = args
                    .get("backup_name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Reject
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "param": "backup_name",
                                "command": "verify",
                            })),
                            "backup_tool: missing backup_name for verify"
                        );
                        anyhow::Error::msg("Missing 'backup_name' for verify")
                    })?
                    .to_owned();
                let tool = self.clone();
                tokio::task::spawn_blocking(move || tool.cmd_verify(&name)).await?
            }
            "restore" => {
                let name = args
                    .get("backup_name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Reject
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "param": "backup_name",
                                "command": "restore",
                            })),
                            "backup_tool: missing backup_name for restore"
                        );
                        anyhow::Error::msg("Missing 'backup_name' for restore")
                    })?
                    .to_owned();
                let confirm = args
                    .get("confirm")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if let Err(error) = validate_backup_name(&name) {
                    return Ok(rejected(error.to_string()));
                }
                if confirm
                    && self
                        .security
                        .enforce_tool_operation(ToolOperation::Act, "backup restore")
                        .is_err()
                {
                    return Ok(rejected(tool_text("tool-backup-error-action-blocked")));
                }
                let tool = self.clone();
                if confirm {
                    spawn_cancellable_blocking(move |cancellation| {
                        tool.cmd_restore(&name, true, Some(&cancellation))
                    })
                    .await?
                } else {
                    tokio::task::spawn_blocking(move || tool.cmd_restore(&name, false, None))
                        .await?
                }
            }
            other => Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!("Unknown command: {other}")),
            }),
        };

        match result {
            Ok(result) => Ok(result),
            Err(error) if error.downcast_ref::<BoundaryViolation>().is_some() => {
                Ok(rejected(error.to_string()))
            }
            Err(error) => match error.downcast_ref::<FilesystemBoundaryError>() {
                Some(boundary) if boundary.is_denied() => {
                    Ok(rejected(localize_filesystem_boundary(boundary)))
                }
                _ => Err(error),
            },
        }
    }
}

#[cfg(test)]
type AfterFileCopyHook = Arc<dyn Fn(&Path) + Send + Sync>;

#[derive(Clone, Default)]
struct BlockingOperationCancellation {
    cancelled: Arc<AtomicBool>,
    #[cfg(test)]
    after_file_copy: Option<AfterFileCopyHook>,
}

impl BlockingOperationCancellation {
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    fn checkpoint(&self) -> anyhow::Result<()> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(BlockingOperationCancelled.into());
        }
        Ok(())
    }

    fn after_file_copy(&self, path: &Path) {
        #[cfg(test)]
        if let Some(hook) = &self.after_file_copy {
            hook(path);
        }
        #[cfg(not(test))]
        let _ = path;
    }
}

struct CancelBlockingOperationOnDrop {
    cancellation: BlockingOperationCancellation,
    armed: bool,
}

impl Drop for CancelBlockingOperationOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.cancellation.cancel();
        }
    }
}

#[derive(Debug)]
struct BlockingOperationCancelled;

impl std::fmt::Display for BlockingOperationCancelled {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("backup operation cancelled")
    }
}

impl std::error::Error for BlockingOperationCancelled {}

async fn spawn_cancellable_blocking<F>(
    task: F,
) -> Result<anyhow::Result<ToolResult>, tokio::task::JoinError>
where
    F: FnOnce(BlockingOperationCancellation) -> anyhow::Result<ToolResult> + Send + 'static,
{
    let cancellation = BlockingOperationCancellation::default();
    let worker_cancellation = cancellation.clone();
    let mut cancel_on_drop = CancelBlockingOperationOnDrop {
        cancellation,
        armed: true,
    };
    let result = tokio::task::spawn_blocking(move || task(worker_cancellation)).await;
    cancel_on_drop.armed = false;
    result
}

// -- Helpers ------------------------------------------------------------------

#[derive(Debug)]
struct BoundaryViolation(String);

impl std::fmt::Display for BoundaryViolation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for BoundaryViolation {}

/// Which write check a backup write goes through. `Archive` writes land in the
/// tool's own `backups/` store (create, rotation): they skip the built-in
/// write guardrails, since an archived `config.toml` is a copy, not the live
/// install config (see [`SecurityPolicy::is_resolved_managed_store_writable`]).
/// `Live` writes restore into the workspace and get the full check.
#[derive(Clone, Copy)]
enum WriteTarget {
    Archive,
    Live,
}

impl WriteTarget {
    fn allows(self, security: &SecurityPolicy, path: &Path) -> bool {
        !security.is_runtime_config_path(path)
            && match self {
                Self::Archive => security.is_resolved_managed_store_writable(path),
                Self::Live => security.is_resolved_path_allowed(path),
            }
    }
}

fn boundary_violation(message: impl Into<String>) -> anyhow::Error {
    BoundaryViolation(message.into()).into()
}

fn tool_text(key: &str) -> String {
    crate::i18n::get_required_tool_string(key)
}

fn tool_text_arg(key: &str, name: &str, value: &str) -> String {
    crate::i18n::get_required_tool_string_with_args(key, &[(name, value)])
}

fn localize_filesystem_boundary(error: &FilesystemBoundaryError) -> String {
    match error.localization() {
        Some((key, path)) => {
            crate::i18n::get_required_tool_string_with_args(key, &[("path", &path)])
        }
        None => error.to_string(),
    }
}

fn is_not_found(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

fn rejected(error: String) -> ToolResult {
    ToolResult {
        success: false,
        output: ToolOutput::default(),
        error: Some(error),
    }
}

fn read_file_to_string_nofollow(
    dir: &Dir,
    path: &Path,
    absolute_path: &Path,
    security: &SecurityPolicy,
) -> anyhow::Result<String> {
    ensure_readable(security, absolute_path)?;
    let mut file = open_file_nofollow(dir, path)?;
    ensure_readable(security, absolute_path)?;
    let mut content = String::new();
    file.read_to_string(&mut content)?;
    Ok(content)
}

fn contained_relative_path(path: &str) -> anyhow::Result<&Path> {
    let path = Path::new(path);
    if path.as_os_str().is_empty()
        || path
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err(boundary_violation(tool_text_arg(
            "tool-backup-error-contained",
            "path",
            &path.display().to_string(),
        )));
    }
    Ok(path)
}

fn validate_backup_name(name: &str) -> anyhow::Result<()> {
    let path = contained_relative_path(name)?;
    if path.components().count() != 1 || !name.starts_with("backup-") {
        return Err(boundary_violation(tool_text_arg(
            "tool-backup-error-invalid-name",
            "name",
            name,
        )));
    }
    Ok(())
}

fn overlaps_backups_output(path: &Path) -> bool {
    let Some(std::path::Component::Normal(first)) = path.components().next() else {
        return false;
    };
    // Keep the reserved output name conservative on case-sensitive volumes too;
    // another platform may alias `Backups` and `backups`.
    first.to_string_lossy().eq_ignore_ascii_case("backups")
}

fn ensure_readable(security: &SecurityPolicy, path: &Path) -> anyhow::Result<()> {
    if !security.is_resolved_path_readable(path) {
        return Err(boundary_violation(tool_text_arg(
            "tool-backup-error-read-blocked",
            "path",
            &path.display().to_string(),
        )));
    }
    Ok(())
}

fn reject_symlink(dir: &Dir, path: &Path) -> anyhow::Result<()> {
    match dir.symlink_metadata(path) {
        Ok(metadata) if metadata.is_symlink() => {
            return Err(boundary_violation(tool_text_arg(
                "tool-backup-error-symlink",
                "path",
                &path.display().to_string(),
            )));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn open_dir_no_symlinks_checked(
    root: &Dir,
    relative: &Path,
    absolute_root: &Path,
    security: &SecurityPolicy,
) -> anyhow::Result<Option<Dir>> {
    let mut current = root.try_clone()?;
    let mut current_path = absolute_root.to_path_buf();
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(boundary_violation(tool_text_arg(
                "tool-backup-error-contained",
                "path",
                &relative.display().to_string(),
            )));
        };
        let path = current_path.join(name);
        let metadata = match current.symlink_metadata(name) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if metadata.is_symlink() {
            return Err(boundary_violation(tool_text_arg(
                "tool-backup-error-symlink",
                "path",
                &relative.display().to_string(),
            )));
        }
        if !metadata.is_dir() {
            return Ok(None);
        }
        ensure_readable(security, &path)?;
        current = open_dir_nofollow(&current, Path::new(name))?;
        current_path = path;
    }
    Ok(Some(current))
}

fn open_named_backup(
    backups: &Dir,
    name: &str,
    absolute_path: &Path,
    security: &SecurityPolicy,
) -> anyhow::Result<Dir> {
    validate_backup_name(name)?;
    reject_symlink(backups, Path::new(name))?;
    ensure_readable(security, absolute_path)?;
    let metadata = backups.symlink_metadata(name)?;
    if !metadata.is_dir() {
        return Err(boundary_violation(tool_text_arg(
            "tool-backup-error-not-found",
            "name",
            name,
        )));
    }
    Ok(open_dir_nofollow(backups, Path::new(name))?)
}

fn open_restore_destination(
    workspace: &Dir,
    name: &str,
    absolute_path: &Path,
) -> anyhow::Result<Option<Dir>> {
    match workspace.symlink_metadata(name) {
        Ok(metadata) if metadata.is_symlink() => Err(boundary_violation(tool_text_arg(
            "tool-backup-error-symlink",
            "path",
            &absolute_path.display().to_string(),
        ))),
        Ok(metadata) if metadata.is_dir() => {
            Ok(Some(open_dir_nofollow(workspace, Path::new(name))?))
        }
        Ok(_) => Err(boundary_violation(tool_text_arg(
            "tool-backup-error-not-directory",
            "path",
            &absolute_path.display().to_string(),
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn list_backup_names(
    backups: &Dir,
    absolute_path: &Path,
    security: &SecurityPolicy,
) -> anyhow::Result<Vec<String>> {
    ensure_readable(security, absolute_path)?;
    let mut names = Vec::new();
    for entry in backups.entries()? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let file_type = entry.file_type()?;
        if !file_type.is_symlink() && file_type.is_dir() && validate_backup_name(&name).is_ok() {
            ensure_readable(security, &absolute_path.join(&name))?;
            names.push(name);
        }
    }
    names.sort();
    names.reverse();
    Ok(names)
}

fn authorize_deletion_tree(
    dir: &Dir,
    relative: &Path,
    absolute_path: &Path,
    security: &SecurityPolicy,
) -> anyhow::Result<()> {
    ensure_readable(security, absolute_path)?;
    if !WriteTarget::Archive.allows(security, absolute_path) {
        return Err(boundary_violation(tool_text_arg(
            "tool-backup-error-write-blocked",
            "path",
            &absolute_path.display().to_string(),
        )));
    }
    let backup = open_dir_nofollow(dir, relative)?;
    for entry in backup.entries()? {
        let entry = entry?;
        let name = entry.file_name();
        let child_path = absolute_path.join(&name);
        ensure_readable(security, &child_path)?;
        if !WriteTarget::Archive.allows(security, &child_path) {
            return Err(boundary_violation(tool_text_arg(
                "tool-backup-error-write-blocked",
                "path",
                &child_path.display().to_string(),
            )));
        }
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            return Err(boundary_violation(tool_text_arg(
                "tool-backup-error-symlink",
                "path",
                &child_path.display().to_string(),
            )));
        }
        if file_type.is_dir() {
            authorize_deletion_tree(&backup, Path::new(&name), &child_path, security)?;
        }
    }
    Ok(())
}

fn copy_dir_recursive(
    src: &Dir,
    src_path: &Path,
    dst: &Dir,
    dst_path: &Path,
    security: &SecurityPolicy,
    target: WriteTarget,
    cancellation: &BlockingOperationCancellation,
) -> anyhow::Result<()> {
    ensure_readable(security, src_path)?;
    let mut entries = src.entries()?.collect::<std::io::Result<Vec<_>>>()?;
    // A database comes before its neighbours `-wal`, `-shm` and `-journal`,
    // because its restore can remove files with these names.
    entries.sort_by_key(cap_std::fs::DirEntry::file_name);
    for entry in entries {
        cancellation.checkpoint()?;
        let name = entry.file_name();
        let source_child_path = src_path.join(&name);
        let destination_child_path = dst_path.join(&name);
        ensure_readable(security, &source_child_path)?;
        if !target.allows(security, &destination_child_path) {
            return Err(boundary_violation(tool_text_arg(
                "tool-backup-error-write-blocked",
                "path",
                &destination_child_path.display().to_string(),
            )));
        }
        let file_type = entry.file_type()?;
        if file_type.is_file() && sqlite::is_sidecar(src, src_path, &name, target)? {
            continue;
        }
        if file_type.is_symlink() {
            return Err(boundary_violation(tool_text_arg(
                "tool-backup-error-symlink",
                "path",
                &name.to_string_lossy(),
            )));
        }
        if file_type.is_dir() {
            match dst.symlink_metadata(&name) {
                Ok(metadata) if metadata.is_symlink() => {
                    return Err(boundary_violation(tool_text_arg(
                        "tool-backup-error-symlink",
                        "path",
                        &name.to_string_lossy(),
                    )));
                }
                Ok(metadata) if metadata.is_dir() => {}
                Ok(_) => {
                    return Err(boundary_violation(tool_text_arg(
                        "tool-backup-error-not-directory",
                        "path",
                        &name.to_string_lossy(),
                    )));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    cancellation.checkpoint()?;
                    dst.create_dir(&name)?;
                }
                Err(error) => return Err(error.into()),
            }
            let src_child = open_dir_nofollow(src, Path::new(&name))?;
            let dst_child = open_dir_nofollow(dst, Path::new(&name))?;
            copy_dir_recursive(
                &src_child,
                &source_child_path,
                &dst_child,
                &destination_child_path,
                security,
                target,
                cancellation,
            )?;
        } else if file_type.is_file() {
            reject_symlink(dst, Path::new(&name))?;
            ensure_readable(security, &source_child_path)?;
            if sqlite::is_database(src, src_path, &name, target)? {
                let permissions = src.symlink_metadata(&name)?.permissions();
                let checkpoint = || cancellation.checkpoint();
                match target {
                    WriteTarget::Archive => sqlite::snapshot(
                        src,
                        src_path,
                        dst,
                        dst_path,
                        &name,
                        permissions,
                        &checkpoint,
                    )?,
                    WriteTarget::Live => sqlite::restore(
                        src,
                        src_path,
                        &name,
                        dst,
                        dst_path,
                        permissions,
                        &checkpoint,
                    )?,
                }
                cancellation.after_file_copy(&destination_child_path);
                continue;
            }
            let mut input = open_file_nofollow(src, Path::new(&name))?;
            ensure_readable(security, &source_child_path)?;
            let permissions = input.metadata()?.permissions();
            cancellation.checkpoint()?;
            if matches!(target, WriteTarget::Live) {
                // Again, because the database can have changed its mode.
                sqlite::refuse_sidecar_in_use(dst, dst_path, &name)?;
            }
            copy_file_atomic(dst, Path::new(&name), &mut input, Some(permissions))?;
            cancellation.after_file_copy(&destination_child_path);
        } else {
            return Err(boundary_violation(tool_text_arg(
                "tool-backup-error-special-file",
                "path",
                &name.to_string_lossy(),
            )));
        }
    }
    Ok(())
}

/// Refuse a restore before its first write if an archived database is damaged.
fn validate_archived_databases(
    dir: &Dir,
    absolute_path: &Path,
    cancellation: &BlockingOperationCancellation,
) -> anyhow::Result<()> {
    for entry in dir.entries()? {
        cancellation.checkpoint()?;
        let entry = entry?;
        let name = entry.file_name();
        if entry.file_type()?.is_dir() {
            validate_archived_databases(
                &open_dir_nofollow(dir, Path::new(&name))?,
                &absolute_path.join(&name),
                cancellation,
            )?;
        } else if sqlite::is_database(dir, absolute_path, &name, WriteTarget::Live)? {
            sqlite::check_archived(dir, absolute_path, &name)?;
        }
    }
    Ok(())
}

fn validate_tree_no_symlinks(
    dir: &Dir,
    relative: &Path,
    absolute_path: &Path,
    security: &SecurityPolicy,
) -> anyhow::Result<()> {
    ensure_readable(security, absolute_path)?;
    for entry in dir.entries()? {
        let entry = entry?;
        let name = entry.file_name();
        let path = relative.join(&name);
        let child_path = absolute_path.join(&name);
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            return Err(boundary_violation(tool_text_arg(
                "tool-backup-error-symlink",
                "path",
                &path.display().to_string(),
            )));
        }
        ensure_readable(security, &child_path)?;
        if file_type.is_dir() {
            validate_tree_no_symlinks(
                &open_dir_nofollow(dir, Path::new(&name))?,
                &path,
                &child_path,
                security,
            )?;
        } else if !file_type.is_file() {
            return Err(boundary_violation(tool_text_arg(
                "tool-backup-error-special-file",
                "path",
                &path.display().to_string(),
            )));
        }
    }
    Ok(())
}

fn validate_copy_destination(
    src: &Dir,
    dst: Option<&Dir>,
    relative: &Path,
    src_path: &Path,
    dst_path: &Path,
    security: &SecurityPolicy,
    target: WriteTarget,
) -> anyhow::Result<()> {
    ensure_readable(security, src_path)?;
    for entry in src.entries()? {
        let entry = entry?;
        let name = entry.file_name();
        let path = relative.join(&name);
        let source_child_path = src_path.join(&name);
        let destination_child_path = dst_path.join(&name);
        ensure_readable(security, &source_child_path)?;
        if !target.allows(security, &destination_child_path) {
            return Err(boundary_violation(tool_text_arg(
                "tool-backup-error-write-blocked",
                "path",
                &destination_child_path.display().to_string(),
            )));
        }
        let file_type = entry.file_type()?;
        if matches!(target, WriteTarget::Live)
            && file_type.is_file()
            && sqlite::is_database(src, src_path, &name, target)?
        {
            for sidecar in sqlite::sidecar_names(&name) {
                let sidecar = dst_path.join(sidecar);
                if !target.allows(security, &sidecar) {
                    return Err(boundary_violation(tool_text_arg(
                        "tool-backup-error-write-blocked",
                        "path",
                        &sidecar.display().to_string(),
                    )));
                }
            }
            if let Some(dir) = dst {
                sqlite::refuse_ordinary_neighbours(src, src_path, &name, dir, dst_path)?;
            }
        }
        let destination_metadata = match dst {
            Some(dir) => match dir.symlink_metadata(&name) {
                Ok(metadata) => Some(metadata),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            },
            None => None,
        };
        if destination_metadata
            .as_ref()
            .is_some_and(cap_std::fs::Metadata::is_symlink)
        {
            return Err(boundary_violation(tool_text_arg(
                "tool-backup-error-symlink",
                "path",
                &path.display().to_string(),
            )));
        }
        if file_type.is_dir() {
            let destination_child = match (dst, destination_metadata) {
                (Some(dir), Some(metadata)) if metadata.is_dir() => {
                    Some(open_dir_nofollow(dir, Path::new(&name))?)
                }
                (_, Some(_)) => {
                    return Err(boundary_violation(tool_text_arg(
                        "tool-backup-error-not-directory",
                        "path",
                        &path.display().to_string(),
                    )));
                }
                _ => None,
            };
            validate_copy_destination(
                &open_dir_nofollow(src, Path::new(&name))?,
                destination_child.as_ref(),
                &path,
                &source_child_path,
                &destination_child_path,
                security,
                target,
            )?;
        } else if file_type.is_file()
            && destination_metadata
                .as_ref()
                .is_some_and(cap_std::fs::Metadata::is_dir)
        {
            return Err(boundary_violation(tool_text_arg(
                "tool-backup-error-is-directory",
                "path",
                &path.display().to_string(),
            )));
        } else if file_type.is_file()
            && destination_metadata
                .as_ref()
                .is_some_and(|metadata| !metadata.is_file())
        {
            return Err(FilesystemBoundaryError::Denied {
                key: "tool-filesystem-boundary-error-not-regular",
                path,
            }
            .into());
        } else if let (WriteTarget::Live, true, Some(dir), Some(_)) =
            (target, file_type.is_file(), dst, &destination_metadata)
        {
            sqlite::check_destination(src, src_path, &name, dir, dst_path)?;
        }
    }
    Ok(())
}

fn compute_checksums(
    dir: &Dir,
    absolute_path: &Path,
    security: &SecurityPolicy,
) -> anyhow::Result<HashMap<String, String>> {
    let mut map = HashMap::new();
    walk_and_hash(dir, Path::new(""), absolute_path, &mut map, security)?;
    Ok(map)
}

fn walk_and_hash(
    dir: &Dir,
    relative: &Path,
    absolute_path: &Path,
    map: &mut HashMap<String, String>,
    security: &SecurityPolicy,
) -> anyhow::Result<()> {
    ensure_readable(security, absolute_path)?;
    for entry in dir.entries()? {
        let entry = entry?;
        let name = entry.file_name();
        let path = relative.join(&name);
        let child_path = absolute_path.join(&name);
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            return Err(boundary_violation(tool_text_arg(
                "tool-backup-error-symlink",
                "path",
                &path.display().to_string(),
            )));
        }
        ensure_readable(security, &child_path)?;
        if file_type.is_dir() {
            let child = open_dir_nofollow(dir, Path::new(&name))?;
            walk_and_hash(&child, &path, &child_path, map, security)?;
        } else if file_type.is_file() {
            let rel = path.to_string_lossy().replace('\\', "/");
            if rel == "manifest.json" {
                continue;
            }
            let mut input = open_file_nofollow(dir, Path::new(&name))?;
            ensure_readable(security, &child_path)?;
            let mut hasher = Sha256::new();
            let mut buffer = [0u8; 64 * 1024];
            loop {
                let count = input.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                hasher.update(&buffer[..count]);
            }
            let hash = hex::encode(hasher.finalize());
            map.insert(rel, hash);
        } else {
            return Err(boundary_violation(tool_text_arg(
                "tool-backup-error-special-file",
                "path",
                &path.display().to_string(),
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_constructor_remains_available() {
        let _ = BackupTool::new(
            std::env::temp_dir().join("workspace"),
            vec!["config".into()],
            3,
        );
    }
    use tempfile::TempDir;
    use zeroclaw_config::autonomy::AutonomyLevel;

    fn make_tool(tmp: &TempDir) -> BackupTool {
        make_tool_at(tmp.path(), AutonomyLevel::Supervised)
    }

    fn make_tool_with_autonomy(tmp: &TempDir, autonomy: AutonomyLevel) -> BackupTool {
        make_tool_at(tmp.path(), autonomy)
    }

    fn make_tool_at(workspace: &Path, autonomy: AutonomyLevel) -> BackupTool {
        make_tool_at_with_max_keep(workspace, autonomy, 10)
    }

    fn make_tool_at_with_max_keep(
        workspace: &Path,
        autonomy: AutonomyLevel,
        max_keep: usize,
    ) -> BackupTool {
        let security = Arc::new(SecurityPolicy {
            autonomy,
            workspace_dir: workspace.to_path_buf(),
            ..SecurityPolicy::default()
        });
        BackupTool::new_with_security(vec!["config".into(), "memory".into()], max_keep, security)
    }

    #[test]
    fn dropping_blocking_operation_guard_signals_cancellation() {
        let cancellation = BlockingOperationCancellation::default();
        {
            let _guard = CancelBlockingOperationOnDrop {
                cancellation: cancellation.clone(),
                armed: true,
            };
            assert!(cancellation.checkpoint().is_ok());
        }
        assert!(cancellation.checkpoint().is_err());
    }

    #[test]
    fn confirmed_restore_cancellation_stops_before_later_root_mutation() {
        let workspace = TempDir::new().unwrap();
        for directory in ["config", "memory"] {
            std::fs::create_dir_all(workspace.path().join(directory)).unwrap();
            std::fs::write(workspace.path().join(directory).join("value.txt"), "backup").unwrap();
        }
        let tool = make_tool(&workspace);
        let created = tool
            .cmd_create(&BlockingOperationCancellation::default())
            .unwrap();
        let created: serde_json::Value = serde_json::from_str(&created.output).unwrap();
        let backup_name = created["backup"].as_str().unwrap().to_owned();
        std::fs::write(workspace.path().join("config/value.txt"), "current-config").unwrap();
        std::fs::write(workspace.path().join("memory/value.txt"), "current-memory").unwrap();

        let (copied_tx, copied_rx) = std::sync::mpsc::sync_channel(0);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(0);
        let copied_tx = std::sync::Mutex::new(Some(copied_tx));
        let release_rx = std::sync::Mutex::new(release_rx);
        let cancellation = BlockingOperationCancellation {
            cancelled: Arc::new(AtomicBool::new(false)),
            after_file_copy: Some(Arc::new(move |path| {
                if path.ends_with("config/value.txt")
                    && let Some(tx) = copied_tx.lock().unwrap().take()
                {
                    tx.send(()).unwrap();
                    release_rx.lock().unwrap().recv().unwrap();
                }
            })),
        };
        let worker_cancellation = cancellation.clone();
        let worker = std::thread::spawn(move || {
            tool.cmd_restore(&backup_name, true, Some(&worker_cancellation))
        });

        copied_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("restore should reach the first copied file");
        cancellation.cancel();
        release_tx.send(()).unwrap();
        let error = worker.join().unwrap().unwrap_err();

        assert!(error.downcast_ref::<BlockingOperationCancelled>().is_some());
        assert_eq!(
            std::fs::read_to_string(workspace.path().join("config/value.txt")).unwrap(),
            "backup"
        );
        assert_eq!(
            std::fs::read_to_string(workspace.path().join("memory/value.txt")).unwrap(),
            "current-memory"
        );
    }

    #[tokio::test]
    async fn backup_restores_unicode_paths_and_binary_bytes_with_exact_manifest() {
        let tmp = TempDir::new().unwrap();
        let binary_path = Path::new("config").join("资料 space").join("[draft]🦀.bin");
        let text_path = Path::new("memory").join("偏好.md");
        let binary = b"\x00\xff\x80\n\r\\\"";
        let text = "中文 e\u{301}\n\n🦀\r\n".as_bytes();
        std::fs::create_dir_all(tmp.path().join(binary_path.parent().unwrap())).unwrap();
        std::fs::create_dir_all(tmp.path().join("memory")).unwrap();
        std::fs::write(tmp.path().join(&binary_path), binary).unwrap();
        std::fs::write(tmp.path().join(&text_path), text).unwrap();
        let tool = make_tool(&tmp);

        let created = tool.execute(json!({"command": "create"})).await.unwrap();
        assert!(created.success, "{:?}", created.error);
        let created: serde_json::Value = serde_json::from_str(&created.output).unwrap();
        assert_eq!(created["file_count"], 2);
        let name = created["backup"].as_str().unwrap();
        let archive = tmp.path().join("backups").join(name);
        assert_eq!(std::fs::read(archive.join(&binary_path)).unwrap(), binary);
        assert_eq!(std::fs::read(archive.join(&text_path)).unwrap(), text);
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(archive.join("manifest.json")).unwrap()).unwrap();
        // Fixed SHA-256 values for the literal fixtures, independent of the manifest writer.
        assert_eq!(
            manifest,
            json!({
                "config/资料 space/[draft]🦀.bin": "90d4f813605c074b284de8606df52214273aa245bca677043616d2009798d612",
                "memory/偏好.md": "fde24f6991ececf2465a263365f8bdd06edd4aa209c9bf32522bb284cd2a32d1"
            })
        );

        let verified = tool
            .execute(json!({"command": "verify", "backup_name": name}))
            .await
            .unwrap();
        assert!(verified.success, "{:?}", verified.error);
        std::fs::write(tmp.path().join(&binary_path), b"changed").unwrap();
        std::fs::remove_file(tmp.path().join(&text_path)).unwrap();
        let restored = tool
            .execute(json!({
                "command": "restore", "backup_name": name, "confirm": true
            }))
            .await
            .unwrap();
        assert!(restored.success, "{:?}", restored.error);
        assert_eq!(
            std::fs::read(tmp.path().join(&binary_path)).unwrap(),
            binary
        );
        assert_eq!(std::fs::read(tmp.path().join(&text_path)).unwrap(), text);
    }

    #[tokio::test]
    async fn create_backup_produces_manifest() {
        let tmp = TempDir::new().unwrap();
        // Seed workspace subdirectories.
        let cfg_dir = tmp.path().join("config");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(cfg_dir.join("a.toml"), "key = 1").unwrap();

        let tool = make_tool(&tmp);
        let res = tool.execute(json!({"command": "create"})).await.unwrap();
        assert!(res.success, "create failed: {:?}", res.error);

        let parsed: serde_json::Value = serde_json::from_str(&res.output).unwrap();
        assert_eq!(parsed["file_count"], 1);

        // Manifest should exist inside the backup directory.
        let backup_name = parsed["backup"].as_str().unwrap();
        let manifest = tmp
            .path()
            .join("backups")
            .join(backup_name)
            .join("manifest.json");
        assert!(manifest.exists());
    }

    #[tokio::test]
    async fn create_backup_rejects_source_containing_backup_output() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("backups/backup-existing")).unwrap();
        std::fs::write(
            tmp.path().join("backups/backup-existing/manifest.json"),
            "{}",
        )
        .unwrap();
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: tmp.path().to_path_buf(),
            ..SecurityPolicy::default()
        });
        let tool = BackupTool::new_with_security(vec!["backups".into()], 10, security);

        let result = tool.execute(json!({"command": "create"})).await.unwrap();

        assert!(!result.success);
        assert_eq!(
            std::fs::read_dir(tmp.path().join("backups"))
                .unwrap()
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn create_rejects_case_aliases_of_backup_output_before_mutation() {
        for include in ["Backups", "BACKUPS", "Backups/sub"] {
            let tmp = TempDir::new().unwrap();
            let tool = BackupTool::new(tmp.path().to_path_buf(), vec![include.to_string()], 10);

            let result = tool.execute(json!({"command": "create"})).await.unwrap();

            assert!(
                !result.success,
                "include path unexpectedly accepted: {include}"
            );
            assert_eq!(
                result.error,
                Some(tool_text_arg(
                    "tool-backup-error-source-overlap",
                    "path",
                    include
                ))
            );
            assert!(!tmp.path().join("backups").exists());
        }
    }

    #[tokio::test]
    async fn verify_backup_detects_corruption() {
        let tmp = TempDir::new().unwrap();
        let cfg_dir = tmp.path().join("config");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(cfg_dir.join("a.toml"), "original").unwrap();

        let tool = make_tool(&tmp);
        let res = tool.execute(json!({"command": "create"})).await.unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&res.output).unwrap();
        let name = parsed["backup"].as_str().unwrap();

        // Corrupt a file inside the backup.
        let backed_up = tmp.path().join("backups").join(name).join("config/a.toml");
        std::fs::write(&backed_up, "corrupted").unwrap();

        let res = tool
            .execute(json!({"command": "verify", "backup_name": name}))
            .await
            .unwrap();
        assert!(!res.success);
        let v: serde_json::Value = serde_json::from_str(&res.output).unwrap();
        assert!(!v["mismatches"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn verify_backup_rejects_unmanifested_file() {
        let tmp = TempDir::new().unwrap();
        let cfg_dir = tmp.path().join("config");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(cfg_dir.join("a.toml"), "original").unwrap();
        let tool = make_tool(&tmp);
        let created = tool.execute(json!({"command": "create"})).await.unwrap();
        let created: serde_json::Value = serde_json::from_str(&created.output).unwrap();
        let backup_name = created["backup"].as_str().unwrap();
        std::fs::write(
            tmp.path()
                .join("backups")
                .join(backup_name)
                .join("config/unexpected.toml"),
            "unexpected",
        )
        .unwrap();

        let verified = tool
            .execute(json!({"command": "verify", "backup_name": backup_name}))
            .await
            .unwrap();
        assert!(!verified.success);
        let output: serde_json::Value = serde_json::from_str(&verified.output).unwrap();
        assert!(output["mismatches"].as_array().unwrap().iter().any(|item| {
            item["file"] == "config/unexpected.toml" && item["error"] == "unexpected"
        }));
    }

    #[tokio::test]
    async fn verify_and_restore_reject_escaping_backup_names() {
        let root = TempDir::new().unwrap();
        let workspace = root.path().join("workspace");
        let outside = root.path().join("backup-escape");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("manifest.json"), "{}").unwrap();

        let tool = make_tool_at(&workspace, AutonomyLevel::Supervised);
        let expected_error =
            tool_text_arg("tool-backup-error-contained", "path", "../backup-escape");
        for command in ["verify", "restore"] {
            let result = tool
                .execute(json!({
                    "command": command,
                    "backup_name": "../backup-escape",
                    "confirm": true
                }))
                .await
                .unwrap();
            assert!(!result.success);
            assert_eq!(result.error.as_deref(), Some(expected_error.as_str()));
        }

        assert!(outside.join("manifest.json").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn list_and_verify_do_not_follow_symlinked_manifest() {
        use std::os::unix::fs::symlink;

        let workspace = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        std::fs::create_dir_all(workspace.path().join("config")).unwrap();
        std::fs::write(workspace.path().join("config/value.txt"), "value").unwrap();
        let tool = make_tool(&workspace);
        let created = tool.execute(json!({"command": "create"})).await.unwrap();
        let created: serde_json::Value = serde_json::from_str(&created.output).unwrap();
        let backup_name = created["backup"].as_str().unwrap();
        let manifest = workspace
            .path()
            .join("backups")
            .join(backup_name)
            .join("manifest.json");
        let outside_manifest = outside.path().join("manifest.json");
        std::fs::write(&outside_manifest, "{}").unwrap();
        std::fs::remove_file(&manifest).unwrap();
        symlink(&outside_manifest, &manifest).unwrap();

        let listed = tool.execute(json!({"command": "list"})).await.unwrap();
        assert!(listed.success);
        let listed: serde_json::Value = serde_json::from_str(&listed.output).unwrap();
        assert_eq!(listed[0]["file_count"], 0);

        let verified = tool
            .execute(json!({"command": "verify", "backup_name": backup_name}))
            .await
            .unwrap();
        assert!(!verified.success);
        assert!(verified.error.as_deref().unwrap_or("").contains("symlink"));
    }

    #[tokio::test]
    async fn read_only_policy_blocks_backup_mutations() {
        let tmp = TempDir::new().unwrap();
        let tool = make_tool_with_autonomy(&tmp, AutonomyLevel::ReadOnly);

        let result = tool.execute(json!({"command": "create"})).await.unwrap();

        assert!(!result.success);
        assert!(!tmp.path().join("backups").exists());
    }

    #[tokio::test]
    async fn read_only_policy_blocks_restore_before_any_write() {
        let workspace = TempDir::new().unwrap();
        for directory in ["config", "memory"] {
            std::fs::create_dir_all(workspace.path().join(directory)).unwrap();
            std::fs::write(workspace.path().join(directory).join("value.txt"), "backup").unwrap();
        }

        let creator = make_tool(&workspace);
        let created = creator.execute(json!({"command": "create"})).await.unwrap();
        let created: serde_json::Value = serde_json::from_str(&created.output).unwrap();
        let backup_name = created["backup"].as_str().unwrap();

        std::fs::write(workspace.path().join("config/value.txt"), "current-config").unwrap();
        std::fs::write(workspace.path().join("memory/value.txt"), "current-memory").unwrap();
        let read_only = make_tool_with_autonomy(&workspace, AutonomyLevel::ReadOnly);

        let result = read_only
            .execute(json!({
                "command": "restore",
                "backup_name": backup_name,
                "confirm": true
            }))
            .await
            .unwrap();

        assert!(!result.success);
        let action_blocked = tool_text("tool-backup-error-action-blocked");
        assert_eq!(result.error.as_deref(), Some(action_blocked.as_str()));
        assert_eq!(
            std::fs::read_to_string(workspace.path().join("config/value.txt")).unwrap(),
            "current-config"
        );
        assert_eq!(
            std::fs::read_to_string(workspace.path().join("memory/value.txt")).unwrap(),
            "current-memory"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn restore_preflights_special_file_before_earlier_root_mutation() {
        use std::os::unix::fs::FileTypeExt;

        let workspace = TempDir::new().unwrap();
        for directory in ["config", "memory"] {
            std::fs::create_dir_all(workspace.path().join(directory)).unwrap();
            std::fs::write(workspace.path().join(directory).join("value.txt"), "backup").unwrap();
        }
        let tool = make_tool(&workspace);
        let created = tool.execute(json!({"command": "create"})).await.unwrap();
        assert!(created.success);
        let created: serde_json::Value = serde_json::from_str(&created.output).unwrap();
        std::fs::write(workspace.path().join("config/value.txt"), "current-config").unwrap();
        let memory = Dir::open_ambient_dir(
            workspace.path().join("memory"),
            cap_std::ambient_authority(),
        )
        .unwrap();
        memory.remove_file("value.txt").unwrap();
        assert!(
            std::process::Command::new("mkfifo")
                .arg(workspace.path().join("memory/value.txt"))
                .status()
                .unwrap()
                .success()
        );

        let result = tool
            .execute(json!({
                "command": "restore",
                "backup_name": created["backup"],
                "confirm": true
            }))
            .await
            .unwrap();
        assert!(!result.success);
        assert_eq!(
            std::fs::read_to_string(workspace.path().join("config/value.txt")).unwrap(),
            "current-config"
        );
        assert_eq!(
            result.error.as_deref(),
            Some(
                tool_text_arg(
                    "tool-filesystem-boundary-error-not-regular",
                    "path",
                    "memory/value.txt"
                )
                .as_str()
            )
        );
        assert!(
            std::fs::symlink_metadata(workspace.path().join("memory/value.txt"))
                .unwrap()
                .file_type()
                .is_fifo()
        );
    }

    #[tokio::test]
    async fn read_only_confirmed_restore_blocks_before_missing_root_access() {
        let tmp = TempDir::new().unwrap();
        let shared_data_root = tmp.path().join("missing-shared-data");
        let agent_workspace = tmp.path().join("missing-agent-workspace");
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::ReadOnly,
            workspace_dir: agent_workspace,
            ..SecurityPolicy::default()
        });
        let tool = BackupTool::new_with_data_root_and_security(
            shared_data_root,
            vec!["config".into()],
            10,
            security,
        );

        let result = tool
            .execute(json!({
                "command": "restore",
                "backup_name": "backup-missing",
                "confirm": true
            }))
            .await
            .unwrap();

        assert!(!result.success);
        let action_blocked = tool_text("tool-backup-error-action-blocked");
        assert_eq!(result.error.as_deref(), Some(action_blocked.as_str()));
    }

    #[tokio::test]
    async fn scoped_policy_shares_action_budget_with_original_policy() {
        let tmp = TempDir::new().unwrap();
        let agent_workspace = tmp.path().join("agent-workspace");
        std::fs::create_dir_all(&agent_workspace).unwrap();
        let sender_a_root = tmp.path().join("sender-a");
        let sender_b_root = tmp.path().join("sender-b");
        let global_root = tmp.path().join("global");
        std::fs::create_dir_all(&sender_a_root).unwrap();
        std::fs::create_dir_all(&sender_b_root).unwrap();
        std::fs::create_dir_all(&global_root).unwrap();
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: agent_workspace,
            max_actions_per_hour: 1,
            ..SecurityPolicy::default()
        });
        let sender_a_tool = BackupTool::new_with_data_root_and_security(
            sender_a_root,
            vec!["config".into()],
            10,
            Arc::clone(&security),
        );
        let sender_b_tool = BackupTool::new_with_data_root_and_security(
            sender_b_root,
            vec!["config".into()],
            10,
            Arc::clone(&security),
        );
        let global_tool = BackupTool::new_with_data_root_and_security(
            global_root,
            vec!["config".into()],
            10,
            Arc::clone(&security),
        );
        zeroclaw_api::TOOL_LOOP_THREAD_ID
            .scope(Some("sender-a".to_string()), async {
                security.enforce_tool_operation(ToolOperation::Act, "test setup")
            })
            .await
            .unwrap();

        let result = zeroclaw_api::TOOL_LOOP_THREAD_ID
            .scope(
                Some("sender-a".to_string()),
                sender_a_tool.execute(json!({"command": "create"})),
            )
            .await
            .unwrap();

        assert!(!result.success);
        let action_blocked = tool_text("tool-backup-error-action-blocked");
        assert_eq!(result.error.as_deref(), Some(action_blocked.as_str()));

        let independent = zeroclaw_api::TOOL_LOOP_THREAD_ID
            .scope(
                Some("sender-b".to_string()),
                sender_b_tool.execute(json!({"command": "create"})),
            )
            .await
            .unwrap();
        assert!(
            independent.success,
            "independent sender failed: {independent:?}"
        );

        let global = zeroclaw_api::TOOL_LOOP_THREAD_ID
            .scope(None, global_tool.execute(json!({"command": "create"})))
            .await
            .unwrap();
        assert!(global.success, "global bucket failed: {global:?}");

        let name: serde_json::Value = serde_json::from_str(&independent.output).unwrap();
        let name = name["backup"].as_str().unwrap();
        for command in ["create", "restore"] {
            let denied = zeroclaw_api::TOOL_LOOP_THREAD_ID
                .scope(
                    Some("sender-b".into()),
                    sender_b_tool
                        .execute(json!({"command": command, "backup_name": name, "confirm": true})),
                )
                .await
                .unwrap();
            assert!(!denied.success);
            assert_eq!(denied.error.as_deref(), Some(action_blocked.as_str()));
        }
        for command in ["list", "verify", "restore"] {
            let read = zeroclaw_api::TOOL_LOOP_THREAD_ID
                .scope(
                    Some("sender-b".into()),
                    sender_b_tool.execute(json!({"command": command, "backup_name": name})),
                )
                .await
                .unwrap();
            assert!(read.success, "read-only {command} was blocked: {read:?}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn create_refuses_symlinked_include_directory() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "secret").unwrap();
        symlink(outside.path(), tmp.path().join("config")).unwrap();

        let tool = make_tool(&tmp);
        let result = tool.execute(json!({"command": "create"})).await.unwrap();

        assert!(!result.success);
        assert!(result.error.as_deref().unwrap_or("").contains("symlink"));
        let backups = tmp.path().join("backups");
        assert!(
            !backups.exists(),
            "source validation must precede backup directory creation"
        );
        assert!(
            !walkdir_contains(&backups, "secret.txt"),
            "backup traversal must not follow workspace symlinks"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rotation_does_not_follow_symlinked_backup_directory() {
        use std::os::unix::fs::symlink;

        let workspace = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        std::fs::write(outside.path().join("keep.txt"), "keep").unwrap();
        let backups = workspace.path().join("backups");
        std::fs::create_dir_all(&backups).unwrap();
        symlink(outside.path(), backups.join("backup-00000000T000000Z")).unwrap();

        let tool = make_tool_at_with_max_keep(workspace.path(), AutonomyLevel::Supervised, 1);
        let result = tool.execute(json!({"command": "create"})).await.unwrap();

        assert!(result.success);
        assert!(outside.path().join("keep.txt").exists());
        assert!(backups.join("backup-00000000T000000Z").is_symlink());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn restore_rejects_destination_symlink_before_any_write() {
        use std::os::unix::fs::symlink;

        let workspace = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        for directory in ["config", "memory"] {
            std::fs::create_dir_all(workspace.path().join(directory)).unwrap();
            std::fs::write(workspace.path().join(directory).join("value.txt"), "backup").unwrap();
        }
        let tool = make_tool(&workspace);
        let created = tool.execute(json!({"command": "create"})).await.unwrap();
        let created: serde_json::Value = serde_json::from_str(&created.output).unwrap();
        let backup_name = created["backup"].as_str().unwrap();

        std::fs::write(workspace.path().join("memory/value.txt"), "current").unwrap();
        std::fs::remove_dir_all(workspace.path().join("config")).unwrap();
        symlink(outside.path(), workspace.path().join("config")).unwrap();

        let result = tool
            .execute(json!({
                "command": "restore",
                "backup_name": backup_name,
                "confirm": true
            }))
            .await
            .unwrap();

        assert!(!result.success);
        let destination = workspace.path().canonicalize().unwrap().join("config");
        let write_blocked = tool_text_arg(
            "tool-backup-error-write-blocked",
            "path",
            &destination.display().to_string(),
        );
        assert_eq!(result.error.as_deref(), Some(write_blocked.as_str()));
        assert_eq!(
            std::fs::read_to_string(workspace.path().join("memory/value.txt")).unwrap(),
            "current"
        );
        assert!(!outside.path().join("value.txt").exists());
    }

    #[tokio::test]
    async fn restore_rejects_present_file_destination_before_other_root_writes() {
        let workspace = TempDir::new().unwrap();
        for directory in ["config", "memory"] {
            std::fs::create_dir_all(workspace.path().join(directory)).unwrap();
            std::fs::write(workspace.path().join(directory).join("value.txt"), "backup").unwrap();
        }
        let tool = make_tool(&workspace);
        let created = tool.execute(json!({"command": "create"})).await.unwrap();
        let created: serde_json::Value = serde_json::from_str(&created.output).unwrap();
        let backup_name = created["backup"].as_str().unwrap();

        std::fs::remove_dir_all(workspace.path().join("memory")).unwrap();
        std::fs::write(workspace.path().join("memory"), "current").unwrap();
        std::fs::write(workspace.path().join("config/value.txt"), "current").unwrap();

        let result = tool
            .execute(json!({
                "command": "restore",
                "backup_name": backup_name,
                "confirm": true
            }))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(result.error.is_some());
        assert_eq!(
            std::fs::read_to_string(workspace.path().join("memory")).unwrap(),
            "current"
        );
        assert_eq!(
            std::fs::read_to_string(workspace.path().join("config/value.txt")).unwrap(),
            "current"
        );
    }

    #[tokio::test]
    async fn backup_create_rejects_denied_descendant_before_output_creation() {
        let root = TempDir::new().unwrap();
        let data = root.path().join("data");
        let denied = data.join("config/private");
        std::fs::create_dir_all(&denied).unwrap();
        std::fs::write(denied.join("value.txt"), "private fixture").unwrap();
        let security = Arc::new(SecurityPolicy {
            workspace_dir: root.path().join("agent-workspace"),
            forbidden_paths: vec![denied.display().to_string()],
            ..SecurityPolicy::default()
        });
        let tool = BackupTool::new_with_data_root_and_security(
            data.clone(),
            vec!["config".into()],
            10,
            security,
        );

        let result = tool.execute(json!({"command": "create"})).await.unwrap();
        assert!(!result.success);
        assert!(result.error.is_some());
        assert!(!data.join("backups").exists());
        assert_eq!(
            std::fs::read_to_string(denied.join("value.txt")).unwrap(),
            "private fixture"
        );
    }

    #[tokio::test]
    async fn create_preflights_denied_output_parent_despite_allowed_leaf() {
        // The public command chooses a second-resolution archive name. Retry only
        // if the clock crosses that boundary while the fixture is being used.
        for _ in 0..3 {
            let root = TempDir::new().unwrap();
            let data = root.path().canonicalize().unwrap();
            std::fs::create_dir_all(data.join("config/public")).unwrap();
            std::fs::write(data.join("config/public/value.txt"), "fixture").unwrap();
            let timestamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
            let output_parent = data.join(format!("backups/backup-{timestamp}/config"));
            let allowed_leaf = output_parent.join("public");
            let security = Arc::new(SecurityPolicy {
                workspace_dir: data.clone(),
                forbidden_paths: vec![output_parent.display().to_string()],
                allowed_roots: vec![allowed_leaf.clone()],
                ..SecurityPolicy::default()
            });
            assert!(!security.is_resolved_path_allowed(&output_parent));
            assert!(security.is_resolved_path_allowed(&allowed_leaf));
            let tool = BackupTool::new_with_security(vec!["config/public".into()], 10, security);
            let result = tool.execute(json!({"command": "create"})).await.unwrap();
            if chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string() != timestamp {
                continue;
            }
            assert!(!result.success);
            assert_eq!(
                result.error,
                Some(tool_text_arg(
                    "tool-backup-error-write-blocked",
                    "path",
                    &output_parent.display().to_string()
                ))
            );
            assert!(!data.join("backups").exists());
            return;
        }
        panic!("could not observe backup creation within one timestamp interval");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn rotation_preserves_non_utf8_descendant_identity() {
        use std::os::unix::ffi::OsStringExt;

        let root = TempDir::new().unwrap();
        let old = root.path().join("backups/backup-00000000T000000Z");
        let child = old.join(std::ffi::OsString::from_vec(b"private-\xff".to_vec()));
        std::fs::create_dir_all(&child).unwrap();
        std::fs::write(child.join("value.txt"), "fixture").unwrap();
        let tool = make_tool_at_with_max_keep(root.path(), AutonomyLevel::Supervised, 1);
        let result = tool.execute(json!({"command": "create"})).await.unwrap();
        assert!(result.success, "rotation failed: {result:?}");
        assert!(!old.exists());
    }

    #[tokio::test]
    async fn backup_read_commands_enforce_archive_descendant_policy() {
        let root = TempDir::new().unwrap();
        std::fs::create_dir_all(root.path().join("config/private")).unwrap();
        std::fs::write(
            root.path().join("config/private/value.txt"),
            "archive value",
        )
        .unwrap();
        let tool = make_tool(&root);
        let created = tool.execute(json!({"command": "create"})).await.unwrap();
        assert!(created.success);
        let created: serde_json::Value = serde_json::from_str(&created.output).unwrap();
        let name = created["backup"].as_str().unwrap();
        let archive = root.path().join("backups").join(name);
        for (denied, commands) in [
            (archive.join("config/private"), vec!["verify", "restore"]),
            (archive.join("manifest.json"), vec!["list", "verify"]),
        ] {
            let security = Arc::new(SecurityPolicy {
                workspace_dir: root.path().to_path_buf(),
                forbidden_paths: vec![denied.display().to_string()],
                ..SecurityPolicy::default()
            });
            let restricted = BackupTool::new_with_security(vec!["config".into()], 10, security);
            for command in commands {
                let result = restricted
                    .execute(json!({"command": command, "backup_name": name}))
                    .await
                    .unwrap();
                assert!(
                    !result.success,
                    "command {command} read a denied archive path"
                );
                assert!(result.error.is_some());
            }
        }
    }

    #[tokio::test]
    async fn restore_preflights_descendant_write_and_runtime_config_denials() {
        for protect_runtime_config in [false, true] {
            let root = TempDir::new().unwrap();
            std::fs::create_dir_all(root.path().join("config")).unwrap();
            std::fs::create_dir_all(root.path().join("memory/private")).unwrap();
            let earlier = root.path().join("config/value.txt");
            let denied = root.path().join("memory/private/config.toml");
            std::fs::write(&earlier, "archive value").unwrap();
            std::fs::write(&denied, "archive value").unwrap();
            let created = make_tool(&root)
                .execute(json!({"command": "create"}))
                .await
                .unwrap();
            assert!(created.success);
            let created: serde_json::Value = serde_json::from_str(&created.output).unwrap();
            let name = created["backup"].as_str().unwrap();
            std::fs::write(&earlier, "live value").unwrap();
            std::fs::write(&denied, "live value").unwrap();
            let security = Arc::new(SecurityPolicy {
                workspace_dir: root.path().to_path_buf(),
                config_path: protect_runtime_config.then(|| denied.clone()),
                forbidden_paths: if protect_runtime_config {
                    vec![]
                } else {
                    vec![denied.parent().unwrap().display().to_string()]
                },
                ..SecurityPolicy::default()
            });
            let restricted =
                BackupTool::new_with_security(vec!["config".into(), "memory".into()], 10, security);
            let result = restricted
                .execute(json!({"command": "restore", "backup_name": name, "confirm": true}))
                .await
                .unwrap();
            assert!(!result.success);
            assert!(result.error.is_some());
            assert_eq!(std::fs::read_to_string(&earlier).unwrap(), "live value");
            assert_eq!(std::fs::read_to_string(&denied).unwrap(), "live value");
        }
    }

    #[tokio::test]
    async fn archive_writes_skip_guardrails_but_live_restore_keeps_them() {
        // `config.toml` is a built-in write guardrail. Archiving a copy into
        // the tool's own backups store must work; restoring it over the live
        // workspace copy must still be refused.
        let root = TempDir::new().unwrap();
        std::fs::create_dir_all(root.path().join("config")).unwrap();
        let live = root.path().join("config/config.toml");
        std::fs::write(&live, "archived").unwrap();
        let profile = zeroclaw_config::schema::RiskProfileConfig::default();
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            ..SecurityPolicy::from_risk_profile(&profile, root.path())
        });
        let tool = BackupTool::new_with_security(vec!["config".into()], 10, security);

        let created = tool.execute(json!({"command": "create"})).await.unwrap();
        assert!(
            created.success,
            "archiving a guardrailed file name must succeed: {:?}",
            created.error
        );
        let created: serde_json::Value = serde_json::from_str(&created.output).unwrap();
        let name = created["backup"].as_str().unwrap();
        assert!(
            root.path()
                .join("backups")
                .join(name)
                .join("config/config.toml")
                .exists()
        );

        std::fs::write(&live, "live").unwrap();
        let restored = tool
            .execute(json!({"command": "restore", "backup_name": name, "confirm": true}))
            .await
            .unwrap();
        assert!(
            !restored.success,
            "restoring over a guardrailed live file must stay refused"
        );
        assert_eq!(std::fs::read_to_string(&live).unwrap(), "live");
    }

    #[tokio::test]
    async fn restore_rejects_case_alias_of_output_before_writes() {
        let root = TempDir::new().unwrap();
        let archive = root.path().join("backups/backup-fixture");
        std::fs::create_dir_all(archive.join("Backups")).unwrap();
        std::fs::write(archive.join("Backups/value.txt"), "fixture").unwrap();
        let result = make_tool(&root)
            .execute(
                json!({"command": "restore", "backup_name": "backup-fixture", "confirm": true}),
            )
            .await
            .unwrap();
        assert!(!result.success);
        assert_eq!(
            result.error,
            Some(tool_text_arg(
                "tool-backup-error-source-overlap",
                "path",
                "Backups"
            ))
        );
        assert!(!root.path().join("backups/value.txt").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn restore_replaces_hard_link_without_mutating_external_inode() {
        let workspace = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        std::fs::create_dir_all(workspace.path().join("config")).unwrap();
        let workspace_value = workspace.path().join("config/value.txt");
        std::fs::write(&workspace_value, "backup").unwrap();
        let tool = make_tool(&workspace);
        let created = tool.execute(json!({"command": "create"})).await.unwrap();
        let created: serde_json::Value = serde_json::from_str(&created.output).unwrap();
        let backup_name = created["backup"].as_str().unwrap();

        let outside_value = outside.path().join("outside.txt");
        std::fs::write(&outside_value, "outside").unwrap();
        std::fs::remove_file(&workspace_value).unwrap();
        std::fs::hard_link(&outside_value, &workspace_value).unwrap();

        let restored = tool
            .execute(json!({
                "command": "restore",
                "backup_name": backup_name,
                "confirm": true
            }))
            .await
            .unwrap();

        assert!(restored.success, "error: {:?}", restored.error);
        assert_eq!(std::fs::read_to_string(outside_value).unwrap(), "outside");
        assert_eq!(std::fs::read_to_string(workspace_value).unwrap(), "backup");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn backup_and_restore_preserve_private_file_mode() {
        use std::os::unix::fs::PermissionsExt;

        let workspace = TempDir::new().unwrap();
        let config = workspace.path().join("config");
        std::fs::create_dir_all(&config).unwrap();
        let secret = config.join("secret.txt");
        std::fs::write(&secret, "secret").unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        let tool = make_tool(&workspace);

        let created = tool.execute(json!({"command": "create"})).await.unwrap();
        let created: serde_json::Value = serde_json::from_str(&created.output).unwrap();
        let backup_name = created["backup"].as_str().unwrap();
        let backup_secret = workspace
            .path()
            .join("backups")
            .join(backup_name)
            .join("config/secret.txt");
        assert_eq!(
            std::fs::metadata(&backup_secret)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o644)).unwrap();
        let restored = tool
            .execute(json!({
                "command": "restore",
                "backup_name": backup_name,
                "confirm": true
            }))
            .await
            .unwrap();

        assert!(restored.success, "error: {:?}", restored.error);
        assert_eq!(
            std::fs::metadata(secret).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[tokio::test]
    async fn restore_requires_confirmation() {
        let tmp = TempDir::new().unwrap();
        let cfg_dir = tmp.path().join("config");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(cfg_dir.join("a.toml"), "v1").unwrap();

        let tool = make_tool(&tmp);
        let res = tool.execute(json!({"command": "create"})).await.unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&res.output).unwrap();
        let name = parsed["backup"].as_str().unwrap();

        // Without confirm: dry-run.
        let read_only = make_tool_with_autonomy(&tmp, AutonomyLevel::ReadOnly);
        let res = read_only
            .execute(json!({"command": "restore", "backup_name": name}))
            .await
            .unwrap();
        assert!(res.success);
        let v: serde_json::Value = serde_json::from_str(&res.output).unwrap();
        assert_eq!(v["dry_run"], true);

        // With confirm: actual restore.
        let res = tool
            .execute(json!({"command": "restore", "backup_name": name, "confirm": true}))
            .await
            .unwrap();
        assert!(res.success);
        let v: serde_json::Value = serde_json::from_str(&res.output).unwrap();
        assert!(v.get("restored").is_some());
    }

    #[tokio::test]
    async fn list_backups_sorted_newest_first() {
        let tmp = TempDir::new().unwrap();
        let cfg_dir = tmp.path().join("config");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(cfg_dir.join("a.toml"), "v1").unwrap();

        let tool = make_tool(&tmp);
        tool.execute(json!({"command": "create"})).await.unwrap();
        // Delay to ensure different second-resolution timestamps.
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        tool.execute(json!({"command": "create"})).await.unwrap();

        let res = tool.execute(json!({"command": "list"})).await.unwrap();
        assert!(res.success);
        let items: Vec<serde_json::Value> = serde_json::from_str(&res.output).unwrap();
        assert_eq!(items.len(), 2);
        // Newest first by name (ISO8601 names sort lexicographically).
        assert!(items[0]["name"].as_str().unwrap() >= items[1]["name"].as_str().unwrap());
    }

    const DB: &str = "memory/notes.db";

    fn open_live_db(workspace: &Path) -> rusqlite::Connection {
        std::fs::create_dir_all(workspace.join("memory")).unwrap();
        let db = rusqlite::Connection::open(workspace.join(DB)).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode = WAL; CREATE TABLE IF NOT EXISTS notes (body TEXT);",
        )
        .unwrap();
        db
    }

    fn add_note(db: &rusqlite::Connection, body: &str) {
        db.execute("INSERT INTO notes VALUES (?1)", [body]).unwrap();
    }

    fn notes(db: &rusqlite::Connection) -> Vec<String> {
        db.prepare("SELECT body FROM notes ORDER BY rowid")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    async fn run(tool: &BackupTool, args: serde_json::Value) -> ToolResult {
        tool.execute(args).await.unwrap()
    }

    async fn create(tool: &BackupTool) -> String {
        let created = run(tool, json!({"command": "create"})).await;
        assert!(created.success, "{:?}", created.error);
        let created: serde_json::Value = serde_json::from_str(&created.output).unwrap();
        created["backup"].as_str().unwrap().to_owned()
    }

    async fn restore(tool: &BackupTool, name: &str) -> ToolResult {
        run(
            tool,
            json!({"command": "restore", "backup_name": name, "confirm": true}),
        )
        .await
    }

    fn file_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn create_snapshots_a_database_with_its_wal_into_one_file() {
        let tmp = TempDir::new().unwrap();
        let live = open_live_db(tmp.path());
        add_note(&live, "only in the WAL");
        let tool = make_tool(&tmp);

        let name = create(&tool).await;

        let archived = tmp.path().join("backups").join(&name);
        assert_eq!(file_names(&archived.join("memory")), ["notes.db"]);
        let copy = rusqlite::Connection::open(archived.join(DB)).unwrap();
        assert_eq!(notes(&copy), ["only in the WAL"]);
        drop(copy);
        let verified = run(&tool, json!({"command": "verify", "backup_name": name})).await;
        assert!(verified.success, "{:?}", verified.error);
    }

    #[tokio::test]
    async fn restore_reaches_open_connections_and_keeps_later_writes() {
        let tmp = TempDir::new().unwrap();
        let live = open_live_db(tmp.path());
        add_note(&live, "before backup");
        let tool = make_tool(&tmp);
        let name = create(&tool).await;
        add_note(&live, "after backup");

        let restored = restore(&tool, &name).await;

        assert!(restored.success, "{:?}", restored.error);
        assert_eq!(notes(&live), ["before backup"]);
        add_note(&live, "after restore");
        drop(live);
        assert_eq!(
            notes(&open_live_db(tmp.path())),
            ["before backup", "after restore"]
        );
    }

    #[tokio::test]
    async fn restore_does_not_mix_with_a_newer_wal() {
        let tmp = TempDir::new().unwrap();
        let live = open_live_db(tmp.path());
        add_note(&live, "before backup");
        drop(live);
        let tool = make_tool(&tmp);
        let name = create(&tool).await;
        let live = open_live_db(tmp.path());
        // Enough pages for checkpoints, so that the WAL alone is not complete.
        for _ in 0..3000 {
            add_note(&live, &"x".repeat(2000));
        }

        let restored = restore(&tool, &name).await;

        assert!(restored.success, "{:?}", restored.error);
        // The files as a crash at this moment would leave them.
        let crashed = TempDir::new().unwrap();
        std::fs::create_dir(crashed.path().join("memory")).unwrap();
        for file in [DB.to_owned(), format!("{DB}-wal")] {
            std::fs::copy(tmp.path().join(&file), crashed.path().join(&file)).unwrap();
        }
        let reopened = open_live_db(crashed.path());
        let check: String = reopened
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap();
        assert_eq!(check, "ok");
        assert_eq!(notes(&reopened), ["before backup"]);
    }

    #[tokio::test]
    async fn restore_reads_an_archive_made_of_copied_database_files() {
        let tmp = TempDir::new().unwrap();
        let live = open_live_db(tmp.path());
        add_note(&live, "in the copied WAL");
        let archived = tmp.path().join("backups/backup-old/memory");
        std::fs::create_dir_all(&archived).unwrap();
        let files = ["notes.db", "notes.db-shm", "notes.db-wal"];
        for file in files {
            std::fs::copy(tmp.path().join("memory").join(file), archived.join(file)).unwrap();
        }
        let content = || files.map(|file| std::fs::read(archived.join(file)).unwrap());
        let before = content();
        add_note(&live, "later");

        let restored = restore(&make_tool(&tmp), "backup-old").await;

        assert!(restored.success, "{:?}", restored.error);
        assert_eq!(notes(&live), ["in the copied WAL"]);
        assert!(before == content(), "the archive must stay unchanged");
        assert_eq!(file_names(&archived), files);
    }

    #[tokio::test]
    async fn restore_refuses_a_damaged_database_before_any_write() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("config")).unwrap();
        std::fs::write(tmp.path().join("config/a.toml"), "old").unwrap();
        let live = open_live_db(tmp.path());
        for _ in 0..50 {
            add_note(&live, &"x".repeat(2000));
        }
        let tool = make_tool(&tmp);
        let name = create(&tool).await;
        let archived = tmp.path().join("backups").join(&name).join(DB);
        let mut bytes = std::fs::read(&archived).unwrap();
        bytes[4096..12288].fill(0xAA);
        std::fs::write(&archived, bytes).unwrap();
        std::fs::write(tmp.path().join("config/a.toml"), "current").unwrap();
        add_note(&live, "current");

        let restored = restore(&tool, &name).await;

        assert!(!restored.success);
        assert!(restored.error.unwrap().contains("damaged database"));
        assert_eq!(notes(&live).len(), 51);
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("config/a.toml")).unwrap(),
            "current"
        );
    }

    #[tokio::test]
    async fn restore_replaces_a_live_file_that_is_not_a_database() {
        let tmp = TempDir::new().unwrap();
        let live = open_live_db(tmp.path());
        add_note(&live, "before backup");
        drop(live);
        let tool = make_tool(&tmp);
        let name = create(&tool).await;
        std::fs::write(tmp.path().join(DB), "not a database ".repeat(50)).unwrap();

        let restored = restore(&tool, &name).await;

        assert!(restored.success, "{:?}", restored.error);
        assert_eq!(notes(&open_live_db(tmp.path())), ["before backup"]);
    }

    #[tokio::test]
    async fn restore_leaves_a_locked_database_unchanged() {
        let tmp = TempDir::new().unwrap();
        let live = open_live_db(tmp.path());
        add_note(&live, "before backup");
        let tool = make_tool(&tmp);
        let name = create(&tool).await;
        live.execute_batch("BEGIN IMMEDIATE; INSERT INTO notes VALUES ('uncommitted');")
            .unwrap();

        let restored = restore(&tool, &name).await;

        assert!(!restored.success);
        assert!(restored.error.unwrap().contains("locked"));
        live.execute_batch("COMMIT").unwrap();
        assert_eq!(notes(&live), ["before backup", "uncommitted"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn database_copies_keep_private_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let live = open_live_db(tmp.path());
        add_note(&live, "private");
        drop(live);
        let database = tmp.path().join(DB);
        std::fs::set_permissions(&database, std::fs::Permissions::from_mode(0o600)).unwrap();
        let tool = make_tool(&tmp);
        let name = create(&tool).await;
        std::fs::remove_file(&database).unwrap();

        assert!(restore(&tool, &name).await.success);

        for path in [tmp.path().join("backups").join(&name).join(DB), database] {
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn restore_never_leaves_a_database_more_open_than_its_archive() {
        use std::os::unix::fs::PermissionsExt;
        for (archived, before, after) in [
            (0o600, 0o644, 0o600),
            (0o644, 0o600, 0o600),
            (0o644, 0o644, 0o644),
        ] {
            let tmp = TempDir::new().unwrap();
            let live = open_live_db(tmp.path());
            add_note(&live, "private");
            let files = [DB.to_string(), format!("{DB}-wal")].map(|file| tmp.path().join(file));
            let set_mode = |mode| {
                for file in &files {
                    std::fs::set_permissions(file, std::fs::Permissions::from_mode(mode)).unwrap();
                }
            };
            set_mode(archived);
            let tool = make_tool(&tmp);
            let name = create(&tool).await;
            set_mode(before);

            let restored = restore(&tool, &name).await;

            assert!(restored.success, "{:?}", restored.error);
            for file in &files {
                let mode = std::fs::metadata(file).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, after, "{}", file.display());
            }
            add_note(&live, "after restore");
            assert_eq!(notes(&live).len(), 2);
        }
    }

    #[tokio::test]
    async fn restore_refuses_a_hard_linked_wal() {
        let tmp = TempDir::new().unwrap();
        let live = open_live_db(tmp.path());
        std::fs::create_dir_all(tmp.path().join("config")).unwrap();
        std::fs::write(tmp.path().join("config/settings.toml"), "archived").unwrap();
        let tool = make_tool(&tmp);
        let name = create(&tool).await;
        add_note(&live, "after backup");
        let wal = tmp.path().join(format!("{DB}-wal"));
        std::fs::hard_link(wal, tmp.path().join("linked")).unwrap();

        let config = tmp.path().join("config/settings.toml");
        std::fs::write(&config, "changed").unwrap();

        assert!(!restore(&tool, &name).await.success);

        assert_eq!(notes(&live).len(), 1);
        assert_eq!(std::fs::read_to_string(config).unwrap(), "changed");
    }

    /// Restore `DB` from the archive without the checks that come before it.
    async fn restore_directly(
        tmp: &TempDir,
        name: &str,
        checkpoint: &dyn Fn() -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let root = tmp.path().canonicalize().unwrap();
        let (folder, file) = DB.split_once('/').unwrap();
        let live_path = root.join(folder);
        let archive_path = root.join("backups").join(name).join(folder);
        let open = |path: &Path| {
            cap_std::fs::Dir::open_ambient_dir(path, cap_std::ambient_authority()).unwrap()
        };
        let archive = open(&archive_path);
        let permissions = archive.metadata(file).unwrap().permissions();
        sqlite::restore(
            &archive,
            &archive_path,
            std::ffi::OsStr::new(file),
            &open(&live_path),
            &live_path,
            permissions,
            checkpoint,
        )
    }

    #[tokio::test]
    async fn restore_finishes_a_repair_that_is_cancelled() {
        let tmp = TempDir::new().unwrap();
        let live = open_live_db(tmp.path());
        for _ in 0..50 {
            add_note(&live, &"x".repeat(2000));
        }
        let name = create(&make_tool(&tmp)).await;
        drop(live);
        std::fs::File::options()
            .write(true)
            .open(tmp.path().join(DB))
            .unwrap()
            .set_len(5000)
            .unwrap();
        let checks = std::cell::Cell::new(0);
        let cancelled_after_the_first = || {
            checks.set(checks.get() + 1);
            anyhow::ensure!(checks.get() == 1, "cancelled");
            Ok(())
        };

        restore_directly(&tmp, &name, &cancelled_after_the_first)
            .await
            .unwrap();

        assert_eq!(notes(&open_live_db(tmp.path())).len(), 50);
    }

    #[tokio::test]
    async fn restore_checks_for_a_hard_link_again_before_it_writes() {
        let tmp = TempDir::new().unwrap();
        let live = open_live_db(tmp.path());
        let name = create(&make_tool(&tmp)).await;
        add_note(&live, "after backup");
        std::fs::hard_link(tmp.path().join(DB), tmp.path().join("linked")).unwrap();

        assert!(restore_directly(&tmp, &name, &|| Ok(())).await.is_err());

        assert_eq!(notes(&live).len(), 1);
    }

    #[tokio::test]
    async fn a_database_named_like_a_sidecar_is_copied_through_sqlite() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("memory")).unwrap();
        let path = tmp.path().join("memory/notes-journal");
        let live = rusqlite::Connection::open(&path).unwrap();
        live.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))
            .unwrap();
        live.execute_batch("CREATE TABLE notes (body TEXT)")
            .unwrap();
        add_note(&live, "before backup");
        let tool = make_tool(&tmp);
        let name = create(&tool).await;

        let restored = restore(&tool, &name).await;

        assert!(restored.success, "{:?}", restored.error);
        add_note(&live, "after restore");
        drop(live);
        assert_eq!(notes(&rusqlite::Connection::open(&path).unwrap()).len(), 2);
    }

    #[tokio::test]
    async fn create_accepts_overlapping_directories() {
        let tmp = TempDir::new().unwrap();
        let projects = tmp.path().join("memory/projects");
        std::fs::create_dir_all(&projects).unwrap();
        let live = rusqlite::Connection::open(projects.join("notes.db")).unwrap();
        live.execute_batch("CREATE TABLE notes (body TEXT)")
            .unwrap();
        add_note(&live, "kept");
        let security = Arc::new(SecurityPolicy {
            workspace_dir: tmp.path().to_path_buf(),
            ..SecurityPolicy::default()
        });
        let folders = vec!["memory".into(), "memory/projects".into()];
        let tool = BackupTool::new_with_security(folders, 10, security);

        let name = create(&tool).await;

        let archived = tmp.path().join("backups").join(name);
        let copy = rusqlite::Connection::open(archived.join("memory/projects/notes.db")).unwrap();
        assert_eq!(notes(&copy), ["kept"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn restore_handles_read_only_databases() {
        use std::os::unix::fs::PermissionsExt;
        for (archived, live_mode, after) in [
            (0o600, Some(0o400), 0o600),
            (0o400, Some(0o600), 0o400),
            (0o400, None, 0o400),
        ] {
            let tmp = TempDir::new().unwrap();
            let path = tmp.path().join(DB);
            let set_mode = |mode| {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            };
            let live = open_live_db(tmp.path());
            add_note(&live, "kept");
            drop(live);
            set_mode(archived);
            let tool = make_tool(&tmp);
            let name = create(&tool).await;
            match live_mode {
                Some(mode) => set_mode(mode),
                None => std::fs::remove_file(&path).unwrap(),
            }

            let restored = restore(&tool, &name).await;

            assert!(restored.success, "{:?}", restored.error);
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, after);
            set_mode(0o600);
            assert_eq!(notes(&open_live_db(tmp.path())), ["kept"]);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_restore_leaves_a_read_only_database_read_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join(DB);
        let live = open_live_db(tmp.path());
        let tool = make_tool(&tmp);
        let name = create(&tool).await;
        live.execute_batch("BEGIN IMMEDIATE").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();

        let refused = restore(&tool, &name).await;

        assert!(refused.error.unwrap().contains("locked"));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o400);
    }

    #[tokio::test]
    async fn restore_changes_the_page_size_only_without_other_connections() {
        let tmp = TempDir::new().unwrap();
        let live = open_live_db(tmp.path());
        add_note(&live, "kept");
        let tool = make_tool(&tmp);
        let name = create(&tool).await;
        live.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA page_size=1024; VACUUM;")
            .unwrap();
        live.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        add_note(&live, "after backup");

        let refused = restore(&tool, &name).await;
        assert!(refused.error.unwrap().contains("locked"));
        assert_eq!(notes(&live).len(), 2);
        drop(live);

        let restored = restore(&tool, &name).await;
        assert!(restored.success, "{:?}", restored.error);
        assert_eq!(notes(&open_live_db(tmp.path())), ["kept"]);
    }

    #[tokio::test]
    async fn a_database_named_like_a_sidecar_of_an_ordinary_file_is_copied_through_sqlite() {
        let long_text = "plain text ".repeat(100);
        for suffix in ["-wal", "-shm", "-journal"] {
            for text in ["short", long_text.as_str()] {
                let tmp = TempDir::new().unwrap();
                let memory = tmp.path().join("memory");
                std::fs::create_dir_all(&memory).unwrap();
                let ordinary = memory.join("notes");
                std::fs::write(&ordinary, text).unwrap();
                let path = memory.join(format!("notes{suffix}"));
                let live = rusqlite::Connection::open(&path).unwrap();
                live.execute_batch("PRAGMA journal_mode = WAL; CREATE TABLE notes (body TEXT);")
                    .unwrap();
                add_note(&live, "before backup");
                let tool = make_tool(&tmp);
                let name = create(&tool).await;
                let archived = tmp.path().join("backups").join(&name).join("memory");
                assert_eq!(
                    file_names(&archived),
                    ["notes".to_owned(), format!("notes{suffix}")]
                );
                add_note(&live, "after backup");
                std::fs::write(&ordinary, "changed").unwrap();

                let restored = restore(&tool, &name).await;

                assert!(restored.success, "{suffix}: {:?}", restored.error);
                assert_eq!(std::fs::read_to_string(&ordinary).unwrap(), text);
                assert_eq!(notes(&live), ["before backup"]);
                add_note(&live, "after restore");
                drop(live);
                let reopened = rusqlite::Connection::open(&path).unwrap();
                assert_eq!(notes(&reopened), ["before backup", "after restore"]);
            }
        }
    }

    #[tokio::test]
    async fn create_refuses_an_open_database_with_an_ordinary_journal_neighbour() {
        let tmp = TempDir::new().unwrap();
        let live = open_live_db(tmp.path());
        add_note(&live, "only in the WAL");
        let ordinary = tmp.path().join(format!("{DB}-journal"));
        std::fs::write(&ordinary, "ordinary").unwrap();
        let tool = make_tool(&tmp);

        let refused = run(&tool, json!({"command": "create"})).await;

        assert!(refused.error.unwrap().contains("Move it first"));
        assert_eq!(std::fs::read_to_string(&ordinary).unwrap(), "ordinary");
        std::fs::rename(&ordinary, tmp.path().join("memory/moved")).unwrap();
        // Windows keeps the directory of the refused backup, which can have the
        // name of the next one.
        std::fs::remove_dir_all(tmp.path().join("backups")).unwrap();
        let name = create(&tool).await;
        let archived = tmp.path().join("backups").join(&name);
        assert_eq!(file_names(&archived.join("memory")), ["moved", "notes.db"]);
        let copy = rusqlite::Connection::open(archived.join(DB)).unwrap();
        assert_eq!(notes(&copy), ["only in the WAL"]);
    }

    #[tokio::test]
    async fn an_ordinary_file_with_the_shared_memory_name_of_a_wal_database_is_not_overwritten() {
        for is_database in [true, false] {
            let tmp = TempDir::new().unwrap();
            add_note(&open_live_db(tmp.path()), "in the backup");
            create_rollback_db(&tmp.path().join("backups/backup-old"));
            let neighbour = tmp.path().join(format!("{DB}-shm"));
            let other = is_database.then(|| {
                let other = rusqlite::Connection::open(&neighbour).unwrap();
                other
                    .execute_batch("CREATE TABLE notes (body TEXT)")
                    .unwrap();
                other
            });
            if other.is_none() {
                std::fs::write(&neighbour, "text").unwrap();
            }
            let content = std::fs::read(&neighbour).unwrap();
            let tool = make_tool(&tmp);

            for refused in [
                restore(&tool, "backup-old").await,
                run(&tool, json!({"command": "create"})).await,
            ] {
                assert!(refused.error.unwrap().contains("Move it first"));
                assert_eq!(std::fs::read(&neighbour).unwrap(), content);
            }

            if let Some(other) = other {
                add_note(&other, "kept");
                drop(other);
                let reopened = rusqlite::Connection::open(&neighbour).unwrap();
                assert_eq!(notes(&reopened), ["kept"]);
            }
        }
    }

    #[tokio::test]
    async fn restore_refuses_to_lose_a_database_with_a_journal_name() {
        let tmp = TempDir::new().unwrap();
        let live = open_live_db(tmp.path());
        let archived = tmp.path().join("backups/backup-old/memory");
        create_rollback_db(&tmp.path().join("backups/backup-old"));
        std::fs::copy(archived.join("notes.db"), archived.join("notes.db-journal")).unwrap();
        let neighbour = tmp.path().join(format!("{DB}-journal"));
        let other = rusqlite::Connection::open(&neighbour).unwrap();
        other
            .execute_batch("CREATE TABLE notes (body TEXT)")
            .unwrap();

        let refused = restore(&make_tool(&tmp), "backup-old").await;

        assert!(refused.error.unwrap().contains("Move it first"));
        add_note(&other, "kept");
        drop(other);
        let reopened = rusqlite::Connection::open(&neighbour).unwrap();
        assert_eq!(notes(&reopened), ["kept"]);
        assert!(notes(&live).is_empty());
    }

    /// A database in rollback-journal mode, which never uses a `-shm` file.
    fn create_rollback_db(workspace: &Path) {
        std::fs::create_dir_all(workspace.join("memory")).unwrap();
        let db = rusqlite::Connection::open(workspace.join(DB)).unwrap();
        db.execute_batch("CREATE TABLE notes (body TEXT)").unwrap();
        add_note(&db, "in the backup");
    }

    #[tokio::test]
    async fn an_ordinary_file_with_a_shared_memory_name_is_kept() {
        let tmp = TempDir::new().unwrap();
        create_rollback_db(tmp.path());
        let ordinary = tmp.path().join(format!("{DB}-shm"));
        let content = b"ordinary \0\xff file";
        std::fs::write(&ordinary, content).unwrap();
        let tool = make_tool(&tmp);

        let name = create(&tool).await;

        let archived = tmp.path().join("backups").join(&name);
        assert_eq!(
            std::fs::read(archived.join(format!("{DB}-shm"))).unwrap(),
            content
        );
        std::fs::write(&ordinary, "changed").unwrap();
        let restored = restore(&tool, &name).await;
        assert!(restored.success, "{:?}", restored.error);
        assert_eq!(std::fs::read(&ordinary).unwrap(), content);
    }

    #[tokio::test]
    async fn restore_keeps_ordinary_files_with_sidecar_names_from_copied_archives() {
        for live_exists in [true, false] {
            let tmp = TempDir::new().unwrap();
            create_rollback_db(tmp.path());
            let memory = tmp.path().join("memory");
            let archived = tmp.path().join("backups/backup-old/memory");
            std::fs::create_dir_all(&archived).unwrap();
            std::fs::copy(tmp.path().join(DB), archived.join("notes.db")).unwrap();
            let ordinary = ["notes.db-journal", "notes.db-shm", "notes.db-wal"];
            for file in ordinary {
                std::fs::write(archived.join(file), format!("ordinary {file}")).unwrap();
            }
            if !live_exists {
                std::fs::remove_file(tmp.path().join(DB)).unwrap();
            }

            let restored = restore(&make_tool(&tmp), "backup-old").await;

            assert!(restored.success, "{:?}", restored.error);
            for file in ordinary {
                assert_eq!(
                    std::fs::read_to_string(memory.join(file)).unwrap(),
                    format!("ordinary {file}")
                );
                std::fs::remove_file(memory.join(file)).unwrap();
            }
            let live = rusqlite::Connection::open(tmp.path().join(DB)).unwrap();
            assert_eq!(notes(&live), ["in the backup"]);
        }
    }

    #[tokio::test]
    async fn restore_refuses_to_lose_an_ordinary_file_with_a_sidecar_name() {
        for suffix in ["-wal", "-journal"] {
            let tmp = TempDir::new().unwrap();
            create_rollback_db(tmp.path());
            let tool = make_tool(&tmp);
            let name = create(&tool).await;
            std::fs::remove_file(tmp.path().join(DB)).unwrap();
            let ordinary = tmp.path().join(format!("{DB}{suffix}"));
            std::fs::write(&ordinary, "made after the backup").unwrap();

            let refused = restore(&tool, &name).await;

            assert!(refused.error.unwrap().contains("Move it first"));
            assert_eq!(
                std::fs::read_to_string(&ordinary).unwrap(),
                "made after the backup"
            );
            assert!(!tmp.path().join(DB).exists());
        }
    }

    #[tokio::test]
    async fn restore_refuses_an_ordinary_file_over_a_sidecar_in_use() {
        let tmp = TempDir::new().unwrap();
        create_rollback_db(tmp.path());
        let shm = tmp.path().join(format!("{DB}-shm"));
        std::fs::write(&shm, "ordinary").unwrap();
        let tool = make_tool(&tmp);
        let name = create(&tool).await;
        std::fs::remove_file(&shm).unwrap();
        let live = open_live_db(tmp.path());
        add_note(&live, "after backup");

        let refused = restore(&tool, &name).await;

        assert!(refused.error.unwrap().contains("live database uses"));
        assert_eq!(notes(&live).len(), 2);
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn a_restore_that_cannot_open_a_read_only_database_leaves_it_read_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        create_rollback_db(tmp.path());
        let name = create(&make_tool(&tmp)).await;
        let path = tmp.path().join(DB);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        // SQLite refuses to open a path that contains a symlink.
        std::fs::rename(tmp.path().join("memory"), tmp.path().join("moved")).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("moved"), tmp.path().join("memory")).unwrap();

        assert!(restore_directly(&tmp, &name, &|| Ok(())).await.is_err());

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o400);
    }

    #[tokio::test]
    async fn restore_respects_a_write_rule_for_a_sidecar() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let live = open_live_db(&root);
        let name = create(&make_tool(&tmp)).await;
        add_note(&live, "after backup");
        let security = Arc::new(SecurityPolicy {
            workspace_dir: root.clone(),
            deny_write: vec![root.join(format!("{DB}-wal"))],
            ..SecurityPolicy::default()
        });
        let tool = BackupTool::new_with_security(vec!["memory".into()], 10, security);

        let refused = restore(&tool, &name).await;

        assert!(!refused.success);
        assert_eq!(notes(&live).len(), 1);
    }

    #[tokio::test]
    async fn restore_repairs_a_damaged_live_database() {
        let truncate_to = |len: u64| {
            move |file: &mut std::fs::File| {
                file.set_len(len).unwrap();
            }
        };
        let overwrite_header = |file: &mut std::fs::File| {
            std::io::Write::write_all(file, &[0xAA; 100]).unwrap();
        };
        let damages: [&dyn Fn(&mut std::fs::File); 4] = [
            &truncate_to(5000),
            &truncate_to(100),
            &truncate_to(0),
            &overwrite_header,
        ];
        // SQLite cannot get past an open connection to repair these.
        let needs_closed_file = 2..;
        for (case, damage) in damages.iter().enumerate() {
            for held_open in [false, true] {
                let tmp = TempDir::new().unwrap();
                let live = open_live_db(tmp.path());
                for _ in 0..50 {
                    add_note(&live, &"x".repeat(2000));
                }
                let tool = make_tool(&tmp);
                let name = create(&tool).await;
                live.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
                    .unwrap();
                let mut live = held_open.then_some(live);
                let mut file = std::fs::File::options()
                    .write(true)
                    .open(tmp.path().join(DB))
                    .unwrap();
                damage(&mut file);
                drop(file);

                let mut restored = restore(&tool, &name).await;
                if held_open && needs_closed_file.contains(&case) {
                    assert!(restored.error.unwrap().contains("locked"));
                    live = None;
                    restored = restore(&tool, &name).await;
                }

                assert!(restored.success, "case {case}: {:?}", restored.error);
                let live = live.unwrap_or_else(|| open_live_db(tmp.path()));
                assert_eq!(notes(&live).len(), 50, "case {case}, open {held_open}");
                add_note(&live, "after restore");
                drop(live);
                let reopened = open_live_db(tmp.path());
                assert_eq!(notes(&reopened).len(), 51, "case {case}, open {held_open}");
            }
        }
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn create_refuses_a_damaged_database() {
        let tmp = TempDir::new().unwrap();
        let live = open_live_db(tmp.path());
        for _ in 0..50 {
            add_note(&live, &"x".repeat(2000));
        }
        drop(live);
        let mut bytes = std::fs::read(tmp.path().join(DB)).unwrap();
        bytes[4096..12288].fill(0xAA);
        std::fs::write(tmp.path().join(DB), bytes).unwrap();

        let created = run(&make_tool(&tmp), json!({"command": "create"})).await;

        assert!(!created.success);
        assert!(created.error.unwrap().contains("no backup was made"));
        assert!(file_names(&tmp.path().join("backups")).is_empty());
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn failed_create_leaves_no_partial_backup() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("memory")).unwrap();
        let live = rusqlite::Connection::open(tmp.path().join(DB)).unwrap();
        live.execute_batch("CREATE TABLE notes (body TEXT); BEGIN EXCLUSIVE;")
            .unwrap();
        let tool = make_tool(&tmp);

        let created = run(&tool, json!({"command": "create"})).await;

        assert!(!created.success);
        assert!(created.error.unwrap().contains("locked"));
        assert!(file_names(&tmp.path().join("backups")).is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn restore_refuses_a_hard_linked_database_before_any_write() {
        let tmp = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let live = open_live_db(tmp.path());
        add_note(&live, "before backup");
        let tool = make_tool(&tmp);
        let name = create(&tool).await;
        add_note(&live, "after backup");
        std::fs::hard_link(tmp.path().join(DB), outside.path().join("linked.db")).unwrap();

        let restored = restore(&tool, &name).await;

        assert!(!restored.success);
        assert!(restored.error.unwrap().contains("hard link"));
        assert_eq!(notes(&live), ["before backup", "after backup"]);
    }

    #[tokio::test]
    async fn restore_refuses_a_database_with_a_damaged_header() {
        let tmp = TempDir::new().unwrap();
        let live = open_live_db(tmp.path());
        add_note(&live, "before backup");
        let tool = make_tool(&tmp);
        let name = create(&tool).await;
        let archived = tmp.path().join("backups").join(&name).join(DB);
        let mut bytes = std::fs::read(&archived).unwrap();
        bytes[..16].fill(0);
        std::fs::write(&archived, bytes).unwrap();
        add_note(&live, "after backup");

        let restored = restore(&tool, &name).await;

        assert!(!restored.success);
        assert!(restored.error.unwrap().contains("damaged database"));
        assert_eq!(notes(&live), ["before backup", "after backup"]);
    }

    #[tokio::test]
    async fn files_that_only_resemble_a_database_are_copied_unchanged() {
        let tmp = TempDir::new().unwrap();
        let memory = tmp.path().join("memory");
        std::fs::create_dir_all(&memory).unwrap();
        let text = "plain text ".repeat(100);
        let files = [
            ("bullet", text.as_str()),
            ("bullet-journal", text.as_str()),
            ("report", text.as_str()),
            ("report-wal", text.as_str()),
            ("empty", ""),
            ("flag", "1"),
        ];
        for (name, content) in files {
            std::fs::write(memory.join(name), content).unwrap();
        }
        let tool = make_tool(&tmp);
        let name = create(&tool).await;
        let archived = tmp.path().join("backups").join(&name).join("memory");
        for (name, content) in files {
            for dir in [&memory, &archived] {
                assert_eq!(std::fs::read_to_string(dir.join(name)).unwrap(), content);
            }
            std::fs::write(memory.join(name), "changed").unwrap();
        }

        let restored = restore(&tool, &name).await;

        assert!(restored.success, "{:?}", restored.error);
        for (name, content) in files {
            assert_eq!(std::fs::read_to_string(memory.join(name)).unwrap(), content);
        }
    }

    #[cfg(unix)]
    fn walkdir_contains(root: &Path, needle: &str) -> bool {
        let Ok(entries) = std::fs::read_dir(root) else {
            return false;
        };
        entries.flatten().any(|entry| {
            entry.file_name() == needle
                || entry.file_type().is_ok_and(|file_type| file_type.is_dir())
                    && walkdir_contains(&entry.path(), needle)
        })
    }
}
