//! Getting a video ready for an older TV: H.264 in an MP4 (or Xvid in an AVI for very old
//! players), a picture the TV can show, the wanted sound track and, if asked, the subtitles
//! drawn into the picture or written as a file next to it.
//!
//! Every file is looked at on its own: the picture is only encoded again when it has to be, and
//! tracks are found by language and title, not by number (episodes order them differently).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::{
    MediaInfo, MediaProblem, ProgressFn, Quality, Track, base_args, discard, finish_output,
    path_arg, run_mapped, s, temp_output,
};
use crate::error::{Result, VideoError};
use crate::ffmpeg::mov_flags;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TvFormat {
    /// H.264 + AAC.
    #[default]
    Mp4,
    /// Xvid + MP3, one sound track.
    Avi,
}

impl TvFormat {
    pub fn ext(self) -> &'static str {
        match self {
            TvFormat::Mp4 => "mp4",
            TvFormat::Avi => "avi",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TvSound {
    #[default]
    Mono,
    Stereo,
    /// Unchanged where the format can hold it, else stereo.
    Keep,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TvSubtitles {
    #[default]
    None,
    /// Drawn into the picture.
    Burn,
    /// An .srt file next to the video.
    File,
}

/// Which track, in words that fit every file of a season.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TrackChoice {
    pub all: bool,
    pub language: Option<String>,
    pub title: Option<String>,
    /// Counted from 0; for files that don't name their languages.
    pub position: usize,
}

/// Where results go.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum TvDest {
    /// Next to the original, with a label in the name.
    #[default]
    Beside,
    /// A folder of this name on the desktop.
    Desktop { folder: String },
    Folder { path: PathBuf },
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TvOptions {
    pub format: TvFormat,
    /// 1080, 720 or 480; `None` keeps the original's size.
    pub max_height: Option<u32>,
    pub audio: TrackChoice,
    pub sound: TvSound,
    pub subtitles: TvSubtitles,
    pub subtitle: TrackChoice,
    pub quality: Quality,
    pub dest: TvDest,
    /// Goes into the name of a result next to its original: `Film (TV).mp4`.
    pub label: String,
}

/// What this computer's ffmpeg can do.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TvTools {
    /// NVIDIA's encoder works.
    pub gpu: bool,
    /// HDR colours can be turned into normal ones.
    pub tonemap: bool,
}

/// Two- and three-letter codes of a language are the same language.
fn language_key(code: &str) -> String {
    let c = code.trim().to_ascii_lowercase();
    let c = c.split(['-', '_']).next().unwrap_or("");
    match c {
        "rus" => "ru",
        "eng" => "en",
        "ukr" => "uk",
        "bel" => "be",
        "ger" | "deu" => "de",
        "fre" | "fra" => "fr",
        "spa" => "es",
        "ita" => "it",
        "jpn" => "ja",
        "kor" => "ko",
        "chi" | "zho" => "zh",
        c => c,
    }
    .to_string()
}

/// The tracks of this file a choice means; empty when the wanted language isn't there.
pub fn pick<'a>(tracks: &[&'a Track], choice: &TrackChoice) -> Vec<&'a Track> {
    if choice.all {
        return tracks.to_vec();
    }
    if let Some(want) = choice.language.as_deref().map(language_key) {
        let same: Vec<&Track> = tracks
            .iter()
            .copied()
            .filter(|t| t.language.as_deref().map(language_key).as_ref() == Some(&want))
            .collect();
        if let Some(first) = same.first() {
            let titled = same
                .iter()
                .find(|t| choice.title.is_some() && t.title == choice.title);
            return vec![titled.copied().unwrap_or(*first)];
        }
        if tracks.iter().any(|t| t.language.is_some()) {
            return Vec::new();
        }
    }
    tracks
        .get(choice.position)
        .or(tracks.first())
        .copied()
        .into_iter()
        .collect()
}

/// The frame a picture has to fit into (16:9).
fn frame(max_height: Option<u32>) -> Option<(u32, u32)> {
    max_height
        .filter(|h| *h > 0)
        .map(|h| ((h * 16 / 9).div_ceil(2) * 2, h))
}

fn size(info: &MediaInfo) -> (u32, u32) {
    (info.width.unwrap_or(0), info.height.unwrap_or(0))
}

