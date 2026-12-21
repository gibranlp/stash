use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, BorderType, Clear, List, ListItem, ListState, Paragraph, Wrap},
    Frame,
};
use unicode_width::UnicodeWidthStr;
use crate::app::{App, AppScreen, BulkTagProgress, DestBrowserFocus, InputMode, LIBRARY_REMOVE_FILE_ACTION};
use crate::healer::{HealerScreen, HealScanState, HealLookupState, HealStatus, EDIT_FIELD_NAMES};
use crate::browser::PaneType;
use crate::library::{LibraryPanel, LibrarySort, LibraryState, ScanState, TAG_FIELD_NAMES, BULK_TAG_FIELD_NAMES, DUPLICATED_PLAYLIST, favorite_genre};
use crate::models::{PlaybackStatus, RepeatMode, VisualizerMode};
use crate::search::{matches_image_extension, matches_text_extension};
use image::GenericImageView;
use std::path::PathBuf;
use std::time::Duration;

const CASSETTE_WIDTH: u16 = 15;
const CASSETTE_HEIGHT: u16 = 3;
const INTRO_LOGO: [&str; 2] = [
    "█▀▀ ▀█▀ ▄▀█ █▀▀ █ █",
    "▄██  █  █▀█ ▄██ █▀█",
];

fn cassette_spoke(elapsed: Duration) -> &'static str {
    let spokes = ["-", "\\", "|", "/"];
    spokes[(elapsed.as_millis() / 125 % spokes.len() as u128) as usize]
}

fn cassette_lines(elapsed: Duration) -> [Line<'static>; CASSETTE_HEIGHT as usize] {
    let spoke = cassette_spoke(elapsed);
    [
        Line::from(".-------------."),
        Line::from(format!("| ({spoke})=====({spoke}) |")),
        Line::from(r"'___/_____\___'"),
    ]
}

pub fn render_intro(f: &mut Frame, theme: crate::theme::Theme, elapsed: Duration) {
    let area = f.size();
    let title_style = Style::default().add_modifier(Modifier::BOLD);
    let mut lines: Vec<_> = if area.width as usize >= INTRO_LOGO[0].width() && area.height >= 2 {
        INTRO_LOGO
            .into_iter()
            .zip([theme.accent, theme.accent_alt])
            .map(|(row, color)| Line::styled(row, title_style.fg(color)))
            .collect()
    } else {
        vec![Line::styled("STASH", title_style.fg(theme.accent))]
    };
    let remaining = area.height.saturating_sub(lines.len() as u16);
    let cassette_style = Style::default().fg(theme.accent);
    if area.width >= 41 && remaining >= 10 {
        let spoke = cassette_spoke(elapsed);
        lines.extend([
            Line::default(),
            Line::styled(".---------------------------------------.", cassette_style),
            Line::styled("|  .---------------------------------.  |", cassette_style),
            Line::styled("|  |    .-----.           .-----.    |  |", cassette_style),
            Line::styled(format!("|  |    | ({spoke}) |===========| ({spoke}) |    |  |"), cassette_style),
            Line::styled("|  |    '-----'           '-----'    |  |", cassette_style),
            Line::styled("|  '---------------------------------'  |", cassette_style),
            Line::styled(r"|      /                         \      |", cassette_style),
            Line::styled(r"|  o  /      o           o        \  o  |", cassette_style),
            Line::styled("'----'-----------------------------'----'", cassette_style),
        ]);
    } else if area.width >= CASSETTE_WIDTH && remaining > CASSETTE_HEIGHT {
        lines.push(Line::default());
        lines.extend(cassette_lines(elapsed).map(|line| line.style(cassette_style)));
    }
    let height = area.height.min(lines.len() as u16);
    let top = area.y + (area.height - height) / 2;
    f.render_widget(Paragraph::new(lines).centered(), Rect::new(area.x, top, area.width, height));
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TimedLyricLine {
    timestamp_ms: u64,
    text: String,
}

// Accepts [mm:ss], [mm:ss.xx], [mm:ss.xxx] and the common [mm:ss:xx] variant.
fn parse_lrc_timestamp(value: &str) -> Option<u64> {
    let (minutes, seconds) = value.split_once(':')?;
    let minutes = minutes.trim().parse::<u64>().ok()?;
    let seconds = seconds.trim();
    let seconds = match seconds.split_once(':') {
        Some((whole, fraction)) if !fraction.contains([':', '.']) => format!("{whole}.{fraction}"),
        Some(_) => return None,
        None => seconds.to_string(),
    };
    let seconds = seconds.parse::<f64>().ok()?;
    if !(0.0..60.0).contains(&seconds) {
        return None;
    }
    Some(((minutes as f64 * 60.0 + seconds) * 1000.0).round() as u64)
}

// Enhanced LRC carries per-word <mm:ss.xx> marks; show only the words.
fn strip_word_timestamps(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('<') {
        let Some(close) = rest[open..].find('>').map(|offset| open + offset) else {
            break;
        };
        output.push_str(&rest[..open]);
        if parse_lrc_timestamp(&rest[open + 1..close]).is_none() {
            output.push_str(&rest[open..=close]);
        }
        rest = &rest[close + 1..];
    }
    output.push_str(rest);
    output.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn parse_synced_lyrics(lyrics: &str) -> Option<Vec<TimedLyricLine>> {
    let offset_ms = lyrics
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("[offset:")?
                .strip_suffix(']')?
                .trim()
                .parse::<i64>()
                .ok()
        })
        .unwrap_or(0);
    let mut timed_lines = Vec::new();

    for line in lyrics.lines() {
        let mut remainder = line.trim_start();
        let mut timestamps = Vec::new();
        while let Some(after_open) = remainder.strip_prefix('[') {
            let Some(close) = after_open.find(']') else {
                break;
            };
            let tag = &after_open[..close];
            let Some(timestamp) = parse_lrc_timestamp(tag) else {
                break;
            };
            timestamps.push(timestamp);
            remainder = &after_open[close + 1..];
        }

        for timestamp in timestamps {
            timed_lines.push(TimedLyricLine {
                timestamp_ms: timestamp.saturating_add_signed(offset_ms),
                text: strip_word_timestamps(remainder),
            });
        }
    }

    if timed_lines.is_empty() {
        return None;
    }
    timed_lines.sort_by_key(|line| line.timestamp_ms);
    Some(timed_lines)
}


