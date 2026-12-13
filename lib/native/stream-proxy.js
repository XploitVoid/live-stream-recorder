// lib/native/stream-proxy.js — Lifecycle manager and loopback client for native/tlr-stream-proxy Rust sidecar.

const crypto = require('crypto');
const fs = require('fs');
const http = require('http');
const { spawn } = require('child_process');
const { getStreamProxyBinaryPath } = require('./targets');
const { MAX_HTTP_HEADER_SIZE } = require('../utils/paths');

const STARTUP_TIMEOUT_MS = 5_000;
const COOLDOWN_AFTER_FAILURE_MS = 10_000;

let procState = null; // { proc, port, token, dead, healthCapabilities }
let startPromise = null;
let cooldownUntil = 0;

function makeUnavailableError(msg) {
  const err = new Error(msg);
  err.code = 'SIDECAR_UNAVAILABLE';
  return err;
}

function isStreamProxyAvailable() {
  if (process.env.TLR_DISABLE_NATIVE === '1' || process.env.TLR_DISABLE_STREAM_PROXY === '1') {
    return false;
  }
  try {
    return fs.existsSync(getStreamProxyBinaryPath());
  } catch {
    return false;
  }
}

function shutdownStreamProxy() {
  const cur = procState;
  procState = null;
  if (!cur || !cur.proc) return;
  cur.dead = true;
  const child = cur.proc;
  if (child.exitCode !== null || child.killed) return;
  try { child.kill('SIGTERM'); } catch {}
  const killTimer = setTimeout(() => {
    try {
      if (!child.killed && child.exitCode === null) child.kill('SIGKILL');
    } catch {}
  }, 1_500);
  killTimer.unref?.();
}

process.once('exit', () => {
  try { shutdownStreamProxy(); } catch {}
});

function ensureStreamProxy() {
  if (!isStreamProxyAvailable()) return Promise.resolve(null);
  if (procState && !procState.dead && procState.port > 0) {
    return Promise.resolve({ port: procState.port, token: procState.token });
  }
  if (procState && procState.dead) {
    shutdownStreamProxy();
  }
  if (Date.now() < cooldownUntil) return Promise.resolve(null);
  if (startPromise) return startPromise;

  const binPath = getStreamProxyBinaryPath();
  const token = crypto.randomBytes(32).toString('hex');

  startPromise = new Promise((resolve) => {
    let settled = false;
    let stderrTail = '';
    let stdoutBuf = '';
    let child = null;

    const fail = () => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      cooldownUntil = Date.now() + COOLDOWN_AFTER_FAILURE_MS;
      if (child) {
        child.stdout?.unref?.();
        child.stderr?.unref?.();
        try { child.kill('SIGKILL'); } catch {}
      }
      procState = null;
      resolve(null);
    };

    try {
      child = spawn(binPath, [], {
        shell: false,
        stdio: ['ignore', 'pipe', 'pipe'],
        windowsHide: true,
        env: {
          ...process.env,
          TLR_PROXY_TOKEN: token,
          TLR_PROXY_BIND: '127.0.0.1:0',
        },
      });
    } catch {
      fail();
      return;
    }

    const stateObj = { proc: child, port: 0, token, dead: false, healthCapabilities: null };
    procState = stateObj;
    child.unref();

    const timer = setTimeout(fail, STARTUP_TIMEOUT_MS);
    timer.unref?.();

    child.stdout.on('data', (chunk) => {
      if (settled) return;
      stdoutBuf += chunk.toString('utf8');
      const nl = stdoutBuf.indexOf('\n');
      if (nl === -1) return;
      const line = stdoutBuf.slice(0, nl).trim();
      try {
        const parsed = JSON.parse(line);
        if (parsed?.ready && Number.isInteger(parsed.port) && parsed.port > 0) {
          settled = true;
          clearTimeout(timer);
          stateObj.port = parsed.port;
          child.stdout.resume();
          child.stderr.resume();
          child.stdout.unref?.();
          child.stderr.unref?.();
          resolve({ port: parsed.port, token });
          return;
        }
      } catch {}
      fail();
    });

    child.stderr.on('data', (chunk) => {
      if (stderrTail.length < 2048) stderrTail += chunk.toString('utf8');
    });

    child.on('error', () => {
      stateObj.dead = true;
      if (procState === stateObj) procState = null;
      fail();
    });

    child.on('exit', (code) => {
      stateObj.dead = true;
      if (procState === stateObj) procState = null;
      if (!settled) {
        if (stderrTail.trim()) {
          console.warn('[tlr-stream-proxy] startup exited:', code, stderrTail.trim().slice(0, 300));
        }
        fail();
      }
    });
  }).finally(() => {
    startPromise = null;
  });

  return startPromise;
}

