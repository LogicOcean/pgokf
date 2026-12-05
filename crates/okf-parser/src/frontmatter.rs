// SPDX-License-Identifier: AGPL-3.0-only
use std::collections::BTreeMap;

use serde::Deserialize;
use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use std::fmt;

use crate::{Error, Result};

#[derive(Debug, Deserialize)]
struct RawFrontmatter {
    id: Option<String>,
    #[serde(rename = "type")]
    concept_type: String,
    title: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    resource: Option<serde_yaml::Value>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_yaml::Value>,
}

/// Validated known frontmatter plus arbitrary JSON-compatible metadata.
#[derive(Debug, PartialEq)]
pub struct Frontmatter {
    pub id: Option<String>,
    pub concept_type: String,
    pub title: String,
    pub description: Option<String>,
    pub tags: Vec<String>,
    pub resource: Option<Value>,
    pub metadata: Map<String, Value>,
}

/// Split a leading `---`-delimited YAML block from the Markdown body.
///
/// `path` is the normalized bundle-relative path of the file being parsed; it
/// is attached to every error for per-file diagnostics.
///
/// The block is delimited by the first line whose entire content is `---`.
/// This line-based split intentionally avoids a YAML re-implementation, so a
/// bare `---` on its own line is always treated as the closing delimiter -
/// even when it appears inside a multiline quoted scalar. In that (rare) case
/// the YAML block is cut short and the caller's deserialization reports an
/// unterminated scalar whose message points at the offending line and column.
/// Author such values on a single line or with a block scalar (`|`/`>`) to
/// avoid the ambiguity.
///
/// Returns the raw YAML text (without the delimiters) and the body after the
/// closing delimiter.
///
/// # Errors
/// Returns an error for a missing delimiter or an oversized or unterminated
/// block.
pub fn split<'source>(
    source: &'source str,
    path: &str,
    max_bytes: usize,
) -> Result<(&'source str, &'source str)> {
    let after_open = source
        .strip_prefix("---\n")
        .or_else(|| source.strip_prefix("---\r\n"))
        .ok_or_else(|| Error::MissingFrontmatter {
            path: path.to_owned(),
        })?;

    let mut consumed = 0usize;
    let mut yaml_end = None;
    let mut body_start = None;
    for segment in after_open.split_inclusive('\n') {
        let line = segment.trim_end_matches(['\r', '\n']);
        if line == "---" {
            yaml_end = Some(consumed);
            body_start = Some(consumed + segment.len());
            break;
        }
        consumed += segment.len();
        if consumed > max_bytes {
            return Err(Error::FrontmatterTooLarge {
                path: path.to_owned(),
                actual: consumed,
                limit: max_bytes,
            });
        }
    }

    let (yaml_end, body_start) =
        yaml_end
            .zip(body_start)
            .ok_or_else(|| Error::UnterminatedFrontmatter {
                path: path.to_owned(),
            })?;
    if yaml_end > max_bytes {
        return Err(Error::FrontmatterTooLarge {
            path: path.to_owned(),
            actual: yaml_end,
            limit: max_bytes,
        });
    }
    Ok((&after_open[..yaml_end], &after_open[body_start..]))
}

/// Hard upper bound on expanded YAML nodes in a single frontmatter block,
/// stopping YAML alias/anchor amplification (billion-laughs) mid-parse.
const MAX_YAML_NODES: usize = 16_384;
/// Hard ceiling on expanded YAML scalar bytes regardless of `max_bytes`.
const MAX_EXPANDED_YAML_BYTES: usize = 4 * 1024 * 1024;
/// Minimum expanded byte budget so small test limits never reject normal keys.
const MIN_EXPANDED_YAML_BYTES: usize = 65_536;

struct YamlBudget {
    remaining_nodes: usize,
    remaining_bytes: usize,
}

impl YamlBudget {
    fn new(max_frontmatter_bytes: usize) -> Self {
        let byte_budget = max_frontmatter_bytes
            .saturating_mul(4)
            .clamp(MIN_EXPANDED_YAML_BYTES, MAX_EXPANDED_YAML_BYTES);
        Self {
            remaining_nodes: MAX_YAML_NODES,
            remaining_bytes: byte_budget,
        }
    }

    fn charge_node<E: serde::de::Error>(&mut self) -> std::result::Result<(), E> {
        if self.remaining_nodes == 0 {
            return Err(E::custom(
                "YAML frontmatter exceeds expanded node limit (possible alias amplification)",
            ));
        }
        self.remaining_nodes -= 1;
        Ok(())
    }

    fn charge_bytes<E: serde::de::Error>(&mut self, len: usize) -> std::result::Result<(), E> {
        if len > self.remaining_bytes {
            return Err(E::custom(
                "YAML frontmatter exceeds expanded size limit (possible alias amplification)",
            ));
        }
        self.remaining_bytes -= len;
        Ok(())
    }
}

