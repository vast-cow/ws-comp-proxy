import assert from 'node:assert/strict';
import { test } from 'node:test';
import { nextVersion } from './release.mjs';

test('starts at v0.0.1 and ignores non-stable or malformed tags', () => {
  assert.equal(nextVersion([]), 'v0.0.1');
  assert.equal(nextVersion([
    '1.0.0', 'other', 'v1.0', 'v01.0.0', 'v1.02.0', 'v1.0.03',
    'v1.0.0-beta', 'v1.0.0+build', 'v1.0.0\n',
  ]), 'v0.0.1');
});

test('compares components numerically and increments only the patch', () => {
  const cases = [
    [['v0.0.1'], 'v0.0.2'],
    [['v0.0.9', 'v0.0.2'], 'v0.0.10'],
    [['v0.9.99', 'v0.9.100'], 'v0.9.101'],
    [['v1.2.3', 'v0.200.1000', 'v1.1.99', 'v1.2.3'], 'v1.2.4'],
    [['v1.10.0', 'v1.2.3'], 'v1.10.1'],
    [['v2.3.9007199254740993'], 'v2.3.9007199254740994'],
  ];
  for (const [tags, expected] of cases) assert.equal(nextVersion(tags), expected);
});
