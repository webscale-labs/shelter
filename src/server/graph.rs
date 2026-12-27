//! In-memory commit graph with generation numbers.
//!
//! The server keeps every commit of a project in memory (commits are
//! small and the pack indexes carry them decoded). Generation numbers
//! (`gen(root) = 0`, `gen(c) = 1 + max(gen(parents))`) make the fetch
//! negotiation — "commits reachable from `wants` but not from `haves`" —
//! proportional to the size of the answer rather than to the size of the
//! history.

use std::collections::BinaryHeap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use shelter_proto::pb;

pub type NodeIndex = u32;

struct Node {
    id: Bytes,
    parents: Vec<NodeIndex>,
    generation: u32,
    /// The most merges on one way from here to the root, this commit included.
    merges: u32,
    commit: Arc<pb::Commit>,
}

pub struct CommitGraph {
    identity: u64,
    index: HashMap<Bytes, NodeIndex>,
    nodes: Vec<Node>,
    /// The largest `merges` of a node.
    merges: u32,
}

#[derive(Debug, thiserror::Error)]
#[error("commit {commit} references missing parent {parent}")]
pub struct MissingParent {
    pub commit: String,
    pub parent: String,
}

impl CommitGraph {
    /// Creates a graph containing only the (virtual) root commit.
    pub fn new(root_commit_id: Bytes, empty_tree_id: Bytes) -> Self {
        let root = pb::Commit {
            root_tree: vec![empty_tree_id],
            ..Default::default()
        };
        static GRAPHS: AtomicU64 = AtomicU64::new(1);
        let mut graph = Self {
            identity: GRAPHS.fetch_add(1, Ordering::Relaxed),
            index: HashMap::new(),
            nodes: Vec::new(),
            merges: 0,
        };
        graph.index.insert(root_commit_id.clone(), 0);
        graph.nodes.push(Node {
            id: root_commit_id,
            parents: vec![],
            generation: 0,
            merges: 0,
            commit: Arc::new(root),
        });
        graph
    }

    /// What tells this graph from every other: the indexes of its nodes mean nothing in another.
    pub fn identity(&self) -> u64 {
        self.identity
    }

    /// Commits of the graph, the root commit included.
    pub fn commit_count(&self) -> usize {
        self.nodes.len()
    }

    /// The most merges on one way through the history. To merge commits whose common ancestors are
    /// several, jj merges those first, and so on: it recurses at most this deep.
    pub fn merge_depth(&self) -> u32 {
        self.merges
    }

    pub fn contains(&self, id: &[u8]) -> bool {
        self.index.contains_key(id)
    }

    pub fn lookup(&self, id: &[u8]) -> Option<NodeIndex> {
        self.index.get(id).copied()
    }

    pub fn id(&self, node: NodeIndex) -> &Bytes {
        &self.nodes[node as usize].id
    }

    pub fn commit(&self, id: &[u8]) -> Option<&Arc<pb::Commit>> {
        self.lookup(id)
            .map(|node| &self.nodes[node as usize].commit)
    }

    /// Every commit with its ID, parents before children, starting with the root commit.
    pub fn commits(&self) -> impl Iterator<Item = (&Bytes, &Arc<pb::Commit>)> {
        self.nodes.iter().map(|node| (&node.id, &node.commit))
    }

