//! Quickstart apply path.

use serde::{Deserialize, Serialize};

use zeroclaw_config::helpers::kebab_to_snake;
use zeroclaw_config::presets::{
    AgentIdentity, BuilderSubmission, ChannelQuickStart, MemoryChoice, ModelProviderChoice,
    SelectorChoice, recommended_runtime_preset, risk_preset, runtime_preset,
};
use zeroclaw_config::schema::{Config, WireApi};
use zeroclaw_config::traits::AliasSource;

/// Which surface invoked the Quickstart. Stamped on every event in
/// the apply path so SSE/dashboard consumers can filter by origin
/// without parsing message strings.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Surface {
    Web,
    Tui,
    Cli,
    Test,
}

impl Surface {
    pub fn as_str(self) -> &'static str {
        match self {
            Surface::Web => "web",
            Surface::Tui => "tui",
            Surface::Cli => "cli",
            Surface::Test => "test",
        }
    }
}

/// Per-run attribution carried through the apply path so every emitted
/// event lands with the same correlation id. Constructed by `apply`
/// and `validate_only`; threaded down into `apply_into` and the
/// per-selector helpers via `&RunCtx`.
struct RunCtx {
    run_id: String,
    surface: Surface,
}

impl RunCtx {
    fn new(surface: Surface) -> Self {
        // Fall back to nanosecond timestamp if a system without a clock
        // is somehow in play. Either way the id is unique per process.
        let run_id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| format!("{:x}{:x}", d.as_secs(), d.subsec_nanos()))
            .unwrap_or_else(|_| format!("{:x}", std::process::id()));
        Self { run_id, surface }
    }

    fn base_attrs(&self) -> serde_json::Value {
        serde_json::json!({
            "quickstart.run_id": self.run_id,
            "quickstart.surface": self.surface.as_str(),
        })
    }
}

/// Layer per-event attrs on top of the run-scoped base. Both must be
/// JSON objects; non-object inputs return `base` unchanged.
fn merge_attrs(base: serde_json::Value, extra: serde_json::Value) -> serde_json::Value {
    let (mut base_map, extra_map) = match (base, extra) {
        (serde_json::Value::Object(b), serde_json::Value::Object(e)) => (b, e),
        (b, _) => return b,
    };
    for (k, v) in extra_map {
        base_map.insert(k, v);
    }
    serde_json::Value::Object(base_map)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppliedAgent {
    pub alias: String,
    pub model_provider: String,
    pub risk_profile: String,
    pub runtime_profile: String,
    pub channels: Vec<String>,
    pub memory_backend: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum QuickstartStep {
    ModelProvider,
    RiskProfile,
    RuntimeProfile,
    Memory,
    Channels,
    PeerGroups,
    Agent,
}

impl QuickstartStep {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::ModelProvider => "Model provider",
            Self::RiskProfile => "Risk profile",
            Self::RuntimeProfile => "Runtime profile",
            Self::Memory => "Memory",
            Self::Channels => "Channels",
            Self::PeerGroups => "Peer groups",
            Self::Agent => "Agent",
        }
    }

    #[must_use]
    pub fn label_key(self) -> &'static str {
        match self {
            Self::ModelProvider => "cli-quickstart-step-model-provider",
            Self::RiskProfile => "cli-quickstart-step-risk-profile",
            Self::RuntimeProfile => "cli-quickstart-step-runtime-profile",
            Self::Memory => "cli-quickstart-step-memory",
            Self::Channels => "cli-quickstart-step-channels",
            Self::PeerGroups => "cli-quickstart-step-peer-groups",
            Self::Agent => "cli-quickstart-step-agent",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuickstartError {
    pub step: QuickstartStep,
    pub field: String,
    pub message: String,
}

impl QuickstartError {
    fn new(step: QuickstartStep, field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            step,
            field: field.into(),
            message: message.into(),
        }
    }

    fn for_surface(
        ctx: Option<&RunCtx>,
        step: QuickstartStep,
        field: impl Into<String>,
        fallback: impl Into<String>,
        key: &str,
        args: &[(&str, &str)],
    ) -> Self {
        let fallback = fallback.into();
        if !matches!(ctx.map(|ctx| ctx.surface), Some(Surface::Cli)) {
            return Self::new(step, field, fallback);
        }

        Self::new(
            step,
            field,
            crate::i18n::get_required_cli_string_with_args(key, args),
        )
    }
}

impl std::fmt::Display for QuickstartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.field.is_empty() {
            write!(f, "{:?}: {}", self.step, self.message)
        } else {
            write!(f, "{:?}.{}: {}", self.step, self.field, self.message)
        }
    }
}

/// Supplied by the host: the channels crate depends on the runtime, not vice versa.
pub type ChannelAvailable = fn(&str) -> bool;

pub fn validate_only(
    submission: &BuilderSubmission,
    config: &Config,
    available: ChannelAvailable,
) -> Result<(), Vec<QuickstartError>> {
    validate_only_with_surface(submission, config, Surface::Web, available)
}

pub fn validate_only_with_surface(
    submission: &BuilderSubmission,
    config: &Config,
    surface: Surface,
    available: ChannelAvailable,
) -> Result<(), Vec<QuickstartError>> {
    let ctx = RunCtx::new(surface);
    let mut staged = config.clone();
    let mut errors = Vec::new();
    // validate-only never commits; staged tempfiles drop at scope exit.
    let mut staged_files = Vec::new();
    apply_into(
        &mut staged,
        submission,
        available,
        &mut staged_files,
        &mut errors,
        Some(&ctx),
    );
    let ok = errors.is_empty();
    let attrs = merge_attrs(
        ctx.base_attrs(),
        serde_json::json!({"error_count": errors.len()}),
    );
    let outcome = if ok {
        ::zeroclaw_log::EventOutcome::Success
    } else {
        ::zeroclaw_log::EventOutcome::Failure
    };
    if ok {
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Validate)
                .with_outcome(outcome)
                .with_attrs(attrs),
            "quickstart: validate_only"
        );
    } else {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Validate)
                .with_outcome(outcome)
                .with_attrs(attrs),
            "quickstart: validate_only"
        );
    }
    if ok { Ok(()) } else { Err(errors) }
}

/// Terminal outcome of one quickstart application.
#[derive(Debug)]
pub enum QuickstartApplyOutcome {
    /// Config persisted (and published, when the caller completed the
    /// staged apply as a config commit) and every personality file moved
    /// into place.
    Applied(AppliedAgent),
    /// Config persisted (and published for a supervised commit), but a
    /// post-commit side effect (personality installation or Goal cleanup)
    /// failed. The committed config is
    /// NOT rolled back — the agent is valid without the files — and the
    /// errors are reported truthfully so the operator can repair the
    /// files.
    CommittedWithSideEffectErrors {
        agent: AppliedAgent,
        errors: Vec<QuickstartError>,
    },
}

/// One staged quickstart application: a validated, mutated working config
/// plus its personality temp files, ready for the irreversible
/// persist-and-publish phase. Created by [`stage_apply`]; completed either
/// as a one-shot ([`complete_staged_apply`], for private-config callers
/// like the CLI) or as an admitted config commit
/// ([`complete_staged_apply_as_commit`], for the supervised transports).
pub struct StagedQuickstartApply {
    working: Box<Config>,
    staged_files: Vec<StagedPersonalityWrite>,
    applied: AppliedAgent,
    surface: Surface,
    started: std::time::Instant,
}

pub async fn apply(
    submission: BuilderSubmission,
    config: &mut Config,
    available: ChannelAvailable,
) -> Result<QuickstartApplyOutcome, Vec<QuickstartError>> {
    apply_with_surface(submission, config, Surface::Web, available).await
}

/// One-shot quickstart application for callers that own a private
/// `Config` with no supervised publication domain (the CLI). Persists the
/// staged config and installs the personality files; there is no live
/// publication to make, so a post-commit side-effect failure is reported
/// without any publication semantics.
pub async fn apply_with_surface(
    submission: BuilderSubmission,
    config: &mut Config,
    surface: Surface,
    available: ChannelAvailable,
) -> Result<QuickstartApplyOutcome, Vec<QuickstartError>> {
    apply_with_surface_checked(submission, config, surface, available, &|_| Ok(())).await
}

/// One-shot application with a policy compile check before persistence.
pub async fn apply_with_surface_checked(
    submission: BuilderSubmission,
    config: &mut Config,
    surface: Surface,
    available: ChannelAvailable,
    staged_check: &(dyn Fn(&Config) -> Result<(), String> + Sync),
) -> Result<QuickstartApplyOutcome, Vec<QuickstartError>> {
    let staged = stage_apply_checked(submission, config, surface, available, staged_check)?;
    complete_staged_apply(staged).await
}

/// Validate one submission and stage it onto a working config clone:
/// every mutation (provider, presets, channels, peer groups, agent,
/// completion flag) plus personality-file staging to tempfiles. No
/// irreversible work happens here — a rejected submission returns with
/// nothing on disk changed, and dropping the returned staging (or never
/// completing it) cleans up its temp files.
pub fn stage_apply(
    submission: BuilderSubmission,
    config: &mut Config,
    surface: Surface,
    available: ChannelAvailable,
) -> Result<StagedQuickstartApply, Vec<QuickstartError>> {
    stage_apply_checked(submission, config, surface, available, &|_| Ok(()))
}

/// Compile the staged authorization policy before any persistent write.
pub fn stage_apply_checked(
    submission: BuilderSubmission,
    config: &mut Config,
    surface: Surface,
    available: ChannelAvailable,
    staged_check: &(dyn Fn(&Config) -> Result<(), String> + Sync),
) -> Result<StagedQuickstartApply, Vec<QuickstartError>> {
    let ctx = RunCtx::new(surface);
    let started = std::time::Instant::now();

    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Start)
            .with_attrs(ctx.base_attrs()),
        "quickstart: apply"
    );

    let mut errors = Vec::new();
    let mut staged_files = Vec::new();
    let applied = apply_into(
        config,
        &submission,
        available,
        &mut staged_files,
        &mut errors,
        Some(&ctx),
    );
    if !errors.is_empty() {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(merge_attrs(
                    ctx.base_attrs(),
                    serde_json::json!({
                        "error_count": errors.len(),
                        "elapsed_ms": started.elapsed().as_millis() as u64,
                    }),
                )),
            "quickstart: apply rejected"
        );
        return Err(errors);
    }
    let applied = match applied {
        Some(applied) => applied,
        None => {
            return Err(vec![QuickstartError::for_surface(
                Some(&ctx),
                QuickstartStep::Agent,
                "apply",
                "internal error: apply_into returned no result despite no validation errors",
                "cli-quickstart-error-internal-no-result",
                &[],
            )]);
        }
    };

    config
        .set_prop_persistent("onboard_state.quickstart_completed", "true")
        .map_err(|err| {
            vec![QuickstartError::for_surface(
                Some(&ctx),
                QuickstartStep::Agent,
                "",
                format!("failed to flip quickstart-completed: {err}"),
                "cli-quickstart-error-completion-flag",
                &[("err", &err.to_string())],
            )]
        })?;
    // Quickstart shares the daemon's configuration source of truth. Validate
    // the auth section before its first persistent write so an RPC response
    // can never say a rejected policy was not saved after disk has changed.
    config.validate_auth().map_err(|err| {
        vec![QuickstartError::for_surface(
            Some(&ctx),
            QuickstartStep::Agent,
            "",
            format!("authorization config rejected before persistence: {err}"),
            "cli-quickstart-error-auth-validation",
            &[("err", &err.to_string())],
        )]
    })?;
    staged_check(config).map_err(|err| {
        vec![QuickstartError::for_surface(
            Some(&ctx),
            QuickstartStep::Agent,
            "",
            format!("authorization config rejected before persistence: {err}"),
            "cli-quickstart-error-auth-validation",
            &[("err", &err)],
        )]
    })?;
    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(
            merge_attrs(
                ctx.base_attrs(),
                serde_json::json!({"flag": "quickstart_completed"}),
            )
        ),
        "quickstart: completion flag flipped"
    );

    // The caller's config stays mutated exactly as the historical
    // one-shot path left it; the staging carries its own copy into the
    // irreversible phase.
    Ok(StagedQuickstartApply {
        working: Box::new(config.clone()),
        staged_files,
        applied,
        surface,
        started,
    })
}

/// Persist one staged quickstart and install its personality files
/// without a publication domain. A persistence failure returns with
/// nothing committed; a personality failure returns
/// [`QuickstartApplyOutcome::CommittedWithSideEffectErrors`] because the
/// config is already on disk.
pub async fn complete_staged_apply(
    mut staged: StagedQuickstartApply,
) -> Result<QuickstartApplyOutcome, Vec<QuickstartError>> {
    let ctx = RunCtx::new(staged.surface);
    persist_staged_config(&mut staged, &ctx)
        .await
        .map_err(|failure| failure.errors)?;
    Ok(finish_staged_apply(staged, &ctx).0)
}

/// Safe operation facts for the two Goal-policy errors on supervised apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QuickstartApplyDetail {
    GoalPolicyPreparationFailed,
    GoalPolicyCompletionFailed {
        published: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        cancelled_goals: Option<usize>,
    },
}

impl QuickstartApplyDetail {
    fn summary(self, surface: Surface) -> QuickstartError {
        let (key, count) = match self {
            Self::GoalPolicyPreparationFailed => ("cli-quickstart-goal-preparation", None),
            Self::GoalPolicyCompletionFailed {
                published: true,
                cancelled_goals: None,
            } => ("cli-quickstart-goal-published", None),
            Self::GoalPolicyCompletionFailed {
                published: true,
                cancelled_goals: Some(count),
            } => ("cli-quickstart-goal-published-count", Some(count)),
            Self::GoalPolicyCompletionFailed {
                published: false,
                cancelled_goals: None,
            } => ("cli-quickstart-goal-not-published", None),
            Self::GoalPolicyCompletionFailed {
                published: false,
                cancelled_goals: Some(count),
            } => ("cli-quickstart-goal-not-published-count", Some(count)),
        };
        let count = count.map(|count| count.to_string());
        let args = count.as_deref().map(|count| [("count", count)]);
        let args = args.as_ref().map_or(&[][..], |args| &args[..]);
        let message = if matches!(surface, Surface::Cli) {
            crate::i18n::get_required_cli_string_with_args(key, args)
        } else {
            // Older clients only understand the message. New clients render
            // the separate typed detail with their own locale.
            crate::i18n::get_english_cli_string_with_args(key, args)
        };
        QuickstartError::new(QuickstartStep::Agent, "", message)
    }
}

/// Preserve the existing Apply result envelope, adding detail only when present.
#[derive(serde::Serialize)]
pub struct QuickstartApplyResponse<T> {
    #[serde(flatten)]
    pub result: T,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<QuickstartApplyDetail>,
}

/// Serialized Quickstart effects, with Goal cleanup still owned by the caller's
/// retained lifecycle job. Inspect publication before accepted-auth publication
/// under the same `ConfigCommit`, transfer it through
/// [`Self::release_config_commit`], then call [`Self::finish`].
#[must_use = "release config serialization and finish the retained Goal cutover"]
pub struct QuickstartCommitCompletion {
    /// Whether the exact staged config was published, even if personality
    /// installation or a later Goal drain reports an error.
    pub published: bool,
    /// The existing saved-versus-side-effect outcome, before added Goal drains.
    pub outcome: Result<QuickstartApplyOutcome, Vec<QuickstartError>>,
    cutover: Option<crate::daemon::LiveGoalPolicyCutover>,
    surface: Surface,
}

impl QuickstartCommitCompletion {
    /// Release the writer, retaining generation participation only when this
    /// completion owns an active Goal-policy cutover.
    pub fn release_config_commit(&mut self, commit: crate::live_config_authority::ConfigCommit) {
        match self.cutover.as_mut() {
            Some(cutover) => cutover.release_config_commit(commit),
            None => commit.release_serialization(),
        }
    }

    /// Drain after releasing the writer. A committed configuration never turns
    /// into an uncommitted `Err` merely because personality/Goal cleanup failed.
    pub async fn finish(self) -> Result<QuickstartApplyOutcome, Vec<QuickstartError>> {
        self.finish_inner(false).await.0
    }

    /// Finish supervised apply and return optional client-renderable facts.
    /// Put that operation summary first for older first-error-only clients.
    pub async fn finish_for_response(
        self,
    ) -> (
        Result<QuickstartApplyOutcome, Vec<QuickstartError>>,
        Option<QuickstartApplyDetail>,
    ) {
        self.finish_inner(true).await
    }

    async fn finish_inner(
        mut self,
        summary_first: bool,
    ) -> (
        Result<QuickstartApplyOutcome, Vec<QuickstartError>>,
        Option<QuickstartApplyDetail>,
    ) {
        // No cutover exists only when policy preparation failed. An inert
        // cutover still has an owner and uses the ordinary outcome.
        let Some(cutover) = self.cutover.take() else {
            return (
                self.outcome,
                Some(QuickstartApplyDetail::GoalPolicyPreparationFailed),
            );
        };
        let cancelled_goals = cutover.cancelled_goal_count();
        if cutover.finish(self.published, None).await.is_ok() {
            return (self.outcome, None);
        }
        let detail = QuickstartApplyDetail::GoalPolicyCompletionFailed {
            published: self.published,
            cancelled_goals,
        };
        let add_summary = |mut errors: Vec<QuickstartError>| {
            if summary_first {
                errors.insert(0, detail.summary(self.surface));
            } else {
                errors.push(detail.summary(self.surface));
            }
            errors
        };
        let outcome = match self.outcome {
            Ok(QuickstartApplyOutcome::Applied(agent)) => {
                Ok(QuickstartApplyOutcome::CommittedWithSideEffectErrors {
                    agent,
                    errors: add_summary(Vec::new()),
                })
            }
            Ok(QuickstartApplyOutcome::CommittedWithSideEffectErrors { agent, errors }) => {
                Ok(QuickstartApplyOutcome::CommittedWithSideEffectErrors {
                    agent,
                    errors: add_summary(errors),
                })
            }
            Err(errors) => Err(add_summary(errors)),
        };
        (outcome, Some(detail))
    }
}

/// Complete one staged quickstart as an admitted, serialized config
/// commit: persist the staged config, publish it under `revision` (the
/// caller allocated it before any irreversible I/O), then move the
/// staged personality files into place.
///
/// A pre-commit persistence failure returns `Err` with the previously
/// published pair untouched. After the committed publication, a
/// personality failure is reported through
/// [`QuickstartApplyOutcome::CommittedWithSideEffectErrors`] — the
/// publication stands, the error is truthful — which is exactly the
/// boundary the supervised transports must answer for. The returned completion
/// retains the Goal cutover; callers publish accepted auth only after this
/// function, then release `commit` through the completion before awaiting its
/// Goal drains.
pub async fn complete_staged_apply_as_commit(
    mut staged: StagedQuickstartApply,
    commit: &crate::live_config_authority::ConfigCommit,
    revision: zeroclaw_config::live::ConfigRevision,
) -> QuickstartCommitCompletion {
    let ctx = RunCtx::new(staged.surface);
    let surface = staged.surface;
    let mut cutover =
        match crate::daemon::begin_live_goal_policy_cutover(commit, &staged.working).await {
            Ok(cutover) => cutover,
            Err(_) => {
                return QuickstartCommitCompletion {
                    published: false,
                    outcome: Err(vec![
                        QuickstartApplyDetail::GoalPolicyPreparationFailed.summary(surface),
                    ]),
                    cutover: None,
                    surface,
                };
            }
        };
    if let Err(failure) = persist_staged_config(&mut staged, &ctx).await {
        cutover.retain_primary_error(failure.cause);
        return QuickstartCommitCompletion {
            published: false,
            outcome: Err(failure.errors),
            cutover: Some(cutover),
            surface,
        };
    }
    if let Err(error) = commit.publish(revision, *staged.working.clone()) {
        // Save is irreversible, but no new pair/auth policy was published.
        let errors = vec![QuickstartError::for_surface(
            Some(&ctx),
            QuickstartStep::Agent,
            "",
            format!("failed to publish quickstart config: {error}"),
            "cli-quickstart-error-publish-config",
            &[("err", &error.to_string())],
        )];
        cutover.retain_primary_error(error.into());
        return QuickstartCommitCompletion {
            published: false,
            outcome: Err(errors),
            cutover: Some(cutover),
            surface,
        };
    }
    let (outcome, causes) = finish_staged_apply(staged, &ctx);
    for cause in causes {
        cutover.retain_primary_error(cause);
    }
    QuickstartCommitCompletion {
        published: true,
        outcome: Ok(outcome),
        cutover: Some(cutover),
        surface,
    }
}

struct QuickstartPersistFailure {
    cause: anyhow::Error,
    errors: Vec<QuickstartError>,
}

/// Persist the staged working config. Shared by the one-shot and
/// commit-completion paths; logs the persist window on both.
async fn persist_staged_config(
    staged: &mut StagedQuickstartApply,
    ctx: &RunCtx,
) -> Result<(), QuickstartPersistFailure> {
    let dirty_count = staged.working.dirty_paths.len();
    let write_started = std::time::Instant::now();
    ::zeroclaw_log::record!(
        DEBUG,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Write).with_attrs(
            merge_attrs(
                ctx.base_attrs(),
                serde_json::json!({"dirty_path_count": dirty_count}),
            )
        ),
        "quickstart: persist start"
    );
    let write_result = staged.working.save_dirty().await;
    let write_ms = write_started.elapsed().as_millis() as u64;
    match &write_result {
        Ok(_) => ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Write)
                .with_outcome(::zeroclaw_log::EventOutcome::Success)
                .with_attrs(merge_attrs(
                    ctx.base_attrs(),
                    serde_json::json!({
                        "dirty_path_count": dirty_count,
                        "elapsed_ms": write_ms,
                    }),
                )),
            "quickstart: persist complete"
        ),
        Err(err) => ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Write)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(merge_attrs(
                    ctx.base_attrs(),
                    serde_json::json!({
                        "dirty_path_count": dirty_count,
                        "elapsed_ms": write_ms,
                        "error": err.to_string(),
                    }),
                )),
            "quickstart: persist failed"
        ),
    }
    write_result.map_err(|err| {
        let errors = vec![QuickstartError::for_surface(
            Some(ctx),
            QuickstartStep::Agent,
            "",
            format!("failed to persist config: {err}"),
            "cli-quickstart-error-persist-config",
            &[("err", &err.to_string())],
        )];
        QuickstartPersistFailure { cause: err, errors }
    })
}

