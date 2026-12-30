'use strict';

// Synthetic artifacts exercise assembly and rejection only, not native binaries.
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const os = require('node:os');
const crypto = require('node:crypto');
const { spawnSync } = require('node:child_process');
const { smokeInstall } = require('./npm/smoke-install.cjs');
const root = path.resolve(__dirname, '..');
const script = path.join(__dirname, 'prepare-release.cjs');
const version = '1.2.3-test.1';
const commit = 'a'.repeat(40);
const targets = {
  'x86_64-unknown-linux-gnu': 'linux-x64-gnu', 'aarch64-unknown-linux-gnu': 'linux-arm64-gnu',
  'x86_64-unknown-linux-musl': 'linux-x64-musl', 'aarch64-unknown-linux-musl': 'linux-arm64-musl',
  'x86_64-apple-darwin': 'darwin-x64', 'aarch64-apple-darwin': 'darwin-arm64',
  'x86_64-pc-windows-msvc': 'win32-x64', 'aarch64-pc-windows-msvc': 'win32-arm64',
};
const digest = (data) => crypto.createHash('sha256').update(data).digest('hex');

function fixture(temp) {
  const inputs = path.join(temp, 'inputs');
  for (const [target, platform] of Object.entries(targets)) {
    const base = `rdh-${version}-${platform}`;
    const dir = path.join(inputs, `native-development-${target}`);
    const tree = path.join(dir, 'verified', base);
    const binary = platform.startsWith('win32') ? 'rdh-agent.exe' : 'rdh-agent';
    const bytes = Buffer.from(`#!/bin/sh\nprintf '${version}\\n'\n`);
    const license = fs.readFileSync(path.join(root, 'LICENSE'));
    fs.mkdirSync(path.join(tree, 'licenses'), {recursive: true});
    fs.writeFileSync(path.join(tree, binary), bytes, { mode: 0o755 });
    fs.writeFileSync(path.join(tree, 'PROJECT_LICENSE'), license);
    const manifest = {kind: 'native-agent-release-candidate', version, target, platform, source_commit: commit,
      source_dirty: false, features: 'all', runtime_self_check: true, release_ready: false, project_license_included: true,
      binary: {path: binary, bytes: bytes.length, sha256: digest(bytes)}, files: {
        [binary]: {kind: 'file', bytes: bytes.length, sha256: digest(bytes)},
        PROJECT_LICENSE: {kind: 'file', bytes: license.length, sha256: digest(license)},
        licenses: {kind: 'directory'},
      }};
    fs.writeFileSync(path.join(tree, 'manifest.json'), JSON.stringify(manifest));
    const raw = `${base}${binary.endsWith('.exe') ? '.exe' : ''}`;
    const archive = `${base}${binary.endsWith('.exe') ? '.zip' : '.tar.gz'}`;
    const packed = base + (binary.endsWith('.exe') ? '.sfx.exe' : '.sfx');
    for (const [name, data] of [[raw, bytes], [archive, Buffer.from('synthetic archive')], [packed, Buffer.from('sfx')]]) {
      fs.writeFileSync(path.join(dir, name), data);
      fs.writeFileSync(path.join(dir, `${name}.sha256`), `${digest(data)}  ${name}\n`);
    }
  }
  return inputs;
}

function run(inputs, output, temp) {
  return spawnSync(process.execPath, [script, inputs, output, version, commit, 'easelian/remote-device-agent'], {
    encoding: 'utf8', env: {...process.env, npm_config_cache: path.join(temp, 'npm-cache')},
  });
}

