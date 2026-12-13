"""Two-pass release builds trained on an isolated, generic SQL application."""
import hashlib
import json
import os
from pathlib import Path
import socket
import re
import shlex
import shutil
import sys
import subprocess
import time


def zig_arguments(arguments):
    """Preserve Rust's forced profile-runtime reference through Zig's driver."""
    result = []
    index = 0
    while index < len(arguments):
        if arguments[index] == '-u' and index + 1 < len(arguments):
            result.append('-Wl,-u,' + arguments[index + 1])
            index += 2
        else:
            result.append(arguments[index])
            index += 1
    return result


def zig_environment(env):
    command = env.get('CARGO_ZIGBUILD_ZIG_COMMAND')
    if command:
        actual = [command, *shlex.split(env.get('CARGO_ZIGBUILD_ZIG_COMMAND_ARGS', ''))]
    elif subprocess.run([sys.executable, '-m', 'ziglang', 'version'],
                        env=env, capture_output=True).returncode == 0:
        actual = [sys.executable, '-m', 'ziglang']
    else:
        zig = shutil.which('zig', path=env.get('PATH'))
        if zig is None:
            raise SystemExit('PGO cross-build requires Zig or the ziglang Python package')
        actual = [zig]
    driver = str(Path(__file__).resolve())
    if any(char.isspace() for char in driver):
        raise SystemExit('cargo-zigbuild requires a release driver path without whitespace')
    return dict(env, RELEASE_PGO_ZIG_COMMAND=json.dumps(actual),
                CARGO_ZIGBUILD_ZIG_COMMAND=sys.executable,
                CARGO_ZIGBUILD_ZIG_COMMAND_ARGS=driver)


def train(binaries, work, env):
    """Exercise reads, writes, joins, aggregation, NULLs and transaction recovery."""
    work.mkdir()
    with socket.socket() as listener:
        listener.bind(('127.0.0.1', 0))
        port = listener.getsockname()[1]
    runtime = {k: v for k, v in env.items() if not k.startswith('WB_')}
    runtime.update(WB_DATA_DIR=str(work / 'data'), WB_ROOT_PASSWORD='root',
                   WB_MEMORY_TARGET='512M', WB_DURABILITY='strict',
                   WB_SHUTDOWN_TIMEOUT_MS='1000')
    client = [str(binaries['wodenbase-cli']), '--no-config', '-h127.0.0.1',
              f'-P{port}', '-uroot', '-proot', '--ssl-mode', 'REQUIRED', '-B', '-N', 'test']

    def sql(statement):
        return subprocess.check_output([*client, '-e', statement], env=runtime,
                                       cwd=work, text=True, encoding='utf-8', timeout=180)

    with (work / 'server.log').open('wb') as log:
        server = subprocess.Popen([str(binaries['wodenbase']), '--host', '127.0.0.1',
                                   '--port', str(port)], env=runtime, cwd=work,
                                  stdout=log, stderr=subprocess.STDOUT)
    try:
        deadline = time.monotonic() + 180
        while True:
            if server.poll() is not None:
                raise RuntimeError('training server exited; inspect ' + str(work / 'server.log'))
            try:
                sql('SELECT 1')
                break
            except subprocess.CalledProcessError:
                if time.monotonic() >= deadline:
                    raise TimeoutError('training startup')
                time.sleep(.2)
        sql('CREATE TABLE channels(id INT PRIMARY KEY, label VARCHAR(64), points BIGINT NOT NULL);'
            'CREATE TABLE profiles(id INT PRIMARY KEY, channel_id INT, name VARCHAR(64),'
            'rating DECIMAL(12,2), doc JSON, KEY channel_idx(channel_id));'
            'CREATE TABLE events(id INT PRIMARY KEY, user_id INT, votes INT, body VARCHAR(128),'
            'KEY user_idx(user_id));')
        sql('INSERT INTO channels VALUES ' + ','.join(f"({i},'room {i}',0)" for i in range(1, 101)))
        for batch in range(10):
            sql('INSERT INTO profiles VALUES ' + ','.join(
                f"({i},{i % 100 + 1},'user {i}',99.90,'{{\"active\":true}}')"
                for i in range(batch * 100 + 1, batch * 100 + 101)))
        # Application traffic, independent of benchmark schemas and datasets.
        for batch in range(10):
            statements = []
            for offset in range(1, 51):
                i = batch * 50 + offset
                uid, cid = i % 1000 + 1, i % 100 + 1
                statements += ['BEGIN',
                    f'SELECT name,rating,JSON_EXTRACT(doc,\'$.active\') FROM profiles WHERE id={uid}',
                    f'SELECT points FROM channels WHERE id={cid} FOR UPDATE',
                    f'UPDATE channels SET points=points+1 WHERE id={cid}',
                    f"INSERT INTO events VALUES({i},{uid},1,'message {i}')",
                    f'UPDATE events SET votes=votes+1 WHERE id={i}',
                    f'SELECT p.name,c.label FROM profiles p JOIN channels c ON c.id=p.channel_id WHERE p.id={uid}',
                    f'SELECT SUM(votes),COUNT(*) FROM events WHERE user_id={uid}',
                    'ROLLBACK' if i % 7 == 0 else 'COMMIT']
            sql(';'.join(statements))
        sql("INSERT INTO profiles VALUES(1001,NULL,'nullable',NULL,NULL);"
            "SELECT channel_id,COUNT(*),SUM(rating) FROM profiles GROUP BY channel_id ORDER BY channel_id;"
            "SELECT id FROM profiles WHERE rating IS NULL OR rating BETWEEN 90 AND 100 ORDER BY id LIMIT 20;"
            "DELETE FROM events WHERE id % 11=0;"
            "BEGIN; UPDATE profiles SET rating=0; ROLLBACK;")
        expected = 500 - 500 // 7
        if sql('SELECT COUNT(*) FROM events WHERE id % 11<>0').strip() != str(
                sum(1 for i in range(1, 501) if i % 7 and i % 11)):
            raise RuntimeError('training transaction result mismatch')
        if sql('SELECT SUM(points) FROM channels').strip() != str(expected):
            raise RuntimeError('training rollback result mismatch')
        subprocess.run([str(binaries['wodenbase-backup']), '--help'], env=runtime,
                       cwd=work, check=True, stdout=subprocess.DEVNULL)
        repository = work / 'repository'
        subprocess.run([str(binaries['wodenbase-backup']), 'init', '--repository', str(repository)],
                       env=runtime, cwd=work, check=True, stdout=subprocess.DEVNULL)
        subprocess.run([str(binaries['wodenbase-backup']), 'verify', '--repository', str(repository)],
                       env=runtime, cwd=work, check=True, stdout=subprocess.DEVNULL)
    finally:
        if server.poll() is None:
            # TerminateProcess on Windows bypasses LLVM's exit-time counters.
            # SQL shutdown follows the server's graceful drain on every host.
            try:
                sql('SHUTDOWN')
            except subprocess.CalledProcessError:
                if server.poll() is None:
                    server.kill()
                    server.wait()
                    raise
            try:
                server.wait(timeout=90)
            except subprocess.TimeoutExpired:
                server.kill()
                server.wait()
                raise RuntimeError('training server did not shut down cleanly')
    if server.returncode != 0:
        raise RuntimeError(f'training server exit {server.returncode}')
    return {'workload': 'isolated channels/profiles/events application',
            'transactions': 500, 'committed_transactions': expected,
            'checks': ['tls', 'typed-sql', 'joins', 'aggregation', 'null', 'commit', 'rollback', 'backup-cli']}


