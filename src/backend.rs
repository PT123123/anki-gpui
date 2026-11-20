//! Safe wrapper over the anki_cxx C ABI, which is the same protobuf service
//! surface AnkiDroid and anki-qt use. rslib itself is untouched.

use std::ffi::CStr;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::null_mut;
use std::time::{SystemTime, UNIX_EPOCH};

use anki_cxx::api;
use anki_proto::backend::BackendInit;
use anki_proto::card_rendering::rendered_template_node::Value as NodeValue;
use anki_proto::card_rendering::{
    CompareAnswerRequest, ExtractClozeForTypingRequest, RenderExistingCardRequest,
    RenderedTemplateNode,
};
use anki_proto::collection::{CloseCollectionRequest, OpenCollectionRequest};
use anki_proto::decks::{DeckNames, GetDeckNamesRequest};
use anki_proto::scheduler::queued_cards::QueuedCard;
use anki_proto::scheduler::{
    bury_or_suspend_cards_request::Mode as DispositionMode, BuryOrSuspendCardsRequest,
    CardAnswer, GetQueuedCardsRequest, QueuedCards,
};
use anki_proto::notes::{Note, NoteId};
use anki_proto::notetypes::{Notetype, NotetypeId, NotetypeNames};
use anki_proto::search::{sort_order::Value as SortValue, SearchRequest, SearchResponse, SortOrder};
use prost::Message;

pub struct Backend {
    handle: u64,
    collection_path: PathBuf,
    media_folder_path: PathBuf,
    media_db_path: PathBuf,
}

/// rslib returns rendered template nodes; the shell wants the same flat HTML
/// string the Python client builds (nodes joined by newlines).
#[derive(Debug, Clone, Default)]
pub struct Rendered {
    pub question: String,
    pub answer: String,
    pub css: String,
}

#[derive(Debug, Clone)]
pub struct TypeAnswer {
    pub target: String,
    pub expected: String,
    pub combining: bool,
}

/// A note reached by a `[[first field]]` wikilink.
#[derive(Debug, Clone)]
pub struct NoteLink {
    pub id: i64,
    pub title: String,
    pub preview: String,
    pub outgoing: bool,
    pub backlink: bool,
}

#[derive(Debug, Clone)]
pub struct BrowserNote {
    pub id: i64,
    pub notetype_id: i64,
    pub is_cloze: bool,
    pub title: String,
    pub preview: String,
    pub fields: Vec<String>,
    pub field_names: Vec<String>,
    pub tags: Vec<String>,
    pub browser_cells: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct BrowserCard {
    pub id: i64,
    pub note: BrowserNote,
    pub template_index: u32,
    pub queue: i32,
    pub due: i32,
    pub browser_cells: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct DeckOverview {
    pub id: i64,
    pub name: String,
    pub level: u32,
    pub new_count: u32,
    pub learning_count: u32,
    pub review_count: u32,
    pub filtered: bool,
    pub collapsed: bool,
}

#[derive(Debug, Clone)]
pub struct MediaCheck {
    pub report: String,
    pub unused: Vec<String>,
    pub missing: Vec<String>,
    pub missing_note_ids: Vec<i64>,
    pub have_trash: bool,
}

#[derive(Debug, Clone, Default)]
pub struct StatsOverview {
    pub new_cards: u32,
    pub learning: u32,
    pub relearning: u32,
    pub young: u32,
    pub mature: u32,
    pub suspended: u32,
    pub buried: u32,
    pub today_answers: u32,
    pub today_correct: u32,
    pub today_seconds: f32,
    pub review_counts: Vec<(i32, u32)>,
    pub review_times_millis: Vec<(i32, u32)>,
    pub answer_buttons: Vec<(String, [u32; 4])>,
    pub true_retention: Vec<(String, [u32; 4])>,
    pub hourly_reviews: Vec<(u32, u32, u32)>,
    pub interval_distribution: Vec<(u32, u32)>,
    pub fsrs_enabled: bool,
    pub future_due: Vec<(i32, u32)>,
}

const SEARCH_NOTES_METHOD: u32 = 2;
const SEARCH_CARDS_METHOD: u32 = 1;
const NOTES_GET_METHOD: u32 = 6;
const NOTES_UPDATE_METHOD: u32 = 5;
const NOTES_NEW_NOTE_METHOD: u32 = 0;
const NOTES_ADD_METHOD: u32 = 1;
const NOTES_DEFAULTS_METHOD: u32 = 3;
const NOTES_REMOVE_METHOD: u32 = 7;
const TAGS_SERVICE: u32 = 45;
// Mirrors the indexes in anki-desktop/out/pylib/anki/_backend_generated.py.
const CONFIG_SERVICE: u32 = 9;
const CONFIG_GET_PREFERENCES: u32 = 9;
const CONFIG_SET_PREFERENCES: u32 = 10;
const DECKS_GET_OR_CREATE_FILTERED: u32 = 19;
const DECKS_ADD_OR_UPDATE_FILTERED: u32 = 20;
// Verified against anki-desktop/out/pylib/anki/_backend_generated.py.
const SCHED_SIMULATE_FSRS_REVIEW: u32 = 33;
const SCHED_SIMULATE_FSRS_WORKLOAD: u32 = 34;

pub fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn date_to_unix_millis(date: &str) -> Result<i64, String> {
    if date.is_empty() { return Ok(0); }
    let invalid = || format!("FSRS 忽略日期无效：{date}（请使用 YYYY-MM-DD）");
    if date.len() != 10 || date.as_bytes().get(4) != Some(&b'-') || date.as_bytes().get(7) != Some(&b'-')
        || !date.bytes().enumerate().all(|(index, byte)| index == 4 || index == 7 || byte.is_ascii_digit()) {
        return Err(invalid());
    }
    let mut parts = date.split('-');
    let year = parts.next().ok_or_else(invalid)?.parse::<i64>().map_err(|_| invalid())?;
    let month = parts.next().ok_or_else(invalid)?.parse::<i64>().map_err(|_| invalid())?;
    let day = parts.next().ok_or_else(invalid)?.parse::<i64>().map_err(|_| invalid())?;
    if parts.next().is_some() || !(1..=9999).contains(&year) || !(1..=12).contains(&month) { return Err(invalid()); }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let month_days = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    if day < 1 || day > month_days[(month - 1) as usize] { return Err(invalid()); }
    let adjusted_year = year - i64::from(month <= 2);
    let era = adjusted_year.div_euclid(400);
    let year_of_era = adjusted_year - era * 400;
    let adjusted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * adjusted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days_since_epoch = era * 146_097 + day_of_era - 719_468;
    Ok(days_since_epoch * 86_400_000)
}

fn summarize_import_response(label: &str, response: anki_proto::import_export::ImportResponse) -> String {
    let log = response.log.unwrap_or_default();
    format!(
        "{label} 导入完成（发现 {} 条）\n新增 {} · 更新 {} · 重复 {} · 冲突 {}\n首字段匹配 {} · 缺少笔记类型 {} · 缺少牌组 {} · 空首字段 {}",
        log.found_notes,
        log.new.len(),
        log.updated.len(),
        log.duplicate.len(),
        log.conflicting.len(),
        log.first_field_match.len(),
        log.missing_notetype.len(),
        log.missing_deck.len(),
        log.empty_first_field.len(),
    )
}

unsafe fn take_error(err: *mut std::ffi::c_char) -> String {
    if err.is_null() {
        return "backend error (no message)".to_string();
    }
    let message = CStr::from_ptr(err).to_string_lossy().into_owned();
    anki_cxx::anki_free_string(err);
    message
}

fn render_latex_image(header: &str, body: &str, footer: &str, svg: bool) -> Result<Vec<u8>, String> {
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH).map(|duration| duration.as_nanos()).unwrap_or_default();
    let temp_dir = std::env::temp_dir().join(format!("anki-gpui-latex-{}-{nonce}", std::process::id()));
    std::fs::create_dir_all(&temp_dir).map_err(|error| format!("创建 LaTeX 临时目录失败：{error}"))?;
    let result = (|| {
        let source = format!("{header}\n{body}\n{footer}\n");
        std::fs::write(temp_dir.join("tmp.tex"), source).map_err(|error| format!("写入 LaTeX 源文件失败：{error}"))?;
        let latex = Command::new("latex").args(["-interaction=nonstopmode", "tmp.tex"]).current_dir(&temp_dir).output()
            .map_err(|error| format!("无法启动 latex：{error}。请安装 LaTeX 并确认命令位于 PATH。"))?;
        if !latex.status.success() {
            return Err(format!("latex 执行失败：{}", String::from_utf8_lossy(&latex.stdout).chars().chain(String::from_utf8_lossy(&latex.stderr).chars()).take(4000).collect::<String>()));
        }
        let (command, args, output_name) = if svg {
            ("dvisvgm", vec!["--no-fonts", "--exact", "-Z", "2", "tmp.dvi", "-o", "tmp.svg"], "tmp.svg")
        } else {
            ("dvipng", vec!["-bg", "Transparent", "-D", "200", "-T", "tight", "tmp.dvi", "-o", "tmp.png"], "tmp.png")
        };
        let generated = Command::new(command).args(args).current_dir(&temp_dir).output()
            .map_err(|error| format!("无法启动 {command}：{error}。请安装对应的 TeX 工具并确认命令位于 PATH。"))?;
        if !generated.status.success() {
            return Err(format!("{command} 执行失败：{}", String::from_utf8_lossy(&generated.stdout).chars().chain(String::from_utf8_lossy(&generated.stderr).chars()).take(4000).collect::<String>()));
        }
        std::fs::read(temp_dir.join(output_name)).map_err(|error| format!("读取生成的 LaTeX 图片失败：{error}"))
    })();
    let _ = std::fs::remove_dir_all(&temp_dir);
    result
}

impl Backend {
    pub fn preferences(&self) -> Result<anki_proto::config::Preferences, String> {
        let bytes = self.run(CONFIG_SERVICE, CONFIG_GET_PREFERENCES, &anki_proto::generic::Empty {})?;
        anki_proto::config::Preferences::decode(bytes.as_slice()).map_err(|error| error.to_string())
    }

    pub fn set_preferences(&self, preferences: &anki_proto::config::Preferences) -> Result<(), String> {
        self.run(CONFIG_SERVICE, CONFIG_SET_PREFERENCES, preferences)?;
        Ok(())
    }

    pub fn next_review_intervals(&self, card_id: i64) -> Result<Vec<String>, String> {
        let bytes = self.run(api::SVC_SCHEDULER, 23, &anki_proto::cards::CardId { cid: card_id })?;
        let states = anki_proto::scheduler::SchedulingStates::decode(bytes.as_slice())
            .map_err(|error| error.to_string())?;
        let bytes = self.run(api::SVC_SCHEDULER, 24, &states)?;
        anki_proto::generic::StringList::decode(bytes.as_slice())
            .map(|list| list.vals)
            .map_err(|error| error.to_string())
    }

    pub fn create_backup(&self, backup_folder: &Path) -> Result<bool, String> {
        self.create_backup_with_policy(backup_folder, true)
    }

    pub fn create_backup_if_needed(&self, backup_folder: &Path) -> Result<bool, String> {
        self.create_backup_with_policy(backup_folder, false)
    }

    fn create_backup_with_policy(&self, backup_folder: &Path, force: bool) -> Result<bool, String> {
        std::fs::create_dir_all(backup_folder).map_err(|error| {
            format!("创建备份目录 {} 失败：{error}", backup_folder.display())
        })?;
        let bytes = self.run(api::SVC_COLLECTION, 2, &anki_proto::collection::CreateBackupRequest {
            backup_folder: backup_folder.to_string_lossy().into_owned(),
            force,
            wait_for_completion: true,
        })?;
        anki_proto::generic::Bool::decode(bytes.as_slice())
            .map(|created| created.val)
            .map_err(|error| error.to_string())
    }

    pub fn restore_collection_backup(&self, backup_path: &Path) -> Result<(), String> {
        let close_request = CloseCollectionRequest { downgrade_to_schema11: false };
        self.run(api::SVC_COLLECTION, api::COL_CLOSE, &close_request)?;

        let import_result = self.run(api::SVC_IMPORT_EXPORT, 0,
            &anki_proto::import_export::ImportCollectionPackageRequest {
                col_path: self.collection_path.to_string_lossy().into_owned(),
                backup_path: backup_path.to_string_lossy().into_owned(),
                media_folder: self.media_folder_path.to_string_lossy().into_owned(),
                media_db: self.media_db_path.to_string_lossy().into_owned(),
            });
        let open_result = self.run(api::SVC_COLLECTION, api::COL_OPEN,
            &OpenCollectionRequest {
                collection_path: self.collection_path.to_string_lossy().into_owned(),
                media_folder_path: self.media_folder_path.to_string_lossy().into_owned(),
                media_db_path: self.media_db_path.to_string_lossy().into_owned(),
            });

        match (import_result, open_result) {
            (Ok(_), Ok(_)) => Ok(()),
            (Err(import_error), Ok(_)) => Err(import_error),
            (Ok(_), Err(open_error)) => Err(format!("备份已导入，但重新打开集合失败：{open_error}")),
            (Err(import_error), Err(open_error)) => Err(format!("恢复失败：{import_error}；并且重新打开原集合失败：{open_error}")),
        }
    }

    pub fn note_is_marked(&self, note_id: i64) -> Result<bool, String> {
        Ok(self.get_note(note_id)?.tags.iter().any(|tag| tag == "marked"))
    }

    pub fn set_note_marked(&self, note_id: i64, marked: bool) -> Result<(), String> {
        let request = anki_proto::tags::NoteIdsAndTagsRequest {
            note_ids: vec![note_id],
            tags: "marked".to_string(),
        };
        let method = if marked { 7 } else { 8 };
        self.run(45, method, &request)?;
        Ok(())
    }

    pub fn clear_unused_tags(&self) -> Result<u32, String> {
        let bytes = self.run(TAGS_SERVICE, 0, &anki_proto::generic::Empty {})?;
        let changes = anki_proto::collection::OpChangesWithCount::decode(bytes.as_slice())
            .map_err(|error| error.to_string())?;
        Ok(changes.count)
    }

    pub fn rename_tag_prefix(&self, current_prefix: &str, new_prefix: &str) -> Result<u32, String> {
        let current_prefix = current_prefix.trim();
        let new_prefix = new_prefix.trim();
        if current_prefix.is_empty() || new_prefix.is_empty() {
            return Err("请输入原标签和新标签名称。".into());
        }
        if current_prefix == new_prefix {
            return Err("新标签名称与原标签相同。".into());
        }
        let bytes = self.run(TAGS_SERVICE, 6, &anki_proto::tags::RenameTagsRequest {
            current_prefix: current_prefix.to_string(),
            new_prefix: new_prefix.to_string(),
        })?;
        let changes = anki_proto::collection::OpChangesWithCount::decode(bytes.as_slice())
            .map_err(|error| error.to_string())?;
        Ok(changes.count)
    }

    pub fn remove_tag_prefix(&self, prefix: &str) -> Result<u32, String> {
        let prefix = prefix.trim();
        if prefix.is_empty() { return Err("请输入要删除的标签前缀。".into()); }
        let bytes = self.run(TAGS_SERVICE, 2, &anki_proto::generic::String { val: prefix.to_string() })?;
        let changes = anki_proto::collection::OpChangesWithCount::decode(bytes.as_slice())
            .map_err(|error| error.to_string())?;
        Ok(changes.count)
    }

    pub fn reparent_tag(&self, tag: &str, new_parent: &str) -> Result<u32, String> {
        let tag = tag.trim();
        let new_parent = new_parent.trim();
        if tag.is_empty() { return Err("请输入要移动的标签。".into()); }
        let bytes = self.run(TAGS_SERVICE, 5, &anki_proto::tags::ReparentTagsRequest {
            tags: vec![tag.to_string()],
            new_parent: new_parent.to_string(),
        })?;
        let changes = anki_proto::collection::OpChangesWithCount::decode(bytes.as_slice())
            .map_err(|error| error.to_string())?;
        Ok(changes.count)
    }

    pub fn tag_tree(&self) -> Result<anki_proto::tags::TagTreeNode, String> {
        let bytes = self.run(TAGS_SERVICE, 4, &anki_proto::generic::Empty {})?;
        anki_proto::tags::TagTreeNode::decode(bytes.as_slice()).map_err(|error| error.to_string())
    }

