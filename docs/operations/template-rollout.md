# Rolling out a docker-local template with OpenCode and Antigravity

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
  again);
- `--gateway-url` is missing, or the gateway fails to serve the image's
  manifest or any blob. The restage updates the image routes, reloads nginx
  and GETs each path. If verification fails, it restores the previous routes.

The bundle's `native.json` names the new image in
`executor.settings.host.docker_local.templates` and selects its digest in
`executor.settings.host.template`. The command prints `installer_sha256`,
`bundle_sha256` and `worker_revision`. Set `--manifest` to the install manifest
path read by the dashboard so it offers the new installer.

Select **Update controls** for the target machine. The receiver pulls the
template image by digest before it replaces the worker and the native template.

## 6. Hosted opt-in prerequisite

A hosted install runs `aq-worker run --service-config` with `native.json`
and `service.toml`. Both schemas reject `template_allowlist`. Hosted opt-in
requires support for harness advertisement in that service path and support
for OpenCode in its native docker-local executor. Until then, the hosted
update can ship the template and report its digest for Codex and Claude.

For a node configured with `aq-worker run --controller-config`, set
`"opencode": true` and `"antigravity": true` in its `template_allowlist` block
as described in
[templates.md](../../packaging/sandbox/templates.md#advertising-allowlisted-templates-c4)
and [opencode-node.md](opencode-node.md).

## 7. Verify

For each updated machine:

- In the dashboard diagnostic report for **Update controls**, record
  `details.worker.image` and `details.worker.image_pulled`. The image should
  name the gateway host and the template's `image_digest`. `image_pulled`
  is false if the image was already present.
- The fresh inventory report after the restart carries the header
  `aq-sandbox-template: sha256:<image_digest>`
  ([install-service.md](install-service.md#remote-diagnostics)).
- For a controller-configured node that opted in: its registered sandbox
  template lists `<image_digest>` with `opencode` 1.18.35 and `antigravity`
  1.5.25 among its harnesses.

## Evidence to record

- `REV`, the runtime image digest and `pins.json`'s OpenCode and Antigravity versions.
- The template's allowlist entry: `name@version`, `image_digest`, `image_reference`,
  `harness_versions` and `provenance.runtime_bundle_digest`.
- The `template scan` output's `image_digest`.
- The restage output (`installer_sha256`, `bundle_sha256`, `worker_revision`).
- Per machine: the update report's `image` and `image_pulled`, and the fresh
  inventory evidence in step 7.
