//! Office Open XML previews (`.docx`, `.xlsx`, `.pptx`) for the preview pane and Quick Look.
//!
//! Parsing is Arke's own (`arke_core::office`, zip + XML) and runs on the preview thread; Office,
//! COM and shell preview handlers are never involved, so no third-party code runs in Arke's
//! process. Documents show their text with basic structure, workbooks one sheet as a grid (Quick
//! Look has sheet tabs; other sheets load on demand), presentations their slides as text cards:
//! scrolled through in the pane (the embedded thumbnail standing in for the first), turned with
//! the PDF page keys in Quick Look. Arke has no slide renderer; the thumbnail is the only picture.
//!
//! The old binary formats (`.doc`, `.xls`, `.ppt`) are deliberately not parsed: OLE binary
//! formats are large to support for little gain, so they keep the kind icon like other files.

use std::path::Path;
use std::sync::Arc;

use arke_core::office::{
    self, Block, Document, OfficeError, OfficeKind, Presentation, Slide, Span, Workbook,
    column_name,
};
use arke_core::{Entry, Fs};
use gpui::{
    AnyElement, Bounds, ClickEvent, Context, FontStyle, FontWeight, HighlightStyle, ObjectFit,
    Pixels, Point, RenderImage, SharedString, div, img, point, prelude::*, px,
};
use rust_i18n::t;

use super::super::{AppEvent, kind_icon, spawn_thread};
use super::pane::{PANE_IMAGE_RATIO, PreviewPane};
use super::quick_look::{pdf_pad, pdf_pad_bottom};
use super::select::{TextSelect, text_piece};
use super::zoom::fit_rect;
use super::{IMAGE_SIDE, PageTurn, PreviewBody, PreviewData};
use crate::a11y::A11yExt as _;
use crate::theme::{self, UiFont as _};

/// Height of a sheet row and of the column letters
fn row_cell_h() -> gpui::Pixels {
    theme::s_24()
}
/// Narrowest and widest sheet column (logical pixels at 12 px text)
const COL_MIN: f32 = 44.;
const COL_MAX: f32 = 240.;
/// Narrowest and widest a column the sheet sets the width of gets (logical pixels at 12 px text):
/// a hairline column stays a hairline, but not past the pane.
const SET_COL_MIN: f32 = 8.;
const SET_COL_MAX: f32 = 600.;
/// Shortest and tallest a row the sheet sets the height of gets.
const SET_ROW_MIN: f32 = 12.;
const SET_ROW_MAX: f32 = 200.;

/// A workbook on screen: one sheet's cells, its column widths and row heights, and a sheet being
/// loaded.
pub(crate) struct WorkbookView {
    pub(crate) book: Arc<Workbook>,
    /// Column widths at 12 px text
    widths: Arc<Vec<f32>>,
    /// Row heights at 12 px text; `None` when the sheet sets none (every row is one height)
    heights: Option<Arc<Vec<f32>>>,
    /// Sheet being read to replace this one
    pub(crate) pending: Option<usize>,
}

impl WorkbookView {
    pub(super) fn new(book: Workbook) -> Self {
        let widths = column_widths(&book);
        let heights = row_heights(&book).map(Arc::new);
        Self {
            book: Arc::new(book),
            widths: Arc::new(widths),
            heights,
            pending: None,
        }
    }
}

/// Logical pixels of a column width the sheet sets (hundredths of a character; a character is
/// 7 px at 12 px text, as in Excel's own measure).
fn set_width_px(hundredths: u32) -> f32 {
    (hundredths as f32 / 100. * 7.).clamp(SET_COL_MIN, SET_COL_MAX)
}

/// Logical pixels of a row height the sheet sets (hundredths of a point, 96 dpi).
fn set_height_px(hundredths: u32) -> f32 {
    (hundredths as f32 / 100. * 96. / 72.).clamp(SET_ROW_MIN, SET_ROW_MAX)
}

/// Row heights the sheet sets (the default for rows it sets none for); `None` when it sets
/// none at all.
fn row_heights(book: &Workbook) -> Option<Vec<f32>> {
    let sheet = &book.sheet;
    sheet.row_height(0)?;
    Some(
        (0..sheet.rows.len())
            .map(|r| set_height_px(sheet.row_height(r).unwrap_or(0)))
            .collect(),
    )
}

/// A presentation on screen: the slides, the thumbnail for the pane, and the slide Quick Look
/// shows.
pub(crate) struct SlidesView {
    pub(crate) deck: Arc<Presentation>,
    thumb: Option<Arc<RenderImage>>,
    pub(crate) page: usize,
}

