use std::fmt;
use std::ops::Range;
use std::path::Path;

use nml_document::Asset;
use nml_document::DeferredSlot;
use nml_document::Dependency;
use nml_document::ElementId;
use nml_document::Export;
use nml_document::LinkSlot;
use nml_document::OutputContext;
use nml_document::Property;
use nml_document::Scope;
use nml_document::SerialValue;
use nml_document::Slot;
use nml_document::SymbolKind;
use nml_document::SymbolRef;
use rusqlite::Connection;
use rusqlite::OptionalExtension;
use rusqlite::Transaction;
use rusqlite::params;
use serde_json::Value as Json;

use crate::wiki;
use crate::wiki::TagKind;

/// The version of the schema below. A database with another version is rebuilt.
pub const SCHEMA_VERSION: i64 = 13;

const SCHEMA: &str = "
CREATE TABLE meta (key TEXT PRIMARY KEY, value ANY) STRICT;
CREATE TABLE units (
	id INTEGER PRIMARY KEY,
	path TEXT NOT NULL UNIQUE,
	name TEXT NOT NULL,
	title TEXT NOT NULL,
	role TEXT NOT NULL,
	mtime INTEGER NOT NULL,
	size INTEGER NOT NULL,
	hash BLOB NOT NULL,
	output TEXT NOT NULL,
	output_start INTEGER,
	output_end INTEGER,
	link_errors INTEGER NOT NULL DEFAULT 0,
	-- Whether its output is out of date: committed or relinked by a build that does not
	-- write, such as the language server's.
	unwritten INTEGER NOT NULL DEFAULT 1
) STRICT;
CREATE INDEX units_by_name ON units(name);
CREATE TABLE exports (
	unit INTEGER NOT NULL REFERENCES units(id) ON DELETE CASCADE,
	name TEXT NOT NULL,
	kind TEXT NOT NULL,
	element INTEGER,
	declared_path TEXT,
	declared_start INTEGER,
	declared_end INTEGER,
	properties TEXT NOT NULL,
	fingerprint INTEGER NOT NULL,
	PRIMARY KEY (unit, name)
) STRICT;
CREATE INDEX exports_by_name ON exports(name);
CREATE TABLE uses (
	unit INTEGER NOT NULL REFERENCES units(id) ON DELETE CASCADE,
	scope TEXT NOT NULL,
	target_unit TEXT,
	target_name TEXT NOT NULL,
	start INTEGER NOT NULL,
	end INTEGER NOT NULL
) STRICT;
CREATE INDEX uses_by_unit ON uses(unit);
CREATE INDEX uses_by_name ON uses(target_name);
CREATE TABLE dependencies (
	unit INTEGER NOT NULL REFERENCES units(id) ON DELETE CASCADE,
	kind TEXT NOT NULL,
	value TEXT NOT NULL
) STRICT;
CREATE INDEX dependencies_by_unit ON dependencies(unit);
CREATE INDEX dependencies_by_value ON dependencies(kind, value);
CREATE TABLE templates (
	unit INTEGER PRIMARY KEY REFERENCES units(id) ON DELETE CASCADE,
	content TEXT NOT NULL
) STRICT;
CREATE TABLE slots (
	unit INTEGER NOT NULL REFERENCES units(id) ON DELETE CASCADE,
	position INTEGER NOT NULL,
	context TEXT NOT NULL,
	start INTEGER NOT NULL,
	end INTEGER NOT NULL,
	file TEXT,
	slot TEXT NOT NULL
) STRICT;
CREATE INDEX slots_by_unit ON slots(unit);
CREATE TABLE renders (key TEXT PRIMARY KEY, output TEXT NOT NULL) STRICT;
-- The keys of the renders and the runs each unit uses.
CREATE TABLE unit_renders (
	unit INTEGER NOT NULL REFERENCES units(id) ON DELETE CASCADE,
	key TEXT NOT NULL
) STRICT;
CREATE INDEX unit_renders_by_unit ON unit_renders(unit);
-- Outputs of pages that are gone, or written elsewhere now, left by a build that does not
-- write: the next build that writes deletes them.
CREATE TABLE stale_outputs (output TEXT PRIMARY KEY, path TEXT NOT NULL) STRICT;
CREATE TABLE assets (
	unit INTEGER NOT NULL REFERENCES units(id) ON DELETE CASCADE,
	path TEXT NOT NULL,
	output TEXT NOT NULL
) STRICT;
CREATE INDEX assets_by_unit ON assets(unit);
CREATE TABLE tasks (
	unit INTEGER NOT NULL REFERENCES units(id) ON DELETE CASCADE,
	position INTEGER NOT NULL,
	heading INTEGER NOT NULL,
	state TEXT NOT NULL,
	done INTEGER NOT NULL,
	title TEXT NOT NULL,
	date TEXT,
	scheduled TEXT,
	deadline TEXT,
	-- Where it is written: a file of the unit, an included one or its own.
	path TEXT NOT NULL,
	start INTEGER NOT NULL,
	end INTEGER NOT NULL
) STRICT;
CREATE INDEX tasks_by_unit ON tasks(unit);
-- The tags and categories of pages, from their variables: see `wiki`.
CREATE TABLE tags (
	unit INTEGER NOT NULL REFERENCES units(id) ON DELETE CASCADE,
	kind TEXT NOT NULL,
	value TEXT NOT NULL,
	position INTEGER NOT NULL
) STRICT;
CREATE INDEX tags_by_unit ON tags(unit);
CREATE INDEX tags_by_value ON tags(kind, value);
-- The sections of pages, for search, and their full-text index.
CREATE TABLE sections (
	id INTEGER PRIMARY KEY,
	unit INTEGER NOT NULL REFERENCES units(id) ON DELETE CASCADE,
	position INTEGER NOT NULL,
	page TEXT NOT NULL,
	title TEXT NOT NULL,
	anchor TEXT,
	text TEXT NOT NULL,
	path TEXT NOT NULL,
	line INTEGER NOT NULL
) STRICT;
CREATE INDEX sections_by_unit ON sections(unit);
CREATE VIRTUAL TABLE search USING fts5(
	page, title, text,
	content = 'sections', content_rowid = 'id',
	tokenize = 'unicode61 remove_diacritics 2'
);
CREATE TRIGGER sections_insert AFTER INSERT ON sections BEGIN
	INSERT INTO search (rowid, page, title, text) VALUES (new.id, new.page, new.title, new.text);
END;
CREATE TRIGGER sections_delete AFTER DELETE ON sections BEGIN
	INSERT INTO search (search, rowid, page, title, text)
	VALUES ('delete', old.id, old.page, old.title, old.text);
END;
";

/// An error of the database. Since the database can always be rebuilt from the sources,
/// the usual answer is to delete it.
#[derive(Debug)]
pub struct IndexError(rusqlite::Error);

impl fmt::Display for IndexError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "workspace database: {}", self.0)
	}
}

impl std::error::Error for IndexError {}

impl From<rusqlite::Error> for IndexError {
	fn from(error: rusqlite::Error) -> Self {
		Self(error)
	}
}

pub type Result<T> = std::result::Result<T, IndexError>;

/// Whether a unit is a page (it gets an output) or a library.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
	Page,
	Library,
}

/// The state of a source file when its unit was last committed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileState {
	/// Modification time, in nanoseconds since the Unix epoch.
	pub mtime: i64,
	pub size: u64,
	pub hash: Vec<u8>,
}

/// A unit's row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitRecord {
	pub id: i64,
	/// Relative to the workspace root, with `/` separators.
	pub path: String,
	/// The reference key: `doc` in `[[doc#name]]`.
	pub name: String,
	/// The title links to its page show.
	pub title: String,
	pub role: Role,
	pub state: FileState,
	/// Where its page is written, relative to the output directory. Libraries have one too,
	/// though nothing is written there.
	pub output: String,
	/// Where the unit's file sets the output (`nml.output`), if it does.
	pub output_range: Option<Range<usize>>,
}

/// A use, as stored: the source is the unit's file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredUse {
	pub target: SymbolRef,
	pub range: Range<usize>,
}

/// A compiled page, as stored: its template and slots.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredTemplate {
	pub content: String,
	/// In order of position.
	pub slots: Vec<StoredSlot>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StoredSlot {
	/// A byte offset in the template.
	pub position: usize,
	pub context: OutputContext,
	/// Where the slot is written, for diagnostics at relink time: in `file`, or in the
	/// unit's file if it is `None`.
	pub range: Range<usize>,
	/// The workspace path of the file the slot is written in, if it is not the unit's: an
	/// included file.
	pub file: Option<String>,
	pub slot: Slot,
}

/// Everything committed for a unit: its last valid parse.
#[derive(Debug, Clone)]
pub struct StoredUnit<'a> {
	pub path: &'a str,
	/// The reference key.
	pub name: &'a str,
	pub title: &'a str,
	pub role: Role,
	pub state: FileState,
	pub exports: &'a [Export],
	pub uses: &'a [StoredUse],
	pub dependencies: &'a [Dependency],
	/// Only pages have one.
	pub template: Option<&'a StoredTemplate>,
	/// See [`UnitRecord::output`].
	pub output: &'a str,
	/// See [`UnitRecord::output_range`].
	pub output_range: Option<Range<usize>>,
	/// Workspace files the page shows, copied to the output.
	pub assets: &'a [Asset],
	/// Its tasks, in order.
	pub tasks: &'a [StoredTask],
	/// Its sections, in order, for search. Only pages have them.
	pub sections: &'a [StoredSection],
}

/// A section of a page, for search: see [`nml_document::Section`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredSection {
	/// The heading's text; empty for what is before the first heading.
	pub title: String,
	/// The heading's id in the page, if it is a heading.
	pub anchor: Option<String>,
	pub text: String,
	/// The workspace path of the file it starts in, and its line there, from 0.
	pub path: String,
	pub line: usize,
}

/// A section that matches a search.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchHit {
	/// The path of its page.
	pub unit: String,
	/// The page's title.
	pub unit_title: String,
	/// Where the page is written, relative to the output directory.
	pub output: String,
	pub section: StoredSection,
	/// Its text around what matched, with each match between the markers given.
	pub snippet: String,
	/// How well it matches: lower is better.
	pub rank: f64,
}

/// A task of a unit: a list item with a checkbox, or a heading with a state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredTask {
	pub heading: bool,
	/// A heading's keyword, or an item's checkbox: `todo`, `partial`, `done`.
	pub state: String,
	pub done: bool,
	pub title: String,
	/// `YYYY-MM-DD` or `YYYY-MM-DDTHH:MM`.
	pub date: Option<String>,
	pub scheduled: Option<String>,
	pub deadline: Option<String>,
	/// The workspace path of the file it is written in, and its range there.
	pub path: String,
	pub range: Range<usize>,
}

/// A task of the workspace, with its unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRecord {
	/// The path of its unit.
	pub unit: String,
	/// The unit's title.
	pub unit_title: String,
	pub task: StoredTask,
}

/// A symbol whose visible state changed, for the link stage.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SymbolChange {
	/// The path of the exporting unit.
	pub unit: String,
	pub name: String,
	pub kind: SymbolChangeKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SymbolChangeKind {
	Added,
	Removed,
	/// Its fingerprint changed: what links to it display may differ.
	Changed,
}

/// The workspace database.
#[derive(Debug)]
pub struct Index {
	connection: Connection,
}

impl Index {
	/// Opens or creates the database. A database with another schema version is emptied
	/// and rebuilt.
	pub fn open(path: &Path) -> Result<Self> {
		if let Some(parent) = path.parent() {
			// A failure shows up when opening.
			let _ = std::fs::create_dir_all(parent);
		}
		let connection = Connection::open(path)?;
		connection.pragma_update(None, "journal_mode", "WAL")?;
		// Another process or thread may be writing, such as a build beside a preview.
		connection.busy_timeout(std::time::Duration::from_secs(10))?;
		Self::init(connection)
	}

