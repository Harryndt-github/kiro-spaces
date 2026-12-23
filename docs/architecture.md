# How a request moves through Kiro Spaces

The CLI, web API and MCP tools share a [Hub](../src/hub.rs). The Hub builds an agent registry from configuration, built-ins, Space manifests and optional ECC personas. Provider calls pass through the usage tracker.

```mermaid
flowchart TD
    A["CLI, web console or MCP"] --> B["Hub"]
    B --> C["Filter agent candidates"]
    C --> D{"Planner available?"}
    D -->|Yes| E["Validate model plan"]
    D -->|No| F["Split and score locally"]
    E --> G["Task graph"]
    F --> G
    G --> H{"Approval required?"}
    H -->|Yes| I["Inspect or edit"]
    I --> J["Run ready steps"]
    H -->|No| J
    J --> K["Process, API or MCP adapter"]
    K --> L["Record usage"]
    K --> M{"More steps?"}
    M -->|Yes| J
    M -->|No| N["Merge or concatenate"]
```

## Trace one example

The demo disables the model planner and synthesis. The instruction `data entries=109,790,1 then review target=899` becomes two sequential tasks. The first worker returns `total=900`. The executor appends it to the second worker's context. The reviewer independently compares it with 899 and returns `CHECK total=900 delta=1`. With the direct worker, summation and checking share one process.

| Component | Responsibility |
| --- | --- |
| [Planning](../src/orchestrator/planner.rs) | Match capabilities, split tasks and validate dependencies |
| [Execution](../src/orchestrator/mod.rs) | Track step state, dependencies, approvals, retries and reviewer feedback |
| [Agents](../src/agents/mod.rs) | Normalize requests and responses across adapters |
| [Usage](../src/usage.rs) | Record calls, token fields, available costs and budget windows |
| [MCP](../src/mcp/server.rs) | Expose tools over stdio or through the web transport |
| [Evaluation](../src/harness/eval.rs) | Run repeated cases with rules, timing and consistency checks |

## Limits to account for

Health and budget checks guide routing when alternatives exist. They are not a billing cap. Direct calls, fallback planners and external tools may have separate limits. Check the provider's controls before experimenting. A successful workflow only confirms that the steps completed. Validate the answer separately against a reference.

The hub stores task and usage records locally. A configured API or external CLI can still send input to a remote provider. See [security guidance](../SECURITY.md).