// Paragraph scrolling uses rendered rows, so count wrapped rows before the
// active lyric instead of assuming every timestamp occupies one screen row.
fn wrapped_lyric_rows(lines: &[Line<'_>], width: u16) -> usize {
    Paragraph::new(lines.to_vec())
        .wrap(ratatui::widgets::Wrap { trim: false })
        .line_count(width)
}

fn synced_lyrics_scroll(lines: &[Line<'_>], active: Option<usize>, inner: Rect) -> usize {
    let Some(active) = active else { return 0 };
    wrapped_lyric_rows(&lines[..active], inner.width)
        .saturating_sub(inner.height as usize / 2)
}


// Bass at both outside edges, rising toward treble in the center. Keep a
// stable frequency order rather than sorting bars by each frame's loudness.
fn balanced_spectrum_curve(bars: &[f32], width: usize) -> Vec<f32> {
    if bars.is_empty() || width == 0 { return Vec::new(); }
    if bars.len() == 1 || width <= 2 { return vec![bars[0]; width]; }
    let n = bars.len();
    let half = (width - 1) / 2;
    let at = |i: isize| bars[i.clamp(0, n as isize - 1) as usize];
    (0..width).map(|x| {
        let from_edge = x.min(width - 1 - x);
        let pos = from_edge as f32 / half as f32 * (n - 1) as f32;
        let i = pos.floor() as isize;
        let t = pos - i as f32;
        let (p0, p1, p2, p3) = (at(i - 1), at(i), at(i + 1), at(i + 2));
        let t2 = t * t;
        let t3 = t2 * t;
        (0.5 * (2.0 * p1 + (p2 - p0) * t
            + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * t2
            + (3.0 * p1 - p0 - 3.0 * p2 + p3) * t3)).clamp(0.0, 1.0)
    }).collect()
}

/// Single-line lists only construct the rows the terminal can display.
fn centered_list_window(total: usize, selected: usize, height: usize) -> std::ops::Range<usize> {
    let selected = selected.min(total.saturating_sub(1));
    let start = selected.saturating_sub(height / 2).min(total.saturating_sub(height));
    start..start.saturating_add(height).min(total)
}

fn render_list_window(f: &mut Frame, list: List<'_>, area: Rect,
    state: &mut ratatui::widgets::ListState, window: &std::ops::Range<usize>) {
    *state.offset_mut() = window.start;
    let selected = state.selected().filter(|i| window.contains(i)).map(|i| i - window.start);
    let mut local = ratatui::widgets::ListState::default().with_selected(selected);
    f.render_stateful_widget(list, area, &mut local);
}

pub fn render(f: &mut Frame, app: &mut App) {
    // Snapshot the active SpectrumOS-derived theme for this frame so every render
    // helper below (many take no `App` at all — popups, the help screen, ...) can
    // read it via `crate::theme::current()`.
    crate::theme::set_current(app.theme);
    if app.input_mode == InputMode::FullscreenVisualizer {
        let audio = app.audio.shared_state.lock().unwrap().clone();
        render_visualizer(f, f.size(), &audio, app.config.visualizer_mode, app.config.visualizer_decay, true);
        return;
    }
    let playing = app.audio.shared_state.lock().unwrap().status == PlaybackStatus::Playing;
    app.vinyl_clock.update(std::time::Instant::now(), playing);
    let show_player_and_vis = app.shows_player();
    let show_header = app.screen == AppScreen::Browser;
    let update_state = app.update.lock().unwrap().clone();
    let show_update_status = app.notification.is_some() || !matches!(update_state, crate::updater::UpdateProgress::Idle);

    // El layout cambia dependiendo de si estamos en la pantalla del queue o no
    let constraints = if show_player_and_vis {
        vec![
            Constraint::Length(0),
            Constraint::Min(5),
            Constraint::Length(5),
            Constraint::Length(2),
            Constraint::Length(u16::from(show_update_status)),
        ]
    } else if show_header {
        vec![
            Constraint::Length(3),
            Constraint::Min(5),
            Constraint::Length(1),
            Constraint::Length(2),
        ]
    } else {
        vec![
            Constraint::Length(0),
            Constraint::Min(5),
            Constraint::Length(1),
            Constraint::Length(2),
        ]
    };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .margin(0)
        .constraints(constraints)
        .split(f.size());

    if show_header {
        let current_dir_str = app.browser.current_dir.to_string_lossy();
        let header_text = format!(" Stash | Path: {} ", current_dir_str);
        let header_block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(crate::theme::current().muted));
        let version = format!(" v{} ", env!("CARGO_PKG_VERSION"));
        // The installed version stays visible on the right; a long path is cut short instead.
        let header_parts = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(0), Constraint::Length(version.width() as u16)])
            .split(header_block.inner(chunks[0]));
        f.render_widget(header_block, chunks[0]);
        f.render_widget(
            Paragraph::new(Span::styled(&header_text, Style::default().fg(crate::theme::current().warning).add_modifier(Modifier::BOLD))),
            header_parts[0],
        );
        f.render_widget(
            Paragraph::new(Span::styled(version, Style::default().fg(crate::theme::current().muted))),
            header_parts[1],
        );
    }

    f.render_widget(Clear, chunks[1]);
    let mut vis_rect: Option<Rect> = None;
    match app.screen {
        AppScreen::Browser => {
            // Jalamos todo el estado de audio en un solo lock para no bloquearnos dos veces
            let (browser_progress, current_playing_path) = {
                let state = app.audio.shared_state.lock().unwrap();
                let active = matches!(state.status, PlaybackStatus::Playing | PlaybackStatus::Paused);
                let progress = if active && state.duration_secs > 0 {
                    let status_icon = if matches!(state.status, PlaybackStatus::Playing) { "▶" } else { "⏸" };
                    let track_name = if let Some(ref meta) = state.metadata {
                        let title = meta.title.as_deref().unwrap_or("Unknown");
                        let artist = meta.artist.as_deref().unwrap_or("Unknown");
                        format!("{} - {}", artist, title)
                    } else if let Some(ref path) = state.current_track {
                        path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_else(|| "Unknown".to_string())
                    } else {
                        "Unknown".to_string()
                    };
                    Some((status_icon, track_name, state.elapsed_secs, state.duration_secs))
                } else {
                    None
                };
                let playing = if active { state.current_track.clone() } else { None };
                (progress, playing)
            };

            // Si hay algo reproduciéndose, le robamos una línea abajo para la barra de progreso
            let (browser_content_area, browser_progress_area) = if browser_progress.is_some() {
                let v = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([Constraint::Min(3), Constraint::Length(1)])
                    .split(chunks[1]);
                (v[0], Some(v[1]))
            } else {
                (chunks[1], None)
            };

            let has_preview = if !app.browser.files.is_empty() && app.browser.file_index < app.browser.files.len() {
                let path = &app.browser.files[app.browser.file_index].path;
                matches_image_extension(path) || matches_text_extension(path)
            } else {
                false
            };

            let browser_chunks = if has_preview {
                Layout::default()
                    .direction(Direction::Horizontal)
                    .constraints([
                        Constraint::Percentage(40),
                        Constraint::Percentage(60)
                    ].as_ref())
                    .split(browser_content_area)
            } else {
                Layout::default()
                    .direction(Direction::Horizontal)
                    .constraints([
                        Constraint::Percentage(100)
                    ].as_ref())
                    .split(browser_content_area)
            };

            let (tree_area, preview_area) = if has_preview {
                (browser_chunks[0], Some(browser_chunks[1]))
            } else {
                (browser_chunks[0], None)
            };

            // Si hay unidades externas conectadas, les damos un panel abajo del árbol
            let (tree_area, devices_panel_area) = if !app.external_drives.is_empty() || !app.mtp_phones.is_empty() {
                // Fixed 2 content rows; columns expand horizontally to fit many drives
                let panel_height = 4u16;
                let v = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([Constraint::Min(3), Constraint::Length(panel_height)])
                    .split(tree_area);
                (v[0], Some(v[1]))
            } else {
                (tree_area, None)
            };

            let is_files_focused = app.browser.focused_pane == PaneType::Files
                && app.input_mode == InputMode::Normal;
            let file_border_style = if is_files_focused {
                Style::default().fg(crate::theme::current().accent)
            } else {
                Style::default().fg(crate::theme::current().muted)
            };
            let file_border_type = if is_files_focused {
                BorderType::Double
            } else {
                BorderType::Plain
            };

            // Ojo: si el search está activo, pintamos los resultados del search en lugar de los archivos normales
            let files_to_render = if app.search.active {
                &app.search.results
            } else {
                &app.browser.files
            };
            let file_index_to_use = if app.search.active {
                app.search.selected_index
            } else {
                app.browser.file_index
            };

            // Sacamos selected_paths antes del closure para evitar conflicto de borrows con files_to_render
            let selected_paths = &app.browser.selected_paths;

            let file_window = centered_list_window(files_to_render.len(), file_index_to_use,
                tree_area.height.saturating_sub(2) as usize);
            app.browser.folder_sizes.request(
                files_to_render[file_window.clone()].iter()
                    .filter(|file| file.is_dir)
                    .map(|file| file.path.as_path()),
            );
            let file_list_items: Vec<ListItem> = files_to_render
                .iter()
                .enumerate()
                .skip(file_window.start).take(file_window.len())
                .map(|(idx, file)| {
                    let is_highlighted = idx == file_index_to_use;
                    let is_now_playing = current_playing_path.as_ref().map(|p| p == &file.path).unwrap_or(false);
                    let is_in_range = if let Some(start) = app.browser.shift_start {
                        let min = start.min(file_index_to_use);
                        let max = start.max(file_index_to_use);
                        idx >= min && idx <= max
                    } else {
                        false
                    };

                    let prefix = if is_highlighted {
                        "> "
                    } else if is_in_range {
                        "» "
                    } else {
                        "  "
                    };

                    // Los marcadores de selección tienen lógica especial para carpetas:
                    // [*] = la carpeta entera está seleccionada
                    // [-] = no está seleccionada pero tiene archivos adentro seleccionados
                    let (select_marker, select_style) = if is_now_playing {
                        ("[♪] ", Style::default().fg(crate::theme::current().success))
                    } else if file.is_dir {
                        if file.is_selected {
                            ("[*] ", Style::default().fg(crate::theme::current().accent))
                        } else {
                            let has_any = selected_paths
                                .iter()
                                .any(|p| p != &file.path && p.starts_with(&file.path));
                            if has_any {
                                ("[-] ", Style::default().fg(crate::theme::current().warning))
                            } else {
                                ("[ ] ", Style::default().fg(crate::theme::current().muted))
                            }
                        }
                    } else if file.is_selected {
                        ("[*] ", Style::default().fg(crate::theme::current().success))
                    } else {
                        ("[ ] ", Style::default().fg(crate::theme::current().muted))
                    };

                    let indent = "  ".repeat(file.depth);
                    let expand_icon = if file.is_dir {
                        if file.is_expanded { "▼ " } else { "▶ " }
                    } else {
                        "  "
                    };
                    let display_name = format!("{}{}{}", indent, expand_icon, file.name);

                    let filename_style = if is_now_playing {
                        Style::default().fg(crate::theme::current().success).add_modifier(Modifier::BOLD)
                    } else if is_highlighted {
                        Style::default().fg(crate::theme::current().accent).add_modifier(Modifier::BOLD)
                    } else if is_in_range {
                        Style::default().fg(crate::theme::current().accent)
                    } else if file.is_dir {
                        Style::default().fg(crate::theme::current().accent_alt).add_modifier(Modifier::BOLD)
                    } else if file.is_selected {
                        Style::default().fg(crate::theme::current().success)
                    } else {
                        Style::default().fg(crate::theme::current().foreground)
                    };

                    let theme = crate::theme::current();
                    let (dir_label, size, size_color) = if file.is_dir {
                        match app.browser.folder_sizes.get(&file.path) {
                            Some(Some(bytes)) => ("DIR ", compact_folder_size(bytes), theme.accent),
                            Some(None) => ("DIR ", "?".to_owned(), theme.muted),
                            None => ("DIR ", "…".to_owned(), theme.muted),
                        }
                    } else {
                        ("", format_size(file.size), theme.accent)
                    };

                    let available = usize::from(tree_area.width).saturating_sub(8);
                    let (dir_label, size) = if file.is_dir && dir_label.width() + size.width() > available {
                        ("DIR", String::new())
                    } else {
                        (dir_label, size)
                    };
                    let size_width = dir_label.width() + size.width();
                    let name_width = available.saturating_sub(size_width + 1);
                    let display_name = truncate_cells(&display_name, name_width);
                    let padding = available.saturating_sub(display_name.width() + size_width);
                    ListItem::new(Line::from(vec![
                        Span::styled(prefix, if is_highlighted || is_in_range { Style::default().fg(crate::theme::current().accent) } else { Style::default() }),
                        Span::styled(select_marker, select_style),
                        Span::styled(display_name, filename_style),
                        Span::raw(" ".repeat(padding)),
                        Span::styled(dir_label, Style::default().fg(theme.muted)),
                        Span::styled(size, Style::default().fg(size_color)),
                    ]))
                })
                .collect();

            let pane_title = if app.search.active {
                format!(" Search Results{} (query: {}) ", if app.search.loading { " — searching…" } else { "" }, app.search.query)
            } else {
                format!(" Explorer: {} ", app.browser.current_dir.to_string_lossy())
            };

            let files_list = List::new(file_list_items)
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_type(file_border_type)
                        .border_style(file_border_style)
                        .title(pane_title),
                );

            app.files_list_state.select(Some(file_index_to_use));
            render_list_window(f, files_list, tree_area, &mut app.files_list_state, &file_window);

            if let Some(panel_area) = devices_panel_area {
                let inner_w = panel_area.width.saturating_sub(2) as usize;
                let names = app.mtp_phones.iter().map(|phone| phone.name.as_str().into())
                    .chain(app.external_drives.iter().map(|path| {
                        path.file_name().map_or_else(|| path.to_string_lossy(), |name| name.to_string_lossy())
                    }))
                    .collect::<Vec<_>>();
                let max_name = names.iter().map(|name| name.width()).max().unwrap_or(6);
                let col_w = (max_name + 4).clamp(8, 32).min(inner_w.max(4));
                let num_cols = (inner_w / col_w).max(1);
                let drive_names = names.iter()
                    .map(|name| truncate_cells(name, col_w - 4))
                    .collect::<Vec<_>>();

                let lines: Vec<Line> = drive_names.chunks(num_cols).map(|row| {
                    let mut spans: Vec<Span> = Vec::new();
                    for name in row {
                        let padded = format!("{:<width$}", name, width = col_w.saturating_sub(4));
                        spans.push(Span::styled(" \u{f0a0} ", Style::default().fg(crate::theme::current().warning)));
                        spans.push(Span::styled(padded, Style::default().fg(crate::theme::current().foreground)));
                    }
                    Line::from(spans)
                }).collect();

                let drives_para = Paragraph::new(lines).block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_type(BorderType::Plain)
                        .border_style(Style::default().fg(crate::theme::current().muted))
                        .title(Span::styled(
                            if app.mtp_phones.is_empty() { " Drives [E] " } else { " Drives [E] · Phones [M] " },
                            Style::default().fg(crate::theme::current().warning).add_modifier(Modifier::BOLD),
                        )),
                );
                f.render_widget(drives_para, panel_area);
            }

            if let Some(area) = preview_area {
                let is_preview_focused = app.browser.focused_pane == PaneType::Preview
                    && app.input_mode == InputMode::Normal;
                let preview_border_style = if is_preview_focused {
                    Style::default().fg(crate::theme::current().accent)
                } else {
                    Style::default().fg(crate::theme::current().muted)
                };
                let preview_border_type = if is_preview_focused {
                    BorderType::Double
                } else {
                    BorderType::Plain
                };

                let file_path = app.browser.files[app.browser.file_index].path.clone();
                let is_text = matches_text_extension(&file_path);

                let title = if is_text {
                    " Code Preview (Scroll: j/k / PgUp/PgDn / Arrows) ".to_string()
                } else {
                    let proto_str = if let Some(ref picker) = app.picker {
                        format!("{:?}", picker.protocol_type)
                    } else {
                        "None".to_string()
                    };
                    format!(" Image Preview [{}] ", proto_str)
                };

                let preview_block = Block::default()
                    .borders(Borders::ALL)
                    .border_type(preview_border_type)
                    .border_style(preview_border_style)
                    .title(title);

                let inner_area = preview_block.inner(area);
                f.render_widget(preview_block, area);

                if is_text {
                    render_text_preview(f, app, inner_area, &file_path);
                } else {
                    render_image_preview(f, app, inner_area, &file_path);
                }
            }

            if let (Some(pb_area), Some((status_icon, track_name, elapsed, duration))) =
                (browser_progress_area, browser_progress)
            {
                let progress = (elapsed as f32 / duration as f32).min(1.0);
                let elapsed_str = format_time(elapsed);
                let duration_str = format_time(duration);
                let time_str = format!(" {} {}/{} ", status_icon, elapsed_str, duration_str);
                let time_width = time_str.chars().count() as u16;
                let bar_width = pb_area.width.saturating_sub(time_width + 2) as usize;
                let filled = (progress * bar_width as f32) as usize;
                let bar_str = format!(
                    "{}{}",
                    "█".repeat(filled),
                    "░".repeat(bar_width.saturating_sub(filled))
                );
                let max_name_width = pb_area.width.saturating_sub(time_width + bar_width as u16 + 4) as usize;
                let truncated_name: String = track_name.chars().take(max_name_width).collect();
                let pb_line = Line::from(vec![
                    Span::styled(time_str, Style::default().fg(crate::theme::current().muted)),
                    Span::styled(bar_str, Style::default().fg(crate::theme::current().accent)),
                    Span::styled(format!("  {}", truncated_name), Style::default().fg(crate::theme::current().muted)),
                ]);
                f.render_widget(Paragraph::new(pb_line), pb_area);
            }
        }
        AppScreen::Queue => {
            let (active_track, metadata, lyrics_state, elapsed_ms) = {
                let state = app.audio.shared_state.lock().unwrap();
                (
                    state.current_track.clone(),
                    state.metadata.clone(),
                    state.lyrics_state.clone(),
                    state.elapsed_millis,
                )
            };

            let queue_chunks = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Percentage(25),
                    Constraint::Percentage(50),
                    Constraint::Percentage(25),
                ])
                .split(chunks[1]);

            let queue_border_style = Style::default().fg(crate::theme::current().accent);
            let filtered_indices = app.get_filtered_queue_indices();

            // Center column: queue list on top, visualizer fills the rest
            let center_chunks = split_list_and_visualizer(queue_chunks[1], filtered_indices.len());
            vis_rect = Some(center_chunks[1]);

            let queue_window = centered_list_window(filtered_indices.len(), app.queue_selected_index,
                center_chunks[0].height.saturating_sub(2) as usize);
            let queue_list_items: Vec<ListItem> = filtered_indices
                .iter()
                .enumerate()
                .skip(queue_window.start).take(queue_window.len())
                .map(|(idx, &(_, orig_idx))| {
                    let queue_path = app.queue.items[orig_idx].clone();
                    let duration = app.queue.duration(&queue_path).map(format_time)
                        .unwrap_or_else(|| "--:--".into());
                    let path = &queue_path;
                    let name = path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "Unknown".to_string());
                    let is_highlighted = idx == app.queue_selected_index;
                    let is_playing_track = Some(path) == active_track.as_ref();

                    let prefix = if is_highlighted { "> " } else { "  " };
                    let playing_marker = if is_playing_track { "=> " } else { "   " };

                    let text_style = if is_playing_track {
                        Style::default().fg(crate::theme::current().success).add_modifier(Modifier::BOLD)
                    } else if is_highlighted {
                        Style::default().fg(crate::theme::current().accent).add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(crate::theme::current().foreground)
                    };

                    let name = right_aligned_duration(&name, &duration,
                        center_chunks[0].width.saturating_sub(2 + 14) as usize);
                    ListItem::new(Line::from(vec![
                        Span::styled(prefix, Style::default().fg(crate::theme::current().accent)),
                        Span::styled(playing_marker, Style::default().fg(crate::theme::current().success)),
                        Span::styled(if app.queue_selected_paths.contains(path) { "[*] " } else { "    " }, Style::default().fg(crate::theme::current().accent)),
                        Span::styled(format!("{:03}. ", orig_idx + 1), Style::default().fg(crate::theme::current().muted)),
                        Span::styled(name, text_style),
                    ]))
                })
                .collect();

            let pane_title = if app.search.active && !app.search.query.is_empty() {
                format!(" Playback Queue (filtered: {}) [Q] ", app.search.query)
            } else {
                " Playback Queue [Q] ".to_string()
            };

            let queue_list = List::new(queue_list_items)
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_type(BorderType::Double)
                        .border_style(queue_border_style)
                        .title(pane_title),
                );

            app.queue_list_state.select(Some(app.queue_selected_index));
            render_list_window(f, queue_list, center_chunks[0], &mut app.queue_list_state, &queue_window);

            let info_block = Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(crate::theme::current().accent_alt))
                .title(" Track Information ");

            let info_inner = info_block.inner(queue_chunks[0]);
            f.render_widget(info_block, queue_chunks[0]);

            if active_track.is_some() {
                let info_subchunks = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([
                        Constraint::Length(12),
                        Constraint::Min(5),
                    ])
                    .split(info_inner);

                let cover_path = app.current_cover_path.clone();
                if let Some(ref c_path) = cover_path {
                    render_cover_preview(f, app, info_subchunks[0], c_path);
                } else {
                    let placeholder = Paragraph::new(vec![
                        Line::from(""),
                        Line::from(Span::styled("  [ No Album Art ]", Style::default().fg(crate::theme::current().muted))),
                    ]);
                    f.render_widget(placeholder, info_subchunks[0]);
                }

                let mut meta_lines = Vec::new();
                if let Some(ref meta) = metadata {
                    let title = meta.title.clone().unwrap_or_else(|| "Unknown".to_string());
                    let artist = meta.artist.clone().unwrap_or_else(|| "Unknown".to_string());
                    let album = meta.album.clone().unwrap_or_else(|| "Unknown".to_string());
                    let track = meta.track.map(|t| t.to_string()).unwrap_or_else(|| "Unknown".to_string());
                    let genre = meta.genre.clone().unwrap_or_else(|| "Unknown".to_string());
                    let year = meta.year.map(|y| y.to_string()).unwrap_or_else(|| "Unknown".to_string());

                    let bitrate = meta.bitrate.map(|b| format!("{} kbps", b)).unwrap_or_else(|| "Unknown".to_string());
                    let sample_rate = meta.sample_rate.map(|s| format!("{} Hz", s)).unwrap_or_else(|| "Unknown".to_string());
                    let length = meta.duration_secs.map(|d| format!("{}:{:02}", d / 60, d % 60)).unwrap_or_else(|| "Unknown".to_string());
                    let codec = meta.codec.clone().unwrap_or_else(|| "Unknown".to_string());

                    meta_lines.push(Line::from(vec![
                        Span::styled(" Title:       ", Style::default().fg(crate::theme::current().accent)),
                        Span::styled(title, Style::default().fg(crate::theme::current().foreground).add_modifier(Modifier::BOLD)),
                    ]));
                    meta_lines.push(Line::from(vec![
                        Span::styled(" Artist:      ", Style::default().fg(crate::theme::current().accent)),
                        Span::styled(artist, Style::default().fg(crate::theme::current().warning)),
                    ]));
                    meta_lines.push(Line::from(vec![
                        Span::styled(" Album:       ", Style::default().fg(crate::theme::current().accent)),
                        Span::styled(album, Style::default().fg(crate::theme::current().foreground)),
                    ]));
                    meta_lines.push(Line::from(vec![
                        Span::styled(" Track:       ", Style::default().fg(crate::theme::current().accent)),
                        Span::styled(track, Style::default().fg(crate::theme::current().success)),
                    ]));
                    meta_lines.push(Line::from(vec![
                        Span::styled(" Genre:       ", Style::default().fg(crate::theme::current().accent)),
                        Span::styled(genre, Style::default().fg(crate::theme::current().accent_alt)),
                    ]));
                    meta_lines.push(Line::from(vec![
                        Span::styled(" Year:        ", Style::default().fg(crate::theme::current().accent)),
                        Span::styled(year, Style::default().fg(crate::theme::current().warning)),
                    ]));
                    meta_lines.push(Line::from(vec![
                        Span::styled(" Length:      ", Style::default().fg(crate::theme::current().accent)),
                        Span::styled(length, Style::default().fg(crate::theme::current().foreground)),
                    ]));
                    meta_lines.push(Line::from(vec![
                        Span::styled(" Bitrate:     ", Style::default().fg(crate::theme::current().accent)),
                        Span::styled(bitrate, Style::default().fg(crate::theme::current().error)),
                    ]));
                    meta_lines.push(Line::from(vec![
                        Span::styled(" Sample Rate: ", Style::default().fg(crate::theme::current().accent)),
                        Span::styled(sample_rate, Style::default().fg(crate::theme::current().accent_alt)),
                    ]));
                    meta_lines.push(Line::from(vec![
                        Span::styled(" Codec:       ", Style::default().fg(crate::theme::current().accent)),
                        Span::styled(codec, Style::default().fg(crate::theme::current().foreground)),
                    ]));
                } else {
                    meta_lines.push(Line::from(""));
                    meta_lines.push(Line::from(Span::styled("  Reading metadata...", Style::default().fg(crate::theme::current().warning))));
                }

                let meta_para = Paragraph::new(meta_lines)
                    .wrap(ratatui::widgets::Wrap { trim: false });
                f.render_widget(meta_para, info_subchunks[1]);
            } else {
                let placeholder = Paragraph::new(vec![
                    Line::from(""),
                    Line::from(Span::styled("  No track loaded", Style::default().fg(crate::theme::current().muted).add_modifier(Modifier::ITALIC))),
                    Line::from(Span::styled("  Select an audio file from the Browser to play.", Style::default().fg(crate::theme::current().muted))),
                ]);
                f.render_widget(placeholder, info_inner);
            }

            let lyrics_block = Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(crate::theme::current().muted))
                .title(" Lyrics ");

            use crate::models::LyricsState;
            let mut lyrics_highlight = None;
            let lyrics_para = if active_track.is_none() {
                Paragraph::new(vec![
                    Line::from(""),
                    Line::from(Span::styled(
                        "  No track loaded",
                        Style::default()
                            .fg(crate::theme::current().muted)
                            .add_modifier(Modifier::ITALIC),
                    )),
                ])
                .block(lyrics_block)
            } else {
                match &lyrics_state {
                    LyricsState::Found(text) => {
                        if let Some(timed_lines) = parse_synced_lyrics(text) {
                            let active_line = timed_lines
                                .iter()
                                .rposition(|line| line.timestamp_ms <= elapsed_ms);
                            let lyrics_lines: Vec<Line> = timed_lines
                                .iter()
                                .enumerate()
                                .map(|(index, line)| {
                                    let is_active = active_line == Some(index);
                                    let prefix = if is_active { "▶ " } else { "  " };
                                    let style = if is_active {
                                        Style::default()
                                            .fg(crate::theme::current().background)
                                            .bg(crate::theme::current().accent)
                                            .add_modifier(Modifier::BOLD)
                                    } else if active_line.is_some_and(|active| index < active) {
                                        Style::default().fg(crate::theme::current().foreground)
                                    } else {
                                        Style::default().fg(crate::theme::current().muted)
                                    };
                                    Line::from(format!("{prefix}{}", line.text)).style(style)
                                })
                                .collect();
                            let inner = lyrics_block.inner(queue_chunks[2]);
                            let scroll = synced_lyrics_scroll(&lyrics_lines, active_line, inner);
                            if let Some(active) = active_line {
                                let row = wrapped_lyric_rows(&lyrics_lines[..active], inner.width)
                                    .saturating_sub(scroll.min(u16::MAX as usize));
                                let height = wrapped_lyric_rows(&lyrics_lines[active..=active], inner.width)
                                    .min((inner.height as usize).saturating_sub(row));
                                lyrics_highlight = Some(Rect::new(inner.x, inner.y.saturating_add(row as u16), inner.width, height as u16));
                            }
                            Paragraph::new(lyrics_lines)
                                .block(lyrics_block)
                                .scroll((scroll.min(u16::MAX as usize) as u16, 0))
                                .wrap(ratatui::widgets::Wrap { trim: false })
                        } else {
                            let lyrics_lines: Vec<Line> = text
                                .lines()
                                .map(|line| {
                                    Line::from(Span::styled(
                                        line,
                                        Style::default().fg(crate::theme::current().foreground),
                                    ))
                                })
                                .collect();
                            Paragraph::new(lyrics_lines)
                                .block(lyrics_block)
                                .scroll((app.lyrics_scroll_offset as u16, 0))
                                .wrap(ratatui::widgets::Wrap { trim: false })
                        }
                    }
                    LyricsState::Loading => Paragraph::new(vec![
                        Line::from(""),
                        Line::from(Span::styled(
                            "  Loading metadata...",
                            Style::default().fg(crate::theme::current().warning),
                        )),
                    ])
                    .block(lyrics_block),
                    LyricsState::Fetching => Paragraph::new(vec![
                        Line::from(""),
                        Line::from(Span::styled(
                            "  Fetching lyrics online...",
                            Style::default().fg(crate::theme::current().accent),
                        )),
                    ])
                    .block(lyrics_block),
                    LyricsState::NotFound => Paragraph::new(vec![
                        Line::from(""),
                        Line::from(Span::styled(
                            "  This song doesn't have lyrics.",
                            Style::default()
                                .fg(crate::theme::current().foreground)
                                .add_modifier(Modifier::ITALIC),
                        )),
                        Line::from(""),
                        Line::from(Span::styled(
                            "  None of the lyrics sources (LRCLIB, NetEase, lyrics.ovh) know this track.",
                            Style::default().fg(crate::theme::current().muted),
                        )),
                        Line::from(Span::styled(
                            "  If it should have lyrics, check its title and artist tags, or add a matching .lrc/.txt file.",
                            Style::default().fg(crate::theme::current().muted),
                        )),
                    ])
                    .block(lyrics_block)
                    .wrap(ratatui::widgets::Wrap { trim: false }),
                    LyricsState::Retrying { message, retry_at, attempt, max_attempts } => {
                        let seconds = retry_at
                            .saturating_duration_since(std::time::Instant::now())
                            .as_secs_f32()
                            .ceil() as u64;
                        Paragraph::new(vec![
                            Line::from(""),
                            Line::from(Span::styled(
                                "  Couldn't load lyrics yet.",
                                Style::default().fg(crate::theme::current().warning),
                            )),
                            Line::from(Span::styled(
                                format!("  {message}"),
                                Style::default().fg(crate::theme::current().muted),
                            )),
                            Line::from(""),
                            Line::from(Span::styled(
                                format!("  Retrying in {seconds}s (attempt {attempt} of {max_attempts})..."),
                                Style::default().fg(crate::theme::current().accent),
                            )),
                        ])
                        .block(lyrics_block)
                        .wrap(ratatui::widgets::Wrap { trim: false })
                    }
                    LyricsState::Error(msg) => Paragraph::new(vec![
                        Line::from(""),
                        Line::from(Span::styled(
                            "  Lyrics aren't available right now.",
                            Style::default().fg(crate::theme::current().error),
                        )),
                        Line::from(Span::styled(
                            format!("  {msg}"),
                            Style::default().fg(crate::theme::current().muted),
                        )),
                        Line::from(Span::styled(
                            "  Play the track again to retry.",
                            Style::default().fg(crate::theme::current().muted),
                        )),
                    ])
                    .block(lyrics_block)
                    .wrap(ratatui::widgets::Wrap { trim: false }),
                }
            };
            f.render_widget(lyrics_para, queue_chunks[2]);
            if let Some(area) = lyrics_highlight {
                f.buffer_mut().set_style(area, Style::default()
                    .fg(crate::theme::current().background)
                    .bg(crate::theme::current().accent)
                    .add_modifier(Modifier::BOLD));
            }
        }
        AppScreen::Library => {
            render_library(f, app, chunks[1]);
        }
        AppScreen::Healer => {
            render_healer(f, app, chunks[1]);
        }
        AppScreen::Podcasts => {
            render_podcasts(f, app, chunks[1]);
        }
        AppScreen::Radio => {
            vis_rect = Some(render_radio(f, app, chunks[1]));
        }
    }

    if show_player_and_vis {
        let audio_state = app.audio.shared_state.lock().unwrap().clone();
        let theme = crate::theme::current();
        let player_block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme.muted))
            .title(if app.screen == AppScreen::Queue { " Audio Player · e Equalizer " } else { " Audio Player " });
        let mut text_area = player_block.inner(chunks[2]);
        let cassette_area = (text_area.width >= 64 && text_area.height >= CASSETTE_HEIGHT).then(|| {
            text_area.width -= CASSETTE_WIDTH + 2;
            Rect::new(text_area.right() + 1, text_area.y, CASSETTE_WIDTH, CASSETTE_HEIGHT)
        });

        let now_playing_title = if let Some(ref radio) = audio_state.radio {
            match radio.songs.first() {
                Some(song) => format!("{} — {} - {}", radio.station.name, song.artist, song.title),
                None => radio.station.name.to_string(),
            }
        } else if let Some(ref meta) = audio_state.metadata {
            let title = meta.title.as_deref().unwrap_or("Unknown Track");
            let artist = meta.artist.as_deref().unwrap_or("Unknown Artist");
            format!("{} - {}", artist, title)
        } else if let Some(ref path) = audio_state.current_track {
            path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_else(|| "Unknown".to_string())
        } else {
            "Stopped".to_string()
        };

        let play_status_label = match (audio_state.status, &audio_state.radio) {
            (_, Some(radio)) if radio.connecting => "[TUNING]",
            (PlaybackStatus::Playing, Some(_)) => "[LIVE]",
            (PlaybackStatus::Playing, None) => "[NOW]",
            (PlaybackStatus::Paused, _) => "[PAUSED]",
            (PlaybackStatus::Stopped, _) => "[STOPPED]",
        };

        let elapsed = format_time(audio_state.elapsed_secs);
        let duration = format_time(audio_state.duration_secs);

        let progress_percentage = if audio_state.duration_secs > 0 {
            (audio_state.elapsed_secs as f32 / audio_state.duration_secs as f32).min(1.0)
        } else {
            0.0
        };
        let bar_width = text_area.width.saturating_sub(38) as usize;
        let filled_width = (progress_percentage * bar_width as f32) as usize;
        let progress_bar_str = format!(
            "[{}{}]",
            "=".repeat(filled_width),
            "-".repeat(bar_width.saturating_sub(filled_width))
        );

        let (status_title_line, progress_line) = if let Some(ref radio) = audio_state.radio {
            (
                format!(" {}  {}  (radio: {})", play_status_label, now_playing_title, radio.station.genre.to_lowercase()),
                format!(" ● LIVE  {} tuned in  ·  SomaFM · MP3 128 kbps ", elapsed),
            )
        } else {
            (
                format!(
                    " {}  {}  (repeat: {}, shuffle: {})",
                    play_status_label,
                    now_playing_title,
                    match audio_state.repeat {
                        RepeatMode::Off => "off",
                        RepeatMode::All => "all",
                        RepeatMode::One => "1",
                    },
                    if audio_state.shuffle { "on" } else { "off" }
                ),
                format!(" {} {} / {} ", progress_bar_str, elapsed, duration),
            )
        };

        let info_line = format!(
            " Volume: {}%    Selected: {}    Queue: {}",
            audio_state.volume,
            app.browser.selected_paths.len(),
            app.queue.items.len()
        );

        let mut player_lines = vec![
            Line::from(vec![Span::styled(status_title_line, Style::default().fg(crate::theme::current().success).add_modifier(Modifier::BOLD))]),
            Line::from(vec![Span::styled(progress_line, Style::default().fg(crate::theme::current().accent))]),
            Line::from(vec![Span::styled(info_line, Style::default().fg(crate::theme::current().warning))]),
        ];

        if let Some(ref dev_err) = audio_state.device_error {
            let error_msg = format!(" [Audio Error: {}]", dev_err);
            player_lines.push(Line::from(vec![Span::styled(error_msg, Style::default().fg(crate::theme::current().error).add_modifier(Modifier::BOLD))]));
        }

        let player_text = player_lines;

        if let Some(vis_area) = vis_rect {
            render_visualizer(f, vis_area, &audio_state, app.config.visualizer_mode, app.config.visualizer_decay, false);
        }

        f.render_widget(player_block, chunks[2]);
        f.render_widget(Paragraph::new(player_text), text_area);
        if let Some(area) = cassette_area {
            let elapsed = match audio_state.status {
                PlaybackStatus::Stopped => Duration::ZERO,
                _ => app.vinyl_clock.elapsed(),
            };
            let color = if playing { theme.accent } else { theme.muted };
            let cassette = Paragraph::new(cassette_lines(elapsed).to_vec())
                .centered()
                .style(Style::default().fg(color));
            f.render_widget(cassette, area);
        }
    }

    let theme = crate::theme::current();
    let key = |text: &'static str| Span::styled(text, Style::default().fg(theme.background).bg(theme.accent));
    let label = |text: &'static str| Span::styled(text, Style::default().fg(theme.foreground));
    let mut tabs = Vec::new();
    for (number, name, screen) in AppScreen::TABS {
        let active = app.screen == screen;
        tabs.push(Span::styled(format!(" {number} "), if active {
            Style::default().fg(theme.background).bg(theme.accent)
        } else { Style::default().fg(theme.muted) }));
        if active {
            tabs.push(Span::styled(format!(" {name} "), Style::default().fg(if active { theme.foreground } else { theme.muted })));
        }
    }
    let actions = if app.shows_player() {
        let mut actions = vec![key(" Space/p "), label(" ▶/Ⅱ "), key(" s "), label(" ■ "),
            key(" n/b "), label(" »/« "), key(" +/- "), label(" ♪ "), key(" / "), label(" ⌕ ")];
        match app.screen {
            AppScreen::Queue => actions.extend([key(" r/z "), label(" ↻/⤨ "), key(" v "), label(" ▂▄▆ "), key(" V "), label(" Fullscreen ")]),
            AppScreen::Radio => actions.extend([key(" f/F "), label(" ★/≡ "), key(" v "), label(" ▂▄▆ ")]),
            AppScreen::Podcasts => actions.extend([key(" f/F "), label(" ★/≡ "), key(" R "), label(" ↻ "),
                key(" o "), label(" ↕ "), key(" a "), label(" +↗ "), key(" d "), label(" ↓ ")]),
            _ => {}
        }
        actions.extend([key(" ? "), label(" ? ")]); actions
    } else {
        match app.screen {
            AppScreen::Browser => vec![key(" Space "), label(" ✓ "), key(" Q "), label(" ▶ "),
                key(" v "), label(" ⧉ "), key(" x "), label(" Convert "), key(" a "), label(" ≡ "), key(" / "), label(" ⌕ "), key(" ? "), label(" ? ")],
            AppScreen::Library => vec![key(" Tab "), label(" ▥ "), key(" Enter "), label(" ▶▶ "),
                key(" e "), label(" ✎ "), key(" o "), label(" ↕ "), key(" / "), label(" ⌕ "), key(" ? "), label(" ? ")],
            AppScreen::Healer => vec![key(" s "), label(" ⌕ "), key(" l "), label(" ↗ "),
                key(" Enter "), label(" ✓ "), key(" Esc "), label(" ← "), key(" ? "), label(" ? ")],
            _ => Vec::new(),
        }
    };
    let action_line = if app.sync_hidden {
        use crate::app::SyncDialog;
        let status = match &app.sync_dialog {
            Some(SyncDialog::Planning(_)) => "Comparing files…",
            Some(SyncDialog::Transferring(_, progress)) => progress.as_str(),
            Some(SyncDialog::Preview(_)) => "Preview ready",
            _ => "",
        };
        let comparison = sync_comparison(app);
        let status = comparison.as_deref().unwrap_or(status);
        Line::from(format!(" F8 Details  ·  {} {}  ·  {status}", sync_heading(app), app.sync_description))
    } else {
        Line::from(actions)
    };
    f.render_widget(Paragraph::new(vec![Line::from(tabs), action_line]), chunks[3]);

    if !show_player_and_vis || show_update_status {
        let sep_line = match update_state {
            crate::updater::UpdateProgress::Available { ref release } => Line::from(vec![
                Span::styled("─── ", Style::default().fg(crate::theme::current().muted)),
                Span::styled(
                    format!("New version {} available ", release.version),
                    Style::default().fg(crate::theme::current().warning),
                ),
                Span::styled(" U ", Style::default().fg(crate::theme::current().warning).add_modifier(Modifier::BOLD)),
                Span::styled(" Update ", Style::default().fg(crate::theme::current().warning)),
                Span::styled(" ───", Style::default().fg(crate::theme::current().muted)),
            ]),
            crate::updater::UpdateProgress::Error(ref e) => Line::from(vec![
                Span::styled("─── ", Style::default().fg(crate::theme::current().muted)),
                Span::styled(
                    format!("Update failed (U to retry): {} ", e),
                    Style::default().fg(crate::theme::current().error),
                ),
                Span::styled("───", Style::default().fg(crate::theme::current().muted)),
            ]),
            crate::updater::UpdateProgress::Checking => Line::from(Span::styled(
                "─── Checking GitHub for updates... ───",
                Style::default().fg(crate::theme::current().muted),
            )),
            _ => {
                if let Some((ref msg, _)) = app.notification {
                    let (icon, color) = if msg.starts_with("Already") {
                        ("○ ", crate::theme::current().warning)
                    } else {
                        ("● ", crate::theme::current().success)
                    };
                    Line::from(vec![
                        Span::styled("─── ", Style::default().fg(crate::theme::current().muted)),
                        Span::styled(icon, Style::default().fg(color)),
                        Span::styled(msg.as_str(), Style::default().fg(color)),
                        Span::styled(" ───", Style::default().fg(crate::theme::current().muted)),
                    ])
                } else {
                    let sep = "─".repeat(chunks[2].width as usize);
                    Line::from(Span::styled(sep, Style::default().fg(crate::theme::current().muted)))
                }
            }
        };
        let update_area = if show_player_and_vis { chunks[4] } else { chunks[2] };
        f.render_widget(Paragraph::new(sep_line), update_area);
    }

    // Los overlays/diálogos van siempre al último para que queden encima de todo
    if app.input_mode == InputMode::Sync {
        render_sync_popup(f, app);
    } else if app.input_mode == InputMode::SyncProfileName {
        let prompt = if !app.sync_profile_message.is_empty() {
            &app.sync_profile_message
        } else {
            "Profile name:"
        };
        render_input_popup(f, " Sync Profile ", prompt, &app.input_value, app.input_cursor);
    } else if app.input_mode == InputMode::SyncProfileDelete {
        render_confirm_popup(f, " Delete Sync Profile ", "Enter Delete profile   Esc Cancel");
    } else if app.input_mode == InputMode::ConvertAudio {
        render_audio_conversion(f, &app.audio_conversion);
    } else if app.input_mode == InputMode::Equalizer {
        render_equalizer_popup(f, app);
    } else if app.input_mode == InputMode::SaveEqualizerPreset {
        let label = app.equalizer_message.as_deref().unwrap_or("Preset name (same name replaces your preset):");
        render_input_popup(f, " Save EQ preset ", label, &app.input_value, app.input_cursor);
    } else if app.input_mode == InputMode::CreateCollection {
        render_input_popup(f, " Create Collection ", "Enter collection name:", &app.input_value, app.input_cursor);
    } else if matches!(app.input_mode, InputMode::CopyPath | InputMode::MovePath | InputMode::AddMusicFolder | InputMode::SyncProfileSource) {
        if app.dest_browser.is_some() {
            render_dest_browser_popup(f, app);
        }
    } else if app.input_mode == InputMode::ConfirmDelete {
        render_confirm_popup(f, " Delete Selections ", "Are you sure you want to delete selected files? (y/n)");
    } else if app.input_mode == InputMode::RemoveLibraryTrack {
        if let Some(path) = &app.pending_library_removal {
            render_library_removal_popup(f, path);
        }
    } else if app.input_mode == InputMode::Rename {
        render_input_popup(f, " Rename Item ", "Enter new name:", &app.input_value, app.input_cursor);
    } else if app.input_mode == InputMode::CreateFolder {
        if app.dest_browser.is_some() {
            render_dest_browser_popup(f, app);
        }
        let label = app.dest_browser.as_ref()
            .and_then(|picker| picker.folder_error.as_deref())
            .unwrap_or("Enter folder name:");
        render_input_popup(f, " Create Folder ", label, &app.input_value, app.input_cursor);
    } else if app.input_mode == InputMode::AddToCollectionList {
        render_add_to_collection_popup(f, app);
    } else if app.input_mode == InputMode::ConfirmDeletePlaylist {
        let name = app.pending_delete_playlist.as_deref().unwrap_or("?");
        render_confirm_popup(f, " Delete Playlist ", &format!("Delete playlist '{}'? (y/n)", name));
    } else if app.input_mode == InputMode::ManageMusicFolders {
        render_manage_folders_popup(f, app);
    } else if app.input_mode == InputMode::ConfirmUpdate {
        let version = match &*app.update.lock().unwrap() {
            crate::updater::UpdateProgress::Available { release } => release.version.clone(),
            _ => "?".to_string(),
        };
        render_update_popup(f, &version);
    } else if app.screen == AppScreen::Library && app.library.bulk_tag_editor.is_some() {
        render_bulk_tag_editor_popup(f, app);
    } else if app.input_mode == InputMode::TagEdit || (app.screen == AppScreen::Library && app.library.tag_editor.is_some()) {
        render_tag_editor_popup(f, app);
    } else if app.show_help {
        render_help_popup(f, app.screen, app.help_scroll);
    } else if app.input_mode == InputMode::Search {
        // La barra de búsqueda es un overlay flotante en la parte de abajo del pane principal
        let search_y = if show_player_and_vis {
            chunks[2].y + chunks[2].height - 2
        } else {
            chunks[1].y + chunks[1].height - 2
        };
        let search_rect = Rect::new(
            if show_player_and_vis { chunks[2].x + 2 } else { chunks[1].x + 2 },
            search_y,
            if show_player_and_vis { chunks[2].width - 4 } else { chunks[1].width - 4 },
            1,
        );
        let search_para = Paragraph::new(Line::from(vec![
            Span::styled("Search /: ", Style::default().fg(crate::theme::current().accent).add_modifier(Modifier::BOLD)),
            Span::styled(&app.search.query, Style::default().fg(crate::theme::current().foreground)),
        ]));
        f.render_widget(search_para, search_rect);

        // Posicionamos el cursor del terminal justo después del texto del query
        let cursor_x = (search_rect.x + 10 + app.search.query.width() as u16)
            .min(search_rect.x + search_rect.width.saturating_sub(1));
        f.set_cursor(cursor_x, search_y);
    }

    if let Some(ref progress) = *app.file_progress.lock().unwrap() {
        render_progress_popup(f, progress);
        if progress.conflict_file.is_some() {
            render_conflict_popup(f, progress);
        }
    }
}