function wrapHeaders(nodeHeaders) {
  return {
    get: (name) => {
      const v = nodeHeaders[String(name).toLowerCase()];
      return Array.isArray(v) ? v.join(', ') : (v ?? null);
    },
    forEach: (cb) => {
      for (const [k, v] of Object.entries(nodeHeaders)) {
        if (v !== undefined) cb(Array.isArray(v) ? v.join(', ') : String(v), k);
      }
    },
  };
}

function makeAbortError(msg = 'aborted') {
  const err = new Error(msg);
  err.name = 'AbortError';
  err.code = 'ABORT_ERR';
  return err;
}

function readStreamWithLimit(stream, maxBytes, timeoutMs, { signal = null } = {}) {
  return new Promise((resolve, reject) => {
    if (signal?.aborted) {
      try { stream.destroy(); } catch {}
      reject(makeAbortError('aborted'));
      return;
    }
    const chunks = [];
    let total = 0;
    let settled = false;
    let abortCleanup = null;
    const finish = (err, buf) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      if (abortCleanup) { abortCleanup(); abortCleanup = null; }
      if (err) reject(err);
      else resolve(buf);
    };
    const timer = setTimeout(() => {
      try { stream.destroy(); } catch {}
      finish(new Error('sidecar read timeout'));
    }, timeoutMs);
    timer.unref?.();
    if (signal) {
      const onAbort = () => {
        try { stream.destroy(); } catch {}
        finish(makeAbortError('aborted'));
      };
      signal.addEventListener('abort', onAbort, { once: true });
      abortCleanup = () => signal.removeEventListener('abort', onAbort);
    }
    stream.on('data', (c) => {
      total += c.length;
      if (total > maxBytes) {
        try { stream.destroy(); } catch {}
        finish(new Error('response exceeded maxBytes'));
        return;
      }
      chunks.push(c);
    });
    stream.on('end', () => finish(null, Buffer.concat(chunks)));
    stream.on('close', () => {
      if (!settled) finish(new Error('sidecar stream closed early'));
    });
    stream.on('error', (err) => finish(err));
  });
}

