//! YouTube search + audio download via yt-dlp, for shared group listening.
//!
//! yt-dlp is deliberately an external tool (there is no good pure-Rust
//! YouTube extractor): the user installs it once (`pip install yt-dlp`,
//! distro package, or the standalone binary). We shell out for JSON search
//! results and for downloading the best m4a audio track into the music
//! cache, then decode with the existing symphonia pipeline. Everyone in
//! the squad fetches the same video id on their own machine; only the
//! transport control (play/pause/seek) travels over the mesh, and each
//! listener keeps their own local volume.

use crossbeam_channel::Sender;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

#[derive(Clone, Debug, PartialEq)]
pub struct YtSearchResult {
    pub id: String,
    pub title: String,
    pub author: String,
    pub duration_secs: u64,
}

fn yt_dlp_prefix() -> Option<&'static Vec<String>> {
    static CACHE: OnceLock<Option<Vec<String>>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            let env = std::env::var("TAILVOICE_YTDLP").ok().filter(|v| !v.is_empty());
            let candidates: Vec<Vec<String>> = match env {
                Some(bin) => vec![vec![bin]],
                None => vec![
                    vec!["yt-dlp".into()],
                    vec!["youtube-dl".into()],
                    vec!["python3".into(), "-m".into(), "yt_dlp".into()],
                    vec!["python".into(), "-m".into(), "yt_dlp".into()],
                    vec!["py".into(), "-m".into(), "yt_dlp".into()],
                ],
            };
            for cand in candidates {
                let ok = Command::new(&cand[0])
                    .args(&cand[1..])
                    .arg("--version")
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                if ok {
                    return Some(cand);
                }
            }
            None
        })
        .as_ref()
}

pub fn yt_dlp_available() -> bool {
    yt_dlp_prefix().is_some()
}

fn run_yt_dlp(args: &[&str]) -> Result<String, String> {
    let owned: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
    run_yt_dlp_owned(&owned)
}

fn run_yt_dlp_owned(args: &[String]) -> Result<String, String> {
    let prefix = yt_dlp_prefix().ok_or_else(|| {
        "yt-dlp not found. Install it (pip install yt-dlp or your distro package) \
         so TailVoice can search and fetch YouTube audio."
            .to_string()
    })?;
    let out = Command::new(&prefix[0])
        .args(&prefix[1..])
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .map_err(|e| format!("Failed to run yt-dlp: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let tail: String = err
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("yt-dlp failed")
            .chars()
            .take(220)
            .collect();
        return Err(tail);
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Like `run_yt_dlp_owned`, but streams stdout so download progress lines
/// (`--progress-template`) can be forwarded to the UI as 0.0\u20131.0 fractions.
fn run_yt_dlp_streaming(
    args: &[String],
    progress: Option<&Sender<f32>>,
) -> Result<String, String> {
    let prefix = yt_dlp_prefix().ok_or_else(|| {
        "yt-dlp not found. Install it (pip install yt-dlp or your distro package) \
         so TailVoice can search and fetch YouTube audio."
            .to_string()
    })?;
    let mut child = Command::new(&prefix[0])
        .args(&prefix[1..])
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to run yt-dlp: {e}"))?;
    let err_handle = child.stderr.take().map(|stderr| {
        std::thread::spawn(move || {
            let mut text = String::new();
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => text.push_str(&line),
                }
            }
            text
        })
    });
    let mut out_text = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        // yt-dlp progress updates are '\r'-separated (no newlines), so read
        // raw chunks and split on both '\r' and '\n'.
        use std::io::Read;
        let mut buf = [0u8; 4096];
        let mut pending = String::new();
        loop {
            match stdout.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    pending.push_str(&String::from_utf8_lossy(&buf[..n]));
                    let mut start = 0;
                    for (i, ch) in pending.char_indices() {
                        if ch == '\r' || ch == '\n' {
                            let seg = &pending[start..i];
                            if !seg.trim().is_empty() {
                                if let Some(rest) = seg.trim().strip_prefix("PROGRESS ") {
                                    if let Ok(pct) = rest.trim().trim_end_matches('%').parse::<f32>() {
                                        if let Some(tx) = progress {
                                            let _ = tx.send((pct / 100.0).clamp(0.0, 1.0));
                                        }
                                    }
                                }
                                out_text.push_str(seg);
                                out_text.push('\n');
                            }
                            start = i + ch.len_utf8();
                        }
                    }
                    pending.drain(..start);
                }
            }
        }
        if !pending.trim().is_empty() {
            out_text.push_str(&pending);
        }
    }
    let status = child.wait().map_err(|e| format!("Failed to run yt-dlp: {e}"))?;
    let err_text = err_handle.and_then(|h| h.join().ok()).unwrap_or_default();
    if !status.success() {
        let tail: String = err_text
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("yt-dlp failed")
            .chars()
            .take(220)
            .collect();
        return Err(tail);
    }
    Ok(out_text)
}

