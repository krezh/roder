//! Core / storage / networking / autoscaling / policy row projectors, plus the
//! generic status-only fallback.

use roder_core::{csr_state, CsrState, RowStatus};
use serde_json::Value;

use crate::metrics::{parse_quantity, PvcUsage};

use super::accessors::{data_count, int_at, intstr_at, str_at};
use super::format::{
    endpoints_summary, hpa_targets, human_bytes, items, selector_summary, short_access_mode,
    strings,
};
use super::status::{
    cond_to_status, condition_is, condition_message, condition_reason, condition_status,
    status_generation_is_stale,
};

pub(crate) fn namespace_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let phase = str_at(data, &["status", "phase"]).unwrap_or_default();
    let st = if phase == "Active" {
        RowStatus::Ok
    } else {
        RowStatus::Warn
    };
    (vec![phase], st)
}

pub(crate) fn pvc_cells(data: &Value, usage: Option<PvcUsage>) -> (Vec<String>, RowStatus) {
    let phase = str_at(data, &["status", "phase"]).unwrap_or_default();
    // The "total" should match the user's mental model: what the PVC was
    // requested for, or what was actually provisioned (status.capacity). We do
    // NOT use kubelet's `capacityBytes` here because that reports the
    // filesystem capacity, which is smaller than the volume by reserved
    // blocks (typically 5%), the journal, and inode tables — so a 150Gi
    // volume would render as "146.6Gi" and confuse the user.
    let total_str = str_at(data, &["status", "capacity", "storage"])
        .or_else(|| str_at(data, &["spec", "resources", "requests", "storage"]))
        .unwrap_or_default();
    let total_bytes = crate::metrics::parse_mem(&total_str);

    // A PVC is "in use" iff kubelet's volume scan saw a pvcRef for it — which
    // only happens when a pod currently mounts the volume. So presence in the
    // usage map IS the "in use" signal; we render the % cell from `used` and
    // a separate Mount cell from the same presence check.
    let in_use = usage.is_some();
    let (capacity_cell, pct_cell) = match (usage, total_bytes > 0.0) {
        (Some(u), true) if u.used > 0.0 => {
            let pct = (u.used / total_bytes * 100.0).clamp(0.0, 999.0);
            (
                format!("{} / {}", human_bytes(u.used), total_str),
                format!("{pct:.0}%"),
            )
        }
        // Mounted but the filesystem reports no bytes (freshly mounted, or
        // the kubelet doesn't have a snapshot yet): show a placeholder dot.
        (Some(_), _) => (total_str.clone(), "·".to_string()),
        // Not mounted (or no kubelet access): show capacity only.
        _ => (total_str.clone(), String::new()),
    };
    let mount_cell = if in_use { "true" } else { "false" }.to_string();
    let st = match phase.as_str() {
        "Bound" => RowStatus::Ok,
        "Pending" | "" => RowStatus::Pending,
        "Lost" => RowStatus::Error,
        _ => RowStatus::Unknown,
    };
    (vec![phase, capacity_cell, pct_cell, mount_cell], st)
}

pub(crate) fn secret_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let ty = str_at(data, &["type"]).unwrap_or_else(|| "Opaque".into());
    (
        vec![ty, data_count(data, &["data", "stringData"]).to_string()],
        RowStatus::Ok,
    )
}

pub(crate) fn configmap_cells(data: &Value) -> (Vec<String>, RowStatus) {
    (
        vec![data_count(data, &["data", "binaryData"]).to_string()],
        RowStatus::Ok,
    )
}

pub(crate) fn event_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let last_seen = str_at(data, &["eventTime"])
        .or_else(|| str_at(data, &["series", "lastObservedTime"]))
        .or_else(|| str_at(data, &["lastTimestamp"]))
        .or_else(|| str_at(data, &["firstTimestamp"]))
        .or_else(|| str_at(data, &["metadata", "creationTimestamp"]))
        .unwrap_or_default();
    let type_ = str_at(data, &["type"]).unwrap_or_default();
    let reason = str_at(data, &["reason"]).unwrap_or_default();
    let kind = str_at(data, &["involvedObject", "kind"]).unwrap_or_default();
    let name = str_at(data, &["involvedObject", "name"]).unwrap_or_default();
    let object = match (kind.is_empty(), name.is_empty()) {
        (false, false) => format!("{kind}/{name}"),
        (_, false) => name,
        _ => String::new(),
    };
    let message = str_at(data, &["message"]).unwrap_or_default();
    let status = match type_.as_str() {
        "Normal" => RowStatus::Ok,
        "Warning" => RowStatus::Warn,
        _ => RowStatus::Unknown,
    };
    (vec![last_seen, type_, reason, object, message], status)
}

