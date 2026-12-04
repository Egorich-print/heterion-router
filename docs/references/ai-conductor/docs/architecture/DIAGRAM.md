# Architecture Diagram

## Module Dependency Graph

```mermaid
graph TD
    subgraph Frontend
        UI[Svelte UI]
    end

    subgraph Tauri Layer
        TC[Tauri Commands]
        TS[TerminalService]
        MM[MindMap]
    end

    subgraph Conductor
        EXEC[conductor/execution.rs<br/>WorkflowConfig → WorkflowOutput]
        CHAT[conductor/chat.rs]
        SWARM[swarm/mod.rs]
        DEBATE[round_table/mod.rs]
        MISSION[mission.rs]
        PLANNER[planner.rs]
    end

    subgraph Runtime
        URT[UnifiedRuntime]
        EB[EventBus<br/>broadcast&lt;WorkflowEventEnvelope&gt;]
        AGENT[AgentRuntime]
        TOOLS[ToolRegistry]
    end

    subgraph Providers
        OLL[Ollama]
        OMNI[OmniRoute]
        OPEN[OpenAI compat]
    end

    subgraph Storage
        SDB[(sessions.db)]
        MDB[(models.db)]
        RDB[(runs.db)]
        MD[Markdown exports]
    end

    UI --> TC
    TC --> EXEC
    EXEC --> CHAT
    EXEC --> SWARM
    EXEC --> DEBATE
    EXEC --> MISSION
    EXEC --> PLANNER

    CHAT --> URT
    SWARM --> URT
    DEBATE --> URT
    MISSION --> URT
    PLANNER --> URT
    AGENT --> URT

    URT --> EB
    URT --> TOOLS
    URT --> OLL
    URT --> OMNI
    URT --> OPEN

    EB --> TC

    TC --> SDB
    MISSION --> RDB
    SDB --> MD
    RDB --> MD
```

## Component Communication Flow

```mermaid
sequenceDiagram
    participant UI as Svelte UI
    participant CMD as Tauri Command
    participant COND as Conductor
    participant RT as UnifiedRuntime
    participant EB as EventBus
    participant P as Provider

    UI->>CMD: invoke('execute', WorkflowConfig)
    CMD->>COND: conductor.execute(config)
    COND->>EB: publish(Started)
    COND->>RT: exec_llm(model, msgs, ctx, kind)

    loop Streaming
        P-->>RT: token delta
        RT->>EB: publish(LlmToken)
        EB-->>CMD: "workflow-event" emit
        CMD-->>UI: event with kind+delta
    end

    RT->>EB: publish(LlmStepFinished)
    COND->>EB: publish(Completed)
```

## Data Flow

```mermaid
flowchart LR
    subgraph Sources
        UI[User input]
        LLM[LLM response]
        TOOL[Tool output]
    end

    subgraph Processing
        EXEC[execute()]
        RT[UnifiedRuntime]
    end

    subgraph Events
        EB[EventBus]
    end

    subgraph Sinks
        TIMELINE[Timeline UI]
        PERSIST[WorkflowRunStorage]
        LOG[Tracing]
    end

    UI --> EXEC
    EXEC --> RT
    LLM --> RT
    TOOL --> RT
    RT --> EB
    EB --> TIMELINE
    EB --> PERSIST
    EB --> LOG
```
