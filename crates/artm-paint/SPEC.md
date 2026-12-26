# artm-paint — specification

**Status: built, and used to build the thing it draws.** A development tool, not
shipped and not installed. See [README.md](README.md).

## Scope

Compose one of artm's own screens and write it out as a picture, as plain text,
or as ANSI. It owns no layout, no styling and no vocabulary of its own.

It exists because `AGENT.md` rule 5 forbids running anything that claims a tty
from a session that matters, and both `artm attach` and `artm-agent` claim one —
so the people and agents most likely to be changing artm's interface are the
ones who cannot look at it.

## Requirements

- **It draws nothing of its own.** The input is always the `Screen` artm's own
  compositor composed, produced by driving the real interface types. A layout
  that is wrong here is wrong. This is the whole value of the tool and the
  reason it lives in the workspace: it compiles against the real types and
  breaks when they change.
- **A missing glyph looks missing.** A character the font module cannot draw is
  drawn as a hollow box, visibly, never as a space. A tool whose failure mode is
  a blank cell would make a font problem look like a layout problem.
- **Both themes, from one invocation each.** artm's chrome is indexed colours so
  the user's theme supplies the hues, and half a dark palette is unreadable on
  white. The light rendering is the cheapest check that the "colour never
  carries meaning" rule is being honoured.
- **No dependencies.** The PNG encoder and the font are written here —
  stored deflate blocks and two checksums, a 5x7 bitmap for ASCII and
  arithmetic for everything else. The workspace manifest says nothing enters the
  dependency list to save an afternoon, and a picture of a frame is not worth
  four crates and a font licence.
- **The checksums are pinned against published values.** A wrong CRC produces a
  file every viewer calls corrupt with no mention of a checksum, which is a
  failure that looks like a bug in the drawing.
- **Every scene composes at every width worth drawing in**, asserted, because
  the narrow case is the one that is usually wrong and a tool that panicked
  there could not be used to check it.

## Why the glyphs are computed rather than tabulated

Box drawing is not a picture of lines; it *is* lines. A table of which arms each
character has — `┼` is four, `┬` is three — turns into exact pixels at any cell
size with the joins meeting, because the arms are drawn to the cell's own
centre. A bitmap at 6x10 approximates every one of them. The same goes for the
blocks, the shades and the geometric shapes the status vocabulary is spelled
with: `◐` is a circle with half of it filled, and saying so in four lines
produces a better `◐` than seven bytes of bitmap.

The stroke width matters more than it looks. The first version drew a ring a
fifth of its own radius thick, which is a filled circle with a dent in it — `○`
and `●` were indistinguishable, and those two are how a run says what it is
doing.

## What it cannot tell you, and must not pretend to

One frame. Nothing about motion: whether a spinner reads as progress, whether a
redraw tears, whether the cursor lands where a hand expects. Nothing about a
real terminal's font, ligatures or cell aspect ratio. Rounded box corners render
square, because at six pixels by ten there is nothing to curve through, and that
is stated at the call site rather than hidden.

A cell holding an **interned** grapheme — a ZWJ sequence, a letter with
combining marks — draws as the missing-glyph box, because resolving one needs
the grid's private arena and a `Screen` does not carry it.

## What it found

Recorded because it is the argument for the tool, and because each of these was
invisible to a passing test suite:

| Found by looking | Caught by a test afterwards |
|---|---|
| a malformed cross glyph | no |
| `○` and `●` indistinguishable | no |
| every `»` drawn as `«` | yes, once the bug was known |
| the vendor list's long labels breaking its own columns | no |
| a paragraph running off the edge instead of wrapping | no |
| the composer floating mid-screen with blank rows under it | yes, once the bug was known |

The two in the right-hand column have regression tests now. The others are the
kind of thing a test does not think to ask, which is the gap this crate fills.

## Open decisions

- **No golden frames, deliberately.** herdr's practice — rendering correctness
  held by a purity rule and state machines tested over the real protocol, rather
  than by snapshot tests — is the right one, and a directory of approved PNGs
  would be a second source of truth that rots. The text dump exists for
  assertions; the picture is for a person.
- **The attach scenes are the real client against a scripted daemon.** An
  `artm::Attachment` over `artm::loopback`, with the handshake answered out of
  `artm-proto`'s own `accept` and the daemon's side said by a `Peer`: the
  session, the panes' contents, the session list and paths, the agent listing
  and the events that put each run in its state. The keys that open an overlay
  are typed into the loop as a terminal sends them, after the terminal's
  `CSI ? 997 ; n` report of how dark it is. The frame is the painter's front
  buffer; nothing in `src/attach.rs` draws.
  - The events go before the agent listing, because a `Started` event makes a
    roster row and the listing then says which project it is in.
  - A project's branch is read from disk, as the client does, so the scene
    writes a `.git/HEAD` for each project under the system's temporary
    directory.
  - Ages are relative to the moment of drawing, so they read the same every
    time.
  - Below the layout's minimum, `artm attach` refuses to attach, so the scene
    attaches at the minimum and reports the picture's size as a resize. What
    is drawn is then the client's own "artm needs 62x10" frame.
