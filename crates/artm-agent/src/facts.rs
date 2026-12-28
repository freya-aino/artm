//! What the interface says about itself, and what it is still missing.
//!
//! The split this module exists for is [ADR-0045]'s: **does a fact prevent the
//! interface, or only a turn?** A terminal prevents the interface. A
//! configuration that cannot be read prevents knowing what the interface *is*.
//! Everything else — no credential, no sandbox, no worktree, an endpoint that
//! does not answer — prevents a turn and nothing else, so it belongs here: in a
//! struct the interface draws, rather than in an error that stops it opening.
//!
//! That is the whole reason this type exists instead of the binary simply
//! failing earlier. `artm-agent` used to resolve its credential before claiming
//! the terminal, and a user with no key got a one-line diagnostic where every
//! comparable tool opens and tells you what is wrong in its own interface.
//!
//! [ADR-0045]: ../../../SPEC.md

use artm_provider::{Model, Vendor};

/// Whether a turn can be taken, and if not, why not.
#[derive(Debug, Clone)]
pub enum Credential {
    /// Resolved. The string names the *source* — `environment variable $X` —
    /// and never the secret, which is the invariant every credential-shaped
    /// thing in this workspace keeps.
    Ready { source: String },
    /// The configuration was right and the machine did not have what it
    /// pointed at. See [`artm_core::Error::Missing`].
    Missing { source: String, why: String },
}

impl Credential {
    #[must_use]
    pub const fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }
}

/// How isolated this agent's commands are.
///
/// There is no "degraded" here, and there used to be a field for it that
/// nothing could set: since the sandbox became required, a sandbox that cannot
/// be built fails the run before the interface opens, and `none` means only
/// that the user turned it off with `--no-sandbox`.
#[derive(Debug, Clone)]
pub struct Sandbox {
    /// `bubblewrap`, or `none` when the user turned the sandbox off.
    pub name: String,
}

impl Sandbox {
    /// Whether this agent's commands reach the machine unconfined.
    #[must_use]
    pub fn is_off(&self) -> bool {
        self.name == "none"
    }
}

/// Which of the two choices a turn needs the user has actually made.
///
/// **artm assumes neither.** The configuration's built-in defaults still name
/// Anthropic and Opus, because a `ProviderConfig` has to hold *something*, but
/// a value nobody wrote down is not a choice: an agent that opened on "no
/// credential for ANTHROPIC_API_KEY" told a user who had never asked for
/// Anthropic that they had. Until a configuration layer, `/vendor` or `/model`
/// names one, the interface says it is unchosen and no turn is taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chosen {
    pub vendor: bool,
    pub model: bool,
}

impl Chosen {
    /// Both made: what a configured agent, and every test that is not about
    /// this, starts with.
    pub const BOTH: Self = Self { vendor: true, model: true };
    /// Neither made: a fresh machine with no configuration.
    pub const NEITHER: Self = Self { vendor: false, model: false };
}

/// Where the agent is working.
#[derive(Debug, Clone)]
pub struct Workspace {
    pub path: std::path::PathBuf,
    /// Empty when this agent did not choose a branch, which is the honest
    /// value rather than whatever `HEAD` happened to be.
    pub branch: String,
    /// False when `--no-worktree` was given or a worktree could not be made.
    pub is_worktree: bool,
    /// The repository the worktree was made in: the anchor host git calls
    /// against [`Self::path`] are checked against. `None` for a run in place.
    pub repo: Option<std::path::PathBuf>,
}

/// Everything the status row and the setup view draw.
#[derive(Debug, Clone)]
pub struct Facts {
    pub model: Model,
    /// The vendor's catalogue entry, when one was named or matched.
    ///
    /// Owned, because the catalogue is built from the configuration rather
    /// than compiled in: `[[provider.vendors]]` puts a user's own endpoint in
    /// it, and an entry of theirs is the same kind of thing as one of artm's.
    pub vendor: Option<Vendor>,
    /// Where turns are sent. Shown because a user debugging a 404 needs it and
    /// nothing else in the interface would say it.
    pub endpoint: String,
    pub credential: Credential,
    pub sandbox: Sandbox,
    pub workspace: Workspace,
    /// Whether `vendor` and `model` were chosen or are only the defaults'.
    pub chosen: Chosen,
}

impl Default for Facts {
    /// Enough to draw an interface with, for a test and for the moments before
    /// the real ones are known.
    fn default() -> Self {
        Self {
            model: Model::default(),
            vendor: artm_provider::Catalogue::builtin().find("anthropic").cloned(),
            endpoint: "https://api.anthropic.com".to_owned(),
            credential: Credential::Missing {
                source: "environment variable $ANTHROPIC_API_KEY".to_owned(),
                why: "it is not set in this process's environment".to_owned(),
            },
            sandbox: Sandbox { name: "none".to_owned() },
            workspace: Workspace {
                path: std::path::PathBuf::from("."),
                branch: String::new(),
                is_worktree: false,
                repo: None,
            },
            chosen: Chosen::BOTH,
        }
    }
}

impl Facts {
    /// Whether a turn could be taken right now.
    #[must_use]
    pub const fn can_take_a_turn(&self) -> bool {
        self.chosen.vendor && self.chosen.model && self.credential.is_ready()
    }