pub(crate) fn endpoints_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let summary = endpoints_summary(data);
    let status = if summary.is_empty() {
        RowStatus::Error
    } else {
        RowStatus::Ok
    };
    (vec![summary], status)
}

pub(crate) fn service_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let ty = str_at(data, &["spec", "type"]).unwrap_or_else(|| "ClusterIP".into());
    let cluster_ip = str_at(data, &["spec", "clusterIP"]).unwrap_or_default();
    let status = if ty == "LoadBalancer" && load_balancer_addresses(data).is_empty() {
        RowStatus::Pending
    } else {
        RowStatus::Ok
    };
    (vec![ty, cluster_ip], status)
}

pub(crate) fn node_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let ready = condition_status(data, "Ready");
    let version = str_at(data, &["status", "nodeInfo", "kubeletVersion"]).unwrap_or_default();
    let cordoned = data
        .get("spec")
        .and_then(|s| s.get("unschedulable"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let label = match (ready.as_deref() == Some("True"), cordoned) {
        (true, true) => "Ready,SchedulingDisabled".to_string(),
        (true, false) => "Ready".to_string(),
        (false, true) => "NotReady,SchedulingDisabled".to_string(),
        (false, false) => "NotReady".to_string(),
    };
    // Cordoned overrides the Ready-derived status so the context menu can key
    // off `RowStatus::Warn` to decide which of Cordon/Uncordon to show — the
    // same convention already used for Flux's suspended state.
    let status = if cordoned {
        RowStatus::Warn
    } else {
        cond_to_status(ready.as_deref())
    };
    (vec![label, version], status)
}

pub(crate) fn pv_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let cap = str_at(data, &["spec", "capacity", "storage"]).unwrap_or_default();
    let modes = data
        .get("spec")
        .and_then(|s| s.get("accessModes"))
        .and_then(|a| a.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(short_access_mode)
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default();
    let reclaim = str_at(data, &["spec", "persistentVolumeReclaimPolicy"]).unwrap_or_default();
    let phase = str_at(data, &["status", "phase"]).unwrap_or_default();
    let claim = match (
        str_at(data, &["spec", "claimRef", "namespace"]),
        str_at(data, &["spec", "claimRef", "name"]),
    ) {
        (Some(ns), Some(n)) => format!("{ns}/{n}"),
        (None, Some(n)) => n,
        _ => String::new(),
    };
    let sc = str_at(data, &["spec", "storageClassName"]).unwrap_or_default();
    let st = match phase.as_str() {
        "Bound" => RowStatus::Ok,
        "Available" => RowStatus::Pending,
        "Released" => RowStatus::Warn,
        "Failed" => RowStatus::Error,
        _ => RowStatus::Unknown,
    };
    (vec![cap, modes, reclaim, phase, claim, sc], st)
}

pub(crate) fn storageclass_cells(data: &Value) -> (Vec<String>, RowStatus) {
    // StorageClass carries these at the top level, not under spec.
    let provisioner = str_at(data, &["provisioner"]).unwrap_or_default();
    let reclaim = str_at(data, &["reclaimPolicy"]).unwrap_or_else(|| "Delete".into());
    let binding = str_at(data, &["volumeBindingMode"]).unwrap_or_else(|| "Immediate".into());
    let expandable = data
        .get("allowVolumeExpansion")
        .and_then(|b| b.as_bool())
        .unwrap_or(false);
    (
        vec![provisioner, reclaim, binding, expandable.to_string()],
        RowStatus::Ok,
    )
}

pub(crate) fn volumeattachment_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let attacher = str_at(data, &["spec", "attacher"]).unwrap_or_default();
    let volume = str_at(data, &["spec", "source", "persistentVolumeName"]).unwrap_or_default();
    let node = str_at(data, &["spec", "nodeName"]).unwrap_or_default();
    let attached = data
        .pointer("/status/attached")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let attach_error = str_at(data, &["status", "attachError", "message"]).unwrap_or_default();
    let detach_error = str_at(data, &["status", "detachError", "message"]).unwrap_or_default();
    let has_error = ["/status/attachError", "/status/detachError"]
        .into_iter()
        .any(|path| data.pointer(path).is_some_and(|error| !error.is_null()));
    let status = if has_error {
        RowStatus::Error
    } else if attached {
        RowStatus::Ok
    } else {
        RowStatus::Pending
    };

    (
        vec![
            attacher,
            volume,
            node,
            attached.to_string(),
            attach_error,
            detach_error,
        ],
        status,
    )
}

