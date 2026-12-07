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

Add a request id (option 3) as a generic wrapper rather than a field on each message:

- `ClientMsg::Request { id: RequestId, msg: Box<ClientMsg> }`: the client picks the id.
- `ServerMsg::Reply { id: RequestId, msg: Box<ServerMsg> }`: the server answers a wrapped request
  with exactly one reply carrying the same id, wrapping whatever it would have answered the bare
  message with.
- Only messages with a single direct answer can be wrapped. Today that is `SendText` and
  `ExtractRange`, answered by one server function (`answer_request`) shared by the bare and wrapped
  paths. Anything else is answered with a wrapped `Error`, so a request never goes unanswered.
- Bare messages behave as before. The CLI keeps one request per connection and doesn't wrap.
- The GUI keeps `pending_requests: HashMap<RequestId, PendingRequest>` saying what each request was
  for, and finishes it when its reply arrives. A pane exiting or a session switch drops pending
  text requests; pastes always finish.

`PROTOCOL_VERSION` 31 → 32. Both variants sit after the frozen prefix (ADR-0016).

## Consequences

- The GUI knows the outcome of each paste: notes leave their pane only on `Ok`, and "Sent to agent"
  appears only once the server took the paste.
- Requests stay on the shared connection, ordered with the user's keys.
- New request types opt in by being answered in `answer_request`; their replies need no new
  correlation code.
- `Box` costs one allocation per wrapped message. Wrapped messages are user actions, never the hot
  path; keystrokes and frames stay unwrapped.
- A wire change: after upgrading, sessions on the v31 daemon are reached through `iskra daemons`
  (ADR-0016) until they end.
