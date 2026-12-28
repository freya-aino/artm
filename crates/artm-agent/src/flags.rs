//! `--vendor`, `--model` and `--effort`: the run's provider, chosen on the
//! command line.
//!
//! The multiplexer hands each harness its per-run options as flags — `claude
//! --model`, `codex -m` — and these are artm-agent's. Each one names a key of
//! `provider.toml`'s `[provider]` table and beats it for this run only; nothing
//! here is written down. The precedence is **flag > configuration > built-in
//! default**, applied per key, before anything else reads the configuration.
//!
//! What a flag settles also counts as *chosen* (see
//! [`crate::facts::Chosen`]): a `--vendor` is a vendor somebody picked, so the
//! vendor list does not open over it, and a `--model` is a model somebody
//! picked. Both together, with a credential on the machine, mean a `--task`
//! starts at once.
//!
//! Pure: the catalogue is passed in, so a test can name exactly the vendors it
//! means.

use artm_config::{EffortLevel, ProviderConfig, schema::ProviderKind};
use artm_provider::Catalogue;

/// What the command line said about the provider.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Overrides {
    /// A vendor id, as `provider.vendor` takes it.
    pub vendor: Option<String>,
    /// A model id. Open: see ADR-0048.
    pub model: Option<String>,
    /// How hard the model is told to think.
    pub effort: Option<EffortLevel>,
}

/// What [`apply`] changed, for the caller deciding what counts as chosen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Applied {
    /// A `--vendor` was given and is now the vendor.
    pub vendor: bool,
    /// A `--model` was given and is now the model.
    pub model: bool,
    /// The `--vendor` is not the one the configuration named. A model the
    /// configuration wrote belongs to that other vendor, so it is no longer a
    /// choice — the same rule a `/vendor` switch follows.
    pub vendor_changed: bool,
}

/// Lay the command line's provider choices over the configuration.
///
/// A `--vendor` that names a different vendor than the configuration does is
/// applied the way `/vendor` applies one: the wire follows the vendor, and the
/// configuration's `base_url` and `credential` are cleared, because each of
/// them beats a vendor and was written for the other one — kept, they would
/// send this vendor's turns, or another vendor's key, somewhere nobody chose.
/// The same vendor the configuration names changes nothing, so a gateway
/// written against it survives.
///
/// # Errors
///
/// A `--vendor` the catalogue does not list, naming the ones it does, or an
/// empty `--model`.
pub fn apply(
    cfg: &mut ProviderConfig,
    flags: &Overrides,
    catalogue: &Catalogue,
) -> Result<Applied, String> {
    let mut applied = Applied::default();
    if let Some(name) = &flags.vendor {
        let vendor = catalogue.find(name.trim()).ok_or_else(|| {
            format!(
                "--vendor {name:?} is not a vendor artm knows: expected one of {}. Another \
                 endpoint is one [[provider.vendors]] entry in provider.toml away.",
                catalogue.ids().join(", ")
            )
        })?;
        let configured = cfg.vendor.as_deref().or(match (cfg.kind, &cfg.base_url) {
            // No vendor written, the default wire, no endpoint of its own:
            // that configuration *is* Anthropic, and `--vendor anthropic`
            // repeats it rather than changing it.
            (ProviderKind::Anthropic, None) => Some("anthropic"),
            _ => None,
        });
        applied.vendor = true;
        applied.vendor_changed = configured != Some(vendor.id.as_str());
        if applied.vendor_changed {
            cfg.kind = match vendor.wire {
                artm_provider::Wire::Anthropic => ProviderKind::Anthropic,
                artm_provider::Wire::OpenAi => ProviderKind::OpenAiCompatible,
            };
            cfg.base_url = None;
            cfg.credential = artm_config::CredentialSource::default();
        }
        cfg.vendor = Some(vendor.id.clone());
    }
    if let Some(model) = &flags.model {
        let model = model.trim();
        if model.is_empty() {
            return Err("--model is empty: give a model id, or leave the flag out".to_owned());
        }
        model.clone_into(&mut cfg.model);
        applied.model = true;
    }
    if let Some(effort) = flags.effort {
        cfg.effort = effort;
    }
    Ok(applied)
}

