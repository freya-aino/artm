//! The vendors artm can reach, and what each one wants.
//!
//! A catalogue of **endpoints and environment variables**, not of models. That
//! division is the whole design of this module and it is worth stating plainly,
//! because the obvious thing to put here is a model list and the obvious thing
//! is wrong.
//!
//! A vendor's base URL and the name of the variable its SDK reads are
//! effectively permanent — `OPENAI_API_KEY` has meant one thing for years, and
//! a vendor that moved its endpoint would break every client at once, so they
//! do not. A vendor's *catalogue* turns over every few weeks. A table of model
//! ids compiled into a binary is therefore wrong within a month, and wrong
//! **silently**: the user sees a confident list, picks from it, and gets a 404
//! whose message does not mention that artm's list is stale. So each entry
//! carries at most one [`Vendor::example_model`], labelled in the interface as
//! an example rather than offered as a choice, and the id a user actually runs
//! is whatever they type. The models a vendor *does* serve are asked for over
//! the wire, by [`crate::models`], and never written down here.
//!
//! The same reasoning is why nothing here is a `ProviderKind`-shaped special
//! case. Every built-in vendor except Anthropic speaks the OpenAI
//! chat-completions shape, which is the de-facto interchange format; artm
//! implements that shape once, in [`crate::openai`], and a vendor is then a
//! base URL plus a credential.
//!
//! ## The catalogue is not only artm's
//!
//! **A vendor artm has never heard of is one config entry away.** The built-in
//! table below is a convenience — a name that stands for an endpoint, a wire
//! and a variable — and [`Catalogue`] is the built-in table *plus whatever the
//! user wrote down*, which is what makes "vendor agnostic" a property of the
//! program rather than a claim about this file. `[[provider.vendors]]` in
//! artm's own configuration adds an entry, and an entry whose `id` matches a
//! built-in replaces it, so a gateway standing in front of OpenAI is expressible
//! without renaming it.
//!
//! Two consequences are deliberate:
//!
//! - **A `Vendor` is owned, not `&'static`.** It used to be a `&'static` into a
//!   `const` table, which is exactly what a table nobody can add to looks like
//!   in the type system. The cost of owning it is a `String` per field on a
//!   dozen values built once per process; the benefit is that the user's
//!   entries and artm's are the same kind of thing, listed by the same code and
//!   resolved by the same rules.
//! - **A catalogue is a value and not a global.** It is built from the
//!   configuration that is in force and handed to whatever needs it. A process
//!   whose configuration names four extra vendors and a test that names none
//!   are then the same code path, and nothing has to be installed into a
//!   `static` before the first lookup — which is the kind of ordering
//!   requirement that works until the day something looks the vendor up during
//!   configuration loading.
//!
//! Verified 2026-12-15. Treat every URL here as a reading with a date, the way
//! `AGENT.md` asks of every other measurement in this tree.

use crate::model::Model;

/// Which request shape a vendor speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wire {
    /// Anthropic's `POST /v1/messages`. See [`crate::anthropic`].
    Anthropic,
    /// `POST /v1/chat/completions`, the OpenAI shape. See [`crate::openai`].
    OpenAi,
}

impl Wire {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai-compatible",
        }
    }

    /// Read a wire from what a user wrote in a configuration file.
    ///
    /// Both spellings of the OpenAI shape are accepted, because both are in
    /// this tree already: `provider.kind` calls it `openai-compatible` and
    /// everybody else in the world calls it `openai`. Refusing one of them
    /// would be a configuration error about artm's vocabulary rather than
    /// about the user's endpoint.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "anthropic" => Some(Self::Anthropic),
            "openai" | "openai-compatible" | "openai_compatible" => Some(Self::OpenAi),
            _ => None,
        }
    }

    /// The spellings [`Self::parse`] takes, for an error that names them.
    #[must_use]
    pub const fn spellings() -> &'static str {
        "anthropic, openai (also spelled openai-compatible)"
    }
}

