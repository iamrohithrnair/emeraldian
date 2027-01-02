//! Inline suggestions live only between a typed [[ and the end of its target.
use crate::{app::App, editor::Cursor, keys::typing_in_note};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use emeraldian_core::{index::VaultIndex, links, search::completion_score};
use emeraldian_theme::Palette;
use ratatui::{
    Frame,
    layout::Rect,
    style::Style,
    widgets::{Clear, Paragraph},
};

const LIMIT: usize = 8;

pub struct Completion {
    start: Cursor,
    query: String,
    rows: Vec<String>,
    selected: Option<usize>,
    revision: u64,
    live_headings: Option<Vec<links::Heading>>,
}

pub fn open(app: &mut App) {
    if !typing_in_note(app) {
        return;
    }
    let Some(editor) = app.editor_mut() else {
        return;
    };
    let start = editor.cursor();
    let line = &editor.lines()[start.line];
    let end = line
        .char_indices()
        .nth(start.col)
        .map_or(line.len(), |(i, _)| i);
    let prefix = &line[..end];
    if !prefix.ends_with("[[") || !links::wiki_opener(editor.lines(), start.line, prefix) {
        return;
    }
    let mut popup = Box::new(Completion {
        start,
        query: String::new(),
        rows: Vec::new(),
        selected: None,
        revision: 0,
        live_headings: None,
    });
    popup.refresh(app);
    app.completion = Some(popup);
}

// Keep only the visible candidates. Ties retain the vault's stable scan order.
fn top<'a>(items: impl Iterator<Item = (i32, &'a str, Option<&'a str>)>) -> Vec<String> {
    let mut best: Vec<(i32, &str, Option<&str>)> = Vec::with_capacity(LIMIT);
    for item in items {
        if best.len() == LIMIT && best[LIMIT - 1].0 >= item.0 {
            continue;
        }
        let pos = best.partition_point(|other| other.0 >= item.0);
        if best.len() == LIMIT {
            best.pop();
        }
        best.insert(pos, item);
    }
    best.into_iter()
        .map(|(_, target, alias)| match alias {
            Some(name) => format!("{target}|{name}"),
            None => target.to_owned(),
        })
        .collect()
}

fn notes(index: &VaultIndex, query: &str) -> Vec<String> {
    let candidates = index.notes().iter().filter_map(|n| {
        let path = n.meta.rel.strip_suffix(".md").unwrap_or(&n.meta.rel);
        if query.is_empty() {
            return Some((0, path, None));
        }
        let mut score = completion_score(query, &n.meta.stem);
        if n.meta.title != n.meta.stem {
            score = score.max(completion_score(query, &n.meta.title));
        }
        if path != n.meta.stem {
            score = score.max(completion_score(query, path).map(|s| s - 4));
        }
        let mut alias = None;
        for name in &n.aliases {
            if let Some(s) = completion_score(query, name)
                && Some(s) > score
            {
                score = Some(s);
                alias = Some(name.as_str());
            }
        }
        score.map(|s| (s, path, alias))
    });
    top(candidates.take(if query.is_empty() { LIMIT } else { usize::MAX }))
}

impl Completion {
    fn refresh(&mut self, app: &App) {
        self.selected = (!self.query.trim().is_empty()).then_some(0);
        self.revision = app.index.revision();
        self.rows = if let Some((target, fragment)) = self.query.split_once('#') {
            let id = if target.is_empty() {
                app.active_note()
            } else {
                app.index.resolve(target)
            };
            let headings = if let Some(tab) = app.active()
                && Some(tab.note) == id
                && let Some(editor) = &tab.editor
                && editor.is_modified()
            {
                self.live_headings
                    .get_or_insert_with(|| {
                        links::headings_from_lines(editor.lines().iter().map(String::as_str))
                    })
                    .as_slice()
            } else if let Some(note) = id.and_then(|id| app.index.note(id)) {
                &note.headings
            } else {
                self.rows.clear();
                return;
            };
            let fragment = fragment.to_lowercase();
            top(headings.iter().filter_map(|h| {
                completion_score(&fragment, &h.text).map(|s| (s, h.text.as_str(), None))
            }))
        } else {
            self.live_headings = None;
            notes(&app.index, &self.query.to_lowercase())
        };
    }

