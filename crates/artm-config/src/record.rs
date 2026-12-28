//! Writing a choice back: the one thing in artm that edits a user's config.
//!
//! Everything else in this crate reads. This module exists because of what
//! `/vendor` and `/key save` are between them: a user who picks a vendor in the
//! interface and writes its key down has done the whole of the configuration,
//! and if the *vendor* half of that does not survive the restart then the key
//! half is a file nothing ever reaches for — `resolve_provider_in` looks for a
//! saved credential under the vendor the configuration names, so a key saved
//! for a vendor nothing names is a secret on disk with no reader. A command
//! that silently produces one is worse than a command that refuses.
//!
//! ## Four rules, each with a failure behind it
//!
//! 1. **`provider.toml`, never `config.toml`.** It is a layer of its own, after
//!    `config.toml` and before a project's overlay (see [`crate::LAYER_FILES`]),
//!    and it is the file this crate's own documentation describes as the one a
//!    user keeps out of what they share. Writing the user's main file would
//!    mean reformatting a document artm did not write.
//! 2. **Only the keys named are touched.** The file is parsed, the keys are
//!    set, and every other key -- in `[provider]` and in every other table --
//!    is written back with its value. An unparseable file is an error and not
//!    an overwrite: somebody's `[provider]` section is not artm's to replace
//!    because artm could not read it.
//!
//!    *Keys*, not the document. This parses to a `toml::Table` and re-renders,
//!    so comments and blank-line structure are lost. The alternative is a
//!    `toml_edit` dependency for one function, and the loss is bounded by whose
//!    file this is: `provider.toml` is the layer artm writes, and the file a
//!    user annotates is `config.toml`, which rule 1 keeps this away from.
//! 3. **Keys the new choice contradicts are removed**, which is the subtle one.
//!    A `base_url` left over from the previous vendor beats the new vendor's own
//!    endpoint — that is [`crate::schema::ProviderConfig`]'s documented
//!    precedence and it is right — so a switch that left it behind would send
//!    the next turn to the old vendor with the new vendor's key. Same for
//!    `credential`.
//! 4. **Nothing here holds a secret.** The key goes to its own 0600 file
//!    through `artm-run`; this writes a vendor id and a model id, both of which
//!    are public facts about a configuration.
//!
//! What this cannot do is see the *other* layers. A `base_url` in
//! `config.toml`, or in a trusted project overlay, still wins after this has
//! run, and the caller is expected to say so by comparing the endpoint it
//! resolved against the one the vendor publishes rather than by assuming this
//! function settled the question.

use std::path::Path;

use artm_core::{Error, Result};

use crate::schema::{ProviderKind, VendorEntry};

/// Record a vendor — and optionally a model — in a `provider.toml`.
///
/// `kind` is written explicitly rather than left to the vendor's wire, because
/// an explicit `kind` beats a vendor in `resolve_provider_in` and a stale one
/// from a previous choice would otherwise decide the wire for a vendor that
/// speaks another.
///
/// Returns the keys it set, in the order it set them, for a caller that wants
/// to tell the user what changed. The file is created, with its directory, if
/// it is not there.
pub fn record_provider(
    path: &Path,
    kind: ProviderKind,
    vendor: &str,
    model: Option<&str>,
) -> Result<Vec<String>> {
    let mut doc = read(path)?;
    let table = provider_table(&mut doc, path)?;

    let mut set = Vec::new();
    // A model id is the vendor's, so the one written for another vendor goes
    // when the vendor changes: kept, it would start the next session on a
    // model the new vendor never published, and call that a choice.
    let other_vendor =
        table.get("vendor").and_then(toml::Value::as_str).is_some_and(|was| was != vendor);
    table.insert("kind".to_owned(), toml::Value::String(kind.name().to_owned()));
    set.push(format!("kind = {:?}", kind.name()));
    table.insert("vendor".to_owned(), toml::Value::String(vendor.to_owned()));
    set.push(format!("vendor = {vendor:?}"));
    if let Some(model) = model {
        table.insert("model".to_owned(), toml::Value::String(model.to_owned()));
        set.push(format!("model = {model:?}"));
    } else if other_vendor && table.remove("model").is_some() {
        set.push("model removed".to_owned());
    }
    // Rule 3: an endpoint or a credential the previous choice left behind beats
    // the vendor just chosen, so choosing a vendor removes them.
    for contradicted in ["base_url", "credential"] {
        if table.remove(contradicted).is_some() {
            set.push(format!("{contradicted} removed"));
        }
    }

    write(path, &doc)?;
    Ok(set)
}

