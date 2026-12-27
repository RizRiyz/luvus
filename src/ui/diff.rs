//! Native DIFF renderer (docs/88). It draws only the visible cached row slice.

use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};

use crate::diff::{
    DiffAgentPicker, DiffColorMode, DiffLayoutPreference, DiffLine, DiffLineKind, DiffLoad,
    DiffMarkerStyle, DiffSide, DiffState, DiffView, NoteState,
};
use crate::ui::theme::Theme;
use crate::ui::RenderTarget;

const SPLIT_MIN_WIDTH: u16 = 96;

pub(super) struct DiffRenderContext<'a> {
    pub state: &'a DiffState,
    pub picker: Option<&'a DiffAgentPicker>,
    pub marker_style: DiffMarkerStyle,
    pub color_mode: DiffColorMode,
    pub mobile: bool,
    pub source_hits: &'a mut Vec<(crate::ids::PaneId, usize, DiffSide, Rect)>,
    pub note_hits: &'a mut Vec<(crate::ids::PaneId, String, Rect)>,
}

struct DiffInteractionHits<'a> {
    pane: crate::ids::PaneId,
    interactive: bool,
    source: &'a mut Vec<(crate::ids::PaneId, usize, DiffSide, Rect)>,
    notes: &'a mut Vec<(crate::ids::PaneId, String, Rect)>,
}

struct DiffNotes<'a> {
    view: &'a DiffView,
    state: &'a DiffState,
}

#[derive(Clone, Copy)]
struct DiffRenderOptions {
    marker_style: DiffMarkerStyle,
    color_mode: DiffColorMode,
}

pub(super) fn draw_diff_view(
    f: &mut RenderTarget,
    area: Rect,
    id: crate::ids::PaneId,
    view: &DiffView,
    context: DiffRenderContext<'_>,
    t: &Theme,
) {
    let DiffRenderContext {
        state,
        picker,
        marker_style,
        color_mode,
        mobile,
        source_hits,
        note_hits,
    } = context;
    let options = DiffRenderOptions {
        marker_style,
        color_mode,
    };
    let (addition_color, deletion_color) = change_colors(color_mode, t);
    if area.width == 0 || area.height == 0 {
        return;
    }
    let header = Rect::new(area.x, area.y, area.width, 1);
    let show_footer = diff_footer_visible(mobile, view);
    let footer = Rect::new(area.x, area.bottom().saturating_sub(1), area.width, 1);
    let body = Rect::new(
        area.x,
        area.y.saturating_add(1),
        area.width,
        area.height.saturating_sub(1 + u16::from(show_footer)),
    );
    let effective = effective_layout(view.preference, area.width);
    let narrow_fallback = view.preference == DiffLayoutPreference::Split
        && effective == DiffLayoutPreference::Stack
        && area.width < SPLIT_MIN_WIDTH;
    let layout = if narrow_fallback {
        "SPLIT → STACK (narrow)"
    } else {
        effective.as_str()
    };
    let source_interactive =
        view.note_draft.is_none() && !picker.is_some_and(|active_picker| active_picker.view == id);
    let mut hits = DiffInteractionHits {
        pane: id,
        interactive: source_interactive,
        source: source_hits,
        notes: note_hits,
    };
    let position = state.snapshot.as_ref().and_then(|snapshot| {
        snapshot
            .files
            .iter()
            .position(|file| file.key == view.key)
            .map(|index| format!("{}/{}", index + 1, snapshot.files.len()))
    });
    let mut metadata = vec![Span::styled(
        view.key.layer.label().to_uppercase(),
        Style::new().fg(t.overlay1),
    )];
    if let DiffLoad::Ready(diff) = &view.load {
        if let Some(presentation) = &diff.presentation {
            metadata.push(Span::styled(
                if presentation.fallback.is_some() {
                    "  GIT (fallback)"
                } else {
                    "  DIFFTASTIC"
                },
                Style::new().fg(t.overlay1),
            ));
        }
        metadata.push(Span::styled("  ", Style::new().fg(t.overlay1)));
        metadata.push(Span::styled(
            format!("+{}", diff.additions),
            Style::new().fg(addition_color),
        ));
        metadata.push(Span::styled(" ", Style::new().fg(t.overlay1)));
        metadata.push(Span::styled(
            format!("-{}", diff.deletions),
            Style::new().fg(deletion_color),
        ));
    }
    if let Some(position) = position {
        metadata.push(Span::styled(
            format!("  {position}"),
            Style::new().fg(t.overlay1),
        ));
    }
    metadata.push(Span::styled(
        format!("  {}", layout.to_uppercase()),
        Style::new().fg(t.overlay1),
    ));
    draw_diff_header(f, header, view.key.display_path(), Line::from(metadata), t);
    match &view.load {
        DiffLoad::Loading => center(f, body, "loading diff…", t.overlay1),
        DiffLoad::Error(error) => center(f, body, &format!("cannot load diff: {error}"), t.coral),
        DiffLoad::Conflict(summary) => center(f, body, summary, t.amber),
        DiffLoad::Ready(diff) if diff.binary => {
            center(f, body, "binary content is not rendered", t.overlay1)
        }
        DiffLoad::Ready(diff)
            if diff.hunks.is_empty()
                || (diff
                    .presentation
                    .as_ref()
                    .is_some_and(|p| p.fallback.is_none() && p.is_empty())) =>
        {
            center(f, body, "no textual changes", t.overlay1)
        }
        DiffLoad::Ready(_) if effective == DiffLayoutPreference::Split => {
            draw_split(f, body, view, state, options, &mut hits, t)
        }
        DiffLoad::Ready(_) => draw_stack(f, body, view, state, options, &mut hits, t),
    }
    let truncated = matches!(&view.load, DiffLoad::Ready(diff) if diff.truncated);
    let note_count = state
        .notes
        .iter()
        .filter(|note| note.anchor.diff_key == view.key && note.state != NoteState::Resolved)
        .count();
    let viewed = state
        .snapshot
        .as_ref()
        .map(|snapshot| snapshot.files.iter().filter(|file| file.viewed()).count())
        .unwrap_or(0);
    let total = state
        .snapshot
        .as_ref()
        .map(|snapshot| snapshot.files.len())
        .unwrap_or(0);
    let mut hint = if view.note_draft.is_some() {
        " NOTE  inline editor open · save locally, then [a] sends to an agent".to_string()
    } else if view.note_selecting {
        " NOTE  select source · click a row or move with j/k · Enter writes · Esc cancels"
            .to_string()
    } else if let Some(search) = view.search.as_ref() {
        super::local_search_footer(search)
    } else {
        format!(
            " [j/k] move  [q] close  [s] layout  [m] toggle viewed  [/] search  [n] note  [a] send  ·  {viewed}/{total} viewed · {note_count} notes"
        )
    };
    if truncated {
        hint.push_str("  TRUNCATED");
    }
    let hint = diff_footer_text(mobile, view, &hint);
    if show_footer {
        f.buffer_mut().set_line(
            footer.x,
            footer.y,
            &Line::from(Span::styled(
                clip(&hint, footer.width),
                Style::new().fg(if truncated { t.coral } else { t.overlay0 }),
            )),
            footer.width,
        );
    }
    if let Some(picker) = picker.filter(|picker| picker.view == id) {
        draw_agent_picker(f, body, picker, t);
    }
}

fn draw_diff_header(f: &mut RenderTarget, area: Rect, path: &str, metadata: Line<'_>, t: &Theme) {
    let metadata_width = metadata
        .spans
        .iter()
        .map(|span| super::display_width(&span.content))
        .sum::<usize>() as u16;
    let metadata_width = metadata_width.min(area.width);
    let metadata_x = area.right().saturating_sub(metadata_width);
    let path_width = metadata_x.saturating_sub(area.x).saturating_sub(1);

    if path_width > 0 {
        let path = super::truncate(path, path_width.saturating_sub(1) as usize);
        f.render_widget(
            Paragraph::new(Span::styled(
                format!(" {path}"),
                Style::new().fg(t.text).bold(),
            )),
            Rect::new(area.x, area.y, path_width, 1),
        );
    }
    if metadata_width > 0 {
        f.render_widget(
            Paragraph::new(metadata),
            Rect::new(metadata_x, area.y, metadata_width, 1),
        );
    }
}

fn diff_footer_visible(mobile: bool, view: &DiffView) -> bool {
    !mobile
        || view.note_draft.is_some()
        || view.note_selecting
        || view.search.is_some()
        || git_fallback_reason(view).is_some()
}

fn git_fallback_reason(view: &DiffView) -> Option<&str> {
    match &view.load {
        DiffLoad::Ready(diff) => diff
            .presentation
            .as_ref()
            .and_then(|presentation| presentation.fallback.as_deref()),
        _ => None,
    }
}

/// A phone hides the ordinary key hint. A Git fallback still has to show its
/// reason, without also opening that full hint.
fn diff_footer_text(mobile: bool, view: &DiffView, hint: &str) -> String {
    let Some(reason) = git_fallback_reason(view) else {
        return hint.to_string();
    };
    let reason_only =
        mobile && view.note_draft.is_none() && !view.note_selecting && view.search.is_none();
    if reason_only {
        format!(" Git fallback: {reason}")
    } else {
        format!(" Git fallback: {reason} · {hint}")
    }
}

fn effective_layout(preference: DiffLayoutPreference, width: u16) -> DiffLayoutPreference {
    match preference {
        DiffLayoutPreference::Stack => DiffLayoutPreference::Stack,
        DiffLayoutPreference::Split if width < SPLIT_MIN_WIDTH => DiffLayoutPreference::Stack,
        DiffLayoutPreference::Split => DiffLayoutPreference::Split,
        DiffLayoutPreference::Auto if width >= SPLIT_MIN_WIDTH => DiffLayoutPreference::Split,
        DiffLayoutPreference::Auto => DiffLayoutPreference::Stack,
    }
}

