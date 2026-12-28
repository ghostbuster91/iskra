# ADR-0018: Request IDs Pair Replies with Requests

- **Status:** Accepted
- **Date:** 2026-12-07

## Context

The GUI talks to the server over one connection and sends many messages. Some get an answer
(`Ok`, `Error`, `SendRefused`, `ExtractedText`), some get none, and the server also pushes frames,
layouts and events on the same stream. Nothing in a reply said which request it answered.

The GUI worked around that by guessing: a FIFO of "what is this `ExtractedText` for", and a
single slot for the notes riding on the last agent paste. Both broke as soon as the server answered
a request with `Error` (pane gone) or two requests overlapped: a yank opened a note prompt,
delivered notes came back on a later unrelated refusal, refused notes were lost. Agent sends also
showed "Sent to agent" before the server had answered.

The options were:

1. Keep guessing, with more bookkeeping per case.
2. A private, short-lived connection per request whose answer matters (what the CLI does). Exact,
   but a second pattern next to the shared connection, and the request is no longer ordered with
   the keys the user types right after it.
3. A request id on the wire.

## Decision

Add a request id (option 3) with non-recursive request/reply enums rather than a field on each
message or a self-recursive `Box<ClientMsg>` / `Box<ServerMsg>`:

- `ClientMsg::Request { id: RequestId, request: WireRequest }`: the client picks the id.
- `ServerMsg::Reply { id: RequestId, reply: WireReply }`: the server answers each request with
  exactly one reply carrying the same id.
- Only messages with a single direct answer belong in `WireRequest` (`SendText` and `ExtractRange`
  today), answered by one server function (`answer_request`) shared by the bare and wrapped paths.
  Unsupported requests are unrepresentable on the wire, and because `WireRequest`/`WireReply` are
  non-recursive, nested frames cannot overflow the daemon's stack during `postcard` deserialization.
- Bare messages behave as before. The CLI keeps one request per connection and doesn't wrap.
  *(Amended 2026-12-28: `WireRequest` has grown to cover most of what a client can ask, and the CLI
  sends requests, too. `answer_request` answers those that the event loop can answer at once.
  `LocatePath` and `OpenInEditor` wait for a worker thread, `SearchHistory`, `ImportHistory` and
  `DeleteFromHistory` for the history thread, and `CallPaneMethod` for the client that serves the
  method. So replies can come in another order than their requests: only the id says which is which.)*
- The GUI keeps `pending_requests: HashMap<RequestId, PendingRequest>` saying what each request was
  for, and finishes it when its reply arrives. A pane exiting or a session switch drops pending
  text requests; pastes always finish.

`PROTOCOL_VERSION` 32 → 33. Both variants sit after the frozen prefix (ADR-0016).

## Consequences

- The GUI knows the outcome of each paste: notes leave their pane only on `Ok`, and "Sent to agent"
  appears only once the server took the paste.
- Requests stay on the shared connection, ordered with the user's keys.
- New request types opt in by adding a variant to `WireRequest` (and `WireReply` if needed) and
  answering it in `answer_request`; their replies need no new correlation code.
- No heap indirection (`Box`) and no recursion risk on the wire.
- A wire change: after upgrading, sessions on the v32 daemon are reached through `iskra daemons`
  (ADR-0016) until they end.
