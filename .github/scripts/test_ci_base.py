import json
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import ci_base


class Interval(unittest.TestCase):
    def test_cancelled_intermediate_push_and_rename(self):
        with tempfile.TemporaryDirectory() as root:
            def git(*args):
                return subprocess.check_output(["git", "-C", root, *args])

            def commit():
                git("add", "-A")
                git("-c", "user.name=CI", "-c", "user.email=ci@example.com", "commit", "-qm", "test")
                return git("rev-parse", "HEAD").decode().strip()

            git("init", "-q", "-b", "main")
            old = Path(root, "old name")
            old.touch()
            base = commit()
            old.rename(Path(root, "new\nname"))
            cancelled = commit()
            Path(root, "latest").touch()
            head = commit()
            env = dict(GITHUB_EVENT_NAME="push", GITHUB_REF="refs/heads/main", GITHUB_SHA=head,
                       GITHUB_RUN_ID="3", GITHUB_REPOSITORY="org/repo", GITHUB_API_URL="https://api.github.com",
                       GITHUB_WORKFLOW_REF="org/repo/.github/workflows/ci.yml@refs/heads/main", GH_TOKEN="test")
            runs = [dict(id=i, head_sha=sha, conclusion=status, event="push", head_branch="main")
                    for i, sha, status in [(2, cancelled, "cancelled"), (1, base, "success")]]
            with patch.object(ci_base, "git", git), patch("urllib.request.urlopen") as request:
                request.return_value.__enter__.return_value.read.return_value = json.dumps({"workflow_runs": runs})
                paths = {"old name", "new\nname", "latest"}
                self.assertEqual(ci_base.changes(env), paths)
                request.side_effect = OSError()
                self.assertIsNone(ci_base.changes(env))
                self.assertIsNone(ci_base.changes(dict(env, GITHUB_SHA=base), lambda _: head))
                event = Path(root, "pr.json")
                event.write_text(json.dumps({"pull_request": {"head": {"sha": head}, "base": {"sha": base}}}))
                self.assertEqual(ci_base.changes(dict(env, GITHUB_EVENT_NAME="pull_request",
                                                      GITHUB_EVENT_PATH=str(event))), paths)
                for override in [dict(GITHUB_EVENT_NAME="schedule"), dict(GITHUB_EVENT_NAME="workflow_dispatch"),
                                 dict(GITHUB_REF="refs/tags/v1"), dict(RELEASE_CANDIDATE="true")]:
                    self.assertIsNone(ci_base.changes(dict(env, **override), lambda _: base))
