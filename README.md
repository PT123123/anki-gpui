# anki-gpui

A Rust desktop reviewer for Anki Plus. It links the same Rust core as `anki-qt/backend`
(protobuf service surface, path dependency only) and draws cards from **Card IR** —
there is no WebView, no HTML, no CSS and no JavaScript in the card path.

```
rslib (unchanged) ──> RenderedCard {question, answer, css}
                              │
                              ▼
                 compile_card.mjs (headless Chromium, once per card)
                              │
                              ▼
                 card_ir/cards/<card_id>.json  (Card IR v0.1)
                              │
                              ▼
                 GPUI scene: absolute rects + text runs + images/SVG
```

## Repository layout

This repository is the `anki-gpui/` slice of the Anki Plus workspace. It expects to sit
next to built checkouts of `anki-qt/` and `anki-desktop/`, because Cargo reaches
`anki_cxx` (`anki-qt/backend`) and `anki_proto` (`anki-desktop/rslib/proto`) by path
dependency. The Rust core and the Card IR compiler are **not** vendored here.

```sh
powershell -ExecutionPolicy Bypass -File scripts/configure.ps1
```

This writes the git-ignored `.cargo/config.toml` with this checkout's absolute sibling
paths (shared cargo target dir, `DESCRIPTORS_BIN`, `PROTOC`, `STRINGS_PY`, `STRINGS_TS`).
Those artifacts exist after the Rust/proto side of `anki-qt` has been built once
(`just backend` in `anki-qt/`, or the `anki-desktop` ninja build).

## Build and run

```sh
cd anki-gpui
cargo build --bins          # shared target dir: ../anki-desktop/out/rust
../anki-desktop/out/rust/debug/anki-gpui.exe [--deck <id>] [--data <dir>]
```

The collection defaults to `%APPDATA%\anki-qt\anki-qt` (override with `--data` or
`ANKI_GPUI_COL_DIR`). Card IR is cached under `<collection>/card_ir/cards/`, compilation
bundles under `<collection>/compile-work/`.

`anki-gpui-probe` is the headless proof of the same pipeline: it opens the collection,
queues cards, renders one, compiles it, parses the IR and prints node counts without
opening a window.

Keyboard: `space` / `enter` reveal, `1`–`4` rate (again / hard / good / easy), `r` replays the current side's audio, `5` pauses/resumes audio, and `6`/`7` seek back/forward by five seconds.
During review, `Ctrl/Cmd+1`–`7` sets a card flag; pressing the shortcut for the card's current flag toggles it off. `Ctrl/Cmd+0` clears the flag.

## What is implemented

原生功能的持续移植路线见 [`docs/anki-gpui/TASKS.md`](../docs/anki-gpui/TASKS.md)。当前这仍是以复习器为中心的早期客户端，不能视为完整 Anki 桌面端。

- Backend: open collection, deck names, queued cards, render, answer (rslib via `anki_cxx`).
- Card IR reader (`src/ir.rs`): side + theme + nearest-width variant selection.
- Compiler driver (`src/compile.rs`): render bundle (question/answer/css + referenced media),
  runs `anki-qt/docs/native-card-render/compiler/compile_card.mjs`, caches the sidecar.
- Renderer (`src/ui.rs`): flat absolute-rect scene, inherited text style, text runs, boxes,
  borders/radii/opacity, raster images, SVG (tinted by its own fill), audio button, input box,
  z-index ordering, fonts loaded from the media folder.
- UI chrome icons are vector, not glyphs: every affordance that used to be a text glyph
  (`▾ ▸ ★ ☆ ↶ ↷ ▶ ■ □ ↻ ‹ › ⋯ ◉`) is now an embedded Lucide-style SVG. See "Icon system" below.
