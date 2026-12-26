//! The right pane: what the agent has changed, and what it is running.
//!
//! Two questions a transcript answers badly. *What has this agent touched?* is
//! spread across every `$` entry that ever scrolled past, and *what is it
//! running right now?* is not in the transcript at all, because a transcript
//! records a command when it is **over**. Both are standing facts about the
//! agent rather than events in a conversation, and a standing fact belongs
//! somewhere that does not scroll.
//!
//! ## What it will not do
//!
//! **It is not a diff.** The file list is one row per path with a line count,
//! and never a hunk: a pane wide enough to show a diff is a pane that has
//! taken the transcript's columns, and the diff is one `git diff` away in the
//! agent's own shell. The counts come from `git` and are sampled, never
//! computed here -- see [`artm_worktree::worktree::GitCli::file_changes`].
//!
//! **It does not poll.** Nothing in this module reads a repository or a clock.
//! It is told, through [`Update`](crate::driver::Update), for the reason the
//! rest of the interface is told: the thing that can block is the thing that
//! must not be on the drawing path.
//!
//! ## The shell is one row, until something is running
//!
//! This agent has one tool that does anything -- `bash`; `ask_user` and
//! `finish` end a turn rather than doing work -- so *which tool* is not a
//! question worth a column. Between commands the section is a single row,
//! `2 commands · last ✓ 0s`: how many have run, how the last one ended and how
//! long it took. It used to be a heading and then the last command again,
//! wrapped over as many rows as it needed -- four rows repeating a line the
//! transcript beside it already shows in full, under a bare number nobody could
//! tell was a count. The rows that saves go to the file list, which nothing
//! else on the screen shows.
//!
//! **While a command runs it is shown in full**, wrapped, because that is the
//! one thing the transcript cannot say until afterwards, and a command clipped
//! at the interesting end (`cargo test -p artm-agent --…`) tells a reader the
//! least useful part of it.

use artm_grid::Attrs;
use artm_term::{Span, StyledLine};
use artm_worktree::worktree::{FileChange, FileKind};

use crate::theme::{Glyphs, Palette};

/// How wide the pane is, the divider column included.
///
/// Thirty-two: enough for a marker, a clipped path and `+1234 -567`, and no
/// wider, because every column here is a column the transcript does not have.
pub const WIDTH: u16 = 32;

/// The narrowest terminal that gets a pane at all.
///
/// Below this the left column would be narrower than the 60-odd columns prose
/// needs to stay readable, and a transcript nobody can read is a worse trade
/// than a file list nobody can see. A pane is a luxury of a wide terminal and
/// vanishes without comment on a narrow one.
pub const MIN_COLS: u16 = 96;

/// From this width the pane is drawn even while it is empty: there it costs
/// the transcript little, and its headings say where the facts will appear.
pub const ROOMY_COLS: u16 = 140;

/// What the pane knows, and nothing else does.
#[derive(Debug, Clone, Default)]
pub struct Pane {
    /// `None` until the first sample lands, which is a different thing from a
    /// clean tree and is drawn differently: *not known yet* rather than
    /// *nothing changed*. The distinction [`artm_worktree::worktree::Changes`]
    /// has no `is_clean` for, for this reason.
    changes: Option<Vec<FileChange>>,
    /// The command in the shell this instant.
    running: Option<String>,
    /// How the last command to finish ended, once its transcript entry has
    /// said. `None` until then: the shell reports a command over a moment
    /// before the loop writes down how it went.
    last: Option<Ended>,
    /// How many commands have run. On the shell row, because a count is the
    /// cheapest possible answer to "has this agent done anything".
    ran: u32,
}

/// How a finished command went, as its transcript entry says.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Ended {
    failed: bool,
    /// How long it took, as the loop wrote it (`12s`, `1m02s`); empty when the
    /// loop did not say.
    wall: String,
}

impl Pane {
    #[must_use]
    pub const fn new() -> Self {
        Self { changes: None, running: None, last: None, ran: 0 }
    }

