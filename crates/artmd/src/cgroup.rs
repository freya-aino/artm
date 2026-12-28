//! One cgroup v2 leaf per run: the host lever [ADR-0039] puts in this daemon.
//!
//! A run's commands are written by a model, and until this module existed they
//! were bounded by `bwrap`'s namespaces and by nothing else — no memory bound,
//! no pids bound, and no way to reclaim what a detached job left running. The
//! [run's cgroup](../../SPEC.md) is the obligation; this is it.
//!
//! ## Why here and not in the agent
//!
//! Not a preference. [ADR-0039]'s rule 2 is that **reclamation goes where
//! survival is guaranteed**: an agent cannot clean up after being `SIGKILL`ed,
//! and this daemon outlives every agent by design. The agent self-applies what
//! only it can (`seccomp`, Landlock); the daemon holds the levers that work
//! from outside. A cgroup is a lever. A filter is policy, and policy about a
//! model's command is not this daemon's.
//!
//! ## The shape, and what is pure
//!
//! Every decision here is a pure function of strings and paths —
//! [`Bounds::writes`] produces the file contents, [`Controllers::parse`] reads
//! what a host delegates, [`choose_base`] picks the directory leaves go in,
//! [`parse_peak`] reads a counter back — and the I/O is a thin shell over them
//! in [`HostLeaves`]. That is the same split `artm-shell` draws between its
//! state machine and its driver, and it is what lets the interesting part be
//! tested on a machine with no cgroup delegation at all.
//!
//! ## Why membership is joined by the child, not written by the daemon
//!
//! Membership is inherited, so the leaf must contain the agent **before the
//! agent spawns anything**. Writing the child's pid from here, after
//! `Command::spawn` returns, is a race the kernel will not report: an agent
//! that forked in that window has descendants outside the bound, which is the
//! failure that looks like it worked. So the daemon hands
//! [`artm_pty::PtyConfig::cgroup`] the leaf and the child writes `0` to
//! `cgroup.procs` between `fork` and `exec`, where `0` means *the writing
//! process* and nothing has been spawned yet.
//!
//! ## Degrading, and the one case that refuses instead
//!
//! A host that delegates no controllers — a container, a `cgroup v1` machine,
//! a session whose scope cannot be built in — gets a warning and an unbounded
//! run, because refusing to start agents on such a host would make artm
//! useless there and the bound artm applies by default is its own idea rather
//! than the user's. A bound the **user wrote down** is different: a
//! `run.memory_max` that cannot be applied is a policy that silently did not
//! happen, so the spawn is refused naming the key. That asymmetry is
//! [`artm_config::schema::RunConfig::has_explicit_bounds`]'s whole reason for
//! existing.
//!
//! [ADR-0039]: ../../../SPEC.md

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use artm_core::Key as _;
use artm_core::RunId;

/// Where cgroup v2 is mounted on every system artm supports.
pub const CGROUP_ROOT: &str = "/sys/fs/cgroup";

/// What this daemon's own cgroup is read from.
pub const SELF_CGROUP: &str = "/proc/self/cgroup";

/// The prefix every leaf artm creates carries.
///
/// It is what makes a sweep possible: a daemon that died without reclaiming
/// leaves them behind, and the next one must be able to tell its own litter
/// from somebody else's cgroups. Nothing else in a delegated subtree is
/// allowed to look like this.
pub const LEAF_PREFIX: &str = "artm.run-";

/// The bounds one run's leaf is given.
///
/// Derived from configuration once per spawn rather than held, for the reason
/// `RunSettings` is: a reload must not change a bound under a run that is
/// already inside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    pub memory_max: Option<u64>,
    pub swap_max: Option<u64>,
    pub pids_max: Option<u32>,
    pub cpu_percent: Option<u32>,
    /// `memory.oom.group`: kill the leaf as a unit rather than one process.
    pub oom_group: bool,
}

impl Default for Bounds {
    fn default() -> Self {
        Self {
            memory_max: None,
            swap_max: None,
            pids_max: Some(artm_config::schema::DEFAULT_PIDS_MAX),
            cpu_percent: None,
            oom_group: true,
        }
    }
}

/// `cpu.max`'s period, in microseconds. The kernel's own default.
const CPU_PERIOD_US: u32 = 100_000;

impl Bounds {
    /// The bounds `[run]` asks for, plus artm's own floor.
    ///
    /// Two things are artm's rather than the user's and are therefore applied
    /// whether or not anything was configured: `memory.oom.group`, because a
    /// run that dies in part produces a guess and
    /// [`artm_core::Confidence`] says artm does not trade in those, and a
    /// `pids.max` floor, because a fork bomb is a model-written command's
    /// cheapest accident.
    #[must_use]
    pub fn from_config(cfg: &artm_config::schema::RunConfig) -> Self {
        Self {
            memory_max: cfg.memory_max.map(|b| b.0),
            // Unset means 0 *when there is a memory bound to thrash against*
            // and nothing otherwise. The argument is in the schema, next to
            // the key, and it is this project's own incident.
            swap_max: match (cfg.memory_swap_max, cfg.memory_max) {
                (Some(b), _) => Some(b.0),
                (None, Some(_)) => Some(0),
                (None, None) => None,
            },
            pids_max: Some(cfg.pids_max.unwrap_or(artm_config::schema::DEFAULT_PIDS_MAX)),
            cpu_percent: cfg.cpu_percent,
            oom_group: true,
        }
    }

    /// The `(file, contents)` pairs to write, in the order they must be
    /// written.
    ///
    /// Pure, because this is the part worth testing: a bound written to the
    /// wrong file, or in the wrong units, is a bound that silently does not
    /// apply. `memory.max` precedes `memory.swap.max` so a reader of the leaf
    /// never sees a swap bound with no memory bound above it, and
    /// `memory.oom.group` comes last of the memory writes because it is only
    /// meaningful once there is a limit to hit.
    #[must_use]
    pub fn writes(&self) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        if let Some(n) = self.memory_max {
            out.push(("memory.max", n.to_string()));
        }
        if let Some(n) = self.swap_max {
            out.push(("memory.swap.max", n.to_string()));
        }
        if self.oom_group {
            out.push(("memory.oom.group", "1".to_owned()));
        }
        if let Some(n) = self.pids_max {
            out.push(("pids.max", n.to_string()));
        }
        if let Some(pct) = self.cpu_percent {
            // quota over period, both microseconds: 100% is one core for the
            // whole period. Saturating rather than wrapping — a percentage
            // large enough to overflow is a configuration mistake, not a
            // request for a negative quota.
            let quota = u64::from(pct).saturating_mul(u64::from(CPU_PERIOD_US) / 100);
            out.push(("cpu.max", format!("{quota} {CPU_PERIOD_US}")));
        }
        out
    }

    /// Which controllers these bounds need.
    #[must_use]
    pub const fn needs(&self) -> Controllers {
        Controllers {
            memory: self.memory_max.is_some() || self.swap_max.is_some() || self.oom_group,
            pids: self.pids_max.is_some(),
            cpu: self.cpu_percent.is_some(),
            io: false,
        }
    }
}

