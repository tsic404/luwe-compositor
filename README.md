# luwe-compositor

`luwe-compositor` is the LUWE user-level session compositor. It runs once per
graphical login, owns the session's window tree, workspaces, focus, hit
testing, Scope, and user policy, and delivers the session's final Domain
output through the Seatloom client SDK. It is not the system compositor:
Seatloom (`seatloomd`) owns devices, seats, trusted UI, physical output, and
cross-Domain isolation.

## Where it sits

- One instance per authenticated graphical login, started and supervised by
  `luwe-session`; failure is contained to its own Domain.
- Consumes Seatloom's producer protocol (C-90/C-91) through the Seatloom
  compositor SDK (`seatloom-sdk`); Seatloom owns authorization and the final
  physical commit.
- Terminates native Wayland clients directly and X11 clients through
  `libxserver`; neither adapter grants system permission.
- Owns windows, workspaces, focus, hit testing, Scope, and user-level effects;
  these are session facts, not system authorization.

## Design intent

- Keep window, workspace, focus, and user-policy facts inside the session
  Domain; the system sees only authorized Domain output.
- Map Wayland and X11 sources onto one window/surface/frame model without
  inventing protocol semantics or treating protocol feedback as physical
  presentation.
- Take the render backend and capability tiers from Seatloom's negotiated
  capabilities; unsupported or unverified tiers fall back to the verified
  Buffer path and are never advertised as available.

## Status

Repository skeleton. Implementation is tracked in the LUWE project:

- TSI-5263 — `luwe-compositor` implementation epic
- TSI-5264 — `seatloom` client-compositor example that exercises the Seatloom
  SDK and announced capability surface

The authoritative design is in the project design repository
(`tsic/lume-design`), under `luwe-compositor/`:

- `luwe-compositor/01-scope.md` — scope and boundaries
- `luwe-compositor/design/sources.md` — Wayland/X11 source adapters
- `luwe-compositor/design/modules.md` — session compositor modules
- `luwe-compositor/design/contracts.md` — session-side contracts
- `luwe-compositor/design/render-backends.md` — user render backend adaptation

Build, test, and CI entry points are added by the implementation work.
