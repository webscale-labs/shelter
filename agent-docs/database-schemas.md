# Shelter SeaORM Database Schemas

Shelter models its forge domain (users, projects, collaborators, work items, issues, issue templates/forms, labels, comments, and change proposals) using 17 SeaORM 2.0 (`#[sea_orm::model]`) entities under `src/server/entities/*.rs`.

## Architecture

- **Pool sharing (`src/server/db.rs`)**: `Storage::open` (`src/server/storage.rs`) initializes SQLite (`WAL` mode and `PRAGMA foreign_keys = ON`) for VCS metadata (`shelter_*`) and Treat Assets (`treat_assets_*`). `db::connect_sqlite` wraps that same `SqlitePool` via `SqlxSqliteConnector::from_sqlx_sqlite_pool` into a `sea_orm::DatabaseConnection` stored on `AppState::db`.
- **PostgreSQL readiness**: `Cargo.toml` enables both `sqlx-sqlite` and `sqlx-postgres` on `sea-orm`, plus `with-chrono`, `with-json`, `macros`, `entity-registry`, and `schema-sync`. Active enums use `db_type = "String(StringLen::None)"` so schema synchronization works identically on SQLite and Postgres without Postgres-only `CREATE TYPE` migrations.
- **Startup synchronization (`db::sync_schema`)**: Server startup (`src/main.rs`) and tests (`TestStore::state` in `src/tests/mod.rs`) call `db::sync_schema(&db)`, which registers all 17 entities explicitly on `db.get_schema_builder()` and runs `.sync(db)` in topological foreign-key order without touching `shelter_*` or `treat_assets_*` tables. Because `sync()` only creates missing tables/columns/indexes/foreign keys non-destructively, destructive schema changes later should use explicit SeaORM migrations.
- **`treat-build` module rule**: Never create `src/server/entities/mod.rs` or `src/server/entities.rs`. `treat::modules!()` automatically generates `pub mod entities { ... }` from every `.rs` file in `src/server/entities/`.

## Supporting Conventions

### Typed Jetify TypeIDs (`src/server/typeid.rs`, `src/lib/typeid.ts`)

Single-column entity primary keys store canonical Jetify TypeID v0.3.0 strings (`<prefix>_<26-char Crockford base32>`, backed by UUIDv7) directly in the database via `#[derive(DeriveValueType)]` and `#[sea_orm(value_type = "String")]`, with manual `TryFromU64` implementations so they satisfy `PrimaryKeyTrait::ValueType`. `src/lib/typeid.ts` provides matching TypeScript encoding/decoding for the same 11 prefixes (`user`, `project`, `project_collaborator`, `work_item`, `issue`, `label`, `proposal`, `proposal_review`, `thread_comment`, `thread_comment_revision`, `issue_type`).

### Native Enums (`src/server/enums.rs`)

All 6 domain enums (`ProjectRole`, `WorkItemKind`, `IssueState`, `ProposalState`, `ProposalReviewState`, `FormFieldType`) derive both `#[treat::schema(rename_all = "snake_case")]` (exporting TypeScript union types in `$/enums`) and SeaORM `EnumIter` + `DeriveActiveEnum` (`rs_type = "String", db_type = "String(StringLen::None)", rename_all = "snake_case"`).

### Nullable JSON (`Option<Json>`)

Optional structured JSON payloads use `Option<sea_orm::entity::prelude::Json>` directly (`Issue.form_values` and `IssueTypeFormField.options`).

### Scoped Work-Item Numbering & Project Reconciliation

- `db::next_work_item_scoped_id` allocates the next sequential `#N` per `project_id` inside a transaction when inserting a `WorkItem`, backed by `UNIQUE (project_id, scoped_id)`.
- `src/server/projects.rs` mirrors creates, pushes, edits, moves, deletes, and startup reconciliation from VCS storage (`Registry` / `Storage`) into the SeaORM `projects` table. `ProjectSummary` + `all_projects` (`#[treat::rpc]`) expose project metadata to the React frontend (`src/routes/page.tsx`, `src/components/project-list.tsx`). Edits and startup reconciliation update `name` only when `path` changed or `name` is empty, while preserving `owner_id`, custom `name`, and `trunk_merge_*`.

## Entity Inventory (17 Tables)

