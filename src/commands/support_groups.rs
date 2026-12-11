use std::{
	collections::{BTreeSet, HashMap},
	fs::OpenOptions,
	io::{self, Write},
	path::Path,
	process::exit
};

use chrono::Utc;
use entities::{
	group_members,
	group_message_reads,
	group_messages,
	groups,
	prelude::*,
	sea_orm_active_enums::GroupKind,
	user
};
use sea_orm::{
	ColumnTrait,
	ConnectionTrait,
	Database,
	DatabaseConnection,
	DbErr,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	TransactionTrait
};
use serde_json::{Value, json};
use tracing::{error, info};

use crate::{
	commands::SupportGroupsArgs,
	utils::encryption::{CipherError, MessageCipher, PREFIX}
};

pub(crate) async fn run(args: SupportGroupsArgs) {
	if !support_groups(args).await {
		exit(1);
	}
}

struct Export {
	group_ids: Vec<i32>,
	members: u64,
	messages: u64,
	document: Value
}

struct Deleted {
	groups: u64,
	members: u64,
	messages: u64
}

#[derive(thiserror::Error, Debug)]
enum CollectError {
	#[error(transparent)]
	Database(#[from] DbErr),
	#[error(
		"Message {0} is encrypted. Set MESSAGE_ENCRYPTION_KEYS and MESSAGE_ENCRYPTION_KEY_ID \
		 to export it."
	)]
	Sealed(i64),
	#[error("Unable to decrypt message {0}: {1}")]
	Decrypt(i64, CipherError)
}

fn cipher_of(args: &SupportGroupsArgs) -> Result<Option<MessageCipher>, ()> {
	if args.message_encryption_keys.is_empty() {
		return Ok(None);
	}
	MessageCipher::from_config(
		args.message_encryption_keys.expose(),
		&args.message_encryption_key_id
	)
	.map_err(|problem| error!(%problem, "The encryption keys are invalid"))
}

fn readable(
	cipher: Option<&MessageCipher>,
	message: &group_messages::Model
) -> Result<String, CollectError> {
	if !message.content.starts_with(PREFIX) {
		return Ok(message.content.clone());
	}
	cipher
		.ok_or(CollectError::Sealed(message.id))?
		.decrypt(&message.content)
		.map_err(|problem| CollectError::Decrypt(message.id, problem))
}

async fn support_groups(args: SupportGroupsArgs) -> bool {
	let Ok(cipher) = cipher_of(&args) else {
		return false;
	};
	let database = match Database::connect(&args.database_url).await {
		Ok(database) => database,
		Err(problem) => {
			error!(%problem, "Unable to connect to the database");
			return false;
		}
	};
	let export = match collect(&database, false, cipher.as_ref()).await {
		Ok(export) => export,
		Err(problem) => {
			error!(%problem, "Unable to read the support groups");
			return false;
		}
	};
	if let Err(problem) = write(&args.out, &export.document) {
		error!(
			%problem,
			path = %args.out.display(),
			"Unable to write the export, so nothing was deleted"
		);
		return false;
	}
	info!(
		groups = export.group_ids.len(),
		members = export.members,
		messages = export.messages,
		path = %args.out.display(),
		"Exported the support groups"
	);
	if !args.delete {
		return true;
	}
	if export.group_ids.is_empty() {
		info!("There are no support groups, so there is nothing to delete");
		return true;
	}
	match delete(&database, &export, cipher.as_ref()).await {
		Ok(Some(deleted)) => {
			info!(
				groups = deleted.groups,
				members = deleted.members,
				messages = deleted.messages,
				"Deleted the exported support groups"
			);
			true
		}
		Ok(None) => {
			error!(
				"The support groups changed after the export, so nothing was deleted. \
				 Run the command again with a new output path."
			);
			false
		}
		Err(problem) => {
			error!(%problem, "Unable to delete the support groups, so nothing was deleted");
			false
		}
	}
}

