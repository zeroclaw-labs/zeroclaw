//! Telegram `/agents` — list agents, open a per-agent card (activate the
//! shared operator bot, bind a dedicated Managed Bot, manage that bot),
//! onboard new agents through a short interactive wizard, and edit the bot
//! profile (name / description / short description / avatar).
//!
//! Pure builder + parser layer (no HTTP, no config mutation): every function
//! returns text + an inline keyboard, or parses a `callback_data` string. The
//! Telegram channel layer (`neuro-channels`) drives the HTTP calls, config
//! mutation, and wizard state, mirroring `knopka_ui` / `cron::task_ui`.

use crate::ops::{AgentSummary, McpServerRow};
use neuro_config::schema::BotUiLanguage;

const CALLBACK_PREFIX: &str = "agents:";

/// A rendered `/agents` card: HTML text plus an inline keyboard.
#[derive(Debug, Clone)]
pub struct AgentsPage {
    pub text: String,
    pub keyboard: serde_json::Value,
}

/// Decoded `agents:*` inline-keyboard action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentsAction {
    /// Re-render the agent list.
    List,
    /// Open the per-agent card (bind / activate / manage).
    Card(String),
    /// Make the given agent active on the operator bot.
    Activate(String),
    /// Same as [`Self::Activate`], tapped on the list: re-render the list so
    /// the ✅ marker moves.
    Pick(String),
    /// Profile → «Connect bot»: choose how to attach a Telegram bot.
    Connect(String),
    /// Connect bot: the operator pastes their own token next.
    BotToken(String),
    /// Connect bot: create the bot through the AIWorkers gateway.
    BotGateway(String),
    /// Open the dedicated-bot manage submenu.
    Manage(String),
    /// Unbind the dedicated Telegram bot from this agent.
    Unbind(String),
    /// Ask for confirmation before deleting this agent.
    Delete(String),
    /// Delete this agent (config cascade, cron jobs, workspace archived).
    DeleteConfirm(String),
    /// Restrict the dedicated bot to its owner (`setManagedBotAccessSettings`).
    RestrictAccess(String),
    /// Open the dedicated bot to everyone.
    UnrestrictAccess(String),
    /// Rotate the dedicated bot token via the manager Bot API.
    RotateToken(String),
    /// Attach an unmatched managed-bot creation to this agent.
    Assign(String),
    /// Open the bot-profile submenu for a specific agent (from its card).
    ProfileFor(String),
    /// Open the per-agent MCP grant / connect page.
    Mcp(String),
    /// Grant or revoke one MCP server for an agent (`alias:server:on|off`).
    McpToggle {
        alias: String,
        server: String,
        grant: bool,
    },
    /// Grant every configured MCP server to this agent.
    McpEnable(String),
    /// Clear this agent's MCP bundles (no servers granted).
    McpDisable(String),
    /// Update a git-pinned builtin MCP server to upstream's latest rev, then
    /// re-render this agent's MCP card.
    McpUpdate { alias: String, server: String },
    /// Ask the operator to paste this server's secret as the next chat
    /// message (fallback when no HTTPS Mini App origin is available).
    McpKey { alias: String, server: String },
    /// Ask to confirm deleting the stored MCP token.
    McpTokenDelete { alias: String, server: String },
    /// Delete the stored MCP token (revoked on the server when possible).
    McpTokenDeleteConfirm { alias: String, server: String },
    /// Check whether the Telegram-bot login for an MCP server was confirmed.
    McpLoginCheck { alias: String, server: String },
    /// Profile → «Config»: page `n` of the agent's editable fields.
    ConfigTab { alias: String, page: usize },
    /// Open one config field for editing (toggle / variant list / text prompt).
    ConfigEdit { alias: String, field: String },
    /// Flip a boolean config field.
    ConfigToggle { alias: String, field: String },
    /// Pick the `idx`-th variant of an enum config field.
    ConfigVariant {
        alias: String,
        field: String,
        idx: usize,
    },
    /// Add a value: the operator sends `field value` next.
    ConfigAdd(String),
    /// Profile → «Key & model» page.
    KeyModel(String),
    /// Pin the agent to an existing keyed provider entry.
    KeyPin { alias: String, reference: String },
    /// Store a key of its own for this agent (the key is sent next).
    KeyNew(String),
    /// Set the model on the agent's pinned provider entry (sent next).
    KeyModelSet(String),
    /// Type a custom model id (sent next).
    KeyModelCustom(String),
    /// Pick the `idx`-th chat model the agent's key is allowed to use.
    KeyModelPick { alias: String, idx: usize },
    /// Buy menu: roles and plans to issue an AIWorkers key from.
    KeyBuyMenu(String),
    /// Plans of one role, filtered by billing period.
    KeyBuyRole {
        alias: String,
        role: String,
        period: String,
    },
    /// Price confirmation for `offer` (`r.<role>` | `p.<plan id>`) / `period`.
    KeyBuyConfirm {
        alias: String,
        offer: String,
        period: String,
    },
    /// Issue the key (charged to the agent balance) and pin it to the agent.
    KeyBuy {
        alias: String,
        offer: String,
        period: String,
    },
    /// Profile → «Security»: autonomy level, switches and policy lists.
    SecurityMenu(String),
    /// Flip one security switch (`ws` | `med` | `hi`); risky flips ask first.
    SecurityToggle { alias: String, key: String },
    /// Apply a security value (`level` or a switch) after any confirmation.
    SecuritySet {
        alias: String,
        key: String,
        value: String,
    },
    /// Apply a security value the operator already confirmed.
    SecurityApply {
        alias: String,
        key: String,
        value: String,
    },
    /// Pick the autonomy level.
    SecurityLevelMenu(String),
    /// Page `page` of a policy list (`cmd` | `path` | `tool` | `ask` | `auto`).
    SecurityList {
        alias: String,
        key: String,
        page: usize,
    },
    /// Remove the `idx`-th entry of a policy list.
    SecurityRemove {
        alias: String,
        key: String,
        idx: usize,
    },
    /// Add entries to a policy list (sent next, comma-separated).
    SecurityAdd { alias: String, key: String },
    /// Drop an external bot (by alias) from the list; the bot itself is untouched.
    ExtRemove(String),
    /// Start the new-agent wizard.
    New,
    /// New-agent kind: own Telegram bot (bind, no activate).
    KindDedicated,
    /// New-agent kind: lives on the operator bot (switchable).
    KindInteractive,
    /// Persona choice: use the default personality template.
    PersonaDefault,
    /// Persona choice: use a role preset (assistant, seller, ...).
    PersonaRole(String),
    /// Persona choice: send a custom SOUL.md as the next message.
    PersonaCustom,
    /// Persona choice: quick-create with all defaults.
    PersonaSkip,
    /// Optional AGENTS.md: send it as the next message.
    AgentsMdSet,
    /// Optional AGENTS.md: skip.
    AgentsMdSkip,
    /// Model choice: dotted provider ref, or `keep` for the default.
    Model(String),
    /// Abort the wizard.
    Cancel,
    /// Open the bot-profile submenu.
    Profile,
    /// Profile edit: set the bot name (next message).
    ProfileSetName,
    /// Profile edit: set the long description (next message).
    ProfileSetDescription,
    /// Profile edit: set the short description (next message).
    ProfileSetShort,
    /// Open the avatar submenu (upload / generate / remove).
    AvatarMenu,
    /// Profile edit: set the avatar (next photo/animation upload).
    ProfileSetAvatar,
    /// Avatar: generate a self-portrait from the agent persona.
    AvatarGenSelf,
    /// Avatar: generate from a text prompt (asks for the prompt next).
    AvatarGenPrompt,
    /// Profile edit: remove the avatar.
    ProfileRemoveAvatar,
}

/// One step of the new-agent wizard / profile editor. Steps prefixed `Await`
/// expect the operator's next free-text (or photo) message; the rest are
/// button-driven and must not swallow plain text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WizardStep {
    SelectKind,
    AwaitName,
    SelectPersona,
    AwaitCustomSoul,
    SelectAgentsMd,
    AwaitAgentsMd,
    SelectModel,
    AwaitProfileName,
    AwaitProfileDescription,
    AwaitProfileShort,
    AwaitAvatar,
    AwaitAvatarPrompt,
    AwaitBotToken,
    /// Config tab: the new value for `draft.config_field`.
    AwaitConfigValue,
    /// Config tab: `field value` for a field the operator names.
    AwaitConfigAdd,
    /// Key & model: an API key of the agent's own.
    AwaitProviderKey,
    /// Key & model: the model id for the pinned provider entry.
    AwaitProviderModel,
    /// Security: entries for the policy list named by `draft.config_field`.
    AwaitSecurityAdd,
}

impl WizardStep {
    /// Whether this step consumes the operator's next plain-text message.
    #[must_use]
    pub fn awaits_text(self) -> bool {
        matches!(
            self,
            WizardStep::AwaitName
                | WizardStep::AwaitCustomSoul
                | WizardStep::AwaitAgentsMd
                | WizardStep::AwaitProfileName
                | WizardStep::AwaitProfileDescription
                | WizardStep::AwaitProfileShort
                | WizardStep::AwaitAvatarPrompt
                | WizardStep::AwaitBotToken
                | WizardStep::AwaitConfigValue
                | WizardStep::AwaitConfigAdd
                | WizardStep::AwaitProviderKey
                | WizardStep::AwaitProviderModel
                | WizardStep::AwaitSecurityAdd
        )
    }

    /// Whether this step consumes the operator's next photo/animation.
    #[must_use]
    pub fn awaits_photo(self) -> bool {
        matches!(self, WizardStep::AwaitAvatar)
    }
}

/// Accumulated new-agent draft carried across wizard steps.
#[derive(Debug, Clone, Default)]
pub struct NewAgentDraft {
    pub name: String,
    /// Custom SOUL.md text; `None` = use the default template.
    pub soul: Option<String>,
    /// Custom AGENTS.md text; `None` = use the default template.
    pub agents_md: Option<String>,
    /// Dotted model-provider ref; `None` = keep the default.
    pub model_provider: Option<String>,
    /// `true` = dedicated Telegram bot; `false` = interactive on the operator bot.
    /// Source of truth for the in-progress wizard only (not persisted).
    pub dedicated: Option<bool>,
    /// Agent alias that profile edits apply to. Empty = the operator-bot
    /// active agent (list-footer profile flow).
    pub target_alias: String,
    /// Config tab: the field being edited (in-progress wizard state only).
    pub config_field: String,
}

/// Live wizard state stored per chat while onboarding an agent or editing the
/// bot profile.
#[derive(Debug, Clone)]
pub struct AgentWizard {
    pub step: WizardStep,
    pub draft: NewAgentDraft,
}

impl AgentWizard {
    /// Fresh new-agent wizard: first ask dedicated vs interactive.
    #[must_use]
    pub fn new_agent() -> Self {
        Self {
            step: WizardStep::SelectKind,
            draft: NewAgentDraft::default(),
        }
    }

    /// Profile-edit wizard awaiting a single value.
    #[must_use]
    pub fn profile_edit(step: WizardStep) -> Self {
        Self::profile_edit_for(step, "")
    }

    /// Profile-edit wizard targeting a specific agent (card flow).
    #[must_use]
    pub fn profile_edit_for(step: WizardStep, target_alias: impl Into<String>) -> Self {
        Self {
            step,
            draft: NewAgentDraft {
                target_alias: target_alias.into(),
                ..NewAgentDraft::default()
            },
        }
    }
}

impl AgentWizard {
    /// Config / key-and-model wizard awaiting a single value for `field`.
    #[must_use]
    pub fn config_edit(
        step: WizardStep,
        target_alias: impl Into<String>,
        field: impl Into<String>,
    ) -> Self {
        Self {
            step,
            draft: NewAgentDraft {
                target_alias: target_alias.into(),
                config_field: field.into(),
                ..NewAgentDraft::default()
            },
        }
    }
}

/// Parse an `agents:*` callback into an [`AgentsAction`].
pub fn parse_agents_callback(data: &str) -> Option<AgentsAction> {
    let rest = data.strip_prefix(CALLBACK_PREFIX)?;
    match rest {
        "list" | "refresh" => return Some(AgentsAction::List),
        "new" => return Some(AgentsAction::New),
        "cancel" => return Some(AgentsAction::Cancel),
        "profile" => return Some(AgentsAction::Profile),
        "avatar" => return Some(AgentsAction::AvatarMenu),
        _ => {}
    }
    let (kind, arg) = rest.split_once(':')?;
    match kind {
        "card" if !arg.is_empty() => Some(AgentsAction::Card(arg.to_string())),
        "activate" if !arg.is_empty() => Some(AgentsAction::Activate(arg.to_string())),
        "pick" if !arg.is_empty() => Some(AgentsAction::Pick(arg.to_string())),
        "connect" if !arg.is_empty() => Some(AgentsAction::Connect(arg.to_string())),
        "bottoken" if !arg.is_empty() => Some(AgentsAction::BotToken(arg.to_string())),
        "botgw" if !arg.is_empty() => Some(AgentsAction::BotGateway(arg.to_string())),
        "manage" if !arg.is_empty() => Some(AgentsAction::Manage(arg.to_string())),
        "unbind" if !arg.is_empty() => Some(AgentsAction::Unbind(arg.to_string())),
        "delete" if !arg.is_empty() => Some(AgentsAction::Delete(arg.to_string())),
        "delok" if !arg.is_empty() => Some(AgentsAction::DeleteConfirm(arg.to_string())),
        "restrict" if !arg.is_empty() => Some(AgentsAction::RestrictAccess(arg.to_string())),
        "unrestrict" if !arg.is_empty() => Some(AgentsAction::UnrestrictAccess(arg.to_string())),
        "rotate" if !arg.is_empty() => Some(AgentsAction::RotateToken(arg.to_string())),
        "assign" if !arg.is_empty() => Some(AgentsAction::Assign(arg.to_string())),
        "editprofile" if !arg.is_empty() => Some(AgentsAction::ProfileFor(arg.to_string())),
        "mcp" if !arg.is_empty() => Some(AgentsAction::Mcp(arg.to_string())),
        "cfg" if !arg.is_empty() => Some(AgentsAction::ConfigTab {
            alias: arg.to_string(),
            page: 0,
        }),
        "cfgp" => {
            let (alias, page) = arg.split_once(':')?;
            (!alias.is_empty()).then_some(())?;
            Some(AgentsAction::ConfigTab {
                alias: alias.to_string(),
                page: page.parse().ok()?,
            })
        }
        "cfge" | "cfgt" => {
            let (alias, field) = arg.split_once(':')?;
            if alias.is_empty() || field.is_empty() {
                return None;
            }
            let (alias, field) = (alias.to_string(), field.to_string());
            Some(if kind == "cfge" {
                AgentsAction::ConfigEdit { alias, field }
            } else {
                AgentsAction::ConfigToggle { alias, field }
            })
        }
        "cfgv" => {
            let mut parts = arg.splitn(3, ':');
            let alias = parts.next().filter(|s| !s.is_empty())?;
            let field = parts.next().filter(|s| !s.is_empty())?;
            let idx = parts.next()?.parse().ok()?;
            Some(AgentsAction::ConfigVariant {
                alias: alias.to_string(),
                field: field.to_string(),
                idx,
            })
        }
        "cfga" if !arg.is_empty() => Some(AgentsAction::ConfigAdd(arg.to_string())),
        "km" if !arg.is_empty() => Some(AgentsAction::KeyModel(arg.to_string())),
        "kmk" if !arg.is_empty() => Some(AgentsAction::KeyNew(arg.to_string())),
        "kmm" if !arg.is_empty() => Some(AgentsAction::KeyModelSet(arg.to_string())),
        "sec" if !arg.is_empty() => Some(AgentsAction::SecurityMenu(arg.to_string())),
        "secv" if !arg.is_empty() => Some(AgentsAction::SecurityLevelMenu(arg.to_string())),
        "secb" | "seca" => {
            let (alias, key) = arg.split_once(':')?;
            if alias.is_empty() || key.is_empty() {
                return None;
            }
            let (alias, key) = (alias.to_string(), key.to_string());
            Some(if kind == "secb" {
                AgentsAction::SecurityToggle { alias, key }
            } else {
                AgentsAction::SecurityAdd { alias, key }
            })
        }
        "secy" | "secz" => {
            let mut parts = arg.splitn(3, ':');
            let alias = parts.next().filter(|s| !s.is_empty())?.to_string();
            let key = parts.next().filter(|s| !s.is_empty())?.to_string();
            let value = parts.next().filter(|s| !s.is_empty())?.to_string();
            Some(if kind == "secy" {
                AgentsAction::SecuritySet { alias, key, value }
            } else {
                AgentsAction::SecurityApply { alias, key, value }
            })
        }
        "secl" | "secr" => {
            let mut parts = arg.splitn(3, ':');
            let alias = parts.next().filter(|s| !s.is_empty())?.to_string();
            let key = parts.next().filter(|s| !s.is_empty())?.to_string();
            let n: usize = parts.next()?.parse().ok()?;
            Some(if kind == "secl" {
                AgentsAction::SecurityList {
                    alias,
                    key,
                    page: n,
                }
            } else {
                AgentsAction::SecurityRemove { alias, key, idx: n }
            })
        }
        "kmo" if !arg.is_empty() => Some(AgentsAction::KeyModelCustom(arg.to_string())),
        "kmr" => {
            let mut parts = arg.splitn(3, ':');
            let alias = parts.next().filter(|s| !s.is_empty())?.to_string();
            let role = parts.next().filter(|s| !s.is_empty())?.to_string();
            let period = parts
                .next()
                .filter(|s| matches!(*s, "week" | "month"))?
                .to_string();
            Some(AgentsAction::KeyBuyRole {
                alias,
                role,
                period,
            })
        }
        "kmq" => {
            let (alias, idx) = arg.rsplit_once(':')?;
            Some(AgentsAction::KeyModelPick {
                alias: alias.to_string(),
                idx: idx.parse().ok()?,
            })
        }
        "kms" if !arg.is_empty() => Some(AgentsAction::KeyBuyMenu(arg.to_string())),
        "kmc" | "kmb" => {
            let mut parts = arg.splitn(3, ':');
            let alias = parts.next().filter(|s| !s.is_empty())?.to_string();
            let offer = parts.next().filter(|s| !s.is_empty())?.to_string();
            let period = parts.next().filter(|s| !s.is_empty())?.to_string();
            Some(if kind == "kmc" {
                AgentsAction::KeyBuyConfirm {
                    alias,
                    offer,
                    period,
                }
            } else {
                AgentsAction::KeyBuy {
                    alias,
                    offer,
                    period,
                }
            })
        }
        "kmp" => {
            let (alias, reference) = arg.split_once(':')?;
            if alias.is_empty() || reference.is_empty() {
                return None;
            }
            Some(AgentsAction::KeyPin {
                alias: alias.to_string(),
                reference: reference.to_string(),
            })
        }
        "mon" if !arg.is_empty() => Some(AgentsAction::McpEnable(arg.to_string())),
        "moff" if !arg.is_empty() => Some(AgentsAction::McpDisable(arg.to_string())),
        "mtg" => {
            let mut parts = arg.splitn(3, ':');
            let alias = parts.next().filter(|s| !s.is_empty())?;
            let server = parts.next().filter(|s| !s.is_empty())?;
            let grant = match parts.next() {
                Some("on") => true,
                Some("off") => false,
                _ => return None,
            };
            Some(AgentsAction::McpToggle {
                alias: alias.to_string(),
                server: server.to_string(),
                grant,
            })
        }
        "mup" => {
            let mut parts = arg.splitn(2, ':');
            let alias = parts.next().filter(|s| !s.is_empty())?;
            let server = parts.next().filter(|s| !s.is_empty())?;
            Some(AgentsAction::McpUpdate {
                alias: alias.to_string(),
                server: server.to_string(),
            })
        }
        "mdel" | "mdelok" => {
            let (alias, server) = arg.split_once(':')?;
            if alias.is_empty() || server.is_empty() {
                return None;
            }
            let (alias, server) = (alias.to_string(), server.to_string());
            Some(if kind == "mdel" {
                AgentsAction::McpTokenDelete { alias, server }
            } else {
                AgentsAction::McpTokenDeleteConfirm { alias, server }
            })
        }
        "mkey" | "mchk" => {
            let mut parts = arg.splitn(2, ':');
            let alias = parts.next().filter(|s| !s.is_empty())?;
            let server = parts.next().filter(|s| !s.is_empty())?;
            if kind == "mchk" {
                return Some(AgentsAction::McpLoginCheck {
                    alias: alias.to_string(),
                    server: server.to_string(),
                });
            }
            Some(AgentsAction::McpKey {
                alias: alias.to_string(),
                server: server.to_string(),
            })
        }
        "persona" => match arg {
            "default" => Some(AgentsAction::PersonaDefault),
            "custom" => Some(AgentsAction::PersonaCustom),
            "skip" => Some(AgentsAction::PersonaSkip),
            _ => arg
                .strip_prefix("role:")
                .filter(|r| !r.is_empty())
                .map(|r| AgentsAction::PersonaRole(r.to_string())),
        },
        "agmd" => match arg {
            "set" => Some(AgentsAction::AgentsMdSet),
            "skip" => Some(AgentsAction::AgentsMdSkip),
            _ => None,
        },
        "model" if !arg.is_empty() => Some(AgentsAction::Model(arg.to_string())),
        "extrm" if !arg.is_empty() => Some(AgentsAction::ExtRemove(arg.to_string())),
        "kind" => match arg {
            "dedicated" => Some(AgentsAction::KindDedicated),
            "interactive" => Some(AgentsAction::KindInteractive),
            _ => None,
        },
        "avatar" => match arg {
            "self" => Some(AgentsAction::AvatarGenSelf),
            "prompt" => Some(AgentsAction::AvatarGenPrompt),
            _ => None,
        },
        "profile" => match arg {
            "name" => Some(AgentsAction::ProfileSetName),
            "desc" => Some(AgentsAction::ProfileSetDescription),
            "short" => Some(AgentsAction::ProfileSetShort),
            "avatar" => Some(AgentsAction::ProfileSetAvatar),
            "rmavatar" => Some(AgentsAction::ProfileRemoveAvatar),
            _ => None,
        },
        _ => None,
    }
}

