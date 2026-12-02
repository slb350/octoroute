"""Exercise mutation admission against real, isolated Git histories."""

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from mutants_fixture import fixture_env, git, run_git

SCRIPT = Path(__file__).with_name("mutants_scope.py")
ZERO = "0" * 40


class MutationScopeTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.git("init", "-q", "-b", "main")
        self.git("config", "user.name", "Scope test")
        self.git("config", "user.email", "scope@example.invalid")
        self.git("config", "commit.gpgsign", "false")
        self.base = self.commit("README.md", "initial\n")

    def git(self, *args):
        return git(self.root, *args).strip()

    def commit(self, path, contents):
        target = self.root / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(contents)
        self.stage(path)
        self.git("commit", "-qm", "fixture")
        return self.git("rev-parse", "HEAD")

    def stage(self, path):
        ignored = run_git(self.root, "check-ignore", "--", path)
        self.assertEqual(ignored.returncode, 1, f"fixture path is ignored: {path}")
        self.git("add", "--", path)

    def scope(self, event, payload):
        event_file = self.root / "event.json"
        event_file.write_text(json.dumps(payload))
        result = subprocess.run(
            [sys.executable, str(SCRIPT), event, str(event_file)],
            cwd=self.root,
            env=fixture_env(),
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        outputs = dict(line.split("=", 1) for line in result.stdout.splitlines())
        self.assertEqual(
            set(outputs),
            {"run", "mode", "base", "head", "run_lib", "run_bin", "lib_args", "bin_args"},
        )
        mode = outputs["mode"]
        self.assertIn(mode, ["none", "diff", "files", "full"])
        self.assertEqual(outputs["run"], str(mode != "none").lower())
        return {
            "run": outputs["run"] == "true",
            "mode": mode,
            "base": outputs["base"],
            "head": outputs["head"],
            "run_lib": outputs["run_lib"] == "true",
            "run_bin": outputs["run_bin"] == "true",
            "lib_args": json.loads(outputs["lib_args"]),
            "bin_args": json.loads(outputs["bin_args"]),
        }

    def pr(self, base, head):
        return self.scope(
            "pull_request",
            {"pull_request": {"base": {"sha": base}, "head": {"sha": head}}},
        )

    def test_push_events_always_skip_mutation_testing(self):
        before = self.git("rev-parse", "HEAD")
        after = self.commit("src/lib.rs", "pub fn answer() -> u8 { 42 }\n")
        for payload in [
            {"before": before, "after": after},
            {"before": ZERO, "after": after},
            {"before": after, "after": ZERO, "deleted": True},
        ]:
            result = self.scope("push", payload)
            self.assertEqual(result["mode"], "none")
            self.assertFalse(result["run"])
            self.assertFalse(result["run_lib"])
            self.assertFalse(result["run_bin"])

    def test_explicit_sweeps_run_full_lib_and_bin(self):
        for event in ["workflow_dispatch", "schedule"]:
            with self.subTest(event=event):
                result = self.scope(event, {})
                self.assertEqual(result["mode"], "full")
                self.assertTrue(result["run"])
                self.assertTrue(result["run_lib"])
                self.assertTrue(result["run_bin"])
                self.assertEqual(result["lib_args"], [])
                self.assertEqual(result["bin_args"], [])

    def test_pr_production_changes_select_diff_and_split_lib_vs_bin(self):
        # Library production code -> lib diff only.
        before = self.git("rev-parse", "HEAD")
        head = self.commit("src/lib.rs", "pub fn answer() -> u8 { 42 }\n")
        result = self.pr(before, head)
        self.assertEqual(result["mode"], "diff")
        self.assertEqual(result["base"], before)
        self.assertEqual(result["head"], head)
        self.assertTrue(result["run_lib"])
        self.assertFalse(result["run_bin"])

        # Changing a production string literal still triggers diff.
        before = self.commit("src/msg.rs", 'pub const MSG: &str = "alpha";\n')
        head = self.commit("src/msg.rs", 'pub const MSG: &str = "beta";\n')
        result = self.pr(before, head)
        self.assertEqual(result["mode"], "diff")
        self.assertTrue(result["run_lib"])
        self.assertFalse(result["run_bin"])

        # Binary entrypoint (`src/main.rs`) only -> bin diff only.
        before = self.git("rev-parse", "HEAD")
        head = self.commit("src/main.rs", "fn main() { println!(\"hi\"); }\n")
        result = self.pr(before, head)
        self.assertEqual(result["mode"], "diff")
        self.assertFalse(result["run_lib"])
        self.assertTrue(result["run_bin"])

        # Both lib and bin changed -> both passes enabled in diff mode.
        before = self.git("rev-parse", "HEAD")
        self.commit("src/lib.rs", "pub fn answer() -> u8 { 43 }\n")
        head = self.commit("src/main.rs", "fn main() { println!(\"bye\"); }\n")
        result = self.pr(before, head)
        self.assertEqual(result["mode"], "diff")
        self.assertTrue(result["run_lib"])
        self.assertTrue(result["run_bin"])

    def test_pr_comment_doc_and_whitespace_only_changes_skip(self):
        before = self.commit("src/example.rs", "/// Old doc.\npub fn answer() -> u8 { 42 }\n")
        for updated in [
            "/// Updated doc.\npub fn answer() -> u8 { 42 }\n",
            "/* block /* nested */ comment */\n/// Updated doc.\npub fn answer() -> u8 { 42 }\n",
            "/// Old doc.\npub fn answer() -> u8 {\n    42\n}\n",
        ]:
            with self.subTest(updated=updated):
                head = self.commit("src/example.rs", updated)
                result = self.pr(before, head)
                self.assertEqual(result["mode"], "none")
                self.assertFalse(result["run"])
                before = head

    def test_pr_inline_test_only_changes_scope_to_owning_file(self):
        template = (
            "pub fn answer() -> u8 { 42 }\n"
            "#[cfg(test)]\n"
            "mod tests {\n"
            '    #[test]\n'
            '    fn example() { assert_eq!(answer(), VALUE); let s = r##"/* } */"##; }\n'
            "}\n"
        )
        before = self.commit("src/example.rs", template.replace("VALUE", "41"))
        head = self.commit("src/example.rs", template.replace("VALUE", "42"))
        result = self.pr(before, head)
        self.assertEqual(result["mode"], "files")
        self.assertTrue(result["run_lib"])
        self.assertFalse(result["run_bin"])
        self.assertEqual(result["lib_args"], ["--file", "src/example.rs"])
        self.assertEqual(result["bin_args"], [])

        # Inline test change inside `src/main.rs` routes to bin_args only.
        main_template = (
            "fn main() {}\n"
            "#[cfg(test)]\n"
            "mod tests { #[test] fn ok() { assert_eq!(1, VALUE); } }\n"
        )
        before = self.commit("src/main.rs", main_template.replace("VALUE", "1"))
        head = self.commit("src/main.rs", main_template.replace("VALUE", "2"))
        result = self.pr(before, head)
        self.assertEqual(result["mode"], "files")
        self.assertFalse(result["run_lib"])
        self.assertTrue(result["run_bin"])
        self.assertEqual(result["lib_args"], [])
        self.assertEqual(result["bin_args"], ["--file", "src/main.rs"])

    def test_pr_owned_unit_test_siblings_and_service_tests_scope_to_production_files(self):
        self.commit("src/gateway/mod.rs", "pub mod auth;\n")
        self.commit("src/gateway/auth.rs", "pub fn check() -> bool { true }\n")
        self.commit("src/gateway/auth_tests.rs", "#[test]\nfn a() {}\n")
        self.commit("src/gateway/fabric/local_pool/mod.rs", "mod member;\n")
        self.commit("src/gateway/fabric/local_pool/member.rs", "pub fn probe() {}\n")
        self.commit("src/gateway/fabric/local_pool_probe_tests.rs", "#[test]\nfn b() {}\n")
        self.commit("src/gateway/fabric/anthropic/mod.rs", "mod request;\n")
        self.commit("src/gateway/fabric/anthropic/request.rs", "pub fn build() {}\n")
        self.commit("src/gateway/fabric/anthropic/tests/fields.rs", "#[test]\nfn c() {}\n")
        self.commit("src/gateway/fabric/service/mod.rs", "mod routing;\n")
        self.commit("src/gateway/fabric/service/routing.rs", "pub fn route() {}\n")
        self.commit("src/gateway/fabric/service/mutation_tests.rs", "#[test]\nfn d() {}\n")
        self.commit("src/gateway/fabric/service_tests/local.rs", "#[test]\nfn e() {}\n")

        cases = [
            (
                "src/gateway/auth_tests.rs",
                ["--file", "src/gateway/auth.rs", "--file", "src/gateway/mod.rs"],
            ),
            (
                "src/gateway/fabric/local_pool_probe_tests.rs",
                [
                    "--file",
                    "src/gateway/fabric/local_pool/member.rs",
                    "--file",
                    "src/gateway/fabric/local_pool/mod.rs",
                ],
            ),
            (
                "src/gateway/fabric/anthropic/tests/fields.rs",
                [
                    "--file",
                    "src/gateway/fabric/anthropic/mod.rs",
                    "--file",
                    "src/gateway/fabric/anthropic/request.rs",
                ],
            ),
            (
                "src/gateway/fabric/service/mutation_tests.rs",
                [
                    "--file",
                    "src/gateway/fabric/service/mod.rs",
                    "--file",
                    "src/gateway/fabric/service/routing.rs",
                ],
            ),
            (
                "src/gateway/fabric/service_tests/local.rs",
                [
                    "--file",
                    "src/gateway/fabric/service/mod.rs",
                    "--file",
                    "src/gateway/fabric/service/routing.rs",
                ],
            ),
        ]
        for path, expected in cases:
            with self.subTest(path=path):
                before = self.git("rev-parse", "HEAD")
                head = self.commit(path, "#[test]\nfn updated() {}\n")
                result = self.pr(before, head)
                self.assertEqual(result["mode"], "files")
                self.assertTrue(result["run_lib"])
                self.assertFalse(result["run_bin"])
                self.assertEqual(result["lib_args"], expected)

    def test_pr_diff_preserves_owning_file_fallback_for_test_repairs(self):
        # Mirrors a mutation-repair PR that widens visibility in a prod file and
        # fixes the sibling test module: mode is diff, with lib_args available as
        # fallback if the signature-only diff has zero mutants.
        self.commit("src/gateway/fabric/service/mod.rs", "mod routing;\n")
        self.commit("src/gateway/fabric/service/routing.rs", "fn dispatch() {}\n")
        before = self.commit("src/gateway/fabric/service/routing_tests.rs", "#[test]\nfn a() {}\n")
        self.commit("src/gateway/fabric/service/routing.rs", "pub(super) fn dispatch() {}\n")
        head = self.commit("src/gateway/fabric/service/routing_tests.rs", "#[test]\nfn b() {}\n")
        result = self.pr(before, head)
        self.assertEqual(result["mode"], "diff")
        self.assertTrue(result["run_lib"])
        self.assertFalse(result["run_bin"])
        self.assertEqual(
            result["lib_args"],
            [
                "--file",
                "src/gateway/fabric/service/mod.rs",
                "--file",
                "src/gateway/fabric/service/routing.rs",
            ],
        )

    def test_pr_cross_cutting_tests_and_fixtures_never_escalate_to_full(self):
        for path in [
            "tests/gateway.rs",
            "tests/gateway_suite/v4_routing.rs",
            "src/gateway/fabric/test_support.rs",
            "fixtures/request.json",
            ".cargo/mutants.toml",
            ".cargo/mutants-bin.toml",
            "docs/development.md",
        ]:
            with self.subTest(path=path):
                before = self.commit(path, "before\n")
                head = self.commit(path, "after\n")
                result = self.pr(before, head)
                self.assertEqual(result["mode"], "none")
                self.assertFalse(result["run"])

    def test_pull_request_uses_merge_base_and_ignores_unrelated_main_commits(self):
        self.git("checkout", "-qb", "feature")
        head = self.commit("README.md", "feature docs\n")
        self.git("checkout", "-q", "main")
        base = self.commit("src/main_only.rs", "pub fn on_main() -> u8 { 1 }\n")
        self.assertEqual(self.pr(base, head)["mode"], "none")

        self.git("checkout", "-q", "feature")
        self.commit("src/feature.rs", "pub fn feature() -> u8 { 2 }\n")
        head = self.commit("README.md", "tip docs\n")
        result = self.pr(base, head)
        self.assertEqual(result["mode"], "diff")
        self.assertTrue(result["run_lib"])
        self.assertFalse(result["run_bin"])

    def test_fixtures_leave_the_repository_a_hook_runs_them_in_alone(self):
        """A hook runs these tests with what git exports to it: the committing repository's GIT_DIR and GIT_INDEX_FILE, and any -c configuration. The fixtures must still act only on their own repositories."""
        git_dir = self.root / ".git"
        config, index = (
            (git_dir / "config").read_bytes(),
            (git_dir / "index").read_bytes(),
        )

        child = subprocess.run(
            [
                sys.executable,
                "-B",
                "-m",
                "unittest",
                "test_mutants_scope.MutationScopeTests.test_pull_request_uses_merge_base_and_ignores_unrelated_main_commits",
            ],
            cwd=SCRIPT.parent,
            env={
                **os.environ,
                "GIT_DIR": str(git_dir),
                "GIT_INDEX_FILE": str(git_dir / "index"),
                # Signing through `false` fails every commit that inherits it.
                "GIT_CONFIG_PARAMETERS": "'commit.gpgsign'='true' 'gpg.program'='false'",
            },
            capture_output=True,
            text=True,
            check=False,
        )

        self.assertEqual(child.returncode, 0, child.stderr)
        self.assertEqual(self.git("rev-parse", "HEAD"), self.base)
        self.assertEqual((git_dir / "config").read_bytes(), config)
        self.assertEqual((git_dir / "index").read_bytes(), index)


if __name__ == "__main__":
    unittest.main()
