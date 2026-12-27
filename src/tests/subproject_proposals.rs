//! What a project shares with its wiki: the numbers of issues and proposals, the proposal list,
//! links, the pages, and the live stamp. Also that the live stamp tells nothing of other projects.

use std::collections::HashMap;
use std::sync::Arc;

use bytes::Bytes;
use sea_orm::{ActiveModelTrait as _, ActiveValue::Set, ConnectionTrait as _, EntityTrait as _};
use serde_json::{Value, json};
use shelter_proto::pb;
use treat::axum::Router;
use treat::axum::http::{StatusCode, header};
use treat::extract::{Extract, FromTreatRequest};
use treat::form::{ActionError, ActionResult, ValidatedForm};

use super::auth::signed_in_leah;
use super::objects::Objects;
use super::subprojects::create_wiki;
use super::{
    TestStore, TestUser, code as error_of, create_project, project_row, push_pack, rest, send,
    set_owner, update, user_with_token, view,
};
use crate::AppState;
use crate::server::entities::{issue, project, work_item};
use crate::server::enums::{IssueState, ProjectVisibility, ProposalState, WorkItemKind};
use crate::server::issues::{
    CreateIssueForm, EditIssueForm, IssueChange, IssueDetailForm, create_issue, edit_issue,
    issue_detail, update_issue_detail,
};
use crate::server::live::{Live, project_live_stamp};
use crate::server::personal_proposals::{ProposalWorklistTab, personal_proposals};
use crate::server::profiles::{ProfileSection, user_profile};
use crate::server::project::Limits;
use crate::server::projects::{self, find_by_path, project_header};
use crate::server::proposals::dto::{ProposalPage, ProposalRepo};
use crate::server::proposals::service::{self, ProposalFilter, ProposalSort};
use crate::server::proposals::{rows, rpc};
use crate::server::query::statement;
use crate::server::settings_deletion::delete_due;
use crate::server::storage::{ProjectPath, now_millis};
use crate::server::work_item_search::project_palette_matches;

const PARENT: &str = "nea/shelter";
const WIKI: &str = "nea/shelter+wiki";
/// A project without a wiki.
const OTHER: &str = "nea/other";
const BOOKMARKS: u8 = 6;

/// `nea/shelter`, which leah owns, with its wiki, and `nea/other`. Each repository has `main` and
/// the bookmarks `p1`, `p2`, … with one change each, and merges without approvals.
struct Family {
    store: TestStore,
    state: AppState,
    app: Router,
    /// A server admin with a browser session, for the RPCs.
    leah: TestUser,
    context: Arc<treat::RequestContext>,
    /// Signed in, without a role.
    bob: TestUser,
    /// The head of each bookmark `pN` of each repository, which has commits of its own.
    heads: HashMap<&'static str, Vec<Bytes>>,
}

impl Family {
    async fn new() -> Self {
        let store = TestStore::new().await;
        let (state, leah, context) = signed_in_leah(&store).await;
        let app = super::router(state.clone());
        let leah = user_with_token(&state, &leah.username, true).await;
        let bob = user_with_token(&state, "bob", false).await;
        create_project(&app, PARENT).await;
        create_project(&app, OTHER).await;
        create_wiki(&state, PARENT).await;
        for path in [PARENT, OTHER] {
            set_owner(&state, path, &leah).await;
            let mut row = project_row(&state, path).await;
            row.trunk_merge_approvals_required = Set(0);
            row.visibility = Set(ProjectVisibility::Members);
            row.update(&state.db).await.unwrap();
        }
        let mut heads: HashMap<&'static str, Vec<Bytes>> = HashMap::new();
        for path in [PARENT, WIKI, OTHER] {
            let mut objects = Objects::new();
            let trunk = objects.commit_files(1, &[], path, &[("a.txt", "a\n")]);
            let mut updates = vec![update("main", None, Some(&trunk))];
            for n in 1..=BOOKMARKS {
                let file = format!("p{n}.txt");
                let files = [("a.txt", "a\n"), (file.as_str(), "p\n")];
                let head = objects.commit_files(10 + n, &[&trunk], "p", &files);
                updates.push(update(&format!("p{n}"), None, Some(&head)));
                heads.entry(path).or_default().push(head);
            }
            push_pack(&app, path, objects.finish(), updates).await;
        }
        Self {
            store,
            state,
            app,
            leah,
            context,
            bob,
            heads,
        }
    }

    async fn viewer<T>(&self) -> Extract<T>
    where
        T: FromTreatRequest<AppState, Rejection = treat::Error>,
    {
        super::guard(&self.context, &self.state).await
    }

    async fn at(
        &self,
        path: &str,
        caller: &TestUser,
        method: &str,
        resource: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let reply = rest(&self.app, caller, method, path, resource, &[], body).await;
        (reply.status, reply.json())
    }

