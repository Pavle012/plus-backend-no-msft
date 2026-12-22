use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"CREATE TABLE support_agent_org_usage (
		organization text NOT NULL,
		day date NOT NULL,
		model text NOT NULL,
		uncached_input_tokens bigint NOT NULL DEFAULT 0,
		cache_creation_input_tokens bigint NOT NULL DEFAULT 0,
		cache_read_input_tokens bigint NOT NULL DEFAULT 0,
		output_tokens bigint NOT NULL DEFAULT 0,
		requests bigint NOT NULL DEFAULT 0,
		cost_usd double precision NOT NULL DEFAULT 0,
		list_cost_usd double precision NOT NULL DEFAULT 0,
		pulled_at timestamptz NOT NULL DEFAULT now(),
		PRIMARY KEY (organization, day, model)
	)",
	"CREATE INDEX support_agent_org_usage_day ON support_agent_org_usage (day)",
	"CREATE TABLE support_agent_org_pulls (
		organization text PRIMARY KEY,
		pulled_at timestamptz,
		refreshed_at timestamptz,
		covered_from date,
		failures integer NOT NULL DEFAULT 0,
		retry_at timestamptz,
		error text,
		updated_at timestamptz NOT NULL DEFAULT now()
	)"
];

const DOWN: &[&str] = &[
	"DROP TABLE IF EXISTS support_agent_org_pulls",
	"DROP TABLE IF EXISTS support_agent_org_usage"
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
