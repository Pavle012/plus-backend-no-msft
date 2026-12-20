use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const READS: &str = "group_message_reads";
const READS_MESSAGE_FK: &str = "group_message_reads_last_read_message_id_fkey";

/// Heartbeats rewrite these rows every minute. Free space on each page lets
/// them stay in place, which the query builder has no syntax for.
const HOT_TABLES: [&str; 2] = ["play_session", "daily_playtime"];

/// Name, table and columns of indexes no query uses.
const UNUSED: [(&str, &str, &[&str]); 5] = [
	(
		"idx_perf_report_cohort",
		"perf_report",
		&["minecraft_version", "loader", "reported_at"],
	),
	(
		"monthly_active_login_last_login_at_idx",
		"monthly_active_login",
		&["last_login_at"],
	),
	("monthly_active_login_month_idx", "monthly_active_login", &["month"]),
	("relationship_requests_sender_id_idx", "relationship_requests", &["sender_id"]),
	(
		"relationship_requests_recipient_id_idx",
		"relationship_requests",
		&["recipient_id"],
	),
];

type NamedIndex = (&'static str, IndexCreateStatement);

fn index(name: &'static str, table: &str, columns: &[&str]) -> NamedIndex {
	let mut index = Index::create();
	index.name(name).table(Alias::new(table)).if_not_exists();
	for column in columns {
		index.col(Alias::new(*column));
	}
	(name, index)
}

fn where_set(name: &'static str, table: &str, column: &str) -> NamedIndex {
	let (name, mut index) = index(name, table, &[column]);
	index.and_where(Expr::col(Alias::new(column)).is_not_null());
	(name, index)
}

fn where_null((name, mut index): NamedIndex, columns: &[&str]) -> NamedIndex {
	for column in columns {
		index.and_where(Expr::col(Alias::new(*column)).is_null());
	}
	(name, index)
}

fn username_index() -> NamedIndex {
	let (name, mut index) = index("user_username_lower_idx", "user", &[]);
	index
		.col(Func::lower(Expr::col(Alias::new("username"))))
		.and_where(Expr::col(Alias::new("username")).is_not_null());
	(name, index)
}

fn indexes() -> Vec<NamedIndex> {
	vec![
		username_index(),
		index("group_messages_group_id_id_idx", "group_messages", &["group_id", "id"]),
		where_set(
			"group_messages_session_invite_id_idx",
			"group_messages",
			"session_invite_id",
		),
		where_null(
			index(
				"group_messages_sender_sent_at_idx",
				"group_messages",
				&["sender_id", "sent_at"],
			),
			&["deleted_at", "sent_by_id"],
		),
		index("party_invites_party_id_idx", "party_invites", &["party_id"]),
		index("session_invites_session_id_idx", "session_invites", &["session_id"]),
		where_set("parties_chat_group_id_idx", "parties", "chat_group_id"),
		where_set("transaction_line_cosmetic_id_idx", "transaction_line", "cosmetic_id"),
		where_set(
			"transaction_line_cosmetic_group_id_idx",
			"transaction_line",
			"cosmetic_group_id",
		),
		where_set("transaction_line_bundle_id_idx", "transaction_line", "bundle_id"),
		where_set(
			"ownership_grant_transaction_id_idx",
			"ownership_grant",
			"transaction_id",
		),
		where_set("discount_paynow_id_idx", "discount", "paynow_id"),
		where_null(index("discount_sales_idx", "discount", &["id"]), &["code"]),
		where_set(
			"support_deliveries_message_id_idx",
			"support_deliveries",
			"message_id",
		),
		where_set(
			"support_deliveries_ticket_id_idx",
			"support_deliveries",
			"ticket_id",
		),
		index(
			"support_agent_turns_ticket_started_idx",
			"support_agent_turns",
			&["ticket_id", "started_at"],
		),
	]
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		// Deleting a message used to scan every read marker.
		manager
			.drop_foreign_key(
				ForeignKey::drop()
					.table(Alias::new(READS))
					.name(READS_MESSAGE_FK)
					.to_owned(),
			)
			.await?;
		for (name, ..) in UNUSED {
			manager
				.drop_index(Index::drop().if_exists().name(name).to_owned())
				.await?;
		}
		for (_, index) in indexes() {
			manager.create_index(index).await?;
		}
		for table in HOT_TABLES {
			manager
				.get_connection()
				.execute_unprepared(&format!(
					"ALTER TABLE {table} SET (fillfactor = 50, \
					 autovacuum_vacuum_scale_factor = 0.02)"
				))
				.await?;
		}
		Ok(())
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		for table in HOT_TABLES {
			manager
				.get_connection()
				.execute_unprepared(&format!(
					"ALTER TABLE {table} RESET (fillfactor, autovacuum_vacuum_scale_factor)"
				))
				.await?;
		}
		for (name, _) in indexes() {
			manager
				.drop_index(Index::drop().if_exists().name(name).to_owned())
				.await?;
		}
		for (name, table, columns) in UNUSED {
			manager.create_index(index(name, table, columns).1).await?;
		}
		manager
			.get_connection()
			.execute_unprepared(
				"UPDATE group_message_reads SET last_read_message_id = NULL \
				 WHERE NOT EXISTS (SELECT 1 FROM group_messages \
				 WHERE id = last_read_message_id)",
			)
			.await?;
		manager
			.create_foreign_key(
				ForeignKey::create()
					.name(READS_MESSAGE_FK)
					.from(Alias::new(READS), Alias::new("last_read_message_id"))
					.to(Alias::new("group_messages"), Alias::new("id"))
					.on_delete(ForeignKeyAction::SetNull)
					.to_owned(),
			)
			.await
	}
}
