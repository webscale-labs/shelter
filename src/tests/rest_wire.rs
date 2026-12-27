//! The JSON REST types of `shelter_proto::rest`, which `shl` uses, agree with the server's.

use chrono::Utc;
use sea_orm::{ActiveEnum as _, Iterable as _};
use serde_json::json;
use shelter_proto::rest;

use crate::server::ci::CheckStatus;
use crate::server::collaborators::{
    Collaborator, CollaboratorPatch, CollaboratorSettings, NewCollaborator, ProjectInvite,
    ProjectOwner,
};
use crate::server::enums::{
    ProjectRole, ProposalGroupState, ProposalLinkKind, ProposalSourceKind, ProposalState,
    ReleaseState,
};
use crate::server::proposals::dto::{
    GateError, ProposalCommit, ProposalDetail, ProposalGroup, ProposalPage, ProposalRepo,
    ProposalSummary,
};
use crate::server::proposals::links::{
    self, FailedMerge, MergeFailure, MergeSetPlan, MergeSetResult, PlannedMerge, ProposalLink,
    ProposalLinks, SetProposal,
};
use crate::server::proposals::service::{self, ProposalSource};
use crate::server::reads::{CommitSummary, Person};
use crate::server::release_pins::{WikiVersion, WikiVersionKind};
use crate::server::releases::{ReleasePatch, ReleaseView};
use crate::server::typeid::ProjectCollaboratorId;

/// `value` as JSON read back as `T`.
fn reread<T: serde::de::DeserializeOwned>(value: &impl serde::Serialize) -> T {
    serde_json::from_value(serde_json::to_value(value).unwrap()).unwrap()
}

#[test]
fn enums_match() {
    for state in ProposalState::iter() {
        assert_eq!(
            reread::<rest::ProposalState>(&state).as_str(),
            state.as_str()
        );
        assert_eq!(
            reread::<ProposalState>(&reread::<rest::ProposalState>(&state)),
            state
        );
    }
    for kind in ProposalSourceKind::iter() {
        assert_eq!(
            reread::<rest::ProposalSourceKind>(&kind).as_str(),
            kind.as_str()
        );
    }
    for state in ProposalGroupState::iter() {
        assert_eq!(
            reread::<rest::ProposalGroupState>(&state).as_str(),
            state.as_str()
        );
    }
    for kind in ProposalLinkKind::iter() {
        assert_eq!(
            reread::<rest::ProposalLinkKind>(&kind).as_str(),
            kind.as_str()
        );
    }
    for status in CheckStatus::iter() {
        assert_eq!(
            reread::<rest::CheckStatus>(&status).as_str(),
            status.to_value()
        );
    }
    for role in ProjectRole::iter() {
        assert_eq!(reread::<rest::ProjectRole>(&role).as_str(), role.as_str());
        assert_eq!(
            reread::<ProjectRole>(&reread::<rest::ProjectRole>(&role)),
            role
        );
    }
    for error in [
        GateError::TargetMissing,
        GateError::SourceMissing,
        GateError::StackUnavailable,
    ] {
        reread::<rest::GateError>(&error);
    }
}

fn summary() -> ProposalSummary {
    ProposalSummary {
        id: "proposal_01".into(),
        number: 7,
        repo: ProposalRepo::Code,
        title: "Title".into(),
        state: ProposalState::Open,
        source_kind: ProposalSourceKind::Anonymous,
        source_ref: "pr-7".into(),
        to_bookmark: "main".into(),
        author: "alice".into(),
        head_commit_id: Some("ab".repeat(20)),
        head_change_id: None,
        base_commit_id: None,
        revision: Some(2),
        change_count: Some(1),
        group_count: 1,
        merged_groups: 0,
        next_group_mergeable: true,
        checks_required: false,
        gate_error: Some(GateError::StackUnavailable),
        closes: vec![],
        created_at: Utc::now(),
        updated_at: Utc::now(),
        merged_at: None,
        closed_at: None,
        snippet: None,
    }
}

