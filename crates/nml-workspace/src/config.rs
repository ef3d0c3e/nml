use std::ops::Range;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use globset::Glob;
use globset::GlobSet;
use globset::GlobSetBuilder;
use nml_diagnostics::Diagnostic;
use nml_diagnostics::DiagnosticKind;
use nml_diagnostics::DiagnosticMessage;
use nml_source::Source;
use nml_source::Token;
use serde::Deserialize;
use toml::Spanned;

/// The name of the configuration file, at the root of a workspace.
pub const CONFIG_FILE: &str = "nml.toml";

/// A workspace's `nml.toml`.
#[derive(Debug, Clone)]
pub struct Config {
	/// Patterns of the files that are pages, relative to the workspace root. Every other
	/// `.nml` file is a library.
	pub pages: Vec<String>,
	pub exclude: Vec<String>,
	page_set: GlobSet,
	exclude_set: GlobSet,
	/// The output directory, relative to the workspace root.
	pub output: PathBuf,
	/// The workspace database, relative to the workspace root.
	pub database: PathBuf,
	pub html: HtmlConfig,
	/// The external renderers: their programs and LaTeX environments.
	pub render: nml_render::Renderers,
	/// The keywords of task states: `[agenda]`.
	pub agenda: nml_document::TaskStates,
	/// The runners of `:run` blocks, by name: `[run.<name>]`.
	pub runners: std::collections::BTreeMap<String, nml_render::Runner>,
	pub modules: Vec<Module>,
	pub spell: SpellConfig,
	pub wiki: WikiConfig,
	/// The apps the language server runs, by name: `[apps]`. Each is the Lua file it starts
	/// from, or a directory with an `init.lua`, relative to the workspace root. Apps are
	/// trusted: their Lua has files, programs and native modules, which pages' Lua has not.
	pub apps: std::collections::BTreeMap<String, PathBuf>,
	/// A file every page starts with, as `:include` takes it from the workspace root: its
	/// prologue before the page's, and its content after the page's prologue.
	pub prelude: Option<String>,
}

/// The `[wiki]` section: the pages the build makes for tags and categories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WikiConfig {
	/// Whether the build makes a page for each tag and category that no page claims.
	pub generate: bool,
	/// Where tags' pages are written, in the output directory: `tags/<tag>.html`.
	pub tags: String,
	/// Where categories' pages are written: `categories/<path>.html`.
	pub categories: String,
	/// Whether a reference to a page that does not exist is a warning, the page to write
	/// later, instead of an error.
	pub missing_pages: bool,
}

impl Default for WikiConfig {
	fn default() -> Self {
		Self {
			generate: true,
			tags: "tags".into(),
			categories: "categories".into(),
			missing_pages: false,
		}
	}
}

/// The `[spell]` section: how prose is checked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpellConfig {
	/// The checker, if prose is checked.
	pub checker: Option<SpellChecker>,
	/// Words that are correct.
	pub words: Vec<String>,
	/// Where `words` is written, to add one.
	pub words_range: Option<Range<usize>>,
	/// The rules not to check, by the checker's name for them.
	pub rules_off: Vec<String>,
	/// Harper's English dialect: `american` by default.
	pub dialect: Option<String>,
	pub grammalecte: GrammalecteConfig,
}

impl SpellConfig {
	/// The text of `nml.toml`, `text`, with `word` added to `[spell]`'s `words`.
	pub fn with_word(&self, text: &str, word: &str) -> String {
		let quoted = toml::Value::String(word.to_string()).to_string();
		if let Some(range) = &self.words_range {
			let array = &text[range.clone()];
			let inner = array[1..array.len() - 1].trim_end();
			let close = range.start + 1 + inner.len();
			let insert = match inner.trim_start() {
				"" => quoted,
				inner if inner.ends_with(',') => format!(" {quoted}"),
				_ => format!(", {quoted}"),
			};
			return format!("{}{insert}{}", &text[..close], &text[close..]);
		}
		let words = format!("words = [{quoted}]\n");
		let mut offset = 0;
		for line in text.split_inclusive('\n') {
			offset += line.len();
			if line.trim() == "[spell]" {
				let newline = if line.ends_with('\n') { "" } else { "\n" };
				return format!("{}{newline}{words}{}", &text[..offset], &text[offset..]);
			}
		}
		let separator = match text {
			"" => "",
			_ if text.ends_with("\n\n") => "",
			_ if text.ends_with('\n') => "\n",
			_ => "\n\n",
		};
		format!("{text}{separator}[spell]\n{words}")
	}
}