fn render_visualizer(
    f: &mut Frame,
    vis_area: Rect,
    audio_state: &crate::audio::AudioSharedState,
    mode: VisualizerMode,
    decay: f32,
    fullscreen: bool,
) {
    if vis_area.is_empty() {
        return;
    }
    let bars = &audio_state.visualizer_data;
    let border = if fullscreen { 0 } else { 2 };
    let height = usize::from(vis_area.height.saturating_sub(border));
    let visualizer_height = if fullscreen { height } else { height.max(3) };

    // Interpolamos las barras del visualizador para que llenen el ancho disponible de la terminal
    let available_width = vis_area.width.saturating_sub(border);
    let target_bars = (available_width / 2) as usize;

    let interpolate = |src: &[f32]| -> Vec<f32> {
        if target_bars == 0 || src.is_empty() { return Vec::new(); }
        let src_len = src.len();
        if target_bars == 1 { return vec![src[0]]; }
        (0..target_bars).map(|j| {
            let src_idx = (j as f32 / (target_bars - 1) as f32) * (src_len - 1) as f32;
            let idx_low = src_idx.floor() as usize;
            let idx_high = src_idx.ceil() as usize;
            let weight = src_idx - idx_low as f32;
            if idx_low < src_len && idx_high < src_len {
                (1.0 - weight) * src[idx_low] + weight * src[idx_high]
            } else {
                src[idx_low.min(src_len - 1)]
            }
        }).collect()
    };

    let interpolated_bars = interpolate(bars);

    let num_bars = interpolated_bars.len();
    let mode_name = match mode {
        VisualizerMode::Spectrum => "Spectrum",
        VisualizerMode::Mirror => "Mirror",
        VisualizerMode::Waveform => "Waveform",
        VisualizerMode::SignalLevels => "VU Meters",
    };
    // A continuous, smoothly interpolated spectrum on each side, with the
    // usually quieter high frequencies meeting in the middle.
    let curve = balanced_spectrum_curve(bars, available_width as usize);

    let vis_para = match mode {
        VisualizerMode::Spectrum => {
            let chars = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
            let mut lines = vec![String::new(); visualizer_height];
            for row in 0..visualizer_height {
                let row_floor = row as f32;
                let line: String = curve.iter().map(|&val| {
                    let scaled = val * visualizer_height as f32;
                    if scaled >= row_floor + 1.0 {
                        '█'
                    } else if scaled > row_floor {
                        chars[(((scaled - row_floor) * 8.0).round() as usize).min(8)]
                    } else {
                        ' '
                    }
                }).collect();
                lines[visualizer_height - 1 - row] = line;
            }

            Paragraph::new(
                lines
                    .iter()
                    .enumerate()
                    .map(|(row_idx, l)| {
                        // Cava-style gradient: top rows hot (error), bottom rows cool (accent)
                        let t = row_idx as f32 / (visualizer_height.saturating_sub(1).max(1) as f32);
                        let color = if t < 0.33 {
                            crate::theme::current().error
                        } else if t < 0.5 {
                            crate::theme::current().warning
                        } else if t < 0.83 {
                            crate::theme::current().success
                        } else {
                            crate::theme::current().accent
                        };
                        Line::from(Span::styled(l.clone(), Style::default().fg(color)))
                    })
                    .collect::<Vec<_>>(),
            )
        }
        VisualizerMode::Mirror => {
            // The same smooth curve, grown up and down from the middle row so the
            // spectrum forms one symmetric shape. The lower half needs cells filled
            // from the top, which Unicode only offers as eighths from the bottom, so
            // those cells draw the complementary lower block reversed: the glyph takes
            // the terminal background and the rest of the cell takes the color.
            let chars = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
            let height = visualizer_height;
            let odd = height % 2 == 1;
            let half = height / 2;
            let theme = crate::theme::current();
            // Color is a 2D gradient through the SpectrumOS palette: the hue sweeps
            // from the outside edges (bass) to the center (treble), and toward the tips, while
            // cells hugging the center line sink toward the background for depth. Every
            // stop comes from the live palette, so it follows wallpaper/theme changes.
            let stops = [theme.accent, theme.accent_alt, theme.error, theme.warning, theme.success];
            let half_width = ((curve.len().saturating_sub(1)) / 2).max(1) as f32;
            let color_at = |x: usize, dist: usize| {
                let t = if half == 0 { 0.0 } else { (dist as f32 / half as f32).min(1.0) };
                let from_edge = x.min(curve.len().saturating_sub(1).saturating_sub(x));
                let pos = (from_edge as f32 / half_width) * 0.75 + t * 0.25;
                let hue = palette_ramp(&stops, pos);
                mix_color(hue, theme.background, 0.45 * (1.0 - t).powi(2))
            };
            let lines: Vec<Line> = (0..height).map(|row| {
                // `d`: cells between this row and the center (0 = touching it).
                let upper = row < half;
                let d = if upper { half - 1 - row } else { row.saturating_sub(half + odd as usize) };
                let dist = if odd && row == half { 0 } else { d + odd as usize };
                let spans: Vec<Span> = curve.iter().enumerate().map(|(x, &val)| {
                    let color = color_at(x, dist);
                    let extent = val * height as f32 / 2.0;
                    if odd && row == half {
                        let c = if extent > 0.02 { "█" } else { " " };
                        return Span::styled(c, Style::default().fg(color));
                    }
                    let base = if odd { 0.5 } else { 0.0 };
                    let fill = (extent - base - d as f32).clamp(0.0, 1.0);
                    let eighths = ((fill * 8.0).round() as usize).min(8);
                    if eighths == 0 {
                        Span::raw(" ")
                    } else if eighths == 8 {
                        Span::styled("█", Style::default().fg(color))
                    } else if upper {
                        Span::styled(chars[eighths].to_string(), Style::default().fg(color))
                    } else {
                        Span::styled(
                            chars[8 - eighths].to_string(),
                            Style::default().fg(color).add_modifier(Modifier::REVERSED),
                        )
                    }
                }).collect();
                Line::from(spans)
            }).collect();
            Paragraph::new(lines)
        }
        VisualizerMode::Waveform => {
            let mut lines = vec![String::new(); visualizer_height];
            let padding_str = if num_bars > 0 {
                let bar_width_total = num_bars * 2;
                let padding_width = available_width.saturating_sub(bar_width_total as u16) / 2;
                " ".repeat(padding_width as usize)
            } else {
                String::new()
            };

            if num_bars > 0 {
                let center = (visualizer_height as f32 - 1.0) / 2.0;
                let max_dist = center;
                for (row, line_str) in lines.iter_mut().enumerate() {
                    let mut line = String::new();
                    for &val in &interpolated_bars {
                        let dist = (row as f32 - center).abs();
                        let scaled_val = (val * (max_dist + 0.5)).min(max_dist);
                        if scaled_val >= dist {
                            line.push_str("█ ");
                        } else {
                            line.push_str("  ");
                        }
                    }
                    *line_str = line;
                }
            }

            Paragraph::new(
                lines
                    .iter()
                    .enumerate()
                    .map(|(row_idx, l)| {
                        let center = (visualizer_height as f32 - 1.0) / 2.0;
                        let dist_from_center = (row_idx as f32 - center).abs();
                        let t = dist_from_center / center.max(1.0);
                        let color = if t > 0.5 {
                            crate::theme::current().error
                        } else if t > 0.25 {
                            crate::theme::current().warning
                        } else {
                            crate::theme::current().accent
                        };
                        Line::from(vec![
                            Span::raw(padding_str.clone()),
                            Span::styled(l.clone(), Style::default().fg(color).add_modifier(Modifier::BOLD)),
                        ])
                    })
                    .collect::<Vec<_>>(),
            )
        }
        VisualizerMode::SignalLevels => {
            let meter_width = (available_width as usize).saturating_sub(8);

            let left_val = (audio_state.left_level * 1.3).min(1.0);
            let right_val = (audio_state.right_level * 1.3).min(1.0);

            let left_filled = (left_val * meter_width as f32) as usize;
            let right_filled = (right_val * meter_width as f32) as usize;

            // Closure que arma una línea de VU meter con colores verde/amarillo/rojo según nivel
            let build_vu_line = |prefix: &'static str, filled: usize| {
                let mut spans = vec![
                    Span::styled(prefix, Style::default().fg(crate::theme::current().foreground).add_modifier(Modifier::BOLD)),
                    Span::styled(" [", Style::default().fg(crate::theme::current().muted)),
                ];

                let green_cutoff = (meter_width * 70) / 100;
                let yellow_cutoff = (meter_width * 90) / 100;

                for idx in 0..meter_width {
                    if idx < filled {
                        let color = if idx < green_cutoff {
                            crate::theme::current().success
                        } else if idx < yellow_cutoff {
                            crate::theme::current().warning
                        } else {
                            crate::theme::current().error
                        };
                        spans.push(Span::styled("█", Style::default().fg(color)));
                    } else {
                        spans.push(Span::styled(" ", Style::default().fg(crate::theme::current().muted)));
                    }
                }
                spans.push(Span::styled("]", Style::default().fg(crate::theme::current().muted)));
                Line::from(spans)
            };

            let top_padding = if fullscreen { height.saturating_sub(2) / 2 } else { 1 };
            let mut lines = vec![Line::from(""); top_padding];
            lines.push(build_vu_line("L ", left_filled));
            lines.push(build_vu_line("R ", right_filled));
            Paragraph::new(lines)
        }
    };
    if fullscreen {
        f.render_widget(vis_para, vis_area);
    } else {
        let vis_title = format!(" Visualizer (Mode: {mode_name} | Decay: {decay:.2}) ");
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(crate::theme::current().muted))
            .title(vis_title);
        f.render_widget(vis_para.block(block), vis_area);
    }
}

fn format_size(bytes: u64) -> String {
    if bytes == 0 {
        return "0 B".to_string();
    }
    let sizes = ["B", "KB", "MB", "GB", "TB"];
    let mut count = 0;
    let mut f_bytes = bytes as f64;
    while f_bytes >= 1024.0 && count < sizes.len() - 1 {
        f_bytes /= 1024.0;
        count += 1;
    }
    format!("{:.1} {}", f_bytes, sizes[count])
}

fn compact_folder_size(bytes: u64) -> String {
    let mut amount = bytes as f64;
    let mut unit = "B";
    for next in ["KB", "MB", "GB", "TB", "PB", "EB"] {
        if amount < 1024.0 {
            break;
        }
        amount /= 1024.0;
        unit = next;
    }
    let amount = format!("{amount:.1}");
    format!("{}{unit}", amount.strip_suffix(".0").unwrap_or(&amount))
}

// Measure terminal cells so long Unicode titles cannot displace the duration.
fn right_aligned_duration(title: &str, duration: &str, width: usize) -> String {
    let duration_width = duration.width();
    if width <= duration_width {
        return duration.chars().take(width).collect();
    }
    let label = truncate_cells(title, width - duration_width - 1);
    let padding = width.saturating_sub(label.width() + duration_width);
    format!("{}{}{}", label, " ".repeat(padding), duration)
}

fn truncate_cells(title: &str, title_width: usize) -> String {
    let mut label = String::new();
    let truncated = title.width() > title_width;
    let limit = title_width.saturating_sub(usize::from(truncated));
    for ch in title.chars() {
        if label.width() + unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0) > limit { break; }
        label.push(ch);
    }
    if truncated && title_width > 0 { label.push('…'); }
    label
}

fn format_time(secs: u64) -> String {
    let hours = secs / 3600;
    let minutes = (secs % 3600) / 60;
    let seconds = secs % 60;
    if hours > 0 {
        format!("{}:{:02}:{:02}", hours, minutes, seconds)
    } else {
        format!("{:02}:{:02}", minutes, seconds)
    }
}

// Calcula un Rect centrado en porcentaje tanto en X como en Y dentro de r
fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints(
            [
                Constraint::Percentage((100 - percent_y) / 2),
                Constraint::Percentage(percent_y),
                Constraint::Percentage((100 - percent_y) / 2),
            ]
            .as_ref(),
        )
        .split(r);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints(
            [
                Constraint::Percentage((100 - percent_x) / 2),
                Constraint::Percentage(percent_x),
                Constraint::Percentage((100 - percent_x) / 2),
            ]
            .as_ref(),
        )
        .split(popup_layout[1])[1]
}

// Igual que centered_rect pero el alto es fijo en filas en lugar de porcentaje
fn centered_rect_fixed(percent_x: u16, height_y: u16, r: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints(
            [
                Constraint::Length(r.height.saturating_sub(height_y) / 2),
                Constraint::Length(height_y),
                Constraint::Min(0),
            ]
            .as_ref(),
        )
        .split(r);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints(
            [
                Constraint::Percentage((100 - percent_x) / 2),
                Constraint::Percentage(percent_x),
                Constraint::Percentage((100 - percent_x) / 2),
            ]
            .as_ref(),
        )
        .split(popup_layout[1])[1]
}

fn render_audio_conversion(f: &mut Frame, conversion: &crate::app::AudioConversion) {
    let area = centered_rect_fixed(90, 12, f.size());
    let theme = crate::theme::current();
    let total = conversion.paths.len();
    let mut lines = Vec::new();
    if conversion.running() {
        lines.push(Line::from(format!("Completed {} / {total}", conversion.completed)));
        if !conversion.current.is_empty() {
            lines.push(Line::from(format!("Converting {}", conversion.current)));
        }
    } else if conversion.finished {
        let failed = conversion.errors.len();
        let succeeded = conversion.succeeded;
        lines.push(Line::from(format!("Converted {succeeded} / {total} files")));
        if let Some(error) = conversion.errors.get(conversion.error_index) {
            lines.push(Line::from(Span::styled(
                format!("Issue {} / {failed}", conversion.error_index + 1),
                Style::default().fg(theme.warning),
            )));
            lines.push(Line::from(error.as_str()));
            if failed > 1 {
                lines.push(Line::from("↑/↓ Browse issues"));
            }
        }
        lines.push(Line::from("Enter / Esc Close"));
    } else if conversion.confirm_replace {
        lines.push(Line::from(format!("Replace the originals for {total} audio file(s)?")));
        lines.push(Line::from("Each original is replaced after its conversion succeeds."));
        lines.push(Line::from("Embedded artwork is omitted from converted files."));
        lines.push(Line::from("Enter Replace   Esc Back"));
    } else {
        lines.push(Line::from(format!("{total} audio file(s)")));
        for (index, (label, value)) in conversion.settings.rows().into_iter().enumerate() {
            let active = index == conversion.field;
            let style = if active { Style::default().fg(theme.accent) } else { Style::default() };
            let text = if active {
                format!("› {label:<17} ‹ {value} ›")
            } else {
                format!("  {label:<17}   {value}")
            };
            lines.push(Line::from(Span::styled(text, style)));
        }
        lines.push(Line::from(""));
        lines.push(Line::from("↑/↓ Select   ←/→ Change   Enter Continue   Esc Cancel"));
    }
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(lines)
            .block(Block::default().title(" Convert audio ").borders(Borders::ALL))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn sync_heading(app: &App) -> &'static str {
    use crate::app::SyncDialog;
    match &app.sync_dialog {
        Some(SyncDialog::Planning(_)) => "Preparing to sync",
        Some(SyncDialog::Preview(_)) => "Preview sync of",
        Some(SyncDialog::Transferring(..)) => "Syncing",
        _ => "Sync result for",
    }
}

fn sync_comparison(app: &App) -> Option<String> {
    if app.sync_cancel.stopped() {
        return Some("Cancelling…".into());
    }
    app.sync_cancel.preparation()
}

fn render_sync_popup(f: &mut Frame, app: &App) {
    use crate::app::SyncDialog;

    let Some(dialog) = &app.sync_dialog else { return; };
    let theme = crate::theme::current();
    let area = centered_rect_fixed(78, 18, f.size());
    let block = Block::default()
        .title(format!(" {} {} ", sync_heading(app), app.sync_description))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme.accent));
    let inner = block.inner(area);
    let inner = Rect::new(inner.x.saturating_add(1), inner.y, inner.width.saturating_sub(2), inner.height);
    let rows = Layout::default().direction(Direction::Vertical)
        .constraints([Constraint::Min(2), Constraint::Length(1), Constraint::Length(3)])
        .split(inner);
    let comparison = sync_comparison(app);
    let mut running = false;
    let (heading, details, controls) = match dialog {
        SyncDialog::Planning(_) => {
            running = true;
            ("Checking files".into(), vec![Line::from(comparison.as_deref().unwrap_or("Reading source folders…"))],
                vec![("H", "Hide"), ("C / Esc", "Cancel")])
        }
        SyncDialog::Preview(plan) => {
            let details = plan.changes().skip(app.sync_scroll)
                .take(usize::from(rows[0].height.saturating_sub(2))).map(Line::from).collect();
            (format!("{} files to transfer", plan.len()), details,
                vec![("↑ / ↓", "Scroll"), ("Enter", "Transfer"), ("Esc", "Cancel")])
        }
        SyncDialog::Transferring(_, message) => {
            running = true;
            let heading = if comparison.is_some() || message.starts_with("Preparing") {
                "Checking files"
            } else {
                "Transfer progress"
            };
            (heading.into(), vec![Line::from(comparison.as_deref().unwrap_or(message.as_str()))],
                vec![("H", "Hide"), ("C / Esc", "Cancel")])
        }
        SyncDialog::Result(message) => ("Result".into(), vec![Line::from(message.as_str())],
            vec![("Enter / Esc", "Close")]),
    };

    let mut body = vec![
        Line::from(Span::styled(heading, Style::default().fg(theme.accent).add_modifier(Modifier::BOLD))),
        Line::from(""),
    ];
    body.extend(details);
    let mut hints = Vec::new();
    for (key, label) in controls {
        hints.push(Span::styled(format!(" {key} "), Style::default().fg(theme.background).bg(theme.accent)));
        hints.push(Span::raw(format!(" {label}  ")));
    }
    let mut footer = vec![Line::from(hints)];
    if running && app.sync_description.ends_with("to phone") {
        footer.push(if app.sync_cancel.trusts_existing() {
            Line::from(Span::styled("Quick match on for unchecked phone files", Style::default().fg(theme.warning)))
        } else {
            Line::from(Span::styled("T  Quick match by name and size if the phone already has the same files",
                Style::default().fg(theme.muted)))
        });
    }
    f.render_widget(Clear, area);
    f.render_widget(block, area);
    f.render_widget(Paragraph::new(body).wrap(Wrap { trim: false }), rows[0]);
    f.render_widget(Paragraph::new("─".repeat(usize::from(rows[1].width)))
        .style(Style::default().fg(theme.muted)), rows[1]);
    f.render_widget(Paragraph::new(footer).wrap(Wrap { trim: true }), rows[2]);
}

