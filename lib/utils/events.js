// lib/utils/events.js — JSONL chat event sidecar reader (with bounded LRU cache) and VTT/SRT subtitle builder.

const fs = require('fs');
const { getNativeBinding } = require('../native');

const MAX_EVENTS_FILE_BYTES = Number(process.env.MAX_EVENTS_FILE_BYTES) || 50 * 1024 * 1024; // 50 MB safety cap
const EVENTS_CACHE_MAX = 4;
const EVENTS_CACHE_TTL_MS = 60_000;
const eventsCache = new Map(); // path -> { size, mtimeMs, cachedAt, sorted, unsorted }

function getCachedEvents(eventsFile, st, sort) {
  const entry = eventsCache.get(eventsFile);
  if (!entry) return null;
  if (entry.size !== st.size || entry.mtimeMs !== st.mtimeMs || Date.now() - entry.cachedAt > EVENTS_CACHE_TTL_MS) {
    eventsCache.delete(eventsFile);
    return null;
  }
  if (sort && entry.sorted) return entry.sorted;
  if (!sort && entry.unsorted) return entry.unsorted;
  return null;
}

function cloneEvents(arr) {
  return arr.map((e) => ({ ...e }));
}

/**
 * Shared reader for `.events.jsonl` sidecars with a size cap to prevent OOM DoS
 * and a short-lived LRU cache so concurrent Replay panels don't re-parse the same file 4x.
 */
function readEvents(eventsFile, { sort = true, maxBytes = MAX_EVENTS_FILE_BYTES } = {}) {
  let st;
  try {
    st = fs.statSync(eventsFile);
  } catch (e) {
    if (e?.code === 'ENOENT') return [];
    throw e;
  }
  if (st.size > maxBytes) {
    throw new Error(`events file exceeds safety limit (${maxBytes} bytes)`);
  }

  const cached = getCachedEvents(eventsFile, st, sort);
  if (cached) return cloneEvents(cached);

  const out = [];
  const raw = fs.readFileSync(eventsFile, 'utf8');
  for (const line of raw.split('\n')) {
    if (!line.trim()) continue;
    try {
      const parsed = JSON.parse(line);
      if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
        out.push(parsed);
      }
    } catch {}
  }

  const entry = eventsCache.get(eventsFile);
  const record = (entry && entry.size === st.size && entry.mtimeMs === st.mtimeMs)
    ? entry
    : { size: st.size, mtimeMs: st.mtimeMs, cachedAt: Date.now(), sorted: null, unsorted: null };
  record.cachedAt = Date.now();
  if (sort) {
    out.sort((a, b) => (a.ts || 0) - (b.ts || 0));
    record.sorted = out;
  } else {
    record.unsorted = out;
  }
  if (!eventsCache.has(eventsFile) && eventsCache.size >= EVENTS_CACHE_MAX) {
    const oldestKey = eventsCache.keys().next().value;
    eventsCache.delete(oldestKey);
  }
  eventsCache.set(eventsFile, record);
  return cloneEvents(out);
}

function formatSubtitleTs(totalSec, sep = '.') {
  const safe = Math.max(0, Number.isFinite(totalSec) ? totalSec : 0);
  const totalMs = Math.round(safe * 1000);
  const ms = totalMs % 1000;
  const totalWhole = Math.floor(totalMs / 1000);
  const s = totalWhole % 60;
  const m = Math.floor(totalWhole / 60) % 60;
  const h = Math.floor(totalWhole / 3600);
  return `${String(h).padStart(2, '0')}:${String(m).padStart(2, '0')}:${String(s).padStart(2, '0')}${sep}${String(ms).padStart(3, '0')}`;
}

