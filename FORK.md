# synthvoice — what differs from wolfvoice

synthvoice is a fork of [wolfvoice](https://github.com/wolfsoftwaresystemsltd/wolfvoice)
by Wolf Software Systems Ltd, Apache-2.0. Essentially all of the code, and all of the
design, is theirs. This file lists everything the fork changes, so the two can be
compared and so any of it can be offered back upstream.

## Why a rename rather than a patch set

The changes below are small and none of them are project-defining. The rename exists
only so that a running `synthvoice` cannot be mistaken for an upstream `wolfvoice` when
diagnosing a live grid — the service name, the unit, the log lines and the health
endpoint all report which one you are actually talking to.

The upstream attribution is untouched: `NOTICE` carries the original text unaltered
above the fork header, the copyright holder is unchanged, and the README credits both
wolfvoice and, through it, Robert Adams' os-webrtc-janus.

## Behavioural changes

### 1. Opus DTX, inband FEC, and no mixing when there is nothing to mix

`src/session.rs`, `src/room.rs`

A listener with nobody within `MAX_DISTANCE` gets an all-zero mix, and in a spread-out
region that is most listeners most of the time. Upstream still ran a full 960-sample
Opus encode for each of those every 20 ms, and by its own capacity measurements the
per-listener encode is what dominates CPU.

- `set_dtx(true)` — silent ticks become a few-byte comfort-noise frame.
- `set_inband_fec(true)` — the decoder can reconstruct a lost packet from the next.
- `set_packet_loss_perc(10)` — **required for the FEC to do anything at all.** libopus
  sizes its redundancy from the *expected* loss, which defaults to 0, so enabling
  inband FEC on its own is a silent no-op. This is the knob that turns it on.
- `ListenerOutput.silent` — set when no speaker contributed, and the summing loop is
  skipped. The buffer is already zeroed, so the output is bit-identical.

The frame is still **sent** on silent ticks. An RTP stream that simply stops reads as a
dead source to the receiver; DTX is what makes those ticks cheap, not skipping them.

### 2. The speaking-indicator level is logarithmic, matching the viewer

`src/mixer.rs`

Upstream mapped its mixed-frame RMS to the viewer's 0-128 `p` scale linearly, with a
`rms * 4.0` whose own comment described it as tuned by feel.

The viewer's own curve is not linear. For its local microphone it takes
`-20 * log10(microphoneEnergy)` (`llwebrtc.cpp`) through
`LEVEL_START_POINT - LEVEL_SCALE * x` (0.18 - 0.005x), which reduces to

    level = 0.18 + 0.1 * log10(energy)

A linear map and a log map agree at one point and diverge either side, so a remote
speaker's indicator lit at a different loudness than the listener's own — no choice of
scale factor fixes that, only the shape.

`level_to_wire` now uses the same log law, anchored on a new `REF_RMS` constant so that
the reference amplitude lands exactly on `SPEAKING_AUDIO_LEVEL`.

**Known limitation.** `REF_RMS = 0.01` (-40 dBFS) is a judgement call, not something
derivable from the viewer: its `microphoneEnergy` is a windowed RMS on libwebrtc's
internal sample scale, which is not the normalised [-1,1] the mixed frames use, and the
two cannot be equated by reading the source. The *shape* is now right; the anchor point
should be confirmed against real speech.

Three tests were added pinning the shape: the reference lands on the threshold, each
decade of amplitude is the same ~12.8-unit step, and room tone a decade below stays
under the threshold.

## Documentation only

`docs/SERVER.md` gains a **Running more than one instance** section. No code: rooms are
already independent (`RoomKey`, one task per room, one viewer connection per region), so
instances partition by pointing regions at different servers. It also documents the one
thing that does not split — neighbouring regions on different nodes do not share a room,
so voice does not carry across the seam between nodes.

## Not changed, and deliberately so

- **Attribution.** `NOTICE`, the copyright holder, the README credits, and every URL
  pointing at wolfsoftwaresystemsltd or Misterblue.
- **The protocol and the distance model.** Verified against Firestorm's sources while
  reviewing, and found accurate throughout — `MAX_AUDIO_DIST = 50`, the tether
  computation, `SPEAKING_AUDIO_LEVEL = 0.30`, `mLevel = p / 128.0`, and the
  `sp`/`sh`/`lp`/`lh` payload all match what the viewer actually does.

## Repository location

The rename left `YOUR-ORG/synthvoice` placeholders for the fork's repository. They now
point at [LicuM/SynthVoice](https://github.com/LicuM/SynthVoice):

- `Cargo.toml` → `repository`
- `setup.sh` → `REPO=`, which drives the release download URLs
- `docs/SERVER.md` and `README.md` → the install commands
- `contrib/synthvoice.service` → `Documentation=`

`setup.sh` downloads from the repository's GitHub Releases, which exist only once a
version tag has been pushed (`.github/workflows/release.yml`); until then, build from
source.

## Status

Builds clean and the suite passes:

```
cargo build --release   # Finished `release` profile [optimized], no warnings
cargo test              # 34 passed; 0 failed
```

rustc 1.98.1, on Linux. The 34 are upstream's 31 plus the three added for the level
curve. The end-to-end harnesses (`examples/two_clients`, `examples/load_test`) need a
running instance and have NOT been exercised here — run them on the voice host before
trusting the DTX change in production, since the saving it targets only shows up with
listeners who are actually out of range of each other.
