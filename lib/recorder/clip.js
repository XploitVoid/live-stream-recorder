// lib/recorder/clip.js — Live clip cutting from active recording files.

const crypto = require('crypto');
const fs = require('fs');
const path = require('path');
const { spawn } = require('child_process');
const { resolveFfmpeg, isFfmpegAvailable } = require('../ffmpeg');
const { getNativeBinding } = require('../native');
const {
  getClipsDir,
  getDiskStatus,
  invalidateDirBytesCache,
} = require('../storage');
const { parseHmsToSec } = require('./parsers');

const MAX_CONCURRENT_LIVE_CLIPS = 3;
const liveClipProcs = new Set();
const inFlightClipNames = new Set();
let activeLiveClips = 0;

function shutdownLiveClipProcs() {
  for (const p of liveClipProcs) {
    try { p.kill('SIGKILL'); } catch {}
  }
  liveClipProcs.clear();
}

function runLiveClipFfmpeg(args, timeoutMs = 60_000, { cleanupPaths = [] } = {}) {
  return new Promise((resolve, reject) => {
    const proc = spawn(resolveFfmpeg(), args, { stdio: ['ignore', 'ignore', 'pipe'] });
    liveClipProcs.add(proc);
    let stderr = '';
    let settled = false;
    let timedOut = false;
    const unlinkCleanupPaths = () => {
      for (const p of cleanupPaths) {
        if (!p) continue;
        try { if (fs.existsSync(p)) fs.unlinkSync(p); } catch {}
      }
    };
    const finish = (err, code) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      liveClipProcs.delete(proc);
      if (err) reject(err);
      else resolve({ code, stderr });
    };
    const timer = setTimeout(() => {
      timedOut = true;
      try { proc.kill('SIGKILL'); } catch {}
      finish(new Error('live clip timed out'));
    }, timeoutMs);
    timer.unref?.();
    proc.stderr.on('data', (b) => { stderr = (stderr + b.toString()).slice(-2048); });
    proc.on('error', (err) => {
      unlinkCleanupPaths();
      finish(err);
    });
    proc.on('close', (code) => {
      if (timedOut || settled) {
        unlinkCleanupPaths();
      }
      finish(null, code);
    });
  });
}

