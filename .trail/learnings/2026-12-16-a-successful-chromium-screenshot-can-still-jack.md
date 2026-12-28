---
title: A successful Chromium screenshot can still fail AQ image admission
author: Jack
date: 2026-12-16
branch: recovery/browser-toolchain
id: l-ffbb5a3c
scope: repo
status: active
src: agent
touches:
  - docs/implementation/C3b-public-constants.md
  - packaging/sandbox/credential_scan.py
  - packaging/sandbox/template_tool.py
---

## Decided
Verify the public package bytes against the upstream browser ZIPs and the dashboard lockfile before recording any scanner matches. Keep each match specific to the installed path, complete hash and size.

## Tried and ruled out
An offline screenshot succeeded as the sandbox user but the installer never received a template. A layer-by-layer scan showed the false positives were already present in the original published files. Retrying the build unchanged would reject the same bytes.

## Watch out
A worker reporting a browser recipe or a ready harness does not prove the image passed admission. The builder embeds its scanner. Check the image digest and run the offline test on the admitted image.

In the code:
- packaging/sandbox/credential_scan.py uses OCI_PUBLIC_FILE_CONSTANTS.
- packaging/sandbox/template_tool.py runs the scan before writing the allowlist.
- docs/implementation/C3b-public-constants.md records the source archive mapping.
