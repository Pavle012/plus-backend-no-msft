pub(crate) use super::reencrypt::{ColumnKind, EncryptedColumn, IdType};
use crate::api::{SOCIAL_ENCRYPTED_COLUMNS, SUPPORT_ENCRYPTED_COLUMNS};

pub(crate) const fn column(
	table: &'static str,
	id_type: IdType,
	column: &'static str,
	kind: ColumnKind
) -> EncryptedColumn {
	EncryptedColumn {
		table,
		id: "id",
		id_type,
		column,
		kind,
		filter: None,
		seal_plain: false
	}
}

pub(crate) fn encrypted_columns() -> Vec<EncryptedColumn> {
	[SUPPORT_ENCRYPTED_COLUMNS, SOCIAL_ENCRYPTED_COLUMNS].concat()
}

#[cfg(test)]
mod tests {
	use std::collections::HashSet;

	use super::encrypted_columns;

	#[test]
	fn every_registered_column_is_well_formed() {
		assert!(
			encrypted_columns()
				.iter()
				.all(|column| column.is_well_formed())
		);
	}

	#[test]
	fn no_column_is_registered_twice() {
		let columns = encrypted_columns();
		let names: HashSet<String> = columns.iter().map(|column| column.name()).collect();
		assert_eq!(names.len(), columns.len());
	}
}
