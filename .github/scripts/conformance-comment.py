"""Update one PR comment with the counts from a completed conformance run."""

import json
import os
import re
import subprocess
import tempfile
from pathlib import Path

MARKER = "<!-- krustdb-conformance "
VERSION = re.compile(r"<!-- krustdb-conformance (\d+)\.(\d+) -->")


def api(endpoint, *args):
    return json.loads(subprocess.check_output(["gh", "api", endpoint, *args]))


def report(run, repo):
    artifact = f"conformance-results-{run['run_attempt']}"
    with tempfile.TemporaryDirectory() as directory:
        download = subprocess.run([
            "gh", "run", "download", str(run["id"]), "--repo", repo,
            "--name", artifact, "--dir", directory,
        ])
        results = Path(directory, "results.jsonl")
        if download.returncode or not results.is_file():
            return "Test counts unavailable for this attempt."

        counts = {"pass": 0, "fail": 0, "excluded": 0}
        contract_matches = 0
        catalog = {"pass": 0, "fail": 0, "excluded": 0}
        portable = {"pass": 0, "fail": 0, "excluded": 0}
        try:
            with results.open() as records:
                for line in records:
                    row = json.loads(line)
                    status = row["status"]
                    counts[status] += 1
                    row_id = str(row.get("id", ""))
                    prefix = row_id.split("/", 1)[0]
                    if prefix in {"functional", "q-file", "host"} or row.get("suite") == "portable":
                        portable[status] += 1
                    else:
                        catalog[status] += 1
                        if status == "pass" and row.get("contract") and row.get("reference_difference"):
                            contract_matches += 1
        except (ValueError, KeyError, TypeError):
            return "Test counts unavailable because the results file is invalid."

    summary = f"**{counts['pass']:,} passed** · **{counts['fail']:,} failed** · {counts['excluded']:,} excluded"
    if sum(catalog.values()):
        summary += f"\n\n- Catalog: **{catalog['pass']:,} passed** / **{catalog['fail']:,} failed**"
        if contract_matches:
            summary += (
                f" ({catalog['pass'] - contract_matches:,} matched the recordings, "
                f"{contract_matches:,} passed portable contracts)"
            )
    if sum(portable.values()):
        summary += f"\n- Supplemental checks: **{portable['pass']:,} passed** / **{portable['fail']:,} failed**"
    return summary


def main():
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text())
    repo = os.environ["GITHUB_REPOSITORY"]
    if "pull_request" in event:
        number = event["pull_request"]["number"]
        run = api(f"repos/{repo}/actions/runs/{os.environ['GITHUB_RUN_ID']}")
        run["conclusion"] = os.environ["TEST_CONCLUSION"]
    else:
        run = event["workflow_run"]
        # GitHub can omit pull_requests for forks. The test workflow names its run
        # with the PR number; verify the PR against GitHub before using it.
        if len(run["pull_requests"]) == 1:
            number = run["pull_requests"][0]["number"]
        else:
            match = re.fullmatch(r"Conformance for PR (\d+)", run["display_title"])
            if not match:
                return
            number = int(match[1])

    pr = api(f"repos/{repo}/pulls/{number}")
    if (pr["user"]["login"] != "hjoncour" or not pr["head"]["repo"]
            or pr["head"]["repo"]["id"] != run["head_repository"]["id"]
            or pr["head"]["ref"] != run["head_branch"]):
        return

    endpoint = f"repos/{repo}/issues"
    pages = api(f"{endpoint}/{number}/comments?per_page=100", "--paginate", "--slurp")
    comment = next((c for page in pages for c in page
                    if c["user"]["login"] == "github-actions[bot]"
                    and c["body"].startswith(MARKER)), None)
    version = (run["run_number"], run["run_attempt"])
    if comment:
        previous = VERSION.match(comment["body"])
        if previous and tuple(map(int, previous.groups())) > version:
            return  # An older run finished after the one already shown.

    summary = report(run, repo)
    url = f"{run['html_url']}/attempts/{run['run_attempt']}"
    body = (f"{MARKER}{version[0]}.{version[1]} -->\n"
            f"### Conformance tests\n\n{summary}\n\n"
            f"[Run {version[0]}, attempt {version[1]}]({url}) · {run['conclusion']}")
    if comment:
        api(f"{endpoint}/comments/{comment['id']}", "-X", "PATCH", "-f", f"body={body}")
    else:
        api(f"{endpoint}/{number}/comments", "-X", "POST", "-f", f"body={body}")


if __name__ == "__main__":
    main()
