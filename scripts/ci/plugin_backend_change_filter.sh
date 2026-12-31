#!/usr/bin/env bash

# Classifies changed paths for the plugin backend CI job.
#
# Reads one changed path per line on stdin and prints "true" when any path
# affects the plugin backends or the feature-gated runtime coverage they
# carry (the live-config plugin regression compiles zeroclaw-runtime with
# plugins-wasm-cranelift, so runtime-only changes must run the job too).
# zeroclaw-skills is listed because plugin skill loading and the cache-only
# suggestion tests moved there from zeroclaw-runtime.
# zeroclaw-sop is listed because zeroclaw-runtime builds on it there.
# zeroclaw-config is listed for the same reason: it is the canonical home of
# the operator-facing plugin config surface that zeroclaw-plugins compiles
# against, so a change there can break this job while nothing under
# crates/zeroclaw-plugins moves.
# The root-package channel e2e targets are listed individually because they are
# the pieces of this job's coverage that live outside a crate directory: they
# drive zeroclaw-runtime, which zeroclaw-plugins cannot depend on without
# inverting the crate graph, so they have to be root
# `zeroclaw` test targets. The root binary's plugin modules are listed for the
# same reason: `mod plugins` and the plugin registry only compile under
# `plugins-wasm`, so the default-feature Test job cannot run their tests and
# this job is where they run. `src/main.rs` holds the plugin CLI itself, and
# the plugin CLI component tests that drive it run only in this job too.
# The gateway's `/plugin/{path}` ingress is listed for the same reason: its
# handler and HTTP tests compile only under the gateway's `plugins-wasm`
# feature, so this job is the only required one that runs them and the plugin
# webhook golden frames that pin its public HTTP contract. The paths are the
# handler and its tests, the router that mounts it, the manifest that defines
# the feature, the golden harness and fixtures, the shared webhook types in
# zeroclaw-api, and the plugin webhook ingress in zeroclaw-infra. Other gateway
# paths stay out unless they own feature-gated tests, such as the plugin TLS
# credential handlers and principal-gate regression.
# The plugin artifact smoke harness is listed as well: this job is the only
# place its scripts run before a release, so a change to them has to run it.
# Prints "false" otherwise. Always exits 0; the workflow step forwards the
# printed value to GITHUB_OUTPUT.

set -euo pipefail

run=false

while IFS= read -r path; do
    case "$path" in
        crates/zeroclaw-plugins/*|\
        crates/zeroclaw-kernel/*|\
        crates/zeroclaw-runtime/*|\
        crates/zeroclaw-skills/*|\
        crates/zeroclaw-sop/*|\
        crates/zeroclaw-config/*|\
        tests/channel_websocket_e2e.rs|\
        tests/plugin_channel_runtime_e2e.rs|\
        tests/channel_egress_e2e.rs|\
        tests/component/plugin_info_cli.rs|tests/component/plugin_update_cli.rs|\
        crates/zeroclaw-gateway/src/plugin_webhook*|\
        crates/zeroclaw-gateway/src/api_config.rs|crates/zeroclaw-gateway/src/principal_gate.rs|\
        crates/zeroclaw-gateway/src/lib.rs|\
        crates/zeroclaw-gateway/Cargo.toml|\
        crates/zeroclaw-gateway/tests/golden*|\
        crates/zeroclaw-api/src/webhook.rs|\
        crates/zeroclaw-infra/src/plugin_webhook*|\
        src/plugins/*|src/plugin_registry.rs|src/quickstart_plugins/*|src/main.rs|\
        wit/*|\
        Cargo.toml|Cargo.lock|\
        .github/workflows/ci.yml|\
        scripts/ci/plugin_backend_change_filter*.sh|\
        scripts/ci/ensure_ci_base*.sh|\
        scripts/ci/plugin_artifact_smoke*.sh|\
        scripts/ci/plugin_smoke_provider*.py|\
        scripts/ci/build_plugin_smoke_packages.sh)
            run=true
            ;;
    esac
done

echo "$run"
