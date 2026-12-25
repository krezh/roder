use std::collections::{BTreeSet, HashMap};

use kube::api::{DynamicObject, ListParams};
use roder_core::{AlertResourceTarget, FiringAlert, ResourceKind};

use super::Backend;

const RULE_LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const STANDARD_TARGET_LABELS: &[(&str, &str, &str)] = &[
    ("pod", "", "Pod"),
    ("service", "", "Service"),
    ("node", "", "Node"),
    ("persistentvolumeclaim", "", "PersistentVolumeClaim"),
    ("deployment", "apps", "Deployment"),
    ("statefulset", "apps", "StatefulSet"),
    ("daemonset", "apps", "DaemonSet"),
    ("replicaset", "apps", "ReplicaSet"),
    ("replicationcontroller", "", "ReplicationController"),
    ("cronjob", "batch", "CronJob"),
    ("job_name", "batch", "Job"),
];

/// API groups whose metrics identify an object with `kind` and `name` labels.
const KIND_LABEL_GROUPS: &[&str] = &[
    "fluxcd.io",
    "cert-manager.io",
    "external-secrets.io",
    "cnpg.io",
    "ceph.rook.io",
    "kopiur.home-operations.com",
];

/// Alerts on metrics that only carry a `name`: the alert's own name tells the
/// kind. The first matching prefix wins.
const ALERT_NAME_KINDS: &[(&str, &str, &str)] = &[
    ("CertManagerCert", "cert-manager.io", "Certificate"),
    ("ExternalSecret", "external-secrets.io", "ExternalSecret"),
    (
        "ClusterExternalSecret",
        "external-secrets.io",
        "ClusterExternalSecret",
    ),
    ("SecretStore", "external-secrets.io", "SecretStore"),
    (
        "ClusterSecretStore",
        "external-secrets.io",
        "ClusterSecretStore",
    ),
];

#[derive(Clone)]
struct RuleDefinition {
    alert_name: String,
    target: AlertResourceTarget,
    labels: HashMap<String, String>,
}

impl Backend {
    /// Resolve alert labels and defining rules without making enrichment mandatory.
    pub async fn enrich_alerts(&self, alerts: &mut [FiringAlert]) {
        let kinds = self.kinds();
        for alert in alerts.iter_mut() {
            alert.targets = resolve_targets(&alert.labels, &kinds);
            alert.defining_rules.clear();
        }
        if alerts.is_empty() {
            return;
        }
        if alerts.iter().any(is_ceph_alert) {
            let clusters = self.ceph_cluster_targets(&kinds).await;
            for alert in alerts.iter_mut() {
                alert.targets.extend(ceph_cluster_target(alert, &clusters));
            }
        }

        let Some(rule_kind) = kinds
            .iter()
            .find(|kind| kind.group == "monitoring.coreos.com" && kind.kind == "PrometheusRule")
        else {
            return;
        };
        let api = match self.dyn_api(&rule_kind.key, None) {
            Ok(api) => api,
            Err(error) => {
                tracing::debug!("alerts: cannot resolve PrometheusRule API: {error}");
                return;
            }
        };
        let objects =
            match tokio::time::timeout(RULE_LOOKUP_TIMEOUT, api.list(&ListParams::default())).await
            {
                Ok(Ok(objects)) => objects.items,
                Ok(Err(error)) => {
                    tracing::debug!("alerts: cannot list PrometheusRules: {error}");
                    return;
                }
                Err(_) => {
                    tracing::debug!("alerts: PrometheusRule lookup timed out");
                    return;
                }
            };
        let definitions = rule_definitions(&objects, rule_kind);
        for alert in alerts {
            alert.defining_rules = matching_rule_targets(alert, &definitions);
        }
    }

    async fn ceph_cluster_targets(&self, kinds: &[ResourceKind]) -> Vec<AlertResourceTarget> {
        let Some(kind) = kinds
            .iter()
            .find(|kind| kind.group == "ceph.rook.io" && kind.kind == "CephCluster")
        else {
            return Vec::new();
        };
        let Ok(api) = self.dyn_api(&kind.key, None) else {
            return Vec::new();
        };
        let params = ListParams::default();
        match tokio::time::timeout(RULE_LOOKUP_TIMEOUT, api.list(&params)).await {
            Ok(Ok(clusters)) => clusters
                .items
                .into_iter()
                .filter_map(|cluster| {
                    Some(AlertResourceTarget {
                        key: kind.key.clone(),
                        kind: kind.kind.clone(),
                        namespace: cluster.metadata.namespace,
                        name: cluster.metadata.name?,
                    })
                })
                .collect(),
            Ok(Err(error)) => {
                tracing::debug!("alerts: cannot list CephClusters: {error}");
                Vec::new()
            }
            Err(_) => {
                tracing::debug!("alerts: CephCluster lookup timed out");
                Vec::new()
            }
        }
    }
}

