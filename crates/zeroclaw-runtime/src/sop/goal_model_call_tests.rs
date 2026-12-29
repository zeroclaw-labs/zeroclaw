//! Goal-accounting contract tests at the concrete SOP model-call boundary.

use crate::security::SecurityPolicy;
use crate::tools::DelegateTool;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use zeroclaw_api::tool::Tool;
use zeroclaw_kernel::tools::delegate::goal_model_test_support::*;

#[tokio::test]
async fn goal_sop_llm_generate_preserves_budget_and_cancellation_stops() {
    use crate::sop::capability::{
        CapabilityContext, LlmGenerateCapability, ProviderLlmAdapter, SopCapability,
    };
    use zeroclaw_goal::accounting::{GOAL_OPERATION_ACCOUNTING, GoalOrdinarySpendRefusal};

    let fixture = delegate_cost_fixture("http://127.0.0.1:1".into(), 1.0, true, 0).await;
    let (root, inner, tracker) = goal_scope_for_delegate_fixture(&fixture).await;
    tracker
        .record_usage(crate::cost::types::TokenUsage::new(
            "seed", 1_000_000, 0, 0, 2.0, 0.0, 0.0,
        ))
        .unwrap();
    let admits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let settlements = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let accountant: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
        Arc::new(AdmissionCountingDelegateAccounting {
            inner,
            admits: Arc::clone(&admits),
            settlements: Arc::clone(&settlements),
        });
    let provider =
        zeroclaw_providers::create_model_provider_from_ref(&fixture.config, "ollama.default")
            .unwrap();
    let adapter = ProviderLlmAdapter::with_route(
        Arc::from(provider),
        "ollama.default".into(),
        "delegate-cost-model".into(),
    );
    let capability = LlmGenerateCapability::new(Some(Arc::new(adapter)));
    let cost = crate::agent::cost::ToolLoopCostTrackingContext::new(
        Arc::clone(&tracker),
        Arc::new(crate::agent::cost::build_model_provider_pricing(
            &fixture.config,
        )),
    );
    let context = || CapabilityContext {
        run_id: "test-run".into(),
        sop_name: "test-sop".into(),
        step_number: 1,
        sop_location: None,
    };
    let refused = crate::agent::cost::TOOL_LOOP_COST_TRACKING_CONTEXT
        .scope(
            Some(cost.clone()),
            GOAL_OPERATION_ACCOUNTING.scope(
                Some(Arc::clone(&accountant)),
                root.scope(async {
                    capability.execute(context(), json!({"instruction": "summarize"}))
                }),
            ),
        )
        .await
        .expect_err("ordinary spend limit must stop the Goal");
    assert!(refused.is::<zeroclaw_api::tool::GoalChildOperationError>());
    assert!(refused.is::<GoalOrdinarySpendRefusal>());
    assert!(!format!("{refused:#}").contains("llm.generate: model call failed"));

    let mut allowed = fixture.config.cost.clone();
    allowed.daily_limit_usd = 1000.0;
    tracker.update_config(allowed);
    root.token().cancel();
    let cancelled = crate::agent::cost::TOOL_LOOP_COST_TRACKING_CONTEXT
        .scope(
            Some(cost),
            GOAL_OPERATION_ACCOUNTING.scope(
                Some(accountant),
                root.scope(async {
                    capability.execute(context(), json!({"instruction": "summarize"}))
                }),
            ),
        )
        .await
        .expect_err("Goal cancellation must stop the capability");
    assert!(cancelled.is::<zeroclaw_api::tool::GoalChildOperationError>());
    assert!(cancelled.is::<zeroclaw_api::tool::ToolExecutionCancelled>());
    assert!(!format!("{cancelled:#}").contains("llm.generate: model call failed"));
    assert_eq!(admits.load(Ordering::SeqCst), 0);
    assert_eq!(settlements.load(Ordering::SeqCst), 0);
    assert!(
        delegate_goal_ledger(&fixture.data_dir)
            .iter()
            .all(|record| { record.task_id.as_deref() != Some("child-proof-goal") })
    );
}

#[tokio::test]
async fn goal_sop_llm_generate_refuses_exhausted_goal_budget_before_dispatch() {
    use crate::sop::capability::{
        CapabilityContext, LlmGenerateCapability, ProviderLlmAdapter, SopCapability,
    };
    use zeroclaw_goal::accounting::{GOAL_OPERATION_ACCOUNTING, GoalBudgetExhausted};

    let (server, requests) = start_scripted_chat_server(&[usage_completion("unexpected")]).await;
    let fixture = delegate_cost_fixture(server.uri.clone(), 1000.0, true, 0).await;
    let (root, inner, tracker) =
        goal_scope_for_delegate_fixture_with_limit(&fixture, Some(1)).await;
    tracker
        .record_scoped_usage_batch_with_owned_task_and_provider_attribution(
            vec![(
                crate::cost::types::TokenUsage::new("seed", 1, 0, 0, 0.0, 0.0, 0.0),
                "ollama.default".into(),
            )],
            Some("caller"),
            Some("child-proof-goal".into()),
            None,
        )
        .unwrap();
    let ledger_path = fixture.data_dir.join("state/costs.jsonl");
    let ledger_before = std::fs::read(&ledger_path).unwrap();
    let admits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let settlements = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let accountant: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
        Arc::new(AdmissionCountingDelegateAccounting {
            inner,
            admits: Arc::clone(&admits),
            settlements: Arc::clone(&settlements),
        });
    let provider =
        zeroclaw_providers::create_model_provider_from_ref(&fixture.config, "ollama.default")
            .unwrap();
    let adapter = ProviderLlmAdapter::with_route(
        Arc::from(provider),
        "ollama.default".into(),
        "delegate-cost-model".into(),
    );
    let capability = LlmGenerateCapability::new(Some(Arc::new(adapter)));
    let cost = crate::agent::cost::ToolLoopCostTrackingContext::new(
        tracker,
        Arc::new(crate::agent::cost::build_model_provider_pricing(
            &fixture.config,
        )),
    );
    let error = crate::agent::cost::TOOL_LOOP_COST_TRACKING_CONTEXT
        .scope(
            Some(cost),
            GOAL_OPERATION_ACCOUNTING.scope(
                Some(accountant),
                root.scope(async {
                    capability.execute(
                        CapabilityContext {
                            run_id: "test-run".into(),
                            sop_name: "test-sop".into(),
                            step_number: 1,
                            sop_location: None,
                        },
                        json!({"instruction": "summarize"}),
                    )
                }),
            ),
        )
        .await
        .expect_err("exhausted Goal budget must stop the capability");
    assert!(error.is::<zeroclaw_api::tool::GoalChildOperationError>());
    assert!(error.is::<GoalBudgetExhausted>());
    assert!(!format!("{error:#}").contains("llm.generate: model call failed"));
    let goal = root
        .control_plane()
        .goal_store()
        .unwrap()
        .get_goal_task("child-proof-goal")
        .await
        .unwrap()
        .unwrap();
    // The execution owner pauses the Goal after checkpointing.
    assert!(goal.pause_reason.is_none());
    assert!(goal.pending_call_id.is_none());
    assert_eq!(admits.load(Ordering::SeqCst), 1);
    assert_eq!(settlements.load(Ordering::SeqCst), 0);
    assert!(requests.lock().unwrap().is_empty());
    assert_eq!(std::fs::read(&ledger_path).unwrap(), ledger_before);
}

