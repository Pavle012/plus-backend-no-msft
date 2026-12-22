use chrono::{DateTime, Utc};

pub(crate) const OLDER_BUTTON: &str = "That button is from an older ticket.";
pub(crate) const ALREADY_PICKED: &str = "You already picked.";
pub(crate) const ALREADY_LINKED: &str =
	"Your Discord is already linked to a Minecraft account.";
pub(crate) const QUEUE_NOTICE: &str = "Got it, passing these on in a moment.";
pub(crate) const MARKED_SOLVED: &str = "Marked as solved. Reply here if it isn't.";
pub(crate) const MARKED_NO_REPLY: &str =
	"Marked as solved, since we didn't hear back. Reply here if you still need help.";
pub(crate) const BUG_FILED_SOLVED: &str = "Solved for now: bug filed. You'll hear here \
                                           when the fix ships. Reply if anything \
                                           changes.";
pub(crate) const PENDING_REMINDER: &str = "Still need help? Reply here.";
pub(crate) const NEW_TICKET_SUBJECT: &str = "New ticket";
pub(crate) const GREETING_ONLY: &str = "What do you need help with? Describe the \
                                        problem and attach a log if the game crashed.";
pub(crate) const RATING_THANKS: &str = "Thanks for letting us know.";
pub(crate) const DID_THIS_HELP: &str = "Did this help?";
pub(crate) const MISSED_REPLY: &str = "You missed a reply while we couldn't message you:";
pub(crate) const PANEL_GREETING: &str =
	"Hi! What do you need help with? Send it here and a ticket opens.";
pub(crate) const PANEL_TITLE: &str = "Polyfrost Support Tickets";
pub(crate) const PANEL_FIELDS: &[(&str, &str)] = &[
	(
		"OneClient / in-game support",
		"Any issues with a Polyfrost mod or OneClient in-game (in Minecraft)"
	),
	(
		"OneClient launcher / app support",
		"Any issues that happen inside the launcher/app of OneClient"
	)
];
pub(crate) const PANEL_FOOTER: &str = "Press the button and our support bot will DM \
                                       you. Tell it what's wrong there, and that \
                                       opens your ticket.";
pub(crate) const OPEN_A_TICKET: &str = "Open a ticket";
pub(crate) const NOT_A_QUESTION: &str = "Not a question";
pub(crate) const CANNOT_DM_PRESS: &str = "I couldn't DM you. Turn on Direct Messages \
                                          for this server in Privacy Settings, then \
                                          press the button again.";
pub(crate) const POINTER_REPLY: &str = "Need help with this? Open a ticket and the \
                                        support team will take a look. Advice in chat \
                                        is often out of date or incorrect.";

pub(crate) const CHECK_DMS: &str = "Check your DMs. Polyfrost Support just messaged you.";

pub(crate) fn pointer_not_yours(name: &str) -> String {
	format!(
		"This button is for {name}. Use the button in #support to open your own ticket."
	)
}

pub(crate) fn pointer_only(name: &str) -> String {
	format!("Only {name} or the support team can use this button.")
}
pub(crate) fn too_long(max_chars: usize) -> String {
	format!(
		"That message is over {} characters, so it didn't reach us. Split it into parts \
		 or put it in a .txt file, then send it again.",
		plain_count(max_chars as u64)
	)
}
pub(crate) const ALT_ACCOUNT: &str =
	"Link your Minecraft account to open a ticket, then send your message again.";
pub(crate) fn alt_unsolved(limit: u32) -> String {
	let tickets = match limit {
		1 => "1 ticket".to_owned(),
		count => format!("{count} tickets")
	};
	format!(
		"Accounts without a link can open {tickets}. Link your Minecraft account, then \
		 send your message again."
	)
}
pub(crate) const ALT_PRESS: &str =
	"Link your Minecraft account to open a ticket, then press Open a ticket again.";
pub(crate) const ACCEPTED_TYPES: &str = "Save logs as .log, .txt or .json, pictures as \
                                         .png, .jpg, .webp or .gif and videos as .mp4, \
                                         .mov or .webm (up to 50 MB), then send them \
                                         again.";
