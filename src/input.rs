// Native text editing adapted from GPUI's input example.
// Copyright 2022 - 2025 Zed Industries, Inc.
// SPDX-License-Identifier: Apache-2.0
// https://docs.rs/crate/gpui/0.2.2/source/examples/input.rs
// Lilt additions: multiline editing, bounded Unicode-safe input, scrolling and Linux shortcuts.
use std::ops::Range;

use gpui::{
    App, Bounds, ClipboardItem, ContentMask, Context, CursorStyle, ElementId, ElementInputHandler,
    Entity, EntityInputHandler, FocusHandle, Focusable, GlobalElementId, KeyBinding, LayoutId,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point,
    ScrollWheelEvent, ShapedLine, SharedString, Style, TextRun, UTF16Selection, UnderlineStyle,
    Window, actions, div, fill, hsla, point, prelude::*, px, relative, rgb, rgba, size,
};
use unicode_segmentation::*;

actions!(
    text_input,
    [
        Backspace,
        Delete,
        Left,
        Right,
        SelectLeft,
        SelectRight,
        SelectAll,
        Home,
        End,
        ShowCharacterPalette,
        Paste,
        Cut,
        Copy,
        Up,
        Down,
        SelectUp,
        SelectDown,
        Newline,
        Tab,
        DocumentHome,
        DocumentEnd,
    ]
);

const MAX_INPUT_BYTES: usize = 1_048_576;
const LINE_HEIGHT: f32 = 23.;
const MULTILINE_ROWS: usize = 6;

/// GPUI text editor with native IME, Unicode selection and clipboard support.
pub struct TextInput {
    focus_handle: FocusHandle,
    content: SharedString,
    placeholder: SharedString,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    last_layout: Vec<RenderedLine>,
    multiline: bool,
    first_visible_line: usize,
    horizontal_scroll: Pixels,
    reveal_cursor: bool,
    last_bounds: Option<Bounds<Pixels>>,
    is_selecting: bool,
}