#[tokio::test]
async fn goal_sop_llm_generate_refuses_each_partial_scope_before_dispatch() {
    use crate::sop::capability::{
        CapabilityContext, LlmGenerateCapability, ProviderLlmAdapter, SopCapability,
    };
    use zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING;

    let (server, requests) = start_scripted_chat_server(&[usage_completion("unexpected")]).await;
    let fixture = delegate_cost_fixture(server.uri.clone(), 1000.0, true, 0).await;
    let (root, accountant, _tracker) = goal_scope_for_delegate_fixture(&fixture).await;
    let provider =
        zeroclaw_providers::create_model_provider_from_ref(&fixture.config, "ollama.default")
            .unwrap();
    let adapter = ProviderLlmAdapter::with_route(
        Arc::from(provider),
        "ollama.default".into(),
        "delegate-cost-model".into(),
    );
    let capability = LlmGenerateCapability::new(Some(Arc::new(adapter)));
    let execute = || {
        capability.execute(
            CapabilityContext {
                run_id: "test-run".into(),
                sop_name: "test-sop".into(),
                step_number: 1,
                sop_location: None,
            },
            json!({"instruction": "summarize"}),
        )
    };

    let no_accountant = root
        .scope(async { execute() })
        .await
        .expect_err("foreground context without accounting must be refused");
    let no_foreground = GOAL_OPERATION_ACCOUNTING
        .scope(Some(accountant), async { execute() })
        .await
        .expect_err("accounting without foreground context must be refused");
    for error in [&no_accountant, &no_foreground] {
        assert!(error.is::<zeroclaw_api::tool::GoalChildOperationError>());
        assert!(format!("{error:#}").contains("incomplete Goal foreground child scope"));
        assert!(!format!("{error:#}").contains("llm.generate: model call failed"));
    }
    assert!(requests.lock().unwrap().is_empty());
    assert!(delegate_goal_ledger(&fixture.data_dir).is_empty());
}

#[tokio::test]
async fn goal_sop_llm_generate_missing_usage_preserves_terminal_error() {
    assert_goal_sop_llm_generate_incomplete_usage(false).await;
}

#[tokio::test]
async fn goal_sop_llm_generate_malformed_usage_preserves_terminal_error() {
    assert_goal_sop_llm_generate_incomplete_usage(true).await;
}

