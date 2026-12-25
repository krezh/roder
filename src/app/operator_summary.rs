//! Operator-specific summaries shown above the generic resource overview, on
//! both the desktop and the mobile detail view.

use leptos::prelude::*;
use serde_json::Value;

use crate::app::controllers::detail::format_bytes;
use crate::app::resource_link::{ResourceLink, ResourceRef};
use crate::app::util::json::json_str;
use crate::data;

const KOPIUR: &str = "kopiur.home-operations.com";

#[derive(Clone, Debug, Default, PartialEq)]
struct Stat {
    label: &'static str,
    value: String,
    note: String,
    /// The raw timestamp when `value` should show as an age.
    timestamp: Option<String>,
    /// The resource that `value` names.
    reference: Option<ResourceRef>,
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

    /// Link the value to the resource it names, in `object`'s namespace.
    fn link(mut self, object: &Value, group: &str, kind: &str) -> Self {
        self.reference = Some(ResourceRef::beside(object, group, kind, &self.value));
        self
    }
}

#[derive(Clone, Debug, PartialEq)]
struct HistoryEntry {
    title: String,
    /// The resource that `title` names.
    reference: Option<ResourceRef>,
    state: String,
    state_class: &'static str,
    note: String,
    timestamp: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OperatorSummary {
    title: &'static str,
    state: String,
    state_class: &'static str,
    /// Problems and messages, one line each.
    reasons: Vec<String>,
    stats: Vec<Stat>,
    history: Vec<HistoryEntry>,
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
        ("ceph.rook.io", "CephBlockPool") => Some(ceph_block_pool(object)),
        ("ceph.rook.io", "CephFilesystem") => Some(ceph_filesystem(object)),
        ("ceph.rook.io", "CephObjectStore") => Some(ceph_object_store(object)),
        ("kopiur.home-operations.com", "SnapshotPolicy") => Some(kopiur_policy(object)),
        ("kopiur.home-operations.com", "Snapshot") => Some(kopiur_snapshot(object)),
        ("kopiur.home-operations.com", "Restore") => Some(kopiur_restore(object)),
        ("tuppr.home-operations.com", "TalosUpgrade") => {
            Some(tuppr_upgrade(object, "Talos upgrade", "/spec/talos"))
        }
        ("tuppr.home-operations.com", "KubernetesUpgrade") => Some(tuppr_upgrade(
            object,
            "Kubernetes upgrade",
            "/spec/kubernetes",
        )),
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
                            <span class="detail-stat-value" data-tip=stat.timestamp>{linked(value, stat.reference)}</span>
                            {(!stat.note.is_empty()).then(|| view! {
                                <span class="detail-stat-note">{stat.note}</span>
                            })}
                        </div>
                    }
                }).collect_view()}
            </div>
            {(!summary.history.is_empty()).then(|| view! {
                <div class="summary-history">
                    {summary.history.into_iter().map(|entry| {
                        let age = data::humanize_age(&entry.timestamp);
                        view! {
                            <div class="summary-history-row">
                                <span class="summary-history-title">{linked(entry.title, entry.reference)}</span>
                                <strong class=entry.state_class>{entry.state}</strong>
                                <time data-tip=entry.timestamp>{age}</time>
                                {(!entry.note.is_empty()).then(|| view! { <p>{entry.note}</p> })}
                            </div>
                        }
                    }).collect_view()}
                </div>
            })}
        </section>
    }
}

