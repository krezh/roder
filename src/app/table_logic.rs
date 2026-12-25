//! Sort/filter logic shared by every resource-row list: the desktop grid
//! (`kind_table.rs`) and the mobile card lists. Kept as pure functions over
//! `ResourceRow` so both rendering layers can never disagree on ordering or
//! filtering behavior.

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};

use leptos::prelude::{GetUntracked, GetValue, RwSignal, StoredValue};
use roder_core::{ResourceRow, RowStatus};

use crate::app::columns::{column_kind, ColumnKind};
use crate::app::components::table::cmp_cell;
use crate::app::state::{CtxMenu, DetailTarget, SortKey};

/// Where the keyboard cursor lands after moving `delta` rows.
///
/// The cursor is stored as a uid rather than an index because rows stream in
/// and out over SSE continuously: an index cursor would slide onto a different
/// resource every time a row was inserted above it. The index is derived here,
/// per motion, from the current `shown` order.
///
/// A cursor whose row has vanished (deleted, or filtered out) restarts from the
/// nearest end, and motion clamps rather than wrapping — vim's behaviour, so
/// holding `j` parks on the last row instead of cycling back to the top.
pub(crate) fn move_cursor(shown: &[String], current: Option<&str>, delta: isize) -> Option<String> {
    if shown.is_empty() {
        return None;
    }
    let last = shown.len() as isize - 1;
    let from = match current.and_then(|uid| shown.iter().position(|u| u == uid)) {
        Some(i) => i as isize,
        // No cursor yet, or it pointed at a row that is gone. Entering from
        // nothing should land on the first row for a downward motion and the
        // last for an upward one, so bias the origin against the travel.
        None if delta >= 0 => -1,
        None => shown.len() as isize,
    };
    Some(shown[(from + delta).clamp(0, last) as usize].clone())
}

/// Natural (human) sort: numeric runs in strings are compared by value so that
/// "osd-2" < "osd-10" rather than "osd-10" < "osd-2" (lexicographic order).
pub(crate) fn nat_cmp(a: &str, b: &str) -> Ordering {
    let mut a = a;
    let mut b = b;
    loop {
        match (a.is_empty(), b.is_empty()) {
            (true, true) => return Ordering::Equal,
            (true, false) => return Ordering::Less,
            (false, true) => return Ordering::Greater,
            _ => {}
        }
        let a_digit = a.starts_with(|c: char| c.is_ascii_digit());
        let b_digit = b.starts_with(|c: char| c.is_ascii_digit());
        if a_digit && b_digit {
            let an = a.find(|c: char| !c.is_ascii_digit()).unwrap_or(a.len());
            let bn = b.find(|c: char| !c.is_ascii_digit()).unwrap_or(b.len());
            let av: u64 = a[..an].parse().unwrap_or(0);
            let bv: u64 = b[..bn].parse().unwrap_or(0);
            let ord = av.cmp(&bv);
            if ord != Ordering::Equal {
                return ord;
            }
            a = &a[an..];
            b = &b[bn..];
        } else {
            let ac = a.chars().next().unwrap();
            let bc = b.chars().next().unwrap();
            let ord = ac.cmp(&bc);
            if ord != Ordering::Equal {
                return ord;
            }
            a = &a[ac.len_utf8()..];
            b = &b[bc.len_utf8()..];
        }
    }
}

/// Filter (problems-only + name substring) and sort rows into the uids to
/// display, in order. `filter_text_lower` must already be lowercased. Takes
/// an iterator (not a `&HashMap`) so callers whose rows live in a
/// differently-shaped map (e.g. keyed by kind-prefixed uid, or wrapping each
/// row in extra fields) don't have to clone into a fresh `HashMap` just to
/// call this.
pub(crate) fn shown_uids<'a>(
    rows: impl IntoIterator<Item = &'a ResourceRow>,
    sort_key: SortKey,
    asc: bool,
    only_problems: bool,
    status_filter: Option<RowStatus>,
    filter_text_lower: &str,
) -> Vec<String> {
    let mut v: Vec<&ResourceRow> = rows
        .into_iter()
        .filter(|r| !only_problems || matches!(r.status, RowStatus::Error | RowStatus::Warn))
        .filter(|r| status_filter.is_none_or(|f| r.status == f))
        .filter(|r| {
            filter_text_lower.is_empty() || r.name.to_lowercase().contains(filter_text_lower)
        })
        .collect();
    v.sort_by(|a, b| {
        let ord = compare_rows(a, b, sort_key);
        if asc {
            ord
        } else {
            ord.reverse()
        }
    });
    v.into_iter().map(|r| r.uid.clone()).collect()
}

