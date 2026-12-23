//! Editable input buffer (byte-indexed cursor, display-width aware) and
//! bounded, persistent submission history. No terminal I/O.

use std::path::{Path, PathBuf};

use super::width::{clusters, width as columns};

pub const HISTORY_MAX: usize = 500;

#[derive(Debug, Default, Clone, PartialEq)]
pub struct InputBuffer {
    text: String,
    /// Byte offset, always on a char boundary.
    cursor: usize,
}

impl InputBuffer {
    pub fn text(&self) -> &str {
        &self.text
    }
    pub fn cursor(&self) -> usize {
        self.cursor
    }
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }
    pub fn set(&mut self, s: &str) {
        self.text = s.to_string();
        self.cursor = self.text.len();
    }
    /// Replace the text and place the cursor (clamped to a char boundary).
    pub fn set_with_cursor(&mut self, s: &str, cursor: usize) {
        self.text = s.to_string();
        let mut c = cursor.min(self.text.len());
        while !self.text.is_char_boundary(c) {
            c -= 1;
        }
        self.cursor = c;
    }
    pub fn insert_char(&mut self, c: char) {
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }
    pub fn insert_str(&mut self, s: &str) {
        self.text.insert_str(self.cursor, s);
        self.cursor += s.len();
    }
    pub fn at_end(&self) -> bool {
        self.cursor == self.text.len()
    }
    pub fn backspace(&mut self) {
        if let Some(c) = self.text[..self.cursor].chars().next_back() {
            self.cursor -= c.len_utf8();
            self.text.remove(self.cursor);
        }
    }
    pub fn delete(&mut self) {
        if self.cursor < self.text.len() {
            self.text.remove(self.cursor);
        }
    }
    pub fn left(&mut self) {
        if let Some(c) = self.text[..self.cursor].chars().next_back() {
            self.cursor -= c.len_utf8();
        }
    }
    pub fn right(&mut self) {
        if let Some(c) = self.text[self.cursor..].chars().next() {
            self.cursor += c.len_utf8();
        }
    }
    fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }
    fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |i| self.cursor + i)
    }
    pub fn home(&mut self) {
        self.cursor = self.line_start();
    }
    pub fn end(&mut self) {
        self.cursor = self.line_end();
    }
    /// Ctrl-U: delete from the start of the current line to the cursor.
    pub fn kill_to_start(&mut self) {
        let s = self.line_start();
        self.text.replace_range(s..self.cursor, "");
        self.cursor = s;
    }
    /// Ctrl-K: delete from the cursor to the end of the current line
    /// (or the newline itself when already at the end of a line).
    pub fn kill_to_end(&mut self) {
        let e = self.line_end();
        if e == self.cursor {
            self.delete();
        } else {
            self.text.replace_range(self.cursor..e, "");
        }
    }
    fn word_start(&self) -> usize {
        let before = &self.text[..self.cursor];
        let trimmed = before.trim_end_matches(char::is_whitespace);
        trimmed.rfind(char::is_whitespace).map_or(0, |i| {
            i + trimmed[i..].chars().next().map_or(1, |c| c.len_utf8())
        })
    }
    fn word_end(&self) -> usize {
        let after = &self.text[self.cursor..];
        let skipped = after.len() - after.trim_start_matches(char::is_whitespace).len();
        let rest = &after[skipped..];
        let w = rest.find(char::is_whitespace).unwrap_or(rest.len());
        self.cursor + skipped + w
    }
    /// Ctrl-W / Alt-Backspace.
    pub fn delete_word(&mut self) {
        let s = self.word_start();
        self.text.replace_range(s..self.cursor, "");
        self.cursor = s;
    }
    pub fn word_left(&mut self) {
        self.cursor = self.word_start();
    }
    pub fn word_right(&mut self) {
        self.cursor = self.word_end();
    }

    pub fn row_count(&self) -> usize {
        self.text.split('\n').count()
    }
    pub fn on_first_line(&self) -> bool {
        !self.text[..self.cursor].contains('\n')
    }
    pub fn on_last_line(&self) -> bool {
        !self.text[self.cursor..].contains('\n')
    }
    fn col_width(&self) -> usize {
        columns(&self.text[self.line_start()..self.cursor])
    }
    fn byte_at_col(line: &str, col: usize) -> usize {
        super::width::prefix(line, col).0.len()
    }
    /// Move to the previous logical line keeping the display column.
    pub fn up(&mut self) -> bool {
        if self.on_first_line() {
            return false;
        }
        let col = self.col_width();
        let prev_end = self.line_start() - 1;
        let prev_start = self.text[..prev_end].rfind('\n').map_or(0, |i| i + 1);
        self.cursor = prev_start + Self::byte_at_col(&self.text[prev_start..prev_end], col);
        true
    }
    pub fn down(&mut self) -> bool {
        if self.on_last_line() {
            return false;
        }
        let col = self.col_width();
        let next_start = self.line_end() + 1;
        let next_end = self.text[next_start..]
            .find('\n')
            .map_or(self.text.len(), |i| next_start + i);
        self.cursor = next_start + Self::byte_at_col(&self.text[next_start..next_end], col);
        true
    }
}

