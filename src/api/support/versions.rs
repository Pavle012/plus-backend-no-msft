use std::cmp::Ordering;

#[derive(Debug, PartialEq, Eq)]
struct Parsed<'a> {
	numbers: Vec<u64>,
	pre: Option<&'a str>
}

fn parse(raw: &str) -> Option<Parsed<'_>> {
	let trimmed = raw.trim();
	let trimmed = trimmed.strip_prefix(['v', 'V']).unwrap_or(trimmed);
	let core = trimmed.split('+').next()?;
	let (main, pre) = match core.split_once('-') {
		Some((main, pre)) => (main, Some(pre).filter(|pre| !pre.is_empty())),
		None => (core, None)
	};
	let numbers = main
		.split('.')
		.map(|part| part.parse::<u64>().ok())
		.collect::<Option<Vec<_>>>()?;
	if numbers.is_empty() {
		return None;
	}
	Some(Parsed { numbers, pre })
}

fn compare_pre(a: &str, b: &str) -> Ordering {
	let mut left = a.split('.');
	let mut right = b.split('.');
	loop {
		match (left.next(), right.next()) {
			(None, None) => return Ordering::Equal,
			(None, Some(_)) => return Ordering::Less,
			(Some(_), None) => return Ordering::Greater,
			(Some(x), Some(y)) => {
				let order = match (x.parse::<u64>(), y.parse::<u64>()) {
					(Ok(x), Ok(y)) => x.cmp(&y),
					(Ok(_), Err(_)) => Ordering::Less,
					(Err(_), Ok(_)) => Ordering::Greater,
					(Err(_), Err(_)) => x.to_lowercase().cmp(&y.to_lowercase())
				};
				if order != Ordering::Equal {
					return order;
				}
			}
		}
	}
}

pub(super) fn compare(a: &str, b: &str) -> Option<Ordering> {
	let a = parse(a)?;
	let b = parse(b)?;
	let len = a.numbers.len().max(b.numbers.len());
	for index in 0..len {
		let x = a.numbers.get(index).copied().unwrap_or(0);
		let y = b.numbers.get(index).copied().unwrap_or(0);
		if x != y {
			return Some(x.cmp(&y));
		}
	}
	Some(match (a.pre, b.pre) {
		(None, None) => Ordering::Equal,
		(None, Some(_)) => Ordering::Greater,
		(Some(_), None) => Ordering::Less,
		(Some(x), Some(y)) => compare_pre(x, y)
	})
}

pub(super) fn at_least(found: &str, target: &str) -> bool {
	match compare(found, target) {
		Some(order) => order != Ordering::Less,
		None => found.trim().eq_ignore_ascii_case(target.trim())
	}
}

#[cfg(test)]
mod tests {
	use std::cmp::Ordering;

	use super::{at_least, compare};

	#[test]
	fn numeric_parts_compare_as_numbers() {
		assert_eq!(compare("1.4.32", "1.4.4"), Some(Ordering::Greater));
		assert_eq!(compare("v1.4", "1.4.0"), Some(Ordering::Equal));
		assert_eq!(compare("1.4.32+1.21.1", "1.4.32"), Some(Ordering::Equal));
		assert!(at_least("2.0.0", "1.9.9"));
		assert!(!at_least("1.4.31", "1.4.32"));
	}

	#[test]
	fn prereleases_come_before_the_release() {
		assert_eq!(compare("1.5.0-beta.2", "1.5.0"), Some(Ordering::Less));
		assert_eq!(
			compare("1.5.0-beta.10", "1.5.0-beta.2"),
			Some(Ordering::Greater)
		);
		assert_eq!(compare("1.5.0-alpha", "1.5.0-beta"), Some(Ordering::Less));
		assert!(at_least("1.5.0", "1.5.0-beta.1"));
	}

	#[test]
	fn unparsable_versions_only_match_exactly() {
		assert_eq!(compare("latest", "1.0"), None);
		assert!(at_least("Build-A", "build-a"));
		assert!(!at_least("build-b", "build-a"));
	}
}