fn too_big(info: &MediaInfo, max_height: Option<u32>) -> bool {
    let (w, h) = size(info);
    frame(max_height).is_some_and(|(fw, fh)| w > fw || h > fh)
}

/// The size of the result (even numbers, never bigger than the original).
fn out_size(info: &MediaInfo, max_height: Option<u32>) -> (u32, u32) {
    let (w, h) = size(info);
    let even = |x: f64| ((x / 2.0).round() as u32 * 2).max(2);
    match frame(max_height) {
        Some((fw, fh)) if w > fw || h > fh => {
            let k = (fw as f64 / w as f64).min(fh as f64 / h as f64);
            (even(w as f64 * k), even(h as f64 * k))
        }
        _ => (w / 2 * 2, h / 2 * 2),
    }
}

pub fn is_hdr(info: &MediaInfo) -> bool {
    matches!(
        info.transfer.as_deref(),
        Some("smpte2084" | "arib-std-b67")
    )
}

/// The picture can stay exactly as it is (fast, nothing lost).
pub fn copies_video(info: &MediaInfo, opt: &TvOptions) -> bool {
    if opt.subtitles == TvSubtitles::Burn || too_big(info, opt.max_height) || is_hdr(info) {
        return false;
    }
    let codec = info.video_codec.as_deref().unwrap_or("");
    match opt.format {
        TvFormat::Mp4 => {
            codec == "h264"
                && info
                    .pix_fmt
                    .as_deref()
                    .is_none_or(|p| p == "yuv420p" || p == "yuvj420p")
        }
        TvFormat::Avi => codec == "mpeg4" && info.ext == "avi",
    }
}

fn subtitle<'a>(info: &'a MediaInfo, opt: &TvOptions) -> Result<Option<&'a Track>> {
    // Subtitles that are pictures (Blu-ray, DVD) can't become text.
    let fits: Vec<&Track> = info
        .subtitle_tracks
        .iter()
        .filter(|t| opt.subtitles != TvSubtitles::File || !t.picture)
        .collect();
    if opt.subtitles == TvSubtitles::None {
        return Ok(None);
    }
    let choice = TrackChoice {
        all: false,
        ..opt.subtitle.clone()
    };
    pick(&fits, &choice)
        .first()
        .copied()
        .map(Some)
        .ok_or(VideoError::Media(MediaProblem::NoSubtitles))
}

/// A path inside a filter's quoted option (`C:\\a` → `C\\:/a`).
fn filter_path(p: &Path) -> String {
    path_arg(p)
        .replace('\\', "/")
        .replace(':', "\\:")
        .replace('\'', r"'\\\''")
}

/// Scale and colours: what every encoded picture goes through first.
fn picture_filters(info: &MediaInfo, opt: &TvOptions, tools: TvTools) -> Vec<String> {
    let mut f = vec![match frame(opt.max_height) {
        Some((w, h)) if too_big(info, opt.max_height) => format!(
            "scale=w='min({w},iw)':h='min({h},ih)':force_original_aspect_ratio=decrease:force_divisible_by=2"
        ),
        _ => s("scale=trunc(iw/2)*2:trunc(ih/2)*2"),
    }];
    if is_hdr(info) && tools.tonemap {
        let t = info.transfer.as_deref().unwrap_or("smpte2084");
        // Every value is said: a file that names only some of them fails otherwise.
        f.push(format!(
            "zscale=tin={t}:min=bt2020nc:pin=bt2020:t=linear:p=bt2020:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv"
        ));
    }
    f
}

fn sound_args(a: &mut Vec<String>, k: usize, track: &Track, opt: &TvOptions) {
    let codec = track.codec.as_str();
    let channels = track.channels.unwrap_or(2);
    let own = match opt.format {
        TvFormat::Mp4 => "aac",
        TvFormat::Avi => "mp3",
    };
    let copy = match opt.sound {
        TvSound::Mono => codec == own && channels == 1,
        TvSound::Stereo => codec == own && channels <= 2,
        TvSound::Keep => match opt.format {
            TvFormat::Mp4 => matches!(codec, "aac" | "mp3" | "ac3" | "eac3"),
            TvFormat::Avi => matches!(codec, "mp3" | "ac3"),
        },
    };
    if copy {
        a.extend([format!("-c:a:{k}"), s("copy")]);
    } else {
        let encoder = match opt.format {
            TvFormat::Mp4 => "aac",
            TvFormat::Avi => "libmp3lame",
        };
        let out = if opt.sound == TvSound::Mono {
            1
        } else {
            channels.clamp(1, 2)
        };
        let rate = if opt.quality == Quality::High { "192k" } else { "160k" };
        a.extend([format!("-c:a:{k}"), s(encoder)]);
        a.extend([format!("-ac:a:{k}"), out.to_string()]);
        a.extend([format!("-ar:a:{k}"), s("48000")]);
        a.extend([format!("-b:a:{k}"), s(rate)]);
    }
    if let Some(title) = &track.title {
        a.extend([format!("-metadata:s:a:{k}"), format!("handler_name={title}")]);
    }
}

