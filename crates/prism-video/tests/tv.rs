//! The TV copy on real files made with ffmpeg's own sources. Skipped when there's no ffmpeg.

use std::path::{Path, PathBuf};
use std::process::Command;

use prism_video::media::tv::{TrackChoice, TvFormat, TvOptions, TvSound, TvSubtitles};
use prism_video::media::{MediaInfo, MediaProblem};
use prism_video::tools::which;
use prism_video::{CancellationToken, VideoError, VideoOptions, VideoService};

fn setup() -> Option<(VideoService, PathBuf, tempfile::TempDir)> {
    let Some(exe) = which(&format!("ffmpeg{}", std::env::consts::EXE_SUFFIX)) else {
        assert!(std::env::var_os("CI").is_none(), "CI needs ffmpeg");
        return None;
    };
    let tools = tempfile::tempdir().unwrap();
    let opts = VideoOptions {
        ffmpeg_path: exe.parent().map(Path::to_path_buf),
        ..Default::default()
    };
    Some((
        VideoService::new(tools.keep(), opts),
        exe,
        tempfile::tempdir().unwrap(),
    ))
}

fn make(exe: &Path, args: &[&str], out: &Path) {
    let r = Command::new(exe)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"])
        .args(args)
        .arg(out)
        .output()
        .unwrap();
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
}

const SOUNDS: &[&str] = &[
    "-f", "lavfi", "-i", "sine=frequency=300:duration=3",
    "-f", "lavfi", "-i", "sine=frequency=600:duration=3",
];

/// A film with an English and a Russian track and Russian subtitles.
fn film(exe: &Path, dir: &Path, name: &str, size: &str, video: &[&str], first: &str) -> PathBuf {
    let srt = dir.join("in.srt");
    std::fs::write(&srt, "1\n00:00:00,500 --> 00:00:02,500\nПривет, телевизор\n").unwrap();
    let out = dir.join(name);
    let src = format!("testsrc2=size={size}:rate=24:duration=3");
    let second = if first == "eng" { "rus" } else { "eng" };
    let (a, b) = (format!("language={first}"), format!("language={second}"));
    let srt = srt.to_string_lossy().into_owned();
    let mut args = vec!["-f", "lavfi", "-i", &src];
    args.extend(SOUNDS);
    args.extend(["-i", &srt, "-map", "0:v", "-map", "1:a", "-map", "2:a", "-map", "3:s"]);
    args.extend(video);
    args.extend(["-c:a", "ac3", "-ac", "6", "-c:s", "srt"]);
    args.extend(["-metadata:s:a:0", &a, "-metadata:s:a:1", &b, "-metadata:s:s:0", "language=rus"]);
    make(exe, &args, &out);
    out
}

fn options() -> TvOptions {
    let russian = TrackChoice {
        language: Some("rus".into()),
        ..Default::default()
    };
    TvOptions {
        max_height: Some(1080),
        audio: russian.clone(),
        subtitle: russian,
        ..Default::default()
    }
}

async fn run(svc: &VideoService, input: &Path, opt: &TvOptions, out: &str) -> Result<MediaInfo, VideoError> {
    let info = svc.media_inspect(input).await?;
    let out = input.with_file_name(out);
    let cancel = CancellationToken::new();
    let made = svc.media_tv(&info, opt, &out, &|_| {}, &cancel).await?;
    let left: Vec<_> = std::fs::read_dir(input.parent().unwrap())
        .unwrap()
        .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains("prismtmp"))
        .collect();
    assert!(left.is_empty(), "temp files stay behind");
    svc.media_inspect(&made).await
}

const H264: &[&str] = &["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p"];
const TEN_BIT: &[&str] = &["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p10le"];

