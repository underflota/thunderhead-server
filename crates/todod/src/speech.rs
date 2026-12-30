//! Turns a recording into text, through whisper.cpp's server (`[speech]` in
//! todo.toml). The watch sends recordings because watchOS has no speech
//! recognition an app can control. A recording is only ever held in memory.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;

use crate::config::{SpeechConfig, random_token};

/// What the watch records, and all Whisper needs.
const RATE: u32 = 16_000;
/// The longest recording clients should send.
pub const MAX_SECONDS: usize = 30;
const BYTES_PER_SECOND: usize = RATE as usize * 2;
/// Whisper listens to 30 seconds however short the recording is. Half of that
/// is right for nearly every request, and takes half as long.
const HALF_WINDOW: &str = "768";
const HALF_WINDOW_SECONDS: usize = 15;
/// Whisper reads about 220 tokens of hint; the end counts most.
const MAX_HINT: usize = 600;

/// What Whisper makes of noise, having learned from subtitles.
const PHANTOMS: [&str; 6] = [
    "you",
    "thank you",
    "thanks for watching",
    "thank you for watching",
    "please subscribe",
    "bye",
];

pub struct Whisper {
    http: ureq::Agent,
    url: String,
}

impl Whisper {
    /// `None` if no server is configured.
    pub fn new(config: &SpeechConfig) -> Option<Self> {
        let url = config.url.trim().trim_end_matches('/');
        let http = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(5))
            .timeout_read(Duration::from_secs(30))
            .build();
        (!url.is_empty()).then(|| Self {
            http,
            url: url.into(),
        })
    }

    pub fn check(&self) -> Result<()> {
        self.http
            .get(&format!("{}/", self.url))
            .timeout(Duration::from_secs(5))
            .call()
            .map_err(|e| anyhow!("can't reach Whisper at {}: {e}", self.url))?;
        Ok(())
    }

    /// The words in a recording `seconds` accepted; `None` if there are none.
    /// `titles` are the open tasks', so that names in them are recognized.
    pub fn transcribe(&self, wav: &[u8], titles: &[String]) -> Result<Option<String>> {
        let short = seconds(wav).is_some_and(|s| s < HALF_WINDOW_SECONDS);
        let boundary = random_token();
        let fields = [
            ("response_format", "json"),
            ("temperature", "0"),
            ("audio_ctx", if short { HALF_WINDOW } else { "0" }),
            ("prompt", &hint(titles)),
        ];
        let mut body = Vec::with_capacity(wav.len() + 2048);
        for (name, value) in fields {
            body.extend(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
                )
                .bytes(),
            );
        }
        body.extend(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; \
                 filename=\"say.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
            )
            .bytes(),
        );
        body.extend(wav);
        body.extend(format!("\r\n--{boundary}--\r\n").bytes());

        let reply: Value = self
            .http
            .post(&format!("{}/inference", self.url))
            .set(
                "Content-Type",
                &format!("multipart/form-data; boundary={boundary}"),
            )
            .send_bytes(&body)
            .map_err(|e| anyhow!("can't turn speech into text: {e}"))?
            .into_json()
            .context("reading Whisper's reply")?;
        match reply["text"].as_str() {
            Some(text) => Ok(words(text)),
            None => bail!("Whisper couldn't read the recording: {reply}"),
        }
    }
}

