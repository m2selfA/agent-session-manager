use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextInput {
    value: String,
    cursor: usize,
}

impl TextInput {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_value(value: impl Into<String>) -> Self {
        let value = value.into();
        let cursor = value.len();
        Self { value, cursor }
    }

    pub fn as_str(&self) -> &str {
        &self.value
    }

    pub fn clear(&mut self) {
        self.value.clear();
        self.cursor = 0;
    }

    pub fn display_with_cursor(&self) -> String {
        let cursor = nearest_prev_char_boundary(&self.value, self.cursor.min(self.value.len()));
        let mut value = self.value.clone();
        value.insert(cursor, '|');
        value
    }

    pub fn edit(&mut self, key: KeyEvent) -> bool {
        self.normalize_cursor();

        if is_control_char(&key, 'a') || key.code == KeyCode::Home {
            self.cursor = 0;
            return true;
        }
        if is_control_char(&key, 'e') || key.code == KeyCode::End {
            self.cursor = self.value.len();
            return true;
        }
        if is_control_char(&key, 'b') || key.code == KeyCode::Left {
            self.cursor = prev_char_boundary(&self.value, self.cursor);
            return true;
        }
        if is_control_char(&key, 'f') || key.code == KeyCode::Right {
            self.cursor = next_char_boundary(&self.value, self.cursor);
            return true;
        }
        if is_control_char(&key, 'd') || key.code == KeyCode::Delete {
            self.delete_char();
            return true;
        }
        if is_control_char(&key, 'h') || key.code == KeyCode::Backspace {
            self.backspace();
            return true;
        }
        if is_control_char(&key, 'k') {
            self.value.truncate(self.cursor);
            return true;
        }
        if is_control_char(&key, 'u') {
            self.value.replace_range(..self.cursor, "");
            self.cursor = 0;
            return true;
        }
        if is_control_char(&key, 'w') {
            self.delete_previous_word();
            return true;
        }

        if let KeyCode::Char(value) = key.code
            && accepts_printable_char(&key)
        {
            self.value.insert(self.cursor, value);
            self.cursor += value.len_utf8();
            return true;
        }

        false
    }

    fn normalize_cursor(&mut self) {
        self.cursor = nearest_prev_char_boundary(&self.value, self.cursor.min(self.value.len()));
    }

    fn delete_char(&mut self) {
        if self.cursor >= self.value.len() {
            return;
        }
        let next = next_char_boundary(&self.value, self.cursor);
        self.value.replace_range(self.cursor..next, "");
    }

    fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prev = prev_char_boundary(&self.value, self.cursor);
        self.value.replace_range(prev..self.cursor, "");
        self.cursor = prev;
    }

    fn delete_previous_word(&mut self) {
        if self.cursor == 0 {
            return;
        }

        let mut start = self.cursor;
        while let Some((prev, ch)) = char_before(&self.value, start) {
            if !ch.is_whitespace() {
                break;
            }
            start = prev;
        }
        while let Some((prev, ch)) = char_before(&self.value, start) {
            if ch.is_whitespace() {
                break;
            }
            start = prev;
        }

        self.value.replace_range(start..self.cursor, "");
        self.cursor = start;
    }
}

pub fn is_cancel_key(key: &KeyEvent) -> bool {
    key.code == KeyCode::Esc || is_control_char(key, 'g')
}

pub fn is_next_list_key(key: &KeyEvent) -> bool {
    is_control_char(key, 'n') || key.code == KeyCode::Down || is_plain_char(key, 'j')
}

pub fn is_prev_list_key(key: &KeyEvent) -> bool {
    is_control_char(key, 'p') || key.code == KeyCode::Up || is_plain_char(key, 'k')
}

pub fn is_next_search_result_key(key: &KeyEvent) -> bool {
    is_control_char(key, 'n') || key.code == KeyCode::Down
}

pub fn is_prev_search_result_key(key: &KeyEvent) -> bool {
    is_control_char(key, 'p') || key.code == KeyCode::Up
}

pub fn is_next_field_key(key: &KeyEvent) -> bool {
    is_control_char(key, 'n') || key.code == KeyCode::Tab || key.code == KeyCode::Down
}

pub fn is_prev_field_key(key: &KeyEvent) -> bool {
    is_control_char(key, 'p') || key.code == KeyCode::BackTab || key.code == KeyCode::Up
}

pub fn is_details_page_down_key(key: &KeyEvent) -> bool {
    is_control_char(key, 'v') || key.code == KeyCode::PageDown
}

pub fn is_details_page_up_key(key: &KeyEvent) -> bool {
    is_alt_char(key, 'v') || key.code == KeyCode::PageUp
}

pub fn is_next_details_message_key(key: &KeyEvent) -> bool {
    is_alt_char(key, 'n')
}

pub fn is_prev_details_message_key(key: &KeyEvent) -> bool {
    is_alt_char(key, 'p')
}

pub fn is_plain_char(key: &KeyEvent, expected: char) -> bool {
    matches!(key.code, KeyCode::Char(value) if value == expected && accepts_printable_char(key))
}

