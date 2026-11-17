//! `neuro update` — self-update pipeline with rollback.

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Machine-readable progress for `/update` (Telegram) and `neuro update --json`.
fn emit_json_event(json: bool, event: serde_json::Value) {
    if !json {
        return;
    }
    println!("{event}");
    let _ = std::io::stdout().flush();
}

#[cfg(feature = "agent-runtime")]
use neuro_runtime::i18n::{get_required_cli_string, get_required_cli_string_with_args};

fn update_already_current_message(version: &str) -> String {
    #[cfg(feature = "agent-runtime")]
    {
        get_required_cli_string_with_args("cli-update-already-current", &[("version", version)])
    }

    #[cfg(not(feature = "agent-runtime"))]
    {
        format!("Already up to date (v{version}).")
    }
}

fn update_success_message(version: &str) -> String {
    #[cfg(feature = "agent-runtime")]
    {
        get_required_cli_string_with_args("cli-update-success", &[("version", version)])
    }

    #[cfg(not(feature = "agent-runtime"))]
    {
        format!("Successfully updated to v{version}!")
    }
}

#[cfg(any(test, not(feature = "agent-runtime")))]
const PREBUILT_CHANNEL_NOTE_FALLBACK: &str = "Pre-built updates use the lean standard distribution. Build from source with `./install.sh --source --preset full`, `--features channels-full`, or a specific `channel-*` feature for Slack and other channels outside that distribution.";

fn prebuilt_channel_note_message() -> String {
    #[cfg(feature = "agent-runtime")]
    {
        get_required_cli_string("cli-update-prebuilt-channel-note")
    }

    #[cfg(not(feature = "agent-runtime"))]
    {
        PREBUILT_CHANNEL_NOTE_FALLBACK.to_string()
    }
}

fn update_available_message(current: &str, latest: &str) -> String {
    #[cfg(feature = "agent-runtime")]
    {
        get_required_cli_string_with_args(
            "cli-update-available",
            &[("current", current), ("latest", latest)],
        )
    }

    #[cfg(not(feature = "agent-runtime"))]
    {
        format!("Update available: v{current} -> v{latest}")
    }
}

fn update_forcing_reinstall_message(current: &str, latest: &str) -> String {
    #[cfg(feature = "agent-runtime")]
    {
        get_required_cli_string_with_args(
            "cli-update-forcing-reinstall",
            &[("current", current), ("latest", latest)],
        )
    }

    #[cfg(not(feature = "agent-runtime"))]
    {
        format!("Forcing reinstall: v{current} -> v{latest}")
    }
}

fn install_dir_not_writable_message(dir: &str, error: &str) -> String {
    #[cfg(feature = "agent-runtime")]
    {
        get_required_cli_string_with_args(
            "cli-update-not-writable",
            &[("dir", dir), ("error", error)],
        )
    }

    #[cfg(not(feature = "agent-runtime"))]
    {
        format!(
            "install directory {dir} is not writable ({error}); re-run `neuro update` with \
             elevated privileges (sudo on macOS/Linux, an Administrator console on Windows)"
        )
    }
}

/// Print `neuro update --check` output (human or NDJSON).
pub fn print_check_result(info: &UpdateInfo, json: bool) {
    // The `available` / `already_current` events also carry the flat
    // `current_version` / `latest_version` / `is_newer` / release metadata
    // fields, which the gateway's `GET /api/version/check` reads from this
    // same stream (see `neuro_gateway::version::run_cli_check`).
    let release_fields = |mut event: serde_json::Value| {
        if let Some(obj) = event.as_object_mut() {
            obj.insert(
                "current_version".into(),
                info.current_version.clone().into(),
            );
            obj.insert("latest_version".into(), info.latest_version.clone().into());
            obj.insert("is_newer".into(), info.is_newer.into());
            obj.insert("release_url".into(), info.release_url.clone().into());
            obj.insert("release_notes".into(), info.release_notes.clone().into());
            obj.insert("published_at".into(), info.published_at.clone().into());
        }
        event
    };
    emit_json_event(json, serde_json::json!({"event": "checking"}));
    if info.is_newer {
        emit_json_event(
            json,
            release_fields(serde_json::json!({
                "event": "available",
                "current": info.current_version,
                "latest": info.latest_version,
            })),
        );
        if !json {
            println!(
                "{}",
                update_available_message(&info.current_version, &info.latest_version)
            );
        }
    } else {
        emit_json_event(
            json,
            release_fields(serde_json::json!({
                "event": "already_current",
                "version": info.current_version,
            })),
        );
        if !json {
            println!("{}", update_already_current_message(&info.current_version));
        }
    }
}

const GITHUB_RELEASES_URL: &str = "https://api.github.com/repos/dimaneuron/neuro/releases";
/// Default flat release mirror (public download — see publish-knopka.sh).
const DEFAULT_RELEASE_BASE: &str = "https://api.knopka.click/files";

fn release_base() -> String {
    std::env::var("NEURO_RELEASE_BASE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_RELEASE_BASE.to_string())
}

fn use_github_releases() -> bool {
    matches!(
        std::env::var("NEURO_UPDATE_USE_GITHUB").ok().as_deref(),
        Some("1" | "true" | "yes")
    )
}

/// Why a CLI-only build found no CLI-only archive in the release: what the
/// standard build adds, with the gateway's default address, and how to choose.
fn cli_only_archive_missing_message() -> String {
    let gateway = neuro_config::schema::GatewayConfig::default();
    let address = format!("{}:{}", gateway.host, gateway.port);

    #[cfg(feature = "agent-runtime")]
    {
        get_required_cli_string_with_args(
            "cli-update-cli-only-archive-missing",
            &[("address", &address)],
        )
    }

    #[cfg(not(feature = "agent-runtime"))]
    {
        format!(
            "This is a CLI-only build, but this release publishes no CLI-only archive for this \
             platform. The standard build adds the dashboard and web gateway, which start with \
             the daemon, by default on {address} with pairing required.\n\
             To switch to the standard build, run: neuro update --standard\n\
             To stay CLI-only, reinstall a release that publishes it: install.sh --cli-only"
        )
    }
}

fn update_switching_to_standard_message() -> String {
    #[cfg(feature = "agent-runtime")]
    {
        get_required_cli_string("cli-update-switching-to-standard")
    }

    #[cfg(not(feature = "agent-runtime"))]
    {
        "Switching this CLI-only build to the standard build, which adds the dashboard and web \
         gateway."
            .to_string()
    }
}

#[derive(Debug)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub download_url: Option<String>,
    pub sha256sums_url: Option<String>,
    pub is_newer: bool,
    /// GitHub release page URL (`html_url`), for "view release" links.
    pub release_url: Option<String>,
    /// Release notes body (Markdown), for rendering in the dashboard.
    pub release_notes: Option<String>,
    /// Release publish timestamp (ISO-8601), as returned by GitHub.
    pub published_at: Option<String>,
}

/// Check for available updates without downloading.
/// If `target_version` is `Some`, fetch that specific release tag instead of latest.
/// `standard` is `neuro update --standard`: a CLI-only build then takes the
/// standard archive instead of the CLI-only one (see `stays_cli_only`).
pub async fn check(target_version: Option<&str>, standard: bool) -> Result<UpdateInfo> {
    check_from(None, target_version, standard).await
}

/// `check` against the GitHub-style releases API at `releases_url` (None: the
/// configured release source, the flat mirror unless GitHub is selected).
async fn check_from(
    releases_url: Option<&str>,
    target_version: Option<&str>,
    standard: bool,
) -> Result<UpdateInfo> {
    let current = env!("CARGO_PKG_VERSION").to_string();

    let client = reqwest::Client::builder()
        .user_agent(format!("neuro/{current}"))
        .timeout(std::time::Duration::from_secs(15))
        .build()?;

    if let Some(url) = releases_url {
        return check_github(&client, url, target_version, &current, standard).await;
    }
    if use_github_releases() {
        return check_github(&client, GITHUB_RELEASES_URL, target_version, &current, standard)
            .await;
    }

    check_release_mirror(&client, target_version, &current, standard).await
}

async fn check_release_mirror(
    client: &reqwest::Client,
    target_version: Option<&str>,
    current: &str,
    standard: bool,
) -> Result<UpdateInfo> {
    let base = release_base().trim_end_matches('/').to_string();
    let tag = match target_version {
        Some(v) => {
            if v.starts_with('v') {
                v.to_string()
            } else {
                format!("v{v}")
            }
        }
        None => {
            let url = format!("{base}/latest.txt");
            let resp = client
                .get(&url)
                .send()
                .await
                .with_context(|| format!("failed to fetch release version from {url}"))?;
            if !resp.status().is_success() {
                bail!("release mirror returned {}", resp.status());
            }
            resp.text()
                .await
                .context("failed to read release version from mirror")?
                .trim()
                .to_string()
        }
    };

    let latest = tag.trim_start_matches('v').to_string();
    let triple = current_target_triple().context("no pre-built binary for this platform")?;
    let asset_name = format!(
        "{}.tar.gz",
        release_archive_stem(triple, stays_cli_only(standard))
    );

    Ok(UpdateInfo {
        current_version: current.to_string(),
        latest_version: latest.clone(),
        download_url: is_installable_release_asset(&asset_name, triple, standard)
            .then(|| format!("{base}/{asset_name}")),
        sha256sums_url: Some(format!("{base}/SHA256SUMS")),
        is_newer: version_is_newer(current, &latest),
        release_url: None,
        release_notes: None,
        published_at: None,
    })
}

async fn check_github(
    client: &reqwest::Client,
    releases_url: &str,
    target_version: Option<&str>,
    current: &str,
    standard: bool,
) -> Result<UpdateInfo> {
    let url = match target_version {
        Some(v) => {
            let tag = if v.starts_with('v') {
                v.to_string()
            } else {
                format!("v{v}")
            };
            format!("{releases_url}/tags/{tag}")
        }
        None => format!("{releases_url}/latest"),
    };

    let resp = client
        .get(&url)
        .send()
        .await
        .context("failed to reach GitHub releases API")?;

    if !resp.status().is_success() {
        bail!("GitHub API returned {}", resp.status());
    }

    let release: serde_json::Value = resp.json().await?;
    let tag = release["tag_name"]
        .as_str()
        .unwrap_or("unknown")
        .trim_start_matches('v')
        .to_string();

    let download_url = find_asset_url(&release, standard);
    let sha256sums_url = find_sha256sums_url(&release);
    let is_newer = version_is_newer(current, &tag);

    let release_url = release["html_url"].as_str().map(str::to_string);
    let release_notes = release["body"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let published_at = release["published_at"].as_str().map(str::to_string);

    Ok(UpdateInfo {
        current_version: current.to_string(),
        latest_version: tag,
        download_url,
        sha256sums_url,
        is_newer,
        release_url,
        release_notes,
        published_at,
    })
}

/// Run the full 6-phase update pipeline.
///
/// If `target_version` is `Some`, fetch that specific version instead of latest.
/// When `force` is set, install the target even if it is not newer than the
/// current version (reinstall, or downgrade/pin to a specific `--version`).
/// When `json` is set, emit NDJSON progress events to stdout instead of
/// human-readable status lines. `standard` is `neuro update --standard`.
pub async fn run(
    target_version: Option<&str>,
    force: bool,
    json: bool,
    standard: bool,
) -> Result<()> {
    run_from(
        None,
        target_version,
        force,
        json,
        standard,
        &mut std::io::stdout(),
    )
    .await
}

/// `run` against the GitHub-style releases API at `releases_url` (None: the
/// configured release source), writing its human-readable messages to `out`.
async fn run_from(
    releases_url: Option<&str>,
    target_version: Option<&str>,
    force: bool,
    json: bool,
    standard: bool,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    match run_pipeline(releases_url, target_version, force, json, standard, out).await {
        Ok(()) => Ok(()),
        Err(e) => {
            emit_json_event(
                json,
                serde_json::json!({
                    "event": "error",
                    "error": e.to_string(),
                }),
            );
            Err(e)
        }
    }
}

async fn run_pipeline(
    releases_url: Option<&str>,
    target_version: Option<&str>,
    force: bool,
    json: bool,
    standard: bool,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    // Phase 1: Preflight
    ::neuro_log::record!(
        INFO,
        ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note),
        "Phase 1/6: Preflight checks..."
    );
    emit_json_event(json, serde_json::json!({"event": "checking"}));
    let update_info = check_from(releases_url, target_version, standard).await?;
    let switching = switches_to_standard(standard);

    if !should_install(
        &update_info.current_version,
        &update_info.latest_version,
        force,
        switching,
    ) {
        emit_json_event(
            json,
            serde_json::json!({
                "event": "already_current",
                "version": update_info.current_version,
            }),
        );
        if !json {
            writeln!(
                out,
                "{}",
                update_already_current_message(&update_info.current_version)
            )?;
        }
        return Ok(());
    }

    if update_info.is_newer {
        emit_json_event(
            json,
            serde_json::json!({
                "event": "available",
                "current": update_info.current_version,
                "latest": update_info.latest_version,
            }),
        );
        if !json {
            writeln!(
                out,
                "{}",
                update_available_message(&update_info.current_version, &update_info.latest_version)
            )?;
        }
    } else if force {
        // --force on a version that is not newer: reinstall or downgrade/pin.
        // Without it, only a same-version switch to the standard build gets
        // here, and the switching line below says what happens.
        emit_json_event(
            json,
            serde_json::json!({
                "event": "forcing_reinstall",
                "current": update_info.current_version,
                "latest": update_info.latest_version,
            }),
        );
        if !json {
            writeln!(
                out,
                "{}",
                update_forcing_reinstall_message(
                    &update_info.current_version,
                    &update_info.latest_version
                )
            )?;
        }
    }

    let download_url = update_info
        .download_url
        .with_context(|| no_release_archive_message(standard))?;
    if switching {
        writeln!(out, "{}", update_switching_to_standard_message())?;
    }

    let current_exe = install_exe_path()?;

    // Fail fast before downloading if the install directory is not writable
    // (e.g. a system-wide install that needs sudo / an elevated console).
    ensure_install_dir_writable(&current_exe).await?;

    // Phase 2: Download
    ::neuro_log::record!(
        INFO,
        ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note),
        "Phase 2/6: Downloading..."
    );
    emit_json_event(
        json,
        serde_json::json!({
            "event": "downloading",
            "current": update_info.current_version,
            "latest": update_info.latest_version,
        }),
    );
    let temp_dir = tempfile::Builder::new()
        .prefix(".neuro-update-")
        .tempdir()
        .context("failed to create temp dir")?;
    let staging = temp_dir.path().join("staging");
    let main_binary = match download_release(
        &download_url,
        update_info.sha256sums_url.as_deref(),
        &staging,
    )
    .await
    {
        // The flat mirror cannot list assets, so a release without the
        // CLI-only archive only shows up as a 404 on its download.
        Err(e) if stays_cli_only(standard) && is_download_not_found(&e) => {
            bail!(cli_only_archive_missing_message())
        }
        other => other?,
    };

    emit_json_event(
        json,
        serde_json::json!({
            "event": "installing",
            "latest": update_info.latest_version,
        }),
    );

    // Phase 3: Backup
    ::neuro_log::record!(
        INFO,
        ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note),
        "Phase 3/6: Creating backup..."
    );
    let backup_path = current_exe.with_extension("bak");
    tokio::fs::copy(&current_exe, &backup_path)
        .await
        .context("failed to backup current binary")?;

    // Phase 4: Validate
    ::neuro_log::record!(
        INFO,
        ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note),
        "Phase 4/6: Validating download..."
    );
    validate_binary(&main_binary).await?;

    // Phase 5: Swap
    ::neuro_log::record!(
        INFO,
        ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note),
        "Phase 5/6: Swapping binary..."
    );
    if let Err(e) = swap_binary(&main_binary, &current_exe).await {
        // Rollback
        ::neuro_log::record!(
            WARN,
            ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                .with_outcome(::neuro_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
            "Swap failed, rolling back"
        );
        if let Err(rollback_err) = rollback_binary(&backup_path, &current_exe).await {
            eprintln!("CRITICAL: Rollback also failed: {rollback_err}"); // i18n-exempt: emergency operator recovery diagnostic, must be unambiguous
            eprintln!(
                "Manual recovery: cp {} {}",
                backup_path.display(),
                current_exe.display()
            );
        }
        bail!("Update failed during swap: {e}");
    }

    // Phase 6: Smoke test
    ::neuro_log::record!(
        INFO,
        ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note),
        "Phase 6/6: Smoke test..."
    );
    match smoke_test(&current_exe).await {
        Ok(()) => {
            // Cleanup backup on success
            let _ = tokio::fs::remove_file(&backup_path).await;
            // Install everything else the archive shipped (the `zerocode`
            // companion, the `web/dist` dashboard bundle, …). Best-effort:
            // the validated main binary is already in place and must not be
            // rolled back if these fail.
            install_companion_artifacts(&staging, &current_exe, &host_dashboard_candidates()).await;
            emit_json_event(
                json,
                serde_json::json!({
                    "event": "success",
                    "version": update_info.latest_version,
                }),
            );
            if !json {
                writeln!(
                    out,
                    "{}",
                    update_success_message(&update_info.latest_version)
                )?;
                writeln!(out, "{}", prebuilt_channel_note_message())?;
            }
            Ok(())
        }
        Err(e) => {
            ::neuro_log::record!(
                WARN,
                ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                    .with_outcome(::neuro_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                "Smoke test failed, rolling back"
            );
            rollback_binary(&backup_path, &current_exe)
                .await
                .context("rollback after smoke test failure")?;
            bail!("Update rolled back — smoke test failed: {e}");
        }
    }
}