/// Move the staged personality files into place and produce their serialized
/// outcome. Supervised Goal drain is still owned by the completion. Any
/// failure here is reported but does not unwind the
/// already-committed config; the agent is valid without the files.
fn finish_staged_apply(
    staged: StagedQuickstartApply,
    ctx: &RunCtx,
) -> (QuickstartApplyOutcome, Vec<anyhow::Error>) {
    let StagedQuickstartApply {
        working: _,
        mut staged_files,
        applied,
        surface: _,
        started,
    } = staged;
    let mut commit_errors = Vec::new();
    let causes = commit_personality_files(
        std::mem::take(&mut staged_files),
        &mut commit_errors,
        Some(ctx),
    );
    if !commit_errors.is_empty() {
        return (
            QuickstartApplyOutcome::CommittedWithSideEffectErrors {
                agent: applied,
                errors: commit_errors,
            },
            causes,
        );
    }
    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Complete)
            .with_outcome(::zeroclaw_log::EventOutcome::Success)
            .with_attrs(merge_attrs(
                ctx.base_attrs(),
                serde_json::json!({
                    "agent": applied.alias,
                    "channels": applied.channels.len(),
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                }),
            )),
        "quickstart: config and personality effects complete"
    );
    (QuickstartApplyOutcome::Applied(applied), causes)
}

pub fn record_dismissed(run_id: &str, surface: Surface, last_step: Option<QuickstartStep>) {
    let last_step_str = last_step
        .map(|s| match s {
            QuickstartStep::ModelProvider => "model_provider",
            QuickstartStep::RiskProfile => "risk_profile",
            QuickstartStep::RuntimeProfile => "runtime_profile",
            QuickstartStep::Memory => "memory",
            QuickstartStep::Channels => "channels",
            QuickstartStep::PeerGroups => "peer_groups",
            QuickstartStep::Agent => "agent",
        })
        .unwrap_or("none");
    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
            .with_attrs(::serde_json::json!({
                "quickstart.run_id": run_id,
                "quickstart.surface": surface.as_str(),
                "last_step": last_step_str,
                "dismissed": true,
            })),
        "quickstart: dismissed"
    );
}

/// `onboard_state.quickstart_completed` is false **and** no
/// `agents.*` entries exist. Returning users with existing agents
/// never see the auto-trigger even if the flag was never flipped.
pub fn should_auto_launch(config: &Config) -> bool {
    !config.onboard_state.quickstart_completed && config.agents.is_empty()
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub struct QuickstartState {
    pub quickstart_completed: bool,
    pub agents: Vec<String>,
    pub risk_profiles: Vec<String>,
    pub runtime_profiles: Vec<String>,
    /// Canonical runtime fallback used when a provider has no recommendation.
    pub default_runtime_profile: String,
    /// `<provider_type>.<alias>` refs for every configured model provider.
    pub model_providers: Vec<String>,
    /// `<channel_type>.<alias>` refs.
    pub channels: Vec<String>,
    #[serde(default)]
    pub unassigned_channels: Vec<String>,
    /// `<storage_type>.<alias>` refs.
    pub storage: Vec<String>,
    pub model_provider_types: Vec<QuickstartTypeOption>,
    pub channel_types: Vec<QuickstartTypeOption>,
    /// Risk presets from `zeroclaw_config::presets::RISK_PRESETS`.
    pub risk_presets: &'static [zeroclaw_config::presets::RiskPreset],
    /// Runtime presets from `zeroclaw_config::presets::RUNTIME_PRESETS`.
    pub runtime_presets: &'static [zeroclaw_config::presets::RuntimePreset],
    /// Memory backend snake-case kinds from `MemoryBackendKind`.
    pub memory_kinds: Vec<String>,
    /// Canonical personality filenames the Quickstart will accept.
    /// Surfaces iterate this; never hardcode the filename list.
    pub personality_files: &'static [&'static str],
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub struct QuickstartTypeOption {
    /// Canonical identifier (e.g. `"anthropic"`, `"telegram"`).
    pub kind: String,
    /// Human-readable picker label (e.g. `"Anthropic"`, `"Telegram"`).
    pub display_name: String,
    /// `true` when the entry runs locally and needs no remote
    /// credential. Channels always report `false`; providers reflect
    /// their `local` flag from `ModelProviderInfo`.
    pub local: bool,
    /// Runtime preset the daemon recommends when this provider is selected.
    /// Resolved from provider registry metadata and the canonical preset table
    /// for each state snapshot; never persisted as config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_runtime_profile: Option<String>,
}

/// Resolve a Quickstart provider-type input to the canonical config family.
///
/// The provider registry remains the source of truth for real config families.
/// Auth-provider aliases (`openai-codex`, `claude`, `google`, `grok`, ...)
/// are accepted as Quickstart conveniences and normalize to existing config
/// families. Only `openai-codex` preselects a different Quickstart auth mode.
#[must_use]
pub fn resolve_model_provider_type(type_key: &str) -> Option<(&'static str, bool)> {
    let trimmed = type_key.trim();
    if let Some(info) = zeroclaw_providers::list_model_providers()
        .into_iter()
        .find(|info| info.name.eq_ignore_ascii_case(trimmed))
    {
        return Some((info.name, false));
    }

    let provider = trimmed
        .parse::<zeroclaw_providers::auth::AuthProvider>()
        .ok()?;
    Some(match provider {
        zeroclaw_providers::auth::AuthProvider::OpenaiCodex => ("openai", true),
        zeroclaw_providers::auth::AuthProvider::Anthropic => ("anthropic", false),
        zeroclaw_providers::auth::AuthProvider::Gemini => ("gemini", false),
        zeroclaw_providers::auth::AuthProvider::Xai => ("xai", false),
    })
}

/// Build a [`QuickstartState`] snapshot from the live config.
///
/// The two `*_types` lists are populated from the canonical sources
/// (`zeroclaw_providers::list_model_providers()` for providers,
/// `cfg.channels.channels()` for channel kinds). The host restricts the
/// schema inventory to channels available in this binary.
pub fn snapshot_state(cfg: &Config, available: ChannelAvailable) -> QuickstartState {
    let model_provider_types = zeroclaw_providers::list_model_providers()
        .into_iter()
        .map(|info| QuickstartTypeOption {
            kind: info.name.to_string(),
            display_name: info.display_name.to_string(),
            local: info.local,
            default_runtime_profile: zeroclaw_providers::recommended_runtime_profile(info.name)
                .and_then(runtime_preset)
                .map(|preset| preset.preset_name.to_string()),
        })
        .collect();
    let channel_types = build_channel_type_options(&cfg.channels, available);
    let channels: Vec<_> = collect_aliased_refs(&cfg.channels)
        .into_iter()
        .filter(|reference| configured_channel_type(cfg, reference).is_some_and(available))
        .collect();
    QuickstartState {
        quickstart_completed: cfg.onboard_state.quickstart_completed,
        agents: cfg.agents.keys().cloned().collect(),
        risk_profiles: cfg.risk_profiles.keys().cloned().collect(),
        runtime_profiles: cfg.runtime_profiles.keys().cloned().collect(),
        default_runtime_profile: recommended_runtime_preset(None)
            .map(|preset| preset.preset_name.to_string())
            .unwrap_or_default(),
        model_providers: cfg.resolve_alias_source(AliasSource::ModelProviders),
        unassigned_channels: channels
            .iter()
            .filter(|ch| cfg.agent_for_channel(ch).is_none())
            .cloned()
            .collect(),
        channels,
        storage: collect_aliased_refs(&cfg.storage),
        model_provider_types,
        channel_types,
        risk_presets: zeroclaw_config::presets::RISK_PRESETS,
        runtime_presets: zeroclaw_config::presets::RUNTIME_PRESETS,
        memory_kinds: memory_kind_keys(),
        personality_files: crate::agent::personality::EDITABLE_PERSONALITY_FILES,
    }
}

/// Snake-case wire keys for every `MemoryBackendKind` variant. Exhaustive
/// match probe catches missing variants at compile time; serde produces
/// the wire key so there's no parallel mapping.
fn memory_kind_keys() -> Vec<String> {
    use zeroclaw_config::multi_agent::MemoryBackendKind as M;
    [M::Sqlite, M::Markdown, M::Postgres, M::Qdrant, M::None]
        .into_iter()
        .map(|k| {
            // Exhaustiveness guard: adding a new variant forces this match to fail
            // to compile until the contributor decides whether the new backend
            // belongs in the quickstart picker.
            match k {
                M::Sqlite | M::Markdown | M::Postgres | M::Mariadb | M::Qdrant | M::None => (),
            }
            serde_json::to_value(k)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_default()
        })
        .collect()
}

fn build_channel_type_options(
    channels_cfg: &zeroclaw_config::schema::ChannelsConfig,
    available: ChannelAvailable,
) -> Vec<QuickstartTypeOption> {
    channels_cfg
        .channels()
        .into_iter()
        .filter(|info| available(info.kind))
        .map(|info| QuickstartTypeOption {
            kind: info.kind.to_string(),
            display_name: info.name.to_string(),
            local: false,
            default_runtime_profile: None,
        })
        .collect()
}

fn resolve_channel_quickstart_type(channel_type: &str) -> (&str, bool) {
    match channel_type {
        "whatsapp-web" | "whatsapp_web" => ("whatsapp", true),
        other => (other, false),
    }
}

fn canonical_quickstart_channel_ref(reference: &str) -> Option<String> {
    let (channel_type, alias) = split_ref(reference.trim())?;
    let (config_channel_type, _) = resolve_channel_quickstart_type(channel_type);
    Some(format!("{config_channel_type}.{alias}"))
}

fn default_whatsapp_web_session_path(config: &Config, alias: &str) -> String {
    config
        .config_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join("state")
        .join("whatsapp-web")
        .join(format!("{alias}.db"))
        .to_string_lossy()
        .into_owned()
}

/// Walk the serialised form of `value` and yield `<type>.<alias>` refs
/// for every `HashMap<String, _>`-shaped subsection. Schema-driven —
/// adding a new channel or storage slot in the schema lights up here
/// for free, no code change required.
fn collect_aliased_refs<T: serde::Serialize>(value: &T) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(serde_json::Value::Object(map)) = serde_json::to_value(value) else {
        return out;
    };
    for (family, subvalue) in map {
        if let serde_json::Value::Object(entries) = subvalue {
            for alias in entries.keys() {
                out.push(format!("{family}.{alias}"));
            }
        }
    }
    out.sort();
    out
}

/// Selector kinds that the Quickstart "field shape" descriptor
/// covers. The TUI / web ask the runtime for the shape, then render
/// inputs dumbly off the response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldSection {
    ModelProvider,
    Channel,
    PeerGroup,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct FieldDescriptor {
    /// Schema-side field key (kebab-case terminal segment). The
    /// caller submits this back through [`BuilderSubmission`].
    pub key: String,
    /// Human label shown next to the input.
    pub label: String,
    /// One-line help blurb. Empty when the schema field has no doc.
    pub help: String,
    /// Wire-tag for the input control to render. Mirrors
    /// `PropKind::wire_name`.
    pub kind: zeroclaw_config::traits::PropKind,
    /// `true` for `#[secret]` fields — the modal masks input.
    pub is_secret: bool,
    /// Closed-set choices for `Enum` kind. `None` for everything else.
    pub enum_variants: Option<Vec<String>>,
    /// `true` when Quickstart treats this field as required. Currently
    /// every field returned by [`field_shape`] is required, but the
    /// flag is exposed so future additions can include optional rows.
    pub required: bool,
    /// Pre-filled default the modal should show as ghost text /
    /// initial input value. `None` when the schema has no meaningful
    /// default for this field (e.g. API keys, bot tokens).
    pub default: Option<String>,
}

/// Return the renderable field shape for a single section + type
/// combination. Walks `prop_fields()` against a synthetic config with
/// one default-instantiated entry under the requested type, then
/// filters to the per-section "essential" allowlist.
pub fn field_shape(section: FieldSection, type_key: &str) -> Vec<FieldDescriptor> {
    const SYNTHETIC_ALIAS: &str = "qs0probe";
    let (section_path, essentials, required_extras, optional_extras, codex_auth_preselected) =
        match section {
            FieldSection::ModelProvider => {
                let Some((provider_type, codex_auth_preselected)) =
                    resolve_model_provider_type(type_key)
                else {
                    return Vec::new();
                };
                (
                    format!("providers.models.{provider_type}"),
                    if provider_type == "azure" {
                        AZURE_PROVIDER_ESSENTIALS
                    } else {
                        MODEL_PROVIDER_ESSENTIALS
                    },
                    NO_ESSENTIAL_EXTRAS,
                    NO_ESSENTIAL_EXTRAS,
                    codex_auth_preselected,
                )
            }
            FieldSection::Channel => {
                let essentials = if type_key == "webhook" {
                    WEBHOOK_CHANNEL_ESSENTIALS
                } else {
                    CHANNEL_ESSENTIALS
                };
                (
                    format!("channels.{type_key}"),
                    essentials,
                    channel_required_credentials(type_key),
                    channel_optional_credentials(type_key),
                    false,
                )
            }
            FieldSection::PeerGroup => (
                "peer_groups".to_string(),
                PEER_GROUP_ESSENTIALS,
                NO_ESSENTIAL_EXTRAS,
                NO_ESSENTIAL_EXTRAS,
                false,
            ),
        };

    // A throwaway Config we can mutate freely. Inject one default
    // entry under the requested type so `prop_fields()` enumerates
    // its leaves.
    let mut probe = Config::default();
    if probe
        .create_map_key(&section_path, SYNTHETIC_ALIAS)
        .is_err()
    {
        return Vec::new();
    }
    let leaf_prefix = format!("{section_path}.{SYNTHETIC_ALIAS}.");

    let mut out = Vec::new();
    for info in probe.prop_fields() {
        let Some(field_path) = info.name.strip_prefix(&leaf_prefix) else {
            continue;
        };
        if !essentials.contains(&field_path)
            && !required_extras.contains(&field_path)
            && !optional_extras.contains(&field_path)
        {
            continue;
        }
        let default = if section_path == "channels.webhook" && field_path == "port" {
            Some(zeroclaw_config::schema::DEFAULT_WEBHOOK_CHANNEL_PORT.to_string())
        } else if info.is_secret {
            None
        } else {
            let raw = info.display_value.trim();
            if raw.is_empty() || raw == zeroclaw_config::traits::UNSET_DISPLAY {
                None
            } else {
                Some(raw.to_string())
            }
        };
        let help = if section_path == "providers.models.anthropic" && field_path == "api_key" {
            crate::i18n::get_required_cli_string("cli-quickstart-anthropic-api-key-help")
        } else {
            info.description.trim().to_string()
        };
        out.push(FieldDescriptor {
            key: field_path.to_string(),
            label: kebab_to_snake(field_path),
            help,
            kind: info.kind,
            is_secret: info.is_secret,
            enum_variants: info.enum_variants.map(|f| f()),
            // `uri` is an override-only field — operators set it only
            // when pointing at a self-hosted gateway. `api_key` is left
            // non-required because local providers (Ollama) and Codex
            // subscription auth don't need one — the runtime surfaces a clear
            // error at request time if a remote provider is missing its key.
            // Everything else in the essentials list is required to actually
            // issue a request.
            required: !optional_extras.contains(&field_path)
                && !matches!(field_path, "uri" | "api_key" | "managed_identity_client_id"),
            default,
        });
    }
    if matches!(section, FieldSection::ModelProvider)
        && let Some(provider_type) = section_path.strip_prefix("providers.models.")
        && let Some(descriptor) = auth_mode_descriptor(provider_type, codex_auth_preselected)
    {
        out.push(descriptor);
    }
    out.sort_by_key(|d| {
        essentials
            .iter()
            .position(|k| *k == d.key.as_str())
            .unwrap_or(usize::MAX)
    });
    out
}

/// Essentials per section kind. Kept in one place so adding a
/// provider type or channel kind lights up Quickstart for free,
/// while keeping the modal focused on what an agent cannot start
/// without. `model` comes last for model providers: the model catalog
/// is listed from the endpoint and credentials asked before it.
const MODEL_PROVIDER_ESSENTIALS: &[&str] = &[QUICKSTART_AUTH_MODE_FIELD, "api_key", "uri", "model"];
const AZURE_PROVIDER_ESSENTIALS: &[&str] = &[
    "auth_method",
    "api_key",
    "managed_identity_client_id",
    "resource",
    "deployment",
    "model",
];
const CHANNEL_ESSENTIALS: &[&str] = &["bot_token", "token", "webhook_url", "allowed_users"];
const WEBHOOK_CHANNEL_ESSENTIALS: &[&str] = &[
    "bot_token",
    "token",
    "webhook_url",
    "allowed_users",
    "port",
    "secret",
];
const PEER_GROUP_ESSENTIALS: &[&str] = &["channel", "external_peers", "agents", "ignore"];

const NO_ESSENTIAL_EXTRAS: &[&str] = &[];

/// Required credential leaves for a channel family. This is the same list
/// `Config::validate` reads, so Quickstart cannot advertise a different set
/// from the one config validation enforces.
fn channel_required_credentials(channel_type: &str) -> &'static [&'static str] {
    zeroclaw_config::schema::CHANNEL_REQUIRED_CREDENTIALS
        .iter()
        .find_map(|(kind, fields)| (*kind == channel_type).then_some(*fields))
        .unwrap_or(NO_ESSENTIAL_EXTRAS)
}

/// Optional fields Quickstart should still collect (regional choice,
/// alternative Matrix auth modes). Not required individually.
fn channel_optional_credentials(channel_type: &str) -> &'static [&'static str] {
    zeroclaw_config::schema::CHANNEL_OPTIONAL_CREDENTIALS
        .iter()
        .find_map(|(kind, fields)| (*kind == channel_type).then_some(*fields))
        .unwrap_or(NO_ESSENTIAL_EXTRAS)
}

const QUICKSTART_AUTH_MODE_FIELD: &str = "auth_mode";
const QUICKSTART_AUTH_MODE_API_KEY: &str = "api_key";
const QUICKSTART_AUTH_MODE_CODEX: &str = "codex";
const QUICKSTART_AUTH_MODE_SETUP_TOKEN: &str = "setup_token";
const QUICKSTART_OPENAI_AUTH_MODES: &[&str] =
    &[QUICKSTART_AUTH_MODE_API_KEY, QUICKSTART_AUTH_MODE_CODEX];
const QUICKSTART_ANTHROPIC_AUTH_MODES: &[&str] = &[
    QUICKSTART_AUTH_MODE_API_KEY,
    QUICKSTART_AUTH_MODE_SETUP_TOKEN,
];

fn auth_modes_for(provider_type: &str) -> Option<&'static [&'static str]> {
    match provider_type {
        "openai" => Some(QUICKSTART_OPENAI_AUTH_MODES),
        "anthropic" => Some(QUICKSTART_ANTHROPIC_AUTH_MODES),
        _ => None,
    }
}

fn auth_mode_descriptor(
    provider_type: &str,
    codex_auth_preselected: bool,
) -> Option<FieldDescriptor> {
    let modes = auth_modes_for(provider_type)?;
    let (label_key, help_key) = match provider_type {
        "openai" => (
            "cli-quickstart-openai-auth-mode-label",
            "cli-quickstart-openai-auth-mode-help",
        ),
        "anthropic" => (
            "cli-quickstart-anthropic-auth-mode-label",
            "cli-quickstart-anthropic-auth-mode-help",
        ),
        _ => return None,
    };
    let default = if provider_type == "openai" && codex_auth_preselected {
        QUICKSTART_AUTH_MODE_CODEX
    } else {
        QUICKSTART_AUTH_MODE_API_KEY
    };
    Some(FieldDescriptor {
        key: QUICKSTART_AUTH_MODE_FIELD.to_string(),
        label: crate::i18n::get_required_cli_string(label_key),
        help: crate::i18n::get_required_cli_string(help_key),
        kind: zeroclaw_config::traits::PropKind::Enum,
        is_secret: false,
        enum_variants: Some(modes.iter().map(|mode| (*mode).to_string()).collect()),
        required: true,
        default: Some(default.to_string()),
    })
}

// Both WhatsApp transports share the persisted family. The saved instance,
// not the spelling of a submitted reference, determines its backend.
fn configured_channel_type<'a>(config: &Config, reference: &'a str) -> Option<&'a str> {
    let (family, alias) = split_ref(reference)?;
    let (family, _) = resolve_channel_quickstart_type(family);
    if family == "whatsapp"
        && config
            .channels
            .whatsapp
            .get(alias)
            .is_some_and(|entry| entry.backend_type() == "web")
    {
        Some("whatsapp-web")
    } else {
        Some(family)
    }
}

