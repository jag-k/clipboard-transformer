//! Secret references in authored configuration values.
//!
//! A complete string value that is a secret reference resolves in memory
//! after its file is parsed and before imports expand, so each value is
//! attributed to the file that declared it. Only local files resolve: a file
//! that is, or was reached through, a URL import keeps its references as
//! literal text, so a remote rule cannot read the user's secrets. `import`
//! values and `config.onepassword` are never treated as references.

use std::fmt;
use std::path::Path;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use ct_config::OnePasswordConfig;
use serde_norway::Value as YamlValue;

use crate::secrets::{SecretReference, SecretResolver};

/// How the loader treats complete secret-reference values in authored files.
#[derive(Clone, Default)]
pub enum SecretResolution {
    /// Resolve through the host resolver for the root `config.onepassword`.
    #[default]
    Host,
    /// Keep references as literal strings, for commands that print
    /// configuration.
    Keep,
    /// Resolve through this resolver.
    With(Arc<SecretResolver>),
}

impl fmt::Debug for SecretResolution {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Host => "Host",
            Self::Keep => "Keep",
            Self::With(_) => "With(..)",
        })
    }
}

impl PartialEq for SecretResolution {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Host, Self::Host) | (Self::Keep, Self::Keep) => true,
            (Self::With(left), Self::With(right)) => Arc::ptr_eq(left, right),
            _ => false,
        }
    }
}

impl Eq for SecretResolution {}

/// A path to a value, such as `rules[2].headers.Authorization`.
#[derive(Default)]
struct Location(Vec<Segment>);

enum Segment {
    Key(String),
    Index(usize),
}

impl fmt::Display for Location {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (position, segment) in self.0.iter().enumerate() {
            match segment {
                Segment::Key(key) if position == 0 => formatter.write_str(key)?,
                Segment::Key(key) => write!(formatter, ".{key}")?,
                Segment::Index(index) => write!(formatter, "[{index}]")?,
            }
        }
        Ok(())
    }
}

/// Whether a value under `location` may hold a reference.
fn skipped(location: &Location, key: &str) -> bool {
    key == "import"
        || (key == "onepassword"
            && matches!(location.0.as_slice(), [Segment::Key(parent)] if parent == "config"))
}

fn visit_yaml(
    value: &mut YamlValue,
    location: &mut Location,
    visit: &mut dyn FnMut(&mut String, &Location),
) {
    match value {
        YamlValue::String(text) => visit(text, location),
        YamlValue::Sequence(items) => {
            for (index, item) in items.iter_mut().enumerate() {
                location.0.push(Segment::Index(index));
                visit_yaml(item, location, visit);
                location.0.pop();
            }
        }
        YamlValue::Mapping(mapping) => {
            for (key, item) in mapping.iter_mut() {
                let key = key.as_str().unwrap_or("?").to_owned();
                if skipped(location, &key) {
                    continue;
                }
                location.0.push(Segment::Key(key));
                visit_yaml(item, location, visit);
                location.0.pop();
            }
        }
        YamlValue::Tagged(tagged) => visit_yaml(&mut tagged.value, location, visit),
        _ => {}
    }
}

fn visit_toml(
    value: &mut toml::Value,
    location: &mut Location,
    visit: &mut dyn FnMut(&mut String, &Location),
) {
    match value {
        toml::Value::String(text) => visit(text, location),
        toml::Value::Array(items) => {
            for (index, item) in items.iter_mut().enumerate() {
                location.0.push(Segment::Index(index));
                visit_toml(item, location, visit);
                location.0.pop();
            }
        }
        toml::Value::Table(table) => {
            for (key, item) in table.iter_mut() {
                if skipped(location, key) {
                    continue;
                }
                location.0.push(Segment::Key(key.clone()));
                visit_toml(item, location, visit);
                location.0.pop();
            }
        }
        _ => {}
    }
}

/// What resolving one file did.
pub(super) enum Outcome {
    /// No references, or all of them resolved.
    Done,
    /// The file is remote and holds references that were kept as text.
    KeptRemote,
}

type Visitor<'a, T> = &'a dyn Fn(&mut T, &mut dyn FnMut(&mut String, &Location));

fn resolve_with<T>(
    value: &mut T,
    walk: Visitor<'_, T>,
    path: &Path,
    trusted: bool,
    resolution: &SecretResolution,
) -> Result<Outcome> {
    let mut found = Vec::new();
    walk(value, &mut |text, location| {
        if let Some(parsed) = SecretReference::parse(text) {
            found.push((location.to_string(), parsed));
        }
    });
    if found.is_empty() {
        return Ok(Outcome::Done);
    }
    let resolver = match resolution {
        SecretResolution::Keep => return Ok(Outcome::Done),
        _ if !trusted => return Ok(Outcome::KeptRemote),
        SecretResolution::Host => crate::secrets::host_resolver(),
        SecretResolution::With(resolver) => resolver.clone(),
    };
    let mut references = Vec::with_capacity(found.len());
    for (location, parsed) in &found {
        let reference = parsed.clone().map_err(|error| {
            anyhow!(
                "invalid secret reference at {location} in {}: {error}",
                path.display()
            )
        })?;
        references.push(reference);
    }
    let mut secrets = Vec::with_capacity(found.len());
    for ((location, _), result) in found.iter().zip(resolver.resolve_all(&references)) {
        secrets.push(result.map_err(|error| {
            anyhow!(
                "cannot resolve the secret reference at {location} in {}: {error}",
                path.display()
            )
        })?);
    }
    let mut secrets = secrets.into_iter();
    walk(value, &mut |text, _| {
        if SecretReference::parse(text).is_some() {
            if let Some(secret) = secrets.next() {
                *text = secret.expose().to_owned();
            }
        }
    });
    Ok(Outcome::Done)
}

pub(super) fn resolve_yaml(
    value: &mut YamlValue,
    path: &Path,
    trusted: bool,
    resolution: &SecretResolution,
) -> Result<Outcome> {
    resolve_with(
        value,
        &|value, visit| visit_yaml(value, &mut Location::default(), visit),
        path,
        trusted,
        resolution,
    )
}

pub(super) fn resolve_toml(
    value: &mut toml::Value,
    path: &Path,
    trusted: bool,
    resolution: &SecretResolution,
) -> Result<Outcome> {
    resolve_with(
        value,
        &|value, visit| visit_toml(value, &mut Location::default(), visit),
        path,
        trusted,
        resolution,
    )
}

pub(super) fn yaml_onepassword(value: &YamlValue) -> Result<Option<OnePasswordConfig>> {
    value
        .get("config")
        .and_then(|config| config.get("onepassword"))
        .cloned()
        .map(serde_norway::from_value)
        .transpose()
        .context("invalid config.onepassword")
}

pub(super) fn toml_onepassword(value: &toml::Value) -> Result<Option<OnePasswordConfig>> {
    value
        .get("config")
        .and_then(|config| config.get("onepassword"))
        .cloned()
        .map(toml::Value::try_into)
        .transpose()
        .context("invalid config.onepassword")
}