fn render_dest_browser_popup(f: &mut Frame, app: &App) {
    let db = match &app.dest_browser {
        Some(s) => s,
        None => return,
    };

    let sync_source = app.input_mode == InputMode::SyncProfileSource;
    let adding_folder = sync_source || app.input_mode == InputMode::AddMusicFolder;
    let (title, operation_label) = if sync_source {
        (" Sync Profile — Select Source ", "Use this folder")
    } else if adding_folder {
        (" Add Music Folder ", "Add this folder")
    } else if app.input_mode == InputMode::CopyPath && app.healer.screen == HealerScreen::SyncProfiles
        && app.screen == AppScreen::Healer && app.sync_source.is_some() {
        (" Sync Profile — Select Destination ", "Save this destination")
    } else if app.sync_source.is_some() {
        (" Sync — Select Destination ", "Preview sync here")
    } else if db.is_move {
        (" Move — Select Destination ", "Move here")
    } else {
        (" Copy — Select Destination ", "Copy here")
    };
    let area = centered_rect_fixed(90, 24, f.size());
    f.render_widget(Clear, area);

    let popup_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(Style::default().fg(crate::theme::current().warning))
        .title(title);

    let inner = popup_block.inner(area);
    f.render_widget(popup_block, area);

    let vchunks = ratatui::layout::Layout::default()
        .direction(ratatui::layout::Direction::Vertical)
        .constraints([
            ratatui::layout::Constraint::Min(1),
            ratatui::layout::Constraint::Length(3),
        ])
        .split(inner);

    let hchunks = ratatui::layout::Layout::default()
        .direction(ratatui::layout::Direction::Horizontal)
        .constraints([
            ratatui::layout::Constraint::Percentage(30),
            ratatui::layout::Constraint::Percentage(70),
        ])
        .split(vchunks[0]);

    let left_focused = matches!(db.focus, DestBrowserFocus::Quick);
    let left_border_style = if left_focused {
        Style::default().fg(crate::theme::current().warning)
    } else {
        Style::default().fg(crate::theme::current().muted)
    };
    let left_block = Block::default()
        .borders(Borders::ALL)
        .border_style(left_border_style)
        .title(if adding_folder { " Places " } else { " Drives / MTP " });
    let left_inner = left_block.inner(hchunks[0]);
    f.render_widget(left_block, hchunks[0]);

    let quick_items: Vec<Line> = db.quick_paths.iter().enumerate().map(|(i, (label, target))| {
        let label = if matches!(target, crate::app::QuickTarget::Phone(_)) {
            format!("{label} (mount)")
        } else {
            label.clone()
        };
        if i == db.quick_index && left_focused {
            Line::from(Span::styled(
                format!(" > {}", label),
                Style::default().fg(crate::theme::current().background).bg(crate::theme::current().warning).add_modifier(Modifier::BOLD),
            ))
        } else if i == db.quick_index {
            Line::from(Span::styled(
                format!(" > {}", label),
                Style::default().fg(crate::theme::current().warning),
            ))
        } else {
            Line::from(Span::styled(
                format!("   {}", label),
                Style::default().fg(crate::theme::current().foreground),
            ))
        }
    }).collect();

    // Scroll para que el item seleccionado nunca se vaya fuera del panel
    let scroll = db.quick_index.saturating_sub(left_inner.height.saturating_sub(1) as usize);
    f.render_widget(
        Paragraph::new(quick_items).scroll((scroll as u16, 0)),
        left_inner,
    );

    let right_focused = matches!(db.focus, DestBrowserFocus::Dirs);
    let right_border_style = if right_focused {
        Style::default().fg(crate::theme::current().accent)
    } else {
        Style::default().fg(crate::theme::current().muted)
    };
    let dir_title = format!(" {} ", db.current_dir.to_string_lossy());
    let right_block = Block::default()
        .borders(Borders::ALL)
        .border_style(right_border_style)
        .title(dir_title.as_str());
    let right_inner = right_block.inner(hchunks[1]);
    f.render_widget(right_block, hchunks[1]);

    if let Some(status) = &db.phone_status {
        f.render_widget(
            Paragraph::new(status.as_str()).wrap(Wrap { trim: true }),
            right_inner,
        );
    } else if db.loading {
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " Loading...",
                Style::default().fg(crate::theme::current().muted).add_modifier(Modifier::ITALIC),
            ))),
            right_inner,
        );
    } else {
        let mut dir_items: Vec<Line> = Vec::new();
        let actions = [operation_label, "New folder"];
        for (index, label) in actions[..db.first_dir_index].iter().enumerate() {
            let selected = index == db.dir_index;
            let theme = crate::theme::current();
            let (prefix, style) = if selected && right_focused {
                (" ↵  ", Style::default().fg(theme.background).bg(theme.warning).add_modifier(Modifier::BOLD))
            } else if selected {
                (" ↵  ", Style::default().fg(theme.warning))
            } else {
                ("    ", Style::default().fg(theme.muted))
            };
            dir_items.push(Line::from(Span::styled(format!("{prefix}{label}"), style)));
        }

        for (i, path) in db.dirs.iter().enumerate() {
            let dir_idx = i + db.first_dir_index;
            let name = path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string_lossy().into_owned());
            if dir_idx == db.dir_index && right_focused {
                dir_items.push(Line::from(Span::styled(
                    format!(" > {}/", name),
                    Style::default().fg(crate::theme::current().background).bg(crate::theme::current().accent).add_modifier(Modifier::BOLD),
                )));
            } else if dir_idx == db.dir_index {
                dir_items.push(Line::from(Span::styled(
                    format!(" > {}/", name),
                    Style::default().fg(crate::theme::current().accent),
                )));
            } else {
                dir_items.push(Line::from(Span::styled(
                    format!("   {}/", name),
                    Style::default().fg(crate::theme::current().foreground),
                )));
            }
        }

        if db.dirs.is_empty() {
            dir_items.push(Line::from(Span::styled(
                "   (no subdirectories)",
                Style::default().fg(crate::theme::current().muted).add_modifier(Modifier::ITALIC),
            )));
        }

        let dir_scroll = db.dir_scroll.max(
            (db.dir_index + 1).saturating_sub(right_inner.height as usize)
        );
        f.render_widget(
            Paragraph::new(dir_items).scroll((dir_scroll as u16, 0)),
            right_inner,
        );
    }

    if adding_folder {
        let keys = if sync_source {
            " Enter Use folder   → Open   ← Parent   Tab Places   Shift+L Whole library   Esc Cancel"
        } else if right_focused {
            " ↑/↓ Select   Enter Add   → Open   ← Parent   Tab Places   Esc Cancel"
        } else {
            " ↑/↓ Select   Enter Open place   Tab Folders   Esc Cancel"
        };
        f.render_widget(Paragraph::new(keys).wrap(Wrap { trim: true }), vchunks[1]);
        return;
    }

    let dest_str = db.current_dir.to_string_lossy().into_owned();
    let bottom_block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(crate::theme::current().muted));
    let bottom_inner = bottom_block.inner(vchunks[1]);
    f.render_widget(bottom_block, vchunks[1]);

    let hint_line = Line::from(vec![
        Span::styled(" Dest: ", Style::default().fg(crate::theme::current().muted)),
        Span::styled(dest_str, Style::default().fg(crate::theme::current().foreground)),
    ]);
    let key_line = Line::from(vec![
        Span::styled(" Tab", Style::default().fg(crate::theme::current().background).bg(crate::theme::current().muted)),
        Span::styled(":switch  ", Style::default().fg(crate::theme::current().muted)),
        Span::styled("j/k", Style::default().fg(crate::theme::current().background).bg(crate::theme::current().muted)),
        Span::styled(":nav  ", Style::default().fg(crate::theme::current().muted)),
        Span::styled("l/Enter", Style::default().fg(crate::theme::current().background).bg(crate::theme::current().muted)),
        Span::styled(":open  ", Style::default().fg(crate::theme::current().muted)),
        Span::styled("h/Bsp", Style::default().fg(crate::theme::current().background).bg(crate::theme::current().muted)),
        Span::styled(":up  ", Style::default().fg(crate::theme::current().muted)),
        Span::styled("c", Style::default().fg(crate::theme::current().background).bg(crate::theme::current().muted)),
        Span::styled(format!(":{operation_label}  "), Style::default().fg(crate::theme::current().muted)),
        Span::styled("Esc", Style::default().fg(crate::theme::current().background).bg(crate::theme::current().muted)),
        Span::styled(":cancel", Style::default().fg(crate::theme::current().muted)),
    ]);
    f.render_widget(Paragraph::new(vec![hint_line, key_line]), bottom_inner);
}

fn render_conflict_popup(f: &mut Frame, progress: &crate::app::FileOperationProgress) {
    let filename = progress.conflict_file.as_deref().unwrap_or("");
    let area = centered_rect_fixed(62, 9, f.size());
    f.render_widget(Clear, area);

    let popup_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(Style::default().fg(crate::theme::current().accent_alt))
        .title(" File Already Exists ");

    let src_size = format_size(progress.conflict_src_size);
    let dest_size = format_size(progress.conflict_dest_size);

    let lines = vec![
        Line::from(""),
        Line::from(vec![
            Span::styled("  File: ", Style::default().fg(crate::theme::current().muted)),
            Span::styled(filename, Style::default().fg(crate::theme::current().foreground).add_modifier(Modifier::BOLD)),
        ]),
        Line::from(vec![
            Span::styled("  Incoming: ", Style::default().fg(crate::theme::current().muted)),
            Span::styled(src_size, Style::default().fg(crate::theme::current().accent)),
            Span::styled("   Existing: ", Style::default().fg(crate::theme::current().muted)),
            Span::styled(dest_size, Style::default().fg(crate::theme::current().warning)),
        ]),
        Line::from(""),
        Line::from(vec![
            Span::styled("  [r] Replace  ", Style::default().fg(crate::theme::current().success)),
            Span::styled("[R] Replace All  ", Style::default().fg(crate::theme::current().success)),
            Span::styled("[s] Skip  ", Style::default().fg(crate::theme::current().error)),
            Span::styled("[S] Skip All", Style::default().fg(crate::theme::current().error)),
        ]),
    ];

    let para = Paragraph::new(lines).block(popup_block);
    f.render_widget(para, area);
}

fn render_equalizer_popup(f: &mut Frame, app: &App) {
    let theme = crate::theme::current();
    let window = f.size();
    let width = window.width.min(60);
    let height = window.height.min(14);
    let area = Rect::new(window.x + (window.width - width) / 2,
        window.y + (window.height - height) / 2, width, height);
    let (name, gains) = app.equalizer.presets().nth(app.equalizer_preset).unwrap_or(("Flat", [0; 5]));
    let preset_status = if gains == app.equalizer.gains && app.equalizer.enabled { " · active" } else { "" };
    let mut lines = vec![
        Line::styled(format!("Preset: {name}{preset_status}"), Style::default().fg(theme.accent)),
        Line::from(if app.equalizer.enabled { "Equalizer on" } else { "Bypassed" }),
    ];
    for (index, (_, label)) in crate::equalizer::BANDS.iter().enumerate() {
        let gain = app.equalizer.gains[index];
        let selected = index == app.equalizer_band;
        let marker = if selected { "›" } else { " " };
        let style = if selected { Style::default().fg(theme.accent).add_modifier(Modifier::BOLD) }
            else { Style::default().fg(theme.foreground) };
        lines.push(Line::styled(format!("{marker} {label:<7} {gain:+3} dB"), style));
    }
    lines.extend([
        Line::styled("↑↓ Band  ←→ Gain  Tab Preset  Enter Apply", Style::default().fg(theme.muted)),
        Line::styled("s Save preset  b Bypass  Esc Close", Style::default().fg(theme.muted)),
    ]);
    if let Some(message) = &app.equalizer_message {
        lines.push(Line::from(message.as_str()));
    }
    f.render_widget(Clear, area);
    f.render_widget(Paragraph::new(lines).wrap(ratatui::widgets::Wrap { trim: true }).block(
        Block::default().borders(Borders::ALL).border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme.accent)).title(" Equalizer "),
    ).style(Style::default().fg(theme.foreground).bg(theme.background)), area);
}

fn render_input_popup(f: &mut Frame, title: &str, label: &str, value: &str, cursor_pos: usize) {
    let area = centered_rect_fixed(60, 5, f.size());
    f.render_widget(Clear, area);

    let popup_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(Style::default().fg(crate::theme::current().warning))
        .title(title);

    let input_para = Paragraph::new(vec![
        Line::from(label),
        Line::from(""),
        Line::from(vec![
            Span::styled("> ", Style::default().fg(crate::theme::current().accent)),
            Span::styled(value, Style::default().fg(crate::theme::current().foreground)),
        ]),
    ])
    .block(popup_block);

    f.render_widget(input_para, area);

    // Calculamos la posición X del cursor contando el ancho real en pantalla del substring antes del cursor
    let substring: String = value.chars().take(cursor_pos).collect();
    let cursor_x = (area.x + 3 + substring.width() as u16)
        .min(area.x + area.width.saturating_sub(2));
    let cursor_y = area.y + 3;
    f.set_cursor(cursor_x, cursor_y);
}

fn render_confirm_popup(f: &mut Frame, title: &str, label: &str) {
    let area = centered_rect_fixed(50, 5, f.size());
    f.render_widget(Clear, area);

    let popup_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(Style::default().fg(crate::theme::current().error))
        .title(title);

    let confirm_para = Paragraph::new(vec![
        Line::from(""),
        Line::from(Span::styled(label, Style::default().add_modifier(Modifier::BOLD))),
    ])
    .block(popup_block);

    f.render_widget(confirm_para, area);
}

fn render_library_removal_popup(f: &mut Frame, path: &std::path::Path) {
    let filename = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy();
    let path = path.to_string_lossy();
    let width = usize::from(f.size().width) * 9 / 10;
    let height = (path.width().div_ceil(width.saturating_sub(4).max(1)) + 7)
        .min(f.size().height as usize) as u16;
    let area = centered_rect_fixed(90, height, f.size());
    let theme = crate::theme::current();
    let filename = truncate_cells(&filename, usize::from(area.width.saturating_sub(4)));
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(vec![
            Line::from(Span::styled(filename, Style::default().add_modifier(Modifier::BOLD))),
            Line::from("[h] Hide from Stash Library"),
            Line::from(Span::styled(LIBRARY_REMOVE_FILE_ACTION, Style::default().fg(theme.error))),
            Line::from("[Esc] Cancel"),
            Line::from(""),
            Line::from(path.as_ref()),
        ])
        .wrap(Wrap { trim: false })
        .block(Block::default().borders(Borders::ALL).title(" Remove Track ")),
        area,
    );
}

fn render_update_popup(f: &mut Frame, version: &str) {
    let area = centered_rect_fixed(60, 9, f.size());
    f.render_widget(Clear, area);
    let theme = crate::theme::current();
    let key = |k: &'static str| Span::styled(k, Style::default().fg(theme.background).bg(theme.accent));
    let text = vec![
        Line::from(""),
        Line::from(Span::styled(
            format!(" Stash {version} is available (you have v{}).", env!("CARGO_PKG_VERSION")),
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(" Stash will close, install the update and reopen."),
        Line::from(""),
        Line::from(vec![
            Span::raw(" "), key(" Y "), Span::raw(" Update now    "),
            key(" N "), Span::raw(" Later (press U to update anytime)"),
        ]),
    ];
    let popup = Paragraph::new(text).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Double)
            .border_style(Style::default().fg(theme.accent))
            .title(" Update Available "),
    );
    f.render_widget(popup, area);
}

fn render_manage_folders_popup(f: &mut Frame, app: &App) {
    let height = (app.config.music_folders.len() as u16 + 6).clamp(8, 24);
    let area = centered_rect_fixed(78, height, f.size());
    f.render_widget(Clear, area);

    let popup_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(Style::default().fg(crate::theme::current().accent))
        .title(if app.config.hidden_library_tracks.is_empty() {
            " Music Folders  [a] Add  [d/x] Remove  [Esc] Close "
        } else {
            " Music Folders  [a] Add  [d/x] Remove  [r] Restore hidden  [Esc] Close "
        });

    let inner = popup_block.inner(area);
    f.render_widget(popup_block, area);

    if app.config.music_folders.is_empty() {
        let msg = Paragraph::new(vec![
            Line::from(""),
            Line::from(Span::styled(
                "  No music folders configured.",
                Style::default().fg(crate::theme::current().muted),
            )),
            Line::from(""),
            Line::from(Span::styled(
                "  Press a to choose a music folder.",
                Style::default().fg(crate::theme::current().foreground),
            )),
        ]);
        f.render_widget(msg, inner);
        return;
    }

    let items: Vec<ListItem> = app
        .config
        .music_folders
        .iter()
        .enumerate()
        .map(|(i, folder)| {
            let is_sel = i == app.manage_folders_index;
            let prefix = if is_sel { "> " } else { "  " };
            let style = if is_sel {
                Style::default().fg(crate::theme::current().background).bg(crate::theme::current().accent).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(crate::theme::current().foreground)
            };
            ListItem::new(Line::from(vec![
                Span::styled(prefix, Style::default().fg(crate::theme::current().accent)),
                Span::styled(folder.as_str(), style),
            ]))
        })
        .collect();

    let mut state = ListState::default().with_selected(Some(app.manage_folders_index));
    f.render_stateful_widget(List::new(items), inner, &mut state);
}

fn playlist_label(name: &str, count: Option<usize>, width: usize) -> String {
    let Some(count) = count else { return truncate_cells(name, width) };
    let suffix = format!(" ({count})");
    if suffix.width() >= width {
        return truncate_cells(suffix.trim_start(), width);
    }
    let name = truncate_cells(name, width - suffix.width());
    format!("{name}{suffix}")
}

fn render_add_to_collection_popup(f: &mut Frame, app: &mut App) {
    let area = centered_rect(50, 40, f.size());
    f.render_widget(Clear, area);

    let popup_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(Style::default().fg(crate::theme::current().warning))
        .title(" Add to Playlist ");

    let inner = popup_block.inner(area);
    f.render_widget(popup_block, area);

    // Split inner: list on top, input bar at bottom (shown only when creating)
    let input_height = if app.add_coll_creating { 3u16 } else { 0 };
    let hint_height = 1u16;
    let vchunks = ratatui::layout::Layout::default()
        .direction(ratatui::layout::Direction::Vertical)
        .constraints([
            ratatui::layout::Constraint::Min(1),
            ratatui::layout::Constraint::Length(input_height),
            ratatui::layout::Constraint::Length(hint_height),
        ])
        .split(inner);

    // Index 0 = "New playlist", 1..=N = existing collections (sorted)
    let mut playlists: Vec<_> = app.collections.collections.iter().collect();
    playlists.sort_by_key(|(name, _)| *name);

    let mut lines: Vec<Line> = Vec::new();

    // Virtual "New playlist" entry at index 0
    let new_selected = app.selected_add_collection_index == 0;
    lines.push(Line::from(vec![
        Span::styled(
            if new_selected { " > " } else { "   " },
            Style::default().fg(crate::theme::current().success),
        ),
        Span::styled(
            "+ New playlist",
            if new_selected {
                Style::default().fg(crate::theme::current().background).bg(crate::theme::current().success).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(crate::theme::current().success)
            },
        ),
    ]));

    // Existing collections at indices 1..=N
    for (i, (name, tracks)) in playlists.iter().enumerate() {
        let idx = i + 1;
        let is_highlighted = idx == app.selected_add_collection_index;
        lines.push(Line::from(vec![
            Span::styled(
                if is_highlighted { " > " } else { "   " },
                Style::default().fg(crate::theme::current().accent),
            ),
            Span::styled(
                playlist_label(name, Some(tracks.len()), usize::from(inner.width.saturating_sub(3))),
                if is_highlighted {
                    Style::default().fg(crate::theme::current().background).bg(crate::theme::current().accent).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(crate::theme::current().foreground)
                },
            ),
        ]));
    }

    let scroll_offset = app.selected_add_collection_index.saturating_sub(
        vchunks[0].height.saturating_sub(1) as usize
    );
    f.render_widget(
        ratatui::widgets::Paragraph::new(lines).scroll((scroll_offset as u16, 0)),
        vchunks[0],
    );

    // Inline "New playlist" input bar
    if app.add_coll_creating {
        let input_block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(crate::theme::current().success))
            .title(" Playlist name ");
        let input_inner = input_block.inner(vchunks[1]);
        f.render_widget(input_block, vchunks[1]);
        let display = format!("{}_", app.input_value);
        f.render_widget(
            ratatui::widgets::Paragraph::new(display).style(Style::default().fg(crate::theme::current().foreground)),
            input_inner,
        );
    }

    // Hint line
    let hint = if app.add_coll_creating {
        Line::from(vec![
            Span::styled(" Enter", Style::default().fg(crate::theme::current().background).bg(crate::theme::current().muted)),
            Span::styled(":create  ", Style::default().fg(crate::theme::current().muted)),
            Span::styled("Esc", Style::default().fg(crate::theme::current().background).bg(crate::theme::current().muted)),
            Span::styled(":back", Style::default().fg(crate::theme::current().muted)),
        ])
    } else {
        Line::from(vec![
            Span::styled(" j/k", Style::default().fg(crate::theme::current().background).bg(crate::theme::current().muted)),
            Span::styled(":nav  ", Style::default().fg(crate::theme::current().muted)),
            Span::styled("Enter", Style::default().fg(crate::theme::current().background).bg(crate::theme::current().muted)),
            Span::styled(":select  ", Style::default().fg(crate::theme::current().muted)),
            Span::styled("Esc", Style::default().fg(crate::theme::current().background).bg(crate::theme::current().muted)),
            Span::styled(":cancel", Style::default().fg(crate::theme::current().muted)),
        ])
    };
    f.render_widget(ratatui::widgets::Paragraph::new(hint), vchunks[2]);
}