fn find_asset_url(release: &serde_json::Value, standard: bool) -> Option<String> {
    let target = current_target_triple()?;

    release["assets"].as_array()?.iter().find_map(|asset| {
        let name = asset["name"].as_str()?;
        if !is_installable_release_asset(name, target, standard) {
            return None;
        }
        let url = asset["browser_download_url"].as_str()?.trim();
        (!url.is_empty()).then(|| url.to_string())
    })
}

fn find_sha256sums_url(release: &serde_json::Value) -> Option<String> {
    let assets = release["assets"].as_array()?;
    assets
        .iter()
        .find_map(|asset| sha256sums_url_for_asset(asset, is_exact_sha256sums_asset))
        .or_else(|| {
            assets
                .iter()
                .find_map(|asset| sha256sums_url_for_asset(asset, is_sha256sums_asset))
        })
}

fn sha256sums_url_for_asset(
    asset: &serde_json::Value,
    predicate: impl Fn(&str) -> bool,
) -> Option<String> {
    let name = asset["name"].as_str()?;
    if !predicate(name) {
        return None;
    }
    let url = asset["browser_download_url"].as_str()?.trim();
    (!url.is_empty()).then(|| url.to_string())
}

fn is_exact_sha256sums_asset(name: &str) -> bool {
    name.eq_ignore_ascii_case("sha256sums")
}

fn is_sha256sums_asset(name: &str) -> bool {
    is_exact_sha256sums_asset(name)
        || name.eq_ignore_ascii_case("sha256sums.txt")
        || name
            .rsplit_once('.')
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("sha256sums"))
}

fn is_installable_release_asset(name: &str, target: &str, standard: bool) -> bool {
    release_asset_matches(name, target, stays_cli_only(standard))
}

/// Whether this update keeps a CLI-only build (no gateway) on the CLI-only
/// archive. `--standard` switches such a build to the standard archive; a
/// standard build ignores the flag.
fn stays_cli_only(standard: bool) -> bool {
    !cfg!(feature = "gateway") && !standard
}

/// Name stem of the release archive for `target`: the standard build is
/// `neuro-<target>`, the CLI-only build `neuro-<target>-cli-only`.
fn release_archive_stem(target: &str, cli_only: bool) -> String {
    if cli_only {
        format!("neuro-{target}-cli-only")
    } else {
        format!("neuro-{target}")
    }
}

/// Whether `name` is the release archive of the wanted build for `target`:
/// the CLI-only archive when `cli_only`, otherwise the standard archive.
fn release_asset_matches(name: &str, target: &str, cli_only: bool) -> bool {
    let stem = release_archive_stem(target, cli_only);
    // .tar.gz and .tgz are universal across all platforms
    if name == format!("{stem}.tar.gz") || name == format!("{stem}.tgz") {
        return true;
    }
    // On Windows the release artifacts are published as .zip
    if target.contains("windows") && name == format!("{stem}.zip") {
        return true;
    }
    false
}

/// Whether a download failed because the release has no such asset.
fn is_download_not_found(err: &anyhow::Error) -> bool {
    err.to_string().starts_with("download returned 404")
}

/// Why `run` found nothing to install.
fn no_release_archive_message(standard: bool) -> String {
    if stays_cli_only(standard) {
        return cli_only_archive_missing_message();
    }
    "no suitable binary found for this platform".to_string()
}

fn current_target_triple() -> Option<&'static str> {
    target_triple_for(
        std::env::consts::OS,
        std::env::consts::ARCH,
        cfg!(target_env = "gnu"),
    )
}

fn target_triple_for(os: &str, arch: &str, windows_gnu: bool) -> Option<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        ("macos", "x86_64") => Some("x86_64-apple-darwin"),
        ("linux", "aarch64") => Some("aarch64-unknown-linux-gnu"),
        ("linux", "x86_64") => Some("x86_64-unknown-linux-gnu"),
        ("windows", "aarch64") => Some("aarch64-pc-windows-msvc"),
        ("windows", "x86_64") if windows_gnu => Some("x86_64-pc-windows-gnu"),
        ("windows", "x86_64") => Some("x86_64-pc-windows-msvc"),
        _ => None,
    }
}

fn version_is_newer(current: &str, candidate: &str) -> bool {
    let parse = |v: &str| -> Vec<u32> { v.split('.').filter_map(|p| p.parse().ok()).collect() };
    let cur = parse(current);
    let cand = parse(candidate);
    cand > cur
}

/// Decide whether to proceed with the install. A newer version always installs;
/// a non-newer one (same or older) installs only with `--force`, which enables
/// reinstalling the current version or downgrading/pinning to a specific
/// `--version`. A CLI-only build switching to the standard build also installs
/// the same version, because the build changes; it still downgrades only with
/// `--force`.
fn should_install(current: &str, latest: &str, force: bool, switching: bool) -> bool {
    let is_newer = version_is_newer(current, latest);
    let is_older = version_is_newer(latest, current);
    is_newer || force || (switching && !is_older)
}

/// Whether `--standard` switches this build: only a CLI-only build (no
/// gateway) has another build to switch to.
fn switches_to_standard(standard: bool) -> bool {
    standard && !cfg!(feature = "gateway")
}

/// Download a release asset and unpack it into `staging`.
///
/// `.tar.gz`/`.tgz` (universal) and `.zip` (Windows) archives are unpacked
/// **wholesale** into `staging` using each archive crate's own `unpack`/`extract`
/// — both reject `..` and absolute-root entries internally, so we do not need
/// a hand-written traversal guard. A non-archive URL is treated as a bare
/// binary and written through as `staging/neuro`, preserving the legacy
/// single-file behavior for older release channels.
///
/// Returns the path to the freshly unpacked main `neuro` (or `neuro.exe`)
/// binary, which is the only artifact the caller needs by name — everything
/// else in the archive is installed later by walking `staging` generically.
async fn download_release(
    url: &str,
    sha256sums_url: Option<&str>,
    staging: &Path,
) -> Result<PathBuf> {
    let client = reqwest::Client::builder()
        .user_agent(format!("neuro/{}", env!("CARGO_PKG_VERSION")))
        .timeout(std::time::Duration::from_mins(5))
        .build()?;

    let resp = client
        .get(url)
        .send()
        .await
        .context("download request failed")?;
    if !resp.status().is_success() {
        bail!("download returned {}", resp.status());
    }

    let bytes = resp.bytes().await.context("failed to read download body")?;

    if let Some(sums_url) = sha256sums_url {
        verify_download_checksum(&bytes, url, sums_url, &client).await?;
    } else {
        ::neuro_log::record!(
            WARN,
            ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                .with_outcome(::neuro_log::EventOutcome::Unknown),
            "No SHA256SUMS asset found; skipping update download checksum verification"
        );
    }

    tokio::fs::create_dir_all(staging)
        .await
        .context("failed to create staging directory")?;

    if url.ends_with(".tar.gz") || url.ends_with(".tgz") {
        unpack_tar_gz(&bytes, staging).context("failed to extract tar.gz archive")?;
    } else if url.ends_with(".zip") {
        unpack_zip(&bytes, staging).context("failed to extract zip archive")?;
    } else {
        // Bare (non-archive) asset: write it through as the main binary.
        let binary = staging.join(main_binary_name());
        std::fs::write(&binary, &bytes).context("failed to write downloaded binary")?;
    }

    let binary = locate_main_binary(staging)?;

    // Make the extracted main binary executable on Unix. Other extracted
    // files keep whatever permissions the archive carried — `tar` preserves
    // them, and `zip::ZipArchive::extract` sets the Unix mode for us.
    #[cfg(unix)]
    {
        make_executable(&binary).await?;
    }

    Ok(binary)
}

/// Set the Unix executable bit (0o755) on a freshly extracted binary.
#[cfg(unix)]
async fn make_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let perms = std::fs::Permissions::from_mode(0o755);
    tokio::fs::set_permissions(path, perms)
        .await
        .with_context(|| format!("failed to set executable bit on {}", path.display()))?;
    Ok(())
}

async fn verify_download_checksum(
    bytes: &[u8],
    asset_url: &str,
    sha256sums_url: &str,
    client: &reqwest::Client,
) -> Result<()> {
    let asset_name = asset_name_from_url(asset_url)
        .context("cannot derive release asset filename from download URL")?;

    let sums_resp = client
        .get(sha256sums_url)
        .send()
        .await
        .context("failed to fetch SHA256SUMS")?;
    if !sums_resp.status().is_success() {
        bail!("SHA256SUMS fetch returned {}", sums_resp.status());
    }

    let sums_text = sums_resp
        .text()
        .await
        .context("failed to read SHA256SUMS body")?;
    verify_checksum_bytes(bytes, &asset_name, &sums_text)?;

    ::neuro_log::record!(
        INFO,
        ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
            .with_outcome(::neuro_log::EventOutcome::Success)
            .with_attrs(::serde_json::json!({"asset": asset_name})),
        "Update download checksum verified"
    );
    Ok(())
}

fn verify_checksum_bytes(bytes: &[u8], asset_name: &str, sums_text: &str) -> Result<()> {
    let expected_hex = expected_sha256_for_asset(sums_text, asset_name)?;
    let actual_hex = hex::encode(Sha256::digest(bytes));

    if !actual_hex.eq_ignore_ascii_case(expected_hex) {
        bail!(
            "checksum mismatch for '{asset_name}': expected {expected_hex}, got {actual_hex}. \
             The downloaded update may be corrupted or tampered with."
        );
    }

    Ok(())
}

fn asset_name_from_url(url: &str) -> Option<String> {
    reqwest::Url::parse(url)
        .ok()?
        .path_segments()?
        .next_back()
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

fn expected_sha256_for_asset<'a>(sums_text: &'a str, asset_name: &str) -> Result<&'a str> {
    for line in sums_text.lines() {
        let mut parts = line.split_whitespace();
        let Some(digest) = parts.next() else {
            continue;
        };
        let Some(name) = parts.next() else {
            continue;
        };
        let name = name.trim_start_matches('*');
        if name == asset_name {
            if parts.next().is_some() {
                bail!("invalid SHA256SUMS entry for '{asset_name}'");
            }
            if !is_sha256_hex(digest) {
                bail!("invalid SHA256SUMS entry for '{asset_name}'");
            }
            return Ok(digest);
        }
    }

    bail!("asset '{asset_name}' not found in SHA256SUMS")
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn main_binary_name() -> &'static str {
    if cfg!(windows) { "neuro.exe" } else { "neuro" }
}