fn draw_stack(
    f: &mut RenderTarget,
    area: Rect,
    view: &DiffView,
    state: &DiffState,
    options: DiffRenderOptions,
    hits: &mut DiffInteractionHits<'_>,
    t: &Theme,
) {
    let notes = DiffNotes { view, state };
    let start = view.scroll.min(view.stack_rows.len().saturating_sub(1));
    let mut y = area.y;
    for (index, line) in view.stack_rows.iter().enumerate().skip(start) {
        if y >= area.bottom() {
            break;
        }
        let selected = index == view.selected || line_in_note_selection(view, line);
        let (bar, symbol) = gutter_markers(line.kind, options.marker_style);
        let numbers = if view.show_line_numbers {
            stack_number_text(line)
        } else {
            String::new()
        };
        let style = line_style(line.kind, selected, options.color_mode, t);
        let gutter_width = bar.chars().count() + numbers.chars().count() + symbol.chars().count();
        let text_w = area.width.saturating_sub(gutter_width as u16);
        if view.effective_wrap(area.width) {
            let mut fragment_byte_start = 0;
            for (fragment_index, text) in wrapped_text(&line.text, text_w.max(1)).enumerate() {
                if y >= area.bottom() {
                    break;
                }
                let fragment_byte_end = fragment_byte_start + text.len();
                let (visible_bar, visible_numbers, visible_symbol) = if fragment_index == 0 {
                    (bar.clone(), numbers.clone(), symbol.clone())
                } else {
                    (
                        bar.clone(),
                        " ".repeat(numbers.chars().count()),
                        " ".repeat(symbol.chars().count()),
                    )
                };
                let mut spans = vec![
                    Span::styled(
                        visible_bar,
                        Style::new().fg(style.marker).bg(style.bg).bold(),
                    ),
                    Span::styled(visible_numbers, Style::new().fg(t.overlay1).bg(style.bg)),
                    Span::styled(
                        visible_symbol,
                        Style::new().fg(style.marker).bg(style.bg).bold(),
                    ),
                ];
                spans.extend(search_fragment_spans(
                    view,
                    index,
                    &line.text,
                    fragment_byte_start..fragment_byte_end,
                    Style::new().fg(style.text).bg(style.bg),
                    options.color_mode,
                    t,
                ));
                fill_bg(f, Rect::new(area.x, y, area.width, 1), style.bg);
                f.buffer_mut()
                    .set_line(area.x, y, &Line::from(spans), area.width);
                if hits.interactive {
                    record_stack_source_hit(hits, index, line, Rect::new(area.x, y, area.width, 1));
                }
                y = y.saturating_add(1);
                fragment_byte_start = fragment_byte_end;
            }
        } else {
            let (text_start, text_end) = horizontal_text_range(&line.text, view.horizontal, text_w);
            let mut spans = vec![
                Span::styled(bar, Style::new().fg(style.marker).bg(style.bg).bold()),
                Span::styled(numbers, Style::new().fg(t.overlay1).bg(style.bg)),
                Span::styled(symbol, Style::new().fg(style.marker).bg(style.bg).bold()),
            ];
            spans.extend(search_fragment_spans(
                view,
                index,
                &line.text,
                text_start..text_end,
                Style::new().fg(style.text).bg(style.bg),
                options.color_mode,
                t,
            ));
            fill_bg(f, Rect::new(area.x, y, area.width, 1), style.bg);
            f.buffer_mut()
                .set_line(area.x, y, &Line::from(spans), area.width);
            if hits.interactive {
                record_stack_source_hit(hits, index, line, Rect::new(area.x, y, area.width, 1));
            }
            y = y.saturating_add(1);
        }
        y = draw_notes_for_anchor(f, area, y, line_anchor(line), &notes, hits, t);
        if index == view.selected && view.note_draft.is_some() {
            y = draw_note_composer(f, area, y, view, t);
        }
    }
}

fn draw_split(
    f: &mut RenderTarget,
    area: Rect,
    view: &DiffView,
    state: &DiffState,
    options: DiffRenderOptions,
    hits: &mut DiffInteractionHits<'_>,
    t: &Theme,
) {
    let notes = DiffNotes { view, state };
    let selected_anchor = view.stack_rows.get(view.selected).and_then(line_anchor);
    // Includes hunk headers, which deliberately have no source-line anchor.
    let start = view.split_row_for_stack(view.scroll);
    let half = area.width.saturating_sub(1) / 2;
    let mut y = area.y;
    for (split_index, row) in view.split_rows.iter().enumerate().skip(start) {
        if y >= area.bottom() {
            break;
        }
        let selected = selected_anchor.is_some_and(|anchor| {
            row.old.as_ref().and_then(line_anchor) == Some(anchor)
                || row.new.as_ref().and_then(line_anchor) == Some(anchor)
        });
        let old_selected = if view.note_selecting {
            row.old.as_ref().is_some_and(|line| {
                line.old_line
                    .is_some_and(|number| anchor_in_note_selection(view, DiffSide::Old, number))
            })
        } else {
            selected
        };
        let new_selected = if view.note_selecting {
            row.new.as_ref().is_some_and(|line| {
                line.new_line
                    .is_some_and(|number| anchor_in_note_selection(view, DiffSide::New, number))
            })
        } else {
            selected
        };
        let old_width = half;
        let new_width = area.width.saturating_sub(half + 1);
        let mut old_fragments =
            split_side_fragments(row.old.as_ref(), view, options.marker_style, old_width);
        let mut new_fragments =
            split_side_fragments(row.new.as_ref(), view, options.marker_style, new_width);
        let (old_stack_index, new_stack_index) = view
            .split_indices
            .get(split_index)
            .copied()
            .unwrap_or((None, None));
        let mut old_fragment_start = 0;
        let mut new_fragment_start = 0;
        let mut fragment_index = 0;
        loop {
            if y >= area.bottom() {
                break;
            }
            let old_fragment = old_fragments.as_mut().and_then(Iterator::next);
            let new_fragment = new_fragments.as_mut().and_then(Iterator::next);
            let old_range = old_fragment.map(|fragment| {
                let end = old_fragment_start + fragment.len();
                let range = old_fragment_start..end;
                old_fragment_start = end;
                range
            });
            let new_range = new_fragment.map(|fragment| {
                let end = new_fragment_start + fragment.len();
                let range = new_fragment_start..end;
                new_fragment_start = end;
                range
            });
            if fragment_index > 0 && old_fragment.is_none() && new_fragment.is_none() {
                break;
            }
            let old_rect = Rect::new(area.x, y, old_width, 1);
            let new_rect = Rect::new(area.x + half + 1, y, new_width, 1);
            draw_split_side(
                f,
                old_rect,
                row.old.as_ref(),
                old_fragment,
                true,
                fragment_index == 0,
                old_selected,
                old_stack_index,
                old_range,
                view,
                options,
                t,
            );
            if let Some(cell) = f.buffer_mut().cell_mut((area.x + half, y)) {
                cell.set_symbol("│").set_fg(t.overlay0);
            }
            draw_split_side(
                f,
                new_rect,
                row.new.as_ref(),
                new_fragment,
                false,
                fragment_index == 0,
                new_selected,
                new_stack_index,
                new_range,
                view,
                options,
                t,
            );
            if hits.interactive {
                record_split_source_hit(
                    hits,
                    view,
                    row.old.as_ref(),
                    DiffSide::Old,
                    old_stack_index,
                    old_rect,
                );
                record_split_source_hit(
                    hits,
                    view,
                    row.new.as_ref(),
                    DiffSide::New,
                    new_stack_index,
                    new_rect,
                );
            }
            y = y.saturating_add(1);
            fragment_index += 1;
        }
        if let Some(line) = row.old.as_ref() {
            y = draw_notes_for_anchor(
                f,
                area,
                y,
                line.old_line.map(|number| (DiffSide::Old, number)),
                &notes,
                hits,
                t,
            );
        }
        if let Some(line) = row.new.as_ref() {
            y = draw_notes_for_anchor(
                f,
                area,
                y,
                line.new_line.map(|number| (DiffSide::New, number)),
                &notes,
                hits,
                t,
            );
        }
        let selected_here = row
            .old
            .as_ref()
            .and_then(|line| line.old_line)
            .and_then(|number| view.stack_indices.get(&(DiffSide::Old, number)))
            .is_some_and(|index| *index == view.selected)
            || row
                .new
                .as_ref()
                .and_then(|line| line.new_line)
                .and_then(|number| view.stack_indices.get(&(DiffSide::New, number)))
                .is_some_and(|index| *index == view.selected);
        if selected_here && view.note_draft.is_some() {
            y = draw_note_composer(f, area, y, view, t);
        }
    }
}

fn record_stack_source_hit(
    hits: &mut DiffInteractionHits<'_>,
    index: usize,
    line: &DiffLine,
    rect: Rect,
) {
    if let Some((side, _)) = line_anchor(line) {
        hits.source.push((hits.pane, index, side, rect));
        return;
    }
    if matches!(line.kind, DiffLineKind::Header | DiffLineKind::NoNewline) {
        // Structural rows have no source side. Keep them out of the source-side
        // hit stream by using a zero-width rect at the rendered row.
        hits.source.push((
            hits.pane,
            index,
            DiffSide::New,
            Rect::new(rect.x, rect.y, 0, rect.height),
        ));
    }
}

