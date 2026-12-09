//! Trusted local aq-git socket adapter for managed workspaces.
use crate::{Node, managed};
use anyhow::{Context, Result, ensure};
use aq_worker_protocol::{
    ObjectId, SourceBinding, Validate,
    retained_git::{Checkpoint, GitAction, Workspace},
};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use uuid::Uuid;

const MAX_REPLY: u64 = 8 * 1024 * 1024;
#[derive(Debug, Clone)]
pub struct GitClient {
    socket: PathBuf,
    root: PathBuf,
    maximum_source_disk_bytes: u64,
    maximum_artifact_bytes: u64,
    maximum_pool_bytes: u64,
    native_inspection: bool,
    checkpoint_author: bool,
    /// Central aq-git through the node's own repository.
    pub node: Option<Arc<Node>>,
}

pub(super) fn validate_git_paths(socket: &Path, root: &Path) -> Result<PathBuf> {
    ensure!(
        socket.is_absolute() && root.is_absolute(),
        "aq-git paths must be absolute"
    );
    let root = std::fs::canonicalize(root)?;
    ensure!(
        !std::fs::symlink_metadata(socket)?.file_type().is_symlink(),
        "aq-git socket symlink refused"
    );
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    let meta = std::fs::metadata(socket)?;
    ensure!(
        meta.file_type().is_socket()
            && meta.uid() == unsafe { libc::geteuid() }
            && meta.permissions().mode() & 0o077 == 0,
        "untrusted aq-git socket"
    );
    let root_metadata = std::fs::metadata(&root)?;
    ensure!(
        root_metadata.uid() == unsafe { libc::geteuid() }
            && root_metadata.permissions().mode() & 0o077 == 0,
        "aq-git root must be private"
    );
    Ok(root)
}

#[derive(Debug)]
pub struct WorkspaceChanged(pub(crate) String);

impl std::fmt::Display for WorkspaceChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
impl std::error::Error for WorkspaceChanged {}

fn exchange(socket: &Path, request: &Value) -> Result<Value> {
    let mut stream =
        UnixStream::connect(socket).context("aq-git unavailable; retain operation identity")?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let bytes = serde_json::to_vec(request)?;
    ensure!(bytes.len() <= 1024 * 1024, "aq-git request too large");
    stream.write_all(&bytes)?;
    stream.write_all(b"\n")?;
    use std::io::Read;
    let mut frame = Vec::new();
    BufReader::new(stream)
        .take(MAX_REPLY + 1)
        .read_until(b'\n', &mut frame)?;
    ensure!(
        frame.len() as u64 <= MAX_REPLY && frame.last() == Some(&b'\n'),
        "invalid/oversized aq-git reply; outcome unknown"
    );
    let response: Value = serde_json::from_slice(&frame)?;
    ensure!(
        response["protocol_version"] == 1 && response["request_id"] == request["request_id"],
        "aq-git reply binding/version mismatch; outcome unknown"
    );
    if let Some(id) = response.get("operation_id") {
        ensure!(
            Some(id) == request.get("operation_id"),
            "aq-git operation reply mismatch"
        );
    }
    ensure!(
        response["ok"].as_bool().is_some()
            && response.get("result").is_some() != response.get("error").is_some(),
        "contradictory aq-git reply"
    );
    if response["ok"] == true && request.get("operation_id").is_some() {
        ensure!(
            response.get("operation_id") == request.get("operation_id"),
            "successful aq-git mutation lacks matching operation identity"
        );
    }
    if request["operation"] == "workspace.checkpoint"
        && response["ok"] == false
        && matches!(
            response["error"]["code"].as_str(),
            Some("workspace_changed" | "workspace_generation")
        )
    {
        return Err(WorkspaceChanged(response["error"]["message"].to_string()).into());
    }
    ensure!(
        response["ok"] == true,
        "aq-git refused: {} {}",
        response["error"]["code"],
        response["error"]["message"]
    );
    response
        .get("result")
        .cloned()
        .context("missing aq-git result")
}

impl GitClient {
    /// Operator-owned runtime paths only. A caller cannot select a socket per assignment.
    pub fn new(socket: &Path, root: &Path) -> Result<Self> {
        let root = validate_git_paths(socket, root)?;
        let capabilities = exchange(
            socket,
            &json!({
                "protocol_version": 1, "request_id": Uuid::new_v4().to_string(),
                "operation": "capabilities", "params": {}
            }),
        )?;
        Self::from_capabilities(socket, root, &capabilities)
    }

