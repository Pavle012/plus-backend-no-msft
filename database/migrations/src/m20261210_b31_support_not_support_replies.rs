use sea_orm_migration::{
	prelude::*,
	sea_orm::{DbBackend, Statement}
};

#[derive(DeriveMigrationName)]
pub struct Migration;

const NOT_SUPPORT: &str = r#"{"status":"resolved","resolution":"not_support"}"#;

const MACROS: &[&str] = &["Partnership criteria", "Suggestions go to #suggestions"];

const RULES: &[(&str, &str, &str)] = &[
	(
		"Feature ideas",
		r#"{"categories":["feature_request"]}"#,
		"Suggestions go to #suggestions"
	),
	(
		"Partnership requests",
		r#"{"categories":["partnership"]}"#,
		"Partnership criteria"
	)
];

const SET_ACTIONS: &str = "UPDATE support_macros SET actions = $2::jsonb, updated_at = \
                           now() WHERE name = $1 AND actions = $3::jsonb";

const INSERT_RULE: &str = "INSERT INTO support_rules (id, name, match, macro_id, mode) \
                           SELECT gen_random_uuid(), $1, $2::jsonb, (SELECT m.id FROM \
                           support_macros m WHERE m.name = $3 ORDER BY m.updated_at \
                           LIMIT 1), 'auto_reply'::support_rule_mode WHERE NOT EXISTS \
                           (SELECT 1 FROM support_rules WHERE name = $1)";

const DELETE_RULE: &str =
	"DELETE FROM support_rules WHERE name = $1 AND hits = 0 AND accepted = 0";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		let db = manager.get_connection();
		for name in MACROS {
			db.execute(Statement::from_sql_and_values(
				DbBackend::Postgres,
				SET_ACTIONS,
				[(*name).into(), NOT_SUPPORT.into(), "{}".into()]
			))
			.await?;
		}
		for (name, matcher, macro_name) in RULES {
			db.execute(Statement::from_sql_and_values(
				DbBackend::Postgres,
				INSERT_RULE,
				[(*name).into(), (*matcher).into(), (*macro_name).into()]
			))
			.await?;
		}
		Ok(())
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		let db = manager.get_connection();
		for (name, ..) in RULES {
			db.execute(Statement::from_sql_and_values(
				DbBackend::Postgres,
				DELETE_RULE,
				[(*name).into()]
			))
			.await?;
		}
		for name in MACROS {
			db.execute(Statement::from_sql_and_values(
				DbBackend::Postgres,
				SET_ACTIONS,
				[(*name).into(), "{}".into(), NOT_SUPPORT.into()]
			))
			.await?;
		}
		Ok(())
	}
}