async fn assert_goal_sop_llm_generate_incomplete_usage(malformed: bool) {
    use crate::sop::capability::{
        CapabilityContext, LlmGenerateCapability, ProviderLlmAdapter, SopCapability,
    };
    use zeroclaw_goal::accounting::{
        GOAL_OPERATION_ACCOUNTING, GoalAccountingFailure, GoalOperationAccountingFactory,
    };
    use zeroclaw_tools::model_call::{ToolModelCallGate, ToolModelCallOutcome};

    let (address_tx, address_rx) = std::sync::mpsc::sync_channel(1);
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let server_thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let mut response = usage_completion("unaccounted sop result");
            if malformed {
                response["usage"]["prompt_tokens"] = json!("invalid");
            } else {
                response.as_object_mut().unwrap().remove("usage");
            }
            let (server, requests) = start_scripted_chat_server(&[response]).await;
            address_tx.send(server.uri.clone()).unwrap();
            let _ = stop_rx.await;
            assert_eq!(requests.lock().unwrap().len(), 1);
        });
    });
    let address = address_rx.recv().unwrap();
    let fixture = delegate_cost_fixture(address.clone(), 1000.0, true, 0).await;
    let (root, _, tracker) = goal_scope_for_delegate_fixture(&fixture).await;
    let mut config = (*fixture.config).clone();
    let profile = config
        .providers
        .models
        .ensure("openai", "sop-usage")
        .unwrap();
    profile.uri = Some(address);
    profile.api_key = Some("synthetic-key".into());
    profile.model = Some("delegate-cost-model".into());
    profile.wire_api = Some(zeroclaw_config::schema::WireApi::ChatCompletions);
    profile.live_pricing = false;
    profile
        .pricing
        .insert("delegate-cost-model.input".into(), 3.0);
    profile
        .pricing
        .insert("delegate-cost-model.output".into(), 15.0);
    let pricing = Arc::new(crate::agent::cost::build_model_provider_pricing(&config));
    let factory = crate::goal_accounting::RuntimeGoalOperationAccountingFactory::new(
        root.control_plane().goal_store().unwrap(),
        Arc::clone(&tracker),
        "caller",
        Arc::new(crate::goal_accounting::ModelProviderGoalUsagePricer::new(
            Arc::clone(&pricing),
        )),
    )
    .unwrap();
    let inner = factory.for_scope(root.scope_identity().clone());
    let admits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let settlements = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let accountant: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
        Arc::new(AdmissionCountingDelegateAccounting {
            inner,
            admits: Arc::clone(&admits),
            settlements: Arc::clone(&settlements),
        });
    let provider =
        zeroclaw_providers::create_model_provider_from_ref(&config, "openai.sop-usage").unwrap();
    let adapter = ProviderLlmAdapter::with_route(
        Arc::from(provider),
        "openai.sop-usage".into(),
        "delegate-cost-model".into(),
    );
    let capability = LlmGenerateCapability::new(Some(Arc::new(adapter)));
    let cost = crate::agent::cost::ToolLoopCostTrackingContext::new(tracker, pricing);
    let error = crate::agent::cost::TOOL_LOOP_COST_TRACKING_CONTEXT
        .scope(
            Some(cost.clone()),
            GOAL_OPERATION_ACCOUNTING.scope(
                Some(Arc::clone(&accountant)),
                root.scope(async {
                    capability.execute(
                        CapabilityContext {
                            run_id: "test-run".into(),
                            sop_name: "test-sop".into(),
                            step_number: 1,
                            sop_location: None,
                        },
                        json!({"instruction": "summarize"}),
                    )
                }),
            ),
        )
        .await
        .expect_err("missing usage must stop the Goal");
    assert!(error.is::<zeroclaw_api::tool::GoalChildOperationError>());
    assert!(error.is::<GoalAccountingFailure>());
    assert!(!format!("{error:#}").contains("llm.generate: model call failed"));
    assert_eq!(admits.load(Ordering::SeqCst), 1);
    assert_eq!(settlements.load(Ordering::SeqCst), 1);
    let goal = root
        .control_plane()
        .goal_store()
        .unwrap()
        .get_goal_task("child-proof-goal")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        goal.accounting_state,
        if malformed {
            zeroclaw_goal::GoalAccountingState::Invalid
        } else {
            zeroclaw_goal::GoalAccountingState::Missing
        }
    );
    let successor_polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let polls = Arc::clone(&successor_polls);
    let successor = crate::agent::cost::TOOL_LOOP_COST_TRACKING_CONTEXT
        .scope(
            Some(cost),
            GOAL_OPERATION_ACCOUNTING.scope(
                Some(accountant),
                root.scope(crate::tools::model_call_gate::RuntimeToolModelCallGate.run(
                    "openai.sop-usage",
                    "delegate-cost-model",
                    Box::pin(async move {
                        polls.fetch_add(1, Ordering::SeqCst);
                        Ok("unexpected successor".into())
                    }),
                )),
            ),
        )
        .await;
    assert!(matches!(successor, ToolModelCallOutcome::Refused(_)));
    assert_eq!(successor_polls.load(Ordering::SeqCst), 0);
    assert_eq!(settlements.load(Ordering::SeqCst), 1);
    if malformed {
        let ledger = delegate_goal_ledger(&fixture.data_dir);
        let retained_output: u64 = ledger
            .iter()
            .filter(|record| record.task_id.as_deref() == Some("child-proof-goal"))
            .map(|record| record.usage.output_tokens)
            .sum();
        assert_eq!(
            retained_output, 200,
            "valid sibling usage must remain accounted"
        );
    }
    stop_tx.send(()).unwrap();
    server_thread.join().unwrap();
}

