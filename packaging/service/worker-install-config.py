#!/usr/bin/env python3
"""Configure worker installations and run their service-owner control receivers."""
import hashlib
import fcntl
import shutil
import tarfile
import http.client
import socket
import uuid
import os
import re
import subprocess
import urllib.error
import urllib.request
import json
from pathlib import Path
import sys
import tempfile
import tomllib
from urllib.parse import urlsplit

HOST_BUNDLE_SHA256 = "@AQ_HOST_BUNDLE_SHA256@"

NETWORK_TOOLS_SHA256 = "bc4e3950d651996e0aa9579577b96b3d76e1b51431a4fe109a3ebba21d60720b"
DIAGNOSTICS_ENDPOINT = "/v1/worker/diagnostics"
RECEIVER_VERSION = "2"
HELD_SLOT_DIAGNOSIS = "held_slot_diagnosis_v1"
RECEIPT_RECOVERY = "receipt_recovery_v1"
RECOVERY_ACK = "receipt_recovery_ack_v1"
CACHED_RECOVERY = "receipt_recovery_cached_v1"
RECEIPT_INVENTORY_CONTRACT = "receipt-inventory-v2"
SLOT_RELEASE = "slot_release_v1"
LOCAL_RECEIVER_KINDS = (HELD_SLOT_DIAGNOSIS, SLOT_RELEASE)
HOSTED_RECEIVER_KINDS = (HELD_SLOT_DIAGNOSIS, SLOT_RELEASE, "sandbox_startup_v1", "receiver_update_v1", "service_restart_v1")
MAX_NODE_SLOTS = 1024
MAX_U64 = (1 << 64) - 1
TEMPLATE_ALLOWLIST = "template-allowlist.json"
TEMPLATE_HARNESSES = {
    "opencode": ("aq.opencode-result-local-adapter", "/opt/aq/bin/opencode"),
    "antigravity": ("aq.antigravity-docker-result-local-adapter", "/opt/aq/harnesses/antigravity/agy"),
}


def atomic_text(path, contents, *, durable=False):
    staging = None
    try:
        with tempfile.NamedTemporaryFile("w", dir=path.parent, delete=False) as stream:
            staging = Path(stream.name)
            stream.write(contents)
            if durable:
                stream.flush()
                os.fsync(stream.fileno())
        staging.replace(path)
        if durable:
            directory = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
            try:
                os.fsync(directory)
            finally:
                os.close(directory)
    finally:
        if staging is not None:
            staging.unlink(missing_ok=True)


def node_count(config):
    """The old service key `slots` counts enrolled nodes, never agents within a node."""
    return config.get("nodes", config.get("slots"))


def read_toml(path):
    with path.open("rb") as stream:
        return tomllib.load(stream)


def is_package_update(config, origin, digest):
    # A profile installed from this server's installer may take a newer bundle
    # from the same server: that is an update. Its runtime binaries and native
    # template are then replaced; its enrollments, node count and identities are kept.
    marker = config / "hosted-install.json"
    update = False
    if marker.exists():
        recorded = json.loads(marker.read_text())
        if recorded.get("origin") != origin:
            raise ValueError("This profile was installed from another server. Use a different --profile.")
        update = recorded.get("bundle_sha256") != digest
    return update


def profile_state_root(config):
    """The profile's state root: service.toml's state_root, else the XDG default. None when it
    is not a plain absolute directory below the root."""
    enrolled = config / "service.toml"
    configured = read_toml(enrolled).get("state_root") if enrolled.is_file() else None
    default = Path(os.environ.get("XDG_STATE_HOME") or Path.home() / ".local/state")
    state = Path(configured) if configured is not None else default / "agent-q/service" / config.name
    if not state.is_absolute() or state == Path("/") or ".." in state.parts:
        return None
    return state


def workspace_bind_paths(config):
    """The host worker and its managed sandbox daemon use the same private state directory."""
    state = profile_state_root(config)
    if state is None:
        return None
    return {"worker_root": str(state), "daemon_root": str(state)}


def artifact_ref(value):
    return (isinstance(value, dict) and set(value) == {"id", "version", "digest"}
            and all(isinstance(value[key], str) and value[key] for key in value)
            and re.fullmatch(r"[a-f0-9]{64}", value["digest"]))


def bundle_recipe(recipe):
    return recipe and recipe["version"] == "2" and "harness_bundle" in json.loads(recipe["body"])