/// How an OpenAI-shaped stream says it is finished.
///
/// Part of the request format rather than a property of the wire as a whole,
/// because the OpenAI shape is a convention many servers imitate and they do
/// not all end it the same way. OpenAI itself sends `data: [DONE]`; some
/// gateways and local servers send a chunk with a `finish_reason` and close
/// the connection. The Anthropic wire has one answer, `message_stop`, and
/// ignores this.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StreamEnd {
    /// Only `data: [DONE]` ends the stream. A connection that closes before
    /// it is a truncated stream, whatever arrived first.
    #[default]
    Done,
    /// `[DONE]` ends it, and so does a clean close after a chunk that carried
    /// a `finish_reason`. A close with no `finish_reason` seen is still a
    /// truncated stream.
    FinishReason,
}

impl StreamEnd {
    /// How it is written in a configuration file.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::FinishReason => "finish",
        }
    }

    /// Read one from what a user wrote.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "done" | "[done]" => Some(Self::Done),
            "finish" | "finish_reason" | "finish-reason" => Some(Self::FinishReason),
            _ => None,
        }
    }

    /// The spellings [`Self::parse`] takes, for an error that names them.
    #[must_use]
    pub const fn spellings() -> &'static str {
        "done (wait for [DONE]), finish (a clean close after a finish_reason also ends it)"
    }
}

/// Who put a vendor in the catalogue.
///
/// Carried so the interface can say "this one is yours". A list where the
/// user's own four entries are indistinguishable from artm's fourteen is a list
/// in which a typo in a `base_url` looks like a vendor artm is wrong about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// Compiled in, from the table in this module.
    Builtin,
    /// From `[[provider.vendors]]` in the user's configuration.
    Config,
}

impl Source {
    #[must_use]
    pub const fn is_config(self) -> bool {
        matches!(self, Self::Config)
    }
}

/// Somewhere artm can send a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vendor {
    /// What a user types: `provider.vendor = "groq"`.
    pub id: String,
    /// What a human reads.
    pub label: String,
    /// The API root, without a trailing slash. The wire appends its own path.
    pub base_url: String,
    /// Which request shape to speak.
    pub wire: Wire,
    /// How a stream on the OpenAI wire ends. See [`StreamEnd`].
    pub stream_end: StreamEnd,
    /// The environment variables this vendor's own tooling reads, most
    /// canonical first.
    ///
    /// More than one because the ecosystem is not consistent — Google's own
    /// libraries read `GEMINI_API_KEY` and `GOOGLE_API_KEY` both — and because
    /// a user who already has a working key in their shell should not have to
    /// learn which name artm preferred. A config entry names its own with
    /// `api_key_env`, which is the whole of "name the API key".
    pub env_vars: Vec<String>,
    /// One model id that existed when this entry was written, for the
    /// interface to show as an example.
    ///
    /// **Not a recommendation and not a default.** See this module's header:
    /// a compiled-in catalogue is stale within a month, so this is shown with
    /// the word "example" next to it and is never silently used. Empty is
    /// allowed, and is what a config entry has unless its author wrote one.
    pub example_model: String,
    /// Whether this endpoint expects a key at all. Local servers do not.
    pub needs_key: bool,
    /// One line for the interface, saying what is distinctive about it.
    pub note: String,
    /// Built in, or the user's own.
    pub source: Source,
}

