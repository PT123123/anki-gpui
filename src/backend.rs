//! Safe wrapper over the anki_cxx C ABI, which is the same protobuf service
//! surface AnkiDroid and anki-qt use. rslib itself is untouched.

use std::ffi::CStr;
use std::path::Path;
use std::ptr::null_mut;
use std::time::{SystemTime, UNIX_EPOCH};

use anki_cxx::api;
use anki_proto::backend::BackendInit;
use anki_proto::card_rendering::rendered_template_node::Value as NodeValue;
use anki_proto::card_rendering::{RenderExistingCardRequest, RenderedTemplateNode};
use anki_proto::collection::{CloseCollectionRequest, OpenCollectionRequest};
use anki_proto::decks::{DeckNames, GetDeckNamesRequest};
use anki_proto::scheduler::queued_cards::QueuedCard;
use anki_proto::scheduler::{CardAnswer, GetQueuedCardsRequest, QueuedCards};
use prost::Message;

pub struct Backend {
    handle: u64,
}

/// rslib returns rendered template nodes; the shell wants the same flat HTML
/// string the Python client builds (nodes joined by newlines).
#[derive(Debug, Clone, Default)]
pub struct Rendered {
    pub question: String,
    pub answer: String,
    pub css: String,
}

pub fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

unsafe fn take_error(err: *mut std::ffi::c_char) -> String {
    if err.is_null() {
        return "backend error (no message)".to_string();
    }
    let message = CStr::from_ptr(err).to_string_lossy().into_owned();
    anki_cxx::anki_free_string(err);
    message
}

impl Backend {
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

        let backend = Self { handle };
        let request = OpenCollectionRequest {
            collection_path: dir.join(collection).to_string_lossy().into_owned(),
            media_folder_path: dir.join("media").to_string_lossy().into_owned(),
            media_db_path: dir.join("media.db").to_string_lossy().into_owned(),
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
