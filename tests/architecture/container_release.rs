//! Release invariants for published container variants and scheduled scans.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
};

fn workflow(name: &str) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    fs::read_to_string(root.join(".github/workflows").join(name))
        .unwrap_or_else(|error| panic!("failed to read {name}: {error}"))
}

fn repository_file(name: &str) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    fs::read_to_string(root.join(name))
        .unwrap_or_else(|error| panic!("failed to read {name}: {error}"))
}

fn builder_stage<'a>(containerfile: &'a str, name: &str) -> &'a str {
    let builder = containerfile
        .split_once(" AS builder")
        .and_then(|(_, builder)| {
            builder
                .strip_prefix("\r\n")
                .or_else(|| builder.strip_prefix('\n'))
        })
        .unwrap_or_else(|| panic!("{name} must define a builder stage"));
    builder.split("\nFROM ").next().unwrap_or(builder)
}

fn top_level_job<'a>(workflow: &'a str, name: &str) -> &'a str {
    let marker = format!("\n  {name}:\n");
    let (_, rest) = workflow
        .split_once(&marker)
        .unwrap_or_else(|| panic!("workflow must contain the {name} job"));
    let end = rest
        .match_indices("\n  ")
        .find_map(|(offset, _)| {
            let line = rest[offset + 1..].lines().next()?;
            (line.starts_with("  ")
                && !line.starts_with("    ")
                && !line.trim_start().starts_with('#')
                && line.trim_end().ends_with(':'))
            .then_some(offset)
        })
        .unwrap_or(rest.len());
    &rest[..end]
}

fn workflow_step<'a>(job: &'a str, name: &str) -> &'a str {
    let marker = format!("\n      - name: {name}\n");
    let (_, rest) = job
        .split_once(&marker)
        .unwrap_or_else(|| panic!("workflow job must contain the {name} step"));
    let end = rest.find("\n      - ").unwrap_or(rest.len());
    &rest[..end]
}

fn source_matrix_rows(workflow: &str) -> Vec<serde_json::Value> {
    let branch = workflow
        .split_once("          else\n            prebuilt_images=true\n")
        .map(|(_, branch)| branch)
        .expect("Docker workflow must define the full source-image matrix branch");
    let branch = branch
        .split_once("          echo \"prebuilt_images=$prebuilt_images\"")
        .map(|(branch, _)| branch)
        .expect("Docker workflow must publish the generated source-image matrix");

    let matrix_json = branch
        .split_once("source_matrix='")
        .and_then(|(_, value)| value.split_once('\''))
        .map(|(value, _)| value)
        .expect("full source-image branch must initialize source_matrix as JSON");
    let matrix: serde_json::Value =
        serde_json::from_str(matrix_json).expect("source_matrix must contain valid JSON");
    let mut rows = matrix["include"]
        .as_array()
        .expect("source_matrix must contain an include array")
        .clone();

    let mut additions = branch;
    while let Some((_, rest)) = additions.split_once(".include += ") {
        let mut stream = serde_json::Deserializer::from_str(rest).into_iter::<serde_json::Value>();
        let addition = stream
            .next()
            .expect("matrix append must contain JSON")
            .expect("matrix append must contain valid JSON");
        rows.extend(
            addition
                .as_array()
                .expect("matrix append must contain a JSON array")
                .iter()
                .cloned(),
        );
        additions = &rest[stream.byte_offset()..];
    }

    rows
}

fn mount_option<'a>(mount: &'a str, names: &[&str]) -> Option<&'a str> {
    mount
        .split(',')
        .filter_map(|option| option.split_once('='))
        .find_map(|(name, value)| names.contains(&name).then_some(value))
}

fn cargo_cache_mounts(containerfile: &str) -> Vec<(&str, Option<&str>)> {
    containerfile
        .lines()
        .flat_map(|line| {
            line.split_whitespace().filter_map(move |token| {
                let mount = token.strip_prefix("--mount=")?;
                if mount_option(mount, &["type"]) != Some("cache") {
                    return None;
                }

                let target = mount_option(mount, &["target", "dst", "destination"])?;
                matches!(target, "/root/.cargo/registry" | "/root/.cargo/git")
                    .then(|| (line.trim(), mount_option(mount, &["sharing"])))
            })
        })
        .collect()
}

/// Digest shape, mirroring `xtask::generate::container_base::valid_digest`.
fn has_pinned_digest(image_ref: &str) -> bool {
    image_ref
        .split_once("@sha256:")
        .is_some_and(|(_, hex)| hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit()))
}

/// The image a `FROM` names, skipping flags such as `--platform=$BUILDPLATFORM`.
/// The image is the first non-flag token, so the trailing `AS <stage>` is past it.
fn from_image_ref(line: &str) -> Option<&str> {
    let mut tokens = line.split_whitespace();
    if !tokens.next()?.eq_ignore_ascii_case("FROM") {
        return None;
    }
    tokens.find(|token| !token.starts_with("--"))
}

/// The stage a `FROM ... AS <stage>` declares.
fn from_stage_name(line: &str) -> Option<&str> {
    let mut after_as = line
        .split_whitespace()
        .skip_while(|token| !token.eq_ignore_ascii_case("AS"));
    after_as.next()?;
    after_as.next()
}

/// `FROM` references that are neither an earlier build stage nor pinned to a
/// digest — directly, or through an `ARG` declared in the same file.
fn unpinned_base_images(dockerfile: &str) -> Vec<&str> {
    let args: HashMap<&str, &str> = dockerfile
        .lines()
        .filter_map(|line| line.trim().strip_prefix("ARG "))
        .filter_map(|declaration| declaration.split_once('='))
        .map(|(name, value)| (name.trim(), value.trim()))
        .collect();

    let mut stages: HashSet<&str> = HashSet::new();
    let mut unpinned = Vec::new();

    for line in dockerfile.lines() {
        let Some(image_ref) = from_image_ref(line) else {
            continue;
        };

        // An undeclared `${ARG}` resolves to nothing, which is not pinned.
        let resolved = image_ref
            .strip_prefix("${")
            .and_then(|name| name.strip_suffix('}'))
            .map_or(image_ref, |name| {
                args.get(name).copied().unwrap_or_default()
            });

        if !stages.contains(image_ref) && !has_pinned_digest(resolved) {
            unpinned.push(image_ref);
        }

        if let Some(stage) = from_stage_name(line) {
            stages.insert(stage);
        }
    }

    unpinned
}

