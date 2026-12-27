//! 电子表格 block: an inline `leaf-sheet` spreadsheet shown as a static thumbnail
//! (like the board block); clicking it opens the sheet in an editing view over
//! the editor pane, and closing writes the edits back to the block.
//!
//! The page preview keeps no `SheetState` entity: one cached `SheetPreviewData`
//! per block paints the thumbnail, so a document with many sheets stays light.
//! Only the sheet being edited has a `SheetState` (and its input handler).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gpui::*;

use super::render::{Env, R};
use super::view::{Editor, EditorEvent};
use crate::design::{Button, ButtonSize};
use crate::editor_theme::Theme;
use crate::model::{Block, BlockKind, BlockId, SheetBlock, SheetCell};
use crate::ui::TipExt;
use leaf_sheet::{Cell, Pos, SheetData, SheetEvent, SheetPreview, SheetPreviewData, SheetState};

/// Height of the thumbnail in the page.
pub const SHEET_PREVIEW_H: f32 = 260.;

/// A picture's extension from its bytes, among the formats quiet-md stores (jpeg, png, gif, webp,
/// bmp); None for anything else.
fn sheet_image_ext(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") { Some("png") }
    else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) { Some("jpg") }
    else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") { Some("gif") }
    else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" { Some("webp") }
    else if bytes.starts_with(b"BM") { Some("bmp") }
    else { None }
}

struct OpenSheet {
    id: BlockId,
    state: Entity<SheetState>,
    /// The snapshot the block and the sheet state last agreed on.
    synced: SheetBlock,
    _sub: Subscription,
}

/// The open sheet (if one is being edited) and the cached static previews.
#[derive(Default)]
pub struct SheetUi {
    open: Option<OpenSheet>,
    /// The open sheet has written a change back; later ones join its undo step.
    saved_once: bool,
    /// Thumbnails by block: its snapshot and the painted data; rebuilt when the block changes.
    thumbs: RefCell<HashMap<BlockId, (SheetBlock, Rc<SheetPreviewData>)>>,
}

/// Convert a `leaf-sheet` sheet into the document snapshot.
pub fn snapshot(sheet: &SheetData) -> SheetBlock {
    let cells = sheet
        .cells()
        .iter()
        .map(|(p, c)| SheetCell {
            col: p.col,
            row: p.row,
            input: c.input.to_string(),
            style: (c.style != leaf_sheet::Style::default())
                .then(|| serde_json::to_value(c.style).ok())
                .flatten(),
            image: c.image.as_ref().map(|s| s.to_string()),
        })
        .collect();
    let widths = sheet.widths().iter().map(|(c, w)| (*c, *w)).collect();
    SheetBlock { cols: sheet.cols(), rows: sheet.rows(), header: sheet.header, widths, cells }
}

/// Convert a document snapshot into a `leaf-sheet` sheet.
pub fn sheet_data(block: &SheetBlock) -> SheetData {
    let mut sheet = SheetData::default();
    sheet.header = block.header;
    for (col, width) in &block.widths {
        sheet.set_width(*col, *width);
    }
    for cell in &block.cells {
        let style = cell
            .style
            .as_ref()
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        sheet.put(
            Pos::new(cell.col, cell.row),
            Cell { input: cell.input.as_str().into(), style, image: cell.image.as_deref().map(Into::into) },
        );
    }
    // A snapshot keeps its grid size (the default is 26 × 200, larger than some sheets): restore it.
    sheet.set_size(block.cols, block.rows);
    sheet
}