- Type-answer editing supports character navigation, Shift selection, select all, cut/copy/paste, visible selection highlighting, and GPUI's native IME marked-text/commit callbacks.
- Reviewer chrome: deck title, queue counts, answer timer, show-answer / four rating buttons.
- Reviewer actions: `M` opens or closes the card actions menu; bury or suspend the current card or all cards from its note; set or clear all seven native card flags from the menu or Ctrl/Cmd+1–7 shortcuts. Repeating the shortcut for the current flag clears it. The queue reloads after an action.
- The Anki preferences panel can rename all seven card flags or restore each default name; labels are stored in the collection's native `flagLabels` config and appear in reviewer and browser controls.
- Wikilinks: write `[[笔记首字段]]` or `[[笔记首字段|显示文字]]` in a note field. The reviewer’s “双链关系” panel resolves exact first-field titles, shows outgoing and incoming edges, and lets you follow a graph node. AnkiDroid uses the same syntax for clickable card links and a compact chain map.
- Reviewer can toggle Anki's `marked` tag on the current note; the star state is read from and saved to the collection.
- Reviewer exposes collection undo/redo actions using the labels reported by the Anki backend.
- Deck picker shows Anki `DeckTree` due counts for new, learning, and review cards, including hierarchical daily limits.
- Deck picker respects Anki's reviewer deck-collapse state and persists expand/collapse changes through `SetDeckCollapsed`.
- Deck picker can create ordinary decks through Anki's `NewDeck` and `AddDeck` services, then selects the new deck and refreshes its queue.
- Deck picker can reorder or randomize all new cards in the selected deck through Anki's native scheduler, with undo history refreshed afterward.
- Deck picker can unbury all, manually buried, or sibling-buried cards from the selected non-filtered deck through Anki's native scheduler service, then refreshes deck counts and the review queue.
- Deck picker can rename selected decks and, after confirmation, remove a deck with its child decks and cards through Anki's native deck services.
- Each deck row has a native-style actions menu for its options, `.apkg` export, rename, confirmed deletion, and moving the deck under another deck or to the top level through Anki's `ReparentDecks` service. Dragging a row onto another deck reparents it there; both interactions avoid switching the current review deck first.
- Deck options can clone the current scheduling preset and assign the copy to the selected deck, rename the current preset, or remove it after confirmation; removing a preset reassigns its decks to Anki's default preset through native config updates.
- Deck tools import `.apkg` files with Anki's native package presets and `.anki-json` note files through `ImportJsonFile`; they export the current deck or entire collection with scheduling, deck configurations, and media.
- The browser can also export selected notes or cards as an `.apkg`, including media, scheduling, and deck configurations through Anki's native exporter.
- Browser columns can be enabled/disabled and reordered independently for notes and cards; the order is saved in the GPUI settings file.
- The browser can export selected notes or cards as CSV through Anki's native exporter; note exports include HTML, tags, deck, note type, and GUID.
- Deck picker can create and build an Anki filtered deck from one or two native search terms, each with a card limit and native ordering, plus rescheduling behavior.
- When a filtered deck is selected, the deck picker can rebuild it from its stored searches or empty it and return its cards to their original decks.
- Deck picker exposes Anki custom-study actions for extending today's new/review limits, repeating recently forgotten cards, studying cards due ahead, and previewing recently added new cards. The amount or day count is editable and sent to Anki's native custom-study service.
- Collection tools run Anki's native media check, database check, and empty-card scan and display their reports; missing and unused media file lists can be expanded for inspection, the collection's media folder can be opened directly, missing-media notes can be tagged using Anki's localized missing-media tag or opened together in the browser using their note IDs, and unused media can be moved to trash; scanned empty cards can be removed after confirmation through Anki's native `RemoveCards` operation, with undo history refreshed. Empty-card deletion also supports Anki's “keep notes” behavior by preserving one card when all cards in a note are empty.
- GPUI checks for an automatic backup every five minutes through Anki's native backup service, which applies the configured change detection, minimum interval, and daily/weekly/monthly retention limits. Collection tools can also create an immediate Anki native no-media database backup in the collection's `backups/` folder, wait for it to finish, and restore a selected `.colpkg` after an explicit confirmation through Anki's native collection-package import service.
- Collection maintenance can clear unused tags through Anki's native `ClearUnusedTags` service and refresh the undo state.
- Browser field editing and add-note fields can remove selected inline formatting wrappers (`b`, `i`, `u`, strike, super/subscript, `span`, and `font`) with the toolbar or Ctrl/Cmd+R while preserving the selected text.
- Add-note and browser field editors support F5 microphone recording to WAV; stopping imports the recording through Anki's media service and inserts a `[sound:...]` reference if the original field and selection are still active.
- Browser note field editing supports Tab/Shift+Tab navigation; the current field is saved through Anki before the next field opens, so navigation does not discard text.
- Selecting a different note while a browser field is being edited saves that field through Anki first; the selection changes only after a successful save.
- Collection sync logs into AnkiWeb, runs Anki's native collection sync and media sync, and prompts for an explicit upload/download choice when a full sync is required.
- Deck statistics use Anki's native `Graphs` service to show today's answers, accuracy, time spent, card states, upcoming due counts, review history, Again/Hard/Good/Easy distributions split into learning, young review, and mature review cards, true retention for young and mature cards across today, yesterday, week, month, year, and all time, review volume/correctness by local hour, and the review-interval or FSRS-stability distribution with its median. Review history can be ranged to one month, three months, one year, or all time; the compact chart switches between review count and time spent.
- Deck options load and save the current deck's shared Anki scheduling preset through native deck-config services, including FSRS enablement and desired retention, shared daily limits, per-deck new/review limit and desired-retention overrides (blank inherits the preset), parent-limit behavior, new-card review-limit behavior, separate learning and relearning steps, review-card order (with Anki's FSRS-only retrievability choices and algorithm-specific Ease/difficulty labels), new/review and interday-learning/review mixing, weekday easy-day load settings with Anki-style warnings when no normal day remains or changed settings leave existing cards unscheduled for rescheduling, legacy initial ease and interval multipliers, graduating/lapse intervals, maximum interval, bury behavior, new-card insertion/gather/sort order, leech threshold/action, answer-time cap, timer/audio behavior, and whether question audio is replayed with answer-side audio.
- Scheduling controls follow Anki's FSRS mode visibility: legacy interval multipliers, graduating intervals, and the minimum lapse interval are hidden while FSRS is enabled and remain stored in the shared preset for a later switch back; changing FSRS mode also clears the now-hidden text-input focus.
- Scheduling options warn when the last learning or relearning step exceeds its legacy graduation/minimum interval, when Good graduation exceeds Easy, or when an FSRS learning step reaches one day, following Anki's native deck-options warnings.
- FSRS parameters can be optimized with Anki's native scheduler optimizer and saved into the current shared preset; a preset may provide its own browser search syntax, otherwise optimization uses its preset cards, and the operation respects the ignored-review-log date, configured relearning-step count, historical retention, and optional native health check.
- Deck options can preview how many cards remain in the FSRS optimization sample after the ignored-review-log date, using Anki's native `GetIgnoredBeforeCount` service and the same search scope as optimization.
- The deck-options FSRS simulator calls Anki's native `SimulateFsrsReview` service with the current preset parameters, limits, and review order; its simulation-only weekday load controls can compare easy-day schedules without changing the preset. It accepts a simulation horizon and additional new-card count and summarizes review/new-card volume, time cost, and final memorized count by time period.
- The same simulator can run Anki's native workload mode, comparing target retention rates with selectable memorized-count, daily-time, daily-review, or memorized-per-hour efficiency curves.
- Saving scheduling options can optionally reschedule existing cards with the current FSRS settings through Anki's native update service; the option is one-shot and is only sent when FSRS is enabled.
- Scheduling presets can be restored to Anki's native default values while retaining their preset ID and name; if the prior new-card order was random, native deck sorting is reapplied to all non-filtered decks using that shared preset.
- Media maintenance can move unused files to Anki's recoverable media trash, restore that trash, and permanently empty it after explicit confirmation.
- CSV export can write notes or cards from the selected deck or whole collection, retaining HTML and Anki note metadata.
- CSV import uses Anki's metadata detection for delimiter, field mapping, and preview, lets users cycle each note field across source columns or leave it unmapped, targets the selected deck, and requires confirmation before importing. CSV and `.anki-json` import summaries include duplicate/conflict and missing note type/deck categories from Anki's native import log.
- Deck title opens a deck picker; selecting a deck updates the backend's current deck and reloads its queue.
- When the queue is empty, the reviewer distinguishes a completed session from a queue/count mismatch and offers a queue refresh.
- A basic browser view runs Anki search syntax through the native backend, loads matching notes in 100-note pages without a fixed total result cap, displays note-type field names, opens a selected note's fields, and saves field edits through Anki's `UpdateNotes` service.
- Browser `Ctrl+F` selects the current search query like Anki's native `actionFind`; typing or pasting replaces the selected query.
- With notes selected, browser Ctrl+Shift+A and Ctrl+Alt+Shift+A activate the existing bulk tag input for adding or removing tags; Enter applies the requested change. Ctrl+Shift+M opens the native note-type change mapping panel.
- Browser Ctrl+Shift+R opens the tag sidebar and Ctrl+Shift+F activates its filter; matching tag paths retain their ancestors and expand matching branches.
- Browser Ctrl/Cmd+W closes the browser and saves an active note-field edit first; a save error leaves the browser open.
- Browser Ctrl+Shift+L returns from card preview to the result list and focuses it; while the list is active, Up/Down moves through note or card results.
- Browser can switch between note results and card results; card searches use Anki's native SearchCards service, show each matching card's template, queue, due value and card ID, and open the corresponding note with that card preview and statistics selected.
- Browser Home/End and Shift+Home/Shift+End jump to the first and last result; reaching the last result loads additional pages until the end of the current query in either note or card mode. These shortcuts yield to active text inputs and note-field editing.
- In card mode, “选择这些卡片所属笔记” converts the selected cards to a deduplicated native `nid:` search and selects those notes in note mode, including selected cards outside the loaded pages.
- Browser note and card modes can invert selection across every match in the current Anki query, including results not yet loaded into the visible list.
- An empty browser query searches the whole collection, matching Anki's native browser behavior; clearing the query immediately returns to all notes or cards.
- Browser can expand the collection's deck list and add any deck, including nested deck names, as a filter using Anki's native search-string builder.
- Browser exposes Anki's native browser column definitions and row values in both modes. Columns can be enabled or hidden separately for notes and cards; each mode's column selection persists in the GPUI settings file. Sorting cycles through the active sortable columns and sends the selected native column key and direction to Anki for both note and card search.
- Browser and add-note field editing can turn the current selection into a hyperlink through an address entry flow that validates unsafe schemes, and can remove link wrappers with the clear-format action. Browser field editing offers bold, italic, underline, strikethrough, superscript, subscript, text color, background highlight, bulleted list, and numbered list toolbar actions and Ctrl+B/Ctrl+I/Ctrl+U shortcuts; formatting is stored as HTML in the note field and saved through `UpdateNotes`. Ctrl/Cmd+Z and Ctrl/Cmd+Y or Ctrl/Cmd+Shift+Z undo and redo the unsaved field edits independently of collection history, restoring the text caret and selection with each snapshot. Ctrl+Left/Right moves by word and Ctrl+Backspace/Delete removes the adjacent word. Browser and add-note editors show the Cloze deletion tool only for Cloze note types and wrap the selected text in the next `{{cN::...}}` number (Ctrl+Shift+C).
- Browser field editing and add-note fields can attach image, audio, or video files with F3 through Anki's native `AddMediaFromPath` service, insert the native image HTML or `[sound:...]` reference at the current selection, and play attached audio. The import is discarded if the field or selection changes while the picker/import is active. Ctrl+V prefers an image entry when the clipboard contains both image and text, encoding raster images as JPEG at quality 80 by default or PNG when Anki's paste-as-PNG preference is enabled.
- Plain-text clipboard pastes into note fields escape HTML metacharacters and preserve line breaks, tabs, and repeated spaces as HTML formatting.
- Extended text paste follows Anki's `paste_strips_formatting` preference, with Shift reversing the choice. Recognized image/audio URLs are downloaded into collection media and inserted as media references; other URLs become links. If the field or selection changes while media downloads are running, the paste is discarded instead of landing at a different cursor position.
- While editing a browser note field, each generated card can be previewed immediately from the unsaved field contents through Anki's `RenderUncommittedCard`; the Card IR preview can switch between question and answer sides.
- Browser card details include Anki's native per-card statistics and recent review history, including scheduling interval, ease, review/lapse counts, timing, due timestamp, and FSRS retrievability when available.
- Browser results support multi-select and confirmed bulk note deletion through Anki's `RemoveNotes` service; deletion remains available to Anki undo.
- Card-results mode supports selecting individual cards and batch-setting or clearing their flags through Anki's native card service.
- Card-results selection can target all cards matching the current Anki query, including cards beyond the loaded pages.
- Card-results selection can also suspend or restore only suspended cards, and manually bury or restore only buried cards through Anki's scheduler; results and undo state refresh afterward.
- Card-results multi-selection can move selected cards to a chosen deck and set their due date or interval using Anki's native syntax.
- Card-results multi-selection can reschedule cards as new using Anki's defaults, with explicit confirmation and undo support.
- Card-results multi-selection can delete only the selected cards through Anki's native RemoveCards service, with confirmation, undo-state refresh, and a warning that a note with no remaining cards may also be removed.
- Browser saved searches use Anki's native savedFilters collection config: expand and apply saved queries, save the current query under a chosen name, and remove saved entries.
- Browser search history persists the 30 most recent unique queries in GPUI settings and can rerun any entry.
- Browser selection can target all notes matching the current Anki query, including results not yet loaded into the visible pages.
- Browser can separately remove all cards generated by selected notes through Anki's `RemoveCards` service, preserving note fields and refreshing results and undo state.
- Browser results support batch tag addition and removal through Anki's tag service; selected rows show their current tags.
- The selected note detail view displays its tags and can add or remove tags from that note through Anki's tag service, refreshing the note and undo state.
- Browser can rename a tag prefix and its nested tags through Anki's native tag service; current search results and undo state are refreshed afterward.
- Browser can confirm removal of a tag prefix and all nested tags through Anki's native tag service; affected notes and tags are undoable, and search results refresh afterward.
- Browser can reparent a tag and its descendants through Anki's native tag service; an empty destination moves the tag to the root, and undo/search results are refreshed.
- Browser single-note and batch tag controls provide suggestions from Anki's native `CompleteTag` service while typing.
- Browser can display Anki's native hierarchical tag tree, persist expand/collapse state, and click a tag to add its native search filter.
- Browser can find and replace text across all fields of selected notes through Anki's native service, with literal or regex matching and optional case sensitivity.
- Browser can separately find and replace tags on selected notes through Anki's native tag service, using the same literal/regex and case-sensitivity controls.
- Browser can set or clear a flag on every card belonging to the selected notes through Anki's `SetFlag` service.
- Browser can move all cards of selected notes to a chosen deck through Anki's `SetDeck` service.
- Browser can suspend selected cards and restore only cards that are currently suspended.
- Browser can set selected cards' due dates or intervals using Anki's native `SetDueDate` syntax.
- Browser can reschedule selected cards as new using Anki's browser defaults and scheduling service, with a confirmation step.
- Browser displays Anki's current undo/redo actions and refreshes search results after applying history operations.
- A selected note lists its generated cards; each can be previewed on both sides through the Card IR pipeline.
- A selected note's card list can set or clear flags on an individual card through Anki's native card service.
- A selected note's card list shows suspension state and can suspend or restore an individual card through Anki's scheduler.
- A selected note's card list can move an individual card to the browser's selected target deck and set its due date/interval using Anki's native services.
- A selected note's card list can reschedule an individual card as new using the native browser defaults and scheduler operation.
- Browser results use Anki's native search ordering by note sort field or note creation order, in ascending or descending order; pagination keeps the selected order across the full result set.
- Opening the browser uses Anki's configured default search text, or `deck:current` when no default is set. Clearing the query still searches the entire collection, following Anki's native empty-query behavior.
- Browser bulk actions can reposition selected notes' cards through Anki's native scheduler, in order or randomly, using Anki's default shift behavior.
- Browser quick filters build native Anki queries for due, overdue, new, learning, review, suspended, manually or sibling-buried cards; unflagged cards, any flagged card, and each of the seven card flags; marked, Leech, or untagged notes; notes with lapses; each answer rating from the last day, any rating in the last week, intervals over 21 or at least 30 days, ease below 2.5, at least 10 reviews or three lapses; cards due within one day; and cards added, edited, or introduced in the last week. The browser can also filter by the current deck or any note type using Anki's native search builder.
- Browser search builder can add a field-name/content condition through Anki `BuildSearchString`, with normal, regular-expression, and no-combining-mark modes, combined with the current query.
- Browser search builder can list card-template ordinals present in the collection and append each through Anki's native `BuildSearchString` service as a `card:` filter, combined with the current query.
- Browser search builder can construct `rated:` conditions for any number of recent days and any native rating, including rescheduled cards, through Anki's `BuildSearchString` service.
- Browser search builder can construct native `added:`, `edited:`, and `introduced:` conditions for any positive number of days through Anki's `BuildSearchString` service.
- Browser search builder can target a specific due day by signed day offset through Anki's `BuildSearchString` service (today is zero).
- Browser search builder can construct Anki's native due-within-N-days condition, including already-overdue cards, and combine it with the current query.
- Browser search builder combines newly constructed field, deck, note-type, card-template, flag, rating, activity-date, due-day, or due-range nodes with the current query using native AND or OR grouping through Anki's `JoinSearchNodes` service.
- The same browser search builder can wrap the next field, deck, note-type, card-template, flag, rating, activity-date, due-day, or due-range node in Anki's native negation node before combining it.
- Browser quick filters use that same queued native grouping path, so rapid filter selections retain their order and honor the selected AND/OR/NOT mode before the user runs the search.
- The add-note view loads Anki's default note/deck, displays real field names for the selected note type, supports switching note types and decks, entering tags with suggestions from Anki's native `CompleteTag` service, mouse caret placement and drag selection, keyboard cursor movement/selection and clipboard editing, Tab/Shift+Tab field navigation, Ctrl/Cmd+Enter save and Enter for a newline, independent text undo/redo with Ctrl/Cmd+Z, Ctrl/Cmd+Y or Ctrl/Cmd+Shift+Z, bold/italic/underline/strikethrough/superscript/subscript/text-color/background-highlight/bulleted-list/numbered-list toolbar actions and Ctrl+B/Ctrl+I/Ctrl+U shortcuts that store HTML in fields, Ctrl+Left/Right word navigation and Ctrl+Backspace/Delete word removal, previews each generated card through Anki's `RenderUncommittedCard` and the Card IR compiler, and creates notes through `NewNote`/`AddNote`.
- Before adding a note, GPUI calls Anki's native `NoteFieldsCheck`: an empty first field is blocked, while duplicate first fields and invalid/missing cloze markers require a second confirmation. Confirmation is tied to unchanged note contents.
- The add-note editor keeps the 30 most recently added notes for the current session; selecting an entry opens that note in the browser. The history list follows Anki’s Ctrl+H shortcut (Ctrl+Shift+H on macOS).
- The add-note editor offers “Add and continue”: after Anki accepts a note, it loads a fresh draft of the same type, preserving only sticky fields and tags as the native editor does.
- Add-note fields honor each Anki note-type field's collapsed setting: configured fields start collapsed and expand when selected for editing; changing the note type or saving field configuration refreshes the collapsed state.
- Add-note note-type management can create Anki stock Basic, Basic-and-reversed, Basic-optional-reversed, Basic-typing, and Cloze note types; rename, reorder, add, and delete fields; set field descriptions and the note sort field; and configure sticky, RTL, plain-text, collapsed, exclude-from-search, prevent-deletion, font name, and font size settings. Cloze fields can be assigned Anki's Text and Back Extra roles, with each role kept unique within the note type. It can edit note-type CSS; rename, edit, duplicate, or delete card templates; set a target-deck override per standard card template, and edit the separate browser front/back template sources through Anki's native `UpdateNotetype` service, and restore a modified stock type's original fields, templates, and CSS through `RestoreNotetypeToStock`. Older types without a recorded stock kind can choose from Anki's stock types, including Image Occlusion. Source editing supports cursor movement, selection, clipboard operations, multiline input, word navigation, and GPUI native IME composition. Saving field changes refreshes the add-note draft while preserving values across field rename, reorder, add, and delete. Note-type deletion shows the native use count and confirms that its notes and cards will also be removed; field/template deletion is confirmed, the final field/template is protected, built-in protected fields cannot be deleted, and successful saves refresh undo state.
- Image Occlusion supports selecting an image (JPG/JPEG, PNG, BMP, GIF, SVG, WebP, ICO, and AVIF), drawing rectangular/elliptical masks by dragging, polygon masks point by point, and text annotations, then saving through Anki's native `ImageOcclusionService`. Images preserve their natural aspect ratio inside the canvas, and zoom/pan coordinate mapping follows the fitted image bounds. The text annotation editor supports an in-place caret, character and Ctrl+word movement, Shift selection, Ctrl+A/C/X/V, Home/End line movement, insertion, Backspace/Delete, Enter for multiline content and undo history. Native `S/R/E/P/T` shortcuts switch to selection, rectangle, ellipse, polygon, and text tools; `C` activates the fill tool and the palette/custom color field sets the fill applied by clicking a shape. Mask shapes expose eight edge/corner resize handles; dragging a handle changes the corresponding edges and scales polygon points with the shape, and holding Shift preserves a mask's aspect ratio while anchoring the opposite corner or edge midpoint. Text annotations follow Anki's native behavior with four corner handles and uniform scaling. Multi-selection displays group resize handles and scales masks, polygons, and text annotations together around the opposite group edge, including rotated objects; Shift-dragging a group handle preserves the combined selection's aspect ratio while scaling all member geometry and text together. On rotated objects the handles follow the rotated outline and pointer movement is converted into local coordinates. A free-rotation handle above the selection rotates an object continuously around its native top-left anchor, including polygons, and records the completed rotation in undo history. The 15° rotate buttons also rotate all selected objects together around their combined bounds center, including their positions, angles, and polygon vertices, then recompute polygon bounds in one undo step. `A` selects all; in the selection tool, dragging on empty canvas draws a marquee that selects intersecting shapes, and Shift-click toggles individual shapes in a multi-selection. `G` combines selected masks into one card group and `U` splits the selected card group into separate cards. Multi-selection supports Anki's six alignment actions (left, horizontal center, right, top, vertical center, bottom) through the toolbar and Shift+L/H/R/T/V/B. `D` duplicates selected shapes within their existing card groups, `Delete` removes the selection, `L` toggles native mask translucency, `[`/`]` zoom and `F` resets the canvas view; scrolling pans the canvas, Ctrl+scroll zooms around the pointer, and right-drag pans while zoomed. `Ctrl+Z`/`Ctrl+Y` undo and redo shape edits, Enter closes a polygon when not editing text, and Escape exits the editor. Existing notes can be opened from the browser; shapes and ordinals are preserved while editing header/back extra/tags, appending/deleting shapes, selecting and moving/resizing shapes, rotating polygon and non-polygon shapes, and moving a selected mask's entire card group up or down. New masks can join the selected card group, and the selected group can merge into its previous or next group. Rotated rectangle/ellipse masks preview around Anki's native top-left anchor and use rotation-aware hit testing and selection outlines; text annotations preview with rotation and multiline content; ellipses use their actual curved boundary and polygons use point-in-polygon selection. The native option to occlude inactive shapes is supported. Other native editor details are still pending.
- Reviewer menu toggles automatic playback of local card audio; the preference is stored in `anki-gpui-settings.json` beside the collection.
- Collection maintenance lets you select individual unused media files (or select all) before moving them into Anki's recoverable media trash; the trash can be restored or permanently emptied after confirmation.
- Reviewer menu can enable Anki-style automatic advance; Shift+A toggles it, F5 replays the current card's audio, `5` pauses/resumes it, and `6`/`7` seek five seconds backward/forward. Shift+V records the user's voice and plays it when recording stops; `V` replays the latest temporary recording. `I` and Ctrl/Cmd+Alt+I show current and previous card information from Anki's native stats service; `O` opens the current deck's scheduling options. `E` opens the current note in the browser editor at its first field; Ctrl/Cmd+Alt+N forgets the current card using Anki's native scheduler defaults and undo history, Ctrl/Cmd+Alt+E opens a copy of the current note in the add-note editor using the card's deck, Ctrl/Cmd+Shift+D opens native due/interval input, and Ctrl+Delete (Ctrl+Backspace on macOS) removes the current note through Anki's native service and updates undo state. The native `-`, `=`, `!`, `@`, and `*` shortcuts bury the current card, bury its note, suspend its note, suspend the card, and toggle the note mark. These shortcuts leave type-answer text entry available. The preference is stored beside the collection; per-preset question/answer delays trigger the configured reveal, reminder, rating, or bury action. Reminder actions keep the current card visible and show a notice in the reviewer dock. With `wait_for_audio` enabled, automatic advance waits for collection audio playback to finish on either side. Answer actions follow Anki's enum values, mapping Good to the Good rating and Hard to Hard.
- Image Occlusion selected shapes can be copied with Ctrl/Cmd+C and pasted with Ctrl/Cmd+V; the in-app shape clipboard retains original shape properties and card-group ordinals, supports multi-selection, offsets successive pastes by Anki's 10-canvas-unit increment, and records each paste in undo history. `D` duplicates the current selection through the same behavior.
- Image Occlusion custom fill colors can be saved to a 12-color palette in `anki-gpui-settings.json` and reused after restarting the app; values are normalized from `#RGB` or `#RRGGBB`.
- Image Occlusion canvas navigation matches Anki's wheel gestures: normal scroll pans both axes, Shift+scroll pans horizontally, and Ctrl+scroll zooms around the pointer.
- Newly created Image Occlusion text annotations select Anki's `text` placeholder, so typing immediately replaces it.
- Anki's native Preferences service loads and saves reviewing, scheduling, editing, and automatic-backup settings. The controls include audio behavior, remaining counts, review-button intervals, timer limit, scheduling rollover and learning-ahead, new/review mixing, editing defaults, search options, and backup retention.
- The reviewer Preferences panel can enable or disable the native spacebar-rates-card behavior. When enabled, Space on the answer side rates Good if no answer button has keyboard focus; the setting persists in GPUI settings.
- GPUI reviewer shortcuts for showing/submitting an answer, revealing all clozes, Again/Hard/Good/Easy, undo, and redo can be reassigned from Preferences. Duplicate assignments are rejected, changes take effect immediately, and bindings persist in `anki-gpui-settings.json` beside the collection; invalid stored bindings fall back to Space.
- Theme follows the window appearance; picks `light@…` / `dark@…` variants.