/// Which controllers a directory makes available to its children.
///
/// Read from `cgroup.subtree_control`, which is the question that decides
/// whether a leaf created under it can be bounded at all. A directory's own
/// `cgroup.controllers` answers a different question — what its parent granted
/// *it* — and confusing the two is how this gets written wrong.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Controllers {
    pub memory: bool,
    pub pids: bool,
    pub cpu: bool,
    pub io: bool,
}

impl Controllers {
    /// Parse a space-separated controller list.
    #[must_use]
    pub fn parse(s: &str) -> Self {
        let mut out = Self::default();
        for word in s.split_whitespace() {
            match word {
                "memory" => out.memory = true,
                "pids" => out.pids = true,
                "cpu" => out.cpu = true,
                "io" => out.io = true,
                _ => {}
            }
        }
        out
    }

    /// Whether everything `needed` asks for is available here.
    #[must_use]
    pub const fn covers(&self, needed: Self) -> bool {
        (!needed.memory || self.memory)
            && (!needed.pids || self.pids)
            && (!needed.cpu || self.cpu)
            && (!needed.io || self.io)
    }

    /// What is asked for and not available, named for a sentence a user reads.
    #[must_use]
    pub fn missing(&self, needed: Self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if needed.memory && !self.memory {
            out.push("memory");
        }
        if needed.pids && !self.pids {
            out.push("pids");
        }
        if needed.cpu && !self.cpu {
            out.push("cpu");
        }
        if needed.io && !self.io {
            out.push("io");
        }
        out
    }

    /// Whether anything at all is available.
    #[must_use]
    pub const fn any(&self) -> bool {
        self.memory || self.pids || self.cpu || self.io
    }
}

/// Where a daemon whose own cgroup is `own` may build run leaves.
///
/// Two candidates, in order, and the second is the one that happens on a
/// systemd user session:
///
/// 1. **`own` itself**, if it already enables controllers for its children. A
///    daemon in a cgroup set up that way is unusual — the kernel forbids a
///    cgroup from having both member processes and controller-enabled children
///    — but if a host arranged it, it is the tidiest place.
/// 2. **`own`'s parent**, if *it* enables them. This is the ordinary case:
///    `artmd` runs inside `…/app.slice/some.scope`, the scope delegates
///    nothing, and `app.slice` delegates `cpu io memory pids`. Leaves then sit
///    beside the daemon's own scope rather than inside it, which is also why
///    they carry [`LEAF_PREFIX`]: they are in a directory artm does not own.
///
/// Neither is restructured. artm does **not** move the daemon into a
/// sub-cgroup to enable controllers above it: that would reorganise a tree the
/// daemon shares with a terminal and every other process in the session, and a
/// multiplexer that rearranges your login session to bound a build has
/// overstepped. A host that cannot answer gets an unbounded run and a sentence.
///
/// `subtree_control` answers with the controllers a candidate enables for its
/// children, or `None` when the directory cannot be read at all.
pub fn choose_base(
    own: &Path,
    subtree_control: impl Fn(&Path) -> Option<Controllers>,
    needed: Controllers,
) -> Option<(PathBuf, Controllers)> {
    let mut best: Option<(PathBuf, Controllers)> = None;
    for candidate in [Some(own), own.parent()].into_iter().flatten() {
        let Some(have) = subtree_control(candidate) else { continue };
        if have.covers(needed) {
            return Some((candidate.to_path_buf(), have));
        }
        // Partial is kept rather than returned: the next candidate may cover
        // everything, and a leaf that can bound pids but not memory is still
        // better than no leaf at all.
        if have.any() && best.is_none() {
            best = Some((candidate.to_path_buf(), have));
        }
    }
    best
}

/// Whether a directory the sweep found is artm's own, empty, unclaimed litter.
///
/// Three conditions, and each one is a way to destroy something:
///
/// 1. **artm's prefix.** A delegated subtree holds other people's cgroups, and
///    this daemon creates its leaves beside them.
/// 2. **No live run claims it.** The list comes from the run table, after the
///    state file has been read.
/// 3. **Nobody is in it.** Belt and braces over condition 2: `live` is
///    assembled from a restored state file, and a predicate that *cannot* kill
///    an agent is worth more than one that is merely correct today. It is also
///    why a sweep never writes `cgroup.kill` — an empty cgroup has nothing to
///    kill, and a non-empty one is not the sweep's to touch.
#[must_use]
pub fn is_litter(name: &str, occupied: bool, live: &[String]) -> bool {
    name.starts_with(LEAF_PREFIX) && !occupied && !live.iter().any(|l| l == name)
}

/// The name of the cgroup this daemon moves *itself* into inside a container.
///
/// Only ever created at the root of a cgroup namespace. See
/// `adopt_namespace_root`, which is private, so this is a name rather than a
/// link: `cargo doc` refuses a public item linking into a private one.
pub const SUPERVISOR_LEAF: &str = "artm.supervisor";

/// Make a container's cgroup namespace root usable, by stepping out of it.
///
/// **Container-only by construction, and that is the safety argument.** The
/// kernel's no-internal-processes rule says a cgroup may have member processes
/// *or* controllers enabled for its children, not both — and a cgroup namespace
/// root is an ordinary cgroup wearing the name `/`, so the rule applies to it
/// and the write fails with `EIO` while this daemon is sitting in it. The
/// delegation recipe for that is to move the supervisor into a leaf of its own
/// and enable controllers above it, which is what this does.
///
/// On a systemd host `/proc/self/cgroup` never reads `/` — a daemon is in a
/// scope, a service or a session — so this cannot fire there. That matters more
/// than it looks: the same move against a session's slice would reorganise the
/// cgroup tree the user's terminal lives in, which artm
/// [deliberately refuses to do](choose_base). Here the tree is artm's own
/// container and there is nobody else in it.
///
/// Moving this process does not move what it has already spawned, which is why
/// it happens at startup: at that point the daemon has no children.
fn adopt_namespace_root(
    root: &Path,
    own: &str,
    needed: Controllers,
) -> Option<(PathBuf, Controllers)> {
    if own.trim() != "/" {
        return None;
    }
    let available =
        Controllers::parse(&std::fs::read_to_string(root.join("cgroup.controllers")).ok()?);
    let mut wanted = String::new();
    for (name, on) in [
        ("memory", needed.memory && available.memory),
        ("pids", needed.pids && available.pids),
        ("cpu", needed.cpu && available.cpu),
    ] {
        if on {
            if !wanted.is_empty() {
                wanted.push(' ');
            }
            wanted.push('+');
            wanted.push_str(name);
        }
    }
    if wanted.is_empty() {
        return None;
    }
    // Out of the root first, or the write below is `EIO`. `0` is cgroup v2's
    // word for the writing process.
    let supervisor = root.join(SUPERVISOR_LEAF);
    if let Err(e) = std::fs::create_dir(&supervisor)
        && e.kind() != std::io::ErrorKind::AlreadyExists
    {
        tracing::debug!(dir = %supervisor.display(), error = %e, "no supervisor cgroup");
        return None;
    }
    if let Err(e) = std::fs::write(supervisor.join("cgroup.procs"), b"0") {
        tracing::debug!(error = %e, "this daemon could not step out of its namespace root");
        return None;
    }
    std::fs::write(root.join("cgroup.subtree_control"), wanted.as_bytes()).ok()?;
    let now =
        Controllers::parse(&std::fs::read_to_string(root.join("cgroup.subtree_control")).ok()?);
    tracing::info!(
        supervisor = %supervisor.display(),
        controllers = %wanted,
        "this daemon moved itself out of its cgroup namespace root so runs can be bounded"
    );
    now.any().then(|| (root.to_path_buf(), now))
}

