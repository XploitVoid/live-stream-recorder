// lib/hls-proxy.js — HLS/CDN upstream fetch, DNS-rebinding & SSRF guard, per-IP rate limiting, and host Referer mapping.

const crypto = require('crypto');
const http = require('http');
const https = require('https');
const net = require('net');
const { Readable } = require('stream');
const {
  isAllowedProxyUrl,
  isValidStreamUrl,
  isPrivateHostname,
  isPrivateOrReservedIp,
  stripIpBrackets,
  registerDynamicCdnUrl,
  getDynamicCdnReferer,
  assertPublicDns,
  createPinnedLookup,
  MAX_HTTP_HEADER_SIZE,
} = require('./utils');
const { getProxyAgent } = require('./proxy-config');
const { assertStealthTransportAllowed } = require('./stealth');

const proxyHitsByIp = new Map(); // ip -> { count, resetAt }
const PROXY_RATE_WINDOW = 10_000; // 10 seconds
const PROXY_RATE_LIMIT = 800;     // max requests per IP per window
const MAX_PROXY_IPS = 10_000;
const UPSTREAM_TIMEOUT_MS = 15_000;
const MAX_MANIFEST_BYTES = 2 * 1024 * 1024; // 2 MB cap for m3u8 playlists

setInterval(() => {
  const now = Date.now();
  for (const [ip, b] of proxyHitsByIp) {
    if (b.resetAt < now) proxyHitsByIp.delete(ip);
  }
}, 60_000).unref();

const SAFE_RESPONSE_HEADERS = new Set([
  'content-type',
  'content-range',
  'accept-ranges',
  'cache-control',
  'etag',
  'last-modified',
]);

const BLOCKED_CONTENT_TYPES = /^(?:text\/html|application\/xhtml\+xml|image\/svg\+xml|application\/javascript|text\/javascript|application\/x-javascript)/i;

function stripAuthHeadersOnRedirect(headers) {
  const out = {};
  if (!headers || typeof headers !== 'object') return out;
  for (const [k, v] of Object.entries(headers)) {
    const lk = k.toLowerCase();
    if (lk === 'cookie' || lk === 'authorization') continue;
    out[k] = v;
  }
  return out;
}

function requestViaAgent(target, headers, agent, timeoutMs, { lookup, method = 'GET', signal = null } = {}) {
  return new Promise((resolve, reject) => {
    if (signal?.aborted) {
      reject(new Error('upstream request aborted'));
      return;
    }
    const parsed = new URL(target);
    const mod = parsed.protocol === 'http:' ? http : https;
    let settled = false;
    let wallTimer = null;
    let abortCleanup = null;
    const clearWall = () => {
      if (wallTimer) {
        clearTimeout(wallTimer);
        wallTimer = null;
      }
      if (abortCleanup) {
        abortCleanup();
        abortCleanup = null;
      }
    };
    const reqOpts = {
      method,
      headers,
      agent: agent || undefined,
      maxHeaderSize: MAX_HTTP_HEADER_SIZE,
      ...(lookup ? { lookup } : {}),
    };
    const req = mod.request(parsed, reqOpts, (res) => {
      clearWall();
      req.setTimeout(0);
      if (settled || signal?.aborted) {
        try { res.destroy(); } catch {}
        return;
      }
      settled = true;
      const hdrs = {
        get: (name) => {
          const v = res.headers[name.toLowerCase()];
          return Array.isArray(v) ? v.join(', ') : (v ?? null);
        },
        forEach: (cb) => {
          for (const [k, v] of Object.entries(res.headers)) {
            if (v !== undefined) cb(Array.isArray(v) ? v.join(', ') : String(v), k);
          }
        },
      };
      resolve({
        status: res.statusCode || 502,
        finalUrl: target,
        headers: hdrs,
        getNodeStream: () => res,
        cancelBody: () => { try { res.destroy(); } catch {} },
        readBuffer: (maxBytes, bufTimeoutMs = UPSTREAM_TIMEOUT_MS) => new Promise((resBuf, rejBuf) => {
          const chunks = [];
          let total = 0;
          let ended = false;
          const finish = (err, buf) => {
            if (ended) return;
            ended = true;
            clearTimeout(timer);
            if (err) rejBuf(err);
            else resBuf(buf);
          };
          const timer = setTimeout(() => {
            try { res.destroy(); } catch {}
            finish(new Error('manifest timeout'));
          }, bufTimeoutMs);
          timer.unref?.();
          res.on('data', (c) => {
            total += c.length;
            if (total > maxBytes) {
              try { res.destroy(); } catch {}
              return finish(new Error('manifest too large'));
            }
            chunks.push(c);
          });
          res.on('end', () => finish(null, Buffer.concat(chunks)));
          res.on('close', () => {
            if (!ended) finish(new Error('upstream closed early'));
          });
          res.on('error', (err) => finish(err));
        }),
      });
    });
    const failOnce = (err) => {
      if (settled) return;
      settled = true;
      clearWall();
      reject(err);
    };
    wallTimer = setTimeout(() => {
      const err = new Error('upstream timeout');
      try { req.destroy(err); } catch {}
      failOnce(err);
    }, timeoutMs);
    wallTimer.unref?.();
    req.setTimeout(timeoutMs, () => {
      req.destroy(new Error('upstream timeout'));
    });
    req.on('error', failOnce);
    if (signal) {
      const onAbort = () => {
        const err = new Error('upstream request aborted');
        try { req.destroy(err); } catch {}
        failOnce(err);
      };
      signal.addEventListener('abort', onAbort, { once: true });
      abortCleanup = () => signal.removeEventListener('abort', onAbort);
    }
    req.end();
  });
}

