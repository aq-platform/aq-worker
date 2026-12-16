# Rolling out a docker-local template with OpenCode and Antigravity

For the separately tagged, opt-in slim runtime, see [staged slim validation](slim-sandbox.md). The default and its legacy compatibility path remain unchanged.

This runbook ships a new docker-local template in the hosted worker bundle.
The template is built from a runtime bundle that pins OpenCode 1.18.35 and
Antigravity 1.5.25 (`packaging/sandbox/pins.json`). The owner or an operator
runs every step on the build node and the gateway host. Nothing here runs in a
sandbox or in CI.

An operator builds the template and publishes the replacement in step 5.
When `scripts/ms1-worker-deploy.py apply` publishes a new worker revision,
it uses the gateway's current bundle as the base and keeps that bundle's
template. Applying an already published revision reuses its existing bundle.

Keep each step's output. The evidence list at the end names what to record.

## 1. Build the runtime bundle at a main revision

On the build node, from a checkout of this repository at the main revision you
are rolling out (`REV`):

```sh
REV=$(git rev-parse HEAD)
python3 scripts/package-sandbox.py --revision "$REV" \
  --inputs /path/to/public-inputs --output /path/to/fresh-contexts
docker build --platform linux/amd64 -t aq-sandbox-runtime:"$REV" /path/to/fresh-contexts/runtime
```

The inputs are the public files listed in
[`packaging/sandbox/README.md`](../../packaging/sandbox/README.md), including
`opencode` and `antigravity`. The runtime build checks `opencode --version` and
`agy --version` against the pins. Push the image to the build node's registry
and record its manifest digest. The builder configuration needs a
digest-pinned `runtime_image`:

```sh
docker tag aq-sandbox-runtime:"$REV" REGISTRY/aq-sandbox-runtime:"$REV"
docker push REGISTRY/aq-sandbox-runtime:"$REV"
docker buildx imagetools inspect REGISTRY/aq-sandbox-runtime:"$REV"   # Digest: sha256:...
```

## 2. Build, scan and allowlist the template

Set `runtime_image` in the vault's `builder.json` to
`REGISTRY/aq-sandbox-runtime@sha256:<digest from step 1>`. Then bump the
recipe's `version`: the template's `name@version` must be new, because the
builder refuses a version it has already allowlisted. Build:

```sh
aq-worker template build vault/templates/recipes/aq-tools.json \
  --build-config vault/builder.json --output /path/to/new-template-dir
```

The build runs the finalize check and the credential scan, then adds the entry
to the allowlist ([templates.md](../../packaging/sandbox/templates.md)). It
prints the allowlist entry. Check that its `harness_versions` include both
pins:

```sh
jq '.entries[] | select(.name == "aq-tools" and .version == "2")
    | {image_digest, harness_versions}' vault/templates/allowlist.json
# harness_versions: "opencode": "1.18.35", "antigravity": "1.5.25", plus codex and claude
```

To rescan the archive without changing the allowlist, run
`aq-worker template scan /path/to/new-template-dir/image.oci.tar`. It must
report the same `image_digest`.

## 3. Publish to the gateway's source registry

The install gateway serves template images from the loopback source registry
that its `nginx.conf` proxies. Copy the scanned archive there with its digest
preserved:

```sh
skopeo copy --preserve-digests --dest-tls-verify=false \
  oci-archive:/path/to/new-template-dir/image.oci.tar \
  docker://127.0.0.1:5000/aq/template:aq-tools-2
```

`127.0.0.1:5000/aq/template` is an example: use the registry and repository the
current bundle's `native.json` names. On the gateway host, set the image
reference for the remaining steps from the allowlist entry:

```sh
TEMPLATE_DIGEST=$(jq -er '.entries[] | select(.name == "aq-tools" and .version == "2")
    | .image_digest' vault/templates/allowlist.json)
TEMPLATE_IMAGE="127.0.0.1:5000/aq/template@$TEMPLATE_DIGEST"
```

## 4. Check the template locally (optional)

