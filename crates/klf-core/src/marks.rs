//! 2.0.3, invisible direction marks (option, on by default, public version only): the keys
//! "/rtl" typed at the start of a word become the RIGHT-TO-LEFT MARK (U+200F), "/ltr" the
//! LEFT-TO-RIGHT MARK (U+200E). A Hebrew title or message that starts with an English word
//! ("Claude עובד") then lines up on the right in WhatsApp, Telegram, Gmail... (the "/rtl"
//! snippet of Mac users, asked for on 06/12).
//!
//! The KEYS are followed, not the letters: on the Hebrew layout the same keys give ".ראך" and
//! ".ךאר", so it works whatever the layout. Never in a terminal, a code editor, a password box or
//! a sensitive program (checked by the caller), and only at the start of a word (after a space, a
//! new line or a click): "site.com/rtl" or "C:/rtl" in a path are never touched.

pub const RLM: char = '\u{200F}';
pub const LRM: char = '\u{200E}';

/// Scan codes (set 1) of the keys / r t l on every keyboard (the position, not the letter).
pub const SC_SLASH: u32 = 0x35;
pub const SC_R: u32 = 0x13;
pub const SC_T: u32 = 0x14;
pub const SC_L: u32 = 0x26;
const RTL: [u32; 4] = [SC_SLASH, SC_R, SC_T, SC_L];
const LTR: [u32; 4] = [SC_SLASH, SC_L, SC_T, SC_R];
/// how many characters the caller erases before typing the mark
pub const TYPED_CHARS: usize = 4;

/// (relecture Fable) What these keys must have typed on the current layout: "/rtl" "/ltr" on a
/// Latin layout where they are those keys, ".ראך" ".ךאר" on the Hebrew layout. Elsewhere (AZERTY
/// "!rtl", QWERTZ "-rtl", or a layout that could not be read) nothing is replaced.
pub fn typed_ok(typed: &str) -> bool {
    matches!(typed, "/rtl" | "/ltr" | ".ראך" | ".ךאר")
}

/// Where the next key is: at the start of a word (after a space, Enter, Tab typed), at an
/// unknown place (after a click, in a window just entered), or inside a word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Start {
    Word,
    Unknown,
    Inside,
}

/// Follows the keys typed. `boundary` (space, Enter, Tab, a click, another field) makes the next
/// key the start of a word; any other key that does not continue "/rtl" or "/ltr" ends it.
#[derive(Debug)]
pub struct MarkSeq {
    keys: Vec<u32>,
    start: Start,
    sure: bool,
}

impl Default for MarkSeq {
    fn default() -> Self {
        // the very first key: the place of the caret is not known
        MarkSeq { keys: Vec::new(), start: Start::Unknown, sure: false }
    }
}

impl MarkSeq {
    /// A space, Enter or Tab typed: the next key starts a word.
    pub fn boundary(&mut self) {
        self.keys.clear();
        self.start = Start::Word;
    }

    /// (relecture Fable) A click or another window: the caret may be anywhere ("site.com|"), so
    /// a mark started here is made only where the text before the caret can be read (`sure`).
    pub fn unknown(&mut self) {
        self.keys.clear();
        self.start = Start::Unknown;
    }

    /// True when the last mark given by `key` started after a space, Enter or Tab typed; false
    /// after a click or in a window just entered (the caller then checks the text before it).
    pub fn sure(&self) -> bool {
        self.sure
    }

    /// Something that makes the place of the caret unknown in the middle of a word (Backspace,
    /// a shortcut with Ctrl/Alt, Shift with the slash...): no mark until the next boundary.
    pub fn interrupt(&mut self) {
        self.keys.clear();
        self.start = Start::Inside;
    }

    /// One key typed without Ctrl/Alt/Win/Shift (scan code). Some(mark) when "/rtl" or "/ltr"
    /// has just been completed (the caller erases the 4 characters and types the mark).
    pub fn key(&mut self, sc: u32) -> Option<char> {
        if self.keys.is_empty() {
            if sc == SC_SLASH && self.start != Start::Inside {
                self.keys.push(sc);
                self.sure = self.start == Start::Word;
            }
            self.start = Start::Inside;
            return None;
        }
        self.keys.push(sc);
        let n = self.keys.len();
        let rtl = RTL[..n] == self.keys[..];
        let ltr = LTR[..n] == self.keys[..];
        if !rtl && !ltr {
            self.keys.clear();
            return None;
        }
        if n == TYPED_CHARS {
            self.keys.clear();
            return Some(if rtl { RLM } else { LRM });
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(m: &mut MarkSeq, keys: &[u32]) -> Option<char> {
        let mut last = None;
        for &k in keys {
            last = m.key(k);
        }
        last
    }

    #[test]
    fn rtl_and_ltr_at_the_start_of_a_word() {
        let mut m = MarkSeq::default();
        assert_eq!(run(&mut m, &RTL), Some(RLM));
        assert!(!m.sure(), "first key: place unknown, to be checked");
        m.boundary();
        assert_eq!(run(&mut m, &LTR), Some(LRM));
        assert!(m.sure(), "after a space typed");
        m.unknown();
        assert_eq!(run(&mut m, &RTL), Some(RLM));
        assert!(!m.sure(), "after a click: to be checked");
        m.boundary();
        assert_eq!(run(&mut m, &LTR), Some(LRM));
        // right after a mark, another one needs a new word start
        assert_eq!(run(&mut m, &RTL), None);
    }

    #[test]
    fn never_inside_a_word_or_a_path() {
        let mut m = MarkSeq::default();
        // "a/rtl": the slash is not at a word start
        assert_eq!(run(&mut m, &[0x1E, SC_SLASH, SC_R, SC_T, SC_L]), None);
        m.interrupt();
        assert_eq!(run(&mut m, &RTL), None, "after Backspace or a shortcut: unknown place");
        m.boundary();
        // "/rt" then another key: nothing, and the next "/rtl" in the same word is not a start
        assert_eq!(run(&mut m, &[SC_SLASH, SC_R, SC_T, 0x1E]), None);
        assert_eq!(run(&mut m, &RTL), None);
        m.boundary();
        assert_eq!(run(&mut m, &[SC_SLASH, SC_SLASH, SC_R, SC_T, SC_L]), None, "//rtl (a URL) is not the shortcut");
    }

    #[test]
    fn only_what_these_keys_type_on_latin_and_hebrew_layouts() {
        assert!(typed_ok("/rtl") && typed_ok("/ltr") && typed_ok(".ראך") && typed_ok(".ךאר"));
        assert!(!typed_ok("!rtl"), "AZERTY: the key is \"!\"");
        assert!(!typed_ok("-rtl") && !typed_ok("") && !typed_ok("/rt"));
    }
}
