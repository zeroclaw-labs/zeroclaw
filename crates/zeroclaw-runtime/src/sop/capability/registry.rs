use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use serde_json::Value;

use super::builtins;
use super::types::{CapabilityContext, CapabilityResult, SopCapability};
use crate::sop::schema;
use crate::sop::types::{Sop, SopStep, SopStepKind};

#[derive(Clone, Default)]
pub struct SopCapabilityRegistry {
    capabilities: BTreeMap<String, Arc<dyn SopCapability>>,
}

impl SopCapabilityRegistry {
    pub fn with_builtins() -> Self {
        let mut registry = Self::default();
        builtins::register(&mut registry);
        registry
    }

    pub fn register<C>(&mut self, capability: C)
    where
        C: SopCapability + 'static,
    {
        self.capabilities
            .insert(capability.id().to_string(), Arc::new(capability));
    }

    pub fn contains(&self, id: &str) -> bool {
        self.capabilities.contains_key(id)
    }

    pub fn ids(&self) -> Vec<&str> {
        self.capabilities.keys().map(String::as_str).collect()
    }

    pub fn validate_sop(&self, sop: &Sop) -> Result<()> {
        for step in &sop.steps {
            if step.kind != SopStepKind::Capability {
                continue;
            }
            let id = step.capability_id().with_context(|| {
                format!(
                    "SOP '{}' step {} is kind=capability but has no capability id",
                    sop.name, step.number
                )
            })?;
            let capability = self.capabilities.get(id).with_context(|| {
                format!(
                    "SOP '{}' step {} references unknown capability '{}'",
                    sop.name, step.number, id
                )
            })?;
            if capability.requires_authored_input() {
                let authored = authored_capability_input(capability.as_ref(), step)?;
                if let Some(schema) = capability.describe().input_schema.as_ref() {
                    schema::validate_value(schema, &authored).with_context(|| {
                        format!(
                            "SOP '{}' step {} capability '{id}' authored input is invalid",
                            sop.name, step.number
                        )
                    })?;
                }
            }
        }
        Ok(())
    }

    pub fn execute_step(
        &self,
        ctx: CapabilityContext,
        step: &SopStep,
        piped_input: Value,
    ) -> Result<CapabilityResult> {
        self.execute_step_admitted(ctx, step, piped_input, || Ok(()))
    }

    /// Like [`Self::execute_step`], with `on_admitted` run once the step is
    /// admitted and immediately before the capability does anything: after the
    /// input is validated and after the emergency stop has been asked, with no
    /// other check in between. A caller that must record an attempt (the
    /// public-send ledger of `forge.comment`) records it there, so a step the
    /// input check or the stop refuses leaves no record of an attempt, and a
    /// step that was admitted always does. An error from `on_admitted` stops
    /// the step before the capability runs.
    pub fn execute_step_admitted(
        &self,
        ctx: CapabilityContext,
        step: &SopStep,
        piped_input: Value,
        on_admitted: impl FnOnce() -> Result<()>,
    ) -> Result<CapabilityResult> {
        let id = step
            .capability_id()
            .context("capability step missing capability id")?;
        let capability = self
            .capabilities
            .get(id)
            .with_context(|| format!("unknown SOP capability '{id}'"))?;
        let info = capability.describe();
        let input = if capability.requires_authored_input() {
            let mut authored = authored_capability_input(capability.as_ref(), step)?;
            // The authored object is the trusted configuration plane. The piped
            // value is always data, even when the author included an `input` key.
            authored
                .as_object_mut()
                .expect("authored capability input was validated as an object")
                .insert("input".to_string(), piped_input);
            authored
        } else {
            step.capability_call_input(piped_input)
        };

        if let Some(schema) = info.input_schema.as_ref() {
            schema::validate_value(schema, &input)
                .with_context(|| format!("capability '{id}' input schema validation failed"))?;
        }

        zeroclaw_api::dispatch_gate::check_work(&format!("SOP capability '{id}'"))?;
        on_admitted()?;
        let result = capability.execute(ctx, input)?;
        if result.success
            && let Some(schema) = info.output_schema.as_ref()
        {
            schema::validate_value(schema, &result.output)
                .with_context(|| format!("capability '{id}' output schema validation failed"))?;
        }
        Ok(result)
    }
}

fn authored_capability_input(capability: &dyn SopCapability, step: &SopStep) -> Result<Value> {
    let configured = step.capability_input.clone().with_context(|| {
        format!(
            "capability '{}' requires authored `with` configuration",
            capability.id()
        )
    })?;
    if !configured.is_object() {
        bail!(
            "capability '{}' requires authored `with` configuration to be an object",
            capability.id()
        );
    }
    Ok(configured)
}

impl std::fmt::Debug for SopCapabilityRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SopCapabilityRegistry")
            .field("capabilities", &self.ids())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sop::capability::types::CapabilityInfo;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Counting(Arc<AtomicUsize>);

    impl SopCapability for Counting {
        fn id(&self) -> &'static str {
            "test.count"
        }

        fn describe(&self) -> CapabilityInfo {
            CapabilityInfo {
                id: "test.count",
                description: "counts executions",
                deterministic: true,
                idempotent: true,
                reversible: true,
                supports_retry: true,
                required_permissions: Vec::new(),
                input_schema: None,
                output_schema: None,
            }
        }

        fn execute(&self, _ctx: CapabilityContext, _input: Value) -> Result<CapabilityResult> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(CapabilityResult::success(serde_json::json!({})))
        }
    }

    fn step() -> SopStep {
        SopStep {
            number: 1,
            title: "count".into(),
            kind: SopStepKind::Capability,
            capability: Some("test.count".into()),
            ..SopStep::default()
        }
    }

    fn ctx() -> CapabilityContext {
        CapabilityContext {
            run_id: "run".to_string(),
            sop_name: "sop".to_string(),
            step_number: 1,
            sop_location: None,
        }
    }

    /// An error from the admission callback stops the step before the
    /// capability does anything; a callback that succeeds runs it exactly once.
    #[test]
    fn a_refused_admission_callback_stops_the_capability_before_it_runs() {
        let runs = Arc::new(AtomicUsize::new(0));
        let mut registry = SopCapabilityRegistry::default();
        registry.register(Counting(Arc::clone(&runs)));

        let refused = registry.execute_step_admitted(ctx(), &step(), Value::Null, || {
            Err(anyhow::Error::msg("the attempt could not be recorded"))
        });
        assert!(refused.is_err());
        assert_eq!(
            runs.load(Ordering::SeqCst),
            0,
            "the capability must not run"
        );

        let called = AtomicUsize::new(0);
        let admitted = registry.execute_step_admitted(ctx(), &step(), Value::Null, || {
            called.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        assert!(admitted.is_ok());
        assert_eq!(called.load(Ordering::SeqCst), 1);
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }
}