pub(crate) const LINK_BUTTON: &str = "Link Minecraft account";
pub(crate) const LINK_BUTTON_PROMPT: &str =
	"Use this link to connect your Minecraft account. It works once, for 15 minutes.";
pub(crate) const OPEN_LINK: &str = "Open link";
pub(crate) const NOT_ME: &str = "Not me";
pub(crate) const YOU_REOPENED: &str = "You reopened this ticket";
pub(crate) const YOU_SOLVED: &str = "You marked this as solved";
pub(crate) const CLOSED_LINE: &str = "Closed";
pub(crate) const REMOVED_BY_TEAM: &str = "Removed by the Polyfrost team";
pub(crate) const SAME_PROBLEM: &str = "Same problem";
pub(crate) const SOMETHING_NEW: &str = "Something new";
pub(crate) const ITS_FIXED: &str = "It's fixed";
pub(crate) const FIXED_MYSELF: &str = "I fixed it myself";
pub(crate) const PRESSED_ITS_FIXED: &str = "The player pressed Solved: It's fixed.";
pub(crate) const PRESSED_FIXED_MYSELF: &str =
	"The player pressed Solved: I fixed it myself.";
pub(crate) const DEFAULT_PERSONA: &str = "Frost";

pub(crate) fn persona_solved(persona: &str) -> String {
	format!("{persona} marked this as solved")
}
pub(crate) const UNLINKED_TEAM_TOLD: &str =
	"We told the team, and they'll check your tickets.";
pub(crate) const COULDNT_DELIVER: &str = "Couldn't deliver on Discord";
pub(crate) const AUTOMATIC_REPLY: &str = "Automatic reply";
pub(crate) const AUTO_REPLY_FOOTER: &str = "A person will still read this if you reply.";
pub(crate) const POLYFROST_TEAM: &str = "Polyfrost team";

pub(crate) const AI_ASSISTANT: &str = "AI assistant";
pub(crate) const NEW_TICKET: &str = "New ticket";
pub(crate) const NEW_TICKET_NEXT: &str =
	"Got it. Send your next message here and it opens a new ticket.";
pub(crate) const SWITCH_CLOSED: &str =
	"That ticket is closed now. Pick another one, or press New ticket.";
pub(crate) const STATUS_WAITING_FOR_SUPPORT: &str = "Waiting for support";
pub(crate) const STATUS_WAITING_FOR_YOU: &str = "Waiting for you";
pub(crate) const STATUS_ON_HOLD: &str = "On hold";
pub(crate) const STATUS_SOLVED: &str = "Solved";

pub(crate) fn ticket_tag(number: i64, category: Option<&str>) -> String {
	match category {
		Some(category) => format!("#{number} · {}", category_label(category)),
		None => format!("#{number}")
	}
}

pub(crate) fn card_ticket(number: i64, category: Option<&str>) -> String {
	format!("Ticket {}", ticket_tag(number, category))
}

pub(crate) fn card_follow_up(footer: &str, previous: i64) -> String {
	format!("{footer} · following up on #{previous}")
}

pub(crate) fn replying_in(number: i64, category: Option<&str>) -> String {
	format!("Replying in: {}", ticket_tag(number, category))
}

pub(crate) fn switcher_text(open: usize) -> String {
	format!(
		"You have {open} tickets open here. Your messages go to the one picked below. \
		 Pick another to switch."
	)
}

pub(crate) fn switched(number: i64, category: Option<&str>) -> String {
	format!(
		"Now replying in {}. Your next messages go there.",
		ticket_tag(number, category)
	)
}

pub(crate) fn open_tickets_dm(numbers: &[i64]) -> String {
	let list = join_numbers(numbers);
	format!(
		"You have {} open tickets, {list}. That's the most you can have open at once. \
		 Pick one from the menu to add to it, or wait until one is solved.",
		numbers.len()
	)
}

pub(crate) fn candidate_detail(numbers: &[i64]) -> String {
	let list = numbers
		.iter()
		.map(|number| format!("#{number}"))
		.collect::<Vec<_>>()
		.join(", ");
	match numbers.len() {
		1 => format!("1 ticket: {list}"),
		count => format!("{count} tickets: {list}")
	}
}

