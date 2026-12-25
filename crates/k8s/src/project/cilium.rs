//! Cilium row projectors: LoadBalancer IP pools and the BGP control plane.

use roder_core::RowStatus;
use serde_json::Value;

use super::accessors::{int_at, str_at};
use super::status::{condition_is, condition_message, condition_reason, condition_status};

/// Every BGP instance's peers, from `spec` (configured) or `status` (observed).
fn bgp_peers<'a>(data: &'a Value, section: &str) -> impl Iterator<Item = &'a Value> {
    items(
        data.get(section)
            .and_then(|value| value.get("bgpInstances")),
    )
    .flat_map(|instance| items(instance.get("peers")))
}

fn items(value: Option<&Value>) -> impl Iterator<Item = &Value> {
    value.and_then(Value::as_array).into_iter().flatten()
}

/// The first problem condition that is True, as (reason, message).
fn bgp_problem(data: &Value, types: &[&str]) -> Option<(String, String)> {
    let type_ = types
        .iter()
        .find(|type_| condition_is(data, type_, "True"))?;
    Some((
        condition_reason(data, type_).unwrap_or_else(|| (*type_).to_string()),
        condition_message(data, type_).unwrap_or_default(),
    ))
}

pub(crate) fn bgp_cluster_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let peers = bgp_peers(data, "spec")
        .filter_map(|peer| peer.get("name").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n");
    let observed = data.pointer("/status/conditions").is_some();
    let (state, message, status) = match bgp_problem(
        data,
        &[
            "cilium.io/ConflictingClusterConfig",
            "cilium.io/MissingPeerConfigs",
            "cilium.io/NoMatchingNode",
        ],
    ) {
        Some((reason, message)) => (reason, message, RowStatus::Error),
        None if observed => ("Valid".to_string(), String::new(), RowStatus::Ok),
        None => (String::new(), String::new(), RowStatus::Unknown),
    };
    (vec![peers, state, message], status)
}

pub(crate) fn bgp_node_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let total = bgp_peers(data, "spec").count();
    let mut established = 0;
    let mut received = 0;
    let mut advertised = 0;
    let mut down = Vec::new();
    for peer in bgp_peers(data, "status") {
        let state = str_at(peer, &["peeringState"]).unwrap_or_default();
        if state == "established" {
            established += 1;
        } else {
            let name = str_at(peer, &["name"]).unwrap_or_default();
            down.push(format!("{name}: {state}"));
        }
        for family in items(peer.get("routeCount")) {
            received += int_at(family, &["received"]).unwrap_or(0);
            advertised += int_at(family, &["advertised"]).unwrap_or(0);
        }
    }

    let status = if total == 0 {
        RowStatus::Unknown
    } else if established >= total {
        RowStatus::Ok
    } else if established > 0 {
        RowStatus::Warn
    } else {
        RowStatus::Error
    };
    (
        vec![
            format!("{established}/{total}"),
            received.to_string(),
            advertised.to_string(),
            down.join("\n"),
        ],
        status,
    )
}

pub(crate) fn bgp_peer_config_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let families = items(data.pointer("/spec/families"))
        .map(|family| {
            let part = |key| family.get(key).and_then(Value::as_str).unwrap_or_default();
            format!("{}/{}", part("afi"), part("safi"))
        })
        .collect::<Vec<_>>()
        .join("\n");
    let auth_secret = str_at(data, &["spec", "authSecretRef"]).unwrap_or_default();
    let (message, status) = match bgp_problem(data, &["cilium.io/MissingAuthSecret"]) {
        Some((_, message)) => (message, RowStatus::Error),
        None => (String::new(), RowStatus::Ok),
    };
    (vec![families, auth_secret, message], status)
}

