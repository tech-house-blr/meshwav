# Production checklist

Status as of v0.9.3 and Android 0.12.3. "Done" means verified by CI or a test run; "Open" needs a person, a device or a decision.

## Done
- Parsers fuzz-tested with seeded inputs; three peer-reachable crashes fixed (#64).
- CI actions pinned to SHAs, weekly cargo-deny run, Dependabot limited to minor and patch (#65, #80).
- Per-receiver rate limits on control messages, play-here and retune (#77).
- Config folders 0700, key files 0600, world-readable key refused (#78).
- Light systemd sandbox for the agent unit (#79).
- Licenses check enabled in cargo-deny (#84).
- Phone network change: Wi-Fi to mobile data and back recovers (Android 0.12.2 and later reopen a stuck output, #85); audio keeps playing while the phone is locked. Reported from a hand test on one phone.
- Windows DPAPI key wrapping for agent and receiver identity keys (#87); CI runs the round trip. Tray Show window and Quit fixed, and closing the window stops the sender when stay-in-tray is off (#89). DPAPI and the tray were hand tested on one real PC (Boss's report).
- 3-hour soak: no memory or file-descriptor growth. Agent restart: receiver back in about 4.5 s. 15 s agent stall: receiver reconnects by itself.
- Retry of the bind for a minute at boot, for a slow Tailscale start (#90). CI-tested only; see Open item 3.
- Android names from peers filtered to plain labels (#92, #93); Android replay window rejects replayed packets, matching the Linux receiver (#94, Android 0.12.3).
- Read-through of the handshake, pairing and receive paths by the author: nothing exploitable found. Not independent; see Open item 5.

## Open
1. Install v0.9.3 on every machine in use (the Pi is still on 0.9.2) and confirm the agent starts under the sandboxed unit.
2. Install Android 0.12.3 on the second phone (and the first) and stream to it.
3. Slow Tailscale boot (#46): reboot with Tailscale slow to come up; the agent must wait and bind.
4. Crackling on Wi-Fi: not fixed.
5. Independent read of the handshake and pairing code by someone who did not write it.
6. Latency: the default Android output misses the target; only the native output meets it, on one phone. Native stays opt-in.
7. Release hosting: apt/dnf repo and signed updates (none).

## Known limits
- Android keys are in private app storage with backups off. Android Keystore wrapping is not built, on purpose.
