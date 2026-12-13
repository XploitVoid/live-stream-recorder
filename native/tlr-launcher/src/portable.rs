// native/tlr-launcher/src/portable.rs — Single-file portable self-extractor (TLRPACK1 ZIP & TLRPACK2 tar+zstd).

use sha2::{Digest, Sha256};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode};
use std::thread;
use std::time::{Duration, SystemTime};

pub(crate) const MAGIC_ZIP: &[u8; 8] = b"TLRPACK1";
pub(crate) const MAGIC_TAR_ZST: &[u8; 8] = b"TLRPACK2";
pub(crate) const TRAILER_SIZE: usize = 56;
const READY_FILE_NAME: &str = ".ready";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PayloadFormat {
    Zip,
    TarZstd,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PortableTrailer {
    pub offset: u64,
    pub length: u64,
    pub sha256: [u8; 32],
    pub format: PayloadFormat,
}

impl PortableTrailer {
    pub(crate) fn hash_hex(&self) -> String {
        let mut out = String::with_capacity(64);
        for b in &self.sha256 {
            use std::fmt::Write as _;
            let _ = write!(out, "{b:02x}");
        }
        out
    }
}

pub(crate) fn read_trailer(exe_path: &Path) -> Result<Option<PortableTrailer>, String> {
    let mut file =
        File::open(exe_path).map_err(|e| format!("Failed opening executable: {e}"))?;
    let file_len = file
        .metadata()
        .map_err(|e| format!("Failed reading executable size: {e}"))?
        .len();
    if file_len < TRAILER_SIZE as u64 {
        return Ok(None);
    }

    file.seek(SeekFrom::End(-(TRAILER_SIZE as i64)))
        .map_err(|e| format!("Failed seeking to portable trailer: {e}"))?;
    let mut trailer = [0u8; TRAILER_SIZE];
    file.read_exact(&mut trailer)
        .map_err(|e| format!("Failed reading portable payload trailer: {e}"))?;

    let magic = &trailer[48..56];
    let format = if magic == MAGIC_TAR_ZST {
        PayloadFormat::TarZstd
    } else if magic == MAGIC_ZIP {
        PayloadFormat::Zip
    } else {
        return Ok(None);
    };

    let raw_offset = i64::from_le_bytes(trailer[0..8].try_into().unwrap());
    let raw_length = i64::from_le_bytes(trailer[8..16].try_into().unwrap());
    if raw_offset <= 0 || raw_length <= 0 {
        return Err("Corrupted portable payload trailer bounds.".to_string());
    }
    let offset = raw_offset as u64;
    let length = raw_length as u64;
    let expected_end = file_len - TRAILER_SIZE as u64;
    if offset.checked_add(length) != Some(expected_end) {
        return Err("Corrupted portable payload trailer bounds.".to_string());
    }

    let mut sha256 = [0u8; 32];
    sha256.copy_from_slice(&trailer[16..48]);

    Ok(Some(PortableTrailer {
        offset,
        length,
        sha256,
        format,
    }))
}

fn verify_payload_sha256(file: &mut File, trailer: &PortableTrailer) -> Result<(), String> {
    file.seek(SeekFrom::Start(trailer.offset))
        .map_err(|e| format!("Failed seeking to portable payload: {e}"))?;

    let mut hasher = Sha256::new();
    let mut remaining = trailer.length;
    let mut buf = [0u8; 64 * 1024];
    while remaining > 0 {
        let to_read = remaining.min(buf.len() as u64) as usize;
        let n = file
            .read(&mut buf[..to_read])
            .map_err(|e| format!("Failed reading portable payload: {e}"))?;
        if n == 0 {
            return Err(
                "Unexpected end of file while verifying portable payload.".to_string(),
            );
        }
        hasher.update(&buf[..n]);
        remaining -= n as u64;
    }

    let actual = hasher.finalize();
    let diff = actual
        .iter()
        .zip(trailer.sha256.iter())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b));
    if diff != 0 {
        return Err("Portable payload integrity check failed (SHA-256 mismatch).".to_string());
    }
    Ok(())
}