#[tokio::test]
async fn goal_sop_llm_generate_http_error_settles_missing_usage() {
    use crate::sop::capability::{
        CapabilityContext, LlmGenerateCapability, ProviderLlmAdapter, SopCapability,
    };
    use tokio::io::AsyncWriteExt;
    use zeroclaw_api::tool::Tool;
    use zeroclaw_goal::accounting::{
        GOAL_OPERATION_ACCOUNTING, GoalAccountingFailure, GoalOperationAccountingFactory,
    };
    use zeroclaw_tools::model_call::{ToolModelCallGate, ToolModelCallOutcome};

    // The synchronous SOP bridge needs the provider server to remain
    // runnable while the current-thread test runtime is blocked.
    let (address_tx, address_rx) = std::sync::mpsc::sync_channel(1);
    let server = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            address_tx.send(format!("http://{}", listener.local_addr().unwrap())).unwrap();
            let mut requests = Vec::new();
            let body = r#"{"error":{"message":"sop provider rejected request"}}"#;
            let response = format!("HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            for _ in 0..3 {
                let (mut socket, _) = listener.accept().await.unwrap();
                requests.push(read_http_request(&mut socket).await);
                socket.write_all(response.as_bytes()).await.unwrap();
            }
            requests
        })
    });
    let address = address_rx.recv().unwrap();
    let fixture = delegate_cost_fixture(address.clone(), 1000.0, true, 0).await;
    let (root, _, tracker) = goal_scope_for_delegate_fixture(&fixture).await;
    let mut config = (*fixture.config).clone();
    let profile = config
        .providers
        .models
        .ensure("openai", "sop-http")
        .unwrap();
    profile.uri = Some(address);
    profile.api_key = Some("synthetic-key".into());
    profile.model = Some("delegate-cost-model".into());
    profile.wire_api = Some(zeroclaw_config::schema::WireApi::ChatCompletions);
    profile.live_pricing = false;
    profile
        .pricing
        .insert("delegate-cost-model.input".into(), 3.0);
    profile
        .pricing
        .insert("delegate-cost-model.output".into(), 15.0);
    let pricing = Arc::new(crate::agent::cost::build_model_provider_pricing(&config));
    let factory = crate::goal_accounting::RuntimeGoalOperationAccountingFactory::new(
        root.control_plane().goal_store().unwrap(),
        Arc::clone(&tracker),
        "caller",
        Arc::new(crate::goal_accounting::ModelProviderGoalUsagePricer::new(
            Arc::clone(&pricing),
        )),
    )
    .unwrap();
    let admits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let settlements = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let accountant: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
        Arc::new(AdmissionCountingDelegateAccounting {
            inner: factory.for_scope(root.scope_identity().clone()),
            admits: Arc::clone(&admits),
            settlements: Arc::clone(&settlements),
        });
    let provider =
        zeroclaw_providers::create_model_provider_from_ref(&config, "openai.sop-http").unwrap();
    let adapter = ProviderLlmAdapter::with_route(
        Arc::from(provider),
        "openai.sop-http".into(),
        "delegate-cost-model".into(),
    );
    let capability = LlmGenerateCapability::new(Some(Arc::new(adapter)));
    let cost = crate::agent::cost::ToolLoopCostTrackingContext::new(tracker, pricing);
    let error = crate::agent::cost::TOOL_LOOP_COST_TRACKING_CONTEXT
        .scope(
            Some(cost.clone()),
            GOAL_OPERATION_ACCOUNTING.scope(
                Some(Arc::clone(&accountant)),
                root.scope(async {
                    capability.execute(
                        CapabilityContext {
                            run_id: "test-run".into(),
                            sop_name: "test-sop".into(),
                            step_number: 1,
                            sop_location: None,
                        },
                        json!({"instruction": "summarize"}),
                    )
                }),
            ),
        )
        .await
        .expect_err("HTTP failure must stop the Goal");
    assert!(error.is::<zeroclaw_api::tool::GoalChildOperationError>());
    assert!(error.is::<GoalAccountingFailure>());
    let chain = format!("{error:#}");
    assert!(chain.contains("sop provider rejected request"), "{chain}");
    assert!(!chain.contains("llm.generate: model call failed"));
    assert_eq!(admits.load(Ordering::SeqCst), 1);
    assert_eq!(settlements.load(Ordering::SeqCst), 1);
    let goal = root
        .control_plane()
        .goal_store()
        .unwrap()
        .get_goal_task("child-proof-goal")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        goal.accounting_state,
        zeroclaw_goal::GoalAccountingState::Missing
    );
    let successor_polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let polls = Arc::clone(&successor_polls);
    let successor = crate::agent::cost::TOOL_LOOP_COST_TRACKING_CONTEXT
        .scope(
            Some(cost),
            GOAL_OPERATION_ACCOUNTING.scope(
                Some(accountant),
                root.scope(crate::tools::model_call_gate::RuntimeToolModelCallGate.run(
                    "openai.sop-http",
                    "delegate-cost-model",
                    Box::pin(async move {
                        polls.fetch_add(1, Ordering::SeqCst);
                        Ok("unexpected successor".into())
                    }),
                )),
            ),
        )
        .await;
    assert!(matches!(successor, ToolModelCallOutcome::Refused(_)));
    assert_eq!(successor_polls.load(Ordering::SeqCst), 0);
    assert_eq!(settlements.load(Ordering::SeqCst), 1);
    let ledger_before = delegate_goal_ledger(&fixture.data_dir).len();
    let ordinary = capability
        .execute(
            CapabilityContext {
                run_id: "ordinary-run".into(),
                sop_name: "test-sop".into(),
                step_number: 1,
                sop_location: None,
            },
            json!({"instruction": "summarize"}),
        )
        .unwrap();
    assert!(!ordinary.success);
    let ordinary_error = ordinary
        .error
        .as_deref()
        .expect("ordinary failure must be represented as a step error");
    assert!(
        ordinary_error.starts_with("llm.generate: model call failed:"),
        "{ordinary_error}"
    );
    assert!(
        ordinary_error.contains("sop provider rejected request"),
        "{ordinary_error}"
    );
    assert_eq!(
        admits.load(Ordering::SeqCst),
        2,
        "only the rejected successor may re-enter Goal admission"
    );
    assert_eq!(settlements.load(Ordering::SeqCst), 1);
    let options =
        zeroclaw_providers::provider_runtime_options_for_alias(&config, "openai", "sop-http");
    let tool = zeroclaw_tools::llm_task::LlmTaskTool::new(
        Arc::new(SecurityPolicy::for_agent(&config, "caller").unwrap()),
        Arc::new(config),
        "openai".into(),
        "sop-http".into(),
        "delegate-cost-model".into(),
        None,
        Some("synthetic-key".into()),
        options,
    )
    .with_model_call_gate(Arc::new(
        crate::tools::model_call_gate::RuntimeToolModelCallGate,
    ));
    let ordinary_tool = tool.execute(json!({"prompt": "summarize"})).await.unwrap();
    assert!(!ordinary_tool.success);
    let ordinary_tool_error = ordinary_tool
        .error
        .as_deref()
        .expect("ordinary tool failure must be represented");
    assert!(
        ordinary_tool_error.starts_with("LLM call failed:"),
        "{ordinary_tool_error}"
    );
    assert!(
        ordinary_tool_error.contains("sop provider rejected request"),
        "{ordinary_tool_error}"
    );
    assert_eq!(settlements.load(Ordering::SeqCst), 1);
    assert_eq!(delegate_goal_ledger(&fixture.data_dir).len(), ledger_before);
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(
        requests
            .iter()
            .all(|request| String::from_utf8_lossy(request).contains("/chat/completions"))
    );
}

#[tokio::test]
async fn goal_sop_llm_generate_local_timeout_settles_without_cancelling_goal() {
    use crate::sop::capability::{
        CapabilityContext, LlmGenerateCapability, ProviderLlmAdapter, SopCapability,
    };
    use zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING;

    let (address_tx, address_rx) = std::sync::mpsc::sync_channel(1);
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let server_thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let release = Arc::new(tokio::sync::Notify::new());
            let (server, requests) = start_scripted_chat_server_observed(
                &[usage_completion("held response")],
                Some(release),
                None,
            )
            .await;
            address_tx.send(server.uri.clone()).unwrap();
            let _ = stop_rx.await;
            assert_eq!(requests.lock().unwrap().len(), 1);
        });
    });
    let address = address_rx.recv().unwrap();
    let fixture = delegate_cost_fixture(address, 1000.0, true, 0).await;
    let (root, inner, tracker) = goal_scope_for_delegate_fixture(&fixture).await;
    let admits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let settlements = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let accountant: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
        Arc::new(AdmissionCountingDelegateAccounting {
            inner,
            admits: Arc::clone(&admits),
            settlements: Arc::clone(&settlements),
        });
    let provider =
        zeroclaw_providers::create_model_provider_from_ref(&fixture.config, "ollama.default")
            .unwrap();
    let adapter = ProviderLlmAdapter::with_route(
        Arc::from(provider),
        "ollama.default".into(),
        "delegate-cost-model".into(),
    )
    .with_test_timeout(Duration::from_secs(2));
    let capability = LlmGenerateCapability::new(Some(Arc::new(adapter)));
    let cost = crate::agent::cost::ToolLoopCostTrackingContext::new(
        tracker,
        Arc::new(crate::agent::cost::build_model_provider_pricing(
            &fixture.config,
        )),
    );
    let error = crate::agent::cost::TOOL_LOOP_COST_TRACKING_CONTEXT
        .scope(
            Some(cost),
            GOAL_OPERATION_ACCOUNTING.scope(
                Some(accountant),
                root.scope(async {
                    capability.execute(
                        CapabilityContext {
                            run_id: "test-run".into(),
                            sop_name: "test-sop".into(),
                            step_number: 1,
                            sop_location: None,
                        },
                        json!({"instruction": "summarize"}),
                    )
                }),
            ),
        )
        .await
        .expect_err("local timeout must stop the Goal call");
    assert!(error.is::<zeroclaw_api::tool::GoalChildOperationError>());
    assert!(error.is::<zeroclaw_api::tool::ToolExecutionCancelled>());
    assert!(format!("{error:#}").contains("Goal model call deadline elapsed"));
    assert!(!root.token().is_cancelled());
    assert_eq!(admits.load(Ordering::SeqCst), 1);
    assert_eq!(settlements.load(Ordering::SeqCst), 1);
    let goal = root
        .control_plane()
        .goal_store()
        .unwrap()
        .get_goal_task("child-proof-goal")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        goal.accounting_state,
        zeroclaw_goal::GoalAccountingState::OutcomeUnknown
    );
    assert!(
        delegate_goal_ledger(&fixture.data_dir)
            .iter()
            .all(|record| record.task_id.as_deref() != Some("child-proof-goal"))
    );
    stop_tx.send(()).unwrap();
    server_thread.join().unwrap();
}

