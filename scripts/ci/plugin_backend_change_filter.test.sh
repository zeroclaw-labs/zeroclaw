#!/usr/bin/env bash

set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
classifier="${script_dir}/plugin_backend_change_filter.sh"

expect() {
    local name="$1"
    local expected="$2"
    local actual
    shift 2

    actual="$(printf '%s\n' "$@" | bash "$classifier")"

    if [ "$actual" != "$expected" ]; then
        echo "FAIL: expected '$expected' for $name, got '$actual'" >&2
        exit 1
    fi
}

# Plugin-only changes must run the backend job.
expect "plugin crate source" "true" \
    "crates/zeroclaw-plugins/src/wasm_tool.rs"
expect "plugin crate tests" "true" \
    "crates/zeroclaw-plugins/tests/reference_plugin_e2e.rs"
expect "root quickstart plugin step" "true" \
    "src/quickstart_plugins/mod.rs"

# Runtime-only changes must run the backend job: it carries the
# feature-gated live-config regression that protects the Agent
# constructor's live_config forwarding.
expect "kernel agent constructor" "true" \
    "crates/zeroclaw-kernel/src/agent/agent.rs"
expect "kernel live-config regression" "true" \
    "crates/zeroclaw-kernel/src/agent/plugin_live_config.rs"
expect "kernel tools elsewhere" "true" \
    "crates/zeroclaw-kernel/src/tools/mod.rs"
expect "runtime elsewhere" "true" \
    "crates/zeroclaw-runtime/src/tools/mod.rs"
expect "skills crate source" "true" \
    "crates/zeroclaw-skills/src/suggestions.rs"

# Config-only changes must run the backend job: zeroclaw-config owns the
# operator-facing plugin config surface that zeroclaw-plugins compiles
# against, so this job can break with nothing under the plugin crate touched.
expect "config plugin entry schema" "true" \
    "crates/zeroclaw-config/src/schema.rs"
expect "config crate elsewhere" "true" \
    "crates/zeroclaw-config/src/lib.rs"
expect "mixed unrelated then config" "true" \
    "web/src/pages/AgentChat.tsx" \
    "crates/zeroclaw-config/src/schema.rs"

# The root-package channel e2e targets must run the backend job. They are the
# pieces of this job's coverage that live outside a crate directory, because
# they drive zeroclaw-runtime from the root `zeroclaw` package.
expect "root channel egress e2e" "true" \
    "tests/channel_egress_e2e.rs"
expect "root channel WebSocket lifecycle e2e" "true" \
    "tests/channel_websocket_e2e.rs"
expect "mixed unrelated then WebSocket lifecycle e2e" "true" \
    "web/src/pages/AgentChat.tsx" \
    "tests/channel_websocket_e2e.rs"
expect "channel WebSocket fixture" "true" \
    "crates/zeroclaw-plugins/tests/fixtures/channel-websocket-fixture/src/lib.rs"
expect "root channel activation e2e" "true" \
    "tests/plugin_channel_runtime_e2e.rs"
expect "mixed unrelated then activation e2e" "true" \
    "web/src/pages/AgentChat.tsx" \
    "tests/plugin_channel_runtime_e2e.rs"

# The plugin CLI component tests drive the real binary with plugin support, so
# only this job runs them; a change to them alone must still run it.
expect "plugin info CLI component test" "true" \
    "tests/component/plugin_info_cli.rs"
expect "plugin update CLI component test" "true" \
    "tests/component/plugin_update_cli.rs"
expect "unrelated component test" "false" \
    "tests/component/skills_bundle_cli.rs"

# The gateway's plugin webhook ingress must run the backend job: its handler,
# HTTP tests, and golden scenarios compile only under the gateway's
# `plugins-wasm` feature, which the default-feature Test job never enables.
expect "gateway plugin webhook handler" "true" \
    "crates/zeroclaw-gateway/src/plugin_webhook.rs"
expect "gateway plugin webhook tests" "true" \
    "crates/zeroclaw-gateway/src/plugin_webhook/tests.rs"
expect "gateway router" "true" "crates/zeroclaw-gateway/src/lib.rs"
expect "gateway manifest" "true" "crates/zeroclaw-gateway/Cargo.toml"
expect "gateway golden harness" "true" \
    "crates/zeroclaw-gateway/tests/golden_frames.rs"
expect "gateway golden fixture" "true" \
    "crates/zeroclaw-gateway/tests/golden/plugin_webhook_delivery.json"
expect "shared webhook types" "true" "crates/zeroclaw-api/src/webhook.rs"
expect "infra plugin webhook ingress" "true" \
    "crates/zeroclaw-infra/src/plugin_webhook.rs"
