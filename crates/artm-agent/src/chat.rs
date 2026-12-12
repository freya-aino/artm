//! The transcript: what happened, in the order it happened, as lines.
//!
//! This is the harness's interface, and the first thing to say about it is what
//! it is not. It is **not a terminal**. The agent's shell lives in a sandbox
//! and its output is budgeted before the model ever sees it ([`artm_shell`]'s
//! `Budget`); what arrives here is that same budgeted text, elided again for a
//! reader, with the elision marked rather than silent. A chat that pretended to
//! be a terminal would be a worse terminal than the one in the next pane, and
//! it would lose the one thing a chat is for: a record of a conversation you
//! can read from the top.
//!
//! Three rules hold the rendering together:
//!
//! - **Every line says who it came from**, in one column. A transcript where
//!   the model's prose and the shell's output look alike is a transcript you
//!   have to parse, and the person reading it is usually reading it in a hurry
//!   because something is waiting on them.
//! - **Elision is visible and counted.** `… 41 lines elided` is a fact; silently
//!   showing the first ten lines of a test run is a lie about what happened.
//! - **Text from a shell is sanitised before it is stored.** A command's output
//!   is arbitrary bytes from a program artm did not write, and a transcript that
//!   stored `\x1b[2J` would hand the terminal to whatever the agent happened to
//!   `cat`. Control characters are dropped rather than escaped, because there is
//!   no legitimate reason for one to be in a line of a transcript.

/// One thing that happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// What the person typed.
    You { text: String },
    /// The model's own prose — `TurnDecision::narration`, which is written for
    /// display and parsed by nothing.
    Said { text: String },
    /// A command, and what the model was shown afterwards.
    Ran { command: String, outcome: String, failed: bool },
    /// The model called `ask_user`. The run is waiting on a person.
    Asked { question: String },
    /// The model called `finish`. Not terminal: an answer puts the run back to
    /// work.
    Done { summary: String },
    /// artm stopped the run, with the reason it stopped it.
    Stopped { reason: String },
    /// artm's own voice: a worktree made, a sandbox refused, a limit reached.
    /// Marked as artm's so it cannot be mistaken for the agent's.
    Note { text: String },
}

impl Entry {
    /// The one-column marker this entry's first line carries.
    #[must_use]
    pub const fn marker(&self) -> char {
        match self {
            Self::You { .. } => '»',
            Self::Said { .. } => '·',
            Self::Ran { .. } => '$',
            Self::Asked { .. } => '?',
            Self::Done { .. } => '✓',
            Self::Stopped { .. } => '✗',
            Self::Note { .. } => '~',
        }
    }

    /// Whether this entry is the kind a reader must not miss.
    #[must_use]
    pub const fn wants_attention(&self) -> bool {
        matches!(self, Self::Asked { .. } | Self::Stopped { .. })
    }
}

/// How many lines of a command's output are kept at each end.
///
/// Head and tail rather than head alone, and weighted to the tail: what went
/// wrong is nearly always at the end of the output, and what was being
/// attempted is at the start. The same shape `artm_shell`'s budget uses on the
/// way to the model, for the same reason.
pub const HEAD_LINES: usize = 8;
/// See [`HEAD_LINES`].
pub const TAIL_LINES: usize = 16;

/// The transcript.
#[derive(Debug, Default, Clone)]
pub struct Chat {
    entries: Vec<Entry>,
}

impl Chat {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, entry: Entry) {
        self.entries.push(entry);
    }

    #[must_use]
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The last entry, which is what a status row describes.
    #[must_use]
    pub fn last(&self) -> Option<&Entry> {
        self.entries.last()
    }

    /// The whole transcript, wrapped to `width`.
    ///
    /// Every entry is separated by a blank line, which costs a row per entry
    /// and buys the only thing that makes a wall of text readable at a glance.
    #[must_use]
    pub fn lines(&self, width: u16) -> Vec<String> {
        let mut out = Vec::new();
        for (i, entry) in self.entries.iter().enumerate() {
            if i > 0 {
                out.push(String::new());
            }
            out.extend(render(entry, width));
        }
        out
    }
}

/// One entry as lines.
fn render(entry: &Entry, width: u16) -> Vec<String> {
    let marker = entry.marker();
    match entry {
        Entry::You { text }
        | Entry::Said { text }
        | Entry::Note { text }
        | Entry::Asked { question: text }
        | Entry::Done { summary: text }
        | Entry::Stopped { reason: text } => marked(marker, text, width),
        Entry::Ran { command, outcome, failed } => {
            let mut lines = marked(marker, command, width);
            if *failed {
                // Said once, where the eye already is, rather than left for the
                // reader to infer from an exit status buried in the output.
                lines.extend(marked(' ', "(failed)", width));
            }
            lines.extend(output_lines(outcome, width));
            lines
        }
    }
}

