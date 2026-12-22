use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const TYPES: &[(&str, &[&str])] = &[
	("support_pointer_mode", &["shadow", "send"]),
	("support_pointer_status", &[
		"logged", "pending", "sent", "failed", "deleted"
	]),
	("support_pointer_actor", &["author", "staff"]),
	("support_example_label", &["yes", "no"]),
	("support_example_source", &[
		"seed",
		"not_a_question",
		"review"
	])
];

const UP: &[&str] = &[
	"CREATE TABLE support_pointer_examples (
		id uuid PRIMARY KEY,
		label support_example_label NOT NULL,
		text text NOT NULL,
		replied_to_text text,
		reply_to_author boolean NOT NULL DEFAULT false,
		source support_example_source NOT NULL,
		created_by integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		created_at timestamptz NOT NULL DEFAULT now(),
		CHECK (NOT reply_to_author OR replied_to_text IS NOT NULL)
	)",
	"CREATE TABLE support_pointer_replies (
		id uuid PRIMARY KEY,
		channel_id text NOT NULL,
		message_id text NOT NULL,
		author_discord_user_id text NOT NULL,
		author_name text NOT NULL,
		repost_bot_id text,
		content text,
		replied_to_content text,
		replied_to_author_discord_user_id text,
		replied_to_author_name text,
		author_names jsonb,
		replied_to_author_names jsonb,
		reply_to_author boolean NOT NULL DEFAULT false,
		score real NOT NULL,
		model_version text NOT NULL,
		mode support_pointer_mode NOT NULL,
		reply_message_id text,
		status support_pointer_status NOT NULL,
		open_pressed_at timestamptz,
		not_a_question_at timestamptz,
		not_a_question_by support_pointer_actor,
		example_id uuid REFERENCES support_pointer_examples(id) ON DELETE SET NULL,
		created_at timestamptz NOT NULL DEFAULT now()
	)",
	"CREATE INDEX support_pointer_replies_author ON support_pointer_replies \
	 (author_discord_user_id, created_at)",
	"CREATE INDEX support_pointer_replies_replied_to ON support_pointer_replies \
	 (replied_to_author_discord_user_id)
		WHERE replied_to_author_discord_user_id IS NOT NULL",
	"CREATE INDEX support_pointer_replies_created ON support_pointer_replies \
	 (created_at)",
	"ALTER TABLE api_token ADD COLUMN scopes text[] NOT NULL DEFAULT '{}'"
];

const DOWN: &[&str] = &[
	"ALTER TABLE api_token DROP COLUMN IF EXISTS scopes",
	"DROP TABLE IF EXISTS support_pointer_replies",
	"DROP TABLE IF EXISTS support_pointer_examples"
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		let db = manager.get_connection();
		for (name, values) in TYPES {
			let list = values
				.iter()
				.map(|value| format!("'{value}'"))
				.collect::<Vec<_>>()
				.join(", ");
			db.execute_unprepared(&format!("CREATE TYPE {name} AS ENUM ({list})"))
				.await?;
		}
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
		for (name, _) in TYPES.iter().rev() {
			db.execute_unprepared(&format!("DROP TYPE IF EXISTS {name}"))
				.await?;
		}
		Ok(())
	}
}
