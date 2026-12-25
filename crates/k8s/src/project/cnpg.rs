//! CloudNativePG row projectors.

use roder_core::RowStatus;
use serde_json::Value;

use super::accessors::{int_at, parse_timestamp, str_at};

pub(crate) fn cluster_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let instances = int_at(data, &["status", "instances"])
        .or_else(|| int_at(data, &["spec", "instances"]))
        .unwrap_or(1);
    let ready = int_at(data, &["status", "readyInstances"]).unwrap_or(0);
    let primary = str_at(data, &["status", "currentPrimary"]).unwrap_or_default();
    let phase = str_at(data, &["status", "phase"]).unwrap_or_default();
    let image = str_at(data, &["status", "image"])
        .or_else(|| str_at(data, &["spec", "imageName"]))
        .unwrap_or_default();
    let status = cluster_phase_status(&phase, ready, instances);
    (
        vec![
            instances.to_string(),
            format!("{ready}/{instances}"),
            primary,
            phase,
            image,
        ],
        status,
    )
}

pub(crate) fn backup_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let cluster = str_at(data, &["spec", "cluster", "name"]).unwrap_or_default();
    let method = str_at(data, &["status", "method"])
        .or_else(|| str_at(data, &["spec", "method"]))
        .unwrap_or_else(|| "barmanObjectStore".to_string());
    let phase = str_at(data, &["status", "phase"]).unwrap_or_default();
    let started = str_at(data, &["status", "startedAt"]).unwrap_or_default();
    let completed = str_at(data, &["status", "stoppedAt"]).unwrap_or_default();
    let status = backup_phase_status(&phase);
    (vec![cluster, method, phase, started, completed], status)
}

pub(crate) fn scheduled_backup_cells(data: &Value) -> (Vec<String>, RowStatus) {
    scheduled_backup_cells_at(data, time::OffsetDateTime::now_utc())
}

fn scheduled_backup_cells_at(data: &Value, now: time::OffsetDateTime) -> (Vec<String>, RowStatus) {
    let cluster = str_at(data, &["spec", "cluster", "name"]).unwrap_or_default();
    let schedule = str_at(data, &["spec", "schedule"]).unwrap_or_default();
    let suspended = data
        .pointer("/spec/suspend")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let last_schedule = str_at(data, &["status", "lastScheduleTime"]).unwrap_or_default();
    let next_schedule = str_at(data, &["status", "nextScheduleTime"]).unwrap_or_default();
    let error = str_at(data, &["status", "error"]).unwrap_or_default();
    let missed_schedule = parse_timestamp(&next_schedule).is_some_and(|next| next < now);
    let status = if !error.is_empty() {
        RowStatus::Error
    } else if suspended || missed_schedule {
        RowStatus::Warn
    } else if last_schedule.is_empty() && next_schedule.is_empty() {
        RowStatus::Pending
    } else {
        RowStatus::Ok
    };
    (
        vec![
            cluster,
            schedule,
            suspended.to_string(),
            last_schedule,
            next_schedule,
            error,
        ],
        status,
    )
}

pub(crate) fn pooler_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let cluster = str_at(data, &["spec", "cluster", "name"]).unwrap_or_default();
    let type_ = str_at(data, &["spec", "type"]).unwrap_or_default();
    let desired_instances = int_at(data, &["spec", "instances"]).unwrap_or(1);
    let reported_instances = int_at(data, &["status", "instances"]);
    let instances = reported_instances.unwrap_or(desired_instances);
    let phase = str_at(data, &["status", "phase"]).unwrap_or_default();
    let reason = str_at(data, &["status", "phaseReason"])
        .or_else(|| str_at(data, &["status", "error"]))
        .unwrap_or_default();
    let status = match phase.to_ascii_lowercase().as_str() {
        "active" if reported_instances.is_some_and(|reported| reported < desired_instances) => {
            RowStatus::Pending
        }
        "active" => RowStatus::Ok,
        "paused" => RowStatus::Warn,
        "inactive" => RowStatus::Pending,
        "failed" => RowStatus::Error,
        _ => RowStatus::Unknown,
    };
    (
        vec![cluster, type_, instances.to_string(), phase, reason],
        status,
    )
}