impl Vendor {
    /// Words `/vendor` takes in the place an id goes, which an id therefore
    /// cannot be.
    ///
    /// `/vendor set` would otherwise be either a switch to a vendor called
    /// `set` or an edit with its id missing, and whichever reading won, the
    /// other entry would be one nobody could reach from the interface.
    pub const RESERVED_IDS: [&'static str; 4] = ["save", "add", "set", "remove"];

    /// A vendor the user described, with everything else at its default.
    ///
    /// The three arguments are the three things an endpoint cannot be guessed
    /// from. Everything else has an answer that is right more often than not:
    /// the label is the id, the wire is the one every gateway speaks, and a
    /// vendor needs a key exactly when a variable was named for it.
    #[must_use]
    pub fn config(id: impl Into<String>, base_url: impl Into<String>, wire: Wire) -> Self {
        let id = id.into();
        Self {
            label: id.clone(),
            id,
            base_url: base_url.into(),
            wire,
            stream_end: StreamEnd::Done,
            env_vars: Vec::new(),
            example_model: String::new(),
            needs_key: false,
            note: String::new(),
            source: Source::Config,
        }
    }

    /// Name the variable this vendor's key is read from.
    ///
    /// Naming one makes the vendor one that needs a key, because that is what
    /// naming it means. A user who wants an endpoint that reads a variable
    /// *when it is there* and works without one otherwise is describing two
    /// different endpoints.
    #[must_use]
    pub fn with_env(mut self, vars: impl IntoIterator<Item = String>) -> Self {
        self.env_vars = vars.into_iter().filter(|v| !v.trim().is_empty()).collect();
        self.needs_key = self.needs_key || !self.env_vars.is_empty();
        self
    }

    /// Whether this vendor's credential is resolvable in this process right
    /// now, and which variable supplied it.
    ///
    /// Returns the **name** of the variable, never its value: nothing in artm
    /// that reports a credential may carry one, and a function returning the
    /// secret would eventually be called by something that logs its result.
    #[must_use]
    pub fn resolved_from(&self) -> Option<&str> {
        self.env_vars
            .iter()
            .find(|var| std::env::var(var.as_str()).is_ok_and(|v| !v.trim().is_empty()))
            .map(String::as_str)
    }

    /// Whether a turn could be taken against this vendor as things stand.
    ///
    /// A local server needs no key, so it is ready as soon as it is running —
    /// which this cannot know and does not claim. "Ready" here means artm has
    /// what it needs, not that the endpoint is up; the probe answers that.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        !self.needs_key || self.resolved_from().is_some()
    }

    /// The example model as a [`Model`], when there is one.
    ///
    /// `None` rather than a default for an entry with no example, because the
    /// one thing this value is for is being shown with the word "example" next
    /// to it, and an invented id shown that way is the stale catalogue this
    /// module exists to avoid.
    #[must_use]
    pub fn example(&self) -> Option<Model> {
        if self.example_model.trim().is_empty() {
            return None;
        }
        Model::new(&self.example_model).ok()
    }

    /// What `/vendor` and the setup page show as this entry's example.
    #[must_use]
    pub fn example_or_blank(&self) -> &str {
        &self.example_model
    }

    /// Check an entry a user wrote, or say what is wrong with it.
    ///
    /// The rules are the ones the built-in table's own tests assert of artm's
    /// entries, applied to the user's — a trailing slash produces
    /// `//v1/chat/completions`, which some gateways serve and some 404 on, and
    /// an endpoint that is not `http(s)` is not one `reqwest` will send to.
    /// Refusing here is the point: the alternative is a vendor the setup view
    /// offers and the backend cannot reach, which is the same failure Azure is
    /// deliberately absent for.
    pub fn validate(&self) -> Result<(), String> {
        if self.id.trim().is_empty() {
            return Err("a vendor needs an id: it is the word `provider.vendor` takes".to_owned());
        }
        if self.id != self.id.to_ascii_lowercase() || self.id.contains(char::is_whitespace) {
            return Err(format!(
                "vendor id {:?} must be lower case and one word: it is typed at `/vendor`",
                self.id
            ));
        }
        if Self::RESERVED_IDS.contains(&self.id.as_str()) {
            return Err(format!(
                "vendor id {:?} is a word `/vendor` takes, so it cannot also be a vendor",
                self.id
            ));
        }
        if self.base_url.trim().is_empty() {
            return Err(format!(
                "vendor {:?} has no base_url, so nothing can be sent to it",
                self.id
            ));
        }
        if !(self.base_url.starts_with("http://") || self.base_url.starts_with("https://")) {
            return Err(format!(
                "vendor {:?}: base_url {:?} is not an http(s) endpoint",
                self.id, self.base_url
            ));
        }
        if self.base_url.ends_with('/') {
            return Err(format!(
                "vendor {:?}: base_url {:?} ends in a slash, which makes a doubled path some \
                 gateways serve and some 404 on",
                self.id, self.base_url
            ));
        }
        if self.base_url.contains('?') {
            return Err(format!(
                "vendor {:?}: base_url {:?} carries a query string, which artm does not send",
                self.id, self.base_url
            ));
        }
        if self.needs_key && self.env_vars.is_empty() {
            // Not an error: `/key save <id>` writes a credential under the
            // vendor's own id and `resolve_provider_in` reaches for it, so an
            // entry with a key and no variable is a perfectly ordinary way to
            // configure one. It is only unlistable as "ready in this shell".
            return Ok(());
        }
        Ok(())
    }
}