/// What the user chose, as opposed to what the built-in defaults filled in.
///
/// `written` says whether a configuration layer other than the defaults set a
/// key. A flag is a choice; a key written in a file is one too, except a model
/// written for another vendor than `--vendor` named; and a resumed
/// conversation has a model, because its turns were asked of one. The vendor
/// counts as chosen when anything that picks an endpoint was written —
/// `vendor`, `kind` or `base_url` — and it is the vendor being chosen that
/// keeps the vendor list from opening.
pub fn chosen(
    applied: Applied,
    written: impl Fn(&str) -> bool,
    resumed: bool,
) -> crate::facts::Chosen {
    crate::facts::Chosen {
        vendor: applied.vendor
            || ["provider.vendor", "provider.kind", "provider.base_url"].iter().any(|k| written(k)),
        model: applied.model || (written("provider.model") && !applied.vendor_changed) || resumed,
    }
}

/// `--effort`'s value, spelled as `provider.effort` is.
///
/// # Errors
///
/// Anything but the five levels, naming them.
pub fn parse_effort(s: &str) -> Result<EffortLevel, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "low" => Ok(EffortLevel::Low),
        "medium" => Ok(EffortLevel::Medium),
        "high" => Ok(EffortLevel::High),
        "xhigh" => Ok(EffortLevel::XHigh),
        "max" => Ok(EffortLevel::Max),
        _ => Err(format!("{s:?} is not an effort level: low, medium, high, xhigh or max")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(vendor: Option<&str>, model: Option<&str>) -> Overrides {
        Overrides {
            vendor: vendor.map(ToOwned::to_owned),
            model: model.map(ToOwned::to_owned),
            effort: None,
        }
    }

    fn other_vendor(catalogue: &Catalogue) -> artm_provider::Vendor {
        catalogue
            .iter()
            .find(|v| v.id != "anthropic" && v.wire == artm_provider::Wire::OpenAi)
            .expect("an OpenAI-wire built-in")
            .clone()
    }

    /// No flags is the configuration exactly as it was.
    #[test]
    fn no_flags_change_nothing() {
        let catalogue = Catalogue::builtin();
        let before = ProviderConfig::default();
        let mut cfg = before.clone();
        assert_eq!(apply(&mut cfg, &Overrides::default(), &catalogue), Ok(Applied::default()));
        assert_eq!(cfg, before);
    }

    /// A flag beats what the configuration wrote, key by key.
    #[test]
    fn a_flag_beats_the_configuration() {
        let catalogue = Catalogue::builtin();
        let mut cfg = ProviderConfig { model: "written-model".to_owned(), ..Default::default() };
        let applied = apply(
            &mut cfg,
            &Overrides { effort: Some(EffortLevel::Low), ..flags(None, Some("flag-model")) },
            &catalogue,
        )
        .expect("applies");
        assert_eq!(cfg.model, "flag-model");
        assert_eq!(cfg.effort, EffortLevel::Low);
        assert!(applied.model && !applied.vendor);
    }

    /// Another vendor clears what was written for the old one, and its wire
    /// follows it; the model the file wrote stays but is no longer chosen.
    #[test]
    fn another_vendor_clears_the_old_endpoint_and_key() {
        let catalogue = Catalogue::builtin();
        let other = other_vendor(&catalogue);
        let mut cfg = ProviderConfig {
            base_url: Some("https://gateway.example".to_owned()),
            credential: artm_config::CredentialSource::Env { var: "MINE".to_owned() },
            ..Default::default()
        };
        let applied = apply(&mut cfg, &flags(Some(&other.id), None), &catalogue).expect("applies");
        assert_eq!(cfg.vendor.as_deref(), Some(other.id.as_str()));
        assert_eq!(cfg.kind, ProviderKind::OpenAiCompatible);
        assert_eq!(cfg.base_url, None);
        assert_eq!(cfg.credential, artm_config::CredentialSource::default());
        assert!(applied.vendor && applied.vendor_changed && !applied.model);
        let resolved = artm_run::settings::resolve_provider_in(&cfg, None).expect("resolves");
        assert_eq!(resolved.base_url, other.base_url);
    }

    /// The vendor the configuration already names is a repeat, and keeps the
    /// gateway written against it.
    #[test]
    fn the_configured_vendor_again_changes_nothing() {
        let catalogue = Catalogue::builtin();
        let other = other_vendor(&catalogue);
        let mut cfg = ProviderConfig {
            kind: ProviderKind::OpenAiCompatible,
            vendor: Some(other.id.clone()),
            base_url: Some("https://gateway.example".to_owned()),
            ..Default::default()
        };
        let before = cfg.clone();
        let applied = apply(&mut cfg, &flags(Some(&other.id), None), &catalogue).expect("applies");
        assert!(applied.vendor && !applied.vendor_changed);
        assert_eq!(cfg, before);

        let mut bare = ProviderConfig::default();
        let applied = apply(&mut bare, &flags(Some("anthropic"), None), &catalogue).expect("ok");
        assert!(!applied.vendor_changed, "an unnamed default configuration is Anthropic");
    }

    /// An unknown vendor is refused, naming every vendor the catalogue has.
    #[test]
    fn an_unknown_vendor_is_refused_with_the_known_ones() {
        let catalogue = Catalogue::builtin();
        let mut cfg = ProviderConfig::default();
        let err =
            apply(&mut cfg, &flags(Some("nope"), Some("m")), &catalogue).expect_err("refused");
        assert!(err.contains("\"nope\""), "{err}");
        for id in catalogue.ids() {
            assert!(err.contains(id), "{id} missing from {err}");
        }
        assert_eq!(cfg, ProviderConfig::default(), "nothing applied");
    }

    /// The user's own `[[provider.vendors]]` entries are vendors too.
    #[test]
    fn a_vendor_of_the_users_own_is_known() {
        let mine = artm_provider::Vendor::config(
            "mine",
            "http://127.0.0.1:9/v1",
            artm_provider::Wire::OpenAi,
        );
        let catalogue = Catalogue::with_config([mine]).expect("valid");
        let mut cfg = ProviderConfig::default();
        apply(&mut cfg, &flags(Some("mine"), None), &catalogue).expect("known");
        assert_eq!(cfg.vendor.as_deref(), Some("mine"));
    }

    /// Flags that settle the vendor keep the vendor list shut, and with a
    /// model and a key a turn can be taken at once -- which is what starts a
    /// held `--task`. A vendor with no key goes to the key, not the list.
    #[test]
    fn flags_that_settle_the_vendor_skip_the_picker() {
        use crate::facts::{Credential, Facts};
        let nothing_written = |_: &str| false;
        let both = Applied { vendor: true, model: true, vendor_changed: true };
        let facts = Facts {
            chosen: chosen(both, nothing_written, false),
            credential: Credential::Ready { source: "env".to_owned() },
            ..Facts::default()
        };
        assert!(facts.can_take_a_turn(), "a --task starts at once");

        let vendor_only = Applied { vendor: true, model: false, vendor_changed: true };
        let facts =
            Facts { chosen: chosen(vendor_only, nothing_written, false), ..Facts::default() };
        assert!(facts.chosen.vendor, "no vendor list");
        assert_eq!(facts.missing(), Some("needs a model"));

        let keyless = Facts { chosen: chosen(both, nothing_written, false), ..Facts::default() };
        assert_eq!(keyless.missing(), Some("needs a key"), "the missing-credential path");
    }

    /// A model the file wrote is a choice for the vendor it was written for,
    /// and not for another one `--vendor` named.
    #[test]
    fn a_written_model_counts_only_for_its_own_vendor() {
        let model_written = |k: &str| k == "provider.model";
        let same = Applied { vendor: true, model: false, vendor_changed: false };
        assert!(chosen(same, model_written, false).model);
        let moved = Applied { vendor: true, model: false, vendor_changed: true };
        assert!(!chosen(moved, model_written, false).model);
        assert!(chosen(moved, model_written, true).model, "a resumed run has one");
        let none = chosen(Applied::default(), |_| false, false);
        assert!(!none.vendor && !none.model, "nothing written, no flags: the vendor list");
    }

    #[test]
    fn an_empty_model_is_refused() {
        let mut cfg = ProviderConfig::default();
        assert!(apply(&mut cfg, &flags(None, Some("  ")), &Catalogue::builtin()).is_err());
    }

    #[test]
    fn effort_is_spelled_as_the_configuration_spells_it() {
        assert_eq!(parse_effort("xhigh"), Ok(EffortLevel::XHigh));
        assert_eq!(parse_effort("Max"), Ok(EffortLevel::Max));
        assert!(parse_effort("extreme").unwrap_err().contains("low, medium, high, xhigh or max"));
    }
}