impl TextInput {
    pub fn new(placeholder: &str, cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            content: "".into(),
            placeholder: placeholder.to_owned().into(),
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            last_layout: Vec::new(),
            last_bounds: None,
            is_selecting: false,
            multiline: false,
            first_visible_line: 0,
            horizontal_scroll: px(0.),
            reveal_cursor: true,
        }
    }

    pub fn multiline(mut self, multiline: bool) -> Self {
        self.multiline = multiline;
        self
    }

    pub fn value(&self) -> String {
        self.content.to_string()
    }

    pub fn set_value(&mut self, value: &str, cx: &mut Context<Self>) {
        let value = normalize_text(value, self.multiline);
        self.content = truncate_utf8(&value, MAX_INPUT_BYTES).to_owned().into();
        self.selected_range = self.content.len()..self.content.len();
        self.selection_reversed = false;
        self.marked_range = None;
        self.last_layout.clear();
        self.first_visible_line = 0;
        self.horizontal_scroll = px(0.);
        self.reveal_cursor = true;
        cx.notify();
    }

    fn newline(&mut self, _: &Newline, window: &mut Window, cx: &mut Context<Self>) {
        if self.multiline {
            self.replace_text_in_range(None, "\n", window, cx);
        } else {
            cx.propagate();
        }
    }

    fn tab(&mut self, _: &Tab, window: &mut Window, cx: &mut Context<Self>) {
        if self.multiline {
            self.replace_text_in_range(None, "    ", window, cx);
        } else {
            cx.propagate();
        }
    }

    fn vertical_offset(&self, down: bool) -> usize {
        let cursor = self.cursor_offset();
        let line_start = self.content[..cursor].rfind('\n').map_or(0, |n| n + 1);
        let column = self.content[line_start..cursor].graphemes(true).count();
        let target = if down {
            self.content[cursor..].find('\n').map(|n| cursor + n + 1)
        } else if line_start > 0 {
            Some(
                self.content[..line_start - 1]
                    .rfind('\n')
                    .map_or(0, |n| n + 1),
            )
        } else {
            None
        };
        let Some(target) = target else { return cursor };
        let end = self.content[target..]
            .find('\n')
            .map_or(self.content.len(), |n| target + n);
        self.content[target..end]
            .grapheme_indices(true)
            .nth(column)
            .map_or(end, |(i, _)| target + i)
    }

    fn up(&mut self, _: &Up, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.vertical_offset(false), cx);
    }

    fn down(&mut self, _: &Down, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.vertical_offset(true), cx);
    }

    fn select_up(&mut self, _: &SelectUp, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.vertical_offset(false), cx);
    }

    fn select_down(&mut self, _: &SelectDown, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.vertical_offset(true), cx);
    }

    fn document_home(&mut self, _: &DocumentHome, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
    }

    fn document_end(&mut self, _: &DocumentEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.content.len(), cx);
    }

    fn left(&mut self, _: &Left, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), cx);
        } else {
            self.move_to(self.selected_range.start, cx)
        }
    }

    fn right(&mut self, _: &Right, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.selected_range.end), cx);
        } else {
            self.move_to(self.selected_range.end, cx)
        }
    }

    fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), cx);
    }

    fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), cx);
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
        self.select_to(self.content.len(), cx)
    }

    fn home(&mut self, _: &Home, _: &mut Window, cx: &mut Context<Self>) {
        let offset = self.content[..self.cursor_offset()]
            .rfind('\n')
            .map_or(0, |n| n + 1);
        self.move_to(offset, cx);
    }

    fn end(&mut self, _: &End, _: &mut Window, cx: &mut Context<Self>) {
        let cursor = self.cursor_offset();
        let offset = self.content[cursor..]
            .find('\n')
            .map_or(self.content.len(), |n| cursor + n);
        self.move_to(offset, cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.select_to(self.previous_boundary(self.cursor_offset()), cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.select_to(self.next_boundary(self.cursor_offset()), cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle);
        self.is_selecting = true;

        if event.modifiers.shift {
            self.select_to(self.index_for_mouse_position(event.position), cx);
        } else {
            self.move_to(self.index_for_mouse_position(event.position), cx)
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_selecting {
            self.select_to(self.index_for_mouse_position(event.position), cx);
        }
    }

    fn on_scroll_wheel(
        &mut self,
        event: &ScrollWheelEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let delta = event.delta.pixel_delta(px(LINE_HEIGHT));
        if self.multiline {
            let last = self
                .content
                .bytes()
                .filter(|&b| b == b'\n')
                .count()
                .saturating_sub(MULTILINE_ROWS - 1);
            let rows = (delta.y / px(LINE_HEIGHT)).round() as isize;
            self.first_visible_line = self
                .first_visible_line
                .saturating_add_signed(-rows)
                .min(last);
            self.reveal_cursor = false;
            cx.stop_propagation();
            cx.notify();
        }
        if delta.x != px(0.) || event.modifiers.shift {
            let horizontal = if event.modifiers.shift {
                delta.y
            } else {
                delta.x
            };
            self.horizontal_scroll = (self.horizontal_scroll - horizontal).max(px(0.));
            self.reveal_cursor = false;
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn show_character_palette(
        &mut self,
        _: &ShowCharacterPalette,
        window: &mut Window,
        _: &mut Context<Self>,
    ) {
        window.show_character_palette();
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.replace_text_in_range(None, &text, window, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
        }
    }
    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
            self.replace_text_in_range(None, "", window, cx)
        }
    }

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        let offset = floor_boundary(&self.content, offset);
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        self.reveal_cursor = true;
        cx.notify()
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.content.is_empty() {
            return 0;
        }

        let Some(bounds) = self.last_bounds else {
            return 0;
        };
        let row = (((position.y - bounds.top()) / px(LINE_HEIGHT))
            .floor()
            .max(0.) as usize)
            .min(self.last_layout.len().saturating_sub(1));
        let Some(line) = self.last_layout.get(row) else {
            return 0;
        };
        let x = position.x - bounds.left() + self.horizontal_scroll;
        floor_boundary(
            &self.content,
            line.start + line.line.closest_index_for_x(x).min(line.end - line.start),
        )
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.reveal_cursor = true;
        let offset = floor_boundary(&self.content, offset);
        if self.selection_reversed {
            self.selected_range.start = offset
        } else {
            self.selected_range.end = offset
        };
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        cx.notify()
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        utf16_to_utf8(&self.content, offset)
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16_offset = 0;
        let mut utf8_count = 0;

        for ch in self.content.chars() {
            if utf8_count >= offset {
                break;
            }
            utf8_count += ch.len_utf8();
            utf16_offset += ch.len_utf16();
        }

        utf16_offset
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        let start = self.offset_from_utf16(range_utf16.start);
        let end = self.offset_from_utf16(range_utf16.end);
        start.min(end)..end.max(start)
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(idx, _)| (idx < offset).then_some(idx))
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .find_map(|(idx, _)| (idx > offset).then_some(idx))
            .unwrap_or(self.content.len())
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        self.marked_range = None;
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());

        let normalized = normalize_text(new_text, self.multiline);
        let available = MAX_INPUT_BYTES.saturating_sub(self.content.len() - range.len());
        let new_text = truncate_utf8(&normalized, available);
        self.content =
            (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..])
                .into();
        self.selected_range = range.start + new_text.len()..range.start + new_text.len();
        self.selection_reversed = false;
        self.marked_range.take();
        self.reveal_cursor = true;
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());

        let normalized = normalize_text(new_text, self.multiline);
        let available = MAX_INPUT_BYTES.saturating_sub(self.content.len() - range.len());
        let new_text = truncate_utf8(&normalized, available);
        self.content =
            (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..])
                .into();
        if !new_text.is_empty() {
            self.marked_range = Some(range.start..range.start + new_text.len());
        } else {
            self.marked_range = None;
        }
        self.selected_range = new_selected_range_utf16
            .as_ref()
            .map(|r| utf16_to_utf8(new_text, r.start)..utf16_to_utf8(new_text, r.end))
            .map(|r| range.start + r.start.min(r.end)..range.start + r.end.max(r.start))
            .unwrap_or_else(|| range.start + new_text.len()..range.start + new_text.len());

        self.selection_reversed = false;
        self.reveal_cursor = true;
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let range = self.range_from_utf16(&range_utf16);
        let (row, line) = self
            .last_layout
            .iter()
            .enumerate()
            .find(|(_, line)| range.start >= line.start && range.start <= line.end)?;
        let origin = self.last_bounds.unwrap_or(bounds).origin;
        let start_x = line.line.x_for_index(range.start - line.start) - self.horizontal_scroll;
        let end_x =
            line.line.x_for_index(range.end.min(line.end) - line.start) - self.horizontal_scroll;
        Some(Bounds::new(
            point(origin.x + start_x, origin.y + px(row as f32 * LINE_HEIGHT)),
            size((end_x - start_x).max(px(1.)), px(LINE_HEIGHT)),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        self.last_bounds?.localize(&point)?;
        Some(self.offset_to_utf16(self.index_for_mouse_position(point)))
    }
}

