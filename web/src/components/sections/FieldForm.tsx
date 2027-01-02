// Shared form renderer for a section's fields. Used by both /quickstart and
// /config. Walks the entries returned by GET /api/config/list?prefix=...,
// dispatches each input by `kind` (no value-sniffing), and submits all
// changed fields as one PATCH on save.
//
// Per-field behavior:
//  * bool       → <select> true/false
//  * enum       → <select> with enum_variants
//  * string-array → <textarea>, one value per line
//  * integer/float → <input type="number">
//  * secret     → "set" indicator + Change when populated; masked input with
//    a reveal/hide toggle when unset or changing
//  * provider model field (path matches `model_providers.<name>.model`) →
//    fetches /api/config/catalog/models?provider=<name>, populates a
//    <datalist>; on fetch failure falls back to free-text with help text.
//  * everything else → <input type="text">
//
// Each field carries an optional comment input (per-PATCH-op `comment`).
//
// On error: structured ApiError envelope binds inline to the field by .path.

import {
  forwardRef,
  useCallback,
  useEffect,
  useImperativeHandle,
  useMemo,
  useRef,
  useState,
} from "react";
import type { KeyboardEvent, ReactNode } from "react";
import { Link } from "react-router-dom";
import {
  ExternalLink,
  FolderOpen,
  List as ListIcon,
  LoaderCircle,
  MessageSquarePlus,
  Plus,
  Save,
  Trash2,
  Type as TypeIcon,
  X,
} from "lucide-react";
import DirectoryPicker from "./DirectoryPicker";
import { SecretField } from "./SecretField";
import ToolPicker from "@/components/ToolPicker";
import ToolPermissionGrid, {
  type ToolPermissionGridValue,
} from "@/components/ToolPermissionGrid";
import { profileLevelFromDraft, parseOptionalAllowedTools, parseDenyAllToolsDraft, serializeAllowedTools } from "@/components/ToolPermissionGrid.logic";
import { Badge, Button, ComboBox, Select } from "@/components/ui";
import type { BadgeTone } from "@/components/ui";
import { t } from "@/lib/i18n";
import {
  ApiError,
  descriptionForPath,
  fetchConfigSchema,
  getAgentOptions,
  getCatalogModels,
  getChannels,
  listProps,
  mcpRequiredByTransport,
  objectArrayElementProps,
  patchConfig,
  resolveAliasSource,
  type AgentOptionsResponse,
  type ConfigApiError,
  type DriftEntry,
  type ListResponseEntry,
  type ObjectArrayPropMeta,
  type PatchOp,
} from "../../lib/api";
import {
  invalidNumberDraftMessage,
  invalidNumberDraftPath,
  useConfigDraft,
} from "../../lib/draftStore";
import { fuzzyFilter } from "../../lib/fuzzy";
import {
  SECRET_MAP_KIND,
  groupSecretMapEntries,
  secretMapEntryKey,
  secretMapKeyError,
} from "./secretMap.logic";
import { isOptionTypeHint, parseNumberDraft } from "./numberInput.logic";
import { isLocalModelProviderName, primeModelProviderCatalog } from "../../lib/modelProviders";
import EntityEnabledToggle from "../EntityEnabledToggle";
import AgentAvatarField from "./AgentAvatarField";

function entryValue(entry: ListResponseEntry): unknown {
  return entry.populated ? entry.value : undefined;
}

/**
 * Inline switch for a `bool` field. Track + thumb pattern with an
 * adjacent `true` / `false` label so the form stays readable when
 * dense. The component is dumb — it takes the current `value` and
 * fires `onChange(next)` on click; the parent owns the draft state.
 */
function BoolSwitch({
  id,
  value,
  onChange,
}: {
  id?: string;
  value: boolean;
  onChange: (next: boolean) => void;
}) {
  return (
    <button
      type="button"
      id={id}
      role="switch"
      aria-checked={value}
      onClick={() => onChange(!value)}
      className="inline-flex items-center gap-2 rounded-full px-1 py-1 select-none"
      style={{
        background: value
          ? "var(--color-status-success-alpha-08)"
          : "var(--pc-bg-elevated)",
        border: "1px solid",
        borderColor: value
          ? "var(--color-status-success-alpha-20)"
          : "var(--pc-border)",
      }}
    >
      <span
        className="relative inline-block h-4 w-7 rounded-full transition-colors"
        style={{
          background: value
            ? "var(--color-status-success)"
            : "var(--pc-border)",
        }}
      >
        <span
          className="absolute top-0.5 h-3 w-3 rounded-full bg-white transition-all"
          style={{ left: value ? "calc(100% - 14px)" : "2px" }}
        />
      </span>
      <span
        className="text-xs font-medium pr-2"
        style={{
          color: value ? "var(--color-status-success)" : "var(--pc-text-muted)",
        }}
      >
        {value ? "true" : "false"}
      </span>
    </button>
  );
}

interface FieldFormProps {
  /** Dotted prefix to fetch fields under, e.g. `model_providers.anthropic`. */
  prefix: string;
  /** Called after a successful save; parent typically advances or refreshes. */
  onSaved?: () => void;
  /** Hide the trash icon (per-prop reset) when the parent doesn't want it. */
  showDelete?: boolean;
  /** Optional title rendered above the form. */
  title?: string;
  /** Drift entries from the page-level fetch — passed through so each
   *  drifted field renders an inline `in-memory: [...] / on-disk: [...]`
   *  comparison next to its label. Empty / undefined when nothing drifted. */
  drift?: DriftEntry[];
  /** Filter for which entries this form renders. Returning false hides
   *  the entry. Used to partition a section's fields across tabs (e.g.
   *  Model providers: Connection / Model / Advanced). By default, the
   *  form still fetches every entry under `prefix`; the predicate only
   *  gates rendering, so saves still validate against the full
   *  server-side config. */
  includePath?: (path: string) => boolean;
  /** When true, `includePath` also limits save, dirty-count, and
   *  successful-save discard scope. Use this when hidden fields belong to a
   *  different editor, not just another tab of the same editor. */
  scopeActionsToIncludedPaths?: boolean;
  /** Render the save bar as a normal inline element instead of
   *  `sticky bottom-0`. Set when the FieldForm is embedded inside a
   *  taller composite editor (e.g. an expandable rate-sheet row) where
   *  the sticky viewport-bottom behavior would conflict with sibling
   *  content rendered below the form. */
  inlineSaveBar?: boolean;
}

/** Imperative handle the parent uses to flush unsaved changes before
 *  advancing the wizard. Resolves `true` when the form was clean or the
 *  save succeeded; `false` if the save failed (so the parent can stop). */
export interface FieldFormHandle {
  flushSave: () => Promise<boolean>;
}

function rendererFor(
  entry: ListResponseEntry,
): "bool" | "array" | "object" | "object-array" | "secret" | "select" | "alias-ref" | "number" | "text" {
  if (entry.is_secret) return "secret";
  switch (entry.kind) {
    case "bool":
      return "bool";
    case "string-array":
      return "array";
    case "object":
      return "object";
    case "object-array":
      return "object-array";
    case "integer":
    case "float":
      return "number";
    case "enum":
      return entry.enum_variants && entry.enum_variants.length > 0
        ? "select"
        : "text";
    case "alias-ref":
      return "alias-ref";
    default:
      return "text";
  }
}

function isOptionalNumber(entry: ListResponseEntry): boolean {
  return rendererFor(entry) === "number" && isOptionTypeHint(entry.type_hint);
}

// The dotted path's LAST segment, de-kebab/de-snake'd into space-separated
// words (lower-case form — used for sorting/search).
function leafLabel(path: string): string {
  return (path.split(".").pop() ?? path).replace(/[-_]/g, " ");
}

function fieldShortLabel(entry: ListResponseEntry): string {
  return leafLabel(entry.path);
}

// Common acronyms that should render fully upper-cased in a humanized label
// (so `api_key` → "API Key", `mcp` → "MCP", not "Api Key" / "Mcp").
const LABEL_ACRONYMS = new Set([
  "api", "url", "uri", "id", "ip", "ui", "os", "db", "vm", "ai", "llm",
  "mcp", "tts", "acp", "ttl", "sop", "cpu", "ram", "gpu", "dns", "ssl",
  "tls", "json", "toml", "yaml", "csv", "sql", "jwt", "sse", "ws", "wss",
  "http", "https", "rpc", "grpc", "cli", "sdk", "pdf", "cwd", "env",
]);

// Humanize the schema-provided dotted path's LAST segment into a Title-ish
// label (de-kebab/de-snake, capitalize words, upper-case known acronyms).
// Purely a presentation transform of the schema's own path — no hardcoded field
// names — so the config renderer stays schema-driven. The dotted path
// itself remains visible as a secondary line for unambiguous identification.
function humanizeFieldLabel(path: string): string {
  return leafLabel(path)
    .trim()
    .split(/\s+/)
    .filter(Boolean)
    .map((w) =>
      LABEL_ACRONYMS.has(w.toLowerCase())
        ? w.toUpperCase()
        : w.charAt(0).toUpperCase() + w.slice(1),
    )
    .join(" ");
}

function setupFieldPriority(entry: ListResponseEntry): number {
  const leaf = entry.path.split(".").pop() ?? "";
  if (/^providers\.models\.[^.]+\.[^.]+\./.test(entry.path)) {
    const order = ["model", "api_key", "requires_openai_auth", "uri"];
    const idx = order.indexOf(leaf);
    if (idx >= 0) return idx;
  }
  if (/^agents\.[^.]+\./.test(entry.path)) {
    const order = [
      "enabled",
      "model_provider",
      "risk_profile",
      "runtime_profile",
      "channels",
    ];
    const idx = order.indexOf(leaf);
    if (idx >= 0) return idx;
  }
  if (entry.path === "memory.backend") return 0;
  if (/^risk_profiles\.[^.]+\./.test(entry.path)) {
    const idx = ["approval_mode", "allowed_commands", "sandbox_mode"].indexOf(
      leaf,
    );
    if (idx >= 0) return idx;
  }
  if (/^runtime_profiles\.[^.]+\./.test(entry.path)) {
    const idx = [
      "agentic",
      "max_iterations",
      "timeout_secs",
      "max_cost_usd",
    ].indexOf(leaf);
    if (idx >= 0) return idx;
  }
  return 100;
}

function setupRequirement(
  entry: ListResponseEntry,
  mcpTransport?: string | null,
  requiredByTransport?: Record<string, string> | null,
): { label: string; tone: "required" | "choice" | "optional" } | null {
  const leaf = entry.path.split(".").pop() ?? "";
  if (/^providers\.models\.[^.]+\.[^.]+\./.test(entry.path)) {
    const localProvider = isLocalModelProviderPath(entry.path);
    if (leaf === "model") return { label: t("fieldform.badge_required"), tone: "required" };
    if (leaf === "api_key") {
      return localProvider
        ? { label: t("fieldform.badge_optional_for_remote_auth"), tone: "optional" }
        : { label: t("fieldform.badge_required_for_api_key_auth"), tone: "required" };
    }
    if (leaf === "requires_openai_auth")
      return { label: t("fieldform.badge_auth_option"), tone: "choice" };
    if (leaf === "uri") return { label: t("fieldform.badge_endpoint_option"), tone: "choice" };
    return { label: t("fieldform.badge_optional"), tone: "optional" };
  }
  const topLevelAgentField =
    entry.path.match(/^agents\.[^.]+\.([^.]+)$/)?.[1] ?? null;
  if (topLevelAgentField) {
    if (
      ["enabled", "model_provider", "risk_profile", "runtime_profile"].includes(
        topLevelAgentField,
      )
    ) {
      return { label: t("fieldform.badge_required"), tone: "required" };
    }
    return { label: t("fieldform.badge_optional"), tone: "optional" };
  }
  if (
    /^risk_profiles\.[^.]+\./.test(entry.path) ||
    /^runtime_profiles\.[^.]+\./.test(entry.path)
  ) {
    return { label: t("fieldform.badge_advanced"), tone: "optional" };
  }
  if (entry.path === "memory.backend")
    return { label: t("fieldform.badge_recommended"), tone: "choice" };
  // MCP server command/url: required-ness tracks the chosen transport, not the
  // Rust type (see mcpFieldRequired). Badge names the transport it's for so the
  // operator knows why `command` is optional under http/sse (and vice versa).
  const mcpRequired = mcpFieldRequired(
    entry.path,
    mcpTransport,
    requiredByTransport,
  );
  if (mcpRequired !== null) {
    // `leaf` (declared at the top of this fn) is `command` | `url` here.
    if (mcpRequired) {
      return {
        label:
          leaf === "command"
            ? t("fieldform.badge_required_for_stdio")
            : t("fieldform.badge_required_for_http_sse"),
        tone: "required",
      };
    }
    return {
      label:
        leaf === "command"
          ? t("fieldform.badge_stdio_only")
          : t("fieldform.badge_http_sse_only"),
      tone: "optional",
    };
  }
  return null;
}

// Map the schema-derived requirement tone to a calm Badge tone. The label
// text is whatever `setupRequirement` produced from the schema path — only
// the tint is chosen here, so nothing is hardcoded.
function requirementBadgeTone(
  tone: "required" | "choice" | "optional",
): BadgeTone {
  if (tone === "required") return "warn";
  // `choice` and `optional` both render the calm `neutral` tint, so they
  // share the default below (the `choice` branch was identity with default).
  return "neutral";
}

function isLocalModelProviderPath(path: string): boolean {
  const provider = path.match(/^providers\.models\.([^.]+)\./)?.[1] ?? "";
  return isLocalModelProviderName(provider);
}

function modelFallbackExample(path: string): string {
  return isLocalModelProviderPath(path)
    ? "llama3.2"
    : "claude-sonnet-4-5-20251101";
}

function defaultInputValue(entry: ListResponseEntry): string {
  const v = entry.value;
  if (entry.kind === "string-array" || entry.kind === "object-array") {
    // API Returns the TOML/JSON array form as a string. Keep it as the
    // canonical draft shape; the row editor parses on render.
    if (typeof v === "string") return v === "<unset>" ? "[]" : v;
    if (Array.isArray(v)) return JSON.stringify(v);
    return "[]";
  }
  if (entry.kind === "object") {
    if (typeof v === "string") return v === "<unset>" ? "" : v;
    if (v !== null && typeof v === "object") return JSON.stringify(v);
    return "";
  }
  if (typeof v === "string") return v === "<unset>" ? "" : v;
  if (typeof v === "boolean") return v ? "true" : "false";
  if (Array.isArray(v)) return v.join("\n");
  return "";
}

