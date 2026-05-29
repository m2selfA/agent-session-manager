use std::io;
use std::time::Duration;

use color_eyre::eyre::Result;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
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
use crate::models::ProviderId;

pub fn run() -> Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    let mut app = App::load()?;

    let result = run_loop(&mut terminal, &mut app);

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    result
}

fn run_loop(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>, app: &mut App) -> Result<()> {
    while !app.should_quit {
        terminal.draw(|frame| draw(frame, app))?;
        if event::poll(Duration::from_millis(200))?
            && let Event::Key(key) = event::read()?
        {
            handle_key(app, key)?;
        }
    }
    Ok(())
}

fn handle_key(app: &mut App, key: KeyEvent) -> Result<()> {
    match app.mode {
        Mode::Search => handle_search_key(app, key),
        Mode::ConfirmDelete => handle_confirm_key(app, key),
        Mode::Targets => handle_targets_key(app, key),
        Mode::TargetEdit => handle_target_edit_key(app, key),
        Mode::Sessions => handle_session_key(app, key),
    }
}

fn handle_session_key(app: &mut App, key: KeyEvent) -> Result<()> {
    match (key.modifiers, key.code) {
        (_, KeyCode::Char('q')) | (KeyModifiers::CONTROL, KeyCode::Char('c')) => {
            app.should_quit = true
        }
        (_, KeyCode::Down)
        | (_, KeyCode::Char('j'))
        | (KeyModifiers::CONTROL, KeyCode::Char('n')) => app.move_selection(1),
        (_, KeyCode::Up)
        | (_, KeyCode::Char('k'))
        | (KeyModifiers::CONTROL, KeyCode::Char('p')) => app.move_selection(-1),
        (_, KeyCode::Char('/')) => {
            app.previous_mode = app.mode;
            app.mode = Mode::Search;
        }
        (_, KeyCode::Char('r')) => app.refresh(),
        (_, KeyCode::Char('p')) => app.cycle_provider(),
        (_, KeyCode::Char('T')) => app.cycle_target(),
        (_, KeyCode::Char(' ')) => app.toggle_selected_for_delete(),
        (_, KeyCode::Char('d')) => app.begin_delete(),
        (_, KeyCode::Char('t')) => app.open_targets(),
        (_, KeyCode::Enter) => app.load_selected_messages(),
        _ => {}
    }
    Ok(())
}

fn handle_search_key(app: &mut App, key: KeyEvent) -> Result<()> {
    match key.code {
        KeyCode::Esc | KeyCode::Enter => {
            app.mode = Mode::Sessions;
            app.selected = 0;
            app.load_selected_messages();
        }
        KeyCode::Backspace => {
            app.search.pop();
            app.selected = 0;
            app.load_selected_messages();
        }
        KeyCode::Char(value) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.search.push(value);
            app.selected = 0;
            app.load_selected_messages();
        }
        _ => {}
    }
    Ok(())
}

fn handle_confirm_key(app: &mut App, key: KeyEvent) -> Result<()> {
    match key.code {
        KeyCode::Char('y') | KeyCode::Char('Y') => app.confirm_delete(),
        KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => app.mode = Mode::Sessions,
        _ => {}
    }
    Ok(())
}

fn handle_targets_key(app: &mut App, key: KeyEvent) -> Result<()> {
    match key.code {
        KeyCode::Esc | KeyCode::Char('q') => app.mode = Mode::Sessions,
        KeyCode::Down | KeyCode::Char('j') if !app.config.remotes.is_empty() => {
            app.target_selected = (app.target_selected + 1).min(app.config.remotes.len() - 1);
        }
        KeyCode::Up | KeyCode::Char('k') => {
            app.target_selected = app.target_selected.saturating_sub(1);
        }
        KeyCode::Char('n') => app.new_target(),
        KeyCode::Char('e') | KeyCode::Enter => app.edit_target(),
        KeyCode::Char('d') => app.delete_target()?,
        _ => {}
    }
    Ok(())
}

fn handle_target_edit_key(app: &mut App, key: KeyEvent) -> Result<()> {
    match key.code {
        KeyCode::Esc => app.mode = Mode::Targets,
        KeyCode::Tab | KeyCode::Down => app.target_form.field = (app.target_form.field + 1) % 2,
        KeyCode::BackTab | KeyCode::Up => {
            app.target_form.field = if app.target_form.field == 0 { 1 } else { 0 };
        }
        KeyCode::Enter => app.save_target_form()?,
        KeyCode::Backspace => {
            let field = active_target_field(app);
            field.pop();
        }
        KeyCode::Char(value) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            active_target_field(app).push(value);
        }
        _ => {}
    }
    Ok(())
}