/// A marker, a space, and wrapped text indented under it.
fn marked(marker: char, text: &str, width: u16) -> Vec<String> {
    let indent = 2;
    let body = usize::from(width).saturating_sub(indent).max(1);
    let mut out = Vec::new();
    for (i, para) in sanitize(text).lines().enumerate() {
        for (j, line) in wrap(para, body).into_iter().enumerate() {
            let lead = if i == 0 && j == 0 { marker } else { ' ' };
            out.push(format!("{lead} {line}"));
        }
    }
    if out.is_empty() {
        out.push(format!("{marker} "));
    }
    out
}

/// A command's output, elided in the middle and indented under its command.
fn output_lines(outcome: &str, width: u16) -> Vec<String> {
    let indent = 4;
    let body = usize::from(width).saturating_sub(indent).max(1);
    let clean = sanitize(outcome);
    let all: Vec<&str> = clean.lines().collect();
    let mut out = Vec::new();
    let push = |text: &str, out: &mut Vec<String>| {
        for line in wrap(text, body) {
            out.push(format!("    {line}"));
        }
    };
    if all.len() <= HEAD_LINES + TAIL_LINES + 1 {
        for line in &all {
            push(line, &mut out);
        }
        return out;
    }
    for line in &all[..HEAD_LINES] {
        push(line, &mut out);
    }
    let elided = all.len() - HEAD_LINES - TAIL_LINES;
    out.push(format!("    … {elided} lines elided"));
    for line in &all[all.len() - TAIL_LINES..] {
        push(line, &mut out);
    }
    out
}

