//! Settling by rule the conflicts GitHub's own merge gives up on: which strategy merges each file,
//! the merge itself, and what it is reported as. No GitHub in here: `tree::Objects` is the one
//! seam, and `gh/conflict_io.rs` is what implements it.
use serde::{Deserialize, Serialize};

pub mod activity;
pub mod eligible;
pub mod guard;
pub mod memory;
pub mod report;
pub mod rules;
pub mod run;
pub mod strategy;
#[cfg(test)]
pub mod testing;
pub mod tree;

/// A character that changes how the text around it reads, breaks its line or cannot be seen: a
/// control character, any space that is not a plain one (a line or paragraph separator, a
/// no-break space), every format character of Unicode (category `Cf`: zero-width, bidirectional
/// controls, soft hyphen, Arabic and Syriac marks, interlinear annotations, the tag block) and the
/// fillers and variation selectors that draw nothing.
pub fn hidden(c: char) -> bool {
    c.is_control()
        || (c.is_whitespace() && c != ' ')
        || matches!(c,
            '\u{ad}' | '\u{34f}' | '\u{600}'..='\u{605}' | '\u{61c}' | '\u{6dd}' | '\u{70f}' | '\u{890}'..='\u{891}' | '\u{8e2}'
            | '\u{115f}' | '\u{1160}' | '\u{17b4}'..='\u{17b5}' | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{2800}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{ffa0}' | '\u{fff9}'..='\u{fffb}'
            | '\u{110bd}' | '\u{110cd}' | '\u{13430}'..='\u{1343f}' | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}' | '\u{e0000}'..='\u{e0fff}')
}

/// The longest a name is shown.
const SHOWN: usize = 160;

/// Text somebody else wrote (a file path, a key of a lockfile, a branch name, what GitHub said of
/// them) as one inline code span, for a comment, a check run or a terminal. The one function every
/// such text goes through: nothing an author chose is printed outside it. Inside the span a
/// `@name` notifies nobody and a tag is only text; a comment marker is written out (`<!--` and `-->`), so no name can be taken for the queue's own marker; a backtick cannot close it
/// (the fence is longer than any run of them inside); a newline, an escape sequence or a
/// right-to-left override is written out, so the text stays on its line and in its place.
pub fn code(s: &str) -> String {
    let mut text: String = s.chars().take(SHOWN).map(|c| if hidden(c) { format!("\\u{{{:x}}}", c as u32) } else { c.to_string() }).collect();
    if s.chars().count() > SHOWN {
        text.push('\u{2026}');
    }
    // The comment markers of the queue's own comments start with these: a name cannot spell one.
    let text = text.replace("<!--", "\\u{3c}!--").replace("-->", "--\\u{3e}");
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest + 1);
    let pad = if text.starts_with('`') || text.ends_with('`') { " " } else { "" };
    format!("{fence}{pad}{text}{pad}{fence}")
}

/// Words that may hold what somebody else wrote (what a file was left for, what GitHub answered):
/// control characters and overrides are written out, and nothing in it can quote, mention, link or
/// open a tag. Names themselves go through `code`.
pub fn text(s: &str) -> String {
    s.chars()
        .flat_map(|c| match c {
            '`' => vec!['\''],
            '@' => vec!['@', '\u{200b}'],
            '<' | '>' | '[' | ']' => vec![if c == '<' || c == '[' { '(' } else { ')' }],
            c if hidden(c) => format!("\\u{{{:x}}}", c as u32).chars().collect(),
            c => vec![c],
        })
        .collect()
}

/// Why a file both sides changed was left to a person, as a code a script can read.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "kebab-case")]
pub enum LeftCode {
    /// No rule covers the file and a line merge does not complete it.
    NoRule,
    /// Its rule says `manual`.
    Manual,
    /// Its strategy gave up: both sides changed the same thing.
    Declined,
    /// Deleted or renamed on one side, changed on the other.
    Deleted,
    Link,
    Submodule,
    Binary,
    TooLarge,
    /// More files than the caps allow.
    TooMany,
    Mode,
    /// A file on one side where the other has a folder of the same name: the merged tree could not hold both.
    Layout,
    /// Kept with another file of its package manager, which is left.
    Together,
    /// Settling it ran past the time the queue gives a file, or the files of one pull request in all.
    TooSlow,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Left {
    pub code: LeftCode,
    pub why: String,
}

/// Where a settled conflict lands.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "kebab-case")]
pub enum Lands {
    /// In the batch the queue builds: the resolution goes to the base branch with the batch.
    Batch,
    /// As a merge commit pushed into the pull request's branch.
    Push,
}

#[cfg(test)]
mod tests {
    use super::{code, text};