fn active_target_field(app: &mut App) -> &mut String {
    if app.target_form.field == 0 {
        &mut app.target_form.name
    } else {
        &mut app.target_form.ssh_target
    }
}

fn draw(frame: &mut ratatui::Frame<'_>, app: &App) {
    let size = frame.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(5),
            Constraint::Length(3),
        ])
        .split(size);

    draw_header(frame, app, chunks[0]);
    draw_body(frame, app, chunks[1]);
    draw_footer(frame, app, chunks[2]);

    match app.mode {
        Mode::ConfirmDelete => draw_confirm(frame, app, centered_rect(52, 8, size)),
        Mode::Targets => draw_targets(frame, app, centered_rect(70, 18, size)),
        Mode::TargetEdit => draw_target_edit(frame, app, centered_rect(70, 10, size)),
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
            app.search
        )),
    ]);
    frame.render_widget(
        Paragraph::new(title).block(Block::default().borders(Borders::ALL)),
        area,
    );
}

fn draw_body(frame: &mut ratatui::Frame<'_>, app: &App, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
        .split(area);
    draw_sessions(frame, app, chunks[0]);
    draw_messages(frame, app, chunks[1]);
}

fn draw_sessions(frame: &mut ratatui::Frame<'_>, app: &App, area: Rect) {
    let filtered = app.filtered_sessions();
    let items: Vec<ListItem<'_>> = filtered
        .iter()
        .enumerate()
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
    let title = format!("Sessions ({}/{})", filtered.len(), app.sessions.len());
    frame.render_widget(
        List::new(items).block(Block::default().title(title).borders(Borders::ALL)),
        area,
    );
}

fn draw_messages(frame: &mut ratatui::Frame<'_>, app: &App, area: Rect) {
    let mut lines = Vec::new();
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
            lines.push(Line::raw(summary.clone()));
        }
        lines.push(Line::raw(""));
    }
    for message in app.messages.iter().take(200) {
        lines.push(Line::from(vec![Span::styled(
            format!("{}:", message.role),
            Style::default()
                .fg(role_color(&message.role))
                .add_modifier(Modifier::BOLD),
        )]));
        for line in message.content.lines().take(8) {
            lines.push(Line::raw(format!("  {line}")));
        }
        lines.push(Line::raw(""));
    }
    frame.render_widget(
        Paragraph::new(lines)
            .block(Block::default().title("Details").borders(Borders::ALL))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_footer(frame: &mut ratatui::Frame<'_>, app: &App, area: Rect) {
    let keys = match app.mode {
        Mode::Search => "Enter/Esc close search  Backspace edit",
        Mode::Sessions => {
            "q quit  j/k move  / search  r refresh  p provider  T target  Space mark  d delete  t targets"
        }
        Mode::ConfirmDelete => "y delete permanently  n/Esc cancel",
        Mode::Targets => "n new  e edit  d delete target  q/Esc close",
        Mode::TargetEdit => "Tab field  Enter save  Esc cancel",
    };
    let text = vec![
        Line::raw(keys),
        Line::styled(app.status.clone(), Style::default().fg(Color::Green)),
    ];
    frame.render_widget(
        Paragraph::new(text).block(Block::default().borders(Borders::ALL)),
        area,
    );
}

fn draw_confirm(frame: &mut ratatui::Frame<'_>, app: &App, area: Rect) {
    frame.render_widget(Clear, area);
    let count = app.selected_for_delete.len();
    let text = vec![
        Line::styled(
            "Permanent delete",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
        Line::raw(format!("Delete {count} selected session(s)?")),
        Line::raw("This removes local or remote files/SQLite rows."),
        Line::raw("Press y to confirm or Esc to cancel."),
    ];
    frame.render_widget(
        Paragraph::new(text).block(Block::default().borders(Borders::ALL)),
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
    let text = vec![
        Line::styled(format!("Name: {}", app.target_form.name), name_style),
        Line::styled(format!("SSH:  {}", app.target_form.ssh_target), ssh_style),
        Line::raw(""),
        Line::raw("Use an SSH config alias or user@host."),
    ];
    frame.render_widget(
        Paragraph::new(text).block(Block::default().title("Target").borders(Borders::ALL)),
        area,
    );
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