fn video_args(a: &mut Vec<String>, info: &MediaInfo, opt: &TvOptions, tools: TvTools) {
    let high = opt.quality == Quality::High;
    if opt.format == TvFormat::Avi {
        let q = if high { "2" } else { "4" };
        a.extend([s("-c:v"), s("mpeg4"), s("-vtag"), s("XVID"), s("-q:v"), s(q)]);
        a.extend([s("-pix_fmt"), s("yuv420p")]);
        return;
    }
    if tools.gpu {
        let cq = if high { "22" } else { "26" };
        a.extend([s("-c:v"), s("h264_nvenc"), s("-preset"), s("p5")]);
        a.extend([s("-rc"), s("vbr"), s("-cq"), s(cq), s("-b:v"), s("0")]);
    } else {
        let (preset, crf) = if high { ("medium", "18") } else { ("fast", "22") };
        a.extend([s("-c:v"), s("libx264"), s("-preset"), s(preset)]);
        a.extend([s("-crf"), s(crf)]);
    }
    a.extend([s("-maxrate"), s("20M"), s("-bufsize"), s("40M")]);
    a.extend([s("-profile:v"), s("high"), s("-pix_fmt"), s("yuv420p")]);
    // What Full HD TVs promise to play; a bigger or faster picture doesn't fit into it.
    let (w, h) = out_size(info, opt.max_height);
    if w <= 1920 && h <= 1080 && info.fps.is_some_and(|f| f <= 30.5) {
        a.extend([s("-level:v"), s("4.1")]);
    }
}

/// ffmpeg's arguments. `text` is the text subtitle to draw (taken out of the file before),
/// `srt` where the subtitle file goes. Pure.
pub fn tv_args(
    info: &MediaInfo,
    opt: &TvOptions,
    tools: TvTools,
    text: Option<&Path>,
    out: &Path,
    srt: Option<&Path>,
) -> Result<Vec<String>> {
    let sub = subtitle(info, opt)?;
    let tracks: Vec<&Track> = info.audio_tracks.iter().collect();
    let mut sound = pick(&tracks, &opt.audio);
    if sound.is_empty() && !tracks.is_empty() {
        return Err(VideoError::Media(MediaProblem::NoTrack));
    }
    if opt.format == TvFormat::Avi {
        sound.truncate(1);
    }
    let copy = copies_video(info, opt);
    let video = info.video_index.unwrap_or(0);
    let drawn = sub.filter(|t| opt.subtitles == TvSubtitles::Burn && t.picture);

    let mut a = base_args();
    if tools.gpu && !copy && drawn.is_none() {
        a.extend([s("-hwaccel"), s("cuda")]);
    }
    a.extend([s("-i"), path_arg(&info.path)]);
    if let Some(t) = drawn {
        // A Blu-ray's subtitles are drawn on a 16:9 picture, a film is often cut to less: as wide
        // as the film and level with its lower edge, they stay in the picture.
        let (w, _) = out_size(info, opt.max_height);
        let graph = format!(
            "[0:{video}]{}[base];[0:{}]scale={w}:-2[sub];[base][sub]overlay=x=(W-w)/2:y=H-h:eof_action=pass,format=yuv420p[v]",
            picture_filters(info, opt, tools).join(","),
            t.index,
        );
        a.extend([s("-filter_complex"), graph, s("-map"), s("[v]")]);
    } else {
        a.extend([s("-map"), format!("0:{video}")]);
    }
    for t in &sound {
        a.extend([s("-map"), format!("0:{}", t.index)]);
    }
    if copy {
        a.extend([s("-c:v"), s("copy")]);
    } else {
        if drawn.is_none() {
            let mut f = picture_filters(info, opt, tools);
            if let Some(p) = text {
                f.push(format!("subtitles='{}'", filter_path(p)));
            }
            f.push(s("format=yuv420p"));
            a.extend([s("-vf"), f.join(",")]);
        }
        video_args(&mut a, info, opt, tools);
    }
    for (k, t) in sound.iter().enumerate() {
        sound_args(&mut a, k, t, opt);
    }
    // Chapters would become a text track, which old TVs take for empty subtitles.
    a.extend([s("-map_chapters"), s("-1"), s("-sn"), s("-dn")]);
    if drawn.is_some()
        && let Some(d) = info.duration
    {
        // A picture subtitle can last longer than the film.
        a.extend([s("-t"), format!("{d:.3}")]);
    }
    if opt.format == TvFormat::Mp4 {
        a.extend(mov_flags());
    }
    a.extend([s("-f"), s(opt.format.ext()), path_arg(out)]);
    if let (Some(p), Some(t)) = (srt, sub) {
        a.extend([s("-map"), format!("0:{}", t.index)]);
        a.extend([s("-c:s"), s("srt"), s("-f"), s("srt"), path_arg(p)]);
    }
    Ok(a)
}

