"""Classify a GitHub event as no mutation work, PR diff, owning files, or full.

Policy:
- `schedule` and `workflow_dispatch` always run the full library + binary sweep.
- `push` skips mutation testing (PRs already gate changes; scheduled sweeps cover
  the full tree and avoid duplicate post-merge runs).
- `pull_request` never auto-escalates to a full sweep:
  * If non-test production code under `src/` changed, run diff-scoped mutation
    (`--in-diff`) split cleanly between library targets and `src/main.rs`.
  * Otherwise, if in-tree unit tests changed (inline or mapped sibling modules),
    run `--file` on their owning production file(s).
  * Otherwise (docs, dependencies, or cross-cutting test/fixture-only changes),
    skip on the PR and defer to the scheduled full sweep.
"""

import json
import re
import subprocess
import sys
from pathlib import Path

BIN_ENTRYPOINT = "src/main.rs"

TEST_ITEM = re.compile(
    r"#\s*\[\s*(?:(?:\w+\s*::\s*)*(?:test|rstest|test_case|case|parameterized)\b"
    r"|cfg\s*\(\s*test\s*\))[^]]*\]|\bmod\s+tests\b|\b(?:proptest|rstest)\s*!"
)
NON_CODE = re.compile(
    r'//[^\n]*|/\*|(?:b|c)?r(?P<hashes>\#{0,255})"|"(?:\\.|[^"\\])*"'
    r"|'(?:\\(?:u\{[\da-fA-F_]+\}|x[\da-fA-F]{2}|.)|[^'\\\n])'",
    re.DOTALL,
)
COMMENT_DELIMITER = re.compile(r"/\*|\*/")


def git(*args, input=None):
    return subprocess.check_output(["git", *args], input=input, text=True)


def source_parts(source):
    """Return (masked_code, code_without_comments).

    `masked_code` blanks comments and string/char literals so item/attribute scans
    ignore examples in comments and literals. `code_without_comments` blanks only
    comments so literal changes in production code are still detected.
    """
    masked = []
    no_comments = []
    position = 0
    while match := NON_CODE.search(source, position):
        start, end = match.span()
        is_comment = False
        if match[0] == "/*":
            is_comment = True
            depth = 1
            while depth and (delimiter := COMMENT_DELIMITER.search(source, end)):
                depth += 1 if delimiter[0] == "/*" else -1
                end = delimiter.end()
            if depth:
                end = len(source)
        elif match[0].startswith("//"):
            is_comment = True
        elif match["hashes"] is not None:
            terminator = '"' + match["hashes"]
            closing = source.find(terminator, end)
            end = len(source) if closing < 0 else closing + len(terminator)
        segment = source[start:end]
        blanked = re.sub(r"[^\n]", " ", segment)
        masked.extend([source[position:start], blanked])
        no_comments.extend([source[position:start], blanked if is_comment else segment])
        position = end
    masked.append(source[position:])
    no_comments.append(source[position:])
    return "".join(masked), "".join(no_comments)


def item_end(code, start):
    brackets = []
    pairs = {"(": ")", "[": "]", "{": "}"}
    for index in range(start, len(code)):
        character = code[index]
        if character in pairs:
            brackets.append(pairs[character])
        elif character in ")]}":
            if not brackets or character != brackets.pop():
                return None
            if character == "}" and not brackets:
                return index + 1
        elif character == ";" and not brackets:
            return index + 1
    return None


def split_source(source):
    """Split a Rust file into normalized non-test production code and test item slices."""
    masked, no_comments = source_parts(source)
    test_items = []
    spans = []
    end = 0
    for marker in TEST_ITEM.finditer(masked):
        if marker.start() < end:
            continue
        start = marker.start()
        attributes = re.search(r"(?:#\s*\[[^]]*\]\s*)+$", masked[:start])
        if attributes:
            start = attributes.start()
        boundary = item_end(masked, marker.end())
        end = boundary or len(source)
        spans.append((start, end))
        # Compare original slices so changed expected strings in tests are kept.
        test_items.append(source[start:end])

    prod_chunks = []
    cursor = 0
    for start, stop in spans:
        prod_chunks.append(no_comments[cursor:start])
        cursor = stop
    prod_chunks.append(no_comments[cursor:])
    prod_normalized = re.sub(r"\s+", " ", "".join(prod_chunks)).strip()
    return prod_normalized, test_items


def is_test_only_path(path):
    parts = Path(path).parts
    return (
        any(
            part
            in {"tests", "test", "test_support", "fixtures", "testdata", "snapshots"}
            or part.endswith(("_tests", "_test"))
            for part in parts[:-1]
        )
        or parts[-1] in {"tests.rs", "test.rs", "test_support.rs"}
        or path.endswith(("_test.rs", "_tests.rs", ".snap", ".snap.new"))
        or path in {".cargo/mutants.toml", ".cargo/mutants-bin.toml"}
    )


def tree_paths(revision_id):
    return set(
        git("ls-tree", "-r", "--name-only", "-z", revision_id).split("\0")[:-1]
    )


def production_files_under(directory, files):
    prefix = f"{directory}/" if directory else ""
    return sorted(
        candidate
        for candidate in files
        if candidate.startswith(prefix)
        and candidate.endswith(".rs")
        and not is_test_only_path(candidate)
    )


