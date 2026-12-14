import subprocess
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import Mock, call

from rsim_auto_release import candidate_tag, release_candidate, wait_for_main_ci


REPO = "repos/runtypelabs/rsim"
CI = f"{REPO}/actions/workflows/ci.yml/runs"
RELEASE = f"{REPO}/actions/workflows/release.yml"
SHA = "2" * 40
TAG = "v0.8.0"
MATCH = f"{REPO}/git/matching-refs/tags/{TAG}"
REF = {"ref": f"refs/tags/{TAG}", "object": {"type": "commit", "sha": SHA}}
RUNS = f"{RELEASE}/runs"
QUERY = {"branch": TAG, "head_sha": SHA, "per_page": "100"}


def manifest(version):
    return {"workspace": {"package": {"version": version}}}


def lock(version):
    return {"package": [
        {"name": name, "version": version}
        for name in ("rsim", "rsim-core", "rsim-report", "rsim-runner")
    ]}


def run(title, status, conclusion=None):
    return {
        "display_title": title,
        "status": status,
        "conclusion": conclusion,
        "html_url": "https://github.com/example/run",
        "head_sha": SHA,
        "head_branch": "main" if title == "CI" else TAG,
        "event": "push" if title == "CI" else "workflow_dispatch",
    }


class VersionBump(unittest.TestCase):
    def test_only_increasing_stable_releases(self):
        self.assertEqual(candidate_tag(manifest("0.7.9"), manifest("0.7.10"), lock("0.7.10")), "v0.7.10")
        self.assertEqual(candidate_tag(manifest("0.8.0-rc.1"), manifest("0.8.0"), lock("0.8.0")), TAG)
        self.assertIsNone(candidate_tag(manifest("0.7.0"), manifest("0.7.0"), {}))
        self.assertIsNone(candidate_tag(manifest("0.7.0"), manifest("0.8.0-rc.1"), {}))
        self.assertIsNone(candidate_tag(manifest("0.7.0"), manifest("0.8.0+local"), {}))
        with self.assertRaisesRegex(ValueError, "must increase"):
            candidate_tag(manifest("0.7.10"), manifest("0.7.9"), lock("0.7.9"))

    def test_malformed_semver_or_stale_lockfile_refused(self):
        with self.assertRaisesRegex(ValueError, "Invalid workspace version"):
            candidate_tag(manifest("0.7.0"), manifest("00.8.0"), {})
        stale = lock("0.8.0")
        stale["package"][1]["version"] = "0.7.0"
        with self.assertRaisesRegex(ValueError, "Cargo.lock"):
            candidate_tag(manifest("0.7.0"), manifest("0.8.0"), stale)


class ReleaseDispatch(unittest.TestCase):
    def test_creates_exact_tag_and_manual_dispatch_disables_extra_destinations(self):
        api = Mock(side_effect=[[], {"workflow_runs": []}, None, {"state": "active"}, REF, {"html_url": "https://github.com/example/dispatch"}])
        release_candidate(api, TAG, SHA)
        self.assertEqual(api.call_args_list, [
            call(MATCH),
            call(RUNS, query=QUERY),
            call(f"{REPO}/releases/tags/{TAG}", allow_missing=True),
            call(RELEASE),
            call(f"{REPO}/git/refs", payload={"ref": f"refs/tags/{TAG}", "sha": SHA}),
            call(f"{RELEASE}/dispatches", payload={"ref": TAG, "inputs": {
                "dry_run": "false", "publish_github_packages": "false", "notify_core": "false",
            }}),
        ])

    def test_disabled_workflow_does_not_create_any_tag(self):
        api = Mock(side_effect=[[], {"workflow_runs": []}, None, {"state": "disabled_manually"}])
        with self.assertRaisesRegex(ValueError, "Enable Release"):
            release_candidate(api, TAG, SHA)
        self.assertEqual(api.call_count, 4)
        self.assertEqual(api.call_args, call(RELEASE))

    def test_conflicting_tag_stops_before_dispatch(self):
        obj = {**REF, "object": {"type": "commit", "sha": "1" * 40}}
        api = Mock(return_value=[obj])
        with self.assertRaisesRegex(ValueError, "already points"):
            release_candidate(api, TAG, SHA)
        api.assert_called_once_with(MATCH)

    def test_matching_tag_with_active_or_successful_release_is_noop(self):
        for status, conclusion in (("queued", None), ("in_progress", None), ("completed", "success")):
            with self.subTest(status=status):
                api = Mock(side_effect=[[REF], {"workflow_runs": [run(f"Publish {TAG}", status, conclusion)]}])
                release_candidate(api, TAG, SHA)
                self.assertEqual(api.call_count, 2)

    def test_existing_untitled_release_is_also_a_noop(self):
        api = Mock(side_effect=[[REF], {"workflow_runs": [run("Release", "in_progress")]}])
        release_candidate(api, TAG, SHA)
        self.assertEqual(api.call_count, 2)

    def test_failed_release_reports_recovery_without_dispatching_again(self):
        api = Mock(side_effect=[[REF], {"workflow_runs": [run(f"Publish {TAG}", "completed", "failure")]}])
        with self.assertRaisesRegex(ValueError, "Rerun the failed jobs"):
            release_candidate(api, TAG, SHA)
        self.assertEqual(api.call_count, 2)

    def test_annotated_tag_and_successful_rehearsal_can_resume_dispatch(self):
        annotation = "3" * 40
        ref = {**REF, "object": {"type": "tag", "sha": annotation}}
        api = Mock(side_effect=[
            [ref], {"object": REF["object"]},
            {"workflow_runs": [run(f"Rehearse {TAG}", "completed", "success")]},
            None, {"state": "active"}, {},
        ])
        release_candidate(api, TAG, SHA)
        self.assertEqual(api.call_args_list[1], call(f"{REPO}/git/tags/{annotation}"))
        self.assertEqual(api.call_args_list[3], call(f"{REPO}/releases/tags/{TAG}", allow_missing=True))
        self.assertEqual(api.call_args.args[0], f"{RELEASE}/dispatches")
        self.assertNotIn(call(f"{REPO}/git/refs", payload={"ref": f"refs/tags/{TAG}", "sha": SHA}), api.call_args_list)

    def test_noop_when_release_exists_but_workflow_history_was_removed(self):
        for existing in ([REF], []):
            with self.subTest(existing=existing):
                api = Mock(side_effect=[
                    existing, {"workflow_runs": []}, {"html_url": "https://github.com/example/release"},
                ])
                release_candidate(api, TAG, SHA)
                self.assertEqual(api.call_count, 3)
                self.assertEqual(api.call_args, call(f"{REPO}/releases/tags/{TAG}", allow_missing=True))


