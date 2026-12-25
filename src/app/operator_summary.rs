//! Operator-specific summaries shown above the generic resource overview, on
//! both the desktop and the mobile detail view.

use leptos::prelude::*;
use serde_json::Value;

use crate::app::controllers::detail::format_bytes;
use crate::app::util::json::json_str;
use crate::data;

#[derive(Clone, Debug, Default, PartialEq)]
struct Stat {
    label: &'static str,
    value: String,
    note: String,
    /// The raw timestamp when `value` should show as an age.
    timestamp: Option<String>,
}

impl Stat {
    fn new(label: &'static str, value: impl Into<String>) -> Self {
        let value = value.into();
        Self {
            label,
            value: if value.is_empty() { "-".into() } else { value },
            ..Self::default()
        }
    }

    fn at(label: &'static str, timestamp: Option<String>) -> Self {
        Self {
            timestamp,
            ..Self::new(label, "")
        }
    }

    fn note(mut self, note: impl Into<String>) -> Self {
        self.note = note.into();
        self
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OperatorSummary {
    title: &'static str,
    state: String,
    state_class: &'static str,
    /// Problems and messages, one line each.
    reasons: Vec<String>,
    stats: Vec<Stat>,
    /// `status` scalars the summary already shows.
    covered: &'static [&'static str],
}

impl OperatorSummary {
    pub(crate) fn covers(&self, status_field: &str) -> bool {
        self.covered.contains(&status_field)
    }
}

pub(crate) fn operator_summary(object: &Value) -> Option<OperatorSummary> {
    let api_version = json_str(object, &["apiVersion"])?;
    let group = api_version.split('/').next()?;
    let kind = json_str(object, &["kind"])?;
    match (group, kind.as_str()) {
        ("ceph.rook.io", "CephCluster") => Some(ceph_cluster(object)),
        _ => None,
    }
}

#[component]
pub(crate) fn OperatorSummaryView(summary: OperatorSummary) -> impl IntoView {
    view! {
        <section class="cnpg-detail-summary" aria-label=summary.title>
            <div class="cnpg-detail-heading">
                <span>{summary.title}</span>
                <strong class=summary.state_class>{summary.state}</strong>
            </div>
            {summary.reasons.into_iter().map(|reason| view! {
                <div class="cnpg-detail-reason">{reason}</div>
            }).collect_view()}
            <div class="detail-stats">
                {summary.stats.into_iter().map(|stat| {
                    let value = match &stat.timestamp {
                        Some(timestamp) => data::humanize_age(&Some(timestamp.clone())),
                        None => stat.value,
                    };
                    view! {
                        <div class="detail-stat">
                            <span class="detail-stat-label">{stat.label}</span>
                            <span class="detail-stat-value" data-tip=stat.timestamp>{value}</span>
                            {(!stat.note.is_empty()).then(|| view! {
                                <span class="detail-stat-note">{stat.note}</span>
                            })}
                        </div>
                    }
                }).collect_view()}
            </div>
        </section>
    }
}

fn text(object: &Value, path: &[&str]) -> String {
    json_str(object, path).unwrap_or_default()
}

fn number(object: &Value, pointer: &str) -> Option<u64> {
    object.pointer(pointer).and_then(Value::as_u64)
}

fn or_unreported(value: String) -> String {
    if value.is_empty() {
        "Not reported".into()
    } else {
        value
    }
}

fn ceph_cluster(object: &Value) -> OperatorSummary {
    let health = text(object, &["status", "ceph", "health"]);
    let state_class = match health.as_str() {
        "HEALTH_OK" => "ok",
        "HEALTH_WARN" => "warning",
        "HEALTH_ERR" => "error",
        _ => "pending",
    };
    let reasons = object
        .pointer("/status/ceph/details")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(check, detail)| format!("{check}: {}", text(detail, &["message"])))
        .collect();

    let used = number(object, "/status/ceph/capacity/bytesUsed");
    let total = number(object, "/status/ceph/capacity/bytesTotal").filter(|total| *total > 0);
    let capacity = match (used, total) {
        (Some(used), Some(total)) => Stat::new(
            "Capacity",
            format!("{:.0}% used", used as f64 / total as f64 * 100.0),
        )
        .note(format!("{} of {}", format_bytes(used), format_bytes(total))),
        _ => Stat::new("Capacity", ""),
    };

    let mut stats = vec![capacity];
    for (label, daemon) in [
        ("Monitors", "mon"),
        ("Managers", "mgr"),
        ("OSDs", "osd"),
        ("Metadata servers", "mds"),
        ("Object gateways", "rgw"),
    ] {
        if let Some((running, versions)) = ceph_daemons(object, daemon) {
            let desired = number(object, &format!("/spec/{daemon}/count"));
            let value = match desired {
                Some(desired) => format!("{running}/{desired}"),
                None => running.to_string(),
            };
            let note = if versions > 1 {
                format!("{versions} versions running")
            } else {
                String::new()
            };
            stats.push(Stat::new(label, value).note(note));
        }
    }
    stats.push(
        Stat::new("Version", text(object, &["status", "version", "version"]))
            .note(text(object, &["status", "version", "image"])),
    );
    stats.push(Stat::at(
        "Last checked",
        json_str(object, &["status", "ceph", "lastChecked"]),
    ));

    OperatorSummary {
        title: "Cluster health",
        state: or_unreported(health),
        state_class,
        reasons,
        stats,
        covered: &[],
    }
}

/// Running daemons of one type, and how many distinct Ceph versions they run.
fn ceph_daemons(object: &Value, daemon: &str) -> Option<(u64, usize)> {
    let versions = object
        .pointer("/status/ceph/versions")?
        .get(daemon)?
        .as_object()?;
    Some((
        versions.values().filter_map(Value::as_u64).sum(),
        versions.len(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn stat<'a>(summary: &'a OperatorSummary, label: &str) -> &'a Stat {
        summary
            .stats
            .iter()
            .find(|stat| stat.label == label)
            .unwrap_or_else(|| panic!("no {label} stat"))
    }

    #[test]
    fn only_known_operator_kinds_have_a_summary() {
        let other = json!({"apiVersion": "example.io/v1", "kind": "CephCluster"});
        assert_eq!(operator_summary(&other), None);
        assert_eq!(operator_summary(&json!({})), None);
    }

    #[test]
    fn ceph_cluster_counts_daemons_and_lists_health_checks() {
        let summary = operator_summary(&json!({
            "apiVersion": "ceph.rook.io/v1",
            "kind": "CephCluster",
            "spec": {"mon": {"count": 3}},
            "status": {
                "ceph": {
                    "health": "HEALTH_WARN",
                    "details": {"OSD_DOWN": {"message": "1 osds down"}},
                    "capacity": {"bytesUsed": 1_073_741_824_u64, "bytesTotal": 4_294_967_296_u64},
                    "versions": {
                        "mon": {"ceph version 19": 2},
                        "osd": {"ceph version 19": 10, "ceph version 18": 2}
                    }
                },
                "version": {"version": "19.2.6-0"}
            }
        }))
        .unwrap();

        assert_eq!(summary.state_class, "warning");
        assert_eq!(summary.reasons, ["OSD_DOWN: 1 osds down"]);
        assert_eq!(stat(&summary, "Capacity").value, "25% used");
        assert_eq!(stat(&summary, "Monitors").value, "2/3");
        assert_eq!(stat(&summary, "OSDs").value, "12");
        assert_eq!(stat(&summary, "OSDs").note, "2 versions running");
        assert!(!summary.stats.iter().any(|stat| stat.label == "Managers"));
    }
}