def template_executor_pins(config, native, definitions, harness, selection):
    adapter_id, executable = TEMPLATE_HARNESSES[harness]
    adapter = selection.get("adapter")
    if not artifact_ref(adapter) or adapter["id"] != adapter_id:
        raise ValueError(f"Supply the pinned result adapter reference for {harness}.")
    path = config / f"{harness}-{adapter['digest']}.json"
    if not owned_file(path) or path.stat().st_mode & 0o7777 != 0o600 or path.stat().st_size > 16384:
        raise ValueError(f"The {harness} Definition must be an owner-only 0600 file of at most 16 KiB at {path}.")
    raw = path.read_bytes()
    definition = json.loads(raw)
    recipe = definitions.get(harness + "_recipe")
    candidates = [recipe]
    if harness == "antigravity" and "antigravity_native_recipe" in definitions:
        native_recipe = definitions["antigravity_native_recipe"]
        if json.loads(native_recipe["body"])["cli_version"] == json.loads(recipe["body"])["cli_version"]:
            candidates.append(native_recipe)
    recipes = [{key: item[key] for key in ("id", "version", "digest")} for item in candidates if item]
    if bundle_recipe(recipe):
        # Catalog recipe v2 adds one field to the canonical v1 image recipe.
        body = json.loads(recipe["body"])
        del body["harness_bundle"]
        image_recipe = json.dumps(body, ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode()
        recipes.append({"id": recipe["id"], "version": "1", "digest": hashlib.sha256(image_recipe).hexdigest()})
    environment = definition.get("environment")
    profile = f"{harness}-docker-local-result-local-v1"
    canonical = json.dumps(definition, ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode()
    if (definition.get("recipe") not in recipes
            or definition.get("profile") != profile or definition.get("runtime") != native["runtime"]["runtime"]
            or definition.get("contract") != definitions["contract"]
            or not artifact_ref(environment)
            or raw != canonical or hashlib.sha256(raw).hexdigest() != adapter["digest"]):
        raise ValueError(f"The {harness} Definition does not match the shipping worker and selected adapter pins.")
    return {"adapter": adapter, "environment": environment, "composite_definition": str(path.resolve()),
            "executable": executable}


def configure_template_harnesses(package, config, native, entry):
    """Apply the same machine-local opt-in during install and receiver update."""
    # Bundle-only allowlists do not participate in the legacy template opt-in.
    allowlist_path = package / TEMPLATE_ALLOWLIST
    if allowlist_path.is_file():
        entries = json.loads(allowlist_path.read_text())["entries"]
        if len(entries) == 1 and "harness_versions" not in entries[0]:
            return
    policy = config / "template-harnesses.json"
    if not policy.exists():
        return
    opt_in = json.loads(policy.read_text())
    selected = opt_in["harnesses"]
    if not isinstance(selected, dict) or selected.keys() - TEMPLATE_HARNESSES.keys():
        raise ValueError("Select only opencode and antigravity in template-harnesses.json.")
    if not selected:
        return
    path = package / TEMPLATE_ALLOWLIST
    if not path.is_file():
        raise ValueError("This bundle has no qualified template allowlist.")
    allowlist = json.loads(path.read_text())
    qualified, = allowlist["entries"]
    digest = qualified["image_digest"]
    settings = native["executor"]["settings"]
    if (allowlist.get("schema_version") != 1 or digest != opt_in.get("image_digest")
            or digest != entry["digest"] or digest != settings["host"]["template"]
            or not entry["image"].endswith("@" + digest)):
        raise ValueError("The selected harnesses must match the bundle's allowlisted launch image digest.")
    definitions = json.loads(subprocess.run([str(package / "aq-worker"), "ms1-definitions"],
                                          check=True, timeout=20, capture_output=True).stdout)
    for harness, selection in selected.items():
        version = json.loads(definitions[harness + "_recipe"]["body"])["cli_version"]
        if qualified["harness_versions"].get(harness) != version:
            raise ValueError(f"The allowlisted {harness} version must be {version}.")
        if not isinstance(selection, dict) or not artifact_ref(selection.get("qualification")):
            raise ValueError(f"Supply the scheduler's harness qualification reference for {harness}.")
    qualifications = {}
    for harness, selection in selected.items():
        settings[harness] = template_executor_pins(config, native, definitions, harness, selection)
        qualifications[harness] = selection["qualification"]
    native["template_allowlist"] = {
        "path": str(path.resolve()),
        "advertise": [{"environment": qualified["name"] + "@" + qualified["version"],
                       "estimated_cold_start_ms": 0, "estimated_cold_start_cost": {"currency": "USD", "micros": 0}}],
        **{harness: True for harness in selected},
    }
    native["template_harness_qualifications"] = qualifications


def prepared_template(package, config, origin, socket):
    template = json.loads((package / "native.json").read_text())
    host = template["executor"]["settings"]["host"]
    host["root"] = str(config / "host")
    docker = host["docker_local"]
    docker["socket"] = str(socket)
    docker.pop("workspace_bind_paths", None)
    if "node_git" in template and (mapping := workspace_bind_paths(config)):
        docker["workspace_bind_paths"] = mapping
    entry, = host["docker_local"]["templates"]
    repo = entry["image"].split("/", 1)[1]
    entry["image"] = urlsplit(origin).netloc + "/" + repo
    for key, name in [("helper", "aq-session-host"), ("tmux", "tmux")]:
        host[key]["path"] = str(package / name)
    template["adapter_manifest"] = str(package / "adapter.json")
    template["executor"]["composite_definition"] = str(package / "composite.json")
    template["inventory_definition"] = str(package / "inventory.json")
    # The worker validates these when it loads the template, before it replaces them with
    # each slot's own: the state directory must exist, be private to this user (0700) and
    # contain the git root. `configure` creates it.
    template.update(state_dir=str(config / "state"), git_root=str(config / "state/git"), git_socket=str(config / "git.sock"))
    # Only a node-git enrolled template has node_git; an unenrolled one keeps the bundle path.
    # One repository per project for the whole profile, shared by every slot.
    if "node_git" in template:
        template["node_git"]["repositories"] = str(config / "state/node-git")
        if (package / "git-runtime/bin/git").is_file():
            template["node_git"]["git"] = str(package / "git-runtime/bin/git")
    configure_template_harnesses(package, config, template, entry)
    return template, entry["image"]


def prepare_definitions(template, package):
    definitions = ["adapter.json", "composite.json", "inventory.json"]
    if codex := template["executor"]["settings"].get("codex"):
        codex["composite_definition"] = str(package / "codex-composite.json")
        definitions.append("codex-composite.json")
        if codex.get("runtime_bundle") is not None:
            codex["runtime_bundle"] = str(package / "codex-bundle")
    for name in definitions:
        (package / name).chmod(0o600)  # the worker reads its definitions only as private files


def without_template_opt_in(template):
    if "template_allowlist" in template:
        for harness in template.pop("template_harness_qualifications", {}):
            template["executor"]["settings"].pop(harness, None)
        del template["template_allowlist"]
    return template


def check_enrollment(config, origin, native, update):
    enrolled = config / "service.toml"
    if not enrolled.exists():
        return
    slot = read_toml(config / "slots/1/worker.toml")
    stored = (config / "native.json").read_text()
    # An install made before the state directory fix differs only in its git root.
    migrated = stored.replace(json.dumps(str(config / "git")), json.dumps(str(config / "state/git")))
    repaired = stored != native and migrated == native
    opt_in_changed = False
    if stored != native and not (update or repaired):
        old, new = json.loads(migrated), json.loads(native)
        opt_in_changed = (("template_allowlist" in old or "template_allowlist" in new)
                          and without_template_opt_in(old) == without_template_opt_in(new))
    different_template = stored != native and not (update or repaired or opt_in_changed)
    if slot["server_url"] != origin or different_template:
        raise ValueError(
            "This profile is already configured for a different installation. Use a different --profile."
        )
    staged = config / "native.json.update"
    if update or repaired or opt_in_changed:
        # Taken up by `configure`, after the new binaries are in place.
        atomic_text(staged, native)
    else:
        staged.unlink(missing_ok=True)


def check_shared_runtime(package, update):
    # aq-install.sh shares these paths across its profiles. Refuse a binary swap
    # on a machine that already uses a different runtime.
    runtime = Path.home() / ".local/share/agent-q/runtime"
    for name in ("aq-worker", "aq-session-host", "aq-agent", "aq-git"):
        installed = runtime / name
        if installed.exists():
            with installed.open("rb") as current, (package / name).open("rb") as source:
                if not update and hashlib.file_digest(current, "sha256").digest() != hashlib.file_digest(source, "sha256").digest():
                    raise ValueError("Another AQ runtime is installed. Install on a fresh WSL distro or upgrade that runtime separately.")


def prepare(package, work, origin, socket, config, digest):
    update = is_package_update(config, origin, digest)
    template, image = prepared_template(package, config, origin, socket)
    prepare_definitions(template, package)
    native = json.dumps(template, indent=2) + "\n"
    check_enrollment(config, origin, native, update)
    check_shared_runtime(package, update)
    (work / "native.json").write_text(native)
    (work / "image").write_text(image + "\n")


def manual_settings(package, podman, slots, claude_token):
    """The `[manual]` section. `claude_token_file` is the Claude subscription token file manual
    Claude sessions log in with; the worker requires the key and offers Claude only while the file
    is readable."""
    lines = [
        "", "[manual]", f"podman_executable = {json.dumps(str(podman))}",
        f"claude_token_file = {json.dumps(str(claude_token))}",
    ]
    if (package / "codex-bundle").is_dir():
        lines.extend([
            # No login file: every Codex session leases AQ's saved login from the server.
            "", "[manual.codex]", 'executable = "/opt/aq/bin/codex"',
            f'runtime_bundle = {json.dumps(str(package / "codex-bundle"))}',
        ])
    return "\n" + "\n".join(lines) + "\n"


def configure_native_directories(config):
    # Both the template check and running worker require private native roots.
    for name in ("state", "host"):
        directory = config / name
        directory.mkdir(mode=0o700, exist_ok=True)
        directory.chmod(0o700)


def configure(package, config, origin, podman, slots, digest, claude_token=None):
    """`claude_token` is a Claude subscription token file found on this machine at install time
    (none when it arrives later through Push Claude token)."""
    service = config / "service.toml"
    contents = service.read_text()
    current = tomllib.loads(contents)
    if node_count(current) != slots:
        raise ValueError("The profile already has a different node count. Keep the existing count or choose another profile.")
    metadata = json.loads((package / "bootstrap.json").read_text())
    if (package / "git-runtime/bin/git").is_file() and "aq_git" in current:
        contents = set_toml_value(contents, "aq_git", "git_executable", str(package / "git-runtime/bin/git"))
        atomic_text(service, contents)
    manual = "manual" in current
    if metadata["manual_sessions"] and not manual and claude_token is not None:
        atomic_text(service, contents.rstrip() + manual_settings(package, podman, slots, claude_token))
        manual = True
    configure_native_directories(config)
    staged = config / "native.json.update"
    if staged.exists():
        staged.replace(config / "native.json")
        print("This worker was updated to the bundle of this installer. Its enrollment was kept.")
    atomic_text(config / "hosted-install.json", json.dumps({"origin": origin, "bundle_sha256": digest}) + "\n")
    if not manual:
        print("The worker can connect now. Use Push Claude token on the worker in Agents → Swarm to deliver its Claude login.")




def rootless_daemon(info):
    return any("name=rootless" in option.split(",") for option in info.get("SecurityOptions", []))


def cgroup_v2(info):
    return info.get("CgroupVersion") == "2" and info.get("CgroupDriver") not in (None, "", "none")


def sandbox_resource_info(docker):
    class Connection(http.client.HTTPConnection):
        def connect(self):
            self.sock = socket.socket(socket.AF_UNIX)
            self.sock.settimeout(15)
            self.sock.connect(docker["socket"])
    connection = Connection("localhost", timeout=15)
    try:
        connection.request("GET", "/v1.44/info")
        response = connection.getresponse()
        raw = response.read(1048577)
        if response.status != 200 or len(raw) > 1048576:
            raise ValueError("Sandbox daemon did not provide its resource configuration.")
        info = json.loads(raw)
    finally:
        connection.close()
    return info


def check_preflight_resources(info):
    if not rootless_daemon(info):
        raise ValueError("AQ's sandbox daemon must run as your normal Linux user.")
    if not cgroup_v2(info):
        raise ValueError("The sandbox needs cgroup v2 with a resource controller. Check that WSL uses systemd and restart WSL before retrying.")


def sandbox_preflight(package, config, podman):
    """Exercise the sandbox without a provider login or model invocation."""
    native = json.loads((config / "native.json").read_text())
    docker = native["executor"]["settings"]["host"]["docker_local"]
    check_preflight_resources(sandbox_resource_info(docker))
    image, = docker["templates"]
    probe = "aq-install-check-" + uuid.uuid4().hex[:12]
    cli = [str(podman), "--remote", "--url", "unix://" + docker["socket"]]
    # Match the agent's runtime, bridge network and resource controls. No provider
    # credential is mounted and no agent executable is invoked.
    script = "set -eu; git --version; tmux -S /tmp/aq-install.sock new-session -d -s check 'sleep 10'; tmux -S /tmp/aq-install.sock has-session -t check; tmux -S /tmp/aq-install.sock kill-server"
    args = cli + ["run", "--rm", "--name", probe, "--label", "aq.install-check=true", "--network", "bridge", "--memory", "4g", "--memory-swap", "4g", "--cpus", "2", "--pids-limit", "512", "--cap-drop", "ALL", "--security-opt", "no-new-privileges", "--ipc", "private", "--entrypoint", "/bin/bash", image["image"], "-c", script]
    try:
        result = subprocess.run(args, capture_output=True, text=True, timeout=90)
        if result.returncode:
            # This fixed probe carries no secrets. Preserve the engine's useful
            # diagnostic instead of claiming installation succeeded.
            detail = result.stderr.strip()[-4096:] or "The sandbox test failed without an engine diagnostic."
            raise ValueError("Sandbox startup check failed:\n" + detail)
    except subprocess.TimeoutExpired:
        raise ValueError("Sandbox startup check did not finish. Check the AQ sandbox service and rerun the installer.") from None
    finally:
        try:
            subprocess.run(cli + ["rm", "--force", probe], capture_output=True, timeout=20)
        except (OSError, subprocess.SubprocessError):
            pass  # Do not replace the startup diagnostic with a cleanup error.
    print("Sandbox startup, bridge networking, resource controls and tmux passed.")

def set_toml_value(contents, section, key, value):
    """Change one scalar while retaining enrollment and unrelated settings verbatim."""
    pattern = r"(?m)^\[" + re.escape(section) + r"\]\s*$"
    found = re.search(pattern, contents)
    if not found:
        return contents.rstrip() + "\n\n[" + section + "]\n" + key + " = " + json.dumps(value) + "\n"
    tail = re.search(r"(?m)^\[", contents[found.end():])
    end = found.end() + tail.start() if tail else len(contents)
    block = contents[found.end():end]
    line = key + " = " + json.dumps(value)
    existing = r"(?m)^" + re.escape(key) + r"\s*=.*$"
    block = re.sub(existing, lambda _: line, block) if re.search(existing, block) else block.rstrip() + "\n" + line + "\n"
    return contents[:found.end()] + block + contents[end:]


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *_args):
        raise ValueError("The worker endpoint must not redirect login delivery.")


def enrollment_headers(enrollment):
    headers = {"Authorization": "Bearer " + enrollment["credential"], "Content-Type": "application/json"}
    if enrollment.get("cf_client_id") and enrollment.get("cf_client_secret"):
        headers.update({"CF-Access-Client-Id": enrollment["cf_client_id"], "CF-Access-Client-Secret": enrollment["cf_client_secret"]})
    return headers


def worker_request(config, body, slot=1, endpoint="/v1/worker/logins", timeout=12, *, announce_receiver=False, receipt_recovery=False):
    marker = json.loads((config / "hosted-install.json").read_text())
    origin = marker["origin"]
    enrollment = read_toml(config / f"slots/{slot}/worker.toml")
    if enrollment["server_url"] != origin:
        raise ValueError("The worker endpoint changed. Reinstall from Add or update machine.")
    return enrolled_request(enrollment, origin, body, endpoint, timeout,
                            announce_receiver=announce_receiver, receipt_recovery=receipt_recovery)


def enrolled_request(enrollment, origin, body, endpoint, timeout=12, *, announce_receiver=False,
                     local_diagnostics=False, receipt_recovery=False):
    # A locally installed worker may already be enrolled on the loopback listener.
    # Never let environment proxy settings forward its credentials off-host.
    local = (local_diagnostics and endpoint == DIAGNOSTICS_ENDPOINT and
             isinstance(origin, str) and
             re.fullmatch(r"http://(?:127\.0\.0\.1|\[::1\]):[0-9]{1,5}", origin) and
             0 < urlsplit(origin).port <= 65535)
    if not local and (not isinstance(origin, str) or not re.fullmatch(r"https://[a-zA-Z0-9][a-zA-Z0-9.-]*(?::[0-9]{1,5})?", origin)):
        raise ValueError("Use the trusted HTTPS worker endpoint.")
    headers = enrollment_headers(enrollment)
    if announce_receiver:
        # Keep the v1 poll body compatible with servers that don't know this feature.
        headers["X-AQ-Receiver-Version"] = RECEIVER_VERSION
        headers["X-AQ-Receiver-ID"] = "local_diagnosis" if local_diagnostics else "hosted"
        kinds = LOCAL_RECEIVER_KINDS if local_diagnostics else HOSTED_RECEIVER_KINDS
        if receipt_recovery:
            kinds += (RECEIPT_RECOVERY, CACHED_RECOVERY)
            if receipt_recovery == RECOVERY_ACK:
                kinds += (RECOVERY_ACK,)
        headers["X-AQ-Receiver-Features"] = ",".join(kinds)
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(origin + endpoint, data=data, headers=headers)
    handlers = [NoRedirect(), urllib.request.ProxyHandler({})] if local else [NoRedirect()]
    with urllib.request.build_opener(*handlers).open(request, timeout=timeout) as response:
        payload = response.read(262145)
        if len(payload) > 262144:
            raise ValueError("Login delivery exceeded its size limit.")
        return json.loads(payload)



def inventory_status(config, slot=1):
    return worker_request(config, None, slot, endpoint="/v1/worker/profiled/inventory-status", timeout=5)


def fresh_inventory(status, since):
    now = status["server_time_ms"]
    accepted = status.get("accepted")
    return bool(accepted and since <= accepted["recorded_at_ms"] <= now < accepted["expires_at_ms"])


def inventory_rejection(status, since, fallback):
    refusal = status.get("rejection")
    if refusal and refusal["observed_at_ms"] >= since:
        stage = refusal["stage"].replace("_", " ")
        return f'AQ rejected inventory at {stage} (HTTP {refusal["status"]}, {refusal["code"]}, request {refusal["request_id"]}).'
    return fallback


def wait_for_inventory(config, since, slot=1):
    import time

    deadline = time.monotonic() + 45
    reason = "AQ has not accepted a fresh capability report since startup."
    while time.monotonic() < deadline:
        try:
            status = inventory_status(config, slot)
            if fresh_inventory(status, since):
                return
            reason = inventory_rejection(status, since, reason)
        except urllib.error.HTTPError as error:
            reason = f"AQ inventory status returned HTTP {error.code}."
            if error.code in (401, 403, 404, 405):
                break
        except OSError:
            reason = "Could not reach AQ inventory status."
        time.sleep(min(2, max(0, deadline - time.monotonic())))
    raise ValueError(reason)


def login_request(config, body, slot=1):
    return worker_request(config, body, slot)


def diagnostic_request(config, body, slot=1, *, advertise=True, receipt_recovery=False):
    return worker_request(config, body, slot, DIAGNOSTICS_ENDPOINT,
                          announce_receiver=advertise,
                          receipt_recovery=receipt_recovery)


def fetch_installer(origin, digest):
    with urllib.request.build_opener(NoRedirect()).open(origin + "/install/" + digest + ".sh", timeout=20) as response:
        content = response.read(262145)
    if len(content) > 262144 or hashlib.sha256(content).hexdigest() != digest:
        raise ValueError("Receiver update checksum did not match.")
    return content.decode("utf-8")


def install_receiver(text, target):
    prefix, suffix = "<<'AQ_INSTALL_CONFIG'\n", "\nAQ_INSTALL_CONFIG\n"
    if text.count(prefix) != 1 or suffix not in text:
        raise ValueError("The pinned installer does not contain a receiver.")
    helper = text.split(prefix, 1)[1].split(suffix, 1)[0]
    compile(helper, str(target), "exec")
    atomic_text(target, helper + "\n")


def receiver_update(config, digest):
    if not isinstance(digest, str) or not re.fullmatch(r"[a-f0-9]{64}", digest):
        raise ValueError("Receiver update needs a pinned installer checksum.")
    target = config / "login-sync.py"
    if Path(__file__).resolve() != target.resolve():
        raise ValueError("Receiver updates must run from the installed receiver.")
    marker = json.loads((config / "hosted-install.json").read_text())
    origin = marker["origin"]  # worker_request has already verified the enrollment's HTTPS origin.
    text = fetch_installer(origin, digest)
    install_receiver(text, target)
    details = {"installer_sha256": digest}
    # The receiver is already replaced; a worker update that fails is reported, not raised.
    try:
        details["worker"] = installed_receiver(target).worker_binary_update(config, text, origin)
    except (ValueError, OSError, KeyError, AttributeError, ImportError, subprocess.SubprocessError, tarfile.TarError) as error:
        details["worker"] = {"error": str(error)[:1024]}
    return {"ok": True, "phase": "receiver_update", "details": details}


def installed_receiver(target):
    """The receiver just installed at `target`, loaded from that file: the worker update runs the
    procedure the new installer ships, not the one of the receiver that fetched it."""
    import importlib.util
    spec = importlib.util.spec_from_file_location("aq_installed_receiver", target)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def download_worker_bundle(origin, digest, archive):
    limit, seen, checksum = 536870912, 0, hashlib.sha256()
    with urllib.request.build_opener(NoRedirect()).open(origin + "/install/" + digest + ".tar.gz", timeout=60) as response, open(archive, "wb") as out:
        while chunk := response.read(1 << 20):
            seen += len(chunk)
            if seen > limit:
                raise ValueError("The worker bundle is too large.")
            checksum.update(chunk)
            out.write(chunk)
    if checksum.hexdigest() != digest:
        raise ValueError("Worker bundle checksum did not match.")


def extract_worker_binary(archive, fresh):
    with tarfile.open(archive) as bundle:
        member = bundle.getmember("aq-worker")
        if not member.isfile():
            raise ValueError("The worker bundle holds no worker.")
        with bundle.extractfile(member) as source, open(fresh, "wb") as out:
            shutil.copyfileobj(source, out)


def release_refused_slots(config):
    # A slot an earlier worker held because its Prepare got no grant is released by the new one:
    # those workers held the slot for good even when the server had answered with a refusal.
    state = Path(os.environ.get("XDG_STATE_HOME") or Path.home() / ".local/state") / "agent-q/service" / config.name
    released = []
    for held in sorted([*state.glob("slots/*/held"), *state.glob("nodes/*/slots/*/held")]):
        current = held.parent / "current"
        if not held.read_text().startswith("prepare_disposition_unknown"):
            continue
        if current.is_dir() and not (current / "server-refused").exists():
            atomic_text(current / "server-refused", "released by a remote worker update")
            released.append(held.parent.name)
    return released


def bundle_directory(digest):
    if not isinstance(digest, str) or not re.fullmatch(r"[a-f0-9]{64}", digest):
        raise ValueError("Invalid installed worker bundle digest.")
    root = Path(os.environ.get("XDG_DATA_HOME") or Path.home() / ".local/share") / "agent-q/installer"
    return root / digest


def unpacked_bundle(archive, digest):
    """The bundle's package directory, as the bootstrap unpacks it: the native template names its
    definitions and programs by their paths there."""
    package = bundle_directory(digest)
    root = package.parent
    if package.is_dir():
        return package
    root.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="stage.", dir=root) as stage:
        unpacked = Path(stage) / "package"
        unpacked.mkdir()
        with tarfile.open(archive) as bundle:
            bundle.extractall(unpacked, filter="data")
        unpacked.rename(package)
    return package