fn resolve_safe_extract_path(temp_dir: &Path, raw_rel: &str) -> Result<Option<PathBuf>, String> {
    if raw_rel.contains('\0') {
        return Err(format!("Refusing entry with NUL byte: {raw_rel}"));
    }
    let normalized = raw_rel.replace('\\', "/");
    let trimmed = normalized.trim_start_matches('/');
    if trimmed.is_empty() {
        return Ok(None);
    }
    let mut dest = temp_dir.to_path_buf();
    let mut seg_count = 0usize;
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." || (seg_count == 0 && seg.contains(':')) {
            return Err(format!(
                "Refusing archive entry outside target directory: {raw_rel}"
            ));
        }
        dest.push(seg);
        seg_count += 1;
    }
    if seg_count == 0 {
        return Ok(None);
    }
    Ok(Some(dest))
}

fn extract_tar_zstd(
    file: &mut File,
    trailer: &PortableTrailer,
    temp_dir: &Path,
    hash_hex: &str,
) -> Result<(), String> {
    file.seek(SeekFrom::Start(trailer.offset))
        .map_err(|e| format!("Failed seeking to zstd payload: {e}"))?;
    let limited = BufReader::with_capacity(64 * 1024, file.take(trailer.length));
    let decoder = ruzstd::StreamingDecoder::new(limited)
        .map_err(|e| format!("Failed initializing zstd decoder: {e}"))?;
    let mut archive = tar::Archive::new(decoder);

    let entries = archive
        .entries()
        .map_err(|e| format!("Failed reading tar stream: {e}"))?;
    for entry_res in entries {
        let mut entry = entry_res.map_err(|e| format!("Corrupt tar entry: {e}"))?;
        let etype = entry.header().entry_type();
        if etype.is_symlink() || etype.is_hard_link() {
            let p = entry
                .path()
                .map(|v| v.to_string_lossy().into_owned())
                .unwrap_or_default();
            return Err(format!("Refusing symlink/hardlink in portable payload: {p}"));
        }
        let raw_rel = entry
            .path()
            .map_err(|e| format!("Invalid tar entry path: {e}"))?
            .to_string_lossy()
            .into_owned();
        let Some(dest_path) = resolve_safe_extract_path(temp_dir, &raw_rel)? else {
            continue;
        };

        if etype.is_dir() {
            fs::create_dir_all(&dest_path)
                .map_err(|e| format!("Failed creating dir {}: {e}", dest_path.display()))?;
            continue;
        }
        if etype.is_file() {
            if let Some(parent) = dest_path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("Failed creating parent dir: {e}"))?;
            }
            let mut out = File::create(&dest_path)
                .map_err(|e| format!("Failed creating file {}: {e}", dest_path.display()))?;
            io::copy(&mut entry, &mut out)
                .map_err(|e| format!("Failed writing file {}: {e}", dest_path.display()))?;
        }
    }

    fs::write(temp_dir.join(READY_FILE_NAME), hash_hex.as_bytes())
        .map_err(|e| format!("Failed writing ready marker: {e}"))?;
    Ok(())
}

struct SubFile<'a> {
    file: &'a mut File,
    offset: u64,
    length: u64,
    pos: u64,
}

impl<'a> Read for SubFile<'a> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.length || buf.is_empty() {
            return Ok(0);
        }
        let remaining = self.length - self.pos;
        let to_read = buf.len().min(remaining as usize);
        self.file.seek(SeekFrom::Start(self.offset + self.pos))?;
        let n = self.file.read(&mut buf[..to_read])?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl<'a> Seek for SubFile<'a> {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let next: i128 = match style {
            SeekFrom::Start(v) => v as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
            SeekFrom::End(d) => self.length as i128 + d as i128,
        };
        if next < 0 || next > self.length as i128 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Attempted to seek outside SubFile bounds",
            ));
        }
        self.pos = next as u64;
        Ok(self.pos)
    }
}

