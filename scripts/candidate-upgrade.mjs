// Run only on a disposable hosted desktop. The test key signs copies in
// RUNNER_TEMP, never the application configuration or any uploaded asset.
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { copyFileSync, existsSync, mkdtempSync, readFileSync, unlinkSync } from 'node:fs';
import { createServer } from 'node:http';
import { join, resolve } from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { updaterTargets } from './updater-manifest.mjs';

const { platform, env } = process;
assert.equal(env.RUNNER_ENVIRONMENT, 'github-hosted');
const dir = mkdtempSync(join(env.RUNNER_TEMP, 'ff-upgrade-'));
const windows = platform === 'win32';
const mac = platform === 'darwin';
const version = JSON.parse(readFileSync('package.json')).version;
const previous = '0.2.0-alpha.8';
const [bundle, harness] = process.argv.slice(2).map(p => resolve(p));
const run = (cmd, args) => execFileSync(cmd, args, {
  encoding: 'utf8', timeout: 120000, windowsHide: true,
  env: { ...env, APPIMAGE_EXTRACT_AND_RUN: '1', COPYFILE_DISABLE: '1' },
}).trim();
const sha = file => createHash('sha256').update(readFileSync(file)).digest('hex');
const [name, digest] = {
  win32: ['FontFerry_0.2.0-alpha.8_x64-setup.exe', '18f85ce6acc52c2783d47acf4a40ed41ba11dfa7da2d1b42b4c2bbf690fa3c81'],
  darwin: ['FontFerry.app.tar.gz', 'b42fddffc06175ab7e4d371c1abebd82d03513247632bb0a39e03d6a69b7577b'],
  linux: ['FontFerry_0.2.0-alpha.8_amd64.AppImage', 'd3d279c405398fc8a2ee5722453c4ebdd64ce22dd53b6ea79723886e60f99428'],
}[platform];
const old = join(dir, name);
run('curl', ['-fsSL', '--retry', '3',
  'https://github.com/teckc/fontferry/releases/download/v' + previous + '/' + name, '-o', old]);
assert.equal(sha(old), digest);
const payload = join(dir, 'new-' + name.replace(previous, version));
let executable, expected;
if (windows) {
  executable = join(env.LOCALAPPDATA, 'FontFerry', 'fontferry.exe');
  assert(!existsSync(executable));
  run(old, ['/S']);
  assert.equal(run('pwsh', ['-NoProfile', '-Command',
    '(Get-Item "$env:LOCALAPPDATA/FontFerry/fontferry.exe").VersionInfo.ProductVersion']), previous);
  copyFileSync(join(bundle, 'nsis', 'FontFerry_' + version + '_x64-setup.exe'), payload);
  const extracted = join(dir, 'extracted');
  run(join(env.ProgramFiles, '7-Zip', '7z.exe'), ['e', '-y', '-r', '-o' + extracted, payload, 'fontferry.exe']);
  expected = sha(join(extracted, 'fontferry.exe'));
} else if (mac) {
  run('tar', ['-xzf', old, '-C', dir]);
  const binary = 'FontFerry.app/Contents/MacOS/fontferry';
  executable = join(dir, binary);
  expected = sha(join(env.RUNNER_TEMP, binary));
  run('tar', ['-czf', payload, '-C', env.RUNNER_TEMP, 'FontFerry.app']);
} else {
  executable = old;
  run('chmod', ['+x', old]);
  copyFileSync(join(bundle, 'appimage', 'FontFerry_' + version + '_amd64.AppImage'), payload);
  expected = sha(payload);
}
assert.notEqual(sha(executable), expected);
if (!windows) assert.equal(run(executable, ['--version']), 'fontferry ' + previous);
const doctor = () => {
  const info = run(executable, ['doctor']);
  const file = windows ? join(env.LOCALAPPDATA, 'teckc/FontFerry/data/fontferry.db')
    : info.match(/^database: (.+)$/m)?.[1];
  assert(file && existsSync(file), 'missing ledger: ' + info);
  return file;
};
const ledger = doctor();
const db = new DatabaseSync(ledger);
db.prepare('INSERT OR REPLACE INTO settings(key,value_json) VALUES(?,?)').run('update-channel', '"beta"');
// Simulate an unreadable custom source carried over from the previous release.
db.prepare('INSERT INTO user_sources(font_id,definition_json,updated_at) VALUES(?,?,?)')
  .run('fixture-old-source', '{}', 'original');
db.close();