struct BoundedYamlSeed<'a>(&'a mut YamlBudget);

impl<'de> DeserializeSeed<'de> for BoundedYamlSeed<'_> {
    type Value = serde_yaml::Value;

    fn deserialize<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        deserializer.deserialize_any(BoundedYamlVisitor(self.0))
    }
}

struct BoundedYamlVisitor<'a>(&'a mut YamlBudget);

impl<'de> Visitor<'de> for BoundedYamlVisitor<'_> {
    type Value = serde_yaml::Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any YAML value within expansion bounds")
    }

    fn visit_bool<E: serde::de::Error>(self, value: bool) -> std::result::Result<Self::Value, E> {
        self.0.charge_node()?;
        Ok(serde_yaml::Value::Bool(value))
    }

    fn visit_i64<E: serde::de::Error>(self, value: i64) -> std::result::Result<Self::Value, E> {
        self.0.charge_node()?;
        Ok(serde_yaml::Value::Number(value.into()))
    }

    fn visit_u64<E: serde::de::Error>(self, value: u64) -> std::result::Result<Self::Value, E> {
        self.0.charge_node()?;
        Ok(serde_yaml::Value::Number(value.into()))
    }

    fn visit_f64<E: serde::de::Error>(self, value: f64) -> std::result::Result<Self::Value, E> {
        self.0.charge_node()?;
        Ok(serde_yaml::Value::Number(value.into()))
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> std::result::Result<Self::Value, E> {
        self.0.charge_node()?;
        self.0.charge_bytes(value.len())?;
        Ok(serde_yaml::Value::String(value.to_owned()))
    }

    fn visit_string<E: serde::de::Error>(
        self,
        value: String,
    ) -> std::result::Result<Self::Value, E> {
        self.0.charge_node()?;
        self.0.charge_bytes(value.len())?;
        Ok(serde_yaml::Value::String(value))
    }

    fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
        self.0.charge_node()?;
        Ok(serde_yaml::Value::Null)
    }

    fn visit_none<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
        self.0.charge_node()?;
        Ok(serde_yaml::Value::Null)
    }

    fn visit_some<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        BoundedYamlSeed(self.0).deserialize(deserializer)
    }

    fn visit_seq<A: SeqAccess<'de>>(
        self,
        mut seq: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        self.0.charge_node()?;
        let mut out = serde_yaml::Sequence::new();
        while let Some(elem) = seq.next_element_seed(BoundedYamlSeed(self.0))? {
            out.push(elem);
        }
        Ok(serde_yaml::Value::Sequence(out))
    }

    fn visit_map<A: MapAccess<'de>>(
        self,
        mut map: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        self.0.charge_node()?;
        let mut out = serde_yaml::Mapping::new();
        while let Some(key) = map.next_key_seed(BoundedYamlSeed(self.0))? {
            let value = map.next_value_seed(BoundedYamlSeed(self.0))?;
            out.insert(key, value);
        }
        Ok(serde_yaml::Value::Mapping(out))
    }
}

/// Deserialize a YAML block into a [`serde_yaml::Value`] while enforcing strict
/// expanded node and byte budgets so alias/anchor bombs fail before allocation.
pub(crate) fn deserialize_bounded_yaml(
    yaml: &str,
    path: &str,
    max_bytes: usize,
) -> Result<serde_yaml::Value> {
    let mut budget = YamlBudget::new(max_bytes);
    let deserializer = serde_yaml::Deserializer::from_str(yaml);
    BoundedYamlSeed(&mut budget)
        .deserialize(deserializer)
        .map_err(|source| Error::InvalidFrontmatter {
            path: path.to_owned(),
            source,
        })
}

/// Split and deserialize a leading `---`-delimited YAML block as OKF concept
/// frontmatter (see [`split`] for the delimiter rules).
///
/// # Errors
/// Returns an error for a missing delimiter, an oversized or unterminated
/// block, invalid YAML, or metadata that cannot be represented as JSON.
pub fn parse<'source>(
    source: &'source str,
    path: &str,
    max_bytes: usize,
) -> Result<(Frontmatter, &'source str)> {
    let (yaml, body) = split(source, path, max_bytes)?;
    let bounded = deserialize_bounded_yaml(yaml, path, max_bytes)?;
    let raw: RawFrontmatter =
        serde_yaml::from_value(bounded).map_err(|source| Error::InvalidFrontmatter {
            path: path.to_owned(),
            source,
        })?;
    let invalid_metadata = |source| Error::InvalidMetadata {
        path: path.to_owned(),
        source,
    };
    let resource = raw
        .resource
        .map(serde_json::to_value)
        .transpose()
        .map_err(invalid_metadata)?;
    let metadata = raw
        .extra
        .into_iter()
        .map(|(key, value)| {
            serde_json::to_value(value)
                .map(|value| (key, value))
                .map_err(invalid_metadata)
        })
        .collect::<Result<Map<_, _>>>()?;

    Ok((
        Frontmatter {
            id: raw.id,
            concept_type: raw.concept_type,
            title: raw.title,
            description: raw.description,
            tags: raw.tags,
            resource,
            metadata,
        },
        body,
    ))
}