fn linked(label: String, reference: Option<ResourceRef>) -> AnyView {
    match reference {
        Some(reference) => view! { <ResourceLink reference label /> }.into_any(),
        None => label.into_any(),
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
        history: Vec::new(),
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

fn phase_class(phase: &str) -> &'static str {
    match phase.to_ascii_lowercase().as_str() {
        "ready" | "connected" | "created" | "succeeded" | "completed" | "populated"
        | "discovered" => "ok",
        "failed" | "failure" | "error" => "error",
        "degraded" => "warning",
        _ => "pending",
    }
}

fn ceph_block_pool(object: &Value) -> OperatorSummary {
    let phase = text(object, &["status", "phase"]);
    let spec = object.get("spec").unwrap_or(&Value::Null);
    let mut stats = vec![
        pool_redundancy("Redundancy", spec),
        Stat::new("Device class", {
            let class = text(spec, &["deviceClass"]);
            if class.is_empty() {
                "Any".into()
            } else {
                class
            }
        }),
        Stat::new("Quota", pool_quota(spec)),
        Stat::new("Pool ID", text(object, &["status", "poolID"])),
    ];

    let mut reasons = Vec::new();
    if spec.pointer("/mirroring/enabled").and_then(Value::as_bool) == Some(true) {
        let mirroring = object.pointer("/status/mirroringStatus");
        let health = mirroring
            .map(|status| text(status, &["summary", "health"]))
            .unwrap_or_default();
        stats.push(
            Stat::new("Mirroring", or_unreported(health)).note(text(spec, &["mirroring", "mode"])),
        );
        let details = mirroring
            .map(|status| text(status, &["details"]))
            .unwrap_or_default();
        if !details.is_empty() {
            reasons.push(details);
        }
    } else {
        stats.push(Stat::new("Mirroring", "Off"));
    }

    OperatorSummary {
        title: "Pool status",
        state_class: phase_class(&phase),
        state: or_unreported(phase),
        reasons,
        stats,
        history: Vec::new(),
        covered: &["phase", "poolID"],
    }
}

fn ceph_filesystem(object: &Value) -> OperatorSummary {
    let phase = text(object, &["status", "phase"]);
    let active = text(object, &["spec", "metadataServer", "activeCount"]);
    let standby = object
        .pointer("/spec/metadataServer/activeStandby")
        .and_then(Value::as_bool)
        == Some(true);
    let mut stats = vec![
        Stat::new("Active metadata servers", active).note(if standby {
            "With hot standby"
        } else {
            ""
        }),
        pool_redundancy(
            "Metadata pool",
            object.pointer("/spec/metadataPool").unwrap_or(&Value::Null),
        ),
    ];
    let data_pools = object
        .pointer("/spec/dataPools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    for pool in data_pools {
        let mut stat = pool_redundancy("Data pool", pool);
        let name = text(pool, &["name"]);
        if !name.is_empty() {
            stat.note = [name, stat.note]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(", ");
        }
        stats.push(stat);
    }

    OperatorSummary {
        title: "Filesystem status",
        state_class: phase_class(&phase),
        state: or_unreported(phase),
        reasons: Vec::new(),
        stats,
        history: Vec::new(),
        covered: &["phase"],
    }
}

fn ceph_object_store(object: &Value) -> OperatorSummary {
    let phase = text(object, &["status", "phase"]);
    let endpoints = ["secure", "insecure"]
        .into_iter()
        .filter_map(|key| {
            object
                .pointer(&format!("/status/endpoints/{key}"))?
                .as_array()
        })
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    let endpoint = match endpoints.split_first() {
        Some((first, rest)) => Stat::new("Endpoint", *first).note(rest.join(", ")),
        None => Stat::new("Endpoint", text(object, &["status", "info", "endpoint"])),
    };
    let running = json_str(object, &["status", "replicas"]).unwrap_or_else(|| "0".into());
    let desired = text(object, &["spec", "gateway", "instances"]);
    let pool = |label, name: &str| {
        let pool = object.pointer(&format!("/spec/{name}"));
        pool_redundancy(label, pool.unwrap_or(&Value::Null))
    };
    let mut stats = vec![
        Stat::new(
            "Gateways",
            if desired.is_empty() {
                running
            } else {
                format!("{running}/{desired}")
            },
        ),
        endpoint,
        pool("Metadata pool", "metadataPool"),
        pool("Data pool", "dataPool"),
    ];
    let zone = text(object, &["spec", "zone", "name"]);
    if !zone.is_empty() {
        stats.push(Stat::new("Zone", zone));
    }

    let message = text(object, &["status", "message"]);
    OperatorSummary {
        title: "Object store status",
        state_class: phase_class(&phase),
        state: or_unreported(phase),
        reasons: Some(message)
            .filter(|message| !message.is_empty())
            .into_iter()
            .collect(),
        stats,
        history: Vec::new(),
        covered: &["phase", "message", "replicas"],
    }
}

/// How a Ceph pool spec protects its data, and across which failure domain.
fn pool_redundancy(label: &'static str, pool: &Value) -> Stat {
    let data = number(pool, "/erasureCoded/dataChunks").unwrap_or(0);
    let coding = number(pool, "/erasureCoded/codingChunks").unwrap_or(0);
    let replicas = number(pool, "/replicated/size").unwrap_or(0);
    let value = if data > 0 {
        format!("Erasure coded {data}+{coding}")
    } else if replicas > 0 {
        format!("{replicas} replicas")
    } else {
        String::new()
    };
    let domain = text(pool, &["failureDomain"]);
    Stat::new(label, value).note(if domain.is_empty() {
        domain
    } else {
        format!("One per {domain}")
    })
}

fn pool_quota(pool: &Value) -> String {
    let size = json_str(pool, &["quotas", "maxSize"]).or_else(|| {
        number(pool, "/quotas/maxBytes")
            .filter(|bytes| *bytes > 0)
            .map(format_bytes)
    });
    let objects = number(pool, "/quotas/maxObjects")
        .filter(|objects| *objects > 0)
        .map(|objects| format!("{objects} objects"));
    let limits = size.into_iter().chain(objects).collect::<Vec<_>>();
    if limits.is_empty() {
        "None".into()
    } else {
        limits.join(", ")
    }
}

/// The status, reason and message of a condition, if it is reported.
fn condition(object: &Value, type_: &str) -> Option<(String, String, String)> {
    object
        .pointer("/status/conditions")?
        .as_array()?
        .iter()
        .find(|condition| condition.get("type").and_then(Value::as_str) == Some(type_))
        .map(|condition| {
            (
                text(condition, &["status"]),
                text(condition, &["reason"]),
                text(condition, &["message"]),
            )
        })
}

fn kopiur_repository(object: &Value, reference: &Value) -> Option<Stat> {
    let name = json_str(reference, &["name"])?;
    let kind = text(reference, &["kind"]);
    let mut stat = Stat::new("Repository", name).link(object, KOPIUR, &kind);
    if let (Some(link), Some(namespace)) =
        (&mut stat.reference, json_str(reference, &["namespace"]))
    {
        link.namespace = Some(namespace);
    }
    Some(stat.note(kind))
}

fn kopiur_policy(object: &Value) -> OperatorSummary {
    let suspended = object.pointer("/spec/suspend").and_then(Value::as_bool) == Some(true);
    let mut reasons = Vec::new();
    let mut failing = |type_: &str| match condition(object, type_) {
        Some((status, _, message)) if status == "False" => {
            if !message.is_empty() {
                reasons.push(message);
            }
            true
        }
        _ => false,
    };
    let not_ready = failing("Ready");
    let last_failed = failing("LastRunSucceeded");
    let (state, state_class) = if not_ready {
        ("Not ready", "error")
    } else if last_failed {
        ("Last run failed", "error")
    } else if suspended {
        ("Suspended", "warning")
    } else if condition(object, "Ready").is_none() {
        ("Not reported", "pending")
    } else {
        ("Active", "ok")
    };

    let mut stats = Vec::new();
    let repositories = object
        .pointer("/spec/repositories")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .chain(object.pointer("/spec/repository"));
    stats.extend(repositories.filter_map(|reference| kopiur_repository(object, reference)));
    stats.push(Stat::at(
        "Last snapshot",
        json_str(object, &["status", "lastSuccessfulSnapshot"]),
    ));
    if let Some(verified) = json_str(object, &["status", "lastVerified"]) {
        stats.push(Stat::at("Last verified", Some(verified)));
    }
    stats.push(
        Stat::new(
            "Kept snapshots",
            text(object, &["status", "retention", "activeSnapshotCount"]),
        )
        .note(retention_rules(object)),
    );
    let sources = object
        .pointer("/status/resolved/sources")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|source| json_str(source, &["pvc"]))
        .collect::<Vec<_>>();
    if !sources.is_empty() {
        stats.push(Stat::new("Backs up", sources.join(", ")));
    }

    OperatorSummary {
        title: "Backup policy",
        state: state.into(),
        state_class,
        reasons,
        stats,
        history: Vec::new(),
        covered: &[
            "lastSuccessfulSnapshot",
            "lastVerified",
            "repositorySummary",
        ],
    }
}