## Qt parity additions (2026-11-19)

Aligned with the C++/Qt6 client (`anki-qt/`, see `docs/anki-gpui/TASKS.md` §与 anki-qt 对齐):

- **AnkiConnect local API** (`src/ankiconnect.rs`): the same 24-action subset as anki-qt's B15 on
  `127.0.0.1:8765`, protocol v6 envelope, CORS/OPTIONS/welcome page, `Connection: close`, serial
  request handling. Toggle + port live in Preferences → 本地接口 (persisted in
  `anki-gpui-settings.json`). One deliberate deviation: `sync` starts a background collection sync
  when an AnkiWeb session exists instead of refusing. `tests/ankiconnect.rs` mirrors the C++ gate's
  seven slots, including the addNote tags-after-add pitfall and the SchedBuried(-2) pin.
- **LAN sync v2 full stack** (`src/lansync/`): byte-level interop with anki-desktop (Python),
  Android and anki-qt — `tests/lansync_vectors.rs` re-derives `docs/lan-sync/vectors.json` exactly
  (19 tests). UDP broadcast discovery (46000, dual magic, source-address arbitration), HTTP surface
  (5600..5610 fallback, envelope-authenticated routes, 1 GiB import spool), `LanSyncNode` with
  zero-config autopair (device_id-lexicographic initiator, 5 s scan, 60 s cooldown), B22
  event-driven rounds (5 s write debounce, 15 s min interval, 10 min pull safety net), media
  heuristic, status panel (deck-picker button, device list, log tail, unpair). Gates:
  `tests/lansync_discovery.rs`, `tests/lansync_transport.rs` (two real nodes, autopair ≤ 20 s with
  identical security codes), `tests/lansync_round.rs` (note propagates both ways within 120 s,
  ~5 s in practice), and `tests/lansync_interop_qt.rs` (`#[ignore]`) which pairs and rounds against
  the real C++ node via `anki-qt/out/build/lansync-probe.exe`.