/// The Barman Cloud plugin tracks one recovery window per backed-up server. With
/// several, the cells show the worst: the oldest last backup and the latest
/// first recovery point.
pub(crate) fn object_store_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let destination = str_at(data, &["spec", "configuration", "destinationPath"]);
    let retention = str_at(data, &["spec", "retentionPolicy"]).unwrap_or_default();
    let windows = data
        .pointer("/status/serverRecoveryWindow")
        .and_then(Value::as_object);

    let mut servers = Vec::new();
    let mut recoverable = Vec::new();
    let mut backups = Vec::new();
    let mut failing = Vec::new();
    for (server, window) in windows.into_iter().flatten() {
        let time = |key| {
            let value = str_at(window, &[key])?;
            Some((parse_timestamp(&value)?, value))
        };
        let succeeded = time("lastSuccessfulBackupTime");
        let failed = time("lastFailedBackupTime");
        if failed.is_some() && failed > succeeded {
            failing.push(server.as_str());
        }
        servers.push(server.as_str());
        recoverable.extend(time("firstRecoverabilityPoint"));
        backups.extend(succeeded);
    }

    let status = if !failing.is_empty() {
        RowStatus::Error
    } else if servers.is_empty() {
        RowStatus::Unknown
    } else if backups.len() < servers.len() {
        RowStatus::Pending
    } else {
        RowStatus::Ok
    };
    let message = if failing.is_empty() {
        String::new()
    } else {
        format!("Last backup failed: {}", failing.join(", "))
    };
    let text = |time: Option<(time::OffsetDateTime, String)>| {
        time.map(|(_, value)| value).unwrap_or_default()
    };
    (
        vec![
            destination.unwrap_or_default(),
            retention,
            servers.join("\n"),
            text(recoverable.into_iter().max()),
            text(backups.into_iter().min()),
            message,
        ],
        status,
    )
}

pub(crate) fn failover_quorum_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let method = str_at(data, &["status", "method"]).unwrap_or_default();
    let primary = str_at(data, &["status", "primary"]).unwrap_or_default();
    let required = int_at(data, &["status", "standbyNumber"]).unwrap_or(0);
    let standbys = data
        .pointer("/status/standbyNames")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    let status = if primary.is_empty() {
        RowStatus::Pending
    } else if (standbys.len() as i64) < required {
        RowStatus::Warn
    } else {
        RowStatus::Ok
    };
    (
        vec![primary, method, required.to_string(), standbys.join("\n")],
        status,
    )
}

/// ImageCatalog and ClusterImageCatalog: pure configuration, so no health.
pub(crate) fn image_catalog_cells(data: &Value) -> (Vec<String>, RowStatus) {
    let images = data
        .pointer("/spec/images")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| Some((int_at(entry, &["major"])?, str_at(entry, &["image"])?)))
        .collect::<std::collections::BTreeMap<_, _>>();
    let majors = images
        .keys()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let images = images.into_values().collect::<Vec<_>>().join("\n");
    (vec![majors, images], RowStatus::Ok)
}

fn cluster_phase_status(phase: &str, ready: i64, instances: i64) -> RowStatus {
    let phase = phase.to_ascii_lowercase();
    if phase.contains("unrecoverable")
        || phase.contains("invalid")
        || phase.contains("unable to create")
        || phase.contains("plugin rollout failed")
        || phase.contains("unknown state")
    {
        RowStatus::Error
    } else if phase.contains("degraded")
        || phase.contains("upgrade delayed")
        || phase.contains("waiting for user action")
    {
        RowStatus::Warn
    } else if phase.contains("healthy") {
        replica_status(ready, instances)
    } else if phase.is_empty() {
        RowStatus::Unknown
    } else {
        RowStatus::Pending
    }
}