impl SlidesView {
    pub(super) fn new(deck: Presentation, thumb: Option<Arc<RenderImage>>) -> Self {
        Self {
            deck: Arc::new(deck),
            thumb,
            page: 0,
        }
    }

    /// Whether the embedded thumbnail decoded: the pane shows it for a single slide instead of
    /// the slide's text.
    pub(crate) const fn has_thumb(&self) -> bool {
        self.thumb.is_some()
    }

    /// Drops the thumbnail from the GPU atlas.
    pub(super) fn drop_thumb(self, cx: &mut gpui::App) {
        if let Some(image) = self.thumb {
            crate::media::drop_image_later(image, cx);
        }
    }
}

/// Estimated width of text at 12 px (CJK and other wide characters count double).
fn text_width(text: &str) -> f32 {
    text.chars()
        .take(64)
        .map(|c| if u32::from(c) >= 0x2E80 { 12. } else { 7. })
        .sum()
}

/// Column widths: the sheet's own, or from the widest cell of each column when it sets none.
fn column_widths(book: &Workbook) -> Vec<f32> {
    let sheet = &book.sheet;
    (0..sheet.columns())
        .map(|c| {
            if let Some(set) = sheet.col_width(c) {
                return set_width_px(set);
            }
            let widest = sheet
                .rows
                .iter()
                .filter_map(|row| row.get(c))
                .map(|cell| text_width(&cell.text))
                .fold(0., f32::max);
            (widest + 14.).clamp(COL_MIN, COL_MAX)
        })
        .collect()
}

/// Reads an Office file on a background thread (`sheet` picks a workbook's sheet).
pub(super) fn load_office(
    fs: &dyn Fs,
    path: &Path,
    size: u64,
    kind: OfficeKind,
    sheet: usize,
) -> PreviewData {
    if size > office::MAX_FILE {
        return PreviewData::Unreadable(t!("preview.office_too_large").into_owned());
    }
    let Ok(reader) = fs.open(path) else {
        return PreviewData::Nothing;
    };
    let read = match kind {
        OfficeKind::Document => office::read_document(reader).map(PreviewData::Document),
        OfficeKind::Workbook => office::read_workbook(reader, sheet).map(PreviewData::Workbook),
        OfficeKind::Presentation => office::read_presentation(reader).map(|mut deck| {
            // A thumbnail that doesn't decode (some tools write WMF) just isn't shown.
            let thumb = deck
                .thumbnail
                .take()
                .and_then(|bytes| arke_core::thumbs::decode_photo(&bytes, IMAGE_SIDE).ok())
                .and_then(|photo| crate::media::to_render_image(photo.image));
            PreviewData::Slides { deck, thumb }
        }),
    };
    read.unwrap_or_else(|e| {
        log::info!("office preview of {} failed: {e}", path.display());
        PreviewData::Unreadable(
            match e {
                OfficeError::Protected => t!("preview.office_protected"),
                OfficeError::TooLarge => t!("preview.office_too_large"),
                OfficeError::Malformed | OfficeError::Io(_) => t!("preview.office_unreadable"),
            }
            .into_owned(),
        )
    })
}

/// Documents, workbooks and presentations (their slide list) get a page-shaped frame in the
/// pane, like PDFs.
pub(super) fn page_shaped(entry: &Entry) -> bool {
    office::office_kind(&entry.name).is_some()
}

/// Extra detail rows: sheet and slide counts.
pub(super) fn details(body: &PreviewBody) -> Option<(String, String)> {
    match body {
        PreviewBody::Workbook(view) => Some((
            t!("preview.sheets").into_owned(),
            arke_core::format::format_count(view.book.names.len()),
        )),
        PreviewBody::Slides(view) => Some((
            t!("preview.slides").into_owned(),
            arke_core::format::format_count(view.deck.count),
        )),
        _ => None,
    }
}

impl PreviewPane {
    /// A sheet read for the workbook on screen (a click on a sheet tab). Returns `data` when it
    /// was something else.
    pub(super) fn handle_sheet(
        &mut self,
        data: PreviewData,
        cx: &mut Context<Self>,
    ) -> Option<PreviewData> {
        let Some(preview) = self.preview.as_mut() else {
            return Some(data);
        };
        let PreviewBody::Workbook(view) = &mut preview.body else {
            return Some(data);
        };
        if view.pending.is_none() {
            return Some(data);
        }
        match data {
            PreviewData::Workbook(book) => {
                *view = WorkbookView::new(book);
                self.previewer.scroll.set_offset(point(px(0.), px(0.)));
                self.previewer.look_scroll.set_offset(point(px(0.), px(0.)));
            }
            // A sheet that failed to read: stay on the current one.
            _ => view.pending = None,
        }
        cx.notify();
        None
    }