/// The directory a run's leaf gets.
#[must_use]
pub fn leaf_name(run: RunId) -> String {
    // The slot and the generation, because a `RunId`'s `Display` hides the
    // generation and a directory name must not collide with a reused slot —
    // even though this table never reuses one, the name outlives the table.
    format!("{LEAF_PREFIX}{}-{}", run.slot(), run.generation())
}

/// Read a kernel counter that is either a number or `max`.
///
/// `None` for `max`, for an empty file, and for anything that does not parse:
/// a peak artm cannot read is a peak artm does not report, which is the
/// `Confidence` rule applied to a file instead of to a model.
#[must_use]
pub fn parse_peak(s: &str) -> Option<u64> {
    s.trim().parse().ok()
}

/// What a leaf observed, read after the run's process is gone.
///
/// `memory.peak` rather than `memory.current`: current includes reclaimable
/// page cache and is a poor measure of pressure, while the peak is an
/// out-of-band kernel counter in the same evidence class as an exit status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Peaks {
    pub memory: Option<u64>,
    pub pids: Option<u64>,
}

impl Peaks {
    /// Whether anything was read at all.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.memory.is_none() && self.pids.is_none()
    }
}

/// Why a leaf could not be made.
///
/// Carried rather than logged, because the caller decides what it costs: a
/// configured bound that cannot be applied is a refused spawn, and artm's own
/// floor is a warning. The sentence is the same either way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unbounded {
    pub reason: String,
}

impl std::fmt::Display for Unbounded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

/// The daemon's side of a run's cgroup leaf.
///
/// Injected, like the git backend and the provider probe, and for the same
/// reason: it is a thing that reaches outside the process, so both answers
/// have to be reachable in a test with no delegated subtree in sight. The
/// default is [`NoLeaves`], which bounds nothing — the right default for a
/// mechanism whose failure mode is deleting other people's cgroups.
pub trait RunCgroups: std::fmt::Debug {
    /// Make this run's leaf and return the directory a child joins it through.
    ///
    /// `Err` is honest degradation, not a crash: it names what the host could
    /// not do, and the caller decides whether that refuses the spawn.
    fn open(&mut self, run: RunId, bounds: &Bounds) -> Result<PathBuf, Unbounded>;

    /// What the leaf observed. Empty when there was no leaf.
    fn peaks(&mut self, run: RunId) -> Peaks;

    /// Kill whatever is left in the leaf and remove it.
    ///
    /// By membership rather than by pid, which is what makes it immune to the
    /// thing [ADR-0016] gave up (no PID namespace) and to the thing pids are
    /// bad at (reuse). A detached job that outlived the run's shell dies here.
    ///
    /// [ADR-0016]: ../../artm-sandbox/SPEC.md
    fn reclaim(&mut self, run: RunId);

    /// Remove leaves that belong to no live run, and say how many went.
    ///
    /// The litter of a daemon that died without reclaiming, and of a `rmdir`
    /// that raced the kernel's own teardown. Called at startup, after the
    /// state file has been read.
    ///
    /// **A sweep never kills anything.** It removes leaves that are already
    /// empty and skips every leaf with a process still in it, whatever `live`
    /// says. That is deliberate belt and braces: `live` is assembled from a
    /// restored state file, the worst available bug in this mechanism is
    /// killing an agent that was still working, and a predicate that cannot
    /// kill is worth more than a predicate that is merely correct today.
    fn sweep(&mut self, live: &[RunId]) -> usize;

    /// One line for the startup log: where leaves go, or why there are none.
    fn describe(&self) -> String;

    /// Try again to remove leaves whose `rmdir` failed, and say how many went.
    ///
    /// Called on the frame tick. A leaf `cgroup.kill`ed a moment ago is
    /// usually still `EBUSY`: the kernel tears its members down
    /// asynchronously. Without a retry such a leaf stayed until the next
    /// daemon's startup sweep. The default has nothing pending.
    fn retry_pending(&mut self) -> usize {
        0
    }
}

/// How many ticks a leaf whose `rmdir` keeps failing is retried for.
///
/// About ten seconds at the frame rate. A leaf still there after that is not a
/// teardown in progress but something holding it, and it is left to the next
/// startup sweep rather than retried forever.
pub const RMDIR_RETRIES: u32 = 600;

/// A daemon that bounds nothing.
///
/// Every test gets this, and so does a host with no delegated subtree. It is
/// not a stub standing in for missing work: an unbounded run is what artm did
/// before this module and what it still does where the kernel will not help.
#[derive(Debug, Clone)]
pub struct NoLeaves {
    reason: String,
}

impl NoLeaves {
    #[must_use]
    pub fn new(reason: impl Into<String>) -> Self {
        Self { reason: reason.into() }
    }
}

impl Default for NoLeaves {
    fn default() -> Self {
        Self::new("this daemon was not given a cgroup subtree, so no run is bounded")
    }
}

impl RunCgroups for NoLeaves {
    fn open(&mut self, _run: RunId, _bounds: &Bounds) -> Result<PathBuf, Unbounded> {
        Err(Unbounded { reason: self.reason.clone() })
    }

    fn peaks(&mut self, _run: RunId) -> Peaks {
        Peaks::default()
    }

    fn reclaim(&mut self, _run: RunId) {}

    fn sweep(&mut self, _live: &[RunId]) -> usize {
        0
    }

    fn describe(&self) -> String {
        self.reason.clone()
    }
}

/// The name of the one directory artm creates in a subtree it does not own.
///
/// Every leaf lives **inside** this, never beside the cgroups that were
/// already there. Two reasons, and the first one cost a terminal to learn:
///
/// 1. **A mistake can then only reach artm's own processes.** On a systemd user
///    session the subtree a shell-launched daemon can build in is
///    `…/app.slice` — the slice holding the user's terminal, editor and
///    everything else they have open. Creating leaves directly in it puts a
///    `cgroup.kill` one path bug away from the session. Inside a container
///    directory, the worst a bug can kill is a run.
/// 2. **Two daemons do not collide.** Run ids are minted per daemon, so
///    `artm.run-0-1` from the daemon serving one session names a different run
///    from the daemon serving another. The container carries the session name,
///    so their leaves cannot be each other's.
#[must_use]
pub fn container_name(session: &str) -> String {
    // A cgroup directory name may not contain `/`, and a session name is a
    // user's string. Everything that is not obviously safe becomes `-`, which
    // can collide in principle and cannot escape the directory, which is the
    // trade worth making here.
    let safe: String = session
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    format!("artm.{}", if safe.is_empty() { "default" } else { &safe })
}