fn cb(suffix: &str) -> String {
    format!("{CALLBACK_PREFIX}{suffix}")
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

// ── Agent list ─────────────────────────────────────────────────────────────

/// Extra context for `/agents` list. Bind / default live on the agent card,
/// not on this list.
#[derive(Debug, Clone)]
pub struct AgentsListOpts {
    /// False on a dedicated (per-agent) bot — those actions live on the operator.
    pub allow_activate: bool,
    /// `t.me` link per agent that owns its own bot. Such agents are reached by
    /// writing to that bot, not by switching the operator bot to them.
    pub write_urls: std::collections::HashMap<String, String>,
    /// Bots we can write to but do not run (`[external_bots]`).
    pub external_bots: Vec<crate::ops::ExternalBotSummary>,
    /// `t.me` link of the operator bot. Set on a dedicated bot so the parent
    /// (and the agents that live switchable on it) stays one tap away.
    pub operator_url: Option<String>,
}

impl Default for AgentsListOpts {
    fn default() -> Self {
        Self {
            allow_activate: true,
            write_urls: std::collections::HashMap::new(),
            external_bots: Vec::new(),
            operator_url: None,
        }
    }
}

/// Build the `/agents` list card: one button per agent (opens the card),
/// plus New / Edit-profile / Refresh controls.
pub fn build_agents_list(agents: &[AgentSummary], lang: BotUiLanguage) -> AgentsPage {
    build_agents_list_with(agents, lang, AgentsListOpts::default())
}

/// `/agents` list: names only; bind and «use as default» are on the card.
pub fn build_agents_list_with(
    agents: &[AgentSummary],
    lang: BotUiLanguage,
    opts: AgentsListOpts,
) -> AgentsPage {
    let l = labels(lang);
    let allow_activate = opts.allow_activate;
    let hint = if allow_activate {
        l.list_hint
    } else {
        l.list_hint_dedicated
    };

    let mut text = format!("{}\n\n", l.list_title);
    if agents.is_empty() {
        text.push_str(l.list_empty);
    } else {
        for a in agents {
            let marker = if a.active { "✅ " } else { "▫️ " };
            let model = if a.model_provider.is_empty() {
                "—".to_string()
            } else {
                html_escape(&a.model_provider)
            };
            let bound = if a.bound {
                format!(" · {}", l.list_bound)
            } else {
                String::new()
            };
            text.push_str(&format!(
                "{marker}<b>{}</b> — <code>{}</code>{bound}\n",
                html_escape(&a.alias),
                model,
            ));
        }
        text.push_str(&format!("\n{}", hint));
    }

    if !opts.external_bots.is_empty() {
        text.push_str(&format!("\n\n{}\n", l.list_external_title));
        for b in &opts.external_bots {
            text.push_str(&format!("🔗 <b>@{}</b>", html_escape(&b.username)));
            if let Some(t) = b.title.as_deref().filter(|t| !t.is_empty()) {
                text.push_str(&format!(" — {}", html_escape(t)));
            }
            text.push('\n');
        }
        text.push_str(&format!("<i>{}</i>", l.list_external_hint));
    }

    let mut rows: Vec<Vec<serde_json::Value>> = Vec::new();
    if let Some(url) = &opts.operator_url {
        rows.push(vec![
            serde_json::json!({ "text": l.btn_operator, "url": url }),
        ]);
    }
    for a in agents {
        let label = if a.active {
            format!("✅ {}", a.alias)
        } else {
            a.alias.clone()
        };
        // Two buttons per agent: the name toggles which agent owns this bot,
        // the profile button opens that agent's own profile card. Both carry
        // the alias so the action is unambiguous regardless of the current
        // active agent.
        // With activation allowed the name itself selects the agent (the ✅
        // moves); everything else lives behind «🪪 Profile».
        let name_action = if allow_activate { "pick" } else { "card" };
        let mut row = if let Some(url) = opts.write_urls.get(&a.alias) {
            // The agent owns its own bot: no switching, write to it directly.
            vec![serde_json::json!({ "text": format!("✉️ {label}"), "url": url })]
        } else if let (false, false, Some(url)) = (allow_activate, a.bound, &opts.operator_url) {
            // Dedicated bot, agent lives switchable on the operator bot.
            vec![serde_json::json!({ "text": format!("✉️ {label}"), "url": url })]
        } else if allow_activate && a.bound {
            vec![serde_json::json!({
                "text": label,
                "callback_data": cb(&format!("editprofile:{}", a.alias)),
            })]
        } else {
            vec![serde_json::json!({
                "text": label,
                "callback_data": cb(&format!("{name_action}:{}", a.alias)),
            })]
        };
        // Profile is offered on every bot, including dedicated ones.
        row.push(serde_json::json!({
            "text": l.btn_profile_row,
            "callback_data": cb(&format!("editprofile:{}", a.alias)),
        }));
        rows.push(row);
    }
    for b in &opts.external_bots {
        rows.push(vec![
            serde_json::json!({ "text": format!("✉️ @{}", b.username), "url": b.url() }),
            serde_json::json!({
                "text": l.btn_ext_remove,
                "callback_data": cb(&format!("extrm:{}", b.alias)),
            }),
        ]);
    }
    rows.push(vec![serde_json::json!({
        "text": l.btn_new,
        "callback_data": cb("new"),
    })]);
    rows.push(vec![serde_json::json!({
        "text": l.btn_refresh,
        "callback_data": cb("refresh"),
    })]);

    AgentsPage {
        text,
        keyboard: serde_json::json!({ "inline_keyboard": rows }),
    }
}

/// Materialized view for one agent's card. Username / URLs are resolved
/// on-demand by the Telegram layer (never stored in config).
#[derive(Debug, Clone)]
pub struct AgentCardView {
    pub alias: String,
    pub model_provider: String,
    pub active_on_operator: bool,
    /// @username of the dedicated bot, when bound and getMe succeeded.
    pub bound_username: Option<String>,
    pub can_manage_bots: bool,
    /// False on a dedicated (per-agent) bot — activating would steal it.
    pub allow_activate: bool,
    /// `https://t.me/newbot/{manager}/{suggested}?name=…` when unbound and
    /// this bot can manage others.
    pub newbot_url: Option<String>,
    /// `https://t.me/{username}` when bound.
    pub open_url: Option<String>,
    /// Telegram Mini App URL (`web_app` button) that writes a provider API
    /// key into config. `None` when no public HTTPS origin, user id, bot
    /// token, or the user is not allowlisted.
    pub key_miniapp_url: Option<String>,
    /// Whether the agent's current provider already has an API key set
    /// (never the secret itself).
    pub has_provider_key: bool,
    /// True when this agent currently holds an MCP grant. The MCP button
    /// is hidden until then; enable via `/mcp`.
    pub mcp_granted: bool,
}

/// Per-agent card: activate / bind / open / manage / profile.
pub fn build_agent_card(view: &AgentCardView, lang: BotUiLanguage) -> AgentsPage {
    let l = labels(lang);
    let alias = html_escape(&view.alias);
    let model = if view.model_provider.is_empty() {
        "—".to_string()
    } else {
        html_escape(&view.model_provider)
    };
    let active = if view.active_on_operator {
        l.card_active
    } else {
        l.card_inactive
    };
    let bound = match view.bound_username.as_deref() {
        Some(u) => format!("{} <code>@{}</code>", l.card_bound, html_escape(u)),
        None => l.card_unbound.to_string(),
    };

    let mut text = format!(
        "🤖 <b>{}</b>\n\n{} <code>{}</code>\n{}\n{}\n",
        alias, l.card_model, model, active, bound
    );
    if !view.can_manage_bots
        && view.bound_username.is_none()
        && view.newbot_url.is_none()
        && view.allow_activate
    {
        text.push('\n');
        text.push_str(l.need_bot_management);
        text.push('\n');
    }
    if view.newbot_url.is_some() {
        text.push('\n');
        text.push_str(l.bind_hint);
        text.push('\n');
    }
    if view.allow_activate {
        text.push('\n');
        text.push_str(l.card_default_hint);
        text.push('\n');
    }
    text.push('\n');
    if view.has_provider_key {
        text.push_str(l.card_key_set);
    } else {
        text.push_str(l.card_key_missing);
    }
    text.push('\n');
    if view.key_miniapp_url.is_none() {
        text.push_str(l.key_need_public_url);
        text.push('\n');
    }

    let mut rows: Vec<Vec<serde_json::Value>> = Vec::new();
    if view.allow_activate {
        rows.push(vec![serde_json::json!({
            "text": l.btn_activate,
            "callback_data": cb(&format!("activate:{}", view.alias)),
        })]);
    }
    if let Some(url) = &view.newbot_url {
        rows.push(vec![serde_json::json!({
            "text": l.btn_bind,
            "url": url,
        })]);
    }
    if let Some(url) = &view.open_url {
        rows.push(vec![serde_json::json!({
            "text": l.btn_open_bot,
            "url": url,
        })]);
        rows.push(vec![serde_json::json!({
            "text": l.btn_manage,
            "callback_data": cb(&format!("manage:{}", view.alias)),
        })]);
    }
    if let Some(url) = &view.key_miniapp_url {
        let label = if view.has_provider_key {
            l.btn_key_change
        } else {
            l.btn_key_connect
        };
        rows.push(vec![serde_json::json!({
            "text": label,
            "web_app": { "url": url },
        })]);
    }
    if view.mcp_granted {
        rows.push(vec![serde_json::json!({
            "text": l.btn_mcp,
            "callback_data": cb(&format!("mcp:{}", view.alias)),
        })]);
    }
    rows.push(vec![serde_json::json!({
        "text": l.btn_profile,
        "callback_data": cb(&format!("editprofile:{}", view.alias)),
    })]);
    if !neuro_config::alias_refs::is_reserved_agent_alias(&view.alias) {
        rows.push(vec![serde_json::json!({
            "text": l.btn_delete,
            "callback_data": cb(&format!("delete:{}", view.alias)),
        })]);
    }
    rows.push(vec![serde_json::json!({
        "text": l.btn_back_to_list,
        "callback_data": cb("list"),
    })]);

    AgentsPage {
        text,
        keyboard: serde_json::json!({ "inline_keyboard": rows }),
    }
}

/// Confirmation page before an agent is deleted.
pub fn build_delete_confirm_card(alias: &str, lang: BotUiLanguage) -> AgentsPage {
    let l = labels(lang);
    AgentsPage {
        text: format!("{} <b>{}</b>", l.delete_confirm, html_escape(alias)),
        keyboard: serde_json::json!({ "inline_keyboard": [
            [{ "text": l.btn_delete_confirm, "callback_data": cb(&format!("delok:{alias}")) }],
            [{ "text": l.btn_back_to_card, "callback_data": cb(&format!("editprofile:{alias}")) }],
        ]}),
    }
}

pub fn ack_deleted(name: &str, lang: BotUiLanguage) -> String {
    format!("{} <b>{}</b>", labels(lang).ack_deleted, html_escape(name))
}

/// Per-agent MCP grant / connect page.
pub fn build_mcp_card(alias: &str, rows: &[McpServerRow], lang: BotUiLanguage) -> AgentsPage {
    let l = labels(lang);
    let granted = rows.iter().any(|r| r.granted);
    let mut text = format!(
        "{}\n\n{} <b>{}</b>\n{}\n",
        l.mcp_title,
        l.profile_active,
        html_escape(alias),
        if granted {
            l.mcp_status_on
        } else {
            l.mcp_status_off
        }
    );
    if rows.is_empty() {
        text.push('\n');
        text.push_str(l.mcp_empty);
        text.push('\n');
    } else {
        text.push('\n');
        for row in rows {
            if row.unresolved {
                text.push_str(&format!(
                    "⚠️ <code>{}</code> · {}\n",
                    html_escape(&row.name),
                    l.mcp_unresolved
                ));
                continue;
            }
            let mark = if row.granted { "✅" } else { "▫️" };
            let auth = if row.oauth {
                if row.signed_in {
                    l.mcp_signed_in
                } else {
                    l.mcp_login_needed
                }
            } else if row.needs_secret {
                if row.has_secret {
                    l.mcp_secret_set
                } else {
                    l.mcp_secret_needed
                }
            } else {
                l.mcp_stdio
            };
            let ready = if row.spawn_ready { "" } else { l.mcp_not_ready };
            text.push_str(&format!(
                "{mark} <code>{}</code> · {} · {auth}{ready}\n",
                html_escape(&row.name),
                html_escape(&row.transport)
            ));
            if let Some(installed) = &row.installed_version {
                text.push_str(&format!(
                    "   {}: <code>{}</code>",
                    l.mcp_version_label,
                    html_escape(installed)
                ));
                if let Some(latest) = &row.latest_version
                    && latest != installed
                {
                    text.push_str(&format!(
                        " → <code>{}</code> ({})",
                        html_escape(latest),
                        l.mcp_update_available
                    ));
                }
                text.push('\n');
            }
        }
        text.push('\n');
        text.push_str(l.mcp_hint);
        if !l.mcp_restart_hint.is_empty() {
            text.push('\n');
            text.push_str(l.mcp_restart_hint);
        }
        text.push('\n');
    }

    let mut keyboard_rows: Vec<Vec<serde_json::Value>> = Vec::new();
    if granted {
        keyboard_rows.push(vec![serde_json::json!({
            "text": l.btn_mcp_disable,
            "callback_data": cb(&format!("moff:{alias}")),
        })]);
    } else if !rows.is_empty() {
        keyboard_rows.push(vec![serde_json::json!({
            "text": l.btn_mcp_enable,
            "callback_data": cb(&format!("mon:{alias}")),
        })]);
    }
    for row in rows {
        let toggle = if row.granted {
            format!("{} {}", l.btn_mcp_revoke, row.name)
        } else {
            format!("{} {}", l.btn_mcp_grant, row.name)
        };
        let grant = if row.granted { "off" } else { "on" };
        let mut line = vec![serde_json::json!({
            "text": toggle.chars().take(48).collect::<String>(),
            "callback_data": cb(&format!("mtg:{alias}:{}:{grant}", row.name)),
        })];
        if let Some(url) = row
            .secret_miniapp_url
            .as_ref()
            .filter(|_| row.login_hint_url.is_none())
        {
            let label = if row.has_secret {
                l.btn_mcp_token_change
            } else {
                l.btn_mcp_token
            };
            line.push(serde_json::json!({
                "text": label,
                "web_app": { "url": url },
            }));
        } else if row.needs_secret {
            // No HTTPS Mini App: the token is pasted into the chat instead.
            let label = if row.has_secret {
                l.btn_mcp_token_change
            } else {
                l.btn_mcp_token
            };
            line.push(serde_json::json!({
                "text": label,
                "callback_data": cb(&format!("mkey:{alias}:{}", row.name)),
            }));
        }
        if row.needs_secret && row.has_secret && row.login_hint_url.is_some() {
            line.push(serde_json::json!({
                "text": "🗑",
                "callback_data": cb(&format!("mdel:{alias}:{}", row.name)),
            }));
        }
        if row.latest_version.is_some() && row.latest_version != row.installed_version {
            line.push(serde_json::json!({
                "text": l.btn_mcp_update,
                "callback_data": cb(&format!("mup:{alias}:{}", row.name)),
            }));
        }
        keyboard_rows.push(line);
    }
    keyboard_rows.push(vec![serde_json::json!({
        "text": l.btn_back_to_card,
        "callback_data": cb(&format!("editprofile:{alias}")),
    })]);

    AgentsPage {
        text,
        keyboard: serde_json::json!({ "inline_keyboard": keyboard_rows }),
    }
}

/// `/mcp` / `/mcp <name>` HTML body (operator slash, not sent to the model).
pub fn format_mcp_slash(rows: &[McpServerRow], focus: Option<&str>, lang: BotUiLanguage) -> String {
    let l = labels(lang);
    if rows.is_empty() {
        return format!("{}\n\n{}", l.mcp_title, l.mcp_empty);
    }
    if let Some(name) = focus.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(row) = rows.iter().find(|r| r.name.eq_ignore_ascii_case(name)) {
            let grant = if row.granted {
                l.mcp_status_on
            } else {
                l.mcp_status_off
            };
            let auth = if row.oauth {
                if row.signed_in {
                    l.mcp_signed_in
                } else {
                    l.mcp_login_needed
                }
            } else if row.needs_secret {
                if row.has_secret {
                    l.mcp_secret_set
                } else {
                    l.mcp_secret_needed
                }
            } else {
                l.mcp_stdio
            };
            let url = row
                .url
                .as_deref()
                .filter(|u| !u.is_empty())
                .map(|u| format!("\nURL: <code>{}</code>", html_escape(u)))
                .unwrap_or_default();
            let mut focused = format!(
                "{}\n\n<b>{}</b>\n{} · {}{url}\n{}\n\n{}",
                l.mcp_title,
                html_escape(&row.name),
                html_escape(&row.transport),
                auth,
                grant,
                l.mcp_slash_hint
            );
            if !l.mcp_restart_hint.is_empty() {
                focused.push('\n');
                focused.push_str(l.mcp_restart_hint);
            }
            return focused;
        }
        let names = rows
            .iter()
            .map(|r| format!("<code>{}</code>", html_escape(&r.name)))
            .collect::<Vec<_>>()
            .join(", ");
        return format!(
            "{}\n\n⚠️ {}\n{}: {names}",
            l.mcp_title,
            html_escape(name),
            l.mcp_known
        );
    }
    let mut out = format!("{}\n\n", l.mcp_title);
    for row in rows {
        if row.unresolved {
            out.push_str(&format!(
                "⚠️ <code>{}</code> · {}\n",
                html_escape(&row.name),
                l.mcp_unresolved
            ));
            continue;
        }
        let mark = if row.granted { "✅" } else { "▫️" };
        let auth = if row.oauth {
            if row.signed_in {
                l.mcp_signed_in
            } else {
                l.mcp_login_needed
            }
        } else if row.needs_secret {
            if row.has_secret {
                l.mcp_secret_set
            } else {
                l.mcp_secret_needed
            }
        } else {
            l.mcp_stdio
        };
        let ready = if row.spawn_ready { "" } else { l.mcp_not_ready };
        out.push_str(&format!(
            "{mark} <code>{}</code> · {} · {auth}{ready}\n",
            html_escape(&row.name),
            html_escape(&row.transport)
        ));
    }
    out.push('\n');
    out.push_str(l.mcp_slash_hint);
    out
}

/// Dedicated-bot management submenu.
pub fn build_manage_card(
    alias: &str,
    bound_username: Option<&str>,
    access_restricted: bool,
    lang: BotUiLanguage,
) -> AgentsPage {
    let l = labels(lang);
    let bound = match bound_username {
        Some(u) => format!("<code>@{}</code>", html_escape(u)),
        None => l.card_bound.to_string(),
    };
    let access = if access_restricted {
        l.manage_access_restricted
    } else {
        l.manage_access_open
    };
    let mut rows: Vec<Vec<serde_json::Value>> = Vec::new();
    if access_restricted {
        rows.push(vec![serde_json::json!({
            "text": l.btn_unrestrict,
            "callback_data": cb(&format!("unrestrict:{alias}")),
        })]);
    } else {
        rows.push(vec![serde_json::json!({
            "text": l.btn_restrict,
            "callback_data": cb(&format!("restrict:{alias}")),
        })]);
    }
    rows.push(vec![serde_json::json!({
        "text": l.btn_rotate,
        "callback_data": cb(&format!("rotate:{alias}")),
    })]);
    rows.push(vec![serde_json::json!({
        "text": l.btn_unbind,
        "callback_data": cb(&format!("unbind:{alias}")),
    })]);
    rows.push(vec![serde_json::json!({
        "text": l.btn_profile,
        "callback_data": cb(&format!("editprofile:{alias}")),
    })]);
    rows.push(vec![serde_json::json!({
        "text": l.btn_back_to_card,
        "callback_data": cb(&format!("editprofile:{alias}")),
    })]);
    AgentsPage {
        text: format!(
            "{}\n\n{} <b>{}</b>\n{}\n{}",
            l.manage_title,
            l.profile_active,
            html_escape(alias),
            bound,
            access
        ),
        keyboard: serde_json::json!({ "inline_keyboard": rows }),
    }
}

/// Picker shown when a managed bot is created without a pending card bind.
pub fn build_assign_card(bot_username: &str, agents: &[String], lang: BotUiLanguage) -> AgentsPage {
    let l = labels(lang);
    let mut rows: Vec<Vec<serde_json::Value>> = Vec::new();
    for alias in agents {
        rows.push(vec![serde_json::json!({
            "text": alias,
            "callback_data": cb(&format!("assign:{alias}")),
        })]);
    }
    rows.push(vec![serde_json::json!({
        "text": l.btn_cancel,
        "callback_data": cb("cancel"),
    })]);
    AgentsPage {
        text: format!(
            "{}\n\n<code>@{}</code>",
            l.assign_title,
            html_escape(bot_username)
        ),
        keyboard: serde_json::json!({ "inline_keyboard": rows }),
    }
}

