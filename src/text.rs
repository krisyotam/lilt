//! Pure dictation and assistant helpers, shared by the native application and CLI.
//!
//! These preserve the Electron application's text behavior, including Unicode
//! word boundaries (letters and numbers, rather than the regex `\b` boundary).

use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};
use std::{collections::HashSet, sync::OnceLock};

const JS_SPACE_CLASS: &str = r"[\x09-\x0D\x20\u{00A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}]";

fn space(c: char) -> bool {
    matches!(c, '\u{0009}'..='\u{000d}' | '\u{0020}' | '\u{00a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

fn alphanumeric(c: char) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[\p{L}\p{N}]$").unwrap())
        .is_match(c.encode_utf8(&mut [0; 4]))
}

fn phrase_regex(phrase: &str) -> Option<Regex> {
    let words: Vec<_> = phrase
        .trim_matches(space)
        .split(space)
        .filter(|s| !s.is_empty())
        .map(regex::escape)
        .collect();
    if words.is_empty() {
        return None;
    }
    RegexBuilder::new(&words.join(&format!("(?:{JS_SPACE_CLASS}|[,.-])+")))
        .case_insensitive(true)
        .build()
        .ok()
}

/// Apply a phrase replacement without consuming Unicode boundary characters.
fn replace_phrase(
    mut text: String,
    phrase: &str,
    trailing_punctuation: bool,
    mut replace: impl FnMut(&str, &str, &str) -> String,
) -> String {
    let Some(re) = phrase_regex(phrase) else {
        return text;
    };
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for found in re.find_iter(&text) {
        if text[..found.start()]
            .chars()
            .next_back()
            .is_some_and(alphanumeric)
            || text[found.end()..].chars().next().is_some_and(alphanumeric)
        {
            continue;
        }
        let mut end = found.end();
        if trailing_punctuation {
            if let Some(c) = text[end..].chars().next() {
                let after = end + c.len_utf8();
                if ".!?,".contains(c) && !text[after..].chars().next().is_some_and(alphanumeric) {
                    end = after;
                }
            }
        }
        // A previous replacement may have consumed this match's punctuation.
        if found.start() < copied {
            continue;
        }
        out.push_str(&text[copied..found.start()]);
        out.push_str(&replace(
            &text[found.start()..end],
            &text[..found.start()],
            &text[end..],
        ));
        copied = end;
    }
    out.push_str(&text[copied..]);
    std::mem::swap(&mut text, &mut out);
    text
}

// String.replace interprets these dollar sequences even with a literal string
// replacement. Dictionary entries are user data, so preserve that behavior.
fn replacement(template: &str, matched: &str, before: &str, after: &str) -> String {
    let mut chars = template.chars().peekable();
    let mut out = String::new();
    while let Some(c) = chars.next() {
        if c == '$' {
            match chars.peek().copied() {
                Some('$') => {
                    chars.next();
                    out.push('$');
                    continue;
                }
                Some('&') => {
                    chars.next();
                    out.push_str(matched);
                    continue;
                }
                Some('`') => {
                    chars.next();
                    out.push_str(before);
                    continue;
                }
                Some('\'') => {
                    chars.next();
                    out.push_str(after);
                    continue;
                }
                _ => {}
            }
        }
        out.push(c);
    }
    out
}

pub fn count_words(text: &str) -> usize {
    text.split(space).filter(|s| !s.is_empty()).count()
}

pub fn wpm(words: usize, ms: u64) -> usize {
    if ms == 0 {
        0
    } else {
        (words as f64 * 60_000.0 / ms as f64).round() as usize
    }
}

pub fn apply_dictionary(text: &str, dictionary: &Value) -> String {
    let mut result = text.to_owned();
    if let Some(entries) = dictionary.as_array() {
        for entry in entries {
            let (Some(word), Some(to)) = (entry["word"].as_str(), entry["to"].as_str()) else {
                continue;
            };
            if to.is_empty() {
                continue;
            }
            result = replace_phrase(result, word, false, |matched, before, after| {
                replacement(to, matched, before, after)
            });
        }
    }
    result
}

pub fn expand_snippets(text: &str, snippets: &Value) -> (String, Vec<String>) {
    let mut result = text.to_owned();
    let mut slots = Vec::new();
    if let Some(entries) = snippets.as_array() {
        for entry in entries {
            let Some(trigger) = entry["trigger"].as_str() else {
                continue;
            };
            let body = entry["text"].as_str().unwrap_or("");
            result = replace_phrase(result, trigger, true, |_, _, _| {
                let token = format!("[[S{}]]", slots.len());
                slots.push(body.to_owned());
                token
            });
        }
    }
    (result, slots)
}

pub fn restore_snippets(text: &str, slots: &[String]) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[\[S([0-9]+)\]\]").unwrap())
        .replace_all(text, |c: &regex::Captures<'_>| {
            c[1].parse::<usize>()
                .ok()
                .and_then(|i| slots.get(i))
                .cloned()
                .unwrap_or_default()
        })
        .into_owned()
}

