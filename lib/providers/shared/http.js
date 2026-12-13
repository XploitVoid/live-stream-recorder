// lib/providers/shared/http.js — Shared HTTPS request client for live platform providers.
// Enforces HTTPS-only, host allowlists, redirect validation, cross-host auth header stripping,
// size caps, timeouts, AbortSignal cancellation, and Stealth v2 headers.

const https = require('https');
const { getProxyAgent, getActiveProxyUrl } = require('../../proxy-config');
const {
  getStealthHeaders,
  getStealthLevel,
  getStealthProfile,
  getStealthRequireProxy,
  isPlatformStealth,
  shouldUseAnonymous,
  assertStealthTransportAllowed,
} = require('../../stealth');
const streamProxy = require('../../native/stream-proxy');
const { MAX_HTTP_HEADER_SIZE } = require('../../utils/paths');

function stripCrossHostAuthHeaders(headers) {
  const out = {};
  if (!headers || typeof headers !== 'object') return out;
  for (const [k, v] of Object.entries(headers)) {
    const lk = k.toLowerCase();
    if (lk === 'authorization' || lk === 'cookie') continue;
    out[k] = v;
  }
  return out;
}

function createProviderHttpClient({
  platform,
  label = platform,
  referer = undefined,
  origin = undefined,
  accept = 'application/json, text/plain, */*',
  isAllowedHost,
  isCookieHost = null,
  getReferer = null,
  buildHeaders = null,
  maxBytes = 2 * 1024 * 1024,
  defaultTimeoutMs = 15_000,
  includeScopeKey = false,
}) {
  if (typeof isAllowedHost !== 'function') {
    throw new Error(`createProviderHttpClient(${platform}): isAllowedHost is required`);
  }

  return async function httpRequest(url, options = {}) {
    const {
      method = 'GET',
      headers = {},
      body = null,
      timeoutMs = defaultTimeoutMs,
      maxRedirects = 3,
      signal = null,
      isAnon,
      ...extraOpts
    } = options;

    if (signal?.aborted) {
      throw new Error(`${label} request aborted`);
    }

    let parsed;
    try {
      parsed = new URL(url);
    } catch {
      throw new Error(`invalid ${platform} request URL`);
    }

    if (parsed.protocol !== 'https:' || parsed.username || parsed.password || !isAllowedHost(parsed.hostname)) {
      throw new Error(`disallowed ${platform} request host`);
    }

    const reqHeaders = typeof isCookieHost === 'function' && !isCookieHost(parsed.hostname)
      ? stripCrossHostAuthHeaders(headers)
      : headers;

    const resolvedIsAnon = typeof isAnon === 'boolean' ? isAnon : (!reqHeaders.Cookie && !reqHeaders.cookie);
    const resolvedHeaders = typeof buildHeaders === 'function'
      ? buildHeaders({ parsed, headers: reqHeaders, isAnon, extraOpts })
      : getStealthHeaders({
          isAnon: resolvedIsAnon,
          platform,
          ...(includeScopeKey ? { scopeKey: parsed.hostname } : {}),
          ...(accept !== undefined ? { accept } : {}),
          ...(typeof getReferer === 'function'
            ? { referer: getReferer(parsed) }
            : (referer !== undefined ? { referer } : {})),
          ...(origin !== undefined ? { origin } : {}),
          extraHeaders: reqHeaders,
        });

    const killSwitchOpts = {
      accountId: options.accountId || null,
      forceAnon: Boolean(options.forceAnon) || isAnon === true,
    };
    assertStealthTransportAllowed(platform, killSwitchOpts);

    const stealthLevel = getStealthLevel();
    const forceSidecar = process.env.TLR_FORCE_STEALTH_SIDECAR === '1';
    const wantStealthSidecar = streamProxy.isStreamProxyAvailable()
      && (forceSidecar || stealthLevel === 'strict' || stealthLevel === 'paranoid' || isPlatformStealth(platform));

    if (wantStealthSidecar) {
      const health = await streamProxy.getStreamProxyHealth().catch(() => null);
      const canUseStealth = Boolean(
        health?.capabilities?.stealthFetch
        && (health.capabilities.tlsImpersonate === true || forceSidecar),
      );
      if (canUseStealth) {
        try {
          const profile = getStealthProfile({
            isAnon: resolvedIsAnon,
            platform,
            ...(includeScopeKey ? { scopeKey: parsed.hostname } : {}),
          });
          const activeProxy = getActiveProxyUrl();
          const requireProxy = Boolean(getStealthRequireProxy() && shouldUseAnonymous(platform, killSwitchOpts));
          const res = await streamProxy.stealthFetchViaSidecar({
            url,
            method,
            headers: resolvedHeaders,
            body,
            profile: profile?.id || 'chrome_131',
            proxyUrl: activeProxy || null,
            timeoutMs,
            maxBytes,
            requireProxy,
          });
          if (signal?.aborted) {
            throw new Error(`${label} request aborted`);
          }
          const loc = res.headers?.location;
          if (res.status >= 300 && res.status < 400 && loc && maxRedirects > 0) {
            let nextParsed;
            try {
              nextParsed = new URL(loc, parsed);
            } catch {
              throw new Error(`invalid ${platform} redirect URL`);
            }
            if (nextParsed.protocol !== 'https:' || nextParsed.username || nextParsed.password || !isAllowedHost(nextParsed.hostname)) {
              throw new Error(`disallowed ${platform} redirect host`);
            }
            const sameHost = nextParsed.hostname.toLowerCase() === parsed.hostname.toLowerCase();
            const nextHeaders = sameHost ? headers : stripCrossHostAuthHeaders(headers);
            return httpRequest(nextParsed.toString(), {
              ...options,
              method: 'GET',
              body: null,
              headers: nextHeaders,
              maxRedirects: maxRedirects - 1,
              ...(typeof isAnon === 'boolean' ? { isAnon: sameHost ? isAnon : true } : {}),
            });
          }
          return {
            status: res.status,
            ok: res.ok,
            text: res.text,
          };
        } catch (err) {
          if (signal?.aborted || err?.code === 'STEALTH_PROXY_REQUIRED') {
            throw err;
          }
          if (err?.message?.includes('redirect') || err?.message?.includes('disallowed')) {
            throw err;
          }
          // Fall back to Node https.request on sidecar transport/unavailable failure.
        }
      }
    }

    return new Promise((resolve, reject) => {
      if (signal?.aborted) {
        reject(new Error(`${label} request aborted`));
        return;
      }

      let settled = false;
      let wallTimer = null;
      let abortCleanup = null;
      const clearTimers = () => {
        if (wallTimer) {
          clearTimeout(wallTimer);
          wallTimer = null;
        }
        if (abortCleanup) {
          abortCleanup();
          abortCleanup = null;
        }
      };
      const finish = (err, val) => {
        if (settled) return;
        settled = true;
        clearTimers();
        if (err) reject(err);
        else resolve(val);
      };

      const agent = getProxyAgent();
      const req = https.request(
        parsed,
        {
          method,
          agent: agent || undefined,
          timeout: timeoutMs,
          maxHeaderSize: MAX_HTTP_HEADER_SIZE,
          headers: resolvedHeaders,
        },
        (res) => {
          const status = res.statusCode || 0;
          const loc = res.headers.location;
          if (status >= 300 && status < 400 && loc && maxRedirects > 0) {
            clearTimers();
            res.on('error', () => {});
            res.resume();
            let nextParsed;
            try {
              nextParsed = new URL(loc, parsed);
            } catch {
              finish(new Error(`invalid ${platform} redirect URL`));
              return;
            }
            if (nextParsed.protocol !== 'https:' || nextParsed.username || nextParsed.password || !isAllowedHost(nextParsed.hostname)) {
              finish(new Error(`disallowed ${platform} redirect host`));
              return;
            }
            const sameHost = nextParsed.hostname.toLowerCase() === parsed.hostname.toLowerCase();
            const nextHeaders = sameHost ? headers : stripCrossHostAuthHeaders(headers);
            httpRequest(nextParsed.toString(), {
              ...options,
              method: 'GET',
              body: null,
              headers: nextHeaders,
              maxRedirects: maxRedirects - 1,
              ...(typeof isAnon === 'boolean' ? { isAnon: sameHost ? isAnon : true } : {}),
            }).then((v) => finish(null, v), (err) => finish(err));
            return;
          }

          const chunks = [];
          let total = 0;
          res.on('data', (c) => {
            if (settled) return;
            total += c.length;
            if (total > maxBytes) {
              const err = new Error(`${label} response exceeded size limit`);
              finish(err);
              try { res.destroy(); } catch {}
              try { req.destroy(err); } catch {}
              return;
            }
            chunks.push(c);
          });
          res.on('end', () => {
            finish(null, {
              status,
              ok: status >= 200 && status < 300,
              text: Buffer.concat(chunks).toString('utf8'),
            });
          });
          res.on('close', () => {
            if (!settled && !res.complete) {
              finish(new Error(`${label} stream closed prematurely`));
            }
          });
          res.on('error', (err) => finish(err));
        },
      );

      wallTimer = setTimeout(() => {
        const err = new Error(`${label} API timeout after ${timeoutMs}ms`);
        try { req.destroy(err); } catch {}
        finish(err);
      }, timeoutMs);
      wallTimer.unref?.();

      req.on('timeout', () => req.destroy(new Error(`${label} API timeout after ${timeoutMs}ms`)));
      req.on('error', (err) => finish(err));

      if (signal) {
        const onAbort = () => req.destroy(new Error(`${label} request aborted`));
        signal.addEventListener('abort', onAbort, { once: true });
        abortCleanup = () => signal.removeEventListener('abort', onAbort);
      }

      if (body) req.write(body);
      req.end();
    });
  };
}

module.exports = {
  stripCrossHostAuthHeaders,
  createProviderHttpClient,
};
