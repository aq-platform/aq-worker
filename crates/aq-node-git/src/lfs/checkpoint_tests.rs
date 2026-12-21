//! Git LFS L7 tests: staging asset edits, effective attribute recomputation,
//! resumable interrupted checkpoint uploads, pending pin eviction protection,
//! read-only guards, second-node offline restore, and executable peer examples.
use super::*;
use crate::test_support::{Central, config, git, git_executable, node_with, remote};
use crate::transport::lfs::{
    CandidateUploadJournal, CandidateWrite, DigestSize, WriteMissingReply,
};
use crate::workspaces::{
    Access, LfsEntry, LfsManifest, LfsSource, Project, SourceIdentity, Workspaces, checkout_path,
    project_endpoint,
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

const OFFLINE_LFS_FIXTURE: &str = r#"#!/usr/bin/env python3
import hashlib, os, re, shutil, subprocess, sys, tempfile

PTR_RE = re.compile(rb"^version https://git-lfs\.github\.com/spec/v1\noid sha256:([0-9a-f]{64})\nsize ([1-9][0-9]*)\n$")

def git_common_dir():
    return subprocess.check_output(["git", "rev-parse", "--path-format=absolute", "--git-common-dir"]).decode().strip()

def obj_path(common, digest):
    return os.path.join(common, "lfs", "objects", digest[:2], digest[2:4], digest)

def store_object(common, data):
    digest = hashlib.sha256(data).hexdigest()
    dst = obj_path(common, digest)
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    if not os.path.exists(dst):
        fd, tmp = tempfile.mkstemp(dir=os.path.dirname(dst))
        try:
            os.write(fd, data)
            os.fsync(fd)
            os.close(fd)
            os.replace(tmp, dst)
        except Exception:
            try:
                os.close(fd)
            except Exception:
                pass
            if os.path.exists(tmp):
                os.unlink(tmp)
            raise
    return f"version https://git-lfs.github.com/spec/v1\noid sha256:{digest}\nsize {len(data)}\n".encode()

def clean_bytes(common, data):
    if len(data) == 0:
        return b""
    if PTR_RE.match(data):
        return data
    return store_object(common, data)

def read_pkt(stream):
    hdr = stream.read(4)
    if len(hdr) < 4:
        return None
    length = int(hdr, 16)
    if length == 0:
        return b""
    return stream.read(length - 4)

def write_pkt(stream, data):
    if data is None:
        stream.write(b"0000")
    else:
        stream.write(f"{len(data)+4:04x}".encode() + data)
    stream.flush()

def filter_process(skip_smudge):
    stdin = sys.stdin.buffer
    stdout = sys.stdout.buffer
    common = git_common_dir()
    assert read_pkt(stdin) == b"git-filter-client\n"
    assert read_pkt(stdin) == b"version=2\n"
    assert read_pkt(stdin) == b""
    write_pkt(stdout, b"git-filter-server\n")
    write_pkt(stdout, b"version=2\n")
    write_pkt(stdout, None)
    caps = []
    while True:
        pkt = read_pkt(stdin)
        if pkt == b"":
            break
        caps.append(pkt)
    for c in [b"capability=clean\n", b"capability=smudge\n"]:
        if c in caps:
            write_pkt(stdout, c)
    write_pkt(stdout, None)
    while True:
        headers = {}
        while True:
            pkt = read_pkt(stdin)
            if pkt is None:
                return
            if pkt == b"":
                break
            k, v = pkt.decode().rstrip("\n").split("=", 1)
            headers[k] = v
        chunks = []
        while True:
            pkt = read_pkt(stdin)
            if pkt == b"":
                break
            chunks.append(pkt)
        data = b"".join(chunks)
        cmd = headers.get("command")
        if cmd == "clean":
            out = clean_bytes(common, data)
        elif cmd == "smudge":
            if skip_smudge:
                out = data
            else:
                m = PTR_RE.match(data)
                out = open(obj_path(common, m.group(1).decode()), "rb").read() if m else data
        else:
            write_pkt(stdout, b"status=error\n")
            write_pkt(stdout, None)
            continue
        write_pkt(stdout, b"status=success\n")
        write_pkt(stdout, None)
        for i in range(0, len(out), 65500):
            write_pkt(stdout, out[i:i+65500])
        write_pkt(stdout, None)
        write_pkt(stdout, None)

def main():
    args = sys.argv[1:]
    if not args:
        sys.exit(1)
    cmd = args[0]
    if cmd == "version":
        print("git-lfs/3.8.1 (offline-fixture)")
    elif cmd == "install":
        if "--local" in args:
            subprocess.check_call(["git", "config", "--local", "filter.lfs.clean", "git-lfs clean -- %f"])
            subprocess.check_call(["git", "config", "--local", "filter.lfs.smudge", "git-lfs smudge --skip -- %f"])
            subprocess.check_call(["git", "config", "--local", "filter.lfs.process", "git-lfs filter-process --skip"])
            subprocess.check_call(["git", "config", "--local", "filter.lfs.required", "true"])
    elif cmd == "clean":
        common = git_common_dir()
        sys.stdout.buffer.write(clean_bytes(common, sys.stdin.buffer.read()))
    elif cmd == "smudge":
        data = sys.stdin.buffer.read()
        if "--skip" in args or os.environ.get("GIT_LFS_SKIP_SMUDGE") == "1":
            sys.stdout.buffer.write(data)
        else:
            m = PTR_RE.match(data)
            sys.stdout.buffer.write(open(obj_path(git_common_dir(), m.group(1).decode()), "rb").read() if m else data)
    elif cmd == "filter-process":
        filter_process("--skip" in args or os.environ.get("GIT_LFS_SKIP_SMUDGE") == "1")
    elif cmd == "fsck":
        common = git_common_dir()
        rev = args[-1]
        listing = subprocess.check_output(["git", "ls-tree", "-r", "-z", rev])
        for rec in listing.split(b"\0"):
            if not rec:
                continue
            meta, path = rec.split(b"\t", 1)
            mode, kind, oid = meta.decode().split(" ")
            if kind != "blob":
                continue
            attr = subprocess.check_output(["git", "check-attr", f"--source={rev}", "-z", "filter", "--", path.decode()])
            if attr.split(b"\0")[2] != b"lfs":
                continue
            blob = subprocess.check_output(["git", "cat-file", "blob", oid])
            if len(blob) == 0:
                continue
            m = PTR_RE.match(blob)
            if not m:
                sys.stderr.write(f"invalid pointer {path.decode()}\n")
                sys.exit(1)
            digest, size = m.group(1).decode(), int(m.group(2))
            p = obj_path(common, digest)
            if not os.path.isfile(p):
                sys.stderr.write(f"missing object {digest}\n")
                sys.exit(1)
            raw = open(p, "rb").read()
            if len(raw) != size or hashlib.sha256(raw).hexdigest() != digest:
                sys.stderr.write(f"corrupt object {digest}\n")
                sys.exit(1)
    elif cmd == "checkout":
        common = git_common_dir()
        top = subprocess.check_output(["git", "rev-parse", "--show-toplevel"]).decode().strip()
        listing = subprocess.check_output(["git", "ls-tree", "-r", "-z", "HEAD"])
        for rec in listing.split(b"\0"):
            if not rec:
                continue
            meta, path = rec.split(b"\t", 1)
            mode, kind, oid = meta.decode().split(" ")
            if kind != "blob":
                continue
            attr = subprocess.check_output(["git", "check-attr", "--source=HEAD", "-z", "filter", "--", path.decode()])
            if attr.split(b"\0")[2] != b"lfs":
                continue
            blob = subprocess.check_output(["git", "cat-file", "blob", oid])
            m = PTR_RE.match(blob)
            if not m:
                continue
            digest = m.group(1).decode()
            src = obj_path(common, digest)
            dst = os.path.join(top, path.decode())
            if os.path.isfile(dst) and open(dst, "rb").read() == blob:
                shutil.copyfile(src, dst)
    else:
        sys.stderr.write(f"unsupported git-lfs command: {cmd}\n")
        sys.exit(1)

if __name__ == "__main__":
    main()
"#;

/// Uses the real pinned Git LFS runtime when `AQ_TEST_GIT_RUNTIME` is set (CI),
/// and falls back to the deterministic offline fixture alongside real Git.
pub(super) fn test_git_with_lfs(dir: &Path) -> PathBuf {
    if let Ok(runtime) = std::env::var("AQ_TEST_GIT_RUNTIME") {
        return Path::new(&runtime).join("bin/git");
    }
    let bin = dir.join("offline-lfs-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let lfs_bin = bin.join("git-lfs");
    std::fs::write(&lfs_bin, OFFLINE_LFS_FIXTURE).unwrap();
    std::fs::set_permissions(&lfs_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let git_link = bin.join("git");
    if !git_link.exists() {
        std::os::unix::fs::symlink(git_executable(), &git_link).unwrap();
    }
    git_link
}

fn brand_logo_v1() -> Vec<u8> {
    (0u8..=255).cycle().take(256 * 4096).collect()
}

fn brand_logo_v2() -> Vec<u8> {
    let mut bytes = brand_logo_v1();
    bytes.extend_from_slice(b"revision 2");
    bytes
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn pointer_text(bytes: &[u8]) -> String {
    format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n",
        sha256_hex(bytes),
        bytes.len()
    )
}

use super::test_exchange::{PeerState, peer_router};

fn seed_lfs_repo(central: &Central, v1: &[u8]) -> (String, LfsManifest) {
    let seed = central.dir.path().join("seed");
    std::fs::create_dir_all(seed.join("design")).unwrap();
    std::fs::write(
        seed.join("design/.gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    std::fs::write(seed.join("design/brand logo.bin"), pointer_text(v1)).unwrap();
    std::fs::write(seed.join("code.rs"), "pub fn v() -> u32 { 1 }\n").unwrap();
    git(&seed, &["add", "."]);
    git(&seed, &["commit", "-qm", "lfs base"]);
    git(&seed, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    let head = git(&seed, &["rev-parse", "HEAD"]);
    let manifest = LfsManifest {
        entries: vec![LfsEntry {
            path: "design/brand logo.bin".into(),
            mode: "100644".into(),
            blob_oid: git(&seed, &["rev-parse", "HEAD:design/brand logo.bin"]),
            sha256: sha256_hex(v1),
            size: v1.len() as u64,
        }],
    };
    (head, manifest)
}

fn make_node(root: &Path, git_bin: &Path, central: &Central) -> (NodeGit, Node) {
    let mut cfg = config(root);
    cfg.git = git_bin.to_owned();
    let ng = node_with(cfg.clone());
    let n = cfg.node(remote(central));
    (ng, n)
}

/// Criterion 1: code-only change, new asset, edit, rename, delete, changed
/// attributes, edit then revert, and invalid pointer, inspecting Git blobs
/// and actual cached bytes.
#[test]
fn staging_covers_code_only_new_edit_rename_delete_changed_attributes_revert_and_invalid_pointer() {
    let tools = tempfile::tempdir().unwrap();
    let git_bin = test_git_with_lfs(tools.path());
    let central = Central::start();
    let v1 = brand_logo_v1();
    let v2 = brand_logo_v2();
    let v1_digest = sha256_hex(&v1);
    let v2_digest = sha256_hex(&v2);
    let (base, _base_manifest) = seed_lfs_repo(&central, &v1);

    let root = tempfile::tempdir().unwrap();
    let (ng, _node) = make_node(root.path(), &git_bin, &central);
    let grant = central.grant("l7-c1", None);
    let attempt = Uuid::from_u128(701);
    let wt_path = root.path().join("wt");
    let wt = ng
        .start(&remote(&central), &grant, attempt, &wt_path)
        .unwrap();
    // Hydrate base object into cache and working tree.
    let v1_cache = objects::object_path(&wt.repository, &v1_digest).unwrap();
    std::fs::create_dir_all(v1_cache.parent().unwrap()).unwrap();
    std::fs::write(&v1_cache, &v1).unwrap();
    std::fs::write(wt_path.join("design/brand logo.bin"), &v1).unwrap();

    // 1. Code-only change: pointer blob unchanged, code blob ordinary.
    std::fs::write(wt_path.join("code.rs"), "pub fn v() -> u32 { 2 }\n").unwrap();
    let c_code = ng.commit(&wt_path, &[], "code only", None).unwrap();
    assert_eq!(
        git(
            &wt_path,
            &[
                "cat-file",
                "blob",
                &format!("{c_code}:design/brand logo.bin")
            ]
        ),
        pointer_text(&v1).trim()
    );
    assert_eq!(
        git(
            &wt_path,
            &["cat-file", "blob", &format!("{c_code}:code.rs")]
        ),
        "pub fn v() -> u32 { 2 }"
    );
    let inv_code = ng.inspect_commit_lfs(&wt_path, &c_code).unwrap();
    assert_eq!(inv_code.entries.len(), 1);
    assert_eq!(inv_code.entries[0].path, "design/brand logo.bin");
    assert_eq!(inv_code.entries[0].sha256, v1_digest);
    assert_eq!(inv_code.entries[0].size, v1.len() as u64);

    // 2. New asset: cleaned into pointer + cached bytes verified.
    let extra = b"brand-new-asset-payload-0123456789".to_vec();
    let extra_digest = sha256_hex(&extra);
    std::fs::write(wt_path.join("design/new icon.bin"), &extra).unwrap();
    let c_new = ng.commit(&wt_path, &[], "new asset", None).unwrap();
    assert_eq!(
        git(
            &wt_path,
            &["cat-file", "blob", &format!("{c_new}:design/new icon.bin")]
        ),
        pointer_text(&extra).trim()
    );
    assert_eq!(
        std::fs::read(objects::object_path(&wt.repository, &extra_digest).unwrap()).unwrap(),
        extra
    );
    let inv_new = ng.inspect_commit_lfs(&wt_path, &c_new).unwrap();
    assert_eq!(inv_new.entries.len(), 2);

    // 3. Edit: append "revision 2" to design/brand logo.bin.
    std::fs::write(wt_path.join("design/brand logo.bin"), &v2).unwrap();
    let c_edit = ng.commit(&wt_path, &[], "edit asset", None).unwrap();
    assert_eq!(
        git(
            &wt_path,
            &[
                "cat-file",
                "blob",
                &format!("{c_edit}:design/brand logo.bin")
            ]
        ),
        pointer_text(&v2).trim()
    );
    assert_eq!(
        std::fs::read(objects::object_path(&wt.repository, &v2_digest).unwrap()).unwrap(),
        v2
    );

    // 4. Edit then revert: revert design/brand logo.bin back to v1 in another commit.
    std::fs::write(wt_path.join("design/brand logo.bin"), &v1).unwrap();
    let c_revert = ng.commit(&wt_path, &[], "revert asset", None).unwrap();
    assert_eq!(
        git(
            &wt_path,
            &[
                "cat-file",
                "blob",
                &format!("{c_revert}:design/brand logo.bin")
            ]
        ),
        pointer_text(&v1).trim()
    );
    let range = ng
        .collect_lfs_range(&wt_path, &wt.repository, &base, &c_revert)
        .unwrap();
    // Tip only references v1 + extra, but required range objects include intermediate v2!
    assert!(range.tip.entries.iter().all(|e| e.sha256 != v2_digest));
    assert!(
        range
            .objects
            .iter()
            .any(|o| o.sha256 == v2_digest && o.size == v2.len() as u64)
    );
    assert!(
        range
            .objects
            .iter()
            .any(|o| o.sha256 == v1_digest && o.size == v1.len() as u64)
    );
    assert!(
        range
            .objects
            .iter()
            .any(|o| o.sha256 == extra_digest && o.size == extra.len() as u64)
    );

    // 5. Rename: inside design/ stays LFS under new path; outside design/ becomes plain blob.
    std::fs::rename(
        wt_path.join("design/new icon.bin"),
        wt_path.join("design/renamed icon.bin"),
    )
    .unwrap();
    std::fs::write(wt_path.join("plain.bin"), &extra).unwrap();
    let c_rename = ng.commit(&wt_path, &[], "rename asset", None).unwrap();
    let inv_rename = ng.inspect_commit_lfs(&wt_path, &c_rename).unwrap();
    let rename_paths: BTreeSet<&str> = inv_rename.entries.iter().map(|e| e.path.as_str()).collect();
    assert!(rename_paths.contains("design/renamed icon.bin"));
    assert!(!rename_paths.contains("design/new icon.bin"));
    assert!(!rename_paths.contains("plain.bin"));
    assert_eq!(
        git(
            &wt_path,
            &["cat-file", "blob", &format!("{c_rename}:plain.bin")]
        )
        .as_bytes(),
        extra.as_slice()
    );

    // 6. Delete: removed from tree and tip inventory.
    std::fs::remove_file(wt_path.join("design/renamed icon.bin")).unwrap();
    let c_delete = ng.commit(&wt_path, &[], "delete asset", None).unwrap();
    let inv_delete = ng.inspect_commit_lfs(&wt_path, &c_delete).unwrap();
    assert_eq!(inv_delete.entries.len(), 1);
    assert_eq!(inv_delete.entries[0].path, "design/brand logo.bin");

    // 7. Changed attributes: adding filter=lfs cleans untouched tracked file; removing it restores plain blob.
    let model = b"binary-model-payload-for-renormalize".to_vec();
    let model_digest = sha256_hex(&model);
    std::fs::write(wt_path.join("design/model.dat"), &model).unwrap();
    let c_plain_dat = ng.commit(&wt_path, &[], "plain dat", None).unwrap();
    assert_eq!(
        git(
            &wt_path,
            &[
                "cat-file",
                "blob",
                &format!("{c_plain_dat}:design/model.dat")
            ]
        )
        .as_bytes(),
        model.as_slice()
    );
    std::fs::write(
        wt_path.join("design/.gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n*.dat filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    let c_attr_add = ng.commit(&wt_path, &[], "enable dat lfs", None).unwrap();
    assert_eq!(
        git(
            &wt_path,
            &[
                "cat-file",
                "blob",
                &format!("{c_attr_add}:design/model.dat")
            ]
        ),
        pointer_text(&model).trim()
    );
    assert_eq!(
        std::fs::read(objects::object_path(&wt.repository, &model_digest).unwrap()).unwrap(),
        model
    );
    let inv_attr_add = ng.inspect_commit_lfs(&wt_path, &c_attr_add).unwrap();
    assert!(
        inv_attr_add
            .entries
            .iter()
            .any(|e| e.path == "design/model.dat" && e.sha256 == model_digest)
    );
    std::fs::write(
        wt_path.join("design/.gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n*.dat -filter\n",
    )
    .unwrap();
    let c_attr_rm = ng.commit(&wt_path, &[], "disable dat lfs", None).unwrap();
    assert_eq!(
        git(
            &wt_path,
            &["cat-file", "blob", &format!("{c_attr_rm}:design/model.dat")]
        )
        .as_bytes(),
        model.as_slice()
    );
    let inv_attr_rm = ng.inspect_commit_lfs(&wt_path, &c_attr_rm).unwrap();
    assert!(
        inv_attr_rm
            .entries
            .iter()
            .all(|e| e.path != "design/model.dat")
    );

    // 8. Invalid pointers: malformed pointer, uncleaned raw blob, stray non-LFS pointer, missing cached object.
    assert!(
        candidate::parse_lfs_pointer(
            "version https://git-lfs.github.com/spec/v1\noid sha256:not-hex\nsize 5\n"
        )
        .is_err()
    );
    assert!(
        candidate::parse_lfs_pointer(&format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 0\n",
            "a".repeat(64)
        ))
        .is_err()
    );
    // Commit raw uncleaned bytes under filter=lfs directly via plain git (bypassing filter).
    let raw_uncleaned = vec![0x42u8; 2048];
    std::fs::write(wt_path.join("design/bad.bin"), &raw_uncleaned).unwrap();
    git(
        &wt_path,
        &[
            "-c",
            "filter.lfs.required=false",
            "-c",
            "filter.lfs.clean=",
            "-c",
            "filter.lfs.process=",
            "add",
            "design/bad.bin",
        ],
    );
    git(
        &wt_path,
        &[
            "-c",
            "filter.lfs.required=false",
            "-c",
            "filter.lfs.clean=",
            "-c",
            "filter.lfs.process=",
            "commit",
            "-qm",
            "raw uncleaned",
        ],
    );
    let bad_raw = git(&wt_path, &["rev-parse", "HEAD"]);
    assert!(ng.inspect_commit_lfs(&wt_path, &bad_raw).is_err());

    // Commit malformed pointer text directly under filter=lfs.
    std::fs::write(
        wt_path.join("design/bad.bin"),
        "version https://git-lfs.github.com/spec/v1\noid sha256:bad\nsize 10\n",
    )
    .unwrap();
    git(
        &wt_path,
        &[
            "-c",
            "filter.lfs.required=false",
            "-c",
            "filter.lfs.clean=",
            "-c",
            "filter.lfs.process=",
            "add",
            "design/bad.bin",
        ],
    );
    git(
        &wt_path,
        &[
            "-c",
            "filter.lfs.required=false",
            "-c",
            "filter.lfs.clean=",
            "-c",
            "filter.lfs.process=",
            "commit",
            "-qm",
            "malformed pointer",
        ],
    );
    let bad_ptr = git(&wt_path, &["rev-parse", "HEAD"]);
    assert!(ng.inspect_commit_lfs(&wt_path, &bad_ptr).is_err());

    // Commit valid pointer whose cached object is absent from <repo>/lfs/objects.
    let ghost_digest = sha256_hex(b"missing-from-cache");
    std::fs::write(
        wt_path.join("design/bad.bin"),
        format!("version https://git-lfs.github.com/spec/v1\noid sha256:{ghost_digest}\nsize 18\n"),
    )
    .unwrap();
    git(
        &wt_path,
        &[
            "-c",
            "filter.lfs.required=false",
            "-c",
            "filter.lfs.clean=",
            "-c",
            "filter.lfs.process=",
            "add",
            "design/bad.bin",
        ],
    );
    git(
        &wt_path,
        &[
            "-c",
            "filter.lfs.required=false",
            "-c",
            "filter.lfs.clean=",
            "-c",
            "filter.lfs.process=",
            "commit",
            "-qm",
            "missing cache object",
        ],
    );
    let missing_obj = git(&wt_path, &["rev-parse", "HEAD"]);
    assert!(
        ng.collect_lfs_range(&wt_path, &wt.repository, &c_attr_rm, &missing_obj)
            .is_err()
    );

    // Commit stray LFS pointer at a non-LFS path.
    ng.ok(&wt_path, &["checkout", "-q", "--detach", &c_attr_rm], None)
        .unwrap();
    std::fs::write(wt_path.join("stray.txt"), pointer_text(&v1)).unwrap();
    git(&wt_path, &["add", "stray.txt"]);
    git(&wt_path, &["commit", "-qm", "stray pointer"]);
    let stray = git(&wt_path, &["rev-parse", "HEAD"]);
    assert!(ng.inspect_commit_lfs(&wt_path, &stray).is_err());
}

/// Criterion 2: a simulated receiver lacking an intermediate object cannot yield
/// a recoverable receipt; resume after restart transfers only missing bytes and
/// acknowledges once.
#[test]
fn receiver_missing_intermediate_object_and_checkpoint_replay_acknowledges_once() {
    let tools = tempfile::tempdir().unwrap();
    let git_bin = test_git_with_lfs(tools.path());
    let peer = Arc::new(Mutex::new(PeerState::default()));
    let central = Central::start_with(peer_router(Arc::clone(&peer)));
    peer.lock().unwrap().repository = Some(central.remote());
    let v1 = brand_logo_v1();
    let v2 = brand_logo_v2();
    let v1_digest = sha256_hex(&v1);
    let v2_digest = sha256_hex(&v2);
    let (_base, base_manifest) = seed_lfs_repo(&central, &v1);

    let attempt = Uuid::from_u128(702);
    let grant = central.grant("l7-c2", None);
    central
        .grants
        .lock()
        .unwrap()
        .insert(attempt, grant.clone());
    let source = SourceIdentity {
        repository_id: grant.repository_id,
        binding_generation: 1,
        checkout_head: grant.base.clone(),
    };

    let manifest_bytes = scoped_bytes(&source, &base_manifest);
    {
        let mut g = peer.lock().unwrap();
        g.stored.insert(v1_digest.clone(), v1.clone());
        g.manifests.insert(
            (grant.repository_id, grant.base.clone()),
            manifest_bytes.clone(),
        );
        g.plans.insert(
            attempt,
            Workspaces {
                primary_lfs_v1: Some(LfsSource {
                    repository_id: source.repository_id,
                    binding_generation: 1,
                    checkout_head: source.checkout_head.clone(),
                    manifest_sha256: sha256_hex(&manifest_bytes),
                    manifest_size: manifest_bytes.len() as u64,
                }),
                ..Workspaces::default()
            },
        );
    }

    let root = tempfile::tempdir().unwrap();
    let (ng, node) = make_node(root.path(), &git_bin, &central);
    let primary = root.path().join("primary");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        node.start(attempt, primary.clone(), grant.clone())
            .await
            .unwrap();
        let hydrated = node
            .prepare_workspace_sources(
                LfsPreparation {
                    attempt,
                    project_id: Uuid::from_u128(77),
                    primary: primary.clone(),
                    source: source.clone(),
                    remaining: Duration::from_secs(60),
                    required: true,
                },
                |_| Ok(()),
            )
            .await
            .unwrap()
            .unwrap();
        drop(hydrated);

        // Edit to v2, commit intermediate revision, then revert to v1 in tip.
        std::fs::write(primary.join("design/brand logo.bin"), &v2).unwrap();
        let intermediate = ng.commit(&primary, &[], "append revision 2", None).unwrap();
        assert_eq!(
            git(
                &primary,
                &[
                    "cat-file",
                    "blob",
                    &format!("{intermediate}:design/brand logo.bin")
                ]
            ),
            pointer_text(&v2).trim()
        );
        std::fs::write(primary.join("design/brand logo.bin"), &v1).unwrap();

        let operation = Uuid::from_u128(8801);
        let frozen_slot = Arc::new(Mutex::new(None::<aq_worker_protocol::ObjectId>));

        // Successful PUTs cannot mask negotiation that makes no progress.
        peer.lock().unwrap().stuck_missing = true;
        let slot = Arc::clone(&frozen_slot);
        let error = node
            .finish_result_with_checkpoint(
                primary.clone(),
                attempt,
                None,
                None,
                Some(LfsCheckpoint {
                    operation,
                    binding_generation: 1,
                }),
                async move |head| {
                    *slot.lock().unwrap() = Some(head);
                    Ok(())
                },
            )
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("made no progress"),
            "{error:#}"
        );
        assert!(!primary.with_extension("lfs-result.json").exists());
        assert!(central.head(&grant.task_ref).is_none());
        peer.lock().unwrap().stuck_missing = false;

        // 1. Peer omits intermediate object v2 from receipt -> client refuses, no receipt saved!
        peer.lock().unwrap().omit_digest_in_receipt = Some(v2_digest.clone());
        let slot = Arc::clone(&frozen_slot);
        let err = node
            .finish_result_with_checkpoint(
                primary.clone(),
                attempt,
                None,
                None,
                Some(LfsCheckpoint {
                    operation,
                    binding_generation: 1,
                }),
                async move |head| {
                    *slot.lock().unwrap() = Some(head);
                    Ok(())
                },
            )
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("covering receipt"),
            "unexpected error: {err:#}"
        );
        assert!(!primary.with_extension("lfs-result.json").exists());
        assert!(primary.with_extension("lfs-journal.json").is_file());
        let frozen = frozen_slot.lock().unwrap().clone().unwrap();

        // Reset peer's stored v2 to test a receiver lacking the intermediate object + resumable transfer.
        {
            let mut g = peer.lock().unwrap();
            g.omit_digest_in_receipt = None;
            g.stored.remove(&v2_digest);

            g.receipts.clear();
            g.uploaded_bytes.clear();
            g.write_object_calls = 0;
            g.write_complete_calls = 0;
            g.write_missing_calls = 0;
            // Drop the response ambiguously AFTER accepting the complete object.
            g.drop_after_chunks = Some(1);
            // Also drop negotiation once AFTER persisting coverage.
            g.drop_complete_once = true;
        }
        // Reset the local journal for fresh whole-object replay measurement.
        std::fs::remove_file(primary.with_extension("lfs-journal.json")).unwrap();

        // Pass 1: ambiguous 502 after the peer accepted the complete object.
        drop(node);
        let (_, restarted1) = make_node(root.path(), &git_bin, &central);
        let err1 = restarted1
            .finish_result_with_checkpoint(
                primary.clone(),
                attempt,
                None,
                Some(frozen.clone()),
                Some(LfsCheckpoint {
                    operation,
                    binding_generation: 1,
                }),
                async |_| Ok(()),
            )
            .await
            .unwrap_err();
        assert!(format!("{err1:#}").contains("502"), "{err1:#}");
        assert!(!primary.with_extension("lfs-result.json").exists());
        let journal: CandidateUploadJournal = serde_json::from_slice(
            &std::fs::read(primary.with_extension("lfs-journal.json")).unwrap(),
        )
        .unwrap();
        assert!(journal.pending_chunk.is_some());
        assert_eq!(
            peer.lock().unwrap().stored.get(&v2_digest).unwrap().len(),
            v2.len()
        );

        // Pass 2: stage replay and negotiation transfer no objects, then hit
        // ambiguous 502 after the peer recorded durable coverage.
        drop(restarted1);
        let (_, restarted2) = make_node(root.path(), &git_bin, &central);
        let err2 = restarted2
            .finish_result_with_checkpoint(
                primary.clone(),
                attempt,
                None,
                Some(frozen.clone()),
                Some(LfsCheckpoint {
                    operation,
                    binding_generation: 1,
                }),
                async |_| Ok(()),
            )
            .await
            .unwrap_err();
        assert!(format!("{err2:#}").contains("502"), "{err2:#}");
        assert!(!primary.with_extension("lfs-result.json").exists());
        let journal2: CandidateUploadJournal = serde_json::from_slice(
            &std::fs::read(primary.with_extension("lfs-journal.json")).unwrap(),
        )
        .unwrap();
        assert!(journal2.pending_chunk.is_some());
        assert_eq!(peer.lock().unwrap().write_complete_calls, 1);

        // Pass 3: stage replay and negotiation confirm coverage without resending objects.
        drop(restarted2);
        let (_, restarted3) = make_node(root.path(), &git_bin, &central);
        let pushed = restarted3
            .finish_result_with_checkpoint(
                primary.clone(),
                attempt,
                None,
                Some(frozen.clone()),
                Some(LfsCheckpoint {
                    operation,
                    binding_generation: 1,
                }),
                async |_| Ok(()),
            )
            .await
            .unwrap();
        assert_eq!(
            pushed,
            Pushed::Pushed {
                task_ref: grant.task_ref.clone(),
                commit: frozen.hex.clone(),
            }
        );
        assert!(primary.with_extension("lfs-result.json").is_file());
        assert!(!primary.with_extension("lfs-journal.json").exists());
        let stats = peer.lock().unwrap();
        assert_eq!(stats.write_complete_calls, 1, "acknowledged exactly once");
        assert_eq!(
            stats.uploaded_bytes.get(&v2_digest).copied(),
            Some(v2.len() as u64),
            "exact missing bytes transferred with zero resend"
        );
        assert_eq!(
            stats.uploaded_bytes.get(&v1_digest).copied().unwrap_or(0),
            0,
            "base object already on peer was never re-uploaded"
        );
    });
}

/// Criterion 3: cancellation/terminal recovery paths retain recoverable work,
/// disk cleanup cannot remove the last pending copy, and a read-only source
/// cannot be uploaded as a writable one.
#[test]
fn cancellation_retention_disk_cleanup_protection_and_read_only_refusal() {
    let tools = tempfile::tempdir().unwrap();
    let git_bin = test_git_with_lfs(tools.path());
    let peer = Arc::new(Mutex::new(PeerState::default()));
    let central = Central::start_with(peer_router(Arc::clone(&peer)));
    peer.lock().unwrap().repository = Some(central.remote());
    let v1 = brand_logo_v1();
    let v2 = brand_logo_v2();
    let v1_digest = sha256_hex(&v1);
    let v2_digest = sha256_hex(&v2);
    let (base, base_manifest) = seed_lfs_repo(&central, &v1);

    let attempt = Uuid::from_u128(703);
    let ro_project = Uuid::from_u128(901);
    let ro_repo = Uuid::from_u128(902);
    let grant = central.grant("l7-c3", None);
    central
        .grants
        .lock()
        .unwrap()
        .insert(attempt, grant.clone());
    let primary_source = SourceIdentity {
        repository_id: grant.repository_id,
        binding_generation: 1,
        checkout_head: base.clone(),
    };

    let manifest_bytes = scoped_bytes(&primary_source, &base_manifest);
    let ro_source = SourceIdentity {
        repository_id: ro_repo,
        binding_generation: 1,
        checkout_head: base.clone(),
    };
    let ro_bytes = scoped_bytes(&ro_source, &base_manifest);
    let ro_sibling = Project {
        project_id: ro_project,
        project_revision: 1,
        binding_generation: 1,
        access: Access::Read,
        checkout_head: base.clone(),
        lfs_v1: Some(LfsSource {
            repository_id: ro_repo,
            binding_generation: 1,
            checkout_head: base.clone(),
            manifest_sha256: sha256_hex(&ro_bytes),
            manifest_size: ro_bytes.len() as u64,
        }),
        submodule_v1: None,
        git: Grant {
            endpoint: project_endpoint(ro_project, ro_repo),
            repository_id: ro_repo,
            base: base.clone(),
            task_ref: "refs/heads/aq/l7-c3-ro".into(),
            lease: None,
            update_from_main: false,
            allow_merge: false,
            optional_history: false,
            branches: BTreeMap::new(),
        },
    };
    {
        let mut g = peer.lock().unwrap();
        g.stored.insert(v1_digest.clone(), v1.clone());
        g.manifests
            .insert((grant.repository_id, base.clone()), manifest_bytes.clone());
        g.manifests
            .insert((ro_repo, base.clone()), ro_bytes.clone());
        g.forbid_write_for_repo.insert(ro_repo);
        g.plans.insert(
            attempt,
            Workspaces {
                primary_lfs_v1: Some(LfsSource {
                    repository_id: primary_source.repository_id,
                    binding_generation: 1,
                    checkout_head: primary_source.checkout_head.clone(),
                    manifest_sha256: sha256_hex(&manifest_bytes),
                    manifest_size: manifest_bytes.len() as u64,
                }),
                workspaces: vec![ro_sibling],
                ..Workspaces::default()
            },
        );
    }

    let root = tempfile::tempdir().unwrap();
    let (ng, node) = make_node(root.path(), &git_bin, &central);
    let primary = root.path().join("primary");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        node.start(attempt, primary.clone(), grant.clone())
            .await
            .unwrap();
        let hydrated = node
            .prepare_workspace_sources(
                LfsPreparation {
                    attempt,
                    project_id: Uuid::from_u128(77),
                    primary: primary.clone(),
                    source: primary_source.clone(),
                    remaining: Duration::from_secs(60),
                    required: true,
                },
                |_| Ok(()),
            )
            .await
            .unwrap()
            .unwrap();
        // Drop active hydration lease to simulate restart / post-stop state.
        drop(hydrated);

        // Read-only sibling cannot be uploaded as primary or as writable sibling.
        let ro_path = checkout_path(&primary, ro_project);
        std::fs::write(ro_path.join("design/brand logo.bin"), &v2).unwrap();
        let ro_err = node
            .finish_result_with_checkpoint(
                ro_path.clone(),
                attempt,
                None,
                None,
                Some(LfsCheckpoint {
                    operation: Uuid::from_u128(8802),
                    binding_generation: 1,
                }),
                async |_| Ok(()),
            )
            .await
            .unwrap_err();
        assert!(
            format!("{ro_err:#}").contains("read-only or sibling source cannot be uploaded"),
            "{ro_err:#}"
        );
        let ro_tree = NodeGit::open(&ro_path).unwrap();
        let direct_err = ng
            .retain_lfs_range(
                &remote(&central),
                &ro_tree,
                &base,
                Some(Uuid::from_u128(8802)),
                Some(ro_source),
                Access::Read,
            )
            .unwrap_err();
        assert!(
            format!("{direct_err:#}").contains("read-only source cannot be uploaded"),
            "{direct_err:#}"
        );
        node.finish_siblings_with_checkpoint(attempt, &primary, None, Some(Uuid::from_u128(8802)))
            .await
            .unwrap();
        assert!(
            !peer.lock().unwrap().observed_writes.contains(&ro_repo),
            "read-only sibling must never trigger LFS writes"
        );

        // Simulate cancellation/interrupted copy-back of edited asset v2 to primary,
        // followed by interrupted upload -> pending copy must survive disk cleanup!
        std::fs::write(primary.join("design/brand logo.bin"), &v2).unwrap();
        peer.lock().unwrap().drop_after_chunks = Some(2);
        let operation = Uuid::from_u128(8803);
        let frozen_slot = Arc::new(Mutex::new(None::<aq_worker_protocol::ObjectId>));
        let slot = Arc::clone(&frozen_slot);
        assert!(
            node.finish_result_with_checkpoint(
                primary.clone(),
                attempt,
                None,
                None,
                Some(LfsCheckpoint {
                    operation,
                    binding_generation: 1,
                }),
                async move |head| {
                    *slot.lock().unwrap() = Some(head);
                    Ok(())
                },
            )
            .await
            .is_err()
        );
        let frozen = frozen_slot.lock().unwrap().clone().unwrap();
        let repo = ng.repository(grant.repository_id);
        let all_digests = BTreeSet::from([v1_digest, v2_digest.clone()]);

        // Even with NO active lease and an empty caller-supplied pinned set,
        // disk cleanup CANNOT remove the last pending copy!
        assert_eq!(
            objects::evict(&repo, &all_digests, &BTreeSet::new()).unwrap(),
            0,
            "disk cleanup cannot remove pending LFS objects"
        );
        assert_eq!(
            std::fs::read(objects::object_path(&repo, &v2_digest).unwrap()).unwrap(),
            v2
        );

        // Recovery finishes upload and pushes; cleanup after verified push releases pending pin.
        let pushed = node
            .finish_result_with_checkpoint(
                primary.clone(),
                attempt,
                None,
                Some(frozen.clone()),
                Some(LfsCheckpoint {
                    operation,
                    binding_generation: 1,
                }),
                async |_| Ok(()),
            )
            .await
            .unwrap();
        assert_eq!(
            pushed,
            Pushed::Pushed {
                task_ref: grant.task_ref.clone(),
                commit: frozen.hex.clone(),
            }
        );
        node.end_siblings(&primary).await.unwrap();
        node.end(primary.clone()).await.unwrap();
        assert!(objects::pending_pins(&repo).unwrap().is_empty());
        assert_eq!(
            objects::evict(&repo, &all_digests, &BTreeSet::new()).unwrap(),
            (v1.len() + v2.len()) as u64
        );
    });
}

/// Criterion 3 (conflict retention): a push that meets another writer's head is
/// refused and keeps its commit on the worktree's HEAD with the pending LFS pin,
/// so disk cleanup cannot delete it before a later push.
#[test]
fn push_conflict_keeps_the_commit_and_its_pending_lfs_pin() {
    let tools = tempfile::tempdir().unwrap();
    let git_bin = test_git_with_lfs(tools.path());
    let peer = Arc::new(Mutex::new(PeerState::default()));
    let central = Central::start_with(peer_router(Arc::clone(&peer)));
    peer.lock().unwrap().repository = Some(central.remote());
    let v1 = brand_logo_v1();
    let v2 = brand_logo_v2();
    let v1_digest = sha256_hex(&v1);
    let v2_digest = sha256_hex(&v2);
    let (base, base_manifest) = seed_lfs_repo(&central, &v1);

    let attempt = Uuid::from_u128(704);
    let grant = central.grant("l7-conflict", None);
    central
        .grants
        .lock()
        .unwrap()
        .insert(attempt, grant.clone());
    let source = SourceIdentity {
        repository_id: grant.repository_id,
        binding_generation: 1,
        checkout_head: base.clone(),
    };

    let manifest_bytes = scoped_bytes(&source, &base_manifest);
    {
        let mut g = peer.lock().unwrap();
        g.stored.insert(v1_digest.clone(), v1.clone());
        g.manifests
            .insert((grant.repository_id, base.clone()), manifest_bytes.clone());
        g.plans.insert(
            attempt,
            Workspaces {
                primary_lfs_v1: Some(LfsSource {
                    repository_id: source.repository_id,
                    binding_generation: 1,
                    checkout_head: source.checkout_head.clone(),
                    manifest_sha256: sha256_hex(&manifest_bytes),
                    manifest_size: manifest_bytes.len() as u64,
                }),
                ..Workspaces::default()
            },
        );
    }

    let root = tempfile::tempdir().unwrap();
    let (ng, node) = make_node(root.path(), &git_bin, &central);
    let primary = root.path().join("primary");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        node.start(attempt, primary.clone(), grant.clone())
            .await
            .unwrap();
        drop(
            node.prepare_workspace_sources(
                LfsPreparation {
                    attempt,
                    project_id: Uuid::from_u128(77),
                    primary: primary.clone(),
                    source: source.clone(),
                    remaining: Duration::from_secs(60),
                    required: true,
                },
                |_| Ok(()),
            )
            .await
            .unwrap()
            .unwrap(),
        );
        // Move task_ref centrally so the push meets another writer's head.
        central.commit(&grant.task_ref, &base, "other.txt", "concurrent\n");
        std::fs::write(primary.join("design/brand logo.bin"), &v2).unwrap();
        let pushed = node
            .finish_result_with_checkpoint(
                primary.clone(),
                attempt,
                None,
                None,
                Some(LfsCheckpoint {
                    operation: Uuid::from_u128(8804),
                    binding_generation: 1,
                }),
                async |_| Ok(()),
            )
            .await;
        assert!(pushed.is_err());
        let kept = git(&primary, &["rev-parse", "HEAD"]);
        assert_ne!(kept, base);
        let repo = ng.repository(grant.repository_id);
        assert!(objects::pending_pins(&repo).unwrap().contains(&v2_digest));
        assert_eq!(
            objects::evict(
                &repo,
                &BTreeSet::from([v2_digest.clone()]),
                &BTreeSet::new()
            )
            .unwrap(),
            0
        );
        assert_eq!(
            std::fs::read(objects::object_path(&repo, &v2_digest).unwrap()).unwrap(),
            v2
        );
    });
}

