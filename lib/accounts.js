// lib/accounts.js — Manage multiple TikTok session accounts.
//
// Owns the single source of truth for the *active* TikTok credentials at
// runtime. Other modules (room.js, chat.js) must call getActiveCredentials()
// instead of reading process.env directly — this keeps account switches
// localized and avoids cross-request leakage via mutable global env vars.
//
// Stored session cookies in accounts.json are encrypted at rest with
// AES-256-GCM using ACCOUNTS_SECRET (if set) or an owner-only .accounts.key
// file. Legacy plaintext accounts.json files are read transparently and
// upgraded to encrypted storage on the next write.

const crypto = require('crypto');
const fs = require('fs');
const https = require('https');
const net = require('net');
const path = require('path');
const { atomicWriteFileSync, safeError, stripControlChars, isPrivateHostname } = require('./utils');
const { dataPath } = require('./data-dir');
const { getProxyAgent } = require('./proxy-config');
const { notifyEvent } = require('./notifications');

const { ENC_PREFIX, getEncryptionKey, encryptField, decryptField } = require('./secret-store');

const ACCOUNTS_FILE = dataPath('accounts.json');

/** @typedef {{ id: string, label: string, platform: string, sessionId: string, ttTargetIdc: string }} Account */

const ACCOUNT_PLATFORMS = new Set([
  'tiktok',
  'twitch',
  'youtube',
  'kick',
  'soop',
  'chzzk',
  'bilibili',
  'twitcast',
  'rumble',
  '17live',
  'younow',
  'mixch',
  'rutube',
  'ytdlp',
]);

const ACCOUNT_PLATFORM_ALIASES = {
  yt: 'youtube',
  sooplive: 'soop',
  afreeca: 'soop',
  afreecatv: 'soop',
  czk: 'chzzk',
  bili: 'bilibili',
  twitcasting: 'twitcast',
  live17: '17live',
  '17': '17live',
  '17app': '17live',
  mixchannel: 'mixch',
  mikucha: 'mixch',
  generic: 'ytdlp',
  streamlink: 'ytdlp',
  x: 'ytdlp',
  twitter: 'ytdlp',
  douyin: 'ytdlp',
  douyu: 'ytdlp',
  huya: 'ytdlp',
  kwai: 'ytdlp',
  kuaishou: 'ytdlp',
  pandatv: 'ytdlp',
  pandalive: 'ytdlp',
  flextv: 'ytdlp',
  popkon: 'ytdlp',
  popkontv: 'ytdlp',
  rplay: 'ytdlp',
};

function resolveAccountPlatform(raw) {
  if (typeof raw !== 'string') return null;
  const trimmed = raw.trim().toLowerCase();
  if (!trimmed) return null;
  const canonical = ACCOUNT_PLATFORM_ALIASES[trimmed] || trimmed;
  return ACCOUNT_PLATFORMS.has(canonical) ? canonical : null;
}

function sanitizeCookieDomain(raw) {
  if (typeof raw !== 'string') return '';
  let candidate = raw.trim().toLowerCase();
  if (!candidate || /[\x00-\x1f\x7f\s]/.test(candidate)) return '';
  if (/^https:\/\//i.test(candidate)) {
    try {
      const u = new URL(candidate);
      if (u.protocol !== 'https:' || u.username || u.password) return '';
      candidate = u.hostname.toLowerCase();
    } catch {
      return '';
    }
  } else if (candidate.includes('://')) {
    return '';
  }
  const d = candidate.replace(/^\.+/, '').replace(/\.+$/, '');
  if (!d || d.length > 253) return '';
  if (!/^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?)+$/.test(d)) {
    return '';
  }
  if (net.isIP(d) || isPrivateHostname(d)) return '';
  return d;
}

function inferYtDlpCookieDomain(rawCred) {
  const s = typeof rawCred === 'string' ? rawCred.trim() : '';
  if (!s) return '';
  if (/(?:^|;\s*)(?:acf_did|acf_auth|acf_ltkid)=/i.test(s)) return 'douyu.com';
  if (/(?:^|;\s*)auth_token=/i.test(s) && /(?:^|;\s*)ct0=/i.test(s)) return 'x.com';
  return '';
}

function isCookieDomainMatch(cookieDomain, targetHost) {
  const d = sanitizeCookieDomain(cookieDomain);
  const h = String(targetHost || '').trim().toLowerCase().replace(/\.+$/, '');
  if (!d || !h) return false;
  return h === d || h.endsWith(`.${d}`);
}

function normalizeAccountPlatform(raw) {
  if (raw === undefined || raw === null || raw === '') return 'tiktok';
  return resolveAccountPlatform(raw) || 'tiktok';
}