/// `spec.retention` in words, such as "24 hourly, 7 daily".
fn retention_rules(object: &Value) -> String {
    [
        ("keepLatest", "latest"),
        ("keepHourly", "hourly"),
        ("keepDaily", "daily"),
        ("keepWeekly", "weekly"),
        ("keepMonthly", "monthly"),
        ("keepAnnual", "annual"),
    ]
    .into_iter()
    .filter_map(|(key, label)| {
        number(object, &format!("/spec/retention/{key}"))
            .filter(|count| *count > 0)
            .map(|count| format!("{count} {label}"))
    })
    .collect::<Vec<_>>()
    .join(", ")
}

fn kopiur_snapshot(object: &Value) -> OperatorSummary {
    let phase = text(object, &["status", "phase"]);
    let mut stats = Vec::new();
    if let Some(policy) = json_str(object, &["spec", "policyRef", "name"]) {
        stats.push(
            Stat::new("Policy", policy)
                .link(object, KOPIUR, "SnapshotPolicy")
                .note(text(object, &["status", "origin"])),
        );
    }
    stats.extend(
        object
            .pointer("/status/resolved/repository")
            .and_then(|reference| kopiur_repository(object, reference)),
    );
    if let Some(size) = number(object, "/status/stats/sizeBytes") {
        let new = number(object, "/status/stats/bytesNew");
        stats.push(
            Stat::new("Size", format_bytes(size)).note(
                new.map(|bytes| format!("{} new", format_bytes(bytes)))
                    .unwrap_or_default(),
            ),
        );
    }
    let files = [
        ("filesNew", "new"),
        ("filesModified", "changed"),
        ("filesUnchanged", "unchanged"),
        ("filesFailed", "failed"),
    ]
    .into_iter()
    .filter_map(|(key, label)| {
        number(object, &format!("/status/stats/{key}")).map(|count| format!("{count} {label}"))
    })
    .collect::<Vec<_>>();
    if let Some((first, rest)) = files.split_first() {
        stats.push(Stat::new("Files", first).note(rest.join(", ")));
    }
    if let Some(ended) = json_str(object, &["status", "timing", "endTime"]) {
        let duration = number(object, "/status/timing/durationSeconds")
            .map(|seconds| format!("Took {}", roder_core::format_age_secs(seconds)));
        stats.push(Stat::at("Finished", Some(ended)).note(duration.unwrap_or_default()));
    }
    if let Some(id) = json_str(object, &["status", "snapshot", "kopiaSnapshotID"]) {
        stats.push(Stat::new("Kopia snapshot", id));
    }

    OperatorSummary {
        title: "Snapshot",
        state_class: phase_class(&phase),
        state: or_unreported(phase),
        reasons: kopiur_failure(object),
        stats,
        history: Vec::new(),
        covered: &["phase", "origin"],
    }
}

