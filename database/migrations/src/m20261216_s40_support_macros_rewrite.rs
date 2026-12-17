use sea_orm_migration::{
	prelude::*,
	sea_orm::{DbBackend, Statement}
};

#[derive(DeriveMigrationName)]
pub struct Migration;

struct Macro {
	name: &'static str,
	category: Option<&'static str>,
	triage: bool,
	body: &'static str,
	actions: &'static str
}

struct Rule {
	name: &'static str,
	matcher: &'static str,
	set: Option<&'static str>,
	macro_key: Option<&'static str>,
	auto_reply: bool
}

const NONE: &str = "{}";
const UNSUPPORTED: &str = r#"{"status":"resolved","resolution":"unsupported"}"#;
const NOT_SUPPORT: &str = r#"{"status":"resolved","resolution":"not_support"}"#;
const ANSWERED: &str = r#"{"status":"resolved","resolution":"answered"}"#;

const fn plain(
	name: &'static str,
	category: Option<&'static str>,
	body: &'static str
) -> Macro {
	with(name, category, body, NONE)
}

const fn with(
	name: &'static str,
	category: Option<&'static str>,
	body: &'static str,
	actions: &'static str
) -> Macro {
	Macro {
		name,
		category,
		triage: false,
		body,
		actions
	}
}

const fn asks(
	name: &'static str,
	category: Option<&'static str>,
	body: &'static str,
	actions: &'static str
) -> Macro {
	Macro {
		name,
		category,
		triage: true,
		body,
		actions
	}
}

const fn policy(name: &'static str, body: &'static str) -> Macro {
	with(name, None, body, UNSUPPORTED)
}

const fn suggest(
	name: &'static str,
	matcher: &'static str,
	set: Option<&'static str>,
	macro_key: Option<&'static str>
) -> Rule {
	Rule {
		name,
		matcher,
		set,
		macro_key,
		auto_reply: false
	}
}

const fn auto(
	name: &'static str,
	matcher: &'static str,
	set: Option<&'static str>,
	macro_key: &'static str
) -> Rule {
	Rule {
		name,
		matcher,
		set,
		macro_key: Some(macro_key),
		auto_reply: true
	}
}

