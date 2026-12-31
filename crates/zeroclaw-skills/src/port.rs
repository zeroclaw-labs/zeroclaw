//! Default [`SkillRuntimePort`] implementation backed by `crate::skills`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use zeroclaw_api::runtime_traits::RuntimeAdapter;
use zeroclaw_api::tool::Tool;
use zeroclaw_config::policy::SecurityPolicy;
use zeroclaw_config::schema::{Config, ExternalRegistry, SkillsPromptInjectionMode};
use zeroclaw_infra::net_guard::Nat64Prefix;

use zeroclaw_kernel::ports::skills::{
    PreparedElevatedTool, PreparedSkillEntry, Skill, SkillCreationRequest, SkillReviewRequest,
    SkillRuntimePort, SkillTool,
};

struct DefaultSkillRuntimePort;

#[async_trait]
impl SkillRuntimePort for DefaultSkillRuntimePort {
    fn load_skills_for_agent(&self, config: &Config, agent_alias: &str) -> Vec<Skill> {
        super::load_skills_for_agent_from_config(config, agent_alias)
    }

    fn load_skills_from_workspace(
        &self,
        workspace_dir: &Path,
        bundle_dirs: &[PathBuf],
    ) -> Vec<Skill> {
        if bundle_dirs.is_empty() {
            let default_dir = super::skills_dir(workspace_dir);
            super::load_skills_from_directory(&default_dir, false).0
        } else {
            bundle_dirs
                .iter()
                .flat_map(|dir| {
                    super::load_skills_from_directory(&workspace_dir.join(dir), false).0
                })
                .collect()
        }
    }

    fn skills_require_read_tool(&self, skills: &[Skill], mode: SkillsPromptInjectionMode) -> bool {
        super::skills_require_read_tool(skills, mode)
    }

    fn build_read_skill_tool(
        &self,
        config: Arc<Config>,
        agent_alias: &str,
    ) -> Option<Arc<dyn Tool>> {
        Some(Arc::new(super::tools::ReadSkillTool::new(
            config,
            agent_alias.to_string(),
        )))
    }

    fn render_skills_prompt(
        &self,
        skills: &[Skill],
        workspace_dir: &Path,
        mode: SkillsPromptInjectionMode,
        is_tool_available: &dyn Fn(&str) -> bool,
    ) -> String {
        super::skills_to_prompt_with_mode_and_availability(
            skills,
            workspace_dir,
            mode,
            is_tool_available,
        )
    }

    fn render_missing_skill_install_suggestion(
        &self,
        prompt: &str,
        installed_skills: &[Skill],
        installed_runtime_capabilities: &[&str],
        workspace_dir: &Path,
        extra_registries: &[ExternalRegistry],
        enabled: bool,
    ) -> Option<String> {
        super::render_missing_skill_install_suggestion(
            prompt,
            installed_skills,
            installed_runtime_capabilities,
            workspace_dir,
            extra_registries,
            enabled,
            &|_| false,
        )
    }

    fn render_install_suggestion_with_channels(
        &self,
        prompt: &str,
        installed_skills: &[Skill],
        installed_runtime_capabilities: &[&str],
        workspace_dir: &Path,
        extra_registries: &[ExternalRegistry],
        is_channel_available: &dyn Fn(&str) -> bool,
    ) -> Option<String> {
        super::render_missing_skill_install_suggestion(
            prompt,
            installed_skills,
            installed_runtime_capabilities,
            workspace_dir,
            extra_registries,
            true,
            is_channel_available,
        )
    }

    fn skills_to_tools(
        &self,
        skills: &[Skill],
        security: Arc<SecurityPolicy>,
        unfiltered_registry: &[Arc<dyn Tool>],
        runtime: Arc<dyn RuntimeAdapter>,
        nat64_prefixes: Option<&[Nat64Prefix]>,
    ) -> Vec<Box<dyn Tool>> {
        super::skills_to_tools_with_context_and_runtime_optional_nat64(
            skills,
            security,
            unfiltered_registry,
            runtime,
            nat64_prefixes,
        )
    }

    fn prepare_skill_tools(
        &self,
        skills: &[Skill],
        security: Arc<SecurityPolicy>,
        runtime: Arc<dyn RuntimeAdapter>,
        nat64_prefixes: Option<&[Nat64Prefix]>,
        resolve_elevation: &mut dyn FnMut(&str, &SkillTool, &str) -> Option<PreparedSkillEntry>,
    ) -> Vec<PreparedSkillEntry> {
        super::prepare_skill_tools_with_runtime(
            skills,
            security,
            runtime,
            nat64_prefixes,
            PreparedSkillEntry::Ready,
            resolve_elevation,
        )
    }