fn render_podcasts(f: &mut Frame, app: &mut App, area: Rect) {
    use crate::podcasts::{PodcastPane, Prompt};
    let theme = crate::theme::current();
    let p = &mut app.podcasts;
    let rows = Layout::default().direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(if p.prompt == Some(Prompt::Url) { 3 } else { 2 })]).split(area);
    let columns = Layout::default().direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(30), Constraint::Percentage(45), Constraint::Percentage(25)]).split(rows[0]);
    let discovery_height = (u32::from(columns[0].height) * 45 / 100).max(4) as u16;
    let left = Layout::default().direction(Direction::Vertical)
        .constraints([Constraint::Length(discovery_height.min(columns[0].height)), Constraint::Min(0)])
        .split(columns[0]);
    let border = |focused| Style::default().fg(if focused { theme.accent } else { theme.muted });
    let searching = p.prompt == Some(Prompt::Search);
    let discovery = Block::default().borders(Borders::ALL).title(" Search Results ")
        .border_style(border(searching || p.focus == PodcastPane::Discover));
    let discovery_inner = discovery.inner(left[0]);
    f.render_widget(discovery, left[0]);
    let discovery_rows = Layout::default().direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(0)]).split(discovery_inner);
    let search_area = discovery_rows[0];
    let search_text = if searching { &p.input } else { &p.results_query };
    let prefix = " / ";
    let query_width = usize::from(search_area.width).saturating_sub(prefix.width() + usize::from(searching));
    let query = if searching {
        // Keep the end of the input and the caret visible during append-only editing.
        let mut start = search_text.len();
        let mut width = 0;
        for (index, ch) in search_text.char_indices().rev() {
            width += unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if width > query_width {
                break;
            }
            start = index;
        }
        search_text[start..].to_owned()
    } else {
        truncate_cells(if search_text.is_empty() { "Search podcasts" } else { search_text }, query_width)
    };
    if search_area.width > 0 && search_area.height > 0 {
        if searching && usize::from(search_area.width) > prefix.width() {
            f.set_cursor(search_area.x + (prefix.width() + query.width()) as u16, search_area.y);
        }
        f.render_widget(Paragraph::new(Line::from(vec![
            Span::styled(prefix, Style::default().fg(theme.accent)),
            Span::styled(query, Style::default().fg(if searching || !search_text.is_empty() { theme.foreground } else { theme.muted })),
        ])), search_area);
    }

    let show_window = centered_list_window(p.shows.len(), p.show_index, discovery_rows[1].height as usize);
    let subscription_window = centered_list_window(p.subscriptions.len(), p.subscription_index, left[1].height.saturating_sub(2) as usize);
    let episode_window = centered_list_window(p.feed.as_ref().map_or(0, |feed| feed.episodes.len()), p.episode_index,
        columns[1].height.saturating_sub(2) as usize);
    let shows: Vec<ListItem> = p.shows.iter().skip(show_window.start).take(show_window.len()).map(|show| {
        ListItem::new(format!("{} {}", if p.subscribed(show) { "★" } else { " " }, show.title))
    }).collect();
    p.show_list_state.select((!p.shows.is_empty()).then_some(p.show_index));
    render_list_window(f, List::new(shows)
        .highlight_style(Style::default().fg(theme.accent).add_modifier(Modifier::BOLD)).highlight_symbol("› "),
        discovery_rows[1], &mut p.show_list_state, &show_window);
    let subscriptions: Vec<ListItem> = p.subscriptions.iter().skip(subscription_window.start).take(subscription_window.len()).map(|show| ListItem::new(format!("★ {}", show.title))).collect();
    p.subscription_list_state.select((!p.subscriptions.is_empty()).then_some(p.subscription_index));
    let subscriptions_title = format!(" Subscriptions [{}] ", p.subscriptions.len());
    render_list_window(f, List::new(subscriptions).block(Block::default().borders(Borders::ALL)
        .title(subscriptions_title).border_style(border(p.focus == PodcastPane::Subscriptions)))
        .highlight_style(Style::default().fg(theme.accent).add_modifier(Modifier::BOLD)).highlight_symbol("› "), left[1], &mut p.subscription_list_state, &subscription_window);
    if p.subscriptions.is_empty() {
        let inner = Block::default().borders(Borders::ALL).inner(left[1]);
        f.render_widget(Paragraph::new("No subscriptions yet.
Search with / or add a feed with a.").wrap(ratatui::widgets::Wrap { trim: true }).style(Style::default().fg(theme.muted)), inner);
    }
    let items: Vec<ListItem> = p.feed.as_ref().map(|feed| feed.episodes.iter().skip(episode_window.start).take(episode_window.len()).map(|e| {
        let duration = if e.duration.trim().is_empty() { "--:--".to_string() }
            else if let Ok(seconds) = e.duration.trim().parse::<u64>() { format_time(seconds) }
            else { e.duration.trim().to_string() };
        let label = right_aligned_duration(&e.title, &duration, columns[1].width.saturating_sub(6) as usize);
        ListItem::new(format!("{} {}", if p.downloaded.contains(&e.url) { "↓" } else { " " }, label))
    }).collect()).unwrap_or_default();
    p.episode_list_state.select(p.feed.as_ref().filter(|feed| !feed.episodes.is_empty()).map(|_| p.episode_index));
    let episodes_title = p.feed.as_ref().map(|feed| format!(" {} — Episodes · {} [o] ", feed.show.title, p.episode_sort.label())).unwrap_or_else(|| " Episodes ".into());
    render_list_window(f, List::new(items).block(Block::default().borders(Borders::ALL)
        .title(episodes_title).border_style(border(p.focus == PodcastPane::Episodes)))
        .highlight_style(Style::default().fg(theme.accent).add_modifier(Modifier::BOLD)).highlight_symbol("› "), columns[1], &mut p.episode_list_state, &episode_window);
    let mut details = Vec::new();
    if let Some(feed) = &p.feed {
        details.push(Line::from(Span::styled(feed.show.title.clone(), Style::default().fg(theme.accent).add_modifier(Modifier::BOLD))));
        details.push(Line::from(feed.show.author.clone()));
        details.push(Line::from(""));
        if let Some(e) = feed.episodes.get(p.episode_index) {
            details.push(Line::from(Span::styled(e.title.clone(), Style::default().fg(theme.foreground).add_modifier(Modifier::BOLD))));
            details.push(Line::from(e.date.clone()));
            if !e.duration.is_empty() { details.push(Line::from(format!("Duration: {}", e.duration))); }
            details.push(Line::from(""));
            details.push(Line::from(e.description.clone()));
        } else { details.push(Line::from(feed.description.clone())); }
    } else {
        details.push(Line::from("Discover podcasts with /"));
        details.push(Line::from("Add an RSS feed with a"));
        details.push(Line::from("Subscribe with f"));
        details.push(Line::from("Tab switches lists"));
        details.push(Line::from("Enter downloads and plays"));
        details.push(Line::from("d downloads for later"));
    }
    f.render_widget(Paragraph::new(details).wrap(ratatui::widgets::Wrap { trim: true })
        .block(Block::default().borders(Borders::ALL).title(" Podcast Details ").border_style(border(false))), columns[2]);
    let status = match p.prompt {
        Some(Prompt::Url) => format!("Podcast RSS feed URL: {}▏  [Enter submits · Esc cancels]", p.input),
        Some(Prompt::Search) => "Enter searches · Esc cancels".to_owned(),
        None => format!("{}  |  / Search · a Add URL · f Subscribe · F Subscriptions · R Refresh · o Sort episodes · s Stop", p.progress_text()),
    };
    f.render_widget(Paragraph::new(status).style(Style::default().fg(if p.busy { theme.warning } else { theme.accent_alt }))
        .wrap(ratatui::widgets::Wrap { trim: false }), rows[1]);
}

// Radio tab: station list + visualizer on the left like the Player tab, then
// station details and the station's recently played songs. Returns the
// visualizer area, which the shared player code draws into.
// The list only takes the rows it needs (up to 60% of the column, at least
// 5 rows); the visualizer below expands into all the remaining space.
fn split_list_and_visualizer(area: Rect, list_rows: usize) -> std::rc::Rc<[Rect]> {
    let max_list = (area.height as usize * 3 / 5).max(5);
    let list_height = (list_rows + 2).clamp(5, max_list) as u16;
    Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(list_height), Constraint::Min(7)])
        .split(area)
}

fn render_radio(f: &mut Frame, app: &mut App, area: Rect) -> Rect {
    use crate::radio::STATIONS;
    let theme = crate::theme::current();
    let (radio, status) = {
        let state = app.audio.shared_state.lock().unwrap();
        (state.radio.clone(), state.status)
    };
    let tuned_slug = radio.as_ref().map(|r| r.station.slug);

    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(50),
            Constraint::Percentage(25),
            Constraint::Percentage(25),
        ])
        .split(area);
    let filtered = app.radio_filtered_indices();
    let left = split_list_and_visualizer(columns[0], filtered.len());
    let name_width = STATIONS.iter().map(|s| s.name.width()).max().unwrap_or(0) + 2;
    let items: Vec<ListItem> = filtered
        .iter()
        .enumerate()
        .map(|(idx, &station_idx)| {
            let station = &STATIONS[station_idx];
            let is_highlighted = idx == app.radio_selected_index;
            let is_tuned = tuned_slug == Some(station.slug);
            let is_favorite = app.config.radio_favorites.iter().any(|f| f == station.slug);

            let text_style = if is_tuned {
                Style::default().fg(theme.success).add_modifier(Modifier::BOLD)
            } else if is_highlighted {
                Style::default().fg(theme.accent).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.foreground)
            };
            ListItem::new(Line::from(vec![
                Span::styled(if is_highlighted { "> " } else { "  " }, Style::default().fg(theme.accent)),
                Span::styled(if is_tuned { "=> " } else { "   " }, Style::default().fg(theme.success)),
                Span::styled(if is_favorite { "★ " } else { "  " }, Style::default().fg(theme.warning)),
                Span::styled(format!("{:<name_width$}", station.name), text_style),
                Span::styled(station.genre, Style::default().fg(theme.muted)),
            ]))
        })
        .collect();

    let mut title = String::from(" Radio Stations");
    if app.radio_favorites_only {
        title.push_str(" — favorites");
    }
    if app.search.active && !app.search.query.is_empty() {
        title.push_str(&format!(" (filtered: {})", app.search.query));
    }
    title.push_str(&format!(" [{}] ", filtered.len()));

    let list = List::new(items).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Double)
            .border_style(Style::default().fg(theme.accent))
            .title(title),
    );
    // Same centered scrolling as the queue list.
    let h = left[0].height.saturating_sub(2) as usize;
    let total = filtered.len();
    let half = h / 2;
    let offset = if total <= h || app.radio_selected_index < half {
        0
    } else if app.radio_selected_index >= total.saturating_sub(half) {
        total.saturating_sub(h)
    } else {
        app.radio_selected_index - half
    };
    *app.radio_list_state.offset_mut() = offset;
    app.radio_list_state.select((!filtered.is_empty()).then_some(app.radio_selected_index));
    f.render_stateful_widget(list, left[0], &mut app.radio_list_state);

    // The tuned station takes precedence, like the Player tab's active track.
    let shown = radio.as_ref().map(|r| r.station.clone()).or_else(|| {
        filtered.get(app.radio_selected_index).map(|&i| STATIONS[i].clone())
    });
    let label = |name: &'static str| Span::styled(name, Style::default().fg(theme.accent));
    let mut info = Vec::new();
    if let Some(ref station) = shown {
        let state_text = match (&radio, status) {
            (None, _) => ("Not tuned — press Enter", theme.muted),
            (Some(r), _) if r.connecting => ("Tuning in...", theme.warning),
            (Some(_), PlaybackStatus::Playing) => ("On air", theme.success),
            (Some(_), PlaybackStatus::Paused) => ("Paused", theme.warning),
            (Some(_), PlaybackStatus::Stopped) => ("Disconnected", theme.error),
        };
        info.push(Line::from(Span::styled(format!(" {}", station.name), Style::default().fg(theme.foreground).add_modifier(Modifier::BOLD))));
        info.push(Line::from(Span::styled(format!(" {}", station.description), Style::default().fg(theme.muted))));
        info.push(Line::from(""));
        info.push(Line::from(vec![label(" Genre:   "), Span::styled(station.genre, Style::default().fg(theme.accent_alt))]));
        info.push(Line::from(vec![label(" Status:  "), Span::styled(state_text.0, Style::default().fg(state_text.1))]));
        info.push(Line::from(vec![label(" Format:  "), Span::styled("MP3 · 128 kbps", Style::default().fg(theme.foreground))]));
        info.push(Line::from(vec![label(" Source:  "), Span::styled("SomaFM", Style::default().fg(theme.foreground))]));

        if let Some(song) = radio.as_ref().filter(|r| r.station == *station).and_then(|r| r.songs.first()) {
            info.push(Line::from(""));
            info.push(Line::from(Span::styled(" Now Playing", Style::default().fg(theme.success).add_modifier(Modifier::BOLD))));
            info.push(Line::from(vec![label(" Title:   "), Span::styled(song.title.clone(), Style::default().fg(theme.foreground).add_modifier(Modifier::BOLD))]));
            info.push(Line::from(vec![label(" Artist:  "), Span::styled(song.artist.clone(), Style::default().fg(theme.warning))]));
            if !song.album.is_empty() {
                info.push(Line::from(vec![label(" Album:   "), Span::styled(song.album.clone(), Style::default().fg(theme.foreground))]));
            }
        }
    } else {
        info.push(Line::from(""));
        info.push(Line::from(Span::styled("  No stations match this filter.", Style::default().fg(theme.muted).add_modifier(Modifier::ITALIC))));
    }
    f.render_widget(
        Paragraph::new(info)
            .wrap(ratatui::widgets::Wrap { trim: false })
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(theme.accent_alt))
                    .title(" Station Information "),
            ),
        columns[1],
    );

    let songs = radio.as_ref().map(|r| r.songs.as_slice()).unwrap_or_default();
    let recent: Vec<Line> = if radio.is_none() {
        vec![
            Line::from(""),
            Line::from(Span::styled("  Nothing tuned in", Style::default().fg(theme.muted).add_modifier(Modifier::ITALIC))),
            Line::from(Span::styled("  Pick a station and press Enter.", Style::default().fg(theme.muted))),
        ]
    } else if songs.is_empty() {
        vec![
            Line::from(""),
            Line::from(Span::styled("  Fetching song history...", Style::default().fg(theme.accent))),
        ]
    } else {
        songs.iter().enumerate().flat_map(|(i, song)| {
            let (marker, style) = if i == 0 {
                ("▶ ", Style::default().fg(theme.success).add_modifier(Modifier::BOLD))
            } else {
                ("  ", Style::default().fg(theme.foreground))
            };
            [
                Line::from(vec![Span::styled(marker, style), Span::styled(song.title.clone(), style)]),
                Line::from(Span::styled(format!("  {}", song.artist), Style::default().fg(theme.muted))),
            ]
        }).collect()
    };
    f.render_widget(
        Paragraph::new(recent)
            .wrap(ratatui::widgets::Wrap { trim: false })
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(theme.muted))
                    .title(" Recently Played "),
            ),
        columns[2],
    );

    left[1]
}

fn help_lines(screen: AppScreen) -> Vec<Line<'static>> {
    let h = |s: &'static str| Span::styled(s, Style::default().fg(crate::theme::current().accent).add_modifier(Modifier::BOLD));
    let k = |s: &'static str| Span::styled(s, Style::default().fg(crate::theme::current().warning));
    let d = |s: &'static str| Span::raw(s);

    match screen {
        AppScreen::Browser => vec![
            Line::from(h("Browser — Navigation")),
            Line::from(vec![k("  j / k  ↑ / ↓     "), d("Move cursor")]),
            Line::from(vec![k("  PgUp / PgDn       "), d("Jump 10 rows")]),
            Line::from(vec![k("  Home / End        "), d("First / last item")]),
            Line::from(vec![k("  l / →             "), d("Expand folder")]),
            Line::from(vec![k("  ← / Backspace     "), d("Collapse folder / go to parent")]),
            Line::from(vec![k("  Tab / Shift+Tab   "), d("Cycle focus: Files → Preview")]),
            Line::from(h("Browser — File Operations")),
            Line::from(vec![k("  Space             "), d("Toggle selection on file or folder")]),
            Line::from(vec![k("  Shift+↑ / ↓       "), d("Range-select multiple items")]),
            Line::from(vec![k("  Shift+Space       "), d("Select files in the highlighted folder or file’s folder")]),
            Line::from(vec![k("  *                 "), d("Select all / deselect all")]),
            Line::from(vec![k("  q                 "), d("Add selection / highlighted item to queue")]),
            Line::from(vec![k("  a                 "), d("Add selection to a playlist")]),
            Line::from(vec![k("  m                 "), d("Add highlighted folder to music library")]),
            Line::from(vec![k("  v                 "), d("Copy selection (opens destination browser)")]),
            Line::from(vec![k("  y                 "), d("Move selection (opens destination browser)")]),
            Line::from(vec![k("  x                 "), d("Convert selected or highlighted audio")]),
            Line::from(vec![k("  Y                 "), d("Copy path(s) to system clipboard")]),
            Line::from(vec![k("  d                 "), d("Delete selection (asks confirmation)")]),
            Line::from(vec![k("  F2                "), d("Rename highlighted file or folder")]),
            Line::from(vec![k("  n                 "), d("Create new folder")]),
            Line::from(vec![k("  h                 "), d("Toggle hidden files")]),
            Line::from(vec![k("  M                 "), d("Open or mount MTP storage (Android / USB)")]),
            Line::from(vec![k("  E                 "), d("Jump to external drives")]),
            Line::from(vec![k("  /                 "), d("Search files")]),
            Line::from(vec![k("  S                 "), d("Sync highlighted folder or current folder")]),
        ],
        AppScreen::Library => vec![
            Line::from(h("Library")),
            Line::from(vec![k("  Tab / Shift+Tab   "), d("Switch Playlists ↔ Tracks panel")]),
            Line::from(vec![k("  j / k  ↑ / ↓     "), d("Navigate")]),
            Line::from(vec![k("  PgUp / PgDn       "), d("Jump 10 rows")]),
            Line::from(vec![k("  Enter             "), d("Play folder recursively / tracks from cursor")]),
            Line::from(vec![k("  Space             "), d("Append track to queue")]),
            Line::from(vec![k("  e                 "), d("Open tag editor for selected track")]),
            Line::from(vec![k("  o                 "), d("Cycle sort: Default → Title → Artist → Album → Year → Duration")]),
            Line::from(vec![k("  a                 "), d("Add track to a playlist")]),
            Line::from(vec![k("  N                 "), d("New playlist (Playlists panel)")]),
            Line::from(vec![k("  D                 "), d("Delete playlist (with confirmation)")]),
            Line::from(vec![k("  x                 "), d("Remove track from current playlist")]),
            Line::from(vec![k("  d / Delete        "), d("Hide a Library track or remove its file")]),
            Line::from(vec![k("  R                 "), d("Re-scan music folders")]),
            Line::from(vec![k("  A                 "), d("Choose a folder to add to the Library")]),
            Line::from(vec![k("  F                 "), d("Manage music folders")]),
            Line::from(vec![k("  /                 "), d("Filter by title / artist / album / filename")]),
            Line::from(vec![k("  S                 "), d("Sync the whole music library")]),
        ],
        AppScreen::Queue => vec![
            Line::from(h("Shared Playback")),
            Line::from(vec![k("  Space / p / P     "), d("Play / pause")]),
            Line::from(vec![k("  n / b             "), d("Next / previous track")]),
            Line::from(vec![k("  s                 "), d("Stop playback")]),
            Line::from(vec![k("  Shift+← / →       "), d("Seek −5 / +5 seconds")]),
            Line::from(vec![k("  H / L             "), d("Seek −5 / +5 seconds (Vim style)")]),
            Line::from(vec![k("  + / -             "), d("Volume up / down by 2%")]),
            Line::from(vec![k("  r                 "), d("Cycle Repeat: Off → All → One")]),
            Line::from(vec![k("  z                 "), d("Toggle Shuffle")]),
            Line::from(h("Player")),
            Line::from(vec![k("  e                 "), d("Open equalizer and presets")]),
            Line::from(vec![k("  d / x             "), d("Remove selected item")]),
            Line::from(vec![k("  K / J  Ctrl+↑/↓   "), d("Move item up / down")]),
            Line::from(vec![k("  C                 "), d("Clear entire queue")]),
            Line::from(vec![k("  v                 "), d("Cycle visualizer: Spectrum → Mirror → Waveform → Levels")]),
            Line::from(vec![k("  V / Esc           "), d("Toggle full-window visualizer / return to Player")]),
            Line::from(vec![k("  [ / ]             "), d("Visualizer decay slower / faster")]),
            Line::from(vec![k("  PgUp / PgDn       "), d("Jump 10 songs")]),
            Line::from(vec![k("  Home / End        "), d("First / last song in queue")]),
            Line::from(vec![k("  Insert / Shift+↑↓ "), d("Toggle selection / select while moving")]),
            Line::from(vec![k("  * / c             "), d("Select all visible / copy selected songs")]),
            Line::from(vec![k("  Shift+PgUp/PgDn   "), d("Scroll plain lyrics")]),
        ],
        AppScreen::Podcasts => vec![
            Line::from(h("Podcasts")),
            Line::from(vec![k("  / / a             "), d("Search podcasts / add and subscribe to RSS feed URL")]),
            Line::from(vec![k("  Tab / ← / →       "), d("Cycle search results, subscriptions and episodes")]),
            Line::from(vec![k("  Enter / d         "), d("Open show or download and play episode / download only")]),
            Line::from(vec![k("  f / F / R         "), d("Subscribe or unsubscribe / focus subscriptions / refresh feed")]),
            Line::from(vec![k("  o                 "), d("Sort episodes: newest / oldest / title A–Z / title Z–A")]),
            Line::from(vec![k("  Space / s         "), d("Pause or resume / stop; episodes saved in ~/Podcasts")]),
        ],
        AppScreen::Radio => vec![
            Line::from(h("Radio")),
            Line::from(vec![k("  j / k  ↑ / ↓     "), d("Move through stations")]),
            Line::from(vec![k("  Enter             "), d("Tune in to highlighted station")]),
            Line::from(vec![k("  Space             "), d("Pause / resume live (reconnects on resume)")]),
            Line::from(vec![k("  n / b             "), d("Next / previous station")]),
            Line::from(vec![k("  s                 "), d("Stop radio")]),
            Line::from(vec![k("  f                 "), d("Toggle favorite station")]),
            Line::from(vec![k("  F                 "), d("Show favorites only")]),
            Line::from(vec![k("  /                 "), d("Search by name, genre or description")]),
            Line::from(vec![k("  Esc               "), d("Clear filters")]),
            Line::from(vec![k("  v  [ / ]          "), d("Visualizer mode / decay")]),
        ],
        AppScreen::Healer => vec![
            Line::from(h("Library Healer")),
            Line::from(vec![k("  s / Enter         "), d("Start scan  (Menu)")]),
            Line::from(vec![k("  y                 "), d("Open Sync Profiles  (Menu)")]),
            Line::from(vec![k("  n / e / d         "), d("Add / edit / delete profile  (Sync Profiles)")]),
            Line::from(vec![k("  a / Enter         "), d("Toggle sync on connect / preview transfer  (Sync Profiles)")]),
            Line::from(vec![k("  r                 "), d("View report  (Menu)")]),
            Line::from(vec![k("  f                 "), d("Go to file list  (Menu / Report)")]),
            Line::from(vec![k("  j / k  PgUp/PgDn  "), d("Navigate file list")]),
            Line::from(vec![k("  l                 "), d("Lookup tags online  (FileList / Preview)")]),
            Line::from(vec![k("  Enter             "), d("Preview matches  (FileList)")]),
            Line::from(vec![k("  ← / →             "), d("Cycle between matches  (Preview)")]),
            Line::from(vec![k("  Enter / a          "), d("Apply highlighted match  (Preview)")]),
            Line::from(vec![k("  e                 "), d("Open tag editor  (FileList / Preview)")]),
            Line::from(vec![k("  w / s             "), d("Save tags  (Editor)")]),
            Line::from(vec![k("  s                 "), d("Skip file  (FileList / Preview)")]),
            Line::from(vec![k("  Esc / q           "), d("Back")]),
        ],
    }
}

fn render_help_popup(f: &mut Frame, screen: AppScreen, scroll: u16) {
    let area = centered_rect_fixed(70, (f.size().height).saturating_sub(4).min(52), f.size());
    f.render_widget(Clear, area);

    let help_text = help_lines(screen);
    let scroll = scroll.min((help_text.len() as u16).saturating_sub(area.height.saturating_sub(2)));

    let popup_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(Style::default().fg(crate::theme::current().accent))
        .title(" Keyboard Shortcuts — j/k scroll, any other key to close ");

    let help_para = Paragraph::new(help_text)
        .block(popup_block)
        .scroll((scroll, 0));
    f.render_widget(help_para, area);
}

fn format_transfer_eta(seconds: u64) -> String {
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3599 => format!("{}m {:02}s", seconds / 60, seconds % 60),
        3600..=86399 => format!("{}h {:02}m", seconds / 3600, seconds / 60 % 60),
        _ => format!("{}d {}h", seconds / 86400, seconds / 3600 % 24),
    }
}

fn render_progress_popup(f: &mut Frame, progress: &crate::app::FileOperationProgress) {
    let area = centered_rect_fixed(60, 10, f.size());
    f.render_widget(Clear, area);

    let border_color = if progress.error.is_some() {
        crate::theme::current().error
    } else if progress.canceled {
        crate::theme::current().accent_alt
    } else {
        crate::theme::current().warning
    };

    let popup_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(Style::default().fg(border_color))
        .title(format!(" {} Files ", progress.op_type));

    let ratio = if progress.finished && progress.error.is_none() && !progress.canceled {
        1.0
    } else if progress.total_bytes > 0 {
        (progress.bytes_copied as f64 / progress.total_bytes as f64).min(0.99)
    } else if progress.total_files > 0 {
        (progress.completed_files as f64 / progress.total_files as f64).min(0.99)
    } else {
        0.0
    };
    let percent = (ratio * 100.0) as u16;
    let bar_width = area.width.saturating_sub(4) as usize;
    let filled_width = (bar_width as f64 * ratio) as usize;
    let empty_width = bar_width - filled_width;
    let progress_bar_str = format!(
        "{}{}",
        "█".repeat(filled_width),
        "░".repeat(empty_width)
    );

    let progress_details_str = if progress.total_bytes > 0 {
        format!(
            " {} {} of {} items ({} / {}) - {}%",
            progress.op_type,
            progress.completed_files,
            progress.total_files,
            format_size(progress.bytes_copied),
            format_size(progress.total_bytes),
            percent
        )
    } else {
        format!(
            " {} {} of {} items - {}%",
            progress.op_type,
            progress.completed_files,
            progress.total_files,
            percent
        )
    };

    let mut details = vec![
        Line::from(""),
        Line::from(progress_details_str),
        Line::from(""),
        Line::from(Span::styled(progress_bar_str, Style::default().fg(crate::theme::current().accent))),
        Line::from(""),
    ];

    if let Some(ref err) = progress.error {
        details.push(Line::from(vec![
            Span::styled(" Error: ", Style::default().fg(crate::theme::current().error).add_modifier(Modifier::BOLD)),
            Span::styled(err, Style::default().fg(crate::theme::current().error)),
        ]));
        details.push(Line::from(""));
        details.push(Line::from(Span::styled(" Press Esc or Enter to acknowledge ", Style::default().fg(crate::theme::current().muted))));
    } else if progress.canceled {
        details.push(Line::from(vec![
            Span::styled(
                if progress.finished { " Canceled " } else { " Canceling… " },
                Style::default().fg(crate::theme::current().accent_alt).add_modifier(Modifier::BOLD),
            ),
        ]));
        details.push(Line::from(""));
        if progress.finished {
            details.push(Line::from(Span::styled(" Press Esc or Enter to dismiss ", Style::default().fg(crate::theme::current().muted))));
        }
    } else {
        details.push(Line::from(vec![
            Span::styled(
                if progress.finalizing_file { " Finishing: " } else { " " },
                Style::default().fg(crate::theme::current().muted),
            ),
            Span::styled(
                if progress.current_file.is_empty() { "Preparing transfer…" } else { &progress.current_file },
                Style::default().fg(crate::theme::current().foreground),
            ),
        ]));
        let transfer_line = progress.transfer_estimate().map(|(rate, seconds)| {
            format!(" {}/s · About {} left", format_size(rate), format_transfer_eta(seconds))
        }).unwrap_or_else(|| {
            if progress.total_bytes > progress.bytes_copied && !progress.current_file.is_empty() {
                " Estimating time remaining…".to_owned()
            } else {
                String::new()
            }
        });
        details.push(Line::styled(transfer_line, Style::default().fg(crate::theme::current().muted)));
        details.push(Line::from(Span::styled(" Press Esc to cancel ", Style::default().fg(crate::theme::current().muted))));
    }

    let progress_para = Paragraph::new(details)
        .block(popup_block);

    f.render_widget(progress_para, area);
}

