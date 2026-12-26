# spreadsheet-session

The screen's side of the workbook. [`WorkbookSession`](../../crates/spreadsheet-session/src/session.rs) knows what is selected, what is
being typed and what is visible. It turns user actions into commands and applies the engine's events.

It never waits, and it cannot touch the workbook, because it depends on [core](core.md) alone.

**Used by:** [desktop-app](desktop-app.md).

## Files

| File | What is in it |
|---|---|
| [`lib.rs`](../../crates/spreadsheet-session/src/lib.rs) | What the crate offers. |
| [`session.rs`](../../crates/spreadsheet-session/src/session.rs) | The session: selection, editor, commands, events, closing. |
| [`session/input.rs`](../../crates/spreadsheet-session/src/session/input.rs) | Key presses ([`GridInput`](../../crates/spreadsheet-session/src/session/input.rs)), Ctrl+Arrow, going to a named cell. |

## How it works

**In and out.** The window calls methods such as [`select`](../../crates/spreadsheet-session/src/session.rs) or
[`commit_edit`](../../crates/spreadsheet-session/src/session.rs). Once per frame it collects the commands with
[`take_commands`](../../crates/spreadsheet-session/src/session.rs), and passes the engine's events to [`apply_events`](../../crates/spreadsheet-session/src/session.rs).

**Typed values show at once.** [`commit_edit`](../../crates/spreadsheet-session/src/session.rs) puts the value over the screen's copy
and sends the command. When the engine has finished it, the overlay goes away and the engine's value
is there. If it was refused, the old value comes back.

**One editor, two places.** The formula bar and the field in the cell edit the same text,
[`edit_buffer`](../../crates/spreadsheet-session/src/session.rs).

**Keys wait their turn.** After Ctrl+Down the target may still be loading. If the next keys acted at
once, they would hit the cell the jump started from. So [`input`](../../crates/spreadsheet-session/src/session/input.rs) puts keys in
a line while a jump or an edit waits, and [`run_waiting`](../../crates/spreadsheet-session/src/session/input.rs) carries them out
afterwards. A click or Escape empties the line.

## Watch out for

- Send key presses through [`input`](../../crates/spreadsheet-session/src/session/input.rs), not to the methods behind it.
- Commands that name positions must carry the version of the maps they were made for.
- The selection belongs to the screen, everything else to the engine.

## Tests

[`tests.rs`](../../crates/spreadsheet-session/src/tests.rs) connects a session with a real engine and, after every step, checks that the screen
shows what the engine holds. [`tests/threaded.rs`](../../crates/spreadsheet-session/tests/threaded.rs) uses the real threads and a real file.
