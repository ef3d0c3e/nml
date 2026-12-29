//! Tags and categories of pages, as they set them with exported variables:
//!
//! ```nml
//! :export wiki.tags = rust, parsing
//! :export wiki.category = languages/rust, tools
//! ```
//!
//! Tags are flat; categories are paths of names separated by `/`, and a category holds the
//! pages of its subcategories. A page can have several of each, separated by commas.

/// Where the build writes the pages it makes for tags and categories, relative to the
/// workspace root. They are pages whatever the configuration says.
pub const GENERATED_DIR: &str = ".nml/wiki";

/// The variable a page sets to be the page of a tag, instead of the one the build makes.
pub const TAG_PAGE_VARIABLE: &str = "std.wiki.tag_page";
/// The variable a page sets to be the page of a category.
pub const CATEGORY_PAGE_VARIABLE: &str = "std.wiki.category_page";

/// The variable that holds a page's tags.
pub const TAGS_VARIABLE: &str = "std.wiki.tags";
/// The variable that holds a page's categories.
pub const CATEGORY_VARIABLE: &str = "std.wiki.category";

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

/// The form tags and categories are compared in: `Rust` and `rust` are one tag.
pub fn fold(name: &str) -> String {
	name.to_lowercase()
}

/// How the workspace spells each tag and category: the way most pages write it, and in
/// case of a tie the first in alphabetical order. A category's path is spelled part by
/// part, so `Languages/rust` and `languages` agree on `languages`.
#[derive(Debug, Default, Clone)]
pub struct Spellings {
	names: std::collections::HashMap<(TagKind, String), String>,
}

impl Spellings {
	/// From the names pages give: the page (any key), the kind, and the name.
	pub fn new<'a, P: Ord>(filed: impl IntoIterator<Item = (P, TagKind, &'a str)>) -> Self {
		use std::collections::BTreeMap;
		use std::collections::BTreeSet;
		use std::collections::HashMap;
		let mut counts: HashMap<(TagKind, String), BTreeMap<String, BTreeSet<&P>>> = HashMap::new();
		let mut seen: BTreeSet<(TagKind, String, &P)> = BTreeSet::new();
		let filed: Vec<_> = filed.into_iter().collect();
		for (page, kind, name) in &filed {
			let paths: Vec<&str> = match kind {
				TagKind::Tag => vec![name],
				TagKind::Category => ancestors(name).collect(),
			};
			for path in paths {
				// A page counts once for each spelling of a name.
				if seen.insert((*kind, path.to_string(), page)) {
					let spellings = counts.entry((*kind, fold(path))).or_default();
					spellings.entry(path.to_string()).or_default().insert(page);
				}
			}
		}
		let chosen: HashMap<(TagKind, String), String> = counts
			.into_iter()
			.map(|(key, spellings)| {
				let best = spellings
					.into_iter()
					.map(|(spelling, pages)| (pages.len(), spelling))
					.max_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)))
					.map(|(_, spelling)| spelling)
					.unwrap_or_default();
				(key, best)
			})
			.collect();
		let mut names = HashMap::new();
		for ((kind, folded), best) in &chosen {
			let name = match kind {
				TagKind::Tag => best.clone(),
				TagKind::Category => ancestors(folded)
					.map(|path| {
						let spelled = chosen
							.get(&(TagKind::Category, path.to_string()))
							.map_or(path, String::as_str);
						spelled.rsplit('/').next().unwrap_or(spelled)
					})
					.collect::<Vec<_>>()
					.join("/"),
			};
			names.insert((*kind, folded.clone()), name);
		}
		Self { names }
	}

	/// How the workspace spells `name`; itself if no page has it.
	pub fn spell(&self, kind: TagKind, name: &str) -> String {
		match self.names.get(&(kind, fold(name))) {
			Some(name) => name.clone(),
			None => name.to_string(),
		}
	}
}

/// The categories that hold `category`, itself included, from the outermost: `a/b/c` is
/// in `a`, `a/b` and `a/b/c`.
pub fn ancestors(category: &str) -> impl Iterator<Item = &str> {
	category
		.match_indices('/')
		.map(|(at, _)| &category[..at])
		.chain(std::iter::once(category))
}

/// A name in a URL: lowercase letters and digits, the rest as `-`. `type theory` is
/// `type-theory`.
pub fn slug(name: &str) -> String {
	let mut slug = String::new();
	for c in name.chars().flat_map(char::to_lowercase) {
		if c.is_alphanumeric() {
			slug.push(c);
		} else if !slug.is_empty() && !slug.ends_with('-') {
			slug.push('-');
		}
	}
	match slug.trim_end_matches('-') {
		"" => "-".to_string(),
		slug => slug.to_string(),
	}
}