function sidecarJsonRequest(info, method, pathStr, bodyObj, timeoutMs, { signal = null } = {}) {
  return new Promise((resolve, reject) => {
    if (signal?.aborted) {
      reject(makeAbortError('aborted'));
      return;
    }
    const bodyBuf = bodyObj !== undefined ? Buffer.from(JSON.stringify(bodyObj)) : null;
    let settled = false;
    let wallTimer = null;
    let abortCleanup = null;
    const clearTimers = () => {
      if (wallTimer) { clearTimeout(wallTimer); wallTimer = null; }
      if (abortCleanup) { abortCleanup(); abortCleanup = null; }
    };
    const finish = (err, val) => {
      if (settled) return;
      settled = true;
      clearTimers();
      if (err) reject(err);
      else resolve(val);
    };

    const req = http.request(
      {
        hostname: '127.0.0.1',
        port: info.port,
        path: pathStr,
        method,
        maxHeaderSize: MAX_HTTP_HEADER_SIZE,
        headers: {
          'x-tlr-proxy-token': info.token,
          ...(bodyBuf ? { 'content-type': 'application/json', 'content-length': bodyBuf.length } : {}),
        },
      },
      (res) => {
        if (settled || signal?.aborted) {
          try { res.destroy(); } catch {}
          finish(makeAbortError('aborted'));
          return;
        }
        finish(null, res);
      },
    );

    wallTimer = setTimeout(() => {
      const err = new Error('sidecar request timeout');
      try { req.destroy(err); } catch {}
      finish(err);
    }, timeoutMs);
    wallTimer.unref?.();

    if (signal) {
      const onAbort = () => {
        const err = makeAbortError('aborted');
        try { req.destroy(err); } catch {}
        finish(err);
      };
      signal.addEventListener('abort', onAbort, { once: true });
      abortCleanup = () => signal.removeEventListener('abort', onAbort);
    }

    req.on('error', (err) => {
      if (settled || signal?.aborted || err?.code === 'ABORT_ERR') {
        finish(makeAbortError('aborted'));
        return;
      }
      // Connection refused / reset means sidecar died or unavailable -> trigger fallback.
      if (err && (err.code === 'ECONNREFUSED' || err.code === 'ECONNRESET' || err.code === 'EPIPE')) {
        if (procState && procState.port === info.port) procState.dead = true;
        err.code = 'SIDECAR_UNAVAILABLE';
      }
      finish(err);
    });

    if (bodyBuf) req.write(bodyBuf);
    req.end();
  });
}

async function fetchViaSidecar({ url, headers = {}, proxyUrl = null, dynamicHosts = [], timeoutMs = 18_000 }) {
  const info = await ensureStreamProxy();
  if (!info) throw makeUnavailableError('stream-proxy sidecar unavailable');

  const res = await sidecarJsonRequest(
    info,
    'POST',
    '/proxy/fetch',
    { url, headers, proxyUrl: proxyUrl || null, dynamicHosts },
    timeoutMs,
  );

  const finalUrl = res.headers['x-final-url'];
  if (!finalUrl) {
    const errBuf = await readStreamWithLimit(res, 16_384, 5_000).catch(() => Buffer.alloc(0));
    const msg = errBuf.toString('utf8').trim() || `upstream error (${res.statusCode})`;
    throw new Error(msg);
  }

  let discoveredUrls = [];
  const rawDiscovered = res.headers['x-tlr-discovered-urls'];
  if (typeof rawDiscovered === 'string' && rawDiscovered.startsWith('[')) {
    try {
      const parsed = JSON.parse(rawDiscovered);
      if (Array.isArray(parsed)) discoveredUrls = parsed.filter((u) => typeof u === 'string');
    } catch {}
  }

  return {
    status: res.statusCode || 502,
    finalUrl: Array.isArray(finalUrl) ? finalUrl[0] : finalUrl,
    headers: wrapHeaders(res.headers),
    isRewrittenM3u8: res.headers['x-tlr-m3u8-rewritten'] === '1',
    discoveredUrls,
    getNodeStream: () => res,
    cancelBody: () => { try { res.destroy(); } catch {} },
    readBuffer: (maxBytes, bufTimeoutMs = 15_000) => readStreamWithLimit(res, maxBytes, bufTimeoutMs),
  };
}

async function probeYouTubeViaSidecar({ url, userAgent, proxyUrl = null, timeoutMs = 13_000 }) {
  const info = await ensureStreamProxy();
  if (!info) throw makeUnavailableError('stream-proxy sidecar unavailable');

  const res = await sidecarJsonRequest(
    info,
    'POST',
    '/pump/probe',
    { url, userAgent, proxyUrl: proxyUrl || null },
    timeoutMs,
  );
  const buf = await readStreamWithLimit(res, 65_536, timeoutMs);
  if ((res.statusCode || 500) >= 400) {
    throw new Error(buf.toString('utf8') || `probe failed (${res.statusCode})`);
  }
  const data = JSON.parse(buf.toString('utf8'));
  const status = Number(data?.status) || 0;
  const headSeq = Number(data?.headSeq) || 0;
  if (headSeq > 0 && status !== 401 && status !== 403 && status !== 410) {
    return headSeq;
  }
  const err = new Error(`YouTube 4K head probe returned HTTP ${status} (seq=${headSeq})`);
  err.status = status;
  err.headSeq = headSeq;
  throw err;
}

