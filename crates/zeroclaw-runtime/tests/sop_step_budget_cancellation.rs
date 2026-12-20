use std::future::Future;
use std::sync::{Arc, Mutex};
use std::task::{Context, Waker};

use zeroclaw_config::schema::SopConfig;
use zeroclaw_memory::NoneMemory;
use zeroclaw_runtime::sop::dispatch::{DispatchResult, dispatch_sop_event};
use zeroclaw_runtime::sop::types::SopAdmissionPolicy;
use zeroclaw_runtime::sop::{
    CancelOutcome, Sop, SopAuditLogger, SopEngine, SopEvent, SopExecutionMode, SopPriority,
    SopRunAction, SopRunStatus, SopRunStore, SopStep, SopStepKind, SopTrigger, SopTriggerSource,
    SqliteRunStore, StepRouting,
};

const STEP_BUDGET: usize = 128;
const SOP_NAME: &str = "deterministic-loop";

fn looping_engine(store: Arc<SqliteRunStore>) -> SopEngine {
    let mut engine = SopEngine::new(SopConfig::default()).with_store(store);
    engine.set_sops_for_test(vec![Sop {
        name: SOP_NAME.to_string(),
        description: "Bounded deterministic loop".to_string(),
        version: "0.1.0".to_string(),
        priority: SopPriority::Normal,
        execution_mode: SopExecutionMode::Deterministic,
        triggers: vec![SopTrigger::Manual],
        steps: vec![SopStep {
            number: 1,
            title: "Loop".to_string(),
            kind: SopStepKind::Capability,
            capability: Some("noop".to_string()),
            routing: StepRouting {
                next: Some(1),
                ..Default::default()
            },
            ..SopStep::default()
        }],
        cooldown_secs: 0,
        max_concurrent: 1,
        location: None,
        deterministic: true,
        admission_policy: SopAdmissionPolicy::Parallel,
        max_pending_approvals: 0,
        agent: None,
        decision: None,
    }]);
    engine
}

fn manual_event() -> SopEvent {
    SopEvent {
        source: SopTriggerSource::Manual,
        topic: None,
        payload: None,
        timestamp: "2026-06-28T00:00:00Z".to_string(),
    }
}

#[tokio::test]
async fn accepted_cancellation_wins_at_the_step_budget_boundary() {
    assert_cancellation_at_step_budget(false).await;
}

#[tokio::test]
async fn remote_cancellation_wins_at_the_step_budget_boundary() {
    assert_cancellation_at_step_budget(true).await;
}

async fn assert_cancellation_at_step_budget(request_from_another_engine: bool) {
    let store = Arc::new(SqliteRunStore::open_in_memory().unwrap());
    let engine = Arc::new(Mutex::new(looping_engine(store.clone())));
    let audit = SopAuditLogger::new(Arc::new(NoneMemory::default()));
    let mut driver = std::pin::pin!(dispatch_sop_event(&engine, &audit, manual_event()));

    // Each poll drives one capability and yields. Request cancellation after
    // the last yield, before the dispatcher finalizes the exhausted run.
    let mut context = Context::from_waker(Waker::noop());
    for _ in 0..STEP_BUDGET {
        assert!(driver.as_mut().poll(&mut context).is_pending());
    }
    let active = store.load_active_runs().unwrap();
    let [run] = active.as_slice() else {
        panic!("expected one active run after {STEP_BUDGET} steps");
    };
    let run_id = &run.run.run_id;
    assert_eq!(run.run.step_results.len(), STEP_BUDGET);

    let reason = "operator requested stop";
    let actor = "gateway:operator";
    let request_cancel = |requester: &mut SopEngine| {
        requester
            .cancel_run_idempotent(run_id, Some(reason.to_string()), Some(actor.to_string()))
            .unwrap()
    };
    let outcome = if request_from_another_engine {
        let mut other_engine = looping_engine(store.clone());
        other_engine.restore_runs();
        request_cancel(&mut other_engine)
    } else {
        request_cancel(&mut engine.lock().unwrap())
    };
    assert_eq!(outcome, Some(CancelOutcome::Requested));
    assert_eq!(
        store.load_run(run_id).unwrap().unwrap().run.status,
        SopRunStatus::CancelRequested
    );
    assert_eq!(store.claim_counts(SOP_NAME).unwrap(), (1, 1));

    let results = driver.await;
    assert_eq!(
        store.load_run(run_id).unwrap().unwrap().run.status,
        SopRunStatus::Cancelled
    );
    assert!(matches!(
        results.as_slice(),
        [DispatchResult::Started { action, .. }]
            if matches!(**action, SopRunAction::Cancelled { .. })
    ));
    assert_eq!(store.claim_counts(SOP_NAME).unwrap(), (0, 0));
    let events = engine.lock().unwrap().run_events(run_id).unwrap();
    assert!(events.iter().all(|event| event.kind != "run_failed"));
    let mut cancelled = events.iter().filter(|event| event.kind == "run_cancelled");
    let event = cancelled.next().expect("terminal cancellation event");
    assert_eq!(event.reason.as_deref(), Some(reason));
    assert_eq!(event.actor.as_deref(), Some(actor));
    assert!(cancelled.next().is_none());
}

#[tokio::test]
async fn exhausting_the_budget_without_cancellation_fails_and_releases_the_claim() {
    let store = Arc::new(SqliteRunStore::open_in_memory().unwrap());
    let engine = Arc::new(Mutex::new(looping_engine(store.clone())));
    let audit = SopAuditLogger::new(Arc::new(NoneMemory::default()));
    let results = dispatch_sop_event(&engine, &audit, manual_event()).await;
    let [DispatchResult::Started { run_id, action, .. }] = results.as_slice() else {
        panic!("expected one started run, got {results:?}");
    };

    assert!(matches!(
        **action,
        SopRunAction::Failed { ref reason, .. }
            if reason == "SOP headless driver step budget exhausted"
    ));
    let run = store.load_run(run_id).unwrap().unwrap().run;
    assert_eq!(run.status, SopRunStatus::Failed);
    assert_eq!(run.step_results.len(), STEP_BUDGET);
    assert_eq!(store.claim_counts(SOP_NAME).unwrap(), (0, 0));
}