def owned_source_files(path, files):
    """Map an in-tree unit-test module to its owning production file(s), if unambiguous."""
    if not path.startswith("src/") or not path.endswith(".rs"):
        return None
    parts = Path(path).parts
    if any(
        part in {"test_support", "fixtures", "testdata", "snapshots"}
        for part in parts[:-1]
    ) or parts[-1] == "test_support.rs":
        return None

    # `src/.../<name>_tests/<topic>.rs` (e.g. `service_tests/local.rs`) owns `<name>/` or `<name>.rs`.
    for index in range(1, len(parts) - 1):
        part = parts[index]
        for suffix in ("_tests", "_test"):
            if not part.endswith(suffix):
                continue
            base = part[: -len(suffix)]
            if not base:
                return None
            parent = "/".join(parts[:index])
            candidate_dir = f"{parent}/{base}"
            if f"{candidate_dir}/mod.rs" in files:
                owned = production_files_under(candidate_dir, files)
                return owned or None
            direct = f"{parent}/{base}.rs"
            if direct in files and not is_test_only_path(direct):
                return [direct]
            return None

    # `src/.../<dir>/tests/<topic>.rs` owns the production files in `src/.../<dir>/`.
    if "tests" in parts[1:-1]:
        index = parts.index("tests", 1, len(parts) - 1)
        owner_dir = "/".join(parts[:index])
        owned = production_files_under(owner_dir, files)
        return owned or None

    parent = "/".join(parts[:-1])
    stem = Path(path).stem

    # `src/.../<dir>/tests.rs` or `src/.../<dir>/mutation_tests.rs` owns `<dir>/`.
    if stem in {"tests", "test", "mutation_tests", "mutation_test"}:
        if parent == "src":
            return None
        owned = production_files_under(parent, files)
        return owned or None

    # `src/.../<stem>_tests.rs` or `src/.../<stem>_test.rs`
    for suffix in ("_tests", "_test"):
        if not stem.endswith(suffix):
            continue
        base = stem[: -len(suffix)]
        if not base:
            return None
        direct = f"{parent}/{base}.rs"
        if direct in files and not is_test_only_path(direct):
            owned = [direct]
            parent_mod = f"{parent}/mod.rs"
            if parent_mod in files:
                owned.append(parent_mod)
            return owned
        prefix_parts = base.split("_")
        for count in range(len(prefix_parts), 0, -1):
            candidate_dir = f"{parent}/{'_'.join(prefix_parts[:count])}"
            if f"{candidate_dir}/mod.rs" in files:
                owned = production_files_under(candidate_dir, files)
                return owned or None
        return None

    return None


def make_result(mode, *, base="", head="", run_lib=False, run_bin=False, lib_args=None, bin_args=None):
    return {
        "run": mode != "none",
        "mode": mode,
        "base": base,
        "head": head,
        "run_lib": run_lib,
        "run_bin": run_bin,
        "lib_args": lib_args or [],
        "bin_args": bin_args or [],
    }


def changed_scope(base, head):
    changes = git("diff", "--name-status", "--no-renames", "-z", base, head).split(
        "\0"
    )[:-1]
    head_files = None
    prod_lib_changed = False
    prod_bin_changed = False
    owned_from_tests = []

    for status, path in zip(changes[::2], changes[1::2], strict=True):
        if is_test_only_path(path):
            if head_files is None:
                head_files = tree_paths(head)
            owned = owned_source_files(path, head_files)
            if owned:
                owned_from_tests.extend(owned)
            continue

        if not path.startswith("src/") or not path.endswith(".rs"):
            continue

        before = "" if status == "A" else git("show", f"{base}:{path}")
        after = "" if status == "D" else git("show", f"{head}:{path}")
        old_prod, old_tests = split_source(before)
        new_prod, new_tests = split_source(after)

        if status != "D" and old_prod != new_prod:
            if path == BIN_ENTRYPOINT:
                prod_bin_changed = True
            else:
                prod_lib_changed = True
        elif old_tests != new_tests and status != "D":
            owned_from_tests.append(path)

    lib_args = []
    bin_args = []
    for path in sorted(set(owned_from_tests)):
        if path == BIN_ENTRYPOINT:
            bin_args.extend(["--file", path])
        else:
            lib_args.extend(["--file", path])

    if prod_lib_changed or prod_bin_changed:
        return make_result(
            "diff",
            base=base,
            head=head,
            run_lib=prod_lib_changed,
            run_bin=prod_bin_changed,
            lib_args=lib_args,
            bin_args=bin_args,
        )

    if lib_args or bin_args:
        return make_result(
            "files",
            run_lib=bool(lib_args),
            run_bin=bool(bin_args),
            lib_args=lib_args,
            bin_args=bin_args,
        )

    return make_result("none")


def revision(value):
    if not re.fullmatch(r"[0-9a-fA-F]{40}|[0-9a-fA-F]{64}", value):
        raise ValueError("event must contain complete Git object IDs")
    return value


def scope(event_name, event):
    if event_name in {"schedule", "workflow_dispatch"}:
        return make_result("full", run_lib=True, run_bin=True)
    if event_name == "push":
        return make_result("none")
    if event_name == "pull_request":
        request = event["pull_request"]
        head = revision(request["head"]["sha"])
        base = git("merge-base", revision(request["base"]["sha"]), head).strip()
        return changed_scope(base, head)
    raise ValueError(f"unsupported event: {event_name}")


if __name__ == "__main__":
    result = scope(sys.argv[1], json.loads(Path(sys.argv[2]).read_text()))
    print(f"run={str(result['run']).lower()}")
    print(f"mode={result['mode']}")
    print(f"base={result['base']}")
    print(f"head={result['head']}")
    print(f"run_lib={str(result['run_lib']).lower()}")
    print(f"run_bin={str(result['run_bin']).lower()}")
    print(f"lib_args={json.dumps(result['lib_args'])}")
    print(f"bin_args={json.dumps(result['bin_args'])}")