    /// What is missing before a turn can be taken, in three words, or `None`
    /// when nothing is.
    ///
    /// The note this agent hands the multiplexer while it waits on setup, and
    /// the tail of its own header: short because both are one row, and in the
    /// same order as [`Self::why_no_turn`].
    #[must_use]
    pub const fn missing(&self) -> Option<&'static str> {
        if !self.chosen.vendor {
            Some("needs a vendor")
        } else if !self.chosen.model {
            Some("needs a model")
        } else if !self.credential.is_ready() {
            Some("needs a key")
        } else {
            None
        }
    }

    /// Why no turn can be taken, as one sentence that says what to type, or
    /// `None` when one can.
    ///
    /// In the order a user has to fix them: a key is for a vendor, so the
    /// vendor comes first, and a model id belongs to a vendor, so it comes
    /// second.
    #[must_use]
    pub fn why_no_turn(&self) -> Option<String> {
        if !self.chosen.vendor {
            return Some("no vendor is chosen: `/vendor` picks one from a list".to_owned());
        }
        if !self.chosen.model {
            let example = self
                .vendor
                .as_ref()
                .filter(|v| !v.example_model.is_empty())
                .map(|v| format!(" - {} is one of {}'s", v.example_model, v.label))
                .unwrap_or_default();
            return Some(format!(
                "no model is chosen: `/model` picks from what the vendor serves, or \
                 `/model <id>` names one{example}"
            ));
        }
        match &self.credential {
            Credential::Ready { .. } => None,
            Credential::Missing { .. } => Some(
                "there is no credential: `/key` takes one, and `/vendor` lists what artm can \
                 reach"
                    .to_owned(),
            ),
        }
    }

    /// A short name for the model, for a status row with no room.
    ///
    /// The vendor's prefix and the `claude-`/`gpt-` noise removed, because the
    /// row has sixty columns and the distinguishing part of every model id is
    /// at the end. Falls back to the whole id rather than to an ellipsis: a
    /// truncated model id is a model id you cannot check against a bill.
    #[must_use]
    pub fn short_model(&self) -> String {
        let id = self.model.id();
        let tail = id.rsplit('/').next().unwrap_or(id);
        tail.strip_prefix("claude-").unwrap_or(tail).to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A value nobody chose is not a choice, whatever else is ready.
    #[test]
    fn an_unchosen_vendor_or_model_prevents_a_turn_and_says_what_to_type() {
        let mut f = Facts {
            credential: Credential::Ready { source: "x".to_owned() },
            chosen: Chosen::NEITHER,
            ..Facts::default()
        };
        assert!(!f.can_take_a_turn());
        assert!(f.why_no_turn().is_some_and(|w| w.contains("`/vendor`")));
        f.chosen.vendor = true;
        assert!(f.why_no_turn().is_some_and(|w| w.contains("/model <id>")));
        f.chosen.model = true;
        assert!(f.can_take_a_turn());
        assert_eq!(f.why_no_turn(), None);
    }

    /// The short form names the first thing missing, in the order a person
    /// has to fix them, and nothing once a turn can be taken.
    #[test]
    fn what_is_missing_is_named_in_the_order_it_is_fixed() {
        let mut f = Facts { chosen: Chosen::NEITHER, ..Facts::default() };
        assert_eq!(f.missing(), Some("needs a vendor"));
        f.chosen.vendor = true;
        assert_eq!(f.missing(), Some("needs a model"));
        f.chosen.model = true;
        assert_eq!(f.missing(), Some("needs a key"));
        f.credential = Credential::Ready { source: "x".to_owned() };
        assert_eq!(f.missing(), None);
        assert_eq!(f.missing().is_none(), f.can_take_a_turn());
    }

    #[test]
    fn a_default_set_of_facts_cannot_take_a_turn_and_says_which_variable() {
        let f = Facts::default();
        assert!(!f.can_take_a_turn());
        match &f.credential {
            Credential::Missing { source, .. } => assert!(source.contains("ANTHROPIC_API_KEY")),
            Credential::Ready { .. } => panic!("the default must not claim a credential"),
        }
    }

    /// The vendor prefix is noise in a status row and the tail is the part that
    /// identifies the model.
    #[test]
    fn a_model_id_is_shortened_from_the_front_and_never_truncated_at_the_end() {
        let mut f = Facts::default();
        assert_eq!(f.short_model(), "opus-5-5");

        f.model = Model::new("anthropic/claude-sonnet-4.5").expect("a model");
        assert_eq!(f.short_model(), "sonnet-4.5");

        f.model = Model::new("deepseek-reasoner").expect("a model");
        assert_eq!(f.short_model(), "deepseek-reasoner", "nothing to strip, nothing stripped");

        f.model = Model::new("accounts/fireworks/models/deepseek-v3").expect("a model");
        assert_eq!(f.short_model(), "deepseek-v3");
    }

    /// A credential that is ready names its source and still never its value.
    #[test]
    fn a_ready_credential_names_a_source_and_not_a_secret() {
        let c = Credential::Ready { source: "environment variable $OPENAI_API_KEY".into() };
        assert!(c.is_ready());
        let text = format!("{c:?}");
        assert!(text.contains("OPENAI_API_KEY"));
        assert!(!text.contains("sk-"), "{text}");
    }
}
