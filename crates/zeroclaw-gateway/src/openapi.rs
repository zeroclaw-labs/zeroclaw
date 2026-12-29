//! Runtime-generated OpenAPI 3.1 document for the new `/api/config/*` surface.

use axum::{
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use std::sync::OnceLock;

/// Route-specific CSP for the Scalar explorer page. The finalized router is
/// wrapped by the default security-header layer, whose `set_if_absent` keeps a
/// handler-owned `content-security-policy`. The default dashboard CSP only
/// permits `script-src 'self'`, which would block the Scalar bundle served from
/// `cdn.jsdelivr.net` and silently degrade `/api/docs` to the offline fallback.
/// This policy admits the CDN script (and the styles/fonts/images it injects)
/// while still denying framing and object embedding.
const DOCS_CSP: &str = "default-src 'self'; \
     script-src 'self' 'unsafe-inline' https://cdn.jsdelivr.net; \
     style-src 'self' 'unsafe-inline' https://cdn.jsdelivr.net; \
     img-src 'self' data: https://cdn.jsdelivr.net; \
     font-src 'self' data: https://cdn.jsdelivr.net; \
     connect-src 'self'; \
     object-src 'none'; \
     frame-ancestors 'none'; \
     base-uri 'none'";

#[cfg(feature = "schema-export")]
use schemars::{JsonSchema, schema_for};

static CACHED: OnceLock<serde_json::Value> = OnceLock::new();

pub async fn handle_docs() -> Response {
    let html = include_str!("openapi_docs.html");
    let mut response = (StatusCode::OK, html).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(DOCS_CSP),
    );
    response
}

/// `GET /api/openapi.json` — returns the OpenAPI 3.1 document for the gateway
/// surface that is documented today (`/api/config/*`). Static per build;
/// browsers and the eventual Scalar explorer consume this as their data source.
pub async fn handle_openapi_json() -> Response {
    let body = CACHED.get_or_init(build_spec).clone();
    let mut response = (StatusCode::OK, axum::Json(body)).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=3600"),
    );
    response
}

