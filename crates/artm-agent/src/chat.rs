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

use artm_grid::{Attrs, Color};
use artm_term::{Span, StyledLine};

use crate::theme::{Glyphs, Palette};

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
    ///
    /// `options` are the answers it offered to choose from, in its order, and
    /// empty when it offered none.
    Asked { question: String, options: Vec<String> },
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

    /// The same, for a terminal that cannot draw the glyphs above.
    ///
    /// Each stand-in keeps whatever the real glyph was *saying*: `>` is still
    /// somebody speaking, `$` is still a shell, `?` is still a question, and
    /// `+`/`!` keep the ended-well and ended-badly pair apart. The one that
    /// cannot be preserved is the model's own prose, which drops from a middle
    /// dot to a full stop — still the quietest mark available, which is the
    /// property that mattered.
    #[must_use]
    pub const fn ascii_marker(&self) -> char {
        match self {
            Self::You { .. } => '>',
            Self::Said { .. } => '.',
            Self::Ran { .. } => '$',
            Self::Asked { .. } => '?',
            Self::Done { .. } => '+',
            Self::Stopped { .. } => '!',
            Self::Note { .. } => '~',
        }
    }

    /// Whether this entry is the kind a reader must not miss.
    #[must_use]
    pub const fn wants_attention(&self) -> bool {
        matches!(self, Self::Asked { .. } | Self::Stopped { .. })
    }
}

/// A stored conversation, as transcript entries.
///
/// What a resumed agent shows you so that you can read what happened before
/// reading what happens next. It is a **rendering of the record**, not a
/// replay of the run: nothing here re-executes anything, and the outcomes
/// shown are the ones the model was shown at the time.
///
/// The mapping is the inverse of the one the loop writes, and the only part
/// that is not one-to-one is a command: a `tool_use` says what was run and the
/// `tool_result` in the *next* message says how it went, so the two are paired
/// here. A call whose result never arrived -- the process died between them --
/// is rendered with its outcome missing and said so, because that is exactly
/// the turn that was in flight.
#[must_use]
pub fn replay(conversation: &artm_provider::Conversation) -> Vec<Entry> {
    use artm_provider::Role;

    let messages = conversation.messages();
    let mut out = Vec::new();
    for (i, message) in messages.iter().enumerate() {
        match message.role {
            Role::User => {
                // A user message is either something the person said or the
                // results of the calls in the turn before it. The results are
                // folded into those calls, so only the text is an entry.
                for block in &message.content {
                    if block.get("type").and_then(serde_json::Value::as_str) == Some("text")
                        && let Some(text) = block.get("text").and_then(serde_json::Value::as_str)
                        && !text.trim().is_empty()
                    {
                        out.push(Entry::You { text: text.to_owned() });
                    }
                }
            }
            Role::Assistant => {
                let results = messages.get(i + 1).filter(|m| m.role == Role::User);
                for block in &message.content {
                    match block.get("type").and_then(serde_json::Value::as_str) {
                        Some("text") => {
                            if let Some(text) =
                                block.get("text").and_then(serde_json::Value::as_str)
                                && !text.trim().is_empty()
                            {
                                out.push(Entry::Said { text: text.to_owned() });
                            }
                        }
                        Some("tool_use") => {
                            if let Some(entry) = tool_entry(block, results) {
                                out.push(entry);
                            }
                        }
                        // `thinking` and anything else: not shown. A thinking
                        // block is the model's working, it is not addressed to
                        // the person, and artm has never drawn one.
                        _ => {}
                    }
                }
            }
        }
    }
    out
}

