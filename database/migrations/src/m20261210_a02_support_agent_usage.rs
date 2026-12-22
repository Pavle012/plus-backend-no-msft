use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"ALTER TABLE support_agent_turns ADD COLUMN key_ref text, ADD COLUMN log_bytes \
	 bigint NOT NULL DEFAULT 0, ADD COLUMN failed boolean NOT NULL DEFAULT false, ADD \
	 COLUMN replied boolean NOT NULL DEFAULT false",
	"CREATE INDEX support_agent_turns_started ON support_agent_turns (started_at)",
	"CREATE INDEX support_agent_turns_ended ON support_agent_turns (ended_at DESC) \
	 WHERE ended_at IS NOT NULL",
	"CREATE TABLE support_agent_usage (
		id bigserial PRIMARY KEY,
		run_id uuid NOT NULL,
		turn_id uuid REFERENCES support_agent_turns(id) ON DELETE SET NULL,
		organization text,
		model text NOT NULL,
		tokens_in bigint NOT NULL DEFAULT 0,
		tokens_out bigint NOT NULL DEFAULT 0,
		cost_usd double precision NOT NULL DEFAULT 0,
		created_at timestamptz NOT NULL DEFAULT now()
	)",
	"CREATE INDEX support_agent_usage_created ON support_agent_usage (created_at)",
	"CREATE INDEX support_agent_usage_turn ON support_agent_usage (turn_id) WHERE \
	 turn_id IS NOT NULL",
	"CREATE TABLE support_agent_keys (
		organization text PRIMARY KEY,
		empty_until timestamptz,
		updated_at timestamptz NOT NULL DEFAULT now()
	)"
];

const DOWN: &[&str] = &[
	"DROP TABLE IF EXISTS support_agent_keys",
	"DROP TABLE IF EXISTS support_agent_usage",
	"DROP INDEX IF EXISTS support_agent_turns_ended",
	"DROP INDEX IF EXISTS support_agent_turns_started",
	"ALTER TABLE support_agent_turns DROP COLUMN IF EXISTS replied, DROP COLUMN IF \
	 EXISTS failed, DROP COLUMN IF EXISTS log_bytes, DROP COLUMN IF EXISTS key_ref"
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
