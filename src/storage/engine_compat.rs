//! MySQL storage-engine declarations accepted by the native engine.
//!
//! MyISAM is an import spelling, not an implementation of MyISAM storage.
//! Its metadata is normalized to InnoDB and DDL emits a conversion warning.

/// How DDL treats a requested `ENGINE=` name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EngineSupport {
    Native,
    MyisamImport,
    Unknown,
}

pub(crate) const MYISAM_IMPORT_WARNING: &str = "ENGINE=MyISAM is converted to Wodenbase native transactional storage and reported as InnoDB. MyISAM nontransactional behavior, table locking, .MYD/.MYI files, and engine-specific commands are not preserved; native rollback and foreign-key rules apply.";

pub(crate) fn engine_support(engine: &str) -> EngineSupport {
    if engine.eq_ignore_ascii_case("wodenbase") || engine.eq_ignore_ascii_case("innodb") {
        EngineSupport::Native
    } else if engine.eq_ignore_ascii_case("myisam") {
        EngineSupport::MyisamImport
    } else {
        EngineSupport::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_support_accepts_myisam_as_a_native_conversion() {
        for native in ["wodenbase", "InnoDB", "INNODB"] {
            assert_eq!(engine_support(native), EngineSupport::Native);
        }
        for alias in ["MyISAM", "myisam", "MYISAM"] {
            assert_eq!(engine_support(alias), EngineSupport::MyisamImport);
        }
        for unknown in ["MEMORY", "CSV", "ARCHIVE", "unknown_engine_xyz"] {
            assert_eq!(engine_support(unknown), EngineSupport::Unknown);
        }
    }
}
