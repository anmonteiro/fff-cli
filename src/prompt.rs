use std::collections::VecDeque;
use std::ops::Range;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

const KILL_RING_SIZE: usize = 16;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Action {
    Accept,
    Cancel,
    Up,
    Down,
    Edited,
    Unchanged,
}

enum LastCommand {
    Kill,
    Yank(usize),
}

struct Undo {
    range: Range<usize>,
    removed: String,
    cursor: usize,
}

#[derive(Default)]
pub(super) struct Prompt {
    text: String,
    // The cursor and edit ranges are UTF-8 byte offsets at character boundaries.
    cursor: usize,
    undo: Vec<Undo>,
    kills: VecDeque<String>,
    last: Option<LastCommand>,
}

impl Prompt {
    pub(super) fn new(text: String) -> Self {
        Self {
            cursor: text.len(),
            text,
            ..Self::default()
        }
    }

    pub(super) fn text(&self) -> &str {
        &self.text
    }

    pub(super) fn split_at_cursor(&self) -> (&str, &str) {
        self.text.split_at(self.cursor)
    }

    pub(super) fn handle_key(&mut self, key: KeyEvent) -> Action {
        use KeyCode::*;
        const CTRL: KeyModifiers = KeyModifiers::CONTROL;
        const ALT: KeyModifiers = KeyModifiers::ALT;
        const CTRL_ALT: KeyModifiers = CTRL.union(ALT);
        const NONE: KeyModifiers = KeyModifiers::NONE;

        // Accept raw control characters as well as crossterm's decoded keys.
        let (code, modifiers) = match (key.code, key.modifiers) {
            (Char(c @ '\x01'..='\x1a'), NONE) => (Char((b'a' + c as u8 - 1) as char), CTRL),
            (Char('\x1f'), NONE) => (Char('_'), CTRL),
            key => key,
        };
        let last = self.last.take();
        let continuing = matches!(last, Some(LastCommand::Kill));
        let cursor = self.cursor;
        match (code, modifiers) {
            (Enter, _) => Action::Accept,
            (Esc, _) => Action::Cancel,
            (Char('c' | 'g'), m) if m.contains(CTRL) => Action::Cancel,
            (Up, _) | (Char('p'), CTRL) => Action::Up,
            (Down, _) | (Char('n' | 'j'), CTRL) => Action::Down,

            (Home, _) => self.move_to(0),
            (End, _) => self.move_to(self.text.len()),
            (Char('a'), m) if m.contains(CTRL) => self.move_to(0),
            (Char('e'), m) if m.contains(CTRL) => self.move_to(self.text.len()),
            (Left, NONE) | (Char('b'), CTRL) => self.move_to(self.previous_char(cursor)),
            (Right, NONE) | (Char('f'), CTRL) => self.move_to(self.next_char()),
            (Left, m) if m.intersects(ALT | CTRL) => self.move_to(self.word_start(cursor)),
            (Right, m) if m.intersects(ALT | CTRL) => self.move_to(self.word_end()),
            (Char('b'), m) if m.contains(ALT) => self.move_to(self.word_start(cursor)),
            (Char('f'), m) if m.contains(ALT) => self.move_to(self.word_end()),

            (Backspace, NONE) | (Char('h'), CTRL) => {
                self.replace(self.previous_char(cursor)..cursor, "")
            }
            (Delete, NONE) | (Char('d'), CTRL) => self.replace(cursor..self.next_char(), ""),
            (Char('k'), CTRL) => self.kill(cursor..self.text.len(), continuing),
            (Char('u'), CTRL) => self.kill(0..cursor, continuing),
            (Char('w'), CTRL) | (Char('h'), CTRL_ALT) => {
                self.kill(self.word_start(cursor)..cursor, continuing)
            }
            (Backspace, m) if m.intersects(ALT | CTRL) => {
                self.kill(self.word_start(cursor)..cursor, continuing)
            }
            (Char('d'), m) if m.contains(ALT) => self.kill(cursor..self.word_end(), continuing),
            (Delete, m) if m.intersects(ALT | CTRL) => {
                self.kill(cursor..self.word_end(), continuing)
            }
            (Char('y'), CTRL) => self.yank(cursor, 0),
            (Char('y'), ALT) => match last {
                Some(LastCommand::Yank(i)) => {
                    self.yank(cursor - self.kills[i].len(), (i + 1) % self.kills.len())
                }
                _ => Action::Unchanged,
            },
            (Char('t'), CTRL) => self.transpose_chars(),
            (Char('t'), ALT) => self.transpose_words(),
            (Char(ch @ ('c' | 'u' | 'l')), ALT) => self.change_case(ch),
            // Unix terminals send 0x1f for Ctrl+_, which crossterm calls Ctrl+7.
            (Char('_' | '/' | '7'), m) if m.contains(CTRL) => self.undo(),
            (Char(ch), m) if !ch.is_control() && !m.intersects(CTRL | ALT) => {
                self.replace(cursor..cursor, ch.encode_utf8(&mut [0; 4]))
            }
            _ => Action::Unchanged,
        }
    }