#[cfg(feature = "schema-export")]
pub fn build_spec() -> serde_json::Value {
    use crate::api::StatusResponse;
    use crate::api_config::{
        DriftEntry, DriftResponse, InitQuery, InitResponse, ListResponse, MigrateResponse, PatchOp,
        PatchResponse, PropPutBody, PropResponse, ReloadStatusResponse, SecretResponse,
    };
    use crate::version::{
        UpgradeAcceptedResponse, UpgradeRequest, UpgradeStatusResponse, VersionCheckResponse,
        VersionErrorResponse,
    };
    use zeroclaw_config::api_error::ConfigApiError;

    fn schema_value<T: JsonSchema>() -> serde_json::Value {
        serde_json::to_value(schema_for!(T)).unwrap_or(serde_json::Value::Null)
    }

    fn response_schema_value<T: JsonSchema>() -> serde_json::Value {
        let generator = schemars::generate::SchemaSettings::default()
            .for_serialize()
            .into_generator();
        serde_json::to_value(generator.into_root_schema_for::<T>())
            .unwrap_or(serde_json::Value::Null)
    }

    let components = serde_json::json!({
        "schemas": {
            "ConfigApiError":   schema_value::<ConfigApiError>(),
            "PropPutBody":      schema_value::<PropPutBody>(),
            "PropResponse":     schema_value::<PropResponse>(),
            "SecretResponse":   schema_value::<SecretResponse>(),
            "ListResponse":     schema_value::<ListResponse>(),
            "PatchOp":          schema_value::<PatchOp>(),
            "PatchResponse":    schema_value::<PatchResponse>(),
            "InitQuery":        schema_value::<InitQuery>(),
            "InitResponse":     schema_value::<InitResponse>(),
            "MigrateResponse":  schema_value::<MigrateResponse>(),
            "DriftEntry":       schema_value::<DriftEntry>(),
            "DriftResponse":    schema_value::<DriftResponse>(),
            "ReloadStatusResponse": schema_value::<ReloadStatusResponse>(),
            "Config":           schema_value::<zeroclaw_config::schema::Config>(),
            "VersionCheckResponse":   schema_value::<VersionCheckResponse>(),
            "UpgradeRequest":         schema_value::<UpgradeRequest>(),
            "UpgradeAcceptedResponse": schema_value::<UpgradeAcceptedResponse>(),
            "UpgradeStatusResponse":  schema_value::<UpgradeStatusResponse>(),
            "VersionError":           schema_value::<VersionErrorResponse>(),
            "Sop":              schema_value::<zeroclaw_runtime::sop::Sop>(),
            "SopGraph":         schema_value::<zeroclaw_runtime::sop::SopGraph>(),
            "GraphLegend":      schema_value::<zeroclaw_runtime::sop::GraphLegend>(),
            "RunOverlay":       schema_value::<zeroclaw_runtime::sop::RunOverlay>(),
            "ApprovalDecision": schema_value::<zeroclaw_runtime::sop::ApprovalDecision>(),
            "TriggerSourceRegistry": schema_value::<zeroclaw_runtime::sop::TriggerSourceRegistry>(),
            "SlashOptionKindsResult": schema_value::<crate::api_skills::SlashOptionKindsResult>(),
            "StatusResponse": response_schema_value::<StatusResponse>(),
            "OpenRouterCreditsResponse": schema_value::<crate::api::OpenRouterCreditsResponse>(),
            "InstalledPluginPackage": schema_value::<crate::api_plugins::InstalledPluginPackage>(),
            "AvailablePluginPackage": schema_value::<crate::api_plugins::AvailablePluginPackage>(),
            "OriginAvailablePluginPackage": schema_value::<crate::api_plugins::OriginAvailablePluginPackage>(),
            "OriginPluginCatalogEntry": schema_value::<crate::api_plugins::OriginPluginCatalogEntry>(),
            "OriginPluginsResponse": schema_value::<crate::api_plugins::OriginPluginsResponse>(),
            "PluginCatalogEntry": schema_value::<crate::api_plugins::PluginCatalogEntry>(),
            "PluginCatalogIssueSource": schema_value::<crate::api_plugins::PluginCatalogIssueSource>(),
            "PluginCatalogIssueCode": schema_value::<crate::api_plugins::PluginCatalogIssueCode>(),
            "PluginCatalogIssue": schema_value::<crate::api_plugins::PluginCatalogIssue>(),
            "PluginsResponse": schema_value::<crate::api_plugins::OriginPluginsResponse>(),
        },
        "securitySchemes": {
            "bearerAuth": {
                "type": "http",
                "scheme": "bearer",
                "description": "Pairing-derived bearer token. Printed at gateway startup.",
            }
        }
    });

    let path_param = serde_json::json!({
        "name": "path",
        "in": "query",
        "required": true,
        "schema": { "type": "string" },
        "description": "Dotted property path, e.g. `agents.researcher.model_provider`."
    });

    let prefix_param = serde_json::json!({
        "name": "prefix",
        "in": "query",
        "required": false,
        "schema": { "type": "string" },
        "description": "Optional prefix to scope the listing."
    });

    let section_param = serde_json::json!({
        "name": "section",
        "in": "query",
        "required": false,
        "schema": { "type": "string" },
        "description": "Section prefix to scope the init pass (e.g. `model_providers`)."
    });

    let force_param = serde_json::json!({
        "name": "force",
        "in": "query",
        "required": false,
        "schema": { "type": "boolean" },
        "description": "Bypass the 1h server-side cache and re-query GitHub."
    });

    let check_version_param = serde_json::json!({
        "name": "version",
        "in": "query",
        "required": false,
        "schema": { "type": "string" },
        "description": "Check a specific release tag instead of the latest."
    });

    let handoff_param = serde_json::json!({
        "name": "handoff_id",
        "in": "query",
        "required": false,
        "schema": { "type": "string" },
        "description": "Scope the status read to a specific upgrade run (404 on mismatch)."
    });

    let status_agent_param = serde_json::json!({
        "name": "agent",
        "in": "query",
        "required": false,
        "schema": { "type": "string" },
        "description": "Optional configured agent alias to resolve model and memory status for.",
    });

    let version_error = |description: &str| {
        serde_json::json!({
            "description": description,
            "content": { "application/json": { "schema": { "$ref": "#/components/schemas/VersionError" } } }
        })
    };

    let error_responses = serde_json::json!({
        "400": {
            "description": "Validation, type, or operation error. See ConfigApiError.code.",
            "content": { "application/json": { "schema": { "$ref": "#/components/schemas/ConfigApiError" } } }
        },
        "404": {
            "description": "Path not found in the schema.",
            "content": { "application/json": { "schema": { "$ref": "#/components/schemas/ConfigApiError" } } }
        },
        "409": {
            "description": "The saved configuration conflicts with the requested change or could not be compared.",
            "content": { "application/json": { "schema": { "$ref": "#/components/schemas/ConfigApiError" } } }
        },
        "500": {
            "description": "Internal error or daemon-reload failure.",
            "content": { "application/json": { "schema": { "$ref": "#/components/schemas/ConfigApiError" } } }
        }
    });

    let prop_get_responses = serde_json::json!({
        "200": {
            "description": "Property value (non-secret) or `{populated}` (secret).",
            "content": {
                "application/json": {
                    "schema": {
                        "oneOf": [
                            { "$ref": "#/components/schemas/PropResponse" },
                            { "$ref": "#/components/schemas/SecretResponse" }
                        ]
                    }
                }
            }
        },
        "404": error_responses["404"].clone(),
    });

    let http_credentials = serde_json::json!({
        "get": {
            "tags": ["config"],
            "summary": "List scoped credential metadata",
            "responses": {
                "200": {
                    "description": "Credential metadata. Secret values and references are omitted.",
                    "content": {"application/json": {"schema": {
                        "type": "object",
                        "required": ["encryption_enabled", "credentials", "unavailable_credentials"],
                        "properties": {
                            "encryption_enabled": {"type": "boolean"},
                            "unavailable_credentials": {"type": "array", "items": {"type": "string"}, "description": "Aliases with unreadable records. Only deletion is available; no secret material or decoding error is returned."},
                            "credentials": {"type": "array", "items": {
                                "type": "object",
                                "required": ["name", "origin", "kind", "http_use_allowed", "revision"],
                                "properties": {
                                    "name": {"type": "string"},
                                    "origin": {"type": "string"},
                                    "kind": {"type": "string"},
                                    "http_use_allowed": {"type": "boolean"},
                                    "revision": {"type": "string"},
                                    "header": {"type": ["string", "null"], "enum": ["bearer", "x_api_key", "token", null]}
                                }
                            }}
                        }
                    }}}
                },
                "403": {"description": "Authenticated operator required"},
                "503": {"description": "Credential catalog unavailable"}
            }
        },
        "post": {
            "tags": ["config"],
            "summary": "Create, replace or remove a scoped credential or update its grant",
            "description": "New aliases have no HTTP grant. Grant changes use a separate replace request with permissions.",
            "requestBody": {
                "required": true,
                "content": {"application/json": {"schema": {
                    "type": "object",
                    "required": ["name", "operation"],
                    "properties": {
                        "name": {"type": "string"},
                        "operation": {"type": "string", "enum": ["create", "replace", "delete"]},
                        "credential": {
                            "type": "object",
                            "required": ["origin", "auth"],
                            "properties": {
                                "origin": {"type": "string"},
                                "auth": {
                                    "type": "object",
                                    "required": ["kind"],
                                    "properties": {
                                        "kind": {"type": "string", "enum": ["api_key", "user_password"]},
                                        "header": {"type": "string", "enum": ["bearer", "x_api_key", "token"]},
                                        "username": {"type": "string", "writeOnly": true},
                                        "value": {"type": "string", "writeOnly": true},
                                        "password": {"type": "string", "writeOnly": true}
                                    }
                                }
                            }
                        },
                        "permissions": {
                            "type": "object",
                            "required": ["expected_revision", "http_use_allowed"],
                            "properties": {
                                "http_use_allowed": {"type": "boolean"},
                                "expected_revision": {"type": "string"}
                            }
                        }
                    }
                }}}
            },
            "responses": {
                "204": {"description": "Mutation saved"},
                "400": {"description": "Invalid credential or grant"},
                "403": {"description": "Authenticated operator required"},
                "409": {"description": "Alias already exists on create, is absent on replace/delete, has a stale grant revision, or changed on disk. Reload daemon configuration before editing an externally changed alias"},
                "412": {"description": "Initialized encryption required"},
                "423": {"description": "Alias is controlled by a daemon environment override. Change or remove that override and restart the daemon; no mutation was saved"},
                "422": {"description": "Existing credential record is unreadable; delete and recreate the alias before replacing it or changing its grant"},
                "503": {"description": "Configuration commit admission is temporarily unavailable"}
            }
        }
    });
    let paths = serde_json::json!({
        "/api/status": {
            "get": {
                "tags": ["status"],
                "summary": "Read gateway status",
                "description": "Returns the authenticated gateway status snapshot.",
                "parameters": [status_agent_param],
                "responses": {
                    "200": {
                        "description": "Current gateway status.",
                        "content": { "application/json": { "schema": { "$ref": "#/components/schemas/StatusResponse" } } }
                    }
                }
            }
        },
        "/api/openrouter/credits": {
            "get": {
                "tags": ["providers"],
                "summary": "Read OpenRouter account credits",
                "description": "Returns account-level OpenRouter credit totals only when an enabled agent uses a configured OpenRouter alias and that alias has working inference and management API credentials. Secrets are never returned. Otherwise responds with 204 so dashboard clients can omit the balance card.",
                "responses": {
                    "200": {
                        "description": "Current OpenRouter account credit totals.",
                        "content": { "application/json": { "schema": { "$ref": "#/components/schemas/OpenRouterCreditsResponse" } } }
                    },
                    "204": {
                        "description": "OpenRouter credit reporting is not configured or the credits API is unavailable."
                    },
                    "401": {
                        "description": "A valid pairing-derived bearer token is required."
                    }
                }
            }
        },
        "/api/config/prop": {
            "get": {
                "tags": ["config"],
                "summary": "Read one property",
                "description": "Returns the user value for non-secret fields. For secret fields, returns `{path, populated}` only — never the value, length, or any encoded form.",
                "parameters": [path_param.clone()],
                "responses": prop_get_responses,
            },
            "put": {
                "tags": ["config"],
                "summary": "Set one property",
                "description": "Validates the resulting whole-config state, persists, and swaps in-memory. For secret fields, response carries `{populated: true}` only.",
                "requestBody": {
                    "required": true,
                    "content": { "application/json": { "schema": { "$ref": "#/components/schemas/PropPutBody" } } }
                },
                "responses": prop_get_responses,
            },
            "delete": {
                "tags": ["config"],
                "summary": "Reset one property to its default",
                "parameters": [path_param.clone()],
                "responses": prop_get_responses,
            },
        },
        "/api/config/http-credentials": http_credentials,
        "/api/config/plugin-tls-credentials": {
            "get": {
                "tags": ["config"],
                "summary": "List plugin TLS credential bindings",
                "description": "An authenticated operator receives binding metadata and configured state. Credential values are write-only.",
                "responses": {
                    "200": {
                        "description": "Credential binding metadata",
                        "content": {"application/json": {"schema": {
                            "type": "object",
                            "required": ["encryption_enabled", "credentials"],
                            "properties": {
                                "encryption_enabled": {"type": "boolean"},
                                "credentials": {"type": "array", "items": {
                                    "type": "object",
                                    "required": ["instance", "property", "configured", "profiles"],
                                    "properties": {
                                        "instance": {"type": "string"},
                                        "property": {"type": "string"},
                                        "configured": {"type": "boolean"},
                                        "profiles": {"type": "object", "additionalProperties": {"type": "array", "items": {"type": "string"}}}
                                    }
                                }}
                            }
                        }}}
                    },
                    "403": {"description": "Authenticated operator required"}
                }
            },
            "post": {
                "tags": ["config"],
                "summary": "Set, replace or delete a bound plugin TLS credential",
                "description": "Uses the existing encrypted plugin configuration. Deleting a credential removes the local value and can interrupt dependent TLS profiles.",
                "requestBody": {
                    "required": true,
                    "content": {"application/json": {"schema": {
                        "type": "object",
                        "required": ["instance", "property", "operation"],
                        "properties": {
                            "instance": {"type": "string"},
                            "property": {"type": "string"},
                            "operation": {"type": "string", "enum": ["create", "replace", "delete"]},
                            "value": {"type": "string", "writeOnly": true, "maxLength": 32768}
                        }
                    }}}
                },
                "responses": {
                    "200": {
                        "description": "Only the resulting configured state",
                        "content": {"application/json": {"schema": {
                            "type": "object", "required": ["configured"],
                            "properties": {"configured": {"type": "boolean"}}
                        }}}
                    },
                    "400": {"description": "Invalid credential request"},
                    "403": {"description": "Authenticated operator required"},
                    "404": {"description": "Binding not found"},
                    "409": {"description": "Credential state no longer matches the operation"},
                    "412": {"description": "Secret encryption and an initialized encryption key are required"}
                }
            }
        },
        "/api/config/list": {
            "get": {
                "tags": ["config"],
                "summary": "Enumerate properties",
                "description": "Returns every reachable path with its type, category, and onboard section. Secret entries carry `{populated, is_secret: true}` and no value.",
                "parameters": [prefix_param],
                "responses": {
                    "200": {
                        "description": "List of properties.",
                        "content": { "application/json": { "schema": { "$ref": "#/components/schemas/ListResponse" } } }
                    }
                }
            }
        },
        "/api/skills/slash-option-kinds": {
            "get": {
                "tags": ["skills"],
                "summary": "Typed slash-option kind registry",
                "description": "Returns the canonical set of typed slash-command option kinds and each kind's constraint capabilities (choices / numeric bounds / length bounds), built by walking the backend kind enum. Surfaces read this instead of restating the kind list.",
                "responses": {
                    "200": {
                        "description": "The slash-option kind registry.",
                        "content": { "application/json": { "schema": { "$ref": "#/components/schemas/SlashOptionKindsResult" } } }
                    }
                }
            }
        },
        "/api/plugins": {
            "get": {
                "tags": ["plugins"],
                "summary": "List plugin packages",
                "description": "Returns a request-time package catalog derived from canonical plugin config, host-admitted installed manifests, and the cached registry. Installed and registry versions remain separate facts. The endpoint is available without WASM support; `wasm_plugins_available` identifies that build-time limitation.",
                "responses": {
                    "200": {
                        "description": "The read-only plugin package catalog and source status.",
                        "content": { "application/json": { "schema": { "$ref": "#/components/schemas/PluginsResponse" } } }
                    },
                    "401": {
                        "description": "A valid pairing-derived bearer token is required."
                    }
                }
            }
        },
        "/api/config": {
            "patch": {
                "tags": ["config"],
                "summary": "Apply a JSON Patch (RFC 6902) document atomically",
                "description": "Operations execute in order against an in-memory copy; `Config::validate()` runs once at the end; on success the snapshot persists and swaps. On failure, on-disk and in-memory state are unchanged. `move`/`copy` return `op_not_supported`. `test` against a secret path returns `secret_test_forbidden`.\n\n**Drift guard:** if a patched path differs on disk or the comparison fails, returns 409 `config_changed_externally` unless the request carries `X-ZeroClaw-Override-Drift: true`. GET /api/config/drift?for_write=true to inspect first.",
                "parameters": [{
                    "name": "X-ZeroClaw-Override-Drift",
                    "in": "header",
                    "required": false,
                    "schema": { "type": "string", "enum": ["true"] },
                    "description": "Set to `true` to overwrite externally-edited values without confirmation."
                }],
                "requestBody": {
                    "required": true,
                    "content": {
                        "application/json": {
                            "schema": {
                                "type": "array",
                                "items": { "$ref": "#/components/schemas/PatchOp" }
                            }
                        }
                    }
                },
                "responses": {
                    "200": {
                        "description": "All operations applied and config saved.",
                        "content": { "application/json": { "schema": { "$ref": "#/components/schemas/PatchResponse" } } }
                    },
                    "400": error_responses["400"].clone(),
                    "404": error_responses["404"].clone(),
                    "409": error_responses["409"].clone(),
                    "500": error_responses["500"].clone(),
                }
            }
        },
        "/api/config/init": {
            "post": {
                "tags": ["config"],
                "summary": "Instantiate `None` nested sections with defaults",
                "parameters": [section_param],
                "responses": {
                    "200": {
                        "description": "Initialized section names (empty when nothing was uninitialized).",
                        "content": { "application/json": { "schema": { "$ref": "#/components/schemas/InitResponse" } } }
                    }
                }
            }
        },
        "/api/config/drift": {
            "get": {
                "tags": ["config"],
                "summary": "Drift between in-memory and on-disk config",
                "description": "Reload notices omit differences resolved by filling in built-in approvals on the existing default profile at startup. Secret entries carry only `{path, secret: true, drifted: true}`; secret values never leave the server.",
                "parameters": [{
                    "name": "for_write",
                    "in": "query",
                    "description": "Inspect PATCH conflicts before the startup approval merge. This does not override any conflict.",
                    "required": false,
                    "schema": { "type": "boolean", "default": false }
                }],
                "responses": {
                    "200": {
                        "description": "Drift summary.",
                        "content": { "application/json": { "schema": { "$ref": "#/components/schemas/DriftResponse" } } }
                    },
                    "400": {
                        "description": "Invalid for_write query parameter. Expected true or false.",
                        "content": { "text/plain": { "schema": { "type": "string" } } }
                    },
                    "409": {
                        "description": "With for_write=true, the saved configuration could not be compared.",
                        "content": error_responses["409"]["content"].clone()
                    }
                }
            }
        },
        "/api/config/reload-status": {
            "get": {
                "tags": ["config"],
                "summary": "Pending-reload flag for the running daemon",
                "description": "Returns `{pending_reload: true}` when one or more config writes have landed since the last `/admin/reload`. Distinct from `/api/config/drift`, which compares disk to in-memory; this flag fires on in-process PATCHes that hot-swap memory but still need subsystem re-init (channels, providers, scheduler) to take effect.",
                "responses": {
                    "200": {
                        "description": "Pending-reload flag.",
                        "content": { "application/json": { "schema": { "$ref": "#/components/schemas/ReloadStatusResponse" } } }
                    }
                }
            }
        },
        "/api/config/migrate": {
            "post": {
                "tags": ["config"],
                "summary": "Apply on-disk schema migration in place",
                "description": "Mirrors `zeroclaw config migrate`. Backs up the previous file as `config.toml.bak` before writing, and keeps the pre-upgrade original once per schema version as `config.toml.v<N>.backup`. Returns the migration notices.",
                "responses": {
                    "200": {
                        "description": "Migration applied (or already at the current schema version).",
                        "content": { "application/json": { "schema": { "$ref": "#/components/schemas/MigrateResponse" } } }
                    }
                }
            }
        },
        "/api/version/check": {
            "get": {
                "tags": ["version"],
                "summary": "Check for a newer release",
                "description": "Runs `zeroclaw update --check --json` server-side (1h cache, force-refreshable). Never fails the dashboard: on any error it still returns 200 with `is_newer: false` and an `error` string so the version badge degrades gracefully.",
                "parameters": [force_param, check_version_param],
                "responses": {
                    "200": {
                        "description": "Version comparison, or a soft-error envelope carrying `error`.",
                        "content": { "application/json": { "schema": { "$ref": "#/components/schemas/VersionCheckResponse" } } }
                    }
                }
            }
        },
        "/api/version/upgrade": {
            "post": {
                "tags": ["version"],
                "summary": "Apply an upgrade via `zeroclaw update`",
                "description": "Replaces the running binary and (opt-in) restarts the process. Gated by `gateway.allow_self_upgrade` (default off → 403). Single-flight: a concurrent call returns 409. Returns 202 with a `handoff_id`; poll `/api/version/upgrade/status` for progress. An empty body uses defaults (latest version, no auto-restart).",
                "requestBody": {
                    "required": false,
                    "content": { "application/json": { "schema": { "$ref": "#/components/schemas/UpgradeRequest" } } }
                },
                "responses": {
                    "202": {
                        "description": "Upgrade accepted; it runs on a detached task.",
                        "content": { "application/json": { "schema": { "$ref": "#/components/schemas/UpgradeAcceptedResponse" } } }
                    },
                    "400": version_error("Invalid JSON body, or `auto_restart` is not available in this environment (container/non-unix bare process)."),
                    "403": version_error("Self-upgrade is disabled (`gateway.allow_self_upgrade = false`)."),
                    "409": version_error("An upgrade is already in progress."),
                }
            }
        },
        "/api/version/upgrade/status": {
            "get": {
                "tags": ["version"],
                "summary": "Poll in-flight upgrade progress",
                "description": "Returns `{ state: \"idle\" }` when no upgrade has run this process, else the live phase (0..=6), the last ~50 log lines, and restart metadata. Pass `handoff_id` to scope the read to a specific run.",
                "parameters": [handoff_param],
                "responses": {
                    "200": {
                        "description": "Current upgrade progress.",
                        "content": { "application/json": { "schema": { "$ref": "#/components/schemas/UpgradeStatusResponse" } } }
                    },
                    "404": version_error("Unknown `handoff_id`."),
                }
            }
        }
    });

    let mut spec = serde_json::json!({
        "openapi": "3.1.0",
        "info": {
            "title": "ZeroClaw Gateway — Config CRUD",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Per-property CRUD endpoints over the same `Config` mutation core that `zeroclaw config get/set/list/init/migrate` uses on the CLI. See https://github.com/zeroclaw-labs/zeroclaw/issues/6175 for the full surface and acceptance checklist.",
        },
        "security": [{"bearerAuth": []}],
        "paths": paths,
        "components": components,
    });
    #[cfg(feature = "a2a")]
    augment_spec_with_a2a(
        &mut spec,
        schema_value::<zeroclaw_a2a::a2a::a2a_wire::JsonRpcRequest>(),
        schema_value::<zeroclaw_a2a::a2a::a2a_wire::Task>(),
        schema_value::<zeroclaw_a2a::a2a::a2a_wire::Message>(),
    );
    augment_spec_with_chat_completions(&mut spec);
    flatten_defs_into_components(&mut spec);
    spec
}

