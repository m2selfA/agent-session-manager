use std::io;

use color_eyre::eyre::Result;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, Paragraph, Wrap};

use crate::app::{App, Mode, session_key};
use crate::data::{self, DataCommand};
use crate::events::{EventHandler, TerminalEvent};
use crate::keymap::{
    TextInput, is_cancel_key, is_control_char, is_details_page_down_key, is_details_page_up_key,
    is_next_details_message_key, is_next_field_key, is_next_list_key, is_next_search_result_key,
    is_plain_char, is_prev_details_message_key, is_prev_field_key, is_prev_list_key,
    is_prev_search_result_key,
};
use crate::models::{ProviderId, SessionMessage};

pub async fn run() -> Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    let config = crate::config::load_config()?;
    let (data_sender, mut data_receiver) = data::spawn_worker();
    let mut events = EventHandler::new();
    let mut app = App::bootstrap(config);
    app.attach_data_sender(data_sender.clone());
    app.start_async_refresh();

    let result = run_loop(&mut terminal, &mut app, &mut events, &mut data_receiver).await;
    let _ = data_sender.try_send(DataCommand::Shutdown);

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    result
}

async fn run_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    events: &mut EventHandler,
    data_receiver: &mut tokio::sync::mpsc::UnboundedReceiver<crate::data::DataEvent>,
) -> Result<()> {
    terminal.draw(|frame| draw(frame, app))?;
    while !app.should_quit {
        tokio::select! {
            Some(event) = events.next() => {
                match event {
                    TerminalEvent::Crossterm(Event::Key(key)) if should_dispatch_key(&key) => {
                        handle_key(app, key)?;
                        terminal.draw(|frame| draw(frame, app))?;
                    }
                    TerminalEvent::Crossterm(Event::Resize(_, _)) => {
                        terminal.draw(|frame| draw(frame, app))?;
                    }
                    TerminalEvent::Crossterm(_) => {}
                }
            }
            Some(data_event) = data_receiver.recv() => {
                app.apply_data_event(data_event);
                while let Ok(data_event) = data_receiver.try_recv() {
                    app.apply_data_event(data_event);
                }
                terminal.draw(|frame| draw(frame, app))?;
            }
            else => break,
        }
    }
    Ok(())
}

fn should_dispatch_key(key: &KeyEvent) -> bool {
    !matches!(key.kind, KeyEventKind::Release)
}

fn handle_key(app: &mut App, key: KeyEvent) -> Result<()> {
    match app.mode {
        Mode::Search => handle_search_key(app, key),
        Mode::ConfirmDelete => handle_confirm_key(app, key),
        Mode::Resume => handle_resume_key(app, key),
        Mode::Targets => handle_targets_key(app, key),
        Mode::TargetEdit => handle_target_edit_key(app, key),
        Mode::Sessions => handle_session_key(app, key),
    }
}

fn handle_session_key(app: &mut App, key: KeyEvent) -> Result<()> {
    if is_plain_char(&key, 'q') || is_control_char(&key, 'c') {
        app.should_quit = true;
    } else if is_next_list_key(&key) {
        app.move_selection_async(1);
    } else if is_prev_list_key(&key) {
        app.move_selection_async(-1);
    } else if is_details_page_down_key(&key) {
        app.page_details_down();
    } else if is_details_page_up_key(&key) {
        app.page_details_up();
    } else if is_next_details_message_key(&key) {
        app.jump_details_message(1);
    } else if is_prev_details_message_key(&key) {
        app.jump_details_message(-1);
    } else if key.code == KeyCode::Home {
        app.details_to_top();
    } else if key.code == KeyCode::End {
        app.details_to_bottom();
    } else if is_plain_char(&key, '/') {
        app.previous_mode = app.mode;
        app.mode = Mode::Search;
    } else if is_plain_char(&key, 'r') {
        app.refresh_async();
    } else if is_plain_char(&key, 'p') {
        app.cycle_provider_async();
    } else if is_plain_char(&key, 'T') {
        app.cycle_target_async();
    } else if is_plain_char(&key, ' ') {
        app.toggle_selected_for_delete();
    } else if is_plain_char(&key, 'd') {
        app.begin_delete();
    } else if is_plain_char(&key, 'c') {
        app.begin_small_session_cleanup_async();
    } else if is_plain_char(&key, 's') {
        app.toggle_details_compact();
    } else if is_plain_char(&key, 'w') {
        if app.details_compact {
            app.toggle_details_compact_wrap();
        } else {
            app.status = "Compact wrap is only available in compact details".to_string();
        }
    } else if is_plain_char(&key, 'R') {
        app.open_resume();
    } else if is_plain_char(&key, 'E') {
        app.export_selected_markdown_async();
    } else if is_plain_char(&key, 't') {
        app.open_targets();
    } else if key.code == KeyCode::Enter {
        app.request_selected_messages_async();
    }
    Ok(())
}

fn handle_search_key(app: &mut App, key: KeyEvent) -> Result<()> {
    if is_cancel_key(&key) {
        app.search.clear();
        app.mode = Mode::Sessions;
        app.selected = 0;
        app.request_selected_messages_async();
    } else if key.code == KeyCode::Enter {
        app.mode = Mode::Sessions;
        app.request_selected_messages_async();
    } else if app.search.edit(key) {
        app.selected = 0;
        app.request_selected_messages_async();
    } else if is_next_search_result_key(&key) {
        app.move_selection_async(1);
    } else if is_prev_search_result_key(&key) {
        app.move_selection_async(-1);
    }
    Ok(())
}

fn handle_confirm_key(app: &mut App, key: KeyEvent) -> Result<()> {
    if is_plain_char(&key, 'y') || is_plain_char(&key, 'Y') {
        app.confirm_delete_async();
    } else if is_cancel_key(&key) || is_plain_char(&key, 'n') || is_plain_char(&key, 'N') {
        app.cancel_delete();
    }
    Ok(())
}