/// Names of top-level *file* artifacts (not directories) the release archive is
/// allowed to install next to the running binary, beyond the main `neuro`
/// executable itself. Anything else in the archive's top level is warned about
/// and skipped — symmetric with how unknown top-level *directories* are
/// handled, and defense-in-depth for the browser-triggered self-upgrade path:
/// a compromised or forged release cannot introduce an arbitrarily-named file
/// beside the running binary just by naming it in its own archive.
///
/// Grow this list — and its `.exe` twin on Windows — deliberately when a new
/// companion ships. The CI release-artifact list is the source of truth this
/// mirrors (currently: `zerocode` next to `neuro`, plus the `web/dist`
/// directory that's handled by the whole-directory swap above).
#[cfg(windows)]
const ZEROCODE_BINARY_NAME: &str = "zerocode.exe";
#[cfg(not(windows))]
const ZEROCODE_BINARY_NAME: &str = "zerocode";

const KNOWN_COMPANION_FILES: &[&str] = &[ZEROCODE_BINARY_NAME];

fn is_known_companion(name: &str) -> bool {
    KNOWN_COMPANION_FILES.contains(&name)
}

/// Wholesale-unpack a `.tar.gz` release archive into `staging`.
///
/// Delegates to `tar::Archive::unpack`, which:
/// * refuses absolute paths and any `..` segment outside the destination root,
///   so a malicious archive cannot escape `staging`;
/// * preserves the entry's recorded mode on Unix (the main binary keeps `0o755`).
///
/// Symlinks are also unpacked verbatim — every later `walk_files` over the
/// staged tree skips them, so a symlink-out-then-write-through trick cannot
/// reach a file outside `staging`.
fn unpack_tar_gz(archive_bytes: &[u8], staging: &Path) -> Result<()> {
    use flate2::read::GzDecoder;
    use tar::Archive;

    let gz = GzDecoder::new(archive_bytes);
    let mut archive = Archive::new(gz);
    archive.set_preserve_permissions(true);
    archive
        .unpack(staging)
        .context("failed to unpack tar.gz archive")?;
    Ok(())
}

/// Wholesale-unpack a `.zip` release archive (Windows) into `staging`.
///
/// Delegates to `zip::ZipArchive::extract`, which uses `enclosed_name` per
/// entry — that rejects absolute paths and any `..` segment that would escape
/// the destination root.
fn unpack_zip(archive_bytes: &[u8], staging: &Path) -> Result<()> {
    let cursor = std::io::Cursor::new(archive_bytes);
    let mut archive = zip::ZipArchive::new(cursor).context("failed to open zip archive")?;
    archive
        .extract(staging)
        .context("failed to extract zip archive")?;
    Ok(())
}

/// Find the freshly unpacked main binary in `staging`.
///
/// Walks the staged tree looking for a `neuro` (or `neuro.exe`) file. The
/// release archive is flat — the binary sits at the staging root — but we walk
/// in case a future archive layout introduces a wrapper directory (e.g.
/// `neuro-v0.9/neuro.exe`, which Windows zip tooling sometimes produces).
fn locate_main_binary(staging: &Path) -> Result<PathBuf> {
    let target_name = main_binary_name();
    for entry in walk_files(staging) {
        if entry
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n == target_name)
            .unwrap_or(false)
        {
            return Ok(entry);
        }
    }
    bail!("archive does not contain a '{target_name}' binary")
}

/// Collect all **regular file** paths under `root`, skipping directories and
/// symlinks. Used by `locate_main_binary` so it sees the same view of the
/// staged tree as `install_companion_artifacts`.
fn walk_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            // file_type() does *not* follow symlinks, so a symlink shows up as
            // is_symlink() — we drop it rather than dereferencing it.
            let Ok(ft) = entry.file_type() else { continue };
            let path = entry.path();
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() {
                out.push(path);
            }
            // Symlinks and any other special files are silently skipped.
        }
    }
    out
}

async fn validate_binary(path: &Path) -> Result<()> {
    let meta = tokio::fs::metadata(path).await?;
    if meta.len() < 1_000_000 {
        bail!(
            "downloaded binary too small ({} bytes), likely corrupt",
            meta.len()
        );
    }

    // Check binary architecture before attempting execution so we can give
    // a clear diagnostic instead of the opaque "Exec format error (os error 8)".
    check_binary_arch(path).await?;

    // Quick check: try running --version
    let output = tokio::process::Command::new(path)
        .arg("--version")
        .output()
        .await
        .context("cannot execute downloaded binary")?;

    if !output.status.success() {
        bail!("downloaded binary --version check failed");
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    if !stdout.contains("neuro") {
        bail!("downloaded binary does not appear to be neuro");
    }

    Ok(())
}

async fn check_binary_arch(path: &Path) -> Result<()> {
    use tokio::io::AsyncReadExt;

    // Read only the header — enough to cover a PE file's DOS stub and reach the
    // COFF machine field pointed to by `e_lfanew` (well under 4 KiB in practice)
    // — instead of pulling the whole multi-megabyte binary into memory.
    let mut header = Vec::new();
    tokio::fs::File::open(path)
        .await
        .context("failed to open binary to read header")?
        .take(4096)
        .read_to_end(&mut header)
        .await
        .context("failed to read binary header")?;

    if header.len() < 20 {
        bail!("downloaded file too small to be a valid binary");
    }

    let binary_arch = detect_arch_from_header(&header);
    let host_arch = host_architecture();

    if let (Some(bin), Some(host)) = (binary_arch, host_arch)
        && bin != host
    {
        bail!(
            "architecture mismatch: downloaded binary is {bin} but this host is {host} — \
             the release asset may be mispackaged"
        );
    }

    Ok(())
}

fn detect_arch_from_header(header: &[u8]) -> Option<&'static str> {
    // ELF magic: 0x7f 'E' 'L' 'F'
    if header.len() >= 20 && header[0..4] == [0x7f, b'E', b'L', b'F'] {
        // e_machine is at offset 18 (2 bytes, little-endian for LE binaries)
        let e_machine = u16::from_le_bytes([header[18], header[19]]);
        return match e_machine {
            0x3E => Some("x86_64"),
            0xB7 => Some("aarch64"),
            0x03 => Some("x86"),
            0x28 => Some("arm"),
            0xF3 => Some("riscv"),
            _ => None,
        };
    }

    // Mach-O magic (64-bit little-endian): 0xFEEDFACF
    if header.len() >= 8 && header[0..4] == [0xCF, 0xFA, 0xED, 0xFE] {
        let cputype = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
        return match cputype {
            0x0100_0007 => Some("x86_64"),
            0x0100_000C => Some("aarch64"),
            _ => None,
        };
    }

    // PE (Windows): "MZ" DOS header; the PE header offset is stored at 0x3C and
    // the COFF machine field follows the "PE\0\0" signature.
    if header.len() >= 0x40 && header[0] == b'M' && header[1] == b'Z' {
        let pe_off =
            u32::from_le_bytes([header[0x3C], header[0x3D], header[0x3E], header[0x3F]]) as usize;
        if let Some(coff) = pe_off
            .checked_add(6)
            .and_then(|end| header.get(pe_off..end))
            && &coff[0..4] == b"PE\0\0"
        {
            let machine = u16::from_le_bytes([coff[4], coff[5]]);
            return match machine {
                0x8664 => Some("x86_64"),
                0xAA64 => Some("aarch64"),
                0x014C => Some("x86"),
                0x01C0 => Some("arm"),
                _ => None,
            };
        }
    }

    None
}

/// Return the host CPU architecture as a human-readable string.
fn host_architecture() -> Option<&'static str> {
    if cfg!(target_arch = "x86_64") {
        Some("x86_64")
    } else if cfg!(target_arch = "aarch64") {
        Some("aarch64")
    } else if cfg!(target_arch = "x86") {
        Some("x86")
    } else if cfg!(target_arch = "arm") {
        Some("arm")
    } else {
        None
    }
}

/// On-disk path of this install. `current_exe()` grows a `" (deleted)"` suffix
/// after `neuro update` unlinks the running inode; swapping/copying that
/// phantom path fails. Prefer the real file at the stripped path or
/// `$HOME/.cargo/bin/neuro`.
fn install_exe_path() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("cannot determine current executable path")?;
    let raw = exe.to_string_lossy();
    let cleaned = match raw.split_once(" (deleted)") {
        Some((head, rest)) if rest.trim().is_empty() => PathBuf::from(head),
        _ => exe.clone(),
    };
    if !cleaned.to_string_lossy().contains("(deleted)") && cleaned.is_file() {
        return Ok(cleaned);
    }
    if let Some(home) = std::env::var_os("HOME") {
        let fallback = PathBuf::from(home).join(".cargo/bin/neuro");
        if fallback.is_file() {
            return Ok(fallback);
        }
    }
    Ok(cleaned)
}

/// Verify the directory containing the executable is writable, so the update
/// fails fast with an actionable message instead of downloading a binary and
/// only then erroring during backup or swap. System-wide installs (e.g.
/// `/usr/local/bin`, `/usr/bin`, or `Program Files`) typically require elevated
/// privileges.
async fn ensure_install_dir_writable(exe: &Path) -> Result<()> {
    let dir = exe
        .parent()
        .context("cannot determine install directory for the current executable")?;
    let probe = dir.join(format!(".neuro-update-probe-{}", std::process::id()));
    match tokio::fs::File::create(&probe).await {
        Ok(_) => {
            let _ = tokio::fs::remove_file(&probe).await;
            Ok(())
        }
        Err(e) => bail!(install_dir_not_writable_message(
            &dir.display().to_string(),
            &e.to_string()
        )),
    }
}

#[cfg(not(windows))]
async fn swap_binary(new: &Path, target: &Path) -> Result<()> {
    tokio::fs::remove_file(target)
        .await
        .context("failed to remove old binary")?;
    tokio::fs::copy(new, target)
        .await
        .context("failed to write new binary")?;
    Ok(())
}

#[cfg(windows)]
async fn swap_binary(new: &Path, target: &Path) -> Result<()> {
    // Move the running exe aside under a process-unique name. A fixed name could
    // collide with a sidecar left by an earlier update whose old process is
    // still running (and therefore still locking the file); the rename would
    // then have to delete that locked file and fail. A unique name sidesteps it.
    let sidelined = sidecar_path(target, "old");
    // Renaming a running executable is permitted on Windows even though deleting
    // it is not.
    tokio::fs::rename(target, &sidelined)
        .await
        .context("failed to move old binary aside")?;
    if let Err(e) = tokio::fs::copy(new, target).await {
        // Put the original back so the install is not left without a binary.
        let _ = tokio::fs::rename(&sidelined, target).await;
        return Err(e).context("failed to write new binary");
    }
    // Best-effort: the old image is still mapped by this process and usually
    // cannot be removed until it exits. Also sweep sidecars from earlier runs.
    let _ = tokio::fs::remove_file(&sidelined).await;
    sweep_stale_sidecars(target).await;
    Ok(())
}

#[cfg(not(windows))]
async fn rollback_binary(backup: &Path, target: &Path) -> Result<()> {
    // Remove-then-copy to avoid ETXTBSY if the target is somehow still mapped.
    let _ = tokio::fs::remove_file(target).await;
    tokio::fs::copy(backup, target)
        .await
        .context("failed to restore backup binary")?;
    Ok(())
}

#[cfg(windows)]
async fn rollback_binary(backup: &Path, target: &Path) -> Result<()> {
    // `target` may be the currently running image (which cannot be deleted but
    // can be renamed) or a stale, not-running new binary. Move whatever is there
    // aside under a process-unique name, then restore the backup into the
    // original path.
    let sidelined = sidecar_path(target, "rollback-old");
    let _ = tokio::fs::rename(target, &sidelined).await;
    tokio::fs::copy(backup, target)
        .await
        .context("failed to restore backup binary")?;
    let _ = tokio::fs::remove_file(&sidelined).await;
    Ok(())
}

/// Build a process-unique sidecar path next to `target`, e.g.
/// `neuro.exe` -> `neuro.exe.<pid>.old`.
#[cfg(windows)]
fn sidecar_path(target: &Path, suffix: &str) -> std::path::PathBuf {
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.{suffix}", std::process::id()));
    target.with_file_name(name)
}

/// Best-effort removal of sidecars left by earlier updates whose old process had
/// not yet exited. Files still locked by a live process are silently skipped and
/// swept by a later run.
#[cfg(windows)]
async fn sweep_stale_sidecars(target: &Path) {
    let (Some(dir), Some(base)) = (target.parent(), target.file_name().and_then(|n| n.to_str()))
    else {
        return;
    };
    let prefix = format!("{base}.");
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with(&prefix) && (name.ends_with(".old") || name.ends_with(".rollback-old"))
        {
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
}

/// Best-effort sweep of `.<base>.update-*` and `.<base>.update-old-*` residue
/// left in `parent` by an earlier interrupted or partially-locked update of
/// `base`. Used by `swap_file` and `install_web_dist`, which both name their
/// staging / sidelined entries with that pattern; matches both files (locked
/// sibling executables) and directories (a sidelined `web/dist` whose contents
/// were still open when the previous run tried to delete them).
///
/// Anything still locked just stays and gets swept by a later run.
async fn sweep_update_residue(parent: &Path, base: &str) {
    let prefix = format!(".{base}.update-");
    let Ok(mut entries) = tokio::fs::read_dir(parent).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with(&prefix) {
            continue;
        }
        let path = entry.path();
        match entry.file_type().await {
            Ok(ft) if ft.is_dir() => {
                let _ = tokio::fs::remove_dir_all(&path).await;
            }
            Ok(_) => {
                let _ = tokio::fs::remove_file(&path).await;
            }
            Err(_) => {
                // Can't tell what it is; try file first, then dir.
                if tokio::fs::remove_file(&path).await.is_err() {
                    let _ = tokio::fs::remove_dir_all(&path).await;
                }
            }
        }
    }
}