/// Whether NVIDIA's encoder really works here (ffmpeg lists it on computers without such a card
/// too): a few frames are encoded. Asked once per ffmpeg.
async fn nvenc_works(ffmpeg: &Path) -> bool {
    static KNOWN: Mutex<Option<HashMap<PathBuf, bool>>> = Mutex::new(None);
    let cached = KNOWN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new)
        .get(ffmpeg)
        .copied();
    if let Some(known) = cached {
        return known;
    }
    let works = crate::process::command(ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-f", "lavfi"])
        .args(["-i", "testsrc=size=640x360:rate=25:duration=0.2"])
        .args(["-pix_fmt", "yuv420p", "-c:v", "h264_nvenc", "-f", "null", "-"])
        .output()
        .await
        .is_ok_and(|o| o.status.success());
    KNOWN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new)
        .insert(ffmpeg.to_path_buf(), works);
    works
}

async fn has_filter(ffmpeg: &Path, name: &str) -> bool {
    crate::process::command(ffmpeg)
        .args(["-hide_banner", "-filters"])
        .output()
        .await
        .is_ok_and(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .any(|l| l.split_whitespace().nth(1) == Some(name))
        })
}

/// Take a text subtitle out into a temp file (the filter that draws it reads files best).
async fn extract(
    ffmpeg: &Path,
    info: &MediaInfo,
    track: &Track,
    cancel: &CancellationToken,
) -> Result<tempfile::TempPath> {
    let tmp = tempfile::Builder::new()
        .prefix("prism-sub-")
        .suffix(".ass")
        .tempfile()?
        .into_temp_path();
    let mut a = base_args();
    a.extend([s("-i"), path_arg(&info.path)]);
    a.extend([s("-map"), format!("0:{}", track.index)]);
    a.extend([s("-c:s"), s("ass"), s("-f"), s("ass"), path_arg(&tmp)]);
    run_mapped(ffmpeg, &a, None, (0.0, 0.0), false, &|_| {}, cancel).await?;
    Ok(tmp)
}