pub(crate) fn endpointslice_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let addr_type = str_at(data, &["addressType"]).unwrap_or_default();
    let endpoint_values = data.get("endpoints").and_then(|e| e.as_array());
    let has_ready_endpoint = endpoint_values.is_some_and(|endpoints| {
        endpoints.iter().any(|endpoint| {
            let has_address = endpoint
                .get("addresses")
                .and_then(Value::as_array)
                .is_some_and(|addresses| !addresses.is_empty());
            let ready = endpoint
                .pointer("/conditions/ready")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            has_address && ready
        })
    });
    let endpoints = endpoint_values
        .map(|a| {
            a.iter()
                .flat_map(|e| {
                    e.get("addresses")
                        .and_then(|x| x.as_array())
                        .map(|v| {
                            v.iter()
                                .filter_map(|s| s.as_str())
                                .map(String::from)
                                .collect()
                        })
                        .unwrap_or_else(Vec::new)
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let ports = data
        .get("ports")
        .and_then(|p| p.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|p| p.get("port").and_then(|v| v.as_i64()))
                .map(|p| p.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let status = if has_ready_endpoint {
        RowStatus::Ok
    } else {
        RowStatus::Error
    };
    (vec![addr_type, endpoints, ports], status)
}

pub(crate) fn ingress_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let class = str_at(data, &["spec", "ingressClassName"]).unwrap_or_default();
    let hosts = data
        .get("spec")
        .and_then(|s| s.get("rules"))
        .and_then(|r| r.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|r| r.get("host").and_then(|v| v.as_str()))
                .map(String::from)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let addresses = load_balancer_addresses(data);
    let address = addresses.join("\n");
    let status = if addresses.is_empty() {
        RowStatus::Pending
    } else {
        RowStatus::Ok
    };
    (vec![class, hosts, address], status)
}

fn load_balancer_addresses(data: &Value) -> Vec<String> {
    data.get("status")
        .and_then(|s| s.get("loadBalancer"))
        .and_then(|l| l.get("ingress"))
        .and_then(|i| i.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| {
                    x.get("ip")
                        .and_then(|v| v.as_str())
                        .or_else(|| x.get("hostname").and_then(|v| v.as_str()))
                        .filter(|address| !address.is_empty())
                })
                .map(String::from)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

pub(crate) fn hpa_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let kind = str_at(data, &["spec", "scaleTargetRef", "kind"]).unwrap_or_default();
    let name = str_at(data, &["spec", "scaleTargetRef", "name"]).unwrap_or_default();
    let reference = if kind.is_empty() {
        name
    } else {
        format!("{kind}/{name}")
    };
    let min = int_at(data, &["spec", "minReplicas"]).unwrap_or(1);
    let max = int_at(data, &["spec", "maxReplicas"]).unwrap_or(0);
    let current = int_at(data, &["status", "currentReplicas"]).unwrap_or(0);
    let targets = hpa_targets(data);
    let st = if status_generation_is_stale(data) {
        RowStatus::Pending
    } else {
        let able = condition_status(data, "AbleToScale");
        let active = condition_status(data, "ScalingActive");
        let limited = condition_status(data, "ScalingLimited");
        match (able.as_deref(), active.as_deref(), limited.as_deref()) {
            (Some("False"), _, _) | (_, Some("False"), _) => RowStatus::Error,
            (Some("True"), Some("True"), Some("True")) => RowStatus::Warn,
            (Some("True"), Some("True"), Some("False")) => RowStatus::Ok,
            _ => RowStatus::Pending,
        }
    };
    (
        vec![
            reference,
            targets,
            min.to_string(),
            max.to_string(),
            current.to_string(),
        ],
        st,
    )
}

pub(crate) fn pdb_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let min = intstr_at(data, &["spec", "minAvailable"]).unwrap_or_else(|| "N/A".into());
    let max = intstr_at(data, &["spec", "maxUnavailable"]).unwrap_or_else(|| "N/A".into());
    let allowed = int_at(data, &["status", "disruptionsAllowed"]);
    let current = int_at(data, &["status", "currentHealthy"]);
    let desired = int_at(data, &["status", "desiredHealthy"]);
    let condition = condition_status(data, "DisruptionAllowed");
    let st = if status_generation_is_stale(data) {
        RowStatus::Pending
    } else if condition_reason(data, "DisruptionAllowed").as_deref() == Some("SyncFailed")
        || current
            .zip(desired)
            .is_some_and(|(current, desired)| current < desired)
    {
        RowStatus::Error
    } else {
        match (condition.as_deref(), allowed, current, desired) {
            (Some("True"), Some(allowed), _, _) if allowed > 0 => RowStatus::Ok,
            (Some("True" | "False"), Some(0), Some(_), Some(_)) => RowStatus::Warn,
            (None, Some(allowed), Some(_), Some(_)) if allowed > 0 => RowStatus::Ok,
            (Some("Unknown"), _, _, _) | (None, None, _, _) => RowStatus::Pending,
            _ => RowStatus::Pending,
        }
    };
    (vec![min, max, allowed.unwrap_or_default().to_string()], st)
}

/// Only undecided requests are `Pending`: the action menus rely on that to offer
/// approve and deny.
pub(crate) fn csr_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let state = csr_state(data);
    let st = match state {
        CsrState::Pending => RowStatus::Pending,
        CsrState::Approved | CsrState::Issued => RowStatus::Ok,
        CsrState::Denied | CsrState::Failed => RowStatus::Error,
    };
    (vec![state.label().to_string()], st)
}

/// One line per rule: who may connect, and on which ports. A direction the policy
/// doesn't isolate is left empty; an isolated one without rules denies everything.
pub(crate) fn k8s_network_policy_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let types = strings(data.pointer("/spec/policyTypes"));
    let isolates = |direction: &str, rules: &str| match types.is_empty() {
        true => direction == "Ingress" || data.pointer(rules).is_some(),
        false => types.iter().any(|type_| type_ == direction),
    };
    let summarize = |direction: &str, rules_path: &str, peers_key: &str| {
        if !isolates(direction, rules_path) {
            return String::new();
        }
        let rules = items(data.pointer(rules_path))
            .map(|rule| {
                let peers = items(rule.get(peers_key))
                    .map(network_peer)
                    .collect::<Vec<_>>();
                let ports = items(rule.get("ports"))
                    .map(network_port)
                    .collect::<Vec<_>>();
                let peers = if peers.is_empty() {
                    "anyone".to_string()
                } else {
                    peers.join(" or ")
                };
                if ports.is_empty() {
                    peers
                } else {
                    format!("{peers} on {}", ports.join(", "))
                }
            })
            .collect::<Vec<_>>();
        if rules.is_empty() {
            "deny all".to_string()
        } else {
            rules.join("\n")
        }
    };
    (
        vec![
            summarize("Ingress", "/spec/ingress", "from"),
            summarize("Egress", "/spec/egress", "to"),
        ],
        RowStatus::Ok,
    )
}

