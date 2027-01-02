# File requests in Bribey

## Baseline at 27e2541

```mermaid
flowchart TD
 U[Terminal input] --> C{Slash command?}
 C -->|project| P[Set working directory]
 C -->|task| S[Stage copy → tools → checks → review → apply]
 C -->|ordinary text| M[Model chooses tool and path]
 P --> L[Display label converted back to path]
 L --> T{ChatTools available?}
 T -->|home or drive root| N[Text only]
 T -->|project| M
 M --> G[Permission check per call]
 G -->|ask| A[Yes or no]
 A --> R[Result or refusal]
 G -->|allowed| F[Read or search or shell]
 F --> R
 R --> M
 M --> D[Answer]
```

## Target harness

```mermaid
flowchart TD
 U[User input] --> W[Bind selected workspace and request]
 W --> I{Intent}
 I -->|simple file operation| P[Resolve exact path or search visible names]
 I -->|explain or modify| M[Model plans with project context]
 M --> P
 P -->|ambiguous| Q[Show candidates and request one choice]
 Q --> P
 P -->|unique| G[Check policy for each operation]
 G -->|denied| X[Stop repeated requests and explain]
 G -->|allowed or approved| E[Read into viewer or stage changes]
 E --> V[Check actual path or validate patch]
 V --> D[Show result and retain scoped context]
 D --> C[Close or switch project clears selection]
```

## Gaps and acceptance checks

|Gap in baseline|How to measure completion|
|---|---|
|tui.rs reconstructs the project from a display string|Use the stored path even with spaces or a nonstandard home|
|agent.rs sends simple file commands through inference|Root file and unique nested filename open with zero provider calls and zero default approval prompts|
|tools.rs returns glob matches as text|Never guess among duplicate names or treat incomplete results as unique|
|No active file in terminal|Open, reread and close without launching a process. Invalidate on workspace change|
|Approval callback repeats for each attempt|One prompt for a repeated refused action per turn. Keep distinct writes independently authorized|
|Home and filesystem roots disable tools|Show project selection guidance. For other directories add explicit scoped read grants in chat|
|Semantic requests depend on model tool choice|Benchmark vague requests against expected paths and record wrong-file rate, prompts and calls|
|Chat and staged runs have different execution paths|Test equivalent permissions and contextual follow-ups across both paths before sharing state|

Measure scripted behavior separately from live provider accuracy. No production prompt counts were available.