async function fetchYouTubeSegmentViaSidecar({
  url,
  userAgent,
  proxyUrl = null,
  isWebm = false,
  isFirst = false,
  maxBytes = 32 * 1024 * 1024,
  timeoutMs = 25_000,
}) {
  const info = await ensureStreamProxy();
  if (!info) throw makeUnavailableError('stream-proxy sidecar unavailable');

  const res = await sidecarJsonRequest(
    info,
    'POST',
    '/pump/segment',
    { url, userAgent, proxyUrl: proxyUrl || null, isWebm: Boolean(isWebm), isFirst: Boolean(isFirst) },
    timeoutMs,
  );
  const buf = await readStreamWithLimit(res, maxBytes, timeoutMs);
  if ((res.statusCode || 500) >= 400) {
    throw new Error(buf.toString('utf8') || `segment failed (${res.statusCode})`);
  }
  return {
    status: Number(res.headers['x-upstream-status']) || 502,
    headSeq: Number(res.headers['x-head-seqnum']) || 0,
    buf,
  };
}

async function sliceFrameViaSidecar(buf, { isWebm = false, isFirst = false, timeoutMs = 10_000 } = {}) {
  const info = await ensureStreamProxy();
  if (!info) throw makeUnavailableError('stream-proxy sidecar unavailable');

  return new Promise((resolve, reject) => {
    const req = http.request(
      {
        hostname: '127.0.0.1',
        port: info.port,
        path: `/pump/slice?format=${isWebm ? 'webm' : 'mp4'}&first=${isFirst ? '1' : '0'}`,
        method: 'POST',
        maxHeaderSize: MAX_HTTP_HEADER_SIZE,
        headers: {
          'x-tlr-proxy-token': info.token,
          'content-type': 'application/octet-stream',
          'content-length': buf.length,
        },
      },
      async (res) => {
        try {
          const out = await readStreamWithLimit(res, 32 * 1024 * 1024 + 1024, timeoutMs);
          if ((res.statusCode || 500) >= 400) {
            reject(new Error(out.toString('utf8') || `slice failed (${res.statusCode})`));
          } else {
            resolve(out);
          }
        } catch (err) {
          reject(err);
        }
      },
    );
    req.setTimeout(timeoutMs, () => req.destroy(new Error('slice timeout')));
    req.on('error', reject);
    req.write(buf);
    req.end();
  });
}

async function rewriteM3u8ViaSidecar({ text, effectiveUrl, dynamicHosts = [], timeoutMs = 10_000 }) {
  const info = await ensureStreamProxy();
  if (!info) throw makeUnavailableError('stream-proxy sidecar unavailable');

  const res = await sidecarJsonRequest(
    info,
    'POST',
    '/m3u8/rewrite',
    { text, effectiveUrl, dynamicHosts },
    timeoutMs,
  );
  const out = await readStreamWithLimit(res, 4 * 1024 * 1024, timeoutMs);
  if ((res.statusCode || 500) >= 400) {
    throw new Error(out.toString('utf8') || `rewrite failed (${res.statusCode})`);
  }
  return JSON.parse(out.toString('utf8'));
}

