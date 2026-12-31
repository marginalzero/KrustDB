"""Build the native Windows CLI ZIP and its SHA-256 manifest."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import tomllib
import zipfile


def main():
    root = Path(__file__).resolve().parents[2]
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", help="Windows Rust target (defaults to the host)")
    parser.add_argument("--output", type=Path, default=root / "dist")
    args = parser.parse_args()
    target = args.target
    if not target:
        version = subprocess.check_output(["rustc", "-vV"], text=True)
        target = next(line.removeprefix("host: ") for line in version.splitlines()
                      if line.startswith("host: "))
    if "-windows-" not in target:
        parser.error("select a Windows target with --target")

    env = os.environ.copy()
    # Cargo gives encoded flags precedence when both variables are present.
    if "CARGO_ENCODED_RUSTFLAGS" in env:
        flags = env["CARGO_ENCODED_RUSTFLAGS"].split("\x1f")
        env["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join(
            [flag for flag in flags if flag] + ["-C", "target-feature=+crt-static"])
    else:
        env["RUSTFLAGS"] = (env.get("RUSTFLAGS", "") + " -C target-feature=+crt-static").strip()
    result = subprocess.run(
        ["cargo", "build", "--release", "--locked", "--target", target,
         "-p", "krustdb-engine", "--bin", "krustdb", "--message-format=json-render-diagnostics"],
        cwd=root, env=env, check=True, stdout=subprocess.PIPE, text=True,
    )
    executable, = (Path(item["executable"]) for line in result.stdout.splitlines()
                   if (item := json.loads(line)).get("executable")
                   and item["target"]["name"] == "krustdb")
    with (root / "Cargo.toml").open("rb") as f:
        version = tomllib.load(f)["workspace"]["package"]["version"]
    args.output.mkdir(parents=True, exist_ok=True)
    name = f"krustdb-v{version}-{target}.zip"
    with tempfile.TemporaryDirectory(dir=args.output) as scratch:
        archive = Path(scratch) / name
        with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as package:
            package.write(executable, "krustdb/bin/krustdb.exe")
            package.write(root / "LICENSE", "krustdb/LICENSE")
            package.write(root / "documentation" / "DEPLOYMENT.md", "krustdb/DEPLOYMENT.md")
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        manifest = archive.with_suffix(".zip.sha256")
        manifest.write_bytes(f"{digest}  {name}\n".encode("ascii"))
        archive.replace(args.output / name)
        manifest.replace(args.output / manifest.name)
    print(args.output / name)


if __name__ == "__main__":
    main()
