// native/tlr-core/src/lib.rs — N-API exports and AsyncTask wrappers on libuv worker pool.

#![deny(clippy::all)]

mod analytics;
mod audio;
mod bilibili;
mod chat_parsers;
mod db;
mod events;
mod events_ops;
mod highlights;
mod leaderboard;
mod live_chat;
mod media;
mod realtime_highlights;
mod search;
mod storage;
mod subtitles;

pub use audio::{compute_pcm_rms_native, PcmRmsAccumulator};
pub use db::{ChatSearchHit, DbIndexStats, IndexRecordingInput, SyncResult};
pub use media::{FaststartResult, Mp4ProbeResult, SliceTsResult};
pub use realtime_highlights::{
    ClipWindow, HighlightMark, NativeRealtimeDetector, RealtimeEventInput,
};
pub use search::ChatRow;
pub use storage::ScannedRecordingEntry;

use highlights::AnalyzeOpts;
use napi::bindgen_prelude::*;
use napi::JsUnknown;
use napi_derive::napi;
use search::SearchFileEntry;
use serde_json::Value;
use std::path::PathBuf;

#[napi(object)]
pub struct AnalyzeOptsInput {
    pub start_ms: Option<f64>,
    pub meta_dur_sec: Option<f64>,
    pub mtime_ms: Option<f64>,
    pub sensitivity: Option<String>,
    pub audio_rms_by_sec: Option<Vec<f64>>,
    pub max_bytes: Option<f64>,
}

#[napi(object)]
pub struct SearchFileEntryInput {
    pub path: String,
    pub recording: String,
}

pub struct AnalyzeHighlightsTask {
    events_file: PathBuf,
    opts: AnalyzeOpts,
}

#[napi]
impl Task for AnalyzeHighlightsTask {
    type Output = Value;
    type JsValue = JsUnknown;

    fn compute(&mut self) -> Result<Self::Output> {
        let opts = AnalyzeOpts {
            start_ms: self.opts.start_ms,
            meta_dur_sec: self.opts.meta_dur_sec,
            mtime_ms: self.opts.mtime_ms,
            sensitivity: self.opts.sensitivity.clone(),
            audio_rms_by_sec: self.opts.audio_rms_by_sec.clone(),
            max_bytes: self.opts.max_bytes,
        };
        highlights::analyze_highlights(&self.events_file, opts).map_err(Error::from_reason)
    }

    fn resolve(&mut self, env: Env, output: Self::Output) -> Result<Self::JsValue> {
        env.to_js_value(&output)
    }
}

#[napi]
pub fn analyze_highlights_native(
    events_file_path: String,
    opts: AnalyzeOptsInput,
) -> AsyncTask<AnalyzeHighlightsTask> {
    let parsed = AnalyzeOpts {
        start_ms: opts.start_ms.filter(|v| v.is_finite() && *v != 0.0),
        meta_dur_sec: opts.meta_dur_sec.filter(|v| v.is_finite()).unwrap_or(0.0),
        mtime_ms: opts.mtime_ms.filter(|v| v.is_finite()).unwrap_or(0.0),
        sensitivity: opts.sensitivity,
        audio_rms_by_sec: opts.audio_rms_by_sec,
        max_bytes: opts
            .max_bytes
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v as u64),
    };
    AsyncTask::new(AnalyzeHighlightsTask {
        events_file: PathBuf::from(events_file_path),
        opts: parsed,
    })
}

pub struct GiftEconomyTask {
    events_file: PathBuf,
    recording_name: String,
    start_ms: f64,
    max_bytes: Option<u64>,
}

#[napi]
impl Task for GiftEconomyTask {
    type Output = Value;
    type JsValue = JsUnknown;

    fn compute(&mut self) -> Result<Self::Output> {
        analytics::build_gift_economy(
            &self.events_file,
            &self.recording_name,
            self.start_ms,
            self.max_bytes,
        )
        .map_err(Error::from_reason)
    }

