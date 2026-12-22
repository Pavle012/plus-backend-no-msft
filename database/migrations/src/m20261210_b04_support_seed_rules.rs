use sea_orm_migration::{
	prelude::*,
	sea_orm::{DbBackend, Statement}
};

#[derive(DeriveMigrationName)]
pub struct Migration;

struct MacroSeed {
	name: &'static str,
	category: Option<&'static str>,
	triage: bool,
	body: &'static str,
	actions: &'static str
}

struct RuleSeed {
	name: &'static str,
	matcher: &'static str,
	set: Option<&'static str>,
	macro_name: Option<&'static str>,
	auto_reply: bool
}

const NONE: &str = "{}";
const UNSUPPORTED: &str = r#"{"status":"resolved","resolution":"unsupported"}"#;

const fn plain(
	name: &'static str,
	category: Option<&'static str>,
	body: &'static str
) -> MacroSeed {
	MacroSeed {
		name,
		category,
		triage: false,
		body,
		actions: NONE
	}
}

const fn policy(name: &'static str, body: &'static str) -> MacroSeed {
	MacroSeed {
		name,
		category: None,
		triage: false,
		body,
		actions: UNSUPPORTED
	}
}

const fn suggest(
	name: &'static str,
	matcher: &'static str,
	set: Option<&'static str>,
	macro_name: Option<&'static str>
) -> RuleSeed {
	RuleSeed {
		name,
		matcher,
		set,
		macro_name,
		auto_reply: false
	}
}

const fn conflict(
	name: &'static str,
	matcher: &'static str,
	set: Option<&'static str>,
	macro_name: &'static str
) -> RuleSeed {
	RuleSeed {
		name,
		matcher,
		set,
		macro_name: Some(macro_name),
		auto_reply: true
	}
}

