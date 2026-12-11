use aide::{
	OperationIo,
	axum::{ApiRouter, routing::post_with},
	transform::TransformOperation,
};
use axum::{Json, extract::State, http::StatusCode, response::IntoResponse};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait, ColumnTrait, Condition, EntityTrait, QueryFilter, QuerySelect, Set,
	TransactionTrait,
};
use serde::Deserialize;
use serde_json::Value;

use crate::{
	api::{ApiState, admin_audit, permissions::{Require, perm}},
	paynow::PayNowError,
	store::product_settings::{Key, clear_listing},
};

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum DeleteError {
	#[error("The requested cosmetic does not exist")]
	MissingCosmetic,
	#[error("`whole_group` needs `permanent`")]
	WholeGroupNeedsPermanent,
	#[error("The cosmetic is still referenced by {}. Remove those references first", .0.join(", "))]
	StillReferenced(Vec<String>),
	#[error("PayNow could not remove the storefront product, nothing was deleted: {0}")]
	PayNow(#[from] PayNowError),
	#[error("Database error: {0}")]
	Database(#[from] sea_orm::error::DbErr),
}

impl IntoResponse for DeleteError {
	fn into_response(self) -> axum::response::Response {
		crate::api::admin_error_response(
			match self {
				Self::MissingCosmetic => StatusCode::NOT_FOUND,
				Self::WholeGroupNeedsPermanent => StatusCode::BAD_REQUEST,
				Self::StillReferenced(_) => StatusCode::CONFLICT,
				Self::PayNow(_) => StatusCode::BAD_GATEWAY,
				Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
			},
			self,
		)
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DeleteRequest {
	/// The id of the cosmetic (or any of its variants) to delete.
	cosmetic_id: i32,
	/// Remove the rows for good instead of disabling. Of a grouped cosmetic only
	/// this variant goes, plus the group when it was the last variant.
	#[serde(default)]
	permanent: bool,
	/// With `permanent`: remove every variant of the group and the group itself.
	#[serde(default)]
	whole_group: bool,
}

fn endpoint_doc(op: TransformOperation) -> TransformOperation {
	op.id("deleteCosmetic")
		.summary("Delete a cosmetic")
		.description(
			"By default soft-deletes a cosmetic by disabling it. For a grouped \
			 cosmetic the whole group is disabled. Rows, assets, and storefront \
			 products are left intact so the change is reversible.\n\n\
			 With `permanent: true` the cosmetic is removed for good: only the given \
			 variant of a group (the group too when it was the last variant), or \
			 every variant plus the group with `whole_group: true`. Ownership, \
			 equipped slots, outfits, colours, tags, discount targets, product \
			 settings and set requirements pointing at it are removed; order history \
			 keeps its lines with the cosmetic cleared. When the group or lone \
			 cosmetic goes and it is sold, its PayNow product is deleted first; a \
			 single variant of a larger group leaves the group's product alone. \
			 Refused with 409 while a bundle, an event config or another product's \
			 purchase requirements reference it. Stored assets are left in place. \
			 Requires `MANAGE_COSMETICS`.",
		)
		.tag("cosmetics")
		.response_with::<{ StatusCode::NO_CONTENT.as_u16() }, (), _>(|res| {
			res.description("The cosmetic was disabled, or permanently deleted")
		})
		.response_with::<{ StatusCode::BAD_REQUEST.as_u16() }, String, _>(|res| {
			res.description("`whole_group` was sent without `permanent`")
		})
		.response_with::<{ StatusCode::NOT_FOUND.as_u16() }, String, _>(|res| {
			res.description("No cosmetic exists with the given id")
		})
		.response_with::<{ StatusCode::CONFLICT.as_u16() }, String, _>(|res| {
			res.description(
				"Permanent delete refused: a bundle, event or other product still \
				 references it",
			)
		})
		.response_with::<{ StatusCode::BAD_GATEWAY.as_u16() }, String, _>(|res| {
			res.description("PayNow failed to delete the product; nothing was changed")
		})
		.response_with::<{ StatusCode::UNAUTHORIZED.as_u16() }, String, _>(|res| {
			res.description("Missing or invalid credentials, or lacking the permission")
		})
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route("/delete", post_with(self::endpoint, self::endpoint_doc))
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn endpoint(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_COSMETICS }>,
	Json(body): Json<DeleteRequest>,
) -> Result<StatusCode, DeleteError> {
	if body.whole_group && !body.permanent {
		return Err(DeleteError::WholeGroupNeedsPermanent);
	}

	if body.permanent {
		delete_permanently(&state, body.cosmetic_id, body.whole_group).await?;
	} else {
		disable(&state, body.cosmetic_id).await?;
	}

	crate::api::v0::cosmetics::notify_catalog_updated(&state);

	Ok(StatusCode::NO_CONTENT)
}

async fn disable(state: &ApiState, cosmetic_id: i32) -> Result<(), DeleteError> {
	use entities::{cosmetic_group, prelude::*};

	let Some(cosmetic) = Cosmetic::find_by_id(cosmetic_id)
		.one(&state.database)
		.await?
	else {
		return Err(DeleteError::MissingCosmetic);
	};

	// Grouped cosmetics disable at the group level; ungrouped ones on the row.
	match cosmetic.group_id {
		Some(group_id) => {
			if let Some(group) = CosmeticGroup::find_by_id(group_id)
				.one(&state.database)
				.await?
			{
				let mut active: cosmetic_group::ActiveModel = group.into();
				active.enabled = Set(false);
				active.update(&state.database).await?;
			}
		}
		None => {
			if cosmetic.enabled {
				let mut active: entities::cosmetic::ActiveModel = cosmetic.into();
				active.enabled = Set(false);
				active.update(&state.database).await?;
			}
		}
	}

	Ok(())
}

/// Unlists the product when the whole sellable unit goes. Rows the FKs don't
/// cascade to (`cosmetic_package`, `cosmetic_set_requirement`) are removed
/// here; everything else cascades or, for order history, is set null.
async fn delete_permanently(
	state: &ApiState,
	cosmetic_id: i32,
	whole_group: bool,
) -> Result<(), DeleteError> {
	use entities::{
		bundles, bundles_cosmetics, cosmetic, cosmetic_package, cosmetic_set_requirement,
		prelude::*, product_requirement, product_settings,
	};

	let txn = state.database.begin().await?;

	let Some(target) = Cosmetic::find_by_id(cosmetic_id)
		.lock_exclusive()
		.one(&txn)
		.await?
	else {
		return Err(DeleteError::MissingCosmetic);
	};
	if let Some(group_id) = target.group_id {
		admin_audit::note_target("cosmetic_group_id", group_id);
	}
	let siblings = match target.group_id {
		Some(group_id) => {
			Cosmetic::find()
				.filter(cosmetic::Column::GroupId.eq(group_id))
				.lock_exclusive()
				.all(&txn)
				.await?
		}
		None => vec![target.clone()],
	};

	let sibling_ids: Vec<i32> = siblings.iter().map(|row| row.id).collect();
	let (ids, group) = doomed(target.id, target.group_id, &sibling_ids, whole_group);

	let mut references = Vec::new();

	let bundle_ids: Vec<i32> = BundlesCosmetics::find()
		.filter(bundles_cosmetics::Column::CosmeticId.is_in(ids.clone()))
		.all(&txn)
		.await?
		.into_iter()
		.map(|row| row.bundle_id)
		.collect();
	if !bundle_ids.is_empty() {
		for bundle in Bundles::find()
			.filter(bundles::Column::Id.is_in(bundle_ids))
			.all(&txn)
			.await?
		{
			references.push(format!("bundle \"{}\" (#{})", bundle.name, bundle.id));
		}
	}

	let settings_ids: Vec<i32> = ProductRequirement::find()
		.filter(product_requirement::Column::CosmeticId.is_in(ids.clone()))
		.all(&txn)
		.await?
		.into_iter()
		.map(|row| row.settings_id)
		.collect();
	if !settings_ids.is_empty() {
		for settings in ProductSettings::find()
			.filter(product_settings::Column::Id.is_in(settings_ids))
			.all(&txn)
			.await?
		{
			// The doomed cosmetic's own settings go with it.
			let own = settings.cosmetic_id.is_some_and(|id| ids.contains(&id))
				|| (group.is_some() && settings.cosmetic_group_id == group);
			if !own {
				references.push(format!(
					"the purchase requirements of product settings #{}",
					settings.id
				));
			}
		}
	}

	for event in Event::find().all(&txn).await? {
		if config_references(&event.config, &ids, group) {
			references.push(format!("event \"{}\" (#{})", event.name, event.id));
		}
	}

	if !references.is_empty() {
		return Err(DeleteError::StillReferenced(references));
	}

	CosmeticPackage::delete_many()
		.filter(cosmetic_package::Column::CosmeticId.is_in(ids.clone()))
		.exec(&txn)
		.await?;

	let mut stale_requirements =
		Condition::any().add(cosmetic_set_requirement::Column::CosmeticId.is_in(ids.clone()));
	if let Some(group_id) = group {
		stale_requirements =
			stale_requirements.add(cosmetic_set_requirement::Column::GroupId.eq(group_id));
	} else if let (Some(group_id), Some(variant_key)) = (target.group_id, &target.variant_key) {
		// A requirement naming this variant by key can never be met once it's gone.
		stale_requirements = stale_requirements.add(
			Condition::all()
				.add(cosmetic_set_requirement::Column::GroupId.eq(group_id))
				.add(cosmetic_set_requirement::Column::VariantKey.eq(variant_key.clone())),
		);
	}
	CosmeticSetRequirement::delete_many()
		.filter(stale_requirements)
		.exec(&txn)
		.await?;

	// The product is sold as the group, so one variant of several leaves it be.
	let unit = match (target.group_id, group) {
		(None, _) => Some(Key::Cosmetic(target.id)),
		(Some(_), Some(group_id)) => Some(Key::Group(group_id)),
		(Some(_), None) => None,
	};
	let product = match unit {
		Some(key) => clear_listing(&txn, key).await?,
		None => None,
	};

	Cosmetic::delete_many()
		.filter(cosmetic::Column::Id.is_in(ids))
		.exec(&txn)
		.await?;
	if let Some(group_id) = group {
		CosmeticGroup::delete_by_id(group_id).exec(&txn).await?;
	}

	// Last before commit: a PayNow failure rolls everything back.
	if let Some(product_id) = product {
		state.paynow.client.delete_product(&product_id).await?;
	}

	txn.commit().await?;

	Ok(())
}

/// The cosmetic ids to delete, and the group to delete with them if any.
fn doomed(
	target: i32,
	group_id: Option<i32>,
	sibling_ids: &[i32],
	whole_group: bool,
) -> (Vec<i32>, Option<i32>) {
	match group_id {
		Some(group_id) if whole_group || sibling_ids.iter().all(|id| *id == target) => {
			(sibling_ids.to_vec(), Some(group_id))
		}
		_ => (vec![target], None),
	}
}

/// Whether an event config names any of `ids` (a reward's `cosmetic_id`, a coupon's
/// `targets.cosmetics`) or `group` (a coupon's `targets.cosmetic_groups`).
fn config_references(value: &Value, ids: &[i32], group: Option<i32>) -> bool {
	let is_one_of = |value: &Value, wanted: &[i32]| {
		value
			.as_i64()
			.is_some_and(|n| wanted.iter().any(|id| i64::from(*id) == n))
	};
	let any_of = |value: &Value, wanted: &[i32]| {
		value
			.as_array()
			.is_some_and(|items| items.iter().any(|item| is_one_of(item, wanted)))
	};

	match value {
		Value::Object(map) => map.iter().any(|(key, value)| {
			let named = match key.as_str() {
				"cosmetic_id" => is_one_of(value, ids),
				"cosmetics" => any_of(value, ids),
				"cosmetic_groups" => any_of(value, group.as_slice()),
				_ => false,
			};
			named || config_references(value, ids, group)
		}),
		Value::Array(items) => items.iter().any(|item| config_references(item, ids, group)),
		_ => false,
	}
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::{config_references, doomed};

	#[test]
	fn deletes_only_the_variant_unless_last_or_whole_group() {
		assert_eq!(doomed(1, None, &[1], false), (vec![1], None));
		assert_eq!(doomed(1, Some(9), &[1, 2], false), (vec![1], None));
		assert_eq!(doomed(1, Some(9), &[1], false), (vec![1], Some(9)));
		assert_eq!(doomed(1, Some(9), &[1, 2], true), (vec![1, 2], Some(9)));
	}

	#[test]
	fn finds_cosmetics_in_event_configs() {
		let reward = json!({ "rewards": [{ "day": "2026-12-01", "reward": { "type": "cosmetic", "cosmetic_id": 5 } }] });
		assert!(config_references(&reward, &[5], None));
		assert!(!config_references(&reward, &[6], None));

		let coupon = json!({ "reward": { "type": "coupon", "targets": { "cosmetics": [7], "cosmetic_groups": [9] } } });
		assert!(config_references(&coupon, &[7], None));
		assert!(config_references(&coupon, &[1], Some(9)));
		assert!(!config_references(&coupon, &[1], None));
	}
}
