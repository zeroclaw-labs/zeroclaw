#!/usr/bin/env bash

# Classifies changed paths for the plugin backend CI job.
#
# Reads one changed path per line on stdin and prints "true" when any path
# affects the plugin backends or the feature-gated runtime coverage they
# carry (the live-config plugin regression compiles neuro-runtime with
# plugins-wasm-cranelift, so runtime-only changes must run the job too).
# neuro-config is listed for the same reason: it is the canonical home of
# the operator-facing plugin config surface that neuro-plugins compiles
# against, so a change there can break this job while nothing under
# crates/neuro-plugins moves.
# The root-package channel e2e targets are listed individually because they are
# the pieces of this job's coverage that live outside a crate directory: they
# drive neuro-runtime, which neuro-plugins cannot depend on without
# inverting the crate graph, so they have to be root
# `neuro` test targets. The root binary's plugin modules are listed for the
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
# neuro-api, and the plugin webhook ingress in neuro-infra. Other gateway
# paths stay out: the default-feature Test job covers them.
# The plugin artifact smoke harness is listed as well: this job is the only
# place its scripts run before a release, so a change to them has to run it.
# Prints "false" otherwise. Always exits 0; the workflow step forwards the
# printed value to GITHUB_OUTPUT.

set -euo pipefail

run=false

while IFS= read -r path; do
    case "$path" in
        crates/neuro-plugins/*|\
        crates/neuro-runtime/*|\
        crates/neuro-config/*|\
        tests/channel_websocket_e2e.rs|\
        tests/plugin_channel_runtime_e2e.rs|\
        tests/channel_egress_e2e.rs|\
        tests/component/plugin_info_cli.rs|tests/component/plugin_update_cli.rs|\
        crates/neuro-gateway/src/plugin_webhook*|\
        crates/neuro-gateway/src/lib.rs|\
        crates/neuro-gateway/Cargo.toml|\
        crates/neuro-gateway/tests/golden*|\
        crates/neuro-api/src/webhook.rs|\
        crates/neuro-infra/src/plugin_webhook*|\
        src/plugins/*|src/plugin_registry.rs|src/quickstart_plugins/*|src/main.rs|\
        wit/*|\
        Cargo.toml|Cargo.lock|\
        .github/workflows/ci.yml|\
        scripts/ci/plugin_backend_change_filter*.sh|\
        scripts/ci/plugin_artifact_smoke*.sh|\
        scripts/ci/plugin_smoke_provider*.py|\
        scripts/ci/build_plugin_smoke_packages.sh)
            run=true
            ;;
    esac
done

echo "$run"