    pub fn set_tag_collapsed(&self, name: &str, collapsed: bool) -> Result<(), String> {
        self.run(TAGS_SERVICE, 3, &anki_proto::tags::SetTagCollapsedRequest {
            name: name.to_string(),
            collapsed,
        })?;
        Ok(())
    }

    pub fn complete_tags(&self, input: &str, match_limit: u32) -> Result<Vec<String>, String> {
        let bytes = self.run(TAGS_SERVICE, 10, &anki_proto::tags::CompleteTagRequest {
            input: input.to_string(),
            match_limit,
        })?;
        let response = anki_proto::tags::CompleteTagResponse::decode(bytes.as_slice())
            .map_err(|error| error.to_string())?;
        Ok(response.tags)
    }

    pub fn note_links(&self, note_id: i64) -> Result<(String, Vec<NoteLink>), String> {
        let note = self.get_note(note_id)?;
        let title = note.fields.first().cloned().unwrap_or_else(|| format!("笔记 {note_id}"));
        let mut targets = Vec::new();
        for field in &note.fields {
            for target in wikilink_targets(field) {
                if !targets.iter().any(|known: &String| known.eq_ignore_ascii_case(&target)) {
                    targets.push(target);
                }
            }
        }
        let mut links = Vec::new();
        for target in targets.into_iter().take(12) {
            let escaped = target.replace('"', "\\\"");
            let query = format!("\"{escaped}\"");
            let response = self.run(
                api::SVC_SEARCH,
                SEARCH_NOTES_METHOD,
                &SearchRequest { search: query, ..Default::default() },
            )?;
            let found = SearchResponse::decode(response.as_slice()).map_err(|e| e.to_string())?;
            for id in found.ids.into_iter().take(4) {
                if id == note_id || links.iter().any(|link: &NoteLink| link.id == id) { continue; }
                let linked = self.get_note(id)?;
                let Some(linked_title) = linked.fields.first().filter(|field| field.trim().eq_ignore_ascii_case(&target)).cloned() else { continue };
                links.push(NoteLink {
                    id,
                    title: linked_title,
                    preview: linked.fields.get(1).cloned().unwrap_or_default(),
                    outgoing: true,
                    backlink: false,
                });
            }
        }
        // Search for notes mentioning this title, then retain only real wikilinks.
        let escaped = title.replace('"', "\\\"");
        let response = self.run(
            api::SVC_SEARCH,
            SEARCH_NOTES_METHOD,
            &SearchRequest { search: format!("\"{escaped}\""), ..Default::default() },
        )?;
        let found = SearchResponse::decode(response.as_slice()).map_err(|e| e.to_string())?;
        for id in found.ids.into_iter().take(100) {
            if id == note_id { continue; }
            let source = self.get_note(id)?;
            if source.fields.iter().any(|field| wikilink_targets(field).iter().any(|target| target.eq_ignore_ascii_case(&title))) {
                if let Some(existing) = links.iter_mut().find(|link| link.id == id) {
                    existing.backlink = true;
                } else {
                    links.push(NoteLink {
                        id,
                        title: source.fields.first().cloned().unwrap_or_else(|| format!("笔记 {id}")),
                        preview: source.fields.get(1).cloned().unwrap_or_default(),
                        outgoing: false,
                        backlink: true,
                    });
                }
            }
        }
        Ok((title, links))
    }

    pub fn get_note(&self, note_id: i64) -> Result<Note, String> {
        let bytes = self.run(api::SVC_NOTES, NOTES_GET_METHOD, &NoteId { nid: note_id })?;
        Note::decode(bytes.as_slice()).map_err(|e| e.to_string())
    }

    /// Search notes with Anki's native search syntax and return a compact
    /// first-field/second-field preview for the browser list.
    pub fn search_notes(&self, query: &str, limit: usize) -> Result<Vec<BrowserNote>, String> {
        self.search_notes_page(query, 0, limit).map(|(notes, _)| notes)
    }

    pub fn search_notes_page(&self, query: &str, offset: usize, limit: usize) -> Result<(Vec<BrowserNote>, bool), String> {
        self.search_notes_page_sorted(query, offset, limit, true, false)
    }

    pub fn search_notes_page_sorted(&self, query: &str, offset: usize, limit: usize, by_title: bool, reverse: bool) -> Result<(Vec<BrowserNote>, bool), String> {
        self.search_notes_page_ordered(query, offset, limit, if by_title { "noteFld" } else { "noteCrt" }, reverse)
    }

    pub fn search_notes_page_ordered(&self, query: &str, offset: usize, limit: usize, column: &str, reverse: bool) -> Result<(Vec<BrowserNote>, bool), String> {
        let response = self.run(
            api::SVC_SEARCH,
            SEARCH_NOTES_METHOD,
            &SearchRequest {
                search: query.to_string(),
                order: Some(SortOrder {
                    value: Some(SortValue::Builtin(anki_proto::search::sort_order::Builtin {
                        column: column.to_string(),
                        reverse,
                    })),
                }),
            },
        )?;
        let found = SearchResponse::decode(response.as_slice()).map_err(|error| error.to_string())?;
        let total = found.ids.len();
        let ids = found.ids.into_iter().skip(offset).take(limit).collect::<Vec<_>>();
        let has_more = offset.saturating_add(ids.len()) < total;
        let mut notes = ids.into_iter().map(|id| {
            let note = self.get_note(id)?;
            Ok(BrowserNote {
                id,
                notetype_id: note.notetype_id,
                is_cloze: false,
                title: note.fields.first().cloned().unwrap_or_default(),
                preview: note.fields.get(1).cloned().unwrap_or_default(),
                fields: note.fields,
                field_names: Vec::new(),
                tags: note.tags,
                browser_cells: Vec::new(),
            })
        }).collect::<Result<Vec<_>, String>>()?;
        let mut fields_by_notetype = HashMap::new();
        for notetype_id in notes.iter().map(|note| note.notetype_id) {
            if !fields_by_notetype.contains_key(&notetype_id) {
                let bytes = self.run(api::SVC_NOTETYPES, 6, &NotetypeId { ntid: notetype_id })?;
                let notetype = anki_proto::notetypes::Notetype::decode(bytes.as_slice()).map_err(|error| error.to_string())?;
                let is_cloze = notetype.config.as_ref().is_some_and(|config| config.kind == 1);
                fields_by_notetype.insert(notetype_id, (notetype.fields.into_iter().map(|field| field.name).collect::<Vec<_>>(), is_cloze));
            }
        }
        for note in &mut notes {
            if let Some((field_names, is_cloze)) = fields_by_notetype.get(&note.notetype_id) {
                note.field_names = field_names.clone();
                note.is_cloze = *is_cloze;
            }
        }
        Ok((notes, has_more))
    }

    pub fn search_cards_page(&self, query: &str, offset: usize, limit: usize, column: &str, reverse: bool) -> Result<(Vec<BrowserCard>, bool), String> {
        let response = self.run(api::SVC_SEARCH, SEARCH_CARDS_METHOD,
            &SearchRequest {
                search: query.to_string(),
                order: Some(SortOrder { value: Some(SortValue::Builtin(anki_proto::search::sort_order::Builtin {
                    column: column.to_string(), reverse,
                })) }),
            })?;
        let ids = SearchResponse::decode(response.as_slice()).map_err(|error| error.to_string())?.ids;
        let total = ids.len();
        let selected = ids.into_iter().skip(offset).take(limit).collect::<Vec<_>>();
        let has_more = offset.saturating_add(selected.len()) < total;
        let mut notes: HashMap<i64, BrowserNote> = HashMap::new();
        let mut fields_by_notetype: HashMap<i64, (Vec<String>, bool)> = HashMap::new();
        let mut cards = Vec::with_capacity(selected.len());
        for card_id in selected {
            let bytes = self.run(api::SVC_CARDS, 0, &anki_proto::cards::CardId { cid: card_id })?;
            let card = anki_proto::cards::Card::decode(bytes.as_slice()).map_err(|error| error.to_string())?;
            let note = if let Some(note) = notes.get(&card.note_id) {
                note.clone()
            } else {
                let raw = self.get_note(card.note_id)?;
                let mut note = BrowserNote {
                    id: raw.id,
                    notetype_id: raw.notetype_id,
                    is_cloze: false,
                    title: raw.fields.first().cloned().unwrap_or_default(),
                    preview: raw.fields.get(1).cloned().unwrap_or_default(),
                    fields: raw.fields,
                    field_names: Vec::new(),
                    tags: raw.tags,
                    browser_cells: Vec::new(),
                };
                if !fields_by_notetype.contains_key(&note.notetype_id) {
                    let raw_notetype = self.run(api::SVC_NOTETYPES, 6, &NotetypeId { ntid: note.notetype_id })?;
                    let notetype = Notetype::decode(raw_notetype.as_slice()).map_err(|error| error.to_string())?;
                    fields_by_notetype.insert(note.notetype_id,
                        (notetype.fields.iter().map(|field| field.name.clone()).collect(),
                         notetype.config.as_ref().is_some_and(|config| config.kind == 1)));
                }
                if let Some((names, is_cloze)) = fields_by_notetype.get(&note.notetype_id) {
                    note.field_names = names.clone();
                    note.is_cloze = *is_cloze;
                }
                notes.insert(card.note_id, note.clone());
                note
            };
            let browser_cells = self.browser_row_cells(card_id)?;
            cards.push(BrowserCard { id: card_id, note, template_index: card.template_idx, queue: card.queue, due: card.due, browser_cells });
        }
        Ok((cards, has_more))
    }

    pub fn search_note_ids(&self, query: &str) -> Result<Vec<i64>, String> {
        let response = self.run(api::SVC_SEARCH, SEARCH_NOTES_METHOD,
            &SearchRequest { search: query.to_string(), ..Default::default() })?;
        Ok(SearchResponse::decode(response.as_slice()).map_err(|error| error.to_string())?.ids)
    }

    pub fn search_card_ids(&self, query: &str) -> Result<Vec<i64>, String> {
        let response = self.run(api::SVC_SEARCH, SEARCH_CARDS_METHOD,
            &SearchRequest { search: query.to_string(), ..Default::default() })?;
        Ok(SearchResponse::decode(response.as_slice()).map_err(|error| error.to_string())?.ids)
    }

    pub fn note_ids_for_cards(&self, card_ids: &[i64]) -> Result<Vec<i64>, String> {
        let mut note_ids = Vec::with_capacity(card_ids.len());
        for card_id in card_ids {
            let bytes = self.run(api::SVC_CARDS, 0, &anki_proto::cards::CardId { cid: *card_id })?;
            let card = anki_proto::cards::Card::decode(bytes.as_slice()).map_err(|error| error.to_string())?;
            note_ids.push(card.note_id);
        }
        note_ids.sort_unstable();
        note_ids.dedup();
        Ok(note_ids)
    }

    pub fn duplicate_search_query(&self, notetype_id: i64, first_field: &str) -> Result<String, String> {
        let node = anki_proto::search::SearchNode {
            filter: Some(anki_proto::search::search_node::Filter::Dupe(
                anki_proto::search::search_node::Dupe { notetype_id, first_field: first_field.to_string() },
            )),
        };
        let bytes = self.run(api::SVC_SEARCH, 0, &node)?;
        Ok(anki_proto::generic::String::decode(bytes.as_slice()).map_err(|error| error.to_string())?.val)
    }

    pub fn field_search_query(&self, field_name: &str, text: &str, mode: i32) -> Result<String, String> {
        let node = anki_proto::search::SearchNode {
            filter: Some(anki_proto::search::search_node::Filter::Field(
                anki_proto::search::search_node::Field {
                    field_name: field_name.to_string(),
                    text: text.to_string(),
                    mode,
                },
            )),
        };
        let bytes = self.run(api::SVC_SEARCH, 0, &node)?;
        Ok(anki_proto::generic::String::decode(bytes.as_slice()).map_err(|error| error.to_string())?.val)
    }

    pub fn deck_search_query(&self, deck_name: &str) -> Result<String, String> {
        let node = anki_proto::search::SearchNode {
            filter: Some(anki_proto::search::search_node::Filter::Deck(deck_name.to_string())),
        };
        let bytes = self.run(api::SVC_SEARCH, 0, &node)?;
        Ok(anki_proto::generic::String::decode(bytes.as_slice()).map_err(|error| error.to_string())?.val)
    }

    pub fn notetype_search_query(&self, notetype_name: &str) -> Result<String, String> {
        let node = anki_proto::search::SearchNode {
            filter: Some(anki_proto::search::search_node::Filter::Note(notetype_name.to_string())),
        };
        let bytes = self.run(api::SVC_SEARCH, 0, &node)?;
        Ok(anki_proto::generic::String::decode(bytes.as_slice()).map_err(|error| error.to_string())?.val)
    }

    pub fn card_template_search_query(&self, ordinal: u32) -> Result<String, String> {
        let node = anki_proto::search::SearchNode {
            filter: Some(anki_proto::search::search_node::Filter::Template(ordinal)),
        };
        let bytes = self.run(api::SVC_SEARCH, 0, &node)?;
        Ok(anki_proto::generic::String::decode(bytes.as_slice()).map_err(|error| error.to_string())?.val)
    }

    pub fn rated_search_query(&self, days: u32, rating: i32) -> Result<String, String> {
        let node = anki_proto::search::SearchNode {
            filter: Some(anki_proto::search::search_node::Filter::Rated(
                anki_proto::search::search_node::Rated { days, rating },
            )),
        };
        let bytes = self.run(api::SVC_SEARCH, 0, &node)?;
        Ok(anki_proto::generic::String::decode(bytes.as_slice()).map_err(|error| error.to_string())?.val)
    }

    pub fn activity_search_query(&self, mode: u8, days: u32) -> Result<String, String> {
        use anki_proto::search::search_node::Filter;
        let filter = match mode {
            0 => Filter::AddedInDays(days),
            1 => Filter::EditedInDays(days),
            _ => Filter::IntroducedInDays(days),
        };
        let node = anki_proto::search::SearchNode { filter: Some(filter) };
        let bytes = self.run(api::SVC_SEARCH, 0, &node)?;
        Ok(anki_proto::generic::String::decode(bytes.as_slice()).map_err(|error| error.to_string())?.val)
    }

    pub fn due_on_day_search_query(&self, day_offset: i32) -> Result<String, String> {
        let node = anki_proto::search::SearchNode {
            filter: Some(anki_proto::search::search_node::Filter::DueOnDay(day_offset)),
        };
        let bytes = self.run(api::SVC_SEARCH, 0, &node)?;
        Ok(anki_proto::generic::String::decode(bytes.as_slice()).map_err(|error| error.to_string())?.val)
    }

    pub fn due_within_days_search_query(&self, days: i32) -> Result<String, String> {
        let node = anki_proto::search::SearchNode {
            filter: Some(anki_proto::search::search_node::Filter::DueInDays(days)),
        };
        let bytes = self.run(api::SVC_SEARCH, 0, &node)?;
        Ok(anki_proto::generic::String::decode(bytes.as_slice()).map_err(|error| error.to_string())?.val)
    }

    pub fn flag_search_query(&self, flag: i32) -> Result<String, String> {
        let flag = flag.clamp(0, 8);
        let node = anki_proto::search::SearchNode {
            filter: Some(anki_proto::search::search_node::Filter::Flag(flag)),
        };
        let bytes = self.run(api::SVC_SEARCH, 0, &node)?;
        Ok(anki_proto::generic::String::decode(bytes.as_slice()).map_err(|error| error.to_string())?.val)
    }

