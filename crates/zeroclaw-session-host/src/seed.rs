use super::*;
use zeroclaw_infra::session_events::installation::creation_source;

pub(super) struct SessionSeed<'a> {
    pub session_key: &'a str,
    pub source: &'a str,
    pub alias: &'a str,
    pub actor: EventActor,
    pub context: ContextSnapshot,
}

impl SessionSeed<'_> {
    pub fn publish(
        self,
        store: &dyn SessionEventStore,
        stream: &SessionStreamId,
    ) -> anyhow::Result<()> {
        if store.head(stream)?.sequence != 0 {
            return Ok(());
        }
        let branch = BranchId::parse(format!("branch-{stream}"))?;
        let mut root = SessionEvent::typed(
            stream.clone(),
            EventData::SessionStarted {
                session_id: SessionId::parse(format!("session-{stream}"))?,
                owning_agent: self.alias.into(),
                capture_mode: CaptureMode::Native,
            },
            self.actor.clone(),
        )?;
        root.branch_id = Some(branch.clone());
        if let Some(id) = self.family.strip_prefix("gw_resume-") {
            let id = EventId::parse(id.to_owned())?;
            let predecessor = store.read_event(&id)?.context("TTL predecessor missing")?;
            anyhow::ensure!(
                matches!(&predecessor.body.data, EventData::SessionClosed { reason_key } if reason_key == "session_ttl_expired"),
                "session continuation requires TTL closure"
            );
            let after = EventCursor::beginning(predecessor.stream_id.clone());
            let first =
                store.read_page(&predecessor.stream_id, &after, None, 1, 4 * 1024 * 1024)?;
            anyhow::ensure!(
                matches!(first.events.first().map(|event| &event.body.data), Some(EventData::SessionStarted { owning_agent, .. }) if owning_agent == self.alias),
                "session continuation owning agent differs"
            );
            if matches!(
                first.events.first().map(|event| &event.actor),
                Some(EventActor::Principal { .. })
            ) {
                anyhow::ensure!(
                    first.events.first().map(|event| &event.actor) == Some(&self.actor),
                    "session continuation principal differs"
                );
            }
            root.causation_id = Some(id);
        }
        let messages = &self.context.messages;
        let conversation = PayloadRecord::json("session.conversation/v1", &messages)?;
        // The immutable seed creates IDs; later projections resolve its content
        // by source index instead of copying another transcript.
        let seeds: Vec<_> = messages.iter().enumerate().filter_map(|(source_index, message)| {
            match message {
                zeroclaw_api::model_provider::ConversationMessage::Chat(chat) if chat.role != "system" => {
                    Some(serde_json::json!({"source_index":source_index,"message_id":MessageId::new(),"role":chat.role}))
                }
                _ => None,
            }
        }).collect();
        let seeded = !seeds.is_empty();
        let context = PayloadRecord::json(
            "session.context/v1",
            &serde_json::json!({
                "messages_ref":StoredPayloadRef::from(&conversation),
                "seed_messages":seeds,
                "history_has_trim_breadcrumb":self.context.history_has_trim_breadcrumb,
            }),
        )?;
        let mut projection = SessionEvent::typed(
            stream.clone(),
            EventData::ContextProjectionCreated {
                source_ranges: vec![],
                summary_ref: None,
                budget: 0,
                reason_key: if seeded {
                    "host_seed"
                } else {
                    "initial_context"
                }
                .into(),
                algorithm_version: "native-entrance/v1".into(),
                result_ref: StoredPayloadRef::from(&context),
                summary_source_refs: vec![],
                transform_started_event_id: None,
            },
            self.actor.clone(),
        )?;
        projection.branch_id = Some(branch);
        let (identity, identity_payload) = session_key(stream.clone(), self.session_key)?;
        let (source, source_payload) = creation_source(stream.clone(), self.source)?;
        let mut events = vec![root, identity, source];
        let mut payloads = vec![identity_payload, source_payload];
        if seeded {
            let evidence = PayloadRecord::json(
                "session.evidence/v1",
                &serde_json::json!({"source_kind":"host_supplied_seed","source_message_count":messages.len()}),
            )?;
            events.push(SessionEvent::typed(
                stream.clone(),
                EventData::LegacyHistoryImported {
                    source_kind: "host_supplied_seed".into(),
                    import_receipt_ref: StoredPayloadRef::from(&evidence),
                    completeness: "context_only".into(),
                    known_gaps: vec!["prior_execution_not_observed".into()],
                },
                self.actor,
            )?);
            payloads.push(evidence);
        }
        events.push(projection);
        payloads.extend([conversation, context]);
        store.append_batch(AppendRequest {
            stream_id: stream.clone(),
            expected_head: EventCursor::beginning(stream.clone()),
            idempotency_key: format!("native-family-create:{stream}"),
            events,
            payloads,
            erasure_reference_commitment: None,
        })?;
        Ok(())
    }
}