    fn previous_char(&self, at: usize) -> usize {
        self.text.floor_char_boundary(at.saturating_sub(1))
    }

    fn next_char(&self) -> usize {
        self.text.ceil_char_boundary(self.cursor + 1)
    }

    fn word_start(&self, at: usize) -> usize {
        self.text[..at]
            .trim_end()
            .trim_end_matches(|c: char| !c.is_whitespace())
            .len()
    }

    fn word_end(&self) -> usize {
        let rest = self.text[self.cursor..]
            .trim_start()
            .trim_start_matches(|c: char| !c.is_whitespace());
        self.text.len() - rest.len()
    }

    fn move_to(&mut self, cursor: usize) -> Action {
        self.cursor = cursor;
        Action::Unchanged
    }

    fn replace(&mut self, range: Range<usize>, replacement: &str) -> Action {
        let end = range.start + replacement.len();
        if &self.text[range.clone()] == replacement {
            return self.move_to(end);
        }
        self.undo.push(Undo {
            range: range.start..end,
            removed: self.text[range.clone()].to_owned(),
            cursor: self.cursor,
        });
        self.text.replace_range(range, replacement);
        self.cursor = end;
        Action::Edited
    }

    fn undo(&mut self) -> Action {
        let Some(edit) = self.undo.pop() else {
            return Action::Unchanged;
        };
        self.text.replace_range(edit.range, &edit.removed);
        self.cursor = edit.cursor;
        Action::Edited
    }

    fn kill(&mut self, range: Range<usize>, continuing: bool) -> Action {
        if range.is_empty() {
            return Action::Unchanged;
        }
        let killed = &self.text[range.clone()];
        if continuing {
            // Backward kills extend the front of the same piece of text.
            if range.end == self.cursor {
                self.kills[0].insert_str(0, killed);
            } else {
                self.kills[0].push_str(killed);
            }
        } else {
            self.kills.push_front(killed.to_owned());
            self.kills.truncate(KILL_RING_SIZE);
        }
        self.last = Some(LastCommand::Kill);
        self.replace(range, "")
    }

    fn yank(&mut self, start: usize, index: usize) -> Action {
        let Some(text) = self.kills.get(index).cloned() else {
            return Action::Unchanged;
        };
        self.last = Some(LastCommand::Yank(index));
        self.replace(start..self.cursor, &text)
    }

    fn transpose_chars(&mut self) -> Action {
        if self.cursor == 0 {
            return Action::Unchanged;
        }
        let end = self.next_char();
        let middle = self.previous_char(end);
        let start = self.previous_char(middle);
        let swapped = format!("{}{}", &self.text[middle..end], &self.text[start..middle]);
        self.replace(start..end, &swapped)
    }

    fn transpose_words(&mut self) -> Action {
        let end = self.text[..self.word_end()].trim_end().len();
        let right = self.word_start(end);
        let left_end = self.text[..right].trim_end().len();
        if left_end == 0 {
            return Action::Unchanged;
        }
        let left = self.word_start(left_end);
        let swapped = format!(
            "{}{}{}",
            &self.text[right..end],
            &self.text[left_end..right],
            &self.text[left..left_end]
        );
        self.replace(left..end, &swapped)
    }