async function createPumpSessionViaSidecar({
  videoUrl = null,
  audioUrl = null,
  videoIsWebm = true,
  audioIsWebm = false,
  startSeq = 0,
  userAgent,
  proxyUrl = null,
  timeoutMs = 10_000,
}) {
  const info = await ensureStreamProxy();
  if (!info) throw makeUnavailableError('stream-proxy sidecar unavailable');

  const res = await sidecarJsonRequest(
    info,
    'POST',
    '/pump/session',
    {
      videoUrl: videoUrl || null,
      audioUrl: audioUrl || null,
      videoIsWebm: Boolean(videoIsWebm),
      audioIsWebm: Boolean(audioIsWebm),
      startSeq: Number.isFinite(Number(startSeq)) ? Math.max(0, Math.floor(Number(startSeq))) : 0,
      userAgent: String(userAgent || ''),
      proxyUrl: proxyUrl || null,
    },
    timeoutMs,
  );
  const out = await readStreamWithLimit(res, 65_536, timeoutMs);
  if ((res.statusCode || 500) >= 400) {
    throw new Error(out.toString('utf8') || `create pump session failed (${res.statusCode})`);
  }
  const parsed = JSON.parse(out.toString('utf8'));
  const baseUrl = `http://127.0.0.1:${info.port}`;
  return {
    id: parsed.id,
    port: info.port,
    videoUrl: parsed.videoPath ? `${baseUrl}${parsed.videoPath}` : null,
    audioUrl: parsed.audioPath ? `${baseUrl}${parsed.audioPath}` : null,
  };
}

async function refreshPumpSessionViaSidecar(sessionId, {
  videoUrl = null,
  audioUrl = null,
  userAgent = null,
  timeoutMs = 10_000,
} = {}) {
  const info = await ensureStreamProxy();
  if (!info) throw makeUnavailableError('stream-proxy sidecar unavailable');

  const res = await sidecarJsonRequest(
    info,
    'POST',
    `/pump/session/${encodeURIComponent(sessionId)}/refresh`,
    {
      videoUrl: videoUrl || null,
      audioUrl: audioUrl || null,
      userAgent: userAgent || null,
    },
    timeoutMs,
  );
  const out = await readStreamWithLimit(res, 65_536, timeoutMs);
  if ((res.statusCode || 500) >= 400) {
    throw new Error(out.toString('utf8') || `refresh pump session failed (${res.statusCode})`);
  }
  return JSON.parse(out.toString('utf8'));
}

async function waitPumpRefreshViaSidecar(sessionId, { timeoutMs = 20_000, signal = null } = {}) {
  const info = await ensureStreamProxy();
  if (!info) throw makeUnavailableError('stream-proxy sidecar unavailable');
  if (signal?.aborted) return { needsRefresh: false, closed: true };

  try {
    const res = await sidecarJsonRequest(
      info,
      'GET',
      `/pump/session/${encodeURIComponent(sessionId)}/wait-refresh`,
      undefined,
      timeoutMs,
      { signal },
    );
    if (signal?.aborted) {
      try { res.destroy(); } catch {}
      return { needsRefresh: false, closed: true };
    }
    const out = await readStreamWithLimit(res, 16_384, timeoutMs, { signal });
    if ((res.statusCode || 500) >= 400) {
      return { needsRefresh: false, closed: res.statusCode === 404 };
    }
    return JSON.parse(out.toString('utf8'));
  } catch (err) {
    if (signal?.aborted || err?.code === 'ABORT_ERR') {
      return { needsRefresh: false, closed: true };
    }
    throw err;
  }
}

async function deletePumpSessionViaSidecar(sessionId, { timeoutMs = 5_000 } = {}) {
  if (!sessionId) return { ok: true };
  const info = await ensureStreamProxy();
  if (!info) return { ok: false };
  try {
    const res = await sidecarJsonRequest(
      info,
      'DELETE',
      `/pump/session/${encodeURIComponent(sessionId)}`,
      undefined,
      timeoutMs,
    );
    await readStreamWithLimit(res, 16_384, timeoutMs).catch(() => {});
    return { ok: true };
  } catch {
    return { ok: false };
  }
}