fn network_peer(peer: &Value) -> String {
    if let Some(cidr) = str_at(peer, &["ipBlock", "cidr"]) {
        let except = strings(peer.pointer("/ipBlock/except"));
        return if except.is_empty() {
            cidr
        } else {
            format!("{cidr} except {}", except.join(", "))
        };
    }
    let selector = |key: &str, scope: &str| {
        peer.get(key)
            .map(|selector| format!("{scope} {}", selector_summary(Some(selector)).join(", ")))
    };
    [
        selector("namespaceSelector", "namespaces"),
        selector("podSelector", "pods"),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" + ")
}

fn network_port(port: &Value) -> String {
    let protocol = str_at(port, &["protocol"]).unwrap_or_else(|| "TCP".to_string());
    match (intstr_at(port, &["port"]), int_at(port, &["endPort"])) {
        (Some(first), Some(last)) => format!("{first}-{last}/{protocol}"),
        (Some(port), None) => format!("{port}/{protocol}"),
        (None, _) => protocol,
    }
}

/// A CRD serves its kind once its names are accepted and it is Established.
pub(crate) fn crd_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let row = |state: &str, message: String, status| (vec![state.to_string(), message], status);
    let message = |type_| condition_message(data, type_).unwrap_or_default();

    if condition_is(data, "Terminating", "True") {
        return row("Terminating", message("Terminating"), RowStatus::Pending);
    }
    if condition_is(data, "NamesAccepted", "False") {
        return row("NamesConflict", message("NamesAccepted"), RowStatus::Error);
    }
    if condition_is(data, "NonStructuralSchema", "True") {
        return row(
            "NonStructuralSchema",
            message("NonStructuralSchema"),
            RowStatus::Warn,
        );
    }
    if !condition_is(data, "Established", "True") {
        return row("Pending", message("Established"), RowStatus::Pending);
    }

    let versions = |path: &str| {
        data.pointer(path)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
    };
    let served = versions("/spec/versions")
        .filter(|version| version.get("served").and_then(Value::as_bool) == Some(true))
        .filter_map(|version| version.get("name").and_then(Value::as_str))
        .collect::<Vec<_>>();
    if served.is_empty() {
        return row(
            "NotServed",
            "No version is served".to_string(),
            RowStatus::Warn,
        );
    }
    let unserved = versions("/status/storedVersions")
        .filter_map(Value::as_str)
        .filter(|stored| !served.contains(stored))
        .collect::<Vec<_>>();
    let message = if unserved.is_empty() {
        String::new()
    } else {
        format!("Stored but not served: {}", unserved.join(", "))
    };
    row("Established", message, RowStatus::Ok)
}

