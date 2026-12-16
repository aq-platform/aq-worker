#!/usr/bin/env python3
"""Check the shipping binary's Definition metadata against both catalog recipes."""
import hashlib
import json
from pathlib import Path
import sys

catalog_path = Path(__file__).resolve().parents[1] / "crates/aq-harness-catalog/harness-catalog.json"
catalog = json.loads(catalog_path.read_text())
definitions = json.loads(Path(sys.argv[1]).read_text())
keys = {"claude": "recipe", "codex": "codex_recipe",
        "antigravity": "antigravity_recipe", "opencode": "opencode_recipe"}
for harness in catalog["harnesses"]:
    name = harness["name"]
    recipe = definitions[keys[name]]
    body = json.loads(recipe["body"])
    digest = hashlib.sha256(recipe["body"].encode()).hexdigest()
    if ({key: recipe[key] for key in ("id", "version", "digest")} != harness["bundle_recipe"]
            or digest != recipe["digest"] or body["cli_version"] != harness["cli_version"]
            or "harness_bundle" not in body):
        sys.exit(f"{name}: worker recipe metadata differs from the catalog")
    del body["harness_bundle"]
    image_recipe = json.dumps(body, ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode()
    if hashlib.sha256(image_recipe).hexdigest() != harness["recipe"]["digest"]:
        sys.exit(f"{name}: worker image recipe differs from the catalog")
    print(f"{name} {body['cli_version']}: bundle recipe {recipe['version']} and image recipe verified")

    if "native_terminal_recipe" in harness:
        native = definitions["antigravity_native_recipe"]
        expected = harness["native_terminal_recipe"]
        body = json.loads(native["body"])
        if (name != "antigravity" or {k: native[k] for k in expected} != expected
                or hashlib.sha256(native["body"].encode()).hexdigest() != expected["digest"]
                or body["cli_version"] != harness["cli_version"]
                or body["terminal"] != "native_prompt_interactive_tmux_v1"
                or body["harness_bundle"] != json.loads(recipe["body"])["harness_bundle"]):
            sys.exit("Antigravity native terminal recipe differs from the catalog")
        print(f"{name} {body['cli_version']}: native terminal recipe {native['version']} verified")
