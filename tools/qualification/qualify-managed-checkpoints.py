#!/usr/bin/env python3
"""Host qualification of the candidate's retained-source Docker-local runner."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import signal
import socket
import stat
import subprocess
import sys
import time
import tomllib
from urllib.parse import urlsplit
import uuid

from managed_checkpoint_agent import EXECUTABLE, GREEN_MESSAGE, RED_MESSAGE, RETRY_MESSAGE, ROUTE, TEST

BRANCH = "refs/heads/main"
FETCHED = "refs/qualification/published"
PROFILE = "claude-docker-local-result-local-v1"
PUBLICATION_PATHS = ("managed", "worktree")
GIT_ENV = {
    "PATH": os.environ.get("PATH", os.defpath), "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_NOSYSTEM": "1",
    "GIT_TERMINAL_PROMPT": "0", "GIT_ALLOW_PROTOCOL": "file",
}


class QualificationError(RuntimeError):
    pass


def require(condition, message):
    if not condition:
        raise QualificationError(message)


def write_json(path, value):
    with path.open("x") as stream:
        json.dump(value, stream, sort_keys=True)
        stream.write("\n")


def read_json(path):
    return json.loads(path.read_text())


def private(path, directory=False):
    info = path.lstat()
    expected = stat.S_ISDIR if directory else stat.S_ISREG
    require(expected(info.st_mode) and info.st_uid == os.geteuid()
            and not info.st_mode & 0o077, f"{path.name} must be private and owned by this user")
    return path


def within(root, path):
    path = Path(path)
    require(path.is_absolute() and path == path.resolve() and path.is_relative_to(root)
            and path != root, "fixture path is outside the canonical qualification root")
    return path


def unix_socket(root, path):
    path = within(root, path)
    info = path.stat()
    require(stat.S_ISSOCK(info.st_mode) and info.st_uid == os.geteuid(),
            "expected an owned fixture Unix socket")
    return path


def git_command(cwd, *args):
    cmd = ["git", "-c", "core.hooksPath=/dev/null", *args]
    result = subprocess.run(
        cmd, cwd=cwd, env=GIT_ENV,
        stdin=subprocess.DEVNULL, capture_output=True, timeout=30,
    )
    require(result.returncode == 0, f"Git {args[0]} exited {result.returncode}")
    record = {
        "command": cmd,
        "exit_code": result.returncode,
        "stdout": result.stdout.decode(errors="replace").strip(),
        "stderr": result.stderr.decode(errors="replace").strip(),
    }
    return result.stdout, record


def git(cwd, *args):
    return git_command(cwd, *args)[0]


def git_exists(cwd, rev):
    result = subprocess.run(
        ["git", "-c", "core.hooksPath=/dev/null", "cat-file", "-e", rev],
        cwd=cwd, env=GIT_ENV, stdin=subprocess.DEVNULL, capture_output=True, timeout=30,
    )
    return result.returncode == 0


def oid(value):
    if isinstance(value, dict) and value.get("algorithm") == "sha1":
        value = value["hex"]
    require(isinstance(value, str) and re.fullmatch(r"[0-9a-f]{40}", value), "expected SHA-1 object ID")
    return value


def identifier(value):
    result = uuid.UUID(value)
    require(result.int != 0 and str(result) == value, "expected canonical non-nil UUID")
    return value


def object_id(commit):
    return {"algorithm": "sha1", "hex": commit}


def bare(root):
    return within(root, root / "remote.git")


def extract_worker_revision(version_text):
    match = re.search(r"\+([0-9a-f]{7,40})\b", version_text or "")
    return match.group(1) if match else None


def collect_binary_metadata(worker, aq_git, *, explicit_revision=None, repo_root=None):
    digests = {}
    versions = {}
    for name, executable in (("worker", worker), ("aq_git", aq_git)):
        require(executable.is_file() and os.access(executable, os.X_OK), f"{name} must be executable")
        with executable.open("rb") as stream:
            digests[name] = hashlib.file_digest(stream, "sha256").hexdigest()
        out = subprocess.run([str(executable), "--version"], stdin=subprocess.DEVNULL,
                             capture_output=True, text=True, timeout=15)
        require(out.returncode == 0, f"{name} --version failed")
        versions[name] = out.stdout.strip()
    version_rev = extract_worker_revision(versions["worker"])
    if explicit_revision is not None:
        require(re.fullmatch(r"[0-9a-f]{7,40}", explicit_revision) is not None,
                "expected 7-40 hex chars for --worker-revision")
        if version_rev is not None:
            require(version_rev.startswith(explicit_revision) or explicit_revision.startswith(version_rev),
                    "candidate --worker-revision disagrees with worker --version")
        revision = version_rev if (version_rev and len(version_rev) > len(explicit_revision)) else explicit_revision
    elif version_rev is not None:
        revision = version_rev
    elif repo_root is not None and (repo_root / ".git").exists():
        head = subprocess.run(["git", "rev-parse", "HEAD"], cwd=repo_root, env=GIT_ENV,
                              stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=15)
        revision = head.stdout.strip() if head.returncode == 0 else None
    else:
        revision = None
    return {
        "worker_sha256": digests["worker"],
        "aq_git_sha256": digests["aq_git"],
        "worker": {"path": str(worker), "sha256": digests["worker"],
                   "version": versions["worker"], "revision": revision},
        "aq_git": {"path": str(aq_git), "sha256": digests["aq_git"], "version": versions["aq_git"]},
    }


def collect_host_prerequisites(args, native, env, docker, publication_path):
    git_bin = args.git.resolve(strict=True)
    git_ver = subprocess.run([str(git_bin), "--version"], env=env, stdin=subprocess.DEVNULL,
                             capture_output=True, text=True, timeout=15)
    require(git_ver.returncode == 0, "git --version failed")
    docker_ver = subprocess.run(docker + ["version", "--format", "{{.Server.Version}}"], env=env,
                                stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=15)
    require(docker_ver.returncode == 0, "sandbox daemon version check failed")
    host = native["executor"]["settings"]["host"]
    template = host["template"]
    image = subprocess.run(docker + ["image", "inspect", "--format", "{{.Id}}", template], env=env,
                           stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=15)
    require(image.returncode == 0 and image.stdout.strip(), "admitted sandbox template image absent from daemon")
    return {
        "os": platform.platform(),
        "python_version": platform.python_version(),
        "git_path": str(git_bin),
        "git_version": git_ver.stdout.strip(),
        "sandbox_socket": str(args.sandbox_socket.resolve(strict=True)),
        "docker_server_version": docker_ver.stdout.strip(),
        "empty_sandbox_daemon": True,
        "template": template,
        "template_image_id": image.stdout.strip(),
        "helper_path": str(host["helper"]["path"]) if isinstance(host.get("helper"), dict) else None,
        "tmux_path": str(host["tmux"]["path"]) if isinstance(host.get("tmux"), dict) else None,
        "publication_path": publication_path,
    }


def prepare(root):
    require(not any(root.iterdir()), "prepare requires an empty, private directory")
    repository_id = str(uuid.uuid4())
    checkout = root / "seed"
    remote = bare(root)
    git(root, "init", "--quiet", "--object-format=sha1", "--bare", "--initial-branch=main", str(remote))
    git(root, "init", "--quiet", "--object-format=sha1", "--initial-branch=main", str(checkout))
    agent = checkout / EXECUTABLE
    agent.write_bytes(Path(__file__).with_name("managed_checkpoint_agent.py").read_bytes())
    agent.chmod(0o700)
    (checkout / "value.txt").write_text("red\n")
    (checkout / "qualification-id").write_text(repository_id + "\n")
    git(checkout, "add", "--", EXECUTABLE, "value.txt", "qualification-id")
    git(checkout, "-c", "user.name=AQ Qualification", "-c", "user.email=qualification@invalid",
        "commit", "--quiet", "-m", "Qualification base")
    base = oid(git(checkout, "rev-parse", "HEAD").decode().strip())
    git(checkout, "push", "--quiet", remote.as_uri(), f"HEAD:{BRANCH}")
    identity = f"managed-checkpoints-{repository_id}"
    state = {"repository_id": repository_id, "logical_identity": identity,
             "binding_generation": 1, "base": object_id(base), "branch": BRANCH}
    write_json(root / "fixture.json", state)
    return {**state, "remote": str(remote)}


def git_request(path, fixture, operation, params, *, mutate=False, generation=1):
    # The same public newline-framed aq-git interface used by the E0 qualification.
    request_id = str(uuid.uuid4())
    request = {"protocol_version": 1, "request_id": request_id, "operation": operation,
               "repository_id": fixture["repository_id"], "params": params,
               "expected_binding_generation": generation, "deadline_ms": 10000}
    if mutate:
        request["operation_id"] = request_id
    with socket.socket(socket.AF_UNIX) as client:
        client.settimeout(15)
        client.connect(str(path))
        client.sendall(json.dumps(request).encode() + b"\n")
        with client.makefile("rb") as stream:
            frame = stream.readline(65537)
    require(len(frame) <= 65536 and frame.endswith(b"\n"), "invalid aq-git frame")
    reply = json.loads(frame)
    require(reply.get("request_id") == request_id and reply.get("ok") is True,
            f"aq-git refused {operation}")
    return reply["result"]


def seed_central(root, fixture, path):
    require(not (root / "central-base.json").exists(), "central base already seeded")
    path = unix_socket(root, path)
    binding = {"identity": fixture["logical_identity"], "mode": "central",
               "object_format": "sha1", "remote_url": str(bare(root)), "allow_file_transport": True,
               "allowed_refs": [BRANCH], "allowed_targets": [BRANCH]}
    git_request(path, fixture, "repo.register", {"binding": binding}, mutate=True, generation=0)
    synced = git_request(path, fixture, "repo.sync", {"refs": [BRANCH]}, mutate=True)
    base = fixture["base"]
    require(synced["refs"][BRANCH] == oid(base), "central base differs from the seeded ref")
    workspace = git_request(path, fixture, "workspace.create", {"base": base}, mutate=True)
    checkpoint = git_request(path, fixture, "workspace.checkpoint", {
        "workspace_id": workspace["workspace_id"], "expected_generation": workspace["generation"],
        "expected_head": base, "quiescent": True, "mode": "head",
    }, mutate=True)
    handle = identifier(checkpoint["retention_handle"])
    git_request(path, fixture, "workspace.retire", {
        "workspace_id": workspace["workspace_id"], "expected_generation": checkpoint["workspace_generation"],
        "expected_head": base, "quiescent": True,
    }, mutate=True)
    retained = git_request(path, fixture, "retention.inspect", {"handle_id": handle})
    require(retained["state"] == "active" and any(ref["oid"] == oid(base) for ref in retained["refs"]),
            "central base retention missing")
    result = {**fixture, "base_retention_handle": handle}
    write_json(root / "central-base.json", result)
    return result


def read_recording(journal, fixture, node_id, *, publication_path="managed"):
    require(publication_path in PUBLICATION_PATHS, "unsupported publication path")
    state = read_json(journal)["state"]
    require(state["identity"]["node_id"] == node_id and len(state["attempts"]) == 1,
            "expected exactly one attempt owned by the disposable node")
    attempt_id, attempt = next(iter(state["attempts"].items()))
    identifier(attempt_id)
    history = attempt["result"]
    require(history and history["intake_closed"] and not history.get("failure")
            and not history.get("salvaged"), "ordinary result intake did not finish")
    require(history.get("claim"), "ordinary result claim missing")
    conclusion = json.loads(bytes(history["claim"]["bytes"]))["conclusion"]
    marker = re.search(
        rf"\bQualification {re.escape(fixture['repository_id'])} "
        r"red=(2[0-9]{2})/([0-9a-f]{40})/1 green=(2[0-9]{2})/([0-9a-f]{40})/0 "
        r"retry=(2[0-9]{2})/([0-9a-f]{40}) guard=([0-9]{3})\b",
        conclusion,
    )
    require(marker is not None, "recorded claim lacks complete sandbox channel responses")
    red_status, red, green_status, green, retry_status, retry_commit, guard_status = marker.groups()
    require(red != green, "the two channel calls did not record different commits")
    require(retry_commit == green, "unchanged retry did not preserve the green commit ID")
    require(int(guard_status) == 403, "content guard check was not refused with 403")

    stopped = history["stop"]
    receipt = history["receipt"]
    require(stopped and receipt and history["report"], "ordinary stop or report receipt missing")
    report = history["report"]["request"]
    require(stopped["outcome"] == report["outcome"] == "success"
            and receipt["stopped_receipt"] == stopped["stopped_receipt"]
            and report["binding"]["attempt_id"] == attempt_id
            and receipt["report_id"] == report["report_id"]
            and receipt["disposition"] == "recorded", "no successful ordinary stopped report receipt")

    source = history["source"]
    result = {
        "publication_path": publication_path,
        "attempt_id": attempt_id,
        "report_id": identifier(report["report_id"]),
        "checkpoint_requests": [
            {"method": "POST", "path": ROUTE, "message": RED_MESSAGE,
             "http_status": int(red_status), "commit": red, "sandbox_test_exit": 1},
            {"method": "POST", "path": ROUTE, "message": GREEN_MESSAGE,
             "http_status": int(green_status), "commit": green, "sandbox_test_exit": 0},
        ],
        "unchanged_retry": {
            "method": "POST", "path": ROUTE, "message": RETRY_MESSAGE,
            "http_status": int(retry_status), "commit": retry_commit, "preserved_commit": True,
        },
        "content_guard": {
            "method": "POST", "path": ROUTE, "http_status": int(guard_status), "refused": True,
        },
    }
    if publication_path == "worktree":
        pushed = source.get("pushed")
        require(isinstance(pushed, dict) and isinstance(pushed.get("Pushed"), dict),
                "worktree attempt did not push result ref")
        pushed_info = pushed["Pushed"]
        task_ref = pushed_info.get("task_ref")
        pushed_commit = oid(pushed_info.get("commit"))
        require(isinstance(task_ref, str) and task_ref.startswith("refs/heads/aq/"),
                "unexpected worktree pushed task ref")
        require(oid(source.get("head")) == pushed_commit,
                "worktree source head differs from pushed commit")
        require(not any(source.get(k) for k in ("checkpoint", "export", "transfer", "receipt"))
                and report["source_receipt_ids"] == [],
                "worktree result unexpectedly recorded managed checkpoint artifacts")
        result["worktree_push"] = {"task_ref": task_ref, "commit": pushed_commit}
        result["stopped_capture"] = {"commit": pushed_commit}
        return result

    require(not source.get("pushed"), "attempt selected direct push instead of managed source")
    checkpoint, exported, transfer, imported = (source[k] for k in ("checkpoint", "export", "transfer", "receipt"))
    require(checkpoint and exported and transfer and imported, "stopped capture, export or central import missing")
    stopped_commit = oid(checkpoint["source"])
    capture_op = source["operations"]["checkpoint"]
    export_op = source["operations"]["export"]
    require(capture_op["request"]["operation"] == "workspace.checkpoint"
            and capture_op["request"]["params"]["quiescent"] is True
            and capture_op["result"] == checkpoint
            and export_op["request"]["operation"] == "artifact.export"
            and export_op["result"]["artifact_handle"] == exported["artifact"],
            "ordinary stopped capture or export operation missing")
    manifest = exported["manifest"]
    binding = transfer["source"]
    require(binding == {k: fixture[k] for k in ("repository_id", "binding_generation", "logical_identity", "base")}
            and transfer["artifact_id"] == imported["retention_handle"] == exported["artifact"]
            and transfer["transfer_id"] == imported["transfer_id"]
            and transfer["manifest_digest"] == exported["manifest_digest"]
            and transfer["checkpoint"] == manifest["source"] == imported["source"] == checkpoint["source"]
            and imported["repository_id"] == fixture["repository_id"]
            and imported["binding_generation"] == fixture["binding_generation"]
            and transfer["role"] == "checkpoint"
            and transfer["bundle_bytes"] == manifest["bundle_size"] > 0
            and report["source_receipt_ids"] == [imported["receipt_id"]],
            "checkpoint export, central import and recorded report do not agree")
    result.update({
        "stopped_capture": {"commit": stopped_commit, "operation_id": identifier(capture_op["operation_id"])},
        "export": {"artifact_id": identifier(exported["artifact"]), "bundle_bytes": transfer["bundle_bytes"],
                   "operation_id": identifier(export_op["operation_id"])},
        "central_import": {"receipt_id": identifier(imported["receipt_id"]),
                           "retention_handle": identifier(imported["retention_handle"]),
                           "transfer_id": identifier(imported["transfer_id"]),
                           "manifest_digest": imported["manifest_digest"]},
    })
    return result


def refs(root):
    rows = git(root, "ls-remote", "--refs", bare(root).as_uri()).decode().splitlines()
    return {ref: oid(commit) for commit, ref in (row.split("\t") for row in rows)}


def verify_publication(root, fixture, evidence, *, branch=BRANCH):
    verify = root / "verify"
    git(root, "init", "--quiet", "--object-format=sha1", str(verify))
    _, fetch_cmd = git_command(verify, "fetch", "--no-tags", bare(root).as_uri(), f"{branch}:{FETCHED}")
    tip = oid(git(verify, "rev-parse", FETCHED).decode().strip())
    base = oid(fixture["base"])
    red, green = (request["commit"] for request in evidence["checkpoint_requests"])
    captured = evidence["stopped_capture"]["commit"]
    ancestry_checks = []
    for ancestor in (red, green, captured):
        _, check = git_command(verify, "merge-base", "--is-ancestor", ancestor, tip)
        ancestry_checks.append(check)
    for commit, parent in ((red, base), (green, red), (captured, green)):
        require(git(verify, "show", "-s", "--format=%P", commit).decode().strip() == parent,
                "fetched branch lost the exact red/green/capture parent chain")
    count = int(git(verify, "rev-list", "--count", f"{base}..{captured}").decode().strip())
    require(count == 3, "unchanged retry or guard check introduced unexpected commits")
    _, log_cmd = git_command(verify, "rev-list", "--reverse", "--format=%H %P %s", f"{base}..{tip}")
    for checkpoint in evidence["checkpoint_requests"]:
        commit = checkpoint["commit"]
        message = git(verify, "show", "-s", "--format=%B", commit).decode().strip()
        require(message == checkpoint["message"], "fetched commit message differs from the channel request")
        require(git(verify, "show", f"{commit}:check.sh") == TEST, "fetched test bytes differ")
        require(not git_exists(verify, f"{commit}:capture.txt"),
                "post-recording capture file appeared before stop")
    require(git(verify, "show", f"{captured}:capture.txt") == (fixture["repository_id"] + "\n").encode()
            and git(verify, "show", f"{tip}:capture.txt") == (fixture["repository_id"] + "\n").encode(),
            "post-recording edit missing from stopped capture or publication")
    outcomes = []
    for role, commit, expected in (("red", red, 1), ("green", green, 0), ("tip", tip, 0)):
        git(verify, "checkout", "--quiet", "--detach", commit)
        cmd = ["/bin/sh", "check.sh"]
        result = subprocess.run(cmd, cwd=verify, env=GIT_ENV,
                                stdin=subprocess.DEVNULL, capture_output=True)
        require(result.returncode == expected, "independent test returned the wrong exit status")
        outcomes.append({
            "role": role,
            "commit": commit,
            "command": cmd,
            "exit_code": result.returncode,
            "stdout": result.stdout.decode(errors="replace"),
            "stderr": result.stderr.decode(errors="replace"),
        })
    return {
        "publication_path": evidence.get("publication_path", "managed"),
        "branch": branch,
        "tip": tip,
        "base": base,
        "red": red,
        "green": green,
        "captured": captured,
        "fetch": fetch_cmd,
        "ancestry": {"checks": ancestry_checks, "log": log_cmd},
        "tests": outcomes,
    }


def run_configuration(root, args):
    worker = tomllib.loads(private(within(root, args.worker_config)).read_text())
    origin = urlsplit(worker["server_url"])
    require(origin.scheme == "http" and origin.hostname == "127.0.0.1" and origin.port
            and not (origin.username or origin.password or origin.query or origin.fragment)
            and origin.path in ("", "/") and not (worker.get("cf_client_id") or worker.get("cf_client_secret")),
            "node must be enrolled only on the disposable numeric loopback server")
    node = identifier(worker["node_id"])
    native = read_json(private(within(root, args.native_config)))
    executor = native["executor"]
    require(executor["kind"] == PROFILE, "expected the Docker-local executor profile")
    publication_path = getattr(args, "publication_path", "managed")
    if publication_path == "managed":
        require(not native.get("node_git"),
                "expected the managed Docker-local executor with the retained-bundle source path")
    else:
        require(isinstance(native.get("node_git"), dict),
                "expected node_git configuration for worktree publication")
    settings = executor["settings"]
    host = settings["host"]
    docker = host["docker_local"]
    require(not (docker.get("mount_aliases") or docker.get("workspace_bind_paths") or host.get("build_cache")),
            "fixture native configuration must have no extra host mounts")
    for scope, keys in ((native, ("adapter_manifest", "inventory_definition")),
                        (executor, ("composite_definition",))):
        for key in keys:
            private(within(root, scope[key]))
    daemon = unix_socket(root, args.sandbox_socket)
    for main in (Path("/var/run/docker.sock"), Path("/run/docker.sock")):
        require(not main.exists() or not daemon.samefile(main), "refusing the main Docker daemon")
    host.update(root=str(root / "host"), claude_executable=f"/aq/work/{EXECUTABLE}", agent_channel="required")
    docker.update(socket=str(daemon), channel_root=None, transcript=None)
    native.update(state_dir=str(root / "node"), git_root=str(root / "git"), git_socket=str(root / "g.sock"))
    if publication_path == "worktree":
        native["node_git"].update(
            repositories=str(root / "node-git"),
            git=str(args.git.resolve(strict=True)),
        )
    return node, native


def stop(child):
    try:
        if child.poll() is None:
            child.terminate()
            child.wait(timeout=15)
    except subprocess.TimeoutExpired:
        pass
    finally:
        # aq-git's engine can outlive its guard and hold the private socket.
        try:
            os.killpg(child.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        child.wait()


def timed_poll(deadline, message):
    require(time.monotonic() < deadline, message)
    time.sleep(0.2)


def daemon_residual(docker, env):
    residual = {}
    for key, listing in (("sandbox_containers_remaining", ["ps", "-aq"]),
                         ("sandbox_volumes_remaining", ["volume", "ls", "-q"])):
        listed = subprocess.run(docker + listing, env=env, capture_output=True, text=True, timeout=15)
        if listed.returncode == 0:
            items = [line.strip() for line in listed.stdout.splitlines() if line.strip()]
            residual[key] = len(items)
    return residual


def qualify(root, fixture, args, evidence):
    evidence["stage"] = "preflight"
    evidence["publication_path"] = args.publication_path
    require(refs(root).get(args.branch) == oid(fixture["base"]),
            "disposable remote branch no longer contains only the seed")
    node, native = run_configuration(root, args)
    evidence["node_id"] = node
    env = {"PATH": GIT_ENV["PATH"], "TERM": "xterm-256color", "GIT_CONFIG_GLOBAL": "/dev/null",
           "GIT_CONFIG_NOSYSTEM": "1", "XDG_CONFIG_HOME": str(root / "xdg-config"),
           "XDG_STATE_HOME": str(root / "xdg-state"), "DOCKER_CONFIG": str(root / "docker-cli")}
    docker = ["docker", "--host", f"unix://{native['executor']['settings']['host']['docker_local']['socket']}"]
    for listing in (["ps", "-aq"], ["volume", "ls", "-q"]):
        listed = subprocess.run(docker + listing, env=env, capture_output=True, timeout=15)
        require(listed.returncode == 0 and not listed.stdout.strip(),
                "expected a dedicated sandbox daemon without containers or volumes")
    worker = args.worker.resolve(strict=True)
    aq_git = args.aq_git.resolve(strict=True)
    repo_root = Path(__file__).resolve().parents[2]
    evidence.update(collect_binary_metadata(
        worker, aq_git, explicit_revision=args.worker_revision, repo_root=repo_root))
    evidence["host_prerequisites"] = collect_host_prerequisites(
        args, native, env, docker, args.publication_path)
    dirs = ["node", "git", "host"]
    if args.publication_path == "worktree":
        dirs.append("node-git")
    for directory in dirs:
        (root / directory).mkdir(mode=0o700)
    native_file = root / "run-native.json"
    write_json(native_file, native)
    command = [str(worker), "--config", str(args.worker_config)]
    cleanup = {
        "worker_stopped": False,
        "worker_aq_git_stopped": False,
        "private_root": str(root),
    }
    evidence["stage"] = "worker"
    try:
        with (root / "worker.log").open("xb") as worker_log, (root / "aq-git.log").open("xb") as git_log:
            preflight = subprocess.run(command + ["check-native", "--native-config", str(native_file)],
                                       env=env, cwd=root, stdin=subprocess.DEVNULL, stdout=worker_log,
                                       stderr=subprocess.STDOUT, timeout=60)
            require(preflight.returncode == 0, "candidate check-native failed (private worker.log)")
            with subprocess.Popen(
                [str(aq_git), "--state-dir", native["git_root"], "--git-executable", str(args.git.resolve(strict=True)),
                 "--listen", native["git_socket"], "serve"], env=env, cwd=root, start_new_session=True,
                stdin=subprocess.DEVNULL, stdout=git_log, stderr=subprocess.STDOUT,
            ) as git_child:
                try:
                    until = time.monotonic() + 15
                    while not Path(native["git_socket"]).exists():
                        require(git_child.poll() is None, "worker aq-git exited before listening")
                        timed_poll(until, "worker aq-git did not listen")
                    git_request(Path(native["git_socket"]), fixture, "repo.register", {
                        "binding": {"identity": fixture["logical_identity"], "mode": "worker",
                                    "binding_generation": fixture["binding_generation"], "object_format": "sha1"},
                    }, mutate=True, generation=0)
                    with subprocess.Popen(command + ["run-native", "--native-config", str(native_file)],
                                          env=env, cwd=root, start_new_session=True, stdin=subprocess.DEVNULL,
                                          stdout=worker_log, stderr=subprocess.STDOUT) as child:
                        try:
                            code = child.wait(timeout=args.attempt_seconds)
                            evidence["worker_exit_code"] = code
                            require(code == 0, "candidate run-native failed (private worker.log)")
                        finally:
                            stop(child)
                            cleanup["worker_stopped"] = True
                finally:
                    stop(git_child)
                    cleanup["worker_aq_git_stopped"] = True
        evidence["stage"] = "recording"
        evidence.update(read_recording(
            root / "node/journal/journal.json", fixture, node, publication_path=args.publication_path))
        reconcile = subprocess.run(
            command + ["reconcile-native", "--native-config", str(native_file),
                       "--attempt-id", evidence["attempt_id"]],
            env=env, cwd=root, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=60,
        )
        require(reconcile.returncode == 0, "idempotent reconcile-native replay failed")
        evidence["reconcile_replay"] = {
            "exit_code": reconcile.returncode,
            "stdout": reconcile.stdout.strip(),
        }
        evidence["stage"] = "publication"
        deadline = time.monotonic() + args.publication_seconds
        while refs(root).get(args.branch) in (None, oid(fixture["base"])):
            timed_poll(deadline, "server did not advance the publication ref")
        evidence["publication"] = verify_publication(root, fixture, evidence, branch=args.branch)
        evidence["stage"] = "complete"
    finally:
        cleanup.update(daemon_residual(docker, env))
        evidence["cleanup"] = cleanup


def seconds(value):
    number = int(value)
    if number <= 0:
        raise argparse.ArgumentTypeError("expected positive seconds")
    return number


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", required=True, type=Path, help="private directory for one disposable qualification")
    commands = parser.add_subparsers(dest="mode", required=True)
    commands.add_parser("prepare", help="create the seed and disposable bare remote in an empty root")
    central = commands.add_parser("seed-central", help="bind and retain the base in the disposable central aq-git")
    central.add_argument("--git-socket", required=True, type=Path)
    run = commands.add_parser("run", help="launch the candidate and verify the server's published Git branch")
    for flag in ("worker", "aq-git", "worker-config", "native-config", "sandbox-socket"):
        run.add_argument(f"--{flag}", required=True, type=Path)
    run.add_argument("--git", default=Path(shutil.which("git") or "/usr/bin/git"), type=Path,
                     help="Git executable for worker aq-git (defaults to git on PATH)")
    run.add_argument("--publication-path", choices=PUBLICATION_PATHS, default="managed",
                     help="publication path under test: managed checkpoint/export/import or worktree push")
    run.add_argument("--branch", default=BRANCH, help="published branch ref on the disposable bare remote")
    run.add_argument("--worker-revision", default=None,
                     help="named Git revision the candidate worker was built from")
    run.add_argument("--attempt-seconds", type=seconds, default=300)
    run.add_argument("--publication-seconds", type=seconds, default=180)
    args = parser.parse_args()
    os.umask(0o077)
    scopes = {"prepare": "local_prepare", "seed-central": "central_seed", "run": "live_host"}
    evidence = {
        "schema_version": 1,
        "mode": args.mode,
        "execution_scope": scopes[args.mode],
        "status": "failed",
    }
    try:
        root = private(args.root.resolve(strict=True), directory=True)
        if args.mode == "prepare":
            evidence.update(prepare(root))
        else:
            fixture = read_json(root / "fixture.json")
            evidence["repository_id"] = identifier(fixture["repository_id"])
            if args.mode == "seed-central":
                evidence.update(seed_central(root, fixture, args.git_socket))
            else:
                require((root / "central-base.json").is_file(), "seed the disposable central repository first")
                qualify(root, fixture, args, evidence)
        evidence["status"] = "passed"
    except QualificationError as error:
        evidence["error"] = str(error)
    except subprocess.TimeoutExpired:
        evidence["error"] = "fixture operation exceeded its deadline"
    except KeyboardInterrupt:
        evidence["error"] = "interrupted"
    except (OSError, KeyError, IndexError, ValueError, TypeError, AttributeError) as error:
        # The inputs include private worker and server state. Never dump arbitrary exception payloads.
        evidence["error"] = f"invalid or unavailable fixture input ({type(error).__name__})"
    print(json.dumps(evidence, sort_keys=True), flush=True)
    return 0 if evidence["status"] == "passed" else 1


if __name__ == "__main__":
    sys.exit(main())