def bundle_template(config, package, origin):
    """The bundle's native template resolved for this profile, as a full install writes it, and
    the template image it names. The sandbox socket stays the one this profile uses."""
    path = Path(read_toml(config / "service.toml")["native_template"])
    current = json.loads(path.read_text())
    socket = current["executor"]["settings"]["host"]["docker_local"]["socket"]
    template, image = prepared_template(package, config, origin, socket)
    prepare_definitions(template, package)
    return path, json.dumps(template, indent=2) + "\n", image, socket


def pull_template_image(config, socket, image):
    """Pulls the template image by its pinned digest into AQ's sandbox daemon, so the restarted
    worker launches it and never reports ready without it."""
    podman = json.loads((config / "login-sync.json").read_text())["podman"]
    cli = [str(podman), "--remote", "--url", "unix://" + str(socket)]
    def present():
        return subprocess.run(cli + ["image", "exists", image], capture_output=True, timeout=30).returncode == 0
    pulled = False
    if not present():
        # The receiver's unit allows it 240 s; a pull cut short keeps its layers and is retried.
        result = subprocess.run(cli + ["pull", image], capture_output=True, text=True, timeout=180)
        if result.returncode:
            raise ValueError("The sandbox image " + image + " was not pulled: " + (result.stderr.strip()[-512:] or "no engine diagnostic"))
        pulled = True
    if not present():
        raise ValueError("The sandbox image " + image + " is not present after its pull.")
    return pulled


# The worker's Git creates each slot's worktrees, and the worker's result source check refuses a
# Git root or workspace that is group- or world-writable. Under Ubuntu's default user umask 0002
# every attempt failed it (2026-11-28), so the worker service runs with this umask.
WORKER_UMASK = 0o022
WORKER_UMASK_DROPIN = "60-worktree-umask.conf"


def permissive_umask(mask):
    return mask & WORKER_UMASK != WORKER_UMASK


def worker_umask_dropin(config):
    unit_root = Path(os.environ.get("XDG_CONFIG_HOME") or Path.home() / ".config") / "systemd/user"
    return unit_root / ("aq-node@" + config.name + ".service.d") / WORKER_UMASK_DROPIN


def install_worker_umask(config):
    """Gives this profile's worker service UMask=0022 through a drop-in, for installs whose unit
    predates the unit's own UMask, and reloads systemd. Returns whether the drop-in changed; it
    takes effect when the worker restarts."""
    path = worker_umask_dropin(config)
    body = "# Installed by the AQ receiver: slot worktrees must not be group/world-writable.\n[Service]\nUMask=" + format(WORKER_UMASK, "04o") + "\n"
    changed = not (path.is_file() and not path.is_symlink() and path.read_text() == body)
    if changed:
        path.parent.mkdir(parents=True, exist_ok=True)
        atomic_text(path, body)
    subprocess.run(["systemctl", "--user", "daemon-reload"], check=True, timeout=15, capture_output=True)
    return changed


def tighten_directory(path):
    """Clears group/world write on `path`, a directory of this user that is not a symlink."""
    try:
        fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC)
    except OSError:
        return False
    try:
        info = os.fstat(fd)
        if info.st_uid != os.getuid() or not info.st_mode & WORKER_UMASK:
            return False
        os.fchmod(fd, info.st_mode & 0o7777 & ~WORKER_UMASK)
        return True
    finally:
        os.close(fd)


def tighten_slot_worktrees(config):
    """Removes group/world write (go-w) from the directories of each slot's current Git root,
    which a worker under a permissive umask created, so they pass the result source check.
    Symlinks are not followed and only this user's directories change. Returns how many changed."""
    state = profile_state_root(config)
    if state is None:
        return 0
    tightened = 0
    for git in sorted([*state.glob("slots/*/current/git"), *state.glob("nodes/*/slots/*/current/git")]):
        if git.is_symlink() or not git.is_dir():
            continue
        # os.walk does not descend into symlinked directories; each directory it yields is real.
        for directory, _dirs, _files in os.walk(git):
            tightened += tighten_directory(directory)
    return tightened


def worker_binary_update(config, installer, origin):
    """Updates the worker to the bundle the pinned installer names, and restarts the worker
    service, so a machine takes a worker fix without anyone running the installer on it. The
    bundle is checked against the checksum the installer pins. The worker binary and the native
    template are replaced, as a full install's update replaces them, and the template's image is
    pulled by its digest first: a worker never runs the new bundle with an older sandbox image.
    The bundle's other runtime programs change with a full install.
    """
    pinned = re.search(r"^digest='([a-f0-9]{64})'$", installer, re.M)
    if not pinned:
        raise ValueError("The pinned installer names no worker bundle.")
    digest = pinned.group(1)
    runtime = Path.home() / ".local/share/agent-q/runtime"
    worker = runtime / "aq-worker"
    if not worker.is_file() or worker.is_symlink():
        raise ValueError("No installed worker to update.")
    # Installed first: should the bundle not apply, the worker's next restart still takes it.
    umask_dropin = install_worker_umask(config)
    with tempfile.TemporaryDirectory(dir=runtime) as work:
        archive, fresh = Path(work) / "bundle.tar.gz", Path(work) / "aq-worker"
        download_worker_bundle(origin, digest, archive)
        extract_worker_binary(archive, fresh)
        fresh.chmod(0o755)
        version = subprocess.run([str(fresh), "--version"], check=True, timeout=20, capture_output=True, text=True).stdout.strip()
        package = unpacked_bundle(archive, digest)
        path, native, image, socket = bundle_template(config, package, origin)
        # Nothing is replaced until the image the new template names is on this machine.
        pulled = pull_template_image(config, socket, image)
        definitions = json.loads(subprocess.run([str(fresh), "ms1-definitions"],
                                                check=True, timeout=20, capture_output=True).stdout)
        checkpoint_worker = None
        if bundle_recipe(definitions.get("recipe")):
            staged_native = Path(work) / "native.json"
            atomic_text(staged_native, native)
            configure_native_directories(config)
            for command, description, seconds in [
                (["--config", str(config / "slots/1/worker.toml"), "check-native",
                  "--native-config", str(staged_native)], "candidate native config", 20),
                (["service", "check-sandbox-worker", "--socket", str(socket), "--image", image],
                 "sandbox checkpoint worker self-check", 60),
            ]:
                check = subprocess.run([str(fresh), *command], capture_output=True, text=True, timeout=seconds)
                if check.returncode:
                    raise ValueError(description + " failed: " + (check.stderr.strip()[-512:] or "no worker diagnostic"))
            checkpoint_worker = "passed"
        # Profiles share this path. Unlinking a sibling's running executable
        # breaks current_exe() when its pollers reopen the driver.
        installed = worker.stat()
        same = owned_file(worker) and installed.st_nlink == 1 and installed.st_mode == fresh.stat().st_mode
        if same:
            with worker.open("rb") as current, fresh.open("rb") as candidate:
                same = hashlib.file_digest(current, "sha256").digest() == hashlib.file_digest(candidate, "sha256").digest()
        if not same:
            os.replace(fresh, worker)
        atomic_text(path, native)
    atomic_text(config / "hosted-install.json", json.dumps({"origin": origin, "bundle_sha256": digest}) + "\n")
    released = release_refused_slots(config)
    tightened = tighten_slot_worktrees(config)
    subprocess.run(["systemctl", "--user", "restart", "--no-block", "aq-node@" + config.name + ".service"], check=True, timeout=20, capture_output=True)
    return {"version": version, "bundle_sha256": digest, "image": image, "image_pulled": pulled, "restarted": True, "released_slots": released,
            **({"sandbox_checkpoint_worker": checkpoint_worker} if checkpoint_worker else {}),
            "umask_dropin_installed": umask_dropin, "tightened_worktree_dirs": tightened}


def session_state_file(directory):
    state = directory / "state.json"
    return directory.is_dir() and not directory.is_symlink() and state.is_file() and not state.is_symlink()


def known_value(value, choices):
    return value if value in choices else "unknown"


def session_summary(path):
    value = json.loads(path.read_text())
    return {
        "id": str(uuid.UUID(value["id"])),
        "status": known_value(
            value.get("status"), ("pending", "preparing", "running", "stopping", "stopped", "failed")
        ),
        "sandbox_created": isinstance(value.get("sandbox"), dict),
        "provider": known_value(value.get("spec", {}).get("provider"), ("anthropic", "openai")),
    }


def recent_sessions(state_root):
    recent = []
    if not state_root.is_dir():
        return recent
    paths = (p / "state.json" for p in state_root.iterdir() if session_state_file(p))
    for path in sorted(paths, key=lambda p: p.stat().st_mtime, reverse=True)[:4]:
        if path.stat().st_size <= 65536:
            try:
                recent.append(session_summary(path))
            except (ValueError, OSError, KeyError, TypeError):
                continue
    return recent


def sandbox_client(socket_path):
    class Connection(http.client.HTTPConnection):
        def connect(self):
            self.sock = socket.socket(socket.AF_UNIX)
            self.sock.settimeout(20)
            self.sock.connect(str(socket_path))

    def call(method, path, body=None):
        connection = Connection("localhost", timeout=20)
        try:
            connection.request(
                method,
                "/v1.44" + path,
                body=None if body is None else json.dumps(body).encode(),
                headers={} if body is None else {"Content-Type": "application/json"},
            )
            response = connection.getresponse()
            raw = response.read(65537)
            if len(raw) > 65536:
                raise ValueError("The sandbox diagnostic response exceeded its limit.")
            return response.status, raw
        finally:
            connection.close()

    def expected(method, path, body, statuses):
        status, raw = call(method, path, body)
        if status not in statuses:
            try:
                message = json.loads(raw).get("message", "Sandbox API refused the fixed test")
            except (ValueError, AttributeError):
                message = "Sandbox API refused the fixed test"
            raise ValueError("Sandbox API " + str(status) + ": " + str(message)[:4096])
        return raw

    return call, expected


def shares_root_filesystem(storage):
    return not storage or not Path(storage).exists() or Path(storage).stat().st_dev == Path("/").stat().st_dev


def check_sandbox_info(expected, details):
    raw = expected("GET", "/info", None, (200,))
    info = json.loads(raw)
    for key in ("CgroupDriver", "CgroupVersion", "SecurityOptions", "DockerRootDir"):
        details[key] = info.get(key)
    if not rootless_daemon(info):
        raise ValueError("The sandbox daemon did not report rootless mode.")
    if not cgroup_v2(info):
        raise ValueError("The worker requires a cgroup v2 resource controller.")
    shared = shares_root_filesystem(info.get("DockerRootDir"))
    details["storage_shares_root"] = shared
    if shared and not details["shared_root_fs"]:
        raise ValueError("Sandbox storage shares the root filesystem but this installation has no shared_root_fs override.")


