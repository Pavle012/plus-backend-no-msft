use sea_orm_migration::{
	prelude::*,
	sea_orm::{DbBackend, Statement, Value}
};

#[derive(DeriveMigrationName)]
pub struct Migration;

struct Seed {
	slug: &'static str,
	name: &'static str,
	github_repo: Option<&'static str>,
	release_source: &'static str,
	release_ref: Option<&'static str>,
	in_oneclient_bundles: bool,
	mod_ids: &'static [&'static str],
	keywords: &'static [&'static str]
}

const fn modrinth(
	slug: &'static str,
	name: &'static str,
	repo: &'static str,
	modrinth_id: &'static str,
	mod_ids: &'static [&'static str],
	keywords: &'static [&'static str]
) -> Seed {
	Seed {
		slug,
		name,
		github_repo: Some(repo),
		release_source: "modrinth",
		release_ref: Some(modrinth_id),
		in_oneclient_bundles: false,
		mod_ids,
		keywords
	}
}

const fn area(
	slug: &'static str,
	name: &'static str,
	keywords: &'static [&'static str]
) -> Seed {
	Seed {
		slug,
		name,
		github_repo: None,
		release_source: "none",
		release_ref: None,
		in_oneclient_bundles: false,
		mod_ids: &[],
		keywords
	}
}

const fn bundled(seed: Seed) -> Seed {
	Seed {
		in_oneclient_bundles: true,
		..seed
	}
}