    /// Whether there is nothing to show yet: no changed file, nothing running
    /// and nothing run.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.changes.as_ref().is_none_or(Vec::is_empty) && self.running.is_none() && self.ran == 0
    }

    pub fn set_changes(&mut self, changes: Vec<FileChange>) {
        self.changes = Some(changes);
    }

    /// What the whole worktree has done to its line counts, summed.
    ///
    /// `None` until the first sample lands, which is the same distinction the
    /// pane itself draws: *not known yet* is not *nothing changed*. Binary
    /// files and files no diff covers contribute nothing rather than a zero —
    /// see [`FileChange::lines`] — so this is a sum over what `git` could
    /// count and never a claim about what it could not.
    ///
    /// Here rather than in the status row because this is the one place that
    /// already holds the sample, and two places computing it from two copies of
    /// the file list is how the pane and the footer start disagreeing about the
    /// same tree.
    #[must_use]
    pub fn diffstat(&self) -> Option<(u32, u32)> {
        let changes = self.changes.as_ref()?;
        Some(changes.iter().filter_map(|c| c.lines).fold((0, 0), |(a, d), (added, removed)| {
            (a.saturating_add(added), d.saturating_add(removed))
        }))
    }

    /// What the shell is running, or `None` now it has stopped.
    ///
    /// A command that ends becomes the last one rather than vanishing, and it
    /// is counted here rather than folded out of the transcript: this is the
    /// one place that sees a command start, so it is the one place that cannot
    /// double-count or miss one.
    pub fn set_running(&mut self, command: Option<String>) {
        match command {
            Some(command) => {
                self.ran += 1;
                self.running = Some(command);
                // Whatever the last one did, it is not this one's verdict.
                self.last = None;
            }
            None => self.running = None,
        }
    }

    /// How the command that just finished went, from its transcript entry.
    ///
    /// Ignored before any command has been seen to start: a transcript
    /// replayed on resume carries old commands, and a verdict beside
    /// `no commands yet` would be about a run this pane never watched.
    pub fn set_ended(&mut self, failed: bool, wall: &str) {
        if self.ran > 0 {
            self.last = Some(Ended { failed, wall: wall.to_owned() });
        }
    }

    /// The pane, as exactly `height` lines each no wider than `width`.
    ///
    /// The tool list is pinned to the bottom and the file list takes what is
    /// left, so neither section moves when the other changes: a row that
    /// jumped a line every time a file was written would be unreadable
    /// precisely while the agent was busiest.
    #[must_use]
    pub fn lines(
        &self,
        width: u16,
        height: usize,
        palette: Palette,
        glyphs: Glyphs,
    ) -> Vec<StyledLine> {
        let inner = usize::from(width).saturating_sub(2);
        // The command gets at most a third of the pane, so a long one cannot
        // push the file list off the screen; the file list then takes what is
        // left. A command needing more rows than that is elided, which is the
        // same bargain the transcript strikes with a command's output.
        let shell = self.shell_lines((height / 3).max(2), inner, palette, glyphs);
        // One blank row between the sections, where there is room for one.
        let files = self.file_lines(height.saturating_sub(shell.len() + 1), inner, palette, glyphs);

        let mut body: Vec<StyledLine> = Vec::with_capacity(height);
        body.extend(files);
        while body.len() + shell.len() < height {
            body.push(StyledLine::default());
        }
        body.extend(shell);
        body.truncate(height);

        // The divider goes on last, so every row has one whatever filled it --
        // including the blank ones, which is what makes the pane read as a
        // column rather than as text that happens to be over there.
        body.into_iter()
            .map(|line| {
                let mut out = StyledLine::default();
                // The divider is the pane's **edge**, and an edge is structure:
                // it takes the chrome colour rather than the `DIM` attribute it
                // used to share with every quiet thing on the screen. It is on
                // every row, blank ones included, so it is the single biggest
                // consumer of whichever channel it is drawn in.
                out.push(palette.chrome_span(format!("{} ", glyphs.divider())));
                for span in line.spans() {
                    out.push(span.clone());
                }
                out
            })
            .collect()
    }

    /// The file list: a heading and one row per path.
    fn file_lines(
        &self,
        height: usize,
        inner: usize,
        palette: Palette,
        glyphs: Glyphs,
    ) -> Vec<StyledLine> {
        if height == 0 {
            return Vec::new();
        }
        let mut lines = Vec::with_capacity(height);
        let Some(changes) = &self.changes else {
            lines.push(heading("changes", palette));
            if height > 1 {
                lines
                    .push(StyledLine::new(vec![Span::plain("  not sampled yet").with(Attrs::DIM)]));
            }
            return lines;
        };

        lines.push(heading(&format!("changes  {}", count_of(changes.len())), palette));
        if changes.is_empty() {
            if height > 1 {
                lines.push(StyledLine::new(vec![
                    Span::plain("  nothing uncommitted").with(Attrs::DIM),
                ]));
            }
            return lines;
        }

        // A row is spent saying how many rows were not drawn, so a truncated
        // list never reads as the whole list.
        let room = height - 1;
        let fits = changes.len() <= room;
        let shown = if fits { changes.len() } else { room.saturating_sub(1) };
        for change in changes.iter().take(shown) {
            lines.push(self.file_line(change, inner, palette, glyphs));
        }
        if !fits {
            let rest = changes.len() - shown;
            lines.push(StyledLine::new(vec![
                Span::plain(format!("  +{rest} more")).with(Attrs::DIM),
            ]));
        }
        lines
    }

    /// One file: its marker, its path, and what it did to the line count.
    fn file_line(
        &self,
        change: &FileChange,
        inner: usize,
        palette: Palette,
        glyphs: Glyphs,
    ) -> StyledLine {
        let colour = match change.kind {
            FileKind::Untracked | FileKind::Added => palette.success,
            FileKind::Deleted => palette.failure,
            FileKind::Conflicted => palette.attention,
            FileKind::Modified | FileKind::Renamed => palette.command,
        };
        // The counts first, because the path yields to them: a path is
        // readable clipped and `+12 -` is not.
        let tail = match (change.kind, change.lines) {
            (FileKind::Untracked, _) => "new".to_owned(),
            (_, Some((added, removed))) => format!("+{added} -{removed}"),
            // A binary file, or one no diff covers. See `FileChange::lines`.
            (_, None) => String::new(),
        };

        let mut line = StyledLine::default();
        line.push(Span::colour(change.kind.marker().to_string(), colour));
        line.push(Span::plain(" "));
        let for_path = inner.saturating_sub(2 + tail.chars().count() + 1);
        line.push(Span::plain(clip_front(&change.path, for_path, glyphs)));
        if !tail.is_empty() {
            let pad = inner.saturating_sub(line.len() + tail.chars().count());
            line.push(Span::plain(" ".repeat(pad)));
            line.push(palette.chrome_span(tail));
        }
        line
    }

    /// The shell section: what is running, or one row saying what has run.
    ///
    /// `height` counts the row with the count on it, so a running command gets
    /// one row fewer. Never zero rows: a pane with no room for this has no
    /// room for anything, and the caller has already decided there is a pane.
    fn shell_lines(
        &self,
        height: usize,
        inner: usize,
        palette: Palette,
        glyphs: Glyphs,
    ) -> Vec<StyledLine> {
        let sep = glyphs.separator();
        let count =
            if self.ran == 1 { "1 command".to_owned() } else { format!("{} commands", self.ran) };
        let Some(command) = &self.running else {
            if self.ran == 0 {
                return vec![StyledLine::new(vec![
                    Span::plain("no commands yet").with(Attrs::DIM),
                ])];
            }
            let mut line = heading(&count, palette);
            if let Some(ended) = &self.last {
                line.push(palette.chrome_span(format!("{sep}last ")));
                let (glyph, colour) = if ended.failed {
                    (glyphs.failed(), palette.failure)
                } else {
                    (glyphs.ok(), palette.success)
                };
                line.push(Span::colour(glyph, colour).with(Attrs::BOLD));
                if !ended.wall.is_empty() {
                    line.push(palette.chrome_span(format!(" {}", ended.wall)));
                }
            }
            return vec![fit(&line, inner)];
        };

        let mut lines = Vec::with_capacity(height);
        let mut first = heading(&count, palette);
        first.push(palette.chrome_span(format!("{sep}running")));
        lines.push(fit(&first, inner));

        // The marker is on the first row only, and the rest of the command is
        // indented under it: the same shape the transcript gives a wrapped
        // entry, so a command reads the same in both places.
        let (active, _, _) = glyphs.vendor_marks();
        let wrapped = crate::chat::wrap(command, inner.saturating_sub(2));
        let room = height.saturating_sub(1);
        let fits = wrapped.len() <= room;
        let shown = if fits { wrapped.len() } else { room.saturating_sub(1) };
        for (i, part) in wrapped.iter().take(shown).enumerate() {
            let mut line = StyledLine::default();
            if i == 0 {
                line.push(Span::colour(active, palette.attention).with(Attrs::BOLD));
                line.push(Span::plain(" "));
            } else {
                line.push(Span::plain("  "));
            }
            line.push(Span::colour(part.clone(), palette.command).with(Attrs::BOLD));
            lines.push(line);
        }
        if !fits {
            lines.push(StyledLine::new(vec![Span::colour(
                format!("  {} {} more", glyphs.ellipsis(), wrapped.len() - shown),
                palette.elision,
            )]));
        }
        lines
    }
}