fn handle_resume_key(app: &mut App, key: KeyEvent) -> Result<()> {
    if is_cancel_key(&key) || is_plain_char(&key, 'q') {
        app.close_resume();
    } else if is_plain_char(&key, 'c') {
        app.status =
            "Clipboard copy is not available; copy the command from the dialog.".to_string();
    }
    Ok(())
}

fn handle_targets_key(app: &mut App, key: KeyEvent) -> Result<()> {
    if is_cancel_key(&key) || is_plain_char(&key, 'q') {
        app.mode = Mode::Sessions;
    } else if is_next_list_key(&key) && !app.config.remotes.is_empty() {
        app.target_selected = (app.target_selected + 1).min(app.config.remotes.len() - 1);
    } else if is_prev_list_key(&key) {
        app.target_selected = app.target_selected.saturating_sub(1);
    } else if is_plain_char(&key, 'n') {
        app.new_target();
    } else if is_plain_char(&key, 'e') || key.code == KeyCode::Enter {
        app.edit_target();
    } else if is_plain_char(&key, 'd') {
        app.delete_target_async();
    }
    Ok(())
}

fn handle_target_edit_key(app: &mut App, key: KeyEvent) -> Result<()> {
    if is_cancel_key(&key) {
        app.mode = Mode::Targets;
    } else if key.code == KeyCode::Enter {
        app.save_target_form_async();
    } else if is_next_field_key(&key) {
        app.target_form.field = (app.target_form.field + 1) % app.target_form.field_count();
    } else if is_prev_field_key(&key) {
        app.target_form.field = if app.target_form.field == 0 {
            app.target_form.field_count().saturating_sub(1)
        } else {
            app.target_form.field.saturating_sub(1)
        };
    } else {
        active_target_field(app).edit(key);
    }
    Ok(())
}

fn active_target_field(app: &mut App) -> &mut TextInput {
    match app.target_form.field {
        0 => &mut app.target_form.name,
        1 => &mut app.target_form.ssh_target,
        field => &mut app.target_form.path_overrides[field.saturating_sub(2)].1,
    }
}

fn draw(frame: &mut ratatui::Frame<'_>, app: &mut App) {
    let size = frame.area();
    let footer_height = footer_height(app.mode, size.height);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(5),
            Constraint::Length(footer_height),
        ])
        .split(size);

    draw_header(frame, app, chunks[0]);
    draw_body(frame, app, chunks[1]);
    draw_footer(frame, app, chunks[2]);

    match app.mode {
        Mode::ConfirmDelete => draw_confirm(frame, app, centered_rect(70, 18, size)),
        Mode::Resume => draw_resume(frame, app, centered_rect(70, 10, size)),
        Mode::Targets => draw_targets(frame, app, centered_rect(70, 18, size)),
        Mode::TargetEdit => draw_target_edit(frame, app, centered_rect(76, 16, size)),
        Mode::Search | Mode::Sessions => {}
    }
}