/// Add the OpenAI-compatible endpoint and its schemas to the spec. Separate
/// because `build_spec`'s literals are at the `json!` recursion limit.
#[cfg(feature = "schema-export")]
fn augment_spec_with_chat_completions(spec: &mut serde_json::Value) {
    use crate::api_chat_completions::{
        ChatCompletionChunk, ChatCompletionRequest, ChatCompletionResponse, ErrorResponse, PATH,
    };

    fn response_schema<T: schemars::JsonSchema>() -> serde_json::Value {
        let generator = schemars::generate::SchemaSettings::default()
            .for_serialize()
            .into_generator();
        generator.into_root_schema_for::<T>().to_value()
    }

    let schemas = &mut spec["components"]["schemas"];
    schemas["ChatCompletionRequest"] = schemars::schema_for!(ChatCompletionRequest).to_value();
    schemas["ChatCompletionResponse"] = response_schema::<ChatCompletionResponse>();
    schemas["ChatCompletionChunk"] = response_schema::<ChatCompletionChunk>();
    schemas["ChatCompletionError"] = response_schema::<ErrorResponse>();
    spec["paths"][PATH] = serde_json::json!({
        "post": {
            "tags": ["chat"],
            "summary": "Run an agent turn through the OpenAI chat completions shape",
            "description": "Off unless `gateway.chat_completions_enabled` is set. `model` selects a ZeroClaw agent; tools run inside ZeroClaw and their results are never returned. Generation settings such as `temperature` and `max_tokens` are refused with `unsupported_parameter`.",
            "parameters": [{
                "name": "x-session-key",
                "in": "header",
                "required": false,
                "schema": { "type": "string", "pattern": "^[A-Za-z0-9_-]+$" },
                "description": "Session to continue. Generated when absent and returned in the response header of the same name."
            }],
            "requestBody": {
                "required": true,
                "content": { "application/json": { "schema": { "$ref": "#/components/schemas/ChatCompletionRequest" } } }
            },
            "responses": {
                "200": {
                    "description": "One completion, or with `stream: true` server-sent events whose `data:` is a chunk (or an error object) and finally `[DONE]`.",
                    "headers": {
                        "x-session-key": { "schema": { "type": "string" }, "description": "The session the turn was saved to." }
                    },
                    "content": {
                        "application/json": { "schema": { "$ref": "#/components/schemas/ChatCompletionResponse" } },
                        "text/event-stream": { "schema": { "$ref": "#/components/schemas/ChatCompletionChunk" } }
                    }
                },
                "400": {
                    "description": "Invalid request, unsupported parameter, unknown agent or tool, or a session this agent does not own. `error.param` names the field.",
                    "content": { "application/json": { "schema": { "$ref": "#/components/schemas/ChatCompletionError" } } }
                },
                "401": {
                    "description": "A valid pairing-derived bearer token is required.",
                    "content": { "application/json": { "schema": { "$ref": "#/components/schemas/ChatCompletionError" } } }
                },
                "404": {
                    "description": "The endpoint is not enabled (`gateway.chat_completions_enabled`).",
                    "content": { "application/json": { "schema": { "$ref": "#/components/schemas/ChatCompletionError" } } }
                },
                "408": {
                    "description": "The request exceeded `gateway.long_running_request_timeout_secs`.",
                    "content": { "application/json": { "schema": { "$ref": "#/components/schemas/ChatCompletionError" } } }
                },
                "409": {
                    "description": "The turn was cancelled, or its session was deleted.",
                    "content": { "application/json": { "schema": { "$ref": "#/components/schemas/ChatCompletionError" } } }
                },
                "413": {
                    "description": "The body exceeds 1 MiB.",
                    "content": { "application/json": { "schema": { "$ref": "#/components/schemas/ChatCompletionError" } } }
                },
                "415": {
                    "description": "The body is not `application/json`.",
                    "content": { "application/json": { "schema": { "$ref": "#/components/schemas/ChatCompletionError" } } }
                },
                "429": {
                    "description": "Rate limited, locked out after failed authentication, or the session is busy.",
                    "content": { "application/json": { "schema": { "$ref": "#/components/schemas/ChatCompletionError" } } }
                },
                "500": {
                    "description": "The turn failed. `x-should-retry: false` marks a turn that had started.",
                    "content": { "application/json": { "schema": { "$ref": "#/components/schemas/ChatCompletionError" } } }
                },
                "503": {
                    "description": "The agent, its model or its session store is not available.",
                    "content": { "application/json": { "schema": { "$ref": "#/components/schemas/ChatCompletionError" } } }
                }
            }
        }
    });
}