async function getStreamProxyHealth({ timeoutMs = 3_000, force = false } = {}) {
  const info = await ensureStreamProxy();
  if (!info) return null;
  if (!force && procState && !procState.dead && procState.healthCapabilities) {
    return procState.healthCapabilities;
  }
  try {
    const res = await sidecarJsonRequest(info, 'GET', '/health', undefined, timeoutMs);
    const buf = await readStreamWithLimit(res, 16_384, timeoutMs);
    if (res.statusCode !== 200) return null;
    const parsed = JSON.parse(buf.toString('utf8'));
    if (procState && !procState.dead) {
      procState.healthCapabilities = parsed;
    }
    return parsed;
  } catch {
    return null;
  }
}

async function stealthFetchViaSidecar({
  url,
  method = 'GET',
  headers = {},
  body = null,
  profile = 'chrome_131',
  proxyUrl = null,
  timeoutMs = 15_000,
  maxBytes = 8 * 1024 * 1024,
  requireProxy = false,
} = {}) {
  const info = await ensureStreamProxy();
  if (!info) throw makeUnavailableError('stream-proxy sidecar unavailable');

  let bodyBase64 = null;
  if (Buffer.isBuffer(body)) {
    bodyBase64 = body.toString('base64');
  } else if (typeof body === 'string' && body.length > 0) {
    bodyBase64 = Buffer.from(body, 'utf8').toString('base64');
  }

  const reqTimeoutMs = Math.max(timeoutMs + 2_000, 3_000);
  const res = await sidecarJsonRequest(
    info,
    'POST',
    '/api/stealth-fetch',
    {
      url,
      method,
      headers,
      bodyBase64,
      profile,
      proxyUrl: proxyUrl || null,
      timeoutMs,
      maxBytes,
      requireProxy: Boolean(requireProxy),
    },
    reqTimeoutMs,
  );

  const envelopeLimit = Math.ceil(maxBytes * 1.45) + 65_536;
  const buf = await readStreamWithLimit(res, envelopeLimit, reqTimeoutMs);
  if (res.statusCode === 403) {
    const err = new Error(buf.toString('utf8').trim() || 'stealth proxy kill-switch: upstream proxy is required');
    err.code = 'STEALTH_PROXY_REQUIRED';
    err.statusCode = 403;
    throw err;
  }
  if (res.statusCode !== 200) {
    const err = new Error(buf.toString('utf8').trim() || `sidecar stealth-fetch error (${res.statusCode})`);
    err.statusCode = res.statusCode;
    throw err;
  }

  const parsed = JSON.parse(buf.toString('utf8'));
  const status = Number(parsed?.status || 0);
  const bodyBuffer = parsed?.bodyBase64 ? Buffer.from(parsed.bodyBase64, 'base64') : Buffer.alloc(0);
  return {
    status,
    ok: status >= 200 && status < 300,
    headers: parsed?.headers || {},
    bodyBuffer,
    text: bodyBuffer.toString('utf8'),
    impersonated: Boolean(parsed?.impersonated),
    profile: parsed?.profile || profile,
  };
}

async function startIngestSessionViaSidecar(
  {
    url,
    mode = 'auto',
    headers = {},
    proxyUrl = null,
    proxyUrls = [],
    dynamicHosts = [],
    bufferBytes,
    segmentConcurrency,
    skipAds,
  } = {},
  { timeoutMs = 10_000 } = {},
) {
  const info = await ensureStreamProxy();
  if (!info) throw makeUnavailableError('stream-proxy sidecar unavailable');

  const res = await sidecarJsonRequest(
    info,
    'POST',
    '/ingest/start',
    {
      url,
      mode,
      headers,
      proxyUrl: proxyUrl || null,
      proxyUrls: Array.isArray(proxyUrls) ? proxyUrls : [],
      dynamicHosts: Array.isArray(dynamicHosts) ? dynamicHosts : [],
      ...(Number.isFinite(Number(bufferBytes)) ? { bufferBytes: Number(bufferBytes) } : {}),
      ...(Number.isFinite(Number(segmentConcurrency)) ? { segmentConcurrency: Number(segmentConcurrency) } : {}),
      ...(typeof skipAds === 'boolean' ? { skipAds } : {}),
    },
    timeoutMs,
  );
  const buf = await readStreamWithLimit(res, 65_536, timeoutMs);
  if (res.statusCode === 422) {
    let parsed = {};
    try { parsed = JSON.parse(buf.toString('utf8')); } catch {}
    return { fallback: true, reason: parsed?.reason || 'unsupported stream format' };
  }
  if (res.statusCode !== 200) {
    const err = new Error(buf.toString('utf8').trim() || `ingest start error (${res.statusCode})`);
    err.statusCode = res.statusCode;
    throw err;
  }
  return JSON.parse(buf.toString('utf8'));
}