fn resolve_targets(
    labels: &HashMap<String, String>,
    kinds: &[ResourceKind],
) -> Vec<AlertResourceTarget> {
    let mut targets = BTreeSet::new();

    for &(label, group, kind) in STANDARD_TARGET_LABELS {
        if let Some(name) = nonempty_label(labels, label) {
            if let Some(target) = target_for(kinds, group, None, kind, name, labels) {
                targets.insert(target);
            }
        }
    }

    if let (Some(name), Some(kind)) = (
        nonempty_label(labels, "workload"),
        nonempty_label(labels, "workload_type").or_else(|| nonempty_label(labels, "workload_kind")),
    ) {
        if let Some((group, kind)) = workload_gvk(kind) {
            if let Some(target) = target_for(kinds, group, None, kind, name, labels) {
                targets.insert(target);
            }
        }
    }

    if let (Some(group), Some(version), Some(kind), Some(name)) = (
        nonempty_label(labels, "customresource_group"),
        nonempty_label(labels, "customresource_version"),
        nonempty_label(labels, "customresource_kind"),
        nonempty_label(labels, "customresource")
            .or_else(|| nonempty_label(labels, "customresource_name"))
            .or_else(|| nonempty_label(labels, "name")),
    ) {
        if let Some(target) = target_for(kinds, group, Some(version), kind, name, labels) {
            targets.insert(target);
        }
    }

    targets.extend(operator_target(labels, kinds));

    targets.into_iter().collect()
}

/// The operator-managed resource an alert is about, from the labels that Flux,
/// cert-manager, External Secrets, CloudNativePG, Rook and Kopiur metrics carry.
fn operator_target(
    labels: &HashMap<String, String>,
    kinds: &[ResourceKind],
) -> Option<AlertResourceTarget> {
    // `namespace` is the exporter's own when Prometheus had to rename the
    // metric's label to `exported_namespace`.
    let namespace = nonempty_label(labels, "exported_namespace")
        .or_else(|| nonempty_label(labels, "namespace"));
    let target = |resource: &ResourceKind, name: &str| {
        let namespace = match resource.namespaced {
            true => Some(namespace?.to_string()),
            false => None,
        };
        Some(AlertResourceTarget {
            key: resource.key.clone(),
            kind: resource.kind.clone(),
            namespace,
            name: name.to_string(),
        })
    };
    let find = |group: &str, kind: &str| {
        kinds
            .iter()
            .find(|resource| resource.group == group && resource.kind == kind)
    };
    let alert_name = nonempty_label(labels, "alertname").unwrap_or_default();

    if let Some(name) = nonempty_label(labels, "name") {
        if let Some(kind) = nonempty_label(labels, "kind") {
            let resource = kinds.iter().find(|resource| {
                resource.kind == kind
                    && KIND_LABEL_GROUPS.iter().any(|suffix| {
                        resource.group == *suffix
                            || resource
                                .group
                                .strip_suffix(suffix)
                                .is_some_and(|prefix| prefix.ends_with('.'))
                    })
            });
            return resource.and_then(|resource| target(resource, name));
        }
        if let Some((_, group, kind)) = ALERT_NAME_KINDS
            .iter()
            .find(|(prefix, _, _)| alert_name.starts_with(prefix))
        {
            return find(group, kind).and_then(|resource| target(resource, name));
        }
    }

    // `cluster` often names the Kubernetes cluster, so only trust it when the
    // alert or scrape job shows that it is a CloudNativePG one.
    let cluster = nonempty_label(labels, "cluster")?;
    let scrape_job = format!("{}/{cluster}", namespace?);
    if alert_name.starts_with("CNPG") || nonempty_label(labels, "job") == Some(&scrape_job) {
        return find("postgresql.cnpg.io", "Cluster")
            .and_then(|resource| target(resource, cluster));
    }
    None
}