fn render_image_preview(f: &mut Frame, app: &mut App, area: Rect, path: &PathBuf) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    if let Some(error) = &app.image_error {
        f.render_widget(Paragraph::new(format!("Preview unavailable: {error}")), area);
        return;
    }
    if app.current_image_data.as_ref().map(|(p, _)| p != path).unwrap_or(true) {
        f.render_widget(
            Paragraph::new("Loading preview...").style(Style::default().fg(crate::theme::current().warning)),
            area,
        );
        return;
    }

    if let Some(picker) = app.picker.filter(|p| p.protocol_type != ratatui_image::picker::ProtocolType::Halfblocks) {
        let key = (path.clone(), area.width, area.height);
        if app.image_graphics_request.as_ref() != Some(&key)
            && let Some((_, image)) = &app.current_image_data {
                app.image_graphics.request(Some(crate::preview::GraphicsRequest {
                    path: path.clone(), width: area.width, height: area.height,
                    image: std::sync::Arc::clone(image), picker, kitty_id: 1, vinyl_phase: None,
                }));
                app.image_graphics_request = Some(key);
                app.current_image_protocol = None;
        }
        if let Some((request, result)) = app.image_graphics.poll() {
            match result {
                Ok(protocol) => app.current_image_protocol = Some((request.path, request.width, request.height, protocol)),
                Err(error) => app.image_error = Some(error),
            }
        }
        if let Some((_, _, _, protocol)) = &mut app.current_image_protocol {
            // Already resized and encoded by the worker; render without encoding again.
            protocol.render(area, f.buffer_mut());
        } else {
            f.render_widget(Paragraph::new("Preparing preview..."), area);
        }
        return;
    }

    // Fallback halfblock: si no hay picker (terminal sin soporte gráfico), pintamos con ▄ RGB
    let cached = app.current_image_lines.as_ref()
        .map(|(p, w, h, _)| p == path && *w == area.width && *h == area.height)
        .unwrap_or(false);

    if cached {
        if let Some((_, _, _, ref lines)) = app.current_image_lines {
            let res_w = lines.first().map(|l| l.width() as u16).unwrap_or(0);
            let res_h = lines.len() as u16;
            let dx = area.x + (area.width.saturating_sub(res_w)) / 2;
            let dy = area.y + (area.height.saturating_sub(res_h)) / 2;
            for (y, line) in lines.iter().enumerate() {
                f.render_widget(Paragraph::new(line.clone()), Rect::new(dx, dy + y as u16, res_w, 1));
            }
        }
        return;
    }

    if let Some((_, ref img)) = app.current_image_data {
        // Cada carácter ▄ representa dos filas de píxeles: fg = pixel de abajo, bg = pixel de arriba
        let area_w = area.width as u32;
        let area_h = (area.height as u32).saturating_mul(2);
        let resized = img.resize(area_w, area_h, image::imageops::FilterType::Triangle);
        let res_w = resized.width() as u16;
        let res_h = resized.height() as u16;
        let dx = area.x + (area.width.saturating_sub(res_w)) / 2;
        let dy = area.y + (area.height.saturating_sub(res_h / 2)) / 2;
        let mut lines = Vec::new();
        for y in 0..(res_h / 2) {
            let mut spans = Vec::with_capacity(res_w as usize);
            for x in 0..res_w {
                let p_top = resized.get_pixel(x as u32, y as u32 * 2);
                let p_bot = if y as u32 * 2 + 1 < res_h as u32 {
                    resized.get_pixel(x as u32, y as u32 * 2 + 1)
                } else {
                    p_top
                };
                spans.push(Span::styled(
                    "▄",
                    Style::default()
                        .fg(Color::Rgb(p_bot[0], p_bot[1], p_bot[2]))
                        .bg(Color::Rgb(p_top[0], p_top[1], p_top[2])),
                ));
            }
            lines.push(Line::from(spans));
        }
        app.current_image_lines = Some((path.clone(), area.width, area.height, lines.clone()));
        for (y, line) in lines.iter().enumerate() {
            f.render_widget(Paragraph::new(line.clone()), Rect::new(dx, dy + y as u16, res_w, 1));
        }
    }
}

fn cover_background(app: &App) -> [u8; 3] {
    match crate::theme::current().background {
        Color::Rgb(r, g, b) => [r, g, b],
        _ => app.picker.and_then(|p| p.background_color).map(|c| c.0).unwrap_or([0, 0, 0]),
    }
}

fn render_cover_preview(f: &mut Frame, app: &mut App, area: Rect, path: &PathBuf) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    // Keep the record compact in roomy player panes while still shrinking to
    // fit small windows. Both graphics and half-block renderers share this cap.
    let cover_height = area.height.min(10);
    let area = Rect::new(area.x, area.y + (area.height - cover_height) / 2,
        area.width, cover_height);

    if let Some(error) = &app.cover_error {
        f.render_widget(Paragraph::new(format!("Preview unavailable: {error}")), area);
        return;
    }
    if app.current_cover_data.as_ref().map(|(p, _)| p != path).unwrap_or(true) {
        f.render_widget(
            Paragraph::new("Loading preview...").style(Style::default().fg(crate::theme::current().warning)),
            area,
        );
        return;
    }

    let phase = app.vinyl_clock.phase(std::time::Duration::ZERO);
    if let Some(mut picker) = app.picker.filter(|p| p.protocol_type != ratatui_image::picker::ProtocolType::Halfblocks) {
        picker.background_color = Some(image::Rgb(cover_background(app)));
        // Terminal cells are taller than they are wide. Size in physical pixels
        // first so the disc remains round, then center its cell rectangle.
        let (fw, fh) = picker.font_size;
        let side = (u32::from(area.width) * u32::from(fw))
            .min(u32::from(area.height) * u32::from(fh));
        let width = (side / u32::from(fw.max(1))) as u16;
        let height = (side / u32::from(fh.max(1))) as u16;
        if width == 0 || height == 0 { return; }
        let disc_area = Rect::new(area.x + (area.width - width) / 2,
            area.y + (area.height - height) / 2, width, height);
        // Finish the current frame before requesting another. Slow terminal
        // encoders keep their last complete frame instead of starving the worker.
        if let Some((request, result)) = app.cover_graphics.poll() {
            app.cover_frame_pending = false;
            match result {
                Ok(protocol) => app.current_cover_protocol = Some((request.path, request.width, request.height, protocol)),
                Err(error) => app.cover_error = Some(error),
            }
        }
        // Pipeline the next display instant. At each 60 Hz deadline, show the
        // completed frame and prepare the next instead of waiting another tick.
        let phase = app.vinyl_clock.phase(crate::preview::VINYL_FRAME_INTERVAL);
        let key = (path.clone(), width, height, phase);
        if !app.cover_frame_pending && app.cover_graphics_request.as_ref() != Some(&key)
            && let Some((_, image)) = &app.current_cover_data {
                app.cover_graphics.request(Some(crate::preview::GraphicsRequest {
                    path: path.clone(), width, height,
                    image: std::sync::Arc::clone(image), picker, kitty_id: app.cover_next_kitty_id,
                    vinyl_phase: Some(phase),
                }));
                app.cover_graphics_request = Some(key);
                app.cover_frame_pending = true;
                // Upload into the hidden slot; never replace the visible image
                // while the terminal is still receiving its next frame.
                app.cover_next_kitty_id = if app.cover_next_kitty_id == 2 { 3 } else { 2 };
        }
        if let Some((_, w, h, protocol)) = &mut app.current_cover_protocol
            && *w == width && *h == height {
            protocol.render(disc_area, f.buffer_mut());
        }
        return;
    }

    let cached = app.current_cover_lines.as_ref()
        .map(|(p, w, h, angle, _)| p == path && *w == area.width && *h == area.height && *angle == phase)
        .unwrap_or(false);
    if !cached && let Some((_, image)) = &app.current_cover_data {
        let side = u32::from(area.width).min(u32::from(area.height) * 2);
        let image = crate::preview::vinyl_frame(image, side, phase);
        let background = cover_background(app);
        let rgb = |pixel: image::Rgba<u8>| {
            let a = u16::from(pixel[3]);
            let channel = |i: usize| ((u16::from(pixel[i]) * a + u16::from(background[i]) * (255 - a)) / 255) as u8;
            Color::Rgb(channel(0), channel(1), channel(2))
        };
        let mut lines = Vec::new();
        for y in 0..(side / 2) {
            let spans: Vec<_> = (0..side).map(|x| Span::styled("▄", Style::default()
                .fg(rgb(image.get_pixel(x, y * 2 + 1)))
                .bg(rgb(image.get_pixel(x, y * 2))))).collect();
            lines.push(Line::from(spans));
        }
        app.current_cover_lines = Some((path.clone(), area.width, area.height, phase, lines));
    }
    if let Some((_, _, _, _, lines)) = &app.current_cover_lines {
        let width = lines.first().map(|l| l.width() as u16).unwrap_or(0);
        let dx = area.x + area.width.saturating_sub(width) / 2;
        let dy = area.y + area.height.saturating_sub(lines.len() as u16) / 2;
        for (y, line) in lines.iter().enumerate() {
            f.render_widget(Paragraph::new(line.clone()), Rect::new(dx, dy + y as u16, width, 1));
        }
    }
}

// Parsea un archivo .desktop y muestra sus campos clave de forma legible en lugar del texto crudo
fn render_desktop_preview(f: &mut Frame, _app: &mut App, area: Rect, lines: &[String]) {
    let mut name = None;
    let mut generic_name = None;
    let mut comment = None;
    let mut exec = None;
    let mut icon = None;
    let mut terminal = None;
    let mut entry_type = None;
    let mut categories = None;
    let mut mime_type = None;

    for line in lines {
        let trimmed = line.trim();
        if trimmed.starts_with('#') || trimmed.is_empty() {
            continue;
        }
        if let Some(pos) = trimmed.find('=') {
            let key = trimmed[..pos].trim();
            let val = trimmed[pos + 1..].trim().to_string();
            match key {
                "Name" => name = Some(val),
                "GenericName" => generic_name = Some(val),
                "Comment" => comment = Some(val),
                "Exec" => exec = Some(val),
                "Icon" => icon = Some(val),
                "Terminal" => terminal = Some(val),
                "Type" => entry_type = Some(val),
                "Categories" => categories = Some(val),
                "MimeType" => mime_type = Some(val),
                _ => {}
            }
        }
    }

    let mut list_items = Vec::new();

    list_items.push(Line::from(vec![
        Span::styled("Desktop Entry Configuration", Style::default().fg(crate::theme::current().accent).add_modifier(Modifier::BOLD)),
    ]));
    list_items.push(Line::from(vec![
        Span::styled("─".repeat(area.width.saturating_sub(2) as usize), Style::default().fg(crate::theme::current().muted)),
    ]));
    list_items.push(Line::from(vec![]));

    let label_style = Style::default().fg(crate::theme::current().muted);
    let value_style = Style::default().fg(crate::theme::current().foreground);
    let highlight_value_style = Style::default().fg(crate::theme::current().warning);

    if let Some(n) = name {
        list_items.push(Line::from(vec![
            Span::styled("  Name:         ", label_style),
            Span::styled(n, Style::default().fg(crate::theme::current().success).add_modifier(Modifier::BOLD)),
        ]));
    }
    if let Some(gn) = generic_name {
        list_items.push(Line::from(vec![
            Span::styled("  Generic Name: ", label_style),
            Span::styled(gn, value_style),
        ]));
    }
    if let Some(t) = entry_type {
        list_items.push(Line::from(vec![
            Span::styled("  Type:         ", label_style),
            Span::styled(t, value_style),
        ]));
    }
    if let Some(e) = exec {
        list_items.push(Line::from(vec![
            Span::styled("  Exec Command: ", label_style),
            Span::styled(e, highlight_value_style),
        ]));
    }
    if let Some(term) = terminal {
        list_items.push(Line::from(vec![
            Span::styled("  Terminal:     ", label_style),
            Span::styled(term, value_style),
        ]));
    }
    if let Some(i) = icon {
        list_items.push(Line::from(vec![
            Span::styled("  Icon Name:    ", label_style),
            Span::styled(i, value_style),
        ]));
    }
    if let Some(c) = categories {
        list_items.push(Line::from(vec![
            Span::styled("  Categories:   ", label_style),
            Span::styled(c, value_style),
        ]));
    }
    if let Some(m) = mime_type {
        list_items.push(Line::from(vec![
            Span::styled("  Mime Types:   ", label_style),
            Span::styled(m, value_style),
        ]));
    }
    if let Some(comm) = comment {
        list_items.push(Line::from(vec![]));
        list_items.push(Line::from(vec![
            Span::styled("  Comment:", label_style),
        ]));
        list_items.push(Line::from(vec![
            Span::styled(format!("    {}", comm), Style::default().fg(crate::theme::current().muted).add_modifier(Modifier::ITALIC)),
        ]));
    }

    list_items.push(Line::from(vec![]));
    list_items.push(Line::from(vec![
        Span::styled("─".repeat(area.width.saturating_sub(2) as usize), Style::default().fg(crate::theme::current().muted)),
    ]));
    list_items.push(Line::from(vec![
        Span::styled("  Raw File Contents (First 5 lines):", label_style),
    ]));

    let raw_preview_lines = lines.iter().take(5);
    for raw_line in raw_preview_lines {
        list_items.push(Line::from(vec![
            Span::styled(format!("    {}", raw_line), Style::default().fg(crate::theme::current().muted)),
        ]));
    }

    let paragraph = Paragraph::new(list_items).wrap(ratatui::widgets::Wrap { trim: false });
    f.render_widget(paragraph, area);
}

fn render_text_preview(f: &mut Frame, app: &mut App, area: Rect, path: &PathBuf) {
    if area.height == 0 || area.width == 0 {
        return;
    }

    if let Some(error) = &app.text_error {
        f.render_widget(Paragraph::new(format!("Preview unavailable: {error}")), area);
        return;
    }

    let cached = app.current_text_data.as_ref()
        .map(|(p, _)| p == path)
        .unwrap_or(false);

    if !cached {
        f.render_widget(
            Paragraph::new(vec![
                Line::from(""),
                Line::from(Span::styled("  Loading preview...", Style::default().fg(crate::theme::current().warning))),
            ]),
            area,
        );
        return;
    }

    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_lowercase();

    // Los .desktop los manejamos aparte con su propio render especializado
    if ext == "desktop" {
        if let Some((_, ref lines)) = app.current_text_data {
            let lines = lines.clone();
            render_desktop_preview(f, app, area, &lines);
        }
        return;
    }

    let total_lines = app.current_text_data.as_ref().map(|(_, l)| l.len()).unwrap_or(0);
    let viewport_height = area.height as usize;
    let start_idx = app.text_scroll_offset.min(total_lines.saturating_sub(1));
    // Solo pintamos las líneas visibles, no hay buffer extra
    let end_idx = (start_idx + viewport_height).min(total_lines);

    let list_items: Vec<Line> = if let Some((_, ref lines)) = app.current_text_data {
        lines[start_idx..end_idx]
            .iter()
            .enumerate()
            .map(|(i, line_content)| {
                let line_num = start_idx + i + 1;
                let num_span = Span::styled(
                    format!("{:>4} │ ", line_num),
                    Style::default().fg(crate::theme::current().muted),
                );
                let mut spans = vec![num_span];
                spans.extend(highlight_line(line_content, &ext));
                Line::from(spans)
            })
            .collect()
    } else {
        vec![]
    };

    f.render_widget(Paragraph::new(list_items), area);
}

// Tokenizador minimalista para syntax highlighting en el preview de código.
// No es un parser completo, pero cubre keywords, strings, números y comentarios
// para los lenguajes más comunes.
fn highlight_line(line: &str, ext: &str) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    let len = chars.len();

    let comment_char = if matches!(ext, "py" | "sh" | "toml" | "yaml" | "yml" | "md") {
        Some('#')
    } else {
        None
    };

    while i < len {
        if comment_char == Some(chars[i]) {
            let comment_text: String = chars[i..].iter().collect();
            spans.push(Span::styled(comment_text, Style::default().fg(crate::theme::current().muted).add_modifier(Modifier::ITALIC)));
            break;
        }

        if i + 1 < len && chars[i] == '/' && chars[i+1] == '/' && !matches!(ext, "py" | "sh" | "toml" | "yaml" | "yml" | "md") {
            let comment_text: String = chars[i..].iter().collect();
            spans.push(Span::styled(comment_text, Style::default().fg(crate::theme::current().muted).add_modifier(Modifier::ITALIC)));
            break;
        }

        if i + 1 < len && chars[i] == '-' && chars[i+1] == '-' && ext == "sql" {
            let comment_text: String = chars[i..].iter().collect();
            spans.push(Span::styled(comment_text, Style::default().fg(crate::theme::current().muted).add_modifier(Modifier::ITALIC)));
            break;
        }

        if chars[i] == '"' || chars[i] == '\'' {
            let quote_char = chars[i];
            let mut string_val = String::new();
            string_val.push(quote_char);
            i += 1;
            let mut escaped = false;
            while i < len {
                let c = chars[i];
                string_val.push(c);
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == quote_char {
                    i += 1;
                    break;
                }
                i += 1;
            }
            spans.push(Span::styled(string_val, Style::default().fg(crate::theme::current().success)));
            continue;
        }

        if chars[i].is_alphabetic() || chars[i] == '_' {
            let mut word = String::new();
            while i < len && (chars[i].is_alphanumeric() || chars[i] == '_') {
                word.push(chars[i]);
                i += 1;
            }

            let style = if is_keyword(&word, ext) {
                Style::default().fg(crate::theme::current().accent_alt).add_modifier(Modifier::BOLD)
            } else if is_type_or_builtin(&word) {
                Style::default().fg(crate::theme::current().warning)
            } else if word.chars().next().map(|c| c.is_uppercase()).unwrap_or(false) {
                Style::default().fg(crate::theme::current().accent_alt)
            } else {
                Style::default().fg(crate::theme::current().foreground)
            };
            spans.push(Span::styled(word, style));
            continue;
        }

        if chars[i].is_numeric() {
            let mut num_str = String::new();
            while i < len && (chars[i].is_numeric() || chars[i] == '.') {
                num_str.push(chars[i]);
                i += 1;
            }
            spans.push(Span::styled(num_str, Style::default().fg(crate::theme::current().accent)));
            continue;
        }

        let c = chars[i];
        let c_str = c.to_string();
        let style = if "{}[Option]().,;+-*/%&|^!~=<>:?".contains(c) {
            Style::default().fg(crate::theme::current().muted)
        } else {
            Style::default().fg(crate::theme::current().foreground)
        };
        spans.push(Span::styled(c_str, style));
        i += 1;
    }

    spans
}

fn is_keyword(word: &str, ext: &str) -> bool {
    match ext {
        "rs" => matches!(
            word,
            "as" | "break" | "const" | "continue" | "crate" | "else" | "enum" | "extern" | "false"
                | "fn" | "for" | "if" | "impl" | "in" | "let" | "loop" | "match" | "mod" | "move"
                | "mut" | "pub" | "ref" | "return" | "self" | "Self" | "static" | "struct" | "super"
                | "trait" | "true" | "type" | "unsafe" | "use" | "where" | "while" | "async" | "await"
                | "dyn"
        ),
        "py" => matches!(
            word,
            "False" | "None" | "True" | "and" | "as" | "assert" | "async" | "await" | "break"
                | "class" | "continue" | "def" | "del" | "elif" | "else" | "except" | "finally"
                | "for" | "from" | "global" | "if" | "import" | "in" | "is" | "lambda" | "nonlocal"
                | "not" | "or" | "pass" | "raise" | "return" | "try" | "while" | "with" | "yield"
        ),
        "js" | "ts" => matches!(
            word,
            "break" | "case" | "catch" | "class" | "const" | "continue" | "debugger" | "default"
                | "delete" | "do" | "else" | "export" | "extends" | "finally" | "for" | "function"
                | "if" | "import" | "in" | "instanceof" | "new" | "return" | "super" | "switch"
                | "this" | "throw" | "try" | "typeof" | "var" | "void" | "while" | "with" | "yield"
                | "let" | "package" | "private" | "protected" | "public" | "static" | "interface"
                | "type" | "from" | "as"
        ),
        "c" | "cpp" | "h" | "hpp" => matches!(
            word,
            "auto" | "break" | "case" | "char" | "const" | "continue" | "default" | "do" | "double"
                | "else" | "enum" | "extern" | "float" | "for" | "goto" | "if" | "int" | "long"
                | "register" | "return" | "short" | "signed" | "sizeof" | "static" | "struct"
                | "switch" | "typedef" | "union" | "unsigned" | "void" | "volatile" | "while"
                | "class" | "namespace" | "using" | "template" | "typename" | "public" | "private"
                | "protected" | "virtual" | "override" | "inline"
        ),
        "go" => matches!(
            word,
            "break" | "default" | "func" | "interface" | "select" | "case" | "defer" | "go" | "map"
                | "struct" | "chan" | "else" | "goto" | "package" | "switch" | "const" | "fallthrough"
                | "if" | "range" | "type" | "continue" | "for" | "import" | "return" | "var"
        ),
        "java" | "kt" => matches!(
            word,
            "abstract" | "assert" | "boolean" | "break" | "byte" | "case" | "catch" | "char" | "class"
                | "const" | "continue" | "default" | "do" | "double" | "else" | "enum" | "extends"
                | "final" | "finally" | "float" | "for" | "goto" | "if" | "implements" | "import"
                | "instanceof" | "int" | "interface" | "long" | "native" | "new" | "package" | "private"
                | "protected" | "public" | "return" | "short" | "static" | "strictfp" | "super"
                | "switch" | "synchronized" | "this" | "throw" | "throws" | "transient" | "try"
                | "void" | "volatile" | "while" | "fun" | "val" | "var" | "when"
        ),
        "toml" | "yaml" | "yml" | "json" | "xml" | "html" | "css" | "md" | "sh" | "sql" => matches!(
            word,
            "true" | "false" | "null" | "select" | "insert" | "update" | "delete" | "from" | "where"
                | "and" | "or" | "not" | "join" | "on" | "group" | "by" | "order" | "having" | "limit"
        ),
        _ => false,
    }
}

fn is_type_or_builtin(word: &str) -> bool {
    matches!(
        word,
        "usize" | "u8" | "u16" | "u32" | "u64" | "u128" | "isize" | "i8" | "i16" | "i32" | "i64" | "i128"
            | "f32" | "f64" | "str" | "bool" | "char" | "String" | "Option" | "Result" | "Some" | "None"
            | "Ok" | "Err" | "Self" | "self" | "print" | "println" | "format" | "vec" | "Vec"
            | "int" | "float" | "double" | "boolean" | "void" | "string" | "number" | "any" | "unknown"
    )
}

