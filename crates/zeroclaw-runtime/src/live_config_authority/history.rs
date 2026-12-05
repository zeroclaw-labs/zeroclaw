//! Adapt the existing live agent admission to the session authority port.
//! Historical evidence grants no authority and retains no configuration snapshot.

use super::{AgentExecutionAdmission, AgentExecutionCapability, AgentExecutionError};
use std::sync::Arc;
use zeroclaw_api::{
    ingress::TurnOrigin,
    principal::PrincipalId,
    session_events::{
        AppendError, BranchId, EventActor, PayloadRecord, SessionStreamId, capture::EngineTurnInput,
    },
};
use zeroclaw_config::live::LiveConfigReadGuard;
use zeroclaw_kernel::session::{
    EffectIntent, PermissionResolver, SessionError,
    engine::EngineSessionAuthority,
    execution_context::execution_context_evidence,
    query::{SessionAccess, SessionAccessPolicy},
};

/// Retain generation identity for history without retaining an active turn
/// lease or its configuration snapshot. Each operation resolves live policy.
pub struct AgentHistoryAdmission {
    capability: AgentExecutionCapability,
    alias: String,
    generation: u64,
}

impl From<AgentExecutionAdmission> for AgentHistoryAdmission {
    fn from(admission: AgentExecutionAdmission) -> Self {
        Self {
            capability: admission.capability,
            alias: admission.alias,
            generation: admission.generation,
        }
    }
}

impl AgentHistoryAdmission {
    fn revalidate(&self) -> Result<(), AgentExecutionError> {
        self.capability
            .agent_lifecycle
            .validate_turn_at(&self.alias, self.generation)
            .map_err(AgentExecutionError::Admission)
    }
}

/// Entrance-bound identity and live admission. Protocols add their own current
/// authentication and routing checks around this common agent scope.
pub struct AgentHistoryAuthority {
    pub admission: AgentHistoryAdmission,
    pub actor: EventActor,
    pub stream: SessionStreamId,
    pub origin: TurnOrigin,
    pub parent_alias: Option<String>,
}

impl AgentHistoryAuthority {
    fn with_config<T>(
        &self,
        inspect: impl FnOnce(&LiveConfigReadGuard<'_>) -> Result<T, SessionError>,
    ) -> Result<T, SessionError> {
        self.admission
            .revalidate()
            .map_err(|error| SessionError::PermissionDenied(error.to_string()))?;
        let config = self.admission.capability.config.read();
        if config
            .agent(&self.admission.alias)
            .is_none_or(|agent| !agent.enabled)
            || self.parent_alias.as_ref().is_some_and(|parent| {
                parent != &self.admission.alias
                    && config
                        .delegate_target_mode(parent, &self.admission.alias)
                        .is_none()
            })
        {
            return Err(SessionError::PermissionDenied(
                "runtime history target revoked".into(),
            ));
        }
        inspect(&config)
    }

    fn check_stream(&self, stream: &SessionStreamId) -> Result<(), SessionError> {
        if stream != &self.stream {
            return Err(SessionError::PermissionDenied(
                "runtime history scope mismatch".into(),
            ));
        }
        self.with_config(|_| Ok(()))
    }

    fn binding_evidence(
        &self,
        workspace: Option<&std::path::Path>,
    ) -> Result<PayloadRecord, SessionError> {
        self.with_config(|config| {
            let context = execution_context_evidence(config, &self.admission.alias, workspace)?;
            PayloadRecord::json(
                "session.execution-binding/v1",
                &serde_json::json!({
                    "config_revision": config.revision(), "purpose": "runtime_owned_turn",
                    "execution_context": context,
                }),
            )
            .map_err(AppendError::from)
            .map_err(Into::into)
        })
    }
}

impl SessionAccessPolicy for AgentHistoryAuthority {
    fn authorize_reasoning(
        &self,
        actor: &EventActor,
        stream: &SessionStreamId,
    ) -> Result<(), SessionError> {
        if !matches!(actor, EventActor::Principal { principal_id } if *principal_id == PrincipalId::shared_operator().0)
        {
            return Err(SessionError::PermissionDenied(
                "reasoning disclosure requires operator authority".into(),
            ));
        }
        self.authorize_actor(actor, stream, SessionAccess::Read)
    }

