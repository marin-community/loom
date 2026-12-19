# MCP and profile control plane

Profiles choose provider-neutral MCP capability groups. Loom resolves that
selection into content-addressed policy before launch; agent adapters
translate the snapshot into provider-specific runtime configuration only at the
final boundary.

## Ownership

- **The registry describes capability.** Each builtin, custom, or remote entry
  has a stable identity, group, version or revision, and content digest.
  Builtin and custom entries also pin exact tool names and advertised schemas. All
  builtin entries share Loom's aggregate server descriptor.
- **A profile selects and pins policy.** `mcp_access` is `none`, `all`, or an
  explicit group list. Saving the profile resolves enabled registry content and
  pins the exact identities, digests, custom revisions, and tool schemas to that
  profile revision.
- **A profile owns deployment instructions.** Its optional multiline
  `instructions` are appended to the first prompt for every origin selecting
  that profile. They are visible through the profile API and Settings UI and
  should contain organization workflow and response conventions, never secrets.
- **A session owns launch history.** Launch copies the resolved profile and MCP
  policy into the concrete snapshot stamped for that runtime launch. Recovery
  and adoption retain that selection, omitting capabilities that no longer
  exist in the builtin registry.
- **Adapters own translation.** Claude, Codex, and later runtimes receive their
  native `mcpServers` and permission representation from the same stamped
  provider-neutral policy.

This separates operator intent from executable configuration. Profiles never
store arbitrary MCP commands, and provider-native permission strings do not
name Loom integrations.

## Registry

Builtins are trusted code shipped with Loom. Their content digest covers the
adapter identity, capability metadata, ordered tools, and advertised schemas.
Builtins provide resource families for context, channel, artifact, session,
permissions, issues, fixed-repository GitHub, persistent watch state, and Slack
messaging. Watch state (`loom/watches/state@v1`, group `watch`) and scheduled
Slack posting (`loom/messaging/post@v1`, group `messaging`) are independent
capabilities.
One `loom` stdio server exposes every selected tool under a domain-qualified
name. The tools call Loom's typed REST client and return
machine-readable `structuredContent`; service credentials and provider routing
remain in the server.

The exact resource families, tools, versioned bundles, and digests are
code-registered. Inspect them with `loom mcp registry`, and join
tools back to the transport-neutral contract with `loom help --json` or
`GET /api/operations`. Removed capability identities are ignored when an older
profile or session is launched; they are not retained as registry aliases.

`channel: "self"` and `session: "self"` resolve through `sessions.context`.
Artifact writes are create-or-append operations and may supply `base_rev` for
optimistic concurrency. Channel sends may supply `idempotency_key` and return
one receipt per runtime or external binding.

Custom definitions are administrator-authored Python MCP servers stored as
immutable sqlite revisions under absolute identities such as
`/engineering/search/docs`; the first segment is the selectable group. Saving a
definition runs real MCP initialization, `tools/list`, and optional tests
through `uv run --script`. Failed or disabled definitions cannot enter a newly
saved profile revision.

Custom source starts with a cleared environment plus Loom-controlled interpreter
and uv-cache paths and session-scoped Loom API context. Runtime discovery and
calls are filtered to the exact stamped tools even if a script later advertises
more. Custom definitions cannot shadow builtin-reserved groups or enter a
restricted profile.

Custom code is dependency-contained operator code, not an operating-system
sandbox. Repository content cannot provide executable MCP configuration.

Remote definitions register an HTTPS Streamable HTTP endpoint and a credential
source under the same absolute grouped identities as custom definitions. Loom
versions the URL and authentication policy; profiles and sessions pin that
revision. It passes selected remotes to
ACP agents as native `type: http` server descriptors. No local proxy process is
started.

Remote authentication is explicitly configured as absent, read from one
launch-environment variable, protected by Google Cloud IAP, or authenticated
with a Cloudflare Access service token (`cf_access_service_token`). For IAP,
Loom mints an identity token from the host workload identity for the configured
OAuth audience. For Cloudflare Access service tokens, Loom resolves
`client_id_env` and `client_secret_env` from the session launch environment or
the Loom server environment (failing closed when either variable is missing or
empty) and sends them as `CF-Access-Client-Id` and `CF-Access-Client-Secret`.
Registry and session views expose only header names and credential sources. IAP
tokens are minted when an ACP process starts, including recovery; ACP does not
provide a mid-session header-refresh callback, so a continuously running process
may need recovery after the token expires.

The remote endpoint is the execution trust boundary. The ACP provider discovers
its current inventory with MCP `tools/list`; Loom grants the selected server as
a whole and does not hard-code or proxy its tools. Register endpoints whose
exposed inventory is itself controlled and versioned; use a proxy transport if
runtime filtering or credential refresh becomes a requirement.

## Revisions and resolution

Profile, profile-environment, and MCP-policy edits share an optimistic profile
revision. Creating and cloning profiles are insert-only. A retired profile name
keeps a monotonic tombstone generation so a stale preview cannot match a later
profile recreated under the same name.

The launch resolver returns:

- the selected profile and resolver revisions;
- concrete agent, model, effort, protocol, and mode;
- launch policy and provenance;
- exact MCP capability identities and revisions;
- capacity and validation results.

Create must present those revisions. Drift returns a conflict with a fresh
preview rather than silently changing the launch. The resulting
`resolved_launch` and MCP snapshot are the auditable runtime contract.

Registry edits do not widen sessions or saved profile revisions. A removed
builtin capability is omitted on the next launch. Loom refuses to remove a
server pinned by a profile, or the last server in a group still named by an
explicit profile selection.

## Restricted sessions

Restricted profiles add a tighter trust boundary:

- they are strict, environment-cleared ACP automation profiles;
- they suppress repository-controlled agent configuration and the normal Loom
  prelude;
- they admit only reviewed builtin capabilities and reject custom MCPs;
- exact expanded permissions are stamped on the session;
- unmatched permission requests are rejected;
- server-side tools fix the repository and external thread from trusted session
  context;
- provider credentials remain in Loom and never enter the agent process.

The stock `github_comment` profile carries policy, not credentials. Loom calls
GitHub through its App client while executing the fixed operation, minting a
short-lived repository-scoped installation token internally.

See [Restricted sessions](restricted-sessions.md) for automation identity,
idempotency, and deployment boundaries.

## Operator commands

```sh
loom mcps get
loom mcp show loom/github/comment@v1
loom mcp add /engineering/search/docs --file server.py --tests test_mcp.py
loom mcps remote create /marina/api --label "Marina API" \
  --url https://marina.example.com/api/marina/mcp/ \
  --auth '{"type":"iap","audience":"IAP_CLIENT_ID"}'
loom mcps remote create /marina-read/api --label "Marina read-only API" \
  --url https://marina.example.com/api/marina/mcp/read/ \
  --auth '{"type":"cf_access_service_token","client_id_env":"MARINA_CF_ACCESS_CLIENT_ID","client_secret_env":"MARINA_CF_ACCESS_CLIENT_SECRET"}'
loom profile add ops --agent codex --mcp github,messaging
loom profile show ops --effective
```

Settings exposes the same registry and resolved profile views. API and CLI reads
show environment names, source kinds, references, and update times but never
literal secret values.
