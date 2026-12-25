//! Periodic node storage observation and conservative pressure reclamation.
use super::*;
use aq_machine_load::disk::DiskCapacity;
use aq_node_service::config::KeptConfig;
use aq_sandbox_archive::docker_engine::{
    Api, DockerMethod, HostStatvfs, Statvfs, UnixSocketTransport, image_path, read_daemon_storage,
    validate_socket,
};
use serde_json::Value;
use std::{collections::BTreeSet, time::Duration};

pub(super) struct Reporting {
    pub config: Option<NativeConfig>,
    pub policy: KeptConfig,
}

pub(super) async fn observe(
    layout: &Layout,
    node: Uuid,
    config: Option<&NativeConfig>,
    session: &NodeSession,
    policy: &KeptConfig,
    startup: bool,
) -> Option<DiskCapacity> {
    let floor = session
        .limits
        .read()
        .ok()?
        .as_ref()
        .map(|l| l.sandbox_headroom_bytes.max(1));
    let mut free = fs2::available_space(&layout.state_root).ok()?;
    let mut images_bytes = None;
    let mut daemon = None;
    if let Some(ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }) =
        config.and_then(|c| c.executor.as_ref())
    {
        let docker = &settings.host.docker_local;
        if validate_socket(&docker.socket).is_ok() {
            let transport = UnixSocketTransport::new(docker.socket.clone());
            let api_version = aq_worker::backend::docker_local::API_VERSION;
            let timeout = Duration::from_millis(docker.api_timeout_ms);
            if let Ok(storage) = read_daemon_storage(&transport, api_version, timeout).await {
                let roots = std::iter::once(&storage.graph).chain(&storage.volumes);
                let measured: std::io::Result<Vec<_>> = roots
                    .map(|p| HostStatvfs.statvfs(p).map(|s| s.free_bytes))
                    .collect();
                if let Ok(values) = measured {
                    free = *values.iter().min()?;
                    daemon = Some((
                        Api::new(transport, api_version, timeout),
                        storage,
                        docker.templates.clone(),
                    ));
                }
            }
        }
    }
    let pressure =
        floor.is_some_and(|floor| free < floor.saturating_add(policy.reclaim_margin_bytes));
    let layout_copy = layout.clone();
    let repositories = config
        .and_then(|c| c.node_git.as_ref())
        .map(|g| g.repositories.clone());
    let cache = config
        .and_then(|c| c.executor.as_ref())
        .and_then(|e| match e {
            ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. } => {
                settings.host.build_cache.clone()
            }
            _ => None,
        });
    let cache_root = cache.as_ref().map(|c| c.root().to_owned());
    let journal_limits = config.map(|c| {
        let mut limits = c.capacity.clone();
        limits.slots = 1;
        limits
    });
    let mut usage = tokio::task::spawn_blocking(move || {
        if startup || pressure {
            if let Some(limits) = journal_limits {
                seal_legacy_archives(&layout_copy, node, limits);
            }
            if let Err(error) = aq_node_service::disk::reclaim(&layout_copy) {
                tracing::warn!(%error, "slot disk reclamation failed");
            }
        }
        let mut usage = aq_node_service::disk::usage(&layout_copy);
        usage.kept_refs_objects = repositories.map(|p| aq_node_service::disk::bytes(&p));
        usage.sandbox_images_caches = cache_root.map(|p| aq_node_service::disk::bytes(&p));
        usage
    })
    .await
    .ok()?;
    if let Some((api, storage, templates)) = daemon {
        if startup || pressure {
            // Existing cache policy takes project/slot locks and preserves in-use outputs.
            let mut cache = cache;
            if let Some(cache) = &mut cache {
                cache.with_node_limits(aq_sandbox_archive::LiveLimits(session.limits.clone()));
            }
            // A held or recovery-unknown scope can still need its idle cache. Keep caches
            // until every local scope is gone; cache leases additionally guard new launches.
            let quiet = cache_reclaim_allowed(layout);
            if quiet {
                aq_sandbox_archive::build_cache::BuildCacheConfig::reclaim_off_runtime(cache).await;
            }
            if let Err(error) = reclaim_images(&api, &templates).await {
                tracing::warn!(%error, "sandbox image reclamation failed");
            }
        }
        if let Ok(df) = api.get_json("/system/df").await {
            images_bytes = df["LayersSize"].as_u64().map(|layers| {
                layers.saturating_add(
                    df["BuildCache"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|c| c["Size"].as_u64())
                        .sum::<u64>(),
                )
            });
        }
        let measured: std::io::Result<Vec<_>> = std::iter::once(&storage.graph)
            .chain(&storage.volumes)
            .map(|p| HostStatvfs.statvfs(p).map(|s| s.free_bytes))
            .collect();
        free = *measured.ok()?.iter().min()?;
    } else {
        free = fs2::available_space(&layout.state_root).ok()?;
    }
    usage.sandbox_images_caches =
        images_bytes.map(|images| images.saturating_add(usage.sandbox_images_caches.unwrap_or(0)));
    Some(DiskCapacity::new(
        free,
        floor,
        policy.reclaim_margin_bytes,
        usage,
    ))
}