/// The mixed-kind equivalent of [`shown_uids`], preserving each map key rather
/// than returning the row's raw uid.
pub(crate) fn shown_row_keys<'a>(
    rows: impl IntoIterator<Item = (&'a String, &'a ResourceRow)>,
    sort_key: SortKey,
    asc: bool,
    only_problems: bool,
    status_filter: Option<RowStatus>,
    filter_text_lower: &str,
) -> Vec<String> {
    let mut rows = rows
        .into_iter()
        .filter(|(_, row)| {
            !only_problems || matches!(row.status, RowStatus::Error | RowStatus::Warn)
        })
        .filter(|(_, row)| status_filter.is_none_or(|f| row.status == f))
        .filter(|(_, row)| {
            filter_text_lower.is_empty() || row.name.to_lowercase().contains(filter_text_lower)
        })
        .collect::<Vec<_>>();
    rows.sort_by(|(a_key, a), (b_key, b)| {
        let ord = compare_rows(a, b, sort_key).then_with(|| a_key.cmp(b_key));
        if asc {
            ord
        } else {
            ord.reverse()
        }
    });
    rows.into_iter().map(|(key, _)| key.clone()).collect()
}

fn compare_rows(a: &ResourceRow, b: &ResourceRow, sort_key: SortKey) -> Ordering {
    match sort_key {
        SortKey::Namespace => nat_cmp(
            a.namespace.as_deref().unwrap_or(""),
            b.namespace.as_deref().unwrap_or(""),
        )
        .then_with(|| nat_cmp(&a.name, &b.name)),
        SortKey::Name => nat_cmp(&a.name, &b.name),
        SortKey::Age => a
            .created
            .cmp(&b.created)
            .then_with(|| nat_cmp(&a.name, &b.name)),
        SortKey::Cell(i) => {
            cmp_cell(a.cells.get(i), b.cells.get(i)).then_with(|| nat_cmp(&a.name, &b.name))
        }
    }
    .then_with(|| a.uid.cmp(&b.uid))
}

/// Pick up to 2 columns to surface on a mobile card: the kind's `preferred`
/// ones (see [`crate::app::columns::summary_columns`]), then a state column (see
/// [`crate::app::columns::ColumnKind::is_state`]) if none is shown yet, then fill
/// the remaining slot in column order, skipping the identity columns the card
/// already shows. Returns (label, value, kind) triples.
pub(crate) fn surfaced_cells(
    columns: &[String],
    cells: &[String],
    preferred: &[&str],
) -> Vec<(String, String, ColumnKind)> {
    let mut idx: Vec<usize> = preferred
        .iter()
        .filter_map(|wanted| columns.iter().position(|column| column == wanted))
        .take(2)
        .collect();
    if !idx.iter().any(|i| column_kind(&columns[*i]).is_state()) && idx.len() < 2 {
        idx.extend(columns.iter().position(|c| column_kind(c).is_state()));
    }
    for (i, column) in columns.iter().enumerate() {
        if idx.len() >= 2 {
            break;
        }
        if !idx.contains(&i) && !column_kind(column).is_identity() {
            idx.push(i);
        }
    }
    idx.into_iter()
        .filter_map(|i| {
            let label = columns.get(i)?.clone();
            let value = cells.get(i).cloned().unwrap_or_default();
            let kind = column_kind(&label);
            Some((label, value, kind))
        })
        .collect()
}

pub(crate) fn node_is_control_plane(row: &ResourceRow) -> bool {
    row.labels
        .contains_key("node-role.kubernetes.io/control-plane")
        || row.labels.contains_key("node-role.kubernetes.io/master")
}

/// Resolve a set of selected uids (single-kind table: every row shares `key`)
/// into bulk-action targets — shared by every mobile list's "do_bulk" closure.
pub(crate) fn bulk_targets(
    key: &str,
    rows: &HashMap<String, ResourceRow>,
    uids: &BTreeSet<String>,
) -> Vec<DetailTarget> {
    rows.values()
        .filter(|r| uids.contains(&r.uid))
        .map(|r| DetailTarget {
            key: key.to_string(),
            namespace: r.namespace.clone(),
            name: r.name.clone(),
        })
        .collect()
}

pub(crate) struct ResolvedActionTargets {
    pub(crate) uids: Vec<String>,
    pub(crate) targets: Vec<DetailTarget>,
}