	pub fn open_in_memory() -> Result<Self> {
		Self::init(Connection::open_in_memory()?)
	}

	fn init(connection: Connection) -> Result<Self> {
		connection.pragma_update(None, "foreign_keys", true)?;
		let mut index = Self { connection };
		if index.version()? != Some(SCHEMA_VERSION) {
			index.reset()?;
		}
		Ok(index)
	}

	fn version(&self) -> Result<Option<i64>> {
		let has_meta: bool = self.connection.query_row(
			"SELECT count(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = 'meta'",
			[],
			|row| row.get(0),
		)?;
		if !has_meta {
			return Ok(None);
		}
		Ok(self
			.connection
			.query_row(
				"SELECT value FROM meta WHERE key = 'schema_version'",
				[],
				|row| row.get(0),
			)
			.optional()?)
	}

	/// Drops every table and creates the schema.
	fn reset(&mut self) -> Result<()> {
		// Foreign keys can only be switched outside a transaction.
		self.connection.pragma_update(None, "foreign_keys", false)?;
		let tx = self.connection.transaction()?;
		let tables: Vec<String> = tx
			.prepare("SELECT name FROM sqlite_master WHERE type = 'table'")?
			.query_map([], |row| row.get(0))?
			.collect::<rusqlite::Result<_>>()?;
		for table in tables {
			tx.execute_batch(&format!("DROP TABLE IF EXISTS \"{table}\""))?;
		}
		tx.execute_batch(SCHEMA)?;
		tx.execute(
			"INSERT INTO meta (key, value) VALUES ('schema_version', ?1)",
			[SCHEMA_VERSION],
		)?;
		tx.commit()?;
		self.connection.pragma_update(None, "foreign_keys", true)?;
		Ok(())
	}

	pub fn unit(&self, path: &str) -> Result<Option<UnitRecord>> {
		Ok(self
			.connection
			.query_row(
				"SELECT id, path, name, title, role, mtime, size, hash, output, output_start, output_end
				FROM units WHERE path = ?1",
				[path],
				unit_record,
			)
			.optional()?)
	}

	pub fn unit_by_id(&self, id: i64) -> Result<Option<UnitRecord>> {
		Ok(self
			.connection
			.query_row(
				"SELECT id, path, name, title, role, mtime, size, hash, output, output_start, output_end
				FROM units WHERE id = ?1",
				[id],
				unit_record,
			)
			.optional()?)
	}

	/// The units with this reference key: more than one makes references to it ambiguous.
	pub fn units_named(&self, name: &str) -> Result<Vec<UnitRecord>> {
		let mut statement = self.connection.prepare(
			"SELECT id, path, name, title, role, mtime, size, hash, output, output_start, output_end
				FROM units
			WHERE name = ?1 ORDER BY path",
		)?;
		let units = statement
			.query_map([name], unit_record)?
			.collect::<rusqlite::Result<_>>()?;
		Ok(units)
	}

	/// The IDs of the exporting units of every symbol with this name.
	pub fn exporters(&self, name: &str) -> Result<Vec<i64>> {
		let mut statement = self
			.connection
			.prepare("SELECT unit FROM exports WHERE name = ?1 ORDER BY unit")?;
		let units = statement
			.query_map([name], |row| row.get(0))?
			.collect::<rusqlite::Result<_>>()?;
		Ok(units)
	}

	/// The IDs of the units with a use that may resolve to symbol `name` of the unit with key
	/// `unit`: `[[unit#name]]` or `[[#name]]`. With an empty name, the uses of the unit's
	/// page (`[[unit#]]`).
	pub fn users(&self, unit: &str, name: &str) -> Result<Vec<i64>> {
		let mut statement = self.connection.prepare(
			"SELECT DISTINCT unit FROM uses WHERE target_name = ?2
			AND ((scope = 'unit' AND target_unit = ?1) OR (scope = 'any' AND ?2 != ''))
			ORDER BY unit",
		)?;
		let units = statement
			.query_map([unit, name], |row| row.get(0))?
			.collect::<rusqlite::Result<_>>()?;
		Ok(units)
	}

	/// Every use that may refer to symbol `name` of the unit with key `unit`: in another unit
	/// (`[[unit#name]]`), anywhere (`[[#name]]`), or in the unit itself (`[[name]]`). As
	/// (path of the using unit, range of the use).
	pub fn uses_of(&self, unit: &str, name: &str) -> Result<Vec<(String, Range<usize>)>> {
		let mut statement = self.connection.prepare(
			"SELECT units.path, uses.start, uses.end FROM uses JOIN units ON units.id = uses.unit
			WHERE uses.target_name = ?2 AND (
				(uses.scope = 'unit' AND uses.target_unit = ?1)
				OR uses.scope = 'any'
				OR (uses.scope = 'local' AND units.name = ?1))
			ORDER BY units.path, uses.start",
		)?;
		let uses = statement
			.query_map([unit, name], |row| {
				Ok((row.get(0)?, offset(row, 1)?..offset(row, 2)?))
			})?
			.collect::<rusqlite::Result<_>>()?;
		Ok(uses)
	}

	/// Every exported symbol: (key of its unit, its name, its title if any), by unit key.
	pub fn all_exports(&self) -> Result<Vec<(String, String, Option<String>)>> {
		let mut statement = self.connection.prepare(
			"SELECT units.name, exports.name, exports.properties FROM exports
			JOIN units ON units.id = exports.unit ORDER BY units.name, exports.name",
		)?;
		let rows = statement.query_map([], |row| {
			Ok((
				row.get::<_, String>(0)?,
				row.get::<_, String>(1)?,
				row.get::<_, String>(2)?,
			))
		})?;
		let mut exports = Vec::new();
		for row in rows {
			let (unit, name, properties) = row?;
			let title = object(&properties)?
				.get("title")
				.and_then(Json::as_str)
				.map(String::from);
			exports.push((unit, name, title));
		}
		Ok(exports)
	}

	/// Every unit, by path.
	pub fn units(&self) -> Result<Vec<UnitRecord>> {
		let mut statement = self.connection.prepare(
			"SELECT id, path, name, title, role, mtime, size, hash, output, output_start, output_end
				FROM units ORDER BY path",
		)?;
		let units = statement
			.query_map([], unit_record)?
			.collect::<rusqlite::Result<_>>()?;
		Ok(units)
	}

	/// Replaces everything stored for a unit, in one transaction. Returns the unit's ID and
	/// the symbols whose visible state changed.
	pub fn commit(&mut self, unit: &StoredUnit) -> Result<(i64, Vec<SymbolChange>)> {
		let tx = self.connection.transaction()?;
		let old = fingerprints(&tx, unit.path)?;
		let id = commit(&tx, unit)?;
		tx.commit()?;
		let new = unit
			.exports
			.iter()
			.map(|export| (export.name.clone(), export.fingerprint()))
			.collect();
		Ok((id, diff(unit.path, old, new)))
	}

	/// Records a new state for a file whose content did not change (e.g. it was touched), so
	/// that the next scan takes the fast path.
	pub fn update_state(&mut self, path: &str, state: &FileState) -> Result<()> {
		self.connection.execute(
			"UPDATE units SET mtime = ?2, size = ?3, hash = ?4 WHERE path = ?1",
			params![path, state.mtime, state.size as i64, state.hash],
		)?;
		Ok(())
	}