const MACROS: &[MacroSeed] = &[
	MacroSeed {
		name: "Send latest.log",
		category: None,
		triage: true,
		body: "Could you send us your latest.log? It shows what the game was doing when \
		       things went wrong.",
		actions: r#"{"requests":["latest_log"]}"#
	},
	MacroSeed {
		name: "Spark profile",
		category: Some("performance"),
		triage: true,
		body: "Could you record a spark profile while the game is lagging? It shows us \
		       what's using your CPU.",
		actions: r#"{"requests":["spark_profile"]}"#
	},
	MacroSeed {
		name: "FPS comparison",
		category: Some("performance"),
		triage: true,
		body: "To compare fairly, stand in the same spot in both clients with F3 open, \
		       vsync off and the FPS limit set to unlimited. Send a screenshot from \
		       each one, and a spark profile from each if you can.",
		actions: r#"{"requests":["spark_profile","screenshot"]}"#
	},
	plain(
		"Disable your own mods",
		None,
		"Can you turn off the mods you added yourself and try again? You can do that \
		 from your instance's mods tab in the launcher. If the problem goes away, turn \
		 them back on a few at a time to find the one causing it."
	),
	MacroSeed {
		name: "Crash report location",
		category: Some("crash"),
		triage: false,
		body: "Could you send us the newest crash report? It tells us what crashed.",
		actions: r#"{"requests":["crash_report"]}"#
	},
	MacroSeed {
		name: "hs_err location",
		category: Some("crash"),
		triage: false,
		body: "This crash happened inside Java itself, so it left an `hs_err_pid` file. \
		       Could you send us the newest one?",
		actions: r#"{"requests":["hs_err"]}"#
	},
	MacroSeed {
		name: "Launcher logs",
		category: None,
		triage: false,
		body: "Could you send us the launcher's newest log file? In the launcher, \
		       Ctrl+Shift+O opens the logs folder.",
		actions: r#"{"requests":["launcher_log"]}"#
	},
	plain(
		"Restart the launcher, the fix is out",
		None,
		"A fix for this is out now. Restart the launcher to get it, and let us know if \
		 it still happens."
	),
	plain(
		"Sorry for the wait",
		None,
		"Sorry for the wait on this one. Is it still happening?"
	),
	plain(
		"Discord link / Advent calendar",
		None,
		"Advent calendar rewards need your Discord account linked. Open the social menu \
		 in game, go to your profile and link your Discord there."
	),
	plain(
		"Promo codes",
		Some("cosmetics_store"),
		"Promo codes go in at checkout. Add the item to your cart and you'll see a box \
		 for the code before you pay."
	),
	plain(
		"Launcher blank window",
		None,
		"If the launcher opens to a blank window, set the environment variable \
		 `FREYA_RENDERER` to `vulkan` and start it again. If that doesn't help, try \
		 `software` instead. On a laptop, also make sure the launcher runs on your \
		 dedicated graphics card."
	),
	plain(
		"Use OpenGL for shaders, Iris, Voxy",
		Some("performance"),
		"Shaders, Iris and Voxy need OpenGL. Switch Polydium's renderer to OpenGL and \
		 restart the game."
	),
	plain(
		"Opera download fails",
		None,
		"Opera often breaks the launcher download. Please download it with another \
		 browser, like Chrome, Firefox or Edge."
	),
	plain(
		"Smart App Control blocks PolyPlus",
		None,
		"Windows Smart App Control is blocking PolyPlus. To turn it off, open Windows \
		 Security, go to App & browser control, then Smart App Control settings. \
		 Windows won't let you turn it back on without resetting your PC, so only do \
		 this if you're fine with that."
	),
	plain(
		"Allocate 4 GB",
		Some("performance"),
		"Please give the game at least 4 GB of memory. Open your instance's settings in \
		 the launcher and set the memory to 4096 MB, then start the game again."
	),
	plain(
		"Compact object headers on Java 21",
		Some("crash"),
		"Your Java arguments include `-XX:+UseCompactObjectHeaders`, which Java 21 \
		 doesn't support. Remove it from your instance's Java arguments and launch \
		 again."
	),
	plain(
		"Forge end of life",
		None,
		"We don't update our Forge mods anymore. OneClient has the current versions of \
		 our mods, so please switch to it."
	),
	policy(
		"Unsupported: mobile launchers",
		"We can't support our mods on mobile launchers like Pojav, Zalith or Amethyst. \
		 They change too much about how the game runs for us to fix problems there."
	),
	policy(
		"Unsupported: VulkanMod with Polydium",
		"VulkanMod doesn't work alongside Polydium, and we can't support that setup. \
		 Polydium already gives you a Vulkan renderer, so you can remove VulkanMod and \
		 keep the speed-up."
	),
	policy(
		"Unsupported: cheat clients",
		"We can't help with setups that include a cheat client."
	),
	policy(
		"Unsupported: cracked launchers",
		"We can only support bought copies of Minecraft, so cracked and offline \
		 launchers like TLauncher aren't supported. Some of them have shipped unwanted \
		 software too, so we'd suggest removing them and running a virus scan."
	),
	policy(
		"Unsupported: other clients",
		"We can only help with our mods on OneClient or a normal Fabric setup. For \
		 problems with another client, please contact that client's support."
	),
	plain(
		"Partnership criteria",
		Some("partnership"),
		"Thanks for reaching out! We look at partnership requests one by one. Send us \
		 your channel or community, roughly how big your audience is and what you have \
		 in mind, and we'll get back to you."
	),
	plain(
		"Suggestions go to #suggestions",
		Some("feature_request"),
		"Thanks for the idea! Please post it in #suggestions on our Discord so other \
		 players can vote on it."
	),
	plain(
		"Don't ping staff",
		None,
		"Please don't ping staff. Your ticket is in the queue and someone will answer \
		 here."
	),
	plain(
		"Known conflict: Sodium version mismatch",
		Some("crash"),
		"Your Sodium version doesn't match what Iris or another mod needs, so the game \
		 can't start. Remove the copies of Sodium and Iris you added yourself so \
		 OneClient's versions are used, or update both to versions made for each other."
	),
	plain(
		"Known conflict: Voxy",
		Some("crash"),
		"Voxy doesn't work with Polydium's Vulkan renderer. Remove Voxy, or switch \
		 Polydium's renderer to OpenGL, then try again."
	),
	plain(
		"Known conflict: Simple Nicknames",
		Some("crash"),
		"Simple Nicknames clashes with our mods and is most likely behind this. Remove \
		 Simple Nicknames and try again."
	),
	plain(
		"Known conflict: Krypton",
		Some("crash"),
		"Krypton clashes with our mods and is most likely behind this. Remove Krypton \
		 and try again."
	),
	plain(
		"Known conflict: Noisium",
		Some("crash"),
		"Noisium clashes with Fast Noise, which OneClient already includes. Remove \
		 Noisium and try again."
	),
	plain(
		"Known conflict: Vitrail",
		Some("crash"),
		"Vitrail doesn't work with Polydium's Vulkan renderer. Remove Vitrail, or \
		 switch Polydium's renderer to OpenGL, then try again."
	),
	plain(
		"Known conflict: Kind's Crystal Optimizer",
		Some("crash"),
		"Kind's Crystal Optimizer is most likely behind this crash. Remove it and try \
		 again."
	)
];