struct TextElement {
    input: Entity<TextInput>,
}

struct RenderedLine {
    start: usize,
    end: usize,
    line: ShapedLine,
}

struct PrepaintState {
    lines: Vec<RenderedLine>,
    cursor: Option<PaintQuad>,
    selections: Vec<PaintQuad>,
}

impl IntoElement for TextElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        let rows = if self.input.read(cx).multiline {
            MULTILINE_ROWS
        } else {
            1
        };
        style.size.height = px(LINE_HEIGHT * rows as f32).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.input.update(cx, |input, _cx| {
            let content = input.content.clone();
            let cursor = input.cursor_offset();
            let line_ranges = line_ranges(&content);
            let cursor_row = line_ranges
                .iter()
                .position(|r| cursor <= r.end)
                .unwrap_or(0);
            let rows = if input.multiline { MULTILINE_ROWS } else { 1 };
            if input.reveal_cursor && cursor_row < input.first_visible_line {
                input.first_visible_line = cursor_row;
            } else if input.reveal_cursor && cursor_row >= input.first_visible_line + rows {
                input.first_visible_line = cursor_row + 1 - rows;
            }
            let style = window.text_style();
            let font_size = style.font_size.to_pixels(window.rem_size());
            let mut lines = Vec::new();
            for range in line_ranges.iter().skip(input.first_visible_line).take(rows) {
                let (text, color) = if content.is_empty() {
                    (input.placeholder.clone(), hsla(0., 0., 0.65, 1.))
                } else {
                    (
                        SharedString::from(content[range.clone()].to_owned()),
                        style.color,
                    )
                };
                let run = TextRun {
                    len: text.len(),
                    font: style.font(),
                    color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let runs = if let Some(marked) = &input.marked_range {
                    let start = marked.start.max(range.start).min(range.end) - range.start;
                    let end = marked.end.max(range.start).min(range.end) - range.start;
                    vec![
                        TextRun {
                            len: start,
                            ..run.clone()
                        },
                        TextRun {
                            len: end - start,
                            underline: Some(UnderlineStyle {
                                color: Some(color),
                                thickness: px(1.),
                                wavy: false,
                            }),
                            ..run.clone()
                        },
                        TextRun {
                            len: text.len() - end,
                            ..run
                        },
                    ]
                    .into_iter()
                    .filter(|r| r.len > 0)
                    .collect()
                } else {
                    vec![run]
                };
                let line = window
                    .text_system()
                    .shape_line(text, font_size, &runs, None);
                lines.push(RenderedLine {
                    start: range.start,
                    end: range.end,
                    line,
                });
            }
            if input.reveal_cursor {
                if let Some(line) = lines
                    .iter()
                    .find(|line| cursor >= line.start && cursor <= line.end)
                {
                    let x = line.line.x_for_index(cursor - line.start);
                    let width = (bounds.size.width - px(8.)).max(px(1.));
                    if x < input.horizontal_scroll {
                        input.horizontal_scroll = x;
                    } else if x > input.horizontal_scroll + width {
                        input.horizontal_scroll = x - width;
                    }
                }
            }
            input.reveal_cursor = false;
            let mut selections = Vec::new();
            let mut caret = None;
            for (row, line) in lines.iter().enumerate() {
                let y = bounds.top() + px(row as f32 * LINE_HEIGHT);
                let x = |offset: usize| {
                    bounds.left() + line.line.x_for_index(offset - line.start)
                        - input.horizontal_scroll
                };
                if input.selected_range.is_empty() {
                    if cursor >= line.start && cursor <= line.end {
                        caret = Some(fill(
                            Bounds::new(point(x(cursor), y), size(px(1.5), px(LINE_HEIGHT))),
                            rgb(0xb0a0ff),
                        ));
                    }
                } else {
                    let start = input.selected_range.start.max(line.start);
                    let end = input.selected_range.end.min(line.end);
                    if start <= end
                        && input.selected_range.start <= line.end
                        && input.selected_range.end > line.start
                    {
                        let right = x(end)
                            + if input.selected_range.end > line.end {
                                px(6.)
                            } else {
                                px(0.)
                            };
                        selections.push(fill(
                            Bounds::new(
                                point(x(start), y),
                                size((right - x(start)).max(px(1.)), px(LINE_HEIGHT)),
                            ),
                            rgba(0x8b7cf54f),
                        ));
                    }
                }
            }
            PrepaintState {
                lines,
                cursor: caret,
                selections,
            }
        })
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for selection in prepaint.selections.drain(..) {
                window.paint_quad(selection);
            }
            let horizontal_scroll = self.input.read(cx).horizontal_scroll;
            for (row, line) in prepaint.lines.iter().enumerate() {
                let origin = point(
                    bounds.left() - horizontal_scroll,
                    bounds.top() + px(row as f32 * LINE_HEIGHT),
                );
                let _ = line.line.paint(origin, px(LINE_HEIGHT), window, cx);
            }
            if focus_handle.is_focused(window) {
                if let Some(cursor) = prepaint.cursor.take() {
                    window.paint_quad(cursor);
                }
            }
        });
        self.input.update(cx, |input, _cx| {
            input.last_layout = std::mem::take(&mut prepaint.lines);
            input.last_bounds = Some(bounds);
        });
    }
}

