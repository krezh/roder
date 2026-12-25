//! Prometheus Operator readiness projections.

use roder_core::RowStatus;
use serde_json::Value;

use super::accessors::{int_at, intstr_at, str_at};
use super::status::{condition, condition_from, status_generation_is_stale};

pub(crate) fn prometheus_cells(data: &Value) -> (Vec<String>, RowStatus) {
    readiness_cells(data, true)
}

pub(crate) fn prometheus_agent_cells(data: &Value) -> (Vec<String>, RowStatus) {
    readiness_cells(data, true)
}

pub(crate) fn alertmanager_cells(data: &Value) -> (Vec<String>, RowStatus) {
    readiness_cells(data, false)
}

pub(crate) fn thanos_ruler_cells(data: &Value) -> (Vec<String>, RowStatus) {
    readiness_cells(data, false)
}

fn readiness_cells(data: &Value, sharded: bool) -> (Vec<String>, RowStatus) {
    let version = str_at(data, &["spec", "version"]).unwrap_or_default();
    let desired = desired_replicas(data, sharded);
    let ready = int_at(data, &["status", "availableReplicas"]).unwrap_or(0);
    let replicas = int_at(data, &["status", "replicas"]);
    let updated = int_at(data, &["status", "updatedReplicas"]);
    let reconciled = condition_value(data, "Reconciled");
    let available = condition_value(data, "Available");
    let paused = data
        .pointer("/status/paused")
        .and_then(Value::as_bool)
        .or_else(|| data.pointer("/spec/paused").and_then(Value::as_bool))
        .unwrap_or(false);
    let status = readiness_status(data, desired, ready, replicas, updated, paused);

    (
        vec![
            version,
            desired.to_string(),
            format!("{ready}/{desired}"),
            reconciled,
            available,
            paused.to_string(),
        ],
        status,
    )
}

pub(crate) fn prometheus_rule_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let groups = items(data.pointer("/spec/groups")).collect::<Vec<_>>();
    let rules = groups
        .iter()
        .flat_map(|group| items(group.get("rules")))
        .collect::<Vec<_>>();
    let alerts = rules
        .iter()
        .filter(|rule| rule.get("alert").is_some())
        .count();
    let (state, message, status) = binding_health(data);
    (
        vec![
            groups.len().to_string(),
            alerts.to_string(),
            (rules.len() - alerts).to_string(),
            state,
            message,
        ],
        status,
    )
}

pub(crate) fn service_monitor_cells(data: &Value) -> (Vec<String>, RowStatus) {
    monitor_cells(data, "/spec/endpoints")
}

pub(crate) fn pod_monitor_cells(data: &Value) -> (Vec<String>, RowStatus) {
    monitor_cells(data, "/spec/podMetricsEndpoints")
}

fn monitor_cells(data: &Value, endpoints_path: &str) -> (Vec<String>, RowStatus) {
    let endpoints = items(data.pointer(endpoints_path)).collect::<Vec<_>>();
    let scraped = endpoints
        .iter()
        .map(|endpoint| {
            let port = str_at(endpoint, &["port"])
                .or_else(|| intstr_at(endpoint, &["targetPort"]))
                .or_else(|| intstr_at(endpoint, &["portNumber"]))
                .unwrap_or_default();
            let path = str_at(endpoint, &["path"]).unwrap_or_else(|| "/metrics".to_string());
            format!("{port}{path}")
        })
        .collect::<Vec<_>>();
    let mut intervals = endpoints
        .iter()
        .filter_map(|endpoint| str_at(endpoint, &["interval"]))
        .collect::<Vec<_>>();
    intervals.dedup();
    target_cells(
        data,
        selector_summary(data.pointer("/spec/selector")),
        scraped,
        intervals.join("\n"),
    )
}

pub(crate) fn probe_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let mut targets = strings(data.pointer("/spec/targets/staticConfig/static"));
    if data.pointer("/spec/targets/ingress").is_some() {
        targets.push(format!(
            "Ingress: {}",
            selector_summary(data.pointer("/spec/targets/ingress/selector")).join(", ")
        ));
    }
    let module = str_at(data, &["spec", "module"]).into_iter().collect();
    let interval = str_at(data, &["spec", "interval"]).unwrap_or_default();
    target_cells(data, targets, module, interval)
}

pub(crate) fn scrape_config_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let mut targets = items(data.pointer("/spec/staticConfigs"))
        .flat_map(|config| strings(config.get("targets")))
        .collect::<Vec<_>>();
    let discovery = data.get("spec").and_then(Value::as_object);
    for (key, value) in discovery.into_iter().flatten() {
        let Some(provider) = key.strip_suffix("SDConfigs") else {
            continue;
        };
        let count = items(Some(value)).count();
        if count > 0 {
            targets.push(format!("{provider} discovery ({count})"));
        }
    }
    let path = str_at(data, &["spec", "metricsPath"]).unwrap_or_else(|| "/metrics".to_string());
    let interval = str_at(data, &["spec", "scrapeInterval"]).unwrap_or_default();
    target_cells(data, targets, vec![path], interval)
}