const REWRITES: &[(Macro, Macro)] = &[
	(
		asks(
			"Send latest.log",
			None,
			"Could you send us your latest.log? It shows what the game was doing when \
			 things went wrong.",
			r#"{"requests":["latest_log"]}"#
		),
		asks(
			"Send your latest.log",
			None,
			"Could you send your latest.log? It shows what the game was doing right \
			 before the problem.",
			r#"{"requests":["latest_log"]}"#
		)
	),
	(
		with(
			"Crash report location",
			Some("crash"),
			"Could you send us the newest crash report? It tells us what crashed.",
			r#"{"requests":["crash_report"]}"#
		),
		asks(
			"Send the crash report",
			Some("crash"),
			"Could you send the newest crash report? It shows what crashed and which \
			 mod was involved.",
			r#"{"requests":["crash_report"]}"#
		)
	),
	(
		with(
			"hs_err location",
			Some("crash"),
			"This crash happened inside Java itself, so it left an `hs_err_pid` file. \
			 Could you send us the newest one?",
			r#"{"requests":["hs_err"]}"#
		),
		asks(
			"Send the hs_err file",
			Some("crash"),
			"This crash happened inside Java itself, so it left a file whose name starts \
			 with hs_err_pid. Could you send the newest one?",
			r#"{"requests":["hs_err"]}"#
		)
	),
	(
		with(
			"Launcher logs",
			None,
			"Could you send us the launcher's newest log file? In the launcher, \
			 Ctrl+Shift+O opens the logs folder.",
			r#"{"requests":["launcher_log"]}"#
		),
		asks(
			"Send the launcher log",
			None,
			"Could you send the launcher's newest log file? In OneClient, Ctrl+Shift+O \
			 opens the logs folder (Cmd+Shift+O on a Mac).",
			r#"{"requests":["launcher_log"]}"#
		)
	),
	(
		asks(
			"Spark profile",
			Some("performance"),
			"Could you record a spark profile while the game is lagging? It shows us \
			 what's using your CPU.",
			r#"{"requests":["spark_profile"]}"#
		),
		asks(
			"Spark profile",
			Some("performance"),
			"To see what's slowing your game down, we need a short performance profile. \
			 While it records, play the way you normally do, somewhere the lag shows up.",
			r#"{"requests":["spark_profile"]}"#
		)
	),
	(
		asks(
			"FPS comparison",
			Some("performance"),
			"To compare fairly, stand in the same spot in both clients with F3 open, \
			 vsync off and the FPS limit set to unlimited. Send a screenshot from each \
			 one, and a spark profile from each if you can.",
			r#"{"requests":["spark_profile","screenshot"]}"#
		),
		asks(
			"Compare with another client",
			Some("performance"),
			"To compare fairly:\n1. Stand in the same spot in both clients, facing the \
			 same way, with F3 open.\n2. In both, turn off vsync and set Max Framerate to \
			 Unlimited.\n3. Turn off anything only one of them has on, like motion \
			 blur.\n4. Send a screenshot from each.\n\nA spark profile from each one \
			 helps too.",
			r#"{"requests":["spark_profile","screenshot"]}"#
		)
	),
	(
		plain(
			"Disable your own mods",
			None,
			"Can you turn off the mods you added yourself and try again? You can do that \
			 from your instance's mods tab in the launcher. If the problem goes away, \
			 turn them back on a few at a time to find the one causing it."
		),
		plain(
			"Turn off your own mods",
			None,
			"Mods you add yourself can clash with ours. Please turn them off and try \
			 again:\n{{os}}\n{{oneclient}}\nIn OneClient, open your instance's mods, go \
			 to the Local and Online tabs and turn off everything there.\n{{vanilla}}\nMove \
			 the mods you added yourself out of your mods folder.\n{{/os}}\nIf that fixes \
			 it, turn them back on a few at a time until the problem comes back. The last \
			 ones you turned on are the cause. Let us know which one it was."
		)
	),
	(
		plain(
			"Restart the launcher, the fix is out",
			None,
			"A fix for this is out now. Restart the launcher to get it, and let us know \
			 if it still happens."
		),
		plain(
			"Fix is out",
			None,
			"{{os}}\n{{oneclient}}\nA fix for this is out. Fully close OneClient and open \
			 it again to get it, then let us know if it still happens.\n{{vanilla}}\nA fix \
			 for this is out. Update the mod and restart the game, then let us know if it \
			 still happens.\n{{/os}}"
		)
	),
	(
		plain(
			"Sorry for the wait",
			None,
			"Sorry for the wait on this one. Is it still happening?"
		),
		plain(
			"Sorry for the wait",
			None,
			"Sorry for the slow reply, {{player}}. Is this still happening?"
		)
	),
	(
		plain(
			"Discord link / Advent calendar",
			None,
			"Advent calendar rewards need your Discord account linked. Open the social \
			 menu in game, go to your profile and link your Discord there."
		),
		with(
			"Link Discord",
			Some("account"),
			"To link Discord, open the account menu in the top right of the main menu and \
			 press Link next to Discord. It opens your browser to finish. Linking needs a \
			 Microsoft account, not an offline one.\n\nIf an Advent calendar door won't \
			 open yet, check when it opens. A new door unlocks every day.",
			ANSWERED
		)
	),
	(
		plain(
			"Promo codes",
			Some("cosmetics_store"),
			"Promo codes go in at checkout. Add the item to your cart and you'll see a \
			 box for the code before you pay."
		),
		with(
			"Promo codes",
			Some("cosmetics_store"),
			"Promo codes go in at checkout on the store: https://store.polyfrost.org. Add \
			 what you want to your cart, and you'll see a box for the code before you pay.",
			ANSWERED
		)
	),
	(
		plain(
			"Launcher blank window",
			None,
			"If the launcher opens to a blank window, set the environment variable \
			 `FREYA_RENDERER` to `vulkan` and start it again. If that doesn't help, try \
			 `software` instead. On a laptop, also make sure the launcher runs on your \
			 dedicated graphics card."
		),
		plain(
			"Launcher shows a blank window",
			None,
			"{{os}}\n{{windows}}\nLet's switch the launcher to a different renderer:\n1. \
			 Press Win+R, type cmd and press Enter.\n2. Run `setx FREYA_RENDERER \
			 vulkan`\n3. Fully close OneClient, including its tray icon, and open it \
			 again.\n\nIf it's still blank, do the same with `setx FREYA_RENDERER \
			 software`. On a laptop with two graphics cards, also set OneClient to the \
			 dedicated one in Windows Settings > System > Display > \
			 Graphics.\n{{macos}}\nCould you send a screenshot of the window and the \
			 newest file from `~/Library/Application Support/Polyfrost/OneClient/logs`? In \
			 Finder, press Cmd+Shift+G and paste that path.\n{{linux}}\nCould you send a \
			 screenshot of the window and the newest file from \
			 `~/.local/share/Polyfrost/OneClient/logs`?\n{{/os}}"
		)
	),
	(
		plain(
			"Use OpenGL for shaders, Iris, Voxy",
			Some("performance"),
			"Shaders, Iris and Voxy need OpenGL. Switch Polydium's renderer to OpenGL and \
			 restart the game."
		),
		plain(
			"Switch to OpenGL",
			None,
			"Voxy only works with OpenGL, not the Vulkan renderer. In game, open Options, \
			 then Video Settings, set Graphics API to Prefer OpenGL and restart the game. \
			 If you'd rather stay on Vulkan, remove Voxy instead."
		)
	),
	(
		plain(
			"Opera download fails",
			None,
			"Opera often breaks the launcher download. Please download it with another \
			 browser, like Chrome, Firefox or Edge."
		),
		plain(
			"Opera download fails",
			None,
			"Opera, including Opera GX, often breaks our download page. Please download \
			 OneClient with another browser, like Chrome, Firefox or Edge: \
			 https://polyfrost.org/projects/oneclient"
		)
	),
	(
		plain(
			"Smart App Control blocks PolyPlus",
			None,
			"Windows Smart App Control is blocking PolyPlus. To turn it off, open Windows \
			 Security, go to App & browser control, then Smart App Control settings. \
			 Windows won't let you turn it back on without resetting your PC, so only do \
			 this if you're fine with that."
		),
		plain(
			"Smart App Control",
			None,
			"Windows Smart App Control is blocking part of PolyPlus. You can turn it off \
			 in Windows Security, under App & browser control, then Smart App Control \
			 settings. Read the note on that page before you do."
		)
	),
	(
		plain(
			"Allocate 4 GB",
			Some("performance"),
			"Please give the game at least 4 GB of memory. Open your instance's settings \
			 in the launcher and set the memory to 4096 MB, then start the game again."
		),
		plain(
			"Memory: about 4 GB",
			Some("performance"),
			"Giving Minecraft more memory doesn't make it faster, and more than 8 GB \
			 often makes stutter worse. 4 GB suits most setups, or 3 GB if your PC has 8 \
			 GB of RAM or less. In OneClient it's under Settings, then Minecraft settings, \
			 then Memory."
		)
	),
	(
		plain(
			"Forge end of life",
			None,
			"We don't update our Forge mods anymore. OneClient has the current versions \
			 of our mods, so please switch to it."
		),
		plain(
			"Forge 1.8.9 and 1.12 mods",
			None,
			"We don't update our Forge 1.8.9 and 1.12 mods anymore, apart from critical \
			 fixes. Their Fabric (Ornithe) versions for 1.8.9 come with OneClient and are \
			 on Modrinth too."
		)
	),
	(
		policy(
			"Unsupported: mobile launchers",
			"We can't support our mods on mobile launchers like Pojav, Zalith or \
			 Amethyst. They change too much about how the game runs for us to fix \
			 problems there."
		),
		policy(
			"Unsupported: mobile launchers",
			"We can't support our mods on mobile launchers like Pojav, Zalith or \
			 Amethyst. They change too much about how the game runs for us to track down \
			 problems there."
		)
	),
	(
		policy(
			"Unsupported: VulkanMod with Polydium",
			"VulkanMod doesn't work alongside Polydium, and we can't support that setup. \
			 Polydium already gives you a Vulkan renderer, so you can remove VulkanMod \
			 and keep the speed-up."
		),
		policy(
			"Unsupported: VulkanMod with Polydium",
			"VulkanMod doesn't work together with Polydium, and we can't support that \
			 setup. Polydium already gives you a Vulkan renderer, so you can remove \
			 VulkanMod and keep the speed-up."
		)
	),
	(
		policy(
			"Unsupported: cheat clients",
			"We can't help with setups that include a cheat client."
		),
		policy(
			"Unsupported: cheat clients",
			"We can't help with setups that include a cheat client. If the problem still \
			 happens after you remove it, reply here and we'll take a look."
		)
	),
	(
		policy(
			"Unsupported: cracked launchers",
			"We can only support bought copies of Minecraft, so cracked and offline \
			 launchers like TLauncher aren't supported. Some of them have shipped \
			 unwanted software too, so we'd suggest removing them and running a virus \
			 scan."
		),
		policy(
			"Unsupported: offline accounts and cracked launchers",
			"OneClient needs a Microsoft account that owns Minecraft: Java Edition. Once \
			 one is signed in, you can add offline accounts too, under Settings, then \
			 Accounts. Cracked launchers like TLauncher aren't supported, and we can't \
			 help with problems on those setups."
		)
	),
	(
		policy(
			"Unsupported: other clients",
			"We can only help with our mods on OneClient or a normal Fabric setup. For \
			 problems with another client, please contact that client's support."
		),
		policy(
			"Unsupported: other clients",
			"We can only help with our mods on OneClient or a regular Fabric setup. For \
			 problems with another client, please contact that client's support."
		)
	),
	(
		with(
			"Partnership criteria",
			Some("partnership"),
			"Thanks for reaching out! We look at partnership requests one by one. Send \
			 us your channel or community, roughly how big your audience is and what you \
			 have in mind, and we'll get back to you.",
			NOT_SUPPORT
		),
		plain(
			"Partnership requests",
			Some("partnership"),
			"Thanks for asking about partnering with us. The team reviews each request. \
			 Reply here with a link to your channel, server or project and a short \
			 description of what you have in mind."
		)
	),
	(
		with(
			"Suggestions go to #suggestions",
			Some("feature_request"),
			"Thanks for the idea! Please post it in #suggestions on our Discord so other \
			 players can vote on it.",
			NOT_SUPPORT
		),
		with(
			"Suggestions go to #suggestions",
			Some("feature_request"),
			"Thanks for the idea. If you're on our Discord server, you can post it in \
			 #suggestions so other players can vote on it. If something's broken instead, \
			 reply here and we'll help.",
			NOT_SUPPORT
		)
	),
	(
		plain(
			"Known conflict: Sodium version mismatch",
			Some("crash"),
			"Your Sodium version doesn't match what Iris or another mod needs, so the \
			 game can't start. Remove the copies of Sodium and Iris you added yourself so \
			 OneClient's versions are used, or update both to versions made for each \
			 other."
		),
		plain(
			"Known conflict: Sodium and Iris versions",
			Some("crash"),
			"Your Sodium and Iris versions don't match, so the game can't start. Remove \
			 any Sodium or Iris you added yourself so OneClient's own versions are used. \
			 If you need your own copies, update both to versions made for each other."
		)
	),
	(
		plain(
			"Known conflict: Simple Nicknames",
			Some("crash"),
			"Simple Nicknames clashes with our mods and is most likely behind this. \
			 Remove Simple Nicknames and try again."
		),
		plain(
			"Known conflict: Simple Nicknames",
			Some("crash"),
			"Older versions of Simple Nicknames crash alongside other mods. Update it to \
			 the newest version or remove it, then try again."
		)
	),
	(
		plain(
			"Known conflict: Krypton",
			Some("crash"),
			"Krypton clashes with our mods and is most likely behind this. Remove \
			 Krypton and try again."
		),
		plain(
			"Known conflict: Krypton",
			Some("crash"),
			"Krypton is known to clash with OneClient. Remove it and try again."
		)
	),
	(
		plain(
			"Known conflict: Noisium",
			Some("crash"),
			"Noisium clashes with Fast Noise, which OneClient already includes. Remove \
			 Noisium and try again."
		),
		plain(
			"Known conflict: Noisium",
			Some("crash"),
			"Noisium clashes with Fast Noise, which OneClient already includes and which \
			 does the same job. Remove Noisium and try again."
		)
	),
	(
		plain(
			"Known conflict: Vitrail",
			Some("crash"),
			"Vitrail doesn't work with Polydium's Vulkan renderer. Remove Vitrail, or \
			 switch Polydium's renderer to OpenGL, then try again."
		),
		plain(
			"Known conflict: Vitrail",
			Some("crash"),
			"Older versions of Polydium and PolyPlus crash with Vitrail. Update both to \
			 the newest version and try again. If it still crashes, turn Vitrail off and \
			 let us know."
		)
	),
	(
		plain(
			"Known conflict: Kind's Crystal Optimizer",
			Some("crash"),
			"Kind's Crystal Optimizer is most likely behind this crash. Remove it and try \
			 again."
		),
		plain(
			"Known conflict: Kind's Crystal Optimizer",
			Some("crash"),
			"Kind's Crystal Optimizer is causing this crash. Remove it and try again."
		)
	)
];

