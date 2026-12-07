# Cross compilation guide

Releases are built by `.github/workflows/release-binaries.yml`; see
[Release](#release) below. This section is for building the same binaries locally.

## Setup zigbuild

Used to use `cross` for that, but with all the native static linking deps `cargo-zigbuild` was better and faster.

```sh
brew install zig cmake
cargo install cargo-zigbuild
rustup target add x86_64-apple-darwin
rustup target add x86_64-unknown-linux-gnu
rustup target add aarch64-unknown-linux-gnu
rustup target add arm-unknown-linux-gnueabihf
rustup target add x86_64-pc-windows-gnu
```

> Note: librdkafka is compiled from source through cmake. Use cargo-zigbuild >= 0.23
> with Rust >= 1.99, older versions fail to link `aarch64-unknown-linux-gnu`
> (`unsupported linker arg: --fix-cortex-a53-843419`).

Run these from the project root dir. The `.2.17` suffix links against glibc 2.17,
so the Linux binaries also run on older distributions.

## Build Mac (universal)

```sh
cargo build --release --target aarch64-apple-darwin
cargo build --release --target x86_64-apple-darwin
lipo -create -output target/ilagent_mac \
  target/aarch64-apple-darwin/release/ilagent \
  target/x86_64-apple-darwin/release/ilagent
```

## Build Linux x86_64

```sh
cargo zigbuild --target x86_64-unknown-linux-gnu.2.17 --release
```

## Build Linux ARM64

```sh
cargo zigbuild --target aarch64-unknown-linux-gnu.2.17 --release
```

## Build Linux ARM (32-bit, armv6/7)

```sh
cargo zigbuild --target arm-unknown-linux-gnueabihf.2.17 --release
```

## Build Windows x86_64

```sh
cargo zigbuild --target x86_64-pc-windows-gnu --release
```

## Collect binaries

```sh
mkdir -p x_builds \
  && cp target/ilagent_mac x_builds/ilagent_mac \
  && cp target/x86_64-unknown-linux-gnu/release/ilagent x_builds/ilagent_linux \
  && cp target/aarch64-unknown-linux-gnu/release/ilagent x_builds/ilagent_arm64 \
  && cp target/arm-unknown-linux-gnueabihf/release/ilagent x_builds/ilagent_arm \
  && cp target/x86_64-pc-windows-gnu/release/ilagent.exe x_builds/ilagent.exe
```

# Release

`./scripts/release.sh` does all of the below: it tags, pushes, creates the draft
release (notes taken from this version's `CHANGELOG.md` section), dispatches the
workflow and waits for it, then prints the publish command. Bump `version` in
Cargo.toml first, it takes the version from there. A version with a suffix
(`0.12.0-rc.1`) becomes a pre-release, which `docker-release.yml` skips.

```sh
./scripts/release.sh
```

The steps it runs, if you need to do them by hand:

```sh
git tag -a 0.12.0 -m "ilagent 0.12.0"
git push origin 0.12.0

gh release create 0.12.0 \
  --draft \
  --prerelease=false \
  --verify-tag \
  --title "0.12.0" \
  --notes ""

gh workflow run release-binaries.yml --ref master -f tag=0.12.0

# wait until the workflow succeeds and verify all six expected assets are attached
# (ilagent_mac, ilagent_linux, ilagent_arm64, ilagent_arm, ilagent.exe, SHA256SUMS), then
gh release edit 0.12.0 --draft=false
```

Publishing triggers `docker-release.yml`. It has to be done by a human (or a PAT):
a release published with the workflow's `GITHUB_TOKEN` would not start it.
