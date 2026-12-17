#!/usr/bin/env bash
# One-script install of the aq-worker systemd user service (spec 0007 section 7.3).
# Linux and WSL2 only. The single-use enrollment code (and the Access client id and
# secret with --cf-service-token) is read by `aq-worker service enroll` itself from the
# terminal or from stdin; this script never reads, stores or forwards a secret in argv.
set -euo pipefail

usage() {
  cat >&2 <<'USAGE'
usage: aq-install.sh --server URL --bundle DIR [--profile NAME=local] [--nodes N=1] [--name NAME]
                     [--machine-key KEY] [--cf-service-token]
                     [--native-template FILE=DIR/native.json]
                     [--sandbox-bundle podman-linux-amd64.tar.gz] [--reconfigure] [--defer-start]
USAGE
  exit 2
}

KEY_GIVEN=0 RECONFIGURE=0 DEFER_START=0
SERVER="" BUNDLE="" PROFILE="local" NODES="1" NAME="" MACHINE_KEY="" CF=0
TEMPLATE="" SANDBOX_BUNDLE=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --cf-service-token) CF=1; shift; continue ;;
    --reconfigure) RECONFIGURE=1; shift; continue ;;
    --defer-start) DEFER_START=1; shift; continue ;;
    --server|--bundle|--profile|--nodes|--slots|--name|--machine-key|--native-template|\
    --sandbox-bundle)
      [[ $# -ge 2 ]] || usage ;;
    *) usage ;;
  esac
  case "$1" in
    --server) SERVER="$2" ;;
    --bundle) BUNDLE="$2" ;;
    --profile) PROFILE="$2" ;;
    --nodes|--slots) NODES="$2" ;;
    --name) NAME="$2" ;;
    --machine-key) MACHINE_KEY="$2"; KEY_GIVEN=1 ;;
    --native-template) TEMPLATE="$2" ;;
    --sandbox-bundle) SANDBOX_BUNDLE="$2" ;;
  esac
  shift 2
done
[[ -n "$SERVER" && -n "$BUNDLE" ]] || usage
[[ -d "$BUNDLE" ]] || { echo "bundle directory $BUNDLE not found." >&2; exit 2; }
[[ "$NODES" =~ ^[0-9]+$ ]] || { echo "--nodes must be a number." >&2; exit 2; }
# The service config's rule (aq-node-service valid_profile).
[[ "$PROFILE" =~ ^[a-z0-9][a-z0-9-]{0,31}$ ]] || { echo "invalid --profile: lower-case letters, digits and '-', at most 32 characters." >&2; exit 2; }
TEMPLATE="${TEMPLATE:-$BUNDLE/native.json}"

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
INSTALL_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SANDBOX_DIR="${AQ_SANDBOX_DAEMON_DIR:-$ROOT/scripts/sandbox-daemon}"
RUNTIME_DIR="$HOME/.local/share/agent-q/runtime"
USER_NAME="${USER:-$(id -un)}"
LINK="$HOME/.local/bin/aq-worker"
PROFILE_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/agent-q/service/$PROFILE"

# 1. Preflight.
if [[ "$(uname -s)" != "Linux" ]]; then
  echo "Only Linux and WSL2 are supported." >&2
  exit 2
fi
if [[ "$KEY_GIVEN" == 1 && ! "$MACHINE_KEY" =~ ^[a-z0-9][a-z0-9-]{0,62}$ ]]; then
  echo "invalid --machine-key: use lower-case letters, digits and '-', at most 63 characters, starting with a letter or digit." >&2
  exit 2
fi
OSRELEASE="${AQ_OSRELEASE_FILE:-/proc/sys/kernel/osrelease}"
IS_WSL=0
if [[ -r "$OSRELEASE" ]] && grep -qi microsoft "$OSRELEASE"; then IS_WSL=1; fi
PID1="$(tr -d ' \n' < "${AQ_PROC1_COMM_FILE:-/proc/1/comm}" 2>/dev/null || true)"
if [[ "$IS_WSL" == 1 && "$PID1" != "systemd" ]]; then
  cat >&2 <<'WSL'
systemd is not running in this WSL distro. Put this in /etc/wsl.conf:

  [boot]
  systemd=true

then run `wsl --shutdown` once from Windows and start the distro again.
WSL
  exit 3
fi
systemctl --user show-environment >/dev/null || {
  echo "The systemd user manager is not available (systemctl --user show-environment failed)." >&2
  exit 3
}
if [[ ( -e "$LINK" || -L "$LINK" ) && "$(readlink "$LINK" || true)" != "$RUNTIME_DIR/aq-worker" ]]; then
  echo "$LINK exists and is not the link this script installs; move it away and run again." >&2
  exit 2
fi
# A container worker (aq-worker-ctl) on this machine competes with the service
# this script installs, and updating the service does not replace it: it would
# keep answering for the machine with its own, older worker. Turn it off. Its
# configuration and enrollment are kept, and `systemctl --user enable --now
# UNIT` turns it back on.
while read -r unit _; do
  [[ "$unit" == aq-worker@*.service ]] || continue
  echo "Turning off the container worker $unit: the worker service installed here replaces it. Its configuration is kept; turn it back on with: systemctl --user enable --now $unit"
  systemctl --user disable --now "$unit"
