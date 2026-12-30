#!/usr/bin/env python3
"""离线执行：python3 -B scripts/release/test-publish.py"""
import contextlib
import io
import json
from pathlib import Path
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import patch

sys.dont_write_bytecode = True
import publish as p

V = '0.3.14'
SHA = 'a' * 40
TAG = 'v' + V


def encode(obj):
    return json.dumps(obj).encode()


class Tests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.argv = [V, tmp.name, SHA]
        for t in p.TARGETS[:2]:
            self.core(t)
        self.protocol()
        self.release = None
        self.remote = {}
        self.writes = []
        self.commit = SHA
        self.bad_upload = False
        for stub in (patch.object(p.os, 'getenv', return_value='fake'),
                     patch.object(p.http.client, 'HTTPSConnection', side_effect=AssertionError),
                     patch.object(p.GitHub, 'request', side_effect=self.request)):
            stub.start()
            self.addCleanup(stub.stop)

    def pack(self, stem, files):
        path = self.root / (stem + '.tar.gz')
        with tarfile.open(path, 'w:gz') as tar:
            for name, data in files.items():
                m = tarfile.TarInfo(name)
                m.size = len(data)
                tar.addfile(m, io.BytesIO(data))
        (self.root / (path.name + '.sha256')).write_text(f'{p.digest(path.read_bytes())}  {path.name}\n')
        return path

    def core(self, target, **fields):
        platform, arch = target.split('-')
        m = dict(schema=1, version=V, revision=SHA, platform=platform, arch=arch)
        m.update(fields)
        return self.pack(f'echo-agent-core-{V}-{target}', {'manifest.json': encode(m),
                         'bin/echo-agent-core-bin': b'bin', 'web/index.html': b'web'})

    def protocol(self, dirty=False, corrupt=False):
        stem = 'protocol-contract-' + V
        files = {f'fixtures/{i}.json': b'{}' for i in range(8)}

        def entries():
            return [dict(path=k, bytes=len(v), sha256=p.digest(v)) for k, v in sorted(files.items())]

        files[p.INDEX] = encode(dict(count=8, fixtures=entries()))
        files[p.TS] = b'export {}'
        agg = b''.join(k.encode()+b'\0'+p.digest(v).encode()+b'\n' for k, v in sorted(files.items()))
        contract = dict(version=V, ts_file=p.TS, ts_sha256=p.digest(files[p.TS]),
                        ts_bytes=len(files[p.TS]), aggregate_sha256=p.digest(agg),
                        fixtures=dict(file=p.INDEX, count=8))
        source = dict(repository='https://github.com/'+p.REPO, commit=SHA, dirty=dirty)
        files[p.MANIFEST] = encode(dict(schema='echo-agent.protocol-contract/1', files=entries(),
                                        source=source, contract=contract))
        if corrupt:
            files[p.TS] = b'changed'
        files['SHA256SUMS'] = ''.join(f'{p.digest(v)}  {k}\n' for k,v in sorted(files.items())).encode()
        self.pack(stem, {stem+'/'+k: v for k,v in files.items()})

    def request(self, path, method='GET', data=None):
        if method != 'GET':
            self.writes.append((method, path))
        if path == '/git/ref/tags/' + TAG:
            return dict(ref='refs/tags/'+TAG, object=dict(type='tag', sha='b'*40))
        if path == '/git/tags/' + 'b'*40:
            return dict(object=dict(type='commit', sha=self.commit))
        if path == '/releases?per_page=100&page=1':
            return [self.release] if self.release else []
        if path == '/releases' and method == 'POST':
            self.assertTrue(data['draft'])
            self.release = dict(data, id=1)
            return self.release
        if path == '/releases/1/assets?per_page=100&page=1':
            return list(self.remote.values())
        if path.startswith('/releases/1/assets?name=') and method == 'POST':
            name = path.split('=')[1]
            self.assertNotIn(name, self.remote)
            self.assertEqual(data, (self.root/name).read_bytes())
            row = dict(name=name, digest='sha256:'+p.digest(data), state='uploaded')
            self.remote[name] = row
            return dict(row, digest=None) if self.bad_upload else row
        if path == '/releases/1' and method == 'PATCH':
            self.assertEqual(set(self.remote), {x.name for x in self.root.iterdir()})
            self.release.update(data)
            return self.release
        self.fail((method, path))

    def run_cli(self, publish=True):
        with contextlib.redirect_stdout(io.StringIO()) as out:
            p.main(self.argv + (['--publish'] if publish else []))
        return out.getvalue()

    def test_offline(self):
        self.assertIn('macos-aarch64', self.run_cli(False))
        p.os.getenv.assert_not_called()
        p.GitHub.request.assert_not_called()

    def test_missing_unexpected_and_checksum(self):
        for path in list(self.root.iterdir()):
            data = path.read_bytes()
            path.unlink()
            self.assertRaises(ValueError, self.run_cli)
            path.write_bytes(data)
        extra = self.root/'notes'
        extra.write_bytes(b'')
        self.assertRaises(ValueError, self.run_cli)
        extra.unlink()
        extra.symlink_to(next(self.root.glob('*.sha256')))
        self.assertRaises(ValueError, self.run_cli)
        extra.unlink()
        next(self.root.glob('*.sha256')).write_bytes(b'bad')
        self.assertRaises(ValueError, self.run_cli)
        p.os.getenv.assert_not_called()

    def test_manifest(self):
        for key in ('version', 'revision', 'arch', 'platform', 'tag'):
            self.core(p.TARGETS[0], **{key:'wrong'})
            self.assertRaises(ValueError, self.run_cli)
        self.core(p.TARGETS[0])
        self.protocol(dirty=True)
        self.assertRaises(ValueError, self.run_cli)
        self.protocol(corrupt=True)
        self.assertRaises(ValueError, self.run_cli)
        p.GitHub.request.assert_not_called()

    def test_tag_and_credentials(self):
        self.commit = 'c'*40
        self.assertRaises(ValueError, self.run_cli)
        self.assertFalse(self.writes)
        p.os.getenv.return_value = None
        self.assertRaisesRegex(ValueError, 'GH_TOKEN', self.run_cli)

    def test_resume_and_idempotence(self):
        self.bad_upload = True
        self.assertRaises(ValueError, self.run_cli)
        self.assertTrue(self.release['draft'])
        self.bad_upload = False
        self.run_cli()
        self.assertFalse(self.release['draft'])
        self.assertEqual(len(self.remote), 6)
        self.assertIn('macos-x86_64', self.release['body'])
        self.writes.clear()
        self.run_cli()
        self.assertFalse(self.writes)
        self.core('macos-x86_64')
        self.run_cli()
        self.assertEqual(len(self.writes), 3)
        self.assertNotIn('macos-x86_64', self.release['body'])

    def test_invalid_arguments_and_partial_mac(self):
        for version, sha in [('v0.3.14', SHA), ('0.3.14-rc1', SHA), (V, SHA[:12])]:
            self.assertRaises(ValueError, p.validate, self.root, version, sha)
        self.core('macos-aarch64').unlink()
        self.assertRaises(ValueError, self.run_cli)
        p.os.getenv.assert_not_called()

    def test_wrong_release_target(self):
        self.run_cli()
        self.writes.clear()
        self.release['target_commitish'] = 'e'*40
        self.assertRaises(ValueError, self.run_cli)
        self.assertFalse(self.writes)

    def test_conflict_before_repair(self):
        self.run_cli()
        self.writes.clear()
        self.remote.popitem()
        row = next(iter(self.remote.values()))
        for bad in (None, 'sha256:'+'0'*64):
            row['digest'] = bad
            self.assertRaises(ValueError, self.run_cli)
        row['name'] = 'unknown'
        self.assertRaises(ValueError, self.run_cli)
        self.assertFalse(self.writes)


if __name__ == '__main__':
    unittest.main()