#[tokio::test]
async fn copies_the_picture_and_finds_the_language_in_every_episode() {
    let Some((svc, exe, work)) = setup() else { return };
    for (k, first) in ["eng", "rus"].iter().enumerate() {
        let f = film(&exe, work.path(), &format!("Серия {k}.mkv"), "1280x720", H264, first);
        let r = run(&svc, &f, &options(), &format!("tv {k}.mp4")).await.unwrap();
        assert_eq!(r.video_codec.as_deref(), Some("h264"));
        assert_eq!(r.audio_tracks.len(), 1);
        let a = &r.audio_tracks[0];
        assert_eq!((a.codec.as_str(), a.channels), ("aac", Some(1)));
        assert_eq!(a.language.as_deref(), Some("rus"));
        assert!(r.subtitle_tracks.is_empty());
        assert!((r.duration.unwrap() - 3.0).abs() < 0.3);
    }
}

#[tokio::test]
async fn ten_bit_and_4k_become_playable() {
    let Some((svc, exe, work)) = setup() else { return };
    let f = film(&exe, work.path(), "ten.mkv", "1280x720", TEN_BIT, "eng");
    let r = run(&svc, &f, &options(), "ten.mp4").await.unwrap();
    assert_eq!(r.pix_fmt.as_deref(), Some("yuv420p"));
    let f = film(&exe, work.path(), "big.mkv", "3840x1600", H264, "eng");
    let r = run(&svc, &f, &options(), "big.mp4").await.unwrap();
    assert_eq!((r.width, r.height), (Some(1920), Some(800)));
}

#[tokio::test]
async fn hdr_becomes_normal() {
    let Some((svc, exe, work)) = setup() else { return };
    let hdr = [
        TEN_BIT,
        &["-color_primaries", "bt2020", "-color_trc", "smpte2084", "-colorspace", "bt2020nc"],
    ]
    .concat();
    let f = film(&exe, work.path(), "hdr.mkv", "1280x720", &hdr, "eng");
    let info = svc.media_inspect(&f).await.unwrap();
    assert_eq!(info.transfer.as_deref(), Some("smpte2084"));
    let r = run(&svc, &f, &options(), "hdr.mp4").await.unwrap();
    assert_eq!(r.pix_fmt.as_deref(), Some("yuv420p"));
    assert_ne!(r.transfer.as_deref(), Some("smpte2084"));
    // A file that says it's HDR but not with which colours.
    let partly = [TEN_BIT, &["-color_trc", "smpte2084"]].concat();
    let f = film(&exe, work.path(), "partly.mkv", "1280x720", &partly, "eng");
    let r = run(&svc, &f, &options(), "partly.mp4").await.unwrap();
    assert_eq!(r.pix_fmt.as_deref(), Some("yuv420p"));
}

#[tokio::test]
async fn subtitles_and_avi() {
    let Some((svc, exe, work)) = setup() else { return };
    let f = film(&exe, work.path(), "s.mkv", "1280x720", H264, "eng");
    let mut o = options();
    o.subtitles = TvSubtitles::File;
    run(&svc, &f, &o, "file.mp4").await.unwrap();
    let text = std::fs::read_to_string(work.path().join("file.srt")).unwrap();
    assert!(text.contains("Привет, телевизор"));
    o.subtitles = TvSubtitles::Burn;
    let r = run(&svc, &f, &o, "burn.mp4").await.unwrap();
    assert!(r.subtitle_tracks.is_empty());
    o.format = TvFormat::Avi;
    o.max_height = Some(480);
    o.sound = TvSound::Stereo;
    let r = run(&svc, &f, &o, "old.avi").await.unwrap();
    assert_eq!(r.video_codec.as_deref(), Some("mpeg4"));
    assert_eq!(r.audio_codec.as_deref(), Some("mp3"));
    assert_eq!(r.height, Some(480));
}

#[tokio::test]
async fn a_missing_language_is_said() {
    let Some((svc, exe, work)) = setup() else { return };
    let f = film(&exe, work.path(), "m.mkv", "640x360", H264, "eng");
    let mut o = options();
    o.audio.language = Some("jpn".into());
    let r = run(&svc, &f, &o, "m.mp4").await;
    assert!(matches!(r, Err(VideoError::Media(MediaProblem::NoTrack))));
}