/// The checkers of `[spell]`'s `checker`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpellChecker {
	/// English, with Harper.
	Harper,
	/// French, with Grammalecte.
	Grammalecte,
}

/// The names of the checkers.
pub const SPELL_CHECKERS: [&str; 2] = ["harper", "grammalecte"];

/// The `[spell.grammalecte]` section.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GrammalecteConfig {
	/// The Python program: `python3` by default.
	pub python: Option<String>,
	/// The directory holding the `grammalecte` package, relative to the workspace root; `~`
	/// is the home directory.
	pub path: Option<PathBuf>,
	/// Grammalecte's options, on or off.
	pub options: std::collections::BTreeMap<String, bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HtmlConfig {
	/// The `lang` of every page.
	pub language: Option<String>,
	/// Stylesheet URLs, linked from every page. A relative URL is relative to the output
	/// directory.
	pub stylesheets: Vec<String>,
	pub icon: Option<String>,
	/// Whether pages link the default stylesheet, `nml.css`.
	pub default_style: bool,
	/// Whether pages can be searched: the build writes an index of their text and the
	/// script that searches it, which pages load.
	pub search: bool,
	/// Whether pages can show the graph of the pages: the build writes the pages and their
	/// links, and the script that draws them, which pages load.
	pub graph: bool,
	/// The theme of highlighted code, one of syntect's built-in themes.
	pub code_theme: String,
	/// The theme of highlighted code in the dark color scheme.
	pub code_theme_dark: String,
	/// The directory, relative to the workspace root, whose files are copied as they are to
	/// the output directory, at the same paths.
	pub static_dir: Option<PathBuf>,
	/// Where `static` is set in the configuration.
	pub static_range: Range<usize>,
}

/// The `[render]` section: the programs, and `[render.tex.<name>]` LaTeX environments.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRender {
	latex: Option<String>,
	dvisvgm: Option<String>,
	dot: Option<String>,
	typst: Option<String>,
	#[serde(default)]
	tex: std::collections::BTreeMap<String, RawTexEnvironment>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTexEnvironment {
	#[serde(default)]
	preamble: String,
	font_size: Option<u32>,
	#[serde(default)]
	block_prepend: String,
	latex: Option<String>,
}

/// The `[wiki]` section.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawWiki {
	generate: Option<bool>,
	tags: Option<String>,
	categories: Option<String>,
	missing: Option<RawMissing>,
}

/// What a reference to a page that does not exist is: `missing` of `[wiki]`.
#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum RawMissing {
	Error,
	Warn,
}

/// The `[agenda]` section.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAgenda {
	todo: Option<Vec<String>>,
	done: Option<Vec<String>>,
}

/// The `[spell]` section.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSpell {
	checker: Option<Spanned<String>>,
	words: Option<Spanned<Vec<String>>>,
	#[serde(default)]
	rules_off: Vec<String>,
	dialect: Option<String>,
	#[serde(default)]
	grammalecte: RawGrammalecte,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGrammalecte {
	python: Option<String>,
	path: Option<PathBuf>,
	#[serde(default)]
	options: std::collections::BTreeMap<String, bool>,
}

/// A `[run.<name>]` section.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRunner {
	command: Spanned<Vec<String>>,
	extension: Option<String>,
	timeout: Option<u64>,
	#[serde(default)]
	env: std::collections::BTreeMap<String, String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHtml {
	language: Option<String>,
	#[serde(default)]
	stylesheets: Vec<String>,
	icon: Option<String>,
	default_style: Option<bool>,
	#[serde(default)]
	search: bool,
	#[serde(default)]
	graph: bool,
	code_theme: Option<Spanned<String>>,
	code_theme_dark: Option<Spanned<String>>,
	#[serde(rename = "static")]
	static_dir: Option<Spanned<PathBuf>>,
}

