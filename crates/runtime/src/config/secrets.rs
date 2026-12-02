//! Secret references in authored configuration values.
//!
//! A complete string value that is a secret reference resolves in memory
//! after its file is parsed and before imports expand, so each value is
//! attributed to the file that declared it. Only local files resolve: a file
//! that is, or was reached through, a URL import keeps its references as
//! literal text, so a remote rule cannot read the user's secrets. `import`
//! values and `config.onepassword` are never treated as references.
//!
//! A reference that does not resolve never stops loading. The rule, plugin
//! entry, or config option that holds it is removed and reported as a warning,
//! so neither the literal reference nor an empty value reaches a rule.

use std::fmt;
use std::sync::Arc;

use anyhow::{Context, Result};
use ct_config::OnePasswordConfig;
use serde_norway::Value as YamlValue;

use crate::secrets::{SecretReference, SecretResolver, SecretValue};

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
#[derive(Default, Clone)]
struct Location(Vec<Segment>);

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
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

impl Location {
    /// The entry dropped when the value at this location cannot resolve: the
    /// innermost rule that holds it, or else the top-level entry such as
    /// `plugins.gitlab` or `config.editor`.
    fn unit(&self) -> Location {
        let segments = &self.0;
        let innermost_rule = (0..segments.len().saturating_sub(1))
            .rev()
            .find(|&position| {
                matches!(&segments[position], Segment::Key(key) if key == "rules")
                    && matches!(segments[position + 1], Segment::Index(_))
            });
        let length = match innermost_rule {
            Some(position) => position + 2,
            None => segments.len().min(2),
        };
        Location(segments[..length].to_vec())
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

/// A reference that did not resolve, and the entry removed because of it.
pub(super) struct Unresolved {
    pub location: String,
    pub skipped: String,
    pub error: String,
}

/// What resolving one file did.
#[derive(Default)]
pub(super) struct Outcome {
    /// The file is remote and holds references that were kept as text.
    pub kept_remote: bool,
    /// References that did not resolve; their entries were removed.
    pub unresolved: Vec<Unresolved>,
}

type Visitor<'a, T> = &'a dyn Fn(&mut T, &mut dyn FnMut(&mut String, &Location));
type Remover<'a, T> = &'a dyn Fn(&mut T, &[Segment]);

fn resolve_with<T>(
    value: &mut T,
    walk: Visitor<'_, T>,
    remove: Remover<'_, T>,
    trusted: bool,
    resolution: &SecretResolution,
) -> Outcome {
    let mut found = Vec::new();
    walk(value, &mut |text, location| {
        if let Some(parsed) = SecretReference::parse(text) {
            found.push((location.clone(), parsed));
        }
    });
    if found.is_empty() {
        return Outcome::default();
    }
    let resolver = match resolution {
        SecretResolution::Keep => return Outcome::default(),
        _ if !trusted => {
            return Outcome {
                kept_remote: true,
                unresolved: Vec::new(),
            }
        }
        SecretResolution::Host => crate::secrets::host_resolver(),
        SecretResolution::With(resolver) => resolver.clone(),
    };

    // One result per found reference, in walk order.
    let mut results: Vec<Option<std::result::Result<SecretValue, String>>> =
        Vec::with_capacity(found.len());
    let mut references = Vec::new();
    for (_, parsed) in &found {
        match parsed {
            Ok(reference) => {
                references.push(reference.clone());
                results.push(None);
            }
            Err(error) => results.push(Some(Err(format!("invalid secret reference: {error}")))),
        }
    }
    let mut resolved = resolver.resolve_all(&references).into_iter();
    let results: Vec<std::result::Result<SecretValue, String>> = results
        .into_iter()
        .map(|slot| {
            slot.unwrap_or_else(|| match resolved.next() {
                Some(Ok(secret)) => Ok(secret),
                Some(Err(error)) => Err(error.to_string()),
                None => Err("the secret provider returned no result".to_owned()),
            })
        })
        .collect();

    let mut next = results.iter();
    walk(value, &mut |text, _| {
        if SecretReference::parse(text).is_some() {
            if let Some(Ok(secret)) = next.next() {
                *text = secret.expose().to_owned();
            }
        }
    });

    let mut outcome = Outcome::default();
    let mut units = Vec::new();
    for ((location, _), result) in found.iter().zip(&results) {
        if let Err(error) = result {
            let unit = location.unit();
            outcome.unresolved.push(Unresolved {
                location: location.to_string(),
                skipped: unit.to_string(),
                error: error.clone(),
            });
            units.push(unit.0);
        }
    }
    // Remove later siblings first so earlier indices stay valid.
    units.sort();
    units.dedup();
    for unit in units.iter().rev() {
        remove(value, unit);
    }
    outcome
}

fn remove_yaml(value: &mut YamlValue, path: &[Segment]) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    let mut current = value;
    for segment in parents {
        let next = match (segment, current) {
            (Segment::Key(key), YamlValue::Mapping(mapping)) => mapping.get_mut(key.as_str()),
            (Segment::Index(index), YamlValue::Sequence(items)) => items.get_mut(*index),
            _ => None,
        };
        let Some(next) = next else {
            return;
        };
        current = match next {
            YamlValue::Tagged(tagged) => &mut tagged.value,
            other => other,
        };
    }
    match (last, current) {
        (Segment::Key(key), YamlValue::Mapping(mapping)) => {
            mapping.remove(key.as_str());
        }
        (Segment::Index(index), YamlValue::Sequence(items)) if *index < items.len() => {
            items.remove(*index);
        }
        _ => {}
    }
}

fn remove_toml(value: &mut toml::Value, path: &[Segment]) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    let mut current = value;
    for segment in parents {
        let next = match (segment, current) {
            (Segment::Key(key), toml::Value::Table(table)) => table.get_mut(key),
            (Segment::Index(index), toml::Value::Array(items)) => items.get_mut(*index),
            _ => None,
        };
        let Some(next) = next else {
            return;
        };
        current = next;
    }
    match (last, current) {
        (Segment::Key(key), toml::Value::Table(table)) => {
            table.remove(key);
        }
        (Segment::Index(index), toml::Value::Array(items)) if *index < items.len() => {
            items.remove(*index);
        }
        _ => {}
    }
}

pub(super) fn resolve_yaml(
    value: &mut YamlValue,
    trusted: bool,
    resolution: &SecretResolution,
) -> Outcome {
    resolve_with(
        value,
        &|value, visit| visit_yaml(value, &mut Location::default(), visit),
        &remove_yaml,
        trusted,
        resolution,
    )
}

pub(super) fn resolve_toml(
    value: &mut toml::Value,
    trusted: bool,
    resolution: &SecretResolution,
) -> Outcome {
    resolve_with(
        value,
        &|value, visit| visit_toml(value, &mut Location::default(), visit),
        &remove_toml,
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
