// lib/native/index.js — Safe loader for native/tlr-core (.node) with TLR_DISABLE_NATIVE=1 & JS fallback.

const fs = require('fs');
const path = require('path');
const { getNativeTargetSpec, CORE_DIR } = require('./targets');

const NATIVE_DIR = CORE_DIR;

let cachedTried = false;
let cachedBinding = null;

function getNativeAddonPath() {
  const spec = getNativeTargetSpec();
  if (!spec) return null;
  return path.join(NATIVE_DIR, spec.nodeOutput);
}

function getNativeBinding() {
  if (process.env.TLR_DISABLE_NATIVE === '1') {
    return null;
  }
  if (!cachedTried) {
    cachedTried = true;
    const addonPath = getNativeAddonPath();
    if (addonPath && fs.existsSync(addonPath)) {
      try {
        cachedBinding = require(addonPath);
      } catch {
        cachedBinding = null;
      }
    }
  }
  return cachedBinding;
}

function isNativeAvailable() {
  return Boolean(getNativeBinding());
}

module.exports = {
  isNativeAvailable,
  getNativeBinding,
  getNativeAddonPath,
};