/// Run leaves in a real cgroup v2 subtree.
#[derive(Debug)]
pub struct HostLeaves {
    /// The delegated directory artm's own container sits in. Never written to
    /// beyond creating that one child.
    base: PathBuf,
    /// The directory artm created and owns; every leaf is a child of it.
    container: PathBuf,
    /// What the base delegates to its children, and therefore the most the
    /// container can delegate to its own.
    controllers: Controllers,
    /// The leaves this daemon has made and not yet reclaimed.
    open: BTreeMap<RunId, PathBuf>,
    /// Leaves that were killed and whose `rmdir` failed, with the retries
    /// left. See [`RunCgroups::retry_pending`].
    pending: Vec<(PathBuf, u32)>,
}

impl HostLeaves {
    /// Find the subtree this daemon may build in, by reading the host.
    ///
    /// `Err` names what it read and why it is not usable, which is the
    /// sentence the startup log carries. Reading only: nothing is created and
    /// nothing is moved until a run asks for a leaf.
    pub fn discover(root: &Path, needed: Bounds, session: &str) -> Result<Self, Unbounded> {
        let own = own_cgroup(Path::new(SELF_CGROUP)).ok_or_else(|| Unbounded {
            reason: format!(
                "{SELF_CGROUP} does not name a cgroup v2 path for this process, so this daemon \
                 cannot tell which subtree it may build run leaves in; no run will be bounded"
            ),
        })?;
        let own_dir = join_cgroup(root, &own);
        let found = choose_base(
            &own_dir,
            |dir| {
                std::fs::read_to_string(dir.join("cgroup.subtree_control"))
                    .ok()
                    .map(|s| Controllers::parse(&s))
            },
            needed.needs(),
        );
        let found = found.or_else(|| adopt_namespace_root(root, &own, needed.needs()));
        let Some((base, controllers)) = found else {
            return Err(Unbounded {
                reason: format!(
                    "neither {} nor its parent delegates any cgroup controller to its children, \
                     so a run leaf created there could not be bounded; no run will be bounded. \
                     Running artmd as a systemd user service gives it a delegated scope.",
                    own_dir.display()
                ),
            });
        };
        let container = base.join(container_name(session));
        Ok(Self { base, container, controllers, open: BTreeMap::new(), pending: Vec::new() })
    }

    /// For a test that has a directory and wants no `/proc`.
    ///
    /// The directory *is* the container: a test that passes a temp directory is
    /// saying "this is artm's own", which is what every caller of this has to
    /// mean.
    #[must_use]
    pub fn at(container: impl Into<PathBuf>, controllers: Controllers) -> Self {
        let container = container.into();
        Self {
            base: container.clone(),
            container,
            controllers,
            open: BTreeMap::new(),
            pending: Vec::new(),
        }
    }

    #[must_use]
    pub fn base(&self) -> &Path {
        &self.base
    }

    /// The directory artm created and the only one it may ever write into.
    #[must_use]
    pub fn container(&self) -> &Path {
        &self.container
    }

    /// Whether `dir` is a leaf of artm's own container.
    ///
    /// Checked before every `cgroup.kill` and every `rmdir`, because those are
    /// the two operations in this crate that destroy something and the only
    /// thing standing between a path bug and the user's login session. A
    /// one-line predicate with a test is cheap; the alternative is trusting
    /// that every path in this module was built from `leaf_dir`.
    #[must_use]
    pub fn owns(&self, dir: &Path) -> bool {
        dir.parent() == Some(self.container.as_path())
            && dir
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|n| n.starts_with(LEAF_PREFIX))
    }

    /// Make the container, and delegate to it what the base delegates to this
    /// daemon.
    ///
    /// Idempotent, and done on the first `open` rather than at startup: a
    /// daemon that never spawns a harness should leave nothing behind at all.
    /// Enabling controllers for the container's children is allowed precisely
    /// because the container holds no processes of its own — the same rule that
    /// stops artm enabling them in a cgroup the daemon itself lives in.
    fn ensure_container(&self) -> Result<(), Unbounded> {
        if let Err(e) = std::fs::create_dir(&self.container)
            && e.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(Unbounded {
                reason: format!("{} could not be created: {e}", self.container.display()),
            });
        }
        let mut wanted = String::new();
        for (name, on) in [
            ("memory", self.controllers.memory),
            ("pids", self.controllers.pids),
            ("cpu", self.controllers.cpu),
        ] {
            if on {
                if !wanted.is_empty() {
                    wanted.push(' ');
                }
                wanted.push('+');
                wanted.push_str(name);
            }
        }
        if wanted.is_empty() {
            return Ok(());
        }
        let file = self.container.join("cgroup.subtree_control");
        if let Err(e) = std::fs::write(&file, wanted.as_bytes()) {
            return Err(Unbounded {
                reason: format!(
                    "{} could not be given {wanted}, so a leaf under it could not be bounded: {e}",
                    file.display()
                ),
            });
        }
        Ok(())
    }

    #[must_use]
    pub const fn controllers(&self) -> Controllers {
        self.controllers
    }

    /// The leaf directory for a run, whether or not it exists.
    #[must_use]
    pub fn leaf_dir(&self, run: RunId) -> PathBuf {
        self.container.join(leaf_name(run))
    }

    fn read_peak(dir: &Path, file: &str) -> Option<u64> {
        std::fs::read_to_string(dir.join(file)).ok().and_then(|s| parse_peak(&s))
    }

    /// Whether anything is still a member of this leaf.
    ///
    /// `true` when the file cannot be read at all, which is the conservative
    /// answer: a leaf artm cannot inspect is a leaf the sweep leaves alone.
    fn occupied(dir: &Path) -> bool {
        match std::fs::read_to_string(dir.join("cgroup.procs")) {
            Ok(s) => !s.trim().is_empty(),
            Err(_) => true,
        }
    }

    /// Kill a leaf's members and remove the directory.
    ///
    /// `cgroup.kill` first, always, even for a run that exited cleanly: what
    /// it catches is the detached job that outlived the run's shell, which is
    /// exactly what `--die-with-parent` does not cover. A `rmdir` that fails
    /// is not retried in a loop here — the kernel tears a killed cgroup down
    /// asynchronously, and blocking the event loop on it would trade a cheap
    /// leftover directory for a stalled daemon — but queued, and retried once
    /// a tick by [`RunCgroups::retry_pending`].
    fn remove(&mut self, dir: &Path) {
        if !self.owns(dir) {
            // Never reachable through this module's own paths, which is the
            // point: the one way this code can destroy something outside a run
            // is a path that did not come from `leaf_dir`, and that is what
            // this refuses.
            tracing::error!(
                dir = %dir.display(),
                container = %self.container.display(),
                "refusing to kill a cgroup artm does not own"
            );
            return;
        }
        if let Err(e) = std::fs::write(dir.join("cgroup.kill"), b"1") {
            tracing::debug!(dir = %dir.display(), error = %e, "cgroup.kill");
        }
        match std::fs::remove_dir(dir) {
            Ok(()) => tracing::debug!(dir = %dir.display(), "run cgroup reclaimed"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::debug!(
                    dir = %dir.display(),
                    error = %e,
                    "a run cgroup could not be removed yet; retrying on the tick"
                );
                if !self.pending.iter().any(|(p, _)| p == dir) {
                    self.pending.push((dir.to_path_buf(), RMDIR_RETRIES));
                }
            }
        }
    }
}