/// A row cut to `width` columns, span by span, so a long count on a narrow
/// pane loses its tail rather than overrunning the pane.
fn fit(line: &StyledLine, width: usize) -> StyledLine {
    let mut out = StyledLine::default();
    let mut left = width;
    for span in line.spans() {
        if left == 0 {
            break;
        }
        let mut cut = span.clone();
        cut.text = span.text.chars().take(left).collect();
        left -= cut.text.chars().count();
        out.push(cut);
    }
    out
}

/// How many lines of a diff `/diff` puts in the transcript.
///
/// A diff is for reading, and past a few screens of it the reader wants their
/// own tools; the note then says how to get the rest.
pub const DIFF_LINES: usize = 300;

/// `/diff`'s answer: the worktree's diff against `HEAD`, cut at
/// [`DIFF_LINES`], and the untracked files a diff against `HEAD` cannot show.
#[must_use]
pub fn diff_note(diff: &str, untracked: &[String], path: &std::path::Path) -> String {
    let lines: Vec<&str> = diff.lines().collect();
    if lines.is_empty() && untracked.is_empty() {
        return format!("nothing uncommitted in {}", path.display());
    }
    let mut out = String::new();
    if !lines.is_empty() {
        out.push_str(&format!("git diff HEAD in {}:\n", path.display()));
        out.push_str(&lines[..lines.len().min(DIFF_LINES)].join("\n"));
        if lines.len() > DIFF_LINES {
            out.push_str(&format!(
                "\n... {} more lines - `git -C {} diff HEAD` shows all of it",
                lines.len() - DIFF_LINES,
                path.display()
            ));
        }
    }
    if !untracked.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!("untracked, so not in the diff: {}", untracked.join(", ")));
    }
    out
}

