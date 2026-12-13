// native/tlr-core/src/media.rs — Pure-Rust MP4 header probe, +faststart relocator, and MPEG-TS keyframe slicer.

use crate::events::js_round;
use napi_derive::napi;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

const MAX_MOOV_BYTES: u64 = 64 * 1024 * 1024;
const TS_PACKET_SIZE: usize = 188;
const PTS_WRAP: u64 = 1u64 << 33;

#[napi(object)]
#[derive(Clone, Debug, PartialEq)]
pub struct Mp4ProbeResult {
    pub duration_sec: Option<f64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<u32>,
    pub vcodec: Option<String>,
    pub acodec: Option<String>,
    pub is_faststart: bool,
}

#[napi(object)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FaststartResult {
    pub relocated: bool,
    pub already_faststart: bool,
}

#[napi(object)]
#[derive(Clone, Debug, PartialEq)]
pub struct SliceTsResult {
    pub ok: bool,
    pub bytes_written: f64,
    pub packet_count: u32,
    pub actual_start_sec: f64,
    pub actual_dur_sec: f64,
}

#[inline]
fn open_read_shared(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE
        OpenOptions::new().read(true).share_mode(0x7).open(path)
    }
    #[cfg(not(windows))]
    {
        File::open(path)
    }
}

#[inline]
fn read_be_u16(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}

#[inline]
fn read_be_u32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

#[inline]
fn read_be_u64(b: &[u8]) -> u64 {
    u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

#[derive(Clone, Copy)]
struct TopBox {
    fourcc: [u8; 4],
    offset: u64,
    size: u64,
    header_size: u64,
}

fn scan_top_level_boxes(file: &mut File, file_len: u64) -> Result<Vec<TopBox>, String> {
    let mut boxes = Vec::new();
    let mut pos: u64 = 0;
    let mut hdr = [0u8; 16];

    while pos < file_len {
        if file_len - pos < 8 {
            return Err("trailing truncated bytes at EOF".to_string());
        }
        file.seek(SeekFrom::Start(pos))
            .map_err(|e| format!("seek failed: {e}"))?;
        file.read_exact(&mut hdr[..8])
            .map_err(|e| format!("read box header failed: {e}"))?;
        let size32 = read_be_u32(&hdr[0..4]);
        let fourcc: [u8; 4] = [hdr[4], hdr[5], hdr[6], hdr[7]];

        let (header_size, box_size) = if size32 == 1 {
            if file_len - pos < 16 {
                return Err("truncated 64-bit box header".to_string());
            }
            file.read_exact(&mut hdr[8..16])
                .map_err(|e| format!("read box largesize failed: {e}"))?;
            (16u64, read_be_u64(&hdr[8..16]))
        } else if size32 == 0 {
            (8u64, file_len - pos)
        } else {
            (8u64, size32 as u64)
        };

        if box_size < header_size || pos.checked_add(box_size).is_none_or(|end| end > file_len) {
            return Err("invalid MP4 box size".to_string());
        }
        boxes.push(TopBox {
            fourcc,
            offset: pos,
            size: box_size,
            header_size,
        });
        pos += box_size;
    }

    Ok(boxes)
}

fn iter_child_boxes(data: &[u8]) -> Vec<([u8; 4], usize, usize)> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let size32 = read_be_u32(&data[pos..pos + 4]);
        let fourcc: [u8; 4] = [data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]];
        let (hdr_len, box_len) = if size32 == 1 {
            if pos + 16 > data.len() {
                break;
            }
            let sz = read_be_u64(&data[pos + 8..pos + 16]);
            if sz > (data.len() - pos) as u64 {
                break;
            }
            (16usize, sz as usize)
        } else if size32 == 0 {
            (8usize, data.len() - pos)
        } else {
            (8usize, size32 as usize)
        };
        if box_len < hdr_len || pos + box_len > data.len() {
            break;
        }
        out.push((fourcc, pos + hdr_len, pos + box_len));
        pos += box_len;
    }
    out
}

fn map_codec_fourcc(fourcc: &[u8; 4]) -> Option<(&'static str, bool)> {
    match fourcc {
        b"avc1" | b"avc3" => Some(("h264", true)),
        b"hvc1" | b"hev1" => Some(("hevc", true)),
        b"vp09" => Some(("vp9", true)),
        b"av01" => Some(("av1", true)),
        b"mp4a" => Some(("aac", false)),
        b"Opus" => Some(("opus", false)),
        b".mp3" | b"mp3 " => Some(("mp3", false)),
        b"ac-3" => Some(("ac3", false)),
        b"ec-3" => Some(("eac3", false)),
        b"fLaC" => Some(("flac", false)),
        _ => None,
    }
}

fn parse_mvhd_duration(data: &[u8]) -> Option<f64> {
    if data.len() < 20 {
        return None;
    }
    let version = data[0];
    let (timescale, duration) = if version == 0 {
        (read_be_u32(&data[12..16]) as f64, read_be_u32(&data[16..20]) as f64)
    } else if version == 1 && data.len() >= 32 {
        (read_be_u32(&data[20..24]) as f64, read_be_u64(&data[24..32]) as f64)
    } else {
        return None;
    };
    if timescale > 0.0 && duration > 0.0 {
        Some(duration / timescale)
    } else {
        None
    }
}

fn parse_tkhd_dims(data: &[u8]) -> Option<(u32, u32)> {
    if data.is_empty() {
        return None;
    }
    let version = data[0];
    let off = if version == 0 {
        if data.len() < 84 {
            return None;
        }
        76
    } else if version == 1 {
        if data.len() < 96 {
            return None;
        }
        88
    } else {
        return None;
    };
    let w = read_be_u32(&data[off..off + 4]) >> 16;
    let h = read_be_u32(&data[off + 4..off + 8]) >> 16;
    if w > 0 && h > 0 {
        Some((w, h))
    } else {
        None
    }
}

