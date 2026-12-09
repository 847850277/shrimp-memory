//! Prefer passages that address the question together over scattered mentions.
//! This ranks relevance only: a question, a plan and a negative result can all be
//! relevant. It never decides that a change is complete or overwrites history.
use super::*;

const FOCUS: &[&[&str]] = &[
    &["部署", "上线", "deploy", "deployment"],
    &["推送", "push", "pushed"],
    &["提交", "commit", "committed"],
    &["发布", "release", "released"],
    &["升级", "upgrade"],
    &["迁移", "migration", "migrate"],
    &["修复", "排障", "fix"],
    &["配置", "configure", "configuration"],
    &["实现", "implementation", "implement"],
    &["原因", "根因", "why", "cause"],
];

fn canonical(term: &str) -> &str {
    let stripped = ["已经", "尚未", "是否", "还没", "已"]
        .iter()
        .find_map(|prefix| term.strip_prefix(prefix))
        .unwrap_or(term)
        .trim_end_matches(['了', '吗', '呢']);
    if FOCUS.iter().any(|group| group.contains(&stripped)) {
        stripped
    } else {
        term
    }
}

fn mentions(text: &str, word: &str) -> bool {
    if word.is_ascii() {
        text.split(|c: char| !c.is_ascii_alphanumeric())
            .any(|token| token == word)
    } else {
        text.contains(word)
    }
}

fn strength(term: &str, text: &str) -> f32 {
    let exact = memory_term_match(term, text).0;
    if exact > 0.0 {
        return exact;
    }
    FOCUS
        .iter()
        .find(|group| group.contains(&term))
        .is_some_and(|group| group.iter().any(|alias| mentions(text, alias)))
        .then_some(0.7)
        .unwrap_or(0.0)
}

pub(super) fn adjust(
    query: &str,
    terms: &[String],
    headline: &str,
    body: &str,
    score: &mut f32,
    reasons: &mut Vec<String>,
) {
    let mut seen = HashSet::new();
    let terms: Vec<_> = terms
        .iter()
        .map(|term| canonical(term))
        .filter(|term| {
            !is_stop_term(term) && !is_low_signal_recall_term(term) && !is_generic_tech_term(term)
        })
        .filter(|term| seen.insert(*term))
        .collect();
    if terms.len() < 2 {
        return;
    }
    let full = format!("{headline}\n{body}");
    let matched = terms
        .iter()
        .filter(|term| strength(term, &full) > 0.0)
        .count();
    if matched <= 1 && terms.len() >= 3 {
        *score *= 0.1;
        reasons.push("仅匹配单一线索，不能覆盖复杂问题，已降权".into());
        return;
    }
    let total: f32 = terms.iter().map(|term| term_weight(term)).sum();
    let coverage = |text: &str| {
        terms
            .iter()
            .map(|term| strength(term, text) * term_weight(term))
            .sum::<f32>()
            / total
    };
    let title_coverage = coverage(headline);
    let mut best = title_coverage;
    // Read every paragraph. Bound each passage rather than discarding late body
    // text; overlap adjacent chunks to keep facts straddling a boundary together.
    for paragraph in body.split("\n\n") {
        let chars: Vec<_> = paragraph.chars().collect();
        for start in (0..chars.len()).step_by(400) {
            let text: String = chars[start..(start + 800).min(chars.len())]
                .iter()
                .collect();
            best = best.max(coverage(&format!("{headline}\n{text}")));
        }
    }
    *score *= 0.45 + 0.55 * best;
    *score += 16.0 * best + 8.0 * title_coverage;
    let query = query.to_lowercase();
    let focuses: Vec<_> = FOCUS
        .iter()
        .filter(|group| group.iter().any(|word| mentions(&query, word)))
        .collect();
    if !focuses.is_empty() {
        let direct = focuses
            .iter()
            .filter(|group| group.iter().any(|word| mentions(headline, word)))
            .count() as f32
            / focuses.len() as f32;
        *score += 18.0 * direct * best;
        if direct > 0.0 {
            reasons.push("标题/请求直接涉及问题所问的动作或状态".into());
        }
    }
    reasons.push(format!(
        "同一段内容覆盖 {:.0}% 的有效查询词权重",
        best * 100.0
    ));
}
