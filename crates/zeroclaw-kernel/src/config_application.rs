//! Authority-lifetime acknowledgements for published configuration changes.

use std::collections::BTreeMap;

use zeroclaw_config::live::ConfigRevision;

const MAX_APPLICATION_RECORDS: usize = 512;

// The report types are wire contract: they ride on the `config/*` results
// and `config/status`, so they are defined in `zeroclaw-rpc-proto`. The
// ledger that produces them stays here.
pub use zeroclaw_rpc_proto::types::{
    ConfigApplicationOutcome, ConfigApplicationReason, ConfigApplicationRecord,
    ConfigApplicationStatus, ConfigApplicationTarget, PublishedConfigRevision,
};

struct ApplicationResult {
    revision: ConfigRevision,
    outcome: ConfigApplicationOutcome,
    reason: Option<ConfigApplicationReason>,
}

#[derive(Default)]
pub(crate) struct ConfigApplicationLedger {
    records: BTreeMap<(Vec<String>, ConfigApplicationTarget), ApplicationResult>,
    truncated: bool,
}

impl ConfigApplicationLedger {
    pub(crate) fn published(
        &mut self,
        revision: ConfigRevision,
        changed_paths: Option<&[Vec<String>]>,
        attempts: &[(ConfigApplicationTarget, Vec<Vec<String>>)],
    ) {
        let unknown = vec![Vec::new()];
        let paths = changed_paths.unwrap_or(&unknown);
        // A changed subtree invalidates earlier acknowledgements in it,
        // including removed aliases. Unrelated paths keep their real revision.
        self.records.retain(|(path, _), _| {
            // A newly materialized channel family or alias can itself be
            // the acknowledged path. Subsequent child edits supersede that
            // whole-subtree claim too, including pending acknowledgements.
            let channel_subtree = matches!(path.as_slice(),
                [root, family] | [root, family, _]
                    if root == "channels" && matches!(family.as_str(), "telegram" | "slack")
            );
            !paths.iter().any(|changed| {
                path.starts_with(changed) || (channel_subtree && changed.starts_with(path))
            })
        });
        for path in paths {
            self.records.insert(
                (path.clone(), ConfigApplicationTarget::Daemon),
                ApplicationResult {
                    revision,
                    outcome: ConfigApplicationOutcome::QueuedForReload,
                    reason: Some(if changed_paths.is_some() {
                        ConfigApplicationReason::DaemonReloadRequired
                    } else {
                        ConfigApplicationReason::ChangeScopeUnavailable
                    }),
                },
            );
        }
        if changed_paths.is_some() {
            for (target, requested) in attempts {
                for path in requested {
                    if paths.contains(path) {
                        self.records.insert(
                            (path.clone(), target.clone()),
                            ApplicationResult {
                                revision,
                                outcome: ConfigApplicationOutcome::Pending,
                                reason: Some(ConfigApplicationReason::AwaitingAcknowledgement),
                            },
                        );
                    }
                }
            }
        }
        while self.records.len() > MAX_APPLICATION_RECORDS {
            let oldest = self
                .records
                .iter()
                .min_by_key(|(_, result)| result.revision.sequence())
                .map(|(key, _)| key.clone());
            if let Some(key) = oldest {
                self.records.remove(&key);
                self.truncated = true;
            }
        }
    }

    pub(crate) fn complete(
        &mut self,
        revision: ConfigRevision,
        target: &ConfigApplicationTarget,
        paths: &[Vec<String>],
        applied: bool,
    ) {
        for path in paths {
            let Some(result) = self.records.get_mut(&(path.clone(), target.clone())) else {
                continue;
            };
            if result.revision != revision || result.outcome != ConfigApplicationOutcome::Pending {
                continue;
            }
            result.outcome = if applied {
                ConfigApplicationOutcome::AppliedLive
            } else {
                ConfigApplicationOutcome::Rejected
            };
            result.reason = (!applied).then_some(ConfigApplicationReason::TargetRetired);
        }
    }

