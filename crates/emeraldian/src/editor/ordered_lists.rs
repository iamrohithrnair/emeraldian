//! Adjust a contiguous run *before* moving lines, while the original numbering
//! still distinguishes siblings from an intentional gap or a restart.
use super::Continuation;
use emeraldian_core::links::in_fenced_code;

#[derive(Clone, Copy)]
pub(super) struct Marker {
    number: u64,
    digits: usize,
    delimiter: char,
}

impl Marker {
    pub(super) fn parse(rest: &str) -> Option<Self> {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let delimiter = char::from(*rest.as_bytes().get(digits)?);
        if !matches!(delimiter, '.' | ')') || rest.as_bytes().get(digits + 1) != Some(&b' ') {
            return None;
        }
        Some(Self {
            number: rest[..digits].parse().ok()?,
            digits,
            delimiter,
        })
    }

    pub(super) fn len(self) -> usize {
        self.digits + 2
    }

    fn sibling(self, line: &str, indent: &str) -> Option<Self> {
        Self::parse(line.strip_prefix(indent)?).filter(|item| item.delimiter == self.delimiter)
    }

    pub(super) fn enter(
        self,
        lines: &mut [String],
        row: usize,
        col: usize,
        indent: &str,
    ) -> Option<Continuation> {
        let content = indent.len() + self.len();
        if col < content || in_fenced_code(&lines[..row]) {
            return None;
        }
        let (head, tail) = lines.split_at_mut(row + 1);
        let line = &head[row];
        let next = self.number.checked_add(1)?;
        let mut number = next;
        if line[content..].trim().is_empty() {
            // Enter again on an empty item cancels its insertion.
            self.shift(tail, indent, next, self.number);
        } else if self.number == 1
            && [
                head[..row].iter().rev().find(|s| !child(s, indent)),
                tail.iter().find(|s| !child(s, indent)),
            ]
            .into_iter()
            .flatten()
            .any(|s| self.sibling(s, indent).is_some_and(|m| m.number == 1))
        {
            // Markdown permits writing every item as "1.".
            number = 1;
        } else if let Some(after) = next.checked_add(1) {
            self.shift(tail, indent, next, after);
        }
        Some(Continuation {
            len: self.len(),
            next: format!("{number}{} ", self.delimiter),
        })
    }

    fn shift(self, tail: &mut [String], indent: &str, mut expected: u64, mut new: u64) {
        for line in tail {
            if child(line, indent) {
                continue;
            }
            let Some(item) = self.sibling(line, indent) else {
                break;
            };
            if item.number != expected {
                break;
            }
            let start = indent.len();
            line.replace_range(start..start + item.digits, &new.to_string());
            let (Some(a), Some(b)) = (expected.checked_add(1), new.checked_add(1)) else {
                break;
            };
            expected = a;
            new = b;
        }
    }
}

// Indented continuation text and sublists belong to their parent. A blank
// line or a code fence is a boundary even when indented.
fn child(line: &str, indent: &str) -> bool {
    let body = line.trim_start();
    !body.is_empty()
        && !body.starts_with("```")
        && !body.starts_with("~~~")
        && line
            .strip_prefix(indent)
            .is_some_and(|rest| rest.starts_with([' ', '\t']))
}

fn item(line: &str) -> Option<(&str, Marker)> {
    let body = line.trim_start_matches([' ', '\t']);
    Some((&line[..line.len() - body.len()], Marker::parse(body)?))
}

/// The removed range is half-open. Count siblings, not physical lines.
pub(super) fn deleting(lines: &mut [String], first: usize, end: usize) {
    let (head, tail) = lines.split_at_mut(end);
    let Some((indent, first_item)) = item(&head[first]) else {
        return;
    };
    if tail.is_empty() || in_fenced_code(&head[..first]) {
        return;
    }
    let mut expected = first_item.number;
    for line in &head[first..] {
        if child(line, indent) {
            continue;
        }
        if first_item
            .sibling(line, indent)
            .is_none_or(|m| m.number != expected)
        {
            return;
        }
        let Some(next) = expected.checked_add(1) else {
            return;
        };
        expected = next;
    }
    first_item.shift(tail, indent, expected, first_item.number);
}

