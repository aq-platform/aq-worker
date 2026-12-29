//! Bundle fetch, verification, install and removal against an in-process HTTP fixture: no
//! network, no sleeps, no timing.
use super::*;
use aq_protocol::DesiredHarness;
use axum::{Router, routing::get};
use std::sync::atomic::{AtomicUsize, Ordering};

const EXECUTABLE: &[u8] = b"#!/bin/sh\necho antigravity 1.5.25\n";

struct Fixture {
    url: String,
    requests: Arc<AtomicUsize>,
    server: tokio::task::JoinHandle<()>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}
/// Serves `body` at one path and counts the requests.
async fn serve(body: Vec<u8>) -> Fixture {
    serve_controlled(body, None).await
}

type Gate = Arc<tokio::sync::Notify>;

async fn serve_controlled(body: Vec<u8>, gate: Option<(Gate, Gate)>) -> Fixture {
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    let app = Router::new().route(
        "/antigravity/cli_linux_x64.tar.gz",
        get(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            let body = body.clone();
            let gate = gate.clone();
            async move {
                if let Some((started, release)) = gate {
                    started.notify_one();
                    release.notified().await;
                }
                body
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/antigravity/cli_linux_x64.tar.gz",
        listener.local_addr().unwrap()
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Fixture {
        url,
        requests,
        server,
    }
}
/// A gzip tar holding a README and `member`.
fn archive(member: &str, contents: &[u8]) -> Vec<u8> {
    let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut builder = tar::Builder::new(encoder);
    for (path, data, mode) in [("README", &b"readme"[..], 0o644), (member, contents, 0o755)] {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(mode);
        header.set_cksum();
        builder.append_data(&mut header, path, data).unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}
fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
/// The compiled catalog with antigravity 1.5.25's source pointed at the fixture.
fn catalog(url: &str, archive_sha256: &str, binary_sha256: &str) -> Catalog {
    let mut catalog = aq_harness_catalog::catalog().clone();
    let h = (catalog.harnesses.iter_mut())
        .find(|h| h.name == "antigravity")
        .unwrap();
    assert_eq!(h.cli_version, "1.5.25");
    h.bundle.url = url.into();
    h.bundle.archive_sha256 = archive_sha256.into();
    h.bundle.binary_sha256 = binary_sha256.into();
    catalog
}
fn want(harnesses: &[(&str, &str, &str)], max_bundle_bytes: u64) -> DesiredHarnessSet {
    DesiredHarnessSet {
        harnesses: (harnesses.iter())
            .map(|(name, version, digest)| DesiredHarness {
                name: (*name).into(),
                version: (*version).into(),
                bundle_digest: (*digest).into(),
            })
            .collect(),
        fetch_timeout_ms: 600_000,
        max_bundle_bytes,
    }
}
/// The installed names under the root and whether staging holds anything.
fn contents(root: &Path) -> (Vec<String>, usize) {
    let mut names: Vec<_> = std::fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| !n.starts_with('.'))
        .collect();
    names.sort();
    let staged = std::fs::read_dir(root.join(STAGING)).map_or(0, |d| d.count());
    (names, staged)
}
fn installed(name: &str, version: &str, digest: &str) -> HarnessBundleStatus {
    HarnessBundleStatus {
        runnable_models: aq_harness_catalog::catalog()
            .harness(name)
            .and_then(|h| h.runnable_models(version)),
        unsupported_models: Some(
            aq_harness_catalog::catalog()
                .harness(name)
                .map(|h| h.unsupported_models(version))
                .unwrap_or_default(),
        ),
        name: name.into(),
        version: version.into(),
        installed: true,
        waiting: None,
        bundle_digest: Some(digest.into()),
    }
}

#[tokio::test]
async fn successive_bundle_reconciles_refresh_the_native_allowlist() {
    use crate::template_allowlist::TemplateAllowlistConfig;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("harnesses");
    let catalog = aq_harness_catalog::catalog().clone();
    for name in ["antigravity", "codex"] {
        let entry = catalog.harness(name).unwrap();
        let bundle = root.join(format!("{name}-{}", entry.cli_version));
        std::fs::create_dir_all(bundle.join("bin")).unwrap();
        std::fs::write(bundle.join("bin").join(executable_name(name)), b"stub").unwrap();
        std::fs::write(
            bundle
                .join("bin")
                .join(format!("{}.payload", executable_name(name))),
            b"stub",
        )
        .unwrap();
        std::fs::write(
            bundle.join(MANIFEST),
            serde_json::to_vec(&Manifest::of(entry)).unwrap(),
        )
        .unwrap();
    }
    let bundles = HarnessBundles::new(root, catalog).unwrap();
    let digest = format!("sha256:{}", "1".repeat(64));
    std::fs::write(
        dir.path().join("allowlist.json"),
        serde_json::json!({"schema_version": 1, "entries": [
            {"name": "t", "version": "1", "image_digest": digest}
        ]})
        .to_string(),
    )
    .unwrap();
    let config: TemplateAllowlistConfig = serde_json::from_value(serde_json::json!({
        "path": "allowlist.json",
        "advertise": [{"environment": "t", "estimated_cold_start_ms": 1,
                       "estimated_cold_start_cost": {"currency": "USD", "micros": 0}}]
    }))
    .unwrap();
    let config_path = dir.path().join("native.json");
    let loader = bundles.template_allowlist(&config_path);
    let advertised = || {
        loader
            .launch_template(&config, &digest, std::iter::once(digest.as_str()))
            .unwrap()
            .harnesses
            .into_iter()
            .map(|h| (h.harness, h.version))
            .collect::<Vec<_>>()
    };
    let antigravity = bundles.catalog.harness("antigravity").unwrap();
    let codex = bundles.catalog.harness("codex").unwrap();
    let codex_version = (codex.name.clone(), codex.cli_version.clone());
    assert_eq!(
        advertised(),
        [
            (antigravity.name.clone(), antigravity.cli_version.clone()),
            codex_version.clone()
        ]
    );

    let keep_codex = want(
        &[(
            &codex.name,
            &codex.cli_version,
            &codex.bundle.archive_sha256,
        )],
        1 << 20,
    );
    bundles.apply_if_idle(&keep_codex).await.unwrap();
    assert_eq!(advertised(), [codex_version]);

    bundles.apply_if_idle(&want(&[], 1 << 20)).await.unwrap();
    assert!(advertised().is_empty());
}

/// AC1: wanted antigravity 1.5.25 is fetched, verified and installed by a running node; the
/// next poll with the same set fetches nothing and changes nothing.
#[tokio::test]
async fn installs_the_wanted_bundle_once_and_a_second_poll_does_nothing() {
    let bytes = archive("antigravity", EXECUTABLE);
    let digest = sha(&bytes);
    let fixture = serve(bytes).await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("harnesses");
    let bundles = HarnessBundles::new(
        root.clone(),
        catalog(&fixture.url, &digest, &sha(EXECUTABLE)),
    )
    .unwrap();
    let set = want(&[("antigravity", "1.5.25", &digest)], 1 << 20);
    assert!(bundles.report().is_empty());
    let first = bundles.apply_if_idle(&set).await.unwrap();
    assert_eq!(first, [installed("antigravity", "1.5.25", &digest)]);
    assert_eq!(fixture.requests.load(Ordering::SeqCst), 1);
    let bin = bundles.bin_dir("antigravity", "1.5.25").unwrap();
    assert_eq!(bin, root.join("antigravity-1.5.25/bin"));
    let executable = bin.join("agy.payload");
    assert_eq!(std::fs::read(&executable).unwrap(), EXECUTABLE);
    let mode = std::fs::metadata(&executable).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o555);
    verify_read_only(&root.join("antigravity-1.5.25")).unwrap();
    assert_eq!(contents(&root), (vec!["antigravity-1.5.25".into()], 0));
    let modified = std::fs::metadata(&executable).unwrap().modified().unwrap();

    let second = bundles.apply(&set).await;
    assert_eq!(second, first);
    assert_eq!(bundles.report(), first);
    assert_eq!(
        fixture.requests.load(Ordering::SeqCst),
        1,
        "no second fetch"
    );
    let unchanged = std::fs::metadata(&executable).unwrap().modified().unwrap();
    assert_eq!(unchanged, modified);
    assert_eq!(contents(&root), (vec!["antigravity-1.5.25".into()], 0));
}

/// Provider records 8b AC2: an installed bundle reports the archive digest it was verified as
/// (its manifest's, the desired one), in the reconcile report and in the restarted node's
/// advertisement; a waiting one reports none.
#[tokio::test]
async fn an_installed_bundle_reports_its_verified_digest_and_a_waiting_one_none() {
    let bytes = archive("antigravity", EXECUTABLE);
    let digest = sha(&bytes);
    let fixture = serve(bytes).await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("harnesses");
    let bundles = HarnessBundles::new(
        root.clone(),
        catalog(&fixture.url, &digest, &sha(EXECUTABLE)),
    )
    .unwrap();
    let status = bundles
        .apply(&want(
            &[
                ("antigravity", "1.5.25", &digest),
                ("codex", aq_codex_mapper::CODEX_CLI_VERSION, &"b".repeat(64)),
            ],
            1 << 20,
        ))
        .await;
    let manifest = read_manifest(&root.join("antigravity-1.5.25")).unwrap();
    assert_eq!(manifest.archive_sha256, digest);
    assert!(status[0].installed);
    assert_eq!(status[0].bundle_digest.as_deref(), Some(digest.as_str()));
    assert!(!status[1].installed && status[1].waiting.is_some());
    assert_eq!(status[1].bundle_digest, None);
    let wire = serde_json::to_value(&status).unwrap();
    assert_eq!(wire[0]["bundle_digest"], digest.as_str());
    assert!(wire[1].get("bundle_digest").is_none(), "absent, not null");

    let restarted = HarnessBundles::new(root, bundles.catalog.clone()).unwrap();
    assert_eq!(
        restarted.report(),
        [installed("antigravity", "1.5.25", &digest)]
    );
}

/// AC2: a corrupted archive, a corrupted executable, a missing member or an archive over the
/// bundle limit is refused with a fetch-failure reason and leaves no partial install.
#[tokio::test]
async fn a_corrupted_archive_or_binary_is_refused_without_a_partial_install() {
    let good = archive("antigravity", EXECUTABLE);
    let mut corrupted = good.clone();
    let middle = corrupted.len() / 2;
    corrupted[middle] ^= 0xff;
    let tampered = archive("antigravity", b"#!/bin/sh\necho tampered\n");
    let missing = archive("bin/other", EXECUTABLE);
    let cases = [
        // Served bytes differ from the catalog's archive digest.
        (
            corrupted,
            sha(&good),
            1 << 20,
            "harness archive checksum mismatch",
        ),
        // The archive matches the catalog, the executable inside does not.
        (
            tampered.clone(),
            sha(&tampered),
            1 << 20,
            "harness executable checksum mismatch",
        ),
        (
            missing.clone(),
            sha(&missing),
            1 << 20,
            "harness archive has no member antigravity",
        ),
        (
            good.clone(),
            sha(&good),
            16,
            "exceeds the 16-byte bundle limit",
        ),
    ];
    for (served, archive_sha, limit, reason) in cases {
        let fixture = serve(served).await;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("harnesses");
        let bundles = HarnessBundles::new(
            root.clone(),
            catalog(&fixture.url, &archive_sha, &sha(EXECUTABLE)),
        )
        .unwrap();
        let status = bundles
            .apply(&want(&[("antigravity", "1.5.25", &archive_sha)], limit))
            .await;
        assert_eq!(status.len(), 1);
        assert!(!status[0].installed, "{reason}");
        assert_eq!(status[0].bundle_digest, None, "{reason}");
        match status[0].waiting.as_ref().unwrap() {
            HarnessBundleWaiting::HarnessBundleFetchFailed {
                cli,
                version,
                reason: got,
            } => {
                assert_eq!((cli.as_str(), version.as_str()), ("antigravity", "1.5.25"));
                assert!(got.contains(reason), "{got} lacks {reason}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(fixture.requests.load(Ordering::SeqCst), 1);
        assert_eq!(
            contents(&root),
            (vec![], 0),
            "{reason}: nothing installed or staged"
        );
        assert!(bundles.bin_dir("antigravity", "1.5.25").is_none());
        assert!(
            bundles
                .hold(Uuid::from_u128(1), "antigravity", "1.5.25")
                .is_err()
        );
    }
}

#[tokio::test]
async fn version_drift_keeps_verified_local_bundle_and_reports_actual_version() {
    let bytes = archive("antigravity", EXECUTABLE);
    let digest = sha(&bytes);
    let fixture = serve(bytes).await;
    let dir = tempfile::tempdir().unwrap();
    let bundles = HarnessBundles::new(
        dir.path().join("harnesses"),
        catalog(&fixture.url, &digest, &sha(EXECUTABLE)),
    )
    .unwrap();
    let desired = want(&[("antigravity", "1.5.26", &digest)], 1 << 20);
    for _ in 0..2 {
        assert_eq!(
            bundles.apply(&desired).await,
            [installed("antigravity", "1.5.25", &digest)]
        );
    }
    assert_eq!(fixture.requests.load(Ordering::SeqCst), 1);
    assert!(
        bundles
            .launch(Uuid::new_v4(), "antigravity", "1.5.25")
            .is_some()
    );
    assert!(
        bundles
            .launch(Uuid::new_v4(), "antigravity", "1.5.26")
            .is_none()
    );
}

/// AC3: a digest the worker's catalog does not list, or a CLI it does not know,
/// installs nothing, fetches nothing and reports the mismatch with both versions.
#[tokio::test]
async fn a_catalog_mismatch_installs_nothing_and_names_both_versions() {
    let bytes = archive("antigravity", EXECUTABLE);
    let digest = sha(&bytes);
    let fixture = serve(bytes).await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("harnesses");
    let bundles = HarnessBundles::new(
        root.clone(),
        catalog(&fixture.url, &digest, &sha(EXECUTABLE)),
    )
    .unwrap();
    let other = "f".repeat(64);
    let status = bundles
        .apply(&want(
            &[
                ("antigravity", "1.5.26", &other),
                ("codex", aq_codex_mapper::CODEX_CLI_VERSION, &other),
                ("gemini", "0.1.0", &other),
            ],
            1 << 20,
        ))
        .await;
    let mismatch = |cli: &str, server: &str, catalog: Option<&str>| HarnessBundleStatus {
        runnable_models: None,
        unsupported_models: None,
        name: cli.into(),
        version: server.into(),
        installed: false,
        waiting: Some(HarnessBundleWaiting::HarnessBundleCatalogMismatch {
            cli: cli.into(),
            server_version: server.into(),
            catalog_version: catalog.map(Into::into),
        }),
        bundle_digest: None,
    };
    assert_eq!(
        status,
        [
            mismatch("antigravity", "1.5.26", Some("1.5.25")),
            mismatch(
                "codex",
                aq_codex_mapper::CODEX_CLI_VERSION,
                Some(aq_codex_mapper::CODEX_CLI_VERSION)
            ),
            mismatch("gemini", "0.1.0", None),
        ]
    );
    assert_eq!(
        status[0].waiting.as_ref().unwrap().to_string(),
        "harness_bundle_catalog_mismatch: antigravity: the server wants 1.5.26, the worker catalog has 1.5.25"
    );
    assert_eq!(bundles.report(), status);
    assert_eq!(fixture.requests.load(Ordering::SeqCst), 0);
    assert_eq!(contents(&root), (vec![], 0));
}

#[tokio::test]
async fn previous_server_codex_catalog_reports_waiting_without_downloading() {
    let fixture = serve(Vec::new()).await;
    let mut catalog = aq_harness_catalog::catalog().clone();
    let codex = catalog
        .harnesses
        .iter_mut()
        .find(|h| h.name == "codex")
        .unwrap();
    assert_eq!(codex.cli_version, "0.180.0");
    codex.bundle.url = fixture.url.clone();
    let state = tempfile::tempdir().unwrap();
    let bundles = HarnessBundles::new(state.path().join("harnesses"), catalog).unwrap();
    let report = bundles
        .apply(&want(&[("codex", "0.177.3", &"a".repeat(64))], 1 << 30))
        .await;
    assert_eq!(bundles.report(), report);
    let [codex] = report.as_slice() else {
        panic!("unexpected report: {report:?}")
    };
    assert_eq!(
        (codex.name.as_str(), codex.version.as_str()),
        ("codex", "0.177.3")
    );
    assert!(!codex.installed);
    assert_eq!(codex.bundle_digest, None);
    assert_eq!(
        codex.waiting.as_ref().unwrap().to_string(),
        "harness_bundle_catalog_mismatch: codex: the server wants 0.177.3, the worker catalog has 0.180.0"
    );
    assert!(bundles.launch(Uuid::new_v4(), "codex", "0.177.3").is_none());
    assert_eq!(fixture.requests.load(Ordering::SeqCst), 0);
}

/// AC4: a bundle no desired harness needs is removed only once no attempt holds it.
#[tokio::test]
async fn an_unused_bundle_is_removed_only_when_no_attempt_holds_it() {
    let bytes = archive("antigravity", EXECUTABLE);
    let digest = sha(&bytes);
    let fixture = serve(bytes).await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("harnesses");
    let bundles = HarnessBundles::new(
        root.clone(),
        catalog(&fixture.url, &digest, &sha(EXECUTABLE)),
    )
    .unwrap();
    let set = want(&[("antigravity", "1.5.25", &digest)], 1 << 20);
    assert_eq!(
        bundles.apply(&set).await,
        [installed("antigravity", "1.5.25", &digest)]
    );
    let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let bin = bundles.hold(a, "antigravity", "1.5.25").unwrap();
    assert!(bin.join("agy").is_file());
    bundles.hold(b, "antigravity", "1.5.25").unwrap();
    assert!(bundles.hold(a, "antigravity", "1.5.24").is_err());

    let none = want(&[], 1 << 20);
    assert!(bundles.apply(&none).await.is_empty());
    assert_eq!(contents(&root).0, ["antigravity-1.5.25"], "held by a and b");
    bundles.release(a).unwrap();
    bundles.apply(&none).await;
    assert_eq!(contents(&root).0, ["antigravity-1.5.25"], "still held by b");
    assert!(bundles.bin_dir("antigravity", "1.5.25").is_some());
    bundles.release(b).unwrap();
    bundles.release(b).unwrap();
    bundles.apply(&none).await;
    assert_eq!(contents(&root), (vec![], 0), "removed once unheld");
    assert!(bundles.hold(a, "antigravity", "1.5.25").is_err());
    assert_eq!(fixture.requests.load(Ordering::SeqCst), 1);
}

/// Installs a stub executable as the bundle of every catalog harness, each from its own fixture
/// archive at the catalog's member path. Returns the bundles, the stubs and the fixtures.
async fn install_stubs(root: &Path) -> (HarnessBundles, Vec<(String, Vec<u8>)>, Vec<Fixture>) {
    let mut catalog = aq_harness_catalog::catalog().clone();
    let (mut stubs, mut fixtures, mut set) = (vec![], vec![], vec![]);
    for h in &mut catalog.harnesses {
        let setting = match h.name.as_str() {
            "antigravity" => "$AGY_CLI_DISABLE_AUTO_UPDATE ",
            "claude" => "$DISABLE_AUTOUPDATER ",
            "opencode" => "$OPENCODE_DISABLE_AUTOUPDATE ",
            _ => "",
        };
        let stub = format!("#!/bin/sh\necho \"{} stub {setting}$*\"\n", h.name).into_bytes();
        let bytes = archive(&h.bundle.member, &stub);
        let fixture = serve(bytes.clone()).await;
        (h.bundle.url, h.bundle.archive_sha256) = (fixture.url.clone(), sha(&bytes));
        h.bundle.binary_sha256 = sha(&stub);
        set.push((h.name.clone(), h.cli_version.clone(), sha(&bytes)));
        stubs.push((h.name.clone(), stub));
        fixtures.push(fixture);
    }
    let bundles = HarnessBundles::new(root.to_owned(), catalog).unwrap();
    let wanted: Vec<_> = (set.iter())
        .map(|(n, v, d)| (n.as_str(), v.as_str(), d.as_str()))
        .collect();
    let status = bundles.apply(&want(&wanted, 1 << 20)).await;
    assert!(status.iter().all(|s| s.installed), "{status:?}");
    (bundles, stubs, fixtures)
}

#[tokio::test]
async fn desktop_roll_reinstalls_all_bundles_after_pruning_legacy_holds() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("harnesses");
    let (previous, _, _fixtures) = install_stubs(&root).await;
    let harnesses =
        ["claude", "codex", "opencode"].map(|name| previous.catalog.harness(name).unwrap());
    let wanted: Vec<_> = harnesses
        .iter()
        .map(|h| {
            (
                h.name.as_str(),
                h.cli_version.as_str(),
                h.bundle.archive_sha256.as_str(),
            )
        })
        .collect();
    let desired = want(&wanted, 1 << 20);
    previous.apply(&desired).await;
    for (index, h) in harnesses.iter().enumerate() {
        let bundle = previous.bundle_dir(&h.name, &h.cli_version);
        unseal(&bundle).unwrap();
        let mut old = Manifest::of(h);
        old.archive_sha256 = "0".repeat(64);
        std::fs::remove_file(bundle.join(MANIFEST)).unwrap();
        write_synced(
            &bundle.join(MANIFEST),
            &serde_json::to_vec(&old).unwrap(),
            0o644,
        )
        .unwrap();
        let holds = bundle.join("holds");
        private_dir(&holds).unwrap();
        for attempt in 1..=if index == 0 { 3 } else { 4 } {
            std::fs::write(holds.join(Uuid::from_u128(attempt).to_string()), b"").unwrap();
        }
        seal(&bundle).unwrap();
    }
    let restarted = HarnessBundles::new(root, previous.catalog.clone()).unwrap();

    // The fixture coordinator gates each offer on the installed version and digest in the
    // worker's control report, as in the desktop rollout.
    let offer = |report: &[HarnessBundleStatus], h: &Harness| {
        report
            .iter()
            .find(|s| {
                s.installed
                    && s.name == h.name
                    && s.version == h.cli_version
                    && s.bundle_digest.as_deref() == Some(h.bundle.archive_sha256.as_str())
            })
            .map(|_| ())
            .ok_or("node_harness_bundle_unavailable")
    };
    for (h, status) in harnesses.iter().zip(restarted.apply(&desired).await) {
        assert!(matches!(
            status.waiting,
            Some(HarnessBundleWaiting::HarnessBundleFetchFailed { reason, .. })
                if reason.ends_with("is held and does not match the catalog")
        ));
        assert_eq!(
            offer(&restarted.report(), h),
            Err("node_harness_bundle_unavailable")
        );
    }

    restarted
        .prune_stale_legacy_holds(async { Ok(HashSet::new()) })
        .await
        .unwrap();
    for h in &harnesses {
        assert!(
            holders(&restarted.bundle_dir(&h.name, &h.cli_version))
                .unwrap()
                .is_empty()
        );
    }
    let report = restarted.apply(&desired).await;
    for h in harnesses {
        assert_eq!(offer(&report, h), Ok(()));
        restarted
            .launch(Uuid::new_v4(), &h.name, &h.cli_version)
            .unwrap()
            .guard("true")
            .unwrap();
        verify_read_only(&restarted.bundle_dir(&h.name, &h.cli_version)).unwrap();
    }
    unseal(restarted.root()).unwrap();
}

#[tokio::test]
async fn legacy_hold_cleanup_keeps_live_attempts_and_current_slots() {
    let dir = tempfile::tempdir().unwrap();
    let (bundles, _, _fixtures) = install_stubs(&dir.path().join("harnesses")).await;
    let h = bundles.catalog.harness("codex").unwrap();
    let bundle = bundles.bundle_dir(&h.name, &h.cli_version);
    let legacy = bundle.join("holds");
    let [live, current, ended] = [1, 2, 3].map(Uuid::from_u128);
    unseal(&bundle).unwrap();
    private_dir(&legacy).unwrap();
    for attempt in [live, current, ended] {
        std::fs::write(legacy.join(attempt.to_string()), b"").unwrap();
    }
    seal(&bundle).unwrap();
    bundles.hold(ended, &h.name, &h.cli_version).unwrap();

    assert!(
        bundles
            .prune_stale_legacy_holds(async { bail!("sandbox inventory unavailable") })
            .await
            .is_err()
    );
    assert!(legacy.join(ended.to_string()).is_file());

    for _ in 0..2 {
        bundles
            .prune_stale_legacy_holds(async { Ok(HashSet::from([live, current])) })
            .await
            .unwrap();
        assert!(legacy.join(live.to_string()).is_file());
        assert!(legacy.join(current.to_string()).is_file());
        assert!(!legacy.join(ended.to_string()).exists());
        assert!(holds_dir(&bundle).join(ended.to_string()).is_file());
        verify_read_only(&bundle).unwrap();
    }
    unseal(bundles.root()).unwrap();
}

/// Runs `mount`'s guarded runner in a stand-in for the sandbox: `sandbox` holds the image's
/// `/opt/aq/harnesses` with only the bound bundle in it (a symlink to the mount source stands in
/// for the read-only bind), `PATH` has no agent CLI, and the runner reads the private material
/// before it runs the CLI, as every docker-local runner does. Returns the exit code, the output
/// and whether the material was read.
fn run_guarded(mount: &BundleMount, sandbox: &Path) -> (i32, String, bool) {
    let root = sandbox.join("opt/aq/harnesses");
    std::fs::create_dir_all(&root).unwrap();
    let bound = root.join(&mount.name);
    let _ = std::fs::remove_file(&bound);
    std::os::unix::fs::symlink(&mount.source, &bound).unwrap();
    let material = sandbox.join("material");
    std::fs::write(&material, b"credential").unwrap();
    let read = sandbox.join("material-read");
    let _ = std::fs::remove_file(&read);
    // The launch passes the CLI as `/opt/aq/harnesses/<name>/<executable>`; here that path is
    // under the stand-in root.
    let executable = mount
        .executable_path()
        .replace(SANDBOX_ROOT, root.to_str().unwrap());
    let runner = format!(
        "cat '{}' > '{}'\nexec '{executable}' --version",
        material.display(),
        read.display()
    );
    let script = mount.guard_at(root.to_str().unwrap(), &runner).unwrap();
    let script = script.replace(
        aq_handoff_note::harness::STOP_MARKER,
        sandbox.join("stop.json").to_str().unwrap(),
    );
    let output = std::process::Command::new("/bin/bash")
        .args(["-c", &script])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    (output.status.code().unwrap(), text, read.exists())
}

/// Spec 0022 §3 AC1: Claude, Codex, OpenCode and Antigravity each run from their installed
/// bundle, bound read-only at the image's path, with no agent CLI anywhere else.
#[tokio::test]
async fn every_harness_launches_from_its_bundle_mount_with_no_cli_on_the_image() {
    let dir = tempfile::tempdir().unwrap();
    let (bundles, stubs, _fixtures) = install_stubs(&dir.path().join("harnesses")).await;
    let attempt = Uuid::from_u128(7);
    for (name, stub) in &stubs {
        let version = &bundles.catalog.harness(name).unwrap().cli_version;
        let mount = bundles.launch(attempt, name, version).unwrap();
        let executable = executable_name(name);
        assert_eq!(mount.source, bundles.bin_dir(name, version).unwrap());
        assert_eq!(mount.binary_sha256, sha(stub));
        assert_eq!(
            mount.mount(),
            serde_json::json!({"Type": "bind", "Source": mount.source,
                "Target": format!("/opt/aq/harnesses/{name}"), "ReadOnly": true})
        );
        assert_eq!(
            mount.executable_path(),
            format!("/opt/aq/harnesses/{name}/{executable}")
        );
        assert_eq!(mount.launch_path(false), mount.executable_path());
        if name == "codex" {
            assert_eq!(
                mount.launch_path(true),
                "/opt/aq/harnesses/codex/codex.payload"
            );
        }
        let guarded = mount.guard("exec runner").unwrap();
        assert!(guarded.starts_with(&format!(
            "bundle_executable='/opt/aq/harnesses/{name}/{executable}'\nbundle_sha256={}\n",
            sha(stub)
        )));
        assert!(guarded.ends_with("\nexec runner"));
        let sandbox = dir.path().join(format!("sandbox-{name}"));
        let (code, output, read) = run_guarded(&mount, &sandbox);
        assert_eq!(
            (code, output.as_str(), read),
            (
                0,
                format!(
                    "{name} stub {}--version\n",
                    match name.as_str() {
                        "antigravity" => "true ",
                        "claude" | "opencode" => "1 ",
                        "codex" => "-c check_for_update_on_startup=false ",
                        _ => unreachable!("unexpected harness {name}"),
                    }
                )
                .as_str(),
                true
            )
        );
    }
    // Every bundle is held by the attempt until it is released.
    let held = |name: &str| {
        let version = &bundles.catalog.harness(name).unwrap().cli_version;
        let dir = bundles.bundle_dir(name, version);
        holds_dir(&dir).join(attempt.to_string()).exists()
    };
    assert!(stubs.iter().all(|(name, _)| held(name)));
    release(Some(&bundles), attempt);
    assert!(stubs.iter().all(|(name, _)| !held(name)));
    // A harness whose bundle is not installed (or another version) runs from the image.
    assert!(bundles.launch(attempt, "claude", "0.0.1").is_none());
    assert!(bundles.launch(attempt, "gemini", "0.67.0").is_none());
    release(None, attempt);
}

/// Spec 0022 §3 AC2: a bundle whose executable changed by one byte after install is refused in
/// the sandbox, against the catalog's digest, before the runner reads the credential.
#[tokio::test]
async fn a_bundle_changed_after_install_is_refused_before_the_credential_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let (bundles, _stubs, _fixtures) = install_stubs(&dir.path().join("harnesses")).await;
    for name in ["claude", "codex", "opencode", "antigravity"] {
        let version = &bundles.catalog.harness(name).unwrap().cli_version;
        let mount = bundles.launch(Uuid::from_u128(8), name, version).unwrap();
        let executable = mount.source.join(format!("{}.payload", mount.executable));
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut bytes = std::fs::read(&executable).unwrap();
        let last = bytes.len() - 2;
        bytes[last] ^= 0x01;
        std::fs::write(&executable, &bytes).unwrap();
        // Inventory still shows the installed bundle. Both launch checks see the changed bytes.
        assert!(bundles.bin_dir(name, version).is_some());
        let sandbox = dir.path().join(format!("sandbox-{name}"));
        let (code, output, read) = run_guarded(&mount, &sandbox);
        assert_eq!(code, BUNDLE_DIGEST_MISMATCH, "{output}");
        assert!(
            output.contains("sandbox_harness_bundle_digest_mismatch"),
            "{output}"
        );
        assert!(
            output.contains(&format!(
                "expected {} actual {}",
                mount.binary_sha256,
                sha(&bytes)
            )),
            "{output}"
        );
        let error = mount.guard("true").unwrap_err().to_string();
        assert!(
            error.contains(name)
                && error.contains(&mount.binary_sha256)
                && error.contains(&sha(&bytes)),
            "{error}"
        );
        let marker = std::fs::read(sandbox.join("stop.json")).unwrap();
        use aq_handoff_note::harness::{DriverHarness, checked_stop_stream};
        let harness = match name {
            "antigravity" => DriverHarness::Antigravity,
            "claude" => DriverHarness::Claude,
            "codex" => DriverHarness::Codex,
            "opencode" => DriverHarness::OpenCode,
            _ => unreachable!(),
        };
        let error = checked_stop_stream(Some(&marker), harness).unwrap_err();
        let claim =
            aq_handoff_note::preserved_claim(&error, "fixture", &sandbox.join("driver.json"))
                .unwrap();
        assert!(claim.contains(harness.label()));
        assert!(claim.contains(&mount.binary_sha256));
        assert!(claim.contains(&sha(&bytes)));
        assert!(!read, "{name}: the credential was read");

        std::fs::set_permissions(&mount.source, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_file(&executable).unwrap();
        let (code, output, read) = run_guarded(&mount, &sandbox);
        assert_eq!(code, BUNDLE_MISSING, "{output}");
        assert!(
            output.contains("sandbox_harness_bundle_missing"),
            "{output}"
        );
        assert!(!read);
    }
    let mut malformed = bundles.launch(Uuid::from_u128(9), "claude", "0.0.1");
    assert!(malformed.is_none());
    malformed = Some(BundleMount {
        name: "../claude".into(),
        version: "1".into(),
        source: "/x".into(),
        executable: "claude".into(),
        binary_sha256: "0".repeat(64),
    });
    assert!(malformed.unwrap().guard("true").is_err());
}

/// Spec 0022 §3 AC3: before its first reconcile, a (restarted) node advertises the bundles it
/// has installed; afterwards, the state of each desired harness.
#[tokio::test]
async fn the_node_advertises_its_installed_bundles_before_the_first_reconcile() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("harnesses");
    let (bundles, _stubs, _fixtures) = install_stubs(&root).await;
    let restarted = HarnessBundles::new(root, bundles.catalog.clone()).unwrap();
    let mut advertised = restarted.report();
    advertised.sort_by(|a, b| a.name.cmp(&b.name));
    let catalog = aq_harness_catalog::catalog();
    let version = |name: &str| catalog.harness(name).unwrap().cli_version.clone();
    assert_eq!(
        advertised,
        ["antigravity", "claude", "codex", "opencode"].map(|n| {
            let digest = &bundles.catalog.harness(n).unwrap().bundle.archive_sha256;
            installed(n, &version(n), digest)
        })
    );
    assert!(restarted.apply(&want(&[], 1 << 20)).await.is_empty());
    assert!(restarted.report().is_empty(), "the reconciled (empty) set");
}

#[tokio::test]
async fn model_capabilities_follow_verified_installation_and_restart() {
    for version in ["0.166.0", aq_harness_catalog::CODEX_CLI_VERSION] {
        let dir = tempfile::tempdir().unwrap();
        let mut catalog = aq_harness_catalog::catalog().clone();
        let h = catalog
            .harnesses
            .iter_mut()
            .find(|h| h.name == "codex")
            .unwrap();
        let bytes = archive(&h.bundle.member, b"fixture CLI");
        let fixture = serve(bytes.clone()).await;
        h.cli_version = version.into();
        h.bundle.url = fixture.url.clone();
        h.bundle.archive_sha256 = sha(&bytes);
        h.bundle.binary_sha256 = sha(b"fixture CLI");
        let digest = h.bundle.archive_sha256.clone();
        let expected_denials = h.unsupported_models(version);
        let bundles = HarnessBundles::new(dir.path().to_owned(), catalog.clone()).unwrap();
        assert!(bundles.report().is_empty());
        let report = bundles
            .apply(&want(&[("codex", version, &digest)], 1 << 20))
            .await;
        assert!(report[0].installed);
        assert_eq!(report[0].runnable_models, None);
        assert_eq!(report[0].unsupported_models, Some(expected_denials));
        let restarted = HarnessBundles::new(dir.path().to_owned(), catalog).unwrap();
        assert_eq!(restarted.report(), report);
        let mismatch = bundles
            .apply(&want(&[("codex", version, &"a".repeat(64))], 1 << 20))
            .await;
        assert!(!mismatch[0].installed);
        assert!(mismatch[0].unsupported_models.is_none());
        assert!(mismatch[0].runnable_models.is_none());
    }
}

/// A thread forking elsewhere in the test process can briefly hold a write
/// descriptor to a freshly written script, so exec of the launcher (an `Err`) or
/// of its payload (the shell exits 126) fails with ETXTBSY until that child execs.
fn run_past_text_file_busy(entry: &std::path::Path) -> std::process::Output {
    let mut last = None;
    for _ in 0..200 {
        match std::process::Command::new(entry)
            .arg("--version")
            .env_clear()
            .output()
        {
            Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => {}
            Ok(output)
                if output.status.code() == Some(126)
                    && String::from_utf8_lossy(&output.stderr).contains("Text file busy") =>
            {
                last = Some(output)
            }
            result => return result.unwrap(),
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    last.expect("launcher stayed busy")
}

#[test]
fn host_launchers_force_update_suppression() {
    let dir = tempfile::tempdir().unwrap();
    for (name, variable, value) in [
        ("antigravity", "AGY_CLI_DISABLE_AUTO_UPDATE", "true"),
        ("claude", "DISABLE_AUTOUPDATER", "1"),
        ("opencode", "OPENCODE_DISABLE_AUTOUPDATE", "1"),
        (
            "codex",
            "",
            "-c check_for_update_on_startup=false --version",
        ),
    ] {
        let executable = executable_name(name);
        let path = dir.path().join(executable);
        write_synced(&path, launcher(name).unwrap().as_bytes(), 0o555).unwrap();
        let stub = if variable.is_empty() {
            "#!/bin/sh\necho \"$*\"\n".to_string()
        } else {
            format!("#!/bin/sh\necho \"${variable}\"\n")
        };
        write_synced(
            &dir.path().join(format!("{executable}.payload")),
            stub.as_bytes(),
            0o555,
        )
        .unwrap();
        let link = dir.path().join(format!("{executable}-link"));
        std::os::unix::fs::symlink(&path, &link).unwrap();
        for entry in [path, link] {
            let output = run_past_text_file_busy(&entry);
            assert!(output.status.success(), "{output:?}");
            assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), value);
        }
    }
}

#[test]
fn writable_bundle_entry_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("bundle.json");
    std::fs::write(&file, b"{}").unwrap();
    seal(dir.path()).unwrap();
    verify_read_only(dir.path()).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    let error = verify_read_only(dir.path()).unwrap_err().to_string();
    assert!(error.contains("permission violation") && error.contains("bundle.json"));
    unseal(dir.path()).unwrap();
}

#[tokio::test]
async fn a_fetch_is_pending_only_during_the_transfer() {
    let bytes = archive("antigravity", EXECUTABLE);
    let digest = sha(&bytes);
    let (started, release) = (Gate::default(), Gate::default());
    let fixture = serve_controlled(bytes, Some((started.clone(), release.clone()))).await;
    let dir = tempfile::tempdir().unwrap();
    let bundles = HarnessBundles::new(
        dir.path().join("harnesses"),
        catalog(&fixture.url, &digest, &sha(EXECUTABLE)),
    )
    .unwrap();
    let set = want(&[("antigravity", "1.5.25", &digest)], 1 << 20);
    for cancel in [true, false] {
        let mut transfer = Box::pin(bundles.apply(&set));
        tokio::select! {
            result = &mut transfer => panic!("transfer ended before release: {result:?}"),
            _ = started.notified() => {}
        }
        let report = bundles.report();
        assert_eq!(report.len(), 1);
        assert_eq!(report[0].name, "antigravity");
        assert_eq!(report[0].version, "1.5.25");
        assert!(!report[0].installed);
        assert!(report[0].waiting.is_none());
        assert!(report[0].bundle_digest.is_none());
        assert!(report[0].runnable_models.is_none());
        if cancel {
            drop(transfer);
            assert!(bundles.report().is_empty());
        } else {
            release.notify_waiters();
            assert_eq!(
                transfer.await,
                [installed("antigravity", "1.5.25", &digest)]
            );
            assert_eq!(
                bundles.report(),
                [installed("antigravity", "1.5.25", &digest)]
            );
        }
    }
}
