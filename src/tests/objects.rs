//! Raw Git objects with their real IDs, packed for upload.

use bytes::Bytes;
use shelter_proto::ObjectKind;
use shelter_proto::git;
use shelter_proto::pack::DEFAULT_COMPRESSION_LEVEL;
use shelter_proto::pack::PackWriter;
use shelter_proto::pb;

/// The root commit ID of the Git object format.
pub(crate) const ROOT: [u8; 20] = [0; 20];

/// The time of every test commit's author and committer, in seconds.
pub(crate) const COMMIT_TIME: i64 = 1_700_000_000;

/// The Git object format, as `jj` clients send it.
pub(crate) fn git_format() -> pb::ObjectFormat {
    pb::ObjectFormat {
        name: git::FORMAT_NAME.into(),
        object_id_length: 20,
        change_id_length: 16,
        root_commit_id: Bytes::from_static(&ROOT),
        root_change_id: Bytes::from_static(&[0; 16]),
        empty_tree_id: object_id(ObjectKind::Tree, b""),
    }
}

/// The Git ID of the object `payload` of `kind`.
pub(crate) fn object_id(kind: ObjectKind, payload: &[u8]) -> Bytes {
    Bytes::from(git::object_id(kind, payload, 20).unwrap())
}

/// The reverse-hex change ID `[seed; 16]`, as test commits carry it.
pub(crate) fn change(seed: u8) -> String {
    git::encode_reverse_hex(&[seed; 16])
}

/// The payload of a tree of `(mode, name, id)` entries, in Git order.
pub(crate) fn tree_payload(entries: &[(&str, &str, &[u8])]) -> Vec<u8> {
    let mut entries = entries.to_vec();
    entries.sort_by(|a, b| {
        git::git_name_cmp(
            a.1.as_bytes(),
            a.0 == "40000",
            b.1.as_bytes(),
            b.0 == "40000",
        )
    });
    let mut payload = Vec::new();
    for (mode, name, id) in entries {
        payload.extend_from_slice(format!("{mode} {name}\0").as_bytes());
        payload.extend_from_slice(id);
    }
    payload
}

/// The body of a commit by Alice of `tree` on `parents`, committed at `committed`, with
/// `headers` (whole lines) after the committer and `message` as is.
pub(crate) fn commit_body(
    tree: &[u8],
    parents: &[&Bytes],
    committed: i64,
    headers: &str,
    message: &str,
) -> Vec<u8> {
    let mut body = format!("tree {}\n", hex::encode(tree));
    for parent in parents {
        body.push_str(&format!("parent {}\n", hex::encode(parent)));
    }
    body.push_str(&format!(
        "author Alice <alice@example.com> {COMMIT_TIME} +0100\n\
         committer Alice <alice@example.com> {committed} +0100\n"
    ));
    body.push_str(headers);
    body.push('\n');
    body.push_str(message);
    body.into_bytes()
}

/// The objects of one pack, and the kind and payload of each in the order written.
pub(crate) struct Objects {
    writer: PackWriter,
    written: Vec<(ObjectKind, Vec<u8>)>,
}

impl Objects {
    pub(crate) fn new() -> Self {
        Self {
            writer: PackWriter::new(),
            written: Vec::new(),
        }
    }

    /// A pack with the root commit `trunk` of `files`, and its ID.
    pub(crate) fn trunk(files: &[(&str, &str)]) -> (Self, Bytes) {
        let mut objects = Self::new();
        let commit = objects.commit_files(1, &[], "trunk", files);
        (objects, commit)
    }

    pub(crate) fn raw(&mut self, kind: ObjectKind, payload: &[u8]) -> Bytes {
        self.write(kind, payload, None)
    }

    /// The object `payload` of `kind`, packed as a delta against the object `base` (ID and
    /// payload).
    pub(crate) fn delta(
        &mut self,
        kind: ObjectKind,
        payload: &[u8],
        base: (&[u8], &[u8]),
    ) -> Bytes {
        self.write(kind, payload, Some(base))
    }