fn backup_phase_status(phase: &str) -> RowStatus {
    match phase.to_ascii_lowercase().as_str() {
        "completed" | "succeeded" => RowStatus::Done,
        "pending" | "running" | "started" | "finalizing" => RowStatus::Pending,
        "failed" | "error" | "walarchivingfailing" | "invalid backup definition" => {
            RowStatus::Error
        }
        _ => RowStatus::Unknown,
    }
}

fn replica_status(ready: i64, instances: i64) -> RowStatus {
    if instances > 0 && ready >= instances {
        RowStatus::Ok
    } else {
        RowStatus::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn object_store_health_follows_the_latest_backup_of_each_server() {
        let store = |windows: Value| {
            json!({
                "spec": {
                    "retentionPolicy": "14d",
                    "configuration": {"destinationPath": "s3://cnpg/"}
                },
                "status": {"serverRecoveryWindow": windows}
            })
        };
        let healthy = json!({
            "firstRecoverabilityPoint": "2026-12-11T00:34:53Z",
            "lastFailedBackupTime": "2026-10-13T23:48:21Z",
            "lastSuccessfulBackupTime": "2026-12-25T00:34:46Z"
        });
        let failing = json!({
            "firstRecoverabilityPoint": "2026-12-12T00:00:00Z",
            "lastFailedBackupTime": "2026-12-25T00:00:00Z",
            "lastSuccessfulBackupTime": "2026-12-24T00:00:00Z"
        });

        let (cells, status) = object_store_cells(&store(json!({"postgres": healthy})));
        assert_eq!(
            cells,
            [
                "s3://cnpg/",
                "14d",
                "postgres",
                "2026-12-11T00:34:53Z",
                "2026-12-25T00:34:46Z",
                ""
            ]
        );
        assert_eq!(status, RowStatus::Ok);

        let both = store(json!({"a": healthy, "b": failing}));
        let (cells, status) = object_store_cells(&both);
        assert_eq!(cells[3], "2026-12-12T00:00:00Z");
        assert_eq!(cells[4], "2026-12-24T00:00:00Z");
        assert_eq!(cells[5], "Last backup failed: b");
        assert_eq!(status, RowStatus::Error);

        let never = store(json!({"postgres": {}}));
        assert_eq!(object_store_cells(&never).1, RowStatus::Pending);
        assert_eq!(object_store_cells(&json!({})).1, RowStatus::Unknown);
    }

    #[test]
    fn failover_quorum_warns_when_standbys_run_short() {
        let quorum = |required: i64| {
            json!({"status": {
                "method": "ANY",
                "primary": "app-1",
                "standbyNumber": required,
                "standbyNames": ["app-2", "app-3"]
            }})
        };
        let (cells, status) = failover_quorum_cells(&quorum(1));
        assert_eq!(cells, ["app-1", "ANY", "1", "app-2\napp-3"]);
        assert_eq!(status, RowStatus::Ok);
        assert_eq!(failover_quorum_cells(&quorum(3)).1, RowStatus::Warn);
        assert_eq!(failover_quorum_cells(&json!({})).1, RowStatus::Pending);
    }

    #[test]
    fn image_catalog_lists_majors_in_order() {
        let catalog = json!({"spec": {"images": [
            {"major": 18, "image": "postgresql:18"},
            {"major": 9, "image": "postgresql:9"}
        ]}});
        assert_eq!(
            image_catalog_cells(&catalog).0,
            ["9, 18", "postgresql:9\npostgresql:18"]
        );
    }

    #[test]
    fn healthy_cluster_surfaces_instance_readiness() {
        let data = json!({
            "spec": {"instances": 3, "imageName": "ghcr.io/cloudnative-pg/postgresql:18"},
            "status": {
                "readyInstances": 3,
                "currentPrimary": "app-1",
                "phase": "Cluster in healthy state"
            }
        });
        let (cells, status) = cluster_cells(&data);

        assert_eq!(
            cells,
            [
                "3",
                "3/3",
                "app-1",
                "Cluster in healthy state",
                "ghcr.io/cloudnative-pg/postgresql:18"
            ]
        );
        assert_eq!(status, RowStatus::Ok);
    }

    #[test]
    fn healthy_phase_with_missing_replica_is_pending() {
        let data = json!({
            "spec": {"instances": 3},
            "status": {"readyInstances": 2, "phase": "Cluster in healthy state"}
        });

        assert_eq!(cluster_cells(&data).1, RowStatus::Pending);
    }

    #[test]
    fn failed_backup_is_an_error() {
        let data = json!({
            "spec": {"cluster": {"name": "app"}},
            "status": {"phase": "failed", "startedAt": "2026-09-04T01:00:00Z"}
        });
        let (cells, status) = backup_cells(&data);

        assert_eq!(cells[0], "app");
        assert_eq!(cells[2], "failed");
        assert_eq!(status, RowStatus::Error);
    }

    #[test]
    fn completed_backup_is_done() {
        let data = json!({"status": {"phase": "completed"}});

        assert_eq!(backup_cells(&data).1, RowStatus::Done);
    }

    #[test]
    fn suspended_schedule_is_a_warning() {
        let data = json!({
            "spec": {"cluster": {"name": "app"}, "schedule": "0 0 2 * * *", "suspend": true},
            "status": {"lastScheduleTime": "2026-09-04T02:00:00Z"}
        });
        let (cells, status) = scheduled_backup_cells(&data);

        assert_eq!(
            cells,
            ["app", "0 0 2 * * *", "true", "2026-09-04T02:00:00Z", "", ""]
        );
        assert_eq!(status, RowStatus::Warn);
    }

    #[test]
    fn overdue_schedule_is_a_warning() {
        let data = json!({
            "spec": {"cluster": {"name": "app"}, "schedule": "0 0 2 * * *"},
            "status": {
                "lastScheduleTime": "2026-09-03T02:00:00Z",
                "nextScheduleTime": "2026-09-04T02:00:00Z"
            }
        });
        let now = parse_timestamp("2026-09-05T00:00:00Z").unwrap();

        assert_eq!(scheduled_backup_cells_at(&data, now).1, RowStatus::Warn);
    }

    #[test]
    fn failing_over_is_transitional_not_failed() {
        let data = json!({
            "spec": {"instances": 3},
            "status": {"instances": 3, "readyInstances": 1, "phase": "Failing over"}
        });

        assert_eq!(cluster_cells(&data).1, RowStatus::Pending);
    }

    #[test]
    fn active_pooler_below_desired_instances_is_pending() {
        let data = json!({
            "spec": {"cluster": {"name": "app"}, "type": "rw", "instances": 3},
            "status": {"instances": 2, "phase": "active"}
        });
        let (cells, status) = pooler_cells(&data);

        assert_eq!(cells, ["app", "rw", "2", "active", ""]);
        assert_eq!(status, RowStatus::Pending);
    }

    #[test]
    fn active_pooler_at_or_above_desired_instances_is_ok() {
        for reported_instances in [3, 4] {
            let data = json!({
                "spec": {"instances": 3},
                "status": {"instances": reported_instances, "phase": "active"}
            });

            assert_eq!(pooler_cells(&data).1, RowStatus::Ok);
        }
    }

    #[test]
    fn active_pooler_without_report_uses_desired_instances() {
        let data = json!({
            "spec": {"cluster": {"name": "app"}, "type": "rw", "instances": 3},
            "status": {"phase": "active"}
        });
        let (cells, status) = pooler_cells(&data);

        assert_eq!(cells, ["app", "rw", "3", "active", ""]);
        assert_eq!(status, RowStatus::Ok);
    }

    #[test]
    fn active_pooler_with_reported_zero_uses_default_desired_instances() {
        let data = json!({
            "status": {"instances": 0, "phase": "active"}
        });
        let (cells, status) = pooler_cells(&data);

        assert_eq!(cells, ["", "", "0", "active", ""]);
        assert_eq!(status, RowStatus::Pending);
    }
}
