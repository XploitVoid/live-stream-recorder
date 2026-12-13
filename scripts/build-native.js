#!/usr/bin/env node
// scripts/build-native.js — Build native/tlr-core (.node), native/tlr-stream-proxy, and native/tlr-launcher.

const { spawnSync } = require('child_process');
const fs = require('fs');
const path = require('path');
const {
  ROOT_DIR,
  CORE_DIR,
  PROXY_DIR,
  LAUNCHER_DIR,
  TARGET_MAP,
  getNativeTargetSpec,
  getStreamProxyBinaryName,
  getStreamProxyBinaryPath,
  getLauncherBinaryName,
  getLauncherBinaryPath,
} = require('../lib/native/targets');

function targetSpecForTriple(triple) {
  return Object.entries(TARGET_MAP).find(([, v]) => v.rustTriple === triple)?.[1] || null;
}

function platformFromTriple(triple) {
  if (triple.includes('windows')) return 'win32';
  if (triple.includes('apple-darwin')) return 'darwin';
  return 'linux';
}

function runCargoRelease(cwd, label, rustTarget = '', extraArgs = []) {
  console.log(`[build-native] Building ${label}${rustTarget ? ` (${rustTarget})` : ''}...`);
  const args = ['build', '--release'];
  if (rustTarget) {
    args.push('--target', rustTarget);
  }
  if (Array.isArray(extraArgs) && extraArgs.length > 0) {
    args.push(...extraArgs);
  }
  const res = spawnSync('cargo', args, {
    cwd,
    stdio: 'inherit',
    shell: false,
  });
  if (res.error) {
    console.error(`[build-native] Failed to spawn cargo for ${label}: ${res.error.message}`);
    process.exit(1);
  }
  if (res.status !== 0) {
    process.exit(res.status ?? 1);
  }
}

function cargoArtifactDir(crateDir, rustTarget = '') {
  return rustTarget
    ? path.join(crateDir, 'target', rustTarget, 'release')
    : path.join(crateDir, 'target', 'release');
}

function buildCore(key, rustTarget = '') {
  const spec = rustTarget ? targetSpecForTriple(rustTarget) : getNativeTargetSpec();
  if (!spec) {
    console.error(`[build-native] Unsupported platform/arch/target: ${rustTarget || key}`);
    process.exit(1);
  }
  runCargoRelease(CORE_DIR, `native/tlr-core for ${rustTarget || key}`, rustTarget);
  const cargoLibFile = path.basename(spec.cargoOutput);
  const srcPath = path.join(cargoArtifactDir(CORE_DIR, rustTarget), cargoLibFile);
  const dstPath = path.join(CORE_DIR, spec.nodeOutput);
  if (!fs.existsSync(srcPath)) {
    console.error(`[build-native] Expected build output not found: ${srcPath}`);
    process.exit(1);
  }
  fs.copyFileSync(srcPath, dstPath);
  const stat = fs.statSync(dstPath);
  console.log(`[build-native] Built ${path.relative(ROOT_DIR, dstPath)} (${(stat.size / 1024).toFixed(1)} KiB)`);
}

function buildBinaryCrate(crateDir, binBaseName, resolveNameFn, label, key, rustTarget = '', extraArgs = []) {
  runCargoRelease(crateDir, `${label} for ${rustTarget || key}`, rustTarget, extraArgs);
  const targetPlatform = rustTarget ? platformFromTriple(rustTarget) : process.platform;
  const binName = resolveNameFn(targetPlatform);
  const srcPath = path.join(cargoArtifactDir(crateDir, rustTarget), binName);
  const dstPath = path.join(crateDir, binName);
  if (!fs.existsSync(srcPath)) {
    console.error(`[build-native] Expected binary not found: ${srcPath}`);
    process.exit(1);
  }
  fs.copyFileSync(srcPath, dstPath);
  if (process.platform !== 'win32' && targetPlatform !== 'win32') {
    try { fs.chmodSync(dstPath, 0o755); } catch {}
  }
  const stat = fs.statSync(dstPath);
  console.log(`[build-native] Built ${path.relative(ROOT_DIR, dstPath)} (${(stat.size / 1024).toFixed(1)} KiB)`);
}

function main() {
  const key = `${process.platform}-${process.arch}`;
  const onlyArg = process.argv.find((a) => a.startsWith('--only='));
  const targetArg = process.argv.find((a) => a.startsWith('--target='));
  const tlsImpersonate = process.argv.includes('--tls-impersonate')
    || String(process.env.TLR_TLS_IMPERSONATE || '').trim() === '1';
  const only = onlyArg ? onlyArg.slice('--only='.length).trim() : '';
  const rustTarget = targetArg ? targetArg.slice('--target='.length).trim() : '';
  const proxyExtraArgs = tlsImpersonate ? ['--features', 'tls-impersonate'] : [];

  if (!only || only === 'core') buildCore(key, rustTarget);
  if (!only || only === 'proxy') {
    buildBinaryCrate(
      PROXY_DIR,
      'tlr-stream-proxy',
      getStreamProxyBinaryName,
      `native/tlr-stream-proxy${tlsImpersonate ? ' [tls-impersonate]' : ''}`,
      key,
      rustTarget,
      proxyExtraArgs,
    );
  }
  if (!only || only === 'launcher') {
    buildBinaryCrate(LAUNCHER_DIR, 'tlr-launcher', getLauncherBinaryName, 'native/tlr-launcher', key, rustTarget);
  }
}

if (require.main === module) {
  main();
}

module.exports = {
  TARGET_MAP,
  getNativeTargetSpec,
  getStreamProxyBinaryName,
  getStreamProxyBinaryPath,
  getLauncherBinaryName,
  getLauncherBinaryPath,
};