/// Remove the second marker only when joining adjacent numbered siblings.
/// Leave plain text joins and unrelated numbers to the ordinary editor.
pub(super) fn joining(lines: &mut [String], row: usize) {
    let (head, tail) = lines.split_at_mut(row + 1);
    let line = &head[row];
    let Some((indent, first)) = item(line) else {
        return;
    };
    let Some((second, rest)) = tail.split_first_mut() else {
        return;
    };
    let Some(marker) = first.sibling(second, indent) else {
        return;
    };
    if first.number.checked_add(1) != Some(marker.number) || in_fenced_code(&head[..row]) {
        return;
    }
    if let Some(next) = marker.number.checked_add(1) {
        first.shift(rest, indent, next, marker.number);
    }
    let end = indent.len() + marker.len();
    let space = !line.ends_with(char::is_whitespace)
        && !second[end..].is_empty()
        && !second[end..].starts_with(char::is_whitespace);
    second.replace_range(..end, if space { " " } else { "" });
}

/// The text after the marker must stay under the caret even across 9 ↔ 10.
fn set_number(line: &mut String, number: u64, caret: Option<&mut usize>) {
    let Some((indent, marker)) = item(line) else {
        return;
    };
    if marker.number == number {
        return;
    }
    let start = indent.len();
    let end = start + marker.digits;
    let digits = number.to_string();
    if let Some(col) = caret {
        if *col >= end {
            *col = *col - marker.digits + digits.len();
        } else if *col > start {
            *col = (*col).min(start + digits.len());
        }
    }
    line.replace_range(start..end, &digits);
}

/// Moving a sibling is both a removal from one level and an insertion at
/// another. The preceding parent is a hard boundary for the new sublist.
pub(super) fn reindent(
    lines: &mut [String],
    first: usize,
    last: usize,
    old_indent: &str,
    cursor: &mut super::Cursor,
) {
    let (head, rest) = lines.split_at_mut(first);
    let (moved, tail) = rest.split_at_mut(last - first + 1);
    let Some((indent, marker)) = item(&moved[0]) else {
        return;
    };
    if indent == old_indent || in_fenced_code(head) {
        return;
    }
    let indent = indent.to_owned();
    let nesting = indent.len() > old_indent.len();
    let mut previous = head.iter().rev().filter(|line| !child(line, &indent));
    let prior = previous
        .next()
        .and_then(|line| marker.sibling(line, &indent));
    let repeated = prior.is_some_and(|p| p.number == 1)
        && previous
            .next()
            .and_then(|line| marker.sibling(line, &indent))
            .is_some_and(|p| p.number == 1);
    let start = match prior {
        Some(p) if !repeated => match p.number.checked_add(1) {
            Some(n) => n,
            None => return,
        },
        _ => 1,
    };
    let mut expected = marker.number;
    let mut next = start;
    for (offset, line) in moved.iter_mut().enumerate() {
        if child(line, &indent) {
            continue;
        }
        // Mixed selections can contain a separate list. Stop at its boundary.
        if marker
            .sibling(line, &indent)
            .is_none_or(|m| m.number != expected)
        {
            return;
        }
        set_number(
            line,
            next,
            (first + offset == cursor.line).then_some(&mut cursor.col),
        );
        let Some(n) = expected.checked_add(1) else {
            return;
        };
        expected = n;
        if !repeated {
            let Some(n) = next.checked_add(1) else { return };
            next = n;
        }
    }
    // After an outdent, the remaining children belong to a new parent.
    marker.shift(
        tail,
        old_indent,
        expected,
        if nesting { marker.number } else { 1 },
    );
    if !repeated {
        marker.shift(tail, &indent, if nesting { 1 } else { start }, next);
    }
}

impl super::Editor {
    /// Explicit repair is limited to the contiguous numbered block under
    /// the cursor. Keep its first number, restarting children per parent.
    pub fn renumber_list(&mut self) -> Option<usize> {
        let row = self.cursor.line;
        let (_, marker) = item(&self.lines[row])?;
        if in_fenced_code(&self.lines[..row]) {
            return None;
        }
        let same_kind =
            |line: &String| item(line).is_some_and(|(_, m)| m.delimiter == marker.delimiter);
        let first = self.lines[..row]
            .iter()
            .rposition(|s| !same_kind(s))
            .map_or(0, |i| i + 1);
        let mut levels: Vec<(usize, u64)> = Vec::new();
        let mut changes = Vec::new();
        for (i, line) in self
            .lines
            .iter()
            .enumerate()
            .skip(first)
            .take_while(|(_, s)| same_kind(s))
        {
            let (indent, m) = item(line)?;
            let depth = indent.len();
            while levels.last().is_some_and(|&(d, _)| d > depth) {
                levels.pop();
            }
            let number = match levels.last_mut() {
                Some((d, n)) if *d == depth => {
                    *n = n.checked_add(1)?;
                    *n
                }
                _ => {
                    let n = if levels.is_empty() { m.number } else { 1 };
                    levels.push((depth, n));
                    n
                }
            };
            if m.number != number {
                changes.push((i, number));
            }
        }
        if !changes.is_empty() {
            self.push_undo(super::EditKind::Structural);
            for &(line, number) in &changes {
                set_number(
                    &mut self.lines[line],
                    number,
                    (line == row).then_some(&mut self.cursor.col),
                );
            }
            self.selection_anchor = None;
            self.desired_col = None;
            self.touch();
        }
        Some(changes.len())
    }
}