def probe_container(image, volume):
    script = "set -eu; git --version; tmux -S /tmp/aq-check.sock new-session -d -s check 'sleep 10'; tmux -S /tmp/aq-check.sock has-session -t check; tmux -S /tmp/aq-check.sock kill-server"
    return {
        "Image": image,
        "Labels": {"aq.install-check": "true"},
        "Env": [],
        "WorkingDir": "/aq/work",
        "ExposedPorts": {},
        "AttachStdin": False,
        "OpenStdin": False,
        "Tty": False,
        "Cmd": ["/bin/bash", "-c", script],
        "HostConfig": {
            "Privileged": False,
            "CapAdd": [],
            "CapDrop": ["ALL"],
            "Devices": [],
            "DeviceCgroupRules": [],
            "SecurityOpt": ["no-new-privileges"],
            "NanoCpus": 2000000000,
            "Memory": 4294967296,
            "MemorySwap": 4294967296,
            "PidsLimit": 512,
            "NetworkMode": "bridge",
            "PortBindings": {},
            "PublishAllPorts": False,
            "Binds": [],
            "Mounts": [{"Type": "volume", "Source": volume, "Target": "/aq/work", "ReadOnly": False}],
            "IpcMode": "private",
            "RestartPolicy": {"Name": "no"},
            "AutoRemove": False,
        },
    }


def is_log_frame(raw):
    return len(raw) >= 8 and raw[0] in (0, 1, 2) and raw[1:4] == b"\0\0\0"


def probe_output(raw):
    # Docker log frames contain fixed-probe output only, never an agent session.
    logs = bytearray()
    while is_log_frame(raw):
        size = int.from_bytes(raw[4:8], "big")
        logs.extend(raw[8:8+size])
        raw = raw[8+size:]
    logs.extend(raw)
    return logs.decode("utf-8", errors="replace")[-4096:]


def await_probe_exit(call, expected, probe):
    import time
    for _ in range(30):
        container = json.loads(expected("GET", "/containers/" + probe + "/json", None, (200,)))
        state = container.get("State", {})
        if state.get("Status") in ("exited", "dead"):
            if state.get("ExitCode") == 0:
                return
            _, raw = call("GET", "/containers/" + probe + "/logs?stdout=1&stderr=1")
            raise ValueError("The fixed sandbox check exited with code " + str(state.get("ExitCode")) + ": " + probe_output(raw))
        time.sleep(1)
    raise ValueError("The fixed sandbox check has not exited.")


def cleanup_probe(call, probe, made_container, made_volume):
    try:
        if made_container:
            call("DELETE", "/containers/" + probe + "?force=true")
        if made_volume:
            call("DELETE", "/volumes/" + probe + "-work")
    except (OSError, ValueError, http.client.HTTPException):
        pass




def sandbox_probe(config):
    """Probe only AQ's configured sandbox; never read provider or node credentials."""
    service = read_toml(config / "service.toml")
    native = json.loads(Path(service["native_template"]).read_text())
    docker = native["executor"]["settings"]["host"]["docker_local"]
    socket_path = Path(docker["socket"])
    system_sockets = (Path("/var/run/docker.sock"), Path("/run/docker.sock"), Path("/run/podman/podman.sock"))
    if not socket_path.is_absolute() or socket_path.resolve() in system_sockets or socket_path.stat().st_uid != os.getuid():
        raise ValueError("The AQ sandbox socket must belong to the worker user.")
    details = {"socket": str(socket_path), "shared_root_fs": docker.get("shared_root_fs", False)}
    details["recent_sessions"] = recent_sessions(Path(service["state_root"]) / "manual-agents")
    call, expected = sandbox_client(socket_path)
    phase = "daemon_info"
    probe = "aq-worker-check-" + uuid.uuid4().hex[:12]
    volume = probe + "-work"
    made_volume = made_container = False
    try:
        check_sandbox_info(expected, details)
        image, = docker["templates"]
        details["image"] = image["image"]
        phase = "image"
        from urllib.parse import quote
        expected("GET", "/images/" + quote(image["image"], safe="") + "/json", None, (200,))
        phase = "volume_create"
        expected("POST", "/volumes/create", {"Name": volume, "Driver": "local", "Labels": {"aq.install-check": "true"}}, (200, 201))
        made_volume = True
        phase = "container_create"
        body = probe_container(image["image"], volume)
        expected("POST", "/containers/create?name=" + probe, body, (201,))
        made_container = True
        phase = "container_start"
        expected("POST", "/containers/" + probe + "/start", None, (204, 304))
        phase = "tmux"
        await_probe_exit(call, expected, probe)
        return {"ok": True, "phase": "complete", "details": details}
    except (ValueError, OSError, KeyError, TypeError, http.client.HTTPException) as error:
        # No credentials are read or mounted by this probe. These errors describe
        # only its own daemon request, filesystem metadata, or fixed command.
        return {"ok": False, "phase": phase, "error": str(error)[:4096], "details": details}
    finally:
        cleanup_probe(call, probe, made_container, made_volume)


def owned_directory(path):
    return path.is_dir() and not path.is_symlink() and path.stat().st_uid == os.getuid()


def valid_network_archive(members):
    return (
        len(members) <= 512
        and sum(m.size for m in members) <= 33554432
        and all(m.isfile() or m.isdir() for m in members)
    )


def network_runtime(config):
    state = read_toml(config / "service.toml")
    prefix = Path.home() / ".local/opt/aq-sandbox-podman"
    expected = prefix / "podman-linux-amd64/usr/local/bin/podman"
    configured = Path(state.get("manual", {}).get("podman_executable", "/unconfigured"))
    if configured != expected or not owned_directory(prefix):
        raise ValueError("Network helper repair is restricted to the installed AQ sandbox runtime.")
    kill_mode = subprocess.run(
        ["systemctl", "--user", "show", "aq-sandbox-podman.service", "--property=KillMode", "--value"],
        check=True,
        capture_output=True,
        text=True,
        timeout=15,
    ).stdout.strip()
    if kill_mode != "process":
        raise ValueError("The sandbox service must preserve running containers before it can be restarted.")
    return prefix


def fetch_network_tools(origin):
    with urllib.request.build_opener(NoRedirect()).open(origin + "/install/" + NETWORK_TOOLS_SHA256 + ".tar.gz", timeout=30) as response:
        contents = response.read(8388609)
    if len(contents) > 8388608 or hashlib.sha256(contents).hexdigest() != NETWORK_TOOLS_SHA256:
        raise ValueError("AQ network tools failed checksum verification.")
    return contents


def extract_network_tools(contents, target):
    with tempfile.TemporaryDirectory(prefix="stage-", dir=target.parent) as stage:
        stage = Path(stage)
        archive = stage / "tools.tar.gz"
        archive.write_bytes(contents)
        unpacked = stage / "runtime"
        unpacked.mkdir()
        with tarfile.open(archive) as tar:
            members = tar.getmembers()
            if not valid_network_archive(members):
                raise ValueError("AQ network tools archive was not a supported runtime.")
            tar.extractall(unpacked, filter="data")
        if not (unpacked / "bin/iptables").is_file() or not (unpacked / "manifest.json").is_file():
            raise ValueError("AQ network tools archive is incomplete.")
        unpacked.rename(target)


def verified_manifest_file(root, path, digest):
    return path.is_relative_to(root) and path.is_file() and hashlib.sha256(path.read_bytes()).hexdigest() == digest


def verify_network_tools(target):
    manifest = json.loads((target / "manifest.json").read_text())
    root = target.resolve()
    for name, fact in manifest["files"].items():
        path = (target / name).resolve()
        if not verified_manifest_file(root, path, fact["sha256"]):
            raise ValueError("Installed AQ network tools do not match their manifest.")


def activate_network_tools(target):
    unitroot = (
        Path(os.environ.get("XDG_CONFIG_HOME", str(Path.home() / ".config")))
        / "systemd/user/aq-sandbox-podman.service.d"
    )
    unitroot.mkdir(parents=True, exist_ok=True)
    path = str(target / "bin") + ":/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
    path = path.replace("%", "%%").replace("\\", "\\\\").replace('"', '\\"')
    atomic_text(unitroot / "30-aq-network-tools.conf", '[Service]\nEnvironment="PATH=' + path + '"\n')
    subprocess.run(["systemctl", "--user", "daemon-reload"], check=True, capture_output=True, timeout=15)
    subprocess.run(
        ["systemctl", "--user", "restart", "aq-sandbox-podman.service"],
        check=True,
        capture_output=True,
        timeout=30,
    )


def install_network_tools(config):
    """Restore an AQ-owned runtime dependency without sudo or system packages."""
    prefix = network_runtime(config)
    marker = json.loads((config / "hosted-install.json").read_text())
    origin = marker["origin"]
    if not re.fullmatch(r"https://[a-zA-Z0-9][a-zA-Z0-9.-]*(?::[0-9]{1,5})?", origin):
        raise ValueError("Network tools require the installed HTTPS worker origin.")
    root = prefix / "network-tools"
    root.mkdir(mode=0o700, exist_ok=True)
    target = root / NETWORK_TOOLS_SHA256
    if not target.exists():
        extract_network_tools(fetch_network_tools(origin), target)
    verify_network_tools(target)
    activate_network_tools(target)
    return NETWORK_TOOLS_SHA256


def retry_repaired_sandbox(config):
    import time
    for attempt in range(20):
        try:
            retry = sandbox_probe(config)
            if retry.get("phase") != "daemon_info":
                break
        except OSError:
            if attempt == 19:
                raise
        time.sleep(0.5)
    return retry


def sandbox_diagnostics(config):
    report = sandbox_probe(config)
    missing = not report.get("ok") and report.get("phase") == "container_start" and "iptables" in report.get("error", "") and "No such file or directory" in report.get("error", "")
    if not missing:
        return report
    try:
        restored = install_network_tools(config)
        retry = retry_repaired_sandbox(config)
        retry.setdefault("details", {})["network_tools_restored"] = restored
        return retry
    except (ValueError, OSError, KeyError, subprocess.SubprocessError) as error:
        message = str(error)[:4096] if type(error) is ValueError or isinstance(error, OSError) else "AQ's private network helper repair failed."
        return {"ok": False, "phase": "network_support", "error": message, "details": report.get("details", {})}

def owned_file(path):
    return path.is_file() and not path.is_symlink() and path.stat().st_uid == os.getuid()


def needs_private_mode(path):
    return owned_file(path) and path.stat().st_mode & 0o7777 != 0o600


def repair_native_files(config):
    """Keeps what the worker requires of its template true, so a machine installed by an earlier
    installer mends itself: the worker reads its adapter, composite and inventory definitions only
    as private files (0600), and needs its private state directory (0700). A bundle unpacks the
    definitions as 0644, and nothing created the directory. Only this user's regular files are touched.
    """
    native = json.loads(Path(read_toml(config / "service.toml")["native_template"]).read_text())
    for value in (native.get("adapter_manifest"), native.get("inventory_definition"), native["executor"].get("composite_definition")):
        path = Path(str(value))
        if path.is_absolute() and needs_private_mode(path):
            path.chmod(0o600)
    state = Path(str(native.get("state_dir")))
    if state.is_absolute() and state.parent == config:
        state.mkdir(mode=0o700, exist_ok=True)
        state.chmod(0o700)


def process_umask(pid):
    if not pid.isdigit() or int(pid) <= 0:
        return None
    try:
        status = Path("/proc/" + pid + "/status").read_text()
        return next((line.split(":", 1)[1].strip() for line in status.splitlines() if line.startswith("Umask:")), None)
    except OSError:
        return None


def service_umask(unit, run):
    """The worker service's umask: its main process's while it runs, else its unit's (drop-ins
    included), with whether it would make group/world-writable slot worktrees. None if unknown."""
    pid = run("systemctl", "--user", "show", unit, "--property=MainPID", "--value").strip()
    source, value = "process", process_umask(pid)
    if value is None:
        source, value = "unit", run("systemctl", "--user", "show", unit, "--property=UMask", "--value").strip()
    if not re.fullmatch(r"[0-7]{3,4}", value or ""):
        return None
    mask = int(value, 8)
    return {"value": format(mask, "04o"), "source": source, "too_permissive": permissive_umask(mask)}


def add_worker_template_report(config, report):
    service = read_toml(config / "service.toml")
    native = json.loads(Path(service["native_template"]).read_text())
    host = native["executor"]["settings"]["host"]
    paths = {
        "state_dir": native.get("state_dir"), "adapter_manifest": native.get("adapter_manifest"),
        "inventory_definition": native.get("inventory_definition"),
        "composite_definition": native["executor"].get("composite_definition"),
        "socket": host["docker_local"]["socket"],
        "helper": host["helper"]["path"], "tmux": host["tmux"]["path"],
    }
    report["missing"] = sorted(key for key, value in paths.items() if not (isinstance(value, str) and os.path.exists(value)))
    state = Path(str(paths["state_dir"]))
    report["state_dir"] = {"mode": oct(state.stat().st_mode & 0o7777), "holds_git_root": str(native.get("git_root", "")).startswith(str(state) + "/")} if state.is_dir() else None


