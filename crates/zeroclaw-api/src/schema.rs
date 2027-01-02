//! JSON Schema cleaning and validation for LLM tool-calling compatibility.
//!
//! Different model_providers support different subsets of JSON Schema. This module
//! normalizes tool schemas to improve cross-provider compatibility while
//! preserving semantic intent.
//!
//! ## What this module does
//!
//! 1. Removes unsupported keywords per model_provider strategy
//! 2. Resolves local `$ref` entries from `$defs` and `definitions`
//! 3. Flattens literal `anyOf` / `oneOf` unions when sibling constraints permit
//! 4. Strips nullable variants from simplifiable unions and `type` arrays
//! 5. Converts `const` to single-value `enum`
//! 6. Detects circular references and stops recursion safely
//!
//! # Example
//!
//! ```rust
//! use serde_json::json;
//! use zeroclaw_api::schema::SchemaCleanr;
//!
//! let dirty_schema = json!({
//!     "type": "object",
//!     "properties": {
//!         "name": {
//!             "type": "string",
//!             "minLength": 1, // Gemini rejects this
//!             "pattern": "^[a-z]+$" // Gemini rejects this
//!         },
//!         "age": {
//!             "$ref": "#/$defs/Age" // Needs resolution
//!         }
//!     },
//!     "$defs": {
//!         "Age": {
//!             "type": "integer",
//!             "minimum": 0 // Gemini rejects this
//!         }
//!     }
//! });
//!
//! let cleaned = SchemaCleanr::clean_for_gemini(dirty_schema);
//!
//! // Result:
//! // {
//! // "type": "object",
//! // "properties": {
//! // "name": { "type": "string" },
//! // "age": { "type": "integer" }
//! // }
//! // }
//! ```
//!
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Keywords that Gemini rejects for tool schemas.
pub const GEMINI_UNSUPPORTED_KEYWORDS: &[&str] = &[
    // Schema composition
    "$ref",
    "$schema",
    "$id",
    "$defs",
    "definitions",
    // Property constraints
    "additionalProperties",
    "patternProperties",
    // String constraints
    "minLength",
    "maxLength",
    "pattern",
    "format",
    // Number constraints
    "minimum",
    "maximum",
    "multipleOf",
    "exclusiveMinimum",
    "exclusiveMaximum",
    // Array constraints
    "minItems",
    "maxItems",
    "uniqueItems",
    // Object constraints
    "minProperties",
    "maxProperties",
    "propertyNames",
    // Content and annotation keywords outside Gemini's OpenAPI subset
    "contentEncoding",
    "contentMediaType",
    "$comment",
    "deprecated",
    "readOnly",
    "writeOnly",
    // Conditional subschemas (JSON Schema Draft-07+)
    "if",
    "then",
    "else",
    "dependentRequired",
    "dependentSchemas",
    "dependencies",
    // Non-standard
    "examples", // OpenAPI keyword, not JSON Schema
];

/// Keywords that should be preserved during cleaning (metadata).
const SCHEMA_META_KEYS: &[&str] = &["description", "title", "default"];

/// Keywords whose values are literal instance data, not subschemas. The cleaner
/// copies them verbatim, so keys such as `if` or `dependencies` inside them
/// survive.
const SCHEMA_DATA_KEYS: &[&str] = &["default", "enum", "const", "examples", "example"];

/// Non-validating siblings may be dropped by the existing union adaptations.
const SCHEMA_NON_VALIDATING_KEYS: &[&str] = &[
    "$comment",
    "$schema",
    "$defs",
    "definitions",
    "examples",
    "deprecated",
    "readOnly",
    "writeOnly",
];

/// Upper bound on the schema nodes `$ref` inlining may copy into one cleaned
/// schema.
///
/// Tool schemas come from MCP servers and other outside sources. Without a
/// bound, definitions that each reference the next one twice inline to `2^n`
/// copies, so a few kilobytes of `$defs` can exhaust memory. One clean
/// therefore copies at most this many nodes out of the definitions; a `$ref`
/// that would exceed the budget is treated like an unresolvable one.
const MAX_REF_INLINE_NODES: usize = 50_000;

/// Upper bound on the string bytes (object keys and string values) `$ref`
/// inlining may copy into one cleaned schema.
///
/// The node budget counts a string once whatever its length, so on its own it
/// would let one long description be copied once per reference. A `$ref`
/// whose definition would exceed either budget is treated like an
/// unresolvable one.
const MAX_REF_INLINE_BYTES: usize = 4 * 1024 * 1024;

/// Deepest nesting level, inlined definitions included, at which a `$ref` is
/// still expanded.
///
/// Cleaning recurses once per level. Without this bound a flat list of
/// definitions that each refer to the next one makes the cleaner recurse far
/// deeper than the JSON parser did when it read the schema; past it a `$ref`
/// is treated like an unresolvable one, so a cleaned schema is at most this
/// deep plus the depth of one definition.
const MAX_REF_EXPANSION_DEPTH: usize = 64;

/// Schema cleaning strategies for different LLM model_providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CleaningStrategy {
    /// Gemini (Google AI / Vertex AI) - Most restrictive
    Gemini,
    /// Anthropic Claude - Moderately permissive
    Anthropic,
    /// OpenAI GPT - Most permissive
    OpenAI,
    /// Conservative: Remove only universally unsupported keywords
    Conservative,
}

impl CleaningStrategy {
    /// Get the list of unsupported keywords for this strategy.
    pub fn unsupported_keywords(self) -> &'static [&'static str] {
        match self {
            Self::Gemini => GEMINI_UNSUPPORTED_KEYWORDS,
            Self::Anthropic => &["$ref", "$defs", "definitions"], // Anthropic doesn't resolve refs
            Self::OpenAI => &[],                                  // OpenAI is most permissive
            Self::Conservative => &["$ref", "$defs", "definitions", "additionalProperties"],
        }
    }
}

/// JSON Schema cleaner optimized for LLM tool calling.
pub struct SchemaCleanr;

impl SchemaCleanr {
    /// Clean schema for Gemini compatibility (strictest).
    ///
    /// This is the most aggressive cleaning strategy, removing all keywords
    /// that Gemini's API rejects.
    pub fn clean_for_gemini(schema: Value) -> Value {
        Self::clean(schema, CleaningStrategy::Gemini)
    }

    /// Clean schema for Anthropic compatibility.
    pub fn clean_for_anthropic(schema: Value) -> Value {
        Self::clean(schema, CleaningStrategy::Anthropic)
    }

    /// Clean schema for OpenAI compatibility (most permissive).
    pub fn clean_for_openai(schema: Value) -> Value {
        Self::clean(schema, CleaningStrategy::OpenAI)
    }

    /// Zero-copy wrapper around [`Self::clean`] for `Arc`-shared tool schemas:
    /// returns the same `Arc` when the pre-scan proves cleaning is a
    /// no-op, deep-copying the tree only when a rewrite is actually needed.
    pub fn clean_shared(schema: &Arc<Value>, strategy: CleaningStrategy) -> Arc<Value> {
        if Self::needs_cleaning(schema, strategy) {
            Arc::new(Self::clean((**schema).clone(), strategy))
        } else {
            Arc::clone(schema)
        }
    }

    /// Conservative read-only pre-scan: `true` when [`Self::clean`] with
    /// `strategy` could change `schema`.
    ///
    /// False positives are allowed (a flagged schema may clean to an equal
    /// value); false negatives are not — `!needs_cleaning(s)` must imply
    /// `clean(s) == s`. The triggers mirror every rewrite path in
    /// `clean_object`:
    ///
    /// - strategy-specific keyword removal;
    /// - `$ref` resolution, `const` → `enum`, and null-stripping in `type`
    ///   arrays;
    /// - any `anyOf`/`oneOf`, which covers union simplification and Gemini's
    ///   empty-branch pruning or combinator removal;
    /// - Gemini only: an `allOf` that is empty or has a `{}` branch. A branch
    ///   that only becomes `{}` through cleaning is flagged by the recursion.
    ///
    /// Like the cleaner, the scan treats `properties` keys as names and looks
    /// only at their values, and never looks inside data-valued keywords
    /// (`default`, `enum`, `examples`, `example`; `const` is always flagged).
    pub fn needs_cleaning(schema: &Value, strategy: CleaningStrategy) -> bool {
        match schema {
            Value::Object(obj) => {
                let unsupported = strategy.unsupported_keywords();
                for (key, value) in obj {
                    if unsupported.contains(&key.as_str()) {
                        return true;
                    }
                    match key.as_str() {
                        "$ref" | "const" | "anyOf" | "oneOf" => return true,
                        "enum" if strategy == CleaningStrategy::Gemini => {
                            if let Some(values) = value.as_array()
                                && (values.is_empty() || !values.iter().all(Value::is_string))
                            {
                                return true;
                            }
                        }
                        "allOf"
                            if strategy == CleaningStrategy::Gemini
                                && value.as_array().is_some_and(|arr| {
                                    arr.is_empty() || arr.iter().any(Self::is_empty_schema_object)
                                }) =>
                        {
                            return true;
                        }
                        "properties" if value.is_object() => {
                            if let Value::Object(props) = value
                                && props.values().any(|v| Self::needs_cleaning(v, strategy))
                            {
                                return true;
                            }
                            continue;
                        }
                        "type" if value.is_array() => return true,
                        key if SCHEMA_DATA_KEYS.contains(&key) => continue,
                        _ => {}
                    }
                    if Self::needs_cleaning(value, strategy) {
                        return true;
                    }
                }
                false
            }
            Value::Array(arr) => arr.iter().any(|v| Self::needs_cleaning(v, strategy)),
            _ => false,
        }
    }

    /// Clean schema with specified strategy.
    pub fn clean(schema: Value, strategy: CleaningStrategy) -> Value {
        // Extract $defs for reference resolution
        let defs = if let Some(obj) = schema.as_object() {
            Self::extract_defs(obj)
        } else {
            HashMap::new()
        };

        let mut cleaned = Self::clean_with_defs(schema, &defs, strategy, &mut RefStack::new());
        // Runs last: union simplification needs the original literals, and the
        // description it writes to must already be the merged one.
        if strategy == CleaningStrategy::Gemini {
            Self::restrict_enums_to_strings(&mut cleaned);
        }
        cleaned
    }

    /// Validate that a schema is suitable for LLM tool calling.
    ///
    /// Returns an error if the schema is invalid or missing required fields.
    pub fn validate(schema: &Value) -> anyhow::Result<()> {
        let obj = schema
            .as_object()
            .ok_or_else(|| anyhow::Error::msg("Schema must be an object"))?;

        // Must have 'type' field
        if !obj.contains_key("type") {
            anyhow::bail!("Schema missing required 'type' field");
        }

        // If type is 'object', should have 'properties'
        if let Some(Value::String(t)) = obj.get("type")
            && t == "object"
            && !obj.contains_key("properties")
        {
            eprintln!("warn: Object schema without 'properties' field may cause issues");
        }

        Ok(())
    }

    // --------------------------------------------------------------------
    // Internal implementation
    // --------------------------------------------------------------------

    /// Extract $defs and definitions into a flat map for reference resolution.
    fn extract_defs(obj: &Map<String, Value>) -> HashMap<String, Value> {
        let mut defs = HashMap::new();

        // Extract from $defs (JSON Schema 2019-09+)
        if let Some(Value::Object(defs_obj)) = obj.get("$defs") {
            for (key, value) in defs_obj {
                defs.insert(key.clone(), value.clone());
            }
        }

        // Extract from definitions (JSON Schema draft-07)
        if let Some(Value::Object(defs_obj)) = obj.get("definitions") {
            for (key, value) in defs_obj {
                defs.insert(key.clone(), value.clone());
            }
        }

        defs
    }

    /// Recursively clean a schema value.
    fn clean_with_defs(
        schema: Value,
        defs: &HashMap<String, Value>,
        strategy: CleaningStrategy,
        ref_stack: &mut RefStack,
    ) -> Value {
        ref_stack.depth += 1;
        let cleaned = match schema {
            Value::Object(obj) => Self::clean_object(obj, defs, strategy, ref_stack),
            Value::Array(arr) => Value::Array(
                arr.into_iter()
                    .map(|v| Self::clean_with_defs(v, defs, strategy, ref_stack))
                    .collect(),
            ),
            other => other,
        };
        ref_stack.depth -= 1;
        cleaned
    }

