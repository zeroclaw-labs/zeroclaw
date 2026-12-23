use crate::policy::{PolicyEnforcer, PolicyViolation};
use crate::traits::{Memory, MemoryCategory, MemoryEntry};

pub async fn validate_store(
    memory: &dyn Memory,
    policy: &PolicyEnforcer,
    namespace: &str,
    category: &MemoryCategory,
) -> Result<(), PolicyViolation> {
    validate_upsert(memory, policy, namespace, category, None).await
}

pub(crate) async fn validate_upsert(
    memory: &dyn Memory,
    policy: &PolicyEnforcer,
    namespace: &str,
    category: &MemoryCategory,
    existing: Option<&MemoryEntry>,
) -> Result<(), PolicyViolation> {
    policy.validate_store(namespace, category)?;

    // Only active rows count. A move can grow one quota without growing the other.
    let existing = existing.filter(|entry| entry.superseded_by.is_none());
    if existing.is_none_or(|entry| entry.namespace != namespace) {
        let namespace_count = memory
            .count_in_scope(Some(namespace), None)
            .await
            .unwrap_or(usize::MAX as u64);
        policy.check_namespace_limit(usize::try_from(namespace_count).unwrap_or(usize::MAX))?;
    }

    if existing.is_none_or(|entry| &entry.category != category) {
        let category_count = memory
            .count_in_scope(None, Some(category))
            .await
            .unwrap_or(usize::MAX as u64);
        policy.check_category_limit(usize::try_from(category_count).unwrap_or(usize::MAX))?;
    }

    Ok(())
}