function buildSubtitlesFromEvents(events, startMs = null, format = 'vtt') {
  if (!Array.isArray(events) || events.length === 0) return { content: '', count: 0 };
  const allCaptions = events.filter((ev) => ev && ev.type === 'caption' && typeof ev.text === 'string' && ev.text.trim() && Number.isFinite(Number(ev.ts)));
  if (allCaptions.length === 0) return { content: '', count: 0 };

  const hasDefinite = allCaptions.some((ev) => ev.definite === true);
  const source = hasDefinite ? allCaptions.filter((ev) => ev.definite === true) : allCaptions;

  let baseStartMs = Number(startMs);
  if (!Number.isFinite(baseStartMs) || baseStartMs <= 0) {
    let minTs = Infinity;
    for (const e of events) {
      const t = Number(e?.ts);
      if (Number.isFinite(t) && t > 0 && t < minTs) minTs = t;
    }
    baseStartMs = minTs;
  }
  if (!Number.isFinite(baseStartMs)) return { content: '', count: 0 };

  const cues = [];
  let prevText = '';
  let prevStartSec = -999;
  for (const ev of source) {
    const clean = ev.text.replace(/[\r\n\x00-\x1f\x7f]+/g, ' ').replace(/-->/g, '->').trim().slice(0, 240);
    if (!clean) continue;
    const startSec = Math.max(0, (Number(ev.ts) - baseStartMs) / 1000);
    const norm = clean.toLowerCase();
    if (norm === prevText && startSec - prevStartSec < 1.5) continue;
    prevText = norm;
    prevStartSec = startSec;
    const rawDur = Number(ev.durationMs);
    const durSec = Math.min(8, Math.max(1.5, (Number.isFinite(rawDur) && rawDur > 0 ? rawDur : 3000) / 1000));
    cues.push({ startSec, endSec: startSec + durSec, text: clean });
  }
  if (cues.length === 0) return { content: '', count: 0 };

  for (let i = 0; i < cues.length - 1; i++) {
    const nextStart = cues[i + 1].startSec;
    if (cues[i].endSec > nextStart) {
      cues[i].endSec = Math.max(cues[i].startSec + 0.4, nextStart - 0.05);
    }
  }

  const fmtLower = String(format).toLowerCase();
  if (fmtLower === 'ass') {
    const fmtAssTs = (totalSec) => {
      const safe = Math.max(0, Number.isFinite(totalSec) ? totalSec : 0);
      const totalCs = Math.round(safe * 100);
      const cs = totalCs % 100;
      const totalWhole = Math.floor(totalCs / 100);
      const s = totalWhole % 60;
      const m = Math.floor(totalWhole / 60) % 60;
      const h = Math.floor(totalWhole / 3600);
      return `${h}:${String(m).padStart(2, '0')}:${String(s).padStart(2, '0')}.${String(cs).padStart(2, '0')}`;
    };
    const escAss = (txt) => String(txt)
      .replace(/\\/g, '\\\\')
      .replace(/\{/g, '\\{')
      .replace(/\}/g, '\\}')
      .replace(/[\r\n]/g, ' ');
    const assLines = [
      '[Script Info]',
      'ScriptType: v4.00+',
      'PlayResX: 1280',
      'PlayResY: 720',
      'WrapStyle: 0',
      '',
      '[V4+ Styles]',
      'Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding',
      'Style: Default,Arial,36,&H00FFFFFF,&H000000FF,&H00000000,&H64000000,0,0,0,0,100,100,0,0,1,2,1,2,20,20,24,1',
      '',
      '[Events]',
      'Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text',
    ];
    for (const c of cues) {
      assLines.push(`Dialogue: 0,${fmtAssTs(c.startSec)},${fmtAssTs(c.endSec)},Default,,0,0,0,,${escAss(c.text)}`);
    }
    assLines.push('');
    return { content: assLines.join('\n'), count: cues.length };
  }

  const isSrt = fmtLower === 'srt';
  const sep = isSrt ? ',' : '.';
  const lines = isSrt ? [] : ['WEBVTT', ''];
  cues.forEach((c, idx) => {
    if (isSrt) lines.push(String(idx + 1));
    lines.push(`${formatSubtitleTs(c.startSec, sep)} --> ${formatSubtitleTs(c.endSec, sep)}`);
    lines.push(c.text);
    lines.push('');
  });
  return { content: lines.join('\n'), count: cues.length };
}