function savedDraftInputs(entries: ListResponseEntry[]): Record<string, string> {
  return Object.fromEntries(
    entries.filter((entry) => !entry.is_secret)
      .map((entry) => [entry.path, defaultInputValue(entry)]),
  );
}

function parseInput(entry: ListResponseEntry, raw: string): unknown {
  switch (rendererFor(entry)) {
    case "bool":
      return raw === "true";
    case "array":
      return parseArrayDraft(raw);
    case "object-array": {
      const trimmed = raw.trim();
      if (!trimmed) return [];
      try {
        const parsed = JSON.parse(trimmed);
        return Array.isArray(parsed) ? parsed : [];
      } catch {
        return [];
      }
    }
    case "object": {
      // Structured fields (e.g. `chat_template_kwargs`, `provider_extra`)
      // save the parsed JSON object so config.toml stores an inline table.
      // TOML inline-table text is passed through for the server to parse;
      // invalid text is rejected there with a validation error.
      const trimmed = raw.trim();
      if (!trimmed) return null;
      try {
        const parsed = JSON.parse(trimmed);
        if (parsed !== null && typeof parsed === "object" && !Array.isArray(parsed)) {
          return parsed;
        }
        return raw;
      } catch {
        return raw;
      }
    }
    case "number": {
      // Section Save and Save all parse here; optional clears must stay `null`.
      return parseNumberDraft(entry.type_hint, raw, entry.kind === "integer");
    }
    default:
      return raw;
  }
}

// Object drafts are JSON objects (`{"a": 1}`) or TOML inline tables
// (`{ a = 1 }`); anything else is a validation error rather than a string.
function looksLikeObjectDraft(trimmed: string): boolean {
  try {
    const parsed = JSON.parse(trimmed);
    return parsed !== null && typeof parsed === "object" && !Array.isArray(parsed);
  } catch {
    return trimmed.startsWith("{") && trimmed.endsWith("}");
  }
}

// Parse the draft string for a Vec<String> field. Accepts the JSON-array
// form (the canonical shape both the chip editor and the textarea view
// emit), with comma- / newline-separated as a fallback for hand-typed
// freeform input. Trims whitespace and drops empty entries on save.
function parseArrayDraft(raw: string): string[] {
  const trimmed = raw.trim();
  if (!trimmed) return [];
  if (trimmed.startsWith("[")) {
    try {
      const parsed = JSON.parse(trimmed);
      if (Array.isArray(parsed)) {
        return parsed
          .map((v) => String(v))
          .map((s) => s.trim())
          .filter((s) => s.length > 0);
      }
    } catch {
      /* fall through to freeform split */
    }
  }
  return raw
    .split(/[\n,]/)
    .map((s) => s.trim())
    .filter((s) => s.length > 0);
}

function parseArrayRows(value: string): string[] {
  if (!value) return [];
  try {
    const parsed = JSON.parse(value);
    if (Array.isArray(parsed)) return parsed.map((v) => String(v));
  } catch {
    // Fallback: comma- or newline-separated freeform.
    return value
      .split(/[\n,]/)
      .map((s) => s.trim())
      .filter((s) => s.length > 0);
  }
  return [];
}

// `Option<Vec<String>>` carries a three-state distinction: None / [] / ["a"].
// Detected via type_hint so the chip editor can offer a separate "Clear (set
// to none)" affordance and the save path can emit `null` for empty + optional.
function isOptionalArray(typeHint: string): boolean {
  const compact = typeHint.replace(/\s+/g, "");
  return (
    compact.startsWith("Option<Vec<") || compact.startsWith("Option<HashSet<")
  );
}

// Reference-type fields name an alias of another section: their `type_hint`
// is a bare `*Ref` (e.g. `TtsProviderRef`, `TranscriptionProviderRef`,
// `ModelProviderRef`, `ChannelRef`). Even though they aren't wrapped in
// `Option<…>`, an EMPTY value is usually legitimate — it means "none" / unset.
// The exception is a ref that `setupRequirement` explicitly marks "Required"
// (e.g. an agent's `model_provider`), so the optional/required decision for
// refs is made at the call site against the badge, not here. Detected purely
// from the schema's own `type_hint` (the `Ref` suffix), nothing hardcoded.
function isReferenceField(typeHint: string): boolean {
  return typeHint.replace(/\s+/g, "").endsWith("Ref");
}

// A field is "required" (in the display-only validation sense) when its Rust
// type signature is NOT wrapped in `Option<…>`. Read purely from the schema's
// own `type_hint`, so nothing is hardcoded per field. Used only to surface an
// inline hint — the authoritative required/optional check still runs in
// `Config::validate()` on the server at save time. (Empty-able reference types
// are excused by `treatAsOptional` at the call site, not here, so a genuinely
// required ref like `model_provider` keeps its hint.)
function isRequiredField(typeHint: string): boolean {
  return !isOptionTypeHint(typeHint);
}

// MCP server entries (`mcp.servers.<name>.<leaf>`) carry a transport-conditional
// requirement the bare Rust type can't express: `command` is a non-optional
// `String` (so the generic rule would always read it "required") yet is ONLY
// needed for the stdio transport, while `url` is `Option<String>` (never
// client-required) yet IS mandatory for the http/sse transports. Mirror the
// server-side `validate_mcp_config` contract here so the badge + empty hint
// follow the chosen transport instead of the type. Returns null for any field
// that isn't one of these two transport-gated leaves (transport itself, args,
// headers, ...), leaving the generic `Option<...>` rule in charge.
// Which leaf each transport makes mandatory comes from the backend, not from a
// map kept here: `mcpRequiredByTransport` reads the `x-required-by-transport`
// metadata the server stamps onto the `McpServerConfig` schema, derived from
// `McpTransport::required_leaf` (the same relationship `validate_mcp_config`
// enforces). The form reads what the backend hands it, so a transport variant
// added backend-side classifies correctly with no change here. When the metadata
// is absent (a backend predating it) the map is null and required-ness is left
// UNCLASSIFIED rather than re-encoding the enum, so the generic `Option<...>`
// rule stays in charge.
function mcpFieldRequired(
  path: string,
  transport: string | null | undefined,
  requiredByTransport: Record<string, string> | null | undefined,
): boolean | null {
  const leaf = path.match(/^mcp\.servers\.[^.]+\.([^.]+)$/)?.[1];
  if (leaf !== "command" && leaf !== "url") return null;
  // Backend predates the x-required-by-transport metadata: do not assert
  // required-ness rather than guessing it from a hand-kept map.
  if (!requiredByTransport) return null;
  // Empty / unset transport defaults to stdio (the schema default).
  const t = (transport ?? "").trim().toLowerCase() || "stdio";
  const requiredLeaf = requiredByTransport[t];
  // Unknown transport (a variant the metadata has no rule for): do not assert
  // required-ness, so a new variant cannot be silently misclassified.
  if (!requiredLeaf) return null;
  return leaf === requiredLeaf;
}

// Resolve the live transport draft value for the `mcp.servers.<name>` group a
// given field belongs to, so the transport-conditional badge/hint update
// reactively when the operator flips the transport <select>. Falls back to the
// entry's saved/default value, then null when the field isn't an MCP server row.
function resolveMcpTransport(
  path: string,
  entries: ListResponseEntry[],
  draft: Record<string, string>,
): string | null {
  const name = path.match(/^mcp\.servers\.([^.]+)\./)?.[1];
  if (!name) return null;
  const transportPath = `mcp.servers.${name}.transport`;
  const drafted = draft[transportPath];
  if (drafted !== undefined && drafted.length > 0) return drafted;
  const entry = entries.find((e) => e.path === transportPath);
  return entry ? defaultInputValue(entry) : null;
}

// Display-only, pre-save validation derived entirely from the entry's own
// metadata (`kind` + `type_hint`). Returns a short message to show under the
// input (red), or null when the current draft value looks fine. This NEVER
// blocks typing and NEVER changes what gets serialized on save — the
// authoritative validation remains `Config::validate()` server-side, surfaced
// inline via the `.path`-bound `ConfigApiError`. Scope is deliberately narrow:
// only constraints we can read locally (a required scalar left empty; a
// non-numeric value in an integer/float field).
function validationHint(
  entry: ListResponseEntry,
  raw: string,
  // When the field's badge says it's optional, don't also flag an empty value
  // as "required". `isRequiredField` keys off `Option<…>`, but reference types
  // (e.g. `TtsProviderRef`, `TranscriptionProviderRef`) aren't `Option` yet are
  // legitimately empty ("= none"), so without this a field shows BOTH an
  // "Optional" badge and a red "required" hint. The server's
  // `Config::validate()` stays authoritative.
  treatAsOptional = false,
  // Live transport draft value for the enclosing `mcp.servers.<name>` group, so
  // the empty-required check on `command` / `url` tracks the chosen transport
  // rather than the bare Rust type. Null for non-MCP rows.
  mcpTransport?: string | null,
  // Backend-emitted transport->required-leaf map (see mcpRequiredByTransport);
  // null when the backend predates the metadata.
  requiredByTransport?: Record<string, string> | null,
): string | null {
  // Secrets: an empty box means "keep the stored value", never "cleared" —
  // so emptiness is never an error here.
  if (entry.is_secret) return null;
  const renderer = rendererFor(entry);
  const trimmed = raw.trim();

  if (renderer === "number" && trimmed.length > 0) {
    const n = Number(trimmed);
    if (!Number.isFinite(n)) {
      return entry.kind === "integer"
        ? t("cfg.field.validation.mustBeWholeNumber")
        : t("cfg.field.validation.mustBeNumber");
    }
    if (entry.kind === "integer" && !Number.isInteger(n)) {
      return t("cfg.field.validation.noDecimals");
    }
  }

  if (renderer === "object" && trimmed.length > 0 && !looksLikeObjectDraft(trimmed)) {
    return t("cfg.field.validation.mustBeObject");
  }

  // MCP transport-gated fields own their own required decision (command-for-
  // stdio / url-for-http-sse), overriding the generic Option<...> rule - `url` is
  // optional at the type level yet client-required under http/sse, and `command`
  // is type-required yet optional under http/sse.
  const mcpRequired = mcpFieldRequired(
    entry.path,
    mcpTransport,
    requiredByTransport,
  );
  if (mcpRequired !== null) {
    if (mcpRequired && renderer !== "bool" && trimmed.length === 0) {
      return t("cfg.field.validation.required");
    }
    return null;
  }

  // Required scalar left empty. Arrays/object-arrays carry their own three-state
  // semantics (empty list vs none) handled at save time, so we don't flag them.
  if (
    !treatAsOptional &&
    isRequiredField(entry.type_hint) &&
    renderer !== "array" &&
    renderer !== "object-array" &&
    renderer !== "bool" &&
    trimmed.length === 0
  ) {
    return t("cfg.field.validation.required");
  }

  return null;
}

// Per-provider+alias catalog cache. Cleared via clearFieldFormCatalogCaches() on
// nav so a new model alias added under (say) `anthropic` shows up the next
// time the user opens an agent form without a hard refresh.
let modelsCache: Record<
  string,
  { models: string[]; live: boolean; local: boolean }
> = {};

// In-flight `getAgentOptions()` promise so N FieldForm rows mounting at
// once share a single round-trip. Cleared when the request resolves;
// the response itself is NOT cached across mounts — each FieldForm mount
// triggers a fresh fetch so newly-created channels / agents / bundles
// surface immediately on the next form visit.
let agentOptionsPromise: Promise<AgentOptionsResponse> | null = null;
function loadAgentOptions(): Promise<AgentOptionsResponse> {
  if (agentOptionsPromise) return agentOptionsPromise;
  agentOptionsPromise = getAgentOptions().finally(() => {
    agentOptionsPromise = null;
  });
  return agentOptionsPromise;
}

// Generic alias-source resolution with in-flight de-dupe, keyed by the
// namespace `aliasRefSource` returns (the wire `alias_source`, else one derived
// from a recognized type_hint). Backs the schema-driven `kind === 'alias-ref'`
// picker.
// Backends that predate `PropKind::AliasRef` never send that kind, so this is
// never called there; otherwise it resolves the live values generically with
// no per-path special-casing, superseding the per-section maps below.
const aliasSourcePromises: Record<string, Promise<string[]> | undefined> = {};
function loadAliasSource(source: string): Promise<string[]> {
  const inflight = aliasSourcePromises[source];
  if (inflight) return inflight;
  const p = resolveAliasSource(source)
    .then((r) => r.values)
    .finally(() => {
      aliasSourcePromises[source] = undefined;
    });
  aliasSourcePromises[source] = p;
  return p;
}

/// Clear the per-provider model catalog cache. Called by Config.tsx when
/// the user navigates between sections so a model alias added under e.g.
/// `providers.models.anthropic` shows up the next time another agent's
/// `model_provider` dropdown is opened.
export function clearFieldFormCatalogCaches() {
  modelsCache = {};
}

// Single-select alias-ref fields on an agent: render as <select> with the
// matched options. Mandatory-vs-optional is enforced by `Config::validate()`
// at the backend on save — the frontend just submits whatever the user
// picks (including empty) and surfaces structured errors inline.
//
// Keys are snake_case to match `prop_fields()` emission (the macro at
// crates/zeroclaw-macros/src/lib.rs:1056 passes through snake_case Rust
// field name unchanged for the schema path).
const AGENT_SINGLE_ALIAS_FIELDS: Record<string, keyof AgentOptionsResponse> = {
  "model_provider": "model_providers",
  "risk_profile": "risk_profiles",
  "runtime_profile": "runtime_profiles",
  "memory_namespace": "memory_namespaces",
};

// Multi-select alias-ref fields on an agent: render as the chip editor with
// a `<datalist>` of the available aliases (no free text expected — the
// suggestions list is the canonical input source). Same snake_case
// convention as AGENT_SINGLE_ALIAS_FIELDS above.
const AGENT_MULTI_ALIAS_FIELDS: Record<string, keyof AgentOptionsResponse> = {
  channels: "channels",
  "skill_bundles": "skill_bundles",
  "knowledge_bundles": "knowledge_bundles",
  "mcp_bundles": "mcp_bundles",
  // Delegates is a subset of the configured agents — give it the same themed
  // multi-select (with agent suggestions) as the bundle fields, not free text.
  delegates: "agents",
};