#[tokio::test]
async fn goal_sop_llm_generate_cancellation_settles_after_request_is_admitted() {
    assert_goal_sop_llm_generate_interruption_after_dispatch(false, false).await;
}

#[tokio::test]
async fn goal_sop_llm_generate_goal_deadline_settles_after_request_is_admitted() {
    assert_goal_sop_llm_generate_interruption_after_dispatch(true, false).await;
}

#[tokio::test]
async fn goal_non_agentic_delegate_cancellation_matches_sop_after_dispatch() {
    assert_goal_sop_llm_generate_interruption_after_dispatch(false, true).await;
}

#[tokio::test]
async fn goal_non_agentic_delegate_deadline_matches_sop_after_dispatch() {
    assert_goal_sop_llm_generate_interruption_after_dispatch(true, true).await;
}

async fn assert_goal_sop_llm_generate_interruption_after_dispatch(
    by_deadline: bool,
    delegate: bool,
) {
    use crate::sop::capability::{
        CapabilityContext, LlmGenerateCapability, ProviderLlmAdapter, SopCapability,
    };
    use zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING;

    let (address_tx, address_rx) = std::sync::mpsc::sync_channel(1);
    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<CancellationToken>();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let server_thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let received = Arc::new(tokio::sync::Notify::new());
            let (server, requests) = start_scripted_chat_server_observed(
                &[usage_completion("held response")],
                Some(Arc::new(tokio::sync::Notify::new())),
                Some(Arc::clone(&received)),
            )
            .await;
            address_tx.send(server.uri.clone()).unwrap();
            let cancel = cancel_rx.await.unwrap();
            let signal = zeroclaw_spawn::spawn!(async move {
                received.notified().await;
                if !by_deadline {
                    cancel.cancel();
                }
            });
            let _ = stop_rx.await;
            if !signal.is_finished() {
                signal.abort();
            }
            let _ = signal.await;
            assert_eq!(requests.lock().unwrap().len(), 1);
        });
    });
    let address = address_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    let fixture = delegate_cost_fixture(address, 1000.0, true, 0).await;
    let (root, inner, tracker) = goal_scope_for_delegate_fixture(&fixture).await;
    let root = if by_deadline {
        root.with_deadline(Some(Instant::now() + Duration::from_secs(5)))
    } else {
        root
    };
    cancel_tx.send(root.token().clone()).unwrap();
    let admits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let settlements = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let accountant: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
        Arc::new(AdmissionCountingDelegateAccounting {
            inner,
            admits: Arc::clone(&admits),
            settlements: Arc::clone(&settlements),
        });
    let provider =
        zeroclaw_providers::create_model_provider_from_ref(&fixture.config, "ollama.default")
            .unwrap();
    let adapter = ProviderLlmAdapter::with_route(
        Arc::from(provider),
        "ollama.default".into(),
        "delegate-cost-model".into(),
    );
    let capability = LlmGenerateCapability::new(Some(Arc::new(adapter)));
    let delegate_tool = if delegate {
        let mut config = (*fixture.config).clone();
        config
            .runtime_profiles
            .get_mut("delegate_cost_runtime")
            .unwrap()
            .agentic = false;
        let config = Arc::new(config);
        let security = Arc::new(SecurityPolicy::for_agent(&config, "caller").unwrap());
        let mut tool = DelegateTool::new(config.agents.clone(), None, security)
            .with_root_config(Arc::clone(&config))
            .with_caller_alias("caller")
            .with_workspace_dir(fixture._tmp.path().join("workspace"))
            .with_runtime(Arc::new(DelegateTestRuntime))
            .with_risk_profiles(config.risk_profiles.clone())
            .with_runtime_profiles(config.runtime_profiles.clone());
        attach_goal_fixture_tracker(&mut tool, Arc::clone(&tracker));
        Some(tool)
    } else {
        None
    };
    let cost = crate::agent::cost::ToolLoopCostTrackingContext::new(
        tracker,
        Arc::new(crate::agent::cost::build_model_provider_pricing(
            &fixture.config,
        )),
    );
    let error = crate::agent::cost::TOOL_LOOP_COST_TRACKING_CONTEXT
        .scope(
            Some(cost),
            GOAL_OPERATION_ACCOUNTING.scope(
                Some(accountant),
                root.scope(async {
                    if let Some(tool) = delegate_tool {
                        tool.execute(json!({"agent": "target", "prompt": "summarize"}))
                            .await
                            .map(|_| ())
                    } else {
                        capability
                            .execute(
                                CapabilityContext {
                                    run_id: "test-run".into(),
                                    sop_name: "test-sop".into(),
                                    step_number: 1,
                                    sop_location: None,
                                },
                                json!({"instruction": "summarize"}),
                            )
                            .map(|_| ())
                    }
                }),
            ),
        )
        .await
        .expect_err("Goal cancellation must stop the admitted call");
    assert!(error.is::<zeroclaw_api::tool::GoalChildOperationError>());
    assert!(error.is::<zeroclaw_api::tool::ToolExecutionCancelled>());
    assert_eq!(root.token().is_cancelled(), !by_deadline);
    if by_deadline {
        assert_eq!(
            error
                .downcast_ref::<zeroclaw_api::turn_stop::TurnStop>()
                .unwrap()
                .code,
            zeroclaw_api::turn_stop::TurnStopCode::TurnTimeout
        );
        if !delegate {
            assert!(format!("{error:#}").contains("Goal model call deadline elapsed"));
        }
    }
    assert_eq!(admits.load(Ordering::SeqCst), 1);
    assert_eq!(settlements.load(Ordering::SeqCst), 1);
    let goal = root
        .control_plane()
        .goal_store()
        .unwrap()
        .get_goal_task("child-proof-goal")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        goal.accounting_state,
        zeroclaw_goal::GoalAccountingState::OutcomeUnknown
    );
    assert!(
        delegate_goal_ledger(&fixture.data_dir)
            .iter()
            .all(|record| record.task_id.as_deref() != Some("child-proof-goal"))
    );
    stop_tx.send(()).unwrap();
    server_thread.join().unwrap();
}