- **Yearly review heatmap** in deck statistics: GitHub-style grid, weekday-first rows, month
  labels, sqrt blue scale, year switching, full-history data independent of the stats range.

## AnkiWeb add-on toolbox (2026-11-20)

Aligned with anki-qt's B23–B29 add-on wave. A new "附加工具" button on the deck picker opens a toolbox overlay; every collection mutation goes through the native backend and remains undoable.

- `src/addons.rs` holds the pure decisions (TTS text/name/chunks, FSRS due offsets, load-balance spread, easy-day weights, corner review, exam planner, advanced browser columns, clickable tag queries) with 7 Rust unit tests mirroring Qt's `tst_addons` B23–B28 slots.
- **FSRS Helper**: postpone or advance every review card from a native search by an absolute-day offset (new/learning cards are skipped), or spread matched due cards evenly across the coming N days. Cards are grouped by resulting due so each bucket is one undoable native call.
- **Easy days**: writes per-weekday load weights into the deck's preset and enables Anki's global load balancer. **Exam planner**: computes daily new cards from pending count, days-until-exam and study days/week, then writes the limit into the preset.
- **TTS batch**: lists native system voices, synthesizes each matching note's chosen field into a media file, appends `[sound:...]`, and saves through Anki's note-update service.
- All decisions use the same protobuf service surface as anki-qt/AnkiDroid; rslib, the DB schema and the wire protocol are untouched.

