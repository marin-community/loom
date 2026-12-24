# Artifacts and reviews

Artifacts are versioned documents stored by Loom for a user to read: designs,
reports, plans, diagrams, and the session goal. They are not worktree scratch
files and do not need to be committed to survive session archive.

Review is the staged feedback system shared by Artifacts and Changes. A review
draft stays private until one explicit submission freezes and delivers it to the
agent conversation.

## Artifact contract

An artifact belongs to a repository and optionally to a branch. Branch-scoped
and repo-shared artifacts use the same public name; a branch-scoped artifact
shadows a shared artifact of that name for the session. The immutable internal
artifact ID keeps history and reviews attached to the document that was actually
read even if a name is deleted, reused, or shadowed later.

A write follows the same resolution as a read: it targets the artifact the
branch sees — its own copy first, then the repo-shared one — so editing a shared
document from a session appends a new shared revision rather than forking a
branch copy. Only a name that does not exist in either scope starts out
branch-scoped. `--repo` targets the shared copy explicitly, which is how a
branch that owns a copy still edits the shared document; such a write reports
the branch copy that keeps shadowing it (`shadowed_by` on the view), because
that branch's reads continue to show the copy.

Every write appends a revision. Reads use the latest revision by default and can
select an older one. Concurrent user and agent writes therefore create history
instead of overwriting a revision. Removing an artifact removes all of its
revisions; individual revisions are not pruned.

Archiving retires a document without destroying it. `artifacts.archive` sets
`archived_at`, which hides the artifact from every default listing — the session
panel, `loom artifacts ls`, catch-up, and the Slack/GitHub status cards — while
leaving the envelope, its revisions, reviews, and discussion threads intact.
Archived documents still resolve by name and id, so links, `artifact:<name>`
embeds, and their history keep working, and `artifacts.restore` clears the flag.
A write to an archived artifact is refused until it is restored, so a stray
write cannot quietly put a retired document back in front of every session in
the repo. The `goal` artifact cannot be archived.

Markdown is the primary format. The renderer supports GFM and Mermaid and
projects these live reference forms:

- `#41` resolves an issue and renders its current ledger status.
- `artifact:design` links another artifact.
- `![Run output](artifact:screenshot)` embeds an image artifact in Markdown.

References inside code spans or blocks remain literal. Smartdoc projection is a
read-time join: the document references issues, while the issue ledger owns task
state. An embedded image resolves the latest artifact visible to that session,
using the same branch-scoped-before-repo-shared lookup as an artifact read. A
plan is simply an artifact convention; there is no plan parser or sync engine.

Pass a local image path directly to `loom artifacts write` (for example,
`loom artifacts write screenshot /tmp/result.png`). The CLI reads and snapshots
the image immediately into a bounded `image` artifact, so the stored artifact
does not depend on that filesystem path and remains available when the dashboard
or execution is remote. Another Markdown artifact can embed it with
`![Result](artifact:screenshot)`. Local paths embedded inside arbitrary Markdown
are deliberately not a storage contract; write the image itself rather than
hand-building base64.

### The goal artifact

The session goal is the branch-scoped artifact named `goal`. It is the editable,
versioned source read by session restart, handoff, summary, and metadata
assistance. `branches.goal` is a synchronized cache for list and search paths,
not a second independently editable owner. Historical rows without a goal
artifact retain the cache as a compatibility fallback.

### The session doc

A profile may name a branch artifact as its sessions' doc with `doc_artifact`
(for example `doc`). It is the record of the work that people read and edit in
the session, and the agent keeps it current. Once the agent writes it, the
session gets a **Doc** tab that shows only that artifact, with its revisions,
source editing, and comments. It also stays in **Review → Artifacts**. The
session page opens on Doc when the doc exists as the page loads. A doc that the
agent writes while a person is on the page only adds the tab, so the person
stays where they are.

When a person saves a revision of the doc, Loom puts this message in the ACP
session's conversation inbox:

```text
A person edited the doc: revision 4 of the artifact `doc`. Read it with artifact_get.
```

The message never interrupts a turn: the session takes it when it next waits.
One message waits at a time, so edits made while the agent works arrive as one
message that names the newest revision. The agent's own revisions send nothing.
The profile's instructions say what the agent does with the message. A terminal
session gets no message: it has no inbox that holds one until the agent waits,
and text pasted into its terminal would mix with the agent's own work.

### CLI and UI

