# Running the synthvoice server

## Requirements

- **Linux** with systemd (the installer is Linux-only; the binary itself also builds
  and runs on macOS and Windows).
- **A public IP address.** Not optional, and not something the service can discover.
  It is the *only* address a viewer ever learns, because Linden Lab's voice protocol
  gives the server no channel on which to trickle ICE candidates — our candidate list
  has to be complete in the SDP answer we return. Behind 1:1 NAT, advertise the
  public address and forward the media range.
- **A DNS name** pointing at that address, for TLS.
- **Ports**: TCP 9443 from your region hosts only; UDP 40000–40999 from anywhere.
- **CPU**: about 17 ms per listener per second, spread across all cores. See [Capacity](#capacity).
- To build from source: a Rust toolchain and `cmake` (the `opus` crate compiles
  libopus itself).

## Install

```bash
curl -fsSLO https://raw.githubusercontent.com/YOUR-ORG/synthvoice/main/setup.sh
less setup.sh
sudo bash setup.sh
```

Or by hand:

```bash
# 1. binary
curl -fsSLO https://github.com/YOUR-ORG/synthvoice/releases/latest/download/synthvoice-x86_64-linux-musl
curl -fsSLO https://github.com/YOUR-ORG/synthvoice/releases/latest/download/synthvoice-x86_64-linux-musl.sha256
sha256sum -c synthvoice-x86_64-linux-musl.sha256
sudo install -m0755 synthvoice-x86_64-linux-musl /usr/local/bin/synthvoice

# 2. unprivileged user
sudo useradd --system --home-dir /var/lib/synthvoice --create-home \
             --shell /usr/sbin/nologin synthvoice

# 3. TLS (see below), then the unit
sudo cp contrib/synthvoice.service /etc/systemd/system/
sudo sed -i 's/203.0.113.10/YOUR.PUBLIC.IP/' /etc/systemd/system/synthvoice.service
sudo systemctl daemon-reload && sudo systemctl enable --now synthvoice
```

## Configuration

Everything is environment variables; there is no config file.

| Variable | Required | Meaning |
|---|---|---|
| `SYNTHVOICE_PUBLIC_IP` | **yes** | Public address to advertise in ICE candidates. The service refuses to start without it rather than guess. |
| `RUST_LOG` | no | `info` (default), or `debug` for per-session detail. |

Ports and paths are compile-time constants at the top of `src/main.rs`:
`RPC_BIND` (0.0.0.0:9443), `MEDIA_PORT_LO`/`HI` (40000–40999), and the TLS paths
under `/etc/synthvoice/tls/`. If you change the media range, change your firewall to
match — they must agree.

## TLS

The service reads `/etc/synthvoice/tls/fullchain.pem` and `privkey.pem`, owned by the
`synthvoice` user (key mode 0640). It does **not** read `/etc/letsencrypt` directly,
which is root-only.

`setup.sh` installs three certbot hooks from `contrib/`:

- **pre**: adds port 80 to an nftables set, opening the ACME window
- **post**: removes it again — so 80 is shut except for the seconds a renewal needs
- **deploy**: republishes the renewed cert into `/etc/synthvoice/tls` and reloads the
  service

Verify the whole renewal path, hooks included:

```bash
sudo certbot renew --dry-run --no-random-sleep-on-renew --run-deploy-hooks
```

Two things worth knowing. `--dry-run` alone does **not** run deploy hooks, so a
broken deploy hook is invisible until the real renewal 60 days later — pass
`--run-deploy-hooks` and confirm the files in `/etc/synthvoice/tls` actually change
(back-date them with `touch -d 2020-01-01` first if you want to be certain). And
`certbot renew` in non-interactive mode sleeps a random delay of up to 12 minutes
before doing anything, which looks exactly like a hang; `--no-random-sleep-on-renew`
is what the systemd timer itself passes.

## Firewall

See `contrib/nftables.conf.example`. Two rules matter:

```
ip saddr @voice_rpc_clients tcp dport 9443 accept   # region hosts ONLY
udp dport 40000-40999 accept                        # viewers, from anywhere
```

**The JSON-RPC endpoint has no authentication of its own.** OpenSim's connector posts
a bare JSON-RPC body with no credential, so that source restriction plus TLS is the
entire boundary. Identity is still trustworthy — the *region* tells us which agent a
request belongs to, and the viewer never gets to assert who it is — but anyone who can
reach the port can create sessions.

**Measure your region hosts' egress addresses; do not assume them.** A region in a
NATed container presents its host's address, which may be nothing like the name you
ssh to. To measure: `nc -l -p 9999` on the voice host, then connect to it on 9999
from the region machine — the listener prints the address you need.

If you are applying a default-drop ruleset over SSH, arm a rollback first:

```bash
systemd-run --on-active=240 --unit=nft-rollback /usr/sbin/nft flush ruleset
nft -f /etc/nftables.conf
# now prove a BRAND NEW ssh connection works — your existing one survives on
# `ct state established` and proves nothing
systemctl stop nft-rollback.timer
```

## Operating

```bash
systemctl status synthvoice
journalctl -u synthvoice -f

# health, from a permitted region host or over loopback
curl -k https://127.0.0.1:9443/
# {"rooms":1,"service":"synthvoice","sessions":3}
```

Useful log lines:

- `session wv-… agent … region … port 40007 spatial=true (N live)` — a session was
  provisioned
- `connection state Connected` — ICE and DTLS completed
- `data channel SLData` — the channel opened; this is the point at which a viewer
  considers voice usable
- `answer SDP carries NO ICE candidates` — **fatal misconfiguration**; check
  `SYNTHVOICE_PUBLIC_IP` and that the media range is bindable

## Capacity

Measure your own with `examples/load_test.rs`; ours, on a 12-core VM:

| Clients | Speaking | Service CPU | Per listener | Frames delivered |
|---|---|---|---|---|
| 10 | 5 | 12 % of one core | 12.3 ms/s | all |
| 40 | 20 | 57 % of one core | 14.2 ms/s | all |
| 120 | 60 | **203 % of one core** | 16.9 ms/s | all, no ticks dropped |

Cost is roughly linear in listeners; the per-listener Opus encode dominates and the
O(N²) frame summing is comparatively free. Speaker count barely matters.

The mixer uses every core available to it: one task per room, and one task per
listener within a room. Both axes are needed — per-room parallelism alone would still
put a single busy region on a single core, which is exactly the case that matters.

Ceilings, in the order you will meet them:

1. **1000 sessions** — one UDP socket per peer connection, bounded by the media port
   range. Widen the range and `MEDIA_PORT_HI` together.
2. **CPU** — at ~17 ms per listener per second, a 12-core host is in the region of
   700 listeners before saturating. Scale cores with expected crowd size.

Overload is handled by dropping whole 20 ms ticks rather than queueing work, so a
struggling host degrades audibly but predictably instead of growing a task backlog
until it dies. Watch for:

```
mixer overloaded: N tick(s) skipped in the last 10s
```

Skipping a tick also guarantees the previous tick's work has drained, so two frames
for the same endpoint can never race and emit RTP timestamps out of order.

Sessions are per viewer *per audible region*: a viewer near a region corner can hold
up to four at once, because Firestorm probes eight compass directions at twice its
50 m audio range and opens a connection for each WebRTC-enabled region it finds.

## Running more than one instance

A single synthvoice is a single point of failure: if it stops, voice stops everywhere
it is configured. `Restart=always` covers a crash, not a host failure. There is no
clustering — but there does not need to be, because **rooms are already independent**.

`RoomKey` is either `Spatial { region, parcel }` or `MultiAgent { channel }`
(`src/room.rs`), a room's 20 ms tick is its own task, and nothing is shared between
rooms. The viewer's side matches: it opens **one connection per audible region** and
ignores joins announced by non-primary servers, so a region's voice never depends on
another region's server.

So instances are partitioned by pointing regions at different servers. Nothing to
configure here — it is one line per region on the OpenSim side, in that region's
`bin/config/os-webrtc-janus.ini`:

```ini
# regions on voice node A
WebRtcVoiceServerURI = https://voice-a.example.org:9443

# regions on voice node B
WebRtcVoiceServerURI = https://voice-b.example.org:9443
```

Losing a node then costs voice only on the regions assigned to it.

**The one thing that does not split.** Neighbouring regions on different nodes each
work correctly — the viewer holds separate sessions — but they do not share a room,
so a viewer standing at the border hears only the region whose node it is connected
to for that stream. Voice does not carry across the seam between nodes the way it
does between regions on the same node.

Group up accordingly: keep regions that people move between, or stand at the borders
of, on the same node, and split along boundaries nobody talks across. An isolated
sim, or a cluster of estates that never touch, is a clean cut. A four-corner
continent is not.

## Upgrading

```bash
sudo systemctl stop synthvoice
sudo install -m0755 synthvoice-new /usr/local/bin/synthvoice
sudo systemctl start synthvoice
```

Sessions do not survive a restart, but viewers re-provision automatically within a
few seconds, so an upgrade costs a short gap rather than manual intervention.