/// A `[[module]]` section: `:import name.a.b` resolves to `<root>/a/b.nml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Module {
	pub name: String,
	/// Relative to the workspace root.
	pub root: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
	#[serde(default)]
	pages: Option<Vec<Spanned<String>>>,
	#[serde(default)]
	exclude: Vec<Spanned<String>>,
	output: Option<PathBuf>,
	database: Option<PathBuf>,
	#[serde(default)]
	html: RawHtml,
	#[serde(default)]
	render: RawRender,
	#[serde(default)]
	run: std::collections::BTreeMap<String, RawRunner>,
	agenda: Option<Spanned<RawAgenda>>,
	#[serde(default, rename = "module")]
	modules: Vec<RawModule>,
	#[serde(default)]
	spell: RawSpell,
	#[serde(default)]
	wiki: RawWiki,
	#[serde(default)]
	apps: std::collections::BTreeMap<String, PathBuf>,
	prelude: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawModule {
	name: Spanned<String>,
	root: PathBuf,
}

impl Config {
	/// Parses and checks the content of `nml.toml`.
	pub fn parse(source: Arc<Source>) -> Result<Self, Vec<Diagnostic>> {
		let token = |range| Token::new(source.clone(), range);
		let raw: Raw = toml::from_str(source.content()).map_err(|error| {
			let kind = DiagnosticKind::ConfigError {
				message: error.message().to_string(),
			};
			let location = token(error.span().unwrap_or(0..0));
			vec![Diagnostic::new(kind, DiagnosticMessage::new(location))]
		})?;

		let mut diagnostics = Vec::new();
		let default_pages = vec![Spanned::new(0..0, "**/*.nml".to_string())];
		let pages = raw.pages.unwrap_or(default_pages);
		let mut globs = |patterns: &[Spanned<String>]| {
			let mut set = GlobSetBuilder::new();
			for pattern in patterns {
				match Glob::new(pattern.get_ref()) {
					Ok(glob) => {
						set.add(glob);
					}
					Err(error) => {
						let kind = DiagnosticKind::InvalidGlob {
							pattern: pattern.get_ref().clone(),
							message: error.kind().to_string(),
						};
						let location = DiagnosticMessage::new(token(pattern.span()));
						diagnostics.push(Diagnostic::new(kind, location));
					}
				}
			}
			set.build().unwrap_or_else(|_| GlobSet::empty())
		};
		let page_set = globs(&pages);
		let exclude_set = globs(&raw.exclude);

		let mut modules: Vec<(Module, Token)> = Vec::new();
		for module in raw.modules {
			let name = module.name.get_ref();
			let location = token(module.name.span());
			if !is_module_name(name) {
				let kind = DiagnosticKind::InvalidModuleName { name: name.clone() };
				diagnostics.push(Diagnostic::new(kind, DiagnosticMessage::new(location)));
				continue;
			}
			if let Some((_, first)) = modules.iter().find(|(m, _)| m.name == *name) {
				let kind = DiagnosticKind::DuplicateModule { name: name.clone() };
				let diagnostic = Diagnostic::new(kind, DiagnosticMessage::new(location))
					.with(DiagnosticMessage::fluent(first.clone(), "first"));
				diagnostics.push(diagnostic);
				continue;
			}
			let module = Module {
				name: name.clone(),
				root: module.root,
			};
			modules.push((module, location));
		}

		let mut check_theme = |theme: Option<Spanned<String>>, default: &str| match theme {
			Some(theme) => {
				let themes = nml_render::theme_names();
				if !themes.contains(&theme.get_ref().as_str()) {
					let kind = DiagnosticKind::UnknownCodeTheme {
						theme: theme.get_ref().clone(),
						themes: themes.join(", "),
					};
					let location = DiagnosticMessage::new(token(theme.span()));
					diagnostics.push(Diagnostic::new(kind, location));
				}
				theme.into_inner()
			}
			None => default.to_string(),
		};
		let code_theme = check_theme(raw.html.code_theme, nml_render::DEFAULT_THEME);
		let code_theme_dark = check_theme(raw.html.code_theme_dark, nml_render::DEFAULT_DARK_THEME);
		let html = HtmlConfig {
			language: raw.html.language,
			stylesheets: raw.html.stylesheets,
			icon: raw.html.icon,
			default_style: raw.html.default_style.unwrap_or(true),
			search: raw.html.search,
			graph: raw.html.graph,
			code_theme,
			code_theme_dark,
			static_range: (raw.html.static_dir.as_ref()).map_or(0..0, Spanned::span),
			static_dir: raw.html.static_dir.map(Spanned::into_inner),
		};

		let defaults = nml_render::Renderers::default();
		let render = nml_render::Renderers {
			latex: raw.render.latex.unwrap_or(defaults.latex),
			dvisvgm: raw.render.dvisvgm.unwrap_or(defaults.dvisvgm),
			dot: raw.render.dot.unwrap_or(defaults.dot),
			typst: raw.render.typst.unwrap_or(defaults.typst),
			tex_environments: raw
				.render
				.tex
				.into_iter()
				.map(|(name, env)| {
					let env = nml_render::TexEnvironment {
						preamble: env.preamble,
						font_size: env.font_size,
						block_prepend: env.block_prepend,
						latex: env.latex,
					};
					(name, env)
				})
				.collect(),
		};

		let mut runners = std::collections::BTreeMap::new();
		for (name, runner) in raw.run {
			if runner.command.get_ref().is_empty() {
				let kind = DiagnosticKind::ConfigError {
					message: format!("the command of runner `{name}` is empty"),
				};
				let location = DiagnosticMessage::new(token(runner.command.span()));
				diagnostics.push(Diagnostic::new(kind, location));
				continue;
			}
			let runner = nml_render::Runner {
				extension: runner.extension.unwrap_or_else(|| name.clone()),
				command: runner.command.into_inner(),
				timeout: runner.timeout.unwrap_or(nml_render::DEFAULT_RUN_TIMEOUT),
				env: runner.env,
			};
			runners.insert(name, runner);
		}

		let defaults = nml_document::TaskStates::default();
		let agenda_span = raw.agenda.as_ref().map_or(0..0, Spanned::span);
		let raw_agenda = raw.agenda.map(Spanned::into_inner).unwrap_or_default();
		let agenda = nml_document::TaskStates {
			todo: raw_agenda.todo.unwrap_or(defaults.todo),
			done: raw_agenda.done.unwrap_or(defaults.done),
		};
		let keywords = agenda.todo.iter().chain(&agenda.done);
		let mut seen = std::collections::HashSet::new();
		for keyword in keywords {
			let valid = !keyword.is_empty()
				&& keyword
					.chars()
					.all(|c| c.is_alphanumeric() || c == '_' || c == '-');
			let message = if !valid {
				Some(format!(
					"`{keyword}` is not a task state: it must be a single word"
				))
			} else if !seen.insert(keyword) {
				Some(format!("the task state `{keyword}` is given twice"))
			} else {
				None
			};
			if let Some(message) = message {
				let kind = DiagnosticKind::ConfigError { message };
				diagnostics.push(Diagnostic::new(
					kind,
					DiagnosticMessage::new(token(agenda_span.clone())),
				));
			}
		}

		let checker = match raw.spell.checker {
			None => None,
			Some(checker) => match checker.get_ref().as_str() {
				"harper" => Some(SpellChecker::Harper),
				"grammalecte" => Some(SpellChecker::Grammalecte),
				name => {
					let kind = DiagnosticKind::ConfigError {
						message: format!(
							"unknown checker `{name}`: it is one of `{}`",
							SPELL_CHECKERS.join("`, `")
						),
					};
					let location = DiagnosticMessage::new(token(checker.span()));
					diagnostics.push(Diagnostic::new(kind, location));
					None
				}
			},
		};
		let spell = SpellConfig {
			checker,
			words_range: raw.spell.words.as_ref().map(Spanned::span),
			words: raw.spell.words.map(Spanned::into_inner).unwrap_or_default(),
			rules_off: raw.spell.rules_off,
			dialect: raw.spell.dialect,
			grammalecte: GrammalecteConfig {
				python: raw.spell.grammalecte.python,
				path: raw.spell.grammalecte.path,
				options: raw.spell.grammalecte.options,
			},
		};

		if !diagnostics.is_empty() {
			return Err(diagnostics);
		}
		Ok(Self {
			agenda,
			pages: pages.into_iter().map(Spanned::into_inner).collect(),
			exclude: raw.exclude.into_iter().map(Spanned::into_inner).collect(),
			page_set,
			exclude_set,
			output: raw.output.unwrap_or_else(|| "public".into()),
			database: raw.database.unwrap_or_else(|| ".nml/index.db".into()),
			html,
			render,
			runners,
			modules: modules.into_iter().map(|(module, _)| module).collect(),
			spell,
			wiki: {
				let defaults = WikiConfig::default();
				let directory = |value: Option<String>, default: String| {
					value
						.map(|value| value.trim_matches('/').to_string())
						.filter(|value| !value.is_empty())
						.unwrap_or(default)
				};
				WikiConfig {
					generate: raw.wiki.generate.unwrap_or(defaults.generate),
					tags: directory(raw.wiki.tags, defaults.tags),
					categories: directory(raw.wiki.categories, defaults.categories),
					missing_pages: raw.wiki.missing == Some(RawMissing::Warn),
				}
			},
			apps: raw.apps,
			prelude: raw.prelude.filter(|prelude| !prelude.trim().is_empty()),
		})
	}

