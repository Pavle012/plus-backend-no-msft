use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"CREATE TYPE report_place AS ENUM ('chat', 'dm', 'lfg', 'profile')",
	"ALTER TABLE reports ADD COLUMN place report_place, ADD COLUMN group_kind \
	 group_kind, ADD COLUMN group_name text",
	"UPDATE reports r SET group_kind = g.kind, group_name = g.name FROM groups g WHERE \
	 g.id = r.group_id",
	"UPDATE reports r SET place = (CASE WHEN r.lfg_card_id IS NOT NULL THEN 'lfg' WHEN \
	 r.group_kind = 'dm' THEN 'dm' WHEN r.group_kind IS NOT NULL OR EXISTS (SELECT 1 \
	 FROM report_messages m WHERE m.report_id = r.id) THEN 'chat' ELSE 'profile' \
	 END)::report_place",
	"ALTER TABLE reports ALTER COLUMN place SET NOT NULL"
];

const DOWN: &[&str] = &[
	"ALTER TABLE reports DROP COLUMN IF EXISTS place, DROP COLUMN IF EXISTS group_kind, \
	 DROP COLUMN IF EXISTS group_name",
	"DROP TYPE IF EXISTS report_place"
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