/// One `tool_use` block, with the result that answered it if there was one.
fn tool_entry(
    block: &serde_json::Value,
    results: Option<&artm_provider::Message>,
) -> Option<Entry> {
    use serde_json::Value;
    let name = block.get("name").and_then(Value::as_str)?;
    let id = block.get("id").and_then(Value::as_str).unwrap_or_default();
    let input = block.get("input");
    match name {
        "ask_user" => Some(Entry::Asked {
            question: input
                .and_then(|i| i.get("question"))
                .and_then(Value::as_str)
                .unwrap_or("(the question was not recorded)")
                .to_owned(),
            options: input.map(artm_provider::ask_options).unwrap_or_default(),
        }),
        "finish" => Some(Entry::Done {
            summary: input
                .and_then(|i| i.get("summary"))
                .and_then(Value::as_str)
                .unwrap_or("(the summary was not recorded)")
                .to_owned(),
        }),
        "bash" => {
            let command = input
                .and_then(|i| i.get("command"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let found = results.and_then(|m| result_for(m, id));
            match found {
                Some((outcome, failed)) => Some(Entry::Ran { command, outcome, failed }),
                // The call is in the record and its result is not: this is the
                // turn that was in flight when the process died. Saying so is
                // the point -- an empty outcome would read as a command that
                // printed nothing.
                None => Some(Entry::Ran {
                    command,
                    outcome: "(interrupted: this command's result was never recorded)".to_owned(),
                    failed: false,
                }),
            }
        }
        // A tool this build does not know. Named rather than dropped: a
        // transcript written by a newer artm must not come back looking like a
        // conversation with holes in it.
        other => {
            Some(Entry::Note { text: format!("a {other} call, which this build cannot show") })
        }
    }
}

/// The `tool_result` in `message` answering `id`, as text and whether it failed.
fn result_for(message: &artm_provider::Message, id: &str) -> Option<(String, bool)> {
    use serde_json::Value;
    message.content.iter().find_map(|b| {
        if b.get("type").and_then(Value::as_str) != Some("tool_result")
            || b.get("tool_use_id").and_then(Value::as_str) != Some(id)
        {
            return None;
        }
        let text = match b.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|c| c.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
            other => other.map(ToString::to_string).unwrap_or_default(),
        };
        Some((text, b.get("is_error").and_then(Value::as_bool).unwrap_or(false)))
    })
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

    /// `^L` and `/clear`: throw away everything said so far.
    ///
    /// A truncation, not a fold. This used to push the entries above a
    /// screenful of blank rows and keep them reachable by scrolling, which is
    /// what a terminal's `^L` does to its scrollback -- and it read as a clear
    /// that had not happened, because the old conversation was one wheel-spin
    /// away. The record that must survive is on disk: `/clear` rotates the run's
    /// transcript file rather than deleting it.
    pub fn clear_view(&mut self) {
        self.entries.clear();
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

    /// The whole transcript, wrapped to `width` and styled.
    ///
    /// Entries are separated by a blank line, and a turn -- everything from
    /// one thing the person said to the next -- is separated from the turn
    /// before it by a rule, so the eye can find where each exchange starts
    /// without reading the markers.
    ///
    /// Styled rather than plain, because the marker in the first column is the
    /// thing a reader in a hurry navigates by and a colour behind it is the
    /// cheapest possible reinforcement. The *distinction* is still the glyph —
    /// that is this workspace's rule, and a user whose terminal artm cannot see
    /// the colours of is the reason for it — so every assertion about what a
    /// transcript says can still be made against [`StyledLine::text`].
    ///
    /// `opening` is the session block, which goes immediately above the first
    /// entry, or alone when there is none.
    #[must_use]
    pub fn lines(
        &self,
        width: u16,
        palette: Palette,
        glyphs: Glyphs,
        opening: &[StyledLine],
    ) -> Vec<StyledLine> {
        self.lines_without(width, palette, glyphs, opening, None)
    }

    /// [`Self::lines`], leaving out the entry at `skip`.
    ///
    /// For the question the screen has pinned in a card above the composer:
    /// drawn twice, one directly over the other, it reads as a glitch. The
    /// entry is still in the transcript, and is drawn again once it is
    /// answered and the card has gone.
    #[must_use]
    pub fn lines_without(
        &self,
        width: u16,
        palette: Palette,
        glyphs: Glyphs,
        opening: &[StyledLine],
        skip: Option<usize>,
    ) -> Vec<StyledLine> {
        let mut out: Vec<StyledLine> = opening.to_vec();
        let mut spoken = false;
        let mut first = true;
        for (at, entry) in self.entries.iter().enumerate() {
            if Some(at) == skip {
                continue;
            }
            let i = usize::from(!first);
            first = false;
            if i > 0 || !opening.is_empty() {
                out.push(StyledLine::default());
            }
            if let Entry::You { .. } = entry {
                // Between turns, not before the first: a rule above the first
                // thing said would separate it from the notes that set it up.
                if spoken {
                    out.push(turn_rule(width, palette, glyphs));
                    out.push(StyledLine::default());
                }
                spoken = true;
            }
            out.extend(render(entry, width, palette, glyphs));
        }
        out
    }
}

/// The line between one exchange and the next.
///
/// Chrome-coloured and full width, so it reads as structure and not as
/// something anybody said.
fn turn_rule(width: u16, palette: Palette, glyphs: Glyphs) -> StyledLine {
    StyledLine::new(vec![palette.chrome_span(glyphs.rule().repeat(usize::from(width)))])
}

/// One entry as styled lines.
///
/// **The whole entry takes the entry's colour, not only its marker.** A
/// transcript whose colour lived in two columns and whose text was all the
/// terminal's default foreground read as a grey wall with specks in it; the
/// review in `SPEC.md` calls that the stricter-than-written reading of the
/// colour rule and retires it. Nothing about the rule itself moves — every kind
/// is still a distinct glyph, and
/// `theme::tests::every_entry_kind_is_distinguishable_with_colour_stripped`
/// still holds — but the agreement is now visible at the width of a sentence
/// rather than of a character.
///
/// Two kinds keep the default foreground for their text: the model's prose,
/// which is the bulk of a transcript and the thing everything else stands out
/// against, and a note, which is artm's own aside and is dim. See
/// [`Palette::entry_text`].
fn render(entry: &Entry, width: u16, palette: Palette, glyphs: Glyphs) -> Vec<StyledLine> {
    let marker = glyphs.marker(entry);
    let colour = palette.entry_colour(entry);
    let text_colour = palette.entry_text(entry);
    match entry {
        // On a tinted block, as the peers that read as designed set the
        // person's own words: a band across the transcript's width marks a
        // turn's start at a glance. The painter draws it where the brand has
        // a background it is sure of; elsewhere the marker and colour do.
        Entry::You { text } => marked(marker, text, width, colour, text_colour, Attrs::BOLD)
            .into_iter()
            .map(|line| line.banded(true))
            .collect(),
        Entry::Said { text } => marked(marker, text, width, colour, text_colour, Attrs::empty()),
        Entry::Note { text } => marked(marker, text, width, colour, text_colour, Attrs::DIM),
        // A question is the state the whole product exists to surface, so it is
        // the one entry drawn in a weight of its own as well as a colour.
        // The answers it offered follow, numbered as the card numbers them, so
        // a transcript read later shows what was on offer as well as what was
        // asked. Dim: they are context for the question, not the question.
        Entry::Asked { question: text, options } => {
            let mut lines = marked(marker, text, width, colour, text_colour, Attrs::BOLD);
            let body = usize::from(width).saturating_sub(5).max(1);
            for (n, option) in options.iter().enumerate() {
                for (j, line) in wrap(&sanitize(option), body).into_iter().enumerate() {
                    let lead = if j == 0 { format!("  {}. ", n + 1) } else { "     ".to_owned() };
                    lines.push(StyledLine::new(vec![
                        Span::colour(lead, colour),
                        Span::plain(line).with(Attrs::DIM),
                    ]));
                }
            }
            lines
        }
        // A finish is the other end of the same question, and takes a weight
        // with its colour for the same reason: these are the two rows somebody
        // coming back to a run they left is looking for.
        Entry::Done { summary: text } => {
            marked(marker, text, width, colour, text_colour, Attrs::BOLD)
        }
        Entry::Stopped { reason: text } => {
            marked(marker, text, width, colour, text_colour, Attrs::BOLD)
        }
        Entry::Ran { command, outcome, failed } => {
            let mut lines = marked(marker, command, width, colour, text_colour, Attrs::empty());
            // How it ended goes on the command's own row, where the eye
            // already is: it used to be a `(failed)` row and then the same
            // fact again as `[exit 101 after 3s]` at the head of the output.
            let (status, rest) = exit_line(outcome);
            let wall = |w: &str| {
                if w.is_empty() { String::new() } else { format!("{}{w}", glyphs.separator()) }
            };
            let suffix: Vec<Span> = match status {
                Some((exit, w)) if exit != 0 || *failed => vec![
                    Span::colour(format!("{} exit {exit}", glyphs.failed()), palette.failure)
                        .with(Attrs::BOLD),
                    palette.chrome_span(wall(&w)),
                ],
                Some((_, w)) => {
                    let w = if w.is_empty() { String::new() } else { format!(" {w}") };
                    vec![palette.chrome_span(format!("{}{w}", glyphs.ok()))]
                }
                None if *failed => vec![
                    Span::colour(format!("{} failed", glyphs.failed()), palette.failure)
                        .with(Attrs::BOLD),
                ],
                None => Vec::new(),
            };
            let suffix_cols: usize = suffix.iter().map(|s| s.text.chars().count()).sum();
            if suffix_cols > 0 {
                let last = lines.last().map_or(0, |l| l.text().chars().count());
                if last + 2 + suffix_cols <= usize::from(width) {
                    if let Some(row) = lines.last_mut() {
                        let mut spans = row.spans().to_vec();
                        spans.push(Span::plain("  "));
                        spans.extend(suffix);
                        *row = StyledLine::new(spans);
                    }
                } else {
                    // No room beside the command: under it, where a wrapped
                    // command's continuation would go.
                    let mut spans = vec![Span::plain("  ")];
                    spans.extend(suffix);
                    lines.push(StyledLine::new(spans));
                }
            }
            lines.extend(output_lines(rest, width, palette, glyphs));
            lines
        }
    }
}

/// The `[exit N after Ms]` line the loop writes at the head of a command's
/// outcome, taken apart: the status and the time, and the output after it.
pub(crate) fn exit_line(outcome: &str) -> (Option<(i32, String)>, &str) {
    let (first, rest) = outcome.split_once('\n').unwrap_or((outcome, ""));
    let parsed =
        first.trim().strip_prefix("[exit ").and_then(|t| t.strip_suffix(']')).and_then(|t| {
            let (code, wall) = t.split_once(" after ").unwrap_or((t, ""));
            Some((code.parse::<i32>().ok()?, wall.to_owned()))
        });
    match parsed {
        Some(status) => (Some(status), rest),
        None => (None, outcome),
    }
}

/// A marker, a space, and wrapped text indented under it.
///
/// The marker is drawn in the entry's colour, so the first column reads as a
/// spine down the transcript, and the text beside it is drawn in
/// `text_colour` — the same hue for every kind that has one, so the spine and
/// the sentence agree. Continuation lines carry a blank where the marker was
/// rather than repeating it: a repeated marker reads as a new entry each time,
/// which is exactly what wrapping must not look like.
///
/// `colour` and `text_colour` are separate parameters because two kinds —
/// the model's prose and artm's own notes — want a marker that says who spoke
/// and a body in the terminal's own foreground.
fn marked(
    marker: char,
    text: &str,
    width: u16,
    colour: Color,
    text_colour: Color,
    attrs: Attrs,
) -> Vec<StyledLine> {
    let indent = 2;
    let body = usize::from(width).saturating_sub(indent).max(1);
    let mut out = Vec::new();
    for (i, para) in sanitize(text).lines().enumerate() {
        for (j, line) in wrap(para, body).into_iter().enumerate() {
            let first = i == 0 && j == 0;
            let lead = if first {
                Span::colour(format!("{marker} "), colour).with(Attrs::BOLD)
            } else {
                Span::plain("  ")
            };
            out.push(StyledLine::new(vec![lead, Span::colour(line, text_colour).with(attrs)]));
        }
    }
    if out.is_empty() {
        out.push(StyledLine::new(vec![Span::colour(format!("{marker} "), colour)]));
    }
    out
}

/// A command's output, elided in the middle and railed under its command.
///
/// The rail — a dim vertical bar in the second column — is what makes a block
/// of output read as belonging to the command above it rather than as more
/// transcript. It is a glyph rather than only an indent because an indent is
/// invisible against output that is itself indented, which build logs
/// invariably are.
fn output_lines(outcome: &str, width: u16, palette: Palette, glyphs: Glyphs) -> Vec<StyledLine> {
    let indent = 4;
    let body = usize::from(width).saturating_sub(indent).max(1);
    let clean = sanitize(outcome);
    let all: Vec<&str> = clean.lines().collect();
    let mut out = Vec::new();
    // The rail is **structure**, so it takes the chrome colour rather than the
    // `DIM` attribute: it is on every row of every block of output, and an
    // attribute shared with the output it brackets cannot be told from it.
    let rail = || palette.chrome_span(glyphs.rail());
    let push = |text: &str, out: &mut Vec<StyledLine>| {
        for line in wrap(text, body) {
            out.push(StyledLine::new(vec![rail(), Span::plain(line).with(Attrs::DIM)]));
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
    out.push(StyledLine::new(vec![
        rail(),
        // Not dim: an elision is a fact about what is missing, and a fact the
        // reader must not miss cannot be the quietest thing on the row.
        Span::colour(format!("{} {elided} lines elided", glyphs.ellipsis()), palette.elision),
    ]));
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
pub(crate) fn wrap(text: &str, width: usize) -> Vec<String> {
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
        c.push(Entry::Asked { question: "May I commit it?".to_owned(), options: Vec::new() });
        c
    }

    /// The transcript as plain strings.
    ///
    /// Every assertion in this module is about what a transcript *says*, and
    /// says it against text with no colour in it — which is the point rather
    /// than a convenience: if these tests needed the styling to pass, the
    /// styling would be carrying meaning, and this workspace's rule is that it
    /// must not.
    fn rendered(chat: &Chat, width: u16) -> Vec<String> {
        chat.lines(width, Palette::default(), Glyphs::default(), &[])
            .iter()
            .map(StyledLine::text)
            .collect()
    }

    // ---- replaying a stored conversation ----

    fn conv() -> artm_provider::Conversation {
        use artm_provider::conv::{SystemPrompt, ToolSet};
        artm_provider::Conversation::new(
            SystemPrompt::harness(ToolSet::full(), artm_shell::Budget::default().into()),
            "fix the build",
        )
    }

    /// The whole mapping, in the order a run writes it. A resumed agent shows
    /// this so that you can read what happened before reading what happens
    /// next.
    #[test]
    fn a_stored_conversation_comes_back_as_the_entries_that_made_it() {
        let mut c = conv();
        c.push_assistant(vec![
            serde_json::json!({"type": "text", "text": "Running the tests."}),
            serde_json::json!({"type": "tool_use", "id": "t1", "name": "bash",
                               "input": {"command": "cargo test"}}),
        ]);
        c.push(artm_provider::Message::tool_result("t1", "ok. 1355 passed", false));
        c.push_assistant(vec![serde_json::json!({
            "type": "tool_use", "id": "t2", "name": "ask_user",
            "input": {"question": "May I commit?", "options": [" Commit ", "", "Not yet"]}
        })]);

        let entries = replay(&c);
        assert_eq!(entries.len(), 4, "{entries:#?}");
        assert!(matches!(&entries[0], Entry::You { text } if text == "fix the build"));
        assert!(matches!(&entries[1], Entry::Said { text } if text == "Running the tests."));
        match &entries[2] {
            Entry::Ran { command, outcome, failed } => {
                assert_eq!(command, "cargo test");
                // The pairing: the call says what ran, the result in the NEXT
                // message says how it went.
                assert_eq!(outcome, "ok. 1355 passed");
                assert!(!failed);
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(&entries[3], Entry::Asked { question, options }
                if question == "May I commit?" && options == &["Commit", "Not yet"]));
    }

    /// A failed command keeps saying so: `is_error` is what the model was
    /// shown, and the replay must not quietly turn it into a success.
    #[test]
    fn a_failed_command_comes_back_failed() {
        let mut c = conv();
        c.push_assistant(vec![serde_json::json!({
            "type": "tool_use", "id": "t1", "name": "bash", "input": {"command": "false"}
        })]);
        c.push(artm_provider::Message::tool_result("t1", "[exit 1]", true));
        let entries = replay(&c);
        assert!(matches!(entries.last(), Some(Entry::Ran { failed: true, .. })), "{entries:#?}");
    }

    /// The turn that was in flight: a call with no result. An empty outcome
    /// would read as a command that printed nothing, so it says what it is.
    #[test]
    fn a_call_whose_result_never_arrived_says_it_was_interrupted() {
        let mut c = conv();
        c.push_assistant(vec![serde_json::json!({
            "type": "tool_use", "id": "t1", "name": "bash",
            "input": {"command": "cargo build"}
        })]);
        let entries = replay(&c);
        match entries.last().expect("an entry") {
            Entry::Ran { command, outcome, .. } => {
                assert_eq!(command, "cargo build");
                assert!(outcome.contains("interrupted"), "{outcome}");
            }
            other => panic!("{other:?}"),
        }
    }

    /// Thinking is the model's working and is not addressed to the person.
    /// artm has never drawn one and a replay must not start.
    #[test]
    fn a_thinking_block_is_not_replayed() {
        let mut c = conv();
        c.push_assistant(vec![
            serde_json::json!({"type": "thinking", "thinking": "a plan", "signature": "s"}),
            serde_json::json!({"type": "text", "text": "Here goes."}),
        ]);
        let entries = replay(&c);
        assert_eq!(entries.len(), 2, "{entries:#?}");
        assert!(!format!("{entries:?}").contains("a plan"));
    }

    /// A transcript written by a newer artm must not come back looking like a
    /// conversation with holes in it.
    #[test]
    fn a_tool_this_build_does_not_know_is_named_rather_than_dropped() {
        let mut c = conv();
        c.push_assistant(vec![serde_json::json!({
            "type": "tool_use", "id": "t1", "name": "web_search", "input": {"q": "x"}
        })]);
        let entries = replay(&c);
        assert!(
            matches!(entries.last(), Some(Entry::Note { text }) if text.contains("web_search")),
            "{entries:#?}"
        );
    }

    /// Tool results are folded into the calls they answered, so they do not
    /// also appear as something the person said.
    #[test]
    fn a_tool_result_is_not_replayed_as_a_message_from_the_person() {
        let mut c = conv();
        c.push_assistant(vec![serde_json::json!({
            "type": "tool_use", "id": "t1", "name": "bash", "input": {"command": "ls"}
        })]);
        c.push(artm_provider::Message::tool_result("t1", "a b c", false));
        let entries = replay(&c);
        let from_the_person = entries.iter().filter(|e| matches!(e, Entry::You { .. })).count();
        assert_eq!(from_the_person, 1, "only the task, not the result: {entries:#?}");
        assert!(matches!(entries.last(), Some(Entry::Ran { .. })), "{entries:#?}");
    }

    /// The rule a reader in a hurry depends on: who said it is the first thing
    /// on the line.
    #[test]
    fn every_entry_says_who_it_came_from_in_one_column() {
        let lines = rendered(&chat(), 60);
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
        assert!(
            out.starts_with(Glyphs::default().rail()),
            "a command's output hangs behind a rail so it cannot be mistaken for something \
             somebody said: {out:?}"
        );
    }

    #[test]
    fn entries_are_separated_by_a_blank_line() {
        let lines = rendered(&chat(), 60);
        let blanks = lines.iter().filter(|l| l.is_empty()).count();
        assert_eq!(blanks, chat().len() - 1, "one between each pair: {lines:?}");
    }

    /// Eliding is a fact to state, not a thing to do quietly.
    #[test]
    fn a_long_output_is_elided_in_the_middle_and_says_how_much() {
        let body: String = (1..=100).map(|n| format!("line {n}\n")).collect::<Vec<_>>().concat();
        let mut c = Chat::new();
        c.push(Entry::Ran { command: "seq 100".to_owned(), outcome: body, failed: false });
        let lines = rendered(&c, 40);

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
        let lines = rendered(&c, 40);
        assert!(!lines.iter().any(|l| l.contains("elided")), "{lines:?}");
        let rail = Glyphs::default().rail();
        for want in ["a", "b", "c"] {
            assert!(
                lines.iter().any(|l| l == &format!("{rail}{want}")),
                "{want} is missing: {lines:?}"
            );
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
        let lines = rendered(&c, 40);
        let at = lines.iter().position(|l| l.contains("cargo build")).expect("the command");
        // On the command's own row, and said once: the `[exit 101]` the loop
        // wrote is the status, not a line of output.
        assert!(lines[at].ends_with("\u{2717} exit 101"), "{lines:?}");
        assert!(!lines.iter().any(|l| l.contains("[exit")), "{lines:?}");
        assert!(lines[at + 1].contains("error: could not compile"), "{lines:?}");
    }

    /// A command that went well says so quietly, with how long it took.
    #[test]
    fn a_command_that_worked_carries_its_time_and_no_exit_line() {
        let mut c = Chat::new();
        c.push(Entry::Ran {
            command: "cargo test".to_owned(),
            outcome: "[exit 0 after 12s]\ntest result: ok".to_owned(),
            failed: false,
        });
        assert_eq!(rendered(&c, 60), ["$ cargo test  \u{2713} 12s", "  \u{2502} test result: ok"]);
    }

    /// A turn is set off from the one before it by a rule; the first is not.
    #[test]
    fn a_rule_separates_one_turn_from_the_next() {
        let mut c = Chat::new();
        c.push(Entry::Note { text: "worktree".to_owned() });
        c.push(Entry::You { text: "one".to_owned() });
        c.push(Entry::Said { text: "done".to_owned() });
        c.push(Entry::You { text: "two".to_owned() });
        let lines = rendered(&c, 20);
        let rules = lines.iter().filter(|l| l.starts_with('\u{2500}')).count();
        assert_eq!(rules, 1, "{lines:?}");
        let rule = lines.iter().position(|l| l.starts_with('\u{2500}')).expect("a rule");
        assert!(lines[rule + 2].contains("two"), "{lines:?}");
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
        let text = rendered(&c, 60).join("\n");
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
            for line in rendered(&c, width) {
                assert!(
                    line.chars().count() <= usize::from(width),
                    "{width} columns, {} drawn: {line:?}",
                    line.chars().count()
                );
            }
        }
    }

    /// The record keeps what was on offer: the options follow the question,
    /// numbered as the card numbered them, and fit the width like any line.
    #[test]
    fn a_question_lists_its_options_under_it() {
        let mut c = Chat::new();
        c.push(Entry::Asked {
            question: "Rebase or merge?".to_owned(),
            options: vec!["Rebase onto main".to_owned(), "Merge".to_owned()],
        });
        let lines = rendered(&c, 40);
        let at = lines.iter().position(|l| l.contains("Rebase or merge?")).expect("question");
        assert_eq!(lines[at + 1].trim_end(), "  1. Rebase onto main");
        assert_eq!(lines[at + 2].trim_end(), "  2. Merge");
        for line in rendered(&c, 12) {
            assert!(line.chars().count() <= 12, "{line:?}");
        }
    }

    /// Wrapped text lines up under its marker rather than back at the margin,
    /// so a long message reads as one message.
    #[test]
    fn wrapped_text_is_indented_under_its_marker() {
        let mut c = Chat::new();
        c.push(Entry::You { text: "a ".repeat(40) });
        let lines = rendered(&c, 20);
        assert!(lines.len() > 1, "it wrapped");
        assert!(lines[0].starts_with('»'));
        for line in &lines[1..] {
            assert!(line.starts_with("  "), "{line:?}");
        }
    }

    #[test]
    fn a_question_and_a_stop_are_the_entries_that_want_attention() {
        assert!(Entry::Asked { question: "q".into(), options: Vec::new() }.wants_attention());
        assert!(Entry::Stopped { reason: "r".into() }.wants_attention());
        assert!(!Entry::Said { text: "s".into() }.wants_attention());
        assert!(!Entry::Done { summary: "d".into() }.wants_attention());
    }

    #[test]
    fn an_empty_chat_draws_nothing() {
        assert!(rendered(&Chat::new(), 40).is_empty());
        assert!(Chat::new().is_empty());
        assert_eq!(Chat::new().last(), None);
    }
}