/// Add the A2A task endpoint and its request/response schemas to the spec.
/// Gated on `feature = "a2a"` so `--no-default-features --features
/// schema-export` (a2a off) still compiles and renders a coherent spec.
#[cfg(all(feature = "schema-export", feature = "a2a"))]
fn augment_spec_with_a2a(
    spec: &mut serde_json::Value,
    task_request_schema: serde_json::Value,
    task_schema: serde_json::Value,
    message_schema: serde_json::Value,
) {
    if let Some(schemas) = spec
        .pointer_mut("/components/schemas")
        .and_then(|v| v.as_object_mut())
    {
        schemas.insert("A2aTaskRequest".to_string(), task_request_schema);
        schemas.insert("A2aTask".to_string(), task_schema);
        schemas.insert("A2aMessage".to_string(), message_schema);
        // The success `result` is the flat A2A oneof shape
        // (`{"task": {...}}` / `{"message": {...}}`). The `SendMessageResponse`
        // enum's derived JsonSchema would emit an externally-tagged
        // `oneOf` with `Task`/`Message` branches each wrapping an extra
        // `task`/`message` property, which does not match the custom
        // serializer's wire shape and would make a schema-generated client
        // reject real responses. Describe the flat union explicitly.
        schemas.insert(
            "A2aSendMessageResponse".to_string(),
            serde_json::json!({
                "oneOf": [
                    {
                        "type": "object",
                        "required": ["task"],
                        "additionalProperties": false,
                        "properties": {
                            "task": { "$ref": "#/components/schemas/A2aTask" }
                        }
                    },
                    {
                        "type": "object",
                        "required": ["message"],
                        "additionalProperties": false,
                        "properties": {
                            "message": { "$ref": "#/components/schemas/A2aMessage" }
                        }
                    }
                ]
            }),
        );
        // JSON-RPC 2.0 envelope whose `result` is the Task/Message union the
        // handler actually returns (matches the checked-in fixtures): not a
        // bare A2aTask. `result` is absent on a JSON-RPC error response.
        schemas.insert(
            "A2aJsonRpcResponse".to_string(),
            serde_json::json!({
                "type": "object",
                "properties": {
                    "jsonrpc": { "type": "string" },
                    "id": {},
                    "result": { "$ref": "#/components/schemas/A2aSendMessageResponse" },
                    "error": {
                        "type": "object",
                        "properties": {
                            "code": { "type": "integer" },
                            "message": { "type": "string" },
                            "data": {}
                        }
                    }
                },
                "required": ["jsonrpc", "id"]
            }),
        );
    }
    if let Some(paths) = spec.pointer_mut("/paths").and_then(|v| v.as_object_mut()) {
        paths.insert(
            "/a2a/{alias}".to_string(),
            serde_json::json!({
                "post": {
                    "tags": ["a2a"],
                    "summary": "Send a task to a published A2A agent",
                    "description": "JSON-RPC 2.0 endpoint for one published agent. Only the v1 `SendMessage` method is handled (the request must carry `A2A-Version: 1.0`): the message `parts` carrying a `text` branch are joined into the agent prompt, the agent runs one turn, and a `SendMessageResponse` whose `task` branch carries the completed A2A `Task` is returned. Requires a pairing-derived bearer token (the turn is tool-enabled, so it is never served unauthenticated). Unpublished or disabled aliases return 404. The server must be enabled (`[a2a.server] enabled`) and the alias published (`[agents.<alias>.a2a] published`).",
                    "parameters": [
                        {
                            "name": "alias",
                            "in": "path",
                            "required": true,
                            "schema": { "type": "string" },
                            "description": "Published agent alias, as listed in the discovery catalog."
                        },
                        {
                            "name": "A2A-Version",
                            "in": "header",
                            "required": true,
                            "schema": { "type": "string" },
                            "description": "A2A protocol version. This server only accepts `1.0`; any other value returns a `VERSION_NOT_SUPPORTED` error."
                        }
                    ],
                    "requestBody": {
                        "required": true,
                        "content": { "application/json": { "schema": { "$ref": "#/components/schemas/A2aTaskRequest" } } }
                    },
                    "responses": {
                        "200": {
                            "description": "JSON-RPC response. On success `result` is a `SendMessageResponse` whose `task` branch carries the completed A2A `Task` or whose `message` branch carries a direct reply; on a JSON-RPC error (unknown method, bad params, unsupported version) `error` carries the code, message, and (for A2A-specific errors) a `data.reason` field.",
                            "content": { "application/json": { "schema": { "$ref": "#/components/schemas/A2aJsonRpcResponse" } } }
                        },
                        "401": {
                            "description": "Missing or invalid bearer token while pairing is required."
                        },
                        "404": {
                            "description": "Server disabled, alias unpublished, or alias unknown."
                        }
                    }
                }
            }),
        );
    }
}

