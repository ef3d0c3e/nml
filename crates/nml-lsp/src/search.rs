//! `nml/search`: the full-text search of `nml search`, for editor pickers.

use serde::Deserialize;
use serde::Serialize;

use crate::Result;
use crate::Server;

pub(crate) const SEARCH: &str = "nml/search";

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SearchParams {
	/// The words to search for; the last can be the start of a word.
	pub query: String,
	/// At most this many results.
	#[serde(default = "default_limit")]
	pub limit: usize,
	/// What is put around each match in snippets: none by default.
	#[serde(default)]
	pub markers: Option<(String, String)>,
}

fn default_limit() -> usize {
	50
}

/// A section that matches, the best first.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SearchResult {
	/// Where the section starts: its file, which can be an included one, and its line.
	pub uri: String,
	pub line: usize,
	/// The page that shows it, by workspace path, and its title.
	pub page: String,
	pub page_title: String,
	/// The heading's text, or empty for what is before the first heading.
	pub title: String,
	/// The heading's id in the page.
	pub anchor: Option<String>,
	/// The page's address in the output, with the anchor.
	pub url: String,
	/// The section's text around the matches.
	pub snippet: String,
}

impl Server {
	/// The sections of the workspace's pages that match, as last built: on save.
	pub(crate) fn search(&self, params: SearchParams) -> Result<Vec<SearchResult>> {
		let Some(index) = self.index() else {
			return Ok(Vec::new());
		};
		let (open, close) = params.markers.unwrap_or_default();
		let hits = index.search(&params.query, params.limit, (&open, &close))?;
		Ok(hits
			.into_iter()
			.filter_map(|hit| {
				let path = self.disk_path(&hit.section.path)?;
				let uri = nml_source::Url::from_file_path(path).ok()?;
				let url = match &hit.section.anchor {
					Some(anchor) => format!("{}#{anchor}", hit.output),
					None => hit.output.clone(),
				};
				Some(SearchResult {
					uri: uri.to_string(),
					line: hit.section.line,
					page: hit.unit,
					page_title: hit.unit_title,
					title: hit.section.title,
					anchor: hit.section.anchor,
					url,
					snippet: hit.snippet,
				})
			})
			.collect())
	}
}
