use sea_orm_migration::prelude::*;

use crate::m20250917_163702_create_users_table::User;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum PerfReport {
	Table,
	Server,
	Width,
	Height,
	Fullscreen,
	GpuDriver,
	Gpus,
	GcCount,
	GcMillis,
	Afk,
}

#[derive(DeriveIden)]
enum PerfPlayerDay {
	Table,
	Day,
	PlayerId,
	MinecraftVersion,
	Loader,
	PackHash,
	Gpu,
	Cpu,
	RenderDistance,
	Shaders,
	Server,
	Reports,
	FirstSeen,
	LastSeen,
	MedianFps,
	Low1Fps,
	Low01Fps,
}

#[derive(DeriveIden)]
enum PerfRelease {
	Table,
	ClientVersion,
	FirstSeen,
}

#[derive(DeriveIden)]
enum PerfRegression {
	Table,
	Kind,
	Bundle,
	AdjustedRatio,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.alter_table(
				Table::alter()
					.table(PerfReport::Table)
					.add_column(ColumnDef::new(PerfReport::Server).text().null())
					.add_column(ColumnDef::new(PerfReport::Width).integer().null())
					.add_column(ColumnDef::new(PerfReport::Height).integer().null())
					.add_column(ColumnDef::new(PerfReport::Fullscreen).boolean().null())
					.add_column(ColumnDef::new(PerfReport::GpuDriver).text().null())
					.add_column(ColumnDef::new(PerfReport::Gpus).array(ColumnType::Text).null())
					.add_column(ColumnDef::new(PerfReport::GcCount).big_integer().null())
					.add_column(ColumnDef::new(PerfReport::GcMillis).big_integer().null())
					.add_column(ColumnDef::new(PerfReport::Afk).json_binary().null())
					.to_owned(),
			)
			.await?;

		manager
			.get_connection()
			.execute_unprepared(
				"UPDATE perf_report \
				 SET gpu = regexp_replace(gpu, '(/(PCIe|PCI|AGP))?/(SSE2|SSE|3DNOW!)$', '') \
				 WHERE gpu ~ '/(SSE2|SSE|3DNOW!)$'",
			)
			.await?;

		manager
			.create_table(
				Table::create()
					.table(PerfPlayerDay::Table)
					.if_not_exists()
					.col(ColumnDef::new(PerfPlayerDay::Day).date().not_null())
					.col(ColumnDef::new(PerfPlayerDay::PlayerId).integer().not_null())
					.col(ColumnDef::new(PerfPlayerDay::MinecraftVersion).text().not_null())
					.col(ColumnDef::new(PerfPlayerDay::Loader).text().not_null())
					.col(ColumnDef::new(PerfPlayerDay::PackHash).text().not_null())
					.col(ColumnDef::new(PerfPlayerDay::Gpu).text().not_null())
					.col(ColumnDef::new(PerfPlayerDay::Cpu).text().not_null())
					.col(ColumnDef::new(PerfPlayerDay::RenderDistance).integer().not_null())
					.col(ColumnDef::new(PerfPlayerDay::Shaders).boolean().not_null())
					.col(ColumnDef::new(PerfPlayerDay::Server).text().not_null())
					.col(ColumnDef::new(PerfPlayerDay::Reports).integer().not_null())
					.col(
						ColumnDef::new(PerfPlayerDay::FirstSeen)
							.timestamp_with_time_zone()
							.not_null(),
					)
					.col(
						ColumnDef::new(PerfPlayerDay::LastSeen)
							.timestamp_with_time_zone()
							.not_null(),
					)
					.col(ColumnDef::new(PerfPlayerDay::MedianFps).double().null())
					.col(ColumnDef::new(PerfPlayerDay::Low1Fps).double().not_null())
					.col(ColumnDef::new(PerfPlayerDay::Low01Fps).double().not_null())
					.primary_key(
						Index::create()
							.col(PerfPlayerDay::Day)
							.col(PerfPlayerDay::PlayerId)
							.col(PerfPlayerDay::MinecraftVersion)
							.col(PerfPlayerDay::Loader)
							.col(PerfPlayerDay::PackHash)
							.col(PerfPlayerDay::Gpu)
							.col(PerfPlayerDay::Cpu)
							.col(PerfPlayerDay::RenderDistance)
							.col(PerfPlayerDay::Shaders)
							.col(PerfPlayerDay::Server),
					)
					.foreign_key(
						ForeignKey::create()
							.from(PerfPlayerDay::Table, PerfPlayerDay::PlayerId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.to_owned(),
			)
			.await?;

		manager
			.create_index(
				Index::create()
					.name("idx_perf_player_day_cohort")
					.table(PerfPlayerDay::Table)
					.col(PerfPlayerDay::MinecraftVersion)
					.col(PerfPlayerDay::Loader)
					.col(PerfPlayerDay::Day)
					.if_not_exists()
					.to_owned(),
			)
			.await?;

		manager
			.create_table(
				Table::create()
					.table(PerfRelease::Table)
					.if_not_exists()
					.col(ColumnDef::new(PerfRelease::ClientVersion).text().not_null().primary_key())
					.col(
						ColumnDef::new(PerfRelease::FirstSeen)
							.timestamp_with_time_zone()
							.not_null(),
					)
					.to_owned(),
			)
			.await?;

		manager
			.get_connection()
			.execute_unprepared(
				"INSERT INTO perf_release (client_version, first_seen) \
				 SELECT client_version, min(reported_at) FROM perf_report GROUP BY client_version \
				 HAVING min(reported_at) > now() - interval '89 days' \
				 ON CONFLICT (client_version) DO NOTHING",
			)
			.await?;

		manager
			.get_connection()
			.execute_unprepared("DELETE FROM perf_regression")
			.await?;

		manager
			.alter_table(
				Table::alter()
					.table(PerfRegression::Table)
					.add_column(
						ColumnDef::new(PerfRegression::Kind)
							.text()
							.not_null()
							.default("update"),
					)
					.add_column(
						ColumnDef::new(PerfRegression::Bundle)
							.array(ColumnType::Text)
							.not_null()
							.default(Expr::cust("'{}'")),
					)
					.add_column(ColumnDef::new(PerfRegression::AdjustedRatio).double().null())
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.alter_table(
				Table::alter()
					.table(PerfRegression::Table)
					.drop_column(PerfRegression::Kind)
					.drop_column(PerfRegression::Bundle)
					.drop_column(PerfRegression::AdjustedRatio)
					.to_owned(),
			)
			.await?;
		manager
			.drop_table(Table::drop().table(PerfRelease::Table).to_owned())
			.await?;
		manager
			.drop_table(Table::drop().table(PerfPlayerDay::Table).to_owned())
			.await?;
		manager
			.alter_table(
				Table::alter()
					.table(PerfReport::Table)
					.drop_column(PerfReport::Server)
					.drop_column(PerfReport::Width)
					.drop_column(PerfReport::Height)
					.drop_column(PerfReport::Fullscreen)
					.drop_column(PerfReport::GpuDriver)
					.drop_column(PerfReport::Gpus)
					.drop_column(PerfReport::GcCount)
					.drop_column(PerfReport::GcMillis)
					.drop_column(PerfReport::Afk)
					.to_owned(),
			)
			.await
	}
}