/// How long a recording is, in whole seconds. `None` unless it is a WAV file
/// of the only kind accepted: 16 kHz, mono, 16-bit.
pub fn seconds(wav: &[u8]) -> Option<usize> {
    if wav.get(..4)? != b"RIFF" || wav.get(8..12)? != b"WAVE" {
        return None;
    }
    let mut rest = &wav[12..];
    let mut right_kind = false;
    loop {
        let name = rest.get(..4)?;
        let size = u32::from_le_bytes(rest.get(4..8)?.try_into().ok()?) as usize;
        rest = &rest[8..];
        match name {
            b"fmt " => {
                let f = rest.get(..16)?;
                // PCM, said outright or (by Apple) in the longer form.
                let pcm = f[..2] == [1, 0]
                    || (f[..2] == [0xfe, 0xff] && rest.get(24..26) == Some(&[1, 0]));
                right_kind = pcm
                    && f[2..4] == [1, 0] // one channel
                    && f[4..8] == RATE.to_le_bytes()
                    && f[14..16] == [16, 0];
            }
            // A recording that was cut short may claim more than there is.
            b"data" => return right_kind.then_some(size.min(rest.len()) / BYTES_PER_SECOND),
            _ => {} // Apple's recorder adds padding
        }
        rest = rest.get(size.checked_add(size % 2)?..)?;
    }
}

/// Task titles as a text Whisper might have just heard. The soonest due come
/// first in `titles`, so they go last here.
fn hint(titles: &[String]) -> String {
    let mut used = Vec::new();
    let mut length = 0;
    for title in titles {
        let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
        length += title.len() + 2;
        if length > MAX_HINT {
            break;
        }
        used.push(title);
    }
    used.reverse();
    if used.is_empty() {
        return String::new();
    }
    used.join(". ") + "."
}

/// Only what was said: without labels such as "[tapping]", and nothing at all
/// if it is what Whisper makes of noise.
fn words(text: &str) -> Option<String> {
    let mut said = String::new();
    let mut depth = 0;
    for c in text.chars() {
        match c {
            '[' | '(' => depth += 1,
            ']' | ')' => depth = (depth - 1).max(0),
            c if depth == 0 => said.push(c),
            _ => {}
        }
    }
    let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
    let bare: String = said
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == ' ')
        .collect();
    let bare = bare.trim();
    (!bare.is_empty() && !PHANTOMS.contains(&bare)).then(|| with_colons(&said))
}

/// Whisper writes 4:45 as "4.45" or "445", and the model then drops the
/// minutes. Only where a time is meant: "costs 4.45" and "room 445" stay.
fn with_colons(said: &str) -> String {
    let all: Vec<&str> = said.split(' ').collect();
    let mut out = Vec::with_capacity(all.len());
    for (i, word) in all.iter().enumerate() {
        let before = i.checked_sub(1).map_or("", |b| all[b]).to_lowercase();
        let after = all.get(i + 1).unwrap_or(&"").to_lowercase();
        let clock_word = ["at", "by", "until", "till", "before", "after", "around"];
        let certain = clock_word.contains(&before.as_str());
        out.push(match time(word) {
            Some((time, dotted, half_day))
                if certain
                    || half_day
                    || ["am", "pm", "a.m", "p.m"]
                        .iter()
                        .any(|h| after.starts_with(h))
                    || dotted && ["to", "from"].contains(&before.as_str()) =>
            {
                time
            }
            _ => word.to_string(),
        });
    }
    out.join(" ")
}

