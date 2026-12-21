use crate::cron::{
    CronJob, CronJobPatch, DeliveryConfig, JobSnapshot, Schedule, deserialize_maybe_stringified,
};
use chrono::DateTime;
use serde_json::{Value, json};
use std::str::FromStr;
use zeroclaw_api::conversation_binding::ConversationBinding;

pub(crate) const CRON_TZ_DESCRIPTION: &str = "Optional explicit IANA timezone name, e.g. 'America/New_York'. If omitted, the schedule uses the runtime local timezone. For user-facing schedules, pass an explicit IANA timezone.";

pub(crate) const AT_DESCRIPTION: &str = "RFC3339 timestamp with explicit Z or offset, e.g. '2025-12-31T23:59:00Z' or '2025-12-31T18:59:00-05:00'.";

pub(crate) fn deserialize_schedule_arg(value: &Value) -> Result<Schedule, String> {
    reject_at_without_explicit_offset(value)?;
    deserialize_maybe_stringified::<Schedule>(value)
        .map_err(|err| format!("Invalid schedule: {err}"))
}

pub(crate) fn deserialize_patch_arg(value: &Value) -> Result<CronJobPatch, String> {
    if let Some(normalized) = normalize_maybe_stringified_json(value)
        && let Some(schedule) = normalized.get("schedule")
    {
        reject_at_without_explicit_offset(schedule)
            .map_err(|err| err.replacen("Invalid schedule", "Invalid patch payload", 1))?;
    }

    deserialize_maybe_stringified::<CronJobPatch>(value)
        .map_err(|err| format!("Invalid patch payload: {err}"))
}

/// True when the stored delivery config names a complete announce destination.
/// The validation helper remains the source of truth for what counts as complete.
pub(crate) fn has_configured_delivery(delivery: &DeliveryConfig) -> bool {
    delivery.mode.eq_ignore_ascii_case("announce")
        && crate::cron::validate_delivery_config(Some(delivery)).is_ok()
}

/// Who may read the output of a job's runs that were tied to a conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BoundOutput {
    /// The job has no conversation binding.
    Unbound,
    /// The job is bound to the conversation this tool call is running in.
    Readable,
    /// The job is bound to another conversation, or its binding cannot be
    /// read. Output tied to a conversation stays with that conversation.
    Withheld,
}

/// Decide [`BoundOutput`] from a job's stored binding and the conversation the
/// current turn is serving. Neither can be set by a tool argument. An
/// unreadable binding withholds.
pub(crate) fn bound_output(
    binding: &anyhow::Result<Option<ConversationBinding>>,
    agent_alias: &str,
) -> BoundOutput {
    match binding {
        Ok(None) => BoundOutput::Unbound,
        Ok(Some(binding))
            if ConversationBinding::of_current_turn(agent_alias).as_ref() == Some(binding) =>
        {
            BoundOutput::Readable
        }
        Ok(Some(_)) | Err(_) => BoundOutput::Withheld,
    }
}

pub(crate) fn cron_add_output(job: &CronJob) -> Value {
    let fields = timezone_confirmation_fields(job);
    json!({
        "id": job.id,
        "name": job.name,
        "job_type": job.job_type,
        "schedule": job.schedule,
        "next_run": job.next_run,
        "next_run_utc": job.next_run,
        "schedule_timezone": fields.schedule_timezone,
        "timezone_source": fields.timezone_source,
        "next_run_local": fields.next_run_local,
        "enabled": job.enabled,
        "allowed_tools": job.allowed_tools,
        "delivery": &job.delivery,
        "delivery_configured": has_configured_delivery(&job.delivery)
    })
}

