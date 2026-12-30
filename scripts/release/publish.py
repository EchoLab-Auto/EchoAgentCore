#!/usr/bin/env python3
"""校验平铺的 release 目录；仅 --publish 使用 GH_TOKEN 发布已有 vX.Y.Z 标签。"""
import argparse
import gzip
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import sys
import tarfile

REPO = 'EchoLab-Auto/EchoAgentCore'
SHA = r'[0-9a-f]{40}'
TARGETS = ('linux-x86_64', 'linux-aarch64', 'macos-x86_64', 'macos-aarch64')
TS = 'protocol.generated.ts'
INDEX = 'fixtures.index.json'
MANIFEST = 'manifest.json'


def require(ok, message):
    if not ok:
        raise ValueError(message)


def unique(pairs):
    obj = dict(pairs)
    require(len(obj) == len(pairs), 'JSON 键重复')
    return obj


def digest(data):
    return hashlib.sha256(data).hexdigest()


def check_protocol(files, manifest, version, sha):
    source, contract = manifest['source'], manifest['contract']
    require(manifest['schema'] == 'echo-agent.protocol-contract/1' and
            source['repository'] == 'https://github.com/' + REPO and
            source['commit'] == sha and source['dirty'] is False and
            contract['version'] == version, '协议版本、来源或提交不符')
    sums = files.pop('SHA256SUMS')
    expected = ''.join(f'{digest(files[p])}  {p}\n' for p in sorted(files))
    require(sums == expected.encode(), '协议 SHA256SUMS 不符')
    del files[MANIFEST]
    entries = [{'path': p, 'bytes': len(files[p]), 'sha256': digest(files[p])}
               for p in sorted(files)]
    aggregate = ''.join(f"{e['path']}\0{e['sha256']}\n" for e in entries)
    require(entries == manifest['files'] and digest(aggregate.encode()) == contract['aggregate_sha256']
            and contract['ts_file'] == TS and contract['ts_sha256'] == digest(files[TS])
            and contract['ts_bytes'] == len(files[TS]), '协议载荷与 manifest 不符')
    fixtures = [e for e in entries if e['path'].startswith('fixtures/')]
    index = json.loads(files[INDEX], object_pairs_hook=unique)
    require(contract['fixtures']['file'] == INDEX and
            contract['fixtures']['count'] == index['count'] == len(fixtures) >= 8 and
            sorted([{k: e[k] for k in ('path', 'bytes', 'sha256')} for e in index['fixtures']],
                   key=lambda e: e['path']) == fixtures, '协议夹具不完整')


def check_archive(path, version, sha, target):
    prefix = '' if target else f'protocol-contract-{version}/'
    seen, files = set(), {}
    size = 0
    with gzip.open(path, 'rb') as stream, tarfile.open(fileobj=stream, mode='r:') as archive:
        for member in archive:
            name = member.name
            require(name not in seen and not {'', '.', '..'}.intersection(name.split('/'))
                    and '\\' not in name and not re.search(r'[\x00-\x1f]', name)
                    and (member.isdir() or member.isfile()), f'非法或重复条目: {name!r}')
            seen.add(name)
            if prefix and name == prefix[:-1] and member.isdir():
                continue
            require(name.startswith(prefix), f'错误的协议包根目录: {name}')
            name = name[len(prefix):]
            if target:
                require(name == MANIFEST or name.split('/')[0] in
                        ('bin', 'web', 'skills', 'config', 'systemd', 'modules'), name)
            else:
                require(name in (TS, INDEX, MANIFEST, 'SHA256SUMS', 'fixtures') or
                        re.fullmatch(r'fixtures/[^/]+\.json', name), name)
            if member.isdir():
                continue
            size += member.size
            require(0 <= member.size and size <= (2**31 if target else 64 << 20), '包大小异常')
            if name == MANIFEST or not target:
                require(member.size <= 16 << 20, name)
                files[name] = archive.extractfile(member).read()
            elif member.size:
                files[name] = None
        # tarfile 遇到结束块会提前停止，继续读到 gzip CRC 并拒绝第二个包。
        stream.seek(archive.offset)
        padding = stream.read((1 << 20) + 1)
        require(1024 <= len(padding) <= 1 << 20 and not any(padding), 'tar 尾部异常')
    m = json.loads(files[MANIFEST], object_pairs_hook=unique)
    require(m.get('tag', 'v' + version) == 'v' + version, 'manifest tag 不符')
    if not target:
        check_protocol(files, m, version, sha)
        return
    platform, arch = target.split('-')
    require(m['schema'] == 1 and m['version'] == version and m['revision'] == sha
            and m['platform'] == platform and m['arch'] == arch, 'Core 版本、提交或目标不符')
    require({'bin/echo-agent-core-bin', 'web/index.html'} <= files.keys(), 'Core 载荷缺失')


def validate(directory, version, sha):
    require(re.fullmatch(r'(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}', version)
            and re.fullmatch(SHA, sha), '需要正式版本 X.Y.Z 和完整小写 Core SHA')
    require(not directory.is_symlink(), '产物目录不能是符号链接')
    names = set()
    for p in directory.iterdir():
        require(not p.is_symlink() and p.is_file(), f'非普通文件: {p}')
        names.add(p.name)
    assets, missing = {}, []
    for target in (*TARGETS, None):
        stem = f'echo-agent-core-{version}-{target}' if target else f'protocol-contract-{version}'
        name = stem + '.tar.gz'
        side = name + '.sha256'
        if target and target.startswith('macos-') and not names.intersection((name, side)):
            missing.append(target)
            continue
        require({name, side} <= names, f'缺少包或校验文件: {name}')
        path = directory / name
        h = hashlib.sha256()
        with path.open('rb') as handle:
            for block in iter(lambda: handle.read(1 << 20), b''):
                h.update(block)
        checksum = f'{h.hexdigest()}  {name}\n'.encode()
        with (directory / side).open('rb') as handle:
            require(handle.read(len(checksum)+1) == checksum, f'校验失败: {side}')
        check_archive(path, version, sha, target)
        assets[name], assets[side] = h.hexdigest(), digest(checksum)
    require(names == assets.keys(), f'非预期文件: {names - assets.keys()}')
    return assets, missing