/// Criterion 4: a second empty fixture node restores BOTH versions (intermediate
/// `revision 2` commit and reverted tip commit) completely offline from the
/// verified handoff.
#[test]
fn second_empty_fixture_node_restores_both_versions_offline() {
    let tools = tempfile::tempdir().unwrap();
    let git_bin = test_git_with_lfs(tools.path());
    run_two_node_offline_restore(&git_bin);
}

/// Real pinned `git-lfs` client end-to-end check (runs in CI when
/// `AQ_TEST_GIT_RUNTIME` is set).
#[test]
fn real_client_lfs_checkpoint_and_offline_restore() {
    let Ok(runtime) = std::env::var("AQ_TEST_GIT_RUNTIME") else {
        eprintln!("real LFS L7 checkpoint/restore runs in CI with AQ_TEST_GIT_RUNTIME");
        return;
    };
    let git_bin = Path::new(&runtime).join("bin/git");
    run_two_node_offline_restore(&git_bin);
}

fn run_two_node_offline_restore(git_bin: &Path) {
    let peer = Arc::new(Mutex::new(PeerState::default()));
    let central = Central::start_with(peer_router(Arc::clone(&peer)));
    peer.lock().unwrap().repository = Some(central.remote());
    let v1 = brand_logo_v1();
    let v2 = brand_logo_v2();
    let v1_digest = sha256_hex(&v1);
    let v2_digest = sha256_hex(&v2);
    let (base, base_manifest) = seed_lfs_repo(&central, &v1);

    let attempt1 = Uuid::from_u128(710);
    let grant1 = central.grant("l7-handoff", None);
    central
        .grants
        .lock()
        .unwrap()
        .insert(attempt1, grant1.clone());
    let source1 = SourceIdentity {
        repository_id: grant1.repository_id,
        binding_generation: 1,
        checkout_head: base.clone(),
    };

    let base_manifest_bytes = scoped_bytes(&source1, &base_manifest);
    {
        let mut g = peer.lock().unwrap();
        g.stored.insert(v1_digest.clone(), v1.clone());
        g.manifests.insert(
            (grant1.repository_id, base.clone()),
            base_manifest_bytes.clone(),
        );
        g.plans.insert(
            attempt1,
            Workspaces {
                primary_lfs_v1: Some(LfsSource {
                    repository_id: source1.repository_id,
                    binding_generation: 1,
                    checkout_head: source1.checkout_head.clone(),
                    manifest_sha256: sha256_hex(&base_manifest_bytes),
                    manifest_size: base_manifest_bytes.len() as u64,
                }),
                ..Workspaces::default()
            },
        );
    }

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (rev2_commit, tip_commit, rev2_manifest, tip_manifest) = runtime.block_on(async {
        let node1_root = tempfile::tempdir().unwrap();
        let (ng1, node1) = make_node(node1_root.path(), git_bin, &central);
        let primary1 = node1_root.path().join("primary");
        node1
            .start(attempt1, primary1.clone(), grant1.clone())
            .await
            .unwrap();
        drop(
            node1
                .prepare_workspace_sources(
                    LfsPreparation {
                        attempt: attempt1,
                        project_id: Uuid::from_u128(77),
                        primary: primary1.clone(),
                        source: source1.clone(),
                        remaining: Duration::from_secs(60),
                        required: true,
                    },
                    |_| Ok(()),
                )
                .await
                .unwrap()
                .unwrap(),
        );
        // Append "revision 2", commit, then revert in another commit.
        std::fs::write(primary1.join("design/brand logo.bin"), &v2).unwrap();
        let rev2_commit = ng1.commit(&primary1, &[], "revision 2", None).unwrap();
        let rev2_manifest = ng1.inspect_commit_lfs(&primary1, &rev2_commit).unwrap();
        std::fs::write(primary1.join("design/brand logo.bin"), &v1).unwrap();
        let pushed = node1
            .finish_result_with_checkpoint(
                primary1.clone(),
                attempt1,
                None,
                None,
                Some(LfsCheckpoint {
                    operation: Uuid::from_u128(8810),
                    binding_generation: 1,
                }),
                async |_| Ok(()),
            )
            .await
            .unwrap();
        let Pushed::Pushed {
            commit: tip_commit, ..
        } = pushed
        else {
            panic!("expected pushed handoff");
        };
        let tip_manifest = ng1.inspect_commit_lfs(&primary1, &tip_commit).unwrap();
        (rev2_commit, tip_commit, rev2_manifest, tip_manifest)
    });

    // Node 1 is completely dropped. Now start a brand-new empty Node 2 and
    // restore BOTH versions (reverted tip v1 AND intermediate rev2 v2) offline!
    let node2_root = tempfile::tempdir().unwrap();
    let (_, node2) = make_node(node2_root.path(), git_bin, &central);
    for (idx, (commit, manifest, expected_bytes, expected_digest)) in [
        (tip_commit, tip_manifest, v1.as_slice(), v1_digest.as_str()),
        (
            rev2_commit,
            rev2_manifest,
            v2.as_slice(),
            v2_digest.as_str(),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let attempt = Uuid::from_u128(720 + idx as u128);
        let grant = Grant {
            lease: Some(commit.clone()),
            ..central.grant("l7-handoff", None)
        };
        central
            .grants
            .lock()
            .unwrap()
            .insert(attempt, grant.clone());
        let source = SourceIdentity {
            repository_id: grant.repository_id,
            binding_generation: 1,
            checkout_head: commit.clone(),
        };

        let manifest_bytes = scoped_bytes(&source, &manifest);
        {
            let mut g = peer.lock().unwrap();
            g.manifests.insert(
                (grant.repository_id, commit.clone()),
                manifest_bytes.clone(),
            );
            g.plans.insert(
                attempt,
                Workspaces {
                    primary_lfs_v1: Some(LfsSource {
                        repository_id: source.repository_id,
                        binding_generation: 1,
                        checkout_head: commit,
                        manifest_sha256: sha256_hex(&manifest_bytes),
                        manifest_size: manifest_bytes.len() as u64,
                    }),
                    ..Workspaces::default()
                },
            );
        }
        let wt = node2_root.path().join(format!("restore-{idx}"));
        runtime.block_on(async {
            node2.start(attempt, wt.clone(), grant).await.unwrap();
            let hydrated = node2
                .prepare_workspace_sources(
                    LfsPreparation {
                        attempt,
                        project_id: Uuid::from_u128(77),
                        primary: wt.clone(),
                        source,
                        remaining: Duration::from_secs(60),
                        required: true,
                    },
                    |_| Ok(()),
                )
                .await
                .unwrap()
                .unwrap();
            hydrated.revalidate(&wt).unwrap();
            let restored = std::fs::read(wt.join("design/brand logo.bin")).unwrap();
            assert_eq!(restored, expected_bytes);
            assert_eq!(sha256_hex(&restored), expected_digest);
        });
    }
}

/// Executable peer request/response wire examples for authenticated LFS
/// read and checkpoint-bound write exchanges.
#[test]
fn executable_peer_wire_examples_for_read_and_write_exchange() {
    let attempt = Uuid::from_u128(0x1001);
    let repository_id = Uuid::from_u128(0x2002);
    let checkpoint_operation = Uuid::from_u128(0x3003);
    let base = "1".repeat(40);
    let head = "2".repeat(40);
    let payload = brand_logo_v2();
    let digest = sha256_hex(&payload);
    let size = payload.len() as u64;

    let source = SourceIdentity {
        repository_id,
        binding_generation: 4,
        checkout_head: base.clone(),
    };
    let read_request = objects::ObjectRequest {
        attempt,
        source: source.clone(),
        sha256: digest.clone(),
        size,
    };
    let read_json = serde_json::to_value(&read_request).unwrap();
    assert_eq!(
        serde_json::from_value::<objects::ObjectRequest>(read_json).unwrap(),
        read_request
    );

    let write_request = CandidateWrite {
        attempt,
        source,
        checkpoint_operation,
        candidate_base: base,
        candidate_head: head,
        objects: vec![DigestSize {
            sha256: digest.clone(),
            size,
        }],
    };
    let range = write_request.range();
    let json = serde_json::to_value(&range).unwrap();
    assert_eq!(
        json,
        serde_json::json!({"operation_id":checkpoint_operation,"binding_generation":4,"base":"1".repeat(40),"head":"2".repeat(40)})
    );
    let missing_reply = WriteMissingReply {
        missing: vec![DigestSize {
            sha256: digest,
            size,
        }],
    };
    let json = serde_json::to_value(&missing_reply).unwrap();
    assert_eq!(json.as_object().unwrap().len(), 1);
    assert_eq!(
        serde_json::from_value::<WriteMissingReply>(json).unwrap(),
        missing_reply
    );
    assert!(
        serde_json::from_value::<WriteMissingReply>(serde_json::json!({"missing":[],"offsets":{}}))
            .is_err()
    );
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../tools/packaging/fixtures/workspace-lfs.json"
    ))
    .unwrap();
    assert_eq!(fixture["range"], serde_json::to_value(&range).unwrap());
    assert_eq!(
        fixture["source"],
        serde_json::to_value(&write_request.source).unwrap()
    );
    assert_eq!(
        fixture["missing_response"],
        serde_json::to_value(&missing_reply).unwrap()
    );
    assert_eq!(
        fixture["object"],
        serde_json::to_value(&write_request.objects[0]).unwrap()
    );
    assert_eq!(
        fixture["complete_response"],
        serde_json::json!({"missing":[]})
    );
    let descriptor: LfsSource =
        serde_json::from_value(fixture["manifest_descriptor"].clone()).unwrap();
    let verified = descriptor
        .verify_manifest(fixture["manifest_bytes"].as_str().unwrap().as_bytes())
        .unwrap();
    assert_eq!(
        serde_json::to_value(crate::workspaces::ScopedLfsManifest::new(
            &write_request.source,
            &verified
        ))
        .unwrap(),
        fixture["manifest"]
    );
    assert_eq!(
        fixture["prefix"],
        serde_json::json!(format!(
            "/v1/git/grants/{attempt}/workspaces/lfs/{repository_id}"
        ))
    );
    let id = write_request.transfer_id();
    assert_eq!(fixture["transfer_id"], serde_json::json!(id));
    let mut sibling = write_request.clone();
    sibling.source.repository_id = Uuid::from_u128(0x2003);
    assert_ne!(id, sibling.transfer_id());
    assert_eq!(id, write_request.transfer_id());
}

