use std::fs;

use anyhow::{ensure, Context, Result};

pub(super) fn load_system_prompt(path: &str) -> Result<String> {
    let prompt = fs::read_to_string(path)
        .with_context(|| format!("failed to read prompt memory extraction prompt file: {path}"))?;
    let prompt = prompt.trim().to_string();
    ensure!(
        !prompt.is_empty(),
        "prompt memory extraction prompt file must not be empty: {path}"
    );
    Ok(prompt)
}

pub(super) fn extract_json_object(content: &str) -> Option<&str> {
    let trimmed = content.trim();
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        return Some(trimmed);
    }

    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    if start <= end {
        Some(&trimmed[start..=end])
    } else {
        None
    }
}

pub(super) fn compact_text(value: &str, max_chars: usize) -> String {
    let collapsed = collapse_whitespace(value);
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }

    let mut output = collapsed.chars().take(max_chars).collect::<String>();
    output.push_str("...");
    output
}

pub(super) fn normalize_memory_title(value: &str) -> String {
    let normalized = collapse_whitespace(value);
    let max = super::PROMPT_MEMORY_TITLE_MAX_CHARS;
    if normalized.chars().count() <= max {
        normalized
    } else {
        // Include the truncation marker in the storage limit.
        let mut title = normalized.chars().take(max - 3).collect::<String>();
        title.push_str("...");
        title
    }
}

pub(super) fn sanitize_card_references(value: &str) -> String {
    let without_chinese_refs = strip_chinese_card_references(value);
    let mut skip_next_card_number = false;
    let mut kept = Vec::new();
    for token in without_chinese_refs.split_whitespace() {
        if skip_next_card_number && is_standalone_card_number_token(token) {
            skip_next_card_number = false;
            continue;
        }
        skip_next_card_number = false;

        if is_card_label_token(token) {
            skip_next_card_number = true;
            continue;
        }
        if is_ephemeral_card_reference_token(token) {
            continue;
        }
        kept.push(token);
    }
    let cleaned = strip_generic_value_phrases(&kept.join(" "));
    normalize_reference_punctuation(&cleaned)
}

fn strip_chinese_card_references(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let chars = value.chars().collect::<Vec<_>>();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '卡' && chars.get(index + 1) == Some(&'片') {
            let mut end = index + 2;
            while end < chars.len() && chars[end].is_whitespace() {
                end += 1;
            }
            let number_start = end;
            while end < chars.len() && is_card_reference_tail_char(chars[end]) {
                end += 1;
            }
            if end > number_start
                && chars[number_start..end]
                    .iter()
                    .any(|ch| ch.is_ascii_digit())
            {
                index = end;
                continue;
            }
        }
        output.push(chars[index]);
        index += 1;
    }
    output
}

fn is_card_label_token(token: &str) -> bool {
    let token = token.trim_matches(|ch: char| {
        matches!(
            ch,
            ',' | '，' | '.' | '。' | ':' | '：' | ';' | '；' | '(' | ')' | '（' | '）'
        )
    });
    matches!(
        token.to_ascii_lowercase().as_str(),
        "card" | "cards" | "卡片"
    )
}

fn is_standalone_card_number_token(token: &str) -> bool {
    let token = token.trim_matches(|ch: char| {
        matches!(
            ch,
            ',' | '，' | '.' | '。' | ':' | '：' | ';' | '；' | ')' | '）'
        )
    });
    is_card_number_reference(token)
}

fn is_card_reference_tail_char(ch: char) -> bool {
    ch.is_ascii_digit() || ch.is_whitespace() || matches!(ch, '-' | '–' | '~' | '、' | ',' | '，')
}

fn is_ephemeral_card_reference_token(token: &str) -> bool {
    let token = token.trim_matches(|ch: char| {
        matches!(
            ch,
            ',' | '，' | '.' | '。' | ':' | '：' | ';' | '；' | '(' | ')' | '（' | '）'
        )
    });
    let lower = token.to_ascii_lowercase();
    if lower == "card"
        || lower == "cards"
        || lower == "digest_cards"
        || lower == "selected_card_ids"
        || token == "卡片"
    {
        return true;
    }

    let Some(rest) = lower
        .strip_prefix("card")
        .or_else(|| lower.strip_prefix("cards"))
    else {
        return false;
    };
    is_card_number_reference(rest)
}

fn is_card_number_reference(value: &str) -> bool {
    let value = value
        .trim()
        .trim_matches(|ch: char| matches!(ch, '#' | ':' | '：'));
    if value.is_empty() {
        return false;
    }
    value
        .chars()
        .all(|ch| ch.is_ascii_digit() || matches!(ch, '-' | '–' | '~' | ',' | '，'))
}

