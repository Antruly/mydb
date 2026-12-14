//! Opt-in import compatibility for storage engines wodenbase does not
//! implement.
//!
//! Some restore tools emit `ENGINE=MyISAM`. wodenbase has no MyISAM storage,
//! so this switch only lets DDL accept the declaration, store the rows in the
//! native engine, and report the requested name in a warning. It never
//! advertises MyISAM as available and never changes the persisted engine.

use std::sync::atomic::{AtomicBool, Ordering};

/// Installed once from the resolved startup configuration before serving SQL.
static ALLOW_MYISAM_IMPORT: AtomicBool = AtomicBool::new(false);

/// How DDL treats a requested `ENGINE=` name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EngineSupport {
    /// Stored natively and reported under the requested name.
    Native,
    /// Stored natively, reported as InnoDB, with an import warning.
    MyisamImport,
    /// Rejected with `ER_UNKNOWN_STORAGE_ENGINE`.
    Unknown,
}

pub(crate) const MYISAM_IMPORT_WARNING: &str = "ENGINE=MyISAM is accepted for restore compatibility; the table is stored using Wodenbase native storage. MyISAM locking, .MYD/.MYI files, and engine-specific commands are not preserved.";

/// Decide engine support without consulting process state so the rule stays
/// directly testable.
pub(crate) fn engine_support(engine: &str, allow_myisam_import: bool) -> EngineSupport {
    if engine.eq_ignore_ascii_case("wodenbase") || engine.eq_ignore_ascii_case("innodb") {
        EngineSupport::Native
    } else if allow_myisam_import && engine.eq_ignore_ascii_case("myisam") {
        EngineSupport::MyisamImport
    } else {
        EngineSupport::Unknown
    }
}

/// Enable restore-only `ENGINE=MyISAM` compatibility for this process.
pub fn set_allow_myisam_import(enabled: bool) {
    ALLOW_MYISAM_IMPORT.store(enabled, Ordering::Relaxed);
}

/// Whether DDL may accept `ENGINE=MyISAM` for restore compatibility.
pub fn allow_myisam_import() -> bool {
    #[cfg(test)]
    if let Some(overridden) = TEST_ALLOW_MYISAM_IMPORT.with(std::cell::Cell::get) {
        return overridden;
    }
    ALLOW_MYISAM_IMPORT.load(Ordering::Relaxed)
}

#[cfg(test)]
thread_local! {
    static TEST_ALLOW_MYISAM_IMPORT: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
}

/// Scoped, thread-local test override. Avoids racing unrelated tests that
/// still expect the disabled default while exercising the enabled DDL path.
#[cfg(test)]
pub(crate) struct AllowMyisamImportScope(Option<bool>);

#[cfg(test)]
impl Drop for AllowMyisamImportScope {
    fn drop(&mut self) {
        TEST_ALLOW_MYISAM_IMPORT.with(|slot| slot.set(self.0));
    }
}

#[cfg(test)]
pub(crate) fn with_allow_myisam_import_for_test(enabled: bool) -> AllowMyisamImportScope {
    let previous = TEST_ALLOW_MYISAM_IMPORT.with(|slot| slot.replace(Some(enabled)));
    AllowMyisamImportScope(previous)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_support_depends_on_the_import_switch() {
        for native in ["wodenbase", "InnoDB", "INNODB"] {
            assert_eq!(engine_support(native, false), EngineSupport::Native);
            assert_eq!(engine_support(native, true), EngineSupport::Native);
        }
        assert_eq!(engine_support("MyISAM", false), EngineSupport::Unknown);
        assert_eq!(engine_support("myisam", true), EngineSupport::MyisamImport);
        assert_eq!(
            engine_support("unknown_engine_xyz", true),
            EngineSupport::Unknown
        );
    }
}