/// A Restore fills one volume per claiming PVC, each with its own outcome.
fn kopiur_restore(object: &Value) -> OperatorSummary {
    let phase = text(object, &["status", "phase"]);
    let mut stats = Vec::new();
    match json_str(object, &["spec", "source", "fromPolicy", "name"]) {
        Some(policy) => {
            stats.push(Stat::new("From policy", policy).link(object, KOPIUR, "SnapshotPolicy"))
        }
        None => stats.push(Stat::new("Source", text(object, &["status", "sourceKind"]))),
    }
    let snapshot = match text(object, &["status", "resolved", "resolution"]).as_str() {
        "NoSnapshot" => Stat::new("Snapshot", "None found").note("The volume was left empty"),
        _ => Stat::new(
            "Snapshot",
            text(object, &["status", "resolved", "kopiaSnapshotID"]),
        ),
    };
    stats.push(snapshot);
    if let Some(bytes) = number(object, "/status/progress/bytesRestored") {
        let files = number(object, "/status/progress/filesRestored");
        stats.push(
            Stat::new("Restored", format_bytes(bytes)).note(
                files
                    .map(|files| format!("{files} files"))
                    .unwrap_or_default(),
            ),
        );
    }
    if let Some(attempts) = number(object, "/status/retry/attempts").filter(|count| *count > 0) {
        stats.push(Stat::new("Retries", attempts.to_string()));
    }
    if let Some(ended) = json_str(object, &["status", "timing", "endTime"]) {
        stats.push(Stat::at("Finished", Some(ended)));
    } else if let Some(started) = json_str(object, &["status", "timing", "startTime"]) {
        stats.push(Stat::at("Started", Some(started)));
    }

    let history = object
        .pointer("/status/claims")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(claim, outcome)| {
            let state = text(outcome, &["phase"]);
            let empty = text(outcome, &["resolved", "resolution"]) == "NoSnapshot";
            HistoryEntry {
                title: claim.clone(),
                reference: Some(ResourceRef::beside(
                    object,
                    "",
                    "PersistentVolumeClaim",
                    claim,
                )),
                state_class: if empty {
                    "warning"
                } else {
                    phase_class(&state)
                },
                state: if empty { "Left empty".into() } else { state },
                note: json_str(outcome, &["failure", "message"])
                    .unwrap_or_else(|| text(outcome, &["message"])),
                timestamp: json_str(outcome, &["observedAt"])
                    .or_else(|| json_str(outcome, &["resolved", "pinnedAt"])),
            }
        })
        .collect();

    OperatorSummary {
        title: "Restore",
        state_class: phase_class(&phase),
        state: or_unreported(phase),
        reasons: kopiur_failure(object),
        stats,
        history,
        covered: &["phase", "sourceKind"],
    }
}

