//! `packages.orphaned_at`: when a dependency-only package stopped being needed,
//! so that it is deleted only once it has stayed unneeded for a grace period.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("packages"))
                    .add_column(
                        ColumnDef::new(Alias::new("orphaned_at"))
                            .big_integer()
                            .null(),
                    )
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("packages"))
                    .drop_column(Alias::new("orphaned_at"))
                    .to_owned(),
            )
            .await
    }
}
