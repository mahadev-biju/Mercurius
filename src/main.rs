use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use yt_dlp::Downloader;
use yt_dlp::client::deps::{Libraries, LibraryInstaller};
use yt_dlp::download::config::postprocess::{AudioCodec, PostProcessConfig};
use yt_dlp::error::Error as YtDlpError;
use yt_dlp::executor::Executor;
use yt_dlp::model::Video;
use yt_dlp::model::format::{Format, FormatType};
use yt_dlp::model::selector::{
    AudioCodecPreference, AudioQuality, VideoCodecPreference, VideoQuality,
};
use yt_dlp::utils::find_executable;

// ============================================================================
// Domain types (enums keep valid choices explicit and easy to `match` on)
// ============================================================================

/// Which platform the user picked in Step 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SourceType {
    YouTube,
    Instagram,
}

impl SourceType {
    fn label(self) -> &'static str {
        match self {
            SourceType::YouTube => "YouTube video",
            SourceType::Instagram => "Instagram reel",
        }
    }
}

/// Which output format the user picked after metadata is fetched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OutputFormat {
    Mp3,
    Mp4,
}

impl OutputFormat {
    fn label(self) -> &'static str {
        match self {
            OutputFormat::Mp3 => "Audio only (MP3)",
            OutputFormat::Mp4 => "Video + audio (MP4)",
        }
    }

    fn extension(self) -> &'static str {
        match self {
            OutputFormat::Mp3 => "mp3",
            OutputFormat::Mp4 => "mp4",
        }
    }
}

/// A single video resolution option extracted from the fetched metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VideoOption {
    height: u32,
    width: Option<u32>,
}

impl VideoOption {
    /// Formats a friendly label (shows `widthxheight` when width is known, which helps on
    /// vertical videos like Instagram reels where height is larger than width).
    fn label(self) -> String {
        match self.width {
            Some(w) if w > 0 => format!("{}p ({}x{})", self.height, w, self.height),
            _ => format!("{}p", self.height),
        }
    }
}

/// A single audio quality option shown when the user picks MP3.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AudioOption {
    /// Exact bitrate in kbps (e.g., 128, 192, 320).
    BitrateKbps(u32),
    /// Fallback option when a source (like some reels) doesn't expose `abr` metadata.
    BestAvailable,
}

impl AudioOption {
    fn label(self) -> String {
        match self {
            AudioOption::BitrateKbps(kbps) => format!("{kbps} kbps"),
            AudioOption::BestAvailable => "Best available".to_string(),
        }
    }

    /// Converts our menu choice to the `yt_dlp` crate's `AudioQuality` enum.
    fn to_yt_dlp_quality(self) -> AudioQuality {
        match self {
            AudioOption::BitrateKbps(kbps) => AudioQuality::CustomBitrate(kbps),
            AudioOption::BestAvailable => AudioQuality::Best,
        }
    }

    /// Returns the bitrate string passed to FFmpeg when encoding MP3 (e.g., "192k").
    fn ffmpeg_bitrate(self) -> &'static str {
        match self {
            AudioOption::BitrateKbps(kbps) if kbps >= 288 => "320k",
            AudioOption::BitrateKbps(kbps) if kbps >= 224 => "256k",
            AudioOption::BitrateKbps(kbps) if kbps >= 160 => "192k",
            AudioOption::BitrateKbps(kbps) if kbps >= 112 => "128k",
            AudioOption::BitrateKbps(_) => "96k",
            AudioOption::BestAvailable => "192k",
        }
    }
}

// ============================================================================
// Entry point
// ============================================================================