class MainCI(unittest.TestCase):
    def test_waits_for_exact_main_push_ci(self):
        api = Mock(side_effect=[
            {"workflow_runs": []},
            {"workflow_runs": [run("CI", "in_progress")]},
            {"workflow_runs": [run("CI", "completed", "success")]},
        ])
        sleep = Mock()
        wait_for_main_ci(api, SHA, sleep=sleep)
        self.assertEqual(api.call_args_list, [call(CI, query={
            "branch": "main", "event": "push", "head_sha": SHA, "per_page": "1",
        })] * 3)
        self.assertEqual(sleep.call_count, 2)

    def test_mismatched_ci_response_cannot_validate_candidate(self):
        other = {**run("CI", "completed", "success"), "head_sha": "3" * 40}
        api = Mock(side_effect=[{"workflow_runs": [other]}])
        with self.assertRaisesRegex(ValueError, "Unexpected CI run"):
            wait_for_main_ci(api, SHA, sleep=Mock())

    def test_failed_or_superseded_main_ci_halts_release(self):
        for status in ("failure", "cancelled"):
            with self.subTest(status=status):
                api = Mock(return_value={"workflow_runs": [run("CI", "completed", status)]})
                with self.assertRaisesRegex(ValueError, f"Main CI concluded {status}"):
                    wait_for_main_ci(api, SHA, sleep=Mock())


class LocalRehearsal(unittest.TestCase):
    def test_read_only_check_uses_exact_git_revisions_and_skips_repository_init(self):
        script = Path(__file__).with_name("rsim_auto_release.py").resolve()
        with TemporaryDirectory() as temp:
            cwd = Path(temp)

            def git(*args):
                return subprocess.check_output(["git", *args], cwd=cwd, text=True, stderr=subprocess.PIPE).strip()

            def revision(version, message):
                (cwd / "Cargo.toml").write_text(f'[workspace.package]\nversion = "{version}"\n')
                (cwd / "Cargo.lock").write_text("\n".join(
                    f'[[package]]\nname = "{entry["name"]}"\nversion = "{entry["version"]}"\n'
                    for entry in lock(version)["package"]
                ))
                git("add", "Cargo.toml", "Cargo.lock")
                git(
                    "-c", "user.name=Test",
                    "-c", "user.email=test@example.invalid",
                    "-c", "commit.gpgsign=false",
                    "-c", "core.hooksPath=/dev/null",
                    "commit", "--allow-empty", "-m", message,
                )
                return git("rev-parse", "HEAD")

            def detect(before, after):
                return subprocess.check_output([sys.executable, str(script), "detect", before, after], cwd=cwd, text=True).strip()

            git("init", "-q")
            base = revision("0.7.0", "initial")
            version_commit = revision("0.8.0", "version bump")
            later = revision("0.8.0", "other PR commit")
            self.assertEqual(detect("0" * 40, base), "")
            self.assertEqual(detect(base, later), TAG)
            self.assertEqual(detect(version_commit, later), "")
            self.assertEqual(git("tag", "--list"), "")