#[test]
fn manual_stable_release_calls_container_matrix_at_release_tag() {
    let release = workflow("release-stable-manual.yml");
    let matrix_job = top_level_job(&release, "docker-matrix");

    for required in [
        "needs: [validate, publish, docker]",
        "github.event_name == 'workflow_dispatch'",
        "needs.publish.result == 'success'",
        "needs.docker.result == 'success'",
        "uses: ./.github/workflows/docker-publish.yml",
        "release_ref: ${{ needs.validate.outputs.tag }}",
    ] {
        assert!(
            matrix_job.contains(required),
            "Docker matrix call is missing release invariant: {required}"
        );
    }
    assert!(
        !matrix_job.contains("secrets: inherit"),
        "Docker matrix call must not inherit unrelated release secrets"
    );
    let permissions = matrix_job
        .split_once("\n    permissions:\n")
        .expect("Docker matrix call must declare scoped permissions")
        .1
        .trim();
    assert_eq!(
        permissions,
        "contents: read\n      packages: write\n      id-token: write\n      security-events: write",
        "Docker matrix call permissions must remain minimal and complete"
    );

    let publisher = workflow("docker-publish.yml");
    assert!(
        publisher.contains("push:\n    tags:\n      - \"v*\"")
            && publisher.contains("workflow_call:")
            && publisher.contains("release_ref:")
            && publisher.contains("workflow_dispatch:"),
        "Docker Publish must keep tag-push, reusable, and manual entry points"
    );
    let matrix = top_level_job(&publisher, "matrix");
    let guard = matrix.find("id: resolve\n").unwrap();
    let checkout = matrix.find("uses: actions/checkout@").unwrap();
    assert!(guard < checkout, "resolve the tag before fetching source");
    assert!(matrix.contains("ref: ${{ steps.resolve.outputs.source_ref }}"));
    assert!(matrix.contains("source_sha: ${{ steps.read.outputs.source_sha }}"));
    for job_id in ["publish", "publish-relay"] {
        let job = top_level_job(&publisher, job_id);
        assert!(job.contains("\n    needs: [matrix]\n"));
        assert!(job.contains("ref: ${{ needs.matrix.outputs.source_sha }}"));
        assert!(job.contains("SOURCE_SHA: ${{ needs.matrix.outputs.source_sha }}"));
        assert!(job.contains("ZEROCLAW_BUILD_ID=${{ steps.srcsha.outputs.sha }}"));
        assert!(job.contains("needs.matrix.outputs.floating == 'build'"));
        let sign = job.find("cosign sign --yes").unwrap();
        let promote = job
            .find("if: needs.matrix.outputs.floating == 'promote'")
            .unwrap();
        assert!(sign < promote, "sign before moving a manual floating tag");
    }
}

#[test]
fn docker_hub_receives_copies_of_published_images_not_rebuilds() {
    let publisher = workflow("docker-publish.yml");
    let copy_call = top_level_job(&publisher, "docker-hub");
    for required in [
        "\n    needs: [publish, publish-relay]\n",
        // The copy script refuses a prerelease tag, which Docker Publish builds.
        "\n    if: ${{ !cancelled() && github.repository == 'zeroclaw-labs/zeroclaw' && (inputs.push || github.event_name == 'push') && startsWith(inputs.release_ref || github.ref_name, 'v') && !contains(inputs.release_ref || github.ref_name, '-') }}\n",
        "uses: ./.github/workflows/docker-hub-mirror.yml",
        "release_ref: ${{ inputs.release_ref || github.ref_name }}",
        "\n    permissions:\n      contents: read\n    secrets:\n      DOCKERHUB_TOKEN: ${{ secrets.DOCKERHUB_TOKEN }}",
    ] {
        assert!(
            copy_call.contains(required),
            "Docker Publish's Docker Hub call is missing invariant: {required}"
        );
    }

    // The release passes Docker Publish exactly one secret, by name.
    let release = workflow("release-stable-manual.yml");
    let matrix_job = top_level_job(&release, "docker-matrix");
    assert!(
        matrix_job.contains("secrets:\n      DOCKERHUB_TOKEN: ${{ secrets.DOCKERHUB_TOKEN }}\n"),
        "the release must pass the Docker Hub token on to Docker Publish by name"
    );
    assert_eq!(
        matrix_job.matches("secrets.").count(),
        1,
        "the release must pass Docker Publish no secret but the Docker Hub token"
    );

    // A pushed tag runs Docker Publish beside the release, so that copy can
    // miss the default and Debian images. The release copies once they exist.
    let tag_push_copy = top_level_job(&release, "docker-hub");
    for required in [
        "\n    needs: [validate, docker]\n",
        "\n    if: ${{ !cancelled() && github.event_name == 'push' && needs.docker.result == 'success' }}\n",
        "uses: ./.github/workflows/docker-hub-mirror.yml",
        "release_ref: ${{ needs.validate.outputs.tag }}",
        "\n    permissions:\n      contents: read\n    secrets:\n      DOCKERHUB_TOKEN: ${{ secrets.DOCKERHUB_TOKEN }}",
    ] {
        assert!(
            tag_push_copy.contains(required),
            "the tag-push release's Docker Hub call is missing invariant: {required}"
        );
    }

    for (caller, job) in [
        ("Docker Publish", &copy_call),
        ("the release", &tag_push_copy),
    ] {
        assert_eq!(
            job.matches("secrets.").count(),
            1,
            "{caller} must pass the Docker Hub copy no secret but its token"
        );
    }

    let mirror = workflow("docker-hub-mirror.yml");
    let copy_job = top_level_job(&mirror, "mirror");
    for required in [
        "environment:\n      name: docker-hub",
        "if: github.repository == 'zeroclaw-labs/zeroclaw'",
        "bash scripts/ci/mirror_release_to_dockerhub.sh \"${RELEASE_REF}\" --push",
    ] {
        assert!(
            copy_job.contains(required),
            "Docker Hub copy job is missing invariant: {required}"
        );
    }
    assert!(
        mirror.contains("permissions:\n  contents: read\n\njobs:"),
        "Docker Hub copy needs read access to the repository only"
    );
    // The script reads GHCR's floating tags and then writes what it read. Two
    // overlapping copies could therefore move a Docker Hub tag back, so every
    // copy shares one group that is not keyed by release or by caller.
    assert!(
        copy_job.contains(
            "\n    concurrency:\n      group: ${{ inputs.push && 'docker-hub-mirror' || format('docker-hub-mirror-dry-run-{0}', github.run_id) }}\n      cancel-in-progress: false\n      queue: max\n"
        ),
        "every Docker Hub copy must share one group that neither cancels nor drops a waiting copy"
    );
    assert_eq!(
        mirror.matches("concurrency:").count(),
        1,
        "a second concurrency group could let Docker Hub copies overlap"
    );
    assert!(
        !copy_job.contains("\n    needs:"),
        "the copy plan must be read inside the shared group, not passed in from an earlier job"
    );
    let dispatch = mirror
        .split_once("\n  workflow_dispatch:\n")
        .expect("Docker Hub copy must be dispatchable")
        .1;
    assert!(
        dispatch.contains(
            "      push:\n        description: \"Copy to Docker Hub; leave off to print the plan\"\n        required: false\n        type: boolean\n        default: false\n"
        ),
        "a manual Docker Hub copy must default to printing the plan"
    );
    for forbidden in ["docker/build-push-action", "cosign sign", "packages: write"] {
        assert!(
            !mirror.contains(forbidden),
            "Docker Hub copy must not build, sign or publish to GHCR: found {forbidden}"
        );
    }

    let script = repository_file("scripts/ci/mirror_release_to_dockerhub.sh");
    assert!(
        script.contains(
            "cosign copy --force \"${source_registry}/${source}@${digest}\" \"${dest_registry}/${dest}:${tag}\""
        ),
        "Docker Hub must receive each image by digest, with its signatures"
    );
}