```sh
docker run --rm --network none -e HOME=/tmp -e OPENCODE_DISABLE_AUTOUPDATE=1 \
  --entrypoint /opt/aq/bin/opencode "$TEMPLATE_IMAGE" --version    # 1.18.35
docker run --rm --network none -e HOME=/tmp -e AGY_CLI_DISABLE_AUTO_UPDATE=true \
  --entrypoint /opt/aq/bin/agy "$TEMPLATE_IMAGE" --version    # 1.5.25
```

## 5. Restage the bundle with the new template

On the gateway host, from the same checkout:

```sh
GATEWAY=/path/to/gateway
INSTALL_MANIFEST=/path/to/install-manifest.json
BASE_BUNDLE_SHA256=$(jq -er .bundle_sha256 "$INSTALL_MANIFEST")
python3 -I packaging/service/prepare-worker-install.py \
  --base-bundle "$GATEWAY/install/$BASE_BUNDLE_SHA256.tar.gz" \
  --worker /path/to/aq-worker --output "$GATEWAY" \
  --manifest "$INSTALL_MANIFEST" \
  --gateway-url http://127.0.0.1:28443 --nginx nginx \
  --template aq-tools@2 \
  --template-allowlist vault/templates/allowlist.json \
  --template-image "$TEMPLATE_IMAGE"
```

The restage refuses, and publishes nothing, when any of these holds:

- the allowlist has no single entry `aq-tools@2`;
- that entry's `harness_versions` lack `opencode` 1.18.35 or `antigravity` 1.5.25
  (the versions in `pins.json`);
- `--template-image` does not end in the entry's `image_digest`, or its registry
  is not a numeric loopback address;
- the base bundle already names that digest (bump `name@version` and build
  again), or its bundled allowlist already uses the selected `name@version`;
- `--gateway-url` is missing, or the gateway fails to serve the image's
  manifest or any blob. The restage updates the image routes, reloads nginx
  and GETs each path. If verification fails, it restores the previous routes.

The bundle's `native.json` names the new image in
`executor.settings.host.docker_local.templates` and selects its digest in
`executor.settings.host.template`. The bundle includes a
`template-allowlist.json` with the selected entry's name, version, digest and
`harness_versions`. Subsequent worker-only restages carry that file forward.
The command prints `installer_sha256`,
`bundle_sha256` and `worker_revision`. Set `--manifest` to the install manifest
path read by the dashboard so it offers the new installer.

## 6. Opt in a hosted profile

Use a worker revision that includes the OpenCode executor from task
`59e4a16c` when opting in to OpenCode. The two harnesses can be enabled
independently. On the gateway host, run the recipe check for each selected
harness using the binary passed to restage.

```sh
/path/to/aq-worker ms1-definitions | jq -e '
  .opencode_recipe | select(.id == "aq.opencode-docker-local-result-local-recipe"
    and .digest == "e6f3c5a36377a0402d2ef48b8a535c298b06911953ef4741bc281e0fc8cb1a93")
  | {id, version, digest}'
/path/to/aq-worker ms1-definitions | jq -e '
  .antigravity_recipe | select(.id == "aq.antigravity-docker-local-result-local-recipe"
    and (.body | fromjson | .profile) == "antigravity-docker-local-result-local-v1")
  | {id, version, digest}'
```

For each selected harness, get the canonical result adapter Definition and
the corresponding adapter and harness qualification references for this
runtime and environment from the deployment catalog operator. Each reference
file contains the public `{id, version, digest}` object. Use the same
`environment` and client references that the scheduler offers. The adapter
digest is the SHA-256 of the exact Definition bytes. The qualification
reference identifies the scheduler's record for the exact harness and CLI
version.

On the target machine, as the service user, set `TEMPLATE_DIGEST` to the
`sha256:…` value recorded in step 3. The example enables both harnesses for
the `local` profile. For one harness, use its digest and Definition install
commands, its `--slurpfile` arguments and its entry under `harnesses`.