function getPlatformEnvFallback(platform) {
  if (platform === 'twitch') return process.env.TWITCH_OAUTH_TOKEN || '';
  if (platform === 'youtube') return process.env.YOUTUBE_COOKIE || '';
  if (platform === 'kick') return process.env.KICK_TOKEN || '';
  if (platform === 'soop') return process.env.SOOP_COOKIE || '';
  if (platform === 'chzzk') return process.env.CHZZK_COOKIE || '';
  if (platform === 'bilibili') return process.env.BILIBILI_COOKIE || '';
  if (platform === 'twitcast') return process.env.TWITCAST_COOKIE || '';
  if (platform === 'rumble') return process.env.RUMBLE_COOKIE || '';
  if (platform === '17live') return process.env.LIVE17_COOKIE || '';
  if (platform === 'younow') return process.env.YOUNOW_COOKIE || '';
  if (platform === 'mixch') return process.env.MIXCH_COOKIE || '';
  if (platform === 'rutube') return process.env.RUTUBE_COOKIE || '';
  if (platform === 'ytdlp') return process.env.YTDLP_COOKIE || '';
  return '';
}

// Current active credentials. Initialized from process.env at module load
// (i.e. from .env via dotenv in server.js). After startup, only switchTo()
// mutates this state.
let active = {
  id: null,  // null = anonymous or loaded-from-env (no saved account)
  sessionId: process.env.TIKTOK_SESSIONID || '',
  ttTargetIdc: process.env.TIKTOK_TT_TARGET_IDC || '',
};

const activeByPlatform = {};
for (const plat of ACCOUNT_PLATFORMS) {
  if (plat === 'tiktok') continue;
  const fallbackToken = getPlatformEnvFallback(plat);
  activeByPlatform[plat] = {
    id: null,
    token: fallbackToken,
    cookieDomain: plat === 'ytdlp'
      ? (sanitizeCookieDomain(process.env.YTDLP_COOKIE_DOMAIN || '') || inferYtDlpCookieDomain(fallbackToken))
      : '',
    explicitAnonymous: false,
  };
}

/** Returns a snapshot of the active TikTok credentials. Callers should snapshot
 *  this value synchronously at the top of any async operation to avoid
 *  reading stale credentials after a concurrent switchTo(). */
function getActiveCredentials() {
  return { ...active };
}

function getActivePlatformCredential(platform) {
  const p = normalizeAccountPlatform(platform);
  if (p === 'tiktok') return active.sessionId || '';
  const entry = activeByPlatform[p];
  if (entry?.token) return entry.token;
  if (entry?.explicitAnonymous) return '';
  return getPlatformEnvFallback(p);
}

function getActiveByPlatform() {
  const out = { tiktok: active.id || null };
  for (const plat of ACCOUNT_PLATFORMS) {
    if (plat === 'tiktok') continue;
    out[plat] = activeByPlatform[plat]?.id || null;
  }
  return out;
}

function getHasSessionByPlatform() {
  const out = {};
  for (const p of ACCOUNT_PLATFORMS) {
    out[p] = Boolean(getActivePlatformCredential(p));
  }
  return out;
}

function resolveRequestAuthOptions({ accountId, anon, forceAnon } = {}, platform = 'tiktok') {
  const isAnonFlag =
    anon === true || anon === '1' || anon === 'true' ||
    forceAnon === true || forceAnon === '1' || forceAnon === 'true';

  if (accountId === undefined || accountId === null || accountId === '' || accountId === 'default') {
    return {
      ok: true,
      forceAnon: isAnonFlag,
      accountId: isAnonFlag ? 'anon' : null,
    };
  }
  if (typeof accountId !== 'string') {
    return { ok: false, error: 'invalid accountId' };
  }
  const id = accountId.trim();
  if (id === 'anon') {
    return { ok: true, forceAnon: true, accountId: 'anon' };
  }
  if (!/^[A-Za-z0-9]{1,32}$/.test(id)) {
    return { ok: false, error: 'invalid accountId' };
  }
  const expectedPlat = normalizeAccountPlatform(platform);
  const exists = loadAccounts().some(
    (a) => a.id === id && normalizeAccountPlatform(a.platform) === expectedPlat,
  );
  if (!exists) {
    return { ok: false, error: 'invalid accountId' };
  }
  return {
    ok: true,
    forceAnon: isAnonFlag,
    accountId: isAnonFlag ? 'anon' : id,
  };
}