const key = join(dir, 'ephemeral.key');
const signer = (...args) => run(process.execPath, ['node_modules/@tauri-apps/cli/tauri.js', 'signer', ...args, '-p', '']);
try {
  signer('generate', '--ci', '-w', key);
  signer('sign', '-f', key, payload);
} finally {
  if (existsSync(key)) unlinkSync(key);
}
const signature = readFileSync(payload + '.sig', 'utf8').trim();
const bytes = readFileSync(payload);
const requests = [];
const server = createServer((req, res) => {
  const path = req.url.slice(1);
  requests.push(path);
  if (path.startsWith('download/')) {
    if (path === 'download/truncated') return res.end(bytes.subarray(0, bytes.length >> 1));
    if (path === 'download/corrupt') {
      const copy = Buffer.from(bytes);
      copy[copy.length >> 1] ^= 1;
      return res.end(copy);
    }
    return res.end(bytes);
  }
  const url = 'http://127.0.0.1:' + server.address().port + '/download/' + path;
  const platforms = Object.fromEntries(updaterTargets(payload).map(target => [target, { signature, url }]));
  res.setHeader('Content-Type', 'application/json');
  res.end(JSON.stringify({
    version: ({ equal: previous, older: '0.2.0-alpha.7', preview: version + '-rc.1' })[path] ?? version,
    platforms, pub_date: new Date().toISOString(), notes: 'Local candidate',
  }));
});
server.listen(0, '127.0.0.1');
await once(server, 'listening');
try {
  const child = spawn(harness, [], {
    stdio: 'inherit', timeout: 180000,
    env: { ...env, FF_PREVIOUS: executable, FF_PORT: String(server.address().port),
      FF_TEST_PUBLIC_KEY: readFileSync(key + '.pub', 'utf8').trim() },
  });
  const [code] = await once(child, 'exit');
  assert.equal(code, 0, 'updater harness failed');
} finally {
  server.close();
}
assert.deepEqual(requests, ['equal', 'older', 'preview', 'wrong-channel', 'wrong-version',
  ...['wrong-key', 'truncated', 'corrupt', 'busy', 'valid'].flatMap(p => [p, 'download/' + p])]);
if (windows) {
  // The updater exits after handing off to NSIS. Wait for /UPDATE /R, not
  // merely the installer process, then confirm a real new desktop window.
  run('pwsh', ['-NoProfile', '-Command', `
    $ErrorActionPreference = 'Stop'
    for ($i = 0; $i -lt 180; $i++) {
      $app = Get-Process fontferry -ErrorAction SilentlyContinue |
        Where-Object { $_.MainWindowTitle -eq 'FontFerry' -and $_.Path -eq "$env:LOCALAPPDATA\\FontFerry\\fontferry.exe" }
      if ($app) {
        if ($app.MainModule.FileVersionInfo.ProductVersion -ne '${version}') { throw 'Wrong version' }
        if (!$app.CloseMainWindow() -or !$app.WaitForExit(15000)) { throw 'Cannot close new window' }
        exit 0
      }
      Start-Sleep -Milliseconds 500
    }
    $binary = Join-Path $env:LOCALAPPDATA 'FontFerry/fontferry.exe'
    $installed = if (Test-Path -LiteralPath $binary) { (Get-Item -LiteralPath $binary).VersionInfo.ProductVersion } else { 'missing' }
    $windows = Get-Process | Where-Object { $_.MainWindowTitle -or $_.Name -like '*fontferry*' } |
      Select-Object Id,Name,SessionId,MainWindowTitle | Out-String
    throw "NSIS did not restart the upgraded application. Installed: $installed. Windows: $windows"`]);
} else {
  assert.equal(run(executable, ['--version']), 'fontferry ' + version);
  if (mac) run('codesign', ['--verify', '--deep', '--strict', join(dir, 'FontFerry.app')]);
}
assert.equal(sha(executable), expected);
assert.equal(doctor(), ledger);
const reopened = new DatabaseSync(ledger, { readOnly: true });
assert.equal(reopened.prepare("SELECT value_json FROM settings WHERE key='update-channel'").get().value_json, '"beta"');
assert.equal(reopened.prepare('PRAGMA quick_check').get().quick_check, 'ok');
assert.equal(reopened.prepare("SELECT definition_json FROM user_sources WHERE font_id='fixture-old-source'").get().definition_json, '{}');
reopened.close();
console.log('PASS', platform, previous, '->', version, 'verified installed binary, relaunch, ledger and saved channel');
