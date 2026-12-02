"""Exercise CI mutation pass orchestration and repair report merging."""

import json
import os
import tempfile
import unittest
from pathlib import Path

import mutants_ci
from mutants_fixture import fixture_env, git


def executable(path, text):
    path.write_text(text)
    path.chmod(0o755)


class CiRunnerTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.runner_temp = self.root / "runner-temp"
        self.runner_temp.mkdir()
        (self.root / "bin").mkdir()
        self.git("init", "-q", "-b", "main")
        self.git("config", "user.name", "CI test")
        self.git("config", "user.email", "ci@example.invalid")
        self.git("config", "commit.gpgsign", "false")
        self.base = self.commit("src/lib.rs", "pub fn answer() -> u8 { 1 }\n")

        self.fake_cargo = self.root / "bin/cargo"
        executable(
            self.fake_cargo,
            "#!/usr/bin/env bash\n"
            "set -euo pipefail\n"
            'printf "%s" "${FAKE_LIST_OUTPUT:-}"\n',
        )
        self.fake_runner = self.root / "fake-mutants-run.sh"
        executable(
            self.fake_runner,
            "#!/usr/bin/env bash\n"
            "set -euo pipefail\n"
            'printf "out=%s inc=%s args=%s\\n" "$MUTANTS_OUT_DIR" "${CARGO_INCREMENTAL:-unset}" "$*" >> "$FAKE_RUN_LOG"\n'
            'mkdir -p "$MUTANTS_OUT_DIR/mutants.out"\n'
            'if [ "$MUTANTS_OUT_DIR" = "target/mutants" ]; then\n'
            '  printf "%s" "${FAKE_LIB_MISSED:-}" > "$MUTANTS_OUT_DIR/mutants.out/missed.txt"\n'
            '  printf "%s" "${FAKE_LIB_TIMEOUT:-}" > "$MUTANTS_OUT_DIR/mutants.out/timeout.txt"\n'
            '  if [ -n "${FAKE_LIB_OUTCOMES:-}" ]; then printf "%s" "$FAKE_LIB_OUTCOMES" > "$MUTANTS_OUT_DIR/mutants.out/outcomes.json"; fi\n'
            '  exit "${FAKE_LIB_EXIT:-0}"\n'
            "else\n"
            '  printf "%s" "${FAKE_BIN_MISSED:-}" > "$MUTANTS_OUT_DIR/mutants.out/missed.txt"\n'
            '  printf "%s" "${FAKE_BIN_TIMEOUT:-}" > "$MUTANTS_OUT_DIR/mutants.out/timeout.txt"\n'
            '  if [ -n "${FAKE_BIN_OUTCOMES:-}" ]; then printf "%s" "$FAKE_BIN_OUTCOMES" > "$MUTANTS_OUT_DIR/mutants.out/outcomes.json"; fi\n'
            '  exit "${FAKE_BIN_EXIT:-0}"\n'
            "fi\n",
        )
        self.env = {
            **fixture_env(),
            "PATH": str(self.root / "bin") + os.pathsep + os.environ["PATH"],
            "RUNNER_TEMP": str(self.runner_temp),
            "FAKE_RUN_LOG": str(self.root / "run.log"),
            "CARGO_INCREMENTAL": "0",
        }

    def git(self, *args):
        return git(self.root, *args).strip()

    def commit(self, path, contents):
        target = self.root / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(contents)
        self.git("add", "--", path)
        self.git("commit", "-qm", "fixture")
        return self.git("rev-parse", "HEAD")

    def run_log(self):
        log = self.root / "run.log"
        return log.read_text().splitlines() if log.exists() else []

    def test_diff_mode_runs_in_diff_and_unsets_cargo_incremental(self):
        head = self.commit("src/lib.rs", "pub fn answer() -> u8 { 2 }\n")
        status = mutants_ci.run_ci(
            {
                **self.env,
                "MUTATION_MODE": "diff",
                "MUTATION_BASE": self.base,
                "MUTATION_HEAD": head,
                "MUTATION_RUN_LIB": "true",
                "MUTATION_RUN_BIN": "false",
                "MUTATION_LIB_ARGS": "[]",
                "MUTATION_BIN_ARGS": "[]",
                "FAKE_LIST_OUTPUT": "src/lib.rs:1:25: replace answer -> u8 with 0\n",
            },
            cwd=self.root,
            runner_script=str(self.fake_runner),
        )
        self.assertEqual(status, 0)
        pr_diff = self.runner_temp / "pr.diff"
        self.assertIn("+pub fn answer() -> u8 { 2 }", pr_diff.read_text())
        self.assertEqual(
            self.run_log(),
            [f"out=target/mutants inc=unset args=--in-diff {pr_diff}"],
        )

    def test_diff_mode_falls_back_to_owning_files_when_diff_has_zero_mutants(self):
        head = self.commit("src/lib.rs", "pub(crate) fn answer() -> u8 { 1 }\n")
        status = mutants_ci.run_ci(
            {
                **self.env,
                "MUTATION_MODE": "diff",
                "MUTATION_BASE": self.base,
                "MUTATION_HEAD": head,
                "MUTATION_RUN_LIB": "true",
                "MUTATION_RUN_BIN": "false",
                "MUTATION_LIB_ARGS": json.dumps(["--file", "src/lib.rs"]),
                "MUTATION_BIN_ARGS": "[]",
                "FAKE_LIST_OUTPUT": "",
            },
            cwd=self.root,
            runner_script=str(self.fake_runner),
        )
        self.assertEqual(status, 0)
        self.assertEqual(
            self.run_log(),
            ["out=target/mutants inc=unset args=--file src/lib.rs"],
        )

    def test_diff_mode_on_merge_commit_diffs_against_first_parent(self):
        self.git("checkout", "-qb", "feature")
        pr_head = self.commit("src/feature.rs", "pub fn feat() -> u8 { 7 }\n")
        self.git("checkout", "-q", "main")
        main_tip = self.commit("src/lib.rs", "// main advanced\npub fn answer() -> u8 { 1 }\n")
        self.git("merge", "--no-ff", "-m", "PR merge", "feature")

        status = mutants_ci.run_ci(
            {
                **self.env,
                "MUTATION_MODE": "diff",
                "MUTATION_BASE": self.base,
                "MUTATION_HEAD": pr_head,
                "MUTATION_RUN_LIB": "true",
                "MUTATION_RUN_BIN": "false",
                "MUTATION_LIB_ARGS": "[]",
                "MUTATION_BIN_ARGS": "[]",
                "FAKE_LIST_OUTPUT": "src/feature.rs:1:23: replace feat -> u8 with 0\n",
            },
            cwd=self.root,
            runner_script=str(self.fake_runner),
        )
        self.assertEqual(status, 0)
        self.assertEqual(
            mutants_ci.pr_diff_base(self.base, pr_head, cwd=self.root, env=self.env),
            main_tip,
        )
        pr_diff = (self.runner_temp / "pr.diff").read_text()
        self.assertIn("src/feature.rs", pr_diff)
        self.assertNotIn("main advanced", pr_diff)

    def test_full_mode_merges_lib_and_bin_repair_reports_on_survivors(self):
        lib_outcomes = json.dumps(
            {
                "outcomes": [{"scenario": "lib-1"}],
                "total_mutants": 10,
                "missed": 1,
                "caught": 8,
                "timeout": 1,
                "unviable": 0,
                "success": False,
                "start_time": "2026-12-05T09:17:00Z",
                "end_time": "2026-12-05T09:40:00Z",
                "cargo_mutants_version": "27.1.0",
            }
        )
        bin_outcomes = json.dumps(
            {
                "outcomes": [{"scenario": "bin-1"}],
                "total_mutants": 2,
                "missed": 1,
                "caught": 1,
                "timeout": 0,
                "unviable": 0,
                "success": False,
                "start_time": "2026-12-05T09:40:01Z",
                "end_time": "2026-12-05T09:40:25Z",
                "cargo_mutants_version": "27.1.0",
            }
        )
        status = mutants_ci.run_ci(
            {
                **self.env,
                "MUTATION_MODE": "full",
                "MUTATION_RUN_LIB": "true",
                "MUTATION_RUN_BIN": "true",
                "MUTATION_LIB_ARGS": "[]",
                "MUTATION_BIN_ARGS": "[]",
                "FAKE_LIB_EXIT": "2",
                "FAKE_BIN_EXIT": "2",
                "FAKE_LIB_MISSED": "src/lib.rs:1: missed lib\n",
                "FAKE_BIN_MISSED": "src/main.rs:1: missed bin\n",
                "FAKE_LIB_TIMEOUT": "src/lib.rs:2: timeout lib\n",
                "FAKE_LIB_OUTCOMES": lib_outcomes,
                "FAKE_BIN_OUTCOMES": bin_outcomes,
            },
            cwd=self.root,
            runner_script=str(self.fake_runner),
        )
        self.assertEqual(status, 2)
        self.assertEqual(
            self.run_log(),
            [
                "out=target/mutants inc=unset args=",
                "out=target/mutants-bin inc=unset args=--config .cargo/mutants-bin.toml",
            ],
        )
        report_dir = self.runner_temp / "mutation-repair"
        self.assertEqual(
            (report_dir / "missed.txt").read_text(),
            "src/lib.rs:1: missed lib\nsrc/main.rs:1: missed bin\n",
        )
        self.assertEqual(
            (report_dir / "timeout.txt").read_text(),
            "src/lib.rs:2: timeout lib\n",
        )
        merged = json.loads((report_dir / "outcomes.json").read_text())
        self.assertEqual(merged["total_mutants"], 12)
        self.assertEqual(merged["missed"], 2)
        self.assertEqual(merged["caught"], 9)
        self.assertEqual(merged["timeout"], 1)
        self.assertFalse(merged["success"])
        self.assertEqual(len(merged["outcomes"]), 2)
        self.assertEqual(merged["start_time"], "2026-12-05T09:17:00Z")
        self.assertEqual(merged["end_time"], "2026-12-05T09:40:25Z")

    def test_infrastructure_error_aborts_immediately(self):
        status = mutants_ci.run_ci(
            {
                **self.env,
                "MUTATION_MODE": "full",
                "MUTATION_RUN_LIB": "true",
                "MUTATION_RUN_BIN": "true",
                "MUTATION_LIB_ARGS": "[]",
                "MUTATION_BIN_ARGS": "[]",
                "FAKE_LIB_EXIT": "75",
            },
            cwd=self.root,
            runner_script=str(self.fake_runner),
        )
        self.assertEqual(status, 75)
        self.assertEqual(self.run_log(), ["out=target/mutants inc=unset args="])
        self.assertFalse((self.runner_temp / "mutation-repair").exists())


if __name__ == "__main__":
    unittest.main()
