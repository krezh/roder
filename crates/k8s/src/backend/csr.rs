//! CertificateSigningRequest decisions: approve or deny through the `approval`
//! subresource, plus the per-signer RBAC check the API server applies to them.

use k8s_openapi::api::authorization::v1::{
    ResourceAttributes, SelfSubjectAccessReview, SelfSubjectAccessReviewSpec,
};
use kube::api::{Api, DynamicObject, PostParams};
use roder_core::{csr_state, CsrState};
use serde_json::{json, Value};

use super::{api_err, now_rfc3339, Backend};
use crate::client::K8sError;

impl Backend {
    /// Approve or deny a pending request. Kubernetes never lets a decision be
    /// changed, so the object read here is sent back with its resourceVersion:
    /// a decision made in the meantime causes a conflict instead of a second one.
    pub async fn csr_decide(&self, key: &str, name: &str, approve: bool) -> Result<(), K8sError> {
        let kind = self.resource_kind(key)?;
        if kind.group != "certificates.k8s.io" || kind.kind != "CertificateSigningRequest" {
            return Err(K8sError::Api(
                "approval requires a CertificateSigningRequest".into(),
            ));
        }
        let api = self.dyn_api(key, None)?;
        let request = api.get(name).await.map_err(api_err)?;
        let mut data = serde_json::to_value(request).map_err(api_err)?;
        record_decision(&mut data, approve, &now_rfc3339())?;
        let request: DynamicObject = serde_json::from_value(data).map_err(api_err)?;
        api.replace_subresource("approval", name, &PostParams::default(), &request)
            .await
            .map_err(api_err)?;
        Ok(())
    }

    /// Whether the user may decide requests for this one's signer. Updating the
    /// `approval` subresource isn't enough: Kubernetes also requires the
    /// `approve` verb on the signer, by its full name or as `<domain>/*`.
    pub(super) async fn can_approve_signer(&self, key: &str, name: &str) -> bool {
        let Ok(api) = self.dyn_api(key, None) else {
            return false;
        };
        let Ok(request) = api.get(name).await else {
            return false;
        };
        let Some(signer) = request
            .data
            .pointer("/spec/signerName")
            .and_then(Value::as_str)
        else {
            return false;
        };
        for signer in signer_rbac_names(signer) {
            if self.may_approve(signer).await {
                return true;
            }
        }
        false
    }

    async fn may_approve(&self, signer: String) -> bool {
        let review = SelfSubjectAccessReview {
            spec: SelfSubjectAccessReviewSpec {
                resource_attributes: Some(ResourceAttributes {
                    verb: Some("approve".into()),
                    group: Some("certificates.k8s.io".into()),
                    resource: Some("signers".into()),
                    name: Some(signer),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let api: Api<SelfSubjectAccessReview> = Api::all(self.client());
        match api.create(&PostParams::default(), &review).await {
            Ok(review) => review.status.is_some_and(|status| status.allowed),
            Err(error) => {
                tracing::warn!("SSAR failed for approve on signers: {error}");
                false
            }
        }
    }
}

fn signer_rbac_names(signer: &str) -> Vec<String> {
    let mut names = vec![signer.to_string()];
    if let Some((domain, _)) = signer.split_once('/') {
        names.push(format!("{domain}/*"));
    }
    names
}

fn record_decision(request: &mut Value, approve: bool, time: &str) -> Result<(), K8sError> {
    let state = csr_state(request);
    if state != CsrState::Pending {
        return Err(K8sError::Api(format!(
            "request is already {}",
            state.label().to_ascii_lowercase()
        )));
    }
    let (type_, reason, message) = if approve {
        ("Approved", "RoderApprove", "Approved in Roder")
    } else {
        ("Denied", "RoderDeny", "Denied in Roder")
    };
    let conditions = request
        .as_object_mut()
        .ok_or_else(|| K8sError::Api("request is not an object".into()))?
        .entry("status")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| K8sError::Api("request status is not an object".into()))?
        .entry("conditions")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| K8sError::Api("request status.conditions is not an array".into()))?;
    conditions.push(json!({
        "type": type_,
        "status": "True",
        "reason": reason,
        "message": message,
        "lastUpdateTime": time,
    }));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decisions_are_recorded_on_pending_requests() {
        for (approve, expected) in [(true, "Approved"), (false, "Denied")] {
            let mut request = json!({
                "metadata": {"name": "node-1", "resourceVersion": "42"},
                "status": {}
            });
            record_decision(&mut request, approve, "2026-12-25T01:00:00Z").unwrap();

            let conditions = request["status"]["conditions"].as_array().unwrap();
            assert_eq!(conditions.len(), 1);
            assert_eq!(conditions[0]["type"], expected);
            assert_eq!(conditions[0]["status"], "True");
            assert_eq!(request["metadata"]["resourceVersion"], "42");
        }
    }

    #[test]
    fn decided_requests_cannot_be_decided_again() {
        for type_ in ["Approved", "Denied", "Failed"] {
            let mut request = json!({
                "status": {"conditions": [{"type": type_, "status": "True"}]}
            });
            let before = request.clone();

            assert!(record_decision(&mut request, true, "2026-12-25T01:00:00Z").is_err());
            assert!(record_decision(&mut request, false, "2026-12-25T01:00:00Z").is_err());
            assert_eq!(request, before);
        }
    }

    #[test]
    fn signers_match_by_name_or_domain_wildcard() {
        assert_eq!(
            signer_rbac_names("kubernetes.io/kubelet-serving"),
            ["kubernetes.io/kubelet-serving", "kubernetes.io/*"]
        );
    }
}
