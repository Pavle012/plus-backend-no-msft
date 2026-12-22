use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"ALTER TABLE support_contacts ADD COLUMN IF NOT EXISTS discord_dm_channel_id text, \
	 ADD COLUMN IF NOT EXISTS active_ticket_id uuid REFERENCES support_tickets(id) ON \
	 DELETE SET NULL, ADD COLUMN IF NOT EXISTS new_ticket_at timestamptz, ADD COLUMN IF \
	 NOT EXISTS switcher_delivery_id uuid",
	"UPDATE support_contacts SET discord_dm_channel_id = COALESCE(discord_dm_channels \
	 ->> '1', discord_dm_channels ->> '2', discord_dm_channels ->> '3')",
	"UPDATE support_contacts SET panel_greeting = panel_greeting - 'slot' WHERE \
	 panel_greeting IS NOT NULL",
	"ALTER TABLE support_contacts DROP COLUMN IF EXISTS discord_dm_channels",
	"DROP INDEX IF EXISTS support_tickets_contact_slot",
	"ALTER TABLE support_tickets DROP COLUMN IF EXISTS slot",
	"ALTER TABLE support_messages DROP COLUMN IF EXISTS discord_slot",
	"ALTER TABLE support_queued_messages DROP CONSTRAINT IF EXISTS \
	 support_queued_messages_target",
	"ALTER TABLE support_queued_messages DROP COLUMN IF EXISTS discord_slot",
	"ALTER TABLE support_queued_messages ADD CONSTRAINT support_queued_messages_target \
	 CHECK (ticket_id IS NOT NULL OR opening IS NOT NULL OR channel = 'discord')",
	"DROP INDEX IF EXISTS support_dm_choices_waiting",
	"DROP INDEX IF EXISTS support_dm_choices_unused_panel",
	"DELETE FROM support_dm_choices WHERE source = 'panel'",
	"UPDATE support_messages SET awaiting_choice = false WHERE choice_id IN (SELECT id \
	 FROM support_dm_choices c WHERE c.outcome IS NULL AND EXISTS (SELECT 1 FROM \
	 support_dm_choices newer WHERE newer.contact_id = c.contact_id AND newer.outcome IS \
	 NULL AND newer.created_at > c.created_at))",
	"UPDATE support_dm_choices c SET outcome = 'same', result_ticket_id = c.ticket_id, \
	 decided_at = now() WHERE c.outcome IS NULL AND EXISTS (SELECT 1 FROM \
	 support_dm_choices newer WHERE newer.contact_id = c.contact_id AND newer.outcome IS \
	 NULL AND newer.created_at > c.created_at)",
	"ALTER TABLE support_dm_choices DROP COLUMN IF EXISTS slot, DROP COLUMN IF EXISTS \
	 source",
	"DROP TYPE IF EXISTS support_choice_source",
	"CREATE UNIQUE INDEX support_dm_choices_waiting ON support_dm_choices (contact_id) \
	 WHERE outcome IS NULL",
	"DROP INDEX IF EXISTS support_deliveries_pending",
	"ALTER TABLE support_deliveries DROP COLUMN IF EXISTS slot",
	"CREATE INDEX support_deliveries_pending ON support_deliveries (discord_user_id, \
	 created_at) WHERE status = 'pending'"
];

const DOWN: &[&str] = &[
	"DROP INDEX IF EXISTS support_deliveries_pending",
	"ALTER TABLE support_deliveries ADD COLUMN IF NOT EXISTS slot smallint NOT NULL \
	 DEFAULT 1 CHECK (slot BETWEEN 1 AND 3)",
	"CREATE INDEX support_deliveries_pending ON support_deliveries (slot, \
	 discord_user_id, created_at) WHERE status = 'pending'",
	"DROP INDEX IF EXISTS support_dm_choices_waiting",
	"CREATE TYPE support_choice_source AS ENUM ('dm', 'panel')",
	"ALTER TABLE support_dm_choices ADD COLUMN IF NOT EXISTS slot smallint NOT NULL \
	 DEFAULT 1 CHECK (slot BETWEEN 1 AND 3), ADD COLUMN IF NOT EXISTS source \
	 support_choice_source NOT NULL DEFAULT 'dm'",
	"CREATE UNIQUE INDEX support_dm_choices_waiting ON support_dm_choices (contact_id, \
	 slot) WHERE outcome IS NULL",
	"CREATE UNIQUE INDEX support_dm_choices_unused_panel ON support_dm_choices \
	 (contact_id, slot) WHERE source = 'panel' AND result_ticket_id IS NULL AND refusal \
	 IS NULL",
	"ALTER TABLE support_queued_messages DROP CONSTRAINT IF EXISTS \
	 support_queued_messages_target",
	"ALTER TABLE support_queued_messages ADD COLUMN IF NOT EXISTS discord_slot smallint \
	 CHECK (discord_slot BETWEEN 1 AND 3)",
	"UPDATE support_queued_messages SET discord_slot = 1 WHERE channel = 'discord'",
	"ALTER TABLE support_queued_messages ADD CONSTRAINT support_queued_messages_target \
	 CHECK (ticket_id IS NOT NULL OR opening IS NOT NULL OR discord_slot IS NOT NULL)",
	"ALTER TABLE support_messages ADD COLUMN IF NOT EXISTS discord_slot smallint CHECK \
	 (discord_slot BETWEEN 1 AND 3)",
	"ALTER TABLE support_tickets ADD COLUMN IF NOT EXISTS slot smallint CHECK (slot \
	 BETWEEN 1 AND 3)",
	"CREATE UNIQUE INDEX support_tickets_contact_slot ON support_tickets (contact_id, \
	 slot) WHERE status <> 'closed' AND slot IS NOT NULL",
	"ALTER TABLE support_contacts ADD COLUMN IF NOT EXISTS discord_dm_channels jsonb NOT \
	 NULL DEFAULT '{}'",
	"UPDATE support_contacts SET discord_dm_channels = jsonb_build_object('1', \
	 discord_dm_channel_id) WHERE discord_dm_channel_id IS NOT NULL",
	"ALTER TABLE support_contacts DROP COLUMN IF EXISTS discord_dm_channel_id, DROP \
	 COLUMN IF EXISTS active_ticket_id, DROP COLUMN IF EXISTS new_ticket_at, DROP COLUMN \
	 IF EXISTS switcher_delivery_id"
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		let db = manager.get_connection();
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
		Ok(())
	}
}
