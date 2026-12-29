//! `nml search` and `nml pages`: the workspace's index for people and for pickers (fzf,
//! telescope, …).

use std::collections::HashMap;
use std::io::IsTerminal;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use nml_diagnostics::DiagnosticSeverity;
use nml_workspace::Index;
use nml_workspace::Role;
use nml_workspace::SearchHit;
use nml_workspace::wiki::TagKind;
use serde_json::json;

/// The index, updated, with a warning if files have errors: their last valid parse is
/// what is listed.
fn index(root: &Path) -> Result<Index, ExitCode> {
	match nml_build::updated_index(root) {
		Ok((index, diagnostics)) => {
			let errors = diagnostics
				.iter()
				.filter(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error)
				.count();
			if errors > 0 {
				eprintln!("warning: {errors} error(s) in the workspace: `nml build` shows them");
			}
			Ok(index)
		}
		Err(error) => {
			eprintln!("error: {error}");
			Err(ExitCode::FAILURE)
		}
	}
}

/// Styles for a terminal, or none.
struct Style {
	terminal: bool,
}

impl Style {
	fn new() -> Self {
		Self {
			terminal: std::io::stdout().is_terminal(),
		}
	}

	fn paint(&self, code: &str, text: &str) -> String {
		match self.terminal {
			true => format!("\x1b[{code}m{text}\x1b[0m"),
			false => text.to_string(),
		}
	}

	/// The markers of matches in snippets.
	fn markers(&self) -> (&'static str, &'static str) {
		match self.terminal {
			true => ("\x1b[1;31m", "\x1b[0m"),
			false => ("", ""),
		}
	}
}

/// Where a hit is in the output: its page's URL and the heading's fragment.
fn url(hit: &SearchHit) -> String {
	match &hit.section.anchor {
		Some(anchor) => format!("{}#{anchor}", hit.output),
		None => hit.output.clone(),
	}
}

/// What a hit is: `Page › Heading`, or the page alone before its first heading or at the
/// heading that is its title.
fn location(hit: &SearchHit) -> String {
	match hit.section.title.as_str() {
		"" => hit.unit_title.clone(),
		title if title == hit.unit_title => hit.unit_title.clone(),
		title => format!("{} › {title}", hit.unit_title),
	}
}

/// Prints the sections that match `query`, the best first: `path:line:column: Page ›
/// Heading: snippet`, as grep's `--vimgrep` does, or JSON. Fails if nothing matches.
pub(crate) fn search(root: &Path, query: &[String], limit: usize, json: bool) -> ExitCode {
	let index = match index(root) {
		Ok(index) => index,
		Err(code) => return code,
	};
	let style = Style::new();
	let markers = if json { ("", "") } else { style.markers() };
	let hits = match index.search(&query.join(" "), limit, markers) {
		Ok(hits) => hits,
		Err(error) => {
			eprintln!("error: {error}");
			return ExitCode::FAILURE;
		}
	};
	let mut out = std::io::stdout().lock();
	if json {
		let hits: Vec<_> = (hits.iter())
			.map(|hit| {
				json!({
					"path": hit.section.path,
					"line": hit.section.line + 1,
					"page": hit.unit,
					"pageTitle": hit.unit_title,
					"title": hit.section.title,
					"anchor": hit.section.anchor,
					"url": url(hit),
					"snippet": hit.snippet,
				})
			})
			.collect();
		let _ = writeln!(out, "{}", serde_json::Value::from(hits));
	} else {
		for hit in &hits {
			let _ = writeln!(
				out,
				"{}:{}:1: {}: {}",
				style.paint("35", &hit.section.path),
				style.paint("32", &(hit.section.line + 1).to_string()),
				style.paint("1", &location(hit)),
				hit.snippet,
			);
		}
	}
	match hits.is_empty() {
		true => ExitCode::FAILURE,
		false => ExitCode::SUCCESS,
	}
}