const SEEDS: &[Seed] = &[
	Seed {
		slug: "oneclient-launcher",
		name: "OneClient launcher",
		github_repo: Some("Polyfrost/OneLauncher"),
		release_source: "github_releases",
		release_ref: Some("Polyfrost/OneLauncher"),
		in_oneclient_bundles: false,
		mod_ids: &[],
		keywords: &["launcher", "onelauncher"]
	},
	bundled(modrinth(
		"polyplus",
		"PolyPlus",
		"Polyfrost/PolyPlus",
		"Iw9mZi4a",
		&["polyplus"],
		&["polyplus"]
	)),
	Seed {
		slug: "polyplus-services",
		name: "PolyPlus services",
		github_repo: None,
		release_source: "self",
		release_ref: None,
		in_oneclient_bundles: false,
		mod_ids: &[],
		keywords: &["friends list", "social tab"]
	},
	bundled(modrinth(
		"polydium",
		"Polydium",
		"Polyfrost/Polydium",
		"hbSfT032",
		&["polydium"],
		&["polydium", "vulkan"]
	)),
	bundled(modrinth(
		"oneconfig",
		"OneConfig",
		"Polyfrost/OneConfig",
		"oneconfig",
		&["oneconfig"],
		&["oneconfig"]
	)),
	modrinth(
		"polycompose",
		"PolyCompose",
		"Polyfrost/PolyCompose",
		"eHe8QhtD",
		&["polycompose"],
		&["polycompose"]
	),
	modrinth(
		"vanillahud",
		"VanillaHUD",
		"Polyfrost/VanillaHUD",
		"pWXJaKrX",
		&["vanillahud"],
		&["vanillahud"]
	),
	modrinth(
		"evergreenhud",
		"EvergreenHUD",
		"Polyfrost/EvergreenHUD",
		"1yIQcc2b",
		&["evergreenhud"],
		&["evergreenhud"]
	),
	modrinth(
		"overflowanimations",
		"OverflowAnimations",
		"Polyfrost/OverflowAnimationsV2",
		"4Hfmgaef",
		&["overflowanimations"],
		&["overflowanimations", "overflow animations"]
	),
	Seed {
		slug: "argentum",
		name: "Argentum",
		github_repo: Some("Polyfrost/Argentum"),
		release_source: "none",
		release_ref: None,
		in_oneclient_bundles: false,
		mod_ids: &["argentum"],
		keywords: &["argentum"]
	},
	Seed {
		slug: "pylon",
		name: "Pylon",
		github_repo: Some("Polyfrost/pylon"),
		release_source: "none",
		release_ref: None,
		in_oneclient_bundles: false,
		mod_ids: &["pylon"],
		keywords: &[]
	},
	Seed {
		slug: "forgecompat",
		name: "ForgeCompat",
		github_repo: None,
		release_source: "none",
		release_ref: None,
		in_oneclient_bundles: false,
		mod_ids: &["forgecompat"],
		keywords: &["forgecompat"]
	},
	Seed {
		slug: "gnetum",
		name: "Gnetum",
		github_repo: None,
		release_source: "none",
		release_ref: None,
		in_oneclient_bundles: false,
		mod_ids: &["gnetum"],
		keywords: &["gnetum"]
	},
	modrinth(
		"polyblur",
		"PolyBlur",
		"Polyfrost/PolyBlur",
		"xT45UG5o",
		&["polyblur"],
		&["polyblur"]
	),
	modrinth(
		"polyhitbox",
		"PolyHitbox",
		"Polyfrost/PolyHitbox",
		"Mptc0jo6",
		&["polyhitbox"],
		&["polyhitbox"]
	),
	modrinth(
		"polycrosshair",
		"PolyCrosshair",
		"Polyfrost/PolyCrosshair",
		"obfJASPU",
		&["polycrosshair"],
		&["polycrosshair"]
	),
	modrinth(
		"chatting",
		"Chatting",
		"Polyfrost/Chatting",
		"8pJYUDNi",
		&["chatting"],
		&[]
	),
	modrinth(
		"crashpatch",
		"CrashPatch",
		"Polyfrost/CrashPatch",
		"nZ3E8WQz",
		&["crashpatch"],
		&["crashpatch"]
	),
	modrinth(
		"behindyou",
		"BehindYou",
		"Polyfrost/BehindYouV3",
		"sAFPANmp",
		&["behindyouv3"],
		&["behindyou"]
	),
	modrinth(
		"chattweaks",
		"ChatTweaks",
		"Polyfrost/ChatTweaks",
		"8LNT47ZH",
		&["chattweaks"],
		&["chattweaks"]
	),
	modrinth(
		"colorsaturation",
		"ColorSaturation",
		"Polyfrost/ColorSaturation",
		"fLNnSWgM",
		&["colorsaturation"],
		&["colorsaturation"]
	),
	modrinth(
		"damagetint",
		"DamageTint",
		"Polyfrost/DamageTint",
		"6zatK8W5",
		&["damagetint"],
		&["damagetint"]
	),
	modrinth(
		"glintcolorizer",
		"GlintColorizer",
		"Polyfrost/GlintColorizer",
		"SevsTfWN",
		&["glintcolorizer"],
		&["glintcolorizer"]
	),
	modrinth(
		"hytils-reborn",
		"Hytils Reborn",
		"Polyfrost/Hytils-Reborn",
		"nF6YaBfO",
		&["hytils-reborn"],
		&["hytils"]
	),
	modrinth(
		"overflowparticles",
		"OverflowParticles",
		"Polyfrost/OverflowParticles",
		"61g97TVF",
		&["overflowparticles"],
		&["overflowparticles"]
	),
	modrinth(
		"polyfullbright",
		"PolyFullBright",
		"Polyfrost/PolyFullBright",
		"p6m1u5Bu",
		&["fullbright"],
		&["polyfullbright"]
	),
	modrinth(
		"polynametag",
		"PolyNametag",
		"Polyfrost/PolyNametag",
		"HK3p7LMj",
		&["polynametag"],
		&["polynametag"]
	),
	modrinth(
		"polysprint",
		"PolySprint",
		"Polyfrost/PolySprint",
		"i9xRThb3",
		&["polysprint"],
		&["polysprint"]
	),
	modrinth(
		"polytime",
		"PolyTime",
		"Polyfrost/PolyTime",
		"m3kNp1iP",
		&["polytime"],
		&["polytime"]
	),
	modrinth(
		"polyweather",
		"PolyWeather",
		"Polyfrost/PolyWeather",
		"r8Cr8YRg",
		&["polyweather"],
		&["polyweather"]
	),
	modrinth(
		"redaction",
		"REDACTION",
		"Polyfrost/REDACTION",
		"Gapz72zt",
		&["redaction"],
		&[]
	),
	modrinth(
		"soundtweaks",
		"SoundTweaks",
		"Polyfrost/SoundTweaks",
		"7hJZhArg",
		&["soundtweaks"],
		&["soundtweaks"]
	),
	Seed {
		slug: "oneclient-bundles",
		name: "OneClient bundles",
		github_repo: Some("Polyfrost/DataStorageV2"),
		release_source: "oneclient_bundles",
		release_ref: None,
		in_oneclient_bundles: false,
		mod_ids: &[
			"hotwire",
			"ixeris",
			"sarcio",
			"celeritas",
			"polytone",
			"spatial_gui",
			"sodium",
			"iris",
			"cera",
			"gla"
		],
		keywords: &[
			"hotwire",
			"ixeris",
			"sarcio",
			"celeritas",
			"polytone",
			"spatial gui",
			"cera",
			"gla"
		]
	},
	area("third-party-mod", "Third-party mod", &[]),
	area("store-cosmetics", "Store and cosmetics", &[
		"cosmetic",
		"cosmetics",
		"store",
		"refund",
		"promo code"
	]),
	area("minecraft-account", "Minecraft/Microsoft account", &[
		"microsoft account",
		"minecraft account",
		"xbox"
	]),
	area("hardware-drivers", "Hardware and drivers", &[
		"driver",
		"drivers",
		"graphics card"
	]),
	area("network-region", "Network and region", &[
		"vpn", "region", "dns", "warp"
	]),
	area("unsupported-setup", "Unsupported setup", &[
		"pojav",
		"zalith",
		"cracked",
		"tlauncher",
		"mobile"
	])
];