/// Resolve the clicked row or its active multi-selection into action targets.
/// `row_targets` supplies kind-aware metadata for mixed-kind tables.
pub(crate) fn resolve_action_targets(
    clicked_uid: &str,
    clicked_target: &DetailTarget,
    selected: Option<&BTreeSet<String>>,
    rows: &HashMap<String, ResourceRow>,
    row_targets: &HashMap<String, DetailTarget>,
) -> ResolvedActionTargets {
    let uids = match selected {
        Some(selected) if selected.len() > 1 && selected.contains(clicked_uid) => {
            selected.iter().cloned().collect()
        }
        _ => vec![clicked_uid.to_string()],
    };
    let targets = uids
        .iter()
        .filter_map(|uid| {
            row_targets.get(uid).cloned().or_else(|| {
                rows.get(uid).map(|row| DetailTarget {
                    key: clicked_target.key.clone(),
                    namespace: row.namespace.clone(),
                    name: row.name.clone(),
                })
            })
        })
        .collect::<Vec<_>>();

    ResolvedActionTargets {
        uids,
        targets: if targets.is_empty() {
            vec![clicked_target.clone()]
        } else {
            targets
        },
    }
}

pub(crate) fn resolve_current_action_targets(
    menu: &CtxMenu,
    table_selected: StoredValue<Option<RwSignal<BTreeSet<String>>>>,
    table_rows: StoredValue<Option<RwSignal<HashMap<String, ResourceRow>>>>,
    table_targets: StoredValue<Option<RwSignal<HashMap<String, DetailTarget>>>>,
) -> ResolvedActionTargets {
    let selected = table_selected
        .get_value()
        .map(|signal| signal.get_untracked());
    let rows = table_rows
        .get_value()
        .map(|signal| signal.get_untracked())
        .unwrap_or_default();
    let targets = table_targets
        .get_value()
        .map(|signal| signal.get_untracked())
        .unwrap_or_default();
    resolve_action_targets(&menu.uid, &menu.target, selected.as_ref(), &rows, &targets)
}

#[cfg(test)]
mod tests {
    use super::{move_cursor, node_is_control_plane, resolve_action_targets, surfaced_cells};
    use crate::app::columns::ColumnKind;
    use crate::app::state::DetailTarget;
    use roder_core::{ResourceRow, RowStatus};
    use std::collections::{BTreeMap, BTreeSet, HashMap};

