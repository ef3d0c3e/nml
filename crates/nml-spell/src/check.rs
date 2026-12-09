//! Checking documents: the configured checker, a cache of the segments it read, and the
//! issues as diagnostics.

use std::collections::HashMap;
use std::ops::Range;
use std::path::Path;
use std::path::PathBuf;

use nml_diagnostics::Diagnostic;
use nml_diagnostics::DiagnosticKind;
use nml_diagnostics::DiagnosticMessage;
use nml_diagnostics::Edit;
use nml_diagnostics::Fix;
use nml_diagnostics::MessageContent;
use nml_source::Token;
use nml_workspace::SpellChecker;
use nml_workspace::SpellConfig;

use crate::CheckError;
use crate::Checker;
use crate::Grammalecte;
use crate::GrammalecteOptions;
use crate::Harper;
use crate::HarperOptions;
use crate::Issue;
use crate::IssueKind;
use crate::Segment;

/// How many suggestions an issue's fixes offer.
const SUGGESTIONS: usize = 5;

/// The checker `[spell]` configures, for a workspace at `root`; `None` if prose is not
/// checked.
pub fn checker(config: &SpellConfig, root: &Path) -> Option<Result<Box<dyn Checker>, CheckError>> {
	let checker: Result<Box<dyn Checker>, CheckError> = match config.checker? {
		SpellChecker::Harper => Harper::new(&HarperOptions {
			dialect: config.dialect.clone(),
			words: config.words.clone(),
			rules_off: config.rules_off.clone(),
		})
		.map(|harper| Box::new(harper) as _),
		SpellChecker::Grammalecte => {
			let grammalecte = &config.grammalecte;
			let mut options = GrammalecteOptions {
				words: config.words.clone(),
				rules_off: config.rules_off.clone(),
				options: grammalecte.options.clone(),
				path: grammalecte.path.as_ref().map(|path| resolve(path, root)),
				..GrammalecteOptions::default()
			};
			if let Some(python) = &grammalecte.python {
				options.python = python.clone();
			}
			Grammalecte::new(&options).map(|grammalecte| Box::new(grammalecte) as _)
		}
	};
	Some(checker)
}

/// A configured path: `~` is the home directory, and a relative path is from the root.
fn resolve(path: &Path, root: &Path) -> PathBuf {
	match (path.strip_prefix("~"), std::env::var_os("HOME")) {
		(Ok(rest), Some(home)) => PathBuf::from(home).join(rest),
		_ => root.join(path),
	}
}

/// The issues found in segments, by their text: a segment is checked again only when it
/// changes.
#[derive(Debug, Default)]
pub struct Cache {
	issues: HashMap<(String, Vec<Range<usize>>), Vec<Issue>>,
}

impl Cache {
	/// The issues of each segment, checking those that are not cached. Only these segments
	/// stay in the cache.
	pub fn check(
		&mut self,
		checker: &mut dyn Checker,
		segments: &[Segment],
	) -> Result<Vec<Vec<Issue>>, CheckError> {
		let key = |segment: &Segment| (segment.text().to_string(), segment.opaque().to_vec());
		let unknown: Vec<&Segment> = {
			let mut seen = std::collections::HashSet::new();
			(segments.iter())
				.filter(|segment| !self.issues.contains_key(&key(segment)))
				.filter(|segment| seen.insert(key(segment)))
				.collect()
		};
		let mut issues = std::mem::take(&mut self.issues);
		if !unknown.is_empty() {
			let found = checker.check(&unknown)?;
			issues.extend(unknown.iter().map(|segment| key(segment)).zip(found));
		}
		let result = (segments.iter())
			.map(|segment| issues[&key(segment)].clone())
			.collect();
		for segment in segments {
			let key = key(segment);
			if let Some(found) = issues.remove(&key) {
				self.issues.insert(key, found);
			}
		}
		Ok(result)
	}
}