## Primary-client hardening (2026-11-19)

This client is now the main Anki Plus desktop app; the Qt client is being retired. Hardening
applied for that role:

- **Card-face degradation**: the IR compiler's `unsupported` list surfaces as a visible strip on
  the card (there is no WebView fallback to hide behind), and a compile/parse failure degrades to
  a readable plain-text panel (`html_to_text`) instead of blocking the review queue.
- **Reviewer bottom bar** carries the current card's 间隔/难易度/复习/遗忘 row (qt B13 parity).
- **Single-instance lock**: a second launch shows a message box and exits.
- **Build entry points**: `justfile` (build/run/probe/test/verify/release/package) per the
  workspace convention, plus `scripts/package.ps1` producing `out/dist/anki-gpui/` with a
  source-mtime freshness check (a stale exe refuses to package).
- `--review <deckId>` CLI alias (same entry as anki-qt, alias of `--deck`).

## Icon system (2026-11-19)

Two layers, both vector:

**1. Application icon.** `assets/app.ico` is a midnight-blue rounded square with a champagne-gold
Georgia "A" wordmark, drawn at 256/64/48/32/16 px and packed PNG-in-ICO by
`scripts/make_icon.ps1` (`powershell -File scripts/make_icon.ps1` regenerates it). `build.rs`
embeds it into the executable with `winresource` as icon resource ID 1 — the same ID GPUI's
Windows backend loads (`LoadImageW(MAKEINTRESOURCE(1))`) for the window class, so the taskbar and
title bar show it without any extra code.

