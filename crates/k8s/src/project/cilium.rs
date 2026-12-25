//! Cilium row projectors: LoadBalancer IP pools.

use roder_core::RowStatus;
use serde_json::Value;

use super::status::{condition_is, condition_message, condition_status};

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