    fn resolve(&mut self, env: Env, output: Self::Output) -> Result<Self::JsValue> {
        env.to_js_value(&output)
    }
}

#[napi]
pub fn build_gift_economy_native(
    events_file_path: String,
    recording_name: String,
    start_ms: f64,
    max_bytes: Option<f64>,
) -> AsyncTask<GiftEconomyTask> {
    AsyncTask::new(GiftEconomyTask {
        events_file: PathBuf::from(events_file_path),
        recording_name,
        start_ms,
        max_bytes: max_bytes
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v as u64),
    })
}

pub struct WordFreqTask {
    events_file: PathBuf,
    recording_name: String,
    max_bytes: Option<u64>,
}

#[napi]
impl Task for WordFreqTask {
    type Output = Value;
    type JsValue = JsUnknown;

    fn compute(&mut self) -> Result<Self::Output> {
        analytics::build_word_frequency(&self.events_file, &self.recording_name, self.max_bytes)
            .map_err(Error::from_reason)
    }

    fn resolve(&mut self, env: Env, output: Self::Output) -> Result<Self::JsValue> {
        env.to_js_value(&output)
    }
}

#[napi]
pub fn build_word_frequency_native(
    events_file_path: String,
    recording_name: String,
    max_bytes: Option<f64>,
) -> AsyncTask<WordFreqTask> {
    AsyncTask::new(WordFreqTask {
        events_file: PathBuf::from(events_file_path),
        recording_name,
        max_bytes: max_bytes
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v as u64),
    })
}

pub struct LeaderboardTask {
    events_file: PathBuf,
    recording_name: String,
    start_ms: Option<f64>,
    max_bytes: Option<u64>,
}

#[napi]
impl Task for LeaderboardTask {
    type Output = Value;
    type JsValue = JsUnknown;

    fn compute(&mut self) -> Result<Self::Output> {
        leaderboard::build_leaderboard(
            &self.events_file,
            &self.recording_name,
            self.start_ms,
            self.max_bytes,
        )
        .map_err(Error::from_reason)
    }

    fn resolve(&mut self, env: Env, output: Self::Output) -> Result<Self::JsValue> {
        env.to_js_value(&output)
    }
}

#[napi]
pub fn build_leaderboard_native(
    events_file_path: String,
    recording_name: String,
    start_ms: Option<f64>,
    max_bytes: Option<f64>,
) -> AsyncTask<LeaderboardTask> {
    AsyncTask::new(LeaderboardTask {
        events_file: PathBuf::from(events_file_path),
        recording_name,
        start_ms: start_ms.filter(|v| v.is_finite() && *v != 0.0),
        max_bytes: max_bytes
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v as u64),
    })
}

pub struct SearchChatTask {
    entries: Vec<SearchFileEntry>,
    query: String,
    limit: usize,
    max_file_bytes: Option<u64>,
    max_total_bytes: Option<u64>,
}

#[napi]
impl Task for SearchChatTask {
    type Output = Value;
    type JsValue = JsUnknown;

    fn compute(&mut self) -> Result<Self::Output> {
        let hits = search::search_chat_fallback(
            &self.entries,
            &self.query,
            self.limit,
            self.max_file_bytes,
            self.max_total_bytes,
        );
        Ok(Value::Array(hits))
    }

    fn resolve(&mut self, env: Env, output: Self::Output) -> Result<Self::JsValue> {
        env.to_js_value(&output)
    }
}

#[napi]
pub fn search_chat_fallback_native(
    file_entries: Vec<SearchFileEntryInput>,
    query: String,
    limit: u32,
    max_file_bytes: Option<f64>,
    max_total_bytes: Option<f64>,
) -> AsyncTask<SearchChatTask> {
    let entries = file_entries
        .into_iter()
        .map(|e| SearchFileEntry {
            path: e.path,
            recording: e.recording,
        })
        .collect();
    AsyncTask::new(SearchChatTask {
        entries,
        query,
        limit: limit as usize,
        max_file_bytes: max_file_bytes
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v as u64),
        max_total_bytes: max_total_bytes
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v as u64),
    })
}

