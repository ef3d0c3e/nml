//! French, with Grammalecte, in a Python process kept running.

use std::collections::BTreeMap;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
use std::ops::Range;
use std::path::PathBuf;
use std::process::Child;
use std::process::ChildStdin;
use std::process::ChildStdout;
use std::process::Command;
use std::process::Stdio;

use serde::Deserialize;
use serde::Serialize;

use crate::CheckError;
use crate::Checker;
use crate::Issue;
use crate::IssueKind;
use crate::Segment;
use crate::accepted;

/// The Python program that drives Grammalecte.
const DRIVER: &str = include_str!("grammalecte.py");

/// The options of Grammalecte's rules that are about typography and style, rather than
/// grammar.
const STYLE: &[&str] = &[
	"typo", "apos", "esp", "nbsp", "unit", "num", "nf", "liga", "mapos", "chim", "maj", "virg",
	"tu", "poncfin", "bs", "pleo", "redon1", "redon2", "ocr", "html", "latex",
];

/// How Grammalecte runs and checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrammalecteOptions {
	/// The Python program: `python3` by default.
	pub python: String,
	/// The directory holding the `grammalecte` package, if Python does not find it.
	pub path: Option<PathBuf>,
	/// Words that are correct.
	pub words: Vec<String>,
	/// The identifiers of the rules not to check.
	pub rules_off: Vec<String>,
	/// Grammalecte's options, on or off, such as `nbsp` for non-breaking spaces.
	pub options: BTreeMap<String, bool>,
}

impl Default for GrammalecteOptions {
	fn default() -> Self {
		Self {
			python: "python3".into(),
			path: None,
			words: Vec::new(),
			rules_off: Vec::new(),
			options: BTreeMap::new(),
		}
	}
}

/// Checks French prose with Grammalecte.
#[derive(Debug)]
pub struct Grammalecte {
	child: Child,
	input: ChildStdin,
	output: BufReader<ChildStdout>,
	words: Vec<String>,
}

#[derive(Serialize)]
struct Configuration<'a> {
	options: &'a BTreeMap<String, bool>,
	rules_off: &'a [String],
}

#[derive(Serialize)]
struct Request {
	paragraphs: Vec<String>,
}

#[derive(Deserialize)]
struct Answer {
	error: Option<String>,
	#[serde(default)]
	results: Vec<Result>,
}

#[derive(Deserialize)]
struct Result {
	grammar: Vec<GrammarError>,
	spelling: Vec<SpellingError>,
}

#[derive(Deserialize)]
struct GrammarError {
	start: usize,
	end: usize,
	rule: String,
	#[serde(rename = "type")]
	option: String,
	message: String,
	suggestions: Vec<String>,
}

#[derive(Deserialize)]
struct SpellingError {
	start: usize,
	end: usize,
	word: String,
	suggestions: Vec<String>,
}

impl Grammalecte {
	/// Starts Grammalecte: an error if Python or Grammalecte cannot be found.
	pub fn new(options: &GrammalecteOptions) -> std::result::Result<Self, CheckError> {
		let path = options
			.path
			.as_ref()
			.map(|path| path.to_string_lossy().into_owned());
		let mut child = Command::new(&options.python)
			.args(["-c", DRIVER, path.as_deref().unwrap_or("")])
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.stderr(Stdio::null())
			.spawn()
			.map_err(|error| CheckError(format!("cannot run `{}`: {error}", options.python)))?;
		let input = child.stdin.take().unwrap();
		let output = BufReader::new(child.stdout.take().unwrap());
		let mut grammalecte = Self {
			child,
			input,
			output,
			words: options.words.clone(),
		};
		grammalecte.read()?;
		let configuration = Configuration {
			options: &options.options,
			rules_off: &options.rules_off,
		};
		grammalecte.write(&configuration)?;
		Ok(grammalecte)
	}

	fn write(&mut self, value: &impl Serialize) -> std::result::Result<(), CheckError> {
		let mut line = serde_json::to_string(value).unwrap();
		line.push('\n');
		(self.input.write_all(line.as_bytes()))
			.and_then(|()| self.input.flush())
			.map_err(|error| CheckError(format!("Grammalecte stopped: {error}")))
	}

	fn read(&mut self) -> std::result::Result<Answer, CheckError> {
		let mut line = String::new();
		match self.output.read_line(&mut line) {
			Ok(0) => return Err(CheckError("Grammalecte stopped".into())),
			Err(error) => return Err(CheckError(format!("Grammalecte stopped: {error}"))),
			Ok(_) => {}
		}
		let answer: Answer = serde_json::from_str(&line)
			.map_err(|error| CheckError(format!("Grammalecte answered `{line}`: {error}")))?;
		match answer.error {
			Some(error) => Err(CheckError(error)),
			None => Ok(answer),
		}
	}
}

impl Drop for Grammalecte {
	fn drop(&mut self) {
		let _ = self.child.kill();
		let _ = self.child.wait();
	}
}