Artifact syntax, actor policy, risk, REST paths, and MCP projections come from
the operation registry. Use `loom artifacts --help` for local syntax,
`loom help artifacts` for the operation index, or `GET /api/operations` for the
running server's machine-readable contract.

Session **Review → Artifacts** lists branch and shared documents, renders a
selected revision, and exposes source editing as a secondary mode. Saving an
edit creates a new revision. `Show archived` in the list header includes retired
documents, and an archived document's toolbar offers Restore instead of Edit.
The panel can dock in the work area or open beside Conversation/Agent without
creating a global Artifacts destination.

Scratch is the inbound complement: Scratch is reference material the user gives
the agent; artifacts are documents the agent gives the user.

## Review contract

A review subject is exact and versioned:

- an artifact subject is the immutable artifact ID plus revision;
- the Changes subject is the session's bounded change-set version.

Listing a session's reviews returns submitted history plus the authenticated
creator's private draft. Creating a draft is recoverable: repeated creation for
the same creator and subject returns the existing draft rather than splitting
feedback across drafts.

### Draft

A draft contains an optional overall note and zero or more pending comments.
Artifact comments carry quote, prefix, suffix, block position, and revision
anchors; Changes comments carry stable old/new line coordinates from the typed
change set. Comments can be edited, deleted, and re-anchored before submission.

Every persisted mutation carries the current `expected_revision` and advances a
monotonic draft revision. A stale mutation returns the authoritative review so
the client can reload it for inspection instead of silently merging competing
edits. Moving a draft to a newer subject version is guarded: old anchors must be
re-anchored or explicitly acknowledged, while an overall-only draft can retarget
directly.

Draft mutations are creator-private and emit no branch-wide event. Other tabs
owned by that creator refresh their draft when they regain focus. Text still in
an open comment editor is browser-local until saved; dock, pop, and route changes
that would lose it are blocked with a save-or-cancel instruction.

### Submit

`Submit review` performs one transaction:

1. Verify the optimistic draft revision and current subject version.
2. Freeze the overall note and comments.
3. Render the exact delivery message on the server.
4. Record one `review_submitted` event.
5. Enqueue one delivery item.

The submitted review is immutable. Any authenticated operator may resolve or
reopen a submitted comment or retry failed delivery, but only the draft creator
may mutate or discard draft content.

ACP delivery enters a protected conversation inbox separate from retractable
operator prompts. Inbox consumption, journal delivery key, and live-turn claim
share one logical boundary so recovery cannot start a second turn for a review
already recorded in the journal. A newly submitted review replaces ordinary
live ACP work with one visible review turn instead of waiting behind an
unbounded agent turn; a standalone Stop still pauses automatic delivery, and a
retry never interrupts the review already in flight. Offline delivery remains
queued without consuming an attempt, and fenced leases prevent a stale worker
from regressing state. Terminal delivery is at-least-once.

If the reviewed artifact is later removed, submitted history remains readable by
stable review ID. Legacy artifact discussion threads are accepted only as
compatibility history; new feedback uses staged reviews.

The REST routes and storage ownership are catalogued in
[Architecture](ARCHITECTURE.md#rest-api). The agent workflow and reference
conventions live in [the smartdoc skill](../.agents/skills/smartdoc.md).

## Worktree file links

To share a file without copying it into the artifact store, run
`loom sessions url --path reports/index.md`. The command prints a public Loom
link of the form `/s/<session-id>/files/reports/index.md`, with path segments
URL-encoded. Paths are relative to the session's worktree and may name untracked
or ignored files. To link a file in another session, use
`loom sessions url <session> --path <path>`.
The same command shares images directly: `loom sessions url --path plots/loss.png`.
Preview selection and downloads use a shared MIME database rather than a list
of image extensions in Loom.

The file viewer shares Markdown, sandboxed HTML, and image previews with the
artifact viewer, and also displays plain text. Markdown images and
links resolve relative to the file; an absolute spelling is served through
the session's image endpoint when it names a file inside that session's own
worktree, raster formats only — anything else degrades to a card naming the
source.
HTML previews accept self-contained pages,
as HTML artifacts do. Text previews are limited to 2 MiB; binary and larger text
files offer a download. File links show current worktree contents on load or
Reload, with no artifact revisions or comments. They require the same session
access as other Loom pages, reject paths outside the worktree (including
symlinks), and stop working if the file or worktree is removed.