impl Editor {
    /// Follow document changes while a sheet is open (undo, reload): push the
    /// block's new snapshot into the sheet state, or close when it is gone.
    pub(crate) fn sync_sheet_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut id) = self.sheets.open.as_ref().map(|o| o.id) else { return };
        if !matches!(self.core.block(id).map(|b| &b.kind), Some(BlockKind::Sheet(_))) {
            if self.sheet_file {
                // A standalone file after a version preview or a reload: its sheet is the first block.
                let Some(first) = self.core.doc.blocks.iter().find_map(|b| match &b.kind { BlockKind::Sheet(_) => Some(b.id), _ => None }) else {
                    self.close_sheet(window, cx);
                    return;
                };
                if let Some(o) = self.sheets.open.as_mut() { o.id = first; }
                id = first;
            } else {
                self.close_sheet(window, cx);
                return;
            }
        }
        let Some(BlockKind::Sheet(sh)) = self.core.block(id).map(|b| b.kind.clone()) else { self.close_sheet(window, cx); return };
        let Some(open) = self.sheets.open.as_ref() else { return };
        if sh != open.synced {
            let current = snapshot(open.state.read(cx).sheet());
            if current != sh {
                let data = sheet_data(&sh);
                let state = open.state.clone();
                state.update(cx, |s, cx| s.set_sheet(data, window, cx));
            }
            if let Some(o) = self.sheets.open.as_mut() {
                o.synced = sh;
            }
        }
    }

    /// Open the 电子表格 block `id` in the editing view.
    pub(super) fn open_sheet(&mut self, id: BlockId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(BlockKind::Sheet(sh)) = self.core.block(id).map(|b| b.kind.clone()) else { return };
        let data = sheet_data(&sh);
        // Pictures are quiet-md's assets: saved through `store_image_in` into the page's assets
        // folder (`Editor::files_dir`), named by their library path as an image block's `src` is,
        // and read back through the library (`image_path_in` for a relative path on disk).
        let root = crate::store::Store::active_dir();
        let dir = cx.try_global::<crate::shared_store::SharedStore>()
            .map_or_else(|| fdl_core::library_paths::assets_in(&root), |s| s.assets_path_for(&self.doc_id));
        let state = cx.new(|cx| {
            SheetState::with_sheet(data, window, cx).image_store(
                move |key: &str| {
                    let p = std::path::Path::new(key);
                    let path = if p.is_absolute() { p.to_path_buf() } else { fdl_core::library_paths::image_path_in(&root, key)? };
                    fdl_core::vfs::read(&path).ok()
                },
                move |bytes: &[u8], name: &str| {
                    let stem = std::path::Path::new(name).file_stem().and_then(|s| s.to_str()).filter(|s| !s.is_empty());
                    // macOS screenshots may only offer TIFF: stored as lossless PNG, as image blocks do.
                    let (owned, ext) = if bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*") {
                        let im = image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Tiff).decode().map_err(|_| "That file isn’t an image that can be read.".to_string())?;
                        let mut png = std::io::Cursor::new(Vec::new());
                        im.write_to(&mut png, image::ImageFormat::Png).map_err(|_| "That file isn’t an image that can be read.".to_string())?;
                        (Some(png.into_inner()), "png")
                    } else {
                        (None, sheet_image_ext(bytes).ok_or_else(|| "That file isn’t an image that can be read.".to_string())?)
                    };
                    let bytes = owned.as_deref().unwrap_or(bytes);
                    let path = crate::pictures::store_image_in(&dir, bytes, ext, stem).map_err(|e| e.to_string())?;
                    Ok(path.to_string_lossy().into_owned())
                },
            )
        });
        let sub = cx.subscribe_in(&state, window, move |this: &mut Editor, state, ev: &SheetEvent, window, cx| match ev {
            SheetEvent::Changed => {
                // The block the open sheet belongs to (a reload may have given it a new id).
                let Some(id) = this.sheets.open.as_ref().map(|o| o.id) else { return };
                let next = snapshot(state.read(cx).sheet());
                if this.core.set_sheet(id, next.clone(), this.sheets.saved_once) {
                    this.sheets.saved_once = true;
                    if let Some(o) = this.sheets.open.as_mut().filter(|o| o.id == id) {
                        o.synced = next;
                    }
                    this.changed_preserving_viewport(window, cx);
                }
            }
            // Esc with nothing left to cancel: back to the document (like a board's Close).
            SheetEvent::Close => this.close_sheet(window, cx),
        });
        self.sheets.saved_once = false;
        self.menu = None;
        self.slash = None;
        let focus = state.read(cx).focus().clone();
        window.focus(&focus, cx);
        self.sheets.open = Some(OpenSheet { id, state, synced: sh, _sub: sub });
        cx.notify();
    }

    /// Leave the sheet editing view, writing any pending edit back. Called by Esc
    /// (the sheet emits `SheetEvent::Close` once nothing is left to cancel) or by the host;
    /// a standalone file is left altogether.
    pub fn close_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = self.sheets.open.take() else { return };
        let next = snapshot(open.state.read(cx).sheet());
        if self.core.set_sheet(open.id, next, self.sheets.saved_once) {
            self.changed_preserving_viewport(window, cx);
        }
        self.sheets.saved_once = false;
        if self.sheet_file { cx.emit(EditorEvent::Leave); } else { window.focus(&self.focus, cx); }
        cx.notify();
    }

    /// A standalone 电子表格: its one sheet fills the pane at once.
    pub fn open_sheet_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.sheet_file || self.sheets.open.is_some() { return }
        if let Some(id) = self.core.doc.blocks.iter().find(|b| matches!(b.kind, BlockKind::Sheet(_))).map(|b| b.id) {
            self.open_sheet(id, window, cx);
        }
    }

    /// Whether a 电子表格 is open in the editing view.
    pub fn sheet_open(&self) -> bool {
        self.sheets.open.is_some()
    }

    /// The open sheet, filling the editor pane. Esc with nothing left to cancel returns
    /// to the page (closes it), or leaves a standalone file.
    pub(super) fn sheet_el(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> AnyElement {
        let Some(open) = self.sheets.open.as_ref() else { return div().into_any_element() };
        let state = open.state.clone();
        let sheet = leaf_sheet::Sheet::new(&state)
            .toolbar(true)
            .formula_bar(true)
            .scrollbars(true)
            .context_menu(true)
            .images(true)
            .lightbox(true);
        div().size_full().bg(Theme::bg_body()).child(sheet).into_any_element()
    }
}