function getCredentialsById(accountId, platform = 'tiktok') {
  const expectedPlat = normalizeAccountPlatform(platform);
  const fallback = () => (expectedPlat === 'tiktok'
    ? getActiveCredentials()
    : { id: activeByPlatform[expectedPlat]?.id || null, sessionId: getActivePlatformCredential(expectedPlat), ttTargetIdc: '' });
  if (!accountId) return fallback();
  if (accountId === 'anon') return { id: 'anon', sessionId: '', ttTargetIdc: '' };
  const list = loadAccounts();
  const found = list.find((a) => a.id === accountId && normalizeAccountPlatform(a.platform) === expectedPlat);
  if (!found || !found.sessionId) return fallback();
  return {
    id: found.id,
    sessionId: found.sessionId,
    ttTargetIdc: expectedPlat === 'tiktok' ? (found.ttTargetIdc || '') : '',
  };
}

function getYtDlpCredentialContext(accountId = null) {
  if (accountId === 'anon') {
    return { id: 'anon', sessionId: '', cookieDomain: '' };
  }
  if (accountId) {
    const list = loadAccounts();
    const found = list.find((a) => a.id === accountId && normalizeAccountPlatform(a.platform) === 'ytdlp');
    if (found && found.sessionId) {
      return {
        id: found.id,
        sessionId: found.sessionId,
        cookieDomain: sanitizeCookieDomain(found.cookieDomain) || inferYtDlpCookieDomain(found.sessionId),
      };
    }
  }
  const activeCred = getActivePlatformCredential('ytdlp');
  const activeEntry = activeByPlatform.ytdlp;
  return {
    id: activeEntry?.id || null,
    sessionId: activeCred,
    cookieDomain: sanitizeCookieDomain(activeEntry?.cookieDomain)
      || (!activeEntry?.id ? sanitizeCookieDomain(process.env.YTDLP_COOKIE_DOMAIN || '') : '')
      || inferYtDlpCookieDomain(activeCred),
  };
}

/** Reads raw account records without decrypting; throws if an existing file is corrupt. */
function loadRawAccounts() {
  if (!fs.existsSync(ACCOUNTS_FILE)) return [];
  const raw = fs.readFileSync(ACCOUNTS_FILE, 'utf8');
  if (!raw.trim()) return [];
  const parsed = JSON.parse(raw);
  if (!Array.isArray(parsed)) {
    throw new Error('accounts.json is not a JSON array');
  }
  return parsed
    .filter((a) => a && typeof a === 'object')
    .map((a) => ({
      id: String(a.id || ''),
      label: String(a.label || ''),
      platform: normalizeAccountPlatform(a.platform),
      sessionId: typeof a.sessionId === 'string' ? a.sessionId : '',
      ttTargetIdc: typeof a.ttTargetIdc === 'string' ? a.ttTargetIdc : '',
      cookieDomain: sanitizeCookieDomain(typeof a.cookieDomain === 'string' ? a.cookieDomain : ''),
    }));
}

/** @returns {Account[]} */
function loadAccounts() {
  try {
    return loadRawAccounts().map((a) => ({
      id: a.id,
      label: a.label,
      platform: normalizeAccountPlatform(a.platform),
      sessionId: decryptField(a.sessionId),
      ttTargetIdc: decryptField(a.ttTargetIdc),
      cookieDomain: a.platform === 'ytdlp' ? sanitizeCookieDomain(a.cookieDomain) : '',
    }));
  } catch (e) {
    console.error('[accounts] load error:', e.message);
  }
  return [];
}

/** @param {Account[]} list */
function saveAccounts(list) {
  // Atomic write: write to temp file with 0600 permissions, then rename.
  // Preserve already-encrypted values (`enc:v1:...`) untouched so unrelated
  // accounts are never wiped if decryption failed temporarily.
  const serialized = list.map((a) => {
    const plat = normalizeAccountPlatform(a.platform);
    const cookieDomain = plat === 'ytdlp' ? sanitizeCookieDomain(a.cookieDomain || '') : '';
    return {
      id: a.id,
      label: a.label,
      platform: plat,
      sessionId: encryptField(a.sessionId),
      ttTargetIdc: encryptField(a.ttTargetIdc || ''),
      ...(cookieDomain ? { cookieDomain } : {}),
    };
  });
  atomicWriteFileSync(ACCOUNTS_FILE, JSON.stringify(serialized, null, 2), { encoding: 'utf8', mode: 0o600 });
}

function getAll() {
  return loadAccounts();
}

function getActive() {
  return { sessionId: active.sessionId, ttTargetIdc: active.ttTargetIdc, id: active.id };
}