/// Percentage of a quota at which its row turns to a warning.
const QUOTA_WARN_PERCENT: f64 = 90.0;

/// Summarise a ResourceQuota by its fullest resource, since that is the one
/// that will start rejecting new objects first. Limits of zero forbid a
/// resource outright rather than filling up, so they don't count.
pub(crate) fn resource_quota_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let Some(hard) = data.pointer("/status/hard").and_then(Value::as_object) else {
        return (vec!["n/a".into(), String::new()], RowStatus::Pending);
    };
    let fullest = hard
        .iter()
        .filter_map(|(resource, limit)| {
            let limit = limit.as_str()?;
            let used = data
                .pointer("/status/used")
                .and_then(|used| used.get(resource))
                .and_then(Value::as_str)
                .unwrap_or("0");
            let maximum = parse_quantity(limit).filter(|maximum| *maximum > 0.0)?;
            let percent = parse_quantity(used)? / maximum * 100.0;
            Some((percent, format!("{resource} {used}/{limit}")))
        })
        .max_by(|(left, _), (right, _)| left.total_cmp(right));
    let Some((percent, label)) = fullest else {
        return (vec!["n/a".into(), String::new()], RowStatus::Ok);
    };
    let st = if percent >= 100.0 {
        RowStatus::Error
    } else if percent >= QUOTA_WARN_PERCENT {
        RowStatus::Warn
    } else {
        RowStatus::Ok
    };
    // Rounded down so that 100 always means the limit has been reached.
    let percent = percent.clamp(0.0, 999.0).floor();
    (vec![format!("{percent:.0}"), label], st)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn network_policy_lists_peers_ports_and_isolation() {
        let policy = json!({"spec": {
            "policyTypes": ["Ingress", "Egress"],
            "ingress": [
                {
                    "from": [
                        {
                            "namespaceSelector": {"matchLabels": {"team": "web"}},
                            "podSelector": {}
                        },
                        {"ipBlock": {"cidr": "10.0.0.0/8", "except": ["10.1.0.0/16"]}}
                    ],
                    "ports": [{"port": 80}, {"port": 8000, "endPort": 8100, "protocol": "UDP"}]
                },
                {"ports": [{"port": "metrics", "protocol": "TCP"}]}
            ]
        }});
        let (cells, status) = k8s_network_policy_cells(&policy);
        assert_eq!(
            cells,
            [
                "namespaces team=web + pods everything or 10.0.0.0/8 except 10.1.0.0/16 \
                 on 80/TCP, 8000-8100/UDP\nanyone on metrics/TCP",
                "deny all"
            ]
        );
        assert_eq!(status, RowStatus::Ok);

        let implicit = json!({"spec": {"ingress": [{}]}});
        assert_eq!(k8s_network_policy_cells(&implicit).0, ["anyone", ""]);
    }

    #[test]
    fn crd_status_covers_naming_termination_and_served_versions() {
        let crd = |conditions: Value, served: bool, stored: Value| {
            json!({
                "spec": {"versions": [
                    {"name": "v1", "served": served},
                    {"name": "v1alpha1", "served": false}
                ]},
                "status": {"conditions": conditions, "storedVersions": stored}
            })
        };
        let condition =
            |type_: &str, status: &str| json!({"type": type_, "status": status, "message": "why"});
        let established = json!([
            condition("NamesAccepted", "True"),
            condition("Established", "True")
        ]);
        let cases = [
            (
                crd(established.clone(), true, json!(["v1"])),
                ["Established", ""],
                RowStatus::Ok,
            ),
            (
                crd(established.clone(), true, json!(["v1alpha1", "v1"])),
                ["Established", "Stored but not served: v1alpha1"],
                RowStatus::Ok,
            ),
            (
                crd(established, false, json!(["v1"])),
                ["NotServed", "No version is served"],
                RowStatus::Warn,
            ),
            (
                crd(
                    json!([condition("NamesAccepted", "False")]),
                    true,
                    json!([]),
                ),
                ["NamesConflict", "why"],
                RowStatus::Error,
            ),
            (
                crd(json!([condition("Terminating", "True")]), true, json!([])),
                ["Terminating", "why"],
                RowStatus::Pending,
            ),
            (
                crd(json!([]), true, json!([])),
                ["Pending", ""],
                RowStatus::Pending,
            ),
        ];
        for (data, expected, health) in cases {
            let (cells, status) = crd_cells(&data);
            assert_eq!(cells, expected, "{data}");
            assert_eq!(status, health, "{data}");
        }
    }

    #[test]
    fn resource_quota_reports_its_fullest_resource() {
        let quota = |hard: Value, used: Value| {
            resource_quota_cells(&json!({"status": {"hard": hard, "used": used}}))
        };
        let cells = |percent: &str, label: &str| vec![percent.to_string(), label.to_string()];

        assert_eq!(
            quota(
                json!({"pods": "1k", "requests.cpu": "2", "requests.memory": "4Gi"}),
                json!({"pods": "3", "requests.cpu": "1500m", "requests.memory": "1Gi"})
            ),
            (cells("75", "requests.cpu 1500m/2"), RowStatus::Ok)
        );
        assert_eq!(
            quota(json!({"pods": "10"}), json!({"pods": "9"})),
            (cells("90", "pods 9/10"), RowStatus::Warn)
        );
        assert_eq!(
            quota(json!({"pods": "1k"}), json!({"pods": "999"})),
            (cells("99", "pods 999/1k"), RowStatus::Warn)
        );
        assert_eq!(
            quota(json!({"pods": "10"}), json!({"pods": "12"})),
            (cells("120", "pods 12/10"), RowStatus::Error)
        );
        assert_eq!(
            quota(json!({"services.loadbalancers": "0"}), json!({})),
            (cells("n/a", ""), RowStatus::Ok)
        );
        assert_eq!(
            resource_quota_cells(&json!({"spec": {"hard": {"pods": "10"}}})),
            (cells("n/a", ""), RowStatus::Pending)
        );
    }

    #[test]
    fn uncovered_core_projectors_preserve_cells_and_health() {
        assert_eq!(
            namespace_cells(&json!({"status": {"phase": "Active"}})),
            (vec!["Active".to_string()], RowStatus::Ok)
        );
        assert_eq!(
            namespace_cells(&json!({"status": {"phase": "Terminating"}})).1,
            RowStatus::Warn
        );

        assert_eq!(
            secret_cells(&json!({
                "data": {"token": "encoded"},
                "stringData": {"username": "admin", "password": "secret"}
            })),
            (vec!["Opaque".to_string(), "3".to_string()], RowStatus::Ok)
        );
        assert_eq!(
            configmap_cells(&json!({
                "data": {"config": "value"},
                "binaryData": {"archive": "encoded"}
            }))
            .0,
            vec!["2".to_string()]
        );

        assert_eq!(
            node_cells(&json!({
                "spec": {"unschedulable": true},
                "status": {
                    "conditions": [{"type": "Ready", "status": "True"}],
                    "nodeInfo": {"kubeletVersion": "v1.35.0"}
                }
            })),
            (
                vec![
                    "Ready,SchedulingDisabled".to_string(),
                    "v1.35.0".to_string()
                ],
                RowStatus::Warn
            )
        );

        let volume = json!({
            "spec": {
                "capacity": {"storage": "10Gi"},
                "accessModes": ["ReadWriteOnce", "ReadOnlyMany"],
                "persistentVolumeReclaimPolicy": "Retain",
                "claimRef": {"namespace": "default", "name": "data"},
                "storageClassName": "fast"
            },
            "status": {"phase": "Released"}
        });
        assert_eq!(
            pv_cells(&volume),
            (
                vec![
                    "10Gi".to_string(),
                    "RWO,ROX".to_string(),
                    "Retain".to_string(),
                    "Released".to_string(),
                    "default/data".to_string(),
                    "fast".to_string()
                ],
                RowStatus::Warn
            )
        );
        assert_eq!(
            pv_cells(&json!({"status": {"phase": "Failed"}})).1,
            RowStatus::Error
        );

        assert_eq!(
            storageclass_cells(&json!({"provisioner": "csi.example.com"})),
            (
                vec![
                    "csi.example.com".to_string(),
                    "Delete".to_string(),
                    "Immediate".to_string(),
                    "false".to_string()
                ],
                RowStatus::Ok
            )
        );
    }

    #[test]
    fn endpoints_require_a_ready_address() {
        let cases = [
            (json!({}), RowStatus::Error),
            (
                json!({"subsets": [{"notReadyAddresses": [{"ip": "10.0.0.1"}]}]}),
                RowStatus::Error,
            ),
            (
                json!({"subsets": [{"addresses": [{"ip": "10.0.0.1"}]}]}),
                RowStatus::Ok,
            ),
        ];

        for (data, expected) in cases {
            assert_eq!(endpoints_cells(&data).1, expected, "{data}");
        }
    }

    #[test]
    fn event_type_drives_health() {
        for (type_, expected) in [
            ("Normal", RowStatus::Ok),
            ("Warning", RowStatus::Warn),
            ("Unexpected", RowStatus::Unknown),
        ] {
            assert_eq!(event_cells(&json!({"type": type_})).1, expected, "{type_}");
        }
    }

    #[test]
    fn event_last_seen_prefers_the_latest_observation() {
        let (cells, _) = event_cells(&json!({
            "eventTime": "2026-09-10T10:00:00Z",
            "lastTimestamp": "2026-09-10T09:00:00Z"
        }));
        assert_eq!(cells[0], "2026-09-10T10:00:00Z");
    }

    #[test]
    fn endpoint_slices_follow_ready_condition_semantics() {
        let cases = [
            (json!({}), RowStatus::Error),
            (
                json!({"endpoints": [{
                    "addresses": ["10.0.0.1"],
                    "conditions": {"ready": false}
                }]}),
                RowStatus::Error,
            ),
            (
                json!({"endpoints": [{"conditions": {"ready": true}}]}),
                RowStatus::Error,
            ),
            (
                json!({"endpoints": [{"addresses": ["10.0.0.1"]}]}),
                RowStatus::Ok,
            ),
            (
                json!({"endpoints": [{
                    "addresses": ["10.0.0.1"],
                    "conditions": {"ready": true}
                }]}),
                RowStatus::Ok,
            ),
        ];

        for (data, expected) in cases {
            assert_eq!(endpointslice_cells(&data).1, expected, "{data}");
        }
    }

    #[test]
    fn pvc_phase_drives_health() {
        let cases = [
            ("Bound", RowStatus::Ok),
            ("Pending", RowStatus::Pending),
            ("Lost", RowStatus::Error),
            ("Unexpected", RowStatus::Unknown),
        ];

        for (phase, expected) in cases {
            let data = json!({"status": {"phase": phase}});
            assert_eq!(pvc_cells(&data, None).1, expected, "{phase}");
        }
        assert_eq!(pvc_cells(&json!({}), None).1, RowStatus::Pending);
    }

    #[test]
    fn volume_attachment_health_surfaces_controller_errors() {
        let attached = json!({
            "spec": {
                "attacher": "csi.example.com",
                "source": {"persistentVolumeName": "pv-data"},
                "nodeName": "worker-1"
            },
            "status": {"attached": true}
        });
        assert_eq!(
            volumeattachment_cells(&attached),
            (
                vec![
                    "csi.example.com".to_string(),
                    "pv-data".to_string(),
                    "worker-1".to_string(),
                    "true".to_string(),
                    String::new(),
                    String::new(),
                ],
                RowStatus::Ok
            )
        );

        for (field, message) in [
            ("attachError", "attach timed out"),
            ("detachError", "detach timed out"),
        ] {
            let mut failed = attached.clone();
            failed["status"][field] = json!({"message": message});
            let (cells, status) = volumeattachment_cells(&failed);
            assert_eq!(status, RowStatus::Error);
            assert!(cells.iter().any(|cell| cell == message));
        }

        assert_eq!(
            volumeattachment_cells(&json!({"status": {"attached": false}})).1,
            RowStatus::Pending
        );
        assert_eq!(volumeattachment_cells(&json!({})).1, RowStatus::Pending);
    }

    #[test]
    fn load_balancers_are_pending_until_they_have_an_address() {
        let pending_service = json!({"spec": {"type": "LoadBalancer"}});
        let ready_service = json!({
            "spec": {"type": "LoadBalancer"},
            "status": {"loadBalancer": {"ingress": [{"hostname": "lb.example.com"}]}}
        });
        assert_eq!(service_cells(&pending_service).1, RowStatus::Pending);
        assert_eq!(service_cells(&ready_service).1, RowStatus::Ok);
        assert_eq!(service_cells(&json!({})).1, RowStatus::Ok);

        assert_eq!(ingress_cells(&json!({})).1, RowStatus::Pending);
        assert_eq!(
            ingress_cells(&json!({
                "status": {"loadBalancer": {"ingress": [{"ip": "10.0.0.1"}]}}
            }))
            .1,
            RowStatus::Ok
        );
    }

    #[test]
    fn hpa_health_follows_controller_conditions() {
        let conditions = |able: &str, active: &str, limited: &str| {
            json!({"status": {"conditions": [
                {"type": "AbleToScale", "status": able},
                {"type": "ScalingActive", "status": active},
                {"type": "ScalingLimited", "status": limited}
            ]}})
        };
        let cases = [
            (conditions("True", "True", "False"), RowStatus::Ok),
            (conditions("True", "True", "True"), RowStatus::Warn),
            (conditions("False", "True", "False"), RowStatus::Error),
            (conditions("True", "False", "False"), RowStatus::Error),
            (conditions("Unknown", "True", "False"), RowStatus::Pending),
            (json!({}), RowStatus::Pending),
            (
                json!({
                    "metadata": {"generation": 2},
                    "status": {"observedGeneration": 1}
                }),
                RowStatus::Pending,
            ),
        ];

        for (data, expected) in cases {
            assert_eq!(hpa_cells(&data).1, expected, "{data}");
        }
    }

    #[test]
    fn pdb_health_distinguishes_violations_from_blocked_disruptions() {
        let cases = [
            (
                json!({"status": {
                    "currentHealthy": 3,
                    "desiredHealthy": 2,
                    "disruptionsAllowed": 1,
                    "conditions": [{"type": "DisruptionAllowed", "status": "True"}]
                }}),
                RowStatus::Ok,
            ),
            (
                json!({"status": {
                    "currentHealthy": 2,
                    "desiredHealthy": 2,
                    "disruptionsAllowed": 0,
                    "conditions": [{"type": "DisruptionAllowed", "status": "False"}]
                }}),
                RowStatus::Warn,
            ),
            (
                json!({"status": {
                    "currentHealthy": 1,
                    "desiredHealthy": 2,
                    "disruptionsAllowed": 0,
                    "conditions": [{"type": "DisruptionAllowed", "status": "False"}]
                }}),
                RowStatus::Error,
            ),
            (
                json!({"status": {
                    "conditions": [{
                        "type": "DisruptionAllowed",
                        "status": "False",
                        "reason": "SyncFailed"
                    }]
                }}),
                RowStatus::Error,
            ),
            (json!({}), RowStatus::Pending),
        ];

        for (data, expected) in cases {
            assert_eq!(pdb_cells(&data).1, expected, "{data}");
        }
    }
}