def worker_service_report(config):
    """What the worker service says about itself, for a remote check: whether it runs, its version,
    which of its template's paths are missing, and its last log lines. It reads no credential; a
    token-shaped string in a log line is replaced. Kept small: the whole report is at most 16 KiB.
    """
    unit = "aq-node@" + config.name + ".service"
    def run(*argv):
        try:
            return subprocess.run(argv, capture_output=True, text=True, timeout=15).stdout
        except (OSError, subprocess.SubprocessError):
            return ""
    report = {
        "active": run("systemctl", "--user", "is-active", unit).strip()[:32],
        "version": run(str(Path.home() / ".local/share/agent-q/runtime/aq-worker"), "--version").strip()[:96],
        "umask": service_umask(unit, run),
        "terminal_relay": terminal_relay_report(config),
    }
    try:
        add_worker_template_report(config, report)
    except (OSError, ValueError, KeyError, TypeError) as error:
        report["template_error"] = str(error)[:300]
    secret = re.compile(r"sk-ant-[A-Za-z0-9_-]+|eyJ[A-Za-z0-9_-]{20,}\.[A-Za-z0-9_.-]+|Bearer\s+\S+")
    lines = run("journalctl", "--user", "-u", unit, "-n", "40", "--no-pager", "-o", "cat").splitlines()
    # A refusal carries the server's reason at the end of a long line: keep those lines whole enough to read it.
    report["log"] = [secret.sub("[redacted]", line)[:900 if "refused" in line else 240] for line in lines][-24:]
    return report


BUSY_SESSIONS = ("pending", "preparing", "running", "stopping")


def busy_hand_started_sessions(config):
    """Hand-started agents of this profile that still run: a restart would cut them off."""
    root = Path(read_toml(config / "service.toml")["state_root"]) / "manual-agents"
    busy = []
    if root.is_dir():
        for directory in sorted(root.iterdir()):
            if session_state_file(directory) and (directory / "state.json").stat().st_size <= 65536:
                try:
                    summary = session_summary(directory / "state.json")
                except (ValueError, OSError, KeyError, TypeError):
                    continue
                if summary["status"] in BUSY_SESSIONS:
                    busy.append(summary["id"])
    return busy


def service_started(unit):
    """When systemd last made the unit active, and its main process."""
    shown = subprocess.run(
        ["systemctl", "--user", "show", unit, "--property=ActiveState,ActiveEnterTimestamp,ActiveEnterTimestampMonotonic,MainPID"],
        check=True, capture_output=True, text=True, timeout=15,
    ).stdout
    values = dict(line.split("=", 1) for line in shown.splitlines() if "=" in line)
    return {
        "active": values.get("ActiveState", "")[:32],
        "started_at": values.get("ActiveEnterTimestamp", "")[:64],
        "started_monotonic_us": values.get("ActiveEnterTimestampMonotonic", "")[:24],
        "main_pid": values.get("MainPID", "")[:12],
    }


def service_restart(config, force, slot=1):
    """The one fixed restart a server may ask for: `systemctl --user restart` of this profile's
    worker service, never any other unit or command. AQ drains the node before it sends the job
    and restores admission after the report; this receiver refuses on its own when a hand-started
    agent still runs here, unless the owner forced the restart. The report names the service's
    new start time and the capability inventory AQ accepted from the restarted worker."""
    if type(force) is not bool:
        raise ValueError("A service restart's force flag must be true or false.")
    unit = "aq-node@" + checked_profile(config.name) + ".service"
    busy = busy_hand_started_sessions(config)
    if busy and not force:
        return {"ok": False, "phase": "service_restart_busy", "error": "Agents still run on this node; drain it first or force the restart.", "details": {"busy_sessions": busy[:16]}}
    try:
        before = service_started(unit)
        since = inventory_status(config, slot)["server_time_ms"]
        subprocess.run(["systemctl", "--user", "restart", unit], check=True, capture_output=True, timeout=65)
        after = service_started(unit)
    except subprocess.SubprocessError as error:
        # Reported, not retried: the next poll must not restart the service again.
        stderr = getattr(error, "stderr", None) or ""
        message = "systemctl could not restart " + unit + ": " + (stderr.strip()[-512:] if isinstance(stderr, str) else type(error).__name__)
        return {"ok": False, "phase": "service_restart", "error": message, "details": {"unit": unit, "forced": force, "worker": worker_service_report(config)}}
    details = {"unit": unit, "forced": force, "busy_sessions": busy[:16], "previous": before, "service": after}
    if after["active"] != "active" or (after["started_monotonic_us"] and after["started_monotonic_us"] == before["started_monotonic_us"]):
        details["worker"] = worker_service_report(config)
        return {"ok": False, "phase": "service_restart", "error": "The worker service is not running after its restart.", "details": details}
    try:
        wait_for_inventory(config, since, slot)
    except ValueError as error:
        details["worker"] = worker_service_report(config)
        return {"ok": False, "phase": "service_restart_inventory", "error": str(error)[:1024], "details": details}
    details["inventory"] = inventory_status(config, slot).get("accepted")
    details["worker"] = worker_service_report(config)
    return {"ok": True, "phase": "service_restart", "details": details}


def slot_release(config, node, slot, operation):
    """The server ordered one held slot of this node released. The worker owns the slot's state,
    so this only leaves the order in the slot's `current`; the worker's next pass over the held
    slot archives that state and takes work again (`SERVER_RELEASED` in aq-node-service)."""
    if not diagnostic_uint(slot, 1, MAX_NODE_SLOTS):
        raise ValueError("A slot release names a slot from 1 to " + str(MAX_NODE_SLOTS) + ".")
    state = profile_state_root(config)
    if state is None:
        raise ValueError("The profile's state root is not usable.")
    # Layout::slot_state: a node's first slot is slots/<node>, its others nodes/<node>/slots/<slot>.
    directory = state / "slots" / str(node) if slot == 1 else state / "nodes" / str(node) / "slots" / str(slot)
    held = directory / "held"
    if not held.is_file():
        return {"ok": False, "phase": "slot_release", "error": "The worker does not hold this slot.", "details": {"slot": slot}}
    code = held.read_text(errors="replace").split(":", 1)[0][:64]
    current = directory / "current"
    if current.is_dir():
        atomic_text(current / "server-released", str(operation))
    else:
        held.unlink()
    return {"ok": True, "phase": "slot_release", "details": {"slot": slot, "hold_code": code}}


def run_diagnostic(config, job, slot=1):
    try:
        if job.get("kind") == "sandbox_startup_v1":
            report = sandbox_diagnostics(config)
            worker = report.setdefault("details", {})["worker"] = worker_service_report(config)
            umask = worker.get("umask")
            if report.get("ok") and umask and umask["too_permissive"]:
                # Every attempt would fail the worker's result source owner/mode check.
                report.update(ok=False, phase="worker_umask", error="The worker service runs with umask " + umask["value"] + ", so its slot worktrees are group/world-writable and every attempt fails the result source owner/mode check. Update the receiver or reinstall the worker: its service then runs with UMask=0022.")
        elif job.get("kind") == "receiver_update_v1":
            report = receiver_update(config, job.get("installer_sha256"))
        elif job.get("kind") == "service_restart_v1":
            report = service_restart(config, job.get("force", False), slot)
        elif job.get("kind") == SLOT_RELEASE:
            report = slot_release(config, slot, job.get("slot"), job.get("operation_id"))
        else:
            raise ValueError("This receiver does not support the requested check.")
    except (ValueError, OSError, KeyError, TypeError) as error:
        report = {"ok": False, "phase": "receiver", "error": str(error)[:4096] if type(error) is ValueError or isinstance(error, OSError) else "The receiver could not complete its fixed check."}
    return report


HOLD_CODES = {
    "sandbox_absent", "copy_back_refused", "credential_in_workspace", "journal_inconsistent",
    "journal_unreadable", "prepare_disposition_unknown", "recovery_retry", "local_recovery",
    "launch_closure_pending", "no_sandbox_executor", "prepare_history_conflict",
    "prepare_reconciliation_scope_refused", "recovery_exhausted", "result_scope_absent",
    "sandbox_ambiguous", "sandbox_staging_unproven", "terminal_detach_failed",
    "terminal_retention_journaled", "terminal_retention_pending",
    "result_source_retention_failed", "result_source_workspace_missing", "result_source_workspace_changed",
}
HOLD_EVIDENCE_GAPS = {
    "hold_absent", "slot_state_unavailable", "hold_unreadable", "current_state_missing",
    "current_state_unavailable", "slot_state_changed", "journal_attempt_missing",
    "stopped_receipt_invalid", "allowlisted_hold_code_missing", "hold_attempt_invalid",
    "hold_attempt_missing", "hold_journal_attempt_mismatch", "expected_attempt_mismatch",
    "expected_generation_mismatch", "physical_stop_missing", "stopped_receipt_missing",
    "result_scope_missing", "consistent_recovery_history_missing", "sandbox_executor_missing",
    "exact_output_retention_receipt_missing",
    "unique_sandbox_identity_missing", "sandbox_staging_proof_missing", "journal_format",
    "journal_checksum", "journal_node_mismatch", "journal_inconsistent", "journal_missing",
    "journal_unreadable", "expected_boot_mismatch", "history_scan_limit",
    "ambiguous_attempt_history", "invalid_diagnostic_scope", "profile_unavailable",
    "service_configuration_unavailable", "native_template_unavailable", "node_not_enrolled",
    "node_enrollment_unavailable", "node_identity_mismatch", "recovery_in_progress",
    "recovery_failures_unreadable", "recovery_failures_invalid",
}
HOLD_SCOPE_FIELDS = ("node_id", "boot_id", "slot", "expected_attempt_id", "expected_generation")
HOLD_DIAGNOSIS_FIELDS = (
    "schema_version", "node_id", "slot", "observed_at_ms", "expected_attempt_id",
    "expected_generation", "hold_code", "hold_attempt_id", "journal_attempt",
    "missing_evidence", "recovery_owner",
)
HOLD_JOURNAL_FIELDS = (
    "boot_id", "journal_revision", "attempt_id", "generation", "task_id",
    "physical_stop_recorded", "stopped_receipt_digest", "result_scope_recorded",
    "result_receipt_recorded",
)


def diagnostic_uuid(value):
    return (
        isinstance(value, str)
        and re.fullmatch(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}", value) is not None
        and value != "00000000-0000-0000-0000-000000000000"
    )


def diagnostic_uint(value, minimum=1, maximum=MAX_U64):
    return type(value) is int and minimum <= value <= maximum


def held_slot_scope(job):
    if set(job) != {"kind", "operation_id", *HOLD_SCOPE_FIELDS}:
        return None
    if (
        all(diagnostic_uuid(job[key]) for key in ("operation_id", "node_id", "boot_id", "expected_attempt_id"))
        and diagnostic_uint(job["slot"], maximum=MAX_NODE_SLOTS)
        and diagnostic_uint(job["expected_generation"])
    ):
        return {key: job[key] for key in HOLD_SCOPE_FIELDS}
    return None


def diagnostic_node_id(config, node):
    try:
        enrollment = read_toml(config / f"slots/{node}/worker.toml")
        value = enrollment["node_id"]
        return str(uuid.UUID(value)) if isinstance(value, str) else None
    except (OSError, ValueError, KeyError):
        return None


def held_slot_report(status, diagnosis=None, reason=None):
    details = {"status": status}
    if status == "unavailable":
        details["missing_evidence"] = reason or (
            diagnosis.get("missing_evidence") if diagnosis else None
        ) or "diagnosis_evidence_invalid"
    if diagnosis is not None:
        details["diagnosis"] = diagnosis
    return {"ok": status == "observed", "phase": "held_slot_diagnosis", "details": details}


def project_hold_journal(value):
    evidence = {key: value[key] for key in HOLD_JOURNAL_FIELDS}
    digest = evidence["stopped_receipt_digest"]
    if (
        all(diagnostic_uuid(evidence[key]) for key in ("boot_id", "attempt_id", "task_id"))
        and diagnostic_uint(evidence["journal_revision"], minimum=0)
        and diagnostic_uint(evidence["generation"])
        and all(type(evidence[key]) is bool for key in (
            "physical_stop_recorded", "result_scope_recorded", "result_receipt_recorded",
        ))
        and (digest is None or isinstance(digest, str) and re.fullmatch(r"[0-9a-f]{64}", digest))
    ):
        return evidence
    raise ValueError("Invalid held-slot journal evidence.")


def report_hold_evidence(output, scope):
    value = json.loads(output)
    if type(value["schema_version"]) is not int or value["schema_version"] != 1:
        return held_slot_report("unsupported")
    diagnosis = {key: value[key] for key in HOLD_DIAGNOSIS_FIELDS}
    hold_attempt = diagnosis["hold_attempt_id"]
    code, gap = diagnosis["hold_code"], diagnosis["missing_evidence"]
    if (
        not diagnostic_uint(diagnosis["observed_at_ms"])
        or not diagnostic_uint(diagnosis["slot"], maximum=MAX_NODE_SLOTS)
        or not diagnostic_uint(diagnosis["expected_generation"])
        or any(diagnosis[key] != scope[key] for key in HOLD_SCOPE_FIELDS if key != "boot_id")
        or (code is not None and code not in HOLD_CODES)
        or (gap is not None and gap not in HOLD_EVIDENCE_GAPS)
        or (hold_attempt is not None and not diagnostic_uuid(hold_attempt))
        or diagnosis["recovery_owner"] not in ("aq_owner", "enrolled_worker_owner")
    ):
        return held_slot_report("unavailable")

    if "recovery_failures" in value:
        failures = value["recovery_failures"]
        if (not isinstance(failures, dict)
            or not diagnostic_uint(failures.get("count"), minimum=0, maximum=2**32 - 1)
            or failures.get("last_cause") not in {
                "last_pass_interrupted", "result_source_workspace_missing",
                "result_source_workspace_changed", "source_transport_unconfirmed",
                "source_access_refused", "source_recovery_failed", *HOLD_CODES - {"local_recovery"},
            }):
            return held_slot_report("unavailable", reason="recovery_failures_invalid")
        diagnosis["recovery_failures"] = {key: failures[key] for key in ("count", "last_cause")}
    if "available_slot" in value:
        return report_available_evidence(value["available_slot"], diagnosis, scope)
    journal = diagnosis["journal_attempt"]
    if journal is not None:
        journal = project_hold_journal(journal)
        if journal["boot_id"] != scope["boot_id"]:
            return held_slot_report("stale_boot")
    attempt = scope["expected_attempt_id"]
    if hold_attempt not in (None, attempt) or (journal is not None and journal["attempt_id"] != attempt):
        return held_slot_report("stale_attempt")
    if journal is None:
        # With no journal, only a marker naming this attempt can be returned.
        return held_slot_report(
            "unavailable", diagnosis if hold_attempt == attempt else None,
            reason=gap or "journal_attempt_missing",
        )
    if journal["generation"] != scope["expected_generation"]:
        return held_slot_report("wrong_generation")
    diagnosis["journal_attempt"] = journal
    return held_slot_report("observed", diagnosis)