function wrapFetchResponse(res, target) {
  let cachedNodeStream = null;
  let activeReader = null;
  let cancelled = false;
  return {
    status: res.status,
    finalUrl: target,
    headers: res.headers,
    getNodeStream: () => {
      if (!res.body) return null;
      if (!cachedNodeStream) cachedNodeStream = Readable.fromWeb(res.body);
      return cachedNodeStream;
    },
    cancelBody: async () => {
      cancelled = true;
      try {
        if (cachedNodeStream) {
          cachedNodeStream.destroy();
        } else if (activeReader) {
          await activeReader.cancel(new Error('manifest aborted'));
        } else if (res.body && !res.body.locked) {
          await res.body.cancel();
        }
      } catch {}
    },
    readBuffer: async (maxBytes, bufTimeoutMs = UPSTREAM_TIMEOUT_MS) => {
      if (!res.body) return Buffer.alloc(0);
      const reader = res.body.getReader();
      activeReader = reader;
      const chunks = [];
      let total = 0;
      let timedOut = false;
      const timer = setTimeout(() => {
        timedOut = true;
        try { reader.cancel(new Error('manifest timeout')).catch(() => {}); } catch {}
      }, bufTimeoutMs);
      timer.unref?.();
      try {
        while (true) {
          const { done, value } = await reader.read();
          if (timedOut) throw new Error('manifest timeout');
          if (cancelled) throw new Error('manifest aborted');
          if (done) break;
          total += value.byteLength;
          if (total > maxBytes) {
            try { await reader.cancel(); } catch {}
            throw new Error('manifest too large');
          }
          chunks.push(Buffer.from(value));
        }
        return Buffer.concat(chunks);
      } finally {
        clearTimeout(timer);
        if (activeReader === reader) activeReader = null;
      }
    },
  };
}

// Manually follow redirects so each hop is re-validated against the CDN
// allowlist AND DNS-resolved to public IPs (defending against DNS rebinding).
async function safeFetch(target, init = {}, hops = 0) {
  if (hops > 4) throw new Error('too many redirects');
  if (!isAllowedProxyUrl(target)) throw new Error('redirect to disallowed host');
  const parsed = new URL(target);
  const agent = getProxyAgent();
  let pinnedRecords = null;
  if (!agent) {
    pinnedRecords = await assertPublicDns(parsed.hostname);
  }
  const upstream = agent
    ? await requestViaAgent(target, init.headers || {}, agent, UPSTREAM_TIMEOUT_MS, {
        method: init.method || 'GET',
        signal: init.signal || null,
      })
    : await requestViaAgent(target, init.headers || {}, null, UPSTREAM_TIMEOUT_MS, {
        lookup: createPinnedLookup(pinnedRecords),
        method: init.method || 'GET',
        signal: init.signal || null,
      });

  // Manual redirect handling — surface 3xx + Location to validate.
  if (upstream.status >= 300 && upstream.status < 400) {
    const loc = upstream.headers.get('location');
    if (!loc) return upstream;
    let next;
    try { next = new URL(loc, target).toString(); } catch { return upstream; }
    await upstream.cancelBody();
    const sameHost = new URL(next).hostname.toLowerCase() === parsed.hostname.toLowerCase();
    const nextInit = sameHost ? init : { ...init, headers: stripAuthHeadersOnRedirect(init.headers) };
    return safeFetch(next, nextInit, hops + 1);
  }
  return upstream;
}