fn record_split_source_hit(
    hits: &mut DiffInteractionHits<'_>,
    view: &DiffView,
    line: Option<&DiffLine>,
    side: DiffSide,
    mapped_index: Option<usize>,
    rect: Rect,
) {
    let Some(line) = line else { return };
    let structural = matches!(line.kind, DiffLineKind::Header | DiffLineKind::NoNewline);
    // A source-less row is drawn on both split columns, but it has one stack
    // identity. Record that identity once on the old column so it cannot hide
    // a real source hit occupying the same screen row on the new column.
    if structural && side != DiffSide::Old {
        return;
    }
    let index = line
        .old_line
        .filter(|_| side == DiffSide::Old)
        .or_else(|| line.new_line.filter(|_| side == DiffSide::New))
        .and_then(|number| view.stack_indices.get(&(side, number)).copied())
        .or(structural.then_some(mapped_index).flatten());
    if let Some(index) = index {
        // Structural rows are not note anchors. A zero-width rect still tells
        // keyboard follow that the row was drawn, without accepting a click.
        let rect = if structural {
            Rect::new(rect.x, rect.y, 0, rect.height)
        } else {
            rect
        };
        hits.source.push((hits.pane, index, side, rect));
    }
}

fn line_anchor(line: &DiffLine) -> Option<(DiffSide, u32)> {
    line.new_line
        .map(|line| (DiffSide::New, line))
        .or_else(|| line.old_line.map(|line| (DiffSide::Old, line)))
}

fn selected_line_anchor(view: &DiffView) -> Option<(DiffSide, u32)> {
    let line = view.stack_rows.get(view.selected)?;
    match view.selected_side {
        DiffSide::Old => line.old_line.map(|number| (DiffSide::Old, number)),
        DiffSide::New => line.new_line.map(|number| (DiffSide::New, number)),
    }
    .or_else(|| line_anchor(line))
}

fn anchor_in_note_selection(view: &DiffView, side: DiffSide, number: u32) -> bool {
    if !view.note_selecting {
        return false;
    }
    let Some((current_side, current)) = selected_line_anchor(view) else {
        return false;
    };
    if current_side != side {
        return false;
    }
    let start = view
        .range_anchor
        .filter(|(anchor_side, _)| *anchor_side == side)
        .map_or(current, |(_, line)| line);
    number >= start.min(current) && number <= start.max(current)
}

fn line_in_note_selection(view: &DiffView, line: &DiffLine) -> bool {
    line.old_line
        .is_some_and(|number| anchor_in_note_selection(view, DiffSide::Old, number))
        || line
            .new_line
            .is_some_and(|number| anchor_in_note_selection(view, DiffSide::New, number))
}

fn draw_notes_for_anchor(
    f: &mut RenderTarget,
    area: Rect,
    mut y: u16,
    anchor: Option<(DiffSide, u32)>,
    notes: &DiffNotes<'_>,
    hits: &mut DiffInteractionHits<'_>,
    t: &Theme,
) -> u16 {
    let Some((side, number)) = anchor else {
        return y;
    };
    for note in notes.state.notes.iter().filter(|note| {
        note.anchor.diff_key == notes.view.key
            && note.anchor.side == side
            && number == note.anchor.end_line
            && notes.view.note_edit_id.as_deref() != Some(note.id.as_str())
    }) {
        if y >= area.bottom() {
            break;
        }
        let selected = notes.state.selected_notes.contains(&note.id);
        let marker = if selected { "◆" } else { "◇" };
        let state_label = match note.state {
            NoteState::Open => "open",
            NoteState::Resolved => "resolved",
            NoteState::Outdated => "outdated",
            NoteState::Orphaned => "orphaned",
        };
        let range = note_range_label(side, note.anchor.start_line, note.anchor.end_line);
        let title = format!(
            " {marker} {} note · {} {range} · {state_label} · [a] send ",
            note.author,
            notes.view.key.display_path()
        );
        let width = area.width.saturating_sub(6);
        if width < 20 || area.bottom().saturating_sub(y) < 3 {
            let rect = Rect::new(area.x, y, area.width, 1);
            let compact = format!(" {marker} {range} · {}", note.body.replace('\n', " ↵ "));
            f.buffer_mut().set_line(
                area.x,
                y,
                &Line::from(Span::styled(
                    clip(&compact, area.width),
                    Style::new().fg(if selected { t.text } else { t.subtext1 }),
                )),
                area.width,
            );
            if hits.interactive {
                hits.notes.push((hits.pane, note.id.clone(), rect));
            }
            y = y.saturating_add(1);
            continue;
        }

        let x = area.x + 3;
        let body_width = width.saturating_sub(4).max(1);
        let mut body = note_editor_lines(&note.body, body_width);
        if body.len() > 6 {
            body.truncate(6);
            if let Some(last) = body.last_mut() {
                *last = super::truncate(&format!("{last}…"), body_width as usize);
            }
        }
        let desired_height = body.len().saturating_add(2) as u16;
        let height = desired_height.min(area.bottom().saturating_sub(y));
        let rect = Rect::new(x, y, width, height);
        f.render_widget(
            Block::new()
                .borders(Borders::ALL)
                .title(Span::styled(
                    super::truncate(&title, width.saturating_sub(2) as usize),
                    Style::new()
                        .fg(if selected { t.text } else { t.accent })
                        .bold(),
                ))
                .style(Style::new().fg(t.border_focus).bg(t.surface0)),
            rect,
        );
        for (offset, body_line) in body
            .iter()
            .take(height.saturating_sub(2) as usize)
            .enumerate()
        {
            f.buffer_mut().set_line(
                rect.x + 2,
                rect.y + 1 + offset as u16,
                &Line::from(Span::styled(
                    body_line.as_str(),
                    Style::new().fg(t.text).bg(t.surface0),
                )),
                rect.width.saturating_sub(4),
            );
        }
        if hits.interactive {
            hits.notes.push((hits.pane, note.id.clone(), rect));
        }
        y = y.saturating_add(height);
    }
    y
}

fn draw_note_composer(f: &mut RenderTarget, area: Rect, y: u16, view: &DiffView, t: &Theme) -> u16 {
    let Some(draft) = view.note_draft.as_deref() else {
        return y;
    };
    let available = area.bottom().saturating_sub(y);
    if area.width < 24 || available < 4 {
        return y;
    }

    let width = area.width.saturating_sub(6);
    let x = area.x + 3;
    let body_width = width.saturating_sub(4).max(1);
    let lines = note_editor_lines(draft, body_width);
    let desired_height = (lines.len() as u16).saturating_add(3).clamp(5, 8);
    let height = desired_height.min(available);
    let rect = Rect::new(x, y, width, height);
    let action = if view.note_edit_id.is_some() {
        "Edit personal note"
    } else {
        "Add personal note"
    };
    let anchor = selected_line_anchor(view)
        .map(|(side, line)| {
            let start = view
                .range_anchor
                .filter(|(range_side, _)| *range_side == side)
                .map_or(line, |(_, start)| start);
            note_range_label(side, start.min(line), start.max(line))
        })
        .unwrap_or_else(|| "source".to_string());
    let title = format!(" {action} · {} {anchor} ", view.key.display_path());

    f.render_widget(
        Block::new()
            .borders(Borders::ALL)
            .title(Span::styled(
                super::truncate(&title, width.saturating_sub(2) as usize),
                Style::new().fg(t.accent).bold(),
            ))
            .style(Style::new().fg(t.border_focus).bg(t.surface0)),
        rect,
    );
    let inner = Rect::new(
        rect.x + 2,
        rect.y + 1,
        rect.width.saturating_sub(4),
        rect.height.saturating_sub(2),
    );
    let content_height = inner.height.saturating_sub(1).max(1) as usize;
    let visible_start = lines.len().saturating_sub(content_height);
    let visible = &lines[visible_start..];

    if draft.is_empty() {
        f.buffer_mut().set_line(
            inner.x,
            inner.y,
            &Line::from(Span::styled(
                "Write a private note…",
                Style::new().fg(t.overlay1).bg(t.surface0),
            )),
            inner.width,
        );
    } else {
        for (offset, line) in visible.iter().enumerate() {
            f.buffer_mut().set_line(
                inner.x,
                inner.y + offset as u16,
                &Line::from(Span::styled(
                    line.as_str(),
                    Style::new().fg(t.text).bg(t.surface0),
                )),
                inner.width,
            );
        }
    }

    let footer = "[Enter] Save locally  [Shift+Enter] New line  [Esc] Cancel";
    f.buffer_mut().set_line(
        inner.x,
        inner.bottom().saturating_sub(1),
        &Line::from(Span::styled(
            super::truncate(footer, inner.width as usize),
            Style::new().fg(t.subtext0).bg(t.surface0),
        )),
        inner.width,
    );

    let cursor_line = visible.last().map_or("", String::as_str);
    let cursor_x = inner
        .x
        .saturating_add(super::display_width(cursor_line) as u16)
        .min(inner.right().saturating_sub(1));
    let cursor_y = inner
        .y
        .saturating_add(visible.len().saturating_sub(1) as u16)
        .min(inner.bottom().saturating_sub(2));
    f.set_cursor_position((cursor_x, cursor_y));
    y.saturating_add(height)
}

fn note_range_label(side: DiffSide, start: u32, end: u32) -> String {
    let prefix = match side {
        DiffSide::Old => 'L',
        DiffSide::New => 'R',
    };
    if start == end {
        format!("{prefix}{start}")
    } else {
        format!("{prefix}{start}-{prefix}{end}")
    }
}

fn note_editor_lines(text: &str, width: u16) -> Vec<String> {
    text.split('\n')
        .flat_map(|line| wrapped_text(line, width).map(str::to_owned))
        .collect()
}