	/// A value stored with the index, such as the hash of the configuration it was built
	/// with.
	pub fn meta(&self, key: &str) -> Result<Option<String>> {
		Ok(self
			.connection
			.query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
				row.get(0)
			})
			.optional()?)
	}

	pub fn set_meta(&mut self, key: &str, value: &str) -> Result<()> {
		self.connection.execute(
			"INSERT INTO meta (key, value) VALUES (?1, ?2)
			ON CONFLICT (key) DO UPDATE SET value = ?2",
			[key, value],
		)?;
		Ok(())
	}

	/// Every file read by scripts: (unit path, file path, hash when read).
	pub fn file_dependencies(&self) -> Result<Vec<(String, String, String)>> {
		let dependencies = self.dependencies_of_kind("file")?;
		Ok(dependencies
			.into_iter()
			.filter_map(|(unit, dependency)| match dependency {
				Dependency::File { path, hash } => Some((unit, path, hash)),
				_ => None,
			})
			.collect())
	}

	/// Every environment variable read by scripts: (unit path, variable, hash when read).
	pub fn env_dependencies(&self) -> Result<Vec<(String, String, String)>> {
		let dependencies = self.dependencies_of_kind("env")?;
		Ok(dependencies
			.into_iter()
			.filter_map(|(unit, dependency)| match dependency {
				Dependency::Env { name, hash } => Some((unit, name, hash)),
				_ => None,
			})
			.collect())
	}

	/// Every run result used by units: (unit path, run key, whether it had completed).
	pub fn run_dependencies(&self) -> Result<Vec<(String, String, bool)>> {
		let dependencies = self.dependencies_of_kind("run")?;
		Ok(dependencies
			.into_iter()
			.filter_map(|(unit, dependency)| match dependency {
				Dependency::Run { key, completed } => Some((unit, key, completed)),
				_ => None,
			})
			.collect())
	}

	/// The dependencies of a kind, with the path of the unit that has each.
	fn dependencies_of_kind(&self, kind: &str) -> Result<Vec<(String, Dependency)>> {
		let mut statement = self.connection.prepare(
			"SELECT units.path, dependencies.value FROM dependencies
			JOIN units ON units.id = dependencies.unit
			WHERE dependencies.kind = ?1 ORDER BY units.path",
		)?;
		let rows = statement.query_map([kind], |row| {
			Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
		})?;
		let mut dependencies = Vec::new();
		for row in rows {
			let (unit, value) = row?;
			dependencies.push((unit, dependency(kind, &value)?));
		}
		Ok(dependencies)
	}

	/// The paths of the units that have this parse-time dependency.
	/// The references that name a unit (`[[unit#name]]`, `[[unit#]]`): the path of the unit
	/// each is in, where it is written, and the name it targets.
	pub fn uses_of_unit(&self, unit: &str) -> Result<Vec<(String, Range<usize>, String)>> {
		let mut statement = self.connection.prepare(
			"SELECT units.path, uses.start, uses.end, uses.target_name FROM uses
			JOIN units ON units.id = uses.unit
			WHERE uses.scope = 'unit' AND uses.target_unit = ?1
			ORDER BY units.path, uses.start",
		)?;
		let uses = statement
			.query_map([unit], |row| {
				Ok((row.get(0)?, offset(row, 1)?..offset(row, 2)?, row.get(3)?))
			})?
			.collect::<rusqlite::Result<_>>()?;
		Ok(uses)
	}

	/// The units that show a file of the workspace, such as an image.
	pub fn asset_users(&self, path: &str) -> Result<Vec<String>> {
		let mut statement = self.connection.prepare(
			"SELECT DISTINCT units.path FROM assets JOIN units ON units.id = assets.unit
			WHERE assets.path = ?1 ORDER BY units.path",
		)?;
		let paths = statement
			.query_map([path], |row| row.get(0))?
			.collect::<rusqlite::Result<_>>()?;
		Ok(paths)
	}

	pub fn dependents(&self, dependency: &Dependency) -> Result<Vec<String>> {
		let (kind, value) = encode_dependency(dependency);
		let mut statement = self.connection.prepare(
			"SELECT DISTINCT units.path FROM dependencies
			JOIN units ON units.id = dependencies.unit
			WHERE dependencies.kind = ?1 AND dependencies.value = ?2 ORDER BY units.path",
		)?;
		let paths = statement
			.query_map([kind, value.as_str()], |row| row.get(0))?
			.collect::<rusqlite::Result<_>>()?;
		Ok(paths)
	}

	/// Records whether the last link of a page had errors. Such pages are linked again on
	/// every build, so their errors are reported until they are fixed; the diagnostics
	/// themselves are not stored.
	pub fn set_link_errors(&mut self, path: &str, errors: bool) -> Result<()> {
		self.connection.execute(
			"UPDATE units SET link_errors = ?2 WHERE path = ?1",
			params![path, errors],
		)?;
		Ok(())
	}

	/// Records whether a page's output is up to date: written by its last link. A commit
	/// marks the page unwritten.
	pub fn set_written(&mut self, path: &str, written: bool) -> Result<()> {
		self.connection.execute(
			"UPDATE units SET unwritten = ?2 WHERE path = ?1",
			params![path, !written],
		)?;
		Ok(())
	}

	/// The paths of the pages whose output is out of date.
	pub fn unwritten_pages(&self) -> Result<Vec<String>> {
		let mut statement = self
			.connection
			.prepare("SELECT path FROM units WHERE unwritten AND role = 'page' ORDER BY path")?;
		let paths = statement
			.query_map([], |row| row.get(0))?
			.collect::<rusqlite::Result<_>>()?;
		Ok(paths)
	}

	/// Records an output to delete, of the page at `path`, which is gone or written
	/// elsewhere now.
	pub fn add_stale_output(&mut self, output: &str, path: &str) -> Result<()> {
		self.connection.execute(
			"INSERT INTO stale_outputs (output, path) VALUES (?1, ?2)
			ON CONFLICT (output) DO UPDATE SET path = ?2",
			[output, path],
		)?;
		Ok(())
	}

	/// The outputs to delete, as (output, page path), and forgets them. Outputs a page is
	/// written to now are left out.
	pub fn take_stale_outputs(&mut self) -> Result<Vec<(String, String)>> {
		let tx = self.connection.transaction()?;
		let outputs = {
			let mut statement = tx.prepare(
				"SELECT output, path FROM stale_outputs WHERE output NOT IN
				(SELECT output FROM units WHERE role = 'page') ORDER BY output",
			)?;
			statement
				.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
				.collect::<rusqlite::Result<_>>()?
		};
		tx.execute("DELETE FROM stale_outputs", [])?;
		tx.commit()?;
		Ok(outputs)
	}

	/// The paths of the units whose template has a deferred slot.
	pub fn units_with_deferred_slots(&self) -> Result<Vec<String>> {
		let mut statement = self.connection.prepare(
			"SELECT DISTINCT units.path FROM slots JOIN units ON units.id = slots.unit
			WHERE slots.slot LIKE '{\"deferred\"%' ORDER BY units.path",
		)?;
		let paths = statement
			.query_map([], |row| row.get(0))?
			.collect::<rusqlite::Result<_>>()?;
		Ok(paths)
	}

	/// The paths of the pages whose last link had errors.
	pub fn units_with_link_errors(&self) -> Result<Vec<String>> {
		let mut statement = self
			.connection
			.prepare("SELECT path FROM units WHERE link_errors ORDER BY path")?;
		let paths = statement
			.query_map([], |row| row.get(0))?
			.collect::<rusqlite::Result<_>>()?;
		Ok(paths)
	}

	/// Removes a unit and everything stored for it. Returns its exports, as removed symbols.
	pub fn remove(&mut self, path: &str) -> Result<Vec<SymbolChange>> {
		let tx = self.connection.transaction()?;
		let old = fingerprints(&tx, path)?;
		tx.execute("DELETE FROM units WHERE path = ?1", [path])?;
		tx.commit()?;
		Ok(diff(path, old, Vec::new()))
	}

	pub fn export(&self, unit: i64, name: &str) -> Result<Option<Export>> {
		Ok(self
			.exports(unit)?
			.into_iter()
			.find(|export| export.name == name))
	}

	pub fn exports(&self, unit: i64) -> Result<Vec<Export>> {
		let mut statement = self.connection.prepare(
			"SELECT name, kind, element, properties, declared_path, declared_start, declared_end
			FROM exports WHERE unit = ?1 ORDER BY rowid",
		)?;
		let rows = statement.query_map([unit], |row| {
			Ok((
				row.get::<_, String>(0)?,
				row.get::<_, String>(1)?,
				row.get::<_, Option<u32>>(2)?,
				row.get::<_, String>(3)?,
				row.get::<_, Option<String>>(4)?,
				row.get::<_, Option<i64>>(5)?,
				row.get::<_, Option<i64>>(6)?,
			))
		})?;
		let mut exports = Vec::new();
		for row in rows {
			let (name, kind, element, properties, path, start, end) = row?;
			let mut export = Export::new(
				name,
				symbol_kind(&kind)?,
				element.map(ElementId::from_index),
			);
			for (property, value) in object(&properties)? {
				export = export.with(property, value.as_str().unwrap_or_default());
			}
			if let (Some(path), Some(start), Some(end)) = (path, start, end) {
				export.declared = Some((path, start as usize..end as usize));
			}
			exports.push(export);
		}
		Ok(exports)
	}

	pub fn uses(&self, unit: i64) -> Result<Vec<StoredUse>> {
		let mut statement = self.connection.prepare(
			"SELECT scope, target_unit, target_name, start, end FROM uses WHERE unit = ?1 ORDER BY rowid",
		)?;
		let rows = statement.query_map([unit], |row| {
			Ok((
				row.get::<_, String>(0)?,
				row.get::<_, Option<String>>(1)?,
				row.get::<_, String>(2)?,
				offset(row, 3)?..offset(row, 4)?,
			))
		})?;
		let mut uses = Vec::new();
		for row in rows {
			let (scope, target_unit, name, range) = row?;
			uses.push(StoredUse {
				target: SymbolRef {
					scope: decode_scope(&scope, target_unit)?,
					name,
				},
				range,
			});
		}
		Ok(uses)
	}

	pub fn dependencies(&self, unit: i64) -> Result<Vec<Dependency>> {
		let mut statement = self
			.connection
			.prepare("SELECT kind, value FROM dependencies WHERE unit = ?1 ORDER BY rowid")?;
		let rows = statement.query_map([unit], |row| {
			Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
		})?;
		let mut dependencies = Vec::new();
		for row in rows {
			let (kind, value) = row?;
			dependencies.push(dependency(&kind, &value)?);
		}
		Ok(dependencies)
	}

	/// The output of an external renderer, by the key of what it rendered.
	pub fn render(&self, key: &str) -> Result<Option<String>> {
		Ok(self
			.connection
			.query_row("SELECT output FROM renders WHERE key = ?1", [key], |row| {
				row.get(0)
			})
			.optional()?)
	}

	/// Keeps the output of an external renderer.
	pub fn store_render(&self, key: &str, output: &str) -> Result<()> {
		self.connection.execute(
			"INSERT OR REPLACE INTO renders (key, output) VALUES (?1, ?2)",
			[key, output],
		)?;
		Ok(())
	}

	/// The tasks of a unit, in order.
	pub fn unit_tasks(&self, unit: i64) -> Result<Vec<StoredTask>> {
		Ok(self
			.query_tasks("WHERE tasks.unit = ?1", rusqlite::params![unit])?
			.into_iter()
			.map(|record| record.task)
			.collect())
	}

	/// Every task of the workspace, by unit path then in order.
	pub fn tasks(&self) -> Result<Vec<TaskRecord>> {
		self.query_tasks("", rusqlite::params![])
	}

	fn query_tasks(&self, filter: &str, params: impl rusqlite::Params) -> Result<Vec<TaskRecord>> {
		let mut statement = self.connection.prepare(&format!(
			"SELECT units.path, units.title, heading, state, done, tasks.title, date, scheduled,
			deadline, tasks.path, start, end
			FROM tasks JOIN units ON units.id = tasks.unit {filter} ORDER BY units.path, position"
		))?;
		let tasks = statement
			.query_map(params, |row| {
				Ok(TaskRecord {
					unit: row.get(0)?,
					unit_title: row.get(1)?,
					task: StoredTask {
						heading: row.get(2)?,
						state: row.get(3)?,
						done: row.get(4)?,
						title: row.get(5)?,
						date: row.get(6)?,
						scheduled: row.get(7)?,
						deadline: row.get(8)?,
						path: row.get(9)?,
						range: row.get::<_, i64>(10)? as usize..row.get::<_, i64>(11)? as usize,
					},
				})
			})?
			.collect::<rusqlite::Result<_>>()?;
		Ok(tasks)
	}

	/// The units that export the variable `name`, by path, with its value as written.
	pub fn variable_values(&self, name: &str) -> Result<Vec<(String, String)>> {
		let mut statement = self.connection.prepare(
			"SELECT units.path, exports.properties FROM exports
			JOIN units ON units.id = exports.unit
			WHERE exports.name = ?1 AND exports.kind = 'variable' ORDER BY units.path",
		)?;
		let mut values = Vec::new();
		let mut rows = statement.query([name])?;
		while let Some(row) = rows.next()? {
			let properties: String = row.get(1)?;
			let properties: Json = serde_json::from_str(&properties)
				.map_err(|e| corrupt(format!("export properties: {e}")))?;
			let value = properties["value"].as_str().unwrap_or_default().to_string();
			values.push((row.get(0)?, value));
		}
		Ok(values)
	}

	/// How the workspace spells its tags and categories, which are compared whatever their
	/// case: see [`wiki::Spellings`].
	pub fn spellings(&self) -> Result<wiki::Spellings> {
		let mut statement = self
			.connection
			.prepare("SELECT unit, kind, value FROM tags")?;
		let mut filed: Vec<(i64, TagKind, String)> = Vec::new();
		let mut rows = statement.query([])?;
		while let Some(row) = rows.next()? {
			let kind: String = row.get(1)?;
			if let Some(kind) = TagKind::from_name(&kind) {
				filed.push((row.get(0)?, kind, row.get(2)?));
			}
		}
		Ok(wiki::Spellings::new(
			filed
				.iter()
				.map(|(unit, kind, name)| (*unit, *kind, name.as_str())),
		))
	}

	/// The tags and categories of every page: its path, the kind, and the name as the
	/// workspace spells it, by path then tags before categories, in the order the page gives
	/// them, once each.
	pub fn tags(&self) -> Result<Vec<(String, TagKind, String)>> {
		let spellings = self.spellings()?;
		let mut statement = self.connection.prepare(
			"SELECT units.path, kind, value FROM tags JOIN units ON units.id = tags.unit
			ORDER BY units.path, kind = 'category', position",
		)?;
		let mut tags: Vec<(String, TagKind, String)> = Vec::new();
		let mut rows = statement.query([])?;
		while let Some(row) = rows.next()? {
			let kind: String = row.get(1)?;
			if let Some(kind) = TagKind::from_name(&kind) {
				let path: String = row.get(0)?;
				let value: String = row.get(2)?;
				let entry = (path, kind, spellings.spell(kind, &value));
				if !tags.contains(&entry) {
					tags.push(entry);
				}
			}
		}
		Ok(tags)
	}

	/// The paths of the pages with a tag, or in a category or its subcategories, whatever
	/// their case, by path.
	pub fn tagged(&self, kind: TagKind, name: &str) -> Result<Vec<String>> {
		let mut statement = self.connection.prepare(
			"SELECT DISTINCT units.path, value FROM tags JOIN units ON units.id = tags.unit
			WHERE kind = ?1 ORDER BY units.path",
		)?;
		let name = wiki::fold(name);
		let mut paths: Vec<String> = Vec::new();
		let mut rows = statement.query([kind.name()])?;
		while let Some(row) = rows.next()? {
			let path: String = row.get(0)?;
			let value = wiki::fold(&row.get::<_, String>(1)?);
			let holds = value == name
				|| (kind == TagKind::Category
					&& value.len() > name.len()
					&& value.starts_with(&name)
					&& value[name.len()..].starts_with('/'));
			if holds && paths.last() != Some(&path) {
				paths.push(path);
			}
		}
		Ok(paths)
	}

	/// Every tag, or every category, as the workspace spells it, with how many pages it
	/// holds, by name. A category counts the pages of its subcategories, once each, and
	/// categories that only hold others are listed too: `a/b` lists `a`.
	pub fn tag_counts(&self, kind: TagKind) -> Result<Vec<(String, usize)>> {
		let spellings = self.spellings()?;
		let mut statement = self
			.connection
			.prepare("SELECT DISTINCT unit, value FROM tags WHERE kind = ?1")?;
		let mut pages: std::collections::BTreeMap<String, std::collections::BTreeSet<i64>> =
			std::collections::BTreeMap::new();
		let mut rows = statement.query([kind.name()])?;
		while let Some(row) = rows.next()? {
			let unit: i64 = row.get(0)?;
			let value: String = row.get(1)?;
			let names: Vec<&str> = match kind {
				TagKind::Tag => vec![&value],
				TagKind::Category => wiki::ancestors(&value).collect(),
			};
			for name in names {
				pages
					.entry(spellings.spell(kind, name))
					.or_default()
					.insert(unit);
			}
		}
		Ok(pages
			.into_iter()
			.map(|(name, units)| (name, units.len()))
			.collect())
	}

	/// The sections of pages that match `query`, the best first, at most `limit`. Every
	/// word of the query must match, the last as a prefix too; the page's title, tags and
	/// categories, and the section's heading, weigh more than its text. Matches in the
	/// snippet are between `markers`.
	///
	/// `#tag` in the query keeps the pages with a tag that starts so, and `category:path`
	/// those in a category that starts so; with only those, the first section of each page
	/// matches.
	pub fn search(
		&self,
		query: &str,
		limit: usize,
		markers: (&str, &str),
	) -> Result<Vec<SearchHit>> {
		let (words, filters) = search_filters(query);
		let pages = match filters.is_empty() {
			true => None,
			false => Some(self.filtered_pages(&filters)?),
		};
		let Some(query) = fts_query(&words) else {
			return match pages {
				Some(pages) => self.first_sections(&pages, limit),
				None => Ok(Vec::new()),
			};
		};
		let mut statement = self.connection.prepare(
			"SELECT units.path, units.title, units.output, sections.title, sections.anchor,
			sections.text, sections.path, sections.line,
			snippet(search, 2, ?2, ?3, '…', 16), bm25(search, 4.0, 8.0, 1.0) AS rank,
			units.id
			FROM search
			JOIN sections ON sections.id = search.rowid
			JOIN units ON units.id = sections.unit
			WHERE search MATCH ?1
			ORDER BY rank, units.path, sections.position
			LIMIT ?4",
		)?;
		// With filters, every match, then those of the pages they keep.
		let sql_limit = if pages.is_some() { -1 } else { limit as i64 };
		let mut hits = Vec::new();
		let mut rows = statement.query(params![query, markers.0, markers.1, sql_limit])?;
		while let Some(row) = rows.next()? {
			let unit: i64 = row.get(10)?;
			if pages.as_ref().is_some_and(|pages| !pages.contains(&unit)) {
				continue;
			}
			hits.push(SearchHit {
				unit: row.get(0)?,
				unit_title: row.get(1)?,
				output: row.get(2)?,
				section: StoredSection {
					title: row.get(3)?,
					anchor: row.get(4)?,
					text: row.get(5)?,
					path: row.get(6)?,
					line: row.get::<_, i64>(7)? as usize,
				},
				snippet: row.get(8)?,
				rank: row.get(9)?,
			});
			if hits.len() == limit {
				break;
			}
		}
		Ok(hits)
	}

	/// The pages that `filters` keep: each must hold.
	fn filtered_pages(&self, filters: &[SearchFilter]) -> Result<std::collections::HashSet<i64>> {
		let mut statement = self
			.connection
			.prepare("SELECT unit, kind, value FROM tags")?;
		let mut filed: std::collections::HashMap<i64, Vec<(TagKind, String)>> =
			std::collections::HashMap::new();
		let mut rows = statement.query([])?;
		while let Some(row) = rows.next()? {
			let kind: String = row.get(1)?;
			if let Some(kind) = TagKind::from_name(&kind) {
				filed
					.entry(row.get(0)?)
					.or_default()
					.push((kind, row.get(2)?));
			}
		}
		Ok(filed
			.into_iter()
			.filter(|(_, names)| {
				filters.iter().all(|filter| {
					names
						.iter()
						.any(|(kind, name)| filter.kind == *kind && filter.matches(name))
				})
			})
			.map(|(unit, _)| unit)
			.collect())
	}

	/// The first section of each page of `pages`, by path, at most `limit`.
	fn first_sections(
		&self,
		pages: &std::collections::HashSet<i64>,
		limit: usize,
	) -> Result<Vec<SearchHit>> {
		let mut statement = self.connection.prepare(
			"SELECT units.id, units.path, units.title, units.output, sections.title, anchor,
			text, sections.path, line
			FROM sections JOIN units ON units.id = sections.unit
			WHERE sections.position = 0 ORDER BY units.path",
		)?;
		let mut hits = Vec::new();
		let mut rows = statement.query([])?;
		while let Some(row) = rows.next()? {
			if !pages.contains(&row.get::<_, i64>(0)?) {
				continue;
			}
			let text: String = row.get(6)?;
			let snippet = match text.char_indices().nth(120) {
				Some((at, _)) => format!("{}…", &text[..at]),
				None => text.clone(),
			};
			hits.push(SearchHit {
				unit: row.get(1)?,
				unit_title: row.get(2)?,
				output: row.get(3)?,
				section: StoredSection {
					title: row.get(4)?,
					anchor: row.get(5)?,
					text,
					path: row.get(7)?,
					line: row.get::<_, i64>(8)? as usize,
				},
				snippet,
				rank: 0.0,
			});
			if hits.len() == limit {
				break;
			}
		}
		Ok(hits)
	}

	/// The sections of every page, by page path then in order: the page's path, title and
	/// output, and the section.
	pub fn all_sections(&self) -> Result<Vec<(String, String, String, StoredSection)>> {
		let mut statement = self.connection.prepare(
			"SELECT units.path, units.title, units.output, sections.title, anchor, text,
			sections.path, line
			FROM sections JOIN units ON units.id = sections.unit
			ORDER BY units.path, position",
		)?;
		let sections = statement
			.query_map([], |row| {
				Ok((
					row.get(0)?,
					row.get(1)?,
					row.get(2)?,
					StoredSection {
						title: row.get(3)?,
						anchor: row.get(4)?,
						text: row.get(5)?,
						path: row.get(6)?,
						line: row.get::<_, i64>(7)? as usize,
					},
				))
			})?
			.collect::<rusqlite::Result<_>>()?;
		Ok(sections)
	}

	/// The sections of a unit, in order.
	pub fn sections(&self, unit: i64) -> Result<Vec<StoredSection>> {
		let mut statement = self.connection.prepare(
			"SELECT title, anchor, text, path, line FROM sections WHERE unit = ?1 ORDER BY position",
		)?;
		let sections = statement
			.query_map([unit], |row| {
				Ok(StoredSection {
					title: row.get(0)?,
					anchor: row.get(1)?,
					text: row.get(2)?,
					path: row.get(3)?,
					line: row.get::<_, i64>(4)? as usize,
				})
			})?
			.collect::<rusqlite::Result<_>>()?;
		Ok(sections)
	}

	/// Every copy of a workspace file the pages show, once, by output path.
	pub fn assets(&self) -> Result<Vec<Asset>> {
		let mut statement = self
			.connection
			.prepare("SELECT min(path), output FROM assets GROUP BY output ORDER BY output")?;
		let assets = statement
			.query_map([], |row| {
				Ok(Asset {
					path: row.get(0)?,
					output: row.get(1)?,
				})
			})?
			.collect::<rusqlite::Result<_>>()?;
		Ok(assets)
	}

	/// Records the renders a unit uses, replacing those it used before.
	pub fn set_unit_renders(&mut self, unit: i64, keys: &[String]) -> Result<()> {
		let tx = self.connection.transaction()?;
		tx.execute("DELETE FROM unit_renders WHERE unit = ?1", [unit])?;
		for key in keys {
			tx.execute(
				"INSERT INTO unit_renders (unit, key) VALUES (?1, ?2)",
				rusqlite::params![unit, key],
			)?;
		}
		tx.commit()?;
		Ok(())
	}

	/// The keys of the renders and runs units use.
	pub fn used_keys(&self) -> Result<std::collections::BTreeSet<String>> {
		let mut statement = self
			.connection
			.prepare("SELECT DISTINCT key FROM unit_renders")?;
		let keys = statement
			.query_map([], |row| row.get(0))?
			.collect::<rusqlite::Result<_>>()?;
		Ok(keys)
	}

	/// Deletes the renders no unit uses, and returns how many.
	pub fn prune_renders(&self) -> Result<usize> {
		Ok(self.connection.execute(
			"DELETE FROM renders WHERE key NOT IN (SELECT key FROM unit_renders)",
			[],
		)?)
	}

	pub fn template(&self, unit: i64) -> Result<Option<StoredTemplate>> {
		let Some(content) = self
			.connection
			.query_row(
				"SELECT content FROM templates WHERE unit = ?1",
				[unit],
				|row| row.get(0),
			)
			.optional()?
		else {
			return Ok(None);
		};
		let mut statement = self.connection.prepare(
			"SELECT position, context, start, end, file, slot FROM slots WHERE unit = ?1 ORDER BY position, rowid",
		)?;
		let rows = statement.query_map([unit], |row| {
			Ok((
				offset(row, 0)?,
				row.get::<_, String>(1)?,
				offset(row, 2)?..offset(row, 3)?,
				row.get::<_, Option<String>>(4)?,
				row.get::<_, String>(5)?,
			))
		})?;
		let mut slots = Vec::new();
		for row in rows {
			let (position, context, range, file, slot) = row?;
			slots.push(StoredSlot {
				position,
				context: output_context(&context)?,
				range,
				file,
				slot: decode_slot(&slot)?,
			});
		}
		Ok(Some(StoredTemplate { content, slots }))
	}
}