fn draw_header(frame: &mut ratatui::Frame<'_>, app: &App, area: Rect) {
    let target = app
        .target_filter
        .as_deref()
        .and_then(|id| app.targets.iter().find(|target| target.id == id))
        .map(|target| target.name.as_str())
        .unwrap_or("All");
    let provider = app.provider_filter.map(ProviderId::label).unwrap_or("All");
    let title = Line::from(vec![
        Span::styled(
            "Agent Session Manager",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::raw(format!(
            "Target: {target}  Provider: {provider}  Search: {}",
            search_display(app)
        )),
    ]);
    frame.render_widget(
        Paragraph::new(title).block(Block::default().borders(Borders::ALL)),
        area,
    );
}

fn draw_body(frame: &mut ratatui::Frame<'_>, app: &mut App, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
        .split(area);
    draw_sessions(frame, app, chunks[0]);
    draw_messages(frame, app, chunks[1]);
}

fn draw_sessions(frame: &mut ratatui::Frame<'_>, app: &mut App, area: Rect) {
    let visible_items = session_visible_items(area);
    app.ensure_selected_session_visible(visible_items);
    let filtered = app.filtered_sessions();
    let items: Vec<ListItem<'_>> = filtered
        .iter()
        .enumerate()
        .skip(app.session_scroll)
        .take(visible_items)
        .map(|(index, session)| {
            let selected = index == app.selected;
            let checked = app.selected_for_delete.contains(&session_key(session));
            let marker = if checked { "[x]" } else { "[ ]" };
            let title = session
                .title
                .as_deref()
                .unwrap_or(session.session_id.as_str());
            let line = Line::from(vec![
                Span::styled(
                    marker,
                    Style::default().fg(if checked { Color::Red } else { Color::DarkGray }),
                ),
                Span::raw(" "),
                Span::styled(
                    session.provider_id.label(),
                    Style::default().fg(provider_color(session.provider_id)),
                ),
                Span::raw(" "),
                Span::styled(title.to_string(), Style::default().fg(Color::White)),
            ]);
            let summary = format!(
                "  {}  {}",
                session.target_name,
                session.project_dir.as_deref().unwrap_or_default()
            );
            let style = if selected {
                Style::default().bg(Color::DarkGray)
            } else {
                Style::default()
            };
            ListItem::new(vec![line, Line::raw(summary)]).style(style)
        })
        .collect();
    let selected = if filtered.is_empty() {
        0
    } else {
        app.selected.saturating_add(1)
    };
    let title = format!(
        "Sessions ({selected}/{}, total {})",
        filtered.len(),
        app.sessions.len()
    );
    frame.render_widget(
        List::new(items).block(Block::default().title(title).borders(Borders::ALL)),
        area,
    );
}

fn draw_messages(frame: &mut ratatui::Frame<'_>, app: &mut App, area: Rect) {
    let viewport_rows = area.height.saturating_sub(2) as usize;
    let content_width = area.width.saturating_sub(2) as usize;
    let details = build_detail_render(app, content_width);
    app.set_details_viewport(
        viewport_rows,
        details.lines.len(),
        details.message_offsets.clone(),
    );
    let start = app.details_scroll.min(details.lines.len());
    let end = start
        .saturating_add(app.details_view_rows)
        .min(details.lines.len());
    let visible = details.lines[start..end].to_vec();
    let mode = if app.details_compact {
        "compact"
    } else {
        "full"
    };
    let title = if details.lines.is_empty() {
        format!("Details {mode} (0/0)")
    } else {
        format!(
            "Details {mode} ({}-{}/{})",
            start + 1,
            end,
            details.lines.len()
        )
    };
    frame.render_widget(
        Paragraph::new(visible).block(Block::default().title(title).borders(Borders::ALL)),
        area,
    );
}

#[derive(Debug)]
struct DetailRender {
    lines: Vec<Line<'static>>,
    message_offsets: Vec<usize>,
}

fn session_visible_items(area: Rect) -> usize {
    ((area.height.saturating_sub(2) as usize) / 2).max(1)
}

fn build_detail_render(app: &App, width: usize) -> DetailRender {
    if app.details_compact {
        build_compact_detail_render(app, width)
    } else {
        build_full_detail_render(app, width)
    }
}

fn build_compact_detail_render(app: &App, width: usize) -> DetailRender {
    let mut lines = Vec::new();
    let mut message_offsets = Vec::new();
    if let Some(session) = app.selected_session() {
        let raw_title = session
            .title
            .as_deref()
            .unwrap_or(session.session_id.as_str());
        let title = match inline_display_text(raw_title) {
            title if title.is_empty() => session.session_id.clone(),
            title => title,
        };
        lines.push(Line::from(vec![
            Span::styled(
                session.provider_id.label().to_string(),
                Style::default().fg(provider_color(session.provider_id)),
            ),
            Span::raw(" "),
            Span::styled(title, Style::default().fg(Color::Yellow)),
        ]));
        if let Some(project_dir) = &session.project_dir {
            lines.push(Line::raw(format!("Project: {project_dir}")));
        }
        lines.push(Line::raw(""));
    }

    for (index, message) in app.messages.iter().enumerate() {
        if let Some(message_lines) =
            compact_message_lines(index, message, width, app.details_compact_wrap)
        {
            message_offsets.push(lines.len());
            lines.extend(message_lines);
        }
    }

    if app.messages.is_empty() {
        lines.push(Line::raw("No messages loaded."));
    } else if message_offsets.is_empty() {
        lines.push(Line::raw("No compact messages."));
    }

    DetailRender {
        lines,
        message_offsets,
    }
}

fn build_full_detail_render(app: &App, width: usize) -> DetailRender {
    let mut lines = Vec::new();
    let mut message_offsets = Vec::new();
    if let Some(session) = app.selected_session() {
        lines.push(Line::from(vec![
            Span::styled(
                session.session_id.clone(),
                Style::default().fg(Color::Yellow),
            ),
            Span::raw(" "),
            Span::raw(session.source.display_path().to_string()),
        ]));
        if let Some(summary) = &session.summary {
            let summary = display_text(summary);
            if !summary.is_empty() {
                push_wrapped_raw(&mut lines, "", &summary, width);
            }
        }
        lines.push(Line::raw(""));
    }

    for message in &app.messages {
        let visible_content = display_text(&message.content);
        if visible_content.is_empty() {
            continue;
        }
        message_offsets.push(lines.len());
        lines.push(Line::from(vec![Span::styled(
            format!("{}:", message.role),
            Style::default()
                .fg(role_color(&message.role))
                .add_modifier(Modifier::BOLD),
        )]));
        if let Some(ts) = message.ts {
            lines.push(Line::styled(
                format!("  {ts}"),
                Style::default().fg(Color::DarkGray),
            ));
        }
        push_wrapped_raw(&mut lines, "  ", &visible_content, width);
        lines.push(Line::raw(""));
    }

    if app.messages.is_empty() {
        lines.push(Line::raw("No messages loaded."));
    } else if message_offsets.is_empty() {
        lines.push(Line::raw("No displayable messages."));
    }

    DetailRender {
        lines,
        message_offsets,
    }
}

fn compact_message_lines(
    index: usize,
    message: &SessionMessage,
    width: usize,
    wrap: bool,
) -> Option<Vec<Line<'static>>> {
    if message.role.to_ascii_lowercase().contains("tool") {
        return None;
    }
    let text = compact_message_text(message)?;
    let char_count = text.chars().count();
    let prefix_text = format!(
        "{:>3} {:<9} {:>5} chars ",
        index + 1,
        message.role,
        char_count
    );
    let reserved = prefix_text.chars().count();
    let snippet_width = width.saturating_sub(reserved).max(24);
    if !wrap {
        let snippet = truncate_chars(&text, snippet_width);
        return Some(vec![compact_message_line_with_prefix(
            index,
            &message.role,
            char_count,
            snippet,
        )]);
    }

    let wrapped = wrap_line(&text, "", snippet_width);
    let mut lines = Vec::new();
    for (line_index, wrapped_line) in wrapped.into_iter().enumerate() {
        if line_index == 0 {
            lines.push(compact_message_line_with_prefix(
                index,
                &message.role,
                char_count,
                wrapped_line,
            ));
        } else {
            lines.push(Line::raw(format!(
                "{}{}",
                " ".repeat(reserved),
                wrapped_line
            )));
        }
    }
    Some(lines)
}

