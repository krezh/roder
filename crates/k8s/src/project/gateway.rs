//! Gateway API row projectors: HTTPRoute (and sibling routes) / Gateway / GatewayClass.

use roder_core::RowStatus;
use serde_json::Value;

use super::accessors::{int_at, str_at};
use super::status::{cond_to_status, condition_from, condition_status, ready_label};

pub(crate) fn httproute_cells(data: &Value) -> (Vec<String>, RowStatus) {
    // Newline-joined list values: the table shows a compact comma form, the
    // reusable tooltip renders them as a list. Hostnames are sorted ascending.
    let mut hosts: Vec<&str> = data
        .get("spec")
        .and_then(|s| s.get("hostnames"))
        .and_then(|h| h.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    hosts.sort_unstable();
    let hostnames = hosts.join("\n");
    // The Gateway(s) this route attaches to (spec.parentRefs[].name).
    let gateways = data
        .get("spec")
        .and_then(|s| s.get("parentRefs"))
        .and_then(|p| p.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|r| r.get("name").and_then(|v| v.as_str()))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let (msg, st) = httproute_status(data);
    (vec![hostnames, gateways, msg], st)
}

pub(crate) fn parent_route_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let (cells, status) = httproute_cells(data);
    (cells[1..].to_vec(), status)
}

/// HTTPRoute acceptance: a not-True Accepted/ResolvedRefs condition is an error
/// (surfacing its message); an Accepted=True route is healthy.
fn httproute_status(data: &Value) -> (String, RowStatus) {
    let Some(parents) = data
        .get("status")
        .and_then(|s| s.get("parents"))
        .and_then(|p| p.as_array())
    else {
        return (String::new(), RowStatus::Unknown);
    };
    let generation = int_at(data, &["metadata", "generation"]);
    let mut accepted = false;
    for parent in parents {
        let Some(conditions) = parent.get("conditions").and_then(Value::as_array) else {
            continue;
        };
        for type_ in ["Accepted", "ResolvedRefs"] {
            let Some(condition) = condition_from(conditions, generation, type_) else {
                continue;
            };
            let status = condition
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("");
            let message = condition
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("");
            if status != "True" {
                let row_status = if status == "False" {
                    RowStatus::Error
                } else {
                    RowStatus::Pending
                };
                return (message.to_string(), row_status);
            }
            if type_ == "Accepted" {
                accepted = true;
            }
        }
    }
    if accepted {
        ("Accepted".to_string(), RowStatus::Ok)
    } else {
        (String::new(), RowStatus::Unknown)
    }
}

pub(crate) fn gateway_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let class = str_at(data, &["spec", "gatewayClassName"]).unwrap_or_default();
    let address = data
        .get("status")
        .and_then(|s| s.get("addresses"))
        .and_then(|a| a.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.get("value").and_then(|v| v.as_str()))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let programmed = condition_status(data, "Programmed");
    (
        vec![class, address, ready_label(&programmed)],
        cond_to_status(programmed.as_deref()),
    )
}

pub(crate) fn gatewayclass_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let controller = str_at(data, &["spec", "controllerName"]).unwrap_or_default();
    let accepted = condition_status(data, "Accepted");
    (
        vec![controller, ready_label(&accepted)],
        cond_to_status(accepted.as_deref()),
    )
}

/// A grant has no status: existing is what makes it effective.
pub(crate) fn reference_grant_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let from = references(data, "/spec/from", |reference| {
        format!(
            "{}/{}",
            field(reference, "namespace"),
            field(reference, "kind")
        )
    });
    let to = references(data, "/spec/to", |reference| {
        let kind = field(reference, "kind");
        match field(reference, "name") {
            "" => format!("{kind}/*"),
            name => format!("{kind}/{name}"),
        }
    });
    (vec![from, to], RowStatus::Ok)
}

pub(crate) fn backend_tls_policy_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let hostname = str_at(data, &["spec", "validation", "hostname"]).unwrap_or_default();
    let (message, status) = policy_status(data);
    (vec![policy_targets(data), hostname, message], status)
}

/// Envoy Gateway's traffic, client, security, extension and patch policies.
/// `Configures` lists the settings present in the spec, never their values.
pub(crate) fn envoy_policy_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let configures = data
        .get("spec")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(key, value)| {
            !matches!(
                key.as_str(),
                "targetRef" | "targetRefs" | "targetSelectors" | "mergeType" | "priority" | "type"
            ) && value.as_array().is_none_or(|items| !items.is_empty())
        })
        .map(|(key, _)| key.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let (message, status) = policy_status(data);
    let (state, message) = match status {
        RowStatus::Ok => match ancestor_note(data) {
            Some((state, message)) => (state.to_string(), message),
            None => (message, String::new()),
        },
        RowStatus::Error => ("Rejected".to_string(), message),
        RowStatus::Pending => ("Pending".to_string(), message),
        _ => (String::new(), message),
    };
    (
        vec![policy_targets(data), configures, state, message],
        status,
    )
}