fn extract_zip(
    file: &mut File,
    trailer: &PortableTrailer,
    temp_dir: &Path,
    hash_hex: &str,
) -> Result<(), String> {
    let sub = SubFile {
        file,
        offset: trailer.offset,
        length: trailer.length,
        pos: 0,
    };
    let mut archive =
        zip::ZipArchive::new(sub).map_err(|e| format!("Failed opening portable zip: {e}"))?;

    for idx in 0..archive.len() {
        let mut entry = archive
            .by_index(idx)
            .map_err(|e| format!("Failed reading zip entry #{idx}: {e}"))?;
        let raw_name = entry.name().to_string();
        if entry.is_symlink() {
            return Err(format!(
                "Refusing symlink in portable zip payload: {raw_name}"
            ));
        }
        let Some(dest_path) = resolve_safe_extract_path(temp_dir, &raw_name)? else {
            continue;
        };
        if entry.is_dir() || raw_name.ends_with('/') || raw_name.ends_with('\\') {
            fs::create_dir_all(&dest_path)
                .map_err(|e| format!("Failed creating dir {}: {e}", dest_path.display()))?;
            continue;
        }
        if let Some(parent) = dest_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed creating parent dir: {e}"))?;
        }
        let mut out = File::create(&dest_path)
            .map_err(|e| format!("Failed creating file {}: {e}", dest_path.display()))?;
        io::copy(&mut entry, &mut out)
            .map_err(|e| format!("Failed writing file {}: {e}", dest_path.display()))?;
    }

    fs::write(temp_dir.join(READY_FILE_NAME), hash_hex.as_bytes())
        .map_err(|e| format!("Failed writing ready marker: {e}"))?;
    Ok(())
}

fn is_cache_ready(cache_dir: &Path, expected_hash_hex: &str) -> bool {
    let ready_path = cache_dir.join(READY_FILE_NAME);
    let node_exe = cache_dir.join("runtime").join("node.exe");
    let launcher_js = cache_dir.join("app").join("launcher.js");
    if !ready_path.is_file() || !node_exe.is_file() || !launcher_js.is_file() {
        return false;
    }
    fs::read_to_string(ready_path)
        .map(|s| s.trim().eq_ignore_ascii_case(expected_hash_hex))
        .unwrap_or(false)
}

fn delete_dir_with_retry(path: &Path, max_attempts: usize, delay_ms: u64) -> Result<(), String> {
    for attempt in 1..=max_attempts {
        if !path.exists() {
            return Ok(());
        }
        match fs::remove_dir_all(path) {
            Ok(()) => return Ok(()),
            Err(e) if attempt == max_attempts => {
                return Err(format!("Failed deleting {}: {e}", path.display()));
            }
            Err(_) => thread::sleep(Duration::from_millis(delay_ms)),
        }
    }
    Ok(())
}

fn rename_dir_with_retry(
    src: &Path,
    dst: &Path,
    max_attempts: usize,
    delay_ms: u64,
) -> Result<(), String> {
    for attempt in 1..=max_attempts {
        match fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(e) if attempt == max_attempts => {
                return Err(format!(
                    "Failed renaming {} -> {}: {e}",
                    src.display(),
                    dst.display()
                ));
            }
            Err(_) => thread::sleep(Duration::from_millis(delay_ms)),
        }
    }
    Ok(())
}

fn cleanup_old_cache_dirs(cache_base: &Path, current_cache_dir: &Path) {
    let Ok(entries) = fs::read_dir(cache_base) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let p = entry.path();
        if p == current_cache_dir || !p.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !name_str.starts_with("r-") {
            continue;
        }
        if name_str.contains(".extract-") {
            if let Ok(meta) = entry.metadata() {
                if let Ok(mtime) = meta.modified() {
                    if now
                        .duration_since(mtime)
                        .map(|d| d < Duration::from_secs(600))
                        .unwrap_or(true)
                    {
                        continue;
                    }
                }
            }
        }
        let _ = fs::remove_dir_all(p);
    }
}

#[cfg(windows)]
struct ExtractLock {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl ExtractLock {
    fn acquire(_cache_base: &Path, key16: &str) -> Self {
        use std::ptr::null_mut;
        use windows_sys::Win32::System::Threading::{
            CreateMutexW, WaitForSingleObject, INFINITE,
        };
        let wide: Vec<u16> = format!("Local\\TikTokLiveRecorder-Extract-{key16}")
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            let h = CreateMutexW(null_mut(), 0, wide.as_ptr());
            if !h.is_null() {
                let _ = WaitForSingleObject(h, INFINITE);
            }
            Self { handle: h }
        }
    }
}