impl RunCgroups for HostLeaves {
    fn open(&mut self, run: RunId, bounds: &Bounds) -> Result<PathBuf, Unbounded> {
        let missing = self.controllers.missing(bounds.needs());
        if !missing.is_empty() {
            return Err(Unbounded {
                reason: format!(
                    "{} does not delegate {} to its children, so this run's {} bound cannot be \
                     written",
                    self.base.display(),
                    missing.join(" and "),
                    missing.join("/"),
                ),
            });
        }
        self.ensure_container()?;
        let dir = self.leaf_dir(run);
        if let Err(e) = std::fs::create_dir(&dir)
            && e.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(Unbounded {
                reason: format!("{} could not be created: {e}", dir.display()),
            });
        }
        for (file, contents) in bounds.writes() {
            if let Err(e) = std::fs::write(dir.join(file), contents.as_bytes()) {
                // Partial is worse than none: a leaf with pids.max and no
                // memory.max bounds something the user was not told about, and
                // a caller that refused on the failure would leave it behind.
                self.remove(&dir);
                return Err(Unbounded {
                    reason: format!("{}/{file} could not be written: {e}", dir.display()),
                });
            }
        }
        tracing::info!(run = %run, dir = %dir.display(), "run cgroup created");
        self.open.insert(run, dir.clone());
        Ok(dir)
    }

    fn peaks(&mut self, run: RunId) -> Peaks {
        let Some(dir) = self.open.get(&run) else { return Peaks::default() };
        Peaks {
            memory: Self::read_peak(dir, "memory.peak"),
            pids: Self::read_peak(dir, "pids.peak"),
        }
    }

    fn reclaim(&mut self, run: RunId) {
        if let Some(dir) = self.open.remove(&run) {
            self.remove(&dir);
        }
    }

    fn sweep(&mut self, live: &[RunId]) -> usize {
        let keep: Vec<String> = live.iter().map(|r| leaf_name(*r)).collect();
        // Only artm's own container is read, so a cgroup that was already in
        // the delegated subtree is not even looked at, let alone removed.
        let Ok(entries) = std::fs::read_dir(&self.container) else { return 0 };
        let mut removed = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(std::ffi::OsStr::to_str) else { continue };
            if !path.is_dir() || !is_litter(name, Self::occupied(&path), &keep) {
                continue;
            }
            // Empty, so there is nothing to kill and `rmdir` is the whole of
            // it. A failure is a leaf that stays until the next sweep, which
            // costs a directory.
            match std::fs::remove_dir(&path) {
                Ok(()) => removed += 1,
                Err(e) => {
                    tracing::debug!(dir = %path.display(), error = %e, "sweeping a run cgroup");
                }
            }
        }
        if removed > 0 {
            tracing::info!(
                removed,
                container = %self.container.display(),
                "swept stale run cgroups"
            );
        }
        removed
    }

    fn retry_pending(&mut self) -> usize {
        if self.pending.is_empty() {
            return 0;
        }
        let mut removed = 0;
        let pending = std::mem::take(&mut self.pending);
        for (dir, left) in pending {
            // The same guard every destructive call here goes through. The
            // list is only ever filled from `remove`, which checked it, but
            // the check is what this module promises, not where a path came
            // from.
            if !self.owns(&dir) {
                continue;
            }
            match std::fs::remove_dir(&dir) {
                Ok(()) => {
                    removed += 1;
                    tracing::debug!(dir = %dir.display(), "run cgroup reclaimed on a retry");
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) if left <= 1 => tracing::warn!(
                    dir = %dir.display(),
                    error = %e,
                    "a run cgroup is still busy; leaving it for the next startup sweep"
                ),
                Err(_) => self.pending.push((dir, left - 1)),
            }
        }
        removed
    }

    fn describe(&self) -> String {
        let c = self.controllers;
        format!(
            "run cgroups in {} (memory={} pids={} cpu={})",
            self.container.display(),
            c.memory,
            c.pids,
            c.cpu
        )
    }
}

/// The cgroup v2 path of this process, from the contents of `/proc/self/cgroup`.
///
/// A v2-only read on purpose. The file's v2 line is `0::/path`; a v1 machine
/// has numbered controller lines and no `0::` line at all, and artm answers
/// that with "no leaves" rather than with a guess, because every write in this
/// module is a v2 interface.
#[must_use]
pub fn parse_self_cgroup(contents: &str) -> Option<String> {
    contents
        .lines()
        .find_map(|l| l.strip_prefix("0::"))
        .map(str::trim)
        .filter(|p| p.starts_with('/'))
        .map(ToOwned::to_owned)
}

fn own_cgroup(path: &Path) -> Option<String> {
    parse_self_cgroup(&std::fs::read_to_string(path).ok()?)
}

