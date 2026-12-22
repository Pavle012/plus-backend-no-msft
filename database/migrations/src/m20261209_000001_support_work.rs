use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const TYPES: &[(&str, &[&str])] = &[
	("support_incident_status", &["active", "fixed", "closed"]),
	("support_request_kind", &[
		"latest_log",
		"crash_report",
		"launcher_log",
		"hs_err",
		"spark_profile",
		"screenshot",
		"mod_list"
	]),
	("support_request_status", &[
		"open",
		"fulfilled",
		"cancelled",
		"declined"
	]),
	("support_install_action", &[
		"downloaded",
		"installed",
		"removed"
	]),
	("support_watch_source", &[
		"staff",
		"agent",
		"test_build",
		"issue"
	]),
	("support_link_approval_status", &[
		"open",
		"approved",
		"denied",
		"expired",
		"cancelled"
	]),
	("support_rule_mode", &["suggest", "auto_reply"]),
	("support_review_source", &[
		"sample",
		"flag",
		"thumbs_down",
		"reopen"
	]),
	("support_turn_outcome", &[
		"replied", "noted", "held", "handoff", "error", "ack"
	]),
	("support_issue_state", &[
		"draft",
		"open",
		"closed_completed",
		"closed_not_planned",
		"closed_duplicate"
	])
];

