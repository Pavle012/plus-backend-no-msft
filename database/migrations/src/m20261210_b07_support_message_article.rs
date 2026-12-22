use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"ALTER TABLE support_messages ADD COLUMN article_id uuid REFERENCES \
	 support_kb_articles(id) ON DELETE SET NULL",
	"CREATE INDEX support_messages_article ON support_messages (article_id) WHERE \
	 article_id IS NOT NULL"
];

const DOWN: &[&str] = &[
	"DROP INDEX IF EXISTS support_messages_article",
	"ALTER TABLE support_messages DROP COLUMN IF EXISTS article_id"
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
