#!/usr/bin/env python3
"""Validate an offline graph import by building an isolated, disposable store."""

import argparse
import os
from pathlib import Path
import subprocess
import tempfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path)
    parser.add_argument("--binary", type=Path, default=Path("target/release/wodenbase"))
    parser.add_argument("--workers", type=int)
    parser.add_argument("--work-dir", type=Path, help="Existing directory for the temporary store")
    args = parser.parse_args()
    if args.work_dir is not None and not args.work_dir.is_dir():
        parser.error("--work-dir must be an existing directory")
    if args.workers is not None and not 1 <= args.workers <= 64:
        parser.error("--workers must be between 1 and 64")
    if not args.manifest.is_file() or not args.binary.is_file():
        parser.error("both the manifest and wodenbase executable must exist")

    # Reuse the real importer, including its version checks, endpoint
    # resolution, uniqueness rules, type conversion and index construction.
    env = {k: v for k, v in os.environ.items() if not k.startswith("WB_")}
    with tempfile.TemporaryDirectory(prefix="wb-graph-check-", dir=args.work_dir) as tmp:
        env.update(TMPDIR=tmp, WB_DURABILITY="strict", WB_RESTART_DISABLE="1")
        command = [str(args.binary.resolve()), "graph-import", str(args.manifest.resolve()),
                   "--data-dir", str(Path(tmp) / "data")]
        if args.workers is not None:
            command.extend(["--workers", str(args.workers)])
        return subprocess.run(command, env=env, check=False).returncode


if __name__ == "__main__":
    raise SystemExit(main())