pub(crate) fn discord_time(at: DateTime<Utc>) -> String {
	format!("<t:{}:R>", at.timestamp())
}

pub(crate) fn plain_time(at: DateTime<Utc>) -> String {
	at.format("%-d %B %Y, %H:%M UTC").to_string()
}

pub(crate) fn plain_date(at: DateTime<Utc>) -> String {
	at.format("%-d %B %Y").to_string()
}

pub(crate) fn plain_wait(secs: u64) -> String {
	let minutes = secs.div_ceil(60).max(1);
	if minutes < 60 {
		return if minutes == 1 {
			"a minute".to_owned()
		} else {
			format!("{minutes} minutes")
		};
	}
	let hours = minutes.div_ceil(60);
	if hours == 1 {
		"an hour".to_owned()
	} else {
		format!("{hours} hours")
	}
}

fn plain_count(count: u64) -> String {
	let digits = count.to_string();
	let mut out = String::with_capacity(digits.len() + digits.len() / 3);
	for (index, digit) in digits.chars().enumerate() {
		if index > 0 && (digits.len() - index) % 3 == 0 {
			out.push(',');
		}
		out.push(digit);
	}
	out
}

fn plain_size(bytes: u64) -> String {
	const KB: u64 = 1024;
	const MB: u64 = 1024 * KB;
	let (unit, label) = match bytes {
		MB.. => (MB, "MB"),
		KB.. => (KB, "KB"),
		_ => return format!("{} bytes", plain_count(bytes))
	};
	let tenths = bytes.saturating_mul(10).saturating_add(unit / 2) / unit;
	let whole = plain_count(tenths / 10);
	match tenths % 10 {
		0 => format!("{whole} {label}"),
		tenth => format!("{whole}.{tenth} {label}")
	}
}

pub(crate) fn queue_full(max: u32, wait: &str) -> String {
	format!(
		"I'm already holding {} of your messages, so this one didn't reach us. Send it \
		 again in {wait}.",
		plain_count(u64::from(max))
	)
}

pub(crate) fn new_tickets_per_day(count: u32, time: &str) -> String {
	format!(
		"You've opened {count} tickets in the last day, which is the limit. Send your \
		 message again {time}, when you can open another."
	)
}

pub(crate) fn cooldown(time: &str) -> String {
	format!(
		"Your last ticket closed a few minutes ago. Send your message again {time}, \
		 when you can open a new one."
	)
}

pub(crate) fn too_many_files(sent: usize, max: usize) -> String {
	format!(
		"You sent {sent} files in one message, and I can take {max}. I added the first \
		 {max}. Send the other {} in a new message.",
		sent - max
	)
}

pub(crate) fn too_many_files_refused(sent: usize, max: usize) -> String {
	let files = match max {
		1 => "1 file".to_owned(),
		count => format!("{count} files")
	};
	format!(
		"That message has {sent} files and the limit is {files}, so it didn't reach us. \
		 Send it again with up to {files}."
	)
}

pub(crate) fn daily_bytes(limit: u64, file: &str, time: &str) -> String {
	format!(
		"This ticket has had {} of files today, so I couldn't add {file}. Paste the \
		 lines with the error as text for now, or send the file again {time}.",
		plain_size(limit)
	)
}

pub(crate) fn wrong_types(skipped: &[String], kept: usize) -> String {
	let count = skipped.len();
	let mut lines = vec![
		if count == 1 {
			"I couldn't add 1 of your files:".to_owned()
		} else {
			format!("I couldn't add {count} of your files:")
		},
	];
	for file in skipped {
		lines.push(format!("{file} isn't a file type we accept."));
	}
	match kept {
		0 => {}
		1 => lines.push("The other one got through.".to_owned()),
		_ => lines.push(format!("The other {kept} got through."))
	}
	lines.push(ACCEPTED_TYPES.to_owned());
	lines.join("\n")
}

