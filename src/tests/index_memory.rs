//! The memory of pack indexes against its estimate ([`crate::server::index_memory`]), which every
//! limit of it uses.

use std::alloc::{GlobalAlloc, Layout, System};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering::Relaxed};

use bytes::Bytes;
use prost::Message as _;
use shelter_proto::ObjectKind;
use shelter_proto::pb;

use super::fixture::ProjectFixture;
use super::objects::{Objects, object_id};
use super::{noise, push_request, update};
use crate::server::ingest::{Contents, Upload, receive_pack};
use crate::server::nar::testing::{directory, file, nar};
use crate::server::pack_file::IndexHead;
use crate::server::project::Limits;
use crate::server::push::{self, PushContext};
use crate::server::site_files::Index;

/// Counts what is allocated, for [`measure`]. It has a process of its own, as other tests would
/// count too.
struct Counting;

#[global_allocator]
static ALLOCATOR: Counting = Counting;

static ENABLED: AtomicBool = AtomicBool::new(false);
static LIVE: AtomicI64 = AtomicI64::new(0);
static PEAK: AtomicI64 = AtomicI64::new(0);

/// What an allocation of `size` bytes takes in glibc.
fn taken(size: usize) -> i64 {
    (size + 8).next_multiple_of(16).max(32) as i64
}

fn count(bytes: i64) {
    if ENABLED.load(Relaxed) {
        let live = LIVE.fetch_add(bytes, Relaxed) + bytes;
        PEAK.fetch_max(live, Relaxed);
    }
}

// SAFETY: `System` does it all.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(taken(layout.size()));
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        count(-taken(layout.size()));
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(taken(layout.size()));
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // The old and the new one are there at once, unless the system can remap it.
        count(taken(size));
        count(-taken(layout.size()));
        unsafe { System.realloc(ptr, layout, size) }
    }
}

/// The most that `work` had allocated at once, and its result.
async fn peak<T>(work: impl Future<Output = T>) -> (u64, T) {
    let before = LIVE.load(Relaxed);
    PEAK.store(before, Relaxed);
    let done = work.await;
    ((PEAK.load(Relaxed) - before) as u64, done)
}

/// What the server takes besides, however large the index is: buffers and small caches.
const FIXED: u64 = 4 << 20;

const PATH: &str = "alice/demo";

/// A commit of the empty tree with `headers` before its people, and its message.
fn commit(objects: &mut Objects, parents: &[Bytes], headers: &str, message: &[u8]) -> Bytes {
    let tree = hex::encode(object_id(ObjectKind::Tree, b""));
    let mut body = format!("tree {tree}\n");
    for parent in parents {
        body.push_str(&format!("parent {}\n", hex::encode(parent)));
    }
    body.push_str(&format!(
        "author a <a> 1 +0000\ncommitter a <a> 1 +0000\n{headers}\n"
    ));
    let mut body = body.into_bytes();
    body.extend_from_slice(message);
    objects.raw(ObjectKind::Commit, &body)
}

/// `count` commits, one on the other, with what `with` gives as headers and message.
fn chain(count: usize, with: impl Fn(usize) -> (String, Vec<u8>)) -> (Objects, Bytes) {
    let mut objects = Objects::new();
    let mut head: Vec<Bytes> = Vec::new();
    for n in 0..count {
        let (headers, message) = with(n);
        head = vec![commit(&mut objects, &head, &headers, &message)];
    }
    (objects, head.remove(0))
}

