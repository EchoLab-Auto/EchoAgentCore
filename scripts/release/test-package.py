#!/usr/bin/env python3
"""离线测试：临时无 .git 源码树，安装器只执行本地验包函数。"""
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import struct
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[2]
PACKAGE = ROOT / 'scripts/release/package.py'
LOCK = 'packaging/external-modules.lock'
CORE = 'echo-agent-core-bin'
MODULE = 'agent-module-checklist'
ARCH = {'arm64': 'aarch64'}.get(platform.machine(), platform.machine())
SYSTEM = 'macos' if sys.platform == 'darwin' else 'linux'
TARGET = SYSTEM + '-' + ARCH


class PackageTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.work = Path(tmp.name)
        self.root = self.work / 'core archive'
        for name in ('Cargo.toml', 'Cargo.lock', LOCK, 'scripts/release/external-modules.sh',
                     'config/echo-agent-core.toml', 'packaging/systemd/echo-agent-core.service.in'):
            (self.root / name).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / name, self.root / name)
        shutil.copytree(ROOT / 'skills', self.root / 'skills')
        self.version = tomllib.loads((self.root / 'Cargo.toml').read_text())['workspace']['package']['version']
        packages = tomllib.loads((self.root / 'Cargo.lock').read_text())['package']
        self.panel = next(p['source'].split('#')[1] for p in packages if p['name'] == 'agent-module-panel')
        self.bin = self.work / 'bin'
        self.bin.mkdir()
        for name in (CORE, MODULE):
            shutil.copyfile(shutil.which('true'), self.bin / name)
        self.web = self.work / 'web'
        self.web.mkdir()
        (self.web / 'index.html').write_text('test')
        self.out = self.work / 'out'

    def build(self, target=TARGET, version=None, revision='a'*40, panel=None, fail=False):
        cmd = [sys.executable, PACKAGE, self.root, target, version or self.version,
               revision, panel or self.panel, self.bin, self.web, self.out]
        result = subprocess.run(cmd, cwd=self.work, capture_output=True, text=True,
                                env=dict(os.environ, ECHO_EXTERNAL_MODULES_LOCK='/nonexistent',
                                         RUSTC_VERSION='1.99.0'))
        if fail:
            self.assertNotEqual(result.returncode, 0)
            self.assertFalse(list(self.out.glob('*')))
            return
        self.assertEqual(result.returncode, 0, result.stderr)
        archive = self.out / f'echo-agent-core-{self.version}-{target}.tar.gz'
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        self.assertEqual(Path(str(archive) + '.sha256').read_text(), f'{digest}  {archive.name}\n')
        return archive

    def acquire(self, archive):
        # 只取函数定义，不执行安装脚本的入口、联网、部署或启动步骤。
        script = (ROOT / 'scripts/install.sh').read_text()
        functions = []
        for name in ('sha256_file', 'json_string', 'acquire_artifact'):
            functions.append(re.search(rf'^    {name}\(\) \{{.*?^    \}}$', script, re.M | re.S).group())
        code = '\n'.join(functions) + '''
set -euo pipefail
artifact_file=$1 WORK_DIR=$2 SERVICE_PLATFORM=$3 artifact_arch=$4
VERIFY_CHECKSUM=1 INSTALL_PANEL=1 ALLOW_GLIBC_MISMATCH=0 artifact_url=''
acquire_artifact
[[ -f $BINARY_SOURCE && -f $CONFIG_TEMPLATE && -f $UNIT_TEMPLATE && -d $SKILLS_SOURCE ]]
'''
        return subprocess.run(['bash', '-c', code, 'test', archive, self.work, SYSTEM, ARCH],
                              capture_output=True, text=True)

    def test_installer(self):
        archive = self.build()
        with tarfile.open(archive) as tar:
            self.assertEqual({p.split('/')[0] for p in tar.getnames()},
                             set('bin web skills config systemd modules manifest.json'.split()))
            for p in ('bin/' + CORE, f'modules/{MODULE}/{MODULE}'):
                self.assertEqual(tar.getmember(p).mode, 0o755)
            self.assertTrue(all(m.uid == m.gid == 0 for m in tar))
            data = json.load(tar.extractfile('manifest.json'))
        self.assertEqual(data['schema'], 1)
        self.assertEqual(data['panel_revision'], self.panel)
        self.assertEqual(data['external_modules_lock'], LOCK)
        self.assertEqual(data['external_modules'][0]['commit'],
                         re.search(r'^module\s+checklist\s+\S+\s+(\w+)', (self.root / LOCK).read_text(), re.M)[1])
        result = self.acquire(archive)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f'version={self.version} platform={SYSTEM} arch={ARCH} revision=' + 'a'*40, result.stdout)
        with archive.open('ab') as f:
            f.write(b'bad')
        self.assertIn('checksum mismatch', self.acquire(archive).stderr)

    @unittest.skipUnless(SYSTEM == 'linux', 'ELF fixture')
    def test_glibc(self):
        module = self.bin / MODULE
        original = module.read_bytes()
        module.write_bytes(original.replace(b'GLIBC_', b'OTHER_'))
        self.build(fail=True)
        module.write_bytes(re.sub(rb'GLIBC_2\.\d\d\x00', b'GLIBC_2.99\x00', original))
        archive = self.build()
        with tarfile.open(archive) as tar:
            self.assertEqual(json.load(tar.extractfile('manifest.json'))['glibc_min'], '2.99')
        self.assertIn('older than the build baseline', self.acquire(archive).stderr)

    def test_mach_headers(self):
        for arch, cpu in [('aarch64', 0x0100000c), ('x86_64', 0x01000007)]:
            for name in (CORE, MODULE):
                (self.bin / name).write_bytes(struct.pack('<6I', 0xfeedfacf, cpu, 0, 2, 1, 32) + bytes(40))
            with tarfile.open(self.build('macos-' + arch)) as tar:
                self.assertEqual(json.load(tar.extractfile('manifest.json'))['glibc_min'], '')

    def test_invalid_inputs(self):
        self.build(version='v' + self.version, fail=True)
        self.build(revision='1234', fail=True)
        self.build(panel='f'*40, fail=True)
        self.build(target=SYSTEM + ('-aarch64' if ARCH == 'x86_64' else '-x86_64'), fail=True)
        self.build(target=('macos-' if SYSTEM == 'linux' else 'linux-') + ARCH, fail=True)
        (self.web / 'index.html').unlink()
        self.build(fail=True)

    def test_bad_lock(self):
        lock = self.root / LOCK
        original = lock.read_text()
        lock.write_text(re.sub('[0-9a-f]{40}', 'main', original))
        self.build(fail=True)
        lock.write_text(original.replace('image,tarball', 'image'))
        self.build(fail=True)


if __name__ == '__main__':
    unittest.main(verbosity=2)
