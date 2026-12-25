//! Links from one resource's detail view to another resource.

use leptos::prelude::*;
use roder_core::ResourceKind;
use serde_json::Value;

use crate::app::state::{Catalog, DetailTarget, PodModalTarget};
use crate::app::util::json::json_str;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ResourceRef {
    pub(crate) group: String,
    pub(crate) kind: String,
    /// Ignored for cluster-scoped kinds, which only the catalog can tell apart.
    pub(crate) namespace: Option<String>,
    pub(crate) name: String,
}

impl ResourceRef {
    /// A resource in the same namespace as `object`.
    pub(crate) fn beside(object: &Value, group: &str, kind: &str, name: &str) -> Self {
        Self {
            group: group.into(),
            kind: kind.into(),
            namespace: json_str(object, &["metadata", "namespace"]),
            name: name.into(),
        }
    }

    /// `None` when the cluster doesn't serve the kind or the name is unknown.
    fn target(&self, catalog: &[ResourceKind]) -> Option<DetailTarget> {
        if self.name.is_empty() || self.name == "-" {
            return None;
        }
        let kind = catalog
            .iter()
            .find(|kind| kind.group == self.group && kind.kind == self.kind)?;
        let namespace = if kind.namespaced {
            Some(self.namespace.clone()?)
        } else {
            None
        };
        Some(DetailTarget {
            key: kind.key.clone(),
            namespace,
            name: self.name.clone(),
        })
    }
}

/// The objects named in `metadata.ownerReferences`.
pub(crate) fn owner_refs(object: &Value) -> Vec<ResourceRef> {
    object
        .pointer("/metadata/ownerReferences")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|owner| {
            let api_version = json_str(owner, &["apiVersion"]).unwrap_or_default();
            let group = api_version
                .split_once('/')
                .map_or("", |(group, _version)| group);
            Some(ResourceRef::beside(
                object,
                group,
                &json_str(owner, &["kind"])?,
                &json_str(owner, &["name"])?,
            ))
        })
        .collect()
}

/// `label`, opening the referenced resource in the detail view when it can be
/// resolved and plain text otherwise.
#[component]
pub(crate) fn ResourceLink(reference: ResourceRef, #[prop(into)] label: String) -> impl IntoView {
    let catalog = expect_context::<Catalog>().0;
    let detail = expect_context::<RwSignal<Option<DetailTarget>>>();
    let pod_modal = use_context::<PodModalTarget>();
    let target = Memo::new(move |_| catalog.with(|kinds| reference.target(kinds)));

    move || {
        let label = label.clone();
        match target.get() {
            Some(target) => view! {
                <button type="button" class="resource-link" on:click=move |_| {
                    // The pod modal would cover the detail view.
                    if let Some(modal) = pod_modal {
                        modal.0.set(None);
                    }
                    detail.set(Some(target.clone()));
                }>{label}</button>
            }
            .into_any(),
            None => view! { <span>{label}</span> }.into_any(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roder_core::Category;
    use serde_json::json;

    fn kind(group: &str, kind: &str, namespaced: bool) -> ResourceKind {
        ResourceKind {
            key: ResourceKind::make_key(group, "v1", kind),
            group: group.into(),
            version: "v1".into(),
            kind: kind.into(),
            plural: String::new(),
            namespaced,
            category: Category::Cluster,
        }
    }

    #[test]
    fn owners_resolve_through_the_catalog() {
        let object = json!({"metadata": {
            "namespace": "apps",
            "ownerReferences": [
                {"apiVersion": "apps/v1", "kind": "ReplicaSet", "name": "web-1"},
                {"apiVersion": "v1", "kind": "Node", "name": "worker"},
                {"apiVersion": "example.io/v1", "kind": "Missing", "name": "x"}
            ]
        }});
        let catalog = [kind("apps", "ReplicaSet", true), kind("", "Node", false)];
        let targets = owner_refs(&object)
            .iter()
            .map(|owner| owner.target(&catalog))
            .map(|target| target.map(|target| (target.key, target.namespace, target.name)))
            .collect::<Vec<_>>();
        assert_eq!(
            targets,
            [
                Some((
                    "apps/v1/ReplicaSet".to_string(),
                    Some("apps".to_string()),
                    "web-1".to_string()
                )),
                Some(("/v1/Node".to_string(), None, "worker".to_string())),
                None
            ]
        );
    }

    #[test]
    fn placeholders_and_missing_namespaces_are_not_links() {
        let catalog = [kind("", "Secret", true)];
        let secret = |metadata: Value, name: &str| {
            let object = json!({ "metadata": metadata });
            ResourceRef::beside(&object, "", "Secret", name)
                .target(&catalog)
                .is_some()
        };
        assert!(secret(json!({"namespace": "apps"}), "tls"));
        assert!(!secret(json!({"namespace": "apps"}), "-"));
        assert!(!secret(json!({}), "tls"));
    }
}
