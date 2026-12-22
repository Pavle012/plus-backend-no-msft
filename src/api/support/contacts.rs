use std::time::Duration;

use chrono::{DateTime, Datelike, Utc};
use entities::{
	linked_account,
	prelude::*,
	sea_orm_active_enums::LinkProvider,
	support_contacts,
	user
};
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	QueryFilter,
	QuerySelect,
	Set,
	sea_query::{Expr, OnConflict}
};
use uuid::Uuid;

use crate::api::support::copy;

pub(super) const INDEFINITE_YEAR: i32 = 9000;

pub(super) fn display_name(user: &user::Model) -> String {
	user.username
		.clone()
		.unwrap_or_else(|| user.minecraft_uuid.to_string())
}

pub(super) async fn by_id(
	db: &impl ConnectionTrait,
	id: Uuid
) -> Result<Option<support_contacts::Model>, DbErr> {
	SupportContacts::find_by_id(id).one(db).await
}

pub(super) async fn lock(
	db: &impl ConnectionTrait,
	id: Uuid
) -> Result<Option<support_contacts::Model>, DbErr> {
	SupportContacts::find_by_id(id)
		.lock_exclusive()
		.one(db)
		.await
}

pub(super) async fn by_user_id(
	db: &impl ConnectionTrait,
	user_id: i32
) -> Result<Option<support_contacts::Model>, DbErr> {
	SupportContacts::find()
		.filter(support_contacts::Column::UserId.eq(user_id))
		.one(db)
		.await
}

pub(super) async fn by_discord(
	db: &impl ConnectionTrait,
	discord_user_id: &str
) -> Result<Option<support_contacts::Model>, DbErr> {
	SupportContacts::find()
		.filter(support_contacts::Column::DiscordUserId.eq(discord_user_id))
		.one(db)
		.await
}

pub(super) async fn for_user(
	db: &impl ConnectionTrait,
	user: &user::Model
) -> Result<support_contacts::Model, DbErr> {
	if let Some(contact) = by_user_id(db, user.id).await? {
		return Ok(contact);
	}
	SupportContacts::insert(support_contacts::ActiveModel {
		id: Set(Uuid::now_v7()),
		user_id: Set(Some(user.id)),
		display_name: Set(display_name(user)),
		created_at: Set(Utc::now().fixed_offset()),
		..Default::default()
	})
	.on_conflict(
		OnConflict::column(support_contacts::Column::UserId)
			.do_nothing()
			.to_owned()
	)
	.exec_without_returning(db)
	.await?;
	by_user_id(db, user.id)
		.await?
		.ok_or_else(|| DbErr::RecordNotFound("support contact".to_owned()))
}

pub(super) async fn linked_user(
	db: &impl ConnectionTrait,
	discord_user_id: &str
) -> Result<Option<user::Model>, DbErr> {
	let Some(link) = LinkedAccount::find()
		.filter(linked_account::Column::Provider.eq(LinkProvider::Discord))
		.filter(linked_account::Column::ProviderUserId.eq(discord_user_id))
		.one(db)
		.await?
	else {
		return Ok(None);
	};
	User::find_by_id(link.user_id).one(db).await
}

pub(super) async fn discord_link_of(
	db: &impl ConnectionTrait,
	user_id: i32
) -> Result<Option<linked_account::Model>, DbErr> {
	LinkedAccount::find_by_id((user_id, LinkProvider::Discord))
		.one(db)
		.await
}

pub(super) enum DiscordContact {
	Linked {
		contact: support_contacts::Model,
		user: user::Model
	},
	DiscordOnly(support_contacts::Model)
}

impl DiscordContact {
	pub(super) fn into_contact(self) -> support_contacts::Model {
		match self {
			Self::Linked { contact, .. } | Self::DiscordOnly(contact) => contact
		}
	}

	pub(super) fn user(&self) -> Option<&user::Model> {
		match self {
			Self::Linked { user, .. } => Some(user),
			Self::DiscordOnly(_) => None
		}
	}
}