function add(label, sessionId, ttTargetIdc, platform = 'tiktok', cookieDomain = '') {
  const list = loadRawAccounts();
  const id = crypto.randomBytes(8).toString('hex');
  const normPlat = normalizeAccountPlatform(platform);
  const cleanDomain = normPlat === 'ytdlp'
    ? (sanitizeCookieDomain(cookieDomain) || inferYtDlpCookieDomain(sessionId))
    : '';
  const account = {
    id,
    label: label || 'Account ' + (list.length + 1),
    platform: normPlat,
    sessionId,
    ttTargetIdc: normPlat === 'tiktok' ? (ttTargetIdc || '') : '',
    ...(cleanDomain ? { cookieDomain: cleanDomain } : {}),
  };
  list.push(account);
  saveAccounts(list);
  return account;
}

const healthMap = new Map(); // id -> { status, checkedAt, username, reason }
const COOKIE_CHECK_TIMEOUT_MS = 10_000;
const COOKIE_CHECK_INTERVAL_MS = 6 * 60 * 60 * 1000;

function remove(id) {
  let list = loadRawAccounts();
  const target = list.find((a) => a.id === id);
  list = list.filter((a) => a.id !== id);
  saveAccounts(list);
  healthMap.delete(id);
  if (active.id === id) {
    switchTo(null, 'tiktok');
  }
  if (target && target.platform !== 'tiktok' && activeByPlatform[target.platform]?.id === id) {
    switchTo(null, target.platform);
  }
}

function switchTo(id, platform = null) {
  if (!id) {
    const p = platform ? normalizeAccountPlatform(platform) : null;
    if (!p || p === 'tiktok') {
      active = { id: null, sessionId: '', ttTargetIdc: '' };
    }
    if (!p) {
      for (const k of Object.keys(activeByPlatform)) {
        activeByPlatform[k] = { id: null, token: '', cookieDomain: '', explicitAnonymous: true };
      }
      console.log('[accounts] switched to anonymous (no session)');
      return { sessionId: '', ttTargetIdc: '', platform: 'tiktok' };
    }
    if (p !== 'tiktok') {
      activeByPlatform[p] = { id: null, token: '', cookieDomain: '', explicitAnonymous: true };
      console.log(`[accounts] cleared active ${p} credential`);
      return { sessionId: '', ttTargetIdc: '', platform: p };
    }
    console.log('[accounts] switched to anonymous (no session)');
    return { sessionId: active.sessionId, ttTargetIdc: active.ttTargetIdc, platform: 'tiktok' };
  }
  const list = loadAccounts();
  const account = list.find((a) => a.id === id);
  if (!account) throw new Error('Account not found: ' + id);
  const plat = normalizeAccountPlatform(account.platform);
  if (platform && normalizeAccountPlatform(platform) !== plat) {
    throw new Error(`Account ${id} belongs to platform ${plat}, not ${normalizeAccountPlatform(platform)}`);
  }
  if (!account.sessionId) throw new Error('Account credentials unavailable (check ACCOUNTS_SECRET / .accounts.key)');
  if (plat === 'tiktok') {
    active = {
      id: account.id,
      sessionId: account.sessionId,
      ttTargetIdc: account.ttTargetIdc || '',
    };
  } else {
    activeByPlatform[plat] = {
      id: account.id,
      token: account.sessionId,
      cookieDomain: plat === 'ytdlp' ? (sanitizeCookieDomain(account.cookieDomain) || inferYtDlpCookieDomain(account.sessionId)) : '',
      explicitAnonymous: false,
    };
  }
  console.log(`[accounts] switched ${plat} to "${account.label}"`);
  return { sessionId: account.sessionId, ttTargetIdc: account.ttTargetIdc || '', platform: plat };
}

function defaultCookieRequest(cookieHeader) {
  return new Promise((resolve, reject) => {
    const agent = getProxyAgent();
    const req = https.request(
      'https://www.tiktok.com/passport/web/account/info/',
      {
        method: 'GET',
        agent: agent || undefined,
        timeout: COOKIE_CHECK_TIMEOUT_MS,
        headers: {
          Cookie: cookieHeader,
          'User-Agent': require('./stealth').DEFAULT_DESKTOP_UA,
          Accept: 'application/json',
        },
      },
      (res) => {
        let body = '';
        res.setEncoding('utf8');
        res.on('error', reject);
        res.on('data', (chunk) => {
          if (body.length < 64 * 1024) {
            body += chunk.slice(0, 64 * 1024 - body.length);
          }
        });
        res.on('end', () => resolve({ statusCode: res.statusCode || 0, body }));
      },
    );
    req.on('timeout', () => {
      req.destroy(new Error('cookie check timed out'));
    });
    req.on('error', reject);
    req.end();
  });
}