fn draw_agent_picker(f: &mut RenderTarget, area: Rect, picker: &DiffAgentPicker, t: &Theme) {
    let width = area.width.saturating_sub(4).clamp(20, 72);
    let height = (picker.choices.len() as u16 + 4).min(area.height).max(5);
    let rect = Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    );
    f.clear_overlay(rect);
    f.render_widget(
        Block::new()
            .borders(Borders::ALL)
            .title(" Send review notes ")
            .style(Style::new().fg(t.border_focus).bg(t.mantle)),
        rect,
    );
    let inner = Rect::new(
        rect.x + 1,
        rect.y + 1,
        rect.width.saturating_sub(2),
        rect.height.saturating_sub(2),
    );
    f.render_widget(
        Paragraph::new(Span::styled(
            format!("Scope: {}  [Tab] change", picker.scope.label()),
            Style::new().fg(t.accent),
        )),
        Rect::new(inner.x, inner.y, inner.width, 1),
    );
    for (index, choice) in picker
        .choices
        .iter()
        .enumerate()
        .take(inner.height.saturating_sub(2) as usize)
    {
        let selected = index == picker.cursor;
        f.render_widget(
            Paragraph::new(Span::styled(
                clip(
                    &format!("{} {}", if selected { "▸" } else { " " }, choice.label),
                    inner.width,
                ),
                Style::new()
                    .fg(if selected { t.text } else { t.subtext0 })
                    .bg(if selected { t.surface1 } else { t.mantle }),
            )),
            Rect::new(inner.x, inner.y + 1 + index as u16, inner.width, 1),
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_split_side(
    f: &mut RenderTarget,
    area: Rect,
    line: Option<&DiffLine>,
    fragment: Option<&str>,
    old_side: bool,
    first_fragment: bool,
    selected: bool,
    stack_index: Option<usize>,
    fragment_range: Option<std::ops::Range<usize>>,
    view: &DiffView,
    options: DiffRenderOptions,
    t: &Theme,
) {
    let Some(line) = line else {
        f.render_widget(Block::new().style(Style::new().bg(t.mantle)), area);
        return;
    };
    let number = if old_side {
        line.old_line
    } else {
        line.new_line
    };
    let number = if first_fragment && view.show_line_numbers {
        format!("{:>5} ", number.map_or(String::new(), |n| n.to_string()))
    } else if view.show_line_numbers {
        " ".repeat(6)
    } else {
        String::new()
    };
    let (bar, symbol) = gutter_markers(line.kind, options.marker_style);
    let (bar, symbol) = if first_fragment {
        (bar, symbol)
    } else {
        (
            " ".repeat(bar.chars().count()),
            " ".repeat(symbol.chars().count()),
        )
    };
    let style = line_style(line.kind, selected, options.color_mode, t);
    let text_style = Style::new().fg(style.text).bg(style.bg);
    let mut spans = vec![
        Span::styled(bar, Style::new().fg(style.marker).bg(style.bg).bold()),
        Span::styled(number, Style::new().fg(t.overlay1).bg(style.bg)),
        Span::styled(symbol, Style::new().fg(style.marker).bg(style.bg).bold()),
    ];
    if let (Some(stack_index), Some(fragment_range)) = (stack_index, fragment_range) {
        spans.extend(search_fragment_spans(
            view,
            stack_index,
            &line.text,
            fragment_range,
            text_style,
            options.color_mode,
            t,
        ));
    } else {
        spans.push(Span::styled(fragment.unwrap_or_default(), text_style));
    }
    fill_bg(f, area, style.bg);
    f.buffer_mut()
        .set_line(area.x, area.y, &Line::from(spans), area.width);
}

fn split_side_fragments<'a>(
    line: Option<&'a DiffLine>,
    view: &DiffView,
    marker_style: DiffMarkerStyle,
    width: u16,
) -> Option<WrappedText<'a>> {
    let line = line?;
    let number_width = if view.show_line_numbers { 6 } else { 0 };
    let bar_width = usize::from(marker_style.shows_bars());
    let symbol_width = usize::from(marker_style.shows_symbols()) * 2;
    let gutter_width = number_width + bar_width + symbol_width;
    let text_width = width.saturating_sub(gutter_width as u16).max(1);
    Some(wrapped_text(&line.text, text_width))
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct DiffLineStyle {
    text: Color,
    marker: Color,
    bg: Color,
}

fn line_marker(kind: DiffLineKind) -> &'static str {
    match kind {
        DiffLineKind::Addition => "+",
        DiffLineKind::Deletion => "-",
        // The Git-provided hunk text already starts with `@@`; another marker
        // here rendered as the confusing `@ @@ ...`.
        DiffLineKind::Header => " ",
        DiffLineKind::NoNewline => "\\",
        DiffLineKind::Context => " ",
    }
}

fn gutter_markers(kind: DiffLineKind, style: DiffMarkerStyle) -> (String, String) {
    let bar = if style.shows_bars() {
        match kind {
            DiffLineKind::Addition | DiffLineKind::Deletion => "▎".to_string(),
            _ => " ".to_string(),
        }
    } else {
        String::new()
    };
    let symbol = if style.shows_symbols() {
        format!("{} ", line_marker(kind))
    } else {
        String::new()
    };
    (bar, symbol)
}

fn line_style(
    kind: DiffLineKind,
    selected: bool,
    color_mode: DiffColorMode,
    t: &Theme,
) -> DiffLineStyle {
    let (addition, deletion) = change_colors(color_mode, t);
    match kind {
        DiffLineKind::Addition => DiffLineStyle {
            text: t.text,
            marker: addition,
            bg: semantic_surface(t.mantle, addition, selected, t),
        },
        DiffLineKind::Deletion => DiffLineStyle {
            text: t.text,
            marker: deletion,
            bg: semantic_surface(t.mantle, deletion, selected, t),
        },
        DiffLineKind::Header => DiffLineStyle {
            text: t.accent,
            marker: t.accent,
            bg: if selected { t.surface1 } else { t.mantle },
        },
        DiffLineKind::NoNewline => DiffLineStyle {
            text: t.overlay1,
            marker: t.overlay1,
            bg: if selected { t.surface1 } else { t.mantle },
        },
        DiffLineKind::Context => DiffLineStyle {
            text: if selected { t.text } else { t.subtext0 },
            marker: t.overlay1,
            bg: if selected { t.surface1 } else { t.mantle },
        },
    }
}

fn change_colors(mode: DiffColorMode, t: &Theme) -> (Color, Color) {
    match mode {
        DiffColorMode::Theme => (t.mint, t.coral),
        // Familiar GitHub-style review colors remain fixed across themes while
        // their row surfaces are still blended against the active background.
        DiffColorMode::Standard => (Color::Rgb(63, 185, 80), Color::Rgb(248, 81, 73)),
    }
}

fn semantic_surface(base: Color, accent: Color, selected: bool, t: &Theme) -> Color {
    let fallback = if selected { t.surface1 } else { t.surface0 };
    let (Color::Rgb(br, bg, bb), Color::Rgb(ar, ag, ab)) = (base, accent) else {
        return fallback;
    };
    let percent = if selected { 34 } else { 22 };
    let blend =
        |from: u8, to: u8| (from as i16 + ((to as i16 - from as i16) * percent) / 100) as u8;
    Color::Rgb(blend(br, ar), blend(bg, ag), blend(bb, ab))
}

fn fill_bg(f: &mut RenderTarget, rect: Rect, color: Color) {
    let buffer = f.buffer_mut();
    for y in rect.y..rect.bottom() {
        for x in rect.x..rect.right() {
            buffer[(x, y)].set_bg(color);
        }
    }
}

fn horizontal_text_range(text: &str, offset: usize, width: u16) -> (usize, usize) {
    let byte_at = |character: usize| {
        text.char_indices()
            .nth(character)
            .map_or(text.len(), |(byte, _)| byte)
    };
    (
        byte_at(offset),
        byte_at(offset.saturating_add(width as usize)),
    )
}

fn search_fragment_spans<'a>(
    view: &DiffView,
    row: usize,
    text: &'a str,
    range: std::ops::Range<usize>,
    base_style: Style,
    color_mode: DiffColorMode,
    t: &Theme,
) -> Vec<Span<'a>> {
    let Some(search) = view
        .search
        .as_ref()
        .filter(|search| !search.query.is_empty())
    else {
        return token_fragment_spans(view, row, text, range, base_style, color_mode, t);
    };
    let hits = search
        .matches
        .iter()
        .enumerate()
        .filter(|(_, search_match)| {
            search_match.row == row
                && search_match.byte_start < range.end
                && search_match.byte_end > range.start
        });
    let mut spans = Vec::new();
    let mut cursor = range.start;
    for (match_index, search_match) in hits {
        let start = search_match.byte_start.max(range.start);
        let end = search_match.byte_end.min(range.end);
        if cursor < start {
            spans.extend(token_fragment_spans(
                view,
                row,
                text,
                cursor..start,
                base_style,
                color_mode,
                t,
            ));
        }
        let highlight = if match_index == search.current {
            Style::new().fg(t.base).bg(t.accent).bold()
        } else {
            Style::new().fg(t.base).bg(t.amber)
        };
        spans.push(Span::styled(&text[start..end], highlight));
        cursor = end;
    }
    if cursor < range.end {
        spans.extend(token_fragment_spans(
            view,
            row,
            text,
            cursor..range.end,
            base_style,
            color_mode,
            t,
        ));
    }
    if spans.is_empty() {
        spans.extend(token_fragment_spans(
            view, row, text, range, base_style, color_mode, t,
        ));
    }
    spans
}

