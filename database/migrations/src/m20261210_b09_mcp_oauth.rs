use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"CREATE TABLE oauth_clients (id uuid PRIMARY KEY, secret_hash text, auth_method \
	 text NOT NULL, name text NOT NULL, uri text, redirect_uris text[] NOT NULL, \
	 software_id text, software_version text, created_at timestamptz NOT NULL DEFAULT \
	 now(), last_used_at timestamptz)",
	"CREATE TABLE oauth_requests (id uuid PRIMARY KEY, client_id uuid NOT NULL \
	 REFERENCES oauth_clients(id) ON DELETE CASCADE, redirect_uri text NOT NULL, state \
	 text, code_challenge text NOT NULL, scope text NOT NULL, resource text, user_id \
	 integer REFERENCES \"user\"(id) ON DELETE CASCADE, code_hash text UNIQUE, \
	 created_at timestamptz NOT NULL DEFAULT now(), expires_at timestamptz NOT NULL)",
	"CREATE INDEX oauth_requests_expires ON oauth_requests (expires_at)",
	"CREATE TABLE oauth_grants (id uuid PRIMARY KEY, client_id uuid NOT NULL REFERENCES \
	 oauth_clients(id) ON DELETE CASCADE, user_id integer NOT NULL REFERENCES \
	 \"user\"(id) ON DELETE CASCADE, scope text NOT NULL, created_at timestamptz NOT \
	 NULL DEFAULT now(), last_used_at timestamptz NOT NULL DEFAULT now(), revoked_at \
	 timestamptz)",
	"CREATE INDEX oauth_grants_user ON oauth_grants (user_id)",
	"CREATE TABLE oauth_tokens (id uuid PRIMARY KEY, grant_id uuid NOT NULL REFERENCES \
	 oauth_grants(id) ON DELETE CASCADE, kind text NOT NULL CHECK (kind IN ('access', \
	 'refresh')), token_hash text NOT NULL UNIQUE, expires_at timestamptz NOT NULL, \
	 used_at timestamptz, created_at timestamptz NOT NULL DEFAULT now())",
	"CREATE INDEX oauth_tokens_grant ON oauth_tokens (grant_id)",
	"CREATE INDEX oauth_tokens_expires ON oauth_tokens (expires_at)"
];

const DOWN: &[&str] = &[
	"DROP TABLE IF EXISTS oauth_tokens",
	"DROP TABLE IF EXISTS oauth_grants",
	"DROP TABLE IF EXISTS oauth_requests",
	"DROP TABLE IF EXISTS oauth_clients"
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