/// The vendors artm can reach: the built-in table, plus the user's own.
///
/// Built from a configuration and handed to whatever needs it. See this
/// module's header for why this is a value rather than a `static` somebody
/// installs into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Catalogue {
    vendors: Vec<Vendor>,
}

impl Default for Catalogue {
    fn default() -> Self {
        Self::builtin()
    }
}

impl Catalogue {
    /// Just the table in this module.
    #[must_use]
    pub fn builtin() -> Self {
        Self { vendors: BUILTIN.iter().map(Builtin::to_vendor).collect() }
    }

    /// The built-in table with the user's entries merged over it.
    ///
    /// An entry whose id matches a built-in **replaces** it in place, keeping
    /// its position in the list: a user who points `openai` at a gateway has
    /// said which endpoint `openai` means here, and a list that then showed
    /// both would be a list with two answers to one word. A new id is appended,
    /// after artm's own, in the order written.
    ///
    /// Every entry is checked before any is installed, and the first bad one
    /// stops the whole merge: a half-applied catalogue is a configuration whose
    /// meaning depends on which entry failed.
    pub fn with_config(extra: impl IntoIterator<Item = Vendor>) -> Result<Self, String> {
        let mut out = Self::builtin();
        let mut seen: Vec<String> = Vec::new();
        for vendor in extra {
            vendor.validate()?;
            if seen.contains(&vendor.id) {
                return Err(format!(
                    "vendor {:?} is declared twice: one id is one endpoint, and the second \
                     would silently win",
                    vendor.id
                ));
            }
            seen.push(vendor.id.clone());
            match out.vendors.iter_mut().find(|v| v.id == vendor.id) {
                Some(slot) => *slot = vendor,
                None => out.vendors.push(vendor),
            }
        }
        Ok(out)
    }

    /// Look a vendor up by id.
    #[must_use]
    pub fn find(&self, id: &str) -> Option<&Vendor> {
        self.vendors.iter().find(|v| v.id.eq_ignore_ascii_case(id))
    }

    /// Every vendor, in the order the interface lists them.
    pub fn iter(&self) -> std::slice::Iter<'_, Vendor> {
        self.vendors.iter()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.vendors.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.vendors.is_empty()
    }

    /// Every vendor id, for an error message that names the alternatives.
    #[must_use]
    pub fn ids(&self) -> Vec<&str> {
        self.vendors.iter().map(|v| v.id.as_str()).collect()
    }

    /// The vendors whose credential is already in this process's environment.
    ///
    /// What the interface leads with when nothing is configured: a user with
    /// `OPENAI_API_KEY` already exported should be told that, not asked to go
    /// and find a key they have.
    #[must_use]
    pub fn ready(&self) -> Vec<&Vendor> {
        self.vendors.iter().filter(|v| v.needs_key && v.resolved_from().is_some()).collect()
    }
}

impl<'a> IntoIterator for &'a Catalogue {
    type Item = &'a Vendor;
    type IntoIter = std::slice::Iter<'a, Vendor>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// One row of the compiled-in table.
///
/// A separate type from [`Vendor`] so the table below stays a `const` of string
/// literals that can be read as data, rather than fourteen calls to a builder.
/// It is converted once, when a [`Catalogue`] is built.
struct Builtin {
    id: &'static str,
    label: &'static str,
    base_url: &'static str,
    wire: Wire,
    env_vars: &'static [&'static str],
    example_model: &'static str,
    needs_key: bool,
    note: &'static str,
}