// Peer-groups carry the same alias-ref shape as agents do: a single
// `channel` field (one-of the configured channels) plus an `agents`
// list (subset of configured agents). Mirror agent's picker UX so a
// peer-groups form doesn't fall back to free-text inputs.
const PEER_GROUP_SINGLE_ALIAS_FIELDS: Record<
  string,
  keyof AgentOptionsResponse
> = {
  channel: "channel_types",
};
const PEER_GROUP_MULTI_ALIAS_FIELDS: Record<
  string,
  keyof AgentOptionsResponse
> = {
  agents: "agents",
};

function agentFieldKey(path: string): string | null {
  const m = path.match(/^agents\.[^.]+\.(.+)$/);
  return m && m[1] ? m[1] : null;
}

function peerGroupFieldKey(path: string): string | null {
  const m = path.match(/^peer_groups\.[^.]+\.(.+)$/);
  return m && m[1] ? m[1] : null;
}

// Leaf-based single-alias reference map. The agent/peer-group maps above are
// gated on the `agents.*` / `peer_groups.*` prefix; this map matches the same
// clearly-referential fields by their dotted-path LEAF, in the same
// field-semantic spirit as the `…model` datalist and `allowed_tools` ToolPicker
// hooks (no hardcoded parent section). It is consulted only as a fallback when
// the prefixed maps don't apply, so existing behavior is unchanged. Each leaf's
// value is a single alias string of the target section — byte-identical to the
// free-text value it replaces — so the save/PATCH serialization is untouched.
// If the target section's aliases can't be fetched, the field FALLS BACK to the
// existing text input (the picker only renders when `agentOptions` is loaded
// and the option list is non-empty).
const LEAF_SINGLE_ALIAS_FIELDS: Record<string, keyof AgentOptionsResponse> = {
  model_provider: "model_providers",
  risk_profile: "risk_profiles",
  runtime_profile: "runtime_profiles",
  memory_namespace: "memory_namespaces",
};

// Resolve the single-alias reference section for a field by its path leaf.
// Returns null for anything not in the conservative reference map, leaving the
// field as free text.
function leafSingleAliasKind(path: string): keyof AgentOptionsResponse | null {
  const leaf = path.split(".").pop() ?? "";
  return LEAF_SINGLE_ALIAS_FIELDS[leaf] ?? null;
}

// `kind:"alias-ref"` fields carry a `<Type>Ref` type_hint naming the section
// they reference. Map it to the `resolve-alias-source` query value (the backend
// AliasSource variants). Used to DERIVE the source when the daemon emits the
// kind but omits `alias_source` (older builds): the generic resolver still works
// — covering provider refs (incl. tts/transcription/classifier) that have no
// AgentOptionsResponse list, so they get a real dropdown, not a stuck spinner.
const ALIAS_REF_TYPE_TO_SOURCE: Record<string, string> = {
  ModelProviderRef: "model_providers",
  TtsProviderRef: "tts_providers",
  TranscriptionProviderRef: "transcription_providers",
  RiskProfileRef: "risk_profiles",
  RuntimeProfileRef: "runtime_profiles",
  ChannelRef: "channels",
};

// The `resolve-alias-source` query value for an alias-ref entry: prefer the
// daemon-declared `alias_source`; else derive it from the `<Type>Ref` type_hint.
// Returns null for non-alias-ref entries or unmapped ref types.
function aliasRefSource(entry: ListResponseEntry): string | null {
  if (entry.kind !== "alias-ref") return null;
  if (entry.alias_source) return entry.alias_source;
  const m = entry.type_hint?.match(/(\w+Ref)\b/);
  return (m && ALIAS_REF_TYPE_TO_SOURCE[m[1] ?? ""]) ?? null;
}

// Cross-section navigation map for agent alias-ref fields. Each entry
// answers: "where does this field's source live in /config/?"
// Used both by the empty-state hint and the per-item edit-jump links.
const AGENT_ALIAS_SOURCE_PATH: Record<keyof AgentOptionsResponse, string> = {
  channels: "/config/channels",
  channel_types: "/config/channels",
  model_providers: "/config/providers",
  risk_profiles: "/config/risk_profiles",
  runtime_profiles: "/config/runtime_profiles",
  skill_bundles: "/config/skill_bundles",
  knowledge_bundles: "/config/knowledge_bundles",
  mcp_bundles: "/config/mcp_bundles",
  agents: "/config/agents",
  memory_namespaces: "/config/memory_namespaces",
};

function AgentEmptyAliasFallback({
  fieldKind,
}: {
  fieldKind: keyof AgentOptionsResponse;
}) {
  const path = AGENT_ALIAS_SOURCE_PATH[fieldKind];
  const label = fieldKind.replace(/_/g, " ");
  return (
    <div
      className="text-xs px-3 py-2 rounded border"
      style={{
        color: "var(--pc-text-muted)",
        borderColor: "var(--pc-border)",
        background: "var(--pc-bg-surface-subtle)",
      }}
    >
      {t("fieldform.no_alias_configured_prefix")}{label}{t("fieldform.no_alias_configured_suffix")}{" "}
      <Link
        to={path}
        className="inline-flex items-center gap-1 underline"
        style={{ color: "var(--pc-text-link)" }}
      >
        {t("fieldform.configure_prefix")}{label} <ExternalLink className="h-3 w-3" />
      </Link>
    </div>
  );
}

/// Path resolver for the per-item edit-jump beside picker entries.
/// `channels` → `/config/channels/<type>/<alias>`; bare-alias sections
/// like risk_profiles use `/config/<section>/<alias>`. Shape parallels the
/// AliasListView routes already configured in `Config.tsx`.
function agentAliasJumpPath(
  fieldKind: keyof AgentOptionsResponse,
  alias: string,
): string {
  const base = AGENT_ALIAS_SOURCE_PATH[fieldKind];
  // Channels and model_providers use dotted alias (`telegram.default`,
  // `anthropic.work`); split into the two URL segments. Single-tier
  // sections use the alias directly.
  if (fieldKind === "channels" || fieldKind === "model_providers") {
    const dot = alias.indexOf(".");
    if (dot > 0) {
      return `${base}/${encodeURIComponent(alias.slice(0, dot))}/${encodeURIComponent(alias.slice(dot + 1))}`;
    }
  }
  return `${base}/${encodeURIComponent(alias)}`;
}