    pub fn join_search_queries(&self, existing: &str, additional: &str, use_or: bool, negate_additional: bool) -> Result<String, String> {
        let joiner = if use_or {
            anki_proto::search::search_node::group::Joiner::Or
        } else {
            anki_proto::search::search_node::group::Joiner::And
        };
        let additional_node = anki_proto::search::SearchNode {
            filter: Some(anki_proto::search::search_node::Filter::ParsableText(additional.to_string())),
        };
        let additional_node = if negate_additional {
            anki_proto::search::SearchNode {
                filter: Some(anki_proto::search::search_node::Filter::Negated(Box::new(additional_node))),
            }
        } else {
            additional_node
        };
        if existing.trim().is_empty() {
            let bytes = self.run(api::SVC_SEARCH, 0, &additional_node)?;
            return Ok(anki_proto::generic::String::decode(bytes.as_slice()).map_err(|error| error.to_string())?.val);
        }
        let request = anki_proto::search::JoinSearchNodesRequest {
            joiner: joiner as i32,
            existing_node: Some(anki_proto::search::SearchNode {
                filter: Some(anki_proto::search::search_node::Filter::ParsableText(existing.to_string())),
            }),
            additional_node: Some(additional_node),
        };
        let bytes = self.run(api::SVC_SEARCH, 3, &request)?;
        Ok(anki_proto::generic::String::decode(bytes.as_slice()).map_err(|error| error.to_string())?.val)
    }

    pub fn browser_columns(&self) -> Result<Vec<anki_proto::search::browser_columns::Column>, String> {
        let bytes = self.run(api::SVC_SEARCH, 6, &anki_proto::generic::Empty {})?;
        anki_proto::search::BrowserColumns::decode(bytes.as_slice())
            .map(|columns| columns.columns)
            .map_err(|error| error.to_string())
    }

    /// Saved browser searches are stored by Anki as a collection config map.
    pub fn saved_searches(&self) -> Result<HashMap<String, String>, String> {
        let bytes = self.run(CONFIG_SERVICE, 4, &anki_proto::generic::Empty {})?;
        let json = anki_proto::generic::Json::decode(bytes.as_slice()).map_err(|error| error.to_string())?;
        let config: serde_json::Value = serde_json::from_slice(&json.json).map_err(|error| error.to_string())?;
        match config.get("savedFilters") {
            Some(searches) => serde_json::from_value(searches.clone()).map_err(|error| error.to_string()),
            None => Ok(HashMap::new()),
        }
    }

    pub fn save_search(&self, name: &str, query: &str) -> Result<(), String> {
        let mut searches = self.saved_searches()?;
        searches.insert(name.trim().to_string(), query.trim().to_string());
        let request = anki_proto::config::SetConfigJsonRequest {
            key: "savedFilters".into(),
            value_json: serde_json::to_vec(&searches).map_err(|error| error.to_string())?,
            undoable: false,
        };
        self.run(CONFIG_SERVICE, 1, &request)?;
        Ok(())
    }

    pub fn remove_saved_search(&self, name: &str) -> Result<(), String> {
        let mut searches = self.saved_searches()?;
        searches.remove(name);
        let request = anki_proto::config::SetConfigJsonRequest {
            key: "savedFilters".into(),
            value_json: serde_json::to_vec(&searches).map_err(|error| error.to_string())?,
            undoable: false,
        };
        self.run(CONFIG_SERVICE, 1, &request)?;
        Ok(())
    }

    pub fn flag_labels(&self) -> Result<Vec<String>, String> {
        let bytes = self.run(CONFIG_SERVICE, 0, &anki_proto::generic::String { val: "flagLabels".into() })?;
        let json = anki_proto::generic::Json::decode(bytes.as_slice()).map_err(|error| error.to_string())?;
        let labels: HashMap<String, String> = serde_json::from_slice(&json.json).unwrap_or_default();
        let defaults = ["红旗", "橙旗", "绿旗", "蓝旗", "粉旗", "青旗", "紫旗"];
        Ok(defaults.iter().enumerate().map(|(index, default)| {
            labels.get(&(index + 1).to_string()).filter(|label| !label.trim().is_empty()).cloned().unwrap_or_else(|| (*default).to_string())
        }).collect())
    }

    pub fn set_flag_label(&self, index: usize, label: &str) -> Result<Vec<String>, String> {
        if !(1..=7).contains(&index) { return Err("旗标编号必须在 1 到 7 之间。".into()); }
        let bytes = self.run(CONFIG_SERVICE, 0, &anki_proto::generic::String { val: "flagLabels".into() })?;
        let json = anki_proto::generic::Json::decode(bytes.as_slice()).map_err(|error| error.to_string())?;
        let mut labels: HashMap<String, String> = serde_json::from_slice(&json.json).unwrap_or_default();
        let label = label.trim();
        if label.is_empty() { labels.remove(&index.to_string()); }
        else { labels.insert(index.to_string(), label.to_string()); }
        let request = anki_proto::config::SetConfigJsonRequest {
            key: "flagLabels".into(),
            value_json: serde_json::to_vec(&labels).map_err(|error| error.to_string())?,
            undoable: false,
        };
        self.run(CONFIG_SERVICE, 1, &request)?;
        self.flag_labels()
    }

    pub fn prepare_browser_table(&self, notes_mode: bool, columns: &[String]) -> Result<(), String> {
        self.run(CONFIG_SERVICE, 6, &anki_proto::config::SetConfigBoolRequest {
            key: anki_proto::config::config_key::Bool::BrowserTableShowNotesMode as i32,
            value: notes_mode,
            undoable: false,
        })?;
        self.run(api::SVC_SEARCH, 8, &anki_proto::generic::StringList { vals: columns.to_vec() })?;
        Ok(())
    }

    pub fn browser_row_cells(&self, id: i64) -> Result<Vec<String>, String> {
        let bytes = self.run(api::SVC_SEARCH, 7, &anki_proto::generic::Int64 { val: id })?;
        anki_proto::search::BrowserRow::decode(bytes.as_slice())
            .map(|row| row.cells.into_iter().map(|cell| cell.text).collect())
            .map_err(|error| error.to_string())
    }

    pub fn cards_of_note(&self, note_id: i64) -> Result<Vec<i64>, String> {
        let bytes = self.run(api::SVC_NOTES, 12, &NoteId { nid: note_id })?;
        let ids = anki_proto::cards::CardIds::decode(bytes.as_slice()).map_err(|error| error.to_string())?;
        Ok(ids.cids)
    }

    pub fn card_is_suspended(&self, card_id: i64) -> Result<bool, String> {
        let bytes = self.run(api::SVC_CARDS, 0, &anki_proto::cards::CardId { cid: card_id })?;
        let card = anki_proto::cards::Card::decode(bytes.as_slice()).map_err(|error| error.to_string())?;
        Ok(card.queue == -1)
    }

    pub fn card_is_buried(&self, card_id: i64) -> Result<bool, String> {
        let bytes = self.run(api::SVC_CARDS, 0, &anki_proto::cards::CardId { cid: card_id })?;
        let card = anki_proto::cards::Card::decode(bytes.as_slice()).map_err(|error| error.to_string())?;
        Ok(card.queue == -2 || card.queue == -3)
    }

    pub fn set_card_suspended(&self, card_id: i64, suspend: bool) -> Result<(), String> {
        self.set_cards_suspended(vec![card_id], suspend)
    }

    pub fn set_cards_suspended(&self, card_ids: Vec<i64>, suspend: bool) -> Result<(), String> {
        if suspend {
            self.run(api::SVC_SCHEDULER, api::SCHED_BURY_OR_SUSPEND,
                &BuryOrSuspendCardsRequest { card_ids, note_ids: Vec::new(), mode: DispositionMode::Suspend as i32 })?;
        } else {
            let mut suspended = Vec::new();
            for card_id in card_ids {
                let bytes = self.run(api::SVC_CARDS, 0, &anki_proto::cards::CardId { cid: card_id })?;
                let card = anki_proto::cards::Card::decode(bytes.as_slice()).map_err(|error| error.to_string())?;
                if card.queue == -1 { suspended.push(card_id); }
            }
            if !suspended.is_empty() {
                self.run(api::SVC_SCHEDULER, api::SCHED_RESTORE_BURIED,
                    &anki_proto::cards::CardIds { cids: suspended })?;
            }
        }
        Ok(())
    }

    pub fn set_cards_buried(&self, card_ids: Vec<i64>, bury: bool) -> Result<(), String> {
        if bury {
            self.run(api::SVC_SCHEDULER, api::SCHED_BURY_OR_SUSPEND,
                &BuryOrSuspendCardsRequest { card_ids, note_ids: Vec::new(), mode: DispositionMode::BuryUser as i32 })?;
        } else {
            let mut buried = Vec::new();
            for card_id in card_ids {
                let bytes = self.run(api::SVC_CARDS, 0, &anki_proto::cards::CardId { cid: card_id })?;
                let card = anki_proto::cards::Card::decode(bytes.as_slice()).map_err(|error| error.to_string())?;
                if card.queue == -2 || card.queue == -3 { buried.push(card_id); }
            }
            if !buried.is_empty() {
                self.run(api::SVC_SCHEDULER, api::SCHED_RESTORE_BURIED,
                    &anki_proto::cards::CardIds { cids: buried })?;
            }
        }
        Ok(())
    }

    /// Upstream/AnkiConnect bury: scheduler bury records SchedBuried (-2),
    /// unlike the reviewer's manual bury (UserBuried, -3) that
    /// [`Self::set_cards_buried`] writes.
    pub fn bury_cards_scheduled(&self, card_ids: Vec<i64>) -> Result<(), String> {
        if card_ids.is_empty() { return Ok(()); }
        self.run(api::SVC_SCHEDULER, api::SCHED_BURY_OR_SUSPEND,
            &BuryOrSuspendCardsRequest { card_ids, note_ids: Vec::new(), mode: DispositionMode::BurySched as i32 })?;
        Ok(())
    }

    /// AnkiConnect unsuspend: restore the given cards from any buried or
    /// suspended state directly (the UI variant filters by state first).
    pub fn restore_buried_cards(&self, card_ids: Vec<i64>) -> Result<(), String> {
        if card_ids.is_empty() { return Ok(()); }
        self.run(api::SVC_SCHEDULER, api::SCHED_RESTORE_BURIED,
            &anki_proto::cards::CardIds { cids: card_ids })?;
        Ok(())
    }

    /// Remove every card generated by the selected notes while keeping the notes.
    pub fn remove_note_cards(&self, note_ids: Vec<i64>) -> Result<(), String> {
        let mut card_ids = Vec::new();
        for note_id in note_ids {
            card_ids.extend(self.cards_of_note(note_id)?);
        }
        card_ids.sort_unstable();
        card_ids.dedup();
        if card_ids.is_empty() { return Err("所选笔记没有卡片".into()); }
        self.run(
            api::SVC_CARDS,
            2,
            &anki_proto::cards::RemoveCardsRequest { card_ids },
        )?;
        Ok(())
    }

    pub fn remove_cards_by_ids(&self, card_ids: Vec<i64>) -> Result<(), String> {
        if card_ids.is_empty() { return Err("没有选择要删除的卡片".into()); }
        self.run(api::SVC_CARDS, 2, &anki_proto::cards::RemoveCardsRequest { card_ids })?;
        Ok(())
    }

    pub fn set_note_cards_flag(&self, note_ids: Vec<i64>, flag: u32) -> Result<(), String> {
        let mut card_ids = Vec::new();
        for note_id in note_ids {
            card_ids.extend(self.cards_of_note(note_id)?);
        }
        card_ids.sort_unstable();
        card_ids.dedup();
        if card_ids.is_empty() { return Ok(()); }
        self.run(
            api::SVC_CARDS,
            api::CARDS_SET_FLAG,
            &anki_proto::cards::SetFlagRequest { card_ids, flag },
        )?;
        Ok(())
    }

    pub fn set_card_flag_by_id(&self, card_id: i64, flag: u32) -> Result<(), String> {
        self.set_card_flags(vec![card_id], flag)
    }

    pub fn set_card_flags(&self, card_ids: Vec<i64>, flag: u32) -> Result<(), String> {
        if card_ids.is_empty() { return Ok(()); }
        self.run(api::SVC_CARDS, api::CARDS_SET_FLAG,
            &anki_proto::cards::SetFlagRequest { card_ids, flag })?;
        Ok(())
    }

    pub fn move_card_by_id(&self, card_id: i64, deck_id: i64) -> Result<(), String> {
        self.move_cards_to_deck(vec![card_id], deck_id)
    }

    pub fn move_cards_to_deck(&self, card_ids: Vec<i64>, deck_id: i64) -> Result<(), String> {
        if card_ids.is_empty() { return Ok(()); }
        self.run(api::SVC_CARDS, 3,
            &anki_proto::cards::SetDeckRequest { card_ids, deck_id })?;
        Ok(())
    }

    pub fn set_card_due_by_id(&self, card_id: i64, days: &str) -> Result<(), String> {
        self.set_cards_due(vec![card_id], days)
    }

    pub fn set_cards_due(&self, card_ids: Vec<i64>, days: &str) -> Result<(), String> {
        if days.trim().is_empty() { return Err("请先在浏览器工具栏填写到期日或间隔".into()); }
        if card_ids.is_empty() { return Ok(()); }
        self.run(api::SVC_SCHEDULER, 19,
            &anki_proto::scheduler::SetDueDateRequest { card_ids, days: days.trim().to_string(), config_key: None })?;
        Ok(())
    }

    pub fn set_note_cards_deck(&self, note_ids: Vec<i64>, deck_id: i64) -> Result<(), String> {
        let mut card_ids = Vec::new();
        for note_id in note_ids {
            card_ids.extend(self.cards_of_note(note_id)?);
        }
        card_ids.sort_unstable();
        card_ids.dedup();
        if card_ids.is_empty() { return Ok(()); }
        self.run(
            api::SVC_CARDS,
            3,
            &anki_proto::cards::SetDeckRequest { card_ids, deck_id },
        )?;
        Ok(())
    }

    pub fn set_note_cards_suspended(&self, note_ids: Vec<i64>, suspend: bool) -> Result<(), String> {
        let mut card_ids = Vec::new();
        for note_id in note_ids {
            card_ids.extend(self.cards_of_note(note_id)?);
        }
        card_ids.sort_unstable();
        card_ids.dedup();
        if card_ids.is_empty() { return Ok(()); }
        if suspend {
            self.run(
                api::SVC_SCHEDULER,
                api::SCHED_BURY_OR_SUSPEND,
                &BuryOrSuspendCardsRequest {
                    card_ids,
                    note_ids: Vec::new(),
                    mode: DispositionMode::Suspend as i32,
                },
            )?;
        } else {
            let mut suspended = Vec::new();
            for card_id in card_ids {
                let bytes = self.run(api::SVC_CARDS, 0, &anki_proto::cards::CardId { cid: card_id })?;
                let card = anki_proto::cards::Card::decode(bytes.as_slice()).map_err(|error| error.to_string())?;
                if card.queue == -1 { suspended.push(card_id); }
            }
            if !suspended.is_empty() {
                self.run(
                    api::SVC_SCHEDULER,
                    api::SCHED_RESTORE_BURIED,
                    &anki_proto::cards::CardIds { cids: suspended },
                )?;
            }
        }
        Ok(())
    }

    pub fn set_note_cards_buried(&self, note_ids: Vec<i64>, bury: bool) -> Result<(), String> {
        let mut card_ids = Vec::new();
        for note_id in note_ids {
            card_ids.extend(self.cards_of_note(note_id)?);
        }
        card_ids.sort_unstable();
        card_ids.dedup();
        if card_ids.is_empty() { return Ok(()); }
        if bury {
            self.run(
                api::SVC_SCHEDULER,
                api::SCHED_BURY_OR_SUSPEND,
                &BuryOrSuspendCardsRequest {
                    card_ids,
                    note_ids: Vec::new(),
                    mode: DispositionMode::BuryUser as i32,
                },
            )?;
        } else {
            let mut buried = Vec::new();
            for card_id in card_ids {
                let bytes = self.run(api::SVC_CARDS, 0, &anki_proto::cards::CardId { cid: card_id })?;
                let card = anki_proto::cards::Card::decode(bytes.as_slice()).map_err(|error| error.to_string())?;
                if card.queue == -2 || card.queue == -3 { buried.push(card_id); }
            }
            if !buried.is_empty() {
                self.run(
                    api::SVC_SCHEDULER,
                    api::SCHED_RESTORE_BURIED,
                    &anki_proto::cards::CardIds { cids: buried },
                )?;
            }
        }
        Ok(())
    }

    pub fn unbury_deck(&self, deck_id: i64, mode: i32) -> Result<(), String> {
        self.run(api::SVC_SCHEDULER, 13, &anki_proto::scheduler::UnburyDeckRequest { deck_id, mode })?;
        Ok(())
    }