/// Make the TV's copy of `info` at `out`; returns where it went.
pub(crate) async fn prepare(
    ffmpeg: &Path,
    info: &MediaInfo,
    opt: &TvOptions,
    out: &Path,
    progress: ProgressFn<'_>,
    cancel: &CancellationToken,
) -> Result<PathBuf> {
    let encodes = !copies_video(info, opt);
    let mut tools = TvTools {
        gpu: encodes && opt.format == TvFormat::Mp4 && nvenc_works(ffmpeg).await,
        tonemap: encodes && is_hdr(info) && has_filter(ffmpeg, "zscale").await,
    };
    let text = match subtitle(info, opt)? {
        Some(t) if opt.subtitles == TvSubtitles::Burn && !t.picture => {
            Some(extract(ffmpeg, info, t, cancel).await?)
        }
        _ => None,
    };
    let tmp = temp_output(out);
    let srt = (opt.subtitles == TvSubtitles::File).then(|| tmp.with_extension("srt"));
    let res = loop {
        let args = tv_args(info, opt, tools, text.as_deref(), &tmp, srt.as_deref())?;
        let run = run_mapped(ffmpeg, &args, info.duration, (0.0, 1.0), false, progress, cancel);
        match run.await {
            // The graphics card gave up (busy, or not for this picture): the processor does it.
            Err(VideoError::ToolFailed { message, .. })
                if tools.gpu && !message.to_ascii_lowercase().contains("no space left") =>
            {
                tracing::warn!("NVENC failed, using the processor: {message}");
                tools.gpu = false;
            }
            r => break r,
        }
    };
    let res = match res {
        Ok(()) if tmp.is_file() => finish_output(&tmp, out),
        Ok(()) => Err(super::ffmpeg_failed("ffmpeg wrote no file")),
        Err(e) => Err(e),
    };
    if res.is_err() {
        discard(&tmp).await;
    }
    if let Some(srt) = srt {
        match &res {
            Ok(done) if srt.is_file() => {
                finish_output(&srt, &done.with_extension("srt"))?;
            }
            _ => discard(&srt).await,
        }
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::MediaKind;

    fn track(index: u32, codec: &str, language: &str, title: &str) -> Track {
        Track {
            index,
            codec: codec.into(),
            language: (!language.is_empty()).then(|| language.into()),
            title: (!title.is_empty()).then(|| title.into()),
            channels: Some(6),
            picture: codec == "hdmv_pgs_subtitle",
        }
    }

    fn film(codec: &str, w: u32, h: u32) -> MediaInfo {
        MediaInfo {
            path: PathBuf::from("/d/Film.mkv"),
            ext: "mkv".into(),
            kind: MediaKind::Video,
            width: Some(w),
            height: Some(h),
            fps: Some(23.976),
            duration: Some(100.0),
            video_codec: Some(codec.into()),
            video_index: Some(0),
            pix_fmt: Some("yuv420p".into()),
            has_audio: true,
            audio_tracks: vec![
                track(1, "ac3", "eng", ""),
                track(2, "ac3", "rus", "A"),
                track(3, "dts", "rus", "B"),
            ],
            subtitle_tracks: vec![
                track(4, "hdmv_pgs_subtitle", "rus", ""),
                track(5, "subrip", "rus", ""),
            ],
            ..Default::default()
        }
    }

    fn russian(title: Option<&str>) -> TrackChoice {
        TrackChoice {
            language: Some("rus".into()),
            title: title.map(Into::into),
            ..Default::default()
        }
    }

    fn options() -> TvOptions {
        TvOptions {
            max_height: Some(1080),
            audio: russian(None),
            subtitle: russian(None),
            ..Default::default()
        }
    }

    fn has(a: &[String], part: &[&str]) -> bool {
        a.windows(part.len())
            .any(|w| w.iter().zip(part).all(|(x, y)| x == y))
    }

    fn args(info: &MediaInfo, opt: &TvOptions, tools: TvTools) -> Vec<String> {
        tv_args(info, opt, tools, None, Path::new("/d/o.mp4"), None).unwrap()
    }

    #[test]
    fn tracks_by_language_and_title() {
        let f = film("h264", 1920, 1080);
        let all: Vec<&Track> = f.audio_tracks.iter().collect();
        let index = |c: &TrackChoice| pick(&all, c).iter().map(|t| t.index).collect::<Vec<_>>();
        assert_eq!(index(&russian(None)), [2]);
        assert_eq!(index(&russian(Some("B"))), [3]);
        assert_eq!(index(&russian(Some("gone"))), [2]);
        let ru = TrackChoice {
            language: Some("ru".into()),
            ..Default::default()
        };
        assert_eq!(index(&ru), [2], "two letters or three");
        let ja = TrackChoice {
            language: Some("jpn".into()),
            ..Default::default()
        };
        assert!(index(&ja).is_empty(), "never silently another language");
        let every = TrackChoice {
            all: true,
            ..Default::default()
        };
        assert_eq!(index(&every), [1, 2, 3]);
        // Nothing says which language is which: the same place, else the first.
        let plain = [track(1, "aac", "", ""), track(2, "aac", "", "")];
        let plain: Vec<&Track> = plain.iter().collect();
        let second = TrackChoice {
            position: 1,
            ..russian(None)
        };
        assert_eq!(pick(&plain, &second)[0].index, 2);
        assert_eq!(pick(&plain[..1], &second)[0].index, 1);
    }

    #[test]
    fn picture_stays_when_the_tv_can_show_it() {
        let a = args(&film("h264", 1920, 800), &options(), TvTools::default());
        assert!(has(&a, &["-map", "0:0", "-map", "0:2", "-c:v", "copy"]));
        assert!(has(&a, &["-c:a:0", "aac", "-ac:a:0", "1"]));
        let mut ten_bit = film("h264", 1920, 1080);
        ten_bit.pix_fmt = Some("yuv420p10le".into());
        assert!(!copies_video(&ten_bit, &options()));
        assert!(!copies_video(&film("hevc", 1920, 1080), &options()));
        assert!(!copies_video(&film("h264", 3840, 1600), &options()));
    }

    #[test]
    fn encodes_with_the_card_or_the_processor() {
        let f = film("hevc", 3840, 1600);
        let a = args(&f, &options(), TvTools::default());
        assert!(has(&a, &["-c:v", "libx264", "-preset", "fast", "-crf", "22"]));
        assert!(has(&a, &["-level:v", "4.1"]));
        assert_eq!(out_size(&f, Some(1080)), (1920, 800));
        let gpu = TvTools {
            gpu: true,
            tonemap: false,
        };
        let a = args(&f, &options(), gpu);
        assert!(has(&a, &["-hwaccel", "cuda", "-i"]));
        assert!(has(&a, &["-c:v", "h264_nvenc"]));
    }

    #[test]
    fn hdr_gets_normal_colours() {
        let mut f = film("hevc", 3840, 2160);
        f.transfer = Some("smpte2084".into());
        let tools = TvTools {
            gpu: false,
            tonemap: true,
        };
        let a = args(&f, &options(), tools);
        assert!(a.iter().any(|x| x.contains("tonemap=hable")));
        assert!(!args(&f, &options(), TvTools::default())
            .iter()
            .any(|x| x.contains("tonemap")));
    }

    #[test]
    fn subtitles_drawn_or_as_a_file() {
        let f = film("h264", 1920, 800);
        let mut o = options();
        o.subtitles = TvSubtitles::Burn;
        let a = args(&f, &o, TvTools::default());
        assert!(a.iter().any(|x| x.contains("[0:4]scale=1920:-2[sub]")));
        assert!(has(&a, &["-map", "[v]", "-map", "0:2"]));
        // Only text can go into a file.
        o.subtitles = TvSubtitles::File;
        let srt = Path::new("/d/o.srt");
        let out = Path::new("/d/o.mp4");
        let a = tv_args(&f, &o, TvTools::default(), None, out, Some(srt)).unwrap();
        assert!(has(&a, &["-map", "0:5", "-c:s", "srt", "-f", "srt", "/d/o.srt"]));
        assert!(has(&a, &["-c:v", "copy"]));
        let mut bare = f.clone();
        bare.subtitle_tracks.truncate(1);
        assert!(matches!(
            tv_args(&bare, &o, TvTools::default(), None, out, Some(srt)),
            Err(VideoError::Media(MediaProblem::NoSubtitles))
        ));
        assert_eq!(filter_path(Path::new("C:/a b/x.ass")), "C\\:/a b/x.ass");
    }

    #[test]
    fn avi_holds_one_track() {
        let mut o = options();
        o.format = TvFormat::Avi;
        o.audio.all = true;
        o.sound = TvSound::Keep;
        let a = args(&film("h264", 1280, 720), &o, TvTools::default());
        assert!(has(&a, &["-map", "0:0", "-map", "0:1", "-vf"]));
        assert!(has(&a, &["-c:v", "mpeg4", "-vtag", "XVID"]));
        assert!(has(&a, &["-c:a:0", "copy"]));
        assert!(has(&a, &["-f", "avi", "/d/o.mp4"]));
    }

    #[test]
    fn options_from_the_ui() {
        let o: TvOptions = serde_json::from_str(
            r#"{"format":"mp4","maxHeight":null,"audio":{"all":false,"language":"rus","title":null,"position":1},"sound":"keep","subtitles":"file","quality":"high","dest":{"type":"desktop","folder":"TV"},"label":"TV"}"#,
        )
        .unwrap();
        assert_eq!(o.max_height, None);
        assert_eq!(o.sound, TvSound::Keep);
        assert_eq!(o.dest, TvDest::Desktop { folder: "TV".into() });
        assert_eq!(o.audio.position, 1);
    }
}