pub(crate) fn reference_too_big(limit: u64, file: &str) -> String {
	format!(
		"{file} is over {}, so it didn't reach us. If it's a log, send just \
		 `latest.log` instead.",
		plain_size(limit)
	)
}

pub(crate) fn intake_failed(file: &str) -> String {
	format!("I couldn't get {file} from Discord. Send it again.")
}

pub(crate) fn files_missing(count: usize) -> String {
	if count == 1 {
		"1 of your files didn't reach us. Send it again.".to_owned()
	} else {
		format!("{count} of your files didn't reach us. Send them again.")
	}
}

pub(crate) fn too_big_in_game(file: &str, launcher: bool) -> String {
	let from = if launcher { "OneClient" } else { "the game" };
	format!(
		"{file} is too big to send from {from}. Open this ticket in Discord and attach \
		 it there."
	)
}

pub(crate) fn blocked_until(date: &str, privacy_contact: &str) -> String {
	format!(
		"Support isn't available to you until {date}. If you still need help after \
		 that, send your message again. To ask about your data or have it deleted, \
		 contact {}.",
		contact_or_default(privacy_contact)
	)
}

pub(crate) fn blocked_forever(privacy_contact: &str) -> String {
	format!(
		"Support isn't available to this account. To ask about your data or have it \
		 deleted, contact {}.",
		contact_or_default(privacy_contact)
	)
}

fn contact_or_default(privacy_contact: &str) -> &str {
	if privacy_contact.is_empty() {
		"the contact in our Privacy Policy"
	} else {
		privacy_contact
	}
}

pub(crate) fn open_tickets_in_game(numbers: &[i64]) -> String {
	let list = join_numbers(numbers);
	format!(
		"You have {} open tickets, {list}. That's the most you can have open at once. \
		 Add to one of them, or wait until one is solved.",
		numbers.len()
	)
}

pub(crate) fn open_tickets_press(numbers: &[i64]) -> String {
	format!(
		"You already have {} open tickets, {}. Reply to one of them in your DM with \
		 Polyfrost Support.",
		numbers.len(),
		join_numbers(numbers)
	)
}

fn join_numbers(numbers: &[i64]) -> String {
	let tags: Vec<String> = numbers.iter().map(|number| format!("#{number}")).collect();
	match tags.as_slice() {
		[] => String::new(),
		[only] => only.clone(),
		[rest @ .., last] => format!("{} and {last}", rest.join(", "))
	}
}

pub(crate) fn choice_question(number: i64, subject: &str) -> String {
	format!("Is this about ticket #{number} ({subject}), or something new?")
}

pub(crate) fn already_new_ticket(number: i64) -> String {
	format!("That message already went to a new ticket, #{number}.")
}

pub(crate) fn already_reopened(number: i64) -> String {
	format!("Ticket #{number} is already open again. Your message was added to it.")
}

pub(crate) fn same_problem_owner(number: i64, owner: &str) -> String {
	format!("This chat is about ticket #{number} again. {owner} will see your message.")
}

pub(crate) fn reopened(number: i64) -> String {
	format!("Ticket #{number} is open again.")
}

pub(crate) fn old_ticket_note(number: i64) -> String {
	format!("About your old ticket #{number}:")
}

pub(crate) fn old_ticket(number: i64, content: &str) -> String {
	format!("About your old ticket #{number}: {content}")
}

pub(crate) fn discord_linked(name: &str) -> String {
	format!("Discord @{name} was linked to this account")
}

pub(crate) fn discord_unlinked_dm(name: &str, minecraft: &str) -> String {
	format!(
		"Discord @{name} was unlinked from Minecraft account {minecraft}. \
		 {UNLINKED_TEAM_TOLD}"
	)
}

pub(crate) fn discord_unlinked_in_game(name: &str) -> String {
	format!("You unlinked Discord @{name}. The team has been told.")
}

pub(crate) fn welcome_link_line() -> &'static str {
	"Play with PolyPlus? Link your Minecraft account so your tickets show in game too."
}

pub(crate) const PICK_CATEGORY: &str = "Pick a category";

pub(crate) fn category_picked(label: &str) -> String {
	format!("Got it: {label}. You can change it from the menu above.")
}