async function refreshIngestSessionViaSidecar(
  sessionId,
  { url, headers, proxyUrl, proxyUrls, dynamicHosts } = {},
  { timeoutMs = 5_000 } = {},
) {
  const info = await ensureStreamProxy();
  if (!info) throw makeUnavailableError('stream-proxy sidecar unavailable');
  const body = {};
  if (url !== undefined) body.url = url;
  if (headers !== undefined) body.headers = headers;
  if (proxyUrl !== undefined) body.proxyUrl = proxyUrl;
  if (proxyUrls !== undefined) body.proxyUrls = proxyUrls;
  if (dynamicHosts !== undefined) body.dynamicHosts = dynamicHosts;

  const res = await sidecarJsonRequest(
    info,
    'POST',
    `/ingest/${encodeURIComponent(sessionId)}/refresh`,
    body,
    timeoutMs,
  );
  const buf = await readStreamWithLimit(res, 16_384, timeoutMs);
  if (res.statusCode !== 200) {
    const err = new Error(buf.toString('utf8').trim() || `ingest refresh error (${res.statusCode})`);
    err.statusCode = res.statusCode;
    throw err;
  }
  return JSON.parse(buf.toString('utf8'));
}

async function getIngestStatsViaSidecar(sessionId, { timeoutMs = 5_000 } = {}) {
  const info = await ensureStreamProxy();
  if (!info) throw makeUnavailableError('stream-proxy sidecar unavailable');
  const res = await sidecarJsonRequest(
    info,
    'GET',
    `/ingest/${encodeURIComponent(sessionId)}/stats`,
    undefined,
    timeoutMs,
  );
  const buf = await readStreamWithLimit(res, 32_768, timeoutMs);
  if (res.statusCode !== 200) {
    const err = new Error(buf.toString('utf8').trim() || `ingest stats error (${res.statusCode})`);
    err.statusCode = res.statusCode;
    throw err;
  }
  return JSON.parse(buf.toString('utf8'));
}

async function stopIngestSessionViaSidecar(sessionId, { timeoutMs = 5_000 } = {}) {
  if (!sessionId || !isStreamProxyAvailable()) return;
  const info = procState && !procState.dead && procState.port > 0
    ? { port: procState.port, token: procState.token }
    : await ensureStreamProxy();
  if (!info) return;
  try {
    const res = await sidecarJsonRequest(
      info,
      'DELETE',
      `/ingest/${encodeURIComponent(sessionId)}`,
      undefined,
      timeoutMs,
    );
    await readStreamWithLimit(res, 16_384, timeoutMs).catch(() => {});
  } catch {
    // Best-effort cleanup
  }
}

module.exports = {
  isStreamProxyAvailable,
  ensureStreamProxy,
  getStreamProxyHealth,
  fetchViaSidecar,
  stealthFetchViaSidecar,
  probeYouTubeViaSidecar,
  fetchYouTubeSegmentViaSidecar,
  sliceFrameViaSidecar,
  rewriteM3u8ViaSidecar,
  createPumpSessionViaSidecar,
  refreshPumpSessionViaSidecar,
  waitPumpRefreshViaSidecar,
  deletePumpSessionViaSidecar,
  startIngestSessionViaSidecar,
  refreshIngestSessionViaSidecar,
  getIngestStatsViaSidecar,
  stopIngestSessionViaSidecar,
  shutdownStreamProxy,
  sidecarJsonRequest,
  readStreamWithLimit,
};