const INSERT: &str =
	"INSERT INTO support_projects (id, slug, name, github_repo, release_source, \
	 release_ref, in_oneclient_bundles, mod_ids, keywords) VALUES (gen_random_uuid(), \
	 $1, $2, $3, $4, $5, $6, COALESCE(string_to_array(NULLIF($7, ''), ','), '{}'), \
	 COALESCE(string_to_array(NULLIF($8, ''), ','), '{}')) ON CONFLICT (slug) DO NOTHING";

const DELETE: &str = "DELETE FROM support_projects p WHERE p.slug = $1 AND NOT EXISTS \
                      (SELECT 1 FROM support_test_builds b WHERE b.project_id = p.id) \
                      AND NOT EXISTS (SELECT 1 FROM support_release_watches w WHERE \
                      w.project_id = p.id) AND NOT EXISTS (SELECT 1 FROM \
                      support_tickets t WHERE p.id = ANY(t.project_ids)) AND NOT EXISTS \
                      (SELECT 1 FROM support_incidents i WHERE i.project_id = p.id) AND \
                      NOT EXISTS (SELECT 1 FROM support_release_notes n WHERE \
                      n.project_id = p.id) AND NOT EXISTS (SELECT 1 FROM support_issues s \
                      WHERE s.project_id = p.id) AND NOT EXISTS (SELECT 1 FROM \
                      support_needs_you y WHERE y.project_id = p.id)";

fn strings(items: &[&str]) -> Value { Value::from(items.join(",")) }

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		let db = manager.get_connection();
		for seed in SEEDS {
			db.execute(Statement::from_sql_and_values(
				DbBackend::Postgres,
				INSERT,
				[
					seed.slug.into(),
					seed.name.into(),
					seed.github_repo.into(),
					seed.release_source.into(),
					seed.release_ref.into(),
					seed.in_oneclient_bundles.into(),
					strings(seed.mod_ids),
					strings(seed.keywords)
				]
			))
			.await?;
		}
		Ok(())
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		let db = manager.get_connection();
		for seed in SEEDS {
			db.execute(Statement::from_sql_and_values(
				DbBackend::Postgres,
				DELETE,
				[seed.slug.into()]
			))
			.await?;
		}
		Ok(())
	}
}
