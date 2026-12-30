//! YouTube transcripts for scraped watch pages.
//!
//! The caption URLs in the watch page carry `exp=xpe` and answer with an
//! empty body unless the request proves it ran the web player. The Android
//! app's player API (a POST) returns caption URLs without that requirement,
//! so [`add_transcript`] asks it for the tracks, picks the one in the
//! video's spoken language and appends it to the extraction.

use std::fmt::Write as _;

use serde_json::{Value, json};
use webclaw_core::ExtractionResult;

use crate::fetcher::Fetcher;

const PLAYER_API: &str = "https://www.youtube.com/youtubei/v1/player?prettyPrint=false";
const APP_VERSION: &str = "20.10.38";
const PARAGRAPH_SECS: f64 = 60.0;

/// What [`add_transcript`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscriptOutcome {
    /// The transcript was appended.
    Added,
    /// YouTube answered and the video has no caption track.
    NoCaptions,
    /// The player API or the caption track did not answer usably.
    Unavailable,
}

/// Append the transcript of the YouTube video at `url` to `extraction`'s
/// markdown and plain text. Unless it returns
/// [`TranscriptOutcome::Added`], `extraction` is left untouched.
pub async fn add_transcript(
    fetcher: &dyn Fetcher,
    url: &str,
    extraction: &mut ExtractionResult,
) -> TranscriptOutcome {
    let Some(video_id) = video_id(url) else {
        return TranscriptOutcome::NoCaptions;
    };
    let Some(player) = app_player(fetcher, &video_id).await else {
        return TranscriptOutcome::Unavailable;
    };
    let Some(track) = transcript_track(&player) else {
        return TranscriptOutcome::NoCaptions;
    };
    match fetch_transcript(fetcher, track).await {
        Some(transcript) => {
            append(extraction, &transcript);
            TranscriptOutcome::Added
        }
        None => TranscriptOutcome::Unavailable,
    }
}

struct Transcript {
    name: String,
    paragraphs: Vec<String>,
}