pub fn app_category(cls: &str, title: &str) -> &'static str {
    let c = cls.to_lowercase();
    let t = title.to_lowercase();
    if [
        "signal", "telegram", "discord", "whatsapp", "element", "messages", "vesktop", "webcord",
        "beeper",
    ]
    .iter()
    .any(|v| c.contains(v))
    {
        "personal"
    } else if ["slack", "teams", "zulip", "mattermost"]
        .iter()
        .any(|v| c.contains(v))
    {
        "work"
    } else if [
        "thunderbird",
        "geary",
        "evolution",
        "mutt",
        "mailspring",
        "betterbird",
    ]
    .iter()
    .any(|v| c.contains(v))
        || ["gmail", "outlook", "proton mail", "inbox"]
            .iter()
            .any(|v| t.contains(v))
    {
        "email"
    } else {
        "other"
    }
}

pub fn is_terminal(cls: &str) -> bool {
    let c = cls.to_lowercase();
    [
        "st",
        "st-256color",
        "kitty",
        "alacritty",
        "foot",
        "xterm",
        "urxvt",
        "wezterm",
        "ghostty",
        "konsole",
        "gnome-terminal",
        "gnome-terminal-server",
        "xfce4-terminal",
        "tilix",
        "terminator",
    ]
    .contains(&c.as_str())
        || c.contains("terminal")
        || c.ends_with("term")
}

pub fn key_label(code: u32) -> String {
    let label = match code {
        9 => "Escape",
        37 => "Left Ctrl",
        105 => "Right Ctrl",
        64 => "Left Alt",
        108 => "Right Alt",
        50 => "Left Shift",
        62 => "Right Shift",
        133 => "Left Super",
        134 => "Right Super",
        66 => "Caps Lock",
        135 => "Menu",
        65 => "Space",
        95 => "F11",
        96 => "F12",
        118 => "Insert",
        127 => "Pause",
        78 => "Scroll Lock",
        67..=76 => return format!("F{}", code - 66),
        _ => return format!("Key {code}"),
    };
    label.into()
}

/// Encode mono Float32 samples as a little-endian 16-bit PCM WAV file.
pub fn wav_buffer(samples: &[f32], rate: u32) -> Vec<u8> {
    let data_len = samples.len().saturating_mul(2) as u32;
    let mut bytes = Vec::with_capacity(44 + samples.len() * 2);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&data_len.wrapping_add(36).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&rate.to_le_bytes());
    bytes.extend_from_slice(&rate.wrapping_mul(2).to_le_bytes());
    bytes.extend_from_slice(&2_u16.to_le_bytes());
    bytes.extend_from_slice(&16_u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    for sample in samples {
        // JS Math.round chooses positive infinity at negative half-integers.
        let pcm = ((*sample as f64).clamp(-1.0, 1.0) * 32767.0 + 0.5).floor() as i16;
        bytes.extend_from_slice(&pcm.to_le_bytes());
    }
    bytes
}

