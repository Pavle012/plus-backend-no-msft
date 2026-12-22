use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"CREATE TABLE support_data_exports (
		id uuid PRIMARY KEY,
		contact_id uuid NOT NULL REFERENCES support_contacts(id) ON DELETE CASCADE,
		requested_by integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		reason text NOT NULL,
		status text NOT NULL DEFAULT 'running' CHECK (status IN ('running', 'ready', \
	 'failed')),
		s3_key text,
		size_bytes bigint,
		created_at timestamptz NOT NULL DEFAULT now(),
		ready_at timestamptz,
		expires_at timestamptz,
		downloaded_at timestamptz
	)",
	"CREATE INDEX support_data_exports_contact ON support_data_exports (contact_id, \
	 created_at DESC)",
	"CREATE INDEX support_data_exports_expires ON support_data_exports (expires_at) \
	 WHERE expires_at IS NOT NULL"
];

const DOWN: &[&str] = &["DROP TABLE IF EXISTS support_data_exports"];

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
