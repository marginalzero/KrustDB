"""Run workspace tests with the actual cdylib emitted by this build."""
import json
import os
from pathlib import Path
import subprocess
import sys

cmd = ["cargo", "test", "--workspace", "--locked", "--all-features", *sys.argv[1:]]
build = subprocess.run(cmd + ["--no-run", "--message-format=json-render-diagnostics"],
                       stdout=subprocess.PIPE, check=True)
libs = {Path(file).resolve() for msg in map(json.loads, build.stdout.splitlines())
        if msg["reason"] == "compiler-artifact" and msg["target"]["name"] == "krustdb"
        and "cdylib" in msg["target"]["kind"] for file in msg["filenames"]
        if Path(file).name in ("libkrustdb.dylib", "libkrustdb.so")}
if len(libs) != 1:
    sys.exit(f"expected a unique workspace cdylib, got {libs}")
env = dict(os.environ, KRUSTDB_TEST_CDYLIB=os.fspath(libs.pop()))
print("C tests using", env["KRUSTDB_TEST_CDYLIB"], flush=True)
sys.exit(subprocess.call(cmd, env=env))
