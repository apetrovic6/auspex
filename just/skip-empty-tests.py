"""Exit zero only for an ordinary single-binary crate with no test entry points."""

import json
from pathlib import Path
import subprocess
import sys
import tomllib


def can_skip(package):
    metadata = subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--no-deps"],
        stderr=subprocess.DEVNULL,
    )
    for member in json.loads(metadata)["packages"]:
        if member["name"] != package:
            continue
        # Cargo discovers integration tests, explicit targets and build scripts.
        # Only the standard, implicit binary harness is simple enough to inspect.
        targets = member["targets"]
        if len(targets) != 1 or targets[0]["kind"] != ["bin"]:
            return False
        manifest = Path(member["manifest_path"])
        main = manifest.parent / "src/main.rs"
        if Path(targets[0]["src_path"]) != main:
            return False
        with manifest.open("rb") as file:
            configuration = tomllib.load(file)
        if "bin" in configuration or "test" in configuration:
            return False
        source = main.read_bytes()
        if b"ast-grep-ignore" in source:
            return False
        rule = Path(__file__).with_name("possible-tests.yml")
        return subprocess.run(
            ["ast-grep", "scan", "--rule", rule, "--stdin"],
            input=source,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        ).returncode == 0
    return False


if __name__ == "__main__":
    try:
        sys.exit(0 if can_skip(sys.argv[1]) else 1)
    except (OSError, ValueError, subprocess.SubprocessError):
        # A missing tool, unreadable/unsupported input or failed inspection must not
        # turn into missing coverage. Let the original nextest invocation decide.
        sys.exit(1)
