//! `artm-paint`: look at a frame without owning a terminal.
//!
//! ## Why this exists
//!
//! `AGENT.md` rule 5 forbids running anything that claims a tty from a session
//! that matters, and `artm attach` and `artm-agent` both claim one. So the
//! people and the agents most likely to be *changing* artm's interface are
//! exactly the ones who cannot look at it. Up to now the only evidence
//! available was `Ui::row_text`, which answers what a row says and nothing about
//! whether the screen reads.
//!
//! This composes the real interface — the real [`artm_agent::screen::Ui`], the
//! real [`artm_term::Compositor`] — and writes the result out as something a
//! person or an agent can open:
//!
//! ```sh
//! cargo run -p artm-paint -- agent-asking --cols 120 --rows 36 -o /tmp/f.png
//! cargo run -p artm-paint -- specimen --theme light --scale 3 -o /tmp/s.png
//! cargo run -p artm-paint -- --all --out-dir /tmp/artm-frames
//! cargo run -p artm-paint -- agent-working --format text    # to stdout
//! ```
//!
//! It draws nothing of its own. A layout that is wrong here is wrong.
//!
//! ## What it cannot tell you
//!
//! It composes one frame. Anything about *motion* — whether a spinner reads as
//! progress, whether a redraw tears, whether the cursor lands where the hand
//! expects — is outside it, and so is anything about a real terminal's font,
//! ligatures or cell aspect. Rounded box corners render square (see
//! [`font`](crate::font)). Treat it as a proof sheet, not as a terminal.

mod font;
mod png;
mod raster;
mod scenes;
mod theme;

use std::io::Write as _;
use std::path::PathBuf;

use artm_core::Size;
use clap::Parser;

use scenes::Scene;
use theme::Theme;

/// What to write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Png,
    Text,
    Ansi,
}

impl Format {
    fn parse(s: &str) -> Result<Self, String> {
        match s {
            "png" => Ok(Self::Png),
            "text" => Ok(Self::Text),
            "ansi" => Ok(Self::Ansi),
            other => Err(format!("unknown format {other:?}: expected png, text or ansi")),
        }
    }

    const fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Text => "txt",
            Self::Ansi => "ans",
        }
    }
}

#[derive(Debug, Parser)]
#[command(name = "artm-paint", version, about = "Render artm's own screens to a picture")]
struct Cli {
    /// Which screen to draw. Omit with `--all`.
    scene: Option<String>,
    /// Draw every scene.
    #[arg(long)]
    all: bool,
    #[arg(long, default_value_t = 120)]
    cols: u16,
    #[arg(long, default_value_t = 36)]
    rows: u16,
    /// Which terminal theme to pretend to be: `dark` or `light`.
    ///
    /// Draw both. artm's chrome is indexed colours so the user's theme picks the
    /// hues, and half a dark palette is unreadable on white.
    #[arg(long, default_value = "dark")]
    theme: String,
    /// Pixels per cell edge. 2 is the smallest that reads comfortably.
    #[arg(long, default_value_t = 2)]
    scale: u32,
    /// `png`, `text` or `ansi`.
    #[arg(long, default_value = "png")]
    format: String,
    /// Where to write. Defaults to stdout for text and ansi, and is required
    /// for a picture.
    #[arg(short, long)]
    out: Option<PathBuf>,
    /// Where to write with `--all`. One file per scene.
    #[arg(long)]
    out_dir: Option<PathBuf>,
}

fn main() -> std::process::ExitCode {
    match run(Cli::parse()) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            let _ =
                rustix_write(format!("artm-paint: {e}\n").as_bytes());
            std::process::ExitCode::FAILURE
        }
    }
}

/// One write to fd 2, as every other binary in this workspace does it: there is
/// no logger on the terminal by design.
fn rustix_write(bytes: &[u8]) -> std::io::Result<()> {
    std::io::stderr().write_all(bytes)
}

