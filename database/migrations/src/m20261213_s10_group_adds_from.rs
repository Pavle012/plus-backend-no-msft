use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"CREATE TYPE group_adds_from AS ENUM ('friends', 'friends_of_friends', 'nobody')",
	"ALTER TABLE social_settings ADD COLUMN group_adds_from group_adds_from NOT NULL \
	 DEFAULT 'friends'",
	"ALTER TABLE group_members ADD COLUMN added_by integer REFERENCES \"user\"(id) ON \
	 DELETE SET NULL"
];

const DOWN: &[&str] = &[
	"ALTER TABLE group_members DROP COLUMN IF EXISTS added_by",
	"ALTER TABLE social_settings DROP COLUMN IF EXISTS group_adds_from",
	"DROP TYPE IF EXISTS group_adds_from"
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
