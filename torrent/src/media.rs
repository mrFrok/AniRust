// SPDX-License-Identifier: GPL-3.0-or-later

//! What is inside the chosen file, and which track to play.
//!
//! TorrServer's `/ffp` endpoint runs ffprobe over the torrent's own HTTP
//! stream. That is the authoritative answer to "does this release have
//! AniDub?" — a tracker title is only a hint. The same answer also gives the
//! opening chapter, the real bitrate and the subtitle format.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Deserialize;

use crate::candidate::{TorrentCandidate, normalize};
use crate::query::{SubtitleLanguage, Voice, known_group};
use crate::types::{Codec, SkipRange};

#[derive(Debug, Clone, Default, Deserialize)]
pub struct MediaInfo {
    #[serde(default)]
    pub streams: Vec<Stream>,
    #[serde(default)]
    pub format: Format,
    #[serde(default)]
    pub chapters: Vec<Chapter>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Stream {
    #[serde(default)]
    pub index: i64,
    #[serde(default)]
    pub codec_type: String,
    #[serde(default)]
    pub codec_name: String,
    #[serde(default)]
    pub profile: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub pix_fmt: String,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub bit_rate: Option<u64>,
    #[serde(default)]
    pub channels: u32,
    #[serde(default)]
    pub channel_layout: String,
    #[serde(default)]
    pub avg_frame_rate: String,
    #[serde(default)]
    pub r_frame_rate: String,
    #[serde(default)]
    pub color_transfer: String,
    #[serde(default)]
    pub color_primaries: String,
    #[serde(default)]
    pub tags: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub disposition: Disposition,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Disposition {
    #[serde(default)]
    pub default: i32,
    #[serde(default)]
    pub forced: i32,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Format {
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub bit_rate: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub duration: Option<f64>,
    #[serde(default)]
    pub format_name: String,
    #[serde(default)]
    pub tags: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Chapter {
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub start_time: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub end_time: Option<f64>,
    #[serde(default)]
    pub tags: BTreeMap<String, serde_json::Value>,
}

fn de_opt_u64<'de, D>(deserializer: D) -> std::result::Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| match value {
        serde_json::Value::String(text) => text.trim().parse().ok(),
        serde_json::Value::Number(number) => number.as_u64(),
        _ => None,
    }))
}

fn de_opt_f64<'de, D>(deserializer: D) -> std::result::Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| match value {
        serde_json::Value::String(text) => text.trim().parse().ok(),
        serde_json::Value::Number(number) => number.as_f64(),
        _ => None,
    }))
}

/// One audio or subtitle track, as ffprobe sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    /// ffprobe's stream index. mpv numbers tracks by kind, so this is for
    /// reading, not for `aid`/`sid`.
    pub index: i64,
    pub language: String,
    pub title: String,
    pub codec: String,
    pub channels: u32,
    pub bit_rate: Option<u64>,
    pub default: bool,
    pub forced: bool,
}

impl Track {
    #[must_use]
    pub fn label(&self) -> String {
        let title = self.title.trim();
        let language = self.language.trim();
        match (title.is_empty(), language.is_empty()) {
            (false, false) => format!("{title} [{language}]"),
            (false, true) => title.to_owned(),
            (true, false) => language.to_owned(),
            (true, true) => self.codec.clone(),
        }
    }

    #[must_use]
    pub fn is_russian(&self) -> bool {
        matches!(
            self.language.trim().to_lowercase().as_str(),
            "ru" | "rus" | "russian" | "рус" | "русский"
        )
    }

    #[must_use]
    pub fn is_japanese(&self) -> bool {
        matches!(
            self.language.trim().to_lowercase().as_str(),
            "ja" | "jpn" | "jap" | "japanese" | "японский"
        )
    }

    #[must_use]
    pub fn is_ass(&self) -> bool {
        matches!(self.codec.trim().to_lowercase().as_str(), "ass" | "ssa")
    }

    fn text(&self) -> String {
        normalize(&format!("{} {}", self.title, self.language))
    }
}

impl MediaInfo {
    #[must_use]
    pub fn video(&self) -> Option<&Stream> {
        self.streams
            .iter()
            .find(|stream| stream.codec_type == "video")
    }