// `#[tokio::main]` turns `async fn main()` into a normal `fn main()` that starts
// a Tokio async runtime so we can use `.await` on `yt-dlp` network/process calls.
#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    println!("=== Mercurius (Terminal Prototype) ===\n");

    // Step 1: Ask the user whether the input is a YouTube video or Instagram reel.
    let source = prompt_source_type()?;

    // Step 2: Ask for the URL and loop until it looks valid for the chosen platform.
    let url = prompt_url(source)?;

    // Step 3: Resolve the current user's default Downloads folder cross-platform.
    // On Linux this respects XDG dirs, on macOS ~/Downloads, and on Windows Known Folders.
    let downloads_dir = resolve_downloads_dir()?;

    // Step 4: Set up the Downloader (auto-downloads `yt-dlp` into `./libs` on first run).
    let libs_dir = PathBuf::from("libs");
    let (downloader, yt_dlp_path, ffmpeg_path) = build_downloader(&libs_dir, &downloads_dir).await?;

    // Step 5: Fetch metadata FIRST so we can show the title and real available qualities.
    println!("\nFetching video metadata...");
    let video = fetch_single_video(&yt_dlp_path, source, &url).await?;

    let duration_display = video.duration_string.as_deref().unwrap_or("unknown");
    println!("\nFound: {}", video.title);
    println!("Duration: {duration_display}");
    if source == SourceType::Instagram && is_video_marked_private(&video) {
        println!("Note: This Instagram video is marked as private.");
    }

    // Step 6: Ask if the user wants MP3 (audio only) or MP4 (video + audio).
    let output_format = prompt_output_format()?;

    // Step 7: Build the quality menu from the fetched metadata and ask the user to pick one.
    let (audio_choice, video_choice, quality_label) = match output_format {
        OutputFormat::Mp3 => {
            let options = available_audio_qualities(&video);
            let choice = prompt_audio_quality(&options)?;
            (Some(choice), None, choice.label())
        }
        OutputFormat::Mp4 => {
            let options = available_video_qualities(&video);
            if options.is_empty() {
                return Err("No downloadable video qualities found in metadata.".into());
            }
            let choice = prompt_video_quality(&options)?;
            (None, Some(choice), choice.label())
        }
    };

    // Build the final output path in the user's Downloads folder.
    let safe_title = sanitize_filename(&video.title);
    let output_filename = format!("{safe_title}.{}", output_format.extension());
    let final_path = downloads_dir.join(&output_filename);

    // Step 8: Print a summary and ask for confirmation before downloading anything.
    println!("\n--- Download Summary ---");
    println!("Source:   {}", source.label());
    println!("Title:    {}", video.title);
    println!("Format:   {}", output_format.label());
    println!("Quality:  {quality_label}");
    println!("Save to:  {}", final_path.display());
    if final_path.exists() {
        println!("Note:     File already exists and will be overwritten.");
    }
    println!("------------------------");

    if !confirm("\nProceed with download? (y/n): ")? {
        println!("Download cancelled.");
        return Ok(());
    }

    // Step 9: Perform the actual download (and MP3 conversion if needed).
    println!("\nDownloading...");
    let saved_path = match output_format {
        OutputFormat::Mp3 => {
            let choice = audio_choice.ok_or("Missing audio quality selection")?;
            download_as_mp3(&downloader, &ffmpeg_path, &video, choice, &final_path).await?
        }
        OutputFormat::Mp4 => {
            let choice = video_choice.ok_or("Missing video quality selection")?;
            download_as_mp4(&downloader, &video, choice, &final_path).await?
        }
    };

    println!("\nDone! Saved to: {}", saved_path.display());
    Ok(())
}

// ============================================================================
// Interactive terminal prompt helpers (pure `std::io`, looping until valid)
// ============================================================================

/// Prints a prompt without a newline, flushes stdout so it actually appears before waiting
/// for input, and returns the trimmed line typed by the user.
fn prompt(message: &str) -> io::Result<String> {
    print!("{message}");
    // stdout is line-buffered in terminals, so without flush() the prompt can stay hidden
    // until after the user presses Enter.
    io::stdout().flush()?;

    let mut input = String::new();
    let bytes_read = io::stdin().read_line(&mut input)?;
    // If stdin hits EOF (for example, Ctrl+D), stop cleanly instead of looping forever.
    if bytes_read == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "Input stream closed",
        ));
    }
    Ok(input.trim().to_string())
}