fn parse_mdhd(data: &[u8]) -> Option<(u32, f64)> {
    if data.len() < 20 {
        return None;
    }
    let version = data[0];
    let (ts, dur) = if version == 0 {
        (read_be_u32(&data[12..16]), read_be_u32(&data[16..20]) as f64)
    } else if version == 1 && data.len() >= 32 {
        (read_be_u32(&data[20..24]), read_be_u64(&data[24..32]) as f64)
    } else {
        return None;
    };
    if ts > 0 {
        Some((ts, dur / (ts as f64)))
    } else {
        None
    }
}

fn parse_stts_fps(data: &[u8], mdhd_timescale: u32) -> Option<u32> {
    if data.len() < 8 || mdhd_timescale == 0 {
        return None;
    }
    let count = read_be_u32(&data[4..8]) as usize;
    let mut total_samples: u64 = 0;
    let mut total_delta: u64 = 0;
    let mut pos = 8usize;
    for _ in 0..count {
        if pos + 8 > data.len() {
            break;
        }
        let sc = read_be_u32(&data[pos..pos + 4]) as u64;
        let sd = read_be_u32(&data[pos + 4..pos + 8]) as u64;
        total_samples = total_samples.saturating_add(sc);
        total_delta = total_delta.saturating_add(sc.saturating_mul(sd));
        pos += 8;
    }
    if total_samples > 0 && total_delta > 0 {
        let fps = js_round((total_samples as f64) * (mdhd_timescale as f64) / (total_delta as f64));
        if fps.is_finite() && fps > 0.0 && fps <= 240.0 {
            return Some(fps as u32);
        }
    }
    None
}

