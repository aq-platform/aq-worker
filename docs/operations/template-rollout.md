# Rolling out a docker-local template with OpenCode and Antigravity

This runbook ships a new docker-local template in the hosted worker bundle.
The template is built from a runtime bundle that pins OpenCode 1.18.35 and
Antigravity 1.5.25 (`packaging/sandbox/pins.json`). The owner or an operator
runs every step on the build node and the gateway host. Nothing here runs in a
sandbox or in CI.

A release does not build a template by itself. `scripts/ms1-worker-deploy.py
apply` restages the gateway's current bundle, and a restage keeps the base's
native template byte for byte. So the template changes only when an operator
runs the restage with `--template` (step 5). Every later `apply` then restages
that bundle and keeps the new template.

Keep each step's output. The evidence list at the end names what to record.

## 1. Build the runtime bundle at a main revision

On the build node, from a checkout of this repository at the main revision you
are rolling out (`REV`):

```sh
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
current bundle's `native.json` names. The image reference for step 5 is
`127.0.0.1:5000/aq/template@<image_digest>`. Step 5 fetches the manifest by
that digest and refuses unless its bytes hash to the digest.

## 4. Check the template locally (optional)

```sh
docker run --rm --network none -e HOME=/tmp --entrypoint /opt/aq/bin/opencode \
  127.0.0.1:5000/aq/template@<image_digest> --version    # 1.18.35
docker run --rm --network none -e HOME=/tmp --entrypoint /opt/aq/bin/agy \
  127.0.0.1:5000/aq/template@<image_digest> --version    # 1.5.25
```

## 5. Restage the bundle with the new template

On the gateway host, from the same checkout:

```sh
python3 -I packaging/service/prepare-worker-install.py \
  --base-bundle GATEWAY/install/<current bundle_sha256>.tar.gz \
  --worker /path/to/aq-worker --output GATEWAY \
  --manifest /path/to/install-manifest.json \
  --gateway-url http://127.0.0.1:28443 --nginx nginx \
  --template aq-tools@2 \
  --template-allowlist vault/templates/allowlist.json \
  --template-image 127.0.0.1:5000/aq/template@<image_digest>
```

The restage refuses, and publishes nothing, when any of these holds:

- the allowlist has no single entry `aq-tools@2`;
- that entry's `harness_versions` lack `opencode` 1.18.35 or `antigravity` 1.5.25
  (the versions in `pins.json`);
- `--template-image` does not end in the entry's `image_digest`, or its registry
  is not a numeric loopback address;
- the base bundle already names that digest (bump `name@version` and build
  again);
- the gateway does not serve the image's manifest and every blob. The restage
  points the gateway's image routes at the new image, reloads nginx and GETs
  each path.

Otherwise the bundle's `native.json` names the new image in
`executor.settings.host.docker_local.templates` and as `host.template`. Every
other file of the base is kept, as in an ordinary restage. The command prints
`installer_sha256`, `bundle_sha256` and `worker_revision`, and `--manifest`
makes the dashboard's install command name the new installer.

Roll it out as usual: **Update controls** for one machine, or
`~/.local/bin/ms1-worker-deploy.py apply`. The receiver pulls the template image
by digest before it replaces the worker and the native template.

## 6. Opt a machine in (not available on hosted installs yet)

[templates.md](../../packaging/sandbox/templates.md) describes the
`template_allowlist` block with `"opencode": true` and `"antigravity": true`.
Only the controller configuration (`aq-worker run --controller-config`) reads
that block. A hosted install runs `aq-worker run --service-config`, which loads
`native.json` and `service.toml`. Neither has a `template_allowlist` field, and
both refuse unknown fields. So the installer and the receiver update write no
such block: a node that received one would refuse to start. The native
docker-local executor also has no OpenCode setting (only `codex` and
`antigravity`). Until the worker gains that support (owner question 9c0efb17),
a hosted machine launches the new template for Codex and Claude, as before,
and advertises neither harness.

A controller-configured node (not installed by this installer) opts in as
[templates.md](../../packaging/sandbox/templates.md#advertising-allowlisted-templates-c4)
and [opencode-node.md](opencode-node.md) describe.

## 7. Verify

For each updated machine:

- The update report (dashboard diagnostics, or `ms1-worker-deploy.py status`)
  names `image` `127.0.0.1:5000/aq/template@<image_digest>` with the gateway's
  host, and `image_pulled`.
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
