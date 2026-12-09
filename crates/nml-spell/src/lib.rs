//! Spelling and grammar checking of NML documents: their prose, mapped back to the source,
//! and the checkers that read it.

mod check;
mod grammalecte;
mod harper;
mod prose;

use std::fmt;
use std::ops::Range;

pub use check::Cache;
pub use check::checker;
pub use check::diagnostics;
pub use grammalecte::Grammalecte;
pub use grammalecte::GrammalecteOptions;
pub use harper::DIALECTS;
pub use harper::Harper;
pub use harper::HarperOptions;
pub use prose::Segment;
pub use prose::segments;

/// What an issue is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IssueKind {
	Spelling,
	Grammar,
	/// Typography, punctuation, style: what is correct but could be better.
	Style,
}

/// An issue a checker found in a segment.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Issue {
	/// Where it is, in the segment's text.
	pub range: Range<usize>,
	pub kind: IssueKind,
	pub message: String,
	/// The texts that could replace the range.
	pub suggestions: Vec<String>,
	/// The checker's name for the rule that found it.
	pub rule: String,
}

/// A checker could not check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckError(pub String);

impl fmt::Display for CheckError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.0)
	}
}

impl std::error::Error for CheckError {}

/// A spelling and grammar checker.
pub trait Checker {
	/// Its name, which diagnostics show as their source.
	fn name(&self) -> &'static str;

	/// The issues of each segment, in order. Issues in opaque ranges are dropped.
	fn check(&mut self, segments: &[&Segment]) -> Result<Vec<Vec<Issue>>, CheckError>;
}

/// Whether `word` is one of `words`, as written or in lowercase.
fn accepted(words: &[String], word: &str) -> bool {
	words
		.iter()
		.any(|accepted| accepted == word || *accepted == word.to_lowercase())
}