#[napi]
pub fn spam_score_native(comment: String) -> u32 {
    analytics::spam_score(&comment)
}

#[napi]
pub fn extract_chat_rows_native(
    events_file_path: String,
    fallback_start_ms: f64,
    max_bytes: Option<f64>,
) -> Result<Vec<ChatRow>> {
    let max_b = max_bytes
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| v as u64)
        .unwrap_or(events::DEFAULT_MAX_EVENTS_FILE_BYTES);
    let fallback = if fallback_start_ms.is_finite() {
        fallback_start_ms
    } else {
        0.0
    };
    search::extract_chat_rows(PathBuf::from(events_file_path).as_path(), fallback, max_b)
        .map_err(Error::from_reason)
}

#[napi]
pub fn decode_bilibili_packets_native(env: Env, raw_buf: Buffer) -> Result<JsUnknown> {
    let events = bilibili::decode_bilibili_packets(raw_buf.as_ref());
    env.to_js_value(&Value::Array(events))
}

#[napi(object)]
pub struct ReadEventsSliceOptsInput {
    pub offset: Option<u32>,
    pub limit: Option<u32>,
    pub type_filter: Option<String>,
    pub tail: Option<bool>,
    pub start_ms: Option<f64>,
    pub sort: Option<bool>,
    pub max_bytes: Option<f64>,
}

pub struct ReadEventsSliceTask {
    events_file: PathBuf,
    opts: events_ops::ReadEventsSliceOpts,
}

#[napi]
impl Task for ReadEventsSliceTask {
    type Output = Value;
    type JsValue = JsUnknown;

    fn compute(&mut self) -> Result<Self::Output> {
        events_ops::read_events_slice(&self.events_file, self.opts.clone()).map_err(Error::from_reason)
    }

    fn resolve(&mut self, env: Env, output: Self::Output) -> Result<Self::JsValue> {
        env.to_js_value(&output)
    }
}

#[napi]
pub fn read_events_slice_native(
    events_file_path: String,
    opts: Option<ReadEventsSliceOptsInput>,
) -> AsyncTask<ReadEventsSliceTask> {
    let o = opts.unwrap_or(ReadEventsSliceOptsInput {
        offset: None,
        limit: None,
        type_filter: None,
        tail: None,
        start_ms: None,
        sort: None,
        max_bytes: None,
    });
    let parsed = events_ops::ReadEventsSliceOpts {
        offset: o.offset.unwrap_or(0) as usize,
        limit: o.limit.filter(|&l| l > 0).map(|l| l as usize),
        type_filter: o.type_filter,
        tail: o.tail.unwrap_or(false),
        start_ms: o.start_ms.filter(|v| v.is_finite() && *v > 0.0),
        sort: o.sort.unwrap_or(false),
        max_bytes: o
            .max_bytes
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v as u64)
            .unwrap_or(events::DEFAULT_MAX_EVENTS_FILE_BYTES),
    };
    AsyncTask::new(ReadEventsSliceTask {
        events_file: PathBuf::from(events_file_path),
        opts: parsed,
    })
}

#[napi(object)]
pub struct BuildSubtitlesOptsInput {
    pub start_ms: Option<f64>,
    pub format: Option<String>,
    pub window_start_sec: Option<f64>,
    pub window_dur_sec: Option<f64>,
    pub max_bytes: Option<f64>,
}

pub struct BuildSubtitlesTask {
    events_file: PathBuf,
    opts: subtitles::BuildSubtitlesOpts,
}

#[napi]
impl Task for BuildSubtitlesTask {
    type Output = Value;
    type JsValue = JsUnknown;

    fn compute(&mut self) -> Result<Self::Output> {
        subtitles::build_subtitles_from_file(&self.events_file, self.opts.clone())
            .map_err(Error::from_reason)
    }

    fn resolve(&mut self, env: Env, output: Self::Output) -> Result<Self::JsValue> {
        env.to_js_value(&output)
    }
}

