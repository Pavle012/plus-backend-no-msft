use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// Keyed like `owned_cosmetic_key`: a variant group's id, or a standalone
/// cosmetic's id negated.
#[derive(DeriveIden)]
enum AnalyticsItemDaily {
	Table,
	Day,
	ItemKey,
	Acquisitions,
	AcquisitionsPaid,
	AcquisitionsFree,
	AcquisitionsGranted,
	AcquisitionsEvent,
	RevenueMinor,
	Refunded,
	ChargedBack,
	RefundedMinor,
	ChargedBackMinor,
	ComputedAt,
}

#[derive(DeriveIden)]
enum AnalyticsItemSnapshot {
	Table,
	WeekStart,
	ItemKey,
	Owners,
	Equipped,
	ComputedAt,
}

#[derive(DeriveIden)]
enum AnalyticsCountryDaily {
	Table,
	Day,
	Country,
	ActivePlayers,
	NewUsers,
	PlaytimeSeconds,
	Sessions,
	PeakConcurrent,
	PeakHour,
	ComputedAt,
}

#[derive(DeriveIden)]
enum AnalyticsCosmeticDaily {
	Table,
	Acquisitions,
	AcquisitionsPaid,
	AcquisitionsFree,
	AcquisitionsGranted,
	RevenueMinor,
	Refunded,
	ChargedBack,
	RefundedMinor,
	ChargedBackMinor,
}

#[derive(DeriveIden)]
enum AnalyticsJobState {
	Table,
	JobName,
}

const ANALYTICS_DAILY_JOB: &str = "analytics_daily";

fn count(column: impl IntoIden) -> ColumnDef {
	ColumnDef::new(column).integer().not_null().default(0).to_owned()
}

fn minor(column: impl IntoIden) -> ColumnDef {
	ColumnDef::new(column).big_integer().not_null().default(0).to_owned()
}

