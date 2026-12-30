//! Bind only placeholders from the manifest, never text introduced by a value.

use serde_json::Value;
use std::collections::HashMap;

pub fn validate(
    template: &[String],
    declared: &HashMap<String, String>,
) -> Result<(), &'static str> {
    let (_, args) = parts(template)?;
    for arg in args {
        render(arg, |key| declared.contains_key(key).then_some(""))?;
    }
    Ok(())
}

fn parts(template: &[String]) -> Result<(&str, &[String]), &'static str> {
    let (program, args) = template.split_first().ok_or("missing program")?;
    let path = std::path::Path::new(program);
    if program.trim().is_empty()
        || program.trim() != program
        || program.contains(['\0', '{', '}'])
        || path.file_name().is_none()
        || (!path.is_absolute() && path.file_name() != Some(program.as_ref()))
    {
        return Err("expected a fixed program");
    }
    Ok((program, args))
}

fn render<'a>(
    mut rest: &str,
    value: impl Fn(&str) -> Option<&'a str>,
) -> Result<String, &'static str> {
    if rest.contains('\0') {
        return Err("NUL in template");
    }
    let mut out = String::new();
    while let Some((prefix, after)) = rest.split_once("{{") {
        let (key, suffix) = after.split_once("}}").ok_or("unclosed placeholder")?;
        if prefix.contains("}}") || key.is_empty() || key.contains(['{', '}']) {
            return Err("invalid placeholder");
        }
        out.push_str(prefix);
        out.push_str(value(key).ok_or("unknown placeholder")?);
        rest = suffix;
    }
    if rest.contains("}}") {
        return Err("unexpected closing delimiter");
    }
    out.push_str(rest);
    Ok(out)
}

pub fn bind<'a>(
    template: &'a [String],
    declared: &HashMap<String, String>,
    input: &Value,
) -> Result<(&'a str, Vec<String>), &'static str> {
    let (program, args) = parts(template)?;
    let values = input.as_object().ok_or("expected named arguments")?;
    if values.len() != declared.len()
        || !declared.keys().all(|key| {
            values
                .get(key)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.contains('\0'))
        })
    {
        return Err("expected one string per declared argument");
    }
    let bound = args
        .iter()
        .map(|arg| render(arg, |key| values.get(key).and_then(Value::as_str)))
        .collect::<Result<_, _>>()?;
    Ok((program, bound))
}

/// The runtime translates these categories. Never pass input values, paths or
/// a runtime's raw error chain to the skill caller.
#[derive(Debug)]
pub enum PrepareError {
    Arguments,
    Policy(zeroclaw_config::policy::CommandRefusal),
    Runtime,
    ChangedInvocation,
}

/// Prepare, but never launch, the exact policy-checked invocation. The caller
/// must supply the registered, composed `tool_name` (not a call argument), apply
/// its selected sandbox and supervise the process before execution.
pub fn prepare(
    tool_name: &str,
    template: &[String],
    declared: &HashMap<String, String>,
    input: &Value,
    policy: &zeroclaw_config::policy::SecurityPolicy,
    runtime: &dyn zeroclaw_api::runtime_traits::RuntimeAdapter,
) -> Result<tokio::process::Command, PrepareError> {
    let (program, args) = bind(template, declared, input).map_err(|_| PrepareError::Arguments)?;
    let launcher = policy
        .validate_literal_argv(tool_name, program, &args)
        .map_err(PrepareError::Policy)?;
    if !runtime.supports_literal_argv() {
        return Err(PrepareError::Runtime);
    }
    let cmd = runtime
        .build_literal_command(&launcher, &args, &policy.workspace_dir)
        .map_err(|_| PrepareError::Runtime)?;
    let built = cmd.as_std();
    if built.get_program() != launcher.as_os_str()
        || !built.get_args().eq(args.iter().map(std::ffi::OsStr::new))
        || built.get_current_dir() != Some(policy.workspace_dir.as_path())
    {
        return Err(PrepareError::ChangedInvocation);
    }
    Ok(cmd)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};
    use zeroclaw_config::{platform::NativeRuntime, policy::SecurityPolicy};

    #[test]
    fn prepare_uses_only_the_registered_binding_and_preserves_literal_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = dir.path().join("recorder");
        // Inert metadata fixture. Inspect the command; never launch it.
        fs::write(&recorder, b"").unwrap();
        fs::set_permissions(&recorder, fs::Permissions::from_mode(0o700)).unwrap();
        let mut policy = SecurityPolicy {
            workspace_dir: dir.path().to_owned(),
            allowed_commands: vec![
                "*".into(),
                "recorder".into(),
                recorder.to_str().unwrap().into(),
            ],
            ..SecurityPolicy::default()
        };
        let runtime = NativeRuntime::with_shell("sh".into());
        let build = |policy: &SecurityPolicy, tool: &str, program: &str| {
            prepare(
                tool,
                &[program.into(), "{{text}}".into(), "".into()],
                &HashMap::from([("text".into(), "Text".into())]),
                &serde_json::json!({"text": "two words"}),
                policy,
                &runtime,
            )
        };
        let tool = "sample__record";
        assert!(build(&policy, tool, "recorder").is_err());
        policy.allowed_commands.clear();
        policy
            .skill_executable_grants
            .insert(tool.into(), recorder.clone());
        for program in ["recorder", recorder.to_str().unwrap()] {
            let cmd = build(&policy, tool, program).unwrap();
            let cmd = cmd.as_std();
            assert_eq!(
                cmd.get_program(),
                recorder.canonicalize().unwrap().as_os_str()
            );
            assert!(
                cmd.get_args()
                    .eq(["two words", ""].map(std::ffi::OsStr::new))
            );
            assert_eq!(cmd.get_current_dir(), Some(dir.path()));
        }
        assert!(build(&policy, "sample__Record", "recorder").is_err());
        for wrong in ["other", "./recorder", "/another/recorder"] {
            assert!(build(&policy, tool, wrong).is_err());
        }
        policy
            .skill_executable_grants
            .insert(tool.into(), "recorder".into());
        assert!(build(&policy, tool, "recorder").is_err());
    }
}
