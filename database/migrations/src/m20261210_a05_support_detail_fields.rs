use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"ALTER TABLE support_tickets ADD COLUMN agent_notes_updated_at timestamptz",
	"UPDATE support_tickets SET agent_notes_updated_at = updated_at WHERE agent_notes \
	 IS NOT NULL",
	"ALTER TABLE support_macros ADD COLUMN reviewed_by integer REFERENCES \"user\"(id) \
	 ON DELETE SET NULL",
	"ALTER TABLE support_rules ADD COLUMN updated_by integer REFERENCES \"user\"(id) ON \
	 DELETE SET NULL"
];

const DOWN: &[&str] = &[
	"ALTER TABLE support_rules DROP COLUMN IF EXISTS updated_by",
	"ALTER TABLE support_macros DROP COLUMN IF EXISTS reviewed_by",
	"ALTER TABLE support_tickets DROP COLUMN IF EXISTS agent_notes_updated_at"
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