/// A byte offset or position, stored as an integer.
fn offset(row: &rusqlite::Row, column: usize) -> rusqlite::Result<usize> {
	Ok(row.get::<_, i64>(column)? as usize)
}

fn unit_record(row: &rusqlite::Row) -> rusqlite::Result<UnitRecord> {
	let role: String = row.get(4)?;
	Ok(UnitRecord {
		id: row.get(0)?,
		path: row.get(1)?,
		name: row.get(2)?,
		title: row.get(3)?,
		role: if role == "page" {
			Role::Page
		} else {
			Role::Library
		},
		state: FileState {
			mtime: row.get(5)?,
			size: row.get::<_, i64>(6)? as u64,
			hash: row.get(7)?,
		},
		output: row.get(8)?,
		output_range: match (
			row.get::<_, Option<i64>>(9)?,
			row.get::<_, Option<i64>>(10)?,
		) {
			(Some(start), Some(end)) => Some(start as usize..end as usize),
			_ => None,
		},
	})
}

/// The exports of a unit, by name, with their fingerprints.
fn fingerprints(tx: &Transaction, path: &str) -> Result<Vec<(String, u64)>> {
	let mut statement = tx.prepare(
		"SELECT exports.name, exports.fingerprint FROM exports
		JOIN units ON units.id = exports.unit WHERE units.path = ?1",
	)?;
	let rows = statement
		.query_map([path], |row| {
			Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
		})?
		.collect::<rusqlite::Result<_>>()?;
	Ok(rows)
}