def build(root, build_dir, env, commands, target):
    if any(command[:2] == ['cargo', 'zigbuild'] for command in commands):
        env = zig_environment(env)
    work = build_dir / 'pgo'
    work.mkdir(parents=True, exist_ok=False)
    raw = work / 'raw'
    raw.mkdir()
    sysroot = Path(subprocess.check_output(['rustc', '--print', 'sysroot'], cwd=root, text=True).strip())
    host = next(line[6:] for line in subprocess.check_output(['rustc', '-vV'], cwd=root, text=True).splitlines()
                if line.startswith('host: '))
    tool = sysroot / 'lib/rustlib' / host / 'bin' / ('llvm-profdata.exe' if os.name == 'nt' else 'llvm-profdata')
    if not tool.is_file():
        raise SystemExit('PGO requires the pinned toolchain llvm-tools-preview component')
    generated = dict(env, RUSTFLAGS=f'-Cprofile-generate={raw.as_posix()}',
                     LLVM_PROFILE_FILE=str(raw / '%m-%p.profraw'))
    for command in commands:
        subprocess.run(command, cwd=root, env=generated, check=True)
    suffix = '.exe' if 'windows' in target else ''
    binary_dir = build_dir / target / 'release'
    binaries = {name: binary_dir / (name + suffix)
                for name in ('wodenbase', 'wodenbase-backup', 'wodenbase-cli')}
    training = train(binaries, work / 'training', generated)
    profiles = sorted(raw.glob('*.profraw'))
    if not profiles:
        raise RuntimeError('training produced no PGO counters')
    profile = work / 'release.profdata'
    subprocess.run([str(tool), 'merge', '-o', str(profile), *map(str, profiles)], env=env, check=True)
    summary = subprocess.check_output([str(tool), 'show', str(profile)], env=env, text=True)
    if not re.search(r'Maximum function count: [1-9][0-9]*', summary):
        raise RuntimeError('training profile contains no executed functions')
    (work / 'profile-summary.txt').write_text(summary)
    optimized = dict(env, RUSTFLAGS=f'-Cprofile-use={profile.as_posix()}')
    for command in commands:
        subprocess.run(command, cwd=root, env=optimized, check=True)
    nm = tool.with_name('llvm-nm.exe' if os.name == 'nt' else 'llvm-nm')
    for binary in binaries.values():
        symbols = subprocess.check_output([str(nm), '--defined-only', str(binary)], env=env, text=True)
        if '__llvm_profile_runtime' in symbols:
            raise RuntimeError('instrumented executable remains after PGO use pass: ' + str(binary))
    return {'enabled': True, 'scope': 'all Rust release binaries and their Rust dependencies',
            'profile_sha256': hashlib.sha256(profile.read_bytes()).hexdigest(),
            'raw_profiles': len(profiles), 'profile_summary': summary,
            'generate_rustflags': generated['RUSTFLAGS'], 'use_rustflags': optimized['RUSTFLAGS'],
            'commands': commands, 'training': training,
            'trainer_sha256': hashlib.sha256(Path(__file__).read_bytes()).hexdigest()}


if __name__ == '__main__':
    actual = json.loads(os.environ['RELEASE_PGO_ZIG_COMMAND'])
    os.execv(actual[0], [*actual, *zig_arguments(sys.argv[1:])])