/// An accepted policy can still be overridden by, or merged with, another one.
fn ancestor_note(data: &Value) -> Option<(&'static str, String)> {
    let generation = int_at(data, &["metadata", "generation"]);
    let ancestors = data.pointer("/status/ancestors")?.as_array()?;
    ["Overridden", "Merged"].into_iter().find_map(|type_| {
        ancestors.iter().find_map(|ancestor| {
            let conditions = ancestor.get("conditions")?.as_array()?;
            let condition = condition_from(conditions, generation, type_)?;
            (field(condition, "status") == "True")
                .then(|| (type_, field(condition, "message").to_string()))
        })
    })
}

/// What a policy attaches to: its target references, or its selectors by kind.
fn policy_targets(data: &Value) -> String {
    let named = |reference: &Value| {
        let target = format!("{}/{}", field(reference, "kind"), field(reference, "name"));
        match field(reference, "sectionName") {
            "" => target,
            section => format!("{target}:{section}"),
        }
    };
    let mut targets = Vec::new();
    if let Some(target) = data.pointer("/spec/targetRef") {
        targets.push(named(target));
    }
    targets.push(references(data, "/spec/targetRefs", named));
    targets.push(references(data, "/spec/targetSelectors", |selector| {
        format!("{} (selector)", field(selector, "kind"))
    }));
    targets.retain(|target| !target.is_empty());
    targets.join("\n")
}

/// Policy attachment health across every ancestor. A condition that isn't True
/// is reported with its message, so one rejecting Gateway isn't hidden by others.
fn policy_status(data: &Value) -> (String, RowStatus) {
    let generation = int_at(data, &["metadata", "generation"]);
    let mut accepted = false;
    let ancestors = data
        .pointer("/status/ancestors")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    for ancestor in ancestors {
        let Some(conditions) = ancestor.get("conditions").and_then(Value::as_array) else {
            continue;
        };
        for type_ in ["Accepted", "ResolvedRefs", "Programmed"] {
            let Some(condition) = condition_from(conditions, generation, type_) else {
                continue;
            };
            match field(condition, "status") {
                "True" => accepted |= type_ == "Accepted",
                "False" => return (field(condition, "message").to_string(), RowStatus::Error),
                _ => return (field(condition, "message").to_string(), RowStatus::Pending),
            }
        }
    }
    if accepted {
        ("Accepted".to_string(), RowStatus::Ok)
    } else {
        (String::new(), RowStatus::Unknown)
    }
}

fn references(data: &Value, path: &str, label: impl Fn(&Value) -> String) -> String {
    data.pointer(path)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(label)
        .collect::<Vec<_>>()
        .join("\n")
}