fn render_library(f: &mut Frame, app: &mut App, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(28), Constraint::Percentage(72)].as_ref())
        .split(area);

    render_library_playlists(f, app, chunks[0]);
    render_library_tracks(f, app, chunks[1]);  // needs &mut for ListState
}

fn render_library_playlists(f: &mut Frame, app: &App, area: Rect) {
    let focused = app.library.focused_panel == LibraryPanel::Playlists;
    let border_style = if focused {
        Style::default().fg(crate::theme::current().accent)
    } else {
        Style::default().fg(crate::theme::current().muted)
    };

    let names = LibraryState::playlist_names(&app.collections);
    let filter_query = if app.search.active { app.search.query.as_str() } else { "" };
    let total_tracks = app.library.tracks.len();

    let items: Vec<ListItem> = names.iter().enumerate().map(|(i, name)| {
        let is_sel = i == app.library.playlist_index;
        let smart = LibraryState::smart_playlist_name(i, &app.collections);

        let count = if i == 0 {
            Some(total_tracks)
        } else if let Some(smart) = smart {
            app.library.smart_playlist_count(smart, &app.stats)
        } else {
            Some(app.collections.collections.get(name).map_or(0, Vec::len))
        };
        let prefix = if smart.is_some() { " ~ " } else { " " };
        let label = playlist_label(name, count, usize::from(area.width.saturating_sub(2)).saturating_sub(prefix.len()));

        let style = if is_sel && focused {
            Style::default().fg(crate::theme::current().background).bg(crate::theme::current().accent).add_modifier(Modifier::BOLD)
        } else if is_sel {
            Style::default().fg(crate::theme::current().accent)
        } else if smart.is_some() {
            Style::default().fg(crate::theme::current().warning)
        } else {
            Style::default().fg(crate::theme::current().foreground)
        };
        ListItem::new(Line::from(Span::styled(format!("{prefix}{label}"), style)))
    }).collect();

    let title = if filter_query.is_empty() {
        " Playlists ".to_string()
    } else {
        format!(" Playlists  / {} ", filter_query)
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border_style)
        .title(title);

    let list = List::new(items).block(block);
    let mut selection = ListState::default().with_selected(Some(app.library.playlist_index));
    f.render_stateful_widget(list, area, &mut selection);
}

fn render_library_tracks(f: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.library.focused_panel == LibraryPanel::Tracks;
    let border_style = if focused {
        Style::default().fg(crate::theme::current().accent)
    } else {
        Style::default().fg(crate::theme::current().muted)
    };

    let filter_query = if app.search.active { app.search.query.as_str() } else { "" };

    // Stats panel replaces the track list
    let playlist_name = LibraryState::smart_playlist_name(app.library.playlist_index, &app.collections)
        .unwrap_or_default();
    if playlist_name == "Stats" {
        render_stats_panel(f, app, area);
        return;
    }

    let visible = app.library.visible_tracks(&app.collections, filter_query, &app.stats);

    let scan_suffix = match app.library.scan_state {
        ScanState::Scanning => " [Scanning…]",
        ScanState::Done => "",
        ScanState::Idle => "",
    };
    let duplicates = playlist_name == DUPLICATED_PLAYLIST;
    let count = visible.len();
    let filter_suffix = if filter_query.is_empty() {
        String::new()
    } else {
        format!(" / {} ({} results)", filter_query, count)
    };
    let sort_label = if app.library.sort != LibrarySort::Default {
        format!(" [Sort: {}]", app.library.sort.label())
    } else {
        String::new()
    };
    let marked_count = app.library.selected_tracks.len();
    let marked_label = if marked_count > 0 {
        format!("  [● {} selected — E: bulk edit]", marked_count)
    } else {
        String::new()
    };
    let title = if duplicates {
        format!(" Duplicated ({count})  [d] Remove  [/] Filter{scan_suffix} ")
    } else {
        format!(" Library  [d] Remove  [A] Add folder  [F] Folders — {} tracks{}{}{}{}  [o] Sort  [m] Mark ", app.library.tracks.len(), filter_suffix, sort_label, scan_suffix, marked_label)
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border_style)
        .title(title);
    let inner = block.inner(area);
    f.render_widget(block, area);

    if app.library.tracks.is_empty() && (app.config.music_folders.is_empty() || app.library.scan_state == ScanState::Idle) {
        let msg = if app.config.music_folders.is_empty() {
            "Press A to choose a music folder."
        } else {
            "Press R to scan your music library"
        };
        let p = Paragraph::new(vec![
            Line::from(""),
            Line::from(Span::styled(
                format!("  {}", msg),
                Style::default().fg(crate::theme::current().muted).add_modifier(Modifier::ITALIC),
            )),
        ]);
        f.render_widget(p, inner);
        return;
    }

    if duplicates && visible.is_empty() {
        let message = if !filter_query.is_empty() {
            "No duplicate candidates match this filter."
        } else if app.library.scan_state == ScanState::Scanning {
            "Scanning for duplicate candidates…"
        } else {
            "No duplicate candidates found."
        };
        f.render_widget(Paragraph::new(message), inner);
        return;
    }

    let path_rows = if duplicates { 2 } else { 0 };
    let track_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(0), Constraint::Length(path_rows)])
        .split(inner);
    if duplicates && let Some(track) = visible.get(app.library.track_index) {
        let path = track.path.to_string_lossy();
        f.render_widget(Paragraph::new(path).wrap(Wrap { trim: false }), track_chunks[2]);
    }

    let active_track = {
        let state = app.audio.shared_state.lock().unwrap();
        state.current_track.clone()
    };

    let col_w = inner.width as usize;
    let third_col_label = match playlist_name {
        "Most Played" | "Top 100" => "Plays",
        "Most Skipped" => "Skips",
        DUPLICATED_PLAYLIST => "File",
        _ => "Album",
    };
    let header_text = library_track_row("  ", "#", ["Artist", "Title", third_col_label], "Time", col_w);
    let header = Paragraph::new(Line::from(Span::styled(
        header_text,
        Style::default().fg(crate::theme::current().muted).add_modifier(Modifier::BOLD),
    )));
    f.render_widget(header, track_chunks[0]);

    let list_area = track_chunks[1];
    let track_window = centered_list_window(visible.len(), app.library.track_index, list_area.height as usize);
    let items: Vec<ListItem> = visible.iter().enumerate().skip(track_window.start).take(track_window.len()).map(|(i, track)| {
        let is_sel = i == app.library.track_index;
        let is_playing = active_track.as_ref().map(|p| p == &track.path).unwrap_or(false);
        let is_marked = app.library.selected_tracks.contains(&track.path);

        let track_num = track.track.map(|n| format!("{:02}", n)).unwrap_or_else(|| "--".to_string());
        let artist = track.artist.as_deref().unwrap_or("Unknown Artist");
        let title = track.title.as_deref().unwrap_or_else(|| {
            track.path.file_stem().and_then(|s| s.to_str()).unwrap_or("?")
        });
        let dur = track.duration_secs.map(format_time).unwrap_or_else(|| "--:--".to_string());

        // For stats-based smart playlists, show play/skip count instead of album.
        let third_col: String = match playlist_name {
            "Most Played" | "Top 100" => {
                let n = app.stats.tracks.get(&track.path).map(|s| s.play_count).unwrap_or(0);
                format!("{} plays", n)
            }
            "Most Skipped" => {
                let n = app.stats.tracks.get(&track.path).map(|s| s.skip_count).unwrap_or(0);
                format!("{} skips", n)
            }
            DUPLICATED_PLAYLIST => track.path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            _ => track.album.as_deref().unwrap_or("").to_string(),
        };

        // Layout: [●/♪/space][#][artist][title][album/count][dur]
        let icon = if is_marked { "● " } else if is_playing { "♪ " } else { "  " };
        let text = library_track_row(icon, &track_num, [artist, title, &third_col], &dur, col_w);

        let style = if is_marked && is_sel && focused {
            Style::default().fg(crate::theme::current().background).bg(crate::theme::current().warning).add_modifier(Modifier::BOLD)
        } else if is_marked {
            Style::default().fg(crate::theme::current().warning)
        } else if is_sel && focused {
            Style::default().fg(crate::theme::current().background).bg(crate::theme::current().accent).add_modifier(Modifier::BOLD)
        } else if is_sel {
            Style::default().fg(crate::theme::current().accent)
        } else if is_playing {
            Style::default().fg(crate::theme::current().success)
        } else {
            Style::default().fg(crate::theme::current().foreground)
        };

        ListItem::new(Line::from(Span::styled(text, style)))
    }).collect();

    let list = List::new(items);

    app.library_track_list_state.select(Some(app.library.track_index));
    render_list_window(f, list, list_area, &mut app.library_track_list_state, &track_window);
}

fn library_track_row(icon: &str, number: &str, columns: [&str; 3], time: &str, width: usize) -> String {
    let metadata_width = width.saturating_sub(time.width().max(7) + 2);
    let prefix = format!("{icon}{:<4}", truncate_cells(number, 3));
    let mut metadata = truncate_cells(&prefix, metadata_width);
    let remaining = metadata_width.saturating_sub(prefix.width());
    let artist_width = remaining / 4;
    let title_width = remaining / 2;
    let third_width = remaining - artist_width - title_width;
    for (text, budget) in columns.into_iter().zip([artist_width, title_width, third_width]) {
        let text = truncate_cells(text, budget);
        metadata.push_str(&text);
        metadata.extend(std::iter::repeat_n(' ', budget.saturating_sub(text.width())));
    }
    right_aligned_duration(&metadata, time, width)
}

fn render_stats_panel(f: &mut Frame, app: &App, area: Rect) {
    let focused = app.library.focused_panel == LibraryPanel::Tracks;
    let border_style = if focused {
        Style::default().fg(crate::theme::current().accent)
    } else {
        Style::default().fg(crate::theme::current().muted)
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border_style)
        .title(" Listening Stats ");

    let stats = &app.stats;
    let tracks = &app.library.tracks;

    let total_secs = stats.total_listen_secs();
    let total_h = total_secs / 3600;
    let total_m = (total_secs % 3600) / 60;

    let avg_secs = stats.avg_session_secs();
    let avg_h = avg_secs / 3600;
    let avg_m = (avg_secs % 3600) / 60;

    let longest = stats.longest_session_secs();
    let long_h = longest / 3600;
    let long_m = (longest % 3600) / 60;

    let most_played = stats.most_played_paths(1).into_iter().next()
        .and_then(|(path, count)| {
            let name = tracks.iter().find(|t| t.path == path)
                .and_then(|t| t.title.clone())
                .or_else(|| path.file_stem().map(|s| s.to_string_lossy().into_owned()))?;
            Some(format!("{} ({} plays)", name, count))
        })
        .unwrap_or_else(|| "—".to_string());

    let most_skipped = stats.most_skipped_paths(1).into_iter().next()
        .and_then(|(path, count)| {
            let name = tracks.iter().find(|t| t.path == path)
                .and_then(|t| t.title.clone())
                .or_else(|| path.file_stem().map(|s| s.to_string_lossy().into_owned()))?;
            Some(format!("{} ({} skips)", name, count))
        })
        .unwrap_or_else(|| "—".to_string());

    let fav_genre = favorite_genre(stats, tracks).unwrap_or_else(|| "—".to_string());

    let label = |s: &str| Span::styled(format!("  {:22}", s), Style::default().fg(crate::theme::current().accent).add_modifier(Modifier::BOLD));
    let value = |s: String| Span::styled(s, Style::default().fg(crate::theme::current().foreground));
    let dim_value = |s: String| Span::styled(s, Style::default().fg(crate::theme::current().muted));

    let lines: Vec<Line> = vec![
        Line::from(""),
        Line::from(vec![label("Hours Listened:"), value(format!("{}h {}m", total_h, total_m))]),
        Line::from(vec![label("Total Plays:"), value(stats.total_plays().to_string())]),
        Line::from(vec![label("Total Skips:"), value(stats.total_skips().to_string())]),
        Line::from(""),
        Line::from(vec![label("Sessions:"), value(stats.sessions.len().to_string())]),
        Line::from(vec![label("Avg Session:"), if avg_secs == 0 { dim_value("—".to_string()) } else { value(if avg_h > 0 { format!("{}h {}m", avg_h, avg_m) } else { format!("{}m", avg_m) }) }]),
        Line::from(vec![label("Longest Session:"), if longest == 0 { dim_value("—".to_string()) } else { value(if long_h > 0 { format!("{}h {}m", long_h, long_m) } else { format!("{}m", long_m) }) }]),
        Line::from(""),
        Line::from(vec![label("Most Played:"), Span::styled(most_played, Style::default().fg(crate::theme::current().success))]),
        Line::from(vec![label("Most Skipped:"), Span::styled(most_skipped, Style::default().fg(crate::theme::current().warning))]),
        Line::from(vec![label("Favorite Genre:"), Span::styled(fav_genre, Style::default().fg(crate::theme::current().accent_alt))]),
    ];

    let para = Paragraph::new(lines).block(block);
    f.render_widget(para, area);
}

fn render_bulk_tag_editor_popup(f: &mut Frame, app: &App) {
    use crate::app::InputMode;
    let editor = match &app.library.bulk_tag_editor {
        Some(e) => e,
        None => return,
    };

    let area = centered_rect_fixed(72, 16, f.size());
    f.render_widget(Clear, area);

    let popup_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(Style::default().fg(crate::theme::current().warning))
        .title(format!(" Bulk Tag Editor — {} tracks ", editor.paths.len()));

    let inner = popup_block.inner(area);
    f.render_widget(popup_block, area);

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(Span::styled(
        "  Empty fields are skipped — only filled fields apply to all selected tracks",
        Style::default().fg(crate::theme::current().muted).add_modifier(Modifier::ITALIC),
    )));
    for (i, field_name) in BULK_TAG_FIELD_NAMES.iter().enumerate() {
        let is_active = i == editor.active_field;
        let is_editing = is_active && app.input_mode == InputMode::BulkTagEdit;
        let value = &editor.fields[i];

        let label_style = if is_active {
            Style::default().fg(crate::theme::current().warning).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(crate::theme::current().muted)
        };
        let value_style = if is_editing {
            Style::default().fg(crate::theme::current().warning)
        } else {
            Style::default().fg(crate::theme::current().foreground)
        };
        let skip_hint = if value.is_empty() && !is_editing {
            Span::styled(" (skip)", Style::default().fg(crate::theme::current().muted).add_modifier(Modifier::ITALIC))
        } else {
            Span::raw("")
        };
        let prefix = if is_active { "> " } else { "  " };
        lines.push(Line::from(vec![
            Span::styled(format!("{}  {:<9}: ", prefix, field_name), label_style),
            Span::styled(value.as_str(), value_style),
            if is_editing { Span::styled("█", Style::default().fg(crate::theme::current().warning)) } else { Span::raw("") },
            skip_hint,
        ]));
    }
    lines.push(Line::from(""));

    if let Some(progress) = current_bulk_tag_progress(app) {
        lines.push(render_bulk_tag_progress_line(&progress, inner.width.saturating_sub(4) as usize));
        lines.push(Line::from(Span::styled(
            "  Saving tags... keep Stash open",
            Style::default().fg(crate::theme::current().muted).add_modifier(Modifier::ITALIC),
        )));
    } else {
        let status_line = if let Some(ref msg) = editor.save_result {
        let color = if msg.starts_with('✓') { crate::theme::current().success } else { crate::theme::current().warning };
        Line::from(Span::styled(format!("  {}", msg), Style::default().fg(color)))
        } else {
        Line::from(vec![
            Span::styled("  Enter", Style::default().fg(crate::theme::current().warning)),
            Span::styled(": edit field  ", Style::default().fg(crate::theme::current().muted)),
            Span::styled("Tab", Style::default().fg(crate::theme::current().warning)),
            Span::styled(": next  ", Style::default().fg(crate::theme::current().muted)),
            Span::styled("w", Style::default().fg(crate::theme::current().warning)),
            Span::styled(" / ", Style::default().fg(crate::theme::current().muted)),
            Span::styled("Ctrl+S", Style::default().fg(crate::theme::current().warning)),
            Span::styled(": save all  ", Style::default().fg(crate::theme::current().muted)),
            Span::styled("Esc", Style::default().fg(crate::theme::current().warning)),
            Span::styled(": close", Style::default().fg(crate::theme::current().muted)),
        ])
        };
        lines.push(status_line);
    }

    let para = Paragraph::new(lines);
    f.render_widget(para, inner);

    // Terminal cursor when editing
    if app.input_mode == InputMode::BulkTagEdit {
        let field_line_y = inner.y + 1 + editor.active_field as u16;
        let prefix_width = 2 + 2 + 9 + 2;
        let value_before: String = editor.fields[editor.active_field].chars().take(editor.cursor_pos).collect();
        let cursor_x = (inner.x + prefix_width + value_before.width() as u16)
            .min(inner.x + inner.width.saturating_sub(2));
        f.set_cursor(cursor_x, field_line_y);
    }
}

fn current_bulk_tag_progress(app: &App) -> Option<BulkTagProgress> {
    app.bulk_tag_progress
        .as_ref()
        .map(|progress| progress.lock().unwrap().clone())
}

fn render_bulk_tag_progress_line(progress: &BulkTagProgress, width: usize) -> Line<'static> {
    let pct = progress.done.saturating_mul(100).checked_div(progress.total).unwrap_or(0);
    let label = format!("  Saving {}/{} ({}%) ", progress.done, progress.total, pct);
    let bar_width = width.saturating_sub(label.width()).max(8);
    let filled = bar_width.saturating_mul(progress.done).checked_div(progress.total).unwrap_or(0).min(bar_width);
    let empty = bar_width.saturating_sub(filled);

    Line::from(vec![
        Span::styled(label, Style::default().fg(crate::theme::current().warning).add_modifier(Modifier::BOLD)),
        Span::styled("█".repeat(filled), Style::default().fg(crate::theme::current().warning)),
        Span::styled("░".repeat(empty), Style::default().fg(crate::theme::current().muted)),
    ])
}

fn render_tag_editor_popup(f: &mut Frame, app: &App) {
    let editor = match &app.library.tag_editor {
        Some(e) => e,
        None => return,
    };

    let area = centered_rect_fixed(72, 16, f.size());
    f.render_widget(Clear, area);

    let nav_hint = if editor.track_list.len() > 1 {
        format!(" [{}/{}]", editor.track_list_idx + 1, editor.track_list.len())
    } else {
        String::new()
    };
    let popup_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(Style::default().fg(crate::theme::current().accent))
        .title(format!(" Tag Editor{} — {} ", nav_hint, editor.path.file_name().and_then(|n| n.to_str()).unwrap_or("?")));

    let inner = popup_block.inner(area);
    f.render_widget(popup_block, area);

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(""));
    for (i, field_name) in TAG_FIELD_NAMES.iter().enumerate() {
        let is_active = i == editor.active_field;
        let is_editing = is_active && app.input_mode == InputMode::TagEdit;
        let value = &editor.fields[i];

        let label_style = if is_active {
            Style::default().fg(crate::theme::current().accent).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(crate::theme::current().muted)
        };
        let value_style = if is_editing {
            Style::default().fg(crate::theme::current().warning)
        } else {
            Style::default().fg(crate::theme::current().foreground)
        };
        let prefix = if is_active { "> " } else { "  " };
        lines.push(Line::from(vec![
            Span::styled(format!("{}  {:<9}: ", prefix, field_name), label_style),
            Span::styled(value.as_str(), value_style),
            if is_editing { Span::styled("█", Style::default().fg(crate::theme::current().warning)) } else { Span::raw("") },
        ]));
    }
    lines.push(Line::from(""));

    let status_line = if let Some(ref result) = editor.save_result {
        match result {
            Ok(()) => Line::from(Span::styled("  Saved successfully!", Style::default().fg(crate::theme::current().success))),
            Err(e) => Line::from(Span::styled(format!("  Error: {}", e), Style::default().fg(crate::theme::current().error))),
        }
    } else {
        let mut hint_spans = vec![
            Span::styled("  Enter", Style::default().fg(crate::theme::current().accent)),
            Span::styled(": edit  ", Style::default().fg(crate::theme::current().muted)),
            Span::styled("Tab", Style::default().fg(crate::theme::current().accent)),
            Span::styled(": next field  ", Style::default().fg(crate::theme::current().muted)),
            Span::styled("w", Style::default().fg(crate::theme::current().accent)),
            Span::styled(": save  ", Style::default().fg(crate::theme::current().muted)),
            Span::styled("Esc", Style::default().fg(crate::theme::current().accent)),
            Span::styled(": close", Style::default().fg(crate::theme::current().muted)),
        ];
        if editor.track_list.len() > 1 {
            hint_spans.push(Span::styled("  n/p", Style::default().fg(crate::theme::current().accent)));
            hint_spans.push(Span::styled(": next/prev", Style::default().fg(crate::theme::current().muted)));
        }
        Line::from(hint_spans)
    };
    lines.push(status_line);

    let para = Paragraph::new(lines);
    f.render_widget(para, inner);

    // Position terminal cursor when editing
    if app.input_mode == InputMode::TagEdit {
        let field_line_y = inner.y + 1 + editor.active_field as u16;
        let prefix_width = 2 + 2 + 9 + 2; // "> " + "  " + fieldname padded + ": "
        let value_before: String = editor.fields[editor.active_field].chars().take(editor.cursor_pos).collect();
        let cursor_x = (inner.x + prefix_width + value_before.width() as u16)
            .min(inner.x + inner.width.saturating_sub(2));
        f.set_cursor(cursor_x, field_line_y);
    }
}

// ── Library Healer UI ─────────────────────────────────────────────────────────

fn render_healer(f: &mut Frame, app: &mut App, area: Rect) {
    match app.healer.screen {
        HealerScreen::Menu     => render_healer_menu(f, app, area),
        HealerScreen::SyncProfiles => render_sync_profiles(f, app, area),
        HealerScreen::Scanning => render_healer_scanning(f, app, area),
        HealerScreen::Report   => render_healer_report(f, app, area),
        HealerScreen::FileList => render_healer_filelist(f, app, area),
        HealerScreen::Preview  => render_healer_preview(f, app, area),
        HealerScreen::Editor   => render_healer_editor(f, app, area),
    }
}

