# Result: dormant conversation state in format 5

A conversation is a distinct, interactive run with one node and no worker
checkout, source branch, parent, resident policy or tmux placement. Its cwd is
borrowed and recorded with filesystem identity, including directory birth time
so inode reuse cannot silently admit a replacement. Filesystems that cannot
provide birth time cannot admit a conversation. Replay validates the journal,
not the current filesystem; a replaced directory blocks new admission, not
historical reads.

The initial verified native binding reserves a canonical native store/session
identity under the logical Taskfleet home. Reservation precedes the journal
append; a crash between the two may strand the reservation but cannot reassign
it. A park request fences sends before stopping the owner. Park retains history
and the reservation. Resume compares the observed parked revision, requires
recorded containment, verifies the original workspace and reservation, then
reserves one fresh generation. The resumed owner must verify the same native
store and session. Idle, turn and dialog
metadata also compare the observed epoch and revision at claim; a dialog that
changed, expired or closed cannot be answered using its old target. This does
not dispatch a prompt or grant a native permission.

## Decisions and qualification boundary

- The published 0.29.1 predecessor writes format 4. Conversation writes are
  confined to isolated format 5; unpublished development format-5 writers
  are not compatible predecessors. Public create and the existing structured
  worker owner do not activate conversations. The upgrade survey continues
  to refuse dormant structured records rather than treating containment as
  permission to switch writers.
- The reservation is scoped to one logical home and is not garbage-collected.
  A qualified adapter must derive the same native store identity across its
  profiles, guard the cwd it actually enters, and retain sole process ownership.
  Selection of another logical home is not a way to import a native session.
  Import from another process or product still needs ADR 0007's exclusive
  cutover and proof that the previous writer is gone.
- No real conversation smoke was run: this step has no production launch or
  sign-in route. A later smoke needs the qualified adapter and exact native
  binary, a disposable workspace and isolated format-5 home, a bounded turn
  under the same signed-in Unix user and profile, and evidence for settlement,
  native resume on a new process, permissions, interruption, and restart.
  Pi and Codex need their qualified RPC/app-server routes; Claude needs the
  pinned SDK helper and the profile's allowed subscription or other reviewed
  route; Antigravity needs an installed ACP client and a manual-only profile.
  Sign-in is driven from Habitat Settings; Taskfleet does not run login flows.