pub fn probe_mp4(path: &Path) -> Option<Mp4ProbeResult> {
    let mut file = open_read_shared(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    if file_len < 16 {
        return None;
    }
    let boxes = scan_top_level_boxes(&mut file, file_len).ok()?;

    let mut has_ftyp = false;
    let mut moov_box: Option<TopBox> = None;
    let mut first_mdat_offset: Option<u64> = None;

    for b in &boxes {
        match &b.fourcc {
            b"ftyp" => has_ftyp = true,
            b"moof" => return None, // Fragmented MP4 -> delegate to ffprobe
            b"moov" => {
                if moov_box.is_some() {
                    return None;
                }
                moov_box = Some(*b);
            }
            b"mdat" if first_mdat_offset.is_none() => {
                first_mdat_offset = Some(b.offset);
            }
            _ => {}
        }
    }

    let moov = moov_box?;
    if !has_ftyp && first_mdat_offset.is_none() {
        return None;
    }
    let payload_len = moov.size.checked_sub(moov.header_size)?;
    if payload_len == 0 || payload_len > MAX_MOOV_BYTES {
        return None;
    }

    let is_faststart = match first_mdat_offset {
        Some(mdat_off) => moov.offset < mdat_off,
        None => true,
    };

    file.seek(SeekFrom::Start(moov.offset + moov.header_size))
        .ok()?;
    let mut moov_buf = vec![0u8; payload_len as usize];
    file.read_exact(&mut moov_buf).ok()?;

    let mut mvhd_dur_sec: Option<f64> = None;
    let mut has_mvex = false;
    let mut vcodec: Option<String> = None;
    let mut acodec: Option<String> = None;
    let mut width: Option<u32> = None;
    let mut height: Option<u32> = None;
    let mut fps: Option<u32> = None;
    let mut max_track_dur_sec: f64 = 0.0;

    for (fourcc, start, end) in iter_child_boxes(&moov_buf) {
        let child = &moov_buf[start..end];
        if &fourcc == b"mvhd" {
            mvhd_dur_sec = parse_mvhd_duration(child);
        } else if &fourcc == b"mvex" {
            has_mvex = true;
        } else if &fourcc == b"trak" {
            let mut tkhd_dims: Option<(u32, u32)> = None;
            let mut mdhd_info: Option<(u32, f64)> = None;
            let mut handler: Option<[u8; 4]> = None;
            let mut track_codec: Option<(&'static str, bool)> = None;
            let mut stsd_dims: Option<(u32, u32)> = None;
            let mut track_fps: Option<u32> = None;

            for (tf, ts, te) in iter_child_boxes(child) {
                let tdata = &child[ts..te];
                if &tf == b"tkhd" {
                    tkhd_dims = parse_tkhd_dims(tdata);
                } else if &tf == b"mdia" {
                    for (mf, ms, me) in iter_child_boxes(tdata) {
                        let mdata = &tdata[ms..me];
                        if &mf == b"mdhd" {
                            mdhd_info = parse_mdhd(mdata);
                            if let Some((_, d)) = mdhd_info {
                                if d > max_track_dur_sec {
                                    max_track_dur_sec = d;
                                }
                            }
                        } else if &mf == b"hdlr" && mdata.len() >= 12 {
                            handler = Some([mdata[8], mdata[9], mdata[10], mdata[11]]);
                        } else if &mf == b"minf" {
                            for (nf, ns, ne) in iter_child_boxes(mdata) {
                                if &nf != b"stbl" {
                                    continue;
                                }
                                let stbl = &mdata[ns..ne];
                                for (sf, ss, se) in iter_child_boxes(stbl) {
                                    let sdata = &stbl[ss..se];
                                    if &sf == b"stsd" && sdata.len() >= 16 {
                                        let entry_cnt = read_be_u32(&sdata[4..8]);
                                        if entry_cnt >= 1 {
                                            let entry_size = read_be_u32(&sdata[8..12]) as usize;
                                            let codec_4cc: [u8; 4] =
                                                [sdata[12], sdata[13], sdata[14], sdata[15]];
                                            track_codec = map_codec_fourcc(&codec_4cc);
                                            if entry_size >= 36 && sdata.len() >= 8 + 36 {
                                                let w = read_be_u16(&sdata[8 + 32..8 + 34]) as u32;
                                                let h = read_be_u16(&sdata[8 + 34..8 + 36]) as u32;
                                                if w > 0 && h > 0 {
                                                    stsd_dims = Some((w, h));
                                                }
                                            }
                                        }
                                    } else if &sf == b"stts" {
                                        if let Some((timescale, _)) = mdhd_info {
                                            track_fps = parse_stts_fps(sdata, timescale);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            let is_video_hdlr = handler.as_ref().is_some_and(|h| h == b"vide");
            let is_audio_hdlr = handler.as_ref().is_some_and(|h| h == b"soun");
            if let Some((cname, is_vid)) = track_codec {
                if (is_vid || is_video_hdlr) && vcodec.is_none() {
                    vcodec = Some(cname.to_string());
                    if let Some((w, h)) = stsd_dims.or(tkhd_dims) {
                        width = Some(w);
                        height = Some(h);
                    }
                    if track_fps.is_some() {
                        fps = track_fps;
                    }
                } else if (!is_vid || is_audio_hdlr) && acodec.is_none() {
                    acodec = Some(cname.to_string());
                }
            }
        }
    }

    if has_mvex && mvhd_dur_sec.is_none() {
        return None;
    }
    let raw_dur = mvhd_dur_sec.or(if max_track_dur_sec > 0.0 {
        Some(max_track_dur_sec)
    } else {
        None
    })?;
    let duration_sec = Some(js_round(raw_dur));
    if vcodec.is_none() && acodec.is_none() {
        return None;
    }

    Some(Mp4ProbeResult {
        duration_sec,
        width,
        height,
        fps,
        vcodec,
        acodec,
        is_faststart,
    })
}

const MAX_MOOV_BOX_DEPTH: usize = 16;

fn patch_moov_chunk_offsets_in_place(slice: &mut [u8], delta: u64, depth: usize) -> Result<(), String> {
    if depth > MAX_MOOV_BOX_DEPTH {
        return Err("MP4 box nesting too deep".to_string());
    }
    let mut pos = 0usize;
    while pos + 8 <= slice.len() {
        let size32 = read_be_u32(&slice[pos..pos + 4]);
        let fourcc: [u8; 4] = [slice[pos + 4], slice[pos + 5], slice[pos + 6], slice[pos + 7]];
        let (hdr_len, box_len) = if size32 == 1 {
            if pos + 16 > slice.len() {
                return Err("truncated 64-bit box inside moov".to_string());
            }
            let sz = read_be_u64(&slice[pos + 8..pos + 16]);
            if sz > (slice.len() - pos) as u64 {
                return Err("invalid 64-bit box inside moov".to_string());
            }
            (16usize, sz as usize)
        } else if size32 == 0 {
            (8usize, slice.len() - pos)
        } else {
            (8usize, size32 as usize)
        };
        if box_len < hdr_len || pos + box_len > slice.len() {
            return Err("invalid box bounds inside moov".to_string());
        }
        let body = &mut slice[pos + hdr_len..pos + box_len];
        match &fourcc {
            b"trak" | b"mdia" | b"minf" | b"stbl" => {
                patch_moov_chunk_offsets_in_place(body, delta, depth + 1)?;
            }
            b"stco" => {
                if body.len() < 8 {
                    return Err("truncated stco box".to_string());
                }
                let cnt = read_be_u32(&body[4..8]) as usize;
                let needed = 8usize.saturating_add(cnt.saturating_mul(4));
                if body.len() < needed {
                    return Err("truncated stco entries".to_string());
                }
                for i in 0..cnt {
                    let off = 8 + i * 4;
                    let old = read_be_u32(&body[off..off + 4]) as u64;
                    let new_off = old
                        .checked_add(delta)
                        .ok_or_else(|| "stco offset addition overflow".to_string())?;
                    if new_off > u32::MAX as u64 {
                        return Err("stco 32-bit offset overflow; fallback to ffmpeg".to_string());
                    }
                    body[off..off + 4].copy_from_slice(&(new_off as u32).to_be_bytes());
                }
            }
            b"co64" => {
                if body.len() < 8 {
                    return Err("truncated co64 box".to_string());
                }
                let cnt = read_be_u32(&body[4..8]) as usize;
                let needed = 8usize.saturating_add(cnt.saturating_mul(8));
                if body.len() < needed {
                    return Err("truncated co64 entries".to_string());
                }
                for i in 0..cnt {
                    let off = 8 + i * 8;
                    let old = read_be_u64(&body[off..off + 8]);
                    let new_off = old
                        .checked_add(delta)
                        .ok_or_else(|| "co64 offset overflow".to_string())?;
                    body[off..off + 8].copy_from_slice(&new_off.to_be_bytes());
                }
            }
            _ => {}
        }
        pos += box_len;
    }
    Ok(())
}

fn copy_range(
    src: &mut File,
    dst: &mut BufWriter<File>,
    offset: u64,
    mut remaining: u64,
    buf: &mut [u8],
) -> Result<(), String> {
    src.seek(SeekFrom::Start(offset))
        .map_err(|e| format!("seek src failed: {e}"))?;
    while remaining > 0 {
        let to_read = remaining.min(buf.len() as u64) as usize;
        let n = src
            .read(&mut buf[..to_read])
            .map_err(|e| format!("read src failed: {e}"))?;
        if n == 0 {
            return Err("unexpected EOF copying MP4 box".to_string());
        }
        dst.write_all(&buf[..n])
            .map_err(|e| format!("write dst failed: {e}"))?;
        remaining -= n as u64;
    }
    Ok(())
}

pub fn faststart_mp4(input_path: &Path, output_path: &Path) -> Result<FaststartResult, String> {
    let mut in_file =
        open_read_shared(input_path).map_err(|e| format!("open input MP4 failed: {e}"))?;
    let file_len = in_file
        .metadata()
        .map_err(|e| format!("stat input MP4 failed: {e}"))?
        .len();
    let boxes = scan_top_level_boxes(&mut in_file, file_len)?;

    let mut moov_box: Option<TopBox> = None;
    let mut first_mdat_offset: Option<u64> = None;
    let mut last_mdat_offset: Option<u64> = None;

    for b in &boxes {
        match &b.fourcc {
            b"moof" => return Err("fragmented MP4 requires ffmpeg".to_string()),
            b"moov" => {
                if moov_box.is_some() {
                    return Err("multiple moov boxes not supported".to_string());
                }
                moov_box = Some(*b);
            }
            b"mdat" => {
                if first_mdat_offset.is_none() {
                    first_mdat_offset = Some(b.offset);
                }
                last_mdat_offset = Some(b.offset);
            }
            _ => {}
        }
    }

    let moov = moov_box.ok_or_else(|| "missing moov box".to_string())?;
    let mdat_off = first_mdat_offset.ok_or_else(|| "missing mdat box".to_string())?;

    if moov.offset < mdat_off {
        return Ok(FaststartResult {
            relocated: false,
            already_faststart: true,
        });
    }
    if last_mdat_offset.is_some_and(|off| off > moov.offset) {
        return Err("mdat after moov requires ffmpeg".to_string());
    }
    if moov.size > MAX_MOOV_BYTES {
        return Err("moov exceeds safety limit".to_string());
    }

    in_file
        .seek(SeekFrom::Start(moov.offset))
        .map_err(|e| format!("seek moov failed: {e}"))?;
    let mut moov_buf = vec![0u8; moov.size as usize];
    in_file
        .read_exact(&mut moov_buf)
        .map_err(|e| format!("read moov failed: {e}"))?;

    if moov_buf.len() >= 4 && read_be_u32(&moov_buf[0..4]) == 0 {
        // Explicit size32 when relocating a trailing `size32 == 0` (to-EOF) moov before mdat.
        let explicit_size = u32::try_from(moov.size)
            .map_err(|_| "moov exceeds 32-bit size limit".to_string())?;
        moov_buf[0..4].copy_from_slice(&explicit_size.to_be_bytes());
    }

    let hdr = moov.header_size as usize;
    patch_moov_chunk_offsets_in_place(&mut moov_buf[hdr..], moov.size, 0)?;

    let out_file =
        File::create(output_path).map_err(|e| format!("create output MP4 failed: {e}"))?;
    let mut writer = BufWriter::with_capacity(256 * 1024, out_file);
    let mut copy_buf = vec![0u8; 256 * 1024];

    for b in &boxes {
        if b.offset < mdat_off {
            copy_range(&mut in_file, &mut writer, b.offset, b.size, &mut copy_buf)?;
        }
    }
    writer
        .write_all(&moov_buf)
        .map_err(|e| format!("write relocated moov failed: {e}"))?;
    for b in &boxes {
        if b.offset >= mdat_off && b.offset != moov.offset {
            copy_range(&mut in_file, &mut writer, b.offset, b.size, &mut copy_buf)?;
        }
    }
    writer
        .flush()
        .map_err(|e| format!("flush output MP4 failed: {e}"))?;

    Ok(FaststartResult {
        relocated: true,
        already_faststart: false,
    })
}

#[inline]
fn parse_ts_pid(pkt: &[u8]) -> u16 {
    (((pkt[1] & 0x1F) as u16) << 8) | (pkt[2] as u16)
}

#[inline]
fn ts_payload_offset(pkt: &[u8]) -> Option<(usize, bool)> {
    let afc = (pkt[3] >> 4) & 0x03;
    if afc == 0 || afc == 2 {
        return None;
    }
    if afc == 1 {
        return Some((4, false));
    }
    let af_len = pkt[4] as usize;
    let rand = af_len > 0 && (pkt[5] & 0x40) != 0;
    let off = 5 + af_len;
    if off < TS_PACKET_SIZE {
        Some((off, rand))
    } else {
        None
    }
}

fn parse_pat_pmt_pid(pkt: &[u8]) -> Option<u16> {
    let pusi = (pkt[1] & 0x40) != 0;
    if !pusi {
        return None;
    }
    let (off, _) = ts_payload_offset(pkt)?;
    let pay = &pkt[off..];
    if pay.is_empty() {
        return None;
    }
    let ptr = pay[0] as usize;
    let sec_start = 1 + ptr;
    if sec_start + 12 > pay.len() {
        return None;
    }
    let sec = &pay[sec_start..];
    if sec[0] != 0x00 {
        return None;
    }
    let sec_len = (((sec[1] & 0x0F) as usize) << 8) | (sec[2] as usize);
    let sec_end = (3 + sec_len).min(sec.len());
    let mut pos = 8usize;
    while pos + 4 <= sec_end.saturating_sub(4) {
        let prog_num = read_be_u16(&sec[pos..pos + 2]);
        let pid = (((sec[pos + 2] & 0x1F) as u16) << 8) | (sec[pos + 3] as u16);
        if prog_num != 0 {
            return Some(pid);
        }
        pos += 4;
    }
    None
}

fn parse_pmt_video_pid(pkt: &[u8]) -> Option<(u16, bool)> {
    let pusi = (pkt[1] & 0x40) != 0;
    if !pusi {
        return None;
    }
    let (off, _) = ts_payload_offset(pkt)?;
    let pay = &pkt[off..];
    if pay.is_empty() {
        return None;
    }
    let ptr = pay[0] as usize;
    let sec_start = 1 + ptr;
    if sec_start + 12 > pay.len() {
        return None;
    }
    let sec = &pay[sec_start..];
    if sec[0] != 0x02 {
        return None;
    }
    let sec_len = (((sec[1] & 0x0F) as usize) << 8) | (sec[2] as usize);
    let sec_end = (3 + sec_len).min(sec.len());
    let prog_info_len = (((sec[10] & 0x0F) as usize) << 8) | (sec[11] as usize);
    let mut pos = 12 + prog_info_len;
    while pos + 5 <= sec_end.saturating_sub(4) {
        let stream_type = sec[pos];
        let elem_pid = (((sec[pos + 1] & 0x1F) as u16) << 8) | (sec[pos + 2] as u16);
        let es_info_len = (((sec[pos + 3] & 0x0F) as usize) << 8) | (sec[pos + 4] as usize);
        if stream_type == 0x1B {
            return Some((elem_pid, false));
        }
        if stream_type == 0x24 {
            return Some((elem_pid, true));
        }
        pos += 5 + es_info_len;
    }
    None
}

fn parse_pes_pts_and_keyframe(payload: &[u8], is_hevc: bool) -> (Option<u64>, bool) {
    if payload.len() < 9 || payload[0] != 0x00 || payload[1] != 0x00 || payload[2] != 0x01 {
        return (None, false);
    }
    let flags2 = payload[7];
    let hdr_data_len = payload[8] as usize;
    let mut pts: Option<u64> = None;
    if (flags2 & 0x80) != 0 && payload.len() >= 14 && hdr_data_len >= 5 {
        let p = &payload[9..14];
        let val = (((p[0] as u64 & 0x0E) >> 1) << 30)
            | ((p[1] as u64) << 22)
            | (((p[2] as u64 & 0xFE) >> 1) << 15)
            | ((p[3] as u64) << 7)
            | ((p[4] as u64 & 0xFE) >> 1);
        pts = Some(val);
    }

    let es_start = (9 + hdr_data_len).min(payload.len());
    let es = &payload[es_start..];
    let mut is_key = false;
    let mut i = 0usize;
    while i + 3 < es.len() {
        if es[i] == 0x00 && es[i + 1] == 0x00 && es[i + 2] == 0x01 {
            let nal = es[i + 3];
            if is_hevc {
                let ntype = (nal >> 1) & 0x3F;
                if ntype == 19 || ntype == 20 || ntype == 32 {
                    is_key = true;
                    break;
                }
            } else {
                let ntype = nal & 0x1F;
                if ntype == 5 || ntype == 7 {
                    is_key = true;
                    break;
                }
            }
            i += 3;
        } else {
            i += 1;
        }
    }

    (pts, is_key)
}

fn align_ts_start(file: &mut File, file_len: u64) -> Result<u64, String> {
    if file_len < (TS_PACKET_SIZE * 2) as u64 {
        return Err("TS file too small".to_string());
    }
    let probe_len = (TS_PACKET_SIZE * 3).min(file_len as usize);
    let mut probe = vec![0u8; probe_len];
    file.seek(SeekFrom::Start(0))
        .map_err(|e| format!("seek TS start failed: {e}"))?;
    file.read_exact(&mut probe)
        .map_err(|e| format!("read TS probe failed: {e}"))?;

    for i in 0..TS_PACKET_SIZE.min(probe_len) {
        if probe[i] == 0x47
            && i + TS_PACKET_SIZE < probe_len
            && probe[i + TS_PACKET_SIZE] == 0x47
        {
            return Ok(i as u64);
        }
    }
    Err("TS sync byte 0x47 not found".to_string())
}

pub fn slice_ts_clip(
    input_path: &Path,
    output_path: &Path,
    start_sec: f64,
    dur_sec: f64,
) -> Result<SliceTsResult, String> {
    let empty_fail = Ok(SliceTsResult {
        ok: false,
        bytes_written: 0.0,
        packet_count: 0,
        actual_start_sec: 0.0,
        actual_dur_sec: 0.0,
    });

    let mut in_file = match open_read_shared(input_path) {
        Ok(f) => f,
        Err(e) => return Err(format!("open TS input failed: {e}")),
    };
    let file_len = in_file
        .metadata()
        .map_err(|e| format!("stat TS input failed: {e}"))?
        .len();
    let Ok(sync_off) = align_ts_start(&mut in_file, file_len) else {
        return empty_fail;
    };

    in_file
        .seek(SeekFrom::Start(sync_off))
        .map_err(|e| format!("seek TS sync failed: {e}"))?;
    let mut reader = BufReader::with_capacity(256 * 1024, in_file);

    let mut pat_pkt: Option<[u8; TS_PACKET_SIZE]> = None;
    let mut pmt_pid: Option<u16> = None;
    let mut pmt_pkt: Option<[u8; TS_PACKET_SIZE]> = None;
    let mut video_pid: Option<u16> = None;
    let mut is_hevc = false;

    let mut first_pts: Option<u64> = None;
    let mut prev_pts: Option<u64> = None;
    let mut pts_wrap_offset: u64 = 0;

    // (packet_index, rel_sec, is_keyframe)
    let mut keyframes: Vec<(u64, f64)> = Vec::new();
    let mut video_frames: Vec<(u64, f64)> = Vec::new();
    let mut pkt_idx: u64 = 0;
    let mut pkt = [0u8; TS_PACKET_SIZE];

    loop {
        match reader.read_exact(&mut pkt) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(format!("read TS packet failed: {e}")),
        }
        if pkt[0] != 0x47 {
            pkt_idx += 1;
            continue;
        }
        let pid = parse_ts_pid(&pkt);
        if pid == 0x0000 {
            if let Some(found_pmt) = parse_pat_pmt_pid(&pkt) {
                pat_pkt = Some(pkt);
                if pmt_pid.is_none() {
                    pmt_pid = Some(found_pmt);
                }
            }
        } else if Some(pid) == pmt_pid {
            if let Some((vpid, hevc)) = parse_pmt_video_pid(&pkt) {
                pmt_pkt = Some(pkt);
                if video_pid.is_none() {
                    video_pid = Some(vpid);
                    is_hevc = hevc;
                }
            }
        } else if Some(pid) == video_pid && (pkt[1] & 0x40) != 0 {
            if let Some((off, rand)) = ts_payload_offset(&pkt) {
                let (pts_opt, nal_key) = parse_pes_pts_and_keyframe(&pkt[off..], is_hevc);
                if let Some(raw_pts) = pts_opt {
                    if let Some(prev) = prev_pts {
                        if raw_pts + (PTS_WRAP / 2) < prev {
                            pts_wrap_offset = pts_wrap_offset.saturating_add(PTS_WRAP);
                        }
                    }
                    prev_pts = Some(raw_pts);
                    let unwrapped = raw_pts.saturating_add(pts_wrap_offset);
                    let base = *first_pts.get_or_insert(unwrapped);
                    let rel_sec = unwrapped.saturating_sub(base) as f64 / 90_000.0;
                    video_frames.push((pkt_idx, rel_sec));
                    if rand || nal_key {
                        keyframes.push((pkt_idx, rel_sec));
                    }
                }
            }
        }
        pkt_idx += 1;
    }

    let (Some(pat), Some(pmt)) = (pat_pkt, pmt_pkt) else {
        return empty_fail;
    };
    if keyframes.is_empty() || video_frames.is_empty() {
        return empty_fail;
    }

    let safe_start = if start_sec.is_finite() && start_sec > 0.0 {
        start_sec
    } else {
        0.0
    };
    let safe_dur = if dur_sec.is_finite() && dur_sec > 0.0 {
        dur_sec
    } else {
        30.0
    };

    let mut chosen_kf = keyframes[0];
    for &kf in &keyframes {
        if kf.1 <= safe_start {
            chosen_kf = kf;
        } else {
            break;
        }
    }

    let target_end = safe_start + safe_dur;
    let end_pkt_idx = video_frames
        .iter()
        .find(|&&(idx, t)| idx > chosen_kf.0 && t >= target_end)
        .map(|&(idx, _)| idx)
        .unwrap_or(pkt_idx);
    let last_t = video_frames
        .iter()
        .rev()
        .find(|&&(idx, _)| idx <= end_pkt_idx)
        .map(|&(_, t)| t)
        .unwrap_or(chosen_kf.1);

    let mut copy_in = reader.into_inner();
    copy_in
        .seek(SeekFrom::Start(
            sync_off + chosen_kf.0 * (TS_PACKET_SIZE as u64),
        ))
        .map_err(|e| format!("seek slice start failed: {e}"))?;
    let mut slice_reader = BufReader::with_capacity(256 * 1024, copy_in);

    let mut cleanup_guard = RemoveOnDrop::new(output_path);
    let out_file =
        File::create(output_path).map_err(|e| format!("create TS clip failed: {e}"))?;
    let mut writer = BufWriter::with_capacity(256 * 1024, out_file);
    writer
        .write_all(&pat)
        .map_err(|e| format!("write PAT failed: {e}"))?;
    writer
        .write_all(&pmt)
        .map_err(|e| format!("write PMT failed: {e}"))?;

    let mut written_pkts: u32 = 2;
    let to_copy = end_pkt_idx.saturating_sub(chosen_kf.0);
    for _ in 0..to_copy {
        match slice_reader.read_exact(&mut pkt) {
            Ok(()) => {
                writer
                    .write_all(&pkt)
                    .map_err(|e| format!("write TS slice pkt failed: {e}"))?;
                written_pkts = written_pkts.saturating_add(1);
            }
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(format!("read TS slice pkt failed: {e}")),
        }
    }
    writer
        .flush()
        .map_err(|e| format!("flush TS clip failed: {e}"))?;

    if written_pkts <= 2 {
        return empty_fail;
    }

    cleanup_guard.disarm();
    Ok(SliceTsResult {
        ok: true,
        bytes_written: (written_pkts as f64) * (TS_PACKET_SIZE as f64),
        packet_count: written_pkts,
        actual_start_sec: chosen_kf.1,
        actual_dur_sec: (last_t - chosen_kf.1).max(0.0),
    })
}

struct RemoveOnDrop {
    path: std::path::PathBuf,
    armed: bool,
}

impl RemoveOnDrop {
    fn new(path: impl Into<std::path::PathBuf>) -> Self {
        Self {
            path: path.into(),
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(label: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("tlr_media_test_{label}_{nanos}"));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn box_wrap(fourcc: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + body.len());
        out.extend_from_slice(&((8 + body.len()) as u32).to_be_bytes());
        out.extend_from_slice(fourcc);
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn probes_and_relocates_synthetic_mp4_and_rejects_fmp4() {
        let dir = make_temp_dir("mp4");
        let in_mp4 = dir.join("slow.mp4");
        let out_mp4 = dir.join("fast.mp4");

        let ftyp = box_wrap(b"ftyp", b"isom\x00\x00\x02\x00isom");
        let mdat_body = vec![0xABu8; 256];
        let mdat = box_wrap(b"mdat", &mdat_body);
        let orig_chunk_off = (ftyp.len() + 8) as u32;

        // Build minimal moov with mvhd (10s @ timescale=1000) + 1 video trak (avc1 720x1280 @ 30fps, stco=[orig_chunk_off])
        let mut mvhd_body = vec![0u8; 100];
        mvhd_body[12..16].copy_from_slice(&1000u32.to_be_bytes());
        mvhd_body[16..20].copy_from_slice(&10000u32.to_be_bytes());
        let mvhd = box_wrap(b"mvhd", &mvhd_body);

        let mut tkhd_body = vec![0u8; 84];
        tkhd_body[76..80].copy_from_slice(&(720u32 << 16).to_be_bytes());
        tkhd_body[80..84].copy_from_slice(&(1280u32 << 16).to_be_bytes());
        let tkhd = box_wrap(b"tkhd", &tkhd_body);

        let mut mdhd_body = vec![0u8; 24];
        mdhd_body[12..16].copy_from_slice(&30000u32.to_be_bytes());
        mdhd_body[16..20].copy_from_slice(&300000u32.to_be_bytes());
        let mdhd = box_wrap(b"mdhd", &mdhd_body);

        let mut hdlr_body = vec![0u8; 24];
        hdlr_body[8..12].copy_from_slice(b"vide");
        let hdlr = box_wrap(b"hdlr", &hdlr_body);

        let mut stsd_body = vec![0u8; 8 + 40];
        stsd_body[4..8].copy_from_slice(&1u32.to_be_bytes());
        stsd_body[8..12].copy_from_slice(&40u32.to_be_bytes());
        stsd_body[12..16].copy_from_slice(b"avc1");
        stsd_body[8 + 32..8 + 34].copy_from_slice(&720u16.to_be_bytes());
        stsd_body[8 + 34..8 + 36].copy_from_slice(&1280u16.to_be_bytes());
        let stsd = box_wrap(b"stsd", &stsd_body);

        let mut stts_body = vec![0u8; 16];
        stts_body[4..8].copy_from_slice(&1u32.to_be_bytes());
        stts_body[8..12].copy_from_slice(&300u32.to_be_bytes());
        stts_body[12..16].copy_from_slice(&1000u32.to_be_bytes());
        let stts = box_wrap(b"stts", &stts_body);

        let mut stco_body = vec![0u8; 12];
        stco_body[4..8].copy_from_slice(&1u32.to_be_bytes());
        stco_body[8..12].copy_from_slice(&orig_chunk_off.to_be_bytes());
        let stco = box_wrap(b"stco", &stco_body);

        let mut stbl_body = Vec::new();
        stbl_body.extend_from_slice(&stsd);
        stbl_body.extend_from_slice(&stts);
        stbl_body.extend_from_slice(&stco);
        let stbl = box_wrap(b"stbl", &stbl_body);
        let minf = box_wrap(b"minf", &stbl);
        let mut mdia_body = Vec::new();
        mdia_body.extend_from_slice(&mdhd);
        mdia_body.extend_from_slice(&hdlr);
        mdia_body.extend_from_slice(&minf);
        let mdia = box_wrap(b"mdia", &mdia_body);
        let mut trak_body = Vec::new();
        trak_body.extend_from_slice(&tkhd);
        trak_body.extend_from_slice(&mdia);
        let trak = box_wrap(b"trak", &trak_body);
        let mut moov_body = Vec::new();
        moov_body.extend_from_slice(&mvhd);
        moov_body.extend_from_slice(&trak);
        let moov = box_wrap(b"moov", &moov_body);

        let mut slow_bytes = Vec::new();
        slow_bytes.extend_from_slice(&ftyp);
        slow_bytes.extend_from_slice(&mdat);
        slow_bytes.extend_from_slice(&moov);
        std::fs::write(&in_mp4, &slow_bytes).unwrap();

        let p1 = probe_mp4(&in_mp4).unwrap();
        assert_eq!(p1.duration_sec, Some(10.0));
        assert_eq!(p1.width, Some(720));
        assert_eq!(p1.height, Some(1280));
        assert_eq!(p1.fps, Some(30));
        assert_eq!(p1.vcodec.as_deref(), Some("h264"));
        assert!(!p1.is_faststart);

        let reloc = faststart_mp4(&in_mp4, &out_mp4).unwrap();
        assert_eq!(
            reloc,
            FaststartResult {
                relocated: true,
                already_faststart: false
            }
        );

        let p2 = probe_mp4(&out_mp4).unwrap();
        assert!(p2.is_faststart);
        assert_eq!(p2.vcodec.as_deref(), Some("h264"));

        // Verify stco was patched by +moov.len()
        let out_raw = std::fs::read(&out_mp4).unwrap();
        let expected_patched = orig_chunk_off + (moov.len() as u32);
        assert!(out_raw
            .windows(4)
            .any(|w| w == expected_patched.to_be_bytes()));

        // Re-running faststart on fast.mp4 reports already_faststart
        let noop = faststart_mp4(&out_mp4, &dir.join("noop.mp4")).unwrap();
        assert_eq!(
            noop,
            FaststartResult {
                relocated: false,
                already_faststart: true
            }
        );

        // Fragmented MP4 with moof returns None / Err
        let fmp4 = dir.join("frag.mp4");
        let mut frag_bytes = slow_bytes.clone();
        frag_bytes.extend_from_slice(&box_wrap(b"moof", &[0u8; 16]));
        std::fs::write(&fmp4, &frag_bytes).unwrap();
        assert!(probe_mp4(&fmp4).is_none());
        assert!(faststart_mp4(&fmp4, &dir.join("frag_out.mp4")).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn slices_synthetic_mpeg_ts_at_keyframe() {
        let dir = make_temp_dir("ts");
        let in_ts = dir.join("stream.ts");
        let out_ts = dir.join("clip.ts");

        let make_pkt = |pid: u16, pusi: bool, af_rand: bool, payload: &[u8]| -> [u8; 188] {
            let mut pkt = [0xFFu8; 188];
            pkt[0] = 0x47;
            pkt[1] = (if pusi { 0x40 } else { 0x00 }) | (((pid >> 8) & 0x1F) as u8);
            pkt[2] = (pid & 0xFF) as u8;
            if af_rand {
                pkt[3] = 0x30; // af + payload
                pkt[4] = 1; // af len
                pkt[5] = 0x40; // random_access_indicator
                let end = (6 + payload.len()).min(188);
                pkt[6..end].copy_from_slice(&payload[..end - 6]);
            } else {
                pkt[3] = 0x10;
                let end = (4 + payload.len()).min(188);
                pkt[4..end].copy_from_slice(&payload[..end - 4]);
            }
            pkt
        };

        let encode_pts = |pts: u64| -> [u8; 5] {
            [
                (0x21 | (((pts >> 30) & 0x07) << 1)) as u8,
                ((pts >> 22) & 0xFF) as u8,
                (0x01 | (((pts >> 15) & 0x7F) << 1)) as u8,
                ((pts >> 7) & 0xFF) as u8,
                (0x01 | ((pts & 0x7F) << 1)) as u8,
            ]
        };

        let pat_payload = [
            0x00, // pointer
            0x00, 0xB0, 0x0D, 0x00, 0x01, 0xC1, 0x00, 0x00, // PAT header
            0x00, 0x01, 0xEF, 0xFF, // program 1 -> PMT PID 0x0FFF
            0x00, 0x00, 0x00, 0x00, // CRC placeholder
        ];
        let pmt_payload = [
            0x00, // pointer
            0x02, 0xB0, 0x12, 0x00, 0x01, 0xC1, 0x00, 0x00, // PMT header
            0xE1, 0x00, 0xF0, 0x00, // PCR PID, prog_info_len = 0
            0x1B, 0xE1, 0x00, 0xF0, 0x00, // H.264 PID 0x0100
            0x00, 0x00, 0x00, 0x00, // CRC placeholder
        ];

        let mut raw = Vec::new();
        raw.extend_from_slice(&make_pkt(0x0000, true, false, &pat_payload));
        raw.extend_from_slice(&make_pkt(0x0FFF, true, false, &pmt_payload));

        // Write video keyframes every 2 seconds for 10 seconds
        for sec in (0..=10).step_by(2) {
            let pts_bytes = encode_pts((sec as u64) * 90_000);
            let mut pes = vec![0x00, 0x00, 0x01, 0xE0, 0x00, 0x00, 0x80, 0x80, 0x05];
            pes.extend_from_slice(&pts_bytes);
            pes.extend_from_slice(&[0x00, 0x00, 0x01, 0x65]); // H.264 IDR
            raw.extend_from_slice(&make_pkt(0x0100, true, true, &pes));
        }
        std::fs::write(&in_ts, &raw).unwrap();

        let res = slice_ts_clip(&in_ts, &out_ts, 4.0, 4.0).unwrap();
        assert!(res.ok);
        assert!(res.actual_start_sec <= 4.0);
        assert!(res.packet_count >= 4);
        assert!(std::fs::metadata(&out_ts).unwrap().len() >= 4 * 188);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn faststart_handles_depth_limit_size0_moov_and_mdat_after_moov() {
        let dir = make_temp_dir("mp4_edge");
        // 1. Deeply nested trak boxes fail cleanly instead of overflowing stack
        let mut nested = vec![0u8; 8];
        for _ in 0..24 {
            nested = box_wrap(b"trak", &nested);
        }
        assert!(patch_moov_chunk_offsets_in_place(&mut nested, 100, 0).is_err());

        // 2. Trailing moov with size32 == 0 gets explicit size header after relocation
        let ftyp = box_wrap(b"ftyp", b"isom\0\0\x02\0isomiso2");
        let mdat = box_wrap(b"mdat", &[0xAAu8; 64]);
        let mut stco_body = vec![0u8; 12];
        stco_body[4..8].copy_from_slice(&1u32.to_be_bytes());
        stco_body[8..12].copy_from_slice(&((ftyp.len() + 8) as u32).to_be_bytes());
        let stbl = box_wrap(b"stbl", &box_wrap(b"stco", &stco_body));
        let mut moov_eof = box_wrap(b"moov", &stbl);
        moov_eof[0..4].copy_from_slice(&0u32.to_be_bytes());

        let in_eof = dir.join("eof_moov.mp4");
        let out_eof = dir.join("eof_moov_fast.mp4");
        let mut eof_bytes = Vec::new();
        eof_bytes.extend_from_slice(&ftyp);
        eof_bytes.extend_from_slice(&mdat);
        eof_bytes.extend_from_slice(&moov_eof);
        std::fs::write(&in_eof, &eof_bytes).unwrap();
        let res = faststart_mp4(&in_eof, &out_eof).unwrap();
        assert!(res.relocated);
        let out_bytes = std::fs::read(&out_eof).unwrap();
        let relocated_moov_size = read_be_u32(&out_bytes[ftyp.len()..ftyp.len() + 4]) as usize;
        assert_eq!(relocated_moov_size, moov_eof.len());

        // 3. MP4 with mdat after moov is rejected so caller falls back to ffmpeg
        let in_multi = dir.join("multi_mdat.mp4");
        let mut multi_bytes = Vec::new();
        multi_bytes.extend_from_slice(&ftyp);
        multi_bytes.extend_from_slice(&mdat);
        multi_bytes.extend_from_slice(&box_wrap(b"moov", &stbl));
        multi_bytes.extend_from_slice(&mdat);
        std::fs::write(&in_multi, &multi_bytes).unwrap();
        assert!(faststart_mp4(&in_multi, &dir.join("multi_out.mp4")).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_on_drop_cleans_up_partial_376_byte_file_after_writer_drop() {
        let dir = make_temp_dir("ts_cleanup");
        let out_ts = dir.join("partial_clip.ts");

        // Guard declared BEFORE File/BufWriter so Windows closes the handle before remove_file runs
        {
            let _cleanup_guard = RemoveOnDrop::new(&out_ts);
            let f = File::create(&out_ts).unwrap();
            let mut w = BufWriter::new(f);
            w.write_all(&[0x47u8; TS_PACKET_SIZE * 2]).unwrap();
            w.flush().unwrap();
            assert!(out_ts.exists());
        }
        assert!(
            !out_ts.exists(),
            "armed RemoveOnDrop must remove partial 376-byte file after BufWriter drops"
        );

        // Disarmed guard preserves completed output
        {
            let mut cleanup_guard = RemoveOnDrop::new(&out_ts);
            let f = File::create(&out_ts).unwrap();
            let mut w = BufWriter::new(f);
            w.write_all(&[0x47u8; TS_PACKET_SIZE * 3]).unwrap();
            w.flush().unwrap();
            cleanup_guard.disarm();
        }
        assert!(out_ts.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