impl Builtin {
    fn to_vendor(&self) -> Vendor {
        Vendor {
            id: self.id.to_owned(),
            label: self.label.to_owned(),
            base_url: self.base_url.to_owned(),
            wire: self.wire,
            stream_end: StreamEnd::Done,
            env_vars: self.env_vars.iter().map(|v| (*v).to_owned()).collect(),
            example_model: self.example_model.to_owned(),
            needs_key: self.needs_key,
            note: self.note.to_owned(),
            source: Source::Builtin,
        }
    }
}

/// Every vendor artm ships knowing about, in the order the interface lists
/// them.
///
/// The order is deliberate: the two artm has been driven against most, then the
/// large hosted vendors, then the aggregators, then the local servers. A list
/// sorted alphabetically would put Azure first, which is the hardest one to
/// configure.
const BUILTIN: &[Builtin] = &[
    Builtin {
        id: "anthropic",
        label: "Anthropic",
        base_url: "https://api.anthropic.com",
        wire: Wire::Anthropic,
        env_vars: &["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"],
        example_model: "claude-opus-5-5",
        needs_key: true,
        note: "artm's own wire, and the one every optional parameter is sent to",
    },
    Builtin {
        id: "openai",
        label: "OpenAI",
        base_url: "https://api.openai.com/v1",
        wire: Wire::OpenAi,
        env_vars: &["OPENAI_API_KEY"],
        example_model: "gpt-5",
        needs_key: true,
        note: "the shape every vendor below also speaks",
    },
    Builtin {
        id: "google",
        label: "Google Gemini",
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        wire: Wire::OpenAi,
        env_vars: &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        example_model: "gemini-2.5-pro",
        needs_key: true,
        note: "Gemini behind an OpenAI-compatible endpoint of Google's own",
    },
    Builtin {
        id: "xai",
        label: "xAI",
        base_url: "https://api.x.ai/v1",
        wire: Wire::OpenAi,
        env_vars: &["XAI_API_KEY"],
        example_model: "grok-4",
        needs_key: true,
        note: "Grok",
    },
    Builtin {
        id: "deepseek",
        label: "DeepSeek",
        base_url: "https://api.deepseek.com/v1",
        wire: Wire::OpenAi,
        env_vars: &["DEEPSEEK_API_KEY"],
        example_model: "deepseek-reasoner",
        needs_key: true,
        note: "cheap, and strong at code",
    },
    Builtin {
        id: "kimi-coding",
        label: "Kimi Coding",
        base_url: "https://api.kimi.ai/coding/v1",
        wire: Wire::OpenAi,
        env_vars: &["KIMI_API_KEY"],
        example_model: "kimi-for-coding",
        needs_key: true,
        note: "Moonshot's coding plan endpoint",
    },
    Builtin {
        id: "mistral",
        label: "Mistral",
        base_url: "https://api.mistral.ai/v1",
        wire: Wire::OpenAi,
        env_vars: &["MISTRAL_API_KEY"],
        example_model: "mistral-large-latest",
        needs_key: true,
        note: "European hosting",
    },
    Builtin {
        id: "groq",
        label: "Groq",
        base_url: "https://api.groq.com/openai/v1",
        wire: Wire::OpenAi,
        env_vars: &["GROQ_API_KEY"],
        example_model: "llama-3.3-70b-versatile",
        needs_key: true,
        note: "open-weight models, very fast",
    },
    Builtin {
        id: "cerebras",
        label: "Cerebras",
        base_url: "https://api.cerebras.ai/v1",
        wire: Wire::OpenAi,
        env_vars: &["CEREBRAS_API_KEY"],
        example_model: "llama-3.3-70b",
        needs_key: true,
        note: "open-weight models, very fast",
    },
    Builtin {
        id: "openrouter",
        label: "OpenRouter",
        base_url: "https://openrouter.ai/api/v1",
        wire: Wire::OpenAi,
        env_vars: &["OPENROUTER_API_KEY"],
        example_model: "anthropic/claude-sonnet-4.5",
        needs_key: true,
        note: "one key for many vendors; model ids are prefixed by vendor",
    },
    Builtin {
        id: "together",
        label: "Together",
        base_url: "https://api.together.xyz/v1",
        wire: Wire::OpenAi,
        env_vars: &["TOGETHER_API_KEY"],
        example_model: "deepseek-ai/DeepSeek-V3",
        needs_key: true,
        note: "hosted open-weight models",
    },
    Builtin {
        id: "fireworks",
        label: "Fireworks",
        base_url: "https://api.fireworks.ai/inference/v1",
        wire: Wire::OpenAi,
        env_vars: &["FIREWORKS_API_KEY"],
        example_model: "accounts/fireworks/models/deepseek-v3",
        needs_key: true,
        note: "hosted open-weight models",
    },
    Builtin {
        id: "ollama",
        label: "Ollama (local)",
        base_url: "http://localhost:11434/v1",
        wire: Wire::OpenAi,
        env_vars: &[],
        example_model: "qwen3:32b",
        needs_key: false,
        note: "no key; artm talks to the daemon you already run",
    },
    Builtin {
        id: "llama-cpp",
        label: "llama.cpp / vLLM / LM Studio (local)",
        base_url: "http://localhost:8080/v1",
        wire: Wire::OpenAi,
        env_vars: &[],
        example_model: "local-model",
        needs_key: false,
        note: "any local server speaking the OpenAI shape; set base_url to its port",
    },
];