	/// The module path a file is imported as (`std.toc` for `<root of std>/toc.nml`), if it
	/// is under a module root. `path` is relative to the workspace root, with `/`
	/// separators.
	pub fn module_path(&self, path: &str) -> Option<String> {
		let stem = path.strip_suffix(".nml")?;
		self.modules.iter().find_map(|module| {
			let root: Vec<_> = module
				.root
				.components()
				.filter_map(|c| match c {
					std::path::Component::Normal(part) => Some(part.to_string_lossy()),
					_ => None,
				})
				.collect();
			let root = root.join("/");
			let rest = stem.strip_prefix(&root)?.strip_prefix('/')?;
			Some(format!("{}.{}", module.name, rest.replace('/', ".")))
		})
	}

	/// Whether a file, relative to the workspace root, is a page.
	pub fn is_page(&self, path: &Path) -> bool {
		self.page_set.is_match(path) && !self.exclude_set.is_match(path)
	}
}

/// A module name is a word: it is the first part of an import path.
fn is_module_name(name: &str) -> bool {
	let mut chars = name.chars();
	chars.next().is_some_and(|c| c.is_alphabetic() || c == '_')
		&& chars.all(|c| c.is_alphanumeric() || c == '_' || c == '-')
}

#[cfg(test)]
mod tests {
	use nml_diagnostics::assert_diagnostics;
	use nml_source::Url;

