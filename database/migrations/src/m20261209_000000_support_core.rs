use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const TYPES: &[(&str, &[&str])] = &[
	("support_ticket_status", &[
		"open", "pending", "on_hold", "resolved", "closed"
	]),
	("support_channel", &[
		"discord", "ingame", "launcher", "panel"
	]),
	("support_assignment", &["agent", "claimed", "assigned"]),
	("support_resolution", &[
		"fixed",
		"answered",
		"user_error",
		"third_party_mod",
		"player_setup",
		"unsupported",
		"self_resolved",
		"duplicate",
		"known_issue",
		"bug_filed",
		"no_reply",
		"wont_fix",
		"not_support",
		"spam"
	]),
	("support_author_kind", &[
		"contact", "staff", "system", "auto", "agent"
	]),
	("support_message_delivery", &["sent", "held", "dropped"]),
	("support_draft_state", &["pending", "sent", "superseded"]),
	("support_choice_outcome", &[
		"same",
		"new",
		"timeout_new",
		"reopened_elsewhere",
		"closed_new"
	]),
	("support_choice_source", &["dm", "panel"]),
	("support_attachment_kind", &[
		"log",
		"crash_report",
		"screenshot",
		"file"
	]),
	("support_attachment_storage", &["stored", "discord_ref"]),
	("support_delivery_kind", &[
		"deliver", "edit", "delete", "refresh", "panel"
	]),
	("support_delivery_status", &["pending", "sent", "failed"]),
	("support_read_via", &["panel", "mcp"])
];