    /// Shows sheet `index` of the workbook on screen, read in the background while the current
    /// one stays up.
    pub(crate) fn select_sheet(&mut self, index: usize, cx: &mut Context<Self>) {
        let generation = self.previewer.generation;
        let Some(preview) = self.preview.as_mut() else {
            return;
        };
        let PreviewBody::Workbook(view) = &mut preview.body else {
            return;
        };
        if view.pending.unwrap_or(view.book.index) == index {
            return;
        }
        view.pending = Some(index);
        let (path, size) = (preview.path.clone(), preview.entry.size);
        let fs = Arc::clone(&self.services.fs);
        let tx = self.events_tx.clone();
        spawn_thread("preview-sheet", move || {
            let data = load_office(fs.as_ref(), &path, size, OfficeKind::Workbook, index);
            let _ = tx.send(AppEvent::Preview { generation, data });
        });
        cx.notify();
    }

    /// Page keys on a presentation in Quick Look: `None` when it isn't one.
    pub(super) fn turn_slide(&mut self, turn: PageTurn, cx: &mut Context<Self>) -> Option<bool> {
        let Some(PreviewBody::Slides(view)) = self.preview.as_mut().map(|p| &mut p.body) else {
            return None;
        };
        let pages = u32::try_from(view.deck.slides.len()).unwrap_or(u32::MAX);
        if pages < 2 {
            return Some(false);
        }
        let page = u32::try_from(view.page).unwrap_or(0);
        if let Some(next) = super::turned(page, pages, turn) {
            view.page = next as usize;
            self.previewer.look_scroll.set_offset(point(px(0.), px(0.)));
            cx.notify();
        }
        Some(true)
    }

    /// Quick Look on a workbook: the grid, with sheet tabs below when there are several.
    pub(super) fn workbook_look(&self, view: &WorkbookView, cx: &mut Context<Self>) -> AnyElement {
        let grid = sheet_grid_at(
            view,
            Some(self.doc_zoom()),
            &self.previewer.look_scroll,
            Some((
                std::rc::Rc::clone(&self.previewer.look_scrollbar),
                std::rc::Rc::clone(&self.previewer.look_hscrollbar),
            )),
        );
        if view.book.names.len() < 2 {
            return grid;
        }
        let active = view.pending.unwrap_or(view.book.index);
        let tabs = div()
            .id("sheet-tabs")
            .flex_none()
            .flex()
            .items_center()
            .gap(theme::s_4())
            .overflow_x_scroll()
            .children(view.book.names.iter().enumerate().map(|(ix, name)| {
                div()
                    .id(("sheet-tab", ix))
                    .h(theme::h_ctl_sm())
                    .px(theme::s_12())
                    .flex()
                    .flex_none()
                    .items_center()
                    .rounded(theme::r_4())
                    .text_size(theme::fs_12())
                    .whitespace_nowrap()
                    .a11y_toggle(SharedString::from(name.clone()), ix == active)
                    .when(ix == active, |d| {
                        d.bg(theme::wash_strong()).text_color(theme::text())
                    })
                    .when(ix != active, |d| {
                        d.cursor_pointer()
                            .text_color(theme::text_muted())
                            .hover(|s| s.bg(theme::wash()))
                    })
                    .child(SharedString::from(name.clone()))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.select_sheet(ix, cx);
                    }))
            }));
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(theme::s_8())
            .child(div().flex_1().min_h_0().child(grid))
            .child(tabs)
            .into_any_element()
    }

    /// Quick Look on a presentation: one slide as a text card on the stage, with the floating
    /// "Slide N of M" pill below like a PDF's pages.
    pub(super) fn slides_look(&self, view: &SlidesView, cx: &mut Context<Self>) -> AnyElement {
        let fit = fit_rect(Bounds::new(Point::default(), self.look_page_area()), 16, 9);
        let pages = view.deck.slides.len();
        let page = view.page.min(pages.saturating_sub(1));
        let card = slide_card_at(
            view.deck.slides.get(page),
            Some(fit.size),
            true,
            self.doc_zoom(),
            &self.previewer.look_scroll,
            &self.previewer.look_select,
        );
        // Zoomed text can outgrow the card, which then scrolls.
        let card = div()
            .relative()
            .flex_none()
            .w(fit.size.width)
            .h(fit.size.height)
            .child(card)
            .child(crate::scrollbar::scrollbar(
                self.previewer.look_scroll.clone(),
                std::rc::Rc::clone(&self.previewer.look_scrollbar),
            ));
        div()
            .size_full()
            .pt(pdf_pad())
            .px(pdf_pad())
            .pb(pdf_pad_bottom())
            .flex()
            .items_center()
            .justify_center()
            .child(card)
            .when(pages > 1, |d| {
                d.child(Self::page_pill(
                    t!(
                        "preview.slide_of",
                        page = arke_core::format::format_count(page + 1),
                        pages = arke_core::format::format_count(pages)
                    )
                    .into_owned(),
                    (page > 0, page + 1 < pages),
                    [
                        ("ql-prev-slide", t!("preview.prev_slide").into_owned()),
                        ("ql-next-slide", t!("preview.next_slide").into_owned()),
                    ],
                    cx,
                ))
            })
            .into_any_element()
    }
}

