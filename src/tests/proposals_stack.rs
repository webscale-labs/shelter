//! The proposal stack engine on a pushed repository:
//! [`stack::load`](crate::server::proposals::stack::load).

use bytes::Bytes;
use jj_lib::backend::ChangeId;
use jj_lib::backend::CommitId;

use super::objects::Objects;
use super::{TestStore, create_project, force, push_pack};
use crate::server::project::Limits;
use crate::server::proposals::stack;
use crate::server::storage::ProjectPath;

const PATH: &str = "alice/stack";

#[tokio::test]
async fn loads_a_stack_with_a_merge_from_trunk() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let app = super::router(state.clone());
    create_project(&app, PATH).await;

    // trunk: t1 → t2; stack: a → b → c (merges t2) → d, based on t1.
    let mut objects = Objects::new();
    let tree = objects.tree(&[("a.txt", b"a\n")]);
    let mut commit = |seed: u8, parents: &[&Bytes]| {
        objects.commit(seed, parents, &tree, &format!("commit {seed}"))
    };
    let t1 = commit(1, &[]);
    let t2 = commit(2, &[&t1]);
    let a = commit(10, &[&t1]);
    let b = commit(11, &[&a]);
    let c = commit(12, &[&b, &t2]);
    let d = commit(13, &[&c]);
    push_pack(
        &app,
        PATH,
        objects.finish(),
        vec![force("main", &t2), force("topic", &d)],
    )
    .await;
    let snapshot = state
        .registry
        .snapshot(&ProjectPath::parse(PATH).unwrap())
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
