use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(
	Debug,
	Clone,
	Copy,
	PartialEq,
	Eq,
	PartialOrd,
	Ord,
	Hash,
	Serialize,
	Deserialize,
	JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub(in crate::api) enum Area {
	Support,
	Issues,
	Players,
	Catalog,
	Store,
	Events,
	Links,
	Analytics,
	Chat,
	Access,
	Settings,
	Audit
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub(in crate::api) struct ClientLimits {
	#[serde(default)]
	pub(in crate::api) read_only: bool,
	#[serde(default)]
	pub(in crate::api) areas: Option<Vec<Area>>
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(in crate::api) enum LimitsError {
	#[error("Pick at least one area, or allow every area")]
	NoAreas
}

impl ClientLimits {
	pub(in crate::api) fn normalized(self) -> Result<Option<Self>, LimitsError> {
		let areas = match self.areas {
			Some(mut areas) => {
				areas.sort_unstable();
				areas.dedup();
				if areas.is_empty() {
					return Err(LimitsError::NoAreas);
				}
				Some(areas)
			}
			None => None
		};
		if !self.read_only && areas.is_none() {
			return Ok(None);
		}
		Ok(Some(Self {
			read_only: self.read_only,
			areas
		}))
	}

	pub(in crate::api) fn from_column(value: Option<&Value>) -> Option<Self> {
		let value = value.filter(|value| !value.is_null())?;
		match serde_json::from_value::<Self>(value.clone()) {
			Ok(limits) => limits.normalized().ok().flatten(),
			Err(error) => {
				tracing::warn!(%error, "an MCP grant has unreadable limits; treating it as read only");
				Some(Self {
					read_only: true,
					areas: None
				})
			}
		}
	}

	pub(in crate::api) fn to_column(limits: Option<&Self>) -> Option<Value> {
		limits.and_then(|limits| serde_json::to_value(limits).ok())
	}

	pub(in crate::api) fn allows(&self, read: bool, area: Option<Area>) -> bool {
		if self.read_only && !read {
			return false;
		}
		match (&self.areas, area) {
			(Some(areas), Some(area)) => areas.contains(&area),
			_ => true
		}
	}

	pub(in crate::api) fn widens(old: Option<&Self>, new: Option<&Self>) -> bool {
		let Some(old) = old else {
			return false;
		};
		let Some(new) = new else {
			return true;
		};
		(old.read_only && !new.read_only)
			|| match (&old.areas, &new.areas) {
				(Some(_), None) => true,
				(Some(before), Some(after)) =>
					after.iter().any(|area| !before.contains(area)),
				(None, _) => false
			}
	}
}