async function resolveSafeRedirectUrl(initialUrl, { allowProxyListOnly = false, headers = {}, maxHops = 4, timeoutMs = 4000 } = {}) {
  const isUrlAllowed = allowProxyListOnly ? isAllowedProxyUrl : isValidStreamUrl;
  let cur = initialUrl;
  if (!isUrlAllowed(cur)) {
    throw new Error('redirect to disallowed host');
  }
  const agent = getProxyAgent();
  let curHeaders = { ...headers };
  for (let hop = 0; hop < maxHops; hop++) {
    const parsed = new URL(cur);
    let lookup;
    if (!agent) {
      const pinnedRecords = await assertPublicDns(parsed.hostname);
      lookup = createPinnedLookup(pinnedRecords);
    }
    let probe;
    try {
      probe = await requestViaAgent(cur, curHeaders, agent || undefined, timeoutMs, {
        method: 'HEAD',
        lookup,
      });
      if (probe.status === 400 || probe.status === 403 || probe.status === 405 || probe.status === 501) {
        try { probe.cancelBody(); } catch {}
        probe = await requestViaAgent(cur, { ...curHeaders, Range: 'bytes=0-0' }, agent || undefined, timeoutMs, {
          method: 'GET',
          lookup,
        });
      }
    } catch {
      return { url: cur, isHls: /\.m3u8(?:$|\?)/i.test(cur) };
    }
    const status = probe.status;
    const loc = probe.headers.get('location');
    const ct = probe.headers.get('content-type') || '';
    try { probe.cancelBody(); } catch {}
    if (status >= 300 && status < 400 && loc) {
      let next;
      try { next = new URL(loc, cur).toString(); } catch { throw new Error('invalid redirect URL'); }
      if (!isUrlAllowed(next)) throw new Error('redirect to disallowed host');
      const nextParsed = new URL(next);
      if (!agent) {
        await assertPublicDns(nextParsed.hostname);
      }
      if (nextParsed.hostname.toLowerCase() !== parsed.hostname.toLowerCase()) {
        curHeaders = stripAuthHeadersOnRedirect(curHeaders);
      }
      cur = next;
      continue;
    }
    return {
      url: cur,
      isHls: /mpegurl|m3u8/i.test(ct) || /\.m3u8(?:$|\?)/i.test(cur),
    };
  }
  throw new Error('too many redirects');
}

