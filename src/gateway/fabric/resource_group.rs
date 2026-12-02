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
    fn new(config: &ResourceGroupConfig, loaded_model: Option<String>) -> Self {
        Self {
            name: config.name.clone(),
            max_in_flight: config.max_in_flight,
            max_active_sessions: config.max_active_sessions,
            prefer_loaded_model: config.prefer_loaded_model,
            permits: PrioritySemaphore::new(config.max_in_flight, config.max_queue_depth),
            loaded_model: Arc::new(RwLock::new(loaded_model)),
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
    #[cfg(test)]
    pub(crate) fn new(configs: &BTreeMap<String, ResourceGroupConfig>) -> Self {
        Self::from_previous(configs, None)
    }

    pub(crate) fn from_previous(
        configs: &BTreeMap<String, ResourceGroupConfig>,
        previous: Option<&Self>,
    ) -> Self {
        let groups = configs
            .iter()
            .map(|(name, cfg)| {
                let warm_model = if cfg.prefer_loaded_model {
                    previous
                        .and_then(|prev| prev.get(name))
                        .and_then(ResourceGroup::loaded_model)
                } else {
                    None
                };
                (name.clone(), ResourceGroup::new(cfg, warm_model))
            })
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
        let group = ResourceGroup::new(&cfg, None);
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

    #[test]
    fn registry_from_previous_preserves_warm_model_only_when_prefer_loaded_model_is_true() {
        let mut prev_cfgs = BTreeMap::new();
        prev_cfgs.insert(
            "studio-warm".to_string(),
            ResourceGroupConfig {
                name: "studio-warm".to_string(),
                max_in_flight: 2,
                max_active_sessions: Some(2),
                max_queue_depth: 4,
                prefer_loaded_model: true,
            },
        );
        prev_cfgs.insert(
            "studio-off".to_string(),
            ResourceGroupConfig {
                name: "studio-off".to_string(),
                max_in_flight: 1,
                max_active_sessions: None,
                max_queue_depth: 2,
                prefer_loaded_model: true,
            },
        );
        prev_cfgs.insert(
            "studio-removed".to_string(),
            ResourceGroupConfig {
                name: "studio-removed".to_string(),
                max_in_flight: 1,
                max_active_sessions: None,
                max_queue_depth: 2,
                prefer_loaded_model: true,
            },
        );

        let prev = ResourceGroupRegistry::from_previous(&prev_cfgs, None);
        prev.get("studio-warm")
            .expect("warm group")
            .mark_loaded_model("qwen-32b");
        prev.get("studio-off")
            .expect("off group")
            .mark_loaded_model("llama-70b");
        prev.get("studio-removed")
            .expect("removed group")
            .mark_loaded_model("mistral");

        let mut next_cfgs = BTreeMap::new();
        next_cfgs.insert(
            "studio-warm".to_string(),
            ResourceGroupConfig {
                name: "studio-warm".to_string(),
                max_in_flight: 4,
                max_active_sessions: Some(6),
                max_queue_depth: 8,
                prefer_loaded_model: true,
            },
        );
        next_cfgs.insert(
            "studio-off".to_string(),
            ResourceGroupConfig {
                name: "studio-off".to_string(),
                max_in_flight: 1,
                max_active_sessions: None,
                max_queue_depth: 2,
                prefer_loaded_model: false,
            },
        );
        next_cfgs.insert(
            "studio-added".to_string(),
            ResourceGroupConfig {
                name: "studio-added".to_string(),
                max_in_flight: 2,
                max_active_sessions: None,
                max_queue_depth: 2,
                prefer_loaded_model: true,
            },
        );

        let next = ResourceGroupRegistry::from_previous(&next_cfgs, Some(&prev));
        let warm = next.get("studio-warm").expect("warm group preserved");
        assert_eq!(warm.loaded_model().as_deref(), Some("qwen-32b"));
        assert!(warm.has_loaded_model("qwen-32b"));
        assert_eq!(warm.max_in_flight(), 4);
        assert_eq!(warm.max_active_sessions(), Some(6));

        // Flipping prefer_loaded_model to false clears loaded_model on reload.
        let off = next.get("studio-off").expect("off group");
        assert_eq!(off.loaded_model(), None);
        assert!(!off.has_loaded_model("llama-70b"));

        // Removed group is dropped; added group starts cold.
        assert!(next.get("studio-removed").is_none());
        assert_eq!(
            next.get("studio-added")
                .expect("added group")
                .loaded_model(),
            None
        );

        // Mutating reloaded group does not overwrite previous snapshot.
        warm.mark_loaded_model("qwen-72b");
        assert_eq!(
            prev.get("studio-warm")
                .expect("prev warm")
                .loaded_model()
                .as_deref(),
            Some("qwen-32b")
        );
    }
}
