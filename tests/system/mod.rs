#[cfg(unix)]
mod first_run_cli;
mod first_run_setup;
mod full_stack;
mod multi_agent_e2e;

fn first_run_webhook_healthy(report: &str) -> bool {
    report
        .lines()
        .any(|line| line.split_whitespace().eq(["✅", "Webhook", "healthy"]))
}

// An empty PATH disables host probes, but full doctor also fetches the
// Anthropic catalog over HTTPS. Refuse that connection on loopback in the
// child only, even when the host exempts models.dev from its proxy.
fn isolate_first_run_doctor(command: &mut std::process::Command, empty_path: &std::path::Path) {
    command
        .env("PATH", empty_path)
        .env("HTTPS_PROXY", "http://127.0.0.1:0")
        .env_remove("https_proxy")
        .env_remove("NO_PROXY")
        .env_remove("no_proxy");
}

#[test]
fn first_run_webhook_health_ignores_other_rows_and_summary() {
    let report = "❌ Webhook   unhealthy (auth/config/network)\n✅ Other     healthy\nSummary: 1 healthy, 1 unhealthy, 0 timed out";
    assert!(!first_run_webhook_healthy(report));
}