/// Visual layout of the input at `width` columns: hard-wrapped rows plus the
/// cursor (row, col). Wide characters never straddle a row boundary.
pub fn layout_input(text: &str, cursor: usize, width: usize) -> (Vec<String>, (usize, usize)) {
    let width = width.max(2);
    let mut rows: Vec<String> = Vec::new();
    let mut pos = (0, 0);
    let mut base = 0;
    for line in text.split('\n') {
        let mut cur = String::new();
        let mut w = 0;
        let mut row = rows.len();
        let mut placed = false;
        let mut i = 0;
        for (g, gw) in clusters(line) {
            if w + gw > width && w > 0 {
                rows.push(std::mem::take(&mut cur));
                row += 1;
                w = 0;
            }
            // A cursor inside a cluster is shown where the cluster starts.
            if (base + i..base + i + g.len()).contains(&cursor) {
                pos = (row, w);
                placed = true;
            }
            cur.push_str(g);
            i += g.len();
            w += gw;
        }
        if !placed && base + line.len() == cursor {
            if w >= width {
                rows.push(std::mem::take(&mut cur));
                row += 1;
                w = 0;
            }
            pos = (row, w);
        }
        rows.push(cur);
        base += line.len() + 1;
    }
    (rows, pos)
}

/// Submission history with Up/Down recall; the unsent draft is preserved.
#[derive(Debug, Default, Clone)]
pub struct History {
    entries: Vec<String>,
    /// Index into `entries` while browsing.
    idx: Option<usize>,
    draft: String,
}