    /// Clean an object schema.
    fn clean_object(
        obj: Map<String, Value>,
        defs: &HashMap<String, Value>,
        strategy: CleaningStrategy,
        ref_stack: &mut RefStack,
    ) -> Value {
        // Handle $ref resolution
        if let Some(Value::String(ref_value)) = obj.get("$ref") {
            return Self::resolve_ref(ref_value, &obj, defs, strategy, ref_stack);
        }

        // Handle anyOf/oneOf simplification
        let mut cleaned_union = None;
        if obj.contains_key("anyOf") || obj.contains_key("oneOf") {
            match Self::try_simplify_union(&obj, defs, strategy, ref_stack) {
                UnionSimplification::Simplified(simplified) => return simplified,
                UnionSimplification::Kept(variants) => cleaned_union = variants,
            }
        }

        // Build cleaned object
        let mut cleaned = Map::new();
        let mut dropped_combinator = false;
        let unsupported: HashSet<&str> = strategy.unsupported_keywords().iter().copied().collect();

        for (key, value) in obj {
            // Skip unsupported keywords
            if unsupported.contains(key.as_str()) {
                continue;
            }

            // Special handling for specific keys
            match key.as_str() {
                // Convert const to enum
                "const" => {
                    cleaned.insert("enum".to_string(), json!([value]));
                }
                // Handle type arrays (remove null)
                "type" if matches!(value, Value::Array(_)) => {
                    let cleaned_value = Self::clean_type_array(value);
                    cleaned.insert(key, cleaned_value);
                }
                // Recursively clean nested schemas
                "properties" => {
                    let cleaned_value = Self::clean_properties(value, defs, strategy, ref_stack);
                    cleaned.insert(key, cleaned_value);
                }
                "items" => {
                    let cleaned_value = Self::clean_with_defs(value, defs, strategy, ref_stack);
                    cleaned.insert(key, cleaned_value);
                }
                "anyOf" | "oneOf" | "allOf" => {
                    // Reuse the variants the simplification pass already
                    // cleaned: cleaning them again would charge their `$ref`
                    // inlining against the budget a second time.
                    let cleaned_value =
                        match cleaned_union.take_if(|(union_key, _)| *union_key == key) {
                            Some((_, variants)) => Value::Array(variants),
                            None => Self::clean_union(value.clone(), defs, strategy, ref_stack),
                        };
                    if strategy == CleaningStrategy::Gemini
                        && let Value::Array(mut variants) = cleaned_value
                    {
                        // Gemini's `v1beta` `FunctionDeclaration.parameters`
                        // Schema lists `anyOf` but neither `allOf` nor `oneOf`
                        // (https://ai.google.dev/api/caching). Non-empty ones
                        // are still passed through, as before: removing them
                        // outright would discard the types and `required`
                        // lists inside, and merging them is a separate change.
                        let keep = if key == "allOf" {
                            // Empty `{}` is logical true, so dropping it from
                            // `allOf` is exact (`A AND true == A`).
                            variants.retain(|v| !Self::is_empty_schema_object(v));
                            !variants.is_empty()
                        } else {
                            Self::prune_gemini_union(&value, &mut variants)
                        };
                        if keep {
                            cleaned.insert(key, Value::Array(variants));
                        } else {
                            dropped_combinator = true;
                        }
                    } else {
                        cleaned.insert(key, cleaned_value);
                    }
                }
                // Literal data: copy verbatim.
                data_key if SCHEMA_DATA_KEYS.contains(&data_key) => {
                    cleaned.insert(key, value);
                }
                // Keep all other keys, cleaning nested objects/arrays recursively.
                _ => {
                    let cleaned_value = match value {
                        Value::Object(_) | Value::Array(_) => {
                            Self::clean_with_defs(value, defs, strategy, ref_stack)
                        }
                        other => other,
                    };
                    cleaned.insert(key, cleaned_value);
                }
            }
        }

        // If a sibling combinator (`allOf`, `anyOf`, or `oneOf`) collapsed away
        // under Gemini, retry union simplification once so single-pass cleaning
        // stays idempotent.
        if dropped_combinator
            && (cleaned.contains_key("anyOf") || cleaned.contains_key("oneOf"))
            && let UnionSimplification::Simplified(simplified) =
                Self::try_simplify_union(&cleaned, defs, strategy, ref_stack)
        {
            return simplified;
        }

        Value::Object(cleaned)
    }

