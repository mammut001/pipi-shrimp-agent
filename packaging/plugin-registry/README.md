# pipishrimp plugin registry (starter)

This directory is the seed of the future `mammut001/pipishrimp-plugins` repository: a registry is
nothing but a static `index.json` plus the package files it points at, so it can be hosted by
GitHub (raw URLs), any static web server, or used straight from a directory on disk.

```
index.json                       registry index (schema 1), rebuilt by tools/build-plugin-index.sh
packages/<name>-<version>.tar.gz packages built by `pipishrimp plugin pack` (deterministic)
plugins/<name>/plugin.toml ...   plugin sources, one directory per plugin
```

Nothing here is published anywhere: the default registry location baked into the CLI
(`https://raw.githubusercontent.com/mammut001/pipishrimp-plugins/main/index.json`) does not exist
yet. Until it does, `pipishrimp plugin search` says the registry is not published yet and how to
point somewhere else.

## Try it locally

```sh
export PIPISHRIMP_PLUGIN_INDEX=$PWD/packaging/plugin-registry/index.json   # or file:///abs/path/index.json
pipishrimp plugin search
pipishrimp plugin install docs-skills            # shows provides/permissions, asks y/N
pipishrimp plugin update --check
```

or set it permanently in `config.toml`:

```toml
[plugins]
registry = "/abs/path/to/pipishrimp-plugins/index.json"   # https URL, file path or file:// URL
```

## Publish a plugin

1. Put the plugin in `plugins/<name>/` (a `plugin.toml`, skills, commands; see `docs/cli-plugins.md`).
2. Bump `version` in its `plugin.toml` when anything changes. A published version never changes:
   the build script refuses to overwrite `packages/<name>-<version>.tar.gz` with different bytes.
3. Rebuild the packages and the index:

   ```sh
   cargo build -p pipishrimp-cli           # or use an installed pipishrimp
   PIPISHRIMP_BIN=src-tauri/target/debug/pipishrimp tools/build-plugin-index.sh packaging/plugin-registry
   ```

   The script runs `pipishrimp plugin pack plugins/<name> --out packages --base-url packages --index index.json`
   for every plugin directory: it validates the plugin, writes the deterministic archive, and merges
   the entry (version, relative url, sha256, size, compat, provides, permissions) into `index.json`.
4. Optionally add `suggest` hints to the plugin's entry in `index.json` (by hand; rebuilds keep
   them): `"suggest": {"commands": ["review"], "keywords": [...], "file_globs": [...]}`.
5. Optionally sign the package (recommended once you publish for others). The CLI never touches
   your secret key; sign the archive with [minisign](https://jedisct1.github.io/minisign/):

   ```sh
   minisign -G -p minisign.pub -s minisign.key        # once; keep minisign.key offline
   minisign -S -s minisign.key -m packaging/plugin-registry/packages/<name>-<version>.tar.gz -t "<name> <version>"
   tools/build-plugin-index.sh packaging/plugin-registry   # run again: embeds packages/<archive>.minisig
   ```

   The script embeds an existing `packages/<name>-<version>.tar.gz.minisig` into that version's
   index entry as `signature` (the archive bytes are deterministic, so the signature stays valid across
   rebuilds; if the bytes ever change under a trusted key the script stops). Commit the `.minisig` next
   to the package. Publish your public key (the second line of `minisign.pub`) in your README so users
   can run `pipishrimp plugin trust add <id> <key>`; an entry may instead point at a hosted signature with
   `"signatureUrl"` (absolute https or relative to the index), or rely on `<package url>.minisig` being
   served next to the package. A starter registry that is not signed is fine for local use: with the
   default policy (`if_present`) unsigned packages install with a `signature: none` line.
6. Review the diff (the permissions in the index are what users are shown and what the CLI checks
   the package against), commit, and publish the directory.

Relative `url` values resolve against the location of `index.json`, so the same registry works from
a checkout, from `raw.githubusercontent.com` and from a static server. Absolute `https://` URLs
(for example GitHub release assets) are fine too.

## What clients enforce

* index: JSON, `schema` 1, at most 1 MiB, 500 plugins, 100 versions per plugin; names
  `^[a-z0-9][a-z0-9-]{0,63}$`; semver versions; `sha256` is 64 lowercase hex digits; `size` at most 10 MiB.
* package: `.tar.gz`, at most 10 MiB, 200 files, 10 MiB expanded; no symlinks, hardlinks, devices,
  absolute paths or `..`. The sha256 is checked before anything is extracted, and the package's
  `plugin.toml` must match the index entry (name, version, compat, provides and permissions);
  any difference refuses the install.
* signatures (optional): `signature` (inline `.minisig` text, at most 4 KiB) or `signatureUrl` per
  version entry; with neither, `<url>.minisig` is tried (404 = unsigned). Clients with signatures `required`
  refuse unsigned versions; with a trusted key configured a present signature must verify (checked over the
  downloaded bytes before anything is unpacked).
* clients only fetch when the user asks (`plugin search|install|update|refresh`, or accepting an
  install offer), cache the index for 24 hours, and require https for remote registries.

## Provider plugins (documentation only)

A package with `[[tool_providers]]` is published like any other: `plugin pack` writes `provides.tool_providers` and
`provides.provider_rights` into its entry. The starter registry does not ship one (nothing here is published); to
try the flow, pack the test fixture into a scratch registry:

```sh
pipishrimp plugin pack src-tauri/crates/pipishrimp-plugins/tests/fixtures/echo-provider --out /tmp/reg --index /tmp/reg/index.json
PIPISHRIMP_PLUGIN_INDEX=/tmp/reg/index.json pipishrimp plugin install echo-provider
```