const FieldForm = forwardRef<FieldFormHandle, FieldFormProps>(
  function FieldForm(
    {
      prefix,
      onSaved,
      showDelete = true,
      title,
      drift,
      includePath,
      scopeActionsToIncludedPaths = false,
      inlineSaveBar = false,
    },
    ref,
  ) {
    const configDraft = useConfigDraft();
    const { discardGeneration, reconcileSavedInputs, subscribeToSave } = configDraft;
    const [entries, setEntries] = useState<ListResponseEntry[]>([]);
    const loadVersion = useRef(0);
    const [saveFailure, setSaveFailure] = useState<{
      message: string;
      field?: ConfigApiError;
      paths: string[];
      submittedAt: number;
    } | null>(null);
    const [refreshError, setRefreshError] = useState<string | null>(null);
    const topError = saveFailure?.message ?? refreshError;
    const [loadError, setLoadError] = useState<string | null>(null);
    const [savedAt, setSavedAt] = useState<string | null>(null);
    const [loading, setLoading] = useState(true);
    const [saving, setSaving] = useState(false);
    const [schema, setSchema] = useState<Record<string, unknown> | undefined>(
      undefined,
    );
    const [filter, setFilter] = useState("");

    // When this form edits a channel block (`channels.<type>.<alias>`), its
    // `excluded_tools` ToolPicker should list the OWNING agent's scoped tools
    // (built-ins + its `mcp_bundles` MCP), not the default agent's. The owner
    // is the agent whose `channels` list contains `<type>.<alias>` (a reverse
    // lookup the gateway already does and returns as `owning_agent`), so it
    // is NOT the alias in the path. `undefined` for non-channel sections
    // (risk profiles are shared across agents; pipeline/claude_code are
    // global) leaves the picker on the default-agent catalog.
    const [toolAgent, setToolAgent] = useState<string | undefined>(undefined);
    useEffect(() => {
      if (!prefix.startsWith("channels.")) {
        setToolAgent(undefined);
        return;
      }
      const channelName = prefix.slice("channels.".length);
      let cancelled = false;
      void getChannels()
        .then((channels) => {
          if (cancelled) return;
          const owner = channels.find((c) => c.name === channelName)?.owning_agent;
          setToolAgent(owner ?? undefined);
        })
        .catch(() => {
          if (!cancelled) setToolAgent(undefined);
        });
      return () => {
        cancelled = true;
      };
    }, [prefix]);

    // Schema is whole-Config and ETag-cached server-side; fetch once per
    // session so every form row can resolve its `///` doc-comment helper
    // text via descriptionForPath without per-field round trips.
    useEffect(() => {
      let cancelled = false;
      void fetchConfigSchema().then((s) => {
        if (!cancelled) setSchema(s);
      });
      return () => {
        cancelled = true;
      };
    }, []);

    // Transport->required-leaf map, read once from the cached schema so every
    // MCP server row classifies command/url required-ness from the registry
    // (`x-required-by-transport`) instead of a hardcoded map. Null on backends
    // that predate the metadata; rows then leave required-ness unclassified.
    const requiredByTransport = useMemo(
      () => mcpRequiredByTransport(schema),
      [schema],
    );

    // Monotonic clock so a list request that started before a successful
    // enable-toggle can still apply, while the just-saved pill is preserved.
    const loadClock = useRef(0);
    const enabledOverride = useRef<{
      path: string;
      value: string;
      savedAt: number;
    } | null>(null);
    // A failed discard refresh may keep fields usable only with a known baseline.
    const baselineCurrent = useRef(false);

    const reload = useCallback(async (
      showLoading = true,
      save?: { paths: ReadonlySet<string>; submittedAt: number },
      keepBaselineOnError = false,
    ) => {
      const startedAt = ++loadClock.current;
      const version = ++loadVersion.current;
      if (!keepBaselineOnError) baselineCurrent.current = false;
      if (showLoading) setLoading(true);
      try {
        const resp = await listProps(prefix);
        if (version === loadVersion.current) {
          const override = enabledOverride.current;
          let nextEntries = resp.entries;
          if (override && startedAt < override.savedAt) {
            nextEntries = nextEntries.map((e) =>
              e.path === override.path ? { ...e, populated: true, value: override.value } : e,
            );
          } else if (override && startedAt >= override.savedAt) {
            enabledOverride.current = null;
          }
          setEntries(nextEntries);
          setLoadError(null);
          baselineCurrent.current = true;
          if (save) {
            // Both outcomes are ordered by their PATCH submissions, not their responses.
            setSaveFailure((failure) =>
              failure && failure.submittedAt < save.submittedAt &&
                failure.paths.every((path) => save.paths.has(path))
                ? null
                : failure,
            );
          }
          // Only an applied server read can prove a staged input is already saved.
          reconcileSavedInputs(savedDraftInputs(nextEntries), save?.paths);
        }
      } catch (e) {
        if (version !== loadVersion.current) return;
        const message = e instanceof ApiError
          ? `[${e.envelope.code}] ${e.envelope.message}`
          : `${t("fieldform.load_failed_prefix")}${prefix}: ${e instanceof Error ? e.message : String(e)}`;
        if (keepBaselineOnError && baselineCurrent.current) setRefreshError(message);
        else setLoadError(message);
      } finally {
        if (version === loadVersion.current) setLoading(false);
      }
    }, [prefix, reconcileSavedInputs]);

    useEffect(() => {
      void reload();
      const unsubscribe = subscribeToSave(async (paths, submittedAt) => {
        if ([...paths].some((path) => !prefix || path === prefix ||
            path.startsWith(prefix.endsWith(".") ? prefix : `${prefix}.`))) {
          await reload(false, { paths, submittedAt });
        }
      });
      return () => {
        unsubscribe();
        loadVersion.current += 1;
      };
    }, [prefix, reload, subscribeToSave]);

    // The form is a view of the saved list plus current cross-section edits.
    // Never copy a render's draft snapshot into local state after a GET.
    const draft = useMemo(() => {
      const inputs: Record<string, string> = {};
      for (const entry of entries) {
        const staged = configDraft.drafts[entry.path];
        inputs[entry.path] = !staged || staged.invalidNumber ? defaultInputValue(entry) : staged.input;
      }
      return inputs;
    }, [entries, configDraft.drafts]);

    // Discard all empties the shared store, so the fields already show the
    // last applied values. Refresh in the background without unmounting them.
    const seenDiscardGeneration = useRef(discardGeneration);
    useEffect(() => {
      if (discardGeneration === seenDiscardGeneration.current) return;
      seenDiscardGeneration.current = discardGeneration;
      setRefreshError(null);
      setSaveFailure(null);
      setSavedAt(null);
      void reload(false, undefined, true);
    }, [discardGeneration, reload]);

    const actionableEntries = useMemo(() => {
      if (!scopeActionsToIncludedPaths || !includePath) return entries;
      return entries.filter((e) => includePath(e.path));
    }, [entries, includePath, scopeActionsToIncludedPaths]);

    const actionablePaths = useMemo(
      () => actionableEntries.map((e) => e.path),
      [actionableEntries],
    );
    const invalidPath = invalidNumberDraftPath(configDraft.drafts, (path) =>
      actionablePaths.includes(path),
    );

    // Returns true when nothing was dirty or the save succeeded; false on
    // any error so callers (e.g. the wizard's Next button) can refuse to
    // advance past a broken state.
    const handleSave = async (): Promise<boolean> => {
      if (loading || loadError || invalidPath !== undefined) return false;
      setSaving(true);
      setSavedAt(null);
      setRefreshError(null);
      setSaveFailure(null);

      const ops: PatchOp[] = [];
      const parseStringArrayValue = (
        e: ListResponseEntry,
        raw: string,
      ): unknown => {
        let value: unknown = parseInput(e, raw);
        // For Option<Vec<String>>: empty rows = "no opinion" → send null
        // (clears the field). Mandatory Vec<String>: empty stays as [] (an
        // explicitly empty list, distinct from None).
        if (
          e.kind === "string-array" &&
          Array.isArray(value) &&
          value.length === 0 &&
          isOptionalArray(e.type_hint)
        ) {
          value = null;
        }
        return value;
      };
      for (const e of actionableEntries) {
        if (configDraft.tombstones.has(e.path)) {
          ops.push({ op: "remove", path: e.path });
          continue;
        }
        const raw = draft[e.path] ?? "";
        const valueChanged = configDraft.drafts[e.path] !== undefined;
        const comment = configDraft.comments[e.path]?.text ?? "";
        const commentChanged = comment.length > 0;
        if (!valueChanged && !commentChanged) continue;
        if (!valueChanged && commentChanged) {
          // Secret: route through the comment-only op so ciphertext is
          // preserved. Non-secret: round-trip via replace with the
          // existing value.
          if (e.is_secret) {
            ops.push({ op: "comment", path: e.path, comment });
          } else {
            ops.push({
              op: "replace",
              path: e.path,
              value: parseStringArrayValue(e, raw),
              comment,
            });
          }
          continue;
        }
        const op: PatchOp = {
          op: "replace",
          path: e.path,
          value: parseStringArrayValue(e, raw),
        };
        if (commentChanged) op.comment = comment;
        ops.push(op);
      }

      if (ops.length === 0) {
        setSaving(false);
        return true;
      }

      const submittedAt = configDraft.nextSaveSequence();
      try {
        const resp = await configDraft.saveOps(ops, submittedAt);
        if (!resp.saved) return false;
        setSavedAt(`${t("fieldform.saved_prefix")}${resp.results.length}${t("fieldform.saved_suffix")}`);
        onSaved?.();
        return true;
      } catch (e) {
        if (e instanceof ApiError) {
          const env = e.envelope;
          const detail = env.path ? ` (${t("fieldform.field_label")}: ${env.path})` : "";
          setSaveFailure({
            message: `${t("fieldform.save_failed_prefix")}[${env.code}] ${env.message}${detail}`,
            field: env.path ? env : undefined,
            paths: env.path ? [env.path] : ops.map(({ path }) => path),
            submittedAt,
          });
        } else {
          setSaveFailure({
            message: `${t("fieldform.save_failed_prefix")}${e instanceof Error ? e.message : String(e)}`,
            paths: ops.map(({ path }) => path),
            submittedAt,
          });
        }
        return false;
      } finally {
        setSaving(false);
      }
    };

    useImperativeHandle(ref, () => ({
      flushSave: handleSave,
    }));

    // Stage a tombstone in the cross-section draft store rather than
    // POSTing DELETE immediately. The save bar (or the top banner's
    // Save-all) commits the removal as a JSON Patch `remove` op alongside
    // any other pending edits. Tombstoned rows render with a strikethrough
    // + Undo affordance via `tombstones` from the store.
    const handleDelete = (path: string) => {
      configDraft.stageTombstone(path);
    };

    // Shared by every string-array-ish field's onChange, including the
    // grouped ToolPermissionGrid below — same draft representation, so the
    // save path (parseInput → parseStringArrayValue) never sees a difference
    // between a field edited via its own row and one edited via the grid.
    const applyFieldValue = (f: ListResponseEntry, v: string, badNumberInput = false) => {
      const baseline = defaultInputValue(f);
      if (isOptionalNumber(f)) {
        setSavedAt(null);
        if (badNumberInput) {
          configDraft.setInvalidNumberDraft(f.path);
          return;
        }
      }
      if ((v === baseline && !configDraft.isSavingPath(f.path)) ||
          (f.is_secret && v.length === 0)) {
        configDraft.clearDraft(f.path);
      } else {
        let parsed: unknown;
        try {
          parsed = parseInput(f, v);
        } catch {
          parsed = v;
        }
        if (
          f.kind === "string-array" &&
          Array.isArray(parsed) &&
          parsed.length === 0 &&
          isOptionalArray(f.type_hint)
        ) {
          parsed = null;
        }
        configDraft.setDraft(f.path, v, parsed);
      }
    };

    // Group sibling `*.allowed_tools` / `*.excluded_tools` / `*.auto_approve`
    // / `*.always_ask` entries (plus the optional `*.deny_all_tools` boolean
    // sibling) into one ToolPermissionGrid instead of independent FieldRows.
    // Matched by parent prefix + leaf name — today only `risk_profiles.<alias>`
    // has all four as direct siblings, but nothing here hardcodes that
    // section, same spirit as the single-leaf `isAllowedToolsField` hook below.
    const permissionGroups = useMemo(() => {
      const leaves = [
        "allowed_tools",
        "excluded_tools",
        "auto_approve",
        "always_ask",
      ] as const;
      type Leaf = (typeof leaves)[number];
      const byParent = new Map<
        string,
        { arrays: Partial<Record<Leaf, ListResponseEntry>>; denyAll?: ListResponseEntry }
      >();
      for (const e of entries) {
        const idx = e.path.lastIndexOf(".");
        if (idx === -1) continue;
        const parent = e.path.slice(0, idx);
        const leaf = e.path.slice(idx + 1);
        if (e.kind === "string-array" && (leaves as readonly string[]).includes(leaf)) {
          const bucket = byParent.get(parent) ?? { arrays: {} };
          bucket.arrays[leaf as Leaf] = e;
          byParent.set(parent, bucket);
        } else if (e.kind === "bool" && leaf === "deny_all_tools") {
          const bucket = byParent.get(parent) ?? { arrays: {} };
          bucket.denyAll = e;
          byParent.set(parent, bucket);
        }
      }
      const groups: {
        parent: string;
        fields: Record<Leaf, ListResponseEntry>;
        denyAll: ListResponseEntry | null;
      }[] = [];
      for (const [parent, bucket] of byParent) {
        const a = bucket.arrays;
        if (a.allowed_tools && a.excluded_tools && a.auto_approve && a.always_ask) {
          groups.push({
            parent,
            fields: {
              allowed_tools: a.allowed_tools,
              excluded_tools: a.excluded_tools,
              auto_approve: a.auto_approve,
              always_ask: a.always_ask,
            },
            denyAll: bucket.denyAll ?? null,
          });
        }
      }
      return groups;
    }, [entries]);

    // Paths consumed by a permission group — excluded from the normal
    // per-field row list (see `visibleEntries` below). Deliberately NOT
    // filtered by the field-name search box: that box searches config field
    // names, the grid has its own tool-name search over a different set of
    // things (individual tool rows), and conflating the two would make the
    // grid flicker in and out as the operator types.
    // Secret key/value map containers (`kind === "secret-map"`) and their
    // `<container>.<KEY>` entry rows. Entries render inside their container
    // block (with its add-entry control), so they are pulled out of the flat
    // alphabetical list via `groupedPaths` below.
    const secretMapGroups = useMemo(
      () => groupSecretMapEntries(entries),
      [entries],
    );

    // Add one entry to a secret map. Committed immediately (not staged in the
    // save bar): the new `<container>.<KEY>` path has no row to hold a draft
    // until it exists. `reload` re-seeds drafts from the shared draft store,
    // so other unsaved edits in this form survive.
    const addSecretMapEntry = async (
      containerPath: string,
      key: string,
      value: string,
    ) => {
      await patchConfig([
        { op: "add", path: `${containerPath}.${key}`, value },
      ]);
      await reload();
      onSaved?.();
    };

    const groupedPaths = useMemo(() => {
      const s = new Set<string>();
      for (const children of secretMapGroups.values()) {
        for (const child of children) s.add(child.path);
      }
      for (const g of permissionGroups) {
        s.add(g.fields.allowed_tools.path);
        s.add(g.fields.excluded_tools.path);
        s.add(g.fields.auto_approve.path);
        s.add(g.fields.always_ask.path);
        if (g.denyAll) s.add(g.denyAll.path);
      }
      return s;
    }, [permissionGroups, secretMapGroups]);

    const sortedEntries = useMemo(() => {
      // Stable order: `enabled` first (drives whether anything below it
      // matters), then first-run required fields, then secrets, then
      // alphabetical by short label. Curating these standard leaves keeps
      // surfaces from burying "model" or agent refs below advanced knobs.
      const isEnabledLeaf = (e: ListResponseEntry) =>
        e.path.endsWith(".enabled") || e.path === "enabled";
      return [...entries].sort((a, b) => {
        const ea = isEnabledLeaf(a);
        const eb = isEnabledLeaf(b);
        if (ea !== eb) return ea ? -1 : 1;
        const pa = setupFieldPriority(a);
        const pb = setupFieldPriority(b);
        if (pa !== pb) return pa - pb;
        if (a.is_secret !== b.is_secret) return a.is_secret ? -1 : 1;
        return fieldShortLabel(a).localeCompare(fieldShortLabel(b));
      });
    }, [entries]);

    // The entity-gate `enabled` bool gets hoisted into the title row as a
    // pill toggle. Hide it from the field list so it isn't editable in two
    // places at once.
    const enabledEntry = useMemo(
      () =>
        entries.find(
          (e) => e.path === `${prefix}.enabled` && e.kind === "bool",
        ) ?? null,
      [entries, prefix],
    );

    const visibleEntries = useMemo(() => {
      const base = (
        enabledEntry
          ? sortedEntries.filter((e) => e.path !== enabledEntry.path)
          : sortedEntries
      ).filter((e) => !groupedPaths.has(e.path));
      const filtered = includePath
        ? base.filter((e) => includePath(e.path))
        : base;
      if (!filter.trim()) return filtered;
      return fuzzyFilter(
        filtered,
        filter,
        (e) => `${fieldShortLabel(e)} ${e.path}`,
      );
    }, [sortedEntries, filter, includePath, enabledEntry, groupedPaths]);

    // Count of fields with a staged edit in this form's scope.
    // Drives the unsaved-changes counter in the sticky save bar. Must be
    // declared above the conditional render so hook count stays stable
    // across the loading / loaded transition (React minified error 310).
    const unsavedCount = useMemo(() => {
      let n = 0;
      for (const e of actionableEntries) {
        if (configDraft.tombstones.has(e.path) || configDraft.drafts[e.path] ||
            configDraft.comments[e.path]) {
          n += 1;
        }
      }
      return n;
    }, [actionableEntries, configDraft.comments, configDraft.drafts, configDraft.tombstones]);

    // Warn user before navigating away with unsaved changes.
    useEffect(() => {
      if (unsavedCount === 0) return;
      const handler = (e: BeforeUnloadEvent) => {
        e.preventDefault();
        e.returnValue = "";
      };
      window.addEventListener("beforeunload", handler);
      return () => window.removeEventListener("beforeunload", handler);
    }, [unsavedCount]);

    if (loading) {
      return (
        <div className="flex items-center justify-center py-12">
          <div
            className="h-8 w-8 border-2 rounded-full animate-spin"
            style={{
              borderColor: "var(--pc-border)",
              borderTopColor: "var(--pc-accent)",
            }}
          />
        </div>
      );
    }

    // The write may already have succeeded. If its readback failed, don't
    // present an older value as saved or allow another edit against it.
    if (loadError) {
      return (
        <div className="surface-panel p-4 flex items-center gap-3">
          <p role="alert" className="text-sm text-status-error">{loadError}</p>
          <Button size="sm" onClick={() => void reload()}>{t("common.retry")}</Button>
        </div>
      );
    }

    // When the parent's `includePath` predicate excludes every entry and the
    // user hasn't typed a filter, the section truly has nothing to configure
    // (e.g. `[tunnel]` with `tunnel_provider = "none"` has only the
    // discriminator field, which the parent excludes). Collapse the whole
    // form in that case so the operator doesn't see an empty "Foo settings"
    // header above a useless "No fields match." line.
    const trulyEmpty =
      !loading &&
      entries.length > 0 &&
      visibleEntries.length === 0 &&
      filter.trim().length === 0;

    if (trulyEmpty && !enabledEntry) {
      return null;
    }

    const renderFieldRow = (f: ListResponseEntry, alwaysDeletable = false) => (
      <FieldRow
        key={f.path}
        entry={f}
        toolAgent={toolAgent}
        mcpTransport={resolveMcpTransport(f.path, entries, draft)}
        requiredByTransport={requiredByTransport}
        value={configDraft.drafts[f.path]?.invalidNumber ? "" : draft[f.path] ?? ""}
        invalidNumber={configDraft.drafts[f.path]?.invalidNumber}
        onChange={(v, badNumberInput) => applyFieldValue(f, v, badNumberInput)}
        comment={configDraft.comments[f.path]?.text ?? ""}
        onCommentChange={(v) => {
          if (v.length > 0) {
            configDraft.setComment(f.path, v);
          } else {
            configDraft.clearComment(f.path);
          }
        }}
        tombstoned={configDraft.tombstones.has(f.path)}
        onUndoTombstone={() => configDraft.unstageTombstone(f.path)}
        error={saveFailure?.field?.path === f.path ? saveFailure.field : undefined}
        onDelete={
          showDelete || alwaysDeletable ? () => handleDelete(f.path) : undefined
        }
        description={descriptionForPath(schema, f.path)}
        elementProps={
          f.kind === "object-array"
            ? objectArrayElementProps(schema, f.path)
            : null
        }
        drift={drift?.find((d) => d.path === f.path) ?? null}
      />
    );

    return (
      <div
        className={
          inlineSaveBar
            ? "flex flex-col"
            : "flex flex-col gap-4 pb-20 flex-1 min-h-full"
        }
      >
        {/* flex-1 + min-h-full stretches the form to fill the scroll area so
          the sticky save bar anchors to the viewport bottom even with a
          short field list. pb-20 reserves room so the last field isn't
          covered. inlineSaveBar drops both — the save bar is rendered
          tight against the last field as a footer of the embedding
          card. */}
        {(title || enabledEntry) && (
          <div className="flex items-center justify-between gap-3 flex-wrap">
            {title ? (
              <h2
                className="text-lg font-semibold"
                style={{ color: "var(--pc-text-primary)" }}
              >
                {title}
              </h2>
            ) : (
              <span />
            )}
            {enabledEntry && (
              <EntityEnabledToggle
                prefix={prefix}
                enabled={entryValue(enabledEntry) === "true"}
                onChange={(next) => {
                  const nextStr = next ? "true" : "false";
                  // Do not bump loadVersion or start a new list request:
                  // an in-flight Discard all (or section Save) GET must still
                  // finish so other fields update and loading can clear. A
                  // GET that started before this save would otherwise restore
                  // the old pill; remember the saved value and re-apply it
                  // when that response arrives.
                  enabledOverride.current = {
                    path: enabledEntry.path,
                    value: nextStr,
                    savedAt: ++loadClock.current,
                  };
                  setEntries((prev) =>
                    prev.map((e) =>
                      e.path === enabledEntry.path
                        ? { ...e, populated: true, value: nextStr }
                        : e,
                    ),
                  );
                  configDraft.clearDraft(enabledEntry.path);
                }}
              />
            )}
          </div>
        )}

        {visibleEntries.length > 1 && (
          <input
            type="text"
            value={filter}
            onChange={(e) => setFilter(e.target.value)}
            placeholder={`${t("fieldform.filter_prefix")}${visibleEntries.length}${t("fieldform.filter_suffix")}`}
            className="input-electric w-full px-3 py-2 text-sm"
            aria-label={t("fieldform.filter_aria")}
          />
        )}

        {entries.length === 0 ? (
          <div
            className="surface-panel p-6 text-center text-sm"
            style={{ color: "var(--pc-text-muted)" }}
          >
            {t("fieldform.no_fields_under")}{" "}
            <code style={{ color: "var(--pc-text-faint)" }}>{prefix}</code>.
          </div>
        ) : (
          <form
            className="surface-panel divide-y"
            // The surface is opaque; backdrop-filter would trap field overlays below the save bar.
            style={{ borderColor: "var(--pc-border)", backdropFilter: "none" }}
            onSubmit={(e) => {
              e.preventDefault();
              void handleSave().catch(() => undefined);
            }}
          >
            {visibleEntries.length === 0 ? (
              <div
                className="px-4 py-6 text-sm text-center"
                style={{ color: "var(--pc-text-muted)" }}
              >
                {filter.trim().length === 0 ? (
                  <>{t("fieldform.no_configurable_settings")}</>
                ) : (
                  <>
                    {t("fieldform.no_fields_match")}{" "}
                    <code style={{ color: "var(--pc-text-faint)" }}>
                      {filter}
                    </code>
                    .
                  </>
                )}
              </div>
            ) : null}
            {visibleEntries.map((f) => {
              if (f.kind !== SECRET_MAP_KIND) return renderFieldRow(f);
              const children = secretMapGroups.get(f.path) ?? [];
              return (
                <SecretMapBlock
                  key={f.path}
                  entry={f}
                  description={descriptionForPath(schema, f.path)}
                  existingKeys={children.map((c) =>
                    secretMapEntryKey(f.path, c.path),
                  )}
                  onAdd={(key, value) => addSecretMapEntry(f.path, key, value)}
                >
                  {/* Removing an entry IS the map's delete operation, so it
                      stays available even where field reset is hidden. */}
                  {children.map((c) => renderFieldRow(c, true))}
                </SecretMapBlock>
              );
            })}
          </form>
        )}

        {/* One grid per detected `allowed_tools`/`excluded_tools`/
          `auto_approve`/`always_ask` sibling group, rendered outside the
          filterable field list (see `groupedPaths` / `visibleEntries`
          above) so the tool-name search inside the grid never fights the
          field-name search box above it. */}
        {permissionGroups.map((g) => {
          // `[]` in the array draft is the legacy unrestricted state, same
          // as omitted; deny-all rides the boolean sibling (with a fallback
          // reading of the legacy `__none__` sentinel in the array draft).
          const allowlist = parseOptionalAllowedTools(draft[g.fields.allowed_tools.path] ?? "");
          const denyAllTools =
            allowlist.denyAllTools ||
            (g.denyAll ? parseDenyAllToolsDraft(draft[g.denyAll.path]) : false);
          return (
          <div
            key={g.parent}
            className="surface-panel p-4"
            style={{ borderColor: "var(--pc-border)" }}
          >
            <h3
              className="text-sm font-semibold mb-3"
              style={{ color: "var(--pc-text-primary)" }}
            >
              {t("fieldform.tool_permissions_title")}
            </h3>
            <ToolPermissionGrid
              id={g.parent}
              agent={toolAgent}
              level={profileLevelFromDraft(draft, g.parent)}
              value={{
                allowedTools: allowlist.allowedTools,
                denyAllTools,
                excludedTools: parseArrayRows(draft[g.fields.excluded_tools.path] ?? ""),
                autoApprove: parseArrayRows(draft[g.fields.auto_approve.path] ?? ""),
                alwaysAsk: parseArrayRows(draft[g.fields.always_ask.path] ?? ""),
              }}
              onChange={(next: ToolPermissionGridValue) => {
                applyFieldValue(g.fields.allowed_tools, serializeAllowedTools(next.allowedTools));
                applyFieldValue(g.fields.excluded_tools, JSON.stringify(next.excludedTools));
                applyFieldValue(g.fields.auto_approve, JSON.stringify(next.autoApprove));
                applyFieldValue(g.fields.always_ask, JSON.stringify(next.alwaysAsk));
                // Write the explicit deny-all flag only when the backend
                // exposes the leaf; the array sentinel path above covers
                // legacy surfaces without it.
                if (g.denyAll) {
                  applyFieldValue(g.denyAll, next.denyAllTools ? "true" : "false");
                }
              }}
            />
          </div>
          );
        })}

        {/* Sticky footer bar — pinned to the bottom of the scrolling form
          area so Save is always visible without scrolling. Status (unsaved
          count / save success / save error) renders inline next to the
          button so post-save feedback lands where the eye already is. */}
        {entries.length > 0 && (
          <div
            className={
              inlineSaveBar
                ? "px-3 py-2 mt-2 rounded-md"
                : "sticky bottom-0 left-0 right-0 -mx-6 px-6 py-3 border-t backdrop-blur z-10"
            }
            style={{
              borderColor: "var(--pc-border)",
              background: inlineSaveBar
                ? "var(--pc-bg-elevated)"
                : "color-mix(in srgb, var(--pc-bg-base) 88%, transparent)",
            }}
          >
            <div className="flex items-center justify-between gap-3">
              <div className="flex-1 min-w-0 text-sm">
                {invalidPath !== undefined ? (
                  <span className="text-status-error">
                    {invalidNumberDraftMessage(invalidPath)}
                  </span>
                ) : topError ? (
                  <span style={{ color: "var(--color-status-error)" }}>
                    ⚠ {topError}
                  </span>
                ) : savedAt && unsavedCount === 0 ? (
                  <span style={{ color: "var(--color-status-success)" }}>
                    ✓ {savedAt}
                  </span>
                ) : unsavedCount > 0 ? (
                  <span style={{ color: "var(--pc-text-secondary)" }}>
                    {unsavedCount}{" "}
                    {unsavedCount === 1
                      ? t("fieldform.unsaved_change")
                      : t("fieldform.unsaved_changes")}
                  </span>
                ) : (
                  <span style={{ color: "var(--pc-text-faint)" }}>
                    {t("fieldform.no_unsaved_changes")}
                  </span>
                )}
              </div>
              <Button
                variant="primary"
                size="md"
                onClick={() => void handleSave()}
                disabled={saving || unsavedCount === 0 || invalidPath !== undefined}
                className="flex-shrink-0"
              >
                {saving ? (
                  <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />
                ) : (
                  <Save className="h-4 w-4" />
                )}
                {saving ? t("fieldform.saving") : t("common.save")}
              </Button>
            </div>
          </div>
        )}
      </div>
    );
  },
);