**2. UI chrome icons.** `src/icons.rs` holds embedded Lucide-style SVG (24 viewBox, stroke 2,
`currentColor`). They are served by the `AssetSource` in `src/main.rs` under `ui/<name>.svg`, so
they never touch the collection's media folder. `src/ui.rs` exposes three helpers:

| Helper | Purpose |
| --- | --- |
| `icon(name, size, color)` | one SVG; `size` is logical px, 11–14 px reads best |
| `checkbox(checked, label, color)` | `square-check` / `square` plus the label |
| `disclosure(collapsed, color)` | `chevron-right` when collapsed, `chevron-down` when open |

GPUI rasterizes an SVG into an alpha mask and tints it with the element's own `text_color`. The
svg element does **not** inherit the parent's `text_color` (only text runs cascade, through
`window.text_style()`), so the color is passed explicitly — that is why every call site names a
palette role rather than relying on inheritance.

Replaced glyphs: `▾ ▸` disclosure, `★ ☆` note mark, `↶ ↷` rotate, `▶` audio play, `■ □` every
checkbox and toggle, `↻` cycle-on-click, `‹ ›` prev/next, `← →` column reorder, `⋯` overflow
menu, `◉` graph node, `⇧` shift hint. Text that merely contains an arrow (`旧 → 新`) stays text.

