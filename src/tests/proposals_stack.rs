//! The proposal stack engine on a pushed repository:
//! [`stack::load`](crate::server::proposals::stack::load).

use bytes::Bytes;
use jj_lib::backend::ChangeId;
use jj_lib::backend::CommitId;
use prost::Message as _;
use shelter_proto::ObjectKind;
use shelter_proto::git;
use shelter_proto::pack::PackWriter;
use shelter_proto::pb;
use treat::axum::http::StatusCode;

use super::TestStore;
use super::api::call;
use super::api::create_project;
use crate::server::project::Limits;
use crate::server::proposals::stack;
use crate::server::storage::ProjectPath;

const PATH: &str = "alice/stack";
const PROJECT: &str = "/api/shelter/v1/projects/alice/stack";

/// Raw Git objects of one push.
struct Objects {
    writer: PackWriter,
    tree: Bytes,
}

impl Objects {
    fn new() -> Self {
        let mut objects = Self {
            writer: PackWriter::new(),
            tree: Bytes::new(),
        };
        let file = objects.raw(ObjectKind::File, b"a\n");
        let mut payload = b"100644 a.txt\0".to_vec();
        payload.extend_from_slice(&file);
        objects.tree = objects.raw(ObjectKind::Tree, &payload);
        objects
    }

    fn raw(&mut self, kind: ObjectKind, payload: &[u8]) -> Bytes {
        let id = Bytes::from(git::object_id(kind, payload, 20).unwrap());
        self.writer
            .push_object(kind, &id, payload, None, 3)
            .unwrap();
        id
    }

    /// A commit with the change ID `[seed; 16]`.
    fn commit(&mut self, seed: u8, parents: &[&Bytes]) -> Bytes {
        let mut body = format!("tree {}\n", hex::encode(&self.tree));
        for parent in parents {
            body.push_str(&format!("parent {}\n", hex::encode(parent)));
        }
        body.push_str("author Alice <alice@example.com> 1700000000 +0100\n");
        body.push_str("committer Alice <alice@example.com> 1700000000 +0100\n");
        body.push_str(&format!(
            "change-id {}\n",
            git::encode_reverse_hex(&[seed; 16])
        ));
        body.push_str(&format!("\ncommit {seed}\n"));
        self.raw(ObjectKind::Commit, body.as_bytes())
    }
}

#[tokio::test]
async fn loads_a_stack_with_a_merge_from_trunk() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let app = super::router(state.clone());
    create_project(&app, PROJECT).await;

    // trunk: t1 → t2; stack: a → b → c (merges t2) → d, based on t1.
    let mut objects = Objects::new();
    let t1 = objects.commit(1, &[]);
    let t2 = objects.commit(2, &[&t1]);
    let a = objects.commit(10, &[&t1]);
    let b = objects.commit(11, &[&a]);
    let c = objects.commit(12, &[&b, &t2]);
    let d = objects.commit(13, &[&c]);
    let update = |name: &str, id: &Bytes| pb::RefUpdate {
        name: name.to_owned(),
        expected: None,
        new_target: Some(pb::RefTarget::normal(id.clone())),
        force: true,
    };
    let request = pb::PushRequest {
        pack: Bytes::from(objects.writer.finish_to_vec().0),
        bookmarks: vec![update("main", &t2), update("topic", &d)],
        client: "test".into(),
        ..Default::default()
    };
    let (status, body) = call(
        &app,
        "POST",
        &format!("{PROJECT}/push"),
        request.encode_to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    assert!(pb::PushResponse::decode(body).unwrap().accepted);

    let snapshot = state
        .registry
        .snapshot(&ProjectPath::parse(PATH).unwrap(), None)
        .await
        .unwrap();
    let id = |bytes: &Bytes| CommitId::from_bytes(bytes);
    let loaded = stack::load(&snapshot, &id(&t2), &id(&d)).await.unwrap();

    let commits: Vec<CommitId> = loaded
        .commits()
        .iter()
        .map(|c| c.commit_id.clone())
        .collect();
    assert_eq!(commits, [id(&a), id(&b), id(&c), id(&d)]);
    assert_eq!(loaded.commits()[2].parents, [id(&b), id(&t2)]);
    assert_eq!(loaded.commits()[0].change_id, ChangeId::new(vec![10; 16]));
    assert!(loaded.commits().iter().all(|c| !c.conflicted && !c.signed));
    // The merge of t2 passes a and b: only c takes a cut.
    assert_eq!(loaded.choke_points().collect::<Vec<_>>(), [2]);
    let groups = loaded
        .partition(&[ChangeId::new(vec![12; 16]), ChangeId::new(vec![10; 16])])
        .groups;
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].commits, 0..3);

    // Based on t1 instead, t2 joins the stack beside a and b.
    let wide = stack::load(&snapshot, &id(&t1), &id(&d)).await.unwrap();
    assert_eq!(wide.len(), 5);
    assert_eq!(wide.choke_points().collect::<Vec<_>>(), [3]);

    // A head that is an ancestor of the base gives an empty stack.
    let empty = stack::load(&snapshot, &id(&d), &id(&a)).await.unwrap();
    assert!(empty.is_empty());

    let unknown = CommitId::new(vec![0xab; 20]);
    let err = stack::load(&snapshot, &unknown, &id(&d))
        .await
        .err()
        .unwrap();
    assert_eq!(err.code, "object_not_found");
}
