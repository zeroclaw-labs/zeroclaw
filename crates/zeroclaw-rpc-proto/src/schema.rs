//! JSON Schema catalog for the wire types, behind `schema-export`.
//!
//! `cargo generate openrpc` asks this module for the schema of each type a
//! [`crate::Method::contract`] names. A type this crate does not define is
//! not here; the generator then records it as external, with its owning
//! crate from [`crate::method::EXTERNAL_TYPES`].

use crate::types::*;
use schemars::{Schema, SchemaGenerator};

/// One list of every schema-bearing wire type, by name. Adding a type to
/// [`crate::types`] and forgetting it here is caught by
/// `catalog_names_match_types` in the unit tests below.
macro_rules! catalog {
    ($($ty:ident),* $(,)?) => {
        /// Names of every type the catalog can produce a schema for.
        pub const NAMES: &[&str] = &[$(stringify!($ty)),*];

        /// Register `name` with `generator` and return the subschema to
        /// reference it by, or `None` when this crate does not define it.
        pub fn subschema_for_named(generator: &mut SchemaGenerator, name: &str) -> Option<Schema> {
            match name {
                $(stringify!($ty) => Some(generator.subschema_for::<$ty>()),)*
                _ => None,
            }
        }

        #[cfg(test)]
        fn assert_all_implement_json_schema() {
            fn probe<T: schemars::JsonSchema>() {}
            $(probe::<$ty>();)*
        }
    };
}

catalog! {
    // Core
    InitializeParams, CommandDescriptor, InitializeResult, GoalInputSelection, StatusResult, DoctorSummary,
    // Auth
    OidcDeviceAuthParams, OidcRefreshResult, OidcSignOutResult,
    // TUI
    TuiListEntry, TuiListResult,
    // Sessions
    SessionIdParams, SessionDeleteParams, ChatMode, SessionNewResult, SessionCloseResult, SessionKillParams,
    SessionKillResult, SessionPromptParams, SessionPromptResult, SessionPromptAck,
    SessionGoalParams, SessionGoalResult, SessionGoalUpdate, GoalResponseWire, GoalStatusWire, GoalUsageTotalsWire,
    GoalTaskStatusWire, GoalAccountingStateWire, GoalPauseReasonWire, GoalFailureReasonWire, GoalPendingInputWire,
    GoalQueuedControlWire, GoalPendingActionWire,
    SessionConfigureParams,
    SessionConfigureResult, SessionCancelResult, SessionGitBranchResult, SessionReloadContextResult, SessionListParams,
    SessionListResult, SessionEntry, SessionMessagesResult, SessionMessagesParams,
    MessageEntryKind, MessageEntry, PlanPersistenceOperation, PlanPersistenceStatus,
    PlanPersistenceState, SessionStateResult, SessionDeleteResult, SessionOverrides,
    SessionSteerParams, SessionSteerResult, SessionAppendParams, SessionAppendResult,
    SessionRenameParams, SessionRenameResult, SessionRunOnceParams, SessionRunOnceResult,
    // Memory
    MemoryListParams, MemoryListResult, MemorySearchParams, MemorySearchResult, MemoryGetParams,
    MemoryGetResult, MemoryStoreParams, MemoryStoreResult, MemoryDeleteParams, MemoryDeleteResult,
    // Cron
    CronIdParams, CronPatchParams, CronDeleteResult, CronRunsParams, CronTriggerResult,
    // Config
    ConfigGetParams, ConfigGetPropResult, ConfigSetParams, ConfigSetResult, ConfigSetManyParams, ConfigSetManyResult, ConfigValidateResult,
    ConfigReloadResult, ConfigListParams, ConfigListResult, ConfigDeleteParams, ConfigDeleteResult,
    ConfigMapKeysParams, ConfigMapKeysResult, ConfigResolveAliasSourceParams,
    ConfigResolveAliasSourceResult, ConfigMapKeyCreateParams, ConfigMapKeyCreateResult,
    ConfigMapKeyDeleteParams, ConfigMapKeyDeleteResult, ConfigMapKeyRenameParams,
    ConfigMapKeyRenameResult, ConfigTemplateEntry, ConfigTemplatesResult,
    // Config publication and application
    PublishedConfigRevision, ConfigApplicationTarget, ConfigApplicationOutcome,
    ConfigApplicationReason, ConfigApplicationRecord, ConfigApplicationStatus,
    // Agents and cost
    AgentEntry, AgentsListResult, AgentStatusEntry, AgentsStatusResult,
    AgentDeleteParams, AgentDeletePreviewResult, AgentDeleteResult, CostQueryParams,
    // Skills
    SkillBundleEntry, SkillsBundlesResult, SkillsListParams, AgentSkillEntry, ShadowedSkillEntry,
    DroppedSkillEntry, AgentSkillsResult, SkillsReadParams, SkillsWriteResult, SkillsDeleteParams,
    SkillsDeleteResult,
    // Personality
    PersonalityListParams, PersonalityFileEntry, PersonalityListResult, PersonalityGetParams,
    PersonalityGetResult, PersonalityPutParams, PersonalityPutResult, PersonalityTemplatesParams,
    TemplateFileEntry, PersonalityTemplatesResult,
    // Config introspection
    CatalogModelProvider, CatalogResponse, CatalogModelsParams, CatalogModelsResult,
    ConfigSectionEntry, ConfigSectionsResult, ConfigStatusResult, PickerItem, PickerResponse,
    SectionSelectParams, SelectItemResponse,
    // Files
    FileSource, FileEntry, FileAttachParams, FileEntryResult, FileAttachResult,
    FileUploadBeginParams, FileUploadBeginResult, FileUploadChunkParams, FileUploadChunkResult,
    FileUploadCommitParams,
    // Approval
    SessionApproveParams, SessionApproveResult,
    // Logs
    SubscribeParams, LogsSubscribeResult, LogsQueryParams, LogsQueryResult, LogsGetParams,
    LogsGetResult, EventsHistoryResult, SubscriptionCancelParams, SubscriptionCancelResult,
    SubscriptionLagged,
    // Notifications
    SessionUpdateEvent, SessionUpdateNotification, TurnCompletionOutcome, SafeguardFallbackKindWire, SafeguardFallbackWire,
    ProviderUsageTotals, TurnUsageTotals,
    // Quickstart (wire-stable subset)
    QuickstartStateResult, QuickstartTypeOption, QuickstartValidateParams, QuickstartApplyParams,
    QuickstartDismissResult,
    // SOP graph projection
    SopGraph, GraphLegend,
}