def report_available_evidence(value, diagnosis, scope):
    fields = ("state", "reason", "launched", "boot_id", "generation", "journal_revision",
              "stop_proof_digest", "reused_by_attempt_id", "inventory_stale")
    evidence = {key: value[key] for key in fields}
    state, reason = evidence["state"], evidence["reason"]
    digest = evidence["stop_proof_digest"]
    if (
        state not in ("stopped", "running", "unknown")
        or (reason is not None and reason not in HOLD_EVIDENCE_GAPS)
        or any(evidence[key] is not None and type(evidence[key]) is not bool
               for key in ("launched", "inventory_stale"))
        or any(evidence[key] is not None and not diagnostic_uuid(evidence[key])
               for key in ("boot_id", "reused_by_attempt_id"))
        or (evidence["generation"] is not None and not diagnostic_uint(evidence["generation"]))
        or (evidence["journal_revision"] is not None and not diagnostic_uint(evidence["journal_revision"], minimum=0))
        or (digest is not None and not (isinstance(digest, str) and re.fullmatch(r"[0-9a-f]{64}", digest)))
        or diagnosis["hold_code"] is not None or diagnosis["hold_attempt_id"] is not None
        or diagnosis["journal_attempt"] is not None
        or diagnosis["missing_evidence"] != reason
        or evidence["reused_by_attempt_id"] == scope["expected_attempt_id"]
    ):
        return held_slot_report("unavailable")
    if state != "unknown" and (
        evidence["boot_id"] != scope["boot_id"]
        or evidence["generation"] != scope["expected_generation"]
        or evidence["journal_revision"] is None or evidence["launched"] is not True
        or reason is not None
        or (state == "stopped" and digest is None)
        or (state == "running" and (digest is not None or evidence["inventory_stale"] is not True))
    ):
        return held_slot_report("unavailable")
    if state == "unknown" and (digest is not None or reason is None):
        return held_slot_report("unavailable")
    diagnosis["available_slot"] = evidence
    return held_slot_report("observed", diagnosis)


def run_hold_command(config, args, worker_fd):
    if worker_fd is not None:
        return pinned_service_command(config, worker_fd, ["diagnose-hold", *args], 10)
    worker = Path.home() / ".local/share/agent-q/runtime/aq-worker"
    return subprocess.run(
        [str(worker), "service", "diagnose-hold", *args],
        env={**os.environ, "XDG_CONFIG_HOME": str(config.parents[2])},
        stdin=subprocess.DEVNULL, capture_output=True, timeout=10,
    )


def diagnose_held_slot(config, scope, node, worker_fd=None):
    """Run the service-owner probe against the installed profile."""
    try:
        profile = checked_profile(read_toml(config / "service.toml")["profile"])
    except (OSError, ValueError, TypeError, KeyError):
        return held_slot_report("unavailable", reason="service_configuration_unavailable")
    if config.parts[-3:] != ("agent-q", "service", profile) or not config.is_absolute():
        return held_slot_report("unavailable", reason="profile_scope_invalid")
    try:
        result = run_hold_command(
            config, ["--profile", profile, "--node", str(node), "--node-id", scope["node_id"],
                     "--slot", str(scope["slot"]), "--expected-attempt-id", scope["expected_attempt_id"],
                     "--expected-generation", str(scope["expected_generation"]),
                     "--expected-boot-id", scope["boot_id"]], worker_fd,
        )
    except subprocess.TimeoutExpired:
        return held_slot_report("unavailable", reason="diagnosis_command_timed_out")
    except (OSError, ValueError, subprocess.SubprocessError):
        return held_slot_report("unavailable", reason="diagnosis_command_unavailable")
    if result.returncode != 0:
        first_line = result.stderr.partition(b"\n")[0]
        if result.returncode == 2 and first_line in (
            b"error: unrecognized subcommand 'diagnose-hold'",
            b"error: unrecognized subcommand 'service'",
        ):
            return held_slot_report("unsupported")
        return held_slot_report("unavailable", reason="diagnosis_command_failed")
    if len(result.stdout) > 4096:
        return held_slot_report("unavailable", reason="diagnosis_output_too_large")
    try:
        return report_hold_evidence(result.stdout, scope)
    except (ValueError, TypeError, KeyError, RecursionError):
        # Configuration, CLI errors and malformed output can contain local paths.
        return held_slot_report("unavailable", reason="diagnosis_output_invalid")


RECOVERY_REFUSALS = {
    "unknown_attempt": "inventory_refused",
    "generation_mismatch": "wrong_generation",
    "boot_mismatch": "stale_boot",
    "slot_reassigned": "slot_occupied",
    "node_scope_mismatch": "stale_node",
    "digest_mismatch": "conflict",
    "outbox_entry_unknown": "inventory_refused",
    "ambiguous_match": "conflict",
}
RECOVERY_STATUSES = {
    "handoff_pending": "handoff_pending",
    "compute_release_held": "release_held",
    "compute_release_unverified": "unavailable",
    "started_lineage_unverified": "started_unverified",
    "started_ack_missing": "started_unverified",
    "receipt_inventory_auth": "inventory_refused",
    "receipt_inventory_invalid_request": "inventory_refused",
    "receipt_inventory_invalid_response": "inventory_refused",
    "central_receipt_missing_after_replay": "inventory_refused",
    "server_evidence_missing": "inventory_refused",
    "receipt_inventory_unsupported": "unsupported",
    "receipt_inventory_backoff": "transport_error",
    "receipt_inventory_transport": "transport_error",
    "recovery_transport_unknown": "transport_error",
    "archived_attempt_missing": "stale_attempt",
    "local_boot_mismatch": "stale_boot",
    "local_generation_mismatch": "wrong_generation",
    "node_identity_conflict": "stale_node",
    "node_not_enrolled": "stale_node",
    "machine_identity_conflict": "invalid_scope",
    "invalid_recovery_binding": "invalid_scope",
    "started_lineage_mismatch": "conflict",
    "history_changed": "conflict",
    "history_path_changed": "conflict",
    "central_stopped_receipt_missing_before_result": "conflict",
    "ambiguous_attempt_history": "conflict",
    "server_evidence_ambiguous": "conflict",
    "outbox_changed": "conflict",
    "result_outbox_changed": "conflict",
    "history_unavailable": "unavailable",
    "history_unreadable": "unavailable",
    "history_scan_limit": "unavailable",
    "delivery_handoff_unverified": "unavailable",
    "profile_unavailable": "unavailable",
    "service_configuration_unavailable": "unavailable",
    "native_template_unavailable": "unavailable",
    "node_enrollment_unavailable": "unavailable",
    "source_retention_fenced": "source_retention_fenced",
    "source_retention_pending": "source_retention_pending",
    "result_source_workspace_missing": "result_source_workspace_missing",
    "result_source_workspace_changed": "result_source_workspace_changed",
    "local_recovery_held": "local_recovery_held",
    "recovery_in_progress": "recovery_in_progress",
    "physical_stop_missing": "physical_stop_missing",
    "launch_evidence_missing": "launch_unverified",
    "stopped_outbox_missing": "stopped_unverified",
    "stopped_ack_missing": "stopped_unverified",
    "result_outbox_missing": "result_outbox_missing",
    "result_ack_missing": "result_ack_missing",
    "result_evidence_missing": "result_evidence_missing",
}


def recovery_report(status, *, refusal=None, replayed=(), release=None, handoff=None):
    return {
        "ok": status in ("recovered", "already_complete"),
        "phase": "receipt_recovery",
        "details": {
            "status": status,
            "refusal": refusal,
            "replayed": {"stopped": "stopped" in replayed, "result": "result" in replayed,
                         "outbox_kinds": list(replayed)},
            "release": release or {"state": "none", "at_ms": None},
            "handoff": handoff or {"state": "none", "report_id": None},
            "inventory_contract": RECEIPT_INVENTORY_CONTRACT,
        },
    }


def project_recovery_report(result, binding):
    if not result.stdout and result.returncode != 0:
        # Some enrollment checks fail before the CLI reaches archived history.
        first_line = result.stderr.partition(b"\n")[0].removeprefix(b"Error: ")
        return recovery_report(RECOVERY_STATUSES.get(first_line.decode(errors="replace"), "unavailable"))
    # A bounded scan can report up to 256 skipped archive paths in the local audit.
    if len(result.stdout) > 256 * 1024:
        return recovery_report("unavailable")
    value = json.loads(result.stdout)
    actual = value["binding"]
    if any(actual[key] != expected or type(actual[key]) is not type(expected)
           for key, expected in binding.items()):
        return recovery_report("invalid_scope")
    replayed, refusal, reason = value["replayed"], value["refusal"], value["reason"]
    if replayed not in ([], ["stopped"], ["result"], ["stopped", "result"]):
        return recovery_report("unavailable")
    release = value["release"]
    if release is not None:
        release = {key: release[key] for key in ("state", "at_ms")}
        if release["state"] not in ("released", "held", "none") or (
            release["at_ms"] is not None and not diagnostic_uint(release["at_ms"], minimum=0)
        ):
            return recovery_report("unavailable")
    handoff = value["handoff"]
    if handoff is not None:
        handoff = {key: handoff[key] for key in ("state", "report_id")}
        if handoff["state"] not in ("delivered", "pending", "none") or (
            (handoff["state"] != "none" or handoff["report_id"] is not None)
            and not diagnostic_uuid(handoff["report_id"])
        ):
            return recovery_report("unavailable")
    if result.returncode == 0:
        if (reason != "verified" or refusal is not None or value["receipts_verified"] is not True
                or not release or release["state"] != "released"
                or not handoff or handoff["state"] != "delivered"):
            return recovery_report("unavailable")
        status = "recovered" if replayed else "already_complete"
    elif refusal is not None:
        status = RECOVERY_REFUSALS[refusal]
    else:
        status = RECOVERY_STATUSES.get(reason, "unavailable")
        if status == "unavailable" and isinstance(reason, str) and reason.endswith("_conflict"):
            status = "conflict"
    return recovery_report(status, refusal=refusal, replayed=replayed, release=release, handoff=handoff)


def pinned_service_command(config, worker_fd, args, timeout):
    return subprocess.run(
        [f"/proc/self/fd/{worker_fd}", "service", *args],
        env={**os.environ, "XDG_CONFIG_HOME": str(config.parents[2])},
        stdin=subprocess.DEVNULL, capture_output=True, timeout=timeout, pass_fds=(worker_fd,),
    )


def recovery_capable(config, worker_fd):
    try:
        features = pinned_service_command(config, worker_fd, ["receipt-recovery-contract", "--features"], 5)
        if features.returncode == 0 and features.stdout == (
            RECEIPT_INVENTORY_CONTRACT + "\n" + RECOVERY_ACK + "\n"
        ).encode():
            return RECOVERY_ACK
        result = pinned_service_command(config, worker_fd, ["receipt-recovery-contract"], 5)
        return result.returncode == 0 and result.stdout == (RECEIPT_INVENTORY_CONTRACT + "\n").encode()
    except (OSError, subprocess.SubprocessError):
        return False


def run_receipt_recovery(config, profile, machine_key, node, worker_fd, scope):
    binding = {
        "machine_key": machine_key, "node_id": scope["node_id"], "boot_id": scope["boot_id"],
        "slot": scope["slot"], "generation": scope["expected_generation"],
        "attempt_id": scope["expected_attempt_id"],
    }
    result = pinned_service_command(config, worker_fd, [
        "recover-receipts", "--profile", profile, "--node", str(node), "--machine-key", machine_key,
        "--node-id", binding["node_id"], "--boot-id", binding["boot_id"], "--slot", str(binding["slot"]),
        "--generation", str(binding["generation"]), "--attempt-id", binding["attempt_id"],
    ], 100)
    if result.returncode < 0:
        # An interrupted invocation has no terminal report. On redelivery the
        # CLI checks central receipts again before replaying either outbox.
        raise ValueError("Receipt recovery was interrupted.")
    try:
        return project_recovery_report(result, binding)
    except (ValueError, TypeError, KeyError, RecursionError):
        return recovery_report("unavailable")