```sh
PROFILE=local
PROFILE_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/agent-q/service/$PROFILE"
install -d -m 0700 "$PROFILE_DIR"
OC_DIGEST=$(jq -er '.digest | select(test("^[a-f0-9]{64}$"))' /path/to/opencode-adapter-ref.json)
AG_DIGEST=$(jq -er '.digest | select(test("^[a-f0-9]{64}$"))' /path/to/antigravity-adapter-ref.json)
install -m 0600 /path/to/opencode-definition.json "$PROFILE_DIR/opencode-$OC_DIGEST.json"
install -m 0600 /path/to/antigravity-definition.json "$PROFILE_DIR/antigravity-$AG_DIGEST.json"
OPT_IN=$(mktemp "$PROFILE_DIR/template-harnesses.XXXXXX")
jq -n --arg image "$TEMPLATE_DIGEST" \
  --slurpfile oc_adapter /path/to/opencode-adapter-ref.json \
  --slurpfile oc_qualification /path/to/opencode-qualification-ref.json \
  --slurpfile ag_adapter /path/to/antigravity-adapter-ref.json \
  --slurpfile ag_qualification /path/to/antigravity-qualification-ref.json \
  '{image_digest: $image, harnesses: {
    opencode: {adapter: $oc_adapter[0], qualification: $oc_qualification[0]},
    antigravity: {adapter: $ag_adapter[0], qualification: $ag_qualification[0]}
  }}' > "$OPT_IN" && mv "$OPT_IN" "$PROFILE_DIR/template-harnesses.json"
```

Capture the dashboard's `server_time` immediately before the install/update
for the freshness check in step 7. Set `AQ_ORIGIN` to the operator's local
dashboard origin before reading that time.

```sh
ROLLOUT_STARTED=$(curl -fsS -H 'X-AQ-Request: 1' "$AQ_ORIGIN/api/v1/swarm" | jq -er .server_time)
```

For an enrolled machine, select **Update controls** for the target and use
the installer published in step 5. On a fresh machine, run the dashboard's
**Add machine** command with `--profile "$PROFILE"`. Both paths read
`template-harnesses.json` from that profile. The receiver pulls the template
image by digest before it replaces the worker and restarts the service.
The installer writes the selected flags and Definition pins to the
`native.json` loaded through `service.toml`. A profile without a selection
uses the default Codex and Claude configuration.

To disable the opt-ins, remove `"$PROFILE_DIR/template-harnesses.json"` and
run **Update controls** again. To opt in on a later template digest, set
`image_digest` and the corresponding Definition and qualification pins
before applying its installer.

## 7. Verify

For each updated machine:

- In the dashboard diagnostic report for **Update controls**, record
  `details.worker.image` and `details.worker.image_pulled`. The image should
  name the gateway host and the template's `image_digest`. `image_pulled`
  is false if the image was already present.
- The worker sends the daemon-resolved digest as `aq-sandbox-template` on
  `POST /v1/worker/profiled/inventory-v2`. Its inventory includes the opted-in
  harness qualification references after the executor preflight and successful
  digest resolution.
- Capture the fresh scheduler inventory on the dashboard host with
  `MACHINE_ID` set to the selected machine's ID.

```sh
curl -fsS -H 'X-AQ-Request: 1' "$AQ_ORIGIN/api/v1/swarm" |
  jq -e --arg machine "$MACHINE_ID" --arg since "$ROLLOUT_STARTED" '
    .data.machines[] | select(.id == $machine) | .nodes
    | select(length > 0 and all(.[]; .health == "online" and
        (.capability_observed_at // "") > $since))
    | map({node, worker_version, capability_observed_at, sandbox_templates})'
```

Require a report from each enrolled node observed after `ROLLOUT_STARTED` and
showing the expected worker revision. In its `sandbox_templates`, look for the
exact `TEMPLATE_DIGEST` (hex with or without the `sha256:` prefix) and record
its advertised `harness_versions`. For both opt-ins the version evidence must
contain OpenCode `1.18.35` and Antigravity `1.5.25` for that same template.
An empty template list or missing version evidence leaves scheduler placement
unverified, even if the receiver reports a successful pull.

## Evidence to record

- `REV`, the runtime image digest and `pins.json`'s OpenCode and Antigravity versions.
- The template's allowlist entry: `name@version`, `image_digest`, `image_reference`,
  `harness_versions` and `provenance.runtime_bundle_digest`.
- The `template scan` output's `image_digest`.
- The restage output (`installer_sha256`, `bundle_sha256`, `worker_revision`).
- Per machine: the update report's `image` and `image_pulled`, and the fresh
  inventory evidence in step 7 (node, worker revision, observation time,
  template digest and advertised `harness_versions`).
