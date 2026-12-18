use super::*;
use tempfile::TempDir;

#[test]
fn operator_shell_update_is_not_agent_scoped() {
    let tmp = TempDir::new().unwrap();
    let mut config = Config {
        data_dir: tmp.path().join("data"),
        config_path: tmp.path().join("config.toml"),
        ..Config::default()
    };
    config.agents.insert(
        "owner-agent".into(),
        zeroclaw_config::schema::AliasedAgentConfig {
            enabled: true,
            ..Default::default()
        },
    );
    let job = store::add_shell_job_with_format(
        &config,
        "owner-agent",
        None,
        Schedule::Cron {
            expr: "*/5 * * * *".into(),
            tz: None,
        },
        "echo ok",
        None,
        CronShellOutputFormat::default(),
        || Ok(()),
    )
    .unwrap();
    update_shell_job_with_approval(
        &config,
        "some-other-agent",
        &job.id,
        CronJobPatch {
            name: Some("renamed by the operator".into()),
            ..Default::default()
        },
        false,
    )
    .unwrap();
    let updated = get_job(&config, &job.id).unwrap();
    assert_eq!(updated.name.as_deref(), Some("renamed by the operator"));
    assert_eq!(updated.agent_alias, "owner-agent");
}
