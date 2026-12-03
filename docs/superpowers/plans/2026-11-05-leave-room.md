# Leave Room Implementation Plan

> **For agentic workers:** Use superpowers:executing-plans to implement this plan task-by-task.

**Goal:** Let participants leave a room and return to the start screen.

**Architecture:** Emit `WindowCommand::LeaveRoom` from the room rail and compact
sheet. The window remembers the recovery ticket, closes pop-outs, clears room UI
and GPU tiles, and awaits `RoomView::leave` in the background before showing Start.

**Tech Stack:** Rust, egui, winit, tokio.

**Spec:** `docs/superpowers/specs/2026-11-05-leave-room-design.md`

## Global Constraints

- Preserve the existing unrelated window maximization edits.
- Reuse `Room::leave`; other participants remain connected.
- Retain nickname and recent rooms, await cleanup on application exit.

## Review Focus

- Wide and compact layouts must both offer Leave room.
- Share and application-listing tasks must release their room references.
- Closing the window during cleanup must await the cleanup task.
- Late share events must not pollute the next room's state.
- A leave command takes precedence over other window commands in its frame.

## Task 1: Leave action and lifecycle

**Files:** commands.rs, ui/members.rs, ui/mod.rs, room_view.rs, window.rs,
participant.rs and tests/ui_flow.rs under crates/app.

**Interfaces:** `WindowCommand::LeaveRoom`, `RoomView::leave(self)` async,
`AppEvent::RoomLeft`, retained pending-leave task in App and Shutdown.

- [x] Add a headless egui test clicking Leave room at wide and compact widths;
  first verify failure because the button is missing.
- [x] Add RoomView cleanup coverage for in-flight tasks and room rejoining.
- [x] Implement the command, UI and asynchronous lifecycle transition.
- [x] Run focused tests, app tests, formatting and clippy; review the diff.
- [x] Attempt the Repowise refresh and check stored health for touched source files.

## Verification and review

- The button test first failed with missing visible text, then passed at widths
  390, 799 and 1280. Cleanup coverage exercises an active blocking listing,
  cancellation of a share task, reference release and joining again.
- Final workspace verification: 653 tests passed. Review identified a race
  between completion events and release of task-owned room references; both
  successful open and share completion now join their worker before clearing it.
- Existing `assert_eq!(attributes.maximized, true)` triggers
  `clippy::bool_assert_comparison`. Left the user's edit intact; all-target
  clippy passes with only that lint allowed.
- Repowise update stalled without progress, including an index-only attempt;
  interrupted the update processes. Stored health reports existing complexity
  and churn findings, so it was not used to claim any health improvement.