    #[must_use]
    pub fn height(&self) -> u32 {
        self.video().map_or(0, |video| video.height)
    }

    #[must_use]
    pub fn codec(&self) -> Codec {
        match self
            .video()
            .map(|video| video.codec_name.to_ascii_lowercase())
        {
            Some(name) if name.contains("hevc") || name == "h265" => Codec::Hevc,
            Some(name) if name.contains("av1") => Codec::Av1,
            Some(name) if name.contains("h264") || name == "avc1" => Codec::Avc,
            _ => Codec::Unknown,
        }
    }

    #[must_use]
    pub fn bit_depth(&self) -> Option<u8> {
        let pix_fmt = self.video()?.pix_fmt.to_ascii_lowercase();
        if pix_fmt.contains("10le") || pix_fmt.contains("p010") || pix_fmt.contains("10be") {
            Some(10)
        } else if pix_fmt.contains("12le") || pix_fmt.contains("p012") {
            Some(12)
        } else if pix_fmt.contains("p") {
            Some(8)
        } else {
            None
        }
    }

    #[must_use]
    pub fn hdr(&self) -> bool {
        let video = self.video();
        video.is_some_and(|video| {
            matches!(video.color_transfer.as_str(), "smpte2084" | "arib-std-b67")
                || video.color_primaries == "bt2020"
        })
    }

    #[must_use]
    pub fn duration(&self) -> Option<Duration> {
        self.format.duration.map(Duration::from_secs_f64)
    }

    #[must_use]
    pub fn bit_rate(&self) -> Option<u64> {
        self.video()
            .and_then(|video| video.bit_rate)
            .or(self.format.bit_rate)
    }

    #[must_use]
    pub fn fps(&self) -> Option<f64> {
        let video = self.video()?;
        parse_rate(&video.avg_frame_rate).or_else(|| parse_rate(&video.r_frame_rate))
    }

    /// Bits per pixel per frame: the number MediaInfo prints as
    /// "Бит/(Пиксели*Кадры)". A better cross-release comparison than raw size
    /// or raw bitrate, because it accounts for resolution and frame rate.
    #[must_use]
    pub fn bpp(&self) -> Option<f32> {
        let video = self.video()?;
        let bitrate = self.bit_rate()? as f32;
        let pixels = (video.width as f32) * (video.height as f32);
        let fps = self.fps().unwrap_or(23.976) as f32;
        (pixels > 0.0 && fps > 0.0).then_some(bitrate / pixels / fps)
    }

    #[must_use]
    pub fn opening(&self) -> Option<SkipRange> {
        self.chapters.iter().find_map(|chapter| {
            let title = tag(&chapter.tags, "title")
                .unwrap_or_default()
                .to_lowercase();
            let opening = title.contains("opening") || title.contains("опенинг");
            opening.then(|| SkipRange {
                start: chapter.start_time.unwrap_or(0.0).max(0.0) as u32,
                end: chapter.end_time.unwrap_or(0.0).max(0.0) as u32,
            })
        })
    }

    #[must_use]
    pub fn audio_tracks(&self) -> Vec<Track> {
        self.streams
            .iter()
            .filter(|stream| stream.codec_type == "audio")
            .map(track_from)
            .collect()
    }

    #[must_use]
    pub fn subtitle_tracks(&self) -> Vec<Track> {
        self.streams
            .iter()
            .filter(|stream| stream.codec_type == "subtitle")
            .map(track_from)
            .collect()
    }