fn check_channel_availability(
    config: &Config,
    submission: &BuilderSubmission,
    available: ChannelAvailable,
    errors: &mut Vec<QuickstartError>,
    ctx: Option<&RunCtx>,
) {
    let mut check = |kind: &str, field: String| {
        if !kind.is_empty() && !available(kind) {
            errors.push(QuickstartError::for_surface(
                ctx,
                QuickstartStep::Channels,
                field,
                format!("channel type `{kind}` is not compiled into this binary"),
                "cli-quickstart-error-channel-not-compiled",
                &[("kind", kind)],
            ));
        }
    };
    let mut fresh_refs = std::collections::HashSet::new();
    for (idx, choice) in submission.channels.iter().enumerate() {
        match choice {
            SelectorChoice::Fresh(entry) => {
                let kind = entry.channel_type.trim();
                check(kind, format!("channels[{idx}].channel_type"));
                if !submission.peer_groups.is_empty() {
                    let (family, _) = resolve_channel_quickstart_type(kind);
                    fresh_refs.insert(format!("{family}.{}", entry.alias.trim()));
                }
            }
            SelectorChoice::Existing(reference) => {
                if let Some(kind) = configured_channel_type(config, reference) {
                    check(kind, format!("channels[{idx}]"));
                }
            }
        }
    }
    for (idx, group) in submission.peer_groups.iter().enumerate() {
        let Some(reference) = canonical_quickstart_channel_ref(&group.channel) else {
            continue;
        };
        // Saved instances determine the backend. Fresh instances were checked
        // above, before WhatsApp Web and Cloud collapse to the same family.
        let Some((family, alias)) = split_ref(&reference) else {
            continue;
        };
        let kind = if channel_exists(config, family, alias) {
            configured_channel_type(config, &reference)
        } else if fresh_refs.contains(&reference) {
            None
        } else {
            split_ref(group.channel.trim()).map(|(kind, _)| kind)
        };
        if let Some(kind) = kind {
            check(kind, format!("peer_groups[{idx}].channel"));
        }
    }
}

fn apply_into(
    config: &mut Config,
    submission: &BuilderSubmission,
    available: ChannelAvailable,
    staged_files: &mut Vec<StagedPersonalityWrite>,
    errors: &mut Vec<QuickstartError>,
    ctx: Option<&RunCtx>,
) -> Option<AppliedAgent> {
    check_channel_availability(config, submission, available, errors, ctx);
    if !errors.is_empty()
        || !validate_runtime_profile_choice(config, &submission.runtime_profile, errors, ctx)
    {
        return None;
    }
    let provider_ref = apply_model_provider(config, &submission.model_provider, errors, ctx)?;
    emit_selector_pick(
        ctx,
        "model_provider",
        selector_mode(&submission.model_provider),
        &provider_ref,
    );

    let risk_alias = apply_named_preset(
        config,
        &submission.risk_profile,
        QuickstartStep::RiskProfile,
        risk_preset_keys,
        write_risk_preset,
        errors,
        ctx,
    )?;
    emit_selector_pick(
        ctx,
        "risk_profile",
        selector_mode(&submission.risk_profile),
        &risk_alias,
    );

    let runtime_alias = apply_named_preset(
        config,
        &submission.runtime_profile,
        QuickstartStep::RuntimeProfile,
        runtime_preset_keys,
        write_runtime_preset,
        errors,
        ctx,
    )?;
    emit_selector_pick(
        ctx,
        "runtime_profile",
        selector_mode(&submission.runtime_profile),
        &runtime_alias,
    );

    let memory_backend = apply_memory(config, &submission.memory, errors, ctx)?;
    emit_selector_pick(
        ctx,
        "memory",
        selector_mode(&submission.memory),
        &memory_backend,
    );

    let channel_refs = apply_channels(config, &submission.channels, errors, ctx);
    if let Some(ctx) = ctx {
        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(
                merge_attrs(
                    ctx.base_attrs(),
                    serde_json::json!({
                        "selector": "channels",
                        "count": channel_refs.len(),
                    }),
                )
            ),
            "quickstart: selector channels"
        );
    }

    if !errors.is_empty() {
        return None;
    }
    let alias = apply_agent(
        config,
        &submission.agent,
        &provider_ref,
        &risk_alias,
        &runtime_alias,
        &channel_refs,
        errors,
        ctx,
    )?;
    emit_selector_pick(ctx, "agent", "create_new", &alias);

    let peer_group_refs =
        apply_peer_groups(config, &submission.peer_groups, &channel_refs, errors, ctx);
    if let Some(ctx) = ctx {
        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(
                merge_attrs(
                    ctx.base_attrs(),
                    serde_json::json!({
                        "selector": "peer_groups",
                        "count": peer_group_refs.len(),
                    }),
                )
            ),
            "quickstart: selector peer_groups"
        );
    }

    apply_personality_files(
        config,
        &alias,
        &submission.agent.personality_files,
        staged_files,
        errors,
        ctx,
    );

    materialize_default_skills_bundle(config);

    if !errors.is_empty() {
        return None;
    }

    Some(AppliedAgent {
        alias,
        model_provider: provider_ref,
        risk_profile: risk_alias,
        runtime_profile: runtime_alias,
        channels: channel_refs,
        memory_backend,
    })
}

fn validate_runtime_profile_choice(
    config: &Config,
    choice: &SelectorChoice<String>,
    errors: &mut Vec<QuickstartError>,
    ctx: Option<&RunCtx>,
) -> bool {
    let message = match choice {
        SelectorChoice::Existing(alias) if !config.runtime_profiles.contains_key(alias) => {
            Some(QuickstartError::for_surface(
                ctx,
                QuickstartStep::RuntimeProfile,
                "",
                format!("no `{alias}` profile configured"),
                "cli-quickstart-error-no-profile",
                &[("alias", alias)],
            ))
        }
        SelectorChoice::Fresh(preset_name) if runtime_preset(preset_name).is_none() => {
            Some(QuickstartError::new(
                QuickstartStep::RuntimeProfile,
                "",
                format!("unknown runtime preset `{preset_name}`"),
            ))
        }
        _ => None,
    };
    if let Some(error) = message {
        errors.push(error);
        false
    } else {
        true
    }
}

/// Surface representation of a selector's submission mode for
/// observability. We never inspect the wrapped value here — only
/// whether the user picked an existing alias or created fresh.
fn selector_mode<T>(choice: &SelectorChoice<T>) -> &'static str {
    match choice {
        SelectorChoice::Existing(_) => "use_existing",
        SelectorChoice::Fresh(_) => "create_new",
    }
}

fn emit_selector_pick(ctx: Option<&RunCtx>, selector: &str, mode: &str, value: &str) {
    let Some(ctx) = ctx else { return };
    ::zeroclaw_log::record!(
        DEBUG,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(
            merge_attrs(
                ctx.base_attrs(),
                serde_json::json!({
                    "selector": selector,
                    "mode": mode,
                    "value": value,
                }),
            )
        ),
        "quickstart: selector pick"
    );
}

// ── Model provider ─────────────────────────────────────────────────

/// Quickstart enrichment is best-effort and runs inline with the apply RPC,
/// so it owns a short deadline instead of changing the shared provider helper's
/// contract for interactive gateway and doctor callers.
const CONTEXT_WINDOW_FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

async fn fetch_quickstart_context_window(
    provider_type: &str,
    provider_config: &zeroclaw_config::schema::ModelProviderConfig,
) -> Option<usize> {
    tokio::time::timeout(
        CONTEXT_WINDOW_FETCH_TIMEOUT,
        zeroclaw_providers::fetch_context_window(provider_type, provider_config),
    )
    .await
    .ok()
    .flatten()
}

fn apply_model_provider(
    config: &mut Config,
    choice: &SelectorChoice<ModelProviderChoice>,
    errors: &mut Vec<QuickstartError>,
    ctx: Option<&RunCtx>,
) -> Option<String> {
    match choice {
        SelectorChoice::Existing(reference) => {
            let (family, alias) = match split_ref(reference) {
                Some(parts) => parts,
                None => {
                    errors.push(QuickstartError::for_surface(
                        ctx,
                        QuickstartStep::ModelProvider,
                        "",
                        format!("`{reference}` is not a `<type>.<alias>` reference"),
                        "cli-quickstart-error-not-type-alias-ref",
                        &[("reference", reference)],
                    ));
                    return None;
                }
            };
            if config.providers.models.find(family, alias).is_none() {
                let path = format!("providers.models.{family}.{alias}");
                errors.push(QuickstartError::for_surface(
                    ctx,
                    QuickstartStep::ModelProvider,
                    "",
                    format!("no `{path}` configured"),
                    "cli-quickstart-error-no-configured-path",
                    &[("path", &path)],
                ));
                return None;
            }
            Some(reference.clone())
        }
        SelectorChoice::Fresh(choice) => {
            if choice.provider_type.trim().is_empty()
                || choice.alias.trim().is_empty()
                || choice.model.trim().is_empty()
            {
                errors.push(QuickstartError::for_surface(
                    ctx,
                    QuickstartStep::ModelProvider,
                    "",
                    "provider type, alias, and model are required",
                    "cli-quickstart-error-provider-required",
                    &[],
                ));
                return None;
            }
            // Canonicalize the provider type against the registry. The picker
            // offers canonical `info.name` keys, but a hand-typed or
            // whitespace-padded value (e.g. "llamacpp ", "llama.cpp") would
            // otherwise reach `create_map_key` verbatim and fail with a cryptic
            // "no map-keyed/list section" because the family key doesn't match.
            // `openai-codex` is accepted as a convenience input alias and
            // normalizes to the existing `openai` config family.
            let Some((provider_type, codex_alias_requested)) =
                resolve_model_provider_type(&choice.provider_type)
            else {
                errors.push(QuickstartError::for_surface(
                    ctx,
                    QuickstartStep::ModelProvider,
                    "provider_type",
                    format!(
                        "unknown model provider type `{}` — pick one from the provider list",
                        choice.provider_type.trim()
                    ),
                    "cli-quickstart-error-unknown-provider-type",
                    &[("provider", choice.provider_type.trim())],
                ));
                return None;
            };
            let default_auth_mode = if codex_alias_requested {
                QUICKSTART_AUTH_MODE_CODEX
            } else {
                QUICKSTART_AUTH_MODE_API_KEY
            };
            let auth_mode = choice
                .fields
                .get(QUICKSTART_AUTH_MODE_FIELD)
                .map(|value| value.trim().to_ascii_lowercase())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| default_auth_mode.to_string());
            if let Some(allowed_modes) = auth_modes_for(provider_type)
                && !allowed_modes.contains(&auth_mode.as_str())
            {
                let (provider_name, error_key) = if provider_type == "openai" {
                    ("OpenAI", "cli-quickstart-error-unknown-openai-auth-mode")
                } else {
                    (
                        "Anthropic",
                        "cli-quickstart-error-unknown-anthropic-auth-mode",
                    )
                };
                let expected = allowed_modes
                    .iter()
                    .map(|mode| format!("`{mode}`"))
                    .collect::<Vec<_>>()
                    .join(" or ");
                errors.push(QuickstartError::for_surface(
                    ctx,
                    QuickstartStep::ModelProvider,
                    QUICKSTART_AUTH_MODE_FIELD,
                    format!("unknown {provider_name} auth mode `{auth_mode}` — pick {expected}"),
                    error_key,
                    &[("mode", &auth_mode)],
                ));
                return None;
            }
            if config
                .providers
                .models
                .find(provider_type, &choice.alias)
                .is_some()
            {
                let alias_ref = format!("{}.{}", provider_type, choice.alias);
                errors.push(QuickstartError::for_surface(
                    ctx,
                    QuickstartStep::ModelProvider,
                    "alias",
                    format!("alias `{alias_ref}` already exists"),
                    "cli-quickstart-error-alias-exists",
                    &[("alias", &alias_ref)],
                ));
                return None;
            }
            let codex_auth = provider_type == "openai" && auth_mode == QUICKSTART_AUTH_MODE_CODEX;
            let prefix = format!("providers.models.{}.{}", provider_type, choice.alias);
            if let Err(err) = config.create_map_key(
                &format!("providers.models.{}", provider_type),
                &choice.alias,
            ) {
                errors.push(QuickstartError::new(
                    QuickstartStep::ModelProvider,
                    "provider_type",
                    err.to_string(),
                ));
                return None;
            }
            if let Err(err) = config.set_prop_persistent(&format!("{prefix}.model"), &choice.model)
            {
                errors.push(QuickstartError::new(
                    QuickstartStep::ModelProvider,
                    "model",
                    err.to_string(),
                ));
                return None;
            }
            if codex_auth {
                if let Err(err) = config
                    .set_prop_persistent(&format!("{prefix}.wire_api"), WireApi::Responses.as_str())
                {
                    errors.push(QuickstartError::new(
                        QuickstartStep::ModelProvider,
                        "wire_api",
                        err.to_string(),
                    ));
                    return None;
                }
                if let Err(err) =
                    config.set_prop_persistent(&format!("{prefix}.requires_openai_auth"), "true")
                {
                    errors.push(QuickstartError::new(
                        QuickstartStep::ModelProvider,
                        "requires_openai_auth",
                        err.to_string(),
                    ));
                    return None;
                }
            }
            // Round-trip every field the surface echoed back. Keys are
            // whatever `field_shape()` emitted — the daemon authored
            // them, so it knows where they go.
            let mut entries: Vec<(&String, &String)> = choice.fields.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            for (key, value) in entries {
                if key == QUICKSTART_AUTH_MODE_FIELD {
                    continue;
                }
                if codex_auth
                    && matches!(
                        key.as_str(),
                        "api_key" | "wire_api" | "requires_openai_auth"
                    )
                {
                    continue;
                }
                if value.is_empty() {
                    continue;
                }
                if let Err(err) = config.set_prop_persistent(&format!("{prefix}.{key}"), value) {
                    errors.push(QuickstartError::new(
                        QuickstartStep::ModelProvider,
                        zeroclaw_config::helpers::kebab_to_snake(key),
                        err.to_string(),
                    ));
                    return None;
                }
            }
            if provider_type == "azure"
                && let Some(profile) = config.providers.models.azure.get(&choice.alias)
                && let Err(err) = profile.validate_auth(&choice.alias)
            {
                let err = err.to_string();
                errors.push(QuickstartError::for_surface(
                    ctx,
                    QuickstartStep::ModelProvider,
                    "",
                    format!("Azure authentication config rejected before persistence: {err}"),
                    "cli-quickstart-error-auth-validation",
                    &[("err", &err)],
                ));
                return None;
            }
            // Auto-populate context_window from provider's /models endpoint if supported.
            // Silently ignores failures (falls back to config default).
            // Only runs on multi-threaded Tokio runtime (actual CLI), not single-threaded test runtime.
            let provider_config = zeroclaw_config::schema::ModelProviderConfig {
                model: Some(choice.model.clone()),
                uri: config.get_prop(&format!("{prefix}.uri")).ok(),
                api_key: choice
                    .fields
                    .get("api_key")
                    .and_then(|v| if v.is_empty() { None } else { Some(v.clone()) }),
                ..Default::default()
            };
            if tokio::runtime::Handle::try_current()
                .map(|h| {
                    matches!(
                        h.runtime_flavor(),
                        tokio::runtime::RuntimeFlavor::MultiThread
                    )
                })
                .unwrap_or(false)
                && let Some(ctx) = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(fetch_quickstart_context_window(
                        provider_type,
                        &provider_config,
                    ))
                })
            {
                let _ = config
                    .set_prop_persistent(&format!("{prefix}.context_window"), &ctx.to_string());
            }
            Some(format!("{}.{}", provider_type, choice.alias))
        }
    }
}

// ── Risk / Runtime presets ─────────────────────────────────────────

fn apply_named_preset<K, W>(
    config: &mut Config,
    choice: &SelectorChoice<String>,
    step: QuickstartStep,
    list_existing: K,
    write_preset: W,
    errors: &mut Vec<QuickstartError>,
    ctx: Option<&RunCtx>,
) -> Option<String>
where
    K: Fn(&Config) -> Vec<String>,
    W: Fn(&mut Config, &str) -> Result<String, String>,
{
    match choice {
        SelectorChoice::Existing(alias) => {
            if list_existing(config).iter().any(|a| a == alias) {
                Some(alias.clone())
            } else {
                errors.push(QuickstartError::for_surface(
                    ctx,
                    step,
                    "",
                    format!("no `{alias}` profile configured"),
                    "cli-quickstart-error-no-profile",
                    &[("alias", alias)],
                ));
                None
            }
        }
        SelectorChoice::Fresh(preset_name) => match write_preset(config, preset_name) {
            Ok(alias) => Some(alias),
            Err(msg) => {
                errors.push(QuickstartError::new(step, "", msg));
                None
            }
        },
    }
}

fn risk_preset_keys(config: &Config) -> Vec<String> {
    config.risk_profiles.keys().cloned().collect()
}

fn runtime_preset_keys(config: &Config) -> Vec<String> {
    config.runtime_profiles.keys().cloned().collect()
}

fn write_risk_preset(config: &mut Config, preset_name: &str) -> Result<String, String> {
    let preset =
        risk_preset(preset_name).ok_or_else(|| format!("unknown risk preset `{preset_name}`"))?;
    // Existing block wins — never clobber a user-customised `[risk-profiles.<name>]`
    // that happens to share a preset name.
    if config.risk_profiles.contains_key(preset.preset_name) {
        return Ok(preset.preset_name.to_string());
    }
    config
        .create_map_key("risk_profiles", preset.preset_name)
        .map_err(|e| e.to_string())?;
    config
        .risk_profiles
        .insert(preset.preset_name.to_string(), (preset.values)());
    config.mark_dirty(&format!("risk_profiles.{}", preset.preset_name));
    Ok(preset.preset_name.to_string())
}

fn write_runtime_preset(config: &mut Config, preset_name: &str) -> Result<String, String> {
    let preset = runtime_preset(preset_name)
        .ok_or_else(|| format!("unknown runtime preset `{preset_name}`"))?;
    // Existing block wins — same rule as `write_risk_preset`.
    if config.runtime_profiles.contains_key(preset.preset_name) {
        return Ok(preset.preset_name.to_string());
    }
    config
        .create_map_key("runtime_profiles", preset.preset_name)
        .map_err(|e| e.to_string())?;
    config
        .runtime_profiles
        .insert(preset.preset_name.to_string(), (preset.values)());
    config.mark_dirty(&format!("runtime_profiles.{}", preset.preset_name));
    Ok(preset.preset_name.to_string())
}

// ── Memory ─────────────────────────────────────────────────────────

fn apply_memory(
    config: &mut Config,
    choice: &SelectorChoice<MemoryChoice>,
    errors: &mut Vec<QuickstartError>,
    ctx: Option<&RunCtx>,
) -> Option<String> {
    match choice {
        SelectorChoice::Existing(reference) => {
            let (family, alias) = match split_ref(reference) {
                Some(parts) => parts,
                None => {
                    errors.push(QuickstartError::for_surface(
                        ctx,
                        QuickstartStep::Memory,
                        "",
                        format!("`{reference}` is not a `<type>.<alias>` reference"),
                        "cli-quickstart-error-not-type-alias-ref",
                        &[("reference", reference)],
                    ));
                    return None;
                }
            };
            if !storage_has_ref(config, reference) {
                let path = format!("storage.{family}.{alias}");
                errors.push(QuickstartError::for_surface(
                    ctx,
                    QuickstartStep::Memory,
                    "",
                    format!("no `{path}` configured"),
                    "cli-quickstart-error-no-configured-path",
                    &[("path", &path)],
                ));
                return None;
            }
            if let Err(err) = config.set_prop_persistent("memory.backend", reference) {
                errors.push(QuickstartError::new(
                    QuickstartStep::Memory,
                    "backend",
                    err.to_string(),
                ));
                return None;
            }
            Some(reference.clone())
        }
        SelectorChoice::Fresh(kind) => {
            let kind_name = serde_json::to_value(kind)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| format!("{kind:?}").to_lowercase());
            if matches!(kind, MemoryChoice::None) {
                if let Err(err) = config.set_prop_persistent("memory.backend", "none") {
                    errors.push(QuickstartError::new(
                        QuickstartStep::Memory,
                        "backend",
                        err.to_string(),
                    ));
                    return None;
                }
                return Some("none".to_string());
            }
            let backend_ref = format!("{kind_name}.{kind_name}");
            let parent_path = format!("storage.{kind_name}");
            if let Err(err) = config.create_map_key(&parent_path, &kind_name) {
                errors.push(QuickstartError::new(
                    QuickstartStep::Memory,
                    "",
                    err.to_string(),
                ));
                return None;
            }
            if let Err(err) = config.set_prop_persistent("memory.backend", &backend_ref) {
                errors.push(QuickstartError::new(
                    QuickstartStep::Memory,
                    "backend",
                    err.to_string(),
                ));
                return None;
            }
            Some(backend_ref)
        }
    }
}

// ── Channels ───────────────────────────────────────────────────────

fn usable_quickstart_value(value: &str) -> Option<&str> {
    let value = value.trim();
    (!zeroclaw_config::traits::is_unset_display_value(value)).then_some(value)
}