pub(crate) fn category_label(category: &str) -> &str {
	match category {
		"crash" => "Crash",
		"bug" => "Bug",
		"performance" => "Performance",
		"how_to" => "How do I…",
		"cosmetics_store" => "Cosmetics and store",
		"account" => "Account",
		"feature_request" => "Feature idea",
		"partnership" => "Partnership",
		"appeal" => "Appeal",
		"other" => "Something else",
		other => other
	}
}

#[derive(Clone, Debug)]
pub(crate) struct LinkPageText {
	pub(crate) heading: String,
	pub(crate) text: String
}

pub(crate) fn link_page_wrong_account(name: &str, from_game: bool) -> LinkPageText {
	LinkPageText {
		heading: "This link was made for a different Discord account.".to_owned(),
		text: if from_game {
			format!(
				"You signed in as @{name}. Press Link Discord in game again to get a \
				 link for your account."
			)
		} else {
			format!(
				"You signed in as @{name}. Press Link Minecraft account in your own \
				 Polyfrost Support DM to get a link for your account."
			)
		}
	}
}

pub(crate) fn link_page_expired(from_game: bool) -> LinkPageText {
	LinkPageText {
		heading: "This link has expired".to_owned(),
		text: if from_game {
			"Links work for 15 minutes. Press Link Discord in game again to get a new \
			 one."
				.to_owned()
		} else {
			"Links work for 15 minutes. Press Link Minecraft account in your Polyfrost \
			 Support DM to get a new one."
				.to_owned()
		}
	}
}

pub(crate) fn link_page_used(from_game: bool) -> LinkPageText {
	LinkPageText {
		heading: "This link was already used".to_owned(),
		text: if from_game {
			"Each link works once. Press Link Discord in game again if you need a new \
			 one."
				.to_owned()
		} else {
			"Each link works once. Press Link Minecraft account in Discord again if you \
			 need a new one."
				.to_owned()
		}
	}
}

pub(crate) fn link_page_no_minecraft() -> LinkPageText {
	LinkPageText {
		heading: "This Microsoft account doesn't own Minecraft".to_owned(),
		text: "Sign in with the Microsoft account you play with.".to_owned()
	}
}

pub(crate) fn link_page_discord_taken(discord: &str, minecraft: &str) -> LinkPageText {
	LinkPageText {
		heading: format!("@{discord} is already linked to Minecraft account {minecraft}"),
		text: format!(
			"One Discord account can link to one Minecraft account. Unlink it in game \
			 on {minecraft} first, or ask in your ticket."
		)
	}
}

pub(crate) fn link_page_minecraft_taken(
	minecraft: &str,
	from_game: bool
) -> LinkPageText {
	LinkPageText {
		heading: format!("{minecraft} is already linked to another Discord account"),
		text: if from_game {
			"Unlink that Discord account in game under Account first, then press Link \
			 Discord in game again."
				.to_owned()
		} else {
			"Unlink that Discord account in game under Account first, then press Link \
			 Minecraft account again."
				.to_owned()
		}
	}
}

pub(crate) const NO_REPLY_IN_GAME: &str = "Marked as solved because we didn't hear back";
pub(crate) fn no_reply_hard_limit_line(limit_secs: u64) -> String {
	let days = limit_secs.div_ceil(24 * 60 * 60).max(1);
	if days == 1 {
		"Marked as solved 1 day after our last reply".to_owned()
	} else {
		format!("Marked as solved {days} days after our last reply")
	}
}

pub(crate) fn likely_cause(cause: &str, fix: &str) -> String {
	format!("If it's still happening, it's probably {cause}. Try {fix}, or reply here.")
}

pub(crate) fn likely_cause_dropped(check: &str) -> String {
	format!(
		"The likely cause from the agent's notes was left out of the no-reply message. \
		 It failed the reply checks ({check})."
	)
}

pub(crate) fn handover_asked(name: &str, number: i64) -> String {
	format!("{name} asked you to hand over ticket #{number}.")
}

pub(crate) fn handed_over(name: &str, number: i64) -> String {
	format!("{name} handed ticket #{number} over to you.")
}