	use super::*;

	fn parse(text: &str) -> Result<Config, Vec<Diagnostic>> {
		let url = Url::parse("file:///w/nml.toml").unwrap();
		Config::parse(Arc::new(Source::new(url, text.into(), 0)))
	}

	#[test]
	fn defaults() {
		let config = parse("").unwrap();
		assert_eq!(config.pages, ["**/*.nml"]);
		assert_eq!(config.output, Path::new("public"));
		assert_eq!(config.database, Path::new(".nml/index.db"));
		assert!(config.modules.is_empty());
		assert_eq!(config.html.code_theme, nml_render::DEFAULT_THEME);
		assert_eq!(config.html.code_theme_dark, nml_render::DEFAULT_DARK_THEME);
		assert!(config.html.default_style);
		assert!(config.is_page(Path::new("a/b.nml")));
		assert!(!config.is_page(Path::new("a/b.txt")));
	}

	#[test]
	fn full() {
		let config = parse(
			r#"
pages = ["pages/**/*.nml", "index.nml"]
exclude = ["pages/drafts/**"]
output = "site"
database = "index.db"

[html]
language = "en"
stylesheets = ["style.css"]
icon = "icon.png"
code_theme = "Solarized (light)"
code_theme_dark = "Solarized (dark)"
default_style = false
static = "static"

[render]
dot = "/opt/bin/dot"

[render.tex.tikz]
preamble = "\\usepackage{tikz}"
font_size = 11
block_prepend = "\\centering"
latex = "lualatex"

[[module]]
name = "std"
root = "modules/std"

[[module]]
name = "nav"
root = "lib/nav"
"#,
		)
		.unwrap();
		assert!(config.is_page(Path::new("pages/a/b.nml")));
		assert!(config.is_page(Path::new("index.nml")));
		assert!(!config.is_page(Path::new("pages/drafts/x.nml")));
		assert!(!config.is_page(Path::new("lib/nav/menu.nml")));
		assert_eq!(config.output, Path::new("site"));
		assert_eq!(config.html.language.as_deref(), Some("en"));
		assert_eq!(config.html.stylesheets, ["style.css"]);
		assert_eq!(config.html.code_theme, "Solarized (light)");
		assert_eq!(config.html.code_theme_dark, "Solarized (dark)");
		assert!(!config.html.default_style);
		assert_eq!(config.html.static_dir.as_deref(), Some(Path::new("static")));
		assert_eq!(config.render.dot, "/opt/bin/dot");
		assert_eq!(config.render.latex, "latex");
		assert_eq!(
			config.render.tex_environments,
			[(
				"tikz".to_string(),
				nml_render::TexEnvironment {
					preamble: "\\usepackage{tikz}".into(),
					font_size: Some(11),
					block_prepend: "\\centering".into(),
					latex: Some("lualatex".into()),
				}
			)]
		);
		assert_eq!(
			config.modules,
			[
				Module {
					name: "std".into(),
					root: "modules/std".into()
				},
				Module {
					name: "nav".into(),
					root: "lib/nav".into()
				}
			]
		);
	}