    fn from_capabilities(socket: &Path, root: PathBuf, capabilities: &Value) -> Result<Self> {
        ensure!(
            capabilities["protocol_version"] == 1
                && capabilities["artifact_format_version"] == 1
                && capabilities["git"]["checkout_profile"] == "no_attributes_v1",
            "unsupported aq-git profile"
        );
        let operations = capabilities["operations"]
            .as_array()
            .context("missing aq-git operation capabilities")?;
        let supports =
            |required: &[&str]| required.iter().all(|op| operations.iter().any(|v| v == op));
        ensure!(
            supports(&[
                "repo.show",
                "artifact.import",
                "workspace.create",
                "workspace.checkpoint",
                "workspace.retire",
                "artifact.export",
                "retention.release",
                "repo.cache-evict"
            ]),
            "aq-git lacks required workspace operations"
        );
        let checkpoint_author = capabilities["git"]["checkpoint_author"] == true;
        let native_inspection = supports(&["workspace.inspect", "retention.inspect"]);
        let expanded = capabilities["limits"]["artifact"]["max_expanded_bytes"]
            .as_u64()
            .context("aq-git must advertise expanded source bound")?;
        let bundle = capabilities["limits"]["artifact"]["max_bundle_bytes"]
            .as_u64()
            .context("aq-git must advertise bundle bound")?;
        let maximum_artifact_bytes = bundle
            .checked_add(1024 * 1024)
            .context("artifact reservation overflow")?;
        let maximum_source_disk_bytes = expanded
            .checked_add(maximum_artifact_bytes)
            .context("source reservation overflow")?;
        Ok(Self {
            socket: socket.into(),
            root,
            maximum_source_disk_bytes,
            maximum_artifact_bytes,
            maximum_pool_bytes: expanded,
            native_inspection,
            checkpoint_author,
            node: None,
        })
    }
    pub fn validate_storage_profile(&self, max_bundle: u64, max_expanded: u64) -> Result<()> {
        ensure!(
            self.maximum_artifact_bytes <= max_bundle.saturating_add(1024 * 1024)
                && self.maximum_pool_bytes <= max_expanded,
            "aq-git storage capabilities exceed configured source profile; install documented artifact_limits.json while admission is stopped"
        );
        Ok(())
    }
    pub fn supports_checkpoint_author(&self) -> bool {
        self.checkpoint_author
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn workspace_byte_limit(&self) -> u64 {
        self.maximum_pool_bytes
    }
    pub fn transfer_byte_limit(&self) -> u64 {
        self.maximum_artifact_bytes
    }
    /// Conservative charge for a workspace and its artifact.
    pub fn workspace_and_artifact_byte_limit(&self) -> u64 {
        self.maximum_source_disk_bytes
    }
    /// Conservative native charge: workspace + retained object pool + full artifact.
    /// This is a logical admission bound, not a physical free-space guarantee.
    pub fn native_reservation_bytes(&self) -> Result<u64> {
        ensure!(
            self.native_inspection,
            "aq-git lacks native inspection capabilities"
        );
        self.maximum_source_disk_bytes
            .checked_add(self.maximum_pool_bytes)
            .context("native source reservation overflow")
    }
    pub fn exchange(&self, request: &Value) -> Result<Value> {
        exchange(&self.socket, request)
    }
    pub fn query(&self, b: &SourceBinding, operation: &str, params: Value) -> Result<Value> {
        ensure!(
            matches!(
                operation,
                "repo.show" | "workspace.inspect" | "retention.inspect" | "inspect"
            ),
            "unsupported local query"
        );
        self.exchange(&json!({"protocol_version":1,"request_id":Uuid::new_v4().to_string(),"operation":operation,"repository_id":b.repository_id,"expected_binding_generation":b.binding_generation,"params":params}))
    }
    pub fn validate_workspace(&self, w: &Workspace) -> Result<()> {
        ensure!(
            !w.workspace_id.is_nil() && w.generation > 0,
            "invalid workspace response"
        );
        let path = std::fs::canonicalize(&w.path)?;
        ensure!(
            path.starts_with(self.root.join("workspaces")) && path != self.root.join("workspaces"),
            "workspace outside aq-git managed root"
        );
        Ok(())
    }
    /// Read the current HEAD after checking the full original allocation receipt.
    pub fn checkpoint_head(
        &self,
        binding: &SourceBinding,
        workspace: &Workspace,
        allocation: &Value,
    ) -> Result<ObjectId> {
        self.validate_workspace(workspace)?;
        let inspection = self.query(
            binding,
            "workspace.inspect",
            json!({"workspace_id": workspace.workspace_id}),
        )?;
        inspect_checkpoint_workspace(&inspection, allocation, binding, workspace)
    }
    /// Re-registers the stopped result's binding and checks any recorded checkpoint before
    /// the worker resumes transferring its source.
    pub async fn register_result(
        &self,
        binding: SourceBinding,
        checkpoint: Option<Checkpoint>,
    ) -> Result<()> {
        let git = self.clone();
        tokio::task::spawn_blocking(move || {
            git.registering(&binding, || git.validate_binding(&binding))?;
            if let Some(checkpoint) = checkpoint {
                git.verify_result_checkpoint(&binding, &checkpoint)?;
            }
            Ok(())
        })
        .await?
    }

    /// Checks the live workspace against a checkpoint whose reply was already retained.
    pub fn verify_result_checkpoint(
        &self,
        binding: &SourceBinding,
        checkpoint: &Checkpoint,
    ) -> Result<()> {
        let inspection = self.query(
            binding,
            "workspace.inspect",
            json!({"workspace_id": checkpoint.workspace_id}),
        )?;
        let head: ObjectId = serde_json::from_value(inspection["head"].clone())?;
        if head != checkpoint.source
            || inspection["workspace"]["generation"] != checkpoint.workspace_generation
        {
            return Err(
                WorkspaceChanged("workspace differs from its retained checkpoint".into()).into(),
            );
        }
        Ok(())
    }
    /// Verify the journaled allocation and physical checkout without changing files or refs.
    pub fn verify_retained_workspace(
        &self,
        binding: &SourceBinding,
        workspace: &Workspace,
        allocation: &Value,
        expected: &ObjectId,
    ) -> Result<()> {
        let git_dir = workspace.path.join(".git");
        ensure!(
            workspace.path.canonicalize()? == workspace.path
                && git_dir.is_dir()
                && git_dir.canonicalize()? == git_dir,
            "retained workspace or Git directory follows a symlink"
        );
        self.validate_workspace(workspace)?;
        self.validate_binding(binding)?;
        let inspection = self.query(
            binding,
            "workspace.inspect",
            json!({"workspace_id": workspace.workspace_id}),
        )?;
        let head = inspect_checkpoint_workspace(&inspection, allocation, binding, workspace)?;
        ensure!(&head == expected, "retained checkout revision differs");
        ensure!(
            inspection["clean"] == true && inspection["status"] == "",
            "retained checkout has uncommitted changes"
        );
        Ok(())
    }
    /// Adopt retained history before checkpointing. The caller must establish
    /// that the sandbox writer has stopped before calling this method.
    pub fn stopped_checkpoint_head(
        &self,
        binding: &SourceBinding,
        workspace: &Workspace,
        allocation: &Value,
    ) -> Result<ObjectId> {
        let mut head = self.checkpoint_head(binding, workspace, allocation)?;
        head.hex = managed::adopt_recorded_head(&workspace.path, &binding.base.hex, head.hex)?;
        Ok(head)
    }
    pub fn base_available(&self, b: &SourceBinding) -> Result<()> {
        self.validate_binding(b)?;
        self.query(b, "inspect", json!({"oid":b.base})).map(drop)
    }
    /// Runs `read`; when aq-git refuses it (a repository it has not seen), registers the
    /// repository from the offer's own binding and reads again. One already registered
    /// (earlier, or by a concurrent caller) is refused here and judged by the second read.
    pub fn registering<T>(&self, b: &SourceBinding, read: impl Fn() -> Result<T>) -> Result<T> {
        read().or_else(|_| {
            let registered = self.exchange(&GitAction::Register.request(b, Uuid::new_v4()));
            match (read(), registered) {
                (Err(e), Err(refused)) => Err(e.context(refused)),
                (read, _) => read,
            }
        })
    }
    pub fn validate_binding(&self, b: &SourceBinding) -> Result<()> {
        b.validate()?;
        Self::same_binding(b, &self.query(b, "repo.show", json!({}))?)
    }
    pub fn same_binding(b: &SourceBinding, r: &Value) -> Result<()> {
        ensure!(
            r["repository_id"] == b.repository_id.to_string()
                && r["binding_generation"] == b.binding_generation
                && r["identity"] == b.logical_identity
                && r["mode"] == "worker",
            "local repository binding mismatch"
        );
        Ok(())
    }
}

fn inspect_checkpoint_workspace(
    inspection: &Value,
    allocation: &Value,
    binding: &SourceBinding,
    workspace: &Workspace,
) -> Result<ObjectId> {
    ensure!(
        allocation.is_object()
            && inspection.get("workspace") == Some(allocation)
            && allocation["workspace_id"] == workspace.workspace_id.to_string()
            && allocation["generation"] == workspace.generation
            && allocation["path"] == serde_json::to_value(&workspace.path)?
            && allocation["repository_id"] == binding.repository_id.to_string()
            && allocation["binding_generation"] == binding.binding_generation
            && allocation["base"] == binding.base.hex
            && allocation["lifecycle"] == "active",
        "workspace differs from its recorded AQ Git allocation"
    );
    let head: ObjectId = serde_json::from_value(inspection["head"].clone())?;
    head.validate()?;
    Ok(head)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Exact active envelope emitted by aq-git WorkspaceManager::workspace.inspect,
    // including its full allocation record (not the worker's three-field view).
    fn inspection() -> (SourceBinding, Workspace, Value, Value) {
        let binding = SourceBinding {
            repository_id: Uuid::new_v4(),
            binding_generation: 1,
            logical_identity: "fixture".into(),
            base: ObjectId {
                algorithm: aq_worker_protocol::ObjectAlgorithm::Sha1,
                hex: "a".repeat(40),
            },
        };
        let workspace = Workspace {
            workspace_id: Uuid::new_v4(),
            generation: 1,
            path: "/managed/workspaces/fixture".into(),
        };
        let original = serde_json::json!({
            "format_version":1,"workspace_id":workspace.workspace_id,
            "repository_id":binding.repository_id,
            "binding_generation":binding.binding_generation,
            "generation":workspace.generation,"base":binding.base.hex,
            "path":workspace.path,"lifecycle":"active",
            "allocating_operation":Uuid::new_v4(),"last_checkpoint":null,
            "retiring_operation":null,"config_digest":"a".repeat(64)
        });
        let value = serde_json::json!({"workspace":original,
            "head":{"algorithm":"sha1","hex":"b".repeat(40)},
            "clean":false,"status_encoding":"hex","status":"31204d20736565642e74787400"});
        (binding, workspace, original, value)
    }
    #[test]
    fn checkpoint_inspection_accepts_actual_nested_dirty_workspace_and_current_head() {
        let (binding, workspace, original, value) = inspection();
        let head = inspect_checkpoint_workspace(&value, &original, &binding, &workspace).unwrap();
        assert_eq!(head.hex, "b".repeat(40));
        assert_ne!(head, binding.base, "preserve current committed HEAD too");
        assert_eq!(value["clean"], false, "stopped edits need not be clean");
    }
    #[test]
    fn checkpoint_inspection_refuses_flat_inactive_and_changed_full_allocation() {
        let (binding, workspace, original, value) = inspection();
        let mut flat = original.clone();
        flat["head"] = value["head"].clone();
        assert!(inspect_checkpoint_workspace(&flat, &original, &binding, &workspace).is_err());
        for field in [
            "workspace_id",
            "repository_id",
            "binding_generation",
            "generation",
            "base",
            "path",
            "lifecycle",
            "allocating_operation",
            "last_checkpoint",
            "retiring_operation",
            "config_digest",
        ] {
            let mut changed = value.clone();
            changed["workspace"][field] = serde_json::json!("changed");
            assert!(
                inspect_checkpoint_workspace(&changed, &original, &binding, &workspace).is_err(),
                "full original allocation field {field} must remain exact"
            );
        }
        let mut inactive = original;
        inactive["lifecycle"] = serde_json::json!("retired");
        let mut same = value;
        same["workspace"] = inactive.clone();
        assert!(inspect_checkpoint_workspace(&same, &inactive, &binding, &workspace).is_err());
    }
    #[test]
    fn checkpoint_inspection_refuses_wrong_scope_or_malformed_current_head() {
        let (binding, mut workspace, original, mut value) = inspection();
        workspace.workspace_id = Uuid::new_v4();
        assert!(inspect_checkpoint_workspace(&value, &original, &binding, &workspace).is_err());
        let (binding, workspace, original, _) = inspection();
        // Use matching full allocation but an invalid object ID.
        value["workspace"] = original.clone();
        value["head"] = serde_json::json!({"algorithm":"sha1","hex":"not-an-oid"});
        assert!(inspect_checkpoint_workspace(&value, &original, &binding, &workspace).is_err());
        value.as_object_mut().unwrap().remove("head");
        assert!(inspect_checkpoint_workspace(&value, &original, &binding, &workspace).is_err());
    }
}