impl Checker for Grammalecte {
	fn name(&self) -> &'static str {
		"grammalecte"
	}

	fn check(&mut self, segments: &[&Segment]) -> std::result::Result<Vec<Vec<Issue>>, CheckError> {
		let paragraphs: Vec<_> = segments.iter().map(|segment| paragraph(segment)).collect();
		let request = Request {
			paragraphs: paragraphs.iter().map(|(text, _)| text.clone()).collect(),
		};
		self.write(&request)?;
		let answer = self.read()?;
		if answer.results.len() != segments.len() {
			return Err(CheckError(
				"Grammalecte answered for other paragraphs".into(),
			));
		}
		let issues = (segments.iter().zip(&paragraphs).zip(answer.results))
			.map(|((segment, (_, offsets)), result)| {
				let range = |start: usize, end: usize| -> Range<usize> {
					let at = |index: usize| offsets[index.min(offsets.len() - 1)];
					at(start)..at(end)
				};
				let grammar = result.grammar.into_iter().map(|error| Issue {
					range: range(error.start, error.end),
					kind: match STYLE.contains(&error.option.as_str()) {
						true => IssueKind::Style,
						false => IssueKind::Grammar,
					},
					message: error.message,
					suggestions: error.suggestions,
					rule: error.rule,
				});
				let spelling = (result.spelling.into_iter())
					.filter(|error| !accepted(&self.words, &error.word))
					.map(|error| Issue {
						range: range(error.start, error.end),
						kind: IssueKind::Spelling,
						message: format!("Mot inconnu : « {} ».", error.word),
						suggestions: error.suggestions,
						rule: "spelling".into(),
					});
				let mut issues: Vec<_> = (grammar.chain(spelling))
					.filter(|issue| !segment.touches_opaque(&issue.range))
					.collect();
				issues.sort_by_key(|issue| (issue.range.start, issue.range.end));
				issues
			})
			.collect();
		Ok(issues)
	}
}

/// The paragraph Grammalecte reads for a segment, and the byte offset in the segment's text
/// of each of its characters (and its end). Line breaks are spaces, and opaque ranges are
/// as many `x`.
fn paragraph(segment: &Segment) -> (String, Vec<usize>) {
	let text = segment.text();
	let mut paragraph = String::with_capacity(text.len());
	let mut offsets = Vec::with_capacity(text.len() + 1);
	for (offset, c) in text.char_indices() {
		offsets.push(offset);
		let opaque = (segment.opaque().iter()).any(|range| range.contains(&offset));
		paragraph.push(match c {
			_ if opaque => 'x',
			'\n' | '\r' | '\t' => ' ',
			c => c,
		});
	}
	offsets.push(text.len());
	(paragraph, offsets)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::prose::tests::segments_of;

	#[test]
	fn paragraphs_keep_their_offsets() {
		let segments = segments_of("Écrire `x é`\net\\*là.");
		let (paragraph, offsets) = paragraph(&segments[0]);
		assert_eq!(paragraph, "Écrire xxx et*là.");
		assert_eq!(segments[0].text(), "Écrire x é\net*là.");
		// `l` is the 15th character.
		assert_eq!(&segments[0].text()[offsets[14]..], "là.");
		assert_eq!(offsets.len(), paragraph.chars().count() + 1);
	}

	/// Runs with `NML_GRAMMALECTE` set to the directory that holds the `grammalecte`
	/// package.
	#[test]
	fn checks_french() {
		let Some(path) = std::env::var_os("NML_GRAMMALECTE") else {
			return;
		};
		let options = GrammalecteOptions {
			path: Some(path.into()),
			words: vec!["nml".into()],
			..GrammalecteOptions::default()
		};
		let mut grammalecte = Grammalecte::new(&options).unwrap();
		let segments =
			segments_of("Les pommes sont bonne, avec `cdoe` et nml.\n\nUne ortografe douteuse.");
		let segments: Vec<_> = segments.iter().collect();
		let issues = grammalecte.check(&segments).unwrap();
		let found = |index: usize| -> Vec<(String, IssueKind)> {
			(issues[index].iter())
				.map(|issue| {
					(
						segments[index].text()[issue.range.clone()].to_string(),
						issue.kind,
					)
				})
				.collect()
		};
		assert!(
			found(0).contains(&("bonne".into(), IssueKind::Grammar)),
			"{:?}",
			found(0)
		);
		assert!(
			found(0)
				.iter()
				.all(|(word, _)| word != "cdoe" && word != "nml")
		);
		assert!(
			found(1).contains(&("ortografe".into(), IssueKind::Spelling)),
			"{:?}",
			found(1)
		);
		let spelling = issues[1]
			.iter()
			.find(|issue| issue.kind == IssueKind::Spelling)
			.unwrap();
		assert!(
			spelling.suggestions.contains(&"orthographe".to_string()),
			"{spelling:?}"
		);
	}

	#[test]
	fn missing_python_is_an_error() {
		let options = GrammalecteOptions {
			python: "nml-no-such-python".into(),
			..GrammalecteOptions::default()
		};
		assert!(Grammalecte::new(&options).is_err());
	}
}