    fn change_case(&mut self, command: char) -> Action {
        let end = self.word_end();
        let word = self.text[self.cursor..end].trim_start();
        let changed = match command {
            'u' => word.to_uppercase(),
            'l' => word.to_lowercase(),
            _ => {
                let mut chars = word.chars();
                let Some(first) = chars.next() else {
                    return Action::Unchanged;
                };
                format!("{}{}", first.to_uppercase(), chars.as_str().to_lowercase())
            }
        };
        self.replace(end - word.len()..end, &changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctrl(ch: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
    }

    fn alt(ch: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(ch), KeyModifiers::ALT)
    }

    #[test]
    fn ctrl_k_kills_only_the_suffix_and_yanks_it_at_the_cursor() {
        for kill in [ctrl('k'), KeyCode::Char('\x0b').into()] {
            let mut p = Prompt::new("café🦀".into());
            assert_eq!(p.handle_key(kill), Action::Unchanged);
            p.handle_key(ctrl('b'));
            assert_eq!(p.handle_key(kill), Action::Edited);
            assert_eq!(p.split_at_cursor(), ("café", ""));
            assert_eq!(p.handle_key(kill), Action::Unchanged);
            p.handle_key(ctrl('a'));
            assert_eq!(p.handle_key(ctrl('y')), Action::Edited);
            assert_eq!(p.split_at_cursor(), ("🦀", "café"));
        }
    }

    #[test]
    fn consecutive_forward_and_backward_kills_preserve_order() {
        let mut p = Prompt::new("git  diff src/main.rs".into());
        p.handle_key(ctrl('w'));
        p.handle_key(alt('b'));
        p.handle_key(ctrl('k'));
        p.handle_key(ctrl('u'));
        p.handle_key(ctrl('y'));
        assert_eq!(p.split_at_cursor(), ("git  diff ", ""));
        p.handle_key(ctrl('a'));
        p.handle_key(alt('d'));
        p.handle_key(alt('d'));
        assert_eq!(p.text(), " ");
        p.handle_key(ctrl('y'));
        assert_eq!(p.split_at_cursor(), ("git  diff", " "));
        p.handle_key(ctrl('e'));
        p.handle_key(ctrl('w'));
        p.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::ALT));
        assert_eq!(p.text(), "");
        p.handle_key(ctrl('y'));
        assert_eq!(p.text(), "git  diff ");
    }

    #[test]
    fn alt_y_cycles_only_immediately_after_a_yank() {
        let mut p = Prompt::new("one two 🦀".into());
        assert_eq!(p.handle_key(ctrl('y')), Action::Unchanged);
        p.handle_key(ctrl('w'));
        p.handle_key(ctrl('b'));
        p.handle_key(ctrl('w'));
        p.handle_key(ctrl('y'));
        assert_eq!(p.split_at_cursor(), ("one two", " "));
        p.handle_key(alt('y'));
        assert_eq!(p.split_at_cursor(), ("one 🦀", " "));
        p.handle_key(alt('y'));
        assert_eq!(p.split_at_cursor(), ("one two", " "));
        p.handle_key(ctrl('p'));
        assert_eq!(p.handle_key(alt('y')), Action::Unchanged);
    }

    #[test]
    fn undo_restores_text_and_cursor_across_utf8_edits() {
        let mut p = Prompt::new("a🦀b".into());
        p.handle_key(ctrl('b'));
        p.handle_key(ctrl('h'));
        p.handle_key(ctrl('d'));
        p.handle_key(KeyCode::Char('é').into());
        assert_eq!(p.split_at_cursor(), ("aé", ""));
        p.handle_key(ctrl('7'));
        assert_eq!(p.split_at_cursor(), ("a", ""));
        p.handle_key(ctrl('_'));
        assert_eq!(p.split_at_cursor(), ("a", "b"));
        p.handle_key(KeyCode::Char('\x1f').into());
        assert_eq!(p.split_at_cursor(), ("a🦀", "b"));
        assert_eq!(p.handle_key(ctrl('/')), Action::Unchanged);
    }

    #[test]
    fn transpose_chars_at_start_middle_and_end() {
        let mut p = Prompt::new("a🦀b".into());
        p.handle_key(ctrl('a'));
        assert_eq!(p.handle_key(ctrl('t')), Action::Unchanged);
        p.handle_key(ctrl('f'));
        p.handle_key(ctrl('t'));
        assert_eq!(p.split_at_cursor(), ("🦀a", "b"));
        p.handle_key(ctrl('e'));
        p.handle_key(ctrl('t'));
        assert_eq!(p.split_at_cursor(), ("🦀ba", ""));
    }

    #[test]
    fn word_edits_preserve_spacing_and_follow_case_expansion() {
        let mut p = Prompt::new("straße  ÉCOLE hELLO".into());
        p.handle_key(ctrl('a'));
        p.handle_key(alt('u'));
        assert_eq!(p.split_at_cursor(), ("STRASSE", "  ÉCOLE hELLO"));
        p.handle_key(alt('l'));
        p.handle_key(alt('c'));
        assert_eq!(p.text(), "STRASSE  école Hello");
        p.handle_key(ctrl('a'));
        p.handle_key(alt('f'));
        p.handle_key(alt('t'));
        assert_eq!(p.split_at_cursor(), ("école  STRASSE", " Hello"));
    }

    #[test]
    fn navigation_and_cancel_are_separate_from_editing() {
        let mut p = Prompt::default();
        for key in [ctrl('p'), KeyCode::Up.into()] {
            assert_eq!(p.handle_key(key), Action::Up);
        }
        for key in [ctrl('n'), ctrl('j'), KeyCode::Down.into()] {
            assert_eq!(p.handle_key(key), Action::Down);
        }
        for key in [ctrl('g'), ctrl('c'), KeyCode::Esc.into()] {
            assert_eq!(p.handle_key(key), Action::Cancel);
        }
        assert_eq!(p.handle_key(KeyCode::Enter.into()), Action::Accept);
    }
}