#[cfg(feature = "schema-export")]
fn flatten_defs_into_components(spec: &mut serde_json::Value) {
    use serde_json::Value;

    let mut hoisted: serde_json::Map<String, Value> = serde_json::Map::new();
    collect_defs(spec, &mut hoisted);
    if let Some(schemas) = spec
        .pointer_mut("/components/schemas")
        .and_then(|v| v.as_object_mut())
    {
        for (k, v) in hoisted {
            schemas.entry(k).or_insert(v);
        }
    }
    rewrite_refs(spec);
    strip_defs(spec);
}

#[cfg(feature = "schema-export")]
fn collect_defs(
    value: &mut serde_json::Value,
    out: &mut serde_json::Map<String, serde_json::Value>,
) {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(serde_json::Value::Object(defs)) = map.get("$defs") {
                for (name, schema) in defs {
                    out.entry(name.clone()).or_insert_with(|| schema.clone());
                }
            }
            for (_, child) in map.iter_mut() {
                collect_defs(child, out);
            }
        }
        serde_json::Value::Array(arr) => {
            for child in arr.iter_mut() {
                collect_defs(child, out);
            }
        }
        _ => {}
    }
}

#[cfg(feature = "schema-export")]
fn rewrite_refs(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(serde_json::Value::String(s)) = map.get_mut("$ref")
                && let Some(rest) = s.strip_prefix("#/$defs/")
            {
                *s = format!("#/components/schemas/{rest}");
            }
            for (_, child) in map.iter_mut() {
                rewrite_refs(child);
            }
        }
        serde_json::Value::Array(arr) => {
            for child in arr.iter_mut() {
                rewrite_refs(child);
            }
        }
        _ => {}
    }
}

