# artm-agent — specification

**Status: built, and it has never called a model.** The chat, the composer, the
loop and the state reporting are implemented and tested; the live path — a
terminal, a forked shell in a sandbox, a request to a provider — is assembled
from pieces that are each tested elsewhere and has never been watched working.
See [README.md](README.md).

## Scope

One agent: one model, one conversation, one thread of work, in a worktree and a
sandbox of its own, with a **chat** as its interface. It is a process you can
run in a bare terminal, and the thing a multiplexer spawns and herds.

It owns the turn loop, the credential, the sandbox and the worktree for its own
agent. It owns no sessions, no panes and no other agents; the multiplexer owns
those, and this process does not know whether one is watching.

## ADR-0038 — the harness is a process, and its interface is a chat

**Status: accepted.**

**Decision.** artm's own agent runs in its own process, started like any other
`[[harness]]`, and what it shows you is a transcript and a line to type in
rather than a shell.

**Why a process.** [ADR-0030](../../SPEC.md#adr-0030--artm-is-the-harness-not-a-driver-of-harnesses)
made artm the harness, and the daemon grew the turn loop because that was where
the pty was. Three things come from moving it out, and the third is the one that
settles it:

1. **The isolation goes where the agent is.** A process that owns its worktree,
   its sandbox and its shell can be reasoned about on its own and killed on its
   own, and the thing that kills it does not have to know what a turn is.
2. **artm's own agent goes through the same door as everybody else's.** It is a
   configured harness that reports its state
   ([ADR-0036](../artm-proto/SPEC.md#adr-0036--a-harness-reports-its-own-state-artm-never-infers-one)),
   so the multiplexer has one way to herd agents instead of a special case and
   a general case — and it is the general case that rots when there is a
   special one.
3. **There is no turn protocol to design.** `artm-proto`'s
   [ADR-0023](../artm-proto/SPEC.md#adr-0023--reserve-the-turn-protocols-bits-without-designing-its-messages)
   reserved eight feature bits for answering a question, the turn stream and
   the shell lease, and deliberately specified none of it because nobody knew
   what the conversation between client and daemon looked like. With the
   conversation *inside* the harness there is no such conversation to specify:
   this process owns the transcript and the composer, and a multiplexer mirrors
   its pane like any other. The bits stay unspent, and that is a design
   simplification nobody has to maintain.

**Why a chat.** The thing a person does with an agent is talk to it: say what is
wanted, read what it did, answer what it asks. A shell is what the *agent* does
that with, and showing it instead was showing the tool rather than the work. The
transcript is also the one view that is the same for every harness, which is
what makes the multiplexer's job uniform.

**What it costs.** You cannot watch the agent's shell live from here, and
`artm-shell`'s framing means its output arrives a turn at a time rather than a
byte at a time. The multiplexer's view of a pane is where live bytes are, and a
`$SHELL` beside the chat is a split this interface does not have.

## The chat

- **Every line says who it came from**, in one column: the person, the model's
  prose, a command, a question, an end, artm's own voice. A transcript that
  needs parsing is a transcript read slowly, and it is read in a hurry.
- **Elision is counted and visible.** A command's output keeps a head and a
  longer tail — what was attempted is at the start, what went wrong at the end
  — with `… N lines elided` between them. Quietly showing the first eight lines
  of a test run is a lie about what happened.
- **Text from the agent's shell is sanitised on the way in.** It is arbitrary
  bytes from a program artm did not write; control characters are **stripped,
  not escaped**, because there is no legitimate reason for one to be in a
  transcript line, and what is left stays visible as the text it now is.
- **Nothing is drawn wider than the terminal**, at any width, and the composer
  scrolls under the cursor rather than wrapping: a composer that changed height
  as you typed would move the transcript under the reader's eye.
- **Almost no colour.** This workspace's rule is that a distinction a reader
  must not miss is a different glyph and not a dimmer colour, because a user in
  a light terminal cannot see the colour. The one use of it is pushing the
  status row back, where losing it costs nothing.

## The loop

- The run, the provider and the shell live in a **task**; the interface owns the
  transcript and the composer; between them are two channels. A turn is an
  `await` that can last minutes and borrows all three mutably, so an interface
  that called into it could not read a keystroke until the model answered.
- **A question spends nothing.** The loop blocks on the control channel while a
  person is being waited for, which is the one place in artm where waiting is
  free.
- **A message typed while the agent is working is refused out loud.** A
  keystroke that disappears cannot be told from one artm never received.
- **A state is announced once per change**, not once per turn: a report is a
  transition, and a harness that reconnected to the daemon every turn would be
  a connection storm.
- **A control is honoured between turns.** An interrupt that arrives mid-turn
  takes effect when that turn ends. The thing that stops a runaway *command* is
  the turn deadline and the interrupt ladder inside `artm-shell`, which owns the
  pty; sharing the shell with the interface to do better would mean two owners
  of one pty, which is the failure `artm-shell`'s lease exists to prevent.
- **artm being wrong ends the loop.** A credential that cannot be read or a
  malformed conversation will not fix itself on turn two, and retrying would
  spend a user's money on artm's mistake.

## Starting

- **A worktree of its own by default.** An agent editing the tree you are
  working in is the failure this product exists to avoid. `--no-worktree` is
  how a user says they meant it; a repository that cannot provide one is a
  refusal naming the cause and that flag.
- **Exactly one thing makes that worktree.** Started by hand, this process
  does, because nobody else will. Started by the multiplexer, the multiplexer
  does — it is the thing that knows which repository a project is and can
  refuse before anything is spawned — and the configured command then carries
  `--no-worktree`, which is why the shipped `[[harness]]` entry has it beside
  `worktree = true`. Both making one is two worktrees for one agent, and the
  second would be branched off the first.
- **Everything fallible happens before the terminal is claimed**: the
  configuration, the credential, the worktree, the sandbox plan. A harness that
  cannot start says so on an ordinary terminal, rather than flashing an
  alternate screen and dying in it.
- **One process is one agent.** The control FIFO is an `OwnedFd` that is taken
  when the agent starts, so a second start is a refusal by construction rather
  than by comment.
- **A terminal is not optional** and the refusal says so, because "inappropriate
  ioctl for device" is true and useless.
- **The first message is the task** when the command line gave none: a run needs
  an objective, and this is how a chat that opens empty acquires one.

### The hook points this process owns

`run.pre_start`, `run.post_finish`, and `worktree.post_create` when this process
made the worktree. The rules, in the order they matter:

- **`run.*` runs inside the run's own sandbox**, through the profile this
  process's bash gets. That is `artm-config`'s requirement and it is the
  interesting half of the contract: a hook that could reach further than the
  commands it precedes would be a hole in the sandbox shaped like a
  configuration key.
- **`worktree.post_create` runs on the host**, because its purpose is to touch
  the worktree that was just made — `direnv allow`, `npm ci`, a symlink into a
  shared cache — and a sandbox whose job is to hide the host would hide exactly
  what the hook is for. That is why those points are gated on exec trust rather
  than merely sandboxed.
- **This process does not ask the trust store.** `artm-config` strips
  `[[hook]]` from a project layer that was not trusted with exec, so an entry
  that survived into the loaded configuration came from the user's own
  configuration or from a project they granted exec to. Asking again would be
  asking a question already answered, and answering it conservatively would
  silently drop a hook the user had just permitted.
- **`${branch}` is empty when this agent did not choose a branch**, rather than
  whatever `HEAD` happened to be. A hook receiving a plausible wrong answer is
  worse than one receiving an obviously absent one.
- **`run.post_finish` runs after the terminal is given back**, and its
  `${state}` is the last state the loop *saw* — `Unknown` for a chat that was
  never given an objective, `Failed` when artm itself failed. Not a verdict
  computed here: this crate reports what it was told, which is the whole of
  [ADR-0036](../artm-proto/SPEC.md#adr-0036--a-harness-reports-its-own-state-artm-never-infers-one).
- **A failing hook does not rewrite the run's outcome.** The terminal is
  restored first, then this process's own result decides its exit, then the
  hook's. `on_failure = "fail"` is still honoured — it is the user asking to
  hear about it — but a `post_finish` hook cannot turn a finished run into a
  failed one.

## Reporting

- Outside artm every report is a **no-op**: a harness you cannot run in a bare
  terminal is a harness you cannot debug.
- A report is a **connection, not a session** — connect, handshake, one message,
  hang up — and the reply is read, because a report that got no answer cannot be
  told from one that was dropped.
- It negotiates `AGENT_STATE` and nothing else, so a reader of the handshake can
  tell a harness from a client.
- It always reports `Confidence::Certain`, which is the whole difference between
  this harness and a shim: this one is *told* what it is doing by the model it
  drives.
- **A failed report never stops the agent.** It is said once in the transcript
  and the run carries on.

## Open decisions

- **Scrollback has no search and copy mode has no keys here.** The transcript is
  a `Vec<String>` and the only motions are page up and page down. A chat whose
  history you cannot search is a chat you re-read; the shape of the answer is
  `artm`'s own copy mode, which is also unbuilt.
- **One line of input.** `Enter` submits, so a multi-line message needs a key
  this does not bind yet. The composer deliberately does not grow history
  browsing: `Up` belongs to the transcript.
- **No per-turn streaming.** `artm-provider` assembles a whole response before
  returning it, so prose appears a turn at a time rather than a word at a time.
  Changing that is a provider decision, not an interface one.