const UP: &[&str] = &[
	"CREATE TABLE support_projects (
		id uuid PRIMARY KEY,
		slug text NOT NULL UNIQUE,
		name text NOT NULL,
		github_repo text,
		release_source text NOT NULL DEFAULT 'none' CHECK (
			release_source IN ('modrinth', 'github_releases', 'self', 'none', 'oneclient_bundles')
		),
		release_ref text,
		in_oneclient_bundles boolean NOT NULL DEFAULT false,
		mod_ids text[] NOT NULL DEFAULT '{}',
		keywords text[] NOT NULL DEFAULT '{}',
		maintainer_ids integer[] NOT NULL DEFAULT '{}',
		archived boolean NOT NULL DEFAULT false
	)",
	"CREATE TABLE support_incidents (
		id uuid PRIMARY KEY,
		title text NOT NULL,
		project_id uuid REFERENCES support_projects(id) ON DELETE SET NULL,
		status support_incident_status NOT NULL DEFAULT 'active',
		show_banner boolean NOT NULL DEFAULT true,
		outage boolean NOT NULL DEFAULT false,
		status_url text,
		public_message text NOT NULL,
		fix_message text,
		match jsonb NOT NULL DEFAULT '{}',
		github_issue_url text,
		fixed_in_version text,
		fixed_mod_id text,
		created_by integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		created_at timestamptz NOT NULL DEFAULT now(),
		fixed_at timestamptz,
		CHECK (show_banner OR NOT outage)
	)",
	"ALTER TABLE support_tickets ADD CONSTRAINT support_tickets_incident_fk
		FOREIGN KEY (incident_id) REFERENCES support_incidents(id) ON DELETE SET NULL",
	"CREATE TABLE support_staff_status (
		user_id integer PRIMARY KEY REFERENCES \"user\"(id) ON DELETE CASCADE,
		away_until timestamptz,
		away_note text,
		notify jsonb NOT NULL DEFAULT '{}'
	)",
	"CREATE TABLE support_push_subscriptions (
		id uuid PRIMARY KEY,
		user_id integer NOT NULL REFERENCES \"user\"(id) ON DELETE CASCADE,
		endpoint text NOT NULL UNIQUE,
		p256dh text NOT NULL,
		auth text NOT NULL,
		created_at timestamptz NOT NULL DEFAULT now(),
		last_used_at timestamptz
	)",
	"CREATE TABLE support_requests (
		id uuid PRIMARY KEY,
		ticket_id uuid NOT NULL REFERENCES support_tickets(id) ON DELETE CASCADE,
		kind support_request_kind NOT NULL,
		requested_by integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		agent_run_id uuid,
		status support_request_status NOT NULL DEFAULT 'open',
		attachment_id uuid REFERENCES support_attachments(id) ON DELETE SET NULL,
		spark_url text,
		created_at timestamptz NOT NULL DEFAULT now(),
		fulfilled_at timestamptz
	)",
	"CREATE INDEX support_requests_ticket ON support_requests (ticket_id)",
	"CREATE TABLE support_test_builds (
		id uuid PRIMARY KEY,
		ticket_id uuid NOT NULL REFERENCES support_tickets(id) ON DELETE CASCADE,
		project_id uuid NOT NULL REFERENCES support_projects(id),
		label text NOT NULL,
		s3_key text NOT NULL,
		file_name text NOT NULL,
		sha256 text NOT NULL,
		size_bytes bigint NOT NULL,
		uploaded_by integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		target_version text,
		mod_id text,
		bad boolean NOT NULL DEFAULT false,
		bad_reason text,
		released_at timestamptz,
		created_at timestamptz NOT NULL DEFAULT now(),
		expires_at timestamptz NOT NULL
	)",
	"CREATE INDEX support_test_builds_ticket ON support_test_builds (ticket_id)",
	"CREATE TABLE support_test_build_installs (
		id bigserial PRIMARY KEY,
		test_build_id uuid NOT NULL REFERENCES support_test_builds(id) ON DELETE CASCADE,
		contact_id uuid NOT NULL REFERENCES support_contacts(id) ON DELETE CASCADE,
		user_id integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		instance_id text,
		action support_install_action NOT NULL,
		reason text,
		updated_at timestamptz NOT NULL DEFAULT now()
	)",
	"CREATE INDEX support_test_build_installs_build ON support_test_build_installs \
	 (test_build_id, contact_id, instance_id)",
	"CREATE TABLE support_release_watches (
		id uuid PRIMARY KEY,
		ticket_id uuid NOT NULL REFERENCES support_tickets(id) ON DELETE CASCADE,
		project_id uuid NOT NULL REFERENCES support_projects(id),
		mod_id text,
		version text NOT NULL,
		message text,
		source support_watch_source NOT NULL,
		test_build_id uuid REFERENCES support_test_builds(id) ON DELETE CASCADE,
		created_at timestamptz NOT NULL DEFAULT now(),
		fired_at timestamptz
	)",
	"CREATE INDEX support_release_watches_unfired ON support_release_watches \
	 (project_id)
		WHERE fired_at IS NULL",
	"CREATE INDEX support_release_watches_ticket ON support_release_watches (ticket_id)",
	"CREATE TABLE support_link_approvals (
		id uuid PRIMARY KEY,
		ticket_id uuid NOT NULL REFERENCES support_tickets(id) ON DELETE CASCADE,
		message_id bigint NOT NULL REFERENCES support_messages(id) ON DELETE CASCADE,
		url text NOT NULL,
		host text NOT NULL,
		status support_link_approval_status NOT NULL DEFAULT 'open',
		decided_by integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		always_allow boolean NOT NULL DEFAULT false,
		created_at timestamptz NOT NULL DEFAULT now(),
		expires_at timestamptz NOT NULL,
		decided_at timestamptz
	)",
	"CREATE INDEX support_link_approvals_open ON support_link_approvals (expires_at)
		WHERE status = 'open'",
	"CREATE TABLE support_watchers (
		ticket_id uuid NOT NULL REFERENCES support_tickets(id) ON DELETE CASCADE,
		user_id integer NOT NULL REFERENCES \"user\"(id) ON DELETE CASCADE,
		PRIMARY KEY (ticket_id, user_id)
	)",
	"CREATE TABLE support_macros (
		id uuid PRIMARY KEY,
		name text NOT NULL,
		body text NOT NULL,
		category text,
		actions jsonb NOT NULL DEFAULT '{}',
		triage boolean NOT NULL DEFAULT false,
		kb_url text,
		owner_id integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		reviewed_at timestamptz,
		created_by integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		updated_at timestamptz NOT NULL DEFAULT now(),
		uses integer NOT NULL DEFAULT 0
	)",
	"CREATE TABLE support_rules (
		id uuid PRIMARY KEY,
		name text NOT NULL,
		enabled boolean NOT NULL DEFAULT true,
		match jsonb NOT NULL DEFAULT '{}',
		set jsonb,
		macro_id uuid REFERENCES support_macros(id) ON DELETE SET NULL,
		mode support_rule_mode NOT NULL DEFAULT 'suggest',
		hits integer NOT NULL DEFAULT 0,
		accepted integer NOT NULL DEFAULT 0,
		updated_at timestamptz NOT NULL DEFAULT now()
	)",
	"CREATE TABLE support_reviews (
		id uuid PRIMARY KEY,
		ticket_id uuid NOT NULL REFERENCES support_tickets(id) ON DELETE CASCADE,
		message_id bigint REFERENCES support_messages(id) ON DELETE SET NULL,
		source support_review_source NOT NULL,
		flag_kind text,
		note text,
		created_by integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		verdict text,
		fix_note text,
		reviewed_by integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		created_at timestamptz NOT NULL DEFAULT now(),
		reviewed_at timestamptz
	)",
	"CREATE TABLE support_release_notes (
		id uuid PRIMARY KEY,
		project_id uuid NOT NULL REFERENCES support_projects(id) ON DELETE CASCADE,
		version text NOT NULL,
		released_at timestamptz,
		body text,
		source_url text,
		fetched_at timestamptz NOT NULL DEFAULT now(),
		UNIQUE (project_id, version)
	)",
	"CREATE TABLE support_agent_turns (
		id uuid PRIMARY KEY,
		ticket_id uuid NOT NULL REFERENCES support_tickets(id) ON DELETE CASCADE,
		run_id uuid NOT NULL,
		model text,
		prompt_version text,
		started_at timestamptz NOT NULL DEFAULT now(),
		ended_at timestamptz,
		outcome support_turn_outcome,
		tokens_in bigint NOT NULL DEFAULT 0,
		tokens_out bigint NOT NULL DEFAULT 0,
		cost_usd double precision NOT NULL DEFAULT 0
	)",
	"CREATE UNIQUE INDEX support_agent_turns_lock ON support_agent_turns (ticket_id)
		WHERE ended_at IS NULL",
	"CREATE TABLE support_issues (
		id uuid PRIMARY KEY,
		project_id uuid REFERENCES support_projects(id) ON DELETE SET NULL,
		repo text NOT NULL,
		number integer,
		url text,
		title text NOT NULL,
		state support_issue_state NOT NULL DEFAULT 'draft',
		duplicate_of uuid REFERENCES support_issues(id) ON DELETE SET NULL,
		fields jsonb NOT NULL DEFAULT '{}',
		draft_reason text CHECK (draft_reason IN ('mode', 'cap', 'github_error')),
		fixed_in_version text,
		fixed_mod_id text,
		pr_url text,
		pr_state text,
		created_by integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		agent_run_id uuid,
		created_at timestamptz NOT NULL DEFAULT now(),
		filed_at timestamptz,
		closed_at timestamptz,
		gone_at timestamptz,
		gone_reason text CHECK (gone_reason IN ('deleted', 'transferred_out'))
	)",
	"CREATE UNIQUE INDEX support_issues_repo_number ON support_issues (repo, number)
		WHERE number IS NOT NULL",
	"CREATE TABLE support_ticket_issues (
		ticket_id uuid NOT NULL REFERENCES support_tickets(id) ON DELETE CASCADE,
		issue_id uuid NOT NULL REFERENCES support_issues(id) ON DELETE CASCADE,
		linked_by integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		agent_run_id uuid,
		created_at timestamptz NOT NULL DEFAULT now(),
		PRIMARY KEY (ticket_id, issue_id)
	)",
	"CREATE TABLE github_webhook_deliveries (
		delivery_id text PRIMARY KEY,
		event text NOT NULL,
		action text,
		received_at timestamptz NOT NULL DEFAULT now(),
		processed_at timestamptz,
		error text,
		payload jsonb
	)",
	"CREATE INDEX github_webhook_deliveries_unprocessed ON github_webhook_deliveries \
	 (received_at)
		WHERE processed_at IS NULL",
	"CREATE TABLE support_settings_history (
		id bigserial PRIMARY KEY,
		key text NOT NULL,
		before jsonb,
		after jsonb,
		actor_user_id integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		data jsonb,
		created_at timestamptz NOT NULL DEFAULT now()
	)",
	"CREATE INDEX support_settings_history_key ON support_settings_history (key, id)",
	"CREATE TABLE support_kb_articles (
		id uuid PRIMARY KEY,
		path text NOT NULL UNIQUE,
		title text NOT NULL,
		category text,
		keywords text[] NOT NULL DEFAULT '{}',
		body text NOT NULL DEFAULT '',
		last_commit_at timestamptz,
		confirmed_by integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		confirmed_at timestamptz
	)",
	"CREATE TABLE support_needs_you (
		id uuid PRIMARY KEY,
		kind text NOT NULL CHECK (kind IN ('fixed_version', 'duplicate_of', 'github_purge', \
	 'scan_data_removal')),
		issue_id uuid REFERENCES support_issues(id) ON DELETE CASCADE,
		ticket_id uuid REFERENCES support_tickets(id) ON DELETE SET NULL,
		project_id uuid REFERENCES support_projects(id) ON DELETE SET NULL,
		asked_at timestamptz NOT NULL DEFAULT now(),
		reasked_at timestamptz,
		done_at timestamptz,
		data jsonb
	)",
	"CREATE INDEX support_needs_you_open ON support_needs_you (kind) WHERE done_at IS \
	 NULL",
	"CREATE TABLE support_alerts (
		id uuid PRIMARY KEY,
		kind text NOT NULL,
		data jsonb NOT NULL DEFAULT '{}',
		created_at timestamptz NOT NULL DEFAULT now(),
		resolved_at timestamptz
	)",
	"CREATE INDEX support_alerts_open ON support_alerts (kind) WHERE resolved_at IS NULL"
];

