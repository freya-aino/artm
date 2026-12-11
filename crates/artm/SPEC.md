# artm — specification

**Status: to-be, and built.** Every verb in the table below is served,
`attach` included. See [README.md](README.md) for what exists and for the
gaps that remain inside it — most of the keymap, and a lease the wire cannot
yet describe.

## Scope

The user-facing binary: the CLI, the interactive client that attaches to a
session, and the pooled-MCP stdio shim.

It owns no agent state. Everything it displays comes from
[artmd](../artmd/SPEC.md) over the socket, and everything it does to the user's
terminal goes through [artm-term](../artm-term/SPEC.md).

## Attach

The interactive path, in order:

1. Take stdin into raw mode with a `TtyGuard`. A non-tty is refused with a
   message telling the user what to run instead (`artm ls`), not by producing an
   unusable session.
2. Connect to `socket_path()`. A missing socket means either no daemon or a
   protocol major mismatch; with `daemon.autostart` the client starts one, and
   otherwise says which it was.
3. Handshake, offering this terminal's real capabilities. **Capabilities are
   negotiated here, not inferred from `$TERM`** — artm is routinely run inside
   ssh inside another multiplexer.
4. Feed arriving `GridDelta`s and `Snapshot`s into a `Grid` per pane, compose
   with `Compositor`, render with `AnsiBackend`.
5. Forward input. In insert mode, **bytes go through untouched**; the decoder
   serves the modal layer only.
6. On exit, by any path including a panic, restore the terminal.

> **This was the glue that did not exist**, and `src/attach.rs` is now it.
> Steps 1-6 are implemented and the loop is driven against the real daemon by
> `crates/artmd/tests/socket.rs`. Two deviations from the list above, both
> deliberate and both recorded in the module's own doc: the descriptor handed
> to `TtyGuard` is a duplicate of stdin rather than artm-term's `enter_stdin`,
> because `tests/safety.rs` forbids naming that function in this crate; and the
> daemon is started into its own **process group** rather than its own session,
> because `setsid` needs `pre_exec` and this crate forbids `unsafe` — a daemon
> claims no terminal, so it does not need to lead a session, and the group is
> what keeps a `^C` in the client's terminal from reaching it.
>
> `daemon.autostart` is honoured, for `attach` only. A verb that merely reports
> state must not start a daemon in order to tell you it has no sessions.

Resize: `SIGWINCH` must reach the daemon as a resize message, and the daemon's
authoritative new geometry must come back as a snapshot rather than being
assumed locally.

> **The signal is not used.** `rustix::process::sigaction` is `unsafe` and this
> workspace forbids `unsafe` outside artm-pty, so the size is re-measured on
> every wake and the poll carries a 100 ms ceiling. The requirement that
> matters — the daemon hears about the resize, and its answer rather than local
> arithmetic is what gets drawn — holds; the latency does not. The size sent is
> the *shell pane's*, not the terminal's, because the three-pane layout is the
> client's and the daemon reflows the agent's shell to whatever size it is
> given.

Detach must leave every agent running. A client crash must be indistinguishable,
from the daemon's side, from a clean detach.

## Nesting

A client **must not** attach a terminal to the session that terminal is a pane
of. It must refuse before it claims the terminal or starts a daemon, and the
refusal must name the session it is inside and an action the user can take.

Attaching from inside a pane to a **different** session **must keep working**.
It is a real workflow — a session per worktree, moved between from whichever one
is open — and it is not what this rule is about.

The client knows it is inside a pane from `$ARTM_SESSION`
(`artm_proto::SESSION_ENV`), which the daemon exports into every pane it spawns
and whose value is the session's name. That makes the variable a contract
between the two binaries, which is why its name lives in artm-proto beside the
socket path rather than in either of them.