/// Keeps prompting until the user enters a valid number between 1 and `max` (inclusive).
fn prompt_choice(message: &str, max: usize) -> io::Result<usize> {
    loop {
        let raw = prompt(message)?;
        match raw.parse::<usize>() {
            Ok(n) if (1..=max).contains(&n) => return Ok(n),
            _ => println!("Invalid choice. Please enter a number from 1 to {max}."),
        }
    }
}

fn prompt_source_type() -> io::Result<SourceType> {
    println!("Select input type:");
    println!("  1. YouTube video");
    println!("  2. Instagram reel");

    match prompt_choice("Choice (1-2): ", 2)? {
        1 => Ok(SourceType::YouTube),
        2 => Ok(SourceType::Instagram),
        _ => unreachable!("prompt_choice only returns 1..=2"),
    }
}

fn prompt_url(source: SourceType) -> io::Result<String> {
    loop {
        let url = prompt(&format!("\nEnter {} URL: ", source.label()))?;
        if validate_url(source, &url) {
            return Ok(url);
        }
        println!(
            "Invalid URL for {}. Please try again.",
            source.label()
        );
    }
}

fn prompt_output_format() -> io::Result<OutputFormat> {
    println!("\nSelect output format:");
    println!("  1. Audio only (MP3)");
    println!("  2. Video + audio (MP4)");

    match prompt_choice("Choice (1-2): ", 2)? {
        1 => Ok(OutputFormat::Mp3),
        2 => Ok(OutputFormat::Mp4),
        _ => unreachable!("prompt_choice only returns 1..=2"),
    }
}

fn prompt_audio_quality(options: &[AudioOption]) -> io::Result<AudioOption> {
    println!("\nAvailable audio qualities:");
    for (index, option) in options.iter().enumerate() {
        println!("  {}. {}", index + 1, option.label());
    }
    let pick = prompt_choice(&format!("Choice (1-{}): ", options.len()), options.len())?;
    Ok(options[pick - 1])
}

fn prompt_video_quality(options: &[VideoOption]) -> io::Result<VideoOption> {
    println!("\nAvailable video qualities:");
    for (index, option) in options.iter().enumerate() {
        println!("  {}. {}", index + 1, option.label());
    }
    let pick = prompt_choice(&format!("Choice (1-{}): ", options.len()), options.len())?;
    Ok(options[pick - 1])
}

/// Loops until the user clearly answers yes (`y`/`yes`) or no (`n`/`no`).
fn confirm(message: &str) -> io::Result<bool> {
    loop {
        let answer = prompt(message)?.to_ascii_lowercase();
        match answer.as_str() {
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => println!("Please enter 'y' or 'n'."),
        }
    }
}

// ============================================================================
// Validation & filesystem helpers
// ============================================================================

/// Lightweight check that the URL uses http/https and matches the selected platform.
fn validate_url(source: SourceType, url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    let has_scheme = lower.starts_with("https://") || lower.starts_with("http://");
    if !has_scheme {
        return false;
    }

    match source {
        SourceType::YouTube => lower.contains("youtube.com") || lower.contains("youtu.be"),
        SourceType::Instagram => lower.contains("instagram.com"),
    }
}

/// Returns the user's default Downloads folder using the `dirs` crate so it works
/// across Linux, macOS, and Windows (including moved or localized folders).
fn resolve_downloads_dir() -> Result<PathBuf, Box<dyn Error>> {
    let dir = dirs::download_dir()
        .ok_or("Could not determine the default Downloads folder on this system.")?;
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Replaces characters that are illegal or awkward in filenames across OSes.
fn sanitize_filename(title: &str) -> String {
    let cleaned: String = title
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => ' ',
            other => other,
        })
        .collect();

    let trimmed = cleaned.trim().trim_matches('.');
    // Keep filenames well under common filesystem limits (255 bytes).
    let truncated: String = trimmed.chars().take(120).collect();

    if truncated.is_empty() {
        "download".to_string()
    } else {
        truncated.trim().to_string()
    }
}

