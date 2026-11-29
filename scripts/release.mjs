import { createHash } from 'node:crypto';
import { execFileSync } from 'node:child_process';
import { appendFileSync, readFileSync, writeFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';

const platforms = [
  ['x86_64-unknown-linux-musl', 'ubuntu-24.04'],
  ['aarch64-unknown-linux-musl', 'ubuntu-24.04-arm'],
  ['x86_64-apple-darwin', 'macos-15-intel'],
  ['aarch64-apple-darwin', 'macos-15'],
  ['x86_64-pc-windows-msvc', 'windows-2025'],
  ['aarch64-pc-windows-msvc', 'windows-11-arm'],
];
const stablePattern = /^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$/;

export function nextVersion(tags) {
  let highest;
  for (const tag of tags) {
    const match = stablePattern.exec(tag);
    if (!match || match[0] !== tag) continue;
    const version = match.slice(1).map(BigInt);
    const differingIndex = highest?.findIndex((part, index) => part !== version[index]);
    if (!highest || (differingIndex >= 0 && version[differingIndex] > highest[differingIndex])) {
      highest = version;
    }
  }
  if (!highest) return 'v0.0.1';
  const [major, minor, patch] = highest;
  return `v${major}.${minor}.${patch + 1n}`;
}

function git(...args) {
  return execFileSync('git', args, { encoding: 'utf8' }).trimEnd();
}

function plannedTag() {
  const tags = git('tag', '--list').split('\n').filter((tag) => stablePattern.test(tag));
  const marker = `Release workflow run ${process.env.GITHUB_RUN_ID}`;
  const owned = tags.filter((tag) =>
    git('for-each-ref', '--format=%(contents:subject)', `refs/tags/${tag}`) === marker &&
    git('rev-parse', `refs/tags/${tag}^{commit}`) === process.env.GITHUB_SHA,
  );
  if (owned.length > 1) throw new Error('Multiple version tags belong to this run');
  return { tag: owned[0] ?? nextVersion(tags), existing: owned.length === 1, marker };
}

function packageArchives(tag) {
  const names = [];
  for (const [target] of platforms) {
    const windows = target.endsWith('msvc');
    const executable = windows ? 'codex-ws-proxy.exe' : 'codex-ws-proxy';
    const name = `codex-ws-proxy-${tag}-${target}.${windows ? 'zip' : 'tar.gz'}`;
    const dir = `artifacts/binary-${target}`;
    if (windows) {
      execFileSync('zip', ['-j', `dist/${name}`, `${dir}/${executable}`]);
    } else {
      execFileSync('chmod', ['755', `${dir}/${executable}`]);
      execFileSync('tar', ['-czf', `dist/${name}`, '-C', dir, executable]);
    }
    names.push(name);
  }
  const sums = names.sort().map((name) => `${digest(readFileSync(`dist/${name}`))}  ${name}\n`);
  writeFileSync('dist/SHA256SUMS', sums.join(''));
  return [...names, 'SHA256SUMS'];
}

function digest(bytes) {
  return createHash('sha256').update(bytes).digest('hex');
}

async function api(path, options = {}) {
  const result = await fetch(path, {
    ...options,
    redirect: 'error',
    signal: AbortSignal.timeout(120_000),
    headers: {
      Authorization: `Bearer ${process.env.GH_TOKEN}`,
      Accept: 'application/vnd.github+json',
      ...options.headers,
    },
  });
  if (!result.ok) throw new Error(`GitHub API ${options.method ?? 'GET'} returned ${result.status}`);
  return result.status === 204 ? undefined : result.json();
}

function data(method, body) {
  return { method, headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) };
}

async function findRelease(repo, tag) {
  for (let page = 1; ; page++) {
    const releases = await api(`${repo}/releases?per_page=100&page=${page}`);
    const match = releases.find((release) => release.tag_name === tag);
    if (match || releases.length < 100) return match;
  }
}

async function publish() {
  const tag = process.env.RELEASE_TAG;
  const repo = `${process.env.GITHUB_API_URL}/repos/${process.env.GITHUB_REPOSITORY}`;
  const plan = plannedTag();
  if (tag !== plan.tag) throw new Error('Remote tags changed. Start a new release run.');
  const marker = `<!-- ${plan.marker} -->`;
  let release = await findRelease(repo, tag);
  if (release && (!plan.existing || !release.body?.startsWith(marker))) {
    throw new Error('A release with this version is already owned by another run');
  }
  if (release && !release.draft) return;

  const names = packageArchives(tag);
  if (!plan.existing) {
    git('-c', 'user.name=github-actions[bot]', '-c',
      'user.email=41898282+github-actions[bot]@users.noreply.github.com',
      'tag', '-a', tag, process.env.GITHUB_SHA, '-m', plan.marker);
    git('push', 'origin', `refs/tags/${tag}:refs/tags/${tag}`);
  }

  release ??= await api(`${repo}/releases`, data('POST', {
    tag_name: tag,
    target_commitish: process.env.GITHUB_SHA,
    name: tag,
    draft: true,
    generate_release_notes: true,
    body: marker,
  }));
  const releaseUrl = `${repo}/releases/${release.id}`;
  const uploadUrl = release.upload_url.split('{', 1)[0];
  const hashes = new Map();
  for (const name of names) {
    const bytes = readFileSync(`dist/${name}`);
    const hash = `sha256:${digest(bytes)}`;
    hashes.set(name, hash);
    const asset = release.assets.find((existing) => existing.name === name);
    if (asset?.state === 'uploaded' && asset.digest === hash) continue;
    if (asset) await api(`${repo}/releases/assets/${asset.id}`, { method: 'DELETE' });
    await api(`${uploadUrl}?name=${encodeURIComponent(name)}`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/octet-stream' },
      body: bytes,
    });
  }
  const verified = await api(releaseUrl);
  if (!verified.draft || verified.assets.length !== names.length || !verified.assets.every(
    (asset) => asset.state === 'uploaded' && hashes.get(asset.name) === asset.digest,
  )) {
    throw new Error('Release assets failed verification');
  }
  await api(releaseUrl, data('PATCH', { draft: false, make_latest: 'legacy' }));
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  switch (process.argv[2]) {
    case 'plan': {
      const { tag } = plannedTag();
      const matrix = platforms.map(([target, runner]) => ({ target, runner }));
      appendFileSync(process.env.GITHUB_OUTPUT, `tag=${tag}\nmatrix=${JSON.stringify(matrix)}\n`);
      break;
    }
    case 'publish':
      await publish();
      break;
    default:
      throw new Error('Expected plan or publish');
  }
}