fn token_fragment_spans<'a>(
    view: &DiffView,
    row: usize,
    text: &'a str,
    range: std::ops::Range<usize>,
    base: Style,
    color_mode: DiffColorMode,
    t: &Theme,
) -> Vec<Span<'a>> {
    let tokens = match (&view.load, view.stack_rows.get(row).and_then(line_anchor)) {
        (DiffLoad::Ready(diff), Some(anchor)) => diff
            .presentation
            .as_ref()
            .and_then(|p| p.changes.get(&anchor)),
        _ => None,
    };
    let Some(tokens) = tokens else {
        return vec![Span::styled(&text[range], base)];
    };
    let mut result = Vec::new();
    let mut cursor = range.start;
    let (addition, deletion) = change_colors(color_mode, t);
    let color =
        if view.stack_rows[row].old_line.is_some() && view.stack_rows[row].new_line.is_none() {
            deletion
        } else {
            addition
        };
    for token in tokens {
        let start = token.start.max(range.start);
        let end = token.end.min(range.end);
        if start >= end {
            continue;
        }
        if cursor < start {
            result.push(Span::styled(&text[cursor..start], base));
        }
        result.push(Span::styled(
            &text[start..end],
            base.fg(color).bold().underlined(),
        ));
        cursor = end;
    }
    if cursor < range.end {
        result.push(Span::styled(&text[cursor..range.end], base));
    }
    result
}

struct WrappedText<'a> {
    text: &'a str,
    width: usize,
    offset: usize,
    emitted_empty: bool,
}

impl<'a> Iterator for WrappedText<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        if self.text.is_empty() {
            if self.emitted_empty {
                return None;
            }
            self.emitted_empty = true;
            return Some("");
        }
        if self.offset >= self.text.len() {
            return None;
        }

        let start = self.offset;
        let mut end = start;
        let mut used = 0;
        for (relative, character) in self.text[start..].char_indices() {
            let mut encoded = [0; 4];
            let character_width = super::display_width(character.encode_utf8(&mut encoded));
            if end > start && used + character_width > self.width {
                break;
            }
            end = start + relative + character.len_utf8();
            used += character_width;
        }

        self.offset = end;
        Some(&self.text[start..end])
    }
}

pub(crate) fn stack_note_index(
    view: &DiffView,
    notes: &[crate::diff::ReviewNote],
    width: u16,
) -> std::collections::HashMap<(DiffSide, u32), usize> {
    let mut rows = std::collections::HashMap::new();
    if notes.is_empty() {
        return rows;
    }
    for note in notes {
        if note.anchor.diff_key != view.key
            || view.note_edit_id.as_deref() == Some(note.id.as_str())
        {
            continue;
        }
        let card_width = width.saturating_sub(6);
        let height = if card_width < 20 {
            1
        } else {
            let body_width = card_width.saturating_sub(4).max(1);
            note_editor_lines(&note.body, body_width)
                .len()
                .min(6)
                .saturating_add(2)
        };
        *rows
            .entry((note.anchor.side, note.anchor.end_line))
            .or_insert(0) += height;
    }
    rows
}

/// Scroll that keeps the selected Stack row, including its wrap and note card,
/// inside the viewport.
///
/// A one-line row still uses one screen row, so an unwrapped `G` leaves the
/// last row at the bottom. Taller rows reserve their full height when it fits.
pub(crate) fn stack_jump_scroll(
    view: &DiffView,
    note_rows: &std::collections::HashMap<(DiffSide, u32), usize>,
    viewport: usize,
    width: u16,
    marker_style: DiffMarkerStyle,
) -> usize {
    let last = view.stack_rows.len().saturating_sub(1);
    let selected = view.selected.min(last);
    let scroll = view.scroll.min(last);
    if viewport == 0 || view.stack_rows.is_empty() {
        return selected;
    }
    if selected < scroll {
        return selected;
    }
    let mut height = |index: usize| -> usize {
        let notes = view
            .stack_rows
            .get(index)
            .and_then(line_anchor)
            .and_then(|anchor| note_rows.get(&anchor).copied())
            .unwrap_or(0);
        stack_source_rows(view, index, width, marker_style)
            .saturating_add(notes)
            .max(1)
    };
    let selected_height = height(selected);
    let mut y = 0usize;
    for index in scroll..selected {
        y = y.saturating_add(height(index));
        if y >= viewport {
            return bottom_aligned_scroll(selected, viewport, &mut height);
        }
    }
    if y.saturating_add(selected_height.min(viewport)) <= viewport {
        scroll
    } else {
        bottom_aligned_scroll(selected, viewport, &mut height)
    }
}

/// Furthest Stack scroll that still fills the viewport, counting wrapped rows
/// and note cards. A diff that fits does not scroll.
pub(crate) fn stack_max_scroll(
    view: &DiffView,
    note_rows: &std::collections::HashMap<(DiffSide, u32), usize>,
    viewport: usize,
    width: u16,
    marker_style: DiffMarkerStyle,
) -> usize {
    let Some(last) = view.stack_rows.len().checked_sub(1) else {
        return 0;
    };
    bottom_aligned_scroll(last, viewport, &mut |index| {
        let notes = view
            .stack_rows
            .get(index)
            .and_then(line_anchor)
            .and_then(|anchor| note_rows.get(&anchor).copied())
            .unwrap_or(0);
        stack_source_rows(view, index, width, marker_style).saturating_add(notes)
    })
}

/// Split counterpart of [`stack_max_scroll`], in Split rows. Each row is as
/// tall as its longer side plus the note cards of both sides.
pub(crate) fn split_max_scroll(
    view: &DiffView,
    note_rows: &std::collections::HashMap<(DiffSide, u32), usize>,
    viewport: usize,
    width: u16,
    marker_style: DiffMarkerStyle,
) -> usize {
    let Some(last) = view.split_rows.len().checked_sub(1) else {
        return 0;
    };
    let half = width.saturating_sub(1) / 2;
    let sides = [half, width.saturating_sub(half + 1)];
    bottom_aligned_scroll(last, viewport, &mut |index| {
        let Some(row) = view.split_rows.get(index) else {
            return 1;
        };
        let source = [row.old.as_ref(), row.new.as_ref()]
            .into_iter()
            .zip(sides)
            .filter_map(|(line, side)| split_side_fragments(line, view, marker_style, side))
            .map(Iterator::count)
            .max()
            .unwrap_or(1)
            .max(1);
        let notes = |side, number: Option<u32>| {
            number
                .and_then(|number| note_rows.get(&(side, number)).copied())
                .unwrap_or(0)
        };
        source
            .saturating_add(notes(
                DiffSide::Old,
                row.old.as_ref().and_then(|line| line.old_line),
            ))
            .saturating_add(notes(
                DiffSide::New,
                row.new.as_ref().and_then(|line| line.new_line),
            ))
    })
}

fn bottom_aligned_scroll(
    selected: usize,
    viewport: usize,
    height: &mut impl FnMut(usize) -> usize,
) -> usize {
    let selected_height = height(selected);
    if selected_height >= viewport {
        return selected;
    }
    let mut start = selected;
    let mut used = selected_height;
    while start > 0 {
        let previous = height(start - 1);
        if used.saturating_add(previous) > viewport {
            break;
        }
        used += previous;
        start -= 1;
    }
    start
}

fn stack_source_rows(
    view: &DiffView,
    index: usize,
    width: u16,
    marker_style: DiffMarkerStyle,
) -> usize {
    let Some(line) = view.stack_rows.get(index) else {
        return 1;
    };
    if !view.effective_wrap(width) {
        return 1;
    }
    let gutter = stack_gutter_columns(line, view.show_line_numbers, marker_style);
    let text_width = width.saturating_sub(gutter as u16).max(1);
    wrapped_text(&line.text, text_width).count().max(1)
}

fn stack_number_text(line: &DiffLine) -> String {
    let old = line.old_line.map_or(String::new(), |n| n.to_string());
    let new = line.new_line.map_or(String::new(), |n| n.to_string());
    format!("{old:>5} {new:>5} ")
}

fn stack_gutter_columns(
    line: &DiffLine,
    show_line_numbers: bool,
    marker_style: DiffMarkerStyle,
) -> usize {
    let (bar, symbol) = gutter_markers(line.kind, marker_style);
    let numbers = if show_line_numbers {
        stack_number_text(line).chars().count()
    } else {
        0
    };
    bar.chars().count() + numbers + symbol.chars().count()
}

fn wrapped_text(text: &str, width: u16) -> WrappedText<'_> {
    WrappedText {
        text,
        width: width.max(1) as usize,
        offset: 0,
        emitted_empty: false,
    }
}

fn center(f: &mut RenderTarget, area: Rect, text: &str, color: Color) {
    if area.height == 0 {
        return;
    }
    let y = area.y + area.height / 2;
    f.buffer_mut().set_line(
        area.x,
        y,
        &Line::from(Span::styled(clip(text, area.width), Style::new().fg(color))),
        area.width,
    );
}

