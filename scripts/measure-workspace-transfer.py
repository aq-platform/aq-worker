#!/usr/bin/env python3
"""Measure an already-built archive test process, excluding Cargo/compiler RSS."""
import argparse
import os
import resource
import subprocess

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("test_binary")
parser.add_argument("single_file_bytes", type=int)
args = parser.parse_args()
env = dict(os.environ, AQ_STREAM_FIXTURE_BYTES=str(args.single_file_bytes))
command = [args.test_binary, "--exact",
           "docker_engine::workspace_transfer::tests::workspace_streaming_memory_probe",
           "--ignored", "--nocapture"]
print("command:", " ".join(command), flush=True)
result = subprocess.run(command, env=env, check=False)
print(f"fixture_single_bytes={args.single_file_bytes} "
      f"fixture_tree_bytes={args.single_file_bytes // 8 * 8} "
      f"peak_rss_kib={resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss} "
      f"exit={result.returncode}")
raise SystemExit(result.returncode)
