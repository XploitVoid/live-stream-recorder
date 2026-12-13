// test/launcher-native.test.js — Tests for native/tlr-launcher Rust launcher binary.

const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const net = require('node:net');
const os = require('node:os');
const path = require('node:path');
const { spawn, spawnSync } = require('node:child_process');
const { performance } = require('node:perf_hooks');
const { getLauncherBinaryPath } = require('../lib/native/targets');

function findFreePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.listen(0, '127.0.0.1', () => {
      const p = s.address().port;
      s.close(() => resolve(p));
    });
    s.on('error', reject);
  });
}

test('native/tlr-launcher --version prints version cleanly', () => {
  const binPath = getLauncherBinaryPath();
  if (!fs.existsSync(binPath)) return;

  const res = spawnSync(binPath, ['--version'], { encoding: 'utf8', shell: false });
  assert.equal(res.status, 0);
  assert.match(res.stdout.trim(), /^tlr-launcher \d+\.\d+\.\d+$/);
});

function spawnAsync(bin, args, opts = {}) {
  return new Promise((resolve, reject) => {
    const child = spawn(bin, args, { ...opts, shell: false, stdio: ['ignore', 'pipe', 'pipe'] });
    let stdout = '';
    let stderr = '';
    child.stdout.on('data', (d) => { stdout += d.toString('utf8'); });
    child.stderr.on('data', (d) => { stderr += d.toString('utf8'); });
    child.on('error', reject);
    child.on('close', (status) => resolve({ status, stdout, stderr }));
  });
}

test('native/tlr-launcher --probe-only detects healthy /api/health rapidly and rejects unused ports', async () => {
  const binPath = getLauncherBinaryPath();
  if (!fs.existsSync(binPath)) return;

  const srv = http.createServer((req, res) => {
    if (req.url === '/api/health') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: true }));
      return;
    }
    res.writeHead(404);
    res.end();
  });
  await new Promise((r) => srv.listen(0, '127.0.0.1', r));
  const port = srv.address().port;

  try {
    const t0 = performance.now();
    const okRes = await spawnAsync(binPath, ['--probe-only'], {
      env: { ...process.env, HOST: '127.0.0.1', PORT: String(port) },
    });
    const elapsedMs = performance.now() - t0;
    assert.equal(okRes.status, 0);
    assert.equal(okRes.stdout.trim(), `http://localhost:${port}`);
    assert.ok(elapsedMs < 1500, `expected fast probe (<1500ms), got ${elapsedMs.toFixed(1)}ms`);

    const unusedPort = await findFreePort();
    const missRes = await spawnAsync(binPath, ['--probe-only'], {
      env: { ...process.env, HOST: '127.0.0.1', PORT: String(unusedPort) },
    });
    assert.notEqual(missRes.status, 0);
  } finally {
    await new Promise((r) => srv.close(r));
  }
});