#[napi]
pub fn build_subtitles_native(
    events_file_path: String,
    opts: Option<BuildSubtitlesOptsInput>,
) -> AsyncTask<BuildSubtitlesTask> {
    let o = opts.unwrap_or(BuildSubtitlesOptsInput {
        start_ms: None,
        format: None,
        window_start_sec: None,
        window_dur_sec: None,
        max_bytes: None,
    });
    let parsed = subtitles::BuildSubtitlesOpts {
        start_ms: o.start_ms.filter(|v| v.is_finite() && *v > 0.0),
        format: o.format.unwrap_or_else(|| "vtt".to_string()),
        window_start_sec: o.window_start_sec.filter(|v| v.is_finite() && *v >= 0.0),
        window_dur_sec: o.window_dur_sec.filter(|v| v.is_finite() && *v > 0.0),
        max_bytes: o
            .max_bytes
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v as u64)
            .unwrap_or(events::DEFAULT_MAX_EVENTS_FILE_BYTES),
    };
    AsyncTask::new(BuildSubtitlesTask {
        events_file: PathBuf::from(events_file_path),
        opts: parsed,
    })
}

pub struct ConvertLiveChatTask {
    live_chat_path: PathBuf,
    events_out_path: PathBuf,
    base_start_ms: f64,
    max_bytes: u64,
    max_lines: usize,
}

#[napi]
impl Task for ConvertLiveChatTask {
    type Output = Value;
    type JsValue = JsUnknown;

    fn compute(&mut self) -> Result<Self::Output> {
        live_chat::convert_live_chat_json(
            &self.live_chat_path,
            &self.events_out_path,
            self.base_start_ms,
            self.max_bytes,
            self.max_lines,
        )
        .map_err(Error::from_reason)
    }

    fn resolve(&mut self, env: Env, output: Self::Output) -> Result<Self::JsValue> {
        env.to_js_value(&output)
    }
}

#[napi]
pub fn convert_live_chat_json_native(
    live_chat_json_path: String,
    events_file_path: String,
    base_start_ms: f64,
    max_bytes: Option<f64>,
    max_lines: Option<u32>,
) -> AsyncTask<ConvertLiveChatTask> {
    let cap_bytes = max_bytes
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| v as u64)
        .unwrap_or(live_chat::DEFAULT_MAX_CHAT_JSON_BYTES);
    let cap_lines = max_lines
        .filter(|&l| l > 0)
        .map(|l| l as usize)
        .unwrap_or(live_chat::DEFAULT_MAX_CHAT_JSON_LINES);
    AsyncTask::new(ConvertLiveChatTask {
        live_chat_path: PathBuf::from(live_chat_json_path),
        events_out_path: PathBuf::from(events_file_path),
        base_start_ms,
        max_bytes: cap_bytes,
        max_lines: cap_lines,
    })
}

pub struct ComputeAutoTagsTask {
    events_file: Option<PathBuf>,
    highlights_file: Option<PathBuf>,
    max_bytes: u64,
}

#[napi]
impl Task for ComputeAutoTagsTask {
    type Output = Vec<String>;
    type JsValue = Vec<String>;

    fn compute(&mut self) -> Result<Self::Output> {
        events_ops::compute_auto_tags(
            self.events_file.as_deref(),
            self.highlights_file.as_deref(),
            self.max_bytes,
        )
        .map_err(Error::from_reason)
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> Result<Self::JsValue> {
        Ok(output)
    }
}

#[napi]
pub fn compute_auto_tags_native(
    events_file_path: Option<String>,
    highlights_file_path: Option<String>,
    max_bytes: Option<f64>,
) -> AsyncTask<ComputeAutoTagsTask> {
    AsyncTask::new(ComputeAutoTagsTask {
        events_file: events_file_path
            .filter(|s| !s.is_empty())
            .map(PathBuf::from),
        highlights_file: highlights_file_path
            .filter(|s| !s.is_empty())
            .map(PathBuf::from),
        max_bytes: max_bytes
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v as u64)
            .unwrap_or(events::DEFAULT_MAX_EVENTS_FILE_BYTES),
    })
}