#[test]
fn scheduled_trivy_verifies_published_tag_before_scan() {
    let scheduled = workflow("trivy-scheduled.yml");
    let scan_job = top_level_job(&scheduled, "scan");
    let preflight = scan_job
        .find("- name: Verify published image exists")
        .expect("scheduled Trivy must contain an image-existence preflight");
    let scan = scan_job
        .find("- name: Scan ${{ matrix.stem }} with Trivy")
        .expect("scheduled Trivy scan step must exist");

    assert!(
        preflight < scan,
        "scheduled Trivy must verify the published image before scanner setup"
    );
    for required in [
        "IMAGE_REF: ${{ env.REGISTRY }}/${{ env.IMAGE }}:${{ matrix.floating_tag }}",
        "docker manifest inspect \"$IMAGE_REF\"",
        "manifest unknown|no such manifest|not found",
        "Expected published image $IMAGE_REF",
        "Image inspection failed",
        "Docker Publish release job",
        "strategy:\n      fail-fast: false",
        "- stem: dist\n            floating_tag: dist",
        "- stem: default-features\n            floating_tag: default-features",
        "- name: Upload Trivy SARIF to GitHub Security tab",
        "category: trivy-${{ matrix.stem }}",
    ] {
        assert!(
            scan_job.contains(required),
            "scheduled Trivy preflight is missing invariant: {required}"
        );
    }
    assert_eq!(
        scan_job
            .matches("if: always() && hashFiles('trivy-results.sarif') != ''")
            .count(),
        2,
        "artifact and Security tab SARIF uploads must both be guarded per matrix leg"
    );
    assert!(
        !scheduled.contains("\n  upload-sarif:\n"),
        "each scan matrix leg must upload its own SARIF result independently"
    );
}

#[test]
fn root_compose_publishes_on_host_loopback_by_default() {
    let compose = repository_file("docker-compose.yml");
    let required_overrides =
        "- ZEROCLAW_gateway__host=0.0.0.0\n      - ZEROCLAW_gateway__allow_public_bind=true";

    assert!(
        compose.contains(required_overrides),
        "Compose must keep the non-loopback gateway host beside its public-bind acknowledgement"
    );
    // The in-container listener is 0.0.0.0, and `allow_public_bind` only
    // silences a startup warning rather than refusing a public bind, so the
    // `ports:` mapping is the only enforced host-side boundary. Default it to
    // loopback: a persisted `require_pairing = false` config answers
    // unauthenticated requests on /webhook, /api/config, and /api/browse.
    assert!(
        compose.contains("${HOST_PORT:-127.0.0.1:42617}:${ZEROCLAW_GATEWAY_PORT:-42617}"),
        "Compose must publish the gateway port on host loopback by default"
    );
}