    /// A session took an explicit binding before adopting the inherited one.
    /// This is neither an application nor a refusal by a retired session.
    pub(crate) fn withdraw_pending(
        &mut self,
        revision: ConfigRevision,
        target: &ConfigApplicationTarget,
        paths: &[Vec<String>],
    ) {
        for path in paths {
            let key = (path.clone(), target.clone());
            if self.records.get(&key).is_some_and(|result| {
                result.revision == revision && result.outcome == ConfigApplicationOutcome::Pending
            }) {
                self.records.remove(&key);
            }
        }
    }

    pub(crate) fn retire_targets(&mut self, current: impl Fn(&ConfigApplicationTarget) -> bool) {
        self.records.retain(|(_, target), _| current(target));
    }

    pub(crate) fn status(
        &self,
        revision: ConfigRevision,
        visible: impl Fn(&ConfigApplicationTarget) -> bool,
    ) -> ConfigApplicationStatus {
        ConfigApplicationStatus {
            published_revision: revision.into(),
            records: self
                .records
                .iter()
                .filter(|((_, target), _)| visible(target))
                .map(|((path, target), result)| ConfigApplicationRecord {
                    path: path.clone(),
                    target: target.clone(),
                    revision: result.revision.into(),
                    outcome: result.outcome,
                    reason: result.reason,
                })
                .collect(),
            record_limit: MAX_APPLICATION_RECORDS,
            truncated: self.truncated,
        }
    }

