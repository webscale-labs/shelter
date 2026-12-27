//! A release names a tag of its project, `UNIQUE (project_id, tag)`. A draft keeps the revision
//! as typed (`revision`, such as `trunk()`) and has no commit yet; publishing resolves it, tags
//! the commit, and records the commit and its source archive, after which only the pin of the
//! wiki can change ([`crate::server::releases`], [`super::release_subproject_pin`]).

use sea_orm::entity::prelude::*;

use crate::server::enums::ReleaseState;
use crate::server::typeid::{ProjectId, ReleaseId, UserId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "releases")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: ReleaseId,
    #[sea_orm(unique_key = "release_project_tag", indexed)]
    pub project_id: ProjectId,
    /// The tag name, without `refs/tags/`.
    #[sea_orm(unique_key = "release_project_tag")]
    pub tag: String,
    pub title: String,
    /// Markdown.
    pub notes: String,
    /// The revision as typed in the form; published releases keep the one they resolved.
    pub revision: String,
    pub state: ReleaseState,
    /// Lower-case hex; set when published.
    pub commit_id: Option<String>,
    /// jj's reverse hex; set when published.
    pub change_id: Option<String>,
    /// The asset ID of the source archive (the SHA-256 of its bytes, hex); set when published.
    pub archive_sha256: Option<String>,
    pub archive_size: Option<i64>,
    /// The package selection of a draft: `[{ "attr", "system" }]`; `None` is source-only.
    pub packages: Option<Json>,
    /// The artifact manifest pinned at publish: the selected builds at the release's exact
    /// commit. It never changes, so a moving tag or revision can't attach a different build.
    pub artifacts: Option<Json>,
    /// The SBOMs written at publish, or why there are none
    /// ([`ReleaseSboms`](crate::server::release_sbom::ReleaseSboms)); `None` without artifacts.
    pub sboms: Option<Json>,
    /// The wiki version a draft chose
    /// ([`WikiVersion`](crate::server::release_pins::WikiVersion)); `None` is the bookmark with
    /// the tag's name. A published release has a pin instead.
    pub wiki: Option<Json>,
    /// The commit's root directory has a `flake.nix`; set when published.
    #[sea_orm(default_value = false)]
    pub has_flake: bool,
    /// Who saved the draft last, or published the release.
    #[sea_orm(indexed)]
    pub author_id: Option<UserId>,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
    pub published_at: Option<DateTimeUtc>,
    #[sea_orm(belongs_to, from = "project_id", to = "id", on_delete = "Cascade")]
    pub project: BelongsTo<super::project::Entity>,
    #[sea_orm(belongs_to, from = "author_id", to = "id", on_delete = "SetNull")]
    pub author: BelongsTo<Option<super::user::Entity>>,
}

impl ActiveModelBehavior for ActiveModel {}