Regenerating the icon list is mechanical. `scripts/check_icons.ps1` (also wired into
`just verify`) asserts that every `icon()` call resolves to a table entry, that every SVG is
well-formed XML with a `viewBox`, and that the table has no duplicate paths.

## Known limits

- GPUI draws SVG as a monochrome sprite: the tint comes from the file's first `fill="#…"`.
  Multi-colour SVGs render flat. This applies to SVG inside cards; UI chrome icons are tinted
  by the element's own `text_color` instead (see "Icon system").
- IR rects are compile-time snapshots; there is no reflow for arbitrary widths or font sizes
  (that needs IR v1.1 line boxes, same gap as `anki-qt`).
- No ruby `rt` re-centering yet. Type-answer cards accept keyboard input and use the Anki core comparison result; caret navigation, backspace/delete, Home/End, Shift selection, select all, cut/copy/paste, visible selection highlighting, and GPUI native IME composition work. Cloze deletions can be revealed individually by clicking or all at once with `Alt+C` / the reviewer button.
- Audio playback supports local MP3, WAV, FLAC, Vorbis, AAC, ALAC, AIFF and supported MP4, Ogg, and Matroska audio tracks; actual playback depends on the audio codec used by the file. Automatic playback follows the saved reviewer preference.
- Media referenced by a card is read from the collection's `media/` folder.
- The browser searches and edits notes, previews generated cards, sorts note results, supports copying the selected note into an editable new-note draft with fields and tags preserved, and supports bulk card/note actions. It also has a native card-results mode with per-card preview, statistics, and configurable native columns. Its quick filters include the current deck, any note type, common card states, flags, tags, and date/activity properties; additional query-building controls remain incomplete. Ctrl/Cmd+Z undoes Anki collection changes and Ctrl/Cmd+Shift+Z or Ctrl/Cmd+Y redoes them. Browser and add-note field editing support mouse caret placement and drag selection, keyboard cursor movement and selection, cut/copy/paste, multiline input, and GPUI native IME composition callbacks.
- Browser bulk card actions can manually bury selected notes' cards and restore buried cards without unsuspending suspended cards.
- Browser can change selected notes to another note type through Anki's native `GetChangeNotetypeInfo` and `ChangeNotetype` services. Users can adjust each target field and card-template mapping; Anki rejects selections containing mixed source note types.
- A browser note can search for notes with a duplicate first field in the same note type using Anki's native `BuildSearchString`/`dupe:` query semantics.
- Collection maintenance displays Anki's database-check stages and progress while the native check is running.
- Sync progress is polled from Anki's native progress service and can be aborted; the login accepts an optional custom sync server address. Some advanced preset controls remain pending.
- Deck options still omit some advanced native preset controls. When the selected preset is loaded, its show-timer, stop-on-answer, and answer-time-cap settings control the reviewer display and recorded answer duration; disable-autoplay controls automatic playback; wait-for-audio holds answer reveal until question-side local audio finishes. Automatic advance is opt-in from the reviewer menu and uses the preset question/answer delays and selectable actions.