    /// Adds a batch of commits. Every parent must already be in the graph or
    /// in the batch. On error the graph is left unchanged.
    pub fn add_commits(
        &mut self,
        commits: impl IntoIterator<Item = (Bytes, Arc<pb::Commit>)>,
    ) -> Result<usize, MissingParent> {
        let batch: HashMap<Bytes, Arc<pb::Commit>> = commits
            .into_iter()
            .filter(|(id, _)| !self.index.contains_key(id))
            .collect();
        for (id, commit) in &batch {
            for parent in &commit.parents {
                if !self.index.contains_key(parent) && !batch.contains_key(parent) {
                    return Err(MissingParent {
                        commit: hex::encode(id),
                        parent: hex::encode(parent),
                    });
                }
            }
        }
        // Insert in topological order (iterative post-order DFS) so that
        // parents always get their index and generation first.
        let added = batch.len();
        self.index.reserve(added);
        self.nodes.reserve(added);
        let mut remaining = batch;
        let ids: Vec<Bytes> = remaining.keys().cloned().collect();
        for start in ids {
            // Each with the parent to look at next.
            let mut stack = vec![(start, 0)];
            while let Some((id, next)) = stack.last_mut() {
                let Some(commit) = remaining.get(id) else {
                    stack.pop();
                    continue;
                };
                let mut parents = commit.parents.iter().enumerate().skip(*next);
                if let Some((at, parent)) = parents.find(|(_, id)| remaining.contains_key(*id)) {
                    *next = at + 1;
                    let parent = parent.clone();
                    stack.push((parent, 0));
                    continue;
                }
                let id = std::mem::take(id);
                stack.pop();
                let commit = remaining.remove(&id).unwrap();
                let parents: Vec<NodeIndex> =
                    commit.parents.iter().map(|p| self.index[p]).collect();
                let generation = parents
                    .iter()
                    .map(|&p| self.nodes[p as usize].generation)
                    .max()
                    .unwrap_or(0)
                    + 1;
                let below = parents.iter().map(|&p| self.nodes[p as usize].merges).max();
                let merges = below.unwrap_or(0) + u32::from(parents.len() > 1);
                self.merges = self.merges.max(merges);
                let node = self.nodes.len() as NodeIndex;
                self.index.insert(id.clone(), node);
                self.nodes.push(Node {
                    id,
                    parents,
                    generation,
                    merges,
                    commit,
                });
            }
        }
        Ok(added)
    }

    /// Returns the commits reachable from `wants` but not from `haves`, in
    /// topological order (parents first). The root commit is never returned.
    pub fn missing(&self, wants: &[NodeIndex], haves: &[NodeIndex]) -> Vec<NodeIndex> {
        self.missing_shallow(wants, haves, &HashSet::new())
    }

    /// Like [`CommitGraph::missing`], with Git's shallow grafts: the commits
    /// in `shallow` count as having no parents, so neither the wanted nor
    /// the common history continues past them.
    pub fn missing_shallow(
        &self,
        wants: &[NodeIndex],
        haves: &[NodeIndex],
        shallow: &HashSet<NodeIndex>,
    ) -> Vec<NodeIndex> {
        const WANT: u8 = 1;
        const HAVE: u8 = 2;
        let mut flags: HashMap<NodeIndex, u8> = HashMap::new();
        let mut heap: BinaryHeap<(u32, NodeIndex)> = BinaryHeap::new();
        // Number of queued nodes that are reachable from a want but (so far)
        // not from a have. Once it drops to zero, everything that's left is
        // reachable from a have and the walk can stop.
        let mut interesting = 0usize;
        let mut queued: HashSet<NodeIndex> = HashSet::new();

        let mark = |node: NodeIndex,
                    add: u8,
                    flags: &mut HashMap<NodeIndex, u8>,
                    heap: &mut BinaryHeap<(u32, NodeIndex)>,
                    queued: &mut HashSet<NodeIndex>,
                    interesting: &mut usize| {
            let entry = flags.entry(node).or_insert(0);
            let before = *entry;
            *entry |= add;
            let after = *entry;
            if queued.contains(&node) {
                if before == WANT && after & HAVE != 0 {
                    *interesting -= 1;
                }
            } else if before == 0 {
                queued.insert(node);
                heap.push((self.nodes[node as usize].generation, node));
                if after == WANT {
                    *interesting += 1;
                }
            }
        };

        for &node in haves {
            mark(
                node,
                HAVE,
                &mut flags,
                &mut heap,
                &mut queued,
                &mut interesting,
            );
        }
        for &node in wants {
            mark(
                node,
                WANT,
                &mut flags,
                &mut heap,
                &mut queued,
                &mut interesting,
            );
        }

        let mut result = Vec::new();
        while interesting > 0 {
            let Some((_, node)) = heap.pop() else {
                break;
            };
            queued.remove(&node);
            let node_flags = flags[&node];
            if node_flags == WANT {
                interesting -= 1;
                if node != 0 {
                    result.push(node);
                }
            }
            if shallow.contains(&node) {
                continue;
            }
            for &parent in &self.nodes[node as usize].parents {
                mark(
                    parent,
                    node_flags,
                    &mut flags,
                    &mut heap,
                    &mut queued,
                    &mut interesting,
                );
            }
        }
        result.sort_by_key(|&node| (self.nodes[node as usize].generation, node));
        result
    }