def receipt_recovery_report(config, job, operation, node, worker_fd):
    scope = held_slot_scope(job)
    if scope is None:
        return recovery_report("invalid_scope")
    service = read_toml(config / "service.toml")
    profile = checked_profile(service["profile"])
    machine_key = service.get("machine_key")
    if config.parts[-3:] != ("agent-q", "service", profile) or not (
        isinstance(machine_key, str) and re.fullmatch(r"[a-z0-9][a-z0-9-]{0,62}", machine_key)
    ):
        return recovery_report("unavailable")
    scope = {**scope, "machine_key": machine_key}
    directory = config / "receipt-recovery-operations"
    directory.mkdir(mode=0o700, exist_ok=True)
    # Both receiver entry points share the same receipt store and lock. Hold the
    # lock through execution and persistence so overlapping polls cannot replay.
    fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX)
        receipt = directory / f"{operation}.json"
        prior = json.loads(receipt.read_text()) if receipt.exists() else None
        if prior is not None and prior["scope"] != scope:
            return recovery_report("invalid_scope")
        node_id = diagnostic_node_id(config, node)
        if node_id != scope["node_id"]:
            return recovery_report("stale_node" if node_id else "unavailable")
        if prior is not None:
            return prior["report"]
        if job["kind"] == CACHED_RECOVERY:
            return recovery_report("unavailable")
        report = run_receipt_recovery(config, profile, machine_key, node, worker_fd, scope)
        atomic_text(receipt, json.dumps({"scope": scope, "report": report}), durable=True)
        parent_fd = os.open(config, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(parent_fd)
        finally:
            os.close(parent_fd)
        return report
    finally:
        os.close(fd)


def sync_diagnostics_slot(package, config, slot):
    try:
        profile = checked_profile(read_toml(config / "service.toml")["profile"])
        if not config.is_absolute() or config.parts[-3:] != ("agent-q", "service", profile):
            raise ValueError("Use the enrolled profile's configuration directory.")
        worker_fd = open_service_worker(config, profile)
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError):
        worker_fd = None
    try:
        recovery = worker_fd is not None and recovery_capable(config, worker_fd)
        if recovery:
            sync_diagnostic(config, slot, lambda body: diagnostic_request(config, body, slot, receipt_recovery=recovery),
                            recovery_worker_fd=worker_fd)
        else:
            sync_diagnostic(config, slot, lambda body: diagnostic_request(config, body, slot))
    finally:
        if worker_fd is not None:
            os.close(worker_fd)


def sync_diagnostic(config, slot, request, worker_fd=None, *, recovery_worker_fd=None):
    job = request({})
    if not isinstance(job, dict):
        raise ValueError("Invalid diagnostic job.")
    operation = job.get("operation_id")
    if not operation:
        return
    local = worker_fd is not None
    kinds = LOCAL_RECEIVER_KINDS if local else HOSTED_RECEIVER_KINDS
    if recovery_worker_fd is not None:
        kinds += (RECEIPT_RECOVERY, CACHED_RECOVERY)
    if job.get("kind") not in kinds:
        # Legacy servers claim during the poll, before exposing the kind. Never
        # acknowledge or cache an unsupported delivery, including an old receipt.
        # The server must filter by this receiver's advertised kinds before claiming.
        raise ValueError("Unsupported diagnostic delivery; receiver capability filtering is required on the server.")
    if not isinstance(operation, str):
        raise ValueError("Invalid diagnostic operation ID.")
    operation = str(uuid.UUID(operation))
    if job["kind"] in (RECEIPT_RECOVERY, CACHED_RECOVERY):
        report = receipt_recovery_report(config, job, operation, slot, recovery_worker_fd)
        request({"operation_id": operation, "report": report})
        return
    receipt_prefix = "hold-diagnostic" if local else "diagnostic"
    receipt = config / f"{receipt_prefix}-receipt-{slot}.json"
    prior = json.loads(receipt.read_text()) if receipt.exists() else {}
    duplicate = prior.get("operation_id") == operation
    held_slot = job.get("kind") == HELD_SLOT_DIAGNOSIS
    scope = held_slot_scope(job) if held_slot else None
    # Recheck the enrollment before replaying a receipt in case this local node
    # number has since been enrolled under another identity.
    node_id = diagnostic_node_id(config, slot) if scope is not None else None
    if (held_slot and scope is None) or (duplicate and prior.get("held_slot_scope") != scope):
        report = held_slot_report("invalid_scope")
    elif scope is not None and node_id != scope["node_id"]:
        report = held_slot_report("stale_node" if node_id else "unavailable", reason="node_enrollment_unavailable")
    elif duplicate:
        report = prior["report"]
        if held_slot and report.get("details", {}).get("status") == "unavailable":
            details = report["details"]
            if not details.get("missing_evidence"):
                report = held_slot_report(
                    "unavailable", details.get("diagnosis"), reason="legacy_diagnosis_unavailable",
                )
    else:
        if held_slot:
            report = diagnose_held_slot(config, scope, slot, worker_fd)
        else:
            report = run_diagnostic(config, job, slot)
        record = {"operation_id": operation, "report": report}
        if held_slot:
            record["held_slot_scope"] = scope
        atomic_text(receipt, json.dumps(record))
    request({"operation_id": operation, "report": report})


def supported_login_material(material):
    return isinstance(material, str) and 0 < len(material.encode()) <= 65536


def validated_claude_login(logins):
    if not isinstance(logins, list) or len(logins) != 1:
        raise ValueError("Invalid login delivery.")
    provider, material = logins[0]["provider"], logins[0]["material"]
    if provider != "anthropic" or not supported_login_material(material):
        raise ValueError("Invalid login delivery.")
    if not all(33 <= ord(c) <= 126 for c in material):
        raise ValueError("Invalid Claude subscription login.")
    return material


def install_claude_login(config, material):
    private = config / "provider-auth"
    if private.is_symlink():
        raise ValueError("The private login directory must not be a link.")
    private.mkdir(mode=0o700, exist_ok=True)
    private.chmod(0o700)
    target = private / "claude-token"
    new_provider = not target.exists()
    atomic_text(target, material)
    return target, new_provider


def configure_login_path(package, config, claude):
    service = config / "service.toml"
    previous = service.read_text()
    contents = previous
    current = tomllib.loads(contents)
    metadata = json.loads((package / "bootstrap.json").read_text())
    if "manual" not in current:
        settings = json.loads((config / "login-sync.json").read_text())
        contents = contents.rstrip() + manual_settings(package, settings["podman"], node_count(current), claude)
    else:
        contents = set_toml_value(contents, "manual", "claude_token_file", claude)
    if contents != previous:
        atomic_text(service, contents)
    return contents != previous


def apply_logins(package, config, logins):
    """Installs the Claude token file. A Codex login is never delivered to a machine: each
    Codex agent leases AQ's saved login from the server and writes a refreshed one back."""
    material = validated_claude_login(logins)
    target, new_provider = install_claude_login(config, material)
    changed = configure_login_path(package, config, str(target))
    return changed or new_provider


def enrolled_slots(config):
    state = None
    try:
        state = read_toml(config / "service.toml")
        count = node_count(state)
        if type(count) is not int or not 1 <= count <= 8:
            raise ValueError("Invalid node count")
        slots = list(range(1, count + 1))
    except (ValueError, OSError, KeyError):
        # Control traffic must survive the broken configuration it diagnoses.
        slots = [slot for slot in range(1, 9) if (config / f"slots/{slot}/worker.toml").is_file()]
    return state, slots


def poll_slots(package, config, slots):
    failed = False
    for slot in slots:
        for receive in (sync_slot, sync_diagnostics_slot):
            try:
                receive(package, config, slot)
            except (OSError, ValueError, KeyError, subprocess.SubprocessError, http.client.HTTPException):
                # One failing function/node must not prevent other requests.
                failed = True
    return failed


def sync_logins(package, config):
    state, slots = enrolled_slots(config)
    try:
        repair_native_files(config)
    except (OSError, ValueError, KeyError, TypeError):
        pass
    failed = poll_slots(package, config, slots)
    # A broken attempt relay must not block repair of the independent host shell.
    if state is not None:
        try:
            ensure_terminal_relay(package, config)
        except (OSError, ValueError, KeyError, subprocess.SubprocessError):
            failed = True
        try:
            ensure_host_terminal(config)
        except (OSError, ValueError, KeyError, subprocess.SubprocessError):
            failed = True
    if failed:
        raise ValueError("Worker controls are waiting or need attention. Check this worker in the dashboard.")


def allowed_companion(member):
    return member.isfile() and 0 < member.size <= 268435456


def host_bundle_files(archive, destination):
    """Extract only regular, bounded companion files from a verified bundle."""
    allowed = {"aq-worker", "tmux", "tmux-libs/libtinfo.so.6"}
    found = set()
    with tarfile.open(archive, "r:gz") as bundle:
        for member in bundle:
            if member.name not in allowed:
                continue
            if member.name in found or not allowed_companion(member):
                raise ValueError("Invalid host terminal companion file.")
            found.add(member.name)
            target = destination / member.name
            target.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
            with bundle.extractfile(member) as source, target.open("xb") as output:
                shutil.copyfileobj(source, output)
            target.chmod(0o700 if member.name in {"aq-worker", "tmux"} else 0o600)
    if not {"aq-worker", "tmux"}.issubset(found):
        raise ValueError("Host terminal companion is missing from the pinned bundle.")


def enable_relay(target, unit, name, worker=None):
    changed = not target.exists() or target.read_text() != unit
    if changed:
        atomic_text(target, unit)
        subprocess.run(["systemctl", "--user", "daemon-reload"], check=True, capture_output=True, timeout=15)
    active = (
        subprocess.run(
            ["systemctl", "--user", "is-active", "--quiet", name], capture_output=True, timeout=15
        ).returncode
        == 0
    )
    if not changed and active and worker is not None and relay_process(name, worker) == "stale":
        # Recover a missed restart, even when the unit file is already up to date.
        changed = True
    if changed or not active:
        subprocess.run(["systemctl", "--user", "enable", name], check=True, capture_output=True, timeout=15)
        subprocess.run(
            ["systemctl", "--user", "restart" if changed else "start", name],
            check=True,
            capture_output=True,
            timeout=20,
        )


def checked_profile(profile):
    if not re.fullmatch(r"[a-z0-9][a-z0-9-]{0,31}", profile):
        raise ValueError("Invalid worker profile.")
    return profile


def plain_https_origin(origin):
    parsed = urlsplit(origin)
    return (
        parsed.scheme == "https"
        and parsed.path in ("", "/")
        and not any((parsed.username, parsed.password, parsed.query, parsed.fragment))
    )


def enrolled_host_origin(config):
    marker = json.loads((config / "hosted-install.json").read_text())
    origin = marker["origin"]
    if not plain_https_origin(origin):
        raise ValueError("Host terminal bundle needs the enrolled HTTPS origin.")
    enrollment = read_toml(config / "slots/1/worker.toml")
    if enrollment["server_url"].rstrip("/") != origin.rstrip("/"):
        raise ValueError("Host terminal bundle origin differs from the enrollment.")
    return origin


def download_host_bundle(origin, digest, archive):
    checksum, size = hashlib.sha256(), 0
    with urllib.request.build_opener(NoRedirect()).open(origin.rstrip("/") + "/install/" + digest + ".tar.gz", timeout=30) as response, archive.open("xb") as output:
        while chunk := response.read(1048576):
            size += len(chunk)
            if size > 536870912:
                raise ValueError("Host terminal bundle exceeded its bound.")
            checksum.update(chunk)
            output.write(chunk)
    if checksum.hexdigest() != digest:
        raise ValueError("Host terminal bundle checksum did not match.")


def host_terminal_runtime(state, origin, digest):
    parent = Path(state["state_root"]) / "host-terminal-runtime"
    parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    package = parent / digest
    if not package.is_dir():
        with tempfile.TemporaryDirectory(dir=parent) as temporary:
            temporary = Path(temporary)
            archive = temporary / "bundle.tar.gz"
            download_host_bundle(origin, digest, archive)
            extracted = temporary / "runtime"
            extracted.mkdir(mode=0o700)
            host_bundle_files(archive, extracted)
            extracted.rename(package)
    return package


def systemd_argument(value):
    return '"' + str(value).replace("%", "%%").replace("\\", "\\\\").replace('"', '\\"') + '"'


def ensure_host_terminal(config):
    digest = HOST_BUNDLE_SHA256
    if not re.fullmatch(r"[a-f0-9]{64}", digest):
        return  # source/unpackaged receiver, including local fixtures
    state = read_toml(config / "service.toml")
    profile = checked_profile(state["profile"])
    origin = enrolled_host_origin(config)
    package = host_terminal_runtime(state, origin, digest)
    root = Path(os.environ.get("XDG_CONFIG_HOME", str(Path.home() / ".config"))) / "systemd/user"
    root.mkdir(parents=True, exist_ok=True)
    command = " ".join(systemd_argument(value) for value in (package / "aq-worker", "host-terminal-relay", "--service-config", config / "service.toml"))
    name = "aq-host-terminal-" + profile + ".service"
    target = root / name
    unit = "[Unit]\nDescription=AQ worker host terminal (" + profile + ")\n[Service]\nType=simple\nUMask=0077\nExecStart=" + command + "\nRestart=always\nRestartSec=2\nTimeoutStopSec=15\nKillMode=mixed\n[Install]\nWantedBy=default.target\n"
    enable_relay(target, unit, name)


