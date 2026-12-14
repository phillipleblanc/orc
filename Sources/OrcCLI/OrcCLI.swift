import Foundation
import Darwin
import OrcKit
import COrcSupport

@main struct OrcCLI {
    static func main() {
        let args = Array(CommandLine.arguments.dropFirst())
        if args == ["hook", "claude-session-name"] {
            let response = ClaudeSessionNameHook.response(to: FileHandle.standardInput.readDataToEndOfFile())
            let data = (try? JSONSerialization.data(withJSONObject: response)) ?? Data("{}".utf8)
            print(String(decoding: data, as: UTF8.self))
            return
        }
        Task { @MainActor in
            do { try await run(args); exit(0) }
            catch { FileHandle.standardError.write(Data(("orc: \(error.localizedDescription)\n").utf8)); exit(1) }
        }
        dispatchMain()
    }
    @MainActor static func run(_ args: [String]) async throws {
        guard let command = args.first, command != "--help", command != "help" else { print(help); return }
        if command == "agent" {
            let arguments = Array(args.dropFirst())
            if arguments.isEmpty || arguments == ["--help"] || arguments == ["help"] { print(SessionAgentCommand.help); return }
            let command = try SessionAgentCommand(arguments)
            let result = try await SessionAgentService.execute(command)
            if command.json {
                print(String(decoding: try JSONSerialization.data(withJSONObject: result.body, options: [.prettyPrinted, .sortedKeys]), as: UTF8.self))
            } else {
                print(SessionAgentService.describe(command, result.body))
            }
            if !result.succeeded { exit(2) }
            return
        }
        if command == "wake" {
            let arguments = Array(args.dropFirst())
            if arguments.isEmpty || arguments == ["--help"] || arguments == ["help"] { print(SessionWakeCommand.help); return }
            let command = try SessionWakeCommand(arguments)
            let result = try await SessionWakeService.execute(command)
            if command.json {
                print(String(decoding: try JSONSerialization.data(withJSONObject: result, options: [.prettyPrinted, .sortedKeys]), as: UTF8.self))
            } else {
                print(SessionWakeService.describe(command, result))
            }
            return
        }
        var options = Array(args.dropFirst())
        func flag(_ name: String) -> Bool {
            guard let index = options.firstIndex(of: name) else { return false }; options.remove(at: index); return true
        }
        func value(_ name: String) throws -> String? {
            guard let index = options.firstIndex(of: name) else { return nil }
            guard index + 1 < options.count, !options[index + 1].hasPrefix("--") else { throw OrcError("Missing value after \(name).") }
            options.remove(at: index); return options.remove(at: index)
        }
        let json = flag("--json")
        let service = SessionService()
        func emit(_ object: Any) throws { print(String(decoding: try JSONSerialization.data(withJSONObject: object, options: [.prettyPrinted, .sortedKeys]), as: UTF8.self)) }
        switch command {
        case "list", "ls":
            guard options.isEmpty else { throw OrcError("Usage: orc list [--json]") }
            let result = try await service.list(hosts: true)
            if json { try emit(try JSONSerialization.jsonObject(with: JSONEncoder().encode(result.terminals))) }
            else if result.terminals.contains(where: { $0.host != nil }) {
                print("SESSION\tHOST\tSTATE\tPROJECT")
                for s in result.terminals {
                    let state = s.hostOnline == false ? "\(s.host ?? "host") offline" + (s.hostLastSeenAt.map { ", seen \(sinceText($0))" } ?? "")
                        : s.connected ? "running" : "offline"
                    print("\(safe(s.name))\t\(safe(s.host ?? ""))\t\(state)\t\(safe(s.worktreePath))")
                }
            } else {
                print("SESSION\tSTATE\tPROJECT")
                for s in result.terminals { print("\(safe(s.name))\t\(s.connected ? "running" : "offline")\t\(safe(s.worktreePath))") }
                if result.truncated { FileHandle.standardError.write(Data("Warning: the runtime returned a truncated session list.\n".utf8)) }
            }
        case "host":
            let action = options.first ?? "list"
            if !options.isEmpty { options.removeFirst() }
            switch action {
            case "list":
                guard options.isEmpty else { throw OrcError("Usage: orc host list [--json]") }
                let result = try await LocalRPC.call("host.list")
                if json { try emit(result) } else { print(hostListText(result)) }
            case "invite":
                let address = try value("--address")
                guard options.count == 1, let address else { throw OrcError("Usage: orc host invite NAME --address ADDRESS [--json]") }
                let result = try await LocalRPC.call("host.invite", ["name": options[0], "address": address])
                if json { try emit(result) }
                else {
                    print(result["link"] as? String ?? "")
                    FileHandle.standardError.write(Data("On \(safe(options[0])), run: orc host join LINK --name \(safe(options[0])). The link gives full control of this host's sessions; keep it private.\n".utf8))
                }
            case "join":
                let name = try value("--name")
                guard options.count <= 1, let name else { throw OrcError("Usage: orc host join [LINK] --name NAME [--json]  (the link may come on standard input)") }
                let link = options.first ?? String(decoding: FileHandle.standardInput.readDataToEndOfFile(), as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
                let result = try await LocalRPC.call("host.join", ["link": link, "name": name], timeout: 30)
                if json { try emit(result) } else { print(hostListText(result)) }
            case "name":
                guard options.count == 1 else { throw OrcError("Usage: orc host name NAME [--json]") }
                let result = try await LocalRPC.call("host.rename", ["name": options[0]])
                if json { try emit(result) } else { print(hostListText(result)) }
            default:
                throw OrcError("Usage: orc host [list|invite|join|name]")
            }
        case "projects", "workspaces":
            // Another host's projects: a host of this runtime's group, or a Mac Orc views.
            if let hostName = try value("--host") { RuntimeHost.use(.remote(try await RemoteHosts.named(hostName))) }
            if options.first == "add" {
                options.removeFirst()
                let makeDefault = flag("--default")
                guard options.count == 1, !options[0].hasPrefix("--") else {
                    throw OrcError("Usage: orc projects add PATH [--default] [--host HOST] [--json]")
                }
                if makeDefault, RuntimeHost.current.remote != nil { throw OrcError("The default project is this Mac's; it cannot be another host's.") }
                let project = try await service.registerProject(at: URL(fileURLWithPath: options[0]))
                if makeDefault { try OrcConfiguration.setDefaultProject("id:" + project.id) }
                if json { try emit(try JSONSerialization.jsonObject(with: JSONEncoder().encode(project))) }
                else { print("Registered \(safe(project.name))\(makeDefault ? " as the default project" : "").") }
                return
            }
            if options.first == "remove" {
                options.removeFirst()
                guard options.count == 1, !options[0].hasPrefix("--") else {
                    throw OrcError("Usage: orc projects remove SELECTOR [--json]")
                }
                let projects = try await service.workspaces()
                let matches = SessionCreationDefaults.projects(matching: options[0], in: projects)
                guard matches.count == 1, let project = matches.first else {
                    if matches.isEmpty { throw OrcError("No project matches '\(options[0])'. Run `orc projects` to list them.") }
                    throw OrcError("Multiple projects match '\(options[0])'. Choose one with id:ID or path:/absolute/path.")
                }
                let defaultProject = (try? OrcConfiguration.load())?.defaultProject ?? ""
                let wasDefault = !defaultProject.isEmpty && SessionCreationDefaults.projects(matching: defaultProject, in: projects).map(\.id) == [project.id]
                try await service.removeProject(project)
                if wasDefault { try OrcConfiguration.setDefaultProject(nil) }
                if json { try emit(try JSONSerialization.jsonObject(with: JSONEncoder().encode(project))) }
                else {
                    print("Removed \(safe(project.name)) (\(safe(project.path))); its folder is unchanged.")
                    if wasDefault { print("It was the default project; choose another with `orc projects add PATH --default`.") }
                }
                return
            }
            guard options.isEmpty else { throw OrcError("Usage: orc projects [add PATH [--default] | remove SELECTOR] [--json]") }
            let projects = try await service.workspaces()
            if json { try emit(try JSONSerialization.jsonObject(with: JSONEncoder().encode(projects))) }
            else { for project in projects { print("\(safe(project.name))\t\(safe(project.path))\t\(project.id)") } }
        case "new", "create":
            let requestedProject = try value("--project")
            let requestedName = try value("--name")
            let customCommand = try value("--command")
            let hostName = try value("--host")
            if let hostName {
                // Another host's projects are its own, so the project is named rather than taken from this Mac's defaults.
                guard requestedProject != nil else { throw OrcError("Name the project with --project to start a session on \(hostName).") }
                RuntimeHost.use(.remote(try await RemoteHosts.named(hostName)))
            }
            let mcp = try value("--mcp").map(SessionService.mcpNames) ?? []
            guard options.count <= 1, options.first?.hasPrefix("--") != true else {
                throw OrcError("Usage: orc new [codex|claude|pi|durable|agy|terminal] [--name NAME] [--project SELECTOR] [--host HOST] [--mcp NAME[,NAME]] [--json]")
            }
            let type: SessionType?
            if let requestedType = options.first {
                guard let parsed = SessionType(rawValue: requestedType) else {
                    throw OrcError("Unknown session type '\(requestedType)'. Choose codex, claude, pi, durable, agy, or terminal; use --name NAME to name it.")
                }
                guard customCommand == nil else { throw OrcError("Choose a session type or --command, not both.") }
                type = parsed
            } else { type = nil }
            if let customCommand, customCommand.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                throw OrcError("--command requires a non-empty command.")
            }
            // Attached in a Rex tab, the session takes the tab's name and keeps the tab.
            let attaching = !json && isatty(STDIN_FILENO) == 1 && isatty(STDOUT_FILENO) == 1
            let created = try await createSession(using: service, type: type, name: requestedName,
                project: requestedProject, command: customCommand, mcp: mcp, rexTab: attaching ? RexTab.current() : nil)
            let attachName = hostName.map { "\(created.name)@\($0)" } ?? created.name
            if json { try emit(["handle": created.handle, "name": created.name, "type": created.type, "project": created.project,
                               "attachCommand": "orc attach \(shellQuote(attachName))"]) }
            else {
                print("Created \(created.name) (\(created.type), \(created.project))\norc attach \(shellQuote(attachName))")
                if isatty(STDIN_FILENO) == 1, isatty(STDOUT_FILENO) == 1 {
                    try await run(hostName.map { ["attach", created.handle, "--host", $0] } ?? ["attach", created.handle])
                }
            }
        case "history":
            let allProjects = flag("--all")
            guard options.count <= 1, options.first?.hasPrefix("--") != true else { throw OrcError("Usage: orc history [QUERY] [--all] [--json]") }
            let query = options.first ?? ""
            let terms = query.lowercased().split(whereSeparator: \.isWhitespace).map(String.init)
            let closed = try await service.closedSessions().filter { session in
                let words = [session.name, session.agent, session.cwd, session.lastMessage ?? ""].joined(separator: "\n").lowercased()
                return terms.allSatisfy { words.contains($0) }
            }
            let conversations = try await service.conversations(query: query, allProjects: allProjects, limit: 20)
            if json {
                try emit(["sessions": try JSONSerialization.jsonObject(with: JSONEncoder().encode(closed)),
                          "conversations": try JSONSerialization.jsonObject(with: JSONEncoder().encode(conversations))])
                return
            }
            print("Recently closed")
            if closed.isEmpty { print("  No recently closed agent sessions\(query.isEmpty ? "" : " match").") }
            else {
                print("SESSION\tAGENT\tCLOSED\tPROJECT")
                for session in closed { print("\(safe(session.name))\t\(session.agent)\t\(session.age())\t\(safe(session.cwd))") }
            }
            print("\nConversations\(allProjects ? "" : " in registered projects")")
            if conversations.isEmpty { print("  No conversations\(query.isEmpty ? "" : " match").") }
            else {
                print("ID\tAGENT\tUPDATED\tPROJECT\tTITLE")
                for conversation in conversations {
                    let title = safe(conversation.displayTitle.split(whereSeparator: \.isNewline).first.map(String.init) ?? "")
                    print("\(conversation.id.prefix(12))\t\(conversation.agent)\t\(conversation.age())\t\(safe(URL(fileURLWithPath: conversation.cwd).lastPathComponent))\t\(title.prefix(60))\(conversation.openIn.map { " (open in \(safe($0)))" } ?? "")")
                }
            }
        case "reopen":
            let newName = try value("--name")
            guard options.count == 1 else { throw OrcError("Usage: orc reopen NAME|ID [--name NEW] [--json]") }
            let reopened = try await service.reopen(name: options[0], as: newName)
            if json {
                try emit(["handle": reopened.handle, "name": reopened.name, "alreadyOpen": reopened.alreadyOpen,
                          "attachCommand": "orc attach \(shellQuote(reopened.name))"])
            } else {
                print("\(reopened.alreadyOpen ? "Already open as" : "Reopened") \(safe(reopened.name))\norc attach \(shellQuote(reopened.name))")
                if isatty(STDIN_FILENO) == 1, isatty(STDOUT_FILENO) == 1 { try await run(["attach", reopened.handle]) }
            }
        case "brief":
            if flag("--eval") {
                guard options.count <= 1, !(options.first?.hasPrefix("--") ?? false) else { throw OrcError("Usage: orc brief --eval [PROVIDER/MODEL] [--json]") }
                var params: [String: Any] = ["wait": true]
                if let model = options.first { params["model"] = model }
                // Each case is a brief or two, which takes a model a minute or more.
                let result = try await LocalRPC.call("brief.evaluate", params, timeout: 1800)
                guard let record = result["evaluation"] as? [String: Any] else { throw OrcError("The runtime returned no evaluation.") }
                if json { try emit(record) } else { print(try BriefEvaluation(record: record).text) }
                break
            }
            let addPullRequest = try value("--add-pr"), removePullRequest = try value("--remove-pr"), clearNeedsYou = flag("--clear-needs-you")
            if addPullRequest != nil || removePullRequest != nil || clearNeedsYou {
                guard options.count == 1, !options[0].hasPrefix("--") else {
                    throw OrcError("Usage: orc brief NAME [--add-pr URL] [--remove-pr URL] [--clear-needs-you] [--json]")
                }
                let name = options[0]
                var result: [String: Any] = [:]
                if let url = addPullRequest {
                    let message = try await LocalRPC.call("pr.watch", ["name": name, "url": url])["message"] as? String ?? ""
                    result["added"] = message
                    if !json { print(safe(message)) }
                }
                if let url = removePullRequest {
                    let removed = try await LocalRPC.call("pr.unwatch", ["name": name, "url": url])["removed"] as? Bool == true
                    result["removed"] = removed
                    if !json { print("\(safe(name)) \(removed ? "no longer watches" : "does not watch") \(safe(url)), and its status won't link it again.") }
                }
                if clearNeedsYou {
                    let record = (try await LocalRPC.call("brief.list")["briefs"] as? [[String: Any]] ?? []).first { $0["name"] as? String == name }
                    guard let record else { throw OrcError("\(name) is not a running agent session. Run `orc agent list` for their names.") }
                    if let question = (record["brief"] as? [String: Any])?["needsYou"] as? String {
                        // Marked read: later statuses don't ask it again.
                        _ = try await LocalRPC.call("brief.dismiss", ["name": name, "question": question])
                        result["cleared"] = question
                        if !json { print("Cleared from \(safe(name))'s status: \(safe(question))") }
                    } else {
                        result["cleared"] = NSNull()
                        if !json { print("Nothing in \(safe(name))'s status needs you.") }
                    }
                }
                if json { try emit(result) }
                break
            }
            let refresh = flag("--refresh")
            guard options.count == 1, !options[0].hasPrefix("--") else { throw OrcError("Usage: orc brief NAME [--refresh] [--json]") }
            // Writing a brief takes a model a minute or more on a long transcript.
            let record = refresh
                ? try await LocalRPC.call("brief.refresh", ["name": options[0], "wait": true], timeout: 360)
                : (try await LocalRPC.call("brief.list")["briefs"] as? [[String: Any]] ?? []).first { $0["name"] as? String == options[0] }
            guard let record else { throw OrcError("\(options[0]) is not a running agent session. Run `orc agent list` for their names.") }
            if json { try emit(record) } else { print(try AgentBrief(record: record).text()) }
        case "pr":
            if let action = options.first, action == "watch" || action == "unwatch" {
                guard options.count == 3 else { throw OrcError("Usage: orc pr \(action) NAME URL [--json]") }
                let result = try await LocalRPC.call("pr.\(action)", ["name": options[1], "url": options[2]])
                if json { try emit(result) }
                else if action == "watch" { print(result["message"] as? String ?? "") }
                else { print("\(safe(options[1])) \(result["removed"] as? Bool == true ? "no longer watches" : "does not watch") \(safe(options[2])), and its status won't link it again.") }
            } else {
                guard options.count <= 1, !(options.first?.hasPrefix("--") ?? false) else { throw OrcError("Usage: orc pr [NAME] [--json]") }
                let result = try await LocalRPC.call("pr.list", options.isEmpty ? [:] : ["name": options[0]])
                let agents = try AgentPullRequest.list(from: result)
                if let name = options.first, agents[name] == nil { throw OrcError("\(name) is not a running agent session. Run `orc agent list` for their names.") }
                if json { try emit(result); return }
                let watched = agents.filter { !$0.value.isEmpty }.sorted { $0.key < $1.key }
                if watched.isEmpty { print("No pull requests are watched\(options.first.map { " for \(safe($0))" } ?? "").") }
                for (name, pullRequests) in watched {
                    print(safe(name))
                    for pullRequest in pullRequests {
                        print("  \(pullRequest.repo)#\(pullRequest.number)\t\(pullRequest.summary)\t\(pullRequest.url.absoluteString)")
                        for check in pullRequest.handedOver { print("    \(safe(check)) failed again after the agent was told twice; choose in Orc whether to ignore it") }
                    }
                }
            }
        case "notify":
            let message = options.joined(separator: " ")
            guard options.first != "--help", !message.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
                throw OrcError("Usage: orc notify MESSAGE [--json]")
            }
            var params: [String: Any] = ["message": message]
            if let name = ProcessInfo.processInfo.environment["ORC_SESSION_NAME"], !name.isEmpty { params["name"] = name }
            let result = try await LocalRPC.call("notify.post", params)
            if json { try emit(result) }
            else if result["appOpen"] as? Bool == false { print("Orc is not open; it shows the notification when it opens.") }
        case "close":
            guard options.count == 1, !options[0].hasPrefix("--") else { throw OrcError("Usage: orc close NAME [--json]") }
            let result = try await LocalRPC.call("terminal.close", ["terminal": options[0]])
            if json { try emit(["name": options[0], "handle": (result["close"] as? [String: Any])?["handle"] ?? NSNull()]) }
            else { print("Closed \(safe(options[0])).") }
        case "attach":
            let readOnly = flag("--read-only"), noReconnect = flag("--no-reconnect")
            let noSessionSwitch = flag("--no-session-switch")
            // Orc.app names the viewer of each of its terminals and reports what is on screen for it.
            let clientID = try value("--client-id"), viewportOwnership = flag("--viewport-ownership")
            // A session on another host: a host of this runtime's group (also as NAME@HOST), or a Mac Orc views.
            var host: RemoteHost? = nil
            if let name = try value("--host") { host = try await RemoteHosts.named(name) }
            if host == nil, let selector = options.first, let at = selector.lastIndex(of: "@"), at > selector.startIndex,
               let group = try await RemoteHosts.group(String(selector[selector.index(after: at)...])) {
                host = group
                options[0] = String(selector[..<at])
            }
            guard options.count <= 1, !json, host == nil || options.count == 1 else {
                throw OrcError("Usage: orc attach [NAME] [--read-only] [--no-reconnect], or orc attach NAME --host HOST")
            }
            if let host { RuntimeHost.use(.remote(host)) }
            // Switching opens the session picker, which creates sessions from this Mac's defaults.
            let sessionSwitching = !noSessionSwitch && host == nil
            let herdr = host == nil ? HerdrAttach.current : nil
            let herdrChild = host == nil && ProcessInfo.processInfo.environment["ORC_HERDR_ATTACH_CHILD"] == "1"
            if herdrChild, options.count != 1 { throw OrcError("An Orc Herdr attachment needs a session handle.") }
            var selector = options.first
            var selectedHandle: String?
            while true {
                let listing = try await service.list()
                let terminal: Session
                if let selector { terminal = try resolveSession(selector, in: listing.terminals) }
                else {
                    let closed = (try? await service.closedSessions()) ?? []
                    guard let picked = try await SessionPicker(sessions: listing.terminals, closed: closed, selectedHandle: selectedHandle).run() else { return }
                    switch picked {
                    case .session(let session): terminal = session
                    case .reopen(let closed):
                        print("[orc] Reopening \(safe(closed.name))…")
                        selector = try await service.reopen(entry: closed.entry).handle
                        continue
                    case .create:
                        print("[orc] Creating a session…")
                        let created = try await createSession(using: service, rexTab: RexTab.current())
                        print("Created \(created.name) (\(created.type), \(created.project))\norc attach \(shellQuote(created.name))")
                        selector = created.handle
                        continue
                    }
                }
                guard terminal.connected else { throw OrcError("This session is offline.") }
                if herdrChild {
                    let expected = ProcessInfo.processInfo.environment["ORC_HERDR_EXPECTED_INCAR"] ?? ""
                    guard terminal.incarnationId ?? "" == expected else {
                        throw OrcError("The selected session was replaced before attachment. Choose it again.")
                    }
                } else if let herdr {
                    let result = try await herdr.attach(terminal, readOnly: readOnly, noReconnect: noReconnect,
                                                        sessionSwitching: sessionSwitching)
                    guard result == .picker || (sessionSwitching && result == .ended) else { return }
                    selector = nil; selectedHandle = terminal.handle
                    continue
                }
                let bridge = herdrChild ? herdr.flatMap { HerdrAgentBridge(context: $0, session: terminal) } : nil
                bridge?.start()
                let result: AttachExit
                do {
                    result = try await TerminalAttach(terminal: terminal, host: host, readOnly: readOnly, reconnect: !noReconnect, sessionSwitching: sessionSwitching,
                                                      clientID: clientID, viewportOwnership: viewportOwnership).run()
                } catch {
                    await bridge?.stop()
                    throw error
                }
                await bridge?.stop()
                if herdrChild {
                    if result == .picker { Darwin.exit(HerdrAttach.pickerExitCode) }
                    if result == .ended { Darwin.exit(HerdrAttach.endedExitCode) }
                    return
                }
                guard result == .picker || (sessionSwitching && result == .ended) else { return }
                selector = nil; selectedHandle = terminal.handle
            }
        case "pair-phone":
            let requestedAddress = try value("--address"), relay = try value("--relay")
            let rotate = flag("--rotate"), linkOnly = flag("--link")
            guard options.isEmpty, !(json && linkOnly), requestedAddress == nil || relay == nil else {
                throw OrcError("Usage: orc pair-phone [--address IP | --relay HOST] [--rotate] [--link | --json]")
            }
            let address: String
            if let relay { address = relay } else {
                let status = try await PhonePairingService.status()
                guard let chosen = requestedAddress ?? status.defaultAddress,
                      status.interfaces.contains(where: { $0.address == chosen }) else {
                    throw OrcError("Choose a reachable address with --address IP. Run `orc phones` to list this Mac's addresses.")
                }
                address = chosen
            }
            let offer = try await PhonePairingService.create(address: address, rotate: rotate, relay: relay != nil)
            if json { try emit(try JSONSerialization.jsonObject(with: JSONEncoder().encode(offer))) }
            else if linkOnly { print(offer.pairingUrl) }
            else {
                print(relay == nil ? "On the same Wi-Fi or Tailscale network, open Orca Mobile → Pair and scan this private QR code."
                                   : "On a network that reaches \(address), open Orca Mobile → Pair and scan this private QR code.")
                let qr = try PhonePairingQR(link: offer.pairingUrl)
                var dimensions = winsize()
                if isatty(STDOUT_FILENO) == 1, ioctl(STDOUT_FILENO, TIOCGWINSZ, &dimensions) == 0,
                   dimensions.ws_col > 0, Int(dimensions.ws_col) < qr.minimumTerminalColumns {
                    print("The QR code needs \(qr.minimumTerminalColumns) columns. Widen the terminal, or paste this private link into Orca Mobile:")
                    print(offer.pairingUrl)
                } else { print(qr.terminal) }
                print("Server: \(offer.endpoint)\nFor a link to paste into the phone, run orc pair-phone \(relay == nil ? "--address" : "--relay") \(address) --link.")
            }
        case "phones":
            if options.first == "revoke" {
                options.removeFirst()
                guard options.count == 1 else { throw OrcError("Usage: orc phones revoke DEVICE_ID [--json]") }
                try await PhonePairingService.revoke(deviceId: options[0])
                if json { try emit(["revoked": true]) } else { print("Phone access revoked.") }
            } else {
                guard options.isEmpty else { throw OrcError("Usage: orc phones [--json]") }
                let status = try await PhonePairingService.status()
                if json {
                    try emit(["runtimeId": status.runtimeId,
                              "addresses": status.interfaces.map { ["interface": $0.name, "address": $0.address] },
                              "defaultAddress": status.defaultAddress as Any? ?? NSNull(),
                              "devices": try JSONSerialization.jsonObject(with: JSONEncoder().encode(status.devices))])
                } else {
                    print("NETWORK ADDRESSES")
                    for item in status.interfaces { print("\(safe(item.name))\t\(safe(item.address))") }
                    print("\nPHONE\tSTATE\tDEVICE ID")
                    for phone in status.devices { print("\(safe(phone.name))\t\(phone.isPaired ? "paired" : "awaiting pairing")\t\(phone.deviceId)") }
                }
            }
        case "pair-computer":
            let requestedAddress = try value("--address"), requestedName = try value("--name")
            let rotate = flag("--rotate"), linkOnly = flag("--link")
            guard options.isEmpty, !(json && linkOnly) else {
                throw OrcError("Usage: orc pair-computer [--address IP|HOST.local] [--name NAME] [--rotate] [--link | --json]")
            }
            let status = try await DesktopPairingService.status()
            guard let address = requestedAddress ?? status.defaultAddress, status.offers(address) else {
                throw OrcError("Choose a reachable address with --address IP or HOST.local. Run `orc computers` to list this Mac's addresses.")
            }
            let name = (requestedName ?? DesktopPairingService.defaultName).trimmingCharacters(in: .whitespacesAndNewlines)
            let offer = try await DesktopPairingService.create(address: address, name: name, rotate: rotate)
            if json { try emit(try JSONSerialization.jsonObject(with: JSONEncoder().encode(offer))) }
            else if linkOnly { print(offer.pairingUrl) }
            else {
                print("In Orc for Windows, open the Host page, paste this private link and connect. It gives full control of this Mac's sessions.")
                print(offer.pairingUrl)
                print("Server: \(offer.endpoint)\nThe grant is named \(safe(name)); `orc computers` shows when it connects.")
            }
        case "computers":
            if options.first == "revoke" {
                options.removeFirst()
                guard options.count == 1 else { throw OrcError("Usage: orc computers revoke DEVICE_ID [--json]") }
                try await DesktopPairingService.revoke(deviceId: options[0])
                if json { try emit(["revoked": true]) } else { print("Computer access revoked.") }
            } else {
                guard options.isEmpty else { throw OrcError("Usage: orc computers [--json]") }
                let status = try await DesktopPairingService.status()
                if json {
                    try emit(["runtimeId": status.runtimeId, "hostnames": status.hostnames,
                              "addresses": status.interfaces.map { ["interface": $0.name, "address": $0.address] },
                              "defaultAddress": status.defaultAddress as Any? ?? NSNull(),
                              "devices": try JSONSerialization.jsonObject(with: JSONEncoder().encode(status.devices))])
                } else {
                    print("NETWORK ADDRESSES")
                    for host in status.hostnames { print("local name\t\(safe(host))") }
                    for item in status.interfaces { print("\(safe(item.name))\t\(safe(item.address))") }
                    print("\nCOMPUTER\tSTATE\tLAST SEEN\tDEVICE ID")
                    for computer in status.devices {
                        let state = computer.connected ? "connected" : computer.isPaired ? "paired" : "awaiting pairing"
                        let seen = computer.isPaired ? Date(timeIntervalSince1970: computer.lastSeenAt / 1000).formatted(date: .abbreviated, time: .shortened) : "-"
                        print("\(safe(computer.name))\t\(state)\t\(seen)\t\(computer.deviceId)")
                    }
                }
            }
        case "rex":
            let action = options.first
            if action != nil { options.removeFirst() }
            guard options.isEmpty, [nil, "start", "stop", "clear"].contains(action) else { throw OrcError("Usage: orc rex [start | stop | clear] [--json]") }
            func count(_ value: Any?, _ noun: String) -> String { let n = value as? Int ?? 0; return "\(n) \(noun)\(n == 1 ? "" : "s")" }
            switch action {
            case "start":
                let environment = ProcessInfo.processInfo.environment
                guard let rex = RexTab.command(environment) else {
                    throw OrcError("Run `orc rex start` in a Rex terminal, or put Rex's `rex` command on your PATH.")
                }
                let result = try await LocalRPC.call("orc.rex.start", ["rex": rex, "server": environment["REX_SERVER"] ?? NSNull(),
                    "orc": RuntimeBootstrap.executable.path, "config": environment["ORC_CONFIG_DIR"] ?? NSNull()], timeout: 120)
                if json { try emit(result) } else {
                    print("Rex shows \(count(result["sessions"], "Orc session")) in \(count(result["projects"], "Rex session")), one per project with a tab for each "
                          + "session. Orc keeps them in sync until `orc rex stop`.")
                    for error in result["errors"] as? [String] ?? [] { print("Not synced: \(safe(error))") }
                }
            case "stop":
                let result = try await LocalRPC.call("orc.rex.stop")
                if json { try emit(result) }
                else { print(result["stopped"] as? Bool == true ? "Orc no longer syncs sessions to Rex. Its Rex sessions stay; `orc rex clear` removes them." : "Orc was not syncing sessions to Rex.") }
            case "clear":
                let result = try await LocalRPC.call("orc.rex.clear", timeout: 120)
                if json { try emit(result) } else {
                    print("Closed \(count((result["closed"] as? [String])?.count, "tab")) and removed \(count((result["removed"] as? [String])?.count, "Rex session")).")
                    for name in result["kept"] as? [String] ?? [] { print("Kept \(safe(name)): other tabs are open in it.") }
                    for error in result["errors"] as? [String] ?? [] { print("Not removed: \(safe(error))") }
                }
            default:
                let result = try await LocalRPC.call("orc.rex.status")
                if json { try emit(result) }
                else if result["syncing"] as? Bool == true {
                    print("Orc keeps \(count(result["sessions"], "session")) in sync with Rex. `orc rex stop` stops.")
                    if let error = result["lastError"] as? String { print("Last sync: \(safe(error))") }
                } else if (result["sessions"] as? Int ?? 0) + (result["projects"] as? Int ?? 0) > 0 {
                    print("Orc stopped syncing sessions to Rex; the Rex sessions it made remain. `orc rex clear` removes them, `orc rex start` resumes.")
                } else { print("Orc is not syncing sessions to Rex. Run `orc rex start` in a Rex terminal.") }
            }
        case "sandbox":
            try await sandbox(options, json: json, emit: emit)
        case "status":
            guard options.isEmpty else { throw OrcError("Usage: orc status [--json]") }
            let result = try await LocalRPC.call("status.get")
            if json { try emit(result) }
            else { print("The runtime is running (\(RuntimeMetadata.directory.path)).") }
        default: throw OrcError("Unknown command '\(command)'. Run `orc --help`.")
        }
    }
    @MainActor private static func createSession(using service: SessionService, type requestedType: SessionType? = nil,
        name requestedName: String? = nil, project requestedProject: String? = nil, command: String? = nil, mcp: [String] = [],
        rexTab: RexTab? = nil
    ) async throws -> (handle: String, name: String, type: String, project: String) {
        let config = try requestedType == nil || requestedProject == nil ? OrcConfiguration.load() : OrcConfiguration()
        let type = requestedType ?? config.defaultSessionType
        let project = try SessionCreationDefaults.project(requestedProject ?? config.defaultProject, in: await service.workspaces())
        let name: String
        if let requestedName { name = requestedName.trimmingCharacters(in: .whitespacesAndNewlines) }
        else {
            let listing = try await service.list()
            guard !listing.truncated else { throw OrcError("The runtime returned an incomplete session list. Supply a name with `orc new --name NAME`.") }
            let taken = Set(listing.terminals.map(\.name))
            if let tabName = rexTab?.name, Session.isValidName(tabName), !taken.contains(tabName) { name = tabName }
            else {
                name = try SessionCreationDefaults.name(excluding: taken)
                if let tabName = rexTab?.name {
                    let reason = taken.contains(tabName) ? "a session already has that name" : "it is not a session name"
                    try? writeAll(STDERR_FILENO, Data("[orc] Named the session \(name): \(reason) for the Rex tab's name \"\(safe(tabName))\".\n".utf8))
                }
            }
        }
        let handle = try await service.create(name: name, worktree: "id:" + project.id, command: command ?? type.command, mcp: mcp, rexTab: rexTab)
        return (handle, name, command == nil ? type.rawValue : "custom", project.name)
    }
    /// `orc sandbox`: the machines sandboxed agents run in, and the folders granted to agent names.
    @MainActor static func sandbox(_ arguments: [String], json: Bool, emit: (Any) throws -> Void) async throws {
        var words = arguments
        let action = words.isEmpty ? "list" : words.removeFirst()
        switch action {
        case "list":
            guard words.isEmpty else { throw OrcError("Usage: orc sandbox [list] [--json]") }
            let result = try await LocalRPC.call("sandbox.list")
            if json { try emit(result); return }
            let sessions = result["sessions"] as? [[String: Any]] ?? []
            if sessions.isEmpty { print("No sandboxed agents are running.") }
            for session in sessions {
                print("\(safe(session["name"] as? String ?? "?"))\t\(session["state"] as? String ?? "?")\t\(session["machine"] as? String ?? "?")")
                for folder in session["folders"] as? [String] ?? [] { print("  \(safe(folder))") }
            }
        case "grant", "revoke":
            let now = words.contains("--now")
            words.removeAll { $0 == "--now" }
            guard words.count == 2, action == "revoke" || !now else { throw OrcError("Usage: orc sandbox grant NAME PATH | orc sandbox revoke NAME PATH [--now]") }
            let path = URL(fileURLWithPath: words[1], relativeTo: URL(fileURLWithPath: FileManager.default.currentDirectoryPath, isDirectory: true)).absoluteURL.path
            let result = try await LocalRPC.call("sandbox.\(action)", ["name": words[0], "path": path, "now": now], timeout: 900)
            if json { try emit(result); return }
            if action == "grant" {
                let when = ["when idle": "It restarts with it when it is next idle.", "none": "It already has it.", "at start": "It gets it when it starts."][result["relaunch"] as? String ?? ""] ?? ""
                print("Granted \(safe(path)) to \(safe(words[0])). \(when)")
            } else {
                print("Took \(safe(path)) back from \(safe(words[0]))\(result["relaunched"] as? Bool == true ? "; it restarted without it" : "").")
            }
        case "template":
            guard words.isEmpty else { throw OrcError("Usage: orc sandbox template [--json]") }
            let result = try await LocalRPC.call("sandbox.template", timeout: 7200)
            if json { try emit(result) } else { print("Built the template \(safe(result["template"] as? String ?? "")) in \(result["seconds"] as? Int ?? 0) s.") }
        case "exec":
            var grants: [String] = [], cwd: String?
            while let first = words.first, first != "--" {
                guard words.count >= 2, first == "--grant" || first == "--cwd" else { throw OrcError("Usage: orc sandbox exec --grant PATH [--grant PATH]... [--cwd PATH] -- COMMAND...") }
                let path = URL(fileURLWithPath: words[1], relativeTo: URL(fileURLWithPath: FileManager.default.currentDirectoryPath, isDirectory: true)).absoluteURL.path
                if first == "--grant" { grants.append(path) } else { cwd = path }
                words.removeFirst(2)
            }
            guard words.first == "--", words.count > 1, !grants.isEmpty else { throw OrcError("Usage: orc sandbox exec --grant PATH [--grant PATH]... [--cwd PATH] -- COMMAND...") }
            var params: [String: Any] = ["grants": grants, "argv": Array(words.dropFirst())]
            if let cwd { params["cwd"] = cwd }
            let result = try await LocalRPC.call("sandbox.exec", params, timeout: 3600)
            if json { try emit(result); return }
            FileHandle.standardOutput.write(Data((result["stdout"] as? String ?? "").utf8))
            FileHandle.standardError.write(Data((result["stderr"] as? String ?? "").utf8))
            let code = result["code"] as? Int ?? 1
            if code != 0 { exit(Int32(truncatingIfNeeded: code)) }
        default:
            throw OrcError("Use `orc sandbox [list] | grant NAME PATH | revoke NAME PATH [--now] | template | exec --grant PATH -- COMMAND`.")
        }
    }
    static func safe(_ text: String) -> String { String(text.unicodeScalars.filter { !CharacterSet.controlCharacters.contains($0) }) }
    /// "2 hours ago" for a time in Unix milliseconds.
    static func sinceText(_ milliseconds: Double) -> String {
        RelativeDateTimeFormatter().localizedString(for: Date(timeIntervalSince1970: milliseconds / 1000), relativeTo: Date())
    }
    /// This runtime's place in its group and the hosts it knows, from `host.list`.
    static func hostListText(_ result: [String: Any]) -> String {
        let name = result["name"] as? String ?? "?"
        switch result["role"] as? String {
        case "member":
            let primary = result["primary"] as? String ?? "its primary"
            var lines = ["\(safe(name)): a member of \(safe(primary))'s group, " + (result["connected"] as? Bool == true ? "connected" : "not connected")]
            if let error = result["error"] as? String { lines.append("  \(safe(error))") }
            return (lines + hostLines(result)).joined(separator: "\n")
        case "primary":
            return (["\(safe(name)): the primary of a group"] + hostLines(result)).joined(separator: "\n")
        default:
            return "\(safe(name)) is not in a group. On the primary, orc host invite NAME --address ADDRESS gives a link to join it with."
        }
    }
    private static func hostLines(_ result: [String: Any]) -> [String] {
        var lines = (result["hosts"] as? [[String: Any]] ?? []).map { host -> String in
            let state = host["online"] as? Bool == true ? "online" : "offline" + ((host["lastSeenAt"] as? Double).map { ", seen \(sinceText($0))" } ?? "")
            return "  \(safe(host["name"] as? String ?? "?"))\t\(host["role"] as? String ?? "")\t\(state)\t\(host["sessions"] as? Int ?? 0) sessions"
        }
        let queued = result["queued"] as? [[String: Any]] ?? []
        if !queued.isEmpty { lines.append("  \(queued.count) message\(queued.count == 1 ? "" : "s") waiting for hosts that are offline") }
        return lines
    }
    static let help = """
    orc — sessions for agents and shells that keep running in the background

    orc list [--json]                         List sessions, every host's in a group
    orc host [list] [--json]                  This runtime's group: its hosts and whether each is reachable
    orc host invite NAME --address ADDRESS    On the primary, a link for a new host that reaches it at ADDRESS
    orc host join [LINK] --name NAME          Join the group whose primary issued LINK, as NAME
    orc host name NAME                        Name this host in its group (a primary, or a host not in one)
    orc projects [--json]                    List projects
    orc projects add PATH [--default]        Register a project folder
    orc projects remove SELECTOR [--json]    Forget a project with no sessions; its folder is unchanged
    orc new [codex|claude|pi|durable|agy|terminal] Create and attach (default: codex)
            [--name NAME]                   Otherwise choose a short verb-noun name
            [--project SELECTOR] [--json]    Override the configured project
            [--mcp NAME[,NAME]]              Add the project's .mcp/NAME.json servers to the agent
    orc new --command 'COMMAND'              Run a custom command instead
    orc attach [NAME]                        Choose a session, or attach by name
                 [--read-only]              Watch without sending input or resizing
                 [--no-reconnect]           Exit on connection loss
                 [--host HOST]              A session on another Mac Orc views (its Host menu)
    orc agent                               Spawn agents and message them by name (orc agent --help)
    orc history [QUERY] [--all] [--json]     Recently closed agent sessions and agent conversations
    orc reopen NAME|ID [--name NEW] [--json] Reopen one, resuming its conversation, and attach
    orc close NAME [--json]                  End a session; a closed agent session can be reopened
    orc brief NAME [--refresh] [--json]      Where an agent's work stands: goal, progress, now, next
    orc brief NAME --add-pr URL              Link a pull request to an agent's status, from another agent if need be
    orc brief NAME --remove-pr URL           Unlink one; the agent's status won't link it again
    orc brief NAME --clear-needs-you         Mark what the agent's status says it needs from you as read
    orc brief --eval [MODEL] [--json]        Check how well a status model writes statuses (default: the chosen one)
    orc pr [NAME] [--json]                   Pull requests Orc watches for agents
    orc pr watch|unwatch NAME URL [--json]   Link a pull request to an agent, or unlink it
    orc wake DURATION|pid PID|SCRIPT [MSG]  Message this agent session later (orc wake --help)
    orc notify MESSAGE [--json]              Show MESSAGE as an Orc notification, even for a muted session
    orc pair-phone [--address IP | --relay HOST] Show a phone pairing QR (LAN/Tailscale, or a relay)
                   [--rotate] [--link | --json]
    orc phones [--json]                      List phone grants and network addresses
    orc phones revoke DEVICE_ID [--json]     Revoke a phone's access
    orc pair-computer [--address IP|HOST.local] Link another computer, such as Orc for Windows
                   [--name NAME] [--rotate] [--link | --json]
    orc computers [--json]                   List computer grants and network addresses
    orc computers revoke DEVICE_ID [--json]  Revoke a computer's access
    orc rex start [--json]                   In Rex: show each project's sessions as tabs, kept in sync
    orc rex stop [--json]                    Stop syncing sessions to Rex
    orc rex clear [--json]                   Once stopped, remove the Rex sessions the sync made
    orc rex [--json]                         Whether sessions are synced to Rex
    orc sandbox [--json]                     Sandboxed agents' machines and the folders they mount
    orc sandbox grant|revoke NAME PATH       Give an agent name a folder, or take it back [--now]
    orc sandbox template                     Build the machine sandboxed agents' machines are cloned from
    orc sandbox exec --grant PATH -- CMD     Run CMD in a throwaway machine that mounts only PATH
    orc status [--json]                      Start the runtime if needed and report it

    Press Ctrl-' to switch sessions; Ctrl-] to detach. Sessions keep running.
    Inside Herdr, the attached agent appears in Herdr's Agents view.
    When a session ends, attach returns to the picker. Esc closes the picker.
    The picker also lists recently closed agent sessions; Enter reopens one.
    In the picker, n creates and attaches using the same defaults as orc new.
    orc new --json creates without attaching for scripts and automation.
    Type to filter; / starts a search (including names beginning with n).
    Project selectors accept a name, absolute path, path:/absolute/path, or id:ID.
    Set defaultSessionType and defaultProject in ~/.config/orc/config.json, or in Orc's Settings.
    Use terminal for a session without an agent.
    ORC_CONFIG_DIR selects Orc's settings; ORC_RUNTIME_DIR selects the runtime profile.
    """
}