fn compact_message_line_with_prefix(
    index: usize,
    role: &str,
    char_count: usize,
    snippet: String,
) -> Line<'static> {
    Line::from(vec![
        Span::styled(
            format!("{:>3} ", index + 1),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(
            format!("{:<9}", role),
            Style::default()
                .fg(role_color(role))
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" {:>5} chars ", char_count),
            Style::default().fg(Color::Gray),
        ),
        Span::raw(snippet),
    ])
}

fn compact_message_text(message: &SessionMessage) -> Option<String> {
    let visible_content = display_text(&message.content);
    let parts = visible_content
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .filter(|line| !is_compact_noise_line(&message.role, line.as_str()))
        .collect::<Vec<_>>();
    let joined = parts.join(" ");
    let compact = joined.split_whitespace().collect::<Vec<_>>().join(" ");
    (!compact.is_empty()).then_some(compact)
}

fn is_compact_noise_line(role: &str, line: &str) -> bool {
    if role.to_ascii_lowercase().contains("tool") {
        return true;
    }
    let lower = line.trim().to_ascii_lowercase();
    lower.starts_with("[tool:")
        || lower.starts_with("[attachment:")
        || lower.contains("tool_result")
        || lower.starts_with("<thinking")
        || lower.starts_with("<think")
        || lower.starts_with("thinking:")
        || lower.starts_with("reasoning:")
        || lower.starts_with("thought:")
}

fn display_text(text: &str) -> String {
    let command_name = extract_xml_tag(text, "command-name");
    let command_args = extract_xml_tag(text, "command-args");
    let mut cleaned = strip_agents_instruction_block(text);
    for tag in [
        "system-reminder",
        "ide_opened_file",
        "ide_selection",
        "ide_context",
        "cursor_context",
        "attached_files",
        "repo_context",
        "task-notification",
        "user-prompt-submit-hook",
        "local-command-caveat",
        "local-command-stdout",
        "environment_context",
        "user_instructions",
        "system_instructions",
        "developer_instructions",
        "assistant_instructions",
        "agent_instructions",
        "apps_instructions",
        "skills_instructions",
        "plugins_instructions",
        "collaboration_mode",
        "realtime_conversation",
        "turn_aborted",
        "permissions instructions",
        "app-context",
        "subagent_notification",
        "skill",
        "INSTRUCTIONS",
        "command-message",
        "command-name",
        "command-args",
    ] {
        cleaned = strip_xml_block(&cleaned, tag);
    }

    let mut parts = Vec::new();
    if let Some(name) = command_name.map(|value| value.trim().to_string())
        && !name.is_empty()
    {
        parts.push(name);
    }
    if let Some(args) = command_args.map(|value| value.trim().to_string())
        && !args.is_empty()
    {
        parts.push(args);
    }
    let cleaned = collapse_display_blank_lines(&cleaned);
    let cleaned = cleaned.trim();
    if !cleaned.is_empty() {
        parts.push(cleaned.to_string());
    }
    parts.join("\n")
}

fn inline_display_text(text: &str) -> String {
    display_text(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn extract_xml_tag(text: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)? + start;
    Some(text[start..end].to_string())
}

fn strip_agents_instruction_block(text: &str) -> String {
    let mut result = text.to_string();
    loop {
        let start = [
            "# AGENTS.md instructions for",
            "# agents.md instructions for",
        ]
        .iter()
        .filter_map(|prefix| result.find(prefix))
        .min();
        let Some(start) = start else {
            break;
        };
        if let Some(end) = result[start..].find("</INSTRUCTIONS>") {
            let after = start + end + "</INSTRUCTIONS>".len();
            result = format!("{}{}", &result[..start], &result[after..]);
        } else {
            result.truncate(start);
            break;
        }
    }
    result
}

fn strip_xml_block(text: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut remaining = text;
    let mut output = String::new();
    while let Some(start) = remaining.find(&open) {
        output.push_str(&remaining[..start]);
        let content_start = start + open.len();
        if let Some(end) = remaining[content_start..].find(&close) {
            let after = content_start + end + close.len();
            remaining = &remaining[after..];
        } else {
            remaining = "";
            break;
        }
    }
    output.push_str(remaining);
    output
}

fn collapse_display_blank_lines(text: &str) -> String {
    let mut out = String::new();
    let mut saw_blank = false;
    for line in text.lines() {
        let trimmed_end = line.trim_end();
        if trimmed_end.trim().is_empty() {
            if !out.is_empty() && !saw_blank {
                out.push('\n');
                saw_blank = true;
            }
            continue;
        }
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(trimmed_end);
        out.push('\n');
        saw_blank = false;
    }
    out.trim().to_string()
}

fn push_wrapped_raw(lines: &mut Vec<Line<'static>>, prefix: &str, text: &str, width: usize) {
    if text.is_empty() {
        lines.push(Line::raw(prefix.to_string()));
        return;
    }
    for raw_line in text.lines() {
        for wrapped in wrap_line(raw_line, prefix, width) {
            lines.push(Line::raw(wrapped));
        }
    }
}

fn wrap_line(line: &str, prefix: &str, width: usize) -> Vec<String> {
    let prefix_width = prefix.chars().count();
    let available = width.saturating_sub(prefix_width).max(1);
    if line.is_empty() {
        return vec![prefix.to_string()];
    }

    let mut result = Vec::new();
    let mut current = String::new();
    let mut current_width = 0usize;
    for ch in line.chars() {
        if current_width >= available {
            result.push(format!("{prefix}{current}"));
            current.clear();
            current_width = 0;
        }
        current.push(ch);
        current_width += 1;
    }
    if !current.is_empty() {
        result.push(format!("{prefix}{current}"));
    }
    result
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    let take = max_chars.saturating_sub(3);
    format!("{}...", value.chars().take(take).collect::<String>())
}

fn footer_help_lines(mode: Mode) -> &'static [&'static str] {
    match mode {
        Mode::Sessions => &[
            "Navigate: C-n/C-p or j/k move  Enter reload  Space mark  q/C-c quit",
            "Filters: / search  p provider  T target  r refresh",
            "Details: C-v/M-v page  M-n/M-p message  Home/End  s compact/full  w wrap",
            "Actions: c clean small  d delete  E export  R resume  t targets",
        ],
        Mode::Search => &[
            "Search: type to filter  Enter accept  C-g/Esc clear",
            "Edit: C-a/C-e line ends  C-b/C-f move  C-k/C-u/C-w kill  Backspace/Delete",
            "Results: C-n/C-p or Up/Down move  printable keys stay in search",
        ],
        Mode::ConfirmDelete => &["Delete: y confirm permanently  n/C-g/Esc cancel"],
        Mode::Resume => &["Resume: q/C-g/Esc close  c copy hint"],
        Mode::Targets => &[
            "Targets: C-n/C-p or j/k move  n new  e/Enter edit  d delete",
            "Close: q/C-g/Esc return to sessions",
        ],
        Mode::TargetEdit => &[
            "Target form: C-n/C-p or Tab/BackTab field  Enter save  C-g/Esc cancel",
            "Edit: type text  C-a/C-e line ends  C-b/C-f move  C-k/C-u/C-w kill  Backspace/Delete",
        ],
    }
}

