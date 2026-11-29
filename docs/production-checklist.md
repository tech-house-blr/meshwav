# Production checklist

Status as of v0.9.2. "Done" means verified by CI or a test run; "Open" needs a person, a device or a decision.

## Done
- Parsers fuzz-tested with seeded inputs; three peer-reachable crashes fixed (#64).
- CI actions pinned to SHAs, weekly cargo-deny run, Dependabot limited to minor and patch (#65, #80).
- Per-receiver rate limits on control messages, play-here and retune (#77).
- Config folders 0700, key files 0600, world-readable key refused (#78).
- Light systemd sandbox for the agent unit (#79).
- Licenses check enabled in cargo-deny (#84).
- Phone network change: Wi-Fi to mobile data and back recovers (Android 0.12.2 reopens a stuck output, #85); audio keeps playing while the phone is locked. Reported from a hand test on one phone.
- Windows DPAPI key wrapping for agent and receiver identity keys (#87); CI runs the round trip. Hand test on a real PC still open under the Windows pass.
- 3-hour soak: no memory or file-descriptor growth. Agent restart: receiver back in about 4.5 s. 15 s agent stall: receiver reconnects by itself.

## Open
1. Install v0.9.2 on every machine in use and confirm the agent starts under the sandboxed unit.
2. Update the second Android phone to 0.12.2 and stream to it.
3. Windows pass on a real PC: install, tray (right-click Quit), pairing, streaming, key storage.
4. Slow Tailscale boot (#46): reboot with Tailscale slow to come up; the agent must wait and bind.
5. Package install test for the rpm.
6. Independent read of the handshake and pairing code.
7. Android Keystore key wrapping (not built; skipped on purpose, keys are in private app storage with backups off).
8. Latency: the default Android output misses the target; only the native output meets it, on one phone.
9. Release hosting: apt/dnf repo and signed updates (none).