#[test]
fn compose_smoke_proves_override_precedence_through_the_published_port() {
    let workflow = workflow("docker-image-pr.yml");
    let smoke = repository_file("scripts/ci/smoke_docker_compose.sh");

    for required in [
        "- docker-compose.yml",
        "- scripts/ci/smoke_docker_compose.sh",
        "matrix: ${{ fromJSON(needs.changes.outputs.source_matrix) }}",
        "\"gateway_smoke\":true",
        "load: ${{ matrix.gateway_smoke || (matrix.dockerfile == 'Dockerfile.alpine' && matrix.platform == 'linux/amd64' && !matrix.cargo_flags) }}",
        "if: matrix.gateway_smoke",
        "run: bash scripts/ci/smoke_docker_compose.sh",
    ] {
        assert!(
            workflow.contains(required),
            "Docker image PR workflow is missing Compose smoke invariant: {required}"
        );
    }

    for required in [
        "host = \"127.0.0.1\"",
        "HOST_PORT=\"127.0.0.1:${requested_host_port}\"",
        "port zeroclaw 42617",
        "http://127.0.0.1:${published_port}/health",
        ":/zeroclaw-data/.zeroclaw/config.toml:ro",
    ] {
        assert!(
            smoke.contains(required),
            "Compose smoke test is missing published-port invariant: {required}"
        );
    }

    // The fixture must stay observably different from the image's baked
    // config, and the probe must assert that difference. Otherwise a lost
    // config bind lets the baked `[::]` listener answer the same /health and
    // the smoke passes while proving nothing about override precedence.
    assert!(
        smoke.contains("require_pairing = true"),
        "Compose smoke fixture must differ from the baked require_pairing=false config"
    );
    assert!(
        smoke.contains(r#"grep -q '"require_pairing":[[:space:]]*true'"#),
        "Compose smoke must assert the fixture's require_pairing in the health payload"
    );
    assert!(
        smoke.contains(r#"published_address="${published%:*}""#)
            && smoke.contains(r#"if [[ "$published_address" != "127.0.0.1" ]]"#),
        "Compose smoke must assert the resolved publication address, not only the port"
    );
}

#[test]
fn shell_free_release_image_smoke_stays_wired_and_selected() {
    let workflow = workflow("docker-image-pr.yml");
    let dockerfile = repository_file("Dockerfile");
    let smoke = repository_file("scripts/ci/smoke_release_image_no_shell.sh");

    // The smoke only means something against the shell-free stage: the last
    // stage of the root Dockerfile must stay the distroless release image.
    let last_stage = dockerfile
        .lines()
        .rev()
        .find(|line| line.starts_with("FROM "))
        .expect("Dockerfile must define stages");
    assert!(
        last_stage.contains("ZEROCLAW_BASE_DISTROLESS") && last_stage.ends_with(" AS release"),
        "the root Dockerfile's last stage must stay the distroless release image: {last_stage}"
    );

    // Every shell-capability source and the smoke itself must trigger the
    // workflow and count as a source-image input; otherwise a change to them
    // skips the one check that exercises them.
    let source_inputs = workflow
        .lines()
        .find(|line| line.trim_start().starts_with("source_inputs='"))
        .expect("Docker workflow must define source_inputs");
    let capability_inputs = workflow
        .lines()
        .find(|line| line.trim_start().starts_with("shell_capability_inputs='"))
        .expect("Docker workflow must define shell_capability_inputs");
    for (path_filter, regex_fragment) in [
        (
            "- scripts/ci/smoke_release_image_no_shell.sh",
            r"scripts/ci/smoke_release_image_no_shell\.sh",
        ),
        (
            "- scripts/ci/mock_chat_server.py",
            r"scripts/ci/mock_chat_server\.py",
        ),
        (
            "- crates/zeroclaw-config/src/platform/**",
            "crates/zeroclaw-config/src/platform/.*",
        ),
        (
            "- crates/zeroclaw-runtime/src/tools/mod.rs",
            r"crates/zeroclaw-runtime/src/(tools|skills)/mod\.rs",
        ),
        (
            "- crates/zeroclaw-runtime/src/skills/mod.rs",
            r"crates/zeroclaw-runtime/src/(tools|skills)/mod\.rs",
        ),
        (
            "- crates/zeroclaw-kernel/src/tools/mod.rs",
            r"crates/zeroclaw-kernel/src/tools/mod\.rs",
        ),
        (
            "- crates/zeroclaw-runtime/src/cron/port.rs",
            r"crates/zeroclaw-runtime/src/cron/port\.rs",
        ),
        (
            "- crates/zeroclaw-api/src/runtime_traits.rs",
            r"crates/zeroclaw-api/src/runtime_traits\.rs",
        ),
    ] {
        assert!(
            workflow.contains(&format!("      {path_filter}\n")),
            "Docker image PR workflow must trigger on {path_filter}"
        );
        assert!(
            source_inputs.contains(regex_fragment),
            "source_inputs must include {regex_fragment}"
        );
        assert!(
            capability_inputs.contains(regex_fragment),
            "shell_capability_inputs must include {regex_fragment}"
        );
    }

    // The subset must be exactly the shell-capability sources and the smoke:
    // an extra alternative (a Dockerfile, say) would make a PR that changes it
    // build only the distroless image and skip the rest of the matrix.
    assert_eq!(
        capability_inputs.trim(),
        r"shell_capability_inputs='^(scripts/ci/smoke_release_image_no_shell\.sh|scripts/ci/mock_chat_server\.py|crates/zeroclaw-config/src/platform/.*|crates/zeroclaw-runtime/src/(tools|skills)/mod\.rs|crates/zeroclaw-kernel/src/tools/mod\.rs|crates/zeroclaw-runtime/src/cron/port\.rs|crates/zeroclaw-api/src/runtime_traits\.rs)$'",
        "shell_capability_inputs must list exactly the shell-capability inputs"
    );

    // The diff also lists what master changed since the PR branched, and the
    // shell-capability files change often there. They must not take a PR
    // that only touches the release workflow off the prebuilt-only path.
    assert!(
        workflow.contains(r#"grep -Ev "$shell_capability_inputs""#)
            && workflow.contains(r#"[ -z "$non_capability_source" ]; then"#),
        "the release-workflow shortcut must ignore the shell-capability inputs"
    );

    // A diff limited to those inputs builds only the distroless image with
    // its smoke; any other source-image input in the diff widens it.
    let narrow = workflow
        .split_once("elif [ -n \"$source_changed\" ]")
        .map(|(_, rest)| rest)
        .and_then(|rest| rest.split_once("\n          elif ").or(Some((rest, ""))))
        .map(|(branch, _)| branch)
        .expect("Docker workflow must define the shell-capability branch");
    assert!(
        narrow.contains(r#"grep -Eqv "$shell_capability_inputs""#)
            && narrow.contains(
                r#""dockerfile":"Dockerfile","platform":"linux/amd64","tag":"zeroclaw-pr-source-default:build","cache-scope":"docker-source-default-amd64","gateway_smoke":true"#
            ),
        "the shell-capability branch must build the default amd64 image with its smoke"
    );
    assert_eq!(
        narrow.matches("\"dockerfile\"").count(),
        1,
        "the shell-capability branch must build exactly one image"
    );

    // The full matrix must still contain exactly one distroless smoke lane.
    let smoke_rows: Vec<_> = source_matrix_rows(&workflow)
        .into_iter()
        .filter(|row| row["dockerfile"] == "Dockerfile" && row["gateway_smoke"] == true)
        .collect();
    assert_eq!(
        smoke_rows.len(),
        1,
        "the full matrix must keep exactly one Dockerfile row with gateway_smoke"
    );
    assert_eq!(smoke_rows[0]["platform"], "linux/amd64");

    let step = workflow_step(
        &workflow,
        "Smoke shell-free release image serves a webhook turn",
    );
    for required in [
        "if: matrix.dockerfile == 'Dockerfile' && matrix.gateway_smoke",
        "ZEROCLAW_NO_SHELL_SMOKE_IMAGE: ${{ matrix.tag }}",
        "run: bash scripts/ci/smoke_release_image_no_shell.sh",
    ] {
        assert!(
            step.contains(required),
            "shell-free smoke step is missing: {required}"
        );
    }

    // The smoke must keep proving what it claims: the image runs but has no
    // shell, the fixture leaves `runtime.shell` unset, the turn succeeds with
    // the provider's reply, and the offered tools are checked.
    for required in [
        r#"docker run --rm --entrypoint zeroclaw "$image" --version"#,
        "for shell_path in /bin/sh /usr/bin/sh /bin/bash /usr/bin/bash /busybox/sh",
        ":/zeroclaw-data/.zeroclaw/config.toml:ro",
        "require_pairing = false",
        "/webhook",
        r#"grep -q "$reply_text""#,
        r#""file_read" not in names"#,
        r#"{"shell", "schedule"}"#,
    ] {
        assert!(
            smoke.contains(required),
            "shell-free smoke is missing invariant: {required}"
        );
    }
    let fixture = smoke
        .split_once("<<CONFIG\n")
        .and_then(|(_, rest)| rest.split_once("\nCONFIG\n"))
        .map(|(fixture, _)| fixture)
        .expect("the smoke must write its config as a CONFIG heredoc");
    assert!(
        !fixture.contains("shell"),
        "the smoke fixture must leave the shell setting unset"
    );
}

#[test]
fn plugin_enabled_container_variants_stage_wit_and_have_source_build_coverage() {
    for name in ["Dockerfile.alpine", "Dockerfile.debian"] {
        let containerfile = repository_file(name);
        let builder = builder_stage(&containerfile, name);
        let wit_copy = builder
            .find("COPY wit/ wit/")
            .unwrap_or_else(|| panic!("{name} must stage the repository WIT contract"));
        let dependency_build = builder
            .find("$ZEROCLAW_CARGO_FLAGS;")
            .unwrap_or_else(|| panic!("{name} must expose its feature-enabled dependency build"));
        let source_copy = builder
            .find("COPY crates/ crates/")
            .unwrap_or_else(|| panic!("{name} must copy real crate sources"));
        let source_build = builder
            .rfind("$ZEROCLAW_CARGO_FLAGS;")
            .unwrap_or_else(|| panic!("{name} must expose its feature-enabled source build"));
        let cleanup_window = &builder[dependency_build..source_copy];
        let cleanup_instructions: Vec<_> = cleanup_window
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("RUN "))
            .collect();

        assert!(
            wit_copy < dependency_build
                && dependency_build < source_copy
                && source_copy < source_build,
            "{name} must retain WIT across the dependency and real source builds"
        );
        assert_eq!(
            cleanup_instructions,
            ["RUN rm -rf src benches crates xtask tools/fill-translations"],
            "{name} must keep the staged WIT contract through its source cleanup"
        );
    }

    let workflow = workflow("docker-image-pr.yml");
    let rows = source_matrix_rows(&workflow);
    let cargo_flags = "--features plugins-wasm-runtime-only";
    for (dockerfile, tag, cache_scope) in [
        (
            "Dockerfile.debian",
            "zeroclaw-pr-source-debian-wasm:build",
            "docker-source-debian-wasm",
        ),
        (
            "Dockerfile.alpine",
            "zeroclaw-pr-source-alpine-wasm:build",
            "docker-source-alpine-wasm-amd64",
        ),
    ] {
        let matches: Vec<_> = rows
            .iter()
            .filter(|row| row["dockerfile"] == dockerfile && row["cargo_flags"] == cargo_flags)
            .collect();
        assert_eq!(
            matches.len(),
            1,
            "source-image matrix must contain exactly one {dockerfile} plugin-build lane"
        );
        let row = matches[0];
        assert_eq!(row["platform"], "linux/amd64");
        assert_eq!(row["tag"], tag);
        assert_eq!(row["cache-scope"], cache_scope);
        assert_eq!(row["gateway_smoke"], false);
    }

    let mut cache_scopes = HashSet::new();
    for row in &rows {
        let cache_scope = row["cache-scope"]
            .as_str()
            .expect("every source-image lane must define a cache scope");
        assert!(
            cache_scopes.insert(cache_scope),
            "source-image cache scope must be unique: {cache_scope}"
        );
    }

    let source_images = top_level_job(&workflow, "source-images");
    let build = workflow_step(
        source_images,
        "Build ${{ matrix.dockerfile }} (${{ matrix.platform }}) from source",
    );
    assert!(
        build.contains(
            "load: ${{ matrix.gateway_smoke || (matrix.dockerfile == 'Dockerfile.alpine' && matrix.platform == 'linux/amd64' && !matrix.cargo_flags) }}"
        ) && build.contains(
            "build-args: ${{ matrix.cargo_flags && format('ZEROCLAW_CARGO_FLAGS={0}', matrix.cargo_flags) || '' }}"
        ),
        "source-image build must pass feature flags conditionally and keep feature lanes build-only"
    );
    let alpine_smoke_guard = "if: matrix.dockerfile == 'Dockerfile.alpine' && matrix.platform == 'linux/amd64' && !matrix.cargo_flags";
    for step in ["Smoke Alpine binaries", "Smoke Alpine Compose runtime"] {
        assert!(
            workflow_step(source_images, step).contains(alpine_smoke_guard),
            "{step} must exclude feature-only source-image lanes"
        );
    }
}

/// The builder stage up to its dependency pre-fetch build.
fn dependency_prefetch<'a>(builder: &'a str, name: &str) -> &'a str {
    let dependency_build = builder
        .find("$ZEROCLAW_CARGO_FLAGS;")
        .unwrap_or_else(|| panic!("{name} must expose its dependency build"));
    &builder[..dependency_build]
}

/// Docker matches `COPY` sources one path segment at a time: `*` never
/// crosses `/`.
fn docker_glob_matches(pattern: &str, path: &str) -> bool {
    fn segment_matches(pattern: &[u8], text: &[u8]) -> bool {
        match pattern.split_first() {
            None => text.is_empty(),
            Some((b'*', rest)) => (0..=text.len()).any(|skip| segment_matches(rest, &text[skip..])),
            Some((byte, rest)) => text.first() == Some(byte) && segment_matches(rest, &text[1..]),
        }
    }
    let pattern: Vec<_> = pattern.split('/').collect();
    let path: Vec<_> = path.split('/').collect();
    pattern.len() == path.len()
        && pattern
            .iter()
            .zip(&path)
            .all(|(pattern, text)| segment_matches(pattern.as_bytes(), text.as_bytes()))
}

/// Whether a `COPY` from the build context (not `--from` another stage) puts
/// the context file `path` at the same path in the image.
fn copy_stages_path(stage: &str, path: &str) -> bool {
    stage
        .lines()
        .filter_map(|line| line.trim().strip_prefix("COPY "))
        .any(|args| {
            let words: Vec<_> = args.split_whitespace().collect();
            if words.iter().any(|word| word.starts_with("--from")) {
                return false;
            }
            let parents = words.contains(&"--parents");
            let operands: Vec<_> = words
                .iter()
                .copied()
                .filter(|word| !word.starts_with("--"))
                .collect();
            let Some((dest, sources)) = operands.split_last() else {
                return false;
            };
            let into_root = matches!(*dest, "." | "./");
            sources.iter().any(|source| {
                let source = source.trim_start_matches("./");
                if let Some(dir) = source.strip_suffix('/') {
                    let depth = dir.split('/').count();
                    let segments: Vec<_> = path.split('/').collect();
                    segments.len() > depth
                        && docker_glob_matches(dir, &segments[..depth].join("/"))
                        && ((parents && into_root) || dest.trim_end_matches('/') == dir)
                } else if parents {
                    into_root && docker_glob_matches(source, path)
                } else if into_root {
                    !source.contains('/') && docker_glob_matches(source, path)
                } else {
                    source == path && *dest == path
                }
            })
        })
}

#[test]
fn source_containerfiles_stage_every_workspace_member_manifest_during_prefetch() {
    let workspace: toml::Value = toml::from_str(&repository_file("Cargo.toml"))
        .expect("root Cargo.toml must contain valid TOML");
    let manifests: Vec<_> = workspace["workspace"]["members"]
        .as_array()
        .expect("root Cargo.toml must define workspace members")
        .iter()
        .filter_map(toml::Value::as_str)
        .map(|member| match member {
            "." => "Cargo.toml".to_string(),
            member => format!("{member}/Cargo.toml"),
        })
        .collect();

    // Cargo refuses to load the workspace when any member manifest is missing,
    // so a member the pre-fetch does not stage breaks every source image build.
    for name in ["Dockerfile", "Dockerfile.alpine", "Dockerfile.debian"] {
        let containerfile = repository_file(name);
        let prefetch = dependency_prefetch(builder_stage(&containerfile, name), name);
        let missing: Vec<_> = manifests
            .iter()
            .filter(|manifest| !copy_stages_path(prefetch, manifest))
            .collect();
        assert!(
            missing.is_empty(),
            "{name} must stage every workspace member manifest before its dependency pre-fetch; missing: {missing:?}"
        );
    }
}

#[test]
fn workspace_manifest_guard_reads_globs_parents_and_destinations() {
    let stage = "\
COPY Cargo.toml Cargo.lock ./
COPY *.rs .
COPY --parents crates/*/Cargo.toml ./
COPY --parents tests/fixtures/*/Cargo.toml ./
COPY --parents crates/zeroclaw-macros/src/ ./
COPY vendor/ vendor/
COPY xtask/Cargo.toml xtask/Cargo.toml
COPY apps/tauri/Cargo.toml apps/elsewhere/Cargo.toml
COPY --from=web-builder /app/tools/x/Cargo.toml tools/x/Cargo.toml
";
    for staged in [
        "Cargo.toml",
        "build.rs",
        "crates/zeroclaw-api/Cargo.toml",
        "tests/fixtures/consumer/Cargo.toml",
        "crates/zeroclaw-macros/src/lib.rs",
        "vendor/crossterm/Cargo.toml",
        "xtask/Cargo.toml",
    ] {
        assert!(copy_stages_path(stage, staged), "{staged} is staged");
    }
    for unstaged in [
        // `*` does not cross `/`: the single-level crate glob misses fixtures.
        "crates/zeroclaw-log/tests/fixtures/consumer/Cargo.toml",
        "tests/fixtures/consumer/src/lib.rs",
        "src/main.rs",
        // Copied, but to another path.
        "apps/tauri/Cargo.toml",
        // Copied from another stage, not from the build context.
        "tools/x/Cargo.toml",
        "apps/zerocode/Cargo.toml",
    ] {
        assert!(
            !copy_stages_path(stage, unstaged),
            "{unstaged} is not staged"
        );
    }
}

#[test]
fn source_containerfiles_stage_nested_workspace_members_during_prefetch() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace: toml::Value = toml::from_str(&repository_file("Cargo.toml"))
        .expect("root Cargo.toml must contain valid TOML");
    let members = workspace["workspace"]["members"]
        .as_array()
        .expect("root Cargo.toml must define workspace members");
    let nested_members: Vec<_> = members
        .iter()
        .filter_map(toml::Value::as_str)
        .filter(|member| {
            (member.starts_with("crates/") && member.split('/').count() > 2)
                || member.starts_with("tests/fixtures/")
        })
        .collect();

    assert!(
        !nested_members.is_empty(),
        "workspace fixture must exercise nested crate-member staging"
    );

    for name in ["Dockerfile", "Dockerfile.alpine", "Dockerfile.debian"] {
        let containerfile = repository_file(name);
        let prefetch = dependency_prefetch(builder_stage(&containerfile, name), name);
        let lib_stub = prefetch.contains("printf '' > \"${d}src/lib.rs\"");
        let crate_fixture_manifests =
            prefetch.contains("COPY --parents crates/*/tests/fixtures/*/Cargo.toml ./");
        let crate_fixture_lib_stubs =
            prefetch.contains("for d in crates/*/tests/fixtures/*/") && lib_stub;
        let test_fixture_manifests =
            prefetch.contains("COPY --parents tests/fixtures/*/Cargo.toml ./");
        let test_fixture_lib_stubs = prefetch.contains("for d in tests/fixtures/*/") && lib_stub;

        for member in &nested_members {
            let member_segments: Vec<_> = member.split('/').collect();
            let (generic_manifests, generic_lib_stubs) = match member_segments.as_slice() {
                ["crates", _, "tests", "fixtures", _] => {
                    (crate_fixture_manifests, crate_fixture_lib_stubs)
                }
                ["tests", "fixtures", _] => (test_fixture_manifests, test_fixture_lib_stubs),
                _ => (false, false),
            };
            let manifest_copy = format!("COPY --parents {member}/Cargo.toml ./");
            assert!(
                prefetch.contains(&manifest_copy) || generic_manifests,
                "{name} must stage nested workspace manifest {member}/Cargo.toml before prefetch"
            );

            let mut found_target = false;
            for target in ["src/lib.rs", "src/main.rs"] {
                if root.join(member).join(target).is_file() {
                    found_target = true;
                    let stub = format!("{member}/{target}");
                    assert!(
                        prefetch.contains(&stub) || (target == "src/lib.rs" && generic_lib_stubs),
                        "{name} must stub nested workspace target {stub} before prefetch"
                    );
                }
            }
            assert!(
                found_target,
                "nested workspace member {member} must expose a default lib or bin target"
            );
        }
    }
}

#[test]
fn containerfile_serializes_shared_cargo_caches() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let containerfile =
        fs::read_to_string(root.join("Containerfile")).expect("failed to read Containerfile");
    let cargo_cache_mounts = cargo_cache_mounts(&containerfile);

    assert!(
        !cargo_cache_mounts.is_empty(),
        "Containerfile must contain Cargo cache mounts"
    );
    for (mount, sharing) in cargo_cache_mounts {
        assert_eq!(
            sharing,
            Some("locked"),
            "parallel Containerfile stages must serialize shared Cargo caches: {mount}"
        );
    }
}

#[test]
fn cargo_cache_guard_parses_option_order_and_exact_values() {
    let mounts = cargo_cache_mounts(
        "RUN --mount=type=cache,id=registry,target=/root/.cargo/registry cargo fetch\n\
         RUN --mount=destination=/root/.cargo/git,sharing=lockedx,type=cache cargo fetch\n\
         RUN --mount=dst=/root/.cargo/git,type=cache,sharing=locked cargo fetch",
    );

    assert_eq!(mounts.len(), 3);
    assert_eq!(mounts[0].1, None, "reordered unlocked mount must be found");
    assert_eq!(
        mounts[1].1,
        Some("lockedx"),
        "malformed sharing value must not be normalized"
    );
    assert_eq!(
        mounts[2].1,
        Some("locked"),
        "dst alias and reordered locked mount must be found"
    );
}

#[test]
fn published_relay_image_pins_its_base_images_by_digest() {
    let dockerfile = repository_file("apps/zerorelay/Dockerfile");

    let unpinned = unpinned_base_images(&dockerfile);
    assert!(
        unpinned.is_empty(),
        "apps/zerorelay/Dockerfile ships as a signed release image, so a mutable \
         base tag would let the published image drift from the pinned source ref; \
         unpinned: {unpinned:?}"
    );

    // Pinning by hand would freeze a digest nothing keeps current. The generated
    // zones are what put these pins under `cargo generate installers` and the
    // `installer-drift` gate.
    for zone in ["base-arg-rust-slim", "base-arg-distroless"] {
        assert!(
            dockerfile.contains(&format!("# >>> generated:{zone} from")),
            "the relay's base pins must stay generator-maintained: \
             missing generated:{zone} zone"
        );
    }
}

#[test]
fn base_image_pin_guard_reads_args_flags_and_stage_references() {
    let unpinned = unpinned_base_images(
        "ARG PINNED=rust:1.99-slim@sha256:17d1ba895198f9934c6314ec5346a0d5115372f3243390c3d731e242f35c2f27\n\
         ARG LOOSE=rust:1.99-slim\n\
         FROM --platform=$BUILDPLATFORM ${PINNED} AS builder\n\
         FROM ${LOOSE} AS loose\n\
         FROM ${UNDECLARED} AS undeclared\n\
         FROM debian:bookworm-slim AS bare\n\
         FROM builder AS derived",
    );

    assert_eq!(
        unpinned,
        vec!["${LOOSE}", "${UNDECLARED}", "debian:bookworm-slim"],
        "only digest-backed ARGs and earlier stages may pass the guard"
    );
}

// A deliberately bounded source guard for the existing Dockerfile primer forms,
// not a Dockerfile or shell interpreter. Real source-image builds remain required.
fn sign_manifest_is_staged_for_prefetch(builder: &str, target: &str) -> bool {
    let directory = Path::new(target)
        .parent()
        .and_then(Path::to_str)
        .expect("the declared example must have a parent directory");
    let mut directory_staged = false;
    let mut target_staged = false;
    for raw in builder.lines() {
        let line = raw.trim();
        if line.starts_with('#') {
            continue;
        }
        let line = line.trim_end_matches('\\').trim();
        let command = line.strip_prefix("RUN ").unwrap_or(line);
        let command = command.strip_prefix("&& ").unwrap_or(command);
        if command.starts_with("cargo build ") || command.starts_with("cargo zigbuild ") {
            return target_staged;
        }
        if command == "COPY . ."
            || command == "COPY crates/ crates/"
            || command == format!("COPY --parents {target} ./")
            || command == format!("COPY {target} {target}")
        {
            directory_staged = true;
            target_staged = true;
        }
        if let Some(paths) = command.strip_prefix("mkdir -p ")
            && paths.split_whitespace().any(|path| path == directory)
        {
            directory_staged = true;
        }
        if let Some((producer, destination)) = command.rsplit_once(" > ")
            && directory_staged
            && destination == target
            && matches!(producer, "echo \"fn main() {}\"" | "printf 'fn main() {}'")
        {
            target_staged = true;
        }
        if let Some(paths) = command.strip_prefix("rm -rf ")
            && paths
                .split_whitespace()
                .any(|path| path == "crates" || path == directory || path == target)
        {
            directory_staged = false;
            target_staged = false;
        }
    }
    false
}

#[test]
fn source_containerfiles_stage_sign_manifest_example_during_prefetch() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest: toml::Value =
        toml::from_str(&repository_file("crates/zeroclaw-plugins/Cargo.toml"))
            .expect("the plugin manifest must be valid TOML");
    let examples: Vec<_> = manifest["example"]
        .as_array()
        .expect("the plugin manifest must declare its signer example")
        .iter()
        .filter(|example| example["name"].as_str() == Some("sign_manifest"))
        .collect();
    assert_eq!(
        examples.len(),
        1,
        "the signer target must remain declared once"
    );
    let relative = examples[0]
        .get("path")
        .and_then(toml::Value::as_str)
        .unwrap_or("examples/sign_manifest.rs");
    let target = format!("crates/zeroclaw-plugins/{relative}");
    assert!(
        root.join(&target).is_file(),
        "the real signer source must exist"
    );

    for name in ["Dockerfile", "Dockerfile.debian", "Dockerfile.alpine"] {
        let baseline = repository_file(name).replace("\r\n", "\n");
        for variant in [baseline.clone(), baseline.replace("\n", "\r\n")] {
            let text = variant.replace("\r\n", "\n");
            let builder = builder_stage(&text, name);
            assert!(
                sign_manifest_is_staged_for_prefetch(builder, &target),
                "{name} must stage declared signer target {target} before its dependency build"
            );
            let cleanup = builder
                .find("RUN rm -rf src benches crates xtask tools/fill-translations\n")
                .unwrap_or_else(|| panic!("{name} must remove its dummy crate sources"));
            let real_copy = builder[cleanup..]
                .find("\nCOPY crates/ crates/\n")
                .map(|offset| cleanup + offset)
                .unwrap_or_else(|| panic!("{name} must restore real crate sources after cleanup"));
            assert!(
                sign_manifest_is_staged_for_prefetch(&builder[real_copy..], &target),
                "{name} must keep the real signer source through its actual source build"
            );
            assert!(
                !builder[real_copy..].lines().any(|line| {
                    line.trim()
                        .trim_end_matches('\\')
                        .trim()
                        .rsplit_once(" > ")
                        .is_some_and(|(_, destination)| destination == target)
                }),
                "{name} must not overwrite the real signer source with a dummy target"
            );
        }
    }
}