async fn smoke_test(binary: &Path) -> Result<()> {
    let output = tokio::process::Command::new(binary)
        .arg("--version")
        .output()
        .await
        .context("smoke test: cannot execute updated binary")?;

    if !output.status.success() {
        bail!("smoke test: updated binary returned non-zero exit code");
    }

    Ok(())
}

/// Install every artifact in `staging` other than the main binary onto the
/// running install: the `web/dist` dashboard bundle and any other top-level
/// files (e.g. the `zerocode` companion).
///
/// Best-effort by design — the `neuro` binary has already been swapped and
/// smoke-tested. A failure here (e.g. an unwritable data directory) is logged
/// and swallowed rather than failing or rolling back an otherwise-good update.
async fn install_companion_artifacts(
    staging: &Path,
    current_exe: &Path,
    host_candidates: &[PathBuf],
) {
    // 1. Dashboard bundle, if present: swap the whole `web/dist` directory so a
    //    stale file removed in a release is *gone*, not orphaned in place.
    let staged_web_dist = staging.join("web").join("dist");
    if staged_web_dist.is_dir() {
        match install_web_dist(&staged_web_dist, current_exe, host_candidates).await {
            Ok(target) => ::neuro_log::record!(
                INFO,
                ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                    .with_outcome(::neuro_log::EventOutcome::Success)
                    .with_attrs(::serde_json::json!({"dir": target.display().to_string()})),
                "Updated web dashboard assets"
            ),
            Err(e) => ::neuro_log::record!(
                WARN,
                ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                    .with_outcome(::neuro_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"error": format!("{e}")})),
                "Web dashboard assets not updated; the main update still succeeded"
            ),
        }
    }

    // 2. Every *other* top-level file in the archive that is on the explicit
    //    companion allowlist (see `KNOWN_COMPANION_FILES`), swapped into place
    //    next to the running binary. Unknown top-level files are warned and
    //    skipped — symmetric with how unknown top-level *directories* are
    //    handled below, and narrows the browser-triggered self-upgrade blast
    //    radius so a compromised or forged release cannot install an
    //    arbitrarily-named file beside the running binary.
    let Some(install_dir) = current_exe.parent() else {
        ::neuro_log::record!(
            WARN,
            ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                .with_outcome(::neuro_log::EventOutcome::Unknown),
            "Cannot determine install directory; sibling files not refreshed"
        );
        return;
    };
    let main_name = main_binary_name();
    let staged_top = match std::fs::read_dir(staging) {
        Ok(it) => it,
        Err(_) => return,
    };
    for entry in staged_top.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        // `web/` is handled above as a whole-directory swap. Any *other* top-
        // level directory in the archive is a layout the updater does not yet
        // know how to install (a new `themes/`, `plugins/`, …): warn loudly so
        // a future archive change does not silently fail to take effect, but
        // skip the entry rather than guessing where it should go.
        if ft.is_dir() {
            if name_str != "web" {
                ::neuro_log::record!(
                    WARN,
                    ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                        .with_outcome(::neuro_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"name": name_str})),
                    "Release archive contains a top-level directory the updater \
                     doesn't know how to install — skipping. Teach \
                     install_companion_artifacts about it or remove it from \
                     the release packaging."
                );
            }
            continue;
        }
        // Symlinks are dropped — same posture as `walk_files`.
        if !ft.is_file() {
            continue;
        }
        if name_str == main_name {
            // Already swapped + smoke-tested via the transactional path.
            continue;
        }
        // Everything else must appear on `KNOWN_COMPANION_FILES` explicitly.
        // Bare-name check: mirrors the file-type gate above and matches how
        // `install_dir.join(&name)` composes the target path — no traversal
        // is possible because `read_dir(staging)` only yields staged names.
        if !is_known_companion(name_str) {
            ::neuro_log::record!(
                WARN,
                ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                    .with_outcome(::neuro_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"name": name_str})),
                "Release archive contains a top-level file that is not on the \
                 companion allowlist — skipping. Add it to KNOWN_COMPANION_FILES \
                 (and its `.exe` twin on Windows) if it should be installed \
                 next to the running binary."
            );
            continue;
        }
        let staged_path = entry.path();
        let target = install_dir.join(&name);
        match swap_file(&staged_path, &target).await {
            Ok(()) => ::neuro_log::record!(
                INFO,
                ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                    .with_outcome(::neuro_log::EventOutcome::Success)
                    .with_attrs(::serde_json::json!({
                        "name": name_str,
                        "path": target.display().to_string()
                    })),
                "Updated sibling file from release archive"
            ),
            Err(e) => ::neuro_log::record!(
                WARN,
                ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                    .with_outcome(::neuro_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "name": name_str,
                        "error": format!("{e}")
                    })),
                "Sibling file not updated; the main update still succeeded"
            ),
        }
    }
}

/// Stage `new` into a process-unique temp sibling and parse the target
/// path into `(dir, base)` used by both platform variants of `swap_file`.
async fn stage_swap_file(new: &Path, target: &Path) -> Result<(PathBuf, String, PathBuf)> {
    let dir = target
        .parent()
        .context("cannot determine target directory")?
        .to_path_buf();
    let base = target
        .file_name()
        .and_then(|n| n.to_str())
        .context("invalid target file name")?
        .to_string();
    let tmp = dir.join(format!(".{base}.update-{}", std::process::id()));
    tokio::fs::copy(new, &tmp)
        .await
        .with_context(|| format!("failed to stage {base}"))?;
    Ok((dir, base, tmp))
}

/// Atomically replace `target` with `new` on Unix.
///
/// Copies `new` into a process-unique temp sibling, mirrors the source's
/// mode bits, then renames the temp over `target` (atomic — even if `target`
/// is a running executable, the kernel keeps the old inode alive for the
/// process while the new file takes the path).
///
/// On success, sweeps `.<base>.update-*` residue left by previous runs.
#[cfg(not(windows))]
async fn swap_file(new: &Path, target: &Path) -> Result<()> {
    let (dir, base, tmp) = stage_swap_file(new, target).await?;
    // Mirror the source's mode bits so an executable companion stays
    // executable. tar/zip both restore mode on extraction.
    if let Ok(src_meta) = tokio::fs::metadata(new).await {
        let _ = tokio::fs::set_permissions(&tmp, src_meta.permissions()).await;
    }
    if let Err(e) = tokio::fs::rename(&tmp, target).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e).with_context(|| format!("failed to install {base} to {}", target.display()));
    }
    sweep_update_residue(&dir, &base).await;
    Ok(())
}

/// Atomically(-ish) replace `target` with `new` on Windows.
///
/// If the direct rename fails (the destination is locked because the file
/// is currently executing — e.g. the user has the `zerocode` TUI open), we
/// rename the existing `target` aside under a process-unique `.update-old`
/// name and then rename the staged file into its place — the same idiom
/// `swap_binary` uses for the main executable.
///
/// On success, sweeps `.<base>.update-*` residue left by previous runs
/// whose sidelined file was still locked at cleanup time.
#[cfg(windows)]
async fn swap_file(new: &Path, target: &Path) -> Result<()> {
    let (dir, base, tmp) = stage_swap_file(new, target).await?;
    if tokio::fs::rename(&tmp, target).await.is_ok() {
        sweep_update_residue(&dir, &base).await;
        return Ok(());
    }
    // rename failed — target is likely locked by a running process.
    // Move the old aside, then rename the staged file in.
    let sidelined = dir.join(format!(".{base}.update-old-{}", std::process::id()));
    match tokio::fs::rename(target, &sidelined).await {
        Ok(()) => {
            if let Err(e) = tokio::fs::rename(&tmp, target).await {
                let _ = tokio::fs::rename(&sidelined, target).await;
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(e)
                    .with_context(|| format!("failed to install {base} to {}", target.display()));
            }
            // The old sidelined file is still mapped by the running process
            // and usually cannot be removed until it exits; the post-success
            // sweep picks up leftovers from previous runs.
            let _ = tokio::fs::remove_file(&sidelined).await;
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e).with_context(|| format!("failed to move old {base} aside"));
        }
    }
    sweep_update_residue(&dir, &base).await;
    Ok(())
}

/// Install the new `web/dist` dashboard bundle where the gateway will serve it
/// from. Uses a whole-directory swap (rename old aside, rename new into place,
/// restore on failure) so files removed in a release vanish from the served
/// tree instead of lingering as orphans. Returns the directory the assets were
/// installed into.
///
/// "In use" survival on both platforms:
/// * **Unix** — directories with open files inside are happily renamed; the
///   gateway keeps serving the open inodes, the next request picks up the new
///   tree.
/// * **Windows** — same idea (a directory rename succeeds even if files inside
///   have open handles), but `remove_dir_all` of the sidelined tree fails as
///   long as any file inside is held open. The leftover `.<name>.update-old-*`
///   directory is cleaned up by `sweep_update_residue` on the next update.
async fn install_web_dist(
    staged_dist: &Path,
    current_exe: &Path,
    host_candidates: &[PathBuf],
) -> Result<PathBuf> {
    let target = resolve_web_dist_target(current_exe, host_candidates);
    let parent = target
        .parent()
        .context("web dashboard target has no parent")?;
    tokio::fs::create_dir_all(parent)
        .await
        .with_context(|| format!("failed to create {}", parent.display()))?;
    let target_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("dist");
    let sidelined = parent.join(format!(".{target_name}.update-old-{}", std::process::id()));
    let staging_dir = parent.join(format!(".{target_name}.update-{}", std::process::id()));

    // Move the freshly unpacked tree onto the target filesystem under a temp
    // name first. If `staged_dist` lives on a different filesystem than
    // `target` (it does — staging is in /tmp), `rename` would fail with
    // EXDEV; fall back to a recursive copy in that case.
    if let Err(rename_err) = tokio::fs::rename(staged_dist, &staging_dir).await {
        ::neuro_log::record!(
            DEBUG,
            ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                .with_attrs(::serde_json::json!({"rename_err": rename_err.to_string()})),
            "rename into target filesystem failed, falling back to copy"
        );
        if let Err(e) = copy_dir_recursive(staged_dist, &staging_dir).await {
            // Copy may have produced a partial tree on the target filesystem
            // before failing (disk full, perms mid-copy, …); clean it up so
            // we don't leave an `.<name>.update-<pid>` orphan behind.
            let _ = tokio::fs::remove_dir_all(&staging_dir).await;
            return Err(e).context("failed to stage new dashboard bundle on target filesystem");
        }
    }

    // If a previous version exists, move it aside first so the swap is
    // genuinely a *replace*, not an overlay. Missing target is fine — we just
    // skip straight to the rename.
    let had_existing = tokio::fs::metadata(&target).await.is_ok();
    if had_existing && let Err(e) = tokio::fs::rename(&target, &sidelined).await {
        let _ = tokio::fs::remove_dir_all(&staging_dir).await;
        return Err(e).with_context(|| format!("failed to move old {} aside", target.display()));
    }

    if let Err(e) = tokio::fs::rename(&staging_dir, &target).await {
        // Try to put the old tree back so the dashboard does not vanish.
        if had_existing {
            let _ = tokio::fs::rename(&sidelined, &target).await;
        }
        let _ = tokio::fs::remove_dir_all(&staging_dir).await;
        return Err(e).context("failed to install new dashboard bundle");
    }

    // Best-effort: drop the old tree once the new one is in. Files inside it
    // may still be open (Windows gateway holding `index.html`, or any
    // platform's serve handler keeping an asset mapped) — those keep the
    // sidelined dir alive, and the post-success sweep collects it next run.
    if had_existing {
        let _ = tokio::fs::remove_dir_all(&sidelined).await;
    }
    // Pick up `.<target_name>.update-*` residue from earlier interrupted runs.
    sweep_update_residue(parent, target_name).await;
    Ok(target)
}

/// Decide where to install the refreshed `web/dist` bundle, mirroring the
/// gateway's dashboard auto-detection ([`crates/neuro-gateway/src/lib.rs`])
/// and `install.sh`:
///   1. existing `web/dist` next to the running binary (dev / packaged), or
///   2. one of `host_candidates` (Docker / system-package / platform data-dir
///      layouts — see [`host_dashboard_candidates`]), or
///   3. **fallback**: `web/dist` next to the running binary, even if it does
///      not yet exist — write *somewhere* so a fresh install gets a dashboard.
///
/// `host_candidates` is a parameter so unit tests can scope it to `&[]` and
/// run hermetically against a tempdir binary, regardless of whether the host
/// already has a dashboard installed (which would otherwise divert the target).
/// Production callers pass [`host_dashboard_candidates`].
///
/// The custom-config path (`gateway.web_dist_dir`) is intentionally ignored;
/// reading the config here would couple this command to gateway internals and
/// the operator can always re-run with `--force` after fixing the layout.
fn resolve_web_dist_target(current_exe: &Path, host_candidates: &[PathBuf]) -> PathBuf {
    let binary_adjacent = current_exe.parent().map(|p| p.join("web").join("dist"));

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(ref p) = binary_adjacent {
        candidates.push(p.clone());
    }
    candidates.extend_from_slice(host_candidates);
    for c in &candidates {
        if c.join("index.html").is_file() {
            return c.clone();
        }
    }
    // Fallback: write next to the binary even if nothing existed yet.
    binary_adjacent.unwrap_or_else(|| PathBuf::from("web/dist"))
}