    /// Opens a proposal from `source` in the repository at `path`; gives its number.
    async fn propose(&self, path: &str, author: &TestUser, title: &str, source: Value) -> i64 {
        let body = json!({ "title": title, "source": source });
        let (status, detail) = self.at(path, author, "POST", "proposals", Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{detail}");
        detail["proposal"]["number"].as_i64().unwrap()
    }

    /// Opens a proposal from the bookmark `pN` with the title `title`.
    async fn open(&self, path: &str, author: &TestUser, n: u8, title: &str) -> i64 {
        let source = json!({ "bookmark": format!("p{n}") });
        self.propose(path, author, title, source).await
    }

    /// Opens an anonymous proposal with the change of the bookmark `pN`.
    async fn open_anonymous(&self, path: &str, author: &TestUser, n: u8) -> i64 {
        let head = hex::encode(&self.heads[path][usize::from(n) - 1]);
        let source = json!({ "anonymous": { "head_commit_id": head } });
        self.propose(path, author, "anonymous", source).await
    }

    /// Creates an issue as leah through the web's form.
    async fn issue(&self, path: &str) -> ActionResult<()> {
        self.titled_issue(path, "How?").await
    }

    /// [`Self::issue`] with the title `title`.
    async fn titled_issue(&self, path: &str, title: &str) -> ActionResult<()> {
        let form = CreateIssueForm {
            path: path.into(),
            template: "question".into(),
            title: title.into(),
            body: String::new(),
            answers: Vec::new(),
        };
        let form = ValidatedForm::validate(form, &self.state, &self.context).await;
        create_issue(&self.state, self.viewer().await, form.unwrap()).await
    }

    /// [`Self::issue`] in the parent; gives its number, from the page it leads to.
    async fn parent_issue(&self) -> i64 {
        let Err(ActionError::Error(redirect)) = self.issue(PARENT).await else {
            panic!("no redirect to the new issue");
        };
        let number = redirect
            .location()
            .unwrap()
            .strip_prefix("/nea/shelter/issues/");
        number.unwrap().parse().unwrap()
    }

    /// Merges proposal `#number` of the repository at `path` as leah.
    async fn merge(&self, path: &str, number: i64) {
        let resource = format!("proposals/{number}");
        let (_, detail) = self.at(path, &self.leah, "GET", &resource, None).await;
        let body = json!({ "head_commit_id": detail["proposal"]["head_commit_id"] });
        let resource = format!("proposals/{number}/merge");
        let (status, body) = self
            .at(path, &self.leah, "POST", &resource, Some(body))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    async fn list(&self, path: &str, filter: ProposalFilter) -> ProposalPage {
        let path = ProjectPath::parse(path).unwrap();
        service::list(&self.state, &self.leah, &path, filter)
            .await
            .unwrap()
    }

    /// Every number of the parent and the wiki, in ascending order.
    async fn numbers(&self) -> Vec<i32> {
        let mut numbers = Vec::new();
        for path in [PARENT, WIKI] {
            let project = find_by_path(&self.state.db, path).await.unwrap().unwrap();
            let items = work_item::Entity::find().all(&self.state.db).await.unwrap();
            let items = items
                .into_iter()
                .filter(|item| item.project_id == project.id);
            numbers.extend(items.map(|item| item.scoped_id));
        }
        numbers.sort_unstable();
        numbers
    }

    async fn locate(&self, path: &str, number: i32) -> Result<String, &'static str> {
        rpc::locate_proposal(&self.state, self.viewer().await, path.into(), number)
            .await
            .map_err(|err| err.code)
    }
}

fn numbers(page: &ProposalPage) -> Vec<i64> {
    page.proposals
        .iter()
        .map(|proposal| proposal.number)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_creations_never_share_a_number() {
    let f = Family::new().await;
    let rounds = futures::future::join_all((1..=4).map(|n| {
        let f = &f;
        async move {
            let created = tokio::join!(
                f.parent_issue(),
                f.open(PARENT, &f.bob, n, "code"),
                f.open(WIKI, &f.bob, n, "docs"),
                f.open_anonymous(PARENT, &f.bob, n),
                f.open_anonymous(WIKI, &f.bob, n),
            );
            let (issue, code, docs, anonymous_code, anonymous_docs) = created;
            (
                [issue, code, docs, anonymous_code, anonymous_docs],
                [anonymous_code, anonymous_docs],
            )
        }
    }))
    .await;
    let mut answered: Vec<i64> = rounds.iter().flat_map(|(all, _)| *all).collect();
    answered.sort_unstable();
    assert_eq!(answered, (1..=20).collect::<Vec<_>>());
    assert_eq!(f.numbers().await, (1..=20).collect::<Vec<_>>());

    // Each anonymous proposal has its number's ref, in its own repository alone.
    for (at, path) in [PARENT, WIKI].into_iter().enumerate() {
        let expected: Vec<i64> = rounds.iter().map(|(_, anonymous)| anonymous[at]).collect();
        let refs = view(&f.app, path).await;
        assert_eq!(refs.proposals.len(), expected.len());
        for n in expected {
            let name = format!("pr-{n}");
            let found = rows::view_target(&refs, pb::RefKind::Proposal, &name);
            assert!(found.is_some(), "{path} {name}");
        }
    }

    // A deleted item keeps its number, also when it had the family's highest one.
    let last = f.open(WIKI, &f.bob, 5, "docs").await;
    let wiki = find_by_path(&f.state.db, WIKI).await.unwrap().unwrap();
    let number = i32::try_from(last).unwrap();
    let row = rows::by_number(&f.state.db, &wiki.id, number)
        .await
        .unwrap()
        .unwrap();
    rows::delete(&f.state.db, &row.proposal).await.unwrap();
    assert_eq!(f.parent_issue().await, last + 1);
}

#[tokio::test]
async fn a_wiki_has_no_issues_of_its_own() {
    let f = Family::new().await;
    let Err(ActionError::Error(refused)) = f.issue(WIKI).await else {
        panic!("the wiki took an issue");
    };
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    assert!(
        refused.to_string().contains("Open one in nea/shelter."),
        "{refused}"
    );
    assert_eq!(f.numbers().await, Vec::<i32>::new());
}

#[tokio::test]
async fn an_old_database_gives_the_wiki_the_sequence_of_its_parent() {
    let f = Family::new().await;
    for n in [1, 2] {
        f.open(PARENT, &f.bob, n, "code").await;
    }
    for n in [1, 2] {
        f.open(WIKI, &f.bob, n, "docs").await;
    }
    // As an earlier server left it: the wiki counts for itself. It has #2, which the parent has
    // too, and #5, and gave out numbers up to #7. The parent's sequence stands at #2.
    let project = async |path: &str| find_by_path(&f.state.db, path).await.unwrap().unwrap().id;
    let (parent, wiki) = (project(PARENT).await, project(WIKI).await);
    for (from, to) in [(3, 2), (4, 5)] {
        let sql = "UPDATE work_items SET scoped_id = ? WHERE project_id = ? AND scoped_id = ?";
        let values = [to.into(), wiki.as_str().into(), from.into()];
        f.state
            .db
            .execute_raw(statement(sql, values))
            .await
            .unwrap();
    }
    for (id, last) in [(&parent, 2), (&wiki, 7)] {
        let sql = "INSERT OR REPLACE INTO work_item_numbers (project_id, last_id) VALUES (?, ?)";
        let values = [id.as_str().into(), last.into()];
        f.state
            .db
            .execute_raw(statement(sql, values))
            .await
            .unwrap();
    }

    let sequences = async |state: &AppState| -> Vec<(String, i64)> {
        let sql = "SELECT p.path, n.last_id FROM work_item_numbers n
             JOIN projects p ON p.id = n.project_id ORDER BY p.path";
        let rows = state.db.query_all_raw(statement(sql, [])).await.unwrap();
        rows.iter()
            .map(|row| {
                (
                    row.try_get("", "path").unwrap(),
                    row.try_get("", "last_id").unwrap(),
                )
            })
            .collect()
    };
    // A second start finds nothing left to do.
    for start in 1..=2 {
        let state = f.store.state(Limits::default()).await;
        assert_eq!(
            sequences(&state).await,
            [(PARENT.to_owned(), 8)],
            "start {start}"
        );
        // The parent keeps #2, and the wiki's gets a number that nobody had.
        assert_eq!(f.numbers().await, [1, 2, 5, 8], "start {start}");
    }
    for (number, path) in [(1, PARENT), (2, PARENT), (5, WIKI), (8, WIKI)] {
        assert_eq!(
            f.locate(PARENT, number).await.as_deref(),
            Ok(path),
            "#{number}"
        );
    }
    assert_eq!(f.open(WIKI, &f.bob, 3, "docs").await, 9);
    assert_eq!(f.parent_issue().await, 10);
}

#[tokio::test]
async fn a_wiki_proposal_closes_an_issue_of_the_parent() {
    let f = Family::new().await;
    let issue = f.parent_issue().await;
    let code = f.open(PARENT, &f.bob, 1, "code").await;
    let docs = f.open(WIKI, &f.bob, 1, "docs").await;
    let resource = format!("proposals/{docs}");

    // `#N` of a proposal is no issue, wherever it is.
    for number in [code, docs, 99] {
        let body = Some(json!({ "closes": [number] }));
        let (status, body) = f.at(WIKI, &f.bob, "PATCH", &resource, body).await;
        assert_eq!(
            (status, error_of(&body)),
            (StatusCode::BAD_REQUEST, "issue_not_found")
        );
    }
    let body = Some(json!({ "closes": [issue] }));
    let (status, detail) = f.at(WIKI, &f.bob, "PATCH", &resource, body).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(
        detail["issues"],
        json!([{ "number": issue, "title": "How?", "state": "open" }])
    );

    // The issue's page shows the wiki's proposal, and can unlink and link it.
    let shown = async || {
        let number = i32::try_from(issue).unwrap();
        let detail = issue_detail(&f.state, f.viewer().await, PARENT.into(), number, None).await;
        detail.unwrap().unwrap()
    };
    let linked = async || {
        let proposals = shown().await.proposals.into_iter();
        let mut linked: Vec<_> = proposals
            .map(|proposal| (i64::from(proposal.number), proposal.linked))
            .collect();
        linked.sort_unstable();
        linked
    };
    assert_eq!(linked().await, [(code, false), (docs, true)]);
    for enabled in [false, true] {
        let form = IssueDetailForm {
            path: PARENT.into(),
            number: i32::try_from(issue).unwrap(),
            kind: IssueChange::Proposal,
            target: format!("#{docs}"),
            enabled,
        };
        let form = ValidatedForm::validate(form, &f.state, &f.context)
            .await
            .unwrap();
        update_issue_detail(&f.state, f.viewer().await, form)
            .await
            .unwrap();
        assert_eq!(linked().await, [(code, false), (docs, enabled)]);
    }

    let before = f.state.live.stamp(PARENT);
    f.merge(WIKI, docs).await;
    assert_eq!(shown().await.state, IssueState::Closed);
    assert!(
        f.state.live.stamp(PARENT) > before,
        "the issue's open page refreshes"
    );
}

#[tokio::test]
async fn the_list_mixes_the_repositories_and_keeps_its_pages_full() {
    let f = Family::new().await;
    let leah = &f.leah;
    // In the order of their numbers, 1 to 9. A wiki never requires checks.
    let mut row = project_row(&f.state, PARENT).await;
    row.trunk_merge_checks_pass = Set(true);
    row.update(&f.state.db).await.unwrap();
    for (path, author, n, title) in [
        (PARENT, leah, 1, "alpha code"),
        (WIKI, &f.bob, 1, "alpha docs alpha"),
        (PARENT, leah, 2, "beta code"),
        (WIKI, &f.bob, 2, "beta docs"),
        (WIKI, leah, 3, "gamma docs"),
        (PARENT, leah, 3, "gamma code"),
        (WIKI, &f.bob, 4, "delta docs"),
        (WIKI, &f.bob, 5, "merged docs"),
        (WIKI, &f.bob, 6, "closed docs"),
    ] {
        f.open(path, author, n, title).await;
    }
    f.merge(WIKI, 8).await;
    // One of each repository waits for one of the other.
    for (path, from, to) in [(PARENT, 3, "#7"), (WIKI, 5, "#1")] {
        let body = Some(json!({ "to": to, "kind": "depends_on" }));
        let (status, links) = f
            .at(path, leah, "POST", &format!("proposals/{from}/links"), body)
            .await;
        assert_eq!(status, StatusCode::CREATED, "{links}");
    }
    let close = Some(json!({ "state": "closed" }));
    let (status, _) = f.at(WIKI, leah, "PATCH", "proposals/9", close).await;
    assert_eq!(status, StatusCode::OK);

    let open = ProposalFilter {
        state: Some(ProposalState::Open),
        sort: ProposalSort::Oldest,
        ..Default::default()
    };
    // Every page but the last one is full, and together they are the whole list.
    let paged = async |filter: ProposalFilter, limit: u64| {
        let mut found = Vec::new();
        loop {
            let filter = ProposalFilter {
                offset: found.len() as u64,
                limit: Some(limit),
                ..filter.clone()
            };
            let page = f.list(PARENT, filter).await;
            assert!(
                page.proposals.len() == limit as usize || !page.more,
                "{found:?}"
            );
            found.extend(numbers(&page));
            if !page.more {
                return found;
            }
        }
    };
    let (code, wiki) = (Some(ProposalRepo::Code), Some(ProposalRepo::Wiki));
    for limit in [1, 2, 3, 50] {
        for (repo, ready_only, expected) in [
            (None, false, &[1, 2, 3, 4, 5, 6, 7][..]),
            (code, false, &[1, 3, 6]),
            (wiki, false, &[2, 4, 5, 7]),
            (None, true, &[1, 2, 4, 6, 7]),
            (code, true, &[1, 6]),
            (wiki, true, &[2, 4, 7]),
        ] {
            let filter = ProposalFilter {
                repo,
                ready_only,
                ..open.clone()
            };
            assert_eq!(
                paged(filter, limit).await,
                expected,
                "{repo:?} {ready_only} {limit}"
            );
        }
        let by_bob = ProposalFilter {
            author: Some("bob".into()),
            ..open.clone()
        };
        assert_eq!(paged(by_bob, limit).await, [2, 4, 7]);
        for (search, repo, expected) in [
            ("#4", None, &[4][..]),
            ("#4", code, &[]),
            ("alpha", None, &[1, 2]),
            ("docs", None, &[2, 4, 5, 7]),
            ("docs", code, &[]),
        ] {
            let filter = ProposalFilter {
                repo,
                search: Some(search.into()),
                ..open.clone()
            };
            assert_eq!(paged(filter, limit).await, expected, "{search} {repo:?}");
        }
    }
    // The best match comes first, whichever repository has it.
    let ranked = ProposalFilter {
        search: Some("alpha".into()),
        sort: ProposalSort::Relevance,
        ..open.clone()
    };
    assert_eq!(numbers(&f.list(PARENT, ranked).await), [2, 1]);
    for proposal in f.list(PARENT, open.clone()).await.proposals {
        let docs = [2, 4, 5, 7].contains(&proposal.number);
        let repo = if docs {
            ProposalRepo::Wiki
        } else {
            ProposalRepo::Code
        };
        assert_eq!(
            (proposal.repo, proposal.checks_required),
            (repo, !docs),
            "#{}",
            proposal.number
        );
        // Its stack is that of its own repository.
        assert_eq!(
            (proposal.gate_error, proposal.change_count),
            (None, Some(1))
        );
        let path = if docs { WIKI } else { PARENT };
        let heads = f.heads[path].iter().map(hex::encode).collect::<Vec<_>>();
        assert!(heads.contains(proposal.head_commit_id.as_ref().unwrap()));
    }

    let index = async |path: &str, repo| {
        rpc::proposal_index(&f.state, f.viewer().await, path.into(), repo)
            .await
            .unwrap()
    };
    for (repo, counts, authors) in [
        (None, [7, 0, 1, 1], &[leah.username.as_str(), "bob"][..]),
        (code, [3, 0, 0, 0], &[leah.username.as_str()]),
        (wiki, [4, 0, 1, 1], &[leah.username.as_str(), "bob"]),
    ] {
        let index = index(PARENT, repo).await;
        assert_eq!(index.repos, [ProposalRepo::Code, ProposalRepo::Wiki]);
        let c = index.counts;
        assert_eq!([c.open, c.draft, c.merged, c.closed], counts, "{repo:?}");
        assert_eq!(index.authors, authors, "{repo:?}");
        let merged = index.recently_merged.iter().map(|proposal| proposal.number);
        assert_eq!(
            merged.collect::<Vec<_>>(),
            if repo == code { vec![] } else { vec![8] }
        );
    }
    // The page of a project without a wiki has no filter.
    assert_eq!(index(OTHER, None).await.repos, []);

    // The header, the profile, and the personal list count the wiki's proposals too.
    for path in [PARENT, WIKI] {
        let header = project_header(&f.state, f.viewer().await, path.into())
            .await
            .unwrap();
        let header = header.unwrap();
        assert_eq!(
            (header.path.as_str(), header.open_proposals),
            (PARENT, 7),
            "{path}"
        );
    }
    let profile = user_profile(
        &f.state,
        f.viewer().await,
        leah.username.clone(),
        ProfileSection::Projects,
    );
    let projects = profile.await.unwrap().unwrap().projects;
    let mut counts: Vec<_> = projects
        .iter()
        .map(|row| (&*row.path, row.open_proposals))
        .collect();
    counts.sort_unstable();
    assert_eq!(counts, [(OTHER, 0), (PARENT, 7)]);
    let mine = personal_proposals(&f.state, f.viewer().await, ProposalWorklistTab::Mine, 0);
    let mine = mine.await.unwrap().rows;
    let docs = mine.iter().find(|row| row.number == 5).unwrap();
    assert_eq!(docs.path, WIKI);

    // The palette finds both, by title and by number.
    let palette = async |text: &str| {
        let found = project_palette_matches(&f.state, f.viewer().await, PARENT.into(), text.into());
        let found = found.await.unwrap().into_iter();
        let mut found: Vec<_> = found
            .map(|hit| {
                assert_eq!(hit.kind, WorkItemKind::Proposal);
                hit.number
            })
            .collect();
        found.sort_unstable();
        found
    };
    assert_eq!(palette("gamma").await, [5, 6]);
    assert_eq!(palette("#5").await, [5]);

    // REST lists one repository.
    for (path, expected) in [(PARENT, vec![1, 3, 6]), (WIKI, vec![2, 4, 5, 7, 8, 9])] {
        let (status, page) = f.at(path, &f.bob, "GET", "proposals", None).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let listed = page["proposals"].as_array().unwrap().iter();
        let mut listed: Vec<_> = listed.map(|row| row["number"].as_i64().unwrap()).collect();
        listed.sort_unstable();
        assert_eq!(listed, expected, "{path}");
    }
}

#[tokio::test]
async fn a_proposal_is_found_in_the_repository_that_has_it() {
    let f = Family::new().await;
    let code = f.open(PARENT, &f.bob, 1, "code").await;
    let docs = f.open(WIKI, &f.bob, 1, "docs").await;
    let issue = f.parent_issue().await;
    assert_eq!((code, docs, issue), (1, 2, 3));
    for path in [PARENT, WIKI] {
        assert_eq!(f.locate(path, 1).await.as_deref(), Ok(PARENT));
        assert_eq!(f.locate(path, 2).await.as_deref(), Ok(WIKI));
        // An issue, and a number that nobody has.
        for number in [3, 4] {
            assert_eq!(f.locate(path, number).await, Err("proposal_not_found"));
        }
    }
    assert_eq!(f.locate(OTHER, 1).await, Err("proposal_not_found"));

    // REST answers for one repository, and says which one has the number.
    let missing = async |caller: &TestUser, path: &str, method: &str, resource: &str| {
        let body = (method != "GET").then(|| json!({ "head_commit_id": "ab" }));
        let (status, body) = f.at(path, caller, method, resource, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path} {resource}: {body}");
        (
            error_of(&body).to_owned(),
            body["message"].as_str().unwrap().to_owned(),
        )
    };
    for (method, resource) in [
        ("GET", "proposals/2"),
        ("GET", "proposals/2/links"),
        ("GET", "proposals/2/timeline"),
        ("POST", "proposals/2/merge"),
    ] {
        let (code, message) = missing(&f.bob, PARENT, method, resource).await;
        assert_eq!(code, "proposal_not_found");
        assert_eq!(
            message,
            "proposal #2 is in nea/shelter+wiki, not in nea/shelter"
        );
    }
    let (_, message) = missing(&f.bob, WIKI, "GET", "proposals/1").await;
    assert_eq!(
        message,
        "proposal #1 is in nea/shelter, not in nea/shelter+wiki"
    );
    let (_, message) = missing(&f.bob, PARENT, "GET", "proposals/4").await;
    assert_eq!(message, "proposal #4 not found in nea/shelter");

    // Who can't read the project learns nothing about the wiki.
    let mut row = project_row(&f.state, PARENT).await;
    row.visibility = Set(ProjectVisibility::Private);
    row.update(&f.state.db).await.unwrap();
    for path in [PARENT, WIKI] {
        let hidden = missing(&f.bob, path, "GET", "proposals/2").await;
        let absent = missing(&f.bob, "nea/absent", "GET", "proposals/2").await;
        assert_eq!(hidden.0, "project_not_found");
        assert_eq!(
            hidden.1.replace(path, "{}"),
            absent.1.replace("nea/absent", "{}")
        );
    }
}

#[tokio::test]
async fn a_code_and_a_wiki_proposal_link_and_merge_together() {
    let f = Family::new().await;
    let leah = &f.leah;
    let code = f.open(PARENT, &f.bob, 1, "code").await;
    let docs = f.open(WIKI, &f.bob, 1, "docs").await;
    let link = async |path: &str, number: i64, to: String, kind: &str| {
        let resource = format!("proposals/{number}/links");
        let body = Some(json!({ "to": to, "kind": kind }));
        f.at(path, leah, "POST", &resource, body).await
    };

    // `#N` finds the proposal in the wiki, and so does the parent's path.
    let (status, links) = link(PARENT, code, format!("#{docs}"), "depends_on").await;
    assert_eq!(status, StatusCode::CREATED, "{links}");
    let outgoing = &links["outgoing"][0];
    assert_eq!(
        (&outgoing["path"], &outgoing["number"]),
        (&json!(WIKI), &json!(docs))
    );
    for to in [format!("{PARENT}#{docs}"), format!("{WIKI}#{docs}")] {
        let (status, body) = link(PARENT, code, to, "related").await;
        assert_eq!(
            (status, error_of(&body)),
            (StatusCode::CONFLICT, "link_exists")
        );
    }
    let (status, body) = link(WIKI, docs, format!("#{code}"), "depends_on").await;
    assert_eq!(
        (status, error_of(&body)),
        (StatusCode::CONFLICT, "link_cycle")
    );
    let (_, body) = link(PARENT, code, format!("#{code}"), "related").await;
    assert_eq!(error_of(&body), "self_link");
    let (_, body) = link(PARENT, code, "#99".into(), "related").await;
    assert_eq!(error_of(&body), "proposal_not_found");

    // The timeline and the removal name the same proposal.
    let (_, timeline) = f
        .at(
            PARENT,
            leah,
            "GET",
            &format!("proposals/{code}/timeline"),
            None,
        )
        .await;
    let added = timeline["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["event"]["kind"] == "link_added");
    let payload: Value =
        serde_json::from_str(added.unwrap()["event"]["payload"].as_str().unwrap()).unwrap();
    assert_eq!(payload["path"], WIKI);
    let before = f.state.live.stamp(WIKI);
    let resource = format!("proposals/{code}/links/{PARENT}/{docs}");
    let (status, links) = f.at(PARENT, leah, "DELETE", &resource, None).await;
    assert_eq!((status, &links["outgoing"]), (StatusCode::OK, &json!([])));
    assert!(f.state.live.stamp(WIKI) > before);
    link(PARENT, code, format!("#{docs}"), "depends_on").await;

    // The code waits for its docs, until both merge as a set.
    let (_, detail) = f
        .at(PARENT, leah, "GET", &format!("proposals/{code}"), None)
        .await;
    let unmerged = &detail["groups"][0]["gates"]["dependencies"]["unmerged"][0];
    assert_eq!(unmerged["path"], WIKI);
    let set = format!("proposals/{code}/merge-set");
    let dry_run = [("dry_run", "true")];
    let plan = rest(&f.app, leah, "POST", PARENT, &set, &dry_run, None)
        .await
        .json();
    assert_eq!(plan["ready"], true, "{plan}");
    let confirmed: Vec<Value> = (plan["proposals"].as_array().unwrap().iter())
        .map(|planned| {
            let fields = ["path", "number", "head_commit_id"];
            fields
                .map(|field| (field.to_owned(), planned[field].clone()))
                .into_iter()
                .collect()
        })
        .collect();
    let order: Vec<_> = confirmed.iter().map(|planned| &planned["path"]).collect();
    assert_eq!(order, [WIKI, PARENT]);
    let body = Some(json!({ "proposals": confirmed }));
    let (status, result) = f.at(PARENT, leah, "POST", &set, body).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["merged"].as_array().unwrap().len(), 2);
    for (path, number) in [(PARENT, code), (WIKI, docs)] {
        let (_, detail) = f
            .at(path, leah, "GET", &format!("proposals/{number}"), None)
            .await;
        assert_eq!(detail["proposal"]["state"], "merged");
    }
}

#[tokio::test]
async fn pages_of_the_wiki_lead_to_those_of_its_parent() {
    let f = Family::new().await;
    let location = async |uri: &str| {
        let reply = send(&f.app, "GET", uri, &[], Bytes::new()).await;
        match reply.status {
            StatusCode::TEMPORARY_REDIRECT => {
                Some(reply.headers[header::LOCATION].to_str().unwrap().to_owned())
            }
            // The test router has no pages.
            StatusCode::NOT_FOUND => None,
            status => panic!("{uri}: {status}"),
        }
    };
    for (page, to) in [
        ("", "/nea/shelter/wiki"),
        ("/", "/nea/shelter/wiki"),
        ("/wiki", "/nea/shelter/wiki"),
        ("/wiki/docs%2Fv1/a%20b", "/nea/shelter/wiki/docs%2Fv1/a%20b"),
        ("/proposals", "/nea/shelter/proposals?repo=wiki"),
        (
            "/proposals?state=merged&q=a%26b",
            "/nea/shelter/proposals?repo=wiki&state=merged&q=a%26b",
        ),
        (
            "/proposals/new?bookmark=p1",
            "/nea/shelter/proposals?repo=wiki",
        ),
        ("/proposals/7", "/nea/shelter/proposals/7"),
        (
            "/proposals/7/files?group=g",
            "/nea/shelter/proposals/7/files?group=g",
        ),
        ("/issues", "/nea/shelter/issues"),
        ("/issues/3", "/nea/shelter/issues/3"),
        ("/issues/new/bug", "/nea/shelter/issues/new/bug"),
        ("/releases/v1%2F2", "/nea/shelter/releases/v1%2F2"),
        ("/settings", "/nea/shelter/settings"),
        ("/flake", "/nea/shelter/flake"),
        ("/flake/main", "/nea/shelter/flake"),
    ] {
        for wiki in ["/nea/shelter+wiki", "/nea/shelter%2Bwiki"] {
            let uri = format!("{wiki}{page}");
            assert_eq!(location(&uri).await.as_deref(), Some(to), "{uri}");
        }
    }
    // The wiki's own pages, a page that no project has, and other projects.
    for uri in [
        "/nea/shelter+wiki/code",
        "/nea/shelter+wiki/code/main/README.md",
        "/nea/shelter+wiki/changes/main",
        "/nea/shelter+wiki/compare?from=a&to=b",
        "/nea/shelter+wiki/nothing",
        "/nea/shelter/proposals/7",
        "/nea/shelter",
        "/nea",
        "/a+b/c",
    ] {
        assert_eq!(location(uri).await, None, "{uri}");
    }
    // A subproject that doesn't exist redirects too, so the answer doesn't tell.
    assert_eq!(
        location("/nea/absent+wiki/issues").await.as_deref(),
        Some("/nea/absent/issues")
    );
    // Only page loads redirect.
    let reply = send(
        &f.app,
        "POST",
        "/nea/shelter+wiki/issues",
        &[],
        Bytes::new(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);

    // Opening a proposal in the wiki leads to its page under the parent.
    let form = rpc::NewProposalForm {
        path: WIKI.into(),
        bookmark: "p1".into(),
        to_bookmark: "main".into(),
        title: "docs".into(),
        body: String::new(),
        draft: false,
        cuts: Vec::new(),
        closes: Vec::new(),
    };
    let form = ValidatedForm::validate(form, &f.state, &f.context)
        .await
        .unwrap();
    let created = rpc::create_proposal(&f.state, f.viewer().await, form).await;
    let Err(ActionError::Error(redirect)) = created else {
        panic!("no redirect to the new proposal");
    };
    assert_eq!(redirect.location(), Some("/nea/shelter/proposals/1"));
}

#[tokio::test]
async fn a_change_in_the_wiki_refreshes_the_pages_of_its_parent() {
    let f = Family::new().await;
    let docs = f.open(WIKI, &f.bob, 1, "docs").await;
    let stamp = async |path: &str| {
        project_live_stamp(&f.state, f.viewer().await, path.into())
            .await
            .map_err(|err| err.code)
    };
    let before = [stamp(PARENT).await.unwrap(), stamp(OTHER).await.unwrap()];
    let state = ProposalState::Draft;
    let number = i32::try_from(docs).unwrap();
    rpc::set_proposal_state(&f.state, f.viewer().await, WIKI.into(), number, state)
        .await
        .unwrap();
    assert!(stamp(PARENT).await.unwrap() > before[0]);
    assert_eq!(stamp(OTHER).await.unwrap(), before[1]);

    // The stream of either path needs read access to the parent.
    f.state
        .db
        .execute_unprepared("UPDATE users SET is_admin = 0")
        .await
        .unwrap();
    set_owner(&f.state, PARENT, &f.bob).await;
    for (visibility, readable) in [
        (ProjectVisibility::Members, true),
        (ProjectVisibility::Private, false),
    ] {
        let mut row = project_row(&f.state, PARENT).await;
        row.visibility = Set(visibility);
        row.update(&f.state.db).await.unwrap();
        for path in [PARENT, WIKI] {
            let expected = if readable {
                None
            } else {
                Some("project_not_found")
            };
            assert_eq!(stamp(path).await.err(), expected, "{path}");
        }
    }
}

#[tokio::test]
async fn the_pages_of_the_parent_refresh_when_its_wiki_comes_moves_and_goes() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let app = super::router(state.clone());
    create_project(&app, PARENT).await;
    let stamp = |path: &str| state.live.stamp(path);
    let delete = async || super::delete_project(&state, WIKI).await;
    let mut last = stamp(PARENT);
    let mut changed = |what: &str| {
        let now = stamp(PARENT);
        assert_ne!(std::mem::replace(&mut last, now), now, "{what}");
    };
    create_wiki(&state, PARENT).await;
    changed("created");
    delete().await;
    changed("deleted");
    let wiki = create_wiki(&state, PARENT).await;
    changed("created again");

    let request = pb::UpdateProjectRequest {
        path: Some("nea/moved".into()),
        ..Default::default()
    };
    let parent = ProjectPath::parse(PARENT).unwrap();
    let before = stamp("nea/moved");
    projects::update(&state, &parent, Ok(None), request)
        .await
        .unwrap();
    changed("moved away");
    assert_ne!(stamp("nea/moved"), before);

    // Its own schedule.
    let before = stamp("nea/moved");
    let now = now_millis();
    store
        .storage
        .schedule_deletion(wiki.id, now - 1, None)
        .await
        .unwrap();
    assert_eq!(delete_due(&state, now).await.unwrap().len(), 1);
    assert_ne!(stamp("nea/moved"), before);
}

/// Storage deleted the wiki, but its row could not be.
#[tokio::test]
async fn a_leftover_row_of_the_wiki_breaks_nothing_of_the_parent() {
    let f = Family::new().await;
    let code = f.open(PARENT, &f.bob, 1, "Teach the parser").await;
    let docs = f.open(WIKI, &f.bob, 1, "Teach the reader").await;
    let issue = f.parent_issue().await;
    let old = find_by_path(&f.state.db, WIKI).await.unwrap().unwrap();

    let keep =
        "CREATE TRIGGER keep_rows BEFORE DELETE ON projects BEGIN SELECT RAISE(ABORT, 'no'); END";
    f.state.db.execute_unprepared(keep).await.unwrap();
    super::delete_project(&f.state, WIKI).await;
    let left = async || {
        let rows = project::Entity::find().all(&f.state.db).await.unwrap();
        rows.into_iter().any(|row| row.id == old.id)
    };
    assert!(left().await);

    // Everything of the parent that covers its wiki, with `expected` as the wiki's proposals.
    let check = async |expected: &[i64], repos: &[ProposalRepo]| {
        let all: Vec<i64> = expected.iter().copied().chain([code]).collect();
        let search = |text: &str| ProposalFilter {
            search: Some(text.into()),
            ..ProposalFilter::default()
        };
        for filter in [ProposalFilter::default(), search("teach")] {
            let mut found = numbers(&f.list(PARENT, filter).await);
            found.sort_unstable_by(|a, b| b.cmp(a));
            assert_eq!(found, all);
        }
        let wiki = ProposalFilter {
            repo: Some(ProposalRepo::Wiki),
            ..ProposalFilter::default()
        };
        assert_eq!(numbers(&f.list(PARENT, wiki).await), expected);
        let index = rpc::proposal_index(&f.state, f.viewer().await, PARENT.into(), None);
        let index = index.await.unwrap();
        assert_eq!(index.counts.open, all.len() as i64);
        assert_eq!(index.repos, repos);
        let header = project_header(&f.state, f.viewer().await, PARENT.into())
            .await
            .unwrap();
        assert_eq!(header.unwrap().open_proposals, all.len() as i64);
        let viewer = f.viewer().await;
        let palette = project_palette_matches(&f.state, viewer, PARENT.into(), "teach".into());
        assert_eq!(palette.await.unwrap().len(), all.len());
        let detail = issue_detail(
            &f.state,
            f.viewer().await,
            PARENT.into(),
            issue as i32,
            None,
        );
        assert_eq!(detail.await.unwrap().unwrap().proposals.len(), all.len());
    };
    check(&[], &[]).await;
    assert_eq!(
        f.locate(PARENT, docs as i32).await,
        Err("proposal_not_found")
    );
    // A release has no wiki to show.
    let release = json!({ "tag": "v1", "title": "One", "publish": true });
    let (status, release) = f
        .at(PARENT, &f.leah, "POST", "releases", Some(release))
        .await;
    assert_eq!(
        (status, &release["wiki"]),
        (StatusCode::CREATED, &Value::Null),
        "{release}"
    );

    // A new wiki takes the path, with the old row still there.
    create_wiki(&f.state, PARENT).await;
    assert!(left().await);
    check(&[], &[ProposalRepo::Code, ProposalRepo::Wiki]).await;
    let mut objects = Objects::new();
    let trunk = objects.commit_files(1, &[], WIKI, &[("a.txt", "a\n")]);
    let page = objects.commit_files(11, &[&trunk], "p", &[("a.txt", "b\n")]);
    let updates = [("main", &trunk), ("p1", &page)];
    let updates = updates.map(|(name, commit)| update(name, None, Some(commit)));
    push_pack(&f.app, WIKI, objects.finish(), updates.to_vec()).await;
    let docs = f.open(WIKI, &f.bob, 1, "Teach the writer").await;
    assert_eq!(docs, issue + 1);
    check(&[docs], &[ProposalRepo::Code, ProposalRepo::Wiki]).await;

    // The next start deletes the old one.
    f.state
        .db
        .execute_unprepared("DROP TRIGGER keep_rows")
        .await
        .unwrap();
    f.store.state(Limits::default()).await;
    assert!(!left().await);
    check(&[docs], &[ProposalRepo::Code, ProposalRepo::Wiki]).await;
}

#[tokio::test]
async fn a_live_stamp_tells_nothing_of_other_projects() {
    let live = Live::new();
    let seed = live.stamp("nea/untouched");
    assert_eq!(live.stamp(PARENT), seed);
    live.touch(OTHER).await;
    let touched = live.stamp(OTHER);
    assert_ne!(touched, seed);

    let mut last = seed;
    for _ in 0..3 {
        live.touch(PARENT).await;
        assert_ne!(live.stamp(PARENT), last, "each touch gives a new stamp");
        last = live.stamp(PARENT);
        assert_eq!(live.stamp("nea/untouched"), seed);
        assert_eq!(live.stamp(OTHER), touched);
    }
    // The count of the next touch doesn't show those of the others either.
    live.touch(OTHER).await;
    assert_eq!(live.stamp(OTHER), touched + 1);

    // A wiki's touch is one of its parent too, and not the other way round.
    live.touch(WIKI).await;
    assert_eq!((live.stamp(WIKI), live.stamp(PARENT)), (seed + 1, last + 1));
    live.touch(PARENT).await;
    assert_eq!((live.stamp(WIKI), live.stamp(PARENT)), (seed + 1, last + 2));
}

#[tokio::test]
async fn the_title_of_an_issue_is_one_line_too() {
    let f = Family::new().await;
    let refused = |result: ActionResult<()>| match result {
        Err(ActionError::Issues(issues)) => {
            assert_eq!(issues.len(), 1, "{issues:?}");
            assert!(format!("{issues:?}").contains("bad_title"), "{issues:?}");
        }
        other => panic!("the title was accepted: {other:?}"),
    };
    for title in [
        "Fix\nthis",
        "Fix\tthis",
        "Fix\u{1b}[2Kthis",
        "Fix\u{2028}this",
    ] {
        refused(f.titled_issue(PARENT, title).await);
    }
    let number = i32::try_from(f.parent_issue().await).unwrap();
    let edit = async |title: &str, body: &str| {
        let form = EditIssueForm {
            path: PARENT.into(),
            number,
            title: title.into(),
            body: body.into(),
        };
        let form = ValidatedForm::validate(form, &f.state, &f.context)
            .await
            .unwrap();
        edit_issue(&f.state, f.viewer().await, form).await
    };
    let shown = async || {
        let detail = issue_detail(&f.state, f.viewer().await, PARENT.into(), number, None).await;
        let detail = detail.unwrap().unwrap();
        (detail.summary.title, detail.body)
    };
    refused(edit("Fix\nthis", "").await);

    // A title from before this rule shows, and an edit that sends it back keeps it.
    let [row] = &issue::Entity::find().all(&f.state.db).await.unwrap()[..] else {
        panic!("there is one issue");
    };
    let mut old: issue::ActiveModel = row.clone().into();
    old.name = Set("Old\ntitle".into());
    old.update(&f.state.db).await.unwrap();
    assert!(matches!(
        edit("Old\ntitle", "New").await,
        Err(ActionError::Error(_))
    ));
    assert_eq!(shown().await, ("Old\ntitle".to_owned(), "New".to_owned()));
    assert!(matches!(
        edit("New title", "New").await,
        Err(ActionError::Error(_))
    ));
    assert_eq!(shown().await.0, "New title");
}

#[tokio::test]
async fn a_title_from_a_description_is_one_the_server_takes() {
    let f = Family::new().await;
    let trunk = rows::view_target(&view(&f.app, PARENT).await, pb::RefKind::Bookmark, "main")
        .and_then(pb::RefTarget::as_normal)
        .cloned()
        .unwrap();
    let mut objects = Objects::new();
    let files = [("a.txt", "a\n"), ("tab.txt", "t\n")];
    let head = objects.commit_files(40, &[&trunk], "fix:\tthe tab\n\nWhy.", &files);
    push_pack(
        &f.app,
        PARENT,
        objects.finish(),
        vec![update("tab", None, Some(&head))],
    )
    .await;
    let viewer = f.viewer().await;
    let preview = rpc::proposal_preview(&f.state, viewer, PARENT.into(), "tab".into(), None).await;
    let preview = preview.unwrap();
    assert_eq!((&*preview.title, &*preview.body), ("fix: the tab", "Why."));
    let source = json!({ "bookmark": "tab" });
    f.propose(PARENT, &f.leah, &preview.title, source).await;
}
