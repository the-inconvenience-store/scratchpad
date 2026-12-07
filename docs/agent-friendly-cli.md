# Agent-friendly Scratchpad: CLI and Whiteboard

**Research and design proposal.** All `sp` commands below are proposed, except the existing launch and file-open behavior. Findings come from source and published documentation; no runtime behavior was tested.

## Recommendation

Make `sp` the local interface to Scratchpad. Give agents stable IDs, scoped reads, and atomic edits they can preview, retry, and undo. Start with document and Block workflows that work whether or not the app is open. For Whiteboards, expose a compact map, exact element data, and an image of the same region. Return layout warnings with each edit. Humans should be able to edit every diagram the agent draws.

Keep the existing GPUI Whiteboard. Borrow tldraw’s spatial workflow, not its runtime. Agent orchestration stays with the caller; Scratchpad does not need a model account, chat sidebar, arbitrary code execution, or a team server to support local collaboration.

## What the current code allows

| Evidence | Consequence for `sp` |
| --- | --- |
| [`src/cli.rs`](../src/cli.rs#L21-L61) installs a shell launcher for macOS `open`. [`src/main.rs`](../src/main.rs#L58-L64) receives file URLs. The app imports UTF-8 text and appends it to the active document. | Preserve `sp` and `sp <file>` behavior. A real command runner is needed for synchronous errors, results, and explicit targeting. `sp doc open` should be the deliberate focus-changing command. |
| The active document lives in a shared editor; [`src/app.rs`](../src/app.rs#L349-L438) debounces whole-document snapshots. [`Store::save_document`](../src/store.rs#L268-L370) writes that snapshot and deletes rows absent from it. [`src/whiteboard.rs`](../src/whiteboard.rs#L677-L727) serializes dirty live scenes into Blocks before saves. | A direct CLI SQLite writer can acknowledge a change and then lose it to a stale GUI save. WAL serializes SQLite writes; it does not make an old application snapshot current ([SQLite isolation](https://www.sqlite.org/isolation.html)). A live read must use app state, not silently return the last disk snapshot. |
| Documents and persisted Blocks use SQLite integer primary keys; an empty document may load an unsaved text Block with no ID ([schema](../src/store.rs#L95-L140), [load](../src/store.rs#L209-L258)). The [bulk save path](../src/store.rs#L829-L861) deletes and reinserts rows, explicitly carrying retained IDs. | Don’t publish row numbers or raw keys as forever references. [SQLite can reuse deleted IDs](https://www.sqlite.org/autoinc.html). Migrate to opaque, non-reused public IDs and preserve them through bulk saves, reorder, and rename. The empty editor affordance is not an addressable Block until materialized. |
| A [Whiteboard scene](../crates/gpui-whiteboard/src/scene.rs#L14-L48) has camera state and z-ordered elements; [elements](../crates/gpui-whiteboard/src/scene.rs#L394-L507) include shapes, text, strokes, anchored segments, page cards, and images. SQLite already stores Whiteboard elements separately. A view [derives its next ID from the maximum surviving ID](../crates/gpui-whiteboard/src/lib.rs#L926-L935) on construction. | Use a durable, board-scoped element allocator shared by GUI and CLI before exposing IDs; reopening a board, undoing a deletion, or retrying a request must never redirect a stale reference to an unrelated element. Scene JSON is a storage format, not the public CLI schema. |

## What tldraw got right

| First-party evidence | Scratchpad decision |
| --- | --- |
| **Teach → Agent Starter Kit.** Teach showed one spatial action. The starter kit added a bounded observe/act/review loop, viewport screenshots, simplified nearby shape data, coarser offscreen clusters, user selection, and layout lints. It separates what the agent can see (`PromptPartUtil`) from what it can do (`AgentActionUtil`). [Spatial harness retrospective](https://tldraw.dev/blog/harnessing-the-agents), [starter kit](https://tldraw.dev/starter-kits/agent), [source README](https://github.com/tldraw/tldraw/tree/main/templates/agent). | Support `overview → inspect → apply → render`, with explicit board and world-space region. Let CLI callers pull detail; don’t send every shape or full-resolution image by default. Use typed operations, not simulated clicks. |
| **Fairies → tldraw offline → tldraw office.** Fairies gave multiple agents visible locations but ran in a bespoke browser harness. Offline let existing coding agents request context as needed and write code against a live editor. The product is now tldraw office. The desktop integration uses installed agent skills and a local, token-protected API; canvas edits require an open file. Its **separate** server CLI manages files and works only when server sign-in is off. [Retrospective](https://tldraw.dev/blog/harnessing-the-agents), [rename](https://office.tldraw.com/changelog/v1-24-0.md), [agent connection](https://office.tldraw.com/docs/agents.md), [server CLI](https://office.tldraw.com/docs/cli.md). | Put the whole local workflow behind `sp`. Agents can compute layouts in their own environment and pipe validated batches to Scratchpad. That retains programmatic composition without evaluating agent code inside the app or persisting executable behavior in a board. |
| **Review in place.** Office documents native, editable results, concurrent collaborators, shape/region comments, and screenshots for checking work. Its v1.20 release reports returning newly introduced and fixed layout issues after each edit. Its v1.23 Mermaid support imports certain kinds as editable, connected shapes and other kinds as images. [Agent collaboration](https://office.tldraw.com/docs/agent-collab.md), [comments](https://office.tldraw.com/docs/collaborate.md), [v1.20](https://office.tldraw.com/changelog/v1-20-0.md), [v1.23](https://office.tldraw.com/changelog/v1-23-0.md). | Include lint deltas in mutation receipts. Start diagram creation with a typed node/edge importer that produces native shapes and anchored arrows; Mermaid can be a front end for the subset that maps faithfully. Add attributed handoffs and comments only after write safety works. |
| **Durable content is separate from session state.** The SDK distinguishes document records from camera, selection, and UI state. Its store exposes record diffs, its history groups changes into named steps, and production sync uses one authoritative room per document. The sync template does not supply auth or upload limits. [Persistence](https://tldraw.dev/docs/persistence), [store events](https://tldraw.dev/examples/store-events), [history](https://tldraw.dev/sdk-features/history), [sync](https://tldraw.dev/docs/sync). | Don’t pan the human’s camera when an agent inspects a far-off region. Group each agent batch under one change ID, and keep presence outside content revisions. Treat cross-machine sharing as a separate product with workspace permissions and sync semantics. |

Office’s behavior is a product reference, not evidence of its production merge algorithm. Scratchpad should publish and test its own conflict rules rather than promise that concurrent edits can never conflict.

## Claude Whiteboards: live participation, scoped attention

In [Claude Whiteboards](https://support.claude.com/en/articles/18324319-get-started-with-claude-whiteboards), the shared board is a saved Artifact. A user starts it from chat or the Artifacts tab, then talks, types, or sketches. Claude can group ideas, connect dependencies, turn them into a timeline, or add suggestions for a human to check. People can rearrange the same objects live, follow a teammate’s view, and drag a box to ask Claude about one region. The board can become a doc or deck, export as PNG, or transfer to another whiteboard tool. For Scratchpad: make “this region” part of the collaboration scope, keep agent output editable, and make review happen where the work is.

[Claude Meetings](https://support.claude.com/en/articles/18325154-use-claude-meetings) is the closer precedent for a standing collaboration session. Claude joins as a visible participant, can build artifacts while people keep talking, and has visible state plus pause, resume, and remove controls. The help still describes explicit requests for making a Whiteboard or asking about a board region. Anthropic does not document a public per-edit Whiteboards subscription, debounce policy, or promise that Claude acts on every edit. Scratchpad’s prompt-free reactions should be an explicit mode that the user enables once for a bounded session, not a behavior we attribute to Claude.

## CLI interface

Use singular command groups and explicit IDs. Titles and text search help discover IDs; they are not mutation selectors. A normal content command never depends on the focused tab, caret, or selection. Closed documents remain addressable. Preserve the old positional file-open form for existing paths, and give it an explicit `sp open -- <path>` spelling for collisions with command names.

| Area | Proposed commands and coverage |
| --- | --- |
| Documents | `sp doc list`, `get`, `create`, `rename`, `open`, `close`, `delete`, `import`, `export`. Tab open/close is distinct from content lifetime. Export and import use a versioned portable format that includes assets; Markdown/text export is explicitly a projection. |
| Blocks and search | `sp block list`, `get`, `create`, `update`, `delete`, `move`, `split`; `sp search`. `get` and `update` work on exact UTF-8 text; accept stdin or `--file` for bodies. Position edits use `--before`/`--after` Block IDs. Support manual vs automatic syntax through the existing language registry. Cross-document move is one transaction conditioned on both documents. Search returns document and Block IDs plus bounded snippets, including Whiteboard labels when requested. |
| Whiteboards | Create through `sp block create --kind whiteboard`. Use `sp whiteboard overview`, `inspect`, `apply`, `render`, `lint`, and `watch`, then `diagram import`, `asset import`, and `template` under `whiteboard`. Use one typed batch for element CRUD, connectors, text styling, z-order, and later layout operations. |
| Editor features | `sp prefs list/get/set/reset`, `sp syntax list/detect`, `sp keybind list/get/set/reset`, `sp theme list/get/set`, and structured calculation and spellcheck results where the same engines can serve CLI and GUI. Settings should use existing registries and validation, not raw preference keys. UI-only state such as selection can be read explicitly with `sp context --json`; clipboard access, global capture, reveal/focus, and tab changes must be deliberate and never implicit in content edits. |
| Collaboration and discovery | `sp history list/show/revert`, `sp watch --since <cursor> --ndjson`, `sp status`, `sp skills`, `sp docs`, `sp --version`. Workspace watch reports committed changes with author/session, scope, change ID, and a resumable cursor. Whiteboard watch uses the same change log. Expired cursors require a fresh snapshot. |

### One owner, not two writers

Put the mutation module under both GUI and CLI: typed commands in; validation, commit, change receipt, and notifications out. Use a private per-workspace Unix socket to reach the running app, which owns live state. When no GUI owns the workspace, an `sp` invocation can take the same OS-held workspace lock and use the same module headlessly. GUI startup and headless writes both acquire ownership before opening mutable state, including migrations. If the lock is held but the socket is not ready, fail with a retryable error; never silently fall back to a direct write. Help, docs, and version do not need either owner. A GUI-only bridge is simpler, but forces window lifecycle into routine automation; a dedicated daemon adds a long-lived process before there is a workload to justify it.

1. **Fence all GUI save paths.** A single ordered commit path owns autosave, focus-loss/quit flushes, document switching, and agent writes. Join already-started saves; canceling a GPUI task alone is not a disk-write fence. Settle or defer writes that intersect an active drag or text composition. Serialize pending live content before checking an agent’s preconditions. Preserve GUI focus, selection, unaffected undo history, and unrelated edits when publishing the result.
2. **Check revisions at commit.** Start with opaque document content revisions. Exclude camera, selection and presence; a camera move should not invalidate an edit. Check a revision on destructive, structural and read-modify-write requests. If another author changed the target, return `conflict` with the current revision and enough IDs to re-read. Document-granularity conflicts are intentionally conservative; add version checks on touched elements and dependencies if concurrent work on one board routinely conflicts. Don’t skip a changed edge when its endpoint moves.
3. **Commit the operation, receipt and retry key together.** Batches are all-or-nothing; dry-run validates against the same revision without reserving IDs or writing data. Retries with the same key and normalized payload return the original receipt even after later edits; reuse with a different payload errors. Look up a known key before checking current revisions. Publish only after commit. A timeout after dispatch is an unknown outcome: retry with the original key, not a new one.
4. **Make recovery specific.** Record a bounded, persisted history of changes where recovery is offered; `revert <change-id>` checks touched records and applies the inverse as a new change. Never roll back the entire current board to an old scene. The current Whiteboard undo replaces a scene snapshot ([implementation](../crates/gpui-whiteboard/src/lib.rs#L2948-L2969)); adapt that path so GUI undo cannot erase a later CLI edit. Document the retention window and any permanent delete path.

Use an owner-only socket directory and same-user peer checks; don’t listen on the network. Treat same-user access as a trust assumption, not a sandbox. Use a separate profile for untrusted automation or evaluation; if scoped authorizations are added, enforce them at the owner for document/board and read/write scope. Actor labels alone are attribution, not authorization. Bound payloads, results, render sizes and image decoding. Treat text and labels as untrusted data, never as commands. Import image bytes explicitly into managed assets; reject agent-provided scene paths and remote fetches. Stage assets before commit so a crash may leave a collectable orphan, never a committed reference to a missing file.

## Whiteboard workflow: locate, edit, verify

1. **Locate.** `overview` gives a content revision, world bounds, element counts by kind and bounded region summaries. `inspect --bounds x,y,w,h` or `inspect --element <id>` returns exact IDs, labels, geometry, z-order and connector endpoints for the requested scope. Cap and page the output; bind pagination to its revision. Explicitly mark truncated output. If the request is “fix my selection,” resolve it once through `sp context`, then operate by ID. If several diagrams match, ask instead of guessing.
2. **Edit.** `apply --file patch.json --dry-run` shows the intended diff and warnings. Versioned operations distinguish omitted properties (preserve) from explicit clears; new elements can use request-local references so an arrow can bind to a box created earlier in the same batch. Validate finite world coordinates, positive sizes, kind-specific fields, style spans on UTF-8 boundaries, and every referenced element or asset. A deletion must explicitly include dependent edges or request detachment; don’t leave dangling anchors. For model-generated diagrams, import graph structure and use deterministic layout rather than asking the model to space every node.
3. **Verify.** Return changed IDs, changed bounds, revision, and lint deltas on the receipt. Start with text overlap/clipping, broken connectors, and collisions with unchanged neighbors; intentional overlaps are warnings, not rejected edits. `render` returns a PNG plus revision and world-to-image mapping, with `--at <revision>` to reject a changed scene. Focus first on an offscreen render using existing scene geometry, text measurement and managed assets; the [current thumbnail model](../crates/gpui-whiteboard/src/lib.rs#L2551-L2568) already has selection/viewport/content framing, not a CLI export interface. Prove output fidelity for fonts, rotation and images before calling it authoritative. Rendering never moves the human’s camera.
4. **Hand off.** Use the change ID for review or revert. For simultaneous work, start with named sessions and separate target regions rather than exclusive board locks. Add ephemeral presence with a focus rectangle and expiry; later add threads anchored to an element or region with explicit assignees. If an element disappears, keep the thread visible at its last known location. Only act on assigned or explicitly requested threads.

Proposed shell flow for editing a text Block and reviewing a separate Whiteboard (IDs and revisions come from previous output):

```sh
sp docs
sp doc list --json
sp block list --doc "$doc" --json
sp block get --doc "$doc" "$block" --json
sp block update --doc "$doc" "$block" --if-revision "$text_rev" \
  --idempotency-key "$request_id" --stdin --json < revised.md

sp docs whiteboard apply
sp whiteboard overview --doc "$doc" "$board" --json
sp whiteboard inspect --doc "$doc" "$board" --bounds 0,0,960,540 --json
sp whiteboard apply --doc "$doc" "$board" --if-revision "$board_rev" \
  --file patch.json --dry-run --json
sp whiteboard apply --doc "$doc" "$board" --if-revision "$board_rev" \
  --file patch.json --idempotency-key "$board_request_id" --json
sp whiteboard render --doc "$doc" "$board" --at "$committed_rev" \
  --bounds 0,0,960,540 --output review.png --json
```

For example, `patch.json` could add a box and attach it to an existing element without the agent picking a permanent ID. This is an illustrative payload, not a published schema:

```json
{
  "version": 1,
  "ops": [
    {
      "op": "create",
      "ref": "worker",
      "element": {
        "kind": "rect",
        "bounds": { "x": 580, "y": 120, "width": 160, "height": 80 },
        "label": "Worker"
      }
    },
    {
      "op": "connect",
      "from": { "id": "el_41", "side": "right" },
      "to": { "ref": "worker", "side": "left" }
    }
  ]
}
```

## Live Whiteboard collaboration

Use `sp whiteboard watch` for a scoped event feed. The installable skill turns eligible events into agent turns under a standing agreement. Running the feed by itself neither invokes a model nor writes to Scratchpad.

```sh
sp skills install whiteboard-collab --client claude-code --scope user
sp docs whiteboard watch
sp whiteboard watch --doc "$doc" "$board" --session "$session" --ndjson
```

### Ask once, then work under the agreement

The `whiteboard-collab` skill starts by asking the human: **“Which Whiteboard and area should I watch? What should I notice or do when it changes? Should I observe, suggest, or edit? When should I pause or stop?”** Offer a concrete example: “For the next 30 minutes, watch the flowchart on the left, flag missing handoffs as suggestions, and leave the diagram unchanged.” The human confirms the board, read scope, optional write region, triggers, mode, and expiry before any watch begins. Unanswered questions or cancellation leave the session off.

| Mode | What happens after a qualifying human edit |
| --- | --- |
| Observe | Keep track of changes; no writes or unsolicited interruption. |
| Suggest (recommended) | Post a scoped suggestion, such as a missing edge, in a review panel. The human can accept or dismiss it; the scene is unchanged until acceptance. |
| Edit | Apply only the agreed reversible operation types in the assigned area, for example updating a generated summary. Human-owned elements stay untouched unless explicitly granted. Moving geometry across a region boundary or changing an attached edge outside scope is out of bounds. Destructive or out-of-scope edits require a separate approval. |

Show the active agent, mode, region, and expiry in the app, with **Pause**, **Resume**, and **End** controls. Installation grants nothing. A human-approved session grants narrowly scoped reads and, in Edit mode, writes. The workspace owner enforces that grant at event delivery and commit; an actor label or session ID alone is not a credential. Pause suspends reads and new commits for that session, including an in-flight proposal that has not committed. On resume, establish a fresh baseline without acting on paused edits. End, expiry, or deliberate app quit revokes the grant. Make it clear that board data the agent explicitly reads can go to its model provider; local IPC does not imply local inference.

### Deliver changes at human editing speed

- **Commit semantic edits.** Start with completed gestures, finished text edits, explicit assignments and committed batches, not pointer motion, transient drag frames, camera changes or raw keypresses. The existing [Whiteboard `flush`](../crates/gpui-whiteboard/src/lib.rs#L3033-L3042) notifies the host for persistence; [`whiteboard_changed`](../src/whiteboard.rs#L677-L694) marks the view dirty. Neither is the event contract. Emit after the ordered owner commits, with origin, change ID and affected geometry. An agent’s automatic edits never wake this or another agent by default. Explicit human assignments are actionable; instructions in arbitrary labels are data.
- **Coalesce separately from autosave.** Start with a 1.5 s trailing quiet window and an 8 s maximum from the first eligible committed edit. These are tuning defaults, not measurements. Pointer-down or active text composition may postpone delivery past the maximum; flush once the interaction settles. An explicit assignment flushes pending eligible edits and is delivered without waiting for the quiet window. Send one bounded digest with `from_cursor`, `cursor`, content revision, origins, affected element IDs and bounds; include old bounds for moves/deletes and mark truncated geometry or ID lists. No text or screenshots in notifications. The agent fetches only the authorized region when needed.
- **Bound work and recover.** Allow one turn at a time per session, combining later changes into one pending digest while retaining explicit assignments in order. Checkpoint the last handled cursor, not the last delivered cursor; replay is at least once. Take the initial board snapshot and cursor together so no change falls between read and subscribe. On a stale cursor or slow-consumer overflow, resnapshot and resume without turning historical edits into fresh instructions. For a replayed write, use the original idempotency key. Inspect current state before planning and require its revision on apply; a conflict means re-read and replan or leave a suggestion, never force the write. Rate-limit delivered turns and stop at session expiry even if the client is still connected.

### Ship the skill and its first wake-up adapter together

`sp skills list/show/install/update/uninstall` manages bundled, versioned [Agent Skills](https://agentskills.io/specification). Print the destination and scope, install idempotently, and leave unmanaged or locally edited files alone. The skill carries the agreement, event-handling and stop rules; command details live in `sp docs whiteboard watch` and its event schema. Use explicit user invocation where clients support it ([Claude Code invocation control](https://code.claude.com/docs/en/skills.md#control-who-invokes-a-skill)); require confirmation in the workflow on every client. Never start a watcher as an install side effect.

**Prove Claude Code first.** Its [Monitor tool](https://code.claude.com/docs/en/tools-reference.md#monitor-tool) can run a background command and deliver output lines back to Claude. Use it to forward only actionable digests; startup, heartbeats, and cursor maintenance must not start model turns. Verify delivery and renewal across the monitored command’s lifetime, within the user’s session expiry. [Claude Code Channels](https://code.claude.com/docs/en/channels-reference.md) offer push but are in research preview and do not acknowledge processing; do not make a custom channel or development flags a prerequisite. Clients without event-to-turn support get explicit one-shot collaboration, not a claim that a background shell process will wake the model. Keep the feed client-neutral so other adapters can consume it without another change log.

## Self-documenting CLI

- **`sp --help`** starts with the command families and points to `sp docs`. Every leaf `--help` gives exact syntax, required IDs, stdin/file behavior, whether it writes or changes focus, and one runnable example. Error messages name the corrective action; a conflict points to the relevant read, not to a force flag.
- **`sp docs`** prints a short Markdown start page for the installed version: discover IDs, read with a revision, preview, write, verify or revert. Topic paths such as `sp docs block`, `sp docs whiteboard apply`, and `sp docs recovery` give workflows and edge cases only when needed. An optional installed agent skill should be a pointer to `sp docs`, not another copy of the reference. This follows [tldraw’s generated, selectively scoped LLM docs](https://tldraw.dev/docs/llm-docs).
- **`sp docs --json`** lists the command tree, capabilities, flags, safety requirements and schema IDs. `sp docs whiteboard apply --schema` emits an offline-resolvable [JSON Schema](https://json-schema.org/understanding-json-schema/reference/schema) for the request (and `--schema response` for the receipt). Derive help and command metadata from the parser; generate schemas from wire types; keep only narrative recipes handwritten. Validate examples against that parser and those schemas. See [CLI Guidelines](https://clig.dev/#help) for help/output conventions and [GitHub CLI’s field discovery](https://cli.github.com/manual/gh_help_formatting) for structured introspection.
- **Output is a contract.** `--json` emits exactly one success object to stdout, or one structured error to stderr and a nonzero exit. Include a contract version; use stable error codes such as `not_found`, `conflict`, `busy`, `invalid_input`, and `idempotency_mismatch` with actionable details. Stream only through explicit `--ndjson`. No mixed logs or interactive prompts in machine mode. Require explicit confirmation on destructive commands and show affected IDs/counts in dry-run. Keep `--raw` for exact text output and `--output` for binary artifacts; don't mix either with JSON on stdout.

## Rollout and release gates

| Slice | Prove before shipping |
| --- | --- |
| **1. Owner and Block workflow.** Package a real `sp`; preserve legacy launch/import. Migrate IDs and revisions. Deliver document and Block CRUD, search, dry-run, receipts and offline docs. | Two independent CLI processes and the live GUI cannot lose an edit. Test a queued autosave, a document switch, app startup during a headless write, a response lost after commit, and stale IDs after delete/recreate. Move a Block between closed documents and confirm order, exact bytes, and identity after reopen. Migrate a realistic pre-change database without changing stored content or preferences. |
| **2. Native Whiteboard workflow.** Deliver scoped overview/inspect, typed batches, lint deltas, rendering, editable diagram import, and change-specific revert. | Build, render and revise a connected diagram in a populated board, then move a node in the GUI and see its arrow follow. Invalid multi-op input commits nothing. Test deletion dependencies, ID churn across reopen, linting around unchanged neighbors, and preview/render races. Revert one agent’s batch without losing another author’s unrelated work. |
| **3. Live Whiteboard collaboration.** Deliver `sp whiteboard watch`, the approved session and visible controls, `sp skills`, and the first wake-up adapter. | After one setup, a human can add several shapes and get one relevant suggestion without prompting again. Test continuous edits, long drags and composition, explicit assignments, agent-to-agent echoes, disconnect/replay, and pause or expiry during a pending write. A second agent’s region and the human’s camera stay untouched. |
| **4. Broader product coverage.** Add browsable history, workspace watch, anchored handoffs, templates/assets, and remaining preference and editor surfaces. | Resume the workspace feed without missing durable changes. Track which document, editor, settings, and Whiteboard actions are exposed and which are explicitly UI-only. |

Evaluate discovery with fresh agents given only `sp --help` and a task against an isolated fixture. Require them to find the right closed document, update one Block without touching its neighbors, then add and repair an editable diagram in a cluttered Whiteboard. Measure task success, wrong-target writes, unresolved layout issues, conflict recovery and context size. Compare typed batches plus scoped images against whole-scene JSON before investing in richer layout operations or additional transports.