| Table | Module (`src/server/entities/`) | Primary Key | Constraints / Indexes | Foreign Keys & `ON DELETE` | Relations (`#[sea_orm::model]`) |
|---|---|---|---|---|---|
| `users` | `user.rs` | `id: UserId` | `UNIQUE(username)`, `UNIQUE(email)` | — | `has_many`: `projects`, `collaborations`, `issues`, `proposals`, `proposal_reviews`, `thread_comments`, `issue_upvotes`, `issue_assignees` |
| `projects` | `project.rs` | `id: ProjectId` | `UNIQUE(path)`, `INDEX(owner_id)` | `owner_id -> users.id` (`SetNull`) | `belongs_to`: `owner`; `has_many`: `collaborators`, `work_items`, `labels`, `issue_types` |
| `project_collaborators` | `project_collaborator.rs` | `id: ProjectCollaboratorId` | `UNIQUE(project_id, user_id)`, `INDEX(project_id)`, `INDEX(user_id)` | `project_id -> projects.id` (`Cascade`), `user_id -> users.id` (`Cascade`) | `belongs_to`: `project`, `user` |
| `work_items` | `work_item.rs` | `id: WorkItemId` | `UNIQUE(project_id, scoped_id)`, `INDEX(project_id)` | `project_id -> projects.id` (`Cascade`) | `belongs_to`: `project`; `has_one`: `issue`, `proposal`; `has_many`: `comments`, `labels` (`via = "work_item_label"`) |
| `labels` | `label.rs` | `id: LabelId` | `UNIQUE(project_id, name)`, `INDEX(project_id)` | `project_id -> projects.id` (`Cascade`) | `belongs_to`: `project`; `has_many`: `work_items` (`via = "work_item_label"`), `issue_types` (`via = "issue_type_label"`) |
| `work_item_labels` | `work_item_label.rs` | **Composite**: `(work_item_id, label_id)` | Composite PK index | `work_item_id -> work_items.id` (`Cascade`), `label_id -> labels.id` (`Cascade`) | `belongs_to`: `work_item`, `label` |
| `thread_comments` | `thread_comment.rs` | `id: ThreadCommentId` | `INDEX(work_item_id)`, `INDEX(author_id)` | `work_item_id -> work_items.id` (`Cascade`), `author_id -> users.id` (`Cascade`) | `belongs_to`: `work_item`, `author`; `has_many`: `revisions` |
| `thread_comment_revisions` | `thread_comment_revision.rs` | `id: ThreadCommentRevisionId` | `INDEX(thread_comment_id)` | `thread_comment_id -> thread_comments.id` (`Cascade`) | `belongs_to`: `thread_comment` |
| `issue_types` | `issue_type.rs` | `id: IssueTypeId` | `UNIQUE(project_id, name)`, `INDEX(project_id)` | `project_id -> projects.id` (`Cascade`) | `belongs_to`: `project`; `has_many`: `form_fields`, `labels` (`via = "issue_type_label"`), `issues` |
| `issue_type_labels` | `issue_type_label.rs` | **Composite**: `(issue_type_id, label_id)` | Composite PK index | `issue_type_id -> issue_types.id` (`Cascade`), `label_id -> labels.id` (`Cascade`) | `belongs_to`: `issue_type`, `label` |
| `issue_type_form_fields` | `issue_type_form_field.rs` | **Composite**: `(issue_type_id, order)` | Composite PK index; `field_type` mapped to column `"type"`; `options: Option<Json>` | `issue_type_id -> issue_types.id` (`Cascade`) | `belongs_to`: `issue_type` |
| `issues` | `issue.rs` | `id: IssueId` | `UNIQUE(work_item_id)`, `INDEX(author_id)`, `INDEX(issue_type_id)`; `form_values: Option<Json>` | `work_item_id -> work_items.id` (`Cascade`), `author_id -> users.id` (`Cascade`), `issue_type_id -> issue_types.id` (`SetNull`) | `belongs_to`: `work_item`, `author`, `issue_type`; `has_many`: `upvotes`, `assignees`, `proposals` (`via = "proposal_issue"`) |
| `issue_upvotes` | `issue_upvote.rs` | **Composite**: `(issue_id, user_id)` | Composite PK index | `issue_id -> issues.id` (`Cascade`), `user_id -> users.id` (`Cascade`) | `belongs_to`: `issue`, `user` |
| `issue_assignees` | `issue_assignee.rs` | **Composite**: `(issue_id, user_id)` | Composite PK index | `issue_id -> issues.id` (`Cascade`), `user_id -> users.id` (`Cascade`) | `belongs_to`: `issue`, `user` |
| `proposals` | `proposal.rs` | `id: ProposalId` | `UNIQUE(work_item_id)`, `INDEX(author_id)` | `work_item_id -> work_items.id` (`Cascade`), `author_id -> users.id` (`Cascade`) | `belongs_to`: `work_item`, `author`; `has_many`: `reviews`, `issues` (`via = "proposal_issue"`) |
| `proposal_reviews` | `proposal_review.rs` | `id: ProposalReviewId` | `INDEX(proposal_id)`, `INDEX(user_id)` | `proposal_id -> proposals.id` (`Cascade`), `user_id -> users.id` (`Cascade`) | `belongs_to`: `proposal`, `user` |
| `proposal_issues` | `proposal_issue.rs` | **Composite**: `(proposal_id, issue_id)` | Composite PK index | `proposal_id -> proposals.id` (`Cascade`), `issue_id -> issues.id` (`Cascade`) | `belongs_to`: `proposal`, `issue` |

## Treat-Live Workarounds Removed

All workarounds introduced for Treat Live's earlier table subset have been discarded in the move to SeaORM:

1. **Unified `users` table**: Removed the `User` / `UserPrivate` vertical split; `email` lives directly on `users` with a database `UNIQUE` constraint.
2. **Real composite primary keys**: `work_item_labels`, `issue_type_labels`, `issue_type_form_fields`, `issue_upvotes`, `issue_assignees`, and `proposal_issues` use composite primary keys instead of surrogate `id` columns and manual validator uniqueness queries.
3. **Normalized relations**: Removed denormalized `project_id` scope columns and mirrored `scoped_id` columns on `Issue` and `Proposal`; queries traverse SQL foreign keys / SeaORM relations.
4. **Native TypeID string columns**: TypeIDs (`user_...`, `project_...`, etc.) are stored directly via validated `DeriveValueType` newtypes instead of raw `Uuid` columns converted only at API boundaries.
5. **Native enums & nullable JSON**: Database columns use `DeriveActiveEnum` and `Option<Json>` rather than raw `String` columns and `Value::Null` sentinels.
6. **Real SQL integrity constraints**: Database-level `FOREIGN KEY` (`ON DELETE CASCADE` / `ON DELETE SET NULL`) and `UNIQUE` / `unique_key` constraints replace hand-written uniqueness checks, and `live/schemas` + `live/migrations` snapshot files are removed.