impl History {
    pub fn from_entries(mut entries: Vec<String>) -> Self {
        let n = entries.len().saturating_sub(HISTORY_MAX);
        entries.drain(..n);
        Self {
            entries,
            idx: None,
            draft: String::new(),
        }
    }
    pub fn entries(&self) -> &[String] {
        &self.entries
    }
    pub fn browsing(&self) -> bool {
        self.idx.is_some()
    }
    pub fn push(&mut self, s: &str) {
        self.idx = None;
        if !should_record(s) || self.entries.last().is_some_and(|l| l == s) {
            return;
        }
        self.entries.push(s.to_string());
        let n = self.entries.len().saturating_sub(HISTORY_MAX);
        self.entries.drain(..n);
    }
    /// Older entry; `current` is stashed as the draft on the first step.
    pub fn prev(&mut self, current: &str) -> Option<&str> {
        let i = match self.idx {
            None if self.entries.is_empty() => return None,
            None => {
                self.draft = current.to_string();
                self.entries.len() - 1
            }
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.idx = Some(i);
        Some(&self.entries[i])
    }
    pub fn newer(&mut self) -> Option<&str> {
        match self.idx? {
            i if i + 1 < self.entries.len() => {
                self.idx = Some(i + 1);
                Some(&self.entries[i + 1])
            }
            _ => {
                self.idx = None;
                Some(&self.draft)
            }
        }
    }
    /// Leave browsing after an edit: the unsent draft becomes the newest entry, so Up still
    /// reaches it (slash commands and secret-looking text are not recorded).
    pub fn keep_draft(&mut self) {
        let draft = std::mem::take(&mut self.draft);
        self.push(&draft);
    }
}

/// Slash commands and anything that looks like a credential are never stored.
pub fn should_record(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() || t.starts_with('/') {
        return false;
    }
    !looks_like_secret(t)
}

/// A credential-shaped word or an assignment that names one. Matches whole words: `task-runner`
/// and `risk-free` are not keys, `ghp_...`, `AKIA...`, `xoxb-...`, `password=...` are.
fn looks_like_secret(s: &str) -> bool {
    let lower = s.to_lowercase();
    const NAMES: [&str; 10] = [
        "bearer ",
        "authorization:",
        "api_key",
        "apikey",
        "api-key",
        "password=",
        "passwd=",
        "secret=",
        "token=",
        "private key",
    ];
    if NAMES.iter().any(|k| lower.contains(k)) {
        return true;
    }
    s.split(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '=' | ':' | ','))
        .any(|w| {
            let wl = w.to_lowercase();
            wl.starts_with("sk-")
                || wl.starts_with("ghp_")
                || wl.starts_with("gho_")
                || wl.starts_with("github_pat_")
                || wl.starts_with("glpat-")
                || (wl.starts_with("xox") && w.len() > 10)
                || (w.starts_with("AKIA") && w.len() >= 16)
                || (w.starts_with("eyJ") && w.len() >= 30)
        })
}

pub fn history_path() -> Option<PathBuf> {
    crate::onboarding::config::config_dir().map(|d| d.join("tui-history.jsonl"))
}

/// One JSON string per line, so multi-line entries survive.
pub fn load_history(path: &Path) -> Vec<String> {
    let Ok(s) = std::fs::read_to_string(path) else {
        return vec![];
    };
    let mut v: Vec<String> = s
        .lines()
        .filter_map(|l| serde_json::from_str::<String>(l).ok())
        .collect();
    let n = v.len().saturating_sub(HISTORY_MAX);
    v.drain(..n);
    v
}

