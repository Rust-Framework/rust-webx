//! Multi-tenant model catalog scope.
//!
//! A tenant may be restricted to a subset of the model aliases the gateway
//! serves. The policy resolves a data-plane allow decision; mutations
//! (`allow`) are called from the management side, never per request. A tenant
//! with no entry is allowed the full catalog (baseline behavior unchanged).

use std::collections::HashMap;

/// Per-tenant allowlist of model aliases.
#[derive(Debug, Clone, Default)]
pub struct TenantCatalogPolicy {
    allowlist: HashMap<String, Vec<String>>,
}

impl TenantCatalogPolicy {
    /// Empty policy: every tenant may use every model.
    pub fn new() -> Self {
        Self::default()
    }

    /// Restrict `tenant` to `models` (replace any previous allowlist).
    pub fn allow(
        &mut self,
        tenant: impl Into<String>,
        models: impl IntoIterator<Item = impl Into<String>>,
    ) {
        self.allowlist
            .insert(tenant.into(), models.into_iter().map(Into::into).collect());
    }

    /// Whether `tenant` may request `model`.
    ///
    /// A tenant without an entry is allowed everything. A tenant with an
    /// allowlist may only use listed models.
    pub fn is_allowed(&self, tenant: &str, model: &str) -> bool {
        match self.allowlist.get(tenant) {
            Some(models) => models.iter().any(|listed| listed == model),
            None => true,
        }
    }

    /// Number of tenants with an explicit allowlist (diagnostics/tests).
    pub fn len(&self) -> usize {
        self.allowlist.len()
    }

    /// Whether any tenant has an explicit allowlist.
    pub fn is_empty(&self) -> bool {
        self.allowlist.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_tenant_keeps_full_catalog() {
        let policy = TenantCatalogPolicy::new();
        assert!(policy.is_allowed("tenant-1", "fast"));
        assert!(policy.is_allowed("tenant-1", "slow"));
    }

    #[test]
    fn allowlist_restricts_tenant_scope() {
        let mut policy = TenantCatalogPolicy::new();
        policy.allow("tenant-1", ["fast", "medium"]);

        assert!(policy.is_allowed("tenant-1", "fast"));
        assert!(policy.is_allowed("tenant-1", "medium"));
        assert!(!policy.is_allowed("tenant-1", "slow"));
        // Another tenant is unrestricted.
        assert!(policy.is_allowed("tenant-2", "slow"));
        assert_eq!(policy.len(), 1);
    }
}
