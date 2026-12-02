"""Execute CI mutation passes (lib and/or bin) and merge repair evidence."""

import json
import os
import subprocess
import sys
from pathlib import Path

BIN_CONFIG = ".cargo/mutants-bin.toml"
LIB_OUT_DIR = "target/mutants"
BIN_OUT_DIR = "target/mutants-bin"


def has_diff_mutants(diff_path, config_args, *, env, cwd=None):
    result = subprocess.run(
        ["cargo", "mutants", "--list", *config_args, "--in-diff", str(diff_path)],
        cwd=cwd,
        env=env,
        capture_output=True,
        text=True,
        check=True,
    )
    return any(line.strip() for line in result.stdout.splitlines())


def resolve_pass_args(mode, fallback_args, diff_path, config_args, *, env, cwd=None):
    """Return cargo-mutants scope arguments for one pass, or None to skip."""
    if mode == "full":
        return []
    if mode == "files":
        return list(fallback_args) if fallback_args else None
    if mode == "diff":
        if has_diff_mutants(diff_path, config_args, env=env, cwd=cwd):
            return ["--in-diff", str(diff_path)]
        if fallback_args:
            return list(fallback_args)
        return None
    raise ValueError(f"unsupported mutation mode: {mode}")


def merge_repair_reports(out_dirs, report_dir):
    """Merge missed.txt, timeout.txt, and outcomes.json from one or more passes."""
    report_dir = Path(report_dir)
    report_dir.mkdir(parents=True, exist_ok=True)

    for filename in ("missed.txt", "timeout.txt"):
        chunks = []
        for out_dir in out_dirs:
            source = Path(out_dir) / "mutants.out" / filename
            if source.is_file() and not source.is_symlink():
                content = source.read_text()
                if content:
                    chunks.append(content)
        if chunks:
            (report_dir / filename).write_text("".join(chunks))

    parsed = []
    for out_dir in out_dirs:
        source = Path(out_dir) / "mutants.out" / "outcomes.json"
        if source.is_file() and not source.is_symlink():
            parsed.append(json.loads(source.read_text()))

    if len(parsed) == 1:
        (report_dir / "outcomes.json").write_text(json.dumps(parsed[0], indent=2) + "\n")
    elif len(parsed) > 1:
        merged = {
            "outcomes": [item for entry in parsed for item in entry.get("outcomes", [])],
            "total_mutants": sum(entry.get("total_mutants", 0) for entry in parsed),
            "missed": sum(entry.get("missed", 0) for entry in parsed),
            "caught": sum(entry.get("caught", 0) for entry in parsed),
            "timeout": sum(entry.get("timeout", 0) for entry in parsed),
            "unviable": sum(entry.get("unviable", 0) for entry in parsed),
            "success": all(entry.get("success", False) for entry in parsed),
            "start_time": parsed[0].get("start_time"),
            "end_time": parsed[-1].get("end_time"),
            "cargo_mutants_version": parsed[0].get("cargo_mutants_version"),
        }
        (report_dir / "outcomes.json").write_text(json.dumps(merged, indent=2) + "\n")


def pr_diff_base(merge_base, head_sha, *, cwd=None, env=None):
    """Choose the git base revision whose diff against HEAD matches the checkout."""
    checked_out = subprocess.check_output(
        ["git", "rev-parse", "HEAD"], cwd=cwd, env=env, text=True
    ).strip()
    if checked_out == head_sha:
        return merge_base
    parents = subprocess.check_output(
        ["git", "rev-list", "--parents", "-n", "1", "HEAD"],
        cwd=cwd,
        env=env,
        text=True,
    ).split()[1:]
    if len(parents) >= 2 and head_sha in parents[1:]:
        return parents[0]
    return merge_base


def run_ci(env=None, *, cwd=None, runner_script="./scripts/mutants-run.sh"):
    env = dict(os.environ if env is None else env)
    # dtolnay/rust-toolchain injects CARGO_INCREMENTAL=0, disabling [profile.mutants]
    # incremental builds, while CARGO_INCREMENTAL=1 makes sccache abort.
    env.pop("CARGO_INCREMENTAL", None)

    mode = env["MUTATION_MODE"]
    run_lib = env.get("MUTATION_RUN_LIB", "false").lower() == "true"
    run_bin = env.get("MUTATION_RUN_BIN", "false").lower() == "true"
    lib_args = json.loads(env.get("MUTATION_LIB_ARGS", "[]"))
    bin_args = json.loads(env.get("MUTATION_BIN_ARGS", "[]"))
    runner_temp = Path(env["RUNNER_TEMP"])

    diff_path = None
    if mode == "diff":
        base = pr_diff_base(env["MUTATION_BASE"], env["MUTATION_HEAD"], cwd=cwd, env=env)
        diff_text = subprocess.check_output(
            ["git", "diff", base, "HEAD", "--", "src/"],
            cwd=cwd,
            env=env,
            text=True,
        )
        diff_path = runner_temp / "pr.diff"
        diff_path.parent.mkdir(parents=True, exist_ok=True)
        diff_path.write_text(diff_text)

    passes = []
    if run_lib:
        passes.append(("lib", LIB_OUT_DIR, [], lib_args))
    if run_bin:
        passes.append(("bin", BIN_OUT_DIR, ["--config", BIN_CONFIG], bin_args))

    base_dir = Path(cwd) if cwd is not None else Path.cwd()
    executed_out_dirs = []
    final_status = 0

    for label, out_dir, config_args, fallback_args in passes:
        scope_args = resolve_pass_args(
            mode, fallback_args, diff_path, config_args, env=env, cwd=cwd
        )
        if scope_args is None:
            print(f"mutants-ci: skipping {label} pass (no matching mutants)")
            continue

        pass_env = {**env, "MUTANTS_OUT_DIR": out_dir}
        cmd = [runner_script, *config_args, *scope_args]
        print(f"mutants-ci: running {label} pass: {' '.join(cmd)}", flush=True)
        result = subprocess.run(cmd, cwd=cwd, env=pass_env, check=False)
        executed_out_dirs.append(base_dir / out_dir)

        if result.returncode == 0:
            continue
        if result.returncode == 2:
            final_status = 2
            continue
        return result.returncode

    if final_status == 2 and executed_out_dirs:
        merge_repair_reports(executed_out_dirs, runner_temp / "mutation-repair")

    return final_status


if __name__ == "__main__":
    sys.exit(run_ci())
