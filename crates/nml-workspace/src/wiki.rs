//! Tags and categories of pages, as they set them with exported variables:
//!
//! ```nml
//! :export wiki.tags = rust, parsing
//! :export wiki.category = languages/rust, tools
//! ```
//!
//! Tags are flat; categories are paths of names separated by `/`, and a category holds the
//! pages of its subcategories. A page can have several of each, separated by commas.

/// The variable that holds a page's tags.
pub const TAGS_VARIABLE: &str = "wiki.tags";
/// The variable that holds a page's categories.
pub const CATEGORY_VARIABLE: &str = "wiki.category";

/// What a page is filed under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TagKind {
	Tag,
	Category,
}

impl TagKind {
	/// Its name in the index.
	pub fn name(self) -> &'static str {
		match self {
			Self::Tag => "tag",
			Self::Category => "category",
		}
	}

	pub fn from_name(name: &str) -> Option<Self> {
		match name {
			"tag" => Some(Self::Tag),
			"category" => Some(Self::Category),
			_ => None,
		}
	}

	/// The kind a variable sets, if it is one of [`TAGS_VARIABLE`] and
	/// [`CATEGORY_VARIABLE`].
	pub fn of_variable(name: &str) -> Option<Self> {
		match name {
			TAGS_VARIABLE => Some(Self::Tag),
			CATEGORY_VARIABLE => Some(Self::Category),
			_ => None,
		}
	}
}

/// The tags or categories a variable's value names, in order, once each. Spaces around
/// names are left out, and so are empty names; a category's empty parts too: ` a / /b `
/// is `a/b`.
pub fn parse(kind: TagKind, value: &str) -> Vec<String> {
	let mut names: Vec<String> = Vec::new();
	for item in value.split(',') {
		let name = match kind {
			TagKind::Tag => item.split_whitespace().collect::<Vec<_>>().join(" "),
			TagKind::Category => item
				.split('/')
				.map(|part| part.split_whitespace().collect::<Vec<_>>().join(" "))
				.filter(|part| !part.is_empty())
				.collect::<Vec<_>>()
				.join("/"),
		};
		if !name.is_empty() && !names.contains(&name) {
			names.push(name);
		}
	}
	names
}

/// The categories that hold `category`, itself included, from the outermost: `a/b/c` is
/// in `a`, `a/b` and `a/b/c`.
pub fn ancestors(category: &str) -> impl Iterator<Item = &str> {
	category
		.match_indices('/')
		.map(|(at, _)| &category[..at])
		.chain(std::iter::once(category))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn tags_are_trimmed_and_unique() {
		assert_eq!(
			parse(TagKind::Tag, " rust,  type   theory ,, rust,"),
			["rust", "type theory"]
		);
		assert!(parse(TagKind::Tag, " , ").is_empty());
	}

	#[test]
	fn categories_are_paths() {
		assert_eq!(
			parse(TagKind::Category, "languages / rust, , a//b/ ,tools"),
			["languages/rust", "a/b", "tools"]
		);
		assert_eq!(
			ancestors("a/b/c").collect::<Vec<_>>(),
			["a", "a/b", "a/b/c"]
		);
		assert_eq!(ancestors("a").collect::<Vec<_>>(), ["a"]);
	}
}