/// Native managed recording (`POST /v1/agent/workspace/commits`) stages LFS
/// edits cleanly and pins intermediate objects against disk cleanup.
#[cfg(feature = "environment-try")]
#[test]
fn recorded_snapshot_stages_lfs_and_pins_intermediate_object() {
    let tools = tempfile::tempdir().unwrap();
    let git_bin = test_git_with_lfs(tools.path());
    let central = Central::start();
    let v1 = brand_logo_v1();
    let v2 = brand_logo_v2();
    let v1_digest = sha256_hex(&v1);
    let v2_digest = sha256_hex(&v2);
    let (_base, _) = seed_lfs_repo(&central, &v1);

    let root = tempfile::tempdir().unwrap();
    let (ng, _) = make_node(root.path(), &git_bin, &central);
    let grant = central.grant("l7-record", None);
    let attempt = Uuid::from_u128(730);
    let wt_path = root.path().join("wt");
    let wt = ng
        .start(&remote(&central), &grant, attempt, &wt_path)
        .unwrap();
    let v1_cache = objects::object_path(&wt.repository, &v1_digest).unwrap();
    std::fs::create_dir_all(v1_cache.parent().unwrap()).unwrap();
    std::fs::write(&v1_cache, &v1).unwrap();

    let recorded = ng
        .record(&wt, "record revision 2", None, |snapshot| {
            std::fs::write(snapshot.join("design/brand logo.bin"), &v2)?;
            Ok(())
        })
        .unwrap();
    assert_eq!(
        git(
            &wt_path,
            &[
                "cat-file",
                "blob",
                &format!("{recorded}:design/brand logo.bin")
            ]
        ),
        pointer_text(&v2).trim()
    );
    assert!(
        objects::pending_pins(&wt.repository)
            .unwrap()
            .contains(&v2_digest)
    );
    assert_eq!(
        objects::evict(
            &wt.repository,
            &BTreeSet::from([v2_digest]),
            &BTreeSet::new()
        )
        .unwrap(),
        0
    );
}