const UP: &[&str] = &[
	"CREATE TABLE support_contacts (
		id uuid PRIMARY KEY,
		user_id integer UNIQUE REFERENCES \"user\"(id) ON DELETE CASCADE,
		discord_user_id text UNIQUE,
		display_name text NOT NULL DEFAULT '',
		blocked_until timestamptz,
		block_reason text,
		discord_dm_channels jsonb NOT NULL DEFAULT '{}',
		agent_cutoff_until timestamptz,
		link_notice jsonb,
		panel_greeting jsonb,
		launcher_notifications boolean NOT NULL DEFAULT true,
		created_at timestamptz NOT NULL DEFAULT now(),
		CHECK (user_id IS NOT NULL OR discord_user_id IS NOT NULL)
	)",
	"CREATE TABLE support_tickets (
		id uuid PRIMARY KEY,
		number bigserial NOT NULL UNIQUE,
		contact_id uuid NOT NULL REFERENCES support_contacts(id) ON DELETE CASCADE,
		slot smallint CHECK (slot BETWEEN 1 AND 3),
		status support_ticket_status NOT NULL DEFAULT 'open',
		category text,
		subject text NOT NULL DEFAULT '',
		source support_channel NOT NULL,
		assignee_id integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		assignment support_assignment,
		agent_paused_until timestamptz,
		agent_paused_by integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		rating smallint CHECK (rating IN (-1, 1)),
		assigned_by_id integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		owned_at timestamptz,
		owner_last_reply_at timestamptz,
		up_for_grabs_since timestamptz,
		priority smallint NOT NULL DEFAULT 0,
		language text,
		tags text[] NOT NULL DEFAULT '{}',
		previous_ticket_id uuid REFERENCES support_tickets(id) ON DELETE SET NULL,
		client_info jsonb,
		project_ids uuid[] NOT NULL DEFAULT '{}',
		resolution support_resolution,
		resolution_detail text,
		incident_id uuid,
		snoozed_until timestamptz,
		snooze_release jsonb,
		escalated_at timestamptz,
		suggested_resolution support_resolution,
		ai_disclosed boolean NOT NULL DEFAULT false,
		log_summary jsonb,
		agent_notes text,
		persona text,
		solve_check jsonb,
		info_gathering_since timestamptz,
		idempotency_key text,
		pending_since timestamptz,
		reminded_at timestamptz,
		last_reply_at timestamptz,
		greeting_hold_at timestamptz,
		unreachable_at timestamptz,
		created_at timestamptz NOT NULL DEFAULT now(),
		updated_at timestamptz NOT NULL DEFAULT now(),
		first_response_at timestamptz,
		resolved_at timestamptz,
		closed_at timestamptz
	)",
	"CREATE INDEX support_tickets_status_updated ON support_tickets (status, updated_at)",
	"CREATE INDEX support_tickets_assignee_status ON support_tickets (assignee_id, \
	 status)",
	"CREATE INDEX support_tickets_contact_created ON support_tickets (contact_id, \
	 created_at DESC)",
	"CREATE INDEX support_tickets_incident ON support_tickets (incident_id)",
	"CREATE INDEX support_tickets_tags ON support_tickets USING GIN (tags)",
	"CREATE INDEX support_tickets_projects ON support_tickets USING GIN (project_ids)",
	"CREATE UNIQUE INDEX support_tickets_contact_slot ON support_tickets (contact_id, \
	 slot)
		WHERE status <> 'closed' AND slot IS NOT NULL",
	"CREATE UNIQUE INDEX support_tickets_contact_idempotency ON support_tickets \
	 (contact_id, idempotency_key)
		WHERE idempotency_key IS NOT NULL",
	"CREATE TABLE support_dm_choices (
		id uuid PRIMARY KEY,
		ticket_id uuid NOT NULL REFERENCES support_tickets(id) ON DELETE CASCADE,
		contact_id uuid NOT NULL REFERENCES support_contacts(id) ON DELETE CASCADE,
		slot smallint NOT NULL CHECK (slot BETWEEN 1 AND 3),
		prompt_discord_message_id text,
		created_at timestamptz NOT NULL DEFAULT now(),
		outcome support_choice_outcome,
		result_ticket_id uuid REFERENCES support_tickets(id) ON DELETE SET NULL,
		refusal text,
		decided_at timestamptz,
		source support_choice_source NOT NULL DEFAULT 'dm'
	)",
	"CREATE UNIQUE INDEX support_dm_choices_waiting ON support_dm_choices (contact_id, \
	 slot)
		WHERE outcome IS NULL",
	"CREATE UNIQUE INDEX support_dm_choices_unused_panel ON support_dm_choices \
	 (contact_id, slot)
		WHERE source = 'panel' AND result_ticket_id IS NULL AND refusal IS NULL",
	"CREATE TABLE support_messages (
		id bigserial PRIMARY KEY,
		ticket_id uuid NOT NULL REFERENCES support_tickets(id) ON DELETE CASCADE,
		author_kind support_author_kind NOT NULL,
		agent_run_id uuid,
		author_user_id integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		channel support_channel NOT NULL,
		content text NOT NULL,
		internal boolean NOT NULL DEFAULT false,
		to_agent boolean NOT NULL DEFAULT false,
		macro_id uuid,
		discord_message_id text UNIQUE,
		idempotency_key text,
		delivery support_message_delivery NOT NULL DEFAULT 'sent',
		draft_actions jsonb,
		draft_state support_draft_state,
		awaiting_choice boolean NOT NULL DEFAULT false,
		choice_id uuid REFERENCES support_dm_choices(id) ON DELETE SET NULL,
		created_at timestamptz NOT NULL DEFAULT now(),
		queued_at timestamptz,
		edited_at timestamptz,
		deleted_at timestamptz,
		CHECK (NOT to_agent OR internal)
	)",
	"CREATE INDEX support_messages_ticket ON support_messages (ticket_id, id)",
	"CREATE UNIQUE INDEX support_messages_ticket_idempotency ON support_messages \
	 (ticket_id, idempotency_key)
		WHERE idempotency_key IS NOT NULL",
	"CREATE INDEX support_messages_choice ON support_messages (choice_id) WHERE \
	 choice_id IS NOT NULL",
	"CREATE TABLE support_queued_messages (
		id bigserial PRIMARY KEY,
		contact_id uuid NOT NULL REFERENCES support_contacts(id) ON DELETE CASCADE,
		ticket_id uuid NOT NULL REFERENCES support_tickets(id) ON DELETE CASCADE,
		channel support_channel NOT NULL,
		discord_message_id text UNIQUE,
		idempotency_key text,
		content text NOT NULL,
		attachments jsonb NOT NULL DEFAULT '[]',
		created_at timestamptz NOT NULL DEFAULT now(),
		edited_at timestamptz,
		deleted_at timestamptz
	)",
	"CREATE INDEX support_queued_messages_contact ON support_queued_messages \
	 (contact_id, id)",
	"CREATE UNIQUE INDEX support_queued_messages_contact_idempotency ON \
	 support_queued_messages (contact_id, idempotency_key)
		WHERE idempotency_key IS NOT NULL",
	"CREATE TABLE support_uploads (
		id uuid PRIMARY KEY,
		contact_id uuid NOT NULL REFERENCES support_contacts(id) ON DELETE CASCADE,
		kind support_attachment_kind NOT NULL,
		file_name text NOT NULL,
		content_type text NOT NULL,
		size_bytes bigint NOT NULL,
		redaction_version text,
		s3_key text NOT NULL,
		created_at timestamptz NOT NULL DEFAULT now()
	)",
	"CREATE INDEX support_uploads_created ON support_uploads (created_at)",
	"CREATE TABLE support_attachments (
		id uuid PRIMARY KEY,
		message_id bigint NOT NULL REFERENCES support_messages(id) ON DELETE CASCADE,
		kind support_attachment_kind NOT NULL,
		storage support_attachment_storage NOT NULL DEFAULT 'stored',
		s3_key text,
		file_name text NOT NULL,
		content_type text NOT NULL,
		size_bytes bigint NOT NULL,
		discord_channel_id text,
		discord_message_id text,
		discord_attachment_id text,
		discord_url text,
		discord_url_expires_at timestamptz,
		parsed_at timestamptz,
		gone_at timestamptz,
		redacted boolean NOT NULL DEFAULT false,
		redaction_version text,
		created_at timestamptz NOT NULL DEFAULT now()
	)",
	"CREATE INDEX support_attachments_message ON support_attachments (message_id)",
	"CREATE INDEX support_attachments_discord ON support_attachments \
	 (discord_message_id)
		WHERE discord_message_id IS NOT NULL",
	"CREATE TABLE support_events (
		id bigserial PRIMARY KEY,
		ticket_id uuid NOT NULL REFERENCES support_tickets(id) ON DELETE CASCADE,
		actor_user_id integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		kind text NOT NULL,
		data jsonb NOT NULL DEFAULT '{}',
		created_at timestamptz NOT NULL DEFAULT now()
	)",
	"CREATE INDEX support_events_ticket ON support_events (ticket_id, id)",
	"CREATE INDEX support_events_kind ON support_events (kind, created_at)",
	"CREATE TABLE support_deliveries (
		id uuid PRIMARY KEY,
		slot smallint NOT NULL CHECK (slot BETWEEN 1 AND 3),
		discord_user_id text,
		kind support_delivery_kind NOT NULL,
		payload jsonb NOT NULL,
		message_id bigint REFERENCES support_messages(id) ON DELETE SET NULL,
		ticket_id uuid REFERENCES support_tickets(id) ON DELETE SET NULL,
		status support_delivery_status NOT NULL DEFAULT 'pending',
		attempts integer NOT NULL DEFAULT 0,
		last_error text,
		next_attempt_at timestamptz NOT NULL DEFAULT now(),
		created_at timestamptz NOT NULL DEFAULT now(),
		acked_at timestamptz,
		CHECK (discord_user_id IS NOT NULL OR kind = 'panel')
	)",
	"CREATE INDEX support_deliveries_pending ON support_deliveries (slot, \
	 discord_user_id, created_at)
		WHERE status = 'pending'",
	"CREATE INDEX support_deliveries_discord_user ON support_deliveries \
	 (discord_user_id)",
	"CREATE INDEX support_deliveries_acked ON support_deliveries (acked_at) WHERE \
	 status <> 'pending'",
	"CREATE TABLE support_read_state (
		ticket_id uuid NOT NULL REFERENCES support_tickets(id) ON DELETE CASCADE,
		user_id integer NOT NULL REFERENCES \"user\"(id) ON DELETE CASCADE,
		last_read_message_id bigint NOT NULL,
		PRIMARY KEY (ticket_id, user_id)
	)",
	"CREATE TABLE support_read_log (
		id bigserial PRIMARY KEY,
		actor_user_id integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		via support_read_via NOT NULL,
		route text NOT NULL,
		ticket_ids uuid[] NOT NULL DEFAULT '{}',
		created_at timestamptz NOT NULL DEFAULT now()
	)",
	"CREATE INDEX support_read_log_created ON support_read_log (created_at)"
];