/// `n files`, or `1 file`.
fn count_of(n: usize) -> String {
    if n == 1 { "1 file".to_owned() } else { format!("{n} files") }
}

/// A section heading: **structure**, in the chrome colour, with the weight
/// doing the work.
///
/// It used to take the accent. The accent is one hue spent on artm speaking as
/// itself, and two headings on every frame of every session were part of what
/// made that hue mean nothing in particular -- a heading is a label on a region
/// of the screen, which is the same kind of thing as the divider beside it and
/// the rule above it. The bold is what separates it from the rows under it, and
/// bold survives a terminal with no colour at all.
fn heading(text: &str, palette: Palette) -> StyledLine {
    StyledLine::new(vec![palette.chrome_span(text.to_owned()).with(Attrs::BOLD)])
}

/// Clip a path from the **front**, keeping the end.
///
/// The opposite of [`crate::screen::clip`], and the opposite for a reason: the
/// informative end of a sentence is its beginning and the informative end of a
/// path is its filename. `crates/artm-agent/src/screen.rs` clipped the usual
/// way is `crates/artm-agent/sc…`, which names a directory three files share.
fn clip_front(path: &str, width: usize, glyphs: Glyphs) -> String {
    let chars: Vec<char> = path.chars().collect();
    if chars.len() <= width {
        return path.to_owned();
    }
    let marker = glyphs.ellipsis();
    let marker_width = marker.chars().count();
    if width <= marker_width {
        return chars[chars.len().saturating_sub(width)..].iter().collect();
    }
    let keep = width - marker_width;
    let mut out = marker.to_owned();
    out.extend(chars[chars.len() - keep..].iter());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIDE: u16 = WIDTH;

    fn changed(path: &str, kind: FileKind, lines: Option<(u32, u32)>) -> FileChange {
        FileChange { path: path.to_owned(), kind, lines }
    }

    fn drawn(pane: &Pane, height: usize) -> Vec<String> {
        pane.lines(WIDE, height, Palette::default(), Glyphs::default())
            .iter()
            .map(StyledLine::text)
            .collect()
    }

    #[test]
    fn a_file_is_one_row_with_its_line_counts() {
        let mut pane = Pane::new();
        pane.set_changes(vec![
            changed("src/screen.rs", FileKind::Modified, Some((227, 12))),
            changed("notes.md", FileKind::Untracked, None),
            changed("logo.png", FileKind::Modified, None),
        ]);
        let rows = drawn(&pane, 16).join("\n");
        assert!(rows.contains("3 files"), "{rows}");
        assert!(rows.contains("M src/screen.rs"), "{rows}");
        assert!(rows.contains("+227 -12"), "{rows}");
        // An untracked file is new rather than `+0 -0`, and a binary one says
        // nothing rather than lying with a zero.
        assert!(rows.contains("? notes.md"), "{rows}");
        assert!(rows.contains("new"), "{rows}");
        assert!(!rows.contains("+0 -0"), "{rows}");
    }

    /// *Not sampled* and *clean* are different answers, and the pane gives
    /// different words for them.
    #[test]
    fn an_unsampled_tree_does_not_read_as_a_clean_one() {
        let unsampled = drawn(&Pane::new(), 16).join("\n");
        assert!(unsampled.contains("not sampled"), "{unsampled}");

        let mut clean = Pane::new();
        clean.set_changes(Vec::new());
        let clean = drawn(&clean, 16).join("\n");
        assert!(clean.contains("nothing uncommitted"), "{clean}");
    }

    #[test]
    fn a_list_too_long_for_the_pane_says_how_much_it_kept_back() {
        let mut pane = Pane::new();
        pane.set_changes(
            (0..40)
                .map(|n| changed(&format!("file{n}.rs"), FileKind::Modified, Some((1, 0))))
                .collect(),
        );
        let rows = drawn(&pane, 14);
        assert_eq!(rows.len(), 14, "the pane is exactly as tall as it was asked for");
        let text = rows.join("\n");
        assert!(text.contains("40 files"), "the real total is in the heading: {text}");
        assert!(text.contains("more"), "and the rest is accounted for: {text}");
    }

    /// The command itself, not the word "bash": what is running is the
    /// question, and this agent has one tool that runs anything.
    #[test]
    fn the_command_in_the_shell_is_the_command_it_shows() {
        let mut pane = Pane::new();
        let fresh = drawn(&pane, 16).join("\n");
        assert!(fresh.contains("no commands yet"), "{fresh}");

        pane.set_running(Some("cargo test -p artm-agent".to_owned()));
        let busy = drawn(&pane, 16).join("\n");
        assert!(busy.contains("1 command \u{b7} running"), "{busy}");
        assert!(busy.contains("cargo test -p artm-agent"), "{busy}");
    }

    /// Between commands the shell is one row -- a count, and how the last one
    /// went -- and never the command again: the transcript beside the pane
    /// already shows it in full, and the rows go to the file list instead.
    #[test]
    fn between_commands_the_shell_is_one_row_with_a_count_and_a_verdict() {
        let mut pane = Pane::new();
        let command = "rg -n 'trailing run of matching cells' crates/artm-term/src/compositor.rs";
        for _ in 0..2 {
            pane.set_running(Some(command.to_owned()));
            pane.set_running(None);
        }
        pane.set_ended(false, "0s");
        let rows = drawn(&pane, 16);
        let shell: Vec<&String> =
            rows.iter().filter(|r| r.contains("command") || r.contains("rg -n")).collect();
        assert_eq!(shell.len(), 1, "one row and no command: {rows:#?}");
        assert!(shell[0].ends_with("2 commands \u{b7} last \u{2713} 0s"), "{rows:#?}");
        assert!(rows.last().is_some_and(|r| r.contains("2 commands")), "pinned to the bottom");

        // A failure says so with the other glyph.
        pane.set_running(Some("false".to_owned()));
        pane.set_running(None);
        pane.set_ended(true, "12s");
        let rows = drawn(&pane, 16).join("\n");
        assert!(rows.contains("3 commands \u{b7} last \u{2717} 12s"), "{rows}");
    }

    /// What the shell row gives up is the file list's to use.
    #[test]
    fn the_rows_the_shell_saves_go_to_the_file_list() {
        let mut pane = Pane::new();
        pane.set_changes(
            (0..12)
                .map(|n| changed(&format!("file{n}.rs"), FileKind::Modified, Some((1, 0))))
                .collect(),
        );
        pane.set_running(Some(
            "rg -n 'trailing run of matching cells' crates/artm-term/src/compositor.rs".to_owned(),
        ));
        pane.set_running(None);
        pane.set_ended(false, "0s");
        let text = drawn(&pane, 15).join("\n");
        assert!(text.contains("file11.rs"), "all twelve fit in fifteen rows: {text}");
        assert!(!text.contains("more"), "{text}");
    }

    /// A replayed transcript's commands were not watched by this pane, so a
    /// verdict on them does not appear beside `no commands yet`.
    #[test]
    fn a_verdict_before_any_command_started_is_ignored() {
        let mut pane = Pane::new();
        pane.set_ended(true, "3s");
        let rows = drawn(&pane, 8).join("\n");
        assert!(rows.contains("no commands yet"), "{rows}");
        assert!(!rows.contains("last"), "{rows}");
    }

    /// Counted where a command is seen to start, which is the only place that
    /// can neither miss one nor count one twice.
    #[test]
    fn commands_are_counted_as_they_start() {
        let mut pane = Pane::new();
        for n in 0..3 {
            pane.set_running(Some(format!("echo {n}")));
            pane.set_running(None);
        }
        let rows = drawn(&pane, 16).join("\n");
        assert!(rows.contains("3 commands"), "{rows}");
    }

    /// A long command is wrapped rather than clipped: the interesting end of
    /// `cargo test -p artm-agent --all-features` is the far end.
    #[test]
    fn a_long_command_wraps_and_says_what_it_held_back() {
        let mut pane = Pane::new();
        pane.set_running(Some(
            "cargo test --workspace --all-features -- --nocapture --test-threads=1 the_pane"
                .to_owned(),
        ));
        let tall = drawn(&pane, 30).join("\n");
        assert!(tall.contains("--nocapture"), "a tall pane shows all of it: {tall}");

        let short = drawn(&pane, 9);
        let text = short.join("\n");
        assert!(text.contains("cargo test"), "{text}");
        assert!(text.contains("more"), "and accounts for the rest: {text}");
        assert_eq!(short.len(), 9);
    }

    /// `/diff`: the diff, cut where a reader wants their own tools and saying
    /// how to get the rest, and the untracked files a diff cannot show.
    #[test]
    fn the_diff_note_is_cut_and_names_what_it_cannot_show() {
        let path = std::path::Path::new("/tmp/wt");
        assert_eq!(diff_note("", &[], path), "nothing uncommitted in /tmp/wt");

        let long: String = (0..DIFF_LINES + 5).map(|n| format!("+line {n}\n")).collect();
        let note = diff_note(&long, &["new.rs".to_owned()], path);
        assert!(note.starts_with("git diff HEAD in /tmp/wt:\n+line 0"), "{note}");
        assert!(!note.contains(&format!("+line {DIFF_LINES}\n")), "cut at the limit");
        assert!(note.contains("5 more lines - `git -C /tmp/wt diff HEAD`"), "{note}");
        assert!(note.ends_with("untracked, so not in the diff: new.rs"), "{note}");
    }

    #[test]
    fn a_long_path_keeps_its_filename() {
        let clipped = clip_front("crates/artm-agent/src/screen.rs", 20, Glyphs::default());
        assert!(clipped.ends_with("screen.rs"), "{clipped}");
        assert_eq!(clipped.chars().count(), 20, "{clipped}");
    }

    /// Whatever it is asked to draw, at whatever size, every row fits.
    #[test]
    fn no_row_is_wider_than_the_pane() {
        let mut pane = Pane::new();
        pane.set_changes(vec![
            changed(
                "a/very/deep/path/that/will/not/fit/at/all/file.rs",
                FileKind::Modified,
                Some((99_999, 99_999)),
            ),
            changed("short.rs", FileKind::Deleted, None),
        ]);
        pane.set_running(Some(
            "cargo test --workspace --all-features -- --nocapture --test-threads=1".to_owned(),
        ));
        for unicode in [true, false] {
            let glyphs = Glyphs::new(unicode);
            for height in 1..20usize {
                let lines = pane.lines(WIDE, height, Palette::default(), glyphs);
                assert_eq!(lines.len(), height, "unicode={unicode} height={height}");
                for line in &lines {
                    assert!(
                        line.len() <= usize::from(WIDE),
                        "unicode={unicode} height={height}: {:?} is {} wide",
                        line.text(),
                        line.len()
                    );
                    if !unicode {
                        assert!(
                            line.text().is_ascii(),
                            "not drawable without Unicode: {:?}",
                            line.text()
                        );
                    }
                }
            }
        }
    }
}
