//! `POST /api/action`: the single mutation endpoint, dispatching by
//! `action`. Talos-specific actions are handled by `talos::talos_mutation`;
//! everything else is a generic per-resource-kind mutation.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use roder_core::{ResourceAction, ResourceKind, SanitizeAction};
use roder_k8s::Backend;
use serde::{Deserialize, Serialize};

use super::talos::talos_mutation;
use super::{bad_gateway, ns_filter, request_caller};
use crate::server::drain_jobs::CancelResult;
use crate::server::AppState;

#[derive(Deserialize, Serialize)]
pub struct ActionRequest {
    pub(crate) action: String,
    key: Option<String>,
    namespace: Option<String>,
    pub(crate) name: Option<String>,
    replicas: Option<i32>,
    yaml: Option<String>,
    pub(crate) force: Option<bool>,
    pub(crate) propagation: Option<roder_core::DeletePropagation>,
    reset: Option<bool>,
    pub(crate) service: Option<String>,
    pub(crate) drain: Option<bool>,
    pub(crate) options: Option<roder_core::DrainOptions>,
    sweep_options: Option<roder_core::SweepOptions>,
    pub(crate) job: Option<u64>,
    pub(crate) executor: Option<String>,
}

/// Single mutation endpoint dispatching by `action`.
pub async fn action(
    State(state): State<AppState>,
    Extension(b): Extension<Arc<Backend>>,
    Extension(identity): Extension<roder_auth::Identity>,
    headers: HeaderMap,
    Json(req): Json<ActionRequest>,
) -> Response {
    let Some(caller) = request_caller(&identity) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    // Audit every mutation with the acting identity.
    let ns = ns_filter(&req.namespace);
    tracing::info!(
        actor = %caller.audit,
        action = %req.action,
        key = req.key.as_deref().unwrap_or("-"),
        namespace = ns.unwrap_or("-"),
        name = req.name.as_deref().unwrap_or("-"),
        "mutation requested"
    );

    if req.action == "drain-cancel" {
        if let Some(response) = crate::server::ha::proxy_to_executor(
            &state,
            &identity,
            req.executor.as_deref(),
            reqwest::Method::POST,
            "/api/action",
            Some(&req),
        )
        .await
        {
            return response;
        }
        let Some(id) = req.job else {
            return (StatusCode::BAD_REQUEST, "missing job").into_response();
        };
        return match state.drain_jobs.cancel(&caller.owner, id) {
            CancelResult::Accepted => (StatusCode::OK, "ok").into_response(),
            CancelResult::NotFound => (StatusCode::NOT_FOUND, "unknown job").into_response(),
            CancelResult::NotCancellable => {
                (StatusCode::CONFLICT, "job is no longer cancellable").into_response()
            }
        };
    }

    let drain_options = if req.action == "drain" {
        let options = req.options.clone().unwrap_or_default();
        if let Err(error) = options.validate() {
            return (StatusCode::BAD_REQUEST, error.to_string()).into_response();
        }
        Some(options)
    } else {
        None
    };
    if req.action == "scale" && req.replicas.is_none() {
        return (StatusCode::BAD_REQUEST, "missing replicas").into_response();
    }

    if let Some(response) =
        talos_mutation(&state, &headers, &identity, &caller.owner, &req, b.clone()).await
    {
        return response;
    }

    let resource_action = ResourceAction::from_api_name(&req.action);
    if resource_action.is_some() {
        let Some(key) = req.key.as_deref() else {
            return (StatusCode::BAD_REQUEST, "missing key").into_response();
        };
        let kind = match b.resource_kind(key) {
            Ok(kind) => kind,
            Err(error) => return (StatusCode::BAD_REQUEST, error.to_string()).into_response(),
        };
        if let Err(error) = validate_resource_action(&req.action, &kind) {
            return (StatusCode::BAD_REQUEST, error).into_response();
        }
        if let Err(error) = validate_flux_options(&req, &kind) {
            return (StatusCode::BAD_REQUEST, error).into_response();
        }
    }

    // `apply` and sanitize actions don't operate on a named resource.
    let res = if req.action == "apply" {
        match req.yaml.as_deref() {
            Some(y) => b.apply_yaml(y).await,
            None => return (StatusCode::BAD_REQUEST, "missing yaml").into_response(),
        }
    } else if req.action == "sanitize-preview" {
        let options = req.sweep_options.unwrap_or_default();
        if !b.can_sanitize(ns, options, SanitizeAction::Preview).await {
            return (StatusCode::FORBIDDEN, "sweep preview is not permitted").into_response();
        }
        return match b.sanitize_preview(ns.map(str::to_string), options).await {
            Ok(summary) => {
                (StatusCode::OK, serde_json::to_string(&summary).unwrap()).into_response()
            }
            Err(e) => bad_gateway(e),
        };
    } else if req.action == "sanitize" {
        let options = req.sweep_options.unwrap_or_default();
        if !b.can_sanitize(ns, options, SanitizeAction::Execute).await {
            return (StatusCode::FORBIDDEN, "sweep is not permitted").into_response();
        }
        return match b.sanitize(ns.map(str::to_string), options).await {
            Ok(summary) => {
                (StatusCode::OK, serde_json::to_string(&summary).unwrap()).into_response()
            }
            Err(e) => bad_gateway(e),
        };
    } else if req.action == "flux-reconcile-all" {
        return match b.flux_reconcile_all(ns).await {
            Ok(summary) => Json(summary).into_response(),
            Err(e) => bad_gateway(e),
        };
    } else if req.action == "drain" {
        let (Some(key), Some(name)) = (req.key.as_deref(), req.name.as_deref()) else {
            return (StatusCode::BAD_REQUEST, "missing key or name").into_response();
        };
        let options = drain_options.expect("drain options validated above");
        if !b
            .can_action(ResourceAction::Drain, key, None, Some(name), Some(&options))
            .await
        {
            return (StatusCode::FORBIDDEN, "drain is not permitted").into_response();
        }
        if let Some(response) =
            crate::server::ha::forward_action_from_target(&state, &headers, &identity, name, &req)
                .await
        {
            return response;
        }
        let lease = match state.ha.as_ref() {
            Some(ha) => match ha.coordinator.acquire(name).await {
                Ok(lease) => Some(lease),
                Err(error) => return (StatusCode::CONFLICT, error.to_string()).into_response(),
            },
            None => None,
        };
        let id = match super::drain::spawn_drain_job(
            &state,
            b,
            super::drain::DrainJobRequest {
                owner: caller.owner,
                key: key.to_string(),
                name: name.to_string(),
                options,
                power: None,
                lease,
            },
        ) {
            Ok(id) => id,
            Err(_) => {
                return (
                    StatusCode::CONFLICT,
                    "a drain is already active for this node",
                )
                    .into_response()
            }
        };
        return (
            StatusCode::OK,
            serde_json::json!({
                "job": id,
                "executor": state.ha.as_ref().map(|ha| ha.pod_name.as_str())
            })
            .to_string(),
        )
            .into_response();
    } else {
        let (Some(key), Some(name)) = (req.key.as_deref(), req.name.as_deref()) else {
            return (StatusCode::BAD_REQUEST, "missing key or name").into_response();
        };
        if let Some(action_kind) = resource_action {
            if !b.can_action(action_kind, key, ns, Some(name), None).await {
                return (
                    StatusCode::FORBIDDEN,
                    format!("action {} is not permitted", req.action),
                )
                    .into_response();
            }
        }
        match req.action.as_str() {
            "delete" => {
                b.delete(key, ns, name, req.force.unwrap_or(false), req.propagation)
                    .await
            }
            "evict" => {
                let Some(ns) = ns else {
                    return (StatusCode::BAD_REQUEST, "missing namespace").into_response();
                };
                b.evict_pod(ns, name).await
            }
            "scale" => {
                let Some(replicas) = req.replicas else {
                    return (StatusCode::BAD_REQUEST, "missing replicas").into_response();
                };
                b.scale(key, ns, name, replicas).await
            }
            "restart" => b.rollout_restart(key, ns, name).await,
            "flux-suspend" => b.flux_suspend(key, ns, name, true).await,
            "flux-resume" => b.flux_suspend(key, ns, name, false).await,
            "cordon" => b.cordon(key, name, true).await,
            "uncordon" => b.cordon(key, name, false).await,
            "flux-reconcile" => {
                b.flux_reconcile(
                    key,
                    ns,
                    name,
                    req.force.unwrap_or(false),
                    req.reset.unwrap_or(false),
                )
                .await
            }
            "flux-reconcile-with-source" => {
                b.flux_reconcile_with_source(
                    key,
                    ns,
                    name,
                    req.force.unwrap_or(false),
                    req.reset.unwrap_or(false),
                )
                .await
            }
            "flux-force" => b.flux_force(key, ns, name).await,
            "flux-reset" => b.flux_reset(key, ns, name).await,
            "eso-refresh" => b.eso_refresh(key, ns, name).await,
            "certificate-renew" => b.certificate_renew(key, ns, name).await,
            "cronjob-trigger" => b.cronjob_trigger(key, ns, name).await,
            "cronjob-suspend" => b.cronjob_suspend(key, ns, name, true).await,
            "cronjob-resume" => b.cronjob_suspend(key, ns, name, false).await,
            "job-rerun" => b.job_rerun(key, ns, name).await,
            "kopiur-snapshot-now" => b.kopiur_snapshot_now(key, ns, name).await,
            "cnpg-backup" => b.cnpg_backup(key, ns, name).await,
            "cnpg-suspend" => b.cnpg_suspend(key, ns, name, true).await,
            "cnpg-resume" => b.cnpg_suspend(key, ns, name, false).await,
            "csr-approve" => b.csr_decide(key, name, true).await,
            "csr-deny" => b.csr_decide(key, name, false).await,
            other => {
                return (StatusCode::BAD_REQUEST, format!("unknown action: {other}"))
                    .into_response()
            }
        }
    };

    match res {
        Ok(()) => (StatusCode::OK, "ok").into_response(),
        Err(e) => bad_gateway(e),
    }
}