/// The symbol changes between two export lists of a unit, sorted by name.
fn diff(unit: &str, old: Vec<(String, u64)>, new: Vec<(String, u64)>) -> Vec<SymbolChange> {
	let change = |name: &str, kind| SymbolChange {
		unit: unit.to_string(),
		name: name.to_string(),
		kind,
	};
	let mut changes = Vec::new();
	for (name, fingerprint) in &new {
		match old.iter().find(|(old, _)| old == name) {
			None => changes.push(change(name, SymbolChangeKind::Added)),
			Some((_, old)) if old != fingerprint => {
				changes.push(change(name, SymbolChangeKind::Changed));
			}
			Some(_) => {}
		}
	}
	for (name, _) in &old {
		if !new.iter().any(|(new, _)| new == name) {
			changes.push(change(name, SymbolChangeKind::Removed));
		}
	}
	changes.sort();
	changes
}

fn commit(tx: &Transaction, unit: &StoredUnit) -> Result<i64> {
	let role = match unit.role {
		Role::Page => "page",
		Role::Library => "library",
	};
	let state = &unit.state;
	// Deleting the row also deletes everything stored for it.
	tx.execute("DELETE FROM units WHERE path = ?1", [unit.path])?;
	tx.execute(
		"INSERT INTO units (path, name, title, role, mtime, size, hash, output, output_start,
		output_end)
		VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
		params![
			unit.path,
			unit.name,
			unit.title,
			role,
			state.mtime,
			state.size as i64,
			state.hash,
			unit.output,
			unit.output_range.as_ref().map(|range| range.start as i64),
			unit.output_range.as_ref().map(|range| range.end as i64),
		],
	)?;
	let id = tx.last_insert_rowid();

	let mut statement =
		tx.prepare("INSERT INTO assets (unit, path, output) VALUES (?1, ?2, ?3)")?;
	for asset in unit.assets {
		statement.execute(params![id, asset.path, asset.output])?;
	}

	let mut statement = tx.prepare(
		"INSERT INTO tasks (unit, position, heading, state, done, title, date, scheduled,
		deadline, path, start, end) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
	)?;
	for (position, task) in unit.tasks.iter().enumerate() {
		statement.execute(params![
			id,
			position as i64,
			task.heading,
			task.state,
			task.done,
			task.title,
			task.date,
			task.scheduled,
			task.deadline,
			task.path,
			task.range.start as i64,
			task.range.end as i64,
		])?;
	}

	// The page's tags and categories, which search matches like its title.
	let mut filed = String::new();
	if unit.role == Role::Page {
		let mut statement =
			tx.prepare("INSERT INTO tags (unit, kind, value, position) VALUES (?1, ?2, ?3, ?4)")?;
		for export in unit.exports {
			let Some(kind) = (export.kind == SymbolKind::Variable)
				.then(|| TagKind::of_variable(&export.name))
				.flatten()
			else {
				continue;
			};
			let value = export.property("value").unwrap_or_default();
			for (position, name) in wiki::parse(kind, value).iter().enumerate() {
				statement.execute(params![id, kind.name(), name, position as i64])?;
				filed.push(' ');
				filed.push_str(name);
			}
		}
	}

	if unit.role == Role::Page {
		let mut statement = tx.prepare(
			"INSERT INTO sections (unit, position, page, title, anchor, text, path, line)
			VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
		)?;
		for (position, section) in unit.sections.iter().enumerate() {
			statement.execute(params![
				id,
				position as i64,
				format!("{}{filed}", unit.title),
				section.title,
				section.anchor,
				section.text,
				section.path,
				section.line as i64,
			])?;
		}
	}

	let mut statement = tx.prepare(
		"INSERT INTO exports (unit, name, kind, element, properties, fingerprint,
		declared_path, declared_start, declared_end)
		VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
	)?;
	for export in unit.exports {
		let properties: serde_json::Map<String, Json> = export
			.properties()
			.iter()
			.map(|(property, value)| (property.clone(), Json::from(value.as_str())))
			.collect();
		statement.execute(params![
			id,
			export.name,
			SymbolKind::name(export.kind),
			export.element.map(ElementId::index),
			Json::Object(properties).to_string(),
			export.fingerprint() as i64,
			export.declared.as_ref().map(|(path, _)| path),
			export
				.declared
				.as_ref()
				.map(|(_, range)| range.start as i64),
			export.declared.as_ref().map(|(_, range)| range.end as i64),
		])?;
	}

	let mut statement = tx.prepare(
		"INSERT INTO uses (unit, scope, target_unit, target_name, start, end)
		VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
	)?;
	for stored in unit.uses {
		let (scope, target_unit) = encode_scope(&stored.target.scope);
		statement.execute(params![
			id,
			scope,
			target_unit,
			stored.target.name,
			stored.range.start as i64,
			stored.range.end as i64,
		])?;
	}

	let mut statement =
		tx.prepare("INSERT INTO dependencies (unit, kind, value) VALUES (?1, ?2, ?3)")?;
	for dependency in unit.dependencies {
		let (kind, value) = encode_dependency(dependency);
		statement.execute(params![id, kind, value])?;
	}

	if let Some(template) = unit.template {
		tx.execute(
			"INSERT INTO templates (unit, content) VALUES (?1, ?2)",
			params![id, template.content],
		)?;
		let mut statement = tx.prepare(
			"INSERT INTO slots (unit, position, context, start, end, file, slot)
			VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
		)?;
		for slot in &template.slots {
			statement.execute(params![
				id,
				slot.position as i64,
				output_context_name(slot.context),
				slot.range.start as i64,
				slot.range.end as i64,
				slot.file,
				encode_slot(&slot.slot).to_string(),
			])?;
		}
	}
	Ok(id)
}

/// An error for data that this schema version cannot have written.
fn corrupt(what: impl fmt::Display) -> IndexError {
	IndexError(rusqlite::Error::InvalidColumnType(
		0,
		what.to_string(),
		rusqlite::types::Type::Text,
	))
}

fn object(text: &str) -> Result<serde_json::Map<String, Json>> {
	match serde_json::from_str(text) {
		Ok(Json::Object(map)) => Ok(map),
		_ => Err(corrupt(format!("invalid JSON object `{text}`"))),
	}
}

fn symbol_kind(name: &str) -> Result<SymbolKind> {
	SymbolKind::from_name(name).ok_or_else(|| corrupt(format!("unknown symbol kind `{name}`")))
}

fn output_context_name(context: OutputContext) -> &'static str {
	match context {
		OutputContext::Text => "text",
		OutputContext::Attribute => "attribute",
		OutputContext::Markup => "markup",
	}
}

fn output_context(name: &str) -> Result<OutputContext> {
	Ok(match name {
		"text" => OutputContext::Text,
		"attribute" => OutputContext::Attribute,
		"markup" => OutputContext::Markup,
		_ => return Err(corrupt(format!("unknown output context `{name}`"))),
	})
}

fn encode_dependency(dependency: &Dependency) -> (&'static str, String) {
	match dependency {
		Dependency::Import(module) => ("import", module.clone()),
		Dependency::Include(path) => ("include", path.clone()),
		Dependency::Variable(symbol) => ("variable", encode_symbol(symbol).to_string()),
		Dependency::Config => ("config", String::new()),
		Dependency::File { path, hash } => (
			"file",
			serde_json::json!({ "path": path, "hash": hash }).to_string(),
		),
		Dependency::Query { query, fingerprint } => (
			"query",
			serde_json::json!({ "query": query, "fingerprint": *fingerprint as i64 }).to_string(),
		),
		Dependency::Env { name, hash } => (
			"env",
			serde_json::json!({ "name": name, "hash": hash }).to_string(),
		),
		Dependency::Clock => ("clock", String::new()),
		Dependency::Run { key, completed } => (
			"run",
			serde_json::json!({ "key": key, "completed": completed }).to_string(),
		),
		_ => unreachable!("dependency kinds are listed here"),
	}
}

fn dependency(kind: &str, value: &str) -> Result<Dependency> {
	Ok(match kind {
		"import" => Dependency::Import(value.into()),
		"include" => Dependency::Include(value.into()),
		"variable" => Dependency::Variable(decode_symbol(&parse(value)?)?),
		"config" => Dependency::Config,
		"file" => {
			let map = object(value)?;
			let text = |key: &str| {
				map.get(key)
					.and_then(Json::as_str)
					.map(String::from)
					.ok_or_else(|| corrupt(format!("file dependency without `{key}`")))
			};
			Dependency::File {
				path: text("path")?,
				hash: text("hash")?,
			}
		}
		"query" => {
			let map = object(value)?;
			Dependency::Query {
				query: map
					.get("query")
					.and_then(Json::as_str)
					.ok_or_else(|| corrupt("query without text"))?
					.into(),
				// Written signed by `encode_dependency`.
				fingerprint: map
					.get("fingerprint")
					.and_then(Json::as_i64)
					.map(|fingerprint| fingerprint as u64)
					.ok_or_else(|| corrupt("query without fingerprint"))?,
			}
		}
		"env" => {
			let map = object(value)?;
			let text = |key: &str| {
				map.get(key)
					.and_then(Json::as_str)
					.map(String::from)
					.ok_or_else(|| corrupt(format!("environment dependency without `{key}`")))
			};
			Dependency::Env {
				name: text("name")?,
				hash: text("hash")?,
			}
		}
		"clock" => Dependency::Clock,
		"run" => {
			let map = object(value)?;
			Dependency::Run {
				key: map
					.get("key")
					.and_then(Json::as_str)
					.ok_or_else(|| corrupt("run dependency without key"))?
					.into(),
				completed: map
					.get("completed")
					.and_then(Json::as_bool)
					.ok_or_else(|| corrupt("run dependency without status"))?,
			}
		}
		_ => return Err(corrupt(format!("unknown dependency kind `{kind}`"))),
	})
}

fn parse(text: &str) -> Result<Json> {
	serde_json::from_str(text).map_err(|_| corrupt(format!("invalid JSON `{text}`")))
}

fn encode_scope(scope: &Scope) -> (&'static str, Option<&str>) {
	match scope {
		Scope::Local => ("local", None),
		Scope::Unit(unit) => ("unit", Some(unit)),
		Scope::Any => ("any", None),
	}
}

fn decode_scope(scope: &str, unit: Option<String>) -> Result<Scope> {
	Ok(match (scope, unit) {
		("local", None) => Scope::Local,
		("unit", Some(unit)) => Scope::Unit(unit),
		("any", None) => Scope::Any,
		_ => return Err(corrupt(format!("invalid scope `{scope}`"))),
	})
}

fn encode_symbol(symbol: &SymbolRef) -> Json {
	let (scope, unit) = encode_scope(&symbol.scope);
	serde_json::json!({ "scope": scope, "unit": unit, "name": symbol.name })
}

fn decode_symbol(json: &Json) -> Result<SymbolRef> {
	let text = |key| json.get(key).and_then(Json::as_str);
	let name = text("name").ok_or_else(|| corrupt("symbol without a name"))?;
	let scope = text("scope").ok_or_else(|| corrupt("symbol without a scope"))?;
	Ok(SymbolRef {
		scope: decode_scope(scope, text("unit").map(String::from))?,
		name: name.into(),
	})
}

fn encode_slot(slot: &Slot) -> Json {
	match slot {
		Slot::Link(link) => {
			let property = match &link.property {
				Property::Target => Json::from("target"),
				Property::Title => Json::from("title"),
				Property::Number => Json::from("number"),
				Property::Label => Json::from("label"),
				Property::Other(name) => serde_json::json!({ "other": name }),
				_ => unreachable!("properties are listed here"),
			};
			serde_json::json!({
				"link": {
					"target": encode_symbol(&link.target),
					"property": property,
					"context": output_context_name(link.context),
				}
			})
		}
		Slot::Deferred(deferred) => serde_json::json!({
			"deferred": {
				"module": deferred.module,
				"function": deferred.function,
				"args": encode_value(&deferred.args),
			}
		}),
		// Post-parse slots are filled before the unit is committed.
		Slot::PostParse(_) | Slot::Markup(_) => {
			unreachable!("post-parse slots are filled before a unit is stored")
		}
	}
}

