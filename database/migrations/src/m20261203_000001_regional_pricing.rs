use sea_orm_migration::{prelude::*, sea_query::Func};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum PricingRegion {
	Table,
	PaynowRegionId,
	Name,
	CountryCodes,
	MultiplierBp,
	Enabled,
	UpdatedAt,
}

#[derive(DeriveIden)]
enum ProductRegionPrice {
	Table,
	Id,
	CosmeticId,
	CosmeticGroupId,
	BundleId,
	PaynowRegionId,
	PriceMinor,
}

#[derive(DeriveIden)]
enum Cosmetic {
	Table,
	Id,
}

#[derive(DeriveIden)]
enum CosmeticGroup {
	Table,
	Id,
}

#[derive(DeriveIden)]
enum Bundles {
	Table,
	Id,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.create_table(
				Table::create()
					.table(PricingRegion::Table)
					.if_not_exists()
					.col(
						ColumnDef::new(PricingRegion::PaynowRegionId)
							.text()
							.not_null()
							.primary_key(),
					)
					.col(ColumnDef::new(PricingRegion::Name).text().not_null())
					.col(
						ColumnDef::new(PricingRegion::CountryCodes)
							.array(ColumnType::Text)
							.not_null(),
					)
					.col(
						ColumnDef::new(PricingRegion::MultiplierBp)
							.integer()
							.not_null()
							.default(10000),
					)
					.col(
						ColumnDef::new(PricingRegion::Enabled)
							.boolean()
							.not_null()
							.default(false),
					)
					.col(
						ColumnDef::new(PricingRegion::UpdatedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.check(Expr::col(PricingRegion::MultiplierBp).gt(0))
					.to_owned(),
			)
			.await?;

		manager
			.create_table(
				Table::create()
					.table(ProductRegionPrice::Table)
					.if_not_exists()
					.col(
						ColumnDef::new(ProductRegionPrice::Id)
							.integer()
							.auto_increment()
							.primary_key(),
					)
					.col(ColumnDef::new(ProductRegionPrice::CosmeticId).integer().null())
					.col(
						ColumnDef::new(ProductRegionPrice::CosmeticGroupId)
							.integer()
							.null(),
					)
					.col(ColumnDef::new(ProductRegionPrice::BundleId).integer().null())
					.col(
						ColumnDef::new(ProductRegionPrice::PaynowRegionId)
							.text()
							.not_null(),
					)
					.col(
						ColumnDef::new(ProductRegionPrice::PriceMinor)
							.big_integer()
							.not_null(),
					)
					.check(
						Expr::expr(Func::cust(Alias::new("num_nonnulls")).args([
							SimpleExpr::from(Expr::col(ProductRegionPrice::CosmeticId)),
							Expr::col(ProductRegionPrice::CosmeticGroupId).into(),
							Expr::col(ProductRegionPrice::BundleId).into(),
						]))
						.eq(1),
					)
					.check(Expr::col(ProductRegionPrice::PriceMinor).gte(0))
					.foreign_key(
						ForeignKey::create()
							.from(
								ProductRegionPrice::Table,
								ProductRegionPrice::CosmeticId,
							)
							.to(Cosmetic::Table, Cosmetic::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.foreign_key(
						ForeignKey::create()
							.from(
								ProductRegionPrice::Table,
								ProductRegionPrice::CosmeticGroupId,
							)
							.to(CosmeticGroup::Table, CosmeticGroup::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.foreign_key(
						ForeignKey::create()
							.from(ProductRegionPrice::Table, ProductRegionPrice::BundleId)
							.to(Bundles::Table, Bundles::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.foreign_key(
						ForeignKey::create()
							.from(
								ProductRegionPrice::Table,
								ProductRegionPrice::PaynowRegionId,
							)
							.to(PricingRegion::Table, PricingRegion::PaynowRegionId)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.to_owned(),
			)
			.await?;

		for (name, column) in [
			("product_region_price_cosmetic", ProductRegionPrice::CosmeticId),
			("product_region_price_group", ProductRegionPrice::CosmeticGroupId),
			("product_region_price_bundle", ProductRegionPrice::BundleId),
		] {
			manager
				.create_index(
					Index::create()
						.name(name)
						.table(ProductRegionPrice::Table)
						.col(column)
						.col(ProductRegionPrice::PaynowRegionId)
						.unique()
						.to_owned(),
				)
				.await?;
		}

		Ok(())
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.drop_table(Table::drop().table(ProductRegionPrice::Table).to_owned())
			.await?;
		manager
			.drop_table(Table::drop().table(PricingRegion::Table).to_owned())
			.await
	}
}