    fn uids(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("uid-{i}")).collect()
    }

    #[test]
    fn cursor_steps_and_takes_a_count() {
        let shown = uids(5);
        assert_eq!(move_cursor(&shown, Some("uid-1"), 1).unwrap(), "uid-2");
        assert_eq!(move_cursor(&shown, Some("uid-3"), -1).unwrap(), "uid-2");
        assert_eq!(move_cursor(&shown, Some("uid-0"), 3).unwrap(), "uid-3");
    }

    #[test]
    fn cursor_clamps_instead_of_wrapping() {
        let shown = uids(3);
        assert_eq!(move_cursor(&shown, Some("uid-2"), 1).unwrap(), "uid-2");
        assert_eq!(move_cursor(&shown, Some("uid-0"), -1).unwrap(), "uid-0");
        // A count that overshoots lands on the end, not out of bounds.
        assert_eq!(move_cursor(&shown, Some("uid-0"), 99).unwrap(), "uid-2");
        assert_eq!(move_cursor(&shown, Some("uid-2"), -99).unwrap(), "uid-0");
    }

    #[test]
    fn first_motion_enters_from_the_matching_end() {
        let shown = uids(4);
        // `j` with no cursor yet starts at the top, `k` at the bottom.
        assert_eq!(move_cursor(&shown, None, 1).unwrap(), "uid-0");
        assert_eq!(move_cursor(&shown, None, -1).unwrap(), "uid-3");
    }

    /// Rows disappear constantly over SSE; a cursor left pointing at a deleted
    /// row must not strand the keyboard.
    #[test]
    fn vanished_cursor_row_re_enters_the_list() {
        let shown = uids(3);
        assert_eq!(move_cursor(&shown, Some("uid-gone"), 1).unwrap(), "uid-0");
    }

    #[test]
    fn empty_table_has_no_cursor() {
        assert!(move_cursor(&[], None, 1).is_none());
        assert!(move_cursor(&[], Some("uid-0"), -1).is_none());
    }

    fn row(uid: &str, name: &str) -> ResourceRow {
        ResourceRow {
            uid: uid.to_string(),
            namespace: Some("default".to_string()),
            name: name.to_string(),
            created: None,
            cells: Vec::new(),
            trends: Vec::new(),
            status: RowStatus::Ok,
            suspended: false,
            labels: BTreeMap::new(),
        }
    }

    #[test]
    fn action_targets_preserve_each_selected_rows_kind() {
        let deployment_uid = "apps/v1/Deployment/deploy-uid";
        let service_uid = "/v1/Service/service-uid";
        let rows = HashMap::from([
            (deployment_uid.to_string(), row("deploy-uid", "api")),
            (service_uid.to_string(), row("service-uid", "api")),
        ]);
        let row_targets = HashMap::from([
            (
                deployment_uid.to_string(),
                DetailTarget {
                    key: "apps/v1/Deployment".to_string(),
                    namespace: Some("default".to_string()),
                    name: "api".to_string(),
                },
            ),
            (
                service_uid.to_string(),
                DetailTarget {
                    key: "/v1/Service".to_string(),
                    namespace: Some("default".to_string()),
                    name: "api".to_string(),
                },
            ),
        ]);
        let selected = BTreeSet::from([deployment_uid.to_string(), service_uid.to_string()]);

        let resolved = resolve_action_targets(
            deployment_uid,
            row_targets.get(deployment_uid).unwrap(),
            Some(&selected),
            &rows,
            &row_targets,
        );

        assert_eq!(resolved.targets.len(), 2);
        assert_eq!(resolved.targets[0].key, "/v1/Service");
        assert_eq!(resolved.targets[1].key, "apps/v1/Deployment");
    }

    #[test]
    fn mixed_kind_sorting_returns_merged_keys() {
        let rows = HashMap::from([
            ("/v1/Pod/same".to_string(), row("same", "pod")),
            ("/v1/Service/same".to_string(), row("same", "service")),
        ]);

        let keys = super::shown_row_keys(
            rows.iter(),
            crate::app::state::SortKey::Name,
            true,
            false,
            None,
            "",
        );

        assert_eq!(keys, ["/v1/Pod/same", "/v1/Service/same"]);
    }

    #[test]
    fn mobile_surfaced_cells_skip_identity_and_age_columns() {
        let columns = ["Namespace", "Name", "Ready", "Node", "Age"].map(str::to_string);
        let cells =
            ["default", "api", "True", "worker-1", "2026-01-01T00:00:00Z"].map(str::to_string);

        assert_eq!(
            surfaced_cells(&columns, &cells, &[]),
            vec![
                ("Ready".to_string(), "True".to_string(), ColumnKind::Status,),
                (
                    "Node".to_string(),
                    "worker-1".to_string(),
                    ColumnKind::Plain,
                ),
            ]
        );
    }

    #[test]
    fn mobile_surfaced_cells_prefer_the_kinds_own_columns() {
        let columns = ["Name", "Ready", "Status", "Restarts", "Age"].map(str::to_string);
        let cells = ["api", "1/1", "Running", "3", "1h"].map(str::to_string);
        let labels = |preferred: &[&str]| {
            surfaced_cells(&columns, &cells, preferred)
                .into_iter()
                .map(|(label, _, _)| label)
                .collect::<Vec<_>>()
        };
        assert_eq!(labels(&["Status", "Restarts"]), ["Status", "Restarts"]);
        // Columns this table lacks leave room for the generic choice.
        assert_eq!(labels(&["Restarts", "Missing"]), ["Restarts", "Ready"]);
        assert_eq!(labels(&["Missing"]), ["Ready", "Status"]);
    }

    #[test]
    fn mobile_surfaced_cells_prioritize_attachment_status() {
        let columns = ["Name", "Attacher", "PV", "Node", "Attached", "Age"].map(str::to_string);
        let cells = [
            "csi-123",
            "csi.example.com",
            "pv-data",
            "worker-1",
            "false",
            "1h",
        ]
        .map(str::to_string);

        assert_eq!(
            surfaced_cells(&columns, &cells, &[]),
            vec![
                (
                    "Attached".to_string(),
                    "false".to_string(),
                    ColumnKind::Bool,
                ),
                (
                    "Attacher".to_string(),
                    "csi.example.com".to_string(),
                    ColumnKind::Plain,
                ),
            ]
        );
    }

    #[test]
    fn control_plane_detection_supports_current_and_legacy_labels() {
        let mut current = row("current", "node-a");
        current.labels.insert(
            "node-role.kubernetes.io/control-plane".into(),
            String::new(),
        );
        let mut legacy = row("legacy", "node-b");
        legacy
            .labels
            .insert("node-role.kubernetes.io/master".into(), String::new());

        assert!(node_is_control_plane(&current));
        assert!(node_is_control_plane(&legacy));
        assert!(!node_is_control_plane(&row("worker", "node-c")));
    }
}