/// **Azure OpenAI is deliberately absent from the built-in table, and this is
/// where that is recorded.**
///
/// It speaks the chat-completions *body* and not the rest of the protocol: it
/// authenticates with an `api-key` header rather than `Authorization: Bearer`,
/// and it requires an `api-version` query parameter that is not optional.
/// [`crate::openai`] sends a bearer token and no query string, so an Azure
/// entry would be a vendor the setup view offers and the backend cannot reach.
///
/// Listing it with a note saying "configure it yourself" was the first version
/// of this and was worse than leaving it out: the list is what somebody reads
/// when nothing works yet, and an entry that cannot work is the one thing it
/// must not contain. [`Vendor::validate`] refuses a user's entry for the same
/// reason — a `base_url` with a query string in it is refused by name.
///
/// Admitting it is a small, specific piece of work — an auth style and a query
/// string per vendor, about thirty lines — and it is not done because it cannot
/// be tested here against a real resource. Shipping untested auth against a
/// paid endpoint is how a user gets a 401 they cannot debug.
pub const WHY_NO_AZURE: &str = "Azure OpenAI needs an api-key header and an api-version query \
                                parameter, neither of which artm sends";

#[cfg(test)]
mod tests {
    use super::*;

    /// A duplicate id would make `find` return whichever came first and the
    /// interface list a vendor twice.
    #[test]
    fn every_vendor_id_is_unique_and_lower_case() {
        let mut seen = std::collections::BTreeSet::new();
        for v in &Catalogue::builtin() {
            assert!(seen.insert(v.id.clone()), "{} appears twice", v.id);
            assert_eq!(v.id, v.id.to_ascii_lowercase(), "{} is not lower case", v.id);
            assert!(!v.label.is_empty());
            assert!(!v.note.is_empty(), "{} has no note", v.id);
        }
    }

    /// Every listed vendor is one the backend can actually reach, which is
    /// `validate`'s whole job — so artm's own table is held to the rule the
    /// user's entries are held to, by the same function.
    #[test]
    fn every_built_in_entry_passes_the_check_a_users_entry_must_pass() {
        for v in &Catalogue::builtin() {
            v.validate().unwrap_or_else(|e| panic!("{}: {e}", v.id));
        }
        assert_eq!(Catalogue::builtin().find("azure"), None, "listed and unreachable is worse");
    }