    pub fn set_note_cards_due(&self, note_ids: Vec<i64>, days: &str) -> Result<(), String> {
        let days = days.trim();
        if days.is_empty() { return Err("请输入到期日或间隔".into()); }
        let mut card_ids = Vec::new();
        for note_id in note_ids {
            card_ids.extend(self.cards_of_note(note_id)?);
        }
        card_ids.sort_unstable();
        card_ids.dedup();
        if card_ids.is_empty() { return Err("所选笔记没有可调度的卡片".into()); }
        self.run(
            api::SVC_SCHEDULER,
            19,
            &anki_proto::scheduler::SetDueDateRequest {
                card_ids,
                days: days.to_string(),
                config_key: None,
            },
        )?;
        Ok(())
    }

    pub fn schedule_note_cards_as_new(&self, note_ids: Vec<i64>) -> Result<(), String> {
        let mut card_ids = Vec::new();
        for note_id in note_ids {
            card_ids.extend(self.cards_of_note(note_id)?);
        }
        card_ids.sort_unstable();
        card_ids.dedup();
        if card_ids.is_empty() { return Err("所选笔记没有可调度的卡片".into()); }
        let defaults_bytes = self.run(
            api::SVC_SCHEDULER,
            18,
            &anki_proto::scheduler::ScheduleCardsAsNewDefaultsRequest { context: 0 },
        )?;
        let defaults = anki_proto::scheduler::ScheduleCardsAsNewDefaultsResponse::decode(defaults_bytes.as_slice())
            .map_err(|error| error.to_string())?;
        self.run(
            api::SVC_SCHEDULER,
            17,
            &anki_proto::scheduler::ScheduleCardsAsNewRequest {
                card_ids,
                log: true,
                restore_position: defaults.restore_position,
                reset_counts: defaults.reset_counts,
                context: Some(0),
            },
        )?;
        Ok(())
    }

    pub fn schedule_card_as_new(&self, card_id: i64) -> Result<(), String> {
        self.schedule_cards_as_new(vec![card_id])
    }

    pub fn schedule_cards_as_new(&self, card_ids: Vec<i64>) -> Result<(), String> {
        if card_ids.is_empty() { return Ok(()); }
        let defaults_bytes = self.run(api::SVC_SCHEDULER, 18,
            &anki_proto::scheduler::ScheduleCardsAsNewDefaultsRequest { context: 0 })?;
        let defaults = anki_proto::scheduler::ScheduleCardsAsNewDefaultsResponse::decode(defaults_bytes.as_slice())
            .map_err(|error| error.to_string())?;
        self.run(api::SVC_SCHEDULER, 17, &anki_proto::scheduler::ScheduleCardsAsNewRequest {
            card_ids, log: true,
            restore_position: defaults.restore_position,
            reset_counts: defaults.reset_counts,
            context: Some(0),
        })?;
        Ok(())
    }

    /// Reposition new cards belonging to selected notes using Anki's native scheduler.
    pub fn reposition_note_new_cards(&self, note_ids: Vec<i64>, randomize: bool) -> Result<(), String> {
        let mut card_ids = Vec::new();
        for note_id in note_ids { card_ids.extend(self.cards_of_note(note_id)?); }
        card_ids.sort_unstable();
        card_ids.dedup();
        if card_ids.is_empty() { return Err("所选笔记没有卡片".into()); }
        let defaults_bytes = self.run(api::SVC_SCHEDULER, 29, &anki_proto::generic::Empty {})?;
        let defaults = anki_proto::scheduler::RepositionDefaultsResponse::decode(defaults_bytes.as_slice())
            .map_err(|error| error.to_string())?;
        self.reposition_cards(card_ids, 1, 1, randomize, defaults.shift)
    }

    pub fn reposition_defaults(&self) -> Result<anki_proto::scheduler::RepositionDefaultsResponse, String> {
        let bytes = self.run(api::SVC_SCHEDULER, 29, &anki_proto::generic::Empty {})?;
        anki_proto::scheduler::RepositionDefaultsResponse::decode(bytes.as_slice()).map_err(|error| error.to_string())
    }

    pub fn reposition_cards(&self, card_ids: Vec<i64>, starting_from: u32, step_size: u32, randomize: bool, shift_existing: bool) -> Result<(), String> {
        if card_ids.is_empty() { return Err("没有可重排的新卡".into()); }
        self.run(api::SVC_SCHEDULER, 21, &anki_proto::scheduler::SortCardsRequest {
            card_ids, starting_from, step_size, randomize, shift_existing,
        })?;
        Ok(())
    }

    pub fn grade_cards_now(&self, card_ids: Vec<i64>, rating: i32) -> Result<(), String> {
        if card_ids.is_empty() { return Err("没有可评分的卡片".into()); }
        let rating = rating.clamp(0, 3);
        self.run(api::SVC_SCHEDULER, 20, &anki_proto::scheduler::GradeNowRequest {
            card_ids, rating,
        })?;
        Ok(())
    }

    pub fn sort_deck_new_cards(&self, deck_id: i64, randomize: bool) -> Result<(), String> {
        self.run(api::SVC_SCHEDULER, 22, &anki_proto::scheduler::SortDeckRequest { deck_id, randomize })?;
        Ok(())
    }

    pub fn update_note_fields(&self, note_id: i64, fields: Vec<String>) -> Result<(), String> {
        let mut note = self.get_note(note_id)?;
        if fields.len() != note.fields.len() {
            return Err(format!("字段数量不匹配：期望 {}，收到 {}", note.fields.len(), fields.len()));
        }
        note.fields = fields;
        self.run(
            api::SVC_NOTES,
            NOTES_UPDATE_METHOD,
            &anki_proto::notes::UpdateNotesRequest { notes: vec![note], skip_undo_entry: false },
        )?;
        Ok(())
    }

    /// Create Anki's stock Image Occlusion note type if the collection does not
    /// already contain one. Service/method indexes are from the generated
    /// backend protocol table (service 37, method 3 in this checkout).
    pub fn ensure_image_occlusion_notetype(&self) -> Result<(), String> {
        self.run(37, 3, &anki_proto::generic::Empty {})?;
        Ok(())
    }

    /// Save masks using Anki's native ImageOcclusionService. A zero notetype
    /// id asks Anki to create/use its stock Image Occlusion type.
    pub fn add_image_occlusion_note(
        &self,
        image_path: String,
        occlusions: String,
        header: String,
        back_extra: String,
        tags: Vec<String>,
        notetype_id: i64,
    ) -> Result<(), String> {
        self.run(37, 4, &anki_proto::image_occlusion::AddImageOcclusionNoteRequest {
            image_path,
            occlusions,
            header,
            back_extra,
            tags,
            notetype_id,
        })?;
        Ok(())
    }

    pub fn get_image_occlusion_note(
        &self,
        note_id: i64,
    ) -> Result<anki_proto::image_occlusion::get_image_occlusion_note_response::ImageOcclusionNote, String> {
        use anki_proto::image_occlusion::get_image_occlusion_note_response::Value;
        let bytes = self.run(37, 1, &anki_proto::image_occlusion::GetImageOcclusionNoteRequest { note_id })?;
        let response = anki_proto::image_occlusion::GetImageOcclusionNoteResponse::decode(bytes.as_slice())
            .map_err(|error| error.to_string())?;
        match response.value {
            Some(Value::Note(note)) => Ok(note),
            Some(Value::Error(error)) => Err(error),
            None => Err("Anki 未返回图像遮挡笔记内容。".into()),
        }
    }

    pub fn update_image_occlusion_note(
        &self,
        note_id: i64,
        occlusions: String,
        header: String,
        back_extra: String,
        tags: Vec<String>,
    ) -> Result<(), String> {
        self.run(37, 5, &anki_proto::image_occlusion::UpdateImageOcclusionNoteRequest {
            note_id,
            occlusions,
            header,
            back_extra,
            tags,
        })?;
        Ok(())
    }

    pub fn notetype_names(&self) -> Result<Vec<(i64, String)>, String> {
        let bytes = self.run(api::SVC_NOTETYPES, api::NOTETYPES_GET_NAMES, &anki_proto::generic::Empty {})?;
        let names = NotetypeNames::decode(bytes.as_slice()).map_err(|error| error.to_string())?;
        Ok(names.entries.into_iter().map(|entry| (entry.id, entry.name)).collect())
    }

    pub fn new_note(&self, notetype_id: i64) -> Result<Note, String> {
        let bytes = self.run(api::SVC_NOTES, NOTES_NEW_NOTE_METHOD, &NotetypeId { ntid: notetype_id })?;
        Note::decode(bytes.as_slice()).map_err(|error| error.to_string())
    }

    pub fn notetype_field_names(&self, notetype_id: i64) -> Result<Vec<String>, String> {
        let bytes = self.run(api::SVC_NOTETYPES, 16, &NotetypeId { ntid: notetype_id })?;
        Ok(anki_proto::generic::StringList::decode(bytes.as_slice()).map_err(|error| error.to_string())?.vals)
    }

    pub fn notetype_template_names(&self, notetype_id: i64) -> Result<Vec<String>, String> {
        let notetype = self.get_notetype(notetype_id)?;
        Ok(notetype.templates.into_iter().map(|template| template.name).collect())
    }

    pub fn get_notetype(&self, notetype_id: i64) -> Result<Notetype, String> {
        let bytes = self.run(api::SVC_NOTETYPES, api::NOTETYPES_GET, &NotetypeId { ntid: notetype_id })?;
        Notetype::decode(bytes.as_slice()).map_err(|error| error.to_string())
    }

    pub fn single_notetype_for_notes(&self, note_ids: Vec<i64>) -> Result<i64, String> {
        let bytes = self.run(api::SVC_NOTES, 13, &anki_proto::notes::NoteIds { note_ids })?;
        Ok(NotetypeId::decode(bytes.as_slice()).map_err(|error| error.to_string())?.ntid)
    }

    pub fn change_notetype_info(&self, old_notetype_id: i64, new_notetype_id: i64) -> Result<anki_proto::notetypes::ChangeNotetypeInfo, String> {
        let bytes = self.run(api::SVC_NOTETYPES, 14, &anki_proto::notetypes::GetChangeNotetypeInfoRequest {
            old_notetype_id,
            new_notetype_id,
        })?;
        anki_proto::notetypes::ChangeNotetypeInfo::decode(bytes.as_slice()).map_err(|error| error.to_string())
    }

    pub fn change_notetype(&self, request: anki_proto::notetypes::ChangeNotetypeRequest) -> Result<(), String> {
        self.run(api::SVC_NOTETYPES, 15, &request)?;
        Ok(())
    }