const DOWN: &[&str] = &[
	"DROP TABLE IF EXISTS support_read_log",
	"DROP TABLE IF EXISTS support_read_state",
	"DROP TABLE IF EXISTS support_deliveries",
	"DROP TABLE IF EXISTS support_events",
	"DROP TABLE IF EXISTS support_attachments",
	"DROP TABLE IF EXISTS support_uploads",
	"DROP TABLE IF EXISTS support_queued_messages",
	"DROP TABLE IF EXISTS support_messages",
	"DROP TABLE IF EXISTS support_dm_choices",
	"DROP TABLE IF EXISTS support_tickets",
	"DROP TABLE IF EXISTS support_contacts"
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		let db = manager.get_connection();
		for (name, values) in TYPES {
			let list = values
				.iter()
				.map(|value| format!("'{value}'"))
				.collect::<Vec<_>>()
				.join(", ");
			db.execute_unprepared(&format!("CREATE TYPE {name} AS ENUM ({list})"))
				.await?;
		}
		for statement in UP {
			db.execute_unprepared(statement).await?;
		}
		Ok(())
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		let db = manager.get_connection();
		for statement in DOWN {
			db.execute_unprepared(statement).await?;
		}
		for (name, _) in TYPES.iter().rev() {
			db.execute_unprepared(&format!("DROP TYPE IF EXISTS {name}"))
				.await?;
		}
		Ok(())
	}
}