pub(crate) fn helper_replied(name: &str, number: i64) -> String {
	format!("{name} replied to the player on your ticket #{number}.")
}

pub(crate) fn handover_kept(name: &str, number: i64) -> String {
	format!("{name} is keeping ticket #{number}.")
}

pub(crate) fn staff_solved_bug_filed(name: &str) -> String {
	format!("{name} marked this as solved: bug filed")
}

pub(crate) const MERGED_BODY: &str =
	"This was the same problem, so the team joined the two tickets.";
pub(crate) const REPLIES_GO_THERE: &str = "Replies go there now.";

pub(crate) fn merged_heading(number: i64) -> String { format!("Merged into #{number}") }

pub(crate) fn merged_in_game(number: i64) -> String {
	format!(
		"{}\n{MERGED_BODY} {REPLIES_GO_THERE}",
		merged_heading(number)
	)
}

pub(crate) fn moved_to_new_ticket(name: &str, count: usize, number: i64) -> String {
	let messages = if count == 1 { "message" } else { "messages" };
	format!("{name} moved {count} {messages} to a new ticket, #{number}")
}

pub(crate) fn moved_to_new_ticket_discord(name: &str, count: usize, number: i64) -> String {
	format!(
		"{}. Replies about it come here too.",
		moved_to_new_ticket(name, count, number)
	)
}

pub(crate) fn moved_to_new_ticket_elsewhere(
	name: &str,
	count: usize,
	number: i64
) -> String {
	format!(
		"{}. You'll get replies about it in game and in the launcher.",
		moved_to_new_ticket(name, count, number)
	)
}

pub(crate) fn split_from(number: i64) -> String { format!("Split from ticket #{number}") }
pub(crate) const OS_WINDOWS: &str = "Windows";
pub(crate) const OS_MACOS: &str = "macOS";
pub(crate) const OS_LINUX: &str = "Linux";
pub(crate) const LAUNCHER_ONECLIENT: &str = "OneClient";
pub(crate) const LAUNCHER_VANILLA: &str = "Minecraft Launcher";

pub(crate) fn release_modrinth(project: &str, version: &str) -> String {
	format!("The fix is out in {project} {version}. Update it and restart the game.")
}

pub(crate) const RELEASE_BUNDLES: &str = "The fix is out. Restart OneClient to get it.";

pub(crate) fn release_github(version: &str) -> String {
	format!("The fix is out in OneClient {version}. Restart OneClient to update.")
}

pub(crate) const RELEASE_SELF: &str = "It's fixed on our side. Nothing to update.";
pub(crate) const RELEASE_NONE: &str = "It's fixed. Reply here if you still see it.";
pub(crate) const ISSUE_NOT_PLANNED: &str = "The developers decided not to change this. \
                                            Reply here if it's still a problem for you.";
pub(crate) const RELEASE_TEST_BUILD: &str =
	"Restart OneClient too, so the release replaces the test build.";

pub(crate) fn test_build_sent(name: &str, file: &str, page_url: Option<&str>) -> String {
	match page_url {
		Some(url) => format!("{name} sent a test build: {file}\nDownload it here: {url}"),
		None => format!("{name} sent a test build: {file}")
	}
}

pub(crate) fn test_build_bad(file: &str, project: &str, version: Option<&str>) -> String {
	match version {
		Some(version) => format!(
			"This test build has a problem. Remove {file} and put {project} {version} \
			 back. The developer will send a new one here."
		),
		None => format!(
			"This test build has a problem. Remove {file} and put back the {project} \
			 version you had before. The developer will send a new one here."
		)
	}
}

pub(crate) const TEST_BUILD_TEAM: &str = "The Polyfrost team";

pub(crate) fn known_workaround(workaround: &str) -> String {
	format!("While the developers work on a fix, this may help: {workaround}")
}

pub(crate) fn incident_fixed(project: &str, version: &str) -> String {
	format!(
		"Fixed in {project} {version}. Update and it should be gone. Reply here if it \
		 isn't."
	)
}