/// Prints every page: its path, title, tags and categories, separated by tabs, or JSON.
pub(crate) fn pages(
	root: &Path,
	json: bool,
	tag: Option<&str>,
	category: Option<&str>,
) -> ExitCode {
	let index = match index(root) {
		Ok(index) => index,
		Err(code) => return code,
	};
	// The pages with the tag and in the category, if given.
	let mut kept: Option<std::collections::HashSet<String>> = None;
	for (kind, name) in [(TagKind::Tag, tag), (TagKind::Category, category)] {
		let Some(name) = name else { continue };
		let paths: std::collections::HashSet<String> = match index.tagged(kind, name) {
			Ok(paths) => paths.into_iter().collect(),
			Err(error) => {
				eprintln!("error: {error}");
				return ExitCode::FAILURE;
			}
		};
		kept = Some(match kept {
			Some(kept) => kept.intersection(&paths).cloned().collect(),
			None => paths,
		});
	}
	let (units, tags) = match (index.units(), index.tags()) {
		(Ok(units), Ok(tags)) => (units, tags),
		(Err(error), _) | (_, Err(error)) => {
			eprintln!("error: {error}");
			return ExitCode::FAILURE;
		}
	};
	let mut filed: HashMap<String, (Vec<String>, Vec<String>)> = HashMap::new();
	for (path, kind, name) in tags {
		let (tags, categories) = filed.entry(path).or_default();
		match kind {
			TagKind::Tag => tags.push(name),
			TagKind::Category => categories.push(name),
		}
	}
	// Not the pages the build makes for tags and categories.
	let generated = format!("{}/", nml_workspace::wiki::GENERATED_DIR);
	let pages = (units.into_iter())
		.filter(|unit| unit.role == Role::Page && !unit.path.starts_with(&generated))
		.filter(|unit| kept.as_ref().is_none_or(|kept| kept.contains(&unit.path)));
	let mut out = std::io::stdout().lock();
	if json {
		let pages: Vec<_> = pages
			.map(|unit| {
				let (tags, categories) = filed.remove(&unit.path).unwrap_or_default();
				json!({
					"path": unit.path,
					"name": unit.name,
					"title": unit.title,
					"url": unit.output,
					"tags": tags,
					"categories": categories,
				})
			})
			.collect();
		let _ = writeln!(out, "{}", serde_json::Value::from(pages));
		return ExitCode::SUCCESS;
	}
	let style = Style::new();
	for unit in pages {
		let (tags, categories) = filed.remove(&unit.path).unwrap_or_default();
		let tags: Vec<_> = tags.iter().map(|tag| format!("#{tag}")).collect();
		let _ = writeln!(
			out,
			"{}\t{}\t{}\t{}",
			style.paint("35", &unit.path),
			style.paint("1", &unit.title),
			style.paint("36", &tags.join(" ")),
			style.paint("33", &categories.join(", ")),
		);
	}
	ExitCode::SUCCESS
}

/// Prints the graph of the pages: `from -> to` lines with how many references each edge
/// stands for, Graphviz's language, or JSON.
pub(crate) fn graph(root: &Path, dot: bool, json: bool) -> ExitCode {
	let index = match index(root) {
		Ok(index) => index,
		Err(code) => return code,
	};
	let graph = match nml_build::graph(&index) {
		Ok(graph) => graph,
		Err(error) => {
			eprintln!("error: {error}");
			return ExitCode::FAILURE;
		}
	};
	let mut out = std::io::stdout().lock();
	let _ = if json {
		writeln!(out, "{}", serde_json::to_string(&graph).unwrap_or_default())
	} else if dot {
		write!(out, "{}", graph.dot())
	} else {
		let mut result = Ok(());
		for edge in &graph.edges {
			let (from, to) = (&graph.nodes[edge.from].path, &graph.nodes[edge.to].path);
			result = result.and(writeln!(out, "{from} -> {to}\t{}", edge.count));
		}
		result
	};
	ExitCode::SUCCESS
}