#[cfg(windows)]
impl Drop for ExtractLock {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                let _ = windows_sys::Win32::System::Threading::ReleaseMutex(self.handle);
                let _ = windows_sys::Win32::Foundation::CloseHandle(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

#[cfg(not(windows))]
struct ExtractLock {
    lock_path: PathBuf,
    owned: bool,
}

#[cfg(not(windows))]
impl ExtractLock {
    fn acquire(cache_base: &Path, key16: &str) -> Self {
        let lock_path = cache_base.join(format!(".extract-{key16}.lock"));
        for _ in 0..200 {
            if OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock_path)
                .is_ok()
            {
                return Self {
                    lock_path,
                    owned: true,
                };
            }
            thread::sleep(Duration::from_millis(50));
        }
        Self {
            lock_path,
            owned: false,
        }
    }
}

#[cfg(not(windows))]
impl Drop for ExtractLock {
    fn drop(&mut self) {
        if self.owned {
            let _ = fs::remove_file(&self.lock_path);
        }
    }
}

fn ensure_extracted(
    exe_path: &Path,
    trailer: &PortableTrailer,
    hash_hex: &str,
    cache_base: &Path,
    cache_dir: &Path,
) -> Result<(), String> {
    fs::create_dir_all(cache_base)
        .map_err(|e| format!("Failed creating cache dir {}: {e}", cache_base.display()))?;
    let _lock = ExtractLock::acquire(cache_base, &hash_hex[..16]);

    if is_cache_ready(cache_dir, hash_hex) {
        return Ok(());
    }

    println!("[portable] First-time setup: verifying and unpacking runtime (one-time)...");
    let temp_dir_name = format!(
        "{}.extract-{}",
        cache_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("r-cache"),
        std::process::id()
    );
    let temp_dir = cache_base.join(temp_dir_name);

    if temp_dir.exists() {
        delete_dir_with_retry(&temp_dir, 10, 150)?;
    }
    fs::create_dir_all(&temp_dir)
        .map_err(|e| format!("Failed creating temp extract dir: {e}"))?;

    let extract_res = (|| -> Result<(), String> {
        let mut exe_file =
            File::open(exe_path).map_err(|e| format!("Failed opening executable: {e}"))?;
        verify_payload_sha256(&mut exe_file, trailer)?;
        match trailer.format {
            PayloadFormat::TarZstd => {
                extract_tar_zstd(&mut exe_file, trailer, &temp_dir, hash_hex)?;
            }
            PayloadFormat::Zip => {
                extract_zip(&mut exe_file, trailer, &temp_dir, hash_hex)?;
            }
        }
        if cache_dir.exists() {
            delete_dir_with_retry(cache_dir, 10, 200)?;
        }
        rename_dir_with_retry(&temp_dir, cache_dir, 20, 250)?;
        cleanup_old_cache_dirs(cache_base, cache_dir);
        println!("[portable] Setup complete. Starting TikTok LIVE Recorder...");
        Ok(())
    })();

    if extract_res.is_err() && temp_dir.exists() {
        let _ = fs::remove_dir_all(&temp_dir);
    }
    extract_res
}

fn local_app_data_base() -> PathBuf {
    env::var("LOCALAPPDATA")
        .ok()
        .map(|s| PathBuf::from(s.trim()))
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| env::temp_dir().join("TikTokLiveRecorder"))
}

fn resolve_portable_data_dir(exe_dir: &Path) -> Result<PathBuf, String> {
    let exe_str = exe_dir.to_string_lossy();
    if exe_str.starts_with("\\\\") {
        let unc_fallback = local_app_data_base()
            .join("TikTokLiveRecorder")
            .join("data");
        fs::create_dir_all(&unc_fallback)
            .map_err(|e| format!("Failed creating data dir {}: {e}", unc_fallback.display()))?;
        println!(
            "[portable] Running from network share; storing data locally in: {}",
            unc_fallback.display()
        );
        return Ok(unc_fallback);
    }

    let preferred = exe_dir.join("TikTokLiveRecorder-Data");
    let probe = preferred.join(format!(".tlr_probe_{}", std::process::id()));
    if fs::create_dir_all(&preferred).is_ok()
        && OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&probe)
            .and_then(|mut f| f.write_all(b"ok"))
            .is_ok()
    {
        let _ = fs::remove_file(&probe);
        return Ok(preferred);
    }

    let fallback = local_app_data_base()
        .join("TikTokLiveRecorder")
        .join("data");
    fs::create_dir_all(&fallback)
        .map_err(|e| format!("Failed creating fallback data dir {}: {e}", fallback.display()))?;
    println!(
        "[portable] Folder beside EXE is read-only; storing data in: {}",
        fallback.display()
    );
    Ok(fallback)
}