fn field<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn envoy_policies_show_settings_without_values() {
        let policy = |conditions: Value| {
            json!({
                "spec": {
                    "targetSelectors": [{"kind": "Gateway"}],
                    "mergeType": "StrategicMerge",
                    "compressor": [],
                    "oidc": {"clientID": "secret-ish"},
                    "retry": {"numRetries": 2}
                },
                "status": {"ancestors": [{"conditions": conditions}]}
            })
        };
        let accepted = json!({"type": "Accepted", "status": "True"});

        let (cells, status) = envoy_policy_cells(&policy(json!([accepted])));
        assert_eq!(cells, ["Gateway (selector)", "oidc\nretry", "Accepted", ""]);
        assert_eq!(status, RowStatus::Ok);

        let merged = json!({
            "type": "Merged", "status": "True", "message": "Merged with policy a/b"
        });
        let (cells, status) = envoy_policy_cells(&policy(json!([accepted, merged])));
        assert_eq!(cells[2..], ["Merged", "Merged with policy a/b"]);
        assert_eq!(status, RowStatus::Ok);

        let rejected = json!({
            "type": "Accepted", "status": "False", "message": "Target not found"
        });
        let (cells, status) = envoy_policy_cells(&policy(json!([rejected])));
        assert_eq!(cells[2..], ["Rejected", "Target not found"]);
        assert_eq!(status, RowStatus::Error);
    }

    #[test]
    fn reference_grants_list_both_sides() {
        let grant = json!({"spec": {
            "from": [{"kind": "SecurityPolicy", "namespace": "default"}],
            "to": [{"kind": "Service", "name": "outpost"}, {"kind": "Secret"}]
        }});
        assert_eq!(
            reference_grant_cells(&grant),
            (
                vec![
                    "default/SecurityPolicy".to_string(),
                    "Service/outpost\nSecret/*".to_string()
                ],
                RowStatus::Ok
            )
        );
    }

    #[test]
    fn backend_tls_policy_reports_any_rejecting_ancestor() {
        let policy = |second: &str| {
            json!({
                "metadata": {"generation": 1},
                "spec": {
                    "targetRefs": [{"kind": "Service", "name": "api", "sectionName": "https"}],
                    "validation": {"hostname": "api.internal"}
                },
                "status": {"ancestors": [
                    {"conditions": [{"type": "Accepted", "status": "True"}]},
                    {"conditions": [
                        {"type": "Accepted", "status": second, "message": "Invalid CA"}
                    ]}
                ]}
            })
        };
        let (cells, status) = backend_tls_policy_cells(&policy("False"));
        assert_eq!(cells, ["Service/api:https", "api.internal", "Invalid CA"]);
        assert_eq!(status, RowStatus::Error);

        let (cells, status) = backend_tls_policy_cells(&policy("True"));
        assert_eq!(cells[2], "Accepted");
        assert_eq!(status, RowStatus::Ok);

        assert_eq!(
            backend_tls_policy_cells(&policy("Unknown")).1,
            RowStatus::Pending
        );
        assert_eq!(backend_tls_policy_cells(&json!({})).1, RowStatus::Unknown);
    }

    #[test]
    fn route_conditions_drive_health() {
        let route = |conditions: Value| {
            json!({
                "metadata": {"generation": 2},
                "spec": {
                    "hostnames": ["www.example.com", "api.example.com"],
                    "parentRefs": [{"name": "public"}, {"name": "private"}]
                },
                "status": {"parents": [{"conditions": conditions}]}
            })
        };
        let cases = [
            (
                route(json!([{
                    "type": "Accepted", "status": "True", "observedGeneration": 2
                }])),
                "Accepted",
                RowStatus::Ok,
            ),
            (
                route(json!([{
                    "type": "Accepted",
                    "status": "False",
                    "message": "No matching listener",
                    "observedGeneration": 2
                }])),
                "No matching listener",
                RowStatus::Error,
            ),
            (
                route(json!([{
                    "type": "Accepted",
                    "status": "Unknown",
                    "message": "Waiting for controller",
                    "observedGeneration": 2
                }])),
                "Waiting for controller",
                RowStatus::Pending,
            ),
            (
                route(json!([
                    {"type": "Accepted", "status": "True", "observedGeneration": 2},
                    {
                        "type": "ResolvedRefs",
                        "status": "False",
                        "message": "Backend not found",
                        "observedGeneration": 2
                    }
                ])),
                "Backend not found",
                RowStatus::Error,
            ),
            (
                route(json!([{
                    "type": "Accepted", "status": "True", "observedGeneration": 1
                }])),
                "",
                RowStatus::Unknown,
            ),
        ];

        for (data, expected_message, expected_status) in cases {
            let (cells, status) = httproute_cells(&data);
            assert_eq!(cells[0], "api.example.com\nwww.example.com", "{data}");
            assert_eq!(cells[1], "public\nprivate", "{data}");
            assert_eq!(cells[2], expected_message, "{data}");
            assert_eq!(status, expected_status, "{data}");

            let (parent_cells, parent_status) = parent_route_cells(&data);
            assert_eq!(parent_cells, cells[1..], "{data}");
            assert_eq!(parent_status, status, "{data}");
        }
    }

    #[test]
    fn gateway_projections_include_addresses_and_condition_health() {
        let gateway = json!({
            "spec": {"gatewayClassName": "envoy"},
            "status": {
                "addresses": [{"value": "192.0.2.10"}, {"value": "gateway.example.com"}],
                "conditions": [{"type": "Programmed", "status": "True"}]
            }
        });
        assert_eq!(
            gateway_cells(&gateway),
            (
                vec![
                    "envoy".to_string(),
                    "192.0.2.10\ngateway.example.com".to_string(),
                    "True".to_string()
                ],
                RowStatus::Ok
            )
        );

        let class = json!({
            "spec": {"controllerName": "gateway.envoyproxy.io/gatewayclass-controller"},
            "status": {"conditions": [{"type": "Accepted", "status": "False"}]}
        });
        assert_eq!(
            gatewayclass_cells(&class),
            (
                vec![
                    "gateway.envoyproxy.io/gatewayclass-controller".to_string(),
                    "False".to_string()
                ],
                RowStatus::Error
            )
        );
    }
}
