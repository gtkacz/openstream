# Leave room

Add a visible **Leave room** action in the room rail and compact Room sheet.
It immediately closes pop-outs and starts cleanup, then returns to the start
screen with the nickname preserved. Sharing, watches, audio and background
tasks must stop. Other participants remain connected, including when the
creator leaves. Preserve recent-room recovery tickets.

## Approaches

Use the existing `Room::leave` backend through a window command. A confirmation
dialog adds friction to a reversible action; leaving immediately is the default
chosen following approval of the proposed behavior. Exiting the application
would prevent users from creating or joining another room in the same window.

## Constraints

Reuse Rust, winit and egui. Do not change the wire protocol or room ownership.
Show a leaving state while cleanup runs; do not open another room until cleanup
finishes. Closing the app during cleanup must await it. Keep existing unrelated
window maximization edits.