export default FieldForm;

/** Container block for a `kind === "secret-map"` field (MCP `env`/`headers`,
 *  provider `extra_headers`, …). Shows the map's existing entries (passed in
 *  as regular secret `FieldRow`s, so change/remove/undo behave like any other
 *  secret) and an inline control to add a new entry. Rendered inside the
 *  section's `<form>`, so it uses `type="button"` and intercepts Enter rather
 *  than nesting a second form. */
function SecretMapBlock({
  entry,
  description,
  existingKeys,
  onAdd,
  children,
}: {
  entry: ListResponseEntry;
  description: string | null;
  existingKeys: string[];
  onAdd: (key: string, value: string) => Promise<void>;
  children: ReactNode;
}) {
  const [key, setKey] = useState("");
  const [value, setValue] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const submit = async () => {
    const trimmedKey = key.trim();
    const keyError = secretMapKeyError(trimmedKey, existingKeys);
    if (keyError) {
      setError(t(keyError));
      return;
    }
    if (value.length === 0) {
      setError(t("fieldform.secret_map_value_required"));
      return;
    }
    setBusy(true);
    setError(null);
    try {
      await onAdd(trimmedKey, value);
      setKey("");
      setValue("");
    } catch (e) {
      setError(
        e instanceof ApiError
          ? `[${e.envelope.code}] ${e.envelope.message}`
          : e instanceof Error
            ? e.message
            : String(e),
      );
    } finally {
      setBusy(false);
    }
  };

  const onEnter = (e: KeyboardEvent<HTMLInputElement>) => {
    if (e.key !== "Enter") return;
    e.preventDefault();
    void submit();
  };

  return (
    <div className="px-4 py-3">
      <div
        className="block text-sm font-medium font-sans break-words"
        style={{ color: "var(--pc-text-primary)" }}
        title={`${entry.path}${entry.type_hint ? ` — ${entry.type_hint}` : ""}`}
      >
        {humanizeFieldLabel(entry.path)}
        <span className="ml-2 text-xs font-sans text-pc-text-muted">
          🔒 {existingKeys.length}{" "}
          {existingKeys.length === 1 ? t("fieldform.entry") : t("fieldform.entries")}
        </span>
      </div>
      <code
        className="block text-[11px] font-mono break-all mt-0.5"
        style={{ color: "var(--pc-text-faint)" }}
      >
        {entry.path}
      </code>
      {description && (
        <p className="text-xs mt-0.5" style={{ color: "var(--pc-text-secondary)" }}>
          {description}
        </p>
      )}

      <div
        className="mt-2 border-l-2 divide-y"
        style={{ borderColor: "var(--pc-border)" }}
      >
        {existingKeys.length === 0 ? (
          <p className="px-4 py-2 text-xs" style={{ color: "var(--pc-text-muted)" }}>
            {t("fieldform.secret_map_empty")}
          </p>
        ) : (
          children
        )}
      </div>

      <div className="mt-2 flex flex-wrap items-center gap-2">
        <input
          type="text"
          value={key}
          onChange={(e) => setKey(e.target.value)}
          onKeyDown={onEnter}
          placeholder={t("fieldform.secret_map_key_placeholder")}
          aria-label={t("fieldform.secret_map_key_placeholder")}
          className="input-electric flex-1 min-w-[10rem] px-3 py-1.5 text-sm font-mono"
          autoComplete="off"
          spellCheck={false}
        />
        <input
          type="password"
          value={value}
          onChange={(e) => setValue(e.target.value)}
          onKeyDown={onEnter}
          placeholder={t("fieldform.secret_map_value_placeholder")}
          aria-label={t("fieldform.secret_map_value_placeholder")}
          className="input-electric flex-1 min-w-[10rem] px-3 py-1.5 text-sm"
          autoComplete="new-password"
        />
        <button
          type="button"
          onClick={() => void submit()}
          disabled={busy}
          className="btn-secondary text-sm px-3 py-1.5 inline-flex items-center gap-1"
        >
          <Plus className="h-3.5 w-3.5" />
          {t("fieldform.secret_map_add")}
        </button>
      </div>
      {error && (
        <p className="mt-1 text-xs text-status-error" role="alert">
          {error}
        </p>
      )}
    </div>
  );
}

interface FieldRowProps {
  entry: ListResponseEntry;
  value: string;
  invalidNumber?: boolean;
  onChange: (v: string, badNumberInput?: boolean) => void;
  comment: string;
  onCommentChange: (v: string) => void;
  error: ConfigApiError | undefined;
  onDelete?: () => void;
  /** `///` doc comment resolved from the cached JSON Schema for this path. */
  description: string | null;
  /** Per-element property metadata for `kind === 'object-array'` fields. */
  elementProps?: ObjectArrayPropMeta[] | null;
  /** Drift entry for this path (in-memory ≠ on-disk). `null` when no drift. */
  drift: DriftEntry | null;
  /** `true` when the operator clicked the trash icon and the removal is
   *  staged (not yet committed). The row renders strikethrough with an
   *  Undo button replacing the input. */
  tombstoned?: boolean;
  /** Pulls the row out of tombstoned state. */
  onUndoTombstone?: () => void;
  /** Owning agent for an `allowed_tools`/`excluded_tools` ToolPicker in this
   *  section (e.g. a channel's `owning_agent`), so the picker lists that
   *  agent's scoped tools. `undefined` keeps the default-agent catalog. */
  toolAgent?: string;
  /** Live transport draft value for the enclosing `mcp.servers.<name>` group
   *  (null when this row isn't an MCP server field). Drives the
   *  transport-conditional required badge/hint on `command` and `url`. */
  mcpTransport?: string | null;
  /** Backend transport->required-leaf map for MCP rows (null on older
   *  backends); drives the required badge/hint without a hardcoded map. */
  requiredByTransport?: Record<string, string> | null;
}