function readEventsSliceJs(eventsFile, opts = {}) {
  const sort = Boolean(opts.sort);
  const maxBytes = Number.isFinite(Number(opts.maxBytes)) && Number(opts.maxBytes) > 0
    ? Number(opts.maxBytes)
    : MAX_EVENTS_FILE_BYTES;
  const rawEvents = readEvents(eventsFile, { sort, maxBytes });
  const hasCaptions = rawEvents.some(
    (ev) => ev && ev.type === 'caption' && typeof ev.text === 'string' && ev.text.trim().length > 0,
  );
  const typeFilter = typeof opts.typeFilter === 'string' && opts.typeFilter.trim()
    ? opts.typeFilter.trim()
    : null;
  const filtered = typeFilter
    ? rawEvents.filter((ev) => ev && ev.type === typeFilter)
    : rawEvents;
  const totalCount = filtered.length;
  const offset = Number.isFinite(Number(opts.offset)) && Number(opts.offset) > 0
    ? Math.floor(Number(opts.offset))
    : 0;
  const limit = Number.isFinite(Number(opts.limit)) && Number(opts.limit) > 0
    ? Math.floor(Number(opts.limit))
    : null;
  const tail = Boolean(opts.tail);

  let sliced;
  if (tail && limit) {
    sliced = filtered.slice(Math.max(0, totalCount - limit));
  } else if (limit) {
    sliced = filtered.slice(offset, offset + limit);
  } else if (offset > 0) {
    sliced = filtered.slice(offset);
  } else {
    sliced = filtered;
  }

  const startMs = Number.isFinite(Number(opts.startMs)) && Number(opts.startMs) > 0
    ? Number(opts.startMs)
    : null;
  const events = startMs
    ? sliced.map((ev) => (ev && ev.ts ? { ...ev, t: (ev.ts - startMs) / 1000 } : ev))
    : sliced;

  return { events, totalCount, hasCaptions };
}

async function readEventsSliceAsync(eventsFile, opts = {}) {
  const native = getNativeBinding();
  if (native?.readEventsSliceNative) {
    return native.readEventsSliceNative(eventsFile, {
      offset: Number.isFinite(Number(opts.offset)) && Number(opts.offset) > 0 ? Math.floor(Number(opts.offset)) : 0,
      limit: Number.isFinite(Number(opts.limit)) && Number(opts.limit) > 0 ? Math.floor(Number(opts.limit)) : undefined,
      typeFilter: typeof opts.typeFilter === 'string' && opts.typeFilter.trim() ? opts.typeFilter.trim() : undefined,
      tail: Boolean(opts.tail),
      startMs: Number.isFinite(Number(opts.startMs)) && Number(opts.startMs) > 0 ? Number(opts.startMs) : undefined,
      sort: Boolean(opts.sort),
      maxBytes: Number.isFinite(Number(opts.maxBytes)) && Number(opts.maxBytes) > 0
        ? Number(opts.maxBytes)
        : MAX_EVENTS_FILE_BYTES,
    });
  }
  return readEventsSliceJs(eventsFile, opts);
}

async function buildSubtitlesFromFileAsync(eventsFile, opts = {}) {
  const native = getNativeBinding();
  const maxBytes = Number.isFinite(Number(opts.maxBytes)) && Number(opts.maxBytes) > 0
    ? Number(opts.maxBytes)
    : MAX_EVENTS_FILE_BYTES;
  const startMs = Number.isFinite(Number(opts.startMs)) && Number(opts.startMs) > 0
    ? Number(opts.startMs)
    : null;
  const format = typeof opts.format === 'string' && opts.format ? opts.format.toLowerCase() : 'vtt';
  if (native?.buildSubtitlesNative) {
    return native.buildSubtitlesNative(eventsFile, {
      startMs: startMs ?? undefined,
      format,
      maxBytes,
    });
  }
  const rawEvents = readEvents(eventsFile, { sort: true, maxBytes });
  return buildSubtitlesFromEvents(rawEvents, startMs, format);
}

module.exports = {
  MAX_EVENTS_FILE_BYTES,
  readEvents,
  readEventsSliceAsync,
  buildSubtitlesFromEvents,
  buildSubtitlesFromFileAsync,
};