/// An empty interval means the selecting Prometheus's default applies.
fn target_cells(
    data: &Value,
    targets: Vec<String>,
    endpoints: Vec<String>,
    interval: String,
) -> (Vec<String>, RowStatus) {
    let (state, message, status) = binding_health(data);
    (
        vec![
            targets.join("\n"),
            endpoints.join("\n"),
            interval,
            state,
            message,
        ],
        status,
    )
}

fn selector_summary(selector: Option<&Value>) -> Vec<String> {
    let labels = selector
        .and_then(|selector| selector.get("matchLabels"))
        .and_then(Value::as_object);
    let mut summary = labels
        .into_iter()
        .flatten()
        .map(|(key, value)| format!("{key}={}", value.as_str().unwrap_or_default()))
        .collect::<Vec<_>>();
    let expressions = items(selector.and_then(|selector| selector.get("matchExpressions")));
    summary.extend(expressions.map(|expression| {
        let text = |key| str_at(expression, &[key]).unwrap_or_default();
        let values = strings(expression.get("values")).join(", ");
        format!("{} {} ({values})", text("key"), text("operator"))
    }));
    if summary.is_empty() {
        summary.push("everything".to_string());
    }
    summary
}

fn strings(value: Option<&Value>) -> Vec<String> {
    items(value)
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

/// Whether the Prometheus Operator accepted this configuration resource, across
/// every workload that selected it. No binding means nothing selected it.
fn binding_health(data: &Value) -> (String, String, RowStatus) {
    let generation = int_at(data, &["metadata", "generation"]);
    let mut accepted = false;
    for binding in items(data.pointer("/status/bindings")) {
        let Some(conditions) = binding.get("conditions").and_then(Value::as_array) else {
            continue;
        };
        let Some(condition) = condition_from(conditions, generation, "Accepted") else {
            continue;
        };
        let text = |key| str_at(condition, &[key]).unwrap_or_default();
        match text("status").as_str() {
            "True" => accepted = true,
            "False" => return ("Rejected".into(), text("message"), RowStatus::Error),
            _ => return ("Pending".into(), text("message"), RowStatus::Pending),
        }
    }
    if accepted {
        ("Accepted".into(), String::new(), RowStatus::Ok)
    } else {
        (String::new(), String::new(), RowStatus::Unknown)
    }
}

fn items(value: Option<&Value>) -> impl Iterator<Item = &Value> {
    value.and_then(Value::as_array).into_iter().flatten()
}

fn desired_replicas(data: &Value, sharded: bool) -> i64 {
    if sharded && str_at(data, &["spec", "mode"]).is_some_and(|mode| mode == "DaemonSet") {
        return int_at(data, &["status", "replicas"]).unwrap_or(0).max(0);
    }
    let replicas = int_at(data, &["spec", "replicas"]).unwrap_or(1).max(0);
    let shards = if sharded {
        int_at(data, &["spec", "shards"]).unwrap_or(1).max(0)
    } else {
        1
    };
    replicas.saturating_mul(shards)
}

fn condition_value(data: &Value, type_: &str) -> String {
    condition(data, type_)
        .and_then(|condition| condition.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("-")
        .to_string()
}

fn has_stale_condition(data: &Value, type_: &str) -> bool {
    condition(data, type_).is_none()
        && data
            .pointer("/status/conditions")
            .and_then(Value::as_array)
            .is_some_and(|conditions| {
                conditions
                    .iter()
                    .any(|condition| condition.get("type").and_then(Value::as_str) == Some(type_))
            })
}

fn readiness_status(
    data: &Value,
    desired: i64,
    ready: i64,
    replicas: Option<i64>,
    updated: Option<i64>,
    paused: bool,
) -> RowStatus {
    if paused {
        return RowStatus::Warn;
    }
    if status_generation_is_stale(data)
        || has_stale_condition(data, "Reconciled")
        || has_stale_condition(data, "Available")
    {
        return RowStatus::Pending;
    }

    match condition_value(data, "Reconciled").as_str() {
        "False" => return RowStatus::Error,
        "Unknown" => return RowStatus::Pending,
        _ => {}
    }
    match condition_value(data, "Available").as_str() {
        "False" => return RowStatus::Error,
        "Degraded" => return RowStatus::Warn,
        "Unknown" => return RowStatus::Pending,
        _ => {}
    }

    let status_reported = data
        .get("status")
        .and_then(Value::as_object)
        .is_some_and(|status| !status.is_empty());
    if !status_reported {
        RowStatus::Unknown
    } else if ready == desired
        && replicas.is_none_or(|replicas| replicas == desired)
        && updated.is_none_or(|updated| updated == desired)
    {
        RowStatus::Ok
    } else {
        RowStatus::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn bound(status: &str) -> Value {
        json!({"bindings": [
            {"conditions": [{"type": "Accepted", "status": "True"}]},
            {"conditions": [{"type": "Accepted", "status": status, "message": "bad expr"}]}
        ]})
    }

    #[test]
    fn monitors_summarize_what_they_scrape() {
        let service = json!({
            "spec": {
                "selector": {
                    "matchLabels": {"app": "memini"},
                    "matchExpressions": [
                        {"key": "tier", "operator": "In", "values": ["a", "b"]}
                    ]
                },
                "endpoints": [
                    {"port": "metrics", "interval": "30s"},
                    {"targetPort": 9090, "path": "/probe", "interval": "30s"}
                ]
            },
            "status": bound("True")
        });
        assert_eq!(
            service_monitor_cells(&service),
            (
                vec![
                    "app=memini\ntier In (a, b)".to_string(),
                    "metrics/metrics\n9090/probe".to_string(),
                    "30s".to_string(),
                    "Accepted".to_string(),
                    String::new()
                ],
                RowStatus::Ok
            )
        );

        let pods = json!({"spec": {
            "selector": {},
            "podMetricsEndpoints": [{"port": "metrics"}]
        }});
        assert_eq!(pod_monitor_cells(&pods).0[0], "everything");
        assert_eq!(pod_monitor_cells(&pods).0[1], "metrics/metrics");
    }

    #[test]
    fn probes_and_scrape_configs_list_static_and_discovered_targets() {
        let probe = json!({"spec": {
            "module": "icmp",
            "targets": {"staticConfig": {"static": ["a.internal", "b.internal"]}}
        }});
        assert_eq!(
            probe_cells(&probe).0[..2],
            ["a.internal\nb.internal", "icmp"]
        );

        let config = json!({
            "spec": {
                "metricsPath": "/m",
                "scrapeInterval": "1m",
                "staticConfigs": [{"targets": ["nas:9100"]}],
                "httpSDConfigs": [{"url": "http://sd"}]
            },
            "status": bound("False")
        });
        let (cells, status) = scrape_config_cells(&config);
        assert_eq!(cells[..3], ["nas:9100\nhttp discovery (1)", "/m", "1m"]);
        assert_eq!(status, RowStatus::Error);
    }

    #[test]
    fn prometheus_rule_counts_rules_and_reports_rejection() {
        let rule = |status: Value| {
            json!({
                "spec": {"groups": [
                    {"name": "a", "rules": [{"alert": "Down"}, {"record": "x:y"}]},
                    {"name": "b", "rules": [{"alert": "Slow"}]}
                ]},
                "status": status
            })
        };
        let (cells, status) = prometheus_rule_cells(&rule(bound("True")));
        assert_eq!(cells, ["2", "2", "1", "Accepted", ""]);
        assert_eq!(status, RowStatus::Ok);

        let (cells, status) = prometheus_rule_cells(&rule(bound("False")));
        assert_eq!(cells[3..], ["Rejected", "bad expr"]);
        assert_eq!(status, RowStatus::Error);

        assert_eq!(
            prometheus_rule_cells(&rule(json!({}))).1,
            RowStatus::Unknown
        );
    }

    #[test]
    fn sharded_prometheus_projects_total_readiness() {
        let data = json!({
            "metadata": {"generation": 2},
            "spec": {"version": "v3.5.0", "replicas": 2, "shards": 3},
            "status": {
                "availableReplicas": 6,
                "conditions": [
                    {"type": "Reconciled", "status": "True", "observedGeneration": 2},
                    {"type": "Available", "status": "True", "observedGeneration": 2}
                ]
            }
        });

        let (cells, status) = prometheus_cells(&data);
        assert_eq!(cells, ["v3.5.0", "6", "6/6", "True", "True", "false"]);
        assert_eq!(status, RowStatus::Ok);
    }

    #[test]
    fn readiness_failures_and_degradation_are_semantic() {
        let failed = json!({"status": {"conditions": [
            {"type": "Reconciled", "status": "False"},
            {"type": "Available", "status": "True"}
        ]}});
        let degraded = json!({"status": {"availableReplicas": 1, "conditions": [
            {"type": "Reconciled", "status": "True"},
            {"type": "Available", "status": "Degraded"}
        ]}});

        assert_eq!(alertmanager_cells(&failed).1, RowStatus::Error);
        assert_eq!(thanos_ruler_cells(&degraded).1, RowStatus::Warn);
    }

    #[test]
    fn paused_and_stale_resources_do_not_report_ready() {
        let paused = json!({
            "spec": {"paused": true},
            "status": {"availableReplicas": 1, "conditions": [{"type": "Available", "status": "True"}]}
        });
        let stale = json!({
            "metadata": {"generation": 3},
            "status": {"availableReplicas": 1, "conditions": [
                {"type": "Reconciled", "status": "True", "observedGeneration": 2},
                {"type": "Available", "status": "True", "observedGeneration": 2}
            ]}
        });

        assert_eq!(prometheus_agent_cells(&paused).1, RowStatus::Warn);
        assert_eq!(prometheus_cells(&stale).1, RowStatus::Pending);
    }

    #[test]
    fn daemonset_agent_uses_controller_reported_replica_count() {
        let data = json!({
            "spec": {"mode": "DaemonSet", "replicas": 99},
            "status": {"replicas": 4, "availableReplicas": 3}
        });

        let (cells, status) = prometheus_agent_cells(&data);
        assert_eq!(&cells[1..3], ["4", "3/4"]);
        assert_eq!(status, RowStatus::Pending);
    }
}
