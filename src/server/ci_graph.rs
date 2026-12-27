//! Structured build graph for a sandbox CI run: the derivations built, substituted, or copied,
//! their phases, timings, and bounded per-derivation logs.

use std::collections::HashMap;

use anyhow::{Context as _, ensure};

/// Maximum persisted size of a build graph JSON document (matches `playpen-nix`).
const MAX_GRAPH_BYTES: usize = 256 << 10;
const MAX_GRAPH_NODES: usize = 256;
/// What a remote runner may send. `playpen-nix` trims a graph to the size above, unless it is large
/// without its logs.
const MAX_REMOTE_GRAPH_BYTES: usize = 4 * MAX_GRAPH_BYTES;
/// The last lines of a log that a graph over its size keeps.
const TRIMMED_LOG_LINES: usize = 20;

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildNodeKind {
    Build,
    Substitute,
    CopyPath,
    Fetch,
}

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildNodeStatus {
    Running,
    Succeeded,
    Failed,
}

/// One stdenv phase inside a [`BuildNode`] (e.g. `unpackPhase`, `buildPhase`, `checkPhase`).
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildPhase {
    pub name: String,
    pub started_ms: i64,
    pub elapsed_ms: Option<i64>,
    pub log_lines: Vec<String>,
    pub log_truncated: bool,
}

/// One Nix build/substitute/copy/fetch activity in a sandbox run.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildNode {
    pub id: i64,
    pub parent_id: Option<i64>,
    pub kind: BuildNodeKind,
    pub label: String,
    pub drv_path: Option<String>,
    pub phase: Option<String>,
    pub status: BuildNodeStatus,
    pub started_ms: i64,
    pub elapsed_ms: Option<i64>,
    pub log_lines: Vec<String>,
    pub log_truncated: bool,
    pub phases: Vec<BuildPhase>,
}

impl BuildNode {
    /// Keeps the last `count` lines of its log and of each phase's.
    fn keep_log_lines(&mut self, count: usize) {
        let logs = std::iter::once((&mut self.log_lines, &mut self.log_truncated)).chain(
            self.phases
                .iter_mut()
                .map(|phase| (&mut phase.log_lines, &mut phase.log_truncated)),
        );
        for (lines, truncated) in logs {
            if lines.len() > count {
                lines.drain(..lines.len() - count);
                *truncated = true;
            }
        }
    }
}

/// Aggregate counts for a [`BuildGraph`].
#[treat::schema]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BuildGraphSummary {
    pub total: u32,
    pub running: u32,
    pub succeeded: u32,
    pub failed: u32,
    pub substituted: u32,
    pub truncated_nodes: bool,
}

/// Full structured build graph of a sandbox run.
#[treat::schema]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BuildGraph {
    pub summary: BuildGraphSummary,
    pub nodes: Vec<BuildNode>,
    pub diagnostics: Vec<String>,
}

/// Lightweight build-graph header carried on SSR `CheckRun` payloads; the client fetches the full
/// graph on demand by `id`.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildGraphHead {
    pub id: String,
    pub summary: BuildGraphSummary,
}

/// Incremental graph update streamed over SSE while a check is running.
#[treat::schema]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BuildGraphDelta {
    pub summary: BuildGraphSummary,
    /// Nodes that were added or changed since the previous streamed frame.
    pub upserted: Vec<BuildNode>,
    /// Diagnostics appended since the previous streamed frame.
    pub new_diagnostics: Vec<String>,
}

impl BuildGraphHead {
    /// Parses only the summary and computes the content hash of a stored build graph JSON string.
    pub(crate) fn of(json: &str) -> Option<Self> {
        #[derive(serde::Deserialize)]
        struct Head {
            summary: BuildGraphSummary,
        }
        if json.len() > MAX_GRAPH_BYTES {
            return None;
        }
        let head: Head = serde_json::from_str(json).ok()?;
        let hash = blake3::hash(json.as_bytes()).to_hex();
        Some(Self {
            id: hash[..16].to_owned(),
            summary: head.summary,
        })
    }
}

impl BuildGraph {
    pub(crate) fn parse(json: &str) -> anyhow::Result<Self> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct StoredNode {
            id: i64,
            parent_id: Option<i64>,
            kind: BuildNodeKind,
            label: String,
            drv_path: Option<String>,
            phase: Option<String>,
            status: BuildNodeStatus,
            started_ms: i64,
            elapsed_ms: Option<i64>,
            log_lines: Vec<String>,
            log_truncated: bool,
            #[serde(default)]
            phases: Vec<BuildPhase>,
        }
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct StoredGraph {
            summary: BuildGraphSummary,
            nodes: Vec<StoredNode>,
            #[serde(default)]
            diagnostics: Vec<String>,
        }

