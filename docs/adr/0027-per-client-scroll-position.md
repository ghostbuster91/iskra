# ADR-0027: Each Client Has Its Own Scroll Position

- **Status:** Accepted
- **Date:** 2026-12-17

## Context

A pane's scroll position was the viewport of its `libghostty-vt` terminal, and there is one of those per pane. `ClientMsg::Scroll*` and `JumpPrompt` moved it, and the frame that followed went to every viewer. [ADR-0015](0015-pane-views-separate-from-layout.md) made it possible for several clients to view one pane and left this as a tradeoff: two viewers scrolled together.

That is wrong for the cases views were added for. One window reading history pulled a second window showing the same session away from its prompt. Typing in either threw both back to the bottom. A dashboard that watched an agent's pane lost its place whenever somebody scrolled the agent's own window.

The pieces that made scrolling shared are the same ones that make frames cheap. `libghostty-vt` keeps one render state per terminal, which tracks the dirty rows of the one viewport. The pane's `RowShadow` remembers the rows last published to all viewers, so that one frame can be built once and sent to all of them.

## Decision

1. **A scroll position belongs to a client and a pane.** A client either **follows** a pane or has a **scrolled view** of it: a place in its history, kept on the server per `(client, pane)`. `Scroll`, `ScrollTop`, `ScrollBottom`, `ScrollToRow` and `JumpPrompt` keep their wire form and now mean "move my view". Nothing a client does to its view reaches another client.
2. **The terminal's viewport stays on the active area.** Followers are sent the pane's live frames, built once for all of them against the pane's shared `RowShadow`, as before.
3. **A scrolled view is sent frames of its own.** Its rows are read by moving the terminal's viewport to the view, taking a full snapshot, and moving it back (`Terminal::with_viewport_at`), then diffed against a `RowShadow` that belongs to the view, so a wheel tick still ships as `row_copies`. The view also keeps its own Kitty placements. Because the move loses the terminal's record of which rows were dirty, the pane's next live frame snapshots every row and lets the shared `RowShadow` find the ones that changed.
4. **A view stays on its rows.** Its top is a tracked row (a mark), so output, scrollback pruning and reflow leave it on the text it showed. History rows do not change, so a parked view is sent rows again only when it reaches into the active area, or did when they were last sent: a burst can change a row and push it into history between two frames. Otherwise it is sent a frame without rows when the scrollbar numbers, the title, the keyboard flags or mouse tracking changed, and nothing when they did not.
5. **Leaving and joining the followers goes through a frame that says what the client holds.** A follower that scrolls starts its view from a copy of the pane's shared `RowShadow` and placements, which describe what it holds. A client that returns to the bottom is sent the shared rows as a diff against the rows its view left it with, after those shared rows were brought up to the terminal: with the frame the other followers were due anyway, or silently when there are none. So coming back down a few lines is row copies, and no other client is sent anything on the returning one's account. Only when the shared rows are not all known (nobody has been sent the pane at its size) is every follower sent a forced full frame.
6. **Typing takes the typist back.** A key press that writes to the pane, or a paste, returns the client that sent it to the bottom of the pane. A key that writes nothing, such as the lone Ctrl or Shift a compositor reports before a binding's key, leaves the view alone, so a GUI binding such as entering copy mode keeps the place it was pressed on. Other clients stay where they are. Enter alone from a window that reads history only takes it back and is not sent (added 2026-12-29): the window was not showing the prompt, so what is on it is not for running. Its repeats and its release are kept too. Enter with a modifier, every other key, and Enter from `iskra send-keys` are sent as before, so a line typed without looking still runs: its first key takes the view back.
7. **When a view has nowhere to be, the client follows.** That is the alternate screen, a cleared scrollback, or the bottom catching up with the view. When the rows under a view are pruned, the view goes to the top of what is left. A held view (point 10) is never dropped this way. The wheel over such a program does what it does in other terminals (`ClientMsg::Wheel`, added 2026-12-27): it presses the arrow keys, unless the program tracks the mouse or turned that off (DEC mode 1007).
8. **Coordinates a client sends are in what that client is shown.** `QueryHyperlink` takes a row of the client's screen, so the server resolves it against that client's view. Absolute rows shift when old scrollback is dropped. A frame of a scrolled view says how far (`WireFrameUpdate::rows_moved`), so that a copy mode cursor or selection stays on its text, and the server corrects rows the client names before it was told.
9. **A view lives as long as its client is connected and the pane exists.** It survives a tab or session switch, and the client is sent every row of it when it views the pane again. It does not survive a reconnect.
10. **A client can hold its view** (`ClientMsg::HoldView`, added 2026-12-18). The GUI holds the view of the pane its copy mode is in, because text that moves under a copy mode cursor cannot be read or selected, and while flash or hint labels are on the other panes, theirs too. Output does not move a held view, even one held from the bottom: a client following the pane is given a view on the live screen, and the output arrives below it. Scrolling moves a held view as usual, and to the bottom it stays held there. Where point 7 would drop a free view, a held one shows the live screen; one whose screen switched lands on the bottom of the other screen. Let go, a view held from the bottom, or moved back there, follows the pane again, and one scrolled into history stays where it is. The GUI reconciles the hold with its copy mode once per turn, and lets go first before a paste, a key for the pane or a return to the bottom, so that output in between cannot leave the client short of the bottom.

## Consequences

- **Pros:**
  - Two windows, or a window and a watcher, read different parts of one pane with one VT parse.
  - `iskra capture` without `--lines` always returns the live screen. It used to return wherever some window had left the pane scrolled.
  - The GUI did not change: it already drew what its frames said and scrolled by asking.
  - With nobody scrolled the frame path is the old one plus one comparison.
- **Tradeoffs:**
  - A frame for a scrolled view costs a full snapshot, as a scroll always did, and makes the pane's next live frame a full snapshot too. That is CPU on the server thread; the wire carries the same rows.
  - A view that reaches into the active area, or sits at the top of a scrollback that is being pruned, is rebuilt with every frame of output. So is a view held from the bottom, until enough output has gone below it.
  - A client whose view is dropped under it (point 7) costs every follower of the pane one full frame.
  - A view holds a second copy of a screen of rows (`RowShadow`) and one tracked row. Marks are limited per terminal and shared with agent turns; a view that cannot get one stays on a row number and drifts when pruning shifts the rows.
  - Colors an application changes at run time (OSC 4, 10, 11) reach a parked view only when its rows are next sent.
  - The views themselves changed no message's form. `HoldView` (point 10) raised `PROTOCOL_VERSION` to 51.
- **Guardrails:**
  - Outside `Terminal::with_viewport_at`, never move a pane terminal's viewport.
  - After `with_viewport_at`, the next snapshot of the active area is a full one (`Pane::live_stale`).
  - A frame built by `build_frame_update` goes to all of the pane's followers and to no scrolled viewer. A view's frame goes to its one client. This replaces the first guardrail of ADR-0015.
  - A client moves between following and a scrolled view only together with a frame diffed against what it holds, or a full one.
  - A client is made a follower only after the pane's shared `RowShadow` is current (`rejoin_followers`): a frame built from stale shared rows would show the pane as it was.