fn apply_channels(
    config: &mut Config,
    channels: &[SelectorChoice<ChannelQuickStart>],
    errors: &mut Vec<QuickstartError>,
    ctx: Option<&RunCtx>,
) -> Vec<String> {
    let mut refs = Vec::with_capacity(channels.len());
    for (idx, ch) in channels.iter().enumerate() {
        match ch {
            SelectorChoice::Existing(reference) => {
                if let Some((family, alias)) = split_ref(reference) {
                    if !channel_exists(config, family, alias) {
                        let path = format!("channels.{family}.{alias}");
                        errors.push(QuickstartError::for_surface(
                            ctx,
                            QuickstartStep::Channels,
                            format!("channels[{idx}]"),
                            format!("no `{path}` configured"),
                            "cli-quickstart-error-no-configured-path",
                            &[("path", &path)],
                        ));
                        continue;
                    }
                    // Existing channel already bound to a different agent
                    // cannot be re-used — one channel, one agent invariant.
                    if let Some(owner) = config.agent_for_channel(reference) {
                        errors.push(QuickstartError::for_surface(
                            ctx,
                            QuickstartStep::Channels,
                            format!("channels[{idx}]"),
                            format!("channel `{reference}` is already bound to agent `{owner}`"),
                            "cli-quickstart-error-channel-bound",
                            &[("reference", reference), ("owner", owner)],
                        ));
                        continue;
                    }
                    if family == "webhook"
                        && !validate_enabled_webhook_port(config, alias, idx, errors, ctx)
                    {
                        continue;
                    }
                    refs.push(reference.clone());
                } else {
                    errors.push(QuickstartError::for_surface(
                        ctx,
                        QuickstartStep::Channels,
                        format!("channels[{idx}]"),
                        format!("`{reference}` is not a `<type>.<alias>` reference"),
                        "cli-quickstart-error-not-type-alias-ref",
                        &[("reference", reference)],
                    ));
                }
            }
            SelectorChoice::Fresh(entry) => {
                let submitted_channel_type = entry.channel_type.trim();
                let alias = entry.alias.trim();
                if submitted_channel_type.is_empty() || alias.is_empty() {
                    errors.push(QuickstartError::for_surface(
                        ctx,
                        QuickstartStep::Channels,
                        format!("channels[{idx}]"),
                        "channel type and alias are required",
                        "cli-quickstart-error-channel-required",
                        &[],
                    ));
                    continue;
                }
                let (config_channel_type, is_whatsapp_web) =
                    resolve_channel_quickstart_type(submitted_channel_type);
                if channel_exists(config, config_channel_type, alias) {
                    let alias_ref = format!("{config_channel_type}.{alias}");
                    errors.push(QuickstartError::for_surface(
                        ctx,
                        QuickstartStep::Channels,
                        format!("channels[{idx}].alias"),
                        format!("alias `{alias_ref}` already exists"),
                        "cli-quickstart-error-alias-exists",
                        &[("alias", &alias_ref)],
                    ));
                    continue;
                }
                let advertised: std::collections::HashSet<String> =
                    field_shape(FieldSection::Channel, &entry.channel_type)
                        .into_iter()
                        .map(|field| field.key)
                        .collect();
                if let Some(key) = entry
                    .fields
                    .keys()
                    .filter(|key| !advertised.contains(*key))
                    .min()
                {
                    errors.push(QuickstartError::for_surface(
                        ctx,
                        QuickstartStep::Channels,
                        format!("channels[{idx}].fields.{key}"),
                        format!("channel field `{key}` is not available in Quickstart"),
                        "cli-quickstart-error-channel-field-not-advertised",
                        &[("field", key.as_str())],
                    ));
                    continue;
                }
                let channel_reference = format!("{config_channel_type}.{alias}");
                let missing: Vec<&'static str> = channel_required_credentials(config_channel_type)
                    .iter()
                    .copied()
                    .filter(|field| {
                        entry
                            .fields
                            .get(*field)
                            .and_then(|value| usable_quickstart_value(value))
                            .is_none()
                    })
                    .collect();
                if !missing.is_empty() {
                    for missing in missing {
                        errors.push(QuickstartError::for_surface(
                            ctx,
                            QuickstartStep::Channels,
                            format!("channels[{idx}].fields.{missing}"),
                            format!("channel `{channel_reference}` requires `{missing}`"),
                            "cli-quickstart-error-channel-credentials-required",
                            &[
                                ("reference", channel_reference.as_str()),
                                ("field", missing),
                            ],
                        ));
                    }
                    continue;
                }
                if config_channel_type == "matrix" {
                    let has = |field: &str| {
                        entry
                            .fields
                            .get(field)
                            .and_then(|value| usable_quickstart_value(value))
                            .is_some()
                    };
                    let has_token = has("access_token");
                    let has_password_login = has("user_id") && has("password");
                    if !has_token && !has_password_login {
                        errors.push(QuickstartError::for_surface(
                            ctx,
                            QuickstartStep::Channels,
                            format!("channels[{idx}].fields.access_token"),
                            "Matrix requires an access token, or both a user ID and password",
                            "cli-quickstart-error-matrix-auth-required",
                            &[],
                        ));
                        continue;
                    }
                }
                if config_channel_type == "webhook"
                    && entry
                        .fields
                        .get("secret")
                        .and_then(|value| usable_quickstart_value(value))
                        .is_none()
                {
                    errors.push(QuickstartError::for_surface(
                        ctx,
                        QuickstartStep::Channels,
                        format!("channels[{idx}].fields.secret"),
                        "webhook secret is required",
                        "cli-quickstart-error-webhook-secret-required",
                        &[],
                    ));
                    continue;
                }
                let mut staged = config.clone();
                if let Err(err) =
                    staged.create_map_key(&format!("channels.{config_channel_type}"), alias)
                {
                    errors.push(QuickstartError::new(
                        QuickstartStep::Channels,
                        format!("channels[{idx}].channel_type"),
                        err.to_string(),
                    ));
                    continue;
                }
                let prefix = format!("channels.{config_channel_type}.{alias}");
                if config_channel_type == "webhook"
                    && entry
                        .fields
                        .get("port")
                        .and_then(|value| usable_quickstart_value(value))
                        .is_none()
                    && let Err(err) = staged.set_prop_persistent(
                        &format!("{prefix}.port"),
                        &zeroclaw_config::schema::DEFAULT_WEBHOOK_CHANNEL_PORT.to_string(),
                    )
                {
                    errors.push(QuickstartError::new(
                        QuickstartStep::Channels,
                        format!("channels[{idx}].fields.port"),
                        err.to_string(),
                    ));
                    continue;
                }
                let mut fields: Vec<_> = entry
                    .fields
                    .iter()
                    .filter_map(|(key, value)| {
                        usable_quickstart_value(value).map(|value| (key, value))
                    })
                    .collect();
                fields.sort_by_key(|(left, _)| *left);

                let mut failed = false;
                for (key, value) in fields {
                    if let Err(err) = staged.set_prop_persistent(&format!("{prefix}.{key}"), value)
                    {
                        errors.push(QuickstartError::new(
                            QuickstartStep::Channels,
                            format!("channels[{idx}].fields.{key}"),
                            err.to_string(),
                        ));
                        failed = true;
                        break;
                    }
                }
                if !failed && is_whatsapp_web {
                    let default_path = default_whatsapp_web_session_path(config, alias);
                    if let Err(err) =
                        staged.set_prop_persistent(&format!("{prefix}.session_path"), &default_path)
                    {
                        errors.push(QuickstartError::new(
                            QuickstartStep::Channels,
                            format!("channels[{idx}].channel_type"),
                            err.to_string(),
                        ));
                        failed = true;
                    }
                }
                if !failed
                    && let Err(err) =
                        staged.set_prop_persistent(&format!("{prefix}.enabled"), "true")
                {
                    errors.push(QuickstartError::new(
                        QuickstartStep::Channels,
                        format!("channels[{idx}].fields.enabled"),
                        err.to_string(),
                    ));
                    failed = true;
                }
                if !failed
                    && config_channel_type == "webhook"
                    && !validate_enabled_webhook_port(&staged, alias, idx, errors, ctx)
                {
                    failed = true;
                }
                if !failed
                    && config_channel_type == "telegram"
                    && let Some(telegram) = staged.channels.telegram.get(alias)
                    && let Err(err) = telegram.validate_bot_token(alias)
                {
                    let structured =
                        zeroclaw_config::api_error::ConfigApiError::from_validation(err);
                    let terminal = structured
                        .path
                        .as_deref()
                        .and_then(|path| path.rsplit('.').next())
                        .unwrap_or("credential");
                    errors.push(QuickstartError::for_surface(
                        ctx,
                        QuickstartStep::Channels,
                        format!("channels[{idx}].fields.{terminal}"),
                        structured.message,
                        "cli-quickstart-error-channel-token-required",
                        &[],
                    ));
                    failed = true;
                }
                if !failed
                    && config_channel_type == "discord"
                    && let Some(discord) = staged.channels.discord.get(alias)
                    && let Err(err) = discord.validate_bot_token(alias)
                {
                    let structured =
                        zeroclaw_config::api_error::ConfigApiError::from_validation(err);
                    let terminal = structured
                        .path
                        .as_deref()
                        .and_then(|path| path.rsplit('.').next())
                        .unwrap_or("credential");
                    errors.push(QuickstartError::for_surface(
                        ctx,
                        QuickstartStep::Channels,
                        format!("channels[{idx}].fields.{terminal}"),
                        structured.message,
                        "cli-quickstart-error-channel-token-required",
                        &[],
                    ));
                    failed = true;
                }
                if failed {
                    continue;
                }
                *config = staged;
                refs.push(format!("{config_channel_type}.{alias}"));
            }
        }
    }
    refs
}

fn channel_exists(config: &Config, channel_type: &str, alias: &str) -> bool {
    let probe = format!("channels.{channel_type}.{alias}.enabled");
    config.get_prop(&probe).is_ok()
}

/// Validate one enabled webhook selection against the complete staged config.
///
/// Both fresh and existing selectors pass through this boundary so choosing a
/// preconfigured webhook cannot bypass the same-port rule enforced while a new
/// alias is staged. Returns `true` for disabled aliases because they do not
/// start listeners.
fn validate_enabled_webhook_port(
    config: &Config,
    alias: &str,
    index: usize,
    errors: &mut Vec<QuickstartError>,
    ctx: Option<&RunCtx>,
) -> bool {
    let Some(webhook) = config.channels.webhook.get(alias) else {
        return true;
    };
    if !webhook.enabled {
        return true;
    }
    let port = webhook.port;
    let Some(other) = conflicting_enabled_webhook_alias(config, alias, port).map(str::to_string)
    else {
        return true;
    };
    let port_text = port.to_string();
    errors.push(QuickstartError::for_surface(
        ctx,
        QuickstartStep::Channels,
        format!("channels[{index}].fields.port"),
        format!(
            "webhook port {port_text} is already used by enabled webhook `{other}` — each enabled webhook needs its own port"
        ),
        "cli-quickstart-error-webhook-port-conflict",
        &[("port", port_text.as_str()), ("alias", other.as_str())],
    ));
    false
}

/// Find an already-enabled webhook alias that would claim `port`.
///
/// The webhook listener binds `0.0.0.0:<port>` — [`WebhookConfig`] has no
/// host/interface knob — so the port alone identifies the listen address and
/// two enabled aliases sharing one are guaranteed to collide at bind time.
/// Disabled aliases never start a listener, so they never conflict.
///
/// `config` here is the *staged* post-apply config, so this sees both aliases
/// already persisted and the fresh aliases staged earlier in the same
/// submission. `alias` (the entry being validated) is skipped so an entry
/// never conflicts with itself. Matches are minimised by alias name to keep
/// the reported conflict stable across `HashMap` iteration order.
fn conflicting_enabled_webhook_alias<'a>(
    config: &'a Config,
    alias: &str,
    port: u16,
) -> Option<&'a str> {
    config
        .channels
        .webhook
        .iter()
        .filter(|(other, webhook)| {
            other.as_str() != alias && webhook.enabled && webhook.port == port
        })
        .map(|(other, _)| other.as_str())
        .min()
}

// ── Peer groups ────────────────────────────────────────────────────

fn apply_peer_groups(
    config: &mut Config,
    peer_groups: &[zeroclaw_config::presets::QuickstartPeerGroup],
    staged_channel_refs: &[String],
    errors: &mut Vec<QuickstartError>,
    ctx: Option<&RunCtx>,
) -> Vec<String> {
    let mut refs = Vec::with_capacity(peer_groups.len());
    for (idx, pg) in peer_groups.iter().enumerate() {
        if pg.name.trim().is_empty() {
            errors.push(QuickstartError::for_surface(
                ctx,
                QuickstartStep::Channels,
                format!("peer_groups[{idx}].name"),
                "peer-group name is required",
                "cli-quickstart-error-peer-group-name-required",
                &[],
            ));
            continue;
        }
        if pg.channel.trim().is_empty() {
            errors.push(QuickstartError::for_surface(
                ctx,
                QuickstartStep::Channels,
                format!("peer_groups[{idx}].channel"),
                "peer-group channel ref is required",
                "cli-quickstart-error-peer-group-channel-required",
                &[],
            ));
            continue;
        }
        let Some(channel_ref) = canonical_quickstart_channel_ref(&pg.channel) else {
            errors.push(QuickstartError::for_surface(
                ctx,
                QuickstartStep::Channels,
                format!("peer_groups[{idx}].channel"),
                format!("`{}` is not a `<type>.<alias>` reference", pg.channel),
                "cli-quickstart-error-not-type-alias-ref",
                &[("reference", &pg.channel)],
            ));
            continue;
        };
        // Channel ref must resolve to either a channel already in config
        // OR a channel staged in this same submission.
        let staged_match = staged_channel_refs.iter().any(|r| r == &channel_ref);
        let configured_match = match split_ref(&channel_ref) {
            Some((family, alias)) => channel_exists(config, family, alias),
            None => false,
        };
        if !staged_match && !configured_match {
            errors.push(QuickstartError::for_surface(
                ctx,
                QuickstartStep::Channels,
                format!("peer_groups[{idx}].channel"),
                format!(
                    "peer-group `{}` references unknown channel `{}`",
                    pg.name, pg.channel
                ),
                "cli-quickstart-error-peer-group-unknown-channel",
                &[("name", &pg.name), ("channel", &pg.channel)],
            ));
            continue;
        }
        // Collision: existing peer-group block wins. Surface the conflict
        // so the operator sees what they need to rename.
        if config.peer_groups.contains_key(&pg.name) {
            errors.push(QuickstartError::for_surface(
                ctx,
                QuickstartStep::Channels,
                format!("peer_groups[{idx}].name"),
                format!("peer-group `{}` already exists", pg.name),
                "cli-quickstart-error-peer-group-exists",
                &[("name", &pg.name)],
            ));
            continue;
        }
        if let Err(err) = config.create_map_key("peer_groups", &pg.name) {
            errors.push(QuickstartError::new(
                QuickstartStep::Channels,
                format!("peer_groups[{idx}]"),
                err.to_string(),
            ));
            continue;
        }
        let prefix = format!("peer_groups.{}", pg.name);
        if let Err(err) = config.set_prop_persistent(&format!("{prefix}.channel"), &channel_ref) {
            errors.push(QuickstartError::new(
                QuickstartStep::Channels,
                format!("peer_groups[{idx}].channel"),
                err.to_string(),
            ));
            continue;
        }
        if !pg.external_peers.is_empty() {
            let joined = pg
                .external_peers
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            if let Err(err) =
                config.set_prop_persistent(&format!("{prefix}.external_peers"), &joined)
            {
                errors.push(QuickstartError::new(
                    QuickstartStep::Channels,
                    format!("peer_groups[{idx}].external_peers"),
                    err.to_string(),
                ));
                continue;
            }
        }
        if !pg.ignore.is_empty() {
            let joined = pg
                .ignore
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            if let Err(err) = config.set_prop_persistent(&format!("{prefix}.ignore"), &joined) {
                errors.push(QuickstartError::new(
                    QuickstartStep::Channels,
                    format!("peer_groups[{idx}].ignore"),
                    err.to_string(),
                ));
                continue;
            }
        }
        refs.push(pg.name.clone());
    }
    refs
}

// ── Personality files ──────────────────────────────────────────────

/// A personality file staged to a tempfile during `apply_into`, moved
/// into place only after the atomic config write succeeds. On config
/// failure the tempfile drops and cleans itself up — nothing orphaned.
struct StagedPersonalityWrite {
    tempfile: tempfile::NamedTempFile,
    dest: std::path::PathBuf,
}

fn apply_personality_files(
    config: &Config,
    agent_alias: &str,
    files: &[zeroclaw_config::presets::QuickstartPersonalityFile],
    staged: &mut Vec<StagedPersonalityWrite>,
    errors: &mut Vec<QuickstartError>,
    ctx: Option<&RunCtx>,
) {
    if files.is_empty() {
        return;
    }
    let workspace = config.agent_workspace_dir(agent_alias);
    if let Err(err) = std::fs::create_dir_all(&workspace) {
        errors.push(QuickstartError::for_surface(
            ctx,
            QuickstartStep::Agent,
            "personality_files",
            format!("could not create agent workspace: {err}"),
            "cli-quickstart-error-personality-workspace",
            &[("err", &err.to_string())],
        ));
        return;
    }
    for (idx, file) in files.iter().enumerate() {
        let trimmed = file.filename.trim();
        if trimmed.is_empty() {
            errors.push(QuickstartError::for_surface(
                ctx,
                QuickstartStep::Agent,
                format!("personality_files[{idx}].filename"),
                "filename is required",
                "cli-quickstart-error-personality-filename-required",
                &[],
            ));
            continue;
        }
        if !crate::agent::personality::EDITABLE_PERSONALITY_FILES.contains(&trimmed) {
            errors.push(QuickstartError::for_surface(
                ctx,
                QuickstartStep::Agent,
                format!("personality_files[{idx}].filename"),
                format!("`{trimmed}` is not an editable personality file"),
                "cli-quickstart-error-personality-not-editable",
                &[("filename", trimmed)],
            ));
            continue;
        }
        if file.content.chars().count() > crate::agent::personality::MAX_FILE_CHARS {
            let limit = crate::agent::personality::MAX_FILE_CHARS.to_string();
            errors.push(QuickstartError::for_surface(
                ctx,
                QuickstartStep::Agent,
                format!("personality_files[{idx}].content"),
                format!("content exceeds {} char limit", limit),
                "cli-quickstart-error-personality-too-large",
                &[("limit", &limit)],
            ));
            continue;
        }
        // Stage to a tempfile in the destination directory rather than
        // writing the final path now. The commit happens after the atomic
        // config persist in `apply_with_surface`.
        let mut tempfile = match tempfile::NamedTempFile::new_in(&workspace) {
            Ok(t) => t,
            Err(err) => {
                errors.push(QuickstartError::for_surface(
                    ctx,
                    QuickstartStep::Agent,
                    format!("personality_files[{idx}]"),
                    format!("could not stage `{trimmed}`: {err}"),
                    "cli-quickstart-error-personality-stage-failed",
                    &[("filename", trimmed), ("err", &err.to_string())],
                ));
                continue;
            }
        };
        if let Err(err) = std::io::Write::write_all(&mut tempfile, file.content.as_bytes()) {
            errors.push(QuickstartError::for_surface(
                ctx,
                QuickstartStep::Agent,
                format!("personality_files[{idx}]"),
                format!("could not stage `{trimmed}`: {err}"),
                "cli-quickstart-error-personality-stage-failed",
                &[("filename", trimmed), ("err", &err.to_string())],
            ));
            continue;
        }
        staged.push(StagedPersonalityWrite {
            tempfile,
            dest: workspace.join(trimmed),
        });
    }
}

/// Move every staged tempfile into place. Called only after the atomic
/// config write succeeds; a failure here is reported but the agent is
/// already persisted and valid.
fn commit_personality_files(
    staged: Vec<StagedPersonalityWrite>,
    errors: &mut Vec<QuickstartError>,
    ctx: Option<&RunCtx>,
) -> Vec<anyhow::Error> {
    let mut causes = Vec::new();
    for write in staged {
        if let Err(err) = write.tempfile.persist(&write.dest) {
            let path = write.dest.display().to_string();
            errors.push(QuickstartError::for_surface(
                ctx,
                QuickstartStep::Agent,
                "personality_files",
                format!("could not write `{path}`: {}", err.error),
                "cli-quickstart-error-personality-write-failed",
                &[("path", &path), ("err", &err.error.to_string())],
            ));
            causes
                .push(anyhow::Error::new(err.error).context("install Quickstart personality file"));
        }
    }
    causes
}

// ── Default skills bundle FTUE ─────────────────────────────────────

fn materialize_default_skills_bundle(config: &mut Config) {
    if !config.skill_bundles.is_empty() {
        return;
    }
    // create_map_key returns Ok(false) on existing key (idempotent),
    // Ok(true) on insertion. We don't propagate the error: the FTUE
    // bundle is best-effort and the operator can configure one later.
    let _ = config.create_map_key("skill-bundles", "default");
}

// ── Agent ──────────────────────────────────────────────────────────

fn apply_agent(
    config: &mut Config,
    identity: &AgentIdentity,
    provider_ref: &str,
    risk_alias: &str,
    runtime_alias: &str,
    channel_refs: &[String],
    errors: &mut Vec<QuickstartError>,
    ctx: Option<&RunCtx>,
) -> Option<String> {
    if identity.name.trim().is_empty() {
        errors.push(QuickstartError::for_surface(
            ctx,
            QuickstartStep::Agent,
            "name",
            "agent name is required",
            "cli-quickstart-error-agent-name-required",
            &[],
        ));
        return None;
    }
    if config.agents.contains_key(&identity.name) {
        errors.push(QuickstartError::for_surface(
            ctx,
            QuickstartStep::Agent,
            "name",
            format!("agent `{}` already exists", identity.name),
            "cli-quickstart-error-agent-exists",
            &[("name", &identity.name)],
        ));
        return None;
    }

    let prefix = format!("agents.{}", identity.name);
    // Operator-facing surface: route through the shared guard so onboarding an
    // agent literally named `default` is refused (the reserved runtime fallback),
    // symmetric with the create/RPC/CLI surfaces. Non-`default` names create as
    // before.
    if let Err(err) =
        zeroclaw_config::alias_refs::create_map_key_checked(config, "agents", &identity.name)
    {
        errors.push(QuickstartError::new(
            QuickstartStep::Agent,
            "name",
            err.to_string(),
        ));
        return None;
    }
    let writes: [(&str, &str); 3] = [
        ("model_provider", provider_ref),
        ("risk_profile", risk_alias),
        ("runtime_profile", runtime_alias),
    ];
    for (field, value) in writes {
        let path = format!("{prefix}.{field}");
        if let Err(err) = config.set_prop_persistent(&path, value) {
            errors.push(QuickstartError::new(
                QuickstartStep::Agent,
                field,
                err.to_string(),
            ));
            return None;
        }
    }
    if !channel_refs.is_empty() {
        let path = format!("{prefix}.channels");
        let json = serde_json::to_string(channel_refs).unwrap_or_else(|_| "[]".to_string());
        if let Err(err) = config.set_prop_persistent(&path, &json) {
            errors.push(QuickstartError::new(
                QuickstartStep::Agent,
                "channels",
                err.to_string(),
            ));
            return None;
        }
    }
    Some(identity.name.clone())
}

// ── Shared helpers ─────────────────────────────────────────────────

fn split_ref(reference: &str) -> Option<(&str, &str)> {
    let (ty, alias) = reference.split_once('.')?;
    if ty.is_empty() || alias.is_empty() {
        None
    } else {
        Some((ty, alias))
    }
}

