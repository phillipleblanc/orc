# Product

<!-- impeccable:product-schema 1 -->

## Platform

macos

## Users

A developer who runs several coding agents (Claude Code, Codex, Pi, Antigravity) and shells at once on a Mac, checks on them throughout the day, and picks them up from another Mac, a Windows PC or a phone.

## Product Purpose

Orc is a native macOS home for coding agents. Sessions run in a background runtime that outlives the app, and Orc shows which agents have finished, which wait on an answer and which are still working. Success: the user always knows which agent needs them and can answer it from wherever they are.

## Positioning

Sessions live in a persistent runtime, not in the window. A model writes each agent's status from its transcript without interrupting it. The same sessions are reachable from the app, the `orc` CLI, a paired phone and another paired computer.

## Operating Context

Orc stays open all day beside the work: a sidebar of sessions and one terminal. Pairing a device is occasional: a phone or computer is paired once, and the device list is visited rarely, to see what is connected or to revoke an old grant. Phones and computers reach the Mac over a LAN, Tailscale, or a relay host that forwards the runtime's port.

## Capabilities and Constraints

- A pairing link carries a grant: mobile scope for a phone, full control for a computer (everything Orc can do except pairing and revoking devices). Links are private; every grant can be revoked.
- The runtime names every phone "Phone"; a computer gets the name given when pairing it.
- Keyboard focus belongs to the selected session's terminal.
- Built from source for Apple Silicon Macs on macOS 14 or later.

## Brand Commitments

- Orc's icon: an orc peering over a terminal window.
- The window takes its colours from the terminal's theme; Orc's own UI uses the theme's colours, not system greys, with type as tight as the terminal's.
- UI copy is plain and direct, one term per idea.

## Evidence on Hand

Screenshots in docs/images (main window, Session Overview, Workbench). No testimonials, user counts or benchmarks exist; do not invent them.

## Product Principles

1. The agents' work comes first; Orc's chrome stays quiet until something needs the user.
2. Say what a thing is and what it does, in plain words.
3. Access is visible: anything that grants access says so, and can be revoked from where it is listed.
4. The same sessions everywhere: app, CLI, phone and other computers.