const RULES: &[RuleSeed] = &[
	suggest(
		"FPS and lag",
		r#"{"keywords":["fps","lag","stutter","lunar","badlion"]}"#,
		None,
		Some("FPS comparison")
	),
	suggest(
		"Opera download",
		r#"{"keywords":["opera"]}"#,
		None,
		Some("Opera download fails")
	),
	suggest(
		"Mobile launchers",
		r#"{"keywords":["pojav","zalith","amethyst","mobile"]}"#,
		None,
		Some("Unsupported: mobile launchers")
	),
	suggest(
		"Cracked launchers",
		r#"{"keywords":["cracked","offline account","tlauncher"]}"#,
		None,
		Some("Unsupported: cracked launchers")
	),
	suggest(
		"Partnerships",
		r#"{"keywords":["partner","partnership","sponsor","youtuber"]}"#,
		None,
		Some("Partnership criteria")
	),
	suggest(
		"Discord link and advent calendar",
		r#"{"keywords":["advent","calendar","link discord"]}"#,
		None,
		Some("Discord link / Advent calendar")
	),
	suggest(
		"Data loss",
		r#"{"keywords":["world deleted","lost my world","worlds gone"]}"#,
		Some(r#"{"priority":1,"tags":["data_loss"]}"#),
		None
	),
	suggest(
		"Account security",
		r#"{"keywords":["hacked","stolen account"]}"#,
		Some(r#"{"priority":1,"tags":["account_security"]}"#),
		None
	),
	suggest(
		"Java download checksum",
		r#"{"log_signatures":["has SHA-1 .* expected SHA-256"]}"#,
		Some(r#"{"tags":["java_download"]}"#),
		None
	),
	suggest(
		"Smart App Control",
		r#"{"log_signatures":["(?i)plusrenderer is not available"]}"#,
		None,
		Some("Smart App Control blocks PolyPlus")
	),
	suggest(
		"Native crash",
		r#"{"log_signatures":["(?i)igvk64\\.dll","EXCEPTION_ACCESS_VIOLATION"]}"#,
		None,
		Some("hs_err location")
	),
	suggest(
		"Compact object headers on Java 21",
		r#"{"log_signatures":["Unrecognized VM option '[+-]?UseCompactObjectHeaders'"]}"#,
		None,
		Some("Compact object headers on Java 21")
	),
	suggest(
		"TLauncher",
		r#"{"log_signatures":["(?i)tlauncher"]}"#,
		None,
		Some("Unsupported: cracked launchers")
	),
	suggest(
		"VulkanMod with Polydium",
		r#"{"log_mods":["vulkanmod","polydium"]}"#,
		None,
		Some("Unsupported: VulkanMod with Polydium")
	),
	suggest(
		"Forge",
		r#"{"log_signatures":["MinecraftForge v\\d","net\\.minecraftforge\\.fml"]}"#,
		None,
		Some("Forge end of life")
	),
	suggest(
		"Known conflict: Sodium version mismatch",
		concat!(
			r#"{"#,
			r#""categories":["crash","bug","performance"],"#,
			r#""log_mods":["sodium"],"#,
			r#""log_signatures":["(?i)\\brequires\\b.*\\bof (?:mod )?(?:'sodium'|sodium\\b)","(?i)replace mod 'sodium'"]"#,
			r#"}"#
		),
		None,
		Some("Known conflict: Sodium version mismatch")
	),
	suggest(
		"Known conflict: Voxy",
		concat!(
			r#"{"#,
			r#""categories":["crash","bug","performance"],"#,
			r#""log_mods":["voxy"]}"#
		),
		None,
		Some("Known conflict: Voxy")
	),
	conflict(
		"Known conflict: Simple Nicknames",
		concat!(
			r#"{"#,
			r#""categories":["crash","bug","performance"],"#,
			r#""log_mods":["simplenicknames"]}"#
		),
		Some(
			r#"{"resolution":"third_party_mod","resolution_detail":"Simple Nicknames"}"#
		),
		"Known conflict: Simple Nicknames"
	),
	suggest(
		"Known conflict: Krypton",
		concat!(
			r#"{"#,
			r#""categories":["crash","bug","performance"],"#,
			r#""log_mods":["krypton"]}"#
		),
		None,
		Some("Known conflict: Krypton")
	),
	conflict(
		"Known conflict: Noisium",
		concat!(
			r#"{"#,
			r#""categories":["crash","bug","performance"],"#,
			r#""log_mods":["noisium"]}"#
		),
		Some(r#"{"resolution":"third_party_mod","resolution_detail":"Noisium"}"#),
		"Known conflict: Noisium"
	),
	suggest(
		"Known conflict: Vitrail",
		concat!(
			r#"{"#,
			r#""categories":["crash","bug","performance"],"#,
			r#""log_mods":["vitrail"]}"#
		),
		None,
		Some("Known conflict: Vitrail")
	),
	suggest(
		"Known conflict: Kind's Crystal Optimizer",
		concat!(
			r#"{"#,
			r#""categories":["crash","bug","performance"],"#,
			r#""log_mods":["kindscrystaloptimizer"]}"#
		),
		None,
		Some("Known conflict: Kind's Crystal Optimizer")
	)
];

const INSERT_MACRO: &str = "INSERT INTO support_macros (id, name, body, category, \
                            actions, triage) SELECT gen_random_uuid(), $1, $2, $3, \
                            $4::jsonb, $5 WHERE NOT EXISTS (SELECT 1 FROM \
                            support_macros WHERE name = $1)";

const INSERT_RULE: &str = "INSERT INTO support_rules (id, name, match, set, macro_id, \
                           mode) SELECT gen_random_uuid(), $1, $2::jsonb, $3::jsonb, \
                           (SELECT m.id FROM support_macros m WHERE m.name = $4 ORDER \
                           BY m.updated_at LIMIT 1), $5::support_rule_mode WHERE NOT \
                           EXISTS (SELECT 1 FROM support_rules WHERE name = $1)";

const DELETE_RULE: &str =
	"DELETE FROM support_rules WHERE name = $1 AND hits = 0 AND accepted = 0";

const DELETE_MACRO: &str = "DELETE FROM support_macros m WHERE m.name = $1 AND m.uses = \
                            0 AND NOT EXISTS (SELECT 1 FROM support_rules r WHERE \
                            r.macro_id = m.id)";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		let db = manager.get_connection();
		for seed in MACROS {
			db.execute(Statement::from_sql_and_values(
				DbBackend::Postgres,
				INSERT_MACRO,
				[
					seed.name.into(),
					seed.body.into(),
					seed.category.into(),
					seed.actions.into(),
					seed.triage.into()
				]
			))
			.await?;
		}
		for seed in RULES {
			let mode = if seed.auto_reply {
				"auto_reply"
			} else {
				"suggest"
			};
			db.execute(Statement::from_sql_and_values(
				DbBackend::Postgres,
				INSERT_RULE,
				[
					seed.name.into(),
					seed.matcher.into(),
					seed.set.into(),
					seed.macro_name.into(),
					mode.into()
				]
			))
			.await?;
		}
		Ok(())
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		let db = manager.get_connection();
		for seed in RULES {
			db.execute(Statement::from_sql_and_values(
				DbBackend::Postgres,
				DELETE_RULE,
				[seed.name.into()]
			))
			.await?;
		}
		for seed in MACROS {
			db.execute(Statement::from_sql_and_values(
				DbBackend::Postgres,
				DELETE_MACRO,
				[seed.name.into()]
			))
			.await?;
		}
		Ok(())
	}
}