#[test]
fn sign_manifest_prefetch_guard_checks_order_stage_and_exact_target() {
    let target = "crates/zeroclaw-plugins/examples/sign_manifest.rs";
    let directory = "crates/zeroclaw-plugins/examples";
    let stub = format!("RUN mkdir -p {directory} \\\n    && echo \"fn main() {{}}\" > {target}\n");
    let build = "RUN cargo build --release --locked -p zeroclaw\n";
    assert!(sign_manifest_is_staged_for_prefetch(
        &format!("{stub}{build}"),
        target
    ));
    for invalid in [
        format!("{build}{stub}"),
        format!(
            "{}{build}",
            stub.replace(target, &format!("{target}.disabled"))
        ),
        format!(
            "{}{build}",
            stub.lines()
                .map(|line| format!("# {line}\n"))
                .collect::<String>()
        ),
        format!("RUN echo \"fn main() {{}}\" > {target}\n{build}"),
        format!("{stub}RUN rm -rf crates\n{build}"),
    ] {
        assert!(!sign_manifest_is_staged_for_prefetch(&invalid, target));
    }
    let wrong_stage = format!("FROM rust AS other\n{stub}FROM rust AS builder\n{build}");
    assert!(!sign_manifest_is_staged_for_prefetch(
        builder_stage(&wrong_stage, "fixture"),
        target
    ));
    for copy in [
        "COPY . .".to_string(),
        "COPY crates/ crates/".to_string(),
        format!("COPY --parents {target} ./"),
    ] {
        assert!(sign_manifest_is_staged_for_prefetch(
            &format!("{copy}\n{build}"),
            target
        ));
    }
}