pub fn append_history(path: &Path, entry: &str) {
    if !should_record(entry) {
        return;
    }
    let mut v = load_history(path);
    if v.last().is_some_and(|l| l == entry) {
        return;
    }
    v.push(entry.to_string());
    let n = v.len().saturating_sub(HISTORY_MAX);
    let out: String = v[n..]
        .iter()
        .map(|e| format!("{}\n", serde_json::to_string(e).unwrap_or_default()))
        .collect();
    // Replaced in one step and readable by the owner only: a crash cannot leave a half-written
    // history, and it holds what the user typed.
    let _ = crate::onboarding::config::write_atomic(path, out.as_bytes(), true);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_are_not_recorded_but_ordinary_words_with_sk_are() {
        for secret in [
            "export GITHUB_TOKEN=ghp_abcdefghijklmnopqrstuvwx",
            "aws key AKIAIOSFODNN7EXAMPLE",
            "curl -H 'Authorization: Basic dXNlcjpwYXNz' x",
            "password=hunter2",
            "use sk-abcdefghij1234 for it",
            "slack xoxb-1234567890-abc",
        ] {
            assert!(!should_record(secret), "{secret}");
        }
        for fine in [
            "fix the task-runner",
            "is risk-free ok",
            "disk-usage report",
        ] {
            assert!(should_record(fine), "{fine}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_history_file_is_written_whole_and_private() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("h.jsonl");
        std::fs::write(&p, "").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        append_history(&p, "first");
        append_history(&p, "second");
        assert_eq!(
            load_history(&p),
            vec!["first".to_string(), "second".to_string()]
        );
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let names: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");
    }

    fn buf(s: &str) -> InputBuffer {
        let mut b = InputBuffer::default();
        b.insert_str(s);
        b
    }

    #[test]
    fn edit_at_cursor() {
        let mut b = buf("hello");
        b.left();
        b.left();
        b.insert_char('X');
        assert_eq!(b.text(), "helXlo");
        b.backspace();
        b.delete();
        assert_eq!(b.text(), "helo");
        b.home();
        assert_eq!(b.cursor(), 0);
        b.end();
        assert!(b.at_end());
    }

    #[test]
    fn utf8_safe() {
        let mut b = buf("你好a");
        b.left();
        b.left();
        assert_eq!(b.cursor(), 3);
        b.backspace();
        assert_eq!(b.text(), "好a");
        b.right();
        b.delete();
        assert_eq!(b.text(), "好");
    }

    #[test]
    fn kills_and_words() {
        let mut b = buf("foo bar baz");
        b.delete_word();
        assert_eq!(b.text(), "foo bar ");
        b.delete_word();
        assert_eq!(b.text(), "foo ");
        let mut b = buf("one two");
        b.home();
        for _ in 0..3 {
            b.right();
        }
        b.kill_to_end();
        assert_eq!(b.text(), "one");
        let mut b = buf("one two");
        b.kill_to_start();
        assert_eq!(b.text(), "");
        let mut b = buf("a b c");
        b.word_left();
        assert_eq!(b.cursor(), 4);
        b.word_left();
        assert_eq!(b.cursor(), 2);
        b.word_right();
        assert_eq!(b.cursor(), 3);
    }

    #[test]
    fn multiline_motion() {
        let mut b = buf("ab\ncdef\ng");
        assert!(b.on_last_line());
        assert!(b.up());
        assert_eq!(b.cursor(), "ab\ncdef".len().min(b.cursor()));
        b.end();
        assert!(b.up());
        b.end();
        assert_eq!(b.cursor(), 2);
        assert!(!b.up());
        assert!(b.down());
        b.home();
        b.kill_to_start();
        assert_eq!(b.text(), "ab\ncdef\ng");
    }

    #[test]
    fn column_uses_display_width() {
        let mut b = buf("你好\nabcd");
        assert!(b.up());
        assert_eq!(b.cursor(), "你好".len());
    }

    #[test]
    fn layout_wraps_and_places_cursor() {
        let (rows, pos) = layout_input("abcdef", 6, 4);
        assert_eq!(rows, vec!["abcd", "ef"]);
        assert_eq!(pos, (1, 2));
        let (rows, pos) = layout_input("abcd", 4, 4);
        assert_eq!(rows, vec!["abcd", ""]);
        assert_eq!(pos, (1, 0));
        let (_, pos) = layout_input("你好", 3, 8);
        assert_eq!(pos, (0, 2));
        let (rows, pos) = layout_input("a\nbc", 3, 8);
        assert_eq!(rows, vec!["a", "bc"]);
        assert_eq!(pos, (1, 1));
        let (rows, _) = layout_input("abc你", 5, 4);
        assert_eq!(rows, vec!["abc", "你"]);
    }

    #[test]
    fn history_recall_keeps_draft() {
        let mut h = History::from_entries(vec![]);
        assert!(h.prev("x").is_none());
        h.push("one");
        h.push("two");
        h.push("two");
        assert_eq!(h.entries().len(), 2);
        assert_eq!(h.prev("draft"), Some("two"));
        assert_eq!(h.prev("two"), Some("one"));
        assert_eq!(h.prev("one"), Some("one"));
        assert_eq!(h.newer(), Some("two"));
        assert_eq!(h.newer(), Some("draft"));
        assert!(h.newer().is_none());
    }

    #[test]
    fn history_filters_and_bounds() {
        let mut h = History::default();
        h.push("/provider");
        h.push("my key is sk-abc");
        assert!(h.entries().is_empty());
        for i in 0..(HISTORY_MAX + 20) {
            h.push(&format!("m{i}"));
        }
        assert_eq!(h.entries().len(), HISTORY_MAX);
        assert_eq!(h.entries()[0], "m20");
    }

    #[test]
    fn history_persists() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sub/h.jsonl");
        append_history(&p, "hello\nworld");
        append_history(&p, "/secret");
        append_history(&p, "second");
        assert_eq!(load_history(&p), vec!["hello\nworld", "second"]);
        for i in 0..(HISTORY_MAX + 5) {
            append_history(&p, &format!("n{i}"));
        }
        let v = load_history(&p);
        assert_eq!(v.len(), HISTORY_MAX);
        assert_eq!(v.last().unwrap(), &format!("n{}", HISTORY_MAX + 4));
    }

    /// Random editing with multi-byte, wide, combining and zero-width characters: the cursor stays
    /// on a char boundary, nothing panics, and the layout always places the cursor inside it.
    #[test]
    fn random_edits_never_panic_or_split_a_character() {
        const CHARS: &[char] = &[
            'a', 'Z', ' ', '\n', '\t', 'é', 'ß', '中', '文', '😀', '👨', '\u{200d}', '\u{0301}',
            '\u{feff}', '\u{202e}', 'ｱ', '\0',
        ];
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..200 {
            let mut b = InputBuffer::default();
            for step in 0..120 {
                let r = next();
                match r % 17 {
                    0..=4 => b.insert_char(CHARS[(next() % CHARS.len() as u64) as usize]),
                    5 => b.insert_str("héllo 中文 😀\nnext"),
                    6 => b.backspace(),
                    7 => b.delete(),
                    8 => b.left(),
                    9 => b.right(),
                    10 => b.home(),
                    11 => b.end(),
                    12 => b.word_left(),
                    13 => b.word_right(),
                    14 => b.delete_word(),
                    15 => {
                        let _ = if r % 2 == 0 { b.up() } else { b.down() };
                    }
                    _ => {
                        if next() % 4 == 0 {
                            b.kill_to_end();
                        } else if next() % 4 == 1 {
                            b.kill_to_start();
                        } else {
                            let c = (next() % 40) as usize;
                            let t = b.text().to_string();
                            b.set_with_cursor(&t, c);
                        }
                    }
                }
                let ctx = format!(
                    "round {round} step {step} text {:?} cursor {}",
                    b.text(),
                    b.cursor()
                );
                assert!(b.cursor() <= b.text().len(), "{ctx}");
                assert!(b.text().is_char_boundary(b.cursor()), "{ctx}");
                for width in [1usize, 2, 3, 5, 8, 20] {
                    let (rows, (row, col)) = layout_input(b.text(), b.cursor(), width);
                    assert!(
                        row < rows.len().max(1),
                        "{ctx} width {width}: row {row} of {}",
                        rows.len()
                    );
                    assert!(col <= width.max(2), "{ctx} width {width}: col {col}");
                }
            }
        }
    }

    #[test]
    fn the_cursor_counts_emoji_clusters_as_drawn() {
        let text = "⚠️ab";
        let (_, pos) = layout_input(text, text.len(), 8);
        assert_eq!(pos, (0, 4));
        // between the sign and its selector: where the cluster starts
        assert_eq!(layout_input(text, "⚠".len(), 8).1, (0, 0));
        let (rows, pos) = layout_input("abc⚠️", "abc⚠️".len(), 4);
        assert_eq!(rows, vec!["abc", "⚠️"]);
        assert_eq!(pos, (1, 2));
        let mut b = buf("⚠️x\nabcd");
        b.home();
        b.right();
        b.right();
        assert!(b.up());
        assert_eq!(b.cursor(), "⚠️".len());
    }
}
