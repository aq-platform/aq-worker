//! Mail for node-owned attempts. The server authorizes message.read against
//! the current attempt grant; node identity alone never selects another inbox.
use super::*;
use crate::native::runner::sandbox::auth::RunnerRoute;
use serde_json::Value;

impl NativeClient {
    pub(crate) async fn mail_post(
        &self,
        route: RunnerRoute,
        request: &Value,
        max_request: usize,
        max_response: usize,
    ) -> Result<Vec<u8>> {
        ensure!(
            request["identity"]["node_id"] == self.node.to_string(),
            "mail node scope"
        );
        let path = match route {
            RunnerRoute::MailPoll => "/v2/worker/messages/poll",
            RunnerRoute::MailAck => "/v2/worker/messages/ack",
            _ => anyhow::bail!("not a mail route"),
        };
        // Separate connection from cancellation, renewal and terminal traffic.
        // No automatic retry: ack operation IDs belong to the durable journal.
        let response = send_json(
            self.mail
                .post(format!("{}{path}", self.base))
                .header(header::AUTHORIZATION, self.credential.clone())
                .header(header::CONTENT_TYPE, "application/json"),
            request,
            max_request,
        )
        .await?;
        Ok(body(response, max_response).await?.to_vec())
    }
}