impl Render for TextInput {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .w_full()
            .min_w_0()
            .key_context("TextInput")
            .track_focus(&self.focus_handle(cx))
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::newline))
            .on_action(cx.listener(Self::tab))
            .on_action(cx.listener(Self::up))
            .on_action(cx.listener(Self::down))
            .on_action(cx.listener(Self::select_up))
            .on_action(cx.listener(Self::select_down))
            .on_action(cx.listener(Self::document_home))
            .on_action(cx.listener(Self::document_end))
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::show_character_palette))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_scroll_wheel(cx.listener(Self::on_scroll_wheel))
            .bg(rgb(0x171923))
            .text_color(rgb(0xf0eef6))
            .border_1()
            .border_color(rgb(0x3a3b4c))
            .rounded_md()
            .line_height(px(LINE_HEIGHT))
            .text_size(px(14.))
            .p(px(8.))
            .overflow_hidden()
            .child(TextElement { input: cx.entity() })
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// Register these once during application startup.
pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("backspace", Backspace, Some("TextInput")),
        KeyBinding::new("delete", Delete, Some("TextInput")),
        KeyBinding::new("left", Left, Some("TextInput")),
        KeyBinding::new("right", Right, Some("TextInput")),
        KeyBinding::new("up", Up, Some("TextInput")),
        KeyBinding::new("down", Down, Some("TextInput")),
        KeyBinding::new("shift-left", SelectLeft, Some("TextInput")),
        KeyBinding::new("shift-right", SelectRight, Some("TextInput")),
        KeyBinding::new("shift-up", SelectUp, Some("TextInput")),
        KeyBinding::new("shift-down", SelectDown, Some("TextInput")),
        KeyBinding::new("ctrl-a", SelectAll, Some("TextInput")),
        KeyBinding::new("ctrl-v", Paste, Some("TextInput")),
        KeyBinding::new("ctrl-c", Copy, Some("TextInput")),
        KeyBinding::new("ctrl-x", Cut, Some("TextInput")),
        KeyBinding::new("cmd-a", SelectAll, Some("TextInput")),
        KeyBinding::new("cmd-v", Paste, Some("TextInput")),
        KeyBinding::new("cmd-c", Copy, Some("TextInput")),
        KeyBinding::new("cmd-x", Cut, Some("TextInput")),
        KeyBinding::new("home", Home, Some("TextInput")),
        KeyBinding::new("end", End, Some("TextInput")),
        KeyBinding::new("ctrl-home", DocumentHome, Some("TextInput")),
        KeyBinding::new("ctrl-end", DocumentEnd, Some("TextInput")),
        KeyBinding::new("enter", Newline, Some("TextInput")),
        KeyBinding::new("shift-enter", Newline, Some("TextInput")),
        KeyBinding::new("tab", Tab, Some("TextInput")),
        KeyBinding::new("ctrl-cmd-space", ShowCharacterPalette, Some("TextInput")),
    ]);
}

