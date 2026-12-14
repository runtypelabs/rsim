"""Rehearse or dispatch the release for an exact, CI-tested main version bump."""

import argparse
import json
import os
import re
import subprocess
import time
import tomllib

REPO = "repos/runtypelabs/rsim"
RELEASE = f"{REPO}/actions/workflows/release.yml"
CI_RUNS = f"{REPO}/actions/workflows/ci.yml/runs"
RSIM_PACKAGES = {"rsim", "rsim-core", "rsim-report", "rsim-runner"}
SEMVER = re.compile(
    r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
    r"(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?"
    r"(?:\+([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?"
)


def semver(version):
    match = SEMVER.fullmatch(version) if isinstance(version, str) else None
    if not match or any(re.fullmatch(r"0[0-9]+", part) for part in (match[4] or "").split(".")):
        raise ValueError(f"Invalid workspace version: {version!r}")
    return tuple(map(int, match.group(1, 2, 3))), match[4], match[5]


def candidate_tag(before, after, lock):
    old = before["workspace"]["package"]["version"]
    new = after["workspace"]["package"]["version"]
    old_core, old_prerelease, _ = semver(old)
    new_core, prerelease, build = semver(new)
    if new == old or prerelease or build:
        return None
    if new_core < old_core or (new_core == old_core and not old_prerelease):
        raise ValueError(f"Stable version must increase: {old} -> {new}")
    packages = [p for p in lock["package"] if "source" not in p and p["name"] in RSIM_PACKAGES]
    if {p["name"] for p in packages} != RSIM_PACKAGES or any(p["version"] != new for p in packages):
        raise ValueError(f"Cargo.lock must contain all rsim packages at {new}")
    return f"v{new}"


def validate_sha(sha):
    if not re.fullmatch(r"[0-9a-f]{40}", sha):
        raise ValueError(f"Expected a full commit SHA, got {sha!r}")
    return sha


def files_tag(before, after):
    validate_sha(before)
    validate_sha(after)
    if before == "0" * 40:
        return None
    subprocess.run(["git", "merge-base", "--is-ancestor", before, after], check=True)

    def load(ref, path):
        return tomllib.loads(subprocess.check_output(["git", "show", f"{ref}:{path}"], text=True))

    return candidate_tag(load(before, "Cargo.toml"), load(after, "Cargo.toml"), load(after, "Cargo.lock"))


def github_api(path, *, query=None, payload=None, allow_missing=False):
    cmd = ["gh", "api", "--method", "POST" if payload is not None else "GET", path]
    for k, v in (query or {}).items():
        cmd.extend(["--raw-field", f"{k}={v}"])
    if payload is not None:
        cmd.extend(["--input", "-"])
    result = subprocess.run(cmd, input=json.dumps(payload) if payload is not None else None,
                            text=True, capture_output=True, timeout=30)
    if result.returncode != 0:
        if allow_missing and result.stderr.strip().endswith("(HTTP 404)"):
            return None
        raise ValueError(f"GitHub API {path} failed: {result.stderr.strip()}")
    return json.loads(result.stdout) if result.stdout else {}


def wait_for_main_ci(api, sha, *, sleep=time.sleep):
    query = {"branch": "main", "event": "push", "head_sha": sha, "per_page": "1"}
    for _ in range(120):
        runs = api(CI_RUNS, query=query)["workflow_runs"]
        if runs:
            run = runs[0]
            if (run["head_sha"], run["head_branch"], run["event"]) != (sha, "main", "push"):
                raise ValueError(f"Unexpected CI run: {run['html_url']}; not releasing")
            if run["status"] == "completed":
                if run["conclusion"] != "success":
                    raise ValueError(f"Main CI concluded {run['conclusion']} ({run['html_url']}); not releasing")
                print(f"Exact commit passed main CI: {run['html_url']}")
                return
        sleep(20)
    raise ValueError(f"Timed out waiting for CI on main commit {sha}; not releasing")


def release_candidate(api, tag, sha):
    validate_sha(sha)
    if not tag.startswith("v") or any(semver(tag[1:])[1:]):
        raise ValueError(f"Expected a stable release tag, got {tag!r}")
    ref = f"refs/tags/{tag}"
    matches = api(f"{REPO}/git/matching-refs/tags/{tag}")
    existing = next((item["object"] for item in matches if item["ref"] == ref), None)
    if existing:
        obj = existing
        for _ in range(8):
            if obj["type"] != "tag":
                break
            obj = api(f"{REPO}/git/tags/{validate_sha(obj['sha'])}")["object"]
        if obj["type"] != "commit" or obj["sha"] != sha:
            raise ValueError(f"{tag} already points to a different object; refusing to move it")

    runs = api(f"{RELEASE}/runs", query={
        "branch": tag, "head_sha": sha, "per_page": "100",
    })["workflow_runs"]
    publishes = [
        run for run in runs
        if (run["head_sha"], run["head_branch"]) == (sha, tag)
        and run["display_title"] != f"Rehearse {tag}"
    ]
    for run in publishes:
        if run["status"] != "completed" or run["conclusion"] == "success":
            print(f"{tag} already has a Release run: {run['html_url']}")
            return
    if publishes:
        raise ValueError(f"{tag} already has a failed or cancelled Release. Rerun the failed jobs: {publishes[0]['html_url']}")
    if api(f"{REPO}/releases/tags/{tag}", allow_missing=True):
        print(f"{tag} already has a GitHub Release")
        return
    if api(RELEASE)["state"] != "active":
        raise ValueError("Enable Release (release.yml) in GitHub Actions before retrying. No tag was created.")

    if not existing:
        api(f"{REPO}/git/refs", payload={"ref": ref, "sha": sha})
    response = api(f"{RELEASE}/dispatches", payload={
        "ref": tag,
        "inputs": {"dry_run": "false", "publish_github_packages": "false", "notify_core": "false"},
    })
    print(f"Dispatched Release for {tag} at {sha}: {response.get('html_url', 'see GitHub Actions')}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    detect = commands.add_parser("detect", help="Dry check only; never calls GitHub")
    detect.add_argument("before")
    detect.add_argument("after")
    commands.add_parser("wait-for-ci")
    dispatch = commands.add_parser("dispatch")
    dispatch.add_argument("tag")
    args = parser.parse_args()
    if args.command == "detect":
        tag = files_tag(args.before, args.after)
        if tag:
            print(tag)
        return
    if (os.environ.get("GITHUB_ACTIONS") != "true"
            or os.environ.get("GITHUB_REPOSITORY") != "runtypelabs/rsim"
            or os.environ.get("GITHUB_EVENT_NAME") != "push"
            or os.environ.get("GITHUB_REF") != "refs/heads/main"):
        raise ValueError("Releases can only be dispatched from a push to runtypelabs/rsim main")
    sha = validate_sha(os.environ["GITHUB_SHA"])
    if args.command == "wait-for-ci":
        wait_for_main_ci(github_api, sha)
    else:
        release_candidate(github_api, args.tag, sha)


if __name__ == "__main__":
    try:
        main()
    except (KeyError, OSError, ValueError, subprocess.SubprocessError) as exc:
        raise SystemExit(f"Auto-release: {exc}") from None