/// The diagnostics of the issues of segments. Each suggestion is a fix, where the text is
/// written as is.
pub fn diagnostics(segments: &[Segment], issues: &[Vec<Issue>]) -> Vec<Diagnostic> {
	let mut diagnostics = Vec::new();
	for (segment, issues) in segments.iter().zip(issues) {
		for issue in issues {
			if let Some(diagnostic) = diagnostic(segment, issue) {
				diagnostics.push(diagnostic);
			}
		}
	}
	diagnostics
}

fn diagnostic(segment: &Segment, issue: &Issue) -> Option<Diagnostic> {
	let location: Token = segment.locate(issue.range.clone())?;
	let (message, rule) = (issue.message.clone(), issue.rule.clone());
	let kind = match issue.kind {
		IssueKind::Spelling => DiagnosticKind::Spelling { message, rule },
		IssueKind::Grammar => DiagnosticKind::Grammar { message, rule },
		IssueKind::Style => DiagnosticKind::Style { message, rule },
	};
	let mut diagnostic = Diagnostic::new(kind, DiagnosticMessage::new(location.clone()));
	if segment.is_verbatim(issue.range.clone()) {
		for suggestion in issue.suggestions.iter().take(SUGGESTIONS) {
			diagnostic = diagnostic.with_fix(Fix {
				title: fluent("replace", "replacement", suggestion),
				edits: vec![Edit {
					location: location.clone(),
					replacement: suggestion.clone(),
				}],
			});
		}
	}
	Some(diagnostic)
}

fn fluent(attribute: &'static str, name: &'static str, value: &str) -> MessageContent {
	MessageContent::Fluent {
		attribute,
		args: vec![(name, value.to_string().into())],
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::prose::tests::segments_of;

	/// Finds `wrods` and `bda`, and counts its calls.
	#[derive(Default)]
	struct Fake {
		checked: Vec<String>,
	}

	impl Checker for Fake {
		fn name(&self) -> &'static str {
			"fake"
		}

		fn check(&mut self, segments: &[&Segment]) -> Result<Vec<Vec<Issue>>, CheckError> {
			let found = segments.iter().map(|segment| {
				self.checked.push(segment.text().to_string());
				let text = segment.text();
				(["wrods", "bda"].iter())
					.filter_map(|word| text.find(word).map(|start| start..start + word.len()))
					.map(|range| Issue {
						range,
						kind: IssueKind::Spelling,
						message: "unknown".into(),
						suggestions: vec!["words".into()],
						rule: "fake".into(),
					})
					.collect()
			});
			Ok(found.collect())
		}
	}

	#[test]
	fn segments_are_cached() {
		let mut fake = Fake::default();
		let mut cache = Cache::default();
		let segments = segments_of("Some wrods.\n\nOther text.\n\nSome wrods.");
		let issues = cache.check(&mut fake, &segments).unwrap();
		assert_eq!(issues.iter().map(Vec::len).collect::<Vec<_>>(), [1, 0, 1]);
		assert_eq!(fake.checked, ["Some wrods.", "Other text."]);
		let segments = segments_of("Some wrods.\n\nNew text.");
		cache.check(&mut fake, &segments).unwrap();
		assert_eq!(fake.checked[2..], ["New text."]);
		assert_eq!(cache.issues.len(), 2);
	}

	#[test]
	fn issues_are_diagnostics() {
		let text = "Some wrods and *b*da.";
		let segments = segments_of(text);
		let issues = Fake::default()
			.check(&segments.iter().collect::<Vec<_>>())
			.unwrap();
		let diagnostics = diagnostics(&segments, &issues);
		assert_eq!(diagnostics.len(), 2);
		let range = |diagnostic: &Diagnostic| diagnostic.primary().location.range();
		assert_eq!(&text[range(&diagnostics[0])], "wrods");
		assert_eq!(diagnostics[0].fixes.len(), 1);
		// Across markup, the text cannot be replaced.
		assert_eq!(&text[range(&diagnostics[1])], "b*da");
		assert_eq!(diagnostics[1].fixes.len(), 0);
	}
}
