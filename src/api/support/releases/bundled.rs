use std::collections::{BTreeSet, HashMap, HashSet};

use entities::{prelude::*, support_projects};
use sea_orm::{ActiveModelTrait, EntityTrait, Set};

use super::{
	SOURCE_BUNDLES,
	sources::{BundleIndex, BundledMods, Facts, FeedMod, index_project}
};
use crate::api::{
	ApiState,
	support::{
		SupportResult,
		staff::projects::{MAX_MOD_IDS, valid_mod_id}
	}
};

const PLATFORM_MOD_IDS: [&str; 8] = [
	"minecraft",
	"java",
	"fabricloader",
	"fabric-loader",
	"fabric",
	"quilt_loader",
	"mixinextras",
	"osl"
];

fn clean(id: &str) -> String { id.trim().to_lowercase() }

fn bundled_ids(feed: &[FeedMod]) -> BTreeSet<String> {
	feed.iter()
		.flat_map(|bundled| bundled.mod_ids.iter().map(|id| clean(id)))
		.filter(|id| valid_mod_id(id) && !PLATFORM_MOD_IDS.contains(&id.as_str()))
		.collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BundleRef {
	project: String,
	minecraft: String,
	loader: String
}

pub(super) type BundleRefs = HashMap<String, Vec<BundleRef>>;

/// Builds by mod ID. Only a complete feed is used: a build whose jar couldn't be
/// read has no mod IDs, and leaving it out could make an older pack look fixed.
pub(super) fn refs(feed: &BundledMods) -> BundleRefs {
	let mut refs = BundleRefs::new();
	if !feed.complete {
		return refs;
	}
	for build in feed.mods.iter().flat_map(|bundled| &bundled.builds) {
		let (Some(loader), Some(project)) = (
			build.loader.as_deref(),
			build.url.as_deref().and_then(|url| index_project(url, build.id.as_deref()))
		) else {
			continue;
		};
		let found = BundleRef {
			project,
			minecraft: build.minecraft.to_lowercase(),
			loader: loader.to_lowercase()
		};
		for id in &build.mod_ids {
			let known = refs.entry(clean(id)).or_default();
			if !known.contains(&found) {
				known.push(found.clone());
			}
		}
	}
	refs
}

/// Whether every build the ticket could be running has the fix, or `None` when
/// no such build is in the bundle index (disabled, or not bundled for the
/// ticket). A mod can come from different downloads per version (Modrinth on
/// one, GitHub on another), so each build is checked against its own project in
/// its own pack.
pub(super) fn reached(
	refs: &[BundleRef],
	index: &BundleIndex,
	facts: &Facts,
	version: &str
) -> Option<bool> {
	let mut shipped = refs
		.iter()
		.filter(|bundled| facts.fits(&bundled.minecraft, &bundled.loader))
		.map(|bundled| {
			let scoped = Facts {
				minecraft: Some(bundled.minecraft.clone()),
				loader: Some(bundled.loader.clone()),
				bundle: facts.bundle
			};
			(scoped, bundled.project.as_str())
		})
		.filter(|(scoped, project)| index.ships(scoped, project))
		.peekable();
	shipped.peek()?;
	Some(shipped.all(|(scoped, project)| index.has(&scoped, project, version)))
}

pub(super) async fn sync(state: &ApiState, feed: &BundledMods) -> SupportResult<()> {
	let mut wanted = bundled_ids(&feed.mods);
	if wanted.is_empty() {
		tracing::warn!("the bundled mod list had no mod IDs; keeping the current ones");
		return Ok(());
	}
	let projects = SupportProjects::find().all(&state.database).await?;
	let mut bundles = projects
		.iter()
		.filter(|project| project.release_source == SOURCE_BUNDLES && !project.archived);
	let (Some(project), None) = (bundles.next(), bundles.next()) else {
		return Ok(());
	};
	let taken: HashSet<String> = projects
		.iter()
		.filter(|other| other.id != project.id)
		.flat_map(|other| other.mod_ids.iter().map(|id| clean(id)))
		.collect();
	let current: BTreeSet<String> = project.mod_ids.iter().map(|id| clean(id)).collect();
	if !feed.complete {
		wanted.extend(current.iter().cloned());
	}
	let mod_ids: Vec<String> = wanted
		.into_iter()
		.filter(|id| !taken.contains(id))
		.collect();
	if mod_ids.len() > MAX_MOD_IDS {
		tracing::warn!(
			count = mod_ids.len(),
			"too many bundled mod IDs for one project; keeping the current ones"
		);
		return Ok(());
	}
	if current.len() == project.mod_ids.len() && current.iter().eq(mod_ids.iter()) {
		return Ok(());
	}
	let count = mod_ids.len();
	let mut active: support_projects::ActiveModel = project.clone().into();
	active.mod_ids = Set(mod_ids);
	active.update(&state.database).await?;
	tracing::info!(project = %project.slug, count, "synced the bundled mod IDs");
	Ok(())
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::{BundledMods, FeedMod, reached, refs};
	use crate::api::support::releases::sources::{BundleIndex, BundledMod, Facts};

	fn pack(index: &mut BundleIndex, minecraft: &str, project: &str, version: &str) {
		index
			.packs
			.insert((minecraft.to_owned(), "fabric".to_owned()), vec![BundledMod {
				project: project.to_owned(),
				version: version.to_owned()
			}]);
	}

	#[test]
	fn every_fitting_build_needs_the_fix() {
		let feed: Vec<FeedMod> = serde_json::from_value(json!([{
			"modIds": ["fabric-language-kotlin"],
			"builds": [{
				"minecraftVersion": "26.3",
				"loader": "fabric",
				"url": "https://cdn.modrinth.com/data/Ha28R6CL/versions/5gm6MHc3/a.jar",
				"id": "Ha28R6CL",
				"modIds": ["fabric-language-kotlin"]
			}, {
				"minecraftVersion": "1.21.11",
				"loader": "fabric",
				"url": "https://github.com/FabricMC/fabric-language-kotlin/releases/download/1.14.4/a.jar",
				"modIds": ["fabric-language-kotlin"]
			}]
		}]))
		.expect("test step");
		let partial = BundledMods {
			complete: false,
			mods: feed.clone()
		};
		assert!(refs(&partial).is_empty());
		let refs = refs(&BundledMods {
			complete: true,
			mods: feed
		});
		let refs = &refs["fabric-language-kotlin"];
		let unknown = Facts::default();
		let mut index = BundleIndex::default();
		pack(&mut index, "26.3", "Ha28R6CL", "1.14.4");
		pack(&mut index, "1.21.11", "fabricmc/fabric-language-kotlin", "1.14.4");
		assert_eq!(reached(refs, &index, &unknown, "1.14.4"), Some(true));
		pack(&mut index, "1.21.11", "fabricmc/fabric-language-kotlin", "1.14.3");
		assert_eq!(reached(refs, &index, &unknown, "1.14.4"), Some(false));
		let on_26_3 = Facts {
			minecraft: Some("26.3".to_owned()),
			..Facts::default()
		};
		assert_eq!(reached(refs, &index, &on_26_3, "1.14.4"), Some(true));
		let on_1_8_9 = Facts {
			minecraft: Some("1.8.9".to_owned()),
			..Facts::default()
		};
		assert_eq!(reached(refs, &index, &on_1_8_9, "1.0.0"), None);
		// A build missing from the index, like a disabled one, is skipped.
		index.packs.remove(&("26.3".to_owned(), "fabric".to_owned()));
		pack(&mut index, "1.21.11", "fabricmc/fabric-language-kotlin", "1.14.4");
		assert_eq!(reached(refs, &index, &unknown, "1.14.4"), Some(true));
		pack(&mut index, "26.3", "Ha28R6CL", "");
		assert_eq!(
			reached(refs, &index, &unknown, "1.14.4"),
			Some(false),
			"a build Modrinth didn't name a version for has no fix yet"
		);
	}
}