class GitHub:
    def __init__(self, token):
        self.headers = {'Authorization': 'Bearer ' + token, 'User-Agent': 'EchoAgentCore-release',
                        'Accept': 'application/vnd.github+json', 'X-GitHub-Api-Version': '2022-11-28'}

    def request(self, path, method='GET', data=None):
        # 不跟随重定向，也不信任响应中的 upload_url / Link。
        upload = isinstance(data, bytes)
        host = 'uploads.github.com' if upload else 'api.github.com'
        headers = self.headers.copy()
        if data is not None:
            headers['Content-Type'] = 'application/octet-stream' if upload else 'application/json'
            if not upload:
                data = json.dumps(data).encode()
        conn = http.client.HTTPSConnection(host, timeout=180)
        try:
            conn.request(method, '/repos/' + REPO + path, data, headers)
            response = conn.getresponse()
            require(response.status in (200, 201), f'{method} {path}: HTTP {response.status}')
            return json.load(response)
        finally:
            conn.close()

    def pages(self, path):
        page = 1
        while True:
            rows = self.request(f'{path}?per_page=100&page={page}')
            require(isinstance(rows, list), 'GitHub 分页格式错误')
            yield from rows
            if len(rows) < 100:
                return
            page += 1

    def verify_tag(self, tag, sha):
        ref = self.request('/git/ref/tags/' + tag)
        require(ref['ref'] == 'refs/tags/' + tag, '远端 tag 名不符')
        obj = ref['object']
        for _ in range(10):
            if obj['type'] == 'commit':
                require(obj['sha'] == sha, '远端 tag 提交不符')
                return
            require(obj['type'] == 'tag' and re.fullmatch(SHA, obj['sha']), '非法 tag 对象')
            obj = self.request('/git/tags/' + obj['sha'])['object']
        raise ValueError('嵌套 tag 过深')


def check_asset(row, assets):
    name = row['name']
    require(name in assets and row['state'] == 'uploaded' and
            row.get('digest') == 'sha256:' + assets[name], f'远端资产冲突或摘要不可验证: {name}')
    return name


def incomplete(api, path, assets):
    pending = set(assets)
    for row in api.pages(path + '/assets'):
        name = check_asset(row, assets)
        require(name in pending, f'重复资产: {name}')
        pending.remove(name)
    return pending


def publish(api, tag, sha, directory, assets, note):
    api.verify_tag(tag, sha)
    # 按标签查询的单条接口看不到草稿。
    matches = [r for r in api.pages('/releases') if r['tag_name'] == tag]
    require(len(matches) <= 1, '同标签有多个 release')
    if matches:
        release = matches[0]
    else:
        release = api.request('/releases', 'POST', dict(tag_name=tag, target_commitish=sha,
                              name=tag, draft=True, prerelease=False, body=note))
        require(release['draft'] is True, '未创建草稿')
    require(release['tag_name'] == tag and release['prerelease'] is False and
            type(release['draft']) is bool and type(release['id']) is int, 'release 状态冲突')
    commitish = release.get('target_commitish') or ''
    if re.fullmatch(SHA, commitish):
        require(commitish == sha, 'release 指向其他提交')
    path = f"/releases/{release['id']}"
    pending = incomplete(api, path, assets)
    for name in sorted(pending):
        file = directory / name
        require(not file.is_symlink() and file.is_file(), name)
        data = file.read_bytes()
        require(digest(data) == assets[name], f'校验后文件变化: {name}')
        row = api.request(path + '/assets?name=' + name, 'POST', data)
        require(check_asset(row, assets) == name, '上传文件名不符')
        del data
    if pending or release['draft']:
        require(not incomplete(api, path, assets), '远端资产不完整')
    body = release.get('body') or ''
    marker = r'(?m)^Core platforms: missing: [^\r\n]*'
    if re.search(marker, body):
        updated = re.sub(marker, note, body)
    else:
        updated = body + ('\n' if body and not body.endswith('\n') else '') + note
    changes = {'draft': False} if release['draft'] else {}
    if updated != body:
        changes['body'] = updated
    if changes:
        api.verify_tag(tag, sha)
        result = api.request(path, 'PATCH', changes)
        require(result['tag_name'] == tag and result['draft'] is False and
                result['prerelease'] is False, '正式发布未确认')


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument('version')
    parser.add_argument('directory', type=Path)
    parser.add_argument('sha')
    parser.add_argument('--publish', action='store_true')
    args = parser.parse_args(argv)
    assets, missing = validate(args.directory, args.version, args.sha)
    tag = 'v' + args.version
    note = 'Core platforms: missing: ' + (', '.join(missing) or 'none')
    print(f'{REPO} {tag} {args.sha}: {len(assets)} assets OK; {note}')
    if args.publish:
        token = os.getenv('GH_TOKEN')
        require(token and token.isascii() and token.isprintable(), '需要有效 GH_TOKEN')
        publish(GitHub(token), tag, args.sha, args.directory, assets, note)
        print(f'https://github.com/{REPO}/releases/tag/{tag}')


if __name__ == '__main__':
    try:
        main()
    except (ValueError, OSError, http.client.HTTPException, tarfile.TarError, EOFError,
            KeyError, AttributeError, TypeError) as exc:
        sys.exit(f'发布检查失败: {exc}')