	#[test]
	fn errors() {
		let diagnostics = parse("pages = [\"a\"\n").unwrap_err();
		assert_diagnostics!(diagnostics, [3002]);

		let diagnostics = parse("output = \"x\"\ncolour = 1\n").unwrap_err();
		assert_diagnostics!(diagnostics, [3002 @ 13..19]);

		let diagnostics = parse(
			"pages = [\"a/{b\"]\n[[module]]\nname = \"a.b\"\nroot = \"x\"\n\
			[[module]]\nname = \"m\"\nroot = \"x\"\n[[module]]\nname = \"m\"\nroot = \"y\"\n",
		)
		.unwrap_err();
		assert_diagnostics!(diagnostics, [3003 @ 9..15, 3004 @ 35..40, 3005 @ 103..106]);

		let diagnostics = parse("[html]\ncode_theme = \"nope\"\n").unwrap_err();
		assert_diagnostics!(diagnostics, [3011 @ 20..26]);
		let diagnostics =
			parse("[html]\ncode_theme = \"no\"\ncode_theme_dark = \"nope\"\n").unwrap_err();
		assert_diagnostics!(diagnostics, [3011 @ 20..24, 3011 @ 43..49]);
	}

	#[test]
	fn runners() {
		let config = parse(
			"[run.R]\ncommand = [\"Rscript\", \"{file}\"]\ntimeout = 60\n\
			env = { R_LIBS = \"lib\" }\n\
			[run.python]\ncommand = [\"python3\", \"-\"]\nextension = \"py\"\n",
		)
		.unwrap();
		assert_eq!(
			config.runners.get("R"),
			Some(&nml_render::Runner {
				command: vec!["Rscript".into(), "{file}".into()],
				extension: "R".into(),
				timeout: 60,
				env: [("R_LIBS".to_string(), "lib".to_string())].into(),
			})
		);
		let python = &config.runners["python"];
		assert_eq!(python.extension, "py");
		assert_eq!(python.timeout, nml_render::DEFAULT_RUN_TIMEOUT);
		assert!(python.env.is_empty());
		assert!(parse("").unwrap().runners.is_empty());

		let diagnostics = parse("[run.sh]\ncommand = []\n").unwrap_err();
		assert_diagnostics!(diagnostics, [3002 @ 19..21]);
		let diagnostics = parse("[run.sh]\nprogram = \"sh\"\n").unwrap_err();
		assert_diagnostics!(diagnostics, [3002]);
	}

