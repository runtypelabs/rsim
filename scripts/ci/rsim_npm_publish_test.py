import base64
import hashlib
import io
import json
import os
import subprocess
import tarfile
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory

SCRIPT = Path(__file__).with_name("rsim-npm-publish.sh")
VERSION = "0.8.0"
PLATFORMS = ["rsim-a", "rsim-b", "rsim-c", "rsim-d", "rsim-e"]
CURL = """#!/usr/bin/env bash
echo "$*" >> "$REGISTRY/requests"
while [ $# -gt 0 ]; do [ "$1" = -o ] && out=$2; url=$1; shift; done
name=${url%/*}; name=${name##*%2f}
if [[ " ${SLOW:-} " = *" $name "* ]] && [ -f "$REGISTRY/attempts" ]; then
  echo check >> "$REGISTRY/$name.checks"
  [ "$(wc -l < "$REGISTRY/$name.checks")" -lt "${SERVED_AFTER:-9999}" ] || echo '{}' > "$REGISTRY/$name.json"
fi
if [ -f "$REGISTRY/$name.json" ]; then cp "$REGISTRY/$name.json" "$out"; printf 200; else printf 404; fi
"""
NPM = """#!/usr/bin/env bash
name=$(basename "$2" .tgz)
echo "$name" >> "$REGISTRY/attempts"
[ "$name" != "${FAIL:-}" ] || exit 1
[[ " ${SLOW:-} " = *" $name "* ]] || echo '{}' > "$REGISTRY/$name.json"
"""


class PublishTest(unittest.TestCase):
    def setUp(self):
        scratch = TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        for folder in ("bin", "registry", "packed/platform", "packed/launcher"):
            (self.root / folder).mkdir(parents=True)
        for name, body in (("curl", CURL), ("npm", NPM)):
            (self.root / "bin" / name).write_text(body)
            (self.root / "bin" / name).chmod(0o755)
        for name in PLATFORMS:
            self.pack("platform", name)
        self.pack("launcher", "rsim")

    def pack(self, kind, name, version=VERSION):
        manifest = json.dumps({"name": f"@runtypelabs/{name}", "version": version}).encode()
        path = self.root / "packed" / kind / f"{name}.tgz"
        with tarfile.open(path, "w:gz") as tar:
            info = tarfile.TarInfo("package/package.json")
            info.size = len(manifest)
            tar.addfile(info, io.BytesIO(manifest))
        return path

    def register(self, name, content):
        digest = base64.b64encode(hashlib.sha512(content).digest()).decode()
        (self.root / "registry" / f"{name}.json").write_text(json.dumps({"dist": {"integrity": f"sha512-{digest}"}}))

    def publish(self, **extra):
        env = {**os.environ, "PATH": f"{self.root / 'bin'}:{os.environ['PATH']}",
               "REGISTRY": str(self.root / "registry"), "VERSION": VERSION, "SERVE_TIMEOUT": "5", "SERVE_DELAY": "0.1", **extra}
        result = subprocess.run(["bash", SCRIPT, "packed"], cwd=self.root, env=env, text=True, capture_output=True)
        log = self.root / "registry" / "attempts"
        return result, log.read_text().split() if log.exists() else []

    def test_publishes_every_platform_before_the_launcher(self):
        result, attempts = self.publish()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(sorted(attempts[:5]), PLATFORMS)
        self.assertEqual(attempts[5:], ["rsim"])

    def test_a_failed_platform_blocks_the_launcher(self):
        result, attempts = self.publish(FAIL="rsim-c")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(sorted(attempts), PLATFORMS)

    def test_the_launcher_waits_until_npm_serves_every_platform(self):
        result, attempts = self.publish(SLOW="rsim-c", SERVED_AFTER="3")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(attempts[5:], ["rsim"])
        self.assertGreaterEqual(len((self.root / "registry/rsim-c.checks").read_text().split()), 3)

    def test_a_platform_npm_never_serves_blocks_the_launcher(self):
        result, attempts = self.publish(SLOW="rsim-c")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(sorted(attempts), PLATFORMS)
        self.assertIn("does not serve it yet", result.stdout)

    def test_every_wait_request_has_a_time_limit(self):
        self.publish()
        waits = [line for line in (self.root / "registry/requests").read_text().splitlines() if "/dev/null" in line]
        self.assertEqual(len(waits), 5)
        self.assertTrue(all("--max-time 20 " in line for line in waits), waits)

    def test_all_platforms_share_one_deadline(self):
        # Each package needs about 3 seconds: either fits in 5 seconds alone, but not both.
        result, attempts = self.publish(SLOW="rsim-a rsim-b", SERVED_AFTER="4", SERVE_DELAY="1", SERVE_TIMEOUT="5")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(sorted(attempts), PLATFORMS)
        self.assertIn("rsim-b@0.8.0 but does not serve it yet", result.stdout)

    def test_a_rerun_skips_identical_packages(self):
        self.register("rsim-a", (self.root / "packed/platform/rsim-a.tgz").read_bytes())
        result, attempts = self.publish()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn("rsim-a", attempts)
        self.assertEqual(attempts[-1], "rsim")

    def test_different_published_contents_stop_the_release(self):
        self.register("rsim-a", b"something else")
        result, attempts = self.publish()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("different contents", result.stdout)
        self.assertNotIn("rsim", attempts)

    def test_a_wrong_version_stops_the_release(self):
        self.pack("platform", "rsim-a", "0.7.9")
        result, attempts = self.publish()
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("rsim", attempts)

    def test_a_missing_platform_publishes_nothing(self):
        (self.root / "packed/platform/rsim-a.tgz").unlink()
        result, attempts = self.publish()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(attempts, [])


if __name__ == "__main__":
    unittest.main()