impl R<'_> {
    pub(super) fn sheet_block(&self, b: &Block, sh: &SheetBlock, _env: Env, cx: &mut Context<Editor>) -> AnyElement {
        let _ = cx;
        let id = b.id;
        let data = {
            let mut cache = self.ed.sheets.thumbs.borrow_mut();
            let stale = cache.get(&id).is_none_or(|(s, _)| s != sh);
            if stale {
                cache.insert(id, (sh.clone(), Rc::new(SheetPreviewData::new(sheet_data(sh)))));
            }
            cache.get(&id).map(|(_, d)| d.clone()).unwrap()
        };
        let group = SharedString::from(format!("sheet-preview-{}", id.0));
        let edit_btn = Button::outline(("sheet-open", id.0))
            .sized(ButtonSize::Tool)
            .absolute()
            .top(px(10.))
            .right(px(10.))
            .invisible()
            .group_hover(group.clone(), |s| s.visible())
            .icon("table")
            .label(crate::l10n::label("编辑"))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |e, _, window, cx| e.open_sheet(id, window, cx)));
        div()
            .id(("sheet-block", id.0))
            .group(group)
            .relative()
            .w_full()
            .h(px(SHEET_PREVIEW_H))
            .rounded(px(8.))
            .border_1()
            .border_color(Theme::line_border())
            .bg(Theme::bg_body())
            .overflow_hidden()
            .cursor_pointer()
            .child(SheetPreview::new(&data))
            .child(edit_btn)
            .tip_above("双击打开电子表格", None)
            .on_click(cx.listener(move |e, ev: &ClickEvent, window, cx| {
                if ev.click_count() >= 2 { e.open_sheet(id, window, cx); }
            }))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{sheet_data, snapshot};
    use crate::editor::view::Editor;
    use crate::model::{Block, BlockKind, Document, RichText, SheetBlock, SheetCell};
    use gpui::{px, size, AppContext, TestAppContext};
    use leaf_sheet::Pos;

    /// A grid unlike the component's 26 × 200 default, ending in empty rows and columns.
    fn sample() -> SheetBlock {
        SheetBlock {
            cols: 12,
            rows: 40,
            header: true,
            widths: vec![(0, 140.0)],
            cells: vec![
                SheetCell { col: 0, row: 0, input: "Item".into(), style: None, image: None },
                SheetCell { col: 0, row: 1, input: "Apples".into(), style: None, image: None },
                SheetCell { col: 1, row: 0, input: "Qty".into(), style: None, image: None },
                SheetCell { col: 1, row: 1, input: "3".into(), style: None, image: None },
                SheetCell { col: 1, row: 2, input: "=B2+2".into(), style: None, image: None },
            ],
        }
    }

    #[test]
    fn snapshot_round_trips_through_leaf_sheet() {
        let block = sample();
        assert_ne!((block.cols, block.rows), (26, 200), "a size unlike the component's default");
        let data = sheet_data(&block);
        assert!(data.header);
        assert_eq!((data.cols(), data.rows()), (block.cols, block.rows), "the saved size is restored, not the default");
        assert_eq!(data.input(Pos::new(1, 2)), "=B2+2");
        assert_eq!(data.width(0), 140.0);
        assert_eq!(snapshot(&data), block, "trailing empty rows and columns stay");
        // A block without a size (an older or hand-written snapshot) keeps the component's default.
        let bare = SheetBlock { cols: 0, rows: 0, ..sample() };
        assert_eq!((snapshot(&sheet_data(&bare)).cols, snapshot(&sheet_data(&bare)).rows), (26, 200));
        // Cells beyond the saved size keep their room.
        let tight = SheetBlock { cols: 4, rows: 4, cells: vec![SheetCell { col: 9, row: 24, input: "x".into(), style: None, image: None }], ..Default::default() };
        let back = snapshot(&sheet_data(&tight));
        assert!(back.cols >= 10 && back.rows >= 25, "{} × {}", back.cols, back.rows);
    }

    #[gpui::test]
    fn a_sheet_file_opens_and_edits(cx: &mut TestAppContext) {
        let doc = fdl_core::sheet::parse_file(&serde_json::to_string(&sample()).unwrap(), "预算").unwrap();
        let (editor, mut vcx) = crate::design::kit::test_window(cx, move |window, cx| cx.new(|cx| {
            let mut e = Editor::new(doc, 0, None, window, cx);
            e.sheet_file = true;
            e
        }));
        vcx.simulate_resize(size(px(1000.), px(800.)));
        vcx.update(|window, cx| editor.update(cx, |e, cx| e.open_sheet_file(window, cx)));
        vcx.run_until_parked();
        // Before the first frame the visible band already covers the grid, not just its background.
        let band = editor.read_with(&vcx, |e, _| e.sheets.open.as_ref().map(|o| o.state.read_with(&vcx, |s, _| s.band)));
        assert!(band.is_some_and(|b| b.cols.1 > 1 && b.rows.1 > 1), "the first frame draws the grid: {band:?}");
        vcx.update(|window, cx| { window.refresh(); let a = window.draw(cx); a.clear(cx); });
        assert!(editor.read_with(&vcx, |e, _| e.sheet_open()), "the standalone sheet opens at once");
        let sheet = editor.read_with(&vcx, |e, _| e.sheets.open.as_ref().map(|o| o.state.clone())).expect("sheet open");
        vcx.update(|window, cx| { sheet.update(cx, |s, cx| { s.command("bold", window, cx); }); });
        vcx.run_until_parked();
        vcx.update(|window, cx| { window.refresh(); let a = window.draw(cx); a.clear(cx); });
        let id = editor.read_with(&vcx, |e, _| e.core.doc.blocks[0].id);
        let stored = editor.read_with(&vcx, |e, _| match &e.core.block(id).unwrap().kind { BlockKind::Sheet(sh) => sh.clone(), _ => panic!("not a sheet") });
        assert!(stored.cells.iter().any(|c| c.col == 0 && c.row == 0 && c.style.is_some()), "the edit reaches the block: {stored:?}");
        assert_eq!((stored.cols, stored.rows), (12, 40), "editing a cell keeps the grid's size");
        // Saved and reopened, the file still has its size and its edit.
        let doc = editor.read_with(&vcx, |e, _| e.core.doc.clone());
        let back = fdl_core::sheet::parse_file(&fdl_core::sheet::write_file(&doc), "预算").unwrap();
        let BlockKind::Sheet(back) = &back.blocks[0].kind else { panic!("not a sheet") };
        assert_eq!((back.cols, back.rows), (stored.cols, stored.rows));
        assert_eq!(back, &stored);
        // Esc closes the editing view (a standalone file then leaves, as a board or table file does).
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert!(!editor.read_with(&vcx, |e, _| e.sheet_open()));
    }

    #[gpui::test]
    fn dragging_the_scrollbar_brings_the_cells_into_view(cx: &mut TestAppContext) {
        let mut block = sample();
        block.rows = 120;
        block.cells.push(SheetCell { col: 0, row: 100, input: "far".into(), style: None, image: None });
        let doc = fdl_core::sheet::parse_file(&serde_json::to_string(&block).unwrap(), "预算").unwrap();
        let (editor, mut vcx) = crate::design::kit::test_window(cx, move |window, cx| cx.new(|cx| {
            let mut e = Editor::new(doc, 0, None, window, cx);
            e.sheet_file = true;
            e
        }));
        vcx.simulate_resize(size(px(1000.), px(800.)));
        vcx.update(|window, cx| editor.update(cx, |e, cx| e.open_sheet_file(window, cx)));
        vcx.run_until_parked();
        vcx.update(|window, cx| { window.refresh(); let a = window.draw(cx); a.clear(cx); });
        let sheet = editor.read_with(&vcx, |e, _| e.sheets.open.as_ref().map(|o| o.state.clone())).expect("sheet open");
        let before = sheet.read_with(&vcx, |s, _| s.band);
        assert!(before.rows.1 < 50, "starts at the top: {before:?}");
        // A scrollbar drag sets the shared offset and notifies the sheet; the next render reads it.
        vcx.update(|_, cx| sheet.update(cx, |s, cx| {
            let [x, _, w, h] = s.scrollbar.get();
            s.scrollbar.set([x, 100.0 * 24.0, w, h]);
            s.sync_scrollbar();
            cx.notify();
        }));
        vcx.run_until_parked();
        vcx.update(|window, cx| { window.refresh(); let a = window.draw(cx); a.clear(cx); });
        let (scroll, band) = sheet.read_with(&vcx, |s, _| (s.scroll, s.band));
        assert!(scroll[1] > 0.0, "scrolled down: {scroll:?}");
        assert!(band.rows.0 > before.rows.0 && band.rows.0 <= 100 && band.rows.1 > 100, "the band follows the offset: {band:?}");
    }

    #[test]
    fn pictures_are_stored_by_quiet_mds_asset_formats() {
        assert_eq!(super::sheet_image_ext(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]), Some("png"));
        assert_eq!(super::sheet_image_ext(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("jpg"));
        assert_eq!(super::sheet_image_ext(b"GIF89a...."), Some("gif"));
        assert_eq!(super::sheet_image_ext(b"RIFF\0\0\0\0WEBPVP8 "), Some("webp"));
        assert_eq!(super::sheet_image_ext(b"BM......"), Some("bmp"));
        assert_eq!(super::sheet_image_ext(b"<svg></svg>"), None);
    }

    #[gpui::test]
    fn a_sheet_picture_loads_from_its_library_path(cx: &mut TestAppContext) {
        // A 1×1 PNG.
        const PNG: &[u8] = &[137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 4, 0, 0, 0, 181, 28, 12, 2, 0, 0, 0, 11, 73, 68, 65, 84, 120, 218, 99, 100, 248, 15, 0, 1, 5, 1, 1, 39, 24, 227, 102, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130];
        let dir = fdl_core::vfs::temp_dir().join(format!("quiet-sheet-pic-{}", uuid::Uuid::new_v4()));
        fdl_core::vfs::create_dir_all(&dir).unwrap();
        let file = dir.join("dot.png");
        fdl_core::vfs::write(&file, PNG).unwrap();
        let mut block = sample();
        block.cells.push(SheetCell { col: 2, row: 0, input: "dot.png".into(), style: None, image: Some(file.to_string_lossy().into_owned()) });
        let doc = fdl_core::sheet::parse_file(&serde_json::to_string(&block).unwrap(), "图").unwrap();
        let (editor, mut vcx) = crate::design::kit::test_window(cx, move |window, cx| cx.new(|cx| {
            let mut e = Editor::new(doc, 0, None, window, cx);
            e.sheet_file = true;
            e
        }));
        vcx.simulate_resize(size(px(1000.), px(800.)));
        vcx.update(|window, cx| editor.update(cx, |e, cx| e.open_sheet_file(window, cx)));
        vcx.run_until_parked();
        let sheet = editor.read_with(&vcx, |e, _| e.sheets.open.as_ref().map(|o| o.state.clone())).expect("sheet open");
        let key = file.to_string_lossy().into_owned();
        let loaded = sheet.read_with(&vcx, |s, _| s.picture(&key).map(|p| p.bytes.clone()));
        assert_eq!(loaded.as_deref(), Some(PNG), "the picture is read from the path the cell names");
        let _ = fdl_core::vfs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn deleting_a_row_shrinks_the_sheet_file(cx: &mut TestAppContext) {
        let doc = fdl_core::sheet::parse_file(&serde_json::to_string(&sample()).unwrap(), "预算").unwrap();
        let (editor, mut vcx) = crate::design::kit::test_window(cx, move |window, cx| cx.new(|cx| {
            let mut e = Editor::new(doc, 0, None, window, cx);
            e.sheet_file = true;
            e
        }));
        vcx.simulate_resize(size(px(1000.), px(800.)));
        vcx.update(|window, cx| editor.update(cx, |e, cx| e.open_sheet_file(window, cx)));
        vcx.run_until_parked();
        let sheet = editor.read_with(&vcx, |e, _| e.sheets.open.as_ref().map(|o| o.state.clone())).expect("sheet open");
        // 删除行 on the third row: the grid loses the row instead of staying at its default 200.
        vcx.update(|window, cx| sheet.update(cx, |s, cx| {
            s.select(Pos::new(0, 2), Pos::new(0, 2));
            assert!(s.command("delete-rows", window, cx));
        }));
        vcx.run_until_parked();
        vcx.update(|window, cx| { window.refresh(); let a = window.draw(cx); a.clear(cx); });
        // A paste at the grid's last row fills that cell without changing the grid's size.
        vcx.update(|window, cx| sheet.update(cx, |s, cx| {
            s.select(Pos::new(0, 38), Pos::new(0, 38));
            s.paste("9", window, cx);
            cx.notify();
        }));
        vcx.run_until_parked();
        vcx.update(|window, cx| { window.refresh(); let a = window.draw(cx); a.clear(cx); });
        let doc = editor.read_with(&vcx, |e, _| e.core.doc.clone());
        let BlockKind::Sheet(stored) = &doc.blocks[0].kind else { panic!("not a sheet") };
        assert_eq!((stored.cols, stored.rows), (12, 39), "the row is gone from the grid's size, and the paste kept it");
        assert!(stored.cells.iter().any(|c| c.col == 0 && c.row == 38 && c.input == "9"), "the paste landed");
        let back = fdl_core::sheet::parse_file(&fdl_core::sheet::write_file(&doc), "预算").unwrap();
        assert!(matches!(&back.blocks[0].kind, BlockKind::Sheet(sh) if (sh.cols, sh.rows) == (12, 39)), "saved and reopened, the smaller grid stays");
    }

    #[gpui::test]
    fn sheet_block_previews_and_edits_write_back(cx: &mut TestAppContext) {
        let block = Block::new(BlockKind::Sheet(sample()), RichText::default());
        let id = block.id;
        let doc = Document { title: RichText::plain("sheet"), blocks: vec![block], ..Default::default() };
        let (editor, mut vcx) = crate::design::kit::test_window(cx, move |window, cx| cx.new(|cx| Editor::new(doc, 0, None, window, cx)));
        vcx.simulate_resize(size(px(1000.), px(800.)));
        vcx.run_until_parked();
        vcx.update(|window, cx| { window.refresh(); let a = window.draw(cx); a.clear(cx); });
        // The page preview is a cached thumbnail, no SheetState is made yet.
        assert!(editor.read_with(&vcx, |e, _| e.sheets.thumbs.borrow().contains_key(&id)));
        assert!(!editor.read_with(&vcx, |e, _| e.sheet_open()));
        // Open the editing view (as clicking the thumbnail does).
        vcx.update(|window, cx| editor.update(cx, |e, cx| e.open_sheet(id, window, cx)));
        vcx.run_until_parked();
        vcx.update(|window, cx| { window.refresh(); let a = window.draw(cx); a.clear(cx); });
        let sheet = editor.read_with(&vcx, |e, _| e.sheets.open.as_ref().map(|o| o.state.clone())).expect("sheet open");
        // Edit in the sheet: bold cell A1. The sheet marks itself dirty and its next render emits Changed.
        vcx.update(|window, cx| { sheet.update(cx, |s, cx| { s.command("bold", window, cx); }); });
        vcx.run_until_parked();
        vcx.update(|window, cx| { window.refresh(); let a = window.draw(cx); a.clear(cx); });
        vcx.run_until_parked();
        let stored = editor.read_with(&vcx, |e, _| match &e.core.block(id).unwrap().kind { BlockKind::Sheet(sh) => sh.clone(), _ => panic!("not a sheet") });
        let bold = stored.cells.iter().find(|c| c.col == 0 && c.row == 0).and_then(|c| c.style.clone()).and_then(|v| v.get("bold").and_then(|b| b.as_bool())).unwrap_or(false);
        assert!(bold, "the sheet edit reaches the document block: {stored:?}");
        assert_eq!((stored.cols, stored.rows), (12, 40), "an inline sheet keeps its size through an edit");
        let doc = editor.read_with(&vcx, |e, _| e.core.doc.clone());
        let back = fdl_core::docxml::parse(&fdl_core::docxml::serialize(&doc)).unwrap();
        assert!(matches!(&back.blocks[0].kind, BlockKind::Sheet(sh) if (sh.cols, sh.rows) == (12, 40) && *sh == stored));
        // Esc with nothing left to cancel closes the editing view and comes back to the page.
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| { window.refresh(); let a = window.draw(cx); a.clear(cx); });
        assert!(!editor.read_with(&vcx, |e, _| e.sheet_open()));
    }
}