function FieldRow({
  entry,
  value,
  invalidNumber,
  onChange,
  comment,
  onCommentChange,
  error,
  onDelete,
  description,
  elementProps,
  drift,
  tombstoned,
  onUndoTombstone,
  toolAgent,
  mcpTransport,
  requiredByTransport,
}: FieldRowProps) {
  const renderer = rendererFor(entry);
  const optionalNumber = isOptionalNumber(entry);
  const inputRef = useRef<HTMLInputElement>(null);
  useEffect(() => {
    // A discard on an originally blank field may leave the sanitised DOM
    // value unchanged; restore the value explicitly if malformed text remains.
    const input = inputRef.current;
    if (optionalNumber && !invalidNumber && input?.validity.badInput) {
      input.value = value;
    }
  }, [optionalNumber, invalidNumber, value]);
  const requirement = setupRequirement(entry, mcpTransport, requiredByTransport);
  // Display-only inline validation derived from this entry's schema metadata.
  // Pure read of `value` — it does not feed the save/PATCH path in any way.
  // If the badge marks the field optional, don't also flag empty as required
  // (keeps the "Optional" badge and the validation hint from contradicting).
  const validationMessage = validationHint(
    entry,
    value,
    // Suppress the "required when empty" hint when: the badge marks the field
    // optional/choice (keeps badge + hint from contradicting), OR it's an
    // empty-able reference type that the badge does NOT mark required (a *Ref
    // with no badge). A ref that IS badged "required" (e.g.
    // model_provider) still gets its hint.
    (requirement != null && requirement.tone !== "required") ||
      (requirement?.tone !== "required" && isReferenceField(entry.type_hint)),
    mcpTransport,
    requiredByTransport,
  );
  // An incomplete number blocks the next save; other hints yield to errors
  // already returned by the server.
  const showValidation = invalidNumber || (validationMessage !== null && !error);
  // The per-row "why?" comment is gated behind a reveal so it doesn't add a
  // permanent second input to every row. Open it automatically when a
  // comment value is already staged so the operator sees their own note.
  const [showComment, setShowComment] = useState(comment.length > 0);
  const [providerModels, setProviderModels] = useState<string[] | null>(null);
  const [modelsFetchFailed, setModelsFetchFailed] = useState(false);
  // Per-alias model field — `providers.models.<type>.<alias>.model`.
  const isProviderModelField = /^providers\.models\.[^.]+\.[^.]+\.model$/.test(
    entry.path,
  );
  // The same alias's `fallback_models` array — a list of model IDs from the
  // same provider catalog, so it gets the same known-model dropdown per row.
  const isProviderModelArrayField =
    /^providers\.models\.[^.]+\.[^.]+\.fallback_models$/.test(entry.path);
  // Either model field needs the provider's catalog fetched.
  const needsProviderModels = isProviderModelField || isProviderModelArrayField;
  // Skill-bundle directory field — `skill-bundles.<alias>.directory` (or
  // the legacy snake form `skill_bundles.<alias>.directory`). When unset
  // the runtime falls back to `<install>/shared/skills/<alias>/`; render
  // that resolved default as a placeholder so operators see the path
  // their bundle will actually use. Also gets a directory-picker button
  // wired to `GET /api/browse` (scoped to `<install>/shared/`).
  const skillBundleAlias = (() => {
    const m = entry.path.match(/^skill[-_]bundles\.([^.]+)\.directory$/);
    return m ? m[1] : null;
  })();
  // Any field that names a filesystem directory gets the shared/ picker.
  // Match on the dotted-path leaf: `directory`, `dir`, or `*_dir` / `*-dir`.
  // Secrets and `path` (overloaded for URL paths) deliberately excluded.
  const isDirectoryField = (() => {
    if (entry.is_secret) return false;
    const leaf = entry.path.split(".").pop() ?? "";
    return (
      leaf === "directory" ||
      leaf === "dir" ||
      leaf.endsWith("-dir") ||
      leaf.endsWith("_dir")
    );
  })();
  const showPicker = skillBundleAlias !== null || isDirectoryField;
  const [pickerOpen, setPickerOpen] = useState(false);

  // Tool-list enrichment — mirrors the per-alias `…model` field hook above.
  // Any `string-array` field whose dotted-path leaf is `allowed_tools`
  // (risk profiles, agents, …) renders the multi-select ToolPicker instead
  // of the one-value-per-line chip/text editor. Matched on the schema's own
  // path leaf, not a hardcoded section, so every `*.allowed_tools` list
  // gets the same picker. The draft value it reads/writes is the SAME
  // JSON-array string the ArrayFieldEditor uses, so parseInput() at save
  // time is untouched and the PATCH op is byte-identical.
  // Tool-list fields (allowed_tools / excluded_tools) get the catalog-backed
  // ToolPicker; detection is by leaf name, in the same field-semantic spirit
  // as the provider model-field datalist hook (no hardcoded section keys).
  const isAllowedToolsField =
    entry.kind === "string-array" &&
    (() => {
      const leaf = entry.path.split(".").pop();
      return leaf === "allowed_tools" || leaf === "excluded_tools";
    })();

  // Agent-form alias pickers. Each `agents.<alias>.<field>` row that
  // references another section's aliases (channels, model_provider, etc.)
  // renders as a picker over the live config rather than a free-text
  // input. The `system_prompt` field gets a textarea.
  const agentField = agentFieldKey(entry.path);
  const peerGroupField = peerGroupFieldKey(entry.path);
  // Schema path is kebab-case (matches prop_fields() emission).
  const isAgentSystemPrompt = agentField === "system-prompt";
  // Resolve which referenced section (if any) this single-value field points
  // at. Prefer the agent / peer-group field maps; otherwise fall back to a
  // leaf-name match (model_provider / risk_profile / runtime_profile /
  // memory_namespace). The leaf fallback runs LAST so it also covers those
  // reference fields when they appear UNDER `agents.*` (e.g.
  // agents.<alias>.risk_profile, which the agent field map doesn't list).
  // Falls back to free text if the target section's aliases can't be fetched.
  const agentSingleAliasKind: keyof AgentOptionsResponse | null =
    (agentField ? AGENT_SINGLE_ALIAS_FIELDS[agentField] : undefined) ??
    (peerGroupField
      ? PEER_GROUP_SINGLE_ALIAS_FIELDS[peerGroupField]
      : undefined) ??
    leafSingleAliasKind(entry.path) ??
    null;
  const agentMultiAliasKind: keyof AgentOptionsResponse | null = agentField
    ? (AGENT_MULTI_ALIAS_FIELDS[agentField] ?? null)
    : peerGroupField
      ? (PEER_GROUP_MULTI_ALIAS_FIELDS[peerGroupField] ?? null)
      : null;
  const agentNeedsOptions =
    agentSingleAliasKind !== null || agentMultiAliasKind !== null;
  const [agentOptions, setAgentOptions] = useState<AgentOptionsResponse | null>(
    null,
  );

  useEffect(() => {
    if (!needsProviderModels) return;
    void primeModelProviderCatalog();
    const [, , provider, alias] = entry.path.split('.');
    if (!provider || !alias) return;
    const cacheKey = `${provider}.${alias}`;
    const cached = modelsCache[cacheKey];
    if (cached) {
      setProviderModels(cached.models);
      setModelsFetchFailed(!cached.live && cached.models.length === 0);
      return;
    }
    void getCatalogModels(provider, alias)
      .then((r) => {
        modelsCache[cacheKey] = { models: r.models, live: r.live, local: r.local };
        setProviderModels(r.models);
        setModelsFetchFailed(!r.live && r.models.length === 0);
      })
      .catch(() => {
        modelsCache[cacheKey] = {
          models: [],
          live: false,
          local: isLocalModelProviderName(provider),
        };
        setProviderModels([]);
        setModelsFetchFailed(true);
      });
  }, [needsProviderModels, entry.path]);

  // Refetch on every mount so newly-created channels / agents / bundles
  // (added in a different section) surface without a page reload.
  useEffect(() => {
    if (!agentNeedsOptions) return;
    let cancelled = false;
    void loadAgentOptions()
      .then((r) => {
        if (!cancelled) setAgentOptions(r);
      })
      .catch(() => {
        // Fail-open: leave options null so the field falls back to text.
      });
    return () => {
      cancelled = true;
    };
  }, [agentNeedsOptions]);

  // Generic alias-reference picker. A field the schema types as
  // `PropKind::AliasRef` arrives as `kind === 'alias-ref'` and renders through
  // the `renderer === 'alias-ref'` branch, which takes precedence over the maps
  // above. `aliasRefSource` names its namespace from `alias_source` or a
  // recognized `<Type>Ref` type_hint, and the effect below loads its values
  // from the live config with no per-path special-casing. With no namespace
  // (an older backend that never sends the kind, or an unrecognized type_hint)
  // `aliasSource` is null and the effect is a no-op.
  const aliasSource = aliasRefSource(entry);
  const [aliasValues, setAliasValues] = useState<string[] | null>(null);
  useEffect(() => {
    if (!aliasSource) return;
    let cancelled = false;
    void loadAliasSource(aliasSource)
      .then((values) => {
        if (!cancelled) setAliasValues(values);
      })
      .catch(() => {
        if (!cancelled) setAliasValues([]);
      });
    return () => {
      cancelled = true;
    };
  }, [aliasSource]);

  // Resolve the option list for an `alias-ref` field. Prefer the resolver values
  // (keyed off `aliasSource`, which `aliasRefSource` derives from the type_hint
  // when the daemon omits `alias_source`); else fall back to the agent/leaf alias
  // map (`/api/config/agent-options`). `null` = no options yet.
  const aliasRefOptions: string[] | null =
    aliasValues ??
    (agentSingleAliasKind && agentOptions
      ? (agentOptions[agentSingleAliasKind] ?? [])
      : null);
  // Distinguish "actively resolving" (a source IS being fetched, show a spinner)
  // from "unresolvable" (no source AND no fallback — render an empty, usable
  // picker rather than a spinner that never finishes).
  const aliasRefResolving = aliasSource !== null && aliasRefOptions === null;

  if (tombstoned) {
    return (
      <div className="px-4 py-3 flex items-center justify-between gap-3 opacity-70">
        <div className="min-w-0 flex-1">
          <code
            className="text-xs font-mono line-through break-all"
            style={{ color: "var(--pc-text-muted)" }}
          >
            {entry.path}
          </code>
          <p
            className="text-xs mt-0.5"
            style={{ color: "var(--pc-text-muted)" }}
          >
            {t("fieldform.staged_for_removal")}
          </p>
        </div>
        {onUndoTombstone && (
          <button
            type="button"
            onClick={onUndoTombstone}
            className="btn-secondary text-xs px-2 py-1 flex-shrink-0"
          >
            {t("fieldform.undo")}
          </button>
        )}
      </div>
    );
  }

  return (
    <div className="px-4 py-3">
      <div className="flex items-start justify-between gap-3">
        <div className="flex-1 min-w-0">
          <label
            className="block text-sm font-medium font-sans break-words"
            style={{ color: "var(--pc-text-primary)" }}
            htmlFor={entry.path}
            title={`${entry.path}${entry.type_hint ? ` — ${entry.type_hint}` : ""}`}
          >
            {humanizeFieldLabel(entry.path)}
            {requirement && (
              <Badge
                tone={requirementBadgeTone(requirement.tone)}
                className="ml-2 uppercase tracking-wide"
              >
                {requirement.label}
              </Badge>
            )}
            {entry.is_secret && (
              <span className="ml-2 text-xs font-sans text-pc-text-muted">
                🔒 {entry.populated ? t("fieldform.secret_set") : t("fieldform.secret_unset")}
              </span>
            )}
          </label>
          {/* Demoted: the raw schema path stays visible (faint, monospace) so
              the field is still unambiguously identifiable, but the humanized
              leaf above is now the primary label. */}
          <code
            className="block text-[11px] font-mono break-all mt-0.5"
            style={{ color: "var(--pc-text-faint)" }}
          >
            {entry.path}
          </code>
          {description && (
            <p
              className="text-xs mt-0.5"
              style={{ color: "var(--pc-text-secondary)" }}
            >
              {description}
            </p>
          )}
          {drift && <DriftDiff drift={drift} />}
        </div>
        {onDelete && (
          <button
            type="button"
            onClick={onDelete}
            title={t("fieldform.reset_to_default")}
            className="btn-icon flex-shrink-0"
          >
            <Trash2 className="h-4 w-4" />
          </button>
        )}
      </div>

      <div
        className={
          showValidation
            ? "mt-2 space-y-1.5 rounded-[var(--radius-md)] ring-1 ring-status-error p-1.5 -m-1.5"
            : "mt-2 space-y-1.5"
        }
        aria-invalid={showValidation || undefined}
      >
        {renderer === "bool" ? (
          <BoolSwitch
            id={entry.path}
            value={value === "true"}
            onChange={(next) => onChange(next ? "true" : "false")}
          />
        ) : renderer === "select" ? (
          // Themed locked dropdown for enum variants (no browser-styled <option>
          // list). The leading "—" is the empty/unset choice.
          <Select
            id={entry.path}
            value={value}
            onChange={onChange}
            aria-label={fieldShortLabel(entry)}
            options={[
              { value: "", label: "—" },
              ...(entry.enum_variants ?? []).map((v) => ({
                value: v,
                label: v,
              })),
            ]}
          />
        ) : renderer === "alias-ref" ? (
          // Schema-driven alias-ref picker: a themed, click-to-open ComboBox of
          // the live values (resolved through `aliasRefSource`, with an
          // agent-options fallback — see `aliasRefOptions`). Uses the same
          // primitive as the model-field picker so it matches the rest of the
          // page instead of a browser-styled native <select>. `openOnFocus`
          // makes clicking the field open the list, since the configured
          // aliases ARE the expected input. Free text is still accepted
          // verbatim (and validated on save) so an existing or not-yet-created
          // alias is never dropped. Precedes the per-section maps.
          aliasRefResolving ? (
            <input
              id={entry.path}
              value={value}
              disabled
              readOnly
              className="input-electric w-full px-3 py-2 text-sm"
              placeholder={t("fieldform.alias_loading")}
            />
          ) : (
            <ComboBox
              id={entry.path}
              value={value}
              onChange={onChange}
              options={aliasRefOptions ?? []}
              openOnFocus
              placeholder={t("fieldform.alias_pick_or_type")}
              aria-label={fieldShortLabel(entry)}
            />
          )
        ) : isProviderModelField &&
          providerModels !== null &&
          providerModels.length > 0 ? (
          // Discoverable combobox (caret + filterable listbox) rather than a
          // native <datalist>, which showed no affordance — users never saw
          // the known-model list. Free text is still accepted for unlisted IDs.
          <ComboBox
            id={entry.path}
            value={value}
            onChange={onChange}
            options={providerModels}
            openOnFocus
            placeholder={t("fieldform.model_combo_placeholder")}
            emptyText={t("fieldform.model_combo_empty")}
            aria-label={t("fieldform.model_aria")}
          />
        ) : isProviderModelField && modelsFetchFailed ? (
          // Fetch failed — fall back to free text with explicit help.
          <>
            <input
              id={entry.path}
              value={value}
              onChange={(e) => onChange(e.target.value)}
              className="input-electric w-full px-3 py-2 text-sm"
              placeholder={t("fieldform.model_input_unreachable_placeholder")}
            />
            <p className="text-xs" style={{ color: "var(--pc-text-muted)" }}>
              {t("fieldform.model_catalog_unreachable_help")}{" "}
              <code>{modelFallbackExample(entry.path)}</code>).
            </p>
          </>
        ) : isProviderModelField && providerModels === null ? (
          // Fetching catalog…
          <>
            <input
              id={entry.path}
              value={value}
              onChange={(e) => onChange(e.target.value)}
              className="input-electric w-full px-3 py-2 text-sm"
              placeholder={t("fieldform.fetching_models_placeholder")}
              disabled
            />
            <p className="text-xs" style={{ color: "var(--pc-text-muted)" }}>
              {t("fieldform.fetching_models_help")}
            </p>
          </>
        ) : isAgentSystemPrompt ? (
          <textarea
            id={entry.path}
            rows={Math.max(4, Math.min(value.split("\n").length + 1, 14))}
            value={value}
            onChange={(e) => onChange(e.target.value)}
            className="input-electric w-full px-3 py-2 text-sm font-mono resize-y"
            placeholder={t("fieldform.system_prompt_placeholder")}
          />
        ) : agentSingleAliasKind && agentOptions ? (
          (agentOptions[agentSingleAliasKind] ?? []).length === 0 ? (
            <AgentEmptyAliasFallback fieldKind={agentSingleAliasKind} />
          ) : (
            <div className="flex items-center gap-2">
              <select
                id={entry.path}
                value={value}
                onChange={(e) => onChange(e.target.value)}
                className="input-electric flex-1 px-3 py-2 text-sm appearance-none cursor-pointer"
              >
                <option value="">{t("fieldform.option_none")}</option>
                {(agentOptions[agentSingleAliasKind] ?? []).map((a) => (
                  <option key={a} value={a}>
                    {a}
                  </option>
                ))}
              </select>
              {value && (
                <Link
                  to={agentAliasJumpPath(agentSingleAliasKind, value)}
                  title={`${t("fieldform.edit_in_source_prefix")}${value}${t("fieldform.edit_in_source_suffix")}`}
                  className="btn-icon flex-shrink-0"
                >
                  <ExternalLink className="h-4 w-4" />
                </Link>
              )}
            </div>
          )
        ) : agentMultiAliasKind && agentOptions ? (
          (agentOptions[agentMultiAliasKind] ?? []).length === 0 ? (
            <AgentEmptyAliasFallback fieldKind={agentMultiAliasKind} />
          ) : (
            <ArrayFieldEditor
              inputId={entry.path}
              value={value}
              onChange={onChange}
              isOptional={isOptionalArray(entry.type_hint)}
              suggestions={agentOptions[agentMultiAliasKind]}
            />
          )
        ) : isAllowedToolsField ? (
          // `allowed_tools` lists get the catalog-backed multi-select. We
          // bridge to the picker using the SAME draft representation every
          // other string-array field uses: the value is the JSON-array
          // string, so `parseArrayRows` decodes it to `string[]` for the
          // picker and `JSON.stringify` re-encodes the picker's output —
          // identical to ArrayFieldEditor.writeRows. The save path
          // (parseInput → parseStringArrayValue) never sees a difference.
          <ToolPicker
            id={entry.path}
            agent={toolAgent}
            value={parseArrayRows(value)}
            onChange={(next) => onChange(JSON.stringify(next))}
          />
        ) : isProviderModelArrayField ? (
          // Fallback models: same array editor, but each row gets the known-
          // model dropdown (falls back to free text while the catalog loads).
          <ArrayFieldEditor
            inputId={entry.path}
            value={value}
            onChange={onChange}
            isOptional={isOptionalArray(entry.type_hint)}
            suggestions={providerModels ?? undefined}
          />
        ) : renderer === "array" ? (
          <ArrayFieldEditor
            inputId={entry.path}
            value={value}
            onChange={onChange}
            isOptional={isOptionalArray(entry.type_hint)}
          />
        ) : renderer === "object" ? (
          <textarea
            id={entry.path}
            rows={Math.max(2, Math.min(value.split("\n").length + 1, 8))}
            value={value}
            onChange={(e) => onChange(e.target.value)}
            className="input-electric w-full px-3 py-2 text-sm font-mono resize-y"
            placeholder={t("fieldform.object_placeholder")}
          />
        ) : renderer === "object-array" ? (
          <ObjectArrayEditor
            inputId={entry.path}
            value={value}
            onChange={onChange}
            elementProps={elementProps ?? null}
          />
        ) : renderer === "number" ? (
          <input
            id={entry.path}
            ref={inputRef}
            type="number"
            value={value}
            aria-invalid={invalidNumber || undefined}
            // React's onChange can miss edits whose sanitised value stays "".
            onInput={optionalNumber
              ? (e) => {
                  const input = e.currentTarget;
                  onChange(input.value, input.validity.badInput);
                }
              : undefined}
            onChange={optionalNumber ? undefined : (e) => onChange(e.target.value)}
            className="input-electric w-full px-3 py-2 text-sm"
          />
        ) : agentField === "avatar" ? (
          <AgentAvatarField id={entry.path} value={value} onChange={onChange} />
        ) : showPicker ? (
          <div className="relative">
            <div className="flex items-center gap-2">
              <input
                id={entry.path}
                type="text"
                value={value}
                onChange={(e) => onChange(e.target.value)}
                className="input-electric flex-1 px-3 py-2 text-sm"
                placeholder={
                  skillBundleAlias
                    ? `shared/skills/${skillBundleAlias}/ ${t("fieldform.dir_default_leave_empty")}`
                    : t("fieldform.dir_shared_placeholder")
                }
              />
              <button
                type="button"
                data-dirpicker-trigger
                onClick={() => setPickerOpen((open) => !open)}
                className="btn-secondary inline-flex items-center gap-1.5 text-sm px-3 py-2 flex-shrink-0"
                title={t("fieldform.browse_shared_title")}
                aria-expanded={pickerOpen}
              >
                <FolderOpen className="h-4 w-4" />
                {t("fieldform.browse")}
              </button>
            </div>
            {pickerOpen && (
              <div className="absolute z-20 right-0 mt-2 w-[min(28rem,calc(100vw-3rem))]">
                <DirectoryPicker
                  value={value}
                  onSelect={(path) => {
                    onChange(path);
                    setPickerOpen(false);
                  }}
                  onClose={() => setPickerOpen(false)}
                />
              </div>
            )}
          </div>
        ) : renderer === "secret" ? (
          <SecretField
            inputId={entry.path}
            populated={entry.populated}
            value={value}
            onChange={onChange}
            multiline={entry.multiline ?? false}
          />
        ) : (
          <input
            id={entry.path}
            type="text"
            value={value}
            onChange={(e) => onChange(e.target.value)}
            className="input-electric w-full px-3 py-2 text-sm"
          />
        )}

        {showValidation && (
          <p className="text-xs text-status-error" role="alert">
            {invalidNumber ? t("cfg.field.validation.mustBeNumber") : validationMessage}
          </p>
        )}

        {showComment ? (
          <div className="flex items-center gap-1.5">
            <input
              type="text"
              value={comment}
              autoFocus={comment.length === 0}
              onChange={(e) => onCommentChange(e.target.value)}
              placeholder={t("cfg.field.commentPlaceholder")}
              className="input-electric flex-1 px-3 py-1.5 text-xs text-pc-text-secondary"
            />
            <button
              type="button"
              onClick={() => {
                onCommentChange("");
                setShowComment(false);
              }}
              title={t("cfg.field.commentHide")}
              aria-label={t("cfg.field.commentHide")}
              className="btn-icon flex-shrink-0"
            >
              <X className="h-3.5 w-3.5" />
            </button>
          </div>
        ) : (
          <button
            type="button"
            onClick={() => setShowComment(true)}
            className="inline-flex items-center gap-1 text-xs text-pc-text-faint hover:text-pc-text-secondary transition-colors"
          >
            <MessageSquarePlus className="h-3.5 w-3.5" />
            {t("cfg.field.commentAdd")}
          </button>
        )}

        {error && (
          <p
            className="mt-1 text-sm"
            style={{ color: "var(--color-status-error)" }}
          >
            <span className="font-mono text-xs">{error.code}</span>:{" "}
            {error.message}
          </p>
        )}
      </div>
    </div>
  );
}

