# Pair a computer

Orc on another Mac, or [Orc for Windows](../windows/README.md) (experimental), views and drives this Mac's sessions from another computer on the network.

In Orc, choose **File › Devices…** or click the devices icon below the session list, then **Pair › Pair a Computer…**. Name the computer and choose how it reaches this Mac: the Mac's local name (`NAME.local`), which keeps working when its address changes, or one of its LAN or Tailscale addresses. **Copy Link** copies a private pairing link; paste it into the other computer's Orc.

## View from another Mac

In Orc on the other Mac, choose **Host › Connect to a Mac…**, paste the link, and **Connect**. Orc checks that this Mac answers and holds the key the link pins before it saves anything, then offers to show it. The **Host** menu lists **This Mac** and each paired Mac; choosing one reopens Orc showing that Mac's sessions. While it shows another Mac:

- Sessions, terminals, statuses, usage, notifications, notes, Markdown links and durable agents' chats are that Mac's.
- Files dropped into a terminal are copied to that Mac (up to 12 MiB each) and their paths there are typed.
- **Add Project…** browses that Mac's home folder, and Settings changes its New Session defaults.
- Pairing other devices is done on that Mac itself.

This Mac's own sessions keep running meanwhile; choose **This Mac** to show them again. The **Devices** sheet lists the paired Macs under **Macs this Mac shows**, shows one, and forgets one from its **···** menu. Forgetting a Mac removes its link from this Mac; revoke its access on that Mac too. From a terminal, `orc attach NAME --host HOST` attaches to a session on a paired Mac.

```sh
orc pair-computer --name EPYC-WINDOWS                # The link and steps, at this Mac's local name
orc pair-computer --address 192.168.1.20 --link      # Only the link, at one of the Mac's addresses
orc pair-computer --name EPYC-WINDOWS --rotate       # Replace that computer's unused link
orc computers                                        # Addresses, paired computers, connected and last seen
orc computers revoke DEVICE_ID                       # Disconnect and revoke that computer
```

The link gives full control of this Mac's sessions: a paired computer can do whatever Orc can, except pair or revoke devices. Keep it private. Pairing a computer again under the same name reuses its unused link; once a computer has connected, pairing it again issues a new grant. The **Devices** sheet lists paired computers by when each last connected, and revokes them. `pair-computer` and `computers` accept `--json`.

A session open on both computers takes the size of the screen you are using; see [The Orc app](app.md#main-window).

The runtime listens on port 6768 on every interface. Both computers need a network path to each other, and the Mac must stay awake.
