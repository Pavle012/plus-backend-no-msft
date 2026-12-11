use rmcp::model::JsonObject;
use serde_json::Value;

use super::{Confirm, ToolSpec, Upload};
use crate::api::{
	mcp::{registry::BODY, untrusted::Source},
	v0::cosmetics::limits::{
		CREATE_BODY_LIMIT,
		REPLACE_ASSET_BODY_LIMIT,
		SET_COVER_BODY_LIMIT,
		SET_EFFECT_BODY_LIMIT
	}
};

type Fields = &'static [(&'static str, Source)];

const CATALOG: Fields = &[
	("name", Source::Catalog),
	("description", Source::Catalog),
	("display_name", Source::Catalog)
];

const DEFAULT_BODY_LIMIT: usize = 2 * 1024 * 1024;

pub(super) const TOOLS: &[ToolSpec] = &[
	tool("listCosmetics", CATALOG),
	upload("createCosmetic", &["file", "cover"], CREATE_BODY_LIMIT),
	ToolSpec {
		op: "updateCosmetic",
		confirm: Some(Confirm {
			prompt: "Disable this cosmetic? It leaves the store and the client. Owners \
			         keep it.",
			when: Some(disabling)
		}),
		untrusted: &[],
		upload: None,
		chat: None
	},
	tool("updateCosmeticVariant", &[]),
	upload("replaceCosmeticAsset", &["file"], REPLACE_ASSET_BODY_LIMIT),
	confirmed(
		"deleteCosmetic",
		"Delete this cosmetic? With permanent set, it can't be undone and players who \
		 own it lose it."
	),
	tool("renderCosmeticCover", &[]),
	upload("setCosmeticCover", &["file"], SET_COVER_BODY_LIMIT),
	tool("refreshAssetCache", &[]),
	tool("refreshAsset", &[]),
	tool("listCosmeticSets", CATALOG),
	tool("createCosmeticSet", CATALOG),
	tool("updateCosmeticSet", CATALOG),
	confirmed(
		"deleteCosmeticSet",
		"Delete this set? This also wipes every player's discovery of this set."
	),
	tool("adminPreviewBonuses", &[]),
	upload("uploadCosmeticSetEffect", &["file"], SET_EFFECT_BODY_LIMIT),
	upload("createBundle", &["file"], DEFAULT_BODY_LIMIT),
	tool("updateBundle", &[]),
	confirmed(
		"deleteBundle",
		"Delete this bundle? Nobody can buy it after this. Players who bought it keep \
		 its cosmetics."
	),
	tool("listTags", CATALOG),
	tool("createTag", CATALOG),
	tool("applyTag", &[]),
	tool("removeTag", &[]),
	tool("listCollections", CATALOG),
	upload("createCollection", &["file"], DEFAULT_BODY_LIMIT),
	upload("editCollection", &["file"], DEFAULT_BODY_LIMIT),
	confirmed(
		"deleteCollection",
		"Delete this collection? Its products stay, just outside any collection."
	)
];

fn disabling(arguments: &JsonObject) -> bool {
	arguments
		.get(BODY)
		.and_then(|body| body.get("enabled"))
		.and_then(Value::as_bool)
		== Some(false)
}

const fn tool(op: &'static str, untrusted: Fields) -> ToolSpec {
	ToolSpec {
		op,
		confirm: None,
		untrusted,
		upload: None,
		chat: None
	}
}

const fn confirmed(op: &'static str, prompt: &'static str) -> ToolSpec {
	ToolSpec {
		op,
		confirm: Some(Confirm { prompt, when: None }),
		untrusted: &[],
		upload: None,
		chat: None
	}
}

const fn upload(
	op: &'static str,
	files: &'static [&'static str],
	cap: usize
) -> ToolSpec {
	ToolSpec {
		op,
		confirm: None,
		untrusted: CATALOG,
		upload: Some(Upload { files, cap }),
		chat: None
	}
}

#[cfg(test)]
mod tests {
	use std::collections::BTreeSet;

	use aide::{axum::ApiRouter, openapi::OpenApi};
	use serde_json::{Value, json};