/// Record the model in a `provider.toml`, and nothing else.
///
/// The second half of choosing: `/vendor` writes the vendor, and this writes
/// the model picked from what that vendor serves. Every other key is left as
/// it was, by rule 2.
pub fn record_model(path: &Path, model: &str) -> Result<()> {
    let mut doc = read(path)?;
    provider_table(&mut doc, path)?
        .insert("model".to_owned(), toml::Value::String(model.to_owned()));
    write(path, &doc)
}

/// Write one `[[provider.vendors]]` entry into a `provider.toml`, replacing
/// the entry with the same id if the file already has one.
///
/// The entry is written **whole**: every field it has, and none of the fields
/// a previous entry with that id had and this one does not. An edit made in
/// the interface is a statement of what the entry now is, and merging it over
/// what was there would make a field the user cleared come back.
///
/// Returns whether an entry was replaced, rather than added.
///
/// What this cannot do is the same thing [`record_provider`] cannot: see the
/// other layers. Arrays of tables merge by `id` across layers, so an entry with
/// this id in `config.toml` still contributes every field this one leaves out.
/// A caller that wants to know what the entry *became* reloads and compares.
pub fn record_vendor(path: &Path, entry: &VendorEntry) -> Result<bool> {
    let id = entry.id.trim();
    if id.is_empty() {
        return Err(Error::Config("a vendor with no id cannot be written down".to_owned()));
    }
    let value = toml::Value::try_from(entry)
        .map_err(|e| Error::Config(format!("vendor {id:?} cannot be written: {e}")))?;
    let mut doc = read(path)?;
    let vendors = vendors_array(provider_table(&mut doc, path)?, path)?;
    let replaced = match vendors.iter_mut().find(|v| entry_id(v) == Some(id)) {
        Some(slot) => {
            *slot = value;
            true
        }
        None => {
            vendors.push(value);
            false
        }
    };
    write(path, &doc)?;
    Ok(replaced)
}

/// Remove the `[[provider.vendors]]` entry with this id from a
/// `provider.toml`.
///
/// Returns whether there was one. `false` leaves the file exactly as it was --
/// it is not rewritten -- and is the answer for an entry that lives in another
/// layer, which this module does not edit (rule 1).
pub fn forget_vendor(path: &Path, id: &str) -> Result<bool> {
    let id = id.trim();
    let mut doc = read(path)?;
    let Some(provider) = doc.get_mut("provider").and_then(toml::Value::as_table_mut) else {
        return Ok(false);
    };
    let Some(vendors) = provider.get_mut("vendors").and_then(toml::Value::as_array_mut) else {
        return Ok(false);
    };
    let before = vendors.len();
    vendors.retain(|v| entry_id(v) != Some(id));
    if vendors.len() == before {
        return Ok(false);
    }
    // An empty array is left out rather than written as `vendors = []`, which
    // would read as a statement where there is none.
    if vendors.is_empty() {
        provider.remove("vendors");
    }
    write(path, &doc)?;
    Ok(true)
}

fn entry_id(v: &toml::Value) -> Option<&str> {
    v.as_table()?.get("id")?.as_str().map(str::trim)
}

/// The file as a table, or an empty one if it is not there yet.
fn read(path: &Path) -> Result<toml::Table> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(Error::Io(e)),
    };
    toml::from_str(&text).map_err(|e| {
        Error::Config(format!(
            "{} cannot be parsed, so artm will not rewrite it: {e}",
            path.display()
        ))
    })
}

fn provider_table<'a>(doc: &'a mut toml::Table, path: &Path) -> Result<&'a mut toml::Table> {
    match doc.entry("provider".to_owned()).or_insert_with(|| toml::Value::Table(toml::Table::new()))
    {
        toml::Value::Table(t) => Ok(t),
        other => Err(Error::Config(format!(
            "{} has `provider` as {}, not a table, so artm will not rewrite it",
            path.display(),
            other.type_str()
        ))),
    }
}