interface ArrayFieldEditorProps {
  inputId: string;
  value: string;
  onChange: (next: string) => void;
  isOptional: boolean;
  /** When provided, each chip input gets an attached `<datalist>` so
   *  users can pick from a known list of valid values (e.g. channel
   *  aliases on an agent's `channels` field) instead of typing free text. */
  suggestions?: string[];
}

// Per-row chip editor for `Vec<String>` / `Option<Vec<String>>` fields with
// a "Rows / Text" toggle. Both views share the same underlying value (a
// JSON array string) so toggling preserves edits. Trim + drop-empty runs
// at save time in `parseArrayDraft`, not on every keystroke — typing a
// space inside a chip shouldn't truncate the entry.
function ArrayFieldEditor({
  inputId,
  value,
  onChange,
  isOptional,
  suggestions,
}: ArrayFieldEditorProps) {
  const [mode, setMode] = useState<"rows" | "text">("rows");
  const rows = useMemo(() => parseArrayRows(value), [value]);

  const writeRows = (next: string[]) => {
    onChange(JSON.stringify(next));
  };

  const setRow = (index: number, next: string) => {
    writeRows(rows.map((r, i) => (i === index ? next : r)));
  };

  const removeRow = (index: number) => {
    writeRows(rows.filter((_, i) => i !== index));
  };

  const addRow = () => {
    writeRows([...rows, ""]);
  };

  return (
    <div className="space-y-2">
      <div className="flex items-center justify-between gap-2">
        <span className="text-xs" style={{ color: "var(--pc-text-faint)" }}>
          {rows.length}{" "}
          {rows.length === 1
            ? t("fieldform.entry")
            : t("fieldform.entries")}
          {isOptional && rows.length === 0
            ? t("fieldform.saves_as_null")
            : null}
        </span>
        <div
          className="inline-flex rounded-md overflow-hidden border text-xs"
          style={{ borderColor: "var(--pc-border)" }}
        >
          <button
            type="button"
            onClick={() => setMode("rows")}
            className="px-2 py-1 inline-flex items-center gap-1"
            style={{
              background:
                mode === "rows"
                  ? "var(--pc-bg-surface-elevated)"
                  : "transparent",
              color:
                mode === "rows"
                  ? "var(--pc-text-primary)"
                  : "var(--pc-text-muted)",
            }}
            aria-pressed={mode === "rows"}
          >
            <ListIcon className="h-3 w-3" /> {t("fieldform.mode_rows")}
          </button>
          <button
            type="button"
            onClick={() => setMode("text")}
            className="px-2 py-1 inline-flex items-center gap-1"
            style={{
              background:
                mode === "text"
                  ? "var(--pc-bg-surface-elevated)"
                  : "transparent",
              color:
                mode === "text"
                  ? "var(--pc-text-primary)"
                  : "var(--pc-text-muted)",
            }}
            aria-pressed={mode === "text"}
          >
            <TypeIcon className="h-3 w-3" /> {t("fieldform.mode_text")}
          </button>
        </div>
      </div>

      {mode === "rows" ? (
        <>
          {rows.length === 0 ? (
            <p
              className="text-xs italic px-1 py-2"
              style={{ color: "var(--pc-text-faint)" }}
            >
              {t("fieldform.no_entries_add_one")}
            </p>
          ) : (
            <ul className="space-y-1.5" id={inputId}>
              {rows.map((row, i) => (
                <li key={i} className="flex items-center gap-2">
                  {suggestions && suggestions.length > 0 ? (
                    // Discoverable dropdown (caret + filterable listbox) instead
                    // of a native <datalist>, which showed no affordance. Free
                    // text is still accepted for values not in the list.
                    <ComboBox
                      className="flex-1"
                      value={row}
                      onChange={(v) => setRow(i, v)}
                      options={suggestions}
                      openOnFocus
                      placeholder={t("fieldform.value_combo_placeholder")}
                      emptyText={t("fieldform.value_combo_empty")}
                    />
                  ) : (
                    <input
                      type="text"
                      value={row}
                      onChange={(e) => setRow(i, e.target.value)}
                      className="input-electric flex-1 px-3 py-1.5 text-sm"
                      placeholder={t("fieldform.empty")}
                    />
                  )}
                  <button
                    type="button"
                    onClick={() => removeRow(i)}
                    title={t("fieldform.remove_entry")}
                    className="btn-icon flex-shrink-0"
                  >
                    <Trash2 className="h-4 w-4" />
                  </button>
                </li>
              ))}
            </ul>
          )}
          <button
            type="button"
            onClick={addRow}
            className="btn-secondary text-xs px-3 py-1.5 inline-flex items-center gap-1"
          >
            <Plus className="h-3 w-3" /> {t("fieldform.add")}
          </button>
        </>
      ) : (
        <textarea
          id={inputId}
          rows={Math.max(3, Math.min(rows.length + 1, 10))}
          value={value}
          onChange={(e) => onChange(e.target.value)}
          className="input-electric w-full px-3 py-2 text-sm font-mono resize-y"
          placeholder='["value1", "value2"]'
        />
      )}
    </div>
  );
}

interface ObjectArrayEditorProps {
  inputId: string;
  /** JSON-array string of objects. Empty/`<unset>`/invalid JSON normalize to `[]`. */
  value: string;
  onChange: (next: string) => void;
  /** Per-property metadata for the element type, walked from the JSON Schema.
   *  `null` when the schema isn't loaded yet or the element shape can't be
   *  resolved — falls back to a raw JSON textarea. */
  elementProps: ObjectArrayPropMeta[] | null;
}

