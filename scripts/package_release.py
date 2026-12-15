#!/usr/bin/env python3
"""Build and package a host-native candidate with source and license evidence."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import tomllib

from build_linux_glibc217 import source_hash
from release_licenses import collect_third_party
from release_archive import backup_executable_sizes, package_prefix, runtime_files, write_archive, write_runtime_readme


ROOT = Path(__file__).resolve().parents[1]


def sha256(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def command(*args, env=None):
    return subprocess.check_output(args, cwd=ROOT, text=True, env=env).strip()


def build_provenance():
    return command("git", "rev-parse", "HEAD"), command("git", "status", "--short")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--pgo", action="store_true", help="train and apply PGO before packaging")
    parser.add_argument("--build-dir", type=Path,
                        help="new isolated build directory (use a short path for MSVC)")
    parser.add_argument("--target", help="Rust target, optionally with a cargo-zigbuild glibc suffix")
    parser.add_argument("--zig", action="store_true", help="use cargo-zigbuild for portable Linux binaries")
    args = parser.parse_args()
    if args.pgo and any(os.environ.get(name) for name in ('RUSTFLAGS', 'CARGO_ENCODED_RUSTFLAGS')):
        parser.error('PGO requires an environment without external Rust compiler flags')
    destination = args.output.resolve()
    if destination.exists():
        parser.error("--output must not already exist")
    destination.parent.mkdir(parents=True, exist_ok=True)
    before = source_hash(ROOT)
    head, status = build_provenance()
    # A source-addressed build directory prevents unrelated workspace builds
    # from replacing release executables between cargo and artifact capture.
    build_dir = Path("/tmp/mydb/release-build") / before
    if args.pgo:
        build_dir = destination.parent / (destination.name + "-build")
    if args.build_dir:
        build_dir = args.build_dir.resolve()
        if build_dir.exists():
            parser.error("--build-dir must not already exist")
    env = dict(os.environ, TMPDIR="/tmp/mydb", CARGO_TARGET_DIR=str(build_dir))
    client_manifest = ROOT / "clients/wodenbase-cli/Cargo.toml"
    rust = command("rustc", "-vV")
    host = next(line.removeprefix("host: ") for line in rust.splitlines() if line.startswith("host: "))
    target_arg = args.target or host
    target = target_arg.split('.2.', 1)[0]
    metadata = json.loads(command("cargo", "metadata", "--locked", "--features", "tools",
                                  "--filter-platform", target, "--format-version", "1", env=env))
    client_metadata = json.loads(command("cargo", "metadata", "--manifest-path", str(client_manifest),
                                         "--locked", "--filter-platform", target, "--format-version", "1", env=env))
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["package"]["version"]
    prefix = package_prefix(version, target)
    with tempfile.TemporaryDirectory(prefix="candidate-", dir=destination.parent) as temporary:
        stage = Path(temporary)
        payload = stage / prefix
        payload.mkdir()
        collect_third_party(ROOT, payload, metadata, extra_metadata=[client_metadata],
                            extra_lockfiles=[ROOT / "clients/wodenbase-cli/Cargo.lock"])
        cargo_build = ["cargo", "zigbuild" if args.zig else "build"]
        commands = [[*cargo_build, "--locked", "--release", "--target", target_arg, "--features", "tools",
                     "--bin", "wodenbase", "--bin", "wodenbase-backup"],
                    [*cargo_build, "--manifest-path", str(client_manifest), "--locked", "--release", "--target", target_arg]]
        pgo = {"enabled": False}
        if args.pgo:
            from release_pgo import build
            pgo = build(ROOT, build_dir, env, commands, target)
        else:
            for build_command in commands:
                subprocess.run(build_command, cwd=ROOT, env=env, check=True)
        binary_dir = Path(metadata["target_directory"]) / target / "release"
        for name in ["wodenbase", "wodenbase-backup", "wodenbase-cli"]:
            executable = name + (".exe" if os.name == "nt" else "")
            shutil.copy2(binary_dir / executable, payload / executable)
        shutil.copy2(ROOT / "LICENSE", payload / "LICENSE")
        linux = 'linux' in target
        write_runtime_readme(payload, version, windows=os.name == "nt", linux=linux)
        contents = runtime_files(payload, windows=os.name == "nt", linux=linux)
        executable_sizes = backup_executable_sizes(payload, windows=os.name == "nt")
        if source_hash(ROOT) != before:
            raise SystemExit("source changed during build; candidate was not published")
        manifest = {"schema_version": 2, "version": version, "host": target,
                    "pgo": pgo, "compiler_host": host, "build_target": target_arg,
                    "source_sha256": before, "head": head,
                    "worktree_status": status,
                    "rustc": rust, "profile": "release", "features": ["default", "tools"],
                    "cargo_lock_sha256": sha256(ROOT / "Cargo.lock"),
                    "client_cargo_lock_sha256": sha256(ROOT / "clients/wodenbase-cli/Cargo.lock"),
                    "release_binaries": ["wodenbase", "wodenbase-backup", "wodenbase-cli"],
                    "executable_sizes_bytes": executable_sizes,
                    "packager_sha256": sha256(Path(__file__).resolve()),
                    "archive_writer_sha256": sha256(Path(__file__).with_name("release_archive.py")),
                    "license_collector_sha256": sha256(Path(__file__).with_name("release_licenses.py")),
                    "files": {name: sha256(path) for name, path in sorted(contents.items())}}
        (stage / f"{prefix}.build-manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
        shutil.copy2(ROOT / "Cargo.lock", stage / f"wodenbase-{version}.Cargo.lock")
        shutil.copy2(client_manifest.with_name("Cargo.lock"), stage / f"wodenbase-{version}-cli.Cargo.lock")
        archive = stage / (prefix + (".zip" if os.name == "nt" else ".tar.gz"))
        write_archive(archive, prefix, contents)
        (stage / "SHA256SUMS").write_text(''.join(f"{sha256(p)}  {p.name}\n"
                                                for p in sorted(stage.iterdir()) if p.is_file()))
        destination.mkdir()
        for path in stage.iterdir():
            shutil.move(str(path), destination / path.name)
    print(json.dumps({"candidate": str(destination), "source_sha256": before, "host": target}))


if __name__ == "__main__":
    main()