// Bounded to the current builder's standalone COPY and Cargo lines.
fn vendor_patch_is_staged_for_prefetch(builder: &str) -> bool {
    let mut staged = false;
    for raw in builder.lines() {
        let line = raw.trim().trim_end_matches('\\').trim();
        if line.starts_with('#') {
            continue;
        }
        let command = line.strip_prefix("RUN ").unwrap_or(line);
        let command = command.strip_prefix("&& ").unwrap_or(command);
        if command.starts_with("cargo build ") || command.starts_with("cargo zigbuild ") {
            return staged;
        }
        if command == "COPY vendor/ vendor/" {
            staged = true;
        }
        if command.starts_with("rm -rf ") && command.split_whitespace().any(|word| word == "vendor")
        {
            staged = false;
        }
    }
    false
}

#[test]
fn source_containerfiles_stage_canonical_path_patches_during_prefetch() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest: toml::Value =
        toml::from_str(&repository_file("Cargo.toml")).expect("root manifest must be valid TOML");
    let patches = manifest["patch"]["crates-io"]
        .as_table()
        .expect("root manifest must declare its path patch");
    let paths: Vec<_> = patches
        .values()
        .filter_map(|patch| patch.get("path").and_then(toml::Value::as_str))
        .collect();
    assert!(
        !paths.is_empty(),
        "fixture must exercise a local path patch"
    );
    for path in paths {
        assert!(root.join(path).join("Cargo.toml").is_file());
        assert!(path.starts_with("vendor/"));
        for name in ["Dockerfile", "Dockerfile.debian", "Dockerfile.alpine"] {
            let baseline = repository_file(name).replace("\r\n", "\n");
            for variant in [baseline.clone(), baseline.replace('\n', "\r\n")] {
                let text = variant.replace("\r\n", "\n");
                let builder = builder_stage(&text, name);
                assert!(
                    vendor_patch_is_staged_for_prefetch(builder),
                    "{name} must stage the canonical path-patch source before Cargo"
                );
                assert!(
                    !builder.lines().any(|line| {
                        line.trim().starts_with("RUN rm -rf ")
                            && line.split_whitespace().any(|word| word == "vendor")
                    }),
                    "{name} must retain the real patch source for the final build"
                );
            }
        }
    }
}

#[test]
fn vendor_patch_prefetch_guard_rejects_missing_late_and_removed_inputs() {
    let copy = "COPY vendor/ vendor/\n";
    let build = "RUN cargo build --release --locked -p zeroclaw\n";
    assert!(vendor_patch_is_staged_for_prefetch(&format!(
        "{copy}{build}"
    )));
    for invalid in [
        build.to_string(),
        format!("{build}{copy}"),
        format!("# {copy}{build}"),
        format!("COPY vendor/ elsewhere/\n{build}"),
        format!("{copy}RUN rm -rf vendor\n{build}"),
    ] {
        assert!(!vendor_patch_is_staged_for_prefetch(&invalid));
    }
    let wrong_stage = format!("FROM rust AS other\n{copy}FROM rust AS builder\n{build}");
    assert!(!vendor_patch_is_staged_for_prefetch(builder_stage(
        &wrong_stage,
        "fixture"
    )));
}