#[test]
fn responses_read_as_the_client_types() {
    let page: rest::ProposalPage = reread(&ProposalPage {
        proposals: vec![summary()],
        more: true,
    });
    assert!(page.more);
    let read = &page.proposals[0];
    assert_eq!(read.number, 7);
    assert_eq!(read.state, rest::ProposalState::Open);
    assert_eq!(read.source_kind, rest::ProposalSourceKind::Anonymous);
    assert_eq!(read.gate_error, Some(rest::GateError::StackUnavailable));
    assert_eq!(read.revision, Some(2));

    let detail: rest::ProposalDetail = reread(&ProposalDetail {
        proposal: summary(),
        fork_commit_id: None,
        body: "Body".into(),
        issues: vec![],
        latest_revision: None,
        commits: vec![ProposalCommit {
            commit_id: "ab".repeat(20),
            change_id: "z".repeat(32),
            change_id_hex: "0".repeat(32),
            description: "First line".into(),
            conflicted: false,
            signed: false,
            verified: false,
            verified_signer: None,
            server_signature: None,
        }],
        groups: vec![ProposalGroup {
            id: "group_01".into(),
            title: Some("Group".into()),
            state: ProposalGroupState::Open,
            boundary_change_id: None,
            change_ids: vec!["z".repeat(32)],
            tip_commit_id: Some("ab".repeat(20)),
            approved_by: vec!["bob".into()],
            gates: None,
            merge_order: None,
            merge_strategy: None,
            merged_by: None,
            merged_base_commit_id: None,
            merged_head_commit_id: None,
            merged_at: None,
        }],
        cut_issues: vec![],
        valid_cuts: vec![],
        can_edit: true,
        viewer_is_author: false,
    });
    assert_eq!(&*detail.body, "Body");
    assert_eq!(&*detail.commits[0].description, "First line");
    assert_eq!(detail.groups[0].state, rest::ProposalGroupState::Open);
    assert_eq!(&*detail.groups[0].approved_by[0], "bob");

    let link = |kind, path: &str, state| ProposalLink {
        kind,
        path: path.into(),
        number: 41,
        title: "Linked".into(),
        state,
        checks: (state == ProposalState::Draft).then_some(CheckStatus::TimedOut),
    };
    let links: rest::ProposalLinks = reread(&ProposalLinks {
        outgoing: vec![link(
            ProposalLinkKind::DependsOn,
            "nea/api",
            ProposalState::Closed,
        )],
        incoming: vec![link(
            ProposalLinkKind::Related,
            "nea/web",
            ProposalState::Draft,
        )],
        hidden: links::HiddenLinks {
            depends_on: 2,
            related: 1,
        },
    });
    assert_eq!((links.hidden.depends_on, links.hidden.related), (2, 1));
    let [to] = links.outgoing.as_slice() else {
        panic!("{links:?}");
    };
    assert_eq!(to.kind, rest::ProposalLinkKind::DependsOn);
    assert_eq!(
        (&*to.path, to.number, &*to.title),
        ("nea/api", 41, "Linked")
    );
    assert_eq!(to.state, rest::ProposalState::Closed);
    assert_eq!(to.checks, None);
    assert_eq!(&*links.incoming[0].path, "nea/web");
    assert_eq!(links.incoming[0].checks, Some(rest::CheckStatus::TimedOut));
    assert_eq!(links.incoming[0].kind, rest::ProposalLinkKind::Related);

    let failure = || MergeFailure {
        code: "merge_conflict".into(),
        message: "landing proposal #41 conflicts in a.txt".into(),
    };
    let planned = |number, error| PlannedMerge {
        path: "nea/api".into(),
        number,
        title: "Planned".into(),
        state: ProposalState::Open,
        to_bookmark: "main".into(),
        head_commit_id: Some("ab".repeat(20)),
        merged_groups: 0,
        gates: vec![],
        pin_update_after: None,
        error,
    };
    let plan: rest::MergeSetPlan = reread(&MergeSetPlan {
        proposals: vec![planned(41, Some(failure())), planned(42, None)],
        ready: false,
    });
    assert!(!plan.ready);
    let [blocked, ready] = plan.proposals.as_slice() else {
        panic!("{plan:?}");
    };
    assert_eq!(
        (&*blocked.path, blocked.number, &*blocked.title),
        ("nea/api", 41, "Planned")
    );
    assert_eq!(
        (blocked.state, &*blocked.to_bookmark),
        (rest::ProposalState::Open, "main")
    );
    assert_eq!(blocked.head_commit_id, Some("ab".repeat(20)));
    let error = blocked.error.as_ref().unwrap();
    assert_eq!(&*error.code, "merge_conflict");
    assert_eq!(&*error.message, "landing proposal #41 conflicts in a.txt");
    assert!(ready.error.is_none());

    let proposal = |number| SetProposal {
        path: "nea/api".into(),
        number,
        title: "Merged".into(),
    };
    let result: rest::MergeSetResult = reread(&MergeSetResult {
        merged: vec![proposal(40)],
        failed: Some(FailedMerge {
            proposal: proposal(41),
            error: failure(),
        }),
        not_tried: vec![proposal(42)],
    });
    let merged = &result.merged[0];
    assert_eq!(
        (&*merged.path, merged.number, &*merged.title),
        ("nea/api", 40, "Merged")
    );
    let failed = result.failed.unwrap();
    assert_eq!(
        (failed.proposal.number, &*failed.error.code),
        (41, "merge_conflict")
    );
    assert_eq!(result.not_tried[0].number, 42);
}