fn run(cli: Cli) -> Result<(), String> {
    let theme = Theme::parse(&cli.theme)?;
    let format = Format::parse(&cli.format)?;
    let size = Size::new(cli.cols, cli.rows);
    if size.cols < 20 || size.rows < 4 {
        return Err(format!("{}x{} is too small to compose anything", cli.cols, cli.rows));
    }

    if cli.all {
        let dir = cli
            .out_dir
            .ok_or_else(|| "--all needs --out-dir: one file per scene".to_owned())?;
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        for scene in Scene::ALL {
            let path = dir.join(format!("{}.{}", scene.name(), format.extension()));
            write_scene(scene, size, theme, cli.scale, format, Some(&path))?;
            report(&format!("{}\n", path.display()));
        }
        return Ok(());
    }

    let named = cli.scene.as_deref().ok_or_else(|| {
        format!("name a scene, or pass --all. One of: {}", Scene::ALL.map(Scene::name).join(", "))
    })?;
    let scene = Scene::parse(named)?;
    write_scene(scene, size, theme, cli.scale, format, cli.out.as_deref())?;
    if let Some(path) = &cli.out {
        report(&format!("{}\n", path.display()));
    }
    Ok(())
}

/// Say where a file went.
///
/// `print_stdout` is denied across the workspace and rightly: every other binary
/// here either owns a terminal or is a daemon. This one is a development tool
/// whose entire job is to tell a human where it put a file, so it is the one
/// place the lint is answered rather than obeyed — and it is answered on
/// **stderr**, so that `--format text` can pipe a frame into a diff without a
/// path landing in the middle of it.
fn report(line: &str) {
    let _ = rustix_write(line.as_bytes());
}

fn write_scene(
    scene: Scene,
    size: Size,
    theme: Theme,
    scale: u32,
    format: Format,
    out: Option<&std::path::Path>,
) -> Result<(), String> {
    let screen = scene.compose(size, theme)?;
    match format {
        Format::Png => {
            let path = out.ok_or_else(|| {
                "a picture needs --out: it is bytes, and bytes on a terminal are not a \
                 picture"
                    .to_owned()
            })?;
            let bytes = raster::to_png(&screen, theme, scale).to_png();
            std::fs::write(path, bytes).map_err(|e| format!("{}: {e}", path.display()))
        }
        Format::Text | Format::Ansi => {
            let text = if matches!(format, Format::Text) {
                raster::to_text(&screen)
            } else {
                raster::to_ansi(&screen)
            };
            match out {
                Some(path) => {
                    std::fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))
                }
                None => {
                    std::io::stdout().write_all(text.as_bytes()).map_err(|e| e.to_string())
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_format_name_round_trips() {
        for (name, f) in [("png", Format::Png), ("text", Format::Text), ("ansi", Format::Ansi)] {
            assert_eq!(Format::parse(name), Ok(f));
        }
        assert!(Format::parse("jpeg").is_err());
    }

    /// Every scene, at the default size, through the whole pipeline. This is the
    /// regression test for the tool itself: it fails if a scene stops
    /// composing, if the rasteriser panics on a glyph, or if the PNG stops
    /// being a PNG.
    #[test]
    fn every_scene_rasterises_to_a_png_in_both_themes() {
        let size = Size::new(120, 36);
        for scene in Scene::ALL {
            for theme in [Theme::Dark, Theme::Light] {
                let screen = scene.compose(size, theme).expect("composed");
                let bytes = raster::to_png(&screen, theme, 2).to_png();
                assert_eq!(&bytes[1..4], b"PNG", "{} is not a PNG", scene.name());
                assert!(bytes.len() > 1000, "{} came out suspiciously small", scene.name());
            }
            let screen = scene.compose(size, Theme::Dark).expect("composed");
            let text = raster::to_text(&screen);
            assert_eq!(
                text.lines().count(),
                usize::from(size.rows),
                "{} drew the wrong number of rows",
                scene.name()
            );
        }
    }
}