const DOWN: &[&str] = &[
	"DROP TABLE IF EXISTS support_alerts",
	"DROP TABLE IF EXISTS support_needs_you",
	"DROP TABLE IF EXISTS support_kb_articles",
	"DROP TABLE IF EXISTS support_settings_history",
	"DROP TABLE IF EXISTS github_webhook_deliveries",
	"DROP TABLE IF EXISTS support_ticket_issues",
	"DROP TABLE IF EXISTS support_issues",
	"DROP TABLE IF EXISTS support_agent_turns",
	"DROP TABLE IF EXISTS support_release_notes",
	"DROP TABLE IF EXISTS support_reviews",
	"DROP TABLE IF EXISTS support_rules",
	"DROP TABLE IF EXISTS support_macros",
	"DROP TABLE IF EXISTS support_watchers",
	"DROP TABLE IF EXISTS support_link_approvals",
	"DROP TABLE IF EXISTS support_release_watches",
	"DROP TABLE IF EXISTS support_test_build_installs",
	"DROP TABLE IF EXISTS support_test_builds",
	"DROP TABLE IF EXISTS support_requests",
	"DROP TABLE IF EXISTS support_push_subscriptions",
	"DROP TABLE IF EXISTS support_staff_status",
	"ALTER TABLE support_tickets DROP CONSTRAINT IF EXISTS support_tickets_incident_fk",
	"DROP TABLE IF EXISTS support_incidents",
	"DROP TABLE IF EXISTS support_projects"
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