// ───────────────────────── Documents ─────────────────────────

/// A document's blocks, scrollable like the Markdown preview (a reading column in Quick Look),
/// their text selectable on `select`'s surface.
pub(super) fn document_body(
    doc: &Document,
    large: bool,
    scroll: &gpui::ScrollHandle,
    select: &TextSelect,
) -> AnyElement {
    document_at(doc, large.then_some(1.), scroll, select)
}

/// [`document_body`]; `zoom` is Quick Look's text scale (`None` in the pane).
pub(super) fn document_at(
    doc: &Document,
    zoom: Option<f32>,
    scroll: &gpui::ScrollHandle,
    select: &TextSelect,
) -> AnyElement {
    let large = zoom.is_some();
    let zoom = zoom.unwrap_or(1.);
    div()
        .id("preview-document")
        .size_full()
        .overflow_y_scroll()
        .track_scroll(scroll)
        // Quick Look reads like the Markdown page: a sheet on the stage.
        .when(large, |d| d.p(theme::s_24()))
        .when(!large, |d| d.p(theme::s_12()).map(theme::preview_sheet))
        .child(
            div().w_full().flex().justify_center().child(
                div()
                    .w_full()
                    // Zoomed text keeps as many words per line, up to the stage's width.
                    .max_w(theme::read_w() * zoom)
                    .when(large, |d| {
                        d.px(theme::s_32())
                            .py(theme::s_24())
                            .map(theme::preview_sheet)
                            .rounded(theme::r_12())
                    })
                    .child(document_view(doc, large, zoom, select)),
            ),
        )
        .into_any_element()
}

fn document_view(doc: &Document, large: bool, zoom: f32, select: &TextSelect) -> AnyElement {
    let body = if large {
        theme::fs_15()
    } else {
        theme::fs_13()
    } * zoom;
    let small = theme::fs_12() * zoom;
    let blocks = doc.blocks.iter().map(|block| match block {
        Block::Heading { level, spans } => div()
            .mt(theme::s_4())
            .text_size(match level {
                1 => theme::fs_20() * zoom,
                2 => theme::fs_15() * zoom,
                _ => body,
            })
            .font_weight(theme::FW_STRONG)
            .child(rich(spans, select))
            .into_any_element(),
        Block::Paragraph(spans) if spans.is_empty() => div().h(theme::s_4()).into_any_element(),
        Block::Paragraph(spans) => div().child(rich(spans, select)).into_any_element(),
        Block::ListItem { depth, spans } => div()
            .flex()
            .gap(theme::s_6())
            .pl(theme::s_4() + theme::s_16() * f32::from(*depth))
            .child(
                div()
                    .flex_none()
                    .text_color(theme::text_subtle())
                    .child("•"),
            )
            .child(div().flex_1().min_w_0().child(rich(spans, select)))
            .into_any_element(),
        Block::Table(rows) => table_view(rows, small, select),
        Block::PageBreak => div()
            .my(theme::s_8())
            .h(px(1.))
            .bg(theme::line_strong())
            .into_any_element(),
        Block::Image => div()
            .flex()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::s_6())
                    .px(theme::s_8())
                    .py(theme::s_4())
                    .rounded(theme::r_4())
                    .bg(theme::wash_strong())
                    .text_size(small)
                    .text_color(theme::text_subtle())
                    .child(kind_icon(
                        arke_core::filetype::FileKind::Image,
                        crate::theme::scaled_px(14.),
                    ))
                    .child(t!("preview.office_image").into_owned()),
            )
            .into_any_element(),
    });
    div()
        .flex()
        .flex_col()
        .gap(theme::s_6())
        .ui_font()
        .text_size(body)
        .text_color(theme::text())
        .children(blocks)
        .when(doc.truncated, |d| d.child(truncated_note()))
        .into_any_element()
}

/// Text runs with their bold and italic ranges, a piece of the selectable text.
fn rich(spans: &[Span], select: &TextSelect) -> gpui::Div {
    let mut text = String::new();
    let mut marks = Vec::new();
    for span in spans {
        let start = text.len();
        text.push_str(&span.text);
        if span.bold || span.italic {
            marks.push((
                start..text.len(),
                HighlightStyle {
                    font_weight: span.bold.then_some(FontWeight::BOLD),
                    font_style: span.italic.then_some(FontStyle::Italic),
                    ..HighlightStyle::default()
                },
            ));
        }
    }
    text_piece(select, SharedString::from(text), marks)
}