#[cfg(test)]
mod tests {
    use crate::editor::{Cursor, Editor};

    fn edit(text: &str, row: usize) -> Editor {
        let mut ed = Editor::new(text, 4, true);
        ed.goto(row, usize::MAX);
        ed
    }

    #[test]
    fn insert_in_middle_and_undo_the_whole_shift() {
        let source = "1. First\n2. Second\n3. Third\n";
        let mut ed = edit(source, 0);
        ed.newline();
        assert_eq!(ed.text(), "1. First\n2. \n3. Second\n4. Third\n");
        assert_eq!(ed.cursor(), Cursor { line: 1, col: 3 });
        assert!(ed.undo());
        assert_eq!(ed.text(), source);
        assert_eq!(ed.cursor(), Cursor { line: 0, col: 8 });
        assert!(ed.redo());
        ed.insert_str("Middle");
        assert_eq!(ed.text(), "1. First\n2. Middle\n3. Second\n4. Third\n");
        ed.delete_line();
        assert_eq!(ed.text(), source);
        assert!(ed.undo());
        assert_eq!(ed.text(), "1. First\n2. Middle\n3. Second\n4. Third\n");
    }

    #[test]
    fn split_and_delete_across_digit_widths() {
        let mut ed = edit("9) é字\n10) item\n11) tail", 0);
        ed.goto(0, 4);
        ed.newline();
        assert_eq!(ed.text(), "9) é\n10) 字\n11) item\n12) tail\n");
        assert_eq!(ed.cursor(), Cursor { line: 1, col: 4 });
        assert_eq!(ed.take_lines(0, 2), "9) é\n10) 字\n");
        assert_eq!(ed.text(), "9) item\n10) tail\n");
        assert_eq!(ed.cursor(), Cursor { line: 0, col: 0 });
    }

    #[test]
    fn nested_children_and_prose_are_preserved() {
        let mut ed = edit("3. A\n4. B\n   1) abc\n   2) def\n   more\n5. C\n6. D", 0);
        ed.newline();
        assert_eq!(
            ed.text(),
            "3. A\n4. \n5. B\n   1) abc\n   2) def\n   more\n6. C\n7. D\n"
        );
        ed.goto(3, 6);
        ed.newline();
        assert_eq!(
            ed.text(),
            "3. A\n4. \n5. B\n   1) \n   2) abc\n   3) def\n   more\n6. C\n7. D\n"
        );
        assert_eq!(
            ed.take_lines(2, 5),
            "5. B\n   1) \n   2) abc\n   3) def\n   more\n"
        );
        assert_eq!(ed.text(), "3. A\n4. \n5. C\n6. D\n");
    }

    #[test]
    fn stop_before_other_blocks_or_a_numbering_reset() {
        for boundary in [
            "",
            " ",
            "- bullet",
            "2) other",
            "- [ ] todo",
            "paragraph",
            "7. gap",
            "0. reset",
            "   ~~~",
        ] {
            let mut ed = edit(&format!("1. A\n{boundary}\n2. B"), 0);
            ed.newline();
            assert_eq!(ed.text(), format!("1. A\n2. \n{boundary}\n2. B\n"));
        }
        for row in [0, 1] {
            let mut ed = edit("1. A\n1. B", row);
            ed.newline();
            assert!(ed.lines().iter().all(|s| s.starts_with("1. ")));
        }
    }

    #[test]
    fn ignore_fenced_examples_and_out_of_range_numbers() {
        for fence in ["~~~", "\x60\x60\x60\x60"] {
            let mut ed = edit(&format!("{fence}md\n1. A\n2. B\n{fence}\n1. C\n2. D"), 1);
            ed.newline();
            assert_eq!(
                ed.text(),
                format!("{fence}md\n1. A\n\n2. B\n{fence}\n1. C\n2. D\n")
            );
            ed.undo();
            ed.delete_line();
            assert_eq!(ed.lines()[1], "2. B");
            ed.goto(3, 4);
            ed.newline();
            assert_eq!(ed.lines()[5], "3. D");
        }
        let mut ed = edit("18446744073709551615. A", 0);
        ed.newline();
        assert_eq!(ed.text(), "18446744073709551615. A\n\n");
    }

