use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"CREATE TYPE audit_via AS ENUM ('panel', 'mcp', 'api')",
	"CREATE TABLE admin_audit_events (id bigserial PRIMARY KEY, actor_user_id integer \
	 REFERENCES \"user\"(id) ON DELETE SET NULL, api_token_id integer REFERENCES \
	 api_token(id) ON DELETE SET NULL, via audit_via NOT NULL, client_name text, \
	 client_version text, tool text, method text NOT NULL, route text NOT NULL, target \
	 jsonb NOT NULL DEFAULT '{}'::jsonb, input jsonb NOT NULL DEFAULT '{}'::jsonb, status \
	 smallint NOT NULL, created_at timestamptz NOT NULL DEFAULT now())",
	"CREATE INDEX admin_audit_events_created ON admin_audit_events (created_at DESC, id)",
	"CREATE INDEX admin_audit_events_actor ON admin_audit_events (actor_user_id, id)",
	"CREATE INDEX admin_audit_events_via ON admin_audit_events (via, id)",
	"CREATE INDEX admin_audit_events_route ON admin_audit_events (route, id)"
];

const DOWN: &[&str] = &[
	"DROP TABLE IF EXISTS admin_audit_events",
	"DROP TYPE IF EXISTS audit_via"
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