pub fn valid_video_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 20
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn search_youtube(query: &str, limit: u32) -> Result<Vec<YtSearchResult>, String> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    // A pasted watch URL searches as itself.
    let target = if query.starts_with("http") {
        query.to_string()
    } else {
        format!("ytsearch{}:{query}", limit.clamp(1, 20))
    };
    let json = run_yt_dlp(&[
        "--dump-single-json",
        "--flat-playlist",
        "--no-warnings",
        "--no-playlist",
        &target,
    ])?;
    let value: serde_json::Value =
        serde_json::from_str(&json).map_err(|e| format!("Bad yt-dlp output: {e}"))?;
    let mut results = Vec::new();
    let push_entry = |entry: &serde_json::Value, out: &mut Vec<YtSearchResult>| {
        let Some(id) = entry.get("id").and_then(|v| v.as_str()) else {
            return;
        };
        if !valid_video_id(id) {
            return;
        }
        out.push(YtSearchResult {
            id: id.to_string(),
            title: entry
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("Unknown title")
                .to_string(),
            author: entry
                .get("uploader")
                .or_else(|| entry.get("channel"))
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            duration_secs: entry.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0) as u64,
        });
    };
    match value.get("entries").and_then(|v| v.as_array()) {
        Some(entries) => {
            for e in entries {
                push_entry(e, &mut results);
            }
        }
        None => push_entry(&value, &mut results),
    }
    Ok(results)
}