#[napi(object)]
pub struct MergePartInputJs {
    pub path: String,
    pub ts_shift_ms: Option<f64>,
}

pub struct MergeEventsFilesTask {
    parts: Vec<events_ops::MergePartInput>,
    output_path: PathBuf,
    max_bytes: u64,
}

#[napi]
impl Task for MergeEventsFilesTask {
    type Output = Value;
    type JsValue = JsUnknown;

    fn compute(&mut self) -> Result<Self::Output> {
        events_ops::merge_events_files(&self.parts, &self.output_path, self.max_bytes)
            .map_err(Error::from_reason)
    }

    fn resolve(&mut self, env: Env, output: Self::Output) -> Result<Self::JsValue> {
        env.to_js_value(&output)
    }
}

#[napi]
pub fn merge_events_files_native(
    parts: Vec<MergePartInputJs>,
    output_path: String,
    max_bytes: Option<f64>,
) -> AsyncTask<MergeEventsFilesTask> {
    let parsed_parts = parts
        .into_iter()
        .map(|p| events_ops::MergePartInput {
            path: p.path,
            ts_shift_ms: p.ts_shift_ms.filter(|v| v.is_finite()).unwrap_or(0.0),
        })
        .collect();
    AsyncTask::new(MergeEventsFilesTask {
        parts: parsed_parts,
        output_path: PathBuf::from(output_path),
        max_bytes: max_bytes
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v as u64)
            .unwrap_or(events::DEFAULT_MAX_EVENTS_FILE_BYTES),
    })
}

pub struct ScanRecordingsCatalogTask {
    recordings_dir: PathBuf,
    ext: String,
    include_meta: bool,
}

#[napi]
impl Task for ScanRecordingsCatalogTask {
    type Output = Vec<ScannedRecordingEntry>;
    type JsValue = Vec<ScannedRecordingEntry>;

    fn compute(&mut self) -> Result<Self::Output> {
        Ok(storage::scan_recordings_catalog(
            &self.recordings_dir,
            &self.ext,
            self.include_meta,
        ))
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> Result<Self::JsValue> {
        Ok(output)
    }
}

#[napi]
pub fn scan_recordings_catalog_native(
    recordings_dir: String,
    ext: Option<String>,
    include_meta: Option<bool>,
) -> AsyncTask<ScanRecordingsCatalogTask> {
    AsyncTask::new(ScanRecordingsCatalogTask {
        recordings_dir: PathBuf::from(recordings_dir),
        ext: ext.unwrap_or_else(|| ".mp4".to_string()),
        include_meta: include_meta.unwrap_or(true),
    })
}

pub struct SumDirBytesTask {
    dir: PathBuf,
}

#[napi]
impl Task for SumDirBytesTask {
    type Output = f64;
    type JsValue = f64;

    fn compute(&mut self) -> Result<Self::Output> {
        Ok(storage::sum_dir_bytes(&self.dir) as f64)
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> Result<Self::JsValue> {
        Ok(output)
    }
}

#[napi]
pub fn sum_dir_bytes_native(dir: String) -> AsyncTask<SumDirBytesTask> {
    AsyncTask::new(SumDirBytesTask {
        dir: PathBuf::from(dir),
    })
}

pub struct IndexRecordingTask {
    db_path: PathBuf,
    entry: IndexRecordingInput,
}

#[napi]
impl Task for IndexRecordingTask {
    type Output = bool;
    type JsValue = bool;