fn cancel_row(lang: BotUiLanguage) -> Vec<serde_json::Value> {
    vec![serde_json::json!({
        "text": labels(lang).btn_cancel,
        "callback_data": cb("cancel"),
    })]
}

/// Cancel row for free-input prompts — labeled "Cancel input" to make clear it
/// clears the pending wizard (also reachable via `/stop`).
fn cancel_input_row(lang: BotUiLanguage) -> Vec<serde_json::Value> {
    vec![serde_json::json!({
        "text": labels(lang).btn_cancel_input,
        "callback_data": cb("cancel"),
    })]
}

/// Localized display label for a persona role key.
#[must_use]
pub fn role_label(role: &str, lang: BotUiLanguage) -> String {
    let l = labels(lang);
    match role {
        "assistant" => l.role_assistant,
        "seller" => l.role_seller,
        "consultant" => l.role_consultant,
        "marketer" => l.role_marketer,
        "content_maker" => l.role_content_maker,
        "support" => l.role_support,
        other => return other.to_string(),
    }
    .to_string()
}

// ── New-agent wizard ─────────────────────────────────────────────────────────

/// Step 0: dedicated bot vs interactive (switchable on this bot).
pub fn kind_card(lang: BotUiLanguage) -> AgentsPage {
    let l = labels(lang);
    AgentsPage {
        text: l.kind_prompt.to_string(),
        keyboard: serde_json::json!({
            "inline_keyboard": [
                [{ "text": l.btn_kind_dedicated, "callback_data": cb("kind:dedicated") }],
                [{ "text": l.btn_kind_interactive, "callback_data": cb("kind:interactive") }],
                cancel_row(lang),
            ]
        }),
    }
}

/// Step 1 prompt: ask for the new agent's name (free text).
/// Confirmation after an external bot was added from the name prompt.
pub fn external_added_text(username: &str, lang: BotUiLanguage) -> String {
    format!(
        "{} <b>@{}</b>",
        labels(lang).ext_added,
        html_escape(username)
    )
}

pub fn prompt_name(lang: BotUiLanguage) -> AgentsPage {
    let l = labels(lang);
    AgentsPage {
        text: l.prompt_name.to_string(),
        keyboard: serde_json::json!({ "inline_keyboard": [cancel_input_row(lang)] }),
    }
}

/// Step 2 card: choose the persona (role preset / default template / custom /
/// quick create).
pub fn persona_card(name: &str, lang: BotUiLanguage) -> AgentsPage {
    let l = labels(lang);
    let mut rows: Vec<Vec<serde_json::Value>> = Vec::new();
    // Role presets, two per row.
    for chunk in crate::role_personas::role_keys().chunks(2) {
        rows.push(
            chunk
                .iter()
                .map(|key| {
                    serde_json::json!({
                        "text": role_label(key, lang),
                        "callback_data": cb(&format!("persona:role:{key}")),
                    })
                })
                .collect(),
        );
    }
    rows.push(vec![
        serde_json::json!({ "text": l.btn_persona_default, "callback_data": cb("persona:default") }),
    ]);
    rows.push(vec![
        serde_json::json!({ "text": l.btn_persona_custom, "callback_data": cb("persona:custom") }),
    ]);
    rows.push(vec![
        serde_json::json!({ "text": l.btn_persona_skip, "callback_data": cb("persona:skip") }),
    ]);
    rows.push(cancel_row(lang));
    AgentsPage {
        text: format!(
            "{} <b>{}</b>\n\n{}",
            l.persona_for,
            html_escape(name),
            l.persona_prompt
        ),
        keyboard: serde_json::json!({ "inline_keyboard": rows }),
    }
}

/// Prompt for a custom SOUL.md (free text).
pub fn prompt_custom_soul(lang: BotUiLanguage) -> AgentsPage {
    let l = labels(lang);
    AgentsPage {
        text: l.prompt_soul.to_string(),
        keyboard: serde_json::json!({ "inline_keyboard": [cancel_input_row(lang)] }),
    }
}

/// Step 3 card: optionally set AGENTS.md.
pub fn agents_md_card(lang: BotUiLanguage) -> AgentsPage {
    let l = labels(lang);
    let rows = vec![
        vec![serde_json::json!({ "text": l.btn_agmd_set, "callback_data": cb("agmd:set") })],
        vec![serde_json::json!({ "text": l.btn_agmd_skip, "callback_data": cb("agmd:skip") })],
        cancel_row(lang),
    ];
    AgentsPage {
        text: l.agmd_prompt.to_string(),
        keyboard: serde_json::json!({ "inline_keyboard": rows }),
    }
}

/// Prompt for AGENTS.md text (free text).
pub fn prompt_agents_md(lang: BotUiLanguage) -> AgentsPage {
    let l = labels(lang);
    AgentsPage {
        text: l.prompt_agmd.to_string(),
        keyboard: serde_json::json!({ "inline_keyboard": [cancel_input_row(lang)] }),
    }
}

/// Step 4 card: choose the model provider. `providers` is `(dotted_ref, model)`.
pub fn model_card(providers: &[(String, String)], lang: BotUiLanguage) -> AgentsPage {
    let l = labels(lang);
    let mut rows: Vec<Vec<serde_json::Value>> = Vec::new();
    rows.push(vec![serde_json::json!({
        "text": l.btn_model_keep,
        "callback_data": cb("model:keep"),
    })]);
    for (reference, model) in providers {
        let label = if model.is_empty() {
            reference.clone()
        } else {
            format!("{reference} · {model}")
        };
        let label: String = label.chars().take(48).collect();
        rows.push(vec![serde_json::json!({
            "text": label,
            "callback_data": cb(&format!("model:{reference}")),
        })]);
    }
    rows.push(cancel_row(lang));
    AgentsPage {
        text: l.model_prompt.to_string(),
        keyboard: serde_json::json!({ "inline_keyboard": rows }),
    }
}

/// Final confirmation card after creating an agent, offering to activate it.
pub fn created_card(name: &str, lang: BotUiLanguage) -> AgentsPage {
    let l = labels(lang);
    let rows = vec![
        vec![serde_json::json!({
            "text": l.btn_activate_now,
            "callback_data": cb(&format!("activate:{name}")),
        })],
        vec![serde_json::json!({
            "text": l.btn_back_to_list,
            "callback_data": cb("list"),
        })],
    ];
    AgentsPage {
        text: format!("{} <b>{}</b>", l.created, html_escape(name)),
        keyboard: serde_json::json!({ "inline_keyboard": rows }),
    }
}

/// Confirmation after creating a dedicated-bot agent: bind URL, no activate.
pub fn created_dedicated_card(
    name: &str,
    bind_url: Option<&str>,
    lang: BotUiLanguage,
) -> AgentsPage {
    created_dedicated_card_with(name, bind_url, false, lang)
}

/// [`created_dedicated_card`] plus the other ways to attach a bot: own token
/// and (when `gateway`) creation through AIWorkers.
pub fn created_dedicated_card_with(
    name: &str,
    bind_url: Option<&str>,
    gateway: bool,
    lang: BotUiLanguage,
) -> AgentsPage {
    let l = labels(lang);
    let c = connect_texts(lang);
    let mut text = format!("{} <b>{}</b>\n", l.created, html_escape(name));
    let mut rows: Vec<Vec<serde_json::Value>> = Vec::new();
    if let Some(url) = bind_url {
        text.push('\n');
        text.push_str(l.bind_hint);
        rows.push(vec![serde_json::json!({
            "text": l.btn_bind,
            "url": url,
        })]);
    } else {
        text.push('\n');
        text.push_str(l.need_bot_management);
    }
    rows.push(vec![serde_json::json!({
        "text": c.own_token,
        "callback_data": cb(&format!("bottoken:{name}")),
    })]);
    if gateway {
        rows.push(vec![serde_json::json!({
            "text": c.gateway,
            "callback_data": cb(&format!("botgw:{name}")),
        })]);
    }
    rows.push(vec![serde_json::json!({
        "text": l.btn_back_to_list,
        "callback_data": cb("list"),
    })]);
    AgentsPage {
        text,
        keyboard: serde_json::json!({ "inline_keyboard": rows }),
    }
}

// ── Profile submenu ──────────────────────────────────────────────────────────

/// Bot-profile submenu for the active agent.
///
/// `mcp_granted` mirrors the agent card: the MCP button is only offered when
/// the agent actually holds a grant, so the profile menu never leads to an
/// empty MCP page.
pub fn profile_card(active_alias: &str, lang: BotUiLanguage) -> AgentsPage {
    profile_card_with(active_alias, lang, false)
}

/// [`profile_card`] with an explicit MCP-grant flag.
pub fn profile_card_with(active_alias: &str, lang: BotUiLanguage, mcp_granted: bool) -> AgentsPage {
    profile_card_for(
        active_alias,
        lang,
        mcp_granted,
        &ProfileBot::Hidden,
        &ProfileExtras::default(),
    )
}

/// Former agent-card actions that now live on the profile page.
#[derive(Debug, Clone, Default)]
pub struct ProfileExtras {
    /// Mini App URL for the provider API key; `None` hides the button.
    pub key_miniapp_url: Option<String>,
    pub has_provider_key: bool,
    /// The agent owns a dedicated bot: offer the manage submenu.
    pub manageable: bool,
    /// Offer deletion (the agent is not a reserved alias).
    pub deletable: bool,
}

/// What the profile card offers for reaching the agent's own Telegram bot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileBot {
    /// No bot row (callers that cannot resolve it).
    Hidden,
    /// The agent's bot link: «✉️ Write» opens it.
    Write(String),
    /// The agent is on the shared bot: «✉️ Write» opens it, and «🤖 Connect
    /// bot» lets the agent get a bot of its own.
    WriteShared(String),
    /// No bot yet: «🤖 Connect bot» opens the connect menu.
    Connect,
}

struct ConnectTexts {
    write: &'static str,
    connect: &'static str,
    title: &'static str,
    own_token: &'static str,
    newbot: &'static str,
    gateway: &'static str,
    prompt_token: &'static str,
}

fn connect_texts(lang: BotUiLanguage) -> ConnectTexts {
    match lang {
        BotUiLanguage::Ru => ConnectTexts {
            write: "✉️ Написать",
            connect: "🤖 Подключить бота",
            title: "🤖 <b>Подключить бота</b>\n\nВыберите способ:",
            own_token: "🔑 Отправить свой токен",
            newbot: "🆕 Создать через /newbot",
            gateway: "☁️ Создать через AIWorkers",
            prompt_token: "Отправьте токен бота от @BotFather следующим сообщением.",
        },
        BotUiLanguage::Uk => ConnectTexts {
            write: "✉️ Написати",
            connect: "🤖 Підключити бота",
            title: "🤖 <b>Підключити бота</b>\n\nОберіть спосіб:",
            own_token: "🔑 Надіслати свій токен",
            newbot: "🆕 Створити через /newbot",
            gateway: "☁️ Створити через AIWorkers",
            prompt_token: "Надішліть токен бота від @BotFather наступним повідомленням.",
        },
        BotUiLanguage::En => ConnectTexts {
            write: "✉️ Write",
            connect: "🤖 Connect bot",
            title: "🤖 <b>Connect a bot</b>\n\nChoose how:",
            own_token: "🔑 Send my own token",
            newbot: "🆕 Create via /newbot",
            gateway: "☁️ Create via AIWorkers",
            prompt_token: "Send the bot token from @BotFather as your next message.",
        },
    }
}

/// [`profile_card_with`] plus the «Write» / «Connect bot» row.
pub fn profile_card_for(
    active_alias: &str,
    lang: BotUiLanguage,
    mcp_granted: bool,
    bot: &ProfileBot,
    extras: &ProfileExtras,
) -> AgentsPage {
    let l = labels(lang);
    let c = connect_texts(lang);
    let mut rows: Vec<Vec<serde_json::Value>> = Vec::new();
    match bot {
        ProfileBot::Hidden => {}
        ProfileBot::Write(url) => {
            rows.push(vec![serde_json::json!({ "text": c.write, "url": url })]);
        }
        ProfileBot::WriteShared(url) => rows.push(vec![
            serde_json::json!({ "text": c.write, "url": url }),
            serde_json::json!({
                "text": c.connect,
                "callback_data": cb(&format!("connect:{active_alias}")),
            }),
        ]),
        ProfileBot::Connect => rows.push(vec![serde_json::json!({
            "text": c.connect,
            "callback_data": cb(&format!("connect:{active_alias}")),
        })]),
    }
    rows.extend(vec![
        vec![
            serde_json::json!({ "text": l.btn_profile_name, "callback_data": cb("profile:name") }),
        ],
        vec![
            serde_json::json!({ "text": l.btn_profile_desc, "callback_data": cb("profile:desc") }),
        ],
        vec![
            serde_json::json!({ "text": l.btn_profile_short, "callback_data": cb("profile:short") }),
        ],
        vec![serde_json::json!({ "text": l.btn_profile_avatar, "callback_data": cb("avatar") })],
    ]);
    if extras.manageable {
        rows.push(vec![serde_json::json!({
            "text": l.btn_manage,
            "callback_data": cb(&format!("manage:{active_alias}")),
        })]);
    }
    if let Some(url) = &extras.key_miniapp_url {
        let label = if extras.has_provider_key {
            l.btn_key_change
        } else {
            l.btn_key_connect
        };
        rows.push(vec![
            serde_json::json!({ "text": label, "web_app": { "url": url } }),
        ]);
    }
    let k = config_texts(lang);
    rows.push(vec![
        serde_json::json!({
            "text": k.btn_config,
            "callback_data": cb(&format!("cfg:{active_alias}")),
        }),
        serde_json::json!({
            "text": k.btn_keymodel,
            "callback_data": cb(&format!("km:{active_alias}")),
        }),
    ]);
    rows.push(vec![serde_json::json!({
        "text": security_texts(lang).btn,
        "callback_data": cb(&format!("sec:{active_alias}")),
    })]);
    if mcp_granted {
        rows.push(vec![serde_json::json!({
            "text": l.btn_mcp,
            "callback_data": cb(&format!("mcp:{active_alias}")),
        })]);
    }
    if extras.deletable {
        rows.push(vec![serde_json::json!({
            "text": l.btn_delete,
            "callback_data": cb(&format!("delete:{active_alias}")),
        })]);
    }
    rows.push(vec![serde_json::json!({
        "text": l.btn_back_to_list,
        "callback_data": cb("list"),
    })]);
    AgentsPage {
        text: format!(
            "{}\n\n{} <b>{}</b>",
            l.profile_title,
            l.profile_active,
            html_escape(active_alias)
        ),
        keyboard: serde_json::json!({ "inline_keyboard": rows }),
    }
}

// ── Config tab + Key & model ─────────────────────────────────────────────────

const CONFIG_PAGE_SIZE: usize = 10;
/// Telegram rejects `callback_data` longer than this many bytes.
const CALLBACK_MAX_BYTES: usize = 64;

struct ConfigTexts {
    btn_config: &'static str,
    btn_keymodel: &'static str,
    config_title: &'static str,
    config_hint: &'static str,
    btn_add: &'static str,
    btn_prev: &'static str,
    btn_next: &'static str,
    edit_prompt: &'static str,
    add_prompt: &'static str,
    pick_variant: &'static str,
    km_title: &'static str,
    km_provider: &'static str,
    km_model: &'static str,
    km_key: &'static str,
    km_key_yes: &'static str,
    km_key_no: &'static str,
    km_pin_hint: &'static str,
    km_shared: &'static str,
    km_expires: &'static str,
    btn_custom_model: &'static str,
    buy_from: &'static str,
    buy_period: &'static str,
    km_no_expiry: &'static str,
    km_pick_model: &'static str,
    btn_new_key: &'static str,
    btn_set_model: &'static str,
    prompt_key: &'static str,
    prompt_model: &'static str,
    ack_saved: &'static str,
    ack_key_saved: &'static str,
    ack_pinned: &'static str,
    back: &'static str,
    btn_buy: &'static str,
    buy_title: &'static str,
    buy_pick: &'static str,
    buy_confirm: &'static str,
    buy_price_unknown: &'static str,
    btn_buy_confirm: &'static str,
    week: &'static str,
    month: &'static str,
    buying: &'static str,
    ack_bought: &'static str,
}

