# artm-paint

**Look at one of artm's screens without owning a terminal.**

A development tool. It composes a real artm interface — the real
`artm_agent::screen::Ui`, the real `artm_term::Compositor` — and writes the
frame out as a picture, as plain text, or as ANSI.

```sh
cargo run -p artm-paint -- agent-asking --cols 120 --rows 36 -o /tmp/f.png
cargo run -p artm-paint -- specimen --theme light --scale 3 -o /tmp/s.png
cargo run -p artm-paint -- --all --out-dir /tmp/artm-frames
cargo run -p artm-paint -- agent-working --format text      # to stdout
```

## Why it exists

`AGENT.md` rule 5 forbids running anything that claims a tty from a session you
care about, and `artm attach` and `artm-agent` both claim one. So the people and
agents most likely to be *changing* artm's interface are exactly the ones who
cannot look at it. The evidence available before this was `Ui::row_text`, which
answers what a row says and nothing about whether the screen reads.

It earned itself immediately. In its first three runs it found a malformed cross
glyph, state circles too thick to tell apart, box-drawing corners that were
fine, chevrons drawn **backwards** — every `»` rendering as `«` — a vendor list
whose long labels broke its own columns, a paragraph that ran off the edge
instead of wrapping, and a composer floating in the middle of the screen with
blank rows under it. Only the last two were caught by any test afterwards,
because the others are things a test does not think to ask.

## It draws nothing of its own

The input is always the `Screen` artm's own compositor composed. A layout that
is wrong here is wrong. That is the whole value, and it is why the tool lives in
the workspace rather than beside it: it compiles against the real types and
breaks when they change.

## No dependencies

The PNG encoder is sixty lines (`png.rs`): stored deflate blocks, a CRC-32 and
an Adler-32, both pinned against published check values. The font is a 5x7
bitmap for ASCII plus **arithmetic** for everything else (`font.rs`) — box
drawing is not a picture of lines, it is lines, so `┼` comes out exact at any
cell size, and `◐` is a circle with half of it filled.

That is deliberate rather than clever. The workspace manifest says nothing
enters the dependency list to save an afternoon, and a picture of a frame is not
worth four crates and a font licence.

## What it cannot tell you

One frame. Nothing about motion — whether a spinner reads as progress, whether a
redraw tears, whether the cursor lands where a hand expects. Nothing about a
real terminal's font, ligatures or cell aspect. Rounded box corners render
square, because at six pixels by ten there is nothing to curve through.

A proof sheet, not a terminal.

## Scenes

| Name | What it shows |
|---|---|
| `specimen` | every glyph the font can draw, and the 16-colour palette |
| `agent-working` | the chat mid-run, with a failed command and its output |
| `agent-asking` | the model waiting on a person — the state the product exists to surface |
| `agent-failed` | a run artm stopped |
| `agent-empty` | a chat with nothing in it |
| `agent-setup` | no credential: the vendor list, which is what opens instead of an error |
| `agent-finished` | a run the model said it finished, with the end card |
| `attach` | `artm attach`: two projects in the sidebar, an agent in every state, the waiting one open |
| `attach-keys` | the same, with the key menu open (`<C-Space> ?`) |
| `attach-dashboard` | the same, with the dashboard open (`<C-Space> D`) |
| `attach-toast` | the same, with a note as a toast over the view (`<C-Space> }` with no worktrees) |
| `attach-elsewhere` | the same, with the cursor on an agent in the other project |

`--theme light` draws the same frame as a light terminal would. **Draw both.**
artm's chrome is indexed colours so the user's theme supplies the hues, and half
a dark palette is unreadable on white — the light rendering is the fastest way
to check that the "colour never carries meaning" rule is being honoured.