const ADDED: &[Macro] = &[
	asks(
		"Launcher debug log (slow or stuck downloads)",
		None,
		"Let's get a more detailed log:\n1. In OneClient, open Settings, then Developer \
		 options, and turn on Log Debug Info.\n2. Fully close OneClient and open it \
		 again.\n3. Try the download again.\n4. Press Ctrl+Shift+O (Cmd+Shift+O on a \
		 Mac) and send the newest log file.\n\nTurn Log Debug Info back off afterwards, \
		 since debug logs get big fast.",
		r#"{"requests":["launcher_log"]}"#
	),
	plain(
		"Intel graphics driver crash",
		Some("crash"),
		"This crash is coming from your Intel graphics driver. Please update it from \
		 Intel's website, since Windows Update doesn't always have the newest one. Then \
		 restart your PC and try again. If it still crashes, set Graphics API to Prefer \
		 OpenGL in Video Settings and let us know."
	),
	plain(
		"Can't reach our servers",
		None,
		"Looks like something on your network is blocking our servers. Could you try \
		 again with Cloudflare WARP turned on? If that works, the block is coming from \
		 your internet provider or router."
	),
	plain(
		"Sign-in: account doesn't own Minecraft",
		Some("account"),
		"The sign-in error means Microsoft couldn't find Minecraft: Java Edition on this \
		 account. Sign in at https://www.minecraft.net/en-us/msaprofile with the same \
		 account and check that Java Edition shows up there.\n\nIf it doesn't, you're \
		 probably signed in with a different Microsoft account. Your browser can do that \
		 on its own, so try signing in from a private window. If it does show up, send \
		 us a screenshot of that page with your email hidden."
	),
	with(
		"Giveaway prize claim",
		Some("cosmetics_store"),
		"Congratulations on winning! Reply with your Minecraft username and the prize \
		 you won, and we'll add it to your account.",
		r#"{"tags":["giveaway"]}"#
	),
	plain(
		"Find a setting",
		Some("how_to"),
		"Press Right Shift in game, or type /oneconfig in chat, to open the OneConfig \
		 menu. The search bar there finds any setting by name. To move or hide HUD \
		 elements, use Edit HUD in the same menu."
	),
	plain(
		"OneClient mods missing in a custom or imported instance",
		Some("how_to"),
		"Custom and imported instances don't come with OneClient's mods. Create a new \
		 instance and pick OneClient, and they're added for you. To bring your own mods \
		 over, open your old instance's settings and use Migrate to copy them into the \
		 new one. Mods you added as files need adding again by hand."
	)
];

