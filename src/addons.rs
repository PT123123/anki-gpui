//! AnkiWeb add-on ports B23-B28: the decision logic behind the add-on toolbox.
//!
//! Mirrors `anki-qt/src/addons.cpp` byte for byte in behaviour. Everything here
//! is a pure function so the fast offscreen gate (`cargo test`) can cover the
//! decisions; collection/network work lives in `Backend` and the UI shell.

/// B23 · Turn an HTML note field into plain text safe for speech synthesis.
/// Tags are stripped, block breaks become spaces, the common HTML entities a
/// TTS engine would otherwise read out loud are decoded, and whitespace is
/// collapsed. This is deliberately simpler than `ui::html_to_text`: TTS wants a
/// single flat line, not a readable multi-line document.
pub fn tts_plain_text(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let bytes = html.as_bytes();
    let lower_bytes = lower.as_bytes();
    let mut out = String::with_capacity(html.len());
    let mut index = 0usize;
    while index < html.len() {
        if bytes[index] == b'<' {
            let Some(gt_rel) = lower_bytes[index..].iter().position(|b| *b == b'>') else {
                break; // unterminated tag: drop the rest, same as Qt's regex strip
            };
            let tag = &lower[index..index + gt_rel + 1];
            let inner = tag.trim_start_matches('<').trim_end_matches('>').trim();
            let name = inner
                .trim_start_matches('/')
                .split([' ', '\t', '\n', '\r', '/'])
                .next()
                .unwrap_or("");
            // <br>, <br/> and closing block tags turn into a word boundary.
            if name == "br" || (tag.starts_with("</") && matches!(name, "div" | "p" | "li")) {
                out.push(' ');
            }
            index += gt_rel + 1;
        } else {
            let ch = html[index..].chars().next().expect("non-empty char slice");
            out.push(ch);
            index += ch.len_utf8();
        }
    }
    let decoded = out
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">");
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// B23 · A stable, filesystem-safe media basename. The note id prevents
/// collisions and makes re-running the batch on the same note idempotent.
pub fn tts_media_name(plain_text: &str, note_id: i64, max_chars: usize) -> String {
    let mut slug: String = plain_text
        .chars()
        .flat_map(char::to_lowercase)
        .filter(|ch| ch.is_alphanumeric())
        .collect();
    let limit = max_chars.max(8);
    if slug.chars().count() > limit {
        slug = slug.chars().take(limit).collect();
    }
    if slug.is_empty() {
        slug.push_str("tts");
    }
    format!("tts_{note_id}_{slug}.mp3")
}

/// B23 · The Anki sound reference appended to the target field.
pub fn tts_sound_tag(media_name: &str) -> String {
    if media_name.is_empty() {
        String::new()
    } else {
        format!("[sound:{media_name}]")
    }
}

/// B23 · Split text into synthesis chunks no longer than `max_chars`, preferring
/// the last whitespace in the window so words stay whole.
pub fn tts_chunks(plain_text: &str, max_chars: usize) -> Vec<String> {
    let chars: Vec<char> = plain_text.trim().chars().collect();
    let mut chunks = Vec::new();
    if chars.is_empty() || max_chars == 0 {
        return chunks;
    }
    let mut start = 0usize;
    while start < chars.len() {
        if chars.len() - start <= max_chars {
            chunks.push(chars[start..].iter().collect());
            break;
        }
        let mut split = start + max_chars;
        if let Some(space) = chars[start..split].iter().rposition(|ch| *ch == ' ') {
            let absolute = start + space;
            if absolute > start {
                split = absolute;
            }
        }
        chunks.push(chars[start..split].iter().collect::<String>().trim().to_string());
        start = split;
        while start < chars.len() && chars[start] == ' ' {
            start += 1;
        }
    }
    chunks
}

/// B24 · Parse "+3d" / "-1d" / "1m" / bare integers into a day delta.
/// `None` means invalid input (the caller keeps the old schedule).
pub fn parse_due_offset(text: &str) -> Option<i32> {
    let value = text.trim();
    if value.is_empty() {
        return None;
    }
    let bytes = value.as_bytes();
    let mut index = 0usize;
    let mut negative = false;
    if bytes[index] == b'+' || bytes[index] == b'-' {
        negative = bytes[index] == b'-';
        index += 1;
    }
    let digits_start = index;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        index += 1;
    }
    if index == digits_start || index > digits_start + 9 {
        return None;
    }
    let amount: i32 = value[digits_start..index].parse().ok()?;
    let factor = match bytes.get(index).copied() {
        None => 1,
        Some(b'd' | b'D') => 1,
        Some(b'w' | b'W') => 7,
        Some(b'm' | b'M') => 30,
        Some(b'y' | b'Y') => 365,
        Some(_) => return None,
    };
    if index < bytes.len() {
        index += 1;
    }
    if index != bytes.len() {
        return None;
    }
    let signed = if negative { -amount } else { amount };
    signed.checked_mul(factor)
}

