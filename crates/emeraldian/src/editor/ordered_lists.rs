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
}