    fn compute(&mut self) -> Result<Self::Output> {
        db::index_recording(&self.db_path, &self.entry).map_err(Error::from_reason)
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> Result<Self::JsValue> {
        Ok(output)
    }
}

#[napi]
pub fn index_recording_native(
    db_path: String,
    entry: IndexRecordingInput,
) -> AsyncTask<IndexRecordingTask> {
    AsyncTask::new(IndexRecordingTask {
        db_path: PathBuf::from(db_path),
        entry,
    })
}

#[napi]
pub fn index_recording_sync_native(
    db_path: String,
    entry: IndexRecordingInput,
) -> Result<bool> {
    db::index_recording(PathBuf::from(db_path).as_path(), &entry).map_err(Error::from_reason)
}

pub struct SyncAllRecordingsTask {
    db_path: PathBuf,
    entries: Vec<IndexRecordingInput>,
}

#[napi]
impl Task for SyncAllRecordingsTask {
    type Output = SyncResult;
    type JsValue = SyncResult;

    fn compute(&mut self) -> Result<Self::Output> {
        db::sync_all_recordings(&self.db_path, &self.entries).map_err(Error::from_reason)
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> Result<Self::JsValue> {
        Ok(output)
    }
}

#[napi]
pub fn sync_all_recordings_native(
    db_path: String,
    entries: Vec<IndexRecordingInput>,
) -> AsyncTask<SyncAllRecordingsTask> {
    AsyncTask::new(SyncAllRecordingsTask {
        db_path: PathBuf::from(db_path),
        entries,
    })
}

#[napi]
pub fn sync_all_recordings_sync_native(
    db_path: String,
    entries: Vec<IndexRecordingInput>,
) -> Result<SyncResult> {
    db::sync_all_recordings(PathBuf::from(db_path).as_path(), &entries).map_err(Error::from_reason)
}

pub struct SearchChatFtsTask {
    db_path: PathBuf,
    query: String,
    limit: u32,
    recording: Option<String>,
}

#[napi]
impl Task for SearchChatFtsTask {
    type Output = Vec<ChatSearchHit>;
    type JsValue = Vec<ChatSearchHit>;

    fn compute(&mut self) -> Result<Self::Output> {
        db::search_chat_fts(
            &self.db_path,
            &self.query,
            self.limit,
            self.recording.as_deref(),
        )
        .map_err(Error::from_reason)
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> Result<Self::JsValue> {
        Ok(output)
    }
}

#[napi]
pub fn search_chat_fts_native(
    db_path: String,
    query: String,
    limit: u32,
    recording: Option<String>,
) -> AsyncTask<SearchChatFtsTask> {
    AsyncTask::new(SearchChatFtsTask {
        db_path: PathBuf::from(db_path),
        query,
        limit,
        recording,
    })
}

#[napi]
pub fn search_chat_fts_sync_native(
    db_path: String,
    query: String,
    limit: u32,
    recording: Option<String>,
) -> Result<Vec<ChatSearchHit>> {
    db::search_chat_fts(
        PathBuf::from(db_path).as_path(),
        &query,
        limit,
        recording.as_deref(),
    )
    .map_err(Error::from_reason)
}

pub struct RemoveRecordingTask {
    db_path: PathBuf,
    rel_name: String,
}

#[napi]
impl Task for RemoveRecordingTask {
    type Output = bool;
    type JsValue = bool;

    fn compute(&mut self) -> Result<Self::Output> {
        db::remove_recording(&self.db_path, &self.rel_name).map_err(Error::from_reason)
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> Result<Self::JsValue> {
        Ok(output)
    }
}

#[napi]
pub fn remove_recording_native(
    db_path: String,
    rel_name: String,
) -> AsyncTask<RemoveRecordingTask> {
    AsyncTask::new(RemoveRecordingTask {
        db_path: PathBuf::from(db_path),
        rel_name,
    })
}

#[napi]
pub fn remove_recording_sync_native(db_path: String, rel_name: String) -> Result<bool> {
    db::remove_recording(PathBuf::from(db_path).as_path(), &rel_name).map_err(Error::from_reason)
}

#[napi]
pub fn get_index_stats_native(db_path: String) -> Result<DbIndexStats> {
    db::get_index_stats(PathBuf::from(db_path).as_path()).map_err(Error::from_reason)
}

#[napi]
pub fn decode_soop_packets_native(env: Env, raw_buf: Buffer) -> Result<JsUnknown> {
    match chat_parsers::decode_soop_packets(raw_buf.as_ref()) {
        Some(val) => env.to_js_value(&val),
        None => Ok(env.get_null()?.into_unknown()),
    }
}

#[napi]
pub fn parse_twitch_irc_batch_native(env: Env, lines: Vec<String>) -> Result<JsUnknown> {
    let parsed = chat_parsers::parse_twitch_irc_batch(&lines);
    env.to_js_value(&Value::Array(parsed))
}

pub struct ProbeMp4Task {
    file_path: PathBuf,
}

#[napi]
impl Task for ProbeMp4Task {
    type Output = Option<Mp4ProbeResult>;
    type JsValue = Option<Mp4ProbeResult>;