/// B24 · Shift each current due day by `offset_days`, clamped at 0 unless the
/// caller allows past-due days.
pub fn due_offsets(current_due: &[i32], offset_days: i32, allow_past: bool) -> Vec<i32> {
    let floor = if allow_past { -365 } else { 0 };
    current_due
        .iter()
        .map(|due| (*due).saturating_add(offset_days).max(floor))
        .collect()
}

/// B24 · Distribute N reviews across D days as evenly as possible; front days
/// receive the remainder.
pub fn load_balance_plan(total_cards: i32, days: i32) -> Vec<i32> {
    if total_cards <= 0 || days <= 0 {
        return Vec::new();
    }
    let (base, remainder) = (total_cards / days, total_cards % days);
    (0..days)
        .map(|index| base + if index < remainder { 1 } else { 0 })
        .collect()
}

/// B24 · Weekday percentages (0=Sun..6=Sat) for easy days. An out-of-range
/// weekday count yields seven normal days.
pub fn easy_day_percentages(weekdays_off: i32, reduction: f32) -> Vec<f32> {
    let mut result = vec![1.0f32; 7];
    if weekdays_off <= 0 || weekdays_off >= 7 {
        return result;
    }
    let reduction = reduction.clamp(0.0, 1.0);
    for weight in result.iter_mut().take(weekdays_off as usize) {
        *weight = 1.0 - reduction;
    }
    result
}

/// B25 · Corner Review policy: which review a corner popup should surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CornerPolicy {
    pub enabled: bool,
    pub interval_min: i32,
    pub active_from_hour: i32,
    pub active_to_hour: i32,
    pub max_per_day: i32,
}

impl Default for CornerPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_min: 10,
            active_from_hour: 8,
            active_to_hour: 22,
            max_per_day: 20,
        }
    }
}

pub fn corner_due(policy: &CornerPolicy, hour: i32, shown_today: i32, normal_review_active: bool) -> bool {
    if !policy.enabled || normal_review_active || shown_today >= policy.max_per_day {
        return false;
    }
    hour >= policy.active_from_hour && hour < policy.active_to_hour
}

pub fn corner_countdown_label(seconds_remaining: i32) -> String {
    if seconds_remaining <= 0 {
        "即将弹出".to_string()
    } else if seconds_remaining < 60 {
        format!("{seconds_remaining} 秒后复习")
    } else {
        format!("{} 分钟后复习", seconds_remaining / 60)
    }
}

/// B26 · Exam Planner: how many new cards per day fit before the exam.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExamPlan {
    pub daily_new: i32,
    pub viable: bool,
    pub study_days: i32,
}

pub fn exam_plan(pending_new: i32, days_until_exam: i32, study_days_per_week: i32) -> ExamPlan {
    if pending_new <= 0 || days_until_exam <= 0 || !(1..=7).contains(&study_days_per_week) {
        return ExamPlan::default();
    }
    let sessions = (((days_until_exam as f64 / 7.0) * study_days_per_week as f64).ceil() as i32).max(1);
    ExamPlan {
        daily_new: (pending_new + sessions - 1) / sessions,
        viable: sessions <= days_until_exam,
        study_days: sessions,
    }
}

pub fn exam_plan_label(plan: &ExamPlan) -> String {
    if !plan.viable {
        return "计划不可行：剩余天数不足".to_string();
    }
    format!("每天 {} 张新卡，共 {} 个学习日", plan.daily_new, plan.study_days)
}

/// B27 · Extra native browser column keys to install (no Rust/proto change).
pub fn advanced_browser_columns() -> &'static [&'static str] {
    &["cardReps", "cardLapses", "cardIvl", "noteTags", "cardEase"]
}

/// B28 · A tag shown in the browser with the search query it opens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagLink {
    pub label: String,
    pub search: String,
}

/// Quote the whole tag: spaces and regex characters are data here, not operators.
pub fn tag_search_query(tag: &str) -> String {
    let escaped = tag.replace('\\', "\\\\").replace('"', "\\\"");
    format!("tag:\"{escaped}\"")
}

pub fn tag_links(tags: &[String]) -> Vec<TagLink> {
    tags.iter()
        .filter(|tag| !tag.trim().is_empty())
        .map(|tag| TagLink { label: tag.clone(), search: tag_search_query(tag) })
        .collect()
}

/// UI state for the add-on toolbox overlay. Lives here so `ui.rs` only needs a
/// single field and a small render call (the repo's "new logic in its own
/// module" convention).
#[derive(Clone, Default)]
pub struct AddonToolsState {
    pub search: String,
    pub offset_days: String,
    pub balance_days: String,
    pub weekdays_off: String,
    pub reduction: String,
    pub pending_new: String,
    pub exam_days: String,
    pub weekly_days: String,
    pub field_index: String,
    pub input_active: u8,
    pub report: Option<String>,
    pub busy: bool,
    pub voices: Vec<(String, String)>,
    pub voice_id: String,
}