function createLiveClipManager({ jobs, onClipSaved } = {}) {
  async function cutLiveClipFromFile(filePath, elapsedSec, seconds = 30, opts = {}) {
    if (!isFfmpegAvailable()) {
      const err = new Error('ffmpeg is not installed on the server');
      err.code = 'NO_FFMPEG';
      throw err;
    }
    if (getDiskStatus().lowSpace) {
      const err = new Error('low disk space');
      err.code = 'DISK_FULL';
      throw err;
    }
    let st = null;
    try { st = fs.statSync(filePath); } catch {}
    if (!st || !st.isFile() || st.size <= 0) {
      const err = new Error('recording file has no data yet');
      err.code = 'TOO_SHORT';
      throw err;
    }
    const safeElapsed = Math.floor(Number(elapsedSec) || 0);
    if (safeElapsed < 2) {
      const err = new Error('recording is too short to clip yet');
      err.code = 'TOO_SHORT';
      throw err;
    }

    const dur = Math.min(180, Math.max(5, Math.round(Number(seconds) || 30)));
    const startSec = Math.max(0, safeElapsed - dur);
    const actualDur = Math.max(1, safeElapsed - startSec);
    const recordingName = opts.relName || path.basename(filePath);
    const base = opts.artifactStem || path.basename(filePath).replace(/\.(?:mp4|ts)$/i, '');
    const isTsInput = /\.ts$/i.test(filePath);

    if (activeLiveClips >= MAX_CONCURRENT_LIVE_CLIPS) {
      const err = new Error('too many concurrent live clip operations');
      err.code = 'BUSY';
      throw err;
    }

    const clipsDir = getClipsDir();
    const isTaken = (name) => inFlightClipNames.has(name) || fs.existsSync(path.join(clipsDir, name));
    const makeOutName = (sSec, dSec) => {
      const mm = String(Math.floor(sSec / 60)).padStart(2, '0');
      const ss = String(sSec % 60).padStart(2, '0');
      let candidate = `${base}_clip_${mm}${ss}_${dSec}s_live.mp4`;
      let suffix = 2;
      while (isTaken(candidate) && suffix < 100) {
        candidate = `${base}_clip_${mm}${ss}_${dSec}s_live_${suffix}.mp4`;
        suffix++;
      }
      if (isTaken(candidate)) {
        candidate = `${base}_clip_${mm}${ss}_${dSec}s_live_${Date.now()}_${crypto.randomBytes(2).toString('hex')}.mp4`;
      }
      return candidate;
    };

    activeLiveClips++;
    const outName = makeOutName(startSec, actualDur);
    inFlightClipNames.add(outName);
    const outPath = path.join(clipsDir, outName);
    const tmpOut = path.join(clipsDir, `.tmp_live_${process.pid}_${Date.now()}_${crypto.randomBytes(4).toString('hex')}_${outName}`);
    let tmpSliceTs = null;

    try {
      let effectiveInput = filePath;
      let effectiveStartSec = startSec;
      let usedNativeSlice = false;

      if (isTsInput) {
        const native = getNativeBinding();
        if (native?.sliceTsClipNative) {
          tmpSliceTs = path.join(clipsDir, `.tmp_slice_${process.pid}_${Date.now()}_${crypto.randomBytes(3).toString('hex')}.ts`);
          try {
            const sliceRes = await native.sliceTsClipNative(filePath, tmpSliceTs, startSec, actualDur);
            if (sliceRes?.ok && fs.existsSync(tmpSliceTs) && fs.statSync(tmpSliceTs).size > 0) {
              effectiveInput = tmpSliceTs;
              effectiveStartSec = Math.max(0, startSec - (Number(sliceRes.actualStartSec) || 0));
              usedNativeSlice = true;
            } else {
              try { fs.unlinkSync(tmpSliceTs); } catch {}
              tmpSliceTs = null;
            }
          } catch {
            try { fs.unlinkSync(tmpSliceTs); } catch {}
            tmpSliceTs = null;
          }
        }
      }

      const buildArgs = (inputFile, sSec, dSec, seekAfterInput = false) => [
        '-hide_banner', '-loglevel', 'warning', '-y',
        ...(!seekAfterInput && sSec > 0 ? ['-ss', String(sSec)] : []),
        '-i', inputFile,
        ...(seekAfterInput && sSec > 0 ? ['-ss', String(sSec)] : []),
        '-t', String(dSec),
        '-c', 'copy',
        ...(isTsInput ? ['-bsf:a', 'aac_adtstoasc'] : []),
        '-avoid_negative_ts', 'make_zero',
        '-movflags', '+faststart',
        tmpOut,
      ];

      let res = await runLiveClipFfmpeg(buildArgs(effectiveInput, effectiveStartSec, actualDur, false), 60_000, { cleanupPaths: [tmpOut] });
      let tmpSize = 0;
      try { tmpSize = fs.statSync(tmpOut).size; } catch {}

      if ((res.code !== 0 || tmpSize <= 0) && usedNativeSlice) {
        // Fallback to original filePath if native TS slice failed to remux cleanly
        try { fs.unlinkSync(tmpOut); } catch {}
        res = await runLiveClipFfmpeg(buildArgs(filePath, startSec, actualDur, false), 60_000, { cleanupPaths: [tmpOut] });
        try { tmpSize = fs.statSync(tmpOut).size; } catch { tmpSize = 0; }
      }

      if ((res.code !== 0 || tmpSize <= 0) && startSec > 0) {
        try { fs.unlinkSync(tmpOut); } catch {}
        res = await runLiveClipFfmpeg(buildArgs(filePath, startSec, actualDur, true), 60_000, { cleanupPaths: [tmpOut] });
        try { tmpSize = fs.statSync(tmpOut).size; } catch { tmpSize = 0; }
      }

      if (res.code !== 0 || tmpSize <= 0) {
        const err = new Error(`live clip failed (ffmpeg exit ${res.code})`);
        err.code = 'FFMPEG_FAIL';
        throw err;
      }

      fs.renameSync(tmpOut, outPath);
      invalidateDirBytesCache();
      onClipSaved?.();
      return {
        ok: true,
        name: outName,
        url: `/files/highlights/${encodeURIComponent(outName)}`,
        sizeBytes: fs.statSync(outPath).size,
        startSec,
        durSec: actualDur,
        recording: recordingName,
      };
    } finally {
      activeLiveClips = Math.max(0, activeLiveClips - 1);
      inFlightClipNames.delete(outName);
      try { if (fs.existsSync(tmpOut)) fs.unlinkSync(tmpOut); } catch {}
      try { if (tmpSliceTs && fs.existsSync(tmpSliceTs)) fs.unlinkSync(tmpSliceTs); } catch {}
    }
  }

  async function cutLiveClip(jobId, seconds = 30) {
    if (!isFfmpegAvailable()) {
      const err = new Error('ffmpeg is not installed on the server');
      err.code = 'NO_FFMPEG';
      throw err;
    }
    const job = jobs?.get(Number(jobId));
    if (!job) {
      const err = new Error('recording job not found');
      err.code = 'NOT_FOUND';
      throw err;
    }
    if (job.exited) {
      const err = new Error('recording has already ended');
      err.code = 'JOB_EXITED';
      throw err;
    }
    const elapsedSec = parseHmsToSec(job.stats?.outTime) ?? Math.floor((Date.now() - job.startedAt) / 1000);
    return cutLiveClipFromFile(job.captureFile || job.file, elapsedSec, seconds, {
      artifactStem: job.artifactStem,
      relName: job.relName,
    });
  }

  return {
    runLiveClipFfmpeg,
    cutLiveClipFromFile,
    cutLiveClip,
    shutdownLiveClipProcs,
  };
}

module.exports = {
  createLiveClipManager,
  shutdownLiveClipProcs,
};