fn computed_at(column: impl IntoIden) -> ColumnDef {
	ColumnDef::new(column)
		.timestamp_with_time_zone()
		.not_null()
		.default(Expr::current_timestamp())
		.to_owned()
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.create_table(
				Table::create()
					.table(AnalyticsItemDaily::Table)
					.if_not_exists()
					.col(ColumnDef::new(AnalyticsItemDaily::Day).date().not_null())
					.col(ColumnDef::new(AnalyticsItemDaily::ItemKey).integer().not_null())
					.col(count(AnalyticsItemDaily::Acquisitions))
					.col(count(AnalyticsItemDaily::AcquisitionsPaid))
					.col(count(AnalyticsItemDaily::AcquisitionsFree))
					.col(count(AnalyticsItemDaily::AcquisitionsGranted))
					.col(count(AnalyticsItemDaily::AcquisitionsEvent))
					.col(minor(AnalyticsItemDaily::RevenueMinor))
					.col(count(AnalyticsItemDaily::Refunded))
					.col(count(AnalyticsItemDaily::ChargedBack))
					.col(minor(AnalyticsItemDaily::RefundedMinor))
					.col(minor(AnalyticsItemDaily::ChargedBackMinor))
					.col(computed_at(AnalyticsItemDaily::ComputedAt))
					.primary_key(
						Index::create()
							.col(AnalyticsItemDaily::Day)
							.col(AnalyticsItemDaily::ItemKey),
					)
					.to_owned(),
			)
			.await?;

		manager
			.create_table(
				Table::create()
					.table(AnalyticsItemSnapshot::Table)
					.if_not_exists()
					.col(
						ColumnDef::new(AnalyticsItemSnapshot::WeekStart)
							.date()
							.not_null(),
					)
					.col(
						ColumnDef::new(AnalyticsItemSnapshot::ItemKey)
							.integer()
							.not_null(),
					)
					.col(count(AnalyticsItemSnapshot::Owners))
					.col(count(AnalyticsItemSnapshot::Equipped))
					.col(computed_at(AnalyticsItemSnapshot::ComputedAt))
					.primary_key(
						Index::create()
							.col(AnalyticsItemSnapshot::WeekStart)
							.col(AnalyticsItemSnapshot::ItemKey),
					)
					.to_owned(),
			)
			.await?;

		manager
			.create_table(
				Table::create()
					.table(AnalyticsCountryDaily::Table)
					.if_not_exists()
					.col(ColumnDef::new(AnalyticsCountryDaily::Day).date().not_null())
					.col(ColumnDef::new(AnalyticsCountryDaily::Country).text().not_null())
					.col(count(AnalyticsCountryDaily::ActivePlayers))
					.col(count(AnalyticsCountryDaily::NewUsers))
					.col(minor(AnalyticsCountryDaily::PlaytimeSeconds))
					.col(count(AnalyticsCountryDaily::Sessions))
					.col(count(AnalyticsCountryDaily::PeakConcurrent))
					.col(
						ColumnDef::new(AnalyticsCountryDaily::PeakHour)
							.small_integer()
							.null(),
					)
					.col(computed_at(AnalyticsCountryDaily::ComputedAt))
					.primary_key(
						Index::create()
							.col(AnalyticsCountryDaily::Day)
							.col(AnalyticsCountryDaily::Country),
					)
					.to_owned(),
			)
			.await?;

		// Per-variant acquisitions overcounted items; the item table replaces
		// them. Views stay, they are counted live per cosmetic.
		manager
			.alter_table(
				Table::alter()
					.table(AnalyticsCosmeticDaily::Table)
					.drop_column(AnalyticsCosmeticDaily::Acquisitions)
					.drop_column(AnalyticsCosmeticDaily::AcquisitionsPaid)
					.drop_column(AnalyticsCosmeticDaily::AcquisitionsFree)
					.drop_column(AnalyticsCosmeticDaily::AcquisitionsGranted)
					.drop_column(AnalyticsCosmeticDaily::RevenueMinor)
					.drop_column(AnalyticsCosmeticDaily::Refunded)
					.drop_column(AnalyticsCosmeticDaily::ChargedBack)
					.drop_column(AnalyticsCosmeticDaily::RefundedMinor)
					.drop_column(AnalyticsCosmeticDaily::ChargedBackMinor)
					.to_owned(),
			)
			.await?;

		// Recompute every day: the new tables need a backfill and the daily
		// sales figures changed definition.
		manager
			.exec_stmt(
				Query::delete()
					.from_table(AnalyticsJobState::Table)
					.and_where(
						Expr::col(AnalyticsJobState::JobName).eq(ANALYTICS_DAILY_JOB),
					)
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.alter_table(
				Table::alter()
					.table(AnalyticsCosmeticDaily::Table)
					.add_column(count(AnalyticsCosmeticDaily::Acquisitions))
					.add_column(count(AnalyticsCosmeticDaily::AcquisitionsPaid))
					.add_column(count(AnalyticsCosmeticDaily::AcquisitionsFree))
					.add_column(count(AnalyticsCosmeticDaily::AcquisitionsGranted))
					.add_column(minor(AnalyticsCosmeticDaily::RevenueMinor))
					.add_column(count(AnalyticsCosmeticDaily::Refunded))
					.add_column(count(AnalyticsCosmeticDaily::ChargedBack))
					.add_column(minor(AnalyticsCosmeticDaily::RefundedMinor))
					.add_column(minor(AnalyticsCosmeticDaily::ChargedBackMinor))
					.to_owned(),
			)
			.await?;

		for table in [
			AnalyticsCountryDaily::Table.into_iden(),
			AnalyticsItemSnapshot::Table.into_iden(),
			AnalyticsItemDaily::Table.into_iden(),
		] {
			manager
				.drop_table(Table::drop().table(table).if_exists().to_owned())
				.await?;
		}

		manager
			.exec_stmt(
				Query::delete()
					.from_table(AnalyticsJobState::Table)
					.and_where(
						Expr::col(AnalyticsJobState::JobName).eq(ANALYTICS_DAILY_JOB),
					)
					.to_owned(),
			)
			.await
	}
}
