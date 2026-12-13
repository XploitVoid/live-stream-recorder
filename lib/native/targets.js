// lib/native/targets.js — Shared native addon & sidecar binary path/target mappings (safe in packaged builds).

const path = require('path');

const ROOT_DIR = path.resolve(__dirname, '..', '..');
const CORE_DIR = path.join(ROOT_DIR, 'native', 'tlr-core');
const PROXY_DIR = path.join(ROOT_DIR, 'native', 'tlr-stream-proxy');
const LAUNCHER_DIR = path.join(ROOT_DIR, 'native', 'tlr-launcher');

const TARGET_MAP = {
  'win32-x64': {
    cargoOutput: path.join('target', 'release', 'tlr_core.dll'),
    nodeOutput: 'tlr-core.win32-x64-msvc.node',
    rustTriple: 'x86_64-pc-windows-msvc',
  },
  'linux-x64': {
    cargoOutput: path.join('target', 'release', 'libtlr_core.so'),
    nodeOutput: 'tlr-core.linux-x64-gnu.node',
    rustTriple: 'x86_64-unknown-linux-gnu',
  },
  'darwin-arm64': {
    cargoOutput: path.join('target', 'release', 'libtlr_core.dylib'),
    nodeOutput: 'tlr-core.darwin-arm64.node',
    rustTriple: 'aarch64-apple-darwin',
  },
  'darwin-x64': {
    cargoOutput: path.join('target', 'release', 'libtlr_core.dylib'),
    nodeOutput: 'tlr-core.darwin-x64.node',
    rustTriple: 'x86_64-apple-darwin',
  },
};

const RELEASE_NATIVE_SPECS = {
  'windows-x64': {
    rustTriple: 'x86_64-pc-windows-msvc',
    coreAddonName: 'tlr-core.win32-x64-msvc.node',
    streamProxyBin: 'tlr-stream-proxy.exe',
    launcherBin: 'tlr-launcher.exe',
  },
  'linux-x64': {
    rustTriple: 'x86_64-unknown-linux-gnu',
    coreAddonName: 'tlr-core.linux-x64-gnu.node',
    streamProxyBin: 'tlr-stream-proxy',
    launcherBin: 'tlr-launcher',
  },
  'macos-arm64': {
    rustTriple: 'aarch64-apple-darwin',
    coreAddonName: 'tlr-core.darwin-arm64.node',
    streamProxyBin: 'tlr-stream-proxy',
    launcherBin: 'tlr-launcher',
  },
  'macos-x64': {
    rustTriple: 'x86_64-apple-darwin',
    coreAddonName: 'tlr-core.darwin-x64.node',
    streamProxyBin: 'tlr-stream-proxy',
    launcherBin: 'tlr-launcher',
  },
};

function getNativeTargetSpec(platform = process.platform, arch = process.arch) {
  return TARGET_MAP[`${platform}-${arch}`] || null;
}

function getStreamProxyBinaryName(platform = process.platform) {
  return platform === 'win32' ? 'tlr-stream-proxy.exe' : 'tlr-stream-proxy';
}

function getStreamProxyBinaryPath(platform = process.platform) {
  return path.join(PROXY_DIR, getStreamProxyBinaryName(platform));
}

function getLauncherBinaryName(platform = process.platform) {
  return platform === 'win32' ? 'tlr-launcher.exe' : 'tlr-launcher';
}

function getLauncherBinaryPath(platform = process.platform) {
  return path.join(LAUNCHER_DIR, getLauncherBinaryName(platform));
}

module.exports = {
  ROOT_DIR,
  CORE_DIR,
  PROXY_DIR,
  LAUNCHER_DIR,
  TARGET_MAP,
  RELEASE_NATIVE_SPECS,
  getNativeTargetSpec,
  getStreamProxyBinaryName,
  getStreamProxyBinaryPath,
  getLauncherBinaryName,
  getLauncherBinaryPath,
};