/// Resolve a cgroup path against the mount point.
///
/// `/` is the root itself, and a leading slash would otherwise make `join`
/// discard the mount point entirely — the kind of mistake that turns a leaf
/// under the user's slice into one at the top of the hierarchy.
#[must_use]
pub fn join_cgroup(root: &Path, cgroup_path: &str) -> PathBuf {
    match cgroup_path.trim_start_matches('/') {
        "" => root.to_path_buf(),
        rest => root.join(rest),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn run(slot: u32) -> RunId {
        <RunId as artm_core::Key>::from_parts(slot, 1)
    }

    fn cfg() -> artm_config::schema::RunConfig {
        artm_config::schema::RunConfig::default()
    }

    // ------------------------------------------------------------ the bounds

    /// The floor artm applies with nothing configured, which is the case every
    /// run on a stock configuration gets.
    #[test]
    fn the_default_bounds_are_oom_group_and_a_pids_ceiling_and_nothing_else() {
        let b = Bounds::from_config(&cfg());
        assert_eq!(
            b.writes(),
            vec![
                ("memory.oom.group", "1".to_owned()),
                ("pids.max", artm_config::schema::DEFAULT_PIDS_MAX.to_string()),
            ],
            "no memory bound is guessed: artm does not know this machine"
        );
    }

    /// The recorded incident, as a rule: a memory bound brings a swap bound
    /// with it, because swap under a bound is an hour of thrashing instead of
    /// an event.
    #[test]
    fn a_memory_bound_forbids_swap_unless_the_user_said_otherwise() {
        let mut c = cfg();
        c.memory_max = Some(artm_config::schema::Bytes(4 * 1024 * 1024 * 1024));
        let w = Bounds::from_config(&c).writes();
        assert_eq!(w[0], ("memory.max", "4294967296".to_owned()));
        assert_eq!(w[1], ("memory.swap.max", "0".to_owned()), "0, not max");

        c.memory_swap_max = Some(artm_config::schema::Bytes(1024));
        let w = Bounds::from_config(&c).writes();
        assert_eq!(w[1], ("memory.swap.max", "1024".to_owned()), "the user's number wins");
    }

    /// With no memory bound there is nothing to thrash against, and forbidding
    /// swap would push the pressure onto the rest of the machine.
    #[test]
    fn no_memory_bound_means_no_swap_bound_either() {
        let w = Bounds::from_config(&cfg()).writes();
        assert!(!w.iter().any(|(f, _)| *f == "memory.swap.max"), "{w:?}");
    }

    #[test]
    fn cpu_percent_becomes_a_quota_over_the_kernels_own_period() {
        let mut c = cfg();
        c.cpu_percent = Some(400);
        let w = Bounds::from_config(&c).writes();
        assert!(w.contains(&("cpu.max", "400000 100000".to_owned())), "four cores: {w:?}");
        c.cpu_percent = Some(50);
        let w = Bounds::from_config(&c).writes();
        assert!(w.contains(&("cpu.max", "50000 100000".to_owned())), "half a core: {w:?}");
    }

    #[test]
    fn memory_max_is_written_before_the_swap_bound_that_depends_on_it() {
        let mut c = cfg();
        c.memory_max = Some(artm_config::schema::Bytes(1 << 30));
        let w = Bounds::from_config(&c).writes();
        let pos = |f: &str| w.iter().position(|(n, _)| *n == f).expect("written");
        assert!(pos("memory.max") < pos("memory.swap.max"));
        assert!(pos("memory.swap.max") < pos("memory.oom.group"));
    }

    #[test]
    fn the_bounds_name_the_controllers_they_need() {
        let needs = Bounds::from_config(&cfg()).needs();
        assert!(needs.memory, "oom.group is a memory-controller file");
        assert!(needs.pids);
        assert!(!needs.cpu);
    }

    // ------------------------------------------------------- the controllers

    #[test]
    fn controllers_are_read_from_a_space_separated_list() {
        let c = Controllers::parse("cpu io memory pids\n");
        assert_eq!(c, Controllers { memory: true, pids: true, cpu: true, io: true });
        assert_eq!(Controllers::parse(""), Controllers::default());
        assert_eq!(
            Controllers::parse("memory something-new"),
            Controllers { memory: true, ..Controllers::default() },
            "an unknown controller is ignored rather than refused"
        );
    }

    #[test]
    fn a_missing_controller_is_named_for_the_sentence_the_user_reads() {
        let have = Controllers { pids: true, ..Controllers::default() };
        let needed = Controllers { memory: true, pids: true, ..Controllers::default() };
        assert!(!have.covers(needed));
        assert_eq!(have.missing(needed), vec!["memory"]);
        assert!(have.covers(Controllers { pids: true, ..Controllers::default() }));
    }

    // ------------------------------------------------------------- the base

    /// The ordinary systemd user session: the daemon's own scope delegates
    /// nothing and its parent slice delegates everything.
    #[test]
    fn a_daemon_in_a_scope_builds_leaves_beside_it_in_the_parent_slice() {
        let own = Path::new("/sys/fs/cgroup/user.slice/user@1000.service/app.slice/artmd.scope");
        let full = Controllers { memory: true, pids: true, cpu: true, io: true };
        let mut map: HashMap<PathBuf, Controllers> = HashMap::new();
        map.insert(own.to_path_buf(), Controllers::default());
        map.insert(own.parent().expect("a parent").to_path_buf(), full);

        let (base, have) =
            choose_base(own, |d| map.get(d).copied(), Bounds::default().needs()).expect("a base");
        assert_eq!(base, own.parent().expect("a parent"));
        assert_eq!(have, full);
    }

    /// Preferred when it is available, because a leaf inside the daemon's own
    /// cgroup is tidier than one beside it.
    #[test]
    fn a_daemon_whose_own_cgroup_delegates_builds_leaves_inside_it() {
        let own = Path::new("/sys/fs/cgroup/artmd.service");
        let full = Controllers { memory: true, pids: true, cpu: true, io: true };
        let (base, _) = choose_base(own, |_| Some(full), Bounds::default().needs()).expect("base");
        assert_eq!(base, own);
    }

    /// A host that delegates nothing gets no leaves at all, rather than a
    /// directory artm would create and could not bound.
    #[test]
    fn a_host_that_delegates_nothing_has_no_base() {
        let own = Path::new("/sys/fs/cgroup/whatever/here");
        assert!(
            choose_base(own, |_| Some(Controllers::default()), Bounds::default().needs()).is_none()
        );
        assert!(choose_base(own, |_| None, Bounds::default().needs()).is_none());
    }

    /// A partial answer is still better than none: a leaf that can bound pids
    /// but not memory bounds the fork bomb.
    #[test]
    fn a_partially_delegated_subtree_is_used_and_its_gap_is_reported() {
        let own = Path::new("/sys/fs/cgroup/a/b");
        let pids_only = Controllers { pids: true, ..Controllers::default() };
        let (base, have) =
            choose_base(own, |_| Some(pids_only), Bounds::default().needs()).expect("a base");
        assert_eq!(base, own);
        assert_eq!(have.missing(Bounds::default().needs()), vec!["memory"]);
    }

    // ------------------------------------------------------------ the names

    #[test]
    fn a_leaf_is_named_so_a_sweep_can_tell_artms_litter_from_a_strangers() {
        let name = leaf_name(run(7));
        assert!(name.starts_with(LEAF_PREFIX), "{name}");
        assert_eq!(name, "artm.run-7-1");
        assert_ne!(leaf_name(run(7)), leaf_name(run(8)));
    }

    #[test]
    fn the_processs_own_cgroup_is_the_v2_line_and_nothing_else() {
        assert_eq!(
            parse_self_cgroup("0::/user.slice/user-1000.slice/app.slice/x.scope\n").as_deref(),
            Some("/user.slice/user-1000.slice/app.slice/x.scope")
        );
        assert_eq!(parse_self_cgroup("0::/").as_deref(), Some("/"));
        // A v1 machine: numbered controller lines, no unified line. artm says
        // no rather than writing v2 files into a v1 hierarchy.
        assert_eq!(parse_self_cgroup("12:pids:/user.slice\n11:memory:/user.slice\n"), None);
        assert_eq!(parse_self_cgroup(""), None);
    }

    #[test]
    fn a_cgroup_path_is_joined_under_the_mount_point_not_at_the_root() {
        let root = Path::new("/sys/fs/cgroup");
        assert_eq!(join_cgroup(root, "/user.slice/x"), root.join("user.slice/x"));
        assert_eq!(join_cgroup(root, "/"), root);
        assert_eq!(join_cgroup(root, ""), root);
    }

    #[test]
    fn a_peak_that_cannot_be_read_is_not_reported() {
        assert_eq!(parse_peak("1234\n"), Some(1234));
        assert_eq!(parse_peak("max"), None);
        assert_eq!(parse_peak(""), None);
        assert_eq!(parse_peak("not a number"), None);
    }

    // ------------------------------------------------- leaves, as directories
    //
    // A cgroup directory is a directory with files in it, so most of what
    // `HostLeaves` does can be driven against an ordinary temp directory: the
    // bounds it writes, the counters it reads, and — the one with teeth — which
    // leaves a sweep will and will not remove. What a temp directory cannot
    // show is the kernel's own behaviour, which is what the host test below is
    // for.

    struct Dir(PathBuf);

    impl Dir {
        fn new(tag: &str) -> Self {
            let n = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let p =
                std::env::temp_dir().join(format!("artm-cgroup-{tag}-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&p).expect("a scratch directory");
            Self(p)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn full() -> Controllers {
        Controllers { memory: true, pids: true, cpu: true, io: true }
    }

    #[test]
    fn opening_a_leaf_writes_every_bound_into_the_directory_it_made() {
        let d = Dir::new("open");
        let mut leaves = HostLeaves::at(d.path(), full());
        let mut c = cfg();
        c.memory_max = Some(artm_config::schema::Bytes(1 << 30));
        c.pids_max = Some(64);
        c.cpu_percent = Some(150);

        let dir = leaves.open(run(3), &Bounds::from_config(&c)).expect("a leaf");
        assert_eq!(dir, d.path().join("artm.run-3-1"));
        let read = |f: &str| std::fs::read_to_string(dir.join(f)).expect(f);
        assert_eq!(read("memory.max"), "1073741824");
        assert_eq!(read("memory.swap.max"), "0");
        assert_eq!(read("memory.oom.group"), "1");
        assert_eq!(read("pids.max"), "64");
        assert_eq!(read("cpu.max"), "150000 100000");
    }

    /// A bound this subtree cannot enforce is not written and not half-applied:
    /// the caller is told, and decides what it costs.
    #[test]
    fn a_leaf_is_refused_when_the_subtree_does_not_delegate_what_it_needs() {
        let d = Dir::new("undelegated");
        let mut leaves =
            HostLeaves::at(d.path(), Controllers { pids: true, ..Controllers::default() });
        let mut c = cfg();
        c.memory_max = Some(artm_config::schema::Bytes(1 << 30));
        let e = leaves
            .open(run(1), &Bounds::from_config(&c))
            .expect_err("memory is not available here");
        assert!(e.to_string().contains("memory"), "{e}");
        assert!(!d.path().join("artm.run-1-1").exists(), "and no directory was left behind");
    }

    /// Partial is worse than none: a leaf holding a `pids.max` and no
    /// `memory.max` bounds something nobody was told about.
    #[test]
    fn a_leaf_whose_bounds_cannot_all_be_written_is_taken_back() {
        let d = Dir::new("unwritable");
        // A plain file where the leaf should be, so every write into it is
        // `ENOTDIR`. A read-only directory would be the obvious way to do this
        // and is not: the container these tests run in is root, and root
        // writes into a 0o500 directory anyway. A test whose subject is an I/O
        // failure must fail for a reason privilege cannot undo.
        std::fs::write(d.path().join("artm.run-5-1"), b"not a cgroup").expect("in the way");

        let mut leaves = HostLeaves::at(d.path(), full());
        let e = leaves.open(run(5), &Bounds::default()).expect_err("the write must fail");
        assert!(e.to_string().contains("memory.oom.group"), "it names the file: {e}");
        assert!(leaves.peaks(run(5)).is_empty(), "and the run has no leaf as far as it knows");
    }

    #[test]
    fn the_peaks_are_read_from_the_leaf_and_absent_when_there_is_none() {
        let d = Dir::new("peaks");
        let mut leaves = HostLeaves::at(d.path(), full());
        assert!(leaves.peaks(run(9)).is_empty(), "no leaf, no counters, not zero");

        let dir = leaves.open(run(9), &Bounds::default()).expect("a leaf");
        std::fs::write(dir.join("memory.peak"), b"536870912\n").expect("write");
        std::fs::write(dir.join("pids.peak"), b"41\n").expect("write");
        assert_eq!(leaves.peaks(run(9)), Peaks { memory: Some(536_870_912), pids: Some(41) });
    }

    /// The sweep's whole decision table, which is the part of this module that
    /// can destroy something. Every row is a case that will happen, and the
    /// three that must not be swept each have a different reason.
    #[test]
    fn a_sweep_takes_artms_empty_litter_and_nothing_else() {
        let live = vec![leaf_name(run(2))];
        assert!(is_litter("artm.run-1-1", false, &live), "an empty leaf of no live run goes");
        assert!(!is_litter(&leaf_name(run(2)), false, &live), "a live run's leaf stays");
        assert!(
            !is_litter("artm.run-3-1", true, &live),
            "a leaf with a process in it is never swept, live run or not: a sweep does not kill"
        );
        assert!(
            !is_litter("user-1000.slice", false, &live),
            "and nothing without artm's own prefix is considered at all"
        );
        // `occupied` answers `true` for a directory it cannot read, so an
        // unreadable leaf lands on the "never swept" side by construction.
        assert!(!is_litter("artm.run-4-1", true, &[]));
    }

    /// And the read half of that predicate, which decides it: a leaf artm
    /// cannot inspect counts as occupied, because the alternative is a sweep
    /// that removes what it could not look at.
    #[test]
    fn a_leaf_that_cannot_be_inspected_counts_as_occupied() {
        let d = Dir::new("occupied");
        let empty = d.path().join("empty");
        std::fs::create_dir(&empty).expect("a leaf");
        std::fs::write(empty.join("cgroup.procs"), b"").expect("procs");
        assert!(!HostLeaves::occupied(&empty));

        let busy = d.path().join("busy");
        std::fs::create_dir(&busy).expect("a leaf");
        std::fs::write(busy.join("cgroup.procs"), b"4242\n").expect("procs");
        assert!(HostLeaves::occupied(&busy));

        assert!(
            HostLeaves::occupied(&d.path().join("not-even-there")),
            "unreadable is occupied, not empty"
        );
    }

    /// A killed leaf is usually still busy when its `rmdir` runs, because the
    /// kernel tears it down asynchronously. It used to stay until the next
    /// daemon's startup sweep; now it is retried on the tick, and given up on
    /// after [`RMDIR_RETRIES`].
    #[test]
    fn a_leaf_whose_rmdir_failed_is_retried_until_it_goes() {
        let d = Dir::new("retry");
        let mut leaves = HostLeaves::at(d.path(), full());
        // On a plain file system the bound files make the directory non-empty,
        // which fails `rmdir` the way `EBUSY` does on a cgroup still tearing
        // down.
        let dir = leaves.open(run(1), &Bounds::default()).expect("a leaf");
        leaves.reclaim(run(1));
        assert!(dir.exists(), "the first rmdir failed");
        assert_eq!(leaves.retry_pending(), 0, "and fails again while it is busy");

        // The kernel finishes its teardown.
        for entry in std::fs::read_dir(&dir).expect("read").flatten() {
            std::fs::remove_file(entry.path()).expect("remove");
        }
        assert_eq!(leaves.retry_pending(), 1, "the retry takes it");
        assert!(!dir.exists());
        assert_eq!(leaves.retry_pending(), 0, "and it is not tried again");

        // One that never comes free is given up on rather than retried forever.
        let stuck = leaves.open(run(2), &Bounds::default()).expect("a leaf");
        leaves.reclaim(run(2));
        for _ in 0..RMDIR_RETRIES {
            leaves.retry_pending();
        }
        assert!(leaves.pending.is_empty(), "given up on after its retries");
        assert!(stuck.exists(), "and left for the startup sweep");
    }

    #[test]
    fn reclaiming_a_run_twice_is_not_an_error() {
        let d = Dir::new("twice");
        let mut leaves = HostLeaves::at(d.path(), full());
        leaves.open(run(1), &Bounds::default()).expect("a leaf");
        leaves.reclaim(run(1));
        leaves.reclaim(run(1));
        assert!(leaves.peaks(run(1)).is_empty());
    }

    // --------------------------------------------- the container, and the guard

    /// The lesson that cost a terminal: on a shell-launched daemon the
    /// delegated subtree is the slice holding the user's own applications, so
    /// artm creates exactly one directory in it and everything else inside
    /// that.
    #[test]
    fn every_leaf_is_inside_a_directory_artm_made_rather_than_beside_the_users_own_cgroups() {
        let d = Dir::new("container");
        let leaves = HostLeaves {
            base: d.path().to_path_buf(),
            container: d.path().join(container_name("work")),
            controllers: full(),
            open: BTreeMap::new(),
            pending: Vec::new(),
        };
        assert_eq!(leaves.container(), d.path().join("artm.work"));
        assert_eq!(leaves.leaf_dir(run(1)), d.path().join("artm.work/artm.run-1-1"));
        assert!(
            leaves.leaf_dir(run(1)).starts_with(leaves.container()),
            "a leaf is never a sibling of whatever was already in the subtree"
        );
    }

    /// Run ids are minted per daemon, so two daemons' `run:0` are different
    /// runs. Their containers must not be the same directory, or one daemon's
    /// reclaim kills the other's agent.
    #[test]
    fn two_daemons_get_two_containers_because_their_run_ids_mean_different_runs() {
        assert_ne!(container_name("work"), container_name("review"));
        assert_eq!(container_name("work"), "artm.work");
        assert_eq!(container_name(""), "artm.default", "a nameless daemon still gets its own");
        assert_eq!(
            container_name("../../escape me"),
            "artm.------escape-me",
            "a session name is a user's string, and a cgroup name may not contain a path"
        );
        assert!(!container_name("../x").contains('/'));
    }

    /// The guard in front of every `cgroup.kill` and every `rmdir`. It is
    /// unreachable through this module's own paths, which is exactly why it is
    /// tested: what it refuses is a path that did not come from `leaf_dir`.
    #[test]
    fn nothing_outside_artms_own_container_is_ever_owned() {
        let leaves = HostLeaves::at("/sys/fs/cgroup/app.slice/artm.work", full());
        assert!(leaves.owns(Path::new("/sys/fs/cgroup/app.slice/artm.work/artm.run-1-1")));
        for stranger in [
            "/sys/fs/cgroup/app.slice",
            "/sys/fs/cgroup/app.slice/artm.work",
            "/sys/fs/cgroup/app.slice/app-niri-alacritty-2351.scope",
            "/sys/fs/cgroup/app.slice/artm.work/artm.run-1-1/deeper",
            "/sys/fs/cgroup/app.slice/artm.other/artm.run-1-1",
            "/sys/fs/cgroup",
            "/",
        ] {
            assert!(!leaves.owns(Path::new(stranger)), "{stranger}");
        }
    }

    #[test]
    fn a_remove_of_a_directory_artm_does_not_own_does_nothing_at_all() {
        let d = Dir::new("guard");
        let stranger = d.path().join("somebody-elses.scope");
        std::fs::create_dir(&stranger).expect("a cgroup artm did not make");
        let mut leaves = HostLeaves::at(d.path().join("artm.work"), full());
        leaves.remove(&stranger);
        assert!(stranger.exists(), "not removed");
        assert!(!stranger.join("cgroup.kill").exists(), "and nothing was killed");
    }

    // ----------------------------------------------------------- the kernel

    /// The whole lifecycle against a real kernel, through the entry point the
    /// daemon itself uses: discovery, a leaf, its bounds read back, its
    /// counters, reclamation, and the sweep.
    ///
    /// **`#[ignore]`d, and run only through `crates/artmd/ci/cgroup-tests.sh`,
    /// which runs it in a container.** It writes into the real cgroup tree, and
    /// on a developer's machine that tree holds their terminal: a
    /// shell-launched daemon's delegated subtree is the slice the terminal
    /// emulator's own scope lives in. The daemon confines everything to a
    /// container cgroup of its own and refuses to touch anything outside it,
    /// and that is still not a reason to let a test suite near the session it
    /// was started from.
    ///
    /// Through `discover` rather than `HostLeaves::at`, because the part most
    /// likely to be wrong on an unfamiliar host is *which directory* artm
    /// decides it may build in — and that is also the part a temp directory
    /// cannot test.
    #[test]
    #[ignore = "writes into the real cgroup tree; run crates/artmd/ci/cgroup-tests.sh"]
    fn a_leaf_is_created_bounded_read_and_removed_on_a_real_kernel() {
        // A session name nothing else will use, so this cannot name — or
        // remove — the container of a daemon that is actually running.
        let session = format!("itest-{}", std::process::id());
        let bounds = Bounds { pids_max: Some(128), ..Bounds::default() };
        let Ok(mut leaves) = HostLeaves::discover(Path::new(CGROUP_ROOT), bounds, &session) else {
            // Nothing delegated here, which is the case `NoLeaves` exists for
            // and not a failure. In the container this test is meant to run in,
            // `adopt_namespace_root` is what makes it reachable.
            return;
        };

        let dir = match leaves.open(run(1), &bounds) {
            Ok(dir) => dir,
            // A partially delegated subtree cannot write every bound, which is
            // a refusal this test has nothing to say about.
            Err(_) => return,
        };
        assert!(dir.is_dir(), "{}", dir.display());
        assert!(leaves.owns(&dir), "and it is a leaf of artm's own container");
        assert_eq!(
            std::fs::read_to_string(dir.join("pids.max")).expect("the kernel kept it").trim(),
            "128",
            "the bound is readable back from the kernel, not merely written at it"
        );
        assert_eq!(leaves.peaks(run(1)).pids, Some(0), "nothing has run in it yet");

        leaves.reclaim(run(1));
        assert!(!dir.exists(), "cgroup.kill then rmdir leaves nothing behind");

        // And the sweep, against the kernel's own idea of an empty cgroup: a
        // real leaf is full of pseudo-files, so only a real one can show that
        // `rmdir` is the whole of it.
        let orphan = leaves.container().join("artm.run-99-1");
        std::fs::create_dir(&orphan).expect("a leaf nobody reclaimed");
        assert_eq!(leaves.sweep(&[]), 1, "the litter of a daemon that died");
        assert!(!orphan.exists());

        // This test's own container goes too: it is named after this process
        // and nothing will ever use it again.
        std::fs::remove_dir(leaves.container()).expect("an empty container");
    }

    // ------------------------------------------------------------ no leaves

    /// The default, and what every test in this crate gets: nothing is bounded
    /// and nothing is deleted.
    #[test]
    fn the_default_implementation_bounds_nothing_and_says_so() {
        let mut n = NoLeaves::default();
        let e = n.open(run(1), &Bounds::default()).expect_err("there is no leaf to open");
        assert!(e.to_string().contains("no run is bounded"), "{e}");
        assert!(n.peaks(run(1)).is_empty());
        assert_eq!(n.sweep(&[]), 0, "a daemon with no subtree deletes nothing");
    }
}
