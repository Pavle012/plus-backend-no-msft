use std::process::exit;

use sea_orm::Database;
use tracing::{error, info, warn};

use crate::{
	commands::ReencryptArgs,
	utils::{
		encrypted_columns::encrypted_columns,
		encryption::MessageCipher,
		reencrypt::{plain_count, reencrypt_column, stale_counts}
	}
};

pub(crate) async fn run(args: ReencryptArgs) {
	if !reencrypt(args).await {
		exit(1);
	}
}

async fn reencrypt(args: ReencryptArgs) -> bool {
	let cipher = match MessageCipher::from_config(
		args.message_encryption_keys.expose(),
		&args.message_encryption_key_id
	) {
		Ok(Some(cipher)) => cipher,
		Ok(None) => {
			error!("MESSAGE_ENCRYPTION_KEYS is empty");
			return false;
		}
		Err(problem) => {
			error!(%problem, "the encryption keys are invalid");
			return false;
		}
	};
	let columns = encrypted_columns();
	if let Some(column) = columns.iter().find(|column| !column.is_well_formed()) {
		error!(
			column = column.name(),
			"a registered column has an unsafe name"
		);
		return false;
	}
	let database = Database::connect(&args.database_url)
		.await
		.expect("Unable to connect to database");
	let current = cipher.current_key_id();

	if !args.check {
		let batch_size = args.batch_size.max(1);
		let mut failed = 0;
		for column in &columns {
			match reencrypt_column(
				&database,
				&cipher,
				column,
				batch_size,
				args.seal_plaintext
			)
			.await
			{
				Ok(report) => {
					failed += report.failed;
					info!(
						column = column.name(),
						resealed = report.resealed,
						changed = report.changed,
						failed = report.failed,
						"Re-encrypted column"
					);
				}
				Err(problem) => {
					error!(column = column.name(), %problem, "Unable to re-encrypt column");
					return false;
				}
			}
		}
		if failed > 0 {
			warn!(
				failed,
				"Some values couldn't be opened with the configured keys"
			);
		}
	}

	let mut left = 0;
	let mut plain = 0;
	for column in &columns {
		match plain_count(&database, column).await {
			Ok(0) => {}
			Ok(rows) => {
				plain += rows;
				warn!(column = column.name(), rows, "Rows are still plain text");
			}
			Err(problem) => {
				error!(column = column.name(), %problem, "Unable to count plain text rows");
				return false;
			}
		}
		match stale_counts(&database, current, column).await {
			Ok(counts) if counts.is_empty() => {
				info!(
					column = column.name(),
					current, "Every value uses the current key"
				);
			}
			Ok(counts) =>
				for count in counts {
					left += count.rows;
					warn!(
						column = column.name(),
						key_id = count.key_id,
						rows = count.rows,
						"Rows still use an old key"
					);
				},
			Err(problem) => {
				error!(column = column.name(), %problem, "Unable to count old-key rows");
				return false;
			}
		}
	}
	if plain > 0 {
		warn!(
			rows = plain,
			"Some rows are still plain text; run with --seal-plaintext to encrypt them"
		);
	}
	if left > 0 {
		warn!(
			rows = left,
			current, "Old keys are still in use and can't be retired yet"
		);
	}
	if left > 0 || plain > 0 {
		return false;
	}
	info!(current, "Every registered column uses the current key");
	true
}
