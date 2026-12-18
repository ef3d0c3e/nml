//! Workspace configuration (`nml.toml`), file scanning, module resolution and the SQLite index.

mod config;
mod index;
mod runs;
mod scan;
pub mod wiki;

pub use config::CONFIG_FILE;
pub use config::Config;
pub use config::GrammalecteConfig;
pub use config::HtmlConfig;
pub use config::Module;
pub use config::SPELL_CHECKERS;
pub use config::SpellChecker;
pub use config::SpellConfig;
pub use index::FileState;
pub use index::Index;
pub use index::IndexError;
pub use index::Role;
pub use index::SCHEMA_VERSION;
pub use index::StoredSlot;
pub use index::StoredTask;
pub use index::StoredTemplate;
pub use index::StoredUnit;
pub use index::StoredUse;
pub use index::SymbolChange;
pub use index::SymbolChangeKind;
pub use index::TaskRecord;
pub use index::UnitRecord;
pub use runs::RunCache;
pub use runs::Stream;
pub use runs::runs_dir;
pub use scan::Change;
pub use scan::Scan;
pub use scan::ScanError;
pub use scan::ScannedFile;
pub use scan::hash;
pub use scan::scan;