#[test]
fn a_release_reads_as_the_client_type() {
    let person = || Person {
        name: "Alice".into(),
        email: "alice@example.com".into(),
        timestamp: Utc::now(),
        tz_offset_minutes: 0,
    };
    let version = |kind, name: &str| WikiVersion {
        kind,
        name: Some(name.into()),
    };
    let view = |wiki: Option<WikiVersion>| ReleaseView {
        id: "release_01".into(),
        tag: "v1".into(),
        title: "One".into(),
        notes: String::new(),
        revision: "trunk()".into(),
        state: ReleaseState::Published,
        author: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
        published_at: Some(Utc::now()),
        commit: None,
        signer: None,
        previous: None,
        downloads: vec![],
        builds: vec![],
        has_flake: false,
        wiki_commit: wiki.is_some().then(|| CommitSummary {
            commit_id: "ab".repeat(20),
            commit_prefix_len: 4,
            change_id: "z".repeat(32),
            change_prefix_len: 4,
            parents: vec![],
            description: "Docs".into(),
            author: person(),
            committer: person(),
            conflicted: false,
            divergent: false,
            signed: false,
        }),
        wiki_unreviewed: wiki.is_some(),
        wiki,
        sbom_spdx_name: None,
        sbom_cyclonedx_name: None,
        sbom_missing: None,
        reproducibility: None,
    };
    let read: rest::Release = reread(&view(Some(version(WikiVersionKind::Bookmark, "v1"))));
    assert_eq!((&*read.tag, &*read.title), ("v1", "One"));
    let wiki = read.wiki.unwrap();
    assert_eq!(wiki.kind, rest::WikiVersionKind::Bookmark);
    assert_eq!(wiki.name.as_deref(), Some("v1"));
    let commit = read.wiki_commit.unwrap();
    assert_eq!(*commit.commit_id, *"ab".repeat(20));
    assert_eq!(*commit.change_id, *"z".repeat(32));
    assert!(read.wiki_unreviewed);
    let read: rest::Release = reread(&view(None));
    assert!(read.wiki.is_none() && read.wiki_commit.is_none() && !read.wiki_unreviewed);

    // Each kind that a client sends is the one the server reads.
    for &kind in rest::WikiVersionKind::ALL {
        let name = matches!(
            kind,
            rest::WikiVersionKind::Bookmark | rest::WikiVersionKind::Change
        );
        let sent = rest::SetReleaseWiki {
            wiki: rest::WikiVersion {
                kind,
                name: name.then(|| "docs".into()),
            },
        };
        let patch: ReleasePatch = reread(&sent);
        let wiki = patch.wiki.unwrap();
        wiki.check().unwrap();
        assert_eq!(reread::<rest::WikiVersion>(&wiki), sent.wiki);
        assert!(patch.title.is_none() && !patch.publish);
    }
}