#[tokio::test]
async fn goal_sop_checkpoint_resume_accounts_inline_llm_generate() {
    use crate::sop::capability::{
        LlmGenerateCapability, ProviderLlmAdapter, SopCapabilityRegistry,
    };
    use crate::sop::types::{
        Sop, SopEvent, SopExecutionMode, SopPriority, SopRunAction, SopRunStatus, SopStep,
        SopStepKind, SopTrigger, SopTriggerSource,
    };
    use zeroclaw_api::tool::Tool;
    use zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING;

    for mode in ["inline", "broker", "approve-tool", "advance-tool"] {
        for refuse in [false, true] {
            if refuse && matches!(mode, "approve-tool" | "advance-tool") {
                continue;
            }
            let (address_tx, address_rx) = std::sync::mpsc::sync_channel(1);
            let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
            let server_thread = std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(async move {
                    let mut response = usage_completion("inline sop result");
                    response["usage"] = json!({"prompt_tokens": 8, "completion_tokens": 3});
                    let (server, requests) = start_scripted_chat_server(&[response]).await;
                    address_tx.send(server.uri.clone()).unwrap();
                    let _ = stop_rx.await;
                    assert_eq!(requests.lock().unwrap().len(), usize::from(!refuse));
                });
            });
            let address = address_rx.recv().unwrap();
            let fixture =
                delegate_cost_fixture(address, if refuse { 1.0 } else { 1000.0 }, true, 0).await;
            let (root, inner, tracker) = goal_scope_for_delegate_fixture(&fixture).await;
            if refuse {
                tracker
                    .record_usage(crate::cost::types::TokenUsage::new(
                        "seed", 1_000_000, 0, 0, 2.0, 0.0, 0.0,
                    ))
                    .unwrap();
            }
            let admits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let settlements = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let accountant: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
                Arc::new(AdmissionCountingDelegateAccounting {
                    inner,
                    admits: Arc::clone(&admits),
                    settlements: Arc::clone(&settlements),
                });
            let provider = zeroclaw_providers::create_model_provider_from_ref(
                &fixture.config,
                "ollama.default",
            )
            .unwrap();
            let adapter = ProviderLlmAdapter::with_route(
                Arc::from(provider),
                "ollama.default".into(),
                "delegate-cost-model".into(),
            );
            let mut registry = SopCapabilityRegistry::with_builtins();
            registry.register(LlmGenerateCapability::new(Some(Arc::new(adapter))));
            let sop = Sop {
                name: "goal-inline-accounting".into(),
                description: "inline checkpoint".into(),
                version: "1.0.0".into(),
                priority: SopPriority::Normal,
                execution_mode: SopExecutionMode::Deterministic,
                triggers: vec![SopTrigger::Manual],
                steps: vec![
                    SopStep {
                        number: 1,
                        title: "checkpoint".into(),
                        kind: if mode == "advance-tool" {
                            SopStepKind::Execute
                        } else {
                            SopStepKind::Checkpoint
                        },
                        ..SopStep::default()
                    },
                    SopStep {
                        number: 2,
                        title: "model".into(),
                        kind: SopStepKind::Capability,
                        capability: Some("llm.generate".into()),
                        capability_input: Some(json!({"instruction": "summarize"})),
                        ..SopStep::default()
                    },
                ],
                cooldown_secs: 0,
                max_concurrent: 1,
                location: None,
                deterministic: true,
                admission_policy: Default::default(),
                max_pending_approvals: 0,
                agent: None,
                decision: None,
            };
            let mut engine = crate::sop::SopEngine::new(Default::default())
                .with_capabilities(Arc::new(registry));
            engine.set_sops_for_test(vec![sop]);
            let first = engine
                .start_run(
                    "goal-inline-accounting",
                    SopEvent {
                        source: SopTriggerSource::Manual,
                        topic: None,
                        payload: None,
                        timestamp: "2026-07-16T00:00:00Z".into(),
                    },
                )
                .unwrap();
            let run_id = match first {
                SopRunAction::CheckpointWait { run_id, .. } => run_id,
                SopRunAction::DeterministicStep { run_id, .. } if mode == "advance-tool" => run_id,
                other => panic!("expected checkpoint, got {other:?}"),
            };
            let engine = Arc::new(std::sync::Mutex::new(engine));
            let turn_usage = Arc::new(parking_lot::Mutex::new(
                crate::agent::cost::TurnUsage::default(),
            ));
            let cost = crate::agent::cost::ToolLoopCostTrackingContext::new(
                tracker,
                Arc::new(crate::agent::cost::build_model_provider_pricing(
                    &fixture.config,
                )),
            );
            let outcome = crate::agent::cost::TOOL_LOOP_COST_TRACKING_CONTEXT.scope(Some(cost),
            crate::agent::cost::TOOL_LOOP_TURN_USAGE.scope(Some(Arc::clone(&turn_usage)),
                GOAL_OPERATION_ACCOUNTING.scope(Some(accountant), root.scope(async {
                    match mode {
                        "inline" => { engine.lock().unwrap().approve_step(&run_id)?; }
                        "broker" => { engine.lock().unwrap().resolve_via_broker_inline(&run_id,
                            crate::sop::approval::ApprovalDecision::Approve,
                            crate::sop::approval::ApprovalPrincipal::cli(None))?; }
                        _ => {
                            let queue = crate::sop::executor::new_live_action_queue();
                            let output = crate::sop::executor::scope_live_action_queue(Arc::clone(&queue), async {
                                if mode == "approve-tool" {
                                    crate::tools::SopApproveTool::new(Arc::clone(&engine))
                                        .execute(json!({"run_id": &run_id})).await
                                } else {
                                    crate::tools::SopAdvanceTool::new(Arc::clone(&engine))
                                        .execute(json!({"run_id": &run_id, "status": "completed", "output": "first step done"})).await
                                }
                            }).await?;
                            assert!(output.success, "deferred tool must succeed: {output:?}");
                            assert_eq!(admits.load(Ordering::SeqCst), 0, "deferred tool must not call the model inline");
                            let mut actions = crate::sop::executor::drain_live_actions(&queue);
                            assert_eq!(actions.len(), 1);
                            let queued = actions.pop().unwrap();
                            engine.lock().unwrap().drive_headless_deterministic(&run_id, queued.action)?;
                        }
                    }
                    Ok::<(), anyhow::Error>(())
                }))),
        ).await;
            if refuse {
                let error = match outcome {
                    Err(error) => error,
                    Ok(()) => panic!("inline Goal budget refusal must propagate: mode={mode}"),
                };
                assert!(error.is::<zeroclaw_api::tool::GoalChildOperationError>());
                assert!(error.is::<zeroclaw_goal::accounting::GoalOrdinarySpendRefusal>());
                assert_eq!(admits.load(Ordering::SeqCst), 0);
                assert_eq!(settlements.load(Ordering::SeqCst), 0);
                let engine = engine.lock().unwrap();
                assert_eq!(
                    engine.get_run(&run_id).unwrap().status,
                    SopRunStatus::Failed
                );
                assert_eq!(
                    engine
                        .run_events(&run_id)
                        .unwrap()
                        .iter()
                        .filter(|event| event.kind == "run_goal_operation_stopped")
                        .count(),
                    1
                );
                drop(engine);
                stop_tx.send(()).unwrap();
                server_thread.join().unwrap();
                continue;
            }
            outcome.unwrap();
            let engine = engine.lock().unwrap();
            let run = engine.get_run(&run_id).unwrap();
            assert_eq!(run.status, SopRunStatus::Completed);
            assert!(
                run.step_results
                    .iter()
                    .any(|step| step.step_number == 2 && step.output.contains("inline sop result"))
            );
            assert_eq!(admits.load(Ordering::SeqCst), 1);
            assert_eq!(settlements.load(Ordering::SeqCst), 1);
            let ledger = delegate_goal_ledger(&fixture.data_dir);
            assert_eq!(ledger.len(), 1);
            assert_eq!(ledger[0].task_id.as_deref(), Some("child-proof-goal"));
            assert_eq!(
                (ledger[0].usage.input_tokens, ledger[0].usage.output_tokens),
                (8, 3)
            );
            let usage = turn_usage.lock();
            assert_eq!((usage.input_tokens, usage.output_tokens), (8, 3));
            stop_tx.send(()).unwrap();
            server_thread.join().unwrap();
        }
    }
}