test('native/tlr-launcher spawns mock server.js, polls /api/health, and exits cleanly', async () => {
  const binPath = getLauncherBinaryPath();
  if (!fs.existsSync(binPath)) return;

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'tlr-launcher-test-'));
  const port = await findFreePort();

  try {
    const mockServer = `
      const http = require('http');
      const port = Number(process.env.PORT);
      const srv = http.createServer((req, res) => {
        if (req.url === '/api/health') {
          res.writeHead(200, { 'content-type': 'application/json' });
          res.end(JSON.stringify({ ok: true }));
          setTimeout(() => srv.close(() => process.exit(0)), 80);
          return;
        }
        if (req.url === '/api/status') {
          res.writeHead(200, { 'content-type': 'application/json' });
          res.end(JSON.stringify({ ok: true, activeRecordings: 2, recordingsDir: process.env.TLR_DATA_DIR || '' }));
          return;
        }
        res.writeHead(404);
        res.end();
      });
      srv.listen(port, '127.0.0.1');
    `;
    fs.writeFileSync(path.join(tmpDir, 'server.js'), mockServer, 'utf8');

    const res = spawnSync(
      binPath,
      ['--no-browser', '--app-dir', tmpDir, '--node', process.execPath],
      {
        encoding: 'utf8',
        shell: false,
        timeout: 10_000,
        env: {
          ...process.env,
          HOST: '127.0.0.1',
          PORT: String(port),
          TLR_DATA_DIR: tmpDir,
        },
      },
    );
    assert.equal(res.status, 0, `launcher stderr: ${res.stderr}`);

    // Verify --tray registers Win32 tray icon and exits cleanly when child server finishes
    const trayPort = await findFreePort();
    const trayRes = spawnSync(
      binPath,
      ['--tray', '--no-browser', '--app-dir', tmpDir, '--node', process.execPath],
      {
        encoding: 'utf8',
        shell: false,
        timeout: 10_000,
        env: {
          ...process.env,
          HOST: '127.0.0.1',
          PORT: String(trayPort),
          TLR_DATA_DIR: tmpDir,
        },
      },
    );
    assert.equal(trayRes.status, 0, `launcher --tray stderr: ${trayRes.stderr}`);
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test('Phase 5: portable Rust stub terminates child node process via Win32 Job Object on parent kill', async (t) => {
  if (process.platform !== 'win32') {
    t.skip('Win32 Job Object test only applies on Windows');
    return;
  }
  const binPath = getLauncherBinaryPath();
  if (!fs.existsSync(binPath)) return;

  const { createTarZstdFromDir, packPortableExe } = require('../scripts/package-release');
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'tlr-launcher-job-'));
  let childPid = null;
  let launcherProc = null;

  const isPidAlive = (pid) => {
    try {
      process.kill(pid, 0);
      return true;
    } catch (e) {
      return e?.code === 'EPERM';
    }
  };

  try {
    const bundleDir = path.join(tmpDir, 'bundle');
    fs.mkdirSync(path.join(bundleDir, 'runtime'), { recursive: true });
    fs.mkdirSync(path.join(bundleDir, 'app'), { recursive: true });
    fs.writeFileSync(path.join(bundleDir, 'runtime', 'node.exe'), 'node-placeholder', 'utf8');
    fs.writeFileSync(
      path.join(bundleDir, 'app', 'launcher.js'),
      "console.log('CHILD_PID=' + process.pid); setInterval(() => {}, 1000);",
      'utf8',
    );

    const payloadZst = path.join(tmpDir, 'payload.tar.zst');
    await createTarZstdFromDir(bundleDir, payloadZst, { level: 1 });
    const portableExe = path.join(tmpDir, 'job-test-portable.exe');
    await packPortableExe({
      stubExePath: binPath,
      payloadPath: payloadZst,
      format: 'tar.zst',
      outExePath: portableExe,
    });

    const env = {
      ...process.env,
      TLR_CACHE_DIR: path.join(tmpDir, 'cache'),
      TLR_DATA_DIR: path.join(tmpDir, 'data'),
      TLR_NODE_BIN: process.execPath,
    };

    launcherProc = spawn(portableExe, [], { env, shell: false, stdio: ['ignore', 'pipe', 'pipe'] });
    childPid = await new Promise((resolve, reject) => {
      let out = '';
      let err = '';
      const timer = setTimeout(() => reject(new Error(`Timed out waiting for CHILD_PID (out=${out}, err=${err})`)), 10_000);
      launcherProc.stdout.on('data', (chunk) => {
        out += chunk.toString('utf8');
        const m = /CHILD_PID=(\d+)/.exec(out);
        if (m) {
          clearTimeout(timer);
          resolve(Number(m[1]));
        }
      });
      launcherProc.stderr.on('data', (chunk) => { err += chunk.toString('utf8'); });
      launcherProc.on('error', (e) => { clearTimeout(timer); reject(e); });
      launcherProc.on('exit', (code) => {
        clearTimeout(timer);
        reject(new Error(`Launcher exited prematurely (${code}): ${err}`));
      });
    });

    assert.ok(Number.isInteger(childPid) && childPid > 0);
    assert.equal(isPidAlive(childPid), true);

    launcherProc.kill();
    await new Promise((resolve) => launcherProc.once('exit', resolve));

    const deadline = Date.now() + 3000;
    while (Date.now() < deadline && isPidAlive(childPid)) {
      await new Promise((r) => setTimeout(r, 50));
    }
    assert.equal(isPidAlive(childPid), false, `Expected child PID ${childPid} to be killed by Win32 Job Object`);
  } finally {
    if (launcherProc && launcherProc.exitCode === null) {
      try { launcherProc.kill(); } catch {}
    }
    if (childPid && isPidAlive(childPid)) {
      try { process.kill(childPid, 'SIGKILL'); } catch {}
    }
    // Wait briefly for Windows file handles on temp dir to release
    await new Promise((r) => setTimeout(r, 100));
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});