/// A table as an even grid with hairlines; each cell's text is a piece of the selectable text.
fn table_view(rows: &[Vec<String>], text: Pixels, select: &TextSelect) -> AnyElement {
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0).max(1);
    div()
        .my(theme::s_4())
        .flex()
        .flex_col()
        .rounded(theme::r_4())
        .border_1()
        .border_color(theme::line())
        .text_size(text)
        .children(rows.iter().enumerate().map(|(r, row)| {
            div()
                .flex()
                .when(r > 0, |d| d.border_t_1().border_color(theme::line()))
                .children((0..cols).map(|c| {
                    div()
                        .flex_1()
                        .min_w_0()
                        .px(theme::s_6())
                        .py(theme::s_4())
                        .when(c > 0, |d| d.border_l_1().border_color(theme::line()))
                        .child(text_piece(
                            select,
                            SharedString::from(row.get(c).cloned().unwrap_or_default()),
                            Vec::new(),
                        ))
                }))
        }))
        .into_any_element()
}

fn truncated_note() -> AnyElement {
    div()
        .pt(theme::s_8())
        .text_size(theme::fs_12())
        .text_color(theme::text_subtle())
        .child(t!("preview.office_truncated").into_owned())
        .into_any_element()
}

// ───────────────────────── Sheets ─────────────────────────

/// The vertical and sideways scrollbar states of a sheet.
pub(super) type SheetBars = (
    crate::scrollbar::ScrollbarDrag,
    crate::scrollbar::ScrollbarDrag,
);

/// A sheet as a grid: column letters and row numbers stay in place while the cells scroll both
/// ways. Only the rows in view are built.
pub(super) fn sheet_grid(
    view: &WorkbookView,
    large: bool,
    scroll: &gpui::ScrollHandle,
    bars: Option<SheetBars>,
) -> AnyElement {
    sheet_grid_at(view, large.then_some(1.), scroll, bars)
}