async fn fetch_transcript(fetcher: &dyn Fetcher, track: &Value) -> Option<Transcript> {
    let resp = fetcher
        .fetch(&json3_url(track.get("baseUrl")?.as_str()?)?)
        .await
        .ok()?;
    if resp.status != 200 {
        return None;
    }
    let paragraphs = paragraphs(&segments(&resp.html)?);
    if paragraphs.is_empty() {
        return None;
    }
    let name = track
        .pointer("/name/simpleText")
        .or_else(|| track.pointer("/name/runs/0/text"))
        .or_else(|| track.get("languageCode"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    Some(Transcript { name, paragraphs })
}

fn append(extraction: &mut ExtractionResult, transcript: &Transcript) {
    let body = transcript.paragraphs.join("\n\n");
    let content = &mut extraction.content;
    let markdown = content.markdown.trim_end();
    let mut md = String::with_capacity(markdown.len() + body.len() + 64);
    md.push_str(markdown);
    md.push_str("\n\n## Transcript\n\n");
    if !transcript.name.is_empty() {
        let _ = write!(md, "*{}*\n\n", transcript.name);
    }
    md.push_str(&body);
    content.markdown = md;
    let text = content.plain_text.trim_end();
    content.plain_text = if text.is_empty() {
        body.clone()
    } else {
        format!("{text}\n\n{body}")
    };
    extraction.metadata.word_count += body.split_whitespace().count();
}

fn video_id(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?.trim_start_matches("www.");
    let id = match host {
        "youtu.be" => parsed.path_segments()?.next()?.to_string(),
        "youtube.com" | "m.youtube.com" if parsed.path() == "/watch" => parsed
            .query_pairs()
            .find(|(k, _)| k == "v")
            .map(|(_, v)| v.into_owned())?,
        _ => return None,
    };
    let valid = !id.is_empty()
        && id.len() <= 32
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    valid.then_some(id)
}

async fn app_player(fetcher: &dyn Fetcher, video_id: &str) -> Option<Value> {
    let body = json!({
        "context": {"client": {
            "clientName": "ANDROID",
            "clientVersion": APP_VERSION,
            "androidSdkVersion": 30,
            "hl": "en",
        }},
        "videoId": video_id,
    })
    .to_string();
    let agent = format!("com.google.android.youtube/{APP_VERSION} (Linux; U; Android 11) gzip");
    let resp = fetcher
        .post_json(PLAYER_API, &body, &[("user-agent", &agent)])
        .await
        .ok()?;
    if resp.status != 200 {
        return None;
    }
    serde_json::from_str(&resp.html).ok()
}

fn transcript_track(player: &Value) -> Option<&Value> {
    let renderer = player.pointer("/captions/playerCaptionsTracklistRenderer")?;
    let tracks = renderer.get("captionTracks")?.as_array()?;
    let audio_index = renderer
        .get("defaultAudioTrackIndex")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let spoken = renderer
        .pointer(&format!("/audioTracks/{audio_index}"))
        .and_then(|a| {
            a.get("defaultCaptionTrackIndex")
                .or_else(|| a.pointer("/captionTrackIndices/0"))
        })
        .and_then(Value::as_u64)
        .and_then(|i| tracks.get(usize::try_from(i).ok()?));
    spoken
        .or_else(|| tracks.iter().find(|t| t.get("kind").is_none()))
        .or(tracks.first())
        .filter(|t| t.get("baseUrl").is_some_and(Value::is_string))
}

fn json3_url(base: &str) -> Option<String> {
    let (path, query) = base.split_once('?')?;
    let mut params: Vec<&str> = query
        .split('&')
        .filter(|p| !p.starts_with("fmt="))
        .collect();
    params.push("fmt=json3");
    Some(format!("{path}?{}", params.join("&")))
}

fn segments(json3: &str) -> Option<Vec<(f64, String)>> {
    let doc: Value = serde_json::from_str(json3).ok()?;
    let segments = doc
        .get("events")?
        .as_array()?
        .iter()
        .filter_map(|e| {
            let raw: String = e
                .get("segs")?
                .as_array()?
                .iter()
                .filter_map(|s| s.get("utf8")?.as_str())
                .collect();
            let text = raw.split_whitespace().collect::<Vec<_>>().join(" ");
            let start = e.get("tStartMs").and_then(Value::as_f64).unwrap_or(0.0) / 1000.0;
            (!text.is_empty()).then_some((start, text))
        })
        .collect();
    Some(segments)
}

fn paragraphs(segments: &[(f64, String)]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut opened = f64::NEG_INFINITY;
    for (start, text) in segments {
        match out.last_mut() {
            Some(p) if start - opened < PARAGRAPH_SECS => {
                p.push(' ');
                p.push_str(text);
            }
            _ => {
                opened = *start;
                out.push(format!("[{}] {text}", timestamp(*start)));
            }
        }
    }
    out
}

fn timestamp(secs: f64) -> String {
    let total = secs.max(0.0) as u64;
    let (h, m, s) = (total / 3600, total % 3600 / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::FetchResult;
    use crate::error::FetchError;

    fn recorded(name: &str) -> String {
        std::fs::read_to_string(format!("testdata/youtube/{name}")).unwrap()
    }

    #[test]
    fn video_id_from_watch_and_short_links() {
        for (url, id) in [
            (
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
                Some("dQw4w9WgXcQ"),
            ),
            (
                "https://youtube.com/watch?feature=share&v=abc_-1&t=10s",
                Some("abc_-1"),
            ),
            ("https://m.youtube.com/watch?v=abc", Some("abc")),
            ("https://youtu.be/abc?t=30", Some("abc")),
            ("https://www.youtube.com/channel/abc", None),
            ("https://example.com/watch?v=abc", None),
            ("https://www.youtube.com/watch?v=a%2Fb", None),
        ] {
            assert_eq!(video_id(url).as_deref(), id, "{url}");
        }
    }

    #[test]
    fn french_video_gets_its_french_track_not_the_listed_first_english_one() {
        let player = json!({"captions": {"playerCaptionsTracklistRenderer": {
            "captionTracks": [
                {"baseUrl": "https://www.youtube.com/api/timedtext?v=x&kind=asr&lang=en", "languageCode": "en", "kind": "asr",
                 "name": {"runs": [{"text": "English (auto-generated)"}]}},
                {"baseUrl": "https://www.youtube.com/api/timedtext?v=x&kind=asr&lang=fr", "languageCode": "fr", "kind": "asr",
                 "name": {"runs": [{"text": "French (auto-generated)"}]}},
            ],
            "audioTracks": [
                {"captionTrackIndices": [1, 0], "audioTrackId": "en-US.10"},
                {"captionTrackIndices": [1, 0], "audioTrackId": "fr-FR.4"},
            ],
            "defaultAudioTrackIndex": 1,
        }}});
        assert_eq!(transcript_track(&player).unwrap()["languageCode"], "fr");
    }

    #[test]
    fn transcript_follows_the_spoken_language_of_a_dubbed_video() {
        let player: Value =
            serde_json::from_str(&recorded("player-android-B0ORCHd6VBM-captions.json")).unwrap();
        assert_eq!(transcript_track(&player).unwrap()["languageCode"], "en");
    }

    #[test]
    fn without_audio_tracks_a_manual_track_wins() {
        let player = json!({"captions": {"playerCaptionsTracklistRenderer": {"captionTracks": [
            {"baseUrl": "https://www.youtube.com/api/timedtext?v=x&kind=asr&lang=ar", "languageCode": "ar", "kind": "asr"},
            {"baseUrl": "https://www.youtube.com/api/timedtext?v=x&lang=fr", "languageCode": "fr"},
        ]}}});
        assert_eq!(transcript_track(&player).unwrap()["languageCode"], "fr");
        assert!(transcript_track(&json!({})).is_none());
    }

    #[test]
    fn transcript_url_asks_for_json3() {
        assert_eq!(
            json3_url("https://www.youtube.com/api/timedtext?v=abc&lang=en&fmt=srv3").unwrap(),
            "https://www.youtube.com/api/timedtext?v=abc&lang=en&fmt=json3"
        );
    }

    #[test]
    fn segments_group_into_timestamped_minute_paragraphs() {
        let json3 = json!({"events": [
            {"tStartMs": 0, "dDurationMs": 1_159_903, "id": 1},
            {"tStartMs": 0, "segs": [{"utf8": "pour"}, {"utf8": " les prochaines"}, {"utf8": " minutes,"}]},
            {"tStartMs": 2190, "aAppend": 1, "segs": [{"utf8": "\n"}]},
            {"tStartMs": 2200, "segs": [{"utf8": "écoutez"}, {"utf8": "  bien"}]},
            {"tStartMs": 61_000, "segs": [{"utf8": "deuxième minute"}]},
            {"tStartMs": 3_725_000, "segs": [{"utf8": "fin"}]},
        ]})
        .to_string();
        assert_eq!(
            paragraphs(&segments(&json3).unwrap()),
            [
                "[00:00] pour les prochaines minutes, écoutez bien",
                "[01:01] deuxième minute",
                "[1:02:05] fin",
            ]
        );
        assert!(segments("").is_none());
    }

    struct RecordedYoutube {
        app_player: bool,
    }

    fn page(url: &str, html: String) -> FetchResult {
        FetchResult {
            html,
            document_bytes: None,
            status: 200,
            url: url.to_string(),
            headers: http::HeaderMap::new(),
            elapsed: std::time::Duration::ZERO,
        }
    }

    #[async_trait::async_trait]
    impl Fetcher for RecordedYoutube {
        async fn fetch(&self, url: &str) -> Result<FetchResult, FetchError> {
            assert!(
                url.contains("/api/timedtext") && url.ends_with("&fmt=json3"),
                "{url}"
            );
            Ok(page(url, recorded("timedtext-jNQXAC9IVRw-en.json3")))
        }

        async fn post_json(
            &self,
            url: &str,
            body: &str,
            _headers: &[(&str, &str)],
        ) -> Result<FetchResult, FetchError> {
            assert_eq!(url, PLAYER_API);
            assert!(body.contains("\"videoId\":\"jNQXAC9IVRw\""));
            if !self.app_player {
                return Err(FetchError::Build("no POST".into()));
            }
            Ok(page(url, recorded("player-android-jNQXAC9IVRw.json")))
        }
    }

    fn watch_extraction() -> ExtractionResult {
        webclaw_core::extract(
            r#"<html><body><script>
var ytInitialPlayerResponse = {"videoDetails":{"videoId":"jNQXAC9IVRw","title":"Me at the zoo","author":"jawed","shortDescription":"The first video"}};
</script></body></html>"#,
            Some("https://www.youtube.com/watch?v=jNQXAC9IVRw"),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn scrape_result_gains_the_transcript() {
        let mut extraction = watch_extraction();
        let words = extraction.metadata.word_count;
        assert_eq!(
            add_transcript(
                &RecordedYoutube { app_player: true },
                "https://www.youtube.com/watch?v=jNQXAC9IVRw",
                &mut extraction,
            )
            .await,
            TranscriptOutcome::Added
        );
        let md = &extraction.content.markdown;
        assert!(md.starts_with("# Me at the zoo"), "{md}");
        assert!(
            md.contains(
                "## Transcript\n\n*English*\n\n[00:01] All right, so here we are, in front of the elephants"
            ),
            "{md}"
        );
        assert!(
            extraction
                .content
                .plain_text
                .contains("and that's pretty much all there is to say")
        );
        assert!(extraction.metadata.word_count > words);
    }

    #[tokio::test]
    async fn refused_player_api_leaves_the_page_as_it_was() {
        let mut extraction = watch_extraction();
        let before = extraction.content.markdown.clone();
        assert_eq!(
            add_transcript(
                &RecordedYoutube { app_player: false },
                "https://www.youtube.com/watch?v=jNQXAC9IVRw",
                &mut extraction,
            )
            .await,
            TranscriptOutcome::Unavailable
        );
        assert_eq!(extraction.content.markdown, before);
    }
}