    /// Whether each node is one of `heads` or an ancestor of one, by its index.
    pub fn ancestors(&self, heads: impl IntoIterator<Item = NodeIndex>) -> Vec<bool> {
        let mut reached = vec![false; self.nodes.len()];
        for head in heads {
            reached[head as usize] = true;
        }
        // Parents have lower indexes, so each node is settled before its turn.
        for node in (0..self.nodes.len()).rev() {
            if reached[node] {
                for &parent in &self.nodes[node].parents {
                    reached[parent as usize] = true;
                }
            }
        }
        reached
    }

    /// The parents of `node`, which all have a lower index.
    pub fn parent_nodes(&self, node: NodeIndex) -> &[NodeIndex] {
        &self.nodes[node as usize].parents
    }

    /// The parents of `node`, without the root commit.
    pub fn parents(&self, node: NodeIndex) -> impl Iterator<Item = NodeIndex> + '_ {
        self.nodes[node as usize]
            .parents
            .iter()
            .copied()
            .filter(|&parent| parent != 0)
    }

    /// The history of `wants` cut at `depth` commits (Git's `deepen`; the
    /// wants themselves are at depth 1). Returns the *boundary*, the commits
    /// at exactly `depth` that have parents, and the commits less deep than
    /// that, whose parents are all inside the history.
    pub fn deepen(&self, wants: &[NodeIndex], depth: u32) -> (Vec<NodeIndex>, HashSet<NodeIndex>) {
        let mut boundary = Vec::new();
        let mut inside = HashSet::new();
        let mut seen: HashSet<NodeIndex> = HashSet::new();
        // Breadth first, so each commit is reached at its smallest depth.
        let mut queue: std::collections::VecDeque<(NodeIndex, u32)> = wants
            .iter()
            .filter(|&&node| node != 0 && seen.insert(node))
            .map(|&node| (node, 1))
            .collect();
        while let Some((node, node_depth)) = queue.pop_front() {
            if node_depth >= depth {
                if self.parents(node).next().is_some() {
                    boundary.push(node);
                }
                continue;
            }
            inside.insert(node);
            for parent in self.parents(node) {
                if seen.insert(parent) {
                    queue.push_back((parent, node_depth + 1));
                }
            }
        }
        (boundary, inside)
    }

    /// Whether each of `from` has one of `targets` among its ancestors
    /// (itself included): Git's test for when negotiation has found enough
    /// common commits. Gives up with `false` after visiting `budget`
    /// commits.
    pub fn all_reach(
        &self,
        from: &[NodeIndex],
        targets: &HashSet<NodeIndex>,
        budget: usize,
    ) -> bool {
        let Some(min_generation) = targets
            .iter()
            .map(|&node| self.nodes[node as usize].generation)
            .min()
        else {
            return false;
        };
        let mut visits = 0usize;
        'starts: for &start in from {
            let mut seen = HashSet::from([start]);
            let mut stack = vec![start];
            while let Some(node) = stack.pop() {
                if targets.contains(&node) {
                    continue 'starts;
                }
                visits += 1;
                if visits > budget {
                    return false;
                }
                for parent in self.parents(node) {
                    if self.nodes[parent as usize].generation >= min_generation
                        && seen.insert(parent)
                    {
                        stack.push(parent);
                    }
                }
            }
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u8) -> Bytes {
        Bytes::from(vec![n; 20])
    }

    fn commit(parents: &[u8]) -> Arc<pb::Commit> {
        Arc::new(pb::Commit {
            parents: parents.iter().map(|&p| id(p)).collect(),
            root_tree: vec![id(200)],
            ..Default::default()
        })
    }

    /// 0 (root) <- 1 <- 2 <- 3 <- 5
    ///                   \- 4 <-/     (5 is a merge of 3 and 4)
    fn graph() -> CommitGraph {
        let mut graph = CommitGraph::new(id(0), id(200));
        // Insert out of order to exercise the topological insertion.
        graph
            .add_commits([
                (id(5), commit(&[3, 4])),
                (id(3), commit(&[2])),
                (id(1), commit(&[0])),
                (id(4), commit(&[2])),
                (id(2), commit(&[1])),
            ])
            .unwrap();
        graph
    }

    /// Returns the ids of `nodes` after checking that parents come first.
    /// Siblings (3 and 4) may come in either order, so they're normalized.
    fn ids(graph: &CommitGraph, nodes: Vec<NodeIndex>) -> Vec<u8> {
        for (i, &node) in nodes.iter().enumerate() {
            for parent in &graph.nodes[node as usize].parents {
                assert!(!nodes[i..].contains(parent), "parent after child");
            }
        }
        let mut ids: Vec<u8> = nodes.into_iter().map(|n| graph.id(n)[0]).collect();
        if let Some(pos) = ids.iter().position(|&id| id == 4)
            && ids.get(pos + 1) == Some(&3)
        {
            ids.swap(pos, pos + 1);
        }
        ids
    }

    #[test]
    fn missing_commits() {
        let g = graph();
        let n = |x: u8| g.lookup(&id(x)).unwrap();
        assert_eq!(ids(&g, g.missing(&[n(5)], &[])), vec![1, 2, 3, 4, 5]);
        assert_eq!(ids(&g, g.missing(&[n(5)], &[n(3)])), vec![4, 5]);
        assert_eq!(ids(&g, g.missing(&[n(5)], &[n(3), n(4)])), vec![5]);
        assert_eq!(ids(&g, g.missing(&[n(3)], &[n(5)])), Vec::<u8>::new());
        assert_eq!(ids(&g, g.missing(&[n(3), n(4)], &[n(1)])), vec![2, 3, 4]);
    }

    #[test]
    fn ancestors_leave_out_other_branches() {
        let g = graph();
        let n = |x: u8| g.lookup(&id(x)).unwrap();
        let reached = g.ancestors([n(3)]);
        let reached: Vec<u8> = (0..=5).filter(|&x| reached[n(x) as usize]).collect();
        assert_eq!(reached, [0, 1, 2, 3]);
        assert!(!g.ancestors([]).contains(&true));
    }

    #[test]
    fn rejects_missing_parent() {
        let mut g = graph();
        let err = g.add_commits([(id(9), commit(&[8]))]).unwrap_err();
        assert!(err.parent.starts_with("0808"));
        assert!(!g.contains(&id(9)));
    }

    #[test]
    fn shallow_walks() {
        let g = graph();
        let n = |x: u8| g.lookup(&id(x)).unwrap();
        let set = |xs: &[u8]| xs.iter().map(|&x| n(x)).collect::<HashSet<_>>();
        let sorted = |nodes: Vec<NodeIndex>| {
            let mut ids: Vec<u8> = nodes.into_iter().map(|node| g.id(node)[0]).collect();
            ids.sort();
            ids
        };

        // Depth counts the wants as 1; 2 is at depth 3 through both 3 and 4,
        // and 1 has no parents but the root, so it is never a boundary.
        let (boundary, inside) = g.deepen(&[n(5)], 1);
        assert_eq!((sorted(boundary), inside), (vec![5], set(&[])));
        let (boundary, inside) = g.deepen(&[n(5)], 2);
        assert_eq!((sorted(boundary), inside), (vec![3, 4], set(&[5])));
        let (boundary, inside) = g.deepen(&[n(5)], 3);
        assert_eq!((sorted(boundary), inside), (vec![2], set(&[5, 3, 4])));
        let (boundary, inside) = g.deepen(&[n(5)], 100);
        assert_eq!((sorted(boundary), inside), (vec![], set(&[5, 4, 3, 2, 1])));

        // A boundary stops the wanted history.
        assert_eq!(
            ids(&g, g.missing_shallow(&[n(5)], &[], &set(&[3, 4]))),
            vec![3, 4, 5]
        );
        // A shallow have stops the common history: a client whose history
        // ends at 3 lacks 2 and 1, which 4 needs.
        assert_eq!(
            ids(&g, g.missing_shallow(&[n(5)], &[n(3)], &set(&[3]))),
            vec![1, 2, 4, 5]
        );

        assert!(g.all_reach(&[n(5)], &set(&[3]), 100));
        assert!(!g.all_reach(&[n(5), n(4)], &set(&[3]), 100));
        assert!(!g.all_reach(&[n(5)], &set(&[1]), 1), "gives up over budget");
    }
}