/// Absolute dashboard install locations outside the binary's own tree, in
/// precedence order: the Docker layout, the system package layout, and the
/// prebuilt-installer platform data dir. Extracted from
/// [`resolve_web_dist_target`] so unit tests can run the resolver hermetically
/// against a tempdir binary without consulting the real host layout — which
/// may already hold a Neuro dashboard and so divert the install target.
fn host_dashboard_candidates() -> Vec<PathBuf> {
    let mut c = vec![
        PathBuf::from("/neuro-data/web/dist"),
        PathBuf::from("/usr/share/neurolabs/web/dist"),
    ];
    if let Some(base) = directories::BaseDirs::new() {
        c.push(base.data_local_dir().join("neuro").join("web").join("dist"));
    }
    c
}

/// Recursively copy `src` into `dst`. Used as the cross-filesystem fallback
/// for the dashboard directory swap (when staging and the install root live
/// on different filesystems and `rename` returns `EXDEV`).
async fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    let mut stack = vec![(src.to_path_buf(), dst.to_path_buf())];
    while let Some((from_dir, to_dir)) = stack.pop() {
        tokio::fs::create_dir_all(&to_dir)
            .await
            .with_context(|| format!("failed to create {}", to_dir.display()))?;
        let mut entries = tokio::fs::read_dir(&from_dir)
            .await
            .with_context(|| format!("failed to read {}", from_dir.display()))?;
        while let Some(entry) = entries.next_entry().await? {
            let file_type = entry.file_type().await?;
            let from = entry.path();
            let to = to_dir.join(entry.file_name());
            if file_type.is_dir() {
                stack.push((from, to));
            } else if file_type.is_file() {
                tokio::fs::copy(&from, &to)
                    .await
                    .with_context(|| format!("failed to copy {}", from.display()))?;
            }
            // Symlinks are dropped — same posture as `walk_files`.
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_base_defaults_to_knopka_mirror() {
        assert_eq!(DEFAULT_RELEASE_BASE, "https://api.knopka.click/files");
    }

    #[test]
    fn should_install_requires_newer_force_or_a_same_version_switch() {
        // (current, latest, force, switching to the standard build) → install
        let table = [
            ("0.9.0", "0.9.1", false, false, true), // newer
            ("0.9.0", "0.9.1", true, false, true),
            ("0.9.0", "0.9.1", false, true, true),
            ("0.9.0", "0.9.1", true, true, true),
            ("0.9.0", "0.9.0", false, false, false), // same: already up to date
            ("0.9.0", "0.9.0", true, false, true),   // --force reinstalls
            ("0.9.0", "0.9.0", false, true, true),   // the switch changes the build
            ("0.9.0", "0.9.0", true, true, true),
            ("0.9.0", "0.8.7", false, false, false), // older: only with --force
            ("0.9.0", "0.8.7", true, false, true),
            ("0.9.0", "0.8.7", false, true, false), // a switch never downgrades alone
            ("0.9.0", "0.8.7", true, true, true),
        ];
        for (current, latest, force, switching, expected) in table {
            assert_eq!(
                should_install(current, latest, force, switching),
                expected,
                "{current} -> {latest}, force={force}, switching={switching}"
            );
        }
    }

    #[test]
    fn only_a_cli_only_build_switches_with_standard() {
        assert!(!switches_to_standard(false));
        assert_eq!(switches_to_standard(true), !cfg!(feature = "gateway"));
    }

    #[test]
    fn prebuilt_channel_note_describes_the_lean_distribution() {
        assert!(PREBUILT_CHANNEL_NOTE_FALLBACK.contains("lean standard distribution"));
        assert!(PREBUILT_CHANNEL_NOTE_FALLBACK.contains("Slack"));
        assert!(!PREBUILT_CHANNEL_NOTE_FALLBACK.contains("lean default channel bundle"));
    }

    #[test]
    fn test_version_comparison() {
        assert!(version_is_newer("0.4.3", "0.5.0"));
        assert!(version_is_newer("0.4.3", "0.4.4"));
        assert!(!version_is_newer("0.5.0", "0.4.3"));
        assert!(!version_is_newer("0.4.3", "0.4.3"));
        assert!(version_is_newer("1.0.0", "2.0.0"));
    }

    #[test]
    fn current_target_triple_is_not_empty() {
        let triple = current_target_triple().expect("supported test platform");
        // The triple must contain at least two hyphens (arch-vendor-os or arch-vendor-os-env)
        assert!(
            triple.matches('-').count() >= 2,
            "triple should have at least two hyphens: {triple}"
        );
    }

    #[test]
    fn target_triple_for_rejects_unsupported_architectures() {
        assert_eq!(target_triple_for("linux", "arm", false), None);
        assert_eq!(target_triple_for("macos", "powerpc", false), None);
        assert_eq!(target_triple_for("windows", "x86", false), None);
    }

    #[test]
    fn target_triple_for_distinguishes_windows_envs() {
        assert_eq!(
            target_triple_for("windows", "x86_64", false),
            Some("x86_64-pc-windows-msvc")
        );
        assert_eq!(
            target_triple_for("windows", "x86_64", true),
            Some("x86_64-pc-windows-gnu")
        );
    }

    fn make_release(assets: &[&str]) -> serde_json::Value {
        let assets: Vec<serde_json::Value> = assets
            .iter()
            .map(|name| {
                serde_json::json!({
                    "name": name,
                    "browser_download_url": format!("https://example.com/{name}")
                })
            })
            .collect();
        serde_json::json!({ "assets": assets })
    }

    // These pass `true` (`--standard`), with which every build selects the
    // standard archive, so they run in CLI-only builds too.
    #[test]
    fn find_asset_url_picks_correct_gnu_over_android() {
        let release = make_release(&[
            "neuro-aarch64-linux-android.tar.gz",
            "neuro-aarch64-unknown-linux-gnu.tar.gz",
            "neuro-x86_64-unknown-linux-gnu.tar.gz",
            "neuro-x86_64-apple-darwin.tar.gz",
            "neuro-aarch64-apple-darwin.tar.gz",
            "neuro-x86_64-pc-windows-msvc.tar.gz",
            "neuro-aarch64-pc-windows-msvc.tar.gz",
        ]);

        let url = find_asset_url(&release, true);
        assert!(url.is_some(), "should find an asset");
        let url = url.unwrap();
        // Must NOT match the android binary
        assert!(
            !url.contains("android"),
            "should not select android binary, got: {url}"
        );
    }

    #[test]
    fn find_asset_url_ignores_non_installable_assets() {
        let target = current_target_triple().expect("supported test platform");
        let release = make_release(&[
            &format!("neuro-{target}.tar.gz.sha256"),
            &format!("neuro-{target}.zip.sha256"),
            &format!("neuro-{target}.zip"),
            &format!("neuro-{target}.tar.gz"),
        ]);

        let url = find_asset_url(&release, true).expect("should select archive asset");
        let is_tar = url.ends_with(".tar.gz");
        let is_zip = url.ends_with(".zip");
        assert!(
            is_tar || is_zip,
            "should select release archive, got: {url}"
        );
    }

    #[test]
    fn find_asset_url_skips_matching_asset_with_unusable_url() {
        let target = current_target_triple().expect("supported test platform");
        let release = serde_json::json!({
            "assets": [
                {
                    "name": format!("neuro-{target}.tar.gz"),
                    "browser_download_url": ""
                },
                {
                    "name": format!("neuro-{target}.tgz"),
                    "browser_download_url": null
                },
                {
                    "name": format!("neuro-{target}.tar.gz"),
                    "browser_download_url": format!("https://example.com/neuro-{target}.tar.gz")
                }
            ]
        });

        let url = find_asset_url(&release, true).expect("should skip unusable URLs");
        assert_eq!(url, format!("https://example.com/neuro-{target}.tar.gz"));
    }

    #[test]
    fn find_asset_url_ignores_non_neuro_assets() {
        let target = current_target_triple().expect("supported test platform");
        let release = make_release(&[
            &format!("helper-{target}.tar.gz"),
            &format!("neuro-{target}.tar.gz"),
        ]);

        let url = find_asset_url(&release, true).expect("should select neuro asset");
        assert!(
            url.contains(&format!("neuro-{target}.tar.gz")),
            "should select neuro archive, got: {url}"
        );
    }

    #[test]
    fn a_cli_only_build_matches_only_the_cli_only_archive() {
        for target in [
            "x86_64-unknown-linux-gnu",
            "aarch64-unknown-linux-gnu",
            "aarch64-apple-darwin",
            "x86_64-pc-windows-msvc",
        ] {
            let standard = [
                format!("neuro-{target}.tar.gz"),
                format!("neuro-{target}.tgz"),
                format!("neuro-{target}.zip"),
            ];
            let cli_only = [
                format!("neuro-{target}-cli-only.tar.gz"),
                format!("neuro-{target}-cli-only.tgz"),
                format!("neuro-{target}-cli-only.zip"),
            ];
            for name in &standard {
                assert!(!release_asset_matches(name, target, true), "{name}");
            }
            for name in &cli_only {
                // The standard build never takes the CLI-only archive.
                assert!(!release_asset_matches(name, target, false), "{name}");
            }
            let windows = target.contains("windows");
            assert!(release_asset_matches(&cli_only[0], target, true));
            assert!(release_asset_matches(&cli_only[1], target, true));
            assert_eq!(release_asset_matches(&cli_only[2], target, true), windows);
            assert!(release_asset_matches(&standard[0], target, false));
            assert_eq!(release_asset_matches(&standard[2], target, false), windows);
        }
        assert!(!release_asset_matches(
            "neuro-aarch64-apple-darwin-cli-only.tar.gz",
            "x86_64-unknown-linux-gnu",
            true
        ));
    }

    #[test]
    fn download_not_found_is_recognised() {
        assert!(is_download_not_found(&anyhow::Error::msg(
            "download returned 404 Not Found"
        )));
        assert!(!is_download_not_found(&anyhow::Error::msg(
            "download returned 500 Internal Server Error"
        )));
    }

    /// A release with this host's standard archive among other assets, and the
    /// URL `find_asset_url` should select for it.
    fn release_with_this_standard_archive() -> (serde_json::Value, String) {
        let target = current_target_triple().expect("supported test platform");
        let ext = if target.contains("windows") {
            "zip"
        } else {
            "tar.gz"
        };
        let archive = format!("neuro-{target}.{ext}");
        let release = make_release(&["neuro-aarch64-linux-android.tar.gz", &archive, "SHA256SUMS"]);
        (release, format!("https://example.com/{archive}"))
    }

    #[cfg(not(feature = "gateway"))]
    #[test]
    fn this_cli_only_build_selects_the_cli_only_archive_without_standard() {
        let target = current_target_triple().expect("supported test platform");
        let ext = if target.contains("windows") {
            "zip"
        } else {
            "tar.gz"
        };
        let cli_only = format!("neuro-{target}-cli-only.{ext}");
        let release = make_release(&[&format!("neuro-{target}.{ext}"), &cli_only, "SHA256SUMS"]);
        assert_eq!(
            find_asset_url(&release, false),
            Some(format!("https://example.com/{cli_only}"))
        );
        // `--standard` still switches to the standard archive.
        assert_eq!(
            find_asset_url(&release, true),
            Some(format!("https://example.com/neuro-{target}.{ext}"))
        );
    }

    #[cfg(not(feature = "gateway"))]
    #[test]
    fn this_cli_only_build_selects_nothing_when_the_release_has_no_cli_only_archive() {
        let (release, _) = release_with_this_standard_archive();
        assert_eq!(find_asset_url(&release, false), None);

        let message = no_release_archive_message(false);
        assert!(message.contains("neuro update --standard"), "{message}");
        assert!(message.contains("install.sh --cli-only"), "{message}");
        let gateway = neuro_config::schema::GatewayConfig::default();
        let address = format!("{}:{}", gateway.host, gateway.port);
        assert!(message.contains(&address), "{message}");
        assert!(
            gateway.require_pairing,
            "the message says pairing is required"
        );
    }

    #[cfg(not(feature = "gateway"))]
    #[test]
    fn this_cli_only_build_selects_the_standard_archive_with_standard() {
        let (release, standard_archive) = release_with_this_standard_archive();
        assert_eq!(find_asset_url(&release, true), Some(standard_archive));
    }

    #[cfg(feature = "gateway")]
    #[test]
    fn this_standard_build_selects_the_standard_archive_with_or_without_standard() {
        let (release, standard_archive) = release_with_this_standard_archive();
        assert_eq!(
            find_asset_url(&release, false),
            Some(standard_archive.clone())
        );
        assert_eq!(find_asset_url(&release, true), Some(standard_archive));
        assert_eq!(
            no_release_archive_message(false),
            "no suitable binary found for this platform"
        );
    }

    /// A releases API serving release `version` with this host's standard
    /// archive and `SHA256SUMS`, which answer 404 and may be fetched only
    /// `downloads` times in all.
    async fn releases_api_with(version: &str, downloads: u64) -> wiremock::MockServer {
        use wiremock::matchers::{method, path, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let target = current_target_triple().expect("supported test platform");
        let release = serde_json::json!({
            "tag_name": format!("v{version}"),
            "assets": [
                {
                    "name": format!("neuro-{target}.tar.gz"),
                    "browser_download_url": format!("{}/download/neuro-{target}.tar.gz", server.uri()),
                },
                {
                    "name": "SHA256SUMS",
                    "browser_download_url": format!("{}/download/SHA256SUMS", server.uri()),
                },
            ],
        });
        for route in ["/latest".to_string(), format!("/tags/v{version}")] {
            Mock::given(method("GET"))
                .and(path(route))
                .respond_with(ResponseTemplate::new(200).set_body_json(&release))
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path_regex("^/download/"))
            .respond_with(ResponseTemplate::new(404))
            .expect(downloads)
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn run_installs_nothing_from_the_same_or_an_older_release() {
        let current = env!("CARGO_PKG_VERSION");
        for (release, target_version) in [(current, None), ("0.0.1", Some("0.0.1"))] {
            let server = releases_api_with(release, 0).await;
            let mut out = Vec::new();
            run_from(Some(&server.uri()), target_version, false, false, false, &mut out)
                .await
                .unwrap_or_else(|e| panic!("v{release}: {e:#}"));

            assert_eq!(
                String::from_utf8(out).unwrap(),
                format!("{}\n", update_already_current_message(current)),
                "v{release}"
            );
        }
    }

    #[cfg(not(feature = "gateway"))]
    #[tokio::test]
    async fn run_in_a_cli_only_build_refuses_a_newer_release_without_a_cli_only_archive() {
        let server = releases_api_with("999.0.0", 0).await;
        let mut out = Vec::new();
        let err = run_from(Some(&server.uri()), None, false, false, false, &mut out)
            .await
            .unwrap_err();

        assert_eq!(err.to_string(), cli_only_archive_missing_message());
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!(
                "{}\n",
                update_available_message(env!("CARGO_PKG_VERSION"), "999.0.0")
            )
        );
    }

    #[cfg(not(feature = "gateway"))]
    #[tokio::test]
    async fn run_in_a_cli_only_build_with_standard_downloads_the_same_version() {
        // The stub's 404 stops the download before anything is replaced.
        let server = releases_api_with(env!("CARGO_PKG_VERSION"), 1).await;
        let mut out = Vec::new();
        let err = run_from(Some(&server.uri()), None, false, false, true, &mut out)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("download returned 404"), "{err:#}");
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("{}\n", update_switching_to_standard_message())
        );
    }

    #[test]
    fn installable_release_asset_rejects_unknown_target() {
        assert!(!is_installable_release_asset(
            "neuro-x86_64-unknown-linux-gnu.tar.gz",
            "unknown",
            true
        ));
    }

    #[test]
    fn find_asset_url_returns_none_for_empty_assets() {
        let release = serde_json::json!({ "assets": [] });
        assert!(find_asset_url(&release, true).is_none());
    }

    #[test]
    fn find_asset_url_returns_none_for_missing_assets() {
        let release = serde_json::json!({});
        assert!(find_asset_url(&release, true).is_none());
    }

    #[test]
    fn find_sha256sums_url_accepts_common_names() {
        for name in ["SHA256SUMS", "sha256sums.txt", "checksums.sha256sums"] {
            let release = make_release(&[name]);
            assert_eq!(
                find_sha256sums_url(&release),
                Some(format!("https://example.com/{name}"))
            );
        }
    }

    #[test]
    fn find_sha256sums_url_is_case_insensitive() {
        let release = make_release(&["Sha256Sums"]);
        assert_eq!(
            find_sha256sums_url(&release),
            Some("https://example.com/Sha256Sums".to_string())
        );
    }

    #[test]
    fn find_sha256sums_url_skips_missing_or_unusable_url() {
        let release = serde_json::json!({
            "assets": [
                {
                    "name": "neuro-x86_64-unknown-linux-gnu.tar.gz",
                    "browser_download_url": "https://example.com/asset"
                },
                {
                    "name": "SHA256SUMS",
                    "browser_download_url": ""
                },
                {
                    "name": "sha256sums.txt",
                    "browser_download_url": null
                },
                {
                    "name": "checksums.sha256sums",
                    "browser_download_url": "https://example.com/checksums.sha256sums"
                }
            ]
        });

        assert_eq!(
            find_sha256sums_url(&release),
            Some("https://example.com/checksums.sha256sums".to_string())
        );
    }

    #[test]
    fn find_sha256sums_url_prefers_canonical_asset() {
        let release = serde_json::json!({
            "assets": [
                {
                    "name": "checksums.sha256sums",
                    "browser_download_url": "https://example.com/checksums.sha256sums"
                },
                {
                    "name": "SHA256SUMS",
                    "browser_download_url": "https://example.com/SHA256SUMS"
                }
            ]
        });

        assert_eq!(
            find_sha256sums_url(&release),
            Some("https://example.com/SHA256SUMS".to_string())
        );
    }

    #[test]
    fn expected_sha256_for_asset_matches_text_and_binary_mode_entries() {
        let digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let sums = format!(
            "{digest}  neuro-aarch64-apple-darwin.tar.gz\n\
             {digest} *neuro-x86_64-unknown-linux-gnu.tar.gz\n"
        );

        assert_eq!(
            expected_sha256_for_asset(&sums, "neuro-aarch64-apple-darwin.tar.gz").unwrap(),
            digest
        );
        assert_eq!(
            expected_sha256_for_asset(&sums, "neuro-x86_64-unknown-linux-gnu.tar.gz").unwrap(),
            digest
        );
    }

    #[test]
    fn expected_sha256_for_asset_rejects_missing_or_malformed_entry() {
        let err = expected_sha256_for_asset(
            "not-a-hex-digest  neuro-x86_64-unknown-linux-gnu.tar.gz\n",
            "neuro-x86_64-unknown-linux-gnu.tar.gz",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("invalid SHA256SUMS entry"));

        let err = expected_sha256_for_asset(
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855  other.tar.gz\n",
            "neuro-x86_64-unknown-linux-gnu.tar.gz",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("not found"));

        let err = expected_sha256_for_asset(
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855  neuro-x86_64-unknown-linux-gnu.tar.gz extra\n",
            "neuro-x86_64-unknown-linux-gnu.tar.gz",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("invalid SHA256SUMS entry"));
    }

    #[test]
    fn verify_checksum_bytes_accepts_matching_digest_and_rejects_mismatch() {
        let asset_name = "neuro-x86_64-unknown-linux-gnu.tar.gz";
        let digest = hex::encode(Sha256::digest(b"downloaded bytes"));
        let sums = format!("{digest}  {asset_name}\n");

        verify_checksum_bytes(b"downloaded bytes", asset_name, &sums).unwrap();

        let err = verify_checksum_bytes(b"tampered bytes", asset_name, &sums)
            .unwrap_err()
            .to_string();
        assert!(err.contains("checksum mismatch"));
    }

    #[test]
    fn asset_name_from_url_uses_last_path_component() {
        assert_eq!(
            asset_name_from_url(
                "https://github.com/dimaneuron/neuro/releases/download/v0.8.0/neuro-aarch64-apple-darwin.tar.gz"
            ),
            Some("neuro-aarch64-apple-darwin.tar.gz".to_string())
        );
        assert_eq!(
            asset_name_from_url(
                "https://github.com/dimaneuron/neuro/releases/download/v0.8.0/neuro-aarch64-apple-darwin.tar.gz?download=1#asset"
            ),
            Some("neuro-aarch64-apple-darwin.tar.gz".to_string())
        );
        assert_eq!(asset_name_from_url("https://example.com/releases/"), None);
    }

    #[tokio::test]
    async fn download_release_verifies_checksum_before_writing() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let asset = b"downloaded bytes";
        let digest = hex::encode(Sha256::digest(asset));
        let sums = format!("{digest}  neuro-test.bin\n");

        Mock::given(method("GET"))
            .and(path("/neuro-test.bin"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(asset))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/SHA256SUMS"))
            .respond_with(ResponseTemplate::new(200).set_body_string(sums))
            .mount(&server)
            .await;

        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join("staging");
        let binary = download_release(
            &format!("{}/neuro-test.bin", server.uri()),
            Some(&format!("{}/SHA256SUMS", server.uri())),
            &staging,
        )
        .await
        .unwrap();

        assert_eq!(std::fs::read(&binary).unwrap(), asset);
        // Bare (non-archive) download path — no siblings should appear.
        assert!(!staging.join("zerocode").exists());
        assert!(!staging.join("web").exists());
    }

    #[tokio::test]
    async fn download_release_rejects_checksum_mismatch_without_writing() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let asset = b"downloaded bytes";
        let digest = hex::encode(Sha256::digest(b"different bytes"));
        let sums = format!("{digest}  neuro-test.bin\n");

        Mock::given(method("GET"))
            .and(path("/neuro-test.bin"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(asset))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/SHA256SUMS"))
            .respond_with(ResponseTemplate::new(200).set_body_string(sums))
            .mount(&server)
            .await;

        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join("staging");
        let err = download_release(
            &format!("{}/neuro-test.bin", server.uri()),
            Some(&format!("{}/SHA256SUMS", server.uri())),
            &staging,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(err.contains("checksum mismatch"));
        assert!(!staging.join("neuro").exists());
    }

    #[tokio::test]
    async fn download_release_preserves_missing_checksum_fallback() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let asset = b"downloaded bytes";

        Mock::given(method("GET"))
            .and(path("/neuro-test.bin"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(asset))
            .mount(&server)
            .await;

        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join("staging");
        let binary = download_release(&format!("{}/neuro-test.bin", server.uri()), None, &staging)
            .await
            .unwrap();

        assert_eq!(std::fs::read(&binary).unwrap(), asset);
    }

    #[test]
    fn detect_arch_elf_x86_64() {
        // Minimal ELF header with e_machine = 0x3E (x86_64)
        let mut header = vec![0u8; 20];
        header[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        header[18] = 0x3E;
        header[19] = 0x00;
        assert_eq!(detect_arch_from_header(&header), Some("x86_64"));
    }

    #[test]
    fn detect_arch_elf_aarch64() {
        let mut header = vec![0u8; 20];
        header[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        header[18] = 0xB7;
        header[19] = 0x00;
        assert_eq!(detect_arch_from_header(&header), Some("aarch64"));
    }

    #[test]
    fn detect_arch_macho_x86_64() {
        // Mach-O 64-bit LE magic + cputype 0x01000007 (x86_64)
        let mut header = vec![0u8; 8];
        header[0..4].copy_from_slice(&[0xCF, 0xFA, 0xED, 0xFE]);
        header[4..8].copy_from_slice(&0x0100_0007u32.to_le_bytes());
        assert_eq!(detect_arch_from_header(&header), Some("x86_64"));
    }

    #[test]
    fn detect_arch_macho_aarch64() {
        let mut header = vec![0u8; 8];
        header[0..4].copy_from_slice(&[0xCF, 0xFA, 0xED, 0xFE]);
        header[4..8].copy_from_slice(&0x0100_000Cu32.to_le_bytes());
        assert_eq!(detect_arch_from_header(&header), Some("aarch64"));
    }

    fn make_pe_header(machine: u16) -> Vec<u8> {
        // "MZ" DOS header, e_lfanew at 0x3C pointing to a PE header at 0x40,
        // "PE\0\0" signature, then the COFF machine field.
        let mut header = vec![0u8; 0x48];
        header[0] = b'M';
        header[1] = b'Z';
        header[0x3C..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        header[0x40..0x44].copy_from_slice(b"PE\0\0");
        header[0x44..0x46].copy_from_slice(&machine.to_le_bytes());
        header
    }

    #[test]
    fn detect_arch_pe_x86_64() {
        assert_eq!(
            detect_arch_from_header(&make_pe_header(0x8664)),
            Some("x86_64")
        );
    }

    #[test]
    fn detect_arch_pe_aarch64() {
        assert_eq!(
            detect_arch_from_header(&make_pe_header(0xAA64)),
            Some("aarch64")
        );
    }

    #[test]
    fn detect_arch_pe_unknown_machine_returns_none() {
        // A valid PE container with an unrecognized machine must yield None so
        // the caller skips the check instead of reporting a false mismatch.
        assert_eq!(detect_arch_from_header(&make_pe_header(0xFFFF)), None);
    }

    #[test]
    fn detect_arch_elf_unknown_machine_returns_none() {
        let mut header = vec![0u8; 20];
        header[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        header[18] = 0xEE; // not a recognized e_machine
        header[19] = 0x00;
        assert_eq!(detect_arch_from_header(&header), None);
    }

    #[test]
    fn detect_arch_unknown_format() {
        let header = vec![0u8; 20]; // all zeros — not ELF or Mach-O
        assert_eq!(detect_arch_from_header(&header), None);
    }

    #[test]
    fn detect_arch_too_short() {
        let header = vec![0x7f, b'E', b'L', b'F']; // only 4 bytes
        assert_eq!(detect_arch_from_header(&header), None);
    }

    #[test]
    fn host_architecture_is_known() {
        assert!(
            host_architecture().is_some(),
            "host architecture should be detected on CI platforms"
        );
    }

    /// Build a gzip-compressed tar archive from `(path, bytes)` entries.
    fn make_tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write;

        let mut tar_buf = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_buf);
            for (name, bytes) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_size(bytes.len() as u64);
                header.set_mode(0o755);
                header.set_cksum();
                builder.append_data(&mut header, name, *bytes).unwrap();
            }
            builder.finish().unwrap();
        }

        let mut gz_buf = Vec::new();
        {
            let mut encoder = GzEncoder::new(&mut gz_buf, Compression::fast());
            encoder.write_all(&tar_buf).unwrap();
            encoder.finish().unwrap();
        }
        gz_buf
    }

    #[test]
    fn unpack_tar_gz_writes_main_binary() {
        let fake_binary = b"#!/bin/sh\necho neuro";
        let gz_buf = make_tar_gz(&[(main_binary_name(), fake_binary)]);

        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        unpack_tar_gz(&gz_buf, &staging).unwrap();

        let binary = locate_main_binary(&staging).unwrap();
        assert_eq!(std::fs::read(&binary).unwrap(), fake_binary);
        // Bare-archive case: nothing else should appear.
        assert!(!staging.join("web").exists());
    }

    #[test]
    fn unpack_tar_gz_extracts_full_tree() {
        let neuro = b"#!/bin/sh\necho neuro";
        let zerocode = b"#!/bin/sh\necho zerocode";
        let index = b"<!doctype html><title>dash</title>";
        let asset = b"console.log('app')";
        let companion_name = ZEROCODE_BINARY_NAME;
        let gz_buf = make_tar_gz(&[
            (main_binary_name(), neuro),
            (companion_name, zerocode),
            ("web/dist/index.html", index),
            ("web/dist/assets/app.js", asset),
        ]);

        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        unpack_tar_gz(&gz_buf, &staging).unwrap();

        let binary = locate_main_binary(&staging).unwrap();
        assert_eq!(std::fs::read(&binary).unwrap(), neuro);
        assert_eq!(
            std::fs::read(staging.join(companion_name)).unwrap(),
            zerocode
        );
        assert_eq!(
            std::fs::read(staging.join("web").join("dist").join("index.html")).unwrap(),
            index
        );
        assert_eq!(
            std::fs::read(staging.join("web").join("dist").join("assets/app.js")).unwrap(),
            asset,
            "nested web asset preserved"
        );
    }

    #[test]
    fn locate_main_binary_errors_on_missing_binary() {
        let gz_buf = make_tar_gz(&[("README.md", b"hello")]);

        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        unpack_tar_gz(&gz_buf, &staging).unwrap();

        let err = locate_main_binary(&staging).unwrap_err().to_string();
        assert!(
            err.contains("does not contain"),
            "should report missing binary: {err}"
        );
    }

    /// Regression for the historical `extract_tar_gz` traversal guard: the
    /// tar pipeline must refuse `../` entries end-to-end. We assert this at
    /// the *encoder* end — `tar::Builder::append_data` rejects a non-Normal
    /// path component before it ever reaches the wire. That guarantee plus
    /// `tar::Archive::unpack`'s symmetric refusal means no malicious archive
    /// can be both produced and unpacked through this stack. (The zip path
    /// is exercised via a crafted archive in `unpack_zip_refuses_path_traversal`
    /// because zip's encoder does not reject the same input.)
    #[test]
    fn tar_pipeline_refuses_path_traversal_at_encoder() {
        use std::io::Write;
        let mut tar_buf = Vec::new();
        let mut builder = tar::Builder::new(&mut tar_buf);
        let mut header = tar::Header::new_gnu();
        header.set_size(4);
        header.set_mode(0o644);
        header.set_cksum();
        let err = builder
            .append_data(&mut header, "../escape.txt", &b"evil"[..])
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Other);
        assert!(
            err.to_string().contains(".."),
            "tar encoder must refuse `..` entries: {err}"
        );
        // (Silence the unused-Write warning; the builder is consumed above.)
        let _ = &mut std::io::sink() as &mut dyn Write;
    }

    /// Build a ZIP archive from `(path, bytes)` entries.
    fn make_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::Write;

        let mut zip_buf = Vec::new();
        {
            let cursor = std::io::Cursor::new(&mut zip_buf);
            let mut writer = zip::ZipWriter::new(cursor);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (name, bytes) in entries {
                writer.start_file(*name, options).unwrap();
                writer.write_all(bytes).unwrap();
            }
            writer.finish().unwrap();
        }
        zip_buf
    }

    /// Regression: verify the zip unpacker writes the neuro.exe
    /// binary bytes from a minimal Windows ZIP release asset.
    #[test]
    fn unpack_zip_writes_neuro_exe() {
        let fake_exe = b"fake neuro windows binary content";
        let zip_buf = make_zip(&[("neuro.exe", fake_exe)]);

        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        unpack_zip(&zip_buf, &staging).unwrap();

        // locate_main_binary searches by platform-specific name; assert by
        // staging path to keep the test cross-platform.
        assert_eq!(std::fs::read(staging.join("neuro.exe")).unwrap(), fake_exe);
    }

    #[test]
    fn unpack_zip_finds_neuro_exe_in_subdirectory() {
        // Windows archive tools sometimes produce paths like
        // `neuro-v0.9/neuro.exe`. `locate_main_binary` walks the tree, so
        // a nested binary is still found.
        let fake_exe = b"neuro-exe-in-subdir";
        let zip_buf = make_zip(&[("neuro-v0.9/neuro.exe", fake_exe)]);

        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        unpack_zip(&zip_buf, &staging).unwrap();

        // We don't go through locate_main_binary here because its platform
        // gate hides neuro.exe on non-Windows hosts — assert the staged
        // path directly so the test runs everywhere CI does.
        assert_eq!(
            std::fs::read(staging.join("neuro-v0.9/neuro.exe")).unwrap(),
            fake_exe
        );
    }

    #[test]
    fn unpack_zip_extracts_full_tree() {
        let neuro = b"fake neuro.exe";
        let zerocode = b"fake zerocode.exe";
        let index = b"<!doctype html>";
        let zip_buf = make_zip(&[
            ("neuro.exe", neuro),
            ("zerocode.exe", zerocode),
            ("web/dist/index.html", index),
        ]);

        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        unpack_zip(&zip_buf, &staging).unwrap();

        assert_eq!(std::fs::read(staging.join("neuro.exe")).unwrap(), neuro);
        assert_eq!(
            std::fs::read(staging.join("zerocode.exe")).unwrap(),
            zerocode
        );
        assert_eq!(
            std::fs::read(staging.join("web").join("dist").join("index.html")).unwrap(),
            index
        );
    }

    /// `zip::ZipArchive::extract` uses `enclosed_name` internally and refuses
    /// to write entries that would escape the destination root.
    #[test]
    fn unpack_zip_refuses_path_traversal() {
        let zip_buf = make_zip(&[("neuro.exe", b"fake"), ("../escape.txt", b"evil")]);

        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        let _ = unpack_zip(&zip_buf, &staging);
        assert!(!tmp.path().join("escape.txt").exists());
    }

    #[tokio::test]
    async fn ensure_install_dir_writable_accepts_writable_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp.path().join("neuro");
        ensure_install_dir_writable(&exe).await.unwrap();
    }

    #[tokio::test]
    async fn ensure_install_dir_writable_rejects_missing_dir() {
        let exe = Path::new("/no-such-neuro-install-dir-9f1c/neuro");
        let err = ensure_install_dir_writable(exe)
            .await
            .unwrap_err()
            .to_string();
        // Assert on the install-directory path, which the message interpolates in
        // every locale, rather than the (now localized) "not writable" wording.
        assert!(err.contains("no-such-neuro-install-dir-9f1c"), "got: {err}");
    }

    #[tokio::test]
    async fn swap_binary_replaces_target_contents() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("neuro");
        let new = tmp.path().join("neuro_new");
        std::fs::write(&target, b"old binary").unwrap();
        std::fs::write(&new, b"new binary").unwrap();

        swap_binary(&new, &target).await.unwrap();

        assert_eq!(std::fs::read(&target).unwrap(), b"new binary");
    }

    #[tokio::test]
    async fn rollback_binary_restores_backup_contents() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("neuro");
        let backup = tmp.path().join("neuro.bak");
        std::fs::write(&target, b"broken binary").unwrap();
        std::fs::write(&backup, b"good binary").unwrap();

        rollback_binary(&backup, &target).await.unwrap();

        assert_eq!(std::fs::read(&target).unwrap(), b"good binary");
    }

    #[test]
    fn resolve_web_dist_target_prefers_binary_adjacent_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(bin_dir.join("web").join("dist")).unwrap();
        std::fs::write(bin_dir.join("web/dist/index.html"), b"<html>").unwrap();
        let exe = bin_dir.join("neuro");

        let target = resolve_web_dist_target(&exe, &[]);
        assert_eq!(target, bin_dir.join("web").join("dist"));
    }

    #[test]
    fn resolve_web_dist_target_falls_back_to_binary_adjacent_when_no_candidate_exists() {
        // No candidate directory contains index.html, so the resolver returns
        // the binary-adjacent path as the "write somewhere" fallback.
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp.path().join("bin").join("neuro");
        std::fs::create_dir_all(tmp.path().join("bin")).unwrap();

        let target = resolve_web_dist_target(&exe, &[]);
        // Fallback either lands on the binary-adjacent dir or on the platform
        // data dir, depending on whether `/usr/share/neurolabs/web/dist`
        // happens to exist on the runner. Both are acceptable; what matters is
        // it does not error.
        assert!(target.ends_with("web/dist"));
    }

    #[test]
    fn resolve_web_dist_target_ignores_host_dashboard_when_candidates_empty() {
        // A host that already has a dashboard installed must not divert the
        // resolver off the binary-adjacent target when the caller scopes host
        // candidates to none — the hermetic surface the unit tests rely on.
        let tmp = tempfile::tempdir().unwrap();
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let exe = bin_dir.join("neuro");

        // Stands in for the platform data dir on a host with an install.
        let host_dashboard = tmp.path().join("host-install").join("web").join("dist");
        std::fs::create_dir_all(&host_dashboard).unwrap();
        std::fs::write(host_dashboard.join("index.html"), b"host").unwrap();

        // With the host candidate injected, the scan still honors it.
        let diverted = resolve_web_dist_target(&exe, std::slice::from_ref(&host_dashboard));
        assert_eq!(diverted, host_dashboard);

        // With no host candidates, the host dashboard is ignored and the
        // resolver falls back to the binary-adjacent path.
        let hermetic = resolve_web_dist_target(&exe, &[]);
        assert_eq!(hermetic, bin_dir.join("web").join("dist"));
    }

    #[tokio::test]
    async fn install_web_dist_swaps_directory_dropping_removed_files() {
        // Verify the directory-swap semantics: a file present in the OLD
        // dashboard but absent from the NEW one must NOT survive the update.
        let tmp = tempfile::tempdir().unwrap();
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let exe = bin_dir.join("neuro");
        std::fs::write(&exe, b"neuro").unwrap();

        // Existing (old) dashboard: contains a stale file the new release drops.
        let old_dist = bin_dir.join("web").join("dist");
        std::fs::create_dir_all(&old_dist).unwrap();
        std::fs::write(old_dist.join("index.html"), b"OLD INDEX").unwrap();
        std::fs::write(old_dist.join("removed-in-new.txt"), b"stale").unwrap();

        // Staged (new) dashboard: only the new index.
        let staged_dist = tmp.path().join("staging").join("web").join("dist");
        std::fs::create_dir_all(&staged_dist).unwrap();
        std::fs::write(staged_dist.join("index.html"), b"NEW INDEX").unwrap();
        std::fs::write(staged_dist.join("brand-new.txt"), b"fresh").unwrap();

        let installed = install_web_dist(&staged_dist, &exe, &[]).await.unwrap();
        // Installs adjacent because old_dist already contains index.html.
        assert_eq!(installed, old_dist);
        assert_eq!(
            std::fs::read(installed.join("index.html")).unwrap(),
            b"NEW INDEX"
        );
        assert_eq!(
            std::fs::read(installed.join("brand-new.txt")).unwrap(),
            b"fresh"
        );
        assert!(
            !installed.join("removed-in-new.txt").exists(),
            "file removed in the new release must not linger in the installed tree"
        );
    }

    #[tokio::test]
    async fn swap_file_replaces_target() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("zerocode");
        std::fs::write(&target, b"old zerocode").unwrap();
        let new = tmp.path().join("staging").join("zerocode");
        std::fs::create_dir_all(new.parent().unwrap()).unwrap();
        std::fs::write(&new, b"new zerocode").unwrap();

        swap_file(&new, &target).await.unwrap();

        assert_eq!(std::fs::read(&target).unwrap(), b"new zerocode");
    }

    #[tokio::test]
    async fn install_companion_artifacts_swaps_top_level_siblings() {
        // The companion-artifact loop swaps every top-level file that is on
        // the explicit `KNOWN_COMPANION_FILES` allowlist (currently
        // `zerocode` / `zerocode.exe`) — and only those. The main binary is
        // handled earlier by the transactional `swap_binary` path; unknown
        // top-level files are covered by the sibling test below.
        let tmp = tempfile::tempdir().unwrap();
        let bin_dir = tmp.path().join("bin");
        let companion_name = ZEROCODE_BINARY_NAME;
        std::fs::create_dir_all(&bin_dir).unwrap();
        let exe = bin_dir.join(main_binary_name());
        std::fs::write(&exe, b"neuro").unwrap();
        std::fs::write(bin_dir.join(companion_name), b"old zerocode").unwrap();

        let staging = tmp.path().join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        // Main binary lives in the staged tree but must NOT be re-swapped here
        // (it was already handled by the transactional `swap_binary` path).
        std::fs::write(staging.join(main_binary_name()), b"new neuro").unwrap();
        std::fs::write(staging.join(companion_name), b"new zerocode").unwrap();

        install_companion_artifacts(&staging, &exe, &[]).await;

        // zerocode swapped in.
        let expected_zerocode = bin_dir.join(companion_name);
        assert_eq!(std::fs::read(&expected_zerocode).unwrap(), b"new zerocode");
        // Main binary must be unchanged by the companion pass.
        assert_eq!(std::fs::read(&exe).unwrap(), b"neuro");
    }

    /// An unknown top-level *file* in the archive (anything not on
    /// `KNOWN_COMPANION_FILES`) must be skipped — the updater warns rather
    /// than blindly installing it — so a compromised or forged release cannot
    /// use the browser-triggered self-upgrade path to introduce an
    /// arbitrarily-named file next to the running binary. This is symmetric
    /// with `install_companion_artifacts_skips_unknown_top_level_directories`.
    #[tokio::test]
    async fn install_companion_artifacts_skips_unknown_top_level_files() {
        let tmp = tempfile::tempdir().unwrap();
        let bin_dir = tmp.path().join("bin");
        let companion_name = ZEROCODE_BINARY_NAME;
        std::fs::create_dir_all(&bin_dir).unwrap();
        let exe = bin_dir.join(main_binary_name());
        std::fs::write(&exe, b"neuro").unwrap();

        let staging = tmp.path().join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        // Known companion — must be installed.
        std::fs::write(staging.join(companion_name), b"new zerocode").unwrap();
        // Unknown top-level file — must NOT be installed. This is the
        // defense-in-depth surface: a forged release cannot smuggle a
        // `zerodash`, `.bashrc`, `evil.so`, etc. next to `neuro` just by
        // naming it in its own archive.
        std::fs::write(staging.join("zerodash"), b"unknown artifact").unwrap();

        install_companion_artifacts(&staging, &exe, &[]).await;

        // Known companion installed.
        assert_eq!(
            std::fs::read(bin_dir.join(companion_name)).unwrap(),
            b"new zerocode"
        );
        // Unknown sibling NOT installed.
        assert!(
            !bin_dir.join("zerodash").exists(),
            "unknown top-level file must not be installed; got it under {}",
            bin_dir.display()
        );
    }

    /// An unknown top-level directory in the archive (anything other than
    /// `web/`) must be skipped — the updater warns rather than guessing where
    /// to install it — while sibling files and the `web/dist` swap continue
    /// to work normally.
    #[tokio::test]
    async fn install_companion_artifacts_skips_unknown_top_level_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let bin_dir = tmp.path().join("bin");
        let companion_name = ZEROCODE_BINARY_NAME;
        std::fs::create_dir_all(&bin_dir).unwrap();
        let exe = bin_dir.join(main_binary_name());
        std::fs::write(&exe, b"neuro").unwrap();

        let staging = tmp.path().join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join(companion_name), b"new zerocode").unwrap();
        // An unknown directory (a future layout, a mispackaged release, …).
        std::fs::create_dir_all(staging.join("themes").join("dark")).unwrap();
        std::fs::write(staging.join("themes/dark/index.css"), b"body{}").unwrap();
        // And the known `web/dist` tree, to confirm the rest of the pipeline
        // still runs after the unknown-directory branch.
        std::fs::create_dir_all(staging.join("web").join("dist")).unwrap();
        std::fs::write(staging.join("web/dist/index.html"), b"NEW INDEX").unwrap();

        install_companion_artifacts(&staging, &exe, &[]).await;

        // Known artifacts installed.
        assert_eq!(
            std::fs::read(bin_dir.join(companion_name)).unwrap(),
            b"new zerocode"
        );
        assert_eq!(
            std::fs::read(bin_dir.join("web/dist/index.html")).unwrap(),
            b"NEW INDEX"
        );
        // Unknown directory NOT silently materialized next to the binary.
        assert!(
            !bin_dir.join("themes").exists(),
            "unknown top-level directory must not be installed; got it under {}",
            bin_dir.display()
        );
    }

    #[tokio::test]
    async fn sweep_update_residue_cleans_files_and_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path();
        // Simulate residue left by previous PIDs.
        std::fs::write(parent.join(".zerocode.update-99998"), b"stale tmp").unwrap();
        std::fs::write(parent.join(".zerocode.update-old-99997"), b"stale old").unwrap();
        let stale_dir = parent.join(".dist.update-old-99996");
        std::fs::create_dir_all(stale_dir.join("assets")).unwrap();
        std::fs::write(stale_dir.join("index.html"), b"old").unwrap();
        std::fs::write(stale_dir.join("assets/app.js"), b"old").unwrap();
        // A file that does NOT match the prefix — must survive.
        std::fs::write(parent.join("zerocode"), b"live").unwrap();

        sweep_update_residue(parent, "zerocode").await;
        sweep_update_residue(parent, "dist").await;

        assert!(!parent.join(".zerocode.update-99998").exists());
        assert!(!parent.join(".zerocode.update-old-99997").exists());
        assert!(!stale_dir.exists());
        assert_eq!(std::fs::read(parent.join("zerocode")).unwrap(), b"live");
    }

    #[tokio::test]
    async fn swap_file_cleans_up_residue_from_earlier_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let target = dir.join("zerocode");
        std::fs::write(&target, b"old").unwrap();
        // Pretend a previous update left a sidelined file (e.g. because the
        // old process was still running and the file was locked).
        std::fs::write(dir.join(".zerocode.update-old-99999"), b"stale").unwrap();

        let new = dir.join("new-zerocode");
        std::fs::write(&new, b"new").unwrap();
        swap_file(&new, &target).await.unwrap();

        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        // The stale sidelined file from the previous run must be swept.
        assert!(
            !dir.join(".zerocode.update-old-99999").exists(),
            "swap_file must sweep residue from previous runs"
        );
    }

    #[tokio::test]
    async fn install_web_dist_cleans_up_residue_from_earlier_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let exe = bin_dir.join("neuro");
        std::fs::write(&exe, b"neuro").unwrap();

        // Existing dashboard.
        let old_dist = bin_dir.join("web").join("dist");
        std::fs::create_dir_all(&old_dist).unwrap();
        std::fs::write(old_dist.join("index.html"), b"OLD").unwrap();

        // Residue from a previous run (sidelined dir that couldn't be removed).
        let stale = bin_dir.join("web").join(".dist.update-old-99999");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("index.html"), b"ancient").unwrap();

        // Staged new dashboard.
        let staged_dist = tmp.path().join("staging").join("web").join("dist");
        std::fs::create_dir_all(&staged_dist).unwrap();
        std::fs::write(staged_dist.join("index.html"), b"NEW").unwrap();

        let installed = install_web_dist(&staged_dist, &exe, &[]).await.unwrap();

        assert_eq!(std::fs::read(installed.join("index.html")).unwrap(), b"NEW");
        // Previous-run sidelined directory must be swept.
        assert!(
            !stale.exists(),
            "install_web_dist must sweep residue from previous runs"
        );
    }

    #[cfg(windows)]
    mod windows_runtime_tests {
        use super::*;
        use std::path::{Path, PathBuf};
        use std::process::{Child, Command, Output, Stdio};
        use std::time::{Duration, Instant};

        const CHILD_ENV: &str = "NEURO_WINDOWS_UPDATE_RUNTIME_TEST_CHILD";
        const READY_ENV: &str = "NEURO_WINDOWS_UPDATE_RUNTIME_TEST_READY";
        const RELEASE_ENV: &str = "NEURO_WINDOWS_UPDATE_RUNTIME_TEST_RELEASE";
        const CHILD_TEST: &str =
            "commands::update::tests::windows_runtime_tests::windows_update_runtime_child";
        const POLL_INTERVAL: Duration = Duration::from_millis(10);
        const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

        struct LockedTestExecutable {
            child: Option<Child>,
            ready: PathBuf,
            release: PathBuf,
        }

        impl LockedTestExecutable {
            fn spawn(executable: &Path, marker_dir: &Path, label: &str) -> Self {
                let ready = marker_dir.join(format!("{label}.ready"));
                let release = marker_dir.join(format!("{label}.release"));
                let child = Command::new(executable)
                    .arg(CHILD_TEST)
                    .arg("--exact")
                    .arg("--test-threads=1")
                    .env(CHILD_ENV, "1")
                    .env(READY_ENV, &ready)
                    .env(RELEASE_ENV, &release)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap_or_else(|error| {
                        panic!("failed to spawn locked test executable {executable:?}: {error}")
                    });
                Self {
                    child: Some(child),
                    ready,
                    release,
                }
            }

            fn pid(&self) -> u32 {
                self.child
                    .as_ref()
                    .expect("locked test executable must be running")
                    .id()
            }

            fn wait_ready(&mut self) {
                let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
                loop {
                    if self.ready.is_file() {
                        return;
                    }
                    let child_status = self
                        .child
                        .as_mut()
                        .expect("locked test executable child is still present")
                        .try_wait();
                    match child_status {
                        Ok(Some(status)) => {
                            self.fail(format!(
                                "locked test executable exited before ready: {status}"
                            ));
                        }
                        Err(error) => {
                            self.fail(format!(
                                "failed to poll locked test executable before ready: {error}"
                            ));
                        }
                        Ok(None) => {}
                    }
                    if Instant::now() >= deadline {
                        self.fail("timed out waiting for locked test executable readiness".into());
                    }
                    std::thread::sleep(POLL_INTERVAL);
                }
            }

            fn release_and_wait(mut self) {
                std::fs::write(&self.release, b"release").unwrap_or_else(|error| {
                    panic!(
                        "failed to write child release marker {:?}: {error}",
                        self.release
                    )
                });
                let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
                loop {
                    let child_status = self
                        .child
                        .as_mut()
                        .expect("locked test executable child is still present")
                        .try_wait();
                    match child_status {
                        Ok(Some(status)) => {
                            let child = self.child.take().unwrap();
                            let output = child
                                .wait_with_output()
                                .expect("failed to collect locked test executable output");
                            assert!(
                                output.status.success(),
                                "locked test executable exited unsuccessfully ({status}): {}",
                                child_output(&output)
                            );
                            return;
                        }
                        Err(error) => {
                            self.fail(format!("failed to poll released test executable: {error}"));
                        }
                        Ok(None) => {}
                    }
                    if Instant::now() >= deadline {
                        self.fail("timed out waiting for released test executable".into());
                    }
                    std::thread::sleep(POLL_INTERVAL);
                }
            }

            fn fail(&mut self, reason: String) -> ! {
                let mut child = self
                    .child
                    .take()
                    .expect("locked test executable child exists");
                let _ = child.kill();
                let details = match child.wait_with_output() {
                    Ok(output) => child_output(&output),
                    Err(error) => format!("failed to collect child output: {error}"),
                };
                panic!("{reason}; {details}");
            }
        }

        impl Drop for LockedTestExecutable {
            fn drop(&mut self) {
                if let Some(mut child) = self.child.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }

        fn child_output(output: &Output) -> String {
            format!(
                "stdout: {}; stderr: {}",
                String::from_utf8_lossy(&output.stdout).trim(),
                String::from_utf8_lossy(&output.stderr).trim()
            )
        }

        fn copy_current_test_executable(destination: &Path) {
            let source = std::env::current_exe().expect("resolve current test executable");
            std::fs::copy(&source, destination).unwrap_or_else(|error| {
                panic!("copy current test executable to {destination:?}: {error}")
            });
        }

        fn sidecar_path_for_pid(target: &Path, pid: u32, suffix: &str) -> PathBuf {
            let mut name = target.file_name().unwrap_or_default().to_os_string();
            name.push(format!(".{pid}.{suffix}"));
            target.with_file_name(name)
        }

        #[test]
        fn windows_update_runtime_child() {
            if std::env::var(CHILD_ENV).ok().as_deref() != Some("1") {
                return;
            }
            let ready = PathBuf::from(
                std::env::var_os(READY_ENV).expect("child ready marker path must be configured"),
            );
            let release = PathBuf::from(
                std::env::var_os(RELEASE_ENV)
                    .expect("child release marker path must be configured"),
            );
            std::fs::write(&ready, b"ready").expect("write child ready marker");

            let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
            while !release.is_file() {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for child release marker {:?}",
                    release
                );
                std::thread::sleep(POLL_INTERVAL);
            }
        }

        #[tokio::test]
        async fn windows_swap_binary_handles_locked_sidecars() {
            let tmp = tempfile::tempdir().unwrap();
            let target = tmp.path().join("neuro.exe");
            let preexisting_seed = tmp.path().join("preexisting.exe");
            copy_current_test_executable(&target);
            copy_current_test_executable(&preexisting_seed);

            let mut target_child = LockedTestExecutable::spawn(&target, tmp.path(), "target");
            target_child.wait_ready();
            let mut preexisting_child =
                LockedTestExecutable::spawn(&preexisting_seed, tmp.path(), "preexisting");
            preexisting_child.wait_ready();

            let parent_sidecar = sidecar_path(&target, "old");
            assert_eq!(
                parent_sidecar,
                sidecar_path_for_pid(&target, std::process::id(), "old"),
                "production sidecar must include the current process ID"
            );
            let preexisting_sidecar = sidecar_path_for_pid(&target, preexisting_child.pid(), "old");
            assert_ne!(
                parent_sidecar, preexisting_sidecar,
                "parent sidecar must not collide with a sidecar from another process"
            );
            std::fs::rename(&preexisting_seed, &preexisting_sidecar).unwrap();

            let new = tmp.path().join("replacement.bin");
            std::fs::write(&new, b"replacement bytes").unwrap();
            swap_binary(&new, &target).await.unwrap();

            assert_eq!(std::fs::read(&target).unwrap(), b"replacement bytes");
            assert!(
                parent_sidecar.is_file(),
                "running target must leave its parent sidecar in place"
            );
            assert!(
                preexisting_sidecar.is_file(),
                "running pre-existing sidecar must survive the sweep"
            );

            target_child.release_and_wait();
            preexisting_child.release_and_wait();
            sweep_stale_sidecars(&target).await;

            assert!(!parent_sidecar.exists());
            assert!(!preexisting_sidecar.exists());
        }

        #[tokio::test]
        async fn windows_swap_failure_restores_then_rolls_back_locked_target() {
            let tmp = tempfile::tempdir().unwrap();
            let target = tmp.path().join("neuro.exe");
            copy_current_test_executable(&target);
            let original = std::fs::read(&target).unwrap();
            let backup = tmp.path().join("neuro.bak");
            std::fs::write(&backup, b"backup bytes").unwrap();
            let missing = tmp.path().join("missing.exe");

            let mut target_child = LockedTestExecutable::spawn(&target, tmp.path(), "rollback");
            target_child.wait_ready();

            assert!(swap_binary(&missing, &target).await.is_err());
            assert_eq!(std::fs::read(&target).unwrap(), original);
            assert!(!sidecar_path(&target, "old").exists());

            let rollback_sidecar = sidecar_path(&target, "rollback-old");
            rollback_binary(&backup, &target).await.unwrap();
            assert_eq!(std::fs::read(&target).unwrap(), b"backup bytes");
            assert!(
                rollback_sidecar.is_file(),
                "rollback residue must remain while the original image is mapped"
            );

            target_child.release_and_wait();
            sweep_stale_sidecars(&target).await;
            assert!(!rollback_sidecar.exists());
        }
    }
}
