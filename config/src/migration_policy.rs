use std::env::VarError;

/// Compatible retains support for additional edition migrations. Strict mode
/// requires every applied version to exist in this binary's migration set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationPolicy {
    Compatible,
    Strict,
}

impl MigrationPolicy {
    pub fn from_env(value: Result<String, VarError>) -> anyhow::Result<Self> {
        match value {
            Err(VarError::NotPresent) => Ok(Self::Compatible),
            Ok(value) if value == "compatible" => Ok(Self::Compatible),
            Ok(value) if value == "strict" => Ok(Self::Strict),
            _ => anyhow::bail!("DATABASE_MIGRATION_POLICY must be compatible or strict"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absence_preserves_edition_compatibility() {
        assert_eq!(
            MigrationPolicy::from_env(Err(VarError::NotPresent)).unwrap(),
            MigrationPolicy::Compatible
        );
        assert_eq!(
            MigrationPolicy::from_env(Ok("compatible".into())).unwrap(),
            MigrationPolicy::Compatible
        );
        assert_eq!(
            MigrationPolicy::from_env(Ok("strict".into())).unwrap(),
            MigrationPolicy::Strict
        );
    }

    #[test]
    fn invalid_values_never_select_compatible() {
        for value in ["", "STRICT", " strict", "false", "other"] {
            assert!(MigrationPolicy::from_env(Ok(value.into())).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn invalid_encoding_is_refused() {
        use std::os::unix::ffi::OsStringExt;
        assert!(
            MigrationPolicy::from_env(Err(VarError::NotUnicode(std::ffi::OsString::from_vec(
                vec![0xff]
            ))))
            .is_err()
        );
    }
}