/// Each third of the packs that take much more memory than their size tells, and of one like those of
/// real projects.
fn packs(part: usize) -> Vec<(&'static str, Objects, Bytes)> {
    let number = |n: usize| (String::new(), n.to_string().into_bytes());
    let (mut packs, mut next) = (Vec::new(), 0);
    let mut add = |name, pack: &dyn Fn() -> (Objects, Bytes)| {
        if next % 3 == part {
            let (objects, head) = pack();
            packs.push((name, objects, head));
        }
        next += 1;
    };

    add("tiny files", &|| {
        // Just more than what fits a table, so that it has just grown.
        let (mut files, head) = chain(1, number);
        for n in 0..29_000 {
            files.raw(ObjectKind::File, format!("{n}").as_bytes());
        }
        (files, head)
    });

    add("deltas", &|| {
        let (mut deltas, head) = chain(1, number);
        let base = vec![b'x'; 300];
        let base_id = deltas.raw(ObjectKind::File, &base);
        for n in 0..14_500 {
            let mut file = base.clone();
            file.extend_from_slice(format!("{n:020}").repeat(2).as_bytes());
            deltas.delta(ObjectKind::File, &file, (&base_id, &base));
        }
        (deltas, head)
    });

    add("empty commits", &|| chain(14_500, number));
    let one_label = |n: usize| {
        let headers = "jj:conflict-labels x\n".to_owned();
        (headers, n.to_string().into_bytes())
    };
    add("commits with a label", &|| chain(7_300, one_label));
    let long = |byte: u8| {
        move |n: usize| {
            let mut message = n.to_string().into_bytes();
            message.resize(100_000, byte);
            (String::new(), message)
        }
    };
    add("long messages", &|| chain(120, long(b'x')));
    add("messages that are not UTF-8", &|| chain(60, long(0xff)));

    add("many parents", &|| {
        let (mut merges, head) = chain(1_000, number);
        let parents = vec![head.clone(); 1_000];
        for n in 0..100 {
            commit(&mut merges, &parents, "", n.to_string().as_bytes());
        }
        (merges, head)
    });

    let tree = hex::encode(object_id(ObjectKind::Tree, b""));
    let trees = vec![tree; 1_999].join(" ");
    add("many sides", &|| {
        chain(60, |n| {
            let labels = " \n".repeat(1_999);
            let headers = format!("jj:trees {trees}\njj:conflict-labels{labels}");
            (headers, n.to_string().into_bytes())
        })
    });

    add("one large commit", &|| {
        let mut import = Objects::new();
        let folders: Vec<(String, Bytes)> = (0..145)
            .map(|folder| {
                let texts: Vec<String> = (0..200).map(|file| format!("{folder} {file}")).collect();
                let names: Vec<String> = (0..200).map(|file| format!("{file:03}")).collect();
                let texts = texts.iter().map(String::as_bytes);
                let files: Vec<(&str, &[u8])> =
                    names.iter().map(String::as_str).zip(texts).collect();
                (format!("{folder:03}"), import.tree(&files))
            })
            .collect();
        let folders: Vec<(&str, &str, &[u8])> = folders
            .iter()
            .map(|(name, id)| ("40000", &name[..], &id[..]))
            .collect();
        let tree = import.tree_entries(&folders);
        let head = import.commit(1, &[], &tree, "Import");
        (import, head)
    });

    add("a project", &|| {
        let mut project = Objects::new();
        let mut head: Vec<Bytes> = Vec::new();
        for n in 0..1_500 {
            let texts: Vec<String> = (0..3)
                .map(|file| format!("{file} {n}\n").repeat(20))
                .collect();
            let names = ["a.rs", "b.rs", "c.rs"];
            let files: Vec<(&str, &[u8])> = names
                .into_iter()
                .zip(texts.iter().map(String::as_bytes))
                .collect();
            let tree = project.tree(&files);
            let parents: Vec<&Bytes> = head.iter().collect();
            let message = format!("Change {n}\n\n{}", "Because of this and that. ".repeat(10));
            head = vec![project.commit(1, &parents, &tree, &message)];
        }
        (project, head.remove(0))
    });
    packs
}