async function startSafeLocalHlsProxy({
  url,
  headers = {},
  allowProxyListOnly = false,
  platform = 'tiktok',
  accountId = null,
  forceAnon = false,
} = {}) {
  const isUrlAllowed = allowProxyListOnly ? isAllowedProxyUrl : isValidStreamUrl;
  if (!isUrlAllowed(url)) {
    throw new Error('disallowed HLS URL');
  }
  const token = crypto.randomBytes(16).toString('hex');
  const manifestPath = `/${token}/manifest.m3u8`;
  const proxyPath = `/${token}/proxy`;
  const sockets = new Set();
  let closed = false;

  const fetchUpstreamWithSSRF = async (target, initHeaders, ac, hops = 0) => {
    if (hops > 4) throw new Error('too many redirects');
    if (!isUrlAllowed(target)) throw new Error('redirect to disallowed host');
    const parsed = new URL(target);
    assertStealthTransportAllowed(platform, { accountId, forceAnon });
    const agent = getProxyAgent();
    let lookup;
    if (!agent) {
      const pinnedRecords = await assertPublicDns(parsed.hostname);
      lookup = createPinnedLookup(pinnedRecords);
    }
    const upstream = await requestViaAgent(target, initHeaders, agent || undefined, UPSTREAM_TIMEOUT_MS, {
      lookup,
      method: 'GET',
      signal: ac.signal,
    });
    if (upstream.status >= 300 && upstream.status < 400) {
      const loc = upstream.headers.get('location');
      if (!loc) return upstream;
      let next;
      try { next = new URL(loc, target).toString(); } catch { return upstream; }
      try { upstream.cancelBody(); } catch {}
      const sameHost = new URL(next).hostname.toLowerCase() === parsed.hostname.toLowerCase();
      const nextHeaders = sameHost ? initHeaders : stripAuthHeadersOnRedirect(initHeaders);
      return fetchUpstreamWithSSRF(next, nextHeaders, ac, hops + 1);
    }
    return upstream;
  };

  let port = 0;
  const server = http.createServer(async (req, res) => {
    if (closed) {
      res.writeHead(503);
      res.end();
      return;
    }
    let reqUrl;
    try {
      reqUrl = new URL(req.url || '/', `http://127.0.0.1:${port || 80}`);
    } catch {
      res.writeHead(400);
      res.end('bad request');
      return;
    }
    let target = null;
    if (reqUrl.pathname === manifestPath) {
      target = url;
    } else if (reqUrl.pathname === proxyPath) {
      target = reqUrl.searchParams.get('u');
    } else {
      res.writeHead(404);
      res.end('not found');
      return;
    }
    if (!target || !isUrlAllowed(target)) {
      res.writeHead(403);
      res.end('disallowed url');
      return;
    }

    const ac = new AbortController();
    let upstream = null;
    const onClose = () => {
      try { ac.abort(); } catch {}
      try { upstream?.cancelBody?.(); } catch {}
    };
    res.on('close', onClose);

    try {
      upstream = await fetchUpstreamWithSSRF(target, headers, ac);
      if (closed || res.destroyed || res.writableEnded) {
        try { upstream.cancelBody(); } catch {}
        return;
      }
      const ct = upstream.headers.get('content-type') || '';
      if (BLOCKED_CONTENT_TYPES.test(ct)) {
        try { upstream.cancelBody(); } catch {}
        res.writeHead(502, { 'content-type': 'text/plain' });
        res.end('disallowed upstream content-type');
        return;
      }
      const effectiveUrl = upstream.finalUrl || target;
      const sendRewrittenM3u8 = (text, effUrl, statusCode) => {
        const baseUrl = new URL(effUrl);
        const rewriteUri = (rawUri) => {
          const abs = new URL(rawUri, baseUrl).toString();
          if (!isValidStreamUrl(abs)) return null;
          if (allowProxyListOnly && !isAllowedProxyUrl(abs)) {
            registerDynamicCdnUrl(abs, { referer: headers.Referer || headers.referer || '', platform });
            if (!isAllowedProxyUrl(abs)) return null;
          }
          return `http://127.0.0.1:${port}${proxyPath}?u=${encodeURIComponent(abs)}`;
        };
        const rewritten = text
          .split('\n')
          .map((line) => {
            const trimmed = line.trim();
            if (!trimmed || trimmed.startsWith('#')) {
              return line.replace(/URI="([^"]+)"/g, (full, rawU) => {
                try {
                  const proxied = rewriteUri(rawU);
                  return proxied ? `URI="${proxied}"` : 'URI=""';
                } catch {
                  return 'URI=""';
                }
              });
            }
            try {
              const proxied = rewriteUri(trimmed);
              return proxied || '# disallowed segment skipped';
            } catch {
              return '# disallowed segment skipped';
            }
          })
          .join('\n');
        res.writeHead(statusCode, {
          'content-type': 'application/vnd.apple.mpegurl',
          'cache-control': 'no-store',
        });
        res.end(rewritten);
      };

      const isM3u8 = upstream.status >= 200 && upstream.status < 300
        && (/mpegurl|m3u8/i.test(ct) || /\.m3u8(?:$|\?)/i.test(effectiveUrl));
      if (isM3u8) {
        const buf = await upstream.readBuffer(MAX_MANIFEST_BYTES);
        if (closed || res.destroyed || res.writableEnded) return;
        sendRewrittenM3u8(buf.toString('utf8'), effectiveUrl, upstream.status);
        return;
      }

      const outHeaders = {};
      upstream.headers.forEach((v, k) => {
        const lk = k.toLowerCase();
        if (SAFE_RESPONSE_HEADERS.has(lk)) outHeaders[lk] = v;
      });
      const nodeStream = upstream.getNodeStream();
      if (!nodeStream) {
        res.writeHead(upstream.status, outHeaders);
        res.end();
        return;
      }

      if (upstream.status >= 200 && upstream.status < 300) {
        const peek = await new Promise((resolve, reject) => {
          const chunks = [];
          let total = 0;
          let done = false;
          const timer = setTimeout(() => {
            try { nodeStream.destroy(new Error('upstream peek timeout')); } catch {}
            finish(new Error('upstream peek timeout'));
          }, UPSTREAM_TIMEOUT_MS);
          timer.unref?.();
          const cleanupPeek = () => {
            clearTimeout(timer);
            nodeStream.off('data', onData);
            nodeStream.off('end', onEnd);
            nodeStream.off('error', onErr);
            nodeStream.off('close', onStreamClose);
          };
          const finish = (err, val) => {
            if (done) return;
            done = true;
            cleanupPeek();
            if (err) reject(err);
            else resolve(val);
          };
          const onData = (chunk) => {
            const b = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk);
            chunks.push(b);
            total += b.length;
            if (total >= 16) {
              nodeStream.pause();
              finish(null, { firstBuf: Buffer.concat(chunks), ended: false });
            }
          };
          const onEnd = () => finish(null, { firstBuf: Buffer.concat(chunks), ended: true });
          const onErr = (e) => finish(e);
          const onStreamClose = () => finish(null, { firstBuf: Buffer.concat(chunks), ended: true });
          nodeStream.on('data', onData);
          nodeStream.on('end', onEnd);
          nodeStream.on('error', onErr);
          nodeStream.on('close', onStreamClose);
        });
        if (closed || res.destroyed || res.writableEnded) {
          try { nodeStream.destroy(); } catch {}
          return;
        }
        const prefix = peek.firstBuf.subarray(0, 64).toString('utf8').replace(/^\uFEFF/, '').trimStart();
        if (/^#EXTM3U/i.test(prefix)) {
          let fullBuf = peek.firstBuf;
          if (!peek.ended) {
            fullBuf = await new Promise((resolve, reject) => {
              const chunks = peek.firstBuf.length > 0 ? [peek.firstBuf] : [];
              let total = peek.firstBuf.length;
              let done = false;
              const timer = setTimeout(() => {
                try { nodeStream.destroy(new Error('manifest timeout')); } catch {}
                finish(new Error('manifest timeout'));
              }, UPSTREAM_TIMEOUT_MS);
              timer.unref?.();
              const cleanupRead = () => {
                clearTimeout(timer);
                nodeStream.off('data', onData);
                nodeStream.off('end', onEnd);
                nodeStream.off('error', onErr);
                nodeStream.off('close', onStreamClose);
              };
              const finish = (err, val) => {
                if (done) return;
                done = true;
                cleanupRead();
                if (err) reject(err);
                else resolve(val);
              };
              const onData = (chunk) => {
                const b = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk);
                total += b.length;
                if (total > MAX_MANIFEST_BYTES) {
                  try { nodeStream.destroy(); } catch {}
                  finish(new Error('manifest too large'));
                  return;
                }
                chunks.push(b);
              };
              const onEnd = () => finish(null, Buffer.concat(chunks));
              const onErr = (e) => finish(e);
              const onStreamClose = () => finish(new Error('manifest stream closed prematurely'));
              nodeStream.on('data', onData);
              nodeStream.on('end', onEnd);
              nodeStream.on('error', onErr);
              nodeStream.on('close', onStreamClose);
              nodeStream.resume();
            });
          }
          if (closed || res.destroyed || res.writableEnded) return;
          sendRewrittenM3u8(fullBuf.toString('utf8'), effectiveUrl, upstream.status);
          return;
        }
        res.writeHead(upstream.status, outHeaders);
        if (peek.firstBuf.length > 0) {
          res.write(peek.firstBuf);
        }
        if (peek.ended) {
          res.end();
          return;
        }
      } else {
        res.writeHead(upstream.status, outHeaders);
      }

      nodeStream.on('error', () => {
        if (!res.writableEnded) {
          try { res.end(); } catch {}
        }
      });
      nodeStream.pipe(res);
    } catch (err) {
      try { upstream?.cancelBody?.(); } catch {}
      if (!res.headersSent && !res.destroyed) {
        const status = err?.code === 'STEALTH_PROXY_REQUIRED' ? 403 : 502;
        res.writeHead(status, { 'content-type': 'text/plain' });
        res.end(err?.message || 'proxy error');
      } else if (!res.writableEnded) {
        try { res.end(); } catch {}
      }
    } finally {
      res.off('close', onClose);
    }
  });

  server.on('connection', (sock) => {
    sockets.add(sock);
    sock.on('close', () => sockets.delete(sock));
  });

  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', () => {
      server.off('error', reject);
      const addr = server.address();
      port = addr && typeof addr === 'object' ? addr.port : 0;
      resolve();
    });
  });

  return {
    manifestUrl: `http://127.0.0.1:${port}${manifestPath}`,
    port,
    close: () => {
      if (closed) return;
      closed = true;
      for (const s of sockets) {
        try { s.destroy(); } catch {}
      }
      sockets.clear();
      try { server.close(); } catch {}
    },
  };
}