    /// Apply [`Self::restrict_enum_to_strings`] to every schema in a cleaned
    /// tree, leaving literal data such as `default` alone.
    fn restrict_enums_to_strings(schema: &mut Value) {
        match schema {
            Value::Object(obj) => {
                Self::restrict_enum_to_strings(obj);
                for (key, value) in obj {
                    match (key.as_str(), value) {
                        (data_key, _) if SCHEMA_DATA_KEYS.contains(&data_key) => {}
                        // Keys in here are property names, not keywords
                        ("properties", Value::Object(props)) => {
                            props.values_mut().for_each(Self::restrict_enums_to_strings);
                        }
                        (_, value) => Self::restrict_enums_to_strings(value),
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(Self::restrict_enums_to_strings),
            _ => {}
        }
    }

    /// Gemini accepts `enum` only on string schemas and answers 400 for the
    /// whole request otherwise, so an integer or number enum from an MCP tool
    /// is moved into the description. Dropping the constraint instead of
    /// stringifying the values keeps the argument type the tool expects.
    fn restrict_enum_to_strings(obj: &mut Map<String, Value>) {
        let Some(Value::Array(values)) = obj.get("enum") else {
            return;
        };
        // null is stripped from type arrays already; do the same for its enum entry
        let non_null: Vec<Value> = values.iter().filter(|v| !v.is_null()).cloned().collect();
        if !non_null.is_empty() && non_null.iter().all(Value::is_string) {
            obj.insert("enum".to_string(), Value::Array(non_null));
            return;
        }
        // An untyped schema would accept anything once its enum is gone
        let literal_type = if values.is_empty() {
            None
        } else if non_null.is_empty() {
            Some("null")
        } else if non_null.iter().all(|v| v.is_i64() || v.is_u64()) {
            Some("integer")
        } else if non_null.iter().all(Value::is_number) {
            Some("number")
        } else if non_null.iter().all(Value::is_boolean) {
            Some("boolean")
        } else {
            None
        };
        obj.remove("enum");
        if let Some(literal_type) = literal_type {
            obj.entry("type").or_insert_with(|| json!(literal_type));
        }
        if non_null.is_empty() {
            return;
        }
        let allowed = non_null
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        let note = format!("Allowed values: {allowed}");
        let description = match obj.get("description").and_then(Value::as_str) {
            Some(existing) if !existing.is_empty() => format!("{existing} ({note})"),
            _ => note,
        };
        obj.insert("description".to_string(), Value::String(description));
    }

    /// Resolve a $ref to its definition.
    fn resolve_ref(
        ref_value: &str,
        obj: &Map<String, Value>,
        defs: &HashMap<String, Value>,
        strategy: CleaningStrategy,
        ref_stack: &mut RefStack,
    ) -> Value {
        // Prevent circular references
        if ref_stack.active.contains(ref_value) {
            eprintln!("warn: Circular $ref detected: {}", ref_value);
            return Self::preserve_meta(obj, Value::Object(Map::new()));
        }

        // Try to resolve local ref (#/$defs/Name or #/definitions/Name)
        if let Some(def_name) = Self::parse_local_ref(ref_value)
            && let Some(definition) = defs.get(def_name.as_str())
        {
            if ref_stack.depth > MAX_REF_EXPANSION_DEPTH {
                if !ref_stack.depth_warned {
                    ref_stack.depth_warned = true;
                    eprintln!(
                        "warn: $ref expansion depth limit of {MAX_REF_EXPANSION_DEPTH} levels reached; \
                         leaving {ref_value} unresolved"
                    );
                }
                return Self::preserve_meta(obj, Value::Object(Map::new()));
            }
            let cost = *ref_stack
                .definition_costs
                .entry(def_name)
                .or_insert_with(|| InlineCost::of(definition));
            if cost.nodes > ref_stack.remaining.nodes || cost.bytes > ref_stack.remaining.bytes {
                if !ref_stack.budget_warned {
                    ref_stack.budget_warned = true;
                    eprintln!(
                        "warn: $ref inlining budget of {MAX_REF_INLINE_NODES} schema nodes and \
                         {MAX_REF_INLINE_BYTES} string bytes exhausted; leaving {ref_value} unresolved"
                    );
                }
                return Self::preserve_meta(obj, Value::Object(Map::new()));
            }
            ref_stack.remaining.nodes -= cost.nodes;
            ref_stack.remaining.bytes -= cost.bytes;
            ref_stack.active.insert(ref_value.to_string());
            let cleaned = Self::clean_with_defs(definition.clone(), defs, strategy, ref_stack);
            ref_stack.active.remove(ref_value);
            return Self::preserve_meta(obj, cleaned);
        }

        // Can't resolve: return empty object with metadata
        eprintln!("warn: Cannot resolve $ref: {}", ref_value);
        Self::preserve_meta(obj, Value::Object(Map::new()))
    }

    /// Parse a local JSON Pointer ref (#/$defs/Name).
    fn parse_local_ref(ref_value: &str) -> Option<String> {
        ref_value
            .strip_prefix("#/$defs/")
            .or_else(|| ref_value.strip_prefix("#/definitions/"))
            .map(Self::decode_json_pointer)
    }

    /// Decode JSON Pointer escaping (`~0` = `~`, `~1` = `/`).
    fn decode_json_pointer(segment: &str) -> String {
        if !segment.contains('~') {
            return segment.to_string();
        }

        let mut decoded = String::with_capacity(segment.len());
        let mut chars = segment.chars().peekable();

        while let Some(ch) = chars.next() {
            if ch == '~' {
                match chars.peek().copied() {
                    Some('0') => {
                        chars.next();
                        decoded.push('~');
                    }
                    Some('1') => {
                        chars.next();
                        decoded.push('/');
                    }
                    _ => decoded.push('~'),
                }
            } else {
                decoded.push(ch);
            }
        }

        decoded
    }

    /// Simplify anyOf/oneOf only when no retained sibling constraint is lost.
    fn try_simplify_union(
        obj: &Map<String, Value>,
        defs: &HashMap<String, Value>,
        strategy: CleaningStrategy,
        ref_stack: &mut RefStack,
    ) -> UnionSimplification {
        let union_key = if obj.contains_key("anyOf") {
            "anyOf"
        } else if obj.contains_key("oneOf") {
            "oneOf"
        } else {
            return UnionSimplification::Kept(None);
        };

        let unsupported = strategy.unsupported_keywords();
        if obj.keys().any(|key| {
            let key = key.as_str();
            key != union_key
                && key != "type"
                && !SCHEMA_META_KEYS.contains(&key)
                && !SCHEMA_NON_VALIDATING_KEYS.contains(&key)
                && !unsupported.contains(&key)
        }) {
            return UnionSimplification::Kept(None);
        }

        let Some(variants) = obj.get(union_key).and_then(Value::as_array) else {
            return UnionSimplification::Kept(None);
        };

        // Clean all variants first
        let mut cleaned_variants: Vec<Value> = variants
            .iter()
            .map(|v| Self::clean_with_defs(v.clone(), defs, strategy, ref_stack))
            .collect();
        // Prune before simplifying so one pass reaches the final form. A union
        // Gemini must drop stays unsimplified for `clean_object` to omit.
        if strategy == CleaningStrategy::Gemini
            && !Self::prune_gemini_union(&obj[union_key], &mut cleaned_variants)
        {
            return UnionSimplification::Kept(Some((union_key, cleaned_variants)));
        }

        // Strip null variants. Decide on borrowed variants, so a union that
        // stays can hand all of them back to the caller unchanged.
        let non_null: Vec<&Value> = cleaned_variants
            .iter()
            .filter(|v| !Self::is_null_schema(v))
            .collect();
        let flattened = if non_null.len() == 1 {
            None
        } else {
            Self::try_flatten_literal_union(&non_null)
        };
        let simplified_type = match (&flattened, non_null.as_slice()) {
            (Some(flattened), _) => Some(flattened.get("type")),
            (None, [only]) => Some(only.get("type")),
            (None, _) => None,
        };

        // A sibling type is redundant only when the result preserves it exactly.
        let collapses = simplified_type.is_some_and(|simplified_type| {
            obj.get("type")
                .is_none_or(|sibling_type| simplified_type == Some(sibling_type))
        });
        if !collapses {
            return UnionSimplification::Kept(Some((union_key, cleaned_variants)));
        }

        let simplified = match flattened {
            Some(flattened) => flattened,
            None => match cleaned_variants
                .into_iter()
                .find(|v| !Self::is_null_schema(v))
            {
                Some(only) => only,
                None => return UnionSimplification::Kept(None),
            },
        };
        UnionSimplification::Simplified(Self::preserve_meta(obj, simplified))
    }

    /// Check if a schema represents null type.
    fn is_null_schema(value: &Value) -> bool {
        if let Some(obj) = value.as_object() {
            // { const: null }
            if let Some(Value::Null) = obj.get("const") {
                return true;
            }
            // { enum: [null] }
            if let Some(Value::Array(arr)) = obj.get("enum")
                && arr.len() == 1
                && matches!(arr[0], Value::Null)
            {
                return true;
            }
            // { type: "null" }
            if let Some(Value::String(t)) = obj.get("type")
                && t == "null"
            {
                return true;
            }
        }
        false
    }

    /// Try to flatten anyOf/oneOf with only literal values to enum.
    ///
    /// Example: `anyOf: [{const: "a"}, {const: "b"}]` -> `{type: "string", enum: ["a", "b"]}`
    fn try_flatten_literal_union(variants: &[&Value]) -> Option<Value> {
        if variants.is_empty() {
            return None;
        }

        let mut all_values = Vec::new();
        let mut common_type: Option<String> = None;

        for variant in variants {
            let obj = variant.as_object()?;

            // Extract literal value from const or single-item enum
            let literal_value = if let Some(const_val) = obj.get("const") {
                const_val.clone()
            } else if let Some(Value::Array(arr)) = obj.get("enum") {
                if arr.len() == 1 {
                    arr[0].clone()
                } else {
                    return None;
                }
            } else {
                return None;
            };

            // Check type consistency
            let variant_type = obj.get("type")?.as_str()?;
            match &common_type {
                None => common_type = Some(variant_type.to_string()),
                Some(t) if t != variant_type => return None,
                _ => {}
            }

            all_values.push(literal_value);
        }

        common_type.map(|t| {
            json!({
                "type": t,
                "enum": all_values
            })
        })
    }

    /// Clean type array, removing null.
    fn clean_type_array(value: Value) -> Value {
        if let Value::Array(types) = value {
            let non_null: Vec<Value> = types
                .into_iter()
                .filter(|v| v.as_str() != Some("null"))
                .collect();

            match non_null.len() {
                0 => Value::String("null".to_string()),
                1 => non_null
                    .into_iter()
                    .next()
                    .unwrap_or(Value::String("null".to_string())),
                _ => Value::Array(non_null),
            }
        } else {
            value
        }
    }

    /// Clean properties object.
    fn clean_properties(
        value: Value,
        defs: &HashMap<String, Value>,
        strategy: CleaningStrategy,
        ref_stack: &mut RefStack,
    ) -> Value {
        if let Value::Object(props) = value {
            let cleaned: Map<String, Value> = props
                .into_iter()
                .map(|(k, v)| (k, Self::clean_with_defs(v, defs, strategy, ref_stack)))
                .collect();
            Value::Object(cleaned)
        } else {
            value
        }
    }

    fn is_empty_schema_object(value: &Value) -> bool {
        value.as_object().is_some_and(Map::is_empty)
    }

    /// Remove the `{}` branches Gemini cleaning left in an `anyOf`/`oneOf`.
    /// Returns `false` when the whole combinator must be dropped instead,
    /// leaving `cleaned` unchanged.
    ///
    /// - A branch written as `{}` accepts anything. For `anyOf` the union is
    ///   then unconstrained, so dropping it is exact. `oneOf` requires exactly
    ///   one match (`[A, {}]` means "not A"), so dropping it is a deliberate
    ///   lossy widening.
    /// - A branch that only became `{}` (stripped constraints or an
    ///   unexpandable `$ref`) is removed if every remaining branch has a
    ///   `type` and at least one is not null. This keeps the type information
    ///   but can narrow the union.
    /// - Otherwise the remaining branches are null-only, which would reject
    ///   every non-null value, or fragments such as `required` lists, which
    ///   must not become mandatory, so the union is dropped.
    fn prune_gemini_union(original: &Value, cleaned: &mut Vec<Value>) -> bool {
        if original
            .as_array()
            .is_some_and(|branches| branches.iter().any(Self::is_empty_schema_object))
        {
            return false;
        }
        if !cleaned.iter().any(Self::is_empty_schema_object) {
            return !cleaned.is_empty();
        }
        let mut remaining = cleaned.iter().filter(|v| !Self::is_empty_schema_object(v));
        let keep = remaining.clone().all(|v| v.get("type").is_some())
            && remaining.any(|v| !Self::is_null_schema(v));
        if keep {
            cleaned.retain(|v| !Self::is_empty_schema_object(v));
        }
        keep
    }

    /// Clean union (anyOf/oneOf/allOf).
    fn clean_union(
        value: Value,
        defs: &HashMap<String, Value>,
        strategy: CleaningStrategy,
        ref_stack: &mut RefStack,
    ) -> Value {
        if let Value::Array(variants) = value {
            let cleaned: Vec<Value> = variants
                .into_iter()
                .map(|v| Self::clean_with_defs(v, defs, strategy, ref_stack))
                .collect();
            Value::Array(cleaned)
        } else {
            value
        }
    }

    /// Preserve metadata (description, title, default) from source to target.
    fn preserve_meta(source: &Map<String, Value>, mut target: Value) -> Value {
        if let Value::Object(target_obj) = &mut target {
            for &key in SCHEMA_META_KEYS {
                if let Some(value) = source.get(key) {
                    target_obj.insert(key.to_string(), value.clone());
                }
            }
        }
        target
    }
}

/// Outcome of [`SchemaCleanr::try_simplify_union`].
enum UnionSimplification {
    /// The union collapses to this schema.
    Simplified(Value),
    /// The union stays. When its variants were already cleaned they come back
    /// with the keyword they belong to, so the caller reuses them instead of
    /// cleaning them, and paying for their `$ref` inlining, a second time.
    Kept(Option<(&'static str, Vec<Value>)>),
}

/// `$ref` inlining state for one [`SchemaCleanr::clean`] call.
struct RefStack {
    /// References being inlined on the current path; a repeat is a cycle.
    active: HashSet<String>,
    /// Nesting depth of the value being cleaned (see
    /// [`MAX_REF_EXPANSION_DEPTH`]).
    depth: usize,
    /// What may still be inlined (see [`MAX_REF_INLINE_NODES`] and
    /// [`MAX_REF_INLINE_BYTES`]).
    remaining: InlineCost,
    /// Cost of each definition, computed on first use.
    definition_costs: HashMap<String, InlineCost>,
    /// Whether the exhausted-budget warning was already printed.
    budget_warned: bool,
    /// Whether the expansion-depth warning was already printed.
    depth_warned: bool,
}

impl RefStack {
    fn new() -> Self {
        Self {
            active: HashSet::new(),
            depth: 0,
            remaining: InlineCost {
                nodes: MAX_REF_INLINE_NODES,
                bytes: MAX_REF_INLINE_BYTES,
            },
            definition_costs: HashMap::new(),
            budget_warned: false,
            depth_warned: false,
        }
    }
}

/// What copying a JSON value costs against the `$ref` inlining budgets.
#[derive(Clone, Copy)]
struct InlineCost {
    /// Number of JSON values, the value itself included.
    nodes: usize,
    /// Bytes of object keys and string values.
    bytes: usize,
}

impl InlineCost {
    fn of(value: &Value) -> Self {
        let leaf = |bytes| Self { nodes: 1, bytes };
        match value {
            Value::String(text) => leaf(text.len()),
            Value::Array(items) => items
                .iter()
                .fold(leaf(0), |total, child| total.plus(Self::of(child), 0)),
            Value::Object(entries) => entries.iter().fold(leaf(0), |total, (key, child)| {
                total.plus(Self::of(child), key.len())
            }),
            _ => leaf(0),
        }
    }

    fn plus(self, child: Self, key_bytes: usize) -> Self {
        Self {
            nodes: self.nodes.saturating_add(child.nodes),
            bytes: self
                .bytes
                .saturating_add(child.bytes)
                .saturating_add(key_bytes),
        }
    }
}

/// Per-provider bounds for completed cleaned-schema memos. The byte bound is
/// deliberately small because MCP schemas are externally supplied and have no
/// intrinsic size limit; the entry bound prevents many tiny trees from
/// accumulating metadata indefinitely.
const SCHEMA_CLEAN_CACHE_MAX_ENTRIES: usize = 64;
const SCHEMA_CLEAN_CACHE_MAX_BYTES: usize = 4 * 1024 * 1024;

struct SchemaCleanCacheEntry {
    /// Identity of the source schema this result was cleaned from. `Weak`
    /// so a cache entry never keeps a replaced (e.g. MCP-reconnect) schema
    /// alive on its own.
    source: std::sync::Weak<Value>,
    /// Single-flight cell for the deep-clean result. The map lock is only
    /// ever held to install or look up this cell, never while the clean
    /// itself runs: the first caller to reach [`OnceLock::get_or_init`] on a
    /// given cell performs the deep clone, and every other caller that
    /// reused the same entry (matched by `source`) blocks on that same
    /// `get_or_init` call and observes the identical `Arc` once it
    /// resolves. A `(schema, strategy)` key is therefore deep-cleaned at
    /// most once even when several threads race a cold miss together;
    /// unrelated keys use unrelated cells, so they still clean
    /// concurrently.
    cleaned: Arc<std::sync::OnceLock<Arc<Value>>>,
    /// Conservative heap-size estimate for an initialized `cleaned` tree.
    /// Shared with the initializer so it can publish the size without
    /// reacquiring the map lock.
    retained_bytes: Arc<std::sync::atomic::AtomicUsize>,
}

/// Bounded memo of [`SchemaCleanr::clean_shared`] results, keyed by source
/// schema identity and strategy.
///
/// Cleaning is a pure function of `(schema, strategy)`, but tool schemas
/// that need rewriting (`$ref`/`$defs`, `const`, unions — pervasive in
/// generated MCP schemas) would otherwise be deep-copied on every provider
/// request. Providers that clean per request embed one of these so each
/// distinct schema is cleaned once per strategy for as long as it stays
/// registered. This holds no canonical state: entries are derived values,
/// keyed by the identity of the canonical `Arc` the tool registry owns, and
/// the memoized result is byte-stable across requests (which also keeps
/// provider-side prompt caching stable).
///
/// Retired sources are pruned whenever a dirty schema uses the cache, so a
/// replaced MCP schema does not wait for capacity pressure before its cleaned
/// tree can be released. Completed entries are additionally bounded per
/// provider by both count and estimated heap bytes. When a new result would
/// exceed either bound, admission is declined for that result instead of
/// evicting the established working set. In-flight single-flight cells are
/// never evicted; concurrent callers participating in one cold miss still
/// share exactly one computation.
///
/// Only *rewritten* results are cached. A no-op clean is returned straight
/// from the pre-scan and never inserted: such an entry's `cleaned` field
/// would be the very allocation its `source` `Weak` watches, pinning it
/// forever (the dead-entry prune could never fire), and ephemeral per-call
/// `Arc`s — the default `Tool::spec()` builds a fresh one every iteration —
/// would flood the map until the overflow clear evicted the live memos this
/// cache exists to keep.
///
/// A hit requires upgrading the stored `Weak` **and** `Arc::ptr_eq` with
/// the candidate. Stale hits are impossible twice over: while an entry
/// lives, its `Weak` keeps the source `ArcInner` allocation reserved, so no
/// new schema can occupy that address; and once the source is dropped the
/// `Weak` permanently refuses to upgrade, so the entry can only miss.
pub struct SchemaCleanCache {
    entries: std::sync::Mutex<HashMap<(usize, CleaningStrategy), SchemaCleanCacheEntry>>,
    /// Counts actual deep-clean computations (`OnceLock::get_or_init`
    /// closure runs), as opposed to cache hits or single-flight waits.
    /// Test-only: lets the concurrent single-flight regression assert that
    /// N racing callers on the same key produced exactly one deep clone,
    /// not merely that they converged on the same returned pointer (a
    /// post-compute recheck could stabilize the pointer while still having
    /// done the duplicate work).
    #[cfg(test)]
    cold_compute_count: std::sync::atomic::AtomicUsize,
}

impl Default for SchemaCleanCache {
    fn default() -> Self {
        Self::new()
    }
}

impl SchemaCleanCache {
    pub fn new() -> Self {
        Self {
            entries: std::sync::Mutex::new(HashMap::new()),
            #[cfg(test)]
            cold_compute_count: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Memoized [`SchemaCleanr::clean_shared`]: returns the shared source
    /// `Arc` when cleaning is a no-op, and otherwise the cleaned tree —
    /// deep-computed at most once per retained (live schema, strategy) pair,
    /// even when multiple threads race a cold miss on the same key together.
    ///
    /// Single-flight: the first miss for a `(schema, strategy)` key installs
    /// a shared [`OnceLock`](std::sync::OnceLock) cell in the map before the
    /// lock is released. Any other thread that misses on the *same* key
    /// (i.e. it upgrades to the same live `source`) finds that cell already
    /// installed, reuses it, and blocks in `get_or_init` instead of starting
    /// its own deep clone — so only the winner's closure ever runs, and
    /// every caller, winner and waiters alike, ends up with the one
    /// resulting `Arc`. Misses on *different* keys install independent cells
    /// and clean fully concurrently; the map lock is never held while a clean
    /// itself runs. Capacity enforcement can decline admission only for the
    /// just-completed cell, so it cannot split an in-flight computation into
    /// competing cells or discard the established working set.
    pub fn clean_shared(&self, schema: &Arc<Value>, strategy: CleaningStrategy) -> Arc<Value> {
        if !SchemaCleanr::needs_cleaning(schema, strategy) {
            // No-op: nothing worth caching or single-flighting (see the
            // struct docs — a cached no-op would self-pin its source and
            // pollute the map with ephemeral per-call allocations).
            return Arc::clone(schema);
        }

        let key = (Arc::as_ptr(schema) as usize, strategy);
        let (cell, retained_bytes) = {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // An actual in-flight caller still owns the source `Arc`, so a
            // dead source is also proof that its entry is safe to remove.
            entries.retain(|_, entry| entry.source.strong_count() > 0);
            if let Some(entry) = entries.get(&key)
                && let Some(live_source) = entry.source.upgrade()
                && Arc::ptr_eq(&live_source, schema)
            {
                (
                    Arc::clone(&entry.cleaned),
                    Arc::clone(&entry.retained_bytes),
                )
            } else {
                let cell = Arc::new(std::sync::OnceLock::new());
                let retained_bytes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                entries.insert(
                    key,
                    SchemaCleanCacheEntry {
                        source: Arc::downgrade(schema),
                        cleaned: Arc::clone(&cell),
                        retained_bytes: Arc::clone(&retained_bytes),
                    },
                );
                (cell, retained_bytes)
            }
        };

        // Outside the lock: `needs_cleaning` already proved above that this
        // schema requires a real rewrite, so `SchemaCleanr::clean_shared`
        // cannot take its no-op path here — it always performs (or, for
        // waiters, would have performed) the deep clone. Only the caller
        // that actually initializes `cell` runs the closure; concurrent
        // callers sharing `cell` block here and all observe that same
        // result `Arc`.
        let cleaned = Arc::clone(cell.get_or_init(|| {
            #[cfg(test)]
            self.cold_compute_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let cleaned = SchemaCleanr::clean_shared(schema, strategy);
            retained_bytes.store(
                estimated_json_heap_bytes(&cleaned),
                std::sync::atomic::Ordering::Relaxed,
            );
            cleaned
        }));
        self.enforce_retention_bounds(key, &cell);
        cleaned
    }

    fn enforce_retention_bounds(
        &self,
        current_key: (usize, CleaningStrategy),
        current_cell: &Arc<std::sync::OnceLock<Arc<Value>>>,
    ) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.retain(|_, entry| entry.source.strong_count() > 0);

        let completed_count = entries
            .values()
            .filter(|entry| entry.cleaned.get().is_some())
            .count();
        let completed_bytes = entries.values().fold(0usize, |total, entry| {
            total.saturating_add(
                entry
                    .retained_bytes
                    .load(std::sync::atomic::Ordering::Relaxed),
            )
        });
        if completed_count <= SCHEMA_CLEAN_CACHE_MAX_ENTRIES
            && completed_bytes <= SCHEMA_CLEAN_CACHE_MAX_BYTES
        {
            return;
        }

        // Preserve the already-admitted working set. Clearing every completed
        // entry here makes a stable roster just one item over the cap thrash:
        // the last schema evicts all earlier schemas, then the next request
        // deep-cleans almost the entire roster again. Removing only the
        // just-completed cell implements admission control: the established
        // bounded set stays hot, while an over-budget schema is recomputed on
        // its next use. The identity check prevents an old caller from
        // removing a replacement entry installed at the same key.
        if entries.get(&current_key).is_some_and(|entry| {
            entry.cleaned.get().is_some() && Arc::ptr_eq(&entry.cleaned, current_cell)
        }) {
            entries.remove(&current_key);
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// Test-only: number of times the deep-clean closure actually ran
    /// (as opposed to cache hits or single-flight waits).
    #[cfg(test)]
    fn cold_compute_count(&self) -> usize {
        self.cold_compute_count
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Estimate the heap retained by a JSON tree without serializing or allocating
/// a second representation. Container overhead is intentionally rounded up;
/// this is a retention guard, not an allocator accounting API.
fn estimated_json_heap_bytes(value: &Value) -> usize {
    fn heap_bytes(value: &Value) -> usize {
        match value {
            Value::Null | Value::Bool(_) | Value::Number(_) => 0,
            Value::String(text) => text.capacity(),
            Value::Array(items) => items.iter().fold(
                items
                    .capacity()
                    .saturating_mul(std::mem::size_of::<Value>()),
                |total, child| total.saturating_add(heap_bytes(child)),
            ),
            Value::Object(entries) => {
                const MAP_NODE_OVERHEAD: usize = 3 * std::mem::size_of::<usize>();
                entries.iter().fold(0usize, |total, (key, child)| {
                    total.saturating_add(
                        std::mem::size_of::<String>()
                            + std::mem::size_of::<Value>()
                            + MAP_NODE_OVERHEAD
                            + key.capacity()
                            + heap_bytes(child),
                    )
                })
            }
        }
    }

    std::mem::size_of::<Value>().saturating_add(heap_bytes(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_STRATEGIES: [CleaningStrategy; 4] = [
        CleaningStrategy::Anthropic,
        CleaningStrategy::OpenAI,
        CleaningStrategy::Gemini,
        CleaningStrategy::Conservative,
    ];

    /// `!needs_cleaning(s)` must imply `clean(s) == s` — the safety contract
    /// that lets `clean_shared` skip the deep copy.
    #[test]
    fn test_needs_cleaning_false_implies_clean_is_identity() {
        let clean_schemas = [
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path" },
                    "recursive": { "type": "boolean", "default": false },
                    "depth": { "type": "integer" }
                },
                "required": ["path"]
            }),
            json!({
                "type": "object",
                "properties": {
                    "items": { "type": "array", "items": { "type": "string" } },
                    "mode": { "type": "string", "enum": ["fast", "slow"] }
                }
            }),
            json!({ "type": "object", "properties": {} }),
        ];
        for strategy in ALL_STRATEGIES {
            for schema in &clean_schemas {
                assert!(
                    !SchemaCleanr::needs_cleaning(schema, strategy),
                    "expected no cleaning needed for {schema} under {strategy:?}"
                );
                assert_eq!(
                    SchemaCleanr::clean(schema.clone(), strategy),
                    *schema,
                    "clean must be identity when needs_cleaning is false ({strategy:?})"
                );
            }
        }
    }

    /// Every rewrite path in the cleaner must be flagged by the pre-scan.
    #[test]
    fn test_needs_cleaning_flags_every_rewrite_trigger() {
        let dirty = [
            // $ref resolution happens for every strategy.
            json!({ "$ref": "#/$defs/Age", "$defs": { "Age": { "type": "integer" } } }),
            // const → enum conversion.
            json!({ "const": "fixed" }),
            // anyOf/oneOf simplification.
            json!({ "anyOf": [{ "type": "string" }, { "type": "null" }] }),
            json!({ "oneOf": [{ "type": "string" }, { "type": "number" }] }),
            // type-array null stripping.
            json!({ "type": ["string", "null"] }),
            // Nested trigger below the top level.
            json!({
                "type": "object",
                "properties": { "role": { "const": "admin" } }
            }),
        ];
        for schema in &dirty {
            assert!(
                SchemaCleanr::needs_cleaning(schema, CleaningStrategy::OpenAI),
                "expected cleaning flagged even for the most permissive strategy: {schema}"
            );
        }
        // Strategy-specific keyword removal.
        let has_min_length = json!({ "type": "string", "minLength": 1 });
        assert!(SchemaCleanr::needs_cleaning(
            &has_min_length,
            CleaningStrategy::Gemini
        ));
        assert!(!SchemaCleanr::needs_cleaning(
            &has_min_length,
            CleaningStrategy::Anthropic
        ));
    }

    #[test]
    fn schema_clean_cache_memoizes_dirty_schema_per_identity() {
        let cache = SchemaCleanCache::new();
        let dirty = Arc::new(json!({ "type": "string", "const": "x" }));

        let first = cache.clean_shared(&dirty, CleaningStrategy::Anthropic);
        let second = cache.clean_shared(&dirty, CleaningStrategy::Anthropic);

        assert!(
            !Arc::ptr_eq(&dirty, &first),
            "dirty schema must be rewritten"
        );
        assert!(
            Arc::ptr_eq(&first, &second),
            "repeated cleaning of the same live schema must return the memoized allocation"
        );
        assert_eq!(
            *first,
            SchemaCleanr::clean((*dirty).clone(), CleaningStrategy::Anthropic),
            "memoized result must equal the uncached cleaner output"
        );
    }

    #[test]
    fn schema_clean_cache_shares_clean_schema_without_inserting() {
        let cache = SchemaCleanCache::new();
        let clean = Arc::new(json!({
            "type": "object",
            "properties": { "path": { "type": "string" } }
        }));

        let shared = cache.clean_shared(&clean, CleaningStrategy::OpenAI);
        assert!(
            Arc::ptr_eq(&clean, &shared),
            "no-op cleaning must share the source Arc, not copy it"
        );
        assert_eq!(
            cache.len(),
            0,
            "no-op results must not be cached: a cached no-op self-pins its \
             source (cleaned aliases it, so the dead-entry prune can never \
             fire) and ephemeral per-call Arcs from the default Tool::spec() \
             would flood the map"
        );
    }

    #[test]
    fn schema_clean_cache_keys_strategies_independently() {
        let cache = SchemaCleanCache::new();
        // Dirty for Gemini (minLength is stripped), no-op for Anthropic.
        let schema = Arc::new(json!({ "type": "string", "minLength": 1 }));

        let gemini = cache.clean_shared(&schema, CleaningStrategy::Gemini);
        let anthropic = cache.clean_shared(&schema, CleaningStrategy::Anthropic);

        assert!(!Arc::ptr_eq(&schema, &gemini));
        assert!(gemini.get("minLength").is_none());
        assert!(
            Arc::ptr_eq(&schema, &anthropic),
            "a strategy the schema is already clean for must still share"
        );
        assert!(
            Arc::ptr_eq(
                &gemini,
                &cache.clean_shared(&schema, CleaningStrategy::Gemini)
            ),
            "each strategy keeps its own memoized entry"
        );
    }

    #[test]
    fn schema_clean_cache_never_serves_stale_result_for_new_schema() {
        let cache = SchemaCleanCache::new();
        let original = Arc::new(json!({ "type": "string", "const": "old" }));
        let original_cleaned = cache.clean_shared(&original, CleaningStrategy::OpenAI);
        assert_eq!(original_cleaned["enum"], json!(["old"]));
        drop(original);

        // A replacement schema (e.g. MCP reconnect) cannot land at the old
        // address while the entry lives — the entry's own `Weak` keeps the
        // old `ArcInner` allocation reserved — so this exercises the plain
        // miss-then-recompute path. Address reuse only becomes possible
        // after the entry (and its `Weak`) is pruned, at which point no
        // stale entry exists to hit. Either way: fresh compute.
        let replacement = Arc::new(json!({ "type": "string", "const": "new" }));
        let replacement_cleaned = cache.clean_shared(&replacement, CleaningStrategy::OpenAI);
        assert_eq!(
            replacement_cleaned["enum"],
            json!(["new"]),
            "cache must never serve a dropped schema's cleaned result"
        );
    }

    #[test]
    fn schema_clean_cache_stays_entry_bounded_when_all_sources_live() {
        let cache = SchemaCleanCache::new();
        let sources: Vec<Arc<Value>> = (0..=SCHEMA_CLEAN_CACHE_MAX_ENTRIES)
            .map(|i| Arc::new(json!({ "type": "string", "const": format!("v{i}") })))
            .collect();
        for source in &sources {
            cache.clean_shared(source, CleaningStrategy::OpenAI);
        }
        assert!(
            cache.len() <= SCHEMA_CLEAN_CACHE_MAX_ENTRIES,
            "cache must never retain more than its cap ({}), got {}",
            SCHEMA_CLEAN_CACHE_MAX_ENTRIES,
            cache.len()
        );
    }

    #[test]
    fn schema_clean_cache_preserves_working_set_when_roster_exceeds_entry_cap() {
        let cache = SchemaCleanCache::new();
        let sources: Vec<Arc<Value>> = (0..=SCHEMA_CLEAN_CACHE_MAX_ENTRIES)
            .map(|i| Arc::new(json!({ "type": "string", "const": format!("v{i}") })))
            .collect();

        for source in &sources {
            cache.clean_shared(source, CleaningStrategy::OpenAI);
        }
        assert_eq!(
            cache.cold_compute_count(),
            sources.len(),
            "the first pass must clean each distinct dirty schema once"
        );

        for source in &sources {
            cache.clean_shared(source, CleaningStrategy::OpenAI);
        }
        assert_eq!(
            cache.cold_compute_count(),
            sources.len() + 1,
            "a stable roster one schema over the cap should recompute only the \
             unadmitted schema, not evict and rebuild the retained working set"
        );
        assert_eq!(cache.len(), SCHEMA_CLEAN_CACHE_MAX_ENTRIES);
    }

    #[test]
    fn schema_clean_cache_prunes_retired_source_without_capacity_pressure() {
        let cache = SchemaCleanCache::new();
        let retired = Arc::new(json!({ "type": "string", "const": "retired" }));
        let retired_cleaned = cache.clean_shared(&retired, CleaningStrategy::OpenAI);
        let retired_cleaned_weak = Arc::downgrade(&retired_cleaned);
        drop(retired_cleaned);
        drop(retired);
        assert!(
            retired_cleaned_weak.upgrade().is_some(),
            "the cache should own the cleaned allocation before retirement"
        );

        let active = Arc::new(json!({ "type": "string", "const": "active" }));
        cache.clean_shared(&active, CleaningStrategy::OpenAI);

        assert!(
            retired_cleaned_weak.upgrade().is_none(),
            "ordinary dirty-schema activity must release a retired source's \
             cleaned allocation without filling the cache first"
        );
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn schema_clean_cache_does_not_retain_one_oversized_external_schema() {
        let cache = SchemaCleanCache::new();
        let oversized = Arc::new(json!({
            "type": "string",
            "const": "x".repeat(SCHEMA_CLEAN_CACHE_MAX_BYTES)
        }));

        let cleaned = cache.clean_shared(&oversized, CleaningStrategy::OpenAI);
        assert_eq!(&cleaned["enum"][0], oversized.get("const").unwrap());
        assert_eq!(
            cache.len(),
            0,
            "one externally supplied schema larger than the byte budget must \
             not remain retained by the provider cache"
        );
    }

    #[test]
    fn schema_clean_cache_pressure_never_evicts_in_flight_cell() {
        let cache = SchemaCleanCache::new();
        let in_flight_source = Arc::new(json!({ "type": "string", "const": "in-flight" }));
        let in_flight_key = (
            Arc::as_ptr(&in_flight_source) as usize,
            CleaningStrategy::OpenAI,
        );
        let in_flight_cell = Arc::new(std::sync::OnceLock::new());
        cache
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                in_flight_key,
                SchemaCleanCacheEntry {
                    source: Arc::downgrade(&in_flight_source),
                    cleaned: Arc::clone(&in_flight_cell),
                    retained_bytes: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                },
            );

        let live_sources: Vec<Arc<Value>> = (0..=SCHEMA_CLEAN_CACHE_MAX_ENTRIES)
            .map(|i| Arc::new(json!({ "type": "string", "const": format!("v{i}") })))
            .collect();
        for source in &live_sources {
            cache.clean_shared(source, CleaningStrategy::OpenAI);
        }

        let entries = cache
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            entries.get(&in_flight_key).is_some_and(|entry| {
                entry.cleaned.get().is_none() && Arc::ptr_eq(&entry.cleaned, &in_flight_cell)
            }),
            "capacity enforcement must retain the installed single-flight \
             cell until its first computation finishes"
        );
    }

    /// Regression for a single-flight gap: releasing the map lock before
    /// cleaning let two concurrent cold misses on the *same* `(schema,
    /// strategy)` key both deep-clean and then race to insert, so callers
    /// could observe different allocations for what should be one memoized
    /// result. Races many threads on a common start line against one dirty
    /// schema and asserts both that the deep clean ran exactly once (via
    /// the test-only compute counter, not just pointer convergence — a
    /// post-compute recheck could stabilize the returned pointer while
    /// still having done the duplicate work) and that every racer shares
    /// that one allocation.
    #[test]
    fn schema_clean_cache_single_flights_concurrent_cold_miss_on_same_key() {
        const RACERS: usize = 32;

        let cache = Arc::new(SchemaCleanCache::new());
        // A schema with real fan-out so a duplicate deep clone is not just
        // wasted CPU cycles but a genuinely distinct tree.
        let properties: Map<String, Value> = (0..64)
            .map(|i| (format!("field_{i}"), json!({ "const": format!("v{i}") })))
            .collect();
        let dirty: Arc<Value> = Arc::new(json!({
            "type": "object",
            "properties": Value::Object(properties)
        }));

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(RACERS));
        let handles: Vec<_> = (0..RACERS)
            .map(|_| {
                let cache = Arc::clone(&cache);
                let dirty = Arc::clone(&dirty);
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    // Every racer blocks here until all RACERS threads have
                    // started, so the misses genuinely overlap instead of
                    // serializing through thread-spawn latency.
                    barrier.wait();
                    cache.clean_shared(&dirty, CleaningStrategy::Anthropic)
                })
            })
            .collect();

        let results: Vec<Arc<Value>> = handles
            .into_iter()
            .map(|h| h.join().expect("racer thread panicked"))
            .collect();

        assert_eq!(
            cache.cold_compute_count(),
            1,
            "single-flight must deep-clean exactly once for a (schema, \
             strategy) key raced by {RACERS} concurrent callers; a count \
             greater than 1 means concurrent misses each deep-cloned \
             independently instead of sharing the first computation"
        );

        let first = &results[0];
        assert!(
            !Arc::ptr_eq(first, &dirty),
            "dirty schema must actually be rewritten by the single \
             computation, not shared as-is"
        );
        for (i, result) in results.iter().enumerate() {
            assert!(
                Arc::ptr_eq(first, result),
                "racer {i} observed a different allocation than racer 0; \
                 every concurrent caller on the same key must share the \
                 one single-flighted result"
            );
        }
    }

    #[test]
    fn test_clean_shared_returns_same_arc_when_clean() {
        let schema = Arc::new(json!({
            "type": "object",
            "properties": { "path": { "type": "string" } }
        }));
        let shared = SchemaCleanr::clean_shared(&schema, CleaningStrategy::Anthropic);
        assert!(
            Arc::ptr_eq(&schema, &shared),
            "clean schema must be shared, not copied"
        );

        let dirty = Arc::new(json!({ "type": "string", "const": "x" }));
        let cleaned = SchemaCleanr::clean_shared(&dirty, CleaningStrategy::Anthropic);
        assert!(!Arc::ptr_eq(&dirty, &cleaned));
        assert_eq!(cleaned["enum"], json!(["x"]));
    }

    #[test]
    fn test_remove_unsupported_keywords() {
        let schema = json!({
            "type": "string",
            "minLength": 1,
            "maxLength": 100,
            "pattern": "^[a-z]+$",
            "description": "A lowercase string"
        });

        let cleaned = SchemaCleanr::clean_for_gemini(schema);

        assert_eq!(cleaned["type"], "string");
        assert_eq!(cleaned["description"], "A lowercase string");
        assert!(cleaned.get("minLength").is_none());
        assert!(cleaned.get("maxLength").is_none());
        assert!(cleaned.get("pattern").is_none());
    }

    #[test]
    fn test_resolve_ref() {
        let schema = json!({
            "type": "object",
            "properties": {
                "age": {
                    "$ref": "#/$defs/Age"
                }
            },
            "$defs": {
                "Age": {
                    "type": "integer",
                    "minimum": 0
                }
            }
        });

        let cleaned = SchemaCleanr::clean_for_gemini(schema);

        assert_eq!(cleaned["properties"]["age"]["type"], "integer");
        assert!(cleaned["properties"]["age"].get("minimum").is_none()); // Stripped by Gemini strategy
        assert!(cleaned.get("$defs").is_none());
    }

    #[test]
    fn test_resolve_ref_decodes_json_pointer_escapes() {
        let schema = json!({
            "type": "object",
            "properties": {
                "slash": { "$ref": "#/$defs/Foo~1Bar" },
                "tilde": { "$ref": "#/$defs/Tilde~0Name" }
            },
            "$defs": {
                "Foo/Bar": { "type": "string" },
                "Tilde~Name": { "type": "integer" }
            }
        });

        let cleaned = SchemaCleanr::clean_for_anthropic(schema);

        assert_eq!(cleaned["properties"]["slash"]["type"], "string");
        assert_eq!(cleaned["properties"]["tilde"]["type"], "integer");
        assert!(cleaned.get("$defs").is_none());
    }

    #[test]
    fn local_refs_decode_tilde_escapes_once_without_aliasing_definition_names() {
        let schema = json!({
            "type": "object",
            "properties": {
                "slash": { "$ref": "#/$defs/shape~1name" },
                "literal_escape": { "$ref": "#/$defs/shape~01name" }
            },
            "$defs": {
                "shape/name": { "type": "boolean" },
                "shape~1name": { "type": "integer" }
            }
        });
        let expected = json!({
            "type": "object",
            "properties": {
                "slash": { "type": "boolean" },
                "literal_escape": { "type": "integer" }
            }
        });

        for clean in [
            SchemaCleanr::clean_for_anthropic as fn(Value) -> Value,
            SchemaCleanr::clean_for_gemini,
        ] {
            assert_eq!(clean(schema.clone()), expected);
        }
    }

    #[test]
    fn test_flatten_literal_union() {
        let schema = json!({
            "anyOf": [
                { "const": "admin", "type": "string" },
                { "const": "user", "type": "string" },
                { "const": "guest", "type": "string" }
            ]
        });

        let cleaned = SchemaCleanr::clean_for_gemini(schema);

        assert_eq!(cleaned["type"], "string");
        assert!(cleaned["enum"].is_array());
        let enum_values = cleaned["enum"].as_array().unwrap();
        assert_eq!(enum_values.len(), 3);
        assert!(enum_values.contains(&json!("admin")));
        assert!(enum_values.contains(&json!("user")));
        assert!(enum_values.contains(&json!("guest")));
    }

    #[test]
    fn test_strip_null_from_union() {
        let schema = json!({
            "oneOf": [
                { "type": "string" },
                { "type": "null" }
            ]
        });

        let cleaned = SchemaCleanr::clean_for_gemini(schema);

        // Should simplify to just { type: "string" }
        assert_eq!(cleaned["type"], "string");
        assert!(cleaned.get("oneOf").is_none());
    }

    /// Shape of an MCP issue-tracker tool generated by zod-to-json-schema:
    /// `priority` is an integer enum and `limit` is `.positive()`, which emits
    /// `exclusiveMinimum`. Gemini answers 400 to either.
    #[test]
    fn test_gemini_rejects_integer_enum_and_exclusive_bounds() {
        let schema = json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "properties": {
                "priority": {
                    "type": "integer",
                    "enum": [0, 1, 2, 3, 4],
                    "description": "Issue priority"
                },
                "limit": { "type": "number", "exclusiveMinimum": 0, "maximum": 250 },
                "state": { "type": ["string", "null"], "enum": ["open", "closed", null] },
                "payload": { "type": "string", "contentEncoding": "base64" }
            },
            "required": ["priority"]
        });

        let gemini = SchemaCleanr::clean_for_gemini(schema.clone());
        let props = &gemini["properties"];
        assert!(props["priority"].get("enum").is_none());
        assert_eq!(props["priority"]["type"], "integer");
        assert_eq!(
            props["priority"]["description"],
            "Issue priority (Allowed values: 0, 1, 2, 3, 4)"
        );
        assert!(props["limit"].get("exclusiveMinimum").is_none());
        assert_eq!(props["state"]["enum"], json!(["open", "closed"]));
        assert!(props["payload"].get("contentEncoding").is_none());

        // other providers keep the integer enum
        let openai = SchemaCleanr::clean_for_openai(schema);
        assert_eq!(
            openai["properties"]["priority"]["enum"],
            json!([0, 1, 2, 3, 4])
        );
    }

    #[test]
    fn test_needs_cleaning_flags_gemini_non_string_enum() {
        let schema = json!({ "type": "integer", "enum": [1, 2] });
        assert!(SchemaCleanr::needs_cleaning(
            &schema,
            CleaningStrategy::Gemini
        ));
        assert!(!SchemaCleanr::needs_cleaning(
            &schema,
            CleaningStrategy::OpenAI
        ));
    }

    #[test]
    fn test_gemini_shared_cleaning_matches_clean_for_empty_enum() {
        let schema = Arc::new(json!({ "type": "string", "enum": [] }));
        let shared = SchemaCleanr::clean_shared(&schema, CleaningStrategy::Gemini);
        assert_eq!(*shared, json!({ "type": "string" }));
        assert_eq!(*shared, SchemaCleanr::clean_for_gemini((*schema).clone()));
    }

    /// Union simplification has to see the literals before the Gemini pass
    /// removes them.
    #[test]
    fn test_gemini_simplifies_unions_before_restricting_enums() {
        for null_branch in [json!({ "const": null }), json!({ "enum": [null] })] {
            let cleaned = SchemaCleanr::clean_for_gemini(json!({
                "oneOf": [{ "type": "string" }, null_branch]
            }));
            assert_eq!(cleaned, json!({ "type": "string" }));
        }

        let cleaned = SchemaCleanr::clean_for_gemini(json!({
            "anyOf": [
                { "type": "integer", "const": 1 },
                { "type": "integer", "const": 2 }
            ]
        }));
        assert_eq!(
            cleaned,
            json!({ "type": "integer", "description": "Allowed values: 1, 2" })
        );
    }

    /// Without a type, a union branch that loses its enum would match anything.
    #[test]
    fn test_gemini_types_untyped_literal_branches_of_kept_unions() {
        let cleaned = SchemaCleanr::clean_for_gemini(json!({
            "oneOf": [{ "type": "string" }, { "const": 1 }, { "const": null }]
        }));
        assert_eq!(
            cleaned["oneOf"],
            json!([
                { "type": "string" },
                { "type": "integer", "description": "Allowed values: 1" },
                { "type": "null" }
            ])
        );
    }

    #[test]
    fn test_gemini_keeps_allowed_values_when_description_is_overridden() {
        let cleaned = SchemaCleanr::clean_for_gemini(json!({
            "type": "object",
            "properties": {
                "by_ref": { "$ref": "#/$defs/Priority", "description": "Issue priority" },
                "nullable": {
                    "anyOf": [{ "type": "integer", "enum": [1, 2] }, { "type": "null" }],
                    "description": "Retry level"
                }
            },
            "$defs": {
                "Priority": { "type": "integer", "enum": [0, 1], "description": "Shared" }
            }
        }));
        let props = &cleaned["properties"];
        assert_eq!(
            props["by_ref"],
            json!({ "type": "integer", "description": "Issue priority (Allowed values: 0, 1)" })
        );
        assert_eq!(
            props["nullable"],
            json!({ "type": "integer", "description": "Retry level (Allowed values: 1, 2)" })
        );
    }

    #[test]
    fn test_gemini_enum_restriction_skips_default_data() {
        let default = json!({ "enum": [1, 2] });
        let cleaned = SchemaCleanr::clean_for_gemini(json!({
            "type": "object",
            "default": default,
            // a property may itself be called "default"
            "properties": { "default": { "type": "integer", "enum": [1, 2] } }
        }));
        assert_eq!(cleaned["default"], default);
        assert_eq!(
            cleaned["properties"]["default"],
            json!({ "type": "integer", "description": "Allowed values: 1, 2" })
        );
    }

    #[test]
    fn test_const_to_enum() {
        let schema = json!({
            "const": "fixed_value",
            "description": "A constant"
        });

        let cleaned = SchemaCleanr::clean_for_gemini(schema);

        assert_eq!(cleaned["enum"], json!(["fixed_value"]));
        assert_eq!(cleaned["description"], "A constant");
        assert!(cleaned.get("const").is_none());
    }

    #[test]
    fn test_preserve_metadata() {
        let schema = json!({
            "$ref": "#/$defs/Name",
            "description": "User's name",
            "title": "Name Field",
            "default": "Anonymous",
            "$defs": {
                "Name": {
                    "type": "string"
                }
            }
        });

        let cleaned = SchemaCleanr::clean_for_gemini(schema);

        assert_eq!(cleaned["type"], "string");
        assert_eq!(cleaned["description"], "User's name");
        assert_eq!(cleaned["title"], "Name Field");
        assert_eq!(cleaned["default"], "Anonymous");
    }

    #[test]
    fn test_circular_ref_prevention() {
        let schema = json!({
            "type": "object",
            "properties": {
                "parent": {
                    "$ref": "#/$defs/Node"
                }
            },
            "$defs": {
                "Node": {
                    "type": "object",
                    "properties": {
                        "child": {
                            "$ref": "#/$defs/Node"
                        }
                    }
                }
            }
        });

        // Should not panic on circular reference
        let cleaned = SchemaCleanr::clean_for_gemini(schema);

        assert_eq!(cleaned["properties"]["parent"]["type"], "object");
        // Circular reference should be broken
    }

    /// `n` chained definitions where each one references the next twice, so
    /// unbounded inlining copies the last definition `2^n` times.
    fn doubling_ref_chain(n: usize) -> Value {
        let mut defs = Map::new();
        for i in 0..n {
            let next = format!("#/$defs/D{}", i + 1);
            defs.insert(
                format!("D{i}"),
                json!({"type": "object", "properties": {"a": {"$ref": next}, "b": {"$ref": next}}}),
            );
        }
        defs.insert(format!("D{n}"), json!({"type": "string"}));
        json!({
            "type": "object",
            "properties": {"root": {"$ref": "#/$defs/D0"}},
            "$defs": defs,
        })
    }

    fn json_nodes(value: &Value) -> usize {
        match value {
            Value::Array(items) => 1 + items.iter().map(json_nodes).sum::<usize>(),
            Value::Object(entries) => 1 + entries.values().map(json_nodes).sum::<usize>(),
            _ => 1,
        }
    }

    #[test]
    fn ref_inlining_is_bounded_by_the_node_budget() {
        // Unbounded, 16 links (about 1.5 kB) inline to roughly 900k nodes;
        // 34 links never finish.
        let schema = doubling_ref_chain(16);
        let input_nodes = json_nodes(&schema);
        for strategy in ALL_STRATEGIES {
            let output_nodes = json_nodes(&SchemaCleanr::clean(schema.clone(), strategy));
            assert!(
                output_nodes <= input_nodes + MAX_REF_INLINE_NODES,
                "{strategy:?}: {input_nodes} input nodes cleaned to {output_nodes} nodes"
            );
        }
    }

    #[test]
    fn shared_refs_within_the_node_budget_are_fully_inlined() {
        let cleaned = SchemaCleanr::clean(doubling_ref_chain(8), CleaningStrategy::Conservative);
        let mut level = vec![&cleaned["properties"]["root"]];
        for _ in 0..8 {
            level = level
                .into_iter()
                .flat_map(|node| [&node["properties"]["a"], &node["properties"]["b"]])
                .collect();
        }
        assert_eq!(level.len(), 256);
        assert!(level.iter().all(|leaf| **leaf == json!({"type": "string"})));
    }

    #[test]
    fn ref_past_the_node_budget_becomes_the_unresolved_ref_schema() {
        let properties: Map<String, Value> = (0..MAX_REF_INLINE_NODES)
            .map(|i| (format!("p{i}"), json!({"type": "string"})))
            .collect();
        let schema = json!({
            "type": "object",
            "properties": {"big": {"$ref": "#/$defs/Big", "description": "kept"}},
            "$defs": {"Big": {"type": "object", "properties": properties}},
        });

        let cleaned = SchemaCleanr::clean(schema, CleaningStrategy::Conservative);

        let big = &cleaned["properties"]["big"];
        assert!(
            *big == json!({"description": "kept"}),
            "over-budget $ref was inlined ({} nodes)",
            json_nodes(big)
        );
    }

    #[test]
    fn union_variants_are_charged_once_against_the_node_budget() {
        // Two alternatives whose fields both refer to one enum of 12,500
        // codes: 12,503 nodes per copy, 25,006 for the two the union keeps.
        let codes: Vec<Value> = (0..12_500).map(|i| json!(format!("P{i:05}"))).collect();
        let product = json!({"type": "string", "enum": codes});
        let alternative = |field: &str, schema: Value| json!({"type": "object", "properties": {field: schema}, "required": [field]});
        let product_ref = json!({"$ref": "#/$defs/Product"});
        let expected = json!([
            alternative("pickup", product.clone()),
            alternative("delivery", product.clone()),
        ]);

        for union_key in ["anyOf", "oneOf"] {
            let schema = json!({
                union_key: [
                    alternative("pickup", product_ref.clone()),
                    alternative("delivery", product_ref.clone()),
                ],
                "$defs": {"Product": product.clone()},
            });
            for strategy in ALL_STRATEGIES {
                let cleaned = SchemaCleanr::clean(schema.clone(), strategy);
                assert!(
                    cleaned[union_key] == expected,
                    "{union_key} {strategy:?}: delivery is {}",
                    cleaned[union_key][1]["properties"]["delivery"]
                );
            }
        }
    }

    /// Chained definitions: definition `i` wraps the reference to definition
    /// `i + 1` in `wrappers[i]` nested object schemas (two JSON levels each).
    fn nested_ref_chain(wrappers: &[usize]) -> Value {
        let links = wrappers.len();
        let mut defs = Map::new();
        for (i, &count) in wrappers.iter().enumerate() {
            let mut schema = json!({
                "$ref": format!("#/$defs/D{}", i + 1),
                "description": format!("link {}", i + 1),
            });
            for _ in 0..count {
                schema = json!({"type": "object", "properties": {"next": schema}});
            }
            defs.insert(format!("D{i}"), schema);
        }
        defs.insert(format!("D{links}"), json!({"type": "string"}));
        json!({
            "type": "object",
            "properties": {"next": {"$ref": "#/$defs/D0", "description": "link 0"}},
            "$defs": defs,
        })
    }

    fn json_depth(value: &Value) -> usize {
        match value {
            Value::Array(items) => 1 + items.iter().map(json_depth).max().unwrap_or(0),
            Value::Object(entries) => 1 + entries.values().map(json_depth).max().unwrap_or(0),
            _ => 0,
        }
    }

    fn json_string_bytes(value: &Value) -> usize {
        match value {
            Value::String(text) => text.len(),
            Value::Array(items) => items.iter().map(json_string_bytes).sum(),
            Value::Object(entries) => entries
                .iter()
                .map(|(key, child)| key.len() + json_string_bytes(child))
                .sum(),
            _ => 0,
        }
    }

    /// Follow `properties.next` from the root; return how many references
    /// were expanded and the schema the walk stopped at.
    fn follow_chain(cleaned: &Value) -> (usize, &Value) {
        let mut node = &cleaned["properties"]["next"];
        let mut expanded = 0;
        while node["type"] == "object" {
            expanded += 1;
            node = &node["properties"]["next"];
        }
        (expanded, node)
    }

    #[test]
    fn ref_chain_within_the_expansion_depth_is_fully_inlined() {
        // 30 links, 60 levels of schema: deeper than any schema measured.
        let cleaned =
            SchemaCleanr::clean(nested_ref_chain(&[1; 30]), CleaningStrategy::Conservative);
        let (expanded, end) = follow_chain(&cleaned);
        assert_eq!(expanded, 30);
        assert_eq!(*end, json!({"type": "string", "description": "link 30"}));
    }

    #[test]
    fn ref_past_the_expansion_depth_becomes_the_unresolved_ref_schema() {
        for strategy in ALL_STRATEGIES {
            let cleaned = SchemaCleanr::clean(nested_ref_chain(&[1; 100]), strategy);
            let (expanded, end) = follow_chain(&cleaned);
            assert!(
                (30..MAX_REF_EXPANSION_DEPTH).contains(&expanded),
                "{strategy:?}: {expanded} links expanded"
            );
            assert_eq!(*end, json!({"description": format!("link {expanded}")}));
        }
    }

    #[test]
    fn deepest_expandable_ref_chain_cleans_on_a_small_stack() {
        // Each definition after the first nests the reference to the next as
        // deep as serde_json lets a parsed document go; varying the first one
        // puts a reference at every depth up to the bound. Unbounded, these
        // 40 links recurse about 2,500 schema levels, which overflows any
        // thread stack below several MiB. Half the 2 MiB default for spawned
        // threads must be enough.
        let chains: Vec<Value> = (0..=62)
            .map(|first| {
                let mut wrappers = vec![62; 40];
                wrappers[0] = first;
                let text = nested_ref_chain(&wrappers).to_string();
                serde_json::from_str(&text).expect("within serde_json's depth limit")
            })
            .collect();
        let depths = std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(move || {
                chains
                    .into_iter()
                    .map(|schema| {
                        let cleaned = SchemaCleanr::clean(schema, CleaningStrategy::Conservative);
                        assert!(!cleaned.to_string().is_empty());
                        json_depth(&cleaned)
                    })
                    .collect::<Vec<_>>()
            })
            .expect("spawn")
            .join()
            .expect("cleaning finished on a 1 MiB stack");
        let deepest = depths.into_iter().max().unwrap_or_default();
        assert!(
            deepest <= 2 * (MAX_REF_EXPANSION_DEPTH + 64),
            "cleaned schema is {deepest} levels deep"
        );
    }

    #[test]
    fn ref_inlining_is_bounded_by_the_byte_budget() {
        // One definition carrying half the byte budget in a description; the
        // node budget alone would copy it for every reference.
        let schema = json!({
            "type": "object",
            "properties": {
                "a": {"$ref": "#/$defs/Doc"},
                "b": {"$ref": "#/$defs/Doc", "title": "kept"},
                "c": {"$ref": "#/$defs/Doc"},
                "d": {"$ref": "#/$defs/Doc"},
            },
            "$defs": {"Doc": {"type": "string", "description": "x".repeat(MAX_REF_INLINE_BYTES / 2)}},
        });
        let input_bytes = json_string_bytes(&schema);

        for strategy in ALL_STRATEGIES {
            let cleaned = SchemaCleanr::clean(schema.clone(), strategy);
            let output_bytes = json_string_bytes(&cleaned);
            assert!(
                output_bytes <= input_bytes + MAX_REF_INLINE_BYTES,
                "{strategy:?}: {input_bytes} input string bytes cleaned to {output_bytes}"
            );
            assert_eq!(cleaned["properties"]["a"]["type"], "string", "{strategy:?}");
            assert_eq!(
                cleaned["properties"]["b"],
                json!({"title": "kept"}),
                "{strategy:?}"
            );
            assert_eq!(cleaned["properties"]["c"], json!({}), "{strategy:?}");
            assert_eq!(cleaned["properties"]["d"], json!({}), "{strategy:?}");
        }
    }

    #[test]
    fn test_validate_schema() {
        let valid = json!({
            "type": "object",
            "properties": {
                "name": { "type": "string" }
            }
        });

        assert!(SchemaCleanr::validate(&valid).is_ok());

        let invalid = json!({
            "properties": {
                "name": { "type": "string" }
            }
        });

        assert!(SchemaCleanr::validate(&invalid).is_err());
    }

    #[test]
    fn test_strategy_differences() {
        let schema = json!({
            "type": "string",
            "minLength": 1,
            "description": "A string field"
        });

        // Gemini: Most restrictive (removes minLength)
        let gemini = SchemaCleanr::clean_for_gemini(schema.clone());
        assert!(gemini.get("minLength").is_none());
        assert_eq!(gemini["type"], "string");
        assert_eq!(gemini["description"], "A string field");

        // OpenAI: Most permissive (keeps minLength)
        let openai = SchemaCleanr::clean_for_openai(schema.clone());
        assert_eq!(openai["minLength"], 1); // OpenAI allows validation keywords
        assert_eq!(openai["type"], "string");
    }

    #[test]
    fn test_nested_properties() {
        let schema = json!({
            "type": "object",
            "properties": {
                "user": {
                    "type": "object",
                    "properties": {
                        "name": {
                            "type": "string",
                            "minLength": 1
                        }
                    },
                    "additionalProperties": false
                }
            }
        });

        let cleaned = SchemaCleanr::clean_for_gemini(schema);

        assert!(
            cleaned["properties"]["user"]["properties"]["name"]
                .get("minLength")
                .is_none()
        );
        assert!(
            cleaned["properties"]["user"]
                .get("additionalProperties")
                .is_none()
        );
    }

    #[test]
    fn test_type_array_null_removal() {
        let schema = json!({
            "type": ["string", "null"]
        });

        let cleaned = SchemaCleanr::clean_for_gemini(schema);

        // Should simplify to just "string"
        assert_eq!(cleaned["type"], "string");
    }

    #[test]
    fn test_type_array_only_null_preserved() {
        let schema = json!({
            "type": ["null"]
        });

        let cleaned = SchemaCleanr::clean_for_gemini(schema);

        assert_eq!(cleaned["type"], "null");
    }

    #[test]
    fn test_ref_with_json_pointer_escape() {
        let schema = json!({
            "$ref": "#/$defs/Foo~1Bar",
            "$defs": {
                "Foo/Bar": {
                    "type": "string"
                }
            }
        });

        let cleaned = SchemaCleanr::clean_for_gemini(schema);

        assert_eq!(cleaned["type"], "string");
    }

    #[test]
    fn test_composition_sibling_preserves_type_when_non_simplifiable_union_exists() {
        let schema = json!({
            "type": "object",
            "oneOf": [
                {
                    "type": "object",
                    "properties": {
                        "a": { "type": "string" }
                    }
                },
                {
                    "type": "object",
                    "properties": {
                        "b": { "type": "number" }
                    }
                }
            ]
        });

        let cleaned = SchemaCleanr::clean_for_gemini(schema);

        assert_eq!(cleaned["type"], "object");
        assert!(cleaned.get("oneOf").is_some());
    }

    fn composition_sibling_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "mode": {"type": "string", "enum": ["direct", "keyed", "named"], "description": "Connection mode"},
                "target": {"anyOf": [{"type": "string"}, {"type": "null"}], "default": null},
                "target_alias": {"anyOf": [{"type": "string"}, {"type": "null"}], "default": null},
                "key_path": {"anyOf": [{"type": "string"}, {"type": "null"}], "default": null},
                "port": {"anyOf": [{"type": "integer", "minimum": 1, "maximum": 65535}, {"type": "null"}], "default": null}
            },
            "required": ["mode"],
            "allOf": [
                {"if": {"properties": {"mode": {"const": "named"}}, "required": ["mode"]}, "then": {"required": ["target_alias"]}},
                {"if": {"properties": {"mode": {"const": "keyed"}}, "required": ["mode"]}, "then": {"required": ["key_path"]}}
            ],
            "anyOf": [
                {"properties": {"target_alias": {"type": "string", "minLength": 1}}, "required": ["target_alias"]},
                {"properties": {"target": {"type": "string", "minLength": 1}}, "required": ["target"]}
            ]
        })
    }

    fn expected_composition_sibling_schema(strategy: CleaningStrategy) -> Value {
        let mut expected = composition_sibling_schema();
        for property in ["target", "target_alias", "key_path"] {
            expected["properties"][property] = json!({"type": "string", "default": null});
        }
        expected["properties"]["port"] = if strategy == CleaningStrategy::Gemini {
            json!({"type": "integer", "default": null})
        } else {
            json!({"type": "integer", "minimum": 1, "maximum": 65535, "default": null})
        };
        if strategy == CleaningStrategy::Gemini {
            expected
                .as_object_mut()
                .expect("schema object")
                .remove("allOf");
            expected["anyOf"][0]["properties"]["target_alias"] = json!({"type": "string"});
            expected["anyOf"][1]["properties"]["target"] = json!({"type": "string"});
        } else {
            for (index, mode) in ["named", "keyed"].into_iter().enumerate() {
                expected["allOf"][index]["if"]["properties"]["mode"] = json!({"enum": [mode]});
            }
        }
        expected
    }

    #[test]
    fn test_composition_sibling_any_of_property_branches() {
        let schema = json!({
            "type": "object",
            "properties": {"a": {"type": "string"}, "b": {"type": "string"}},
            "anyOf": [
                {"properties": {"a": {"type": "string", "minLength": 1}}, "required": ["a"]},
                {"properties": {"b": {"type": "string", "minLength": 1}}, "required": ["b"]}
            ]
        });
        for strategy in [CleaningStrategy::Anthropic, CleaningStrategy::OpenAI] {
            assert_eq!(SchemaCleanr::clean(schema.clone(), strategy), schema);
        }
    }

    #[test]
    fn test_composition_sibling_one_of_property_branches() {
        let schema = json!({
            "type": "object",
            "properties": {"a": {"type": "string"}, "b": {"type": "string"}},
            "oneOf": [
                {"properties": {"a": {"type": "string", "minLength": 1}}, "required": ["a"]},
                {"properties": {"b": {"type": "string", "minLength": 1}}, "required": ["b"]}
            ]
        });
        assert_eq!(SchemaCleanr::clean_for_anthropic(schema.clone()), schema);
    }

    #[test]
    fn test_composition_sibling_root_constraints_across_strategies() {
        for strategy in ALL_STRATEGIES {
            assert_eq!(
                SchemaCleanr::clean(composition_sibling_schema(), strategy),
                expected_composition_sibling_schema(strategy),
                "{strategy:?}"
            );
        }
    }

    #[test]
    fn test_composition_sibling_nested_type() {
        let schema = json!({
            "type": "object",
            "properties": {"contact": {"type": "string", "oneOf": [{"format": "email"}, {"format": "uri"}]}}
        });
        assert_eq!(SchemaCleanr::clean_for_anthropic(schema.clone()), schema);
    }

    #[test]
    fn test_composition_sibling_min_length_prevents_lossy_simplification() {
        let schema = json!({"minLength": 1, "anyOf": [{"type": "string"}, {"type": "null"}], "description": "d"});
        assert_eq!(SchemaCleanr::clean_for_anthropic(schema.clone()), schema);
    }

    #[test]
    fn test_composition_sibling_both_unions_are_preserved() {
        let schema = json!({
            "anyOf": [{"const": "a", "type": "string"}, {"const": "b", "type": "string"}],
            "oneOf": [{"const": "a", "type": "string"}, {"const": "c", "type": "string"}]
        });
        assert_eq!(
            SchemaCleanr::clean_for_anthropic(schema),
            json!({
                "anyOf": [{"enum": ["a"], "type": "string"}, {"enum": ["b"], "type": "string"}],
                "oneOf": [{"enum": ["a"], "type": "string"}, {"enum": ["c"], "type": "string"}]
            })
        );
    }

    #[test]
    fn test_composition_sibling_all_of_prevents_lossy_simplification() {
        let schema = json!({
            "allOf": [{"required": ["id"]}],
            "anyOf": [{"type": "object", "properties": {"id": {"type": "string"}}}, {"type": "null"}]
        });
        assert_eq!(SchemaCleanr::clean_for_anthropic(schema.clone()), schema);
    }

    #[test]
    fn test_composition_sibling_properties_and_untyped_branch_are_preserved() {
        let schema = json!({
            "type": "object", "properties": {"a": {"type": "string"}},
            "anyOf": [{"required": ["a"]}, {"type": "null"}]
        });
        assert_eq!(SchemaCleanr::clean_for_anthropic(schema.clone()), schema);
    }

    #[test]
    fn test_composition_sibling_max_length_prevents_lossy_simplification() {
        let schema = json!({"anyOf": [{"type": "string"}, {"type": "null"}], "maxLength": 5});
        assert_eq!(SchemaCleanr::clean_for_anthropic(schema.clone()), schema);
    }

    #[test]
    fn test_composition_sibling_type_with_resolved_branches() {
        let schema = json!({
            "type": "object", "oneOf": [{"$ref": "#/$defs/A"}, {"$ref": "#/$defs/B"}],
            "$defs": {
                "A": {"type": "object", "properties": {"a": {"type": "string"}}},
                "B": {"type": "object", "properties": {"b": {"type": "integer"}}}
            }
        });
        assert_eq!(
            SchemaCleanr::clean_for_anthropic(schema),
            json!({
                "type": "object", "oneOf": [
                    {"type": "object", "properties": {"a": {"type": "string"}}},
                    {"type": "object", "properties": {"b": {"type": "integer"}}}
                ]
            })
        );
    }

    #[test]
    fn test_composition_sibling_safe_simplification_controls() {
        let cases = [
            (
                json!({"anyOf": [{"type": "string"}, {"type": "null"}], "description": "d", "title": "t", "default": null}),
                json!({"type": "string", "description": "d", "title": "t", "default": null}),
            ),
            (
                json!({"anyOf": [{"type": "string"}, {"type": "null"}], "default": null, "title": "T", "examples": ["x"]}),
                json!({"type": "string", "default": null, "title": "T"}),
            ),
            (
                json!({"type": "string", "anyOf": [{"const": "a", "type": "string"}, {"const": "b", "type": "string"}], "description": "d"}),
                json!({"type": "string", "enum": ["a", "b"], "description": "d"}),
            ),
            (
                json!({"type": "object", "anyOf": [{"type": "object", "properties": {"a": {"type": "string"}}}, {"type": "null"}]}),
                json!({"type": "object", "properties": {"a": {"type": "string"}}}),
            ),
            (
                json!({"anyOf": [{"$ref": "#/$defs/Item"}, {"type": "null"}], "$defs": {"Item": {"type": "object", "properties": {"id": {"type": "string"}}}}}),
                json!({"type": "object", "properties": {"id": {"type": "string"}}}),
            ),
        ];
        for strategy in ALL_STRATEGIES {
            for (input, expected) in &cases {
                assert_eq!(
                    SchemaCleanr::clean(input.clone(), strategy),
                    *expected,
                    "{strategy:?}: {input}"
                );
            }
        }
        assert_eq!(
            SchemaCleanr::clean_for_gemini(json!({
                "anyOf": [{"type": "string"}, {"type": "null"}], "maxLength": 5
            })),
            json!({"type": "string"})
        );
    }

    #[test]
    fn test_composition_sibling_untyped_union_stays_untyped() {
        let schema = json!({
            "properties": {"a": {"type": "string"}, "b": {"type": "string"}},
            "anyOf": [{"required": ["a"]}, {"required": ["b"]}]
        });
        assert_eq!(SchemaCleanr::clean_for_anthropic(schema.clone()), schema);
    }

    #[test]
    fn test_composition_sibling_non_redundant_type_prevents_simplification() {
        let schemas = [
            json!({"type": "integer", "anyOf": [{"type": "string"}, {"type": "null"}]}),
            json!({"type": "object", "anyOf": [{"required": ["a"]}, {"type": "null"}]}),
        ];
        for strategy in ALL_STRATEGIES {
            for schema in &schemas {
                assert_eq!(SchemaCleanr::clean(schema.clone(), strategy), *schema);
            }
        }
    }

    #[test]
    fn test_composition_sibling_cache_reuses_corrected_schema() {
        let schema = Arc::new(composition_sibling_schema());
        let cache = SchemaCleanCache::default();
        let first = cache.clean_shared(&schema, CleaningStrategy::Anthropic);
        let second = cache.clean_shared(&schema, CleaningStrategy::Anthropic);
        assert!(Arc::ptr_eq(&first, &second));
        assert!(!Arc::ptr_eq(&first, &schema));
        assert_eq!(
            *first,
            expected_composition_sibling_schema(CleaningStrategy::Anthropic)
        );
        assert_eq!(
            *first,
            SchemaCleanr::clean((*schema).clone(), CleaningStrategy::Anthropic)
        );
    }

    #[test]
    fn test_composition_sibling_cache_isolates_strategies() {
        let schema = Arc::new(composition_sibling_schema());
        let cache = SchemaCleanCache::default();
        let anthropic = cache.clean_shared(&schema, CleaningStrategy::Anthropic);
        let gemini = cache.clean_shared(&schema, CleaningStrategy::Gemini);
        assert!(!Arc::ptr_eq(&anthropic, &gemini));
        assert!(Arc::ptr_eq(
            &gemini,
            &cache.clean_shared(&schema, CleaningStrategy::Gemini)
        ));
        assert_eq!(
            *anthropic,
            expected_composition_sibling_schema(CleaningStrategy::Anthropic)
        );
        assert_eq!(
            *gemini,
            expected_composition_sibling_schema(CleaningStrategy::Gemini)
        );
        assert_eq!(*schema, composition_sibling_schema());
    }

    #[test]
    fn test_clean_for_gemini_strips_conditional_keywords() {
        let schema = json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["get", "set"] },
                "value": { "type": "string" },
                "nested": {
                    "type": "object",
                    "properties": {
                        "mode": { "type": "string" }
                    },
                    "if": { "properties": { "mode": { "enum": ["a"] } } },
                    "then": { "required": ["mode"] },
                    "else": { "required": [] }
                }
            },
            "required": ["action"],
            "if": {
                "required": ["action"],
                "properties": { "action": { "enum": ["set"] } }
            },
            "then": { "required": ["value"] },
            "else": { "required": [] }
        });

        assert!(SchemaCleanr::needs_cleaning(
            &schema,
            CleaningStrategy::Gemini
        ));

        let gemini = SchemaCleanr::clean_for_gemini(schema.clone());
        assert_eq!(gemini["type"], "object");
        assert_eq!(gemini["required"], json!(["action"]));
        assert!(gemini.get("properties").is_some());
        for keyword in ["if", "then", "else"] {
            assert!(
                gemini.get(keyword).is_none(),
                "root {keyword} must be stripped"
            );
            assert!(
                gemini["properties"]["nested"].get(keyword).is_none(),
                "nested {keyword} must be stripped"
            );
        }
        assert!(
            !SchemaCleanr::needs_cleaning(&gemini, CleaningStrategy::Gemini),
            "cleaned Gemini schema must not need further cleaning"
        );

        for other in [
            SchemaCleanr::clean_for_openai(schema.clone()),
            SchemaCleanr::clean_for_anthropic(schema.clone()),
            SchemaCleanr::clean(schema, CleaningStrategy::Conservative),
        ] {
            for keyword in ["if", "then", "else"] {
                assert!(
                    other.get(keyword).is_some(),
                    "root {keyword} must be preserved"
                );
                assert!(
                    other["properties"]["nested"].get(keyword).is_some(),
                    "nested {keyword} must be preserved"
                );
            }
        }
    }

    #[test]
    fn test_clean_for_gemini_strips_dependent_keywords_and_preserves_property_names() {
        let schema = json!({
            "type": "object",
            "properties": {
                "if": { "type": "string" },
                "then": { "type": "string" },
                "else": { "type": "string" },
                "dependentRequired": { "type": "boolean" },
                "dependentSchemas": { "type": "boolean" },
                "dependencies": { "type": "boolean" },
                "a": { "type": "string" },
                "b": { "type": "string" }
            },
            "dependentRequired": { "a": ["b"] },
            "dependentSchemas": { "a": { "required": ["b"] } },
            "dependencies": { "a": ["b"] }
        });

        assert!(SchemaCleanr::needs_cleaning(
            &schema,
            CleaningStrategy::Gemini
        ));
        let gemini = SchemaCleanr::clean_for_gemini(schema.clone());
        for keyword in [
            "if",
            "then",
            "else",
            "dependentRequired",
            "dependentSchemas",
            "dependencies",
        ] {
            assert!(
                gemini["properties"].get(keyword).is_some(),
                "property literally named {keyword} must be preserved"
            );
        }
        for keyword in ["dependentRequired", "dependentSchemas", "dependencies"] {
            assert!(
                gemini.get(keyword).is_none(),
                "root {keyword} must be stripped for Gemini"
            );
        }
        assert!(!SchemaCleanr::needs_cleaning(
            &gemini,
            CleaningStrategy::Gemini
        ));

        for strategy in [
            CleaningStrategy::OpenAI,
            CleaningStrategy::Anthropic,
            CleaningStrategy::Conservative,
        ] {
            let cleaned = SchemaCleanr::clean(schema.clone(), strategy);
            for keyword in ["dependentRequired", "dependentSchemas", "dependencies"] {
                assert!(
                    cleaned.get(keyword).is_some(),
                    "{keyword} must be preserved for {strategy:?}"
                );
            }
        }
    }

    #[test]
    fn test_clean_for_gemini_prunes_empty_combinators_and_nested_conditionals() {
        let schema = json!({
            "type": "object",
            "properties": {
                "items_list": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": { "k": { "type": "string" } },
                        "if": { "required": ["k"] },
                        "then": { "required": ["k"] },
                        "else": { "required": [] }
                    }
                },
                "mixed_all_of": {
                    "type": "object",
                    "allOf": [
                        { "if": { "required": ["a"] }, "then": { "required": ["b"] } },
                        { "allOf": [{ "if": { "required": ["c"] } }] },
                        { "required": ["a"] }
                    ]
                },
                "only_empty_any_of": {
                    "anyOf": [
                        { "if": { "required": ["a"] }, "then": { "required": ["b"] } },
                        { "dependencies": { "a": ["b"] } }
                    ]
                },
                "widening_any_of": {
                    "anyOf": [
                        { "type": "string" },
                        { "if": { "required": ["a"] }, "then": { "required": ["b"] } }
                    ]
                },
                "widening_typed_any_of": {
                    "type": "string",
                    "anyOf": [
                        { "enum": ["auto"] },
                        { "minLength": 5 }
                    ]
                },
                "literal_empty_any_of": {
                    "anyOf": [
                        { "type": "string" },
                        {}
                    ]
                },
                "widening_one_of_with_sibling": {
                    "type": "object",
                    "properties": { "x": { "type": "string" } },
                    "oneOf": [
                        { "required": ["x"] },
                        { "maxProperties": 0 }
                    ]
                },
                "nullable_with_vacuous_all_of": {
                    "anyOf": [
                        { "type": "string" },
                        { "type": "null" }
                    ],
                    "allOf": [
                        { "if": { "required": ["a"] }, "then": { "required": ["b"] } }
                    ]
                },
                "nullable_with_vacuous_sibling_union": {
                    "anyOf": [
                        { "if": { "required": ["a"] }, "then": { "required": ["b"] } },
                        { "required": ["a"] }
                    ],
                    "oneOf": [
                        { "type": "string" },
                        { "type": "null" }
                    ]
                }
            }
        });

        let gemini = SchemaCleanr::clean_for_gemini(schema);
        let item = &gemini["properties"]["items_list"]["items"];
        for keyword in ["if", "then", "else"] {
            assert!(item.get(keyword).is_none());
        }
        assert_eq!(
            gemini["properties"]["mixed_all_of"]["allOf"],
            json!([{ "required": ["a"] }])
        );
        assert_eq!(gemini["properties"]["only_empty_any_of"], json!({}));
        assert_eq!(
            gemini["properties"]["widening_any_of"],
            json!({ "type": "string" })
        );
        assert_eq!(
            gemini["properties"]["widening_typed_any_of"],
            json!({ "type": "string" })
        );
        assert_eq!(gemini["properties"]["literal_empty_any_of"], json!({}));
        assert_eq!(
            gemini["properties"]["widening_one_of_with_sibling"],
            json!({
                "type": "object",
                "properties": { "x": { "type": "string" } }
            })
        );
        assert_eq!(
            gemini["properties"]["nullable_with_vacuous_all_of"],
            json!({ "type": "string" })
        );
        assert_eq!(
            gemini["properties"]["nullable_with_vacuous_sibling_union"],
            json!({ "type": "string" })
        );
        assert_eq!(
            SchemaCleanr::clean_for_gemini(gemini.clone()),
            gemini,
            "single-pass Gemini cleaning must be idempotent"
        );

        assert!(SchemaCleanr::needs_cleaning(
            &json!({ "allOf": [] }),
            CleaningStrategy::Gemini
        ));
        assert!(SchemaCleanr::needs_cleaning(
            &json!({ "allOf": [{}] }),
            CleaningStrategy::Gemini
        ));
        assert_eq!(
            SchemaCleanr::clean_for_gemini(json!({ "allOf": [] })),
            json!({})
        );
        assert_eq!(
            SchemaCleanr::clean_for_gemini(json!({ "allOf": [{}] })),
            json!({})
        );
    }

    fn data_valued_keyword_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "a": { "type": "object", "default": { "if": "x", "then": "y" } },
                "b": { "enum": [{ "else": 1 }] },
                "c": { "type": "object", "examples": [{ "dependencies": {} }] },
                "d": { "type": "object", "example": { "if": true, "type": ["null"] } }
            }
        })
    }

    #[test]
    fn test_data_valued_keywords_are_not_cleaned_as_schemas() {
        let schema = data_valued_keyword_schema();
        for strategy in ALL_STRATEGIES {
            let mut expected = schema.clone();
            let mut expected_const = json!({ "enum": [{ "dependencies": {} }] });
            if strategy == CleaningStrategy::Gemini {
                // Gemini moves non-string literals into descriptions. Their
                // keyword-shaped data must survive the conversion intact.
                expected["properties"]["b"] =
                    json!({ "description": r#"Allowed values: {"else":1}"# });
                expected_const = json!({ "description": r#"Allowed values: {"dependencies":{}}"# });
                // `examples` is itself unsupported by this strategy.
                expected["properties"]["c"] = json!({ "type": "object" });
            }
            assert_eq!(
                SchemaCleanr::clean(schema.clone(), strategy),
                expected,
                "{strategy:?}"
            );
            assert_eq!(
                SchemaCleanr::clean(json!({ "const": { "dependencies": {} } }), strategy),
                expected_const,
                "{strategy:?}"
            );
        }
    }

    #[test]
    fn test_clean_for_gemini_keeps_typed_union_branches() {
        let cases = [
            (
                json!({"anyOf": [{"type": "string", "enum": ["auto"]}, {"multipleOf": 5}]}),
                json!({"type": "string", "enum": ["auto"]}),
            ),
            (
                json!({"oneOf": [{"type": "integer"}, {"type": "string"}, {"maxProperties": 0}]}),
                json!({"oneOf": [{"type": "integer"}, {"type": "string"}]}),
            ),
            (
                json!({"anyOf": [{"type": "string"}, {"type": "null"}, {"uniqueItems": true}]}),
                json!({"type": "string"}),
            ),
            (
                json!({
                    "anyOf": [{"type": "integer"}, {"$ref": "#/$defs/Loop"}],
                    "$defs": {"Loop": {"$ref": "#/$defs/Loop"}}
                }),
                json!({"type": "integer"}),
            ),
            (
                json!({"title": "t", "properties": {}, "anyOf": [{"type": "integer"}, {"minimum": 0}]}),
                json!({"title": "t", "properties": {}, "anyOf": [{"type": "integer"}]}),
            ),
            (json!({"oneOf": [{"type": "string"}, {}]}), json!({})),
        ];
        for (input, expected) in cases {
            assert_eq!(
                SchemaCleanr::clean_for_gemini(input.clone()),
                expected,
                "{input}"
            );
        }
    }

    #[test]
    fn test_clean_for_gemini_drops_nullable_union_with_collapsed_branch() {
        let cases = [
            json!({
                "anyOf": [{"$ref": "#/$defs/Loop"}, {"type": "null"}],
                "$defs": {"Loop": {"$ref": "#/$defs/Loop"}}
            }),
            json!({"anyOf": [
                {"if": {"required": ["a"]}, "then": {"required": ["b"]}},
                {"type": "null"}
            ]}),
            json!({"oneOf": [{"maxProperties": 0}, {"type": ["null"]}]}),
        ];
        for input in cases {
            let cleaned = SchemaCleanr::clean_for_gemini(input.clone());
            assert_eq!(cleaned, json!({}), "{input}");
            assert!(
                !SchemaCleanr::needs_cleaning(&cleaned, CleaningStrategy::Gemini),
                "{input}"
            );
            assert_eq!(
                SchemaCleanr::clean_for_gemini(cleaned.clone()),
                cleaned,
                "{input}"
            );
        }
    }

    #[test]
    fn test_clean_for_gemini_simplifies_union_beside_conditional_keywords_in_one_pass() {
        let siblings = [
            ("if", json!({"required": ["a"]})),
            ("then", json!({"required": ["b"]})),
            ("else", json!({"required": ["c"]})),
            ("dependentRequired", json!({"a": ["b"]})),
            ("dependentSchemas", json!({"a": {"required": ["b"]}})),
            ("dependencies", json!({"a": ["b"]})),
        ];
        for union_key in ["anyOf", "oneOf"] {
            for (keyword, value) in &siblings {
                let mut input = json!({});
                input[union_key] = json!([{"type": "string"}, {"type": "null"}]);
                input[*keyword] = value.clone();

                let cleaned = SchemaCleanr::clean_for_gemini(input.clone());
                assert_eq!(cleaned, json!({"type": "string"}), "{input}");
                assert_eq!(
                    SchemaCleanr::clean_for_gemini(cleaned.clone()),
                    cleaned,
                    "{input}"
                );
            }
        }
    }

    #[test]
    fn test_needs_cleaning_contract_and_idempotence_across_union_and_data_shapes() {
        let schemas = [
            data_valued_keyword_schema(),
            json!({"const": {"dependencies": {}}}),
            json!({"type": "object", "default": {"$ref": "x", "const": 1}}),
            json!({"properties": {"default": {"type": "string", "minLength": 1}}}),
            json!({"allOf": []}),
            json!({"allOf": [{}]}),
            json!({"allOf": [{"required": ["a"]}]}),
            json!({"allOf": [{"multipleOf": 2}]}),
            json!({"anyOf": [{"type": "string"}, {}]}),
            json!({"anyOf": [{"type": "integer"}, {"minimum": 0}]}),
            json!({"oneOf": [{"required": ["a"]}, {"maxProperties": 0}]}),
            json!({"anyOf": [{"type": "string"}, {"type": "null"}], "allOf": [{"if": {}}]}),
        ];
        for strategy in ALL_STRATEGIES {
            for schema in &schemas {
                let cleaned = SchemaCleanr::clean(schema.clone(), strategy);
                if !SchemaCleanr::needs_cleaning(schema, strategy) {
                    assert_eq!(cleaned, *schema, "{strategy:?}: {schema}");
                }
                assert_eq!(
                    SchemaCleanr::clean(cleaned.clone(), strategy),
                    cleaned,
                    "{strategy:?}: {schema}"
                );
            }
        }
    }

    #[test]
    fn test_clean_nested_unknown_schema_keyword() {
        let schema = json!({
            "not": {
                "$ref": "#/$defs/Age"
            },
            "$defs": {
                "Age": {
                    "type": "integer",
                    "minimum": 0
                }
            }
        });

        let cleaned = SchemaCleanr::clean_for_gemini(schema);

        assert_eq!(cleaned["not"]["type"], "integer");
        assert!(cleaned["not"].get("minimum").is_none());
    }
}