// Per-row form editor for `Vec<T>` of structs (e.g. `mcp.servers`).
// Parses the JSON-array value, renders one row per element with per-property
// inputs derived from the JSON Schema, and serializes back to JSON on save.
function ObjectArrayEditor({
  inputId,
  value,
  onChange,
  elementProps,
}: ObjectArrayEditorProps) {
  const rows = useMemo<Record<string, unknown>[]>(() => {
    try {
      const parsed = JSON.parse(value || "[]");
      if (Array.isArray(parsed)) {
        return parsed.filter(
          (r): r is Record<string, unknown> =>
            typeof r === "object" && r !== null,
        );
      }
    } catch {
      /* fall through */
    }
    return [];
  }, [value]);

  const writeRows = (next: Record<string, unknown>[]) => {
    onChange(JSON.stringify(next));
  };

  const setField = (rowIdx: number, key: string, raw: unknown) => {
    const next = rows.map((r, i) => (i === rowIdx ? { ...r, [key]: raw } : r));
    writeRows(next);
  };

  const removeRow = (rowIdx: number) => {
    writeRows(rows.filter((_, i) => i !== rowIdx));
  };

  const addRow = () => {
    // Seed required-string keys with empty strings so the row renders an
    // empty input rather than nothing.
    const seed: Record<string, unknown> = {};
    if (elementProps) {
      for (const p of elementProps) {
        if (p.kind === "string" && !p.optional) seed[p.key] = "";
      }
    }
    writeRows([...rows, seed]);
  };

  // Schema not loaded or unresolvable: degrade to a raw JSON textarea so
  // the field is still editable. Visually distinct so users see why.
  if (!elementProps || elementProps.length === 0) {
    return (
      <div className="space-y-1.5">
        <p className="text-xs" style={{ color: "var(--pc-text-muted)" }}>
          {t("fieldform.element_shape_unavailable")}
        </p>
        <textarea
          id={inputId}
          rows={Math.max(4, Math.min(rows.length * 4 + 2, 16))}
          value={value || "[]"}
          onChange={(e) => onChange(e.target.value)}
          className="input-electric w-full px-3 py-2 text-sm font-mono resize-y"
          placeholder='[{"key": "value"}]'
        />
      </div>
    );
  }

  return (
    <div className="space-y-2" id={inputId}>
      <div className="flex items-center justify-between gap-2">
        <span className="text-xs" style={{ color: "var(--pc-text-faint)" }}>
          {rows.length}{" "}
          {rows.length === 1 ? t("fieldform.entry") : t("fieldform.entries")}
        </span>
        <button
          type="button"
          onClick={addRow}
          className="btn-secondary text-xs px-3 py-1.5 inline-flex items-center gap-1"
        >
          <Plus className="h-3 w-3" /> {t("fieldform.add")}
        </button>
      </div>
      {rows.length === 0 ? (
        <p
          className="text-xs italic px-1 py-2"
          style={{ color: "var(--pc-text-faint)" }}
        >
          {t("fieldform.no_entries_create_one")}
        </p>
      ) : (
        <ul className="space-y-3">
          {rows.map((row, rowIdx) => (
            <li
              key={rowIdx}
              className="rounded-md border p-3 space-y-2"
              style={{
                borderColor: "var(--pc-border)",
                background: "var(--pc-bg-base)",
              }}
            >
              <div className="flex items-center justify-between">
                <span
                  className="text-xs font-mono"
                  style={{ color: "var(--pc-text-faint)" }}
                >
                  [{rowIdx}]
                  {typeof row.name === "string" && row.name.length > 0 && (
                    <span
                      className="ml-2"
                      style={{ color: "var(--pc-text-secondary)" }}
                    >
                      {row.name}
                    </span>
                  )}
                </span>
                <button
                  type="button"
                  onClick={() => removeRow(rowIdx)}
                  title={t("fieldform.remove_entry")}
                  className="btn-icon"
                >
                  <Trash2 className="h-4 w-4" />
                </button>
              </div>
              {elementProps.map((p) => (
                <ObjectArrayField
                  key={p.key}
                  meta={p}
                  rawValue={row[p.key]}
                  onChange={(v) => setField(rowIdx, p.key, v)}
                />
              ))}
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

function ObjectArrayField({
  meta,
  rawValue,
  onChange,
}: {
  meta: ObjectArrayPropMeta;
  rawValue: unknown;
  onChange: (next: unknown) => void;
}) {
  const display = (() => {
    if (rawValue === null || rawValue === undefined) return "";
    if (typeof rawValue === "string") return rawValue;
    if (typeof rawValue === "number" || typeof rawValue === "boolean")
      return String(rawValue);
    return JSON.stringify(rawValue);
  })();
  return (
    <div>
      <label
        className="block text-xs font-mono"
        style={{ color: "var(--pc-text-secondary)" }}
      >
        {meta.key}
        {meta.optional && (
          <span
            className="ml-1.5 text-[10px]"
            style={{ color: "var(--pc-text-faint)" }}
          >
            {t("fieldform.optional_label")}
          </span>
        )}
      </label>
      {meta.description && (
        <p
          className="text-[11px] mt-0.5"
          style={{ color: "var(--pc-text-muted)" }}
        >
          {meta.description}
        </p>
      )}
      {meta.kind === "bool" ? (
        <div className="mt-1">
          <BoolSwitch
            value={display === "true"}
            onChange={(next) => onChange(next)}
          />
        </div>
      ) : meta.kind === "enum" && meta.enumVariants ? (
        <select
          value={display}
          onChange={(e) => onChange(e.target.value)}
          className="input-electric w-full px-2 py-1 mt-1 text-sm appearance-none cursor-pointer"
        >
          <option value="">—</option>
          {meta.enumVariants.map((v) => (
            <option key={v} value={v}>
              {v}
            </option>
          ))}
        </select>
      ) : meta.kind === "integer" || meta.kind === "float" ? (
        <input
          type="number"
          value={display}
          onChange={(e) => {
            const n = Number(e.target.value);
            onChange(Number.isNaN(n) || e.target.value === "" ? null : n);
          }}
          className="input-electric w-full px-2 py-1 mt-1 text-sm"
        />
      ) : meta.kind === "string-array" ? (
        // Same chip + text-mode editor the top-level FieldForm uses for
        // Vec<String> fields. Bridges its JSON-string contract to/from
        // the row object's array-typed value: rows-mode edits emit valid
        // JSON arrays we can parse into the row property; mid-edit text
        // mode stores the in-progress string verbatim, deferring shape
        // validation to save time (same way the top-level path does).
        <ArrayFieldEditor
          inputId={`${meta.key}`}
          value={
            Array.isArray(rawValue)
              ? JSON.stringify(rawValue)
              : typeof rawValue === "string"
                ? rawValue
                : "[]"
          }
          onChange={(s) => {
            try {
              const parsed = JSON.parse(s);
              if (Array.isArray(parsed)) {
                onChange(parsed);
                return;
              }
            } catch {
              /* fall through */
            }
            onChange(s);
          }}
          isOptional={meta.optional}
        />
      ) : meta.kind === "object" ? (
        <KeyValueChipEditor
          pairs={
            typeof rawValue === "object" &&
            rawValue !== null &&
            !Array.isArray(rawValue)
              ? Object.entries(rawValue as Record<string, unknown>).map(
                  ([k, v]) =>
                    [k, typeof v === "string" ? v : JSON.stringify(v)] as [
                      string,
                      string,
                    ],
                )
              : []
          }
          onChange={(pairs) => onChange(Object.fromEntries(pairs))}
        />
      ) : (
        <input
          type="text"
          value={display}
          onChange={(e) => onChange(e.target.value)}
          className="input-electric w-full px-2 py-1 mt-1 text-sm"
        />
      )}
    </div>
  );
}

// Compact key-value chip editor for `HashMap<String, String>`
// properties inside an object-array row (e.g. `mcp.servers[i].env`,
// `headers`). Mirrors `ArrayFieldEditor`'s Rows / Text toggle so a
// power user can hand-edit the JSON object form when chips get
// unwieldy. Mid-edit invalid JSON is preserved in the textarea (no
// input fight); pairs only update when the buffer parses to an object.
function KeyValueChipEditor({
  pairs,
  onChange,
}: {
  pairs: [string, string][];
  onChange: (next: [string, string][]) => void;
}) {
  const [mode, setMode] = useState<"rows" | "text">("rows");
  // Local textarea buffer — only consulted in `text` mode. Reset when
  // the user re-enters text mode so the buffer reflects current pairs;
  // cleared when leaving text mode so re-entry shows fresh JSON.
  const [textDraft, setTextDraft] = useState<string | null>(null);

  const setKey = (i: number, k: string) => {
    onChange(pairs.map((p, idx) => (idx === i ? [k, p[1]] : p)));
  };
  const setValue = (i: number, v: string) => {
    onChange(pairs.map((p, idx) => (idx === i ? [p[0], v] : p)));
  };
  const removeAt = (i: number) => {
    onChange(pairs.filter((_, idx) => idx !== i));
  };

  const switchToRows = () => {
    setTextDraft(null);
    setMode("rows");
  };
  const switchToText = () => {
    setTextDraft(JSON.stringify(Object.fromEntries(pairs), null, 2));
    setMode("text");
  };

  return (
    <div className="space-y-1.5 mt-1">
      <div className="flex items-center justify-between gap-2">
        <span className="text-xs" style={{ color: "var(--pc-text-faint)" }}>
          {pairs.length}{" "}
          {pairs.length === 1 ? t("fieldform.entry") : t("fieldform.entries")}
        </span>
        <div
          className="inline-flex rounded-md overflow-hidden border text-xs"
          style={{ borderColor: "var(--pc-border)" }}
        >
          <button
            type="button"
            onClick={switchToRows}
            className="px-2 py-1 inline-flex items-center gap-1"
            style={{
              background:
                mode === "rows"
                  ? "var(--pc-bg-surface-elevated)"
                  : "transparent",
              color:
                mode === "rows"
                  ? "var(--pc-text-primary)"
                  : "var(--pc-text-muted)",
            }}
            aria-pressed={mode === "rows"}
          >
            <ListIcon className="h-3 w-3" /> {t("fieldform.mode_rows")}
          </button>
          <button
            type="button"
            onClick={switchToText}
            className="px-2 py-1 inline-flex items-center gap-1"
            style={{
              background:
                mode === "text"
                  ? "var(--pc-bg-surface-elevated)"
                  : "transparent",
              color:
                mode === "text"
                  ? "var(--pc-text-primary)"
                  : "var(--pc-text-muted)",
            }}
            aria-pressed={mode === "text"}
          >
            <TypeIcon className="h-3 w-3" /> {t("fieldform.mode_text")}
          </button>
        </div>
      </div>

      {mode === "text" ? (
        <textarea
          rows={Math.max(3, Math.min(pairs.length + 2, 10))}
          value={
            textDraft ?? JSON.stringify(Object.fromEntries(pairs), null, 2)
          }
          onChange={(e) => {
            const v = e.target.value;
            setTextDraft(v);
            try {
              const parsed = JSON.parse(v);
              if (
                parsed &&
                typeof parsed === "object" &&
                !Array.isArray(parsed)
              ) {
                onChange(
                  Object.entries(parsed as Record<string, unknown>).map(
                    ([k, val]) =>
                      [
                        k,
                        typeof val === "string" ? val : JSON.stringify(val),
                      ] as [string, string],
                  ),
                );
              }
            } catch {
              /* keep textDraft until valid JSON */
            }
          }}
          className="input-electric w-full px-3 py-2 text-sm font-mono resize-y"
          placeholder='{"key": "value"}'
        />
      ) : (
        <>
          {pairs.length === 0 ? (
            <p
              className="text-[11px] italic"
              style={{ color: "var(--pc-text-faint)" }}
            >
              {t("fieldform.no_entries")}
            </p>
          ) : (
            <ul className="space-y-1">
              {pairs.map(([k, v], i) => (
                <li key={i} className="flex items-center gap-2">
                  <input
                    type="text"
                    value={k}
                    onChange={(e) => setKey(i, e.target.value)}
                    className="input-electric flex-1 px-2 py-1 text-sm font-mono"
                    placeholder={t("fieldform.key_placeholder")}
                  />
                  <span style={{ color: "var(--pc-text-faint)" }}>=</span>
                  <input
                    type="text"
                    value={v}
                    onChange={(e) => setValue(i, e.target.value)}
                    className="input-electric flex-1 px-2 py-1 text-sm"
                    placeholder={t("fieldform.value_placeholder")}
                  />
                  <button
                    type="button"
                    onClick={() => removeAt(i)}
                    title={t("fieldform.remove_entry")}
                    className="btn-icon flex-shrink-0"
                  >
                    <Trash2 className="h-4 w-4" />
                  </button>
                </li>
              ))}
            </ul>
          )}
          <button
            type="button"
            onClick={() => onChange([...pairs, ["", ""]])}
            className="btn-secondary text-xs px-2.5 py-1 inline-flex items-center gap-1"
          >
            <Plus className="h-3 w-3" /> {t("fieldform.add")}
          </button>
        </>
      )}
    </div>
  );
}

// Per-field drift indicator: small inline pill showing in-memory vs
// on-disk values side by side. Secret-marked paths surface only the
// fact of drift — values never leave the server (server-side hash
// compare in `compute_drift`).
function DriftDiff({ drift }: { drift: DriftEntry }) {
  if (drift.secret) {
    return (
      <p
        className="text-xs mt-1 inline-flex items-center gap-1"
        style={{ color: "var(--color-status-warning, #f5b400)" }}
      >
        ⚠ {t("fieldform.drift_secret_differs")}
      </p>
    );
  }
  const inMem = formatDriftValue(drift.in_memory_value);
  const onDisk = formatDriftValue(drift.on_disk_value);
  return (
    <div
      className="text-xs mt-1 flex flex-wrap gap-x-3 gap-y-0.5"
      style={{ color: "var(--color-status-warning, #f5b400)" }}
    >
      <span>
        {t("fieldform.drift_in_memory")}{" "}
        <code style={{ color: "var(--pc-text-secondary)" }}>{inMem}</code>
      </span>
      <span>
        {t("fieldform.drift_on_disk")}{" "}
        <code style={{ color: "var(--pc-text-secondary)" }}>{onDisk}</code>
      </span>
    </div>
  );
}

function formatDriftValue(value: unknown): string {
  if (value === null || value === undefined) return "<unset>";
  if (typeof value === "string") return value;
  try {
    return JSON.stringify(value);
  } catch {
    return String(value);
  }
}