fn cron_job_output(job: &CronJob) -> serde_json::Result<Value> {
    let mut output = serde_json::to_value(job)?;
    if let Value::Object(ref mut object) = output {
        let fields = timezone_confirmation_fields(job);
        object.insert("next_run_utc".to_string(), json!(job.next_run));
        object.insert("schedule_timezone".to_string(), fields.schedule_timezone);
        object.insert("timezone_source".to_string(), fields.timezone_source);
        object.insert("next_run_local".to_string(), fields.next_run_local);
        object.insert(
            "delivery_configured".to_string(),
            json!(has_configured_delivery(&job.delivery)),
        );
    }
    Ok(output)
}

/// The job as an agent's cron tools show it: [`cron_job_output`], with
/// `last_output` left out when the binding read together with it says that
/// output belongs to another conversation.
pub(crate) fn cron_job_view(
    snapshot: &JobSnapshot,
    agent_alias: &str,
) -> serde_json::Result<Value> {
    let mut view = cron_job_output(&snapshot.job)?;
    if snapshot.job.last_output.is_some()
        && bound_output(&snapshot.binding, agent_alias) == BoundOutput::Withheld
        && let Value::Object(ref mut object) = view
    {
        object.insert("last_output".to_string(), Value::Null);
        object.insert("last_output_withheld".to_string(), json!(true));
    }
    Ok(view)
}

struct TimezoneConfirmationFields {
    schedule_timezone: Value,
    timezone_source: Value,
    next_run_local: Value,
}

fn timezone_confirmation_fields(job: &CronJob) -> TimezoneConfirmationFields {
    match &job.schedule {
        Schedule::Cron { tz: Some(tz), .. } => {
            let next_run_local = chrono_tz::Tz::from_str(tz).map_or(Value::Null, |timezone| {
                json!(job.next_run.with_timezone(&timezone).to_rfc3339())
            });
            TimezoneConfirmationFields {
                schedule_timezone: json!(tz),
                timezone_source: json!("explicit"),
                next_run_local,
            }
        }
        Schedule::Cron { tz: None, .. } => TimezoneConfirmationFields {
            schedule_timezone: json!("runtime local timezone"),
            timezone_source: json!("runtime_local"),
            next_run_local: json!(job.next_run.with_timezone(&chrono::Local).to_rfc3339()),
        },
        Schedule::At { .. } | Schedule::Every { .. } => TimezoneConfirmationFields {
            schedule_timezone: Value::Null,
            timezone_source: json!("not_applicable"),
            next_run_local: Value::Null,
        },
    }
}

fn reject_at_without_explicit_offset(value: &Value) -> Result<(), String> {
    let Some(normalized) = normalize_maybe_stringified_json(value) else {
        return Ok(());
    };

    if normalized.get("kind").and_then(Value::as_str) != Some("at") {
        return Ok(());
    }

    let Some(raw_at) = normalized.get("at").and_then(Value::as_str) else {
        return Ok(());
    };

    DateTime::parse_from_rfc3339(raw_at)
        .map(|_| ())
        .map_err(|err| {
            format!(
                "Invalid schedule: 'at' must be an RFC3339 timestamp with explicit Z or offset, \
                 e.g. 2026-05-18T09:00:00Z or 2026-05-18T09:00:00-04:00; got '{raw_at}': {err}"
            )
        })
}

/// True when an agent-supplied `cron_update` patch names an owning agent.
/// Ownership is not a `CronJobPatch` field, so serde would silently drop the
/// key; the tool rejects it instead so the model learns that reassignment is
/// operator-only (`zeroclaw cron update --agent`).
pub(crate) fn patch_requests_owner_change(value: &Value) -> bool {
    normalize_maybe_stringified_json(value)
        .as_ref()
        .and_then(Value::as_object)
        .is_some_and(|patch| patch.contains_key("agent_alias") || patch.contains_key("agent"))
}

fn normalize_maybe_stringified_json(value: &Value) -> Option<Value> {
    match value {
        Value::String(raw) => {
            let trimmed = raw.trim();
            if trimmed.starts_with('{') || trimmed.starts_with('[') {
                serde_json::from_str(trimmed).ok()
            } else {
                None
            }
        }
        other => Some(other.clone()),
    }
}