    fn resolve_skill_elevation(
        &self,
        skill_name: &str,
        tool: &SkillTool,
        kind_label: &str,
        resolve_target: &mut dyn FnMut(&str) -> Option<PreparedSkillEntry>,
    ) -> Option<PreparedSkillEntry> {
        super::resolve_skill_elevation(skill_name, tool, kind_label, resolve_target)
    }

    fn prepare_elevated_tool(
        &self,
        skill_name: &str,
        tool: &SkillTool,
        locked_args: HashMap<String, String>,
        target: &dyn Tool,
    ) -> Option<Box<dyn PreparedElevatedTool>> {
        Some(Box::new(
            super::tools::skill_tool::PreparedSkillBuiltin::prepare(
                skill_name,
                tool,
                locked_args,
                target,
            ),
        ))
    }

    async fn maybe_create_skill_from_turn(&self, request: SkillCreationRequest<'_>) {
        let _ = self.try_create_skill_from_turn(request).await;
    }

    async fn try_create_skill_from_turn(
        &self,
        request: SkillCreationRequest<'_>,
    ) -> anyhow::Result<()> {
        let tool_calls = super::creator::extract_tool_calls_from_history(
            request.history,
            request.known_tool_names,
        );
        if tool_calls.len() < 2 {
            return Ok(());
        }
        zeroclaw_kernel::agent::loop_::check_goal_child_continuation()?;
        let creator = super::creator::SkillCreator::new(
            request.config.agent_workspace_dir(request.agent_alias),
            request.config.skills.skill_creation.clone(),
        );
        // Opt-in reflection synthesizes a `SKILL.md` from a bounded
        // slice of the execution; it falls back to `SKILL.toml`
        // internally when the provider call or its output is
        // unusable. Default path stays the deterministic generator.
        let creation_result = if request.config.skills.skill_creation.reflection_enabled {
            creator
                .create_from_execution_reflected(
                    request.message,
                    &tool_calls,
                    request.response,
                    None,
                    request.provider_name,
                    request.model_provider,
                    request.model_name,
                )
                .await
        } else {
            creator
                .create_from_execution(request.message, &tool_calls, None)
                .await
        };
        match creation_result {
            Ok(Some(slug)) => {
                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Register)
                        .with_category(::zeroclaw_log::EventCategory::Agent)
                        .with_attrs(::serde_json::json!({"slug": slug})),
                    "Auto-created skill from execution"
                );
            }
            Ok(None) => {
                ::zeroclaw_log::record!(
                    DEBUG,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Skip)
                        .with_category(::zeroclaw_log::EventCategory::Agent),
                    "Skill creation skipped (duplicate or disabled)"
                );
            }
            Err(e) if goal_child_active() => return Err(e),
            Err(e) => ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_category(::zeroclaw_log::EventCategory::Agent)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                "Skill creation failed"
            ),
        }
        Ok(())
    }

    async fn maybe_review_skills_after_turn(&self, request: SkillReviewRequest<'_>) {
        let _ = self.try_review_skills_after_turn(request).await;
    }

    async fn try_review_skills_after_turn(
        &self,
        request: SkillReviewRequest<'_>,
    ) -> anyhow::Result<()> {
        zeroclaw_kernel::agent::loop_::check_goal_child_continuation()?;
        let review_workspace = request.config.agent_workspace_dir(request.agent_alias);
        let review_config = request.config.skills.skill_improvement.clone();
        let failed_slugs: Vec<String> =
            super::improver::extract_skill_executions_from_history(&request.history)
                .into_iter()
                .filter_map(|(slug, ok)| if ok { None } else { Some(slug) })
                .collect();
        let goal_child = goal_child_active();
        let result = super::review::try_run_skill_review(
            Some(request.config),
            review_workspace,
            review_config,
            request.config.skills.allow_scripts,
            request.history,
            failed_slugs,
            request.model_provider,
            request.provider_name,
            request.model_name,
            request.effective_temperature,
            request.observer,
            &request.config.multimodal,
            &request.config.pacing,
            request.max_tool_result_chars,
            request.effective_context_budget,
            request.cancellation_token,
            Some(request.agent_alias),
            request.bound_capabilities,
        )
        .await;
        if goal_child {
            result
        } else {
            super::review::log_optional_review_failure(result);
            Ok(())
        }
    }
}

fn goal_child_active() -> bool {
    zeroclaw_kernel::goal_accounting::GoalForegroundContext::current()
        .is_some_and(|context| context.depth() > 0)
}

pub fn default_skill_runtime_port() -> Arc<dyn SkillRuntimePort> {
    Arc::new(DefaultSkillRuntimePort)
}
