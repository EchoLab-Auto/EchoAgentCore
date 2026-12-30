#!/usr/bin/env python3
"""Assemble release.yml native assets from a trusted Core archive, without Git or running payloads.

Python 3.11+, Bash, GNU readelf for Linux. Set RUSTC_VERSION when packaging
away from the builder; otherwise use the local rustc as in release.yml.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import struct
import subprocess
import tarfile
import tempfile
import time
import tomllib

CORE = 'echo-agent-core-bin'
MODULE = 'agent-module-checklist'
LOCK = 'packaging/external-modules.lock'
ELF = {'x86_64': 62, 'aarch64': 183}
MACH = {'x86_64': 0x01000007, 'aarch64': 0x0100000c}


def check(ok, message):
    if not ok:
        raise ValueError(message)


def pins(root, version, panel):
    cargo = tomllib.loads((root / 'Cargo.toml').read_text())
    check(cargo['workspace']['package']['version'] == version, 'Cargo.toml version mismatch')
    locked = tomllib.loads((root / 'Cargo.lock').read_text())
    sources = [p.get('source', '') for p in locked['package'] if p['name'] == 'agent-module-panel']
    check(len(sources) == 1 and sources[0].endswith('#' + panel), 'Cargo.lock Panel SHA mismatch')

    lock = root / LOCK
    check(re.findall(r'^\s*schema=(\S+)', lock.read_text(), re.M) == ['1'], 'invalid lock schema')
    helper = ['bash', root / 'scripts/release/external-modules.sh']
    env = dict(os.environ, ECHO_EXTERNAL_MODULES_LOCK=str(lock))
    subprocess.check_output([*helper, 'validate'], env=env)
    modules = json.loads(subprocess.check_output([*helper, 'manifest-json', 'tarball'], env=env))
    check([(m['key'], m['crate']) for m in modules] == [('checklist', MODULE)],
          'tarball module lock does not match checklist payload')
    return modules


def inspect(path, system, arch):
    check(path.is_file() and not path.is_symlink(), f'expected regular binary: {path}')
    with path.open('rb') as f:
        header = f.read(64)
    error = f'not a {system}-{arch} executable: {path}'
    check(len(header) == 64, error)
    if system == 'macos':
        magic, cpu, _, kind, count, size = struct.unpack_from('<6I', header)
        check(magic == 0xfeedfacf and cpu == MACH[arch] and kind == 2
              and 0 < count * 8 <= size <= path.stat().st_size - 32, error)
        return ()
    kind, machine = struct.unpack_from('<HH', header, 16)
    check(header[:7] == b'\x7fELF\x02\x01\x01' and header[7] in (0, 3)
          and kind in (2, 3) and machine == ELF[arch], error)
    # Cross-architecture: never infer the target baseline from the packaging host.
    info = subprocess.check_output(['readelf', '-WlV', path], env=dict(os.environ, LC_ALL='C'))
    check(b'Requesting program interpreter:' in info, error)
    versions = re.findall(rb'Name: GLIBC_(\d+\.\d+(?:\.\d+)?)\s', info)
    check(versions, f'cannot determine glibc requirement: {path}')
    return max(tuple(map(int, v.split(b'.'))) for v in versions)


def assemble(args):
    root, web, out = args.core, args.web.resolve(), args.out.resolve()
    check(root.is_absolute(), 'Core source must be absolute')
    check(re.fullmatch(r'[0-9]+\.[0-9]+\.[0-9]+(?:-[\w.-]+)?(?:\+[\w.-]+)?', args.version, re.ASCII),
          'expected release version without v')
    for sha in (args.revision, args.panel):
        check(re.fullmatch('[0-9a-f]{40}', sha), 'expected full lowercase commit SHA')
    system, arch = args.target.split('-')
    modules = pins(root, args.version, args.panel)
    core, checklist = args.bin.resolve() / CORE, args.bin.resolve() / MODULE
    minimum = max(inspect(p, system, arch) for p in (core, checklist))
    check((web / 'index.html').is_file(), 'missing web/index.html')
    for tree in (web, root / 'skills'):
        check(tree.is_dir() and not out.is_relative_to(tree.resolve()), f'invalid input tree: {tree}')
    rustc = os.getenv('RUSTC_VERSION') or subprocess.check_output(['rustc', '--version'], text=True).split()[1]
    manifest = dict(schema=1, version=args.version, platform=system, arch=arch,
                    revision=args.revision, panel_revision=args.panel,
                    external_modules_lock=LOCK, external_modules=modules,
                    glibc_min='.'.join(map(str, minimum)), rustc=rustc,
                    built_at=time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime()))
    name = f'echo-agent-core-{args.version}-{args.target}.tar.gz'
    out.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=out) as tmp:
        archive = Path(tmp) / name
        metadata = Path(tmp) / 'manifest.json'
        metadata.write_text(json.dumps(manifest, indent=2) + '\n')
        with tarfile.open(archive, 'w:gz', dereference=False) as tar:
            def normalize(entry):
                check(entry.isfile() or entry.isdir(), f'unsupported link or special file: {entry.name}')
                entry.uid = entry.gid = 0
                entry.uname = entry.gname = ''
                executable = entry.name.startswith(('bin/', 'modules/')) or (
                    entry.name.startswith(('skills/', 'web/')) and entry.mode & 0o111)
                entry.mode = 0o755 if entry.isdir() or executable else 0o644
                return entry

            def directory(path):
                entry = tarfile.TarInfo(path)
                entry.type = tarfile.DIRTYPE
                tar.addfile(normalize(entry))

            directory('bin')
            tar.add(core, 'bin/' + CORE, filter=normalize)
            tar.add(web, 'web', filter=normalize)
            tar.add(root / 'skills', 'skills', filter=normalize)
            for folder, source in [('config', root / 'config/echo-agent-core.toml'),
                                   ('systemd', root / 'packaging/systemd/echo-agent-core.service.in')]:
                check(source.is_file(), f'missing template: {source}')
                directory(folder)
                tar.add(source, folder + '/' + source.name, filter=normalize)
            directory('modules')
            directory('modules/' + MODULE)
            tar.add(checklist, f'modules/{MODULE}/{MODULE}', filter=normalize)
            tar.add(metadata, 'manifest.json', filter=normalize)
        with archive.open('rb') as f:
            digest = hashlib.file_digest(f, 'sha256').hexdigest()
        sidecar = Path(tmp) / (name + '.sha256')
        sidecar.write_text(f'{digest}  {name}\n')
        archive.replace(out / name)
        sidecar.replace(out / sidecar.name)
    print(out / name)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('core', type=Path)
    parser.add_argument('target', choices=[f'{s}-{a}' for s in ('linux', 'macos') for a in ELF])
    for field in ('version', 'revision', 'panel'):
        parser.add_argument(field)
    for field in ('bin', 'web', 'out'):
        parser.add_argument(field, type=Path, metavar=field.upper() + '_DIR')
    try:
        assemble(parser.parse_args())
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError) as exc:
        parser.error(str(exc))