fn cache_reclaim_allowed(layout: &Layout) -> bool {
    aq_node_service::disk::slots(layout).iter().all(|slot| {
        !slot.join("current").exists()
            && !slot.join("held").exists()
            // Confirmed archives have already been reclaimed. Any remaining archive
            // can still own cache data whose retention is unknown.
            && ["archive", "reconciliation"].iter().all(|kept| {
                std::fs::read_dir(slot.join(kept))
                    .map(|mut entries| entries.next().is_none())
                    .unwrap_or_else(|e| e.kind() == std::io::ErrorKind::NotFound)
            })
            && std::fs::read_dir(slot).is_ok_and(|mut entries| {
                entries.all(|entry| entry.is_ok_and(|e| {
                    let name = e.file_name();
                    let text = name.to_string_lossy();
                    text != ".terminal-moving" && !text.starts_with("terminal-")
                }))
            })
    })
}

fn seal_legacy_archives(layout: &Layout, node: Uuid, limits: aq_worker::native::journal::Limits) {
    for slot in layout.existing_slots() {
        if layout.slot_held(slot).exists() {
            continue;
        }
        let entries = std::fs::read_dir(layout.archive_dir(slot));
        for entry in entries.into_iter().flatten().flatten() {
            let path = entry.path();
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            match aq_worker::native::runner::reclamation_receipts_at(&path, node, limits.clone()) {
                Ok(Some(receipts)) => {
                    if let Err(error) = aq_node_service::disk::seal_archive(&path, &receipts) {
                        tracing::warn!(path=%path.display(), %error, "archive retention evidence not sealed");
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::debug!(path=%path.display(), %error, "archive retention unknown; keeping source")
                }
            }
        }
    }
}

// Tagged and digest-addressable images include both the current and rollback templates.
// Keep all of them. Only dangling images with no container references may be deleted.
fn image_candidate(image: &Value, containers: &BTreeSet<String>) -> bool {
    let named = |field| match image.get(field) {
        Some(Value::Null) => false,
        Some(Value::Array(names)) => names.iter().any(|n| {
            n.as_str()
                .is_none_or(|s| s != "<none>:<none>" && s != "<none>@<none>")
        }),
        _ => true,
    };
    image["Id"].as_str().is_some_and(|id| {
        id.strip_prefix("sha256:")
            .is_some_and(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()))
            && !containers.contains(id)
    }) && !named("RepoTags")
        && !named("RepoDigests")
        && image["Containers"]
            .as_i64()
            .is_some_and(|n| n == 0 || n == -1)
}
async fn reclaim_images(
    api: &Api<UnixSocketTransport>,
    templates: &[aq_worker::backend::docker_local::AllowedTemplate],
) -> Result<()> {
    // Protect every configured template by its local image ID too, including an untagged
    // current or rollback image. A failed inspection cannot authorize image reclamation.
    let mut protected = BTreeSet::new();
    for template in templates {
        if let Some(image) = api
            .get_optional(&format!("{}/json", image_path(&template.image)))
            .await
            .map_err(|e| anyhow::anyhow!("inspect protected template: {e:?}"))?
        {
            protected.insert(
                image["Id"]
                    .as_str()
                    .context("protected image id missing")?
                    .to_owned(),
            );
        }
    }
    let images = api
        .get_json("/images/json?all=true")
        .await
        .map_err(|e| anyhow::anyhow!("list images: {e:?}"))?;
    let containers = api
        .get_json("/containers/json?all=true")
        .await
        .map_err(|e| anyhow::anyhow!("list containers: {e:?}"))?;
    let mut containers = containers
        .as_array()
        .context("container list missing")?
        .iter()
        .map(|c| {
            c["ImageID"]
                .as_str()
                .map(str::to_owned)
                .context("container image identity missing")
        })
        .collect::<Result<BTreeSet<_>>>()?;
    containers.extend(protected);
    for image in images.as_array().context("image list missing")? {
        if !image_candidate(image, &containers) {
            continue;
        }
        let id = image["Id"].as_str().context("image id missing")?;
        let Some(bytes) = image["Size"].as_u64() else {
            continue;
        };
        let Some(mut inspected) = api
            .get_optional(&format!("{}/json", image_path(id)))
            .await
            .map_err(|e| anyhow::anyhow!("inspect dangling image: {e:?}"))?
        else {
            continue;
        };
        // Inspect again because a template tag/digest may have been attached since listing.
        // Container references are checked by the daemon at deletion (force is never set).
        inspected["Containers"] = Value::from(0);
        if !image_candidate(&inspected, &containers) {
            continue;
        }
        let response = api
            .send(
                DockerMethod::Delete,
                &format!("{}?force=false", image_path(id)),
                None,
            )
            .await
            .map_err(|e| anyhow::anyhow!("remove dangling image: {e:?}"))?;
        if response.status == 200 {
            tracing::info!(
                category = "sandbox_images_caches",
                path = id,
                bytes,
                retention_receipt = "no_attempt:unreferenced_dangling_image",
                "reclaimed sandbox image"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn startup_and_margin_sweeps_report_floor_numbers_and_keep_young_refs() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let layout = Layout {
            node: Some(1),
            state_root: root.path().into(),
            config_dir: root.path().join("config"),
            runtime_root: root.path().join("run"),
        };
        let archive = layout.archive_dir(1).join("finished");
        let seed = || {
            std::fs::create_dir_all(archive.join("git/workspaces")).unwrap();
            std::fs::set_permissions(&archive, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::write(archive.join("git/workspaces/source"), vec![0; 8192]).unwrap();
            aq_node_service::disk::seal_archive(
                &archive,
                &[aq_node_service::disk::RetainedSource {
                    attempt: Uuid::new_v4(),
                    receipt: serde_json::json!({"receipt_id":Uuid::new_v4()}),
                }],
            )
            .unwrap();
        };
        let policy = KeptConfig {
            reclaim_margin_bytes: 0,
            kept_ref_min_age_secs: 3600,
            ..Default::default()
        };
        let kept = root
            .path()
            .join("repositories/project.git/refs/aq-kept/attempt");
        std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
        std::fs::write(&kept, "retained object").unwrap();
        assert!(
            std::fs::metadata(&kept)
                .unwrap()
                .modified()
                .unwrap()
                .elapsed()
                .unwrap()
                .as_secs()
                < policy.kept_ref_min_age_secs
        );
        let session = NodeSession::default();
        *session.limits.write().unwrap() = Some(aq_protocol::NodeLimits {
            sandbox_headroom_bytes: 1,
            build_cache_keys_kept: 2,
        });
        seed();
        let report = observe(&layout, Uuid::new_v4(), None, &session, &policy, false)
            .await
            .unwrap();
        assert!(archive.exists());
        assert!(report.usage.slot_archives >= 8192);
        assert_eq!(report.launch_floor_bytes, Some(1));
        assert!(!report.disk_below_floor);
        observe(&layout, Uuid::new_v4(), None, &session, &policy, true)
            .await
            .unwrap();
        assert!(
            !archive.exists(),
            "startup reclaims confirmed finished workspaces"
        );
        seed();
        let near_floor = KeptConfig {
            reclaim_margin_bytes: u64::MAX,
            ..policy.clone()
        };
        let report = observe(&layout, Uuid::new_v4(), None, &session, &near_floor, false)
            .await
            .unwrap();
        assert!(
            !archive.exists(),
            "the margin reclaims before crossing the floor"
        );
        assert!(!report.disk_below_floor);
        seed();
        *session.limits.write().unwrap() = Some(aq_protocol::NodeLimits {
            sandbox_headroom_bytes: u64::MAX,
            build_cache_keys_kept: 2,
        });
        let report = observe(&layout, Uuid::new_v4(), None, &session, &policy, false)
            .await
            .unwrap();
        assert!(!archive.exists(), "pressure triggers without a restart");
        assert!(report.disk_below_floor && report.free_bytes > 0);
        assert_eq!(report.launch_floor_bytes, Some(u64::MAX));
        assert_eq!(std::fs::read_to_string(kept).unwrap(), "retained object");
        assert!(cache_reclaim_allowed(&layout));
        let unknown = layout.archive_dir(1).join("retention-unknown");
        std::fs::create_dir_all(&unknown).unwrap();
        assert!(
            !cache_reclaim_allowed(&layout),
            "unknown archives keep their cache data too"
        );
        std::fs::remove_dir(&unknown).unwrap();
        let reconciling = layout.reconciliation_dir(1).join("unresolved");
        std::fs::create_dir_all(&reconciling).unwrap();
        assert!(
            !cache_reclaim_allowed(&layout),
            "an archive awaiting reconciliation keeps its cache data"
        );
        std::fs::remove_dir(&reconciling).unwrap();
        std::fs::create_dir(layout.slot_state(1).join(".terminal-moving")).unwrap();
        assert!(
            !cache_reclaim_allowed(&layout),
            "staged custody keeps its cache data"
        );
    }

    #[test]
    fn current_rollback_and_referenced_images_are_kept() {
        let id = format!("sha256:{}", "a".repeat(64));
        let mut image = serde_json::json!({"Id":id,"RepoTags":[],"RepoDigests":[],"Containers":0});
        assert!(image_candidate(&image, &BTreeSet::new()));
        for name in ["aq:current", "aq:rollback"] {
            image["RepoTags"] = serde_json::json!([name]);
            assert!(!image_candidate(&image, &BTreeSet::new()));
        }
        image["RepoTags"] = serde_json::json!([]);
        image["RepoDigests"] = serde_json::json!(["aq@sha256:retained"]);
        assert!(!image_candidate(&image, &BTreeSet::new()));
        image["RepoDigests"] = serde_json::json!([]);
        assert!(!image_candidate(&image, &BTreeSet::from([id])));
    }
}
