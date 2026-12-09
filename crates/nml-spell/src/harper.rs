//! English, with Harper, in the process.

use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use harper_core::Dialect;
use harper_core::DictWordMetadata;
use harper_core::Document;
use harper_core::Lrc;
use harper_core::Span;
use harper_core::Token;
use harper_core::TokenKind;
use harper_core::linting::LintGroup;
use harper_core::linting::LintKind;
use harper_core::linting::Suggestion;
use harper_core::parsers::Parser;
use harper_core::parsers::PlainEnglish;
use harper_core::spell::FstDictionary;
use harper_core::spell::MergedDictionary;
use harper_core::spell::MutableDictionary;

use crate::CheckError;
use crate::Checker;
use crate::Issue;
use crate::IssueKind;
use crate::Segment;

/// How Harper checks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HarperOptions {
	/// `american` (by default), `british`, `canadian`, `australian` or `indian`.
	pub dialect: Option<String>,
	/// Words that are correct.
	pub words: Vec<String>,
	/// The names of the rules not to check, such as `SpellCheck` or `LongSentences`.
	pub rules_off: Vec<String>,
}

/// The dialects Harper knows, by name.
pub const DIALECTS: [&str; 5] = ["american", "british", "canadian", "australian", "indian"];

/// Checks English prose with Harper.
pub struct Harper {
	linter: LintGroup,
	dictionary: Arc<MergedDictionary>,
}

impl fmt::Debug for Harper {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Harper").finish_non_exhaustive()
	}
}

impl Harper {
	pub fn new(options: &HarperOptions) -> Result<Self, CheckError> {
		let dialect = match options.dialect.as_deref() {
			None | Some("american") => Dialect::American,
			Some("british") => Dialect::British,
			Some("canadian") => Dialect::Canadian,
			Some("australian") => Dialect::Australian,
			Some("indian") => Dialect::Indian,
			Some(other) => {
				let known = DIALECTS.join("`, `");
				return Err(CheckError(format!(
					"unknown dialect `{other}`: Harper knows `{known}`"
				)));
			}
		};
		let mut words = MutableDictionary::new();
		words.extend_words((options.words.iter()).map(|word| {
			(
				word.chars().collect::<Vec<_>>(),
				DictWordMetadata::default(),
			)
		}));
		let mut dictionary = MergedDictionary::new();
		dictionary.add_dictionary(FstDictionary::curated());
		dictionary.add_dictionary(Arc::new(words));
		let dictionary = Arc::new(dictionary);
		let mut linter = LintGroup::new_curated(dictionary.clone(), dialect);
		for rule in &options.rules_off {
			linter.config.set_rule_enabled(rule, false);
		}
		Ok(Self { linter, dictionary })
	}

	fn check_one(&mut self, segment: &Segment) -> Vec<Issue> {
		let text = segment.text();
		// Harper counts in characters.
		let mut offsets: Vec<usize> = text.char_indices().map(|(offset, _)| offset).collect();
		offsets.push(text.len());
		let char_of = |byte: usize| offsets.partition_point(|&offset| offset < byte);
		let opaque = (segment.opaque().iter())
			.map(|range| char_of(range.start)..char_of(range.end))
			.collect();
		let chars: Lrc<[char]> = text.chars().collect();
		let document =
			Document::new_from_chars(chars.clone(), &Opaque(opaque), self.dictionary.as_ref());
		let mut issues = Vec::new();
		for (rule, lints) in self.linter.organized_lints(&document) {
			for lint in lints {
				let range = offsets[lint.span.start]..offsets[lint.span.end];
				if segment.touches_opaque(&range) {
					continue;
				}
				let written = &text[range.clone()];
				let suggestions = (lint.suggestions.iter())
					.map(|suggestion| match suggestion {
						Suggestion::ReplaceWith(chars) => chars.iter().collect(),
						Suggestion::InsertAfter(chars) => {
							format!("{written}{}", chars.iter().collect::<String>())
						}
						Suggestion::Remove => String::new(),
					})
					.collect();
				issues.push(Issue {
					range,
					kind: kind(lint.lint_kind),
					message: lint.message,
					suggestions,
					rule: rule.clone(),
				});
			}
		}
		issues.sort_by_key(|issue| (issue.range.start, issue.range.end));
		issues
	}
}