/// [`sheet_grid`]; `zoom` is Quick Look's text scale (`None` in the pane). Rows and columns grow
/// with the text.
#[expect(
    clippy::too_many_lines,
    reason = "Header, gutter and cells share the same scroll math; split up they'd pass it all around"
)]
fn sheet_grid_at(
    view: &WorkbookView,
    zoom: Option<f32>,
    scroll: &gpui::ScrollHandle,
    bars: Option<SheetBars>,
) -> AnyElement {
    let large = zoom.is_some();
    let sheet = &view.book.sheet;
    if sheet.rows.is_empty() {
        return div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .rounded(theme::r_8())
            .bg(theme::wash())
            .text_size(theme::fs_12())
            .text_color(theme::text_subtle())
            .child(t!("preview.sheet_empty").into_owned())
            .into_any_element();
    }
    let zoom = zoom.unwrap_or(1.);
    // Quick Look's text is 13 px instead of 12.
    let scale = if large { 13. / 12. } else { 1. } * zoom;
    let cell_h = row_cell_h() * zoom;
    let widths: Vec<Pixels> = view.widths.iter().map(|w| px(w * scale)).collect();
    let total_w = widths.iter().fold(px(0.), |a, w| a + *w);
    let rows = sheet.rows.len();
    // Each row's height: the sheet's own, or one height for all when it sets none.
    let heights: Vec<Pixels> = view.heights.as_ref().map_or_else(
        || vec![cell_h; rows],
        |h| h.iter().map(|h| px(h * scale)).collect(),
    );
    // Where each row starts (and, last, where the sheet ends).
    let tops: Vec<Pixels> = std::iter::once(px(0.))
        .chain(heights.iter().scan(px(0.), |top, h| {
            *top += *h;
            Some(*top)
        }))
        .collect();
    let digits = rows.to_string().len();
    let num_w = px((8. * digits as f32 + 16.) * zoom);
    let offset = scroll.offset();
    let (off_x, off_y) = ((-offset.x).max(px(0.)), (-offset.y).max(px(0.)));
    let viewport = scroll.bounds().size.height;
    let first = tops
        .partition_point(|top| *top <= off_y)
        .saturating_sub(1)
        .min(rows);
    let visible_end = if viewport > px(0.) {
        // The rows starting above the viewport's bottom edge, and one more.
        tops.partition_point(|top| *top < off_y + viewport) + 1
    } else {
        first + 40
    };
    let last = visible_end.min(rows);
    let row_y = |r: usize| tops[r.min(rows)];
    let hairline = |d: gpui::Div| d.border_color(theme::line());

    let letters = div()
        .absolute()
        .top_0()
        .left(-off_x)
        .h_full()
        .flex()
        .children(widths.iter().enumerate().map(|(c, w)| {
            hairline(
                div()
                    .w(*w)
                    .h_full()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .border_r_1(),
            )
            .child(column_name(u32::try_from(c).unwrap_or(0)))
        }));
    let header = hairline(
        div()
            .h(cell_h)
            .flex_none()
            .flex()
            .bg(theme::wash())
            .border_b_1()
            .text_color(theme::text_subtle()),
    )
    .child(hairline(div().w(num_w).h_full().flex_none().border_r_1()))
    .child(
        div()
            .flex_1()
            .h_full()
            .relative()
            .overflow_hidden()
            .child(letters),
    );
    let numbers = div()
        .absolute()
        .left_0()
        .top(row_y(first) - off_y)
        .w_full()
        .flex()
        .flex_col()
        .children((first..last).map(|r| {
            hairline(
                div()
                    .h(heights[r])
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_end()
                    .pr(theme::s_6())
                    .border_b_1(),
            )
            .child((r + 1).to_string())
        }));
    let gutter = hairline(
        div()
            .w(num_w)
            .h_full()
            .flex_none()
            .relative()
            .overflow_hidden()
            .bg(theme::wash())
            .border_r_1()
            .text_color(theme::text_subtle()),
    )
    .child(numbers);
    let cells =
        div()
            .absolute()
            .left_0()
            .top(row_y(first))
            .flex()
            .flex_col()
            .children(sheet.rows[first..last].iter().enumerate().map(|(i, row)| {
                div().h(heights[first + i]).flex().flex_none().children(
                    widths.iter().enumerate().map(|(c, w)| {
                        let cell = row.get(c);
                        hairline(
                            div()
                                .w(*w)
                                .h_full()
                                .flex_none()
                                .flex()
                                .items_center()
                                .px(theme::s_6())
                                .border_r_1()
                                .border_b_1(),
                        )
                        .when(cell.is_some_and(|c| c.numeric), Styled::justify_end)
                        .when(cell.is_some_and(|c| c.bold), |d| {
                            d.font_weight(theme::FW_STRONG)
                        })
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .child(SharedString::from(cell.map_or_default(|c| c.text.clone()))),
                        )
                    }),
                )
            }));
    // Both axes scroll, so the plain wheel goes up and down and Shift+wheel (or a sideways swipe)
    // goes along the columns. The bars sit over the cells, not over the header or the note.
    let body = div()
        .flex_1()
        .min_w_0()
        .h_full()
        .relative()
        .child(
            div()
                .id("preview-sheet")
                .debug_selector(|| "preview-sheet".into())
                .size_full()
                .overflow_scroll()
                .track_scroll(scroll)
                .child(div().w(total_w).h(row_y(rows)).relative().child(cells)),
        )
        .when_some(bars, |d, (bar, hbar)| {
            d.child(crate::scrollbar::scrollbar(scroll.clone(), bar))
                .child(crate::scrollbar::hscrollbar(scroll.clone(), hbar))
        });
    let (rows_shown, cols_shown) = (
        arke_core::format::format_count(office::SHEET_ROWS as usize),
        arke_core::format::format_count(office::SHEET_COLS as usize),
    );
    let note = match (sheet.more_rows, sheet.more_cols) {
        (true, true) => Some(t!(
            "preview.sheet_partial",
            rows = rows_shown,
            cols = cols_shown
        )),
        (true, false) => Some(t!("preview.sheet_more_rows", rows = rows_shown)),
        (false, true) => Some(t!("preview.sheet_more_cols", cols = cols_shown)),
        (false, false) => sheet.truncated.then(|| t!("preview.office_truncated")),
    }
    .map(std::borrow::Cow::into_owned);
    hairline(
        div()
            .size_full()
            .flex()
            .flex_col()
            .rounded(theme::r_8())
            .border_1()
            .overflow_hidden()
            .ui_font()
            .text_size(
                if large {
                    theme::fs_13()
                } else {
                    theme::fs_12()
                } * zoom,
            )
            .text_color(theme::text()),
    )
    .child(header)
    .child(div().flex_1().min_h_0().flex().child(gutter).child(body))
    .children(note.map(|note| {
        hairline(
            div()
                .h(row_cell_h())
                .flex_none()
                .flex()
                .items_center()
                .px(theme::s_8())
                .border_t_1()
                .text_size(theme::fs_12())
                .text_color(theme::text_subtle())
                .child(div().truncate().child(note)),
        )
    }))
    .into_any_element()
}

// ───────────────────────── Slides ─────────────────────────

