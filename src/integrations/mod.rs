#[allow(unused_imports)]
pub use neuro_runtime::integrations::*;

use crate::config::Config;
use anyhow::Result;

#[allow(dead_code)]
pub fn handle_command(command: crate::IntegrationCommands, config: &Config) -> Result<()> {
    match command {
        crate::IntegrationCommands::Info { name } => show_integration_info(config, &name),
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

    #[test]
    fn cli_info_accepts_known_integration() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        handle_command(
            crate::IntegrationCommands::Info {
                name: "telegram".into(),
            },
            &config,
        )
        .unwrap();
    }

    #[test]
    fn cli_info_rejects_unknown_integration() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let result = handle_command(
            crate::IntegrationCommands::Info {
                name: "definitely-not-an-integration".into(),
            },
            &config,
        );

        assert!(result.is_err());
    }
}