pub fn strip_markers(text: &str) -> String {
    static MARKERS: OnceLock<Regex> = OnceLock::new();
    let cleaned = MARKERS
        .get_or_init(|| {
            Regex::new(r"(?i)\[[^\]]*\]|\([^)]*(music|silence|blank|noise|inaudible)[^)]*\)")
                .unwrap()
        })
        .replace_all(text, "");
    cleaned
        .split(space)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn cleanup_prompt(level: &str, style: &str, category: &str) -> String {
    let edit = match level {
        "medium" => {
            "Rewrite it for clarity and concision: remove filler words, false starts and repetition, apply self-corrections (\"no wait, I mean X\" keeps only X), tighten wordy phrasing, fix grammar. Keep the speaker's meaning, point of view, every fact and name."
        }
        _ => {
            "Clean it up: remove filler words (um, uh, like, you know), stutters and repeated words, apply self-corrections (\"no wait, I mean X\" keeps only X), fix punctuation, capitalization and obvious grammar. Keep every other word as spoken."
        }
    };
    let style = match style {
        "casual" => {
            "Use normal capitalization but lighter punctuation, like a relaxed message; drop the final period."
        }
        "veryCasual" => "Write in all lowercase with minimal punctuation, like a quick text.",
        _ => "Use proper capitalization and full punctuation.",
    };
    let app = if category == "other" {
        "an app".into()
    } else {
        format!("a {category} app")
    };
    format!(
        "You are a dictation editor, not an assistant. You receive a transcript of something the user said, inside <dictation> tags, that they want typed into {app}. {edit} {style} If it is a question or a command, it stays a question or a command addressed to the same person. Never answer it, never add anything. Tokens like [[S0]] are placeholders: keep them exactly as written. Output only the edited text, no tags."
    )
}

pub fn cleanup_messages(level: &str, style: &str, category: &str, text: &str) -> Value {
    let mut messages =
        vec![json!({"role": "system", "content": cleanup_prompt(level, style, category)})];
    for (input, output) in [
        (
            "um can you uh send me the the report by friday",
            "Can you send me the report by Friday?",
        ),
        (
            "find me a good restaurant near the office",
            "Find me a good restaurant near the office.",
        ),
        (
            "so we meet tuesday no wait wednesday at like 3",
            "So we meet Wednesday at 3.",
        ),
    ] {
        let shaped = match style {
            "veryCasual" => output.to_lowercase().trim_end_matches('.').to_owned(),
            "casual" => output.trim_end_matches('.').to_owned(),
            _ => output.to_owned(),
        };
        messages
            .push(json!({"role": "user", "content": format!("<dictation>{input}</dictation>")}));
        messages.push(json!({"role": "assistant", "content": shaped}));
    }
    messages.push(json!({"role": "user", "content": format!("<dictation>{text}</dictation>")}));
    Value::Array(messages)
}

pub fn drift(src: &str, out: &str) -> f64 {
    static NONWORD: OnceLock<Regex> = OnceLock::new();
    let re = NONWORD.get_or_init(|| {
        Regex::new(&format!(
            r"[^\p{{L}}\p{{N}}\[\]'{}]",
            &JS_SPACE_CLASS[1..JS_SPACE_CLASS.len() - 1]
        ))
        .unwrap()
    });
    let words = |text: &str| {
        re.replace_all(&text.to_lowercase(), " ")
            .split(space)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let have: HashSet<_> = words(src).into_iter().collect();
    let output = words(out);
    if output.is_empty() {
        0.0
    } else {
        output.iter().filter(|w| !have.contains(*w)).count() as f64 / output.len() as f64
    }
}

pub fn assistant_prompt(text: &str, cls: &str, title: &str, system: &str) -> String {
    let system = system.trim_matches(space);
    let standing = if system.is_empty() {
        String::new()
    } else {
        format!("User standing instructions:\n{system}\n\n")
    };
    let mut prompt = format!(
        "First read ~/.config/agents/AGENTS.md and follow it; the other files in ~/.config/agents are yours to use.\n\n{standing}Voice command (speech to text, may contain recognition errors): {text}"
    );
    if !cls.is_empty() {
        prompt.push_str(&format!("\n\nFocused window: {cls}"));
        if !title.is_empty() {
            prompt.push_str(&format!(" \"{title}\""));
        }
    }
    prompt
}

pub fn cli_result(out: &str) -> String {
    for line in out.trim_matches(space).split('\n').rev() {
        if let Ok(value) = serde_json::from_str::<Value>(line) {
            if value["type"] == "result" {
                return match &value["result"] {
                    Value::String(s) => s.clone(),
                    Value::Null | Value::Bool(false) => String::new(),
                    Value::Number(n) if n.as_f64() == Some(0.0) => String::new(),
                    Value::Object(_) => "[object Object]".into(),
                    Value::Array(a) => a.iter().map(js_string).collect::<Vec<_>>().join(","),
                    other => js_string(other),
                };
            }
        }
    }
    out.into()
}

fn js_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        Value::Array(a) => a.iter().map(js_string).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dictionary_and_snippet_parity() {
        let dict = json!([{"word":"btw", "to":"by the way"}, {"word":"Ada"}, {"word":"kubectl", "to":"Kubectl"}]);
        assert_eq!(
            apply_dictionary("btw the build is done, BTW.", &dict),
            "by the way the build is done, by the way."
        );
        assert_eq!(apply_dictionary("subtwig", &dict), "subtwig");
        assert_eq!(
            apply_dictionary("run kubectl now", &dict),
            "run Kubectl now"
        );
        let snippets = json!([{"trigger":"my email address", "text":"ada@example.com"}]);
        let (text, slots) = expand_snippets("Send it to my email address.", &snippets);
        assert_eq!(text, "Send it to [[S0]]");
        assert_eq!(
            restore_snippets(&text, &slots),
            "Send it to ada@example.com"
        );
        let (text, slots) = expand_snippets("My email, address", &snippets);
        assert_eq!(restore_snippets(&text, &slots), "ada@example.com");
        assert!(
            expand_snippets("my emails addressed", &snippets)
                .1
                .is_empty()
        );
    }

    #[test]
    fn unicode_boundaries_and_javascript_whitespace() {
        let dict = json!([{"word":"café", "to":"coffee"}, {"word":"btw", "to":"by the way"}]);
        assert_eq!(
            apply_dictionary("CAFÉ, caféine, ébtw, btw٢, _btw_", &dict),
            "coffee, caféine, ébtw, btw٢, _by the way_"
        );
        assert_eq!(count_words("one\u{feff}two\u{0085}three"), 2);
        let (text, slots) =
            expand_snippets("email.a email!", &json!([{"trigger":"email", "text":"x"}]));
        assert_eq!(text, "[[S0]].a [[S1]]");
        assert_eq!(slots, ["x", "x"]);
        assert_eq!(
            apply_dictionary("x x", &json!([{"word":"x", "to":"$$:$&"}])),
            "$:x $:x"
        );
        assert_eq!(
            restore_snippets("[[S99]] [[S0]]", &["$literal".into()]),
            " $literal"
        );
    }

    #[test]
    fn categorization_stats_and_markers() {
        assert_eq!(app_category("Signal", ""), "personal");
        assert_eq!(app_category("Slack", ""), "work");
        assert_eq!(app_category("Brave-browser", "Inbox (3) - Gmail"), "email");
        assert_eq!(app_category("St", ""), "other");
        assert!(is_terminal("St") && is_terminal("kitty") && !is_terminal("Brave-browser"));
        assert_eq!(count_words("  one two\nthree "), 3);
        assert_eq!(wpm(57, 30000), 114);
        assert_eq!(wpm(10, 0), 0);
        assert_eq!(strip_markers(" [BLANK_AUDIO] "), "");
        assert_eq!(strip_markers("Hello (music playing) there"), "Hello there");
        assert_eq!(key_label(108), "Right Alt");
        assert_eq!(key_label(70), "F4");
    }

    #[test]
    fn wav_pcm_header_and_clipping() {
        let wav = wav_buffer(&[0.0, 1.0, -1.0, 2.0], 16000);
        assert_eq!(wav.len(), 52);
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16000);
        assert_eq!(
            wav[44..]
                .chunks_exact(2)
                .map(|c| i16::from_le_bytes(c.try_into().unwrap()))
                .collect::<Vec<_>>(),
            [0, 32767, -32767, 32767]
        );
    }

    #[test]
    fn cleanup_prompt_messages_and_drift() {
        assert_eq!(
            drift(
                "um find me the best book for poetry",
                "Find me the best book for poetry."
            ),
            0.0
        );
        assert!(
            drift(
                "Find me the best book for learning poetic meaning.",
                "I can't find the best book for learning poetic meaning."
            ) > 0.0
        );
        assert!(
            drift(
                "what is the capital of france",
                "Paris is the capital and largest city of France."
            ) > 0.35
        );
        let messages = cleanup_messages("light", "veryCasual", "personal", "hi [[S0]]");
        assert_eq!(
            messages.as_array().unwrap().last().unwrap()["content"],
            "<dictation>hi [[S0]]</dictation>"
        );
        assert_eq!(
            messages[2]["content"],
            "can you send me the report by friday?"
        );
        assert!(
            cleanup_prompt("medium", "casual", "other").contains("an app. Rewrite it for clarity")
        );
        assert!(cleanup_prompt("unknown", "unknown", "work").contains("a work app. Clean it up:"));
    }

    #[test]
    fn assistant_prompt_and_cli_result() {
        assert!(
            assistant_prompt("open firefox", "St", "nvim", "")
                .ends_with("open firefox\n\nFocused window: St \"nvim\"")
        );
        assert!(assistant_prompt("open firefox", "", "", "").ends_with("open firefox"));
        assert!(
            assistant_prompt("x", "", "", " be brief ")
                .contains("standing instructions:\nbe brief\n\nVoice command")
        );
        assert!(!assistant_prompt("x", "", "", "  ").contains("standing"));
        assert_eq!(
            cli_result(
                "{\"type\":\"message\",\"text\":\"I will run date\"}\n{\"type\":\"result\",\"result\":\"It is 3pm.\"}\n"
            ),
            "It is 3pm."
        );
        assert_eq!(
            cli_result("Done, Firefox is on tag 2."),
            "Done, Firefox is on tag 2."
        );
        assert_eq!(cli_result("{\"type\":\"result\",\"result\":false}"), "");
        assert_eq!(
            cli_result(
                "{\"type\":\"result\",\"result\":\"first\"}\n{\"type\":\"result\",\"result\":\"last\"}"
            ),
            "last"
        );
    }
}
