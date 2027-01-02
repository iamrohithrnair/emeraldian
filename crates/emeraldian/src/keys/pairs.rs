//! Pair delimiters only for typed note input. Paste, motions and programmatic
//! edits all use the editor's literal insertion and deletion methods.
use crate::editor::{Cursor, Editor};

fn mate(ch: char) -> Option<char> {
    match ch {
        '(' => Some(')'),
        '[' => Some(']'),
        '{' => Some('}'),
        _ => None,
    }
}

// Cursor columns count characters. Split once, then walk backwards only as
// far as the preceding escape sequence.
fn around(editor: &Editor) -> (&str, &str) {
    let at = editor.cursor();
    let line = &editor.lines()[at.line];
    let byte = line
        .char_indices()
        .nth(at.col)
        .map_or(line.len(), |(i, _)| i);
    line.split_at(byte)
}

fn escaped(before: &str) -> bool {
    before.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1
}

/// Return false to let the ordinary typing path insert the character.
pub(super) fn type_bracket(editor: &mut Editor, ch: char) -> bool {
    if !matches!(ch, '(' | '[' | '{' | ')' | ']' | '}') {
        return false;
    }
    if let Some(selected) = editor.selected_text() {
        let Some(close) = mate(ch) else { return false };
        editor.commit();
        editor.insert_str(&format!("{ch}{selected}{close}"));
        editor.commit();
        return true;
    }
    let (before, after) = around(editor);
    // An escaped wiki opener is literal, including its second bracket.
    if escaped(before) || (ch == '[' && before.strip_suffix('[').is_some_and(escaped)) {
        return false;
    }
    let Some(close) = mate(ch) else {
        if after.starts_with(ch) {
            editor.move_right(false);
            return true;
        }
        return false;
    };
    if after.starts_with(|c: char| !c.is_whitespace() && !matches!(c, ')' | ']' | '}')) {
        return false;
    }
    editor.commit();
    editor.insert_str(&format!("{ch}{close}"));
    editor.move_left(false);
    editor.commit();
    true
}

pub(super) fn remove_empty(editor: &mut Editor) -> bool {
    if editor.selection().is_some() {
        return false;
    }
    let (before, after) = around(editor);
    let Some(open) = before.chars().next_back() else {
        return false;
    };
    let Some(close) = mate(open) else {
        return false;
    };
    if !after.starts_with(close) || escaped(&before[..before.len() - 1]) {
        return false;
    }
    let at = editor.cursor();
    editor.commit();
    editor.delete_range(
        Cursor {
            col: at.col - 1,
            ..at
        },
        Cursor {
            col: at.col + 1,
            ..at
        },
    );
    editor.commit();
    true
}