    fn accept(&self, app: &mut App, selected: usize) {
        let choice = &self.rows[selected];
        let mut text = if let Some((target, _)) = self.query.split_once('#') {
            format!("{target}#{choice}")
        } else {
            let (path, label) = choice.split_once('|').unwrap_or((choice, ""));
            let stem = path.rsplit('/').next().unwrap_or(path);
            // A bare name can resolve to another file or a conflicting alias.
            let target = if path != stem
                && app.index.resolve(stem) == app.index.resolve(path)
                && !app.index.notes().iter().any(|n| {
                    n.meta.stem.eq_ignore_ascii_case(stem)
                        && n.meta.rel.strip_suffix(".md") != Some(path)
                }) {
                stem
            } else {
                path
            };
            if label.is_empty() {
                target.to_owned()
            } else {
                format!("{target}|{label}")
            }
        };
        let Some(editor) = app.editor_mut() else {
            return;
        };
        let cursor = editor.cursor();
        let line = &editor.lines()[cursor.line];
        let end = line
            .char_indices()
            .nth(cursor.col)
            .map_or(line.len(), |(i, _)| i);
        let tail = &line[end..];
        let skip = if tail.starts_with("]]") { 2 } else { 0 };
        if tail.starts_with(['|', '#'])
            && tail
                .split_once("]]")
                .is_some_and(|(suffix, _)| !suffix.contains("[["))
        {
            if let Some(pipe) = text.find('|') {
                text.truncate(pipe);
            }
        } else if skip == 0 {
            text.push_str("]]");
        }
        editor.commit();
        editor.begin_selection();
        editor.set_cursor(self.start);
        editor.insert_str(&text);
        for _ in 0..skip {
            editor.move_right(false);
        }
        editor.commit();
    }

    pub fn draw(&self, frame: &mut Frame, palette: &Palette, area: Rect, x: u16, y: u16) {
        let above = y - area.y;
        let below = area.bottom() - y - 1;
        let height = (self.rows.len() as u16).min(above.max(below));
        if height == 0 {
            return;
        }
        let width = area.width.min(48);
        let popup = Rect::new(
            x.min(area.right() - width),
            if below >= height { y + 1 } else { y - height },
            width,
            height,
        );
        frame.render_widget(Clear, popup);
        let first = (self.selected.unwrap_or(0) + 1).saturating_sub(height as usize);
        for (i, row) in self
            .rows
            .iter()
            .enumerate()
            .skip(first)
            .take(height as usize)
        {
            let style = if Some(i) == self.selected {
                Style::default()
                    .fg(palette.text_accent)
                    .bg(palette.bg_active)
            } else {
                Style::default()
                    .fg(palette.text_muted)
                    .bg(palette.bg_secondary)
            };
            let line = Rect::new(popup.x, popup.y + (i - first) as u16, width, 1);
            frame.render_widget(Paragraph::new(format!(" {row}")).style(style), line);
        }
    }
}