        ensure!(
            json.len() <= MAX_GRAPH_BYTES,
            "build graph is larger than {MAX_GRAPH_BYTES} bytes"
        );
        let graph: Self = match serde_json::from_str(json) {
            Ok(graph) => graph,
            Err(_) => {
                let stored: StoredGraph =
                    serde_json::from_str(json).context("invalid build graph")?;
                Self {
                    summary: stored.summary,
                    nodes: stored
                        .nodes
                        .into_iter()
                        .map(|n| BuildNode {
                            id: n.id,
                            parent_id: n.parent_id,
                            kind: n.kind,
                            label: n.label,
                            drv_path: n.drv_path,
                            phase: n.phase,
                            status: n.status,
                            started_ms: n.started_ms,
                            elapsed_ms: n.elapsed_ms,
                            log_lines: n.log_lines,
                            log_truncated: n.log_truncated,
                            phases: n.phases,
                        })
                        .collect(),
                    diagnostics: stored.diagnostics,
                }
            }
        };
        ensure!(
            graph.nodes.len() <= MAX_GRAPH_NODES,
            "build graph has more than {MAX_GRAPH_NODES} nodes"
        );
        Ok(graph)
    }

    /// Reads the graph that a remote runner sends, which is `playpen-nix`'s JSON.
    pub(crate) fn parse_remote(json: &str) -> anyhow::Result<Self> {
        #[derive(serde::Deserialize)]
        struct Phase {
            name: String,
            started_ms: i64,
            #[serde(default)]
            elapsed_ms: Option<i64>,
            log_lines: Vec<String>,
            log_truncated: bool,
        }
        #[derive(serde::Deserialize)]
        struct Node {
            id: i64,
            #[serde(default)]
            parent_id: Option<i64>,
            kind: BuildNodeKind,
            label: String,
            #[serde(default)]
            drv_path: Option<String>,
            #[serde(default)]
            phase: Option<String>,
            status: BuildNodeStatus,
            started_ms: i64,
            #[serde(default)]
            elapsed_ms: Option<i64>,
            log_lines: Vec<String>,
            log_truncated: bool,
            #[serde(default)]
            phases: Vec<Phase>,
        }
        #[derive(serde::Deserialize)]
        struct Summary {
            total: u32,
            running: u32,
            succeeded: u32,
            failed: u32,
            substituted: u32,
            truncated_nodes: bool,
        }
        #[derive(serde::Deserialize)]
        struct Graph {
            summary: Summary,
            nodes: Vec<Node>,
            diagnostics: Vec<String>,
        }

        ensure!(
            json.len() <= MAX_REMOTE_GRAPH_BYTES,
            "build graph is larger than {MAX_REMOTE_GRAPH_BYTES} bytes"
        );
        let graph: Graph = serde_json::from_str(json).context("invalid build graph")?;
        ensure!(
            graph.nodes.len() <= MAX_GRAPH_NODES,
            "build graph has more than {MAX_GRAPH_NODES} nodes"
        );
        let phase = |phase: Phase| BuildPhase {
            name: phase.name,
            started_ms: phase.started_ms,
            elapsed_ms: phase.elapsed_ms,
            log_lines: phase.log_lines,
            log_truncated: phase.log_truncated,
        };
        let node = |node: Node| BuildNode {
            id: node.id,
            parent_id: node.parent_id,
            kind: node.kind,
            label: node.label,
            drv_path: node.drv_path,
            phase: node.phase,
            status: node.status,
            started_ms: node.started_ms,
            elapsed_ms: node.elapsed_ms,
            log_lines: node.log_lines,
            log_truncated: node.log_truncated,
            phases: node.phases.into_iter().map(phase).collect(),
        };
        Ok(Self {
            summary: BuildGraphSummary {
                total: graph.summary.total,
                running: graph.summary.running,
                succeeded: graph.summary.succeeded,
                failed: graph.summary.failed,
                substituted: graph.summary.substituted,
                truncated_nodes: graph.summary.truncated_nodes,
            },
            nodes: graph.nodes.into_iter().map(node).collect(),
            diagnostics: graph.diagnostics,
        })
    }

    /// The JSON to store, at most [`MAX_GRAPH_BYTES`] long: a larger graph loses logs first.
    pub(crate) fn to_json(&self) -> Option<String> {
        let json = serde_json::to_string(self).ok()?;
        if json.len() <= MAX_GRAPH_BYTES {
            return Some(json);
        }
        let mut graph = self.clone();
        graph.trim(json.len());
        serde_json::to_string(&graph).ok()
    }

    /// Shortens the graph, whose JSON has `size` bytes, until it has at most [`MAX_GRAPH_BYTES`]:
    /// drops the logs of what succeeded, then all but the last lines of the others, then these, the
    /// phases, the last nodes, and the last diagnostics.
    fn trim(&mut self, mut size: usize) {
        fn json_len(value: &impl serde::Serialize) -> usize {
            serde_json::to_vec(value).map_or(0, |json| json.len())
        }
        let steps: [fn(&mut BuildNode); 4] = [
            |node| {
                if node.status == BuildNodeStatus::Succeeded {
                    node.keep_log_lines(0);
                }
            },
            |node| node.keep_log_lines(TRIMMED_LOG_LINES),
            |node| node.keep_log_lines(0),
            |node| node.phases.clear(),
        ];
        for step in steps {
            for node in &mut self.nodes {
                if size <= MAX_GRAPH_BYTES {
                    return;
                }
                let before = json_len(node);
                step(node);
                size -= before - json_len(node);
            }
        }
        while size > MAX_GRAPH_BYTES
            && let Some(node) = self.nodes.pop()
        {
            // The summary still counts it. The comma before it may go too, which only helps.
            size -= json_len(&node);
            self.summary.truncated_nodes = true;
        }
        while size > MAX_GRAPH_BYTES
            && let Some(line) = self.diagnostics.pop()
        {
            size -= json_len(&line);
        }
    }

    /// Computes a minimal delta from `prev` to `self` for incremental SSE delivery.
    pub(crate) fn delta_from(&self, prev: Option<&Self>) -> BuildGraphDelta {
        let Some(prev) = prev else {
            return BuildGraphDelta {
                summary: self.summary,
                upserted: self.nodes.clone(),
                new_diagnostics: self.diagnostics.clone(),
            };
        };
        let prev_by_id: HashMap<i64, &BuildNode> =
            prev.nodes.iter().map(|node| (node.id, node)).collect();
        let upserted = self
            .nodes
            .iter()
            .filter(|node| prev_by_id.get(&node.id).copied() != Some(*node))
            .cloned()
            .collect();
        let new_diagnostics = if self.diagnostics.len() > prev.diagnostics.len()
            && self.diagnostics[..prev.diagnostics.len()] == prev.diagnostics[..]
        {
            self.diagnostics[prev.diagnostics.len()..].to_vec()
        } else if self.diagnostics != prev.diagnostics {
            self.diagnostics.clone()
        } else {
            Vec::new()
        };
        BuildGraphDelta {
            summary: self.summary,
            upserted,
            new_diagnostics,
        }
    }
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
impl From<&playpen_nix::BuildGraph> for BuildGraph {
    fn from(graph: &playpen_nix::BuildGraph) -> Self {
        Self {
            summary: BuildGraphSummary {
                total: graph.summary.total,
                running: graph.summary.running,
                succeeded: graph.summary.succeeded,
                failed: graph.summary.failed,
                substituted: graph.summary.substituted,
                truncated_nodes: graph.summary.truncated_nodes,
            },
            nodes: graph
                .nodes
                .iter()
                .map(|node| BuildNode {
                    id: i64::try_from(node.id).unwrap_or(i64::MAX),
                    parent_id: node
                        .parent_id
                        .map(|id| i64::try_from(id).unwrap_or(i64::MAX)),
                    kind: match node.kind {
                        playpen_nix::BuildNodeKind::Build => BuildNodeKind::Build,
                        playpen_nix::BuildNodeKind::Substitute => BuildNodeKind::Substitute,
                        playpen_nix::BuildNodeKind::CopyPath => BuildNodeKind::CopyPath,
                        playpen_nix::BuildNodeKind::Fetch => BuildNodeKind::Fetch,
                    },
                    label: node.label.clone(),
                    drv_path: node.drv_path.clone(),
                    phase: node.phase.clone(),
                    status: match node.status {
                        playpen_nix::BuildNodeStatus::Running => BuildNodeStatus::Running,
                        playpen_nix::BuildNodeStatus::Succeeded => BuildNodeStatus::Succeeded,
                        playpen_nix::BuildNodeStatus::Failed => BuildNodeStatus::Failed,
                    },
                    started_ms: i64::try_from(node.started_ms).unwrap_or(i64::MAX),
                    elapsed_ms: node
                        .elapsed_ms
                        .map(|ms| i64::try_from(ms).unwrap_or(i64::MAX)),
                    log_lines: node.log_lines.clone(),
                    log_truncated: node.log_truncated,
                    phases: node
                        .phases
                        .iter()
                        .map(|phase| BuildPhase {
                            name: phase.name.clone(),
                            started_ms: i64::try_from(phase.started_ms).unwrap_or(i64::MAX),
                            elapsed_ms: phase
                                .elapsed_ms
                                .map(|ms| i64::try_from(ms).unwrap_or(i64::MAX)),
                            log_lines: phase.log_lines.clone(),
                            log_truncated: phase.log_truncated,
                        })
                        .collect(),
                })
                .collect(),
            diagnostics: graph.diagnostics.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: i64, status: BuildNodeStatus, lines: &[&str]) -> BuildNode {
        BuildNode {
            id,
            parent_id: None,
            kind: BuildNodeKind::Build,
            label: format!("pkg-{id}"),
            drv_path: None,
            phase: Some("buildPhase".into()),
            status,
            started_ms: 10,
            elapsed_ms: (status != BuildNodeStatus::Running).then_some(50),
            log_lines: lines.iter().map(|s| (*s).to_owned()).collect(),
            log_truncated: false,
            phases: Vec::new(),
        }
    }

    #[test]
    fn head_and_round_trip_work_within_limits() {
        let graph = BuildGraph {
            summary: BuildGraphSummary {
                total: 1,
                running: 0,
                succeeded: 1,
                failed: 0,
                substituted: 0,
                truncated_nodes: false,
            },
            nodes: vec![node(1, BuildNodeStatus::Succeeded, &["ok"])],
            diagnostics: vec![],
        };
        let json = graph.to_json().unwrap();
        let head = BuildGraphHead::of(&json).unwrap();
        assert_eq!(head.id.len(), 16);
        assert_eq!(head.summary, graph.summary);
        assert_eq!(BuildGraph::parse(&json).unwrap(), graph);
    }

    #[test]
    fn a_graph_that_grows_over_the_limit_loses_logs_and_not_itself() {
        // As `playpen-nix` leaves it: just below the limit in its own JSON, which has no nulls.
        let mut graph = BuildGraph::default();
        for id in 0..256 {
            let status = match id {
                200 => BuildNodeStatus::Failed,
                _ => BuildNodeStatus::Succeeded,
            };
            let mut node = node(id, status, &["x".repeat(900).as_str()]);
            node.phases = vec![BuildPhase {
                name: "buildPhase".into(),
                started_ms: 0,
                elapsed_ms: None,
                log_lines: Vec::new(),
                log_truncated: false,
            }];
            graph.nodes.push(node);
        }
        assert!(serde_json::to_string(&graph).unwrap().len() > MAX_GRAPH_BYTES);
        let json = graph.to_json().unwrap();
        assert!(json.len() <= MAX_GRAPH_BYTES);
        assert!(BuildGraphHead::of(&json).is_some());
        let stored = BuildGraph::parse(&json).unwrap();
        assert_eq!(stored.nodes.len(), 256);
        assert_eq!(stored.nodes[200], graph.nodes[200]);
        assert_eq!(
            stored.nodes[255], graph.nodes[255],
            "trimmed more than needed"
        );
        assert!(stored.nodes[0].log_truncated && stored.nodes[0].log_lines.is_empty());

        // Too large even without its logs.
        for node in &mut graph.nodes {
            node.label = "\u{1}".repeat(512);
        }
        graph.diagnostics = vec!["y".repeat(2048); 64];
        let json = graph.to_json().unwrap();
        assert!(json.len() <= MAX_GRAPH_BYTES);
        let stored = BuildGraph::parse(&json).unwrap();
        assert!(stored.summary.truncated_nodes && !stored.nodes.is_empty());
    }

    #[test]
    fn delta_sends_only_changed_nodes_and_new_diagnostics() {
        let prev = BuildGraph {
            summary: BuildGraphSummary {
                total: 2,
                running: 1,
                succeeded: 1,
                failed: 0,
                substituted: 0,
                truncated_nodes: false,
            },
            nodes: vec![
                node(1, BuildNodeStatus::Succeeded, &["done"]),
                node(2, BuildNodeStatus::Running, &["step 1"]),
            ],
            diagnostics: vec!["warn 1".into()],
        };
        let next = BuildGraph {
            summary: BuildGraphSummary {
                total: 2,
                running: 0,
                succeeded: 1,
                failed: 1,
                substituted: 0,
                truncated_nodes: false,
            },
            nodes: vec![
                node(1, BuildNodeStatus::Succeeded, &["done"]),
                node(2, BuildNodeStatus::Failed, &["step 1", "boom"]),
            ],
            diagnostics: vec!["warn 1".into(), "error: boom".into()],
        };
        let delta = next.delta_from(Some(&prev));
        assert_eq!(delta.upserted.len(), 1);
        assert_eq!(delta.upserted[0].id, 2);
        assert_eq!(delta.upserted[0].status, BuildNodeStatus::Failed);
        assert_eq!(delta.new_diagnostics, ["error: boom"]);
    }
}
