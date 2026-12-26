//! `/vendor add`, `/vendor set` and `/vendor remove`: the catalogue, edited
//! from the interface.
//!
//! `[[provider.vendors]]` made the catalogue the user's, but only for a user
//! who knew the key existed and was prepared to leave the chat to write it.
//! These three verbs are the same entries written from the line the user is
//! already typing at, and they are **the same entries**: what `/vendor add`
//! produces is a `VendorEntry`, written to `provider.toml` by
//! `artm_config::record_vendor`, read back by the loader and listed by the code
//! that lists every other one. There is no second kind of vendor that exists
//! only because the interface made it.
//!
//! The vocabulary is the configuration's, shortened where the long form is
//! a mouthful to type: `url` is `base_url`, `key` is `api_key_env`, `model` is
//! `example_model`. Both spellings are accepted, because a user who has read
//! the config documentation should not have to learn a second set of names.
//!
//! What lives here is what can be decided without the disk: reading an edit,
//! turning a listed vendor back into the entry that would produce it, and
//! checking that a changed configuration still builds. Writing it down and
//! reading it back is the binary's, because that is where the paths are.

use artm_config::{ProviderConfig, VendorEntry};
use artm_provider::{Catalogue, Vendor};

/// One field of an entry, as `/vendor add` and `/vendor set` spell it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    BaseUrl,
    Wire,
    End,
    Key,
    KeyFallback,
    NeedsKey,
    Label,
    Model,
    Note,
}

impl Field {
    pub const ALL: [Self; 9] = [
        Self::BaseUrl,
        Self::Wire,
        Self::Key,
        Self::KeyFallback,
        Self::NeedsKey,
        Self::Label,
        Self::Model,
        Self::Note,
        Self::End,
    ];

    /// Every spelling this field answers to, the short one first.
    #[must_use]
    pub const fn names(self) -> &'static [&'static str] {
        match self {
            Self::BaseUrl => &["url", "base_url"],
            Self::Wire => &["wire"],
            Self::End => &["end", "stream_end"],
            Self::Key => &["key", "api_key_env"],
            Self::KeyFallback => &["key2", "api_key_env_fallback"],
            Self::NeedsKey => &["needs_key"],
            Self::Label => &["label"],
            Self::Model => &["model", "example_model"],
            Self::Note => &["note"],
        }
    }

    fn parse(name: &str) -> Option<Self> {
        let name = name.trim().to_ascii_lowercase();
        Self::ALL.into_iter().find(|f| f.names().contains(&name.as_str()))
    }

    /// The short spellings, for an error that names them.
    #[must_use]
    pub fn spellings() -> String {
        Self::ALL.into_iter().map(|f| f.names()[0]).collect::<Vec<_>>().join(", ")
    }
}

/// Split an argument into words, honouring double quotes.
///
/// A label or a note is a sentence, and `label="My gateway"` has to arrive as
/// one word. Nothing else is special: no escapes, no single quotes, because a
/// line typed at a prompt is not a shell script and pretending it is would
/// invite somebody to find out which parts of a shell were left out.
pub fn words(argument: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quoted = false;
    for c in argument.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                in_word = true;
            }
            c if c.is_whitespace() && !quoted => {
                if in_word {
                    out.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            c => {
                word.push(c);
                in_word = true;
            }
        }
    }
    if quoted {
        return Err(format!("a quote was opened and not closed: {argument}"));
    }
    if in_word {
        out.push(word);
    }
    Ok(out)
}