#[tokio::test]
async fn goal_sop_llm_generate_bridges_and_settles_on_current_thread() {
    use crate::sop::capability::{
        CapabilityContext, LlmGenerateCapability, ProviderLlmAdapter, SopCapability,
    };
    use zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING;

    let (address_tx, address_rx) = std::sync::mpsc::sync_channel(1);
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let server_thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let (server, requests) = start_scripted_chat_server(&[
                usage_completion("sop result"),
                usage_completion("sop result"),
            ])
            .await;
            address_tx.send(server.uri.clone()).unwrap();
            let _ = stop_rx.await;
            assert_eq!(requests.lock().unwrap().len(), 2);
        });
    });
    let address = address_rx.recv().unwrap();
    let fixture = delegate_cost_fixture(address, 1000.0, true, 0).await;
    let (root, inner, tracker) = goal_scope_for_delegate_fixture(&fixture).await;
    let admits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let settlements = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let accountant: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
        Arc::new(AdmissionCountingDelegateAccounting {
            inner,
            admits: Arc::clone(&admits),
            settlements: Arc::clone(&settlements),
        });
    let provider =
        zeroclaw_providers::create_model_provider_from_ref(&fixture.config, "ollama.default")
            .unwrap();
    let adapter = ProviderLlmAdapter::with_route(
        Arc::from(provider),
        "ollama.default".into(),
        "delegate-cost-model".into(),
    );
    let capability = LlmGenerateCapability::new(Some(Arc::new(adapter)));
    let cost_context = crate::agent::cost::ToolLoopCostTrackingContext::new(
        Arc::clone(&tracker),
        Arc::new(crate::agent::cost::build_model_provider_pricing(
            &fixture.config,
        )),
    );
    crate::agent::cost::TOOL_LOOP_COST_TRACKING_CONTEXT
        .scope(
            Some(cost_context),
            GOAL_OPERATION_ACCOUNTING.scope(
                Some(accountant),
                root.scope(async {
                    let result = capability
                        .execute(
                            CapabilityContext {
                                run_id: "test-run".into(),
                                sop_name: "test-sop".into(),
                                step_number: 1,
                                sop_location: None,
                            },
                            json!({"instruction": "summarize"}),
                        )
                        .unwrap();
                    assert!(result.success, "{:?}", result.error);
                    assert_eq!(result.output["text"], "sop result");
                }),
            ),
        )
        .await;
    assert_eq!(admits.load(Ordering::SeqCst), 1);
    assert_eq!(settlements.load(Ordering::SeqCst), 1);
    let ledger = delegate_goal_ledger(&fixture.data_dir);
    assert_eq!(ledger.len(), 1);
    assert_eq!(ledger[0].task_id.as_deref(), Some("child-proof-goal"));
    assert_eq!(
        tracker
            .get_strict_usage_totals_for_task_with_pricing("child-proof-goal")
            .unwrap()
            .0,
        1200
    );
    let ordinary = capability
        .execute(
            CapabilityContext {
                run_id: "ordinary-run".into(),
                sop_name: "test-sop".into(),
                step_number: 1,
                sop_location: None,
            },
            json!({"instruction": "summarize"}),
        )
        .unwrap();
    assert!(
        ordinary.success,
        "ordinary SOP call must succeed: {:?}",
        ordinary.error
    );
    assert_eq!(ordinary.output["text"], "sop result");
    assert_eq!(admits.load(Ordering::SeqCst), 1);
    assert_eq!(settlements.load(Ordering::SeqCst), 1);
    assert_eq!(delegate_goal_ledger(&fixture.data_dir).len(), ledger.len());
    stop_tx.send(()).unwrap();
    server_thread.join().unwrap();
}