pub(crate) const INCIDENT_FIXED_PLAIN: &str =
	"It's fixed. Update and it should be gone. Reply here if it isn't.";
pub(crate) const INCIDENT_PUBLIC: &str = "We know about this one and are working on a \
                                          fix. We'll message you here when it's out.";
pub(crate) const INCIDENT_MINE: &str = "This is my problem";
pub(crate) const INCIDENT_NOT_MINE: &str = "It's something else";
pub(crate) const INCIDENT_JOINED: &str =
	"Thanks. We'll message you here when the fix is out.";
pub(crate) const INCIDENT_LEFT: &str = "Got it. We'll treat this as a separate problem.";
pub(crate) const INCIDENT_FIX_ASK_TITLE: &str = "Mark the incident fixed?";

pub(crate) fn incident_fix_ask(title: &str) -> String {
	format!(
		"The GitHub issue for \"{title}\" was closed. Mark the incident fixed once the \
		 fix is released."
	)
}

pub(crate) fn incident_banner(
	title: &str,
	message: &str,
	status_url: Option<&str>
) -> String {
	match status_url {
		Some(url) => format!("Known issue: {title}\n{message}\nStatus: {url}"),
		None => format!("Known issue: {title}\n{message}")
	}
}

pub(crate) fn snooze_ended(number: i64) -> String {
	format!("Ticket #{number} is back from snooze.")
}

pub(crate) const SNOOZE_ENDED: &str = "Snooze ended.";
pub(crate) const SNOOZE_ENDED_REOPENED: &str = "Snooze ended. The ticket is open again.";

pub(crate) fn tracked_release_reached(
	key: &str,
	version: &str,
	reopened: bool
) -> String {
	if reopened {
		format!(
			"The release for {key} ({version}) reached the player. The ticket is open \
			 again."
		)
	} else {
		format!("The release for {key} ({version}) reached the player.")
	}
}

pub(crate) const ROOT_CAUSE_LINE: &str = "Find the root cause, not a workaround or a \
                                          fix for just this player. Describe it \
                                          plainly; you don't need to propose a fix.";

pub(crate) const SCREEN_WITHHELD_MESSAGE: &str = "[message withheld by screening]";

pub(crate) const SCREEN_WITHHELD: &str = "[withheld by screening]";

pub(crate) const AGENT_RELEASED: &str =
	"The agent was turned off for this ticket, so it's up for grabs now.";

pub(crate) fn request_declined(kind: &str) -> String {
	format!("The player declined the request for {kind}.")
}

pub(crate) const SPARK_SENT_TO_GAME: &str =
	"I've sent a request to your game. Click Start there and play like you normally do.";
pub(crate) const SPARK_OPEN_GAME: &str = "Open the game and it'll ask you there.";
pub(crate) const SPARK_RECEIVED: &str = "Got your spark profile, thanks.";
pub(crate) const SPARK_MANUAL: &str =
	"Please send us a spark profile. In game, run `/sparkc profiler start --thread * \
	 --timeout 60` while it lags, with menus closed, and play like you normally do. \
	 After 60 seconds spark posts a link in chat. Send that link here.";

pub(crate) const ATTACH_THESE: &str = "Please attach these to this DM:";

pub(crate) fn attach_one(file: &str) -> String {
	format!("Please attach {file} to this DM.")
}

pub(crate) const FILE_LATEST_LOG: &str = "your `latest.log` from the `logs` folder";
pub(crate) const FILE_CRASH_REPORT: &str = "the newest file in the `crash-reports` folder";
pub(crate) const FILE_HS_ERR: &str =
	"the newest `hs_err_pid` file, in the game folder or its `crash-reports` folder";
pub(crate) const FILE_LAUNCHER_LOG: &str = "your launcher's newest log file";

pub(crate) const OPEN_GAME_FOLDER: &str = "To open your game folder:";
pub(crate) const OPEN_LAUNCHER_LOGS: &str = "To find the launcher's log:";

pub(crate) const OPEN_PATH_WINDOWS: &str = "Press Win+R, paste the path and press Enter.";
pub(crate) const OPEN_PATH_MACOS: &str = "In Finder, press Cmd+Shift+G and paste the path.";
pub(crate) const OPEN_PATH_LINUX: &str = "Open the path in your file manager.";