impl AddonToolsState {
    pub fn new() -> Self {
        Self {
            offset_days: "3".to_string(),
            balance_days: "7".to_string(),
            weekdays_off: "2".to_string(),
            reduction: "0.5".to_string(),
            pending_new: "100".to_string(),
            exam_days: "14".to_string(),
            weekly_days: "7".to_string(),
            field_index: "0".to_string(),
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tts_plain_text_and_chunks() {
        assert_eq!(tts_plain_text("<div>Hello <b>world</b><br>again</div>"), "Hello world again");
        assert_eq!(tts_plain_text("a&nbsp;&amp;b"), "a &b");
        assert_eq!(tts_plain_text("<p>x</p>"), "x");
        let chunks = tts_chunks("one two three four five", 9);
        assert!(chunks.len() >= 2);
        for chunk in &chunks {
            assert!(chunk.chars().count() <= 9, "chunk = {chunk:?}");
            assert_eq!(*chunk, chunk.trim());
        }
        assert!(tts_chunks("   ", 10).is_empty());
        assert!(tts_chunks("abc", 0).is_empty());
        assert_eq!(tts_chunks("abc", 100), vec!["abc"]);
    }

    #[test]
    fn tts_media_names_and_tags() {
        let name = tts_media_name("Hello, World!", 42, 40);
        assert!(name.starts_with("tts_42_"), "name = {name:?}");
        assert!(name.ends_with(".mp3"));
        assert!(!name.contains(' '));
        assert_eq!(name, tts_media_name("Hello, World!", 42, 40));
        assert_eq!(tts_media_name("!!!", 7, 40), "tts_7_tts.mp3");
        assert_eq!(tts_sound_tag(&name), format!("[sound:{name}]"));
        assert_eq!(tts_sound_tag(""), "");
    }

    #[test]
    fn due_offsets_and_parsing() {
        assert_eq!(parse_due_offset("+3"), Some(3));
        assert_eq!(parse_due_offset("-2w"), Some(-14));
        assert_eq!(parse_due_offset("1m"), Some(30));
        assert_eq!(parse_due_offset("garbage"), None);
        assert_eq!(parse_due_offset("3d4"), None);
        assert_eq!(due_offsets(&[0, 5, 10], 3, false), vec![3, 8, 13]);
        assert_eq!(due_offsets(&[0, 1], -5, false), vec![0, 0]);
        assert_eq!(due_offsets(&[0, 1], -5, true), vec![-5, -4]);
    }

    #[test]
    fn load_balance_and_easy_days() {
        assert_eq!(load_balance_plan(10, 3), vec![4, 3, 3]);
        assert_eq!(load_balance_plan(6, 3), vec![2, 2, 2]);
        assert!(load_balance_plan(5, 0).is_empty());
        assert!(load_balance_plan(0, 5).is_empty());
        let easy = easy_day_percentages(2, 0.5);
        assert_eq!(easy.len(), 7);
        assert_eq!(easy[0], 0.5);
        assert_eq!(easy[1], 0.5);
        assert_eq!(easy[2], 1.0);
        assert_eq!(easy_day_percentages(0, 0.5), vec![1.0; 7]);
        assert_eq!(easy_day_percentages(7, 0.5), vec![1.0; 7]);
    }

    #[test]
    fn corner_policy_and_countdown() {
        let policy = CornerPolicy {
            enabled: true,
            active_from_hour: 8,
            active_to_hour: 22,
            max_per_day: 20,
            ..CornerPolicy::default()
        };
        assert!(corner_due(&policy, 12, 5, false));
        assert!(!corner_due(&policy, 7, 5, false));
        assert!(!corner_due(&policy, 22, 5, false));
        assert!(!corner_due(&policy, 12, 20, false));
        assert!(!corner_due(&policy, 12, 5, true));
        assert_eq!(corner_countdown_label(0), "即将弹出");
        assert_eq!(corner_countdown_label(30), "30 秒后复习");
        assert_eq!(corner_countdown_label(600), "10 分钟后复习");
    }

    #[test]
    fn exam_plan_viability() {
        let plan = exam_plan(100, 14, 7);
        assert!(plan.viable);
        assert_eq!(plan.daily_new, 8);
        assert_eq!(plan.study_days, 14);
        assert!(exam_plan_label(&plan).contains("每天 8 张"));
        let plan = exam_plan(100, 7, 3);
        assert_eq!(plan.study_days, 3);
        assert_eq!(plan.daily_new, 34);
        assert!(!exam_plan(0, 10, 5).viable);
        assert!(!exam_plan(100, 0, 5).viable);
        assert!(!exam_plan(100, 10, 0).viable);
        assert!(exam_plan_label(&ExamPlan::default()).contains("不可行"));
    }

    #[test]
    fn browser_columns_and_tag_links() {
        let columns = advanced_browser_columns();
        assert!(columns.contains(&"cardReps"));
        assert!(columns.contains(&"cardLapses"));
        assert!(columns.contains(&"cardIvl"));
        let links = tag_links(&["math".to_string(), "".to_string(), "lang en".to_string()]);
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].label, "math");
        assert_eq!(links[0].search, "tag:\"math\"");
        assert_eq!(links[1].search, "tag:\"lang en\"");
        assert_eq!(tag_search_query("a\"b"), "tag:\"a\\\"b\"");
    }
}
