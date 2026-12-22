//! The version of a subproject that a published release shows ([`crate::server::release_pins`]):
//! either a `bookmark` of the subproject, or a fixed change as `change_id` with `commit_id`. A
//! release has at most one pin for each subproject.

use sea_orm::entity::prelude::*;

use crate::server::typeid::{ProjectId, ReleaseId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "release_subproject_pins")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub release_id: ReleaseId,
    #[sea_orm(primary_key, auto_increment = false, indexed)]
    pub subproject_id: ProjectId,
    /// The bookmark whose current target the release shows.
    pub bookmark: Option<String>,
    /// jj's reverse hex: the change that was pinned.
    pub change_id: Option<String>,
    /// Lower-case hex: the commit that the change had then, which the release shows.
    pub commit_id: Option<String>,
    #[sea_orm(belongs_to, from = "release_id", to = "id", on_delete = "Cascade")]
    pub release: BelongsTo<super::release::Entity>,
    #[sea_orm(belongs_to, from = "subproject_id", to = "id", on_delete = "Cascade")]
    pub subproject: BelongsTo<super::project::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
