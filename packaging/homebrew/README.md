# Homebrew packaging for `pipishrimp`

`pipishrimp.rb` is a **template**. It installs prebuilt per-arch tarballs
(`pipishrimp-<version>-<target>.tar.gz`, binary at the archive root) for macOS
arm64/x86_64 and Linux x86_64/aarch64. URL and sha256 values are placeholders
filled in by `packaging/scripts/render-formula.sh`.

## How sha256 is filled in

`render-formula.sh <version> <tarball-dir> <base-url> [out]` computes the real
SHA-256 of each tarball in `<tarball-dir>` and substitutes URLs/hashes. The
`Release CLI` workflow (`.github/workflows/release-cli.yml`) runs it after all
four builds finish and publishes the result as `pipishrimp.rb` (a workflow
artifact and a release asset).

Local run:

```sh
packaging/scripts/render-formula.sh 0.1.0 ./tarballs \
  https://github.com/mammut001/pipi-shrimp-agent/releases/download/cli-v0.1.0 \
  pipishrimp.rb
```

## Publishing to a tap

Status: the tap `mammut001/homebrew-tap` carries the formula for each released CLI version. Users run `brew tap mammut001/tap && brew trust mammut001/tap && brew install pipishrimp` (or `brew install mammut001/tap/pipishrimp`).

One-time (done): create a public repo `mammut001/homebrew-tap` with a `Formula/`
directory. Users then run `brew install mammut001/tap/pipishrimp`.

Per release (after tagging `cli-vX.Y.Z` and the workflow succeeds):

```sh
gh release download cli-vX.Y.Z -R mammut001/pipi-shrimp-agent -p pipishrimp.rb
cp pipishrimp.rb path/to/homebrew-tap/Formula/pipishrimp.rb
cd path/to/homebrew-tap && git add -A && git commit -m "pipishrimp X.Y.Z" && git push
brew audit --strict --online mammut001/tap/pipishrimp   # optional check
brew test mammut001/tap/pipishrimp
```

The tap push can be automated later with a fine-grained PAT (contents:write on
the tap repo) stored as a secret in this repo; the current workflow does not
push to the tap.