    fn compute(&mut self) -> Result<Self::Output> {
        Ok(media::probe_mp4(&self.file_path))
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> Result<Self::JsValue> {
        Ok(output)
    }
}

#[napi]
pub fn probe_mp4_native(file_path: String) -> AsyncTask<ProbeMp4Task> {
    AsyncTask::new(ProbeMp4Task {
        file_path: PathBuf::from(file_path),
    })
}

pub struct FaststartMp4Task {
    input_path: PathBuf,
    output_path: PathBuf,
}

#[napi]
impl Task for FaststartMp4Task {
    type Output = FaststartResult;
    type JsValue = FaststartResult;

    fn compute(&mut self) -> Result<Self::Output> {
        media::faststart_mp4(&self.input_path, &self.output_path).map_err(Error::from_reason)
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> Result<Self::JsValue> {
        Ok(output)
    }
}

#[napi]
pub fn faststart_mp4_native(
    input_path: String,
    output_path: String,
) -> AsyncTask<FaststartMp4Task> {
    AsyncTask::new(FaststartMp4Task {
        input_path: PathBuf::from(input_path),
        output_path: PathBuf::from(output_path),
    })
}

pub struct SliceTsClipTask {
    input_path: PathBuf,
    output_path: PathBuf,
    start_sec: f64,
    dur_sec: f64,
}

#[napi]
impl Task for SliceTsClipTask {
    type Output = SliceTsResult;
    type JsValue = SliceTsResult;

    fn compute(&mut self) -> Result<Self::Output> {
        media::slice_ts_clip(
            &self.input_path,
            &self.output_path,
            self.start_sec,
            self.dur_sec,
        )
        .map_err(Error::from_reason)
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> Result<Self::JsValue> {
        Ok(output)
    }
}

#[napi]
pub fn slice_ts_clip_native(
    input_path: String,
    output_path: String,
    start_sec: f64,
    dur_sec: f64,
) -> AsyncTask<SliceTsClipTask> {
    AsyncTask::new(SliceTsClipTask {
        input_path: PathBuf::from(input_path),
        output_path: PathBuf::from(output_path),
        start_sec,
        dur_sec,
    })
}

#[napi]
pub fn send_win_ctrl_break_native(pid: u32) -> bool {
    #[cfg(windows)]
    {
        if pid == 0 {
            return false;
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn FreeConsole() -> i32;
            fn AttachConsole(dwProcessId: u32) -> i32;
            fn SetConsoleCtrlHandler(
                handler: Option<unsafe extern "system" fn(u32) -> i32>,
                add: i32,
            ) -> i32;
            fn GenerateConsoleCtrlEvent(dwCtrlEvent: u32, dwProcessGroupId: u32) -> i32;
        }
        const CTRL_C_EVENT: u32 = 0;
        const CTRL_BREAK_EVENT: u32 = 1;
        unsafe {
            let _ = FreeConsole();
            if AttachConsole(pid) == 0 {
                return false;
            }
            let _ = SetConsoleCtrlHandler(None, 1);
            let sent = GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0) != 0
                || GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, 0) != 0;
            let _ = FreeConsole();
            sent
        }
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        false
    }
}
