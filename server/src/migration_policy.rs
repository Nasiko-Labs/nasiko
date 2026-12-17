//! Keep SQLx's locking, transactions, checksum and dirty-version validation.
use nasiko_config::MigrationPolicy;
use sqlx::{
    PgPool,
    migrate::{MigrateError, Migrator},
};

pub async fn run(
    db: &PgPool,
    mut migrator: Migrator,
    policy: MigrationPolicy,
) -> Result<(), MigrateError> {
    migrator
        .set_ignore_missing(policy == MigrationPolicy::Compatible)
        .run(db)
        .await
}