    /// The audio the chosen voice-over requires. A dub is a hard match: when
    /// the file does not carry that studio, `None` means this release cannot
    /// serve the request, and the caller moves to the next one.
    #[must_use]
    pub fn select_audio(&self, voice: &Voice, candidate: &TorrentCandidate) -> Option<Track> {
        let audio = self.audio_tracks();
        match voice {
            Voice::Subtitles { .. } => audio
                .iter()
                .find(|track| track.is_japanese())
                // An unlabelled or "und" track is usually the original too;
                // a file with only a Russian dub is a dub release, not a
                // subtitle release, and the caller should use another source.
                .or_else(|| {
                    audio.iter().find(|track| {
                        matches!(
                            track.language.trim().to_ascii_lowercase().as_str(),
                            "" | "und"
                        )
                    })
                })
                .cloned(),
            Voice::Dub { name } => {
                // A named track is the first evidence; a generic "Дубляжная"
                // is accepted only when the release's own name names the
                // studio and there is exactly one Russian track to be it.
                if let Some(exact) = audio.iter().find(|track| audio_matches(track, name)) {
                    return Some(exact.clone());
                }

                let russian: Vec<&Track> =
                    audio.iter().filter(|track| track.is_russian()).collect();
                let named = candidate.parsed.names_audio(name);
                // A track called "AniDUB" is evidence for another studio, not
                // for the one asked about. When the release's own name names
                // the requested studio and there is exactly one Russian track,
                // that track is it — even when its title is the voice actors'
                // credit ("Eladiel & Zendos & Lupin") rather than a studio.
                // Several Russian tracks are not evidence for any of them.
                if named {
                    let wanted = known_group(name);
                    // A track that names another studio is not a candidate. A
                    // track with no studio in its title (a generic "Дубляжная"
                    // or the voice actors' credit) is. Exactly one such track
                    // can be the requested studio; several are ambiguous.
                    let eligible: Vec<&Track> = russian
                        .iter()
                        .copied()
                        .filter(|track| match (known_group(&track.title), wanted.as_ref()) {
                            (Some(actual), Some(wanted)) => actual == *wanted,
                            (Some(_), None) => false,
                            (None, _) => true,
                        })
                        .collect();
                    if eligible.len() == 1 {
                        return Some(eligible[0].clone());
                    }
                }
                None
            }
        }
    }

