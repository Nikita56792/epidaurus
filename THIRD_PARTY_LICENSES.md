# Third-Party Licenses

**Epidaurus** is licensed under the **GNU General Public License v3.0 or later (`GPL-3.0-or-later`)** — see [LICENSE](LICENSE).

Below is the inventory of third-party libraries, models, and measurement data used by Epidaurus, together with their licenses and distribution notes.

## Core Native & System Dependencies

| Component | Version / Source | License | How Used |
|---|---|---|---|
| **FFmpeg** (`libavformat`, `libavcodec`, `libavutil`, `libswscale`, `libswresample`) | 9.x (Homebrew `ffmpeg`, built with `--enable-gpl --enable-version3`) | **GPL-3.0-or-later** | Demuxing, audio/video/subtitle decoding, resampling |
| **truehd** (vendored in `crates/audiodec/vendor/truehd`) | 0.7.2 | **Apache-2.0** | TrueHD bitstream & spatial object decoding (`crates/audiodec/vendor/truehd/LICENSE`) |
| **oamd** | 0.1.0 (crates.io) | **Apache-2.0** | Object Audio Metadata parsing |
| **libtorrent-rasterbar** (vendored in `crates/torrent/third_party`) | 2.1.2 (Arvid Norberg) | **BSD-3-Clause** | BitTorrent streaming engine (statically linked) |
| **libdatachannel** & **libjuice** (bundled with libtorrent WebRTC) | bundled in `crates/torrent/third_party` | **MPL-2.0** | WebTorrent / WebRTC transport |
| **usrsctp** & **libsrtp** (bundled with libtorrent WebRTC) | bundled in `crates/torrent/third_party` | **BSD-3-Clause** | SCTP/SRTP for WebRTC |
| **Boost** | Homebrew `boost` | **BSL-1.0** | Build/header dependency for libtorrent |
| **OpenSSL** | 4.x (Homebrew `openssl@4`) | **Apache-2.0** | TLS / MSE peer encryption for libtorrent |
| **Fraunhofer VVdeC** | Homebrew `vvdec` (optional) | **BSD-3-Clause-Clear** | H.266/VVC software decoding (note: no patent grant) |
| **ONNX Runtime** | Homebrew `onnxruntime` (optional) | **MIT** | Neural inference for Stereo → 3D AI upmixing |

## Optional Downloadable Models & Acoustic Data

| Asset | Source | License | Notes |
|---|---|---|---|
| **HTDemucs 6-stem ONNX** (`htdemucs_6s_fp16weights.onnx`) | [StemSplitio/htdemucs-6s-onnx](https://huggingface.co/StemSplitio/htdemucs-6s-onnx) / [Meta Demucs](https://github.com/facebookresearch/demucs) | **MIT** | Not bundled in the repository or `.app`; downloaded on demand by the user into `~/Library/Application Support/Epidaurus/Models/` |
| **AutoEQ curves** (Sony WH-1000XM6 Bluetooth & wired targets) | [jaakkopasanen/AutoEq](https://github.com/jaakkopasanen/AutoEq) (Super Review measurements) | **MIT** | Biquad EQ coefficients in `app/Sources/Audio/Profiles.swift` |

## Rust Crates (`Cargo.lock`)

All transitive Rust dependencies in `Cargo.lock` are permissively licensed under **MIT**, **Apache-2.0**, **BSD-3-Clause**, **ISC**, **Unlicense**, or **Unicode-3.0**, all of which are compatible with `GPL-3.0-or-later`.

## Distribution Checklist (`app/build.sh --bundle`)

When distributing binary releases built with `app/build.sh --bundle` (which embeds FFmpeg and optional dylibs inside `Epidaurus.app`):

1. Include `LICENSE`, `NOTICE`, and `THIRD_PARTY_LICENSES.md` with the distribution (DMG / archive / GitHub Release).
2. Provide corresponding source code (or a written offer per GPL-3.0 §6) for Epidaurus and any GPL/LGPL/MPL libraries shipped in the bundle (`FFmpeg`, `libdatachannel`, `libjuice`, etc.).
3. Do **not** commit copyrighted third-party test media into public source repositories (`testdata/` is ignored in `.gitignore`).