done < <(systemctl --user list-units --type=service --state=active --no-legend --plain 'aq-worker@*.service' 2>/dev/null || true)

# Configure boot startup before consuming an enrollment code. Keep installer
# stdin for enrollment; loginctl/sudo must not read a piped code or Access token.
if [[ "$IS_WSL" == 1 ]]; then
  WINDOWS_AUTOSTART="$INSTALL_DIR/aq-wsl-autostart.ps1"
  [[ -f "$WINDOWS_AUTOSTART" ]] || WINDOWS_AUTOSTART="$ROOT/packaging/windows/aq-wsl-autostart.ps1"
  if [[ ! -f "$WINDOWS_AUTOSTART" || -z "${WSL_DISTRO_NAME:-}" ]] || \
      ! command -v powershell.exe >/dev/null || ! command -v wslpath >/dev/null; then
    echo "Windows autostart requires PowerShell interop, WSL_DISTRO_NAME and the bundled aq-wsl-autostart.ps1. Enable WSL interop and rerun the installer." >&2
    exit 3
  fi
fi
if [[ "$(loginctl show-user "$USER_NAME" -p Linger --value 2>/dev/null || true)" != yes ]]; then
  if ! loginctl enable-linger "$USER_NAME" </dev/null; then
    if ! command -v sudo >/dev/null || ! sudo loginctl enable-linger "$USER_NAME" </dev/null; then
      echo "Could not enable boot startup. Run 'sudo loginctl enable-linger $USER_NAME', then rerun the installer." >&2
      exit 3
    fi
  fi
  if [[ "$(loginctl show-user "$USER_NAME" -p Linger --value 2>/dev/null || true)" != yes ]]; then
    echo "Linger is still disabled; boot startup was not configured. Enable it and rerun the installer." >&2
    exit 3
  fi
fi
if [[ "$IS_WSL" == 1 ]]; then
  # A Windows drive working directory avoids WSL interop failures from a UNC
  # working directory. Pass paths and distro as arguments, never shell code.
  WINDOWS_SCRIPT="$(wslpath -w "$WINDOWS_AUTOSTART")"
  WINDOWS_CWD="$(wslpath -u "C:\\")"
  if ! (cd "$WINDOWS_CWD" && powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass \
      -File "$WINDOWS_SCRIPT" -Distro "$WSL_DISTRO_NAME" -StartNow -NoDockerDesktop </dev/null); then
    echo "Windows autostart could not be configured. Fix the error above and rerun the installer; no enrollment code has been consumed." >&2
    exit 3
  fi
  echo "Automatic startup configured: the worker starts when this WSL distro boots, and Windows starts the distro at sign-in."
else
  echo "Automatic startup configured: the worker starts at boot without a login session."
fi

# 2. Sandbox runtime.
if [[ ! -S "${XDG_RUNTIME_DIR:-/nonexistent}/aq-sandbox/podman.sock" ]]; then
  if [[ -n "$SANDBOX_BUNDLE" ]]; then
    "$SANDBOX_DIR/aq-sandbox-podman.sh" install "$SANDBOX_BUNDLE"
    install -D -m 0755 "$SANDBOX_DIR/aq-sandbox-podman.sh" "$HOME/.local/bin/aq-sandbox-podman.sh"
    install -D -m 0644 "$SANDBOX_DIR/aq-sandbox-podman.service" "$HOME/.config/systemd/user/aq-sandbox-podman.service"
    systemctl --user daemon-reload
  else
    echo "The sandbox socket \$XDG_RUNTIME_DIR/aq-sandbox/podman.sock is missing. Re-run with --sandbox-bundle podman-linux-amd64.tar.gz to install the sandbox runtime." >&2
    exit 4
  fi
fi
# An existing socket alone does not mean its service is enabled after a reboot.
systemctl --user enable --now aq-sandbox-podman.service

# 3. Binaries.
for f in aq-worker aq-session-host aq-agent aq-git; do
  [[ -f "$BUNDLE/$f" ]] || { echo "bundle is missing $f." >&2; exit 2; }
done
[[ -f "$TEMPLATE" ]] || { echo "native template $TEMPLATE not found." >&2; exit 2; }
# A running worker keeps executing the files it was started from, so replacing
# them under it would leave the old worker running. When any runtime file
# changes (an update), first stop every worker service that runs this runtime
# and end any worker left over from it; then replace the files. The other
# profiles' services are started again here; this profile's is started by step
# 5, or by the hosted installer, which checks it runs the installed worker.
changed=0
for f in aq-worker aq-session-host aq-agent aq-git; do
  if [[ -f "$RUNTIME_DIR/$f" ]] && ! cmp -s "$BUNDLE/$f" "$RUNTIME_DIR/$f"; then changed=1; fi