fn decode_slot(text: &str) -> Result<Slot> {
	let json = parse(text)?;
	if let Some(link) = json.get("link") {
		let property = match link.get("property") {
			Some(Json::String(name)) => match name.as_str() {
				"target" => Property::Target,
				"title" => Property::Title,
				"number" => Property::Number,
				"label" => Property::Label,
				_ => return Err(corrupt(format!("unknown property `{name}`"))),
			},
			Some(other) => Property::Other(
				other
					.get("other")
					.and_then(Json::as_str)
					.ok_or_else(|| corrupt("invalid property"))?
					.into(),
			),
			None => return Err(corrupt("link slot without a property")),
		};
		let context = link
			.get("context")
			.and_then(Json::as_str)
			.ok_or_else(|| corrupt("link slot without a context"))?;
		let target = link
			.get("target")
			.ok_or_else(|| corrupt("link slot without a target"))?;
		return Ok(Slot::Link(LinkSlot {
			target: decode_symbol(target)?,
			property,
			context: output_context(context)?,
		}));
	}
	if let Some(deferred) = json.get("deferred") {
		let text = |key: &str| {
			deferred
				.get(key)
				.and_then(Json::as_str)
				.map(String::from)
				.ok_or_else(|| corrupt(format!("deferred slot without `{key}`")))
		};
		return Ok(Slot::Deferred(DeferredSlot {
			module: text("module")?,
			function: text("function")?,
			args: decode_value(deferred.get("args").unwrap_or(&Json::Null))?,
		}));
	}
	Err(corrupt(format!("unknown slot `{text}`")))
}

/// Serial values in JSON. Numbers are tagged, so integers and floats survive the round trip.
fn encode_value(value: &SerialValue) -> Json {
	match value {
		SerialValue::Nil => Json::Null,
		SerialValue::Bool(b) => Json::from(*b),
		SerialValue::Integer(n) => serde_json::json!({ "int": n }),
		SerialValue::Number(n) => serde_json::json!({ "num": n }),
		SerialValue::String(s) => Json::from(s.as_str()),
		SerialValue::List(list) => Json::Array(list.iter().map(encode_value).collect()),
		SerialValue::Map(map) => serde_json::json!({
			"map": map.iter().map(|(k, v)| serde_json::json!([k, encode_value(v)])).collect::<Vec<_>>()
		}),
	}
}

fn decode_value(json: &Json) -> Result<SerialValue> {
	Ok(match json {
		Json::Null => SerialValue::Nil,
		Json::Bool(b) => SerialValue::Bool(*b),
		Json::String(s) => SerialValue::String(s.clone()),
		Json::Array(list) => {
			SerialValue::List(list.iter().map(decode_value).collect::<Result<_>>()?)
		}
		Json::Object(map) => {
			if let Some(n) = map.get("int").and_then(Json::as_i64) {
				SerialValue::Integer(n)
			} else if let Some(n) = map.get("num").and_then(Json::as_f64) {
				SerialValue::Number(n)
			} else if let Some(Json::Array(entries)) = map.get("map") {
				let mut decoded = Vec::new();
				for entry in entries {
					match entry.as_array().map(Vec::as_slice) {
						Some([Json::String(key), value]) => {
							decoded.push((key.clone(), decode_value(value)?));
						}
						_ => return Err(corrupt("invalid map entry")),
					}
				}
				SerialValue::Map(decoded)
			} else {
				return Err(corrupt("invalid serial value"));
			}
		}
		Json::Number(_) => return Err(corrupt("untagged number")),
	})
}

/// A query of the full-text index from what a person types: each word must match, as
/// written (FTS5's syntax is not used), and the last also as the start of a word, as it may
/// not be typed in full yet. `None` if there is no word.
/// A filter of a search: `#tag`, or `category:path`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SearchFilter {
	kind: TagKind,
	/// What the name starts with, as [`wiki::slug`] makes it, part by part for a category.
	start: String,
}

impl SearchFilter {
	fn matches(&self, name: &str) -> bool {
		let slug = name
			.split('/')
			.map(wiki::slug)
			.collect::<Vec<_>>()
			.join("/");
		slug.starts_with(&self.start)
	}
}

/// The words of a query, and its filters.
fn search_filters(query: &str) -> (String, Vec<SearchFilter>) {
	let mut words = Vec::new();
	let mut filters = Vec::new();
	for token in query.split_whitespace() {
		let (kind, name) = match (token.strip_prefix('#'), token.strip_prefix("category:")) {
			(Some(tag), _) => (TagKind::Tag, tag),
			(_, Some(category)) => (TagKind::Category, category),
			_ => {
				words.push(token);
				continue;
			}
		};
		// `#` alone filters nothing.
		if name.trim_matches('/').is_empty() {
			continue;
		}
		let start = (name.trim_matches('/').split('/'))
			.map(|part| wiki::slug(part).trim_end_matches('-').to_string())
			.collect::<Vec<_>>()
			.join("/");
		filters.push(SearchFilter { kind, start });
	}
	(words.join(" "), filters)
}

