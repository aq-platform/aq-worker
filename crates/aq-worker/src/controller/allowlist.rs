//! The controller uses the same template resolution as the hosted service.
pub use aq_node_service::template_allowlist::*;

#[cfg(test)]
mod tests {
    const CODEX_DIGEST: &str = "1111111111111111111111111111111111111111111111111111111111111111";
    const OTHER_DIGEST: &str = "2222222222222222222222222222222222222222222222222222222222222222";

    #[test]
    fn run_config_load_merges_allowlist_advertisement_into_registration() {
        use aq_admission_sandbox::sandbox::{BackendAdvertisement, BackendKind};
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("templates")).unwrap();
        std::fs::write(
            dir.path().join("templates/allowlist.json"),
            serde_json::json!({"schema_version": 1, "entries": [{
                "name": "codex-tools", "version": "1",
                "image_digest": format!("sha256:{CODEX_DIGEST}"),
                "harness_versions": {"codex": aq_codex_mapper::CODEX_CLI_VERSION}
            }]})
            .to_string(),
        )
        .unwrap();
        let mut node = serde_json::to_value(super::super::tests::config()).unwrap();
        node["templates"] = serde_json::json!([]);
        let write = |backend_digest: &str| {
            let doc = serde_json::json!({
                "state_dir": "/var/lib/aq-controller",
                "node": node,
                "docker_local": {"socket": "/run/aq-sandbox/docker.sock", "templates": [
                    {"image": format!("registry.example/aq/template@sha256:{backend_digest}"),
                     "digest": format!("sha256:{backend_digest}")}]},
                "template_allowlist": {"path": "templates/allowlist.json",
                    "advertise": [{"environment": "codex-tools@1",
                                   "estimated_cold_start_ms": 1500,
                                   "estimated_cold_start_cost": {"currency": "USD", "micros": 20}}]}
            });
            let path = dir.path().join("controller.json");
            std::fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
            super::super::RunConfig::load(&path)
        };
        let config = write(CODEX_DIGEST).unwrap();
        assert_eq!(config.node.templates.len(), 1);
        let template = &config.node.templates[0];
        assert_eq!(template.digest.as_str(), CODEX_DIGEST);
        assert_eq!(template.harnesses[0].harness, "codex");
        assert!(template.harnesses[0].version == aq_codex_mapper::CODEX_CLI_VERSION);
        BackendAdvertisement {
            kind: BackendKind::DockerLocal,
            capabilities: vec![],
            max_concurrent_sandboxes: 1,
            spend_ceiling: None,
            templates: config.node.templates.clone(),
        }
        .validate()
        .unwrap();
        // An allowlisted template the backend cannot launch is never advertised.
        assert!(write(OTHER_DIGEST).is_err());
    }
}