fn validate_resource_action(action: &str, kind: &ResourceKind) -> Result<(), String> {
    let Some(action_kind) = ResourceAction::from_api_name(action) else {
        return Ok(());
    };
    if kind.supports(action_kind) {
        Ok(())
    } else {
        Err(format!("action {action} is not supported for {}", kind.key))
    }
}

fn validate_flux_options(req: &ActionRequest, kind: &ResourceKind) -> Result<(), String> {
    if !matches!(
        req.action.as_str(),
        "flux-reconcile" | "flux-reconcile-with-source"
    ) {
        return Ok(());
    }
    if req.force.unwrap_or(false) && !kind.supports(ResourceAction::FluxForce) {
        return Err("force is only supported for HelmRelease reconciliation".into());
    }
    if req.reset.unwrap_or(false) && !kind.supports(ResourceAction::FluxReset) {
        return Err("reset is only supported for HelmRelease reconciliation".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::handlers::fixtures::{
        fake_tokens, prod_state_without_provider, sealed_cookie_header, test_backend,
    };

    fn request(action: &str) -> ActionRequest {
        ActionRequest {
            action: action.into(),
            key: None,
            namespace: None,
            name: None,
            replicas: None,
            yaml: None,
            force: None,
            propagation: None,
            reset: None,
            service: None,
            drain: None,
            options: None,
            sweep_options: None,
            job: None,
            executor: None,
        }
    }

    fn kind(key: &str, group: &str, version: &str, kind: &str) -> ResourceKind {
        ResourceKind {
            key: key.into(),
            group: group.into(),
            version: version.into(),
            kind: kind.into(),
            plural: String::new(),
            namespaced: true,
            category: roder_core::Category::Custom(String::new()),
        }
    }

    #[test]
    fn resource_action_validation_rejects_mismatched_kinds() {
        let service = kind("/v1/Service", "", "v1", "Service");
        assert!(validate_resource_action("restart", &service).is_err());
        assert!(validate_resource_action("eso-refresh", &service).is_err());
        assert!(validate_resource_action("delete", &service).is_ok());
    }

    #[test]
    fn resource_action_validation_accepts_registered_gvks() {
        let deployment = kind("apps/v1/Deployment", "apps", "v1", "Deployment");
        let helm_release = kind(
            "helm.toolkit.fluxcd.io/v2/HelmRelease",
            "helm.toolkit.fluxcd.io",
            "v2",
            "HelmRelease",
        );
        assert!(validate_resource_action("restart", &deployment).is_ok());
        assert!(validate_resource_action("scale", &deployment).is_ok());
        assert!(validate_resource_action("flux-force", &helm_release).is_ok());

        let cluster = kind(
            "postgresql.cnpg.io/v1/Cluster",
            "postgresql.cnpg.io",
            "v1",
            "Cluster",
        );
        let schedule = kind(
            "postgresql.cnpg.io/v1/ScheduledBackup",
            "postgresql.cnpg.io",
            "v1",
            "ScheduledBackup",
        );
        assert!(validate_resource_action("cnpg-backup", &cluster).is_ok());
        assert!(validate_resource_action("cnpg-suspend", &schedule).is_ok());
        assert!(validate_resource_action("cnpg-resume", &schedule).is_ok());
        assert!(validate_resource_action("cnpg-resume", &cluster).is_err());

        let cronjob = kind("batch/v1/CronJob", "batch", "v1", "CronJob");
        assert!(validate_resource_action("cronjob-suspend", &cronjob).is_ok());
        assert!(validate_resource_action("cronjob-resume", &cronjob).is_ok());
        assert!(validate_resource_action("cronjob-suspend", &deployment).is_err());

        let csr = kind(
            "certificates.k8s.io/v1/CertificateSigningRequest",
            "certificates.k8s.io",
            "v1",
            "CertificateSigningRequest",
        );
        assert!(validate_resource_action("csr-approve", &csr).is_ok());
        assert!(validate_resource_action("csr-deny", &csr).is_ok());
        assert!(validate_resource_action("csr-approve", &deployment).is_err());
    }

    #[test]
    fn resource_action_validation_rejects_unsupported_operator_kinds() {
        let alert = kind(
            "notification.toolkit.fluxcd.io/v1/Alert",
            "notification.toolkit.fluxcd.io",
            "v1",
            "Alert",
        );
        let store = kind(
            "external-secrets.io/v1/SecretStore",
            "external-secrets.io",
            "v1",
            "SecretStore",
        );
        assert!(validate_resource_action("flux-reconcile", &alert).is_err());
        assert!(validate_resource_action("flux-suspend", &alert).is_ok());
        assert!(validate_resource_action("eso-refresh", &store).is_err());
    }

    #[test]
    fn flux_options_cannot_bypass_specialized_capabilities() {
        let kustomization = kind(
            "kustomize.toolkit.fluxcd.io/v1/Kustomization",
            "kustomize.toolkit.fluxcd.io",
            "v1",
            "Kustomization",
        );
        let helm_release = kind(
            "helm.toolkit.fluxcd.io/v2/HelmRelease",
            "helm.toolkit.fluxcd.io",
            "v2",
            "HelmRelease",
        );
        let mut reconcile = request("flux-reconcile");
        reconcile.force = Some(true);
        reconcile.reset = Some(true);
        assert!(validate_flux_options(&reconcile, &kustomization).is_err());
        assert!(validate_flux_options(&reconcile, &helm_release).is_ok());
    }

    #[tokio::test]
    async fn drain_cancel_is_owner_scoped_without_requiring_a_backend() {
        let state = prod_state_without_provider();
        let mut owner = fake_tokens();
        owner.identity.subject = "owner-a".into();
        let handle = state
            .drain_jobs
            .create("owner-a".into(), "node-a".into())
            .unwrap();
        let flag = handle.cancel_flag();
        let mut cancel = request("drain-cancel");
        cancel.job = Some(handle.id);

        let response = action(
            State(state.clone()),
            Extension(test_backend()),
            Extension(owner.identity.clone()),
            sealed_cookie_header(&owner),
            Json(cancel),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(flag.load(std::sync::atomic::Ordering::Relaxed));

        let second = state
            .drain_jobs
            .create("owner-a".into(), "node-b".into())
            .unwrap();
        let second_flag = second.cancel_flag();
        let mut foreign = fake_tokens();
        foreign.identity.subject = "owner-b".into();
        let mut cancel = request("drain-cancel");
        cancel.job = Some(second.id);
        let response = action(
            State(state),
            Extension(test_backend()),
            Extension(foreign.identity.clone()),
            sealed_cookie_header(&foreign),
            Json(cancel),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(!second_flag.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[tokio::test]
    async fn drain_cancel_reports_non_cancellable_power_phase() {
        let state = prod_state_without_provider();
        let mut owner = fake_tokens();
        owner.identity.subject = "owner-a".into();
        let handle = state
            .drain_jobs
            .create("owner-a".into(), "node-a".into())
            .unwrap();
        assert!(handle.begin_non_cancellable());
        let mut cancel = request("drain-cancel");
        cancel.job = Some(handle.id);

        let response = action(
            State(state),
            Extension(test_backend()),
            Extension(owner.identity.clone()),
            sealed_cookie_header(&owner),
            Json(cancel),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn drain_options_are_rejected_before_backend_resolution() {
        let state = prod_state_without_provider();
        let tokens = fake_tokens();
        let mut drain = request("drain");
        drain.key = Some("nodes.v1.".into());
        drain.name = Some("node-a".into());
        drain.options = Some(roder_core::DrainOptions {
            timeout_secs: roder_core::DRAIN_TIMEOUT_MAX_SECS + 1,
            ..Default::default()
        });

        let response = action(
            State(state),
            Extension(test_backend()),
            Extension(tokens.identity.clone()),
            sealed_cookie_header(&tokens),
            Json(drain),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn scale_requires_replicas() {
        let state = prod_state_without_provider();
        let tokens = fake_tokens();
        let mut scale = request("scale");
        scale.key = Some("deployments.v1.apps".into());
        scale.namespace = Some("default".into());
        scale.name = Some("api".into());

        let response = action(
            State(state),
            Extension(test_backend()),
            Extension(tokens.identity.clone()),
            sealed_cookie_header(&tokens),
            Json(scale),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
}