#[tokio::test]
async fn goal_sop_llm_generate_accounts_reliable_fallback_attempts_once() {
    use crate::sop::capability::{
        CapabilityContext, LlmGenerateCapability, ProviderLlmAdapter, SopCapability,
    };
    use zeroclaw_goal::accounting::{GOAL_OPERATION_ACCOUNTING, GoalOperationAccountingFactory};

    let (addresses_tx, addresses_rx) = std::sync::mpsc::sync_channel(1);
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let servers = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let (primary, first) = start_scripted_chat_server(&[json!({
                "choices": [{"message": {"content": ""}}],
                "usage": {"prompt_tokens": 8, "completion_tokens": 3},
            })])
            .await;
            let (backup, second) = start_scripted_chat_server(&[json!({
                "choices": [{"message": {"content": "accepted fallback"}}],
                "usage": {"prompt_tokens": 2, "completion_tokens": 1},
            })])
            .await;
            addresses_tx
                .send((primary.uri.clone(), backup.uri.clone()))
                .unwrap();
            let _ = stop_rx.await;
            assert_eq!(first.lock().unwrap().len(), 1);
            assert_eq!(second.lock().unwrap().len(), 1);
        });
    });
    let (primary, backup) = addresses_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    let (config, directory) = fallback_delegate_config(primary, backup, false);
    let mut config = (*config).clone();
    config.cost.enabled = true;
    for alias in ["primary", "backup"] {
        let profile = &mut config.providers.models.custom.get_mut(alias).unwrap().base;
        profile.pricing.insert("primary-model.input".into(), 3.0);
        profile.pricing.insert("primary-model.output".into(), 15.0);
    }
    let config = Arc::new(config);
    let fixture = DelegateCostFixture {
        data_dir: config.data_dir.clone(),
        tool: fallback_delegate_tool(
            Arc::clone(&config),
            Some(directory.path().join("workspace")),
        ),
        config,
        _tmp: directory,
    };
    let (root, _, tracker) = goal_scope_for_delegate_fixture(&fixture).await;
    let pricing = Arc::new(crate::agent::cost::build_model_provider_pricing(
        &fixture.config,
    ));
    let factory = crate::goal_accounting::RuntimeGoalOperationAccountingFactory::new(
        root.control_plane().goal_store().unwrap(),
        Arc::clone(&tracker),
        "caller",
        Arc::new(crate::goal_accounting::ModelProviderGoalUsagePricer::new(
            Arc::clone(&pricing),
        )),
    )
    .unwrap();
    let admits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let settlements = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let accountant: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
        Arc::new(AdmissionCountingDelegateAccounting {
            inner: factory.for_scope(root.scope_identity().clone()),
            admits: Arc::clone(&admits),
            settlements: Arc::clone(&settlements),
        });
    let config = Arc::clone(&fixture.config);
    let provider = tokio::task::spawn_blocking(move || {
        let options =
            zeroclaw_providers::provider_runtime_options_for_alias(&config, "custom", "primary");
        zeroclaw_providers::create_resilient_model_provider_for_alias(
            &config,
            "custom",
            "primary",
            None,
            None,
            &config.reliability,
            &options,
        )
    })
    .await
    .unwrap()
    .unwrap();
    let adapter = ProviderLlmAdapter::with_route(
        Arc::from(provider),
        "custom.primary".into(),
        "primary-model".into(),
    );
    let capability = LlmGenerateCapability::new(Some(Arc::new(adapter)));
    let cost = crate::agent::cost::ToolLoopCostTrackingContext::new(tracker, pricing);
    let result = crate::agent::cost::TOOL_LOOP_COST_TRACKING_CONTEXT
        .scope(
            Some(cost),
            GOAL_OPERATION_ACCOUNTING.scope(
                Some(accountant),
                root.scope(async {
                    capability.execute(
                        CapabilityContext {
                            run_id: "test-run".into(),
                            sop_name: "test-sop".into(),
                            step_number: 1,
                            sop_location: None,
                        },
                        json!({"instruction": "summarize"}),
                    )
                }),
            ),
        )
        .await
        .unwrap();
    assert!(result.success);
    assert!(
        result.output["text"]
            .as_str()
            .unwrap()
            .contains("accepted fallback")
    );
    assert_eq!(admits.load(Ordering::SeqCst), 1);
    assert_eq!(settlements.load(Ordering::SeqCst), 1);
    let rows = delegate_goal_ledger(&fixture.data_dir);
    assert_eq!(
        rows.iter()
            .map(|row| row.provider_ref.as_deref().unwrap())
            .collect::<Vec<_>>(),
        ["custom.primary", "custom.backup"]
    );
    assert!(
        rows.iter()
            .all(|row| row.task_id.as_deref() == Some("child-proof-goal"))
    );
    assert_eq!(
        rows.iter().map(|row| row.usage.total_tokens).sum::<u64>(),
        14
    );
    let goal = root
        .control_plane()
        .goal_store()
        .unwrap()
        .get_goal_task("child-proof-goal")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        goal.accounting_state,
        zeroclaw_goal::GoalAccountingState::Complete
    );
    stop_tx.send(()).unwrap();
    servers.join().unwrap();
}
