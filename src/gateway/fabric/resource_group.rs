//! Shared hardware resource groups coordinating concurrency and model affinity across local pools.

use super::queue::{PriorityPermit, PrioritySemaphore, QueueAcquireError, RoutePriority};
use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
    time::Duration,
};

/// Configuration snapshot needed to instantiate one hardware resource group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceGroupConfig {
    pub name: String,
    pub max_in_flight: usize,
    pub max_active_sessions: Option<usize>,
    pub max_queue_depth: usize,
    pub prefer_loaded_model: bool,
}

/// Live concurrency and loaded-model tracker for one physical host/GPU group.
#[derive(Clone)]
pub(crate) struct ResourceGroup {
    name: String,
    max_in_flight: usize,
    max_active_sessions: Option<usize>,
    prefer_loaded_model: bool,
    permits: PrioritySemaphore,
    loaded_model: Arc<RwLock<Option<String>>>,
}

impl ResourceGroup {
    pub(crate) fn new(config: &ResourceGroupConfig) -> Self {
        Self {
            name: config.name.clone(),
            max_in_flight: config.max_in_flight,
            max_active_sessions: config.max_active_sessions,
            prefer_loaded_model: config.prefer_loaded_model,
            permits: PrioritySemaphore::new(config.max_in_flight, config.max_queue_depth),
            loaded_model: Arc::new(RwLock::new(None)),
        }
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn max_in_flight(&self) -> usize {
        self.max_in_flight
    }

    pub(crate) fn max_active_sessions(&self) -> Option<usize> {
        self.max_active_sessions
    }

    pub(crate) fn in_flight(&self) -> usize {
        self.permits.in_flight()
    }

    pub(crate) fn available(&self) -> usize {
        self.permits.available()
    }

    /// Whether `model` is already the warm model on this group (used as tie-breaker).
    pub(crate) fn has_loaded_model(&self, model: &str) -> bool {
        if !self.prefer_loaded_model {
            return false;
        }
        self.loaded_model
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_deref()
            == Some(model)
    }

    /// Snapshot the currently warm model name, if any.
    pub(crate) fn loaded_model(&self) -> Option<String> {
        self.loaded_model
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Record that `model` was admitted onto this hardware group (read-lock fast path when unchanged).
    pub(crate) fn mark_loaded_model(&self, model: &str) {
        if !self.prefer_loaded_model {
            return;
        }
        if self
            .loaded_model
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_deref()
            == Some(model)
        {
            return;
        }
        let mut slot = self
            .loaded_model
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.as_deref() != Some(model) {
            *slot = Some(model.to_string());
        }
    }

    #[cfg(test)]
    pub(crate) fn try_acquire(&self) -> Option<PriorityPermit> {
        self.permits.try_acquire()
    }

    pub(crate) async fn acquire(
        &self,
        priority: RoutePriority,
        timeout: Duration,
    ) -> Result<PriorityPermit, QueueAcquireError> {
        self.permits.acquire(priority, timeout).await
    }
}

/// Registry of all configured hardware resource groups.
#[derive(Clone, Default)]
pub(crate) struct ResourceGroupRegistry {
    groups: BTreeMap<String, ResourceGroup>,
}

impl ResourceGroupRegistry {
    pub(crate) fn new(configs: &BTreeMap<String, ResourceGroupConfig>) -> Self {
        let groups = configs
            .iter()
            .map(|(name, cfg)| (name.clone(), ResourceGroup::new(cfg)))
            .collect();
        Self { groups }
    }

    pub(crate) fn get(&self, name: &str) -> Option<&ResourceGroup> {
        self.groups.get(name)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&String, &ResourceGroup)> {
        self.groups.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_group_tracks_loaded_model_and_shared_concurrency() {
        let cfg = ResourceGroupConfig {
            name: "studio".to_string(),
            max_in_flight: 2,
            max_active_sessions: Some(2),
            max_queue_depth: 4,
            prefer_loaded_model: true,
        };
        let group = ResourceGroup::new(&cfg);
        assert_eq!(group.name(), "studio");
        assert_eq!(group.max_in_flight(), 2);
        assert_eq!(group.max_active_sessions(), Some(2));
        assert_eq!(group.in_flight(), 0);
        assert_eq!(group.available(), 2);
        assert!(!group.has_loaded_model("qwen-32b"));

        let first = group.try_acquire().expect("first permit");
        assert_eq!(group.in_flight(), 1);
        assert_eq!(group.available(), 1);
        let second = group.try_acquire().expect("second permit");
        assert_eq!(group.in_flight(), 2);
        assert_eq!(group.available(), 0);
        assert!(group.try_acquire().is_none());

        group.mark_loaded_model("qwen-32b");
        assert!(group.has_loaded_model("qwen-32b"));
        assert_eq!(group.loaded_model().as_deref(), Some("qwen-32b"));

        drop(second);
        assert_eq!(group.in_flight(), 1);
        assert_eq!(group.available(), 1);
        drop(first);
        assert_eq!(group.in_flight(), 0);
        assert_eq!(group.available(), 2);
    }
}