/// M9a + L7: authorized pin update (`A -> C`) with LFS assets hydrates offline,
/// keeps `C` in the live parent index across checkpoint, record, and result,
/// keeps `A` in every outgoing Git commit, and pins/retains all LFS objects.
#[test]
fn pin_update_checkpoint_record_and_result_preserve_lfs_objects_and_keep_a() {
    let tools = tempfile::tempdir().unwrap();
    let git_bin = test_git_with_lfs(tools.path());
    let peer = Arc::new(Mutex::new(PeerState::default()));
    let central = Central::start_with(peer_router(Arc::clone(&peer)));
    peer.lock().unwrap().repository = Some(central.remote());
    let v1 = brand_logo_v1();
    let v2 = brand_logo_v2();
    let v1_digest = sha256_hex(&v1);
    let v2_digest = sha256_hex(&v2);
    let (_lfs_base, lfs_manifest) = seed_lfs_repo(&central, &v1);
    let fixture = central.submodule_pin_update_fixture();
    central.reject_gitlink_and_modules_changes();

    let attempt = Uuid::from_u128(791);
    let parent_repo = Uuid::from_u128(7);
    let child_project = Uuid::from_u128(31);
    let child_repo = Uuid::from_u128(32);
    let second_project = Uuid::from_u128(41);
    let second_repo = Uuid::from_u128(42);
    let grant = central.grant("l7-m9a", None);
    assert_eq!(grant.base, fixture.parent_a);
    central
        .grants
        .lock()
        .unwrap()
        .insert(attempt, grant.clone());

    let primary_source = SourceIdentity {
        repository_id: parent_repo,
        binding_generation: 1,
        checkout_head: fixture.parent_a.clone(),
    };

    let manifest_bytes = scoped_bytes(&primary_source, &lfs_manifest);
    let envelope = fixture.envelope(
        (Uuid::from_u128(8791), attempt),
        (parent_repo, 1),
        (child_repo, 2),
        Uuid::from_u128(9791),
    );
    let plan = Workspaces {
        primary_lfs_v1: Some(LfsSource {
            repository_id: parent_repo,
            binding_generation: 1,
            checkout_head: fixture.parent_a.clone(),
            manifest_sha256: sha256_hex(&manifest_bytes),
            manifest_size: manifest_bytes.len() as u64,
        }),
        workspaces: vec![
            fixture.updated_child(
                (child_project, child_repo, 2),
                (parent_repo, &fixture.parent_a),
                (&fixture.child_a, &fixture.child_c),
            ),
            fixture.second_child(second_project, second_repo, parent_repo, &fixture.parent_a),
        ],
        submodule_pin_update_v1: Some(envelope),
        ..Workspaces::default()
    };
    {
        let mut g = peer.lock().unwrap();
        g.stored.insert(v1_digest.clone(), v1.clone());
        g.manifests
            .insert((parent_repo, fixture.parent_a.clone()), manifest_bytes);
        g.plans.insert(attempt, plan);
    }

    let root = tempfile::tempdir().unwrap();
    let (ng, node) = make_node(root.path(), &git_bin, &central);
    let primary = root.path().join("primary");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let wt = runtime.block_on(async {
        let wt = node
            .start(attempt, primary.clone(), grant.clone())
            .await
            .unwrap();
        let hydrated = node
            .prepare_workspace_sources(
                LfsPreparation {
                    attempt,
                    project_id: Uuid::from_u128(77),
                    primary: primary.clone(),
                    source: primary_source,
                    remaining: Duration::from_secs(60),
                    required: true,
                },
                |_| Ok(()),
            )
            .await
            .unwrap()
            .unwrap();
        hydrated.revalidate(&primary).unwrap();
        drop(hydrated);
        wt
    });

    assert_eq!(
        git(
            &primary,
            &["ls-files", "--stage", "--", ":(literal)deps/shared"]
        ),
        format!("160000 {} 0\tdeps/shared", fixture.child_c)
    );
    assert_eq!(
        std::fs::read(primary.join("design/brand logo.bin")).unwrap(),
        v1
    );

    // Checkpoint & record preserve LFS cleaning, keep A in outgoing commits, and keep C in live index.
    #[cfg(feature = "environment-try")]
    {
        let tried = ng
            .checkpoint(&remote(&central), &wt, "try lfs+pin", None, |tree| {
                let _ = std::fs::remove_dir(tree.join("deps/shared"));
                std::fs::write(tree.join("design/brand logo.bin"), &v2)?;
                std::fs::write(tree.join("code.rs"), "pub fn v() -> u32 { 2 }\n")?;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            git(&primary, &["ls-tree", &tried, "deps/shared"]),
            format!("160000 commit {}\tdeps/shared", fixture.child_a)
        );
        assert_eq!(
            git(
                &primary,
                &[
                    "cat-file",
                    "blob",
                    &format!("{tried}:design/brand logo.bin")
                ]
            ),
            pointer_text(&v2).trim()
        );

        let recorded = ng
            .record(&wt, "record lfs+pin", None, |tree| {
                let _ = std::fs::remove_dir(tree.join("deps/shared"));
                std::fs::write(tree.join("design/brand logo.bin"), &v2)?;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            git(&primary, &["ls-tree", &recorded, "deps/shared"]),
            format!("160000 commit {}\tdeps/shared", fixture.child_a)
        );
        assert!(
            objects::pending_pins(&wt.repository)
                .unwrap()
                .contains(&v2_digest)
        );
    }
    let _ = (&ng, &wt);

    // Final stopped result keeps A in outgoing commit, C in live index, and uploads v1 + v2 LFS objects.
    let _ = std::fs::remove_dir(primary.join("deps/shared"));
    std::fs::write(primary.join("design/brand logo.bin"), &v2).unwrap();
    std::fs::write(primary.join("code.rs"), "pub fn v() -> u32 { 3 }\n").unwrap();
    let operation = Uuid::from_u128(9792);
    let mut frozen = None;
    let pushed = runtime
        .block_on(node.finish_result_with_checkpoint(
            primary.clone(),
            attempt,
            None,
            None,
            Some(LfsCheckpoint {
                operation,
                binding_generation: 1,
            }),
            async |head| {
                frozen = Some(head);
                Ok(())
            },
        ))
        .unwrap();
    let Pushed::Pushed { commit, task_ref } = pushed else {
        panic!("expected pushed result");
    };
    assert_eq!(commit, frozen.unwrap().hex);
    assert_eq!(central.head(&task_ref), Some(commit.clone()));
    assert_eq!(
        git(&primary, &["ls-tree", &commit, "deps/shared"]),
        format!("160000 commit {}\tdeps/shared", fixture.child_a)
    );
    assert_eq!(
        git(&primary, &["ls-tree", &commit, "deps/other"]),
        format!("160000 commit {}\tdeps/other", fixture.second_pin)
    );
    assert_eq!(
        git(&primary, &["rev-parse", &format!("{commit}:.gitmodules")]),
        fixture.modules_blob
    );
    assert_eq!(
        git(
            &primary,
            &[
                "cat-file",
                "blob",
                &format!("{commit}:design/brand logo.bin")
            ]
        ),
        pointer_text(&v2).trim()
    );
    assert_eq!(
        git(
            &primary,
            &["ls-files", "--stage", "--", ":(literal)deps/shared"]
        ),
        format!("160000 {} 0\tdeps/shared", fixture.child_c)
    );
    let peer_state = peer.lock().unwrap();
    assert_eq!(peer_state.stored.get(&v2_digest), Some(&v2));
    assert!(peer_state.receipts.contains_key(&(parent_repo, operation)));
    assert!(central.child_pushes().is_empty());
}

fn scoped_bytes(source: &SourceIdentity, manifest: &LfsManifest) -> Vec<u8> {
    serde_json::to_vec(&crate::workspaces::ScopedLfsManifest::new(source, manifest)).unwrap()
}

#[test]
fn sibling_ranges_share_checkpoint_but_replay_independent_transfers_and_results() {
    use std::sync::atomic::Ordering;
    let tools = tempfile::tempdir().unwrap();
    let git_bin = test_git_with_lfs(tools.path());
    let peer = Arc::new(Mutex::new(PeerState::default()));
    let central = Central::start_with(peer_router(peer.clone()));
    peer.lock().unwrap().repository = Some(central.remote());
    let v1 = brand_logo_v1();
    let v2 = brand_logo_v2();
    let (base, manifest) = seed_lfs_repo(&central, &v1);
    let attempt = Uuid::from_u128(9050);
    let operation = Uuid::from_u128(9051);
    let grant = central.grant("siblings-primary", None);
    central
        .grants
        .lock()
        .unwrap()
        .insert(attempt, grant.clone());
    let primary_source = SourceIdentity {
        repository_id: grant.repository_id,
        binding_generation: 1,
        checkout_head: base.clone(),
    };
    let descriptor = |source: &SourceIdentity| {
        let bytes = scoped_bytes(source, &manifest);
        peer.lock().unwrap().manifests.insert(
            (source.repository_id, source.checkout_head.clone()),
            bytes.clone(),
        );
        LfsSource {
            repository_id: source.repository_id,
            binding_generation: source.binding_generation,
            checkout_head: source.checkout_head.clone(),
            manifest_sha256: sha256_hex(&bytes),
            manifest_size: bytes.len() as u64,
        }
    };
    let mut plan = Workspaces {
        primary_lfs_v1: Some(descriptor(&primary_source)),
        ..Default::default()
    };
    for (id, access, name) in [
        (9060, Access::Write, "sibling-a"),
        (9061, Access::Write, "sibling-b"),
        (9062, Access::Read, "sibling-ro"),
    ] {
        let id = Uuid::from_u128(id);
        let source = SourceIdentity {
            repository_id: id,
            binding_generation: 2,
            checkout_head: base.clone(),
        };
        let mut git = central.grant(name, None);
        git.repository_id = id;
        git.endpoint = project_endpoint(id, id);
        plan.workspaces.push(Project {
            project_id: id,
            project_revision: 1,
            binding_generation: 2,
            access,
            checkout_head: base.clone(),
            lfs_v1: Some(descriptor(&source)),
            submodule_v1: None,
            git,
        });
    }
    {
        let mut g = peer.lock().unwrap();
        g.plans.insert(attempt, plan.clone());
        g.stored.insert(sha256_hex(&v1), v1.clone());
        g.forbid_write_for_repo.insert(Uuid::from_u128(9062));
    }
    let root = tempfile::tempdir().unwrap();
    let restart = || {
        let mut cfg = config(root.path());
        cfg.git = git_bin.clone();
        cfg.push_attempts = 1;
        cfg.node(remote(&central))
    };
    let node = restart();
    let primary = root.path().join("primary");
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        node.start(attempt, primary.clone(), grant).await.unwrap();
        let hydrated = node
            .prepare_workspace_sources(
                LfsPreparation {
                    attempt,
                    project_id: Uuid::from_u128(77),
                    primary: primary.clone(),
                    source: primary_source,
                    remaining: Duration::from_secs(60),
                    required: true,
                },
                |_| Ok(()),
            )
            .await
            .unwrap()
            .unwrap();
        drop(hydrated);
        for project in &plan.workspaces {
            std::fs::write(
                checkout_path(&primary, project.project_id).join("design/brand logo.bin"),
                &v2,
            )
            .unwrap();
        }
        // Failure before stage acceptance still leaves a recoverable frozen head.
        peer.lock()
            .unwrap()
            .forbid_write_for_repo
            .insert(Uuid::from_u128(9060));
        assert!(
            node.finish_siblings_with_checkpoint(attempt, &primary, None, Some(operation))
                .await
                .is_err()
        );
        let first = checkout_path(&primary, Uuid::from_u128(9060));
        let frozen = git(&first, &["rev-parse", "HEAD"]);
        assert!(peer.lock().unwrap().bundles.is_empty());
        peer.lock()
            .unwrap()
            .forbid_write_for_repo
            .remove(&Uuid::from_u128(9060));
        peer.lock().unwrap().drop_stage_once = true;
        drop(node);
        let node = restart();
        assert!(
            node.finish_siblings_with_checkpoint(attempt, &primary, None, Some(operation))
                .await
                .is_err()
        );
        assert_eq!(peer.lock().unwrap().bundles.len(), 1);
        // Replaying after stage, then after ambiguous object acceptance, sends bytes once.
        std::fs::write(first.join("late.txt"), "preserve late edit").unwrap();
        peer.lock().unwrap().drop_after_chunks = Some(1);
        drop(node);
        let node = restart();
        assert!(
            node.finish_siblings_with_checkpoint(attempt, &primary, None, Some(operation))
                .await
                .is_err()
        );
        peer.lock().unwrap().drop_complete_once = true;
        drop(node);
        let node = restart();
        assert!(
            node.finish_siblings_with_checkpoint(attempt, &primary, None, Some(operation))
                .await
                .is_err()
        );
        // Lost push response is reconciled by the protected task-ref check on restart.
        central.drop_push.store(true, Ordering::SeqCst);
        drop(node);
        let node = restart();
        assert!(
            node.finish_siblings_with_checkpoint(attempt, &primary, None, Some(operation))
                .await
                .is_err()
        );
        assert_eq!(
            central.head("refs/heads/aq/sibling-a"),
            Some(frozen.clone())
        );
        drop(node);
        let node = restart();
        node.finish_siblings_with_checkpoint(attempt, &primary, None, Some(operation))
            .await
            .unwrap();
        node.finish_siblings_with_checkpoint(attempt, &primary, None, Some(operation))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(first.join("late.txt")).unwrap(),
            b"preserve late edit"
        );
        assert!(
            node.finish_siblings_with_checkpoint(
                attempt,
                &primary,
                None,
                Some(Uuid::from_u128(9999))
            )
            .await
            .is_err()
        );
        let g = peer.lock().unwrap();
        assert_eq!(g.bundles.len(), 2);
        assert_eq!(g.receipts.len(), 2);
        let ids = g
            .bundles
            .values()
            .map(|(_, _, r)| {
                assert_eq!(r.checkpoint_operation, operation);
                r.transfer_id()
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(ids.len(), 2);
        assert_eq!(g.uploaded_bytes[&sha256_hex(&v2)], v2.len() as u64);
        assert!(!g.observed_writes.contains(&Uuid::from_u128(9062)));
        assert_eq!(g.results.len(), 2);
        for result in &g.results {
            assert_eq!(
                result["checkpoint_operation_id"],
                serde_json::json!(operation)
            );
            assert_eq!(result["workspaces"].as_array().unwrap().len(), 2);
        }
        assert_eq!(g.results[0], g.results[1]);
    });
}
