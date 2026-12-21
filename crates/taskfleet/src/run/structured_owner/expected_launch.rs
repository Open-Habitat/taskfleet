//! Owner-reviewed launch identity for manual Pi. A marked Prepared candidate
//! plus the recorded profile encodes the accepted tuple without duplicating
//! pin state. Pre-tuple writers do not qualify that trust policy.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::json;
use taskfleet_core::structured::AttemptCandidate;

use super::pi;
use crate::error::CliError;

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ExpectedLaunch {
    harness: String,
    profile: String,
    executable_path: String,
    executable_sha256: String,
    provider: String,
    model: String,
    extensions: Vec<Extension>,
    #[serde(deserialize_with = "nullable_identity")]
    extension_launch_identity: Option<String>,
    native_store_path: String,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Extension {
    path: String,
    sha256: String,
}

// Require the key even when its value is null: omission must not unbind a
// launch setting. serde otherwise supplies None for an absent Option field.
fn nullable_identity<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Option::deserialize(d)
}

impl ExpectedLaunch {
    pub(super) fn parse(raw: &str) -> Result<Self, CliError> {
        let invalid = || {
            CliError::user(
            "invalid_expected_launch",
            "--expected-launch requires the complete expected_launch object from run capabilities",
        )
        };
        if raw.len() > 64 * 1024 {
            return Err(invalid());
        }
        let value: Self = serde_json::from_str(raw).map_err(|_| invalid())?;
        let label = |s: &str| !s.trim().is_empty() && !s.chars().any(char::is_control);
        let path = |s: &str| label(s) && std::path::Path::new(s).is_absolute();
        if !label(&value.harness)
            || !label(&value.profile)
            || !pi::parse_model(&format!("{}/{}", value.provider, value.model))
                .is_some_and(|(provider, model)| provider == value.provider && model == value.model)
            || !path(&value.executable_path)
            || !pi::valid_digest(&value.executable_sha256)
            || !path(&value.native_store_path)
            || value.extensions.len() > pi::MAX_EXTENSIONS
            || !value
                .extensions
                .iter()
                .all(|e| path(&e.path) && pi::valid_digest(&e.sha256))
            || value
                .extension_launch_identity
                .as_deref()
                .is_some_and(|id| !label(id))
        {
            return Err(invalid());
        }
        Ok(value)
    }

    pub(super) fn from_pi(profile: &str, c: &AttemptCandidate) -> Self {
        let (provider, model) = pi::parse_model(&c.model).expect("qualified Pi model");
        Self {
            harness: c.harness.clone(),
            profile: profile.into(),
            executable_path: c.executable.clone(),
            executable_sha256: c.executable_digest.clone(),
            provider: provider.into(),
            model: model.into(),
            extensions: pi::extension_pairs(c)
                .iter()
                .map(|[path, sha256]| Extension {
                    path: path.clone(),
                    sha256: sha256.clone(),
                })
                .collect(),
            extension_launch_identity: pi::extension_identity(c).map(str::to_owned),
            native_store_path: c.settings_sources[0].clone(),
        }
    }

    pub(super) fn differences(&self, candidate: &Self) -> Vec<&'static str> {
        macro_rules! fields {
            ($($field:ident),+ $(,)?) => {
                [$((self.$field != candidate.$field, stringify!($field))),+]
                    .into_iter().filter_map(|(differs, field)| differs.then_some(field)).collect()
            }
        }
        fields!(
            harness,
            profile,
            executable_path,
            executable_sha256,
            provider,
            model,
            extensions,
            extension_launch_identity,
            native_store_path
        )
    }
}

pub(super) fn require_match(fields: Vec<&'static str>) -> Result<(), CliError> {
    if fields.is_empty() {
        Ok(())
    } else {
        Err(CliError::user(
            "expected_launch_mismatch",
            format!(
                "conversation launch differs from the reviewed tuple: {}",
                fields.join(", ")
            ),
        )
        .with_details(json!({"differing_fields": fields})))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_consumer_fixture_round_trips_and_names_all_differences() {
        let contract: serde_json::Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../contracts/pi-conversation-v1/expected-launch.json"
        )))
        .unwrap();
        let input = &contract["preview"]["data"]["expected_launch"];
        let reviewed = ExpectedLaunch::parse(&input.to_string()).unwrap();
        assert_eq!(json!(reviewed), *input);
        assert!(contract["unqualified_preview"]["data"]["expected_launch"].is_null());

        let mut candidate = ExpectedLaunch::parse(&input.to_string()).unwrap();
        candidate.model = "other".into();
        let mismatch = require_match(reviewed.differences(&candidate)).unwrap_err();
        let expected = &contract["mismatch"]["error"];
        assert_eq!(mismatch.code, expected["code"]);
        assert_eq!(mismatch.message, expected["message"]);
        assert_eq!(*mismatch.details.unwrap(), expected["details"]);

        candidate.provider = "other".into();
        candidate.extensions.reverse();
        assert_eq!(
            reviewed.differences(&candidate),
            ["provider", "model", "extensions"]
        );
    }
}