/// The pages the build makes: for each tag and category of `filed` that no page of
/// `claimed` is the page of, its file in [`GENERATED_DIR`] (relative to it) and its
/// content. Categories that only hold others get one too.
pub fn generated_pages(
	config: &crate::WikiConfig,
	filed: &[(TagKind, String)],
	claimed: &[(TagKind, String)],
) -> std::collections::BTreeMap<String, String> {
	use std::collections::BTreeSet;
	let mut names: BTreeSet<(TagKind, String)> = BTreeSet::new();
	for (kind, name) in filed {
		match kind {
			TagKind::Tag => {
				names.insert((*kind, name.clone()));
			}
			TagKind::Category => {
				names.extend(ancestors(name).map(|name| (*kind, name.to_string())));
			}
		}
	}
	let mut pages = std::collections::BTreeMap::new();
	let mut taken: BTreeSet<String> = BTreeSet::new();
	for (kind, name) in names {
		if claimed.contains(&(kind, name.clone())) {
			continue;
		}
		let (directory, variable) = match kind {
			TagKind::Tag => (&config.tags, TAG_PAGE_VARIABLE),
			TagKind::Category => (&config.categories, CATEGORY_PAGE_VARIABLE),
		};
		// Under the namespace the page imports `std.wiki` as.
		let variable = variable.strip_prefix("std.").unwrap_or(variable);
		let slug = name.split('/').map(slug).collect::<Vec<_>>().join("/");
		// Names that make the same slug: the later ones are numbered.
		let mut path = format!("{directory}/{slug}");
		let mut n = 1;
		while !taken.insert(path.clone()) {
			n += 1;
			path = format!("{directory}/{slug}-{n}");
		}
		let what = match kind {
			TagKind::Tag => "tag",
			TagKind::Category => "category",
		};
		// Like every page, it starts with the workspace's prelude, which has the site's
		// layout.
		let content = format!(
			":: The page of the {what} `{name}`, made by the build. A page that exports\n\
			:: `{variable} = {name}` replaces it.\n:import std.wiki\n\
			:set nml.reference_key = {path}\n:set nml.output = {path}.html\n\
			:export {variable} = {name}\n:export std.nav.hidden = true\n\
			\n# {name}\n\n:wiki-pages\n"
		);
		pages.insert(format!("{path}.nml"), content);
	}
	pages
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
	fn spellings_follow_most_pages() {
		let spellings = Spellings::new([
			(1, TagKind::Tag, "Compiled"),
			(2, TagKind::Tag, "compiled"),
			(3, TagKind::Tag, "compiled"),
			(1, TagKind::Tag, "Rust"),
			(2, TagKind::Tag, "rust"),
			(1, TagKind::Category, "Languages/Systems"),
			(2, TagKind::Category, "languages/systems"),
			(3, TagKind::Category, "languages/scripting"),
			(4, TagKind::Category, "Tools"),
		]);
		assert_eq!(spellings.spell(TagKind::Tag, "COMPILED"), "compiled");
		// A tie: the first in alphabetical order.
		assert_eq!(spellings.spell(TagKind::Tag, "rust"), "Rust");
		assert_eq!(spellings.spell(TagKind::Category, "LANGUAGES"), "languages");
		// The path follows how its parts are spelled: `languages` by 3 pages to 1.
		assert_eq!(
			spellings.spell(TagKind::Category, "languages/SYSTEMS"),
			"languages/Systems"
		);
		assert_eq!(spellings.spell(TagKind::Category, "tools"), "Tools");
		assert_eq!(spellings.spell(TagKind::Tag, "unknown"), "unknown");
	}

	#[test]
	fn slugs() {
		assert_eq!(slug("Type theory"), "type-theory");
		assert_eq!(slug("C++ / C#"), "c-c");
		assert_eq!(slug("Été"), "été");
		assert_eq!(slug("!"), "-");
	}

	#[test]
	fn pages_of_tags_and_categories() {
		let config = crate::WikiConfig::default();
		let filed = [
			(TagKind::Tag, "Type theory".to_string()),
			(TagKind::Tag, "type-theory".to_string()),
			(TagKind::Tag, "rust".to_string()),
			(TagKind::Category, "languages/rust".to_string()),
		];
		let claimed = [(TagKind::Tag, "rust".to_string())];
		let pages = generated_pages(&config, &filed, &claimed);
		assert_eq!(
			pages.keys().collect::<Vec<_>>(),
			[
				"categories/languages.nml",
				"categories/languages/rust.nml",
				"tags/type-theory-2.nml",
				"tags/type-theory.nml",
			]
		);
		assert_eq!(
			pages["categories/languages/rust.nml"],
			":: The page of the category `languages/rust`, made by the build. A page that exports\n\
			:: `wiki.category_page = languages/rust` replaces it.\n\
			:import std.wiki\n\
			:set nml.reference_key = categories/languages/rust\n\
			:set nml.output = categories/languages/rust.html\n\
			:export wiki.category_page = languages/rust\n:export std.nav.hidden = true\n\
			\n# languages/rust\n\n:wiki-pages\n"
		);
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
