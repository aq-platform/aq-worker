//! Explicit opt-in phase terminal facts; no execution observation/permit decoder.
use super::*;
impl NativeClient {
    pub(super) async fn phase_terminal_post(
        &self,
        path: &str,
        q: &impl Serialize,
        safety: bool,
    ) -> Result<Response> {
        let bytes = if matches!(path, "started" | "launch-closure")
            && self.service_provisioning.is_some()
        {
            serde_json::to_vec(&self.lifecycle_body(q))?
        } else {
            serde_json::to_vec(q)?
        };
        ensure!(
            bytes.len() <= aq_phase_terminal_protocol::MAX_BYTES,
            "phase terminal request bound"
        );
        let client = if safety {
            &self.phase_terminal_safety
        } else {
            &self.control
        };
        let request = client
            .post(format!("{}/v1/worker/profiled-v2/{path}", self.base))
            .header(header::AUTHORIZATION, self.credential.clone())
            .header(header::CONTENT_TYPE, "application/json")
            .header("aq-phase-terminal-api-version", "1")
            .body(bytes);
        aq_node_service::native_transport::phase_terminal_response(request, path).await
    }
}
impl NativeClient {
    /// The closure of the attempt's own terminal profile.
    pub async fn launch_closure(
        &self,
        q: &crate::native::journal::launch::ClosureRequest,
    ) -> Result<crate::native::journal::launch::ClosureReceipt> {
        use crate::native::journal::launch::{ClosureReceipt, ClosureRequest};
        Ok(match q {
            ClosureRequest::Frozen(q) => {
                ClosureReceipt::Frozen(self.phase_terminal_closure(q).await?)
            }
            ClosureRequest::Refresh(q) => {
                ClosureReceipt::Refresh(self.refresh_terminal_closure(q).await?)
            }
        })
    }
}
crate::native::phase_profile_shared::http_terminal! { aq_phase_terminal_protocol, phase_terminal_started, phase_terminal_stopped, phase_terminal_closure }

impl NativeClient {
    /// Scope additive evidence to this one transport call; frozen DTOs and digests stay unchanged.
    pub fn with_service_provisioning(
        &self,
        evidence: Option<crate::native::launch::services::ServiceProvisioning>,
    ) -> Self {
        let mut client = self.clone();
        client.service_provisioning = evidence;
        client
    }
    pub(super) fn lifecycle_body<'a, T: Serialize>(
        &'a self,
        request: &'a T,
    ) -> impl Serialize + 'a {
        #[derive(Serialize)]
        struct Body<'a, T> {
            #[serde(flatten)]
            request: &'a T,
            #[serde(skip_serializing_if = "Option::is_none")]
            service_provisioning: Option<&'a crate::native::launch::services::ServiceProvisioning>,
        }
        Body {
            request,
            service_provisioning: self.service_provisioning.as_ref(),
        }
    }
}
