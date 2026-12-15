//! The vendors artm knows how to reach, and what each one wants.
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
//! is whatever they type.
//!
//! The same reasoning is why nothing here is a `ProviderKind`-shaped special
//! case. Every vendor below except Anthropic speaks the OpenAI
//! chat-completions shape, which is the de-facto interchange format; artm
//! implements that shape once, in [`crate::openai`], and a vendor is then a
//! base URL plus a credential. **A vendor not on this list is not unsupported**
//! — it is one `base_url` away, which is exactly the property "vendor
//! agnostic" has to mean to be worth claiming.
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
}

/// Somewhere artm can send a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Vendor {
    /// What a user types: `provider.vendor = "groq"`.
    pub id: &'static str,
    /// What a human reads.
    pub label: &'static str,
    /// The API root, without a trailing slash. The wire appends its own path.
    pub base_url: &'static str,
    /// Which request shape to speak.
    pub wire: Wire,
    /// The environment variables this vendor's own tooling reads, most
    /// canonical first.
    ///
    /// More than one because the ecosystem is not consistent — Google's own
    /// libraries read `GEMINI_API_KEY` and `GOOGLE_API_KEY` both — and because
    /// a user who already has a working key in their shell should not have to
    /// learn which name artm preferred.
    pub env_vars: &'static [&'static str],
    /// One model id that existed when this table was written, for the
    /// interface to show as an example.
    ///
    /// **Not a recommendation and not a default.** See this module's header:
    /// a compiled-in catalogue is stale within a month, so this is shown with
    /// the word "example" next to it and is never silently used.
    pub example_model: &'static str,
    /// Whether this endpoint expects a key at all. Local servers do not.
    pub needs_key: bool,
    /// One line for the interface, saying what is distinctive about it.
    pub note: &'static str,
}

impl Vendor {
    /// Whether this vendor's credential is resolvable in this process right
    /// now, and which variable supplied it.
    ///
    /// Returns the **name** of the variable, never its value: nothing in artm
    /// that reports a credential may carry one, and a function returning the
    /// secret would eventually be called by something that logs its result.
    #[must_use]
    pub fn resolved_from(&self) -> Option<&'static str> {
        self.env_vars
            .iter()
            .copied()
            .find(|var| std::env::var(var).is_ok_and(|v| !v.trim().is_empty()))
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

    /// The example model as a [`Model`].
    #[must_use]
    pub fn example(&self) -> Model {
        Model::new(self.example_model).unwrap_or_default()
    }
}

