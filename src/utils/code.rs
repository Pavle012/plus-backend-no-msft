use rand::random_range;

/// Leaves out characters that are easily mistaken for each other.
pub(crate) const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// `length` characters from the OS-seeded CSPRNG, 5 bits each.
pub(crate) fn random_code(length: usize) -> String {
	(0..length)
		.map(|_| char::from(CODE_ALPHABET[random_range(0..CODE_ALPHABET.len())]))
		.collect()
}

pub(crate) fn prefixed_code(prefix: Option<&str>, length: usize) -> String {
	match prefix {
		Some(prefix) => format!("{prefix}-{}", random_code(length)),
		None => random_code(length),
	}
}