fn vendors_array<'a>(
    provider: &'a mut toml::Table,
    path: &Path,
) -> Result<&'a mut Vec<toml::Value>> {
    match provider.entry("vendors".to_owned()).or_insert_with(|| toml::Value::Array(Vec::new())) {
        toml::Value::Array(a) => Ok(a),
        other => Err(Error::Config(format!(
            "{} has `provider.vendors` as {}, not an array of tables, so artm will not \
             rewrite it",
            path.display(),
            other.type_str()
        ))),
    }
}

fn write(path: &Path, doc: &toml::Table) -> Result<()> {
    let rendered = toml::to_string_pretty(doc)
        .map_err(|e| Error::Config(format!("writing {}: {e}", path.display())))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(Error::Io)?;
    }
    // Written beside and renamed, as the trust store is: an interrupted write
    // must not leave half a `[provider]` section, which is a configuration that
    // fails to load rather than one that is merely out of date.
    //
    // **The mode survives the rename.** `rename` replaces the inode, and with
    // it the mode, so a user who `chmod 600`'d this file -- the schema lets
    // `[provider]` carry an inline `credential` (`schema.rs`,
    // `ProviderConfig::credential`) -- would get the umask's 0644 back the
    // first time `/model` ran. So the old mode is copied onto the temp file
    // before the rename, and a file that did not exist is created 0600: it
    // may yet hold a credential somebody adds by hand, and a file of vendor
    // and model ids loses nothing by being private.
    //
    // Not locked: two artm processes writing at once share the temp name and
    // the last rename wins. Rare, and a lockfile is a decision of its own.
    use std::io::Write as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    let tmp = path.with_extension("toml.tmp");
    let existing = match std::fs::metadata(path) {
        Ok(m) => Some(m.permissions()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(Error::Io(e)),
    };
    // A temp file left by an interrupted write would keep *its* mode, because
    // `mode` applies only at creation.
    match std::fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(Error::Io(e)),
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(Error::Io)?;
    file.write_all(rendered.as_bytes()).map_err(Error::Io)?;
    drop(file);
    let mode = existing.unwrap_or_else(|| std::fs::Permissions::from_mode(0o600));
    std::fs::set_permissions(&tmp, mode).map_err(Error::Io)?;
    std::fs::rename(&tmp, path).map_err(Error::Io)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> std::path::PathBuf {
        let base = std::env::temp_dir().join(format!(
            "artm-record-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&base).expect("a scratch directory");
        base
    }

    #[test]
    fn a_vendor_is_written_into_a_file_that_was_not_there() {
        let path = dir().join("provider.toml");
        let _ = std::fs::remove_file(&path);
        let set = record_provider(&path, ProviderKind::OpenAiCompatible, "groq", Some("llama"))
            .expect("written");
        let text = std::fs::read_to_string(&path).expect("the file");
        assert!(text.contains("vendor = \"groq\""), "{text}");
        assert!(text.contains("model = \"llama\""), "{text}");
        assert!(text.contains("kind = \"openai-compatible\""), "{text}");
        assert_eq!(set.len(), 3);
        // And it loads as the section it claims to be.
        let back: toml::Table = toml::from_str(&text).expect("parses");
        assert_eq!(back["provider"]["vendor"].as_str(), Some("groq"));
        let _ = std::fs::remove_file(&path);
    }

    /// A user who made the file private keeps it private: the rename used to
    /// hand back the umask's mode, and the file may hold a credential.
    #[test]
    fn a_rewrite_keeps_the_files_mode_and_a_new_file_is_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |p: &Path| std::fs::metadata(p).expect("the file").permissions().mode() & 0o777;
        let path = dir().join("provider-mode.toml");
        let _ = std::fs::remove_file(&path);

        record_provider(&path, ProviderKind::Anthropic, "anthropic", None).expect("written");
        assert_eq!(mode(&path), 0o600, "a file artm creates is private");

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).expect("chmod");
        record_model(&path, "claude-opus-5-5").expect("rewritten");
        assert_eq!(mode(&path), 0o640, "a rewrite keeps the mode the user chose");
        let _ = std::fs::remove_file(&path);
    }

    /// What artm writes, artm reads back: every kind's spelling in the file
    /// deserializes to that kind. `openai-compatible` did not, so choosing an
    /// OpenAI-shaped vendor left a `provider.toml` artm refused to start on.
    #[test]
    fn every_kind_written_loads_back_as_itself() {
        #[derive(serde::Deserialize)]
        struct Section {
            kind: ProviderKind,
        }
        for kind in [ProviderKind::Anthropic, ProviderKind::OpenAiCompatible, ProviderKind::Mock] {
            let text = format!("kind = {:?}", kind.name());
            let back: Section = toml::from_str(&text).unwrap_or_else(|e| panic!("{text}: {e}"));
            assert_eq!(back.kind, kind, "{text}");
        }
        // The spelling the schema used to demand still loads.
        let old: Section = toml::from_str("kind = \"open-ai-compatible\"").expect("the old one");
        assert_eq!(old.kind, ProviderKind::OpenAiCompatible);
    }

    /// Rule 2. A user's other keys are theirs.
    #[test]
    fn every_other_key_in_the_file_survives() {
        let path = dir().join("keeps.toml");
        std::fs::write(
            &path,
            "[provider]\nmax_tokens = 4096\neffort = \"high\"\n\n[sandbox]\nprofile = \"strict\"\n",
        )
        .expect("a file");
        record_provider(&path, ProviderKind::Anthropic, "anthropic", None).expect("written");
        let back: toml::Table =
            toml::from_str(&std::fs::read_to_string(&path).expect("the file")).expect("parses");
        assert_eq!(back["provider"]["max_tokens"].as_integer(), Some(4096));
        assert_eq!(back["provider"]["effort"].as_str(), Some("high"));
        assert_eq!(back["sandbox"]["profile"].as_str(), Some("strict"));
        assert_eq!(back["provider"]["vendor"].as_str(), Some("anthropic"));
        assert!(back["provider"].get("model").is_none(), "no model was given, none was invented");
        let _ = std::fs::remove_file(&path);
    }

    /// Rule 3, and the reason this module has a third rule at all: the leftover
    /// endpoint would have sent the next turn to the previous vendor.
    #[test]
    fn a_base_url_and_a_credential_the_new_vendor_contradicts_are_removed() {
        let path = dir().join("contradicted.toml");
        std::fs::write(
            &path,
            "[provider]\nbase_url = \"http://localhost:11434/v1\"\n\
             credential = { env = { var = \"OLD_KEY\" } }\n",
        )
        .expect("a file");
        let set =
            record_provider(&path, ProviderKind::OpenAiCompatible, "groq", None).expect("written");
        let text = std::fs::read_to_string(&path).expect("the file");
        assert!(!text.contains("base_url"), "{text}");
        assert!(!text.contains("OLD_KEY"), "{text}");
        assert!(set.iter().any(|s| s == "base_url removed"), "{set:?}");
        assert!(set.iter().any(|s| s == "credential removed"), "{set:?}");
        let _ = std::fs::remove_file(&path);
    }

    /// A model belongs to its vendor: switching vendor drops it, and naming
    /// the same vendor again keeps it.
    #[test]
    fn a_model_goes_with_the_vendor_it_was_chosen_for() {
        let path = dir().join("model-goes.toml");
        std::fs::write(&path, "[provider]\nvendor = \"groq\"\nmodel = \"llama\"\n")
            .expect("a file");
        record_provider(&path, ProviderKind::OpenAiCompatible, "groq", None).expect("written");
        assert!(std::fs::read_to_string(&path).expect("the file").contains("llama"));
        let set = record_provider(&path, ProviderKind::OpenAiCompatible, "kimi-coding", None)
            .expect("written");
        assert!(!std::fs::read_to_string(&path).expect("the file").contains("llama"));
        assert!(set.iter().any(|s| s == "model removed"), "{set:?}");
        let _ = std::fs::remove_file(&path);
    }

    /// The model is written beside the vendor, and the vendor is left alone.
    #[test]
    fn a_model_is_written_without_touching_the_rest() {
        let path = dir().join("model-only.toml");
        std::fs::write(&path, "[provider]\nvendor = \"groq\"\n").expect("a file");
        record_model(&path, "kimi-for-coding").expect("written");
        let back: toml::Table =
            toml::from_str(&std::fs::read_to_string(&path).expect("the file")).expect("parses");
        assert_eq!(back["provider"]["vendor"].as_str(), Some("groq"));
        assert_eq!(back["provider"]["model"].as_str(), Some("kimi-for-coding"));
        let _ = std::fs::remove_file(&path);
    }

    /// Rule 2's other half: a file artm cannot read is a file artm does not
    /// replace.
    #[test]
    fn an_unparseable_file_is_an_error_and_is_left_exactly_as_it_was() {
        let path = dir().join("broken.toml");
        let original = "[provider\nvendor = ";
        std::fs::write(&path, original).expect("a file");
        let e = record_provider(&path, ProviderKind::Anthropic, "anthropic", None)
            .expect_err("refused");
        assert!(format!("{e}").contains("will not rewrite"), "{e}");
        assert_eq!(std::fs::read_to_string(&path).expect("the file"), original);
        let _ = std::fs::remove_file(&path);
    }

    fn lumo() -> VendorEntry {
        VendorEntry {
            id: "lumo".to_owned(),
            base_url: "https://api.lumo.example/v1".to_owned(),
            api_key_env: Some("LUMO_API_KEY".to_owned()),
            ..VendorEntry::default()
        }
    }

    /// An entry added in the interface loads back as the entry it was, and
    /// the rest of the file is left alone.
    #[test]
    fn a_vendor_is_added_beside_whatever_the_file_already_said() {
        let path = dir().join("vendors-add.toml");
        std::fs::write(&path, "[provider]\nvendor = \"groq\"\n").expect("a file");
        assert!(!record_vendor(&path, &lumo()).expect("written"), "it was not there before");
        let back: crate::Config = {
            let text = std::fs::read_to_string(&path).expect("the file");
            toml::from_str(&text).expect("parses as a configuration")
        };
        assert_eq!(back.provider.vendor.as_deref(), Some("groq"));
        assert_eq!(back.provider.vendors, vec![lumo()]);
        let _ = std::fs::remove_file(&path);
    }

    /// Written whole: a field the new entry leaves out is gone, not kept from
    /// the entry it replaced.
    #[test]
    fn an_entry_with_the_same_id_is_replaced_whole() {
        let path = dir().join("vendors-replace.toml");
        let _ = std::fs::remove_file(&path);
        let mut first = lumo();
        first.note = Some("the old note".to_owned());
        record_vendor(&path, &first).expect("written");
        record_vendor(&path, &VendorEntry { id: "other".into(), ..lumo() }).expect("written");
        let mut second = lumo();
        second.base_url = "https://gw.lumo.example/v1".to_owned();
        assert!(record_vendor(&path, &second).expect("written"), "it replaced one");
        let text = std::fs::read_to_string(&path).expect("the file");
        assert!(!text.contains("the old note"), "{text}");
        let back: crate::Config = toml::from_str(&text).expect("parses");
        assert_eq!(back.provider.vendors.len(), 2, "one replaced, one kept: {text}");
        assert_eq!(back.provider.vendors[0], second, "and in the place it was");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn forgetting_a_vendor_removes_only_that_one_and_says_whether_it_was_there() {
        let path = dir().join("vendors-forget.toml");
        let _ = std::fs::remove_file(&path);
        assert!(!forget_vendor(&path, "lumo").expect("no file is no entry"));
        assert!(!path.exists(), "nothing to forget writes nothing");
        record_vendor(&path, &lumo()).expect("written");
        record_vendor(&path, &VendorEntry { id: "other".into(), ..lumo() }).expect("written");
        assert!(forget_vendor(&path, "lumo").expect("forgotten"));
        assert!(!forget_vendor(&path, "lumo").expect("and only once"));
        let back: crate::Config =
            toml::from_str(&std::fs::read_to_string(&path).expect("the file")).expect("parses");
        assert_eq!(back.provider.vendors.len(), 1);
        assert_eq!(back.provider.vendors[0].id, "other");
        assert!(forget_vendor(&path, "other").expect("forgotten"));
        let text = std::fs::read_to_string(&path).expect("the file");
        assert!(!text.contains("vendors"), "an empty list is left out: {text}");
        let _ = std::fs::remove_file(&path);
    }
}