    fn write(&mut self, kind: ObjectKind, payload: &[u8], base: Option<(&[u8], &[u8])>) -> Bytes {
        let id = object_id(kind, payload);
        self.writer
            .push_object(kind, &id, payload, base, DEFAULT_COMPRESSION_LEVEL)
            .unwrap();
        self.written.push((kind, payload.to_vec()));
        id
    }

    /// A flat tree of regular files `(name, content)`.
    pub(crate) fn tree(&mut self, files: &[(&str, &[u8])]) -> Bytes {
        let blobs: Vec<(&str, Bytes)> = files
            .iter()
            .map(|(name, content)| (*name, self.raw(ObjectKind::File, content)))
            .collect();
        let entries: Vec<(&str, &str, &[u8])> = blobs
            .iter()
            .map(|(name, id)| ("100644", *name, &id[..]))
            .collect();
        self.tree_entries(&entries)
    }

    /// A tree of `(mode, name, id)` entries.
    pub(crate) fn tree_entries(&mut self, entries: &[(&str, &str, &[u8])]) -> Bytes {
        self.raw(ObjectKind::Tree, &tree_payload(entries))
    }

    /// A commit of `tree` on `parents` with the change ID `[seed; 16]`.
    pub(crate) fn commit(
        &mut self,
        seed: u8,
        parents: &[&Bytes],
        tree: &[u8],
        description: &str,
    ) -> Bytes {
        self.commit_with(seed, parents, tree, COMMIT_TIME, "", description)
    }

    /// A commit of the flat tree of `files` on `parents` with the change ID `[seed; 16]`.
    pub(crate) fn commit_files(
        &mut self,
        seed: u8,
        parents: &[&Bytes],
        description: &str,
        files: &[(&str, &str)],
    ) -> Bytes {
        let files: Vec<(&str, &[u8])> = files
            .iter()
            .map(|(name, content)| (*name, content.as_bytes()))
            .collect();
        let tree = self.tree(&files);
        self.commit(seed, parents, &tree, description)
    }

    /// A commit with the change ID `[seed; 16]`, committed at `committed`, with `headers` (whole
    /// lines) after the `change-id` header.
    pub(crate) fn commit_with(
        &mut self,
        seed: u8,
        parents: &[&Bytes],
        tree: &[u8],
        committed: i64,
        headers: &str,
        description: &str,
    ) -> Bytes {
        let headers = format!(
            "change-id {}\n{headers}",
            git::encode_reverse_hex(&[seed; 16])
        );
        let body = commit_body(
            tree,
            parents,
            committed,
            &headers,
            &format!("{description}\n"),
        );
        self.raw(ObjectKind::Commit, &body)
    }

    pub(crate) fn written(&self) -> &[(ObjectKind, Vec<u8>)] {
        &self.written
    }

    pub(crate) fn finish(self) -> Bytes {
        Bytes::from(self.writer.finish_to_vec().0)
    }
}

/// The pack of a plain Git commit (without a change ID) of `message` on `parents` with the
/// regular files `(name, content, delta base)`, and the commit's ID. A file with a delta base
/// is packed as a delta against it.
pub(crate) fn git_commit(
    message: &str,
    parents: &[&Bytes],
    files: &[(&str, &[u8], Option<&[u8]>)],
) -> (Bytes, Bytes) {
    let mut objects = Objects::new();
    let blobs: Vec<(&str, Bytes)> = files
        .iter()
        .map(|(name, content, base)| {
            let id = match base {
                Some(base) => {
                    let base_id = object_id(ObjectKind::File, base);
                    objects.delta(ObjectKind::File, content, (&base_id, base))
                }
                None => objects.raw(ObjectKind::File, content),
            };
            (*name, id)
        })
        .collect();
    let entries: Vec<(&str, &str, &[u8])> = blobs
        .iter()
        .map(|(name, id)| ("100644", *name, &id[..]))
        .collect();
    let tree = objects.tree_entries(&entries);
    let body = commit_body(&tree, parents, COMMIT_TIME, "", &format!("{message}\n"));
    let commit = objects.raw(ObjectKind::Commit, &body);
    (objects.finish(), commit)
}
