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

Keyboard: `space` / `enter` reveal, `1`–`4` rate (again / hard / good / easy).

## What is implemented

- Backend: open collection, deck names, queued cards, render, answer (rslib via `anki_cxx`).
- Card IR reader (`src/ir.rs`): side + theme + nearest-width variant selection.
- Compiler driver (`src/compile.rs`): render bundle (question/answer/css + referenced media),
  runs `anki-qt/docs/native-card-render/compiler/compile_card.mjs`, caches the sidecar.
- Renderer (`src/ui.rs`): flat absolute-rect scene, inherited text style, text runs, boxes,
  borders/radii/opacity, raster images, SVG (tinted by its own fill), audio button, input box,
  z-index ordering, fonts loaded from the media folder.
- Reviewer chrome: deck title, queue counts, answer timer, show-answer / four rating buttons.
- Theme follows the window appearance; picks `light@…` / `dark@…` variants.

## Known limits

- GPUI draws SVG as a monochrome sprite: the tint comes from the file's first `fill="#…"`.
  Multi-colour SVGs render flat.
- IR rects are compile-time snapshots; there is no reflow for arbitrary widths or font sizes
  (that needs IR v1.1 line boxes, same gap as `anki-qt`).
- No ruby `rt` re-centering, audio playback, cloze toggling, or typed-answer checking yet.
- Media referenced by a card is read from the collection's `media/` folder.

## Verification (2026-11-06)

- Probe on the real collection: 50 decks, 20 queued new cards; card 1721395411179 rendered in
  ~6 ms, compiled in ~2.2 s (first time), IR parsed with 10 question / 14 answer nodes,
  `unsupported = []`.
- App screenshots: question side shows the calligraphy image with the red occlusion SVG mask
  on top; answer side reveals the image and the complete footer text.
- Answer loop on a **copy** of the collection: rating "good" moved the queue from
  `new=20` to `new=19, learning=1`, and the next card loaded.

## License

GNU AGPL-3.0-or-later, same as Anki. See [LICENSE](LICENSE).