fn render_healer_menu(f: &mut Frame, app: &App, area: Rect) {
    let block = Block::default()
        .title(" Library Healer ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(crate::theme::current().accent));

    let scan_status = match app.healer.scan_state {
        HealScanState::Idle     => "Not scanned yet",
        HealScanState::Scanning => "Scanning...",
        HealScanState::Done     => "Scan complete",
    };
    let file_count = app.healer.files.len();

    let lines = vec![
        Line::from(""),
        Line::from(Span::styled("  Library Healer scans your music files for missing metadata", Style::default().fg(crate::theme::current().muted))),
        Line::from(Span::styled("  and suggests fixes using filename patterns and MusicBrainz.", Style::default().fg(crate::theme::current().muted))),
        Line::from(""),
        Line::from(vec![
            Span::styled("  Status: ", Style::default().fg(crate::theme::current().muted)),
            Span::styled(scan_status, Style::default().fg(crate::theme::current().warning)),
        ]),
        Line::from(vec![
            Span::styled("  Files with issues: ", Style::default().fg(crate::theme::current().muted)),
            Span::styled(file_count.to_string(), Style::default().fg(crate::theme::current().error)),
        ]),
        Line::from(""),
        Line::from(Span::styled("  [s/Enter]  Scan library", Style::default().fg(crate::theme::current().accent))),
        Line::from(Span::styled("  [r]        View report", Style::default().fg(crate::theme::current().accent))),
        Line::from(Span::styled("  [f]        Browse files with issues", Style::default().fg(crate::theme::current().accent))),
        Line::from(Span::styled("  [y]        Sync Profiles", Style::default().fg(crate::theme::current().accent))),
        Line::from(""),
        Line::from(Span::styled("  [1] Browser  [2] Queue  [3] Library  [Esc] Back", Style::default().fg(crate::theme::current().muted))),
    ];

    let para = Paragraph::new(lines).block(block);
    f.render_widget(para, area);
}

fn render_sync_profiles(f: &mut Frame, app: &App, area: Rect) {
    use crate::sync::Source;
    let rows = Layout::default().direction(Direction::Vertical)
        .constraints([Constraint::Min(4), Constraint::Length(5)]).split(area);
    let profiles: Vec<_> = app.sync_profiles.iter().map(|(name, profile)| {
        let source = match &profile.source {
            Source::Folder(path) => path.display().to_string(),
            Source::Library => "Music library".into(),
        };
        let destination = if let Some(phone) = &profile.phone {
            format!("{phone}{}", profile.destination.display())
        } else {
            profile.destination.display().to_string()
        };
        ListItem::new(vec![
            Line::from(format!("{name}  ·  On connect: {}", if profile.on_connect { "On" } else { "Off" })),
            Line::from(format!("  {source} → {destination}")),
        ])
    }).collect();
    let mut selection = ListState::default().with_selected((!profiles.is_empty()).then_some(app.sync_profile_index));
    let block = Block::default().title(" Sync Profiles ").borders(Borders::ALL);
    if profiles.is_empty() {
        f.render_widget(Paragraph::new("No sync profiles. Press n to add one.").block(block), rows[0]);
    } else {
        f.render_stateful_widget(List::new(profiles).block(block).highlight_symbol("› ")
            .highlight_style(Style::default().fg(crate::theme::current().accent)), rows[0], &mut selection);
    }
    let devices = if app.mtp_phones.is_empty() {
        "No Android phones detected".into()
    } else {
        app.mtp_phones.iter().map(|phone| phone.name.as_str()).collect::<Vec<_>>().join(", ")
    };
    f.render_widget(Paragraph::new(vec![
        Line::from(devices),
        Line::from(app.sync_profile_message.as_str()),
        Line::from("n Add  e Edit  d Delete  a Toggle on connect  Enter Preview  Esc Back"),
    ]).wrap(Wrap { trim: false }), rows[1]);
}

fn render_healer_scanning(f: &mut Frame, app: &App, area: Rect) {
    let (done, total, current_file) = {
        let p = app.healer.scan_progress.lock().unwrap();
        (p.0, p.1, p.2.clone())
    };

    let block = Block::default()
        .title(" Scanning Library... ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(crate::theme::current().warning));

    let progress_pct = done.saturating_mul(100).checked_div(total).unwrap_or(0);
    let bar_width = area.width.saturating_sub(10) as usize;
    let filled = bar_width * progress_pct / 100;
    let bar = format!("[{}{}]", "=".repeat(filled), " ".repeat(bar_width.saturating_sub(filled)));

    let lines = vec![
        Line::from(""),
        Line::from(Span::styled(format!("  Scanning: {}/{}", done, total), Style::default().fg(crate::theme::current().foreground))),
        Line::from(""),
        Line::from(Span::styled(format!("  {}", bar), Style::default().fg(crate::theme::current().success))),
        Line::from(""),
        Line::from(Span::styled(format!("  {}", current_file), Style::default().fg(crate::theme::current().muted))),
        Line::from(""),
        Line::from(Span::styled("  [Esc] Cancel", Style::default().fg(crate::theme::current().muted))),
    ];

    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_healer_report(f: &mut Frame, app: &App, area: Rect) {
    let block = Block::default()
        .title(" Health Report ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(crate::theme::current().accent));

    if let Some(ref r) = app.healer.report {
        let sick = r.total.saturating_sub(r.healthy);
        let lines = vec![
            Line::from(""),
            Line::from(vec![
                Span::styled("  Total scanned:     ", Style::default().fg(crate::theme::current().muted)),
                Span::styled(r.total.to_string(), Style::default().fg(crate::theme::current().foreground)),
            ]),
            Line::from(vec![
                Span::styled("  Healthy:           ", Style::default().fg(crate::theme::current().muted)),
                Span::styled(r.healthy.to_string(), Style::default().fg(crate::theme::current().success)),
            ]),
            Line::from(vec![
                Span::styled("  Files with issues: ", Style::default().fg(crate::theme::current().muted)),
                Span::styled(sick.to_string(), Style::default().fg(crate::theme::current().error)),
            ]),
            Line::from(""),
            Line::from(vec![
                Span::styled("  Missing Title:     ", Style::default().fg(crate::theme::current().muted)),
                Span::styled(r.missing_title.to_string(), Style::default().fg(crate::theme::current().warning)),
            ]),
            Line::from(vec![
                Span::styled("  Missing Artist:    ", Style::default().fg(crate::theme::current().muted)),
                Span::styled(r.missing_artist.to_string(), Style::default().fg(crate::theme::current().warning)),
            ]),
            Line::from(vec![
                Span::styled("  Missing Album:     ", Style::default().fg(crate::theme::current().muted)),
                Span::styled(r.missing_album.to_string(), Style::default().fg(crate::theme::current().warning)),
            ]),
            Line::from(vec![
                Span::styled("  Missing Year:      ", Style::default().fg(crate::theme::current().muted)),
                Span::styled(r.missing_year.to_string(), Style::default().fg(crate::theme::current().warning)),
            ]),
            Line::from(vec![
                Span::styled("  Missing Track#:    ", Style::default().fg(crate::theme::current().muted)),
                Span::styled(r.missing_track.to_string(), Style::default().fg(crate::theme::current().warning)),
            ]),
            Line::from(""),
            Line::from(vec![
                Span::styled("  Have matches:      ", Style::default().fg(crate::theme::current().muted)),
                Span::styled(r.has_matches.to_string(), Style::default().fg(crate::theme::current().accent)),
            ]),
            Line::from(vec![
                Span::styled("  No match found:    ", Style::default().fg(crate::theme::current().muted)),
                Span::styled(r.no_match.to_string(), Style::default().fg(crate::theme::current().error)),
            ]),
            Line::from(""),
            Line::from(Span::styled("  [Enter/f] Browse files  [s] Re-scan  [Esc] Menu", Style::default().fg(crate::theme::current().muted))),
        ];
        f.render_widget(Paragraph::new(lines).block(block), area);
    } else {
        f.render_widget(Paragraph::new(vec![Line::from("  No report available.")]).block(block), area);
    }
}

fn render_healer_filelist(f: &mut Frame, app: &mut App, area: Rect) {
    let search_hint = if !app.healer.search_query.is_empty() {
        format!(" Files With Issues — filter: {} ", app.healer.search_query)
    } else {
        " Files With Issues ".to_string()
    };
    let block = Block::default()
        .title(search_hint)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(crate::theme::current().accent));

    let indices = app.healer.filtered_indices();
    let items: Vec<ListItem> = indices.iter().enumerate().map(|(display_i, &file_i)| {
        let hf = &app.healer.files[file_i];
        let status_char = match hf.status {
            HealStatus::Pending => "?",
            HealStatus::Skipped => "-",
            HealStatus::NoMatch => "!",
        };
        let fname = hf.path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let issues_str: Vec<&str> = hf.issues.iter().map(|i| i.label()).collect();
        let match_hint = if !hf.matches.is_empty() {
            format!(" [{}%]", hf.matches[0].confidence)
        } else {
            String::new()
        };
        let label = format!(" [{}] {}{} | {}", status_char, fname, match_hint, issues_str.join(", "));
        let style = if display_i == app.healer.list_idx {
            Style::default().fg(crate::theme::current().background).bg(crate::theme::current().accent)
        } else {
            match hf.status {
                HealStatus::Skipped => Style::default().fg(crate::theme::current().muted),
                HealStatus::NoMatch => Style::default().fg(crate::theme::current().error),
                HealStatus::Pending => Style::default().fg(crate::theme::current().foreground),
            }
        };
        ListItem::new(Line::from(Span::styled(label, style)))
    }).collect();

    let inner = block.inner(area);
    let list = List::new(items).block(block);
    f.render_stateful_widget(list, area, &mut app.healer.list_state);

    // Search bar overlay at the bottom of the list area
    if app.healer.search_active || !app.healer.search_query.is_empty() {
        let bar_y = inner.y + inner.height.saturating_sub(1);
        let bar = Rect::new(inner.x, bar_y, inner.width, 1);
        let search_para = Paragraph::new(Line::from(vec![
            Span::styled("Search /: ", Style::default().fg(crate::theme::current().accent).add_modifier(Modifier::BOLD)),
            Span::styled(&app.healer.search_query, Style::default().fg(crate::theme::current().foreground)),
        ]));
        f.render_widget(Clear, bar);
        f.render_widget(search_para, bar);

        if app.healer.search_active {
            use unicode_width::UnicodeWidthStr;
            let cursor_x = (bar.x + 10 + app.healer.search_query.width() as u16)
                .min(bar.x + bar.width.saturating_sub(1));
            f.set_cursor(cursor_x, bar_y);
        }
    }
}

fn render_healer_preview(f: &mut Frame, app: &App, area: Rect) {
    let block = Block::default()
        .title(" Preview Match ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(crate::theme::current().accent));

    let hf = match app.healer.current_file() {
        Some(f) => f,
        None => {
            f.render_widget(Paragraph::new("  No file selected.").block(block), area);
            return;
        }
    };

    let match_count = hf.matches.len();
    let current_match = hf.matches.get(app.healer.match_idx);

    let mut lines = vec![
        Line::from(vec![
            Span::styled("  File: ", Style::default().fg(crate::theme::current().muted)),
            Span::styled(
                hf.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                Style::default().fg(crate::theme::current().foreground),
            ),
        ]),
        Line::from(vec![
            Span::styled("  Issues: ", Style::default().fg(crate::theme::current().muted)),
            Span::styled(
                hf.issues.iter().map(|i| i.label()).collect::<Vec<_>>().join(", "),
                Style::default().fg(crate::theme::current().warning),
            ),
        ]),
        Line::from(""),
    ];

    if let Some(m) = current_match {
        lines.push(Line::from(vec![
            Span::styled(
                format!("  Match {}/{} | ", app.healer.match_idx + 1, match_count),
                Style::default().fg(crate::theme::current().muted),
            ),
            Span::styled(m.source.label(), Style::default().fg(crate::theme::current().accent)),
            Span::styled(format!(" ({}%)", m.confidence), Style::default().fg(crate::theme::current().success)),
        ]));
        lines.push(Line::from(vec![
            Span::styled("  Note: ", Style::default().fg(crate::theme::current().muted)),
            Span::styled(m.note.clone(), Style::default().fg(crate::theme::current().muted)),
        ]));
        lines.push(Line::from(""));

        let orig_track = hf.original.track.map(|n| n.to_string());
        let new_track  = m.tags.track.map(|n| n.to_string());
        let orig_year  = hf.original.year.map(|n| n.to_string());
        let new_year   = m.tags.year.map(|n| n.to_string());

        lines.push(make_healer_diff_line("Title",        hf.original.title.as_ref(),        m.tags.title.as_ref()));
        lines.push(make_healer_diff_line("Artist",       hf.original.artist.as_ref(),       m.tags.artist.as_ref()));
        lines.push(make_healer_diff_line("Album",        hf.original.album.as_ref(),        m.tags.album.as_ref()));
        lines.push(make_healer_diff_line("Album Artist", hf.original.album_artist.as_ref(), m.tags.album_artist.as_ref()));
        lines.push(make_healer_diff_line("Track",        orig_track.as_ref(),               new_track.as_ref()));
        lines.push(make_healer_diff_line("Year",         orig_year.as_ref(),                new_year.as_ref()));
        lines.push(make_healer_diff_line("Genre",        hf.original.genre.as_ref(),        m.tags.genre.as_ref()));

        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "  [Enter/a] Apply  [e] Edit  [h/m] Prev/Next Match  [L] Lookup Online  [s] Skip  [Esc] Back",
            Style::default().fg(crate::theme::current().muted),
        )));
    } else if match_count == 0 {
        lines.push(Line::from(Span::styled(
            "  No matches found. Press [L] to search online.",
            Style::default().fg(crate::theme::current().warning),
        )));
        lines.push(Line::from(Span::styled(
            "  [e] Manually edit tags  [s] Skip  [Esc] Back",
            Style::default().fg(crate::theme::current().muted),
        )));
    }

    let lookup_status = match app.healer.lookup_state {
        HealLookupState::Idle      => "",
        HealLookupState::Searching => "  Searching online...",
        HealLookupState::Done      => "  Online search complete.",
        HealLookupState::Failed    => "  Search failed.",
    };
    if !lookup_status.is_empty() {
        lines.push(Line::from(Span::styled(lookup_status, Style::default().fg(crate::theme::current().warning))));
    }

    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn make_healer_diff_line(label: &str, orig: Option<&String>, new: Option<&String>) -> Line<'static> {
    let orig_s   = orig.map(|s| s.as_str()).unwrap_or("—").to_string();
    let new_s    = new.map(|s| s.as_str()).unwrap_or("—").to_string();
    let changed  = orig != new;
    Line::from(vec![
        Span::styled(format!("  {:<14} ", label), Style::default().fg(crate::theme::current().muted)),
        Span::styled(orig_s, Style::default().fg(crate::theme::current().foreground)),
        Span::styled(" -> ".to_string(), Style::default().fg(crate::theme::current().muted)),
        Span::styled(new_s, Style::default().fg(if changed { crate::theme::current().success } else { crate::theme::current().foreground })),
    ])
}

fn render_healer_editor(f: &mut Frame, app: &App, area: Rect) {
    let block = Block::default()
        .title(" Tag Editor ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(crate::theme::current().accent));

    let inner = block.inner(area);
    f.render_widget(block, area);

    let mut lines = vec![
        Line::from(Span::styled(
            "  Edit tags manually. [Enter] to type, [Tab/j/k] navigate, [w] save.",
            Style::default().fg(crate::theme::current().muted),
        )),
        Line::from(""),
    ];

    for (i, name) in EDIT_FIELD_NAMES.iter().enumerate() {
        let is_active = i == app.healer.edit_field_idx;
        let is_typing = is_active && app.healer.edit_typing;
        let prefix = if is_active { "> " } else { "  " };
        let value  = &app.healer.edit_fields[i];

        let field_style = if is_active {
            Style::default().fg(crate::theme::current().background).bg(crate::theme::current().accent)
        } else {
            Style::default().fg(crate::theme::current().foreground)
        };
        let label_style = if is_active {
            Style::default().fg(crate::theme::current().accent).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(crate::theme::current().muted)
        };

        lines.push(Line::from(vec![
            Span::styled(format!("{}{:<14} ", prefix, name), label_style),
            Span::styled(
                if is_typing { format!("{}_", value) } else { value.clone() },
                field_style,
            ),
        ]));
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "  [Tab/j/k] Navigate  [Enter] Edit  [w] Save & Apply  [Esc] Cancel",
        Style::default().fg(crate::theme::current().muted),
    )));

    f.render_widget(Paragraph::new(lines), inner);
}

// Approximate RGB for the named colors used by the fallback theme, so gradients can
// blend them the same way they blend a SpectrumOS palette's hex colors.
fn color_rgb(c: Color) -> Option<(f32, f32, f32)> {
    let (r, g, b) = match c {
        Color::Rgb(r, g, b) => (r, g, b),
        Color::Black => (0, 0, 0),
        Color::Red => (205, 49, 49),
        Color::Green => (13, 188, 121),
        Color::Yellow => (229, 229, 16),
        Color::Blue => (36, 114, 200),
        Color::Magenta => (188, 63, 188),
        Color::Cyan => (17, 168, 205),
        Color::Gray => (204, 204, 204),
        Color::DarkGray => (102, 102, 102),
        Color::White => (229, 229, 229),
        _ => return None,
    };
    Some((r as f32, g as f32, b as f32))
}

/// Linear blend from `a` toward `b` by `t` (0 = a, 1 = b). Colors without a known RGB
/// value can't be blended, so the nearer endpoint is returned instead.
fn mix_color(a: Color, b: Color, t: f32) -> Color {
    let t = t.clamp(0.0, 1.0);
    match (color_rgb(a), color_rgb(b)) {
        (Some((ar, ag, ab)), Some((br, bg, bb))) => Color::Rgb(
            (ar + (br - ar) * t).round() as u8,
            (ag + (bg - ag) * t).round() as u8,
            (ab + (bb - ab) * t).round() as u8,
        ),
        _ => if t < 0.5 { a } else { b },
    }
}

/// Samples a smooth gradient through `stops` at `pos` in [0, 1].
fn palette_ramp(stops: &[Color], pos: f32) -> Color {
    if stops.len() == 1 {
        return stops[0];
    }
    let scaled = pos.clamp(0.0, 1.0) * (stops.len() - 1) as f32;
    let i = (scaled.floor() as usize).min(stops.len() - 2);
    mix_color(stops[i], stops[i + 1], scaled - i as f32)
}

#[cfg(test)]
mod synced_lyrics_tests {
    #[test]
    fn parses_colon_centiseconds_and_strips_word_marks() {
        assert_eq!(super::parse_lrc_timestamp("01:02:50"), Some(62_500));
        assert_eq!(super::parse_lrc_timestamp("01:02"), Some(62_000));
        let parsed = super::parse_synced_lyrics("[00:01:00]<00:01.00>Hello <00:01.50>world").unwrap();
        assert_eq!(parsed[0].timestamp_ms, 1_000);
        assert_eq!(parsed[0].text, "Hello world");
    }

    use super::*;

    #[test]
    fn auto_scroll_counts_wrapped_rows_and_follows_seeks() {
        let lines = vec![Line::from("first"), Line::from("one two three four five six"),
            Line::from("current"), Line::from("next")];
        let area = Rect::new(0, 0, 10, 5);
        assert_eq!(synced_lyrics_scroll(&lines, None, area), 0);
        assert_eq!(synced_lyrics_scroll(&lines, Some(0), area), 0);
        // The long second lyric occupies three rows at this width.
        assert_eq!(synced_lyrics_scroll(&lines, Some(2), area), 2);
        assert_eq!(synced_lyrics_scroll(&lines, Some(3), area), 3);
        assert_eq!(synced_lyrics_scroll(&lines, Some(0), area), 0);
    }

    #[test]
    fn parses_and_sorts_lrc_lines() {
        let lyrics = "[00:10.50]Second\n[00:02.25]First";
        let parsed = parse_synced_lyrics(lyrics).unwrap();
        assert_eq!(parsed[0].timestamp_ms, 2_250);
        assert_eq!(parsed[0].text, "First");
        assert_eq!(parsed[1].timestamp_ms, 10_500);
    }

    #[test]
    fn applies_lrc_offset_and_multiple_timestamps() {
        let lyrics = "[offset:-250]\n[00:01.00][00:03.00]Again";
        let parsed = parse_synced_lyrics(lyrics).unwrap();
        assert_eq!(parsed[0].timestamp_ms, 750);
        assert_eq!(parsed[1].timestamp_ms, 2_750);
    }
}


#[cfg(test)]
mod balanced_spectrum_tests {
    use super::balanced_spectrum_curve;

    #[test]
    fn bass_is_balanced_at_both_edges_and_treble_meets_in_the_center() {
        for width in [3, 4, 9, 10, 79, 80] {
            let curve = balanced_spectrum_curve(&[1.0, 0.7, 0.3, 0.05], width);
            assert_eq!(curve.len(), width);
            assert_eq!(curve[0], 1.0);
            assert_eq!(curve[width - 1], 1.0);
            assert!((curve[width / 2] - 0.05).abs() < 0.00001);
            for x in 0..width {
                assert_eq!(curve[x], curve[width - 1 - x]);
                assert!((0.0..=1.0).contains(&curve[x]));
            }
        }
    }

    #[test]
    fn handles_empty_and_narrow_visualizers() {
        assert!(balanced_spectrum_curve(&[], 10).is_empty());
        assert!(balanced_spectrum_curve(&[1.0], 0).is_empty());
        assert_eq!(balanced_spectrum_curve(&[0.5], 4), vec![0.5; 4]);
        assert_eq!(balanced_spectrum_curve(&[0.8, 0.1], 1), vec![0.8]);
        assert_eq!(balanced_spectrum_curve(&[0.8, 0.1], 2), vec![0.8; 2]);
    }
}

#[cfg(test)]
mod viewport_tests {
    use super::*;
    #[test]
    fn library_track_time_stays_visible_with_wide_text_and_large_track_numbers() {
        let columns = ["岩崎琢", "“Libera me” from hell", "22 - ''Libera me'' from hell.mp3"];
        for width in [8, 14, 37, 90, 196] {
            for duration in ["04:42", "123:04:42"] {
                if width < duration.len() {
                    continue;
                }
                let row = library_track_row("♪ ", "12345", columns, duration, width);
                assert_eq!(row.width(), width);
                assert!(row.ends_with(duration), "{row}");
            }
        }
        let row = library_track_row("♪ ", "22", columns, "04:42", 196);
        for text in columns {
            assert!(row.contains(text), "{row}");
        }
    }

    #[test]
    fn playlist_labels_keep_the_count_visible_in_narrow_panes() {
        let label = playlist_label("長いプレイリスト", Some(123), 12);
        assert!(label.width() <= 12);
        assert!(label.ends_with("… (123)"));
    }

    #[test]
    fn folder_sizes_use_compact_units() {
        for (bytes, expected) in [
            (0, "0B"),
            (900, "900B"),
            (1024, "1KB"),
            (1536, "1.5KB"),
            (12 * 1024 * 1024, "12MB"),
            (2 * 1024 * 1024 * 1024, "2GB"),
        ] {
            assert_eq!(compact_folder_size(bytes), expected);
        }
    }

    #[test]
    fn virtual_rows_preserve_full_list_output_and_absolute_selection() {
        use ratatui::{backend::TestBackend, Terminal, widgets::ListState};
        for height in [2, 3, 6, 12] {
            for selected in [0, 1, 50, 98, 99] {
                let window = centered_list_window(100, selected, height as usize - 2);
                let list = |range: std::ops::Range<usize>| List::new(range.map(|i| format!("Row {i:03}")).collect::<Vec<_>>())
                    .block(Block::default().borders(Borders::ALL)).highlight_symbol("› ")
                    .highlight_style(Style::default().fg(Color::Cyan));
                let mut full = Terminal::new(TestBackend::new(20, height)).unwrap();
                let mut full_state = ListState::default().with_selected(Some(selected));
                *full_state.offset_mut() = window.start;
                full.draw(|f| f.render_stateful_widget(list(0..100), f.size(), &mut full_state)).unwrap();
                let mut sliced = Terminal::new(TestBackend::new(20, height)).unwrap();
                let mut sliced_state = ListState::default().with_selected(Some(selected));
                sliced.draw(|f| render_list_window(f, list(window.clone()), f.size(), &mut sliced_state, &window)).unwrap();
                assert_eq!(full.backend().buffer(), sliced.backend().buffer(), "height={height}, selected={selected}");
                assert_eq!(sliced_state.selected(), Some(selected));
                assert_eq!(sliced_state.offset(), window.start);
            }
        }
        assert_eq!(centered_list_window(0, 0, 10), 0..0);
        assert_eq!(centered_list_window(100, 200, 10), 90..100);
    }
}

#[cfg(test)]
mod duration_label_tests {
    use super::*;

    #[test]
    fn durations_stay_at_right_edge_for_long_and_unicode_titles() {
        for title in ["Short", "A very long track title that must be clipped", "歌曲歌曲歌曲", "Cafe\u{301}"] {
            let label = right_aligned_duration(title, "03:45", 16);
            assert_eq!(label.width(), 16);
            assert!(label.ends_with(" 03:45"));
        }
        assert_eq!(right_aligned_duration("Song", "03:45", 0), "");
        assert_eq!(right_aligned_duration("Song", "03:45", 5), "03:45");
        assert_eq!(format_time(3723), "1:02:03");
    }
}


#[cfg(test)]
#[test]
fn help_only_shows_current_screen_shortcuts() {
    for (_, _, screen) in AppScreen::TABS {
        let text: String = help_lines(screen).into_iter()
            .flat_map(|line| line.spans.into_iter().map(|span| span.content.into_owned()))
            .collect();
        assert_eq!(text.contains("Open equalizer"), screen == AppScreen::Queue);
        assert_eq!(text.contains("Sync highlighted folder"), screen == AppScreen::Browser);
        assert_eq!(text.contains("Sync the whole music library"), screen == AppScreen::Library);
        assert_eq!(text.contains("Tune in"), screen == AppScreen::Radio);
        assert_eq!(text.contains("Search podcasts"), screen == AppScreen::Podcasts);
        assert_eq!(text.contains("Start scan"), screen == AppScreen::Healer);
    }
}