#[test]
fn requests_read_as_the_server_types() {
    let create: service::CreateProposal = reread(&rest::CreateProposal {
        title: "Title".into(),
        body: String::new(),
        to_bookmark: None,
        draft: true,
        cuts: vec!["z".repeat(32)],
        source: rest::ProposalSource::Anonymous {
            head_commit_id: "ab".repeat(20),
            packs: vec!["p".into()],
        },
    });
    assert!(create.draft);
    assert!(matches!(
        create.source,
        ProposalSource::Anonymous(source) if source.packs == ["p"]
    ));
    let bookmark: service::CreateProposal = reread(&json!({
        "title": "Title",
        "source": serde_json::to_value(rest::ProposalSource::Bookmark("feature".into())).unwrap(),
    }));
    assert!(matches!(bookmark.source, ProposalSource::Bookmark(name) if name == "feature"));

    let patch: service::ProposalPatch = reread(&rest::ProposalPatch {
        state: Some(rest::ProposalState::Draft),
        ..rest::ProposalPatch::default()
    });
    assert_eq!(patch.state, Some(ProposalState::Draft));
    assert_eq!(patch.title, None);

    let link: links::AddProposalLink = reread(&rest::AddProposalLink {
        to: "nea/api#41".into(),
        kind: rest::ProposalLinkKind::DependsOn,
    });
    assert_eq!(link.to, "nea/api#41");
    assert_eq!(link.kind, ProposalLinkKind::DependsOn);

    let set: links::MergeSetRequest = reread(&rest::MergeSetRequest {
        proposals: vec![rest::ConfirmedMerge {
            path: "nea/api".into(),
            number: 41,
            head_commit_id: "ab".repeat(20),
        }],
    });
    assert_eq!(
        set.proposals,
        [links::ConfirmedMerge {
            path: "nea/api".into(),
            number: 41,
            head_commit_id: "ab".repeat(20),
        }]
    );
}

#[test]
fn collaborators_read_as_the_client_types() {
    let people: rest::Collaborators = reread(&CollaboratorSettings {
        project_id: "project_01".into(),
        owner: Some(ProjectOwner {
            username: "alice".into(),
            display_name: "Alice".into(),
            avatar_url: None,
        }),
        people: vec![Collaborator {
            id: ProjectCollaboratorId::new(),
            username: "bob".into(),
            display_name: "Bob".into(),
            avatar_url: None,
            role: ProjectRole::Maintainer,
            pending_invite: true,
        }],
        can_manage: true,
    });
    let owner = people.owner.unwrap();
    assert_eq!((&*owner.username, &*owner.display_name), ("alice", "Alice"));
    let bob = &people.people[0];
    assert_eq!((&*bob.username, &*bob.display_name), ("bob", "Bob"));
    assert_eq!(
        (bob.role, bob.pending_invite),
        (rest::ProjectRole::Maintainer, true)
    );

    let id = ProjectCollaboratorId::new();
    let invite: rest::ProjectInvite = reread(&ProjectInvite {
        id: id.clone(),
        path: "alice/web".into(),
        role: ProjectRole::Admin,
        created_at: Utc::now(),
    });
    assert_eq!((&*invite.id, &*invite.path), (id.as_str(), "alice/web"));
    assert_eq!(invite.role, rest::ProjectRole::Admin);

    reread::<NewCollaborator>(&rest::InviteCollaborator {
        username: "bob".into(),
        role: rest::ProjectRole::Admin,
    });
    reread::<CollaboratorPatch>(&rest::ChangeCollaborator {
        role: rest::ProjectRole::Admin,
    });
}
