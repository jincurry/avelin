#!/usr/bin/env python3
"""Collect offline notices for the Apple Silicon macOS CI developer archive."""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import runpy


def check_archive_paths(output: Path, project: Path, files):
    # Keep upstream materials intact. Reject accidental local-path disclosures
    # before archiving, rather than editing license or source bytes.
    local = {project.resolve(), Path.home().resolve()}
    local.update(Path(os.environ[key]).resolve() for key in ("CARGO_HOME", "RUSTUP_HOME")
                 if os.environ.get(key))
    prefixes = {path.as_posix().lower().encode() for path in local if path.parent != path}
    for path in files(output):
        data = path.read_bytes().lower().replace(b"\\\\", b"/").replace(b"\\", b"/")
        if any(prefix in data for prefix in prefixes) or b"path+file://" in data:
            raise RuntimeError(f"Local path in collected evidence: {path.relative_to(output)}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    script = Path(__file__).resolve()
    args.project_root = script.parents[1]
    collector = runpy.run_path(str(script.with_name("collect-third-party.py")))
    result = collector["collect"](args, macos=True)
    check_archive_paths(args.output, args.project_root, collector["walk_files"])
    result.pop("output")
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
