//! `packages.source_host`: whether a git package's repository is on the local
//! network, which decides whether its builds may reach that network. Null
//! until the server decides, at the package's next version check.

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
                    .add_column(ColumnDef::new(Alias::new("source_host")).text().null())
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("packages"))
                    .drop_column(Alias::new("source_host"))
                    .to_owned(),
            )
            .await
    }
}