pub(super) async fn resolve_discord(
	db: &impl ConnectionTrait,
	discord_user_id: &str,
	name: Option<&str>,
	create: bool
) -> Result<Option<DiscordContact>, DbErr> {
	if let Some(user) = linked_user(db, discord_user_id).await? {
		let mut contact = for_user(db, &user).await?;
		if contact.discord_user_id.as_deref() != Some(discord_user_id) {
			if let Some(orphan) = by_discord(db, discord_user_id).await?
				&& orphan.id != contact.id
			{
				return Ok(Some(DiscordContact::DiscordOnly(orphan)));
			}
			let mut active: support_contacts::ActiveModel = contact.into();
			active.discord_user_id = Set(Some(discord_user_id.to_owned()));
			contact = active.update(db).await?;
		}
		return Ok(Some(DiscordContact::Linked { contact, user }));
	}

	if let Some(contact) = by_discord(db, discord_user_id).await? {
		if contact.user_id.is_some() {
			let mut active: support_contacts::ActiveModel = contact.into();
			active.discord_user_id = Set(None);
			active.update(db).await?;
		} else {
			if let Some(name) = name.filter(|name| *name != contact.display_name) {
				let mut active: support_contacts::ActiveModel = contact.into();
				active.display_name = Set(name.to_owned());
				return Ok(Some(DiscordContact::DiscordOnly(active.update(db).await?)));
			}
			return Ok(Some(DiscordContact::DiscordOnly(contact)));
		}
	}

	if !create {
		return Ok(None);
	}
	SupportContacts::insert(support_contacts::ActiveModel {
		id: Set(Uuid::now_v7()),
		discord_user_id: Set(Some(discord_user_id.to_owned())),
		display_name: Set(name.unwrap_or(discord_user_id).to_owned()),
		created_at: Set(Utc::now().fixed_offset()),
		..Default::default()
	})
	.on_conflict(
		OnConflict::column(support_contacts::Column::DiscordUserId)
			.do_nothing()
			.to_owned()
	)
	.exec_without_returning(db)
	.await?;
	Ok(by_discord(db, discord_user_id)
		.await?
		.map(DiscordContact::DiscordOnly))
}

pub(super) async fn record_discord_facts(
	db: &impl ConnectionTrait,
	discord_user_id: &str,
	username: Option<&str>,
	guild_joined_at: Option<DateTime<Utc>>
) -> Result<(), DbErr> {
	if username.is_none() && guild_joined_at.is_none() {
		return Ok(());
	}
	let mut update = SupportContacts::update_many()
		.filter(support_contacts::Column::DiscordUserId.eq(discord_user_id))
		.filter(support_contacts::Column::UserId.is_null());
	if let Some(username) = username {
		update = update.col_expr(
			support_contacts::Column::DiscordUsername,
			Expr::value(username.to_owned())
		);
	}
	if let Some(joined) = guild_joined_at {
		update = update.col_expr(
			support_contacts::Column::GuildJoinedAt,
			Expr::value(joined.fixed_offset())
		);
	}
	update.exec(db).await?;
	Ok(())
}

pub(super) async fn record_dm_channel(
	db: &impl ConnectionTrait,
	contact: &support_contacts::Model,
	channel_id: &str
) -> Result<(), DbErr> {
	if contact.discord_dm_channel_id.as_deref() == Some(channel_id) {
		return Ok(());
	}
	let mut active: support_contacts::ActiveModel = contact.clone().into();
	active.discord_dm_channel_id = Set(Some(channel_id.to_owned()));
	active.update(db).await?;
	Ok(())
}

pub(super) enum Block {
	Until(DateTime<Utc>),
	Forever
}

impl Block {
	pub(super) fn message(&self, privacy_contact: &str) -> String {
		match self {
			Self::Until(until) =>
				copy::blocked_until(&copy::plain_date(*until), privacy_contact),
			Self::Forever => copy::blocked_forever(privacy_contact)
		}
	}

	pub(super) fn retry_after(&self) -> Option<Duration> {
		match self {
			Self::Until(until) => (*until - Utc::now()).to_std().ok(),
			Self::Forever => None
		}
	}
}

pub(super) fn block_of(
	contact: &support_contacts::Model,
	user: Option<&user::Model>
) -> Option<Block> {
	if user.is_some_and(|user| user.blacklisted) {
		return Some(Block::Forever);
	}
	let until = contact.blocked_until?.with_timezone(&Utc);
	if until <= Utc::now() {
		return None;
	}
	Some(
		if until.year() >= INDEFINITE_YEAR {
			Block::Forever
		} else {
			Block::Until(until)
		}
	)
}