expect "infra plugin webhook ingress submodule" "true" \
    "crates/zeroclaw-infra/src/plugin_webhook/tests.rs"
# The infra crate root holds the ingress's dedup limit helpers, and the infra
# manifest defines its dependencies.
expect "infra crate root" "true" "crates/zeroclaw-infra/src/lib.rs"
expect "infra manifest" "true" "crates/zeroclaw-infra/Cargo.toml"
expect "mixed unrelated then plugin webhook" "true" \
    "web/src/pages/AgentChat.tsx" \
    "crates/zeroclaw-gateway/src/plugin_webhook.rs"

# The standalone gateway's forwarding path must run the backend job: the
# two-process IPC e2e, the fixture helpers it shares with the activation
# e2e, the gateway's core connection, and the RPC client, its request
# plumbing in zeroclaw-api, and the wire crate run their plugin webhook
# coverage only here.
expect "root plugin webhook IPC e2e" "true" \
    "tests/plugin_webhook_ipc_e2e.rs"
expect "shared channel fixture helpers" "true" \
    "tests/support/plugin_channel_fixture.rs"
expect "gateway core connection" "true" \
    "crates/zeroclaw-gateway/src/core_rpc.rs"
expect "rpc client crate" "true" \
    "crates/zeroclaw-rpc-client/src/client.rs"
expect "rpc wire crate" "true" \
    "crates/zeroclaw-rpc-proto/src/types.rs"
expect "rpc client request plumbing" "true" \
    "crates/zeroclaw-api/src/jsonrpc.rs"
expect "gateway plugin webhook forwarder" "true" \
    "crates/zeroclaw-gateway/src/plugin_webhook/forward.rs"

expect "wit contracts" "true" "wit/v0/tool-plugin.wit"
expect "workspace manifest" "true" "Cargo.toml"
expect "workspace lockfile" "true" "Cargo.lock"
expect "ci workflow" "true" ".github/workflows/ci.yml"
expect "the filter itself" "true" \
    "scripts/ci/plugin_backend_change_filter.sh"
expect "the filter fixture" "true" \
    "scripts/ci/plugin_backend_change_filter.test.sh"

# The artifact smoke harness runs only in this job before a release.
expect "artifact smoke" "true" "scripts/ci/plugin_artifact_smoke.sh"
expect "artifact smoke contract tests" "true" \
    "scripts/ci/plugin_artifact_smoke.test.sh"
expect "scripted provider" "true" "scripts/ci/plugin_smoke_provider.py"
expect "scripted provider tests" "true" \
    "scripts/ci/plugin_smoke_provider_test.py"
expect "smoke package builder" "true" \
    "scripts/ci/build_plugin_smoke_packages.sh"
expect "mixed unrelated then artifact smoke" "true" \
    "web/src/pages/AgentChat.tsx" \
    "scripts/ci/plugin_artifact_smoke.sh"
expect "mixed unrelated then kernel" "true" \
    "docs/book/src/plugins/typed-config.md" \
    "crates/zeroclaw-kernel/src/agent/agent.rs"

expect "plugin TLS credential handler" "true" "crates/zeroclaw-gateway/src/api_config.rs"
expect "plugin TLS credential authorization test" "true" "crates/zeroclaw-gateway/src/principal_gate.rs"

# Unrelated changes must keep the job skipped.
expect "docs-only changes" "false" \
    "docs/book/src/contributing/testing.md"
expect "web-only changes" "false" "web/src/pages/AgentChat.tsx"
expect "unrelated crate changes" "false" \
    "crates/zeroclaw-providers/src/openai.rs"
expect "other workflow changes" "false" \
    ".github/workflows/release.yml"
expect "other ci scripts" "false" "scripts/ci/check_binary_size.sh"
# The activation and channel e2e targets are matched by exact path, not by a
# `tests/*` wildcard, so unrelated root tests must stay outside this job.
expect "other root tests" "false" "tests/test_live.rs"
expect "other root test support" "false" "tests/support/helpers.rs"
# Only the plugin webhook paths of the gateway, api, and infra crates (and
# the api's JSON-RPC plumbing) are listed; the rest of those crates stays with
# the default-feature Test job.
expect "other gateway source" "false" "crates/zeroclaw-gateway/src/ws.rs"
expect "other gateway test" "false" "crates/zeroclaw-gateway/tests/nodes_mdns.rs"
expect "other api source" "false" "crates/zeroclaw-api/src/lib.rs"
expect "other infra source" "false" "crates/zeroclaw-infra/src/session_queue.rs"
expect "empty input" "false"

expect "shared base helper" "true" "scripts/ci/ensure_ci_base.sh"
expect "shared base regression" "true" "scripts/ci/ensure_ci_base.test.sh"

echo "plugin backend change filter tests: pass"