test('assembles eight checked inputs and rejects tampering or missing targets', async () => {
  const temp = fs.mkdtempSync(path.join(os.tmpdir(), 'rdh-release-assembly-'));
  try {
    const inputs = fixture(temp);
    const first = run(inputs, path.join(temp, 'ok'), temp);
    assert.equal(first.status, 0, first.stderr);
    const out = path.join(temp, 'ok');
    const outputNames = fs.readdirSync(out).sort();
    assert.equal(outputNames.length, 37);
    assert.ok(outputNames.includes('SHA256SUMS'));
    assert.ok(!outputNames.some((name) => name.endsWith('.sha256')));
    for (const name of ['install.sh', 'install.ps1']) {
      assert.deepEqual(fs.readFileSync(path.join(out, name)), fs.readFileSync(path.join(__dirname, name)));
    }
    const records = fs.readFileSync(path.join(out, 'SHA256SUMS'), 'utf8').trimEnd().split('\n');
    assert.equal(records.length, outputNames.length - 1);
    for (const record of records) {
      const match = /^([0-9a-f]{64})  ([^/]+)$/.exec(record);
      assert.ok(match, `Invalid checksum record: ${record}`);
      assert.equal(digest(fs.readFileSync(path.join(out, match[2]))), match[1]);
    }
    const tarball = path.join(out, `easelian-remote-device-agent-${version}.tgz`);
    assert.ok(fs.existsSync(tarball));
    const packageJson = spawnSync('tar', ['-xOf', tarball, 'package/package.json'], {encoding: 'utf8'});
    assert.equal(packageJson.status, 0, packageJson.stderr);
    const launcher = JSON.parse(packageJson.stdout);
    assert.equal(launcher.license, 'Apache-2.0');
    assert.deepEqual(launcher.bin, { 'rdh-agent': 'launcher.cjs' });
    const packageLicense = spawnSync('tar', ['-xOf', tarball, 'package/LICENSE']);
    assert.equal(packageLicense.status, 0, packageLicense.stderr.toString());
    assert.deepEqual(packageLicense.stdout, fs.readFileSync(path.join(root, 'LICENSE')));
    const mainFiles = spawnSync('tar', ['-tf', tarball], {encoding: 'utf8'});
    assert.equal(mainFiles.status, 0, mainFiles.stderr);
    assert.deepEqual(mainFiles.stdout.trimEnd().split('\n').sort(), [
      'package/LICENSE', 'package/launcher.cjs', 'package/package.json',
    ]);
    const current = process.platform === 'linux' && `linux-${process.arch}-${process.report.getReport().header.glibcVersionRuntime ? 'gnu' : 'musl'}`;
    await smokeInstall(out, version, Object.values(targets), current);
    const channel = JSON.parse(fs.readFileSync(path.join(out, `rdh-${version}.canary.json`)));
    assert.equal(Object.keys(channel.platforms).length, 8);
    for (const platform of Object.values(targets)) {
      const executable = platform.startsWith('win32-') ? 'rdh.exe' : 'rdh';
      const asset = `rdh-${version}-${platform}${executable.endsWith('.exe') ? '.exe' : ''}`;
      const bytes = fs.readFileSync(path.join(out, asset));
      assert.ok(records.includes(`${digest(bytes)}  ${asset}`));
      assert.ok(channel.platforms[platform].url.endsWith('/' + asset));
      const pkg = path.join(out, `easelian-remote-device-agent-${version}-${platform}.tgz`);
      const native = spawnSync('tar', ['-xOf', pkg, 'package/' + executable]);
      assert.equal(native.status, 0);
      assert.deepEqual(native.stdout, bytes);
    }
    assert.equal(channel.platforms['linux-x64-gnu'].format, 'native-binary');
    const tree = path.join(inputs, 'native-development-x86_64-unknown-linux-gnu', 'verified', `rdh-${version}-linux-x64-gnu`);
    const packed = path.join(path.dirname(path.dirname(tree)), path.basename(tree) + '.sfx');
    fs.truncateSync(packed, 5_000_001);
    const oversized = run(inputs, path.join(temp, 'oversized'), temp);
    assert.notEqual(oversized.status, 0);
    assert.match(oversized.stderr, /invalid self-extracting package size/);
    fs.writeFileSync(packed, 'sfx');
    fs.writeFileSync(path.join(tree, 'rdh-agent'), 'tampered');
    const bad = run(inputs, path.join(temp, 'bad'), temp);
    assert.notEqual(bad.status, 0);
    assert.match(bad.stderr, /Invalid (size|digest)/);
    fs.rmSync(path.join(inputs, 'native-development-x86_64-apple-darwin'), {recursive: true});
    const missing = run(inputs, path.join(temp, 'missing'), temp);
    assert.notEqual(missing.status, 0);
  } finally {
    fs.rmSync(temp, {recursive: true, force: true});
  }
});