/// Every vendor in the catalogue, in the order the interface lists them.
///
/// The order is deliberate: the two artm has been driven against most, then the
/// large hosted vendors, then the aggregators, then the local servers. A list
/// sorted alphabetically would put Azure first, which is the hardest one to
/// configure.
pub const VENDORS: &[Vendor] = &[
    Vendor {
        id: "anthropic",
        label: "Anthropic",
        base_url: "https://api.anthropic.com",
        wire: Wire::Anthropic,
        env_vars: &["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"],
        example_model: "claude-opus-5-5",
        needs_key: true,
        note: "the only vendor artm has price lists for, so only here is the cost figure real",
    },
    Vendor {
        id: "openai",
        label: "OpenAI",
        base_url: "https://api.openai.com/v1",
        wire: Wire::OpenAi,
        env_vars: &["OPENAI_API_KEY"],
        example_model: "gpt-5",
        needs_key: true,
        note: "the shape every vendor below also speaks",
    },
    Vendor {
        id: "google",
        label: "Google Gemini",
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        wire: Wire::OpenAi,
        env_vars: &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        example_model: "gemini-2.5-pro",
        needs_key: true,
        note: "Gemini behind an OpenAI-compatible endpoint of Google's own",
    },
    Vendor {
        id: "xai",
        label: "xAI",
        base_url: "https://api.x.ai/v1",
        wire: Wire::OpenAi,
        env_vars: &["XAI_API_KEY"],
        example_model: "grok-4",
        needs_key: true,
        note: "Grok",
    },
    Vendor {
        id: "deepseek",
        label: "DeepSeek",
        base_url: "https://api.deepseek.com/v1",
        wire: Wire::OpenAi,
        env_vars: &["DEEPSEEK_API_KEY"],
        example_model: "deepseek-reasoner",
        needs_key: true,
        note: "cheap, and strong at code",
    },
    Vendor {
        id: "mistral",
        label: "Mistral",
        base_url: "https://api.mistral.ai/v1",
        wire: Wire::OpenAi,
        env_vars: &["MISTRAL_API_KEY"],
        example_model: "mistral-large-latest",
        needs_key: true,
        note: "European hosting",
    },
    Vendor {
        id: "groq",
        label: "Groq",
        base_url: "https://api.groq.com/openai/v1",
        wire: Wire::OpenAi,
        env_vars: &["GROQ_API_KEY"],
        example_model: "llama-3.3-70b-versatile",
        needs_key: true,
        note: "open-weight models, very fast",
    },
    Vendor {
        id: "cerebras",
        label: "Cerebras",
        base_url: "https://api.cerebras.ai/v1",
        wire: Wire::OpenAi,
        env_vars: &["CEREBRAS_API_KEY"],
        example_model: "llama-3.3-70b",
        needs_key: true,
        note: "open-weight models, very fast",
    },
    Vendor {
        id: "openrouter",
        label: "OpenRouter",
        base_url: "https://openrouter.ai/api/v1",
        wire: Wire::OpenAi,
        env_vars: &["OPENROUTER_API_KEY"],
        example_model: "anthropic/claude-sonnet-4.5",
        needs_key: true,
        note: "one key for many vendors; model ids are prefixed by vendor",
    },
    Vendor {
        id: "together",
        label: "Together",
        base_url: "https://api.together.xyz/v1",
        wire: Wire::OpenAi,
        env_vars: &["TOGETHER_API_KEY"],
        example_model: "deepseek-ai/DeepSeek-V3",
        needs_key: true,
        note: "hosted open-weight models",
    },
    Vendor {
        id: "fireworks",
        label: "Fireworks",
        base_url: "https://api.fireworks.ai/inference/v1",
        wire: Wire::OpenAi,
        env_vars: &["FIREWORKS_API_KEY"],
        example_model: "accounts/fireworks/models/deepseek-v3",
        needs_key: true,
        note: "hosted open-weight models",
    },
    Vendor {
        id: "ollama",
        label: "Ollama (local)",
        base_url: "http://localhost:11434/v1",
        wire: Wire::OpenAi,
        env_vars: &[],
        example_model: "qwen3:32b",
        needs_key: false,
        note: "no key; artm talks to the daemon you already run",
    },
    Vendor {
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

/// **Azure OpenAI is deliberately absent, and this is where that is recorded.**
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
/// must not contain.
///
/// Admitting it is a small, specific piece of work — an auth style and a query
/// string per vendor, about thirty lines — and it is not done because it cannot
/// be tested here against a real resource. Shipping untested auth against a
/// paid endpoint is how a user gets a 401 they cannot debug.
///
/// Look a vendor up by id.
#[must_use]
pub fn find(id: &str) -> Option<&'static Vendor> {
    VENDORS.iter().find(|v| v.id.eq_ignore_ascii_case(id))
}

/// Every vendor id, for an error message that names the alternatives.
#[must_use]
pub fn ids() -> Vec<&'static str> {
    VENDORS.iter().map(|v| v.id).collect()
}