pub fn handle(app: &mut App, key: KeyEvent) -> bool {
    let Some(mut popup) = app.completion.take() else {
        return false;
    };
    if app.modal.is_some()
        || !typing_in_note(app)
        || !(key.modifiers - KeyModifiers::SHIFT).is_empty()
    {
        return false;
    }
    let Some(editor) = app.active_mut().and_then(|tab| tab.editor.as_mut()) else {
        return false;
    };
    if editor.selection().is_some()
        || editor.cursor().line != popup.start.line
        || editor.cursor().col != popup.start.col + popup.query.chars().count()
    {
        return false;
    }
    match key.code {
        KeyCode::Char('[' | ']' | '|' | '^') => return false,
        KeyCode::Char(c) => {
            editor.insert_char(c);
            popup.query.push(c);
            popup.refresh(app);
        }
        KeyCode::Backspace if popup.query.pop().is_some() => {
            editor.backspace();
            popup.refresh(app);
        }
        // Enter without a match still starts a line. Leave the closing
        // brackets with the link instead of moving them onto the new line.
        KeyCode::Enter if popup.rows.is_empty() || popup.selected.is_none() => {
            if editor.lines()[popup.start.line]
                .chars()
                .skip(editor.cursor().col)
                .take(2)
                .eq("]]".chars())
            {
                editor.move_right(false);
                editor.move_right(false);
            }
            return false;
        }
        _ if popup.rows.is_empty() || key.modifiers != KeyModifiers::NONE => return false,
        KeyCode::Esc => return true,
        KeyCode::Down => {
            popup.selected = Some(popup.selected.map_or(0, |i| (i + 1) % popup.rows.len()))
        }
        KeyCode::Up => {
            popup.selected =
                Some((popup.selected.unwrap_or(0) + popup.rows.len() - 1) % popup.rows.len())
        }
        // Enter after a bare opener must still insert a newline.
        KeyCode::Enter => {
            let Some(mut index) = popup.selected else {
                return false;
            };
            if popup.revision != app.index.revision() {
                let selected = popup.rows[index].clone();
                popup.refresh(app);
                if let Some(pos) = popup.rows.iter().position(|s| s == &selected) {
                    index = pos;
                } else {
                    app.completion = Some(popup);
                    return true;
                }
            }
            popup.accept(app, index);
            return true;
        }
        _ => return false,
    }
    app.completion = Some(popup);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        actions,
        app::{Action, Mode},
        config::Config,
        keys,
        vim::VimMode,
    };
    use emeraldian_core::test_support::TempVault;

    fn editing() -> (TempVault, App) {
        let vault = TempVault::new("wiki");
        vault.write("Home.md", "");
        vault.write(
            "Work/Project.md",
            "---\naliases: [Apollo]\n---\n# Overview\n",
        );
        vault.write("Work/Meeting.md", "");
        vault.write("Archive/Meeting.md", "");
        vault.write("École.md", "");
        let mut app = App::new(vault.vault(), Config::default()).unwrap();
        app.open_note(app.index.resolve("Home").unwrap());
        app.active_mut().unwrap().mode = Mode::Editing;
        (vault, app)
    }

    fn press(app: &mut App, code: KeyCode) {
        keys::handle(app, KeyEvent::new(code, KeyModifiers::NONE));
    }
    fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            press(app, KeyCode::Char(c));
        }
    }
    fn text(app: &mut App) -> String {
        app.editor_mut().unwrap().lines().join("\n")
    }

    #[test]
    fn bare_opener_keeps_enter_and_explicit_selection_works() {
        let (_v, mut app) = editing();
        type_text(&mut app, "[[");
        press(&mut app, KeyCode::Enter);
        assert_eq!(text(&mut app), "[[]]\n");
        type_text(&mut app, "[[");
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        assert!(text(&mut app).ends_with("]]"));
    }

    #[test]
    fn suggestions_replace_only_the_query_and_undo_together() {
        let (_v, mut app) = editing();
        type_text(&mut app, "中 ![[PRJ");
        press(&mut app, KeyCode::Enter);
        assert_eq!(text(&mut app), "中 ![[Project]]");
        app.editor_mut().unwrap().undo();
        assert_eq!(text(&mut app), "中 ![[PRJ]]");
    }

    #[test]
    fn duplicate_names_keep_the_selected_folder() {
        let (_v, mut app) = editing();
        type_text(&mut app, "[[meet");
        press(&mut app, KeyCode::Down);
        assert_eq!(app.completion.as_ref().unwrap().selected, Some(1));
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Enter);
        assert_eq!(text(&mut app), "[[Archive/Meeting]]");
        type_text(&mut app, "[[work/mee");
        press(&mut app, KeyCode::Enter);
        assert_eq!(text(&mut app), "[[Archive/Meeting]][[Work/Meeting]]");
    }

    #[test]
    fn command_reuses_brackets_and_alias_keeps_target() {
        let (_v, mut app) = editing();
        actions::dispatch(&mut app, Action::InsertWikiLink);
        type_text(&mut app, "apol");
        press(&mut app, KeyCode::Enter);
        type_text(&mut app, " [[éco");
        press(&mut app, KeyCode::Enter);
        assert_eq!(text(&mut app), "[[Project|Apollo]] [[École]]");
    }

    #[test]
    fn keep_link_suffixes_but_close_before_unrelated_prose() {
        for suffix in [
            "# Start",
            "# Start [[Home]]",
            "|label]]",
            "#Overview|label]]",
        ] {
            let (_v, mut app) = editing();
            let editor = app.editor_mut().unwrap();
            editor.insert_str(suffix);
            editor.goto(0, 0);
            type_text(&mut app, "[[prj");
            press(&mut app, KeyCode::Enter);
            let close = if suffix.starts_with("# ") { "]]" } else { "" };
            assert_eq!(text(&mut app), format!("[[Project{close}{suffix}"));
        }
    }

    #[test]
    fn headings_include_unsaved_edits() {
        let (_v, mut app) = editing();
        type_text(&mut app, "# Draft");
        press(&mut app, KeyCode::Enter);
        type_text(&mut app, "[[#dr");
        press(&mut app, KeyCode::Enter);
        type_text(&mut app, " [[Project#over");
        press(&mut app, KeyCode::Enter);
        assert_eq!(text(&mut app), "# Draft\n[[#Draft]] [[Project#Overview]]");
    }

    #[test]
    fn escape_preserves_vim_insert_and_new_links() {
        let (_v, mut app) = editing();
        app.config.editor.vim = true;
        app.vim.mode = VimMode::Insert;
        type_text(&mut app, "[[pro");
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.vim.mode, VimMode::Insert);
        assert!(app.completion.is_none());
        type_text(&mut app, "posed|future]] [[zzz");
        press(&mut app, KeyCode::Enter);
        assert_eq!(text(&mut app), "[[proposed|future]] [[zzz]]\n");
    }

    #[test]
    fn ignore_code_and_escapes_and_recover_after_backspace() {
        let (_v, mut app) = editing();
        for s in ["\\[[", "`[[", "```", "[["] {
            type_text(&mut app, s);
            assert!(app.completion.is_none());
            // In code, typing brackets still makes pairs. Finish the line
            // after them so the next fence delimiter occupies its own line.
            app.editor_mut().unwrap().move_line_end(false);
            press(&mut app, KeyCode::Enter);
        }
        type_text(&mut app, "```");
        press(&mut app, KeyCode::Enter);
        type_text(&mut app, "[[prjz");
        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Enter);
        assert!(text(&mut app).ends_with("[[Project]]"));
    }
}