fn clip(text: &str, width: u16) -> String {
    text.chars().take(width as usize).collect()
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use ratatui::buffer::Buffer;

    use super::*;
    use crate::diff::model::{DiffHunk, FileDiff};
    use crate::diff::{DiffKey, DiffLayer, RepoPath};

    fn test_view(rows: Vec<DiffLine>) -> DiffView {
        let path = RepoPath::from_path(Path::new("src/lib.rs")).unwrap();
        let mut view = DiffView::new(
            PathBuf::from("/repo"),
            DiffKey {
                repo_id: "repo".into(),
                worktree_id: "tree".into(),
                layer: DiffLayer::Worktree,
                old_path: Some(path.clone()),
                new_path: Some(path),
            },
            DiffLayoutPreference::Stack,
            3,
            false,
            false,
        );
        view.stack_indices = rows
            .iter()
            .enumerate()
            .flat_map(|(index, line)| {
                let old = line
                    .old_line
                    .map(|n| ((crate::diff::DiffSide::Old, n), index));
                let new = line
                    .new_line
                    .map(|n| ((crate::diff::DiffSide::New, n), index));
                old.into_iter().chain(new)
            })
            .collect();
        view.stack_rows = rows;
        view
    }

    fn changed_line(kind: DiffLineKind, text: &str) -> DiffLine {
        DiffLine {
            kind,
            old_line: (kind == DiffLineKind::Deletion).then_some(1),
            new_line: (kind == DiffLineKind::Addition).then_some(1),
            text: text.into(),
        }
    }

    fn options(marker_style: DiffMarkerStyle) -> DiffRenderOptions {
        DiffRenderOptions {
            marker_style,
            color_mode: DiffColorMode::Theme,
        }
    }

    #[test]
    fn structured_tokens_survive_wrapping_and_search_takes_precedence() {
        let theme = Theme::quattro_rally();
        let text = "a新z";
        let mut view = test_view(vec![changed_line(DiffLineKind::Addition, text)]);
        let presentation = crate::diff::provider::parse(br#"{"status":"changed","aligned_lines":[[0,0]],"chunks":[[{"rhs":{"line_number":0,"changes":[{"start":1,"end":4,"content":"\u65b0"}]}}]]}"#, "a旧z", text, 3).unwrap();
        view.load = DiffLoad::Ready(std::sync::Arc::new(FileDiff {
            key: view.key.clone(),
            status: crate::diff::DiffFileStatus::Modified,
            additions: 1,
            deletions: 1,
            binary: false,
            truncated: false,
            omitted_lines: 0,
            hunks: Vec::new(),
            presentation: Some(presentation),
        }));
        let base = Style::new().fg(theme.text);
        let spans = search_fragment_spans(&view, 0, text, 1..4, base, DiffColorMode::Theme, &theme);
        assert_eq!(spans[0].content, "新");
        assert!(spans[0]
            .style
            .add_modifier
            .contains(ratatui::style::Modifier::UNDERLINED));
        view.search_begin();
        view.search_push('新');
        view.search_commit();
        let spans = search_fragment_spans(&view, 0, text, 1..4, base, DiffColorMode::Theme, &theme);
        assert_eq!(spans[0].style.bg, Some(theme.accent));
    }

    #[test]
    fn standard_color_mode_keeps_token_emphasis_off_the_theme() {
        let theme = Theme::quattro_rally();
        let (addition, deletion) = change_colors(DiffColorMode::Standard, &theme);
        assert_ne!(addition, theme.mint);
        assert_ne!(deletion, theme.coral);
        let old = "a旧z";
        let new = "a新z";
        let mut view = test_view(vec![
            changed_line(DiffLineKind::Deletion, old),
            changed_line(DiffLineKind::Addition, new),
        ]);
        let presentation = crate::diff::provider::parse(
            br#"{"status":"changed","aligned_lines":[[0,null],[null,0]],"chunks":[[{"lhs":{"line_number":0,"changes":[{"start":1,"end":4,"content":"\u65e7"}]}},{"rhs":{"line_number":0,"changes":[{"start":1,"end":4,"content":"\u65b0"}]}}]]}"#,
            old,
            new,
            3,
        )
        .unwrap();
        view.load = DiffLoad::Ready(std::sync::Arc::new(FileDiff {
            key: view.key.clone(),
            status: crate::diff::DiffFileStatus::Modified,
            additions: 1,
            deletions: 1,
            binary: false,
            truncated: false,
            omitted_lines: 0,
            hunks: Vec::new(),
            presentation: Some(presentation),
        }));
        let base = Style::new().fg(theme.text);
        let removed =
            token_fragment_spans(&view, 0, old, 1..4, base, DiffColorMode::Standard, &theme);
        let added =
            token_fragment_spans(&view, 1, new, 1..4, base, DiffColorMode::Standard, &theme);
        assert_eq!(removed[0].style.fg, Some(deletion));
        assert_eq!(added[0].style.fg, Some(addition));
    }

    #[test]
    fn search_uses_the_diff_footer_including_on_mobile() {
        let mut view = test_view(vec![changed_line(DiffLineKind::Addition, "Needle")]);
        view.search = Some(crate::search::local::LocalSearch {
            query: "Needle".into(),
            editing: false,
            case_sensitive: true,
            matches: vec![crate::search::local::RowMatch {
                row: 0,
                byte_start: 0,
                byte_end: 6,
                column: 0,
                width: 6,
            }],
            current: 0,
            truncated: true,
        });

        assert!(diff_footer_visible(true, &view));
        assert_eq!(
            crate::ui::local_search_footer(view.search.as_ref().expect("search")),
            " SEARCH  /Needle · 1/1+ · Aa · n/N match · Ctrl-U clear · Ctrl-I case · Esc cancel"
        );
    }

    #[test]
    fn mobile_footer_shows_git_fallback_reason_without_the_normal_hint() {
        let mut hidden = test_view(vec![changed_line(DiffLineKind::Addition, "same")]);
        assert!(!diff_footer_visible(true, &hidden));
        hidden.load = DiffLoad::Ready(std::sync::Arc::new(FileDiff {
            key: hidden.key.clone(),
            status: crate::diff::DiffFileStatus::Modified,
            additions: 0,
            deletions: 0,
            binary: false,
            truncated: false,
            omitted_lines: 0,
            hunks: Vec::new(),
            presentation: Some(crate::diff::provider::Presentation::git_fallback(
                "cannot start difft: missing",
            )),
        }));
        assert!(diff_footer_visible(true, &hidden));
        let mobile = diff_footer_text(true, &hidden, " [j/k] move  [q] close");
        assert_eq!(mobile, " Git fallback: cannot start difft: missing");
        assert!(!mobile.contains("[j/k]"));
        assert!(diff_footer_text(false, &hidden, " [j/k] move").contains("[j/k]"));
    }

    #[test]
    fn search_highlight_projects_unicode_matches_into_visible_fragments() {
        let theme = Theme::quattro_rally();
        let line = "a界Needle x needle";
        let mut view = test_view(vec![changed_line(DiffLineKind::Addition, line)]);
        view.search_begin();
        for ch in "needle".chars() {
            view.search_push(ch);
        }
        view.search_commit();

        let base = Style::new().fg(theme.text).bg(theme.mantle);
        let full = search_fragment_spans(
            &view,
            0,
            line,
            0..line.len(),
            base,
            DiffColorMode::Theme,
            &theme,
        );
        assert_eq!(
            full.iter()
                .map(|span| span.content.as_ref())
                .collect::<String>(),
            line
        );
        assert!(full
            .iter()
            .any(|span| span.content == "Needle" && span.style.bg == Some(theme.accent)));
        assert!(full
            .iter()
            .any(|span| span.content == "needle" && span.style.bg == Some(theme.amber)));

        let first_end = "a界Nee".len();
        let first = search_fragment_spans(
            &view,
            0,
            line,
            0..first_end,
            base,
            DiffColorMode::Theme,
            &theme,
        );
        let second = search_fragment_spans(
            &view,
            0,
            line,
            first_end..line.len(),
            base,
            DiffColorMode::Theme,
            &theme,
        );
        assert!(first
            .iter()
            .any(|span| span.content == "Nee" && span.style.bg == Some(theme.accent)));
        assert!(second
            .iter()
            .any(|span| span.content == "dle" && span.style.bg == Some(theme.accent)));
    }

    #[test]
    fn auto_and_split_fall_back_at_narrow_widths() {
        assert_eq!(
            effective_layout(DiffLayoutPreference::Auto, SPLIT_MIN_WIDTH - 1),
            DiffLayoutPreference::Stack
        );
        assert_eq!(
            effective_layout(DiffLayoutPreference::Split, SPLIT_MIN_WIDTH - 1),
            DiffLayoutPreference::Stack
        );
        assert_eq!(
            effective_layout(DiffLayoutPreference::Auto, SPLIT_MIN_WIDTH),
            DiffLayoutPreference::Split
        );
    }

    #[test]
    fn wrapping_is_unicode_safe_and_never_returns_zero_rows() {
        assert_eq!(wrapped_text("", 0).collect::<Vec<_>>(), vec![""]);
        assert_eq!(
            wrapped_text("abçd", 2).collect::<Vec<_>>(),
            vec!["ab", "çd"]
        );
        assert_eq!(
            wrapped_text("a界b", 3).collect::<Vec<_>>(),
            vec!["a界", "b"]
        );

        let long = "x".repeat(crate::diff::PATCH_LINE_BYTE_CAP);
        let mut fragments = wrapped_text(&long, 8);
        assert_eq!(fragments.next(), Some("xxxxxxxx"));
        assert_eq!(fragments.offset, 8, "the unseen tail remains unscanned");
    }

    #[test]
    fn personal_note_composer_renders_inside_the_diff_and_owns_the_cursor() {
        let theme = Theme::quattro_rally();
        let area = Rect::new(0, 0, 80, 15);
        let mut view = test_view(vec![changed_line(DiffLineKind::Addition, "new")]);
        view.note_draft = Some("Check this behavior\nbefore merging".into());
        let mut buffer = Buffer::empty(area);
        let cursor = {
            let mut target = RenderTarget::new(&mut buffer, area);
            let end = draw_note_composer(&mut target, area, 1, &view, &theme);
            assert!(end > 1, "the inline editor consumes layout rows");
            target.cursor()
        };
        let screen: String = buffer.content().iter().map(|cell| cell.symbol()).collect();

        assert!(screen.contains("Add personal note"));
        assert!(screen.contains("Check this behavior"));
        assert!(screen.contains("before merging"));
        assert!(screen.contains("Save locally"));
        assert!(
            cursor.is_some(),
            "typing cursor is placed inside the editor"
        );
        assert_eq!(
            note_editor_lines("one\ntwo", 20),
            vec!["one".to_string(), "two".to_string()]
        );
    }

    #[test]
    fn inline_composer_pushes_following_source_rows_down() {
        let theme = Theme::quattro_rally();
        let mut view = test_view(vec![
            DiffLine {
                kind: DiffLineKind::Context,
                old_line: Some(1),
                new_line: Some(1),
                text: "before".into(),
            },
            DiffLine {
                kind: DiffLineKind::Addition,
                old_line: None,
                new_line: Some(2),
                text: "annotated".into(),
            },
            DiffLine {
                kind: DiffLineKind::Context,
                old_line: Some(2),
                new_line: Some(3),
                text: "after".into(),
            },
        ]);
        view.selected = 1;
        view.note_draft = Some("Explain this change".into());
        let area = Rect::new(0, 0, 80, 12);
        let pane = crate::ids::PaneId(11);
        let mut buffer = Buffer::empty(area);
        let mut rects = Vec::new();
        {
            let mut target = RenderTarget::new(&mut buffer, area);
            let mut note_rects = Vec::new();
            let mut hits = DiffInteractionHits {
                pane,
                interactive: false,
                source: &mut rects,
                notes: &mut note_rects,
            };
            draw_stack(
                &mut target,
                area,
                &view,
                &DiffState::default(),
                options(DiffMarkerStyle::Symbols),
                &mut hits,
                &theme,
            );
        }
        let row_text = |y| -> String { (0..area.width).map(|x| buffer[(x, y)].symbol()).collect() };

        assert!(row_text(2).contains("Add personal note"));
        assert!(row_text(7).contains("after"));
        assert!(!row_text(2).contains("after"));
    }

    #[test]
    fn saved_note_card_pushes_following_source_rows_down() {
        let theme = Theme::quattro_rally();
        let rows = vec![
            DiffLine {
                kind: DiffLineKind::Addition,
                old_line: None,
                new_line: Some(2),
                text: "annotated".into(),
            },
            DiffLine {
                kind: DiffLineKind::Context,
                old_line: Some(2),
                new_line: Some(3),
                text: "after".into(),
            },
        ];
        let view = test_view(rows);
        let mut state = DiffState::default();
        state.notes.push(crate::diff::ReviewNote {
            id: "note-inline".into(),
            review_id: "review".into(),
            author: "user".into(),
            kind: crate::diff::NoteKind::Issue,
            body: "Explain this change".into(),
            anchor: crate::diff::notes::NoteAnchor {
                diff_key: view.key.clone(),
                side: DiffSide::New,
                start_line: 2,
                end_line: 2,
                context: "annotated".into(),
                context_sha256: "hash".into(),
            },
            state: NoteState::Open,
            deliveries: Vec::new(),
            revision: 1,
            created_at_ms: 1,
            updated_at_ms: 1,
        });
        let area = Rect::new(0, 0, 80, 10);
        let pane = crate::ids::PaneId(12);
        let mut buffer = Buffer::empty(area);
        let mut rects = Vec::new();
        let mut note_rects = Vec::new();
        {
            let mut target = RenderTarget::new(&mut buffer, area);
            let mut hits = DiffInteractionHits {
                pane,
                interactive: true,
                source: &mut rects,
                notes: &mut note_rects,
            };
            draw_stack(
                &mut target,
                area,
                &view,
                &state,
                options(DiffMarkerStyle::Symbols),
                &mut hits,
                &theme,
            );
        }
        let row_text = |y| -> String { (0..area.width).map(|x| buffer[(x, y)].symbol()).collect() };

        assert!(row_text(1).contains("user note"));
        assert!(row_text(4).contains("after"));
        assert_eq!(rects[1].3.y, 4);
        assert_eq!(
            note_rects,
            vec![(pane, "note-inline".to_string(), Rect::new(3, 1, 74, 3))]
        );
    }

    #[test]
    fn header_keeps_metadata_right_aligned_and_colors_change_counts() {
        let theme = Theme::quattro_rally();
        let area = Rect::new(0, 0, 60, 1);
        let metadata_text = "WORKTREE  +1 -2  11/32  SPLIT";
        let metadata = Line::from(vec![
            Span::styled("WORKTREE  ", Style::new().fg(theme.overlay1)),
            Span::styled("+1", Style::new().fg(theme.mint)),
            Span::styled(" ", Style::new().fg(theme.overlay1)),
            Span::styled("-2", Style::new().fg(theme.coral)),
            Span::styled("  11/32  SPLIT", Style::new().fg(theme.overlay1)),
        ]);
        let mut buffer = Buffer::empty(area);
        {
            let mut target = RenderTarget::new(&mut buffer, area);
            draw_diff_header(&mut target, area, "src/main.rs", metadata, &theme);
        }

        let screen: String = (0..area.width).map(|x| buffer[(x, 0)].symbol()).collect();
        assert!(screen.starts_with(" src/main.rs"));
        assert!(screen.ends_with(metadata_text));
        let metadata_x = area.width - super::super::display_width(metadata_text) as u16;
        let plus_x = metadata_x + "WORKTREE  ".len() as u16;
        let minus_x = plus_x + "+1 ".len() as u16;
        assert_eq!(buffer[(plus_x, 0)].fg, theme.mint);
        assert_eq!(buffer[(minus_x, 0)].fg, theme.coral);
    }

    #[test]
    fn change_markers_are_explicit_in_both_layouts() {
        assert_eq!(line_marker(DiffLineKind::Addition), "+");
        assert_eq!(line_marker(DiffLineKind::Deletion), "-");
        assert_eq!(line_marker(DiffLineKind::Context), " ");
    }

    #[test]
    fn semantic_surfaces_preserve_addition_and_deletion_colors() {
        let theme = Theme::quattro_rally();
        let addition = line_style(DiffLineKind::Addition, false, DiffColorMode::Theme, &theme);
        let deletion = line_style(DiffLineKind::Deletion, false, DiffColorMode::Theme, &theme);
        let selected_addition =
            line_style(DiffLineKind::Addition, true, DiffColorMode::Theme, &theme);

        assert_ne!(addition.bg, theme.mantle);
        assert_ne!(deletion.bg, theme.mantle);
        assert_ne!(addition.bg, deletion.bg);
        assert_ne!(addition.bg, selected_addition.bg);
        assert_eq!(addition.marker, theme.mint);
        assert_eq!(deletion.marker, theme.coral);
    }

    #[test]
    fn standard_color_mode_uses_stable_red_and_green_on_every_theme() {
        for theme in [Theme::quattro_rally(), Theme::sky()] {
            let addition = line_style(
                DiffLineKind::Addition,
                false,
                DiffColorMode::Standard,
                &theme,
            );
            let deletion = line_style(
                DiffLineKind::Deletion,
                false,
                DiffColorMode::Standard,
                &theme,
            );

            assert_eq!(addition.marker, Color::Rgb(63, 185, 80));
            assert_eq!(deletion.marker, Color::Rgb(248, 81, 73));
            assert_ne!(addition.bg, deletion.bg);
            assert_ne!(addition.bg, theme.mantle);
            assert_ne!(deletion.bg, theme.mantle);
        }
    }

    #[test]
    fn stack_renders_markers_and_tints_the_full_changed_rows() {
        let theme = Theme::quattro_rally();
        let rows = vec![
            changed_line(DiffLineKind::Addition, "new"),
            changed_line(DiffLineKind::Deletion, "old"),
        ];
        let view = test_view(rows);
        let area = Rect::new(0, 0, 20, 2);
        let mut buffer = Buffer::empty(area);
        let pane = crate::ids::PaneId(7);
        let mut rects = Vec::new();
        {
            let mut target = RenderTarget::new(&mut buffer, area);
            let mut note_rects = Vec::new();
            let mut hits = DiffInteractionHits {
                pane,
                interactive: true,
                source: &mut rects,
                notes: &mut note_rects,
            };
            draw_stack(
                &mut target,
                area,
                &view,
                &DiffState::default(),
                options(DiffMarkerStyle::Symbols),
                &mut hits,
                &theme,
            );
        }

        assert_eq!(buffer[(0, 0)].symbol(), "+");
        assert_eq!(buffer[(0, 1)].symbol(), "-");
        assert_eq!(
            buffer[(19, 0)].bg,
            line_style(DiffLineKind::Addition, true, DiffColorMode::Theme, &theme).bg
        );
        assert_eq!(
            buffer[(19, 1)].bg,
            line_style(DiffLineKind::Deletion, false, DiffColorMode::Theme, &theme).bg
        );
        assert_eq!(rects.len(), 2);
        assert_eq!(rects[0], (pane, 0, DiffSide::New, Rect::new(0, 0, 20, 1)));
        assert_eq!(rects[1], (pane, 1, DiffSide::Old, Rect::new(0, 1, 20, 1)));
    }

    #[test]
    fn split_renders_addition_and_deletion_markers_without_line_numbers() {
        let theme = Theme::quattro_rally();
        let view = test_view(Vec::new());
        let area = Rect::new(0, 0, 21, 1);
        let mut buffer = Buffer::empty(area);
        let deletion = changed_line(DiffLineKind::Deletion, "old");
        let addition = changed_line(DiffLineKind::Addition, "new");
        {
            let mut target = RenderTarget::new(&mut buffer, area);
            draw_split_side(
                &mut target,
                Rect::new(0, 0, 10, 1),
                Some(&deletion),
                Some("old"),
                true,
                true,
                false,
                None,
                None,
                &view,
                options(DiffMarkerStyle::Symbols),
                &theme,
            );
            draw_split_side(
                &mut target,
                Rect::new(11, 0, 10, 1),
                Some(&addition),
                Some("new"),
                false,
                true,
                false,
                None,
                None,
                &view,
                options(DiffMarkerStyle::Symbols),
                &theme,
            );
        }

        assert_eq!(buffer[(0, 0)].symbol(), "-");
        assert_eq!(buffer[(11, 0)].symbol(), "+");
        assert_eq!(
            buffer[(9, 0)].bg,
            line_style(DiffLineKind::Deletion, false, DiffColorMode::Theme, &theme).bg
        );
        assert_eq!(
            buffer[(20, 0)].bg,
            line_style(DiffLineKind::Addition, false, DiffColorMode::Theme, &theme).bg
        );
    }

    #[test]
    fn split_wraps_both_sides_inside_their_columns_and_aligns_row_groups() {
        let theme = Theme::quattro_rally();
        let old = DiffLine {
            kind: DiffLineKind::Deletion,
            old_line: Some(7),
            new_line: None,
            text: "abcdefghijklmnopqrst".into(),
        };
        let new = DiffLine {
            kind: DiffLineKind::Addition,
            old_line: None,
            new_line: Some(8),
            text: "new".into(),
        };
        let mut view = test_view(vec![old.clone(), new.clone()]);
        view.preference = DiffLayoutPreference::Split;
        view.split_rows.push(crate::diff::rows::SplitRow {
            old: Some(old),
            new: Some(new),
        });
        view.rebuild_row_indices();
        view.search_begin();
        for ch in "ijkl".chars() {
            view.search_push(ch);
        }
        view.search_commit();
        let area = Rect::new(0, 0, 21, 3);
        let pane = crate::ids::PaneId(12);
        let mut buffer = Buffer::empty(area);
        let mut rects = Vec::new();
        {
            let mut target = RenderTarget::new(&mut buffer, area);
            let mut note_rects = Vec::new();
            let mut hits = DiffInteractionHits {
                pane,
                interactive: true,
                source: &mut rects,
                notes: &mut note_rects,
            };
            draw_split(
                &mut target,
                area,
                &view,
                &DiffState::default(),
                options(DiffMarkerStyle::Symbols),
                &mut hits,
                &theme,
            );
        }
        let row_text = |y| -> String { (0..area.width).map(|x| buffer[(x, y)].symbol()).collect() };

        assert_eq!(row_text(0), "- abcdefgh│+ new     ");
        assert_eq!(row_text(1), "  ijklmnop│          ");
        assert_eq!(buffer[(2, 1)].bg, theme.accent);
        assert_eq!(buffer[(5, 1)].bg, theme.accent);
        assert_eq!(row_text(2), "  qrst    │          ");
        assert_eq!(rects.len(), 6, "both sides own every aligned visual row");
        assert!(rects.iter().all(|(_, _, _, rect)| rect.width == 10));
        assert!(
            (0..area.height).all(|y| buffer[(10, y)].symbol() == "│"),
            "the center divider remains intact across wrapped rows"
        );
    }

    #[test]
    fn narrow_split_fallback_wraps_stack_rows_without_the_wrap_setting() {
        let theme = Theme::quattro_rally();
        let line = DiffLine {
            kind: DiffLineKind::Addition,
            old_line: None,
            new_line: Some(8),
            text: "abcdefghijklmnopqrst".into(),
        };
        let mut view = test_view(vec![line]);
        view.preference = DiffLayoutPreference::Split;
        view.wrap = false;
        view.load = DiffLoad::Ready(std::sync::Arc::new(FileDiff {
            presentation: None,
            key: view.key.clone(),
            status: crate::diff::DiffFileStatus::Modified,
            additions: 1,
            deletions: 0,
            binary: false,
            truncated: false,
            omitted_lines: 0,
            hunks: vec![DiffHunk {
                id: "hunk".into(),
                old_start: 1,
                new_start: 1,
                header: "@@ -1 +1 @@".into(),
                lines: Vec::new(),
            }],
        }));
        let area = Rect::new(0, 0, 10, 5);
        let pane = crate::ids::PaneId(12);
        let mut buffer = Buffer::empty(area);
        let mut source_rects = Vec::new();
        let mut note_rects = Vec::new();
        {
            let mut target = RenderTarget::new(&mut buffer, area);
            draw_diff_view(
                &mut target,
                area,
                pane,
                &view,
                DiffRenderContext {
                    state: &DiffState::default(),
                    picker: None,
                    marker_style: DiffMarkerStyle::Symbols,
                    color_mode: DiffColorMode::Theme,
                    mobile: false,
                    source_hits: &mut source_rects,
                    note_hits: &mut note_rects,
                },
                &theme,
            );
        }
        let row_text = |y| -> String { (0..area.width).map(|x| buffer[(x, y)].symbol()).collect() };

        assert_eq!(row_text(1), "+ abcdefgh");
        assert_eq!(row_text(2), "  ijklmnop");
        assert_eq!(row_text(3), "  qrst    ");
        assert_eq!(source_rects.len(), 3);
    }

    #[test]
    fn split_source_hits_preserve_the_clicked_side_and_stack_identity() {
        let theme = Theme::quattro_rally();
        let old = DiffLine {
            kind: DiffLineKind::Deletion,
            old_line: Some(7),
            new_line: None,
            text: "old".into(),
        };
        let new = DiffLine {
            kind: DiffLineKind::Addition,
            old_line: None,
            new_line: Some(8),
            text: "new".into(),
        };
        let mut view = test_view(vec![old.clone(), new.clone()]);
        view.split_rows.push(crate::diff::rows::SplitRow {
            old: Some(old),
            new: Some(new),
        });
        let area = Rect::new(0, 0, 101, 1);
        let pane = crate::ids::PaneId(9);
        let mut buffer = Buffer::empty(area);
        let mut rects = Vec::new();
        {
            let mut target = RenderTarget::new(&mut buffer, area);
            let mut note_rects = Vec::new();
            let mut hits = DiffInteractionHits {
                pane,
                interactive: true,
                source: &mut rects,
                notes: &mut note_rects,
            };
            draw_split(
                &mut target,
                area,
                &view,
                &DiffState::default(),
                options(DiffMarkerStyle::Symbols),
                &mut hits,
                &theme,
            );
        }

        assert_eq!(
            rects,
            vec![
                (pane, 0, DiffSide::Old, Rect::new(0, 0, 50, 1)),
                (pane, 1, DiffSide::New, Rect::new(51, 0, 50, 1)),
            ]
        );
    }

    #[test]
    fn split_renders_old_side_notes_with_their_exact_anchor() {
        let theme = Theme::quattro_rally();
        let context = DiffLine {
            kind: DiffLineKind::Context,
            old_line: Some(7),
            new_line: Some(8),
            text: "same".into(),
        };
        let mut view = test_view(vec![context.clone()]);
        view.split_rows.push(crate::diff::rows::SplitRow {
            old: Some(context.clone()),
            new: Some(context),
        });
        let mut state = DiffState::default();
        state.notes.push(crate::diff::ReviewNote {
            id: "note-1".into(),
            review_id: "review".into(),
            author: "user".into(),
            kind: crate::diff::NoteKind::Issue,
            body: "Keep the old behavior".into(),
            anchor: crate::diff::notes::NoteAnchor {
                diff_key: view.key.clone(),
                side: DiffSide::Old,
                start_line: 7,
                end_line: 7,
                context: "same".into(),
                context_sha256: "hash".into(),
            },
            state: NoteState::Open,
            deliveries: Vec::new(),
            revision: 1,
            created_at_ms: 1,
            updated_at_ms: 1,
        });
        let area = Rect::new(0, 0, 101, 5);
        let mut buffer = Buffer::empty(area);
        let mut rects = Vec::new();
        {
            let mut target = RenderTarget::new(&mut buffer, area);
            let mut note_rects = Vec::new();
            let mut hits = DiffInteractionHits {
                pane: crate::ids::PaneId(10),
                interactive: true,
                source: &mut rects,
                notes: &mut note_rects,
            };
            draw_split(
                &mut target,
                area,
                &view,
                &state,
                options(DiffMarkerStyle::Symbols),
                &mut hits,
                &theme,
            );
        }
        let screen: String = buffer.content().iter().map(|cell| cell.symbol()).collect();

        assert!(screen.contains("user note · src/lib.rs L7 · open"));
        assert!(screen.contains("Keep the old behavior"));
    }

    #[test]
    fn marker_styles_offer_symbols_bars_and_both() {
        assert_eq!(
            gutter_markers(DiffLineKind::Addition, DiffMarkerStyle::Symbols),
            (String::new(), "+ ".to_string())
        );
        assert_eq!(
            gutter_markers(DiffLineKind::Deletion, DiffMarkerStyle::Bars),
            ("▎".to_string(), String::new())
        );
        assert_eq!(
            gutter_markers(DiffLineKind::Addition, DiffMarkerStyle::Both),
            ("▎".to_string(), "+ ".to_string())
        );
        assert_eq!(
            gutter_markers(DiffLineKind::Context, DiffMarkerStyle::Bars),
            (" ".to_string(), String::new())
        );

        let theme = Theme::quattro_rally();
        let area = Rect::new(0, 0, 12, 1);
        let render = |marker_style| {
            let mut buffer = Buffer::empty(area);
            let view = test_view(vec![changed_line(DiffLineKind::Addition, "new")]);
            let mut rects = Vec::new();
            {
                let mut target = RenderTarget::new(&mut buffer, area);
                let mut note_rects = Vec::new();
                let mut hits = DiffInteractionHits {
                    pane: crate::ids::PaneId(8),
                    interactive: true,
                    source: &mut rects,
                    notes: &mut note_rects,
                };
                draw_stack(
                    &mut target,
                    area,
                    &view,
                    &DiffState::default(),
                    options(marker_style),
                    &mut hits,
                    &theme,
                );
            }
            buffer
        };
        let bars = render(DiffMarkerStyle::Bars);
        assert_eq!(bars[(0, 0)].symbol(), "▎");
        assert_eq!(bars[(1, 0)].symbol(), "n");
        let both = render(DiffMarkerStyle::Both);
        assert_eq!(both[(0, 0)].symbol(), "▎");
        assert_eq!(both[(1, 0)].symbol(), "+");
    }
}