    pub fn update_notetype(&self, notetype: Notetype) -> Result<(), String> {
        // Method 1 is update_notetype in BackendNotetypeService; method indexes are wire protocol.
        let bytes = self.run(api::SVC_NOTETYPES, 1, &notetype)?;
        anki_proto::collection::OpChanges::decode(bytes.as_slice())
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    pub fn add_stock_notetype(&self, kind: i32, name: &str) -> Result<i64, String> {
        let stock = self.run(api::SVC_NOTETYPES, 5, &anki_proto::notetypes::StockNotetype { kind })?;
        let stock = anki_proto::generic::Json::decode(stock.as_slice()).map_err(|error| error.to_string())?;
        let mut schema: serde_json::Value = serde_json::from_slice(&stock.json).map_err(|error| error.to_string())?;
        let object = schema.as_object_mut().ok_or_else(|| "Anki 返回的笔记类型格式无效".to_string())?;
        object.insert("name".into(), serde_json::Value::String(name.to_string()));
        let request = anki_proto::generic::Json { json: serde_json::to_vec(&schema).map_err(|error| error.to_string())? };
        let bytes = self.run(api::SVC_NOTETYPES, 2, &request)?;
        let response = anki_proto::collection::OpChangesWithId::decode(bytes.as_slice()).map_err(|error| error.to_string())?;
        Ok(response.id)
    }

    pub fn remove_notetype(&self, notetype_id: i64) -> Result<(), String> {
        let bytes = self.run(api::SVC_NOTETYPES, 11, &NotetypeId { ntid: notetype_id })?;
        anki_proto::collection::OpChanges::decode(bytes.as_slice())
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    /// Restore a built-in note type's fields, templates, and CSS through Anki's native service.
    pub fn restore_notetype_to_stock(&self, notetype_id: i64, force_kind: Option<i32>) -> Result<(), String> {
        let request = anki_proto::notetypes::RestoreNotetypeToStockRequest {
            notetype_id: Some(NotetypeId { ntid: notetype_id }),
            force_kind,
        };
        let bytes = self.run(api::SVC_NOTETYPES, 17, &request)?;
        anki_proto::collection::OpChanges::decode(bytes.as_slice())
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    pub fn notetype_use_counts(&self) -> Result<Vec<(i64, String, u32)>, String> {
        let bytes = self.run(api::SVC_NOTETYPES, 9, &anki_proto::generic::Empty {})?;
        let counts = anki_proto::notetypes::NotetypeUseCounts::decode(bytes.as_slice()).map_err(|error| error.to_string())?;
        Ok(counts.entries.into_iter().map(|entry| (entry.id, entry.name, entry.use_count)).collect())
    }

    pub fn render_uncommitted_note_card(&self, note: Note, card_ord: usize) -> Result<(Rendered, String), String> {
        let bytes = self.run(api::SVC_NOTETYPES, 6, &NotetypeId { ntid: note.notetype_id })?;
        let notetype = anki_proto::notetypes::Notetype::decode(bytes.as_slice()).map_err(|error| error.to_string())?;
        let template = notetype.templates.get(card_ord).cloned().ok_or_else(|| "笔记类型中找不到该卡片模板".to_string())?;
        let notetype_name = notetype.name;
        let bytes = self.run(api::SVC_CARD_RENDERING, 4,
            &anki_proto::card_rendering::RenderUncommittedCardRequest {
                note: Some(note), card_ord: card_ord as u32, template: Some(template),
                fill_empty: true, partial_render: false,
            })?;
        let response = anki_proto::card_rendering::RenderCardResponse::decode(bytes.as_slice()).map_err(|error| error.to_string())?;
        Ok((Rendered {
            question: join_nodes(&response.question_nodes),
            answer: join_nodes(&response.answer_nodes),
            css: response.css,
        }, notetype_name))
    }

    pub fn render_browser_note_edit_preview(&self, note_id: i64, fields: Vec<String>, card_ord: usize) -> Result<(Rendered, String), String> {
        let mut note = self.get_note(note_id)?;
        if fields.len() != note.fields.len() {
            return Err(format!("字段数量不匹配：期望 {}，收到 {}", note.fields.len(), fields.len()));
        }
        note.fields = fields;
        self.render_uncommitted_note_card(note, card_ord)
    }

    pub fn defaults_for_adding(&self, home_deck_id: i64) -> Result<anki_proto::notes::DeckAndNotetype, String> {
        let bytes = self.run(
            api::SVC_NOTES,
            NOTES_DEFAULTS_METHOD,
            &anki_proto::notes::DefaultsForAddingRequest { home_deck_of_current_review_card: home_deck_id },
        )?;
        anki_proto::notes::DeckAndNotetype::decode(bytes.as_slice()).map_err(|error| error.to_string())
    }

    pub fn add_note(&self, note: Note, deck_id: i64) -> Result<i64, String> {
        let bytes = self.run(
            api::SVC_NOTES,
            NOTES_ADD_METHOD,
            &anki_proto::notes::AddNoteRequest { note: Some(note), deck_id },
        )?;
        Ok(anki_proto::notes::AddNoteResponse::decode(bytes.as_slice())
            .map_err(|error| error.to_string())?.note_id)
    }

    pub fn note_fields_check(&self, note: &Note) -> Result<i32, String> {
        let bytes = self.run(api::SVC_NOTES, 11, note)?;
        let response = anki_proto::notes::NoteFieldsCheckResponse::decode(bytes.as_slice())
            .map_err(|error| error.to_string())?;
        Ok(response.state)
    }

    pub fn remove_notes(&self, note_ids: Vec<i64>) -> Result<(), String> {
        if note_ids.is_empty() { return Ok(()); }
        self.run(
            api::SVC_NOTES,
            NOTES_REMOVE_METHOD,
            &anki_proto::notes::RemoveNotesRequest { note_ids, card_ids: Vec::new() },
        )?;
        Ok(())
    }

    pub fn update_note_tags(&self, note_ids: Vec<i64>, tags: &str, add: bool) -> Result<(), String> {
        if note_ids.is_empty() { return Ok(()); }
        if tags.split_whitespace().next().is_none() { return Err("请输入至少一个标签".into()); }
        self.run(
            TAGS_SERVICE,
            if add { 7 } else { 8 },
            &anki_proto::tags::NoteIdsAndTagsRequest { note_ids, tags: tags.to_string() },
        )?;
        Ok(())
    }

    pub fn all_tags(&self) -> Result<Vec<String>, String> {
        let bytes = self.run(api::SVC_TAGS, api::TAGS_ALL, &anki_proto::generic::Empty {})?;
        let list = anki_proto::generic::StringList::decode(bytes.as_slice()).map_err(|e| e.to_string())?;
        Ok(list.vals)
    }

    pub fn get_card(&self, card_id: i64) -> Result<anki_proto::cards::Card, String> {
        let bytes = self.run(api::SVC_CARDS, api::CARDS_GET, &anki_proto::cards::CardId { cid: card_id })?;
        anki_proto::cards::Card::decode(bytes.as_slice()).map_err(|error| error.to_string())
    }

    pub fn find_replace_note_tags(&self, note_ids: Vec<i64>, search: &str, replacement: &str, regex: bool, match_case: bool) -> Result<u32, String> {
        if note_ids.is_empty() { return Err("请先选择要处理的笔记。".into()); }
        if search.is_empty() { return Err("请输入要查找的标签。".into()); }
        let bytes = self.run(TAGS_SERVICE, 9, &anki_proto::tags::FindAndReplaceTagRequest {
            note_ids,
            search: search.to_string(),
            replacement: replacement.to_string(),
            regex,
            match_case,
        })?;
        let changes = anki_proto::collection::OpChangesWithCount::decode(bytes.as_slice())
            .map_err(|error| error.to_string())?;
        Ok(changes.count)
    }

    pub fn find_replace_notes(&self, note_ids: Vec<i64>, search: &str, replacement: &str, regex: bool, match_case: bool) -> Result<u32, String> {
        if note_ids.is_empty() { return Err("请先选择要处理的笔记".into()); }
        if search.is_empty() { return Err("请输入查找内容".into()); }
        let bytes = self.run(api::SVC_SEARCH, 5, &anki_proto::search::FindAndReplaceRequest {
            nids: note_ids, search: search.to_string(), replacement: replacement.to_string(),
            regex, match_case, field_name: String::new(),
        })?;
        let changes = anki_proto::collection::OpChangesWithCount::decode(bytes.as_slice()).map_err(|error| error.to_string())?;
        Ok(changes.count)
    }

    pub fn open(dir: &Path, collection: &Path) -> Result<Self, String> {
        let init = BackendInit {
            preferred_langs: vec!["zh-CN".into(), "en".into()],
            ..Default::default()
        };
        let bytes = init.encode_to_vec();
        let mut handle = 0u64;
        let mut err = null_mut();
        let code = unsafe {
            anki_cxx::anki_backend_init(bytes.as_ptr(), bytes.len() as u32, &mut handle, &mut err)
        };
        if code != 0 {
            return Err(unsafe { take_error(err) });
        }

        let collection_path = dir.join(collection);
        let media_folder_path = dir.join("media");
        let media_db_path = dir.join("media.db");
        let backend = Self {
            handle,
            collection_path: collection_path.clone(),
            media_folder_path: media_folder_path.clone(),
            media_db_path: media_db_path.clone(),
        };
        let request = OpenCollectionRequest {
            collection_path: collection_path.to_string_lossy().into_owned(),
            media_folder_path: media_folder_path.to_string_lossy().into_owned(),
            media_db_path: media_db_path.to_string_lossy().into_owned(),
        };
        backend.run(api::SVC_COLLECTION, api::COL_OPEN, &request)?;
        Ok(backend)
    }

    fn run(&self, service: u32, method: u32, request: &impl Message) -> Result<Vec<u8>, String> {
        let input = request.encode_to_vec();
        let mut out: *mut u8 = null_mut();
        let mut out_len = 0u32;
        let mut err = null_mut();
        let code = unsafe {
            anki_cxx::anki_backend_run(
                self.handle,
                service,
                method,
                input.as_ptr(),
                input.len() as u32,
                &mut out,
                &mut out_len,
                &mut err,
            )
        };
        if code != 0 {
            return Err(unsafe { take_error(err) });
        }
        let bytes = if out.is_null() {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(out, out_len as usize).to_vec() }
        };
        unsafe { anki_cxx::anki_free_bytes(out, out_len) };
        Ok(bytes)
    }

    pub fn deck_names(&self) -> Result<Vec<(i64, String)>, String> {
        let reply = self.run(
            api::SVC_DECKS,
            api::DECKS_GET_NAMES,
            &GetDeckNamesRequest {
                skip_empty_default: true,
                include_filtered: true,
            },
        )?;
        let names = DeckNames::decode(reply.as_slice()).map_err(|e| e.to_string())?;
        Ok(names.entries.into_iter().map(|e| (e.id, e.name)).collect())
    }

    /// Like [`Self::deck_names`] but keeps the empty default deck — the
    /// AnkiConnect surface must list it (upstream API semantics).
    pub fn deck_names_with_default(&self) -> Result<Vec<(i64, String)>, String> {
        let reply = self.run(
            api::SVC_DECKS,
            api::DECKS_GET_NAMES,
            &GetDeckNamesRequest {
                skip_empty_default: false,
                include_filtered: true,
            },
        )?;
        let names = DeckNames::decode(reply.as_slice()).map_err(|e| e.to_string())?;
        Ok(names.entries.into_iter().map(|e| (e.id, e.name)).collect())
    }

    pub fn add_deck(&self, name: &str) -> Result<i64, String> {
        let name = name.trim();
        if name.is_empty() { return Err("请输入牌组名称".into()); }
        let bytes = self.run(
            api::SVC_DECKS,
            0,
            &anki_proto::generic::Empty {},
        )?;
        let mut deck = anki_proto::decks::Deck::decode(bytes.as_slice()).map_err(|e| e.to_string())?;
        deck.name = name.to_string();
        let bytes = self.run(api::SVC_DECKS, api::DECKS_ADD, &deck)?;
        let result = anki_proto::collection::OpChangesWithId::decode(bytes.as_slice()).map_err(|e| e.to_string())?;
        Ok(result.id)
    }

    pub fn create_filtered_deck(&self, name: &str, search: &str, card_limit: u32, order: i32, second_search: Option<(&str, u32, i32)>, reschedule: bool) -> Result<i64, String> {
        let name = name.trim();
        let search = search.trim();
        if name.is_empty() { return Err("请输入筛选牌组名称".into()); }
        if search.is_empty() { return Err("请输入 Anki 搜索条件".into()); }
        if card_limit == 0 { return Err("卡片上限必须大于 0".into()); }
        let bytes = self.run(api::SVC_DECKS, DECKS_GET_OR_CREATE_FILTERED, &anki_proto::decks::DeckId { did: 0 })?;
        let mut deck = anki_proto::decks::FilteredDeckForUpdate::decode(bytes.as_slice()).map_err(|error| error.to_string())?;
        deck.name = name.to_string();
        let config = deck.config.as_mut().ok_or_else(|| "Anki 未返回筛选牌组设置".to_string())?;
        config.reschedule = reschedule;
        let mut search_terms = vec![anki_proto::decks::deck::filtered::SearchTerm {
            search: search.to_string(),
            limit: card_limit,
            order,
        }];
        if let Some((search, limit, order)) = second_search {
            if search.trim().is_empty() { return Err("第二条筛选条件不能为空".into()); }
            if limit == 0 { return Err("第二条筛选条件的卡片上限必须大于 0".into()); }
            search_terms.push(anki_proto::decks::deck::filtered::SearchTerm {
                search: search.trim().to_string(), limit, order,
            });
        }
        config.search_terms = search_terms;
        let bytes = self.run(api::SVC_DECKS, DECKS_ADD_OR_UPDATE_FILTERED, &deck)?;
        let result = anki_proto::collection::OpChangesWithId::decode(bytes.as_slice()).map_err(|error| error.to_string())?;
        Ok(result.id)
    }

    pub fn rebuild_filtered_deck(&self, deck_id: i64) -> Result<u32, String> {
        let bytes = self.run(api::SVC_SCHEDULER, 16, &anki_proto::decks::DeckId { did: deck_id })?;
        let result = anki_proto::collection::OpChangesWithCount::decode(bytes.as_slice()).map_err(|error| error.to_string())?;
        Ok(result.count)
    }

    pub fn empty_filtered_deck(&self, deck_id: i64) -> Result<(), String> {
        self.run(api::SVC_SCHEDULER, 15, &anki_proto::decks::DeckId { did: deck_id })?;
        Ok(())
    }

    pub fn custom_study(&self, deck_id: i64, action: u8, amount: u32) -> Result<(), String> {
        use anki_proto::scheduler::custom_study_request::Value;
        let value = match action {
            0 => Value::NewLimitDelta(amount.min(i32::MAX as u32) as i32),
            1 => Value::ReviewLimitDelta(amount.min(i32::MAX as u32) as i32),
            2 => Value::ForgotDays(amount),
            3 => Value::ReviewAheadDays(amount),
            4 => Value::PreviewDays(amount),
            _ => return Err("未知的自定义学习操作".into()),
        };
        let request = anki_proto::scheduler::CustomStudyRequest { deck_id, value: Some(value) };
        self.run(api::SVC_SCHEDULER, 27, &request)?;
        Ok(())
    }

    pub fn rename_deck(&self, deck_id: i64, name: &str) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty() { return Err("请输入新牌组名称".into()); }
        self.run(api::SVC_DECKS, 18, &anki_proto::decks::RenameDeckRequest {
            deck_id,
            new_name: name.to_string(),
        })?;
        Ok(())
    }

    pub fn remove_deck(&self, deck_id: i64) -> Result<(), String> {
        self.run(api::SVC_DECKS, api::DECKS_REMOVE, &anki_proto::decks::DeckIds { dids: vec![deck_id] })?;
        Ok(())
    }

    pub fn reparent_deck(&self, deck_id: i64, new_parent: i64) -> Result<(), String> {
        self.run(api::SVC_DECKS, 17, &anki_proto::decks::ReparentDecksRequest {
            deck_ids: vec![deck_id],
            new_parent,
        })?;
        Ok(())
    }

    pub fn import_package(&self, path: &Path) -> Result<(), String> {
        let presets = self.import_apkg_presets()?;
        self.import_apkg(path, &presets)
    }

    /// 39/3 的原始应答字节；调用方可缓存后原样传回 [`Self::import_apkg`]。
    pub fn import_apkg_presets(&self) -> Result<Vec<u8>, String> {
        self.run(api::SVC_IMPORT_EXPORT, api::IMPORT_EXPORT_PRESETS, &anki_proto::generic::Empty {})
    }

    pub fn import_apkg(&self, path: &Path, presets: &[u8]) -> Result<(), String> {
        let options = anki_proto::import_export::ImportAnkiPackageOptions::decode(presets)
            .map_err(|e| e.to_string())?;
        self.run(api::SVC_IMPORT_EXPORT, api::IMPORT_EXPORT_IMPORT_APKG, &anki_proto::import_export::ImportAnkiPackageRequest {
            package_path: path.to_string_lossy().into_owned(),
            options: Some(options),
        })?;
        Ok(())
    }

    pub fn import_json_file(&self, path: &Path) -> Result<String, String> {
        let bytes = self.run(api::SVC_IMPORT_EXPORT, 9, &anki_proto::generic::String {
            val: path.to_string_lossy().into_owned(),
        })?;
        let response = anki_proto::import_export::ImportResponse::decode(bytes.as_slice())
            .map_err(|error| error.to_string())?;
        Ok(summarize_import_response("Anki JSON", response))
    }

    pub fn export_package(&self, path: &Path, deck_id: Option<i64>) -> Result<(), String> {
        let limit = deck_id.map(|deck_id| anki_proto::import_export::export_limit::Limit::DeckId(deck_id))
            .unwrap_or_else(|| anki_proto::import_export::export_limit::Limit::WholeCollection(anki_proto::generic::Empty {}));
        self.run(api::SVC_IMPORT_EXPORT, api::IMPORT_EXPORT_EXPORT_APKG, &anki_proto::import_export::ExportAnkiPackageRequest {
            out_path: path.to_string_lossy().into_owned(),
            options: Some(anki_proto::import_export::ExportAnkiPackageOptions {
                with_scheduling: true,
                with_deck_configs: true,
                with_media: true,
                legacy: false,
            }),
            limit: Some(anki_proto::import_export::ExportLimit { limit: Some(limit) }),
        })?;
        Ok(())
    }

    /// LAN sync 推送腿的整库导出：排程 + 牌组配置，媒体按 B22 启发式决定。
    pub fn export_apkg_opt(&self, path: &Path, with_media: bool) -> Result<(), String> {
        self.run(api::SVC_IMPORT_EXPORT, api::IMPORT_EXPORT_EXPORT_APKG, &anki_proto::import_export::ExportAnkiPackageRequest {
            out_path: path.to_string_lossy().into_owned(),
            options: Some(anki_proto::import_export::ExportAnkiPackageOptions {
                with_scheduling: true,
                with_deck_configs: true,
                with_media,
                legacy: false,
            }),
            limit: Some(anki_proto::import_export::ExportLimit {
                limit: Some(anki_proto::import_export::export_limit::Limit::WholeCollection(
                    anki_proto::generic::Empty {},
                )),
            }),
        })?;
        Ok(())
    }

    pub fn export_package_notes(&self, path: &Path, note_ids: Vec<i64>) -> Result<(), String> {
        if note_ids.is_empty() { return Err("请先选择要导出的笔记。".into()); }
        self.run(api::SVC_IMPORT_EXPORT, api::IMPORT_EXPORT_EXPORT_APKG, &anki_proto::import_export::ExportAnkiPackageRequest {
            out_path: path.to_string_lossy().into_owned(),
            options: Some(anki_proto::import_export::ExportAnkiPackageOptions {
                with_scheduling: true,
                with_deck_configs: true,
                with_media: true,
                legacy: false,
            }),
            limit: Some(anki_proto::import_export::ExportLimit {
                limit: Some(anki_proto::import_export::export_limit::Limit::NoteIds(anki_proto::notes::NoteIds { note_ids })),
            }),
        })?;
        Ok(())
    }

    pub fn export_package_cards(&self, path: &Path, card_ids: Vec<i64>) -> Result<(), String> {
        if card_ids.is_empty() { return Err("请先选择要导出的卡片。".into()); }
        self.run(api::SVC_IMPORT_EXPORT, api::IMPORT_EXPORT_EXPORT_APKG, &anki_proto::import_export::ExportAnkiPackageRequest {
            out_path: path.to_string_lossy().into_owned(),
            options: Some(anki_proto::import_export::ExportAnkiPackageOptions {
                with_scheduling: true,
                with_deck_configs: true,
                with_media: true,
                legacy: false,
            }),
            limit: Some(anki_proto::import_export::ExportLimit {
                limit: Some(anki_proto::import_export::export_limit::Limit::CardIds(anki_proto::cards::CardIds { cids: card_ids })),
            }),
        })?;
        Ok(())
    }

    pub fn export_csv(&self, path: &Path, deck_id: Option<i64>, cards: bool) -> Result<u32, String> {
        let limit = deck_id.map(|deck_id| anki_proto::import_export::export_limit::Limit::DeckId(deck_id))
            .unwrap_or_else(|| anki_proto::import_export::export_limit::Limit::WholeCollection(anki_proto::generic::Empty {}));
        let bytes = if cards {
            self.run(api::SVC_IMPORT_EXPORT, 8, &anki_proto::import_export::ExportCardCsvRequest {
                out_path: path.to_string_lossy().into_owned(),
                with_html: true,
                limit: Some(anki_proto::import_export::ExportLimit { limit: Some(limit) }),
            })?
        } else {
            self.run(api::SVC_IMPORT_EXPORT, 7, &anki_proto::import_export::ExportNoteCsvRequest {
                out_path: path.to_string_lossy().into_owned(),
                with_html: true,
                with_tags: true,
                with_deck: true,
                with_notetype: true,
                with_guid: true,
                limit: Some(anki_proto::import_export::ExportLimit { limit: Some(limit) }),
            })?
        };
        let count = anki_proto::generic::UInt32::decode(bytes.as_slice()).map_err(|e| e.to_string())?;
        Ok(count.val)
    }

    pub fn export_csv_ids(&self, path: &Path, ids: Vec<i64>, cards: bool) -> Result<u32, String> {
        if ids.is_empty() { return Err("请先选择要导出的内容。".into()); }
        let limit = if cards {
            anki_proto::import_export::export_limit::Limit::CardIds(anki_proto::cards::CardIds { cids: ids })
        } else {
            anki_proto::import_export::export_limit::Limit::NoteIds(anki_proto::notes::NoteIds { note_ids: ids })
        };
        let bytes = if cards {
            self.run(api::SVC_IMPORT_EXPORT, 8, &anki_proto::import_export::ExportCardCsvRequest {
                out_path: path.to_string_lossy().into_owned(),
                with_html: true,
                limit: Some(anki_proto::import_export::ExportLimit { limit: Some(limit) }),
            })?
        } else {
            self.run(api::SVC_IMPORT_EXPORT, 7, &anki_proto::import_export::ExportNoteCsvRequest {
                out_path: path.to_string_lossy().into_owned(),
                with_html: true,
                with_tags: true,
                with_deck: true,
                with_notetype: true,
                with_guid: true,
                limit: Some(anki_proto::import_export::ExportLimit { limit: Some(limit) }),
            })?
        };
        let count = anki_proto::generic::UInt32::decode(bytes.as_slice()).map_err(|error| error.to_string())?;
        Ok(count.val)
    }

    pub fn csv_import_metadata(&self, path: &Path, deck_id: i64) -> Result<(anki_proto::import_export::CsvMetadata, String), String> {
        let bytes = self.run(api::SVC_IMPORT_EXPORT, 5, &anki_proto::import_export::CsvMetadataRequest {
            path: path.to_string_lossy().into_owned(),
            delimiter: None,
            notetype_id: None,
            deck_id: Some(deck_id),
            is_html: None,
        })?;
        let metadata = anki_proto::import_export::CsvMetadata::decode(bytes.as_slice()).map_err(|e| e.to_string())?;
        let delimiter = match metadata.delimiter { 0 => "制表符", 1 => "|", 2 => ";", 3 => ":", 4 => ",", 5 => "空格", _ => "自动" };
        let mut preview = format!("分隔符：{delimiter} · {} 列\n列名：{}", metadata.column_labels.len(), metadata.column_labels.join(" | "));
        preview.push_str(&format!("\n预览（最多 {} 行）：", metadata.preview.len()));
        for row in &metadata.preview {
            preview.push('\n');
            preview.push_str(&row.vals.join("  |  "));
        }
        preview.push_str("\n\n字段映射使用 Anki 自动推断；导入目标为当前牌组。请确认预览后继续。");
        Ok((metadata, preview))
    }

    pub fn import_csv(&self, path: &Path, metadata: anki_proto::import_export::CsvMetadata) -> Result<String, String> {
        let bytes = self.run(api::SVC_IMPORT_EXPORT, 6, &anki_proto::import_export::ImportCsvRequest {
            path: path.to_string_lossy().into_owned(),
            metadata: Some(metadata),
        })?;
        let result = anki_proto::import_export::ImportResponse::decode(bytes.as_slice()).map_err(|e| e.to_string())?;
        Ok(summarize_import_response("CSV", result))
    }

    pub fn check_media(&self) -> Result<MediaCheck, String> {
        let bytes = self.run(41, 1, &anki_proto::generic::Empty {})?;
        let report = anki_proto::media::CheckMediaResponse::decode(bytes.as_slice()).map_err(|e| e.to_string())?;
        let summary = if !report.report.is_empty() { report.report.clone() }
            else { format!("媒体检查完成：{} 个缺失文件，{} 个未使用文件。", report.missing.len(), report.unused.len()) };
        Ok(MediaCheck {
            report: summary,
            unused: report.unused,
            missing: report.missing,
            missing_note_ids: report.missing_media_notes,
            have_trash: report.have_trash,
        })
    }

    pub fn trash_unused_media(&self, files: Vec<String>) -> Result<(), String> {
        if files.is_empty() { return Ok(()); }
        self.run(41, 4, &anki_proto::media::TrashMediaFilesRequest { fnames: files })?;
        Ok(())
    }

    pub fn add_media_from_path(&self, path: &Path) -> Result<String, String> {
        let bytes = self.run(41, 3, &anki_proto::media::AddMediaFromPathRequest {
            path: path.to_string_lossy().into_owned(),
        })?;
        let filename = anki_proto::generic::String::decode(bytes.as_slice())
            .map_err(|error| error.to_string())?;
        Ok(filename.val)
    }

    pub fn add_media_from_url(&self, url: &str) -> Result<String, String> {
        let bytes = self.run(41, 0, &anki_proto::media::AddMediaFromUrlRequest { url: url.to_string() })?;
        let response = anki_proto::media::AddMediaFromUrlResponse::decode(bytes.as_slice())
            .map_err(|error| error.to_string())?;
        if let Some(error) = response.error { return Err(error); }
        response.filename.ok_or_else(|| "Anki 未返回已导入媒体的文件名。".into())
    }

    pub fn add_media_file(&self, desired_name: &str, data: Vec<u8>) -> Result<String, String> {
        let bytes = self.run(
            api::SVC_MEDIA,
            api::MEDIA_ADD_FILE,
            &anki_proto::media::AddMediaFileRequest { desired_name: desired_name.to_string(), data },
        )?;
        let filename = anki_proto::generic::String::decode(bytes.as_slice())
            .map_err(|error| error.to_string())?;
        Ok(filename.val)
    }

    /// Generate missing LaTeX media using Anki's native extraction and media
    /// services, with the same local TeX commands used by the desktop client.
    pub fn render_all_latex(&self, mut progress: impl FnMut(u32) -> bool) -> Result<(u32, Option<(i64, String)>), String> {
        let note_ids = self.search_note_ids("")?;
        let preferences = self.preferences()?;
        let render_enabled = preferences.editing.is_some_and(|editing| editing.render_latex);
        let mut notetypes: HashMap<i64, Notetype> = HashMap::new();
        let mut checked = 0u32;
        for note_id in note_ids {
            let note = self.get_note(note_id)?;
            if !note.fields.iter().any(|field| field.contains('[')) { continue; }
            if !notetypes.contains_key(&note.notetype_id) {
                notetypes.insert(note.notetype_id, self.get_notetype(note.notetype_id)?);
            }
            let notetype = &notetypes[&note.notetype_id];
            let config = notetype.config.as_ref().ok_or_else(|| format!("笔记类型 {} 缺少 LaTeX 配置。", notetype.name))?;
            let response = self.run(api::SVC_CARD_RENDERING, 4, &anki_proto::card_rendering::ExtractLatexRequest {
                text: note.fields.join("\x1f"),
                svg: config.latex_svg,
                expand_clozes: true,
            })?;
            let extracted = anki_proto::card_rendering::ExtractLatexResponse::decode(response.as_slice()).map_err(|error| error.to_string())?;
            for latex in extracted.latex {
                if self.media_folder_path.join(&latex.filename).is_file() { continue; }
                if !render_enabled {
                    return Ok((checked, Some((note_id, "LaTeX 生成已在偏好设置中关闭；请启用“渲染 LaTeX”后重试。".into()))));
                }
                let image = match render_latex_image(&config.latex_pre, &latex.latex_body, &config.latex_post, config.latex_svg) {
                    Ok(image) => image,
                    Err(error) => return Ok((checked, Some((note_id, error)))),
                };
                let saved = self.run(41, 2, &anki_proto::media::AddMediaFileRequest { desired_name: latex.filename, data: image })?;
                let _ = anki_proto::generic::String::decode(saved.as_slice()).map_err(|error| error.to_string())?;
            }
            checked = checked.saturating_add(1);
            if !progress(checked) { return Ok((checked, None)); }
        }
        Ok((checked, None))
    }

    pub fn restore_media_trash(&self) -> Result<(), String> {
        self.run(41, 6, &anki_proto::generic::Empty {})?;
        Ok(())
    }

    pub fn empty_media_trash(&self) -> Result<(), String> {
        self.run(41, 5, &anki_proto::generic::Empty {})?;
        Ok(())
    }

    pub fn sync_login(&self, username: &str, password: &str, endpoint: Option<&str>) -> Result<anki_proto::sync::SyncAuth, String> {
        let bytes = self.run(1, 3, &anki_proto::sync::SyncLoginRequest {
            username: username.to_string(),
            password: password.to_string(),
            endpoint: endpoint.filter(|value| !value.trim().is_empty()).map(str::to_string),
        })?;
        anki_proto::sync::SyncAuth::decode(bytes.as_slice()).map_err(|e| e.to_string())
    }

    pub fn sync_collection(&self, auth: &anki_proto::sync::SyncAuth) -> Result<anki_proto::sync::SyncCollectionResponse, String> {
        let bytes = self.run(1, 5, &anki_proto::sync::SyncCollectionRequest { auth: Some(auth.clone()), sync_media: true })?;
        anki_proto::sync::SyncCollectionResponse::decode(bytes.as_slice()).map_err(|e| e.to_string())
    }

    pub fn full_sync(&self, auth: &anki_proto::sync::SyncAuth, upload: bool, server_usn: i32) -> Result<(), String> {
        self.run(1, 6, &anki_proto::sync::FullUploadOrDownloadRequest {
            auth: Some(auth.clone()),
            upload,
            server_usn: Some(server_usn),
        })?;
        self.run(1, 0, auth)?;
        Ok(())
    }

    pub fn sync_progress(&self) -> Result<Option<String>, String> {
        let bytes = self.run(api::SVC_COLLECTION, api::COL_LATEST_PROGRESS, &anki_proto::generic::Empty {})?;
        let progress = anki_proto::collection::Progress::decode(bytes.as_slice()).map_err(|e| e.to_string())?;
        Ok(progress.value.map(|value| match value {
            anki_proto::collection::progress::Value::NormalSync(sync) => format!("{}\n新增：{}\n移除：{}", sync.stage, sync.added, sync.removed),
            anki_proto::collection::progress::Value::FullSync(sync) => format!("全量同步：{} / {} 字节", sync.transferred, sync.total),
            anki_proto::collection::progress::Value::MediaSync(sync) => format!("媒体同步：检查 {} · 添加 {} · 移除 {}", sync.checked, sync.added, sync.removed),
            anki_proto::collection::progress::Value::MediaCheck(text) => text,
            anki_proto::collection::progress::Value::Importing(text) => format!("正在导入：{text}"),
            anki_proto::collection::progress::Value::Exporting(text) => format!("正在导出：{text}"),
            anki_proto::collection::progress::Value::DatabaseCheck(progress) => format!("数据库检查：{} ({}/{})", progress.stage, progress.stage_current, progress.stage_total),
            _ => "正在同步…".to_string(),
        }))
    }

    /// 热力图专用：全历史的逐日复习量（相对调度日键，0=今天、负=过去）。
    /// 与 range 无关，独立取一次（days=0）。
    pub fn review_counts_all(&self, search: &str) -> Result<Vec<(i32, u32)>, String> {
        let bytes = self.run(43, 2, &anki_proto::stats::GraphsRequest { search: search.to_string(), days: 0 })?;
        let graphs = anki_proto::stats::GraphsResponse::decode(bytes.as_slice()).map_err(|e| e.to_string())?;
        let reviews = graphs.reviews.unwrap_or_default();
        let mut counts = reviews.count.into_iter().map(|(day, per_kind)| {
            (day as i32, per_kind.learn + per_kind.relearn + per_kind.young + per_kind.mature + per_kind.filtered)
        }).collect::<Vec<_>>();
        counts.sort_by_key(|(day, _)| *day);
        Ok(counts)
    }

    pub fn collection_stats(&self, search: &str, days: u32) -> Result<StatsOverview, String> {
        let bytes = self.run(43, 2, &anki_proto::stats::GraphsRequest { search: search.to_string(), days })?;
        let graphs = anki_proto::stats::GraphsResponse::decode(bytes.as_slice()).map_err(|e| e.to_string())?;
        let counts = graphs.card_counts.and_then(|counts| counts.excluding_inactive).unwrap_or_default();
        let today = graphs.today.unwrap_or_default();
        let reviews = graphs.reviews.unwrap_or_default();
        let mut review_counts = reviews.count.into_iter().map(|(day, counts)| {
            (day, counts.learn + counts.relearn + counts.young + counts.mature + counts.filtered)
        }).collect::<Vec<_>>();
        review_counts.sort_by_key(|(day, _)| *day);
        let mut review_times_millis = reviews.time.into_iter().map(|(day, times)| {
            (day, times.learn + times.relearn + times.young + times.mature + times.filtered)
        }).collect::<Vec<_>>();
        review_times_millis.sort_by_key(|(day, _)| *day);
        let button_stats = graphs.buttons.unwrap_or_default();
        let button_period = if days == 0 {
            button_stats.all_time
        } else if days <= 30 {
            button_stats.one_month
        } else if days <= 90 {
            button_stats.three_months
        } else {
            button_stats.one_year
        }.unwrap_or_default();
        let answer_buttons = [
            ("学习", button_period.learning),
            ("年轻复习", button_period.young),
            ("成熟复习", button_period.mature),
        ].into_iter().map(|(label, counts)| {
                let mut values = [0; 4];
                for (index, count) in counts.into_iter().take(4).enumerate() { values[index] = count; }
                (label.to_string(), values)
            }).collect();
        let retention = graphs.true_retention.unwrap_or_default();
        let true_retention = [
            ("今天", retention.today),
            ("昨天", retention.yesterday),
            ("本周", retention.week),
            ("本月", retention.month),
            ("本年", retention.year),
            ("全部", retention.all_time),
        ].into_iter().map(|(label, value)| {
            let value = value.unwrap_or_default();
            (label.to_string(), [value.young_passed, value.young_failed, value.mature_passed, value.mature_failed])
        }).collect();
        let hours = graphs.hours.unwrap_or_default();
        let hourly_reviews = if days == 0 {
            hours.all_time
        } else if days <= 30 {
            hours.one_month
        } else if days <= 90 {
            hours.three_months
        } else {
            hours.one_year
        }.into_iter().enumerate().map(|(hour, value)| (hour as u32, value.total, value.correct)).collect();
        let fsrs_enabled = graphs.fsrs;
        let mut interval_distribution = if fsrs_enabled { graphs.stability } else { graphs.intervals }
            .unwrap_or_default().intervals.into_iter().collect::<Vec<_>>();
        interval_distribution.sort_by_key(|(days, _)| *days);
        let future_due = graphs.future_due.map(|due| {
            let mut entries: Vec<_> = due.future_due.into_iter().collect();
            entries.sort_by_key(|(day, _)| *day);
            entries
        }).unwrap_or_default();
        Ok(StatsOverview {
            new_cards: counts.new_cards,
            learning: counts.learn,
            relearning: counts.relearn,
            young: counts.young,
            mature: counts.mature,
            suspended: counts.suspended,
            buried: counts.buried,
            today_answers: today.answer_count,
            today_correct: today.correct_count,
            today_seconds: today.answer_millis as f32 / 1000.0,
            review_counts,
            review_times_millis,
            answer_buttons,
            true_retention,
            hourly_reviews,
            interval_distribution,
            fsrs_enabled,
            future_due,
        })
    }

    pub fn card_stats(&self, card_id: i64) -> Result<anki_proto::stats::CardStatsResponse, String> {
        let bytes = self.run(43, 0, &anki_proto::cards::CardId { cid: card_id })?;
        anki_proto::stats::CardStatsResponse::decode(bytes.as_slice()).map_err(|error| error.to_string())
    }

    pub fn abort_sync(&self) -> Result<(), String> {
        self.run(1, 7, &anki_proto::generic::Empty {})?;
        self.run(1, 1, &anki_proto::generic::Empty {})?;
        Ok(())
    }

    pub fn check_database(&self) -> Result<String, String> {
        let bytes = self.run(api::SVC_COLLECTION, 6, &anki_proto::generic::Empty {})?;
        let report = anki_proto::collection::CheckDatabaseResponse::decode(bytes.as_slice()).map_err(|e| e.to_string())?;
        if report.problems.is_empty() { Ok("数据库检查完成：未发现问题。".into()) }
        else { Ok(report.problems.join("\n")) }
    }

    pub fn find_empty_cards(&self) -> Result<String, String> {
        let report = self.scan_empty_cards()?;
        if !report.report.is_empty() { Ok(report.report) }
        else { Ok(format!("空卡片扫描完成：发现 {} 条含空卡片的笔记。", report.notes.len())) }
    }

    pub fn scan_empty_cards(&self) -> Result<anki_proto::card_rendering::EmptyCardsReport, String> {
        let bytes = self.run(api::SVC_CARD_RENDERING, 2, &anki_proto::generic::Empty {})?;
        let report = anki_proto::card_rendering::EmptyCardsReport::decode(bytes.as_slice()).map_err(|e| e.to_string())?;
        Ok(report)
    }

    pub fn remove_empty_cards(&self, card_ids: Vec<i64>, keep_notes: bool) -> Result<u32, String> {
        if card_ids.is_empty() { return Err("没有待删除的空卡片。请先重新扫描。".into()); }
        let requested = card_ids.into_iter().collect::<std::collections::HashSet<_>>();
        let scan = self.scan_empty_cards()?;
        let mut still_empty = Vec::new();
        for note in scan.notes {
            let note_cards = note.card_ids.into_iter().filter(|card_id| requested.contains(card_id)).collect::<Vec<_>>();
            let preserve_one = keep_notes && note.will_delete_note;
            still_empty.extend(note_cards.into_iter().skip(if preserve_one { 1 } else { 0 }));
        }
        if still_empty.is_empty() { return Err("重新扫描后已没有符合条件的空卡；没有删除任何卡片。".into()); }
        self.run(api::SVC_CARDS, 2, &anki_proto::cards::RemoveCardsRequest { card_ids: still_empty.clone() })?;
        Ok(still_empty.len() as u32)
    }

    pub fn deck_overview(&self) -> Result<Vec<DeckOverview>, String> {
        let bytes = self.run(
            api::SVC_DECKS,
            4,
            &anki_proto::decks::DeckTreeRequest { now: now_millis() / 1000 },
        )?;
        let tree = anki_proto::decks::DeckTreeNode::decode(bytes.as_slice())
            .map_err(|error| error.to_string())?;
        fn flatten(node: &anki_proto::decks::DeckTreeNode, out: &mut Vec<DeckOverview>) {
            for child in &node.children {
                out.push(DeckOverview {
                    id: child.deck_id,
                    name: child.name.clone(),
                    level: child.level,
                    new_count: child.new_count,
                    learning_count: child.learn_count,
                    review_count: child.review_count,
                    filtered: child.filtered,
                    collapsed: child.collapsed,
                });
                flatten(child, out);
            }
        }
        let mut decks = Vec::new();
        flatten(&tree, &mut decks);
        Ok(decks)
    }

    pub fn deck_configs_for_update(&self, deck_id: i64) -> Result<anki_proto::deck_config::DeckConfigsForUpdate, String> {
        let bytes = self.run(api::SVC_DECK_CONFIG, api::DECK_CONFIG_GET_FOR_UPDATE, &anki_proto::decks::DeckId { did: deck_id })?;
        anki_proto::deck_config::DeckConfigsForUpdate::decode(bytes.as_slice()).map_err(|e| e.to_string())
    }

    pub fn update_deck_config(&self, deck_id: i64, config: anki_proto::deck_config::DeckConfig, fsrs_enabled: bool, new_cards_ignore_review_limit: bool, apply_all_parent_limits: bool) -> Result<anki_proto::deck_config::DeckConfigsForUpdate, String> {
        let mut options = self.deck_configs_for_update(deck_id)?;
        options.fsrs = fsrs_enabled;
        options.new_cards_ignore_review_limit = new_cards_ignore_review_limit;
        options.apply_all_parent_limits = apply_all_parent_limits;
        self.update_deck_config_with_options(deck_id, config, options)
    }

    pub fn update_deck_config_with_options(&self, deck_id: i64, config: anki_proto::deck_config::DeckConfig, options: anki_proto::deck_config::DeckConfigsForUpdate) -> Result<anki_proto::deck_config::DeckConfigsForUpdate, String> {
        self.update_deck_config_with_options_reschedule(deck_id, config, options, false)
    }

    pub fn update_deck_config_with_options_reschedule(&self, deck_id: i64, config: anki_proto::deck_config::DeckConfig, options: anki_proto::deck_config::DeckConfigsForUpdate, fsrs_reschedule: bool) -> Result<anki_proto::deck_config::DeckConfigsForUpdate, String> {
        let current = options.current_deck.as_ref().ok_or_else(|| "Anki 未返回当前牌组配置".to_string())?;
        self.run(api::SVC_DECK_CONFIG, api::DECK_CONFIG_UPDATE, &anki_proto::deck_config::UpdateDeckConfigsRequest {
            target_deck_id: deck_id,
            configs: vec![config],
            removed_config_ids: Vec::new(),
            mode: anki_proto::deck_config::UpdateDeckConfigsMode::Normal as i32,
            card_state_customizer: options.card_state_customizer.clone(),
            limits: current.limits.clone(),
            new_cards_ignore_review_limit: options.new_cards_ignore_review_limit,
            fsrs: options.fsrs,
            apply_all_parent_limits: options.apply_all_parent_limits,
            fsrs_reschedule,
            fsrs_health_check: options.fsrs_health_check,
        })?;
        self.deck_configs_for_update(deck_id)
    }

    pub fn restore_deck_config_defaults(&self, deck_id: i64) -> Result<anki_proto::deck_config::DeckConfigsForUpdate, String> {
        let options = self.deck_configs_for_update(deck_id)?;
        let current = options.current_deck.as_ref().ok_or_else(|| "Anki 未返回当前牌组配置".to_string())?;
        let config_id = current.config_id;
        let config_name = options.all_config.iter().filter_map(|entry| entry.config.as_ref())
            .find(|config| config.id == config_id).map(|config| config.name.clone())
            .ok_or_else(|| "找不到当前调度预设".to_string())?;
        let old_insert_order = options.all_config.iter().filter_map(|entry| entry.config.as_ref())
            .find(|config| config.id == config_id).and_then(|config| config.config.as_ref())
            .map(|config| config.new_card_insert_order).unwrap_or_default();

        let bytes = self.run(api::SVC_DECK_CONFIG, 4, &anki_proto::generic::Empty {})?;
        let response = anki_proto::generic::Json::decode(bytes.as_slice()).map_err(|error| error.to_string())?;
        let mut defaults: serde_json::Value = serde_json::from_slice(&response.json).map_err(|error| error.to_string())?;
        let object = defaults.as_object_mut().ok_or_else(|| "Anki 返回的默认调度预设格式无效".to_string())?;
        object.insert("id".into(), serde_json::Value::from(config_id));
        object.insert("name".into(), serde_json::Value::String(config_name));
        let request = anki_proto::generic::Json { json: serde_json::to_vec(&defaults).map_err(|error| error.to_string())? };
        self.run(api::SVC_DECK_CONFIG, 0, &request)?;

        // Match Anki's restore-to-default flow: cards using a formerly random
        // new-card order are randomized again; otherwise they are restored to
        // position order, across every deck using this shared preset.
        let randomize = old_insert_order == 0;
        if randomize {
            for candidate_id in self.deck_overview()?.into_iter().filter(|deck| !deck.filtered).map(|deck| deck.id) {
                let candidate = self.deck_configs_for_update(candidate_id)?;
                if candidate.current_deck.as_ref().is_some_and(|deck| deck.config_id == config_id) {
                    self.run(api::SVC_SCHEDULER, 22, &anki_proto::scheduler::SortDeckRequest {
                        deck_id: candidate_id,
                        randomize: true,
                    })?;
                }
            }
        }
        self.deck_configs_for_update(deck_id)
    }

    pub fn duplicate_deck_config(&self, deck_id: i64, name: &str) -> Result<anki_proto::deck_config::DeckConfigsForUpdate, String> {
        let name = name.trim();
        if name.is_empty() { return Err("请输入新预设名称".into()); }
        let options = self.deck_configs_for_update(deck_id)?;
        let config_id = options.current_deck.as_ref().ok_or_else(|| "Anki 未返回当前牌组配置".to_string())?.config_id;
        let mut config = options.all_config.iter().filter_map(|entry| entry.config.as_ref())
            .find(|config| config.id == config_id).cloned().ok_or_else(|| "找不到当前调度预设".to_string())?;
        config.id = 0;
        config.name = name.to_string();
        self.update_deck_config(deck_id, config, options.fsrs, options.new_cards_ignore_review_limit, options.apply_all_parent_limits)
    }

    pub fn remove_current_deck_config(&self, deck_id: i64) -> Result<anki_proto::deck_config::DeckConfigsForUpdate, String> {
        let options = self.deck_configs_for_update(deck_id)?;
        let current = options.current_deck.as_ref().ok_or_else(|| "Anki 未返回当前牌组配置".to_string())?;
        if current.config_id == 1 { return Err("不能删除默认预设".into()); }
        let default_config = options.all_config.iter().filter_map(|entry| entry.config.as_ref())
            .find(|config| config.id == 1).cloned().or_else(|| options.defaults.clone())
            .ok_or_else(|| "找不到默认调度预设".to_string())?;
        let request = anki_proto::deck_config::UpdateDeckConfigsRequest {
            target_deck_id: deck_id,
            configs: vec![default_config],
            removed_config_ids: vec![current.config_id],
            mode: anki_proto::deck_config::UpdateDeckConfigsMode::Normal as i32,
            card_state_customizer: options.card_state_customizer.clone(),
            limits: current.limits.clone(),
            new_cards_ignore_review_limit: options.new_cards_ignore_review_limit,
            fsrs: options.fsrs,
            apply_all_parent_limits: options.apply_all_parent_limits,
            fsrs_reschedule: false,
            fsrs_health_check: options.fsrs_health_check,
        };
        self.run(api::SVC_DECK_CONFIG, api::DECK_CONFIG_UPDATE, &request)?;
        self.deck_configs_for_update(deck_id)
    }

    /// Run Anki's native FSRS optimizer and save the resulting v6 parameters
    /// into the selected deck's existing scheduling preset.
    pub fn optimize_fsrs_params(&self, deck_id: i64) -> Result<(anki_proto::deck_config::DeckConfigsForUpdate, u32, Option<bool>), String> {
        let options = self.deck_configs_for_update(deck_id)?;
        let config_id = options.current_deck.as_ref().ok_or_else(|| "Anki 未返回当前牌组配置".to_string())?.config_id;
        let mut config = options.all_config.iter().filter_map(|entry| entry.config.as_ref())
            .find(|config| config.id == config_id).cloned().ok_or_else(|| "找不到当前牌组的调度预设".to_string())?;
        let values = config.config.as_mut().ok_or_else(|| "调度预设缺少设置".to_string())?;
        let current_params = if !values.fsrs_params_6.is_empty() { values.fsrs_params_6.clone() }
            else if !values.fsrs_params_5.is_empty() { values.fsrs_params_5.clone() }
            else { values.fsrs_params_4.clone() };
        let search = if values.param_search.trim().is_empty() {
            let escaped = config.name.replace('\\', "\\\\").replace('"', "\\\"");
            format!("preset:\"{escaped}\" -is:suspended")
        } else {
            values.param_search.clone()
        };
        let request = anki_proto::scheduler::ComputeFsrsParamsRequest {
            search,
            current_params,
            ignore_revlogs_before_ms: date_to_unix_millis(&values.ignore_revlogs_before_date)?,
            num_of_relearning_steps: values.relearn_steps.len() as u32,
            health_check: options.fsrs_health_check,
        };
        let bytes = self.run(api::SVC_SCHEDULER, 30, &request)?;
        let result = anki_proto::scheduler::ComputeFsrsParamsResponse::decode(bytes.as_slice()).map_err(|error| error.to_string())?;
        if result.params.is_empty() { return Err("FSRS 优化没有返回参数；请确认集合中有足够的复习记录。".into()); }
        let items = result.fsrs_items;
        let health = result.health_check_passed;
        values.fsrs_params_6 = result.params;
        let updated = self.update_deck_config(deck_id, config, options.fsrs, options.new_cards_ignore_review_limit, options.apply_all_parent_limits)?;
        Ok((updated, items, health))
    }

    pub fn fsrs_ignored_before_count(
        &self,
        deck_id: i64,
        ignore_before_date: &str,
        search_override: &str,
    ) -> Result<anki_proto::deck_config::GetIgnoredBeforeCountResponse, String> {
        let options = self.deck_configs_for_update(deck_id)?;
        let config_id = options.current_deck.as_ref()
            .ok_or_else(|| "Anki 未返回当前牌组配置".to_string())?.config_id;
        let config = options.all_config.iter().filter_map(|entry| entry.config.as_ref())
            .find(|config| config.id == config_id)
            .ok_or_else(|| "找不到当前牌组的调度预设".to_string())?;
        let search = if search_override.trim().is_empty() {
            let escaped = config.name.replace('\\', "\\\\").replace('"', "\\\"");
            format!("preset:\"{escaped}\" -is:suspended")
        } else {
            search_override.to_string()
        };
        let request = anki_proto::deck_config::GetIgnoredBeforeCountRequest {
            ignore_revlogs_before_date: ignore_before_date.to_string(),
            search,
        };
        let bytes = self.run(api::SVC_DECK_CONFIG, 8, &request)?;
        anki_proto::deck_config::GetIgnoredBeforeCountResponse::decode(bytes.as_slice())
            .map_err(|error| format!("解析 FSRS 复习记录计数失败：{error}"))
    }

    pub fn simulate_fsrs_review(
        &self,
        request: anki_proto::scheduler::SimulateFsrsReviewRequest,
    ) -> Result<anki_proto::scheduler::SimulateFsrsReviewResponse, String> {
        let bytes = self.run(api::SVC_SCHEDULER, SCHED_SIMULATE_FSRS_REVIEW, &request)?;
        anki_proto::scheduler::SimulateFsrsReviewResponse::decode(bytes.as_slice())
            .map_err(|error| format!("解析 FSRS 模拟结果失败：{error}"))
    }

    pub fn simulate_fsrs_workload(
        &self,
        request: anki_proto::scheduler::SimulateFsrsReviewRequest,
    ) -> Result<anki_proto::scheduler::SimulateFsrsWorkloadResponse, String> {
        let bytes = self.run(api::SVC_SCHEDULER, SCHED_SIMULATE_FSRS_WORKLOAD, &request)?;
        anki_proto::scheduler::SimulateFsrsWorkloadResponse::decode(bytes.as_slice())
            .map_err(|error| format!("解析 FSRS 工作量模拟结果失败：{error}"))
    }

    pub fn set_deck_collapsed(&self, deck_id: i64, collapsed: bool) -> Result<(), String> {
        self.run(
            api::SVC_DECKS,
            11,
            &anki_proto::decks::SetDeckCollapsedRequest {
                deck_id,
                collapsed,
                scope: anki_proto::decks::set_deck_collapsed_request::Scope::Reviewer as i32,
            },
        )?;
        Ok(())
    }

    pub fn set_current_deck(&self, deck_id: i64) -> Result<(), String> {
        let request = anki_proto::decks::DeckId { did: deck_id };
        self.run(api::SVC_DECKS, api::DECKS_SET_CURRENT, &request)?;
        Ok(())
    }

    pub fn queued_cards(&self, limit: u32) -> Result<QueuedCards, String> {
        let reply = self.run(
            api::SVC_SCHEDULER,
            api::SCHED_GET_QUEUED_CARDS,
            &GetQueuedCardsRequest {
                fetch_limit: limit,
                intraday_learning_only: false,
            },
        )?;
        QueuedCards::decode(reply.as_slice()).map_err(|e| e.to_string())
    }

    pub fn render_card(&self, card_id: i64) -> Result<Rendered, String> {
        let reply = self.run(
            api::SVC_CARD_RENDERING,
            api::CARD_RENDERING_RENDER_EXISTING,
            &RenderExistingCardRequest {
                card_id,
                browser: false,
                partial_render: false,
            },
        )?;
        let response = anki_proto::card_rendering::RenderCardResponse::decode(reply.as_slice())
            .map_err(|e| e.to_string())?;
        Ok(Rendered {
            question: join_nodes(&response.question_nodes),
            answer: join_nodes(&response.answer_nodes),
            css: response.css,
        })
    }

    /// Resolve Anki's `{{type:Field}}` / `{{type:cloze:Field}}` marker using
    /// the current card's note and delegate cloze extraction to rslib.
    pub fn type_answer(&self, card: &QueuedCard, target: &str) -> Result<TypeAnswer, String> {
        let card = card.card.as_ref().ok_or_else(|| "排队卡片缺少 card".to_string())?;
        let note_bytes = self.run(
            25,
            6,
            &anki_proto::notes::NoteId { nid: card.note_id },
        )?;
        let note = anki_proto::notes::Note::decode(note_bytes.as_slice())
            .map_err(|error| error.to_string())?;
        let nt_bytes = self.run(
            23,
            6,
            &anki_proto::notetypes::NotetypeId { ntid: note.notetype_id },
        )?;
        let notetype = anki_proto::notetypes::Notetype::decode(nt_bytes.as_slice())
            .map_err(|error| error.to_string())?;

        let (cloze, non_combining, field_name) = if let Some(name) = target.strip_prefix("cloze:") {
            (true, false, name)
        } else if let Some(name) = target.strip_prefix("nc:") {
            (false, true, name)
        } else {
            (false, false, target)
        };
        let field_index = notetype
            .fields
            .iter()
            .position(|field| field.name == field_name)
            .ok_or_else(|| format!("type-answer 字段不存在：{field_name}"))?;
        let mut expected = note
            .fields
            .get(field_index)
            .cloned()
            .ok_or_else(|| format!("笔记字段缺失：{field_name}"))?;

        if cloze {
            let bytes = self.run(
                27,
                16,
                &ExtractClozeForTypingRequest {
                    text: expected,
                    ordinal: card.template_idx + 1,
                },
            )?;
            expected = anki_proto::generic::String::decode(bytes.as_slice())
                .map_err(|error| error.to_string())?
                .val;
        }

        Ok(TypeAnswer {
            target: target.to_string(),
            expected,
            combining: !non_combining,
        })
    }

    pub fn compare_typed_answer(
        &self,
        expected: &str,
        provided: &str,
        combining: bool,
    ) -> Result<String, String> {
        let bytes = self.run(
            27,
            15,
            &CompareAnswerRequest {
                expected: expected.to_string(),
                provided: provided.to_string(),
                combining,
            },
        )?;
        Ok(anki_proto::generic::String::decode(bytes.as_slice())
            .map_err(|error| error.to_string())?
            .val)
    }

    /// `rating` is CardAnswer.Rating: 0 again, 1 hard, 2 good, 3 easy.
    pub fn answer_card(
        &self,
        card: &QueuedCard,
        rating: i32,
        millis_taken: u32,
    ) -> Result<(), String> {
        let card_id = card.card.as_ref().map(|c| c.id).unwrap_or_default();
        let states = card
            .states
            .as_ref()
            .ok_or_else(|| "queued card has no scheduling states".to_string())?;
        let new_state = match rating {
            0 => states.again.clone(),
            1 => states.hard.clone(),
            2 => states.good.clone(),
            _ => states.easy.clone(),
        };
        let answer = CardAnswer {
            card_id,
            current_state: states.current.clone(),
            new_state,
            rating,
            answered_at_millis: now_millis(),
            milliseconds_taken: millis_taken,
        };
        self.run(api::SVC_SCHEDULER, api::SCHED_ANSWER_CARD, &answer)?;
        Ok(())
    }

    pub fn bury_or_suspend(&self, card: &QueuedCard, suspend: bool, note_scope: bool) -> Result<(), String> {
        let card = card.card.as_ref().ok_or_else(|| "排队卡片缺少 card".to_string())?;
        let mode = if suspend {
            DispositionMode::Suspend
        } else {
            DispositionMode::BuryUser
        };
        let request = BuryOrSuspendCardsRequest {
            card_ids: if note_scope { Vec::new() } else { vec![card.id] },
            note_ids: if note_scope { vec![card.note_id] } else { Vec::new() },
            mode: mode as i32,
        };
        self.run(api::SVC_SCHEDULER, api::SCHED_BURY_OR_SUSPEND, &request)?;
        Ok(())
    }

    pub fn set_card_flag(&self, card: &QueuedCard, flag: u32) -> Result<(), String> {
        let card = card.card.as_ref().ok_or_else(|| "排队卡片缺少 card".to_string())?;
        let request = anki_proto::cards::SetFlagRequest {
            card_ids: vec![card.id],
            flag,
        };
        self.run(api::SVC_CARDS, api::CARDS_SET_FLAG, &request)?;
        Ok(())
    }

    pub fn undo_status(&self) -> Result<anki_proto::collection::UndoStatus, String> {
        let bytes = self.run(api::SVC_COLLECTION, api::COL_GET_UNDO_STATUS, &anki_proto::generic::Empty {})?;
        anki_proto::collection::UndoStatus::decode(bytes.as_slice()).map_err(|error| error.to_string())
    }

    pub fn undo(&self) -> Result<(), String> {
        self.run(api::SVC_COLLECTION, api::COL_UNDO, &anki_proto::generic::Empty {})?;
        Ok(())
    }

    pub fn redo(&self) -> Result<(), String> {
        self.run(api::SVC_COLLECTION, 9, &anki_proto::generic::Empty {})?;
        Ok(())
    }

    // ---- AnkiWeb add-on wave (B23-B29): execution primitives ----------------

    /// B23 · Native TTS voices, `(id, name)`, optionally validated for availability.
    pub fn all_tts_voices(&self, validate: bool) -> Result<Vec<(String, String)>, String> {
        let bytes = self.run(
            api::SVC_CARD_RENDERING,
            api::CARD_RENDERING_ALL_TTS_VOICES,
            &anki_proto::card_rendering::AllTtsVoicesRequest { validate },
        )?;
        let response = anki_proto::card_rendering::AllTtsVoicesResponse::decode(bytes.as_slice())
            .map_err(|error| error.to_string())?;
        Ok(response.voices.into_iter().map(|voice| (voice.id, voice.name)).collect())
    }

    /// B23 · Synthesize `text` with the native voice into a temp file and return
    /// the bytes. The caller stores them through `add_media_file` and inserts the
    /// `[sound:...]` reference — the same two hop path the Qt toolbox uses.
    pub fn synthesize_tts(&self, voice_id: &str, speed: f32, text: &str) -> Result<Vec<u8>, String> {
        let path = std::env::temp_dir().join(format!("anki-gpui-tts-{}.mp3", now_millis()));
        let path_str = path.to_string_lossy().into_owned();
        self.run(
            api::SVC_CARD_RENDERING,
            api::CARD_RENDERING_WRITE_TTS_STREAM,
            &anki_proto::card_rendering::WriteTtsStreamRequest {
                path: path_str.clone(),
                voice_id: voice_id.to_string(),
                speed,
                text: text.to_string(),
            },
        )?;
        let data = std::fs::read(&path).map_err(|error| format!("读取语音文件失败：{error}"))?;
        let _ = std::fs::remove_file(&path);
        Ok(data)
    }

    /// B24/B29 · Global FSRS load balancer. Easy-day weights only take effect
    /// when this is on, matching Anki's native behaviour.
    pub fn set_load_balancer_enabled(&self, enabled: bool) -> Result<(), String> {
        self.run(
            api::SVC_COLLECTION,
            api::COL_SET_LOAD_BALANCER_ENABLED,
            &anki_proto::generic::Bool { val: enabled },
        )?;
        Ok(())
    }

    /// B24 · Review-card due values from a native search, as `(card_id, due)`
    /// pairs. Only review (queue 2) and day-learning (queue 3) cards participate:
    /// new-card ordering is not a due date and must never be rewritten.
    pub fn review_cards_due(&self, query: &str) -> Result<Vec<(i64, i32)>, String> {
        let ids = self.search_card_ids(query)?;
        let mut result = Vec::new();
        for id in ids {
            if let Ok(card) = self.get_card(id) {
                if card.queue == 2 || card.queue == 3 {
                    result.push((id, card.due));
                }
            }
        }
        Ok(result)
    }

    /// B24 · Apply absolute due buckets to card groups in one undoable call each.
    /// Returns the number of cards actually rescheduled.
    pub fn set_due_buckets(&self, buckets: &[(i32, Vec<i64>)]) -> Result<usize, String> {
        let mut written = 0usize;
        for (due, card_ids) in buckets {
            if card_ids.is_empty() { continue; }
            self.set_cards_due(card_ids.clone(), &due.to_string())?;
            written += card_ids.len();
        }
        Ok(written)
    }

    /// Read the current deck config plus the flags needed to write it back.
    pub fn editable_deck_config(
        &self,
        deck_id: i64,
    ) -> Result<(anki_proto::deck_config::DeckConfigsForUpdate, anki_proto::deck_config::DeckConfig), String> {
        let options = self.deck_configs_for_update(deck_id)?;
        let config_id = options.current_deck.as_ref().map(|deck| deck.config_id).unwrap_or_default();
        let config = options
            .all_config
            .iter()
            .filter_map(|entry| entry.config.as_ref())
            .find(|config| config.id == config_id)
            .cloned()
            .ok_or_else(|| "牌组没有可用配置".to_string())?;
        Ok((options, config))
    }

    /// B24/B26 · Write an edited deck config back via Anki's native service,
    /// preserving the preset's FSRS/limit flags.
    pub fn save_deck_config(
        &self,
        deck_id: i64,
        config: anki_proto::deck_config::DeckConfig,
        options: anki_proto::deck_config::DeckConfigsForUpdate,
    ) -> Result<anki_proto::deck_config::DeckConfigsForUpdate, String> {
        let fsrs = options.fsrs;
        let ignore_limit = options.new_cards_ignore_review_limit;
        let parent_limits = options.apply_all_parent_limits;
        self.update_deck_config(deck_id, config, fsrs, ignore_limit, parent_limits)
    }

    /// B24 · Postpone (`postpone=true`) or advance a native-search card set by
    /// `offset_days` absolute days, grouping by resulting due so each bucket is
    /// one undoable native call. Returns `(written, skipped)`.
    pub fn addon_fsrs_shift(&self, query: &str, offset_days: i32, postpone: bool) -> Result<(usize, usize), String> {
        let cards = self.review_cards_due(query)?;
        if cards.is_empty() {
            return Err("没有匹配的到期/复习卡（新卡与学习卡不参与改期）".into());
        }
        let delta = if postpone { offset_days } else { -offset_days };
        let mut buckets: std::collections::BTreeMap<i32, Vec<i64>> = std::collections::BTreeMap::new();
        for (id, due) in cards {
            buckets.entry((due + delta).max(1)).or_default().push(id);
        }
        let groups: Vec<(i32, Vec<i64>)> = buckets.into_iter().collect();
        let written = self.set_due_buckets(&groups)?;
        Ok((written, 0))
    }

    /// B24 · Spread a native-search card set evenly over the coming `days`.
    pub fn addon_load_balance(&self, query: &str, days: i32) -> Result<usize, String> {
        let cards = self.review_cards_due(query)?;
        let due_ids: Vec<i64> = cards.iter().map(|(id, _)| *id).collect();
        let plan = crate::addons::load_balance_plan(due_ids.len() as i32, days);
        if plan.is_empty() {
            return Err("没有可分配的到期卡片".into());
        }
        let mut buckets = Vec::new();
        let mut cursor = 0usize;
        for (index, count) in plan.iter().enumerate() {
            let slice = due_ids[cursor..cursor + *count as usize].to_vec();
            cursor += *count as usize;
            buckets.push((index as i32 + 1, slice)); // bucket 0 would be today; start tomorrow
        }
        self.set_due_buckets(&buckets)
    }

    /// B24 · Write easy-day weights into the deck's preset and enable the global
    /// load balancer (weights only take effect when it is on).
    pub fn addon_easy_days(&self, deck_id: i64, weekdays_off: i32, reduction: f32) -> Result<(), String> {
        let (options, mut config) = self.editable_deck_config(deck_id)?;
        let weights = crate::addons::easy_day_percentages(weekdays_off, reduction);
        if let Some(inner) = config.config.as_mut() {
            inner.easy_days_percentages = weights;
        }
        let _ = self.save_deck_config(deck_id, config, options)?;
        self.set_load_balancer_enabled(true)
    }

    /// B26 · Apply an exam plan by writing the computed daily-new limit into the
    /// deck's preset through Anki's native update service.
    pub fn addon_exam_plan(&self, deck_id: i64, pending_new: i32, days: i32, weekly_days: i32) -> Result<crate::addons::ExamPlan, String> {
        let plan = crate::addons::exam_plan(pending_new, days, weekly_days);
        if !plan.viable {
            return Ok(plan);
        }
        let (options, mut config) = self.editable_deck_config(deck_id)?;
        if let Some(inner) = config.config.as_mut() {
            inner.new_per_day = plan.daily_new.max(0) as u32;
        }
        let _ = self.save_deck_config(deck_id, config, options)?;
        Ok(plan)
    }

    /// B23 · Synthesize each matching note's target field into a media file and
    /// append the `[sound:...]` reference. Returns the number of notes updated;
    /// `on_progress` reports (done, total) so the shell can show a busy state.
    pub fn addon_tts_batch(
        &self,
        query: &str,
        voice_id: &str,
        field_index: usize,
        mut on_progress: impl FnMut(usize, usize),
    ) -> Result<usize, String> {
        if voice_id.is_empty() {
            return Err("请先选择一个语音".into());
        }
        let note_ids = self.note_ids_for_cards(&self.search_card_ids(query)?)?;
        let total = note_ids.len();
        let mut written = 0usize;
        for (index, note_id) in note_ids.iter().enumerate() {
            let mut note = self.get_note(*note_id)?;
            if field_index >= note.fields.len() {
                continue;
            }
            let plain = crate::addons::tts_plain_text(&note.fields[field_index]);
            if plain.is_empty() {
                continue;
            }
            let media_name = crate::addons::tts_media_name(&plain, *note_id, 40);
            let sound_tag = crate::addons::tts_sound_tag(&media_name);
            if note.fields[field_index].contains(&sound_tag) {
                on_progress(index + 1, total); // already synthesized on a previous run
                continue;
            }
            let audio = self.synthesize_tts(voice_id, 1.0, &plain)?;
            let stored = self.add_media_file(&media_name, audio)?;
            note.fields[field_index].push_str(&crate::addons::tts_sound_tag(&stored));
            self.run(
                api::SVC_NOTES,
                NOTES_UPDATE_METHOD,
                &anki_proto::notes::UpdateNotesRequest { notes: vec![note], skip_undo_entry: false },
            )?;
            written += 1;
            on_progress(index + 1, total);
        }
        Ok(written)
    }
}

fn wikilink_targets(text: &str) -> Vec<String> {
    let mut targets = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("[[") {
        rest = &rest[start + 2..];
        let Some(end) = rest.find("]]") else { break };
        let raw = rest[..end].split('|').next().unwrap_or("").trim();
        if !raw.is_empty() && !targets.iter().any(|item: &String| item.eq_ignore_ascii_case(raw)) {
            targets.push(raw.to_string());
        }
        rest = &rest[end + 2..];
    }
    targets
}

impl Drop for Backend {
    fn drop(&mut self) {
        let close = CloseCollectionRequest {
            downgrade_to_schema11: false,
        };
        let _ = self.run(api::SVC_COLLECTION, api::COL_CLOSE, &close);
        unsafe { anki_cxx::anki_backend_close(self.handle) };
    }
}

fn join_nodes(nodes: &[RenderedTemplateNode]) -> String {
    nodes
        .iter()
        .map(|node| match node.value.as_ref() {
            Some(NodeValue::Text(text)) => text.clone(),
            Some(NodeValue::Replacement(replacement)) => replacement.current_text.clone(),
            None => String::new(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}