#[cfg(windows)]
pub(crate) struct ChildProcessJob {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl ChildProcessJob {
    pub(crate) fn try_create() -> Option<Self> {
        use std::mem::{size_of, zeroed};
        use std::ptr::null_mut;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        unsafe {
            let h = CreateJobObjectW(null_mut(), null_mut());
            if h.is_null() {
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                h,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                let _ = CloseHandle(h);
                return None;
            }
            Some(Self { handle: h })
        }
    }

    pub(crate) fn try_assign(&self, child: &Child) -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        if self.handle.is_null() {
            return false;
        }
        unsafe { AssignProcessToJobObject(self.handle, child.as_raw_handle() as HANDLE) != 0 }
    }
}

#[cfg(windows)]
impl Drop for ChildProcessJob {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                let _ = windows_sys::Win32::Foundation::CloseHandle(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

fn run_portable_mode(exe_path: &Path, trailer: &PortableTrailer) -> Result<ExitCode, String> {
    let hash_hex = trailer.hash_hex();
    let cache_base = env::var("TLR_CACHE_DIR")
        .ok()
        .map(|s| PathBuf::from(s.trim()))
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| {
            local_app_data_base()
                .join("TikTokLiveRecorder")
                .join("runtime")
        });
    let cache_dir = cache_base.join(format!("r-{}", &hash_hex[..16]));

    if !is_cache_ready(&cache_dir, &hash_hex) {
        ensure_extracted(exe_path, trailer, &hash_hex, &cache_base, &cache_dir)?;
    }

    let cached_node_exe = cache_dir.join("runtime").join("node.exe");
    let app_dir = cache_dir.join("app");
    let launcher_js = app_dir.join("launcher.js");
    if !cached_node_exe.is_file() || !launcher_js.is_file() {
        return Err(
            "Cached portable runtime is incomplete (missing node.exe or launcher.js).".to_string(),
        );
    }

    let node_bin = env::var("TLR_NODE_BIN")
        .ok()
        .map(|s| PathBuf::from(s.trim()))
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(cached_node_exe);

    let exe_dir = exe_path
        .parent()
        .ok_or_else(|| "Failed resolving executable directory.".to_string())?;

    let mut cmd = Command::new(&node_bin);
    cmd.arg("--max-http-header-size=65536")
        .arg(&launcher_js)
        .args(env::args_os().skip(1))
        .current_dir(&app_dir)
        .env("TLR_PORTABLE_EXE", exe_path);

    let existing_data_dir = env::var("TLR_DATA_DIR")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if existing_data_dir.is_none() {
        let data_dir = resolve_portable_data_dir(exe_dir)?;
        cmd.env("TLR_DATA_DIR", data_dir);
    }

    #[cfg(windows)]
    let job = ChildProcessJob::try_create();

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed starting bundled Node.js runtime: {e}"))?;

    #[cfg(windows)]
    if let Some(ref j) = job {
        j.try_assign(&child);
    }

    let status = child
        .wait()
        .map_err(|e| format!("Failed waiting for bundled Node.js runtime: {e}"))?;
    let code = status.code().unwrap_or(1).clamp(0, 255) as u8;
    Ok(ExitCode::from(code))
}

pub(crate) fn maybe_run_portable() -> Option<ExitCode> {
    let exe_path = env::current_exe().ok()?;
    match read_trailer(&exe_path) {
        Ok(None) => None,
        Ok(Some(trailer)) => match run_portable_mode(&exe_path, &trailer) {
            Ok(code) => Some(code),
            Err(msg) => {
                eprintln!("[portable] ERROR: {msg}");
                Some(ExitCode::from(1))
            }
        },
        Err(msg) => {
            eprintln!("[portable] ERROR: {msg}");
            Some(ExitCode::from(1))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = env::temp_dir().join(format!("tlr_portable_test_{label}_{nanos}"));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn write_packed_file(path: &Path, stub: &[u8], payload: &[u8], magic: &[u8; 8]) {
        let digest: [u8; 32] = Sha256::digest(payload).into();
        let mut f = File::create(path).unwrap();
        f.write_all(stub).unwrap();
        f.write_all(payload).unwrap();
        f.write_all(&(stub.len() as i64).to_le_bytes()).unwrap();
        f.write_all(&(payload.len() as i64).to_le_bytes()).unwrap();
        f.write_all(&digest).unwrap();
        f.write_all(magic).unwrap();
    }

    #[test]
    fn parses_valid_and_invalid_trailers_and_rejects_traversal() {
        let dir = make_temp_dir("trailer");
        let plain = dir.join("plain.exe");
        fs::write(&plain, b"MZ-just-a-binary-without-trailer-padding-1234567890").unwrap();
        assert_eq!(read_trailer(&plain).unwrap(), None);

        let pack_v1 = dir.join("v1.exe");
        write_packed_file(&pack_v1, b"STUB", b"ZIPPAYLOAD", MAGIC_ZIP);
        let t1 = read_trailer(&pack_v1).unwrap().unwrap();
        assert_eq!(t1.format, PayloadFormat::Zip);
        assert_eq!(t1.offset, 4);
        assert_eq!(t1.length, 10);

        let pack_v2 = dir.join("v2.exe");
        write_packed_file(&pack_v2, b"STUBDATA", b"ZSTPAYLOAD", MAGIC_TAR_ZST);
        let t2 = read_trailer(&pack_v2).unwrap().unwrap();
        assert_eq!(t2.format, PayloadFormat::TarZstd);
        assert_eq!(t2.offset, 8);
        assert_eq!(t2.length, 10);

        let mut f = File::open(&pack_v2).unwrap();
        assert!(verify_payload_sha256(&mut f, &t2).is_ok());

        // Corrupt a byte -> SHA-256 mismatch
        let corrupt = dir.join("corrupt.exe");
        fs::copy(&pack_v2, &corrupt).unwrap();
        let mut raw = fs::read(&corrupt).unwrap();
        raw[9] ^= 0xff;
        fs::write(&corrupt, &raw).unwrap();
        let mut cf = File::open(&corrupt).unwrap();
        let err = verify_payload_sha256(&mut cf, &t2).unwrap_err();
        assert!(err.contains("integrity"));

        // Corrupt trailer bounds
        let bad_bounds = dir.join("bad_bounds.exe");
        let mut bad = vec![0u8; 64];
        bad[64 - 8..].copy_from_slice(MAGIC_TAR_ZST);
        fs::write(&bad_bounds, &bad).unwrap();
        assert!(read_trailer(&bad_bounds).is_err());

        // Path traversal guards
        assert!(resolve_safe_extract_path(&dir, "../evil.txt").is_err());
        assert!(resolve_safe_extract_path(&dir, "app/../../evil.txt").is_err());
        assert!(resolve_safe_extract_path(&dir, "C:\\Windows\\evil.dll").is_err());
        assert!(resolve_safe_extract_path(&dir, "app/server.js")
            .unwrap()
            .is_some());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn creates_zip_and_win32_job_object_cleanly() {
        let dir = make_temp_dir("zip");
        let zip_exe = dir.join("zip_test.exe");
        let mut zip_buf = Vec::new();
        {
            let cursor = std::io::Cursor::new(&mut zip_buf);
            let mut zw = zip::ZipWriter::new(cursor);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("app/launcher.js", opts).unwrap();
            zw.write_all(b"console.log('ok');").unwrap();
            zw.start_file("runtime/node.exe", opts).unwrap();
            zw.write_all(b"node-stub").unwrap();
            zw.finish().unwrap();
        }
        write_packed_file(&zip_exe, b"STUB", &zip_buf, MAGIC_ZIP);
        let trailer = read_trailer(&zip_exe).unwrap().unwrap();
        let out_dir = dir.join("extracted");
        fs::create_dir_all(&out_dir).unwrap();
        let mut f = File::open(&zip_exe).unwrap();
        extract_zip(&mut f, &trailer, &out_dir, &trailer.hash_hex()).unwrap();
        assert!(is_cache_ready(&out_dir, &trailer.hash_hex()));

        #[cfg(windows)]
        {
            let job = ChildProcessJob::try_create();
            assert!(job.is_some());
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