	#[test]
	fn module_paths() {
		let config = parse(
			"[[module]]\nname = \"std\"\nroot = \"modules/std\"\n\
			[[module]]\nname = \"nav\"\nroot = \"./lib/nav/\"\n",
		)
		.unwrap();
		assert_eq!(
			config.module_path("modules/std/toc.nml").as_deref(),
			Some("std.toc")
		);
		assert_eq!(
			config.module_path("modules/std/a/b.nml").as_deref(),
			Some("std.a.b")
		);
		assert_eq!(
			config.module_path("lib/nav/menu.nml").as_deref(),
			Some("nav.menu")
		);
		assert_eq!(config.module_path("modules/stdx/toc.nml"), None);
		assert_eq!(config.module_path("modules/std.nml"), None);
		assert_eq!(config.module_path("index.nml"), None);
		assert_eq!(config.module_path("modules/std/toc.txt"), None);
	}

	#[test]
	fn spell() {
		assert_eq!(parse("").unwrap().spell, SpellConfig::default());
		let text = r#"
[spell]
checker = "grammalecte"
words = ["nml", "Neovim"]
rules_off = ["typo"]

[spell.grammalecte]
python = "python3.12"
path = "~/opt/grammalecte"
options = { nbsp = false }
"#;
		let spell = parse(text).unwrap().spell;
		assert_eq!(spell.checker, Some(SpellChecker::Grammalecte));
		assert_eq!(spell.words, ["nml", "Neovim"]);
		assert_eq!(&text[spell.words_range.unwrap()], r#"["nml", "Neovim"]"#);
		assert_eq!(spell.rules_off, ["typo"]);
		assert_eq!(spell.grammalecte.python.as_deref(), Some("python3.12"));
		assert!(!spell.grammalecte.options["nbsp"]);
		let diagnostics = parse("[spell]\nchecker = \"aspell\"").unwrap_err();
		assert_diagnostics!(diagnostics, [3002 @ 18..26]);
	}

	#[test]
	fn words_are_added() {
		let add = |text: &str| parse(text).unwrap().spell.with_word(text, "nml");
		assert_eq!(add(""), "[spell]\nwords = [\"nml\"]\n");
		assert_eq!(
			add("output = \"o\"\n"),
			"output = \"o\"\n\n[spell]\nwords = [\"nml\"]\n"
		);
		assert_eq!(
			add("[spell]\nchecker = \"harper\"\n"),
			"[spell]\nwords = [\"nml\"]\nchecker = \"harper\"\n"
		);
		assert_eq!(add("[spell]\nwords = []\n"), "[spell]\nwords = [\"nml\"]\n");
		assert_eq!(
			add("[spell]\nwords = [\"a\"]\n"),
			"[spell]\nwords = [\"a\", \"nml\"]\n"
		);
		assert_eq!(
			add("[spell]\nwords = [\n  \"a\",\n]\n"),
			"[spell]\nwords = [\n  \"a\", \"nml\"\n]\n"
		);
		let config = parse("[spell]\nwords = []").unwrap().spell;
		let text = config.with_word("[spell]\nwords = []", "it's \"x\"");
		assert_eq!(parse(&text).unwrap().spell.words, ["it's \"x\""]);
	}
}