    /// Anthropic is the only built-in vendor on the Anthropic wire, and the
    /// only one whose example model artm has a parameter table for.
    #[test]
    fn exactly_one_built_in_vendor_speaks_the_anthropic_wire() {
        let c = Catalogue::builtin();
        let anthropic: Vec<&str> =
            c.iter().filter(|v| v.wire == Wire::Anthropic).map(|v| v.id.as_str()).collect();
        assert_eq!(anthropic, vec!["anthropic"]);
        assert!(c.find("anthropic").expect("anthropic").example().is_some_and(|m| m.is_known()));
    }

    /// The example model has to be a model id artm can hold, or the interface
    /// shows an example it could not act on.
    #[test]
    fn every_example_model_is_a_representable_id() {
        for v in &Catalogue::builtin() {
            assert!(v.example().is_some(), "{}: {:?} is not a usable id", v.id, v.example_model);
        }
    }

    /// A local server needs no key and must not be listed as blocked on one.
    #[test]
    fn a_local_vendor_is_ready_without_a_credential() {
        let c = Catalogue::builtin();
        let ollama = c.find("ollama").expect("ollama");
        assert!(!ollama.needs_key);
        assert!(ollama.env_vars.is_empty());
        assert!(ollama.is_ready(), "a local server is not waiting on a key");
        assert_eq!(ollama.resolved_from(), None);
    }

    #[test]
    fn find_is_case_insensitive_and_reports_the_unknown() {
        let c = Catalogue::builtin();
        assert_eq!(c.find("GROQ").map(|v| v.id.as_str()), Some("groq"));
        assert_eq!(c.find("nope"), None);
        assert!(c.ids().contains(&"openrouter"));
    }

    /// The point of the whole module: an endpoint artm has never heard of is
    /// one entry away, and it is the same kind of thing as artm's own.
    #[test]
    fn a_configured_vendor_joins_the_catalogue_and_is_marked_as_the_users() {
        let lumo = Vendor::config("lumo", "https://api.lumo.example/v1", Wire::OpenAi)
            .with_env(["LUMO_API_KEY".to_owned()]);
        let c = Catalogue::with_config([lumo]).expect("a good entry");
        let found = c.find("lumo").expect("lumo is in the catalogue");
        assert_eq!(found.source, Source::Config);
        assert!(found.needs_key, "naming a variable is what makes a key required");
        assert_eq!(found.env_vars, vec!["LUMO_API_KEY".to_owned()]);
        assert_eq!(found.label, "lumo", "the label falls back to the id");
        assert!(found.example().is_none(), "no example was written, so none is shown");
        assert!(c.find("anthropic").is_some(), "the built-ins are still there");
        assert_eq!(c.len(), Catalogue::builtin().len() + 1);
    }

    /// A local gateway is a vendor too, and naming no variable is how you say
    /// so. This is the second of the two entries in the config example.
    #[test]
    fn a_configured_vendor_with_no_variable_needs_no_key() {
        let gw = Vendor::config("work-gw", "http://10.0.0.4:8080", Wire::OpenAi);
        let c = Catalogue::with_config([gw]).expect("a good entry");
        let found = c.find("work-gw").expect("work-gw");
        assert!(!found.needs_key);
        assert!(found.is_ready(), "nothing is being waited for");
    }

    /// Pointing a built-in id at your own endpoint replaces it rather than
    /// adding a second answer to one word.
    #[test]
    fn a_configured_vendor_may_replace_a_built_in_in_place() {
        let builtin = Catalogue::builtin();
        let at = builtin.iter().position(|v| v.id == "openai").expect("openai");
        let mine = Vendor::config("openai", "http://localhost:9000/v1", Wire::OpenAi)
            .with_env(["GATEWAY_KEY".to_owned()]);
        let c = Catalogue::with_config([mine]).expect("a good entry");
        assert_eq!(c.len(), builtin.len(), "replaced, not appended");
        let found = c.find("openai").expect("openai");
        assert_eq!(found.base_url, "http://localhost:9000/v1");
        assert_eq!(found.source, Source::Config);
        assert_eq!(c.iter().position(|v| v.id == "openai"), Some(at), "and in the same place");
    }