fn config_texts(lang: BotUiLanguage) -> ConfigTexts {
    match lang {
        BotUiLanguage::Ru => ConfigTexts {
            btn_config: "⚙️ Конфиг",
            btn_keymodel: "🔑 Ключ и модель",
            config_title: "⚙️ <b>Конфиг агента</b>",
            config_hint: "Нажмите на поле, чтобы изменить значение.",
            btn_add: "➕ Добавить значение",
            btn_prev: "◀️",
            btn_next: "▶️",
            edit_prompt: "Пришлите новое значение следующим сообщением. «-» — сбросить. Списки — через запятую.",
            add_prompt: "Пришлите <code>поле значение</code> следующим сообщением, например <code>risk-profile default</code>.",
            pick_variant: "Выберите значение:",
            km_title: "🔑 <b>Ключ и модель</b>",
            km_provider: "Провайдер",
            km_model: "Модель",
            km_key: "Ключ",
            km_key_yes: "есть ✅",
            km_key_no: "нет ⚠️",
            km_pin_hint: "Закрепить ключ за агентом:",
            km_shared: "общий с",
            km_expires: "Действует до",
            btn_custom_model: "⌨️ Свой ID модели",
            buy_from: "от",
            buy_period: "Период",
            km_no_expiry: "бессрочно",
            km_pick_model: "Выбрать модель (доступны этому ключу):",
            btn_new_key: "🆕 Свой ключ для агента",
            btn_set_model: "✏️ Изменить модель",
            prompt_key: "Пришлите API-ключ следующим сообщением — оно будет удалено. Ключ сохранится отдельной записью только для этого агента.",
            prompt_model: "Пришлите ID модели следующим сообщением.",
            ack_saved: "✅ Сохранено.",
            ack_key_saved: "✅ Ключ сохранён и закреплён за агентом.",
            ack_pinned: "✅ Ключ закреплён за агентом.",
            back: "◀️ К профилю",
            btn_buy: "🛒 Новый ключ AIWorkers",
            buy_title: "🛒 <b>Новый ключ AIWorkers</b>",
            buy_pick: "Выберите тариф. Ключ спишется с баланса агента и сразу закрепится за этим агентом.",
            buy_confirm: "Купить ключ и привязать к агенту?",
            buy_price_unknown: "цена по тарифу AIWorkers",
            btn_buy_confirm: "✅ Купить и привязать",
            week: "неделя",
            month: "месяц",
            buying: "Покупаю ключ…",
            ack_bought: "✅ Ключ куплен и закреплён за агентом.",
        },
        BotUiLanguage::Uk => ConfigTexts {
            btn_config: "⚙️ Конфіг",
            btn_keymodel: "🔑 Ключ і модель",
            config_title: "⚙️ <b>Конфіг агента</b>",
            config_hint: "Натисніть на поле, щоб змінити значення.",
            btn_add: "➕ Додати значення",
            btn_prev: "◀️",
            btn_next: "▶️",
            edit_prompt: "Надішліть нове значення наступним повідомленням. «-» — скинути. Списки — через кому.",
            add_prompt: "Надішліть <code>поле значення</code> наступним повідомленням, наприклад <code>risk-profile default</code>.",
            pick_variant: "Оберіть значення:",
            km_title: "🔑 <b>Ключ і модель</b>",
            km_provider: "Провайдер",
            km_model: "Модель",
            km_key: "Ключ",
            km_key_yes: "є ✅",
            km_key_no: "немає ⚠️",
            km_pin_hint: "Закріпити ключ за агентом:",
            km_shared: "спільний з",
            km_expires: "Діє до",
            btn_custom_model: "⌨️ Власний ID моделі",
            buy_from: "від",
            buy_period: "Період",
            km_no_expiry: "безстроково",
            km_pick_model: "Обрати модель (доступні цьому ключу):",
            btn_new_key: "🆕 Власний ключ для агента",
            btn_set_model: "✏️ Змінити модель",
            prompt_key: "Надішліть API-ключ наступним повідомленням — його буде видалено. Ключ збережеться окремим записом лише для цього агента.",
            prompt_model: "Надішліть ID моделі наступним повідомленням.",
            ack_saved: "✅ Збережено.",
            ack_key_saved: "✅ Ключ збережено і закріплено за агентом.",
            ack_pinned: "✅ Ключ закріплено за агентом.",
            back: "◀️ До профілю",
            btn_buy: "🛒 Новий ключ AIWorkers",
            buy_title: "🛒 <b>Новий ключ AIWorkers</b>",
            buy_pick: "Оберіть тариф. Ключ спишеться з балансу агента і одразу закріпиться за цим агентом.",
            buy_confirm: "Купити ключ і прив'язати до агента?",
            buy_price_unknown: "ціна за тарифом AIWorkers",
            btn_buy_confirm: "✅ Купити і прив'язати",
            week: "тиждень",
            month: "місяць",
            buying: "Купую ключ…",
            ack_bought: "✅ Ключ куплено і закріплено за агентом.",
        },
        BotUiLanguage::En => ConfigTexts {
            btn_config: "⚙️ Config",
            btn_keymodel: "🔑 Key & model",
            config_title: "⚙️ <b>Agent config</b>",
            config_hint: "Tap a field to change its value.",
            btn_add: "➕ Add value",
            btn_prev: "◀️",
            btn_next: "▶️",
            edit_prompt: "Send the new value as your next message. “-” clears it. Lists are comma-separated.",
            add_prompt: "Send <code>field value</code> as your next message, e.g. <code>risk-profile default</code>.",
            pick_variant: "Pick a value:",
            km_title: "🔑 <b>Key & model</b>",
            km_provider: "Provider",
            km_model: "Model",
            km_key: "Key",
            km_key_yes: "set ✅",
            km_key_no: "missing ⚠️",
            km_pin_hint: "Pin a key to this agent:",
            km_shared: "shared with",
            km_expires: "Valid until",
            btn_custom_model: "⌨️ Custom model ID",
            buy_from: "from",
            buy_period: "Period",
            km_no_expiry: "no expiry",
            km_pick_model: "Pick a model (available to this key):",
            btn_new_key: "🆕 Own key for this agent",
            btn_set_model: "✏️ Change model",
            prompt_key: "Send the API key as your next message — it will be deleted. It is stored as its own entry used only by this agent.",
            prompt_model: "Send the model id as your next message.",
            ack_saved: "✅ Saved.",
            ack_key_saved: "✅ Key saved and pinned to the agent.",
            ack_pinned: "✅ Key pinned to the agent.",
            back: "◀️ Back to profile",
            btn_buy: "🛒 New AIWorkers key",
            buy_title: "🛒 <b>New AIWorkers key</b>",
            buy_pick: "Pick a plan. It is charged to the agent balance and pinned to this agent right away.",
            buy_confirm: "Buy the key and attach it to the agent?",
            buy_price_unknown: "priced by the AIWorkers tariff",
            btn_buy_confirm: "✅ Buy & attach",
            week: "week",
            month: "month",
            buying: "Buying the key…",
            ack_bought: "✅ Key bought and pinned to the agent.",
        },
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Config tab: page `page` of the agent's editable fields.
pub fn config_card(
    alias: &str,
    fields: &[crate::ops::AgentConfigField],
    page: usize,
    lang: BotUiLanguage,
) -> AgentsPage {
    let k = config_texts(lang);
    let pages = fields.len().div_ceil(CONFIG_PAGE_SIZE).max(1);
    let page = page.min(pages - 1);
    let mut rows: Vec<Vec<serde_json::Value>> = Vec::new();
    for f in fields
        .iter()
        .skip(page * CONFIG_PAGE_SIZE)
        .take(CONFIG_PAGE_SIZE)
    {
        let data = if f.kind == neuro_config::traits::PropKind::Bool {
            cb(&format!("cfgt:{alias}:{}", f.field))
        } else {
            cb(&format!("cfge:{alias}:{}", f.field))
        };
        if data.len() > CALLBACK_MAX_BYTES {
            continue;
        }
        rows.push(vec![serde_json::json!({
            "text": truncate_chars(&format!("{} = {}", f.field, f.display), 48),
            "callback_data": data,
        })]);
    }
    if pages > 1 {
        let mut nav = Vec::new();
        if page > 0 {
            nav.push(serde_json::json!({
                "text": k.btn_prev,
                "callback_data": cb(&format!("cfgp:{alias}:{}", page - 1)),
            }));
        }
        if page + 1 < pages {
            nav.push(serde_json::json!({
                "text": k.btn_next,
                "callback_data": cb(&format!("cfgp:{alias}:{}", page + 1)),
            }));
        }
        rows.push(nav);
    }
    rows.push(vec![serde_json::json!({
        "text": k.btn_add,
        "callback_data": cb(&format!("cfga:{alias}")),
    })]);
    rows.push(vec![serde_json::json!({
        "text": k.back,
        "callback_data": cb(&format!("editprofile:{alias}")),
    })]);
    AgentsPage {
        text: format!(
            "{} <b>{}</b> ({}/{})\n\n{}",
            k.config_title,
            html_escape(alias),
            page + 1,
            pages,
            k.config_hint
        ),
        keyboard: serde_json::json!({ "inline_keyboard": rows }),
    }
}

/// Prompt shown when a text/number/list config field is opened.
pub fn config_edit_prompt(
    alias: &str,
    field: &crate::ops::AgentConfigField,
    lang: BotUiLanguage,
) -> AgentsPage {
    let k = config_texts(lang);
    let mut text = format!(
        "{} <b>{}</b>\n<code>{}</code> = <code>{}</code>",
        k.config_title,
        html_escape(alias),
        html_escape(&field.field),
        html_escape(&field.display),
    );
    if !field.description.is_empty() {
        text.push_str(&format!(
            "\n\n{}",
            html_escape(&truncate_chars(&field.description, 400))
        ));
    }
    text.push_str(&format!("\n\n{}", k.edit_prompt));
    AgentsPage {
        text,
        keyboard: serde_json::json!({ "inline_keyboard": [
            [{ "text": k.back, "callback_data": cb(&format!("cfg:{alias}")) }],
        ] }),
    }
}

/// Variant picker for an enum config field.
pub fn config_variant_card(
    alias: &str,
    field: &crate::ops::AgentConfigField,
    lang: BotUiLanguage,
) -> AgentsPage {
    let k = config_texts(lang);
    let mut rows: Vec<Vec<serde_json::Value>> = field
        .variants
        .iter()
        .enumerate()
        .map(|(i, v)| {
            vec![serde_json::json!({
                "text": v,
                "callback_data": cb(&format!("cfgv:{alias}:{}:{i}", field.field)),
            })]
        })
        .collect();
    rows.push(vec![serde_json::json!({
        "text": k.back,
        "callback_data": cb(&format!("cfg:{alias}")),
    })]);
    AgentsPage {
        text: format!(
            "{} <b>{}</b>\n<code>{}</code> = <code>{}</code>\n\n{}",
            k.config_title,
            html_escape(alias),
            html_escape(&field.field),
            html_escape(&field.display),
            k.pick_variant
        ),
        keyboard: serde_json::json!({ "inline_keyboard": rows }),
    }
}

pub fn config_add_prompt(alias: &str, lang: BotUiLanguage) -> AgentsPage {
    let k = config_texts(lang);
    AgentsPage {
        text: format!(
            "{} <b>{}</b>\n\n{}",
            k.config_title,
            html_escape(alias),
            k.add_prompt
        ),
        keyboard: serde_json::json!({ "inline_keyboard": [
            [{ "text": k.back, "callback_data": cb(&format!("cfg:{alias}")) }],
        ] }),
    }
}

pub fn ack_config_saved(lang: BotUiLanguage) -> String {
    config_texts(lang).ack_saved.to_string()
}

pub fn ack_key_saved(lang: BotUiLanguage) -> String {
    config_texts(lang).ack_key_saved.to_string()
}

pub fn ack_key_pinned(lang: BotUiLanguage) -> String {
    config_texts(lang).ack_pinned.to_string()
}

/// Confirmation before deleting an MCP token.
pub fn mcp_token_delete_card(alias: &str, server: &str, lang: BotUiLanguage) -> AgentsPage {
    let (text, yes, no) = match lang {
        BotUiLanguage::Ru => (
            "🗑 <b>Удалить токен MCP</b>\n\nТокен будет отозван на сервере (станет недействительным) и удалён из конфига. Чтобы вернуть доступ, нужен новый вход.",
            "🗑 Удалить токен",
            "◀️ Отмена",
        ),
        BotUiLanguage::Uk => (
            "🗑 <b>Видалити токен MCP</b>\n\nТокен буде відкликано на сервері (стане недійсним) і видалено з конфігу. Щоб повернути доступ, потрібен новий вхід.",
            "🗑 Видалити токен",
            "◀️ Скасувати",
        ),
        BotUiLanguage::En => (
            "🗑 <b>Delete MCP token</b>\n\nThe token will be revoked on the server (made invalid) and removed from the config. A new login is needed to restore access.",
            "🗑 Delete token",
            "◀️ Cancel",
        ),
    };
    AgentsPage {
        text: format!("{text}\n\n<code>{}</code>", html_escape(server)),
        keyboard: serde_json::json!({ "inline_keyboard": [
            [{ "text": yes, "callback_data": cb(&format!("mdelok:{alias}:{server}")) }],
            [{ "text": no, "callback_data": cb(&format!("mcp:{alias}")) }],
        ] }),
    }
}

/// «Key & model» page: current pin plus the keyed entries to pin instead.
pub fn keymodel_card(
    alias: &str,
    current_ref: &str,
    current_model: &str,
    current_has_key: bool,
    providers: &[crate::ops::KeyedProvider],
    profile: Option<&crate::aiworkers_onboard::KeyProfile>,
    lang: BotUiLanguage,
) -> AgentsPage {
    let k = config_texts(lang);
    let mut text = format!(
        "{} <b>{}</b>\n\n{}: <code>{}</code>\n{}: <code>{}</code>\n{}: {}",
        k.km_title,
        html_escape(alias),
        k.km_provider,
        html_escape(current_ref),
        k.km_model,
        html_escape(if current_model.is_empty() {
            "—"
        } else {
            current_model
        }),
        k.km_key,
        if current_has_key {
            k.km_key_yes
        } else {
            k.km_key_no
        },
    );
    let mut rows: Vec<Vec<serde_json::Value>> = Vec::new();
    if let Some(profile) = profile {
        text.push_str(&format!(
            "\n{}: <b>{}</b>",
            k.km_expires,
            profile.expires.as_deref().map_or_else(
                || k.km_no_expiry.to_string(),
                |e| html_escape(crate::aiworkers_onboard::expiry_date(e)),
            )
        ));
    }
    if !providers.is_empty() {
        text.push_str(&format!("\n\n{}", k.km_pin_hint));
    }
    for p in providers {
        let data = cb(&format!("kmp:{alias}:{}", p.reference));
        if data.len() > CALLBACK_MAX_BYTES {
            continue;
        }
        let mark = if p.reference == current_ref {
            "✅"
        } else {
            "▫️"
        };
        let mut label = format!("{mark} {}", p.reference);
        if !p.model.is_empty() {
            label.push_str(&format!(" · {}", p.model));
        }
        if !p.shared_with.is_empty() {
            label.push_str(&format!(" ({} {})", k.km_shared, p.shared_with.len()));
        }
        rows.push(vec![serde_json::json!({
            "text": truncate_chars(&label, 56),
            "callback_data": data,
        })]);
    }
    rows.push(vec![serde_json::json!({
        "text": k.btn_buy,
        "callback_data": cb(&format!("kms:{alias}")),
    })]);
    rows.push(vec![serde_json::json!({
        "text": k.btn_new_key,
        "callback_data": cb(&format!("kmk:{alias}")),
    })]);
    rows.push(vec![serde_json::json!({
        "text": k.btn_set_model,
        "callback_data": cb(&format!("kmm:{alias}")),
    })]);
    rows.push(vec![serde_json::json!({
        "text": k.back,
        "callback_data": cb(&format!("editprofile:{alias}")),
    })]);
    AgentsPage {
        text,
        keyboard: serde_json::json!({ "inline_keyboard": rows }),
    }
}

// ── Security page (risk profile) ─────────────────────────────────────────────

const SECURITY_PAGE_SIZE: usize = 8;

struct SecurityTexts {
    btn: &'static str,
    title: &'static str,
    profile: &'static str,
    shared: &'static str,
    level: &'static str,
    level_pick: &'static str,
    on: &'static str,
    off: &'static str,
    /// `(key, label)` for `ws` / `med` / `hi`.
    switches: [(&'static str, &'static str); 3],
    /// `(key, label)` for `cmd` / `path` / `tool` / `ask` / `auto`.
    lists: [(&'static str, &'static str); 5],
    list_hint: &'static str,
    list_empty: &'static str,
    btn_add: &'static str,
    add_prompt: &'static str,
    confirm: &'static str,
    btn_confirm: &'static str,
    back: &'static str,
    back_security: &'static str,
    /// `(level, description)`.
    levels: [(&'static str, &'static str); 3],
    added: &'static str,
    removed: &'static str,
    saved: &'static str,
}

fn security_texts(lang: BotUiLanguage) -> SecurityTexts {
    match lang {
        BotUiLanguage::Ru => SecurityTexts {
            btn: "🛡 Безопасность",
            title: "🛡 <b>Безопасность агента</b>",
            profile: "Профиль риска",
            shared: "Профиль общий с агентами",
            level: "Уровень доступа",
            level_pick: "Выберите уровень доступа:",
            on: "вкл",
            off: "выкл",
            switches: [
                ("ws", "Только папка воркспейса"),
                ("med", "Подтверждать средний риск"),
                ("hi", "Блок опасных команд"),
            ],
            lists: [
                ("cmd", "✅ Разрешённые команды"),
                ("path", "⛔ Запрещённые пути"),
                ("tool", "⛔ Заблокированные инструменты"),
                ("ask", "❓ Всегда спрашивать"),
                ("auto", "⚡ Без подтверждения"),
            ],
            list_hint: "Нажмите на пункт, чтобы удалить его.",
            list_empty: "Список пуст.",
            btn_add: "➕ Добавить",
            add_prompt: "Пришлите записи следующим сообщением через запятую или с новой строки (без пробелов внутри записи).",
            confirm: "Это снижает защиту. Применить?",
            btn_confirm: "⚠️ Да, применить",
            back: "◀️ К профилю",
            back_security: "◀️ К безопасности",
            levels: [
                ("readonly", "только чтение"),
                ("supervised", "с подтверждениями"),
                ("full", "полная автономия"),
            ],
            added: "✅ Добавлено:",
            removed: "🗑 Удалено:",
            saved: "✅ Сохранено.",
        },
        BotUiLanguage::Uk => SecurityTexts {
            btn: "🛡 Безпека",
            title: "🛡 <b>Безпека агента</b>",
            profile: "Профіль ризику",
            shared: "Профіль спільний з агентами",
            level: "Рівень доступу",
            level_pick: "Оберіть рівень доступу:",
            on: "увімк",
            off: "вимк",
            switches: [
                ("ws", "Лише папка воркспейсу"),
                ("med", "Підтверджувати середній ризик"),
                ("hi", "Блок небезпечних команд"),
            ],
            lists: [
                ("cmd", "✅ Дозволені команди"),
                ("path", "⛔ Заборонені шляхи"),
                ("tool", "⛔ Заблоковані інструменти"),
                ("ask", "❓ Завжди питати"),
                ("auto", "⚡ Без підтвердження"),
            ],
            list_hint: "Натисніть на пункт, щоб видалити його.",
            list_empty: "Список порожній.",
            btn_add: "➕ Додати",
            add_prompt: "Надішліть записи наступним повідомленням через кому або з нового рядка (без пробілів усередині запису).",
            confirm: "Це знижує захист. Застосувати?",
            btn_confirm: "⚠️ Так, застосувати",
            back: "◀️ До профілю",
            back_security: "◀️ До безпеки",
            levels: [
                ("readonly", "лише читання"),
                ("supervised", "з підтвердженнями"),
                ("full", "повна автономія"),
            ],
            added: "✅ Додано:",
            removed: "🗑 Видалено:",
            saved: "✅ Збережено.",
        },
        BotUiLanguage::En => SecurityTexts {
            btn: "🛡 Security",
            title: "🛡 <b>Agent security</b>",
            profile: "Risk profile",
            shared: "Profile shared with agents",
            level: "Access level",
            level_pick: "Pick the access level:",
            on: "on",
            off: "off",
            switches: [
                ("ws", "Workspace folder only"),
                ("med", "Approve medium risk"),
                ("hi", "Block high-risk commands"),
            ],
            lists: [
                ("cmd", "✅ Allowed commands"),
                ("path", "⛔ Forbidden paths"),
                ("tool", "⛔ Blocked tools"),
                ("ask", "❓ Always ask"),
                ("auto", "⚡ No approval needed"),
            ],
            list_hint: "Tap an entry to remove it.",
            list_empty: "The list is empty.",
            btn_add: "➕ Add",
            add_prompt: "Send the entries as your next message, comma- or newline-separated (no spaces inside an entry).",
            confirm: "This lowers protection. Apply?",
            btn_confirm: "⚠️ Yes, apply",
            back: "◀️ Back to profile",
            back_security: "◀️ Back to security",
            levels: [
                ("readonly", "read-only"),
                ("supervised", "with approvals"),
                ("full", "full autonomy"),
            ],
            added: "✅ Added:",
            removed: "🗑 Removed:",
            saved: "✅ Saved.",
        },
    }
}

fn level_label(t: &SecurityTexts, level: &str) -> String {
    t.levels
        .iter()
        .find(|(l, _)| *l == level)
        .map_or_else(|| level.to_string(), |(l, d)| format!("{l} — {d}"))
}

/// Security page: level, switches and the policy lists with their sizes.
pub fn security_card(
    alias: &str,
    view: &crate::ops::SecurityView,
    lang: BotUiLanguage,
) -> AgentsPage {
    let t = security_texts(lang);
    let mut text = format!(
        "{} <b>{}</b>\n\n{}: <code>{}</code>",
        t.title,
        html_escape(alias),
        t.profile,
        html_escape(&view.profile)
    );
    if !view.shared_with.is_empty() {
        text.push_str(&format!(
            "\n⚠️ {}: {}",
            t.shared,
            html_escape(&view.shared_with.join(", "))
        ));
    }
    let mut rows: Vec<Vec<serde_json::Value>> = vec![vec![serde_json::json!({
        "text": format!("{}: {}", t.level, view.level),
        "callback_data": cb(&format!("secv:{alias}")),
    })]];
    for (key, _field, on) in &view.bools {
        let label = t
            .switches
            .iter()
            .find(|(k, _)| k == key)
            .map_or(*key, |(_, l)| *l);
        rows.push(vec![serde_json::json!({
            "text": format!("{} {label}: {}", if *on { "🟢" } else { "⚪" }, if *on { t.on } else { t.off }),
            "callback_data": cb(&format!("secb:{alias}:{key}")),
        })]);
    }
    for (key, _field, count) in &view.list_counts {
        let label = t
            .lists
            .iter()
            .find(|(k, _)| k == key)
            .map_or(*key, |(_, l)| *l);
        rows.push(vec![serde_json::json!({
            "text": format!("{label} ({count})"),
            "callback_data": cb(&format!("secl:{alias}:{key}:0")),
        })]);
    }
    rows.push(vec![serde_json::json!({
        "text": t.back,
        "callback_data": cb(&format!("editprofile:{alias}")),
    })]);
    AgentsPage {
        text,
        keyboard: serde_json::json!({ "inline_keyboard": rows }),
    }
}

/// Autonomy level picker.
pub fn security_level_card(alias: &str, current: &str, lang: BotUiLanguage) -> AgentsPage {
    let t = security_texts(lang);
    let mut rows: Vec<Vec<serde_json::Value>> = t
        .levels
        .iter()
        .map(|(level, _)| {
            let mark = if *level == current { "✅" } else { "▫️" };
            vec![serde_json::json!({
                "text": format!("{mark} {}", level_label(&t, level)),
                "callback_data": cb(&format!("secy:{alias}:level:{level}")),
            })]
        })
        .collect();
    rows.push(vec![serde_json::json!({
        "text": t.back_security,
        "callback_data": cb(&format!("sec:{alias}")),
    })]);
    AgentsPage {
        text: format!(
            "{} <b>{}</b>\n\n{}",
            t.title,
            html_escape(alias),
            t.level_pick
        ),
        keyboard: serde_json::json!({ "inline_keyboard": rows }),
    }
}

/// Second tap before a change that lowers protection.
pub fn security_confirm_card(
    alias: &str,
    key: &str,
    value: &str,
    lang: BotUiLanguage,
) -> AgentsPage {
    let t = security_texts(lang);
    let what = if key == "level" {
        format!(
            "{}: <b>{}</b>",
            t.level,
            html_escape(&level_label(&t, value))
        )
    } else {
        let label = t
            .switches
            .iter()
            .find(|(k, _)| *k == key)
            .map_or(key, |(_, l)| *l);
        format!(
            "{}: <b>{}</b>",
            html_escape(label),
            if value == "true" { t.on } else { t.off }
        )
    };
    AgentsPage {
        text: format!(
            "{} <b>{}</b>\n\n{what}\n\n{}",
            t.title,
            html_escape(alias),
            t.confirm
        ),
        keyboard: serde_json::json!({ "inline_keyboard": [
            [{ "text": t.btn_confirm, "callback_data": cb(&format!("secz:{alias}:{key}:{value}")) }],
            [{ "text": t.back_security, "callback_data": cb(&format!("sec:{alias}")) }],
        ] }),
    }
}

/// One page of a policy list; tapping an entry removes it.
pub fn security_list_card(
    alias: &str,
    key: &str,
    items: &[String],
    page: usize,
    lang: BotUiLanguage,
) -> AgentsPage {
    let t = security_texts(lang);
    let label = t
        .lists
        .iter()
        .find(|(k, _)| *k == key)
        .map_or(key, |(_, l)| *l);
    let pages = items.len().div_ceil(SECURITY_PAGE_SIZE).max(1);
    let page = page.min(pages - 1);
    let mut rows: Vec<Vec<serde_json::Value>> = Vec::new();
    for (idx, item) in items
        .iter()
        .enumerate()
        .skip(page * SECURITY_PAGE_SIZE)
        .take(SECURITY_PAGE_SIZE)
    {
        rows.push(vec![serde_json::json!({
            "text": truncate_chars(&format!("🗑 {item}"), 48),
            "callback_data": cb(&format!("secr:{alias}:{key}:{idx}")),
        })]);
    }
    if pages > 1 {
        let mut nav = Vec::new();
        if page > 0 {
            nav.push(serde_json::json!({
                "text": "◀️",
                "callback_data": cb(&format!("secl:{alias}:{key}:{}", page - 1)),
            }));
        }
        if page + 1 < pages {
            nav.push(serde_json::json!({
                "text": "▶️",
                "callback_data": cb(&format!("secl:{alias}:{key}:{}", page + 1)),
            }));
        }
        rows.push(nav);
    }
    rows.push(vec![serde_json::json!({
        "text": t.btn_add,
        "callback_data": cb(&format!("seca:{alias}:{key}")),
    })]);
    rows.push(vec![serde_json::json!({
        "text": t.back_security,
        "callback_data": cb(&format!("sec:{alias}")),
    })]);
    let hint = if items.is_empty() {
        t.list_empty
    } else {
        t.list_hint
    };
    AgentsPage {
        text: format!(
            "{label} <b>{}</b> ({}/{})\n\n{hint}",
            html_escape(alias),
            page + 1,
            pages
        ),
        keyboard: serde_json::json!({ "inline_keyboard": rows }),
    }
}

pub fn security_add_prompt(alias: &str, key: &str, lang: BotUiLanguage) -> AgentsPage {
    let t = security_texts(lang);
    AgentsPage {
        text: t.add_prompt.to_string(),
        keyboard: serde_json::json!({ "inline_keyboard": [
            [{ "text": t.back_security, "callback_data": cb(&format!("secl:{alias}:{key}:0")) }],
        ] }),
    }
}

pub fn ack_security_added(count: usize, lang: BotUiLanguage) -> String {
    format!("{} {count}", security_texts(lang).added)
}

pub fn ack_security_removed(item: &str, lang: BotUiLanguage) -> String {
    format!(
        "{} <code>{}</code>",
        security_texts(lang).removed,
        html_escape(item)
    )
}

pub fn ack_security_saved(lang: BotUiLanguage) -> String {
    security_texts(lang).saved.to_string()
}

fn period_label(k: &ConfigTexts, period: &str) -> &'static str {
    match period {
        "week" => k.week,
        _ => k.month,
    }
}

/// Accent emoji and display title for a catalog role id.
fn role_style(role: &str) -> (&'static str, String) {
    let (emoji, title) = match role {
        "chatgpt" => ("🟢", "ChatGPT"),
        "claude" => ("🟠", "Claude"),
        "gemini" => ("🔵", "Gemini"),
        "perplexity" => ("🟣", "Perplexity"),
        "grok" => ("⚫", "Grok"),
        "mistral" => ("🟡", "Mistral"),
        "copilot" => ("🔷", "Copilot"),
        "telegram" => ("✈️", "Telegram"),
        "threads" => ("🧵", "Threads"),
        _ => ("⚪", ""),
    };
    if title.is_empty() {
        let mut c = role.chars();
        let name = c
            .next()
            .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
            .unwrap_or_default();
        (emoji, name)
    } else {
        (emoji, title.to_string())
    }
}

/// Buy menu, level 1: one coloured button per role in the live catalog.
pub fn keybuy_menu_card(
    alias: &str,
    plans: &[crate::aiworkers_onboard::PlanOffer],
    lang: BotUiLanguage,
) -> AgentsPage {
    let k = config_texts(lang);
    let mut roles: Vec<(&str, f64)> = Vec::new();
    for plan in plans {
        let Some(price) = plan.month.or(plan.week) else {
            continue;
        };
        match roles.iter_mut().find(|(r, _)| *r == plan.role) {
            Some((_, min)) => *min = min.min(price),
            None => roles.push((&plan.role, price)),
        }
    }
    let buttons: Vec<serde_json::Value> = roles
        .iter()
        .filter_map(|(role, min)| {
            let data = cb(&format!("kmr:{alias}:{role}:month"));
            if data.len() > CALLBACK_MAX_BYTES {
                return None;
            }
            let (emoji, title) = role_style(role);
            Some(serde_json::json!({
                "text": truncate_chars(&format!("{emoji} {title} · {} ${min:.0}", k.buy_from), 40),
                "callback_data": data,
            }))
        })
        .collect();
    let mut rows: Vec<Vec<serde_json::Value>> = buttons.chunks(2).map(<[_]>::to_vec).collect();
    rows.push(vec![serde_json::json!({
        "text": k.back,
        "callback_data": cb(&format!("km:{alias}")),
    })]);
    AgentsPage {
        text: format!(
            "{} <b>{}</b>\n\n{}",
            k.buy_title,
            html_escape(alias),
            k.buy_pick
        ),
        keyboard: serde_json::json!({ "inline_keyboard": rows }),
    }
}

/// Buy menu, level 2: plans of one role, filtered by billing period.
pub fn keybuy_role_card(
    alias: &str,
    role: &str,
    period: &str,
    plans: &[crate::aiworkers_onboard::PlanOffer],
    lang: BotUiLanguage,
) -> AgentsPage {
    let k = config_texts(lang);
    let (emoji, title) = role_style(role);
    let mut rows: Vec<Vec<serde_json::Value>> = vec![
        ["week", "month"]
            .iter()
            .map(|p| {
                let mark = if *p == period { "🔘" } else { "⚪" };
                serde_json::json!({
                    "text": format!("{mark} {}", period_label(&k, p)),
                    "callback_data": cb(&format!("kmr:{alias}:{role}:{p}")),
                })
            })
            .collect(),
    ];
    for plan in plans.iter().filter(|p| p.role == role) {
        let Some(price) = plan.price(period) else {
            continue;
        };
        let data = cb(&format!("kmc:{alias}:p.{}:{period}", plan.id));
        if data.len() > CALLBACK_MAX_BYTES {
            continue;
        }
        rows.push(vec![serde_json::json!({
            "text": truncate_chars(&format!("{emoji} {} · ${price:.2}", plan.plan), 56),
            "callback_data": data,
        })]);
    }
    rows.push(vec![serde_json::json!({
        "text": k.back,
        "callback_data": cb(&format!("kms:{alias}")),
    })]);
    AgentsPage {
        text: format!(
            "{} <b>{emoji} {}</b> · {}\n\n{}: {}",
            k.buy_title,
            html_escape(&title),
            html_escape(alias),
            k.buy_period,
            period_label(&k, period)
        ),
        keyboard: serde_json::json!({ "inline_keyboard": rows }),
    }
}

/// Price confirmation before any money moves.
pub fn keybuy_confirm_card(
    alias: &str,
    title: &str,
    offer: &str,
    period: &str,
    price: Option<f64>,
    lang: BotUiLanguage,
) -> AgentsPage {
    let k = config_texts(lang);
    let price = price.map_or_else(|| k.buy_price_unknown.to_string(), |p| format!("${p:.2}"));
    AgentsPage {
        text: format!(
            "{} <b>{}</b>\n\n<b>{}</b> · {} · {}\n\n{}",
            k.buy_title,
            html_escape(alias),
            html_escape(title),
            period_label(&k, period),
            price,
            k.buy_confirm
        ),
        keyboard: serde_json::json!({ "inline_keyboard": [
            [{ "text": k.btn_buy_confirm, "callback_data": cb(&format!("kmb:{alias}:{offer}:{period}")) }],
            [{ "text": k.back, "callback_data": cb(&format!("kms:{alias}")) }],
        ] }),
    }
}

pub fn ack_key_buying(lang: BotUiLanguage) -> String {
    config_texts(lang).buying.to_string()
}

pub fn ack_key_bought(lang: BotUiLanguage) -> String {
    config_texts(lang).ack_bought.to_string()
}

pub fn prompt_provider_key(alias: &str, lang: BotUiLanguage) -> AgentsPage {
    let k = config_texts(lang);
    AgentsPage {
        text: k.prompt_key.to_string(),
        keyboard: serde_json::json!({ "inline_keyboard": [
            [{ "text": k.back, "callback_data": cb(&format!("km:{alias}")) }],
        ] }),
    }
}

/// Model picker behind «Change model»: the chat models the key may use.
pub fn models_card(
    alias: &str,
    current_model: &str,
    profile: Option<&crate::aiworkers_onboard::KeyProfile>,
    lang: BotUiLanguage,
) -> AgentsPage {
    let k = config_texts(lang);
    let models = profile
        .map(|p| crate::aiworkers_onboard::chat_models(&p.models))
        .unwrap_or_default();
    let mut text = format!(
        "{} <b>{}</b>\n\n{}: <code>{}</code>",
        k.btn_set_model,
        html_escape(alias),
        k.km_model,
        html_escape(if current_model.is_empty() {
            "—"
        } else {
            current_model
        }),
    );
    if let Some(profile) = profile {
        text.push_str(&format!(
            "\n{}: <b>{}</b>",
            k.km_expires,
            profile.expires.as_deref().map_or_else(
                || k.km_no_expiry.to_string(),
                |e| html_escape(crate::aiworkers_onboard::expiry_date(e)),
            )
        ));
    }
    if !models.is_empty() {
        text.push_str(&format!("\n\n{}", k.km_pick_model));
    }
    let mut rows: Vec<Vec<serde_json::Value>> = models
        .chunks(2)
        .enumerate()
        .map(|(chunk_idx, chunk)| {
            chunk
                .iter()
                .enumerate()
                .map(|(i, m)| {
                    let mark = if m == current_model { "✅" } else { "▫️" };
                    serde_json::json!({
                        "text": truncate_chars(&format!("{mark} {m}"), 40),
                        "callback_data": cb(&format!("kmq:{alias}:{}", chunk_idx * 2 + i)),
                    })
                })
                .collect()
        })
        .collect();
    rows.push(vec![serde_json::json!({
        "text": k.btn_custom_model,
        "callback_data": cb(&format!("kmo:{alias}")),
    })]);
    rows.push(vec![serde_json::json!({
        "text": k.back,
        "callback_data": cb(&format!("km:{alias}")),
    })]);
    AgentsPage {
        text,
        keyboard: serde_json::json!({ "inline_keyboard": rows }),
    }
}

pub fn prompt_provider_model(
    alias: &str,
    shared_with: &[String],
    lang: BotUiLanguage,
) -> AgentsPage {
    let k = config_texts(lang);
    let mut text = k.prompt_model.to_string();
    if !shared_with.is_empty() {
        text.push_str(&format!(
            "\n\n⚠️ {} {}",
            k.km_shared,
            html_escape(&shared_with.join(", "))
        ));
    }
    AgentsPage {
        text,
        keyboard: serde_json::json!({ "inline_keyboard": [
            [{ "text": k.back, "callback_data": cb(&format!("km:{alias}")) }],
        ] }),
    }
}

/// «Connect bot» menu: own token / `/newbot` link / AIWorkers gateway.
pub fn connect_bot_card(
    alias: &str,
    newbot_url: Option<&str>,
    gateway: bool,
    lang: BotUiLanguage,
) -> AgentsPage {
    let c = connect_texts(lang);
    let l = labels(lang);
    let mut rows = vec![vec![serde_json::json!({
        "text": c.own_token,
        "callback_data": cb(&format!("bottoken:{alias}")),
    })]];
    if let Some(url) = newbot_url {
        rows.push(vec![serde_json::json!({ "text": c.newbot, "url": url })]);
    }
    if gateway {
        rows.push(vec![serde_json::json!({
            "text": c.gateway,
            "callback_data": cb(&format!("botgw:{alias}")),
        })]);
    }
    rows.push(vec![serde_json::json!({
        "text": l.btn_back_to_profile,
        "callback_data": cb(&format!("editprofile:{alias}")),
    })]);
    AgentsPage {
        text: format!("{}\n\n<b>{}</b>", c.title, html_escape(alias)),
        keyboard: serde_json::json!({ "inline_keyboard": rows }),
    }
}

/// Prompt for the operator's own bot token.
pub fn prompt_bot_token(lang: BotUiLanguage) -> AgentsPage {
    simple_prompt(connect_texts(lang).prompt_token, lang)
}

/// Avatar submenu: upload / generate self-portrait / generate by prompt /
/// remove / back to the profile menu.
pub fn avatar_card(active_alias: &str, lang: BotUiLanguage) -> AgentsPage {
    let l = labels(lang);
    let rows = vec![
        vec![
            serde_json::json!({ "text": l.btn_avatar_upload, "callback_data": cb("profile:avatar") }),
        ],
        vec![
            serde_json::json!({ "text": l.btn_avatar_gen_self, "callback_data": cb("avatar:self") }),
        ],
        vec![
            serde_json::json!({ "text": l.btn_avatar_gen_prompt, "callback_data": cb("avatar:prompt") }),
        ],
        vec![
            serde_json::json!({ "text": l.btn_profile_rmavatar, "callback_data": cb("profile:rmavatar") }),
        ],
        vec![serde_json::json!({ "text": l.btn_back_to_profile, "callback_data": cb("profile") })],
    ];
    AgentsPage {
        text: format!(
            "{}\n\n{} <b>{}</b>",
            l.avatar_title,
            l.profile_active,
            html_escape(active_alias)
        ),
        keyboard: serde_json::json!({ "inline_keyboard": rows }),
    }
}

/// Prompt for a free-text image prompt (generate avatar by prompt).
pub fn prompt_avatar_prompt(lang: BotUiLanguage) -> AgentsPage {
    simple_prompt(labels(lang).prompt_avatar_prompt, lang)
}

/// Simple free-text prompt bodies for profile edits (with a Cancel button).
pub fn prompt_profile_name(lang: BotUiLanguage) -> AgentsPage {
    simple_prompt(labels(lang).prompt_profile_name, lang)
}
pub fn prompt_profile_description(lang: BotUiLanguage) -> AgentsPage {
    simple_prompt(labels(lang).prompt_profile_desc, lang)
}
pub fn prompt_profile_short(lang: BotUiLanguage) -> AgentsPage {
    simple_prompt(labels(lang).prompt_profile_short, lang)
}
pub fn prompt_avatar(lang: BotUiLanguage) -> AgentsPage {
    simple_prompt(labels(lang).prompt_avatar, lang)
}

fn simple_prompt(text: &str, lang: BotUiLanguage) -> AgentsPage {
    AgentsPage {
        text: text.to_string(),
        keyboard: serde_json::json!({ "inline_keyboard": [cancel_input_row(lang)] }),
    }
}

/// Localized one-line acknowledgements for terminal wizard outcomes.
pub fn ack_activated(name: &str, lang: BotUiLanguage) -> String {
    format!(
        "{} <b>{}</b>",
        labels(lang).ack_activated,
        html_escape(name)
    )
}
pub fn ack_cancelled(lang: BotUiLanguage) -> String {
    labels(lang).ack_cancelled.to_string()
}
pub fn ack_profile_updated(lang: BotUiLanguage) -> String {
    labels(lang).ack_profile_updated.to_string()
}
/// Progress notice shown while an avatar is being generated.
pub fn avatar_generating(lang: BotUiLanguage) -> String {
    labels(lang).avatar_generating.to_string()
}
/// Acknowledgement after a new avatar is applied.
pub fn ack_avatar_updated(lang: BotUiLanguage) -> String {
    labels(lang).ack_avatar_updated.to_string()
}
/// Error shown when `[image_gen]` is not configured for avatar generation.
pub fn err_no_image_gen(lang: BotUiLanguage) -> String {
    labels(lang).err_no_image_gen.to_string()
}
/// Caption for the editable SOUL.md example document.
pub fn soul_example_caption(lang: BotUiLanguage) -> String {
    labels(lang).soul_example_caption.to_string()
}
/// Caption for the editable AGENTS.md example document.
pub fn agents_md_example_caption(lang: BotUiLanguage) -> String {
    labels(lang).agents_md_example_caption.to_string()
}
pub fn err_name_taken(name: &str, lang: BotUiLanguage) -> String {
    format!(
        "{} <b>{}</b>",
        labels(lang).err_name_taken,
        html_escape(name)
    )
}
pub fn ack_bound(name: &str, username: &str, lang: BotUiLanguage) -> String {
    format!(
        "{} <b>{}</b> — <code>@{}</code>",
        labels(lang).ack_bound,
        html_escape(name),
        html_escape(username)
    )
}
pub fn ack_unbound(name: &str, lang: BotUiLanguage) -> String {
    format!("{} <b>{}</b>", labels(lang).ack_unbound, html_escape(name))
}
pub fn ack_rotated(lang: BotUiLanguage) -> String {
    labels(lang).ack_rotated.to_string()
}
pub fn ack_restricted(lang: BotUiLanguage) -> String {
    labels(lang).ack_restricted.to_string()
}
pub fn ack_unrestricted(lang: BotUiLanguage) -> String {
    labels(lang).ack_unrestricted.to_string()
}
pub fn err_dedicated_activate(owner: &str, lang: BotUiLanguage) -> String {
    format!(
        "{} <b>{}</b>",
        labels(lang).err_dedicated_activate,
        html_escape(owner)
    )
}

// ── Localization ─────────────────────────────────────────────────────────────

struct Labels {
    list_title: &'static str,
    list_empty: &'static str,
    list_hint: &'static str,
    list_hint_dedicated: &'static str,
    list_external_title: &'static str,
    list_external_hint: &'static str,
    btn_operator: &'static str,
    btn_ext_remove: &'static str,
    ext_added: &'static str,
    list_bound: &'static str,
    btn_new: &'static str,
    btn_profile: &'static str,
    /// Compact per-agent profile button used on the `/agents` list row,
    /// where the full «Профиль бота» label would not fit beside the name.
    btn_profile_row: &'static str,
    btn_refresh: &'static str,
    btn_activate: &'static str,
    btn_bind: &'static str,
    btn_open_bot: &'static str,
    btn_manage: &'static str,
    btn_unbind: &'static str,
    btn_restrict: &'static str,
    btn_unrestrict: &'static str,
    btn_rotate: &'static str,
    btn_back_to_card: &'static str,
    btn_delete: &'static str,
    btn_delete_confirm: &'static str,
    delete_confirm: &'static str,
    ack_deleted: &'static str,
    btn_mcp: &'static str,
    mcp_title: &'static str,
    mcp_empty: &'static str,
    mcp_status_on: &'static str,
    mcp_status_off: &'static str,
    mcp_stdio: &'static str,
    mcp_signed_in: &'static str,
    mcp_login_needed: &'static str,
    mcp_secret_needed: &'static str,
    mcp_secret_set: &'static str,
    mcp_hint: &'static str,
    mcp_slash_hint: &'static str,
    mcp_known: &'static str,
    mcp_restart_hint: &'static str,
    /// Row suffix for a bundle-referenced name that resolves to nothing.
    mcp_unresolved: &'static str,
    /// Row suffix for a stdio server whose launch prerequisites are missing.
    mcp_not_ready: &'static str,
    /// Label before the short git SHA on the version line (e.g. "Версия:").
    mcp_version_label: &'static str,
    /// Appended after the "installed → latest" short SHAs when they differ.
    mcp_update_available: &'static str,
    btn_mcp_enable: &'static str,
    btn_mcp_disable: &'static str,
    btn_mcp_grant: &'static str,
    btn_mcp_revoke: &'static str,
    btn_mcp_update: &'static str,
    btn_mcp_token: &'static str,
    btn_mcp_token_change: &'static str,
    btn_key_connect: &'static str,
    btn_key_change: &'static str,
    card_key_set: &'static str,
    card_key_missing: &'static str,
    key_need_public_url: &'static str,
    card_model: &'static str,
    card_active: &'static str,
    card_inactive: &'static str,
    card_bound: &'static str,
    card_unbound: &'static str,
    need_bot_management: &'static str,
    bind_hint: &'static str,
    card_default_hint: &'static str,
    manage_title: &'static str,
    manage_access_restricted: &'static str,
    manage_access_open: &'static str,
    assign_title: &'static str,
    btn_cancel: &'static str,
    btn_cancel_input: &'static str,
    kind_prompt: &'static str,
    btn_kind_dedicated: &'static str,
    btn_kind_interactive: &'static str,
    prompt_name: &'static str,
    persona_for: &'static str,
    persona_prompt: &'static str,
    btn_persona_default: &'static str,
    btn_persona_custom: &'static str,
    btn_persona_skip: &'static str,
    role_assistant: &'static str,
    role_seller: &'static str,
    role_consultant: &'static str,
    role_marketer: &'static str,
    role_content_maker: &'static str,
    role_support: &'static str,
    prompt_soul: &'static str,
    soul_example_caption: &'static str,
    agents_md_example_caption: &'static str,
    agmd_prompt: &'static str,
    btn_agmd_set: &'static str,
    btn_agmd_skip: &'static str,
    prompt_agmd: &'static str,
    model_prompt: &'static str,
    btn_model_keep: &'static str,
    created: &'static str,
    btn_activate_now: &'static str,
    btn_back_to_list: &'static str,
    profile_title: &'static str,
    profile_active: &'static str,
    btn_profile_name: &'static str,
    btn_profile_desc: &'static str,
    btn_profile_short: &'static str,
    btn_profile_avatar: &'static str,
    btn_profile_rmavatar: &'static str,
    btn_back_to_profile: &'static str,
    avatar_title: &'static str,
    btn_avatar_upload: &'static str,
    btn_avatar_gen_self: &'static str,
    btn_avatar_gen_prompt: &'static str,
    prompt_profile_name: &'static str,
    prompt_profile_desc: &'static str,
    prompt_profile_short: &'static str,
    prompt_avatar: &'static str,
    prompt_avatar_prompt: &'static str,
    avatar_generating: &'static str,
    ack_activated: &'static str,
    ack_cancelled: &'static str,
    ack_profile_updated: &'static str,
    ack_avatar_updated: &'static str,
    ack_bound: &'static str,
    ack_unbound: &'static str,
    ack_rotated: &'static str,
    ack_restricted: &'static str,
    ack_unrestricted: &'static str,
    err_name_taken: &'static str,
    err_no_image_gen: &'static str,
    err_dedicated_activate: &'static str,
}

fn labels(lang: BotUiLanguage) -> Labels {
    match lang {
        BotUiLanguage::Ru => Labels {
            list_title: "🤖 <b>Агенты</b>",
            list_empty: "Пока нет агентов. Нажмите «➕ Новый агент», чтобы создать первого.",
            list_hint: "Нажмите на имя — агент станет активным (✅). «🪪 Профиль» — бот, ключ, MCP, имя и аватар, удаление этого агента.",
            list_hint_dedicated: "Это отдельный бот агента. Привязка и «по умолчанию» — в основном боте.",
            list_external_title: "<b>Внешние боты</b>",
            list_external_hint: "Мы можем им писать, но не управляем ими.",
            btn_operator: "✉️ Основной бот",
            btn_ext_remove: "🗑 Убрать",
            ext_added: "🔗 Внешний бот добавлен в список:",
            list_bound: "бот привязан",
            btn_new: "➕ Новый агент",
            btn_profile: "🪪 Профиль бота",
            btn_profile_row: "🪪 Профиль",
            btn_refresh: "🔄 Обновить",
            btn_activate: "⭐ По умолчанию · имя + аватар",
            btn_bind: "🔗 Привязать бота",
            btn_open_bot: "💬 Открыть бота",
            btn_manage: "⚙️ Управлять ботом",
            btn_unbind: "🔓 Отвязать бота",
            btn_restrict: "🔒 Только владелец",
            btn_unrestrict: "🔓 Открыть всем",
            btn_rotate: "🔄 Сменить токен",
            btn_back_to_card: "◀️ К агенту",
            btn_delete: "🗑 Удалить агента",
            btn_delete_confirm: "🗑 Да, удалить",
            delete_confirm: "Удалить агента? Конфиг и задачи будут удалены, рабочая папка уйдёт в архив.",
            ack_deleted: "✅ Агент удалён:",
            btn_mcp: "🔌 MCP",
            mcp_title: "🔌 <b>MCP</b>",
            mcp_empty: "Нет MCP-серверов (каталог пуст и в конфиге ничего нет).",
            mcp_status_on: "✅ Доступ к MCP включён",
            mcp_status_off: "▫️ Доступ к MCP выключен",
            mcp_stdio: "stdio",
            mcp_signed_in: "вход выполнен",
            mcp_login_needed: "нужен вход",
            mcp_secret_needed: "нужен токен",
            mcp_secret_set: "токен задан",
            mcp_hint: "Вкл/выкл — грант этому агенту. Секрет общий на хост. /mcp включает без рестарта.",
            mcp_slash_hint: "Вкл/выкл: /mcp. Токен: кнопка на карточке /mcp.",
            mcp_known: "Известные серверы",
            mcp_restart_hint: "",
            mcp_unresolved: "не найден: нет в каталоге и в [[mcp.servers]] — бандл ссылается в пустоту",
            mcp_not_ready: " · ⚠️ не готов: нет git/uv",
            mcp_version_label: "версия",
            mcp_update_available: "доступно обновление",
            btn_mcp_enable: "✅ Включить MCP",
            btn_mcp_disable: "🚫 Выключить MCP",
            btn_mcp_grant: "✅",
            btn_mcp_revoke: "🚫",
            btn_mcp_update: "⬆️ Обновить",
            btn_mcp_token: "🔑 Токен",
            btn_mcp_token_change: "🔑 Сменить токен",
            btn_key_connect: "🔑 Подключить ключ",
            btn_key_change: "🔑 Сменить ключ",
            card_key_set: "🔑 Ключ задан (в конфиг не светится)",
            card_key_missing: "🔑 Ключ не задан — по умолчанию Knopka (api.knopka.click)",
            key_need_public_url: "⚠️ Чтобы открыть форму с телефона, задай <code>mcp.oauth_public_base_url</code> (публичный домен этой машины, http или https). BotFather не нужен.",
            card_model: "Модель:",
            card_active: "✅ Активен на этом боте",
            card_inactive: "▫️ Не активен на этом боте",
            card_bound: "🔗 Свой бот:",
            card_unbound: "▫️ Свой бот не привязан",
            need_bot_management: "⚠️ Чтобы привязать бота, в @BotFather Mini App включите <b>Bot Management Mode</b> для этого бота.",
            bind_hint: "🔗 «Привязать бота» — Telegram откроет создание бота. После подтверждения он станет ботом этого агента.",
            card_default_hint: "⭐ «По умолчанию» — этот бот берёт имя и аватарку агента.",
            manage_title: "⚙️ <b>Управление ботом</b>",
            manage_access_restricted: "Доступ: только владелец",
            manage_access_open: "Доступ: все",
            assign_title: "🔗 Бот создан. К какому агенту привязать?",
            btn_cancel: "✖️ Отмена",
            btn_cancel_input: "✖️ Отменить ввод",
            kind_prompt: "Как будет жить новый агент?\n\n🤖 <b>Отдельный бот</b> — свой Telegram-бот. Активировать на этом не нужно.\n🔀 <b>Интерактивный</b> — на этом боте, переключается кнопкой «По умолчанию».",
            btn_kind_dedicated: "🤖 Отдельный бот",
            btn_kind_interactive: "🔀 Интерактивный (переключаемый)",
            prompt_name: "✍️ Пришлите <b>имя</b> нового агента одним сообщением.\n\nИли пришлите ссылку / @username готового бота (даже чужого) — он появится в списке как внешний: мы сможем ему писать, но не управляем им.",
            persona_for: "🧬 Персона для",
            persona_prompt: "Выберите роль или задайте характер (SOUL.md):",
            btn_persona_default: "📄 Шаблон по умолчанию",
            btn_persona_custom: "✍️ Свой SOUL.md",
            btn_persona_skip: "⏭ Быстрое создание",
            role_assistant: "🤝 Ассистент",
            role_seller: "🛒 Продавец",
            role_consultant: "💡 Консультант",
            role_marketer: "📣 Маркетолог",
            role_content_maker: "🎬 Контент-мейкер",
            role_support: "🛟 Поддержка",
            prompt_soul: "✍️ Пришлите текст <b>SOUL.md</b> одним сообщением или отредактируйте пример-файл и пришлите его обратно.",
            soul_example_caption: "📄 Пример SOUL.md — отредактируйте и пришлите обратно (или напишите свой текст).",
            agents_md_example_caption: "📄 Пример AGENTS.md — отредактируйте и пришлите обратно (или напишите свой текст).",
            agmd_prompt: "📝 Задать <b>AGENTS.md</b> (инструкции для агента)?",
            btn_agmd_set: "📝 Задать AGENTS.md",
            btn_agmd_skip: "⏭ Пропустить",
            prompt_agmd: "📝 Пришлите текст <b>AGENTS.md</b> одним сообщением.",
            model_prompt: "🧠 Выберите модель (или оставьте по умолчанию):",
            btn_model_keep: "⏭ По умолчанию",
            created: "✅ Агент создан:",
            btn_activate_now: "⭐ По умолчанию",
            btn_back_to_list: "◀️ К списку",
            profile_title: "🪪 <b>Профиль бота</b>",
            profile_active: "Активный агент:",
            btn_profile_name: "✏️ Имя",
            btn_profile_desc: "📝 Описание",
            btn_profile_short: "🏷 Краткое описание",
            btn_profile_avatar: "🖼 Аватар",
            btn_profile_rmavatar: "🗑 Убрать аватар",
            btn_back_to_profile: "◀️ К профилю",
            avatar_title: "🖼 <b>Аватар</b>",
            btn_avatar_upload: "⬆️ Загрузить фото",
            btn_avatar_gen_self: "🎨 Нарисовать себя",
            btn_avatar_gen_prompt: "🖌 Сгенерировать по промту",
            prompt_profile_name: "✏️ Пришлите новое <b>имя</b> бота одним сообщением.",
            prompt_profile_desc: "📝 Пришлите новое <b>описание</b> бота одним сообщением.",
            prompt_profile_short: "🏷 Пришлите новое <b>краткое описание</b> одним сообщением.",
            prompt_avatar: "🖼 Пришлите фото (JPG) или видео (MP4, до 5с) для аватара.",
            prompt_avatar_prompt: "🖌 Опишите желаемую аватарку одним сообщением.",
            avatar_generating: "⏳ Генерирую аватар…",
            ack_activated: "✅ Активен агент:",
            ack_cancelled: "✖️ Отменено.",
            ack_profile_updated: "✅ Профиль обновлён.",
            ack_avatar_updated: "✅ Аватар обновлён.",
            ack_bound: "✅ Бот привязан к агенту",
            ack_unbound: "✅ Бот отвязан от агента",
            ack_rotated: "✅ Токен бота обновлён. Перезапускаю Neuro.",
            ack_restricted: "✅ Доступ ограничен владельцем.",
            ack_unrestricted: "✅ Бот открыт всем.",
            err_name_taken: "⚠️ Агент уже существует:",
            err_no_image_gen: "⚠️ Генерация изображений не настроена. Включите секцию [image_gen] в конфиге.",
            err_dedicated_activate: "⚠️ Этот бот привязан к агенту",
        },
        BotUiLanguage::Uk => Labels {
            list_title: "🤖 <b>Агенти</b>",
            list_empty: "Поки немає агентів. Натисніть «➕ Новий агент», щоб створити першого.",
            list_hint: "Натисніть на ім'я — агент стане активним (✅). «🪪 Профіль» — бот, ключ, MCP, ім'я та аватар, видалення цього агента.",
            list_hint_dedicated: "Це окремий бот агента. Прив'язка і «за замовчуванням» — в основному боті.",
            list_external_title: "<b>Зовнішні боти</b>",
            list_external_hint: "Ми можемо їм писати, але не керуємо ними.",
            btn_operator: "✉️ Основний бот",
            btn_ext_remove: "🗑 Прибрати",
            ext_added: "🔗 Зовнішнього бота додано до списку:",
            list_bound: "бот прив'язаний",
            btn_new: "➕ Новий агент",
            btn_profile: "🪪 Профіль бота",
            btn_profile_row: "🪪 Профіль",
            btn_refresh: "🔄 Оновити",
            btn_activate: "⭐ За замовчуванням · ім'я + аватар",
            btn_bind: "🔗 Прив'язати бота",
            btn_open_bot: "💬 Відкрити бота",
            btn_manage: "⚙️ Керувати ботом",
            btn_unbind: "🔓 Відв'язати бота",
            btn_restrict: "🔒 Лише власник",
            btn_unrestrict: "🔓 Відкрити всім",
            btn_rotate: "🔄 Змінити токен",
            btn_back_to_card: "◀️ До агента",
            btn_delete: "🗑 Видалити агента",
            btn_delete_confirm: "🗑 Так, видалити",
            delete_confirm: "Видалити агента? Конфіг і завдання буде видалено, робочу папку архівовано.",
            ack_deleted: "✅ Агента видалено:",
            btn_mcp: "🔌 MCP",
            mcp_title: "🔌 <b>MCP</b>",
            mcp_empty: "Немає MCP-серверів (каталог порожній і в конфігу нічого немає).",
            mcp_status_on: "✅ Доступ до MCP увімкнено",
            mcp_status_off: "▫️ Доступ до MCP вимкнено",
            mcp_stdio: "stdio",
            mcp_signed_in: "вхід виконано",
            mcp_login_needed: "потрібен вхід",
            mcp_secret_needed: "потрібен токен",
            mcp_secret_set: "токен задано",
            mcp_hint: "Вкл/викл — грант цьому агенту. Секрет спільний на хост. /mcp вмикає без рестарту.",
            mcp_slash_hint: "Вкл/викл: /mcp. Токен: кнопка на картці /mcp.",
            mcp_known: "Відомі сервери",
            mcp_restart_hint: "",
            mcp_unresolved: "не знайдено: немає в каталозі та в [[mcp.servers]] — бандл посилається в порожнечу",
            mcp_not_ready: " · ⚠️ не готовий: немає git/uv",
            mcp_version_label: "версія",
            mcp_update_available: "доступне оновлення",
            btn_mcp_enable: "✅ Увімкнути MCP",
            btn_mcp_disable: "🚫 Вимкнути MCP",
            btn_mcp_grant: "✅",
            btn_mcp_revoke: "🚫",
            btn_mcp_update: "⬆️ Оновити",
            btn_mcp_token: "🔑 Токен",
            btn_mcp_token_change: "🔑 Змінити токен",
            btn_key_connect: "🔑 Підключити ключ",
            btn_key_change: "🔑 Змінити ключ",
            card_key_set: "🔑 Ключ задано (у конфіг не світиться)",
            card_key_missing: "🔑 Ключ не задано — за замовчуванням Knopka (api.knopka.click)",
            key_need_public_url: "⚠️ Щоб відкрити форму з телефону, задай <code>mcp.oauth_public_base_url</code> (публічний домен цієї машини, http або https). BotFather не потрібен.",
            card_model: "Модель:",
            card_active: "✅ Активний на цьому боті",
            card_inactive: "▫️ Не активний на цьому боті",
            card_bound: "🔗 Свій бот:",
            card_unbound: "▫️ Свій бот не прив'язаний",
            need_bot_management: "⚠️ Щоб прив'язати бота, у @BotFather Mini App увімкніть <b>Bot Management Mode</b> для цього бота.",
            bind_hint: "🔗 «Прив'язати бота» — Telegram відкриє створення бота. Після підтвердження він стане ботом цього агента.",
            card_default_hint: "⭐ «За замовчуванням» — цей бот бере ім'я та аватарку агента.",
            manage_title: "⚙️ <b>Керування ботом</b>",
            manage_access_restricted: "Доступ: лише власник",
            manage_access_open: "Доступ: всі",
            assign_title: "🔗 Бота створено. До якого агента прив'язати?",
            btn_cancel: "✖️ Скасувати",
            btn_cancel_input: "✖️ Скасувати ввід",
            kind_prompt: "Як житиме новий агент?\n\n🤖 <b>Окремий бот</b> — свій Telegram-бот. Активувати на цьому не потрібно.\n🔀 <b>Інтерактивний</b> — на цьому боті, перемикається кнопкою «За замовчуванням».",
            btn_kind_dedicated: "🤖 Окремий бот",
            btn_kind_interactive: "🔀 Інтерактивний (перемикається)",
            prompt_name: "✍️ Надішліть <b>ім'я</b> нового агента одним повідомленням.\n\nАбо надішліть посилання / @username готового бота (навіть чужого) — він з'явиться в списку як зовнішній: ми зможемо йому писати, але не керуємо ним.",
            persona_for: "🧬 Персона для",
            persona_prompt: "Оберіть роль або задайте характер (SOUL.md):",
            btn_persona_default: "📄 Шаблон за замовчуванням",
            btn_persona_custom: "✍️ Свій SOUL.md",
            btn_persona_skip: "⏭ Швидке створення",
            role_assistant: "🤝 Асистент",
            role_seller: "🛒 Продавець",
            role_consultant: "💡 Консультант",
            role_marketer: "📣 Маркетолог",
            role_content_maker: "🎬 Контент-мейкер",
            role_support: "🛟 Підтримка",
            prompt_soul: "✍️ Надішліть текст <b>SOUL.md</b> одним повідомленням або відредагуйте приклад-файл і надішліть його назад.",
            soul_example_caption: "📄 Приклад SOUL.md — відредагуйте та надішліть назад (або напишіть свій текст).",
            agents_md_example_caption: "📄 Приклад AGENTS.md — відредагуйте та надішліть назад (або напишіть свій текст).",
            agmd_prompt: "📝 Задати <b>AGENTS.md</b> (інструкції для агента)?",
            btn_agmd_set: "📝 Задати AGENTS.md",
            btn_agmd_skip: "⏭ Пропустити",
            prompt_agmd: "📝 Надішліть текст <b>AGENTS.md</b> одним повідомленням.",
            model_prompt: "🧠 Оберіть модель (або залиште за замовчуванням):",
            btn_model_keep: "⏭ За замовчуванням",
            created: "✅ Агента створено:",
            btn_activate_now: "⭐ За замовчуванням",
            btn_back_to_list: "◀️ До списку",
            profile_title: "🪪 <b>Профіль бота</b>",
            profile_active: "Активний агент:",
            btn_profile_name: "✏️ Ім'я",
            btn_profile_desc: "📝 Опис",
            btn_profile_short: "🏷 Короткий опис",
            btn_profile_avatar: "🖼 Аватар",
            btn_profile_rmavatar: "🗑 Прибрати аватар",
            btn_back_to_profile: "◀️ До профілю",
            avatar_title: "🖼 <b>Аватар</b>",
            btn_avatar_upload: "⬆️ Завантажити фото",
            btn_avatar_gen_self: "🎨 Намалювати себе",
            btn_avatar_gen_prompt: "🖌 Згенерувати за промтом",
            prompt_profile_name: "✏️ Надішліть нове <b>ім'я</b> бота одним повідомленням.",
            prompt_profile_desc: "📝 Надішліть новий <b>опис</b> бота одним повідомленням.",
            prompt_profile_short: "🏷 Надішліть новий <b>короткий опис</b> одним повідомленням.",
            prompt_avatar: "🖼 Надішліть фото (JPG) або відео (MP4, до 5с) для аватара.",
            prompt_avatar_prompt: "🖌 Опишіть бажаний аватар одним повідомленням.",
            avatar_generating: "⏳ Генерую аватар…",
            ack_activated: "✅ Активний агент:",
            ack_cancelled: "✖️ Скасовано.",
            ack_profile_updated: "✅ Профіль оновлено.",
            ack_avatar_updated: "✅ Аватар оновлено.",
            ack_bound: "✅ Бота прив'язано до агента",
            ack_unbound: "✅ Бота відв'язано від агента",
            ack_rotated: "✅ Токен бота оновлено. Перезапускаю Neuro.",
            ack_restricted: "✅ Доступ обмежено власником.",
            ack_unrestricted: "✅ Бот відкритий усім.",
            err_name_taken: "⚠️ Агент уже існує:",
            err_no_image_gen: "⚠️ Генерація зображень не налаштована. Увімкніть секцію [image_gen] у конфізі.",
            err_dedicated_activate: "⚠️ Цей бот прив'язаний до агента",
        },
        BotUiLanguage::En => Labels {
            list_title: "🤖 <b>Agents</b>",
            list_empty: "No agents yet. Tap “➕ New agent” to create your first one.",
            list_hint: "Tap a name to make that agent active (✅). «🪪 Profile» — bot, key, MCP, name and avatar, delete this agent.",
            list_hint_dedicated: "This is the agent’s dedicated bot. Bind and “use as default” live on the operator bot.",
            list_external_title: "<b>External bots</b>",
            list_external_hint: "We can message them but do not manage them.",
            btn_operator: "✉️ Main bot",
            btn_ext_remove: "🗑 Remove",
            ext_added: "🔗 External bot added to the list:",
            list_bound: "bot bound",
            btn_new: "➕ New agent",
            btn_profile: "🪪 Bot profile",
            btn_profile_row: "🪪 Profile",
            btn_refresh: "🔄 Refresh",
            btn_activate: "⭐ Use as default · name + avatar",
            btn_bind: "🔗 Bind bot",
            btn_open_bot: "💬 Open bot",
            btn_manage: "⚙️ Manage bot",
            btn_unbind: "🔓 Unbind bot",
            btn_restrict: "🔒 Owner only",
            btn_unrestrict: "🔓 Open to everyone",
            btn_rotate: "🔄 Rotate token",
            btn_back_to_card: "◀️ Back to agent",
            btn_delete: "🗑 Delete agent",
            btn_delete_confirm: "🗑 Yes, delete",
            delete_confirm: "Delete this agent? Its config and cron jobs are removed; the workspace is archived.",
            ack_deleted: "✅ Agent deleted:",
            btn_mcp: "🔌 MCP",
            mcp_title: "🔌 <b>MCP</b>",
            mcp_empty: "No MCP servers (empty catalog and nothing in config).",
            mcp_status_on: "✅ MCP access on",
            mcp_status_off: "▫️ MCP access off",
            mcp_stdio: "stdio",
            mcp_signed_in: "signed in",
            mcp_login_needed: "sign-in needed",
            mcp_secret_needed: "token needed",
            mcp_secret_set: "token set",
            mcp_hint: "On/off grants this agent. The secret is host-wide. /mcp enables without restart.",
            mcp_slash_hint: "Toggle: /mcp. Token: button on the /mcp card.",
            mcp_known: "Known servers",
            mcp_restart_hint: "",
            mcp_unresolved: "not found: absent from the catalog and [[mcp.servers]] — the bundle points at nothing",
            mcp_not_ready: " · ⚠️ not ready: git/uv missing",
            mcp_version_label: "version",
            mcp_update_available: "update available",
            btn_mcp_enable: "✅ Enable MCP",
            btn_mcp_disable: "🚫 Disable MCP",
            btn_mcp_grant: "✅",
            btn_mcp_revoke: "🚫",
            btn_mcp_update: "⬆️ Update",
            btn_mcp_token: "🔑 Token",
            btn_mcp_token_change: "🔑 Change token",
            btn_key_connect: "🔑 Connect key",
            btn_key_change: "🔑 Change key",
            card_key_set: "🔑 API key is set (not shown)",
            card_key_missing: "🔑 No API key — default is Knopka (api.knopka.click)",
            key_need_public_url: "⚠️ To open the form from a phone, set <code>mcp.oauth_public_base_url</code> (this machine's public hostname, http or https). BotFather is not required.",
            card_model: "Model:",
            card_active: "✅ Active on this bot",
            card_inactive: "▫️ Not active on this bot",
            card_bound: "🔗 Dedicated bot:",
            card_unbound: "▫️ No dedicated bot",
            need_bot_management: "⚠️ To bind a bot, enable <b>Bot Management Mode</b> for this bot in the @BotFather Mini App.",
            bind_hint: "🔗 “Bind bot” — Telegram opens the create-bot sheet. After you confirm, it becomes this agent’s bot.",
            card_default_hint: "⭐ “Use as default” — this bot takes the agent’s name and avatar.",
            manage_title: "⚙️ <b>Bot management</b>",
            manage_access_restricted: "Access: owner only",
            manage_access_open: "Access: everyone",
            assign_title: "🔗 Bot created. Which agent should it bind to?",
            btn_cancel: "✖️ Cancel",
            btn_cancel_input: "✖️ Cancel input",
            kind_prompt: "How should the new agent live?\n\n🤖 <b>Dedicated bot</b> — its own Telegram bot. No need to activate it here.\n🔀 <b>Interactive</b> — on this bot, switched with “Use as default”.",
            btn_kind_dedicated: "🤖 Dedicated bot",
            btn_kind_interactive: "🔀 Interactive (switchable)",
            prompt_name: "✍️ Send the <b>name</b> of the new agent in one message.\n\nOr send a link / @username of an existing bot (even someone else’s) — it will be listed as external: we can message it but do not manage it.",
            persona_for: "🧬 Persona for",
            persona_prompt: "Pick a role or set the personality (SOUL.md):",
            btn_persona_default: "📄 Default template",
            btn_persona_custom: "✍️ Custom SOUL.md",
            btn_persona_skip: "⏭ Quick create",
            role_assistant: "🤝 Assistant",
            role_seller: "🛒 Seller",
            role_consultant: "💡 Consultant",
            role_marketer: "📣 Marketer",
            role_content_maker: "🎬 Content maker",
            role_support: "🛟 Support",
            prompt_soul: "✍️ Send the <b>SOUL.md</b> text in one message, or edit the example file and send it back.",
            soul_example_caption: "📄 SOUL.md example — edit it and send it back (or type your own text).",
            agents_md_example_caption: "📄 AGENTS.md example — edit it and send it back (or type your own text).",
            agmd_prompt: "📝 Set <b>AGENTS.md</b> (agent instructions)?",
            btn_agmd_set: "📝 Set AGENTS.md",
            btn_agmd_skip: "⏭ Skip",
            prompt_agmd: "📝 Send the <b>AGENTS.md</b> text in one message.",
            model_prompt: "🧠 Pick a model (or keep the default):",
            btn_model_keep: "⏭ Keep default",
            created: "✅ Agent created:",
            btn_activate_now: "⭐ Use as default",
            btn_back_to_list: "◀️ Back to list",
            profile_title: "🪪 <b>Bot profile</b>",
            profile_active: "Active agent:",
            btn_profile_name: "✏️ Name",
            btn_profile_desc: "📝 Description",
            btn_profile_short: "🏷 Short description",
            btn_profile_avatar: "🖼 Avatar",
            btn_profile_rmavatar: "🗑 Remove avatar",
            btn_back_to_profile: "◀️ Back to profile",
            avatar_title: "🖼 <b>Avatar</b>",
            btn_avatar_upload: "⬆️ Upload photo",
            btn_avatar_gen_self: "🎨 Draw myself",
            btn_avatar_gen_prompt: "🖌 Generate by prompt",
            prompt_profile_name: "✏️ Send the new bot <b>name</b> in one message.",
            prompt_profile_desc: "📝 Send the new bot <b>description</b> in one message.",
            prompt_profile_short: "🏷 Send the new <b>short description</b> in one message.",
            prompt_avatar: "🖼 Send a photo (JPG) or video (MP4, up to 5s) for the avatar.",
            prompt_avatar_prompt: "🖌 Describe the avatar you want in one message.",
            avatar_generating: "⏳ Generating avatar…",
            ack_activated: "✅ Active agent:",
            ack_cancelled: "✖️ Cancelled.",
            ack_profile_updated: "✅ Profile updated.",
            ack_avatar_updated: "✅ Avatar updated.",
            ack_bound: "✅ Bot bound to agent",
            ack_unbound: "✅ Bot unbound from agent",
            ack_rotated: "✅ Bot token rotated. Restarting Neuro.",
            ack_restricted: "✅ Access restricted to the owner.",
            ack_unrestricted: "✅ Bot is open to everyone.",
            err_name_taken: "⚠️ Agent already exists:",
            err_no_image_gen: "⚠️ Image generation is not configured. Enable the [image_gen] section in the config.",
            err_dedicated_activate: "⚠️ This bot is bound to agent",
        },
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn list_name_picks_and_card_is_a_separate_button() {
        let agents = vec![AgentSummary {
            alias: "alpha".into(),
            enabled: true,
            active: false,
            bound: false,
            model_provider: "p.default".into(),
        }];
        let page = build_agents_list_with(&agents, BotUiLanguage::En, AgentsListOpts::default());
        let row = &page.keyboard["inline_keyboard"][0];
        assert_eq!(row[0]["callback_data"], "agents:pick:alpha");
        assert_eq!(row[1]["callback_data"], "agents:editprofile:alpha");
        assert_eq!(
            parse_agents_callback("agents:pick:alpha"),
            Some(AgentsAction::Pick("alpha".into()))
        );
    }

    #[test]
    fn created_dedicated_card_lists_every_way_to_attach_a_bot() {
        let page = created_dedicated_card_with(
            "tester",
            Some("https://t.me/newbot/m/s"),
            true,
            BotUiLanguage::Ru,
        );
        let flat = page.keyboard.to_string();
        assert!(flat.contains("t.me/newbot"));
        assert!(flat.contains("agents:bottoken:tester"));
        assert!(flat.contains("agents:botgw:tester"));
        let no_gw = created_dedicated_card_with("tester", None, false, BotUiLanguage::Ru)
            .keyboard
            .to_string();
        assert!(no_gw.contains("agents:bottoken:tester") && !no_gw.contains("botgw"));
    }

    #[test]
    fn profile_hosts_former_card_actions_and_mcp_goes_back_to_profile() {
        let extras = ProfileExtras {
            key_miniapp_url: Some("https://x.example/twa".into()),
            has_provider_key: false,
            manageable: true,
            deletable: true,
        };
        let page = profile_card_for("a", BotUiLanguage::En, true, &ProfileBot::Connect, &extras);
        let flat = page.keyboard.to_string();
        for needle in [
            "agents:manage:a",
            "web_app",
            "agents:mcp:a",
            "agents:delete:a",
        ] {
            assert!(flat.contains(needle), "missing {needle}");
        }
        let mcp = build_mcp_card("a", &[], BotUiLanguage::Ru)
            .keyboard
            .to_string();
        assert!(mcp.contains("agents:editprofile:a") && !mcp.contains("agents:card:a"));
    }

    #[test]
    fn agent_with_own_bot_links_to_dm_instead_of_switching() {
        let mk = |alias: &str, bound: bool| AgentSummary {
            alias: alias.into(),
            enabled: true,
            active: false,
            bound,
            model_provider: "p.default".into(),
        };
        let agents = [mk("plain", false), mk("owned", true), mk("nolink", true)];
        let mut opts = AgentsListOpts::default();
        opts.write_urls
            .insert("owned".into(), "https://t.me/owned_bot".into());
        let page = build_agents_list_with(&agents, BotUiLanguage::En, opts);
        let rows = &page.keyboard["inline_keyboard"];
        assert_eq!(rows[0][0]["callback_data"], "agents:pick:plain");
        assert_eq!(rows[1][0]["url"], "https://t.me/owned_bot");
        assert!(rows[1][0].get("callback_data").is_none());
        assert_eq!(rows[2][0]["callback_data"], "agents:editprofile:nolink");
        assert!(!page.keyboard.to_string().contains("agents:pick:owned"));
    }

    #[test]
    fn dedicated_bot_list_still_has_profile_button() {
        let agents = [AgentSummary {
            alias: "n1".into(),
            enabled: true,
            active: true,
            bound: false,
            model_provider: String::new(),
        }];
        let page = build_agents_list_with(
            &agents,
            BotUiLanguage::En,
            AgentsListOpts {
                allow_activate: false,
                ..AgentsListOpts::default()
            },
        );
        assert!(page.keyboard.to_string().contains("agents:editprofile:n1"));
    }

    #[test]
    fn profile_card_offers_write_or_connect() {
        let url = "https://t.me/x_bot".to_string();
        let page = profile_card_for(
            "a",
            BotUiLanguage::En,
            false,
            &ProfileBot::Write(url.clone()),
            &ProfileExtras::default(),
        );
        assert_eq!(page.keyboard["inline_keyboard"][0][0]["url"], url.as_str());
        let page = profile_card_for(
            "a",
            BotUiLanguage::En,
            false,
            &ProfileBot::Connect,
            &ProfileExtras::default(),
        );
        assert_eq!(
            page.keyboard["inline_keyboard"][0][0]["callback_data"],
            "agents:connect:a"
        );
        let page = profile_card_for(
            "a",
            BotUiLanguage::En,
            false,
            &ProfileBot::WriteShared(url.clone()),
            &ProfileExtras::default(),
        );
        assert_eq!(page.keyboard["inline_keyboard"][0][0]["url"], url.as_str());
        assert_eq!(
            page.keyboard["inline_keyboard"][0][1]["callback_data"],
            "agents:connect:a"
        );
        let menu = connect_bot_card(
            "a",
            Some("https://t.me/newbot/m/s"),
            true,
            BotUiLanguage::En,
        );
        let flat = menu.keyboard.to_string();
        assert!(flat.contains("agents:bottoken:a") && flat.contains("agents:botgw:a"));
        assert!(flat.contains("t.me/newbot"));
        let no_gw = connect_bot_card("a", None, false, BotUiLanguage::En)
            .keyboard
            .to_string();
        assert!(!no_gw.contains("botgw") && !no_gw.contains("newbot"));
        assert!(WizardStep::AwaitBotToken.awaits_text());
    }

    use super::*;

    #[test]
    fn parse_core_callbacks() {
        assert_eq!(
            parse_agents_callback("agents:list"),
            Some(AgentsAction::List)
        );
        assert_eq!(
            parse_agents_callback("agents:refresh"),
            Some(AgentsAction::List)
        );
        assert_eq!(parse_agents_callback("agents:new"), Some(AgentsAction::New));
        assert_eq!(
            parse_agents_callback("agents:kind:dedicated"),
            Some(AgentsAction::KindDedicated)
        );
        assert_eq!(
            parse_agents_callback("agents:kind:interactive"),
            Some(AgentsAction::KindInteractive)
        );
        assert_eq!(
            parse_agents_callback("agents:delete:alpha"),
            Some(AgentsAction::Delete("alpha".into()))
        );
        assert_eq!(
            parse_agents_callback("agents:delok:alpha"),
            Some(AgentsAction::DeleteConfirm("alpha".into()))
        );
        assert_eq!(parse_agents_callback("agents:kind:bogus"), None);
        assert_eq!(
            parse_agents_callback("agents:cancel"),
            Some(AgentsAction::Cancel)
        );
        assert_eq!(
            parse_agents_callback("agents:profile"),
            Some(AgentsAction::Profile)
        );
    }

    #[test]
    fn parse_parameterized_callbacks() {
        assert_eq!(
            parse_agents_callback("agents:card:alpha"),
            Some(AgentsAction::Card("alpha".into()))
        );
        assert_eq!(
            parse_agents_callback("agents:activate:alpha"),
            Some(AgentsAction::Activate("alpha".into()))
        );
        assert_eq!(
            parse_agents_callback("agents:manage:alpha"),
            Some(AgentsAction::Manage("alpha".into()))
        );
        assert_eq!(
            parse_agents_callback("agents:unbind:alpha"),
            Some(AgentsAction::Unbind("alpha".into()))
        );
        assert_eq!(
            parse_agents_callback("agents:restrict:alpha"),
            Some(AgentsAction::RestrictAccess("alpha".into()))
        );
        assert_eq!(
            parse_agents_callback("agents:unrestrict:alpha"),
            Some(AgentsAction::UnrestrictAccess("alpha".into()))
        );
        assert_eq!(
            parse_agents_callback("agents:rotate:alpha"),
            Some(AgentsAction::RotateToken("alpha".into()))
        );
        assert_eq!(
            parse_agents_callback("agents:assign:alpha"),
            Some(AgentsAction::Assign("alpha".into()))
        );
        assert_eq!(
            parse_agents_callback("agents:editprofile:alpha"),
            Some(AgentsAction::ProfileFor("alpha".into()))
        );
        assert_eq!(
            parse_agents_callback("agents:mcp:alpha"),
            Some(AgentsAction::Mcp("alpha".into()))
        );
        assert_eq!(
            parse_agents_callback("agents:mon:alpha"),
            Some(AgentsAction::McpEnable("alpha".into()))
        );
        assert_eq!(
            parse_agents_callback("agents:moff:alpha"),
            Some(AgentsAction::McpDisable("alpha".into()))
        );
        assert_eq!(
            parse_agents_callback("agents:mtg:alpha:aiworkers:on"),
            Some(AgentsAction::McpToggle {
                alias: "alpha".into(),
                server: "aiworkers".into(),
                grant: true,
            })
        );
        assert_eq!(
            parse_agents_callback("agents:mln:alpha:aiworkers"),
            None,
            "OAuth sign-in was removed with the hosted-MCP catalog entry"
        );
        assert_eq!(
            parse_agents_callback("agents:persona:custom"),
            Some(AgentsAction::PersonaCustom)
        );
        assert_eq!(
            parse_agents_callback("agents:agmd:skip"),
            Some(AgentsAction::AgentsMdSkip)
        );
        assert_eq!(
            parse_agents_callback("agents:model:anthropic.default"),
            Some(AgentsAction::Model("anthropic.default".into()))
        );
        assert_eq!(
            parse_agents_callback("agents:model:keep"),
            Some(AgentsAction::Model("keep".into()))
        );
        assert_eq!(
            parse_agents_callback("agents:profile:avatar"),
            Some(AgentsAction::ProfileSetAvatar)
        );
    }

    #[test]
    fn parse_avatar_and_role_callbacks() {
        assert_eq!(
            parse_agents_callback("agents:avatar"),
            Some(AgentsAction::AvatarMenu)
        );
        assert_eq!(
            parse_agents_callback("agents:avatar:self"),
            Some(AgentsAction::AvatarGenSelf)
        );
        assert_eq!(
            parse_agents_callback("agents:avatar:prompt"),
            Some(AgentsAction::AvatarGenPrompt)
        );
        assert_eq!(
            parse_agents_callback("agents:persona:role:seller"),
            Some(AgentsAction::PersonaRole("seller".into()))
        );
        assert_eq!(parse_agents_callback("agents:persona:role:"), None);
        assert_eq!(parse_agents_callback("agents:avatar:bogus"), None);
    }

    #[test]
    fn every_role_key_has_a_label_and_soul() {
        for &key in crate::role_personas::role_keys() {
            let label = role_label(key, BotUiLanguage::En);
            assert!(!label.is_empty(), "missing label for {key}");
            assert!(
                crate::role_personas::role_soul(key, BotUiLanguage::En, "Aria").is_some(),
                "missing soul for {key}"
            );
        }
    }

    #[test]
    fn parse_rejects_unknown() {
        assert_eq!(parse_agents_callback("other:list"), None);
        assert_eq!(parse_agents_callback("agents:activate:"), None);
        assert_eq!(parse_agents_callback("agents:persona:bogus"), None);
        assert_eq!(parse_agents_callback("agents:bogus"), None);
    }

    #[test]
    fn wizard_step_input_classification() {
        assert!(!WizardStep::SelectKind.awaits_text());
        assert!(WizardStep::AwaitName.awaits_text());
        assert!(WizardStep::AwaitCustomSoul.awaits_text());
        assert!(WizardStep::AwaitAvatarPrompt.awaits_text());
        assert!(!WizardStep::SelectPersona.awaits_text());
        assert!(WizardStep::AwaitAvatar.awaits_photo());
        assert!(!WizardStep::AwaitName.awaits_photo());
    }

    #[test]
    fn persona_card_offers_every_role() {
        let page = persona_card("Aria", BotUiLanguage::En);
        let flat = page.keyboard.to_string();
        for &key in crate::role_personas::role_keys() {
            assert!(
                flat.contains(&format!("agents:persona:role:{key}")),
                "persona card missing role {key}"
            );
        }
        assert!(flat.contains("agents:persona:custom"));
        assert!(flat.contains("agents:persona:skip"));
    }

    #[test]
    fn avatar_card_has_generation_and_remove_controls() {
        let page = avatar_card("alpha", BotUiLanguage::En);
        let flat = page.keyboard.to_string();
        assert!(flat.contains("agents:profile:avatar"));
        assert!(flat.contains("agents:avatar:self"));
        assert!(flat.contains("agents:avatar:prompt"));
        assert!(flat.contains("agents:profile:rmavatar"));
        assert!(flat.contains("agents:profile"));
    }

    #[test]
    fn profile_card_hides_remove_avatar_behind_submenu() {
        let page = profile_card("alpha", BotUiLanguage::En);
        let flat = page.keyboard.to_string();
        // Avatar button now opens the submenu; no top-level remove-avatar.
        assert!(flat.contains("agents:avatar"));
        assert!(!flat.contains("agents:profile:rmavatar"));
    }

    #[test]
    fn list_marks_active_agent() {
        let agents = vec![
            AgentSummary {
                alias: "alpha".into(),
                enabled: true,
                active: true,
                bound: true,
                model_provider: "anthropic.default".into(),
            },
            AgentSummary {
                alias: "beta".into(),
                enabled: true,
                active: false,
                bound: false,
                model_provider: "openai.default".into(),
            },
        ];
        let page = build_agents_list(&agents, BotUiLanguage::En);
        let rows = page.keyboard["inline_keyboard"].as_array().unwrap();
        // Two agent rows + New + Refresh. Bind/default live on the card; the
        // profile button is per-agent and sits beside each name.
        assert_eq!(rows.len(), 4);
        // alpha owns a bot (no link resolved here): opens its profile, no switch.
        assert_eq!(rows[0][0]["callback_data"], "agents:editprofile:alpha");
        assert!(rows[0][0]["text"].as_str().unwrap().starts_with("✅"));
        assert_eq!(rows[0][1]["callback_data"], "agents:editprofile:alpha");
        assert_eq!(rows[0].as_array().unwrap().len(), 2, "no ⚙️ button");
        assert_eq!(rows[1][0]["callback_data"], "agents:pick:beta");
        assert_eq!(rows[1][1]["callback_data"], "agents:editprofile:beta");
        assert!(!page.keyboard.to_string().contains("agents:activate:"));
        assert!(page.text.contains("bot bound"));
        assert!(page.text.contains("Profile"));
    }

    #[test]
    fn agents_list_has_no_bind_or_default_buttons() {
        let agents = [AgentSummary {
            alias: "n1".into(),
            enabled: true,
            active: false,
            bound: false,
            model_provider: String::new(),
        }];
        let page = build_agents_list_with(
            &agents,
            BotUiLanguage::Ru,
            AgentsListOpts {
                allow_activate: true,
                ..AgentsListOpts::default()
            },
        );
        let flat = page.keyboard.to_string();
        assert!(!flat.contains("https://t.me/newbot"));
        assert!(!flat.contains("agents:activate:n1"));
        assert!(!flat.contains("⭐ По умолчанию"));
        assert!(!flat.contains("🔗 Привязать бота"));
        assert!(page.text.contains("Профиль"));
    }

    #[test]
    fn dedicated_list_hides_bind_and_default() {
        let agents = [AgentSummary {
            alias: "n1".into(),
            enabled: true,
            active: true,
            bound: true,
            model_provider: String::new(),
        }];
        let page = build_agents_list_with(
            &agents,
            BotUiLanguage::Ru,
            AgentsListOpts {
                allow_activate: false,
                ..AgentsListOpts::default()
            },
        );
        let flat = page.keyboard.to_string();
        assert!(!flat.contains("agents:activate:"));
        assert!(!flat.contains("https://t.me/newbot"));
        assert!(page.text.contains("отдельный бот"));
    }

    #[test]
    fn agent_card_unbound_has_bind_url_not_activate_callback_on_name() {
        let page = build_agent_card(
            &AgentCardView {
                alias: "n1".into(),
                model_provider: "aiworkers.default".into(),
                active_on_operator: false,
                bound_username: None,
                can_manage_bots: true,
                allow_activate: true,
                newbot_url: Some("https://t.me/newbot/MgrBot/n1bot?name=n1".into()),
                open_url: None,
                key_miniapp_url: None,
                has_provider_key: false,
                mcp_granted: false,
            },
            BotUiLanguage::Ru,
        );
        let flat = page.keyboard.to_string();
        assert!(flat.contains("agents:activate:n1"));
        assert!(flat.contains("https://t.me/newbot/MgrBot/n1bot?name=n1"));
        assert!(flat.contains("\"url\""));
        assert!(!flat.contains("agents:manage:n1"));
        assert!(flat.contains("agents:editprofile:n1"));
        assert!(
            !flat.contains("agents:mcp:n1"),
            "MCP button stays hidden until the agent has a grant"
        );
    }

    #[test]
    fn agent_card_bound_has_open_and_manage() {
        let page = build_agent_card(
            &AgentCardView {
                alias: "n1".into(),
                model_provider: String::new(),
                active_on_operator: true,
                bound_username: Some("n1bot".into()),
                can_manage_bots: true,
                allow_activate: true,
                newbot_url: None,
                open_url: Some("https://t.me/n1bot".into()),
                key_miniapp_url: None,
                has_provider_key: false,
                mcp_granted: false,
            },
            BotUiLanguage::En,
        );
        let flat = page.keyboard.to_string();
        assert!(flat.contains("https://t.me/n1bot"));
        assert!(flat.contains("agents:manage:n1"));
        assert!(flat.contains("agents:activate:n1"));
        assert!(page.text.contains("@n1bot"));
    }

    #[test]
    fn dedicated_bot_hides_activate() {
        let page = build_agent_card(
            &AgentCardView {
                alias: "n1".into(),
                model_provider: String::new(),
                active_on_operator: true,
                bound_username: Some("n1bot".into()),
                can_manage_bots: false,
                allow_activate: false,
                newbot_url: None,
                open_url: Some("https://t.me/n1bot".into()),
                key_miniapp_url: None,
                has_provider_key: false,
                mcp_granted: false,
            },
            BotUiLanguage::En,
        );
        let flat = page.keyboard.to_string();
        assert!(!flat.contains("agents:activate:"));
    }

    #[test]
    fn agent_card_web_app_connect_key_button() {
        let page = build_agent_card(
            &AgentCardView {
                alias: "n1".into(),
                model_provider: "aiworkers.default".into(),
                active_on_operator: true,
                bound_username: None,
                can_manage_bots: false,
                allow_activate: true,
                newbot_url: None,
                open_url: None,
                key_miniapp_url: Some(
                    "https://neuro.example.com/twa/provider-key/n1?tg=tg&family=aiworkers".into(),
                ),
                has_provider_key: false,
                mcp_granted: false,
            },
            BotUiLanguage::Ru,
        );
        let flat = page.keyboard.to_string();
        assert!(flat.contains("web_app"));
        assert!(flat.contains("/twa/provider-key/n1"));
        assert!(flat.contains("Подключить ключ"));
        assert!(page.text.contains("api.knopka.click"));
        let buttons = page.keyboard["inline_keyboard"].as_array().unwrap();
        let connect = buttons
            .iter()
            .flat_map(|row| row.as_array().into_iter().flatten())
            .find(|b| b["text"].as_str() == Some("🔑 Подключить ключ"))
            .unwrap();
        assert!(connect.get("web_app").is_some());
        assert!(connect.get("url").is_none());
        let with_key = build_agent_card(
            &AgentCardView {
                alias: "n1".into(),
                model_provider: "aiworkers.default".into(),
                active_on_operator: true,
                bound_username: None,
                can_manage_bots: false,
                allow_activate: true,
                newbot_url: None,
                open_url: None,
                key_miniapp_url: Some("https://neuro.example.com/twa/provider-key/n1".into()),
                has_provider_key: true,
                mcp_granted: false,
            },
            BotUiLanguage::Ru,
        );
        assert!(with_key.keyboard.to_string().contains("Сменить ключ"));
        assert!(with_key.text.contains("Ключ задан"));
    }

    #[test]
    fn manage_card_toggles_restrict() {
        let page = build_manage_card("n1", Some("n1bot"), false, BotUiLanguage::En);
        let flat = page.keyboard.to_string();
        assert!(flat.contains("agents:restrict:n1"));
        assert!(flat.contains("agents:rotate:n1"));
        assert!(flat.contains("agents:unbind:n1"));
        assert!(flat.contains("agents:editprofile:n1"));
        let locked = build_manage_card("n1", Some("n1bot"), true, BotUiLanguage::En);
        assert!(locked.keyboard.to_string().contains("agents:unrestrict:n1"));
    }

    #[test]
    fn empty_list_has_controls_only() {
        let page = build_agents_list(&[], BotUiLanguage::Ru);
        let rows = page.keyboard["inline_keyboard"].as_array().unwrap();
        // New + Refresh. The profile button is per-agent, so an empty list has none.
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][0]["callback_data"], "agents:new");
    }

    #[test]
    fn model_card_lists_keep_plus_providers() {
        let providers = vec![
            ("anthropic.default".to_string(), "claude".to_string()),
            ("openai.default".to_string(), String::new()),
        ];
        let page = model_card(&providers, BotUiLanguage::En);
        let rows = page.keyboard["inline_keyboard"].as_array().unwrap();
        // keep + 2 providers + cancel.
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0][0]["callback_data"], "agents:model:keep");
        assert_eq!(
            rows[1][0]["callback_data"],
            "agents:model:anthropic.default"
        );
    }

    #[test]
    fn new_agent_wizard_starts_at_kind() {
        let w = AgentWizard::new_agent();
        assert_eq!(w.step, WizardStep::SelectKind);
        assert_eq!(w.draft.dedicated, None);
    }

    #[test]
    fn kind_card_asks_dedicated_or_interactive() {
        let page = kind_card(BotUiLanguage::Ru);
        let flat = page.keyboard.to_string();
        assert!(flat.contains("agents:kind:dedicated"));
        assert!(flat.contains("agents:kind:interactive"));
        assert!(page.text.contains("Отдельный бот"));
    }

    #[test]
    fn created_dedicated_card_bind_url_not_activate() {
        let page = created_dedicated_card(
            "n1",
            Some("https://t.me/newbot/Mgr/n1bot?name=n1"),
            BotUiLanguage::Ru,
        );
        let flat = page.keyboard.to_string();
        assert!(flat.contains("https://t.me/newbot/Mgr/n1bot?name=n1"));
        assert!(!flat.contains("agents:activate:"));
        assert!(flat.contains("agents:list"));
    }

    #[test]
    fn created_dedicated_card_without_manage_shows_warning() {
        let page = created_dedicated_card("n1", None, BotUiLanguage::Ru);
        assert!(page.text.contains("Bot Management Mode"));
        assert!(!page.keyboard.to_string().contains("agents:activate:"));
    }

    fn mcp_row(name: &str, granted: bool, oauth: bool, signed_in: bool) -> McpServerRow {
        McpServerRow {
            name: name.into(),
            transport: if oauth { "http".into() } else { "stdio".into() },
            url: oauth.then(|| "https://mcp.example.com/v1/mcp".into()),
            granted,
            oauth,
            signed_in,
            needs_secret: false,
            has_secret: false,
            login_hint_url: None,
            secret_miniapp_url: None,
            unresolved: false,
            spawn_ready: true,
            installed_version: None,
            latest_version: None,
        }
    }

    #[test]
    fn mcp_card_secret_web_app_button() {
        let mut row = mcp_row("aiworkers", true, false, false);
        row.needs_secret = true;
        row.has_secret = false;
        row.secret_miniapp_url = Some("https://neuro.example.com/twa/mcp-key/aiworkers".into());
        row.login_hint_url = Some("https://t.me/aiworkersbot?start=mcp".into());
        let page = build_mcp_card("n1", &[row], BotUiLanguage::Ru);
        let flat = page.keyboard.to_string();
        // A login-capable server (aiworkers) confirms in the bot, not a Mini App.
        assert!(!flat.contains("web_app"));
        assert!(flat.contains("agents:mkey:n1:aiworkers"));
        assert!(page.text.contains("нужен токен"));
        assert!(
            !page.text.contains("/restart"),
            "grant takes effect on the next turn; do not tell the operator to restart"
        );
    }

    #[test]
    fn mcp_card_secret_falls_back_to_chat_paste_without_https_origin() {
        let mut row = mcp_row("aiworkers", true, false, false);
        row.needs_secret = true;
        row.login_hint_url = Some("https://t.me/aiworkersbot?start=mcp".into());
        let page = build_mcp_card("n1", &[row], BotUiLanguage::Ru);
        let flat = page.keyboard.to_string();
        assert!(!flat.contains("web_app"));
        assert!(flat.contains("agents:mkey:n1:aiworkers"));
        assert_eq!(
            parse_agents_callback("agents:mkey:n1:aiworkers"),
            Some(AgentsAction::McpKey {
                alias: "n1".into(),
                server: "aiworkers".into(),
            })
        );
        assert_eq!(parse_agents_callback("agents:mkey:n1"), None);
    }

    #[test]
    fn mcp_card_reports_unresolved_bundle_reference() {
        let mut row = mcp_row("elevenlabs", false, false, false);
        row.unresolved = true;
        row.transport = "—".into();
        let page = build_mcp_card("n1", &[row], BotUiLanguage::Ru);
        assert!(
            page.text.contains("elevenlabs"),
            "the dead name must be visible, not silently dropped"
        );
        assert!(
            page.text.contains("не найден"),
            "the card must say the name resolves to nothing"
        );
    }

    #[test]
    fn mcp_card_flags_not_ready_stdio_server() {
        let mut row = mcp_row("aiworkers", true, false, false);
        row.spawn_ready = false;
        let page = build_mcp_card("n1", &[row], BotUiLanguage::Ru);
        assert!(
            page.text.contains("не готов"),
            "a stdio server missing git/uv must be flagged before the operator waits"
        );
    }

    #[test]
    fn mcp_card_omits_not_ready_suffix_when_spawnable() {
        let row = mcp_row("aiworkers", true, false, false);
        let page = build_mcp_card("n1", &[row], BotUiLanguage::Ru);
        assert!(!page.text.contains("не готов"));
    }

    #[test]
    fn mcp_card_shows_version_without_update_button_when_current() {
        let mut row = mcp_row("aiworkers", true, false, false);
        row.installed_version = Some("27e0f8c".into());
        row.latest_version = Some("27e0f8c".into());
        let page = build_mcp_card("n1", &[row], BotUiLanguage::Ru);
        assert!(page.text.contains("27e0f8c"));
        assert!(
            !page.keyboard.to_string().contains("agents:mup:"),
            "no update button when installed already matches latest"
        );
    }

    #[test]
    fn mcp_card_offers_update_when_stale() {
        let mut row = mcp_row("aiworkers", true, false, false);
        row.installed_version = Some("27e0f8c".into());
        row.latest_version = Some("a1b2c3d".into());
        let page = build_mcp_card("n1", &[row], BotUiLanguage::Ru);
        assert!(page.text.contains("27e0f8c"));
        assert!(page.text.contains("a1b2c3d"));
        let flat = page.keyboard.to_string();
        assert!(
            flat.contains("agents:mup:n1:aiworkers"),
            "an available update must offer an /update_mcp button: {flat}"
        );
    }

    #[test]
    fn mcp_update_callback_parses() {
        assert_eq!(
            parse_agents_callback("agents:mup:n1:aiworkers"),
            Some(AgentsAction::McpUpdate {
                alias: "n1".into(),
                server: "aiworkers".into(),
            })
        );
        assert_eq!(parse_agents_callback("agents:mup:n1"), None);
        assert_eq!(parse_agents_callback("agents:mup:"), None);
    }

    #[test]
    fn agent_card_shows_mcp_button_only_when_granted() {
        let hidden = build_agent_card(
            &AgentCardView {
                alias: "n1".into(),
                model_provider: String::new(),
                active_on_operator: true,
                bound_username: None,
                can_manage_bots: false,
                allow_activate: true,
                newbot_url: None,
                open_url: None,
                key_miniapp_url: None,
                has_provider_key: false,
                mcp_granted: false,
            },
            BotUiLanguage::En,
        );
        assert!(!hidden.keyboard.to_string().contains("agents:mcp:n1"));
        let shown = build_agent_card(
            &AgentCardView {
                alias: "n1".into(),
                model_provider: String::new(),
                active_on_operator: true,
                bound_username: None,
                can_manage_bots: false,
                allow_activate: true,
                newbot_url: None,
                open_url: None,
                key_miniapp_url: None,
                has_provider_key: false,
                mcp_granted: true,
            },
            BotUiLanguage::En,
        );
        assert!(shown.keyboard.to_string().contains("agents:mcp:n1"));
    }

    #[test]
    fn mcp_card_toggles_without_oauth_button() {
        let page = build_mcp_card(
            "n1",
            &[mcp_row("remote-fs", false, true, false)],
            BotUiLanguage::Ru,
        );
        let flat = page.keyboard.to_string();
        assert!(flat.contains("agents:mon:n1"));
        assert!(flat.contains("agents:mtg:n1:remote-fs:on"));
        assert!(
            !flat.contains("agents:mln:"),
            "hosted-MCP OAuth sign-in is gone; a custom HTTP server is configured in TOML"
        );
        assert!(page.text.contains("remote-fs"));
        assert!(page.text.contains("нужен вход"));
    }

    #[test]
    fn mcp_slash_focus_shows_server_not_unknown_command() {
        let mut row = mcp_row("aiworkers", true, false, false);
        row.needs_secret = true;
        row.has_secret = true;
        let text = format_mcp_slash(&[row], Some("aiworkers"), BotUiLanguage::Ru);
        assert!(text.contains("aiworkers"));
        assert!(text.contains("токен задан"));
        assert!(!text.contains("Unknown command"));
        assert!(!text.contains("/restart"));
    }

    /// The `/agents` list must offer, for every agent, both the name button
    /// (which opens the card where the bot is switched) and a per-agent
    /// profile button. The profile button carries the alias so it opens *that*
    /// agent's profile rather than whichever agent happens to be active.
    #[test]
    fn list_row_has_name_and_per_agent_profile_button() {
        let agents = vec![
            AgentSummary {
                alias: "alpha".into(),
                enabled: true,
                active: true,
                bound: false,
                model_provider: "anthropic.default".into(),
            },
            AgentSummary {
                alias: "beta".into(),
                enabled: true,
                active: false,
                bound: false,
                model_provider: "anthropic.default".into(),
            },
        ];
        let page = build_agents_list(&agents, BotUiLanguage::En);
        let flat = page.keyboard.to_string();
        for alias in ["alpha", "beta"] {
            assert!(
                flat.contains(&format!("agents:pick:{alias}")),
                "list must keep the name button for {alias}"
            );
            assert!(
                flat.contains(&format!("agents:editprofile:{alias}")),
                "list must offer a per-agent profile button for {alias}"
            );
        }
        // The old single global profile button is gone — profile is per-agent now.
        assert!(
            !flat.contains("\"agents:profile\""),
            "global profile button must be replaced by per-agent buttons"
        );
    }

    /// A dedicated (per-agent) bot still offers the profile button — Write /
    /// Connect bot, key, MCP and delete all live there now.
    #[test]
    fn dedicated_list_keeps_profile_button_and_card_name() {
        let agents = vec![AgentSummary {
            alias: "alpha".into(),
            enabled: true,
            active: true,
            bound: true,
            model_provider: "anthropic.default".into(),
        }];
        let page = build_agents_list_with(
            &agents,
            BotUiLanguage::En,
            AgentsListOpts {
                allow_activate: false,
                ..AgentsListOpts::default()
            },
        );
        let flat = page.keyboard.to_string();
        assert!(flat.contains("agents:editprofile:alpha"));
        assert!(flat.contains("agents:card:alpha"));
    }

    /// The profile card exposes MCP only when the agent actually holds a
    /// grant, so the button never leads to an empty MCP page.
    #[test]
    fn profile_card_offers_mcp_only_when_granted() {
        let without = profile_card_with("alpha", BotUiLanguage::En, false);
        assert!(!without.keyboard.to_string().contains("agents:mcp:alpha"));

        let with = profile_card_with("alpha", BotUiLanguage::En, true);
        assert!(
            with.keyboard.to_string().contains("agents:mcp:alpha"),
            "granted agent must expose MCP from the profile card"
        );
    }

    #[test]
    fn security_callbacks_parse_and_confirm_card_applies_directly() {
        assert_eq!(
            parse_agents_callback("agents:secl:a:cmd:2"),
            Some(AgentsAction::SecurityList {
                alias: "a".into(),
                key: "cmd".into(),
                page: 2
            })
        );
        assert_eq!(
            parse_agents_callback("agents:secr:a:cmd:5"),
            Some(AgentsAction::SecurityRemove {
                alias: "a".into(),
                key: "cmd".into(),
                idx: 5
            })
        );
        assert_eq!(
            parse_agents_callback("agents:secy:a:level:full"),
            Some(AgentsAction::SecuritySet {
                alias: "a".into(),
                key: "level".into(),
                value: "full".into()
            })
        );
        assert_eq!(
            parse_agents_callback("agents:secz:a:ws:false"),
            Some(AgentsAction::SecurityApply {
                alias: "a".into(),
                key: "ws".into(),
                value: "false".into()
            })
        );
        let confirm = security_confirm_card("a", "ws", "false", BotUiLanguage::En);
        assert!(
            confirm
                .keyboard
                .to_string()
                .contains("agents:secz:a:ws:false")
        );
        let flat = profile_card_with("a", BotUiLanguage::En, false)
            .keyboard
            .to_string();
        assert!(flat.contains("agents:sec:a"));
    }

    #[test]
    fn buy_menu_groups_by_role_and_filters_by_period() {
        use crate::aiworkers_onboard::PlanOffer;
        let plan = |id: &str, role: &str, name: &str, week: f64, month: f64| PlanOffer {
            id: id.into(),
            role: role.into(),
            plan: name.into(),
            label: format!("{role} {name}"),
            week: Some(week),
            month: Some(month),
        };
        let plans = [
            plan("chatgpt-go", "chatgpt", "Go", 2.33, 8.0),
            plan("chatgpt-plus", "chatgpt", "Plus", 5.83, 20.0),
            plan("claude-pro", "claude", "Pro", 5.83, 20.0),
        ];
        let menu = keybuy_menu_card("n1", &plans, BotUiLanguage::Ru)
            .keyboard
            .to_string();
        assert_eq!(
            menu.matches("agents:kmr:n1:").count(),
            2,
            "one button per role"
        );
        assert!(menu.contains("🟢 ChatGPT"));
        assert!(!menu.contains("manager"));
        let page = keybuy_role_card("n1", "chatgpt", "week", &plans, BotUiLanguage::Ru);
        let flat = page.keyboard.to_string();
        assert!(flat.contains("agents:kmc:n1:p.chatgpt-go:week"));
        assert!(!flat.contains("claude-pro"));
        assert!(flat.contains("agents:kmr:n1:chatgpt:month"));
        assert_eq!(
            parse_agents_callback("agents:kmr:n1:chatgpt:week"),
            Some(AgentsAction::KeyBuyRole {
                alias: "n1".into(),
                role: "chatgpt".into(),
                period: "week".into()
            })
        );
    }

    #[test]
    fn config_and_keymodel_callbacks_roundtrip() {
        assert_eq!(
            parse_agents_callback("agents:cfgp:a:2"),
            Some(AgentsAction::ConfigTab {
                alias: "a".into(),
                page: 2
            })
        );
        assert_eq!(
            parse_agents_callback("agents:cfgv:a:risk-profile:1"),
            Some(AgentsAction::ConfigVariant {
                alias: "a".into(),
                field: "risk-profile".into(),
                idx: 1
            })
        );
        assert_eq!(
            parse_agents_callback("agents:kmp:a:aiworkers.a"),
            Some(AgentsAction::KeyPin {
                alias: "a".into(),
                reference: "aiworkers.a".into()
            })
        );
        let page = profile_card_with("a", BotUiLanguage::En, false);
        let flat = page.keyboard.to_string();
        assert!(flat.contains("agents:cfg:a") && flat.contains("agents:km:a"));
    }
}