done
if [[ -d "$BUNDLE/git-runtime" ]] && ! diff -qr "$BUNDLE/git-runtime" "$RUNTIME_DIR/git-runtime" >/dev/null 2>&1; then
  changed=1
fi
# A worker still running from files an earlier update replaced is the same case.
workers_from_runtime() {
  local pid exe
  command -v pgrep >/dev/null || return 0
  for pid in $(pgrep -u "$(id -u)" -x aq-worker || true); do
    exe="$(readlink "/proc/$pid/exe" 2>/dev/null || true)"
    if [[ "$exe" == "$RUNTIME_DIR/aq-worker$1" ]]; then echo "$pid"; fi
  done
}
if [[ -n "$(workers_from_runtime ' (deleted)')" ]]; then changed=1; fi
stopped=()
if [[ "$changed" == 1 ]]; then
  while read -r unit _; do
    [[ "$unit" == aq-node@*.service ]] || continue
    echo "Stopping $unit: this update replaces its worker."
    systemctl --user stop "$unit"
    stopped+=("$unit")
  done < <(systemctl --user list-units --type=service --state=active --no-legend --plain 'aq-node@*.service' 2>/dev/null || true)
  mapfile -t leftover < <(workers_from_runtime ''; workers_from_runtime ' (deleted)')
  if (( ${#leftover[@]} )); then
    echo "Ending ${#leftover[@]} worker process(es) left running outside the service."
    kill -TERM "${leftover[@]}" 2>/dev/null || true
    for ((i=0; i<20; i++)); do
      alive=0
      for pid in "${leftover[@]}"; do if kill -0 "$pid" 2>/dev/null; then alive=1; fi; done
      if [[ "$alive" == 0 ]]; then break; fi
      sleep 1
    done
    kill -KILL "${leftover[@]}" 2>/dev/null || true
  fi
fi
for f in aq-worker aq-session-host aq-agent aq-git; do
  install -D -m 0755 "$BUNDLE/$f" "$RUNTIME_DIR/$f"
done
for unit in "${stopped[@]}"; do
  [[ "$unit" == "aq-node@$PROFILE.service" ]] || systemctl --user start "$unit"
done
mkdir -p "$HOME/.local/bin"
ln -sfn "$RUNTIME_DIR/aq-worker" "$LINK"
WORKER="$RUNTIME_DIR/aq-worker"

# The bundle digest authenticates this closure; it never comes from a checkout.
if [[ -d "$BUNDLE/git-runtime" ]]; then
  mkdir -p "$RUNTIME_DIR/git-runtime"
  cp -a "$BUNDLE/git-runtime/." "$RUNTIME_DIR/git-runtime/"
fi

# 4. Enroll. stdin and the terminal go straight to aq-worker, which prompts for the code.
# An enrolled profile keeps its enrollment (an upgrade); an unfinished one resumes its claim.
if [[ -f "$PROFILE_DIR/service.toml" && ! -f "$PROFILE_DIR/enroll-pending.toml" && "$RECONFIGURE" == 0 ]]; then
  echo "Profile $PROFILE is already enrolled; enrollment skipped. Pass --reconfigure to enroll it again (after a revoke)."
else
  ENROLL=("$WORKER" service enroll --profile "$PROFILE" --server "$SERVER" --nodes "$NODES")
  [[ -n "$NAME" ]] && ENROLL+=(--name "$NAME")
  [[ -n "$MACHINE_KEY" ]] && ENROLL+=(--machine-key "$MACHINE_KEY")
  [[ "$CF" == 1 ]] && ENROLL+=(--cf-service-token)
  [[ "$RECONFIGURE" == 1 ]] && ENROLL+=(--reconfigure)
  ENROLL+=(--native-template "$TEMPLATE" --aq-git "$RUNTIME_DIR/aq-git")
  if [[ -x "$RUNTIME_DIR/git-runtime/bin/git" ]]; then
    ENROLL+=(--git-executable "$RUNTIME_DIR/git-runtime/bin/git")
  fi
  "${ENROLL[@]}"
fi

# The hosted installer prepares the image before starting the service.
if [[ "$DEFER_START" == 1 ]]; then exit 0; fi

# 5. Install and start (or restart, so a new enrollment takes effect).
"$WORKER" service install --profile "$PROFILE"

# 6. Windows host load: print only, the owner has not approved installing the probe.
if [[ "$IS_WSL" == 1 && ! -e /mnt/c/ProgramData/agent-q/host-load.json ]]; then
  cat <<'PROBE'

Windows host load is not reported yet. To install the probe, run this from Windows
PowerShell in the repository (it is not run for you):

  powershell -NoProfile -ExecutionPolicy Bypass -File packaging\windows\aq-host-load.ps1 -Install -StartNow
PROBE
fi

# 7. Status.
"$WORKER" service status --profile "$PROFILE"
echo
echo "This machine is allowed automatically on credentials and projects that allow enrolled machines (allow_enrolled_nodes). Start, stop, drain or revoke it from its pane on the Swarm page."