/**
 * Ephemeral loopback HTTP/CONNECT forward proxy that enforces public-IP SSRF
 * validation and DNS pinning on every connection/hop for child binaries (yt-dlp/streamlink).
 */
async function startSafeLocalForwardProxy() {
  const sockets = new Set();
  let closed = false;

  const server = http.createServer(async (req, res) => {
    if (closed) {
      res.writeHead(503);
      res.end();
      return;
    }
    let parsed;
    try {
      parsed = new URL(req.url || '');
    } catch {
      res.writeHead(400, { 'content-type': 'text/plain' });
      res.end('invalid proxy URL');
      return;
    }
    if (parsed.protocol !== 'http:' || !isValidStreamUrl(parsed.toString())) {
      res.writeHead(403, { 'content-type': 'text/plain' });
      res.end('disallowed proxy target');
      return;
    }
    const cleanHost = stripIpBrackets(parsed.hostname);
    if (isPrivateHostname(cleanHost) || (net.isIP(cleanHost) && isPrivateOrReservedIp(cleanHost))) {
      res.writeHead(403, { 'content-type': 'text/plain' });
      res.end('disallowed private host');
      return;
    }

    let pinnedRecords;
    try {
      pinnedRecords = await assertPublicDns(cleanHost);
    } catch {
      res.writeHead(403, { 'content-type': 'text/plain' });
      res.end('DNS resolved to disallowed IP');
      return;
    }
    if (closed || res.destroyed || res.writableEnded) return;

    const fwdHeaders = {};
    for (const [k, v] of Object.entries(req.headers || {})) {
      const lk = k.toLowerCase();
      if (lk === 'proxy-connection' || lk === 'proxy-authorization') continue;
      fwdHeaders[k] = v;
    }
    const upReq = http.request(
      parsed,
      {
        method: req.method || 'GET',
        headers: fwdHeaders,
        lookup: createPinnedLookup(pinnedRecords),
        maxHeaderSize: MAX_HTTP_HEADER_SIZE,
        timeout: UPSTREAM_TIMEOUT_MS,
      },
      (upRes) => {
        if (closed || res.destroyed || res.writableEnded) {
          try { upRes.destroy(); } catch {}
          return;
        }
        res.writeHead(upRes.statusCode || 502, upRes.headers);
        upRes.on('error', () => {
          if (!res.writableEnded) {
            try { res.end(); } catch {}
          }
        });
        upRes.pipe(res);
      },
    );
    upReq.on('timeout', () => upReq.destroy(new Error('upstream timeout')));
    upReq.on('error', () => {
      if (!res.headersSent && !res.destroyed) {
        res.writeHead(502, { 'content-type': 'text/plain' });
        res.end('proxy upstream error');
      } else if (!res.writableEnded) {
        try { res.end(); } catch {}
      }
    });
    res.on('close', () => {
      try { upReq.destroy(); } catch {}
    });
    req.pipe(upReq);
  });

  server.on('connect', async (req, clientSocket, head) => {
    sockets.add(clientSocket);
    clientSocket.on('close', () => sockets.delete(clientSocket));
    if (closed) {
      try { clientSocket.destroy(); } catch {}
      return;
    }
    let parsed;
    try {
      parsed = new URL(`http://${req.url || ''}`);
    } catch {
      try { clientSocket.end('HTTP/1.1 400 Bad Request\r\n\r\n'); } catch {}
      return;
    }
    const cleanHost = stripIpBrackets(parsed.hostname);
    const port = parsed.port ? Number(parsed.port) : 443;
    if (
      !cleanHost ||
      !Number.isInteger(port) ||
      port < 1 ||
      port > 65535 ||
      isPrivateHostname(cleanHost) ||
      (net.isIP(cleanHost) && isPrivateOrReservedIp(cleanHost))
    ) {
      try { clientSocket.end('HTTP/1.1 403 Forbidden\r\n\r\n'); } catch {}
      return;
    }
    let pinnedRecords;
    try {
      pinnedRecords = await assertPublicDns(cleanHost);
    } catch {
      try { clientSocket.end('HTTP/1.1 403 Forbidden\r\n\r\n'); } catch {}
      return;
    }
    if (closed || clientSocket.destroyed) return;

    const upstreamSocket = net.connect({
      host: cleanHost,
      port,
      lookup: createPinnedLookup(pinnedRecords),
    });
    sockets.add(upstreamSocket);
    upstreamSocket.on('close', () => sockets.delete(upstreamSocket));
    upstreamSocket.setTimeout(UPSTREAM_TIMEOUT_MS);

    let established = false;
    upstreamSocket.on('connect', () => {
      established = true;
      upstreamSocket.setTimeout(0);
      if (closed || clientSocket.destroyed) {
        try { upstreamSocket.destroy(); } catch {}
        return;
      }
      clientSocket.write('HTTP/1.1 200 Connection Established\r\n\r\n');
      if (head && head.length > 0) upstreamSocket.write(head);
      clientSocket.pipe(upstreamSocket);
      upstreamSocket.pipe(clientSocket);
    });
    const teardown = () => {
      try { upstreamSocket.destroy(); } catch {}
      try { clientSocket.destroy(); } catch {}
    };
    upstreamSocket.on('timeout', teardown);
    upstreamSocket.on('error', () => {
      if (!established && !clientSocket.destroyed) {
        try { clientSocket.end('HTTP/1.1 502 Bad Gateway\r\n\r\n'); } catch {}
      }
      teardown();
    });
    clientSocket.on('error', teardown);
    clientSocket.on('close', () => {
      try { upstreamSocket.destroy(); } catch {}
    });
  });

  server.on('connection', (sock) => {
    sockets.add(sock);
    sock.on('close', () => sockets.delete(sock));
  });

  let port = 0;
  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', () => {
      server.off('error', reject);
      const addr = server.address();
      port = addr && typeof addr === 'object' ? addr.port : 0;
      resolve();
    });
  });

  return {
    port,
    proxyUrl: `http://127.0.0.1:${port}`,
    close: () => {
      if (closed) return;
      closed = true;
      for (const s of sockets) {
        try { s.destroy(); } catch {}
      }
      sockets.clear();
      try { server.close(); } catch {}
    },
  };
}

