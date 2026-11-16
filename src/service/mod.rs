pub use neuro_runtime::service::*;

use crate::config::Config;
use anyhow::Result;

pub fn handle_command(
    command: &crate::ServiceCommands,
    config: &Config,
    init_system: InitSystem,
) -> Result<()> {
    match command {
        crate::ServiceCommands::RunLaunchdDaemon => {
            anyhow::bail!("internal launchd runner must dispatch before config loading")
        }
        crate::ServiceCommands::RunDesktopDaemon { .. } => {
            anyhow::bail!("internal desktop runner must dispatch before config loading")
        }
        crate::ServiceCommands::RunWindowsDaemon => {
            anyhow::bail!("internal Windows task runner must dispatch before config loading")
        }
        crate::ServiceCommands::RunOpenrcLogWriter { .. } => {
            anyhow::bail!("internal OpenRC logger must dispatch before config loading")
        }
        crate::ServiceCommands::Install { system } => install(config, init_system, *system),
        crate::ServiceCommands::Start => start(config, init_system),
        crate::ServiceCommands::Stop => stop(config, init_system),
        crate::ServiceCommands::Restart => restart(config, init_system),
        crate::ServiceCommands::Status => status(config, init_system),
        crate::ServiceCommands::Uninstall => uninstall(config, init_system),
        crate::ServiceCommands::Logs { lines, follow } => {
            logs(config, init_system, *lines, *follow)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn test_config(tmp: &TempDir) -> Config {
        let config = Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        config
    }

    /// Every `ServiceCommands` variant must route to a handler. `Logs` is the
    /// only variant safe to exercise in-process: it reads local log files and
    /// never shells out to an init system, so a missing log file surfaces as a
    /// normal error rather than mutating host service state.
    #[test]
    fn cli_logs_variant_is_routed() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let result = handle_command(
            &crate::ServiceCommands::Logs {
                lines: 10,
                follow: false,
            },
            &config,
            InitSystem::Auto,
        );

        // No service installed in the temp dir, so this must fail cleanly
        // rather than panic or attempt a real init-system call.
        let message = result.expect_err("no logs in temp dir").to_string();
        assert!(
            message.contains("No log files found") || message.contains("not supported"),
            "unexpected error: {message}"
        );
    }
}