/// The pane: the embedded thumbnail, or the first slide's text without one (selectable on
/// `select`'s surface).
pub(super) fn slides_pane(view: &SlidesView, select: &TextSelect) -> AnyElement {
    match &view.thumb {
        Some(image) => img(Arc::clone(image))
            .size_full()
            .aspect_ratio(PANE_IMAGE_RATIO)
            .object_fit(ObjectFit::Contain)
            .rounded(theme::r_8())
            .into_any_element(),
        None => slide_card(
            view.deck.slides.first(),
            None,
            false,
            &gpui::ScrollHandle::new(),
            select,
        ),
    }
}

/// One slide as a card: the title and the text lines as bullets. `size` fixes the card's size
/// (Quick Look); without it the card fills its frame.
fn slide_card(
    slide: Option<&Slide>,
    size: Option<gpui::Size<Pixels>>,
    large: bool,
    scroll: &gpui::ScrollHandle,
    select: &TextSelect,
) -> AnyElement {
    slide_card_at(slide, size, large, 1., scroll, select)
}

/// [`slide_card`] with its text scaled by `zoom` (Quick Look's Ctrl+wheel); the card keeps its
/// size and scrolls when the text no longer fits.
fn slide_card_at(
    slide: Option<&Slide>,
    size: Option<gpui::Size<Pixels>>,
    large: bool,
    zoom: f32,
    scroll: &gpui::ScrollHandle,
    select: &TextSelect,
) -> AnyElement {
    let (title_size, line_size) = if large {
        (theme::fs_24() * zoom, theme::fs_15() * zoom)
    } else {
        (theme::fs_13(), theme::fs_11())
    };
    let indent = if large { theme::s_24() } else { theme::s_12() };
    let card = div()
        .id("slide-card")
        .flex_none()
        .flex()
        .flex_col()
        .gap(if large { theme::s_12() } else { theme::s_4() })
        .p(if large { theme::s_32() } else { theme::s_12() })
        .rounded(theme::r_8())
        .border_1()
        .border_color(theme::line())
        .bg(theme::card())
        .when(large, |d| d.shadow(theme::elev_float()))
        .overflow_y_scroll()
        .track_scroll(scroll)
        .ui_font()
        .text_color(theme::text());
    let card = match size {
        Some(size) => card.w(size.width).h(size.height),
        None => card.size_full(),
    };
    let Some(slide) = slide.filter(|s| !s.title.is_empty() || !s.lines.is_empty()) else {
        return card
            .items_center()
            .justify_center()
            .text_size(line_size)
            .text_color(theme::text_subtle())
            .child(t!("preview.slide_no_text").into_owned())
            .into_any_element();
    };
    card.when(!slide.title.is_empty(), |d| {
        d.child(
            div()
                .flex_none()
                .text_size(title_size)
                .font_weight(theme::FW_STRONG)
                .child(slide_text_piece(select, &slide.title)),
        )
    })
    .children(
        slide
            .lines
            .iter()
            .map(|(depth, text)| bullet(*depth, text, indent, line_size, select)),
    )
    .into_any_element()
}

/// A slide's title or line, a piece of the selectable text.
fn slide_text_piece(select: &TextSelect, text: &str) -> gpui::Div {
    text_piece(select, SharedString::from(text.to_owned()), Vec::new())
}

/// One of a slide's text lines, indented by its level.
fn bullet(depth: u8, text: &str, indent: Pixels, size: Pixels, select: &TextSelect) -> gpui::Div {
    div()
        .flex()
        .flex_none()
        .gap(theme::s_8())
        .pl(indent * f32::from(depth))
        .text_size(size)
        .text_color(theme::text_muted())
        .child(
            div()
                .flex_none()
                .text_color(theme::text_subtle())
                .child("•"),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(slide_text_piece(select, text)),
        )
}