fn kopiur_failure(object: &Value) -> Vec<String> {
    json_str(object, &["status", "failure", "message"])
        .into_iter()
        .collect()
}

fn tuppr_upgrade(object: &Value, title: &'static str, target: &str) -> OperatorSummary {
    let phase = text(object, &["status", "phase"]);
    let failed_nodes = object
        .pointer("/status/failedNodes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    let mut reasons = Vec::new();
    // On success the message only repeats the phase.
    if phase != "Completed" {
        for field in ["message", "lastError"] {
            let reason = text(object, &["status", field]);
            if !reason.is_empty() && !reasons.contains(&reason) {
                reasons.push(reason);
            }
        }
    }
    reasons.extend(failed_nodes.iter().map(|node| {
        let name = text(node, &["nodeName"]);
        let error = text(node, &["lastError"]);
        format!("{name}: {error}")
    }));

    let version = object
        .pointer(target)
        .map(|target| text(target, &["version"]))
        .unwrap_or_default();
    let mut stats = vec![Stat::new("Target version", version)];
    if let Some(current) = json_str(object, &["status", "currentVersion"]) {
        stats.push(Stat::new("Current version", current));
    }
    if let Some(completed) = object
        .pointer("/status/completedNodes")
        .and_then(Value::as_array)
    {
        let failed = failed_nodes.len();
        stats.push(
            Stat::new("Nodes upgraded", completed.len().to_string()).note(if failed > 0 {
                format!("{failed} failed")
            } else {
                String::new()
            }),
        );
    }
    let node = ["currentNode", "controllerNode"]
        .into_iter()
        .map(|field| text(object, &["status", field]))
        .find(|node| !node.is_empty());
    if let Some(node) = node {
        stats.push(Stat::new("Working on", node).link(object, "", "Node"));
    }
    let time = |field: &str| json_str(object, &["status", field]).filter(|time| !time.is_empty());
    if let Some(completed) = time("completedAt") {
        stats.push(Stat::at("Completed", Some(completed)));
    } else if let Some(started) = time("startedAt") {
        stats.push(Stat::at("Started", Some(started)));
    }
    if let Some(window) = time("nextMaintenanceWindow") {
        stats.push(Stat::new("Next maintenance window", window));
    }

    let history = object
        .pointer("/status/history")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|run| {
            let to = text(run, &["toVersion"]);
            let state = text(run, &["phase"]);
            let failed = run.pointer("/failedNodes").and_then(Value::as_array);
            HistoryEntry {
                title: match json_str(run, &["fromVersion"]) {
                    Some(from) => format!("{from} → {to}"),
                    None => to,
                },
                reference: None,
                state_class: phase_class(&state),
                state,
                note: failed
                    .filter(|nodes| !nodes.is_empty())
                    .map(|nodes| format!("{} nodes failed", nodes.len()))
                    .unwrap_or_default(),
                timestamp: json_str(run, &["completedAt"])
                    .or_else(|| json_str(run, &["startedAt"])),
            }
        })
        .collect();

    OperatorSummary {
        title,
        state_class: phase_class(&phase),
        state: or_unreported(phase),
        reasons,
        stats,
        history,
        covered: &[
            "phase",
            "message",
            "lastError",
            "currentVersion",
            "targetVersion",
            "currentNode",
            "controllerNode",
            "completedAt",
            "startedAt",
            "nextMaintenanceWindow",
        ],
    }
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
    fn block_pool_reports_redundancy_quota_and_mirroring() {
        let pool = |spec: Value, status: Value| {
            operator_summary(&json!({
                "apiVersion": "ceph.rook.io/v1",
                "kind": "CephBlockPool",
                "spec": spec,
                "status": status
            }))
            .unwrap()
        };
        let summary = pool(
            json!({
                "failureDomain": "host",
                "erasureCoded": {"dataChunks": 0, "codingChunks": 0},
                "replicated": {"size": 3},
                "quotas": {}
            }),
            json!({"phase": "Ready", "poolID": 7}),
        );
        assert_eq!(summary.state_class, "ok");
        assert_eq!(stat(&summary, "Redundancy").value, "3 replicas");
        assert_eq!(stat(&summary, "Redundancy").note, "One per host");
        assert_eq!(stat(&summary, "Quota").value, "None");
        assert_eq!(stat(&summary, "Pool ID").value, "7");
        assert_eq!(stat(&summary, "Mirroring").value, "Off");

        let summary = pool(
            json!({
                "erasureCoded": {"dataChunks": 2, "codingChunks": 1},
                "quotas": {"maxSize": "10Gi", "maxObjects": 5},
                "mirroring": {"enabled": true, "mode": "image"}
            }),
            json!({
                "phase": "Failure",
                "mirroringStatus": {"summary": {"health": "WARNING"}, "details": "no peer"}
            }),
        );
        assert_eq!(summary.state_class, "error");
        assert_eq!(summary.reasons, ["no peer"]);
        assert_eq!(stat(&summary, "Redundancy").value, "Erasure coded 2+1");
        assert_eq!(stat(&summary, "Quota").value, "10Gi, 5 objects");
        assert_eq!(stat(&summary, "Mirroring").value, "WARNING");
    }

    fn kopiur(kind: &str, spec: Value, status: Value) -> OperatorSummary {
        operator_summary(&json!({
            "apiVersion": "kopiur.home-operations.com/v1alpha1",
            "kind": kind,
            "spec": spec,
            "status": status
        }))
        .unwrap()
    }

    #[test]
    fn kopiur_policy_leads_with_its_worst_condition() {
        let policy = |suspend: bool, ready: &str, last: &str| {
            kopiur(
                "SnapshotPolicy",
                json!({
                    "suspend": suspend,
                    "repository": {"kind": "ClusterRepository", "name": "tank"},
                    "retention": {"keepHourly": 24, "keepDaily": 7}
                }),
                json!({
                    "conditions": [
                        {"type": "Ready", "status": ready, "message": "reconciled"},
                        {"type": "LastRunSucceeded", "status": last, "message": "run"}
                    ],
                    "retention": {"activeSnapshotCount": 31},
                    "resolved": {"sources": [{"pvc": "media/config"}]}
                }),
            )
        };
        let healthy = policy(false, "True", "True");
        assert_eq!(
            (healthy.state.as_str(), healthy.state_class),
            ("Active", "ok")
        );
        assert_eq!(stat(&healthy, "Repository").value, "tank");
        assert_eq!(stat(&healthy, "Kept snapshots").value, "31");
        assert_eq!(stat(&healthy, "Kept snapshots").note, "24 hourly, 7 daily");
        assert_eq!(stat(&healthy, "Backs up").value, "media/config");

        assert_eq!(policy(true, "True", "True").state, "Suspended");
        let failed = policy(true, "True", "False");
        assert_eq!(failed.state, "Last run failed");
        assert_eq!(failed.reasons, ["run"]);
        assert_eq!(policy(false, "False", "True").state, "Not ready");
    }

    #[test]
    fn kopiur_snapshot_shows_size_files_and_failure() {
        let snapshot = kopiur(
            "Snapshot",
            json!({"policyRef": {"name": "media"}}),
            json!({
                "phase": "Succeeded",
                "origin": "scheduled",
                "stats": {"sizeBytes": 1_048_576, "filesNew": 3, "filesFailed": 1},
                "timing": {"endTime": "2026-12-25T01:41:01Z", "durationSeconds": 90}
            }),
        );
        assert_eq!(snapshot.state_class, "ok");
        assert_eq!(stat(&snapshot, "Policy").note, "scheduled");
        assert_eq!(stat(&snapshot, "Size").value, "1.0 MiB");
        assert_eq!(stat(&snapshot, "Files").value, "3 new");
        assert_eq!(stat(&snapshot, "Files").note, "1 failed");
        assert_eq!(
            stat(&snapshot, "Finished").timestamp.as_deref(),
            Some("2026-12-25T01:41:01Z")
        );

        let failed = kopiur(
            "Snapshot",
            json!({}),
            json!({"phase": "Failed", "failure": {"message": "repository locked"}}),
        );
        assert_eq!(failed.state_class, "error");
        assert_eq!(failed.reasons, ["repository locked"]);
    }

    #[test]
    fn kopiur_restore_lists_the_outcome_of_each_claim() {
        let restore = kopiur(
            "Restore",
            json!({"source": {"fromPolicy": {"name": "media"}}}),
            json!({
                "phase": "Restoring",
                "resolved": {"resolution": "Snapshot", "kopiaSnapshotID": "9b79"},
                "progress": {"bytesRestored": 2048, "filesRestored": 4},
                "claims": {
                    "a": {
                        "phase": "Populated",
                        "message": "restored",
                        "resolved": {"resolution": "Snapshot", "pinnedAt": "2026-08-19T15:54:43Z"}
                    },
                    "b": {"phase": "Populated", "resolved": {"resolution": "NoSnapshot"}},
                    "c": {"phase": "Failed", "failure": {"message": "out of space"}}
                }
            }),
        );
        assert_eq!(restore.state_class, "pending");
        assert_eq!(stat(&restore, "From policy").value, "media");
        assert_eq!(stat(&restore, "Snapshot").value, "9b79");
        assert_eq!(stat(&restore, "Restored").note, "4 files");
        let outcomes = restore
            .history
            .iter()
            .map(|entry| (entry.state.as_str(), entry.state_class, entry.note.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            outcomes,
            [
                ("Populated", "ok", "restored"),
                ("Left empty", "warning", ""),
                ("Failed", "error", "out of space")
            ]
        );
        assert_eq!(
            restore.history[0].timestamp.as_deref(),
            Some("2026-08-19T15:54:43Z")
        );

        let empty = kopiur(
            "Restore",
            json!({}),
            json!({"phase": "Completed", "resolved": {"resolution": "NoSnapshot"}}),
        );
        assert_eq!(stat(&empty, "Snapshot").value, "None found");
    }

    #[test]
    fn upgrades_show_progress_failures_and_history() {
        let upgrade = |kind: &str, spec: Value, status: Value| {
            operator_summary(&json!({
                "apiVersion": "tuppr.home-operations.com/v1alpha1",
                "kind": kind,
                "spec": spec,
                "status": status
            }))
            .unwrap()
        };
        let talos = upgrade(
            "TalosUpgrade",
            json!({"talos": {"version": "v1.15.0"}}),
            json!({
                "phase": "Failed",
                "message": "upgrade failed",
                "currentNode": "",
                "completedNodes": ["a"],
                "failedNodes": [{"nodeName": "b", "lastError": "timeout"}],
                "history": [{
                    "toVersion": "v1.14.7",
                    "phase": "Completed",
                    "completedAt": "2026-12-06T03:41:37Z"
                }]
            }),
        );
        assert_eq!(talos.state_class, "error");
        assert_eq!(talos.reasons, ["upgrade failed", "b: timeout"]);
        assert_eq!(stat(&talos, "Target version").value, "v1.15.0");
        assert_eq!(stat(&talos, "Nodes upgraded").note, "1 failed");
        assert!(!talos.stats.iter().any(|stat| stat.label == "Working on"));
        assert_eq!(talos.history[0].title, "v1.14.7");

        let kubernetes = upgrade(
            "KubernetesUpgrade",
            json!({"kubernetes": {"version": "v1.38.0"}}),
            json!({
                "phase": "Completed",
                "message": "done",
                "currentVersion": "v1.38.0",
                "completedAt": "2026-12-24T17:17:24Z",
                "history": [{"fromVersion": "v1.37.4", "toVersion": "v1.38.0", "phase": "Completed"}]
            }),
        );
        assert_eq!(kubernetes.state_class, "ok");
        assert!(kubernetes.reasons.is_empty());
        assert_eq!(kubernetes.history[0].title, "v1.37.4 → v1.38.0");
    }

    #[test]
    fn filesystem_and_object_store_describe_daemons_and_pools() {
        let filesystem = operator_summary(&json!({
            "apiVersion": "ceph.rook.io/v1",
            "kind": "CephFilesystem",
            "spec": {
                "metadataServer": {"activeCount": 1, "activeStandby": true},
                "metadataPool": {"replicated": {"size": 3}},
                "dataPools": [
                    {"name": "data0", "failureDomain": "host", "replicated": {"size": 3}}
                ]
            },
            "status": {"phase": "Ready"}
        }))
        .unwrap();
        assert_eq!(stat(&filesystem, "Active metadata servers").value, "1");
        assert_eq!(stat(&filesystem, "Data pool").value, "3 replicas");
        assert_eq!(stat(&filesystem, "Data pool").note, "data0, One per host");

        let store = operator_summary(&json!({
            "apiVersion": "ceph.rook.io/v1",
            "kind": "CephObjectStore",
            "spec": {
                "gateway": {"instances": 2},
                "dataPool": {"erasureCoded": {"dataChunks": 2, "codingChunks": 1}}
            },
            "status": {
                "phase": "Ready",
                "replicas": 1,
                "endpoints": {"insecure": ["http://rgw:80"], "secure": []}
            }
        }))
        .unwrap();
        assert_eq!(stat(&store, "Gateways").value, "1/2");
        assert_eq!(stat(&store, "Endpoint").value, "http://rgw:80");
        assert_eq!(stat(&store, "Data pool").value, "Erasure coded 2+1");
        assert!(store.covers("replicas"));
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