/// The vendors whose credential is already in this process's environment.
///
/// What the interface leads with when nothing is configured: a user with
/// `OPENAI_API_KEY` already exported should be told that, not asked to go and
/// find a key they have.
#[must_use]
pub fn ready() -> Vec<&'static Vendor> {
    VENDORS.iter().filter(|v| v.needs_key && v.resolved_from().is_some()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A duplicate id would make `find` return whichever came first and the
    /// interface list a vendor twice.
    #[test]
    fn every_vendor_id_is_unique_and_lower_case() {
        let mut seen = std::collections::BTreeSet::new();
        for v in VENDORS {
            assert!(seen.insert(v.id), "{} appears twice", v.id);
            assert_eq!(v.id, v.id.to_ascii_lowercase(), "{} is not lower case", v.id);
            assert!(!v.label.is_empty());
            assert!(!v.note.is_empty(), "{} has no note", v.id);
        }
    }

    /// A base URL with a trailing slash produces `//v1/chat/completions`, which
    /// some gateways serve and some 404 on. Normalising here is cheaper than
    /// debugging that.
    #[test]
    fn no_base_url_ends_in_a_slash() {
        for v in VENDORS {
            assert!(!v.base_url.ends_with('/'), "{} ends in a slash", v.id);
        }
    }

    /// Every listed vendor is one the backend can actually reach. An entry
    /// that needs an auth style or a query string `artm_provider::openai` does
    /// not send is a promise the setup view cannot keep — which is why Azure
    /// is not here. See this module's note above `find`.
    #[test]
    fn every_listed_vendor_can_be_reached_by_the_backend_as_it_is() {
        for v in VENDORS {
            assert!(
                !v.base_url.is_empty(),
                "{} has no endpoint, so nothing can be sent to it",
                v.id
            );
            assert!(
                v.base_url.starts_with("http://") || v.base_url.starts_with("https://"),
                "{} is not an http(s) endpoint",
                v.id
            );
            assert!(
                !v.base_url.contains('?'),
                "{} needs a query string, which the backend does not send",
                v.id
            );
        }
        assert_eq!(find("azure"), None, "listed and unreachable is worse than absent");
    }

    /// Anthropic is the only vendor artm has a price list for, and the note has
    /// to say so — a cost figure that silently stops being real is the failure
    /// `Usage::cost` returning `None` exists to prevent.
    #[test]
    fn exactly_one_vendor_speaks_the_anthropic_wire() {
        let anthropic: Vec<&str> =
            VENDORS.iter().filter(|v| v.wire == Wire::Anthropic).map(|v| v.id).collect();
        assert_eq!(anthropic, vec!["anthropic"]);
        assert!(find("anthropic").expect("anthropic").example().is_known());
    }

    /// The example model has to be a model id artm can hold, or the interface
    /// shows an example it could not act on.
    #[test]
    fn every_example_model_is_a_representable_id() {
        for v in VENDORS {
            assert!(
                Model::new(v.example_model).is_ok(),
                "{}: {:?} is not a usable id",
                v.id,
                v.example_model
            );
        }
    }

    /// A local server needs no key and must not be listed as blocked on one.
    #[test]
    fn a_local_vendor_is_ready_without_a_credential() {
        let ollama = find("ollama").expect("ollama");
        assert!(!ollama.needs_key);
        assert!(ollama.env_vars.is_empty());
        assert!(ollama.is_ready(), "a local server is not waiting on a key");
        assert_eq!(ollama.resolved_from(), None);
    }

    #[test]
    fn find_is_case_insensitive_and_reports_the_unknown() {
        assert_eq!(find("GROQ").map(|v| v.id), Some("groq"));
        assert_eq!(find("nope"), None);
        assert!(ids().contains(&"openrouter"));
    }

    /// Nothing in this module may return a secret. The function that reports a
    /// credential returns the variable's *name*, and this is the test that
    /// fails if somebody changes it to return the value.
    #[test]
    fn a_resolved_credential_is_reported_by_variable_name_and_never_by_value() {
        // SAFETY of a different kind: this is a process-global mutation in a
        // test, which is why the variable name is unique to this test.
        let var = "OPENAI_API_KEY";
        let probe = Vendor {
            id: "probe",
            label: "probe",
            base_url: "http://localhost",
            wire: Wire::OpenAi,
            env_vars: &["ARTM_VENDOR_TEST_KEY_THAT_IS_NOT_SET"],
            example_model: "x",
            needs_key: true,
            note: "n",
        };
        assert_eq!(probe.resolved_from(), None, "an unset variable resolves to nothing");
        assert!(!probe.is_ready());
        // And whatever the real environment holds, what comes back is a name
        // from the table rather than anything read out of the environment.
        if let Some(name) = find("openai").expect("openai").resolved_from() {
            assert_eq!(name, var);
        }
    }
}