/// Apply `field=value` assignments to an entry.
///
/// An empty value clears a field that may be absent, which is how a key
/// variable or a note is taken away. `url` and `wire` cannot be cleared: an
/// entry with no endpoint is not an entry, and the wire has a default that
/// `wire=openai` says out loud.
pub fn apply(entry: &mut VendorEntry, assignments: &[String]) -> Result<(), String> {
    for assignment in assignments {
        let Some((name, value)) = assignment.split_once('=') else {
            return Err(format!(
                "{assignment:?} is not a field=value pair. The fields are {}.",
                Field::spellings()
            ));
        };
        let Some(field) = Field::parse(name) else {
            return Err(format!(
                "there is no field {name:?}. The fields are {}.",
                Field::spellings()
            ));
        };
        let value = value.trim();
        let optional = (!value.is_empty()).then(|| value.to_owned());
        match field {
            Field::BaseUrl => {
                if value.is_empty() {
                    return Err("url cannot be cleared: it is where turns are sent".to_owned());
                }
                value.clone_into(&mut entry.base_url);
            }
            Field::Wire => {
                let Some(wire) = artm_provider::Wire::parse(value) else {
                    return Err(format!(
                        "wire={value:?} is not a shape artm speaks. It speaks {}.",
                        artm_provider::Wire::spellings()
                    ));
                };
                entry.wire = wire_name(wire).to_owned();
            }
            Field::End => {
                entry.stream_end = match value {
                    "" => None,
                    v => match artm_provider::StreamEnd::parse(v) {
                        Some(artm_provider::StreamEnd::Done) => None,
                        Some(end) => Some(end.as_str().to_owned()),
                        None => {
                            return Err(format!(
                                "end={v:?} is not one artm knows. It takes {}.",
                                artm_provider::StreamEnd::spellings()
                            ));
                        }
                    },
                };
            }
            Field::Key => entry.api_key_env = optional,
            Field::KeyFallback => entry.api_key_env_fallback = optional,
            Field::NeedsKey => {
                entry.needs_key = match value.to_ascii_lowercase().as_str() {
                    "" => None,
                    "yes" | "true" | "on" => Some(true),
                    "no" | "false" | "off" => Some(false),
                    other => {
                        return Err(format!(
                            "needs_key={other:?} is not yes or no. Leave it empty to follow \
                             whether a key variable is named."
                        ));
                    }
                };
            }
            Field::Label => entry.label = optional,
            Field::Model => entry.example_model = optional,
            Field::Note => entry.note = optional,
        }
    }
    Ok(())
}

/// How a wire is written in a configuration file.
const fn wire_name(wire: artm_provider::Wire) -> &'static str {
    match wire {
        artm_provider::Wire::Anthropic => "anthropic",
        artm_provider::Wire::OpenAi => "openai",
    }
}

/// The entry that would put this vendor in the catalogue as it is listed.
///
/// What `/vendor set` starts from, so an edit changes the fields it names and
/// keeps the rest -- including for a built-in, where the result is the whole
/// of artm's entry written down as the user's, which is what replacing a
/// built-in means (`Catalogue::with_config`). Nothing is written that
/// the catalogue invented rather than was told: a label equal to the id, the
/// placeholder note, and a `needs_key` that says what naming a variable already
/// says are each left out.
#[must_use]
pub fn entry_of(vendor: &Vendor) -> VendorEntry {
    let mut env = vendor.env_vars.iter().cloned();
    let api_key_env = env.next();
    let api_key_env_fallback = env.next();
    let keyed = api_key_env.is_some();
    VendorEntry {
        id: vendor.id.clone(),
        label: (vendor.label != vendor.id).then(|| vendor.label.clone()),
        base_url: vendor.base_url.clone(),
        wire: wire_name(vendor.wire).to_owned(),
        stream_end: (vendor.stream_end != artm_provider::StreamEnd::Done)
            .then(|| vendor.stream_end.as_str().to_owned()),
        api_key_env,
        api_key_env_fallback,
        needs_key: (vendor.needs_key != keyed).then_some(vendor.needs_key),
        example_model: (!vendor.example_model.is_empty()).then(|| vendor.example_model.clone()),
        note: (!vendor.note.is_empty() && vendor.note != artm_run::settings::OWN_ENDPOINT_NOTE)
            .then(|| vendor.note.clone()),
    }
}

/// A change to the catalogue, as the interface asked for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// Add this entry, or replace the one with its id.
    Define(VendorEntry),
    /// Remove the user's entry with this id.
    Forget(String),
}