#[test]
fn indexes_take_no_more_memory_than_their_estimate() {
    let start = |part: usize| {
        Command::new(std::env::current_exe().unwrap())
            .args(["tests::index_memory::measure", "--exact", "--ignored"])
            .arg("--nocapture")
            .env(PART, part.to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    for test in [0, 1, 2].map(start) {
        let test = test.wait_with_output().unwrap();
        let text = String::from_utf8_lossy(&test.stdout);
        let errors = String::from_utf8_lossy(&test.stderr);
        println!("{text}");
        assert!(
            test.status.success() && text.contains("1 passed"),
            "{errors}"
        );
    }
}

/// The index of a hosted site as the server reads it from its database, against its estimate.
fn site_index() {
    // Just more than a power of two, where a vector has just grown.
    for (name, count) in [("short", 16_400), ("a longer name of a file", 16_400)] {
        let files = (0..count).map(|n| (format!("{name} {n:05}"), file(b"x")));
        let nar = nar(directory(&files.collect::<Vec<_>>()));
        let store_path = "/nix/store/754mnxiiif3q5jm5qvczm0a0d50bp9zf-site";
        let index = Index::read(&*nar, nar.len() as u64, store_path, "site").unwrap();
        let json = serde_json::to_string(&index).unwrap();
        ENABLED.store(true, Relaxed);
        let before = LIVE.load(Relaxed);
        let index: Index = serde_json::from_str(&json).unwrap();
        let taken = (LIVE.load(Relaxed) - before) as usize;
        ENABLED.store(false, Relaxed);
        let estimate = index.memory();
        println!("site index: estimate {estimate}, taken {taken}");
        assert!(taken <= estimate && estimate < taken * 5 / 4);
    }
}

/// The variable that tells a process which third of the work of [`measure`] it does.
const PART: &str = "INDEX_MEMORY_PART";

/// Prints what each step takes, in MiB.
#[tokio::test]
#[ignore = "run by `indexes_take_no_more_memory_than_their_estimate`"]
async fn measure() {
    let limits = Limits {
        ingest_cache_bytes: 1 << 20,
        cache_bytes: 4 << 20,
        compact_min_packs: 1,
        ..Limits::default()
    };
    let mib = |bytes: u64| bytes as f64 / f64::from(1 << 20);
    let mut failed = Vec::new();
    let part: usize = std::env::var(PART).unwrap().parse().unwrap();
    if part == 0 {
        site_index();
    }
    for (name, objects, head) in packs(part) {
        let f = ProjectFixture::with_limits(PATH, limits.clone()).await;
        let project = f.project().await;
        let pack = objects.finish();
        ENABLED.store(true, Relaxed);

        let user = &f.alice.user.id;
        let contents = Contents::of(&Upload::Memory(pack.clone())).await.unwrap();
        let upload = receive_pack(&project, Upload::Memory(pack.clone()), &[], user);
        let (uploaded, stored) = peak(upload).await;
        let id = stored.unwrap().pack_id;
        let packs = [id.clone()];
        let stored = IndexHead::open(&project.storage, project.id, &id).await;
        let estimate = stored.unwrap().unwrap().memory();
        assert!(contents.memory_at_most() >= estimate, "{name}");

        let (overlay, _) = peak(async { drop(project.load_overlay(&packs).await.unwrap()) }).await;
        let (checked, check) = peak(push::check(&project, &packs, user)).await;
        push::require(&project, &packs, check.unwrap().as_ref())
            .await
            .unwrap();
        let mut request = push_request(Bytes::new(), vec![update("b", None, Some(&head))]);
        request.packs = packs.to_vec();
        let context = PushContext::default();
        let (published, response) = peak(push::push(&project, request, &context)).await;
        assert!(response.unwrap().accepted, "{name}");

        let second = commit(&mut Objects::new(), &[], "", b"second");
        let mut objects = Objects::new();
        commit(&mut objects, &[], "", b"second");
        let request = push_request(objects.finish(), vec![update("c", None, Some(&second))]);
        let response = push::push(&project, request, &context).await.unwrap();
        assert!(response.accepted, "{name}");
        let (compacted, seq) = peak(project.maybe_compact()).await;
        assert!(seq.unwrap().is_some(), "{name}");

        let state = f.store.state(limits.clone()).await;
        let path = f.project_path();
        let before = LIVE.load(Relaxed);
        let (loading, loaded) = peak(state.registry.get(&path)).await;
        let kept = (LIVE.load(Relaxed) - before) as u64;
        loaded.unwrap();
        ENABLED.store(false, Relaxed);

        println!(
            "{name}: estimate {:.1}, at most {:.1}, upload {:.1}, overlay {:.1}, check {:.1}, \
             publish {:.1}, compact {:.1}, load {:.1}, loaded {:.1}",
            mib(estimate),
            mib(contents.memory_at_most()),
            mib(uploaded),
            mib(overlay),
            mib(checked),
            mib(published),
            mib(compacted),
            mib(loading),
            mib(kept),
        );
        // A check remembers the objects that it saw. What is published is in the project and still in
        // the packs of the push, but no push does both at once. A compaction takes room for twice its
        // packs.
        let steps = [
            (uploaded, 1),
            (overlay, 1),
            (checked, 2),
            (published, 2),
            (compacted, 2),
            (loading, 1),
        ];
        if steps
            .iter()
            .any(|(taken, times)| *taken > times * estimate + FIXED)
        {
            failed.push(name);
        }
        LIVE.store(0, Relaxed);
    }
    assert!(failed.is_empty(), "over the estimate: {failed:?}");
    if part == 1 {
        nothing_is_kept_without_room(limits).await;
    }
}

/// What a request names takes no memory before it has room, and what a push leaves behind doesn't
/// keep the bytes of the request.
async fn nothing_is_kept_without_room(limits: Limits) {
    let f = ProjectFixture::with_limits(PATH, limits).await;
    let project = f.project().await;
    let user = &f.alice.user.id;
    let mut ids = Vec::new();
    for n in 0..64 {
        let mut message = format!("{n}").into_bytes();
        message.resize(60 << 10, b'x');
        let mut objects = Objects::new();
        commit(&mut objects, &[], "", &message);
        let upload = Upload::Memory(objects.finish());
        ids.push(
            receive_pack(&project, upload, &[], user)
                .await
                .unwrap()
                .pack_id,
        );
    }
    ENABLED.store(true, Relaxed);
    let (opened, heads) = peak(project.open_unpublished(&ids)).await;
    assert_eq!(heads.unwrap().len(), ids.len());
    assert!(opened < 1 << 20, "{opened} bytes for the heads of packs");

    let before = LIVE.load(Relaxed);
    for n in 0..20 {
        let mut objects = Objects::new();
        objects.raw(ObjectKind::File, &noise(1 << 20, n + 1));
        let head = commit(&mut objects, &[], "", format!("push {n}").as_bytes());
        let updates = vec![update(&format!("b{n}"), None, Some(&head))];
        let body = Bytes::from(push_request(objects.finish(), updates).encode_to_vec());
        let request = pb::PushRequest::decode(body).unwrap();
        let pushed = push::push(&project, request, &PushContext::default()).await;
        assert!(pushed.unwrap().accepted);
    }
    let kept = LIVE.load(Relaxed) - before;
    ENABLED.store(false, Relaxed);
    assert!(kept < 10 << 20, "{kept} bytes are left of 20 MiB of pushes");
}