fn normalize_reference_punctuation(value: &str) -> String {
    let value = strip_empty_reference_parentheses(value);
    collapse_whitespace(
        &value
            .replace(" 、", " ")
            .replace("，、", "，")
            .replace(",,", ",")
            .replace("，，", "，")
            .replace("( )", "")
            .replace("（ ）", ""),
    )
}

fn strip_empty_reference_parentheses(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let chars = value.chars().collect::<Vec<_>>();
    let mut index = 0;
    while index < chars.len() {
        let Some(close) = matching_parenthesis(chars[index]) else {
            output.push(chars[index]);
            index += 1;
            continue;
        };

        let mut end = index + 1;
        while end < chars.len() && chars[end] != close {
            end += 1;
        }
        if end < chars.len()
            && chars[index + 1..end]
                .iter()
                .all(|ch| is_empty_reference_parenthesis_char(*ch))
        {
            index = end + 1;
            continue;
        }

        output.push(chars[index]);
        index += 1;
    }
    output
}

fn matching_parenthesis(ch: char) -> Option<char> {
    match ch {
        '(' => Some(')'),
        '（' => Some('）'),
        _ => None,
    }
}

fn is_empty_reference_parenthesis_char(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '、' | ',' | '，' | ';' | '；' | ':' | '：' | '-' | '–' | '~'
        )
}

fn strip_generic_value_phrases(value: &str) -> String {
    let mut output = collapse_whitespace(value);
    for phrase in [
        "，具有极高的复用价值",
        "，具有极高复用价值",
        "，具有长期复用价值",
        "，具有较高复用价值",
        "，具有高复用价值",
        "，具有复用价值",
        "，具有重要指导意义",
        "，具有指导意义",
        "，具有长期价值",
        "，具有高价值",
        "，具有价值",
        "，属于高价值的长期记忆",
        "，属于高价值记忆",
        "，属于重要的长期记忆",
        "，是高价值的长期记忆",
        "，是重要的长期记忆",
        "，可长期复用",
        "，值得长期复用",
        "，值得沉淀",
        "，值得记录",
    ] {
        output = output.replace(phrase, "");
    }
    for phrase in [
        "具有极高的复用价值。",
        "具有极高复用价值。",
        "具有长期复用价值。",
        "具有较高复用价值。",
        "具有高复用价值。",
        "具有复用价值。",
        "具有重要指导意义。",
        "具有指导意义。",
        "具有长期价值。",
        "具有高价值。",
        "具有价值。",
        "属于高价值的长期记忆。",
        "属于高价值记忆。",
        "属于重要的长期记忆。",
        "是高价值的长期记忆。",
        "是重要的长期记忆。",
        "可长期复用。",
        "值得长期复用。",
        "值得沉淀。",
        "值得记录。",
    ] {
        output = output.replace(phrase, "");
    }
    collapse_whitespace(&output)
}

pub(super) fn normalize_scope_key(value: &str) -> String {
    let mut normalized = String::new();
    for ch in collapse_whitespace(value).chars() {
        if ch.is_ascii_alphanumeric() {
            normalized.push(ch.to_ascii_lowercase());
        } else if matches!(ch, '/' | '-' | '_' | '.' | ':') {
            normalized.push(ch);
        } else if ch.is_whitespace() {
            normalized.push('-');
        } else {
            normalized.push('-');
        }
    }

    normalized = normalized
        .trim_matches(|ch| matches!(ch, '/' | '-' | '_' | '.' | ':'))
        .to_string();
    if normalized.len() > super::PROMPT_MEMORY_SCOPE_KEY_MAX_CHARS {
        normalized.truncate(super::PROMPT_MEMORY_SCOPE_KEY_MAX_CHARS);
        normalized = normalized
            .trim_matches(|ch| matches!(ch, '/' | '-' | '_' | '.' | ':'))
            .to_string();
    }
    normalized
}

pub(super) fn normalize_scope_key_segment(value: &str, max_chars: usize) -> String {
    let mut normalized = String::new();
    for ch in collapse_whitespace(value).chars() {
        if ch.is_ascii_alphanumeric() {
            normalized.push(ch.to_ascii_lowercase());
        } else if matches!(ch, '-' | '_' | '.') {
            normalized.push(ch);
        } else {
            normalized.push('-');
        }
    }

    normalized = normalized
        .trim_matches(|ch| matches!(ch, '-' | '_' | '.'))
        .to_string();
    if normalized.len() > max_chars {
        normalized.truncate(max_chars);
        normalized = normalized
            .trim_matches(|ch| matches!(ch, '-' | '_' | '.'))
            .to_string();
    }

    if normalized.is_empty() {
        "unknown".to_string()
    } else {
        normalized
    }
}

pub(super) fn collapse_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}