#[cfg(feature = "schema-export")]
fn strip_defs(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            map.remove("$defs");
            for (_, child) in map.iter_mut() {
                strip_defs(child);
            }
        }
        serde_json::Value::Array(arr) => {
            for child in arr.iter_mut() {
                strip_defs(child);
            }
        }
        _ => {}
    }
}

#[cfg(not(feature = "schema-export"))]
pub fn build_spec() -> serde_json::Value {
    serde_json::json!({
        "openapi": "3.1.0",
        "info": {
            "title": "ZeroClaw Gateway",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "OpenAPI generation requires the `schema-export` feature; this build was compiled without it.",
        },
        "paths": {},
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "schema-export")]
    #[test]
    fn plugin_tls_mutation_success_describes_the_write_only_result() {
        let spec = build_spec();
        let response =
            &spec["paths"]["/api/config/plugin-tls-credentials"]["post"]["responses"]["200"];
        let schema = &response["content"]["application/json"]["schema"];
        assert_eq!(schema["required"], serde_json::json!(["configured"]));
        assert_eq!(schema["properties"]["configured"]["type"], "boolean");
        assert_eq!(schema["properties"].as_object().unwrap().len(), 1);
    }

    #[cfg(feature = "schema-export")]
    #[test]
    fn drift_spec_documents_query_and_comparison_errors() {
        let spec = build_spec();
        let responses = &spec["paths"]["/api/config/drift"]["get"]["responses"];
        assert_eq!(
            responses["400"]["content"]["text/plain"]["schema"]["type"],
            "string"
        );
        assert_eq!(
            responses["409"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/ConfigApiError"
        );
    }

    #[cfg(feature = "schema-export")]
    #[test]
    fn spec_has_expected_paths() {
        let spec = build_spec();
        let paths = spec.get("paths").unwrap();
        assert!(paths.get("/api/config/prop").is_some());
        assert!(paths.get("/api/status").is_some());
        assert!(paths.get("/api/config/list").is_some());
        assert!(paths.get("/api/config").is_some());
        assert!(paths.get("/api/config/init").is_some());
        assert!(paths.get("/api/config/migrate").is_some());
        assert!(paths.get("/api/config/drift").is_some());
        assert!(paths.get("/api/config/reload-status").is_some());
        assert!(paths.get("/api/version/check").is_some());
        assert!(paths.get("/api/version/upgrade").is_some());
        assert!(paths.get("/api/version/upgrade/status").is_some());
        assert!(paths.get("/api/skills/slash-option-kinds").is_some());
        assert!(paths.get("/api/plugins").is_some());
        #[cfg(feature = "a2a")]
        assert!(paths.get("/a2a/{alias}").is_some());
    }

    #[cfg(feature = "schema-export")]
    #[test]
    fn chat_completions_documents_both_reply_forms_and_its_refusals() {
        let spec = build_spec();
        let post = &spec["paths"][crate::api_chat_completions::PATH]["post"];
        let ok = &post["responses"]["200"]["content"];
        assert_eq!(
            ok["application/json"]["schema"]["$ref"],
            "#/components/schemas/ChatCompletionResponse"
        );
        assert_eq!(
            ok["text/event-stream"]["schema"]["$ref"],
            "#/components/schemas/ChatCompletionChunk"
        );
        for status in [
            "400", "401", "404", "408", "409", "413", "415", "429", "500", "503",
        ] {
            assert_eq!(
                post["responses"][status]["content"]["application/json"]["schema"]["$ref"],
                "#/components/schemas/ChatCompletionError",
                "{status}"
            );
        }
        assert!(post["security"].is_null(), "inherits the global bearerAuth");
        let request = &spec["components"]["schemas"]["ChatCompletionRequest"]["properties"];
        for refused in crate::api_chat_completions::UNSUPPORTED_PARAMETERS {
            assert!(request.get(*refused).is_none(), "{refused} is advertised");
        }
        assert!(request.get("messages").is_some());
    }

    #[cfg(feature = "schema-export")]
    #[test]
    fn spec_registers_version_schemas() {
        let spec = build_spec();
        let schemas = spec.pointer("/components/schemas").unwrap();
        assert!(schemas.get("VersionCheckResponse").is_some());
        assert!(schemas.get("UpgradeRequest").is_some());
        assert!(schemas.get("UpgradeAcceptedResponse").is_some());
        assert!(schemas.get("UpgradeStatusResponse").is_some());
        assert!(schemas.get("VersionError").is_some());
        // The `state` enum is hoisted out of UpgradeStatusResponse's `$defs`
        // into top-level components by `flatten_defs_into_components`.
        assert!(schemas.get("UpgradeStatusState").is_some());
        // Refs must be rewritten to point at the hoisted component, not `$defs`.
        let spec_str = serde_json::to_string(&spec).unwrap();
        assert!(!spec_str.contains("#/$defs/"));
    }

    #[cfg(feature = "schema-export")]
    #[test]
    fn status_contract_schema_is_nullable_and_path_is_query_scoped() {
        let spec = build_spec();
        let schemas = spec.pointer("/components/schemas").unwrap();
        let status = schemas.get("StatusResponse").expect("status schema");
        let status_required = status
            .get("required")
            .and_then(serde_json::Value::as_array)
            .expect("StatusResponse required fields");
        for field in ["model_provider", "temperature", "agent_alias"] {
            assert!(
                status_required
                    .iter()
                    .any(|value| value.as_str() == Some(field)),
                "StatusResponse.{field} must remain present even when null"
            );
            let schema = status
                .pointer(&format!("/properties/{field}"))
                .unwrap_or_else(|| panic!("missing StatusResponse.{field}"));
            let encoded = serde_json::to_string(schema).unwrap();
            assert!(
                encoded.contains("null"),
                "StatusResponse.{field} must remain nullable: {schema}"
            );
        }

        let process = schemas.get("ProcessStats").expect("process schema");
        let process_required = process
            .get("required")
            .and_then(serde_json::Value::as_array)
            .expect("ProcessStats required fields");
        assert!(
            process_required
                .iter()
                .any(|value| value.as_str() == Some("cpu_percent")),
            "ProcessStats.cpu_percent must remain present even when null"
        );
        let cpu_percent = process
            .pointer("/properties/cpu_percent")
            .expect("ProcessStats.cpu_percent schema");
        assert!(
            serde_json::to_string(cpu_percent).unwrap().contains("null"),
            "ProcessStats.cpu_percent must remain nullable: {cpu_percent}"
        );

        let mdns_peer = schemas.get("MdnsPeerSnapshot").expect("mDNS peer schema");
        let mdns_required = mdns_peer
            .get("required")
            .and_then(serde_json::Value::as_array)
            .expect("MdnsPeerSnapshot required fields");
        assert!(
            mdns_required
                .iter()
                .any(|value| value.as_str() == Some("path_prefix")),
            "MdnsPeerSnapshot.path_prefix must remain present even when null"
        );
        let path_prefix = mdns_peer
            .pointer("/properties/path_prefix")
            .expect("MdnsPeerSnapshot.path_prefix schema");
        assert!(
            serde_json::to_string(path_prefix).unwrap().contains("null"),
            "MdnsPeerSnapshot.path_prefix must remain nullable: {path_prefix}"
        );

        let component_health = schemas
            .get("ComponentHealth")
            .expect("component health schema");
        let component_required = component_health
            .get("required")
            .and_then(serde_json::Value::as_array)
            .expect("ComponentHealth required fields");
        for field in ["last_ok", "last_error"] {
            assert!(
                component_required
                    .iter()
                    .any(|value| value.as_str() == Some(field)),
                "ComponentHealth.{field} must remain present even when null"
            );
            let schema = component_health
                .pointer(&format!("/properties/{field}"))
                .unwrap_or_else(|| panic!("missing ComponentHealth.{field}"));
            assert!(
                serde_json::to_string(schema).unwrap().contains("null"),
                "ComponentHealth.{field} must remain nullable: {schema}"
            );
        }

        let status_get = spec.pointer("/paths/~1api~1status/get").unwrap();
        assert_eq!(
            status_get.pointer("/parameters/0/name"),
            Some(&serde_json::Value::String("agent".into()))
        );
        assert_eq!(
            status_get.pointer("/responses/200/content/application~1json/schema/$ref"),
            Some(&serde_json::Value::String(
                "#/components/schemas/StatusResponse".into()
            ))
        );
    }

    #[cfg(feature = "schema-export")]
    #[test]
    fn config_api_schemas_keep_operator_descriptions() {
        let spec = build_spec();
        let cases = [
            ("/components/schemas/PatchOp/description", "JSON Patch"),
            (
                "/components/schemas/PatchResponse/properties/warnings/description",
                "Non-fatal validation warnings",
            ),
            (
                "/components/schemas/ListEntry/description",
                "Single entry in the list response",
            ),
            (
                "/components/schemas/DriftEntry/description",
                "in-memory Config diverges",
            ),
            (
                "/components/schemas/ReloadStatusResponse/properties/pending_reload/description",
                "subsystem re-instantiation",
            ),
        ];

        for (pointer, expected) in cases {
            let description = spec
                .pointer(pointer)
                .and_then(serde_json::Value::as_str)
                .unwrap_or_else(|| panic!("missing generated description at {pointer}"));
            assert!(
                description.contains(expected),
                "description at {pointer} must retain `{expected}`: {description}",
            );
        }
    }

    #[test]
    fn spec_registers_plugin_catalog_schemas() {
        let spec = build_spec();
        let schemas = spec.pointer("/components/schemas").unwrap();
        for schema in [
            "InstalledPluginPackage",
            "AvailablePluginPackage",
            "PluginCatalogEntry",
            "PluginCatalogIssue",
            "PluginsResponse",
        ] {
            assert!(schemas.get(schema).is_some(), "missing schema {schema}");
        }
        assert_eq!(
            spec.pointer(
                "/paths/~1api~1plugins/get/responses/200/content/application~1json/schema/$ref"
            )
            .and_then(serde_json::Value::as_str),
            Some("#/components/schemas/PluginsResponse")
        );
    }

    #[cfg(all(feature = "schema-export", feature = "a2a"))]
    #[test]
    fn spec_registers_a2a_task_schemas() {
        let spec = build_spec();
        let schemas = spec.pointer("/components/schemas").unwrap();
        assert!(schemas.get("A2aTaskRequest").is_some());
        assert!(schemas.get("A2aTask").is_some());
        // W2: the 200 response must describe the JSON-RPC envelope whose
        // `result` is the Task/Message union, not a bare A2aTask.
        assert!(schemas.get("A2aSendMessageResponse").is_some());
        // The union component must describe the flat A2A oneof shape
        // (`{"task":...}` / `{"message":...}`), not the derived enum's
        // externally-tagged `Task`/`Message` wrapper branches.
        let union = schemas
            .get("A2aSendMessageResponse")
            .expect("union component")
            .clone();
        let branches = union["oneOf"].as_array().expect("flat oneOf union");
        let branch_paths: Vec<_> = branches
            .iter()
            .map(|b| {
                format!(
                    "{}->{}",
                    b["required"][0].as_str().unwrap(),
                    b["properties"][b["required"][0].as_str().unwrap()]["$ref"]
                        .as_str()
                        .unwrap_or_default()
                )
            })
            .collect();
        assert_eq!(
            branch_paths.len(),
            2,
            "exactly two branches: {branch_paths:?}"
        );
        assert!(
            branch_paths
                .iter()
                .any(|p| p == "task->#/components/schemas/A2aTask"),
            "task branch must reference A2aTask: {branch_paths:?}"
        );
        assert!(
            branch_paths
                .iter()
                .any(|p| p == "message->#/components/schemas/A2aMessage"),
            "message branch must reference A2aMessage: {branch_paths:?}"
        );
        let envelope = schemas
            .get("A2aJsonRpcResponse")
            .expect("envelope component")
            .clone();
        assert_eq!(
            envelope["properties"]["result"]["$ref"],
            "#/components/schemas/A2aSendMessageResponse"
        );
        let resp_schema = spec
            .pointer(
                "/paths/~1a2a~1{alias}/post/responses/200/content/application~1json/schema/$ref",
            )
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        assert_eq!(resp_schema, "#/components/schemas/A2aJsonRpcResponse");
    }

    #[cfg(feature = "schema-export")]
    #[test]
    fn spec_declares_bearer_auth() {
        let spec = build_spec();
        let scheme = spec
            .pointer("/components/securitySchemes/bearerAuth/scheme")
            .and_then(|v| v.as_str());
        assert_eq!(scheme, Some("bearer"));
    }

    #[tokio::test]
    async fn docs_route_sets_own_csp_admitting_scalar_cdn() {
        let response = handle_docs().await;
        let csp = response
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .expect("docs route must set its own CSP")
            .to_str()
            .unwrap();
        assert!(
            csp.contains("script-src 'self' 'unsafe-inline' https://cdn.jsdelivr.net"),
            "docs CSP must admit the Scalar CDN script: {csp}"
        );
    }

    #[test]
    fn docs_html_pins_scalar_with_sri() {
        // include_str! is what handle_docs serves; assert the pin + SRI here so
        // a regression cannot silently drop them without touching the handler.
        let html = include_str!("openapi_docs.html");
        assert!(
            html.contains(
                "cdn.jsdelivr.net/npm/@scalar/api-reference@1.76.3/dist/browser/standalone.js"
            ),
            "docs page must pin an exact Scalar version"
        );
        assert!(
            html.contains(r#"integrity="sha384-H/jJ+XQ0S+5wKmVCrODlHKRKyDzdSBog4sUPc+AQTZddtU1FyQsiCrA47EUte2Fd""#),
            "docs page must set Subresource Integrity on the Scalar script"
        );
        assert!(
            html.contains(r#"crossorigin="anonymous""#),
            "SRI requires crossorigin=anonymous"
        );
        assert!(
            !html.contains(r#"src="https://cdn.jsdelivr.net/npm/@scalar/api-reference""#),
            "unversioned Scalar CDN URL must not remain"
        );
    }

    #[test]
    fn docs_csp_survives_default_security_layer() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(DOCS_CSP),
        );
        crate::security_headers::inject(&mut headers, false);
        let csp = headers
            .get(header::CONTENT_SECURITY_POLICY)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(
            csp.contains("https://cdn.jsdelivr.net"),
            "default layer must not clobber the handler-owned docs CSP: {csp}"
        );
    }

    #[test]
    #[cfg(feature = "schema-export")]
    fn scoped_credential_openapi_marks_secret_inputs_write_only() {
        let spec = build_spec();
        let path = &spec["paths"]["/api/config/http-credentials"];
        assert!(path["get"]["responses"]["200"].is_object());
        assert!(
            path["get"]["responses"]["200"]["content"]["application/json"]["schema"]["properties"]
                ["credentials"]["items"]["properties"]["header"]["enum"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("token"))
        );
        assert!(path["post"]["responses"]["204"].is_object());
        assert!(path["post"]["responses"]["409"].is_object());
        assert!(path["post"]["responses"]["422"].is_object());
        assert!(path["post"]["responses"]["503"].is_object());
        assert!(path["post"]["responses"]["404"].is_null());
        assert_eq!(
            path["get"]["responses"]["200"]["content"]["application/json"]["schema"]["properties"]
                ["unavailable_credentials"]["items"]["type"],
            "string"
        );
        let auth = &path["post"]["requestBody"]["content"]["application/json"]["schema"]["properties"]
            ["credential"]["properties"]["auth"]["properties"];
        for name in ["value", "password", "username"] {
            assert_eq!(auth[name]["writeOnly"], true);
        }
        let permissions = &path["post"]["requestBody"]["content"]["application/json"]["schema"]["properties"]
            ["permissions"];
        assert_eq!(
            permissions["required"],
            serde_json::json!(["expected_revision", "http_use_allowed"])
        );
    }

    #[cfg(all(feature = "schema-export", feature = "a2a"))]
    #[test]
    fn a2a_task_operation_requires_bearer_auth() {
        let spec = build_spec();
        // No per-operation security override: the endpoint inherits the
        // global `bearerAuth` requirement. A tool-enabled agent turn is never
        // served unauthenticated.
        let security = spec.pointer("/paths/~1a2a~1{alias}/post/security");
        assert_eq!(security, None);
        let global = spec
            .pointer("/security")
            .and_then(|v| v.as_array())
            .expect("global security present");
        assert!(
            global
                .iter()
                .any(|scheme| scheme.get("bearerAuth").is_some()),
            "global security must require bearerAuth"
        );
    }
}