    #[test]
    fn joining_adjacent_items_keeps_one_marker() {
        for method in 0..3 {
            let source = "1. One\n2. Two\n3. Three\n";
            let mut ed = edit(source, 0);
            match method {
                0 => ed.delete_forward(),
                1 => {
                    ed.goto(1, 0);
                    ed.backspace();
                }
                _ => ed.join_lines(2),
            }
            assert_eq!(ed.text(), "1. One Two\n2. Three\n");
            assert!(ed.undo());
            assert_eq!(ed.text(), source);
        }
    }

    #[test]
    fn cancel_an_empty_item_or_delete_whole_selected_lines() {
        let mut ed = edit("1. A\n2. B\n3. C", 0);
        ed.newline();
        ed.newline();
        assert_eq!(ed.text(), "1. A\n\n2. B\n3. C\n");
        ed.goto(2, 0);
        ed.begin_selection();
        ed.goto_extend(3, 0);
        ed.backspace();
        assert_eq!(ed.text(), "1. A\n\n2. C\n");
    }

    #[test]
    fn enter_tab_then_shift_tab_resumes_the_outer_sequence() {
        let mut ed = edit("1. First\n2. Second\n3. Following", 1);
        ed.newline();
        ed.tab(true);
        assert_eq!(ed.text(), "1. First\n2. Second\n    1. \n3. Following\n");
        for child in ["A", "B", "C", "D", "E"] {
            ed.insert_str(child);
            ed.newline();
        }
        ed.tab(false);
        assert_eq!(ed.cursor(), Cursor { line: 7, col: 3 });
        assert_eq!(
            ed.text(),
            "1. First\n2. Second\n    1. A\n    2. B\n    3. C\n    4. D\n    5. E\n3. \n4. Following\n"
        );
        assert!(ed.undo());
        assert_eq!(ed.lines()[7], "    6. ");
        assert_eq!(ed.lines()[8], "3. Following");
        assert!(ed.redo());
        assert_eq!(ed.lines()[7], "3. ");
    }

    #[test]
    fn indent_and_outdent_across_digit_boundaries_preserve_caret_and_gaps() {
        let source = "9) A\n    1) B\n10) 中\n11) D\n15) jump\n";
        let mut ed = edit(source, 2);
        ed.tab(true);
        assert_eq!(ed.text(), "9) A\n    1) B\n    2) 中\n10) D\n15) jump\n");
        assert_eq!(ed.cursor().col, 8);
        ed.tab(false);
        assert_eq!(ed.cursor().col, 5);
        assert_eq!(ed.text(), source);
    }

    #[test]
    fn promoting_a_child_restarts_the_children_that_follow_it() {
        let source = "1. A\n    1. B\n    2. C\n    3. D\n2. E\n";
        let mut ed = edit(source, 2);
        ed.tab(false);
        assert_eq!(ed.text(), "1. A\n    1. B\n2. C\n    1. D\n3. E\n");
        ed.tab(true);
        assert_eq!(ed.text(), source);
    }

    #[test]
    fn indent_a_selection_without_touching_other_lists_or_code() {
        let mut ed = edit("1. A\n2. B\n3. C\n4. D\n\n~~~\n1. E\n2. F\n~~~", 1);
        ed.begin_selection();
        ed.goto_extend(2, 4);
        ed.tab(true);
        assert_eq!(
            ed.text(),
            "1. A\n    1. B\n    2. C\n2. D\n\n~~~\n1. E\n2. F\n~~~\n"
        );
        ed.goto(7, 4);
        ed.tab(true);
        assert_eq!(ed.lines()[7], "    2. F");
        assert_eq!(ed.renumber_list(), None);
    }

    #[test]
    fn repair_a_mixed_up_block_explicitly_in_one_undo_step() {
        let source =
            "1. A\n2. B\n    3. C\n    4. D\n    1. E\n    2. F\n    3. G\n4. H\n\n8. Other\n";
        let mut ed = edit(source, 4);
        assert_eq!(ed.renumber_list(), Some(6));
        assert_eq!(
            ed.text(),
            "1. A\n2. B\n    1. C\n    2. D\n    3. E\n    4. F\n    5. G\n3. H\n\n8. Other\n"
        );
        assert_eq!(ed.renumber_list(), Some(0));
        assert!(ed.undo());
        assert_eq!(ed.text(), source);
    }
}