impl Change {
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::Define(entry) => entry.id.trim(),
            Self::Forget(id) => id.trim(),
        }
    }
}

/// The provider configuration with `change` applied, and the catalogue it
/// builds -- or why it would not build.
///
/// Asked **before** anything is written, so a change that would make the
/// configuration fail to load is refused rather than written and then
/// discovered at the next start, when it is a program that will not open
/// rather than a command that said no. Every rule the loader and the
/// catalogue apply is applied here, by calling them: this function adds only
/// the one rule neither of them can know, which is that the vendor this agent
/// is using cannot be taken away from under it.
pub fn candidate(
    provider: &ProviderConfig,
    change: &Change,
) -> Result<(ProviderConfig, Catalogue), String> {
    let mut next = provider.clone();
    let id = change.id();
    match change {
        Change::Define(entry) => {
            match next.vendors.iter_mut().find(|v| v.id.trim().eq_ignore_ascii_case(id)) {
                Some(slot) => *slot = entry.clone(),
                None => next.vendors.push(entry.clone()),
            }
        }
        Change::Forget(_) => {
            let before = next.vendors.len();
            next.vendors.retain(|v| !v.id.trim().eq_ignore_ascii_case(id));
            if next.vendors.len() == before {
                return Err(format!(
                    "{id:?} is not one of your own vendors, so there is nothing to remove. \
                     artm's built-in vendors can be replaced with `/vendor set` but not removed."
                ));
            }
        }
    }
    next.validate()?;
    let catalogue = artm_run::settings::catalogue(&next).map_err(|e| e.to_string())?;
    if let Some(in_force) = next.vendor.as_deref()
        && catalogue.find(in_force).is_none()
    {
        return Err(format!(
            "this agent is using {in_force}, and removing it would leave the configuration \
             naming a vendor that does not exist. `/vendor <other>` first."
        ));
    }
    Ok((next, catalogue))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    fn lumo() -> VendorEntry {
        VendorEntry {
            id: "lumo".to_owned(),
            base_url: "https://api.lumo.example/v1".to_owned(),
            ..VendorEntry::default()
        }
    }

    #[test]
    fn a_quoted_value_is_one_word_and_an_open_quote_is_refused() {
        assert_eq!(
            words(r#"lumo url=https://x label="My gateway"  note="""#).expect("words"),
            s(&["lumo", "url=https://x", "label=My gateway", "note="])
        );
        assert!(words(r#"label="open"#).is_err());
    }

    #[test]
    fn fields_take_either_spelling_and_an_empty_value_clears() {
        let mut e = lumo();
        apply(&mut e, &s(&["key=LUMO_KEY", "example_model=m-1", "wire=Anthropic", "label=Lumo"]))
            .expect("applied");
        assert_eq!(e.api_key_env.as_deref(), Some("LUMO_KEY"));
        assert_eq!(e.example_model.as_deref(), Some("m-1"));
        assert_eq!(e.wire, "anthropic");
        assert_eq!(e.label.as_deref(), Some("Lumo"));
        apply(&mut e, &s(&["key=", "label="])).expect("cleared");
        assert_eq!(e.api_key_env, None);
        assert_eq!(e.label, None);
    }

    /// `end=finish` is written down; `end=done` is the default and is not.
    #[test]
    fn the_stream_end_is_set_and_cleared_like_any_other_field() {
        let mut e = lumo();
        apply(&mut e, &s(&["end=finish_reason"])).expect("applied");
        assert_eq!(e.stream_end.as_deref(), Some("finish"));
        apply(&mut e, &s(&["stream_end=done"])).expect("applied");
        assert_eq!(e.stream_end, None, "the default is not written down");
        assert!(apply(&mut e, &s(&["end=eventually"])).expect_err("unknown").contains("finish"));
    }

    #[test]
    fn a_bad_assignment_names_what_would_have_been_right() {
        let mut e = lumo();
        let unknown = apply(&mut e, &s(&["colour=red"])).expect_err("no such field");
        assert!(unknown.contains("url, wire, key"), "{unknown}");
        let wire = apply(&mut e, &s(&["wire=ollama"])).expect_err("no such wire");
        assert!(wire.contains("anthropic"), "{wire}");
        assert!(apply(&mut e, &s(&["url="])).is_err(), "an endpoint cannot be cleared");
        assert!(apply(&mut e, &s(&["needs_key=maybe"])).is_err());
        assert!(apply(&mut e, &s(&["justaword"])).expect_err("no =").contains("field=value"));
        assert_eq!(e, lumo(), "a refused assignment changes nothing");
    }

    /// `/vendor set` on an entry with nothing to change must write back the
    /// entry it read, or an edit to one field quietly changes the others.
    #[test]
    fn a_listed_vendor_turns_back_into_the_entry_that_made_it() {
        let mut provider = ProviderConfig::default();
        let mut own = lumo();
        own.api_key_env = Some("LUMO_KEY".to_owned());
        own.label = Some("Lumo".to_owned());
        provider.vendors.push(own.clone());
        let bare = VendorEntry { id: "bare".into(), ..lumo() };
        provider.vendors.push(bare.clone());
        let catalogue = artm_run::settings::catalogue(&provider).expect("builds");
        assert_eq!(entry_of(catalogue.find("lumo").expect("listed")), own);
        assert_eq!(entry_of(catalogue.find("bare").expect("listed")), bare, "no placeholder note");

        // And a built-in becomes an entry that replaces it with itself.
        let groq = Catalogue::builtin().find("groq").expect("built in").clone();
        let entry = entry_of(&groq);
        let replaced = artm_run::settings::catalogue(&ProviderConfig {
            vendors: vec![entry],
            ..ProviderConfig::default()
        })
        .expect("builds");
        let again = replaced.find("groq").expect("listed");
        assert_eq!(again.base_url, groq.base_url);
        assert_eq!(again.wire, groq.wire);
        assert_eq!(again.env_vars, groq.env_vars);
        assert_eq!(again.needs_key, groq.needs_key);
    }

    #[test]
    fn a_change_that_would_not_load_is_refused_before_anything_is_written() {
        let provider = ProviderConfig::default();
        let bad = VendorEntry { base_url: "https://x.example/v1/".into(), ..lumo() };
        let e = candidate(&provider, &Change::Define(bad)).expect_err("trailing slash");
        assert!(e.contains("slash"), "{e}");
        let reserved = VendorEntry { id: "set".into(), ..lumo() };
        assert!(candidate(&provider, &Change::Define(reserved)).is_err());

        let (next, catalogue) = candidate(&provider, &Change::Define(lumo())).expect("fine");
        assert_eq!(next.vendors, vec![lumo()]);
        assert!(catalogue.find("lumo").is_some());
    }

    #[test]
    fn only_your_own_vendors_can_be_removed_and_never_the_one_in_use() {
        let mut provider = ProviderConfig::default();
        assert!(
            candidate(&provider, &Change::Forget("groq".into()))
                .expect_err("built in")
                .contains("not one of your own")
        );

        provider.vendors.push(lumo());
        provider.vendor = Some("lumo".into());
        provider.kind = artm_config::ProviderKind::OpenAiCompatible;
        let e = candidate(&provider, &Change::Forget("lumo".into())).expect_err("in use");
        assert!(e.contains("using lumo"), "{e}");

        // A replaced built-in can be removed while in use: the built-in is
        // what is left, and it is still there to use.
        let mut over = provider.clone();
        over.vendors = vec![VendorEntry { id: "groq".into(), ..lumo() }];
        over.vendor = Some("groq".into());
        let (_, catalogue) = candidate(&over, &Change::Forget("groq".into())).expect("allowed");
        assert_eq!(catalogue.find("groq"), Catalogue::builtin().find("groq"));
    }
}