#[cfg(test)]
mod external_list_tests {
    use super::*;
    use crate::ops::{AgentSummary, ExternalBotSummary};

    fn agent(alias: &str, bound: bool) -> AgentSummary {
        AgentSummary {
            alias: alias.into(),
            enabled: true,
            active: false,
            bound,
            model_provider: String::new(),
        }
    }

    fn buttons(page: &AgentsPage) -> Vec<serde_json::Value> {
        page.keyboard["inline_keyboard"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|r| r.as_array().unwrap().clone())
            .collect()
    }

    #[test]
    fn external_bot_has_link_and_remove_but_no_card() {
        let opts = AgentsListOpts {
            external_bots: vec![ExternalBotSummary {
                alias: "friend_bot".into(),
                username: "Friend_Bot".into(),
                title: None,
            }],
            ..AgentsListOpts::default()
        };
        let page = build_agents_list_with(&[agent("a", false)], BotUiLanguage::En, opts);
        let b = buttons(&page);
        assert!(b.iter().any(|x| x["url"] == "https://t.me/Friend_Bot"));
        assert!(
            b.iter()
                .any(|x| x["callback_data"] == cb("extrm:friend_bot"))
        );
        assert!(page.text.contains("@Friend_Bot"));
    }

    #[test]
    fn dedicated_bot_links_to_operator_for_switchable_agents() {
        let opts = AgentsListOpts {
            allow_activate: false,
            operator_url: Some("https://t.me/Main_bot".into()),
            write_urls: [("b".to_string(), "https://t.me/B_bot".to_string())].into(),
            ..AgentsListOpts::default()
        };
        let page = build_agents_list_with(
            &[agent("a", false), agent("b", true)],
            BotUiLanguage::En,
            opts,
        );
        let urls: Vec<_> = buttons(&page)
            .iter()
            .filter_map(|x| x["url"].as_str().map(str::to_string))
            .collect();
        // parent link on top, switchable `a` -> operator, bound `b` -> own bot
        assert_eq!(
            urls,
            [
                "https://t.me/Main_bot",
                "https://t.me/Main_bot",
                "https://t.me/B_bot"
            ]
        );
    }

    #[test]
    fn extrm_callback_parses() {
        assert_eq!(
            parse_agents_callback("agents:extrm:x_bot"),
            Some(AgentsAction::ExtRemove("x_bot".into()))
        );
    }
}