pub fn is_control_char(key: &KeyEvent, expected: char) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(key.code, KeyCode::Char(value) if value.to_ascii_lowercase() == expected)
}

fn is_alt_char(key: &KeyEvent, expected: char) -> bool {
    key.modifiers.contains(KeyModifiers::ALT)
        && matches!(key.code, KeyCode::Char(value) if value.to_ascii_lowercase() == expected)
}

fn accepts_printable_char(key: &KeyEvent) -> bool {
    !key.modifiers.contains(KeyModifiers::CONTROL) && !key.modifiers.contains(KeyModifiers::ALT)
}

fn nearest_prev_char_boundary(value: &str, mut index: usize) -> usize {
    while index > 0 && !value.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn prev_char_boundary(value: &str, cursor: usize) -> usize {
    value[..cursor]
        .char_indices()
        .next_back()
        .map(|(index, _)| index)
        .unwrap_or(0)
}

fn next_char_boundary(value: &str, cursor: usize) -> usize {
    value
        .get(cursor..)
        .and_then(|tail| tail.chars().next())
        .map_or(cursor, |ch| cursor + ch.len_utf8())
}

fn char_before(value: &str, cursor: usize) -> Option<(usize, char)> {
    value[..cursor].char_indices().next_back()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(value: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(value), KeyModifiers::CONTROL)
    }

    fn alt(value: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(value), KeyModifiers::ALT)
    }

    #[test]
    fn emacs_movement_and_insertion_edit_at_cursor() {
        let mut input = TextInput::from_value("suffix");

        assert!(input.edit(ctrl('a')));
        assert!(input.edit(key(KeyCode::Char('p'))));
        assert!(input.edit(key(KeyCode::Char('r'))));
        assert!(input.edit(key(KeyCode::Char('e'))));

        assert_eq!(input.as_str(), "presuffix");
        assert_eq!(input.display_with_cursor(), "pre|suffix");

        assert!(input.edit(ctrl('e')));
        assert!(input.edit(ctrl('b')));
        assert!(input.edit(ctrl('f')));
        assert_eq!(input.display_with_cursor(), "presuffix|");
    }

    #[test]
    fn emacs_delete_keys_are_utf8_safe() {
        let mut input = TextInput::from_value("你好吗");

        assert!(input.edit(ctrl('b')));
        assert!(input.edit(key(KeyCode::Char('很'))));
        assert_eq!(input.as_str(), "你好很吗");

        assert!(input.edit(ctrl('h')));
        assert_eq!(input.as_str(), "你好吗");

        assert!(input.edit(ctrl('d')));
        assert_eq!(input.as_str(), "你好");
    }

    #[test]
    fn emacs_kill_commands_edit_expected_ranges() {
        let mut input = TextInput::from_value("alpha beta gamma");

        assert!(input.edit(ctrl('w')));
        assert_eq!(input.as_str(), "alpha beta ");

        assert!(input.edit(ctrl('u')));
        assert_eq!(input.as_str(), "");

        assert!(input.edit(key(KeyCode::Char('a'))));
        assert!(input.edit(key(KeyCode::Char('b'))));
        assert!(input.edit(key(KeyCode::Char('c'))));
        assert!(input.edit(ctrl('b')));
        assert!(input.edit(ctrl('k')));
        assert_eq!(input.as_str(), "ab");
    }

    #[test]
    fn key_predicates_keep_emacs_keys_primary_and_compatibility_keys_working() {
        assert!(is_cancel_key(&ctrl('g')));
        assert!(is_cancel_key(&key(KeyCode::Esc)));
        assert!(is_next_list_key(&ctrl('n')));
        assert!(is_next_list_key(&key(KeyCode::Down)));
        assert!(is_next_list_key(&key(KeyCode::Char('j'))));
        assert!(is_prev_list_key(&ctrl('p')));
        assert!(is_prev_list_key(&key(KeyCode::Up)));
        assert!(is_prev_list_key(&key(KeyCode::Char('k'))));
        assert!(is_next_search_result_key(&ctrl('n')));
        assert!(is_next_search_result_key(&key(KeyCode::Down)));
        assert!(!is_next_search_result_key(&key(KeyCode::Char('j'))));
        assert!(is_prev_search_result_key(&ctrl('p')));
        assert!(is_prev_search_result_key(&key(KeyCode::Up)));
        assert!(!is_prev_search_result_key(&key(KeyCode::Char('k'))));
        assert!(is_next_field_key(&ctrl('n')));
        assert!(is_next_field_key(&key(KeyCode::Tab)));
        assert!(is_prev_field_key(&ctrl('p')));
        assert!(is_prev_field_key(&key(KeyCode::BackTab)));
        assert!(is_details_page_down_key(&ctrl('v')));
        assert!(is_details_page_down_key(&key(KeyCode::PageDown)));
        assert!(is_details_page_up_key(&alt('v')));
        assert!(is_details_page_up_key(&key(KeyCode::PageUp)));
        assert!(is_next_details_message_key(&alt('n')));
        assert!(is_prev_details_message_key(&alt('p')));
        assert!(!is_plain_char(&ctrl('n'), 'n'));
    }
}