const REMOVED: &[Macro] = &[
	plain(
		"Don't ping staff",
		None,
		"Please don't ping staff. Your ticket is in the queue and someone will answer \
		 here."
	),
	plain(
		"Known conflict: Voxy",
		Some("crash"),
		"Voxy doesn't work with Polydium's Vulkan renderer. Remove Voxy, or switch \
		 Polydium's renderer to OpenGL, then try again."
	)
];

const RULE_REWRITES: &[(Rule, Rule)] = &[
	(
		suggest(
			"FPS and lag",
			r#"{"keywords":["fps","lag","stutter","lunar","badlion"]}"#,
			None,
			Some("FPS comparison")
		),
		suggest(
			"Performance: compared with another client",
			concat!(
				r#"{"categories":["performance"],"keywords":["lunar","lunar client","#,
				r#""badlion","feather","feather client","labymod","fastclient","#,
				r#""fast client","dawn client","other client","other clients"]}"#
			),
			None,
			Some("FPS comparison")
		)
	),
	(
		suggest(
			"Opera download",
			r#"{"keywords":["opera"]}"#,
			None,
			Some("Opera download fails")
		),
		suggest(
			"Opera download",
			r#"{"keywords":["opera","opera gx"]}"#,
			None,
			Some("Opera download fails")
		)
	),
	(
		suggest(
			"Mobile launchers",
			r#"{"keywords":["pojav","zalith","amethyst","mobile"]}"#,
			None,
			Some("Unsupported: mobile launchers")
		),
		suggest(
			"Mobile launchers",
			concat!(
				r#"{"keywords":["pojav","pojavlauncher","zalith","zalithlauncher","#,
				r#""zalith launcher","amethyst","mobile launcher","mobile launchers"]}"#
			),
			None,
			Some("Unsupported: mobile launchers")
		)
	),
	(
		suggest(
			"Cracked launchers",
			r#"{"keywords":["cracked","offline account","tlauncher"]}"#,
			None,
			Some("Unsupported: cracked launchers")
		),
		suggest(
			"Offline accounts and cracked launchers",
			concat!(
				r#"{"keywords":["cracked","offline account","offline accounts","#,
				r#""offline mode","non premium","non-premium","tlauncher","sklauncher"]}"#
			),
			None,
			Some("Unsupported: cracked launchers")
		)
	),
	(
		suggest(
			"Partnerships",
			r#"{"keywords":["partner","partnership","sponsor","youtuber"]}"#,
			None,
			Some("Partnership criteria")
		),
		suggest(
			"Partnership asks filed elsewhere",
			concat!(
				r#"{"categories":["crash","bug","performance","how_to","#,
				r#""cosmetics_store","account","feature_request","appeal","other"],"#,
				r#""keywords":["partner","partners","partnership","partnerships","#,
				r#""sponsor","sponsorship","youtuber","content creator"]}"#
			),
			None,
			Some("Partnership criteria")
		)
	),
	(
		suggest(
			"Discord link and advent calendar",
			r#"{"keywords":["advent","calendar","link discord"]}"#,
			None,
			Some("Discord link / Advent calendar")
		),
		suggest(
			"Discord link and advent calendar",
			concat!(
				r#"{"keywords":["advent","advent calendar","link discord","#,
				r#""link my discord","linking discord","discord link","#,
				r#""linked my discord","link my account"]}"#
			),
			None,
			Some("Discord link / Advent calendar")
		)
	),
	(
		suggest(
			"Data loss",
			r#"{"keywords":["world deleted","lost my world","worlds gone"]}"#,
			Some(r#"{"priority":1,"tags":["data_loss"]}"#),
			None
		),
		suggest(
			"Data loss",
			concat!(
				r#"{"keywords":["worlds are gone","my worlds are gone","world is gone","#,
				r#""worlds gone","lost my world","lost my worlds","world deleted","#,
				r#""worlds deleted","deleted my world","deleted my worlds","#,
				r#""everything is wiped","got wiped","saves are gone"]}"#
			),
			Some(r#"{"priority":1,"tags":["data_loss"]}"#),
			None
		)
	),
	(
		suggest(
			"Account security",
			r#"{"keywords":["hacked","stolen account"]}"#,
			Some(r#"{"priority":1,"tags":["account_security"]}"#),
			None
		),
		suggest(
			"Account security",
			concat!(
				r#"{"keywords":["got hacked","been hacked","was hacked","account hacked","#,
				r#""hacked my account","account stolen","stolen account","got ratted","#,
				r#""phished","compromised"]}"#
			),
			Some(r#"{"priority":1,"tags":["account_security"]}"#),
			None
		)
	),
	(
		suggest(
			"Native crash",
			r#"{"log_signatures":["(?i)igvk64\\.dll","EXCEPTION_ACCESS_VIOLATION"]}"#,
			None,
			Some("hs_err location")
		),
		suggest(
			"Intel graphics driver crash",
			r#"{"log_signatures":["(?i)igvk64\\.dll"]}"#,
			None,
			Some("Intel graphics driver crash")
		)
	),
	(
		suggest(
			"VulkanMod with Polydium",
			r#"{"log_mods":["vulkanmod","polydium"]}"#,
			None,
			Some("Unsupported: VulkanMod with Polydium")
		),
		auto(
			"VulkanMod with Polydium",
			r#"{"log_mods":["vulkanmod","polydium"]}"#,
			Some(r#"{"resolution":"unsupported"}"#),
			"Unsupported: VulkanMod with Polydium"
		)
	),
	(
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
		suggest(
			"Known conflict: Voxy",
			concat!(
				r#"{"#,
				r#""categories":["crash","bug","performance"],"#,
				r#""log_mods":["voxy"]}"#
			),
			Some(r#"{"resolution":"third_party_mod","resolution_detail":"Voxy"}"#),
			Some("Use OpenGL for shaders, Iris, Voxy")
		)
	),
	(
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
		suggest(
			"Known conflict: Krypton",
			concat!(
				r#"{"#,
				r#""categories":["crash","bug","performance"],"#,
				r#""log_mods":["krypton"]}"#
			),
			Some(r#"{"resolution":"third_party_mod","resolution_detail":"Krypton"}"#),
			Some("Known conflict: Krypton")
		)
	),
	(
		suggest(
			"Known conflict: Kind's Crystal Optimizer",
			concat!(
				r#"{"#,
				r#""categories":["crash","bug","performance"],"#,
				r#""log_mods":["kindscrystaloptimizer"]}"#
			),
			None,
			Some("Known conflict: Kind's Crystal Optimizer")
		),
		suggest(
			"Known conflict: Kind's Crystal Optimizer",
			concat!(
				r#"{"#,
				r#""categories":["crash","bug","performance"],"#,
				r#""log_mods":["kindscrystaloptimizer"]}"#
			),
			Some(
				r#"{"resolution":"third_party_mod","resolution_detail":"Kind's Crystal Optimizer"}"#
			),
			Some("Known conflict: Kind's Crystal Optimizer")
		)
	)
];

const RULES_ADDED: &[Rule] = &[suggest(
	"Performance: ask for a profile",
	r#"{"categories":["performance"]}"#,
	None,
	Some("Spark profile")
)];

const RULES_REMOVED: &[Rule] = &[
	suggest(
		"Java download checksum",
		r#"{"log_signatures":["has SHA-1 .* expected SHA-256"]}"#,
		Some(r#"{"tags":["java_download"]}"#),
		None
	),
	suggest(
		"TLauncher",
		r#"{"log_signatures":["(?i)tlauncher"]}"#,
		None,
		Some("Unsupported: cracked launchers")
	),
	auto(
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
	)
];

const INSERT_MACRO: &str = "INSERT INTO support_macros (id, name, body, category, \
                            actions, triage) SELECT gen_random_uuid(), $1, $2, $3, \
                            $4::jsonb, $5 WHERE NOT EXISTS (SELECT 1 FROM \
                            support_macros WHERE name = $1)";

const UPDATE_MACRO: &str =
	"UPDATE support_macros SET name = $6, body = $7, category = $8, actions = \
	 $9::jsonb, triage = $10, updated_at = now() WHERE name = $1 AND body = $2 AND \
	 category IS NOT DISTINCT FROM $3 AND actions = $4::jsonb AND triage = $5 AND ($6 = \
	 $1 OR NOT EXISTS (SELECT 1 FROM support_macros WHERE name = $6))";

const DELETE_MACRO: &str = "DELETE FROM support_macros m WHERE m.name = $1 AND m.body = \
                            $2 AND m.category IS NOT DISTINCT FROM $3 AND m.actions = \
                            $4::jsonb AND m.triage = $5 AND NOT EXISTS (SELECT 1 FROM \
                            support_rules r WHERE r.macro_id = m.id)";

const INSERT_RULE: &str = "INSERT INTO support_rules (id, name, match, set, macro_id, \
                           mode) SELECT gen_random_uuid(), $1, $2::jsonb, $3::jsonb, \
                           (SELECT m.id FROM support_macros m WHERE m.name IN ($5, $6) \
                           ORDER BY m.name = $5 DESC, m.updated_at LIMIT 1), \
                           $4::support_rule_mode WHERE NOT EXISTS (SELECT 1 FROM \
                           support_rules WHERE name = $1) AND ($5::text IS NULL OR \
                           EXISTS (SELECT 1 FROM support_macros WHERE name IN ($5, $6)))";

const UPDATE_RULE: &str =
	"UPDATE support_rules SET name = $7, match = $8::jsonb, set = $9::jsonb, mode = \
	 $10::support_rule_mode, macro_id = (SELECT m.id FROM support_macros m WHERE m.name \
	 IN ($11, $12) ORDER BY m.name = $11 DESC, m.updated_at LIMIT 1), updated_at = \
	 now() WHERE name = $1 AND match = $2::jsonb AND set IS NOT DISTINCT FROM $3::jsonb \
	 AND mode = $4::support_rule_mode AND macro_id IS NOT DISTINCT FROM (SELECT m.id \
	 FROM support_macros m WHERE m.name IN ($5, $6) ORDER BY m.name = $5 DESC, \
	 m.updated_at LIMIT 1) AND ($11::text IS NULL OR EXISTS (SELECT 1 FROM \
	 support_macros WHERE name IN ($11, $12))) AND ($7 = $1 OR NOT EXISTS (SELECT 1 \
	 FROM support_rules WHERE name = $7))";

const DELETE_RULE: &str = "DELETE FROM support_rules WHERE name = $1 AND match = \
                           $2::jsonb AND set IS NOT DISTINCT FROM $3::jsonb AND mode = \
                           $4::support_rule_mode AND macro_id IS NOT DISTINCT FROM \
                           (SELECT m.id FROM support_macros m WHERE m.name IN ($5, $6) \
                           ORDER BY m.name = $5 DESC, m.updated_at LIMIT 1)";

fn renamed(key: &'static str) -> &'static str {
	REWRITES
		.iter()
		.find(|(old, _)| old.name == key)
		.map_or(key, |(_, new)| new.name)
}

fn macro_values(seed: &Macro) -> Vec<Value> {
	vec![
		seed.name.into(),
		seed.body.into(),
		seed.category.into(),
		seed.actions.into(),
		seed.triage.into(),
	]
}

fn rule_values(seed: &Rule, renamed_first: bool) -> Vec<Value> {
	let mode = if seed.auto_reply {
		"auto_reply"
	} else {
		"suggest"
	};
	let (first, second) = match seed.macro_key {
		Some(key) if renamed_first => (Some(renamed(key)), Some(key)),
		Some(key) => (Some(key), Some(renamed(key))),
		None => (None, None)
	};
	vec![
		seed.name.into(),
		seed.matcher.into(),
		seed.set.into(),
		mode.into(),
		first.into(),
		second.into(),
	]
}

struct Run<'a, C: ConnectionTrait> {
	db: &'a C,
	skipped: Vec<String>
}

impl<C: ConnectionTrait> Run<'_, C> {
	async fn exec(
		&mut self,
		kind: &str,
		name: &str,
		sql: &str,
		values: Vec<Value>
	) -> Result<(), DbErr> {
		let done = self
			.db
			.execute(Statement::from_sql_and_values(
				DbBackend::Postgres,
				sql,
				values
			))
			.await?;
		if done.rows_affected() == 0 {
			self.skipped.push(format!("{kind} {name}"));
		}
		Ok(())
	}

	async fn insert_macro(&mut self, seed: &Macro) -> Result<(), DbErr> {
		self.exec("macro", seed.name, INSERT_MACRO, macro_values(seed))
			.await
	}

	async fn update_macro(&mut self, from: &Macro, to: &Macro) -> Result<(), DbErr> {
		let mut values = macro_values(from);
		values.extend(macro_values(to));
		self.exec("macro", from.name, UPDATE_MACRO, values).await
	}

	async fn delete_macro(&mut self, seed: &Macro) -> Result<(), DbErr> {
		self.exec("macro", seed.name, DELETE_MACRO, macro_values(seed))
			.await
	}

	async fn insert_rule(
		&mut self,
		seed: &Rule,
		renamed_first: bool
	) -> Result<(), DbErr> {
		self.exec(
			"rule",
			seed.name,
			INSERT_RULE,
			rule_values(seed, renamed_first)
		)
		.await
	}

	async fn update_rule(
		&mut self,
		from: &Rule,
		to: &Rule,
		renamed_first: bool
	) -> Result<(), DbErr> {
		let mut values = rule_values(from, renamed_first);
		values.extend(rule_values(to, renamed_first));
		self.exec("rule", from.name, UPDATE_RULE, values).await
	}

	async fn delete_rule(
		&mut self,
		seed: &Rule,
		renamed_first: bool
	) -> Result<(), DbErr> {
		self.exec(
			"rule",
			seed.name,
			DELETE_RULE,
			rule_values(seed, renamed_first)
		)
		.await
	}

	fn report(&self, direction: &str) {
		if !self.skipped.is_empty() {
			eprintln!(
				"Support macro {direction} left these as staff edited them or already \
				 gone: {}",
				self.skipped.join(", ")
			);
		}
	}
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		let mut run = Run {
			db: manager.get_connection(),
			skipped: Vec::new()
		};
		for seed in ADDED {
			run.insert_macro(seed).await?;
		}
		for (old, new) in RULE_REWRITES {
			run.update_rule(old, new, false).await?;
		}
		for seed in RULES_ADDED {
			run.insert_rule(seed, false).await?;
		}
		for seed in RULES_REMOVED {
			run.delete_rule(seed, false).await?;
		}
		for (old, new) in REWRITES {
			run.update_macro(old, new).await?;
		}
		for seed in REMOVED {
			run.delete_macro(seed).await?;
		}
		run.report("rewrite");
		Ok(())
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		let mut run = Run {
			db: manager.get_connection(),
			skipped: Vec::new()
		};
		for seed in REMOVED {
			run.insert_macro(seed).await?;
		}
		for (old, new) in RULE_REWRITES {
			run.update_rule(new, old, true).await?;
		}
		for seed in RULES_ADDED {
			run.delete_rule(seed, true).await?;
		}
		for seed in RULES_REMOVED {
			run.insert_rule(seed, true).await?;
		}
		for (old, new) in REWRITES {
			run.update_macro(new, old).await?;
		}
		for seed in ADDED {
			run.delete_macro(seed).await?;
		}
		run.report("rollback");
		Ok(())
	}
}
