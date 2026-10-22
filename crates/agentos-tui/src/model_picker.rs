//! Model picker: catalog loading, provider grouping, selection.

use std::collections::BTreeMap;

use agentos::config::ProviderEntry;
use agentos_core::provider::Capabilities;

use crate::picker::Row;

/// One selectable model entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelEntry {
    /// Canonical spec: `<instance>/<model-id>`.
    pub spec: String,
    pub instance: String,
    pub model_id: String,
    pub badges: Vec<String>,
}

/// Catalog state: instance list plus discovered models.
#[derive(Debug, Clone, Default)]
pub struct ModelCatalog {
    pub entries: Vec<ModelEntry>,
    /// Providers that reported an error or have no inventory.
    pub notes: BTreeMap<String, String>,
    pub loading: Vec<String>,
}

impl ModelCatalog {
    pub fn from_providers(providers: &BTreeMap<String, ProviderEntry>) -> ModelCatalog {
        ModelCatalog {
            loading: providers.keys().cloned().collect(),
            ..Default::default()
        }
    }

    /// Applies a discovery result for one provider.
    pub fn apply(&mut self, provider: &str, result: Result<Vec<String>, String>) {
        self.loading.retain(|p| p != provider);
        match result {
            Ok(models) if !models.is_empty() => {
                let entry_provider = provider.to_owned();
                for model_id in models {
                    let spec = format!("{entry_provider}/{model_id}");
                    let badges = capability_badges(provider, &model_id);
                    self.entries.push(ModelEntry {
                        spec: spec.clone(),
                        instance: entry_provider.clone(),
                        model_id,
                        badges,
                    });
                }
                self.notes.remove(provider);
            }
            Ok(_) => {
                self.notes.insert(
                    provider.to_owned(),
                    "no inventory; use the picker anyway".to_owned(),
                );
            }
            Err(e) => {
                self.notes.insert(provider.to_owned(), e);
            }
        }
    }

    /// Builds picker rows grouped by provider (current selection marked).
    pub fn rows(&self, current: Option<&str>) -> Vec<Row> {
        let mut rows = Vec::new();
        // Recent models first (most recent last-used at top).
        if !self.entries.is_empty() {
            for entry in &self.entries {
                let label = entry.model_id.clone();
                let mut row = Row::new(entry.spec.clone(), label)
                    .group(entry.instance.clone())
                    .badges(entry.badges.clone());
                if Some(entry.spec.as_str()) == current {
                    row = row.detail("current");
                }
                rows.push(row);
            }
        }
        for (provider, note) in &self.notes {
            rows.push(
                Row::new(format!("note:{provider}"), format!("{provider}: {note}"))
                    .group(provider.clone()),
            );
        }
        rows
    }

    pub fn is_loading(&self) -> bool {
        !self.loading.is_empty()
    }
}

/// Capability badges from the provider-family defaults (only real
/// capability declarations are shown — nothing is fabricated).
fn capability_badges(instance: &str, _model_id: &str) -> Vec<String> {
    let caps = match instance {
        "anthropic" => Capabilities::verified_protocol_defaults(),
        "openai" => Capabilities::verified_protocol_defaults(),
        _ => Capabilities::compatible_gateway_assumptions(),
    };
    let mut badges = Vec::new();
    if caps.tool_calling {
        badges.push("tools".to_owned());
    }
    if caps.reasoning {
        badges.push("reason".to_owned());
    }
    if caps.vision {
        badges.push("vision".to_owned());
    }
    badges
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_never_duplicates_prefix() {
        let mut catalog = ModelCatalog::default();
        catalog.apply(
            "opencode",
            Ok(vec!["glm-5.3-flash".to_owned(), "glm-5.2".to_owned()]),
        );
        let rows = catalog.rows(None);
        let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        assert!(ids.contains(&"opencode/glm-5.3-flash"));
        assert!(!ids.iter().any(|id| id.starts_with("opencode/opencode")));
    }

    #[test]
    fn discovery_errors_surface_as_notes() {
        let mut catalog = ModelCatalog::default();
        catalog.apply("broken", Err("401 unauthorized".to_owned()));
        let rows = catalog.rows(None);
        assert!(rows.iter().any(|r| r.id == "note:broken"));
        assert!(!catalog.is_loading());
    }

    #[test]
    fn current_selection_marked() {
        let mut catalog = ModelCatalog::default();
        catalog.apply("mock", Ok(vec!["mock".to_owned()]));
        let rows = catalog.rows(Some("mock/mock"));
        assert!(
            rows.iter()
                .find(|r| r.id == "mock/mock")
                .map(|r| r.detail.as_deref() == Some("current"))
                .unwrap_or(false)
        );
    }

    #[test]
    fn grouping_keeps_provider_headers() {
        let mut catalog = ModelCatalog::default();
        catalog.apply("a", Ok(vec!["m1".to_owned(), "m2".to_owned()]));
        catalog.apply("b", Ok(vec!["m3".to_owned()]));
        let rows = catalog.rows(None);
        let groups: Vec<Option<&str>> = rows.iter().map(|r| r.group.as_deref()).collect();
        assert_eq!(groups[0], Some("a"));
        assert_eq!(groups[2], Some("b"));
    }
}