/// Ceph alerts name the cluster's namespace, not the CephCluster in it.
fn ceph_cluster_target(
    alert: &FiringAlert,
    clusters: &[AlertResourceTarget],
) -> Option<AlertResourceTarget> {
    if !is_ceph_alert(alert) {
        return None;
    }
    let namespace = nonempty_label(&alert.labels, "namespace")
        .or_else(|| nonempty_label(&alert.labels, "cluster"));
    match (namespace, clusters) {
        (Some(namespace), _) => clusters
            .iter()
            .find(|cluster| cluster.namespace.as_deref() == Some(namespace))
            .cloned(),
        (None, [only]) => Some(only.clone()),
        (None, _) => None,
    }
}

fn is_ceph_alert(alert: &FiringAlert) -> bool {
    alert.name.starts_with("Ceph")
}

fn nonempty_label<'a>(labels: &'a HashMap<String, String>, name: &str) -> Option<&'a str> {
    labels
        .get(name)
        .map(String::as_str)
        .filter(|value| !value.is_empty())
}

fn target_for(
    kinds: &[ResourceKind],
    group: &str,
    version: Option<&str>,
    kind: &str,
    name: &str,
    labels: &HashMap<String, String>,
) -> Option<AlertResourceTarget> {
    let matching_kind = || {
        kinds
            .iter()
            .filter(|resource| resource.group == group && resource.kind == kind)
    };
    let resource = version
        .and_then(|version| matching_kind().find(|resource| resource.version == version))
        .or_else(|| matching_kind().next())?;
    let namespace = if resource.namespaced {
        Some(nonempty_label(labels, "namespace")?.to_string())
    } else {
        None
    };
    Some(AlertResourceTarget {
        key: resource.key.clone(),
        kind: resource.kind.clone(),
        namespace,
        name: name.to_string(),
    })
}

fn workload_gvk(kind: &str) -> Option<(&'static str, &'static str)> {
    let normalized: String = kind
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    Some(match normalized.as_str() {
        "pod" => ("", "Pod"),
        "deployment" => ("apps", "Deployment"),
        "statefulset" => ("apps", "StatefulSet"),
        "daemonset" => ("apps", "DaemonSet"),
        "replicaset" => ("apps", "ReplicaSet"),
        "replicationcontroller" => ("", "ReplicationController"),
        "cronjob" => ("batch", "CronJob"),
        "job" => ("batch", "Job"),
        _ => return None,
    })
}

fn rule_definitions(objects: &[DynamicObject], rule_kind: &ResourceKind) -> Vec<RuleDefinition> {
    let mut definitions = Vec::new();
    for object in objects {
        let (Some(name), Some(namespace)) = (
            object.metadata.name.as_ref(),
            object.metadata.namespace.as_ref(),
        ) else {
            continue;
        };
        let target = AlertResourceTarget {
            key: rule_kind.key.clone(),
            kind: rule_kind.kind.clone(),
            namespace: Some(namespace.clone()),
            name: name.clone(),
        };
        let Some(groups) = object
            .data
            .pointer("/spec/groups")
            .and_then(serde_json::Value::as_array)
        else {
            continue;
        };
        for rule in groups
            .iter()
            .filter_map(|group| group.get("rules"))
            .filter_map(serde_json::Value::as_array)
            .flatten()
        {
            let Some(alert_name) = rule.get("alert").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let labels = rule
                .get("labels")
                .and_then(serde_json::Value::as_object)
                .into_iter()
                .flatten()
                .filter_map(|(name, value)| {
                    value
                        .as_str()
                        .map(|value| (name.clone(), value.to_string()))
                })
                .collect();
            definitions.push(RuleDefinition {
                alert_name: alert_name.to_string(),
                target: target.clone(),
                labels,
            });
        }
    }
    definitions
}

