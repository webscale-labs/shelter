# Shelter documentation

| Document | For |
| --- | --- |
| [architecture.md](architecture.md) | How the pieces fit together, key design decisions |
| [cli.md](cli.md) | Using the `shl` CLI: commands, projects and servers, remotes, credentials, push safety |
| [storage.md](storage.md) | How the server stores and serves projects: records, pack files, caches, compaction, prune |
| **Protocol** | |
| [protocol/specification.md](protocol/specification.md) | The protocol: every byte format, endpoint, algorithm and constant, plus design rationale and roadmap |
| [../conformance/](../conformance/README.md) | Language-neutral test vectors for the protocol |

The normative message schemas are in
[`crates/shelter-proto/proto/shelter/v1/api.proto`](../crates/shelter-proto/proto/shelter/v1/api.proto).
Setting up, running and configuring the server is in the [README](../README.md);
the server's internals for contributors are in [agent-docs](../agent-docs/README.md).