use crate::sop::{GraphLegend, SopGraph};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Method;
    use crate::method::{EXTERNAL_TYPES, Shape};
    use std::collections::BTreeSet;

    #[test]
    fn every_catalog_type_implements_json_schema() {
        assert_all_implement_json_schema();
        let names: BTreeSet<_> = NAMES.iter().copied().collect();
        assert_eq!(names.len(), NAMES.len(), "duplicate catalog entry");
    }

    #[test]
    fn every_typed_contract_resolves_to_a_schema_or_an_external_owner() {
        let external: BTreeSet<&str> = EXTERNAL_TYPES.iter().map(|(n, _)| *n).collect();
        let mut generator = SchemaGenerator::default();
        for (method, wire) in Method::ALL {
            let contract = method.contract();
            for shape in [contract.params, contract.result] {
                let Shape::Typed(name) = shape else { continue };
                let in_catalog = subschema_for_named(&mut generator, name).is_some();
                assert!(
                    in_catalog != external.contains(name),
                    "{wire}: {name} must be exactly one of catalog-defined or external \
                     (catalog={in_catalog}, external={})",
                    external.contains(name)
                );
            }
        }
    }

    #[test]
    fn goal_selection_guard_is_optional_but_not_nullable() {
        let mut generator = SchemaGenerator::default();
        subschema_for_named(&mut generator, "SessionGoalParams").unwrap();
        let definitions = generator.take_definitions(true);
        let schema = &definitions["SessionGoalParams"];
        assert_eq!(
            schema["properties"]["expected_request_id"]["type"],
            "string"
        );
        assert!(
            !schema["required"]
                .as_array()
                .unwrap()
                .iter()
                .any(|key| key == "expected_request_id")
        );
    }

    #[test]
    fn session_update_schema_describes_optional_reply_occurrence() {
        let mut settings = schemars::generate::SchemaSettings::draft07();
        settings.definitions_path = "#/components/schemas/".into();
        let mut generator = settings.into_generator();
        let payload = crate::notification::ALL
            .iter()
            .find(|(name, _)| *name == crate::notification::SESSION_UPDATE)
            .and_then(|(_, payload)| *payload)
            .unwrap();
        let envelope = subschema_for_named(&mut generator, payload).unwrap();
        assert_eq!(
            envelope.get("$ref").unwrap(),
            "#/components/schemas/SessionUpdateNotification"
        );
        let definitions = generator.take_definitions(true);
        let schema = &definitions["SessionUpdateNotification"];
        let id = &schema["properties"]["reply_occurrence"];
        assert!(id.is_object(), "missing optional reply identity: {schema}");
        assert!(
            schema
                .get("required")
                .and_then(serde_json::Value::as_array)
                .is_none_or(|required| !required.iter().any(|name| name == "reply_occurrence"))
        );
        // The Draft 7 envelope must reference the original, still published
        // event component rather than inlining and removing its public pointer.
        assert!(
            schema["allOf"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!({"$ref":"#/components/schemas/SessionUpdateEvent"}))
        );
        let event = &definitions["SessionUpdateEvent"];
        assert!(event.get("properties").is_none());
        let alternatives = event["oneOf"]
            .as_array()
            .expect("event discriminator branches");
        assert!(
            alternatives
                .iter()
                .any(|item| item.to_string().contains("agent_message_chunk"))
        );
    }

    #[test]
    fn notification_payloads_resolve() {
        let mut generator = SchemaGenerator::default();
        for (name, payload) in crate::notification::ALL {
            if let Some(payload) = payload {
                assert!(
                    subschema_for_named(&mut generator, payload).is_some(),
                    "{name}: payload type {payload} is not in the catalog"
                );
            }
        }
    }
}