    /// The subtitle track the chosen track asks for. A Forced-only set is not
    /// a translation of the dialogue; it is signs and songs, so it does not
    /// count as subtitles here. External subtitle files are handled by the
    /// service, because they are not inside this file.
    #[must_use]
    pub fn select_subtitle(&self, voice: &Voice) -> Option<Track> {
        let Voice::Subtitles { language, group } = voice else {
            return None;
        };

        let mut tracks: Vec<Track> = self
            .subtitle_tracks()
            .into_iter()
            .filter(|track| language_matches(*language, track))
            .filter(|track| !track.forced && !is_signs_track(track))
            .collect();

        if tracks.is_empty() {
            return None;
        }

        tracks.sort_by(|a, b| {
            subtitle_score(b, *language, group.as_deref())
                .partial_cmp(&subtitle_score(a, *language, group.as_deref()))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        tracks.into_iter().next()
    }
}

fn language_matches(language: SubtitleLanguage, track: &Track) -> bool {
    language.matches(&track.language)
        || (track.language.trim().is_empty() && language.matches(&track.title))
}

fn is_signs_track(track: &Track) -> bool {
    let title = track.title.to_lowercase();
    title.contains("sign")
        || title.contains("надпис")
        || title.contains("song")
        || title.contains("песн")
}

fn subtitle_score(track: &Track, language: SubtitleLanguage, group: Option<&str>) -> f32 {
    let mut score = 0.0;
    if language.matches(&track.language) {
        score += 0.5;
    }
    if let Some(group) = group {
        let wanted = normalize(group);
        if !wanted.is_empty() && track.text().contains(&wanted) {
            score += 0.5;
        }
    }
    if track.is_ass() {
        score += 0.2;
    }
    if track.default {
        score += 0.1;
    }
    let title = track.title.to_lowercase();
    if title.contains("full") || title.contains("полный") {
        score += 0.1;
    }
    score
}

fn audio_matches(track: &Track, studio: &str) -> bool {
    let text = track.text();
    let track_group = known_group(&text);
    let studio_group = known_group(studio);

    if let (Some(track_group), Some(studio_group)) = (track_group, studio_group) {
        return track_group == studio_group;
    }

    let studio = normalize(studio);
    if studio.is_empty() {
        return false;
    }
    // One- and two-letter names such as Rutor's "L" (LostFilm) are too short
    // for a substring test; require a whole token so "AniLiberty" does not
    // become evidence for it.
    if studio.len() < 3 {
        return text.split_whitespace().any(|word| word == studio);
    }
    text.contains(&studio) || studio.split_whitespace().all(|word| text.contains(word))
}

fn track_from(stream: &Stream) -> Track {
    Track {
        index: stream.index,
        language: tag(&stream.tags, "language").unwrap_or_default(),
        title: tag(&stream.tags, "title")
            .or_else(|| tag(&stream.tags, "handler_name"))
            .unwrap_or_default(),
        codec: stream.codec_name.clone(),
        channels: stream.channels,
        bit_rate: stream.bit_rate,
        default: stream.disposition.default != 0,
        forced: stream.disposition.forced != 0,
    }
}

fn tag(tags: &BTreeMap<String, serde_json::Value>, name: &str) -> Option<String> {
    tags.get(name)
        .and_then(|value| value.as_str())
        .map(str::to_owned)
}

fn parse_rate(value: &str) -> Option<f64> {
    let (numerator, denominator) = value.split_once('/')?;
    let numerator: f64 = numerator.trim().parse().ok()?;
    let denominator: f64 = denominator.trim().parse().ok()?;
    (denominator > 0.0).then_some(numerator / denominator)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::candidate::{TorrentLink, parse_title};
    use crate::types::{InfoHash, Tracker};

    const FFPROBE: &str = r#"
    {
      "streams": [
        {"index": 0, "codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080,
         "pix_fmt": "yuv420p", "avg_frame_rate": "24000/1001", "bit_rate": "8000000",
         "color_transfer": "bt709", "color_primaries": "bt709", "disposition": {"default": 1}},
        {"index": 1, "codec_type": "audio", "codec_name": "aac", "channels": 2, "bit_rate": "255000",
         "tags": {"language": "rus", "title": "Дубляжная"}, "disposition": {"default": 1}},
        {"index": 2, "codec_type": "audio", "codec_name": "aac", "channels": 2, "bit_rate": "192000",
         "tags": {"language": "rus", "title": "AniLiberty"}},
        {"index": 3, "codec_type": "audio", "codec_name": "aac", "channels": 2, "bit_rate": "192000",
         "tags": {"language": "eng", "title": "English"}},
        {"index": 4, "codec_type": "audio", "codec_name": "aac", "channels": 2, "bit_rate": "253000",
         "tags": {"language": "jpn", "title": "Japanese"}},
        {"index": 5, "codec_type": "subtitle", "codec_name": "ass",
         "tags": {"language": "rus", "title": "Russian | Forced | Crunchyroll"}, "disposition": {"forced": 1}},
        {"index": 6, "codec_type": "subtitle", "codec_name": "ass",
         "tags": {"language": "rus", "title": "Russian | Full | Crunchyroll"}},
        {"index": 7, "codec_type": "subtitle", "codec_name": "ass",
         "tags": {"language": "eng", "title": "English | Full | Crunchyroll"}}
      ],
      "format": {"duration": "1433.000000", "bit_rate": "8927000", "format_name": "matroska,webm"},
      "chapters": [
        {"start_time": "0.000000", "end_time": "99.000000", "tags": {"title": "Prologue"}},
        {"start_time": "99.000000", "end_time": "179.000000", "tags": {"title": "Opening"}},
        {"start_time": "179.000000", "end_time": "1334.000000", "tags": {"title": "Episode"}}
      ]
    }
    "#;

    fn info() -> MediaInfo {
        serde_json::from_str(FFPROBE).expect("the fixture is valid ffprobe output")
    }

    fn candidate(title: &str) -> TorrentCandidate {
        let mut candidate = TorrentCandidate::new(
            Tracker::Rutor,
            title,
            TorrentLink::Magnet("magnet:?xt=urn:btih:abcdef".to_owned()),
        );
        candidate.info_hash = InfoHash::new("abcdef");
        candidate.parsed = parse_title(title, None);
        candidate
    }

    #[test]
    fn reads_picture_sound_and_chapters() {
        let info = info();
        assert_eq!(info.height(), 1080);
        assert_eq!(info.codec(), Codec::Avc);
        assert_eq!(info.bit_depth(), Some(8));
        assert_eq!(info.fps().unwrap().round(), 24.0);
        assert!(info.bpp().unwrap() > 0.1);
        assert_eq!(
            info.opening(),
            Some(SkipRange {
                start: 99,
                end: 179
            })
        );
    }

    #[test]
    fn a_named_studio_track_is_chosen() {
        let info = info();
        let track = info
            .select_audio(
                &Voice::Dub {
                    name: "AniLibria".to_owned(),
                },
                &candidate("Show [BDRip 1080p] | AniLibria"),
            )
            .unwrap();
        assert_eq!(track.title, "AniLiberty");
    }

    #[test]
    fn a_credit_title_still_matches_the_release_studio() {
        let mut info = info();
        // One Russian track, with the voice actors' credit rather than a
        // studio name. The real AniLibria torrent looks like this.
        info.streams.retain(|stream| stream.index != 2);
        for stream in &mut info.streams {
            if stream.index == 1 {
                stream.tags.insert(
                    "title".to_owned(),
                    serde_json::json!("Eladiel & Zendos & Lupin"),
                );
            }
        }
        let track = info
            .select_audio(
                &Voice::Dub {
                    name: "AniLibria".to_owned(),
                },
                &candidate("Show [HDTVRip 720p] | AniLibria"),
            )
            .unwrap();
        assert_eq!(track.title, "Eladiel & Zendos & Lupin");
    }

    #[test]
    fn a_generic_russian_track_is_chosen_only_when_the_release_names_the_studio() {
        let info = info();
        let track = info
            .select_audio(
                &Voice::Dub {
                    name: "AniDUB".to_owned(),
                },
                &candidate("Show [BDRip 1080p] | AniDUB"),
            )
            .unwrap();
        assert_eq!(track.title, "Дубляжная");
    }

    #[test]
    fn a_studio_that_is_not_in_the_file_is_not_guessed() {
        let info = info();
        let track = info.select_audio(
            &Voice::Dub {
                name: "Studio Band".to_owned(),
            },
            &candidate("Show [BDRip 1080p] | AniDUB, AniLibria"),
        );
        assert!(track.is_none());
    }

    #[test]
    fn subtitles_prefer_full_ass_over_forced() {
        let info = info();
        let track = info
            .select_subtitle(&Voice::Subtitles {
                language: SubtitleLanguage::Russian,
                group: Some("Crunchyroll".to_owned()),
            })
            .unwrap();
        assert_eq!(track.index, 6);
        assert!(track.is_ass());
    }

    #[test]
    fn subtitles_in_a_language_that_is_not_there_are_not_borrowed() {
        let english = info();
        let track = english.select_subtitle(&Voice::Subtitles {
            language: SubtitleLanguage::English,
            group: None,
        });
        assert!(track.is_some());
        assert_eq!(track.unwrap().index, 7);

        let any = info();
        assert!(
            any.select_subtitle(&Voice::Subtitles {
                language: SubtitleLanguage::Any,
                group: None,
            })
            .is_some()
        );
    }

    #[test]
    fn a_dub_does_not_turn_on_subtitles_by_itself() {
        let info = info();
        assert!(
            info.select_subtitle(&Voice::Dub {
                name: "AniDUB".to_owned()
            })
            .is_none()
        );
    }

    #[test]
    fn a_one_letter_studio_is_not_matched_by_substring() {
        let info = info();
        let track = info.select_audio(
            &Voice::Dub {
                name: "L".to_owned(),
            },
            &candidate("Show [BDRip 1080p] | L"),
        );
        assert!(
            track.is_none(),
            "L must not match AniLiberty just because it contains an l"
        );
    }

    #[test]
    fn a_subtitle_viewer_needs_the_original_audio_track() {
        const DUB_ONLY: &str = r#"{
          "streams": [
            {"index": 0, "codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080},
            {"index": 1, "codec_type": "audio", "codec_name": "aac",
             "tags": {"language": "rus", "title": "Дубляжная"}}
          ],
          "format": {"duration": "1400"}
        }"#;
        let info: MediaInfo = serde_json::from_str(DUB_ONLY).unwrap();
        let track = info.select_audio(
            &Voice::Subtitles {
                language: SubtitleLanguage::Russian,
                group: None,
            },
            &candidate("Show [BDRip 1080p]"),
        );
        assert!(track.is_none(), "a Russian dub is not original audio");
    }
}
