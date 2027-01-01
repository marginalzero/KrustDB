"""Check a branch's ssmver bump against the PR base, including clones without hooks."""
import re
import subprocess
import sys
import tomllib
from pathlib import Path


def git(*args):
    return subprocess.check_output(["git", *args], text=True)


def expected_version(base, subjects, prefixes):
    levels = ("patch", "minor", "major")
    bump = 0
    for subject in subjects:
        match = re.match(r"^([A-Za-z0-9_-]+)(?:\([^)]*\))?:", subject)
        if match and match[1] in prefixes:
            bump = max(bump, levels.index(prefixes[match[1]]))

    major, minor, patch = map(int, base.split("."))
    return (f"{major}.{minor}.{patch + 1}", f"{major}.{minor + 1}.0", f"{major + 1}.0.0")[bump]


def check(base):
    previous = tomllib.loads(git("show", f"{base}:ssmver.toml"))["version"]
    config = tomllib.loads(Path("ssmver.toml").read_text())
    subjects = git("log", "--no-merges", "--format=%s", f"{base}..HEAD").splitlines()
    expected = expected_version(previous, subjects, config["prefixes"])
    if config["settings"]["mode"] != "branch" or config["version"] != expected:
        sys.exit(f"Expected one branch bump from {previous} to {expected}. Check ssmver.toml and run ssmver status.")

    manifest = tomllib.loads(Path("Cargo.toml").read_text())
    if manifest["workspace"]["package"]["version"] != expected:
        sys.exit(f"Cargo.toml must use {expected}")
    lock = tomllib.loads(Path("Cargo.lock").read_text())
    for member in manifest["workspace"]["members"]:
        package = tomllib.loads((Path(member) / "Cargo.toml").read_text())["package"]
        name = package["name"]
        if package["version"] != {"workspace": True}:
            sys.exit(f"{name} must inherit the workspace version")
        versions = [p["version"] for p in lock["package"] if "source" not in p and p["name"] == name]
        if versions != [expected]:
            sys.exit(f"Cargo.lock must use {expected} for {name}")
    if f"**Version:** `v{expected}`" not in Path("README.md").read_text():
        sys.exit(f"Update the README version to v{expected}")
    print(f"Verified branch version {previous} -> {expected}")


if __name__ == "__main__":
    check(sys.argv[1] if len(sys.argv) > 1 else "origin/master")
