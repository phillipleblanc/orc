# Plan: remote hosts

Status: phases 1 to 5 are in: the runtime on Linux (`scripts/build-linux-runtime.sh`, see
[development](../development.md#linux-runtime)); the group, with listing, forwarding, queued messages, attaching
and creating across hosts; `orc exec` with each host's policy for the others (see
[slim/README.md](../../slim/README.md#hosts)); `orc host add`, `update`, `remove` and `check` with the
Devices sheet's Hosts (see [the CLI](../cli.md#hosts)); and Orc.app and the phone across hosts (see [the app](../app.md) and
[the phone](../phone.md)).

Agents keep working on another machine while this Mac is asleep, offline or travelling. Several Orc runtimes join one
group. One of them, the **primary**, is a machine that stays on (a Linux box at home); every other runtime, this Mac
included, is a **member**. In Orc.app, the `orc` command and the phone, a session on any host looks and acts like a
local one: it is listed with where it runs, and it can be messaged, attached to, closed and read from anywhere. While
a host is unreachable, its sessions keep their last known state, marked offline.

## Design

- **Members dial the primary; nothing dials a member.** A member opens one encrypted WebSocket to the primary (the
  existing E2EE protocol, with a runtime-scope grant of kind `host`) and keeps it open, reconnecting with backoff. The
  primary reaches a member only over that connection, so a Mac that blocks inbound connections or changes networks
  still works. The transport is the LAN or a VPN such as WireGuard; SSH is used only to install and update a host.
- **The primary holds the group's state**: the hosts, the shared projects, each host's sessions, agents and briefs
  with the time they were last seen, and the queues for hosts that are away. Each member keeps a copy, refreshed over
  its connection, so its own clients list every host at once and keep working with no network.
- **Clients talk only to their own runtime.** Orc.app and `orc` on this Mac use the local socket as today; the local
  runtime answers for its own sessions and forwards anything addressed to another host. The phone and other
  computers pair with the primary and see every host through it.
- **Projects are shared.** A project has one name and a checkout path on each host that has it. A host's newly
  registered project joins an existing one when its repository's `origin` remote matches, or its name when it has
  no remote. Sessions are grouped by project as today, whichever host they run on.
- **Addressing.** Session names are unique per host. `name@host` is always explicit. A bare name means the local
  session of that name, otherwise the only session of that name on any host; when several hosts have one, the
  command asks for `name@host`.
- **Offline.** A host the primary has not heard from is offline. Its sessions show their last status, brief and
  screen. Messages to it queue until it reconnects. Commands queued for it expire after 2 hours. Creating, closing
  and attaching to its sessions are refused with "HOST is offline".
- **Commands on another host.** An agent on one host can run a command on another (`orc exec`), and start sessions
  there. A host decides, per other host, whether to allow it: Allowed (the default), Ask each time, or Off.

## Ground rules

- **Capabilities gate everything.** Each phase adds capability strings to `CAPABILITIES` in
  `slim/frontend/src/methods.ts`; `RUNTIME_PROTOCOL_VERSION` stays 3 and every change is additive.
- **Every host runs the same build.** A member refuses a primary on another protocol version and says which to update.
- **Pairing administration stays on the local socket**, as today.
- **A runtime alone keeps working.** Without a group, or cut off from it, a runtime and its clients behave as today.

---

## Phase 1. The runtime on Linux

Prove a runtime on Fedora runs agent sessions, started by hand, before any group work. Test in an OrbStack Fedora
machine first.

- **Holder** (`slim/holder`): replace `kqueue` with `epoll` behind the existing C helpers, keep `openpty`, and build
  `orc-holder` for `x86_64` and `aarch64` Linux with Swift's static Linux SDK from the Mac.
- **Runtime** (`slim/frontend`): read the boot id from `/proc/sys/kernel/random/boot_id` where `restore.ts` uses
  `sysctl kern.bootsessionuuid`; report sandboxes unavailable off macOS (they need OrbStack); keep the rest as is
  (`scutil` is already darwin-only, and Claude's credentials already fall back to the file).
- **`orc` on Linux**: the Rust `orc` (`cli/`), built for musl, talking to the runtime's own socket with its auth
  token instead of a sandbox bridge.
- **Package**: `scripts/build.sh` writes `orc-runtime-linux-<arch>.tar.gz` (Node, the frontend, `orc-holder`, `orc`,
  the agent hooks) into the app bundle, so installing needs nothing downloaded on the host.
- **Service**: a systemd user unit `orc-runtime.service` (restart on failure, logs to the journal) and `loginctl
  enable-linger` so it runs while logged out.
- **Done when**: in the Fedora machine, `npm test` passes for the session, agent, holder and wake suites, and the
  installed service survives a restart with its agents running.

## Phase 2. Primary and members

- **Runtime**: `host.*` methods for the member connection: join (a member presents its grant, name, protocol and
  capabilities), the group state and its changes, and forwarding of any request or stream addressed to a host.
  `terminal.list`, `agent.list`, `brief.list` and `repo.list` rows gain `host`. Group state and queues persist in the
  profile (`group.json`, `queue/`), so a restart keeps them.
- **Queues**: messages wait until delivered; commands until run or 2 hours old, then the caller is told it expired.
- **`orc`**: a HOST column in `orc list` and `orc agent list` (`--json` adds `host`), `name@host` everywhere a name is
  taken, `--host` on `new`, `agent spawn` and `projects add`, and "queued; HOST is offline" from `agent send`.
- **Tests**: two runtimes on one machine, one as primary: listing, forwarding, a stream through the primary, a member
  dropping (offline rows, queued message delivered on reconnect), and refusal on a version mismatch.

## Phase 3. Commands on another host

- `orc exec --host HOST [--cwd PATH] [--timeout SECONDS] [--json] [--when-online] -- COMMAND…` runs a command on
  another host and streams its output and exit status back. It works without a terminal, for programs that call it.
  - COMMAND is an argv. It runs as the host runtime's user in the login environment Orc gives sessions, in the
    matching project's checkout on that host (the home folder when there is none) unless `--cwd` says otherwise.
  - The caller's standard input is passed through and closed at its end. Standard output and standard error stay
    separate. Each direction carries at least 8 MiB.
  - `--timeout` defaults to 120 s and goes up to 3600 s; at the limit the command's process group is killed.
  - `orc exec` exits with COMMAND's status. Orc's own failures exit 255 with the reason on standard error: the host is
    offline or unknown, the host's setting refused it, it needs approval, or it timed out. `--json` prints one object
    instead, with `stdout`, `stderr`, `exitCode`, and `error` (null, or `{code, message}` with code `offline`,
    `unknown_host`, `denied`, `needs_approval` or `timeout`), so a status of 255 from COMMAND is never mistaken for Orc's.
  - Each call runs at most once; Orc never retries it.
  - Without `--when-online` it fails at once when the host is offline; with it, the command queues and the result
    comes back to the calling agent as a message with the exit status and the end of the output, as a script wake
    does today.
- Long jobs use `orc new --host HOST` or `orc agent spawn … --host HOST`, which start ordinary sessions there.
- On the host that runs them, commands from another host are logged with who asked (`from HOST · SESSION`), shown in
  the Devices sheet, and governed by its per-host setting. Under Ask each time, a call fails at once with
  `needs_approval` while the host's Orc asks its user; it never waits. A start folder is not a boundary: a command
  can go anywhere its user can, so the setting is the control.

## Phase 4. Enrolling and updating hosts

- `orc host add NAME [--primary] [--ssh DEST] [--address ADDRESS]`: over SSH (the user's own config), detect the OS
  and architecture, install the matching runtime into `~/.local/share/orc`, install and start the service, issue
  the member grant on the primary's local socket and store it on the member, then check the connection over the
  address members will dial. `--primary` makes the new host the primary and joins this Mac to it.
- A readiness check on the host lists which agents and tools are installed and signed in (Claude, Codex, Pi, Agy,
  `gh`, commit signing) with the fix for each, and can open a session there to sign in.
- If the host's firewall blocks the runtime's port, enrollment says which rule is needed and adds it only when told to.
- `orc host list`, `orc host update [NAME]` (install this build everywhere) and `orc host remove NAME`.
- Orc.app: a Hosts group in the Devices sheet (status, version, address, Update, Remove) and an Add Host pane.

## Phase 5. Orc.app and the phone

- **Sidebar**: projects as today, with sessions from every host in them. A session on another host carries its host's
  name as a tag; an offline host's sessions are dimmed with "offline · last seen 2h ago".
- **Session view**: an offline session shows its last screen with the time it was taken, and why it can't be typed in.
- **New Session**: choose the project, then the host among those with a checkout of it.
- **Session Overview**, notifications and the Dock badge cover every host; Overview cards carry the host tag.
- **Retire viewer mode**: the Host menu, `RuntimeHost.current`'s single remote and the relaunch on switching go; a Mac
  that viewed another Mac joins the group instead.
- **Phone**: pair with the primary. The phone page tags sessions by host like the sidebar.

## Later

- Host-to-host connections that skip the primary.
- Sandboxed agents on Linux hosts.
- Subscription usage per host.
- The Windows client through the primary.
- Moving the primary role to another host.