/// The only field OKF v0.2 permits in a bundle-root `index.md` frontmatter.
#[derive(Debug, Deserialize)]
struct IndexFrontmatter {
    #[serde(default)]
    okf_version: Option<serde_yaml::Value>,
}

/// Extract the optional `okf_version` from a bundle-root `index.md`.
///
/// Per OKF v0.2, `index.md` is a reserved file (never a concept) whose
/// frontmatter may carry only an optional `okf_version`. This reader is fully
/// defensive: any failure - non-UTF-8 bytes, a missing or unterminated
/// frontmatter block, an oversized block, invalid YAML, or an absent /
/// non-scalar `okf_version` - yields `None` rather than an error, so a
/// malformed `index.md` can never abort a bundle sync. A scalar `okf_version`
/// (string or number) is returned trimmed; an empty string yields `None`.
///
/// `max_bytes` bounds the scanned frontmatter block, mirroring the concept
/// frontmatter limit, so a pathological `index.md` cannot force unbounded work.
#[must_use]
pub fn index_okf_version(source: &[u8], max_bytes: usize) -> Option<String> {
    let text = std::str::from_utf8(source).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let after_open = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))?;

    let mut consumed = 0usize;
    let mut yaml_end = None;
    for segment in after_open.split_inclusive('\n') {
        let line = segment.trim_end_matches(['\r', '\n']);
        if line == "---" {
            yaml_end = Some(consumed);
            break;
        }
        consumed += segment.len();
        if consumed > max_bytes {
            return None;
        }
    }
    let yaml_end = yaml_end?;

    let bounded = deserialize_bounded_yaml(&after_open[..yaml_end], "index.md", max_bytes).ok()?;
    let parsed: IndexFrontmatter = serde_yaml::from_value(bounded).ok()?;
    match parsed.okf_version? {
        serde_yaml::Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        serde_yaml::Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::index_okf_version;

    const LIMIT: usize = 4096;

    #[test]
    fn index_okf_version_reads_a_string_version() {
        // Arrange: a reserved index.md carrying only okf_version.
        let source = b"---\nokf_version: \"0.2\"\n---\n\n# Bundle\n";

        // Act
        let version = index_okf_version(source, LIMIT);

        // Assert
        assert_eq!(version.as_deref(), Some("0.2"));
    }

    #[test]
    fn index_okf_version_reads_a_numeric_version() {
        // Arrange: YAML may parse an unquoted 0.2 as a number.
        let source = b"---\nokf_version: 0.2\n---\n";

        // Act
        let version = index_okf_version(source, LIMIT);

        // Assert
        assert_eq!(version.as_deref(), Some("0.2"));
    }

    #[test]
    fn index_okf_version_is_none_when_absent() {
        // Arrange: a frontmatter block without the key.
        let source = b"---\ntitle: Bundle index\n---\n";

        // Act / Assert
        assert_eq!(index_okf_version(source, LIMIT), None);
    }

    #[test]
    fn index_okf_version_is_none_without_frontmatter() {
        // Arrange: a plain body, no frontmatter delimiter.
        let source = b"# Bundle\n\nNo frontmatter here.\n";

        // Act / Assert
        assert_eq!(index_okf_version(source, LIMIT), None);
    }

    #[test]
    fn index_okf_version_is_none_for_invalid_yaml() {
        // Arrange: malformed YAML must degrade to None, never an error.
        let source = b"---\nokf_version: : :\n---\n";

        // Act / Assert
        assert_eq!(index_okf_version(source, LIMIT), None);
    }

    #[test]
    fn parse_rejects_yaml_alias_amplification() {
        // Arrange: a small YAML payload whose aliases expand far past the
        // frontmatter byte budget (billion-laughs style amplification).
        let payload = "x".repeat(2048);
        let mut yaml = format!("---\ntype: note\ntitle: Bomb\nbase: &a \"{payload}\"\nitems:\n");
        for _ in 0..80 {
            yaml.push_str("  - *a\n");
        }
        yaml.push_str("---\nbody\n");

        // Act
        let result = super::parse(&yaml, "bomb.md", 4096);

        // Assert
        assert!(matches!(
            result,
            Err(crate::Error::InvalidFrontmatter { .. })
        ));
    }
}
