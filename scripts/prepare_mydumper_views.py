#!/usr/bin/env python3
"""Copy a completed flat mydumper SQL dump, converting only view placeholders."""

import argparse
import re
import shutil
from pathlib import Path

# Recognize mydumper's generated DDL, never search and replace SQL in data,
# real table schemas, view definitions, procedures, or trigger bodies.
PLACEHOLDER = re.compile(
    rb"(?:/\*!\d+ SET [^\r\n]*\*/;\r?\n)*"
    rb"CREATE TABLE IF NOT EXISTS `(?P<name>[^`\r\n]+)`\(\r?\n"
    rb"`(?:[^`\r\n]|``)+` int(?:,\r?\n`(?:[^`\r\n]|``)+` int)*"
    rb"\r?\n\) ENGINE=(?P<engine>MEMORY|InnoDB);\s*"
)
SECTION = re.compile(rb"\[`([^`\r\n]+)`\.`([^`\r\n]+)`\]")
VIEW_SUFFIX = "-schema-view.sql"


def prepare(source: Path, destination: Path) -> list[str]:
    source = source.resolve(strict=True)
    if source in destination.resolve().parents:
        raise ValueError("Choose a new destination outside the source dump")
    files = {f.name: f for f in source.iterdir()}
    if any(f.is_symlink() or not f.is_file() for f in files.values()):
        raise ValueError("Expected a flat dump with regular files only")
    if "metadata" not in files or "metadata.partial" in files:
        raise ValueError("Missing final mydumper metadata")
    placeholders = {}
    section = None
    for line in files["metadata"].read_bytes().splitlines():
        if line.startswith(b"["):
            section = SECTION.fullmatch(line)
        elif re.fullmatch(rb"is_view\s*=\s*1\s*", line):
            if section is None:
                raise ValueError("Unsupported view identifier in metadata")
            db, view = section.groups()
            stem = (db + b"." + view).decode("utf-8")
            if stem in placeholders or stem + VIEW_SUFFIX not in files:
                raise ValueError(f"Missing or ambiguous uncompressed view DDL for {stem}")
            placeholders[stem] = view
    if not placeholders or len(placeholders) != sum(n.endswith(VIEW_SUFFIX) for n in files):
        raise ValueError("Expected matching view metadata and uncompressed view SQL")

    changes = {}
    for stem, view in placeholders.items():
        name = stem + "-schema.sql"
        if name not in files:
            raise ValueError(f"Missing uncompressed placeholder {name}")
        sql = files[name].read_bytes()
        match = PLACEHOLDER.fullmatch(sql)
        if not match or match["name"] != view:
            raise ValueError(f"Unexpected view placeholder in {name}")
        if match["engine"] == b"MEMORY":
            start, end = match.span("engine")
            changes[name] = sql[:start] + b"InnoDB" + sql[end:]

    # Create exclusively. Copy metadata last so an interrupted copy is incomplete.
    destination.mkdir(mode=0o700)
    try:
        for name, path in files.items():
            if name in changes:
                (destination / name).write_bytes(changes[name])
            elif name != "metadata":
                shutil.copyfile(path, destination / name)
        shutil.copyfile(files["metadata"], destination / "metadata")
    except BaseException:
        shutil.rmtree(destination)
        raise
    return sorted(changes)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("destination", type=Path)
    args = parser.parse_args()
    try:
        for changed in prepare(args.source, args.destination):
            print(f"Converted view placeholder {changed}")
    except (ValueError, OSError) as error:
        parser.error(str(error))