    #[test]
    fn exact_shown_length_name_is_not_ellipsized() {
        let rendered = code(&"x".repeat(160));
        assert!(!rendered.contains('\u{2026}'), "{rendered}");
    }

    #[test]
    fn what_an_author_chose_is_one_inert_code_span() {
        assert_eq!(code("src/a.rs"), "`src/a.rs`");
        // A backtick cannot close the span: the fence is longer than any run inside.
        assert_eq!(code("a`b"), "``a`b``");
        assert_eq!(code("`a`"), "`` `a` ``");
        assert_eq!(code("a``b`c"), "```a``b`c```");
        // A newline or another control character cannot start a line of its own (a heading, a
        // quote, the marker of a comment, a terminal escape): it is written out.
        let c = code("a\n# **Merge queue**\r\n<!-- ci-pool:conflicts -->\x1b[31m");
        assert!(!c.contains(['\n', '\r', '\x1b']), "{c:?}");
        assert!(c.starts_with('`') && c.ends_with('`') && c.contains("\\u{a}"), "{c:?}");
        // What reads as another person's name or as a tag is inside the span, where it is only text.
        assert_eq!(code("@owner/<img src=x>"), "`@owner/<img src=x>`");
        // A right-to-left override does not reorder the text around it.
        assert!(!code("a\u{202e}b").contains('\u{202e}'));
        // A very long name is cut.
        assert!(code(&"x".repeat(5000)).chars().count() < 300);
    }

    #[test]
    fn every_character_that_changes_or_hides_the_text_around_it_is_written_out() {
        // Line and paragraph separators, the Arabic letter mark, the soft hyphen, the Mongolian vowel
        // separator, the whole tag block, and the other format characters a person cannot see.
        let hidden = ['\u{61c}', '\u{2028}', '\u{2029}', '\u{ad}', '\u{180e}', '\u{e0000}', '\u{e0001}', '\u{e0041}', '\u{e007f}', '\u{e0100}', '\u{200b}', '\u{200e}', '\u{202a}', '\u{2064}', '\u{2066}', '\u{206f}', '\u{feff}', '\u{600}', '\u{6dd}', '\u{70f}', '\u{fff9}', '\u{34f}', '\u{3164}', '\u{a0}', '\u{3000}', '\u{85}', '\u{fe0f}', '\u{1d173}', '\u{13430}'];
        for c in hidden {
            let shown = code(&format!("a{c}b"));
            assert!(!shown.contains(c), "{:x} is drawn as it is: {shown:?}", c as u32);
            assert!(shown.contains(&format!("\\u{{{:x}}}", c as u32)), "{:x}: {shown:?}", c as u32);
            let said = text(&format!("a{c}b"));
            assert!(!said.contains(c), "{:x} is let through by text: {said:?}", c as u32);
        }
        // What is seen is left as it is.
        assert_eq!(code("src/\u{e9}\u{65e5}\u{672c} x.rs"), "`src/\u{e9}\u{65e5}\u{672c} x.rs`");
    }

    #[test]
    fn a_name_cannot_spell_the_marker_of_a_comment_of_the_queue() {
        use super::report::KEPT_MARK;
        for marker in [KEPT_MARK, crate::surface::REPORT_MARK] {
            let c = code(&format!("a/{marker}/b"));
            assert!(!c.contains(marker) && !c.contains("<!--") && !c.contains("-->"), "{c:?}");
            let t = text(&format!("a {marker} b"));
            assert!(!t.contains("<!--") && !t.contains("-->"), "{t:?}");
        }
        // A name made of the pieces of one, to be joined by what the text drops, does not make one either.
        assert!(!code("<!-\u{200b}- ci-pool:conflicts -->").contains("<!--"));
    }
}
