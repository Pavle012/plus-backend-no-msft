use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"CREATE TABLE github_repos (
		id uuid PRIMARY KEY,
		github_id bigint NOT NULL UNIQUE,
		node_id text NOT NULL UNIQUE,
		owner text NOT NULL,
		name text NOT NULL,
		full_name text NOT NULL,
		private boolean NOT NULL DEFAULT false,
		archived boolean NOT NULL DEFAULT false,
		has_issues boolean NOT NULL DEFAULT true,
		installation_id bigint NOT NULL,
		project_id uuid REFERENCES support_projects(id) ON DELETE SET NULL,
		removed_at timestamptz,
		issues_synced_at timestamptz,
		access_synced_at timestamptz,
		created_at timestamptz NOT NULL DEFAULT now(),
		updated_at timestamptz NOT NULL DEFAULT now()
	)",
	"CREATE INDEX github_repos_full_name ON github_repos (lower(full_name))",
	"CREATE TABLE github_issues (
		id uuid PRIMARY KEY,
		repo_id uuid NOT NULL REFERENCES github_repos(id) ON DELETE CASCADE,
		github_id bigint NOT NULL UNIQUE,
		node_id text NOT NULL UNIQUE,
		number integer NOT NULL,
		title text NOT NULL,
		body text NOT NULL DEFAULT '',
		body_truncated boolean NOT NULL DEFAULT false,
		author_login text NOT NULL DEFAULT '',
		state text NOT NULL CHECK (state IN ('open', 'closed')),
		state_reason text,
		issue_type text,
		labels text[] NOT NULL DEFAULT '{}',
		assignee_logins text[] NOT NULL DEFAULT '{}',
		comments_count integer NOT NULL DEFAULT 0,
		support_issue_id uuid UNIQUE REFERENCES support_issues(id) ON DELETE SET NULL,
		project_id uuid REFERENCES support_projects(id) ON DELETE SET NULL,
		kind text NOT NULL DEFAULT 'bug' CHECK (kind IN ('crash', 'bug', 'other')),
		kind_source text NOT NULL DEFAULT 'default',
		has_repro boolean NOT NULL DEFAULT false,
		repro_source text,
		regression boolean NOT NULL DEFAULT false,
		regression_source text,
		github_created_at timestamptz NOT NULL,
		github_updated_at timestamptz NOT NULL,
		closed_at timestamptz,
		last_comment_at timestamptz,
		last_activity_at timestamptz NOT NULL,
		previous_refs jsonb NOT NULL DEFAULT '[]',
		gone_at timestamptz,
		gone_reason text CHECK (gone_reason IN ('deleted', 'transferred_out', 'repo_removed')),
		search tsvector NOT NULL DEFAULT ''::tsvector,
		synced_at timestamptz NOT NULL DEFAULT now(),
		created_at timestamptz NOT NULL DEFAULT now(),
		updated_at timestamptz NOT NULL DEFAULT now(),
		UNIQUE (repo_id, number)
	)",
	"CREATE INDEX github_issues_state_repo ON github_issues (state, repo_id)",
	"CREATE INDEX github_issues_project_state ON github_issues (project_id, state)",
	"CREATE INDEX github_issues_labels ON github_issues USING gin (labels)",
	"CREATE INDEX github_issues_assignees ON github_issues USING gin (assignee_logins)",
	"CREATE INDEX github_issues_search ON github_issues USING gin (search)",
	"CREATE INDEX github_issues_gone ON github_issues (gone_at) WHERE gone_at IS NOT NULL",
	"CREATE TABLE github_issue_prs (
		issue_id uuid NOT NULL REFERENCES github_issues(id) ON DELETE CASCADE,
		pr_github_id bigint NOT NULL,
		pr_repo_id uuid NOT NULL REFERENCES github_repos(id) ON DELETE CASCADE,
		pr_number integer NOT NULL,
		title text NOT NULL,
		state text NOT NULL CHECK (state IN ('open', 'draft', 'merged', 'closed')),
		url text NOT NULL,
		author_login text NOT NULL DEFAULT '',
		pr_updated_at timestamptz NOT NULL,
		PRIMARY KEY (issue_id, pr_github_id)
	)",
	"CREATE INDEX github_issue_prs_pr ON github_issue_prs (pr_github_id)",
	"CREATE TABLE issue_ai_guesses (
		issue_id uuid PRIMARY KEY REFERENCES github_issues(id) ON DELETE CASCADE,
		status text NOT NULL CHECK (status IN ('ok', 'failed', 'screened')),
		summary text,
		severity text CHECK (severity IN ('game_breaking', 'experience_breaking', 'minor')),
		data_loss_kinds text[] NOT NULL DEFAULT '{}',
		reason text,
		model text NOT NULL,
		prompt_version text NOT NULL,
		input_hash text,
		tokens_in integer NOT NULL DEFAULT 0,
		tokens_out integer NOT NULL DEFAULT 0,
		cost_usd double precision NOT NULL DEFAULT 0,
		created_at timestamptz NOT NULL DEFAULT now()
	)",
	"CREATE TABLE issue_overrides (
		issue_id uuid PRIMARY KEY REFERENCES github_issues(id) ON DELETE CASCADE,
		severity text CHECK (severity IN ('game_breaking', 'experience_breaking', 'minor')),
		data_loss_kinds text[],
		severity_note text,
		severity_by integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		severity_at timestamptz,
		has_repro boolean,
		has_repro_by integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		has_repro_at timestamptz,
		regression boolean,
		regression_by integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		regression_at timestamptz,
		pinned_at timestamptz,
		pinned_by integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		pin_note text,
		manual_band smallint CHECK (manual_band BETWEEN 0 AND 3),
		manual_band_by integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		manual_band_at timestamptz,
		manual_band_note text,
		updated_at timestamptz NOT NULL DEFAULT now()
	)",
	"CREATE TABLE issue_scores (
		issue_id uuid PRIMARY KEY REFERENCES github_issues(id) ON DELETE CASCADE,
		score double precision NOT NULL,
		computed_band smallint NOT NULL,
		band smallint NOT NULL,
		breakdown jsonb NOT NULL DEFAULT '[]',
		inputs jsonb NOT NULL DEFAULT '{}',
		settings_version integer NOT NULL,
		computed_at timestamptz NOT NULL DEFAULT now()
	)",
	"CREATE INDEX issue_scores_band_score ON issue_scores (band, score DESC)",
	"CREATE TABLE issue_events (
		id bigserial PRIMARY KEY,
		issue_id uuid NOT NULL REFERENCES github_issues(id) ON DELETE CASCADE,
		actor_user_id integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		via text NOT NULL CHECK (via IN ('panel', 'mcp', 'system')),
		client_name text,
		kind text NOT NULL,
		data jsonb NOT NULL DEFAULT '{}',
		created_at timestamptz NOT NULL DEFAULT now()
	)",
	"CREATE INDEX issue_events_issue ON issue_events (issue_id, id DESC)",
	"CREATE TABLE issue_saved_views (
		id uuid PRIMARY KEY,
		slug text NOT NULL UNIQUE,
		name text NOT NULL,
		owner_id integer REFERENCES \"user\"(id) ON DELETE CASCADE,
		built_in boolean NOT NULL DEFAULT false,
		filters jsonb NOT NULL DEFAULT '{}',
		sort text NOT NULL CHECK (sort IN ('score', 'newest', 'last_activity', 'oldest')),
		created_at timestamptz NOT NULL DEFAULT now(),
		updated_at timestamptz NOT NULL DEFAULT now()
	)",
	"CREATE INDEX issue_saved_views_owner ON issue_saved_views (owner_id)",
	"INSERT INTO issue_saved_views (id, slug, name, owner_id, built_in, filters, sort) VALUES
		(gen_random_uuid(), 'needs-you', 'Needs you', NULL, true,
			'{\"state\": \"all\", \"needs_you\": true}', 'oldest'),
		(gen_random_uuid(), 'next', 'What to work on next', NULL, true,
			'{\"state\": \"open\", \"no_open_pr\": true, \"my_projects\": true}', 'score'),
		(gen_random_uuid(), 'all-open', 'All open', NULL, true, '{\"state\": \"open\"}', 'score'),
		(gen_random_uuid(), 'drafts', 'Drafts', NULL, true, '{\"drafts\": true}', 'newest')",
	"CREATE TABLE issue_project_reach (
		project_id uuid PRIMARY KEY REFERENCES support_projects(id) ON DELETE CASCADE,
		players_30d integer NOT NULL,
		source text NOT NULL CHECK (source IN ('player_mod', 'oneclient_active', 'polyplus_active', 'manual')),
		computed_at timestamptz NOT NULL DEFAULT now()
	)",
	"CREATE TABLE staff_github_links (
		user_id integer PRIMARY KEY REFERENCES \"user\"(id) ON DELETE CASCADE,
		github_user_id bigint NOT NULL UNIQUE,
		github_login text NOT NULL,
		linked_at timestamptz NOT NULL DEFAULT now(),
		last_checked_at timestamptz NOT NULL DEFAULT now()
	)",
	"CREATE TABLE github_repo_access (
		repo_id uuid NOT NULL REFERENCES github_repos(id) ON DELETE CASCADE,
		github_user_id bigint NOT NULL,
		permission text NOT NULL CHECK (permission IN ('read', 'triage', 'write', 'maintain', 'admin')),
		synced_at timestamptz NOT NULL DEFAULT now(),
		PRIMARY KEY (repo_id, github_user_id)
	)",
	"CREATE INDEX github_repo_access_user ON github_repo_access (github_user_id)",
	"CREATE TABLE issue_guess_queue (
		issue_id uuid PRIMARY KEY REFERENCES github_issues(id) ON DELETE CASCADE,
		due_at timestamptz,
		reason text,
		attempts smallint NOT NULL DEFAULT 0,
		run_id uuid,
		input_hash text,
		ticket_guess_at timestamptz,
		updated_at timestamptz NOT NULL DEFAULT now()
	)",
	"CREATE INDEX issue_guess_queue_due ON issue_guess_queue (due_at) WHERE due_at IS NOT NULL",
	"CREATE TABLE issue_guess_runs (
		id uuid PRIMARY KEY,
		batch_id text,
		organization text,
		key_ref text,
		model text NOT NULL,
		status text NOT NULL CHECK (status IN ('live', 'submitted', 'ended', 'failed')),
		issue_ids uuid[] NOT NULL DEFAULT '{}',
		requests integer NOT NULL DEFAULT 0,
		retries integer NOT NULL DEFAULT 0,
		error text,
		created_at timestamptz NOT NULL DEFAULT now(),
		ended_at timestamptz
	)",
	"CREATE INDEX issue_guess_runs_created ON issue_guess_runs (created_at DESC)"
];

const DOWN: &[&str] = &[
	"DROP TABLE IF EXISTS issue_guess_runs",
	"DROP TABLE IF EXISTS issue_guess_queue",
	"DROP TABLE IF EXISTS github_repo_access",
	"DROP TABLE IF EXISTS staff_github_links",
	"DROP TABLE IF EXISTS issue_project_reach",
	"DROP TABLE IF EXISTS issue_saved_views",
	"DROP TABLE IF EXISTS issue_events",
	"DROP TABLE IF EXISTS issue_scores",
	"DROP TABLE IF EXISTS issue_overrides",
	"DROP TABLE IF EXISTS issue_ai_guesses",
	"DROP TABLE IF EXISTS github_issue_prs",
	"DROP TABLE IF EXISTS github_issues",
	"DROP TABLE IF EXISTS github_repos",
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
