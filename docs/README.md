# Documentation

| Document | What it covers |
| --- | --- |
| [spec/document.md](spec/document.md) | The document format: structure, values, records, schemas, index declarations, subagent contracts |
| [spec/script.md](spec/script.md) | The scripting language: the supported subset of Lua 5.4, its semantics, every difference from Lua |
| [spec/host-interface.md](spec/host-interface.md) | The boundary between a program and its host: protocol, values, capabilities, isolation, functions |
| [architecture.md](architecture.md) | The pipeline, the crates, the artifacts, what is and is not guaranteed |
| [diagnostics.md](diagnostics.md) | Every diagnostic code |
| [host-configuration.md](host-configuration.md) | The host configuration file: database connections and standing grants |
| [data-handling.md](data-handling.md) | What is public, what is private, how the line is kept |
| [orin.md](orin.md) | Subagents and the state of Orin integration |
| [development.md](development.md) | Building, testing, the agent workflow and automatic integration |
| [reconciliation.md](reconciliation.md) | The reconciliation workload: what it reads, finds and does, and how it is tested |
| [requirements.md](requirements.md) | Each requirement of the MVP and the evidence for it |
| [future-language.md](future-language.md) | What Prio is meant to become: capabilities, statuses, the order of work, open questions |
| [dependencies.md](dependencies.md) | Third-party crates and their licences (generated) |
| [decisions/](decisions/) | Decision records |

The specifications are normative. Where the implementation and a
specification disagree, one of them has a defect; neither wins by default.
