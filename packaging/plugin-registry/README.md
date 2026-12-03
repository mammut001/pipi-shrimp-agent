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
5. Review the diff (the permissions in the index are what users are shown and what the CLI checks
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
* clients only fetch when the user asks (`plugin search|install|update|refresh`, or accepting an
  install offer), cache the index for 24 hours, and require https for remote registries.