    /// Every way a user's entry can be unreachable, refused by name. An entry
    /// the setup view offers and the backend cannot reach is the failure this
    /// whole function exists to prevent.
    #[test]
    fn an_unreachable_entry_is_refused_with_the_reason_in_it() {
        let cases = [
            (Vendor::config("", "https://x.example", Wire::OpenAi), "id"),
            (Vendor::config("Lumo", "https://x.example", Wire::OpenAi), "lower case"),
            (Vendor::config("two words", "https://x.example", Wire::OpenAi), "lower case"),
            (Vendor::config("lumo", "", Wire::OpenAi), "base_url"),
            (Vendor::config("lumo", "api.lumo.example", Wire::OpenAi), "http(s)"),
            (Vendor::config("lumo", "https://api.lumo.example/v1/", Wire::OpenAi), "slash"),
            (Vendor::config("lumo", "https://x.example?v=1", Wire::OpenAi), "query string"),
        ];
        for (vendor, wanted) in cases {
            let e = Catalogue::with_config([vendor.clone()])
                .expect_err(&format!("{:?} must be refused", vendor.base_url));
            assert!(e.contains(wanted), "{e:?} does not mention {wanted:?}");
        }
    }

    /// Two entries with one id is a configuration with two answers to one word,
    /// and the second would win silently.
    #[test]
    fn one_id_declared_twice_is_refused_rather_than_resolved() {
        let a = Vendor::config("lumo", "https://a.example/v1", Wire::OpenAi);
        let b = Vendor::config("lumo", "https://b.example/v1", Wire::OpenAi);
        let e = Catalogue::with_config([a, b]).expect_err("declared twice");
        assert!(e.contains("twice"), "{e}");
    }

    /// Both spellings of the OpenAI shape, because both are in this tree.
    /// A vendor called `set` could not be switched to: `/vendor set` is an
    /// edit.
    #[test]
    fn an_id_that_is_a_word_vendor_takes_is_refused() {
        for id in Vendor::RESERVED_IDS {
            let e = Vendor::config(id, "https://x.example/v1", Wire::OpenAi)
                .validate()
                .expect_err("reserved");
            assert!(e.contains("word `/vendor` takes"), "{e}");
            assert!(Catalogue::builtin().find(id).is_none(), "and no built-in uses it");
        }
    }

    #[test]
    fn a_wire_is_read_from_either_spelling_and_an_unknown_one_is_refused() {
        assert_eq!(Wire::parse("anthropic"), Some(Wire::Anthropic));
        assert_eq!(Wire::parse("openai"), Some(Wire::OpenAi));
        assert_eq!(Wire::parse("OpenAI-Compatible"), Some(Wire::OpenAi));
        assert_eq!(Wire::parse("ollama"), None);
        assert!(Wire::spellings().contains("anthropic"));
    }

    /// Nothing in this module may return a secret. The function that reports a
    /// credential returns the variable's *name*, and this is the test that
    /// fails if somebody changes it to return the value.
    #[test]
    fn a_resolved_credential_is_reported_by_variable_name_and_never_by_value() {
        let probe = Vendor::config("probe", "http://localhost", Wire::OpenAi)
            .with_env(["ARTM_VENDOR_TEST_KEY_THAT_IS_NOT_SET".to_owned()]);
        assert_eq!(probe.resolved_from(), None, "an unset variable resolves to nothing");
        assert!(!probe.is_ready());
        // And whatever the real environment holds, what comes back is a name
        // from the table rather than anything read out of the environment.
        if let Some(name) = Catalogue::builtin().find("openai").expect("openai").resolved_from() {
            assert_eq!(name, "OPENAI_API_KEY");
        }
    }
}