function checkProxyRate(ip) {
  const now = Date.now();
  let bucket = proxyHitsByIp.get(ip);
  if (!bucket || bucket.resetAt < now) {
    if (!bucket && proxyHitsByIp.size >= MAX_PROXY_IPS) {
      const oldestKey = proxyHitsByIp.keys().next().value;
      if (oldestKey !== undefined) proxyHitsByIp.delete(oldestKey);
    }
    bucket = { count: 0, resetAt: now + PROXY_RATE_WINDOW };
    proxyHitsByIp.set(ip, bucket);
  }
  bucket.count++;
  return bucket.count <= PROXY_RATE_LIMIT;
}

function resolveRefererForHost(host) {
  const h = String(host || '').toLowerCase();
  if (h.endsWith('.ttvnw.net') || h === 'ttvnw.net' || h.endsWith('.jtvnw.net') || h === 'jtvnw.net') {
    return 'https://www.twitch.tv/';
  }
  if (
    h.endsWith('.googlevideo.com') || h === 'googlevideo.com' ||
    h.endsWith('.ytimg.com') || h === 'ytimg.com' ||
    h.endsWith('.ggpht.com') || h === 'ggpht.com'
  ) {
    return 'https://www.youtube.com/';
  }
  if (h.endsWith('.live-video.net') || h === 'live-video.net' || h.endsWith('.kick.com') || h === 'kick.com') {
    return 'https://kick.com/';
  }
  if (
    h.endsWith('.sooplive.co.kr') || h === 'sooplive.co.kr' ||
    h.endsWith('.afreecatv.com') || h === 'afreecatv.com' ||
    h.endsWith('.afreeca.tv') || h === 'afreeca.tv'
  ) {
    return 'https://play.sooplive.co.kr/';
  }
  if (h.endsWith('.sooplive.com') || h === 'sooplive.com' || h.endsWith('.sooplive-cdn.com') || h === 'sooplive-cdn.com') {
    return 'https://play.sooplive.com/';
  }
  if (
    h === 'chzzk.naver.com' || h.endsWith('.chzzk.naver.com') ||
    h === 'pstatic.net' || h.endsWith('.pstatic.net') ||
    h === 'navercdn.com' || h.endsWith('.navercdn.com') ||
    h === 'ncloudstorage.com' || h.endsWith('.ncloudstorage.com') ||
    h === 'livecloud-thumb.akamaized.net'
  ) {
    return 'https://chzzk.naver.com/';
  }
  if (
    h === 'bilibili.com' || h.endsWith('.bilibili.com') ||
    h === 'bilivideo.com' || h.endsWith('.bilivideo.com') ||
    h === 'bilivideo.cn' || h.endsWith('.bilivideo.cn') ||
    h === 'hdslb.com' || h.endsWith('.hdslb.com') ||
    h === 'bilicdn1.com' || h.endsWith('.bilicdn1.com')
  ) {
    return 'https://live.bilibili.com/';
  }
  if (
    h === 'twitcasting.tv' || h.endsWith('.twitcasting.tv') ||
    h === 'twitcasting.jp' || h.endsWith('.twitcasting.jp')
  ) {
    return 'https://twitcasting.tv/';
  }
  if (
    h === 'rumble.com' || h.endsWith('.rumble.com') ||
    h === 'rumble.cloud' || h.endsWith('.rumble.cloud') ||
    h === 'rmbl.ws' || h.endsWith('.rmbl.ws') ||
    h === '1a-1791.com' || h.endsWith('.1a-1791.com')
  ) {
    return 'https://rumble.com/';
  }
  if (
    h === '17.live' || h.endsWith('.17.live') ||
    h === '17app.co' || h.endsWith('.17app.co') ||
    h === '17media.jp' || h.endsWith('.17media.jp') ||
    h === '17media.tw' || h.endsWith('.17media.tw') ||
    h === '17cdn.net' || h.endsWith('.17cdn.net')
  ) {
    return 'https://17.live/';
  }
  if (
    h === 'younow.com' || h.endsWith('.younow.com') ||
    h === 'younow.tv' || h.endsWith('.younow.tv')
  ) {
    return 'https://www.younow.com/';
  }
  if (
    h === 'mixch.tv' || h.endsWith('.mixch.tv') ||
    h === 'mixch.jp' || h.endsWith('.mixch.jp')
  ) {
    return 'https://mixch.tv/';
  }
  if (
    h === 'rutube.ru' || h.endsWith('.rutube.ru') ||
    h === 'rtbcdn.ru' || h.endsWith('.rtbcdn.ru') ||
    h === 'rutubelist.ru' || h.endsWith('.rutubelist.ru')
  ) {
    return 'https://rutube.ru/';
  }
  if (
    h === 'x.com' || h.endsWith('.x.com') || h === 'twitter.com' || h.endsWith('.twitter.com') ||
    h === 'twimg.com' || h.endsWith('.twimg.com') || h === 'pscp.tv' || h.endsWith('.pscp.tv') || h === 'periscope.tv' || h.endsWith('.periscope.tv')
  ) {
    return 'https://x.com/';
  }
  if (
    h === 'douyin.com' || h.endsWith('.douyin.com') || h === 'douyincdn.com' || h.endsWith('.douyincdn.com') ||
    h === 'douyinpic.com' || h.endsWith('.douyinpic.com') || h === 'douyinvod.com' || h.endsWith('.douyinvod.com') ||
    h === 'bytecdn.cn' || h.endsWith('.bytecdn.cn') || h === 'bytedance.com' || h.endsWith('.bytedance.com')
  ) {
    return 'https://live.douyin.com/';
  }
  if (
    h === 'douyu.com' || h.endsWith('.douyu.com') || h === 'douyucdn.cn' || h.endsWith('.douyucdn.cn') ||
    h === 'douyucdn2.cn' || h.endsWith('.douyucdn2.cn') || h === 'douyuscdn.com' || h.endsWith('.douyuscdn.com')
  ) {
    return 'https://www.douyu.com/';
  }
  if (
    h === 'huya.com' || h.endsWith('.huya.com') || h === 'msstatic.com' || h.endsWith('.msstatic.com') || h === 'hycdn.cn' || h.endsWith('.hycdn.cn')
  ) {
    return 'https://www.huya.com/';
  }
  if (
    h === 'kwai.com' || h.endsWith('.kwai.com') || h === 'kuaishou.com' || h.endsWith('.kuaishou.com') ||
    h === 'yximgs.com' || h.endsWith('.yximgs.com') || h === 'kwimgs.com' || h.endsWith('.kwimgs.com') || h === 'kwaicdn.com' || h.endsWith('.kwaicdn.com')
  ) {
    return 'https://live.kuaishou.com/';
  }
  if (h === 'pandalive.co.kr' || h.endsWith('.pandalive.co.kr') || h === 'pandalive.tv' || h.endsWith('.pandalive.tv')) {
    return 'https://www.pandalive.co.kr/';
  }
  if (h === 'flextv.co.kr' || h.endsWith('.flextv.co.kr') || h === 'flextv.tv' || h.endsWith('.flextv.tv')) {
    return 'https://www.flextv.co.kr/';
  }
  if (h === 'popkontv.com' || h.endsWith('.popkontv.com') || h === 'popkon.com' || h.endsWith('.popkon.com')) {
    return 'https://www.popkontv.com/';
  }
  if (h === 'rplay.live' || h.endsWith('.rplay.live')) {
    return 'https://rplay.live/';
  }
  const dynRef = getDynamicCdnReferer(h);
  if (dynRef) return dynRef;
  return 'https://www.tiktok.com/';
}

module.exports = {
  UPSTREAM_TIMEOUT_MS,
  MAX_MANIFEST_BYTES,
  SAFE_RESPONSE_HEADERS,
  BLOCKED_CONTENT_TYPES,
  requestViaAgent,
  wrapFetchResponse,
  safeFetch,
  resolveSafeRedirectUrl,
  startSafeLocalHlsProxy,
  startSafeLocalForwardProxy,
  checkProxyRate,
  resolveRefererForHost,
};