fn matching_rule_targets(
    alert: &FiringAlert,
    definitions: &[RuleDefinition],
) -> Vec<AlertResourceTarget> {
    let candidates: Vec<_> = definitions
        .iter()
        .filter(|definition| definition.alert_name == alert.name)
        .collect();
    let compatible: Vec<_> = candidates
        .iter()
        .copied()
        .filter_map(|definition| {
            definition
                .labels
                .iter()
                .filter(|(_, value)| !value.contains("{{"))
                .try_fold(0usize, |score, (name, value)| {
                    (alert.labels.get(name) == Some(value)).then_some(score + 1)
                })
                .map(|score| (definition, score))
        })
        .collect();
    let selected: Vec<_> = if let Some(max_score) = compatible.iter().map(|(_, score)| *score).max()
    {
        compatible
            .into_iter()
            .filter_map(|(definition, score)| (score == max_score).then_some(definition))
            .collect()
    } else {
        candidates
    };
    selected
        .into_iter()
        .map(|definition| definition.target.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    use kube::core::{ApiResource, DynamicObject, GroupVersionKind};

    use super::*;
    use roder_core::Category;

    fn kind(group: &str, version: &str, kind: &str, namespaced: bool) -> ResourceKind {
        ResourceKind {
            key: ResourceKind::make_key(group, version, kind),
            group: group.to_string(),
            version: version.to_string(),
            kind: kind.to_string(),
            plural: format!("{}s", kind.to_ascii_lowercase()),
            namespaced,
            category: Category::Cluster,
        }
    }

    fn alert(name: &str, labels: HashMap<String, String>) -> FiringAlert {
        FiringAlert {
            fingerprint: "abc".into(),
            name: name.into(),
            severity: "warning".into(),
            summary: String::new(),
            description: String::new(),
            starts_at: String::new(),
            labels,
            silenced: false,
            targets: Vec::new(),
            defining_rules: Vec::new(),
        }
    }

    #[test]
    fn resolves_standard_targets_and_requires_namespaces() {
        let kinds = vec![
            kind("", "v1", "Pod", true),
            kind("", "v1", "Node", false),
            kind("apps", "v1", "Deployment", true),
            kind("batch", "v1", "Job", true),
        ];
        let labels = HashMap::from([
            ("namespace".into(), "production".into()),
            ("pod".into(), "api-123".into()),
            ("node".into(), "worker-1".into()),
            ("deployment".into(), "api".into()),
            ("job_name".into(), "migration".into()),
            ("job".into(), "kube-state-metrics".into()),
        ]);

        let targets = resolve_targets(&labels, &kinds);

        assert_eq!(targets.len(), 4);
        assert!(targets.iter().any(|target| {
            target.kind == "Node" && target.namespace.is_none() && target.name == "worker-1"
        }));
        assert!(!targets
            .iter()
            .any(|target| target.name == "kube-state-metrics"));
        assert!(
            resolve_targets(&HashMap::from([("pod".into(), "api-123".into())]), &kinds).is_empty()
        );
    }

    #[test]
    fn resolves_workload_and_custom_resource_conventions() {
        let kinds = vec![
            kind("apps", "v1", "StatefulSet", true),
            kind("example.io", "v1alpha1", "Widget", true),
        ];
        let labels = HashMap::from([
            ("namespace".into(), "default".into()),
            ("workload".into(), "database".into()),
            ("workload_type".into(), "stateful_set".into()),
            ("customresource_group".into(), "example.io".into()),
            ("customresource_version".into(), "v1alpha1".into()),
            ("customresource_kind".into(), "Widget".into()),
            ("name".into(), "sample".into()),
        ]);

        let targets = resolve_targets(&labels, &kinds);

        assert_eq!(targets.len(), 2);
        assert!(targets.iter().any(|target| target.name == "database"));
        assert!(targets.iter().any(|target| target.name == "sample"));

        let mut older_version = labels;
        older_version.insert("customresource_version".into(), "v1beta1".into());
        let targets = resolve_targets(&older_version, &kinds);
        assert!(targets.iter().any(|target| {
            target.name == "sample" && target.key == "example.io/v1alpha1/Widget"
        }));
    }

    #[test]
    fn resolves_operator_metric_labels() {
        let kinds = vec![
            kind("", "v1", "Pod", true),
            kind("cert-manager.io", "v1", "Certificate", true),
            kind("helm.toolkit.fluxcd.io", "v2", "HelmRelease", true),
            kind("external-secrets.io", "v1", "ExternalSecret", true),
            kind("postgresql.cnpg.io", "v1", "Cluster", true),
            kind(
                "kopiur.home-operations.com",
                "v1alpha1",
                "ClusterRepository",
                false,
            ),
            kind("example.io", "v1", "Widget", true),
        ];
        let resolve = |labels: &[(&str, &str)]| {
            let labels = labels
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect();
            resolve_targets(&labels, &kinds)
                .into_iter()
                .map(|target| {
                    format!(
                        "{} {}/{}",
                        target.kind,
                        target.namespace.unwrap_or_default(),
                        target.name
                    )
                })
                .collect::<Vec<_>>()
        };

        let cases: &[(&[(&str, &str)], &[&str])] = &[
            (
                &[
                    ("alertname", "CertManagerCertNotReady"),
                    ("name", "web"),
                    ("exported_namespace", "apps"),
                    ("namespace", "cert-manager"),
                ],
                &["Certificate apps/web"],
            ),
            (
                &[
                    ("alertname", "FluxResourceNotReady"),
                    ("kind", "HelmRelease"),
                    ("name", "podinfo"),
                    ("exported_namespace", "apps"),
                    ("namespace", "flux-system"),
                ],
                &["HelmRelease apps/podinfo"],
            ),
            (
                &[
                    ("alertname", "ExternalSecretSyncError"),
                    ("name", "db"),
                    ("namespace", "apps"),
                ],
                &["ExternalSecret apps/db"],
            ),
            (
                &[
                    ("alertname", "PostgresDown"),
                    ("cluster", "postgres"),
                    ("namespace", "databases"),
                    ("job", "databases/postgres"),
                ],
                &["Cluster databases/postgres"],
            ),
            (
                &[
                    ("alertname", "KopiurRepositoryNotReady"),
                    ("kind", "ClusterRepository"),
                    ("name", "tank"),
                ],
                &["ClusterRepository /tank"],
            ),
            // A Kubernetes cluster label, an unrelated kind and a bare name
            // must not produce a link.
            (
                &[
                    ("alertname", "KubeApiDown"),
                    ("cluster", "production"),
                    ("namespace", "default"),
                    ("job", "apiserver"),
                ],
                &[],
            ),
            (
                &[("kind", "Widget"), ("name", "a"), ("namespace", "b")],
                &[],
            ),
            (&[("alertname", "Other"), ("name", "a")], &[]),
        ];
        for (labels, expected) in cases {
            assert_eq!(resolve(labels), *expected, "{labels:?}");
        }
    }

    #[test]
    fn ceph_alerts_link_to_the_cluster_in_their_namespace() {
        let cluster = |namespace: &str| AlertResourceTarget {
            key: "ceph.rook.io/v1/CephCluster".into(),
            kind: "CephCluster".into(),
            namespace: Some(namespace.into()),
            name: format!("{namespace}-main"),
        };
        let clusters = [cluster("rook-ceph"), cluster("rook-two")];
        let ceph = |label: &str, value: &str| {
            alert(
                "CephOSDDown",
                HashMap::from([(label.to_string(), value.to_string())]),
            )
        };
        let name = |alert: &FiringAlert, clusters: &[AlertResourceTarget]| {
            ceph_cluster_target(alert, clusters).map(|target| target.name)
        };
        assert_eq!(
            name(&ceph("cluster", "rook-two"), &clusters).as_deref(),
            Some("rook-two-main")
        );
        assert_eq!(name(&ceph("severity", "critical"), &clusters), None);
        assert_eq!(
            name(&ceph("severity", "critical"), &clusters[..1]).as_deref(),
            Some("rook-ceph-main")
        );
        assert_eq!(
            name(&alert("PodDown", HashMap::new()), &clusters[..1]),
            None
        );
    }

    #[test]
    fn links_alerts_to_compatible_prometheus_rules() {
        let rule_kind = kind("monitoring.coreos.com", "v1", "PrometheusRule", true);
        let api_resource = ApiResource::from_gvk(&GroupVersionKind::gvk(
            "monitoring.coreos.com",
            "v1",
            "PrometheusRule",
        ));
        let mut object = DynamicObject::new("workload-rules", &api_resource);
        object.metadata.namespace = Some("monitoring".into());
        object.data = serde_json::json!({
            "spec": { "groups": [{ "rules": [
                { "alert": "ApiDown", "labels": { "severity": "critical" } },
                { "record": "api:requests:rate", "expr": "vector(0)" }
            ] }] }
        });
        let mut other = DynamicObject::new("warning-rules", &api_resource);
        other.metadata.namespace = Some("monitoring".into());
        other.data = serde_json::json!({
            "spec": { "groups": [{ "rules": [
                { "alert": "ApiDown", "labels": { "severity": "warning" } }
            ] }] }
        });
        let definitions = rule_definitions(&[object, other], &rule_kind);

        let critical = alert(
            "ApiDown",
            HashMap::from([("severity".into(), "critical".into())]),
        );
        let targets = matching_rule_targets(&critical, &definitions);

        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].name, "workload-rules");
        assert!(matching_rule_targets(&alert("Other", HashMap::new()), &definitions).is_empty());
    }
}
