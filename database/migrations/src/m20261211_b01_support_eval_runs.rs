use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] =
	&[
		"CREATE TABLE support_eval_runs (
		id uuid PRIMARY KEY,
		kind text NOT NULL CHECK (kind IN ('pre_launch', 'regression')),
		run_id uuid NOT NULL,
		token_id integer REFERENCES api_token(id) ON DELETE SET NULL,
		token_label text,
		ran_by text,
		prompt_version text NOT NULL,
		tickets integer NOT NULL,
		score double precision NOT NULL,
		baseline_version text,
		baseline_score double precision,
		passed boolean NOT NULL,
		results_url text,
		summary jsonb NOT NULL DEFAULT '{}'::jsonb,
		created_at timestamptz NOT NULL DEFAULT now()
	)",
		"CREATE INDEX support_eval_runs_kind_created ON support_eval_runs (kind, \
		 created_at 	 DESC)"
	];

const DOWN: &[&str] = &["DROP TABLE IF EXISTS support_eval_runs"];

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