pub(crate) const PATH_GAME_ONECLIENT: [&str; 3] = [
	"`%APPDATA%\\Polyfrost\\OneClient\\clusters`, then your instance's folder",
	"`~/Library/Application Support/Polyfrost/OneClient/clusters`, then your instance's \
	 folder",
	"`~/.local/share/Polyfrost/OneClient/clusters`, then your instance's folder"
];
pub(crate) const PATH_GAME_VANILLA: [&str; 3] = [
	"`%APPDATA%\\.minecraft`",
	"`~/Library/Application Support/minecraft`",
	"`~/.minecraft`"
];
pub(crate) const PATH_LAUNCHER_ONECLIENT: [&str; 3] = [
	"`%APPDATA%\\Polyfrost\\OneClient\\logs`",
	"`~/Library/Application Support/Polyfrost/OneClient/logs`",
	"`~/.local/share/Polyfrost/OneClient/logs`"
];
pub(crate) const PATH_LAUNCHER_VANILLA: [&str; 3] = [
	"`launcher_log.txt` in `%APPDATA%\\.minecraft`",
	"`launcher_log.txt` in `~/Library/Application Support/minecraft`",
	"`launcher_log.txt` in `~/.minecraft`"
];

pub(crate) const REQUEST_MOD_LIST: &str = "Please send us your mod list. Your \
                                           `latest.log` lists every mod, so attaching \
                                           it to this DM works.";

pub(crate) const REQUEST_SCREENSHOT: &str =
	"Please attach a screenshot of the problem to this DM.";

pub(crate) const WRONG_FILE_IMAGE: &str =
	"That's a picture, but we asked for a log file. Please attach the file itself.";
pub(crate) const WRONG_FILE_LAUNCHER_LOG: &str =
	"That's the launcher's log, but we asked for the game's log. Please attach that too.";
pub(crate) const WRONG_FILE_GAME_LOG: &str =
	"That's the game's log, but we asked for the launcher's log. Please attach that too.";
pub(crate) const WRONG_FILE_OTHER_LAUNCHER: &str =
	"That log is from a different launcher. Please send the OneClient launcher's log.";

pub(crate) fn request_kind_label(kind: &str) -> &'static str {
	match kind {
		"latest_log" => "latest log",
		"crash_report" => "crash report",
		"launcher_log" => "launcher log",
		"hs_err" => "hs_err log",
		"spark_profile" => "spark profile",
		"screenshot" => "screenshot",
		"mod_list" => "mod list",
		_ => "file"
	}
}

#[cfg(test)]
mod tests {
	use super::{
		join_numbers,
		open_tickets_press,
		plain_wait,
		too_many_files,
		wrong_types
	};

	#[test]
	fn ticket_lists_read_naturally() {
		assert_eq!(join_numbers(&[4821]), "#4821");
		assert_eq!(join_numbers(&[4821, 4830, 4833]), "#4821, #4830 and #4833");
		assert_eq!(
			open_tickets_press(&[4900, 4903, 4911]),
			"You already have 3 open tickets, #4900, #4903 and #4911. Reply to one of \
			 them in your DM with Polyfrost Support."
		);
	}

	#[test]
	fn file_refusals_match_the_spec_wording() {
		assert_eq!(
			too_many_files(7, 5),
			"You sent 7 files in one message, and I can take 5. I added the first 5. \
			 Send the other 2 in a new message."
		);
		let text = wrong_types(&["mods.zip".to_owned(), "a.exe".to_owned()], 2);
		assert!(text.starts_with(
			"I couldn't add 2 of your files:\nmods.zip isn't a file type we accept."
		));
		assert!(text.contains("The other 2 got through."));
	}

	#[test]
	fn waits_round_up() {
		assert_eq!(plain_wait(1), "a minute");
		assert_eq!(plain_wait(61), "2 minutes");
		assert_eq!(plain_wait(3600), "an hour");
		assert_eq!(plain_wait(3601), "2 hours");
	}
}
