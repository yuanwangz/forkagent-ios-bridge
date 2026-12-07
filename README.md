# forkagent-ios-bridge

Lightweight, stateless stdio JSON-Lines bridge for wireless iOS Remote Pairing / CoreDevice automation (Route B, zero root / zero kernel TUN).

## Features

- Pure userspace IPv6 tunnel (`RemotePairing` pair-verify -> `createListener` -> native TLS-PSK -> `CDTunnel` -> `jktcp` userspace TCP/UDP stack).
- Multi-endpoint ordered probing (e.g. Tailnet IP first, LAN IP fallback).
- Native iOS CoreDevice capabilities over RSD:
  - Accessibility tree (`remoteAXService` via `ictl-ax` + `ictl-ui` occlusion detection + SpringBoard overlay support).
  - Screenshots (HEVC IDR keyframe extraction via active `displayservice` stream + `ffmpeg` crop/scale, with `screencaptureservice` PNG fallback).
  - Touch & hardware input (`universalhidservice`, `indigo` HID, `displayservice` media guard, `pasteboardservice` Unicode paste).
  - Dynamic app discovery & launch (`installation_proxy` over RSD with hidden-service filtering, `appservice` launch/fallback, zero hardcoded aliases).
  - Single-RTT `act_and_observe` composite call.
- Stateless process lifecycle: loads `--pairing` into memory on startup, supports `pause_media` and `--media-idle-ms` auto-stop to keep the phone cool while preserving the lightweight RSD tunnel, and preemptively stops the device media stream on `close` / EOF / `SIGINT` / `SIGTERM`.

## Usage

### Bridge mode (stdio JSON-Lines)

```bash
forkagent-ios-bridge --pairing /path/to/pairing.plist --endpoints 100.64.0.9:49152,192.168.1.100:49152
```

### Initial pairing helper

```bash
forkagent-ios-bridge pair --host 192.168.1.100 --port 49152 --out pairing.plist
```

## License

MIT. See [LICENSE](LICENSE) and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