fn floor_boundary(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

fn truncate_utf8(text: &str, max: usize) -> &str {
    &text[..floor_boundary(text, max)]
}

fn utf16_to_utf8(text: &str, offset: usize) -> usize {
    let mut units = 0;
    for (index, ch) in text.char_indices() {
        if units + ch.len_utf16() > offset {
            return index;
        }
        units += ch.len_utf16();
    }
    text.len()
}

fn normalize_text(text: &str, multiline: bool) -> String {
    let text = text
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\0', "");
    if multiline {
        text
    } else {
        text.replace('\n', " ")
    }
}

fn line_ranges(text: &str) -> Vec<Range<usize>> {
    let mut start = 0;
    let mut ranges = Vec::new();
    for (index, _) in text.match_indices('\n') {
        ranges.push(start..index);
        start = index + 1;
    }
    ranges.push(start..text.len());
    ranges
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_offsets_never_split_surrogate_pairs_or_utf8() {
        assert_eq!(utf16_to_utf8("a😀é", 2), 1);
        assert_eq!(utf16_to_utf8("a😀é", 3), 5);
        assert_eq!(utf16_to_utf8("a😀é", usize::MAX), 7);
        assert_eq!(truncate_utf8("a😀é", 4), "a");
        assert_eq!(truncate_utf8("a😀é", 6), "a😀");
    }

    #[test]
    fn multiline_keeps_empty_lines_and_normalizes_platform_newlines() {
        assert_eq!(normalize_text("a\r\n\r\nb\0", true), "a\n\nb");
        assert_eq!(normalize_text("a\nb", false), "a b");
        assert_eq!(line_ranges("a\n\nb\n"), vec![0..1, 2..2, 3..4, 5..5]);
    }
}