> **Why a refusal and not a repair**, since the obvious reading of "artm inside
> artm" is that it should merely look odd. Three separate mechanisms were
> observed, and the third has no fix:
>
> 1. **The geometry collapses.** The size a client sends is its shell pane's,
>    about a third of its terminal, and [artmd](../artmd/SPEC.md#session-geometry)
>    applies it to the whole session. A nested client's terminal *is* a pane of
>    that session, so the size it measures is a function of the size it just
>    sent: each round divides by three, and two rounds from a 240-column
>    terminal leave the session under `MIN_COLS`, at which point the nested
>    client stops drawing *and* stops resizing. The outer client never puts the
>    size back, because it re-sends only when its own terminal changes.
> 2. **The pane renders itself.** The nested client draws its shell column from
>    the grid of the pane it writes into. That converges rather than amplifies —
>    the recursion is clipped by the column — but what it converges on is a
>    picture of a picture of nothing.
> 3. **Keystrokes stop reaching a shell.** The nested client holds the pane's
>    pty in raw mode, so keys the outer client forwards to that pane are read by
>    the *inner* client's router. Nothing echoes and nothing runs; and once the
>    pane's shell eventually exits, the daemon answers every further keystroke
>    with "pane … has no child to type into", which is how the bug was first
>    reported.
>
> Fixing (1) alone leaves (3), and (3) is not a bug but a fact: one terminal,
> one owner. `tmux` reaches the same conclusion and says so in the same shape.

A pane whose child has exited is a related and separate case: the client
**must** answer typing into it itself, naming the exit and a way out, rather
than relaying the daemon's per-keystroke refusal.

## CLI surface

These verbs are already referred to by doc comments and tests elsewhere in the
workspace, so they are specified rather than optional:

| Command | Does |
|---|---|
| `artm` | No verb at all: attach, starting a daemon and creating a session if there is none |
| `artm attach [target]` | Attach to a session; with no target, the most recently *active* one |
| `artm ls` | List sessions, windows, panes and run states. Works without a tty |
| `artm trust [--allow-exec] <path>` | Approve a project config; `--allow-exec` is a separate grant |
| `artm config dump [--origin]` | Print the merged configuration; `--origin` names the file and line behind every value |
| `artm harness lint <transcript>` | Replay a transcript through a harness's rules and print the state timeline |
| `artm dash` | Monitoring view: run states only, no cell content |
| `artm mcp-shim` | The pooled-MCP stdio relay (below) |

Requirements:

- Every command that can run without a terminal **must**, so artm is scriptable.
- `artm ls` and `artm dash` subscribe to the monitoring topics and request **no
  terminal content**, which is what makes them cheap.
- A refused handshake must print the actionable message the protocol produced,
  not a raw code.
- Errors name the file, the rule or the session that caused them.

## The MCP shim

For pooled servers, artm inserts `artm mcp-shim` as the agent's MCP server
command. The shim is a **plain JSON-RPC stdio relay**: it reads framed JSON-RPC
on stdin, forwards to the pooled server, and relays replies back.

It deliberately uses **no MCP SDK**, which is what kept the daemon free of an
async runtime.

> **This whole section describes something that no longer exists.** MCP
> brokering was deleted with `artm-agent`
> ([ADR-0031](../../SPEC.md#adr-0031--drop-mcp-brokering)): artm makes the model
> call itself now, so tools are its own concern rather than something to inject
> into a child process it does not control. The justification above is dead
> twice over, because the no-async-runtime rule it appeals to was also retired
> ([ADR-0033](../../SPEC.md#adr-0033--tokios-current-thread-scheduler-with-a-localset)).
> Deleting the `mcp-shim` subcommand from this spec, and from the CLI surface it
> lists, belongs to this crate's own pass; it is flagged here rather than done
> quietly by a documentation sweep.

The shim must be transparent: an agent must not be able to tell it is talking
through a relay, and a relay failure must surface as a server error the agent
can report, not as a hang.

## Open decisions

- Nothing here is implemented, so every dependency this crate declares
  (`artm-core`, `artm-config`, `artm-grid`, `artm-proto`, `artm-term`, `clap`,
  `serde_json`, `tracing`, `tracing-subscriber`) is currently unused.
- Logging goes through `tracing-subscriber`, but a client in raw mode must not
  write log lines onto the composed screen: logs go to a file or to stderr
  *before* raw mode is entered, never to the alternate screen.