/// Looks for an `ffmpeg` executable on the system `PATH` so we don't download a duplicate
/// copy when the user already has it installed.
fn find_system_ffmpeg() -> Option<PathBuf> {
    let exe_name = find_executable("ffmpeg");
    let path_var = std::env::var_os("PATH")?;

    std::env::split_paths(&path_var)
        .map(|dir| dir.join(&exe_name))
        .find(|candidate| candidate.is_file())
}

// ============================================================================
// Downloader setup & metadata inspection
// ============================================================================

/// Initializes `yt_dlp::Downloader`.
/// - Downloads `yt-dlp` into `./libs` if it isn't already there.
/// - Reuses system `ffmpeg` if found on `PATH`; otherwise downloads `ffmpeg` into `./libs`.
async fn build_downloader(
    libs_dir: &Path,
    output_dir: &Path,
) -> Result<(Downloader, PathBuf, PathBuf), Box<dyn Error>> {
    let installer = LibraryInstaller::new(libs_dir.to_path_buf());

    let yt_dlp_path = libs_dir.join(find_executable("yt-dlp"));
    let yt_dlp_path = if yt_dlp_path.is_file() {
        yt_dlp_path
    } else {
        println!("`yt-dlp` binary not found in ./libs — downloading it now...");
        installer.install_youtube(None).await?
    };

    let local_ffmpeg = libs_dir.join(find_executable("ffmpeg"));
    let ffmpeg_path = if let Some(sys_ffmpeg) = find_system_ffmpeg() {
        sys_ffmpeg
    } else if local_ffmpeg.is_file() {
        local_ffmpeg
    } else {
        println!("`ffmpeg` binary not found — downloading it now...");
        installer.install_ffmpeg(None).await?
    };

    let libraries = Libraries::new(yt_dlp_path.clone(), ffmpeg_path.clone());
    let downloader = Downloader::builder(libraries, output_dir).build().await?;

    Ok((downloader, yt_dlp_path, ffmpeg_path))
}

/// Fetches metadata for a single video while:
/// 1. Passing `--no-playlist` so `&list=RD...&start_radio=1` links don't enumerate a whole mix.
/// 2. Using a 60s timeout instead of `yt-dlp 2.11.2`'s 300s default.
/// 3. Normalizing JSON fields that non-YouTube extractors (like Instagram) omit before
///    deserializing into `yt_dlp::model::Video`.
/// 4. Showing a clear message if an Instagram video is private or requires login.
async fn fetch_single_video(
    yt_dlp_path: &Path,
    source: SourceType,
    url: &str,
) -> Result<Video, Box<dyn Error>> {
    let args = vec![
        "--no-progress".to_string(),
        "--dump-single-json".to_string(),
        "--no-playlist".to_string(),
        url.to_string(),
    ];

    // Write yt-dlp's JSON output to a unique temp file (matches what `yt-dlp` itself does)
    // and always clean it up afterwards.
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temp_json_path = std::env::temp_dir().join(format!("mercurius_meta_{stamp}.json"));

    let executor = Executor::new(yt_dlp_path.to_path_buf(), args, Duration::from_secs(60));
    let exec_result = executor.execute_to_file(&temp_json_path).await;

    if let Err(err) = exec_result {
        let _ = fs::remove_file(&temp_json_path);

        if source == SourceType::Instagram
            && let YtDlpError::CommandFailed { ref stderr, .. } = err
            && is_private_instagram_error(stderr)
        {
            return Err(format!(
                "This Instagram video is private (or requires login to view).\nDetails from yt-dlp: {}",
                stderr.trim()
            )
            .into());
        }

        return Err(err.into());
    }

    // Parse into a generic `serde_json::Value` first so we can patch missing fields
    // before converting into the stricter `yt_dlp::model::Video` struct.
    let raw_json = fs::read_to_string(&temp_json_path);
    let _ = fs::remove_file(&temp_json_path);
    let mut value: Value = serde_json::from_str(&raw_json?)?;

    normalize_video_json(&mut value);

    let mut video: Video = serde_json::from_value(value)?;
    // Mirror `yt-dlp`'s internal loader by attaching `video_id` to every format entry.
    for fmt in &mut video.formats {
        fmt.video_id = Some(video.id.clone());
    }

    Ok(video)
}