fn cached_audio_file(dir: &Path, video_id: &str) -> Option<PathBuf> {
    for ext in ["m4a", "mp4", "webm", "opus", "ogg", "mp3"] {
        let candidate = dir.join(format!("{video_id}.{ext}"));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Download the best available m4a/mp4 audio for `video_id` into `dir`
/// (once; later calls reuse the cached file).
///
/// YouTube increasingly demands a signed-in session ("Sign in to confirm
/// you're not a bot") for the default clients. When that happens we retry
/// with the `mweb` client, which still serves a plain progressive MP4 without
/// cookies. `TAILVOICE_YTDLP_COOKIES` can point at an exported cookies.txt
/// file for accounts that need it (age-restricted tracks, region locks, …).
pub fn download_audio(dir: &Path, video_id: &str) -> Result<PathBuf, String> {
    download_audio_progress(dir, video_id, None)
}

pub fn download_audio_progress(
    dir: &Path,
    video_id: &str,
    progress: Option<&Sender<f32>>,
) -> Result<PathBuf, String> {
    if !valid_video_id(video_id) {
        return Err("Invalid video id".into());
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("Music cache unavailable: {e}"))?;
    if let Some(existing) = cached_audio_file(dir, video_id) {
        // A previously cached webm/opus file still needs transcoding (below).
        if !needs_transcode(&existing) {
            return Ok(existing);
        }
        return transcode_to_m4a(dir, video_id, &existing);
    }
    if let Some(tx) = progress {
        let _ = tx.send(0.0);
    }
    let first = download_with(
        dir,
        video_id,
        "bestaudio[ext=m4a]/bestaudio[ext=mp4]/bestaudio[ext=ogg]/bestaudio[ext=mp3]/bestaudio/best",
        None,
        progress,
    );
    match first {
        Ok(path) => finish_download(dir, video_id, path),
        Err(err) if looks_like_bot_check(&err) => {
            // mweb exposes progressive format 18 (muxed 360p); we only decode
            // its audio track, and it needs no ffmpeg merge step.
            download_with(dir, video_id, "18/best", Some("mweb"), progress)
                .and_then(|path| finish_download(dir, video_id, path))
                .map_err(|fallback| {
                format!(
                    "{fallback} (YouTube asked us to sign in; set \
                     TAILVOICE_YTDLP_COOKIES=/path/to/cookies.txt if this keeps happening)"
                )
            })
        }
        Err(err) => Err(err),
    }
}

fn looks_like_bot_check(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("sign in to confirm")
        || lower.contains("not a bot")
        || lower.contains("requested format is not available")
        || lower.contains("confirm you")
}

fn needs_transcode(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase().as_str(),
        "webm" | "opus"
    )
}

/// symphonia cannot decode webm/opus containers, so transcode those to m4a
/// with ffmpeg (when present) instead of failing at decode time.
fn finish_download(dir: &Path, video_id: &str, path: PathBuf) -> Result<PathBuf, String> {
    if needs_transcode(&path) {
        transcode_to_m4a(dir, video_id, &path)
    } else {
        Ok(path)
    }
}

fn transcode_to_m4a(dir: &Path, video_id: &str, src: &Path) -> Result<PathBuf, String> {
    let dest = dir.join(format!("{video_id}.m4a"));
    transcode_to_m4a_at(src, &dest)?;
    let _ = std::fs::remove_file(src);
    Ok(dest)
}

/// Last-resort decode rescue: transcode any audio file ffmpeg can read to
/// m4a next to the original (kept separate so the cache name is stable).
/// Used when symphonia fails on a downloaded/hosted file ("Audio codec
/// error") — ffmpeg's decoder set is far broader.
pub(crate) fn transcode_audio_fallback(src: &Path) -> Result<PathBuf, String> {
    let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("audio");
    let dir = src.parent().unwrap_or(Path::new("."));
    let dest = dir.join(format!("{stem}.fallback.m4a"));
    transcode_to_m4a_at(src, &dest)
}

fn transcode_to_m4a_at(src: &Path, dest: &Path) -> Result<PathBuf, String> {
    let tmp = dest.with_extension("transcoding.m4a");
    let status = Command::new("ffmpeg")
        .args(["-y", "-i"])
        .arg(src)
        .args(["-vn", "-c:a", "aac", "-b:a", "160k"])
        .arg(&tmp)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match status {
        Ok(s) if s.success() && tmp.is_file() => {
            std::fs::rename(&tmp, dest).map_err(|e| format!("Could not save transcoded audio: {e}"))?;
            Ok(dest.to_path_buf())
        }
        _ => Err(format!(
            "Downloaded audio is {} (not decodable here); install ffmpeg so TailVoice can convert it to m4a",
            src.extension().and_then(|e| e.to_str()).unwrap_or("?")
        )),
    }
}

fn download_with(
    dir: &Path,
    video_id: &str,
    format: &str,
    player_client: Option<&str>,
    progress: Option<&Sender<f32>>,
) -> Result<PathBuf, String> {
    let outtmpl = dir.join(format!("{video_id}.%(ext)s"));
    let outtmpl = outtmpl.to_string_lossy().into_owned();
    let url = format!("https://www.youtube.com/watch?v={video_id}");
    let mut args: Vec<String> = vec![
        "-f".into(),
        format.into(),
        "--no-playlist".into(),
        "--no-warnings".into(),
    ];
    if let Some(client) = player_client {
        args.push("--extractor-args".into());
        args.push(format!("youtube:player_client={client}"));
    }
    if let Ok(cookies) = std::env::var("TAILVOICE_YTDLP_COOKIES") {
        if !cookies.trim().is_empty() {
            args.push("--cookies".into());
            args.push(cookies);
        }
    }
    args.push("--progress-template".into());
    args.push("PROGRESS %(progress._percent_str)s".into());
    args.push("-o".into());
    args.push(outtmpl);
    args.push(url);
    run_yt_dlp_streaming(&args, progress)?;
    cached_audio_file(dir, video_id)
        .ok_or_else(|| "yt-dlp finished but no audio file appeared".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_id_validation() {
        assert!(valid_video_id("dQw4w9WgXcQ"));
        assert!(valid_video_id("abc-123_X"));
        assert!(!valid_video_id("../etc/passwd"));
        assert!(!valid_video_id("a b"));
        assert!(!valid_video_id(""));
    }
}
