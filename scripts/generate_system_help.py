"""Build mysql.help_* from the versioned wodenbase SQL reference."""
import argparse
import collections
from pathlib import Path
import re

ROOT = Path(__file__).resolve().parents[1]
TARGET = ROOT / "src/engine/system_help.tsv"


def topics():
    for section in ("function", "statement"):
        for path in sorted((ROOT / "docs" / section).glob("*/*.md"), key=Path.as_posix):
            text = path.read_text(encoding="utf-8")
            title = re.match(r"^# `([^`]+)`\s*$", text, re.M)
            summary = re.search(r"^## Description\s*\n(.+?)(?:\n\s*\n|\Z)", text, re.M | re.S)
            if not title or not summary:
                continue
            description = " ".join(summary[1].split())
            sample = re.search(r"^## Examples?\b.*?^```sql\s*\n(.+?)^```", text, re.M | re.S)
            # Keep line breaks in SQL comments, literals and stored programs.
            example = sample[1].strip() if sample else ""
            name = title[1].upper()
            category = f"{section} / {path.parent.name}"
            yield section, name, category, description, example, path.relative_to(ROOT).as_posix()


def generate():
    entries = list(topics())
    names = collections.Counter(t[1] for t in entries)
    categories = sorted({t[2] for t in entries})
    rows = []
    seen = set()
    keywords = {}
    for i, category in enumerate(categories, 1):
        section, group = category.split(" / ")
        link = f"docs/{section}/{group}/README.md"
        if len(category) > 64 or not (ROOT / link).is_file():
            raise ValueError(f"Invalid help category {category} or missing {link}")
        rows.append(("category", i, category, link))
    for i, (section, name, category, description, example, link) in enumerate(entries, 1):
        label = name + "()" if names[name] > 1 and section == "function" else name
        if label in seen or len(label) > 64:
            raise ValueError(f"Invalid help topic {label} in {link}")
        seen.add(label)
        rows.append(("topic", i, label, categories.index(category) + 1, description, example, link))
        for word in sorted(set([name] + re.findall(r"[A-Z0-9_]+", name))):
            if word not in keywords:
                keywords[word] = len(keywords) + 1
                rows.append(("keyword", keywords[word], word))
            rows.append(("relation", i, keywords[word]))

    def encode(value):
        value = str(value)
        if len(value.encode("utf-8")) > 65535:
            raise ValueError("Help field exceeds TEXT capacity")
        return value.replace("\\", "\\\\").replace("\n", "\\n").replace("\t", "\\t")

    return "".join("\t".join(map(encode, row)) + "\n" for row in rows).encode("utf-8")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    data = generate()
    if not TARGET.exists() or TARGET.read_bytes() != data:
        if args.check:
            raise SystemExit("Run scripts/generate_system_help.py to refresh the native help catalog")
        TARGET.write_bytes(data)
