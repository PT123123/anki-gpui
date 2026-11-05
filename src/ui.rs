//! GPUI reviewer chrome: the card is drawn from Card IR, never from a WebView.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anki_proto::scheduler::queued_cards::QueuedCard;
use gpui::prelude::*;
use gpui::{
    div, img, px, rgb, svg, AnyElement, Context, FocusHandle, FontWeight, Hsla, ObjectFit, Rgba,
    SharedString, StyledImage, Window, WindowAppearance,
};

use crate::backend::Backend;
use crate::compile::IrCompiler;
use crate::ir::{self, Document, Side, Style};

gpui::actions!(
    anki_gpui,
    [RevealAnswer, RateAgain, RateHard, RateGood, RateEasy]
);

struct Palette {
    bg: u32,
    surface: u32,
    border: u32,
    text: u32,
    muted: u32,
    accent: u32,
    on_accent: u32,
    card: u32,
    tile: u32,
}

impl Palette {
    fn new(dark: bool) -> Self {
        if dark {
            Self {
                bg: 0x16181d,
                surface: 0x24272e,
                border: 0x333841,
                text: 0xe7eaef,
                muted: 0x98a1ad,
                accent: 0x5b8cff,
                on_accent: 0xffffff,
                card: 0x1e2128,
                tile: 0x2c3038,
            }
        } else {
            Self {
                bg: 0xf2f3f5,
                surface: 0xffffff,
                border: 0xe1e4e8,
                text: 0x1f2933,
                muted: 0x6f7a86,
                accent: 0x2f6fed,
                on_accent: 0xffffff,
                card: 0xffffff,
                tile: 0xf4f6f9,
            }
        }
    }
}

pub struct Reviewer {
    backend: Arc<Backend>,
    compiler: Arc<IrCompiler>,
    media_dir: PathBuf,
    deck_names: HashMap<i64, String>,
    deck_id: Option<i64>,
    cards: Vec<QueuedCard>,
    index: usize,
    showing_answer: bool,
    question_started: Option<Instant>,
    revealed_at: Option<Instant>,
    ir: Option<Arc<Document>>,
    loading: bool,
    error: Option<String>,
    counts: (u32, u32, u32),
    loaded_fonts: HashSet<String>,
    focus: FocusHandle,
    focus_requested: bool,
    dark: bool,
}

impl Reviewer {
    pub fn new(
        backend: Arc<Backend>,
        compiler: Arc<IrCompiler>,
        media_dir: PathBuf,
        deck_id: Option<i64>,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        let mut this = Self {
            backend,
            compiler,
            media_dir,
            deck_names: HashMap::new(),
            deck_id,
            cards: Vec::new(),
            index: 0,
            showing_answer: false,
            question_started: None,
            revealed_at: None,
            ir: None,
            loading: true,
            error: None,
            counts: (0, 0, 0),
            loaded_fonts: HashSet::new(),
            focus,
            focus_requested: false,
            dark: false,
        };
        this.reload(cx);
        this.start_ticker(cx);
        this
    }