/// Strip what must not reach the terminal, and expand tabs.
///
/// Newlines survive, because they are the structure. Everything else in the
/// control range goes: a transcript is text artm composes, and a byte that
/// steers an emulator is not text.
fn sanitize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' => out.push('\n'),
            '\t' => out.push_str("    "),
            '\r' => {}
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Wrap one paragraph to `width` columns, breaking on spaces.
///
/// A word longer than the whole width is split, because the alternative is a
/// line that runs off the pane — and a path or a hash is exactly the sort of
/// unbreakable word a transcript is full of. Width is counted in characters,
/// not display columns: artm-grid owns the double-width question, and
/// over-wrapping is the safe direction.
fn wrap(text: &str, width: usize) -> Vec<String> {
    if text.is_empty() {
        return vec![String::new()];
    }
    let mut out = Vec::new();
    let mut line = String::new();
    let mut len = 0;
    for word in text.split(' ') {
        let wlen = word.chars().count();
        if len > 0 && len + 1 + wlen > width {
            out.push(std::mem::take(&mut line));
            len = 0;
        }
        if wlen > width {
            // Hard-split a word nothing could fit.
            let mut rest = word;
            while rest.chars().count() > width {
                let head: String = rest.chars().take(width).collect();
                let eaten = head.len();
                if len > 0 {
                    out.push(std::mem::take(&mut line));
                    len = 0;
                }
                out.push(head);
                rest = &rest[eaten..];
            }
            line = rest.to_owned();
            len = line.chars().count();
            continue;
        }
        if len > 0 {
            line.push(' ');
            len += 1;
        }
        line.push_str(word);
        len += wlen;
    }
    if !line.is_empty() || out.is_empty() {
        out.push(line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat() -> Chat {
        let mut c = Chat::new();
        c.push(Entry::Note { text: "worktree /tmp/wt on artm/fix-1".to_owned() });
        c.push(Entry::You { text: "fix the build".to_owned() });
        c.push(Entry::Said { text: "Running the tests.".to_owned() });
        c.push(Entry::Ran {
            command: "cargo test".to_owned(),
            outcome: "[exit 0 after 12s]\ntest result: ok. 1355 passed".to_owned(),
            failed: false,
        });
        c.push(Entry::Asked { question: "May I commit it?".to_owned() });
        c
    }

    /// The rule a reader in a hurry depends on: who said it is the first thing
    /// on the line.
    #[test]
    fn every_entry_says_who_it_came_from_in_one_column() {
        let lines = chat().lines(60);
        let leading: Vec<char> =
            lines.iter().filter(|l| !l.is_empty()).filter_map(|l| l.chars().next()).collect();
        assert!(leading.contains(&'~'), "artm's own voice: {leading:?}");
        assert!(leading.contains(&'»'), "the person's: {leading:?}");
        assert!(leading.contains(&'·'), "the model's prose: {leading:?}");
        assert!(leading.contains(&'$'), "a command: {leading:?}");
        assert!(leading.contains(&'?'), "a question: {leading:?}");
        // And a command's output is indented under it rather than marked, so it
        // cannot be mistaken for something somebody said.
        let out = lines.iter().find(|l| l.contains("1355 passed")).expect("the output");
        assert!(out.starts_with("    "), "{out:?}");
    }

    #[test]
    fn entries_are_separated_by_a_blank_line() {
        let lines = chat().lines(60);
        let blanks = lines.iter().filter(|l| l.is_empty()).count();
        assert_eq!(blanks, chat().len() - 1, "one between each pair: {lines:?}");
    }

    /// Eliding is a fact to state, not a thing to do quietly.
    #[test]
    fn a_long_output_is_elided_in_the_middle_and_says_how_much() {
        let body: String = (1..=100).map(|n| format!("line {n}\n")).collect::<Vec<_>>().concat();
        let mut c = Chat::new();
        c.push(Entry::Ran { command: "seq 100".to_owned(), outcome: body, failed: false });
        let lines = c.lines(40);

        let marker = lines.iter().find(|l| l.contains("elided")).expect("an elision marker");
        assert!(marker.contains(&format!("{}", 100 - HEAD_LINES - TAIL_LINES)), "{marker:?}");
        assert!(lines.iter().any(|l| l.contains("line 1")), "the head survives");
        assert!(lines.iter().any(|l| l.contains("line 100")), "and so does the tail");
        assert!(!lines.iter().any(|l| l.contains("line 50")), "the middle is what goes: {lines:?}");
        assert!(lines.len() < 40, "a hundred lines must not cost a hundred rows: {}", lines.len());
    }

    #[test]
    fn a_short_output_is_shown_whole() {
        let mut c = Chat::new();
        c.push(Entry::Ran {
            command: "ls".to_owned(),
            outcome: "a\nb\nc".to_owned(),
            failed: false,
        });
        let lines = c.lines(40);
        assert!(!lines.iter().any(|l| l.contains("elided")), "{lines:?}");
        for want in ["a", "b", "c"] {
            assert!(lines.iter().any(|l| l.trim() == want), "{want} is missing: {lines:?}");
        }
    }

    /// A failure is said where the eye already is.
    #[test]
    fn a_failed_command_says_so_next_to_the_command() {
        let mut c = Chat::new();
        c.push(Entry::Ran {
            command: "cargo build".to_owned(),
            outcome: "[exit 101]\nerror: could not compile".to_owned(),
            failed: true,
        });
        let lines = c.lines(40);
        let at = lines.iter().position(|l| l.contains("cargo build")).expect("the command");
        assert!(lines[at + 1].contains("failed"), "{lines:?}");
    }

    /// The transcript is text artm composes, so a byte that steers a terminal
    /// is not text — and the agent `cat`s arbitrary files for a living.
    #[test]
    fn control_bytes_from_a_shell_never_reach_a_line() {
        let mut c = Chat::new();
        c.push(Entry::Ran {
            command: "cat evil".to_owned(),
            outcome: "before\x1b[2J\x07after\ttabbed".to_owned(),
            failed: false,
        });
        let text = c.lines(60).join("\n");
        assert!(!text.contains('\x1b'), "{text:?}");
        assert!(!text.contains('\x07'), "{text:?}");
        // The escape byte is gone, so the sequence is inert; what is left of it
        // stays visible as the text it now is. Stripping rather than rewriting
        // is deliberate — artm does not edit what the agent's shell printed, it
        // only makes sure none of it is an instruction.
        assert!(text.contains("before[2Jafter"), "the text itself survives: {text:?}");
        assert!(text.contains("tabbed"), "{text:?}");
    }

    #[test]
    fn nothing_is_drawn_wider_than_the_width_it_was_given() {
        let mut c = chat();
        c.push(Entry::Said {
            text: "A sentence long enough to need wrapping at any width worth testing, with a \
                   /very/long/unbreakable/path/that/exceeds/the/whole/width/on/its/own."
                .to_owned(),
        });
        for width in 12..80u16 {
            for line in c.lines(width) {
                assert!(
                    line.chars().count() <= usize::from(width),
                    "{width} columns, {} drawn: {line:?}",
                    line.chars().count()
                );
            }
        }
    }

    /// Wrapped text lines up under its marker rather than back at the margin,
    /// so a long message reads as one message.
    #[test]
    fn wrapped_text_is_indented_under_its_marker() {
        let mut c = Chat::new();
        c.push(Entry::You { text: "a ".repeat(40) });
        let lines = c.lines(20);
        assert!(lines.len() > 1, "it wrapped");
        assert!(lines[0].starts_with('»'));
        for line in &lines[1..] {
            assert!(line.starts_with("  "), "{line:?}");
        }
    }

    #[test]
    fn a_question_and_a_stop_are_the_entries_that_want_attention() {
        assert!(Entry::Asked { question: "q".into() }.wants_attention());
        assert!(Entry::Stopped { reason: "r".into() }.wants_attention());
        assert!(!Entry::Said { text: "s".into() }.wants_attention());
        assert!(!Entry::Done { summary: "d".into() }.wants_attention());
    }

    #[test]
    fn an_empty_chat_draws_nothing() {
        assert!(Chat::new().lines(40).is_empty());
        assert!(Chat::new().is_empty());
        assert_eq!(Chat::new().last(), None);
    }
}