    /// Only a successful handover of the daemon's installed resource may
    /// replace its default reload outcome. Never recreate an evicted record.
    pub(crate) fn confirm_daemon_handover(&mut self, revision: ConfigRevision, path: Vec<String>) {
        if let Some(result) = self
            .records
            .get_mut(&(path, ConfigApplicationTarget::Daemon))
            && result.revision == revision
            && result.outcome == ConfigApplicationOutcome::QueuedForReload
            && result.reason == Some(ConfigApplicationReason::DaemonReloadRequired)
        {
            result.outcome = ConfigApplicationOutcome::AppliedLive;
            result.reason = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroclaw_config::{live::LiveConfig, schema::Config};

    fn next(live: &LiveConfig) -> ConfigRevision {
        let revision = live.next_revision().unwrap();
        live.publish(revision, Config::default()).unwrap();
        revision
    }

    #[test]
    fn config_application_is_path_target_and_revision_specific() {
        let live = LiveConfig::new(Config::default());
        let first = next(&live);
        let path = vec!["agents".into(), "worker".into(), "model_provider".into()];
        let other_path = vec!["gateway".into(), "port".into()];
        let a = ConfigApplicationTarget::Session {
            id: "a".into(),
            generation: 1,
        };
        let b = ConfigApplicationTarget::Session {
            id: "b".into(),
            generation: 2,
        };
        let mut ledger = ConfigApplicationLedger::default();
        ledger.published(
            first,
            Some(std::slice::from_ref(&path)),
            &[
                (a.clone(), vec![path.clone()]),
                (b.clone(), vec![path.clone()]),
            ],
        );
        ledger.complete(first, &a, std::slice::from_ref(&path), true);
        ledger.complete(first, &b, std::slice::from_ref(&path), false);
        let unrelated = next(&live);
        ledger.published(unrelated, Some(&[other_path]), &[]);
        let status = ledger.status(unrelated, |_| true);
        let result_a = status
            .records
            .iter()
            .find(|record| record.target == a)
            .unwrap();
        let result_b = status
            .records
            .iter()
            .find(|record| record.target == b)
            .unwrap();
        assert_eq!(result_a.revision, PublishedConfigRevision::from(first));
        assert_eq!(result_a.outcome, ConfigApplicationOutcome::AppliedLive);
        assert_eq!(result_b.outcome, ConfigApplicationOutcome::Rejected);

        let newer = next(&live);
        ledger.published(
            newer,
            Some(std::slice::from_ref(&path)),
            &[(a.clone(), vec![path.clone()])],
        );
        ledger.complete(first, &a, std::slice::from_ref(&path), true);
        let replacement_epoch = LiveConfig::new(Config::default());
        ledger.complete(
            next(&replacement_epoch),
            &a,
            std::slice::from_ref(&path),
            true,
        );
        let status = ledger.status(newer, |_| true);
        let result_a = status
            .records
            .iter()
            .find(|record| record.target == a)
            .unwrap();
        assert_eq!(result_a.outcome, ConfigApplicationOutcome::Pending);
        assert_eq!(result_a.revision, PublishedConfigRevision::from(newer));
        ledger.retire_targets(|target| target != &a);
        ledger.complete(newer, &a, &[path], true);
        assert!(
            ledger
                .status(newer, |_| true)
                .records
                .iter()
                .all(|record| record.target != a)
        );
    }

    #[test]
    fn config_application_withdrawal_only_removes_the_matching_pending_attempt() {
        let live = LiveConfig::new(Config::default());
        let old = next(&live);
        let current = next(&live);
        let target = ConfigApplicationTarget::Session {
            id: "s".into(),
            generation: 2,
        };
        let path = vec!["agents".into(), "worker".into(), "model_provider".into()];
        let paths = std::slice::from_ref(&path);
        let mut ledger = ConfigApplicationLedger::default();
        ledger.published(current, Some(paths), &[(target.clone(), paths.to_vec())]);
        ledger.withdraw_pending(old, &target, paths);
        ledger.complete(current, &target, paths, true);
        ledger.withdraw_pending(current, &target, paths);
        let status = ledger.status(current, |owner| owner == &target);
        assert_eq!(status.records.len(), 1);
        assert_eq!(
            status.records[0].outcome,
            ConfigApplicationOutcome::AppliedLive
        );
        let newer = next(&live);
        ledger.published(newer, Some(paths), &[(target.clone(), paths.to_vec())]);
        ledger.withdraw_pending(newer, &target, paths);
        let status = ledger.status(newer, |_| true);
        assert_eq!(status.records.len(), 1);
        assert_eq!(status.records[0].target, ConfigApplicationTarget::Daemon);
    }

    #[test]
    fn config_application_unknown_scope_cannot_be_acknowledged() {
        let live = LiveConfig::new(Config::default());
        let revision = next(&live);
        let target = ConfigApplicationTarget::Session {
            id: "a".into(),
            generation: 1,
        };
        let mut ledger = ConfigApplicationLedger::default();
        ledger.published(revision, None, &[(target.clone(), vec![Vec::new()])]);
        ledger.complete(revision, &target, &[Vec::new()], true);
        let status = ledger.status(revision, |_| true);
        assert_eq!(status.records.len(), 1);
        assert!(status.records[0].path.is_empty());
        assert_eq!(
            status.records[0].outcome,
            ConfigApplicationOutcome::QueuedForReload
        );
        assert_eq!(
            status.records[0].reason,
            Some(ConfigApplicationReason::ChangeScopeUnavailable)
        );
    }

    #[test]
    fn config_application_retention_is_bounded_and_disclosed() {
        let live = LiveConfig::new(Config::default());
        let revision = next(&live);
        let paths: Vec<Vec<String>> = (0..MAX_APPLICATION_RECORDS + 1)
            .map(|index| vec!["aliases".into(), index.to_string()])
            .collect();
        let mut ledger = ConfigApplicationLedger::default();
        ledger.published(revision, Some(&paths), &[]);
        let status = ledger.status(revision, |_| true);
        assert_eq!(status.records.len(), MAX_APPLICATION_RECORDS);
        assert!(status.truncated);
        assert_eq!(status.record_limit, MAX_APPLICATION_RECORDS);
    }
}