    fn authorize(
        &self,
        principal: &PrincipalId,
        stream: &SessionStreamId,
        access: SessionAccess,
    ) -> Result<(), SessionError> {
        self.authorize_actor(
            &EventActor::Principal {
                principal_id: principal.0.clone(),
            },
            stream,
            access,
        )
    }

    fn authorize_actor(
        &self,
        actor: &EventActor,
        stream: &SessionStreamId,
        access: SessionAccess,
    ) -> Result<(), SessionError> {
        if actor != &self.actor || matches!(access, SessionAccess::Erase) {
            return Err(SessionError::PermissionDenied(
                "runtime history actor mismatch".into(),
            ));
        }
        self.check_stream(stream)
    }
}

impl PermissionResolver for AgentHistoryAuthority {
    fn tool_authority_evidence(
        &self,
        stream: &SessionStreamId,
        name: &str,
    ) -> Result<serde_json::Value, SessionError> {
        self.check_stream(stream)?;
        self.with_config(|config| {
            let profile = config.risk_profile_for_agent(&self.admission.alias)
                .ok_or_else(|| SessionError::PermissionDenied("agent risk profile missing".into()))?;
            if profile.effective_allowed_tools().is_some_and(|tools| !tools.iter().any(|tool| tool == name))
                || profile.excluded_tools.as_ref().is_some_and(|tools| tools.iter().any(|tool| tool == name))
            {
                return Err(SessionError::PermissionDenied("current tool policy denies action".into()));
            }
            Ok(serde_json::json!({
                "source": "live_tool_admission", "config_revision": config.revision(),
                "matched_rules": {
                    "allowed_tools": profile.effective_allowed_tools(),
                    "excluded_tools": profile.excluded_tools,
                    "auto_approve": profile.auto_approve.iter().filter(|tool| tool.as_str() == name).collect::<Vec<_>>(),
                    "always_ask": profile.always_ask.iter().filter(|tool| tool.as_str() == name).collect::<Vec<_>>(),
                    "autonomy_level": profile.level,
                },
            }))
        })
    }

    fn authorize_context(
        &self,
        stream: &SessionStreamId,
        _branch: &BranchId,
    ) -> Result<(), SessionError> {
        self.check_stream(stream)
    }

    fn authorize(&self, intent: &EffectIntent) -> Result<(), SessionError> {
        self.check_stream(&intent.stream_id)
    }

    fn authorize_tool(
        &self,
        intent: &EffectIntent,
        name: &str,
        _arguments: &serde_json::Value,
    ) -> Result<(), SessionError> {
        self.tool_authority_evidence(&intent.stream_id, name)
            .map(|_| ())
    }

    fn child_authority(
        &self,
        target: &str,
        stream: &SessionStreamId,
    ) -> Result<Arc<dyn EngineSessionAuthority>, SessionError> {
        self.with_config(|_| Ok(()))?;
        let child = Self {
            admission: self
                .admission
                .capability
                .admit(target)
                .map_err(|error| SessionError::PermissionDenied(error.to_string()))?
                .into(),
            actor: self.actor.clone(),
            stream: *stream,
            origin: TurnOrigin::SubTurn,
            parent_alias: Some(self.admission.alias.clone()),
        };
        child.with_config(|_| Ok(()))?;
        Ok(Arc::new(child))
    }
}

impl EngineSessionAuthority for AgentHistoryAuthority {
    fn execution_binding(&self, input: &EngineTurnInput) -> Result<PayloadRecord, SessionError> {
        if input.agent_alias.as_deref() != Some(self.admission.alias.as_str())
            || input.ingress.origin != self.origin
        {
            return Err(SessionError::PermissionDenied(
                "runtime history ingress mismatch".into(),
            ));
        }
        self.binding_evidence(input.execution_workspace.as_deref())
    }

    fn maintenance_binding(&self) -> Result<PayloadRecord, SessionError> {
        self.binding_evidence(None)
    }