fn storage_has_ref(config: &Config, reference: &str) -> bool {
    collect_aliased_refs(&config.storage)
        .iter()
        .any(|configured| configured == reference)
}

type ModelCatalog = (
    Vec<String>,
    Option<std::collections::HashMap<String, zeroclaw_api::model_provider::ModelPricing>>,
    bool,
);

pub async fn model_catalog(model_provider: &str) -> ModelCatalog {
    model_catalog_with_config(None, model_provider).await
}

/// Catalog for a model provider Quickstart has not written yet. A `uri` or
/// `api_key` already entered in `fields` is used for the listing, so a
/// self-hosted server is asked at the address the operator gave rather than
/// at the family default. With neither, this is [`model_catalog`].
pub async fn model_catalog_for_fields(
    type_key: &str,
    fields: &std::collections::HashMap<String, String>,
) -> ModelCatalog {
    model_catalog_for_fields_result(type_key, fields)
        .await
        .unwrap_or_default()
}

/// Discover models at an unsaved HTTP endpoint without loading credentials
/// or headers from a configured profile.
pub async fn model_catalog_for_draft_uri(
    type_key: &str,
    uri: &str,
) -> anyhow::Result<ModelCatalog> {
    let Some(uri) = reqwest::Url::parse(uri.trim()).ok().filter(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    }) else {
        anyhow::bail!(
            "Model catalog URI must be an absolute HTTP(S) URL without credentials, a query, or a fragment"
        );
    };
    let fields = std::collections::HashMap::from([("uri".to_string(), uri.to_string())]);
    model_catalog_for_fields_result(type_key, &fields).await
}

async fn model_catalog_for_fields_result(
    type_key: &str,
    fields: &std::collections::HashMap<String, String>,
) -> anyhow::Result<ModelCatalog> {
    const PROBE_ALIAS: &str = "quickstart";
    let entered = |key: &str| {
        fields
            .get(key)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty() && *value != zeroclaw_config::traits::UNSET_DISPLAY)
            .map(str::to_string)
    };
    let (uri, api_key) = (entered("uri"), entered("api_key"));
    if uri.is_none() && api_key.is_none() {
        return model_catalog_with_config_result(None, type_key).await;
    }
    let Some((provider_type, _)) = resolve_model_provider_type(type_key) else {
        return model_catalog_with_config_result(None, type_key).await;
    };
    let mut probe = Config::default();
    let Some(entry) = probe.providers.models.ensure(provider_type, PROBE_ALIAS) else {
        return model_catalog_with_config_result(None, type_key).await;
    };
    entry.uri = uri;
    entry.api_key = api_key;
    model_catalog_with_config_result(Some(&probe), &format!("{provider_type}.{PROBE_ALIAS}")).await
}

/// Backward-compatible catalog projection for callers that intentionally treat
/// discovery failure as an unavailable catalog. Configured-profile surfaces
/// should call [`model_catalog_with_config_result`] to preserve actionable errors.
pub async fn model_catalog_with_config(
    config: Option<&Config>,
    model_provider: &str,
) -> ModelCatalog {
    model_catalog_with_config_result(config, model_provider)
        .await
        .unwrap_or_default()
}

pub async fn model_catalog_with_config_result(
    config: Option<&Config>,
    model_provider: &str,
) -> anyhow::Result<ModelCatalog> {
    zeroclaw_providers::catalog::model_catalog_with_config_result(config, model_provider).await
}

