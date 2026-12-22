use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"ALTER TABLE support_queued_messages ALTER COLUMN ticket_id DROP NOT NULL, ADD \
	 COLUMN opening jsonb, ADD COLUMN opens_ticket boolean NOT NULL DEFAULT false",
	"ALTER TABLE support_queued_messages ADD CONSTRAINT support_queued_messages_target \
	 CHECK (ticket_id IS NOT NULL OR opening IS NOT NULL OR discord_slot IS NOT NULL)"
];

const DOWN: &[&str] = &[
	"INSERT INTO support_storage_purges (s3_key) SELECT entry->'stored'->>'s3_key' FROM \
	 support_queued_messages queued CROSS JOIN LATERAL jsonb_array_elements(CASE WHEN \
	 jsonb_typeof(queued.attachments) = 'array' THEN queued.attachments ELSE '[]'::jsonb \
	 END) entry WHERE queued.ticket_id IS NULL AND entry->'stored'->>'s3_key' IS NOT NULL \
	 ON CONFLICT DO NOTHING",
	"DELETE FROM support_queued_messages WHERE ticket_id IS NULL",
	"ALTER TABLE support_queued_messages DROP CONSTRAINT IF EXISTS \
	 support_queued_messages_target",
	"ALTER TABLE support_queued_messages DROP COLUMN IF EXISTS opening, DROP COLUMN IF \
	 EXISTS opens_ticket, ALTER COLUMN ticket_id SET NOT NULL"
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
