//! The provider chooses the collection. Hub authenticates its serving identity.
use super::RepositoryId;
use serde::{Deserialize, Serialize};
use veoveo_hub_sdk::publication::Publication;

/// A directory or a single stage. Omit the pin to use the publisher's own serving tree.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "Declaration")]
pub struct SceneCollection {
    revision: u8,
    name: String,
    root: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pin: Option<Pin>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pin {
    repository: RepositoryId,
    revision: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Declaration {
    revision: u8,
    name: String,
    root: String,
    pin: Option<Pin>,
}

impl SceneCollection {
    /// A stable resource name, independent of the content path or revision.
    pub fn new(name: impl Into<String>, root: impl Into<String>) -> Result<Self, &'static str> {
        Declaration {
            revision: 1,
            name: name.into(),
            root: root.into(),
            pin: None,
        }
        .try_into()
    }

    /// Publish an explicit native revision, including older revisions or other repositories.
    pub fn at(
        mut self,
        repository: RepositoryId,
        revision: impl Into<String>,
    ) -> Result<Self, &'static str> {
        let revision = revision.into();
        if revision.len() != 64
            || !revision
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("a scene source requires an exact revision");
        }
        self.pin = Some(Pin {
            repository,
            revision,
        });
        Ok(self)
    }

    #[cfg(feature = "server")]
    pub(crate) fn resolve(
        self,
        source: veoveo_hub_sdk::publication::ServingSource,
    ) -> Result<(RepositoryId, String, String), super::UsdIdError> {
        let (repository, revision) = match self.pin {
            Some(pin) => (pin.repository, pin.revision),
            None => (
                RepositoryId::parse(source.repository.as_str())?,
                source.revision,
            ),
        };
        Ok((repository, revision, self.root))
    }
}

impl TryFrom<Declaration> for SceneCollection {
    type Error = &'static str;
    fn try_from(value: Declaration) -> Result<Self, Self::Error> {
        let Declaration {
            revision: 1,
            name,
            root,
            pin,
        } = value
        else {
            return Err("unsupported scene collection version");
        };
        if name.is_empty()
            || name.len() > 100
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        {
            return Err("invalid collection name");
        }
        if root.len() > 1024
            || root.chars().any(char::is_control)
            || root.contains('\\')
            || root.split('/').any(|part| matches!(part, "" | "." | ".."))
        {
            return Err("invalid collection root");
        }
        let collection = Self {
            revision: 1,
            name,
            root,
            pin: None,
        };
        match pin {
            Some(pin) => collection.at(pin.repository, pin.revision),
            None => Ok(collection),
        }
    }
}

impl Publication for SceneCollection {
    const EXTENSION: &'static str = "ai.veoveo/usd";
    const AUTHORITY: &'static str = "scene-collections";
    fn path(&self) -> &str {
        &self.name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collections_require_a_scoped_path_and_immutable_pin() {
        for root in ["", ".", "/folder", "folder/../other", "a//b", "a\\b"] {
            assert!(SceneCollection::new("gallery", root).is_err());
        }
        let collection = SceneCollection::new("archive", "archives/Stage.usda").unwrap();
        let repo = RepositoryId::parse("source").unwrap();
        assert!(collection.clone().at(repo.clone(), "main").is_err());
        let mut body = serde_json::to_value(collection.at(repo, "a".repeat(64)).unwrap()).unwrap();
        assert!(serde_json::from_value::<SceneCollection>(body.clone()).is_ok());
        body["pin"]["revision"] = "main".into();
        assert!(serde_json::from_value::<SceneCollection>(body).is_err());
    }
}