    fn diagnostic(&self, error: &anyhow::Error) -> Option<String> {
        Some(format!("{error:#}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live_config_authority::LiveConfigAuthority;
    use zeroclaw_config::schema::Config;

    fn fixture() -> LiveConfigAuthority {
        let mut config = Config::default();
        for alias in ["parent", "child"] {
            config.agents.insert(
                alias.into(),
                zeroclaw_config::schema::AliasedAgentConfig {
                    enabled: true,
                    risk_profile: "fixture-policy".into(),
                    ..Default::default()
                },
            );
        }
        config
            .risk_profiles
            .insert("fixture-policy".into(), Default::default());
        let parent = config.agents.get_mut("parent").unwrap();
        parent.delegate_same_risk_profile = false;
        parent.delegates = vec![zeroclaw_config::schema::DelegateTargetConfig::bounded(
            "child",
        )];
        LiveConfigAuthority::for_tests(config)
    }

    fn history(authority: &LiveConfigAuthority) -> AgentHistoryAuthority {
        AgentHistoryAuthority {
            admission: authority
                .execution_capability()
                .admit("parent")
                .unwrap()
                .into(),
            actor: EventActor::System {
                component: "fixture".into(),
            },
            stream: SessionStreamId::new(),
            origin: TurnOrigin::Interactive,
            parent_alias: None,
        }
    }

    #[test]
    fn history_releases_the_turn_lease_and_rejects_a_replaced_generation() {
        let authority = fixture();
        let history = history(&authority);
        history.admission.revalidate().unwrap();
        let lifecycle = authority.agent_lifecycle();
        let deletion = lifecycle
            .begin_delete("parent")
            .expect("history is not an active turn");
        assert!(history.admission.revalidate().is_err());
        drop(deletion);
        history.admission.revalidate().unwrap();
        let mut deletion = lifecycle.begin_delete("parent").unwrap();
        deletion.commit_destructive_mutation();
        drop(deletion);
        assert!(history.admission.revalidate().is_err());
        let replacement = self::history(&authority);
        replacement.admission.revalidate().unwrap();
        authority.close_agent_lifecycle();
        assert!(replacement.admission.revalidate().is_err());
    }

    #[test]
    fn bindings_use_the_admitted_workspace_and_the_childs_own_policy() {
        let authority = fixture();
        let history = history(&authority);
        let binding = history
            .binding_evidence(Some(std::path::Path::new("/fixture/session")))
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&binding.body).unwrap();
        assert_eq!(value["execution_context"]["cwd"], "/fixture/session");
        let child = history
            .child_authority("child", &SessionStreamId::new())
            .unwrap();
        let binding = child.maintenance_binding().unwrap();
        let value: serde_json::Value = serde_json::from_slice(&binding.body).unwrap();
        assert_eq!(
            value["execution_context"]["cwd"],
            serde_json::json!(authority.snapshot_config().agent_workspace_dir("child"))
        );
        assert_eq!(
            value["execution_context"]["permission_profile"],
            "fixture-policy"
        );
        assert!(
            history
                .authorize_actor(&EventActor::default(), &history.stream, SessionAccess::Read)
                .is_err()
        );
        assert!(
            history
                .authorize_actor(&history.actor, &history.stream, SessionAccess::Erase)
                .is_err()
        );
        assert!(
            history
                .authorize_context(&SessionStreamId::new(), &BranchId::new())
                .is_err()
        );
    }

    #[tokio::test]
    async fn retained_authority_resolves_published_policy_instead_of_its_admission_snapshot() {
        let authority = fixture();
        let history = history(&authority);
        history
            .tool_authority_evidence(&history.stream, "shell")
            .unwrap();
        let mut next = authority.snapshot_config();
        next.risk_profiles
            .get_mut("fixture-policy")
            .unwrap()
            .excluded_tools = Some(vec!["shell".into()]);
        let commit = authority.begin_config_commit().await.unwrap();
        let revision = commit.next_revision().unwrap();
        commit.publish(revision, next).unwrap();
        drop(commit);
        let binding = history.maintenance_binding().unwrap();
        let value: serde_json::Value = serde_json::from_slice(&binding.body).unwrap();
        assert_eq!(value["config_revision"], serde_json::json!(revision));
        assert!(
            history
                .tool_authority_evidence(&history.stream, "shell")
                .is_err()
        );
        let mut next = authority.snapshot_config();
        next.agents.get_mut("parent").unwrap().enabled = false;
        let commit = authority.begin_config_commit().await.unwrap();
        let revision = commit.next_revision().unwrap();
        commit.publish(revision, next).unwrap();
        drop(commit);
        assert!(history.maintenance_binding().is_err());
    }
}
