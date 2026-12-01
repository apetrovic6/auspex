"""Run the compatibility recipe with real buf and isolated git histories."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parent.parent


class ProtoBreaking(unittest.TestCase):
    def setUp(self):
        scratch = ROOT / "target" / "proto-breaking-tests"
        scratch.mkdir(parents=True, exist_ok=True)
        self.scratch = tempfile.TemporaryDirectory(dir=scratch)
        self.addCleanup(self.scratch.cleanup)
        self.repo = Path(self.scratch.name)
        self.env = os.environ.copy()
        for key in ("CI", "GITHUB_ACTIONS", "FORGEJO_ACTIONS"):
            self.env.pop(key, None)
        self.env.update(
            GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
            GIT_AUTHOR_NAME="Proto test", GIT_AUTHOR_EMAIL="proto@example.invalid",
            GIT_COMMITTER_NAME="Proto test", GIT_COMMITTER_EMAIL="proto@example.invalid",
        )
        (self.repo / "just").mkdir()
        shutil.copyfile(ROOT / "just/proto.just", self.repo / "just/proto.just")
        (self.repo / "Justfile").write_text("mod proto 'just/proto.just'\n")
        self.git("init", "--initial-branch=master")
        self.empty = self.commit("Before the first contract")
        (self.repo / "proto").mkdir()
        (self.repo / "proto/buf.yaml").write_text(
            "version: v2\nmodules:\n  - path: .\nbreaking:\n  use:\n    - FILE\n"
        )
        self.schema = self.repo / "proto/example.proto"
        self.original = 'syntax = "proto3";\npackage example.v1;\nmessage Example { string name = 1; }\n'
        self.schema.write_text(self.original)
        self.base = self.commit("Add contract\n\nProto-Breaking: historical acknowledgement")

    def git(self, *args):
        return subprocess.run(
            ["git", *args], cwd=self.repo, env=self.env,
            text=True, capture_output=True, check=True,
        ).stdout.strip()

    def commit(self, message):
        self.git("add", "Justfile", "just/proto.just", *(["proto"] if (self.repo / "proto").exists() else []))
        self.git("-c", "commit.gpgsign=false", "commit", "--allow-empty", "-m", message)
        return self.git("rev-parse", "HEAD")

    def breaking(self, base=None, flag=None, env=None):
        command = ["just", "--color", "never", "proto::breaking", base or self.base]
        if flag:
            command.append(flag)
        result = subprocess.run(
            command, cwd=self.repo, env=self.env | (env or {}),
            text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, check=False,
        )
        return result.returncode, result.stdout

    def break_contract(self, message="Rename a field"):
        self.schema.write_text(self.original.replace("name =", "renamed ="))
        self.commit(message)

    def test_missing_local_base_warns(self):
        code, log = self.breaking("missing")
        self.assertEqual(code, 0, log)
        self.assertIn("NOT checked", log)

    def test_missing_ci_base_fails(self):
        for key in ("CI", "GITHUB_ACTIONS", "FORGEJO_ACTIONS"):
            for value in ("true", ""):
                with self.subTest(variable=key, value=value):
                    code, log = self.breaking("missing", env={key: value})
                    self.assertNotEqual(code, 0, log)
                    self.assertIn("baseline is required", log)

    def test_explicit_requirement_fails(self):
        code, log = self.breaking("missing", "--require-base")
        self.assertNotEqual(code, 0, log)
        self.assertIn("baseline is required", log)

    def test_first_contract_passes(self):
        code, log = self.breaking(self.empty, "--require-base")
        self.assertEqual(code, 0, log)
        self.assertIn("has no proto/ yet", log)

    def test_first_push_passes_explicitly(self):
        code, log = self.breaking("0" * 40, "--require-base")
        self.assertEqual(code, 0, log)
        self.assertIn("first push", log)

    def test_compatible_addition_passes(self):
        self.schema.write_text(self.original.replace("name = 1;", "name = 1; string extra = 2;"))
        self.commit("Add a field")
        code, log = self.breaking()
        self.assertEqual(code, 0, log)
        self.assertNotIn("ACKNOWLEDGED", log)

    def test_break_and_old_trailer_fail(self):
        self.break_contract()
        code, log = self.breaking()
        self.assertNotEqual(code, 0, log)
        self.assertIn('"name"', log)
        self.assertNotIn("ACKNOWLEDGED", log)

    def test_acknowledged_break_passes_with_findings(self):
        self.break_contract("Rename a field\n\nProto-Breaking: consumers migrated together")
        code, log = self.breaking()
        self.assertEqual(code, 0, log)
        self.assertIn('"name"', log)
        self.assertIn("ACKNOWLEDGED", log)
        self.assertIn("consumers migrated together", log)

    def test_acknowledgement_on_earlier_pr_commit_counts(self):
        self.commit("Plan migration\n\nProto-Breaking: coordinated migration")
        self.break_contract()
        code, log = self.breaking()
        self.assertEqual(code, 0, log)
        self.assertIn("ACKNOWLEDGED", log)

    def test_empty_trailer_does_not_acknowledge(self):
        self.break_contract("Rename a field\n\nProto-Breaking: ")
        code, log = self.breaking()
        self.assertNotEqual(code, 0, log)
        self.assertNotIn("ACKNOWLEDGED", log)

    def test_body_mention_does_not_acknowledge(self):
        self.break_contract("Proto-Breaking: not a trailer\n\nThis is only discussion.")
        code, log = self.breaking()
        self.assertNotEqual(code, 0, log)
        self.assertNotIn("ACKNOWLEDGED", log)

    def test_invalid_schema_cannot_be_acknowledged(self):
        self.schema.write_text("not a protobuf schema\n")
        self.commit("Invalid schema\n\nProto-Breaking: cannot waive execution errors")
        code, log = self.breaking()
        self.assertNotEqual(code, 0, log)
        self.assertNotIn("ACKNOWLEDGED", log)

    def test_detached_checkout_needs_no_local_master(self):
        self.git("update-ref", "refs/remotes/origin/master", self.base)
        self.git("checkout", "--detach")
        self.git("branch", "-D", "master")
        self.break_contract()
        code, log = self.breaking("origin/master", "--require-base")
        self.assertNotEqual(code, 0, log)
        self.assertIn('"name"', log)

    def test_force_push_compares_exact_nonancestor(self):
        self.git("checkout", "--orphan", "replacement")
        self.break_contract()
        self.assertNotEqual(subprocess.run(
            ["git", "merge-base", "--is-ancestor", self.base, "HEAD"],
            cwd=self.repo, env=self.env, check=False,
        ).returncode, 0)
        code, log = self.breaking(self.base, "--require-base")
        self.assertNotEqual(code, 0, log)
        self.assertIn('"name"', log)


if __name__ == "__main__":
    unittest.main(verbosity=2)