fn footer_height(mode: Mode, terminal_height: u16) -> u16 {
    let wanted = footer_help_lines(mode).len() as u16 + 3;
    let max = terminal_height.saturating_sub(4).max(3);
    wanted.min(max).max(3)
}

fn footer_lines(app: &App) -> Vec<Line<'static>> {
    let mut lines = footer_help_lines(app.mode)
        .iter()
        .map(|line| Line::raw(*line))
        .collect::<Vec<_>>();
    lines.push(Line::styled(
        app.status.clone(),
        Style::default().fg(Color::Green),
    ));
    lines
}

fn draw_footer(frame: &mut ratatui::Frame<'_>, app: &App, area: Rect) {
    frame.render_widget(
        Paragraph::new(footer_lines(app)).block(Block::default().borders(Borders::ALL)),
        area,
    );
}

fn draw_confirm(frame: &mut ratatui::Frame<'_>, app: &App, area: Rect) {
    frame.render_widget(Clear, area);
    let count = app.delete_preview.len();
    let mut text = vec![
        Line::styled(
            "Permanent delete",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
        Line::raw(format!("Delete {count} selected session(s)?")),
        Line::raw("Preview:"),
    ];
    for item in app.delete_preview.iter().take(4) {
        let title = item.title.as_deref().unwrap_or(&item.session_id);
        text.push(Line::raw(format!(
            "{} {} {} ({})",
            item.target_name,
            item.provider_id.label(),
            title,
            item.surface.label()
        )));
        if let Some(reason) = &item.reason {
            text.push(Line::raw(format!("  cleanup: {reason}")));
        }
        text.push(Line::raw(format!("  {}", item.source_path)));
    }
    if count > 4 {
        text.push(Line::raw(format!("... and {} more", count - 4)));
    }
    text.extend([Line::raw("Press y to confirm or C-g/Esc to cancel.")]);
    frame.render_widget(
        Paragraph::new(text).block(Block::default().borders(Borders::ALL)),
        area,
    );
}

fn draw_resume(frame: &mut ratatui::Frame<'_>, app: &App, area: Rect) {
    frame.render_widget(Clear, area);
    let mut text = vec![Line::styled(
        "Resume command",
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )];
    if let Some(command) = &app.resume_command {
        text.push(Line::raw(""));
        for line in command.lines() {
            text.push(Line::raw(line.to_string()));
        }
    } else {
        text.push(Line::raw("No resume command available."));
    }
    text.push(Line::raw(""));
    text.push(Line::raw("Copy the command manually from this dialog."));
    frame.render_widget(
        Paragraph::new(text)
            .block(Block::default().borders(Borders::ALL))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_targets(frame: &mut ratatui::Frame<'_>, app: &App, area: Rect) {
    frame.render_widget(Clear, area);
    let items: Vec<ListItem<'_>> = app
        .config
        .remotes
        .iter()
        .enumerate()
        .map(|(index, target)| {
            let style = if index == app.target_selected {
                Style::default().bg(Color::DarkGray)
            } else {
                Style::default()
            };
            ListItem::new(vec![
                Line::styled(target.name.clone(), Style::default().fg(Color::Cyan)),
                Line::raw(format!("  {}", target.ssh_target)),
            ])
            .style(style)
        })
        .collect();
    frame.render_widget(
        List::new(items).block(
            Block::default()
                .title("Remote Targets")
                .borders(Borders::ALL),
        ),
        area,
    );
}

fn draw_target_edit(frame: &mut ratatui::Frame<'_>, app: &App, area: Rect) {
    frame.render_widget(Clear, area);
    let name_style = if app.target_form.field == 0 {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default()
    };
    let ssh_style = if app.target_form.field == 1 {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default()
    };
    let mut text = vec![
        Line::styled(
            format!(
                "Name: {}",
                target_field_display(&app.target_form.name, app.target_form.field == 0)
            ),
            name_style,
        ),
        Line::styled(
            format!(
                "SSH:  {}",
                target_field_display(&app.target_form.ssh_target, app.target_form.field == 1)
            ),
            ssh_style,
        ),
        Line::raw(""),
    ];
    text.push(Line::raw("Provider roots override defaults when set:"));
    for (index, (provider, input)) in app.target_form.path_overrides.iter().enumerate() {
        let field = index + 2;
        let style = if app.target_form.field == field {
            Style::default().fg(Color::Yellow)
        } else {
            Style::default()
        };
        text.push(Line::styled(
            format!(
                "{}: {}",
                provider.label(),
                target_field_display(input, app.target_form.field == field)
            ),
            style,
        ));
    }
    frame.render_widget(
        Paragraph::new(text)
            .block(Block::default().title("Target").borders(Borders::ALL))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn search_display(app: &App) -> String {
    if app.mode == Mode::Search {
        app.search.display_with_cursor()
    } else {
        app.search.as_str().to_string()
    }
}

fn target_field_display(input: &TextInput, active: bool) -> String {
    if active {
        input.display_with_cursor()
    } else {
        input.as_str().to_string()
    }
}

fn centered_rect(width_percent: u16, height: u16, area: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(0),
            Constraint::Length(height.min(area.height)),
            Constraint::Min(0),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - width_percent) / 2),
            Constraint::Percentage(width_percent),
            Constraint::Percentage((100 - width_percent) / 2),
        ])
        .split(popup_layout[1])[1]
}

fn provider_color(provider: ProviderId) -> Color {
    match provider {
        ProviderId::Codex => Color::Blue,
        ProviderId::Claude => Color::Magenta,
        ProviderId::Gemini => Color::Cyan,
        ProviderId::OpenCode => Color::Green,
        ProviderId::OpenClaw => Color::Yellow,
        ProviderId::Hermes => Color::LightRed,
    }
}

fn role_color(role: &str) -> Color {
    match role {
        "user" => Color::Cyan,
        "assistant" => Color::Green,
        "tool" => Color::Yellow,
        _ => Color::Gray,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashSet};

    use crossterm::event::KeyModifiers;

    use super::*;
    use crate::app::{RemoteScanState, TargetForm};
    use crate::config::{AppConfig, RemoteTargetConfig};
    use crate::models::{SessionMeta, SessionSource};
    use crate::scanner::TargetRuntime;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(value: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(value), KeyModifiers::CONTROL)
    }

    fn alt(value: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(value), KeyModifiers::ALT)
    }

    fn release(code: KeyCode) -> KeyEvent {
        KeyEvent::new_with_kind(
            code,
            KeyModifiers::NONE,
            crossterm::event::KeyEventKind::Release,
        )
    }

    fn test_app() -> App {
        App {
            config: AppConfig::default(),
            targets: vec![TargetRuntime::local()],
            sessions: vec![session("one", "alpha"), session("two", "beta")],
            messages: Vec::new(),
            outcomes: Vec::new(),
            delete_preview: Vec::new(),
            resume_command: None,
            selected: 0,
            session_scroll: 0,
            target_selected: 0,
            target_filter: None,
            provider_filter: None,
            search: TextInput::new(),
            details_scroll: 0,
            details_compact: true,
            details_compact_wrap: false,
            details_view_rows: 1,
            details_line_count: 0,
            details_message_offsets: Vec::new(),
            selected_for_delete: HashSet::new(),
            mode: Mode::Sessions,
            previous_mode: Mode::Sessions,
            status: String::new(),
            should_quit: false,
            target_form: TargetForm::new(),
            remote_scan: RemoteScanState::default(),
            message_request: 0,
            message_load_in_flight: false,
            message_reload_pending: false,
            cleanup_request: 0,
            delete_request: 0,
            export_request: 0,
            config_request: 0,
            data_sender: None,
        }
    }

    fn session(id: &str, title: &str) -> SessionMeta {
        SessionMeta {
            target_id: "local".to_string(),
            target_name: "Local".to_string(),
            provider_id: ProviderId::Codex,
            session_id: id.to_string(),
            title: Some(title.to_string()),
            summary: None,
            project_dir: None,
            created_at: None,
            last_active_at: None,
            source: SessionSource::File {
                path: format!("missing-{id}.json"),
            },
            resume_command: None,
        }
    }

    fn remote(name: &str) -> RemoteTargetConfig {
        RemoteTargetConfig {
            name: name.to_string(),
            ssh_target: name.to_string(),
            enabled_providers: ProviderId::ALL.to_vec(),
            path_overrides: BTreeMap::new(),
        }
    }

    #[test]
    fn search_mode_uses_emacs_editing_and_cancel_clears_query() -> Result<()> {
        let mut app = test_app();
        app.mode = Mode::Search;
        app.search = TextInput::from_value("beta");

        handle_search_key(&mut app, ctrl('a'))?;
        handle_search_key(&mut app, key(KeyCode::Char('a')))?;

        assert_eq!(app.search.as_str(), "abeta");
        assert_eq!(app.selected, 0);

        handle_search_key(&mut app, ctrl('g'))?;

        assert_eq!(app.mode, Mode::Sessions);
        assert_eq!(app.search.as_str(), "");
        assert_eq!(app.selected, 0);
        Ok(())
    }

    #[test]
    fn search_mode_keeps_ctrl_navigation_for_filtered_list() -> Result<()> {
        let mut app = test_app();
        app.mode = Mode::Search;

        handle_search_key(&mut app, ctrl('n'))?;
        assert_eq!(app.selected, 1);

        handle_search_key(&mut app, ctrl('p'))?;
        assert_eq!(app.selected, 0);

        handle_search_key(&mut app, key(KeyCode::Down))?;
        assert_eq!(app.selected, 1);

        handle_search_key(&mut app, key(KeyCode::Up))?;
        assert_eq!(app.selected, 0);
        Ok(())
    }

    #[test]
    fn search_mode_treats_plain_shortcut_letters_as_text() -> Result<()> {
        let mut app = test_app();
        app.mode = Mode::Search;

        for ch in ['j', 'k', 'r', 'p', 'c', 't', 'd'] {
            handle_search_key(&mut app, key(KeyCode::Char(ch)))?;
        }

        assert_eq!(app.search.as_str(), "jkrpctd");
        assert_eq!(app.selected, 0);
        Ok(())
    }

    #[test]
    fn target_edit_uses_emacs_editing_and_field_navigation() -> Result<()> {
        let mut app = test_app();
        app.mode = Mode::TargetEdit;
        app.target_form = TargetForm {
            editing_index: None,
            field: 0,
            name: TextInput::from_value("box"),
            ssh_target: TextInput::from_value("host"),
            path_overrides: ProviderId::ALL
                .into_iter()
                .map(|provider| (provider, TextInput::new()))
                .collect(),
        };

        handle_target_edit_key(&mut app, ctrl('a'))?;
        handle_target_edit_key(&mut app, key(KeyCode::Char('x')))?;
        assert_eq!(app.target_form.name.as_str(), "xbox");

        handle_target_edit_key(&mut app, ctrl('n'))?;
        assert_eq!(app.target_form.field, 1);

        handle_target_edit_key(&mut app, ctrl('u'))?;
        assert_eq!(app.target_form.ssh_target.as_str(), "");
        Ok(())
    }

    #[test]
    fn target_edit_cycles_through_provider_overrides() -> Result<()> {
        let mut app = test_app();
        app.mode = Mode::TargetEdit;
        app.target_form = TargetForm::new();

        handle_target_edit_key(&mut app, ctrl('p'))?;
        assert_eq!(app.target_form.field, app.target_form.field_count() - 1);

        handle_target_edit_key(&mut app, key(KeyCode::Char('/')))?;
        handle_target_edit_key(&mut app, key(KeyCode::Char('x')))?;

        let (_, input) = app
            .target_form
            .path_overrides
            .last()
            .expect("override field");
        assert_eq!(input.as_str(), "/x");
        Ok(())
    }

    #[test]
    fn modal_cancel_accepts_ctrl_g() -> Result<()> {
        let mut app = test_app();
        app.mode = Mode::ConfirmDelete;

        handle_confirm_key(&mut app, ctrl('g'))?;

        assert_eq!(app.mode, Mode::Sessions);
        assert!(app.delete_preview.is_empty());
        Ok(())
    }

    #[test]
    fn cleanup_key_dispatches_only_from_session_mode() -> Result<()> {
        let mut app = test_app();

        handle_session_key(&mut app, key(KeyCode::Char('c')))?;
        assert_eq!(app.mode, Mode::Sessions);
        assert_eq!(app.status, "No small sessions found; skipped 2 unreadable");

        app.mode = Mode::Search;
        handle_search_key(&mut app, key(KeyCode::Char('c')))?;
        assert_eq!(app.search.as_str(), "c");
        Ok(())
    }

    #[test]
    fn target_list_uses_ctrl_navigation() -> Result<()> {
        let mut app = test_app();
        app.mode = Mode::Targets;
        app.config.remotes = vec![remote("one"), remote("two")];

        handle_targets_key(&mut app, ctrl('n'))?;
        assert_eq!(app.target_selected, 1);

        handle_targets_key(&mut app, ctrl('p'))?;
        assert_eq!(app.target_selected, 0);
        Ok(())
    }

    #[test]
    fn footer_help_lists_mode_specific_keys() {
        let sessions = footer_help_lines(Mode::Sessions).join("\n");
        assert!(sessions.contains("Details:"));
        assert!(sessions.contains("w wrap"));
        assert!(sessions.contains("c clean small"));
        assert!(sessions.contains("E export"));
        assert!(sessions.contains("R resume"));
        assert!(sessions.contains("t targets"));

        let search = footer_help_lines(Mode::Search).join("\n");
        assert!(search.contains("type to filter"));
        assert!(search.contains("C-n/C-p or Up/Down"));
        assert!(search.contains("printable keys stay in search"));
        assert!(!search.contains("j/k"));
    }

    #[test]
    fn session_mode_controls_details_scrolling_and_compact_toggle() -> Result<()> {
        let mut app = test_app();
        app.details_scroll = 7;
        app.details_view_rows = 5;
        app.details_line_count = 30;
        app.details_message_offsets = vec![0, 4, 11, 18];

        handle_session_key(&mut app, ctrl('v'))?;
        assert_eq!(app.details_scroll, 11);

        handle_session_key(&mut app, alt('v'))?;
        assert_eq!(app.details_scroll, 7);

        handle_session_key(&mut app, alt('n'))?;
        assert_eq!(app.details_scroll, 11);

        handle_session_key(&mut app, alt('p'))?;
        assert_eq!(app.details_scroll, 4);

        handle_session_key(&mut app, key(KeyCode::Home))?;
        assert_eq!(app.details_scroll, 0);

        handle_session_key(&mut app, key(KeyCode::End))?;
        assert_eq!(app.details_scroll, 25);

        let before = app.details_compact;
        handle_session_key(&mut app, key(KeyCode::Char('s')))?;
        assert_ne!(app.details_compact, before);

        let wrap_before = app.details_compact_wrap;
        handle_session_key(&mut app, key(KeyCode::Char('w')))?;
        assert_eq!(app.details_compact_wrap, wrap_before);
        assert_eq!(
            app.status,
            "Compact wrap is only available in compact details"
        );

        handle_session_key(&mut app, key(KeyCode::Char('s')))?;
        handle_session_key(&mut app, key(KeyCode::Char('w')))?;
        assert_ne!(app.details_compact_wrap, wrap_before);
        assert_eq!(app.details_scroll, 0);
        Ok(())
    }

    #[test]
    fn command_tags_are_rendered_as_readable_text() {
        let text = concat!(
            "<command-message>wx-cli</command-message>",
            "<command-name>/wx-cli</command-name>",
            "<command-args>query 汤名扬</command-args>"
        );

        assert_eq!(display_text(text), "/wx-cli\nquery 汤名扬");
        assert!(!display_text(text).contains("<command-message>"));
    }

    #[test]
    fn compact_details_hide_command_xml_tags() {
        let mut app = test_app();
        app.messages = vec![SessionMessage {
            role: "user".to_string(),
            content: concat!(
                "<command-message>wx-cli</command-message>\n",
                "<command-name>/wx-cli</command-name>\n",
                "<command-args>query 汤名扬</command-args>"
            )
            .to_string(),
            ts: None,
        }];

        let details = build_compact_detail_render(&app, 80);
        let rendered = format!("{:?}", details.lines);

        assert!(rendered.contains("/wx-cli"));
        assert!(rendered.contains("query 汤名扬"));
        assert!(!rendered.contains("command-message"));
        assert!(!rendered.contains("command-args"));
    }

    #[test]
    fn full_details_hide_command_xml_tags() {
        let mut app = test_app();
        app.details_compact = false;
        app.messages = vec![SessionMessage {
            role: "user".to_string(),
            content: concat!(
                "<command-message>wx-cli</command-message>\n",
                "<command-name>/wx-cli</command-name>\n",
                "<command-args>query 汤名扬</command-args>"
            )
            .to_string(),
            ts: None,
        }];

        let details = build_full_detail_render(&app, 80);
        let rendered = format!("{:?}", details.lines);

        assert!(rendered.contains("/wx-cli"));
        assert!(rendered.contains("query 汤名扬"));
        assert!(!rendered.contains("command-name"));
    }

    #[test]
    fn codex_context_tags_are_hidden_but_user_prompt_remains() {
        let text = concat!(
            "<environment_context>\n",
            "  <cwd>C:\\Users\\inter\\repo</cwd>\n",
            "  <sandbox_mode>danger-full-access</sandbox_mode>\n",
            "</environment_context>\n\n",
            "<permissions instructions>\n",
            "internal policy\n",
            "</permissions instructions>\n\n",
            "Implement the parser fix."
        );

        assert_eq!(display_text(text), "Implement the parser fix.");
    }

    #[test]
    fn codex_metadata_only_messages_are_empty_after_cleanup() {
        let text = concat!(
            "<user_instructions>\n",
            "be concise\n",
            "</user_instructions>\n",
            "<turn_aborted>\n",
            "interrupted\n",
            "</turn_aborted>"
        );

        assert!(display_text(text).is_empty());
    }

    #[test]
    fn codex_agents_instruction_blocks_are_hidden() {
        let text = concat!(
            "# AGENTS.md instructions for C:\\repo\n\n",
            "<INSTRUCTIONS>\n",
            "project rules\n",
            "</INSTRUCTIONS>\n\n",
            "Actual request"
        );

        assert_eq!(display_text(text), "Actual request");
    }

    #[test]
    fn unknown_xml_tags_are_preserved() {
        let text = "<note>keep this user-authored XML</note>\n<code>&lt;div&gt;</code>";

        assert_eq!(display_text(text), text);
    }

    #[test]
    fn compact_details_hide_multiline_codex_context_tags() {
        let mut app = test_app();
        app.messages = vec![
            SessionMessage {
                role: "user".to_string(),
                content: concat!(
                    "<environment_context>\n",
                    "  <cwd>C:\\repo</cwd>\n",
                    "</environment_context>\n",
                    "Fix the TUI display"
                )
                .to_string(),
                ts: None,
            },
            SessionMessage {
                role: "user".to_string(),
                content: concat!(
                    "<skills_instructions>\n",
                    "internal skills text\n",
                    "</skills_instructions>"
                )
                .to_string(),
                ts: None,
            },
        ];

        let details = build_compact_detail_render(&app, 80);
        let rendered = format!("{:?}", details.lines);

        assert_eq!(details.message_offsets.len(), 1);
        assert!(rendered.contains("Fix the TUI display"));
        assert!(!rendered.contains("environment_context"));
        assert!(!rendered.contains("skills_instructions"));
    }

    #[test]
    fn full_details_skip_metadata_only_codex_messages() {
        let mut app = test_app();
        app.details_compact = false;
        app.messages = vec![
            SessionMessage {
                role: "user".to_string(),
                content: concat!(
                    "<collaboration_mode>\n",
                    "internal mode instructions\n",
                    "</collaboration_mode>"
                )
                .to_string(),
                ts: None,
            },
            SessionMessage {
                role: "assistant".to_string(),
                content: "Visible answer".to_string(),
                ts: None,
            },
        ];

        let details = build_full_detail_render(&app, 80);
        let rendered = format!("{:?}", details.lines);

        assert_eq!(details.message_offsets.len(), 1);
        assert!(rendered.contains("Visible answer"));
        assert!(!rendered.contains("collaboration_mode"));
        assert!(!rendered.contains("internal mode instructions"));
    }

    #[test]
    fn compact_wrap_expands_message_but_keeps_single_offset() {
        let mut app = test_app();
        app.details_compact_wrap = true;
        app.messages = vec![SessionMessage {
            role: "assistant".to_string(),
            content: "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ".to_string(),
            ts: None,
        }];

        let details = build_compact_detail_render(&app, 32);

        assert_eq!(details.message_offsets.len(), 1);
        assert!(details.lines.len() > 4);
    }

    #[test]
    fn release_keys_are_ignored_by_dispatch_filter() {
        assert!(!should_dispatch_key(&release(KeyCode::Down)));
        assert!(should_dispatch_key(&key(KeyCode::Down)));
    }
}
