//! The client's terminal: raw mode, input decoding, compositing and rendering.
//!
//! Two decisions shape this crate:
//!
//! - **Insert mode forwards bytes untouched.** artm does not decode and re-encode
//!   what the user typed; the decoder in [`input`] exists for the modal layer, and
//!   anything it does not recognise is passed through rather than swallowed. An
//!   agent CLI has to feel unproxied. A terminal's *replies* arrive on the same
//!   descriptor as the user's typing, so [`appearance`]'s two replies are
//!   decoded there too rather than by a second, private reader of one sequence.
//! - **There are two diff stages, on purpose.** The daemon's grid delta says what
//!   changed in the model; [`compositor`] says what *this* terminal needs written
//!   to it. Only the second stage knows this client's capabilities, and the two
//!   legitimately diverge on resize, reattach and resync.

pub mod ansi;
pub mod appearance;
pub mod brand;
pub mod clipboard;
pub mod compositor;
pub mod input;
pub mod line;
pub mod notify;
pub mod render;
pub mod render_prof;
pub mod tty;

pub use ansi::AnsiBackend;
pub use appearance::{Appearance, AppearanceProbe, Rgb, relative_luminance};
pub use brand::Brand;
pub use clipboard::{Copied, osc52};
pub use compositor::{Chrome, Compositor, Frame, FrameStats, FrameStyle, Restyle, Screen, Weight};
pub use input::{InputDecoder, InputEvent, MouseEvent, Wheel, bracketed_paste, encode};
pub use line::{Span, StyledLine};
pub use notify::{Notified, Protocol as NotifyProtocol};
pub use render::{NullBackend, RenderBackend, RenderOp, TermCaps};
pub use tty::{RealTerminal, TtyGuard};