pub(crate) fn load_balancer_pool_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let disabled = data
        .pointer("/spec/disabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let conflicting = condition_status(data, "cilium.io/PoolConflict").unwrap_or_default();
    // Cilium reports the counts as condition messages; IPv6 pools can exceed u64.
    let count = |type_| condition_message(data, type_).unwrap_or_default();
    let available = count("cilium.io/IPsAvailable");
    let used = count("cilium.io/IPsUsed");
    let total = count("cilium.io/IPsTotal");

    let status = if condition_is(data, "cilium.io/PoolConflict", "True") {
        RowStatus::Error
    } else if disabled || available == "0" {
        RowStatus::Warn
    } else if available.is_empty() {
        RowStatus::Pending
    } else {
        RowStatus::Ok
    };
    (
        vec![disabled.to_string(), conflicting, available, used, total],
        status,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pool(disabled: bool, conflict: &str, available: &str) -> Value {
        json!({
            "metadata": {"generation": 1},
            "spec": {"disabled": disabled},
            "status": {"conditions": [
                {"type": "cilium.io/PoolConflict", "status": conflict, "observedGeneration": 1},
                {"type": "cilium.io/IPsTotal", "status": "Unknown", "message": "245"},
                {"type": "cilium.io/IPsAvailable", "status": "Unknown", "message": available},
                {"type": "cilium.io/IPsUsed", "status": "Unknown", "message": "9"}
            ]}
        })
    }

    fn bgp_node(states: &[&str]) -> Value {
        let configured: Vec<_> = (0..states.len())
            .map(|index| json!({"name": format!("peer-{index}")}))
            .collect();
        let observed: Vec<_> = states
            .iter()
            .enumerate()
            .map(|(index, state)| {
                json!({
                    "name": format!("peer-{index}"),
                    "peeringState": state,
                    "routeCount": [{"afi": "ipv4", "received": 8, "advertised": 7}]
                })
            })
            .collect();
        json!({
            "spec": {"bgpInstances": [{"name": "cilium", "peers": configured}]},
            "status": {"bgpInstances": [{"name": "cilium", "peers": observed}]}
        })
    }

    #[test]
    fn bgp_node_counts_established_peers_and_routes() {
        let (cells, status) = bgp_node_cells(&bgp_node(&["established", "active"]));
        assert_eq!(cells, ["1/2", "16", "14", "peer-1: active"]);
        assert_eq!(status, RowStatus::Warn);

        let cases = [
            (bgp_node(&["established"]), RowStatus::Ok),
            (bgp_node(&["idle"]), RowStatus::Error),
            (bgp_node(&[]), RowStatus::Unknown),
        ];
        for (data, expected) in cases {
            assert_eq!(bgp_node_cells(&data).1, expected, "{data}");
        }

        let mut unreported = bgp_node(&["established"]);
        unreported["status"] = json!({});
        assert_eq!(bgp_node_cells(&unreported).0[0], "0/1");
        assert_eq!(bgp_node_cells(&unreported).1, RowStatus::Error);
    }

    #[test]
    fn bgp_problem_conditions_are_errors_when_true() {
        let cluster = |status: &str| {
            json!({
                "spec": {"bgpInstances": [{"peers": [{"name": "router"}]}]},
                "status": {"conditions": [
                    {"type": "cilium.io/ConflictingClusterConfig", "status": "False"},
                    {
                        "type": "cilium.io/MissingPeerConfigs",
                        "status": status,
                        "reason": "MissingPeerConfigs",
                        "message": "l3 not found"
                    }
                ]}
            })
        };
        let (cells, status) = bgp_cluster_cells(&cluster("True"));
        assert_eq!(cells, ["router", "MissingPeerConfigs", "l3 not found"]);
        assert_eq!(status, RowStatus::Error);
        assert_eq!(bgp_cluster_cells(&cluster("False")).1, RowStatus::Ok);

        let peer = |status: &str| {
            json!({
                "spec": {"families": [{"afi": "ipv4", "safi": "unicast"}]},
                "status": {"conditions": [
                    {"type": "cilium.io/MissingAuthSecret", "status": status}
                ]}
            })
        };
        assert_eq!(bgp_peer_config_cells(&peer("False")).0[0], "ipv4/unicast");
        assert_eq!(bgp_peer_config_cells(&peer("False")).1, RowStatus::Ok);
        assert_eq!(bgp_peer_config_cells(&peer("True")).1, RowStatus::Error);
    }

    #[test]
    fn pool_counts_come_from_condition_messages() {
        let (cells, status) = load_balancer_pool_cells(&pool(false, "False", "236"));
        assert_eq!(cells, ["false", "False", "236", "9", "245"]);
        assert_eq!(status, RowStatus::Ok);
    }

    #[test]
    fn pool_health_flags_conflicts_exhaustion_and_disabled_pools() {
        let cases = [
            (pool(false, "True", "236"), RowStatus::Error),
            (pool(false, "False", "0"), RowStatus::Warn),
            (pool(true, "False", "236"), RowStatus::Warn),
            (json!({"spec": {}}), RowStatus::Pending),
        ];
        for (data, expected) in cases {
            assert_eq!(load_balancer_pool_cells(&data).1, expected, "{data}");
        }
    }
}
