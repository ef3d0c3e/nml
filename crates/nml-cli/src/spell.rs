//! `nml spell`: the spelling and grammar issues of a workspace's pages.

use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use nml_build::WorkspaceResolver;
use nml_source::Source;
use nml_source::Url;

/// Checks the pages of the workspace at `root`, or only `files`, with the checker of
/// `[spell]`, and prints the issues. Fails if there are any.
pub(crate) fn spell(root: &Path, files: &[PathBuf]) -> ExitCode {
	match check(root, files) {
		Ok(0) => ExitCode::SUCCESS,
		Ok(_) => ExitCode::FAILURE,
		Err(error) => {
			eprintln!("error: {error}");
			ExitCode::FAILURE
		}
	}
}

/// How many issues there are.
fn check(root: &Path, files: &[PathBuf]) -> Result<usize, Box<dyn std::error::Error>> {
	let root = std::fs::canonicalize(root)?;
	let config = nml_build::config(&root)?;
	let mut checker = match nml_spell::checker(&config.spell, &root) {
		Some(checker) => checker?,
		None => return Err("`[spell]` in `nml.toml` sets no `checker`".into()),
	};
	let paths = match files.is_empty() {
		true => pages(&root, &config)?,
		false => (files.iter())
			.map(std::fs::canonicalize)
			.collect::<Result<_, _>>()?,
	};
	let resolver = Arc::new(
		WorkspaceResolver::new(root.clone(), config.modules.clone()).with_prelude(&config),
	);
	let language = nml_build::language();
	let mut cache = nml_spell::Cache::default();
	let mut seen = std::collections::HashSet::new();
	let mut diagnostics = Vec::new();
	for path in paths {
		let content = std::fs::read_to_string(&path)
			.map_err(|error| format!("cannot read {}: {error}", path.display()))?;
		let url = Url::from_file_path(&path).map_err(|()| "a path is absolute")?;
		let relative = (path.strip_prefix(&root).unwrap_or(&path).components())
			.map(|part| part.as_os_str().to_string_lossy())
			.collect::<Vec<_>>()
			.join("/");
		let source = Arc::new(Source::new(url, content, 0));
		let compiled = nml_lang::compile(&language, source, &relative, resolver.clone());
		let segments = nml_spell::segments(&compiled.unit.document);
		let issues = cache.check(checker.as_mut(), &segments)?;
		// An included file's issues are found in each page that includes it.
		for diagnostic in nml_spell::diagnostics(&segments, &issues) {
			let location = diagnostic.primary().location.root();
			if seen.insert((location.source().location().clone(), location.range())) {
				diagnostics.push(diagnostic);
			}
		}
	}
	crate::print_diagnostics(&diagnostics);
	eprintln!("{} issue(s), with {}", diagnostics.len(), checker.name());
	Ok(diagnostics.len())
}

/// The workspace's pages, in order.
fn pages(
	root: &Path,
	config: &nml_workspace::Config,
) -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
	let index = nml_workspace::Index::open(&root.join(&config.database))?;
	let scan = nml_workspace::scan(root, config, &index)?;
	let mut pages: Vec<_> = (scan.files.into_iter())
		.filter(|file| file.role == nml_workspace::Role::Page)
		.map(|file| file.absolute)
		.collect();
	pages.sort();
	Ok(pages)
}
