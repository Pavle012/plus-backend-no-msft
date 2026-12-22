use plusrenderer::{
	container::MANIFEST,
	issues::{Issue, IssueCode, Level, Mode, path},
	nameplate::{LoadOptions, Loaded, Skip, Source, load},
};

use super::{EngineIssue, IssueLevel, NameplateEngine};

pub(crate) struct Core;

impl NameplateEngine for Core {
	fn validate(bundle: &[u8]) -> Vec<EngineIssue> {
		match load(Source::Zip(bundle), &LoadOptions::new(Mode::Authoring)) {
			Loaded::Asset { issues, .. }
			| Loaded::Draft { issues, .. }
			| Loaded::Invalid(issues) => issues.into_iter().map(engine_issue).collect(),
			Loaded::Skipped(skip) => vec![engine_issue(skipped(skip))],
		}
	}
}

pub(crate) fn skipped(skip: Skip) -> Issue {
	match skip {
		Skip::Format(format) => {
			Issue::error(IssueCode::FormatInvalid, path(MANIFEST, "format"))
				.value("format", format as f64)
		}
		Skip::Requires(missing) => {
			Issue::error(IssueCode::RequiresInvalid, path(MANIFEST, "requires"))
				.name("missing", &missing.join(", "))
		}
	}
}

pub(crate) fn engine_issue(issue: Issue) -> EngineIssue {
	EngineIssue {
		code: issue.code.as_str().to_string(),
		level: match issue.level {
			Level::Error => IssueLevel::Error,
			Level::Warning => IssueLevel::Warning,
			Level::Info => IssueLevel::Info,
		},
		path: issue.path,
		values: issue.values.into_iter().collect(),
		names: issue.names.into_iter().collect(),
	}
}

#[cfg(test)]
mod tests {
	use super::Core;
	use crate::api::v0::cosmetics::{
		engine::tests::{nested, zip},
		nameplate::{IssueLevel, NameplateBundle, NameplateBundleError, NameplateEngine, validate_upload},
	};

	const KIT: &[(&str, &[u8])] = &[
		("manifest.json", include_bytes!("testdata/wardrobe_plate/manifest.json")),
		("palettes.json", include_bytes!("testdata/wardrobe_plate/palettes.json")),
		("layers/body.json", include_bytes!("testdata/wardrobe_plate/layers/body.json")),
		("layers/gem.json", include_bytes!("testdata/wardrobe_plate/layers/gem.json")),
		("layers/spark.json", include_bytes!("testdata/wardrobe_plate/layers/spark.json")),
		("sprites/gem.json", include_bytes!("testdata/wardrobe_plate/sprites/gem.json")),
		("sprites/spark.json", include_bytes!("testdata/wardrobe_plate/sprites/spark.json")),
	];

	fn broken_kit() -> Vec<u8> {
		let mut manifest: serde_json::Value = serde_json::from_slice(KIT[0].1).unwrap();
		manifest["sparkle"] = serde_json::json!(true);
		manifest["layers"].as_array_mut().unwrap().push(serde_json::json!({ "id": "missing" }));
		let manifest = serde_json::to_vec(&manifest).unwrap();
		let mut files = KIT.to_vec();
		files[0].1 = &manifest;
		zip(&files)
	}

	#[tokio::test]
	async fn the_kit_passes_and_a_broken_one_is_blocked_with_structured_errors() {
		let kit = zip(KIT);
		let bundle = NameplateBundle::read(&kit).expect("the kit reads");
		assert!(bundle.check_variant_key(Some("frost")).is_ok());
		assert_eq!(validate_upload(kit).await.expect("the kit passes"), Vec::new());

		let issues = Core::validate(&broken_kit());
		let find = |code: &str| issues.iter().find(|issue| issue.code == code).unwrap_or_else(|| panic!("{issues:?}"));
		assert_eq!((find("unknown_key").level, find("unknown_key").path.as_str()), (IssueLevel::Error, "manifest.json#sparkle"));
		assert_eq!(find("missing_file").level, IssueLevel::Error);
		assert_eq!(find("missing_file").names.get("file").map(String::as_str), Some("layers/missing.json"));
		let error = validate_upload(broken_kit()).await.expect_err("errors block the upload");
		let NameplateBundleError::Invalid(blocking) = &error else {
			panic!("expected validation issues, got {error}");
		};
		assert!(blocking.iter().all(|issue| issue.level == IssueLevel::Error));

		assert!(Core::validate(b"not a zip").iter().any(|issue| issue.level == IssueLevel::Error));
		assert!(matches!(
			NameplateBundle::read(&nested("wardrobe_plate/", KIT)),
			Err(NameplateBundleError::NestedManifest(name)) if name == "wardrobe_plate/manifest.json"
		));
	}
}
