use entities::support_tickets;
use schemars::JsonSchema;
use serde::Serialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::api::support::{
	copy,
	settings::{PersonaArm, SupportAgentSettings}
};

const ARM_S: [&str; 3] = ["Support A", "Support B", "Support C"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(in crate::api) enum Arm {
	F,
	S
}

fn first_byte(id: Uuid) -> u8 { Sha256::digest(id.as_bytes())[0] }

pub(in crate::api) fn percentile(contact_id: Uuid, salt: &[u8]) -> u32 {
	let digest = Sha256::new()
		.chain_update(salt)
		.chain_update(contact_id.as_bytes())
		.finalize();
	u32::from(u16::from_be_bytes([digest[0], digest[1]])) % 100
}

pub(in crate::api) fn arm(contact_id: Uuid, test: bool) -> Arm {
	if test && first_byte(contact_id) & 1 == 1 {
		Arm::S
	} else {
		Arm::F
	}
}

pub(in crate::api) fn pick(
	contact_id: Uuid,
	ticket_id: Uuid,
	test: bool
) -> &'static str {
	from_arm(arm(contact_id, test), ticket_id)
}

fn from_arm(arm: Arm, ticket_id: Uuid) -> &'static str {
	match arm {
		Arm::F => copy::DEFAULT_PERSONA,
		Arm::S => ARM_S[usize::from(first_byte(ticket_id)) % ARM_S.len()]
	}
}

pub(in crate::api) fn chosen(
	agent: &SupportAgentSettings,
	contact_id: Uuid,
	ticket_id: Uuid
) -> &'static str {
	match agent.persona_arm {
		Some(PersonaArm::F) => from_arm(Arm::F, ticket_id),
		Some(PersonaArm::S) => from_arm(Arm::S, ticket_id),
		None => pick(contact_id, ticket_id, agent.persona_test)
	}
}

pub(in crate::api) fn personas(arm: Arm) -> Vec<&'static str> {
	match arm {
		Arm::F => vec![copy::DEFAULT_PERSONA],
		Arm::S => ARM_S.to_vec()
	}
}

pub(in crate::api) fn arm_of(persona: &str) -> Option<Arm> {
	if persona == copy::DEFAULT_PERSONA {
		Some(Arm::F)
	} else if ARM_S.contains(&persona) {
		Some(Arm::S)
	} else {
		None
	}
}

/// Whether this persona's agent replies go out on Discord one message per line.
pub(in crate::api) fn splits_lines(agent: &SupportAgentSettings, persona: &str) -> bool {
	agent.split_personas.iter().any(|name| name == persona)
}

pub(in crate::api) fn name(ticket: &support_tickets::Model) -> &str {
	ticket.persona.as_deref().unwrap_or(copy::DEFAULT_PERSONA)
}

#[cfg(test)]
mod tests {
	use uuid::Uuid;

	use super::{Arm, arm, arm_of, chosen, pick, splits_lines};
	use crate::api::support::settings::{PersonaArm, SupportAgentSettings};

	#[test]
	fn arms_split_by_contact_and_stay_put() {
		let contacts: Vec<Uuid> = (0..400u128).map(Uuid::from_u128).collect();
		let s = contacts
			.iter()
			.filter(|&&id| arm(id, true) == Arm::S)
			.count();
		assert!((120..=280).contains(&s));
		for &id in &contacts {
			assert_eq!(arm(id, true), arm(id, true));
			assert_eq!(arm(id, false), Arm::F);
			let persona = pick(id, Uuid::from_u128(7), true);
			assert_eq!(arm_of(persona), Some(arm(id, true)));
			assert_eq!(pick(id, Uuid::from_u128(9), false), "Frost");
		}
		assert_eq!(arm_of("Wyvest"), None);
	}

	#[test]
	fn a_picked_arm_wins_over_the_test() {
		let mut agent = SupportAgentSettings {
			persona_arm: Some(PersonaArm::F),
			..Default::default()
		};
		for id in (0..50u128).map(Uuid::from_u128) {
			assert_eq!(chosen(&agent, id, id), "Frost");
		}
		agent.persona_arm = Some(PersonaArm::S);
		for id in (0..50u128).map(Uuid::from_u128) {
			assert_eq!(arm_of(chosen(&agent, id, id)), Some(Arm::S));
		}
	}

	#[test]
	fn only_listed_personas_split_their_replies() {
		let mut agent = SupportAgentSettings::default();
		for persona in ["Support A", "Support B", "Support C"] {
			assert!(splits_lines(&agent, persona));
		}
		assert!(!splits_lines(&agent, "Frost"));
		assert!(!splits_lines(&agent, "support a"));
		agent.split_personas.clear();
		assert!(!splits_lines(&agent, "Support A"));
	}
}
