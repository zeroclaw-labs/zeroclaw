use tempfile::TempDir;
use zeroclaw::config::Config;
use zeroclaw::config::schema::{AliasedAgentConfig, CronJobDecl, CronScheduleDecl};
use zeroclaw::cron::{JobType, Schedule, get_job, list_jobs};

const CONTROL_JOB: &str = "control-job";

fn test_config(tmp: &TempDir, schedule_cron: Option<String>) -> Config {
    let mut config = Config {
        data_dir: tmp.path().join("data"),
        config_path: tmp.path().join("config.toml"),
        ..Config::default()
    };
    config.scheduler.catch_up_on_startup = false;
    config.backup.schedule_cron = schedule_cron;
    config.cron.insert(
        CONTROL_JOB.into(),
        CronJobDecl {
            schedule: CronScheduleDecl::Cron {
                expr: "0 12 * * *".into(),
                tz: None,
            },
            command: Some("echo control".into()),
            enabled: false,
            ..Default::default()
        },
    );
    config.agents.insert(
        "backup-agent".to_string(),
        AliasedAgentConfig {
            enabled: true,
            cron_jobs: vec!["__builtin_backup".to_string(), CONTROL_JOB.into()],
            ..Default::default()
        },
    );
    std::fs::create_dir_all(&config.data_dir).unwrap();
    config
}

async fn start_scheduler(config: &Config) {
    // Startup reconciles jobs before entering the polling loop.
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    zeroclaw_runtime::cron::scheduler::run(config.clone(), None, cancel)
        .await
        .unwrap();
}

fn assert_backup_absent(config: &Config) {
    let jobs = list_jobs(config).expect("scheduler job store must be readable");
    // A missing store can yield an empty list. The control proves this is the initialized store.
    assert!(
        jobs.iter().any(|job| job.id == CONTROL_JOB),
        "control job missing"
    );
    assert!(
        jobs.iter().all(|job| job.id != "__builtin_backup"),
        "backup job still present"
    );
}

#[tokio::test]
async fn backup_cron_job_synced_when_schedule_set() {
    let tmp = TempDir::new().unwrap();
    let config = test_config(&tmp, Some("0 3 * * *".to_string()));

    start_scheduler(&config).await;

    let job = get_job(&config, "__builtin_backup").unwrap();
    assert_eq!(job.id, "__builtin_backup");
    assert_eq!(job.command, "backup create");
    assert_eq!(job.source, "declarative");
    assert!(matches!(job.schedule, Schedule::Cron { ref expr, .. } if expr == "0 3 * * *"));
}

#[tokio::test]
async fn backup_cron_job_not_synced_when_schedule_none() {
    let tmp = TempDir::new().unwrap();
    let config = test_config(&tmp, None);

    start_scheduler(&config).await;

    assert_backup_absent(&config);
}

#[tokio::test]
async fn backup_cron_job_removed_when_schedule_cleared() {
    let tmp = TempDir::new().unwrap();
    let config_with_schedule = test_config(&tmp, Some("0 3 * * *".to_string()));

    start_scheduler(&config_with_schedule).await;
    assert!(get_job(&config_with_schedule, "__builtin_backup").is_ok());

    let config_without_schedule = test_config(&tmp, None);
    start_scheduler(&config_without_schedule).await;

    assert_backup_absent(&config_without_schedule);
}

#[tokio::test]
async fn backup_cron_job_schedule_updated() {
    let tmp = TempDir::new().unwrap();
    let config_v1 = test_config(&tmp, Some("0 3 * * *".to_string()));

    start_scheduler(&config_v1).await;

    let job_v1 = get_job(&config_v1, "__builtin_backup").unwrap();
    let next_run_v1 = job_v1.next_run;

    let config_v2 = test_config(&tmp, Some("0 2 * * *".to_string()));
    start_scheduler(&config_v2).await;

    let job_v2 = get_job(&config_v2, "__builtin_backup").unwrap();
    assert!(matches!(job_v2.schedule, Schedule::Cron { ref expr, .. } if expr == "0 2 * * *"));
    assert_ne!(
        job_v2.next_run, next_run_v1,
        "next_run should be recalculated when schedule changes"
    );
}

#[tokio::test]
async fn backup_cron_job_id_is_stable() {
    let tmp = TempDir::new().unwrap();
    let config = test_config(&tmp, Some("0 3 * * *".to_string()));

    for _ in 0..2 {
        start_scheduler(&config).await;
    }

    let job = get_job(&config, "__builtin_backup").unwrap();
    assert_eq!(job.id, "__builtin_backup");

    let all_jobs = list_jobs(&config).unwrap();
    let backup_jobs: Vec<_> = all_jobs
        .iter()
        .filter(|j| j.id == "__builtin_backup")
        .collect();
    assert_eq!(
        backup_jobs.len(),
        1,
        "should have exactly one builtin backup job, not duplicates"
    );
}

#[tokio::test]
async fn backup_cron_job_command_is_backup_create() {
    let tmp = TempDir::new().unwrap();
    let config = test_config(&tmp, Some("0 3 * * *".to_string()));

    start_scheduler(&config).await;

    let job = get_job(&config, "__builtin_backup").unwrap();
    assert_eq!(job.command, "backup create");
}

#[tokio::test]
async fn backup_cron_job_type_is_shell() {
    let tmp = TempDir::new().unwrap();
    let config = test_config(&tmp, Some("0 3 * * *".to_string()));

    start_scheduler(&config).await;

    let job = get_job(&config, "__builtin_backup").unwrap();
    assert_eq!(job.job_type, JobType::Shell);
}

#[tokio::test]
async fn backup_cron_job_source_is_declarative() {
    let tmp = TempDir::new().unwrap();
    let config = test_config(&tmp, Some("0 3 * * *".to_string()));

    start_scheduler(&config).await;

    let job = get_job(&config, "__builtin_backup").unwrap();
    assert_eq!(job.source, "declarative");
}