async function validateCookie({ sessionId, ttTargetIdc } = {}, { requestImpl } = {}) {
  const checkedAt = Date.now();
  if (!sessionId || typeof sessionId !== 'string') {
    return { status: 'expired', checkedAt, username: null, reason: 'Missing sessionId' };
  }
  const cookieParts = [`sessionid=${sessionId}`];
  if (ttTargetIdc) cookieParts.push(`tt-target-idc=${ttTargetIdc}`);
  const requester = typeof requestImpl === 'function' ? requestImpl : defaultCookieRequest;

  try {
    const res = await requester(cookieParts.join('; '));
    const statusCode = Number(res?.statusCode || 0);
    if (statusCode >= 500 || statusCode === 429) {
      return { status: 'unknown', checkedAt, username: null, reason: `HTTP ${statusCode}` };
    }
    let json = null;
    try { json = JSON.parse(String(res?.body || '')); } catch {}
    if (!json || typeof json !== 'object') {
      return { status: 'unknown', checkedAt, username: null, reason: 'Unable to verify' };
    }

    const d = json.data && typeof json.data === 'object' ? json.data : {};
    if (
      json.message === 'success' &&
      (d.user_id_str || d.user_id || d.username || d.screen_name)
    ) {
      const uname = d.username || d.screen_name || '';
      return {
        status: 'valid',
        checkedAt,
        username: uname ? stripControlChars(String(uname), 64) : null,
        reason: null,
      };
    }

    const errCode = Number(d.error_code);
    const desc = String(d.description || json.message || '');
    if (
      json.message === 'error' ||
      [8, 10008, 10009, 10010, 10011].includes(errCode) ||
      /login|expired|session/i.test(desc)
    ) {
      return {
        status: 'expired',
        checkedAt,
        username: null,
        reason: stripControlChars(d.description || 'Session expired', 100) || 'Session expired',
      };
    }

    return { status: 'unknown', checkedAt, username: null, reason: 'Unable to verify' };
  } catch (e) {
    return {
      status: 'unknown',
      checkedAt,
      username: null,
      reason: safeError(e) || 'Unable to verify',
    };
  }
}

function getAccountHealth(id) {
  return healthMap.get(id) || null;
}

async function checkAccountHealth(id, opts = {}) {
  const acc = loadAccounts().find((a) => a.id === id);
  if (!acc) return null;
  if (normalizeAccountPlatform(acc.platform) !== 'tiktok') {
    const health = {
      status: 'unknown',
      checkedAt: Date.now(),
      username: null,
      reason: 'Token saved (auto-check for TikTok only)',
    };
    healthMap.set(id, health);
    return health;
  }
  const prev = healthMap.get(id);
  const health = await validateCookie(
    { sessionId: acc.sessionId, ttTargetIdc: acc.ttTargetIdc },
    opts,
  );
  if (!loadAccounts().some((a) => a.id === id)) return null;
  healthMap.set(id, health);
  if (health.status === 'expired' && prev?.status !== 'expired') {
    notifyEvent('cookie_expired', { label: acc.label, reason: health.reason }).catch(() => {});
  }
  return health;
}

async function checkAllAccountsHealth(opts = {}) {
  const list = loadAccounts();
  const results = {};
  const skipStealth = Boolean(opts?.skipStealth);
  const { isPlatformStealth } = skipStealth ? require('./stealth') : { isPlatformStealth: () => false };
  for (const acc of list) {
    if (skipStealth && isPlatformStealth(acc.platform)) continue;
    results[acc.id] = await checkAccountHealth(acc.id, opts);
  }
  return results;
}

if (process.env.DISABLE_BACKGROUND_TASKS !== '1' && process.env.NODE_ENV !== 'test') {
  setInterval(() => {
    const list = loadAccounts();
    if (list.length === 0) return;
    checkAllAccountsHealth({ skipStealth: true }).catch(() => {});
  }, COOKIE_CHECK_INTERVAL_MS).unref();
}

module.exports = {
  ACCOUNT_PLATFORMS,
  resolveAccountPlatform,
  normalizeAccountPlatform,
  getAll,
  getActive,
  getActiveByPlatform,
  getHasSessionByPlatform,
  resolveRequestAuthOptions,
  getActiveCredentials,
  getActivePlatformCredential,
  getCredentialsById,
  getYtDlpCredentialContext,
  sanitizeCookieDomain,
  inferYtDlpCookieDomain,
  isCookieDomainMatch,
  add,
  remove,
  switchTo,
  getAccountHealth,
  validateCookie,
  checkAccountHealth,
  checkAllAccountsHealth,
};