def terminal_bundle(config):
    # The login timer can still name its first package. The receiver commits
    # this digest after replacing the runtime and template on a successful update.
    marker = json.loads((config / "hosted-install.json").read_text())
    return bundle_directory(marker.get("bundle_sha256") if isinstance(marker, dict) else None)


def relay_process(name, worker):
    """Only compare the process executable. Never read terminal bytes or arguments."""
    result = subprocess.run(["systemctl", "--user", "show", name, "--property=MainPID", "--value"],
                            capture_output=True, text=True, timeout=10)
    pid = result.stdout.strip()
    if result.returncode or not pid.isdecimal():
        return "unknown"
    if int(pid) <= 1:
        return "inactive"
    try:
        return "current" if worker.samefile(Path("/proc") / pid / "exe") else "stale"
    except OSError:
        return "unknown"


def terminal_relay_report(config):
    try:
        profile = checked_profile(config.name)
        return relay_process("aq-terminal-relay-" + profile + ".service", terminal_bundle(config) / "aq-worker")
    except (OSError, ValueError, subprocess.SubprocessError):
        return "unknown"


def ensure_terminal_relay(package, config):
    state = read_toml(config / "service.toml")
    # Queued attempts use the same companion without requiring a manual login.
    if not state.get("manual") and not state.get("native_template"):
        return
    profile = checked_profile(state["profile"])
    if (config / "hosted-install.json").exists():
        package = terminal_bundle(config)
    worker = package / "aq-worker"
    if package.is_symlink() or worker.is_symlink() or not worker.is_file() or not os.access(worker, os.X_OK):
        raise ValueError("The installed worker terminal runtime is missing.")
    if state.get("manual"):
        (Path(state["state_root"]) / "manual-agents").mkdir(parents=True, mode=0o700, exist_ok=True)
    root = Path(os.environ.get("XDG_CONFIG_HOME", str(Path.home() / ".config"))) / "systemd/user"
    root.mkdir(parents=True, exist_ok=True)
    name = "aq-terminal-relay-" + profile + ".service"
    target = root / name
    command = " ".join(systemd_argument(value) for value in (worker, "terminal-relay", "--service-config", config / "service.toml"))
    unit = "[Unit]\nDescription=AQ interactive terminal transport (" + profile + ")\nAfter=aq-node@" + profile + ".service\n[Service]\nType=simple\nUMask=0077\nExecStart=" + command + "\nRestart=always\nRestartSec=2\nTimeoutStopSec=10\nKillMode=mixed\n[Install]\nWantedBy=default.target\n"
    enable_relay(target, unit, name, worker)


def sync_slot(package, config, slot):
    response = login_request(config, {}, slot)
    generation = response.get("generation")
    if not generation:
        return
    import uuid
    generation = str(uuid.UUID(generation))
    receipt = config / f"login-receipt-{slot}.json"
    prior = json.loads(receipt.read_text()) if receipt.exists() else {}
    if prior.get("generation") != generation or not prior.get("applied"):
        try:
            changed = apply_logins(package, config, response["logins"])
            # Files at the same configured path are read for every new agent; only new
            # provider capabilities/configuration require a service restart.
            state = read_toml(config / "service.toml")
            if changed or prior.get("restart_pending"):
                atomic_text(receipt, json.dumps({"generation": generation, "restart_pending": True}))
                subprocess.run(["systemctl", "--user", "restart", "aq-node@" + state["profile"] + ".service"], check=True, timeout=65, capture_output=True)
            atomic_text(receipt, json.dumps({"generation": generation, "applied": True}))
        except Exception:
            login_request(config, {"generation": generation, "applied": False}, slot)
            raise ValueError("Login installation failed. Check the worker configuration and retry Push Claude token.") from None
    login_request(config, {"generation": generation, "applied": True}, slot)



def report_upgrade_failure(config, message):
    try:
        job = diagnostic_request(config, {}, advertise=False)
        if job.get("operation_id") and job.get("kind") not in (HELD_SLOT_DIAGNOSIS, RECEIPT_RECOVERY, CACHED_RECOVERY):
            diagnostic_request(config, {"operation_id": job["operation_id"], "report": {"ok": False, "phase": "controls_upgrade", "error": message}}, advertise=False)
    except (ValueError, OSError, KeyError):
        pass


def upgrade_controls(config, origin):
    """Upgrade an already connected receiver without reinstalling its runtime."""
    profile = checked_profile(config.name)
    try:
        marker = json.loads((config / "hosted-install.json").read_text())
        slot = read_toml(config / "slots/1/worker.toml")
        if marker["origin"] != origin or slot["server_url"] != origin:
            raise ValueError("This worker belongs to another server.")
        target = config / "login-sync.py"
        if not owned_file(target):
            raise ValueError("The installed AQ control receiver was not found for this profile.")
        atomic_text(target, Path(__file__).read_text())
        subprocess.run(["systemctl", "--user", "restart", "aq-login-sync-" + profile + ".timer"], check=True, timeout=20, capture_output=True)
        subprocess.run(["systemctl", "--user", "start", "--no-block", "aq-login-sync-" + profile + ".service"], check=True, timeout=20, capture_output=True)
    except (ValueError, OSError, KeyError, subprocess.SubprocessError) as error:
        # Bootstrap may fail before its timer is running. Return its own fixed
        # setup diagnostic over the existing enrollment whenever possible.
        message = str(error)[:4096] if type(error) is ValueError or isinstance(error, OSError) else "The AQ control service could not be started."
        report_upgrade_failure(config, message)
        raise ValueError(message) from None
    print("Worker controls updated. AQ will collect the queued diagnostic directly.")


def local_hold_profile(config):
    state = read_toml(config / "service.toml")
    profile = checked_profile(state["profile"])
    count = node_count(state)
    if not config.is_absolute() or config.parts[-3:] != ("agent-q", "service", profile):
        raise ValueError("Use the enrolled profile's absolute configuration directory.")
    if type(count) is not int or not 1 <= count <= 8:
        raise ValueError("Invalid enrolled node count.")
    if (config / "hosted-install.json").exists():
        raise ValueError("Use the hosted control receiver for this profile.")
    return profile, range(1, count + 1)


def open_service_worker(config, profile):
    shown = service_started(f"aq-node@{profile}.service")
    pid = shown["main_pid"]
    if shown["active"] != "active" or not re.fullmatch(r"[1-9][0-9]*", pid):
        raise ValueError("The enrolled worker service must be running.")
    process = os.open(f"/proc/{pid}", os.O_PATH | os.O_DIRECTORY)
    try:
        with os.fdopen(os.open("cmdline", os.O_RDONLY, dir_fd=process), "rb") as cmdline:
            command = cmdline.read(65537)
        argv = command.removesuffix(b"\0").split(b"\0") if command.endswith(b"\0") else []
        if len(argv) == 4 and argv[1:3] == [b"run", b"--service-config"]:
            service_config = argv[3]
        elif len(argv) == 3 and argv[1] == b"run" and argv[2].startswith(b"--service-config="):
            service_config = argv[2].split(b"=", 1)[1]
        else:
            raise ValueError("The running worker does not identify this service profile.")
        path = Path(os.fsdecode(service_config))
        if not path.is_absolute() or path.name != "service.toml" or path.parent.resolve() != config.resolve():
            raise ValueError("The running worker uses a different service configuration.")
        # Pin the running executable even if an on-disk update has replaced its pathname.
        return os.open("exe", os.O_PATH, dir_fd=process)
    finally:
        os.close(process)


def supported_service_worker(config, profile):
    worker_fd = open_service_worker(config, profile)
    try:
        if run_hold_command(config, ["--help"], worker_fd).returncode:
            raise ValueError("The running worker does not support held-slot diagnosis.")
        return worker_fd
    except (OSError, ValueError, subprocess.SubprocessError):
        os.close(worker_fd)
        raise


def sync_hold_receiver(config):
    profile, slots = local_hold_profile(config)
    worker_fd = supported_service_worker(config, profile)
    failed = False
    try:
        recovery = recovery_capable(config, worker_fd)
        for slot in slots:
            try:
                enrollment = read_toml(config / f"slots/{slot}/worker.toml")
                origin = enrollment["server_url"]
                if isinstance(origin, str):
                    origin = origin.removesuffix("/")

                def request(body):
                    return enrolled_request(enrollment, origin, body, DIAGNOSTICS_ENDPOINT,
                                            announce_receiver=True,
                                            local_diagnostics=True,
                                            receipt_recovery=recovery)

                sync_diagnostic(config, slot, request, worker_fd,
                                recovery_worker_fd=worker_fd if recovery else None)
            except (OSError, ValueError, KeyError, subprocess.SubprocessError, http.client.HTTPException):
                failed = True
    finally:
        os.close(worker_fd)
    if failed:
        raise ValueError("Held-slot diagnostic delivery failed for an enrolled node.")


def install_hold_receiver(config):
    profile, _ = local_hold_profile(config)
    os.close(supported_service_worker(config, profile))
    helper = config / "hold-diagnostic.py"
    atomic_text(helper, Path(__file__).read_text())
    unit_root = Path(os.environ.get("XDG_CONFIG_HOME") or Path.home() / ".config") / "systemd/user"
    unit_root.mkdir(parents=True, exist_ok=True)
    name = f"aq-hold-diagnostic-{profile}"
    command = " ".join(systemd_argument(value) for value in (sys.executable, helper, "sync-hold-receiver", config))
    atomic_text(unit_root / (name + ".service"),
                "[Unit]\nDescription=AQ held-slot diagnostic receiver\n"
                "[Service]\nType=oneshot\nUMask=0077\nExecStart=:" + command + "\nTimeoutStartSec=300\n")
    atomic_text(unit_root / (name + ".timer"),
                "[Unit]\nDescription=Poll AQ for held-slot diagnoses\n"
                "[Timer]\nOnActiveSec=5s\nOnUnitInactiveSec=10s\nAccuracySec=1s\n"
                "[Install]\nWantedBy=timers.target\n")
    for args in (["daemon-reload"], ["enable", "--now", name + ".timer"],
                 ["start", "--no-block", name + ".service"]):
        subprocess.run(["systemctl", "--user", *args], check=True, timeout=15, capture_output=True)


def install_sync(package, config):
    state = read_toml(config / "service.toml")
    profile = checked_profile(state["profile"])
    settings = {"podman": str(Path.home() / ".local/opt/aq-sandbox-podman/podman-linux-amd64/usr/local/bin/podman")}
    atomic_text(config / "login-sync.json", json.dumps(settings))
    helper = config / "login-sync.py"
    if Path(__file__).resolve() != helper.resolve():
        atomic_text(helper, Path(__file__).read_text())
    unit_root = Path(os.environ.get("XDG_CONFIG_HOME", str(Path.home() / ".config"))) / "systemd/user"
    unit_root.mkdir(parents=True, exist_ok=True)
    # systemd specifiers and quoting are escaped independently of shell syntax.
    command = " ".join(systemd_argument(v) for v in (sys.executable, helper, "sync", package, config))
    name = "aq-login-sync-" + profile
    atomic_text(unit_root / (name + ".service"), "[Unit]\nDescription=AQ worker login delivery\n[Service]\nType=oneshot\nUMask=0077\nExecStart=" + command + "\nTimeoutStartSec=240\n")
    atomic_text(unit_root / (name + ".timer"), "[Unit]\nDescription=Receive AQ logins for " + profile + "\n[Timer]\nOnBootSec=5\nOnUnitInactiveSec=10\n[Install]\nWantedBy=timers.target\n")
    subprocess.run(["systemctl", "--user", "daemon-reload"], check=True, timeout=15, capture_output=True)
    subprocess.run(["systemctl", "--user", "enable", "--now", name + ".timer"], check=True, timeout=15, capture_output=True)


def main():
    mode, package, *args = sys.argv[1:]
    package = Path(package)
    if mode == "prepare":
        work, origin, socket, config, digest = args
        prepare(package, Path(work), origin, Path(socket), Path(config), digest)
    elif mode == "configure":
        config, origin, podman, slots, digest, *claude_token = args
        configure(package, Path(config), origin, Path(podman), int(slots), digest, *map(Path, claude_token[:1]))
    elif mode == "inventory-clock":
        print(inventory_status(Path(args[0]))["server_time_ms"])
    elif mode == "wait-inventory":
        wait_for_inventory(Path(args[0]), int(args[1]))
    elif mode == "preflight":
        sandbox_preflight(package, Path(args[0]), Path(args[1]))
    elif mode == "upgrade-controls":
        upgrade_controls(Path(args[0]), args[1])
    elif mode == "install-sync":
        install_sync(package, Path(args[0]))
    elif mode == "sync":
        sync_logins(package, Path(args[0]))
    elif mode == "install-hold-receiver":
        install_hold_receiver(package)
    elif mode == "sync-hold-receiver":
        sync_hold_receiver(package)
    else:
        raise ValueError("Unknown worker install configuration step.")


if __name__ == "__main__":
    try:
        main()
    except (ValueError, KeyError, OSError, subprocess.SubprocessError) as error:
        # TOML parse errors may contain fragments of a credential-bearing file.
        print("Worker configuration failed. " + (str(error) if type(error) is ValueError else "Check the local AQ profile and bundle."), file=sys.stderr)
        sys.exit(2)
