'use strict';

const assert = require('node:assert/strict');
const { createHash } = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');
const { packageVersions, tarballName } = require('./packages.cjs');
const { publishRelease } = require('./publish.cjs');

function fixture(t, version) {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'rdh-npm-publish-'));
  t.after(() => fs.rmSync(directory, { recursive: true, force: true }));
  const packages = packageVersions(version);
  const entries = new Map();
  for (const pkgVersion of packages) {
    const file = path.join(directory, tarballName(pkgVersion));
    fs.writeFileSync(file, pkgVersion);
    const integrity = `sha512-${createHash('sha512').update(pkgVersion).digest('base64')}`;
    entries.set(file, { pkgVersion, integrity });
  }
  const registry = new Map();
  const writes = [];
  const publish = (file, tag) => {
    const { pkgVersion, integrity } = entries.get(file);
    writes.push([pkgVersion, tag]);
    registry.set(pkgVersion, integrity);
  };
  const getIntegrity = async (pkgVersion) => registry.get(pkgVersion) ?? null;
  return { directory, packages, writes, registry, getIntegrity, publish };
}

for (const [version, tag] of [['1.2.3', 'latest'], ['1.2.3-rc.1', 'next']]) {
  test(`publishes every platform before the launcher at ${tag}, and can resume`, async (t) => {
    const { directory, packages, writes, getIntegrity, publish } = fixture(t, version);
    const nativeBuilds = packages.slice(0, -1);
    publish(path.join(directory, tarballName(nativeBuilds[0])), 'native');
    writes.length = 0;
    await publishRelease(directory, version, { getIntegrity, publish });
    assert.deepEqual(writes, [...nativeBuilds.slice(1).map((item) => [item, 'native']), [version, tag]]);
    writes.length = 0;
    await publishRelease(directory, version, { getIntegrity, publish });
    assert.deepEqual(writes, []);
  });
}

test('submits all platforms, then waits for them to become readable before publishing the launcher', async (t) => {
  const version = '1.2.3';
  const { directory, packages, writes, getIntegrity, publish } = fixture(t, version);
  let polls = 0;
  let waits = 0;
  await publishRelease(directory, version, {
    publish,
    wait: async () => { waits++; },
    getIntegrity: async (pkgVersion) => {
      if (pkgVersion === packages[0]) {
        polls++;
        if (polls === 2) assert.deepEqual(writes.map(([item]) => item), packages.slice(0, -1));
        if (polls < 3) return null;
      }
      if (pkgVersion === version) assert.equal(polls, 3);
      return getIntegrity(pkgVersion);
    },
  });
  assert.equal(waits, 1);
  assert.deepEqual(writes.at(-1), [version, 'latest']);
});

test('blocks the launcher when a platform version is absent or has different bytes', async (t) => {
  const version = '1.2.3';
  const { directory, packages, registry, getIntegrity, publish } = fixture(t, version);
  await assert.rejects(publishRelease(directory, version, {
    getIntegrity, publish: () => {}, wait: async () => {},
  }), /Versions not visible/);
  registry.set(packages[0], 'sha512-mismatch');
  await assert.rejects(publishRelease(directory, version, { getIntegrity, publish }), /integrity differs/);
  assert.equal(registry.has(version), false);
});

test('waits for published tarballs without uploading metadata-visible versions again', async (t) => {
  const version = '1.2.3-rc.1';
  const { directory, packages, registry, writes, publish } = fixture(t, version);
  const first = packages[0];
  publish(path.join(directory, tarballName(first)), 'native');
  writes.length = 0;
  let available = false;
  let waits = 0;
  t.mock.method(globalThis, 'fetch', async (input) => {
    const url = new URL(input);
    const pkgVersion = url.pathname.split('/').at(-1);
    if (!registry.has(pkgVersion)) return new Response(null, { status: 404 });
    if (url.pathname.startsWith('/tarballs/')) {
      if (pkgVersion === first && !available) return new Response(null, { status: 404 });
      return new Response(pkgVersion);
    }
    return Response.json({
      name: '@easelian/remote-device-agent', version: pkgVersion,
      dist: { integrity: registry.get(pkgVersion), tarball: `https://registry.npmjs.org/tarballs/${pkgVersion}` },
    });
  });
  await publishRelease(directory, version, {
    publish,
    wait: async () => {
      waits++;
      assert.deepEqual(writes.map(([item]) => item), packages.slice(1, -1));
      available = true;
    },
  });
  assert.equal(waits, 1);
  assert.deepEqual(writes.at(-1), [version, 'next']);
});