/// `true` for model_provider families that need no remote credential.
#[must_use]
pub fn model_provider_is_local(model_provider: &str) -> bool {
    let family = model_provider
        .split_once('.')
        .map_or(model_provider, |(family, _)| family);
    zeroclaw_providers::list_model_providers()
        .iter()
        .find(|p| p.name == family)
        .is_some_and(|p| p.local)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroclaw_config::presets::{
        AgentIdentity, BuilderSubmission, ChannelQuickStart, MemoryChoice, ModelProviderChoice,
        QuickstartPersonalityFile, SelectorChoice,
    };
    use zeroclaw_config::schema::Config;

    fn all_channels(_: &str) -> bool {
        true
    }

    #[test]
    fn memory_kind_keys_exclude_mariadb() {
        let kinds = memory_kind_keys();
        let expected: Vec<String> = ["sqlite", "markdown", "postgres", "qdrant", "none"]
            .iter()
            .map(|kind| (*kind).to_string())
            .collect();
        assert_eq!(kinds, expected);
        assert!(
            !kinds.iter().any(|kind| kind == "mariadb"),
            "MariaDB must stay out of fresh onboarding: {kinds:?}"
        );
    }

    #[test]
    fn channel_type_options_follow_compiled_schema_order() {
        let cfg = Config::default();
        let available = |kind: &str| matches!(kind, "telegram" | "discord" | "whatsapp-web");
        let picker = build_channel_type_options(&cfg.channels, available);
        let schema: Vec<_> = cfg
            .channels
            .channels()
            .into_iter()
            .filter(|info| available(info.kind))
            .collect();
        assert_eq!(
            picker.len(),
            schema.len(),
            "Quickstart channel-type picker count diverged from \
             ChannelsConfig::channels(); picker has {} rows, schema has {}",
            picker.len(),
            schema.len(),
        );
        for (picked, expected) in picker.iter().zip(schema.iter()) {
            assert_eq!(
                picked.kind, expected.kind,
                "kind mismatch at {} — picker `{}`, schema `{}`",
                picked.display_name, picked.kind, expected.kind,
            );
            assert_eq!(
                picked.display_name, expected.name,
                "display_name mismatch at `{}` — picker `{}`, schema `{}`",
                picked.kind, picked.display_name, expected.name,
            );
        }
    }

    #[test]
    fn unavailable_matrix_is_hidden_and_rejected_before_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config {
            config_path: dir.path().join("config.toml"),
            data_dir: dir.path().join("data"),
            ..Default::default()
        };
        cfg.channels
            .matrix
            .insert("saved".into(), Default::default());
        let available = |kind: &str| kind != "matrix";
        let state = snapshot_state(&cfg, available);
        assert!(
            !state
                .channel_types
                .iter()
                .any(|option| option.kind == "matrix")
        );
        assert!(!state.channels.contains(&"matrix.saved".into()));
        assert!(!state.unassigned_channels.contains(&"matrix.saved".into()));
        let native = snapshot_state(&cfg, all_channels);
        assert!(
            native
                .channel_types
                .iter()
                .any(|option| option.kind == "matrix")
        );
        assert!(native.unassigned_channels.contains(&"matrix.saved".into()));

        let mut fresh = fresh_submission("bot");
        fresh
            .channels
            .push(SelectorChoice::Fresh(fresh_channel("matrix", "new", &[])));
        let mut existing = fresh_submission("bot");
        existing
            .channels
            .push(SelectorChoice::Existing("matrix.saved".into()));
        let mut peer = fresh_submission("bot");
        peer.peer_groups
            .push(zeroclaw_config::presets::QuickstartPeerGroup {
                name: "group".into(),
                channel: "matrix.saved".into(),
                external_peers: vec![],
                ignore: vec![],
            });
        let mut missing = peer.clone();
        missing.peer_groups[0].channel = "matrix.missing".into();
        missing
            .agent
            .personality_files
            .push(QuickstartPersonalityFile {
                filename: "IDENTITY.md".into(),
                content: "identity".into(),
            });
        for (submission, field) in [
            (fresh, "channels[0].channel_type"),
            (existing, "channels[0]"),
            (peer, "peer_groups[0].channel"),
            (missing, "peer_groups[0].channel"),
        ] {
            let errors = validate_only(&submission, &cfg, available).unwrap_err();
            assert_eq!(errors[0].field, field);
            let errors = stage_apply(submission, &mut cfg, Surface::Tui, available)
                .err()
                .expect("unavailable channels must not stage");
            assert_eq!(errors[0].field, field);
            assert!(cfg.agents.is_empty());
            assert!(cfg.risk_profiles.is_empty());
            assert!(!cfg.onboard_state.quickstart_completed);
            assert!(!cfg.agent_workspace_dir("bot").exists());
        }
        let unrelated = fresh_submission("bot");
        assert!(stage_apply(unrelated, &mut cfg, Surface::Tui, available).is_ok());
        assert!(cfg.channels.matrix.contains_key("saved"));
    }

    #[test]
    fn whatsapp_availability_distinguishes_saved_backends() {
        let mut cfg = Config::default();
        cfg.channels
            .whatsapp
            .insert("cloud".into(), Default::default());
        cfg.channels.whatsapp.insert(
            "web".into(),
            zeroclaw_config::schema::WhatsAppConfig {
                session_path: Some("session".into()),
                ..Default::default()
            },
        );
        let web_only = |kind: &str| matches!(kind, "whatsapp-web" | "whatsapp_web");
        let state = snapshot_state(&cfg, web_only);
        assert_eq!(state.unassigned_channels, ["whatsapp.web"]);
        let mut submission = fresh_submission("bot");
        submission
            .channels
            .push(SelectorChoice::Existing("whatsapp.cloud".into()));
        assert_eq!(
            validate_only(&submission, &cfg, web_only).unwrap_err()[0].field,
            "channels[0]"
        );
        let cloud_only = |kind: &str| kind == "whatsapp";
        submission.channels[0] = SelectorChoice::Existing("whatsapp.web".into());
        assert_eq!(
            validate_only(&submission, &cfg, cloud_only).unwrap_err()[0].field,
            "channels[0]"
        );
        validate_only(&submission, &cfg, web_only).unwrap();
        submission.channels.clear();
        submission
            .peer_groups
            .push(zeroclaw_config::presets::QuickstartPeerGroup {
                name: "group".into(),
                channel: "whatsapp_web.web".into(),
                external_peers: vec![],
                ignore: vec![],
            });
        assert_eq!(
            validate_only(&submission, &cfg, cloud_only).unwrap_err()[0].field,
            "peer_groups[0].channel"
        );
        submission.peer_groups[0].channel = "whatsapp.fresh".into();
        submission
            .channels
            .push(SelectorChoice::Fresh(fresh_channel(
                "whatsapp_web",
                "fresh",
                &[],
            )));
        assert_eq!(
            validate_only(&submission, &cfg, cloud_only).unwrap_err()[0].field,
            "channels[0].channel_type"
        );
        validate_only(&submission, &cfg, web_only).unwrap();
    }

    #[test]
    fn provider_runtime_defaults_follow_canonical_provider_recommendations() {
        let snapshot = snapshot_state(&Config::default(), all_channels);

        let local = snapshot
            .model_provider_types
            .iter()
            .find(|provider| provider.kind == "lmstudio")
            .expect("LM Studio should be present in the canonical provider registry");
        assert!(local.local);
        assert_eq!(
            local.default_runtime_profile.as_deref(),
            Some("local_small")
        );

        let ollama = snapshot
            .model_provider_types
            .iter()
            .find(|provider| provider.kind == "ollama")
            .expect("Ollama should be present in the canonical provider registry");
        assert!(ollama.local);
        assert_eq!(
            ollama.default_runtime_profile.as_deref(),
            None,
            "providers without native tools must use the canonical fallback",
        );

        let remote = snapshot
            .model_provider_types
            .iter()
            .find(|provider| provider.kind == "anthropic")
            .expect("Anthropic should be present in the canonical provider registry");
        assert!(!remote.local);
        assert_eq!(remote.default_runtime_profile, None);
        assert_eq!(snapshot.default_runtime_profile, "unbounded");

        let cli_shim = snapshot
            .model_provider_types
            .iter()
            .find(|provider| provider.kind == "grok_cli")
            .expect("Grok Build CLI should be present in the canonical provider registry");
        assert!(cli_shim.local);
        assert_eq!(
            cli_shim.default_runtime_profile.as_deref(),
            None,
            "credential-free cloud CLI providers must not inherit local-small policy",
        );

        for provider in &snapshot.model_provider_types {
            if let Some(default) = provider.default_runtime_profile.as_deref() {
                assert!(
                    snapshot
                        .runtime_presets
                        .iter()
                        .any(|preset| preset.preset_name == default),
                    "provider {} advertised unavailable runtime preset {default}",
                    provider.kind,
                );
            }
        }
    }

    #[test]
    fn snapshot_state_sorts_configured_model_provider_refs() {
        let mut cfg = Config::default();
        cfg.create_map_key("providers.models.openai", "zeta")
            .unwrap();
        cfg.create_map_key("providers.models.anthropic", "omega")
            .unwrap();
        cfg.create_map_key("providers.models.anthropic", "alpha")
            .unwrap();

        let snapshot = snapshot_state(&cfg, all_channels);

        assert_eq!(
            snapshot.model_providers,
            vec![
                "anthropic.alpha".to_string(),
                "anthropic.omega".to_string(),
                "openai.zeta".to_string(),
            ]
        );
    }

    #[test]
    fn model_provider_alias_checks_preserve_existing_and_duplicate_behavior() {
        let mut cfg = Config::default();
        cfg.providers
            .models
            .openrouter
            .insert("default".into(), Default::default());

        let mut errors = Vec::new();
        let existing = apply_model_provider(
            &mut cfg,
            &SelectorChoice::Existing("openrouter.default".into()),
            &mut errors,
            None,
        );
        assert_eq!(existing.as_deref(), Some("openrouter.default"));
        assert!(errors.is_empty(), "existing alias errors: {errors:?}");

        let duplicate = ModelProviderChoice {
            provider_type: "openrouter".into(),
            alias: "default".into(),
            model: "openai/gpt-5.4".into(),
            fields: std::collections::HashMap::new(),
        };
        let mut errors = Vec::new();
        let fresh = apply_model_provider(
            &mut cfg,
            &SelectorChoice::Fresh(duplicate),
            &mut errors,
            None,
        );
        assert!(fresh.is_none());
        assert!(
            errors
                .iter()
                .any(|error| error.message.contains("already exists")),
            "duplicate alias errors: {errors:?}"
        );
    }

    fn fresh_submission(agent_name: &str) -> BuilderSubmission {
        BuilderSubmission {
            model_provider: SelectorChoice::Fresh(ModelProviderChoice {
                provider_type: "anthropic".into(),
                alias: "anthropic".into(),
                model: "claude-sonnet-4-5".into(),
                fields: std::collections::HashMap::from([(
                    "api_key".to_string(),
                    "sk-test".to_string(),
                )]),
            }),
            risk_profile: SelectorChoice::Fresh("balanced".into()),
            runtime_profile: SelectorChoice::Fresh("balanced".into()),
            memory: SelectorChoice::Fresh(MemoryChoice::Sqlite),
            channels: vec![],
            peer_groups: vec![],
            agent: AgentIdentity {
                name: agent_name.into(),
                system_prompt: "You are helpful.".into(),
                personality_file: None,
                personality_files: vec![],
            },
        }
    }

    fn fresh_channel(
        channel_type: &str,
        alias: &str,
        fields: &[(&str, &str)],
    ) -> ChannelQuickStart {
        ChannelQuickStart {
            channel_type: channel_type.into(),
            alias: alias.into(),
            fields: fields
                .iter()
                .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
                .collect(),
        }
    }

    fn apply_fresh_provider(
        choice: ModelProviderChoice,
    ) -> (Config, Option<AppliedAgent>, Vec<QuickstartError>) {
        let mut cfg = Config::default();
        let mut submission = fresh_submission("bot");
        submission.model_provider = SelectorChoice::Fresh(choice);
        let mut staged = Vec::new();
        let mut errors = Vec::new();
        let applied = apply_into(
            &mut cfg,
            &submission,
            all_channels,
            &mut staged,
            &mut errors,
            None,
        );
        (cfg, applied, errors)
    }

    #[test]
    fn existing_postgres_memory_storage_ref_is_accepted() {
        let mut cfg = Config::default();
        cfg.storage.postgres.insert(
            "default".into(),
            zeroclaw_config::schema::PostgresStorageConfig::default(),
        );
        let choice = SelectorChoice::Existing("postgres.default".to_string());
        let mut errors = Vec::new();

        let applied = apply_memory(&mut cfg, &choice, &mut errors, None);

        assert!(errors.is_empty(), "apply_memory errors: {errors:?}");
        assert_eq!(applied.as_deref(), Some("postgres.default"));
        assert_eq!(cfg.memory.backend, "postgres.default");
    }

    #[test]
    fn existing_mariadb_memory_storage_ref_is_accepted() {
        let mut cfg = Config::default();
        cfg.storage.mariadb.insert(
            "default".into(),
            zeroclaw_config::schema::MariadbStorageConfig::default(),
        );
        let choice = SelectorChoice::Existing("mariadb.default".to_string());
        let mut errors = Vec::new();

        let applied = apply_memory(&mut cfg, &choice, &mut errors, None);

        assert!(errors.is_empty(), "apply_memory errors: {errors:?}");
        assert_eq!(applied.as_deref(), Some("mariadb.default"));
        assert_eq!(cfg.memory.backend, "mariadb.default");
    }

    #[test]
    fn memory_storage_refs_from_snapshot_are_accepted() {
        let mut cfg = Config::default();
        cfg.storage.postgres.insert(
            "default".into(),
            zeroclaw_config::schema::PostgresStorageConfig::default(),
        );
        let snapshot = snapshot_state(&cfg, all_channels);

        assert!(
            snapshot
                .storage
                .iter()
                .any(|ref_| ref_ == "postgres.default"),
            "snapshot should expose configured postgres storage: {:?}",
            snapshot.storage
        );
        for reference in snapshot.storage {
            let mut candidate = cfg.clone();
            let choice = SelectorChoice::Existing(reference.clone());
            let mut errors = Vec::new();

            let applied = apply_memory(&mut candidate, &choice, &mut errors, None);

            assert!(
                errors.is_empty(),
                "snapshot storage ref {reference:?} should apply without errors: {errors:?}"
            );
            assert_eq!(applied.as_deref(), Some(reference.as_str()));
            assert_eq!(candidate.memory.backend, reference);
        }
    }

    #[test]
    fn apply_serializes_provider_fields_as_snake_case() {
        let mut cfg = Config::default();
        let submission = fresh_submission("bot");
        let mut staged = Vec::new();
        let mut errors = Vec::new();
        let applied = apply_into(
            &mut cfg,
            &submission,
            all_channels,
            &mut staged,
            &mut errors,
            None,
        );
        assert!(errors.is_empty(), "apply_into errors: {errors:?}");
        assert!(applied.is_some(), "apply_into should yield an agent");
        // The submission carries the snake field key `api_key` and it must
        // land on disk as the snake serde field `api_key`, never kebab.
        let toml = toml::to_string(&cfg).expect("serialize config");
        assert!(
            toml.contains("api_key"),
            "expected snake `api_key` in serialized config:\n{toml}"
        );
        assert!(
            !toml.contains("api-key"),
            "kebab `api-key` leaked into serialized config:\n{toml}"
        );
    }

    #[test]
    fn apply_provider_type_trims_and_canonicalizes_whitespace() {
        // A provider type with stray whitespace must canonicalize to the
        // registry's family key, not reach create_map_key verbatim (which would
        // fail with "no map-keyed/list section at providers.models.llamacpp ").
        let (cfg, applied, errors) = apply_fresh_provider(ModelProviderChoice {
            provider_type: "  llamacpp  ".into(),
            alias: "local".into(),
            model: "qwen2.5-coder".into(),
            fields: std::collections::HashMap::new(),
        });
        assert!(errors.is_empty(), "apply_into errors: {errors:?}");
        assert!(applied.is_some());
        assert!(
            cfg.providers.models.find("llamacpp", "local").is_some(),
            "expected providers.models.llamacpp.local to exist"
        );
        let agent = cfg.agents.get("bot").expect("agent created");
        assert_eq!(agent.model_provider.as_str(), "llamacpp.local");
    }

    #[test]
    fn apply_provider_type_case_insensitive() {
        let (cfg, applied, errors) = apply_fresh_provider(ModelProviderChoice {
            provider_type: "Anthropic".into(),
            alias: "main".into(),
            model: "claude-sonnet-4-5".into(),
            fields: std::collections::HashMap::new(),
        });
        assert!(errors.is_empty(), "apply_into errors: {errors:?}");
        assert!(applied.is_some());
        assert!(cfg.providers.models.find("anthropic", "main").is_some());
    }

    #[test]
    fn apply_claude_alias_writes_canonical_anthropic_config() {
        let (cfg, applied, errors) = apply_fresh_provider(ModelProviderChoice {
            provider_type: "claude".into(),
            alias: "max".into(),
            model: "claude-sonnet-4-5".into(),
            fields: std::collections::HashMap::from([
                ("auth_mode".to_string(), "setup_token".to_string()),
                ("api_key".to_string(), "sk-ant-oat01-test-token".to_string()),
            ]),
        });
        assert!(errors.is_empty(), "apply_into errors: {errors:?}");
        assert!(applied.is_some());
        let entry = cfg
            .providers
            .models
            .find("anthropic", "max")
            .expect("anthropic.max entry");
        assert_eq!(entry.model.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(entry.api_key.as_deref(), Some("sk-ant-oat01-test-token"));
        assert!(
            cfg.get_prop("providers.models.anthropic.max.auth_mode")
                .is_err()
        );
        let agent = cfg.agents.get("bot").expect("agent created");
        assert_eq!(agent.model_provider.as_str(), "anthropic.max");
    }

    #[test]
    fn apply_openai_codex_alias_writes_canonical_openai_auth_config() {
        let (cfg, applied, errors) = apply_fresh_provider(ModelProviderChoice {
            provider_type: "openai-codex".into(),
            alias: "coding".into(),
            model: "gpt-5.4".into(),
            fields: std::collections::HashMap::new(),
        });
        assert!(errors.is_empty(), "apply_into errors: {errors:?}");
        assert!(applied.is_some());
        let entry = cfg
            .providers
            .models
            .find("openai", "coding")
            .expect("openai.coding entry");
        assert_eq!(entry.model.as_deref(), Some("gpt-5.4"));
        assert_eq!(entry.wire_api, Some(WireApi::Responses));
        assert!(entry.requires_openai_auth);
        let agent = cfg.agents.get("bot").expect("agent created");
        assert_eq!(agent.model_provider.as_str(), "openai.coding");
    }

    #[test]
    fn apply_openai_auth_mode_codex_ignores_api_key_field() {
        let (cfg, applied, errors) = apply_fresh_provider(ModelProviderChoice {
            provider_type: "openai".into(),
            alias: "coding".into(),
            model: "gpt-5.4".into(),
            fields: std::collections::HashMap::from([
                ("auth_mode".to_string(), "codex".to_string()),
                ("api_key".to_string(), "sk-should-not-persist".to_string()),
            ]),
        });
        assert!(errors.is_empty(), "apply_into errors: {errors:?}");
        assert!(applied.is_some());
        let entry = cfg
            .providers
            .models
            .find("openai", "coding")
            .expect("openai.coding entry");
        assert_eq!(entry.wire_api, Some(WireApi::Responses));
        assert!(entry.requires_openai_auth);
        assert!(
            entry.api_key.is_none(),
            "Codex auth must not persist an API key from the Quickstart form"
        );
    }

    #[test]
    fn apply_unknown_anthropic_auth_mode_errors_clearly() {
        let (_, applied, errors) = apply_fresh_provider(ModelProviderChoice {
            provider_type: "anthropic".into(),
            alias: "main".into(),
            model: "claude-sonnet-4-5".into(),
            fields: std::collections::HashMap::from([(
                "auth_mode".to_string(),
                "not_real".to_string(),
            )]),
        });
        assert!(applied.is_none());
        assert!(
            errors
                .iter()
                .any(|e| e.step == QuickstartStep::ModelProvider
                    && e.field == "auth_mode"
                    && e.message.contains("unknown Anthropic auth mode")),
            "expected a clear unknown-Anthropic-auth-mode error, got: {errors:?}"
        );
    }

    #[test]
    fn apply_unknown_provider_type_errors_clearly() {
        let (_, applied, errors) = apply_fresh_provider(ModelProviderChoice {
            provider_type: "not_a_real_provider".into(),
            alias: "x".into(),
            model: "m".into(),
            fields: std::collections::HashMap::new(),
        });
        assert!(applied.is_none());
        assert!(
            errors
                .iter()
                .any(|e| e.step == QuickstartStep::ModelProvider
                    && e.message.contains("unknown model provider type")),
            "expected a clear unknown-provider error, got: {errors:?}"
        );
    }

    #[test]
    fn validate_only_passes_on_fresh_submission() {
        let cfg = Config::default();
        let submission = fresh_submission("bot");
        validate_only(&submission, &cfg, all_channels).expect("fresh submission validates");
    }

    #[test]
    fn validate_only_rejects_blank_agent_name() {
        let cfg = Config::default();
        let submission = fresh_submission("");
        let errors = validate_only(&submission, &cfg, all_channels).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e.step == QuickstartStep::Agent && e.field == "name")
        );
    }

    #[test]
    fn validate_only_rejects_existing_agent_name() {
        let mut cfg = Config::default();
        cfg.agents.insert(
            "bot".into(),
            zeroclaw_config::schema::AliasedAgentConfig::default(),
        );
        let submission = fresh_submission("bot");
        let errors = validate_only(&submission, &cfg, all_channels).unwrap_err();
        assert!(errors.iter().any(|e| e.step == QuickstartStep::Agent));
    }

    #[test]
    fn validate_only_rejects_unknown_risk_preset() {
        let cfg = Config::default();
        let mut submission = fresh_submission("bot");
        submission.risk_profile = SelectorChoice::Fresh("does-not-exist".into());
        let errors = validate_only(&submission, &cfg, all_channels).unwrap_err();
        assert!(errors.iter().any(|e| e.step == QuickstartStep::RiskProfile));
    }

    #[tokio::test]
    async fn rejected_runtime_selection_leaves_live_config_unchanged() {
        let mut cfg = Config::default();
        let before = serde_json::to_value(&cfg).expect("serialize initial config");
        let before_dirty_paths = cfg.dirty_paths.clone();
        let mut submission = fresh_submission("bot");
        submission.runtime_profile = SelectorChoice::Fresh("does-not-exist".into());

        let errors = apply(submission, &mut cfg, all_channels).await.unwrap_err();

        assert!(
            errors
                .iter()
                .any(|error| error.step == QuickstartStep::RuntimeProfile),
            "expected a runtime-profile error, got {errors:?}",
        );
        assert_eq!(
            serde_json::to_value(&cfg).expect("serialize rejected config"),
            before,
        );
        assert_eq!(cfg.dirty_paths, before_dirty_paths);
    }

    #[tokio::test]
    async fn missing_existing_runtime_leaves_live_config_unchanged() {
        let mut cfg = Config::default();
        let before = serde_json::to_value(&cfg).expect("serialize initial config");
        let before_dirty_paths = cfg.dirty_paths.clone();
        let mut submission = fresh_submission("bot");
        submission.runtime_profile = SelectorChoice::Existing("missing".into());

        let errors = apply(submission, &mut cfg, all_channels).await.unwrap_err();

        assert!(
            errors
                .iter()
                .any(|error| error.step == QuickstartStep::RuntimeProfile),
            "expected a runtime-profile error, got {errors:?}",
        );
        assert_eq!(
            serde_json::to_value(&cfg).expect("serialize rejected config"),
            before,
        );
        assert_eq!(cfg.dirty_paths, before_dirty_paths);
    }

    #[test]
    fn validate_only_accepts_every_builtin_risk_preset() {
        let cfg = Config::default();
        for p in zeroclaw_config::presets::RISK_PRESETS {
            let mut submission = fresh_submission("bot");
            submission.risk_profile = SelectorChoice::Fresh(p.preset_name.into());
            validate_only(&submission, &cfg, all_channels).unwrap_or_else(|e| {
                panic!("risk preset `{}` failed validate: {e:?}", p.preset_name)
            });
        }
    }

    #[test]
    fn quickstart_saves_keyless_azure_alias() {
        use zeroclaw_config::schema::AzureOpenAiAuthMethod;

        let fields = field_shape(FieldSection::ModelProvider, "azure");
        let auth = fields
            .iter()
            .find(|field| field.key == "auth_method")
            .unwrap();
        assert!(
            auth.enum_variants
                .as_ref()
                .unwrap()
                .iter()
                .any(|value| value == "managed_identity")
        );
        assert!(
            fields
                .iter()
                .any(|field| field.key == "api_key" && !field.required)
        );
        assert!(
            fields
                .iter()
                .any(|field| field.key == "managed_identity_client_id" && !field.required)
        );
        for required in ["resource", "deployment"] {
            assert!(
                fields
                    .iter()
                    .any(|field| field.key == required && field.required)
            );
        }

        let mut config = Config::default();
        let mut errors = Vec::new();
        let alias = apply_model_provider(
            &mut config,
            &SelectorChoice::Fresh(ModelProviderChoice {
                provider_type: "azure".into(),
                alias: "work".into(),
                model: "gpt-4o".into(),
                fields: std::collections::HashMap::from([
                    ("auth_method".into(), "managed_identity".into()),
                    ("resource".into(), "example-resource".into()),
                    ("deployment".into(), "example-deployment".into()),
                ]),
            }),
            &mut errors,
            None,
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(alias.as_deref(), Some("azure.work"));
        let profile = &config.providers.models.azure["work"];
        assert_eq!(profile.auth_method, AzureOpenAiAuthMethod::ManagedIdentity);
        assert!(profile.base.api_key.is_none());
        profile.validate_auth("work").unwrap();
    }

    #[test]
    fn field_shape_returns_model_provider_rows_for_canonical_types() {
        for kind in ["anthropic", "openai", "ollama", "openrouter", "groq"] {
            let rows = super::field_shape(super::FieldSection::ModelProvider, kind);
            let keys: Vec<&str> = rows.iter().map(|r| r.key.as_str()).collect();
            assert!(
                keys.contains(&"model"),
                "field_shape for `{kind}` is missing `model` row; got {keys:?}",
            );
            assert!(
                keys.contains(&"api_key"),
                "field_shape for `{kind}` is missing `api_key` row; got {keys:?}",
            );
        }
    }

    #[test]
    fn field_shape_asks_endpoint_and_credentials_before_model() {
        for kind in ["llamacpp", "openai", "anthropic"] {
            let rows = super::field_shape(super::FieldSection::ModelProvider, kind);
            let keys: Vec<&str> = rows.iter().map(|r| r.key.as_str()).collect();
            assert!(
                keys.contains(&"uri") && keys.contains(&"api_key"),
                "field_shape for `{kind}` must ask for the endpoint and key; got {keys:?}",
            );
            assert_eq!(
                keys.last(),
                Some(&"model"),
                "`{kind}` must ask for the model after its endpoint and credentials, \
                 so the catalog is listed from them; got {keys:?}",
            );
        }
    }

    /// Codex subscription auth: `field_shape(ModelProvider, "openai")` exposes
    /// one Quickstart-only auth selector instead of raw config toggles. Apply
    /// translates `auth_mode = "codex"` into the canonical persisted
    /// `wire_api = "responses"` + `requires_openai_auth = true` fields.
    #[test]
    fn field_shape_openai_includes_codex_auth_mode() {
        let rows = super::field_shape(super::FieldSection::ModelProvider, "openai");
        let keys: Vec<&str> = rows.iter().map(|r| r.key.as_str()).collect();
        assert!(
            keys.contains(&"auth_mode"),
            "field_shape for openai must include `auth_mode` for Codex subscription; got {keys:?}",
        );
        assert!(
            !keys.contains(&"requires_openai_auth") && !keys.contains(&"wire_api"),
            "field_shape for openai should hide raw Codex config toggles; got {keys:?}",
        );
        let auth = rows
            .iter()
            .find(|row| row.key == "auth_mode")
            .expect("auth_mode row");
        assert!(auth.required);
        assert_eq!(
            auth.enum_variants.as_deref(),
            Some(["api_key".to_string(), "codex".to_string()].as_slice())
        );
        assert_eq!(auth.default.as_deref(), Some("api_key"));
        // No row may carry the `<unset>` placeholder as its default.
        // It's a display sentinel for an unset Option; echoing it back
        // through any surface (CLI/TUI/web) makes the daemon validate
        // `<unset>` against the field's real type and reject it.
        for row in &rows {
            assert_ne!(
                row.default.as_deref(),
                Some(zeroclaw_config::traits::UNSET_DISPLAY),
                "`{}` must not default to the <unset> placeholder",
                row.key
            );
        }
    }

    #[test]
    fn field_shape_openai_codex_alias_preselects_codex_auth() {
        let rows = super::field_shape(super::FieldSection::ModelProvider, "openai-codex");
        let auth = rows
            .iter()
            .find(|row| row.key == "auth_mode")
            .expect("auth_mode row");
        assert_eq!(auth.default.as_deref(), Some("codex"));
    }

    #[test]
    fn field_shape_anthropic_includes_claude_auth_mode() {
        let rows = super::field_shape(super::FieldSection::ModelProvider, "claude");
        let keys: Vec<&str> = rows.iter().map(|r| r.key.as_str()).collect();
        assert!(
            keys.contains(&"auth_mode"),
            "field_shape for claude/anthropic must include `auth_mode`; got {keys:?}",
        );
        let auth = rows
            .iter()
            .find(|row| row.key == "auth_mode")
            .expect("auth_mode row");
        assert!(auth.required);
        assert_eq!(
            auth.enum_variants.as_deref(),
            Some(["api_key".to_string(), "setup_token".to_string()].as_slice())
        );
        assert_eq!(auth.default.as_deref(), Some("api_key"));
        let api_key = rows
            .iter()
            .find(|row| row.key == "api_key")
            .expect("api_key row");
        assert!(
            api_key.help.contains("claude setup-token"),
            "Anthropic API key help should mention setup-token flow; got {:?}",
            api_key.help
        );
    }

    /// `api_key` must be non-required in the Quickstart form so Codex
    /// subscription (no API key) and local providers (Ollama) can proceed
    /// without one.
    #[test]
    fn field_shape_api_key_is_not_required() {
        for kind in ["openai", "ollama"] {
            let rows = super::field_shape(super::FieldSection::ModelProvider, kind);
            let api_key_row = rows.iter().find(|r| r.key == "api_key");
            assert!(
                api_key_row.is_some(),
                "field_shape for `{kind}` must include `api_key`",
            );
            assert!(
                !api_key_row.unwrap().required,
                "`api_key` must be non-required for `{kind}` (Codex subscription / local providers don't need one)",
            );
        }
    }

    #[test]
    fn webhook_channel_quickstart_fields_include_port_and_secret() {
        let rows = super::field_shape(super::FieldSection::Channel, "webhook");
        let port = rows
            .iter()
            .find(|row| row.key == "port")
            .expect("webhook port row");
        assert_eq!(port.default.as_deref(), Some("8090"));
        assert!(port.required);
        assert!(!port.is_secret);

        let secret = rows
            .iter()
            .find(|row| row.key == "secret")
            .expect("webhook secret row");
        assert!(secret.required);
        assert!(secret.is_secret);
        assert_eq!(secret.default, None);
    }

    #[test]
    fn non_webhook_channel_quickstart_fields_exclude_webhook_requirements() {
        for channel_type in ["email", "lark"] {
            let rows = super::field_shape(super::FieldSection::Channel, channel_type);
            assert!(
                rows.iter()
                    .all(|row| row.key != "port" && row.key != "secret"),
                "{channel_type} must not inherit webhook-only fields; got {rows:?}"
            );
        }
    }

    #[test]
    fn channel_credential_help_is_operator_facing() {
        for channel_type in ["lark", "qq", "dingtalk", "wecom", "wecom_ws", "matrix"] {
            for row in super::field_shape(super::FieldSection::Channel, channel_type) {
                for leak in ["prune_empty_leaves", "serde(default)", "Config::validate"] {
                    assert!(
                        !row.help.contains(leak),
                        "{channel_type}.{} help leaks `{leak}`: {}",
                        row.key,
                        row.help
                    );
                }
            }
        }
    }

    #[test]
    fn channel_quickstart_fields_include_required_credentials() {
        let cases: &[(&str, &[&str])] = &[
            ("lark", &["app_id", "app_secret", "use_feishu"]),
            ("qq", &["app_id", "app_secret"]),
            ("dingtalk", &["client_id", "client_secret"]),
            ("wecom", &["webhook_key"]),
            ("wecom_ws", &["bot_id", "secret"]),
            (
                "matrix",
                &["homeserver", "access_token", "user_id", "password"],
            ),
        ];
        for (channel_type, expected) in cases {
            let keys: Vec<String> = super::field_shape(super::FieldSection::Channel, channel_type)
                .into_iter()
                .map(|row| row.key)
                .collect();
            for key in *expected {
                assert!(
                    keys.iter().any(|candidate| candidate == key),
                    "{channel_type} Quickstart fields must include `{key}`; got {keys:?}"
                );
            }
        }

        let lark = super::field_shape(super::FieldSection::Channel, "lark");
        assert!(
            !lark
                .iter()
                .find(|row| row.key == "use_feishu")
                .expect("lark use_feishu row")
                .required,
            "use_feishu is a regional choice, not a required credential"
        );

        let matrix = super::field_shape(super::FieldSection::Channel, "matrix");
        assert!(
            matrix
                .iter()
                .find(|row| row.key == "homeserver")
                .expect("matrix homeserver row")
                .required,
            "matrix homeserver is required"
        );
        for key in ["access_token", "user_id", "password"] {
            assert!(
                !matrix
                    .iter()
                    .find(|row| row.key == key)
                    .expect("matrix auth row")
                    .required,
                "{key} is an alternative auth mode, not individually required"
            );
        }
    }

    async fn apply_to_temp(submission: BuilderSubmission) -> (tempfile::TempDir, Config) {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            config_path: dir.path().join("config.toml"),
            data_dir: dir.path().join("data"),
            ..Default::default()
        };
        config.save().await.unwrap();
        let mut config = config;
        super::apply(submission, &mut config, all_channels)
            .await
            .expect("apply should succeed");
        (dir, config)
    }

    fn reload(dir: &tempfile::TempDir) -> Config {
        let raw = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        toml::from_str(&raw).expect("on-disk config must round-trip")
    }

    #[tokio::test]
    async fn quickstart_apply_rejects_an_invalid_auth_policy_before_any_disk_write() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config {
            config_path: dir.path().join("config.toml"),
            data_dir: dir.path().join("data"),
            ..Default::default()
        };
        config.save().await.unwrap();
        let before = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();

        let errors = super::apply_with_surface_checked(
            fresh_submission("bot"),
            &mut config,
            Surface::Tui,
            all_channels,
            &|_staged| Err("authorization policy does not compile".to_string()),
        )
        .await
        .expect_err("a rejected staged policy must refuse the apply");
        assert!(
            errors
                .iter()
                .any(|e| e.message.contains("rejected before persistence")),
            "{errors:?}"
        );

        let after = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert_eq!(
            before, after,
            "a rejected policy must not reach disk before the caller is told nothing was saved"
        );
    }

    #[tokio::test]
    async fn quickstart_apply_rejects_invalid_azure_identity_before_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config {
            config_path: dir.path().join("config.toml"),
            data_dir: dir.path().join("data"),
            ..Default::default()
        };
        config.save().await.unwrap();
        let before = std::fs::read(&config.config_path).unwrap();
        let mut submission = fresh_submission("bot");
        submission.model_provider = SelectorChoice::Fresh(ModelProviderChoice {
            provider_type: "azure".into(),
            alias: "work".into(),
            model: "gpt-4o".into(),
            fields: std::collections::HashMap::from([
                ("auth_method".into(), "managed_identity".into()),
                ("resource".into(), "example.resource".into()),
                ("deployment".into(), "example-deployment".into()),
            ]),
        });

        let errors = apply_with_surface(submission, &mut config, Surface::Cli, all_channels)
            .await
            .expect_err("an invalid Azure identity alias must be rejected");

        assert!(
            errors.iter().any(|error| {
                error.step == QuickstartStep::ModelProvider
                    && error
                        .message
                        .contains("providers.models.azure.work.resource")
            }),
            "{errors:?}"
        );
        assert_eq!(std::fs::read(&config.config_path).unwrap(), before);
    }

    #[tokio::test]
    async fn quickstart_apply_still_persists_a_valid_submission() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config {
            config_path: dir.path().join("config.toml"),
            data_dir: dir.path().join("data"),
            ..Default::default()
        };
        config.save().await.unwrap();

        super::apply_with_surface_checked(
            fresh_submission("bot"),
            &mut config,
            Surface::Tui,
            all_channels,
            &|_staged| Ok(()),
        )
        .await
        .expect("an accepted staged policy still applies");

        let reloaded = reload(&dir);
        assert!(
            reloaded.agents.contains_key("bot"),
            "the agent must persist"
        );
    }

    #[tokio::test]
    async fn fresh_preset_profiles_persist_to_disk() {
        let (dir, applied) = apply_to_temp(fresh_submission("bot")).await;
        assert!(applied.risk_profiles.contains_key("balanced"));
        assert!(applied.runtime_profiles.contains_key("balanced"));
        let reloaded = reload(&dir);
        assert!(
            reloaded.risk_profiles.contains_key("balanced"),
            "risk_profiles.balanced must survive save_dirty + reload, not dangle"
        );
        assert!(
            reloaded.runtime_profiles.contains_key("balanced"),
            "runtime_profiles.balanced must survive save_dirty + reload, not dangle"
        );
        let agent = reloaded.agents.get("bot").expect("agent persisted");
        assert_eq!(agent.risk_profile, "balanced");
        assert_eq!(agent.runtime_profile, "balanced");
    }

    #[tokio::test]
    async fn existing_runtime_profile_is_reused_without_writing_preset() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config {
            config_path: dir.path().join("config.toml"),
            data_dir: dir.path().join("data"),
            ..Default::default()
        };
        config.runtime_profiles.insert(
            "small-laptop".into(),
            zeroclaw_config::schema::RuntimeProfileConfig {
                max_tool_iterations: 2,
                ..Default::default()
            },
        );
        config.save().await.unwrap();

        let mut submission = fresh_submission("bot");
        submission.runtime_profile = SelectorChoice::Existing("small-laptop".into());
        super::apply(submission, &mut config, all_channels)
            .await
            .expect("apply should reuse existing runtime profile");

        let reloaded = reload(&dir);
        assert!(
            reloaded.runtime_profiles.contains_key("small-laptop"),
            "existing runtime profile must stay configured"
        );
        assert!(
            !reloaded.runtime_profiles.contains_key("balanced"),
            "existing runtime profile choice must not write the fresh preset"
        );
        let agent = reloaded.agents.get("bot").expect("agent persisted");
        assert_eq!(agent.runtime_profile, "small-laptop");
        assert_eq!(
            reloaded
                .runtime_profiles
                .get("small-laptop")
                .expect("existing profile persisted")
                .max_tool_iterations,
            2,
            "existing profile values must not be clobbered"
        );
    }

    #[tokio::test]
    async fn multiple_channels_all_bind_to_agent() {
        let mut submission = fresh_submission("bot");
        submission.channels = vec![
            SelectorChoice::Fresh(fresh_channel("telegram", "tg", &[("bot_token", "tok-a")])),
            SelectorChoice::Fresh(fresh_channel("discord", "dc", &[("bot_token", "tok-b")])),
        ];
        let (dir, _applied) = apply_to_temp(submission).await;
        let reloaded = reload(&dir);
        let agent = reloaded.agents.get("bot").expect("agent persisted");
        let bound: Vec<String> = agent.channels.iter().map(|c| c.to_string()).collect();
        assert!(
            bound.iter().any(|c| c.contains("tg")),
            "first channel must stay bound; got {bound:?}"
        );
        assert!(
            bound.iter().any(|c| c.contains("dc")),
            "second channel must also be bound; got {bound:?}"
        );
        assert_eq!(bound.len(), 2, "both channels bound, not just the last");
        let store = zeroclaw_config::secrets::SecretStore::new(dir.path(), true);
        assert_eq!(
            store
                .decrypt(&reloaded.channels.telegram["tg"].bot_token)
                .unwrap(),
            "tok-a"
        );
        assert!(reloaded.channels.telegram["tg"].enabled);
        assert_eq!(
            store
                .decrypt(&reloaded.channels.discord["dc"].bot_token)
                .unwrap(),
            "tok-b"
        );
        assert!(reloaded.channels.discord["dc"].enabled);
    }

    #[tokio::test]
    async fn telegram_channel_fields_persist_canonical_bot_token() {
        let mut submission = fresh_submission("bot");
        submission.channels = vec![SelectorChoice::Fresh(fresh_channel(
            "telegram",
            "ops",
            &[("bot_token", " 123:ABC ")],
        ))];

        let (dir, _) = apply_to_temp(submission).await;
        let reloaded = reload(&dir);
        let store = zeroclaw_config::secrets::SecretStore::new(dir.path(), true);
        assert_eq!(
            store
                .decrypt(&reloaded.channels.telegram["ops"].bot_token)
                .unwrap(),
            "123:ABC"
        );
        assert!(reloaded.channels.telegram["ops"].enabled);
    }

    #[tokio::test]
    async fn lark_channel_fields_persist_credentials_and_region() {
        let mut submission = fresh_submission("bot");
        submission.channels = vec![SelectorChoice::Fresh(fresh_channel(
            "lark",
            "feishu",
            &[
                ("app_id", "cli_test_app"),
                ("app_secret", "lark-secret"),
                ("use_feishu", "true"),
            ],
        ))];

        let (dir, _) = apply_to_temp(submission).await;
        let reloaded = reload(&dir);
        let lark = &reloaded.channels.lark["feishu"];
        assert_eq!(lark.app_id, "cli_test_app");
        assert!(lark.use_feishu);
        assert!(lark.enabled);
        let store = zeroclaw_config::secrets::SecretStore::new(dir.path(), true);
        assert_eq!(store.decrypt(&lark.app_secret).unwrap(), "lark-secret");
    }

    #[tokio::test]
    async fn matrix_channel_fields_persist_token_auth() {
        let mut submission = fresh_submission("bot");
        submission.channels = vec![SelectorChoice::Fresh(fresh_channel(
            "matrix",
            "probe",
            &[
                ("homeserver", "matrix.example.org"),
                ("access_token", "matrix-token"),
            ],
        ))];

        let (dir, _) = apply_to_temp(submission).await;
        let reloaded = reload(&dir);
        let matrix = &reloaded.channels.matrix["probe"];
        assert_eq!(matrix.homeserver, "matrix.example.org");
        assert!(matrix.enabled);
        let stored_token = matrix.access_token.as_deref().expect("persisted token");
        let store = zeroclaw_config::secrets::SecretStore::new(dir.path(), true);
        assert_eq!(store.decrypt(stored_token).unwrap(), "matrix-token");
    }

    #[tokio::test]
    async fn matrix_channel_fields_persist_password_login() {
        let mut submission = fresh_submission("bot");
        submission.channels = vec![SelectorChoice::Fresh(fresh_channel(
            "matrix",
            "probe",
            &[
                ("homeserver", "matrix.example.org"),
                ("user_id", "@bot:matrix.org"),
                ("password", "matrix-password"),
            ],
        ))];

        let (dir, _) = apply_to_temp(submission).await;
        let reloaded = reload(&dir);
        let matrix = &reloaded.channels.matrix["probe"];
        assert_eq!(matrix.user_id.as_deref(), Some("@bot:matrix.org"));
        assert!(matrix.enabled);
        let stored_password = matrix.password.as_deref().expect("persisted password");
        let store = zeroclaw_config::secrets::SecretStore::new(dir.path(), true);
        assert_eq!(store.decrypt(stored_password).unwrap(), "matrix-password");
    }

    #[test]
    fn channel_apply_rejects_missing_required_credentials() {
        let cases: Vec<(&str, Vec<(&str, &str)>)> = vec![
            ("lark", vec![]),
            ("lark", vec![("app_id", "cli_test")]),
            ("qq", vec![("app_id", "qq-id")]),
            ("dingtalk", vec![("client_id", "ding-id")]),
            ("wecom", vec![]),
            ("wecom_ws", vec![("bot_id", "bot-id")]),
            ("matrix", vec![]),
            ("matrix", vec![("homeserver", "matrix.example.org")]),
        ];

        for (channel_type, fields) in cases {
            let mut cfg = Config::default();
            let channels = vec![SelectorChoice::Fresh(fresh_channel(
                channel_type,
                "probe",
                &fields,
            ))];
            let mut errors = Vec::new();

            let refs = apply_channels(&mut cfg, &channels, &mut errors, None);

            assert!(
                refs.is_empty(),
                "{channel_type} with {fields:?} must not stage an alias"
            );
            if channel_type == "lark" && fields.is_empty() {
                for field in ["app_id", "app_secret"] {
                    assert!(
                        errors
                            .iter()
                            .any(|error| { error.field == format!("channels[0].fields.{field}") }),
                        "a lark alias with no credentials must report `{field}`; got {errors:?}"
                    );
                }
            }
            assert!(
                errors.iter().any(|error| {
                    error.field.starts_with("channels[0].fields.")
                        && error.message.contains("requires")
                }),
                "{channel_type} with {fields:?} must report the missing credential; got {errors:?}"
            );
            assert!(
                !channel_exists(&cfg, channel_type, "probe"),
                "{channel_type} must not leave a partial alias behind"
            );
        }
    }

    #[test]
    fn channel_apply_accepts_complete_required_credentials() {
        let cases: Vec<(&str, Vec<(&str, &str)>)> = vec![
            (
                "lark",
                vec![("app_id", "cli_test"), ("app_secret", "secret")],
            ),
            ("qq", vec![("app_id", "qq-id"), ("app_secret", "qq-secret")]),
            (
                "dingtalk",
                vec![("client_id", "ding-id"), ("client_secret", "ding-secret")],
            ),
            ("wecom", vec![("webhook_key", "hook-key")]),
            (
                "wecom_ws",
                vec![("bot_id", "bot-id"), ("secret", "bot-secret")],
            ),
            (
                "matrix",
                vec![
                    ("homeserver", "matrix.example.org"),
                    ("access_token", "matrix-token"),
                ],
            ),
            (
                "matrix",
                vec![
                    ("homeserver", "matrix.example.org"),
                    ("user_id", "@bot:matrix.org"),
                    ("password", "matrix-password"),
                ],
            ),
        ];

        for (channel_type, fields) in cases {
            let mut cfg = Config::default();
            let channels = vec![SelectorChoice::Fresh(fresh_channel(
                channel_type,
                "probe",
                &fields,
            ))];
            let mut errors = Vec::new();

            let refs = apply_channels(&mut cfg, &channels, &mut errors, None);

            assert!(errors.is_empty(), "{channel_type} apply errors: {errors:?}");
            assert_eq!(refs, [format!("{channel_type}.probe")]);
        }
    }

    #[tokio::test]
    async fn webhook_channel_quickstart_fields_persist() {
        let mut submission = fresh_submission("bot");
        submission.channels = vec![SelectorChoice::Fresh(fresh_channel(
            "webhook",
            "inbound",
            &[("port", "9191"), ("secret", "shared-secret")],
        ))];

        let (dir, _) = apply_to_temp(submission).await;
        let reloaded = reload(&dir);
        let webhook = &reloaded.channels.webhook["inbound"];
        assert_eq!(webhook.port, 9191);
        assert!(webhook.enabled);

        let stored_secret = webhook.secret.as_deref().expect("persisted webhook secret");
        assert!(zeroclaw_config::secrets::SecretStore::is_encrypted(
            stored_secret
        ));
        let store = zeroclaw_config::secrets::SecretStore::new(dir.path(), true);
        assert_eq!(store.decrypt(stored_secret).unwrap(), "shared-secret");
    }

    #[test]
    fn webhook_channel_defaults_port_and_rejects_unusable_secret() {
        for value in [
            None,
            Some(""),
            Some("   "),
            Some(zeroclaw_config::traits::UNSET_DISPLAY),
        ] {
            let mut cfg = Config::default();
            let fields = value.map_or_else(Vec::new, |value| vec![("secret", value)]);
            let channels = vec![SelectorChoice::Fresh(fresh_channel(
                "webhook", "inbound", &fields,
            ))];
            let mut errors = Vec::new();

            let refs = apply_channels(&mut cfg, &channels, &mut errors, None);

            assert!(refs.is_empty());
            assert!(errors.iter().any(|error| {
                error.field == "channels[0].fields.secret" && error.message.contains("required")
            }));
            assert!(!cfg.channels.webhook.contains_key("inbound"));
        }

        let mut cfg = Config::default();
        let channels = vec![SelectorChoice::Fresh(fresh_channel(
            "webhook",
            "inbound",
            &[("secret", "shared-secret")],
        ))];
        let mut errors = Vec::new();

        let refs = apply_channels(&mut cfg, &channels, &mut errors, None);

        assert!(errors.is_empty(), "apply errors: {errors:?}");
        assert_eq!(refs, ["webhook.inbound"]);
        assert_eq!(
            cfg.channels.webhook["inbound"].port,
            zeroclaw_config::schema::DEFAULT_WEBHOOK_CHANNEL_PORT
        );
    }

    /// Two enabled webhook aliases staged in one submission that both land on
    /// the default port must be rejected: the orchestrator starts one listener
    /// per alias and only one can bind `0.0.0.0:8090`.
    #[test]
    fn webhook_channel_rejects_duplicate_enabled_ports_within_submission() {
        let mut cfg = Config::default();
        let channels = vec![
            SelectorChoice::Fresh(fresh_channel("webhook", "first", &[("secret", "secret-a")])),
            SelectorChoice::Fresh(fresh_channel(
                "webhook",
                "second",
                &[("secret", "secret-b")],
            )),
        ];
        let mut errors = Vec::new();

        let refs = apply_channels(&mut cfg, &channels, &mut errors, None);

        assert_eq!(
            refs,
            ["webhook.first"],
            "only the first alias may claim the default port"
        );
        assert!(
            errors.iter().any(|error| {
                error.step == QuickstartStep::Channels
                    && error.field == "channels[1].fields.port"
                    && error.message.contains("8090")
                    && error.message.contains("first")
            }),
            "port conflict must be reported on the second entry's port field; got {errors:?}"
        );
        assert!(
            !cfg.channels.webhook.contains_key("second"),
            "conflicting alias must not be persisted"
        );
    }

    /// The conflict check must also see aliases that already exist in the
    /// config, not just the ones staged in this submission.
    #[test]
    fn webhook_channel_rejects_duplicate_enabled_port_against_existing_alias() {
        let mut cfg = Config::default();
        cfg.channels.webhook.insert(
            "existing".into(),
            zeroclaw_config::schema::WebhookConfig {
                enabled: true,
                port: zeroclaw_config::schema::DEFAULT_WEBHOOK_CHANNEL_PORT,
                ..Default::default()
            },
        );
        let channels = vec![SelectorChoice::Fresh(fresh_channel(
            "webhook",
            "inbound",
            &[("secret", "shared-secret")],
        ))];
        let mut errors = Vec::new();

        let refs = apply_channels(&mut cfg, &channels, &mut errors, None);

        assert!(refs.is_empty(), "conflicting alias must not be bound");
        assert!(
            errors.iter().any(|error| {
                error.field == "channels[0].fields.port" && error.message.contains("existing")
            }),
            "existing enabled alias must be reported as the conflict; got {errors:?}"
        );
        assert!(!cfg.channels.webhook.contains_key("inbound"));
    }

    #[test]
    fn webhook_channel_rejects_existing_selection_with_duplicate_enabled_port() {
        let mut cfg = Config::default();
        for alias in ["already-active", "selected"] {
            cfg.channels.webhook.insert(
                alias.into(),
                zeroclaw_config::schema::WebhookConfig {
                    enabled: true,
                    port: zeroclaw_config::schema::DEFAULT_WEBHOOK_CHANNEL_PORT,
                    ..Default::default()
                },
            );
        }
        let before_dirty_paths = cfg.dirty_paths.clone();
        let channels = vec![SelectorChoice::Existing("webhook.selected".into())];
        let mut errors = Vec::new();

        let refs = apply_channels(&mut cfg, &channels, &mut errors, None);

        assert!(
            refs.is_empty(),
            "the conflicting existing alias must not be bound"
        );
        assert!(errors.iter().any(|error| {
            error.field == "channels[0].fields.port"
                && error.message.contains("8090")
                && error.message.contains("already-active")
        }));
        assert_eq!(cfg.dirty_paths, before_dirty_paths);
        assert_eq!(cfg.channels.webhook.len(), 2);
        assert!(cfg.channels.webhook.values().all(|webhook| {
            webhook.enabled && webhook.port == zeroclaw_config::schema::DEFAULT_WEBHOOK_CHANNEL_PORT
        }));
    }

    #[tokio::test]
    async fn existing_webhook_conflict_preserves_saved_config_and_cli_field_path() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config {
            config_path: dir.path().join("config.toml"),
            data_dir: dir.path().join("data"),
            ..Default::default()
        };
        for alias in ["already-active", "selected"] {
            config.channels.webhook.insert(
                alias.into(),
                zeroclaw_config::schema::WebhookConfig {
                    enabled: true,
                    port: zeroclaw_config::schema::DEFAULT_WEBHOOK_CHANNEL_PORT,
                    ..Default::default()
                },
            );
        }
        config.save().await.unwrap();
        let before = std::fs::read_to_string(&config.config_path).unwrap();
        let mut submission = fresh_submission("bot");
        submission.channels = vec![SelectorChoice::Existing("webhook.selected".into())];

        let errors = apply_with_surface(submission, &mut config, Surface::Cli, all_channels)
            .await
            .expect_err("an existing same-port webhook must be rejected");

        assert!(
            errors.iter().any(|error| {
                error.step == QuickstartStep::Channels
                    && error.field == "channels[0].fields.port"
                    && error.message.contains("8090")
                    && error.message.contains("already-active")
            }),
            "localized port conflict must preserve its field and parameters: {errors:?}"
        );
        let after = std::fs::read_to_string(&config.config_path).unwrap();
        assert_eq!(
            after, before,
            "a rejected Quickstart apply must not rewrite config.toml"
        );
        let reloaded: Config = toml::from_str(&after).unwrap();
        assert!(!reloaded.agents.contains_key("bot"));
        assert_eq!(reloaded.channels.webhook.len(), 2);
    }

    #[tokio::test]
    async fn invalid_auth_config_is_rejected_before_quickstart_persists() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config {
            config_path: dir.path().join("config.toml"),
            data_dir: dir.path().join("data"),
            ..Default::default()
        };
        config.oidc.insert("broken".into(), Default::default());
        config.save().await.unwrap();
        let before = std::fs::read_to_string(&config.config_path).unwrap();

        let errors = apply_with_surface(
            fresh_submission("bot"),
            &mut config,
            Surface::Cli,
            all_channels,
        )
        .await
        .expect_err("invalid auth must prevent Quickstart persistence");

        assert!(errors.iter().any(|error| {
            error.step == QuickstartStep::Agent
                && error.message.contains("authorization config rejected")
        }));
        let after = std::fs::read_to_string(&config.config_path).unwrap();
        assert_eq!(
            after, before,
            "rejected auth config must not rewrite config.toml"
        );
        let reloaded: Config = toml::from_str(&after).unwrap();
        assert!(!reloaded.agents.contains_key("bot"));
    }

    /// A disabled webhook never starts a listener, so it must not block a new
    /// alias from taking the same port.
    #[test]
    fn webhook_channel_allows_duplicate_port_when_existing_alias_is_disabled() {
        let mut cfg = Config::default();
        cfg.channels.webhook.insert(
            "parked".into(),
            zeroclaw_config::schema::WebhookConfig {
                enabled: false,
                port: zeroclaw_config::schema::DEFAULT_WEBHOOK_CHANNEL_PORT,
                ..Default::default()
            },
        );
        let channels = vec![SelectorChoice::Fresh(fresh_channel(
            "webhook",
            "inbound",
            &[("secret", "shared-secret")],
        ))];
        let mut errors = Vec::new();

        let refs = apply_channels(&mut cfg, &channels, &mut errors, None);

        assert!(errors.is_empty(), "apply errors: {errors:?}");
        assert_eq!(refs, ["webhook.inbound"]);
        assert_eq!(
            cfg.channels.webhook["inbound"].port,
            zeroclaw_config::schema::DEFAULT_WEBHOOK_CHANNEL_PORT
        );
    }

    /// Distinct ports are the supported multi-webhook setup and must pass.
    #[test]
    fn webhook_channel_allows_distinct_enabled_ports() {
        let mut cfg = Config::default();
        let channels = vec![
            SelectorChoice::Fresh(fresh_channel("webhook", "first", &[("secret", "secret-a")])),
            SelectorChoice::Fresh(fresh_channel(
                "webhook",
                "second",
                &[("port", "9191"), ("secret", "secret-b")],
            )),
        ];
        let mut errors = Vec::new();

        let refs = apply_channels(&mut cfg, &channels, &mut errors, None);

        assert!(errors.is_empty(), "apply errors: {errors:?}");
        assert_eq!(refs, ["webhook.first", "webhook.second"]);
        assert_eq!(
            cfg.channels.webhook["first"].port,
            zeroclaw_config::schema::DEFAULT_WEBHOOK_CHANNEL_PORT
        );
        assert_eq!(cfg.channels.webhook["second"].port, 9191);
    }

    #[test]
    fn webhook_channel_cli_reports_webhook_port_conflict_error() {
        let mut cfg = Config::default();
        cfg.channels.webhook.insert(
            "existing".into(),
            zeroclaw_config::schema::WebhookConfig {
                enabled: true,
                port: zeroclaw_config::schema::DEFAULT_WEBHOOK_CHANNEL_PORT,
                ..Default::default()
            },
        );
        let mut submission = fresh_submission("bot");
        submission.channels = vec![SelectorChoice::Fresh(fresh_channel(
            "webhook",
            "inbound",
            &[("secret", "shared-secret")],
        ))];

        let errors = validate_only_with_surface(&submission, &cfg, Surface::Cli, all_channels)
            .expect_err("duplicate enabled webhook port must be rejected");

        assert!(
            errors.iter().any(|error| {
                error.step == QuickstartStep::Channels
                    && error.field == "channels[0].fields.port"
                    && error.message.contains("8090")
                    && error.message.contains("existing")
            }),
            "localized port conflict must preserve its field and parameters; got {errors:?}"
        );
    }

    #[test]
    fn webhook_channel_cli_reports_webhook_secret_error() {
        let cfg = Config::default();
        let mut submission = fresh_submission("bot");
        submission.channels = vec![SelectorChoice::Fresh(fresh_channel(
            "webhook",
            "inbound",
            &[("secret", "")],
        ))];

        let errors = validate_only_with_surface(&submission, &cfg, Surface::Cli, all_channels)
            .expect_err("empty webhook secret must be rejected");

        assert!(
            errors.iter().any(|error| {
                error.step == QuickstartStep::Channels
                    && error.field == "channels[0].fields.secret"
                    && !error.message.trim().is_empty()
            }),
            "localized webhook secret validation must preserve its field: {errors:?}"
        );
    }

    #[test]
    fn telegram_channel_fields_reject_unusable_bot_token_values() {
        for value in [
            None,
            Some(""),
            Some("   "),
            Some(zeroclaw_config::traits::UNSET_DISPLAY),
        ] {
            let cfg = Config::default();
            let mut submission = fresh_submission("bot");
            let fields = value.map_or_else(Vec::new, |value| vec![("bot_token", value)]);
            submission.channels = vec![SelectorChoice::Fresh(fresh_channel(
                "telegram", "ops", &fields,
            ))];

            let errors =
                validate_only(&submission, &cfg, all_channels).expect_err("token must be rejected");
            assert!(errors.iter().any(|error| {
                error.step == QuickstartStep::Channels
                    && error.field == "channels[0].fields.bot_token"
                    && error.message.contains("required")
            }));
        }
    }

    #[test]
    fn discord_channel_fields_reject_unusable_bot_token_values() {
        // Discord twin of telegram_channel_fields_reject_unusable_bot_token_values:
        // the quickstart arm calls DiscordConfig::validate_bot_token.
        for value in [
            None,
            Some(""),
            Some("   "),
            Some(zeroclaw_config::traits::UNSET_DISPLAY),
        ] {
            let cfg = Config::default();
            let mut submission = fresh_submission("bot");
            let fields = value.map_or_else(Vec::new, |value| vec![("bot_token", value)]);
            submission.channels = vec![SelectorChoice::Fresh(fresh_channel(
                "discord", "ops", &fields,
            ))];

            let errors =
                validate_only(&submission, &cfg, all_channels).expect_err("token must be rejected");
            assert!(errors.iter().any(|error| {
                error.step == QuickstartStep::Channels
                    && error.field == "channels[0].fields.bot_token"
                    && error.message.contains("required")
            }));
        }
    }

    #[test]
    fn channel_fields_reject_unknown_keys_without_exposing_values() {
        let mut cfg = Config::default();
        let before = serde_json::to_value(&cfg).expect("serialize config");
        let before_dirty_paths = cfg.dirty_paths.clone();
        let mut submission = fresh_submission("bot");
        submission.channels = vec![SelectorChoice::Fresh(fresh_channel(
            "discord",
            "ops",
            &[("unknown_secret", "super-secret-value")],
        ))];
        let mut errors = Vec::new();

        let refs = apply_channels(&mut cfg, &submission.channels, &mut errors, None);

        assert!(refs.is_empty());
        let error = errors
            .iter()
            .find(|error| error.field == "channels[0].fields.unknown_secret")
            .expect("structured unknown-field error");
        assert!(!error.message.contains("super-secret-value"));
        assert_eq!(
            serde_json::to_value(&cfg).expect("serialize config"),
            before
        );
        assert_eq!(cfg.dirty_paths, before_dirty_paths);
    }

    #[test]
    fn channel_fields_reject_valid_but_unadvertised_schema_keys() {
        let mut cfg = Config::default();
        let before = serde_json::to_value(&cfg).expect("serialize config");
        let mut submission = fresh_submission("bot");
        submission.channels = vec![SelectorChoice::Fresh(fresh_channel(
            "telegram",
            "ops",
            &[
                ("bot_token", "123:ABC"),
                ("api_base_url", "https://example.invalid"),
            ],
        ))];
        let mut errors = Vec::new();

        let refs = apply_channels(&mut cfg, &submission.channels, &mut errors, None);

        assert!(refs.is_empty());
        assert!(errors.iter().any(|error| {
            error.field == "channels[0].fields.api_base_url"
                && error.message.contains("not available in Quickstart")
        }));
        assert_eq!(
            serde_json::to_value(&cfg).expect("serialize config"),
            before
        );
    }

    #[test]
    fn channel_fields_materialize_credential_free_channel() {
        let mut cfg = Config::default();
        let mut submission = fresh_submission("bot");
        submission.channels = vec![SelectorChoice::Fresh(fresh_channel(
            "imessage",
            "local",
            &[],
        ))];
        let mut staged = Vec::new();
        let mut errors = Vec::new();

        let applied = apply_into(
            &mut cfg,
            &submission,
            all_channels,
            &mut staged,
            &mut errors,
            None,
        );

        assert!(errors.is_empty(), "apply_into errors: {errors:?}");
        assert!(applied.is_some());
        assert!(channel_exists(&cfg, "imessage", "local"));
    }

    #[tokio::test]
    async fn fresh_whatsapp_web_channel_persists_under_whatsapp_config_family() {
        for submitted_type in ["whatsapp-web", "whatsapp_web"] {
            let mut submission = fresh_submission("bot");
            submission.channels = vec![SelectorChoice::Fresh(fresh_channel(
                submitted_type,
                "personal",
                &[],
            ))];
            submission.peer_groups = vec![zeroclaw_config::presets::QuickstartPeerGroup {
                name: "self_chat".into(),
                channel: format!("{submitted_type}.personal"),
                external_peers: vec!["*".into()],
                ignore: vec![],
            }];

            let (dir, _applied) = apply_to_temp(submission).await;
            let raw = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
            assert!(
                raw.contains("[channels.whatsapp.personal]"),
                "WhatsApp Web quickstart must persist under the canonical WhatsApp config family:\n{raw}"
            );
            assert!(
                !raw.contains("[channels.whatsapp-web.personal]")
                    && !raw.contains("[channels.whatsapp_web.personal]"),
                "Quickstart must not write a non-schema WhatsApp Web table:\n{raw}"
            );

            let reloaded = reload(&dir);
            let whatsapp = reloaded
                .channels
                .whatsapp
                .get("personal")
                .expect("canonical WhatsApp alias persisted");
            let expected_session = dir
                .path()
                .join("state")
                .join("whatsapp-web")
                .join("personal.db")
                .to_string_lossy()
                .into_owned();
            assert_eq!(
                whatsapp.session_path.as_deref(),
                Some(expected_session.as_str())
            );
            assert!(
                whatsapp.is_web_config(),
                "fresh WhatsApp Web entry must seed a Web selector"
            );
            let agent = reloaded.agents.get("bot").expect("agent persisted");
            let bound: Vec<String> = agent.channels.iter().map(|c| c.to_string()).collect();
            assert_eq!(
                bound,
                vec!["whatsapp.personal".to_string()],
                "agent must bind the canonical channel ref"
            );
            let group = reloaded
                .peer_groups
                .get("self_chat")
                .expect("peer group persisted");
            assert_eq!(group.channel, "whatsapp.personal");
        }
    }

    #[tokio::test]
    async fn peer_groups_persist_to_canonical_section() {
        let mut submission = fresh_submission("bot");
        submission.channels = vec![SelectorChoice::Fresh(fresh_channel(
            "telegram",
            "tg",
            &[("bot_token", "tok-a")],
        ))];
        submission.peer_groups = vec![zeroclaw_config::presets::QuickstartPeerGroup {
            name: "team".into(),
            channel: "telegram.tg".into(),
            external_peers: vec!["*".into()],
            ignore: vec![],
        }];

        let (dir, _applied) = apply_to_temp(submission).await;
        let raw = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(
            raw.contains("[peer_groups.team]"),
            "Quickstart must serialize peer groups through canonical snake_case paths:\n{raw}"
        );
        assert!(
            !raw.contains("[peer-groups.team]"),
            "Quickstart must not write the stale kebab-case peer-groups path:\n{raw}"
        );

        let reloaded = reload(&dir);
        let group = reloaded
            .peer_groups
            .get("team")
            .expect("peer group persisted");
        assert_eq!(group.channel, "telegram.tg");
        assert_eq!(group.external_peers, vec!["*".to_string()]);
    }

    #[test]
    fn model_listing_unsupported_classification_preserves_typed_error_chain() {
        use zeroclaw_providers::catalog::model_listing_is_unsupported;
        let direct = anyhow::Error::new(zeroclaw_api::model_provider::ModelListingUnsupportedError);
        assert!(model_listing_is_unsupported(&direct));

        let wrapped =
            anyhow::Error::new(zeroclaw_api::model_provider::ModelListingUnsupportedError)
                .context("configured provider wrapper");
        assert!(model_listing_is_unsupported(&wrapped));

        let actionable = anyhow::Error::msg("HTTP 401 Unauthorized");
        assert!(!model_listing_is_unsupported(&actionable));
    }

    #[tokio::test]
    async fn configured_static_catalog_provider_preserves_typed_live_listing_boundary() {
        let mut config = Config::default();
        config
            .providers
            .models
            .ensure("bedrock", "static")
            .expect("bedrock fixture profile");
        let provider =
            zeroclaw_providers::create_model_provider_from_ref(&config, "bedrock.static")
                .expect("configured Bedrock provider should construct");
        let error = zeroclaw_providers::ProviderDispatch::from_ref(&*provider)
            .list_models_with_pricing()
            .await
            .expect_err("Bedrock intentionally has no live listing endpoint");

        assert!(zeroclaw_providers::catalog::model_listing_is_unsupported(
            &error
        ));
        let (models_dev, openrouter) = zeroclaw_providers::catalog::catalog_source_for("bedrock")
            .expect("Bedrock must have a canonical family catalog source");
        assert_eq!(models_dev, Some("amazon-bedrock"));
        assert_eq!(openrouter, None);
    }

    #[test]
    fn model_provider_is_local_classifies_configured_refs_by_family() {
        assert!(model_provider_is_local("hailo_ollama"));
        assert!(model_provider_is_local("hailo_ollama.edge"));
        assert!(model_provider_is_local("ollama.local"));
        assert!(!model_provider_is_local("openai.primary"));
    }

    #[tokio::test]
    async fn model_catalog_with_config_uses_native_endpoint_when_credentialed() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // Native /models endpoint advertising a model that is NOT in the
        // static models.dev snapshot (a freshly released Grok).
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [
                    {"id": "grok-4.5-native-only"},
                    {"id": "grok-4.3"}
                ]
            })))
            .mount(&server)
            .await;

        let mut config = Config::default();
        config.providers.models.xai.insert(
            "default".to_string(),
            zeroclaw_config::schema::XaiModelProviderConfig {
                base: zeroclaw_config::schema::ModelProviderConfig {
                    api_key: Some("xai-test-key".to_string()),
                    uri: Some(server.uri()),
                    ..Default::default()
                },
            },
        );

        let (models, _pricing, live) =
            model_catalog_with_config_result(Some(&config), "xai.default")
                .await
                .expect("configured native catalog should succeed");

        assert!(live, "credentialed native listing must report live=true");
        assert!(
            models.iter().any(|m| m == "grok-4.5-native-only"),
            "native /models result must surface the freshly-released model \
             that models.dev does not carry; got {models:?}"
        );
    }

    #[tokio::test]
    async fn model_catalog_with_config_resolves_named_alias_endpoint() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .and(header("x-route", "named-alias"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "grok-named-alias-native"}]
            })))
            .expect(2)
            .mount(&server)
            .await;

        let mut config = Config::default();
        // Non-default alias name to prove the dotted ref targets it precisely.
        config.providers.models.xai.insert(
            "prod".to_string(),
            zeroclaw_config::schema::XaiModelProviderConfig {
                base: zeroclaw_config::schema::ModelProviderConfig {
                    api_key: Some("xai-test-key".to_string()),
                    uri: Some(server.uri()),
                    extra_headers: [("X-Route".to_string(), "named-alias".to_string())]
                        .into_iter()
                        .collect(),
                    ..Default::default()
                },
            },
        );

        let (models, _pricing, live) = model_catalog_with_config_result(Some(&config), "xai.prod")
            .await
            .expect("configured alias catalog should succeed");

        assert!(live);
        assert!(
            models.iter().any(|m| m == "grok-named-alias-native"),
            "dotted `<family>.<alias>` selector must resolve that alias's \
             configured endpoint; got {models:?}"
        );

        let (bare_models, _pricing, bare_live) =
            model_catalog_with_config_result(Some(&config), "prod")
                .await
                .expect("unique bare alias catalog should resolve canonically");
        assert!(bare_live);
        assert!(
            bare_models.iter().any(|m| m == "grok-named-alias-native"),
            "unique bare alias selector must resolve the same configured endpoint; \
             got {bare_models:?}"
        );
    }

    #[tokio::test]
    async fn model_catalog_for_fields_lists_from_the_entered_uri() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // A llama.cpp server away from the family default, entered at the
        // Quickstart `uri` prompt before the model is picked.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "served-at-the-entered-uri"}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let fields =
            std::collections::HashMap::from([("uri".to_string(), format!("{}/v1", server.uri()))]);

        let (models, _pricing, live) = model_catalog_for_fields("llamacpp", &fields).await;

        assert!(
            live,
            "the entered endpoint answered, so the catalog is live"
        );
        assert!(
            models.iter().any(|m| m == "served-at-the-entered-uri"),
            "the catalog must come from the entered uri; got {models:?}"
        );
    }

    #[tokio::test]
    async fn model_catalog_with_config_rejects_unknown_dotted_alias() {
        let config = Config::default();
        let error = model_catalog_with_config_result(Some(&config), "hailo_ollama.typo")
            .await
            .expect_err("unknown dotted aliases must fail before default provider construction");
        assert!(
            error.to_string().contains("does not exist"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn configured_catalog_error_does_not_fall_back_to_public_family() {
        const USER: &str = "catalog-user";
        const PASSWORD: &str = "s3cr3t-password";
        const SIGNATURE: &str = "signed-query-value";

        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(401))
            .expect(1)
            .mount(&server)
            .await;
        let mut endpoint = reqwest::Url::parse(&server.uri()).expect("fake server URL");
        endpoint
            .set_username(USER)
            .expect("test URL should accept userinfo");
        endpoint
            .set_password(Some(PASSWORD))
            .expect("test URL should accept password");
        endpoint.set_query(Some(&format!("signature={SIGNATURE}")));

        let mut config = Config::default();
        config.providers.models.xai.insert(
            "private".to_string(),
            zeroclaw_config::schema::XaiModelProviderConfig {
                base: zeroclaw_config::schema::ModelProviderConfig {
                    api_key: Some("expired-key".to_string()),
                    uri: Some(endpoint.to_string()),
                    ..Default::default()
                },
            },
        );

        let error = model_catalog_with_config_result(Some(&config), "xai.private")
            .await
            .expect_err("configured profile rejection must not become a public family catalog");
        let error = error.to_string();
        assert!(error.contains("catalog failed"));
        for secret in [USER, PASSWORD, SIGNATURE] {
            assert!(
                !error.contains(secret),
                "catalog error leaked {secret}: {error}"
            );
        }
        assert!(
            error.contains("127.0.0.1"),
            "catalog error should retain a safe endpoint diagnostic: {error}"
        );
    }

    #[tokio::test]
    async fn configured_catalog_construction_error_redacts_key_excerpt() {
        const SECRET: &str = "xai-syntheticSecretValue12345";

        let mut config = Config::default();
        config.providers.models.openai.insert(
            "mismatch".to_string(),
            zeroclaw_config::schema::OpenAIModelProviderConfig {
                base: zeroclaw_config::schema::ModelProviderConfig {
                    api_key: Some(SECRET.to_string()),
                    ..Default::default()
                },
            },
        );

        let error = model_catalog_with_config_result(Some(&config), "openai.mismatch")
            .await
            .expect_err("mismatched credential prefix must reject provider construction")
            .to_string();
        assert!(error.contains("could not be constructed"), "{error}");
        assert!(!error.contains("xai-"), "credential prefix leaked: {error}");
        assert!(
            !error.contains("synthetic"),
            "credential excerpt leaked: {error}"
        );
        assert!(
            error.contains("[REDACTED]"),
            "redaction marker missing: {error}"
        );
    }

    #[tokio::test]
    async fn configured_empty_catalog_remains_authoritative() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use zeroclaw_config::schema::{HailoOllamaModelProviderConfig, ModelProviderConfig};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/tags"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "models": []
            })))
            .expect(1)
            .mount(&server)
            .await;
        let mut config = Config::default();
        config.providers.models.hailo_ollama.insert(
            "empty".to_string(),
            HailoOllamaModelProviderConfig {
                base: ModelProviderConfig {
                    uri: Some(server.uri()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );

        let (models, pricing, live) =
            model_catalog_with_config_result(Some(&config), "hailo_ollama.empty")
                .await
                .expect("reachable empty catalog is a valid configured-profile result");
        assert!(models.is_empty());
        assert!(pricing.is_none());
        assert!(live);
    }

    #[tokio::test]
    async fn model_catalog_with_config_preserves_hailo_alias_headers() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use zeroclaw_config::schema::{HailoOllamaModelProviderConfig, ModelProviderConfig};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/tags"))
            .and(header("x-route", "canary"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"models": [{"name": "qwen3:1.7b"}]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let mut config = Config::default();
        config.providers.models.hailo_ollama.insert(
            "edge".to_string(),
            HailoOllamaModelProviderConfig {
                base: ModelProviderConfig {
                    uri: Some(server.uri()),
                    extra_headers: [("X-Route".to_string(), "canary".to_string())]
                        .into_iter()
                        .collect(),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let (models, _pricing, live) =
            model_catalog_with_config_result(Some(&config), "hailo_ollama.edge")
                .await
                .expect("configured Hailo catalog should succeed");
        assert!(live);
        assert_eq!(models, vec!["qwen3:1.7b"]);
    }

    #[tokio::test]
    async fn quickstart_context_window_enrichment_uses_its_own_short_budget() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(std::time::Duration::from_secs(4))
                    .set_body_json(serde_json::json!({
                        "data": [{
                            "id": "slow-model",
                            "context_length": 8192
                        }]
                    })),
            )
            .mount(&server)
            .await;
        let provider_config = zeroclaw_config::schema::ModelProviderConfig {
            model: Some("slow-model".into()),
            uri: Some(server.uri()),
            ..Default::default()
        };

        let result = fetch_quickstart_context_window("groq", &provider_config).await;

        assert_eq!(result, None, "slow enrichment should degrade to fallback");
    }

    #[tokio::test]
    async fn supervised_quickstart_reports_goal_publication_before_ordinary_errors() {
        use std::sync::Arc;

        let directory = tempfile::tempdir().unwrap();
        let control_plane =
            crate::control_plane::ControlPlaneHandle::open(directory.path()).unwrap();
        for published in [false, true] {
            let mut config = Config::default();
            config.goal.enabled = true;
            let authority = crate::LiveConfigAuthority::for_tests(config.clone());
            config.goal.enabled = false;
            let mut cutover = crate::daemon::begin_live_goal_policy_cutover_with(
                Arc::new(zeroclaw_goal::GoalExecutionRestartCoordinator::new()),
                control_plane.goal_store().unwrap(),
                &authority.live_handle(),
                &config,
            )
            .await
            .unwrap();
            cutover.retain_primary_error(anyhow::Error::msg("internal fixture cause"));
            let errors = vec![
                QuickstartError::new(QuickstartStep::Agent, "first", "first original error"),
                QuickstartError::new(QuickstartStep::Agent, "second", "second original error"),
            ];
            let outcome = if published {
                Ok(QuickstartApplyOutcome::CommittedWithSideEffectErrors {
                    agent: AppliedAgent {
                        alias: "fixture".into(),
                        model_provider: String::new(),
                        risk_profile: String::new(),
                        runtime_profile: String::new(),
                        channels: Vec::new(),
                        memory_backend: String::new(),
                    },
                    errors: errors.clone(),
                })
            } else {
                Err(errors.clone())
            };
            let (outcome, detail) = QuickstartCommitCompletion {
                published,
                outcome,
                cutover: Some(cutover),
                surface: Surface::Tui,
            }
            .finish_for_response()
            .await;
            let rows = match (published, outcome) {
                (
                    true,
                    Ok(QuickstartApplyOutcome::CommittedWithSideEffectErrors { errors, .. }),
                )
                | (false, Err(errors)) => errors,
                other => panic!("outcome changed publication classification: {other:?}"),
            };
            assert_eq!(&rows[1..], errors.as_slice());
            assert!(rows[0].message.contains("Goals cancelled:"));
            assert!(!rows[0].message.contains("internal fixture cause"));
            assert_eq!(
                rows[0].message.contains("Agent saved and published"),
                published
            );
            assert_eq!(
                serde_json::to_value(QuickstartApplyResponse {
                    result: serde_json::json!({"kind": "errors", "errors": rows}),
                    detail,
                })
                .unwrap()["detail"],
                serde_json::json!({
                    "kind": "goal_policy_completion_failed",
                    "published": published,
                    "cancelled_goals": 0,
                })
            );
        }
        let detail = serde_json::to_value(QuickstartApplyDetail::GoalPolicyCompletionFailed {
            published: false,
            cancelled_goals: None,
        })
        .unwrap();
        assert!(detail.get("cancelled_goals").is_none());
        assert_eq!(
            serde_json::to_value(QuickstartApplyDetail::GoalPolicyPreparationFailed).unwrap(),
            serde_json::json!({"kind": "goal_policy_preparation_failed"})
        );
    }

    /// Post-commit personality failure must not strand the committed
    /// quickstart: the staged apply publishes the persisted config first,
    /// then installs the personality files. When the install fails (the
    /// destination exists as a directory, so the staged tempfile cannot
    /// persist onto it), the outcome is
    /// [`QuickstartApplyOutcome::CommittedWithSideEffectErrors`] — the
    /// publication stands (pair revision advanced, agent live, config on
    /// disk) and the personality error is reported truthfully. Nothing is
    /// rolled back to restore the files.
    #[tokio::test]
    async fn committed_quickstart_publishes_despite_personality_install_failure() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        let config = Config {
            config_path: config_path.clone(),
            data_dir: tmp.path().join("data"),
            ..Config::default()
        };
        let authority = crate::LiveConfigAuthority::new(config);
        let published_before = authority.published_revision();

        let commit = authority.begin_config_commit().await.unwrap();
        let mut working = commit.current_config();

        // Force the post-commit install to fail: the destination file
        // exists as a directory, so `tempfile.persist` cannot land the
        // staged personality write onto it.
        let workspace = working.agent_workspace_dir("pfail");
        std::fs::create_dir_all(workspace.join("IDENTITY.md"))
            .expect("seed the personality-destination blocker");

        let submission = BuilderSubmission {
            model_provider: SelectorChoice::Fresh(ModelProviderChoice {
                provider_type: "anthropic".into(),
                alias: "primary".into(),
                model: "claude-sonnet-4-5".into(),
                fields: std::collections::HashMap::from([(
                    "api_key".to_string(),
                    "sk-test".to_string(),
                )]),
            }),
            risk_profile: SelectorChoice::Fresh("balanced".into()),
            runtime_profile: SelectorChoice::Fresh("balanced".into()),
            memory: SelectorChoice::Fresh(MemoryChoice::Sqlite),
            channels: vec![],
            peer_groups: vec![],
            agent: AgentIdentity {
                name: "pfail".into(),
                system_prompt: "You are a test assistant.".into(),
                personality_file: None,
                personality_files: vec![QuickstartPersonalityFile {
                    filename: "IDENTITY.md".into(),
                    content: "identity body".into(),
                }],
            },
        };

        // Staging is pure preparation: nothing on disk changes, so the
        // destination blocker above survives into the commit phase.
        let staged = stage_apply(submission, &mut working, Surface::Tui, all_channels)
            .expect("a valid submission must stage cleanly");
        let revision = commit
            .next_revision()
            .expect("a fresh epoch must allocate a revision");

        let completion = complete_staged_apply_as_commit(staged, &commit, revision).await;
        assert!(completion.published);
        commit.release_serialization();
        let (outcome, detail) = completion.finish_for_response().await;
        assert!(
            detail.is_none(),
            "inert cutover must not label an ordinary error"
        );
        let (agent, errors) = match outcome {
            Ok(QuickstartApplyOutcome::CommittedWithSideEffectErrors { agent, errors }) => {
                (agent, errors)
            }
            other => panic!(
                "a personality failure after the committed publication must be \
                 reported as CommittedWithSideEffectErrors, got {other:?}"
            ),
        };
        assert_eq!(agent.alias, "pfail");
        assert_eq!(
            errors.len(),
            1,
            "ordinary failure must not be duplicated: {errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|error| error.field == "personality_files"),
            "the personality install failure must be reported truthfully: {errors:?}"
        );

        // The committed config is PUBLISHED despite the side-effect
        // failure: the pair advanced and the agent is live.
        let handle = authority.live_handle();
        let (published, revision_after) = handle.snapshot_with_revision();
        assert!(
            revision_after.succeeds_within_epoch(&published_before),
            "the publication must stand — the pair revision advanced"
        );
        assert!(
            published.agents.contains_key("pfail"),
            "the committed agent must be live in the published pair"
        );
        // ...and the committed config is on disk.
        let raw =
            std::fs::read_to_string(&config_path).expect("the committed config must be persisted");
        assert!(
            raw.contains("pfail"),
            "the persisted config must carry the committed agent"
        );
    }
}
