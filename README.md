# zonus-io

Audio and MIDI device I/O for Zonus.

| crate | licence | what |
|---|---|---|
| `zonus-io-api` | MIT OR Apache-2.0 | the interface the engine programs against, plus a deterministic fake for tests |
| `zonus-audio-io` | GPL-3.0-only | per-OS audio backends: CoreAudio, PipeWire, JACK, ALSA, WASAPI, ASIO® |
| `zonus-midi-io` | GPL-3.0-only | per-OS MIDI backends: CoreMIDI, ALSA sequencer, JACK, WinMM |

**Licence:** per crate, see the table. `deny.toml` checks the repository; `deny-permissive.toml` checks that `zonus-io-api` stays free of copyleft: `cargo deny --config deny-permissive.toml --manifest-path crates/zonus-io-api/Cargo.toml check licenses bans sources`.

**Part of:** [Zonus](https://github.com/zonus-audio/zonus), a digital audio workstation.

**Rules for backends:** the real-time contract in `zonus-io-api`'s crate docs (no allocation, lock or blocking on the callback path; audio workgroup on macOS, MMCSS on Windows). Every backend rejects configurations through `zonus_io_api::validate`. Hot-plug events are not optional. The ASIO backend is written against the headers of the Steinberg ASIO SDK, kept in [`third_party/asio`](crates/zonus-audio-io/third_party/asio/README.md) and used under the SDK's GPLv3 option.

## Working here

```bash
cargo test
cargo deny check licenses bans sources
```

- Everything in the repository is English: code, comments, commit messages, documentation.
- Commit subjects follow `type(scope): sentence` with types `feat|fix|refactor|docs|chore`.
- Source files stay under 1000 lines (600 is the target); split a type across modules along a
  named seam rather than letting a file grow.
- Code contributions are not accepted yet; see [CONTRIBUTING.md](CONTRIBUTING.md).

ASIO is a registered trademark of Steinberg Media Technologies GmbH.