/// "4.45pm," as "4:45pm,", whether it had a dot, and whether an am or pm.
fn time(word: &str) -> Option<(String, bool, bool)> {
    let end = word
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(word.len());
    let number = word[..end].trim_end_matches('.');
    let rest = &word[number.len()..];
    let (hour, minute, dotted) = match number.split_once('.') {
        Some((h, m)) => (h, m, true),
        None => (
            number.get(..number.len().checked_sub(2)?)?,
            number.get(number.len() - 2..)?,
            false,
        ),
    };
    let good = (1..=2).contains(&hour.len())
        && minute.len() == 2
        && (1..=12).contains(&hour.parse::<u32>().ok()?)
        && minute.parse::<u32>().ok()? < 60;
    let lower = rest.to_lowercase();
    let half_day = lower.starts_with("am") || lower.starts_with("pm");
    let ends = half_day || !rest.contains(|c: char| c.is_alphanumeric() || c == '%');
    (good && ends).then(|| (format!("{hour}:{minute}{rest}"), dotted, half_day))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A silent recording, with the padding Apple's recorder puts in.
    pub fn wav(seconds: usize) -> Vec<u8> {
        let data = vec![0; seconds * BYTES_PER_SECOND];
        let mut w = b"RIFF\0\0\0\0WAVEJUNK\x03\0\0\0abc\0fmt \x10\0\0\0\x01\0\x01\0".to_vec();
        w.extend(RATE.to_le_bytes());
        w.extend((RATE * 2).to_le_bytes());
        w.extend([2, 0, 16, 0]);
        w.extend(b"data");
        w.extend((data.len() as u32).to_le_bytes());
        w.extend(data);
        w
    }

    #[test]
    fn only_the_watchs_kind_of_recording_is_accepted() {
        assert_eq!(seconds(&wav(3)), Some(3));
        assert_eq!(seconds(&wav(3)[..40_000]), Some(1), "cut short");
        assert_eq!(seconds(b"RIFF"), None);
        assert_eq!(seconds(b"not a recording at all"), None);
        let mut apple = wav(2);
        let at = apple.windows(4).position(|w| w == b"fmt ").unwrap();
        apple[at + 4] = 40;
        apple[at + 8..at + 10].copy_from_slice(&[0xfe, 0xff]);
        let mut more = [0; 24];
        more[8] = 1; // PCM
        apple.splice(at + 24..at + 24, more);
        assert_eq!(seconds(&apple), Some(2), "the longer form");
        apple[at + 32] = 3; // floating point
        assert_eq!(seconds(&apple), None);
        let mut stereo = wav(1);
        let at = stereo.windows(4).position(|w| w == b"fmt ").unwrap() + 10;
        stereo[at] = 2;
        assert_eq!(seconds(&stereo), None);
        let mut huge = wav(1);
        huge[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(seconds(&huge), None);
    }

    #[test]
    fn noise_is_not_words() {
        for noise in [
            "",
            " \n",
            " [BLANK_AUDIO]\n",
            " (wind blowing)",
            " Thank you.\n",
            " you\n",
            " ...",
        ] {
            assert_eq!(words(noise), None, "{noise:?}");
        }
        let said = |s: &str| words(s).unwrap();
        assert_eq!(said(" [tapping]\n Buy milk.\n"), "Buy milk.");
        assert_eq!(said(" Yes.\n"), "Yes.");
        assert_eq!(
            said(" Thank you card for Sam.\n"),
            "Thank you card for Sam."
        );
    }

    #[test]
    fn times_get_their_colon_back() {
        for (heard, meant) in [
            ("Email Sam tomorrow at 4.45.", "Email Sam tomorrow at 4:45."),
            (
                "Move it to the 14th at 1030.",
                "Move it to the 14th at 10:30.",
            ),
            ("Lunch at 1230, then rest", "Lunch at 12:30, then rest"),
            ("Call at 4.45pm.", "Call at 4:45pm."),
            ("Tomorrow 4.45 p.m. call Sam", "Tomorrow 4:45 p.m. call Sam"),
            ("Move it to 9.15", "Move it to 9:15"),
        ] {
            assert_eq!(with_colons(heard), meant);
        }
        for same in [
            "Pay 4.45 for milk",
            "Clean room 445",
            "Call at 3.",
            "Dinner at 7",
            "Move $500 to 500 people",
            "Be at 1600 Main Street by 2027",
            "Finish by 4.75",
            "Raise it to 4.45% at 10.5",
            "Café at 10",
            "Run 5.30 miles",
        ] {
            assert_eq!(with_colons(same), same);
        }
    }

    #[test]
    fn the_soonest_tasks_are_hinted_at() {
        assert_eq!(hint(&[]), "");
        assert_eq!(
            hint(&["Vet\nappointment".into(), "Pay rent".into()]),
            "Pay rent. Vet appointment."
        );
        let many: Vec<String> = (0..100).map(|i| format!("Task number {i}")).collect();
        let h = hint(&many);
        assert!(h.len() <= MAX_HINT && h.ends_with("Task number 0."), "{h}");
    }
}