fn fts_query(query: &str) -> Option<String> {
	let words: Vec<String> = query
		.split(|c: char| !c.is_alphanumeric())
		.filter(|word| !word.is_empty())
		.map(|word| format!("\"{word}\""))
		.collect();
	let (last, rest) = words.split_last()?;
	let mut query = rest.join(" ");
	if !query.is_empty() {
		query.push(' ');
	}
	query.push_str(last);
	query.push('*');
	Some(query)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn state(hash: u8) -> FileState {
		FileState {
			mtime: 1_700_000_000_000_000_000,
			size: 42,
			hash: vec![hash; 32],
		}
	}

	fn exports() -> Vec<Export> {
		let mut builds = Export::new(
			"builds",
			SymbolKind::Heading,
			Some(ElementId::from_index(3)),
		)
		.with("title", "Incremental builds");
		builds.declared = Some(("parts/intro.nml".into(), 10..16));
		vec![
			builds,
			Export::new("x", SymbolKind::Variable, None).with("value", "1"),
		]
	}

	fn template() -> StoredTemplate {
		// Every property a link slot can show, in the text of the link.
		let properties = [
			Property::Title,
			Property::Number,
			Property::Label,
			Property::Other("media".into()),
		]
		.into_iter()
		.map(|property| StoredSlot {
			position: 11,
			context: OutputContext::Text,
			range: 4..20,
			file: None,
			slot: Slot::Link(LinkSlot {
				target: SymbolRef::in_unit("config", "pages"),
				property,
				context: OutputContext::Text,
			}),
		});
		let mut template = StoredTemplate {
			content: "<a href=\"\"></a>".into(),
			slots: vec![
				StoredSlot {
					position: 9,
					context: OutputContext::Attribute,
					range: 4..20,
					file: None,
					slot: Slot::Link(LinkSlot {
						target: SymbolRef::in_unit("config", "pages"),
						property: Property::Target,
						context: OutputContext::Attribute,
					}),
				},
				StoredSlot {
					position: 11,
					context: OutputContext::Markup,
					range: 30..40,
					// From an included file.
					file: Some("parts/menu.nml".into()),
					slot: Slot::Deferred(DeferredSlot {
						module: "std.nav".into(),
						function: "menu".into(),
						args: SerialValue::Map(vec![
							("depth".into(), SerialValue::Integer(2)),
							("scale".into(), SerialValue::Number(1.5)),
							(
								"tags".into(),
								SerialValue::List(vec![
									SerialValue::String("a".into()),
									SerialValue::Bool(true),
									SerialValue::Nil,
								]),
							),
						]),
					}),
				},
			],
		};
		template.slots.extend(properties);
		template
	}

	fn commit(index: &mut Index, path: &str, hash: u8) -> i64 {
		let exports = exports();
		let uses = vec![
			StoredUse {
				target: SymbolRef::any("builds"),
				range: 1..9,
			},
			StoredUse {
				target: SymbolRef::local("x"),
				range: 10..15,
			},
			StoredUse {
				target: SymbolRef::page("config"),
				range: 20..32,
			},
		];
		let dependencies = vec![
			Dependency::Import("std.toc".into()),
			Dependency::Include("parts/a.nml".into()),
			Dependency::Variable(SymbolRef::in_unit("config", "version")),
			Dependency::Config,
			Dependency::File {
				path: "data/table.csv".into(),
				hash: "ab12".into(),
			},
			Dependency::Query {
				query: "pages".into(),
				fingerprint: u64::MAX - 1,
			},
			Dependency::Env {
				name: "SITE".into(),
				hash: String::new(),
			},
			Dependency::Clock,
			Dependency::Run {
				key: "ab".into(),
				completed: true,
			},
		];
		let template = template();
		index
			.commit(&StoredUnit {
				path,
				name: "a",
				title: "A",
				role: Role::Page,
				state: state(hash),
				exports: &exports,
				uses: &uses,
				dependencies: &dependencies,
				template: Some(&template),
				output: "a.html",
				output_range: None,
				assets: &[],
				tasks: &[],
				sections: &[],
			})
			.unwrap()
			.0
	}

	#[test]
	fn outputs_and_assets() {
		let mut index = Index::open_in_memory().unwrap();
		let asset = |path: &str, output: &str| Asset {
			path: path.into(),
			output: output.into(),
		};
		// Two files with the same content share a copy.
		let assets = [
			asset("img/a.png", "assets/1.png"),
			asset("img/b.png", "assets/2.png"),
			asset("img/c.png", "assets/2.png"),
		];
		let unit = |path, output, output_range, assets| StoredUnit {
			path,
			name: path,
			title: path,
			role: Role::Page,
			state: state(1),
			exports: &[],
			uses: &[],
			dependencies: &[],
			template: None,
			output,
			output_range,
			assets,
			tasks: &[],
			sections: &[],
		};
		index
			.commit(&unit("a.nml", "guide/a.html", Some(18..30), &assets))
			.unwrap();
		index
			.commit(&unit("b.nml", "b.html", None, &assets[1..]))
			.unwrap();
		let a = index.unit("a.nml").unwrap().unwrap();
		assert_eq!(a.output, "guide/a.html");
		assert_eq!(a.output_range, Some(18..30));
		let b = index.unit("b.nml").unwrap().unwrap();
		assert_eq!((b.output.as_str(), b.output_range), ("b.html", None));
		assert_eq!(index.assets().unwrap(), assets[..2]);

		// A new commit replaces them; a removed unit takes its own away.
		index.commit(&unit("a.nml", "a.html", None, &[])).unwrap();
		assert_eq!(index.assets().unwrap(), assets[1..2]);
		index.remove("b.nml").unwrap();
		assert!(index.assets().unwrap().is_empty());
	}

	#[test]
	fn renders() {
		let mut index = Index::open_in_memory().unwrap();
		let a = commit(&mut index, "a.nml", 1);
		let b = commit(&mut index, "b.nml", 1);
		index.store_render("k1", "<svg>1</svg>").unwrap();
		index.store_render("k2", "<svg>2</svg>").unwrap();
		index.store_render("k3", "<svg>3</svg>").unwrap();
		index
			.set_unit_renders(a, &["k1".into(), "k2".into()])
			.unwrap();
		index.set_unit_renders(b, &["k2".into()]).unwrap();
		assert_eq!(
			index.used_keys().unwrap(),
			["k1".to_string(), "k2".to_string()].into()
		);
		assert_eq!(index.prune_renders().unwrap(), 1);
		assert_eq!(index.render("k1").unwrap().as_deref(), Some("<svg>1</svg>"));
		assert_eq!(index.render("k3").unwrap(), None);

		// What a unit no longer uses, or a removed unit used, goes.
		index.set_unit_renders(a, &["k2".into()]).unwrap();
		assert_eq!(index.prune_renders().unwrap(), 1);
		index.remove("b.nml").unwrap();
		assert_eq!(index.prune_renders().unwrap(), 0);
		index.remove("a.nml").unwrap();
		assert_eq!(index.prune_renders().unwrap(), 1);
		assert_eq!(index.render("k2").unwrap(), None);
	}

	#[test]
	fn round_trip() {
		let mut index = Index::open_in_memory().unwrap();
		let id = commit(&mut index, "docs/a.nml", 1);

		let record = index.unit("docs/a.nml").unwrap().unwrap();
		assert_eq!(record.id, id);
		assert_eq!(record.role, Role::Page);
		assert_eq!(record.state, state(1));

		let stored = index.exports(id).unwrap();
		assert_eq!(stored, exports());
		assert_eq!(stored[0].fingerprint(), exports()[0].fingerprint());
		let uses: Vec<_> = index
			.uses(id)
			.unwrap()
			.iter()
			.map(|u| (u.target.clone(), u.range.clone()))
			.collect();
		assert_eq!(
			uses,
			[
				(SymbolRef::any("builds"), 1..9),
				(SymbolRef::local("x"), 10..15),
				(SymbolRef::page("config"), 20..32)
			]
		);
		assert_eq!(record.name, "a");
		assert_eq!(record.title, "A");
		let dependencies = index.dependencies(id).unwrap();
		assert_eq!(dependencies.len(), 9);
		assert_eq!(
			index.run_dependencies().unwrap(),
			[("docs/a.nml".to_string(), "ab".to_string(), true)]
		);
		assert_eq!(
			index.file_dependencies().unwrap(),
			[(
				"docs/a.nml".to_string(),
				"data/table.csv".to_string(),
				"ab12".to_string()
			)]
		);
		assert_eq!(
			dependencies[5],
			Dependency::Query {
				query: "pages".into(),
				fingerprint: u64::MAX - 1
			}
		);
		assert_eq!(
			index.env_dependencies().unwrap(),
			[("docs/a.nml".to_string(), "SITE".to_string(), String::new())]
		);
		assert_eq!(dependencies[7], Dependency::Clock);
		assert_eq!(
			index.dependents(&Dependency::Clock).unwrap(),
			["docs/a.nml"]
		);
		assert_eq!(index.template(id).unwrap(), Some(template()));
		assert_eq!(index.units_with_deferred_slots().unwrap(), ["docs/a.nml"]);
	}

	#[test]
	fn commit_replaces_and_remove_deletes() {
		let mut index = Index::open_in_memory().unwrap();
		commit(&mut index, "a.nml", 1);
		commit(&mut index, "b.nml", 1);
		let id = commit(&mut index, "a.nml", 2);

		let units = index.units().unwrap();
		assert_eq!(units.len(), 2);
		assert_eq!(units[0].state.hash, vec![2; 32]);
		assert_eq!(index.exports(id).unwrap().len(), 2);

		let (library, _) = index
			.commit(&StoredUnit {
				path: "a.nml",
				name: "a",
				title: "A",
				role: Role::Library,
				state: state(3),
				exports: &[],
				uses: &[],
				dependencies: &[],
				template: None,
				output: "a.html",
				output_range: None,
				assets: &[],
				tasks: &[],
				sections: &[],
			})
			.unwrap();
		assert!(index.exports(library).unwrap().is_empty());
		assert_eq!(index.template(library).unwrap(), None);
		assert_eq!(index.unit("a.nml").unwrap().unwrap().role, Role::Library);

		index.remove("a.nml").unwrap();
		assert!(index.unit("a.nml").unwrap().is_none());
		let count: i64 = index
			.connection
			.query_row("SELECT count(*) FROM exports", [], |row| row.get(0))
			.unwrap();
		assert_eq!(count, 2, "only b.nml's exports are left");
	}

	#[test]
	fn other_schema_versions_are_rebuilt() {
		let dir = std::env::temp_dir().join(format!("nml-index-test-{}", std::process::id()));
		let path = dir.join("index.db");
		let _ = std::fs::remove_dir_all(&dir);
		{
			let mut index = Index::open(&path).unwrap();
			commit(&mut index, "a.nml", 1);
			index
				.connection
				.execute("UPDATE meta SET value = 0 WHERE key = 'schema_version'", [])
				.unwrap();
		}
		let index = Index::open(&path).unwrap();
		assert!(index.units().unwrap().is_empty());
		assert_eq!(index.version().unwrap(), Some(SCHEMA_VERSION));
		let mode: String = index
			.connection
			.query_row("PRAGMA journal_mode", [], |row| row.get(0))
			.unwrap();
		assert_eq!(mode, "wal");
		drop(index);
		// Reopening a current database keeps its content.
		let mut index = Index::open(&path).unwrap();
		commit(&mut index, "a.nml", 1);
		drop(index);
		assert_eq!(Index::open(&path).unwrap().units().unwrap().len(), 1);
		std::fs::remove_dir_all(dir).unwrap();
	}

	fn commit_exports(index: &mut Index, path: &str, exports: &[Export]) -> Vec<SymbolChange> {
		index
			.commit(&StoredUnit {
				path,
				name: "a",
				title: "A",
				role: Role::Page,
				state: state(0),
				exports,
				uses: &[],
				dependencies: &[],
				template: None,
				output: "a.html",
				output_range: None,
				assets: &[],
				tasks: &[],
				sections: &[],
			})
			.unwrap()
			.1
	}

	fn changes(changes: &[SymbolChange]) -> Vec<(&str, &str, SymbolChangeKind)> {
		changes
			.iter()
			.map(|c| (c.unit.as_str(), c.name.as_str(), c.kind))
			.collect()
	}

	#[test]
	fn symbol_changes() {
		use SymbolChangeKind::*;

		let heading = |name: &str, title: &str| {
			Export::new(name, SymbolKind::Heading, Some(ElementId::from_index(1)))
				.with("title", title)
		};
		let mut index = Index::open_in_memory().unwrap();

		let first = commit_exports(&mut index, "a.nml", &[heading("x", "X"), heading("y", "Y")]);
		assert_eq!(
			changes(&first),
			[("a.nml", "x", Added), ("a.nml", "y", Added)]
		);

		// Same fingerprints: a moved heading (another element) is not a change.
		let moved = Export::new("x", SymbolKind::Heading, Some(ElementId::from_index(9)))
			.with("title", "X");
		let same = commit_exports(&mut index, "a.nml", &[heading("y", "Y"), moved]);
		assert!(same.is_empty());

		let next = commit_exports(
			&mut index,
			"a.nml",
			&[heading("x", "New"), heading("z", "Z")],
		);
		assert_eq!(
			changes(&next),
			[
				("a.nml", "x", Changed),
				("a.nml", "y", Removed),
				("a.nml", "z", Added)
			]
		);

		// Another unit's symbols are its own.
		let other = commit_exports(&mut index, "b.nml", &[heading("x", "New")]);
		assert_eq!(changes(&other), [("b.nml", "x", Added)]);

		let removed = index.remove("a.nml").unwrap();
		assert_eq!(
			changes(&removed),
			[("a.nml", "x", Removed), ("a.nml", "z", Removed)]
		);
		assert!(index.remove("a.nml").unwrap().is_empty());
	}

	#[test]
	fn lookups() {
		let mut index = Index::open_in_memory().unwrap();
		let heading = |name: &str| Export::new(name, SymbolKind::Heading, None);
		let mut add = |path: &str, name: &str, exports: &[Export], uses: &[SymbolRef]| {
			let uses: Vec<_> = uses
				.iter()
				.map(|target| StoredUse {
					target: target.clone(),
					range: 0..1,
				})
				.collect();
			index
				.commit(&StoredUnit {
					path,
					name,
					title: name,
					role: Role::Page,
					state: state(0),
					exports,
					uses: &uses,
					dependencies: &[],
					template: None,
					output: "a.html",
					output_range: None,
					assets: &[],
					tasks: &[],
					sections: &[],
				})
				.unwrap()
				.0
		};
		let a = add("a.nml", "a", &[heading("x"), heading("y")], &[]);
		let b = add(
			"docs/b.nml",
			"b",
			&[heading("x")],
			&[SymbolRef::in_unit("a", "x")],
		);
		let c = add(
			"c.nml",
			"b",
			&[],
			&[SymbolRef::any("x"), SymbolRef::page("a")],
		);
		let d = add(
			"d.nml",
			"d",
			&[],
			&[SymbolRef::local("x"), SymbolRef::in_unit("a", "y")],
		);

		assert_eq!(index.unit_by_id(b).unwrap().unwrap().path, "docs/b.nml");
		let named: Vec<_> = index
			.units_named("b")
			.unwrap()
			.into_iter()
			.map(|u| u.id)
			.collect();
		assert_eq!(named, [c, b]);
		assert_eq!(index.exporters("x").unwrap(), [a, b]);
		let all: Vec<_> = index
			.all_exports()
			.unwrap()
			.into_iter()
			.map(|(unit, name, _)| format!("{unit}#{name}"))
			.collect();
		assert_eq!(all, ["a#x", "a#y", "b#x"]);
		assert_eq!(index.export(a, "y").unwrap().unwrap().name, "y");
		assert!(index.export(a, "z").unwrap().is_none());

		// Local uses never point to another unit.
		assert_eq!(index.users("a", "x").unwrap(), [b, c]);
		let uses: Vec<_> = index
			.uses_of("a", "y")
			.unwrap()
			.into_iter()
			.map(|(path, _)| path)
			.collect();
		assert_eq!(uses, ["d.nml"]);
		let uses: Vec<_> = index
			.uses_of("d", "x")
			.unwrap()
			.into_iter()
			.map(|(path, _)| path)
			.collect();
		// `c` looks for `#x` anywhere, and `d` for its own `x`.
		assert_eq!(uses, ["c.nml", "d.nml"]);
		assert_eq!(index.users("a", "y").unwrap(), [d]);
		assert_eq!(index.users("b", "x").unwrap(), [c]);
		assert_eq!(index.users("a", "").unwrap(), [c]);
		assert!(index.users("z", "").unwrap().is_empty());
	}

	#[test]
	fn link_errors() {
		let mut index = Index::open_in_memory().unwrap();
		commit(&mut index, "a.nml", 1);
		commit(&mut index, "b.nml", 1);
		assert!(index.units_with_link_errors().unwrap().is_empty());
		index.set_link_errors("b.nml", true).unwrap();
		assert_eq!(index.units_with_link_errors().unwrap(), ["b.nml"]);
		// A new commit starts without errors: the unit is linked anyway.
		commit(&mut index, "b.nml", 2);
		assert!(index.units_with_link_errors().unwrap().is_empty());
		index.set_link_errors("a.nml", true).unwrap();
		index.set_link_errors("a.nml", false).unwrap();
		assert!(index.units_with_link_errors().unwrap().is_empty());
	}

	#[test]
	fn unwritten_pages_and_stale_outputs() {
		let mut index = Index::open_in_memory().unwrap();
		commit(&mut index, "a.nml", 1);
		commit(&mut index, "b.nml", 1);
		// Committed pages are unwritten until a link writes them.
		assert_eq!(index.unwritten_pages().unwrap(), ["a.nml", "b.nml"]);
		index.set_written("a.nml", true).unwrap();
		index.set_written("b.nml", true).unwrap();
		assert!(index.unwritten_pages().unwrap().is_empty());
		index.set_written("b.nml", false).unwrap();
		assert_eq!(index.unwritten_pages().unwrap(), ["b.nml"]);
		commit(&mut index, "a.nml", 2);
		assert_eq!(index.unwritten_pages().unwrap(), ["a.nml", "b.nml"]);

		let output = index.unit("a.nml").unwrap().unwrap().output;
		index.add_stale_output("gone.html", "gone.nml").unwrap();
		index.add_stale_output(&output, "old.nml").unwrap();
		// An output a page is written to now is not deleted.
		assert_eq!(
			index.take_stale_outputs().unwrap(),
			[("gone.html".to_string(), "gone.nml".to_string())]
		);
		assert!(index.take_stale_outputs().unwrap().is_empty());
	}

	#[test]
	fn meta_and_dependents() {
		let mut index = Index::open_in_memory().unwrap();
		assert_eq!(index.meta("config_hash").unwrap(), None);
		index.set_meta("config_hash", "a").unwrap();
		index.set_meta("config_hash", "b").unwrap();
		assert_eq!(index.meta("config_hash").unwrap().as_deref(), Some("b"));

		commit(&mut index, "x.nml", 1);
		commit(&mut index, "y.nml", 1);
		assert_eq!(
			index
				.dependents(&Dependency::Import("std.toc".into()))
				.unwrap(),
			["x.nml", "y.nml"]
		);
		assert_eq!(
			index
				.dependents(&Dependency::Variable(SymbolRef::in_unit(
					"config", "version"
				)))
				.unwrap(),
			["x.nml", "y.nml"]
		);
		assert!(
			index
				.dependents(&Dependency::Import("other".into()))
				.unwrap()
				.is_empty()
		);
	}

	#[test]
	fn tags_and_categories() {
		let mut index = Index::open_in_memory().unwrap();
		fn add(index: &mut Index, path: &str, role: Role, tags: &str, category: &str) {
			let exports = [
				Export::new(wiki::TAGS_VARIABLE, SymbolKind::Variable, None).with("value", tags),
				Export::new(wiki::CATEGORY_VARIABLE, SymbolKind::Variable, None)
					.with("value", category),
				// Not a variable: not a tag.
				Export::new(wiki::TAGS_VARIABLE, SymbolKind::Heading, None)
					.with("value", "heading"),
			];
			index
				.commit(&StoredUnit {
					path,
					name: path,
					title: path,
					role,
					state: state(1),
					exports: &exports[..2],
					uses: &[],
					dependencies: &[],
					template: None,
					output: path,
					output_range: None,
					assets: &[],
					tasks: &[],
					sections: &[],
				})
				.unwrap();
		}
		add(
			&mut index,
			"a.nml",
			Role::Page,
			"rust, parsing",
			"languages/rust, tools",
		);
		add(
			&mut index,
			"b.nml",
			Role::Page,
			"rust",
			"languages/rust/async",
		);
		add(&mut index, "c.nml", Role::Page, "", "languages / c");
		// Libraries are not filed.
		add(&mut index, "lib.nml", Role::Library, "rust", "languages");

		assert_eq!(
			index.tags().unwrap(),
			[
				("a.nml".into(), TagKind::Tag, "rust".into()),
				("a.nml".into(), TagKind::Tag, "parsing".into()),
				("a.nml".into(), TagKind::Category, "languages/rust".into()),
				("a.nml".into(), TagKind::Category, "tools".into()),
				("b.nml".into(), TagKind::Tag, "rust".into()),
				(
					"b.nml".into(),
					TagKind::Category,
					"languages/rust/async".into()
				),
				("c.nml".into(), TagKind::Category, "languages/c".into()),
			]
		);
		assert_eq!(
			index.tagged(TagKind::Tag, "rust").unwrap(),
			["a.nml", "b.nml"]
		);
		assert_eq!(
			index.tagged(TagKind::Tag, "languages").unwrap(),
			Vec::<String>::new()
		);
		assert_eq!(
			index.tagged(TagKind::Category, "languages").unwrap(),
			["a.nml", "b.nml", "c.nml"]
		);
		assert_eq!(
			index.tagged(TagKind::Category, "languages/rust").unwrap(),
			["a.nml", "b.nml"]
		);
		// A prefix that is not a whole name.
		assert!(index.tagged(TagKind::Category, "lang").unwrap().is_empty());
		assert_eq!(
			index.tag_counts(TagKind::Category).unwrap(),
			[
				("languages".into(), 3),
				("languages/c".into(), 1),
				("languages/rust".into(), 2),
				("languages/rust/async".into(), 1),
				("tools".into(), 1),
			]
		);
		assert_eq!(
			index.tag_counts(TagKind::Tag).unwrap(),
			[("parsing".into(), 1), ("rust".into(), 2)]
		);

		// Case does not count: names are spelled the way most pages spell them.
		add(
			&mut index,
			"d.nml",
			Role::Page,
			"Rust, RUST",
			"Languages/Rust",
		);
		assert_eq!(
			index.tagged(TagKind::Tag, "RUST").unwrap(),
			["a.nml", "b.nml", "d.nml"]
		);
		assert_eq!(
			index.tagged(TagKind::Category, "LANGUAGES/rust").unwrap(),
			["a.nml", "b.nml", "d.nml"]
		);
		assert_eq!(
			index.tag_counts(TagKind::Tag).unwrap(),
			[("parsing".into(), 1), ("rust".into(), 3)]
		);
		assert!(index.tags().unwrap().contains(&(
			"d.nml".into(),
			TagKind::Category,
			"languages/rust".into()
		)));
		assert_eq!(
			(index.tags().unwrap().iter())
				.filter(|(path, kind, _)| path == "d.nml" && *kind == TagKind::Tag)
				.count(),
			1
		);
		index.remove("d.nml").unwrap();

		// Committing again replaces them.
		add(&mut index, "a.nml", Role::Page, "", "");
		assert_eq!(index.tagged(TagKind::Tag, "rust").unwrap(), ["b.nml"]);
		index.remove("b.nml").unwrap();
		assert!(index.tagged(TagKind::Tag, "rust").unwrap().is_empty());
	}

	#[test]
	fn search_tags_and_categories() {
		fn add(index: &mut Index, path: &str, tags: &str, category: &str, text: &str) {
			let exports = [
				Export::new(wiki::TAGS_VARIABLE, SymbolKind::Variable, None).with("value", tags),
				Export::new(wiki::CATEGORY_VARIABLE, SymbolKind::Variable, None)
					.with("value", category),
			];
			let sections = [
				StoredSection {
					title: String::new(),
					anchor: None,
					text: text.to_string(),
					path: path.to_string(),
					line: 0,
				},
				StoredSection {
					title: "More".into(),
					anchor: Some("more".into()),
					text: "Details.".into(),
					path: path.to_string(),
					line: 2,
				},
			];
			index
				.commit(&StoredUnit {
					path,
					name: path,
					title: path,
					role: Role::Page,
					state: state(1),
					exports: &exports,
					uses: &[],
					dependencies: &[],
					template: None,
					output: path,
					output_range: None,
					assets: &[],
					tasks: &[],
					sections: &sections,
				})
				.unwrap();
		}
		let mut index = Index::open_in_memory().unwrap();
		add(
			&mut index,
			"rust.nml",
			"Memory safety, compiled",
			"languages/systems",
			"Ownership.",
		);
		add(
			&mut index,
			"c.nml",
			"compiled",
			"languages/systems",
			"Pointers.",
		);
		add(
			&mut index,
			"lua.nml",
			"embeddable",
			"languages/scripting",
			"Tables.",
		);
		let pages = |query: &str| -> Vec<String> {
			let mut pages: Vec<_> = (index.search(query, 50, ("[", "]")).unwrap().into_iter())
				.map(|hit| hit.unit)
				.collect();
			pages.dedup();
			pages
		};
		// Tags and categories match like the page's title.
		assert_eq!(pages("safety"), ["rust.nml"]);
		assert_eq!(pages("scripting"), ["lua.nml"]);
		// Filters, alone or with words: the first section of each page, alone.
		assert_eq!(pages("#compiled"), ["c.nml", "rust.nml"]);
		assert_eq!(index.search("#compiled", 50, ("", "")).unwrap().len(), 2);
		assert_eq!(pages("#memory-safety"), ["rust.nml"]);
		assert_eq!(pages("#MEM"), ["rust.nml"]);
		assert_eq!(pages("category:languages/sys"), ["c.nml", "rust.nml"]);
		assert_eq!(pages("category:languages #compiled pointers"), ["c.nml"]);
		assert!(pages("#nothing").is_empty());
		assert!(pages("#").is_empty());
	}

	#[test]
	fn search() {
		fn add(index: &mut Index, path: &str, title: &str, role: Role, sections: &[(&str, &str)]) {
			let sections: Vec<_> = (sections.iter().enumerate())
				.map(|(line, (title, text))| StoredSection {
					title: title.to_string(),
					anchor: (!title.is_empty()).then(|| title.to_lowercase()),
					text: text.to_string(),
					path: path.to_string(),
					line,
				})
				.collect();
			index
				.commit(&StoredUnit {
					path,
					name: path,
					title,
					role,
					state: state(1),
					exports: &[],
					uses: &[],
					dependencies: &[],
					template: None,
					output: path,
					output_range: None,
					assets: &[],
					tasks: &[],
					sections: &sections,
				})
				.unwrap();
		}
		let mut index = Index::open_in_memory().unwrap();
		add(
			&mut index,
			"a.nml",
			"Parsing",
			Role::Page,
			&[
				("", "How the parser reads a document."),
				("Grammar", "Rules are built at runtime."),
			],
		);
		add(
			&mut index,
			"b.nml",
			"Rendering",
			Role::Page,
			&[("Résumé", "The renderer writes HTML, after parsing.")],
		);
		add(
			&mut index,
			"lib.nml",
			"Library",
			Role::Library,
			&[("Parser", "x")],
		);

		let found = |index: &Index, query: &str| -> Vec<(String, String)> {
			(index.search(query, 10, ("[", "]")).unwrap().into_iter())
				.map(|hit| (hit.unit, hit.section.title))
				.collect()
		};
		// A word of the page's title, then a prefix of a word of the text.
		assert_eq!(
			found(&index, "parsing"),
			[
				("a.nml".into(), "".into()),
				("a.nml".into(), "Grammar".into()),
				("b.nml".into(), "Résumé".into())
			]
		);
		assert_eq!(found(&index, "runt"), [("a.nml".into(), "Grammar".into())]);
		// Every word must match; diacritics and case do not count; FTS5's syntax is text.
		assert_eq!(
			found(&index, "RESUME html"),
			[("b.nml".into(), "Résumé".into())]
		);
		assert!(found(&index, "resume grammar").is_empty());
		assert_eq!(found(&index, "\"rules\" (built*").len(), 1);
		assert!(found(&index, "rules OR parser").is_empty());
		assert!(found(&index, " - ").is_empty());

		let hit = &index.search("runtime", 10, ("[", "]")).unwrap()[0];
		assert_eq!(hit.snippet, "Rules are built at [runtime].");
		assert_eq!(hit.unit_title, "Parsing");
		assert_eq!(hit.section.anchor.as_deref(), Some("grammar"));
		assert_eq!(hit.section.line, 1);
		assert_eq!(
			index
				.sections(index.unit("a.nml").unwrap().unwrap().id)
				.unwrap()
				.len(),
			2
		);

		// Committing again replaces the sections; removing the page removes them.
		add(
			&mut index,
			"a.nml",
			"Parsing",
			Role::Page,
			&[("", "Nothing else.")],
		);
		assert!(found(&index, "runtime").is_empty());
		index.remove("b.nml").unwrap();
		assert!(found(&index, "html").is_empty());
		assert_eq!(found(&index, "nothing"), [("a.nml".into(), "".into())]);
	}
}