## Verification (2026-11-06)

- Probe on the real collection: 50 decks, 20 queued new cards; card 1721395411179 rendered in
  ~6 ms, compiled in ~2.2 s (first time), IR parsed with 10 question / 14 answer nodes,
  `unsupported = []`.
- App screenshots: question side shows the calligraphy image with the red occlusion SVG mask
  on top; answer side reveals the image and the complete footer text.
- Answer loop on a **copy** of the collection: rating "good" moved the queue from
  `new=20` to `new=19, learning=1`, and the next card loaded.

## Verification (2026-11-19)

- `cargo test`: 37 tests green across lansync_vectors (19, byte-exact against vectors.json),
  lansync_pairing (6), ankiconnect (7-slot gate), lansync_discovery (4), lansync_transport (4,
  two real nodes), lansync_round (1, end-to-end apkg convergence ~5 s).
- `cargo test --test lansync_interop_qt -- --ignored` against
  `anki-qt/out/build/lansync-probe.exe` + `anki_cxx.dll`: autopair handshake converged with the
  C++ node (both sides' independent HKDF/GCM implementations agree on the shared secret) and a
  probe note pushed through `/apkg/import` into the C++ node's real rslib import.
- Real-app smoke: boots with AnkiConnect serving `{"result":6}` on 8765 and the LAN sync node
  started (or a friendly panel error when UDP 46000 is squatted by another process).

## License

GNU AGPL-3.0-or-later, same as Anki. See [LICENSE](LICENSE).
- Add-note fields display their configured Anki font family and size; changing note types, restoring stock fields, or saving field-management changes refreshes those styles.
- Add-note fields respect their Anki RTL setting with right-aligned text and display configured font family and size; note-type changes and field-management updates refresh these styles.
- Image Occlusion text annotations can apply bold, italic, or underline to selected text shapes; styles use Anki-native shape properties, render in the preview, and are undoable.
- Add-note fields show their configured Anki field descriptions below the field label and refresh them after note-type or field-management changes.
- Collection tools can switch to another existing collection folder containing `collection.anki2`; the app confirms the target and warns that unsaved field edits will be lost before restarting into it.
- The last collection opened through Collection tools is remembered under the GPUI config directory, so later launches without an explicit `--data` argument reopen it; command-line and environment collection overrides take precedence.