	use super::{super::largest_cap, CREATE_BODY_LIMIT, TOOLS, disabling};
	use crate::api::{
		mcp::registry::{BODY, CONFIRM_FIELD, Gate, Registry, tool_name},
		permissions::perm,
		v0,
		v1
	};

	struct Expected {
		op: &'static str,
		gate: Gate,
		params: &'static [&'static str],
		body: bool,
		confirm: bool,
		required_confirm: bool,
		form: &'static [&'static str]
	}

	const MANAGE: Gate = Gate::All(perm::MANAGE_COSMETICS);

	const fn read(op: &'static str, params: &'static [&'static str]) -> Expected {
		Expected {
			op,
			gate: Gate::Signed,
			params,
			body: false,
			confirm: false,
			required_confirm: false,
			form: &[]
		}
	}

	const fn manage(
		op: &'static str,
		params: &'static [&'static str],
		body: bool,
		confirm: bool
	) -> Expected {
		Expected {
			op,
			gate: MANAGE,
			params,
			body,
			confirm,
			required_confirm: confirm,
			form: &[]
		}
	}

	const fn form(
		op: &'static str,
		params: &'static [&'static str],
		form: &'static [&'static str]
	) -> Expected {
		Expected {
			op,
			gate: MANAGE,
			params,
			body: true,
			confirm: false,
			required_confirm: false,
			form
		}
	}

	const EXPECTED: &[Expected] = &[
		read("listCosmetics", &["type", "sort_by", "sort"]),
		form("createCosmetic", &[], &[
			"type",
			"name",
			"description",
			"collection",
			"base_price",
			"slots",
			"group",
			"variant_name",
			"asset_from",
			"enabled"
		]),
		Expected {
			op: "updateCosmetic",
			gate: MANAGE,
			params: &[],
			body: true,
			confirm: true,
			required_confirm: false,
			form: &[]
		},
		manage("updateCosmeticVariant", &[], true, false),
		form("replaceCosmeticAsset", &[], &["cosmetic_id", "skip_player"]),
		manage("deleteCosmetic", &[], true, true),
		manage("renderCosmeticCover", &[], true, false),
		form("setCosmeticCover", &[], &["cosmetic_id", "clear_preview"]),
		manage("refreshAssetCache", &[], false, false),
		manage("refreshAsset", &["id"], false, false),
		Expected {
			gate: MANAGE,
			..read("listCosmeticSets", &[])
		},
		manage("createCosmeticSet", &[], true, false),
		manage("updateCosmeticSet", &[], true, false),
		manage("deleteCosmeticSet", &[], true, true),
		manage("adminPreviewBonuses", &[], true, false),
		form("uploadCosmeticSetEffect", &[], &["set_id"]),
		form("createBundle", &[], &[
			"name",
			"description",
			"collection",
			"base_price",
			"cosmetic_id"
		]),
		manage("updateBundle", &[], true, false),
		manage("deleteBundle", &[], true, true),
		read("listTags", &[]),
		manage("createTag", &[], true, false),
		manage("applyTag", &[], true, false),
		manage("removeTag", &[], true, false),
		read("listCollections", &[]),
		form("createCollection", &[], &["name", "description"]),
		form("editCollection", &["id"], &["name", "description"]),
		manage("deleteCollection", &["id"], false, true)
	];

	async fn registry() -> Registry {
		let mut v0_docs = OpenApi::default();
		let _ = v0::setup_router().await.finish_api(&mut v0_docs);
		let mut v1_docs = OpenApi::default();
		let _ = ApiRouter::new()
			.nest("/v1", v1::setup_router().await)
			.finish_api(&mut v1_docs);
		Registry::from_docs(&[&v0_docs, &v1_docs])
	}

	fn names(value: &Value) -> Vec<&str> {
		value
			.as_array()
			.map(|names| names.iter().filter_map(Value::as_str).collect())
			.unwrap_or_default()
	}

	fn resolve<'a>(schema: &'a Value, root: &'a Value) -> &'a Value {
		match schema
			.get("$ref")
			.and_then(Value::as_str)
			.and_then(|reference| reference.strip_prefix("#/$defs/"))
		{
			Some(name) => &root["$defs"][name],
			None => schema
		}
	}

	#[tokio::test]
	async fn catalog_tools_reach_their_routes() {
		let registry = registry().await;
		assert_eq!(TOOLS.len(), EXPECTED.len());

		for expected in EXPECTED {
			let op = expected.op;
			let spec = TOOLS
				.iter()
				.find(|spec| spec.op == op)
				.unwrap_or_else(|| panic!("{op} has no tool spec"));
			let entry = registry
				.get(&tool_name(op))
				.unwrap_or_else(|| panic!("{op} is not in OpenAPI"));

			assert_eq!(entry.gate, expected.gate, "{op}");
			assert_eq!(entry.player_only, expected.gate == Gate::Signed, "{op}");
			assert_eq!(entry.body, expected.body, "{op}");
			assert_eq!(
				entry.confirm,
				spec.confirm.as_ref().map(|confirm| confirm.prompt),
				"{op}"
			);
			assert_eq!(entry.confirm.is_some(), expected.confirm, "{op}");
			let params: BTreeSet<&str> = entry
				.params
				.iter()
				.map(|param| param.name.as_str())
				.collect();
			assert_eq!(params, expected.params.iter().copied().collect(), "{op}");

			let schema = serde_json::to_value(entry.tool.input_schema.as_ref())
				.expect("schemas serialize");
			let required = names(&schema["required"]);
			for param in expected.params {
				assert!(
					schema["properties"].get(*param).is_some(),
					"{op} lacks {param}"
				);
			}
			assert_eq!(
				schema["properties"].get(BODY).is_some(),
				expected.body,
				"{op}"
			);
			assert_eq!(required.contains(&BODY), expected.body, "{op}");
			assert_eq!(
				schema["properties"].get(CONFIRM_FIELD).is_some(),
				expected.confirm,
				"{op}"
			);
			assert_eq!(
				required.contains(&CONFIRM_FIELD),
				expected.required_confirm,
				"{op}"
			);

			let Some(upload) = spec.upload.as_ref() else {
				assert!(expected.form.is_empty(), "{op} has no upload");
				continue;
			};
			assert!(upload.cap <= largest_cap(), "{op}");
			let body = resolve(&schema["properties"][BODY], &schema);
			let fields = &body["properties"];
			for file in upload.files {
				let field = &fields[*file];
				assert_eq!(field["type"], json!("object"), "{op} {file}");
				for key in ["file_name", "content_type", "base64"] {
					assert!(
						field["properties"].get(key).is_some(),
						"{op} {file} lacks {key}"
					);
				}
				assert_eq!(
					names(&field["required"]),
					["file_name", "base64"],
					"{op} {file}"
				);
			}
			for name in expected.form {
				assert!(fields.get(*name).is_some(), "{op} lacks the {name} field");
				assert!(
					fields[*name].get("base64").is_none()
						&& fields[*name]["properties"].get("base64").is_none(),
					"{op} {name}"
				);
			}
		}

		assert!(largest_cap() >= CREATE_BODY_LIMIT);

		let create = registry.get("create_cosmetic").expect("create_cosmetic");
		let schema = serde_json::to_value(create.tool.input_schema.as_ref())
			.expect("schemas serialize");
		let body = resolve(&schema["properties"][BODY], &schema);
		let required = names(&body["required"]);
		assert!(required.contains(&"type"));
		assert!(!required.contains(&"file"));
		assert!(!required.contains(&"cover"));
		assert!(!required.contains(&"slots"));
		assert_eq!(body["properties"]["slots"]["type"], json!("array"));
	}

	#[test]
	fn only_disabling_a_cosmetic_needs_confirm() {
		let arguments = |value: Value| value.as_object().cloned().expect("an object");

		assert!(disabling(&arguments(
			json!({"body": {"cosmetic_id": 4, "enabled": false}})
		)));
		assert!(!disabling(&arguments(
			json!({"body": {"cosmetic_id": 4, "enabled": true}})
		)));
		assert!(!disabling(&arguments(
			json!({"body": {"cosmetic_id": 4, "name": "Wings"}})
		)));
		assert!(!disabling(&arguments(json!({}))));
	}
}