/// The pane on a presentation with several slides: each slide under its number, the embedded
/// thumbnail as the first (it is a picture of it) and the others as text cards, `width` wide.
/// Text is all there is to show of the rest without a slide renderer; it can be selected on
/// `select`'s surface.
pub(super) fn slides_list(
    view: &SlidesView,
    width: Pixels,
    scroll: &gpui::ScrollHandle,
    select: &TextSelect,
) -> AnyElement {
    let slides = &view.deck.slides;
    let items = slides.iter().enumerate().map(|(ix, slide)| {
        let body = match &view.thumb {
            Some(image) if ix == 0 => {
                let size = image.size(0);
                let ratio = size.height.0 as f32 / size.width.0.max(1) as f32;
                div()
                    .w_full()
                    .h(width * ratio)
                    .rounded(theme::r_8())
                    .overflow_hidden()
                    .border_1()
                    .border_color(theme::line())
                    .child(img(Arc::clone(image)).size_full())
                    .into_any_element()
            }
            _ => slide_text(slide, select),
        };
        div()
            .flex()
            .flex_none()
            .flex_col()
            .gap(theme::s_4())
            .debug_selector(move || format!("pane-slide-{}", ix + 1))
            .child(
                div()
                    .text_size(theme::fs_11())
                    .text_color(theme::text_subtle())
                    .child(
                        t!(
                            "preview.slide_n",
                            n = arke_core::format::format_count(ix + 1)
                        )
                        .into_owned(),
                    ),
            )
            .child(body)
    });
    div()
        .id("pane-slides")
        .size_full()
        .flex()
        .flex_col()
        .gap(theme::s_12())
        .overflow_y_scroll()
        .track_scroll(scroll)
        .children(items)
        .when(view.deck.count > slides.len(), |d| {
            d.child(truncated_note())
        })
        .into_any_element()
}

/// A slide's text as a card in the pane's list, as tall as its text.
fn slide_text(slide: &Slide, select: &TextSelect) -> AnyElement {
    let card = div()
        .flex()
        .flex_none()
        .flex_col()
        .gap(theme::s_4())
        .p(theme::s_12())
        .rounded(theme::r_8())
        .border_1()
        .border_color(theme::line())
        .bg(theme::card())
        .ui_font()
        .text_color(theme::text());
    if slide.title.is_empty() && slide.lines.is_empty() {
        return card
            .text_size(theme::fs_11())
            .text_color(theme::text_subtle())
            .child(t!("preview.slide_no_text").into_owned())
            .into_any_element();
    }
    card.when(!slide.title.is_empty(), |d| {
        d.child(
            div()
                .text_size(theme::fs_13())
                .font_weight(theme::FW_STRONG)
                .child(slide_text_piece(select, &slide.title)),
        )
    })
    .children(
        slide
            .lines
            .iter()
            .map(|(depth, text)| bullet(*depth, text, theme::s_12(), theme::fs_11(), select)),
    )
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_fit_their_widest_cell() {
        let cell = |text: &str| office::Cell {
            text: text.to_owned(),
            numeric: false,
            bold: false,
        };
        let book = Workbook {
            names: vec!["S".into()],
            index: 0,
            sheet: office::Sheet {
                rows: vec![
                    vec![cell("a"), cell(&"x".repeat(200)), cell("名前の長い列")],
                    vec![cell("")],
                ],
                ..office::Sheet::default()
            },
        };
        let widths = column_widths(&book);
        assert_eq!(widths.len(), 3);
        assert!((widths[0] - COL_MIN).abs() < f32::EPSILON);
        assert!((widths[1] - COL_MAX).abs() < f32::EPSILON);
        // Six wide characters measure like twelve narrow ones.
        assert!(widths[2] > text_width("abcdefghijkl"));
    }

    /// #1402: a sheet's own widths and heights win over the text, with its defaults for the rest.
    #[test]
    fn the_sheets_own_sizes_are_used() {
        let cell = |text: &str| office::Cell {
            text: text.to_owned(),
            numeric: false,
            bold: false,
        };
        let mut book = Workbook {
            names: vec!["S".into()],
            index: 0,
            sheet: office::Sheet {
                rows: vec![
                    vec![cell(&"x".repeat(200)), cell("b")],
                    vec![cell("a"), cell("b")],
                ],
                ..office::Sheet::default()
            },
        };
        // Sets nothing: columns follow their text and rows share one height.
        assert!(row_heights(&book).is_none());
        assert!(column_widths(&book)[0] > COL_MIN);
        // The default column (9.14 characters) and a 30 pt first row.
        book.sheet.col_widths = vec![450];
        book.sheet.row_heights = vec![3000, 0];
        book.sheet.default_row_height = 1500;
        let widths = column_widths(&book);
        assert!((widths[0] - 4.5 * 7.).abs() < 0.01, "{widths:?}");
        assert!((widths[1] - 9.14 * 7.).abs() < 0.1, "{widths:?}");
        let heights = row_heights(&book).unwrap();
        assert!((heights[0] - 40.).abs() < 0.01, "{heights:?}");
        assert!((heights[1] - 20.).abs() < 0.01, "{heights:?}");
        // Extremes stay drawable.
        assert!((set_width_px(1) - SET_COL_MIN).abs() < f32::EPSILON);
        assert!((set_width_px(25_500) - SET_COL_MAX).abs() < f32::EPSILON);
        assert!((set_height_px(100) - SET_ROW_MIN).abs() < f32::EPSILON);
        assert!((set_height_px(40_900) - SET_ROW_MAX).abs() < f32::EPSILON);
    }
}