/// Fills in fields that `yt-dlp 2.11.2`'s structs strictly require but non-YouTube
/// extractors like Instagram sometimes omit.
fn normalize_video_json(value: &mut Value) {
    // In `yt-dlp 2.11.2`, `Thumbnail` requires `preference: i64` and `id: String`
    // without `#[serde(default)]`, which causes Instagram reel metadata to fail parsing.
    if let Some(thumbnails) = value.get_mut("thumbnails").and_then(Value::as_array_mut) {
        thumbnails.retain_mut(|thumb| {
            let Some(obj) = thumb.as_object_mut() else {
                return false;
            };
            // Skip malformed thumbnail entries that don't even have a URL string.
            if !obj.get("url").is_some_and(Value::is_string) {
                return false;
            }
            obj.entry("preference".to_string())
                .or_insert_with(|| Value::from(0));
            obj.entry("id".to_string())
                .or_insert_with(|| Value::from(""));
            true
        });
    }
}

/// Returns true if `yt-dlp`'s metadata JSON marks the video as private.
fn is_video_marked_private(video: &Video) -> bool {
    video
        .availability
        .as_deref()
        .is_some_and(|a| a.eq_ignore_ascii_case("private") || a.to_ascii_lowercase().contains("private"))
}

/// Checks `yt-dlp`'s stderr output for messages indicating an Instagram video is private
/// or gated behind login.
fn is_private_instagram_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    [
        "this video is private",
        "account is private",
        "content is private",
        "login required",
        "log in to instagram",
        "you need to log in",
        "only available for registered users",
        "empty media response",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Collects unique video resolutions from `video.formats`, sorted from highest to lowest.
/// Includes both video-only streams (common on YouTube) and combined audio+video streams
/// (common on Instagram reels).
fn available_video_qualities(video: &Video) -> Vec<VideoOption> {
    // BTreeMap keeps keys unique and sorted by height.
    let mut by_height: BTreeMap<u32, Option<u32>> = BTreeMap::new();

    for fmt in &video.formats {
        let kind = fmt.format_type();
        if !matches!(kind, FormatType::Video | FormatType::AudioVideo) {
            continue;
        }
        if let Some(height) = fmt.video_resolution.height
            && height > 0
        {
            // Keep the first non-empty width we see for a given height.
            by_height
                .entry(height)
                .and_modify(|w| {
                    if w.is_none() {
                        *w = fmt.video_resolution.width;
                    }
                })
                .or_insert(fmt.video_resolution.width);
        }
    }

    // Reverse so the highest resolution is listed first (option 1).
    by_height
        .into_iter()
        .rev()
        .map(|(height, width)| VideoOption { height, width })
        .collect()
}

/// Collects unique audio bitrates (rounded to kbps) from `video.formats`, sorted high to low.
/// Falls back to a small preset list if the platform doesn't publish `abr` metadata.
fn available_audio_qualities(video: &Video) -> Vec<AudioOption> {
    // BTreeSet automatically deduplicates and sorts values.
    let mut bitrates: BTreeSet<u32> = BTreeSet::new();

    for fmt in &video.formats {
        if fmt.format_type().is_audio()
            && let Some(abr) = fmt.rates_info.audio_rate
        {
            let kbps = abr.into_inner().round() as u32;
            if kbps > 0 {
                bitrates.insert(kbps);
            }
        }
    }

    if bitrates.is_empty() {
        // Common fallback when metadata has no separate audio bitrate info (e.g., some reels).
        return vec![
            AudioOption::BestAvailable,
            AudioOption::BitrateKbps(192),
            AudioOption::BitrateKbps(128),
            AudioOption::BitrateKbps(96),
        ];
    }

    bitrates
        .into_iter()
        .rev()
        .map(AudioOption::BitrateKbps)
        .collect()
}

// ============================================================================
// Download & conversion logic
// ============================================================================

/// Downloads the chosen MP4 quality.
/// - If separate video + audio streams exist (typical on YouTube), lets `yt-dlp` download
///   and merge them into an MP4.
/// - Otherwise (typical on Instagram reels), downloads the best matching combined
///   `AudioVideo` format directly.
async fn download_as_mp4(
    downloader: &Downloader,
    video: &Video,
    choice: VideoOption,
    output_path: &Path,
) -> Result<PathBuf, Box<dyn Error>> {
    let has_separate_video = video.formats.iter().any(|f| f.format_type().is_video());
    let has_separate_audio = video.formats.iter().any(|f| f.format_type().is_audio());

    if has_separate_video && has_separate_audio {
        let saved = downloader
            .download_video_with_quality_to_path(
                video,
                output_path,
                VideoQuality::CustomHeight(choice.height),
                VideoCodecPreference::Any,
                AudioQuality::Best,
                AudioCodecPreference::Any,
            )
            .await?;
        Ok(saved)
    } else {
        // Combined AudioVideo fallback (e.g., Instagram reels that serve a single muxed MP4).
        let format = pick_combined_format_for_height(&video.formats, choice.height)
            .ok_or("No combined audio+video format available for this URL.")?;
        let saved = downloader
            .download_format_to_path(format, output_path)
            .await?;
        Ok(saved)
    }
}

/// Finds the `AudioVideo` format matching `target_height` (or closest height), breaking ties
/// by highest total bitrate.
fn pick_combined_format_for_height(formats: &[Format], target_height: u32) -> Option<&Format> {
    formats
        .iter()
        .filter(|f| f.format_type().is_audio_and_video())
        .min_by_key(|f| {
            let height_diff = f
                .video_resolution
                .height
                .map(|h| h.abs_diff(target_height))
                .unwrap_or(u32::MAX);
            // Negate bitrate using Reverse-style ordering via u64::MAX - rate so higher wins.
            let tbr = f
                .rates_info
                .total_rate
                .map(|r| r.into_inner().max(0.0) as u64)
                .unwrap_or(0);
            (height_diff, u64::MAX - tbr)
        })
}

/// Downloads audio into a temporary file, converts it to MP3 at the requested bitrate,
/// and deletes the temporary file so only the final `.mp3` stays in Downloads.
async fn download_as_mp3(
    downloader: &Downloader,
    ffmpeg_path: &Path,
    video: &Video,
    choice: AudioOption,
    output_path: &Path,
) -> Result<PathBuf, Box<dyn Error>> {
    let has_separate_audio = video.formats.iter().any(|f| f.format_type().is_audio());
    let temp_dir = std::env::temp_dir();
    let temp_name = format!("mercurius_{}.tmp", video.id);
    let temp_path = temp_dir.join(temp_name);

    // Download raw audio stream (YouTube) or combined video+audio stream (Instagram reels).
    if has_separate_audio {
        downloader
            .download_audio_stream_with_quality_to_path(
                video,
                &temp_path,
                choice.to_yt_dlp_quality(),
                AudioCodecPreference::Any,
            )
            .await?;
    } else {
        let format = video
            .formats
            .iter()
            .filter(|f| f.format_type().is_audio_and_video())
            .max_by_key(|f| f.video_resolution.height.unwrap_or(0))
            .ok_or("No audio-bearing format available for this URL.")?;
        downloader
            .download_format_to_path(format, &temp_path)
            .await?;
    }

    // `yt_dlp::metadata::postprocess::build_ffmpeg_command` doesn't pass `-y`, so remove any
    // pre-existing destination file first (the user already confirmed overwriting).
    if output_path.exists() {
        let _ = fs::remove_file(output_path);
    }

    let bitrate = choice.ffmpeg_bitrate();

    // Run conversion and ALWAYS clean up the temp file afterward, even if conversion fails.
    let convert_result: Result<PathBuf, Box<dyn Error>> = if has_separate_audio {
        // Pure audio input: use the `yt-dlp` crate's built-in FFmpeg post-processing helper.
        let config = PostProcessConfig::new()
            .with_audio_codec(AudioCodec::MP3)
            .with_audio_bitrate(bitrate);
        downloader
            .postprocess_audio_to_path(&temp_path, output_path, config)
            .await
            .map_err(Into::into)
    } else {
        // Combined AudioVideo input (e.g., Instagram reel): pass `-vn` so FFmpeg strips video.
        let status = Command::new(ffmpeg_path)
            .args([
                "-y",
                "-i",
                temp_path.to_str().ok_or("Temp path is not valid UTF-8")?,
                "-vn",
                "-c:a",
                "libmp3lame",
                "-b:a",
                bitrate,
                output_path.to_str().ok_or("Output path is not valid UTF-8")?,
            ])
            .status()?;

        if !status.success() {
            Err(format!("ffmpeg exited with status: {status}").into())
        } else {
            Ok(output_path.to_path_buf())
        }
    };

    // Best-effort cleanup of the intermediate download file.
    let _ = fs::remove_file(&temp_path);

    convert_result
}

// ============================================================================
// Minimal unit tests for pure helper functions
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_platform_urls() {
        assert!(validate_url(SourceType::YouTube, "https://www.youtube.com/watch?v=abc"));
        assert!(validate_url(SourceType::YouTube, "https://youtu.be/abc"));
        assert!(!validate_url(SourceType::YouTube, "https://www.instagram.com/reel/abc"));
        assert!(!validate_url(SourceType::YouTube, "not-a-url"));

        assert!(validate_url(SourceType::Instagram, "https://www.instagram.com/reel/abc/"));
        assert!(!validate_url(SourceType::Instagram, "https://youtu.be/abc"));
    }

    #[test]
    fn sanitizes_unsafe_filename_chars() {
        assert_eq!(sanitize_filename("My: Video / Test? *1*"), "My_ Video _ Test_ _1_");
        assert_eq!(sanitize_filename("   ...  "), "download");
    }

    #[test]
    fn maps_audio_bitrate_to_ffmpeg_string() {
        assert_eq!(AudioOption::BitrateKbps(128).ffmpeg_bitrate(), "128k");
        assert_eq!(AudioOption::BitrateKbps(160).ffmpeg_bitrate(), "192k");
        assert_eq!(AudioOption::BitrateKbps(320).ffmpeg_bitrate(), "320k");
        assert_eq!(AudioOption::BestAvailable.ffmpeg_bitrate(), "192k");
    }

    #[test]
    fn normalizes_thumbnails_missing_required_fields() {
        let mut json = serde_json::json!({
            "thumbnails": [
                { "url": "https://example.com/a.jpg" },
                { "url": "https://example.com/b.jpg", "preference": -1, "id": "thumb-b" },
                { "no_url": true }
            ]
        });

        normalize_video_json(&mut json);
        let thumbs = json["thumbnails"].as_array().unwrap();
        assert_eq!(thumbs.len(), 2);
        assert_eq!(thumbs[0]["preference"], 0);
        assert_eq!(thumbs[0]["id"], "");
        assert_eq!(thumbs[1]["preference"], -1);
        assert_eq!(thumbs[1]["id"], "thumb-b");
    }

    #[test]
    fn detects_private_instagram_errors() {
        assert!(is_private_instagram_error("ERROR: [Instagram] abc: This video is private"));
        assert!(is_private_instagram_error("ERROR: [Instagram] abc: Login required to access"));
        assert!(is_private_instagram_error("ERROR: [Instagram] abc: Requested content is not available, empty media response"));
        assert!(!is_private_instagram_error("ERROR: [Instagram] abc: HTTP Error 404: Not Found"));
    }
}