async fn collect<C: ConnectionTrait>(
	db: &C,
	lock: bool,
	cipher: Option<&MessageCipher>
) -> Result<Export, CollectError> {
	let mut found = Groups::find()
		.filter(groups::Column::Kind.eq(GroupKind::Support))
		.order_by_asc(groups::Column::Id);
	if lock {
		found = found.lock_exclusive();
	}
	let found = found.all(db).await?;
	let group_ids: Vec<i32> = found.iter().map(|group| group.id).collect();
	let (members, messages) = if group_ids.is_empty() {
		(Vec::new(), Vec::new())
	} else {
		let mut members = GroupMembers::find()
			.filter(group_members::Column::GroupId.is_in(group_ids.clone()))
			.order_by_asc(group_members::Column::GroupId)
			.order_by_asc(group_members::Column::JoinedAt);
		let mut messages = GroupMessages::find()
			.filter(group_messages::Column::GroupId.is_in(group_ids.clone()))
			.order_by_asc(group_messages::Column::Id);
		if lock {
			members = members.lock_exclusive();
			messages = messages.lock_exclusive();
		}
		(members.all(db).await?, messages.all(db).await?)
	};
	let user_ids: BTreeSet<i32> = found
		.iter()
		.filter_map(|group| group.owner_id)
		.chain(members.iter().map(|member| member.user_id))
		.chain(messages.iter().map(|message| message.sender_id))
		.chain(messages.iter().filter_map(|message| message.sent_by_id))
		.collect();
	let users: HashMap<i32, user::Model> = if user_ids.is_empty() {
		HashMap::new()
	} else {
		User::find()
			.filter(user::Column::Id.is_in(user_ids))
			.all(db)
			.await?
			.into_iter()
			.map(|user| (user.id, user))
			.collect()
	};
	let contents = messages
		.iter()
		.map(|message| Ok((message.id, readable(cipher, message)?)))
		.collect::<Result<HashMap<i64, String>, CollectError>>()?;
	let uuid_of = |id: i32| users.get(&id).map(|user| user.minecraft_uuid);
	let name_of = |id: i32| users.get(&id).and_then(|user| user.username.clone());

	let groups: Vec<Value> = found
		.iter()
		.map(|group| {
			json!({
				"id": group.id,
				"name": group.name,
				"owner_id": group.owner_id,
				"owner_uuid": group.owner_id.and_then(uuid_of),
				"created_at": group.created_at,
				"members": members
					.iter()
					.filter(|member| member.group_id == group.id)
					.map(|member| json!({
						"user_id": member.user_id,
						"minecraft_uuid": uuid_of(member.user_id),
						"username": name_of(member.user_id),
						"role": member.role,
						"joined_at": member.joined_at
					}))
					.collect::<Vec<_>>(),
				"messages": messages
					.iter()
					.filter(|message| message.group_id == group.id)
					.map(|message| json!({
						"id": message.id,
						"sender_id": message.sender_id,
						"sender_uuid": uuid_of(message.sender_id),
						"sender_username": name_of(message.sender_id),
						"sent_by_id": message.sent_by_id,
						"sent_by_uuid": message.sent_by_id.and_then(uuid_of),
						"content": contents.get(&message.id),
						"sent_at": message.sent_at,
						"edited_at": message.edited_at,
						"deleted_at": message.deleted_at,
						"idempotency_key": message.idempotency_key,
						"session_invite_id": message.session_invite_id
					}))
					.collect::<Vec<_>>()
			})
		})
		.collect();
	let document = json!({
		"exported_at": Utc::now(),
		"counts": {
			"groups": found.len(),
			"members": members.len(),
			"messages": messages.len()
		},
		"groups": groups
	});
	Ok(Export {
		group_ids,
		members: members.len() as u64,
		messages: messages.len() as u64,
		document
	})
}

fn write(path: &Path, document: &Value) -> io::Result<()> {
	let mut bytes = serde_json::to_vec_pretty(document).map_err(io::Error::other)?;
	bytes.push(b'\n');
	let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
	file.write_all(&bytes)?;
	file.sync_all()
}

async fn delete(
	db: &DatabaseConnection,
	export: &Export,
	cipher: Option<&MessageCipher>
) -> Result<Option<Deleted>, CollectError> {
	let txn = db.begin().await?;
	let current = collect(&txn, true, cipher).await?;
	if current.group_ids != export.group_ids
		|| current.document["groups"] != export.document["groups"]
	{
		txn.rollback().await?;
		return Ok(None);
	}
	GroupMessageReads::delete_many()
		.filter(group_message_reads::Column::GroupId.is_in(export.group_ids.clone()))
		.exec(&txn)
		.await?;
	let messages = GroupMessages::delete_many()
		.filter(group_messages::Column::GroupId.is_in(export.group_ids.clone()))
		.exec(&txn)
		.await?
		.rows_affected;
	let members = GroupMembers::delete_many()
		.filter(group_members::Column::GroupId.is_in(export.group_ids.clone()))
		.exec(&txn)
		.await?
		.rows_affected;
	let groups = Groups::delete_many()
		.filter(groups::Column::Kind.eq(GroupKind::Support))
		.filter(groups::Column::Id.is_in(export.group_ids.clone()))
		.exec(&txn)
		.await?
		.rows_affected;
	txn.commit().await?;
	Ok(Some(Deleted {
		groups,
		members,
		messages
	}))
}