    fn start_ticker(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let alive = this.update(cx, |this, cx| {
                if this.question_started.is_some() && !this.showing_answer {
                    cx.notify();
                }
            });
            if alive.is_err() {
                break;
            }
        })
        .detach();
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        if let Some(deck_id) = self.deck_id {
            if let Err(error) = self.backend.set_current_deck(deck_id) {
                self.error = Some(error);
                return;
            }
        }
        self.loading = true;
        self.error = None;
        let backend = self.backend.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let decks = backend.deck_names()?;
                    let queued = backend.queued_cards(64)?;
                    Ok::<_, String>((decks, queued))
                })
                .await;
            this.update(cx, |this, cx| {
                match result {
                    Ok((decks, queued)) => {
                        this.deck_names = decks.into_iter().collect();
                        this.counts = (
                            queued.new_count,
                            queued.learning_count,
                            queued.review_count,
                        );
                        this.cards = queued.cards;
                        this.index = 0;
                        this.loading = false;
                        this.load_current(cx);
                    }
                    Err(error) => {
                        this.loading = false;
                        this.error = Some(error);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn load_current(&mut self, cx: &mut Context<Self>) {
        let Some(card) = self.cards.get(self.index) else {
            self.ir = None;
            self.loading = false;
            return;
        };
        let Some(card_id) = card.card.as_ref().map(|c| c.id) else {
            self.error = Some("排队卡片缺少 card id".into());
            return;
        };
        self.loading = true;
        self.error = None;
        self.ir = None;
        self.showing_answer = false;
        self.question_started = None;
        self.revealed_at = None;

        let backend = self.backend.clone();
        let compiler = self.compiler.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let rendered = backend.render_card(card_id)?;
                    let path = compiler.ensure(card_id, &rendered, "card")?;
                    Document::from_path(&path)
                })
                .await;
            this.update(cx, |this, cx| {
                this.loading = false;
                match result {
                    Ok(document) => {
                        this.load_fonts(&document, cx);
                        this.ir = Some(Arc::new(document));
                        this.question_started = Some(Instant::now());
                    }
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn load_fonts(&mut self, document: &Document, cx: &mut Context<Self>) {
        let mut fonts: Vec<std::borrow::Cow<'static, [u8]>> = Vec::new();
        let mut seen = Vec::new();
        for asset in &document.assets {
            if asset.kind != "font" || self.loaded_fonts.contains(&asset.name) {
                continue;
            }
            let path = self.media_dir.join(&asset.name);
            if let Ok(bytes) = std::fs::read(&path) {
                fonts.push(std::borrow::Cow::Owned(bytes));
                seen.push(asset.name.clone());
            }
        }
        if !fonts.is_empty() {
            let _ = cx.text_system().add_fonts(fonts);
            self.loaded_fonts.extend(seen);
        }
    }

    fn reveal(&mut self, cx: &mut Context<Self>) {
        if self.ir.is_some() && !self.showing_answer && !self.loading {
            self.showing_answer = true;
            self.revealed_at = Some(Instant::now());
            cx.notify();
        }
    }

    fn rate(&mut self, rating: i32, cx: &mut Context<Self>) {
        if !self.showing_answer || self.loading {
            return;
        }
        let Some(card) = self.cards.get(self.index).cloned() else {
            return;
        };
        let millis_taken = self
            .question_started
            .map(|t| t.elapsed().as_millis().min(u32::MAX as u128) as u32)
            .unwrap_or(0);
        let backend = self.backend.clone();
        self.loading = true;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { backend.answer_card(&card, rating, millis_taken) })
                .await;
            this.update(cx, |this, cx| {
                if let Err(error) = result {
                    this.loading = false;
                    this.error = Some(error);
                } else {
                    this.index += 1;
                    if this.index >= this.cards.len() {
                        this.reload(cx);
                    } else {
                        this.load_current(cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn deck_title(&self) -> String {
        let id = self
            .cards
            .get(self.index)
            .and_then(|c| c.card.as_ref())
            .map(|c| c.deck_id)
            .or(self.deck_id);
        id.and_then(|id| self.deck_names.get(&id).cloned())
            .or_else(|| self.deck_names.values().next().cloned())
            .unwrap_or_else(|| "复习".into())
    }

    fn top_bar(&self, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        div()
            .h(px(54.))
            .px_5()
            .flex()
            .items_center()
            .child(
                div()
                    .size(px(32.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_md()
                    .text_size(px(20.))
                    .text_color(rgb(palette.muted))
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(palette.tile)))
                    .id("review-back")
                    .on_click(cx.listener(|this, _, _, cx| this.reload(cx)))
                    .child("‹"),
            )
            .child(
                div()
                    .flex_1()
                    .text_center()
                    .text_size(px(14.))
                    .font_weight(FontWeight(600.))
                    .text_color(rgb(palette.text))
                    .child(self.deck_title()),
            )
            .child(div().w(px(32.)).h(px(1.)))
            .into_any_element()
    }

    fn card_area(&self, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let dark = self.dark;
        let mut stage = div()
            .flex_1()
            .w_full()
            .id("card-scroll")
            .overflow_y_scroll()
            .px_6()
            .py_4()
            .flex()
            .justify_center();

        let card = if let Some(error) = &self.error {
            stage = stage.items_center();
            message_panel(error, palette, true, cx)
        } else if self.loading {
            stage = stage.items_center();
            message_panel("正在准备 Card IR…首次会调用无头 Chromium 编译这张卡。", palette, false, cx)
        } else if self.cards.is_empty() {
            stage = stage.items_center();
            message_panel("今天没有待复习的卡片。", palette, false, cx)
        } else if let Some(document) = &self.ir {
            let side = if self.showing_answer {
                Side::Answer
            } else {
                Side::Question
            };
            match document.select(side, dark, 800.0) {
                Some(variant) => {
                    if variant.frame.height < 620.0 {
                        stage = stage.items_center();
                    }
                    let background = variant
                        .frame
                        .root
                        .style
                        .get("background-color")
                        .and_then(|value| parse_color(value))
                        .unwrap_or_else(|| rgb(palette.card).into());
                    let mut nodes: Vec<(i32, AnyElement)> = Vec::new();
                    collect_nodes(
                        &variant.frame.root,
                        &Style::new(),
                        0,
                        &self.media_dir,
                        &mut nodes,
                    );
                    // Rects are already absolute, so z-index is the only
                    // stacking input left; stable sort keeps DOM order ties.
                    nodes.sort_by_key(|(z, _)| *z);
                    div()
                        .w(px(variant.frame.width))
                        .h(px(variant.frame.height))
                        .bg(background)
                        .overflow_hidden()
                        .shadow_lg()
                        .children(nodes.into_iter().map(|(_, element)| element))
                        .into_any_element()
                }
                None => message_panel("Card IR 缺少这个面的变体。", palette, false, cx),
            }
        } else {
            stage = stage.items_center();
            message_panel("正在读取卡片…", palette, false, cx)
        };

        stage.child(card).into_any_element()
    }

    fn dock(&self, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        if self.cards.is_empty() {
            return div().into_any_element();
        }
        let elapsed = self
            .question_started
            .map(|start| start.elapsed().as_secs())
            .unwrap_or(0);
        let timer = if self.showing_answer {
            match (self.question_started, self.revealed_at) {
                (Some(start), Some(end)) => {
                    format!("思考 {} 秒", end.saturating_duration_since(start).as_secs())
                }
                _ => String::new(),
            }
        } else {
            format!("耗时 {elapsed} 秒")
        };

        let meta = div()
            .px_4()
            .pt_3()
            .pb_1()
            .flex()
            .items_center()
            .justify_between()
            .text_size(px(12.))
            .text_color(rgb(palette.muted))
            .child(format!(
                "新 {} · 学习 {} · 复习 {}",
                self.counts.0, self.counts.1, self.counts.2
            ))
            .child(timer);

        let actions = if self.showing_answer {
            let labels = ["重来", "困难", "良好", "容易"];
            let ids = ["rate-again", "rate-hard", "rate-good", "rate-easy"];
            let mut row = div().px_4().pb_3().pt_1().flex().gap_2();
            for (index, label) in labels.iter().enumerate() {
                let rating = index as i32;
                row = row.child(
                    div()
                        .flex_1()
                        .h(px(44.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .rounded_md()
                        .bg(rgb(palette.tile))
                        .border_1()
                        .border_color(rgb(palette.border))
                        .cursor_pointer()
                        .hover(|style| style.bg(rgb(palette.border)))
                        .id(ids[index])
                        .on_click(cx.listener(move |this, _, _, cx| this.rate(rating, cx)))
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(rgb(palette.muted))
                                .child(format!("{}", rating + 1)),
                        )
                        .child(
                            div()
                                .text_size(px(13.))
                                .font_weight(FontWeight(600.))
                                .text_color(rgb(palette.text))
                                .child(*label),
                        ),
                );
            }
            row.into_any_element()
        } else {
            div()
                .px_4()
                .pb_3()
                .pt_1()
                .child(
                    div()
                        .h(px(44.))
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_md()
                        .bg(rgb(palette.accent))
                        .cursor_pointer()
                        .hover(|style| style.opacity(0.92))
                        .text_size(px(14.))
                        .font_weight(FontWeight(600.))
                        .text_color(rgb(palette.on_accent))
                        .id("show-answer")
                        .on_click(cx.listener(|this, _, _, cx| this.reveal(cx)))
                        .child("显示答案  (空格)"),
                )
                .into_any_element()
        };

        div()
            .w_full()
            .flex()
            .justify_center()
            .pb_5()
            .child(
                div()
                    .w(px(720.))
                    .flex()
                    .flex_col()
                    .rounded_lg()
                    .bg(rgb(palette.surface))
                    .border_1()
                    .border_color(rgb(palette.border))
                    .shadow_lg()
                    .child(meta)
                    .child(actions),
            )
            .into_any_element()
    }
}

impl Render for Reviewer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.dark = matches!(
            window.appearance(),
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        );
        if !self.focus_requested {
            self.focus_requested = true;
            window.focus(&self.focus);
        }
        let palette = Palette::new(self.dark);

        div()
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(palette.bg))
            .font_family("Microsoft YaHei")
            .text_color(rgb(palette.text))
            .on_action(cx.listener(|this, _: &RevealAnswer, _window, cx| this.reveal(cx)))
            .on_action(cx.listener(|this, _: &RateAgain, _window, cx| this.rate(0, cx)))
            .on_action(cx.listener(|this, _: &RateHard, _window, cx| this.rate(1, cx)))
            .on_action(cx.listener(|this, _: &RateGood, _window, cx| this.rate(2, cx)))
            .on_action(cx.listener(|this, _: &RateEasy, _window, cx| this.rate(3, cx)))
            .child(self.top_bar(&palette, cx))
            .child(self.card_area(&palette, cx))
            .child(self.dock(&palette, cx))
    }
}

fn message_panel(
    message: &str,
    palette: &Palette,
    retry: bool,
    cx: &mut Context<Reviewer>,
) -> AnyElement {
    let mut panel = div()
        .max_w(px(520.))
        .p_5()
        .flex()
        .flex_col()
        .gap_3()
        .items_center()
        .rounded_lg()
        .bg(rgb(palette.surface))
        .border_1()
        .border_color(rgb(palette.border))
        .text_size(px(13.))
        .text_color(rgb(palette.muted))
        .child(SharedString::from(message.to_string()));
    if retry {
        panel = panel.child(
            div()
                .h(px(34.))
                .px_4()
                .flex()
                .items_center()
                .justify_center()
                .rounded_md()
                .bg(rgb(palette.tile))
                .border_1()
                .border_color(rgb(palette.border))
                .cursor_pointer()
                .text_color(rgb(palette.text))
                .id("review-retry")
                .on_click(cx.listener(|this, _, _, cx| this.reload(cx)))
                .child("重试"),
        );
    }
    panel.into_any_element()
}

/// IR rects are absolute in card coordinates, so the whole tree is emitted as
/// flat siblings in paint order; nesting would double-apply the parent offset.
fn collect_nodes(
    node: &ir::Node,
    parent: &Style,
    parent_z: i32,
    media: &Path,
    out: &mut Vec<(i32, AnyElement)>,
) {
    let style = merge_style(parent, &node.style);
    if is_hidden(&style) {
        return;
    }
    let z = node
        .style
        .get("z-index")
        .and_then(|value| value.trim().parse::<i32>().ok())
        .unwrap_or(parent_z);
    match node.kind.as_str() {
        "text" | "cloze" => {
            if let Some(surface) = surface_element(node, &style, media) {
                out.push((z, surface));
            }
            if node.runs.is_empty() {
                if let Some(text) = node.text.as_deref() {
                    if !text.trim().is_empty() {
                        out.push((z, text_element(text, &node.rect, &style)));
                    }
                }
            } else {
                for run in &node.runs {
                    let run_style = merge_style(&style, &run.style);
                    out.push((z, text_element(&run.text, &run.rect, &run_style)));
                }
            }
        }
        _ => {
            if let Some(surface) = surface_element(node, &style, media) {
                out.push((z, surface));
            }
        }
    }
    for child in &node.children {
        collect_nodes(child, &style, z, media, out);
    }
}

fn text_element(text: &str, rect: &ir::Rect, style: &Style) -> AnyElement {
    let size = style
        .get("font-size")
        .and_then(|value| parse_px(value))
        .unwrap_or(16.0);
    let color = style
        .get("color")
        .and_then(|value| parse_color(value))
        .unwrap_or_else(|| rgb(0x1f2933).into());
    let family = style
        .get("font-family")
        .map(|value| first_family(value))
        .unwrap_or_else(|| "Microsoft YaHei".to_string());
    let weight = style
        .get("font-weight")
        .map(|value| parse_weight(value))
        .unwrap_or(400.0);

    let mut element = div()
        .absolute()
        .left(px(rect.x))
        .top(px(rect.y))
        .w(px(rect.w.max(1.0)))
        .h(px(rect.h.max(1.0)))
        .whitespace_nowrap()
        .text_size(px(size))
        .text_color(color)
        .font_family(family)
        .font_weight(FontWeight(weight));
    if style
        .get("text-decoration-line")
        .map(|value| value.contains("underline"))
        .unwrap_or(false)
    {
        element = element.underline();
    }
    element.child(SharedString::from(text.to_string())).into_any_element()
}

fn surface_element(node: &ir::Node, style: &Style, media: &Path) -> Option<AnyElement> {
    let rect = &node.rect;
    let mut element = div()
        .absolute()
        .left(px(rect.x))
        .top(px(rect.y))
        .w(px(rect.w.max(1.0)))
        .h(px(rect.h.max(1.0)));

    let mut painted = false;
    if let Some(color) = style
        .get("background-color")
        .and_then(|value| parse_color(value))
    {
        element = element.bg(color);
        painted = true;
    }
    if let Some(opacity) = style.get("opacity").and_then(|value| value.parse::<f32>().ok()) {
        element = element.opacity(opacity);
        painted = true;
    }
    if border_width(style) > 0.5 {
        element = element
            .border_1()
            .border_color(
                style
                    .get("border-top-color")
                    .and_then(|value| parse_color(value))
                    .unwrap_or_else(|| rgb(0x808080).into()),
            );
        painted = true;
    }
    if style
        .get("border-top-left-radius")
        .and_then(|value| parse_px(value))
        .map(|radius| radius > 0.0)
        .unwrap_or(false)
    {
        element = element.rounded_sm();
        painted = true;
    }
    if style
        .get("overflow-y")
        .map(|value| value == "hidden" || value == "clip")
        .unwrap_or(false)
        || style
            .get("overflow")
            .map(|value| value == "hidden" || value == "clip")
            .unwrap_or(false)
    {
        element = element.overflow_hidden();
    }

    match node.kind.as_str() {
        "image" if node
            .src
            .as_deref()
            .map(|src| is_svg(src))
            .unwrap_or(false) =>
        {
            if let Some(path) = node.src.as_deref().and_then(|src| resolve_media(src, media)) {
                // GPUI paints SVGs as a monochrome tinted sprite, so the tint
                // has to come from the file itself or the shape disappears.
                let tint = svg_tint(&path).unwrap_or_else(|| rgb(0x1f2933).into());
                element = element.child(
                    svg()
                        .path(path.to_string_lossy().into_owned())
                        .text_color(tint)
                        .w_full()
                        .h_full(),
                );
                painted = true;
            }
        }
        "image" => {
            if let Some(path) = node.src.as_deref().and_then(|src| resolve_media(src, media)) {
                element = element.child(img(path).w_full().h_full().object_fit(ObjectFit::Contain));
                painted = true;
            }
        }
        "svg" => {
            if let Some(path) = node
                .src
                .as_deref()
                .or_else(|| node.attrs.get("src").map(String::as_str))
                .and_then(|src| resolve_media(src, media))
            {
                let tint = svg_tint(&path).unwrap_or_else(|| rgb(0x1f2933).into());
                element = element.child(
                    svg()
                        .path(path.to_string_lossy().into_owned())
                        .text_color(tint)
                        .w_full()
                        .h_full(),
                );
                painted = true;
            }
        }
        "audio" => {
            element = element
                .rounded_full()
                .bg(rgb(0x3d7eff))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.))
                .text_color(rgb(0xffffff))
                .child("▶");
            painted = true;
        }
        "input" => {
            element = element
                .border_1()
                .border_color(rgb(0x9aa4b2))
                .rounded_sm();
            painted = true;
        }
        _ => {}
    }

    painted.then(|| element.into_any_element())
}

const INHERITED: &[&str] = &[
    "color",
    "font-family",
    "font-size",
    "font-weight",
    "font-style",
    "line-height",
    "letter-spacing",
    "text-align",
    "text-decoration-line",
    "white-space",
    "word-break",
];

fn merge_style(parent: &Style, overlay: &Style) -> Style {
    let mut merged: Style = parent
        .iter()
        .filter(|(key, _)| INHERITED.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    for (key, value) in overlay {
        merged.insert(key.clone(), value.clone());
    }
    merged
}

fn is_hidden(style: &Style) -> bool {
    style.get("display").map(|v| v == "none").unwrap_or(false)
        || style
            .get("visibility")
            .map(|v| v == "hidden" || v == "collapse")
            .unwrap_or(false)
        || style
            .get("opacity")
            .and_then(|v| v.parse::<f32>().ok())
            .map(|v| v <= 0.0)
            .unwrap_or(false)
}

fn border_width(style: &Style) -> f32 {
    ["border-top-width", "border-right-width", "border-bottom-width", "border-left-width", "border-width"]
        .iter()
        .filter_map(|key| style.get(*key))
        .filter_map(|value| parse_px(value))
        .fold(0.0, f32::max)
}

fn first_family(css: &str) -> String {
    let family = css
        .split(',')
        .next()
        .unwrap_or(css)
        .trim()
        .trim_matches('"')
        .trim_matches('\'');
    match family.to_ascii_lowercase().as_str() {
        "serif" | "sans-serif" | "system-ui" | "ui-sans-serif" => "Microsoft YaHei".into(),
        "monospace" | "ui-monospace" => "Consolas".into(),
        _ => family.to_string(),
    }
}

fn parse_weight(value: &str) -> f32 {
    match value.trim() {
        "bold" | "bolder" => 700.0,
        "normal" | "lighter" => 400.0,
        other => other.parse().unwrap_or(400.0),
    }
}

fn parse_px(value: &str) -> Option<f32> {
    let value = value.trim();
    let number = value
        .strip_suffix("px")
        .or_else(|| value.strip_suffix("rem").map(|_| value))
        .unwrap_or(value);
    number.trim().parse().ok()
}

fn parse_color(value: &str) -> Option<Hsla> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Some(hex) = value.strip_prefix('#') {
        let digits: Vec<u32> = hex
            .chars()
            .map(|c| c.to_digit(16))
            .collect::<Option<Vec<_>>>()?;
        let (r, g, b, a) = match digits.len() {
            3 => (digits[0] * 17, digits[1] * 17, digits[2] * 17, 255),
            4 => (
                digits[0] * 17,
                digits[1] * 17,
                digits[2] * 17,
                digits[3] * 17,
            ),
            6 => (
                digits[0] * 16 + digits[1],
                digits[2] * 16 + digits[3],
                digits[4] * 16 + digits[5],
                255,
            ),
            8 => (
                digits[0] * 16 + digits[1],
                digits[2] * 16 + digits[3],
                digits[4] * 16 + digits[5],
                digits[6] * 16 + digits[7],
            ),
            _ => return None,
        };
        return Some(rgba_channel(r, g, b, a).into());
    }
    if let Some(body) = value
        .strip_prefix("rgb(")
        .or_else(|| value.strip_prefix("rgba("))
    {
        let body = body.strip_suffix(')')?;
        let parts: Vec<&str> = body.split(',').collect();
        if parts.len() < 3 {
            return None;
        }
        let channel = |text: &str| -> Option<u32> {
            let text = text.trim();
            if let Some(percent) = text.strip_suffix('%') {
                percent.parse::<f32>().ok().map(|v| (v * 2.55).round() as u32)
            } else {
                text.parse::<f32>().ok().map(|v| v.round() as u32)
            }
        };
        let alpha = parts
            .get(3)
            .and_then(|text| text.trim().parse::<f32>().ok())
            .map(|v| (v * 255.0).round() as u32)
            .unwrap_or(255);
        return Some(rgba_channel(channel(parts[0])?, channel(parts[1])?, channel(parts[2])?, alpha).into());
    }
    let named = match value.to_ascii_lowercase().as_str() {
        "transparent" => return None,
        "white" => 0xffffff,
        "black" => 0x000000,
        "red" => 0xff0000,
        "green" => 0x008000,
        "blue" => 0x0000ff,
        "yellow" => 0xffff00,
        "orange" => 0xffa500,
        "purple" => 0x800080,
        "gray" | "grey" => 0x808080,
        "silver" => 0xc0c0c0,
        "navy" => 0x000080,
        "maroon" => 0x800000,
        "olive" => 0x808000,
        "teal" => 0x008080,
        "aqua" => 0x00ffff,
        "fuchsia" => 0xff00ff,
        "lime" => 0x00ff00,
        _ => return None,
    };
    Some(rgb(named).into())
}

fn rgba_channel(r: u32, g: u32, b: u32, a: u32) -> Rgba {
    Rgba {
        r: (r.min(255) as f32) / 255.0,
        g: (g.min(255) as f32) / 255.0,
        b: (b.min(255) as f32) / 255.0,
        a: (a.min(255) as f32) / 255.0,
    }
}

fn is_svg(src: &str) -> bool {
    src.split(['?', '#'])
        .next()
        .map(|path| path.to_ascii_lowercase().ends_with(".svg"))
        .unwrap_or(false)
}

fn svg_tint(path: &Path) -> Option<Hsla> {
    let text = std::fs::read_to_string(path).ok()?;
    let start = text.find("fill=\"#")? + 7;
    let hex = text.get(start..start + 6)?;
    parse_color(&format!("#{hex}"))
}

fn resolve_media(src: &str, media: &Path) -> Option<PathBuf> {
    let raw = src.split(['?', '#']).next()?.trim();
    if raw.is_empty()
        || raw.starts_with("data:")
        || raw.starts_with("http://")
        || raw.starts_with("https://")
        || raw.starts_with("//")
    {
        return None;
    }
    let name = percent_decode(raw);
    let name = name.rsplit(['/', '\\']).next()?.trim();
    let path = media.join(name);
    path.is_file().then_some(path)
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| (b as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