impl Checker for Harper {
	fn name(&self) -> &'static str {
		"harper"
	}

	fn check(&mut self, segments: &[&Segment]) -> Result<Vec<Vec<Issue>>, CheckError> {
		Ok(segments
			.iter()
			.map(|segment| self.check_one(segment))
			.collect())
	}
}

fn kind(kind: LintKind) -> IssueKind {
	match kind {
		LintKind::Spelling | LintKind::Typo => IssueKind::Spelling,
		LintKind::Enhancement
		| LintKind::Formatting
		| LintKind::Readability
		| LintKind::Redundancy
		| LintKind::Regionalism
		| LintKind::Style => IssueKind::Style,
		_ => IssueKind::Grammar,
	}
}

/// Plain English, with the opaque ranges (in characters) as unlintable tokens.
struct Opaque(Vec<Range<usize>>);

impl Parser for Opaque {
	fn parse(&self, source: &[char]) -> Vec<Token> {
		let mut tokens = Vec::new();
		let mut last = 0;
		let prose = |tokens: &mut Vec<Token>, range: Range<usize>| {
			let mut parsed = PlainEnglish.parse(&source[range.clone()]);
			for token in &mut parsed {
				token.span.push_by(range.start);
			}
			tokens.append(&mut parsed);
		};
		for range in &self.0 {
			prose(&mut tokens, last..range.start);
			tokens.push(Token::new(
				Span::new(range.start, range.end),
				TokenKind::Unlintable,
			));
			last = range.end;
		}
		prose(&mut tokens, last..source.len());
		tokens
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::prose::tests::segments_of;

	fn check(text: &str, options: &HarperOptions) -> Vec<(String, IssueKind, Vec<String>)> {
		let mut harper = Harper::new(options).unwrap();
		let segments = segments_of(text);
		let segments: Vec<_> = segments.iter().collect();
		let issues = harper.check(&segments).unwrap();
		(segments.iter().zip(issues))
			.flat_map(|(segment, issues)| {
				issues.into_iter().map(|issue| {
					let word = segment.text()[issue.range.clone()].to_string();
					let suggestions = issue.suggestions.into_iter().take(1).collect();
					(word, issue.kind, suggestions)
				})
			})
			.collect()
	}

	#[test]
	fn spelling_and_grammar() {
		let issues = check(
			"This is an test with a speling mistake.",
			&HarperOptions::default(),
		);
		let words: Vec<_> = issues
			.iter()
			.map(|(word, kind, _)| (word.as_str(), *kind))
			.collect();
		assert!(
			words.contains(&("speling", IssueKind::Spelling)),
			"{issues:?}"
		);
		assert!(
			words.iter().any(|(word, _)| word.contains("an")),
			"{issues:?}"
		);
	}

	#[test]
	fn opaque_ranges_are_not_checked() {
		let issues = check(
			"Run `cargo tset` and $xyzzy$ now.",
			&HarperOptions::default(),
		);
		assert_eq!(issues, []);
	}

	#[test]
	fn words_are_accepted() {
		let text = "The nmlish words are fine.";
		assert_eq!(check(text, &HarperOptions::default()).len(), 1);
		let options = HarperOptions {
			words: vec!["nmlish".into()],
			..HarperOptions::default()
		};
		assert_eq!(check(text, &options), []);
	}

	#[test]
	fn rules_can_be_off() {
		let options = HarperOptions {
			rules_off: vec!["SpellCheck".into()],
			..HarperOptions::default()
		};
		assert_eq!(check("A speling mistake.", &options), []);
		let options = HarperOptions {
			dialect: Some("klingon".into()),
			..HarperOptions::default()
		};
		assert!(Harper::new(&options).is_err());
	}
}
